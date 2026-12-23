//! The EXISTS/COUNT/COLLECT expression-subquery evaluators (the eval
//! layer's `crate::exec::eval_*_query` entry points, re-exported there):
//! the nested statement context, the LABS-193 existence probes, and the
//! three subquery engines.

use std::collections::BTreeMap;

use relate_core::{Error, Result, Value};
use relate_error::{ErrorKind, COUNT_UNION_MIX_MESSAGE};
use relate_ir::{
    part_concluding_clause, stage_concluding_clauses, Clause, Expr, OuterRefs, Projection, Query,
};
use relate_names::SmallName;

use super::aggregate::EmptyKeylessAgg;
use super::dispatch::run_nested_clauses;
use super::exists_probe;
use super::scope::{nested_seed_row, BodySeed, ExecScope, Scope};
use super::seeded_body::execute_expression_body;
use super::subquery_one_hop::try_eval_one_hop_degree;
use super::QueryResult;
use crate::ctx::QueryCtx;
use crate::overlay::ExecGraph;
use crate::procedure_registry::call_is_write;
use crate::row::Row;

/// The prepared nested body the three expression-subquery engines run:
/// the borrowed query, the fresh statement context, the filtered seed row,
/// the inherited [`ExecScope`] (active VALUE definitions plus referenced
/// outer bindings), and the explicit [`EmptyKeylessAgg`] policy
/// ([`EmptyKeylessAgg::Drop`] when the outer row carried any non-value
/// binding). One named value, so each fact is named at the boundary
/// instead of positioned.
struct NestedBody<'a, 'q> {
    query: &'q Query,
    qctx: QueryCtx<'a>,
    seed: BodySeed,
    scope: ExecScope,
    empty_keyless_agg: EmptyKeylessAgg,
}

/// What [`NestedBody::fold`]'s caller reads off a part's rows.
#[derive(Clone, Copy)]
enum PartAnswer {
    /// Whether there are any (`EXISTS`): the part runs as written.
    Existence,
    /// How many there are (`COUNT`): a part concluding in a `MATCH` folds
    /// its rows into the count as they are matched ([`counted_match_part`]).
    Cardinality,
}

/// `clauses` with a `RETURN count(*)` appended when they conclude in a
/// `MATCH`, whose rows nothing else reads: the clause engine then folds the
/// matched rows into one integer instead of materializing them for the
/// caller to measure (ADR-0555). `None` for every other conclusion, whose
/// row answer [`NestedBody::fold`] decides, and for a hand-built `MATCH`
/// with no pattern: it passes its driving rows through, which the clause
/// engine's count of matched rows does not see.
fn counted_match_part(clauses: &[Clause]) -> Option<Vec<Clause>> {
    let Clause::Match { patterns, .. } = part_concluding_clause(clauses) else {
        return None;
    };
    if patterns.is_empty() {
        return None;
    }
    let mut counted = Vec::with_capacity(clauses.len() + 1);
    counted.extend_from_slice(clauses);
    counted.push(Clause::Return {
        distinct: false,
        group_by: None,
        items: vec![Projection {
            expr: Expr::CountStar,
            alias: None,
            source_text: None,
        }],
        order: Vec::new(),
        skip: None,
        limit: None,
    });
    Some(counted)
}

/// The integer a [`counted_match_part`] answered.
fn counted_rows(result: Option<QueryResult>) -> usize {
    result
        .and_then(|result| match result.rows.as_slice() {
            [row] => match row.as_slice() {
                [Value::Int(n)] => usize::try_from(*n).ok(),
                _ => None,
            },
            _ => None,
        })
        .expect("a keyless RETURN count(*) answers one row of one non-negative integer")
}

impl NestedBody<'_, '_> {
    /// The one nested-body fold both expression-subquery engines read,
    /// whichever shape the body is — the chain-vs-flat routing of
    /// REL8-2028 spelled once, here: a `NEXT` chain is one pipeline judged
    /// on its final stage's rows (the seeded statement engine's, never a
    /// per-part fold), a flat body answers one clause-engine pass per part
    /// (ADR-0395). The inherited scope — the VALUE definitions surrounding
    /// the expression — threads through every arm: the chain's statement
    /// engine reads it as its value scope, a flat part runs under it with
    /// the body's own VALUE definitions layered in. `step` sees one row count —
    /// a chain's final stage's, or one flat part's — and answers whether the
    /// body's answer is decided (EXISTS stops at the first non-empty count;
    /// COUNT sums them all); the fold returns whether `step` said done. The
    /// body-rows answer is decided on the flat arm, once: a part's
    /// concluding result counts as its rows — a `RETURN`'s, a catalog
    /// `SHOW`'s — except a part concluding in a void call, which counts the
    /// driving rows the call passed through (a lone void-call body its one
    /// unit row): the terminal call's empty unit result is the
    /// statement-boundary fact, never the body's rows. `answer` says what
    /// `step` reads off that count, so a part that is only counted never
    /// holds the rows it counts.
    fn fold(
        &self,
        graph: &ExecGraph<'_>,
        params: &BTreeMap<String, Value>,
        answer: PartAnswer,
        mut step: impl FnMut(usize) -> bool,
    ) -> Result<bool> {
        let query = self.query;
        if query.next.is_some() {
            let result = self.execute_expression(graph, params)?;
            return Ok(step(result.rows.len()));
        }
        let mut stage_scope = self.scope.clone();
        let mut stage_seed = self.seed.to_row();
        // The definitions' base is the driving seed — also the row the
        // ladder carries into (the one base/rows alias) — and the
        // evaluate-and-carry ladder is the scope-owned seam
        // [`ExecScope::enter_defs_over_seed`], its clone guard included.
        stage_scope.enter_defs_over_seed(
            graph,
            &query.value_defs,
            params,
            std::slice::from_mut(&mut stage_seed),
        )?;
        for part in &query.parts {
            let mut part_scope = stage_scope.clone();
            let mut part_seed = stage_seed.clone();
            part_scope.enter_defs_over_seed(
                graph,
                &part.value_defs,
                params,
                std::slice::from_mut(&mut part_seed),
            )?;
            let counted = match answer {
                PartAnswer::Cardinality => counted_match_part(&part.clauses),
                PartAnswer::Existence => None,
            };
            let (rows, last) = run_nested_clauses(
                graph,
                counted.as_deref().unwrap_or(&part.clauses),
                params,
                vec![part_seed],
                self.qctx,
                Scope::from(Some(&part_scope)),
                self.empty_keyless_agg,
            )?;
            let count = if counted.is_some() {
                counted_rows(last)
            } else if part_concluding_clause(&part.clauses).is_void_call() {
                rows.len()
            } else {
                last.as_ref()
                    .map(|result| result.rows.len())
                    .unwrap_or(rows.len())
            };
            if step(count) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Run the body through the seeded statement engine
    /// ([`execute_expression_body`]) under the inherited scope.
    fn execute_expression(
        &self,
        graph: &ExecGraph<'_>,
        params: &BTreeMap<String, Value>,
    ) -> Result<QueryResult> {
        execute_expression_body(
            graph,
            self.query,
            params,
            &self.seed,
            &self.scope,
            self.empty_keyless_agg,
            self.qctx,
        )
    }
}

/// The stripped seed row and inherited `VALUE` scope derived from an outer row
/// for an expression subquery (`path_shadow` removed from both). Both
/// [`nested_body_from_imports`] and [`try_eval_one_hop_degree`] read the
/// outer-imported binding set through this one carrier.
pub(super) struct SubqueryImports {
    seed: BodySeed,
    scope: ExecScope,
}

impl SubqueryImports {
    fn derive(graph: &ExecGraph<'_>, outer: &Row, path_shadow: Option<&SmallName>) -> Self {
        let mut seed = nested_seed_row(graph, outer);
        // The inherited scope: the expression evaluator's active VALUE frame
        // (the named carrier, never a positional pair), its bindings lifted
        // off the seed row through the one per-row construction.
        let mut scope = graph
            .current_value_scope()
            .map_or_else(ExecScope::default, |frame| {
                ExecScope::lifted(&frame, seed.bindings())
            });
        if let Some(shadowed) = path_shadow {
            shadowed.with_str(|text| seed.remove_binding(text));
            scope = scope.without_shadowed(shadowed);
        }
        Self { seed, scope }
    }

    fn is_imported(&self, name: &str) -> bool {
        !self.scope.value_names().contains(name)
    }

    /// Look up `var` among the bindings imported from the outer row (present
    /// in the stripped seed and not shadowed by an active `VALUE` definition).
    pub(super) fn get(&self, var: &SmallName) -> Option<&Value> {
        var.with_str(|name| {
            if !self.is_imported(name) {
                return None;
            }
            self.seed.bindings().get(name)
        })
    }

    /// Partition `self.seed`'s bindings in one pass according to `outer_refs`:
    /// - retains every active `VALUE` binding in the seed,
    /// - keeps referenced non-value outer bindings in both the seed and the
    ///   imported row adopted onto [`ExecScope`],
    /// - records whether any non-value outer binding existed at all (even if
    ///   unreferenced), driving [`EmptyKeylessAgg::Drop`] for aggregating `WITH`.
    fn partition_for_body(
        mut self,
        outer_refs: &OuterRefs,
    ) -> (BodySeed, ExecScope, EmptyKeylessAgg) {
        let mut imported_row = Row::new();
        let mut has_outer_imports = false;
        match outer_refs {
            OuterRefs::All => {
                for (name, value) in self.seed.bindings() {
                    if self.is_imported(name) {
                        has_outer_imports = true;
                        imported_row.insert(name.clone(), value.clone());
                    }
                }
            }
            OuterRefs::Named(refs) => {
                let mut filtered_seed = Row::new();
                for (name, value) in self.seed.bindings() {
                    if !self.is_imported(name) {
                        filtered_seed.insert(name.clone(), value.clone());
                    } else {
                        has_outer_imports = true;
                        if refs.iter().any(|r| r == name.as_str()) {
                            filtered_seed.insert(name.clone(), value.clone());
                            imported_row.insert(name.clone(), value.clone());
                        }
                    }
                }
                self.seed = self.seed.with_bindings(filtered_seed);
            }
        }
        self.scope.adopt_imports(&imported_row);
        let empty_keyless_agg = if has_outer_imports {
            EmptyKeylessAgg::Drop
        } else {
            EmptyKeylessAgg::Identity
        };
        (self.seed, self.scope, empty_keyless_agg)
    }
}

/// The one nested-body preparation the three expression-subquery engines
/// share: refuse a body that mutates the store (the planner's authored
/// message, the one admission all three evaluators read), strip the
/// enclosing clause engine's internal columns off the seed row (the
/// body's importing scope), adopt the referenced outer bindings onto
/// [`ExecScope`] so `WITH` clauses carry them without rewriting `WITH`
/// items or hashing outer bindings in `DISTINCT`/grouping keys, and build
/// the nested statement context — a fresh context per ADR-0344 phase 2 (no
/// statement text: a `SHOW TRANSACTIONS` buried in an expression subquery
/// reports an empty `currentQuery`; the version inherited from the
/// enclosing statement unless the body carries its own preamble; the
/// PROFILE facts never cross the boundary, the clause engine running at
/// the explicit `None` site). The budget never rode the context
/// (ADR-0395): every nested entry ticks the view-owned counter at the
/// engine entries, so a fresh context cannot reset it.
///
/// The seed is returned because the body must run on it, not on the
/// caller's row: a [`BodySeed`] holds the stripped row's bindings — a
/// `__`-prefixed column left among them would be read by the body's
/// projection as its own state (`nested_seed_row`) — and, apart from them,
/// the enclosing row's `LOAD CSV` position, which the body's starting row
/// carries but which is never imported as a binding.
///
/// When the outer row carries at least one non-value binding, the body
/// carries [`EmptyKeylessAgg::Drop`] explicitly so an aggregating `WITH`
/// with no explicit `GROUP BY` and no non-aggregating keys emits zero rows
/// on an empty input rather than a phantom identity row (preserving
/// implicit outer-variable grouping semantics without hashing outer
/// bindings on every row or overloading [`ExecScope`]).
fn nested_body_from_imports<'a, 'q>(
    graph: &ExecGraph<'a>,
    query: &'q Query,
    imports: SubqueryImports,
) -> Result<NestedBody<'a, 'q>> {
    relate_planner::refuse_empty_body(query)?;
    relate_planner::reject_subquery_expression_body(query, &mut |name| {
        call_is_write(graph.base(), name)
    })?;
    let outer_refs = relate_ir::subquery_outer_refs(query);
    let (seed, scope, empty_keyless_agg) = imports.partition_for_body(&outer_refs);
    let qctx = QueryCtx::new("").with_tx_registry(graph.tx_registry());
    Ok(NestedBody {
        query,
        qctx,
        seed,
        scope,
        empty_keyless_agg,
    })
}

/// Derive [`SubqueryImports`] from `outer` and prepare the nested body via
/// [`nested_body_from_imports`].
fn nested_body<'a, 'q>(
    graph: &ExecGraph<'a>,
    query: &'q Query,
    outer: &Row,
    path_shadow: Option<&SmallName>,
) -> Result<NestedBody<'a, 'q>> {
    nested_body_from_imports(
        graph,
        query,
        SubqueryImports::derive(graph, outer, path_shadow),
    )
}

/// Existence fast path for [`eval_exists_query`]: the query-shape gate of
/// the LABS-193 probe family — one part, no UNION, no NEXT. The
/// clause-level ladder (the endpoint probe for a sole single-pattern
/// WHERE-less plain MATCH, then the depth-first walk) is owned by
/// `exists_probe::probe_multi_pattern_exists`; a body the ladder declines
/// returns `Ok(None)` and runs the engine.
fn exists_pattern_probe(
    graph: &ExecGraph<'_>,
    row: &Row,
    query: &Query,
    params: &BTreeMap<String, Value>,
) -> Result<Option<bool>> {
    if !query.is_single_flat_part() {
        return Ok(None);
    }
    exists_probe::probe_multi_pattern_exists(graph, row, &query.parts[0].clauses, params)
}

pub(crate) fn eval_exists_query(
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
    query: &Query,
    path_shadow: Option<&SmallName>,
) -> Result<Value> {
    let body = nested_body(graph, query, row, path_shadow)?;
    if let Some(hit) = exists_pattern_probe(graph, &body.seed.borrowed_row(), body.query, params)? {
        return Ok(Value::Bool(hit));
    }
    let hit = body.fold(graph, params, PartAnswer::Existence, |count| count > 0)?;
    Ok(Value::Bool(hit))
}

/// Whether a UNION part explicitly projects a result: a direct trailing
/// `RETURN`, or a sole CIP-135 conditional part whose branch bodies do (a
/// conditional's own clause list carries no `Return`). The parser's
/// `branch_shape` owns the same classification for parsed text; this
/// is the executor's defense-in-depth spelling for callers that bypass it.
fn part_explicitly_returns(clauses: &[Clause]) -> bool {
    if let [Clause::Conditional {
        branches,
        else_query,
    }] = clauses
    {
        let inner = branches
            .first()
            .map(|(_, query)| query)
            .or(else_query.as_deref());
        return inner.is_some_and(|query| {
            query
                .parts
                .first()
                .is_some_and(|part| part_explicitly_returns(&part.clauses))
        });
    }
    matches!(clauses.last(), Some(Clause::Return { .. }))
}

/// The COUNT body's shape after its union-shape admission — the two
/// evaluation paths [`eval_count_query`] takes, each named by the shape
/// that selects it.
enum CountBodyShape {
    /// Every part omits its `RETURN`: the count is the body's row
    /// answer, whichever shape the body is ([`NestedBody::fold`] owns
    /// the chain-vs-flat routing).
    OmittedReturn,
    /// Every part explicitly returns: the seeded statement engine's rows
    /// are the count.
    ExplicitReturn,
}

/// The one kind-prefixed construction of the union-shape rules' raises —
/// both arms of [`admit_count_union_shapes`] share it, so the
/// `<Kind>: <message>` composition and the kind names live once.
fn count_union_shape_error(kind: ErrorKind, message: String) -> Error {
    Error::syntax(format!("{}: {message}", kind.as_str()))
}

/// The COUNT body's one union-shape admission — the statement-shape
/// rules over the parts' explicit-vs-omitted `RETURN` shapes
/// ([`part_explicitly_returns`]): some-but-not-all is the mix error, and
/// an all-omitted body joined by a plain `UNION` (not `UNION ALL`)
/// anywhere in the chain judges each arm's concluding clause by the 42N71
/// allowed-conclusion list (REL8-2678, live 2026.10.2:
/// `relate_planner::refused_arm_conclusion`, the IR half of the family)
/// — a feeding conclusion is refused naming the clause, a void call
/// without YIELD is the allowed unit form. `UNION ALL` joiners are
/// never judged. Both compositions are
/// rejected before this per-row scan ever runs for
/// parsed text — the parser's COUNT-site check
/// (`check_subquery_union_consistency`) first, then the front's
/// validate battery (`validate_count_subquery_union_shapes`, the
/// statically decidable home of the rules); this is the executor's
/// defense-in-depth spelling for callers that bypass validation (a
/// hand-built query, a future front gap), raising the identical
/// messages. Answers the body's surviving shape.
fn admit_count_union_shapes(query: &Query) -> Result<CountBodyShape> {
    let explicit = query
        .parts
        .iter()
        .filter(|part| part_explicitly_returns(&part.clauses))
        .count();
    if explicit > 0 && explicit < query.parts.len() {
        return Err(count_union_shape_error(
            ErrorKind::DifferentColumnsInUnion,
            COUNT_UNION_MIX_MESSAGE.to_string(),
        ));
    }
    if explicit == 0 {
        if query.union_all.iter().any(|all| !*all) {
            // The canonical concluding-clause enumeration
            // (`stage_concluding_clauses`) over the judgment's any-form
            // fold: its part invariants are unreachable here — the
            // shared nested-body admission refused every empty shape
            // before this scan runs.
            if let Some(offending) =
                stage_concluding_clauses(query.parts.iter().map(|part| &part.clauses[..]))
                    .find_map(relate_planner::refused_arm_conclusion)
            {
                return Err(count_union_shape_error(
                    ErrorKind::IncompleteQuery,
                    relate_parser::error::conclusion_refusal_message(offending),
                ));
            }
        }
        return Ok(CountBodyShape::OmittedReturn);
    }
    Ok(CountBodyShape::ExplicitReturn)
}

pub(crate) fn eval_count_query(
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
    query: &Query,
    path_shadow: Option<&SmallName>,
) -> Result<Value> {
    let imports = SubqueryImports::derive(graph, row, path_shadow);
    if let Some(count) = try_eval_one_hop_degree(graph, &imports, query)? {
        return Ok(count);
    }
    let body = nested_body_from_imports(graph, query, imports)?;
    match admit_count_union_shapes(body.query)? {
        CountBodyShape::OmittedReturn => {
            let mut count = 0i64;
            body.fold(graph, params, PartAnswer::Cardinality, |n| {
                // A part's row count converts as the explicit-return
                // arm's does; the bool-returning step cannot carry an
                // error, so the sum saturates.
                count = count.saturating_add(n as i64);
                false
            })?;
            Ok(Value::Int(count))
        }
        CountBodyShape::ExplicitReturn => {
            let result = body.execute_expression(graph, params)?;
            Ok(Value::Int(result.rows.len() as i64))
        }
    }
}

pub(crate) fn eval_collect_query(
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
    query: &Query,
    path_shadow: Option<&SmallName>,
) -> Result<Value> {
    let body = nested_body(graph, query, row, path_shadow)?;
    let result = body.execute_expression(graph, params)?;
    if result.columns.len() != 1 {
        return Err(Error::syntax(
            "CollectExpressionMustReturnSingleColumn: COLLECT { } requires one column",
        ));
    }
    // ADR-0462: `COLLECT { … }` is a dynamic container construction — a
    // chained `WITH COLLECT { … } AS a` adds one level per clause and must
    // hit the checked seam like every other constructor.
    Value::checked_list(
        result
            .rows
            .into_iter()
            // The single-column guard above makes every row exactly one
            // value (the result columns' invariant) — a miss is internal
            // corruption, not a null to smuggle into the list.
            .map(|row| {
                row.into_iter()
                    .next()
                    .expect("QueryResult rows carry one value per column")
            })
            .collect::<Vec<_>>(),
    )
}
