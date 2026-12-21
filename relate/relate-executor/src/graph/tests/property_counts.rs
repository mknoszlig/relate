//! ADR-0864: the property counts the graph maintains equal a walk over its
//! live rows after every kind of workload — create, set, remove, delete, an
//! aborted write window, a WAL replay and a checkpoint load (including an id
//! loaded twice) — and equal a rebuild from the rows.

use relate_core::PropertyMap;
use relate_engine_api::GlobalCounts;
use relate_model::{EntityKind, VectorCoordKind, VectorCoords};

use super::*;

/// The reference: one walk over every live row of `kind` at the commit
/// timestamp, through the writer's own fold.
fn walk(g: &Graph, kind: EntityKind) -> GlobalCounts {
    let ts = g.commit_ts();
    let mut counts = GlobalCounts::default();
    match kind {
        EntityKind::Node => {
            for id in g.all_node_ids_at(ts) {
                if let Some(node) = g.node_at(id, ts) {
                    counts.observe_row(node.properties().iter());
                }
            }
        }
        EntityKind::Relationship => {
            for id in g.all_rel_ids_at(ts) {
                if let Some(rel) = g.rel_at(id, ts) {
                    counts.observe_row(rel.properties().iter());
                }
            }
        }
    }
    counts
}

/// The counters answer what a walk answers, for both kinds.
#[track_caller]
fn assert_counts_equal_a_walk(g: &Graph) {
    for kind in [EntityKind::Node, EntityKind::Relationship] {
        assert_eq!(
            g.property_counts(kind),
            walk(g, kind),
            "the {kind:?} counters drifted from a walk"
        );
    }
}

fn props(pairs: &[(&str, Value)]) -> BTreeMap<String, Value> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

fn string(text: &str) -> Value {
    Value::String(text.into())
}

fn vector(dim: usize) -> Value {
    Value::Vector {
        coord: VectorCoordKind::Float32,
        coords: VectorCoords::F32(vec![0.5f32; dim].into()),
    }
}

fn list() -> Value {
    Value::List(std::sync::Arc::new(vec![Value::Int(1)]))
}

/// A payment-shaped relationship property map.
fn payment(id: &str, amount: i64, ts: i64) -> BTreeMap<String, Value> {
    props(&[
        ("id", string(id)),
        ("amount", Value::Int(amount)),
        ("ts", Value::Int(ts)),
    ])
}

#[test]
fn counts_equal_a_walk_after_a_mixed_workload() {
    let g = Graph::default();
    g.begin_write().unwrap();
    let a = g
        .create_node(
            vec!["P".into()],
            props(&[
                ("name", string("a")),
                ("age", Value::Int(1)),
                ("v", vector(2)),
            ]),
        )
        .unwrap();
    let b = g
        .create_node(
            vec!["P".into()],
            props(&[("name", string("b")), ("tags", list())]),
        )
        .unwrap();
    let c = g.create_node(vec![], BTreeMap::new()).unwrap();
    g.commit_write();
    assert_counts_equal_a_walk(&g);
    let counts = g.property_counts(EntityKind::Node);
    assert_eq!(
        counts.rows, 3,
        "the label-less, property-less node counts as a row"
    );
    assert_eq!(counts.keys["name"].non_null(), 2);

    // Sets: a new key, a type change (an int key turns mixed, then flat
    // again), a value replaced by the same shape, a removal by null.
    g.begin_write().unwrap();
    g.set_property_node(a, "city", string("x")).unwrap();
    g.set_property_node(b, "age", string("old")).unwrap();
    g.set_property_node(a, "age", Value::Int(2)).unwrap();
    g.set_property_node(a, "name", string("a2")).unwrap();
    g.set_property_node(b, "tags", Value::Null).unwrap();
    g.set_property_node(c, "never", Value::Null).unwrap();
    g.set_property_node(a, "v", vector(3)).unwrap();
    g.commit_write();
    assert_counts_equal_a_walk(&g);

    // A delete takes its row and every value out; a later create reuses
    // the counts.
    g.begin_write().unwrap();
    g.delete_node(b, true).unwrap();
    g.create_node(vec!["P".into()], props(&[("age", Value::Float(1.5))]))
        .unwrap();
    g.commit_write();
    assert_counts_equal_a_walk(&g);
}

#[test]
fn counts_equal_a_walk_over_relationships() {
    let g = Graph::default();
    g.begin_write().unwrap();
    let a = g.create_node(vec![], BTreeMap::new()).unwrap();
    let b = g.create_node(vec![], BTreeMap::new()).unwrap();
    let fast = g
        .create_rel(a, b, "PAY".into(), payment("t1", 5, 10))
        .unwrap();
    let fast2 = g
        .create_rel(b, a, "PAY".into(), payment("t2", 7, 11))
        .unwrap();
    let other = g
        .create_rel(a, b, "KNOWS".into(), props(&[("since", Value::Int(1))]))
        .unwrap();
    let bare = g.create_rel(a, a, "SELF".into(), BTreeMap::new()).unwrap();
    g.commit_write();
    assert_counts_equal_a_walk(&g);
    assert_eq!(g.property_counts(EntityKind::Relationship).rows, 4);

    g.begin_write().unwrap();
    // A same-shape write, a new key, a removal, a set on a bare
    // relationship.
    g.set_property_rel(fast, "amount", Value::Int(6)).unwrap();
    g.set_property_rel(fast2, "note", string("added")).unwrap();
    g.set_property_rel(other, "since", Value::Null).unwrap();
    g.set_property_rel(other, "weight", Value::Float(0.5))
        .unwrap();
    g.set_property_rel(bare, "x", list()).unwrap();
    g.commit_write();
    assert_counts_equal_a_walk(&g);

    g.begin_write().unwrap();
    g.set_property_rel(fast, "ts", string("not an int"))
        .unwrap();
    g.delete_rel(fast2);
    g.delete_rel(bare);
    g.commit_write();
    assert_counts_equal_a_walk(&g);

    // A node delete detaches its relationships: their rows leave too.
    g.begin_write().unwrap();
    g.delete_node(a, true).unwrap();
    g.commit_write();
    assert_counts_equal_a_walk(&g);
    assert_eq!(g.property_counts(EntityKind::Relationship).rows, 0);
}

#[test]
fn an_aborted_write_leaves_the_counts_of_the_rows_it_left() {
    let g = Graph::default();
    g.begin_write().unwrap();
    let a = g
        .create_node(vec![], props(&[("age", Value::Int(1))]))
        .unwrap();
    let b = g.create_node(vec![], BTreeMap::new()).unwrap();
    g.create_rel(a, b, "T".into(), payment("t", 1, 1)).unwrap();
    g.commit_write();
    let before = (
        g.property_counts(EntityKind::Node),
        g.property_counts(EntityKind::Relationship),
    );

    g.begin_write().unwrap();
    g.create_node(
        vec![],
        props(&[("age", string("x")), ("fresh", Value::Int(2))]),
    )
    .unwrap();
    g.set_property_node(a, "age", string("changed")).unwrap();
    g.delete_node(b, true).unwrap();
    g.abort_write();

    assert_eq!(g.property_counts(EntityKind::Node), before.0);
    assert_eq!(g.property_counts(EntityKind::Relationship), before.1);
    assert_counts_equal_a_walk(&g);
}

#[test]
fn a_rebuild_from_the_rows_equals_the_maintained_counts() {
    let g = Graph::default();
    g.begin_write().unwrap();
    let a = g
        .create_node(vec![], props(&[("k", Value::Int(1)), ("m", list())]))
        .unwrap();
    let b = g.create_node(vec![], props(&[("k", string("s"))])).unwrap();
    g.create_rel(a, b, "T".into(), payment("t", 2, 3)).unwrap();
    g.set_property_node(a, "k", Value::Null).unwrap();
    g.commit_write();
    let kept = (
        g.property_counts(EntityKind::Node),
        g.property_counts(EntityKind::Relationship),
    );
    g.rebuild_property_counts();
    assert_eq!(g.property_counts(EntityKind::Node), kept.0);
    assert_eq!(g.property_counts(EntityKind::Relationship), kept.1);
}

/// A deterministic workload as a redo log: what a commit applies and a WAL
/// replay re-applies.
fn workload() -> Vec<Vec<RedoOp>> {
    use std::sync::Arc;
    let node =
        |id, p: BTreeMap<String, Value>| RedoOp::create_node(id, Arc::new(vec!["L".to_owned()]), p);
    vec![
        vec![
            node(0, props(&[("a", Value::Int(1)), ("b", string("x"))])),
            node(1, props(&[("a", Value::Int(2))])),
            node(2, BTreeMap::new()),
            RedoOp::create_rel(0, 0, 1, "T".into(), payment("t", 4, 5)),
            RedoOp::create_rel(1, 1, 2, "U".into(), props(&[("w", Value::Float(1.0))])),
        ],
        vec![
            RedoOp::set_node_prop(2, "a".into(), string("now text")),
            RedoOp::set_node_prop(0, "b".into(), Value::Null),
            RedoOp::remove_node_prop(1, "a".into()),
            RedoOp::set_rel_prop(0, "extra".into(), Value::Int(9)),
            RedoOp::remove_rel_prop(1, "w".into()),
        ],
        vec![
            RedoOp::delete_node(1),
            RedoOp::delete_rel(0),
            node(3, props(&[("a", Value::Float(0.5))])),
        ],
    ]
}

#[test]
fn a_commit_and_a_replay_move_the_counts_identically() {
    let committed = Graph::default();
    let replayed = Graph::default();
    for (ts, ops) in workload().into_iter().enumerate() {
        let ts = ts as u64 + 1;
        committed.apply_redo(ops.clone(), ts).unwrap();
        replayed.apply_replayed_redo(ops, ts).unwrap();
        assert_counts_equal_a_walk(&committed);
        assert_counts_equal_a_walk(&replayed);
    }
    for kind in [EntityKind::Node, EntityKind::Relationship] {
        assert_eq!(
            committed.property_counts(kind),
            replayed.property_counts(kind)
        );
    }
}

/// Checkpoint rows install one slice at a time, and an id held by two
/// overlapping parts is replaced by the later row (ADR-0183): the counts
/// carry the later row only.
#[test]
fn a_load_counts_its_rows_and_a_replaced_id_counts_once() {
    let g = Graph::default();
    let node = |id, p: &[(&str, Value)]| {
        Node::new(
            id,
            vec![].into(),
            PropertyMap::share(PropertyMap::from(props(p))),
        )
    };
    g.load_checkpoint_nodes(&[
        node(0, &[("a", Value::Int(1))]),
        node(1, &[("a", Value::Int(2)), ("b", string("x"))]),
    ])
    .unwrap();
    // The later slice replaces node 1 and adds node 2.
    g.load_checkpoint_nodes(&[node(1, &[("c", list())]), node(2, &[("a", string("t"))])])
        .unwrap();
    // An id held twice inside one slice keeps its later row, counted once.
    g.load_checkpoint_nodes(&[
        node(7, &[("dup", Value::Int(1))]),
        node(7, &[("dup", string("later"))]),
    ])
    .unwrap();
    // The same, over a row an earlier slice already installed: the replaced
    // row leaves the counts once, however many rows of the id the slice holds.
    g.load_checkpoint_nodes(&[
        node(7, &[("dup", Value::Float(1.0))]),
        node(7, &[("dup", Value::Bool(true))]),
    ])
    .unwrap();
    g.load_checkpoint_rels(&[Relationship::new(
        0,
        0,
        1,
        "T".into(),
        PropertyMap::share(PropertyMap::from(payment("t", 1, 2))),
    )])
    .unwrap();
    g.finish_restore();
    // A restored row is born at timestamp 1: the walk reads at the commit
    // timestamp the load sets.
    relate_engine_api::GraphImport::set_commit_ts(&g, 1);
    assert_counts_equal_a_walk(&g);
    assert_eq!(g.property_counts(EntityKind::Node).rows, 4);
    assert_eq!(
        g.property_counts(EntityKind::Node).keys["dup"].non_null(),
        1,
        "the replaced row of a duplicated id is not counted"
    );
}

/// A seeded random workload of every mutation, the counters compared with
/// a walk after each commit.
#[test]
fn random_workloads_never_drift_from_a_walk() {
    use relate_test_support::rng::Rng;
    fn below(rng: &mut Rng, bound: usize) -> usize {
        usize::try_from(rng.below(bound as u64)).expect("a bound below usize")
    }
    let value = |rng: &mut Rng| match below(rng, 7) {
        0 => Value::Int(below(rng, 100) as i64),
        1 => string("s"),
        2 => Value::Float(1.5),
        3 => Value::Bool(true),
        4 => list(),
        5 => vector(1 + below(rng, 3)),
        _ => Value::Null,
    };
    const KEYS: [&str; 5] = ["a", "b", "c", "id", "amount"];
    for seed in 0..8u64 {
        let mut rng = Rng(seed);
        let g = Graph::default();
        let (mut nodes, mut rels) = (Vec::new(), Vec::new());
        for _round in 0..30 {
            g.begin_write().unwrap();
            for _ in 0..12 {
                match below(&mut rng, 8) {
                    0 | 1 => {
                        let mut p = BTreeMap::new();
                        for _ in 0..below(&mut rng, 4) {
                            p.insert(KEYS[below(&mut rng, 5)].to_owned(), value(&mut rng));
                        }
                        nodes.push(g.create_node(vec![], p).unwrap());
                    }
                    2 | 3 if !nodes.is_empty() => {
                        let id = nodes[below(&mut rng, nodes.len())];
                        g.set_property_node(id, KEYS[below(&mut rng, 5)], value(&mut rng))
                            .unwrap();
                    }
                    4 if nodes.len() > 1 => {
                        let at = below(&mut rng, nodes.len());
                        let id = nodes.swap_remove(at);
                        g.delete_node(id, true).unwrap();
                        rels.retain(|r| g.rel_exists(*r));
                    }
                    5 if nodes.len() > 1 => {
                        let (s, e) = (
                            nodes[below(&mut rng, nodes.len())],
                            nodes[below(&mut rng, nodes.len())],
                        );
                        let p = if below(&mut rng, 2) == 0 {
                            payment("t", below(&mut rng, 9) as i64, below(&mut rng, 9) as i64)
                        } else {
                            props(&[(KEYS[below(&mut rng, 5)], value(&mut rng))])
                        };
                        rels.push(g.create_rel(s, e, "T".into(), p).unwrap());
                    }
                    6 if !rels.is_empty() => {
                        let id = rels[below(&mut rng, rels.len())];
                        g.set_property_rel(id, KEYS[below(&mut rng, 5)], value(&mut rng))
                            .unwrap();
                    }
                    7 if !rels.is_empty() => {
                        let at = below(&mut rng, rels.len());
                        g.delete_rel(rels.swap_remove(at));
                    }
                    _ => {}
                }
            }
            if below(&mut rng, 6) == 0 {
                g.abort_write();
                nodes.retain(|n| g.node_exists(*n));
                rels.retain(|r| g.rel_exists(*r));
            } else {
                g.commit_write();
            }
            assert_counts_equal_a_walk(&g);
        }
        let kept = (
            g.property_counts(EntityKind::Node),
            g.property_counts(EntityKind::Relationship),
        );
        g.rebuild_property_counts();
        assert_eq!(g.property_counts(EntityKind::Node), kept.0);
        assert_eq!(g.property_counts(EntityKind::Relationship), kept.1);
    }
}

/// A WAL replay may re-create an id that is still live (the checkpoint
/// already holds it): the new row replaces the old one in the counts rather
/// than adding to it.
#[test]
fn a_replayed_recreate_over_a_live_id_replaces_its_counts() {
    use std::sync::Arc;
    let g = Graph::default();
    let node =
        |id, p: BTreeMap<String, Value>| RedoOp::create_node(id, Arc::new(vec!["L".to_owned()]), p);
    g.apply_redo(
        vec![
            node(0, props(&[("a", Value::Int(1)), ("b", string("x"))])),
            node(1, BTreeMap::new()),
            RedoOp::create_rel(0, 0, 1, "T".into(), props(&[("w", Value::Int(1))])),
        ],
        1,
    )
    .unwrap();
    g.apply_replayed_redo(
        vec![
            node(0, props(&[("a", string("again"))])),
            RedoOp::create_rel(0, 0, 1, "T".into(), payment("t", 1, 2)),
        ],
        2,
    )
    .unwrap();
    assert_counts_equal_a_walk(&g);
}
