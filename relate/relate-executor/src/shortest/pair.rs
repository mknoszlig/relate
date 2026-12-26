//! The pair search: one shortest trail between two distinct nodes, by the
//! ADR-0037 shallow intersection or the ADR-0034 bidirectional BFS.

use std::collections::VecDeque;

use relate_core::{NodeId, RelId, Result};
use relate_ir::Direction;

use crate::graph::HopBuf;
use crate::hash_seed::IdMap;

use super::dag::{CountOutcome, ShortestCount};
use super::scratch::{BfsScratch, BidirBorrow, TreeView};
use super::{FrontierEdges, Search};

impl Search<'_, '_> {
    /// Stream the pair answer as trails: every shortest trail lazily for an
    /// all-path search (`all`), or the one [`pair`] picks otherwise, stopping
    /// immediately when `on_trail` returns `Ok(true)`. Order unspecified for
    /// the all-path form. Same precondition as [`pair`].
    pub(crate) fn for_each_pair_trail(
        &self,
        start: NodeId,
        end: NodeId,
        mut on_trail: impl FnMut(&[RelId]) -> Result<bool>,
    ) -> Result<bool> {
        if self.all {
            self.for_each_all_shortest_trail(start, end, on_trail)
        } else if let Some(trail) = pair(self, start, end)? {
            on_trail(&trail)
        } else {
            Ok(false)
        }
    }

    /// The pair answer as trails: every shortest trail for an all-path
    /// search (`all`), the one [`pair`] picks (or none) otherwise. Order
    /// unspecified for the all-path form. Same precondition as [`pair`].
    #[cfg(test)]
    pub(crate) fn pair_trails(&self, start: NodeId, end: NodeId) -> Result<Vec<Vec<RelId>>> {
        let mut out = Vec::new();
        self.for_each_pair_trail(start, end, |trail| {
            out.push(trail.to_vec());
            Ok(false)
        })?;
        Ok(out)
    }

    /// The pair answer as `(depth, count)` without constructing any trail:
    /// bidirectional DAG counting for an all-path search (`all`), or
    /// distance-only search (`count = 1`) for a single-path search.
    /// Same precondition as [`pair`].
    pub(crate) fn pair_count(&self, start: NodeId, end: NodeId) -> Result<CountOutcome> {
        if self.all {
            self.all_shortest_count(start, end)
        } else {
            Ok(match pair_distance(self, start, end)? {
                Some(depth) => CountOutcome::Some(ShortestCount { depth, count: 1 }),
                None => CountOutcome::None,
            })
        }
    }
}

/// Single home of the shallow-intersection dispatch rule shared by
/// [`pair`] and [`pair_distance`]: a directed, bidirectional-allowed
/// search with `min >= 1` and `max <= 3`.
#[inline]
fn shallow_eligible(s: &Search<'_, '_>) -> bool {
    s.growth.allows_backward() && s.dir != Direction::Both && s.min >= 1 && s.max <= 3
}

/// Shortest trail length from `start` to `end` (1 to `max`) without
/// allocating a `Vec<RelId>` trail; `None` when unreachable.
fn pair_distance(s: &Search<'_, '_>, start: NodeId, end: NodeId) -> Result<Option<u32>> {
    debug_assert!(
        start != end && s.min <= 1,
        "pair search needs distinct ends and min_hops <= 1"
    );
    if s.max == 0 {
        return Ok(None);
    }
    if shallow_eligible(s) {
        shallow_distance(s, start, end)
    } else {
        bidir_distance(s, start, end)
    }
}

/// Distance-only counterpart to [`shallow`]: returns `Some(1 | 2 | 3)`
/// without constructing any `Vec<RelId>` trail.
fn shallow_distance(s: &Search<'_, '_>, start: NodeId, end: NodeId) -> Result<Option<u32>> {
    let s1 = s.hops(start)?;
    if s1.iter().any(|&(n, _)| n == end) {
        return Ok(Some(1));
    }
    if s.max < 2 {
        return Ok(None);
    }
    let back = s.reversed();
    let t1 = back.hops(end)?;
    let s1 = filter_interior(s, s1)?;
    let t1 = filter_interior(s, t1)?;
    let t1_at = first_hop_map(&t1);
    if s1
        .iter()
        .any(|&(mid, r1)| t1_at.get(&mid).is_some_and(|&r2| r1 != r2))
    {
        return Ok(Some(2));
    }
    if s.max < 3 {
        return Ok(None);
    }
    let s1_at = first_hop_map(&s1);
    let (near_search, near, far_at) = if s1.len() <= t1.len() {
        (s.clone(), &s1, &t1_at)
    } else {
        (back, &t1, &s1_at)
    };
    let mut found = false;
    for &(at, r_near) in near {
        near_search.each_hop(at, |n, r2| {
            if !found {
                if let Some(&r_far) = far_at.get(&n) {
                    if r_near != r2 && r2 != r_far && r_near != r_far {
                        found = true;
                    }
                }
            }
            Ok(())
        })?;
        if found {
            return Ok(Some(3));
        }
    }
    Ok(None)
}

/// Distance-only counterpart to [`bidir`]: finds the shortest meet length
/// without calling [`meet_trail`] to materialize the winning trail.
fn bidir_distance(s: &Search<'_, '_>, start: NodeId, end: NodeId) -> Result<Option<u32>> {
    bidir_drive(s, start, end, |m, _, _| m.len)
}

/// One shortest trail from `start` to `end`, start first, of length 1 to
/// `max`; `None` when there is none. Dispatches via [`shallow_eligible`] to
/// the shallow intersection or bidirectional BFS.
///
/// Precondition: `start` ≠ `end` and `min` ≤ 1. There the first meet at the
/// shortest length is always a trail, which the bidirectional search's stop
/// rule relies on; closed trails go to [`Search::closed`] and larger
/// minimums to enumeration (ADR-0189).
pub(super) fn pair(s: &Search<'_, '_>, start: NodeId, end: NodeId) -> Result<Option<Vec<RelId>>> {
    debug_assert!(
        start != end && s.min <= 1,
        "pair search needs distinct ends and min_hops <= 1"
    );
    if s.max == 0 {
        return Ok(None);
    }
    if shallow_eligible(s) {
        shallow(s, start, end)
    } else {
        bidir(s, start, end)
    }
}

/// ADR-0037: intersect the one-hop sets of both ends, expanding only the
/// smaller one a second step for three hops.
fn shallow(s: &Search<'_, '_>, start: NodeId, end: NodeId) -> Result<Option<Vec<RelId>>> {
    let s1 = s.hops(start)?;
    if let Some(&(_, r)) = s1.iter().find(|&&(n, _)| n == end) {
        return Ok(Some(vec![r]));
    }
    if s.max < 2 {
        return Ok(None);
    }
    let back = s.reversed();
    let t1 = back.hops(end)?;
    let s1 = filter_interior(s, s1)?;
    let t1 = filter_interior(s, t1)?;
    let t1_at = first_hop_map(&t1);
    let two = s1.iter().find_map(|&(mid, r1)| {
        let &r2 = t1_at.get(&mid)?;
        (r1 != r2).then(|| vec![r1, r2])
    });
    if two.is_some() || s.max < 3 {
        return Ok(two);
    }
    let s1_at = first_hop_map(&s1);
    // Expand the smaller 1-hop side; `from_end` names which side the
    // near walk drives, and the hit site builds one trail near-to-far,
    // reversing it when driven from the end.
    let (near_search, near, far_at, from_end) = if s1.len() <= t1.len() {
        (s.clone(), &s1, &t1_at, false)
    } else {
        (back, &t1, &s1_at, true)
    };
    let mut hit = None;
    for &(at, r_near) in near {
        near_search.each_hop(at, |n, r2| {
            if hit.is_none() {
                if let Some(&r_far) = far_at.get(&n) {
                    if r_near != r2 && r2 != r_far && r_near != r_far {
                        // One spelling, near to far; a hit driven from the
                        // end runs start-to-end, so reverse it.
                        let mut trail = [r_near, r2, r_far];
                        if from_end {
                            trail.reverse();
                        }
                        hit = Some(trail.to_vec());
                    }
                }
            }
            Ok(())
        })?;
        if hit.is_some() {
            break;
        }
    }
    Ok(hit)
}

/// First-entry-wins hop map over a newest-first hop slice: retains the newest
/// parallel relationship per neighbour (ADR-0203, REL8-1285), matching
/// `bidir`'s `try_insert_with` tie-break.
fn first_hop_map(hops: &[(NodeId, RelId)]) -> IdMap<NodeId, RelId> {
    let mut map = IdMap::with_capacity_and_hasher(hops.len(), Default::default());
    for &(node, rid) in hops {
        map.entry(node).or_insert(rid);
    }
    map
}

/// Retain only 1-hop neighbors admitted as interior nodes (no-op when `s.interior`
/// is `None`).
fn filter_interior(s: &Search<'_, '_>, hops: Vec<(NodeId, RelId)>) -> Result<Vec<(NodeId, RelId)>> {
    if !s.filters_interior() {
        return Ok(hops);
    }
    let mut kept = Vec::with_capacity(hops.len());
    for (node, rid) in hops {
        if s.admits_interior(node)? {
            kept.push((node, rid));
        }
    }
    Ok(kept)
}

/// One BFS tree of the bidirectional search, backed by either a
/// generation-stamped dense array or a reusable sparse map from
/// [`BfsScratch`].
struct Side<'s, 'a, 'g> {
    search: Search<'a, 'g>,
    q: &'s mut VecDeque<(NodeId, u32)>,
    tree: TreeView<'s>,
    frontier_edges: FrontierEdges,
}

impl<'s, 'a, 'g> Side<'s, 'a, 'g> {
    fn new(
        search: Search<'a, 'g>,
        origin: NodeId,
        q: &'s mut VecDeque<(NodeId, u32)>,
        mut tree: TreeView<'s>,
    ) -> Self {
        q.push_back((origin, 0));
        tree.insert_root(origin);
        Self {
            search,
            q,
            tree,
            frontier_edges: FrontierEdges::default(),
        }
    }

    /// Depth of the layer to expand next.
    fn depth(&self) -> Option<u32> {
        self.q.front().map(|&(_, d)| d)
    }

    /// Total edge degree of the front layer of `self.q`, computed once per
    /// actually compared layer under a single held `AdjReadGuards`.
    fn layer_edges(&mut self) -> usize {
        let layer = self
            .depth()
            .expect("layer_edges called only while front layer is non-empty");
        let search = &self.search;
        let q = &*self.q;
        self.frontier_edges.get(|| {
            search.frontier_edges(
                q.iter()
                    .take_while(|&&(_, d)| d == layer)
                    .map(|&(node, _)| node),
            )
        })
    }

    /// Expand the front layer of `self.q`, invalidating `frontier_edges` and
    /// returning the best meet strictly shorter than `gate`, recorded
    /// un-oriented.
    fn expand_layer(
        &mut self,
        other: &Side<'_, '_, '_>,
        hop_buf: &mut HopBuf,
        mut gate: Option<u32>,
    ) -> Result<Option<Meet>> {
        let layer = self
            .depth()
            .expect("expand_layer called only while front layer is non-empty");
        self.frontier_edges.clear();
        let max = self.search.max;
        let mut meet = None;
        while let Some(&(cur, d)) = self.q.front() {
            if d != layer {
                break;
            }
            self.q.pop_front();
            let cur_parent = parent_rel(&self.tree, cur);
            let tree = &mut self.tree;
            let q = &mut self.q;
            self.search.each_hop_with_buf(hop_buf, cur, |next, rid| {
                if cur_parent == Some(rid) {
                    return Ok(());
                }
                if let Some((od, _)) = other.tree.get(next) {
                    let len = layer.saturating_add(1).saturating_add(od);
                    if parent_rel(&other.tree, next) != Some(rid)
                        && len <= max
                        && gate.is_none_or(|b| len < b)
                        && meet_rels_unique(tree, cur, rid, &other.tree, next)
                    {
                        gate = Some(len);
                        meet = Some(Meet {
                            len,
                            front_at: cur,
                            rid,
                            back_at: next,
                        });
                    }
                }
                if tree.try_insert_with(next, layer + 1, Some((cur, rid)), || {
                    self.search.admits_interior(next)
                })? {
                    q.push_back((next, layer + 1));
                }
                Ok(())
            })?;
        }
        Ok(meet)
    }
}

/// Whether joining `tree`'s root-to-`cur` path, `rid`, and `other`'s
/// root-to-`next` path forms a trail with no repeated relationship (REL8-917).
///
/// Each tree path is already simple (distinct relationships within its own
/// half), so uniqueness holds iff `rid` appears in neither half and the two
/// halves share no relationship. Avoids allocating intermediate trail vectors
/// or a `HashSet` on normal shortest-path depths (`d1 + d2 <= 64`).
fn meet_rels_unique(
    tree: &TreeView<'_>,
    cur: NodeId,
    rid: RelId,
    other: &TreeView<'_>,
    next: NodeId,
) -> bool {
    const OWN_TREE: &str = "meet_rels_unique: node of the search's own tree";
    let (d1, link1) = tree.get(cur).expect(OWN_TREE);
    let (d2, link2) = other.get(next).expect(OWN_TREE);
    if d1 == 0 && d2 == 0 {
        return true;
    }
    if d1.saturating_add(d2) > 64 {
        let mut seen = crate::hash_seed::IdSet::with_capacity_and_hasher(
            (d1 as usize).saturating_add(d2 as usize).saturating_add(1),
            Default::default(),
        );
        seen.insert(rid);
        let mut l = link1;
        while let Some((prev, r)) = l {
            if !seen.insert(r) {
                return false;
            }
            l = tree.get(prev).expect(OWN_TREE).1;
        }
        let mut l = link2;
        while let Some((prev, r)) = l {
            if !seen.insert(r) {
                return false;
            }
            l = other.get(prev).expect(OWN_TREE).1;
        }
        return true;
    }
    let mut l2 = link2;
    while let Some((prev2, r2)) = l2 {
        if r2 == rid {
            return false;
        }
        l2 = other.get(prev2).expect(OWN_TREE).1;
    }
    let mut l1 = link1;
    while let Some((prev1, r1)) = l1 {
        if r1 == rid {
            return false;
        }
        let mut l2 = link2;
        while let Some((prev2, r2)) = l2 {
            if r1 == r2 {
                return false;
            }
            l2 = other.get(prev2).expect(OWN_TREE).1;
        }
        l1 = tree.get(prev1).expect(OWN_TREE).1;
    }
    true
}

/// The tree trail from the origin to `at`, origin first.
fn trail_to(tree: &TreeView<'_>, at: NodeId) -> Vec<RelId> {
    const OWN_TREE: &str = "trail_to: node of the search's own tree";
    // The depth is the trail's length: one exact allocation, no regrowth.
    let (depth, mut link) = tree.get(at).expect(OWN_TREE);
    let mut trail = Vec::with_capacity(depth as usize);
    while let Some((prev, rid)) = link {
        trail.push(rid);
        link = tree.get(prev).expect(OWN_TREE).1;
    }
    trail.reverse();
    trail
}

/// The relationship `at`'s tree trail ends with. On a shortest-path tree
/// the trail is a simple path, so this is the only relationship of it that
/// touches `at`.
fn parent_rel(tree: &TreeView<'_>, at: NodeId) -> Option<RelId> {
    tree.get(at).and_then(|(_, p)| p).map(|(_, rid)| rid)
}

/// Shared bidirectional BFS driver (ADR-0034): borrows or allocates
/// [`BfsScratch`], expands whichever side [`super::cheaper_frontier`] selects,
/// and invokes `on_meet` once with the winning front-to-back [`Meet`].
fn bidir_drive<T>(
    s: &Search<'_, '_>,
    start: NodeId,
    end: NodeId,
    on_meet: impl FnOnce(&Meet, &TreeView<'_>, &TreeView<'_>) -> T,
) -> Result<Option<T>> {
    let mut borrowed = s.bfs.and_then(|c| c.try_borrow_mut().ok());
    let mut local = BfsScratch::default();
    let allow_dense = borrowed.is_some();
    let scratch: &mut BfsScratch = match borrowed.as_deref_mut() {
        Some(b) => b,
        None => &mut local,
    };
    let span = usize::try_from(s.graph.node_id_bound()).unwrap_or(usize::MAX);
    let (answer, visited) = {
        let BidirBorrow {
            hop_buf,
            front_q,
            back_q,
            front_tree,
            back_tree,
        } = scratch.prepare_bidir(span, allow_dense);
        let mut front = Side::new(s.clone(), start, front_q, front_tree);
        let mut back = Side::new(s.reversed(), end, back_q, back_tree);
        let mut best: Option<Meet> = None;
        // Every layer below both heads is finished, so some split of every
        // trail of length ≤ df + db was already checked as a meet. With start
        // ≠ end and min_hops ≤ 1 the split of a shortest path is always
        // accepted (its two tree halves are node-disjoint), so once df + db + 1
        // reaches the meet no later layer can beat it.
        while let (Some(df), Some(db)) = (front.depth(), back.depth()) {
            // The next joining relationship makes a trail of df + db + 1. Past
            // max_hops it cannot be legal; do not walk the other max-hop ball.
            let next = u64::from(df) + u64::from(db) + 1;
            if next > u64::from(s.max) || best.as_ref().is_some_and(|m| next >= u64::from(m.len)) {
                break;
            }
            let gate = best.as_ref().map(|m| m.len);
            let front_first = s.growth.prefers_front(|| {
                super::cheaper_frontier(
                    (front.layer_edges(), front.q.len(), df),
                    (back.layer_edges(), back.q.len(), db),
                )
            });
            let found = if front_first {
                front.expand_layer(&back, hop_buf, gate)?
            } else {
                back.expand_layer(&front, hop_buf, gate)?.map(Meet::flip)
            };
            if let Some(m) = found {
                best = Some(m);
            }
        }
        let answer = best.map(|m| on_meet(&m, &front.tree, &back.tree));
        let visited = front.tree.sparse_len() + back.tree.sparse_len();
        (answer, visited)
    };
    scratch.finish_bidir(visited);
    Ok(answer)
}

/// ADR-0034: bidirectional BFS trail search via [`bidir_drive`].
fn bidir(s: &Search<'_, '_>, start: NodeId, end: NodeId) -> Result<Option<Vec<RelId>>> {
    bidir_drive(s, start, end, |m, front_tree, back_tree| {
        meet_trail(front_tree, m.front_at, m.rid, back_tree, m.back_at)
    })
}

/// A meet of the two searches, oriented front-to-back once returned from
/// `bidir_drive`: its length, the front-tree node it joins from, the joining
/// relationship, and the back-tree node it joins at.
struct Meet {
    len: u32,
    front_at: NodeId,
    rid: RelId,
    back_at: NodeId,
}

impl Meet {
    fn flip(self) -> Self {
        Self {
            len: self.len,
            front_at: self.back_at,
            rid: self.rid,
            back_at: self.front_at,
        }
    }
}

/// The start → end trail through a meet: the front tree's trail to
/// `front_at`, the joining relationship, then the back tree's trail to
/// `back_at` read backwards.
fn meet_trail(
    front: &TreeView<'_>,
    front_at: NodeId,
    rid: RelId,
    back: &TreeView<'_>,
    back_at: NodeId,
) -> Vec<RelId> {
    let mut trail = trail_to(front, front_at);
    trail.push(rid);
    let mut rest = trail_to(back, back_at);
    rest.reverse();
    trail.extend(rest);
    trail
}
