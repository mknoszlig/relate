//! The pivot / start-selection mechanism for a `MATCH` path walk
//! (LABS-352): ADR-0350's bound-node pivot, ADR-0351's cheapest-start
//! selector, the backward walker and the `pattern_self_contained`
//! order-safety gate, and `choose_start` — the one orchestration of the
//! eligibility gates, the bound pivot, its estimate gate, and the
//! cheapest-start fallback. The forward walker stays in [`super::expand`];
//! this module owns the mechanism that chooses where a walk starts — the
//! one selection ([`choose_start`]) plus the machinery it gates — and
//! walks a pivot's prefix backwards.

#[cfg(test)]
use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};

use relate_core::{NodeId, RelId, Result, Value};
use relate_ir::{Direction, Expr, PathPattern, RelPattern};

use crate::overlay::ExecGraph;
use crate::pattern_walk::{
    bind_pattern_node, bound_node, commit_trail, node_candidates, RelHop, Selection, UsedRels,
};
use crate::row::{row_bound, Row};

use super::completion::{conjuncts_hold_at, Completion};
use super::expand::{admit_candidate, admit_far_node_at, match_node, PathMatch};
use super::graph_stats::element_estimate;
use super::predicate_spec;
use super::pushdown::residual_ok_skipping;
use super::rel_seek::RelSeek;
use super::rider::BindingSink;
use super::walk_plans::{StartPlan, WalkPlans};

#[cfg(test)]
thread_local! {
    /// ADR-0350 test hook: hops the backward walker took, so a test can
    /// assert the pivot engaged (and, negated, that a fallback did not).
    static PIVOT_BACKWARD_HOPS: Cell<u64> = const { Cell::new(0) };
    /// ADR-0350 test hook: force the index-0 start so a test can compare
    /// the pivot's rows against the un-pivoted expansion.
    static PIVOT_DISABLED: Cell<bool> = const { Cell::new(false) };
}

/// The one test hook for start-selection A/B runs (stellar F-1-13):
/// `with_pivot_disabled` sets it for the closure's duration.
#[cfg(test)]
fn pivot_disabled() -> bool {
    PIVOT_DISABLED.with(Cell::get)
}

#[cfg(test)]
pub(super) fn take_pivot_backward_hops() -> u64 {
    PIVOT_BACKWARD_HOPS.with(|count| count.replace(0))
}

#[cfg(test)]
pub(super) fn with_pivot_disabled<R>(f: impl FnOnce() -> R) -> R {
    super::test_support::with_flag_disabled(&PIVOT_DISABLED, f)
}

/// The walk's chosen start as the metric vocabulary spells it (LABS-369):
/// the selection's element and direction plus the reason class — the
/// mapping lives beside the vocabulary it interprets, so the orchestration
/// site records one value.
pub(super) fn walk_start(
    selection: Option<&Selection>,
    seek: &RelSeek,
) -> crate::metrics::WalkStart {
    match selection {
        Some(Selection::Pivot((k, _))) => crate::metrics::WalkStart {
            element: *k,
            backward: true,
            reason: crate::metrics::StartReason::BoundPivot,
        },
        Some(Selection::Cheapest(k)) => crate::metrics::WalkStart {
            element: *k,
            backward: false,
            reason: crate::metrics::StartReason::Cheapest,
        },
        None => crate::metrics::WalkStart {
            // The index-0 start, forward — `seed_side_forward`'s one
            // spelling — with the seek-anchored reason when the walk
            // rides a relationship seek.
            reason: if matches!(seek, RelSeek::Anchored(..)) {
                crate::metrics::StartReason::SeekAnchored
            } else {
                crate::metrics::StartReason::IndexZero
            },
            ..crate::metrics::WalkStart::seed_side_forward()
        },
    }
}

/// ADR-0351's start loop: enumerate the chosen element's candidates — its
/// own pattern filters and residual conjuncts apply exactly as
/// `match_node`'s per-candidate checks would — bind each, and run the
/// ADR-0350 backward walker from it; the walker's suffix hand-off
/// short-circuits on that binding.
pub(super) fn cheapest_start_expansion(
    pm: &PathMatch<'_, '_>,
    k: usize,
    row: Row,
    used: UsedRels,
    sink: &mut dyn BindingSink,
) -> Result<()> {
    let np = &pm.path.nodes[k];
    let candidates = node_candidates(pm.graph, np, &row, pm.params, pm.residual.conjuncts)?;
    forced_pivot_expansion(pm, k, &row, &used, candidates, sink)
}

/// Bind each forced candidate at pivot node `k` (running gate, node admission,
/// binding, and ready-conjunct checks) and drive the backward walker into `sink`.
pub(super) fn forced_pivot_expansion(
    pm: &PathMatch<'_, '_>,
    k: usize,
    row: &Row,
    used: &UsedRels,
    candidates: impl IntoIterator<Item = NodeId>,
    sink: &mut dyn BindingSink,
) -> Result<()> {
    let PathMatch {
        graph,
        path,
        params,
        residual,
        ..
    } = *pm;
    let np = &path.nodes[k];
    // The residual's ready conjuncts, derived once for the whole candidate
    // loop (every candidate binds the same names before the residual
    // runs), not re-derived per scanned node — with the gate-settled
    // conjuncts already skipped (predicate_spec.rs: the gate evaluated
    // them under the candidate's own read, so the re-run is redundant).
    let ready = super::pushdown::ready_conjuncts_ordered(
        residual,
        row,
        np.variable.as_ref(),
        pm.spec.settled_conjuncts(),
    );
    // The scan-predicate gate, hoisted out of the loop (predicate_spec.rs);
    // the admission pair below (`candidate_ok` + `admit`) owns what it
    // settles.
    let gate = pm.spec.gate_spec(np, row);
    let completion = residual.completion_at(path.rels.is_empty());
    // The start bind's rung — the schema after the walk binds node k from
    // the entry row.
    let node_rung = &pm.ladder.node[k];
    for id in candidates {
        graph.cancel_tick()?;
        if sink.halted() {
            break;
        }
        if !predicate_spec::candidate_ok(graph, gate, id, completion)? {
            continue;
        }
        // The admission's second half (predicate_spec.rs): a gated
        // candidate's one store read already covered `node_ok`'s
        // checks, so the pattern's own check runs only ungated.
        if !predicate_spec::admit(graph, gate, id, np, row, params)? {
            continue;
        }
        let mut row2 = row.clone();
        if !bind_pattern_node(
            graph,
            &mut row2,
            np,
            id,
            k,
            path.binds_path_value(),
            node_rung,
        ) {
            continue;
        }
        // The pivot is never the path's completion unless the path has no
        // hop: the backward walk and the forward resume follow it.
        if !conjuncts_hold_at(graph, &row2, &ready, params, completion)? {
            continue;
        }
        // The walk phase, through the one wrapper — inclusive of its nested phases.
        crate::ctx::phase_walk(|| {
            walk_from_pivot(pm, WalkPivot { idx: k, id }, row2, used.clone(), sink)
        })?;
        if sink.halted() {
            break;
        }
    }
    Ok(())
}

/// The walk's start selection, orchestrated in one place — the
/// eligibility gates, the bound pivot, its estimate gate, and the
/// cheapest-start fallback — beside the two selections it drives
/// ([`bound_pivot`], [`cheapest_start`]). `None` is the index-0
/// forward walk. The inputs arrive exploded — graph, path, params,
/// the residual conjuncts, the two seek facts — because the selection
/// runs before the walk's `PathMatch` exists: the binding-schema
/// ladder the context carries is built from the selection's result, so
/// the selection cannot read it.
///
/// The gates, spelled once for both selections: the LABS-161 first-rel
/// seek anchors node 0's walk specifically (both of its shapes travel as
/// one [`RelSeek`] — the anchored start node and the forced first hop),
/// so both mechanisms stand down in its presence; a shortest-path
/// function's uniqueness semantics are the GPM machinery's; and a
/// pattern whose element predicates reference a peer element's variable
/// is not element-wise self-contained ([`pattern_self_contained`]) —
/// both alternative starts evaluate in a different order than the
/// forward walk's left-to-right binding. `RepeatableElements` and GPM
/// paths never reach `match_resolved_path`: `match_one_path` and
/// `exists_probe`'s `plain_match` route them away before this point.
pub(crate) fn choose_start(
    graph: &ExecGraph<'_>,
    path: &PathPattern,
    row: &Row,
    params: &BTreeMap<String, Value>,
    conjuncts: &[Expr],
    seek: &RelSeek,
    plans: Option<&WalkPlans>,
) -> Option<Selection> {
    #[cfg(test)]
    if pivot_disabled() {
        return None;
    }
    // ADR-0350: the first-rel seek anchors node 0's walk specifically, so
    // BOTH start-selection mechanisms — the bound pivot and the ADR-0351
    // cheapest start — stand down in its presence and keep index-0 start.
    // `Gone` returned at the caller, so any non-`Decline` seek is the whole
    // stand-down condition.
    if !matches!(seek, RelSeek::Decline) || path.is_shortest_path_function {
        return None;
    }
    if let Some(plans) = plans {
        return match plans.start_plan(graph, path, params, conjuncts, row) {
            StartPlan::Dynamic => {
                let stats = crate::exec::graph_stats::GraphStats::with_row(graph, row, params);
                let bound = row_bound(row);
                select_start(path, row, &stats, &bound, conjuncts)
            }
            plan => resolve_start_plan(plan, path, row),
        };
    }
    // The order-safety gate is k-independent and decided once, as an early
    // return before any estimate runs. A non-self-contained pattern takes no
    // alternative start at all.
    if !pattern_self_contained(path, row) {
        return None;
    }
    let stats = crate::exec::graph_stats::GraphStats::with_row(graph, row, params);
    let bound = row_bound(row);
    select_start(path, row, &stats, &bound, conjuncts)
}

/// Compute the schema-level [`StartPlan`] for `path` under `row`'s entry
/// schema (called on a [`WalkPlans::start_plan`] cache miss).
pub(super) fn plan_start(
    graph: &ExecGraph<'_>,
    path: &PathPattern,
    params: &BTreeMap<String, Value>,
    conjuncts: &[Expr],
    row: &Row,
) -> StartPlan {
    if !pattern_self_contained(path, row) {
        StartPlan::IndexZero
    } else if has_row_dependent_node_predicate(path, conjuncts, row) {
        StartPlan::Dynamic
    } else {
        let stats = crate::exec::graph_stats::GraphStats::new(graph.base(), params);
        let bound = row_bound(row);
        select_start_plan(path, &stats, &bound, conjuncts)
    }
}

/// Resolve a schema-level [`StartPlan`] against `row`'s concrete bindings.
fn resolve_start_plan(plan: StartPlan, path: &PathPattern, row: &Row) -> Option<Selection> {
    match plan {
        StartPlan::IndexZero | StartPlan::Dynamic => None,
        StartPlan::BoundPivot(k) => Some(match bound_node(&path.nodes[k], row) {
            Some(id) => Selection::Pivot((k, id)),
            None => Selection::Cheapest(k),
        }),
        StartPlan::Cheapest(k) => Some(Selection::Cheapest(k)),
    }
}

/// Schema-level start-selection ranker shared by [`select_start`] and
/// [`plan_start`]: scores element 0 and every eligible element `k >= 1` and
/// returns the winning [`StartPlan`].
fn select_start_plan(
    path: &PathPattern,
    stats: &crate::exec::graph_stats::GraphStats<'_>,
    bound: relate_planner::Bound<'_>,
    conjuncts: &[Expr],
) -> StartPlan {
    // Element 0's price derives once, here, for the beats-element-0 gate
    // of the bound pivot and the cheapest arm alike.
    let est0 = element_estimate(stats, path, bound, conjuncts.iter(), 0);
    let Some((k, _)) = (1..path.nodes.len())
        .filter(|&k| prefix_plain(path, k))
        .map(|k| (k, element_estimate(stats, path, bound, conjuncts.iter(), k)))
        // Strictly fewer rows than element 0: the basis only orders
        // candidates priced alike (R1), it never admits a dearer one.
        .filter(|&(_, est)| est.rows < est0.rows)
        .min_by_key(|&(k, est)| (est.key(), k))
    else {
        return StartPlan::IndexZero;
    };
    if path.nodes[k]
        .variable
        .as_ref()
        .is_some_and(|v| v.with_str(bound))
    {
        StartPlan::BoundPivot(k)
    } else {
        // When opt-in budgeted sampling is enabled (ADR-0889), do not let the
        // static first-hop estimate un-flip the planner's sampled orientation
        // to the opposite endpoint.
        if k + 1 == path.nodes.len() {
            let budget = relate_core::resolve_plan_sample_budget();
            if budget > 0 {
                let refs: Vec<&Expr> = conjuncts.iter().collect();
                if let (Some(fwd), Some(rev)) = (
                    relate_planner::PatternStats::sample_walk_work(
                        stats, path, false, &refs, budget,
                    ),
                    relate_planner::PatternStats::sample_walk_work(
                        stats, path, true, &refs, budget,
                    ),
                ) {
                    if fwd <= rev {
                        return StartPlan::IndexZero;
                    }
                }
            }
        }
        StartPlan::Cheapest(k)
    }
}

/// Whether any eligible unbound node in `path` has a predicate whose price
/// depends on a variable already bound in `row`: on a labeled node an inline
/// property map, inline `WHERE`, or clause `WHERE` property predicate (a
/// row-derived index seek), on any node a clause `WHERE` identity comparison
/// (a row-derived id lookup, which needs no label).
fn has_row_dependent_node_predicate(path: &PathPattern, conjuncts: &[Expr], row: &Row) -> bool {
    if row.is_empty() {
        return false;
    }
    let entry_bound = row_bound(row);
    let mut refs: HashSet<String> = HashSet::new();
    for (k, np) in path.nodes.iter().enumerate() {
        if k > 0 && !prefix_plain(path, k) {
            continue;
        }
        let labeled = !np.labels.is_empty();
        if np
            .variable
            .as_ref()
            .is_some_and(|v| v.with_str(&entry_bound))
        {
            continue;
        }
        for expr in [np.properties.as_ref(), np.where_clause.as_ref()]
            .into_iter()
            .flatten()
            .filter(|_| labeled)
        {
            refs.clear();
            crate::eval::expr_vars(expr, &mut refs);
            if refs.iter().any(|v| entry_bound(v)) {
                return true;
            }
        }
        if let Some(var) = np.variable.as_ref() {
            for expr in conjuncts {
                let prices = (labeled && conjunct_prices_var_property(expr, var))
                    || relate_ir::identity_comparison(expr, var).is_some();
                if !prices {
                    continue;
                }
                refs.clear();
                crate::eval::expr_vars(expr, &mut refs);
                if refs.iter().any(|v| entry_bound(v)) {
                    return true;
                }
            }
        }
    }
    false
}

fn is_var_property(expr: &Expr, var: &relate_names::SmallName) -> bool {
    matches!(
        expr,
        Expr::Property { expr: inner, .. }
            if matches!(inner.as_ref(), Expr::Variable(v) if v == var)
    )
}

fn conjunct_prices_var_property(expr: &Expr, var: &relate_names::SmallName) -> bool {
    matches!(
        expr,
        Expr::Binary { left, right, .. }
            if is_var_property(left, var) || is_var_property(right, var)
    )
}

/// The one start-selection ranker (ADR-0351/LABS-351, ADR-0350): every
/// eligible element — the prefix `rels[..k]` plain ([`prefix_plain`]),
/// named or anonymous — is scored by the planner's one canonical endpoint
/// ladder ([`relate_planner::endpoint_estimate`] over [`GraphStats`]): a
/// bound variable is 1, then the best measured index signal (RANGE
/// equality hits, the RANGE comparison window of ADR-0486, TEXT CONTAINS
/// candidates, label rows), then the unmeasured rank sentinels, all on one
/// scale. The minimum by `(estimate, k)` wins when it strictly beats
/// element 0's `est0`; a row-bound winner is the bound pivot (its
/// estimate is exactly one candidate under the bound view, ADR-0350's
/// rewind-free start, after its first hop's degree scaling — LABS-351,
/// q30), any other winner is the cheapest start. The start element needs no
/// variable: the backward walker carries the chosen node ([`WalkPivot`])
/// to the suffix hand-off, which resumes from that node instead of
/// re-enumerating the element. The compound inputs
/// — stats, the bound view, the residual conjuncts — arrive derived once
/// per row from [`choose_start`]; element 0's price (`est0`) derives here,
/// once. `None` keeps today's
/// index-0 start: index 0 is already (or ties as) cheapest, or every
/// alternative element's prefix is variable-length or quantified (the
/// backward walker is single-hop only).
fn select_start(
    path: &PathPattern,
    row: &Row,
    stats: &crate::exec::graph_stats::GraphStats<'_>,
    bound: relate_planner::Bound<'_>,
    conjuncts: &[Expr],
) -> Option<Selection> {
    resolve_start_plan(select_start_plan(path, stats, bound, conjuncts), path, row)
}

/// The prefix `rels[..k]` is plain — every hop single, no variable-length
/// and no quantified path — so the backward walker can walk it (LABS-351,
/// stellar F-1-4): the one eligibility fact [`select_start`] consults.
fn prefix_plain(path: &PathPattern, k: usize) -> bool {
    path.rels[..k]
        .iter()
        .all(|rp| rp.quantification.is_plain_single())
}

/// The backward walk's evaluation-order gate (the stellar High finding on
/// #346): the forward walk binds the pattern's elements left to right, so
/// an element's predicate may legally reference another element's
/// variable and see it bound. Both pivots bind in a different order — the
/// bound-node pivot walks the prefix right to left, and the cheapest
/// start evaluates its start element before anything else binds — so the
/// same reference can see an unbound (null) or differently-bound variable
/// and silently change the result. Both pivots are therefore only taken
/// when the pattern is **element-wise self-contained**: no element's
/// predicates reference another element's variable. A variable the
/// incoming row already binds (an outer pattern's binding) is safe in
/// every order.
/// `pub(super)` for the pivot tests' direct, planner-independent unit
/// coverage of the gate.
pub(super) fn pattern_self_contained(path: &PathPattern, row: &Row) -> bool {
    // The pattern's own names render once here (per-pattern setup); the
    // cross-reference probe below stays in the String domain of the
    // expr_vars sink and borrows these.
    let node_vars: Vec<Option<String>> = path
        .nodes
        .iter()
        .map(|n| n.variable.as_ref().map(|v| v.to_string()))
        .collect();
    let rel_vars: Vec<Option<String>> = path
        .rels
        .iter()
        .map(|rp| rp.variable.as_ref().map(|v| v.to_string()))
        .collect();
    let own_names: HashSet<&str> = node_vars
        .iter()
        .chain(&rel_vars)
        .filter_map(|v| v.as_deref())
        .collect();
    let entry_bound = row_bound(row);
    // One scratch set reused (cleared) across every element.
    let mut refs: HashSet<String> = HashSet::new();
    // The one element-level gate, shared by every node and rel: does any
    // predicate of the element (`properties`, `WHERE`, the label/type
    // expression) reference a peer element's variable the entry row does
    // not already bind? `own` is the element's own variable, which may
    // reference itself freely.
    let mut cross_references = |properties: Option<&Expr>,
                                where_clause: Option<&Expr>,
                                names: Option<&relate_ir::LabelExpr>,
                                own: Option<&str>|
     -> bool {
        refs.clear();
        for e in [properties, where_clause].into_iter().flatten() {
            crate::eval::expr_vars(e, &mut refs);
        }
        if let Some(le) = names {
            crate::eval::label_expr_vars(le, &mut refs);
        }
        refs.iter()
            .any(|v| Some(v.as_str()) != own && own_names.contains(v.as_str()) && !entry_bound(v))
    };
    let nodes_ok = path.nodes.iter().zip(&node_vars).all(|(np, own)| {
        !cross_references(
            np.properties.as_ref(),
            np.where_clause.as_ref(),
            np.label_expr.as_ref(),
            own.as_deref(),
        )
    });
    nodes_ok
        && path.rels.iter().zip(&rel_vars).all(|(rp, own)| {
            !cross_references(
                rp.properties.as_ref(),
                rp.where_clause.as_ref(),
                rp.type_expr.as_ref(),
                own.as_deref(),
            )
        })
}

/// The element a backward walk started from and the node chosen for it,
/// carried through the prefix so the suffix resumes from exactly that node.
#[derive(Clone, Copy)]
pub(super) struct WalkPivot {
    pub(super) idx: usize,
    pub(super) id: NodeId,
}

/// Walk the whole path from a chosen pivot (its binding, if it has a name,
/// already in `row`): the prefix backward, then the suffix forward.
pub(super) fn walk_from_pivot(
    pm: &PathMatch<'_, '_>,
    pivot: WalkPivot,
    row: Row,
    used: UsedRels,
    sink: &mut dyn BindingSink,
) -> Result<()> {
    match_backward(pm, pivot.idx, pivot, pivot.id, row, used, sink)
}

/// ADR-0350: the backward walker for a pivot's prefix. From the bound node
/// at `idx` (its binding already in `row`, id `from`), traverse
/// `path.rels[idx - 1]` one single-hop rel at a time with the direction
/// flipped, binding the rel and the reached node under their **original**
/// indices so `bind_named_path` and the `__node0`/`__trail{i}` keys stay
/// correct (that is why this walker exists instead of a reversed pattern).
/// At `idx - 1 == 0` the prefix is complete and the suffix forward walk
/// (`match_node` at the pivot, forced onto the pivot's node, so an
/// anonymous pivot resumes like a named one) finishes the path, `bind_named_path` firing exactly
/// once with the original indices. The far-node prefilter still applies:
/// [`admit_far_node_at`] arms node `idx - 1` with the flipped direction's
/// frontier, exactly as `expand_rel` arms the forward destination.
fn match_backward(
    pm: &PathMatch<'_, '_>,
    idx: usize,
    pivot: WalkPivot,
    from: NodeId,
    row: Row,
    used: UsedRels,
    sink: &mut dyn BindingSink,
) -> Result<()> {
    let PathMatch { graph, path, .. } = *pm;
    let rp = &path.rels[idx - 1];
    // The pivot guarantees a single-hop prefix rel; admit_candidate's checks
    // below are the forward walk's, spelled once, walked the other way —
    // the flipped direction travels as a value, so the rel pattern itself
    // is never cloned per step.
    let back = rp.direction.flip();
    // A backward bind never completes the path: the forward resume from
    // the pivot binds the rest. Derived once for this activation, read by
    // every candidate's scan gate below.
    let completion = pm.residual.completion_at(false);
    if !admit_far_node_at(pm, idx - 1, idx - 1, back, from) {
        return Ok(());
    }
    match crate::pattern_walk::binding(&path.nodes[idx - 1], &row) {
        crate::pattern_walk::Binding::Mismatch => return Ok(()),
        crate::pattern_walk::Binding::Bound(target) => {
            let np = &path.nodes[idx - 1];
            let gate = pm.spec.gate_spec(np, &row);
            if !predicate_spec::candidate_ok(graph, gate, target, completion)? {
                return Ok(());
            }
            return super::expand_into::expand_into_hop(
                pm,
                idx - 1,
                from,
                target,
                back,
                row,
                used,
                &mut |row2, used2| {
                    backward_continue(pm, idx, pivot, target, row2, used2, sink)?;
                    Ok(sink.halted())
                },
            );
        }
        crate::pattern_walk::Binding::Unbound(_) | crate::pattern_walk::Binding::Anonymous => {}
    }
    graph.try_for_each_neighbor_resolved(from, back, &pm.rel_filters[idx - 1].types, |rid| {
        backward_candidate(
            pm, idx, pivot, rp, back, from, completion, &row, &used, rid, sink,
        )
    })
}

/// One candidate backward hop — the per-candidate step of
/// [`match_backward`], mirroring `walk_candidate` for a single-hop rel: the
/// tick/halt prelude, the hop admission ([`admit_candidate`]) with the
/// direction flipped, then the rel commit ([`crate::pattern_walk::commit_trail`],
/// pre-bound reconciliation included), the node binding under the
/// original index (an existing non-matching binding fails this
/// candidate), `node_ok` + `residual_ok`, and the recursion toward
/// index 0.
#[allow(clippy::too_many_arguments)]
fn backward_candidate(
    pm: &PathMatch<'_, '_>,
    idx: usize,
    pivot: WalkPivot,
    rp: &RelPattern,
    traverse: Direction,
    from: NodeId,
    completion: Completion,
    row: &Row,
    used: &UsedRels,
    rid: RelId,
    sink: &mut dyn BindingSink,
) -> Result<()> {
    let PathMatch {
        graph,
        path,
        params,
        ..
    } = *pm;
    graph.cancel_tick()?;
    if sink.halted() {
        return Ok(());
    }
    let Some(prev) = admit_candidate(
        graph,
        row,
        params,
        RelHop {
            pattern: rp,
            filter: &pm.rel_filters[idx - 1],
        },
        idx - 1,
        traverse,
        used,
        &[],
        from,
        rid,
        pm.tallies,
    )?
    else {
        return Ok(());
    };
    let np = &path.nodes[idx - 1];
    let gate = pm.spec.gate_spec(np, row);
    if !predicate_spec::candidate_ok(graph, gate, prev, completion)? {
        return Ok(());
    }
    let rel_idx = idx - 1;
    let rel_rung = &pm.ladder.rel[rel_idx];
    let mut row2 = row.clone();
    let mut used2 = used.clone();
    if !commit_trail(
        &mut row2,
        &mut used2,
        &path.rels[rel_idx],
        std::slice::from_ref(&rid),
        graph,
        rel_idx,
        path.binds_path_value(),
        rel_rung,
    ) {
        return Ok(());
    }
    backward_continue(pm, idx, pivot, prev, row2, used2, sink)
}

fn backward_continue(
    pm: &PathMatch<'_, '_>,
    idx: usize,
    pivot: WalkPivot,
    prev: NodeId,
    mut row2: Row,
    used2: UsedRels,
    sink: &mut dyn BindingSink,
) -> Result<()> {
    let PathMatch {
        graph,
        path,
        params,
        residual,
        ..
    } = *pm;
    let np = &path.nodes[idx - 1];
    let gate = pm.spec.gate_spec(np, &row2);
    #[cfg(test)]
    PIVOT_BACKWARD_HOPS.with(|count| count.set(count.get() + 1));
    let rel_idx = idx - 1;
    let node_rung = &pm.ladder.node[rel_idx];
    if !predicate_spec::admit(graph, gate, prev, np, &row2, params)? {
        return Ok(());
    }
    if !bind_pattern_node(
        graph,
        &mut row2,
        np,
        prev,
        rel_idx,
        path.binds_path_value(),
        node_rung,
    ) {
        return Ok(());
    }
    // A backward bind never completes the path (the residual narrowed to a
    // non-final bind, as every backward site reads it): the forward resume
    // from the pivot binds the rest, and `match_node`'s last bind decides.
    if !residual_ok_skipping(
        graph,
        &row2,
        params,
        &residual.for_pattern(false),
        pm.spec.settled_conjuncts(),
    )? {
        return Ok(());
    }
    if rel_idx == 0 {
        match_node(
            pm,
            pivot.idx,
            row2,
            used2,
            Some(pivot.id),
            pivot.idx as u32,
            sink,
        )
    } else {
        match_backward(pm, rel_idx, pivot, prev, row2, used2, sink)
    }
}
