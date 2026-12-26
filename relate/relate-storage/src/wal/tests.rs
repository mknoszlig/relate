use super::*;
use crate::vfs::{BundleVfs, NativeVfs, VfsFile, VfsMeta};
use std::io::SeekFrom;
use std::sync::Arc;

#[path = "tests/accounting.rs"]
mod accounting;
#[path = "tests/encoded.rs"]
mod encoded;
#[path = "tests/encoded_contracts.rs"]
mod encoded_contracts;
#[path = "tests/faults.rs"]
mod faults;
#[path = "tests/follow.rs"]
mod follow;
#[path = "tests/follow_contracts.rs"]
mod follow_contracts;
#[path = "tests/lifecycle.rs"]
mod lifecycle;
#[path = "tests/model_check_crash.rs"]
mod model_check_crash;
#[path = "tests/model_check_encoded.rs"]
mod model_check_encoded;
#[path = "tests/model_check_wal.rs"]
mod model_check_wal;
#[path = "tests/older_magic.rs"]
mod older_magic;
#[path = "tests/ontology_magic.rs"]
mod ontology_magic;
#[path = "tests/open.rs"]
mod open;
#[path = "tests/payload_cap.rs"]
mod payload_cap;
#[path = "tests/rotation_contracts.rs"]
mod rotation_contracts;
#[path = "tests/scan_contracts.rs"]
mod scan_contracts;
#[path = "tests/segment_inventory.rs"]
mod segment_inventory;
#[path = "tests/state_contracts.rs"]
mod state_contracts;
#[path = "tests/undecodable.rs"]
mod undecodable;

/// First eight bytes of a segment file: its identity magic.
fn segment_magic(vfs: &dyn Vfs, path: &str) -> [u8; 8] {
    crate::vfs::read_to_vec(vfs, path).unwrap()[..8]
        .try_into()
        .unwrap()
}

fn write_frame(vfs: &dyn Vfs, path: &str, payload: &[u8]) {
    let mut f = vfs.open(path, VfsOpen::append_create()).unwrap();
    f.write_all(&crc32fast::hash(payload).to_le_bytes())
        .unwrap();
    f.write_all(&(payload.len() as u32).to_le_bytes()).unwrap();
    f.write_all(payload).unwrap();
}

fn ontology_set() -> RedoOp {
    RedoOp::OntologySet {
        database: "neo4j".into(),
        spec: "{}".into(),
    }
}

fn ontology_drop() -> RedoOp {
    RedoOp::OntologyDrop {
        database: "neo4j".into(),
    }
}

/// A `wal/` directory whose one segment heads with the pre-ADR-0735
/// ontology magic (`MDBWAL02`) and holds a single frame of `ops` at lsn 1.
fn seed_legacy_mdbwal02(ops: Vec<RedoOp>) -> Arc<MemoryVfs> {
    let payload = serde_json::to_vec(&WalRecord {
        lsn: 1,
        commit_ts: 1,
        ops,
    })
    .unwrap();
    let vfs = Arc::new(MemoryVfs::new());
    vfs.create_dir_all("wal").unwrap();
    write_magic(
        &*vfs,
        "wal/00000001.log",
        SegmentMagic::PrePackedOntology.bytes(),
        true,
    )
    .unwrap();
    write_frame(&*vfs, "wal/00000001.log", &payload);
    vfs
}

fn write_header(vfs: &dyn Vfs, path: &str, len: u32) {
    let mut f = vfs.open(path, VfsOpen::append_create()).unwrap();
    f.write_all(&0u32.to_le_bytes()).unwrap();
    f.write_all(&len.to_le_bytes()).unwrap();
}

#[test]
fn crc_valid_max_commit_timestamp_is_a_storage_error_and_previous_value_replays() {
    for ts in [u64::MAX - 1, u64::MAX] {
        let vfs = Arc::new(MemoryVfs::new());
        write_magic(&*vfs, "00000001.log", MAGIC, true).unwrap();
        let bytes = serde_json::to_vec(&WalRecord {
            lsn: 1,
            commit_ts: ts,
            ops: vec![],
        })
        .unwrap();
        write_frame(&*vfs, "00000001.log", &bytes);
        if ts == u64::MAX {
            let err = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "", 0)
                .err()
                .unwrap();
            assert!(matches!(err, Error::Storage(_)), "{err}");
            assert!(err.to_string().contains("timestamp"), "{err}");
        } else {
            let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "", 0).unwrap();
            assert_eq!(wal.replay(0).unwrap()[0].commit_ts, ts);
            let before = vfs.metadata("00000001.log").unwrap().len;
            assert!(matches!(
                wal.append_commit(u64::MAX, &[]),
                Err(Error::Storage(_))
            ));
            assert_eq!(vfs.metadata("00000001.log").unwrap().len, before);
            assert_eq!(wal.records_after(0, 1).unwrap()[0].commit_ts, ts);
        }
    }
}

#[test]
fn append_rejects_zero_repeated_and_backward_timestamps_before_writing() {
    let vfs = Arc::new(MemoryVfs::new());
    let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "", 0).unwrap();
    let rejects_without_writing = |wal: &mut Wal, ts| {
        let before = crate::vfs::read_to_vec(&*vfs, "00000001.log").unwrap();
        let (lsn, bytes, commits, last_ts) = (wal.lsn, wal.bytes, wal.commits, wal.last_commit_ts);
        assert!(matches!(wal.append_record(ts, &[]), Err(Error::Storage(_))));
        assert_eq!(
            (wal.lsn, wal.bytes, wal.commits, wal.last_commit_ts),
            (lsn, bytes, commits, last_ts)
        );
        assert_eq!(
            crate::vfs::read_to_vec(&*vfs, "00000001.log").unwrap(),
            before
        );
    };
    rejects_without_writing(&mut wal, 0);
    wal.append_commit(2, &[]).unwrap();
    for ts in [1, 2, 0] {
        rejects_without_writing(&mut wal, ts);
    }
    assert_eq!(wal.append_commit(3, &[]).unwrap(), 2);
    assert_eq!(wal.replay(0).unwrap().len(), 2);
}

#[test]
fn scan_rejects_zero_or_nonforward_commits_even_below_checkpoint_and_across_segments() {
    for (bad_ts, separate_segment) in [(0, false), (2, false), (1, true), (2, true)] {
        let vfs = Arc::new(MemoryVfs::new());
        let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "", 0).unwrap();
        wal.append_commit(2, &[]).unwrap();
        if separate_segment {
            wal.rotate().unwrap();
        }
        let path = if separate_segment {
            "00000002.log"
        } else {
            "00000001.log"
        };
        let bytes = serde_json::to_vec(&WalRecord {
            lsn: 2,
            commit_ts: bad_ts,
            ops: vec![],
        })
        .unwrap();
        write_frame(&*vfs, path, &bytes);

        for err in [
            wal.replay(1).unwrap_err(),
            wal.records_after(0, 2).unwrap_err(),
            Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "", 1)
                .err()
                .unwrap(),
        ] {
            assert!(matches!(err, Error::Storage(_)), "{bad_ts}: {err}");
            assert!(err.to_string().contains("timestamp"), "{err}");
        }
    }
}

#[test]
fn read_cursor_rejects_nonforward_timestamp_in_later_frame() {
    let vfs = Arc::new(MemoryVfs::new());
    let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "", 0).unwrap();
    wal.append_commit(2, &[]).unwrap();
    assert_eq!(wal.records_after(0, 1).unwrap()[0].commit_ts, 2);
    let bytes = serde_json::to_vec(&WalRecord {
        lsn: 2,
        commit_ts: 2,
        ops: vec![],
    })
    .unwrap();
    write_frame(&*vfs, "00000001.log", &bytes);
    wal.lsn = 2; // Simulate the newly persisted second frame in this open handle.
    let err = wal.records_after(1, 1).unwrap_err();
    assert!(matches!(err, Error::Storage(_)), "{err}");
    assert!(err.to_string().contains("timestamp"), "{err}");
}

#[test]
fn every_invalid_redo_id_is_rejected_on_read_and_direct_append() {
    use relate_core::Value;
    use relate_executor::PullKind;

    let node = |id| RedoOp::CreateNode {
        id,
        labels: Arc::new(vec![]),
        properties: std::sync::Arc::new(relate_core::PropertyMap::new()),
    };
    let rel = |id, start, end| RedoOp::CreateRel {
        id,
        start,
        end,
        rel_type: "R".into(),
        properties: std::sync::Arc::new(relate_core::PropertyMap::new()),
    };
    let invalid_ops = |bad| {
        vec![
            node(bad),
            rel(bad, 0, 0),
            rel(0, bad, 0),
            rel(0, 0, bad),
            RedoOp::DeleteNode { id: bad },
            RedoOp::DeleteRel { id: bad },
            RedoOp::SetNodeProp {
                id: bad,
                key: "k".into(),
                value: Value::Int(-1),
            },
            RedoOp::RemoveNodeProp {
                id: bad,
                key: "k".into(),
            },
            RedoOp::SetRelProp {
                id: bad,
                key: "k".into(),
                value: Value::Int(-1),
            },
            RedoOp::RemoveRelProp {
                id: bad,
                key: "k".into(),
            },
            RedoOp::AddLabels {
                id: bad,
                labels: vec!["L".into()],
            },
            RedoOp::RemoveLabels {
                id: bad,
                labels: vec!["L".into()],
            },
            RedoOp::PullIdentityPut {
                source: "source".into(),
                kind: PullKind::Node,
                remote_id: "-1".into(),
                local_id: bad,
            },
            RedoOp::PullIdentityPut {
                source: "source".into(),
                kind: PullKind::Rel,
                remote_id: i64::MAX.to_string(),
                local_id: bad,
            },
        ]
    };
    for (case, op) in [-1, i64::MAX].into_iter().flat_map(invalid_ops).enumerate() {
        let vfs = Arc::new(MemoryVfs::new());
        let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "", 0).unwrap();
        wal.append_commit(1, &[node(0)]).unwrap();
        let before = crate::vfs::read_to_vec(&*vfs, "00000001.log").unwrap();
        let (lsn, bytes, commits) = (wal.lsn, wal.bytes, wal.commits);
        // The valid first operation must not be installed if a later one fails.
        let err = wal.append_record(2, &[node(1), op.clone()]).unwrap_err();
        assert!(matches!(err, Error::Storage(_)), "case {case}: {err}");
        assert_eq!(
            (wal.lsn, wal.bytes, wal.commits),
            (lsn, bytes, commits),
            "case {case}"
        );
        assert_eq!(
            crate::vfs::read_to_vec(&*vfs, "00000001.log").unwrap(),
            before
        );
        drop(wal);
        let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "", 0).unwrap();
        assert_eq!(wal.replay(0).unwrap().len(), 1);
        let bytes = serde_json::to_vec(&WalRecord {
            lsn: 2,
            commit_ts: 2,
            ops: vec![node(1), op],
        })
        .unwrap();
        write_frame(&*vfs, "00000001.log", &bytes);
        for err in [
            wal.replay(0).unwrap_err(),
            wal.records_after(0, 2).unwrap_err(),
            Wal::open(vfs as Arc<dyn Vfs>, "", 0).err().unwrap(),
        ] {
            assert!(matches!(err, Error::Storage(_)), "case {case}: {err}");
        }
    }
}

#[test]
fn pull_identity_remote_id_and_property_values_are_not_local_ids() {
    use relate_core::Value;
    use relate_executor::PullKind;

    let mut wal = Wal::memory();
    let ops = [
        RedoOp::PullIdentityPut {
            source: "-1".into(),
            kind: PullKind::Rel,
            remote_id: i64::MAX.to_string(),
            local_id: i64::MAX - 1,
        },
        RedoOp::SetNodeProp {
            id: 0,
            key: "-1".into(),
            value: Value::Int(i64::MAX),
        },
    ];
    wal.append_commit(1, &ops).unwrap();
    assert_eq!(wal.replay(0).unwrap()[0].ops, ops);
}

#[test]
fn wal_short_active_header_replays_prefix_and_is_removed() {
    let vfs = Arc::new(MemoryVfs::new());
    let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "", 0).unwrap();
    append_n(&mut wal, 1);
    drop(wal);
    vfs.open("00000001.log", VfsOpen::append_create())
        .unwrap()
        .write_all(&[1, 2, 3])
        .unwrap();
    let mut wal = Wal::open(vfs, "", 0).unwrap();
    assert_eq!(wal.replay(0).unwrap().len(), 1);
    wal.append_commit(2, &[]).unwrap();
    assert_eq!(wal.replay(0).unwrap().len(), 2);
}

/// The WAL image two relaxed rotations leave when the second rotation's
/// closed segment lost its contents: segment 1 holds record 1, closed
/// segment 2 is empty, and active segment 3 is empty.
fn wal_with_empty_closed_segment() -> Arc<MemoryVfs> {
    let vfs = Arc::new(MemoryVfs::new());
    let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0).unwrap();
    wal.append_record(1, &[]).unwrap();
    wal.rotate_relaxed().unwrap();
    wal.append_record(2, &[]).unwrap();
    wal.rotate_relaxed().unwrap();
    drop(wal);
    vfs.open("wal/00000002.log", VfsOpen::create_truncate())
        .unwrap();
    vfs
}

fn file_wal() -> (tempfile::TempDir, Wal) {
    let dir = tempfile::tempdir().unwrap();
    let vfs = Arc::new(NativeVfs::new(dir.path()));
    let wal = Wal::open(vfs, "", 0).unwrap();
    (dir, wal)
}

fn bundle_wal() -> (tempfile::TempDir, Arc<BundleVfs>, Wal) {
    let dir = tempfile::tempdir().unwrap();
    let vfs = Arc::new(BundleVfs::open_or_create(dir.path().join("graph.rl")).unwrap());
    let wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0).unwrap();
    (dir, vfs, wal)
}

fn append_n(wal: &mut Wal, n: usize) {
    let start = wal.last_commit_ts;
    for i in 0..n {
        wal.append_commit(start + i as u64 + 1, &[]).unwrap();
    }
}

#[test]
fn old_shape_wal_json_replays_on_typed_code() {
    use relate_core::Value;
    use relate_executor::Graph;

    // Exact old on-disk shape: `properties`/`value` are tagged JSON maps
    // (`{"t":"string","v":...}`), not the new typed codec.
    let payload = br#"{
        "lsn": 1,
        "commit_ts": 42,
        "ops": [
            {"op":"CreateNode","id":1,"labels":["Person"],
             "properties":{"name":{"t":"string","v":"Alice"},"age":{"t":"int","v":30}}},
            {"op":"CreateNode","id":2,"labels":["Person"],"properties":{}},
            {"op":"CreateRel","id":10,"start":1,"end":2,"rel_type":"KNOWS",
             "properties":{"weight":{"t":"float","v":1.5}}},
            {"op":"SetRelProp","id":10,"key":"since","value":{"t":"int","v":2020}}
        ]
    }"#;

    // Write it as a real segment: magic + (crc, len, payload) frame.
    let dir = tempfile::tempdir().unwrap();
    let mut seg = std::fs::File::create(dir.path().join("00000001.log")).unwrap();
    use std::io::Write;
    seg.write_all(MAGIC).unwrap();
    seg.write_all(&crc32fast::hash(payload).to_le_bytes())
        .unwrap();
    seg.write_all(&(payload.len() as u32).to_le_bytes())
        .unwrap();
    seg.write_all(payload).unwrap();
    drop(seg);

    // Decode exactly as `Wal::open` / `Wal::replay` do.
    let wal = Wal::open(Arc::new(NativeVfs::new(dir.path())), "", 0).unwrap();
    let recs = wal.replay(0).unwrap();
    assert_eq!(recs.len(), 1, "old-shape record must decode cleanly");
    let rec = &recs[0];
    assert_eq!((rec.lsn, rec.commit_ts), (1, 42));
    assert_eq!(rec.ops.len(), 4);

    let g = Graph::default();
    g.apply_redo(rec.ops.clone(), rec.commit_ts).unwrap();

    let ts = g.commit_ts();
    assert_eq!(g.live_node_count(), 2);
    assert_eq!(
        g.node_prop_at(1, ts, "name"),
        Some(Value::String("Alice".into()))
    );
    assert_eq!(g.node_prop_at(1, ts, "age"), Some(Value::Int(30)));
    assert_eq!(g.node_labels_at(1, ts), Some(vec!["Person".to_string()]));
    assert_eq!(g.rel_ends_at(10, ts), Some((1, 2)));
    assert_eq!(g.rel_prop_at(10, ts, "weight"), Some(Value::Float(1.5)));
    assert_eq!(g.rel_prop_at(10, ts, "since"), Some(Value::Int(2020)));
}

/// LABS-903: only a read-only WAL can release its source — an appender
/// needs the segments it writes to.
#[test]
fn a_writable_wal_refuses_to_release_its_source() {
    let mut wal = Wal::memory();
    let err = wal.release_source().unwrap_err();
    assert!(err.to_string().contains("only a read-only WAL"), "{err}");
}

/// LABS-903: a released WAL refuses a record read that would need the
/// released segments — the history left with the source, and a reader
/// must hear that, not a silent empty answer read off the fresh empty
/// segment. Caught-up polls still answer empty: nothing can ever be
/// appended to a released WAL.
#[test]
#[expect(
    clippy::clone_on_ref_ptr,
    reason = "unsizing coercion blocks Arc::clone"
)]
fn a_released_wal_refuses_record_reads_below_the_loaded_lsn() {
    let source = Arc::new(MemoryVfs::new());
    {
        let mut wal = Wal::open(source.clone(), "wal", 0).unwrap();
        wal.append_commit(
            1,
            &[RedoOp::CreateNode {
                id: 1,
                labels: Default::default(),
                properties: Default::default(),
            }],
        )
        .unwrap();
    }
    let mut wal = Wal::open_readonly(source, "wal", 0, Error::WAL_PAYLOAD_CAP_BYTES).unwrap();
    let lsn = wal.lsn;
    assert_eq!(wal.records_after(0, 10).unwrap().len(), 1);
    wal.release_source().unwrap();
    let err = wal.records_after(0, 10).unwrap_err();
    assert!(
        err.to_string().contains("the WAL source was released"),
        "{err}"
    );
    // Every record reader refuses alike — replay and the recovery cursor
    // read the same released segments, never the fresh empty one.
    let err = wal.replay(0).unwrap_err();
    assert!(
        err.to_string().contains("the WAL source was released"),
        "{err}"
    );
    assert!(wal.records_after(lsn, 10).unwrap().is_empty());
    assert!(wal.records_after(u64::MAX, 10).unwrap().is_empty());
}
