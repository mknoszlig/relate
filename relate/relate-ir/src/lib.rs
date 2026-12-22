#![forbid(unsafe_code)]

mod aggregates;
mod ast;
mod expr_safety;
mod narrowing;
mod recognize;
mod search;
mod walk;
mod walk_query;
#[cfg(feature = "fuzz-counters")]
mod work_counter;

pub use aggregates::{
    aggregate_arity, classify_aggregate, is_agg_call, is_agg_expr, is_agg_fn, AggregateArity,
    AggregateKind, AGGREGATES, SINGLE_INPUT_AGGREGATES,
};
pub use ast::*;
pub use expr_safety::{
    bare_node_constraints_cannot_raise, cannot_fail_over_node, cannot_raise_over,
    collect_safe_element_vars, element_constraints_cannot_raise, id_call_variable,
    is_boolean_prop_predicate, is_literal_expr, property_root_variable, where_cannot_fail,
    where_cannot_fail_over_vars, BindingKinds,
};
// `var_prop` and `var_prop_owned` are re-exported by `pub use ast::*`
// above: they are pure `Expr`-shape recognizers and live in `ast`
// beside the type they recognize (one-way dependency, `recognize` ->
// `ast`).
pub use narrowing::{
    classify_label_expr, collect_equality_pinned_props, expr_references_var,
    node_pattern_narrowing, path_has_local_narrowing, predicate_narrows_var, rel_pattern_narrowing,
    rhs_disqualifies_unique_key, unique_key_node_labels_and_props, LabelNarrowing,
};
pub use recognize::{
    flip_cmp, identity_comparison, identity_form, is_complete_key, is_key, is_not_null_guard,
    key_of, orient, orient_side, rejects_null_property, var_key_side, IdentityForm,
};
pub use search::*;
pub use walk::{
    all_correlated_vars_satisfy, all_vars_satisfy, control_to_result, each_element_binding_name,
    each_group_binding_name, expr_row_vars, expr_vars, label_expr_vars,
    map_projection_shorthand_names, mentions_any_variable, path_defers_qpp_predicates,
    path_pattern_mentions, path_pattern_vars, qpp_predicate_split, qpp_predicates, references_any,
    result_to_control, root_variable, single_var_of, single_var_of_besides,
    try_for_each_scope_child, try_map_scope_children, walk_scope_children, ChildScope,
    QppPredicateSplit,
};
pub use walk_query::{
    any_pattern_payload, call_scope_imports, clause_patterns, clause_read_var_names,
    clause_read_vars, correlated_reads, exists_outer_vars, for_each_payload_field,
    pattern_anchor_variables, pattern_node_anchor_variables, patterns_share_an_anchor,
    query_any_value_def, subquery_outer_refs, try_for_each_pattern_expr, walk_clauses,
    walk_clauses_value_defs, walk_clauses_with, walk_clauses_with_roles, walk_pattern_elements,
    walk_pattern_payloads, walk_query, walk_query_with, walk_value_clauses, ClausePhase,
    ClauseVisitor, ExprRole, OuterRefs, PatternPayload, QueryPhase, WalkDescent,
};
#[cfg(feature = "fuzz-counters")]
#[doc(hidden)]
pub use work_counter::{reset_visits, visits};
