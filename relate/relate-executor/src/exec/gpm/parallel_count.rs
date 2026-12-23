//! Parallel seed-partitioned GPM pure-count fold (ADR-0791).
//!
//! Answers ungrouped pure-count projections (`count(*)` / `count(node_var)`)
//! over a single selector-free GPM pattern (such as unbounded VLP
//! `MATCH (c:Comment)-[:R*]->(a:Comment) WHERE ... RETURN count(*)`) by
//! partitioning start-node [`GpmState`] chunks across read-only MVCC workers
//! via [`crate::exec::parallel::run_chunks_parallel`], folding each worker's
//! complete states directly into a local `u128` counter with zero intermediate
//! row accumulation (ADR-0555).

use std::cell::Cell;
use std::collections::BTreeMap;

use relate_core::tokens::CHARGE_QUANTUM_BYTES;
use relate_core::{Error, Result, Value};
use relate_ir::{Expr, MatchMode, NodePattern, PathPattern, PatternElement};
use relate_names::SmallName;

use crate::ctx::ExecCtx;
use crate::eval::predicate_holds;
use crate::exec::agg_fold::{finish_folded_rows, FoldOutput, FoldedReturn};
use crate::exec::catalog::count_value;
use crate::exec::parallel;
use crate::exec::parallel_budget;
use crate::exec::pushdown::{flatten_and_owned, match_scope, Residual};
use crate::exec::shortcut_common::is_node_count;
use crate::overlay::ExecGraph;
use crate::row::Row;
use crate::UsedSet;

use super::{
    complete_state, gpm_start_nodes, reject_static_common_end_nodes, GpmFilters, GpmState,
    WalkMachine, WalkState,
};

fn guaranteed_node_vars(path: &PathPattern) -> Vec<&SmallName> {
    path.elements
        .iter()
        .filter_map(|elem| match elem {
            PatternElement::Node(np) => np.variable.as_ref(),
            _ => None,
        })
        .collect()
}

fn all_items_pure_count(output: &FoldOutput<'_>, path: &PathPattern) -> bool {
    let bound_nodes = guaranteed_node_vars(path);
    output.items.iter().all(|item| {
        matches!(item.expr, Expr::CountStar)
            || bound_nodes.iter().any(|var| is_node_count(&item.expr, var))
    })
}

fn finish_gpm_count(
    graph: &ExecGraph<'_>,
    output: &FoldOutput<'_>,
    total: u128,
) -> Result<FoldedReturn> {
    let total_u64 = u64::try_from(total).map_err(|_| Error::execution("count overflow"))?;
    let val = count_value(total_u64);
    let mut row = Row::new();
    for (idx, item) in output.items.iter().enumerate() {
        row.insert(item.output_name(idx), val.clone());
    }
    // The counted walks are the rows the head `MATCH` matched (#1580).
    Ok(finish_folded_rows(graph, output, vec![row])?.matched(total_u64))
}

/// Evaluate chunks of start [`GpmState`]s using a single worker-local
/// [`GpmFilters`] and [`WalkState`], tallying every complete state that passes
/// `complete_state` and every `MATCH`-level `WHERE` conjunct into a local `u128`
/// counter.
#[allow(clippy::too_many_arguments)]
fn count_gpm_seed_chunks(
    ctx: ExecCtx<'_>,
    path: &PathPattern,
    entering: &Row,
    match_mode: MatchMode,
    conjuncts: &[Expr],
    residual: &Residual<'_>,
    start: usize,
    run_chunks: impl FnOnce(&mut dyn FnMut(&[GpmState]) -> Result<()>) -> Result<()>,
) -> Result<u128> {
    let filters = GpmFilters::resolve(ctx.graph, path);
    let walk_state = WalkState::new(path, entering, match_mode, residual);
    let halt = Cell::new(false);
    let gctx = walk_state.gctx(ctx, &halt);
    let mut tally = 0u128;
    let mut sink = |mut state: GpmState| -> Result<()> {
        if !complete_state(&gctx, path, &mut state)? {
            return Ok(());
        }
        for conj in conjuncts {
            if !predicate_holds(ctx.graph, &state.row, conj, ctx.params)? {
                return Ok(());
            }
        }
        tally = tally
            .checked_add(1)
            .ok_or_else(|| Error::execution("count overflow"))?;
        Ok(())
    };
    crate::ctx::phase_walk(|| {
        let mut machine = WalkMachine::new(&gctx, &filters, &mut sink);
        run_chunks(&mut |chunk| {
            for state in chunk {
                ctx.graph.cancel_tick()?;
                machine.run(start, state.clone())?;
            }
            Ok(())
        })
    })?;
    Ok(tally)
}

/// Try to answer a single-pattern GPM ungrouped pure-count `MATCH` in parallel
/// by partitioning start-node [`GpmState`] chunks across read-only MVCC workers.
///
/// Declines (`Ok(None)`) when:
/// - parallel execution is unavailable (`query_threads <= 1`, pending writes,
///   nested worker, or `wasm32`),
/// - `rows` is not a single driving row,
/// - `patterns` is not a single selector-free non-shortest GPM pattern, or
/// - any projection item is not `count(*)` or `count(<top-level node var>)`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_fold_gpm_parallel_count(
    graph: &ExecGraph<'_>,
    rows: &[Row],
    patterns: &[PathPattern],
    where_clause: Option<&Expr>,
    match_mode: MatchMode,
    output: &FoldOutput<'_>,
    params: &BTreeMap<String, Value>,
) -> Result<Option<FoldedReturn>> {
    if !parallel::can_run_parallel(graph) {
        return Ok(None);
    }
    let [entering] = rows else {
        return Ok(None);
    };
    let [path] = patterns else {
        return Ok(None);
    };
    if !path.needs_gpm()
        || path.selector.is_some()
        || path.is_shortest_path_function
        || path.elements.is_empty()
    {
        return Ok(None);
    }
    if !all_items_pure_count(output, path) {
        return Ok(None);
    }

    let anonymous = NodePattern::anonymous();
    let (start, first) = match path.elements.first() {
        Some(PatternElement::Node(node)) => (1, node),
        _ => (0, &anonymous),
    };
    let configured = graph.query_threads();
    let est_seeds = usize::try_from(parallel_budget::seed_node_count(graph.base(), first))
        .unwrap_or(usize::MAX);
    if parallel_budget::gpm_seed_budget(est_seeds)
        .decide(est_seeds, configured)
        .is_none()
    {
        return Ok(None);
    }

    reject_static_common_end_nodes(path)?;
    let conjuncts = where_clause.map(flatten_and_owned).unwrap_or_default();
    let scope = match_scope(graph, entering, patterns);
    let residual = Residual::complete(&conjuncts, &scope);

    let states = gpm_start_nodes(
        graph,
        first,
        entering.clone(),
        UsedSet::default(),
        params,
        &residual,
        path.elements.len() <= start,
    )?;
    if states.is_empty() {
        return Ok(Some(finish_gpm_count(graph, output, 0)?));
    }

    let exec_ctx = ExecCtx::new(graph, params);
    let budget = parallel_budget::gpm_seed_budget(states.len());
    let total = if let Some(parallel_total) = parallel::run_chunks_parallel(
        exec_ctx,
        &states,
        budget,
        CHARGE_QUANTUM_BYTES,
        0u128,
        |worker_ctx, source| {
            count_gpm_seed_chunks(
                worker_ctx,
                path,
                entering,
                match_mode,
                &conjuncts,
                &residual,
                start,
                |on_chunk| source.for_each_chunk(worker_ctx.graph, on_chunk),
            )
        },
        |acc, part| {
            *acc = acc
                .checked_add(part)
                .ok_or_else(|| Error::execution("count overflow"))?;
            Ok(())
        },
    )? {
        parallel_total
    } else {
        count_gpm_seed_chunks(
            exec_ctx,
            path,
            entering,
            match_mode,
            &conjuncts,
            &residual,
            start,
            |on_chunk| on_chunk(&states),
        )?
    };

    Ok(Some(finish_gpm_count(graph, output, total)?))
}

#[cfg(test)]
mod tests {
    use crate::exec::parallel_budget::with_min_parallel_work_units;
    use crate::exec::test_support::{exec_autocommit, profiled, record_for};
    use crate::graph::Graph;

    /// The parallel GPM count reports the walks it counted as the head
    /// `MATCH`'s rows, not the one folded count row (#1580): a path graph of
    /// 300 nodes has 299 + 298 walks of one or two hops.
    #[test]
    fn the_parallel_walk_count_reports_the_matched_rows() {
        let g = Graph::default();
        exec_autocommit(&g, "UNWIND range(1, 300) AS i CREATE (:P {id: i})").unwrap();
        exec_autocommit(
            &g,
            "MATCH (a:P), (b:P) WHERE b.id = a.id + 1 CREATE (a)-[:F]->(b)",
        )
        .unwrap();
        for query in [
            "MATCH (a:P)-[:F*1..2]->(b:P) RETURN count(*) AS n",
            "MATCH (a:P)((x)-[:F]->(y)){1,2}(b:P) RETURN count(*) AS n",
        ] {
            let records = with_min_parallel_work_units(1, || {
                relate_core::with_query_threads(4, || profiled(&g, query))
            });
            assert_eq!(
                record_for(&records, 0).rows,
                Some(597),
                "the MATCH reports the walks it counted: {query}"
            );
            assert_eq!(record_for(&records, 1).rows, Some(1), "{query}");
        }
    }
}
