//! Planner cardinality hints read from the connection's graph.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

use relate_executor::{Graph, RangeIndexGroup};
use relate_ir::{BinaryOp, Expr};
use relate_names::{LabelId, NamedToken, PropKeyId, RelTypeId, SmallName};
use relate_planner::PatternStats;

use crate::Value;

/// The one contract every plan-tree stats read goes through (ADR-0218
/// estimates + typed node warnings): the planner's `PatternStats`
/// estimates plus the store's property-index facts — implemented by
/// [`GraphPatternStats`] (the one construction every plan read site
/// builds, ADR-0218) and by the test fakes.
pub(crate) trait PlanStats: PatternStats {
    /// Whether the store carries any property index — the gate the plan
    /// tree's `AllNodesScan` warning reads (it names no index).
    fn has_property_index(&self) -> bool;

    /// Every node RANGE index as one group of its ordered properties — the
    /// one fact both the `MissingIndex` notification and the keyed seek line
    /// read, through the executor's typed catalog details (never a re-parse
    /// of `IndexDef.property`). A composite index is one group, which the
    /// per-pair view cannot tell from several single-property indexes; a
    /// relationship index contributes none.
    fn range_index_groups(&self) -> Vec<RangeIndexGroup>;

    /// Whether the store carries a RANGE index serving an equality seek
    /// on one `(label, property)` pair — the one spelling of the
    /// predicate both the keyed-lookup narration (LABS-1083's
    /// `NodeByLabelSeek`) and the `MissingIndex` notification test
    /// against, derived from [`Self::range_index_groups`] (every component
    /// of a composite index serves) so no second table states it.
    fn range_index_serves(&self, label: &str, property: &str) -> bool {
        self.range_index_groups()
            .iter()
            .any(|g| g.label == label && g.properties.iter().any(|p| p == property))
    }

    /// The POINT-index seek one `WHERE` conjunct on `var` expresses over
    /// `label` (ADR-0838), with the indexed property and the R-tree's
    /// candidate count — the live graph answers through the executor
    /// funnel's own recognizer; test fakes decline (`None`) unless they
    /// carry a spatial table.
    fn spatial_rows(
        &self,
        _label: &str,
        _var: &SmallName,
        _conjunct: &Expr,
    ) -> Option<relate_executor::SpatialRows> {
        None
    }

    /// The string start one `WHERE` conjunct on `var` expresses over
    /// `label` (the plan's index-start narration): the live graph answers
    /// through the executor funnel's own string recognizer, with the
    /// indexed property, the predicate and the index's candidate count;
    /// test fakes decline (`None`) unless they carry a string table.
    fn string_rows(
        &self,
        _label: &str,
        _var: &SmallName,
        _conjunct: &Expr,
    ) -> Option<relate_executor::StringRows> {
        None
    }

    /// The store's active pattern-engine rung (LABS-1117), stamped on
    /// every `MATCH` plan node so EXPLAIN carries the one static fact
    /// about which rung governs the clause's gates. The live graph
    /// answers; test fakes decline (`None`), so their trees carry no rung.
    fn pattern_engine(&self) -> Option<relate_executor::PatternEngine> {
        None
    }

    /// Whether a `SEARCH` on the given index spec may engage the
    /// filter-first pre-filter (ADR-0892 §6's static gate, ADR-0894) — the
    /// fact the plan node's `filter-first: eligible` detail reads. The
    /// live graph answers through the executor's one predicate; test
    /// fakes decline (`false`), so their trees carry no marker.
    fn vector_filter_first_eligible(&self, _spec: &relate_ir::SearchIndexSpec) -> bool {
        false
    }
}

/// Label, index, and relationship-type counts from the connection's graph.
/// Parameter predicates resolve against the statement's parameter map.
/// Fields are private: construction goes through
/// [`GraphPatternStats::new`] (the one construction every plan read site
/// builds, ADR-0218), so an inline build cannot drift from it.
pub(crate) struct GraphPatternStats<'a> {
    graph: &'a Graph,
    params: &'a BTreeMap<String, Value>,
    /// Whether planning consulted the per-key value statistics
    /// (`key_stats` or `equality_estimate`), whatever the answer: a plan
    /// that did is priced from a store state the plan cache must watch
    /// (ADR-0503's stats generation, plus the key-statistics epoch).
    key_stats_consulted: AtomicBool,
    /// Whether a range bound prices from its value or from the key's
    /// distribution (ADR-0712 decision 5).
    pricing: ValuePricing,
}

/// How the plan-time adapter answers a range bound's number (ADR-0712).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ValuePricing {
    /// A bound the statement supplied prices from its value (decision 3).
    FromValues,
    /// Every bound prices from the key's distribution (decision 4): the
    /// form a value-volatile template re-plans in (decision 5).
    Distribution,
}

impl<'a> GraphPatternStats<'a> {
    /// The one construction every plan read site builds (ADR-0218): the
    /// connection's graph and the statement's parameters, read under the
    /// caller's read guard.
    pub(crate) fn new(
        graph: &'a relate_executor::Graph,
        params: &'a std::collections::BTreeMap<String, Value>,
    ) -> GraphPatternStats<'a> {
        GraphPatternStats {
            graph,
            params,
            key_stats_consulted: AtomicBool::new(false),
            pricing: ValuePricing::FromValues,
        }
    }

    /// The same construction with the pricing chosen: a value-volatile
    /// template plans through [`ValuePricing::Distribution`].
    pub(crate) fn with_pricing(mut self, pricing: ValuePricing) -> Self {
        self.pricing = pricing;
        self
    }

    /// Whether any consult of the per-key value statistics went through
    /// this adapter: the one fact the plan cache stamps a plan with (the
    /// statistics epoch it was planned at) so that only plans that read the
    /// statistics replan when the statistics change.
    pub(crate) fn consulted_key_stats(&self) -> bool {
        self.key_stats_consulted.load(Ordering::Relaxed)
    }
}

impl PlanStats for GraphPatternStats<'_> {
    /// Whether the store carries any property index — the gate the plan
    /// tree's `AllNodesScan` warning reads.
    fn has_property_index(&self) -> bool {
        !self.graph.named_indexes().is_empty()
    }

    fn range_index_groups(&self) -> Vec<RangeIndexGroup> {
        self.graph.range_indexed_node_groups()
    }

    /// The POINT-index window rides the executor's one recognizer and
    /// count (ADR-0838).
    fn spatial_rows(
        &self,
        label: &str,
        var: &SmallName,
        conjunct: &Expr,
    ) -> Option<relate_executor::SpatialRows> {
        relate_executor::GraphStats::new(self.graph, self.params).spatial_rows(label, var, conjunct)
    }

    /// The string start rides the executor's one recognizer and count.
    fn string_rows(
        &self,
        label: &str,
        var: &SmallName,
        conjunct: &Expr,
    ) -> Option<relate_executor::StringRows> {
        relate_executor::GraphStats::new(self.graph, self.params).string_rows(label, var, conjunct)
    }

    /// The store's static pattern-engine rung (LABS-1117): the
    /// `RELATE_PATTERN_ENGINE` value read once at `Database::open`.
    fn pattern_engine(&self) -> Option<relate_executor::PatternEngine> {
        Some(self.graph.pattern_engine())
    }

    /// The filter-first static gate rides the executor's one predicate
    /// (ADR-0894): the plan marker and the runtime engagement gate read
    /// the same eligibility facts, so the two cannot drift.
    fn vector_filter_first_eligible(&self, spec: &relate_ir::SearchIndexSpec) -> bool {
        relate_executor::filter_first_plan_eligible(self.graph, &spec.index_name, &spec.filters)
    }
}

impl PatternStats for GraphPatternStats<'_> {
    // One canonical live-graph implementation (LABS-351): every
    // PatternStats method delegates to the executor's GraphStats, so
    // plan-time ordering and exec-time start selection read the same
    // numbers. Only has_property_index and range_index_groups
    // (this crate's own plan-warning/notification facts) stay local.
    fn label_rows(&self, label: &NamedToken<LabelId>) -> Option<u64> {
        relate_executor::GraphStats::new(self.graph, self.params).label_rows(label)
    }

    fn equality_rows(
        &self,
        label: &NamedToken<LabelId>,
        property: &NamedToken<PropKeyId>,
        value: &Expr,
    ) -> Option<u64> {
        relate_executor::GraphStats::new(self.graph, self.params)
            .equality_rows(label, property, value)
    }

    /// The id lookup's price rides the same delegation.
    fn id_rows(&self, var: &SmallName, conjunct: &Expr) -> Option<u64> {
        relate_executor::GraphStats::new(self.graph, self.params).id_rows(var, conjunct)
    }

    /// ADR-0486: the range window rides the same delegation — without
    /// this forward the plan path answered the trait's default `None`
    /// and every live plan kept the label-count pricing (the
    /// `degree_tail` precedent, LABS-426).
    fn range_rows(
        &self,
        label: &NamedToken<LabelId>,
        property: &NamedToken<PropKeyId>,
        op: BinaryOp,
        bound: &Expr,
    ) -> Option<u64> {
        relate_executor::GraphStats::new(self.graph, self.params)
            .range_rows(label, property, op, bound)
    }

    fn contains_rows(
        &self,
        label: &NamedToken<LabelId>,
        property: &NamedToken<PropKeyId>,
        needle: &Expr,
    ) -> Option<relate_planner::ContainsCount> {
        relate_executor::GraphStats::new(self.graph, self.params)
            .contains_rows(label, property, needle)
    }

    fn rel_type_rows(&self, rel_type: &NamedToken<RelTypeId>) -> Option<u64> {
        relate_executor::GraphStats::new(self.graph, self.params).rel_type_rows(rel_type)
    }

    /// LABS-426 (the mean-to-tail flip): the histogram tail rides the same
    /// delegation — without this forward the plan path answered the
    /// trait's default `None` and every live plan kept the mean.
    fn degree_tail(
        &self,
        label: &NamedToken<LabelId>,
        rel_type: &NamedToken<RelTypeId>,
    ) -> Option<u64> {
        relate_executor::GraphStats::new(self.graph, self.params).degree_tail(label, rel_type)
    }

    /// LABS-991: the any-label tail rides the same delegation.
    fn any_degree_tail(&self, rel_type: Option<&NamedToken<RelTypeId>>) -> Option<u64> {
        relate_executor::GraphStats::new(self.graph, self.params).any_degree_tail(rel_type)
    }

    /// The degree moments ride the same delegation.
    fn degree_moments(
        &self,
        labels: &[NamedToken<LabelId>],
        rel_types: &[NamedToken<RelTypeId>],
    ) -> Option<relate_planner::DegreeMoments> {
        relate_executor::GraphStats::new(self.graph, self.params).degree_moments(labels, rel_types)
    }

    /// The per-key value statistics ride the same delegation: without this
    /// forward the plan path answered the trait's default `None` and no
    /// live plan could read a measured key (the `range_rows` precedent).
    fn key_stats(
        &self,
        label: &NamedToken<LabelId>,
        property: &NamedToken<PropKeyId>,
    ) -> Option<std::sync::Arc<relate_planner::KeyStats>> {
        self.key_stats_consulted.store(true, Ordering::Relaxed);
        relate_executor::GraphStats::new(self.graph, self.params).key_stats(label, property)
    }

    /// The unindexed-equality estimate rides the same delegation.
    fn equality_estimate(
        &self,
        label: &NamedToken<LabelId>,
        property: &NamedToken<PropKeyId>,
        value: &Expr,
    ) -> Option<relate_planner::RowEstimate> {
        self.key_stats_consulted.store(true, Ordering::Relaxed);
        relate_executor::GraphStats::new(self.graph, self.params)
            .equality_estimate(label, property, value)
    }

    /// A parameter bound's value rides the same delegation, unless the
    /// source prices from the distribution (ADR-0712 decision 5).
    fn bound_value(&self, bound: &Expr) -> Option<Value> {
        if self.pricing == ValuePricing::Distribution {
            return None;
        }
        relate_executor::GraphStats::new(self.graph, self.params).bound_value(bound)
    }

    /// The in-degree sum rides the same delegation.
    fn in_degree_sum(
        &self,
        labels: &[NamedToken<LabelId>],
        rel_types: &[NamedToken<RelTypeId>],
    ) -> Option<u128> {
        relate_executor::GraphStats::new(self.graph, self.params).in_degree_sum(labels, rel_types)
    }

    fn directional_degree_stats(
        &self,
        label: &NamedToken<LabelId>,
        rel_type: &NamedToken<RelTypeId>,
        dir: relate_planner::DegreeDir,
    ) -> Option<relate_planner::DirectionalDegreeStats> {
        relate_executor::GraphStats::new(self.graph, self.params)
            .directional_degree_stats(label, rel_type, dir)
    }

    fn in_degree_tail(
        &self,
        label: &NamedToken<LabelId>,
        rel_type: &NamedToken<RelTypeId>,
    ) -> Option<u64> {
        relate_executor::GraphStats::new(self.graph, self.params).in_degree_tail(label, rel_type)
    }

    fn two_hop_count(
        &self,
        shape: relate_planner::TwoHopShape,
        mid_label: Option<&NamedToken<LabelId>>,
        first_type: &NamedToken<RelTypeId>,
        second_type: &NamedToken<RelTypeId>,
    ) -> Option<u128> {
        relate_executor::GraphStats::new(self.graph, self.params).two_hop_count(
            shape,
            mid_label,
            first_type,
            second_type,
        )
    }

    fn sample_walk_work(
        &self,
        path: &relate_ir::PathPattern,
        reverse: bool,
        where_conjuncts: &[&Expr],
        budget: usize,
    ) -> Option<u128> {
        relate_executor::GraphStats::new(self.graph, self.params).sample_walk_work(
            path,
            reverse,
            where_conjuncts,
            budget,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use relate_ir::Expr;

    use crate::Value;

    #[test]
    fn seek_value_resolves_literals_and_parameters() {
        let mut params = BTreeMap::new();
        params.insert("city".into(), Value::String(Arc::from("Manila")));
        assert_eq!(
            Expr::Parameter("city".into()).seek_value(&params),
            Some(Value::String(Arc::from("Manila")))
        );
        assert_eq!(
            Expr::String("Toronto".into()).seek_value(&params),
            Some(Value::String(Arc::from("Toronto")))
        );
        assert_eq!(Expr::Parameter("missing".into()).seek_value(&params), None);
    }

    /// The plan-time adapter forwards the per-key statistics: the first
    /// consult of an unbuilt label is `None` and requests the build, the
    /// engine's maintenance entry serves it, and the next consult measures
    /// the key (the forward being what makes a live plan see it at all; the
    /// statement-completion seam that calls the entry is tested in
    /// `connection/stats_pump.rs`).
    #[test]
    fn key_statistics_reach_the_plan_time_adapter_after_the_build_is_served() {
        use relate_names::SmallName;
        use relate_planner::PatternStats;

        let graph = relate_executor::Graph::default();
        graph.begin_write().unwrap();
        for i in 0..60 {
            let country = Value::String(Arc::from(format!("C{}", i % 6)));
            graph
                .create_node(
                    vec!["City".into()],
                    BTreeMap::from([("country".to_string(), country)]),
                )
                .unwrap();
        }
        graph.commit_write();
        let params = BTreeMap::new();
        let stats = super::GraphPatternStats::new(&graph, &params);
        let named_label = |name: &str| {
            relate_names::unresolved::<relate_names::LabelId>(SmallName::from_name(name))
        };
        let named = |name: &str| relate_names::unresolved(SmallName::from_name(name));
        let (city, country) = (named_label("City"), named("country"));
        let value = Expr::String("C1".into());
        assert!(stats.key_stats(&city, &country).is_none(), "unbuilt");
        assert!(stats.equality_estimate(&city, &country, &value).is_none());

        assert_eq!(graph.build_pending_key_stats(usize::MAX, || true), 1);

        let built = stats.key_stats(&city, &country).expect("built");
        assert_eq!(built.count, 60);
        assert!(
            (5..=7).contains(&built.distinct),
            "6 values: {}",
            built.distinct
        );
        let estimate = stats
            .equality_estimate(&city, &country, &value)
            .expect("measured");
        assert_eq!(estimate.provenance, relate_planner::Provenance::Sketched);
        assert!(
            (8..=12).contains(&estimate.rows),
            "10 rows each: {}",
            estimate.rows
        );
    }

    /// The plan-time adapter forwards the in-degree sum to the executor's
    /// live pair counts (LABS-1661): a sink label's arriving rels.
    #[test]
    fn in_degree_sum_delegates_to_the_live_pair_counts() {
        use relate_names::{SmallName, Token};
        use relate_planner::PatternStats;

        let graph = relate_executor::Graph::default();
        graph.begin_write().unwrap();
        let from = graph
            .create_node(vec!["Src".into()], BTreeMap::new())
            .unwrap();
        let to = graph
            .create_node(vec!["Sink".into()], BTreeMap::new())
            .unwrap();
        graph
            .create_rel(from, to, "R".into(), BTreeMap::new())
            .unwrap();
        graph.commit_write();
        let params = BTreeMap::new();
        let stats = super::GraphPatternStats::new(&graph, &params);
        let named_label = |name: &str| {
            relate_names::unresolved::<relate_names::LabelId>(SmallName::from_name(name))
        };
        let named = |name: &str| (SmallName::from_name(name), Token::Unresolved);
        assert_eq!(
            stats.in_degree_sum(&[named_label("Sink")], &[named("R")]),
            Some(1)
        );
        assert_eq!(stats.in_degree_sum(&[named_label("Src")], &[]), Some(0));
    }
}
