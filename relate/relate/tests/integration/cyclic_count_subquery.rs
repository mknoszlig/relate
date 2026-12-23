//! Cyclic `count { ... }` termination and parity tests (REL8-2971, ADR-0911):
//!
//! 1. Exact Cypher 25 trail counts are preserved on diamonds and small cycles.
//! 2. `count { MATCH (a)-[:R]->+(c) RETURN DISTINCT c }` terminates promptly in
//!    pair-bounded BFS on a dense cyclic graph (`K_16`).
//! 3. Bare `count { (a)-[:R]->+(c) }`, legacy `count { (a)-[:R*]->(c) }`, and
//!    zero-row filtered variants on `K_16` refuse promptly with
//!    `WalkBudgetExceeded` instead of hanging indefinitely.

use super::common::fixtures::{connection, reopened_under};
use super::common::plan::{plan, tree_metric};
use super::common::rows::{assert_rejected, err_text, run};
use super::common::values::params;
use relate::Value;

/// Build a directed `K_16` clique (16 nodes, 240 directed `:R` edges):
/// 16 distinct reachable nodes from node 0 (including self via 2-cycle), while
/// the number of distinct edge trails from node 0 exceeds `10^13`.
fn k16_connection() -> relate::Connection {
    let mut conn = connection();
    run(&mut conn, "UNWIND range(0, 15) AS i CREATE (:K {id: i})");
    run(
        &mut conn,
        "MATCH (u:K), (v:K) WHERE u.id <> v.id CREATE (u)-[:R]->(v)",
    );
    conn
}

#[test]
fn count_subquery_preserves_exact_trail_counts_on_diamond_and_small_cycle() {
    let mut conn = connection();

    // Diamond: a -> b -> c, a -> d -> c (2 distinct trails from a to c).
    run(
        &mut conn,
        "CREATE (a:N {id: 'a'}), (b:N {id: 'b'}), (c:N {id: 'c'}), (d:N {id: 'd'}), \
         (a)-[:R]->(b)-[:R]->(c), (a)-[:R]->(d)-[:R]->(c)",
    );

    let res = conn
        .query(
            "MATCH (a:N {id: 'a'}), (c:N {id: 'c'}) \
             RETURN count { (a)-[:R]->+(c) } AS trails, \
                    count { MATCH (a)-[:R]->+(c) RETURN DISTINCT c } AS distinct_c",
        )
        .unwrap();
    assert_eq!(res.rows, vec![vec![Value::Int(2), Value::Int(1)]]);

    // Small 3-cycle: x -> y -> z -> x (from x: 1 trail to y, 1 to z, 1 to x = 3 total).
    run(
        &mut conn,
        "CREATE (x:C {id: 0}), (y:C {id: 1}), (z:C {id: 2}), \
         (x)-[:E]->(y)-[:E]->(z)-[:E]->(x)",
    );
    let cyc = conn
        .query("MATCH (x:C {id: 0}) RETURN count { (x)-[:E]->+(t) } AS trails")
        .unwrap();
    assert_eq!(cyc.rows, vec![vec![Value::Int(3)]]);
}

#[test]
fn cyclic_count_subquery_distinct_stays_pair_bounded() {
    let mut conn = k16_connection();

    let distinct = conn
        .query(
            "PROFILE MATCH (a:K {id: 0}) \
             RETURN count { MATCH (a)-[:R]->+(c) RETURN DISTINCT c } AS n",
        )
        .unwrap();
    assert_eq!(distinct.rows, vec![vec![Value::Int(16)]]);
    let db_hits = tree_metric(plan(&distinct), |m| m.db_hits);
    assert!(
        db_hits < 10_000,
        "distinct cyclic count subquery must stay pair-bounded, got {db_hits} db_hits",
    );
}

#[test]
fn cyclic_unbounded_trail_explosion_refuses_with_walk_budget_exceeded() {
    let mut conn = k16_connection();

    // Bare QPP trail count.
    assert_rejected(
        &mut conn,
        "MATCH (a:K {id: 0}) RETURN count { (a)-[:R]->+(c) } AS n",
        "WalkBudgetExceeded",
    );

    // Legacy `*` variable-length trail count (`pattern_walk::walk_var_length`).
    assert_rejected(
        &mut conn,
        "MATCH (a:K {id: 0}) RETURN count { (a)-[:R*]->(c) } AS n",
        "WalkBudgetExceeded",
    );

    // Zero-row emitting variant (`WHERE c.id < 0`, a runtime-false predicate
    // that cannot be constant-folded away) proves refusal comes from the
    // edge-visit walk budget rather than an output-row memory limit.
    assert_rejected(
        &mut conn,
        "MATCH (a:K {id: 0}) RETURN count { (a)-[:R]->+(c) WHERE c.id < 0 } AS n",
        "WalkBudgetExceeded",
    );
}

#[test]
fn filtered_counted_shortest_selectors_route_by_length_on_dense_self_loops() {
    let mut conn = connection();
    run(
        &mut conn,
        "CREATE (m:M) WITH m UNWIND range(1, 10) AS i CREATE (m)-[:B {i: i}]->(m)",
    );

    // Whole-path filter `WHERE size(bs) = 1` on `SHORTEST 2` / `ANY 2` must
    // select by length class (10 hops) instead of falling back to DFS over
    // all ~10M trails on the 10-self-loop node.
    for query in [
        "MATCH p = SHORTEST 2 (m:M)-[bs:B]->*(m WHERE size(bs) = 1) \
         RETURN count(*) AS n, min(size(bs)) AS len",
        "MATCH p = ANY 2 (m:M)-[bs:B]->*(m WHERE size(bs) = 1) \
         RETURN count(*) AS n, min(size(bs)) AS len",
    ] {
        let res = conn.query(query).unwrap();
        assert_eq!(res.rows, vec![vec![Value::Int(2), Value::Int(1)]]);
    }

    // `SHORTEST 2 GROUPS` with a filter that skips length 0 and admits lengths
    // 1 (10 trails) and 2 (90 trails) returns both groups = 100 trails.
    let groups = conn
        .query(
            "MATCH p = SHORTEST 2 GROUPS (m:M)-[bs:B]->*(m WHERE size(bs) >= 1) \
             RETURN count(*) AS n, min(size(bs)) AS min_len, max(size(bs)) AS max_len",
        )
        .unwrap();
    assert_eq!(
        groups.rows,
        vec![vec![Value::Int(100), Value::Int(1), Value::Int(2)]]
    );
}

/// A counted body holds the count, not the rows it counts (ADR-0555): on
/// `K_16` node 0 starts 794,040 trails of one to five hops and 740,460 of
/// exactly five, and every spelling answers under a pool that refuses the
/// same rows collected.
#[test]
fn a_counted_match_body_never_holds_its_rows() {
    let (_dir, mut conn) = reopened_under(
        2 << 20,
        &[
            "UNWIND range(0, 15) AS i CREATE (:K {id: i})",
            "MATCH (u:K), (v:K) WHERE u.id <> v.id CREATE (u)-[:R]->(v)",
        ],
    );
    for (body, expected) in [
        ("(a)-[:R]->{1,5}(c)", 794_040),
        ("(a)-[:R*1..5]->(c)", 794_040),
        ("(c)<-[:R]-{1,5}(a)", 794_040),
        ("(a)-[:R]->{1,5}(c) WHERE c.id >= 0", 794_040),
        ("MATCH (a)-[:R]->{1,5}(c WHERE c.id >= $zero)", 794_040),
        ("(a)-[:R]->()-[:R]->()-[:R]->()-[:R]->()-[:R]->(c)", 740_460),
        ("MATCH (a)-[:R]->(b) MATCH (b)-[:R]->{1,4}(c)", 803_700),
    ] {
        let query = format!("MATCH (a:K {{id: 0}}) RETURN count {{ {body} }} AS n");
        let res = conn
            .query_with_params(&query, params(&[("zero", Value::Int(0))]))
            .unwrap_or_else(|e| panic!("{query}: {e}"));
        assert_eq!(res.rows, vec![vec![Value::Int(expected)]], "{query}");
    }
    let held =
        err_text(conn.query(
            "MATCH (a:K {id: 0}) RETURN size(COLLECT { MATCH (a)-[:R]->{1,5}(c) RETURN c })",
        ));
    assert!(
        held.contains("concurrent-logical-workspace-limit"),
        "the pool must be too small for the held rows, got: {held}"
    );
}

/// The counted fold answers what the body's rows number: the same body
/// with an explicit `RETURN` counts materialized rows, so the two agree on
/// every shape a `MATCH` can conclude, empty ones included.
#[test]
fn a_counted_match_body_agrees_with_its_materialized_rows() {
    let mut conn = connection();
    run(
        &mut conn,
        "UNWIND range(0, 5) AS i CREATE (:N {id: i, p: i % 2})",
    );
    run(
        &mut conn,
        "MATCH (u:N), (v:N) WHERE v.id > u.id CREATE (u)-[:E {w: v.id}]->(v)",
    );
    for body in [
        "MATCH (a)-[:E]->(c)",
        "MATCH (a)-[e:E]->(c) WHERE e.w > 3 OR c.p = 0",
        "MATCH (a)-[:E]->()-[:E]->(c)",
        "MATCH (a)-[:E]->+(c)",
        "MATCH (a)-[:E*0..]->(c)",
        "MATCH (a)-[:MISSING]->(c)",
        "OPTIONAL MATCH (a)-[:MISSING]->(c)",
        "OPTIONAL MATCH (a)-[:E]->(c)",
        "MATCH (c:N)",
        "MATCH (c:N), (d:N) WHERE c.id < d.id",
        "MATCH (c:N) WHERE false",
        "WITH a WHERE a.id > 2 MATCH (a)-[:E]->(c)",
        "WITH a, count(*) AS k MATCH (a)-[:E]->(c) WHERE c.id > k",
        "UNWIND [1, 2] AS x MATCH (a)-[:E]->(c {p: x - 1})",
        "MATCH p = SHORTEST 1 (a)-[:E]->+(c:N)",
        "MATCH (a)-[:E]->(b) MATCH (b)-[:E]->(c)",
    ] {
        let returned = format!("{body} RETURN 1 AS one");
        let query = format!(
            "MATCH (a:N) RETURN a.id AS id, count {{ {body} }} AS folded, \
             count {{ {returned} }} AS held, \
             count {{ {body} UNION ALL {body} }} AS doubled ORDER BY id"
        );
        let res = conn
            .query(&query)
            .unwrap_or_else(|e| panic!("{query}: {e}"));
        assert_eq!(res.rows.len(), 6, "{query}");
        for row in &res.rows {
            let [_, Value::Int(folded), Value::Int(held), Value::Int(doubled)] = row.as_slice()
            else {
                panic!("three counts expected: {row:?}");
            };
            assert_eq!(folded, held, "{query}");
            assert_eq!(*doubled, 2 * held, "{query}");
        }
    }
}
