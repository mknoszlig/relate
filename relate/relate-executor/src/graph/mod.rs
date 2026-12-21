use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use std::sync::{Arc, Mutex, RwLock};

use relate_catalog::{Catalog, ConstraintDef, IndexDef};
use relate_core::{Namespace, Node, NodeId, PropertyMap, RelId, Relationship, Result, Value};
use relate_names::LabelId;

use crate::adjacency::{SealedArena, TypedAdj};
use crate::group_key::GroupKey;
use crate::memory::ChainShape;
use crate::pull_identity::PullIdentityIndex;
use crate::redo::{self, RedoOp};
use crate::store::{Interner, LiveNode, LiveRel, RelTypes, TS_KEY};

use constraint_keys::ConstraintKeyIndex;
use count_state::{CountDelta, CountStats};

// The count-only reader's probe shape (LABS-370 round 3, F-1-5): re-exported
// for the recognizer in `exec` — the window itself lives on `Graph`.
pub(crate) use count_state::{CountProbe, LabelSetCount};
// The GRAPH COUNTS payload's per-kind entry shape, from the snapshot
// sibling that owns the whole payload family.
pub(crate) use count_snapshot::TokenCounts;
pub(crate) use homogeneity::{EndpointLabelFilter, HomogeneityProof};

/// A live entity addressed by kind: an id alone does not say whether it names
/// a node or a relationship, so every kind-dependent decision takes this pair
/// rather than a bare id beside a separate selector. The maintained
/// constraint-key map stores its holders as one (`graph/constraint_keys`) and
/// the overlay's delete accounting nets a create per kind (`overlay/writes`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum EntityId {
    Node(NodeId),
    Rel(RelId),
}

mod access;
#[allow(unused_imports)]
pub(crate) use access::{NodeScanRange, DEFAULT_SCAN_CHUNK};
mod accounting;
#[cfg(any(test, feature = "test-hooks"))]
pub(crate) mod build_counter;
mod label_set;
#[cfg(test)]
pub(crate) use build_counter::BuildCounter;
pub(crate) use label_set::LabelIdRange;
mod engine_api;

mod adj_guards;
pub(crate) use adj_guards::{
    AdjReadGuards, LabelRequest, MorselReadGuards, NodeReadGuard, RelReadGuard,
};
mod adjacency;
mod apply_redo;
mod homogeneity;
mod write_window;
use write_window::WriteWindow;
#[cfg(test)]
mod write_phase_tests;
// The research-only heap-census harness (ADR-0476 quarantine shape): the
// testing example of the same name reads it through the research feature.
// Private module with root re-exports only (one public path per item).
#[cfg(feature = "research")]
pub(crate) mod census;
mod chain;
mod conflict;
pub(crate) mod constraint_keys;
mod contains_memo;
mod count_snapshot;
mod count_state;
mod declared;
pub use declared::RangeIndexGroup;
mod degree_stats;
mod degree_stats_estimate;
mod degree_stats_incident;
mod derived_migration;
mod dirty_span;
mod entity_mutation;
mod fulltext_corpus_cache;
mod fulltext_edit_journal;
pub(crate) use fulltext_corpus_cache::{CacheBuild, CacheServe, StaleCorpus};
mod id_vec;
mod index;
mod index_lookup;
mod index_postings;
pub(crate) mod index_reads;
mod key_stats;
mod two_hop_stats;
#[cfg(test)]
mod two_hop_stats_tests;
pub(crate) use key_stats::{
    heavy_count as key_heavy_count, is_admitted as key_value_admitted, PublishedKeyStats,
};
mod label_mutation;
mod label_probe;
mod label_reclaim;
mod pair_postings;
mod pin;
mod prop_read;
mod prop_store;
mod property_counts;
pub(crate) use prop_store::ViewScratch;
pub use prop_store::{PropFold, PropStore, PublishedRow};
mod query_stats;
#[cfg(feature = "vortex-store")]
mod vortex_store;
pub use pin::{DetachedPin, PinHandle, SnapshotPin};
#[cfg(feature = "vortex-store")]
pub use vortex_store::{attach_vortex_store, VortexStore};
mod range_seek;
mod rebuild;
mod recheck;
mod redo_preflight;
mod rel_postings;
pub(crate) use range_seek::{range_holds, EqualityValues, RangeSeek};
mod restore;
mod schema_api;
mod services;
mod shard;
mod single_prop_seek;
// Research-only (speed-of-light kernels), quarantined behind the
// non-default `research` cargo feature (ADR-0476): absent from every
// default build and every bundle.
#[cfg(feature = "research")]
pub mod sol;
// Research-only: the live-read family the sol kernel reads (the
// helpers this quarantine used to inline in the module root; the
// qpp half retired with its prototype, ADR-0478).
#[cfg(feature = "research")]
mod research;
#[cfg(test)]
pub(crate) mod test_support;
mod theater;
mod token_changes;
pub use token_changes::{AppliedTokenChanges, TokenSet};
mod unposted;
mod vector_companion;
pub(crate) use vector_companion::Companion as VectorCompanion;
mod vector_dirty;

use contains_memo::ContainsMemo;
#[cfg(test)]
pub(crate) use contains_memo::CONTAINS_SAMPLE_BOUND;
pub use declared::StringIndex;
#[cfg(test)]
pub(crate) use declared::WalkOutcome;
pub(crate) use declared::NEAREST_MAX_K;
pub(crate) use declared::{
    spatial_holds, trigram_count, Extremum, OrderedPostedWalk, OrderedWalkStart, SpatialSeek,
    StringSeek,
};
use declared::{GramIndex, PointIndex, RangeIndex};
use fulltext_corpus_cache::FulltextWriteScope;
use index::Indexes;
// One canonical provenance type (LABS-643): defined beside the planner's
// `PatternStats` contract that consumes it, re-exported so the executor's
// construction sites and tests keep the one path.
#[cfg(test)]
pub(crate) use label_probe::take_label_probe_checks;
pub(crate) use label_probe::LabelProbe;
pub use query_stats::QueryStats;
// One public path (index stays private): the whole-graph index-rebuild
// count the facade's reopen tests read (LABS-1112's empty-replay skip).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use index::take_index_rebuilds;
// The vector companion's served-search count (ADR-0424), read by the facade's
// differential test and the executor's own serve-path unit tests.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub use vector_companion::take_vector_companion_serves;
// The graph-level fulltext corpus cache's build and serve counts (ADR-0781).
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub use fulltext_corpus_cache::{take_fulltext_corpus_builds, take_fulltext_corpus_serves};
// The adjacency side the `test-hooks` sealed-chunk seam is read by, so the
// storage open tests can name the direction across the crate boundary.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use adjacency::Side;
#[cfg(test)]
pub(crate) use adjacency::HOP_BATCH;
pub(crate) use adjacency::{HopBuf, PeerHop};
pub use relate_planner::ContainsCount;
pub(crate) use services::StoreServices;

use theater::TheaterData;

/// The core-store map: integer keys, FxHash — SipHash + the default
/// hasher on dense engine-generated ids was profiled as a top-2 cost
/// (LABS-337/LABS-358); ADR-0355's rule: a key that is attacker-writable
/// must not use it.
pub(crate) type CoreMap<K, V> = dashmap::DashMap<K, V, crate::hash_seed::FxBuildHasher>;

/// The store's token resolver (ADR-0541): the facade hands the graph to the
/// planner beside its statistics, so plan-time resolution reads the same
/// interner execution does.
impl relate_names::TokenResolver for Graph {
    fn resolve_label(&self, name: &str) -> relate_names::Token<relate_names::LabelId> {
        self.interner.resolve_label(name)
    }

    fn resolve_rel_type(&self, name: &str) -> relate_names::Token<relate_names::RelTypeId> {
        self.interner.resolve_rel_type(name)
    }

    fn resolve_key(&self, name: &str) -> relate_names::Token<relate_names::PropKeyId> {
        self.interner.resolve_key(name)
    }
}

impl Graph {
    /// The store's token interner — where a live record's label-set id
    /// resolves (the overlay's scan predicate and the fork helpers read it
    /// through this accessor, ADR-0900 decision 7).
    pub(crate) fn interner(&self) -> &Interner {
        &self.interner
    }

    /// A node's current live labels in the interned domain (u32 ids) —
    /// the histogram's key domain, read through [`live_version`] rather than
    /// a snapshot-visible one: the histogram is maintained at create time,
    /// inside the writing transaction, where the just-created node is not yet
    /// visible at `commit_ts` (the bug the first version of this read had —
    /// every bump looped over zero labels). The `xmax == 0` convention
    /// matches the rebuild's live-rel scan.
    pub(in crate::graph) fn live_label_ids(&self, node: NodeId) -> Vec<LabelId> {
        self.nodes
            .get(&node)
            .and_then(|vers| {
                vers.live()
                    .map(|v| v.live.label_ids(&self.interner).to_vec())
            })
            .unwrap_or_default()
    }
}

pub(crate) use theater::{apply_show_overlay, DatabasesCatalog, ShowSchema};
pub use theater::{CheckpointTheater, DatabaseEntry, SchemaSnapshot};

/// An exhaustible `i64` id counter shared by the committed graph counters and
/// the overlay scratch counters. Both allocate the current value and advance;
/// both must fail rather than wrap once `i64::MAX` is reached. The two atomic
/// widths exist because the overlay seeds its counters from the graph's.
pub(crate) trait ExhaustibleIdCounter {
    fn try_alloc_id(&self) -> Option<i64>;
}

impl ExhaustibleIdCounter for AtomicI64 {
    fn try_alloc_id(&self) -> Option<i64> {
        // `try_update` is `fetch_update`'s name since Rust 1.95 (the old
        // name is deprecated in 1.99). It retries a lost race itself and
        // returns `Err` only for the closure's `None` — the counter at
        // its ceiling — so `.ok()` is "not allocated".
        self.try_update(Ordering::Relaxed, Ordering::Relaxed, |id| {
            if (0..i64::MAX).contains(&id) {
                Some(id + 1)
            } else {
                None
            }
        })
        .ok()
    }
}

impl ExhaustibleIdCounter for AtomicU64 {
    fn try_alloc_id(&self) -> Option<i64> {
        self.try_update(Ordering::Relaxed, Ordering::Relaxed, |id| {
            (id < i64::MAX as u64).then_some(id + 1)
        })
        .ok()
        .map(|id| id as i64)
    }
}

/// The `DeleteConnectedNode` execution error, shared by every node-delete
/// path so the message never drifts between them. The class token leads the
/// payload: live Neo4j 2026.10.1 reports the
/// `ConstraintVerificationFailed` class (G1001), and the bindings recover
/// it through the one nested-class scan of still-stringly payloads. The
/// token composes from the typed class vocabulary, so its spelling cannot
/// drift from the scan's.
pub(crate) fn delete_connected_node_error() -> relate_core::Error {
    relate_core::Error::execution(format!(
        "{}: DeleteConnectedNode: Cannot delete node with relationships unless DETACH",
        relate_error::NestedErrorClass::ConstraintVerificationFailed.as_str(),
    ))
}

/// The one typed reply for a relationship whose endpoint is not a live node:
/// the create path's semantic error, shared by the overlay's create, the
/// primitive's endpoint validation, and the redo preflight.
pub(crate) fn missing_rel_endpoint_error() -> relate_core::Error {
    relate_core::Error::semantic("cannot create relationship on missing node")
}

/// Allocate the next exhaustible id from `counter`, mapping exhaustion to the
/// caller's `<what> ID exhausted` error.
pub(crate) fn alloc_exhaustible_id(counter: &impl ExhaustibleIdCounter, what: &str) -> Result<i64> {
    counter
        .try_alloc_id()
        .ok_or_else(|| relate_core::Error::execution(format!("{what} ID exhausted")))
}

#[derive(Debug, Clone, Default)]
pub struct Procedure {
    pub name: String,
    pub arg_names: Vec<String>,
    /// Cypher type names (`STRING`, `INTEGER`, `NUMBER`, …) aligned with `arg_names`.
    pub arg_types: Vec<String>,
    pub yield_names: Vec<String>,
    pub rows: Vec<BTreeMap<String, Value>>,
}

use access::{live_version, visible_version};
use chain::{Chain, Ver};
use id_vec::IdVec;

/// The one MVCC version-chain record: node and rel chains share the shape
/// (and, via [`cow`], the copy-on-write policy) through the aliases below.
type NodeVer = Ver<LiveNode>;
type RelVer = Ver<LiveRel>;

pub(crate) fn node_version_stride() -> u64 {
    std::mem::size_of::<NodeVer>() as u64
}

pub(crate) fn rel_version_stride() -> u64 {
    std::mem::size_of::<RelVer>() as u64
}

/// The in-map size of an inline node slot: the row and its birth timestamp.
/// One id slot, including the discriminant. The floor charges the vector
/// of these, not a hash-map entry (ADR-0532).
pub(crate) fn node_slot() -> u64 {
    id_vec::slot::<Chain<LiveNode>>()
}

pub(crate) fn rel_slot() -> u64 {
    id_vec::slot::<Chain<LiveRel>>()
}

pub(crate) fn adj_slot() -> u64 {
    id_vec::slot::<TypedAdj>()
}

/// One sealed span-table id slot, the stride of the sealed arena's dense
/// span array (ADR-0599) — the span table's own one spelling of it.
fn sealed_slot() -> u64 {
    crate::adjacency::span_stride()
}

pub(crate) fn node_value() -> u64 {
    std::mem::size_of::<Chain<LiveNode>>() as u64
}

pub(crate) fn rel_value() -> u64 {
    std::mem::size_of::<Chain<LiveRel>>() as u64
}

fn adj_value() -> u64 {
    std::mem::size_of::<TypedAdj>() as u64
}

/// Copy-on-write over `id`'s slot ([`Chain::cow`]) at `ts`.
fn cow<Live: Clone>(ts: u64, map: &IdVec<Chain<Live>>, id: i64) -> Option<Live> {
    map.get_mut(&id)?.cow(ts)
}

#[derive(Debug)]
pub struct Graph {
    /// Which fixed namespace of the store this graph is (ADR-0116 §1, §10).
    /// The executor needs it for namespace-qualified element ids (ADR-0116
    /// §7); `neo4j` is the default so existing construction sites are
    /// unchanged.
    namespace: Namespace,
    /// Store-level services (procedure registry, LOAD CSV policy, preview
    /// set) shared by every namespace graph of a store (ADR-0116 §10) as one
    /// `Arc` bundle. Not a field consumers can reach: the `Arc` identity is
    /// the one-bundle invariant, so access goes through
    /// [`Graph::procedure`], [`Graph::has_procedure`],
    /// [`Graph::register_procedure`], [`Graph::csv_policy`],
    /// [`Graph::preview`], [`Graph::databases`],
    /// [`Graph::configure_load_csv`], [`Graph::configure_preview`] and
    /// [`Graph::share_services_from`].
    services: Arc<StoreServices>,
    /// The attached experimental property store's whole state (ADR-0665):
    /// the shared cell, the publication feed's pending rows, and their
    /// write-lifecycle hooks — the bundle lives beside its contract in
    /// [`prop_store`](super::prop_store).
    attached_store: prop_store::AttachedStore,
    next_node_id: AtomicI64,
    next_rel_id: AtomicI64,
    /// Last published commit (ADR-0012 / ADR-0013). Stored after apply (ADR-0018).
    published_ts: AtomicU64,
    /// Monotonic counter incremented on every write start and abort rebuild so
    /// optimistic degree-count readers detect any intervening write without
    /// ABA races (ADR-0739).
    write_epoch: AtomicU64,
    /// Explicit restore/idle/write lifecycle and buffered redo log.
    write_window: WriteWindow,
    nodes: IdVec<Chain<LiveNode>>,
    rels: IdVec<Chain<LiveRel>>,
    out_adj: IdVec<TypedAdj>,
    in_adj: IdVec<TypedAdj>,
    /// The sealed tier, one graph-level node-major arena per direction
    /// (ADR-0551 / ADR-0599): a node's compressed chunks and versioned
    /// tombstones. An entry exists only where a fold or a delete's tombstone
    /// landed, so a node that never folds pays nothing; the delta slot stays
    /// 24 bytes.
    sealed_out: SealedArena,
    sealed_in: SealedArena,
    /// LABS-851 (the structure round): the counting operator's count
    /// state — per-type rel counts, (start-label, type, end-label) pair
    /// counts, per-label live node counts, and the total live node
    /// count — as one bundle behind one mutex (the `indexes: Indexes`
    /// precedent), so the windowed-consistency invariant is structural:
    /// the count-only reader holds the one guard across its exactness
    /// check and reads, every bump takes the same guard, and a future
    /// arm's state lands inside the bundle instead of as another
    /// sibling lock. Per-field semantics, charges, and the bump/rebuild
    /// discipline live with the type in `graph/count_state.rs`.
    count_stats: Mutex<CountStats>,
    /// ADR-0864: the exact per-key property counts of both kinds, moved at
    /// the sites that install, change or remove a live row's properties
    /// (`graph/property_counts.rs`).
    property_counts: Mutex<property_counts::PropertyCounts>,
    /// LABS-351: per-(label, rel-type) out-degree histogram, log2-bucketed
    /// (bucket k counts nodes of the label whose out-degree on the rel type
    /// is 2^k..2^(k+1)-1). The mean degree (`rel_type_rows / label_rows`)
    /// lies on the heavy-tailed shape where the hub join applies; the
    /// histogram's tail is the honest degree for start-selection and
    /// gate estimates. This is the HIGH-WATER degree, not the live one:
    /// the typed adjacency keeps tombstoned entries (its chunk length
    /// never shrinks), so the bucket only ever moves up on create — a
    /// floor that can only overestimate and never miss a supernode,
    /// which is exactly the conservative direction a gate needs. The
    /// adjacency rebuild recomputes it from the live rels in one pass.
    /// Estimate state the counting operator never reads — it stays
    /// beside the count bundle, not inside it.
    degree_histograms: Mutex<degree_stats::DegreeHistograms>,
    /// Bounded exact two-hop (Markov-2) middle-node counts computed at
    /// seal/compaction and wholesale rebuild (`two_hop_stats.rs`).
    two_hop_stats: Mutex<two_hop_stats::TwoHopTable>,
    /// ADR-0439: the maintained, single-version per-constraint committed
    /// tuple map (`unique`/`key` constraints, node and relationship). Unlike
    /// the lazily built postings in [`Indexes`], this map is eagerly current;
    /// `graph/constraint_keys/mod.rs` owns its charge family and
    /// backfill/rebuild lifecycle; `simulation.rs` owns the op classification
    /// and the entity simulation; `seams.rs` the `apply_redo` maintenance;
    /// `ddl.rs` the batch DDL accumulator; `admission.rs` the commit-time
    /// admission probe; `estimate.rs` the entry-growth estimate (one-way: the
    /// admission and estimate sides import the map's vocabulary).
    constraint_keys: Mutex<ConstraintKeyIndex>,
    interner: Interner,
    catalog: Mutex<Catalog>,
    pub(crate) theater: Mutex<TheaterData>,
    /// Cached committed `SchemaSnapshot` for read admission (`schema_api.rs`).
    schema_cache: schema_api::SchemaSnapshotCache,
    /// Exact old definitions whose enforcement was absent from a legacy image/WAL.
    legacy_unenforced: Mutex<HashMap<String, ConstraintDef>>,
    stats: Mutex<QueryStats>,
    /// All lazily maintained index state: the label index, the equality and
    /// declared pair maps, the interned sentinels and the committed index
    /// memory charge — one bundle, [`Indexes`].
    indexes: Indexes,
    /// LABS-643: the committed epoch's memoized sampled `CONTAINS`
    /// estimates — the plan-stats read
    /// ([`Graph::pattern_contains_rows`](crate::Graph::pattern_contains_rows))
    /// answers without a TEXT index by sampling, and the executor's
    /// per-row start-selection estimate must not resample per row. See
    /// [`ContainsMemo`] for the epoch reset and the cap.
    contains_memo: Mutex<ContainsMemo>,
    /// Source-scoped pull identity (ADR-0080).
    pull_identity: PullIdentityIndex,
    /// ADR-0687: the interned tokens the applied writes changed since the
    /// last publication drained the set, plus whether a schema op landed.
    /// The mutation seams report here while they hold the entity's version;
    /// `Shared`'s commit tail folds the drained set into the per-token
    /// last-changed table.
    changed_tokens: Mutex<AppliedTokenChanges>,
    /// Ids mutated since the last successful checkpoint (ADR-0022).
    dirty_nodes: Mutex<HashSet<NodeId>>,
    dirty_rels: Mutex<HashSet<RelId>>,

    /// In-flight snapshot pins (ADR-0038); slot encoding and lifecycle live in [`pin::PinSlots`].
    pin_slots: pin::PinSlots,
    /// Live graph + index logical bytes (ADR-0042).
    used_bytes: AtomicU64,
}

impl Default for Graph {
    fn default() -> Self {
        let interner = Interner::default();
        let indexes = Indexes::new(&interner);
        Self {
            namespace: Namespace::Neo4j,
            services: Arc::new(StoreServices::default()),
            attached_store: Default::default(),
            next_node_id: AtomicI64::new(0),
            next_rel_id: AtomicI64::new(0),
            published_ts: AtomicU64::new(0),
            write_epoch: AtomicU64::new(0),
            write_window: WriteWindow::default(),
            nodes: IdVec::default(),
            rels: IdVec::default(),
            out_adj: IdVec::default(),
            in_adj: IdVec::default(),
            sealed_out: SealedArena::default(),
            sealed_in: SealedArena::default(),
            count_stats: Mutex::new(CountStats::default()),
            property_counts: Mutex::new(property_counts::PropertyCounts::default()),
            degree_histograms: Mutex::new(degree_stats::DegreeHistograms::default()),
            two_hop_stats: Mutex::new(two_hop_stats::TwoHopTable::default()),
            constraint_keys: Mutex::new(ConstraintKeyIndex::default()),
            interner,
            catalog: Mutex::new(Catalog::default()),
            theater: Mutex::new(TheaterData::default()),
            schema_cache: schema_api::SchemaSnapshotCache::default(),
            indexes,
            contains_memo: Mutex::new(ContainsMemo::default()),
            legacy_unenforced: Mutex::new(HashMap::new()),
            stats: Mutex::new(QueryStats::default()),
            pull_identity: PullIdentityIndex::default(),
            changed_tokens: Mutex::new(AppliedTokenChanges::default()),
            dirty_nodes: Mutex::new(HashSet::new()),

            dirty_rels: Mutex::new(HashSet::new()),
            pin_slots: pin::PinSlots::default(),
            used_bytes: AtomicU64::new(0),
        }
    }
}

fn visible(xmin: u64, xmax: u64, ts: u64) -> bool {
    xmin != 0 && xmin <= ts && (xmax == 0 || xmax > ts)
}

fn checked_persisted_id(id: i64, what: &str) -> Result<i64> {
    relate_core::validate_persisted_id(id, what)?;
    Ok(id + 1)
}

fn requires_enforced_label(def: &ConstraintDef) -> bool {
    def.kind
        .parse::<relate_model::ConstraintType>()
        .is_ok_and(|kind| kind.is_enforced_label_kind())
}

fn matching_enforced_label(def: &ConstraintDef, c: &relate_model::Constraint) -> bool {
    c.label == def.label
        && c.properties == def.properties
        && def.kind.parse::<relate_model::ConstraintType>() == Ok(c.constraint_type)
        && c.property_type == def.property_type
        && c.constraint_type
            .enforced_label_site()
            .is_some_and(|site| site.is_relationship() == def.relationship)
        && c.enforced_label
            .as_deref()
            .is_some_and(|label| !label.is_empty())
}

/// ADR-0450's one legacy-resolution rule, one row at a time: a field-less
/// catalog row resolves its enforced label from its current-shape twin —
/// the derived record under its own name, whose label the caller holds.
/// A row that already carries the label keeps it, and a field-less row
/// resolves to the same identity its twin would have, so an upgraded
/// store keeps its old skip behavior.
/// [`crate::overlay::catalog::resolve_enforced_labels`] maps this rule
/// over a whole set (the twin's label looked up by name in the derived
/// index); the replay plan's held-row comparison applies it to the one
/// row under a derived name.
pub(crate) fn resolve_enforced_label(def: &mut ConstraintDef, twin_label: Option<&str>) {
    if def.enforced_label.is_none() {
        def.enforced_label = twin_label.map(str::to_string);
    }
}

/// Whether a derived record names an enforced label at all: its kind
/// requires one and the label is present and non-empty. The per-entry core
/// both checkpoint gates share (each keeps its own error mapping).
fn has_enforced_label(c: &relate_model::Constraint) -> bool {
    c.constraint_type.is_enforced_label_kind()
        && c.enforced_label
            .as_deref()
            .is_some_and(|label| !label.is_empty())
}

impl Graph {
    /// Whether the committed current graph type could carry property
    /// default values (CIP-262): the committed-theater half of the
    /// statement boundary's scratch-aware gate
    /// ([`ExecGraph::has_property_defaults`] answers over both
    /// vintages). A false positive only costs one overlay read.
    pub(crate) fn has_property_defaults(&self) -> bool {
        let theater = self.theater.lock().expect("theater lock poisoned");
        spec_has_property_defaults(&theater.current_graph_type)
    }

    /// Which fixed namespace of the store this graph is (ADR-0116 §1).
    pub fn namespace(&self) -> Namespace {
        self.namespace
    }

    /// Set the graph's namespace identity. Called by the store when it
    /// creates or swaps a namespace slot (ADR-0116 §10); not public API.
    #[doc(hidden)]
    pub fn set_namespace(&mut self, namespace: Namespace) {
        self.namespace = namespace;
    }

    pub fn commit_ts(&self) -> u64 {
        self.published_ts.load(Ordering::Acquire)
    }

    /// Whether a base write window is in flight (`begin_write`..
    /// `commit_write` / `apply_redo`): the maintained statistics are
    /// already bumped for it, but the commit is not published yet — a
    /// concurrent reader must not answer from them (the count-only
    /// short-circuit's exactness precondition, LABS-370 v1 follow-up).
    pub(crate) fn in_write_window(&self) -> bool {
        self.write_window.is_writing()
    }

    /// Snapshot of monotonic `write_epoch` used to verify that no write
    /// started, committed, or aborted across an optimistic degree-count pass
    /// (ADR-0739).
    pub(crate) fn write_epoch_snapshot(&self) -> u64 {
        self.write_epoch.load(Ordering::Acquire)
    }

    pub fn set_commit_ts(&self, ts: u64) {
        self.published_ts.store(ts, Ordering::Release);
    }

    pub fn next_node_id(&self) -> NodeId {
        self.next_node_id.load(Ordering::Relaxed)
    }

    pub fn set_next_node_id(&self, id: NodeId) {
        self.next_node_id.store(id, Ordering::Relaxed);
    }

    /// Raise the next-node-id floor to `id`, never lower it — the
    /// [`GraphImport::bump_next_node_id`](relate_engine_api::GraphImport::bump_next_node_id)
    /// seeding op.
    pub fn bump_next_node_id(&self, id: NodeId) {
        self.next_node_id.fetch_max(id, Ordering::Relaxed);
    }

    pub fn next_rel_id(&self) -> RelId {
        self.next_rel_id.load(Ordering::Relaxed)
    }

    fn mark_node_dirty(&self, id: NodeId) {
        self.dirty_nodes.lock().unwrap().insert(id);
        // The attached store's publication feed (ADR-0665 versioning
        // step 1): the same choke point the checkpoint dirty set reads.
        // One acquire load when nothing is attached — the default path
        // never pays the second mutex for a set nobody drains.
        self.attached_store.mark_dirty(id);
    }

    fn mark_rel_dirty(&self, id: RelId) {
        self.dirty_rels.lock().unwrap().insert(id);
    }

    pub fn set_next_rel_id(&self, id: RelId) {
        self.next_rel_id.store(id, Ordering::Relaxed);
    }

    /// Raise the next-rel-id floor to `id`, never lower it — the
    /// [`GraphImport::bump_next_rel_id`](relate_engine_api::GraphImport::bump_next_rel_id)
    /// seeding op.
    pub fn bump_next_rel_id(&self, id: RelId) {
        self.next_rel_id.fetch_max(id, Ordering::Relaxed);
    }

    fn read_ts(&self) -> u64 {
        self.pending_commit_ts()
    }

    fn alloc_node_id(&self) -> Result<NodeId> {
        alloc_exhaustible_id(&self.next_node_id, "node")
    }

    fn alloc_rel_id(&self) -> Result<RelId> {
        alloc_exhaustible_id(&self.next_rel_id, "relationship")
    }

    pub fn reset_stats(&self) {
        *self.stats.lock().unwrap() = QueryStats::default();
    }

    pub fn node_at(&self, id: NodeId, ts: u64) -> Option<Node> {
        self.nodes
            .get(&id)
            .and_then(|vers| visible_version(&vers, ts).map(|v| v.live.to_node(id, &self.interner)))
    }

    /// Label-only view of a node — no property-map materialization (ADR-0033).
    /// Callers that only need labels avoid `node_at`, which builds the full
    /// property map per node (the profile-hot `CompactProps::to_map` path).
    pub fn node_labels_at(&self, id: NodeId, ts: u64) -> Option<Vec<String>> {
        self.nodes.get(&id).and_then(|vers| {
            visible_version(&vers, ts)
                .map(|v| (*self.interner.label_set_strings(v.live.labels)).clone())
        })
    }

    pub fn rel_at(&self, id: RelId, ts: u64) -> Option<Relationship> {
        self.rels
            .get(&id)
            .and_then(|vers| visible_version(&vers, ts).map(|v| v.live.to_rel(id, &self.interner)))
    }

    /// Endpoints only — expand / BFS must not materialize property maps (ADR-0033).
    pub fn rel_ends_at(&self, id: RelId, ts: u64) -> Option<(NodeId, NodeId)> {
        self.rels
            .get(&id)
            .and_then(|vers| visible_version(&vers, ts).map(|v| (v.live.start, v.live.end)))
    }

    /// Snapshot-visible `(start, end, type_id)` without materializing properties
    /// (ADR-0739).
    pub(crate) fn rel_identity_at(
        &self,
        id: RelId,
        ts: u64,
    ) -> Option<(NodeId, NodeId, relate_names::RelTypeId)> {
        self.rels.get(&id).and_then(|vers| {
            visible_version(&vers, ts).map(|v| (v.live.start, v.live.end, v.live.type_id))
        })
    }

    /// The rel's LIVE identity — its endpoints and type (round 3,
    /// LABS-370 F-1-2): the live version found by [`live_version`], not
    /// a ts-probe — the maintained-statistics paths run inside the write
    /// window, where a rel created earlier in the same batch is
    /// invisible at `commit_ts` (its xmin > commit_ts) and one deleted
    /// in the batch keeps a live-looking pre-delete version. The type
    /// rides along because a re-used rel id can come back as a different
    /// rel type: a live-incidence match must hold on all three axes,
    /// not the endpoints alone.
    fn rel_live_identity(&self, id: RelId) -> Option<(NodeId, NodeId, relate_names::RelTypeId)> {
        self.rels.get(&id).and_then(|vers| {
            live_version(&vers).map(|v| (v.live.start, v.live.end, v.live.type_id))
        })
    }

    pub fn node_stub_at(&self, id: NodeId, ts: u64) -> Option<Node> {
        self.nodes
            .get(&id)
            .and_then(|vers| visible_version(&vers, ts).map(|v| v.live.stub(id, &self.interner)))
    }

    pub fn rel_stub_at(&self, id: RelId, ts: u64) -> Option<Relationship> {
        self.rels
            .get(&id)
            .and_then(|vers| visible_version(&vers, ts).map(|v| v.live.stub(id, &self.interner)))
    }

    pub fn node_prop_at(&self, id: NodeId, ts: u64, key: &str) -> Option<Value> {
        self.interner
            .key_id(key)
            .and_then(|kid| self.node_prop_id_at(id, ts, kid))
    }

    pub fn rel_prop_at(&self, id: RelId, ts: u64, key: &str) -> Option<Value> {
        self.interner
            .key_id(key)
            .and_then(|kid| self.rel_prop_id_at(id, ts, kid))
    }

    pub fn node_prop_keys_at(&self, id: NodeId, ts: u64) -> Vec<String> {
        self.nodes
            .get(&id)
            .and_then(|vers| {
                visible_version(&vers, ts).map(|v| v.live.props.keys_as_strings(&self.interner))
            })
            .unwrap_or_default()
    }

    pub fn rel_prop_keys_at(&self, id: RelId, ts: u64) -> Vec<String> {
        self.rels
            .get(&id)
            .and_then(|vers| {
                visible_version(&vers, ts).map(|v| v.live.props.keys_as_strings(&self.interner))
            })
            .unwrap_or_default()
    }

    pub(crate) fn rel_visible_at(&self, id: RelId, ts: u64) -> bool {
        self.rels
            .get(&id)
            .is_some_and(|vers| visible_version(&vers, ts).is_some())
    }

    pub fn node(&self, id: NodeId) -> Option<Node> {
        self.node_at(id, self.read_ts())
    }

    /// [`Self::node`] with a fresh label list — the redo estimate's read.
    /// The estimate must stay a pure measurement: `node` shares the set's
    /// label strings, whose first build charges the interner's byte
    /// account, a charge the estimate would then attribute to the batch.
    fn node_uncached(&self, id: NodeId) -> Option<Node> {
        let ts = self.read_ts();
        self.nodes.get(&id).and_then(|vers| {
            visible_version(&vers, ts).map(|v| v.live.to_node_uncached(id, &self.interner))
        })
    }

    pub fn rel(&self, id: RelId) -> Option<Relationship> {
        self.rel_at(id, self.read_ts())
    }

    /// Account of the relationship version visible at the read timestamp.
    fn visible_rel_account(&self, id: RelId) -> u64 {
        let ts = self.read_ts();
        self.rels
            .get(&id)
            .and_then(|vers| {
                visible_version(&vers, ts).map(|v| crate::memory::live_rel_account_live(v.live))
            })
            .unwrap_or(0)
    }

    /// The properties of the relationship version visible at the read
    /// timestamp — the redo estimate's read.
    fn rel_props(&self, id: RelId) -> Option<Arc<PropertyMap>> {
        let ts = self.read_ts();
        self.rels.get(&id).and_then(|vers| {
            visible_version(&vers, ts)
                .map(|v| PropertyMap::share(v.live.props.to_property_map(&self.interner)))
        })
    }

    pub fn node_exists(&self, id: NodeId) -> bool {
        self.node_visible_at(id, self.read_ts())
    }

    pub fn rel_exists(&self, id: RelId) -> bool {
        self.rel_visible_at(id, self.read_ts())
    }

    pub fn live_node_count(&self) -> usize {
        self.all_node_ids().len()
    }

    /// O(1) one-sided upper estimate of visible nodes (dense slot span plus
    /// overflow entries, holes and deleted version chains included). Because
    /// this never under-estimates live rows, cost gates comparing it against
    /// visible label counts stay conservative under delete churn without
    /// scanning or allocating.
    pub(crate) fn approx_node_count(&self) -> u64 {
        self.nodes.upper_len() as u64
    }

    /// O(1) one-sided upper estimate of visible relationships (dense slot span
    /// plus overflow entries, holes and deleted version chains included). Never
    /// under-estimates live relationships, without scanning or allocating.
    pub(crate) fn approx_rel_count(&self) -> usize {
        self.rels.upper_len()
    }

    fn recording(&self) -> bool {
        self.write_window.is_recording()
    }

    fn push_redo(&self, op: RedoOp) {
        self.write_window.push_redo(op);
    }

    fn bump_stats(&self, f: impl FnOnce(&mut QueryStats)) {
        f(&mut self.stats.lock().unwrap());
    }

    fn xmin_for_install(&self) -> u64 {
        let ts = self.pending_commit_ts();
        if ts == 0 {
            self.set_commit_ts(1);
            1
        } else {
            ts
        }
    }
}

/// Whether a graph-type spec could carry property default values
/// (CIP-262): any element type's property declares one, or any implied
/// label identifies another node element type (whose chain may inherit
/// one down). The one predicate both vintages of the statement
/// boundary's gate consult -- the committed theater
/// ([`Graph::has_property_defaults`]) and the scratch redo slice
/// ([`ExecGraph::has_property_defaults`]) -- so the two can never
/// answer the same yes/no differently.
pub(crate) fn spec_has_property_defaults(spec: &crate::graph_type::GraphTypeSpec) -> bool {
    let identifying: std::collections::BTreeSet<&str> = spec
        .node_types
        .iter()
        .map(|n| n.identifying_label.as_str())
        .collect();
    spec.node_types.iter().any(|n| {
        n.properties.iter().any(|p| p.default_value.is_some())
            || n.implied_labels
                .iter()
                .any(|l| identifying.contains(l.as_str()))
    }) || spec
        .edge_types
        .iter()
        .any(|e| e.properties.iter().any(|p| p.default_value.is_some()))
}

impl Graph {
    /// The one label-selection policy of the degree and count statistics families:
    /// `None` selects every label, `Some(wanted)` exactly that one.
    pub(crate) fn selects(wanted: Option<LabelId>, label: LabelId) -> bool {
        wanted.is_none_or(|wanted| wanted == label)
    }

    /// The one type-selection policy of the degree and count statistics families:
    /// `None` selects every type, `Some(wanted)` the listed ids.
    pub(crate) fn selects_type(
        wanted: Option<&[relate_names::RelTypeId]>,
        type_id: relate_names::RelTypeId,
    ) -> bool {
        wanted.is_none_or(|wanted| wanted.contains(&type_id))
    }

    pub(crate) fn node_visible_at(&self, id: NodeId, ts: u64) -> bool {
        self.nodes
            .get(&id)
            .is_some_and(|vers| visible_version(&vers, ts).is_some())
    }

    pub(crate) fn invalidate_schema_snapshot(&self) {
        self.schema_cache.invalidate();
    }
}

#[cfg(test)]
mod tests;
