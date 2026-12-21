//! Compact live records and version-chain structures (ADR-0033); the typed
//! adjacency chunks live in [`crate::adjacency`].
//! Public `Node` / `Relationship` maps are materialized at the API boundary.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock};

use relate_core::{Node, NodeId, PropertyMap, RelId, Relationship, Result, Value};
use relate_ir::Direction;
use relate_names::{LabelId, LabelSetId, PropKeyId, RelTypeId};

/// Other endpoint of `rid` given `current` and direction.
pub(crate) fn hop_other(
    current: NodeId,
    start: NodeId,
    end: NodeId,
    dir: Direction,
) -> Option<NodeId> {
    match dir {
        Direction::Outgoing => (start == current).then_some(end),
        Direction::Incoming => (end == current).then_some(start),
        Direction::Both => {
            if start == current {
                Some(end)
            } else if end == current {
                Some(start)
            } else {
                None
            }
        }
    }
}

/// One restore slice's names: one interner lookup per distinct name
/// instead of one per row, so concurrent load workers do not convoy on the
/// interner's shard locks. Interned ids never change, so a slice-lived
/// cache cannot go stale.
#[derive(Default)]
pub(crate) struct NameCache {
    /// Property-key names seen by this slice. A separate map from
    /// [`Self::labels`] and [`Self::rel_types`]: key ids are a dictionary of
    /// their own (ADR-0900), numerically independent of the other two, so
    /// the three never mix.
    names: HashMap<Box<str>, (PropKeyId, Arc<str>)>,
    /// Label names seen by this slice. Its own map and its own id space
    /// (ADR-0900), never mixed with [`Self::names`] or [`Self::rel_types`].
    labels: HashMap<Box<str>, LabelId>,
    /// Relationship-type names seen by this slice. Its own map and its own
    /// id space (ADR-0900), never shared with [`Self::names`] or
    /// [`Self::labels`].
    rel_types: HashMap<Box<str>, RelTypeId>,
}

impl NameCache {
    /// `name`'s property-key id and shared spelling, interning it in the
    /// key dictionary on first sight.
    pub(crate) fn shared(&mut self, interner: &Interner, name: &str) -> (PropKeyId, Arc<str>) {
        if let Some((id, spelling)) = self.names.get(name) {
            return (*id, Arc::clone(spelling));
        }
        let id = interner.intern_key(name);
        let spelling = interner.key_name_arc(id);
        self.names.insert(name.into(), (id, Arc::clone(&spelling)));
        (id, spelling)
    }

    /// `name`'s property-key id, interning it on first sight.
    pub(crate) fn id(&mut self, interner: &Interner, name: &str) -> PropKeyId {
        if let Some((id, _)) = self.names.get(name) {
            return *id;
        }
        self.shared(interner, name).0
    }

    /// `name`'s label id, interning it in the label dictionary on first
    /// sight. Never consults [`Self::names`]: that map carries the
    /// property-key id space, whose ids are not label ids.
    pub(crate) fn label_id(&mut self, interner: &Interner, name: &str) -> LabelId {
        if let Some(id) = self.labels.get(name) {
            return *id;
        }
        let id = interner.intern_label(name);
        self.labels.insert(name.into(), id);
        id
    }

    /// `name`'s rel-type id, interning it in the rel-type dictionary on
    /// first sight. Never consults [`Self::names`]: that map carries the
    /// property-key id space, whose ids are not rel-type ids.
    pub(crate) fn rel_type_id(&mut self, interner: &Interner, name: &str) -> RelTypeId {
        if let Some(id) = self.rel_types.get(name) {
            return *id;
        }
        let id = interner.intern_rel_type(name);
        self.rel_types.insert(name.into(), id);
        id
    }
}
/// The empty property map every node and relationship stub shares.
pub(crate) fn empty_properties() -> Arc<relate_core::PropertyMap> {
    static EMPTY: OnceLock<Arc<relate_core::PropertyMap>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(relate_core::PropertyMap::new())))
}
mod compact_props;
mod interner;
pub(crate) mod label_sets;
mod record;
mod rel_types;
mod segmented;
pub(crate) mod token_dict;

#[cfg(test)]
pub(crate) use self::interner::take_get_id_calls;
pub(crate) use self::interner::Interner;

pub(crate) use self::rel_types::RelTypes;

use self::compact_props::add_bytes;
pub(crate) use self::compact_props::{CompactProps, PropsView};
pub(crate) use self::record::{
    gather, utf8_char_range, Fixed, Gathered, Slot, StrBlock, StrConst, StrRef, ValueRef, STR_BLOCK,
};

#[derive(Clone, Debug)]
pub(crate) struct LiveNode {
    /// The node's label set (ADR-0900 decision 7): a 4-byte hash-consed id,
    /// set 0 the empty set. Reads resolve through the interner's table.
    pub labels: LabelSetId,
    pub props: CompactProps,
}

impl LiveNode {
    /// The one constructor both spellings feed: the interned label set and
    /// the compact property record.
    fn with(labels: LabelSetId, props: CompactProps) -> Self {
        Self { labels, props }
    }

    pub(crate) fn from_parts(
        interner: &Interner,
        labels: Vec<String>,
        properties: BTreeMap<String, Value>,
    ) -> Self {
        let label_ids: Vec<LabelId> = labels.iter().map(|l| interner.intern_label(l)).collect();
        Self::with(
            interner.intern_label_set(&label_ids),
            CompactProps::from_map(interner, properties),
        )
    }

    /// [`Self::from_parts`] over a restore slice's [`NameCache`] and a row
    /// read in place: the labels' interner lookups collapse to one per
    /// distinct label, and the row's shared properties are read, not
    /// cloned out of their map.
    pub(crate) fn from_parts_cached(
        interner: &Interner,
        names: &mut NameCache,
        labels: &[String],
        properties: &PropertyMap,
    ) -> Self {
        let label_ids: Vec<LabelId> = labels.iter().map(|l| names.label_id(interner, l)).collect();
        Self::with(
            interner.intern_label_set(&label_ids),
            CompactProps::from_map_ref(interner, names, properties),
        )
    }

    /// The node's interned label ids, sorted and unique — the one read of
    /// the label field. The ids live in the interner's set table, so every
    /// reader passes the interner it belongs to.
    pub(crate) fn label_ids<'a>(&self, interner: &'a Interner) -> &'a [LabelId] {
        interner.label_set_ids(self.labels)
    }

    /// The materialized node with the set's shared label list: the result
    /// path. Every node of the same set shares one `Arc`.
    pub(crate) fn to_node(&self, id: NodeId, interner: &Interner) -> Node {
        self.to_node_with(id, interner.label_set_strings(self.labels), interner)
    }

    /// [`Self::to_node`] with a fresh, unshared label list — the redo
    /// estimate's shape. The estimate is a pure read: building the set's
    /// shared list would charge the interner's byte account mid-measurement,
    /// inflating the batch delta it just computed.
    pub(crate) fn to_node_uncached(&self, id: NodeId, interner: &Interner) -> Node {
        let labels = interner.label_strings(self.label_ids(interner));
        self.to_node_with(id, Arc::new(labels), interner)
    }

    fn to_node_with(&self, id: NodeId, labels: Arc<Vec<String>>, interner: &Interner) -> Node {
        Node::new(
            id,
            labels,
            relate_core::PropertyMap::share(self.props.to_property_map(interner)),
        )
    }

    /// Whether the set carries `label` — a binary search: the ids are
    /// sorted by the table's canonical spelling.
    pub(crate) fn has_label(&self, interner: &Interner, label: LabelId) -> bool {
        self.label_ids(interner).binary_search(&label).is_ok()
    }

    /// Every id in `lids` present — the containment half of
    /// `Graph::node_matches` at the id level, so a raw-version re-check
    /// (the index seek's `finish_ids`) rides the same predicate the
    /// materialized check spells, never a second `iter().all` copy.
    pub(crate) fn has_labels(&self, interner: &Interner, lids: &[LabelId]) -> bool {
        lids.iter().all(|lid| self.has_label(interner, *lid))
    }

    /// The property under interned key id `kid` — a plan-resolved token
    /// reads the interned key, not the name (ADR-0541).
    pub(crate) fn prop_by_id(&self, kid: PropKeyId) -> Option<Value> {
        self.props.view().get_owned(kid)
    }

    /// Label bytes plus tagged property JSON. The Parquet codec adds the
    /// fixed width of its Int64 columns.
    pub(crate) fn checkpoint_bytes(&self, interner: &Interner) -> Result<u64> {
        let mut bytes = 0u64;
        for label in self.label_ids(interner) {
            bytes = add_bytes(bytes, interner.label_name(*label).len() as u64)?;
        }
        add_bytes(bytes, self.props.tagged_json_len(interner)?)
    }

    pub(crate) fn stub(&self, id: NodeId, interner: &Interner) -> Node {
        Node::new(
            id,
            interner.label_set_strings(self.labels),
            empty_properties(),
        )
    }
}

/// The property whose integer value orders a relationship among its hops
/// (ADR-0035).
pub(crate) const TS_KEY: &str = "ts";

/// A relationship's live row. The type's name is the dictionary's
/// (ADR-0900), read through the id; the properties are the packed record a
/// node keeps (ADR-0909), and none of them means no allocation.
#[derive(Clone, Debug)]
pub(crate) struct LiveRel {
    pub start: NodeId,
    pub end: NodeId,
    pub type_id: RelTypeId,
    pub props: CompactProps,
}

impl LiveRel {
    pub(crate) fn from_parts(
        interner: &Interner,
        start: NodeId,
        end: NodeId,
        rel_type: &str,
        properties: BTreeMap<String, Value>,
    ) -> Self {
        Self {
            start,
            end,
            type_id: interner.intern_rel_type(rel_type),
            props: CompactProps::from_map(interner, properties),
        }
    }

    /// [`Self::from_parts`] over a restore slice's [`NameCache`] and a row
    /// read in place: the type's and the keys' interner lookups collapse to
    /// one per distinct name, and the row's shared properties are read, not
    /// cloned out of their map.
    pub(crate) fn from_parts_cached(
        interner: &Interner,
        names: &mut NameCache,
        start: NodeId,
        end: NodeId,
        rel_type: &str,
        properties: &PropertyMap,
    ) -> Self {
        Self {
            start,
            end,
            type_id: names.rel_type_id(interner, rel_type),
            props: CompactProps::from_map_ref(interner, names, properties),
        }
    }

    /// The integer [`TS_KEY`] value the adjacency orders this relationship
    /// by. `ts_key` is that name's interned id (`None`: no entity ever
    /// carried it), resolved by the caller so a walk over many rows looks
    /// it up once.
    pub(crate) fn ts(&self, ts_key: Option<PropKeyId>) -> Option<i64> {
        match self.props.view().get(ts_key?)? {
            ValueRef::Int(ts) => Some(ts),
            _ => None,
        }
    }

    pub(crate) fn to_rel(&self, id: RelId, interner: &Interner) -> Relationship {
        Relationship::new(
            id,
            self.start,
            self.end,
            String::from(interner.rel_type_name(self.type_id)),
            relate_core::PropertyMap::share(self.props.to_property_map(interner)),
        )
    }

    pub(crate) fn stub(&self, id: RelId, interner: &Interner) -> Relationship {
        Relationship::new(
            id,
            self.start,
            self.end,
            String::from(interner.rel_type_name(self.type_id)),
            empty_properties(),
        )
    }

    /// Type-name bytes plus tagged property JSON. The Parquet codec adds the
    /// fixed width of its Int64 columns.
    pub(crate) fn checkpoint_bytes(&self, interner: &Interner) -> Result<u64> {
        add_bytes(
            interner.rel_type_name(self.type_id).len() as u64,
            self.props.tagged_json_len(interner)?,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The result seam shares one label list per distinct label set: two
    /// live nodes carrying the same labels materialize into `Node`s that
    /// point at the same `Arc`, so a returned row clones a handle instead of
    /// rebuilding the strings.
    #[test]
    fn nodes_with_the_same_label_set_share_one_label_arc() {
        let i = Interner::default();
        let mut props = BTreeMap::new();
        props.insert("age".to_string(), Value::Int(1));
        let a = LiveNode::from_parts(&i, vec!["Person".into(), "User".into()], props);
        let b = LiveNode::from_parts(&i, vec!["Person".into(), "User".into()], BTreeMap::new());
        let na = a.to_node(1, &i);
        let nb = b.to_node(2, &i);
        assert_eq!(na.labels(), nb.labels());
        assert!(
            Arc::ptr_eq(na.labels_arc(), nb.labels_arc()),
            "the same label set must share one cached Arc"
        );
        // A different set is a different `Arc`.
        let c = LiveNode::from_parts(&i, vec!["Person".into()], BTreeMap::new());
        let nc = c.to_node(3, &i);
        assert!(!Arc::ptr_eq(na.labels_arc(), nc.labels_arc()));
    }

    fn payment() -> BTreeMap<String, Value> {
        BTreeMap::from([
            ("id".into(), Value::String("tx-1".into())),
            ("amount".into(), Value::Int(10)),
            ("ts".into(), Value::Int(99)),
        ])
    }

    /// `{id, amount, ts}` once had a payload form of its own. It is an
    /// ordinary packed record: the kinds survive (an integer amount stays an
    /// integer), and a restored row equals a created one.
    #[test]
    fn a_payment_shaped_relationship_round_trips_through_the_packed_record() {
        let i = Interner::default();
        let created = LiveRel::from_parts(&i, 1, 2, "PAID", payment());
        let row = PropertyMap::from(payment());
        let restored =
            LiveRel::from_parts_cached(&i, &mut NameCache::default(), 1, 2, "PAID", &row);
        assert_eq!(created.props, restored.props);
        assert_eq!(created.type_id, restored.type_id);

        let rel = created.to_rel(7, &i);
        assert_eq!(rel.rel_type(), "PAID");
        assert_eq!(rel.properties(), &row);
        assert_eq!(created.stub(7, &i).rel_type(), "PAID");
    }

    #[test]
    fn ts_is_the_integer_property_only() {
        let i = Interner::default();
        let ts = |props| LiveRel::from_parts(&i, 1, 2, "PAID", props).ts(i.key_id(TS_KEY));
        assert_eq!(ts(BTreeMap::new()), None, "the name is not interned yet");
        assert_eq!(ts(payment()), Some(99));
        assert_eq!(ts(BTreeMap::from([("ts".into(), Value::Float(9.0))])), None);
        assert_eq!(ts(BTreeMap::from([("amount".into(), Value::Int(1))])), None);
    }

    /// A relationship without properties owns no heap at all: its whole cost
    /// is the slot.
    #[test]
    fn a_bare_relationship_allocates_nothing() {
        let i = Interner::default();
        i.intern_rel_type("KNOWS");
        let (live, allocs, bytes) = crate::test_support::allocations(|| {
            LiveRel::from_parts(&i, 1, 2, "KNOWS", BTreeMap::new())
        });
        assert_eq!((live.props.record_len(), allocs, bytes), (0, 0, 0));
    }
}
