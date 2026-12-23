//! Shared 0-hop candidate-scan kit used by the 0-hop aggregate folds
//! (`morsel_agg_zero_hop`, `morsel_agg_zero_hop_grouped`, and
//! `morsel_agg_zero_hop_cartesian`).

use std::collections::{BTreeMap, HashSet};

use relate_core::{NodeId, Result};
use relate_ir::{Expr, NodePattern, PathPattern};
use relate_names::SmallName;

use crate::ctx::ExecCtx;
use crate::eval::bytecode::BATCH_ROWS;
use crate::eval::{expr_vars, where_clause_holds};
use crate::overlay::ExecGraph;
use crate::pattern_walk::{
    bind_node_stub, binding, node_candidate_stream, Binding, CandidateStream,
};
use crate::row::Row;

use super::agg_fold::{finish_folded_rows, FoldOutput, FoldedReturn};
use super::candidates::node_ok;
use super::kernels::program::{compile_node_in_scope, NodeTarget};
use super::morsel_node_filter::PreparedNodeFilter;
use super::parallel::{self, BatchSource};
use super::parallel_budget::{self, ParallelBudget};
use super::pushdown::conjuncts_hold;
use crate::exec::catalog::count_value;

/// Resolve a 0-hop node pattern's unbound variable name against `entering`:
/// `Some(Some(var))` for an unbound named node, `Some(None)` for an anonymous
/// node, and `None` when the variable is already bound or mismatched.
pub(super) fn optional_pattern_binding<'a>(
    np: &'a NodePattern,
    entering: &Row,
) -> Option<Option<&'a SmallName>> {
    match binding(np, entering) {
        Binding::Unbound(var) => Some(Some(var)),
        Binding::Anonymous => Some(None),
        Binding::Bound(_) | Binding::Mismatch => None,
    }
}

/// Emit a single-row 0-hop count projection and record kernel engagement in
/// test builds.
pub(super) fn finish_zero_hop_count(
    graph: &ExecGraph<'_>,
    output: &FoldOutput<'_>,
    count: u64,
) -> Result<FoldedReturn> {
    #[cfg(test)]
    super::kernels::kernel_engaged();
    let val = count_value(count);
    let mut row = Row::new();
    for (idx, item) in output.items.iter().enumerate() {
        row.insert(item.output_name(idx), val.clone());
    }
    // The tally is the rows the head `MATCH` matched: PROFILE reports it as
    // the seek's `Rows`, not the one folded row.
    Ok(finish_folded_rows(graph, output, vec![row])?.matched(count))
}

/// Owned variable name string when a 0-hop node is named.
fn var_name(var_opt: Option<&SmallName>) -> Option<String> {
    var_opt.map(ToString::to_string)
}

/// Admitted single-node 0-hop pattern shape (no selector, no path `WHERE`,
/// relationship-free, unbound or anonymous node).
pub(super) struct ZeroHopShape<'a> {
    pub(super) np: &'a NodePattern,
    pub(super) var_opt: Option<&'a SmallName>,
}

impl<'a> ZeroHopShape<'a> {
    /// Admit a single `PathPattern` as a [`ZeroHopShape`] against `entering`.
    pub(super) fn admit(entering: &Row, path: &'a PathPattern) -> Option<Self> {
        if path.selector.is_some() || path.where_clause.is_some() {
            return None;
        }
        let ([np], true) = (&path.nodes[..], path.rels.is_empty()) else {
            return None;
        };
        let var_opt = optional_pattern_binding(np, entering)?;
        Some(Self { np, var_opt })
    }

    /// Owned variable name string when this 0-hop node is named.
    pub(super) fn var_name(&self) -> Option<String> {
        var_name(self.var_opt)
    }
}

/// An admitted [`ZeroHopShape`] paired with the single entering row threaded
/// through the parallel 0-hop folds.
pub(super) struct ZeroHopMatch<'a> {
    pub(super) entering: &'a Row,
    pub(super) shape: ZeroHopShape<'a>,
}

/// Prepared parallel 0-hop stream, compiled scan, and thread budget.
pub(super) struct ParallelZeroHop<'a> {
    pub(super) stream: CandidateStream,
    pub(super) scan: ZeroHopScan<'a>,
    pub(super) budget: ParallelBudget,
}

impl<'a> ZeroHopMatch<'a> {
    /// Admit a single-row 0-hop `MATCH` for the parallel folds.
    pub(super) fn admit(rows: &'a [Row], path: &'a PathPattern) -> Option<Self> {
        let [entering] = rows else {
            return None;
        };
        let shape = ZeroHopShape::admit(entering, path)?;
        Some(Self { entering, shape })
    }

    /// Check stand-down, parallel snapshot eligibility, MS-BFS deferral, and
    /// parallel budget, build the candidate stream, and compile [`ZeroHopScan`].
    /// Returns `Ok(None)` when the query should decline to a serial or
    /// specialized path.
    pub(super) fn prepare_parallel(
        self,
        ctx: ExecCtx<'_>,
        conjuncts: &'a [Expr],
        output: &FoldOutput<'_>,
    ) -> Result<Option<ParallelZeroHop<'a>>> {
        if super::kernels::kernels_stood_down(ctx.graph.base())
            || !parallel::can_run_parallel(ctx.graph)
        {
            return Ok(None);
        }
        if super::frontier::ms_bfs::has_batch_exists_conjunct(ctx, conjuncts, self.shape.var_opt) {
            return Ok(None);
        }
        let has_subquery = conjuncts.iter().any(|e| e.any(&mut Expr::reads_graph))
            || self
                .shape
                .np
                .where_clause
                .as_ref()
                .is_some_and(|e| e.any(&mut Expr::reads_graph))
            || output
                .items
                .iter()
                .any(|item| item.expr.any(&mut Expr::reads_graph));
        let configured = ctx.graph.query_threads();
        let est_nodes = usize::try_from(parallel_budget::seed_node_count(
            ctx.graph.base(),
            self.shape.np,
        ))
        .unwrap_or(usize::MAX);
        if parallel_budget::zero_hop_filter_budget(est_nodes, has_subquery)
            .decide(est_nodes, configured)
            .is_none()
        {
            return Ok(None);
        }
        let stream = node_candidate_stream(
            ctx.graph,
            self.shape.np,
            self.entering,
            ctx.params,
            conjuncts,
        )?;
        let n_starts = parallel_budget::stream_estimated_len(&stream, ctx.graph);
        let budget = parallel_budget::zero_hop_filter_budget(n_starts, has_subquery);
        let scan =
            ZeroHopScan::compile(self.shape.np, self.shape.var_opt, self.entering, conjuncts);
        Ok(Some(ParallelZeroHop {
            stream,
            scan,
            budget,
        }))
    }
}

/// Immutable description of a 0-hop node scan plus its optional compiled
/// [`NodeTarget`]. Built once per fold and shared across parallel workers so
/// callers never re-thread the scan inputs or re-compile the target.
pub(super) struct ZeroHopScan<'a> {
    np: &'a NodePattern,
    var_name: Option<String>,
    entering: &'a Row,
    conjuncts: &'a [Expr],
    compiled_target: Option<NodeTarget<'a>>,
}

impl<'a> ZeroHopScan<'a> {
    /// Bundle a 0-hop node pattern, its optional unbound variable, entering
    /// row, and single-node `WHERE` conjuncts, compiling a `NodeTarget` for
    /// `NodeBytecode` batch filtering (ADR-0720) when eligible.
    pub(super) fn compile(
        np: &'a NodePattern,
        var: Option<&SmallName>,
        entering: &'a Row,
        conjuncts: &'a [Expr],
    ) -> Self {
        // With no scope constants a conjunct bound reading an entering-row
        // variable cannot compile, so a non-empty entering row keeps the
        // general per-node fallback.
        let compiled_target = if entering.is_empty() {
            try_compile_zero_hop_target(np, conjuncts, var, crate::eval::ValueScope::none())
        } else {
            None
        };
        Self {
            np,
            var_name: var_name(var),
            entering,
            conjuncts,
            compiled_target,
        }
    }

    /// The scoped twin of [`Self::compile`]: the target compiles against
    /// `scope` even with a non-empty entering row. The caller owns the
    /// proof that every conjunct's bound is scope-invariant under it (the
    /// filter-first vector scan's eligibility rule: row-invariant
    /// right-hand sides only); a conjunct the proof does not cover compiles
    /// no bytecode and keeps the general per-node fallback, which evaluates
    /// against the entering row.
    pub(super) fn compile_in_scope(
        np: &'a NodePattern,
        var: Option<&SmallName>,
        entering: &'a Row,
        conjuncts: &'a [Expr],
        scope: crate::eval::ValueScope<'_>,
    ) -> Self {
        let compiled_target = try_compile_zero_hop_target(np, conjuncts, var, scope);
        Self {
            np,
            var_name: var_name(var),
            entering,
            conjuncts,
            compiled_target,
        }
    }

    pub(super) fn var_name(&self) -> Option<&str> {
        self.var_name.as_deref()
    }

    /// Prepare a per-worker [`ZeroHopFilter`] against `ctx`.
    pub(super) fn prepare(&self, ctx: ExecCtx<'_>) -> Result<ZeroHopFilter<'_>> {
        match self.compiled_target.as_ref() {
            Some(target) => Ok(ZeroHopFilter::Compiled(PreparedNodeFilter::prepare(
                ctx, target,
            )?)),
            None => Ok(ZeroHopFilter::Predicates(self)),
        }
    }

    /// Stream every non-empty surviving batch from `source` through this scan's
    /// prepared filter into `on_batch`.
    pub(super) fn for_each_surviving_batch(
        &self,
        ctx: ExecCtx<'_>,
        source: BatchSource<'_>,
        mut on_batch: impl FnMut(&[NodeId]) -> Result<()>,
    ) -> Result<()> {
        let mut filter = self.prepare(ctx)?;
        let mut surviving = Vec::with_capacity(BATCH_ROWS);
        source.for_each_batch(ctx.graph, |batch| {
            let count = filter.select_into(ctx, batch, &mut surviving)?;
            if count > 0 {
                on_batch(&surviving)?;
            }
            Ok(())
        })
    }
}

/// Prepared 0-hop candidate-batch filter: either a compiled `NodeBytecode`
/// filter or the general per-node `node_ok` + canonical `WHERE` fallback.
pub(super) enum ZeroHopFilter<'a> {
    Compiled(PreparedNodeFilter<'a>),
    Predicates(&'a ZeroHopScan<'a>),
}

impl ZeroHopFilter<'_> {
    /// Invoke `on_survive` for every node in `batch` admitted by this filter.
    pub(super) fn for_each_survivor(
        &mut self,
        ctx: ExecCtx<'_>,
        batch: &[NodeId],
        mut on_survive: impl FnMut(NodeId),
    ) -> Result<()> {
        match self {
            Self::Compiled(filter) => filter.for_each_survivor(ctx, batch, on_survive),
            Self::Predicates(scan) => {
                let graph = ctx.graph;
                let params = ctx.params;
                let mut local_row = scan.entering.clone();
                for &id in batch {
                    graph.cancel_tick()?;
                    if !node_ok(graph, id, scan.np, scan.entering, params)? {
                        continue;
                    }
                    if let Some(name) = scan.var_name.as_deref() {
                        local_row.insert(name.to_owned(), bind_node_stub(graph, id));
                    }
                    let ok = where_clause_holds(
                        graph,
                        &local_row,
                        scan.np.where_clause.as_ref(),
                        params,
                    )? && conjuncts_hold(graph, &local_row, scan.conjuncts, params)?;
                    if ok {
                        on_survive(id);
                    }
                }
                Ok(())
            }
        }
    }

    /// Collect surviving `NodeId`s for `batch` into `surviving` and return the
    /// survivor count.
    pub(super) fn select_into(
        &mut self,
        ctx: ExecCtx<'_>,
        batch: &[NodeId],
        surviving: &mut Vec<NodeId>,
    ) -> Result<usize> {
        surviving.clear();
        self.for_each_survivor(ctx, batch, |id| surviving.push(id))?;
        Ok(surviving.len())
    }
}

fn try_compile_zero_hop_target<'a>(
    np: &'a NodePattern,
    conjuncts: &'a [Expr],
    var: Option<&SmallName>,
    scope: crate::eval::ValueScope<'_>,
) -> Option<NodeTarget<'a>> {
    let mut grouped: BTreeMap<SmallName, Vec<&Expr>> = BTreeMap::new();
    let mut vars = HashSet::new();
    for conj in conjuncts {
        vars.clear();
        expr_vars(conj, &mut vars);
        // Load-bearing inside the loop: anonymous patterns with no conjuncts
        // (`MATCH (:A)`) still compile a label-only target, whereas an
        // anonymous pattern with a WHERE conjunct declines.
        let v = var?;
        if vars.len() != 1 || !v.with_str(|vs| vars.iter().all(|name| name == vs)) {
            return None;
        }
        grouped.entry(v.clone()).or_default().push(conj);
    }
    compile_node_in_scope(np, &grouped, scope)
}
