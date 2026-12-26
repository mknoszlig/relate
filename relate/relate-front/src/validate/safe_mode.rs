//! The opt-in safe-mode shape rules (LABS-680, ADR-0477): label-less new
//! nodes and unbounded reads. Kept in its own concern module so the
//! clause-composition rules in [`super::structure`] stay about composition
//! and the policy has one home.

use crate::ident_hash::IdentHashSet;
use relate_model::Spanned;
use relate_names::SmallName;

use relate_error::{EngineError, ErrorKind};
use relate_parser::{
    CallSubqueryClause, Clause, Expr, ExprKind, GroupBySpec, PatternElement, PatternPath,
    ReturnItem,
};

use crate::agg::{contains_non_collect_aggregation, contains_unbounded_aggregate};
use crate::ast::collect::{clause_node_names, projected_node_scope};
use crate::ast::naming::effective_expr;
use crate::validate::UniqueNodeKey;

/// The opt-in safe-mode shape rules (LABS-680, ADR-0477).
///
/// Safe mode is a policy, not a database limit: every rule below refuses a
/// shape an agent commonly gets wrong and is deliberately narrow, so direct
/// human use (which never passes `--safe`) is unaffected and the ordinary
/// engine still admits the same statements. Wired through
/// [`super::validate_statement_tree_with_options_and_policy`]'s per-statement
/// battery, so it sees every nested body at every depth before anything
/// lowers.
///
/// Three guardrails:
///
/// 1. **Label-less new nodes.** A `CREATE`/`MERGE` node pattern with a
///    variable outside the live scope at the write and no label is refused.
///    Anonymous `()` endpoints (the relationship-only
///    `CREATE ()-[r:X]->()` form) and endpoints bound by an earlier clause
///    are exempt; `WITH` replaces the scope with its projections, and an
///    `OPTIONAL MATCH` binding stays unbound for this purpose.
/// 2. **Unbounded reads.** A body whose final `RETURN`/`WITH` has no
///    `LIMIT` and no bounding aggregate, after an earlier `MATCH`, is
///    refused. The aggregate exemption is per item: any `collect()` item
///    refuses even beside a reducing aggregate, because collect() buffers
///    and returns every row. A constant-only `RETURN 1`, a SHOW/CALL-only
///    statement, and a write tail (`WITH … SET`/`DELETE`) are exempt.
/// 3. **Whole-store writes** (ADR-0849, ADR-1009). Enforced by provenance
///    analysis in `relate-planner`'s clause-level semantic validation over
///    the lowered statement, after the two front-end guardrails above (so
///    error-precedence order is unchanged).
pub(crate) fn validate_statement_shape(
    clauses: &[Clause],
    safe_mode: bool,
    unique_keys: &[UniqueNodeKey],
) -> Result<(), EngineError> {
    // The bool resolves to the default feature set carried on the one
    // registry. The `SafetyFeature` vocabulary and its default flag are the
    // seam a later `--safe=<feature list>` (LABS-703) grows on: a parsed list
    // selects a subset of these rows without moving any guardrail code.
    for (_, check, default_on) in SAFETY_CHECKS {
        if safe_mode && *default_on {
            check(clauses, unique_keys)?;
        }
    }
    Ok(())
}

/// One guardrail safe mode can enforce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SafetyFeature {
    /// Guardrail 1: label-less new nodes.
    LabelLessCreate,
    /// Guardrail 2: unbounded reads.
    UnboundedRead,
}

/// The per-guardrail check signature.
type ShapeCheck = fn(&[Clause], &[UniqueNodeKey]) -> Result<(), EngineError>;

/// The feature-to-check table: one row per front-end guardrail, in
/// error-precedence order (the historical label check runs before the read
/// check; Guardrail 3 runs next in `relate-planner` over the lowered
/// statement, ADR-1009). The third field is whether `safe_mode: true` turns
/// the row on by default; LABS-703's declarative `--safe=<feature list>` will
/// select a subset of these rows.
const SAFETY_CHECKS: &[(SafetyFeature, ShapeCheck, bool)] = &[
    (
        SafetyFeature::LabelLessCreate,
        validate_labeled_writes,
        true,
    ),
    (SafetyFeature::UnboundedRead, validate_bounded_reads, true),
];

/// The one safe-mode refusal constructor: the message names the shape, the
/// remedy, and that this is a policy rather than a database limit.
fn safe_mode_violation(shape: &str, remedy: &str) -> EngineError {
    EngineError::semantic(
        ErrorKind::SafeModeViolation,
        format!(
            "This statement is not allowed in safe mode: {shape}. Safe mode refuses \
             shapes an agent commonly gets wrong — {remedy}. This is a policy, not a \
             database limit; reopen without --safe to allow it."
        ),
    )
}

/// Guardrail 1: a new named node in CREATE/MERGE must carry a label.
///
/// The check runs against the **live node scope** at the write, not an
/// additive history of every name seen earlier: `WITH` replaces the scope
/// with its node-safe projections (so `MATCH (n) WITH 1 AS x CREATE (n)`
/// creates a new label-less node, not the dropped `n`), and an `OPTIONAL
/// MATCH` binding may be null, so it does not prove a variable names an
/// existing node (a `CREATE` over it stays subject to the guardrail). `WITH *`
/// keeps the current scope and adds its other projections, via
/// [`projected_node_scope`]'s star handling.
fn validate_labeled_writes(
    clauses: &[Clause],
    _unique_keys: &[UniqueNodeKey],
) -> Result<(), EngineError> {
    let mut scope: IdentHashSet<SmallName> = IdentHashSet::default();
    for clause in clauses {
        match clause {
            Clause::Create(cc) => check_new_nodes_labeled(&cc.pattern, &scope)?,
            Clause::Merge(mc) => {
                check_new_nodes_labeled(std::slice::from_ref(&mc.pattern), &scope)?
            }
            _ => {}
        }
        scope = node_scope_step(clause, &scope);
    }
    Ok(())
}

/// The node-safe scope after one clause: a `WITH` replaces it (carrying
/// node-ness only through bare node-safe variables or `*`); an `OPTIONAL
/// MATCH`/`OPTIONAL CALL` binding may be null, so it adds nothing; an inline
/// subquery adds its node-safe exports; anything else adds only its pattern
/// node variables (`UNWIND`/`LOAD CSV` aliases and procedure `YIELD`s bind
/// non-node values the executor will not reuse as a node).
fn node_scope_step(clause: &Clause, scope: &IdentHashSet<SmallName>) -> IdentHashSet<SmallName> {
    match clause {
        Clause::With(with) => projected_node_scope(&with.items, scope),
        Clause::Match(mc) if mc.optional => scope.clone(),
        Clause::CallSubquery(cs) if cs.optional => scope.clone(),
        Clause::CallSubquery(cs) => {
            let mut out = scope.clone();
            out.extend(node_safe_call_exports(cs, scope));
            out
        }
        _ => {
            let mut out = scope.clone();
            out.extend(clause_node_names(clause));
            out
        }
    }
}

/// The node-safe names a `CALL { ... }` subquery exports: the node-safe names
/// of its own final projection, resolved against the scope inside the
/// subquery (which starts from the enclosing scope). A non-node export —
/// `CALL { RETURN 1 AS m }` — is not node-safe, so a label-less `CREATE` over
/// it stays refused.
fn node_safe_call_exports(
    cs: &CallSubqueryClause,
    outer: &IdentHashSet<SmallName>,
) -> IdentHashSet<SmallName> {
    let inner = node_scope_after(&cs.statement.clauses, outer);
    match last_projection(&cs.statement.clauses) {
        Some((_, _, items)) => projected_node_scope(items, &inner),
        None => IdentHashSet::default(),
    }
}

/// The node-safe scope after walking a whole clause list from `initial`.
fn node_scope_after(
    clauses: &[Clause],
    initial: &IdentHashSet<SmallName>,
) -> IdentHashSet<SmallName> {
    let mut scope = initial.clone();
    for clause in clauses {
        scope = node_scope_step(clause, &scope);
    }
    scope
}

fn check_new_nodes_labeled(
    patterns: &[Spanned<PatternPath>],
    bound: &IdentHashSet<SmallName>,
) -> Result<(), EngineError> {
    for path in patterns {
        for element in &path.elements {
            check_element_labeled(element, bound)?;
        }
    }
    Ok(())
}

fn check_element_labeled(
    element: &PatternElement,
    bound: &IdentHashSet<SmallName>,
) -> Result<(), EngineError> {
    match element {
        PatternElement::Node(node) => {
            if let Some(variable) = &node.variable {
                if node.label_expr.is_none() && !bound.contains(variable) {
                    return Err(safe_mode_violation(
                        &format!("CREATE or MERGE of a new node `{variable}` without a label"),
                        &format!(
                            "give the node a label, e.g. `CREATE ({variable}:Person)`, so the \
                             write is self-describing"
                        ),
                    ));
                }
            }
        }
        PatternElement::Relationship(_) => {}
        PatternElement::Quantified(quantified) => {
            for inner in &quantified.elements {
                check_element_labeled(inner, bound)?;
            }
        }
    }
    Ok(())
}

/// Guardrail 2: a read that starts with MATCH must bound its result.
fn validate_bounded_reads(
    clauses: &[Clause],
    unique_keys: &[UniqueNodeKey],
) -> Result<(), EngineError> {
    // The body's own final projection drives the write-tail check.
    if let Some((position, _, _)) = last_projection(clauses) {
        // A write tail (`WITH … SET`/`CREATE`/`DELETE`) is the point of the
        // body; the design exempts MATCH … SET/DELETE shapes.
        if clauses[position + 1..]
            .iter()
            .any(crate::ast::collect::is_updating_clause)
        {
            return Ok(());
        }
    }
    // The projection whose result the statement returns, and the clause list
    // that owns it.
    let Some(proj) = result_projection(clauses) else {
        // SHOW/CALL-only statements (and write-only bodies) have no
        // projecting clause to bound.
        return Ok(());
    };
    // The rule needs a graph read to bound: a `MATCH`, or a pattern
    // comprehension in any expression of the body — `RETURN [(:P)-[:R]->(m) | m]`
    // matches against the whole graph without a `MATCH` clause and fans out
    // per row, so it is an unbounded read too. The scan covers every clause
    // (not only the final projection), so the `WITH [ … ] AS ms RETURN ms`
    // shape is caught, and a trailing subquery contributes its own reads.
    if !reads_graph(clauses)? {
        return Ok(());
    }
    // A trailing `CALL { ... }` runs once per outer row, so its own
    // `LIMIT`/aggregates bound only its own run — with a graph read in the
    // body, the statement is unbounded.
    if proj.trailing {
        return Err(safe_mode_violation(
            UNBOUNDED_READ_SHAPE,
            "add `LIMIT <n>` to the outer query (the subquery runs once per row, so its \
             own `LIMIT` does not bound the result)",
        ));
    }
    if proj.limit.is_some() {
        return Ok(());
    }
    // A pattern comprehension reads the whole graph wherever it sits (a
    // projection item, a `WHERE`/`ORDER BY`); only a `LIMIT` bounds it, so no
    // aggregate or unique-key exemption applies.
    if has_pattern_comprehension_read(clauses)? {
        return Err(safe_mode_violation(
            UNBOUNDED_READ_SHAPE,
            "add `LIMIT <n>` — a pattern comprehension reads the whole graph, so an \
             aggregate does not bound it",
        ));
    }
    // A single-node lookup pinned by equality on every property of an active
    // node uniqueness or node-key constraint returns at most one row.
    if is_unique_key_lookup(clauses, unique_keys) {
        return Ok(());
    }
    // The projection *immediately* before the final one bounds the stream:
    // its own `LIMIT` caps it, or it reduces every item (`WITH count(n) AS c`)
    // to one row per group, so `RETURN c` is bounded too. It must be the
    // immediately-preceding clause: an earlier reducing `WITH` followed by
    // another `MATCH` re-expands the stream.
    if proj.position > 0 {
        if let Clause::With(with) = &proj.owner[proj.position - 1] {
            if with.limit.is_some() || reduces_every_item(&with.items, with.group_by.as_ref()) {
                return Ok(());
            }
        }
    }
    // The exemption is per projected item: one `collect()` beside a
    // reducing aggregate still returns the whole group, so it must not ride
    // the reducing aggregate's exemption.
    if proj
        .items
        .iter()
        .any(|item| contains_unbounded_aggregate(&item.expr))
    {
        return Err(safe_mode_violation(
            UNBOUNDED_READ_SHAPE,
            "add `LIMIT <n>` (collect() buffers every row, so it does not count as a \
             bound even beside count() or another reducing aggregate; use count() for a \
             bounded total)",
        ));
    }
    // The exemption is per projected item: the result is bounded only when
    // *every* item reduces to a scalar — a reducing aggregate or a constant.
    // A bare variable or property is a grouping key, and Cypher returns one
    // row per distinct key, so `RETURN n, count(*)` is still unbounded.
    if reduces_every_item(proj.items, projection_group_by(&proj.owner[proj.position])) {
        return Ok(());
    }
    Err(safe_mode_violation(
        UNBOUNDED_READ_SHAPE,
        "add `LIMIT <n>`, or return only aggregates such as `count(*)` (a grouping key \
         beside an aggregate, as in `RETURN n.name, count(*)`, returns one row per \
         distinct key, so it is still unbounded)",
    ))
}

/// The shape named in every unbounded-read refusal.
const UNBOUNDED_READ_SHAPE: &str =
    "an unbounded read (`MATCH … RETURN` or `MATCH … WITH` without `LIMIT`)";

/// The explicit `GROUP BY` of a `RETURN`/`WITH` projection.
fn projection_group_by(clause: &Clause) -> Option<&GroupBySpec> {
    match clause {
        Clause::Return(ret) => ret.group_by.as_ref(),
        Clause::With(with) => with.group_by.as_ref(),
        _ => None,
    }
}

/// Whether the projection's rows are bounded by its items alone: every item
/// reduces to a scalar (a reducing aggregate or a constant) and no explicit
/// `GROUP BY` key splits the result into one row per distinct key. A key that
/// is a literal splits nothing; `GROUP BY ()` is the one global group and
/// `GROUP BY ALL` keys exactly the non-aggregating items, which the item test
/// already covers.
fn reduces_every_item(items: &[ReturnItem], group_by: Option<&GroupBySpec>) -> bool {
    let keyed = matches!(
        group_by,
        Some(GroupBySpec::Keys(keys))
            if keys.iter().any(|key| !matches!(&key.kind, ExprKind::Literal(_)))
    );
    !keyed
        && items
            .iter()
            .all(|item| is_bounding_item(effective_expr(item)))
}

/// Whether a projected item bounds the result: a reducing aggregate (or
/// `count(*)`) yields one scalar per group, and a constant is a single value
/// per group. Anything else — a bare variable or property — is a grouping
/// key whose distinct values are unbounded.
/// Both callers pass [`effective_expr`] — the paren-transparent item
/// form (LABS-1615/1616) — so `WITH (1) AS c` bounds exactly like
/// `WITH 1 AS c` and no arm re-derives the policy callee-side.
fn is_bounding_item(expr: &Expr) -> bool {
    contains_non_collect_aggregation(expr) || matches!(&expr.kind, ExprKind::Literal(_))
}

/// The projection whose result the statement returns, with the clause list
/// that owns it.
struct ResultProjection<'a> {
    owner: &'a [Clause],
    position: usize,
    limit: &'a Option<Expr>,
    items: &'a [ReturnItem],
    /// True when the projection comes from a trailing `CALL { ... }` subquery
    /// (ADR-0210) rather than the body's own clauses. Its `LIMIT`/aggregates
    /// bound only the subquery's own run — which executes once per outer row —
    /// so they do not bound the whole statement.
    trailing: bool,
}

/// The projection whose result the statement returns: the outer final
/// `RETURN`/`WITH`, or — when the body ends in `CALL { ... }` — the
/// subquery's own final projection (ADR-0210: that `RETURN` is the
/// statement's result).
fn result_projection(clauses: &[Clause]) -> Option<ResultProjection<'_>> {
    if let Some((position, limit, items)) = last_projection(clauses) {
        return Some(ResultProjection {
            owner: clauses,
            position,
            limit,
            items,
            trailing: false,
        });
    }
    let body = trailing_call_body(clauses)?;
    let (position, limit, items) = last_projection(body)?;
    Some(ResultProjection {
        owner: body,
        position,
        limit,
        items,
        trailing: true,
    })
}

/// The clause list of a body's trailing `CALL { ... }` subquery, if the body
/// ends in one (ADR-0210: that subquery's `RETURN` is the statement's
/// result).
fn trailing_call_body(clauses: &[Clause]) -> Option<&[Clause]> {
    match clauses.last() {
        Some(Clause::CallSubquery(cs)) => Some(&cs.statement.clauses),
        _ => None,
    }
}

/// Whether any clause of the body — its own clauses or a trailing
/// `CALL { ... }` subquery's (ADR-0210) — is a `MATCH`.
fn body_has_match(clauses: &[Clause]) -> bool {
    let is_match = |clause: &Clause| matches!(clause, Clause::Match(_));
    clauses.iter().any(is_match)
        || trailing_call_body(clauses).is_some_and(|body| body.iter().any(is_match))
}

/// Whether the body performs a graph read: a `MATCH`, or a pattern
/// comprehension in any expression.
fn reads_graph(clauses: &[Clause]) -> Result<bool, EngineError> {
    Ok(body_has_match(clauses) || has_pattern_comprehension_read(clauses)?)
}

/// Whether a pattern comprehension anywhere in the body performs a graph
/// read (the read the reducing-projection exemption must not mask). A
/// pattern comprehension reads the graph wherever it sits: the scan rides
/// the whole-tree walk, which visits every expression a clause carries
/// (projection items, `GROUP BY`, `WHERE`, `ORDER BY`, `SKIP`, `LIMIT`,
/// `MATCH` patterns and predicates, `SET`/`MERGE`/`CREATE` values, `CALL`
/// arguments, `UNWIND`/`FOREACH` sources) and enters every nested statement
/// (`CALL { }`, `FOREACH` bodies, `EXISTS`/`COUNT`/`COLLECT` subqueries). A
/// clause part added to the AST is covered the day the walk covers it, with
/// no second list here to forget it.
fn has_pattern_comprehension_read(clauses: &[Clause]) -> Result<bool, EngineError> {
    let mut found = false;
    crate::ast::tree::walk_clause_list_tree(
        clauses,
        crate::ast::tree::SubqueryDescent::Enter,
        &mut |expr| {
            found |= matches!(&expr.kind, ExprKind::PatternComprehension(_));
            Ok(())
        },
    )?;
    Ok(found)
}

/// The last `RETURN`/`WITH` in the body: its position, its `LIMIT`, and its
/// projected items. `None` when the body never projects.
fn last_projection(clauses: &[Clause]) -> Option<(usize, &Option<Expr>, &[ReturnItem])> {
    let mut found = None;
    for (index, clause) in clauses.iter().enumerate() {
        match clause {
            Clause::Return(ret) => found = Some((index, &ret.limit, ret.items.as_slice())),
            Clause::With(with) => found = Some((index, &with.limit, with.items.as_slice())),
            _ => {}
        }
    }
    found
}

/// Whether `clauses` is a single-node lookup pinned by equality on every
/// property of at least one active node uniqueness or node-key constraint.
/// Any row-multiplying clause (`UNWIND`, `LOAD CSV`, `CALL`, second `MATCH`),
/// relationship pattern, or disjunction declines so the exemption stays
/// strictly bounded to at most one row.
fn is_unique_key_lookup(clauses: &[Clause], unique_keys: &[UniqueNodeKey]) -> bool {
    if unique_keys.is_empty() {
        return false;
    }
    let mut single_match = None;
    for clause in clauses {
        match clause {
            Clause::Match(mc) => {
                if single_match.is_some() {
                    return false;
                }
                single_match = Some(mc);
            }
            Clause::Unwind(_)
            | Clause::LoadCSV(_)
            | Clause::CallProcedure(_)
            | Clause::CallSubquery(_) => return false,
            _ => {}
        }
    }
    let Some(mc) = single_match else {
        return false;
    };
    if mc.search.is_some() || mc.pattern.len() != 1 {
        return false;
    }
    let path = &mc.pattern[0].node;
    if path.elements.len() != 1 {
        return false;
    }
    let PatternElement::Node(node) = &path.elements[0] else {
        return false;
    };
    // ADR-1009: delegate label/property extraction to the one canonical
    // lowered-IR definition in `relate_ir` so the unique-key exemption and
    // whole-store-write narrowing share one table.
    let Ok(lowered_node) = crate::lower::pattern::lower_node(node) else {
        return false;
    };
    let path_where = match path.where_expr.as_ref() {
        Some(w) => match crate::lower::expr::lower_expr(w) {
            Ok(e) => Some(e),
            Err(_) => return false,
        },
        None => None,
    };
    let match_where = match mc.where_expr.as_ref() {
        Some(w) => match crate::lower::expr::lower_expr(w) {
            Ok(e) => Some(e),
            Err(_) => return false,
        },
        None => None,
    };
    let (required_labels, pinned_props) = relate_ir::unique_key_node_labels_and_props(
        &lowered_node,
        path_where.as_ref(),
        match_where.as_ref(),
    );
    if required_labels.is_empty() {
        return false;
    }
    unique_keys.iter().any(|uk| {
        !uk.properties.is_empty()
            && required_labels
                .iter()
                .any(|l| l.with_str(|s| s == uk.label))
            && uk
                .properties
                .iter()
                .all(|prop| pinned_props.iter().any(|p| p.with_str(|s| s == prop)))
    })
}

#[cfg(test)]
#[path = "safe_mode_tests.rs"]
mod tests;
