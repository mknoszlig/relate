//! The graph's logical-byte accounting (ADR-0042, ADR-0202): the
//! live-size oracle, the redo-batch admission estimates, and the charge
//! helpers every mutation seam rides. Split out of `graph/mod.rs` (LABS-677).

use std::sync::Arc;

use relate_core::{NodeId, RelId};

use super::*;

pub(super) mod adjacency;
pub(super) mod adjacency_sim;

impl Graph {
    /// Live graph + index logical bytes (ADR-0042, ADR-0202).
    pub fn used_bytes(&self) -> u64 {
        self.used_bytes
            .load(Ordering::Relaxed)
            .saturating_add(self.interner.bytes())
    }

    /// Full walk of retained versions, adjacency, and the interner
    /// (test / `rebuild_indexes` oracle).
    pub fn accounted_bytes(&self) -> u64 {
        self.structure_bytes().saturating_add(self.interner.bytes())
    }

    pub(super) fn structure_bytes(&self) -> u64 {
        let charge = self.index_charge();
        let mut n = 0u64;
        n = n.saturating_add(self.nodes.array_bytes());
        n = n.saturating_add(shard::sum_slots(
            &self.nodes,
            || (),
            |(), vers| self.node_slot_bytes(&charge, vers),
        ));
        n = n.saturating_add(self.rels.array_bytes());
        n = n.saturating_add(shard::sum_slots(
            &self.rels,
            || (),
            |(), vers| Self::rel_slot_bytes(vers),
        ));
        // Each side's slot arrays and retained delta entries, and the sealed
        // arenas (ADR-0551 / ADR-0599) — the arena bytes, the 12-byte
        // entries, the tombstones, and the dense span tables that index
        // them — the term the heap census reads as `slot_bytes`.
        for side in [self.out_side(), self.in_side()] {
            n = n.saturating_add(side.delta().array_bytes());
            side.delta()
                .for_each(|_id, adj| n = n.saturating_add(adj.floor_bytes()));
        }
        n = n.saturating_add(self.sealed_floor());
        // LABS-351 / LABS-370: the degree histograms and the count
        // bundle's charged maps are retained structure — the recount
        // oracle must include them or the incremental entry charges
        // drift from it (the #398 lesson). Each family's term lives
        // with the family (graph/degree_stats.rs,
        // graph/count_state.rs) and composes here, at the oracle's
        // one site, beside the constraint-key term.
        n = n.saturating_add(self.degree_stats_structure_bytes());
        n = n.saturating_add(self.count_state_structure_bytes());
        // ADR-0439: the committed constraint-key map is retained structure
        // too; it carries the bytes each entry was charged, so the recount
        // and the incremental charge cannot drift.
        n = n.saturating_add(self.constraint_keys_structure_bytes());
        n
    }

    /// One node slot's retained bytes: its version chain and every version's
    /// record account.
    fn node_slot_bytes(&self, charge: &crate::memory::IndexCharge, vers: &Chain<LiveNode>) -> u64 {
        let mut bytes = crate::memory::chain_bytes(vers.shape(), node_version_stride());
        for v in vers.iter() {
            bytes = bytes.saturating_add(crate::memory::live_node_account_live(
                v.live,
                &self.interner,
                charge,
            ));
        }
        bytes
    }

    /// One relationship slot's retained bytes.
    fn rel_slot_bytes(vers: &Chain<LiveRel>) -> u64 {
        let mut bytes = crate::memory::chain_bytes(vers.shape(), rel_version_stride());
        for v in vers.iter() {
            bytes = bytes.saturating_add(crate::memory::live_rel_account_live(v.live));
        }
        bytes
    }

    pub fn recompute_used(&self) {
        self.used_bytes
            .store(self.structure_bytes(), Ordering::Relaxed);
    }

    /// The committed dense id spans — a group admission walk's seed
    /// ([`DenseSpans`](crate::memory::DenseSpans)): its first slot
    /// estimates against these and the walk carries the values each
    /// admitted slot advanced them to. Every dense span the admission
    /// estimate prices rides here: the node and relationship slot arrays,
    /// the adjacency tier's two directions, and the sealed span table's
    /// two.
    #[doc(hidden)]
    pub fn dense_spans(&self) -> crate::memory::DenseSpans {
        crate::memory::DenseSpans {
            node: self.nodes.span(),
            rel: self.rels.span(),
            adj_out: self.out_side().delta().span(),
            adj_in: self.in_side().delta().span(),
            sealed_out: self.out_side().sealed().span(),
            sealed_in: self.in_side().sealed().span(),
        }
    }

    /// Live-size delta of `ops`, its spill reported separately
    /// ([`RedoDelta::spill`](crate::memory::RedoDelta::spill)). Nodes are
    /// accounted under the charge in force after `ops`; when that differs
    /// from the current charge (DDL in the batch), every retained version —
    /// including ones `ops` tombstone — is moved from the old charge to the
    /// new one. A delete keeps its record until GC, so it adds nothing. A
    /// copy-on-write set adds the new version.
    ///
    /// The one single-record entry point: it seeds from the committed spans
    /// and derives the ADR-0439 term itself, so no caller re-spells that
    /// order — a caller holding a seed (the group admission walk) instead
    /// passes its own term to [`Graph::estimate_redo_delta_with_constraint_growth`].
    #[doc(hidden)]
    pub fn estimate_redo_delta(&self, ops: &[RedoOp]) -> crate::memory::RedoDelta {
        let growth = self.estimate_constraint_key_entry_growth(ops);
        self.estimate_redo_delta_with_constraint_growth(ops, growth, self.dense_spans())
            .0
    }

    /// [`Graph::estimate_redo_delta`] with the constraint-key entry-growth
    /// term and the dense-span seed supplied by the caller. The group-commit
    /// admission loop classifies each slot once and passes the delta its walk
    /// produced, so the slot's ops are not re-classified here (ADR-0439).
    /// `spans` is the seed — the walk's advanced dense spans for a group (its
    /// slots price against what the group already reserved), the committed
    /// ones for a single-record caller — and the advanced spans come back OUT
    /// beside the delta, never written through the seed: the caller keeps them
    /// only for an accepted slot, so a refused estimate leaves no phantom rung
    /// behind.
    #[doc(hidden)]
    pub fn estimate_redo_delta_with_constraint_growth(
        &self,
        ops: &[RedoOp],
        constraint_growth: i64,
        spans: crate::memory::DenseSpans,
    ) -> (crate::memory::RedoDelta, crate::memory::DenseSpans) {
        let before = self.index_charge();
        let after = self.charge_after_ops(ops);
        let (
            crate::memory::RedoDelta {
                total: mut delta,
                mut spill,
            },
            chain,
        ) = crate::memory::estimate_redo_delta(
            &self.interner,
            ops,
            |id| self.node_uncached(id),
            |id| self.rel_props(id),
            |id| self.node_chain_shape(id),
            |id| self.rel_chain_shape(id),
            |s| crate::memory::chain_bytes(s, node_version_stride()),
            |s| crate::memory::chain_bytes(s, rel_version_stride()),
            spans,
            &after,
        );
        let (adj, adj_spans) = self.estimate_adj_delta(ops, &spans);
        delta += adj.refusable + adj.spill;
        spill += adj.spill;
        delta += self.estimate_intern_delta(ops);
        // LABS-370 (security follow-up): the count family's entry growth
        // is committed structure too — an oversized-label write must be
        // rejected at admission, not after its entries land past the cap
        // (graph/degree_stats.rs owns the term).
        delta += self.estimate_stats_entry_growth(ops);
        // ADR-0439: a constrained write's new entries are committed
        // structure too — refused at admission, never after they land. The
        // caller supplies the term: derived by
        // [`Graph::estimate_constraint_key_entry_growth`] for a single-record
        // caller,
        // or the delta the group admission walk already computed.
        delta += constraint_growth;
        if before.as_ref() != &after {
            // The live record is priced under both charges, never
            // materialized: the estimate must stay a pure read, and
            // `to_node` now builds a set's shared label strings on first
            // hand-out, whose insertion charges the interner's byte account
            // — a charge the estimate would then attribute to the batch.
            // The two accounts end in the same `account_parts`, so their
            // difference is unchanged.
            self.nodes.for_each(|_id, vers| {
                for v in vers.iter() {
                    delta += crate::memory::live_node_account_live(v.live, &self.interner, &after)
                        as i64
                        - crate::memory::live_node_account_live(v.live, &self.interner, &before)
                            as i64;
                }
            });
        }
        (
            crate::memory::RedoDelta {
                total: delta,
                spill,
            },
            // The one merge of the two advances: the chain spans from the
            // memory walk, the adjacency and sealed spans from this one — a
            // seed advanced by every dense-span family the estimate prices,
            // each walk owning exactly its fields.
            crate::memory::DenseSpans {
                node: chain.node,
                rel: chain.rel,
                adj_out: adj_spans.adj_out,
                adj_in: adj_spans.adj_in,
                sealed_out: adj_spans.sealed_out,
                sealed_in: adj_spans.sealed_in,
            },
        )
    }

    fn estimate_intern_delta(&self, ops: &[RedoOp]) -> i64 {
        // Three dictionaries, three seen sets (ADR-0900): a label name, a
        // rel-type name and a key name are separate interned strings even
        // when spelled the same, so each is charged against its own
        // dictionary's ids. A name already in its dictionary must not be
        // charged again — the shared interner no longer holds every kind,
        // so each kind probes its own.
        let mut seen_labels = HashSet::new();
        let mut seen_rel_types = HashSet::new();
        let mut seen_keys = HashSet::new();
        let extra = std::cell::Cell::new(0i64);
        let mut consider_label = |s: &str| {
            charge_intern(
                &mut seen_labels,
                s,
                || self.interner.label_id(s).is_some(),
                &extra,
            )
        };
        let mut consider_rel_type = |s: &str| {
            charge_intern(
                &mut seen_rel_types,
                s,
                || self.interner.rel_type_id(s).is_some(),
                &extra,
            )
        };
        let mut consider_key = |s: &str| {
            charge_intern(
                &mut seen_keys,
                s,
                || self.interner.key_id(s).is_some(),
                &extra,
            )
        };
        for op in ops {
            match op {
                RedoOp::CreateNode {
                    labels, properties, ..
                } => {
                    for label in labels.iter() {
                        consider_label(label);
                    }
                    for key in properties.keys() {
                        consider_key(key);
                    }
                }
                RedoOp::CreateRel {
                    rel_type,
                    properties,
                    ..
                } => {
                    consider_rel_type(rel_type);
                    for key in properties.keys() {
                        consider_key(key);
                    }
                }
                RedoOp::SetNodeProp { key, .. }
                | RedoOp::RemoveNodeProp { key, .. }
                | RedoOp::SetRelProp { key, .. }
                | RedoOp::RemoveRelProp { key, .. } => consider_key(key),
                RedoOp::AddLabels { labels, .. } | RedoOp::RemoveLabels { labels, .. } => {
                    for label in labels {
                        consider_label(label);
                    }
                }
                _ => {}
            }
        }
        extra.get()
    }

    pub(super) fn index_charge(&self) -> Arc<crate::memory::IndexCharge> {
        Arc::clone(&self.indexes.charge_cache.lock().unwrap())
    }

    pub(super) fn refresh_index_charge(&self) {
        let charge = {
            let theater = self.theater.lock().unwrap();
            Arc::new(crate::memory::IndexCharge::from_details(
                theater.index_details.values(),
            ))
        };
        *self.indexes.charge_cache.lock().unwrap() = charge;
    }

    fn charge_after_ops(&self, ops: &[RedoOp]) -> crate::memory::IndexCharge {
        let theater = self.theater.lock().unwrap();
        let mut details = theater.index_details.clone();
        drop(theater);
        crate::redo::project_index_details(&mut details, ops);
        crate::memory::IndexCharge::from_details(details.values())
    }

    /// The two-sided adjacency-floor delta of an out/in mutation — the
    /// one before/after frame the delete path's charges share (ADR-0850):
    /// the commit-time reclaim's hop prune and `delete_rel`'s tombstone
    /// pair. Callers with interleaved terms (a create's array and
    /// histogram reads) keep their own.
    pub(super) fn adj_floor_delta(
        &self,
        start: NodeId,
        end: NodeId,
        edit: impl FnOnce(&crate::graph::adjacency::AdjSide<'_>, &crate::graph::adjacency::AdjSide<'_>),
    ) -> i64 {
        let (out_side, in_side) = (self.out_side(), self.in_side());
        let before = out_side.floor(start) + in_side.floor(end);
        edit(&out_side, &in_side);
        let after = out_side.floor(start) + in_side.floor(end);
        after as i64 - before as i64
    }

    pub(super) fn charge(&self, delta: i64) {
        // One policy in three stated cases: nothing to apply (routine —
        // `charge(0)` is the no-constrained-tuple-moved call), a plain
        // growth, and a release that is the saturation itself
        // (`saturating_add_signed` floors at zero and takes the delta's
        // sign, so no negation that overflows at `i64::MIN`).
        if delta == 0 {
            return;
        }
        if delta > 0 {
            self.used_bytes.fetch_add(delta as u64, Ordering::Relaxed);
            return;
        }
        self.used_bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |u| {
                Some(u.saturating_add_signed(delta))
            })
            .expect("the saturating-add closure never rejects");
    }

    /// The account of the node version visible at the read timestamp, from
    /// the stored record (its property heap the packed record's exact length, ADR-0908, ADR-0909) —
    /// the figure the oracle sums, so a before/after pair of it moves the
    /// counter exactly as the oracle moves.
    ///
    /// The caller has established the node is visible ([`Self::node_exists`],
    /// or the edit it just made): a missing node is an invariant breach, not
    /// a zero account.
    pub(super) fn visible_node_account(&self, id: NodeId) -> u64 {
        let ts = self.read_ts();
        let charge = self.index_charge();
        let vers = self
            .nodes
            .get(&id)
            .expect("a node account is read only for an existing node");
        let v = visible_version(&vers, ts).expect("a node account is read only for a visible node");
        crate::memory::live_node_account_live(v.live, &self.interner, &charge)
    }

    pub(super) fn charge_rel_after_edit(
        &self,
        id: RelId,
        before_bytes: u64,
        before_shape: ChainShape,
    ) {
        let after_shape = self.rel_chain_shape(id);
        let after_bytes = self.visible_rel_account(id);
        if after_shape != before_shape {
            let growth =
                crate::memory::chain_growth(before_shape, after_shape, rel_version_stride());
            self.charge(after_bytes as i64 + growth);
        } else {
            self.charge(after_bytes as i64 - before_bytes as i64);
        }
    }

    #[cfg(test)]
    pub(super) fn node_chain_len(&self, id: NodeId) -> usize {
        self.nodes.get(&id).map_or(0, |v| v.len())
    }

    pub(super) fn node_chain_shape(&self, id: NodeId) -> ChainShape {
        self.nodes
            .get(&id)
            .map_or(ChainShape::Absent, |v| v.shape())
    }

    pub(super) fn rel_chain_shape(&self, id: RelId) -> ChainShape {
        self.rels.get(&id).map_or(ChainShape::Absent, |v| v.shape())
    }

    /// Copy-on-write keeps the previous version. An in-place edit replaces it.
    pub(super) fn charge_node_after_edit(&self, id: NodeId, before: u64, before_shape: ChainShape) {
        let after = self.visible_node_account(id);
        let after_shape = self.node_chain_shape(id);
        if after_shape != before_shape {
            let growth =
                crate::memory::chain_growth(before_shape, after_shape, node_version_stride());
            self.charge(after as i64 + growth);
        } else {
            self.charge(after as i64 - before as i64);
        }
    }
}

/// One name's intern charge against its kind's dictionary
/// ([`Graph::estimate_intern_delta`]): a repeat within the batch is the same
/// interned entry, and a name the dictionary already holds is charged
/// nothing, so only a first-sighted, not-yet-interned name adds its bytes.
fn charge_intern(
    seen: &mut HashSet<String>,
    name: &str,
    is_interned: impl FnOnce() -> bool,
    extra: &std::cell::Cell<i64>,
) {
    if !seen.insert(name.to_string()) {
        return;
    }
    if !is_interned() {
        extra.set(extra.get() + crate::memory::interned_string_bytes(name.len()) as i64);
    }
}
