//! `safe_mode.rs`'s unit tests, a child of it so they keep its private
//! items in scope.

use crate::validate::StatementPolicy;

// --- LABS-680 (ADR-0477) safe-mode shape rules ---

fn safe(policy: StatementPolicy) -> StatementPolicy {
    StatementPolicy {
        safe_mode: true,
        ..policy
    }
}

fn parse_and_lower_safe(query: &str) -> Result<(), String> {
    admit_with_keys(query, &[])
}

#[test]
fn safe_mode_refuses_a_new_named_node_without_a_label() {
    for query in ["CREATE (n)", "MERGE (n) RETURN 1"] {
        let error = parse_and_lower_safe(query).unwrap_err();
        assert!(error.contains("SafeModeViolation"), "{query}: {error}");
        assert!(error.contains("without a label"), "{query}: {error}");
        assert!(
            error.contains("This is a policy, not a database limit"),
            "{query}: {error}"
        );
    }
    // The relationship-only anonymous form the TCK uses is exempt.
    for query in ["CREATE ()-[r:X]->()", "MATCH (a) CREATE (a)-[r:X]->()"] {
        parse_and_lower_safe(query).unwrap_or_else(|e| panic!("{query} must be admitted: {e}"));
    }
    // A labeled new node is the remedy and is admitted.
    parse_and_lower_safe("CREATE (n:Person)").expect("a labeled new node is admitted");
}

/// The binding set is the LIVE scope, not an additive union: a `WITH`
/// drops the old binding, so `CREATE (n)` afterwards creates a new
/// label-less node and must be refused.
#[test]
fn safe_mode_refuses_a_label_less_node_after_with_dropped_the_binding() {
    for query in [
        "MATCH (n) WITH 1 AS x CREATE (n)",
        "MATCH (n) WITH n AS m CREATE (n)",
    ] {
        let error = parse_and_lower_safe(query).unwrap_err();
        assert!(error.contains("SafeModeViolation"), "{query}: {error}");
        assert!(error.contains("without a label"), "{query}: {error}");
    }
    // `WITH *` keeps the binding, so a bound endpoint stays exempt.
    parse_and_lower_safe("MATCH (a) WITH * CREATE (a)-[:X]->(:B)")
        .expect("WITH * keeps the binding");
}

/// A `WITH` does not make a may-be-null `OPTIONAL MATCH` binding (or an
/// `UNWIND` alias) node-safe: the executor creates a new node for a
/// null/non-node binding, so the label-less CREATE is still refused.
#[test]
fn safe_mode_refuses_a_label_less_node_over_a_reprojected_non_node_binding() {
    for query in [
        "OPTIONAL MATCH (o) WITH o CREATE (o)-[:X]->()",
        "UNWIND [1, 2] AS x CREATE (x)-[:X]->()",
        // A relationship variable is not a node.
        "MATCH ()-[r:X]->() CREATE (r)-[:Y]->()",
    ] {
        let error = parse_and_lower_safe(query).unwrap_err();
        assert!(error.contains("SafeModeViolation"), "{query}: {error}");
        assert!(error.contains("without a label"), "{query}: {error}");
    }
}

/// An inline subquery binds the names its final projection returns, so a
/// CREATE over such a name is exempt like any other bound endpoint.
#[test]
fn safe_mode_exempts_a_name_bound_by_an_inline_subquery() {
    parse_and_lower_safe("CALL { MATCH (n:Person) RETURN n AS m LIMIT 5 } CREATE (m)-[:X]->(:B)")
        .expect("a name bound by the subquery's RETURN is in scope");
    // An `OPTIONAL CALL` export may be null, so it stays unbound.
    let error = parse_and_lower_safe(
        "MATCH (a) OPTIONAL CALL (a) { RETURN a AS m LIMIT 5 } CREATE (m)-[:X]->(:B)",
    )
    .unwrap_err();
    assert!(error.contains("SafeModeViolation"), "{error}");
    assert!(error.contains("without a label"), "{error}");
    // A non-node export is not node-safe either.
    let error = parse_and_lower_safe("CALL { RETURN 1 AS m } CREATE (m)-[:X]->()").unwrap_err();
    assert!(error.contains("SafeModeViolation"), "{error}");
    assert!(error.contains("without a label"), "{error}");
}

/// An `OPTIONAL MATCH` binding may be null, so it does not prove the
/// variable names an existing node; a label-less CREATE over it is
/// refused.
#[test]
fn safe_mode_refuses_a_label_less_node_over_an_optional_match_binding() {
    let error = parse_and_lower_safe("OPTIONAL MATCH (n) CREATE (n)").unwrap_err();
    assert!(error.contains("SafeModeViolation"), "{error}");
    assert!(error.contains("without a label"), "{error}");
}

#[test]
fn safe_mode_refuses_an_unbounded_read() {
    for query in [
        "MATCH (n) RETURN n",
        "MATCH (n) WITH n RETURN n",
        "MATCH (n) RETURN collect(n)",
        "MATCH (n) RETURN collect(n) AS ns",
        // An earlier projection does not bound a later MATCH.
        "WITH 1 AS x MATCH (n) RETURN n",
        "MATCH (n) WITH count(n) AS c MATCH (m) RETURN m",
    ] {
        let error = parse_and_lower_safe(query).unwrap_err();
        assert!(error.contains("SafeModeViolation"), "{query}: {error}");
        assert!(error.contains("unbounded read"), "{query}: {error}");
        assert!(error.contains("LIMIT"), "{query}: {error}");
    }
    // collect() is named as not counting toward the exemption.
    let error = parse_and_lower_safe("MATCH (n) RETURN collect(n)").unwrap_err();
    assert!(error.contains("collect()"), "{error}");
    // Legitimate bounded forms pass.
    for query in [
        "MATCH (n) RETURN n LIMIT 10",
        "MATCH (n) RETURN count(n)",
        "MATCH (n) RETURN count(n), sum(n.x)",
        // An earlier reducing projection already bounds the stream.
        "MATCH (n) WITH count(n) AS c RETURN c",
        // A LIMIT on the immediately-preceding projection bounds it too.
        "MATCH (n) WITH n LIMIT 5 RETURN n",
        // A write tail is not a read (the whole-store form is ADR-0849's).
        "MATCH (n:Temp) SET n.seen = true",
        "MATCH (n:Temp) DELETE n",
        "MATCH (n) WITH n SET n.seen = true",
        "MATCH (n) WITH n LIMIT 5 RETURN n LIMIT 5",
        "WITH 1 AS n RETURN n",
        "RETURN 1",
        "SHOW INDEXES",
    ] {
        parse_and_lower_safe(query).unwrap_or_else(|e| panic!("{query} must be admitted: {e}"));
    }
}

/// A pattern comprehension in the projection is a whole-graph read with
/// no `MATCH` clause; safe mode bounds it like any other read.
#[test]
fn safe_mode_refuses_a_bare_pattern_comprehension_read() {
    for query in [
        "RETURN [(:Person)-[:KNOWS]->(m) | m] AS ms",
        "RETURN size([(:Person)-[:KNOWS]->(m) | m])",
        // The comprehension in an intermediate projection fans out too.
        "WITH [(:Person)-[:KNOWS]->(m) | m] AS ms RETURN ms",
        // ... as does one in an UNWIND source.
        "UNWIND [(:Person)-[:KNOWS]->(m) | m] AS ms RETURN ms",
        // ... or in a WHERE/ORDER BY expression.
        "WITH 1 AS x WHERE size([(:Person)-[:KNOWS]->(m) | m]) > 0 RETURN x",
    ] {
        let error = parse_and_lower_safe(query).unwrap_err();
        assert!(error.contains("SafeModeViolation"), "{query}: {error}");
        assert!(error.contains("unbounded read"), "{query}: {error}");
    }
    // A LIMIT bounds it, like any other read.
    parse_and_lower_safe("RETURN [(:Person)-[:KNOWS]->(m) | m] AS ms LIMIT 5")
        .expect("a LIMIT bounds the read");
}

/// A statement ending in `CALL { ... }` takes its result from the
/// subquery's `RETURN` (ADR-0210); with a `MATCH` in the outer body and
/// no `LIMIT`, it is still an unbounded read.
#[test]
fn safe_mode_refuses_an_unbounded_read_through_a_trailing_subquery() {
    let error = parse_and_lower_safe("MATCH (n) CALL { WITH n RETURN n }").unwrap_err();
    assert!(error.contains("SafeModeViolation"), "{error}");
    assert!(error.contains("unbounded read"), "{error}");
    // A LIMIT inside the subquery does NOT bound it: the subquery runs
    // once per outer row.
    let error = parse_and_lower_safe("MATCH (n) CALL (n) { RETURN n AS m LIMIT 5 }").unwrap_err();
    assert!(error.contains("SafeModeViolation"), "{error}");
    assert!(error.contains("unbounded read"), "{error}");
}

/// The collect() detection reaches into list literals, CASE arms and
/// comprehensions: a hidden collect() still buffers every row, so a
/// sibling reducing aggregate must not exempt it.
#[test]
fn safe_mode_refuses_a_collect_nested_in_an_expression() {
    for query in [
        "MATCH (n) RETURN count(n), [x IN collect(n) | x]",
        "MATCH (n) RETURN count(n), size(collect(n))",
        "MATCH (n) RETURN count(n), CASE WHEN true THEN collect(n) ELSE [] END",
    ] {
        let error = parse_and_lower_safe(query).unwrap_err();
        assert!(error.contains("SafeModeViolation"), "{query}: {error}");
        assert!(error.contains("collect()"), "{query}: {error}");
    }
}

/// A grouping key beside a reducing aggregate is still one row per
/// distinct key — unbounded.
#[test]
fn safe_mode_refuses_a_grouping_key_beside_a_reducing_aggregate() {
    for query in [
        "MATCH (n) RETURN n, count(*)",
        "MATCH (n) RETURN n.x, count(*)",
        "MATCH (n) RETURN n, sum(n.x)",
    ] {
        let error = parse_and_lower_safe(query).unwrap_err();
        assert!(error.contains("SafeModeViolation"), "{query}: {error}");
        assert!(error.contains("unbounded read"), "{query}: {error}");
        // The remedy names the grouping key, not "return an aggregate",
        // which the statement already did.
        assert!(error.contains("grouping key"), "{query}: {error}");
        assert!(
            error.contains("one row per distinct key"),
            "{query}: {error}"
        );
    }
    // All-aggregate (or constant) projections reduce to one row per group.
    for query in [
        "MATCH (n) RETURN count(n), sum(n.x)",
        "MATCH (n) RETURN count(*) AS c, 1 AS one",
    ] {
        parse_and_lower_safe(query).unwrap_or_else(|e| panic!("{query} must be admitted: {e}"));
    }
}

/// The aggregate exemption is per item: a `collect()` beside a reducing
/// aggregate still returns the whole group and is refused.
#[test]
fn safe_mode_refuses_collect_beside_a_reducing_aggregate() {
    for query in [
        "MATCH (n) RETURN count(n), collect(n)",
        "MATCH (n) RETURN collect(n), count(*)",
        "MATCH (n) RETURN sum(n.x), collect(n.x) AS xs",
    ] {
        let error = parse_and_lower_safe(query).unwrap_err();
        assert!(error.contains("SafeModeViolation"), "{query}: {error}");
        assert!(error.contains("collect()"), "{query}: {error}");
    }
    for query in [
        "MATCH (n) RETURN count(n)",
        "MATCH (n) RETURN count(n), sum(n.x)",
    ] {
        parse_and_lower_safe(query).unwrap_or_else(|e| panic!("{query} must pass: {e}"));
    }
}

#[test]
fn safe_mode_off_admits_every_shape() {
    for query in [
        "CREATE (n)",
        "MATCH (n) RETURN n",
        "MATCH (n) RETURN collect(n)",
    ] {
        crate::parse_and_lower(query)
            .unwrap_or_else(|e| panic!("{query} must be admitted without safe mode: {e}"));
    }
}

// --- what counts as a graph read, and which lookups are exempt ---

fn unique_key(label: &str, properties: &[&str]) -> crate::validate::UniqueNodeKey {
    crate::validate::UniqueNodeKey {
        label: label.into(),
        properties: properties.iter().map(|p| (*p).to_string()).collect(),
    }
}

/// Parse and lower `query` under safe mode with `keys` as the store's active
/// node uniqueness / node-key constraints.
fn admit_with_keys(query: &str, keys: &[crate::validate::UniqueNodeKey]) -> Result<(), String> {
    let mut policy = safe(StatementPolicy::default());
    policy.unique_node_keys = std::sync::Arc::from(keys.to_vec());
    crate::parse_and_lower_statement_with_policy(
        query,
        relate_core::PreviewFeatures::none(),
        policy,
    )
    .map(|_| ())
    .map_err(|error| error.to_string())
}

fn assert_refused(result: Result<(), String>, query: &str, shape: &str) {
    let error = result.expect_err(query);
    assert!(error.contains("SafeModeViolation"), "{query}: {error}");
    assert!(error.contains(shape), "{query}: {error}");
}

fn assert_unbounded_read(result: Result<(), String>, query: &str) {
    assert_refused(result, query, "an unbounded read");
}

/// A statement with no `MATCH` and no pattern comprehension reads no graph,
/// so the unbounded-read rule has nothing to bound.
#[test]
fn safe_mode_admits_a_statement_that_reads_no_graph() {
    for query in [
        "RETURN 1",
        "UNWIND [1, 2, 3] AS x RETURN x",
        "UNWIND range(1, 5) AS i RETURN i, i * 2 AS twice",
        "WITH 1 AS x RETURN x",
        "WITH [1, 2] AS xs UNWIND xs AS x RETURN x ORDER BY x",
    ] {
        parse_and_lower_safe(query).unwrap_or_else(|e| panic!("{query} must be admitted: {e}"));
    }
}

/// A pattern comprehension reads the whole graph wherever it sits, and only
/// a `LIMIT` bounds it: a reducing aggregate beside it does not. One query
/// per clause and position that can carry one.
#[test]
fn safe_mode_refuses_a_pattern_comprehension_in_every_clause_that_can_carry_one() {
    for query in [
        "MATCH (n) SET n.c = size([(n)-->(m) | m]) RETURN count(*) AS c",
        "MATCH (n) MERGE (m:X {k: 1}) ON CREATE SET m.c = size([(n)-->(q) | q]) RETURN count(*) AS c",
        "MATCH (n) DELETE [(n)-->(m) | m][0] RETURN count(*) AS c",
        "MATCH (n) FOREACH (x IN [(n)-->(m) | m] | SET x.a = 1) RETURN count(*) AS c",
        "MATCH (n) CALL db.labels(size([(n)-->(m) | m])) YIELD label RETURN count(*) AS c",
        "MATCH (n) CALL db.labels() YIELD label WHERE size([(n)-->(m) | m]) > 0 RETURN count(*) AS c",
        "UNWIND [(a)-->(b) | b] AS x RETURN count(*) AS c",
        "MATCH (n) WITH size([(n)-->(m) | m]) AS c RETURN count(*) AS d",
        "MATCH (n) WITH count(*) AS c WHERE size([()-->() | 1]) > 0 RETURN c",
        "MATCH (n) WITH count(*) AS c ORDER BY size([()-->() | 1]) RETURN c",
        "MATCH (n) RETURN count(*) AS c ORDER BY size([(n)-->(m) | m])",
    ] {
        assert_refused(
            parse_and_lower_safe(query),
            query,
            "a pattern comprehension reads the whole graph",
        );
    }
}

/// A body whose last projection is a `WITH` is still a projection to bound.
#[test]
fn safe_mode_bounds_a_body_that_ends_in_a_with() {
    assert_unbounded_read(parse_and_lower_safe("MATCH (n) WITH n"), "MATCH (n) WITH n");
}

#[test]
fn safe_mode_exempts_a_lookup_pinned_by_every_property_of_a_unique_key() {
    let email = [unique_key("Person", &["email"])];
    for query in [
        "MATCH (n:Person {email: 'a'}) RETURN n",
        "MATCH (n:Person {email: $e}) RETURN n",
        "MATCH (n:Person) WHERE n.email = 'a' RETURN n",
        "MATCH p = (n:Person {email: 'a'}) RETURN p",
    ] {
        admit_with_keys(query, &email).unwrap_or_else(|e| panic!("{query} must be admitted: {e}"));
        // Without the constraint the same statement is an unbounded read.
        assert_unbounded_read(parse_and_lower_safe(query), query);
    }
}

#[test]
fn safe_mode_does_not_exempt_a_lookup_the_key_does_not_pin() {
    let email = [unique_key("Person", &["email"])];
    for query in [
        // Another property, another label, no label, no property at all.
        "MATCH (n:Person {name: 'a'}) RETURN n",
        "MATCH (n:Other {email: 'a'}) RETURN n",
        "MATCH (n {email: 'a'}) RETURN n",
        "MATCH (n:Person) RETURN n",
        // A disjunction can match two keys.
        "MATCH (n:Person) WHERE n.email = 'a' OR n.email = 'b' RETURN n",
        // More than one node or pattern can return more than one row.
        "MATCH (n:Person {email: 'a'})-[:K]->(m) RETURN m",
        "MATCH (n:Person {email: 'a'}), (m:Person {email: 'b'}) RETURN n",
        "MATCH (n:Person {email: 'a'}) MATCH (m:Person {email: 'b'}) RETURN n",
        // A clause that multiplies rows.
        "UNWIND [1, 2] AS x MATCH (n:Person {email: 'a'}) RETURN n",
        "MATCH (n:Person {email: 'a'}) CALL db.labels() YIELD label RETURN n",
        "MATCH (n:Person {email: 'a'}) CALL { MATCH (m) RETURN m LIMIT 1 } RETURN n",
        "LOAD CSV FROM 'file:///x.csv' AS row MATCH (n:Person {email: 'a'}) RETURN n",
    ] {
        assert_unbounded_read(admit_with_keys(query, &email), query);
    }
}

#[test]
fn safe_mode_reads_a_composite_key_as_all_of_its_properties() {
    let key = [unique_key("Person", &["first", "last"])];
    admit_with_keys("MATCH (n:Person {first: 'a', last: 'b'}) RETURN n", &key)
        .expect("every property pinned");
    assert_unbounded_read(
        admit_with_keys("MATCH (n:Person {first: 'a'}) RETURN n", &key),
        "one of two properties pinned",
    );
}

#[test]
fn safe_mode_consults_every_key_not_just_the_first() {
    let keys = [
        unique_key("Other", &["x"]),
        unique_key("Person", &[]),
        unique_key("Person", &["email"]),
    ];
    admit_with_keys("MATCH (n:Person {email: 'a'}) RETURN n", &keys)
        .expect("the third key pins the lookup");
}

#[test]
fn safe_mode_ignores_a_key_with_no_properties() {
    // A constraint with no properties pins nothing: it exempts no statement.
    let empty = [unique_key("Person", &[])];
    assert_unbounded_read(
        admit_with_keys("MATCH (n:Person) RETURN n", &empty),
        "a key with no properties",
    );
}
/// Every expression slot a clause carries, with `{pc}` standing for a pattern
/// comprehension and `{plain}` for a comprehension-free expression of the
/// same type. The aggregate that closes each statement would exempt it from
/// the bounded-read rule were the comprehension not counted as a graph read.
const COMPREHENSION_SLOTS: &[(&str, &str)] = &[
    ("RETURN item", "MATCH (n) RETURN count(*) AS c, {pc} AS x"),
    (
        "RETURN GROUP BY",
        "MATCH (n) RETURN count(*) AS c GROUP BY {pc}",
    ),
    (
        "RETURN ORDER BY",
        "MATCH (n) RETURN count(*) AS c ORDER BY {pc}",
    ),
    (
        "RETURN DISTINCT item",
        "MATCH (n) RETURN DISTINCT {pc} AS x",
    ),
    ("WITH item", "MATCH (n) WITH {pc} AS x RETURN count(*) AS c"),
    (
        "WITH GROUP BY",
        "MATCH (n) WITH count(*) AS c GROUP BY {pc} RETURN c",
    ),
    (
        "WITH WHERE",
        "MATCH (n) WITH count(*) AS c WHERE {pc} > 0 RETURN c",
    ),
    (
        "MATCH WHERE",
        "MATCH (n) WHERE {pc} > 0 RETURN count(*) AS c",
    ),
    (
        "MATCH property map",
        "MATCH (n {a: {pc}}) RETURN count(*) AS c",
    ),
    (
        "second MATCH WHERE",
        "MATCH (n) MATCH (k) WHERE {pc} > 0 RETURN count(*) AS c",
    ),
    (
        "OPTIONAL MATCH WHERE",
        "MATCH (n) OPTIONAL MATCH (k) WHERE {pc} > 0 RETURN count(*) AS c",
    ),
    (
        "CREATE property",
        "MATCH (n) CREATE (:X {a: {pc}}) RETURN count(*) AS c",
    ),
    (
        "MERGE property",
        "MATCH (n) MERGE (:X {a: {pc}}) RETURN count(*) AS c",
    ),
    ("SET value", "MATCH (n) SET n.a = {pc} RETURN count(*) AS c"),
    (
        "DELETE",
        "MATCH (n) DELETE head([(n)-->(m) | m]) RETURN count(*) AS c",
    ),
    (
        "UNWIND source",
        "MATCH (n) UNWIND [(n)-->(m) | m] AS x RETURN count(*) AS c",
    ),
    (
        "FOREACH source",
        "MATCH (n) FOREACH (x IN [(n)-->(m) | m] | SET x.a = 1) RETURN count(*) AS c",
    ),
    (
        "FOREACH body",
        "MATCH (n) FOREACH (x IN [1] | SET n.a = {pc}) RETURN count(*) AS c",
    ),
    (
        "CASE arm",
        "MATCH (n) RETURN count(CASE WHEN true THEN {pc} ELSE 0 END) AS c",
    ),
    (
        "CASE test",
        "MATCH (n) RETURN count(CASE WHEN {pc} > 0 THEN 1 ELSE 0 END) AS c",
    ),
    (
        "list comprehension body",
        "MATCH (n) RETURN count([x IN [1] | {pc}]) AS c",
    ),
    (
        "list comprehension filter",
        "MATCH (n) RETURN count([x IN [1] WHERE {pc} > 0 | x]) AS c",
    ),
    (
        "reduce body",
        "MATCH (n) RETURN count(reduce(a = 0, x IN [1] | a + {pc})) AS c",
    ),
    (
        "map projection",
        "MATCH (n) RETURN count(n {.a, b: {pc}}) AS c",
    ),
    ("map literal", "MATCH (n) RETURN count({b: {pc}}) AS c"),
    (
        "quantifier predicate",
        "MATCH (n) RETURN count(any(x IN [1] WHERE {pc} > 0)) AS c",
    ),
    (
        "EXISTS subquery",
        "MATCH (n) RETURN count(EXISTS { MATCH (k) WHERE {pc} > 0 }) AS c",
    ),
    (
        "CALL subquery body",
        "MATCH (n) CALL { WITH n RETURN {pc} AS x } RETURN count(*) AS c",
    ),
    (
        "CALL argument",
        "MATCH (n) CALL db.labels({pc}) YIELD label RETURN count(*) AS c",
    ),
    (
        "CALL WHERE",
        "MATCH (n) CALL db.labels() YIELD label WHERE {pc} > 0 RETURN count(*) AS c",
    ),
    (
        "UNION arm",
        "MATCH (n) RETURN count(*) AS c UNION MATCH (n) RETURN count({pc}) AS c",
    ),
    (
        "SHOW WHERE",
        "SHOW PROCEDURES YIELD name WHERE {pc} > 0 RETURN count(*) AS c",
    ),
];

const PATTERN_COMPREHENSION: &str = "size([(n)-->(m) | m])";

#[test]
fn safe_mode_refuses_a_pattern_comprehension_in_every_expression_slot() {
    for (slot, template) in COMPREHENSION_SLOTS {
        let query = template.replace("{pc}", PATTERN_COMPREHENSION);
        let error = parse_and_lower_safe(&query).expect_err(&query);
        assert!(
            error.contains("SafeModeViolation"),
            "{slot}: {query}: {error}"
        );
        assert!(
            error.contains("a pattern comprehension reads the whole graph"),
            "{slot}: {query}: {error}"
        );
    }
}

#[test]
fn safe_mode_admits_the_same_slots_without_the_comprehension() {
    // The negative control: the aggregate's exemption still applies to a
    // statement whose slots carry plain expressions.
    for (slot, template) in COMPREHENSION_SLOTS {
        let query = template
            .replace("{pc}", "n.a")
            .replace("[(n)-->(m) | m]", "[1]");
        let result = parse_and_lower_safe(&query);
        if let Err(error) = &result {
            // A slot whose plain form is refused for a reason of its own
            // (a type error, a bare `n` projection) is not a control.
            assert!(
                !error.contains("a pattern comprehension reads the whole graph"),
                "{slot}: {query}: {error}"
            );
        }
    }
    for query in [
        "MATCH (n) WHERE n.a > 0 RETURN count(*) AS c",
        "MATCH (n {a: 1}) RETURN count(*) AS c",
    ] {
        parse_and_lower_safe(query).unwrap_or_else(|error| panic!("{query}: {error}"));
    }
}

#[test]
fn safe_mode_refuses_a_trailing_call_body_that_starts_with_its_projection() {
    // The body's result projection is its first clause (position 0), so
    // there is no preceding `WITH` to bound it. The call runs once per
    // outer row, so its own `LIMIT` or aggregate bounds only its own run:
    // the outer `MATCH` stream stays unbounded and the statement is refused.
    for query in [
        "MATCH (n) CALL { RETURN 1 AS m }",
        "MATCH (n) CALL { RETURN 1 AS m LIMIT 5 }",
        "MATCH (n) CALL { RETURN count(*) AS m }",
    ] {
        assert_unbounded_read(parse_and_lower_safe(query), query);
    }
    // Without an outer read the same body reads no graph: admitted.
    for query in [
        "CALL { RETURN 1 AS m }",
        "UNWIND [1] AS x CALL { RETURN 1 AS m }",
    ] {
        parse_and_lower_safe(query).unwrap_or_else(|error| panic!("{query}: {error}"));
    }
}

#[test]
fn safe_mode_bounds_a_body_whose_final_projection_is_its_first_clause() {
    // A constant `WITH` at position 0 followed by a bounded subquery: one row
    // in, a bounded run out, so the statement is bounded and admitted. The
    // projection has no clause before it, so the previous-`WITH` exemption
    // cannot apply and the rule decides by the projection's own items.
    for query in [
        "WITH 1 AS x CALL { MATCH (n) RETURN n LIMIT 1 }",
        "WITH 1 AS x CALL { MATCH (n) RETURN count(*) AS c }",
    ] {
        parse_and_lower_safe(query).unwrap_or_else(|error| panic!("{query}: {error}"));
    }
    // The same shape with an unbounded subquery is refused by that subquery.
    assert_unbounded_read(
        parse_and_lower_safe("WITH 1 AS x CALL { MATCH (n) RETURN n }"),
        "WITH 1 AS x CALL { MATCH (n) RETURN n }",
    );
}

#[test]
fn safe_mode_refuses_an_aggregate_split_into_groups_by_an_explicit_key() {
    // One row per distinct key: the same result `RETURN n.name, count(*)`
    // spells with an item, which is refused, so the explicit key is too.
    for query in [
        "MATCH (n:P) RETURN count(*) AS c GROUP BY n.name",
        "MATCH (n) WITH count(*) AS c GROUP BY n.a RETURN c",
        "MATCH (n) RETURN count(*) AS c GROUP BY n.a, n.b",
        "MATCH (n) RETURN max(n.a) AS m GROUP BY n.b",
        "MATCH (n) RETURN count(*) AS c GROUP BY n.a ORDER BY c",
        "MATCH (n) RETURN n.a AS a, count(*) AS c GROUP BY ALL",
        // The final projection is itself a `WITH`.
        "MATCH (n) WITH count(*) AS c GROUP BY n.a",
    ] {
        assert_unbounded_read(parse_and_lower_safe(query), query);
    }
}

#[test]
fn safe_mode_admits_a_grouped_aggregate_that_is_still_bounded() {
    for query in [
        // A `LIMIT` bounds the groups, on the final projection or the `WITH`.
        "MATCH (n) RETURN count(*) AS c GROUP BY n.a LIMIT 5",
        "MATCH (n) WITH count(*) AS c GROUP BY n.a LIMIT 5 RETURN c",
        // A later reducing aggregate folds the groups back to one row.
        "MATCH (n) WITH count(*) AS c GROUP BY n.a RETURN count(*) AS d",
        // No key splits the rows: the empty grouping set, `ALL` over
        // aggregate-only items, a literal key, and the plain global aggregate.
        "MATCH (n) RETURN count(*) AS c GROUP BY ()",
        "MATCH (n) RETURN count(*) AS c GROUP BY ALL",
        "MATCH (n) RETURN count(*) AS c GROUP BY 1",
        "MATCH (n) RETURN count(*) AS c",
        "MATCH (n) RETURN DISTINCT count(*) AS c",
        "MATCH (n) RETURN count(*) AS c ORDER BY c",
    ] {
        parse_and_lower_safe(query).unwrap_or_else(|error| panic!("{query}: {error}"));
    }
}
