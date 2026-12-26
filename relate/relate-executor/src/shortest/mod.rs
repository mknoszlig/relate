//! Shortest-path graph search behind the one shortest route (ADR-0186,
//! ADR-0189), which serves the `MATCH` clause and, lowered to the same
//! selector form, the expression form (ADR-0568).
//!
//! - [`pair`]: one shortest trail between two distinct nodes, by the
//!   ADR-0037 shallow intersection or the ADR-0034 bidirectional BFS.
//! - [`Search::dag`]: a layered single-source BFS that keeps shortest-path
//!   predecessors, with [`layered::Dag::trails`] enumerating them, and
//!   [`Search::closed`] for the shortest closed trails through one node.
//! - [`Search::sweep_levels`]: a multi-source bit-parallel level sweep that
//!   answers distance only, for a fan with a listed far side.
//! - [`class_walk::ClassWalk`]: the trails of one exact length between two
//!   nodes, the class enumeration of `SHORTEST k` and `SHORTEST k GROUPS`
//!   (ADR-0607).
//! - [`Search::for_each_pair_trail`]: streams the pair answer as trails; an
//!   all-path search grows a layered DAG from each end and streams their
//!   join lazily where they meet (ADR-0555, ADR-0601), sharing the layer
//!   step with [`Search::dag_layers`].
//!
//! Searches take the graph and the pattern's direction, types and hop
//! bounds, and return relationship-id trails; callers build paths with
//! [`path_from_trail`]. A route may also hand the searches a
//! per-relationship admission (ADR-0776) — an inline rel `WHERE` or
//! property map compiled once — consulted in the one hop reader below,
//! so every search applies it during the search. Every node entry and
//! every followed relationship is one cancellation check (ADR-0111,
//! ADR-0757), and every followed relationship one counted expansion.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use relate_core::{Error, NodeId, Path, RelId, Result};
use relate_ir::{Direction, NodePattern, PathPattern, RelPattern};

use crate::graph::{HopBuf, PeerHop};
use crate::overlay::ExecGraph;
use crate::store::RelTypes;

pub(crate) mod class_walk;
pub(crate) mod dag;
pub(crate) mod layered;
pub(crate) mod multi_source;
mod pair;
mod reach;
mod scratch;

#[cfg(test)]
pub(crate) use scratch::take_bfs_scratch_stats;
pub(crate) use scratch::BfsScratch;

/// 51N23: what a shortest-path route does when a start and end pair
/// resolves to one node.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommonEndNodes {
    /// The keyword selectors keep their closed trails.
    Allowed,
    /// The `shortestPath()`/`allShortestPaths()` function and expression
    /// forms reject the pair, unless the lower bound is 0: the zero-length
    /// path then answers it.
    Forbidden,
}

impl CommonEndNodes {
    /// The runtime half of 51N23 — the one predicate every engine arm that
    /// resolves a pair reads, beside the static half
    /// ([`reject_static_common_end_nodes`]).
    pub(crate) fn reject(self, start: NodeId, end: NodeId, min: u32) -> Result<()> {
        match self {
            CommonEndNodes::Allowed => Ok(()),
            CommonEndNodes::Forbidden if start == end && min > 0 => {
                Err(common_end_nodes_forbidden())
            }
            CommonEndNodes::Forbidden => Ok(()),
        }
    }
}

/// 51N23: the common-end-node rejection text (Neo4j's
/// `ShortestPathCommonEndNodesForbiddenException`, live Neo4j 2026.10.1).
pub(crate) fn common_end_nodes_forbidden() -> Error {
    Error::execution(
        "ShortestPathCommonEndNodes: The shortest path algorithm does not work when the start and end nodes are the same.",
    )
}

/// 51N23, statically: a `shortestPath()`/`allShortestPaths()` pattern that
/// names one node variable at both ends is rejected on every input row —
/// whatever the lower bound, before either engine looks at the graph (live
/// Neo4j 2026.10.1 raises on an empty graph). With no input row there is no
/// rejection, as live evaluates per row. A pair that distinct bindings
/// resolve to one node at run time is the other half
/// ([`CommonEndNodes::reject`]).
pub(crate) fn reject_static_common_end_nodes(path: &PathPattern) -> Result<()> {
    let same = path.is_shortest_path_function
        && path
            .boundary_nodes()
            .is_some_and(|(start, end)| start.variable.is_some() && start.variable == end.variable);
    if same {
        Err(common_end_nodes_forbidden())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod all_pair_tests;
#[cfg(test)]
mod hop_reader_tests;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;

#[cfg(test)]
thread_local! {
    static EXPANDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Count `n` relationships a shortest-path search followed. The counter
/// exists only in tests, for the bounded-expansion regression tests.
#[cfg(test)]
fn note_expands(n: usize) {
    EXPANDS.with(|c| c.set(c.get() + n as u64));
}

#[cfg(not(test))]
fn note_expands(_: usize) {}

/// Take and reset this thread's count of followed relationships.
#[cfg(test)]
pub(crate) fn take_shortest_expands() -> u64 {
    EXPANDS.with(|c| c.replace(0))
}

/// A route's per-relationship admission (ADR-0776): the compiled
/// predicate with its per-route memo, whether it reads only parameters
/// (row-invariant, so the pair partition's reach cache may share its
/// sets across the clause's rows) or the input row, and the serial id
/// its route's clause-scoped caches minted for it — the reach cache's
/// name for this one admission, never an allocation address a later
/// route could reuse. One value on [`Search::rels`]; every derived
/// search (`reversed`, a pair side, a closed-trail back search) clones
/// it and shares the `Rc`, so one memo survives them all.
#[derive(Clone)]
pub(crate) struct RelAdmission<'a> {
    /// `Ok(true)` when `rid` may be followed — memoised inside, one
    /// verdict per relationship per route whatever the searches scan.
    check: Rc<dyn Fn(RelId) -> Result<bool> + 'a>,
    /// Row-invariance and serial id — what the reach cache keys on.
    identity: AdmissionIdentity,
}

impl<'a> RelAdmission<'a> {
    /// The admission's constructor: the compiled check, its
    /// row-invariance fact (computed from the predicate's free
    /// variables — own-name-only reads parameters; a row-bound name
    /// does not), and the serial id the route's caches minted.
    pub(crate) fn new(
        check: Rc<dyn Fn(RelId) -> Result<bool> + 'a>,
        row_invariant: bool,
        id: u64,
    ) -> Self {
        Self {
            check,
            identity: AdmissionIdentity::new(row_invariant, id),
        }
    }

    /// Whether `rid` may be followed.
    pub(crate) fn admits(&self, rid: RelId) -> Result<bool> {
        (self.check)(rid)
    }

    /// The admission's identity, for the reach cache's key.
    pub(crate) fn identity(&self) -> &AdmissionIdentity {
        &self.identity
    }
}

/// What a reach cache needs to name one admission: whether it reads only
/// parameters (row-invariant, so its reach sets are valid across the
/// clause's rows) and the serial id the route's clause-scoped caches
/// minted for it — never an allocation address a later route could reuse.
/// Embedded by [`RelAdmission`] and [`EdgeAdmission`], so the identity
/// has one spelling.
#[derive(Clone, Copy)]
pub(crate) struct AdmissionIdentity {
    row_invariant: bool,
    id: u64,
}

impl AdmissionIdentity {
    fn new(row_invariant: bool, id: u64) -> Self {
        Self { row_invariant, id }
    }

    pub(crate) fn row_invariant(&self) -> bool {
        self.row_invariant
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }
}

/// A route's per-hop edge admission for 1-hop QPP-level `WHERE` predicates
/// that read multiple QPP variables (head, rel, tail) or cannot be promoted
/// to a single inner boundary node. Evaluated in the pattern's forward
/// `(head, rel, tail)` orientation regardless of whether the search is
/// running reversed.
#[derive(Clone)]
pub(crate) struct EdgeAdmission<'a> {
    check: Rc<dyn Fn(NodeId, RelId, NodeId) -> Result<bool> + 'a>,
    identity: AdmissionIdentity,
}

impl<'a> EdgeAdmission<'a> {
    pub(crate) fn new(
        check: Rc<dyn Fn(NodeId, RelId, NodeId) -> Result<bool> + 'a>,
        row_invariant: bool,
        id: u64,
    ) -> Self {
        Self {
            check,
            identity: AdmissionIdentity::new(row_invariant, id),
        }
    }

    pub(crate) fn admits(&self, head: NodeId, rid: RelId, tail: NodeId) -> Result<bool> {
        (self.check)(head, rid, tail)
    }

    /// The admission's identity, for the reach cache's key.
    pub(crate) fn identity(&self) -> &AdmissionIdentity {
        &self.identity
    }
}

/// Expansion-direction policy for shortest-path searches.
///
/// `BothWays` allows bidirectional BFS, shallow intersection, backward fan
/// anchoring, and final-level pull in multi-source sweeps. `Forward` restricts
/// every strategy to expand strictly forward from `start` so fallible QPP
/// predicates never inspect nodes unreachable from `start`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Growth {
    #[default]
    BothWays,
    Forward,
}

impl Growth {
    /// Whether backward expansion from `end` / targets is permitted.
    #[inline]
    pub(crate) fn allows_backward(self) -> bool {
        matches!(self, Self::BothWays)
    }

    /// Whether the next BFS step should expand the forward frontier: always
    /// `true` under [`Growth::Forward`], otherwise delegated to `cheaper`.
    #[inline]
    pub(super) fn prefers_front(self, cheaper: impl FnOnce() -> bool) -> bool {
        !self.allows_backward() || cheaper()
    }
}

/// Clause-hoisted PROFILE read tallies accumulated inside `shortest` and
/// flushed once per route run by `exec::gpm::shortest_route`, keeping
/// `shortest` free of any dependency on `crate::exec`.
#[derive(Default)]
pub(crate) struct SearchTallies {
    walks: Cell<u64>,
    hops: Cell<u64>,
}

impl SearchTallies {
    #[inline]
    fn record(&self, walks: u64, hops: u64) {
        self.walks.set(self.walks.get().saturating_add(walks));
        self.hops.set(self.hops.get().saturating_add(hops));
    }

    /// Take and reset the accumulated `(neighbor_walks, hop_expands)` pair.
    #[inline]
    pub(crate) fn take(&self) -> (u64, u64) {
        (self.walks.replace(0), self.hops.replace(0))
    }
}

/// What one pattern's searches follow. Every search returns trails of at
/// least one relationship and assumes `min` ≤ 1 (ADR-0189 sends larger
/// minimums to enumeration): callers answer `min` = 0 with the zero-length
/// path themselves, and `min` only picks the pair search's strategy.
#[derive(Clone)]
pub(crate) struct Search<'a, 'g> {
    pub graph: &'a ExecGraph<'g>,
    /// Relationship types to follow, resolved to interned ids once at the
    /// search's construction (LABS-801); [`RelTypes::Any`] follows every
    /// type.
    pub types: RelTypes,
    pub dir: Direction,
    pub min: u32,
    /// Longest trail in relationships; `u32::MAX` for no cap.
    pub max: u32,
    /// Keep every shortest predecessor of a node (all-path selectors)
    /// instead of the first one only.
    pub all: bool,
    /// A relationship the layered search never follows: the first hop of a
    /// closed trail, which the way back must not reuse.
    pub skip: Option<RelId>,
    /// The batched hop reader's reusable buffers, held for the search's
    /// life instead of allocated per node entered.
    pub scratch: RefCell<HopBuf>,
    /// Optional clause-hoisted BFS scratchpad shared across rows and
    /// derived searches (`reversed`). `None` falls back to per-search
    /// scratch buffers.
    pub bfs: Option<&'a RefCell<BfsScratch>>,
    /// Optional admission predicate for interior nodes (used by 1-hop
    /// quantified path patterns carrying inner node labels or predicates).
    /// `None` admits every interior node without overhead.
    pub interior: Option<Rc<dyn Fn(NodeId) -> Result<bool> + 'a>>,
    /// Pre-compiled static-label bitmap equivalent of `interior` when every
    /// interior node guard is a pure static-label check, allowing `grow` to
    /// probe labels in O(1) under a per-morsel [`crate::graph::NodeReadGuard`].
    pub interior_bitmap: Option<crate::graph::LabelSetBitmap>,
    /// Optional admission for the relationships the searches follow
    /// (ADR-0776): an inline rel `WHERE` or property map, or a lowered
    /// universal clause fold, the route compiled once. `None` admits
    /// every relationship without overhead; a set admission turns the
    /// hop reader's handoffs into one-hop batches.
    pub rels: Option<RelAdmission<'a>>,
    /// Optional per-hop edge admission for 1-hop QPP-level `WHERE` predicates
    /// evaluated in the pattern's `(head, rel, tail)` orientation.
    pub edges: Option<EdgeAdmission<'a>>,
    /// Whether this search is traversing against the pattern's forward
    /// direction (flipped by [`Self::reversed`]), so [`Self::admits_edge`]
    /// orients `(from, to)` back to `(head, tail)`.
    pub is_reversed: bool,
    /// Expansion-direction policy: `BothWays` for raise-free predicates,
    /// `Forward` when a QPP predicate may raise on unreachable nodes.
    pub growth: Growth,
    /// Optional clause-hoisted PROFILE read tallies shared across derived
    /// searches (`reversed`) and flushed once per route run by the caller.
    pub tallies: Option<&'a SearchTallies>,
}

impl Search<'_, '_> {
    /// Whether this search filters interior nodes through an admission predicate.
    pub(super) fn filters_interior(&self) -> bool {
        self.interior.is_some()
    }

    /// Whether `node` may appear as an interior node on a searched path.
    pub(super) fn admits_interior(&self, node: NodeId) -> Result<bool> {
        match &self.interior {
            None => Ok(true),
            Some(pred) => pred(node),
        }
    }

    /// Whether this search filters followed relationships through an
    /// admission predicate (ADR-0776).
    pub(super) fn filters_rels(&self) -> bool {
        self.rels.is_some()
    }

    /// Whether `rid` may be followed (ADR-0776): `true` with no
    /// admission, the admission's memoised verdict otherwise.
    #[inline]
    pub(super) fn admits_rel(&self, rid: RelId) -> Result<bool> {
        match &self.rels {
            None => Ok(true),
            Some(admission) => admission.admits(rid),
        }
    }

    /// Whether this search filters traversed hops through a QPP edge
    /// admission predicate.
    pub(super) fn filters_edges(&self) -> bool {
        self.edges.is_some()
    }

    /// Whether the hop `from -rid-> to` (in this search's traversal
    /// direction) satisfies the QPP edge admission in the pattern's
    /// `(head, rel, tail)` orientation.
    #[inline]
    pub(super) fn admits_edge(&self, from: NodeId, rid: RelId, to: NodeId) -> Result<bool> {
        match &self.edges {
            None => Ok(true),
            Some(admission) => {
                let (head, tail) = if self.is_reversed {
                    (to, from)
                } else {
                    (from, to)
                };
                admission.admits(head, rid, tail)
            }
        }
    }

    /// Sum the edge degrees of `nodes` under a single held `AdjReadGuards`
    /// acquisition, avoiding per-node `RwLock` churn during bidirectional BFS
    /// frontier selection.
    #[inline]
    pub(super) fn frontier_edges(&self, nodes: impl IntoIterator<Item = NodeId>) -> usize {
        let guards = self.graph.base().adj_read_guards();
        let mut total = 0usize;
        for node in nodes {
            total = total.saturating_add(guards.typed_adj_len(node, self.dir, &self.types));
        }
        total
    }
    /// The same search along the reversed direction.
    pub(crate) fn reversed(&self) -> Self {
        Self {
            dir: self.dir.flip(),
            is_reversed: !self.is_reversed,
            ..self.clone()
        }
    }

    /// Call `f` with each relationship followed out of `node` and the node
    /// it reaches.
    fn each_hop(&self, node: NodeId, mut f: impl FnMut(NodeId, RelId) -> Result<()>) -> Result<()> {
        self.each_hop_batch_along(self.dir, node, |hops| {
            hops.iter().try_for_each(|hop| f(hop.peer, hop.rid))
        })
    }

    /// Call `f` with each relationship followed out of `node` using a
    /// caller-owned [`HopBuf`], avoiding `RefCell` borrows inside tight BFS
    /// loops that already hold [`BfsScratch`].
    pub(super) fn each_hop_with_buf(
        &self,
        buf: &mut HopBuf,
        node: NodeId,
        mut f: impl FnMut(NodeId, RelId) -> Result<()>,
    ) -> Result<()> {
        self.each_hop_batch_with_buf(self.dir, buf, node, |hops| {
            hops.iter().try_for_each(|hop| f(hop.peer, hop.rid))
        })
    }

    /// Call `f` once per batch of at most `HOP_BATCH` relationships
    /// followed out of `node` along `dir`, each with the node it reaches,
    /// resolved at the snapshot. This is the one place a node entry and
    /// the relationships it follows are polled for cancellation
    /// (ADR-0757): the entry ticks once, and each batch ticks once per
    /// relationship it hands out, so callers do not tick again around a
    /// call. The window therefore counts relationships, not entries — a
    /// hub's one entry can follow thousands of relationships, and the
    /// kill latency stays bounded by one window of them.
    ///
    /// The per-relationship admission (ADR-0776) sits between the
    /// counted batch and the consumer: every scanned relationship still
    /// ticks and counts — the window stays conservative — while the
    /// consumer sees only admitted hops, in one-hop batches while any
    /// admission is set; the no-admission search keeps its whole-batch
    /// handoffs.
    fn each_hop_batch_along(
        &self,
        dir: Direction,
        node: NodeId,
        f: impl FnMut(&[PeerHop]) -> Result<()>,
    ) -> Result<()> {
        // Prefer the clause-hoisted `HopBuf` when available and not already
        // borrowed (e.g., by an enclosing `bidir` or re-entrant callback);
        // fall back to `self.scratch` for re-entrancy safety.
        let (mut buf, from_bfs) = match self.bfs.and_then(|c| c.try_borrow_mut().ok()) {
            Some(mut bfs) => (std::mem::take(bfs.hop_buf_mut()), true),
            None => (std::mem::take(&mut *self.scratch.borrow_mut()), false),
        };
        let result = self.each_hop_batch_with_buf(dir, &mut buf, node, f);
        if from_bfs {
            if let Some(mut bfs) = self.bfs.and_then(|c| c.try_borrow_mut().ok()) {
                *bfs.hop_buf_mut() = buf;
            }
        } else {
            *self.scratch.borrow_mut() = buf;
        }
        result
    }

    fn each_hop_batch_with_buf(
        &self,
        dir: Direction,
        buf: &mut HopBuf,
        node: NodeId,
        mut f: impl FnMut(&[PeerHop]) -> Result<()>,
    ) -> Result<()> {
        self.graph.cancel_tick()?;
        self.graph
            .try_for_each_hop_batch(node, dir, &self.types, buf, |hops| {
                self.graph.cancel_ticks_n(hops.len())?;
                note_expands(hops.len());
                let walks = hops.len() as u64;
                let admitted = if !self.filters_rels() && !self.filters_edges() {
                    f(hops)?;
                    walks
                } else {
                    let mut count = 0u64;
                    for hop in hops {
                        if self.admits_rel(hop.rid)? && self.admits_edge(node, hop.rid, hop.peer)? {
                            count += 1;
                            f(std::slice::from_ref(hop))?;
                        }
                    }
                    count
                };
                if let Some(t) = self.tallies {
                    t.record(walks, admitted);
                }
                Ok(())
            })
    }

    /// Every relationship followed out of `node`, with the node it reaches.
    pub(crate) fn hops(&self, node: NodeId) -> Result<Vec<(NodeId, RelId)>> {
        let mut out = Vec::new();
        self.each_hop_batch_along(self.dir, node, |hops| {
            out.extend(hops.iter().map(|hop| (hop.peer, hop.rid)));
            Ok(())
        })?;
        Ok(out)
    }
}

/// Whether the searches follow `start-rel-end` exactly: relationship
/// types absent or a static disjunction that `rel.types` spells out, and
/// endpoint labels absent or a static conjunction. A relationship
/// property map or inline `WHERE` no longer disqualifies (ADR-0776): it
/// rides the search's per-relationship admission, and the route's guard
/// decides whether it is decidable per relationship — this check covers
/// only what the searches themselves read.
pub(crate) fn followable(start: &NodePattern, rel: &RelPattern, end: &NodePattern) -> bool {
    rel.types_are_complete_filter() && start.labels_serve_by_name() && end.labels_serve_by_name()
}

/// Lazily memoized frontier edge-degree sum shared by bidirectional search
/// sides (`Side` in `pair.rs` and `Grown` in `layered.rs`).
#[derive(Default)]
pub(super) struct FrontierEdges(Option<usize>);

impl FrontierEdges {
    #[inline]
    pub(super) fn get(&mut self, compute: impl FnOnce() -> usize) -> usize {
        *self.0.get_or_insert_with(compute)
    }

    #[inline]
    pub(super) fn clear(&mut self) {
        self.0 = None;
    }
}

/// Bidirectional frontier-steering tie-break: cheaper edge-degree sum first,
/// then smaller node count, then shallower depth.
#[inline]
pub(super) fn cheaper_frontier(lhs: (usize, usize, u32), rhs: (usize, usize, u32)) -> bool {
    lhs <= rhs
}

/// The path that starts at `start` and follows `trail`.
///
/// Precondition: `trail` comes from a search over this same graph view, so
/// every relationship it names and every node it touches is present and
/// the trail is contiguous. A miss breaks that same-view invariant and
/// panics rather than silently dropping a trail element.
pub(crate) fn path_from_trail(graph: &ExecGraph<'_>, start: NodeId, trail: &[RelId]) -> Path {
    let mut nodes = Vec::new();
    let mut rels = Vec::new();
    nodes.push(
        graph
            .node(start)
            .expect("path_from_trail: start node of the search's own view"),
    );
    let mut cur = start;
    for rid in trail {
        let rel = graph
            .rel(*rid)
            .expect("path_from_trail: trail relationship of the search's own view");
        debug_assert!(
            rel.start == cur || rel.end == cur,
            "path_from_trail: trail is contiguous"
        );
        let next = if rel.start == cur { rel.end } else { rel.start };
        rels.push(rel);
        nodes.push(
            graph
                .node(next)
                .expect("path_from_trail: trail node of the search's own view"),
        );
        cur = next;
    }
    Path { nodes, rels }
}
