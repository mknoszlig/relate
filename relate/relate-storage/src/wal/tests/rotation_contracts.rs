//! The rotation cluster's contracts (ADR-0020, ADR-0077): an empty segment
//! is never rotated away, a barriered rotation makes the new segment's magic
//! and directory entry durable while a relaxed one does not, an ontology op
//! closes an empty segment without a high-water mark, and a trimmed active
//! segment is replaced under a fresh id. Each test reads an independent
//! reference: the segment files, the VFS event trace, or the recycle result.

use super::lifecycle::TraceVfs;
use super::*;
use relate_test_support::crash_vfs::VfsEvent;

fn wal_on_trace() -> (Arc<TraceVfs>, Wal) {
    let vfs = TraceVfs::new();
    let wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0).unwrap();
    (vfs, wal)
}

#[test]
fn rotating_an_empty_segment_changes_nothing() {
    let (dir, mut wal) = file_wal();
    assert_eq!(wal.rotate().unwrap(), 0);
    assert_eq!(wal.rotate_relaxed().unwrap(), 0);
    assert_eq!(wal.active_seg_id(), Some(1), "no commits, nothing to close");
    assert!(!dir.path().join("00000002.log").exists());
    assert_eq!(wal.closed_segments(), 0);

    append_n(&mut wal, 2);
    let cut = wal.rotate().unwrap();
    assert_eq!(cut, 2);
    assert_eq!(wal.active_seg_id(), Some(2));
    // The fresh segment is empty again: rotating it is a no-op that reports
    // the same cut.
    assert_eq!(wal.rotate().unwrap(), 2);
    assert_eq!(wal.active_seg_id(), Some(2));
    assert!(!dir.path().join("00000003.log").exists());
    assert_eq!(wal.closed_segments(), 1);
}

#[test]
fn a_barriered_rotation_syncs_the_new_segment_and_a_relaxed_one_does_not() {
    for (relaxed, new_segment_synced) in [(false, true), (true, false)] {
        let (vfs, mut wal) = wal_on_trace();
        append_n(&mut wal, 2);
        let before = vfs.trace().len();
        if relaxed {
            wal.rotate_relaxed().unwrap();
        } else {
            wal.rotate().unwrap();
        }
        let after = vfs.trace().split_off(before);
        let synced_file = after
            .iter()
            .any(|e| matches!(e, VfsEvent::FileSync { path } if path == "wal/00000002.log"));
        let synced_dir = after
            .iter()
            .any(|e| matches!(e, VfsEvent::DirSync { dir } if dir == "wal"));
        assert_eq!(
            synced_file, new_segment_synced,
            "relaxed={relaxed}: the new magic's sync"
        );
        assert_eq!(
            synced_dir, new_segment_synced,
            "relaxed={relaxed}: the directory entry's sync"
        );
    }
}

#[test]
fn an_ontology_op_closes_an_empty_segment_without_a_high_water_mark() {
    let (dir, mut wal) = file_wal();
    append_n(&mut wal, 3);
    wal.rotate().unwrap();
    // Segment 2 is empty; the ontology record needs an `MDBWAL04` segment, so
    // the append closes segment 2 (no frames) and continues in segment 3.
    wal.append_commit(10, &[ontology_set()]).unwrap();
    assert_eq!(wal.active_seg_id(), Some(3));
    assert_eq!(wal.closed_segments(), 2);

    // Nothing covers lsn 0 yet: the segment with frames (1..=3) must stay, the
    // empty one holds no record any checkpoint could need and goes at once.
    wal.recycle(0).unwrap();
    assert!(dir.path().join("00000001.log").exists());
    assert!(
        !dir.path().join("00000002.log").exists(),
        "an empty closed segment is recyclable"
    );
    assert!(dir.path().join("00000003.log").exists());
    assert_eq!(wal.closed_segments(), 1);
    assert_eq!(
        wal.replay(0)
            .unwrap()
            .iter()
            .map(|r| r.lsn)
            .collect::<Vec<_>>(),
        vec![1, 2, 3, 4]
    );
}

#[test]
fn a_trimmed_active_segment_is_replaced_under_a_fresh_id() {
    // Complete frames, then a torn tail: the open trims it and starts a new
    // segment, so the trimmed file never regrows under the same id.
    let (dir, mut wal) = file_wal();
    append_n(&mut wal, 2);
    drop(wal);
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.path().join("00000001.log"))
        .unwrap();
    std::io::Write::write_all(&mut f, &[1, 2, 3]).unwrap();
    drop(f);
    let wal = Wal::open(Arc::new(NativeVfs::new(dir.path())), "", 0).unwrap();
    assert_eq!(wal.active_seg_id(), Some(2));
    assert!(dir.path().join("00000002.log").exists());
    assert_eq!(wal.lsn, 2);
    assert_eq!(
        wal.closed_segments(),
        1,
        "the trimmed segment is closed with its records"
    );
    assert_eq!(wal.checkpoint_pin().0, 2);
}

#[test]
fn a_torn_tail_on_a_segment_with_no_frames_is_replaced_under_a_fresh_id_too() {
    let (dir, wal) = file_wal();
    drop(wal);
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.path().join("00000001.log"))
        .unwrap();
    std::io::Write::write_all(&mut f, &[1, 2, 3]).unwrap();
    drop(f);
    let wal = Wal::open(Arc::new(NativeVfs::new(dir.path())), "", 0).unwrap();
    assert_eq!(wal.active_seg_id(), Some(2), "even with no frame to keep");
    assert!(dir.path().join("00000002.log").exists());
    assert_eq!(wal.lsn, 0);
    assert!(wal.replay(0).unwrap().is_empty());
}
