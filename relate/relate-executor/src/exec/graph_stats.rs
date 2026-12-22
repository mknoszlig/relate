//! The one live-graph [`relate_planner::PatternStats`] implementation (LABS-351): the
//! executor's compound start-element estimate consumes it directly, and
//! the top-level crate's plan-time stats adapter delegates to it, so
//! one implementation answers both consumers.

use std::collections::BTreeMap;
use std::sync::Arc;

use relate_core::Value;
use relate_ir::{BinaryOp, Expr, NodePattern, PathPattern, RelPattern};
use relate_names::{LabelId, NamedToken, PropKeyId, RelTypeId, SmallName, Token, TokenResolver};
use relate_planner::{
    endpoint_estimate, seed_on_rel_start, walk_cost, Basis, Bound, ContainsCount, DegreeDir,
    DegreeMoments, DirectionalDegreeStats, KeyStats, Provenance, RowEstimate, TwoHopShape,
};

use crate::graph::{key_heavy_count, key_value_admitted, Graph};
use crate::graph::{StringIndex, StringSeek};
use crate::overlay::ExecGraph;
use crate::pattern_walk::{ids_seek_rows, leaf_seek, Seek};
use crate::row::Row;

/// A start's walked row estimate with the trust of the figure it was
/// walked from (ADR-0694's provenance): the rows are what strategies
/// compare, the basis only gates a strategy or breaks a tie between
/// prices that are equal, never overrides a strictly cheaper row count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StartEstimate {
    pub(crate) rows: u64,
    pub(crate) basis: Basis,
}

impl StartEstimate {
    /// The one price ordering: fewer rows first, then the more
    /// trustworthy basis. Every start choice ranks by it, so no chooser
    /// carries its own tie policy.
    pub(super) fn key(self) -> (u64, std::cmp::Reverse<Basis>) {
        (self.rows, std::cmp::Reverse(self.basis))
    }

    /// The cheaper of two prices; an equal price keeps the more
    /// trustworthy basis (a tie-break, never an override of fewer rows).
    pub(super) fn cheaper(self, other: StartEstimate) -> StartEstimate {
        if other.key() < self.key() {
            other
        } else {
            self
        }
    }
}

/// One priced POINT-index window (ADR-0838): the indexed property and the
/// R-tree's candidate count for the window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpatialRows {
    /// The POINT-indexed property the window seeks.
    pub property: String,
    /// The window's candidate count.
    pub rows: u64,
}

/// Construction goes through [`GraphStats::new`] (the ADR-0218 one-
/// construction idiom the sibling plan-time stats impls use), or
/// [`GraphStats::with_row`] when per-row entering bindings are available,
/// so an inline build cannot drift from it.
pub struct GraphStats<'a> {
    graph: &'a Graph,
    params: &'a BTreeMap<String, Value>,
    row_ctx: Option<(&'a ExecGraph<'a>, &'a Row)>,
}

/// Which string predicate a priced index start answers (the plan's
/// index-start narration): the three the funnel's string recognizer
/// serves, `ENDS WITH` kept apart from `CONTAINS` because the plan names
/// them as two operators though one trigram serve answers both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StringStart {
    /// `STARTS WITH` over a RANGE index's ordered postings.
    Prefix,
    /// `CONTAINS` over a TEXT index's trigrams.
    Contains,
    /// `ENDS WITH` over a TEXT index's trigrams (the serve answers a
    /// superset the residual narrows).
    EndsWith,
}

/// One priced string start: the indexed property, the predicate, and the
/// index's candidate count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StringRows {
    /// The indexed property the predicate seeks.
    pub property: String,
    /// Which string predicate the conjunct is.
    pub start: StringStart,
    /// The index kind that serves it.
    pub index: StringIndex,
    /// The index's candidate count for the needle or prefix.
    pub rows: u64,
}

impl<'a> GraphStats<'a> {
    /// The one construction: the connection's graph and the statement's
    /// parameters.
    pub fn new(graph: &'a Graph, params: &'a BTreeMap<String, Value>) -> GraphStats<'a> {
        GraphStats {
            graph,
            params,
            row_ctx: None,
        }
    }

    /// Row-aware construction: resolves entering-row expressions (such as
    /// `UNWIND` scalars or outer-match properties) alongside literals and
    /// parameters when pricing equality, range, and contains bounds.
    pub(crate) fn with_row(
        graph: &'a ExecGraph<'a>,
        row: &'a Row,
        params: &'a BTreeMap<String, Value>,
    ) -> GraphStats<'a> {
        GraphStats {
            graph: graph.base(),
            params,
            row_ctx: (!row.is_empty()).then_some((graph, row)),
        }
    }

    /// Resolve a seek bound: literals and parameters first, then (when a
    /// row context is attached) entering-row expressions via `eval_bound`.
    /// `Value::Null` returns `None` because null never matches a seek
    /// predicate.
    fn resolve_seek_value(&self, expr: &Expr) -> Option<Value> {
        let value = expr.seek_value(self.params).or_else(|| {
            let (exec_graph, row) = self.row_ctx?;
            crate::eval::eval_bound(expr, exec_graph, row, self.params)
        })?;
        (!value.is_null()).then_some(value)
    }

    /// The POINT-index seek one `WHERE` conjunct on `var` expresses over
    /// `label` (ADR-0838): the executor funnel's own spatial recognizer
    /// (`leaf_seek`, so the plan never names a seek the funnel would not
    /// run) over the statement's literals and parameters — a row-bound
    /// origin has no plan-time value and declines — and the indexed
    /// property with the R-tree's candidate count for the window. `None`
    /// when the conjunct is no spatial window, its operands do not
    /// resolve, or the pair has no POINT index.
    pub fn spatial_rows(
        &self,
        label: &str,
        var: &SmallName,
        conjunct: &Expr,
    ) -> Option<SpatialRows> {
        let exec = ExecGraph::read(self.graph);
        let Some(Seek::Spatial(property, seek)) =
            leaf_seek(var, conjunct, &exec, &Row::new(), self.params)
        else {
            return None;
        };
        let rows = self.graph.pattern_spatial_rows(label, &property, &seek)?;
        Some(SpatialRows { property, rows })
    }

    /// The string start one `WHERE` conjunct on `var` expresses over
    /// `label`: the executor funnel's own recognizer (`leaf_seek`, so the
    /// plan never names a start the funnel would not run) over the
    /// statement's literals and parameters, with the indexed property and
    /// the serving index's candidate count. `None` when the conjunct is no
    /// string predicate, its needle does not resolve, or the pair has no
    /// index of the serving kind (`ENDS WITH` or `CONTAINS` on a RANGE
    /// index, `STARTS WITH` on a TEXT index).
    pub fn string_rows(&self, label: &str, var: &SmallName, conjunct: &Expr) -> Option<StringRows> {
        let exec = ExecGraph::read(self.graph);
        let Some(Seek::Text(property, seek)) =
            leaf_seek(var, conjunct, &exec, &Row::new(), self.params)
        else {
            return None;
        };
        let start = match &seek {
            StringSeek::Prefix(_) => StringStart::Prefix,
            StringSeek::Contains(_) => StringStart::Contains,
            StringSeek::EndsWith(_) => StringStart::EndsWith,
        };
        let (index, rows) = self.graph.pattern_string_rows(label, &property, &seek)?;
        Some(StringRows {
            property,
            start,
            index,
            rows,
        })
    }

    /// One element's compound start estimate (LABS-351): the planner's
    /// canonical endpoint ladder over this graph's stats, mapped onto
    /// the one u64 scale the executor compares. The rank sentinels
    /// share the measured scale (`direction_cost` compares them
    /// directly); the bare rank — an unlabeled element, an all-node
    /// scan — stays the whole-graph sentinel. A sampled `CONTAINS` seed
    /// compounds (ADR-0474): its first hop is the degree-scaled output
    /// floored at the whole-label scan the unseekable filter pays, the
    /// same arithmetic the planner's `direction_cost` runs, so the
    /// per-row start selection and the plan-time orientation agree on
    /// the anchor (GBL SF0.1 q8: the Forum side's 13,750-row scan floor
    /// ties Person's degree-scaled walk and the tie-break's seed
    /// comparison — 1,528 Person rows against the floored 13,750 —
    /// flips the anchor to Person).
    pub(crate) fn estimate<'c>(
        &self,
        np: &'c NodePattern,
        bound: Bound<'_>,
        where_conjuncts: impl Iterator<Item = &'c Expr> + Clone,
        first_hop: Option<&RelPattern>,
        reversed: bool,
    ) -> StartEstimate {
        let estimate = endpoint_estimate(np, bound, where_conjuncts, self);
        let basis = estimate.basis();
        // Two local facts: the orientation flag is the caller's derived
        // one (the forward walker passes false, the backward walker's
        // k > 0 pivots pass true — LABS-426), and the walk prices this
        // start's first hop only. The model itself — which estimate kind
        // gets which walk, and the seed-side derivation — is
        // [`walk_cost`]'s and [`seed_on_rel_start`]'s to state.
        let rows = walk_cost(
            estimate,
            first_hop
                .into_iter()
                .map(|rel| relate_planner::Hop::new(np, rel, seed_on_rel_start(rel, reversed))),
            self,
        );
        StartEstimate {
            rows: rows.min(u64::MAX as u128) as u64,
            basis,
        }
    }
}

/// One element's degree-scaled start estimate with its adjacent first
/// hop — the comparison both start selections run, spelled once
/// (stellar F-1-1/F-1-2/F-1-4): the bound-pivot gate and
/// `cheapest_start` rank candidates with the same numbers. Element 0's
/// first hop is the path's first rel; element k walks `rels[k - 1]`
/// backward. Element 0 is the start node the parsed-pattern invariant
/// guarantees (F-8-4's boundary, stated once here). `choose_start`'s ranker and the hub join's cost gate are
/// its callers, and the hub join's cost gate prices a pair's side B with it.
pub(super) fn element_estimate<'a>(
    stats: &GraphStats<'_>,
    path: &'a PathPattern,
    bound: relate_planner::Bound<'_>,
    conjuncts: impl Iterator<Item = &'a relate_ir::Expr> + Clone,
    k: usize,
) -> StartEstimate {
    // The walk, derived once (round 2, F-2-1: one branch on `k == 0`, not
    // three spellings of it): k == 0 is the forward walker (seed
    // nodes[0], hop rels[0]); k > 0 is the backward walker's pivot
    // candidate — the walk from nodes[k] back through rels[k-1], the
    // reversed evaluation of the planned spelling (LABS-426).
    // `nodes[k]` exists for every k the callers pass (the parsed-pattern
    // invariant: one more node than rels, index 0 the start node).
    let np = &path.nodes[k];
    let first_hop = path.rels.get(k.saturating_sub(1));
    let reversed = k > 0;
    stats.estimate(np, bound, conjuncts, first_hop, reversed)
}

impl GraphStats<'_> {
    /// The store id behind a named planning token (ADR-0541, ADR-0900):
    /// `Id` answers it, `Absent` answers `None` without a store read, and
    /// only `Unresolved` resolves by name through `resolve`. `None` means
    /// no stored entity carries the name.
    fn id_of<K>(
        name: &SmallName,
        token: Token<K>,
        resolve: impl FnOnce(&str) -> Token<K>,
    ) -> Option<K> {
        token.id_or_else(|| name.with_str(|text| resolve(text).id()))
    }

    /// [`GraphStats::id_of`] for a property key, against the key dictionary.
    fn id_of_key(&self, name: &SmallName, token: Token<PropKeyId>) -> Option<PropKeyId> {
        Self::id_of(name, token, |text| self.graph.resolve_key(text))
    }

    /// [`GraphStats::id_of`] for a node label, against the label dictionary
    /// (ADR-0900).
    fn id_of_label(&self, name: &SmallName, token: Token<LabelId>) -> Option<LabelId> {
        Self::id_of(name, token, |text| self.graph.resolve_label(text))
    }

    /// [`GraphStats::id_of`] for a relationship type, against the
    /// relationship-type dictionary (ADR-0900).
    fn id_of_rel_type(&self, name: &SmallName, token: Token<RelTypeId>) -> Option<RelTypeId> {
        Self::id_of(name, token, |text| self.graph.resolve_rel_type(text))
    }

    /// The interned `(label, property)` ids of a value-keyed consult; `None`
    /// when either side was never interned.
    fn pair_ids(
        &self,
        label: &NamedToken<LabelId>,
        property: &NamedToken<PropKeyId>,
    ) -> Option<(LabelId, PropKeyId)> {
        Some((
            self.id_of_label(&label.0, label.1)?,
            self.id_of_key(&property.0, property.1)?,
        ))
    }

    /// A declared index's posting length for the equality: its postings
    /// are a superset of the live values (ADR-0018: superseded versions
    /// stay until the next prune), so an upper bound.
    fn index_estimate(&self, lid: LabelId, kid: PropKeyId, value: &Value) -> Option<RowEstimate> {
        let rows = self.graph.pattern_equality_rows_by_id(lid, kid, value)?;
        Some(RowEstimate {
            rows,
            provenance: Provenance::UpperBound,
        })
    }

    /// The key's sketches: a heavy value answers with its own count and any
    /// other with the admitted values spread over the distinct count. A
    /// value the type gate declines (a null, a NaN, long text, a list) is
    /// unmeasured: the sketches never saw such a value.
    fn sketch_estimate(&self, lid: LabelId, kid: PropKeyId, value: &Value) -> Option<RowEstimate> {
        if !key_value_admitted(value) {
            return None;
        }
        let stats = self.graph.key_stats(lid, kid)?;
        let rows = stats.equality_rows(
            key_heavy_count(&stats, value),
            self.graph.label_count_by_id(lid),
        );
        Some(RowEstimate {
            rows,
            provenance: stats.provenance,
        })
    }

    /// The one by-name read of a (label, property) pair: the pair as text
    /// for the name-keyed store path, or `None` for an `Absent` label (a
    /// plan-time fact: the store never interned it) before any store read.
    /// The caller picks what an absent label means for its figure.
    fn with_label_property<R>(
        &self,
        (label, label_token): &NamedToken<LabelId>,
        property: &NamedToken<PropKeyId>,
        read: impl FnOnce(&str, &str) -> R,
    ) -> Option<R> {
        if *label_token == Token::Absent {
            return None;
        }
        Some(label.with_str(|label_text| {
            property
                .0
                .with_str(|property_text| read(label_text, property_text))
        }))
    }

    /// The interned ids of `rel_types`; a name the store never interned
    /// selects nothing, so it drops out (the moments' "selects nothing"
    /// contract, not a fabricated id).
    fn type_ids(&self, rel_types: &[NamedToken<RelTypeId>]) -> Vec<RelTypeId> {
        rel_types
            .iter()
            .filter_map(|(name, token)| self.id_of_rel_type(name, *token))
            .collect()
    }

    /// The one per-label scaffold the degree figures share: resolve the
    /// type names, price the type selection (`None` when no type is named:
    /// every type) over each named label — a label the store never
    /// interned selects nothing, so it prices as `T::default()` — or over
    /// every label (`None` label id) when no label is named, and keep the
    /// smallest per-label figure, the tighter bound on a node carrying all
    /// the labels (the `degree_tail` min discipline).
    fn min_over_labels<T: Default>(
        &self,
        labels: &[NamedToken<LabelId>],
        rel_types: &[NamedToken<RelTypeId>],
        price: impl Fn(Option<LabelId>, Option<&[RelTypeId]>) -> T,
        size: impl Fn(&T) -> u128,
    ) -> Option<T> {
        let type_ids = self.type_ids(rel_types);
        let types = (!rel_types.is_empty()).then_some(type_ids.as_slice());
        if labels.is_empty() {
            return Some(price(None, types));
        }
        labels
            .iter()
            .map(|(name, token)| {
                self.id_of_label(name, *token)
                    .map_or_else(T::default, |id| price(Some(id), types))
            })
            .min_by_key(size)
    }
}

impl relate_planner::PatternStats for GraphStats<'_> {
    fn label_rows(&self, (name, token): &NamedToken<LabelId>) -> Option<u64> {
        Some(
            self.id_of_label(name, *token)
                .map_or(0, |id| self.graph.label_count_by_id(id)),
        )
    }

    fn equality_rows(
        &self,
        (label, label_token): &NamedToken<LabelId>,
        property: &NamedToken<PropKeyId>,
        value: &Expr,
    ) -> Option<u64> {
        let value = self.resolve_seek_value(value)?;
        let lid = self.id_of_label(label, *label_token)?;
        let kid = self.id_of_key(&property.0, property.1)?;
        self.graph.pattern_equality_rows_by_id(lid, kid, &value)
    }

    /// The ids seek's own count. The pure shape check runs first, so a
    /// conjunct that compares no identity costs no view.
    fn id_rows(&self, var: &SmallName, conjunct: &Expr) -> Option<u64> {
        relate_ir::identity_comparison(conjunct, var)?;
        match self.row_ctx {
            Some((graph, row)) => ids_seek_rows(var, conjunct, graph, row, self.params),
            None => {
                let graph = ExecGraph::read(self.graph);
                ids_seek_rows(var, conjunct, &graph, &Row::new(), self.params)
            }
        }
    }

    /// ADR-0486: the range window's posting-length count, delegated to
    /// [`Graph::pattern_range_rows`] — the same `range_seek_cardinality`
    /// the executor's own seek cardinality reads, so the ladder's price
    /// and the runtime funnel decline together. The bound resolves via
    /// [`GraphStats::resolve_seek_value`]: literals and parameters at plan
    /// time, plus entering-row expressions when a row context is attached.
    fn range_rows(
        &self,
        label: &NamedToken<LabelId>,
        property: &NamedToken<PropKeyId>,
        op: BinaryOp,
        bound: &Expr,
    ) -> Option<u64> {
        let bound = self.resolve_seek_value(bound)?;
        // The one by-name fallback: the range seek's owned forms are
        // names, so a resolved label still reads through the name-keyed
        // store path; an `Absent` label declines before any store read.
        self.with_label_property(label, property, |label_text, property_text| {
            self.graph
                .pattern_range_rows(label_text, property_text, op, &bound)
        })
        .flatten()
    }

    /// The count is always measurable — the TEXT index's exact answer, or
    /// without one the sampled estimate ([`Graph::pattern_contains_rows`])
    /// — so only a non-string needle stays unmeasured (`None`, the ladder's
    /// fallback). The provenance stays typed in [`ContainsCount`]; the
    /// planner compounds the sampled form's scan floor on its one scale
    /// (ADR-0474). The sample rides the name-keyed store path like
    /// `range_rows`; an `Absent` label is the measurable zero the by-name
    /// path answers for a label never interned.
    fn contains_rows(
        &self,
        label: &NamedToken<LabelId>,
        property: &NamedToken<PropKeyId>,
        needle: &Expr,
    ) -> Option<ContainsCount> {
        let needle = self.resolve_seek_value(needle)?;
        let Value::String(needle) = needle else {
            return None;
        };
        Some(
            self.with_label_property(label, property, |label_text, property_text| {
                self.graph
                    .pattern_contains_rows(label_text, property_text, &needle)
            })
            .unwrap_or(ContainsCount::SampleScan { rows: 0, scan: 0 }),
        )
    }

    /// The per-key statistics of the `(label, property)` pair, shared with
    /// the graph's published entry; `None` while the label's statistics are
    /// unbuilt (a consult records the build request, the pump serves it).
    fn key_stats(
        &self,
        label: &NamedToken<LabelId>,
        property: &NamedToken<PropKeyId>,
    ) -> Option<Arc<KeyStats>> {
        let (lid, kid) = self.pair_ids(label, property)?;
        self.graph.key_stats(lid, kid)
    }

    /// A range bound's value, resolved via [`GraphStats::resolve_seek_value`].
    fn bound_value(&self, bound: &Expr) -> Option<Value> {
        self.resolve_seek_value(bound)
    }

    /// An equality's row estimate with provenance, resolved via
    /// [`GraphStats::resolve_seek_value`]. The sources are ordered here
    /// and nowhere else: a declared index's postings first, then the key's
    /// sketches.
    fn equality_estimate(
        &self,
        label: &NamedToken<LabelId>,
        property: &NamedToken<PropKeyId>,
        value: &Expr,
    ) -> Option<RowEstimate> {
        let value = self.resolve_seek_value(value)?;
        let (lid, kid) = self.pair_ids(label, property)?;
        self.index_estimate(lid, kid, &value)
            .or_else(|| self.sketch_estimate(lid, kid, &value))
    }

    fn rel_type_rows(&self, (name, token): &NamedToken<RelTypeId>) -> Option<u64> {
        Some(
            self.id_of_rel_type(name, *token)
                .map_or(0, |id| self.graph.pattern_rel_type_rows_by_id(id)),
        )
    }

    /// LABS-351: the live graph's histogram tail (the executor keeps the
    /// real one; the null stats default None).
    fn degree_tail(
        &self,
        label: &NamedToken<LabelId>,
        rel_type: &NamedToken<RelTypeId>,
    ) -> Option<u64> {
        let label_id = self.id_of_label(&label.0, label.1)?;
        let type_id = self.id_of_rel_type(&rel_type.0, rel_type.1)?;
        self.graph.pattern_degree_tail_by_id(label_id, type_id)
    }

    /// LABS-991: the live histograms' any-label tail, read by the plan
    /// token's relationship-type id (no by-name histogram lookup at
    /// execution).
    fn any_degree_tail(&self, rel_type: Option<&NamedToken<RelTypeId>>) -> Option<u64> {
        match rel_type {
            Some((name, token)) => {
                let type_id = self.id_of_rel_type(name, *token)?;
                self.graph.pattern_type_degree_tail_by_id(type_id)
            }
            None => self.graph.pattern_any_degree_tail(),
        }
    }

    /// The live histograms' out-degree moments, bounded per label by
    /// [`GraphStats::min_over_labels`].
    fn degree_moments(
        &self,
        labels: &[NamedToken<LabelId>],
        rel_types: &[NamedToken<RelTypeId>],
    ) -> Option<DegreeMoments> {
        self.min_over_labels(
            labels,
            rel_types,
            |label_id, types| self.graph.pattern_degree_moments(label_id, types),
            |moments| moments.sum,
        )
    }

    /// The live pair counts' in-degree sum, bounded the same way as
    /// [`PatternStats::degree_moments`]: the smallest per-label sum.
    fn in_degree_sum(
        &self,
        labels: &[NamedToken<LabelId>],
        rel_types: &[NamedToken<RelTypeId>],
    ) -> Option<u128> {
        self.min_over_labels(
            labels,
            rel_types,
            |label_id, types| self.graph.pattern_in_degree_sum(label_id, types),
            |sum| *sum,
        )
    }

    fn directional_degree_stats(
        &self,
        label: &NamedToken<LabelId>,
        rel_type: &NamedToken<RelTypeId>,
        dir: DegreeDir,
    ) -> Option<DirectionalDegreeStats> {
        let Some(label_id) = self.id_of_label(&label.0, label.1) else {
            return Some(DirectionalDegreeStats::default());
        };
        let Some(type_id) = self.id_of_rel_type(&rel_type.0, rel_type.1) else {
            return Some(DirectionalDegreeStats {
                label_rows: self.graph.exact_label_count_by_id(label_id),
                ..DirectionalDegreeStats::default()
            });
        };
        Some(
            self.graph
                .pattern_directional_degree_stats_by_id(label_id, type_id, dir),
        )
    }

    fn in_degree_tail(
        &self,
        label: &NamedToken<LabelId>,
        rel_type: &NamedToken<RelTypeId>,
    ) -> Option<u64> {
        let label_id = self.id_of_label(&label.0, label.1)?;
        let type_id = self.id_of_rel_type(&rel_type.0, rel_type.1)?;
        self.graph.pattern_in_degree_tail_by_id(label_id, type_id)
    }

    fn two_hop_count(
        &self,
        shape: TwoHopShape,
        mid_label: Option<&NamedToken<LabelId>>,
        first_type: &NamedToken<RelTypeId>,
        second_type: &NamedToken<RelTypeId>,
    ) -> Option<u128> {
        if !self.graph.two_hop_stats_ready() {
            return None;
        }
        let Some(t1) = self.id_of_rel_type(&first_type.0, first_type.1) else {
            return Some(0);
        };
        let Some(t2) = self.id_of_rel_type(&second_type.0, second_type.1) else {
            return Some(0);
        };
        let mid_id = match mid_label {
            None => None,
            Some((name, token)) => match self.id_of_label(name, *token) {
                Some(id) => Some(id),
                None => return Some(0),
            },
        };
        self.graph.pattern_two_hop_count(shape, mid_id, t1, t2)
    }

    fn sample_walk_work(
        &self,
        path: &PathPattern,
        reverse: bool,
        where_conjuncts: &[&Expr],
        budget: usize,
    ) -> Option<u128> {
        super::walk_sampler::sample_walk_work(
            self.graph,
            self.params,
            path,
            reverse,
            where_conjuncts,
            budget,
        )
    }
}
