//! ADR-0864: the graph's exact property counts — per entity kind, the live
//! row count and, per property key, how many live rows carry a non-null
//! value of each value shape. The checkpoint writer's promoted-column choice
//! reads them instead of decoding every row for the schema.
//!
//! **Where they move.** Every site that installs, changes or removes a live
//! row's property values calls in here beside its other bookkeeping: a node
//! or relationship create, a property set or remove, a delete, and a
//! checkpoint load. A commit and a WAL replay apply their ops through those
//! same sites (`apply_redo`), so the counters move at commit and never for a
//! write a transaction did not publish: a rolled-back or conflicting
//! transaction never reaches them. A write window that fails after its first
//! op is undone by `abort_write`, which recounts from the rows it left.
//!
//! **What they cost.** One small [`KeyCounts`] per key and kind, indexed by
//! the interned key id: bounded by the property vocabulary and, per key, by
//! the distinct value shapes the rows carry (the scalar shapes, plus one per
//! vector kind, family and dimension inside the engine's dimension range) —
//! never by the row count, so no `used_bytes` charge (the `rel_type_counts`
//! precedent). They are never persisted: a load counts the rows it installs,
//! one slice at a time, so a reopen needs no extra scan.

use relate_engine_api::{GlobalCounts, KeyCounts, ValueShape};
use relate_model::EntityKind;
use relate_names::PropKeyId;

use super::{live_version, Graph};
use crate::store::{CompactProps, Interner, LiveNode, LiveRel};

/// The counts of one entity kind.
#[derive(Debug, Default)]
pub(super) struct KindCounts {
    rows: u64,
    /// By interned key id (the key dictionary's dense space, ADR-0900), so
    /// the table is dense up to the largest carried key: a boxed entry
    /// exists only for an id some row carries as a property key.
    by_id: Vec<Option<Box<KeyCounts>>>,
}

impl KindCounts {
    fn slot(&mut self, key: PropKeyId) -> &mut KeyCounts {
        let at = key.index();
        if self.by_id.len() <= at {
            self.by_id.resize_with(at + 1, || None);
        }
        self.by_id[at].get_or_insert_with(Default::default)
    }

    fn add(&mut self, key: PropKeyId, shape: ValueShape) {
        self.slot(key).add(shape);
    }

    fn remove(&mut self, key: PropKeyId, shape: ValueShape) {
        let removed = self.slot(key).remove(shape);
        assert!(
            removed,
            "property counts drifted: a counted value is missing at its removal"
        );
    }

    fn row_added(&mut self, props: impl Iterator<Item = (PropKeyId, ValueShape)>) {
        self.rows = self
            .rows
            .checked_add(1)
            .expect("count overflow: a row count past u64 is a broken store");
        for (key, shape) in props {
            self.add(key, shape);
        }
    }

    fn row_removed(&mut self, props: impl Iterator<Item = (PropKeyId, ValueShape)>) {
        self.rows = self
            .rows
            .checked_sub(1)
            .expect("property counts drifted: a row is removed from an empty kind");
        for (key, shape) in props {
            self.remove(key, shape);
        }
    }

    /// The non-empty key slots with their keys: the one walk merge, subtract
    /// and export share.
    fn slots(&self) -> impl Iterator<Item = (PropKeyId, &KeyCounts)> {
        self.by_id
            .iter()
            .enumerate()
            .filter_map(|(at, counts)| {
                let kid = u32::try_from(at).expect("a key id fits u32");
                Some((PropKeyId::from_raw(kid), counts.as_deref()?))
            })
            .filter(|(_, counts)| !counts.is_empty())
    }

    /// One key's shape moved from `before` to `after` on a row that stays
    /// (`None`: absent or null on that side). The row count is unchanged.
    fn shape_moved(
        &mut self,
        key: PropKeyId,
        before: Option<ValueShape>,
        after: Option<ValueShape>,
    ) {
        if before == after {
            return;
        }
        if let Some(shape) = before {
            self.remove(key, shape);
        }
        if let Some(shape) = after {
            self.add(key, shape);
        }
    }

    /// Fold a slice's local counts in, by summing — the load's one lock per
    /// slice.
    fn merge(&mut self, part: &KindCounts) {
        self.rows = self
            .rows
            .checked_add(part.rows)
            .expect("count overflow: a merged row count past u64 is a broken store");
        for (key, counts) in part.slots() {
            self.slot(key).merge(counts);
        }
    }

    /// Take a slice's replaced rows out again, by their own counts.
    fn subtract(&mut self, replaced: &KindCounts) {
        self.rows = self
            .rows
            .checked_sub(replaced.rows)
            .expect("property counts drifted: more rows replaced than counted");
        for (key, counts) in replaced.slots() {
            let subtracted = self.slot(key).subtract(counts);
            assert!(
                subtracted,
                "property counts drifted: a replaced row's values were never counted"
            );
        }
    }

    /// The counts by key name, the shape the export hands the writer.
    fn export(&self, interner: &Interner) -> GlobalCounts {
        GlobalCounts {
            rows: self.rows,
            keys: self
                .slots()
                .map(|(key, counts)| (interner.key_name(key).to_string(), counts.clone()))
                .collect(),
        }
    }

    /// A node row's counted properties enter the tally.
    pub(super) fn note_node(&mut self, live: &LiveNode) {
        self.row_added(counted_props(&live.props));
    }

    /// A relationship row's counted properties enter the tally.
    pub(super) fn note_rel(&mut self, live: &LiveRel) {
        self.row_added(counted_props(&live.props));
    }
}

/// Both kinds' counts, behind the graph's one `property_counts` mutex.
#[derive(Debug, Default)]
pub(super) struct PropertyCounts {
    nodes: KindCounts,
    rels: KindCounts,
}

impl PropertyCounts {
    fn kind_mut(&mut self, kind: EntityKind) -> &mut KindCounts {
        match kind {
            EntityKind::Node => &mut self.nodes,
            EntityKind::Relationship => &mut self.rels,
        }
    }
}

/// A live row's counted properties: each non-null value under its key,
/// classified by the one shared classifier.
fn counted_props<'a>(
    props: &'a CompactProps,
) -> impl Iterator<Item = (PropKeyId, ValueShape)> + 'a {
    props
        .view()
        .iter()
        .filter_map(|(kid, value)| Some((kid, ValueShape::of_value(&value.to_owned())?)))
}

impl Graph {
    /// A node row enters the live set (create, replayed create). `shadows`:
    /// the id already owns a version chain, so a replayed re-create may sit
    /// over a still-live row, which the new row replaces in the counts. The
    /// shadowed row is tallied under its own map guard and taken out after
    /// it is released: the counts lock is never held across a map guard
    /// (`delete_node` takes them in the other order).
    pub(super) fn node_row_installed(&self, id: i64, live: &LiveNode, shadows: bool) {
        let shadowed = shadows
            .then(|| {
                let vers = self.nodes.get(&id)?;
                let prev = live_version(&vers)?;
                let mut tally = KindCounts::default();
                tally.note_node(prev.live);
                Some(tally)
            })
            .flatten();
        let mut counts = self.property_counts.lock().unwrap();
        if let Some(shadowed) = shadowed {
            counts.nodes.subtract(&shadowed);
        }
        counts.nodes.note_node(live);
    }

    /// A node row leaves the live set (delete).
    pub(super) fn node_row_removed(&self, live: &LiveNode) {
        let mut counts = self.property_counts.lock().unwrap();
        counts.nodes.row_removed(counted_props(&live.props));
    }

    /// One node property changed from `before` to `after` (`None`: absent or
    /// null on that side). The row count is unchanged.
    pub(super) fn node_prop_changed(
        &self,
        kid: PropKeyId,
        before: Option<ValueShape>,
        after: Option<ValueShape>,
    ) {
        let mut counts = self.property_counts.lock().unwrap();
        counts.nodes.shape_moved(kid, before, after);
    }

    /// A relationship row enters the live set; see
    /// [`Self::node_row_installed`] for `shadows`.
    pub(super) fn rel_row_installed(&self, id: i64, live: &LiveRel, shadows: bool) {
        let shadowed = shadows
            .then(|| {
                let vers = self.rels.get(&id)?;
                let prev = live_version(&vers)?;
                let mut tally = KindCounts::default();
                tally.note_rel(prev.live);
                Some(tally)
            })
            .flatten();
        let mut counts = self.property_counts.lock().unwrap();
        if let Some(shadowed) = shadowed {
            counts.rels.subtract(&shadowed);
        }
        counts.rels.note_rel(live);
    }

    /// A relationship row leaves the live set.
    pub(super) fn rel_row_removed(&self, live: &LiveRel) {
        let mut counts = self.property_counts.lock().unwrap();
        counts.rels.row_removed(counted_props(&live.props));
    }

    /// [`Self::node_prop_changed`]'s relationship twin.
    pub(super) fn rel_prop_changed(
        &self,
        kid: PropKeyId,
        before: Option<ValueShape>,
        after: Option<ValueShape>,
    ) {
        let mut counts = self.property_counts.lock().unwrap();
        counts.rels.shape_moved(kid, before, after);
    }

    /// The exact property counts of one kind, by key name (ADR-0864). The
    /// checkpoint cut calls it while it holds the publication boundary the
    /// commits also take, so the copy matches the rows the cut dumps.
    pub fn property_counts(&self, kind: EntityKind) -> GlobalCounts {
        let mut counts = self.property_counts.lock().unwrap();
        counts.kind_mut(kind).export(&self.interner)
    }

    /// Recount both kinds from the live rows: the repair an aborted write
    /// window runs after it takes its versions back (`abort_write`), beside
    /// the adjacency and index rebuilds.
    pub(super) fn rebuild_property_counts(&self) {
        let mut fresh = PropertyCounts::default();
        self.nodes.for_each(|_id, vers| {
            if let Some(v) = live_version(vers) {
                fresh.nodes.note_node(v.live);
            }
        });
        self.rels.for_each(|_id, vers| {
            if let Some(v) = live_version(vers) {
                fresh.rels.note_rel(v.live);
            }
        });
        *self.property_counts.lock().unwrap() = fresh;
    }

    /// A checkpoint load slice's effect on the counts: the rows it installed
    /// (`part`), less the earlier rows of the same ids it replaced
    /// (`replaced`) — overlapping legacy parts can hold an id twice
    /// (ADR-0183), and the later row wins. One lock per slice.
    pub(super) fn counts_loaded(&self, kind: EntityKind, part: &KindCounts, replaced: &KindCounts) {
        let mut counts = self.property_counts.lock().unwrap();
        let counts = counts.kind_mut(kind);
        counts.merge(part);
        counts.subtract(replaced);
    }
}
