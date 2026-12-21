//! The entity-mutation family every cross-cutting feature hooks: the create /
//! install / copy-on-write / property-edit / delete seams for nodes and
//! relationships, in their own impl-block file (the `label_mutation.rs` and
//! `degree_stats.rs` precedent, a sibling of the graph family). `Graph`
//! (graph/mod.rs) keeps the struct and the family-independent plumbing
//! (ids, pins, charging, catalog reads); the seams that install a version,
//! maintain the indexes/adjacency/counts, and push redo live here.

use super::id_vec::IdVec;
use relate_engine_api::ValueShape;
use relate_names::PropKeyId;

use super::*;
use crate::adjacency::Supersede;

impl Graph {
    pub fn create_node(
        &self,
        labels: Vec<String>,
        properties: BTreeMap<String, Value>,
    ) -> Result<NodeId> {
        let id = self.alloc_node_id()?;
        self.install_node(id, labels, properties)?;
        Ok(id)
    }

    pub(in crate::graph) fn install_node(
        &self,
        id: NodeId,
        labels: Vec<String>,
        mut properties: BTreeMap<String, Value>,
    ) -> Result<()> {
        let next = checked_persisted_id(id, "node")?;
        crate::props::drop_absent_properties(&mut properties);
        crate::props::ensure_survives_stored_form(format_args!("node {id}"), &properties)?;
        self.next_node_id.fetch_max(next, Ordering::Relaxed);
        self.catalog
            .lock()
            .unwrap()
            .record_labels(labels.iter().cloned());
        self.bump_stats(|s| {
            s.nodes_created += 1;
            s.labels_added += labels.len() as i64;
            s.properties_set += properties.len() as i64;
        });
        if self.recording() {
            self.push_redo(RedoOp::create_node(
                id,
                std::sync::Arc::new(labels.clone()),
                properties.clone(),
            ));
        }
        let xmin = self.xmin_for_install();
        let live = LiveNode::from_parts(&self.interner, labels, properties);
        // ADR-0687: a create's report rule — its label ids only, the
        // property keys covered by the label stamp (`token_changes`'s
        // "what a seam reports").
        self.note_changed_labels(live.label_ids(&self.interner).iter().copied());
        let charge =
            crate::memory::live_node_account_live(&live, &self.interner, &self.index_charge());
        // LABS-370 (v1 follow-up) / LABS-851: the exact label counts
        // and the total node count follow every create, before the
        // version owns the live set — the node-liveness seam's one
        // call.
        self.bump_node_population_stats(live.label_ids(&self.interner), CountDelta::Add);
        // ADR-0439: a created node introduces its constrained tuple(s); a
        // replay that re-creates an id frees the previous live tuple first.
        // The map's scope decides whether the node can change any tuple.
        let edit = self.tracked_node_edit(id, |scope| {
            scope.touches_node(
                live.label_ids(&self.interner),
                live.props.view().iter().map(|(kid, _)| kid),
            )
        });
        self.finish_node_edit(edit, id, Some(&live));
        let before_shape = self.node_chain_shape(id);
        // ADR-0864: the row and its property values enter the key counts,
        // replacing a still-live row of the same id (a replayed re-create).
        let recreated = before_shape != crate::memory::ChainShape::Absent;
        self.node_row_installed(id, &live, recreated);
        // The id already owns a version slot only on a replayed re-create
        // (hops retained from its earlier incarnation can exist only then):
        // the label ids are taken for that path alone, so a fresh id pays
        // neither a clone, an adjacency walk nor the histogram lock.
        let retained_labels = recreated.then(|| live.label_ids(&self.interner).to_vec());
        let before_array = self.nodes.array_bytes();
        install(&self.nodes, id, xmin, live);
        // A node id re-created over a deleted rel's retained out-adjacency
        // hops is born carrying its labels with chunks already in place:
        // its labels enter those degree histograms here, the pairing
        // `unbucket_removed_labels` releases against.
        if let Some(label_ids) = retained_labels {
            self.rebucket_added_labels(id, &label_ids);
        }
        self.index_add(id);
        // ADR-0781: dirty-mark cached node fulltext slots strictly after
        // install (apply-before-dirty).
        self.fulltext_note_node_write(id, FulltextWriteScope::Population);
        self.mark_node_dirty(id);
        // ADR-0063: lazy string postings — just dirty-mark built pairs, and
        // only after the version is installed (apply-before-dirty ordering).
        self.string_dirty_mark_node(id);
        self.charge(
            charge as i64
                + crate::memory::chain_growth(
                    before_shape,
                    self.node_chain_shape(id),
                    node_version_stride(),
                )
                + self.nodes.array_bytes() as i64
                - before_array as i64,
        );
        Ok(())
    }

    pub fn create_rel(
        &self,
        start: NodeId,
        end: NodeId,
        rel_type: String,
        properties: BTreeMap<String, Value>,
    ) -> Result<RelId> {
        self.validate_rel_endpoints(start, end)?;
        let id = self.alloc_rel_id()?;
        self.install_rel(id, start, end, rel_type, properties)?;
        Ok(id)
    }

    pub(in crate::graph) fn validate_rel_endpoints(
        &self,
        start: NodeId,
        end: NodeId,
    ) -> Result<()> {
        checked_persisted_id(start, "relationship start")?;
        checked_persisted_id(end, "relationship end")?;
        // Endpoint existence without materializing the endpoint nodes.
        let ts_now = self.read_ts();
        if !self.node_visible_at(start, ts_now) || !self.node_visible_at(end, ts_now) {
            return Err(super::missing_rel_endpoint_error());
        }
        Ok(())
    }

    pub(in crate::graph) fn install_rel(
        &self,
        id: RelId,
        start: NodeId,
        end: NodeId,
        rel_type: String,
        mut properties: BTreeMap<String, Value>,
    ) -> Result<()> {
        let next = checked_persisted_id(id, "relationship")?;
        crate::props::drop_absent_properties(&mut properties);
        crate::props::ensure_survives_stored_form(format_args!("relationship {id}"), &properties)?;
        self.validate_rel_endpoints(start, end)?;
        self.next_rel_id.fetch_max(next, Ordering::Relaxed);
        self.catalog
            .lock()
            .unwrap()
            .record_rel_type(rel_type.clone());
        self.bump_stats(|s| {
            s.relationships_created += 1;
            s.properties_set += properties.len() as i64;
        });
        if self.recording() {
            let op = RedoOp::create_rel(id, start, end, rel_type.clone(), properties.clone());
            self.push_redo(op);
        }
        let xmin = self.xmin_for_install();
        let live = LiveRel::from_parts(&self.interner, start, end, &rel_type, properties);
        // ADR-0687: a create's report rule — its type id only, the
        // property keys covered by the type stamp (`token_changes`'s
        // "what a seam reports").
        self.note_changed_rel_types(std::iter::once(live.type_id));
        let charge = crate::memory::live_rel_account_live(&live);
        let ts = live.ts(self.interner.key_id(TS_KEY));
        let (out_side, in_side) = (self.out_side(), self.in_side());
        let out_before = out_side.floor(start);
        let in_before = in_side.floor(end);
        let adj_arrays = out_side.delta().array_bytes() + in_side.delta().array_bytes();
        let out_degree_before = self.out_chunk_len(start, live.type_id);
        let in_degree_before = self.in_chunk_len(end, live.type_id);
        out_side.insert(start, live.type_id, id, ts);
        in_side.insert(end, live.type_id, id, ts);
        self.bump_degree_histograms(
            start,
            end,
            live.type_id,
            out_degree_before,
            in_degree_before,
        );
        self.bump_rel_stats(start, live.type_id, end, CountDelta::Add);
        let adj = out_side.floor(start) as i64 - out_before as i64 + in_side.floor(end) as i64
            - in_before as i64
            + (out_side.delta().array_bytes() + in_side.delta().array_bytes()) as i64
            - adj_arrays as i64;
        // ADR-0439: a created relationship introduces its constrained
        // tuple(s); relationship constraints have no backing-index postings.
        // The map's scope decides whether the relationship can change one.
        let edit = self.tracked_rel_edit(id, |scope| {
            scope.touches_rel(live.type_id, live.props.iter().map(|(kid, _)| kid))
        });
        self.finish_rel_edit(edit, id, Some(&live));
        let before_shape = self.rel_chain_shape(id);
        let reused_rel_id = before_shape != crate::memory::ChainShape::Absent;
        // ADR-0864: the row and its property values enter the key counts,
        // replacing a still-live row of the same id (a replayed re-create).
        self.rel_row_installed(id, &live, reused_rel_id);
        let before_array = self.rels.array_bytes();
        let live_type_id = live.type_id;
        install(&self.rels, id, xmin, live);
        if reused_rel_id {
            self.mark_adj_type_dirty(live_type_id);
        }
        self.mark_rel_dirty(id);
        // ADR-0185: lazy relationship postings — dirty-mark built pairs, and
        // only after the version is installed (apply-before-dirty ordering).
        self.rel_index_add(id);
        // ADR-0781: dirty-mark cached relationship fulltext slots covering this
        // type, strictly after install.
        self.fulltext_note_write(
            relate_model::EntityKind::Relationship,
            &[live_type_id],
            |id| self.interner.rel_type_name_arc(id),
            FulltextWriteScope::Population,
        );
        self.charge(
            charge as i64
                + crate::memory::chain_growth(
                    before_shape,
                    self.rel_chain_shape(id),
                    rel_version_stride(),
                )
                + self.rels.array_bytes() as i64
                - before_array as i64
                + adj,
        );
        Ok(())
    }

    pub(in crate::graph) fn cow_node(&self, id: NodeId) -> Option<LiveNode> {
        cow(self.read_ts(), &self.nodes, id)
    }

    pub(in crate::graph) fn put_node(&self, id: NodeId, live: LiveNode) {
        // The write-back follows a successful `cow_node`, so the version
        // chain exists by construction; a missing one is a broken invariant,
        // never a silent discard of the edit.
        *self
            .nodes
            .get_mut(&id)
            .expect("put_node follows a successful cow_node")
            .tail_live_mut() = live;
    }

    pub(in crate::graph) fn cow_rel(&self, id: RelId) -> Option<LiveRel> {
        cow(self.read_ts(), &self.rels, id)
    }

    pub(in crate::graph) fn put_rel(&self, id: RelId, live: LiveRel) {
        // The write-back follows a successful `cow_rel`, so the version chain
        // exists by construction; a missing one is a broken invariant, never
        // a silent discard of the edit.
        *self
            .rels
            .get_mut(&id)
            .expect("put_rel follows a successful cow_rel")
            .tail_live_mut() = live;
    }

    pub fn set_property_node(&self, id: NodeId, key: &str, value: Value) -> Result<()> {
        // A value the record cannot carry is refused before anything is
        // touched: a replayed or defaulted edit is persisted input.
        crate::props::ensure_value_survives_stored_form(format_args!("node {id}"), key, &value)?;
        if !self.node_exists(id) {
            // No live entity: there is nothing to edit or to hand off.
            return Ok(());
        }
        let before = self.visible_node_account(id);
        let before_shape = self.node_chain_shape(id);
        // ADR-0439: capture the before-image only when a uniqueness
        // constraint reads this key; a SET of an unconstrained property
        // cannot change any tuple, so it skips the map entirely. The map's
        // scope is the only source of that answer.
        let keys = self.tracked_node_key_edit(id, key);
        let mut n = self
            .cow_node(id)
            .expect("a live node has a copy-on-write version");
        // ADR-0687's property-edit rule: report the key the edit touched
        // beside the node's labels — the (label, key) equality and range
        // cardinalities a seek consult read. A set interns its key; a removal
        // resolves the id without minting and reports it only when the live
        // version carried the key, so a `SET n.k = null` for a key the node
        // never had changes nothing and stamps nothing.
        let key_id = if value.is_null() {
            self.interner
                .key_id(key)
                .filter(|&kid| n.props.view().get(kid).is_some())
        } else {
            Some(self.interner.intern_key(key))
        };
        self.note_changed_keys(key_id);
        self.note_changed_labels(n.label_ids(&self.interner).iter().copied());
        // ADR-0864: the key's shape on the row before the edit; the edit's
        // own shape follows it into the counts once the edit is applied.
        let shape_before = key_id
            .and_then(|kid| n.props.view().get(kid))
            .and_then(|v| ValueShape::of_value(&v.to_owned()));
        let shape_after = ValueShape::of_value(&value);
        let (op, props_set) = if value.is_null() {
            if let Some(kid) = key_id {
                n.props.remove(kid);
            }
            (RedoOp::remove_node_prop(id, key.to_string()), 0i64)
        } else {
            n.props
                .set(key_id.expect("a set interns its key id"), value.clone());
            (RedoOp::set_node_prop(id, key.to_string(), value.clone()), 1)
        };
        // The edited live view is in hand: hand it to the map before it
        // moves into the version chain, never re-read it from the map.
        self.finish_node_edit(keys, id, Some(&n));
        self.put_node(id, n);
        if let Some(kid) = key_id {
            self.node_prop_changed(kid, shape_before, shape_after);
        }
        self.bump_stats(|s| s.properties_set += props_set);
        self.push_redo(op);
        self.mark_node_dirty(id);
        // Dirty-mark only after the new version is installed — the ADR-0185
        // invariant: `index_add` marks every (label, key) pair the installed
        // version carries; a removal leaves stale postings, which the
        // residual re-verification filters.
        self.index_add(id);
        // ADR-0781: dirty-mark only cached node fulltext slots covering this
        // property, strictly after install; skip on a no-op property removal
        // (`key_id.is_none()`).
        if key_id.is_some() {
            self.fulltext_note_node_write(id, FulltextWriteScope::Property(key));
        }
        self.charge_node_after_edit(id, before, before_shape);
        Ok(())
    }

    pub fn set_property_rel(&self, id: RelId, key: &str, value: Value) -> Result<()> {
        crate::props::ensure_value_survives_stored_form(
            format_args!("relationship {id}"),
            key,
            &value,
        )?;
        if !self.rel_exists(id) {
            // No live entity: there is nothing to edit or to hand off.
            return Ok(());
        }
        let before_bytes = self.visible_rel_account(id);
        let before_shape = self.rel_chain_shape(id);
        let keys = self.tracked_rel_key_edit(id, key);
        let mut r = self
            .cow_rel(id)
            .expect("a live relationship has a copy-on-write version");
        let old_ts = r.ts(self.interner.key_id(TS_KEY));
        let start = r.start;
        let end = r.end;
        let type_id = r.type_id;
        let xmax = self.tombstone_ts();
        // ADR-0687's property-edit rule: the key the edit touched beside the
        // rel type. A set interns its key; a removal resolves the id without
        // minting and reports it only when the live version carried the key.
        let key_id = if value.is_null() {
            self.interner
                .key_id(key)
                .filter(|&kid| r.props.view().get(kid).is_some())
        } else {
            Some(self.interner.intern_key(key))
        };
        // ADR-0864: the key's shape on the row before and after the edit.
        let shape_before = key_id
            .and_then(|kid| r.props.view().get(kid))
            .and_then(|v| ValueShape::of_value(&v.to_owned()));
        let shape_after = ValueShape::of_value(&value);
        let (op, props_set) = if value.is_null() {
            if let Some(kid) = key_id {
                r.props.remove(kid);
            }
            (RedoOp::remove_rel_prop(id, key.to_string()), 0i64)
        } else {
            r.props
                .set(key_id.expect("a set interns its key id"), value.clone());
            (RedoOp::set_rel_prop(id, key.to_string(), value.clone()), 1)
        };
        if let Some(kid) = key_id {
            self.rel_prop_changed(kid, shape_before, shape_after);
        }
        self.note_changed_keys(key_id);
        self.note_changed_rel_types(std::iter::once(type_id));
        let new_ts = r.ts(self.interner.key_id(TS_KEY));
        // The edited live view is in hand: hand it to the map before it
        // moves into the version chain, never re-read it from the map.
        self.finish_rel_edit(keys, id, Some(&r));
        self.put_rel(id, r);
        if old_ts != new_ts {
            // A sealed position is superseded at `xmax` (ADR-0551); the
            // new hop lands in the delta. The sealed charge is the event's
            // price_side terms — the one formula the admission estimate
            // prices batches with — never a whole-tier floor walk.
            let (out_side, in_side) = (self.out_side(), self.in_side());
            let adj_before = out_side.floor(start) + in_side.floor(end);
            let (sealed_refusable, sealed_spill) =
                self.price_sealed_event(start, end, type_id, id, Supersede::Repositioned);
            out_side.reposition(start, type_id, id, new_ts, xmax);
            in_side.reposition(end, type_id, id, new_ts, xmax);
            self.mark_adj_type_dirty(type_id);
            self.charge(
                (out_side.floor(start) + in_side.floor(end)) as i64 - adj_before as i64
                    + sealed_refusable
                    + sealed_spill,
            );
        }
        // Dirty-mark only after the new version is installed — the
        // ADR-0185 invariant: `rel_index_add` reads the installed version's
        // own type and keys; a removal's key is gone from the payload, and
        // its stale postings are filtered by the residual re-verification.
        self.rel_index_add(id);
        // ADR-0781: dirty-mark only relationship fulltext slots covering both
        // this type and this property, strictly after install.
        if key_id.is_some() {
            self.fulltext_note_write(
                relate_model::EntityKind::Relationship,
                &[type_id],
                |id| self.interner.rel_type_name_arc(id),
                FulltextWriteScope::Property(key),
            );
        }
        self.bump_stats(|s| s.properties_set += props_set);
        self.push_redo(op);
        self.mark_rel_dirty(id);
        self.charge_rel_after_edit(id, before_bytes, before_shape);
        Ok(())
    }

    /// Tombstone timestamp for a delete: the active write ts or commit ts,
    /// clamped to ≥ 1 so the tombstone is never the "no tombstone" sentinel 0.
    pub(in crate::graph) fn tombstone_ts(&self) -> u64 {
        self.pending_commit_ts().max(1)
    }

    pub fn delete_rel(&self, id: RelId) {
        let ts = self.tombstone_ts();
        // ADR-0439: free the constrained tuple from the live version before
        // the tombstone (entity guard first, map lock last).
        self.constraint_keys_delete_rel(id);
        let before_shape = self.rel_chain_shape(id);
        let deleted = {
            let Some(mut vers) = self.rels.get_mut(&id) else {
                return;
            };
            let Some(live) = vers.tombstone(ts) else {
                return;
            };
            let (start, end, type_id) = (live.start, live.end, live.type_id);
            // ADR-0687's delete rule: the dying version's type and
            // property-key ids while they still exist (`token_changes`'s
            // "what a seam reports") — no later walk recovers them.
            self.note_changed_rel_types(std::iter::once(type_id));
            self.note_changed_keys(live.props.iter().map(|(kid, _)| kid));
            // LABS-370: the pair counts are exact (the counting operator
            // answers from them), so a delete leaves its (start-label, type,
            // end-label) triples — the mirror of the create-path bump.
            self.bump_rel_stats(start, type_id, end, CountDelta::Remove);
            // ADR-0864: the row and its property values leave the counts.
            self.rel_row_removed(live);
            (start, end, type_id)
        };
        let (start, end, type_id) = deleted;
        // The sealed charge is the event's price_side terms — the one
        // formula the admission estimate prices batches with — priced
        // before the tombstones land, never a whole-tier floor walk.
        let (sealed_refusable, sealed_spill) =
            self.price_sealed_event(start, end, type_id, id, Supersede::Deleted);
        // ADR-0551: the hop keeps its slot with a versioned tombstone so an
        // older snapshot still sees it — in the delta (visibility filters it)
        // or in the sealed stream. Recording it unconditionally keeps the
        // write path decode-free; the fold resolves a tombstone whose hop
        // only ever lived in the delta.
        let adj = self.adj_floor_delta(start, end, |out_side, in_side| {
            out_side.tombstone_deleted(start, type_id, id, ts);
            in_side.tombstone_deleted(end, type_id, id, ts);
        });
        self.charge(
            crate::memory::chain_growth(
                before_shape,
                before_shape.after_delete(),
                rel_version_stride(),
            ) + adj
                + sealed_refusable
                + sealed_spill,
        );
        self.bump_stats(|s| s.relationships_deleted += 1);
        self.push_redo(RedoOp::delete_rel(id));
        self.mark_rel_dirty(id);
        // ADR-0781: dirty-mark cached relationship fulltext slots covering the
        // deleted relationship's type, strictly after the tombstone lands.
        self.fulltext_note_write(
            relate_model::EntityKind::Relationship,
            &[type_id],
            |id| self.interner.rel_type_name_arc(id),
            FulltextWriteScope::Population,
        );
    }

    pub fn delete_node(&self, id: NodeId, detach: bool) -> Result<()> {
        // The canonical incident scan: visibility-filtered at the read
        // timestamp and self-loop-deduplicated (graph/adjacency.rs).
        let incident = self.neighbors(id, relate_ir::Direction::Both);
        if !detach && !incident.is_empty() {
            return Err(delete_connected_node_error());
        }
        for rid in incident {
            self.delete_rel(rid);
        }
        // ADR-0439: free the node's constrained tuple(s) from the live
        // version before the tombstone (entity guard first, map lock last).
        self.constraint_keys_delete_node(id);
        let ts = self.tombstone_ts();
        // The one carrier of "the live version was tombstoned": its label
        // ids and its property-key ids, both collected under the `nodes`
        // guard the dying version is borrowed in, so the reclamation
        // candidates (ADR-0595) are appended after it is released — the lock
        // contract `suspect_postings` states, and the shape the label twins'
        // sites already have. A missing entry is a missing node, and every
        // later step runs in one block off it.
        let mut dying: Option<(Vec<LabelId>, Vec<PropKeyId>)> = None;
        let before_shape = self.node_chain_shape(id);
        if let Some(mut vers) = self.nodes.get_mut(&id) {
            if let Some(live) = vers.tombstone(ts) {
                // LABS-370 (v1 follow-up) / LABS-851: the exact label
                // counts and the total node count follow every delete —
                // the count state does not. The node-liveness seam's
                // one call.
                self.bump_node_population_stats(live.label_ids(&self.interner), CountDelta::Remove);
                // ADR-0864: the row and its property values leave the counts.
                self.node_row_removed(live);
                let keys = live.props.view().iter().map(|(kid, _)| kid).collect();
                dying = Some((live.label_ids(&self.interner).to_vec(), keys));
            }
        }
        let Some((dying_labels, dying_keys)) = dying else {
            return Ok(());
        };
        // ADR-0687's delete rule: the dying version's label ids AND its
        // property-key ids — the tombstone is the last place the keys
        // exist, so no later walk could report them (`token_changes`'
        // "what a seam reports"; `delete_rel`'s report is the twin).
        self.note_changed_labels(dying_labels.iter().copied());
        self.note_changed_keys(dying_keys);
        // ADR-0595: the tombstone's dying buckets — the labels the
        // record carried, or the empty-label bucket when it carried
        // none — become reclamation candidates here, at the removal
        // site, for the apply's tail drain.
        self.suspect_postings(id, &dying_labels);
        // ADR-0781: dirty-mark cached node fulltext slots covering any dying
        // label, strictly after the tombstone lands.
        self.fulltext_note_write(
            relate_model::EntityKind::Node,
            &dying_labels,
            |lid| Arc::from(self.interner.label_name(lid)),
            FulltextWriteScope::Population,
        );
        self.charge(crate::memory::chain_growth(
            before_shape,
            before_shape.after_delete(),
            node_version_stride(),
        ));
        self.bump_stats(|s| s.nodes_deleted += 1);
        self.push_redo(RedoOp::delete_node(id));
        self.mark_node_dirty(id);
        Ok(())
    }
}

/// Install `live` as `id`'s newest version: a fresh id gets an inline slot;
/// an id that already has versions (a replayed re-create) keeps them.
fn install<Live>(map: &IdVec<Chain<Live>>, id: i64, xmin: u64, live: Live) {
    match map.entry(id) {
        super::id_vec::Entry::Occupied(mut slot) => slot.get_mut().push(Ver {
            xmin,
            xmax: 0,
            live,
        }),
        super::id_vec::Entry::Vacant(mut slot) => {
            slot.insert(Chain::inline(xmin, live));
        }
    }
}
