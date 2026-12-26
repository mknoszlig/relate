//! The removals a killed open may swallow ([`decide_open_outcome`]) are
//! harmless only if the next open finishes them: a leftover that survives
//! every later open would pile up. Each permitted kind is planted on a real
//! disk, the open is killed at every budget, and the next open (no kill) must
//! remove the leftover and give a clean open's answers.

use relate_storage::{SnapshotCodecKind, Vfs};
use relate_test_support::crash_vfs::CrashImage;

use super::open_kill::{run_killed_open, Failure, OpenKillRun, OpenOracle, PreRepair};
use super::open_kill_pin_tests::removal;
use super::open_kill_pins::{decide_open_outcome, OpenOutcome};
use super::open_kill_tests::try_pre_repair_after;
use super::settle::codec;
use super::{Mode, Step, Sut};

/// One leftover per kind of removal the open may swallow: the kinds
/// `decide_open_outcome` permits. The last field is whether only the Parquet
/// snapshot codec writes such a file ([`writes_node_parts`]): a build without
/// it has no `nodes/` parts, so the open owns and removes none and nothing
/// there can be swallowed.
const LEFTOVERS: [(&str, &str, bool); 2] = [
    (
        "temporary leftover",
        ".relate/schema/schema.cypher.tmp-00000000000000000000000000000001",
        false,
    ),
    (
        "nodes part",
        "nodes/0-262144-00000000000000000000000000000002.parquet",
        true,
    ),
];

/// Whether this build's snapshot codec publishes `nodes/` part files; read
/// from the codec the model reads layouts through, not from a feature flag.
fn writes_node_parts() -> bool {
    codec() == SnapshotCodecKind::Parquet
}

/// The leftovers this build's snapshot codec can produce.
fn plantable() -> impl Iterator<Item = (&'static str, &'static str)> {
    LEFTOVERS
        .into_iter()
        .filter(|(_, _, parquet_only)| !parquet_only || writes_node_parts())
        .map(|(kind, path, _)| (kind, path))
}

/// The disk a kill left, plus `leftover`.
fn with_leftover(base: &PreRepair, leftover: &str) -> PreRepair {
    let mut files: Vec<(String, Vec<u8>)> = base
        .image
        .iter()
        .map(|(path, bytes)| (path.to_string(), bytes.to_vec()))
        .collect();
    files.push((leftover.to_string(), b"leftover".to_vec()));
    PreRepair {
        image: CrashImage::new(files),
        attempted: base.attempted.clone(),
        bounds: base.bounds.clone(),
    }
}

/// The run's verdict, judged: a killed open whose rows differ from a clean
/// open's, or whose WAL listing differs beyond the pinned defects, is a
/// failure here too, since the permission to swallow a removal rests on it.
fn judged(run: &OpenKillRun, context: &str) {
    let verdict: &Result<_, Failure> = &run.verdict;
    if let Err((check, detail)) = verdict {
        panic!(
            "{context}: the open after the kill differs from a clean open ({check:?}): {detail}"
        );
    }
}

/// The verdict check bites: a flawed oracle that predicts the open loses the
/// last row makes the same run differ from "a clean open's rows", and
/// [`judged`] must go red on it, so a bad verdict cannot pass silently.
#[test]
#[should_panic(expected = "the open after the kill differs from a clean open")]
fn a_wrong_row_after_the_killed_open_turns_the_harmlessness_proof_red() {
    let mode = Mode::Snapshot;
    let steps = [Step::Commit, Step::Commit, Step::KillInCommit { after: 1 }];
    let base = try_pre_repair_after(mode, &steps).expect("the lead runs clean");
    let run = run_killed_open(mode, &base, u8::MAX, OpenOracle::LosesLastRow)
        .expect("the run itself completes");
    judged(&run, "a planted oracle flaw");
}

/// For every permitted kind and every kill budget of the open: the next open
/// removes the leftover and holds a clean open's rows (`run_killed_open`
/// judges them).
#[test]
fn the_next_open_removes_every_leftover_a_killed_open_may_swallow() {
    for mode in [Mode::Full, Mode::Snapshot] {
        let steps = [
            Step::Commit,
            Step::Checkpoint,
            Step::Commit,
            Step::KillInCommit { after: 1 },
        ];
        let base = try_pre_repair_after(mode, &steps).expect("the lead runs clean");
        for (kind, path) in plantable() {
            let pre = with_leftover(&base, path);
            let unkilled = run_killed_open(mode, &pre, u8::MAX, OpenOracle::Fixpoint)
                .unwrap_or_else(|f| panic!("{mode:?} {kind}: {f:?}"));
            judged(&unkilled, &format!("{mode:?} {kind} unkilled"));
            assert!(
                !unkilled.twin.exists(path).unwrap(),
                "{mode:?} {kind}: an unkilled open leaves the leftover"
            );
            for after in 0..=u8::try_from(unkilled.open_calls).expect("a small budget") {
                let run = run_killed_open(mode, &pre, after, OpenOracle::Fixpoint)
                    .unwrap_or_else(|f| panic!("{mode:?} {kind} after {after}: {f:?}"));
                judged(&run, &format!("{mode:?} {kind} after {after}"));
                assert!(
                    !run.twin.exists(path).unwrap(),
                    "{mode:?} {kind}: the open after a kill at budget {after} left the leftover: litter that no later open removes is an engine defect, file it with this sequence"
                );
            }
        }
    }
}

/// The kill budget of a checkpoint that dies after publishing its new parts
/// and before the old ones are retired (the sixth mutating call of the
/// checkpoint in this sequence), leaving obsolete parts for the next open.
const CHECKPOINT_KILLED_AFTER_PUBLISH: u8 = 6;

/// The kill budget of the recovery open that dies on its removal of an
/// obsolete part: the open's first mutating call is the repair, the removal
/// the second (a count `swallowed_by_the_witness` pins by seeing the swallow).
const OPEN_KILLED_AT_THE_REMOVAL: u8 = 1;

/// The steps of the swallowed-removal witness (found by the census at a deep
/// seed): a killed checkpoint, a killed commit and open, and a second killed
/// checkpoint whose recovery open is killed at its removal.
fn swallow_witness() -> [Step; 7] {
    [
        Step::KillInCheckpoint {
            after: CHECKPOINT_KILLED_AFTER_PUBLISH,
        },
        Step::Commit,
        Step::KillInCommit { after: 1 },
        Step::KillInOpen { after: 0 },
        Step::Commit,
        Step::KillInCheckpoint {
            after: CHECKPOINT_KILLED_AFTER_PUBLISH,
        },
        Step::KillInOpen {
            after: OPEN_KILLED_AT_THE_REMOVAL,
        },
    ]
}

/// Runs [`swallow_witness`] on a Snapshot store and returns how many opens
/// returned `Ok` over a dead process by swallowing a best-effort removal.
fn swallowed_by_the_witness() -> usize {
    let mut sut = Sut::new(Mode::Snapshot, super::Deep::FromEnv).expect("store");
    for step in swallow_witness() {
        sut.step(step)
            .unwrap_or_else(|v| panic!("{step:?}: {}", v.detail));
    }
    sut.open_kills.swallowed_cleanups
}

/// The witness of a swallowed removal of an obsolete `nodes/` part: the open
/// returns `Ok` over the dead process, the leftover is gone after the next
/// open, and the rows are a clean open's (the step judges both). Without a
/// codec that writes `nodes/` parts (a snapshot is one `graph.json` published
/// by atomic rename) there is no obsolete part for the open to remove, so the
/// same sequence never leaves an open returning `Ok` over a dead process: the
/// model would call that a finding, and a swallowed removal there needs its
/// own witness.
#[test]
fn a_swallowed_obsolete_part_removal_is_finished_by_the_next_open() {
    let expected = usize::from(writes_node_parts());
    assert_eq!(
        swallowed_by_the_witness(),
        expected,
        "the witness's swallow count changed for the {:?} codec: the engine changed, re-derive it (a swallowed removal where no part is written is a new finding)",
        codec()
    );
}

/// A removal the open never reported and that was not seen is no kind.
#[test]
fn only_the_seen_kinds_are_permitted() {
    for path in [
        "ontology/0-262144-ab12.parquet",
        "relationships/0-262144-ab12.parquet",
        "wal/00000001.log",
    ] {
        assert!(
            decide_open_outcome(true, true, Some(&removal(path))).is_err(),
            "{path}"
        );
    }
    for (_, path, _) in LEFTOVERS {
        assert_eq!(
            decide_open_outcome(true, true, Some(&removal(path))),
            Ok(OpenOutcome::SwallowedCleanup)
        );
    }
}
