//! MATCH rewrites after bind (ADR-0024).

use std::collections::HashSet;

use relate_ir::{BinaryOp, Clause, Expr, LabelExpr, NodePattern, PathPattern, RelPattern};
use relate_names::{LabelId, NamedToken, PropKeyId, SmallName};

use crate::order::order_patterns;
use crate::stats::PatternStats;

pub fn rewrite_part(clauses: &mut [Clause], stats: &dyn PatternStats) {
    rewrite_part_with_outer(clauses, &[], &HashSet::new(), stats);
}

pub(crate) fn rewrite_part_with_outer(
    clauses: &mut [Clause],
    outer_scope: &[String],
    outer_bound: &HashSet<String>,
    stats: &dyn PatternStats,
) {
    hoist_match_inline_where(clauses);
    crate::rewrite_scopes::push_passthrough_with_where_down(clauses, outer_scope);
    let introduced = crate::where_placement::push_match_where_down(clauses, outer_scope);
    let mut scope: Vec<String> = outer_scope.to_vec();
    let mut bound: HashSet<String> = outer_bound.clone();
    for (i, clause) in clauses.iter_mut().enumerate() {
        let pre_scope = scope.clone();
        let pre_bound = bound.clone();
        if let Clause::Match {
            patterns,
            where_clause,
            ..
        } = clause
        {
            if let Some(w) = where_clause.take() {
                // The fold reads the clause's introductions from the
                // pass's recorded list — the one derivation of "what this
                // MATCH introduces" feeds both the scope and the fold.
                *where_clause = fold_where(patterns, w, &bound, &introduced[i]);
            }
            // The ordering pass reorders `patterns` in place; the set it
            // grows stays internal (the caller's binding set advances once,
            // through `advance_scope` below).
            order_patterns(patterns, &bound, where_clause.as_ref(), stats);
        }
        crate::restated_projection::rewrite_clause(clause);
        crate::names::advance_scope(&mut scope, &mut bound, clause, &introduced[i]);
        crate::rewrite_scopes::rewrite_clause_subqueries(
            clause, &pre_scope, &pre_bound, &scope, &bound, stats,
        );
    }
}

/// Hoist inline `where_clause` from top-level non-quantified nodes a seek
/// can serve — one carrying retained labels (a static conjunction's operand
/// list, a mixed expression's positive base), or any node the predicate
/// names by identity (an id lookup needs no label) — into the
/// enclosing MATCH clause's `where_clause`, provided the predicate does not reference any peer
/// variable in the same pattern.
fn hoist_match_inline_where(clauses: &mut [Clause]) {
    for clause in clauses {
        match clause {
            Clause::Match {
                patterns,
                where_clause,
                ..
            } => {
                let mut hoisted = Vec::new();
                for p in patterns
                    .iter_mut()
                    .filter(|p| p.has_compact_alternating_elements())
                {
                    let peer_vars: Vec<SmallName> =
                        relate_ir::path_pattern_vars(p).cloned().collect();
                    let mut changed = false;
                    for node in &mut p.nodes {
                        if node.where_clause.is_some()
                            && (!node.labels.is_empty() || inline_where_names_id(node))
                        {
                            let w = node.where_clause.as_ref().unwrap();
                            if is_self_contained(node.variable.as_ref(), w, &peer_vars) {
                                let w = node.where_clause.take().unwrap();
                                flatten_into(w, &mut hoisted);
                                changed = true;
                            }
                        }
                    }
                    if changed {
                        p.rebuild_elements();
                    }
                }
                if !hoisted.is_empty() {
                    let mut conjuncts = Vec::new();
                    if let Some(e) = where_clause.take() {
                        flatten_into(e, &mut conjuncts);
                    }
                    conjuncts.extend(hoisted);
                    *where_clause = Expr::conjunction(conjuncts);
                }
            }
            Clause::CallSubquery { query, .. } => {
                for part in &mut query.parts {
                    hoist_match_inline_where(&mut part.clauses);
                }
            }
            _ => {}
        }
    }
}

/// Whether a conjunct of the node's inline `WHERE` names the node by
/// identity.
fn inline_where_names_id(node: &NodePattern) -> bool {
    let Some(var) = node.variable.as_ref() else {
        return false;
    };
    crate::order::where_conjuncts_of(node.where_clause.as_ref())
        .into_iter()
        .any(|conjunct| relate_ir::identity_comparison(conjunct, var).is_some())
}

fn is_self_contained(node_var: Option<&SmallName>, expr: &Expr, peer_vars: &[SmallName]) -> bool {
    let mut vars = HashSet::new();
    relate_ir::expr_vars(expr, &mut vars);
    if let Some(self_var) = node_var {
        self_var.with_str(|s| {
            vars.remove(s);
        });
    }
    !vars
        .iter()
        .any(|v| peer_vars.iter().any(|pv| pv == v.as_str()))
}

fn fold_where(
    patterns: &mut [PathPattern],
    expr: Expr,
    bound: &HashSet<String>,
    introduced: &[String],
) -> Option<Expr> {
    // One conjunct list for the whole `AND` tree — the flattening this
    // used to do with a fresh `Vec` per leaf (and one per inner node's
    // extend) drains into a single list, then `Expr::conjunction` re-associates
    // the kept conjuncts exactly as before.
    let mut conjuncts = Vec::new();
    flatten_into(expr, &mut conjuncts);
    // The canonical spine order is a construction property of the folds
    // (each fold appends its leaf, and `commit_spine`'s partition moves
    // the `Or` subtrees to the spine tail), so the conjuncts fold in one
    // pass, statement order never deciding whether `WHERE (p:A OR p:B) AND
    // p:C` carries `:C` — either order composes the same requirement,
    // the arm extraction's documented shape (`And([C, Or([A, B])])`)
    // and its pinned tests reading one spelling (LABS-1083 review: the
    // fold is order-independent).
    conjuncts.retain(|conjunct| !fold_conjunct(patterns, conjunct, bound, introduced));
    Expr::conjunction(conjuncts)
}

/// Flatten an owned `AND` tree into `out`, left to right — the conjunct
/// order `fold_where` folds and keeps in.
pub(crate) fn flatten_into(expr: Expr, out: &mut Vec<Expr>) {
    match expr {
        Expr::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => {
            flatten_into(*left, out);
            flatten_into(*right, out);
        }
        other => out.push(other),
    }
}

fn fold_conjunct(
    patterns: &mut [PathPattern],
    expr: &Expr,
    bound: &HashSet<String>,
    introduced: &[String],
) -> bool {
    // The fold-eligibility gate, one spelling for every arm below: the
    // variable is introduced by this clause's patterns and not bound
    // earlier — the parenthesized, WHERE-spelled, and property folds
    // consult the same predicate and can never disagree about it.
    let introduced_unbound = |v: &SmallName| {
        v.with_str(|text| introduced.iter().any(|name| name.as_str() == text))
            && !v.with_str(|text| bound.contains(text))
    };
    if let Expr::LabelPredicate {
        expr, label_expr, ..
    } = expr
    {
        if let Expr::Variable(v) = expr.as_ref() {
            if introduced_unbound(v) {
                if let Some(labels) = label_expr.static_conjunction_labels() {
                    return add_labels(patterns, v, &labels);
                }
                if let Some(disjuncts) = static_label_disjunction(label_expr) {
                    return add_label_disjunction(patterns, v, &disjuncts);
                }
            }
        }
        return false;
    }
    // The WHERE-spelled disjunction of plain label predicates on one
    // introduced, unbound variable folds exactly like the parenthesized
    // form above — the recognizer answers the one variable and its
    // disjuncts (an `Or` tree of same-variable label predicates always
    // carries at least two leaves), never a mixed bag the caller must
    // re-validate.
    if let Some((v, disjuncts)) = or_label_predicates(expr) {
        if introduced_unbound(&v) {
            return add_label_disjunction(patterns, &v, &disjuncts);
        }
        return false;
    }
    let Some((v, key, val)) = eq_prop(expr) else {
        return false;
    };
    if !introduced_unbound(&v) {
        return false;
    }
    if !val.is_seek_const() {
        return false;
    }
    add_prop(patterns, &v, key, val)
}

/// The one variable and its disjunct labels of an `Or` tree whose every
/// leaf is a plain label predicate on that same variable — the WHERE
/// spelling `p:A OR p:B OR p:C` (the parenthesized `p:(A|B)` lowers to
/// one LabelPredicate with an `Or` label expression instead, handled
/// beside the conjunction fold). A bare label predicate is never a
/// disjunction of its own — it is the conjunction fold's conjunct — so
/// only an `Or` tree answers, and it always carries at least two
/// leaves: the caller never re-checks arity or variables.
fn or_label_predicates(expr: &Expr) -> Option<(SmallName, Vec<SmallName>)> {
    match expr {
        Expr::Binary {
            op: BinaryOp::Or, ..
        } => collect_or_leaves(expr),
        _ => None,
    }
}

/// The recursive collector behind [`or_label_predicates`]: every leaf is
/// a same-variable plain label predicate, nested `Or`s join, and any
/// other shape declines the whole tree — validated at the leaf join.
fn collect_or_leaves(expr: &Expr) -> Option<(SmallName, Vec<SmallName>)> {
    match expr {
        Expr::Binary {
            op: BinaryOp::Or,
            left,
            right,
        } => {
            let (variable, mut disjuncts) = collect_or_leaves(left)?;
            let (right_var, right_disjuncts) = collect_or_leaves(right)?;
            if variable != right_var {
                return None;
            }
            disjuncts.extend(right_disjuncts);
            Some((variable, disjuncts))
        }
        Expr::LabelPredicate {
            expr, label_expr, ..
        } => {
            let (Expr::Variable(v), LabelExpr::Label(label)) = (expr.as_ref(), label_expr) else {
                return None;
            };
            Some((v.clone(), vec![label.clone()]))
        }
        _ => None,
    }
}

/// The flat label set of a static disjunction of plain labels
/// (`A|B`, `(A|B)|C` — the WHERE-spelled `n:A OR n:B OR n:C` lowers to the
/// same tree), or `None` when the expression is anything else — any `And`
/// node (the mixed And/Or tree would need DNF flattening under a shape
/// cap, deliberately not attempted here), negation, wildcard or dynamic
/// leaf makes the whole expression unfoldable. Derived from the IR's one
/// arm classifier ([`LabelExpr::static_disjunction_arms`] — the same
/// vocabulary the executor's union serve and the plan narration read)
/// with the fold's own conservatism stated beside it: a conjunction base
/// beside the `Or` is the pattern's post-fold shape, not a foldable
/// predicate (folding its disjuncts alone would drop the base), and a
/// one-arm `Or` is identity — both decline. The two classifiers are
/// disjoint: `static_conjunction_labels` answers conjunctions, this one
/// answers disjunctions of plain labels only.
fn static_label_disjunction(expr: &LabelExpr) -> Option<Vec<SmallName>> {
    let arms = expr.static_disjunction_arms()?;
    if !arms.base().is_empty() || arms.disjuncts().len() < 2 {
        return None;
    }
    Some(
        arms.disjuncts()
            .iter()
            .map(|label| (*label).clone())
            .collect(),
    )
}

/// The folds' node-targeting walk, the one spelling of the scaffolding
/// every fold shares (the label conjunction, the label disjunction, the
/// property map): admits every pattern whose `nodes`/`rels` and `elements`
/// are in 1-to-1 alternating correspondence (plain patterns and fixed-length
/// patterns carrying inline `WHERE` predicates), and mirrors any accepted
/// mutation into `elements[2 * i]` so the GPM walker sees the folded labels
/// and properties too. Quantified or path-level GPM patterns (where `nodes`
/// may be cleared or non-alternating) are skipped and their conjuncts stay
/// in the `WHERE` clause.
/// Try to fold a predicate into a pattern node or relationship with variable `var`.
///
/// Both `on_node` and `on_rel` return `Some(updated)` when accepted or `None`
/// when declined. A declining fold leaves the element unchanged. On acceptance,
/// the updated element replaces the old one and `p.elements` is rebuilt when
/// present so the GPM walker sees the folded element too.
fn try_fold_element(
    patterns: &mut [PathPattern],
    var: &SmallName,
    mut on_node: impl FnMut(&NodePattern) -> Option<NodePattern>,
    mut on_rel: impl FnMut(&RelPattern) -> Option<RelPattern>,
) -> bool {
    for p in patterns
        .iter_mut()
        .filter(|p| p.has_compact_alternating_elements())
    {
        for node in &mut p.nodes {
            if node.variable.as_ref() == Some(var) {
                if let Some(updated) = on_node(node) {
                    *node = updated;
                    p.rebuild_elements();
                    return true;
                }
            }
        }
        for rel in &mut p.rels {
            if rel.variable.as_ref() == Some(var) {
                if let Some(updated) = on_rel(rel) {
                    *rel = updated;
                    p.rebuild_elements();
                    return true;
                }
            }
        }
    }
    false
}

fn try_fold_node(
    patterns: &mut [PathPattern],
    var: &SmallName,
    mut fold: impl FnMut(&mut NodePattern) -> bool,
) -> bool {
    try_fold_element(
        patterns,
        var,
        |node| {
            let mut candidate = node.clone();
            if fold(&mut candidate) {
                Some(candidate)
            } else {
                None
            }
        },
        |_| None,
    )
}

/// The names every node matching this pattern carries — the label
/// expression's positive base ([`LabelExpr::positive_base_labels`]), the
/// retained list's names when the pattern carries no expression: the
/// entailment vocabulary of both label folds, never a complete
/// requirement a fold may narrow a mixed expression to.
fn base_names(n: &NodePattern) -> Vec<SmallName> {
    n.label_expr.as_ref().map_or_else(
        || n.label_names().cloned().collect(),
        LabelExpr::positive_base_labels,
    )
}

/// The label requirement's `And` spine — the expression's own items for
/// a chain (grouped and flat alike), the sole expression for any other
/// shape, the `names` as plain leaves for a pattern that carries its
/// requirement as a list — the one rebuild base both label folds
/// conjoin onto: appending a leaf never rewrites the leaves already
/// there, so a negation, disjunction, wildcard or dynamic operand
/// survives a fold verbatim.
fn label_spine(expr: Option<LabelExpr>, names: &[SmallName]) -> Vec<LabelExpr> {
    match expr {
        Some(LabelExpr::And(items)) => items,
        Some(other) => vec![other],
        None => names.iter().cloned().map(LabelExpr::Label).collect(),
    }
}

/// The retained label list of a rebuilt requirement — its positive
/// base, each name beside the token the pattern already resolved for
/// it. A name the old list did not spell (a label folded in from the
/// WHERE: resolution ran before this rewrite and no resolver is in
/// scope here) has no token yet, so consumers look it up by name
/// (`Token::Unresolved`).
fn retained(expr: &LabelExpr, tokens: &[NamedToken<LabelId>]) -> Vec<NamedToken<LabelId>> {
    expr.positive_base_labels()
        .into_iter()
        .map(|name| name.with_str(|text| relate_ir::named_token(tokens, text)))
        .collect()
}

/// The fold write-back both label folds share: the retained token list
/// is taken once, the rebuilt spine is partitioned into its canonical
/// order — plain operands first, the `Or` subtrees moved to the tail,
/// one stable partition at the one install site — and the spine
/// becomes the node's label expression through the one arity
/// constructor ([`LabelExpr::conjunction`]: a lone item never
/// re-emerges as `And([A])`), and the retained list is rederived from
/// the new expression's positive base — one spelling of the install,
/// so the two folds' write-backs cannot drift apart.
///
/// The canonical confluence: the requirement's plain operands
/// precede its `Or` subtrees however the folds ran and whatever
/// order the pattern spelled (`WHERE (p:A OR p:B) AND p:C` folding
/// the `Or` first composes `And([C, Or([A, B])])` exactly as the
/// reverse order does), so the arm extraction's documented shape is
/// the only spelling a fold builds. A negation, wildcard or
/// dynamic operand is not an `Or` subtree and keeps its place: the
/// canonical order is the arm extraction's, never a general
/// reshuffle.
///
/// The spine is never empty: `label_spine` yields at least the
/// requirement's own item for every requirement a fold targets, and
/// each fold appends the operand it folds — the constructor's `None`
/// (an empty requirement) is a decline no fold's input can produce.
fn commit_spine(n: &mut NodePattern, spine: Vec<LabelExpr>) {
    let tokens = std::mem::take(&mut n.labels);
    let mut ors = Vec::new();
    let mut items = Vec::with_capacity(spine.len());
    for item in spine {
        if matches!(item, LabelExpr::Or(_)) {
            ors.push(item);
        } else {
            items.push(item);
        }
    }
    items.append(&mut ors);
    let expr = LabelExpr::conjunction(items)
        .expect("a fold's rebuilt spine is never empty (commit_spine)");
    n.labels = retained(&expr, &tokens);
    n.label_expr = Some(expr);
}

/// Fold a static label disjunction on an introduced, unbound variable
/// into the pattern node's label expression: the folded `Or` joins the
/// requirement's `And` spine — the pattern's own leaves ahead of it,
/// kept verbatim — and the retained list is rederived as the new
/// expression's positive base. Semantics-preserving for every
/// statement — the pattern matcher evaluates `label_expr` per
/// candidate exactly as the WHERE predicate evaluated it per row — and
/// it is what lets the seek arm later serve the disjunction from
/// per-label indexes instead of a full scan.
fn add_label_disjunction(
    patterns: &mut [PathPattern],
    var: &SmallName,
    disjuncts: &[SmallName],
) -> bool {
    try_fold_node(patterns, var, |n| {
        // One disjunct the node is guaranteed to carry — a name of the
        // requirement's positive base, which every matching node has —
        // makes the whole `Or` always true under the node's own
        // requirement, and the predicate folds away entirely (the
        // polarity inverts from the conjunction fold's per-member
        // skip).
        let base = base_names(n);
        if disjuncts.iter().any(|d| base.contains(d)) {
            return true;
        }
        // A requirement that already carries a disjunction declines
        // the fold: conjoining this `Or` onto it composes a DNF (an
        // `And` of several `Or`s) the arm classifier declines, losing
        // the per-arm serve the requirement's one `Or` already carries
        // — `WHERE (p:A OR p:B) AND (p:C OR p:D)` folding both
        // conjuncts is the class (REL8-2704 review), read through the
        // model's own spelling
        // ([`LabelExpr::carries_disjunction`], homed beside the
        // classifier it is defined against). A mixed requirement — a
        // negation beside plain labels — folds: its serve stays the
        // base-keyed superset the per-candidate check narrows, so the
        // decline is the second-`Or` shape, never the negation. The
        // predicate stays in the `WHERE` clause, evaluated per row
        // exactly as before, and the first fold's serve survives.
        if n.label_expr
            .as_ref()
            .is_some_and(LabelExpr::carries_disjunction)
        {
            return false;
        }
        let or = LabelExpr::Or(disjuncts.iter().cloned().map(LabelExpr::Label).collect());
        let spine = label_spine(n.label_expr.take(), &base);
        commit_spine(n, spine.into_iter().chain([or]).collect());
        true
    })
}

fn eq_prop(expr: &Expr) -> Option<(SmallName, NamedToken<PropKeyId>, Expr)> {
    let Expr::Binary {
        op: BinaryOp::Eq,
        left,
        right,
    } = expr
    else {
        return None;
    };
    // Eq is operand-symmetric — no op to mirror, so only the shared
    // side-selection core applies.
    // The recognizer keeps the key beside its plan-resolved token; the
    // pair is cloned to owned at this one construction.
    relate_ir::orient_side(relate_ir::var_prop_named, left, right)
        .map(|((v, k), other)| (v.clone(), k, other.clone()))
}

fn add_labels(patterns: &mut [PathPattern], var: &SmallName, labels: &[SmallName]) -> bool {
    try_fold_node(patterns, var, |n| {
        // The rebuild conjoins the folded labels onto the requirement's
        // `And` spine and keeps every leaf it did not add, so it is
        // faithful for a mixed requirement exactly as for a static one
        // — rebuilding from the folded names alone is what once
        // narrowed `MATCH (n:A|B) WHERE n:C` to `(:C)`. A folded label
        // already in the requirement's positive base is entailed and
        // skipped; when every folded label is, the requirement stands
        // unchanged and the predicate folds away.
        let mut base = base_names(n);
        let mut spine = label_spine(n.label_expr.take(), &base);
        // Each folded leaf appends — the same write the disjunction
        // fold's `Or` takes — and `commit_spine`'s partition restores
        // the canonical order (plain operands first, `Or` subtrees to
        // the tail), so neither fold hand-maintains a cursor.
        for label in labels {
            if !base.contains(label) {
                base.push(label.clone());
                spine.push(LabelExpr::Label(label.clone()));
            }
        }
        commit_spine(n, spine);
        true
    })
}

fn add_prop(
    patterns: &mut [PathPattern],
    var: &SmallName,
    key: NamedToken<PropKeyId>,
    val: Expr,
) -> bool {
    try_fold_element(
        patterns,
        var,
        |node| {
            let mut candidate = node.clone();
            if merge_prop_map(
                &mut candidate.properties,
                &mut candidate.prop_keys,
                key.clone(),
                val.clone(),
            ) {
                Some(candidate)
            } else {
                None
            }
        },
        |rel| {
            let mut candidate = rel.clone();
            if merge_prop_map(
                &mut candidate.properties,
                &mut candidate.prop_keys,
                key.clone(),
                val.clone(),
            ) {
                Some(candidate)
            } else {
                None
            }
        },
    )
}

/// Fold one `var.key = val` conjunct into the element's property map;
/// `true` means folded (the caller drops it from the WHERE). A map that
/// already carries `key` keeps the conjunct in the WHERE instead: the map
/// holds one value per key, and dropping the conjunct silently discarded a
/// conflicting predicate — `MATCH (n {p: 1}) WHERE n.p = 2` matched `p = 1`
/// (LABS-1086 review; Neo4j matches nothing).
fn merge_prop_map(
    slot: &mut Option<Expr>,
    keys: &mut Vec<NamedToken<PropKeyId>>,
    key: NamedToken<PropKeyId>,
    val: Expr,
) -> bool {
    let name = key.0.to_string();
    match slot {
        Some(Expr::Map(pairs)) => {
            if pairs.iter().any(|(k, _)| k == &name) {
                return false;
            }
            pairs.push((name, val));
            keys.push(key);
            true
        }
        None => {
            *slot = Some(Expr::Map(vec![(name, val)]));
            keys.push(key);
            true
        }
        Some(_) => false,
    }
}

/// Whether `path` is a plain, compact, fixed-length, non-GPM path pattern
/// eligible for `WITH`-erasure and comma-chain splicing (`REL8-2351`).
pub(crate) fn is_plain_fixed_compact_pattern(path: &PathPattern) -> bool {
    !path.has_path_name()
        && !path.is_shortest_path_function
        && !path.needs_gpm()
        && path.all_rels_plain_single()
}

/// Extract `(patterns, match_mode)` from a plain, unhinted, non-optional,
/// non-`SEARCH` `MATCH` clause with at least one pattern.
pub(crate) fn plain_unhinted_match(
    clause: &Clause,
) -> Option<(&[PathPattern], relate_ir::MatchMode)> {
    let Clause::Match {
        optional: false,
        patterns,
        match_mode,
        using_index,
        using_join,
        search: None,
        ..
    } = clause
    else {
        return None;
    };
    if patterns.is_empty() || !using_index.is_empty() || !using_join.is_empty() {
        return None;
    }
    Some((patterns, *match_mode))
}

#[cfg(test)]
#[path = "rewrite_tests.rs"]
mod rewrite_tests;
