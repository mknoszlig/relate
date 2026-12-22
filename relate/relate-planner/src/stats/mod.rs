//! Cardinality hints for MATCH pattern ordering.
//!
//! The planner does not own the graph. Callers that can see label sizes,
//! index hit counts, and relationship-type counts pass them in. A missing
//! count (`None`) makes ordering fall back to the fixed rank of that
//! endpoint. The [`PatternStats`] trait and its stub live here; the
//! per-statement consult memo (ADR-0508) wrapping every implementor lives
//! in [`memo`].

use std::sync::Arc;

use relate_ir::{BinaryOp, Expr};
use relate_names::{LabelId, NamedToken, PropKeyId, RelTypeId, SmallName};

mod groups;
mod key_stats;

pub use groups::{
    distinct_after_filter, group_count, projection_rows, ProjectionEstimate, ProjectionInputs,
    VarLabelScope,
};
pub use key_stats::{HeavyValue, KeyStats, Provenance, RowEstimate};

/// Provenance of a plan-time `CONTAINS` candidate count (LABS-643): the
/// TEXT index stays the one exact measurement, and without one the count
/// comes from a bounded sample scan of the label's nodes — exact when the
/// label fits inside the sampler's bound, an extrapolation beyond it. The
/// variant, never a bare number, says which: no consumer can mistake the
/// extrapolation for the measurement, and the sampled form carries the
/// whole-label scan rows the unseekable filter still pays — the floor the
/// compound start estimate (ADR-0474) maxes with the
/// sampled output.
///
/// The sampler lives in the executor; the type lives here because the
/// [`PatternStats::contains_rows`] contract is the one place both the
/// planner's pattern ordering and the executor's start selection consume
/// it, and the executor re-exports it so its own construction sites and
/// tests keep one canonical path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContainsCount {
    /// Exact hit count a TEXT index on `(label, property)` answered.
    TextIndex(u64),
    /// A bounded sample scan's estimate: `rows` is the output estimate —
    /// the exact count when the label's index bucket holds at most the
    /// sample bound, otherwise `matches * bucket_rows / scanned`, floored
    /// at a divisor of the bucket — and `scan` is the bucket's whole row
    /// count, the label scan the unindexed filter pays before any match.
    SampleScan { rows: u64, scan: u64 },
}

impl ContainsCount {
    /// The row count both provenances carry on the planner's one scale.
    pub fn rows(self) -> u64 {
        match self {
            ContainsCount::TextIndex(rows) | ContainsCount::SampleScan { rows, .. } => rows,
        }
    }
}

/// The first two moments of an out-degree distribution — what a cost gate
/// needs to price a chain of hops: the mean fanout is `sum / nodes` and
/// the size-biased (excess) degree a trail meets after its first hop is
/// `sum_sq / sum - 1`. Estimates on the histogram's log2-bucket scale
/// (each bucket read at the uniform mean of its degree range), summed
/// over the selected labels and rel types; a node's degrees on several
/// selected types are crossed (independently) in `sum_sq`, so it stands
/// for the node's total degree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DegreeMoments {
    /// Estimated sum of out-degrees (the relationship count the selected
    /// nodes start).
    pub sum: u128,
    /// Estimated sum of squared out-degrees.
    pub sum_sq: u128,
}

/// Direction of a per-`(label, rel_type)` degree distribution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DegreeDir {
    /// Outgoing relationships leaving nodes carrying the label.
    Out,
    /// Incoming relationships arriving at nodes carrying the label.
    In,
}

/// Per-`(label, rel_type, direction)` degree summary for hop cardinality and
/// skew/uncertainty estimation: exact live edge count and full label population
/// (zero-degree nodes included in the denominator), maximum observed degree,
/// log2-bucket tail floor, and exact second moment `∑ d^2`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DirectionalDegreeStats {
    /// Exact live edges of `rel_type` incident to nodes with `label` in this
    /// direction (start side for [`DegreeDir::Out`], end side for
    /// [`DegreeDir::In`]).
    pub edges: u64,
    /// Exact live nodes carrying `label`, including zero-degree nodes.
    pub label_rows: u64,
    /// Maximum observed degree of a node carrying `label` on `rel_type` in
    /// this direction (high-water across deletes; exact after rebuild).
    pub max_degree: u64,
    /// Log2-bucket floor (`2^k` for the highest non-empty bucket `k`), `0`
    /// when no edges have been recorded in the histogram.
    pub tail: u64,
    /// Second moment `∑ d^2` across nodes carrying `label` on `rel_type` in
    /// this direction (high-water across deletes; exact after rebuild).
    pub sum_sq: u128,
}

impl DirectionalDegreeStats {
    /// Expected fanout per bound-label row: `edges / label_rows`, with
    /// zero-degree rows in the denominator. Returns `0.0` when `label_rows == 0`.
    pub fn rate(&self) -> f64 {
        if self.label_rows == 0 {
            0.0
        } else {
            self.edges as f64 / self.label_rows as f64
        }
    }

    /// Expected fanout clamped to `1.0` when bound keys are unique.
    pub fn rate_unique(&self) -> f64 {
        self.rate().min(1.0)
    }

    /// Skew / uncertainty ratio `max_degree / avg_degree`, floored at `1.0`
    /// (a uniform or empty distribution has uncertainty `1.0`).
    pub fn uncertainty(&self) -> f64 {
        let avg = self.rate();
        if avg <= 0.0 || self.max_degree == 0 {
            1.0
        } else {
            (self.max_degree as f64 / avg).max(1.0)
        }
    }

    /// Size-biased (second-moment) expected degree `∑ d^2 / edges` when
    /// landing on a node via a random edge, clamped by `max_degree` so
    /// high-water `sum_sq` drift after deletes can never exceed the true
    /// per-node upper bound. Returns `0.0` when `edges == 0`.
    pub fn size_biased_degree(&self) -> f64 {
        if self.edges == 0 {
            0.0
        } else {
            let raw = self.sum_sq as f64 / self.edges as f64;
            if self.max_degree > 0 {
                raw.min(self.max_degree as f64)
            } else {
                raw
            }
        }
    }

    /// Guaranteed degree-product upper bound (`LpBound` `L_∞` norm) on the
    /// number of edges leaving a frontier of `frontier` rows (scaled by
    /// `scale`, where `scale == 1` for raw row counts and `scale == WORK_SCALE`
    /// for fixed-point work pricing).
    ///
    /// Every row in `frontier` has at most `max_degree` incident edges; when
    /// `distinct_seeds` is true, the sum across distinct nodes also cannot
    /// exceed `edges * scale`.
    pub fn upper_bound(&self, frontier: u128, distinct_seeds: bool, scale: u128) -> u128 {
        if self.edges == 0 || self.label_rows == 0 || frontier == 0 || scale == 0 {
            return 0;
        }
        let edge_cap = u128::from(self.edges).saturating_mul(scale);
        if self.max_degree > 0 {
            let deg_cap = frontier.saturating_mul(u128::from(self.max_degree));
            if distinct_seeds {
                deg_cap.min(edge_cap)
            } else {
                deg_cap
            }
        } else if distinct_seeds {
            edge_cap
        } else {
            u128::MAX
        }
    }

    /// Pigeonhole lower bound on the number of edges leaving `frontier`
    /// distinct seed nodes (scaled by `scale`) out of `label_rows * scale`:
    /// the remaining `(label_rows * scale - frontier)` nodes can hold at most
    /// `excluded * max_degree` edges, so `frontier` must emit at least
    /// `edges * scale - excluded * max_degree`. Returns `0` for non-distinct
    /// path frontiers or when `max_degree == 0`.
    pub fn lower_bound(&self, frontier: u128, distinct_seeds: bool, scale: u128) -> u128 {
        if !distinct_seeds
            || self.max_degree == 0
            || self.edges == 0
            || self.label_rows == 0
            || frontier == 0
            || scale == 0
        {
            return 0;
        }
        let pop = u128::from(self.label_rows).saturating_mul(scale);
        let excluded = pop.saturating_sub(frontier);
        let max_outside = excluded.saturating_mul(u128::from(self.max_degree));
        u128::from(self.edges)
            .saturating_mul(scale)
            .saturating_sub(max_outside)
    }

    /// Clamp a hop cardinality `estimate` into `[lower_bound, upper_bound]`
    /// for `frontier` rows scaled by `scale`.
    pub fn clamp_estimate(
        &self,
        frontier: u128,
        estimate: u128,
        distinct_seeds: bool,
        scale: u128,
    ) -> u128 {
        let hi = self.upper_bound(frontier, distinct_seeds, scale);
        let lo = self.lower_bound(frontier, distinct_seeds, scale).min(hi);
        estimate.clamp(lo, hi)
    }
}

/// Orientation of a two-hop (Markov-2) pattern through a middle node `m`:
/// - [`TwoHopShape::InOut`]: `()-[:t1]->(m)-[:t2]->()` — count is
///   `∑_m d_in(m, t1) * d_out(m, t2)`. (`()<-[:t1]-(m)<-[:t2]-()` is `InOut`
///   with `(t2, t1)`.)
/// - [`TwoHopShape::OutOut`]: `()<-[:t1]-(m)-[:t2]->()` — count is
///   `∑_m d_out(m, t1) * d_out(m, t2)`.
/// - [`TwoHopShape::InIn`]: `()-[:t1]->(m)<-[:t2]-()` — count is
///   `∑_m d_in(m, t1) * d_in(m, t2)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TwoHopShape {
    InOut,
    OutOut,
    InIn,
}

/// Live or stubbed counts used to estimate how many rows a pattern endpoint
/// produces. Every method returns `None` when that signal is unavailable,
/// which is not the same as zero rows. Labels and relationship types
/// arrive as a name beside its planning-time [`relate_names::Token`]
/// (ADR-0541): an implementor reads the id when planning resolved one and
/// falls back to the name only for an unresolved token.
pub trait PatternStats {
    /// Nodes carrying `label`.
    fn label_rows(&self, label: &NamedToken<LabelId>) -> Option<u64>;

    /// Hits of an equality seek on a RANGE index for `(label, property)`.
    /// `value` is the raw predicate expression. Implementors resolve
    /// literals and parameters with [`Expr::seek_value`] and return `None`
    /// for anything else. `None` also means no RANGE index, not zero hits.
    fn equality_rows(
        &self,
        label: &NamedToken<LabelId>,
        property: &NamedToken<PropKeyId>,
        value: &Expr,
    ) -> Option<u64>;

    /// Nodes one `WHERE` conjunct names by identity on `var`
    /// (`id(var)`, `elementId(var)` or `var` itself, under `=` or `IN`).
    /// An id lookup needs no label and no index, so neither is an argument. `conjunct` is the raw predicate; `None` means it
    /// compares no identity of `var` or its bound has no value yet, not
    /// zero nodes.
    fn id_rows(&self, var: &SmallName, conjunct: &Expr) -> Option<u64> {
        let _ = (var, conjunct);
        None
    }

    /// Hits of a comparison predicate (`<`, `<=`, `>`, `>=`) on a RANGE
    /// index for `(label, property)` — the range window (ADR-0486). The
    /// four comparison ops only: `=` stays [`PatternStats::equality_rows`]'s
    /// domain, and `IN` and `STARTS WITH` are deferred. `bound` is the raw
    /// predicate expression; implementors resolve literals and parameters
    /// with [`Expr::seek_value`] and return `None` for anything else.
    /// `None` also means no RANGE index on the pair, no order key on the
    /// bound, or unbounded temporal postings — the executor seek's own
    /// decline conditions, spelled once by the index layer — never zero
    /// hits.
    fn range_rows(
        &self,
        label: &NamedToken<LabelId>,
        property: &NamedToken<PropKeyId>,
        op: BinaryOp,
        bound: &Expr,
    ) -> Option<u64> {
        let _ = (label, property, op, bound);
        None
    }

    /// Candidates of a `CONTAINS` filter on `(label, property)`, with the
    /// provenance that says how the count was measured (LABS-643): the
    /// exact hits a TEXT index answered, or — without one — the sampled
    /// estimate carrying the whole-label scan rows the unseekable filter
    /// still pays. `needle` is the raw predicate expression. Implementors
    /// resolve literals and parameters with [`Expr::seek_value`] and
    /// return `None` for anything else. `None` means the count is
    /// unmeasurable (a non-string needle), not zero candidates.
    fn contains_rows(
        &self,
        label: &NamedToken<LabelId>,
        property: &NamedToken<PropKeyId>,
        needle: &Expr,
    ) -> Option<ContainsCount>;

    /// Relationships of `rel_type`.
    fn rel_type_rows(&self, rel_type: &NamedToken<RelTypeId>) -> Option<u64>;

    /// The value statistics of `property` over `label`'s nodes (the
    /// per-key statistics ADR): count, distinct, minimum, maximum, sum and
    /// the heavy values, with their [`Provenance`]. `None` means
    /// unmeasured: the label's statistics are not built yet, the key was
    /// declined or evicted, or the pair is unresolved — never zero rows.
    fn key_stats(
        &self,
        _label: &NamedToken<LabelId>,
        _property: &NamedToken<PropKeyId>,
    ) -> Option<Arc<KeyStats>> {
        None
    }

    /// Rows an equality of `property` on `label` against `value` selects,
    /// from the key's statistics (or an index or built pair that answers
    /// exactly), with the provenance of the answer. `value` is the raw
    /// predicate expression; implementors resolve literals and parameters
    /// with [`Expr::seek_value`] and return `None` for anything else.
    /// Unlike [`PatternStats::equality_rows`], which needs an index, this
    /// prices an unindexed key too; `None` means unmeasured.
    fn equality_estimate(
        &self,
        _label: &NamedToken<LabelId>,
        _property: &NamedToken<PropKeyId>,
        _value: &Expr,
    ) -> Option<RowEstimate> {
        None
    }

    /// The value a parameter range bound holds at plan time (resolved with
    /// [`Expr::seek_value`]): `None` for a parameter the statement did not
    /// supply, and for every bound when the source prices from the key's
    /// distribution rather than from values (ADR-0712). The planner reads
    /// the number from it and classifies a non-numeric value as one no
    /// number prices.
    fn bound_value(&self, _bound: &Expr) -> Option<relate_core::Value> {
        None
    }

    /// LABS-351: the tail of a (label, rel-type) out-degree distribution —
    /// the conservative floor of the highest observed degree (a log2-bucket
    /// histogram's top bucket). `None` when the stats keep no histogram.
    /// Consumed by `apply_degree` (LABS-426, the mean-to-tail flip): an
    /// outgoing hop's fanout rides the tail when the histogram has one,
    /// the mean otherwise — the plan-choice consequence of the flip is
    /// the measured part of that change.
    fn degree_tail(
        &self,
        label: &NamedToken<LabelId>,
        rel_type: &NamedToken<RelTypeId>,
    ) -> Option<u64> {
        let _ = (label, rel_type);
        None
    }

    /// LABS-991: the out-degree tail over every labeled node — the
    /// log2-bucket floor of the highest observed degree of `rel_type`
    /// (for `None`, of any relationship: the per-type tails summed, the
    /// same floor scale, not a strict upper bound). The estimate a hop leaving
    /// an unlabeled node, or crossing an untyped rel, rides when
    /// [`PatternStats::degree_tail`] has no `(label, type)` pair to name.
    /// Nodes carrying no label sit in no histogram and are not covered.
    /// `None` when the stats keep no histogram.
    fn any_degree_tail(&self, rel_type: Option<&NamedToken<RelTypeId>>) -> Option<u64> {
        let _ = rel_type;
        None
    }

    /// The out-degree moments ([`DegreeMoments`]) of nodes carrying the
    /// labels in `labels` (empty: every labeled node; several: a bound,
    /// the smallest per-label moments) over the rel types
    /// `rel_types` (empty: every type). A name the store never interned
    /// selects nothing, so its moments are zero. `None` when the stats
    /// keep no histogram.
    fn degree_moments(
        &self,
        labels: &[NamedToken<LabelId>],
        rel_types: &[NamedToken<RelTypeId>],
    ) -> Option<DegreeMoments> {
        let _ = (labels, rel_types);
        None
    }

    /// The estimated sum of in-degrees — the relationships arriving at
    /// nodes carrying the labels in `labels` (empty: every labeled node;
    /// several: a bound, the smallest per-label sum) over the rel types
    /// `rel_types` (empty: every type). The incoming side of
    /// [`PatternStats::degree_moments`]' `sum`, which an undirected or
    /// incoming first hop needs: a label whose rels all point at it has
    /// no out-degree. `None` when the stats keep no pair counts.
    fn in_degree_sum(
        &self,
        labels: &[NamedToken<LabelId>],
        rel_types: &[NamedToken<RelTypeId>],
    ) -> Option<u128> {
        let _ = (labels, rel_types);
        None
    }

    /// Per-`(label, rel_type, direction)` degree statistics: exact live edge
    /// count, full label population (including zero-degree nodes), max degree,
    /// log2-bucket tail, and exact 2nd moment `∑ d^2`. `None` when the stats
    /// source does not maintain directional degree histograms.
    fn directional_degree_stats(
        &self,
        label: &NamedToken<LabelId>,
        rel_type: &NamedToken<RelTypeId>,
        dir: DegreeDir,
    ) -> Option<DirectionalDegreeStats> {
        let _ = (label, rel_type, dir);
        None
    }

    /// Log2-bucket floor of the highest observed in-degree for
    /// `(label, rel_type)` — the incoming twin of
    /// [`PatternStats::degree_tail`]. `None` when no in-degree histogram
    /// entry exists.
    fn in_degree_tail(
        &self,
        label: &NamedToken<LabelId>,
        rel_type: &NamedToken<RelTypeId>,
    ) -> Option<u64> {
        let _ = (label, rel_type);
        None
    }

    /// Exact two-hop (Markov-2) path count through middle nodes carrying
    /// `mid_label` (`None` = all middle nodes regardless of label) for
    /// relationship types `(first_type, second_type)` in the given
    /// [`TwoHopShape`], computed from sealed spans at seal/rebuild time.
    /// `None` when the two-hop table has not been built or was truncated for
    /// this key.
    fn two_hop_count(
        &self,
        shape: TwoHopShape,
        mid_label: Option<&NamedToken<LabelId>>,
        first_type: &NamedToken<RelTypeId>,
        second_type: &NamedToken<RelTypeId>,
    ) -> Option<u128> {
        let _ = (shape, mid_label, first_type, second_type);
        None
    }

    /// Opt-in fixed-seed budgeted walk-work sample for one orientation of
    /// `path` (`reverse == false` for written, `true` for flipped), spending
    /// at most `budget` index/adjacency lookups. Returns `None` when sampling
    /// is unavailable, unsupported for `path`, or inconclusive.
    fn sample_walk_work(
        &self,
        path: &relate_ir::PathPattern,
        reverse: bool,
        where_conjuncts: &[&Expr],
        budget: usize,
    ) -> Option<u128> {
        let _ = (path, reverse, where_conjuncts, budget);
        None
    }
}

/// No counts. Ordering uses the bound / equality / label / bare ranks.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoPatternStats;

impl PatternStats for NoPatternStats {
    fn label_rows(&self, _label: &NamedToken<LabelId>) -> Option<u64> {
        None
    }

    fn equality_rows(
        &self,
        _label: &NamedToken<LabelId>,
        _property: &NamedToken<PropKeyId>,
        _value: &Expr,
    ) -> Option<u64> {
        None
    }

    fn contains_rows(
        &self,
        _label: &NamedToken<LabelId>,
        _property: &NamedToken<PropKeyId>,
        _needle: &Expr,
    ) -> Option<ContainsCount> {
        None
    }

    fn rel_type_rows(&self, _rel_type: &NamedToken<RelTypeId>) -> Option<u64> {
        None
    }
}

/// Whether `stats` carries at least one measured label or relationship-type
/// count for `patterns` (distinguishing live `GraphStats` from `NoPatternStats`,
/// where the planner cannot know if `HashJoinTwoPattern` or
/// `HashJoinCrossClause` will pay at runtime).
pub(crate) fn has_measured_stats(
    patterns: &[relate_ir::PathPattern],
    stats: &dyn PatternStats,
) -> bool {
    patterns.iter().any(|p| {
        p.nodes
            .iter()
            .any(|n| n.labels.iter().any(|l| stats.label_rows(l).is_some()))
            || p.rels
                .iter()
                .any(|r| r.types.iter().any(|t| stats.rel_type_rows(t).is_some()))
    })
}

/// ADR-0508's per-statement memo over the value-keyed consults — one
/// [`PatternStats`] wrapper, built once by [`crate::plan_with_stats`] for a
/// whole plan call, answering repeats from a table of the consults already
/// made.
mod memo;

pub(crate) use memo::StatsMemo;

#[cfg(test)]
mod tests;
