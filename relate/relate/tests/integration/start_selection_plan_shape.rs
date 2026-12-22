//! `PROFILE` proofs that a node known by id, and an anonymous node known by
//! an indexed property, are where the walk starts — in every
//! spelling, not only the headline one. The far label is the larger one, so
//! a start priced by label rows alone keeps the scan of the near label.

use crate::common;

use common::plan::{plan, tree_metric};
use common::rows::run;
use common::values::int;
use relate::{Connection, Value};
use std::collections::BTreeMap;

const NEAR: i64 = 300;

/// Every `Near` points at two of the `Far` nodes; reading one label costs
/// hundreds of store reads, one lookup and its hops a handful.
fn graph() -> Connection {
    let mut c = common::fixtures::connection();
    run(&mut c, "CREATE INDEX far_id FOR (f:Far) ON (f.id)");
    run(
        &mut c,
        &format!(
            "UNWIND range(0, {}) AS i
             CREATE (n:Near {{id: i}})-[:R]->(:Far {{id: 2 * i}}),
                    (n)-[:R]->(:Far {{id: 2 * i + 1}})",
            NEAR - 1
        ),
    );
    c
}

fn element_id(c: &mut Connection, far: i64) -> String {
    let res = run(
        c,
        &format!("MATCH (f:Far {{id: {far}}}) RETURN elementId(f)"),
    );
    let Value::String(id) = &res.rows[0][0] else {
        panic!("an element id is a string: {:?}", res.rows);
    };
    id.to_string()
}

/// The statement answers `want` and reads far less than the near label.
fn assert_starts_at_the_known_node(
    c: &mut Connection,
    params: &BTreeMap<String, Value>,
    query: &str,
    want: &[i64],
) {
    let res = c
        .query_with_params(&format!("PROFILE {query}"), params.clone())
        .unwrap_or_else(|err| panic!("{query}: {err}"));
    let want: Vec<Vec<Value>> = want.iter().map(|&id| vec![int(id)]).collect();
    assert_eq!(res.rows, want, "{query}");
    let hits = tree_metric(plan(&res), |m| m.db_hits);
    assert!(
        hits < 60,
        "{query}: {hits} db hits, the walk scanned the near label: {:?}",
        plan(&res)
    );
}

#[test]
fn an_id_comparison_starts_the_walk_in_every_spelling() {
    let mut c = graph();
    let (a, b) = (element_id(&mut c, 20), element_id(&mut c, 41));
    let params = BTreeMap::from([
        ("a".to_string(), Value::String(a.as_str().into())),
        (
            "ids".to_string(),
            Value::List(
                vec![
                    Value::String(a.as_str().into()),
                    Value::String(b.as_str().into()),
                ]
                .into(),
            ),
        ),
    ]);
    let ret = "RETURN n.id AS id ORDER BY id";
    for (query, want) in [
        // The reported shape: a row-derived id on an unlabeled far node.
        (format!("UNWIND $ids AS x MATCH (n:Near)-[:R]->(f) WHERE elementId(f) = x {ret}"), &[10, 20][..]),
        // A label that is not the smaller one, the mirrored operands, the
        // reversed direction, the inline WHERE.
        (format!("UNWIND $ids AS x MATCH (n:Near)-[:R]->(f:Far) WHERE elementId(f) = x {ret}"), &[10, 20]),
        (format!("UNWIND $ids AS x MATCH (n:Near)-[:R]->(f) WHERE x = elementId(f) {ret}"), &[10, 20]),
        (format!("UNWIND $ids AS x MATCH (f)<-[:R]-(n:Near) WHERE elementId(f) = x {ret}"), &[10, 20]),
        (format!("UNWIND $ids AS x MATCH (n:Near)-[:R]->(f WHERE elementId(f) = x) {ret}"), &[10, 20]),
        (format!("MATCH (f WHERE elementId(f) = $a) MATCH (n:Near)-[:R]->(f) {ret}"), &[10]),
        // A second conjunct beside it.
        (format!("UNWIND $ids AS x MATCH (n:Near)-[:R]->(f) WHERE elementId(f) = x AND f.id > 30 {ret}"), &[20]),
        // Known at plan time: parameter, literal, list.
        (format!("MATCH (n:Near)-[:R]->(f) WHERE elementId(f) = $a {ret}"), &[10]),
        (format!("MATCH (n:Near)-[:R]->(f) WHERE elementId(f) = '{a}' {ret}"), &[10]),
        (format!("MATCH (n:Near)-[:R]->(f:Far) WHERE elementId(f) IN $ids {ret}"), &[10, 20]),
        // A null id names no node, and does not fall back to the scan.
        (format!("UNWIND [$a, null] AS x MATCH (n:Near)-[:R]->(f) WHERE elementId(f) = x {ret}"), &[10]),
    ] {
        assert_starts_at_the_known_node(&mut c, &params, &query, want);
    }
}

#[test]
fn an_anonymous_indexed_node_starts_the_walk_like_a_named_one() {
    let mut c = graph();
    let params = BTreeMap::from([("k".to_string(), int(20))]);
    let ret = "RETURN n.id AS id ORDER BY id";
    for far in ["", "f"] {
        for (query, want) in [
            // The reported shape: a row-derived key on the anonymous node.
            (
                format!("UNWIND [20, 41] AS k MATCH (n:Near)-[:R]->({far}:Far {{id: k}}) {ret}"),
                &[10, 20][..],
            ),
            (
                format!("UNWIND [20, 41] AS k MATCH ({far}:Far {{id: k}})<-[:R]-(n:Near) {ret}"),
                &[10, 20],
            ),
            (
                format!("MATCH (n:Near)-[:R]->({far}:Far {{id: $k}}) {ret}"),
                &[10],
            ),
            (
                format!("MATCH (n:Near)-[:R]->({far}:Far {{id: 20}}) {ret}"),
                &[10],
            ),
        ] {
            assert_starts_at_the_known_node(&mut c, &params, &query, want);
        }
    }
}

/// The start sits in the middle, where no reversal of the pattern could put
/// it first: the prefix walks backward, the suffix resumes from the node.
#[test]
fn a_known_middle_node_starts_the_walk() {
    let mut c = graph();
    run(&mut c, "MATCH (f:Far) CREATE (f)-[:S]->(:Tail {id: f.id})");
    let id = element_id(&mut c, 20);
    let params = BTreeMap::from([("id".to_string(), Value::String(id.as_str().into()))]);
    for query in [
        "UNWIND [20] AS k MATCH (n:Near)-[:R]->(:Far {id: k})-[:S]->(t:Tail) RETURN n.id + t.id",
        "UNWIND [$id] AS x MATCH (n:Near)-[:R]->(f)-[:S]->(t:Tail) WHERE elementId(f) = x RETURN n.id + t.id",
    ] {
        assert_starts_at_the_known_node(&mut c, &params, query, &[30]);
    }
}
