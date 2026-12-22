//! The seek vocabulary and its recognizers: which single-index lookup
//! (if any) answers a node pattern's residual predicate — TEXT contains /
//! prefix, RANGE bounds, SPATIAL, and the `id()`/`elementId()` direct
//! seeks — the family the parent module's funnel (`leaf_seek`), the
//! exec engine's far-node prefilter, and the rel twin's decode
//! ([`id_fn_conversion`]) consult.

use std::collections::BTreeMap;

use relate_core::{NodeId, Result, Value};
use relate_ir::{identity_comparison, identity_form, BinaryOp, Expr, IdentityForm};
use relate_names::SmallName;

use crate::eval::{eval_bound, named_call, orient};
use crate::graph::{EqualityValues, NodeScanRange, RangeSeek, SpatialSeek, StringSeek};
use crate::overlay::ExecGraph;
use crate::row::Row;

/// Inclusive `[min, max]` integer id bounds extracted from `id(var)`
/// inequalities (`>`, `>=`, `<`, `<=`, and mirrored `$a < id(var)` forms), or
/// [`IdBounds::Empty`] when no integer id can satisfy the conjuncts.
/// Shared by node id-range seeks (`CandidateStream::IdRange`), ordered node
/// id walks, and relationship id-ordered scans (REL8-3014).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IdBounds {
    Empty,
    Bounded { min: Option<i64>, max: Option<i64> },
}

impl Default for IdBounds {
    fn default() -> Self {
        Self::Bounded {
            min: None,
            max: None,
        }
    }
}

impl IdBounds {
    /// Whether no integer id can satisfy the bounds.
    #[inline]
    pub(crate) fn is_empty(self) -> bool {
        matches!(self, Self::Empty)
    }

    /// Inclusive `(min, max)` bounds, or `None` when [`Self::Empty`].
    #[inline]
    pub(crate) fn bounds_pair(self) -> Option<(Option<i64>, Option<i64>)> {
        match self {
            Self::Empty => None,
            Self::Bounded { min, max } => Some((min, max)),
        }
    }

    /// Whether `id` lies within the bounds.
    #[inline]
    pub(crate) fn contains(self, id: i64) -> bool {
        match self {
            Self::Empty => false,
            Self::Bounded { min, max } => {
                min.is_none_or(|lo| id >= lo) && max.is_none_or(|hi| id <= hi)
            }
        }
    }

    /// Project these bounds onto a dense `IdVec` of length `span`.
    pub(crate) fn to_scan_range(self, span: usize) -> NodeScanRange {
        let Self::Bounded { min, max } = self else {
            return NodeScanRange {
                start: 0,
                end: 0,
                include_overflow: false,
            };
        };
        let start = min
            .map_or(0, |lo| usize::try_from(lo.max(0)).unwrap_or(span))
            .min(span);
        let end = max.map_or(span, |hi| {
            if hi < 0 {
                0
            } else {
                usize::try_from(hi).map_or(span, |h| h.saturating_add(1).min(span))
            }
        });
        let include_overflow = max.is_none_or(|hi| i64::try_from(span).is_ok_and(|s| hi >= s));
        NodeScanRange {
            start: start.min(end),
            end,
            include_overflow,
        }
    }

    fn tighten_min(&mut self, lo: i64) {
        if let Self::Bounded { min, max } = self {
            let next = min.map_or(lo, |cur| cur.max(lo));
            if max.is_some_and(|hi| next > hi) {
                *self = Self::Empty;
            } else {
                *min = Some(next);
            }
        }
    }

    fn tighten_max(&mut self, hi: i64) {
        if let Self::Bounded { min, max } = self {
            let next = max.map_or(hi, |cur| cur.min(hi));
            if min.is_some_and(|lo| lo > next) {
                *self = Self::Empty;
            } else {
                *max = Some(next);
            }
        }
    }

    fn set_empty(&mut self) {
        *self = Self::Empty;
    }
}

/// Extract tight integer [`IdBounds`] on `id(var)` from `conjuncts` and an
/// optional inline `WHERE` expression, handling both `id(var) <op> expr` and
/// mirrored `expr <op> id(var)`. Returns `None` when no `id(var)` inequality
/// applies.
pub(crate) fn extract_id_bounds(
    var: &SmallName,
    conjuncts: &[Expr],
    inline_where: Option<&Expr>,
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
) -> Option<IdBounds> {
    let mut all: Vec<&Expr> = conjuncts.iter().collect();
    if let Some(w) = inline_where {
        crate::exec::pushdown::and_conjuncts(w, &mut all);
    }
    let mut bounds = IdBounds::default();
    let mut any = false;
    for expr in all {
        let Expr::Binary { op, left, right } = expr else {
            continue;
        };
        let Some((norm_op, bound_expr)) = orient_id_cmp(var, *op, left, right) else {
            continue;
        };
        let Some(val) = eval_bound(bound_expr, graph, row, params) else {
            continue;
        };
        match val {
            Value::Null => {
                bounds.set_empty();
                any = true;
            }
            Value::Int(k) => {
                any = true;
                match norm_op {
                    BinaryOp::Gt => match k.checked_add(1) {
                        Some(lo) => bounds.tighten_min(lo),
                        None => bounds.set_empty(),
                    },
                    BinaryOp::Gte => bounds.tighten_min(k),
                    BinaryOp::Lt => match k.checked_sub(1) {
                        Some(hi) => bounds.tighten_max(hi),
                        None => bounds.set_empty(),
                    },
                    BinaryOp::Lte => bounds.tighten_max(k),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    any.then_some(bounds)
}

fn orient_id_cmp<'a>(
    var: &SmallName,
    op: BinaryOp,
    left: &'a Expr,
    right: &'a Expr,
) -> Option<(BinaryOp, &'a Expr)> {
    let flipped = match op {
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::Lte => BinaryOp::Gte,
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::Gte => BinaryOp::Lte,
        _ => return None,
    };
    if relate_ir::id_call_variable(left) == Some(var) {
        Some((op, right))
    } else if relate_ir::id_call_variable(right) == Some(var) {
        Some((flipped, left))
    } else {
        None
    }
}

/// One index-answerable predicate a conjunct places on the node being
/// matched. Collected from every conjunct, ranked, and the first one an
/// index serves wins; the residual re-checks the predicate either way.
#[derive(Clone)]
pub(crate) enum Seek {
    /// `id(n) = …` / `id(n) IN …` / `n IN [nodes…]` (LABS-250): ids
    /// answer directly from storage or the list, so this needs no index
    /// and no static label conjunction.
    Ids(Vec<NodeId>),
    /// `CONTAINS` / `ENDS WITH` (TEXT index) and `STARTS WITH` (RANGE index,
    /// else the TEXT index's trigrams).
    Text(String, StringSeek),
    /// `=`, `IN`, and comparisons (RANGE index).
    Range(String, RangeSeek),
    /// `point.distance` / `point.withinBBox` (POINT index).
    Spatial(String, SpatialSeek),
    /// Two or more `=` conjuncts on distinct properties of one node,
    /// served as one property-map lookup — the same keyed probe the map
    /// form `{x: …, y: …}` takes, so every spelling of a complete key
    /// answers through one serve.
    Keyed(BTreeMap<String, Value>),
}

impl Seek {
    /// Preference when several seeks apply: a direct id lookup, then
    /// text, the complete key, a single-property range, and spatial. Stable, so conjunct order breaks ties.
    pub(super) fn rank(&self) -> u8 {
        match self {
            Seek::Ids(_) => 0,
            Seek::Text(..) => 1,
            Seek::Keyed(_) => 2,
            Seek::Range(..) => 3,
            Seek::Spatial(..) => 4,
        }
    }

    /// Whether a label slice keys a seek population — non-empty: a
    /// static conjunction exactly, or a mixed expression's positive
    /// base, whose serve is a superset the per-candidate check
    /// narrows — the one criterion an indexed seek's eligibility
    /// reads, spelled once so [`Seek::servable`] and the far probe's
    /// property-map arm (the seek family the crossover never gates)
    /// answer it from the same derivation, never a re-spelled
    /// `!labels.is_empty()` beside it.
    pub(crate) fn labels_key_population(labels: &[String]) -> bool {
        !labels.is_empty()
    }

    /// Whether this seek is usable at all — the funnels' ONE per-seek
    /// eligibility call, none re-assembles the compound guard. Two
    /// criteria: an index-backed seek is only servable under a label
    /// set that keys a seek population
    /// ([`labels_key_population`](Self::labels_key_population)) —
    /// while a non-indexed seek (the scan fallback, the ids lookup) is
    /// usable either way, and ADR-0493's crossover (a majority range
    /// window is cheaper as the scan the funnel falls through to)
    /// declines either. The gate derives from the very `labels` slice
    /// the serve reads, so no caller threads a second label fact
    /// beside it.
    pub(crate) fn servable(&self, graph: &ExecGraph<'_>, labels: &[String]) -> bool {
        (!self.indexed() || Self::labels_key_population(labels))
            && !self.crossover_declines(graph, labels)
    }

    /// Whether this seek is a property equality or membership lookup (`=` / `IN`).
    pub(crate) fn is_range_equality(&self) -> bool {
        matches!(self, Seek::Range(_, RangeSeek::Equals(_)) | Seek::Keyed(_))
    }

    /// The keyed seek the `=` conjuncts among `seeks` form together:
    /// `None` unless two or more single-value equalities name distinct
    /// properties (a repeated key keeps its per-conjunct seeks, the
    /// residual decides). Served only when an index answers the map, so
    /// it never replaces a per-conjunct seek with a label scan.
    pub(super) fn keyed_from(seeks: &[Seek]) -> Option<Seek> {
        let eqs: Vec<(&String, &Value)> = seeks
            .iter()
            .filter_map(|seek| match seek {
                Seek::Range(key, RangeSeek::Equals(EqualityValues::One(v))) => Some((key, v)),
                _ => None,
            })
            .collect();
        let keys: Vec<&String> = eqs.iter().map(|(key, _)| *key).collect();
        relate_ir::is_complete_key(&keys).then(|| {
            Seek::Keyed(
                eqs.into_iter()
                    .map(|(key, v)| (key.clone(), v.clone()))
                    .collect(),
            )
        })
    }

    /// Whether this seek is a point lookup — `id(n) = …`, `n IN [nodes…]`,
    /// or a property `=` / `IN` — as opposed to a comparison window, a text
    /// scan or a spatial region. A point lookup's answer is bounded by the
    /// matches it names, so a caller that sizes a candidate list from it
    /// (the shortest route's endpoint seek) never materializes a window.
    pub(crate) fn is_point(&self) -> bool {
        matches!(self, Seek::Ids(_)) || self.is_range_equality()
    }

    /// Served by a declared index over the pattern labels. `Ids` is
    /// answered by storage and is valid under any label expression —
    /// the same classification tags the served answer
    /// [`ServedIds::Exact`] (the ids seek answers exactly) or
    /// [`ServedIds::Superset`] (every index serve can over-answer).
    pub(crate) fn indexed(&self) -> bool {
        !matches!(self, Seek::Ids(_))
    }

    /// Candidate ids tagged exact-or-superset, or `None` when no index
    /// serves this seek (the TEXT index also declines an empty
    /// `CONTAINS` needle).
    ///
    /// `cap` is the point ask's stop (`None`: the full answer): a property
    /// `=` / `IN` point seek streams its postings and stops at `cap + 1`
    /// matches ([`ExecGraph::lookup_point_upto`]), so an answer longer than
    /// `cap` is an arbitrary subset meaningful only by its length. Every
    /// other seek answers in full whatever `cap` is — an ids seek is
    /// bounded by its list, and no other seek is a point lookup.
    pub(crate) fn serve(
        &self,
        graph: &ExecGraph<'_>,
        labels: &[String],
        cap: Option<usize>,
    ) -> Option<ServedIds> {
        let ids = match self {
            Seek::Ids(ids) => ids
                .iter()
                .copied()
                .filter(|&id| graph.node_exists(id))
                .collect(),
            Seek::Text(key, StringSeek::Contains(n) | StringSeek::EndsWith(n)) => {
                graph.lookup_string_contains(labels, key, n)?
            }
            // A prefix reads the RANGE index's ordered postings; a pair with
            // only a TEXT index serves it from the trigram intersection (a
            // superset of the prefix matches the residual narrows, the way
            // ENDS WITH is served) — no structure of its own to build.
            Seek::Text(key, StringSeek::Prefix(n)) => graph
                .lookup_string_prefix(labels, key, n)
                .or_else(|| graph.lookup_string_contains(labels, key, n))?,
            Seek::Range(key, seek) => match (seek, cap) {
                (RangeSeek::Equals(values), Some(cap)) => {
                    graph.lookup_point_upto(labels, key, values, cap)?
                }
                _ => graph.lookup_range(labels, key, seek)?,
            },
            Seek::Spatial(key, seek) => graph.lookup_spatial(labels, key, seek)?,
            Seek::Keyed(props) => {
                if !graph.base().equality_served_by_index(labels, props) {
                    return None;
                }
                graph.lookup_nodes_upto(labels, props, cap)?
            }
        };
        Some(if self.indexed() {
            ServedIds::Superset(ids)
        } else {
            ServedIds::Exact(ids)
        })
    }

    /// `Some(n)` is an upper bound on the ids this seek would materialize.
    /// `None` when no index serves it (text and spatial seeks included).
    pub(crate) fn cardinality(&self, graph: &ExecGraph<'_>, labels: &[String]) -> Option<usize> {
        match self {
            Seek::Ids(ids) => Some(ids.len()),
            Seek::Range(key, seek) => graph.lookup_range_cardinality(labels, key, seek),
            Seek::Text(..) | Seek::Spatial(..) | Seek::Keyed(_) => None,
        }
    }

    /// Count distinct visible nodes matching this range comparison seek across
    /// static label-conjunction `arms`, declining (`Ok(None)`) when this seek
    /// is not a range comparison, when every arm exceeds ADR-0493's crossover
    /// threshold, or when the graph's range-count path declines (active write
    /// overlay or missing index). Every arm is a per-arm conjunction — at
    /// least one label — so the shared [`servable`](Self::servable) gate
    /// answers it without a second label fact.
    pub(crate) fn count_range_arms(
        &self,
        graph: &ExecGraph<'_>,
        arms: &[Vec<String>],
    ) -> relate_core::Result<Option<usize>> {
        let Seek::Range(key, seek @ RangeSeek::Cmp { .. }) = self else {
            return Ok(None);
        };
        if !arms.iter().any(|arm| self.servable(graph, arm)) {
            return Ok(None);
        }
        graph.count_range_arms(arms, key, seek)
    }

    /// Returns the arm's scan population (`Some(scan_rows)`) when ADR-0493's
    /// crossover declines a range seek, or `None` when the seek is not
    /// crossover-declined.
    pub(super) fn crossover_declined_rows(
        &self,
        graph: &ExecGraph<'_>,
        labels: &[String],
    ) -> Option<u64> {
        let Seek::Range(..) = self else {
            return None;
        };
        let window = self.cardinality(graph, labels)?;
        // The planner's one population fold and gate (every label is
        // measured here — an absent label sizes 0).
        let scan_rows = relate_planner::crossover_scan_rows(
            // The planner's fold rides the name representation; the label
            // rows probe reads through the free text bridge.
            labels
                .iter()
                .map(|label| SmallName::from_name(label.as_str())),
            |l| l.with_str(|text| Some(graph.base().pattern_label_rows(text))),
        );
        relate_planner::range_seek_gated(window as u64, scan_rows)
            .then_some(scan_rows)
            .flatten()
    }

    /// ADR-0493's crossover, this seek's own arm: a range window at or
    /// above a quarter of the scan population it replaces — the
    /// smallest label the pattern names (the label conjunction the
    /// funnel's scan arm serves), the one population rule the
    /// planner's ladder gates with too, so plan narration and
    /// execution agree on multi-label nodes. `pattern_label_rows`
    /// sizes an absent label at 0: the scan the seek would replace is
    /// empty, so declining is the same rule applied to a measurement,
    /// not an unknown. A window the index cannot size, or an empty
    /// label set, keeps the seek (no measurement, no gate). Every
    /// other seek kind never declines here.
    fn crossover_declines(&self, graph: &ExecGraph<'_>, labels: &[String]) -> bool {
        self.crossover_declined_rows(graph, labels).is_some()
    }
}

/// One served seek answer, tagged by exactness — the tag the funnel's
/// one narrowing gate reads (LABS-811, stellar F-2-2: the guard had been
/// spelled twice with different policies). [`Exact`](ServedIds::Exact):
/// the ids are the conjunct's answer — the ids seek is answered by
/// storage, nothing can over-answer it. [`Superset`](ServedIds::Superset):
/// an index serve whose members can over-answer — a RANGE equality over
/// zoned datetimes matches both DST halves at one instant, a TEXT
/// contains serve answers ENDS WITH — so the pattern's exact
/// label/property equality still narrows them. The residual re-applies
/// every predicate either way; the tag only decides whether the funnel
/// pays the narrowing lookup.
pub(crate) enum ServedIds {
    Exact(Vec<NodeId>),
    Superset(Vec<NodeId>),
}

impl ServedIds {
    /// The ids, narrowed to the pattern's exact label/property equality
    /// when (and only when) the serve is a superset (a mixed base's serve
    /// keys on the same population it served from, so the expression's
    /// negation narrows nothing — the per-candidate check owns it) — the
    /// ONE narrowing site every served answer the funnel returns flows
    /// through, the
    /// label-disjunction union arm excepted (LABS-1083: its per-arm
    /// serves over-answer only as each arm's serve does, the pattern's
    /// own label list is empty, and the per-candidate check stays the
    /// exactness net — see `seek_union`). The
    /// property map arrives as a lazy thunk so an exact serve never
    /// evaluates it (a malformed pattern-property expression keeps
    /// surfacing at the per-candidate check instead, exactly as before).
    /// `pub(super)` — the funnel tier: every caller is this module's
    /// parent (`candidates/mod.rs`), no other walk narrows a served
    /// answer.
    pub(super) fn narrowed(
        self,
        graph: &ExecGraph<'_>,
        labels: &[String],
        props: impl FnOnce() -> Result<BTreeMap<String, Value>>,
    ) -> Result<Vec<NodeId>> {
        match self {
            ServedIds::Exact(ids) => Ok(ids),
            ServedIds::Superset(mut ids) => {
                let props = props()?;
                if props.is_empty() {
                    return Ok(ids);
                }
                // props non-empty: lookup_nodes always serves (its only
                // None is the empty-seek case). Its answer is ascending
                // and deduplicated, so the membership test is a binary
                // search on the sorted slice — no per-statement hash set
                // (LABS-803's `make_hash<i64>` churn).
                let eq = graph
                    .lookup_nodes(labels, &props)
                    .expect("props non-empty: lookup_nodes always serves");
                ids.retain(|id| eq.binary_search(id).is_ok());
                Ok(ids)
            }
        }
    }

    /// The composite of two served answers under one Boolean op's id-set
    /// fold (`union_ids` for OR, `intersect_ids` for AND): exact only
    /// when both are — one superset arm keeps the composite a superset.
    /// `pub(crate)`, beside [`into_ids`](ServedIds::into_ids): since
    /// LABS-803 the exec far probe's materialize folds its served
    /// answers through this same spelling cross-module — the one
    /// composite every served-set consumer reads. [`narrowed`](ServedIds::narrowed)
    /// stays `pub(super)`: only the funnel narrows.
    pub(crate) fn folded(
        self,
        other: ServedIds,
        fold: fn(Vec<NodeId>, Vec<NodeId>) -> Vec<NodeId>,
    ) -> ServedIds {
        let exact = matches!(self, ServedIds::Exact(_)) && matches!(other, ServedIds::Exact(_));
        let ids = fold(self.into_ids(), other.into_ids());
        if exact {
            ServedIds::Exact(ids)
        } else {
            ServedIds::Superset(ids)
        }
    }

    /// The ids without the tag — for consumers that filter by set
    /// membership only (the far probe's intersection). `pub(crate)`,
    /// deliberately wider than its `pub(super)` siblings: the exec
    /// engine's far probe (`exec/far_probe.rs`) reads this projection
    /// cross-module — the one ServedIds member with a caller outside
    /// the candidates tier.
    pub(crate) fn into_ids(self) -> Vec<NodeId> {
        match self {
            ServedIds::Exact(ids) | ServedIds::Superset(ids) => ids,
        }
    }
}

/// The seek one conjunct expresses on `var`, if any. The four recognizers
/// are disjoint: an ids seek has `id()`/`elementId()` or the bare
/// variable itself (LABS-250's `n IN [nodes…]`) on the left, a text or
/// range seek a property, a spatial seek a point function.
pub(crate) fn leaf_seek(
    var: &SmallName,
    expr: &Expr,
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
) -> Option<Seek> {
    if let Some(ids) = ids_seek_expr(var, expr, graph, row, params) {
        return Some(Seek::Ids(ids));
    }
    if let Some((key, seek)) = string_seek_expr(var, expr, graph, row, params) {
        return Some(Seek::Text(key, seek));
    }
    if let Some(seek) = range_seek_expr(var, expr, graph, row, params) {
        return Some(seek);
    }
    point_seek_expr(var, expr, graph, row, params).map(|(key, seek)| Seek::Spatial(key, seek))
}

fn string_seek_expr(
    var: &SmallName,
    expr: &Expr,
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
) -> Option<(String, StringSeek)> {
    let Expr::Binary { op, left, right } = expr else {
        return None;
    };
    // Classify once, binding the constructor before any paid work: the
    // `_` arm is the decline gate for every other op.
    let variant: fn(String) -> StringSeek = match op {
        BinaryOp::Contains => StringSeek::Contains,
        BinaryOp::EndsWith => StringSeek::EndsWith,
        BinaryOp::StartsWith => StringSeek::Prefix,
        _ => return None,
    };
    // The var's property on the left — the one canonical recognizer.
    let key = prop_key(left, var)?;
    let val = eval_bound(right, graph, row, params)?;
    let s = val.as_string()?.to_string();
    // Servability has one owner: the gram index itself declines an empty
    // needle (lookup_string_contains returns None), and node_candidates
    // falls through to its shared scan tail — `CONTAINS ''` stays correct.
    Some((key, variant(s)))
}

fn range_seek_expr(
    var: &SmallName,
    expr: &Expr,
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
) -> Option<Seek> {
    let Expr::Binary { op, left, right } = expr else {
        return None;
    };
    let (key, bound_expr, op) = orient(|e| prop_key(e, var), left, right, *op)?;
    enum RangeOp {
        Eq,
        In,
        Cmp(crate::eval::OrderingOperator),
    }
    let range_op = match op {
        BinaryOp::Eq => RangeOp::Eq,
        BinaryOp::In => RangeOp::In,
        other => RangeOp::Cmp(crate::eval::ordering_operator(other)?),
    };
    // The bound side is served only through the readiness proof
    // (`crate::eval::bound_ready`). Null never satisfies an equality, `IN`,
    // or comparison predicate, so a null bound answers an exact empty id
    // list — short-circuiting both standalone predicates and OR-union arms
    // where one branch's row-bound variable evaluates to null.
    let bound = eval_bound(bound_expr, graph, row, params)?;
    if bound.is_null() {
        return Some(Seek::Ids(Vec::new()));
    }
    match range_op {
        RangeOp::Eq => Some(Seek::Range(key, RangeSeek::eq(bound))),
        RangeOp::In => {
            let Value::List(xs) = bound else {
                return None;
            };
            Some(Seek::Range(key, RangeSeek::in_list(xs)))
        }
        RangeOp::Cmp(ordering) => Some(Seek::Range(key, RangeSeek::from_ordering(ordering, bound))),
    }
}

/// The var's own property key — `key_of` in owned form.
fn prop_key(expr: &Expr, var: &SmallName) -> Option<String> {
    // The seek's property key is the planner-IR name; it renders once at
    // this recognition (index lookup text, not a per-row read).
    crate::eval::key_of(expr, var).map(|key| key.to_string())
}

fn point_seek_expr(
    var: &SmallName,
    expr: &Expr,
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
) -> Option<(String, SpatialSeek)> {
    if let Some(args) = named_call(expr, "point.withinbbox", 3) {
        let key = prop_key(&args[0], var)?;
        let lo = eval_bound(&args[1], graph, row, params)?;
        let hi = eval_bound(&args[2], graph, row, params)?;
        return Some((key, SpatialSeek::BBox { lo, hi }));
    }
    let Expr::Binary { op, left, right } = expr else {
        return None;
    };
    let (func, bound_expr, inclusive) = distance_cmp(left, right, *op)?;
    let args = named_call(func, "point.distance", 2)?;
    let (key, origin) = point_prop_and_origin(var, &args[0], &args[1], graph, row, params)?;
    let max = eval_bound(bound_expr, graph, row, params)?.as_number()?;
    Some((
        key,
        SpatialSeek::Distance {
            origin,
            max,
            inclusive,
        },
    ))
}

fn distance_cmp<'a>(
    left: &'a Expr,
    right: &'a Expr,
    op: BinaryOp,
) -> Option<(&'a Expr, &'a Expr, bool)> {
    match op {
        BinaryOp::Lt => Some((left, right, false)),
        BinaryOp::Lte => Some((left, right, true)),
        BinaryOp::Gt => Some((right, left, false)),
        BinaryOp::Gte => Some((right, left, true)),
        _ => None,
    }
}

fn point_prop_and_origin(
    var: &SmallName,
    a: &Expr,
    b: &Expr,
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
) -> Option<(String, Value)> {
    // The distance functions are operand-symmetric — no op to mirror, so
    // only the side-selection core applies: the side carrying the var's
    // property decides, the other side is the origin.
    let (key, origin_expr) = crate::eval::var_key_side(var, a, b)?;
    let origin = eval_bound(origin_expr, graph, row, params)?;
    Some((key.to_string(), origin))
}

/// An id conversion selected by a seek recognizer's left shape: a
/// value to a node or rel id (`NodeId`/`RelId` are both `i64`). The
/// three known conversions name their shape — a typed enum, not a
/// boxed closure, so a seek classification allocates nothing
/// (LABS-950).
pub(crate) enum IdConversion {
    /// `id(var)`: the value's integer form.
    Int,
    /// `elementId(var)`: the engine's self-encoding element-id string,
    /// through the caller's namespace picker.
    ElementId(fn(&str) -> Option<i64>),
    /// The bare node variable (LABS-250): the value's node form.
    NodeValue,
}

impl IdConversion {
    /// The one application of a conversion — every consumer (the ids
    /// recognizer, its `IN` tail, the rel twin's decode) reads this
    /// spelling, never a re-derived per-variant match.
    pub(crate) fn apply(&self, value: &Value) -> Option<i64> {
        match self {
            IdConversion::Int => value.as_int(),
            IdConversion::ElementId(parse) => value.as_string().and_then(*parse),
            IdConversion::NodeValue => crate::pattern_walk::node_id(value),
        }
    }
}

/// The left-shape dispatch shared by the node and rel id seeks: a
/// single-argument `id(var)` or `elementId(var)` call selects the id
/// conversion — integer for `id()`, the engine's self-encoding element
/// id string for `elementId()` (`parse_element_id` picks the node or
/// rel namespace). Any other left shape declines.
pub(crate) fn id_fn_conversion(
    var: &SmallName,
    left: &Expr,
    parse_element_id: fn(&str) -> Option<i64>,
) -> Option<IdConversion> {
    match identity_form(left, var)? {
        IdentityForm::Id => Some(IdConversion::Int),
        IdentityForm::ElementId => Some(IdConversion::ElementId(parse_element_id)),
        IdentityForm::Entity => None,
    }
}

/// How many nodes the ids seek of one conjunct names: the
/// price of starting at `var`. The seek's own recognizer answers, so the
/// price never names a seek the funnel would not run; `None` when the
/// conjunct is no id comparison or its bound does not resolve yet.
pub(crate) fn ids_seek_rows(
    var: &SmallName,
    expr: &Expr,
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
) -> Option<u64> {
    ids_seek_expr(var, expr, graph, row, params).map(|ids| ids.len() as u64)
}

/// The ids recognizer: the shape ([`identity_comparison`] — `id(n) =/IN …`
/// (integer), `elementId(n) =/IN …` (the `4:rl-id:n<id>` string form), or
/// the bare node variable `n = node` / `n IN [nodes…]`, LABS-250) with its
/// bound evaluated and converted.
fn ids_seek_expr(
    var: &SmallName,
    expr: &Expr,
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
) -> Option<Vec<NodeId>> {
    let (form, bound, op) = identity_comparison(expr, var)?;
    let to_id = match form {
        IdentityForm::Entity => IdConversion::NodeValue,
        IdentityForm::Id => IdConversion::Int,
        IdentityForm::ElementId => IdConversion::ElementId(relate_core::parse_node_element_id),
    };
    // The id (or id list) evaluates on the entry row — the readiness
    // proof applies like every other bound side.
    let val = eval_bound(bound, graph, row, params)?;
    if op == BinaryOp::In {
        return in_list_ids(&val, &to_id);
    }
    // Null equals nothing: the exact empty answer, as for a property
    // equality (`range_seek_expr`), never a scan the residual empties.
    if val.is_null() {
        return Some(Vec::new());
    }
    to_id.apply(&val).map(|id| vec![id])
}

/// The `IN`-seek tail shared by every left shape (id()/elementId() and the
/// bare node variable, LABS-250): a list value mapped through the id
/// conversion, deduped — a duplicate list element is a semantic regression
/// (a duplicate row), not a harmless extra. The conversion is total over
/// the list, the same contract as the scalar arm: one element it cannot
/// read declines the seek, and the residual re-evaluates the predicate —
/// the same answer, since an unreadable element can never equal the
/// variable's id. A non-list declines the seek the same way; the residual
/// re-evaluates the predicate anyway — null matches nothing, any other
/// non-list errors with InvalidArgumentType.
fn in_list_ids(val: &Value, to_id: &IdConversion) -> Option<Vec<NodeId>> {
    let Value::List(xs) = val else {
        return None;
    };
    let mut ids: Vec<NodeId> = xs
        .iter()
        .map(|x| to_id.apply(x))
        .collect::<Option<Vec<_>>>()?;
    ids.sort_unstable();
    ids.dedup();
    Some(ids)
}
