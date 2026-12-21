//! The compact live property map nodes and relationships share (ADR-0033)
//! and its tagged-JSON byte counters, in their own module:
//! the store's property-record half, split out of `store.rs` so the parent
//! keeps the live records (the repo's one-theme-per-file shape).

use std::collections::BTreeMap;
use std::io::Write;

use relate_core::{Error, PropertyMap, Result, Value};
use relate_names::PropKeyId;

use super::record::{encode, RecordView, Slot, ValueRef};
use super::{Interner, NameCache};
use crate::props::is_stored_property;

/// One entity's properties as a packed record (ADR-0909): the exact-size
/// byte buffer [`encode`] builds, read in place through [`PropsView`]. An
/// entity with no properties holds the empty record, which owns no
/// allocation.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CompactProps {
    record: Box<[u8]>,
}

/// The borrowed read over a property record: `get`, `iter` and `len`
/// answering [`ValueRef`].
#[derive(Clone, Copy)]
pub struct PropsView<'a>(RecordView<'a>);

impl<'a> PropsView<'a> {
    pub(crate) fn get(&self, key: PropKeyId) -> Option<ValueRef<'a>> {
        self.0.get(key.raw())
    }

    /// [`Self::get`] decoded straight to an owned value; see
    /// `RecordView::get_owned`.
    #[inline]
    pub(crate) fn get_owned(&self, key: PropKeyId) -> Option<relate_core::Value> {
        self.0.get_owned(key.raw())
    }

    /// [`Self::get_owned`] trying position `*hint` first; see
    /// `RecordView::get_owned_hinted`.
    #[inline]
    pub(crate) fn get_owned_hinted(
        &self,
        key: PropKeyId,
        hint: &mut usize,
    ) -> Option<relate_core::Value> {
        self.0.get_owned_hinted(key.raw(), hint)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (PropKeyId, ValueRef<'a>)> {
        self.0.iter().map(|(k, v)| (PropKeyId::from_raw(k), v))
    }

    /// The number of properties the record holds.
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    /// The undecoded value of `key`, for the column gather, trying
    /// position `*hint` first; see `RecordView::slot_hinted`.
    pub(crate) fn slot_hinted(&self, key: PropKeyId, hint: &mut usize) -> Option<Slot<'a>> {
        self.0.slot_hinted(key.raw(), hint)
    }
}

impl CompactProps {
    /// Pack `entries`. Callers hand over admitted properties (storable
    /// values, one entry per interned key), the invariant [`encode`]
    /// checks.
    pub(crate) fn pack<'a>(entries: impl IntoIterator<Item = (PropKeyId, &'a Value)>) -> Self {
        let record = encode(entries.into_iter().map(|(k, v)| (k.raw(), v)))
            .expect("admitted properties are storable and their key ids are distinct");
        Self { record }
    }

    pub(crate) fn from_map(interner: &Interner, map: BTreeMap<String, Value>) -> Self {
        let entries: Vec<(PropKeyId, Value)> = map
            .into_iter()
            .map(|(key, value)| (interner.intern_key(&key), value))
            .collect();
        Self::pack(entries.iter().map(|(key, value)| (*key, value)))
    }

    /// [`Self::from_map`] over a shared map read in place — the restore
    /// row's shape: keys are interned through the slice's [`NameCache`], so
    /// each distinct key is looked up once per slice, and the values are
    /// read in place, never cloned.
    pub(crate) fn from_map_ref(
        interner: &Interner,
        names: &mut NameCache,
        map: &PropertyMap,
    ) -> Self {
        Self::pack(
            map.iter()
                .filter(|(_, value)| is_stored_property(value))
                .map(|(key, value)| (names.id(interner, key), value)),
        )
    }

    /// The record's byte length: its whole heap, and what the byte account
    /// charges for it.
    pub(crate) fn record_len(&self) -> u64 {
        self.record.len() as u64
    }

    /// The `BTreeMap` staging [`Self::to_property_map`] is checked against.
    #[cfg(test)]
    pub(crate) fn to_map(&self, interner: &Interner) -> BTreeMap<String, Value> {
        self.iter()
            .map(|(k, v)| (String::from(interner.key_name(k)), v.to_owned()))
            .collect()
    }

    /// The properties in the representation the result seam shares: the
    /// same name-sorted entries `PropertyMap`'s `From<BTreeMap>` produces
    /// ([`PropertyMap::from_entries`] sorts by key and keeps the last of a
    /// repeated key), built without staging a `BTreeMap` first.
    pub(crate) fn to_property_map(&self, interner: &Interner) -> PropertyMap {
        PropertyMap::from_entries(
            self.iter()
                .map(|(k, v)| (String::from(interner.key_name(k)), v.to_owned()))
                .collect(),
        )
    }

    pub(crate) fn len(&self) -> usize {
        self.view().len()
    }

    /// A borrowed read over the record, yielding [`ValueRef`].
    pub(crate) fn view(&self) -> PropsView<'_> {
        PropsView(RecordView::new(&self.record))
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (PropKeyId, ValueRef<'_>)> {
        self.view().iter()
    }

    pub(crate) fn keys_as_strings(&self, interner: &Interner) -> Vec<String> {
        self.iter()
            .map(|(k, _)| String::from(interner.key_name(k)))
            .collect()
    }

    /// Re-encode the record with `key` set to `value`, or removed when
    /// `value` is `None`.
    fn rewrite(&mut self, key: PropKeyId, value: Option<Value>) {
        let kept: Vec<(PropKeyId, Value)> = self
            .iter()
            .filter(|(k, _)| *k != key)
            .map(|(k, v)| (k, v.to_owned()))
            .collect();
        *self = Self::pack(
            kept.iter()
                .map(|(k, v)| (*k, v))
                .chain(value.as_ref().map(|v| (key, v))),
        );
    }

    pub(crate) fn set(&mut self, key: PropKeyId, value: Value) {
        self.rewrite(key, Some(value));
    }

    pub(crate) fn remove(&mut self, key: PropKeyId) {
        if self.view().get(key).is_some() {
            self.rewrite(key, None);
        }
    }

    /// Tagged JSON byte length of this map, borrowing each value.
    pub(crate) fn tagged_json_len(&self, interner: &Interner) -> Result<u64> {
        json_len(&BorrowedProps {
            interner,
            props: self,
        })
    }
}

/// The one overflow message the byte-count arithmetic reports.
const BYTE_OVERFLOW_MSG: &str = "checkpoint byte count overflow";

struct ByteCount(u64);

impl Write for ByteCount {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_add(buf.len() as u64)
            .ok_or_else(|| std::io::Error::other(BYTE_OVERFLOW_MSG))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_len(value: &impl serde::Serialize) -> Result<u64> {
    let mut sink = ByteCount(0);
    serde_json::to_writer(&mut sink, value).map_err(|e| Error::storage(e.to_string()))?;
    Ok(sink.0)
}

pub(super) fn add_bytes(sum: u64, extra: u64) -> Result<u64> {
    sum.checked_add(extra)
        .ok_or_else(|| Error::storage(BYTE_OVERFLOW_MSG))
}

/// Property map serialized in stored order. JSON object length does not
/// depend on key order; values serialize through [`Value`]'s tagged form.
struct BorrowedProps<'a> {
    interner: &'a Interner,
    props: &'a CompactProps,
}

impl serde::Serialize for BorrowedProps<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.props.len()))?;
        for (key, value) in self.props.iter() {
            map.serialize_entry(self.interner.key_name(key), &value.to_owned())?;
        }
        map.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_support::{allocations, ladder_probe_props, LADDER_PROBE_COUNTS as COUNTS};

    fn row(n: usize) -> std::sync::Arc<PropertyMap> {
        PropertyMap::share(ladder_probe_props(n))
    }

    /// Eight properties of the StackOverflow store's shape: four integers
    /// and four short strings (ADR-0909's census: 8.8 properties a node,
    /// 46% strings).
    fn post_shape() -> BTreeMap<String, Value> {
        let text = |s: &str| Value::String(s.into());
        BTreeMap::from([
            ("Id".into(), Value::Int(4_821_903)),
            ("Score".into(), Value::Int(12)),
            ("ViewCount".into(), Value::Int(1840)),
            ("AnswerCount".into(), Value::Int(3)),
            ("Title".into(), text("Sorting a list of tuples")),
            ("Tags".into(), text("<python><sorting>")),
            ("CreationDate".into(), text("2010-03-13T09:12:45")),
            ("OwnerName".into(), text("tomas_k")),
        ])
    }

    /// The direct shared-map build matches the `BTreeMap` staging path
    /// exactly. The record stores insertion order, so both paths must
    /// produce the same name-sorted entries and fitted capacity.
    #[test]
    fn to_property_map_matches_the_btreemap_staging_path() {
        let interner = Interner::default();
        let mut p = CompactProps::default();
        // Insert out of name order: the map must come back name-sorted.
        p.set(interner.intern_key("zeta"), Value::Int(1));
        p.set(interner.intern_key("alpha"), Value::Int(2));
        p.set(interner.intern_key("mid"), Value::Int(3));
        let direct = p.to_property_map(&interner);
        let staged = PropertyMap::from(p.to_map(&interner));
        assert_eq!(direct, staged);
        assert_eq!(direct.slot_capacity(), staged.slot_capacity());
        let keys: Vec<&str> = direct.keys().map(String::as_str).collect();
        assert_eq!(keys, ["alpha", "mid", "zeta"]);
    }

    #[test]
    fn a_post_shaped_node_packs_into_150_bytes_and_an_empty_one_allocates_nothing() {
        let interner = Interner::default();
        let post = post_shape();
        // Intern outside the measured section: the interner allocates.
        let (packed, allocs, _) = allocations(|| CompactProps::from_map(&interner, post.clone()));
        assert_eq!(packed.len(), 8);
        assert!(packed.record_len() <= 150, "{} bytes", packed.record_len());
        assert_eq!(packed.to_map(&interner), post);

        let (empty, allocs_empty, bytes_empty) =
            allocations(|| CompactProps::from_map(&interner, BTreeMap::new()));
        assert_eq!((empty.record_len(), allocs_empty, bytes_empty), (0, 0, 0));
        assert!(allocs > 0);
    }

    #[test]
    fn a_record_round_trips_through_set_and_remove() {
        let interner = Interner::default();
        for n in COUNTS {
            let mut p = CompactProps::from_map_ref(&interner, &mut NameCache::default(), &row(n));
            let mut want = ladder_probe_props(n);
            assert_eq!(p.len(), n);
            assert_eq!(p.to_map(&interner), want, "n = {n}");

            p.set(interner.intern_key("extra"), Value::String("x".into()));
            want.insert("extra".into(), Value::String("x".into()));
            assert_eq!(p.to_map(&interner), want, "n = {n}");

            p.set(interner.intern_key("extra"), Value::Int(-1));
            want.insert("extra".into(), Value::Int(-1));
            assert_eq!(p.to_map(&interner), want, "n = {n}");

            p.remove(interner.intern_key("extra"));
            want.remove("extra");
            assert_eq!(p.to_map(&interner), want, "n = {n}");
            assert_eq!(p, CompactProps::from_map(&interner, want), "n = {n}");
        }
    }

    #[test]
    fn the_tagged_json_length_counts_the_serialized_map() {
        let interner = Interner::default();
        let post = post_shape();
        let p = CompactProps::from_map(&interner, post.clone());
        let want = serde_json::to_vec(&post).unwrap().len() as u64;
        assert_eq!(p.tagged_json_len(&interner).unwrap(), want);
    }

    /// ADR-0929 on a packed record: the record is exactly sized however it is
    /// built, so a map-built node holds `record_len` bytes and no dead slots,
    /// and equals a restored one.
    #[test]
    fn a_map_built_record_is_exactly_sized() {
        let interner = Interner::default();
        for n in COUNTS {
            let p = CompactProps::from_map(&interner, ladder_probe_props(n).into_iter().collect());
            assert_eq!(p.len(), n);
            let shared = PropertyMap::share(ladder_probe_props(n));
            let restored =
                CompactProps::from_map_ref(&interner, &mut NameCache::default(), &shared);
            assert_eq!(p.record_len(), restored.record_len());
        }
    }

    #[test]
    fn a_map_built_record_drops_unstored_values() {
        let interner = Interner::default();
        let mut map: BTreeMap<String, Value> = ladder_probe_props(5).into_iter().collect();
        map.insert("nothing".into(), Value::Null);
        let p = CompactProps::from_map(&interner, map);
        assert_eq!(p.len(), 5);
    }
}
