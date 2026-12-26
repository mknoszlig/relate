//! The WAL state's contracts as callers see them: which paging hints survive
//! a recycle and what the barrier's directory-entry step syncs. Each test
//! compares with an independent reference (the hint it set, the VFS event
//! trace).

use super::lifecycle::TraceVfs;
use super::*;
use relate_test_support::crash_vfs::VfsEvent;

fn hint_in(seg_id: u32) -> Option<WalCursor> {
    Some(WalCursor {
        lsn: 1,
        seg_id,
        offset: 8,
        commit_ts: 1,
    })
}

fn hinted_seg(wal: &Wal) -> Option<u32> {
    wal.state.source().unwrap().page_hint.map(|c| c.seg_id)
}

/// Segment 1 closed holding lsns 1..=3, segment 2 active holding 4..=6.
fn wal_with_one_closed_segment() -> (tempfile::TempDir, Wal) {
    let (dir, mut wal) = file_wal();
    append_n(&mut wal, 3);
    wal.rotate().unwrap();
    append_n(&mut wal, 3);
    (dir, wal)
}

#[test]
fn a_recycle_keeps_a_paging_hint_in_the_active_segment() {
    let (_dir, mut wal) = wal_with_one_closed_segment();
    assert_eq!(wal.closed_segments(), 1);
    wal.set_page_hint(hint_in(2));
    wal.recycle(3).unwrap();
    assert_eq!(
        wal.closed_segments(),
        0,
        "the dead closed segment is removed"
    );
    assert_eq!(hinted_seg(&wal), Some(2));
}

#[test]
fn a_recycle_keeps_a_paging_hint_in_a_closed_segment_it_keeps() {
    let (_dir, mut wal) = wal_with_one_closed_segment();
    wal.set_page_hint(hint_in(1));
    // Checkpoint below the closed segment's highest lsn: it stays live.
    wal.recycle(1).unwrap();
    assert_eq!(wal.closed_segments(), 1);
    assert_eq!(hinted_seg(&wal), Some(1));
}

#[test]
fn a_recycle_drops_a_paging_hint_in_a_segment_it_removes() {
    let (_dir, mut wal) = wal_with_one_closed_segment();
    wal.set_page_hint(hint_in(1));
    wal.recycle(3).unwrap();
    assert_eq!(wal.closed_segments(), 0);
    assert_eq!(hinted_seg(&wal), None);
}

#[test]
fn a_barrier_after_a_reopen_syncs_the_wal_directory() {
    let vfs = TraceVfs::new();
    {
        let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "", 0).unwrap();
        append_n(&mut wal, 2);
        wal.rotate().unwrap();
        append_n(&mut wal, 2);
    }
    // The reopen adopts the active segment with its directory entry unsynced
    // (an open cannot know what the previous process synced), so the first
    // barrier owes the directory a sync.
    let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "", 0).unwrap();
    wal.append_record(wal.last_commit_ts + 1, &[]).unwrap();
    let dir_syncs = |vfs: &TraceVfs| {
        vfs.trace()
            .iter()
            .filter(|e| matches!(e, VfsEvent::DirSync { .. }))
            .count()
    };
    let before = dir_syncs(&vfs);
    wal.sync().unwrap();
    assert!(
        dir_syncs(&vfs) > before,
        "the barrier syncs the directory entry"
    );
    let again = dir_syncs(&vfs);
    wal.append_record(wal.last_commit_ts + 1, &[]).unwrap();
    wal.sync().unwrap();
    assert_eq!(
        dir_syncs(&vfs),
        again,
        "a settled entry is not synced twice"
    );
}
