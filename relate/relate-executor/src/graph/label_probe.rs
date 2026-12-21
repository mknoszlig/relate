//! Lazy per-label snapshot probe behind `+labels` / `-labels` accounting
//! (ADR-0171). It replaces ADR-0075's whole-graph label census.
//!
//! The module also hosts the committed-graph snapshot reads the probe and
//! constraint validation (ADR-0172 §4-5) share, so the MVCC version-chain
//! walk behind them exists exactly once ([`Graph::with_visible_node`]).

#[cfg(test)]
use super::build_counter::BuildCounter;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use relate_core::{NodeId, RelId};
use relate_ir::RelPattern;
use relate_names::{LabelId, RelTypeId, Token};

use crate::store::{LiveNode, RelTypes};

use super::{visible, visible_version, Graph};

#[cfg(test)]
thread_local! {
    /// Snapshot node ids whose visible version label accounting checked
    /// (ADR-0171), visible or not. Test-only instrumentation (LABS-805):
    /// the probe's copy-schedule tests are the counter's only readers,
    /// so a production build pays no thread-local access per checked id.
    static LABEL_PROBE_CHECKS: BuildCounter = const { BuildCounter::new() };
}

#[cfg(test)]
pub(crate) fn take_label_probe_checks() -> u64 {
    LABEL_PROBE_CHECKS.with(BuildCounter::take)
}

/// Count one checked id — test-only (see [`LABEL_PROBE_CHECKS`]): the
/// one counting point, a no-op in production builds.
#[cfg(test)]
fn count_label_probe_check() {
    LABEL_PROBE_CHECKS.with(BuildCounter::bump);
}

/// The production spelling of [`count_label_probe_check`]: nothing to
/// count, nothing to pay.
#[cfg(not(test))]
fn count_label_probe_check() {}

/// Ids in a label's first `label_index` copy within a scratch. Each later
/// copy of that label doubles it (ADR-0171's lock-order rounds).
const FIRST_COPY: usize = 64;

enum LabelMemo {
    Probing {
        checked: HashSet<NodeId>,
        pending: VecDeque<NodeId>,
        visible: i64,
        next_copy: usize,
    },
    FinalDrain {
        checked: HashSet<NodeId>,
        pending: VecDeque<NodeId>,
        visible: i64,
    },
    Complete {
        visible: i64,
    },
}

impl LabelMemo {
    fn new() -> Self {
        Self::Probing {
            checked: HashSet::new(),
            pending: VecDeque::new(),
            visible: 0,
            next_copy: FIRST_COPY,
        }
    }

    fn drain_pending(
        checked: &mut HashSet<NodeId>,
        pending: &mut VecDeque<NodeId>,
        visible: &mut i64,
        k: i64,
        check_node: &mut impl FnMut(NodeId) -> bool,
    ) -> bool {
        while *visible < k {
            let Some(id) = pending.pop_front() else {
                return false;
            };
            checked.insert(id);
            if check_node(id) {
                *visible += 1;
            }
        }
        true
    }

    fn probe_below(
        &mut self,
        k: i64,
        mut copy: impl FnMut(usize) -> (Vec<NodeId>, bool),
        mut check_node: impl FnMut(NodeId) -> bool,
    ) -> Option<i64> {
        loop {
            match self {
                Self::Complete { visible } => {
                    return (*visible < k).then_some(*visible);
                }
                Self::FinalDrain {
                    checked,
                    pending,
                    visible,
                } => {
                    if Self::drain_pending(checked, pending, visible, k, &mut check_node) {
                        return None;
                    }
                    let exact = *visible;
                    *self = Self::Complete { visible: exact };
                    return Some(exact);
                }
                Self::Probing {
                    checked,
                    pending,
                    visible,
                    next_copy,
                } => {
                    if Self::drain_pending(checked, pending, visible, k, &mut check_node) {
                        return None;
                    }
                    let (ids, whole) = copy(*next_copy);
                    let fresh: VecDeque<NodeId> =
                        ids.into_iter().filter(|id| !checked.contains(id)).collect();
                    if whole {
                        let visible = *visible;
                        if fresh.is_empty() {
                            *self = Self::Complete { visible };
                            return Some(visible);
                        }
                        let checked = std::mem::take(checked);
                        *self = Self::FinalDrain {
                            checked,
                            pending: fresh,
                            visible,
                        };
                    } else {
                        *next_copy = next_copy.saturating_mul(2);
                        *pending = fresh;
                    }
                }
            }
        }
    }
}

/// One write scratch's per-label probe of its pinned snapshot (ADR-0171).
///
/// It is bound to that `snapshot_ts` and records facts about it, never
/// about the scratch's own writes, so it is never invalidated. Clones share
/// one memo: `scratch_snapshot` / `restore_scratch` (CALL … IN
/// TRANSACTIONS) keep what was learned instead of deep-copying it. Memos are
/// keyed by interned label id, which never changes for a label.
#[derive(Clone)]
pub(crate) struct LabelProbe {
    snapshot_ts: u64,
    memos: Arc<Mutex<HashMap<LabelId, LabelMemo>>>,
}

impl LabelProbe {
    pub(crate) fn new(snapshot_ts: u64) -> Self {
        Self {
            snapshot_ts,
            memos: Arc::default(),
        }
    }

    fn memos(&self) -> MutexGuard<'_, HashMap<LabelId, LabelMemo>> {
        self.memos.lock().unwrap_or_else(|poisoned| {
            // A panic mid-probe can leave a memo half-updated. The memos only
            // cache snapshot facts, so dropping them is always correct.
            let mut memos = poisoned.into_inner();
            memos.clear();
            self.memos.clear_poison();
            memos
        })
    }

    /// `Some(S)` when fewer than `k` nodes visible at the snapshot carry
    /// `label`, `None` once `k` of them do, which is at once for `k <= 0`.
    /// `S` is exact whenever it is returned (ADR-0171).
    ///
    /// - Callers probe only a label the current operation gains or loses,
    ///   once per label, with `k = need - D` from
    ///   `live_label_delta` taken before the operation (`need` 1 for a gain,
    ///   2 for a loss; ADR-0171's gain and loss checks). A `None` means the
    ///   label stays live; an
    ///   exact `S` also tells whether the snapshot carried it (the
    ///   `label_on_snapshot` probe).
    /// - An id of `Graph::label_index` counts only if its newest version
    ///   visible at the snapshot exists and carries `label`'s interned id.
    ///   Ids that are not visible, or whose visible version lacks the label
    ///   (created or relabeled after the snapshot, awaiting GC), are checked
    ///   and skipped. The scratch overlay is ignored: its effects are all in
    ///   `D`. An uninterned label has `S = 0` and needs no probe.
    /// - Lock order: this holds at most one of the `label_index`
    ///   and `nodes` guards at a time. It copies at most `c` ids (64 for the
    ///   label's first copy in the scratch, doubled on each later copy) under
    ///   one `label_index` read guard, drops it, and then checks each id
    ///   under its own short `nodes` guard. It never holds a `label_index`
    ///   guard while acquiring a `nodes` guard, so it cannot reverse
    ///   `Graph::index_add`'s `nodes` -> `label_index` order.
    /// - Memo: each id is checked at most once per scratch, and only
    ///   a fully checked whole-set copy may conclude "fewer than `k`".
    ///
    /// Every node visible with `label` at a pinned snapshot stays in the
    /// label's `label_index` set while the snapshot is pinned: ids are added
    /// at apply, before publication, and leave only at a horizon-respecting
    /// reclamation — the checkpoint GC or the apply drain (ADR-0595), both
    /// of which keep versions visible at a pinned snapshot. So a `None`
    /// equals the old
    /// census's `S + D >= need`, for autocommit statements and explicit
    /// transactions alike (ADR-0171).
    pub(crate) fn carriers_below(&self, graph: &Graph, label: &str, k: i64) -> Option<i64> {
        let Some(lid) = graph.label_id(label) else {
            return (k > 0).then_some(0);
        };
        let mut memos = self.memos();
        let memo = memos.entry(lid).or_insert_with(LabelMemo::new);
        memo.probe_below(
            k,
            |cap| graph.label_index_copy(lid, cap),
            |id| {
                count_label_probe_check();
                graph.node_carries_label_at(id, lid, self.snapshot_ts)
            },
        )
    }
}

/// The probe's reads of the graph, plus the snapshot-read accessors
/// constraint validation runs against the committed graph (ADR-0172 §4-5).
/// Each takes one guard, either a `label_index` guard or a `nodes` guard,
/// and drops it before it returns, so the probe never holds both and never
/// reverses `index_add`'s `nodes` -> `label_index` order.
impl Graph {
    /// Interned id of `label`. `None` means no node has ever carried it: the
    /// interner is append-only and a label is interned before any version
    /// carrying it is installed.
    pub(crate) fn label_id(&self, label: &str) -> Option<LabelId> {
        self.interner.label_id(label)
    }

    /// Interned id of property key `key`; `None` when no payload ever
    /// carried it. The one spelling of the key internment the scan
    /// predicates resolve once per walk instead of once per row.
    pub(crate) fn prop_key_id(&self, key: &str) -> Option<relate_names::PropKeyId> {
        self.interner.key_id(key)
    }

    /// The interned id of relationship type `rel_type`; `None` when no rel
    /// ever carried it. The dictionary is append-only and a type is interned
    /// before any version carrying it is installed.
    pub(crate) fn rel_type_id(&self, rel_type: &str) -> Option<RelTypeId> {
        self.interner.rel_type_id(rel_type)
    }

    /// `names` — a pattern's written type list — resolved to the interned
    /// domain once (LABS-801). The boundary a walk crosses before its
    /// per-edge loop: everything below compares [`RelTypes`]' ids, never
    /// the names.
    pub(crate) fn rel_types<T: AsRef<str>>(&self, names: &[T]) -> RelTypes {
        RelTypes::resolve(&self.interner, names)
    }

    /// [`Self::rel_types`] for a planned pattern, with the caller's
    /// token→id resolution: the planner's resolved ids (ADR-0541) are
    /// the caller's to interpret — the overlay view's arm resolves a
    /// stale `Absent` token by name (the `prop_key_id_resolved` twin
    /// for types), keeping every other token's `id_or_else` policy.
    /// The interner stays inside this module; the caller supplies only
    /// the token policy.
    pub(crate) fn rel_types_of(
        &self,
        rel: &RelPattern,
        resolve: impl Fn(&str, Token<RelTypeId>) -> Option<RelTypeId>,
    ) -> RelTypes {
        RelTypes::of_pattern_resolved(&self.interner, rel, resolve)
    }

    /// The name of interned rel-type id `tid` — the reverse of
    /// [`Self::rel_type_id`], for the consumers that hold the compiled
    /// form (the frontier NFA's transitions) and need the written name
    /// the name-keyed reads filter on. The interner's own `Arc<str>`
    /// unit, so a holder's clone is a refcount, never a copy. The id
    /// was interned before any version carried it, so a miss is a bug,
    /// not data: the interner panics by its own documented rule rather
    /// than answering a fabricated name.
    pub(crate) fn rel_type_name(&self, tid: RelTypeId) -> Arc<str> {
        self.interner.rel_type_name_arc(tid)
    }

    /// The type name shared for a VISIBLE relationship at `ts` — the
    /// dictionary's own `Arc<str>` (one refcount bump, no String build).
    /// `None` when the rel is not visible: the overlay's shared type
    /// read resolves the batch layer first, so this is the base half.
    pub(crate) fn rel_type_name_shared(&self, id: RelId, ts: u64) -> Option<Arc<str>> {
        let type_id = self
            .rels
            .get(&id)
            .and_then(|vers| visible_version(&vers, ts).map(|ver| ver.live.type_id))?;
        Some(self.rel_type_name(type_id))
    }

    /// At most `cap` ids of label `lid`'s `label_index` set, copied under one
    /// short read guard, and whether that copy took the whole set
    /// (`len <= cap`). A label with no set copies nothing, and that copy is
    /// whole.
    pub(super) fn label_index_copy(&self, lid: LabelId, cap: usize) -> (Vec<NodeId>, bool) {
        match self.indexes.label_index.get(&lid) {
            Some(set) => set.copy_capped(cap),
            None => (Vec::new(), true),
        }
    }

    /// Fill `out` with up to `chunk_size` visible node ids carrying `lid`
    /// within `[min, max]` in strictly ascending or descending `NodeId` order,
    /// advancing `*cursor` past the scanned slice. Acquires one short
    /// `label_index` guard per raw chunk, drops it, and filters under one short
    /// `nodes` guard so lock order (`nodes -> label_index`) is never reversed.
    pub(crate) fn next_label_chunk_in_bounds_at(
        &self,
        lid: LabelId,
        cursor: &mut Option<NodeId>,
        range: super::LabelIdRange,
        ts: u64,
        chunk_size: usize,
        out: &mut Vec<NodeId>,
    ) {
        out.clear();
        let step = chunk_size.max(1);
        let mut raw = Vec::with_capacity(step);
        while out.len() < step {
            raw.clear();
            {
                let Some(set) = self.indexes.label_index.get(&lid) else {
                    return;
                };
                set.fill_chunk_in_bounds(cursor, range, step, &mut raw);
            }
            if raw.is_empty() {
                return;
            }
            let guard = self.nodes_read_guard();
            for &id in &raw {
                if guard.has_label_at(id, lid, ts) {
                    out.push(id);
                }
            }
        }
    }

    /// The `offset`-th id in `lid`'s `LabelSet` (ascending or descending), or
    /// `None` if the bucket's length no longer equals `expected_len` (e.g. a
    /// concurrent commit modified the bucket) or `offset >= expected_len`.
    pub(crate) fn label_bucket_nth_id_if_len(
        &self,
        lid: LabelId,
        expected_len: usize,
        offset: usize,
        direction: super::Extremum,
    ) -> Option<NodeId> {
        let set = self.indexes.label_index.get(&lid)?;
        if set.len() != expected_len {
            return None;
        }
        set.nth_id(offset, direction)
    }

    /// Run `f` on the live record of `id`'s newest version visible at
    /// `ts` under one short `nodes` read guard; `None` when no version is
    /// visible. The one MVCC version-chain walk behind every label probe,
    /// snapshot label read, and scan-predicate check.
    pub(crate) fn with_visible_node<R>(
        &self,
        id: NodeId,
        ts: u64,
        f: impl FnOnce(&LiveNode) -> R,
    ) -> Option<R> {
        self.nodes.get(&id).and_then(|vers| {
            vers.iter()
                .rev()
                .find(|v| visible(v.xmin, v.xmax, ts))
                .map(|v| f(v.live))
        })
    }

    /// Whether `id`'s newest version visible at `ts` exists and carries
    /// label id `lid`, read under one short `nodes` read guard.
    pub(super) fn node_carries_label_at(&self, id: NodeId, lid: LabelId, ts: u64) -> bool {
        self.with_visible_node(id, ts, |live| live.has_label(&self.interner, lid))
            .unwrap_or(false)
    }

    /// The label's interned id, when anything in the store ever carried
    /// it — the one interning lookup a caller that checks the label per
    /// candidate makes (ADR-0473's prepared programs), instead of one per
    /// candidate.
    pub(crate) fn interned_label_id(&self, label: &str) -> Option<LabelId> {
        self.label_id(label)
    }

    /// Whether `id`'s version visible at `ts` carries the interned label
    /// `lid`. `None` when no version is visible.
    pub(crate) fn node_has_label_id_at(&self, id: NodeId, ts: u64, lid: LabelId) -> Option<bool> {
        self.with_visible_node(id, ts, |live| live.has_label(&self.interner, lid))
    }

    /// Filter a bounded batch of `nodes` at snapshot `ts` against `req` under a
    /// single `nodes` read guard, clearing bits in `mask` for absent or
    /// non-matching nodes.
    pub(crate) fn filter_nodes_by_labels_at(
        &self,
        nodes: &[NodeId],
        ts: u64,
        req: Option<super::LabelRequest<'_>>,
        mask: &mut crate::eval::bytecode::SelectionMask,
    ) {
        let Some(req) = req else {
            for i in 0..nodes.len() {
                mask.clear(i);
            }
            return;
        };
        let guard = self.nodes_read_guard();
        for (i, &node) in nodes.iter().enumerate() {
            if mask.is_set(i) && !guard.admits_labels_at(node, ts, req) {
                mask.clear(i);
            }
        }
    }

    /// Copy every id from `batch` whose visible version at `ts` does NOT carry
    /// any interned label in `prior_lids` into `out`, under a single `nodes`
    /// read guard.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn filter_not_in_prior_labels_at(
        &self,
        batch: &[NodeId],
        ts: u64,
        prior_lids: &[Option<LabelId>],
        out: &mut Vec<NodeId>,
    ) {
        out.clear();
        if prior_lids.iter().all(Option::is_none) {
            out.extend_from_slice(batch);
            return;
        }
        let interner = &self.interner;
        let guard = self.nodes.read_guard();
        for &id in batch {
            let seen = guard
                .get(&id)
                .and_then(|vers| visible_version(vers, ts))
                .is_some_and(|v| {
                    prior_lids
                        .iter()
                        .any(|lid| lid.is_some_and(|l| v.live.has_label(interner, l)))
                });
            if !seen {
                out.push(id);
            }
        }
    }

    /// Ids of the nodes whose version visible at `ts` carries `label`,
    /// ascending. The label's `label_index` set is copied under one short
    /// guard, dropped, and all candidates are then filtered under one batched
    /// `nodes` read guard against the already-interned label id, so no two
    /// guards are held at once and no candidate re-interns the label string.
    pub(crate) fn node_ids_with_label_at(&self, label: &str, ts: u64) -> Vec<NodeId> {
        let Some(lid) = self.label_id(label) else {
            return Vec::new();
        };
        let (candidates, _) = self.label_index_copy(lid, usize::MAX);
        if candidates.is_empty() {
            return candidates;
        }
        let guard = self.nodes_read_guard();
        candidates
            .into_iter()
            .filter(|&id| guard.has_label_at(id, lid, ts))
            .collect()
    }

    /// Ids of the relationships of type `rel_type` visible at `ts`,
    /// ascending: one pass that reads each relationship's versions once and
    /// compares interned type ids, building no type string.
    pub(crate) fn rel_ids_of_type_at(&self, rel_type: &str, ts: u64) -> Vec<RelId> {
        let Some(type_id) = self.rel_type_id(rel_type) else {
            return Vec::new();
        };
        let mut ids = Vec::new();
        self.rels.for_each(|id, vers| {
            let matches = vers
                .iter()
                .rev()
                .find(|v| visible(v.xmin, v.xmax, ts))
                .is_some_and(|v| v.live.type_id == type_id);
            if matches {
                ids.push(id);
            }
        });
        ids.sort_unstable();
        ids
    }
}

#[cfg(test)]
mod model_check;
#[cfg(test)]
mod tests;
