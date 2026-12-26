//! An `ORDER BY n.p … LIMIT` window over a labelled scan reads the range
//! index in key order and stops once the window is full (ADR-0853): the
//! answer is what the unindexed sort gives, the node reads are a page's
//! worth, and every spelling of the shape lands on the same operator.

use crate::common;

use common::plan::{plan, tree_metric};
use common::rows::{column_ints, run, run_with_params};
use common::values::{int, params};

const N: u64 = 400;
/// Distinct keys of `k`: `(i * 7) % KEYS` over the fixture's rows.
const KEYS: u64 = 50;

/// `Ranked` carries a range index on `k`; `Plain` holds the same nodes with
/// none (the differential oracle). Values repeat (eight nodes per key, so
/// ties span a bucket), and five nodes per label carry no `k` at all.
fn seeded() -> relate::Connection {
    let mut c = common::fixtures::connection();
    run(
        &mut c,
        "CREATE RANGE INDEX ranked_k FOR (n:Ranked) ON (n.k)",
    );
    for label in ["Ranked", "Plain"] {
        run(
            &mut c,
            &format!("UNWIND range(1, {N}) AS i CREATE (:{label} {{k: (i * 7) % {KEYS}, j: i}})"),
        );
        run(
            &mut c,
            &format!("UNWIND range(1, 5) AS i CREATE (:{label} {{j: -i}})"),
        );
    }
    c
}

/// A statement over `Ranked` and the same text over `Plain`.
fn pair(template: &str) -> (String, String) {
    (
        template.replace("LABEL", "Ranked"),
        template.replace("LABEL", "Plain"),
    )
}

fn reads(c: &mut relate::Connection, query: &str) -> u64 {
    reads_with_params(c, query, params(&[]))
}

fn reads_with_params(
    c: &mut relate::Connection,
    query: &str,
    args: std::collections::BTreeMap<String, relate::Value>,
) -> u64 {
    let result = run_with_params(c, &format!("PROFILE {query}"), args);
    tree_metric(plan(&result), |m| m.reads.node_reads)
}

/// What a statement's PROFILE node reads must show.
#[derive(Clone, Copy)]
enum Reads {
    /// The arm served: at most this many nodes.
    AtMost(u64),
    /// The label scan answered: every node of the label at least.
    Scan,
    /// Either may answer; only the rows are checked.
    Any,
}

/// The indexed answer equals the unindexed oracle's — every column, in
/// order — and the indexed run's node reads are what `reads_wanted` says.
fn check(c: &mut relate::Connection, template: &str, reads_wanted: Reads) {
    let (ranked, plain) = pair(template);
    check_pair(c, (&ranked, &plain), reads_wanted);
}

/// [`check`] over an explicit indexed/unindexed statement pair.
fn check_pair(c: &mut relate::Connection, statements: (&str, &str), reads_wanted: Reads) {
    check_pair_with(c, statements, params(&[]), reads_wanted);
}

/// [`check_pair`] with parameters bound.
fn check_pair_with(
    c: &mut relate::Connection,
    (ranked, plain): (&str, &str),
    args: std::collections::BTreeMap<String, relate::Value>,
    reads_wanted: Reads,
) {
    let fast = run_with_params(c, ranked, args.clone()).rows;
    let oracle = run_with_params(c, plain, args.clone()).rows;
    assert_eq!(fast, oracle, "{ranked}");
    let read = reads_with_params(c, ranked, args);
    match reads_wanted {
        Reads::AtMost(max) => {
            assert!(read <= max, "{ranked}: {read} node reads, wanted ≤ {max}")
        }
        Reads::Scan => assert!(read >= N, "{ranked}: {read} node reads, wanted a scan"),
        Reads::Any => {}
    }
}

/// A page past the last row reads every posted node and answers nothing.
#[test]
fn a_page_past_the_end_walks_the_whole_index() {
    let mut c = seeded();
    check(
        &mut c,
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.j ORDER BY n.k SKIP 100000 LIMIT 3",
        Reads::AtMost(N),
    );
}

/// `LIMIT 0` answers nothing before any window forms: its rows agree, and
/// no read is promised.
#[test]
fn limit_zero_answers_nothing() {
    let mut c = seeded();
    check(
        &mut c,
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.j ORDER BY n.k LIMIT 0",
        Reads::Any,
    );
}

/// Eight nodes share each key, so a 5-row page reads one bucket and a
/// 13-row page two.
const SMALL: Reads = Reads::AtMost(40);

#[test]
fn every_page_of_the_base_shape_matches_the_sort() {
    let mut c = seeded();
    for page in [
        "LIMIT 5",
        "LIMIT 8",
        "LIMIT 13",
        "SKIP 3 LIMIT 5",
        "SKIP 8 LIMIT 8",
    ] {
        check(
            &mut c,
            &format!("MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.j ORDER BY n.k {page}"),
            SMALL,
        );
        check(
            &mut c,
            &format!("MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.j ORDER BY n.k DESC {page}"),
            SMALL,
        );
    }
}

#[test]
fn ties_and_further_keys_order_exactly_as_the_sort_does() {
    let mut c = seeded();
    for keys in [
        "n.k, n.j",
        "n.k, n.j DESC",
        "n.k DESC, n.j",
        "n.k DESC, n.j DESC",
        "n.k, id(n) DESC",
    ] {
        check(
            &mut c,
            &format!("MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.j ORDER BY {keys} LIMIT 11"),
            SMALL,
        );
    }
}

/// Each spelling of the null-rejecting predicate serves the arm: mirrored
/// operands, `AND`, an `OR` whose every arm rejects null, `NOT`, string
/// predicates, a parameter operand, and a predicate on a second property.
#[test]
fn every_spelling_of_a_null_rejecting_predicate_serves_the_arm() {
    let mut c = seeded();
    for predicate in [
        "n.k >= 0",
        "0 <= n.k",
        "n.k <> 3",
        "n.k > 10 AND n.j > 100",
        "n.j > 100 AND n.k >= 10",
        "n.k < 5 OR n.k > 45",
        "NOT n.k <= 10",
        "n.k = 7 OR n.k = 8",
        "n.k IS NOT NULL AND n.j <> 3",
    ] {
        check(
            &mut c,
            &format!("MATCH (n:LABEL) WHERE {predicate} RETURN n.j ORDER BY n.k LIMIT 5"),
            // Under a half-open range the walk starts at the index's first
            // key and the predicate rejects the keys below the bound: a
            // bounded read, still far short of the scan.
            Reads::AtMost(150),
        );
    }
    let (ranked, plain) = pair("MATCH (n:LABEL) WHERE $lo < n.k RETURN n.j ORDER BY n.k LIMIT 5");
    let args = params(&[("lo", int(10))]);
    let fast = common::rows::first_column_ints(&run_with_params(&mut c, &ranked, args.clone()));
    let oracle = common::rows::first_column_ints(&run_with_params(&mut c, &plain, args));
    assert_eq!(fast, oracle);
}

/// Every shape that cannot prove the key non-null keeps the label scan —
/// nodes without the property sort last ascending and first descending, so
/// an index that never posts them would drop answers.
#[test]
fn shapes_without_a_null_proof_keep_the_scan() {
    let mut c = seeded();
    for predicate in [
        "true",
        "n.j <> 0",
        "coalesce(n.k, 0) > 1",
        "n.k IS NULL OR n.j > 100",
        "n.k > 10 OR n.j > 100",
        "NOT n.k IS NULL",
    ] {
        for order in ["n.k", "n.k DESC"] {
            check(
                &mut c,
                &format!("MATCH (n:LABEL) WHERE {predicate} RETURN n.j ORDER BY {order} LIMIT 7"),
                // `NOT n.k IS NULL` and the like may legitimately serve later;
                // the contract tested is the answer, with the scan bound loose.
                Reads::Any,
            );
        }
    }
    // No `WHERE` at all: the null-valued nodes are answers of a window that
    // outruns the non-null ones.
    check(
        &mut c,
        "MATCH (n:LABEL) RETURN n.j ORDER BY n.k LIMIT 405",
        Reads::Scan,
    );
    check(
        &mut c,
        "MATCH (n:LABEL) RETURN n.j ORDER BY n.k DESC LIMIT 7",
        Reads::Scan,
    );
}

/// Writes after the index was built leave superseded postings behind: the
/// arm re-reads each candidate at the snapshot, so moved, deleted and
/// cleared values answer exactly as the oracle's.
#[test]
fn updated_deleted_and_cleared_values_answer_as_the_sort() {
    let mut c = seeded();
    for label in ["Ranked", "Plain"] {
        run(
            &mut c,
            &format!("MATCH (n:{label}) WHERE n.j % 11 = 0 SET n.k = 49 - n.k"),
        );
        run(
            &mut c,
            &format!("MATCH (n:{label}) WHERE n.j % 13 = 0 DETACH DELETE n"),
        );
        run(
            &mut c,
            &format!("MATCH (n:{label}) WHERE n.j % 17 = 0 REMOVE n.k"),
        );
        run(
            &mut c,
            &format!("MATCH (n:{label}) WHERE n.j % 19 = 0 SET n.k = 'text'"),
        );
    }
    for order in ["n.k", "n.k DESC"] {
        check(
            &mut c,
            &format!(
                "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.j ORDER BY {order}, n.j LIMIT 9"
            ),
            // A column that now mixes `Int` and `String` keys does not
            // answer in `ORDER BY` order: the arm declines and scans.
            Reads::Any,
        );
    }
}

/// A column that holds a mix of key families orders differently in the
/// index than in `ORDER BY`: the arm must decline and the scan answer.
#[test]
fn a_column_mixing_key_families_scans() {
    let mut c = seeded();
    for label in ["Ranked", "Plain"] {
        run(&mut c, &format!("CREATE (:{label} {{k: 2.5, j: 1000}})"));
    }
    check(
        &mut c,
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.j ORDER BY n.k, n.j LIMIT 6",
        Reads::Scan,
    );
    check(
        &mut c,
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.j ORDER BY n.k DESC, n.j LIMIT 6",
        Reads::Scan,
    );
}

/// A transaction's own uncommitted writes are not in the index: the view
/// scans, and reads them.
#[test]
fn a_transaction_reads_its_own_writes() {
    let mut c = seeded();
    c.begin().unwrap();
    c.query("CREATE (:Ranked {k: -1, j: 9999})").unwrap();
    let rows = c
        .query("MATCH (n:Ranked) WHERE n.k IS NOT NULL RETURN n.j ORDER BY n.k LIMIT 2")
        .unwrap();
    assert_eq!(common::rows::first_column_ints(&rows)[0], 9999);
    c.rollback().unwrap();
}

/// The clause and projection spellings of the base shape land on the same
/// arm: inline pattern `WHERE`, a `$param` page size, a whole-node item,
/// and a `WITH` window feeding a later clause.
#[test]
fn syntactic_perturbations_serve_the_same_arm() {
    let mut c = seeded();
    for template in [
        "MATCH (n:LABEL WHERE n.k >= 0) RETURN n.j ORDER BY n.k LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k >= 0 RETURN n.j ORDER BY n.k LIMIT $n",
        "MATCH (n:LABEL) WHERE n.k >= 0 RETURN n.j ORDER BY n.k DESC LIMIT $n",
        "MATCH (n:LABEL) WHERE n.k >= 0 RETURN n.j ORDER BY n.k SKIP 2 LIMIT $n",
        "MATCH (n:LABEL) WHERE n.k >= 0 RETURN n.j, n.k ORDER BY n.k LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k >= 0 WITH n ORDER BY n.k LIMIT 5 RETURN n.j",
    ] {
        let (ranked, plain) = pair(template);
        let args = params(&[("n", int(5))]);
        let rows = |c: &mut relate::Connection, q: &str| {
            let r = run_with_params(c, q, args.clone());
            r.rows.clone()
        };
        assert_eq!(rows(&mut c, &ranked), rows(&mut c, &plain), "{template}");
        let result = run_with_params(&mut c, &format!("PROFILE {ranked}"), args.clone());
        let read = tree_metric(plan(&result), |m| m.reads.node_reads);
        assert!(read <= 40, "{template}: {read} node reads");
    }
}

/// Direct property aliases in `ORDER BY` keep the ordered range-index walk
/// (GitHub #1968), while computed aliases or unindexed aliased properties still
/// decline cleanly to a scan.
#[test]
fn direct_property_alias_keeps_the_ordered_page() {
    let mut c = seeded();
    for (template, want) in [
        (
            "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.k AS val ORDER BY val LIMIT 5",
            SMALL,
        ),
        (
            "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.k AS val ORDER BY val DESC LIMIT 5",
            SMALL,
        ),
        (
            "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.k AS val ORDER BY val SKIP 3 LIMIT 5",
            SMALL,
        ),
        (
            "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.k AS val ORDER BY val DESC SKIP 3 LIMIT 5",
            SMALL,
        ),
        (
            "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.j, n.k AS val ORDER BY val LIMIT 5",
            SMALL,
        ),
        (
            "MATCH (n:LABEL) WHERE n.k IS NOT NULL WITH n.k AS val, n.j AS j ORDER BY val LIMIT 5 RETURN j",
            SMALL,
        ),
        (
            "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN -n.k AS val ORDER BY val LIMIT 5",
            Reads::Scan,
        ),
        (
            "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.k AS val ORDER BY val + 1 LIMIT 5",
            Reads::Scan,
        ),
        (
            "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.j AS k ORDER BY k LIMIT 5",
            Reads::Scan,
        ),
    ] {
        check(&mut c, template, want);
    }
}

/// Secondary tie-breaker keys with aliases, shadowed node-variable aliases, and
/// `id(n)` aliases all resolve cleanly to their underlying order basis.
#[test]
fn aliased_secondary_keys_and_id_alias_keep_ordered_page() {
    let mut c = seeded();
    for (template, want) in [
        (
            "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.k AS val, n.j AS j ORDER BY val, j DESC SKIP 3 LIMIT 5",
            SMALL,
        ),
        (
            "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.k AS val, n.j ORDER BY val DESC, n.j ASC LIMIT 5",
            SMALL,
        ),
        (
            "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.j AS n, n.k AS val ORDER BY val, n LIMIT 5",
            SMALL,
        ),
        (
            "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.j AS n, n.k AS val ORDER BY val, n + 1 LIMIT 5",
            Reads::Scan,
        ),
    ] {
        check(&mut c, template, want);
    }
    // `id(n) AS nid` resolves to `OrderBasis::Id` and uses the chunked id walk.
    for (aliased, direct) in [
        (
            "MATCH (n:Ranked) RETURN id(n) AS nid ORDER BY nid LIMIT 5",
            "MATCH (n:Ranked) RETURN id(n) ORDER BY id(n) LIMIT 5",
        ),
        (
            "MATCH (n:Ranked) RETURN id(n) AS nid ORDER BY nid DESC LIMIT 5",
            "MATCH (n:Ranked) RETURN id(n) ORDER BY id(n) DESC LIMIT 5",
        ),
    ] {
        assert_eq!(
            column_ints(&mut c, aliased),
            column_ints(&mut c, direct),
            "{aliased}"
        );
        let read = reads(&mut c, aliased);
        assert!(read <= 64, "{aliased}: {read} node reads, wanted ≤ 64");
    }
}

/// Strict deep-page cursor bounds (`>`, `<`, mirrored, `$param`) start the
/// ordered walk at the cursor instead of scanning from the index's far end
/// (GitHub #1976); a fractional bound on an integer index still answers
/// identically to the unindexed oracle.
#[test]
fn an_ordered_page_starts_after_the_strict_property_bound() {
    let mut c = seeded();
    for template in [
        "MATCH (n:LABEL) WHERE n.k > 45 RETURN n.j ORDER BY n.k LIMIT 5",
        "MATCH (n:LABEL) WHERE 45 < n.k RETURN n.j ORDER BY n.k LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k < 4 RETURN n.j ORDER BY n.k DESC LIMIT 5",
        "MATCH (n:LABEL) WHERE 4 > n.k RETURN n.j ORDER BY n.k DESC LIMIT 5",
    ] {
        check(&mut c, template, SMALL);
    }
    for (template, cursor) in [
        (
            "MATCH (n:LABEL) WHERE n.k > $cursor RETURN n.j ORDER BY n.k LIMIT 5",
            45,
        ),
        (
            "MATCH (n:LABEL) WHERE n.k < $cursor RETURN n.j ORDER BY n.k DESC LIMIT 5",
            4,
        ),
    ] {
        let (ranked, plain) = pair(template);
        let args = params(&[("cursor", int(cursor))]);
        let fast = run_with_params(&mut c, &ranked, args.clone());
        let oracle = run_with_params(&mut c, &plain, args.clone());
        assert_eq!(fast.rows, oracle.rows, "{template}");
        let profiled = run_with_params(&mut c, &format!("PROFILE {ranked}"), args);
        let read = tree_metric(plan(&profiled), |m| m.reads.node_reads);
        assert!(read <= 40, "{template}: {read} node reads");
    }
    // Fractional bound against an integer index must not skip key 46.
    check(
        &mut c,
        "MATCH (n:LABEL) WHERE n.k > 45.5 RETURN n.j ORDER BY n.k LIMIT 5",
        Reads::Any,
    );
}

/// Inclusive (`>=`, `<=`), mirrored inclusive, and equality (`=`) bounds also
/// seed the ordered walk directly at the boundary bucket without dropping exact
/// boundary matches.
#[test]
fn an_ordered_page_starts_at_inclusive_and_equality_bounds() {
    let mut c = seeded();
    for template in [
        "MATCH (n:LABEL) WHERE n.k >= 45 RETURN n.j ORDER BY n.k LIMIT 5",
        "MATCH (n:LABEL) WHERE 45 <= n.k RETURN n.j ORDER BY n.k LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k <= 4 RETURN n.j ORDER BY n.k DESC LIMIT 5",
        "MATCH (n:LABEL) WHERE 4 >= n.k RETURN n.j ORDER BY n.k DESC LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k = 45 RETURN n.j ORDER BY n.k LIMIT 5",
        "MATCH (n:LABEL) WHERE 45 = n.k RETURN n.j ORDER BY n.k DESC LIMIT 5",
    ] {
        check(&mut c, template, SMALL);
    }
    for (template, cursor) in [
        (
            "MATCH (n:LABEL) WHERE n.k >= $cursor RETURN n.j ORDER BY n.k LIMIT 5",
            45,
        ),
        (
            "MATCH (n:LABEL) WHERE n.k <= $cursor RETURN n.j ORDER BY n.k DESC LIMIT 5",
            4,
        ),
    ] {
        let (ranked, plain) = pair(template);
        let args = params(&[("cursor", int(cursor))]);
        let fast = run_with_params(&mut c, &ranked, args.clone());
        let oracle = run_with_params(&mut c, &plain, args.clone());
        assert_eq!(fast.rows, oracle.rows, "{template}");
        let profiled = run_with_params(&mut c, &format!("PROFILE {ranked}"), args);
        let read = tree_metric(plan(&profiled), |m| m.reads.node_reads);
        assert!(read <= 40, "{template}: {read} node reads");
    }
}

/// Compound `WHERE` clauses pick the tightest starting bound (`Exclusive` beats
/// `Inclusive` on equal keys), compose with aliased `ORDER BY`, and decline
/// cursor seeding whenever another conjunct could raise on a skipped row.
#[test]
fn compound_where_picks_tightest_cursor_and_preserves_errors() {
    let mut c = seeded();
    for template in [
        "MATCH (n:LABEL) WHERE n.k > 45 AND n.j > 0 RETURN n.j ORDER BY n.k LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k >= 10 AND n.k > 45 RETURN n.j ORDER BY n.k LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k >= 45 AND n.k > 45 RETURN n.j ORDER BY n.k LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k <= 40 AND n.k < 4 RETURN n.j ORDER BY n.k DESC LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k <= 4 AND n.k < 4 RETURN n.j ORDER BY n.k DESC LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k >= 45 AND n.k <= 48 RETURN n.j ORDER BY n.k LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k >= 1 AND n.k <= 4 RETURN n.j ORDER BY n.k DESC LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k > 45 RETURN n.k AS val, n.j AS j ORDER BY val, j LIMIT 5",
    ] {
        check(&mut c, template, SMALL);
    }

    // A fallible sibling conjunct still raises when evaluated on matching rows.
    run(&mut c, "CREATE (:Ranked {k: 46, j: 0})");
    let err =
        c.query("MATCH (n:Ranked) WHERE 1 / n.j > 0 AND n.k > 45 RETURN n.j ORDER BY n.k LIMIT 5");
    assert!(
        err.is_err(),
        "fallible sibling conjunct must still raise on matching rows"
    );
}

/// String range indexes also support deep-page cursor seeding (strict,
/// inclusive, mirrored, parameterized, compound `WHERE`, and aliased `ORDER BY`)
/// and safely decline cross-variant bounds.
#[test]
fn string_range_index_supports_deep_cursor_pages() {
    let mut c = common::fixtures::connection();
    run(
        &mut c,
        "CREATE RANGE INDEX str_ranked_s FOR (n:StrRanked) ON (n.s)",
    );
    for label in ["StrRanked", "StrPlain"] {
        run(
            &mut c,
            &format!(
                "UNWIND range(1, {N}) AS i \
                 WITH i, (i * 7) % 50 AS b \
                 CREATE (:{label} {{s: CASE WHEN b < 10 THEN 'k0' + toString(b) ELSE 'k' + toString(b) END, j: i}})"
            ),
        );
        run(
            &mut c,
            &format!("UNWIND range(1, 5) AS i CREATE (:{label} {{j: -i}})"),
        );
    }
    let check_str = |c: &mut relate::Connection, template: &str, max_reads: Option<u64>| {
        let ranked = template.replace("LABEL", "StrRanked");
        let plain = template.replace("LABEL", "StrPlain");
        let fast = column_ints(c, &ranked);
        let oracle = column_ints(c, &plain);
        assert_eq!(fast, oracle, "{template}");
        if let Some(max) = max_reads {
            let read = reads(c, &ranked);
            assert!(read <= max, "{template}: {read} node reads, wanted ≤ {max}");
        }
    };
    for template in [
        "MATCH (n:LABEL) WHERE n.s > 'k45' RETURN n.j ORDER BY n.s LIMIT 5",
        "MATCH (n:LABEL) WHERE n.s >= 'k45' RETURN n.j ORDER BY n.s LIMIT 5",
        "MATCH (n:LABEL) WHERE 'k45' < n.s RETURN n.j ORDER BY n.s LIMIT 5",
        "MATCH (n:LABEL) WHERE n.s < 'k04' RETURN n.j ORDER BY n.s DESC LIMIT 5",
        "MATCH (n:LABEL) WHERE n.s <= 'k04' RETURN n.j ORDER BY n.s DESC LIMIT 5",
        "MATCH (n:LABEL) WHERE n.s > 'k45' AND n.j > 0 RETURN n.j, n.s AS tag ORDER BY tag LIMIT 5",
    ] {
        check_str(&mut c, template, Some(40));
    }
    // Cross-variant bound (Int bound on String index) must still match the oracle.
    check_str(
        &mut c,
        "MATCH (n:LABEL) WHERE n.s > 45 RETURN n.j ORDER BY n.s LIMIT 5",
        None,
    );
}

/// One live representative per key: a facet page of `s + k` keys reads
/// `s + k` nodes, not the eight members of each key nor the label (ADR-0956).
const FACET: Reads = Reads::AtMost(12);

/// A stale first posting rechecks that key's other members (eight per key
/// here), so a page across a few superseded keys reads a few buckets, still
/// far short of the label.
const STALE_FACET: Reads = Reads::AtMost(60);

#[test]
fn a_distinct_facet_page_reads_one_node_per_key() {
    let mut c = seeded();
    for template in [
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN DISTINCT n.k AS v ORDER BY v LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN DISTINCT n.k AS v ORDER BY v DESC LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN DISTINCT n.k AS v ORDER BY v DESC SKIP 2 LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN DISTINCT n.k ORDER BY n.k LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN DISTINCT n.k ORDER BY n.k SKIP 3 LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL AND n.k IS NOT NULL RETURN DISTINCT n.k AS v ORDER BY v LIMIT 5",
        "MATCH (n:LABEL WHERE n.k IS NOT NULL) RETURN DISTINCT n.k AS v ORDER BY v LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN DISTINCT n.k AS v ORDER BY v LIMIT 1",
    ] {
        check(&mut c, template, FACET);
    }
    let (ranked, plain) = pair(
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN DISTINCT n.k AS v ORDER BY v SKIP $s LIMIT $n",
    );
    let args = params(&[("s", int(2)), ("n", int(5))]);
    check_pair_with(&mut c, (&ranked, &plain), args, FACET);
}

/// A page that outruns the keys answers every key and reads one node per key.
#[test]
fn a_facet_page_past_the_keys_reads_each_key_once() {
    let mut c = seeded();
    for page in ["LIMIT 1000", "SKIP 45 LIMIT 100", "SKIP 100 LIMIT 5"] {
        check(
            &mut c,
            &format!(
                "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN DISTINCT n.k AS v ORDER BY v {page}"
            ),
            Reads::AtMost(KEYS),
        );
    }
    check(
        &mut c,
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN DISTINCT n.k AS v ORDER BY v LIMIT 0",
        Reads::Any,
    );
}

/// Superseded postings never make a key appear: a key whose every member
/// moved or died is skipped, a key whose first posting died is answered by a
/// surviving member, and a moved value shows under its new key only.
#[test]
fn a_stale_posting_never_surfaces_a_key() {
    let mut c = seeded();
    // Key 4 keeps only its highest-id member, so its first posting is dead.
    let survivor = (1..=N).filter(|i| (i * 7) % KEYS == 4).max().unwrap();
    for label in ["Ranked", "Plain"] {
        run(&mut c, &format!("MATCH (n:{label}) WHERE n.k = 1 DELETE n"));
        run(
            &mut c,
            &format!("MATCH (n:{label}) WHERE n.k = 2 SET n.k = 53"),
        );
        run(
            &mut c,
            &format!("MATCH (n:{label}) WHERE n.k = 4 AND n.j <> {survivor} DELETE n"),
        );
        run(
            &mut c,
            &format!("MATCH (n:{label}) WHERE n.k = 6 REMOVE n.k"),
        );
    }
    for order in ["v", "v DESC"] {
        check(
            &mut c,
            &format!(
                "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN DISTINCT n.k AS v ORDER BY {order} LIMIT 6"
            ),
            STALE_FACET,
        );
        check(
            &mut c,
            &format!(
                "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN DISTINCT n.k AS v ORDER BY {order} SKIP 2 LIMIT 3"
            ),
            STALE_FACET,
        );
    }
}

/// An integral `Float` shares its `Int` key: the key's representative is the
/// lowest-id member, as the id-ordered scan meets it, so the value shown
/// (`77.0` or `7`) is the scan's.
#[test]
fn an_integral_float_under_an_int_key_shows_the_scans_value() {
    let mut c = seeded();
    for label in ["Ranked", "Plain"] {
        run(&mut c, &format!("CREATE (:{label} {{k: 77.0, j: 1001}})"));
        run(&mut c, &format!("CREATE (:{label} {{k: 77, j: 1002}})"));
        run(&mut c, &format!("CREATE (:{label} {{k: 7.0, j: 1003}})"));
    }
    for order in ["v", "v DESC"] {
        check(
            &mut c,
            &format!(
                "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN DISTINCT n.k AS v ORDER BY {order} LIMIT 9"
            ),
            Reads::AtMost(12),
        );
    }
}

/// Every shape the facet read does not prove keeps the scan, and answers as
/// the unindexed plan does.
#[test]
fn shapes_the_facet_read_does_not_prove_keep_the_scan() {
    let mut c = seeded();
    for template in [
        // A residual predicate could reject a key's representative only.
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL AND n.j > 390 RETURN DISTINCT n.k AS v ORDER BY v LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k > 10 AND n.j > 390 RETURN DISTINCT n.k AS v ORDER BY v LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL AND n.j <> 3 RETURN DISTINCT n.k AS v ORDER BY v DESC LIMIT 5",
        // Another item, another key, a `WITH`, or no page.
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN DISTINCT n.k AS v, n.j AS j ORDER BY v, j LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN DISTINCT n.k AS v ORDER BY v, v DESC LIMIT 5",
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL WITH DISTINCT n.k AS v ORDER BY v LIMIT 5 RETURN v",
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN DISTINCT n.k AS v ORDER BY v",
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN DISTINCT n.k + 0 AS v ORDER BY v LIMIT 5",
        // Nulls are keys of an unguarded DISTINCT: the index posts none.
        "MATCH (n:LABEL) RETURN DISTINCT n.k AS v ORDER BY v LIMIT 51",
    ] {
        check(&mut c, template, Reads::Scan);
    }
    // The same shape without DISTINCT repeats each key.
    check(
        &mut c,
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN n.k AS v ORDER BY v LIMIT 10",
        SMALL,
    );
}

/// A column that mixes key families is not an index the facet read may walk.
#[test]
fn a_mixed_column_scans() {
    let mut c = seeded();
    for label in ["Ranked", "Plain"] {
        run(&mut c, &format!("CREATE (:{label} {{k: 2.5, j: 1000}})"));
    }
    check(
        &mut c,
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL RETURN DISTINCT n.k AS v ORDER BY v LIMIT 5",
        Reads::Scan,
    );
}

/// A view holding its own writes is not the committed base: it scans, and
/// reads them.
#[test]
fn a_transaction_reads_its_own_writes_under_a_facet_page() {
    let mut c = seeded();
    c.begin().unwrap();
    run(&mut c, "CREATE (:Ranked {k: -1, j: 9999})");
    let rows = run(
        &mut c,
        "MATCH (n:Ranked) WHERE n.k IS NOT NULL RETURN DISTINCT n.k AS v ORDER BY v LIMIT 2",
    );
    assert_eq!(common::rows::first_column_ints(&rows), vec![-1, 0]);
    c.rollback().unwrap();
}

/// String keys serve the facet read the same way.
#[test]
fn a_string_facet_page_reads_one_node_per_key() {
    let mut c = common::fixtures::connection();
    run(
        &mut c,
        "CREATE RANGE INDEX tag_ranked FOR (n:TagRanked) ON (n.s)",
    );
    for label in ["TagRanked", "TagPlain"] {
        run(
            &mut c,
            &format!("UNWIND range(1, {N}) AS i CREATE (:{label} {{s: 'k' + toString(i % 40)}})"),
        );
    }
    for order in ["v", "v DESC"] {
        let template = format!(
            "MATCH (n:LABEL) WHERE n.s IS NOT NULL RETURN DISTINCT n.s AS v ORDER BY {order} SKIP 1 LIMIT 4"
        );
        check_pair(
            &mut c,
            (
                &template.replace("LABEL", "TagRanked"),
                &template.replace("LABEL", "TagPlain"),
            ),
            FACET,
        );
    }
}

/// REL8-4141 (GH #2457): page bounded DISTINCT facets directly from RANGE keys,
/// reading one live representative node per key.
#[test]
fn bounded_distinct_facet_page_reads_one_node_per_key() {
    let mut c = common::fixtures::connection();
    run(&mut c, "CREATE RANGE INDEX n_k FOR (n:N) ON (n.k)");
    for label in ["N", "NPlain"] {
        run(
            &mut c,
            &format!("UNWIND range(0, 511) AS i CREATE (:{label} {{k: i % 32, i: i}})"),
        );
    }

    // PROFILE plan-shape assertions:
    // k >= 28 has 4 distinct keys (28, 29, 30, 31); LIMIT 3 returns [28, 29, 30] with <= 3 node reads (not 512!).
    let res = run(
        &mut c,
        "PROFILE MATCH (n:N) WHERE n.k >= 28 RETURN DISTINCT n.k ORDER BY n.k LIMIT 3",
    );
    assert_eq!(common::rows::first_column_ints(&res), vec![28, 29, 30]);
    let reads = tree_metric(plan(&res), |m| m.reads.node_reads);
    assert!(reads <= 3, "expected <= 3 node reads, got {reads}");

    // k <= 3 in DESC order returns [3, 2, 1] with <= 3 node reads.
    let res = run(
        &mut c,
        "PROFILE MATCH (n:N) WHERE n.k <= 3 RETURN DISTINCT n.k ORDER BY n.k DESC LIMIT 3",
    );
    assert_eq!(common::rows::first_column_ints(&res), vec![3, 2, 1]);
    let reads = tree_metric(plan(&res), |m| m.reads.node_reads);
    assert!(reads <= 3, "expected <= 3 node reads, got {reads}");

    // k >= 32 is an empty interval; returns 0 rows with 0 node reads.
    let res = run(
        &mut c,
        "PROFILE MATCH (n:N) WHERE n.k >= 32 RETURN DISTINCT n.k ORDER BY n.k LIMIT 3",
    );
    assert!(res.rows.is_empty());
    let reads = tree_metric(plan(&res), |m| m.reads.node_reads);
    assert_eq!(
        reads, 0,
        "expected 0 node reads for empty interval, got {reads}"
    );

    // Syntactic perturbations (all must land on the same <= 3 node-read plan and match full scan!):
    let check_n = |c: &mut relate::Connection, q: &str, max_reads: u64| {
        let q_fast = q.replace("LABEL", "N");
        let q_oracle = q.replace("LABEL", "NPlain");
        let fast = run(c, &q_fast);
        let oracle = run(c, &q_oracle);
        assert_eq!(fast.rows, oracle.rows, "{q_fast}");
        let profile_res = run(c, &format!("PROFILE {q_fast}"));
        let r = tree_metric(plan(&profile_res), |m| m.reads.node_reads);
        assert!(
            r <= max_reads,
            "{q_fast}: {r} node reads, wanted <= {max_reads}"
        );
    };

    // Inline WHERE
    check_n(
        &mut c,
        "MATCH (n:LABEL WHERE n.k >= 28) RETURN DISTINCT n.k ORDER BY n.k LIMIT 3",
        3,
    );

    // Mirrored bounds
    check_n(
        &mut c,
        "MATCH (n:LABEL) WHERE 28 <= n.k RETURN DISTINCT n.k ORDER BY n.k LIMIT 3",
        3,
    );

    // Two-sided window
    check_n(
        &mut c,
        "MATCH (n:LABEL) WHERE n.k >= 10 AND n.k < 15 RETURN DISTINCT n.k ORDER BY n.k LIMIT 3",
        3,
    );

    // Redundant IS NOT NULL
    check_n(
        &mut c,
        "MATCH (n:LABEL) WHERE n.k IS NOT NULL AND n.k >= 28 RETURN DISTINCT n.k ORDER BY n.k LIMIT 3",
        3,
    );

    // SKIP + LIMIT
    check_n(
        &mut c,
        "MATCH (n:LABEL) WHERE n.k >= 28 RETURN DISTINCT n.k ORDER BY n.k SKIP 1 LIMIT 2",
        3,
    );

    // Short page (fewer distinct keys than LIMIT)
    check_n(
        &mut c,
        "MATCH (n:LABEL) WHERE n.k >= 30 RETURN DISTINCT n.k ORDER BY n.k LIMIT 5",
        3,
    );

    // Parameter bounds
    let q_fast =
        "MATCH (n:N) WHERE n.k >= $lo AND n.k <= $hi RETURN DISTINCT n.k ORDER BY n.k LIMIT 3";
    let q_oracle =
        "MATCH (n:NPlain) WHERE n.k >= $lo AND n.k <= $hi RETURN DISTINCT n.k ORDER BY n.k LIMIT 3";
    let args = params(&[("lo", int(28)), ("hi", int(31))]);
    let fast = run_with_params(&mut c, q_fast, args.clone()).rows;
    let oracle = run_with_params(&mut c, q_oracle, args.clone()).rows;
    assert_eq!(fast, oracle);
    let prof = run_with_params(&mut c, &format!("PROFILE {q_fast}"), args);
    let r = tree_metric(plan(&prof), |m| m.reads.node_reads);
    assert!(r <= 3, "{q_fast}: {r} node reads, wanted <= 3");

    // Residual predicate on another property MUST decline and return exact answers
    let q_fast = "MATCH (n:N) WHERE n.k >= 28 AND n.i > 0 RETURN DISTINCT n.k ORDER BY n.k LIMIT 3";
    let q_oracle =
        "MATCH (n:NPlain) WHERE n.k >= 28 AND n.i > 0 RETURN DISTINCT n.k ORDER BY n.k LIMIT 3";
    let fast = run(&mut c, q_fast).rows;
    let oracle = run(&mut c, q_oracle).rows;
    assert_eq!(fast, oracle);
    let prof = run(&mut c, &format!("PROFILE {q_fast}"));
    let r = tree_metric(plan(&prof), |m| m.reads.node_reads);
    assert!(
        r > 3,
        "residual predicate must decline facet read, got {r} node reads"
    );

    // Stale/deleted postings: delete all nodes of key 28, verify key 28 is skipped cleanly
    run(&mut c, "MATCH (n:N) WHERE n.k = 28 DELETE n");
    run(&mut c, "MATCH (n:NPlain) WHERE n.k = 28 DELETE n");
    let res = run(
        &mut c,
        "PROFILE MATCH (n:N) WHERE n.k >= 28 RETURN DISTINCT n.k ORDER BY n.k LIMIT 3",
    );
    assert_eq!(common::rows::first_column_ints(&res), vec![29, 30, 31]);
    let oracle = run(
        &mut c,
        "MATCH (n:NPlain) WHERE n.k >= 28 RETURN DISTINCT n.k ORDER BY n.k LIMIT 3",
    );
    assert_eq!(res.rows, oracle.rows);
}
