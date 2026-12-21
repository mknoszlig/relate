//! Point reads of one node or relationship through the write overlay: a
//! scratch deletion hides the element, a scratch copy answers for it, and
//! otherwise the snapshot at `snapshot_ts` does.

use std::sync::Arc;

use relate_core::{Node, NodeId, RelId, Relationship, Result, Value};
use relate_ir::Direction;
use relate_names::{PropKeyId, Token};

use super::{ExecGraph, WriteScratch};
use crate::store::ValueRef;

/// One candidate node as the scan-predicate check reads it: the write
/// scratch's materialized copy (string-keyed), or the snapshot's live
/// record (interned ids). The two arms carry the same facts — labels and
/// one-slot property reads — each keyed the way its storage is keyed, so
/// the predicate evaluation is spelled once over both.
pub(crate) enum ScanNode<'a> {
    Scratch(&'a Node),
    Live(&'a crate::store::LiveNode, &'a crate::store::Interner),
}

impl ScanNode<'_> {
    /// Whether the node carries `label`, by the interned `lid` on the
    /// live record and by the string on the scratch copy.
    pub(crate) fn has_label(&self, label: &str, lid: Option<relate_names::LabelId>) -> bool {
        match self {
            Self::Scratch(n) => n.labels().iter().any(|l| l == label),
            Self::Live(live, interner) => lid.is_some_and(|lid| live.has_label(interner, lid)),
        }
    }

    /// The node's `key` property, null when absent — the same read
    /// `eval::prop` makes of a bound node, resolved through the interned
    /// `kid` on the live record and the string on the scratch copy.
    pub(crate) fn prop(&self, key: &str, kid: Option<PropKeyId>) -> Value {
        match self {
            Self::Scratch(n) => n.properties().get(key).cloned().unwrap_or(Value::Null),
            Self::Live(live, _) => kid
                .and_then(|kid| live.props.view().get(kid))
                .map_or(Value::Null, |v| v.to_owned()),
        }
    }

    /// The node's `key` property by reference, `None` when absent — the
    /// borrowed form of [`ScanNode::prop`] for the reads that only
    /// inspect the value (the temporal construction borrows its argument,
    /// the padded-ISO fast path parses a `&str`), so the per-candidate
    /// gate never clones the stored string. The caller's `check` closure
    /// runs inside the one store read the gate opened, so the borrow
    /// outlives the check.
    pub(crate) fn prop_value(&self, key: &str, kid: Option<PropKeyId>) -> Option<ValueRef<'_>> {
        match self {
            Self::Scratch(n) => n.properties().get(key).map(ValueRef::from),
            Self::Live(live, _) => kid.and_then(|kid| live.props.view().get(kid)),
        }
    }
}

/// What the overlay scratch says about one element (ADR-0016). Every point
/// read below starts from this prologue: a scratch deletion hides the
/// element, a scratch copy answers for it, and scratch silence falls
/// through to the committed snapshot at `snapshot_ts`.
enum ScratchAnswer<T> {
    /// The scratch deleted the element: the read answers "gone".
    Deleted,
    /// The scratch holds the element's copy, which answered the read.
    Answered(T),
    /// The scratch says nothing: read the snapshot.
    Snapshot,
}

impl<T> ScratchAnswer<T> {
    /// Resolve the prologue into the read's answer: `deleted` when the
    /// scratch hid the element, the scratch copy's answer when it spoke,
    /// and `snapshot()` otherwise.
    fn resolve(self, deleted: T, snapshot: impl FnOnce() -> T) -> T {
        match self {
            Self::Deleted => deleted,
            Self::Answered(answer) => answer,
            Self::Snapshot => snapshot(),
        }
    }
}

impl ExecGraph<'_> {
    /// The node side of the visibility prologue: `read` answers from the
    /// scratch's copy of `id` when it holds one.
    fn node_prologue<T>(&self, id: NodeId, read: impl FnOnce(&Node) -> T) -> ScratchAnswer<T> {
        if let Some(cell) = self.scratch {
            let s = cell.borrow();
            if s.batch.deleted_nodes.contains(&id) {
                return ScratchAnswer::Deleted;
            }
            if let Some(n) = s.batch.nodes.get(&id) {
                return ScratchAnswer::Answered(read(n));
            }
        }
        ScratchAnswer::Snapshot
    }

    /// The relationship side of the visibility prologue: `read` answers
    /// from the scratch's copy of `id` when it holds one.
    fn rel_prologue<T>(
        &self,
        id: RelId,
        read: impl FnOnce(&Relationship) -> T,
    ) -> ScratchAnswer<T> {
        if let Some(cell) = self.scratch {
            let s = cell.borrow();
            if s.batch.deleted_rels.contains(&id) {
                return ScratchAnswer::Deleted;
            }
            if let Some(r) = s.batch.rels.get(&id) {
                return ScratchAnswer::Answered(read(r));
            }
        }
        ScratchAnswer::Snapshot
    }

    pub fn node(&self, id: NodeId) -> Option<Node> {
        self.node_prologue(id, |n| Some(n.clone()))
            .resolve(None, || self.base.node_at(id, self.snapshot_ts()))
    }

    /// Existence check without materializing the node. The profiled hot path
    /// (`node` clones the full `Node` — labels + property map) makes this the
    /// common-case read in a write statement; callers that only need to know
    /// a node is present must not pay for its properties.
    pub fn node_exists(&self, id: NodeId) -> bool {
        self.node_prologue(id, |_| true)
            .resolve(false, || self.base.node_visible_at(id, self.snapshot_ts()))
    }

    /// Label ids without materializing properties. Returns owned label
    /// strings; callers that only compare labels pay no property map clone.
    pub fn node_labels(&self, id: NodeId) -> Option<Vec<String>> {
        self.node_prologue(id, |n| Some(n.labels().to_vec()))
            .resolve(None, || self.base.node_labels_at(id, self.snapshot_ts()))
    }

    pub fn rel(&self, id: RelId) -> Option<Relationship> {
        self.rel_prologue(id, |r| Some(r.clone()))
            .resolve(None, || self.base.rel_at(id, self.snapshot_ts()))
    }

    pub(crate) fn refreshed_node(&self, id: NodeId) -> Option<Node> {
        match self.node_prologue(id, Clone::clone) {
            ScratchAnswer::Deleted => Some(Node::new(
                id,
                Arc::new(Vec::new()),
                crate::store::empty_properties(),
            )),
            ScratchAnswer::Answered(fresh) => Some(fresh),
            ScratchAnswer::Snapshot => None,
        }
    }

    pub(crate) fn refreshed_rel(
        &self,
        id: RelId,
        start: NodeId,
        end: NodeId,
        rel_type: &str,
    ) -> Option<Relationship> {
        match self.rel_prologue(id, Clone::clone) {
            ScratchAnswer::Deleted => Some(Relationship::new(
                id,
                start,
                end,
                rel_type.to_string(),
                crate::store::empty_properties(),
            )),
            ScratchAnswer::Answered(fresh) => Some(fresh),
            ScratchAnswer::Snapshot => None,
        }
    }

    pub fn rel_ends(&self, id: RelId) -> Option<(NodeId, NodeId)> {
        self.rel_prologue(id, |r| Some((r.start, r.end)))
            .resolve(None, || self.base.rel_ends_at(id, self.snapshot_ts()))
    }

    pub fn hop(&self, current: NodeId, rid: RelId, dir: Direction) -> Option<NodeId> {
        let (start, end) = self.rel_ends(rid)?;
        crate::store::hop_other(current, start, end, dir)
    }

    /// One past the largest node id this view can show: committed ids are
    /// below the graph's counter, and a write view's scratch-created ids
    /// come from the scratch's own counter (seeded from the graph's, then
    /// advanced independently), so the bound is the larger of the two. A
    /// dense per-node table sized to it never misses a node.
    pub(crate) fn node_id_bound(&self) -> NodeId {
        self.id_bound(self.base.next_node_id(), |s| &s.node_id_alloc)
    }

    /// The relationship half of [`Self::node_id_bound`].
    pub(crate) fn rel_id_bound(&self) -> RelId {
        self.id_bound(self.base.next_rel_id(), |s| &s.rel_id_alloc)
    }

    /// Whether `id` names a node a committed write deleted before this
    /// view's snapshot (an earlier `CALL { … } IN TRANSACTIONS` batch): an
    /// id the allocators issued that the view no longer shows and the
    /// current batch did not delete. A non-issued id is a broken payload,
    /// never a deleted node.
    pub(crate) fn is_committed_deleted_node(&self, id: NodeId) -> bool {
        (0..self.node_id_bound()).contains(&id)
            && matches!(self.node_prologue(id, |_| ()), ScratchAnswer::Snapshot)
            && !self.base.node_visible_at(id, self.snapshot_ts())
    }

    /// The relationship half of [`Self::is_committed_deleted_node`].
    pub(crate) fn is_committed_deleted_rel(&self, id: RelId) -> bool {
        (0..self.rel_id_bound()).contains(&id)
            && matches!(self.rel_prologue(id, |_| ()), ScratchAnswer::Snapshot)
            && !self.base.rel_visible_at(id, self.snapshot_ts())
    }

    fn id_bound(
        &self,
        committed: i64,
        alloc: impl FnOnce(&WriteScratch) -> &std::sync::atomic::AtomicU64,
    ) -> i64 {
        match self.scratch {
            None => committed,
            Some(cell) => {
                let scratch = alloc(&cell.borrow()).load(std::sync::atomic::Ordering::Relaxed);
                committed
                    .max(i64::try_from(scratch).expect("the scratch id counter stops at i64::MAX"))
            }
        }
    }

    /// Plan-time label cardinality estimate (ADR-0218), forwarded for the
    /// exec layer's pattern-start estimates (ADR-0351).
    pub fn label_count(&self, label: &str) -> u64 {
        self.base.label_count(label)
    }

    /// Existence check without materializing the relationship.
    pub fn rel_exists(&self, id: RelId) -> bool {
        self.rel_prologue(id, |_| true)
            .resolve(false, || self.base.rel_visible_at(id, self.snapshot_ts()))
    }

    /// The type name shared (`Arc<str>` — one refcount bump off the
    /// store's interned name; the batch record's copy is the only
    /// allocation, and only when the rel is scratch). The selector's
    /// per-walk type reads ride this, never the `String` clone.
    pub fn rel_type_shared(&self, id: RelId) -> Option<Arc<str>> {
        self.rel_prologue(id, |r| Some(Arc::from(r.rel_type())))
            .resolve(None, || {
                self.base.rel_type_name_shared(id, self.snapshot_ts())
            })
    }

    /// Type name without materializing the relationship's property map.
    pub fn rel_type(&self, id: RelId) -> Option<String> {
        self.rel_prologue(id, |r| Some(r.rel_type().to_string()))
            .resolve(None, || {
                self.base
                    .rel_stub_at(id, self.snapshot_ts())
                    .map(|r| r.rel_type().to_string())
            })
    }

    pub fn node_stub(&self, id: NodeId) -> Option<Node> {
        self.node_prologue(id, |n| {
            Some(Node::new(
                n.id,
                Arc::clone(n.labels_arc()),
                crate::store::empty_properties(),
            ))
        })
        .resolve(None, || self.base.node_stub_at(id, self.snapshot_ts()))
    }

    pub fn rel_stub(&self, id: RelId) -> Option<Relationship> {
        self.rel_prologue(id, |r| {
            Some(Relationship::new(
                r.id,
                r.start,
                r.end,
                r.rel_type().to_string(),
                crate::store::empty_properties(),
            ))
        })
        .resolve(None, || self.base.rel_stub_at(id, self.snapshot_ts()))
    }

    pub fn node_prop(&self, id: NodeId, key: &str) -> Option<Value> {
        self.node_prologue(id, |n| n.properties().get(key).cloned())
            .resolve(None, || self.base.node_prop_at(id, self.snapshot_ts(), key))
    }

    /// The plan token as this view must read it — the one rebase policy
    /// every token domain reads (ADR-0541 × ADR-0210): an `Absent` token
    /// records a plan-time fact, the store had never interned the name,
    /// and a `CALL { … } IN TRANSACTIONS` statement's own batch commits
    /// intern names mid-statement, after the plan resolved them but
    /// before its later parts read. A scratch rebased past this view's
    /// admission pin — the state only those mid-statement commits
    /// produce — therefore turns `Absent` into `Unresolved`, so the
    /// caller's by-name lookup answers it; every other view keeps the
    /// plan's answer (a view reading at its own pin cannot see data
    /// committed after it). `Id` passes through: the interner is
    /// append-only, so a plan-time id stays the name's id. The label
    /// twin of this re-check is [`Self::node_has_uninterned_label`].
    pub(crate) fn live_token<K>(&self, token: Token<K>) -> Token<K> {
        match token {
            Token::Absent if self.snapshot_ts() != self.pinned_ts => Token::Unresolved,
            other => other,
        }
    }

    /// The store id a plan-resolved property-key token names (ADR-0541):
    /// the token through [`Self::live_token`]'s rebase policy, then the
    /// documented `Token::id_or_else` dispatch with the base's by-name
    /// lookup.
    pub(crate) fn prop_key_id_resolved(
        &self,
        text: &str,
        token: Token<PropKeyId>,
    ) -> Option<PropKeyId> {
        self.live_token(token)
            .id_or_else(|| self.base.prop_key_id(text))
    }

    /// [`Self::node_prop`] reading a plan-resolved key: no interner lookup
    /// per call on the snapshot arm. An `Unresolved` key resolves by name
    /// through [`Self::prop_key_id_resolved`] and an `Absent` one answers `None` without a store
    /// read — unless the scratch was rebased past this view's pin
    /// ([`Self::prop_key_id_resolved`]); the scratch arm is string-keyed
    /// either way.
    pub(crate) fn node_prop_resolved(
        &self,
        id: NodeId,
        (name, token): &relate_names::NamedToken<PropKeyId>,
    ) -> Option<Value> {
        name.with_str(|text| {
            self.node_prologue(id, |n| n.properties().get(text).cloned())
                .resolve(None, || {
                    self.prop_key_id_resolved(text, *token)
                        .and_then(|kid| self.node_prop_snapshot(id, kid))
                })
        })
    }

    /// [`Self::node_prop_resolved`] compared with `want` under
    /// [`Value::eq_non_null`], without building an owned value on the
    /// snapshot arm: `false` for a missing node or key. The one admission
    /// read of a property-map match.
    pub(crate) fn node_prop_eq(
        &self,
        id: NodeId,
        key: &relate_names::NamedToken<PropKeyId>,
        want: &Value,
    ) -> bool {
        let (name, token) = key;
        name.with_str(|text| {
            self.node_prologue(id, |n| {
                n.properties()
                    .get(text)
                    .is_some_and(|v| v.eq_non_null(want))
            })
            .resolve(false, || {
                let Some(kid) = self.prop_key_id_resolved(text, *token) else {
                    return false;
                };
                let store = self.resolved_store().map(|store| store.as_ref());
                self.base
                    .node_prop_eq_row(store, id, self.snapshot_ts(), kid, want)
                    .unwrap_or_else(|| {
                        self.node_prop_snapshot(id, kid)
                            .is_some_and(|stored| stored.eq_non_null(want))
                    })
            })
        })
    }

    /// One snapshot property read through the statement-resolved store
    /// (ADR-0665 A/B): the store handle resolves once per statement, so a
    /// read pays one `carries` check and one `point` dispatch — the
    /// per-read gate's resolution is not paid here. The seam's one
    /// resolution (`point_through`) answers: a declined key and a store
    /// miss both fall to the compact records.
    fn node_prop_snapshot(&self, id: NodeId, kid: PropKeyId) -> Option<Value> {
        self.base.point_through(
            self.resolved_store().map(|store| store.as_ref()),
            self.snapshot_ts(),
            id,
            kid,
        )
    }

    /// Batched property read for candidate nodes `ids` and plan-resolved `(name, token)`.
    ///
    /// If an uncommitted write overlay exists, reads fall back directly through
    /// scratch and MVCC row records to ensure uncommitted updates are never bypassed.
    /// Otherwise dispatches to the resolved attached store when available and carried.
    pub(crate) fn node_prop_batch(
        &self,
        ids: &[NodeId],
        (name, token): &relate_names::NamedToken<PropKeyId>,
        out: &mut [Option<Value>],
    ) {
        assert_eq!(
            ids.len(),
            out.len(),
            "ids and out lengths must match for node_prop_batch"
        );
        name.with_str(|text| {
            if self.has_write_overlay() {
                for (i, &id) in ids.iter().enumerate() {
                    out[i] = self.node_prop(id, text);
                }
                return;
            }
            if let Some(kid) = self.prop_key_id_resolved(text, *token) {
                self.base.point_batch_through(
                    self.resolved_store().map(|store| store.as_ref()),
                    self.snapshot_ts(),
                    ids,
                    kid,
                    out,
                );
            } else {
                out.fill(None);
            }
        });
    }

    /// [`Self::node_prop_batch`] for every key of `keys`, into the matching
    /// buffer of `outs` (each `ids.len()` long): the records are opened
    /// once for the whole batch ([`Graph::point_batches_through`]).
    pub(crate) fn node_prop_batches(
        &self,
        ids: &[NodeId],
        keys: &[relate_names::NamedToken<PropKeyId>],
        outs: &mut [Vec<Option<Value>>],
        home: &mut crate::graph::ViewScratch,
    ) {
        assert_eq!(keys.len(), outs.len(), "one out buffer per key");
        if self.has_write_overlay() {
            for (key, out) in keys.iter().zip(outs.iter_mut()) {
                self.node_prop_batch(ids, key, out);
            }
            return;
        }
        let kids: Vec<Option<PropKeyId>> = keys
            .iter()
            .map(|(name, token)| name.with_str(|text| self.prop_key_id_resolved(text, *token)))
            .collect();
        self.base.point_batches_through(
            self.resolved_store().map(|store| store.as_ref()),
            self.snapshot_ts(),
            ids,
            &kids,
            outs,
            home,
        );
    }

    /// One property of `ids` gathered into a typed column
    /// ([`crate::store::gather`]). Declines (`None`) under an uncommitted
    /// write overlay, for a key no record holds, and when an attached store
    /// carries the key, so callers fall back to `node_prop_batch`.
    pub(crate) fn node_prop_gather<T: crate::store::Fixed>(
        &self,
        ids: &[NodeId],
        key: &relate_names::NamedToken<PropKeyId>,
    ) -> Option<crate::store::Gathered<T>> {
        self.with_packed_key(key, |store, ts, kid| {
            self.base.gather_through(store, ts, ids, kid)
        })
    }

    /// One property of `ids` gathered into string blocks borrowed from the
    /// records ([`crate::store::StrBlock`]); declines (`None`) exactly where
    /// [`Self::node_prop_gather`] does.
    pub(crate) fn node_prop_str_blocks(
        &self,
        ids: &[NodeId],
        key: &relate_names::NamedToken<PropKeyId>,
        read: impl FnMut(usize, &crate::store::StrBlock<'_>),
    ) -> Option<()> {
        self.with_packed_key(key, |store, ts, kid| {
            self.base
                .visit_str_blocks_through(store, ts, ids, kid, read)
        })
    }

    /// The preamble the packed reads share: runs `read(store, snapshot ts,
    /// key id)` unless a write overlay is open or the key is unknown, in
    /// which case it declines (`None`).
    fn with_packed_key<R>(
        &self,
        (name, token): &relate_names::NamedToken<PropKeyId>,
        read: impl FnOnce(Option<&dyn crate::PropStore>, u64, PropKeyId) -> Option<R>,
    ) -> Option<R> {
        if self.has_write_overlay() {
            return None;
        }
        name.with_str(|text| {
            let kid = self.prop_key_id_resolved(text, *token)?;
            read(
                self.resolved_store().map(|store| store.as_ref()),
                self.snapshot_ts(),
                kid,
            )
        })
    }

    /// [`Graph::visit_slots_through`] for one property of `ids`; declines
    /// (`None`) exactly where [`Self::node_prop_gather`] does.
    pub(crate) fn node_prop_visit(
        &self,
        ids: &[NodeId],
        key: &relate_names::NamedToken<PropKeyId>,
        visit: impl FnMut(usize, crate::store::Slot<'_>),
    ) -> Option<()> {
        self.with_packed_key(key, |store, ts, kid| {
            self.base.visit_slots_through(store, ts, ids, kid, visit)
        })
    }

    /// Vectorized range/comparison filter over `ids` and active bits in `mask`.
    ///
    /// When an uncommitted write overlay is present or the store declines, returns `None`
    /// so callers fall back cleanly to `node_prop_batch` and exact Cypher 3VL evaluation.
    pub(crate) fn node_filter_range(
        &self,
        ids: &[NodeId],
        (name, token): &relate_names::NamedToken<PropKeyId>,
        op: relate_ir::BinaryOp,
        lit: &Value,
        mask: &mut [u64],
    ) -> Option<()> {
        if self.has_write_overlay() {
            return None;
        }
        name.with_str(|text| {
            let kid = self.prop_key_id_resolved(text, *token)?;
            self.base.filter_range_through(
                self.resolved_store().map(|store| store.as_ref()),
                self.snapshot_ts(),
                ids,
                kid,
                op,
                lit,
                mask,
            )
        })
    }

    /// Folds (min/max/count) over `ids` matching active bits in `mask`.
    /// Declines (`None`) when an uncommitted write overlay is present or the store declines.
    #[allow(dead_code)]
    pub(crate) fn node_folds_masked(
        &self,
        ids: &[NodeId],
        mask: &[u64],
        (name, token): &relate_names::NamedToken<PropKeyId>,
        wants: &[crate::graph::PropFold],
    ) -> Option<Vec<Value>> {
        if self.has_write_overlay() {
            return None;
        }
        name.with_str(|text| {
            let kid = self.prop_key_id_resolved(text, *token)?;
            self.base.folds_masked_through(
                self.resolved_store().map(|store| store.as_ref()),
                self.snapshot_ts(),
                ids,
                mask,
                kid,
                wants,
            )
        })
    }

    /// True when every node active in `mask` has a non-null value for `prop`
    /// (requires no uncommitted write overlay).
    pub(crate) fn all_masked_prop_non_null(
        &self,
        ids: &[NodeId],
        mask: &crate::eval::bytecode::SelectionMask,
        (name, token): &relate_names::NamedToken<PropKeyId>,
    ) -> bool {
        if self.has_write_overlay() {
            return false;
        }
        name.with_str(|text| {
            let Some(kid) = self.prop_key_id_resolved(text, *token) else {
                return false;
            };
            self.base.all_masked_prop_non_null_through(
                self.resolved_store().map(|store| store.as_ref()),
                self.snapshot_ts(),
                ids,
                mask,
                kid,
            )
        })
    }

    /// Grouped frequency counts over `ids` matching active bits in `mask`.
    /// Declines (`None`) when an uncommitted write overlay is present or the store declines.
    #[allow(dead_code)]
    pub(crate) fn node_grouped_counts_masked(
        &self,
        ids: &[NodeId],
        mask: &[u64],
        (name, token): &relate_names::NamedToken<PropKeyId>,
    ) -> Option<Vec<(Value, u64)>> {
        if self.has_write_overlay() {
            return None;
        }
        name.with_str(|text| {
            let kid = self.prop_key_id_resolved(text, *token)?;
            self.base.grouped_counts_masked_through(
                self.resolved_store().map(|store| store.as_ref()),
                self.snapshot_ts(),
                ids,
                mask,
                kid,
            )
        })
    }

    /// [`Self::node_prop_resolved`] for a relationship.
    pub(crate) fn rel_prop_resolved(
        &self,
        id: RelId,
        (name, token): &relate_names::NamedToken<PropKeyId>,
    ) -> Option<Value> {
        name.with_str(|text| {
            self.rel_prologue(id, |r| r.properties().get(text).cloned())
                .resolve(None, || {
                    self.prop_key_id_resolved(text, *token)
                        .and_then(|kid| self.base.rel_prop_id_at(id, self.snapshot_ts(), kid))
                })
        })
    }

    /// The label check for a name the store never interned (`Absent`, or an
    /// interned id missing): no committed node carries it, so only a write
    /// overlay can, by string — `None` for an invisible node.
    pub(crate) fn node_has_uninterned_label(&self, id: NodeId, label: &str) -> Option<bool> {
        if self.has_write_overlay() {
            self.node_has_label(id, label)
        } else {
            Some(false)
        }
    }

    /// The scan-predicate gate's one candidate read: `check` sees the
    /// candidate as a [`ScanNode`] — the scratch copy when the overlay
    /// holds one, else the snapshot's visible live record — and its
    /// verdict settles the candidate. An invisible or scratch-deleted
    /// node rejects without `check` running, the same verdict
    /// `node_exists`-gated paths give.
    pub(crate) fn node_scan_check(
        &self,
        id: NodeId,
        check: impl Fn(ScanNode<'_>) -> Result<bool>,
    ) -> Result<bool> {
        self.node_prologue(id, |n| check(ScanNode::Scratch(n)))
            .resolve(Ok(false), || {
                self.base
                    .with_visible_node(id, self.snapshot_ts(), |live| {
                        check(ScanNode::Live(live, self.base.interner()))
                    })
                    .unwrap_or(Ok(false))
            })
    }

    pub fn rel_prop(&self, id: RelId, key: &str) -> Option<Value> {
        self.rel_prologue(id, |r| r.properties().get(key).cloned())
            .resolve(None, || self.base.rel_prop_at(id, self.snapshot_ts(), key))
    }

    pub fn node_prop_keys(&self, id: NodeId) -> Vec<String> {
        self.node_prologue(id, |n| n.properties().keys().cloned().collect())
            .resolve(Vec::new(), || {
                self.base.node_prop_keys_at(id, self.snapshot_ts())
            })
    }

    pub fn rel_prop_keys(&self, id: RelId) -> Vec<String> {
        self.rel_prologue(id, |r| r.properties().keys().cloned().collect())
            .resolve(Vec::new(), || {
                self.base.rel_prop_keys_at(id, self.snapshot_ts())
            })
    }
}
