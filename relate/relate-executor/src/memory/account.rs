//! The account halves of the logical byte charge (ADR-0042, ADR-0202;
//! string-posting formula ADR-0063): what one live node or relationship
//! record costs, and what a redo batch changes — priced through the
//! sizing policy in [`super`](super).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use relate_core::{Node, NodeId, PropertyMap, RelId};

use crate::group_key::GroupKey;
use crate::redo::RedoOp;
use crate::store::{Interner, LiveNode, LiveRel, ValueRef};

use super::{
    overflow_entry_bytes, place_in_span, ChainShape, ChainSpanAdvance, DenseSpans, SpanPlacement,
    OVERHEAD_MAP_ENTRY, OVERHEAD_POSTING, OVERHEAD_VERSION,
};

/// `(label, property)` pairs that currently have a TEXT, RANGE, or POINT
/// index. Gram, prefix/equality, and point bytes are charged only for these
/// pairs — an unindexed string adds no gram bytes.
///
/// Properties are grouped by label so a membership test borrows `&str`
/// instead of allocating a `(String, String)` key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IndexCharge {
    pub text: HashMap<String, HashSet<String>>,
    pub range: HashMap<String, HashSet<String>>,
    pub point: HashMap<String, HashSet<String>>,
}

impl IndexCharge {
    pub fn from_details<'a>(
        details: impl IntoIterator<Item = &'a crate::redo::IndexDetailSpec>,
    ) -> Self {
        let mut charge = Self::default();
        for detail in details {
            for (label, property, kind) in detail.covered_pairs() {
                let bucket = match kind {
                    crate::redo::IndexKindSpec::Text => &mut charge.text,
                    crate::redo::IndexKindSpec::Range => &mut charge.range,
                    crate::redo::IndexKindSpec::Point => &mut charge.point,
                    _ => continue,
                };
                bucket
                    .entry(label.to_string())
                    .or_default()
                    .insert(property.to_string());
            }
        }
        charge
    }

    fn charges(bucket: &HashMap<String, HashSet<String>>, label: &str, property: &str) -> bool {
        bucket
            .get(label)
            .is_some_and(|props| props.contains(property))
    }
}

fn classify_prop<'a>(
    key: &'a str,
    v: &ValueRef,
    indexable: &mut Vec<(&'a str, u64, u64)>,
    strings: &mut Vec<(&'a str, u64, u64, u64)>,
    points: &mut Vec<(&'a str, u64)>,
) {
    let klen = key.len() as u64;
    if let Some(bytes) = GroupKey::property_index_bytes(v) {
        indexable.push((key, klen, bytes));
    }
    match v {
        ValueRef::Str(s) => strings.push((key, klen, s.len() as u64, s.chars().count() as u64)),
        ValueRef::Json(_) | ValueRef::Borrowed(_) if v.is_point() => points.push((key, klen)),
        _ => {}
    }
}

/// The admission estimators' node account: a materialized [`Node`] is
/// priced as the packed record it would encode to (`peek_record_len`,
/// without building one), which is exactly the property heap a stored
/// record occupies, so the stored and materialized forms agree by
/// construction (ADR-0908's real-capacity principle, ADR-0909). The interner
/// is needed to price key ids.
pub fn live_node_account(n: &Node, interner: &Interner, charge: &IndexCharge) -> u64 {
    let labels: Vec<&str> = n.labels().iter().map(String::as_str).collect();
    let record_len = interner.peek_record_len(n.properties().iter().map(|(k, v)| (k.as_str(), v)));
    account_parts(
        &labels,
        n.properties()
            .iter()
            .map(|(k, v)| (k.as_str(), ValueRef::from(v))),
        record_len,
        charge,
    )
}

/// The one classification-and-charge body every node account ends in: the
/// property classification loop and `node_account`, over names however the
/// caller resolved them.
fn account_parts<'a>(
    labels: &[&str],
    props: impl Iterator<Item = (&'a str, ValueRef<'a>)>,
    record_len: u64,
    charge: &IndexCharge,
) -> u64 {
    // Sized from the iterator's lower bound so a node's allocations do
    // not grow with its property count.
    let count = props.size_hint().0;
    let mut indexable = Vec::with_capacity(count);
    let mut strings = Vec::with_capacity(count);
    let mut points = Vec::new();
    for (key, v) in props {
        classify_prop(key, &v, &mut indexable, &mut strings, &mut points);
    }
    node_account(labels, record_len, &indexable, &strings, &points, charge)
}

/// The same account computed from the compact live record (ADR-0063): the
/// bulk-create path charges straight from parts without materializing a
/// `Node`. Kept numerically identical to [`live_node_account`] by
/// construction — both end in [`account_parts`] — the property heap being
/// the record's exact length on either side (ADR-0908, ADR-0909).
pub fn live_node_account_live(live: &LiveNode, interner: &Interner, charge: &IndexCharge) -> u64 {
    // Label and key text are plain indexed borrows from their dictionaries
    // (ADR-0900): no `Arc` clone and no lock, so the slices stay valid for
    // as long as `interner` is borrowed.
    let labels: Vec<&str> = live
        .label_ids(interner)
        .iter()
        .map(|&l| interner.label_name(l))
        .collect();
    let view = live.props.view();
    account_parts(
        &labels,
        view.iter().map(|(kid, v)| (interner.key_name(kid), v)),
        live.props.record_len(),
        charge,
    )
}

/// Bytes of the compact relationship record (ADR-0063): the version, the
/// endpoints and the type id, and the packed property record at its exact
/// length (ADR-0909). Adjacency is not included; the walk and the estimate
/// charge [`crate::adjacency::adjacency_bytes`] from the out/in maps.
fn rel_record_account(record_len: u64) -> u64 {
    OVERHEAD_VERSION + 16 + 4 + record_len
}

/// The admission estimator's relationship account: properties not yet
/// stored are priced as the record they would encode to, as
/// [`live_node_account`] prices a node's.
fn rel_account(props: &PropertyMap, interner: &Interner) -> u64 {
    rel_record_account(interner.peek_record_len(props.iter().map(|(k, v)| (k.as_str(), v))))
}

/// [`rel_account`] from the compact live record.
pub fn live_rel_account_live(r: &LiveRel) -> u64 {
    rel_record_account(r.props.record_len())
}

/// Single accounting core behind [`live_node_account`] and
/// [`live_node_account_live`]. `indexable` is `(key, key_len, group_key_bytes)`
/// per property-indexed property; `strings` is `(key, key_len, byte_len, char_len)`;
/// `points` is `(key, key_len)`. A RANGE index charges one posting per
/// indexable value (the group-key term below). TEXT, POINT, and that
/// RANGE term are charged only when `charge` names that `(label, key)`.
/// Keys are borrowed so the hot path does not allocate a `String` per label
/// or property.
fn node_account(
    labels: &[&str],
    record_len: u64,
    indexable: &[(&str, u64, u64)],
    strings: &[(&str, u64, u64, u64)],
    points: &[(&str, u64)],
    charge: &IndexCharge,
) -> u64 {
    // The record's label field is a 4-byte interned set id inside the
    // version stride; the set's own ids and strings are charged once, by
    // [`crate::memory::label_set_table_bytes`] through the interner.
    let mut cost = OVERHEAD_VERSION + 8 + record_len;
    // Label-presence postings (the empty-label bucket keys on "").
    if labels.is_empty() {
        cost += OVERHEAD_MAP_ENTRY + OVERHEAD_POSTING;
    }
    for l in labels {
        cost += OVERHEAD_MAP_ENTRY + l.len() as u64 + OVERHEAD_POSTING;
    }
    for l in labels {
        let llen = l.len() as u64;
        for (k, klen, gk) in indexable {
            if IndexCharge::charges(&charge.range, l, k) {
                cost += OVERHEAD_MAP_ENTRY + llen + klen + gk + OVERHEAD_POSTING;
            }
        }
        for (k, _klen, _byte_len, char_len) in strings {
            if IndexCharge::charges(&charge.text, l, k) {
                // One posting id per width-3 window (ADR-0207). The source
                // string is the property already counted in `record_len`.
                cost += crate::graph::trigram_count(*char_len) * OVERHEAD_POSTING;
            }
        }
        for (k, klen) in points {
            if IndexCharge::charges(&charge.point, l, k) {
                cost += OVERHEAD_MAP_ENTRY + llen + klen + 24 + OVERHEAD_POSTING;
            }
        }
    }
    // The record's handle lives inside the version stride and the label
    // field is a set id there too; the record adds only its own bytes,
    // counted above, and the label sets are charged once through the
    // interner (ADR-0900 decision 7).
    cost
}

/// Each id's slot shape as the batch moves it: the committed shape until
/// an op of the batch changes it.
struct Shapes<F> {
    committed: F,
    batch: HashMap<i64, ChainShape>,
    bytes: fn(ChainShape) -> u64,
    span: usize,
    slot: u64,
    /// `size_of` of the stored value, for an id that cannot join the vector.
    value: u64,
}

impl<F: Fn(i64) -> ChainShape> Shapes<F> {
    fn new(committed: F, bytes: fn(ChainShape) -> u64, span: usize, slot: u64, value: u64) -> Self {
        Self {
            committed,
            batch: HashMap::new(),
            bytes,
            span,
            slot,
            value,
        }
    }

    fn shape_of(&self, id: i64) -> ChainShape {
        self.batch
            .get(&id)
            .copied()
            .unwrap_or_else(|| (self.committed)(id))
    }

    /// Bytes the slot array gains when `id` extends it. An id the store
    /// will not place in the array adds one side-map entry instead, and
    /// only while the id has no slot yet. The placement itself is
    /// [`place_in_span`]'s one spelling — the store's side-map rule is
    /// the shape read here, not a second copy of the span arithmetic.
    fn note_span(&mut self, id: i64) -> i64 {
        match place_in_span(&mut self.span, id, self.slot) {
            // An id the array cannot index is refused by the commit's own
            // validation before anything applies, so it prices nothing.
            None | Some(SpanPlacement::Inside) => 0,
            Some(SpanPlacement::Grew { bytes, .. }) => bytes as i64,
            Some(SpanPlacement::SideEntry) => {
                if !matches!(self.shape_of(id), ChainShape::Absent) {
                    return 0;
                }
                overflow_entry_bytes(self.value) as i64
            }
        }
    }

    /// Move `id`'s slot by `step`; the slot bytes it adds.
    fn step(&mut self, id: i64, step: impl FnOnce(ChainShape) -> ChainShape) -> i64 {
        let before = self
            .batch
            .get(&id)
            .copied()
            .unwrap_or_else(|| (self.committed)(id));
        let after = step(before);
        self.batch.insert(id, after);
        (self.bytes)(after) as i64 - (self.bytes)(before) as i64
    }
}

/// In-place edits replace the record. The first edit of a committed record
/// copies it: the old version stays, and the slot spills or grows by one.
fn version_edit<F: Fn(i64) -> ChainShape>(
    in_batch: bool,
    before: u64,
    after: u64,
    shapes: &mut Shapes<F>,
    id: i64,
) -> i64 {
    if in_batch {
        after as i64 - before as i64
    } else {
        after as i64 + shapes.step(id, ChainShape::after_cow)
    }
}

/// A redo batch's live-size delta, split by what the checkpoint fold
/// reclaims: `spill` is that part — a delete's tombstones (ADR-0529, the
/// original and largest term) plus the adjacency growth the fold reclaims
/// with them: the on-demand region, its chunk, and a founding delete's
/// side-map entry — and [`refusable`](Self::refusable) is `total`'s
/// remainder. GC returns the spill bytes, so admission does not refuse a
/// batch for them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RedoDelta {
    /// The batch's whole live-size delta.
    pub total: i64,
    /// The part of `total` the checkpoint fold reclaims.
    pub spill: i64,
}

impl RedoDelta {
    /// The share of the batch admission may refuse — `total` less the
    /// fold-reclaimed spill, clamped at zero (a net-freeing batch has
    /// nothing to refuse). Derived, never stored: one spelling of the
    /// relation, so the two can never disagree.
    pub fn refusable(&self) -> u64 {
        u64::try_from((self.total - self.spill).max(0))
            .expect("the clamp keeps the refusable share non-negative")
    }

    /// The bytes a slot reserves: `total` clamped at zero (a net-freeing
    /// batch reserves nothing).
    pub fn reserved(&self) -> u64 {
        u64::try_from(self.total.max(0)).expect("the clamp keeps the reservation non-negative")
    }
}

/// Sequential live-size delta of `ops` against `lookup` (committed graph),
/// seeded from `spans`: a dense rung the batch crosses is charged here, and
/// the spans the batch advanced to come back beside the delta — never
/// written through the seed — so the group admission walk's next slot prices
/// its ids against the spans this batch reserved instead of the committed
/// ones, and a caller that refuses the batch keeps no phantom rung behind.
///
/// Every node is accounted under `charge`, the index charge in force after
/// `ops` (DDL in the same batch included). When `ops` also change the
/// charge, [`Graph::estimate_redo_delta`](crate::graph::Graph::estimate_redo_delta)
/// re-accounts the committed live set from the old charge to the new one;
/// together the two are exact for created, modified, deleted, and untouched
/// nodes alike. A delete keeps the version until GC: it adds nothing,
/// except the spill of an inline row into a one-version chain, which is
/// also reported as [`RedoDelta::spill`]. A set on a committed
/// node copies the version and adds the new record; a set on a node this
/// batch already created or edited edits that record in place.
#[allow(clippy::too_many_arguments)]
pub fn estimate_redo_delta(
    interner: &Interner,
    ops: &[RedoOp],
    lookup_node: impl Fn(NodeId) -> Option<Node>,
    lookup_rel: impl Fn(RelId) -> Option<Arc<PropertyMap>>,
    node_shape: impl Fn(NodeId) -> ChainShape,
    rel_shape: impl Fn(RelId) -> ChainShape,
    node_bytes: fn(ChainShape) -> u64,
    rel_bytes: fn(ChainShape) -> u64,
    spans: DenseSpans,
    charge: &IndexCharge,
) -> (RedoDelta, ChainSpanAdvance) {
    let mut est = RedoEstimator {
        interner,
        charge,
        lookup_node,
        lookup_rel,
        nodes: HashMap::new(),
        rels: HashMap::new(),
        minted_label_sets: HashSet::new(),
        node_shapes: Shapes::new(
            node_shape,
            node_bytes,
            spans.node,
            crate::graph::node_slot(),
            crate::graph::node_value(),
        ),
        rel_shapes: Shapes::new(
            rel_shape,
            rel_bytes,
            spans.rel,
            crate::graph::rel_slot(),
            crate::graph::rel_value(),
        ),
        delta: 0,
        spill: 0,
    };
    for op in ops {
        est.apply(op);
    }
    est.finish()
}

/// The per-batch state of [`estimate_redo_delta`]: the batch's view of
/// each node and relationship it touched (over the committed lookups), the
/// two slot-shape trackers (which carry the dense-span seed the walk
/// advances), and the running delta. One method per op family, so a new op
/// variant is one arm of [`apply`](Self::apply) and one method.
struct RedoEstimator<'a, LN, LR, NS, RS> {
    interner: &'a Interner,
    charge: &'a IndexCharge,
    lookup_node: LN,
    lookup_rel: LR,
    /// `None` marks a record the batch deleted.
    nodes: HashMap<NodeId, Option<Node>>,
    rels: HashMap<RelId, Option<Arc<PropertyMap>>>,
    /// Canonical label-name lists whose set entry this batch mints: the
    /// batch's own view of the label-set table. A set in the committed table
    /// is never charged; a set the batch mints (under a name no dictionary
    /// carries yet, or a combination the table lacks) is charged once, the
    /// first time a node's post-state carries it.
    minted_label_sets: HashSet<Vec<String>>,
    node_shapes: Shapes<NS>,
    rel_shapes: Shapes<RS>,
    delta: i64,
    spill: i64,
}

impl<LN, LR, NS, RS> RedoEstimator<'_, LN, LR, NS, RS>
where
    LN: Fn(NodeId) -> Option<Node>,
    LR: Fn(RelId) -> Option<Arc<PropertyMap>>,
    NS: Fn(i64) -> ChainShape,
    RS: Fn(i64) -> ChainShape,
{
    fn apply(&mut self, op: &RedoOp) {
        match op {
            RedoOp::CreateNode {
                id,
                labels,
                properties,
            } => {
                let n = Node::new(*id, Arc::clone(labels), Arc::clone(properties));
                self.delta += live_node_account(&n, self.interner, self.charge) as i64
                    + self.node_shapes.note_span(*id)
                    + self.node_shapes.step(*id, ChainShape::after_install);
                self.note_label_set(labels);
                self.nodes.insert(*id, Some(n));
            }
            RedoOp::CreateRel { id, properties, .. } => {
                self.delta += rel_account(properties, self.interner) as i64
                    + self.rel_shapes.note_span(*id)
                    + self.rel_shapes.step(*id, ChainShape::after_install);
                self.rels.insert(*id, Some(Arc::clone(properties)));
            }
            RedoOp::DeleteNode { id } => {
                // Retained until GC. Mark it so a later op in this batch
                // does not edit the dropped record.
                if !matches!(self.nodes.insert(*id, None), Some(None)) {
                    let step = self.node_shapes.step(*id, ChainShape::after_delete);
                    self.delta += step;
                    self.spill += step;
                }
            }
            RedoOp::DeleteRel { id } => {
                if !matches!(self.rels.insert(*id, None), Some(None)) {
                    let step = self.rel_shapes.step(*id, ChainShape::after_delete);
                    self.delta += step;
                    self.spill += step;
                }
            }
            RedoOp::SetNodeProp { id, key, value } => {
                self.edit_node(*id, |n| {
                    Arc::make_mut(n.properties_arc_mut()).insert(key.clone(), value.clone());
                });
            }
            RedoOp::RemoveNodeProp { id, key } => {
                self.edit_node(*id, |n| {
                    Arc::make_mut(n.properties_arc_mut()).remove(key);
                });
            }
            RedoOp::SetRelProp { id, key, value } => {
                self.edit_rel(*id, |props| {
                    props.insert(key.clone(), value.clone());
                });
            }
            RedoOp::RemoveRelProp { id, key } => {
                self.edit_rel(*id, |props| {
                    props.remove(key);
                });
            }
            RedoOp::AddLabels { id, labels } => {
                if let Some(after) = self.edit_node(*id, |n| {
                    for l in labels {
                        if !n.labels().iter().any(|x| x == l) {
                            Arc::make_mut(n.labels_arc_mut()).push(l.clone());
                        }
                    }
                }) {
                    self.note_label_set(&after);
                }
            }
            RedoOp::RemoveLabels { id, labels } => {
                if let Some(after) = self.edit_node(*id, |n| {
                    Arc::make_mut(n.labels_arc_mut()).retain(|l| !labels.contains(l));
                }) {
                    self.note_label_set(&after);
                }
            }
            RedoOp::CreateIndex { .. }
            | RedoOp::DropIndex { .. }
            | RedoOp::CreateConstraint { .. }
            | RedoOp::DropConstraint { .. }
            | RedoOp::CatalogIndexDetail { .. }
            | RedoOp::CatalogDerivedConstraint { .. }
            | RedoOp::PutDatabase { .. }
            | RedoOp::DropDatabase { .. }
            | RedoOp::PutGraphType { .. }
            | RedoOp::SetCurrentGraphType { .. }
            | RedoOp::PullIdentityPut { .. }
            | RedoOp::OntologySet { .. }
            | RedoOp::OntologyDrop { .. } => {}
        }
    }

    /// Edit a node the batch sees (its own copy, else the committed one);
    /// a node that is absent or deleted prices nothing. Returns the
    /// post-edit label list, so a label-mutating caller can price the set
    /// the edit leaves behind.
    fn edit_node(&mut self, id: NodeId, edit: impl FnOnce(&mut Node)) -> Option<Vec<String>> {
        let in_batch = self.nodes.contains_key(&id);
        let found = match self.nodes.get(&id) {
            Some(v) => v.clone(),
            None => (self.lookup_node)(id),
        };
        let mut n = found?;
        let before = live_node_account(&n, self.interner, self.charge);
        edit(&mut n);
        let after = live_node_account(&n, self.interner, self.charge);
        self.delta += version_edit(in_batch, before, after, &mut self.node_shapes, id);
        let labels = n.labels().to_vec();
        self.nodes.insert(id, Some(n));
        Some(labels)
    }

    /// Price the label-set entry `labels` leaves behind: the table's own
    /// bytes are charged once, at the first op whose post-state mints the
    /// set (a name no dictionary carries yet cannot be in any existing set;
    /// an all-interned combination is looked up, and the batch's own mints
    /// are remembered).
    fn note_label_set(&mut self, labels: &[String]) {
        let mut canonical = labels.to_vec();
        canonical.sort_unstable();
        canonical.dedup();
        if !self.minted_label_sets.insert(canonical.clone()) {
            return;
        }
        let mut ids = Vec::with_capacity(canonical.len());
        for name in &canonical {
            match self.interner.label_id(name) {
                Some(id) => ids.push(id),
                None => {
                    self.delta += crate::memory::label_set_table_bytes(canonical.len()) as i64;
                    return;
                }
            }
        }
        ids.sort_unstable();
        if self.interner.label_set_id(&ids).is_none() {
            self.delta += crate::memory::label_set_table_bytes(ids.len()) as i64;
        }
    }

    /// [`edit_node`](Self::edit_node)'s relationship twin.
    fn edit_rel(&mut self, id: RelId, edit: impl FnOnce(&mut PropertyMap)) {
        let in_batch = self.rels.contains_key(&id);
        let found = match self.rels.get(&id) {
            Some(v) => v.clone(),
            None => (self.lookup_rel)(id),
        };
        let Some(mut props) = found else { return };
        let before = rel_account(&props, self.interner);
        edit(Arc::make_mut(&mut props));
        let after = rel_account(&props, self.interner);
        self.delta += version_edit(in_batch, before, after, &mut self.rel_shapes, id);
        self.rels.insert(id, Some(props));
    }

    /// Placement only ever grows a span; the caller gets the high-water
    /// mark back so it can seed the next estimate — and keep it only when
    /// it accepts the slot. Only the chain spans this walk owns come back;
    /// the adjacency half is the graph-level estimator's own advance, and
    /// the one merge into the group seed happens at the admission entry
    /// point.
    fn finish(self) -> (RedoDelta, ChainSpanAdvance) {
        (
            RedoDelta {
                total: self.delta,
                spill: self.spill,
            },
            ChainSpanAdvance {
                node: self.node_shapes.span,
                rel: self.rel_shapes.span,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use relate_core::Value;

    use super::*;

    /// The estimator's price of a relationship not yet stored equals the
    /// live record's charge, and that charge is the record's own bytes over
    /// the property-less base — for the payment shape as for any other.
    #[test]
    fn a_relationship_is_charged_its_packed_record() {
        let interner = Interner::default();
        let account = |props: BTreeMap<String, Value>| {
            let estimated = rel_account(&PropertyMap::from(props.clone()), &interner);
            let live = LiveRel::from_parts(&interner, 1, 2, "PAID", props);
            assert_eq!(estimated, live_rel_account_live(&live));
            (estimated, live.props.record_len())
        };
        let (bare, empty_record) = account(BTreeMap::new());
        assert_eq!(empty_record, 0);
        let one = BTreeMap::from([("w".into(), Value::Int(5))]);
        let payment = BTreeMap::from([
            ("id".into(), Value::String("tx-1".into())),
            ("amount".into(), Value::Float(1.5)),
            ("ts".into(), Value::Int(9)),
        ]);
        for props in [one, payment] {
            let (charged, record) = account(props);
            assert!(record > 0);
            assert_eq!(charged, bare + record);
        }
    }

    #[test]
    fn long_string_index_exceeds_payload() {
        let mut n = Node::new(
            1,
            Arc::new(vec!["Person".into()]),
            relate_core::PropertyMap::share(BTreeMap::new()),
        );
        Arc::make_mut(n.properties_arc_mut())
            .insert("name".into(), Value::String("abcdefghij".into()));
        let interner = Interner::default();
        let plain = live_node_account(&n, &interner, &IndexCharge::default());
        let mut indexed = IndexCharge::default();
        indexed
            .text
            .entry("Person".into())
            .or_default()
            .insert("name".into());
        let with_grams = live_node_account(&n, &interner, &indexed);
        assert!(
            with_grams > plain,
            "a text index charges gram bytes; an unindexed string does not"
        );
        let char_len = 10u64;
        assert_eq!(
            with_grams - plain,
            crate::graph::trigram_count(char_len) * OVERHEAD_POSTING
        );
    }

    #[test]
    fn parts_account_matches_node_account() {
        // ADR-0063: the bulk-path charge from `LiveNode` parts must equal
        // the materialized-`Node` charge exactly (one shared core).
        let interner = Interner::default();
        // (labels, props) fixtures for one `Node` / `LiveNode` pair each.
        type Fixture = (Vec<&'static str>, Vec<(&'static str, Value)>);
        let cases: Vec<Fixture> = vec![
            (vec![], vec![]),
            (
                vec!["Person"],
                vec![("name", Value::String("Tomas 1".into()))],
            ),
            (
                vec!["Person", "Employee"],
                vec![
                    ("name", Value::String("Åsa 🦀".into())),
                    ("id", Value::Int(7)),
                    ("score", Value::Float(1.5)),
                    ("nick", Value::String("x".into())),
                ],
            ),
            // A literal "*" label collides with the any-label bucket.
            (vec!["*"], vec![("s", Value::String("abc".into()))]),
        ];
        for (labels, props) in cases {
            let n = Node::new(
                1,
                Arc::new(labels.iter().map(|l| l.to_string()).collect()),
                relate_core::PropertyMap::share(
                    props
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.clone()))
                        .collect::<std::collections::BTreeMap<_, _>>(),
                ),
            );
            let live = LiveNode::from_parts(
                &interner,
                labels.iter().map(|l| l.to_string()).collect(),
                props
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.clone()))
                    .collect(),
            );
            let none = IndexCharge::default();
            assert_eq!(
                live_node_account(&n, &interner, &none),
                live_node_account_live(&live, &interner, &none),
                "labels={labels:?} props={props:?}"
            );
        }
    }

    /// A node with a string, an int, a point and a temporal, every one
    /// indexed: the byte total the pre-packed-read accounting produced.
    fn mixed_fixture() -> (Interner, Vec<(&'static str, Value)>, IndexCharge) {
        let props = vec![
            ("name", Value::String("Tomas Åsa".into())),
            ("age", Value::Int(41)),
            (
                "loc",
                Value::Point(Box::new(relate_core::PointValue {
                    srid: 7203,
                    x: 1.5,
                    y: 2.5,
                    z: None,
                })),
            ),
            (
                "born",
                Value::Temporal(Box::new(relate_core::Temporal::Date(
                    chrono::NaiveDate::from_ymd_opt(1984, 2, 29).expect("a date"),
                ))),
            ),
        ];
        let mut charge = IndexCharge::default();
        for key in ["age", "born"] {
            charge
                .range
                .entry("Person".into())
                .or_default()
                .insert(key.into());
        }
        charge
            .text
            .entry("Person".into())
            .or_default()
            .insert("name".into());
        charge
            .point
            .entry("Person".into())
            .or_default()
            .insert("loc".into());
        (Interner::default(), props, charge)
    }

    #[test]
    fn mixed_property_node_account_is_pinned() {
        const PINNED: u64 = 443; // 451 before the label ids became a set id (ADR-0900)
        let (interner, props, charge) = mixed_fixture();
        let n = Node::new(
            1,
            Arc::new(vec!["Person".into()]),
            relate_core::PropertyMap::share(
                props
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.clone()))
                    .collect::<BTreeMap<_, _>>(),
            ),
        );
        let live = LiveNode::from_parts(
            &interner,
            vec!["Person".into()],
            props
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        );
        assert_eq!(live_node_account(&n, &interner, &charge), PINNED);
        assert_eq!(live_node_account_live(&live, &interner, &charge), PINNED);
    }

    #[test]
    fn live_account_allocates_nothing_per_string_property() {
        let interner = Interner::default();
        let allocations_for = |count: usize| {
            let live = LiveNode::from_parts(
                &interner,
                vec!["Person".into()],
                (0..count)
                    .map(|i| (format!("s{i}"), Value::String(format!("value {i}").into())))
                    .collect(),
            );
            let charge = IndexCharge::default();
            crate::test_support::allocations(|| live_node_account_live(&live, &interner, &charge)).1
        };
        assert_eq!(allocations_for(4), allocations_for(40));
    }
}
