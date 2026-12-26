//! The recording wrapper: what it forwards, what it records, how it dies.

use std::io::SeekFrom;
use std::sync::Arc;

use relate_storage::{atomic_write, read_to_vec, MemoryVfs, NativeVfs, Vfs, VfsOpen};

use super::fixtures::{NO, YES};
use super::*;

fn memory() -> (Arc<MemoryVfs>, Arc<CrashVfs>) {
    let mem = Arc::new(MemoryVfs::new());
    let vfs = CrashVfs::over(Arc::clone(&mem) as _, true);
    (mem, vfs)
}

#[test]
fn forwards_to_the_inner_vfs_and_reports_the_durable_flag() {
    let (mem, vfs) = memory();
    assert!(vfs.durable());
    assert!(!CrashVfs::over(Arc::new(MemoryVfs::new()), false).durable());
    vfs.create_dir_all_for_atomic("d/e").unwrap();
    let mut f = vfs.open("d/f", VfsOpen::create_truncate()).unwrap();
    f.write_all(b"hello").unwrap();
    f.seek(SeekFrom::Start(0)).unwrap();
    let mut buf = [0u8; 5];
    f.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"hello");
    assert_eq!(f.len().unwrap(), 5);
    assert_eq!(read_to_vec(&*mem, "d/f").unwrap(), b"hello");
    assert!(vfs.exists("d/f").unwrap());
    assert_eq!(vfs.list_dir("d").unwrap(), vec!["f".to_owned()]);
    assert_eq!(vfs.metadata("d/f").unwrap().len, 5);
}

#[test]
fn records_every_mutating_call_in_order_with_offsets_and_bytes() {
    let (_, vfs) = memory();
    let mut f = vfs.open("a", VfsOpen::create_truncate()).unwrap();
    f.write_all(b"abcd").unwrap();
    f.seek(SeekFrom::Start(1)).unwrap();
    f.write_all(b"XY").unwrap();
    f.sync_all().unwrap();
    f.durability_barrier().unwrap();
    f.set_len(3).unwrap();
    drop(f);
    let mut g = vfs.open("a", VfsOpen::append_create()).unwrap();
    g.write_all(b"!").unwrap();
    drop(g);
    vfs.rename("a", "b").unwrap();
    vfs.sync_dir("").unwrap();
    vfs.remove_file("b").unwrap();
    vfs.remove_dir_all("d").unwrap();
    let p = |s: &str| s.to_owned();
    assert_eq!(
        vfs.trace(),
        vec![
            VfsEvent::Create { path: p("a") },
            VfsEvent::Write {
                path: p("a"),
                off: 0,
                data: b"abcd".to_vec()
            },
            VfsEvent::Write {
                path: p("a"),
                off: 1,
                data: b"XY".to_vec()
            },
            VfsEvent::FileSync { path: p("a") },
            VfsEvent::Barrier { path: p("a") },
            VfsEvent::SetLen {
                path: p("a"),
                len: 3
            },
            VfsEvent::Write {
                path: p("a"),
                off: 3,
                data: b"!".to_vec()
            },
            VfsEvent::Rename {
                from: p("a"),
                to: p("b")
            },
            VfsEvent::DirSync { dir: p("") },
            VfsEvent::Remove { path: p("b") },
            VfsEvent::RemoveTree { path: p("d") },
        ]
    );
}

#[test]
fn reads_opens_without_creation_and_failed_calls_record_nothing() {
    let (_, vfs) = memory();
    drop(vfs.open("f", VfsOpen::create_truncate()).unwrap());
    let before = vfs.trace();
    let r = vfs.open("f", VfsOpen::read_only()).unwrap();
    assert_eq!(r.len().unwrap(), 0);
    drop(vfs.open("f", VfsOpen::read_write()).unwrap());
    assert!(vfs.rename("missing", "x").is_err());
    assert!(vfs.open("missing", VfsOpen::read_only()).is_err());
    assert_eq!(vfs.trace(), before);
}

#[test]
fn a_truncating_reopen_and_an_exclusive_create_are_traced_by_what_they_did() {
    let (_, vfs) = memory();
    let mut f = vfs.open("f", VfsOpen::create_truncate()).unwrap();
    f.write_all(b"x").unwrap();
    drop(f);
    drop(vfs.open("f", VfsOpen::create_truncate()).unwrap());
    assert!(vfs.open_exclusive("f").unwrap().is_none(), "occupied name");
    assert!(vfs.open_exclusive("g").unwrap().is_some());
    assert_eq!(
        vfs.trace(),
        vec![
            VfsEvent::Create { path: "f".into() },
            VfsEvent::Write {
                path: "f".into(),
                off: 0,
                data: b"x".to_vec()
            },
            VfsEvent::SetLen {
                path: "f".into(),
                len: 0
            },
            VfsEvent::Create { path: "g".into() },
        ]
    );
}

#[test]
fn remove_files_and_empty_namespace_are_traced() {
    let (_, vfs) = memory();
    for name in ["a", "b"] {
        drop(vfs.open(name, VfsOpen::create_truncate()).unwrap());
    }
    vfs.remove_files(&["a".to_owned(), "b".to_owned()]).unwrap();
    vfs.empty_namespace().unwrap();
    let trace = vfs.trace();
    assert_eq!(trace[2], VfsEvent::Remove { path: "a".into() });
    assert_eq!(trace[3], VfsEvent::Remove { path: "b".into() });
    assert_eq!(
        trace[4],
        VfsEvent::RemoveTree {
            path: String::new()
        }
    );
}

#[test]
fn marks_are_recorded_and_are_not_crash_points() {
    let (_, vfs) = memory();
    vfs.mark(Annotation::new("ack", &[7]));
    drop(vfs.open("f", VfsOpen::create_truncate()).unwrap());
    let trace = vfs.trace();
    assert_eq!(trace[0], VfsEvent::Mark(Annotation::new("ack", &[7])));
    assert_eq!(crash_points(&trace).collect::<Vec<_>>(), vec![0, 2]);
}

#[test]
fn crash_now_kills_every_call_and_freezes_the_trace() {
    let (mem, vfs) = memory();
    let mut f = vfs.open("f", VfsOpen::create_truncate()).unwrap();
    f.write_all(b"a").unwrap();
    assert_eq!(vfs.state(), CrashState::Live);
    vfs.crash_now();
    assert_eq!(vfs.state(), CrashState::Dead);
    assert!(f.write_all(b"b").is_err());
    assert!(f.sync_all().is_err());
    assert!(f.read_exact(&mut [0u8; 1]).is_err());
    assert!(f.len().is_err());
    assert!(vfs.open("g", VfsOpen::create_truncate()).is_err());
    assert!(vfs.exists("f").is_err());
    assert!(vfs.rename("f", "h").is_err());
    vfs.mark(Annotation::new("late", &[]));
    assert_eq!(vfs.trace().len(), 2);
    assert_eq!(
        read_to_vec(&*mem, "f").unwrap(),
        b"a",
        "nothing reached the inner VFS"
    );
}

#[test]
fn arm_crash_after_lets_n_mutating_calls_through_then_dies_before_the_next() {
    let (mem, vfs) = memory();
    vfs.arm_crash_after(2);
    let mut f = vfs.open("f", VfsOpen::create_truncate()).unwrap(); // call 1 (create)
    assert_eq!(vfs.state(), CrashState::Armed { remaining: 1 });
    assert!(vfs.exists("f").unwrap(), "reads do not spend the budget");
    f.write_all(b"a").unwrap(); // call 2
    assert_eq!(vfs.state(), CrashState::Armed { remaining: 0 });
    assert!(f.write_all(b"b").is_err());
    assert_eq!(vfs.state(), CrashState::Dead);
    assert_eq!(vfs.trace().len(), 2);
    assert_eq!(read_to_vec(&*mem, "f").unwrap(), b"a");
}

#[test]
fn revive_serves_calls_again_over_the_same_trace_and_disk() {
    let (mem, vfs) = memory();
    vfs.arm_crash_after(2);
    let mut f = vfs.open("f", VfsOpen::create_truncate()).unwrap();
    f.write_all(b"a").unwrap();
    assert!(f.write_all(b"b").is_err());
    assert_eq!(vfs.state(), CrashState::Dead);
    vfs.revive();
    assert_eq!(vfs.state(), CrashState::Live);
    assert_eq!(vfs.trace().len(), 2, "the refused call left no event");
    f.write_all(b"c").unwrap();
    assert_eq!(vfs.trace().len(), 3);
    assert_eq!(read_to_vec(&*mem, "f").unwrap(), b"ac");
    vfs.revive();
    assert_eq!(
        vfs.state(),
        CrashState::Live,
        "reviving a live wrapper is a no-op"
    );
}

#[test]
fn a_non_mutating_open_spends_no_budget_but_dies_if_already_dead() {
    let (_, vfs) = memory();
    drop(vfs.open("f", VfsOpen::create_truncate()).unwrap());
    vfs.arm_crash_after(0);
    assert!(vfs.open("f", VfsOpen::read_only()).is_ok());
    assert!(
        vfs.open("f", VfsOpen::read_write()).is_err(),
        "out of budget: dies before running"
    );
}

#[test]
fn atomic_write_traces_the_temp_sync_rename_dirsync_shape() {
    let (_, vfs) = memory();
    atomic_write(&*vfs, "d/manifest", b"payload").unwrap();
    let trace = vfs.trace();
    let kinds: Vec<&str> = trace
        .iter()
        .map(|e| match e {
            VfsEvent::Create { .. } => "create",
            VfsEvent::Write { .. } => "write",
            VfsEvent::FileSync { .. } => "sync",
            VfsEvent::Rename { .. } => "rename",
            VfsEvent::DirSync { .. } => "dirsync",
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(kinds, vec!["create", "write", "sync", "rename", "dirsync"]);
    let last = trace.len();
    // Before the directory sync the strict-POSIX power-loss image has nothing.
    let before = crash_image(&trace, last - 1, &Persistence::PowerLoss, &NO).unwrap();
    assert!(before.paths().is_empty());
    let after = crash_image(&trace, last, &Persistence::PowerLoss, &NO).unwrap();
    assert_eq!(after.paths(), vec!["d/manifest"]);
    assert_eq!(after.file("d/manifest"), Some(&b"payload"[..]));
}

#[test]
fn the_kill_image_at_the_end_equals_the_inner_vfs() {
    let (mem, vfs) = memory();
    atomic_write(&*vfs, "w/a", b"one").unwrap();
    let mut f = vfs.open("w/b", VfsOpen::append_create()).unwrap();
    f.write_all(b"two").unwrap();
    f.set_len(2).unwrap();
    drop(f);
    atomic_write(&*vfs, "w/a", b"three").unwrap();
    vfs.remove_file("w/b").unwrap();
    let trace = vfs.trace();
    let kill = crash_image(&trace, trace.len(), &Persistence::Kill, &YES).unwrap();
    assert_eq!(kill.paths(), vec!["w/a"]);
    assert_eq!(
        kill.file("w/a"),
        Some(read_to_vec(&*mem, "w/a").unwrap().as_slice())
    );
    assert_eq!(mem.list_dir("w").unwrap(), vec!["a".to_owned()]);
}

#[test]
fn a_native_inner_vfs_records_the_same_and_images_round_trip_to_disk() {
    let live = tempfile::tempdir().unwrap();
    let vfs = CrashVfs::over(Arc::new(NativeVfs::new(live.path())), true);
    vfs.create_dir_all_for_atomic("wal/x").unwrap();
    atomic_write(&*vfs, "wal/seg", b"abc").unwrap();
    let mut f = vfs.open("wal/tail", VfsOpen::append_create()).unwrap();
    f.write_all(b"unsynced").unwrap();
    drop(f);
    let trace = vfs.trace();
    let kill = crash_image(&trace, trace.len(), &Persistence::Kill, &YES).unwrap();
    assert_eq!(std::fs::read(live.path().join("wal/seg")).unwrap(), b"abc");
    assert_eq!(kill.file("wal/tail"), Some(&b"unsynced"[..]));
    let loss = crash_image(&trace, trace.len(), &Persistence::PowerLoss, &YES).unwrap();
    assert_eq!(loss.paths(), vec!["wal/seg"]);

    let reopened = tempfile::tempdir().unwrap();
    let native = materialize_native(&loss, reopened.path()).unwrap();
    assert_eq!(read_to_vec(&*native, "wal/seg").unwrap(), b"abc");
    assert!(!native.exists("wal/tail").unwrap());
    let memory = materialize_memory(&loss).unwrap();
    assert_eq!(read_to_vec(&*memory, "wal/seg").unwrap(), b"abc");
}

#[test]
fn over_image_seeds_the_trace_so_every_crash_keeps_the_base() {
    let base = CrashImage::new([
        ("wal/seg".to_owned(), b"base".to_vec()),
        ("manifest".to_owned(), Vec::new()),
    ]);
    let vfs = CrashVfs::over_image(&base, true).unwrap();
    let mut f = vfs.open("wal/seg", VfsOpen::append_create()).unwrap();
    f.write_all(b"+new").unwrap();
    drop(f);
    let trace = vfs.trace();
    for policy in [YES, NO] {
        let loss = crash_image(&trace, trace.len(), &Persistence::PowerLoss, &policy).unwrap();
        assert_eq!(loss, base, "an unsynced append is lost, the base is not");
    }
    let kill = crash_image(&trace, trace.len(), &Persistence::Kill, &NO).unwrap();
    assert_eq!(kill.file("wal/seg"), Some(&b"base+new"[..]));
}

#[test]
fn removing_a_missing_file_records_no_event() {
    let (_mem, vfs) = memory();
    vfs.remove_file("ghost").unwrap();
    vfs.remove_files(&["ghost".to_owned()]).unwrap();
    assert!(vfs.trace().is_empty());
    let mut f = vfs.open("f", VfsOpen::create_truncate()).unwrap();
    f.write_all(b"x").unwrap();
    drop(f);
    vfs.remove_files(&["f".to_owned(), "f".to_owned()]).unwrap();
    let trace = vfs.trace();
    let image = crash_image(&trace, trace.len(), &Persistence::Kill, &NO).unwrap();
    assert!(image.paths().is_empty());
}

#[test]
fn a_dead_wrapper_hands_out_no_writer_lease() {
    let (_mem, vfs) = memory();
    vfs.crash_now();
    assert!(vfs.take_writer_lease().is_none());
}

#[test]
fn the_refused_call_is_the_one_the_budget_killed_not_the_last_one_served() {
    let (_, vfs) = memory();
    drop(vfs.open("a", VfsOpen::create_truncate()).unwrap());
    drop(vfs.open("b", VfsOpen::create_truncate()).unwrap());
    assert_eq!(vfs.refused_call(), None, "nothing was refused yet");
    vfs.arm_crash_after(1);
    vfs.rename("a", "c").unwrap(); // the served neighbour
    assert!(vfs.remove_file("b").is_err()); // the call the kill hit
    assert!(
        matches!(vfs.trace().last(), Some(VfsEvent::Rename { .. })),
        "the trace ends at the served call"
    );
    assert_eq!(
        vfs.refused_call(),
        Some(RefusedCall::Remove {
            paths: vec!["b".to_string()]
        })
    );
    // A dead process refuses more calls; the first refusal stays the kill.
    assert!(vfs.sync_dir("").is_err());
    assert_eq!(
        vfs.refused_call(),
        Some(RefusedCall::Remove {
            paths: vec!["b".to_string()]
        })
    );
}

#[test]
fn arming_again_clears_the_refused_call_and_a_live_wrapper_has_none() {
    let (_, vfs) = memory();
    vfs.arm_crash_after(0);
    assert!(vfs.open("f", VfsOpen::create_truncate()).is_err());
    assert_eq!(
        vfs.refused_call(),
        Some(RefusedCall::Open {
            path: "f".to_string()
        })
    );
    vfs.revive();
    vfs.arm_crash_after(5);
    assert_eq!(vfs.refused_call(), None);
}
