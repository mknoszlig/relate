//! The controls of the two pinned open defects (layout shortfall: ticket
//! REL8-4373; temporary-file litter: ticket REL8-4374): each permission is
//! narrow, each goes red the moment the engine stops showing its defect, and
//! a store left by a pinned open stays usable (`open_kill_tests`).

use std::sync::Arc;

use relate_storage::{atomic_write, MemoryVfs, Vfs};
use relate_test_support::crash_vfs::{CrashState, CrashVfs, RefusedCall};

use super::open_kill::{open_calls_bound, run_killed_open, OpenKillRun, OpenOracle, PreRepair};
use super::open_kill_pins::{
    decide_layout, decide_litter, decide_open_outcome, decide_refusal, LayoutVerdict,
    LitterVerdict, OpenOutcome, OpenPin,
};
use super::oracle::Check;
use super::sut::budget_u8;
use super::{Deep, Mode, Step, Sut};

fn require_pinned(pin: OpenPin, hits: usize) {
    if let Err(fixed) = pin.still_reproduces(hits) {
        panic!("{fixed}");
    }
}

/// A killed open at each budget of the disks a torn commit and a killed
/// checkpoint leave, measured: the budgets at which each pin is permitted,
/// from the real engine and not a literal.
struct Scan {
    mode: Mode,
    shortfall: Vec<(usize, usize)>,
    litter: Vec<(usize, usize)>,
    runs: Vec<(usize, usize, OpenKillRun)>,
}

/// The disks a recovery open repairs: a commit torn after its first and
/// second call, and a checkpoint killed after its second call.
fn repaired_disks(mode: Mode) -> Vec<PreRepair> {
    [
        vec![Step::Commit, Step::Commit, Step::KillInCommit { after: 1 }],
        vec![Step::Commit, Step::Commit, Step::KillInCommit { after: 2 }],
        vec![
            Step::Commit,
            Step::Commit,
            Step::KillInCheckpoint { after: 1 },
        ],
    ]
    .iter()
    .map(|steps| {
        let mut sut = Sut::new(mode, Deep::FromEnv).expect("store");
        for step in steps {
            sut.step(*step).expect("a step");
        }
        sut.pre_repair.clone().expect("a kill records its image")
    })
    .collect()
}

fn scan(mode: Mode) -> Scan {
    let mut found = Scan {
        mode,
        shortfall: Vec::new(),
        litter: Vec::new(),
        runs: Vec::new(),
    };
    for (disk, pre) in repaired_disks(mode).iter().enumerate() {
        for after in 0..open_calls_bound(mode) {
            let run = run_killed_open(mode, pre, budget_u8(after), OpenOracle::Fixpoint)
                .unwrap_or_else(|f| panic!("{mode:?} disk {disk} n = {after}: {f:?}"));
            let verdict = run
                .verdict
                .as_ref()
                .unwrap_or_else(|f| panic!("{mode:?} disk {disk} n = {after}: {f:?}"));
            if verdict.layout == LayoutVerdict::PinnedShortfall {
                found.shortfall.push((disk, after));
            }
            if matches!(verdict.litter, LitterVerdict::PinnedTmp { .. }) {
                found.litter.push((disk, after));
            }
            found.runs.push((disk, after, run));
        }
    }
    eprintln!(
        "{mode:?}: killed open: layout shortfall at (disk, n) = {:?}, litter at {:?}",
        found.shortfall, found.litter
    );
    found
}

fn scans() -> Vec<Scan> {
    Mode::ALL.into_iter().map(scan).collect()
}

/// The pinned layout defect: a kill after the tail trim and before the fresh
/// segment exists leaves one segment where a clean open gives two, the rows
/// equal. Red with "no longer reproduces" once the engine finishes the
/// repair in every mode: remove the shortfall arm in `open_kill_pins.rs` and
/// this test.
#[test]
fn a_killed_open_pins_the_layout_shortfall_defect() {
    let scans = scans();
    require_pinned(
        OpenPin::Layout,
        scans.iter().map(|s| s.shortfall.len()).sum(),
    );
    for found in &scans {
        for (disk, after, run) in &found.runs {
            assert_eq!(
                run.after_rows, run.clean_rows,
                "{:?} n = {after}",
                found.mode
            );
            if found.shortfall.contains(&(*disk, *after)) {
                assert!(
                    run.fired,
                    "{:?}: a pinned shortfall follows a fired kill",
                    found.mode
                );
                assert_eq!(
                    run.after_wal.iter().filter(|n| n.ends_with(".log")).count() + 1,
                    run.clean_wal.iter().filter(|n| n.ends_with(".log")).count(),
                    "{:?}: a pinned shortfall is exactly one segment: n = {after}",
                    found.mode
                );
            }
        }
    }
}

/// The pinned litter defect: a kill at an early open budget leaves a
/// temporary file no later open removes. Red with "no longer reproduces"
/// once the engine cleans it in every mode: remove the litter arm in
/// `open_kill_pins.rs` and this test.
#[test]
fn a_killed_open_pins_the_temporary_file_litter_defect() {
    let scans = scans();
    require_pinned(OpenPin::Litter, scans.iter().map(|s| s.litter.len()).sum());
    for found in &scans {
        for (disk, after) in &found.litter {
            let run = &found
                .runs
                .iter()
                .find(|(d, n, _)| (d, n) == (disk, after))
                .expect("a scanned run")
                .2;
            assert!(run.fired, "{:?}: litter follows a fired kill", found.mode);
            let stray: Vec<&String> = run
                .after_wal
                .iter()
                .filter(|name| !run.clean_wal.contains(name))
                .collect();
            assert!(
                stray.iter().all(|name| name.contains(".log.tmp-")),
                "{:?} n = {after}: {stray:?}",
                found.mode
            );
        }
    }
}

#[test]
fn a_fixed_engine_turns_each_open_pin_red_with_the_removal_cue() {
    for (pin, ticket) in [
        (OpenPin::Layout, "REL8-4373"),
        (OpenPin::Litter, "REL8-4374"),
        (OpenPin::Refusal, "REL8-4382"),
    ] {
        let message = pin.still_reproduces(0).unwrap_err();
        let cue = format!(
            "no longer reproduces: the engine defect is fixed, remove this permission ({ticket})"
        );
        assert!(message.contains(&cue), "{pin:?}: {message}");
        assert_eq!(pin.still_reproduces(1), Ok(()));
    }
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|name| name.to_string()).collect()
}

#[test]
fn a_layout_difference_outside_the_pin_is_rejected() {
    let clean = names(&["00000001.log", "00000002.log"]);
    assert_eq!(
        decide_layout(false, &clean, &clean),
        Ok(LayoutVerdict::Same)
    );
    assert_eq!(
        decide_layout(true, &names(&["00000001.log"]), &clean),
        Ok(LayoutVerdict::PinnedShortfall)
    );
    // A temporary file is no segment.
    assert_eq!(
        decide_layout(
            true,
            &names(&["00000001.log", "00000002.log.tmp-ab"]),
            &clean
        ),
        Ok(LayoutVerdict::PinnedShortfall)
    );
    // Not fired: a short count without a kill is no pinned defect.
    let refusal = decide_layout(false, &names(&["00000001.log"]), &clean).unwrap_err();
    assert!(refusal.contains("REL8-4373"), "{refusal}");
    // A shortfall of two, or a surplus, is not the pinned shape.
    assert!(decide_layout(true, &[], &clean).is_err());
    assert!(decide_layout(
        true,
        &names(&["00000001.log", "00000002.log", "00000003.log"]),
        &clean
    )
    .is_err());
}

#[test]
fn litter_outside_the_pin_is_rejected() {
    let clean = names(&["00000001.log", "00000002.log"]);
    let with = |extra: &[&str]| {
        let mut all = clean.clone();
        all.extend(names(extra));
        all
    };
    assert_eq!(
        decide_litter(true, &clean, &clean),
        Ok(LitterVerdict::Clean)
    );
    assert_eq!(
        decide_litter(true, &with(&["00000001.log.tmp-ab12"]), &clean),
        Ok(LitterVerdict::PinnedTmp { files: 1 })
    );
    // Litter without a fired kill.
    let refusal = decide_litter(false, &with(&["00000001.log.tmp-ab12"]), &clean).unwrap_err();
    assert!(refusal.contains("REL8-4374"), "{refusal}");
    // A stray name that is not a temporary segment file.
    assert!(decide_litter(true, &with(&["junk.bin"]), &clean).is_err());
    assert!(decide_litter(true, &with(&["00000001.log.bak"]), &clean).is_err());
    assert!(decide_litter(true, &with(&["00000001.log.tmp-"]), &clean).is_err());
    // A temporary file of a segment a clean open does not list.
    assert!(decide_litter(true, &with(&["00000009.log.tmp-ab12"]), &clean).is_err());
    // A second file for one segment.
    assert!(decide_litter(
        true,
        &with(&["00000001.log.tmp-ab12", "00000001.log.tmp-cd34"]),
        &clean
    )
    .is_err());
}

/// The chain of three killed commits that the pinned refusal ends.
const REFUSAL_STEPS: [Step; 4] = [
    Step::Commit,
    Step::KillInCommit { after: 1 },
    Step::KillInCommit { after: 3 },
    Step::KillInCommit { after: 1 },
];

/// The pin is reached only where it is permitted: `full` runs the chain
/// clean (a refusal there is red), the memory disk refuses the last commit
/// every time (no timers), and `everysecond` and `snapshot` refuse it with
/// exactly the pinned text when they refuse at all: their background work
/// races the chain, so under a loaded machine the refusal can be missed (2 of
/// 30 full-module runs missed it in `snapshot`); a missed refusal is no
/// finding, only a hit not counted. No hit at all is the engine fixed, and
/// the permission goes.
#[test]
fn an_uncertain_outcome_refusal_pins_the_leftover_defect() {
    let mut hits = 0;
    for mode in Mode::ALL {
        let mut sut = Sut::new(mode, Deep::FromEnv).expect("store");
        let failure = REFUSAL_STEPS.iter().find_map(|step| sut.step(*step).err());
        match failure {
            Some(violation) => {
                assert!(mode != Mode::Full, "Full refused: {}", violation.detail);
                decide_refusal(mode, violation.check, &violation.detail)
                    .expect("the refusal is the pinned one");
                hits += 1;
            }
            None => assert!(mode != Mode::Memory, "Memory did not refuse"),
        }
    }
    eprintln!("pin hits: uncertain-outcome refusal {hits}");
    OpenPin::Refusal
        .still_reproduces(hits)
        .unwrap_or_else(|message| panic!("{message}"));
}

#[test]
fn a_refusal_outside_the_pin_is_rejected() {
    let text = "commit failed: storage error: uncertain WAL outcome after safe LSN 2 / timestamp 2; close and reopen";
    for mode in [Mode::EverySecond, Mode::Snapshot, Mode::Memory] {
        assert_eq!(decide_refusal(mode, Check::StepFailed, text), Ok(()));
    }
    // The same text in `full` is a finding.
    let refusal = decide_refusal(Mode::Full, Check::StepFailed, text).unwrap_err();
    assert!(refusal.contains("REL8-4382"), "{refusal}");
    // Another check, another text, a clipped text.
    assert!(decide_refusal(Mode::Snapshot, Check::OpenFailed, text).is_err());
    assert!(decide_refusal(Mode::Snapshot, Check::StepFailed, "commit failed: boom").is_err());
    assert!(decide_refusal(
        Mode::Snapshot,
        Check::StepFailed,
        "checkpoint failed: storage error: uncertain WAL outcome after safe LSN 2 / timestamp 2; close and reopen"
    )
    .is_err());
    assert!(decide_refusal(
        Mode::Snapshot,
        Check::StepFailed,
        "commit failed: storage error: uncertain WAL outcome after safe LSN 2 / timestamp 2"
    )
    .is_err());
}

/// The killed call of a removal of `path`.
pub(super) fn removal(path: &str) -> RefusedCall {
    RefusedCall::Remove {
        paths: vec![path.to_string()],
    }
}

#[test]
fn an_open_over_a_dead_process_is_only_a_swallowed_temporary_cleanup() {
    use OpenOutcome::{Consistent, SwallowedCleanup};
    let call = |path| Some(removal(path));
    assert_eq!(decide_open_outcome(true, false, None), Ok(Consistent));
    assert_eq!(decide_open_outcome(false, true, None), Ok(Consistent));
    assert_eq!(
        decide_open_outcome(
            true,
            true,
            call(".relate/schema/schema.cypher.tmp-0123456789abcdef0123456789abcdef").as_ref()
        ),
        Ok(SwallowedCleanup)
    );
    assert_eq!(
        decide_open_outcome(
            true,
            true,
            call("nodes/0-262144-0123456789abcdef0123456789abcdef.parquet").as_ref()
        ),
        Ok(SwallowedCleanup)
    );
    // No swallowed removal was seen under these, so none is permitted.
    for path in [
        "relationships/0-262144-0123456789abcdef0123456789abcdef.parquet",
        "ontology/0-262144-0123456789abcdef0123456789abcdef.parquet",
        "nodes/manifest.json",
        "wal/00000001.log.parquet",
        "wal/00000002.log",
    ] {
        assert!(
            decide_open_outcome(true, true, call(path).as_ref()).is_err(),
            "{path}"
        );
    }
    // Success over a dead process after any other killed call, or none, or a
    // removal that is not wholly best-effort cleanup, is a finding.
    assert!(decide_open_outcome(true, true, None).is_err());
    let rename = RefusedCall::Rename {
        from: ".relate/schema/schema.cypher.tmp-0123456789abcdef0123456789abcdef".into(),
        to: ".relate/schema/schema.cypher".into(),
    };
    assert!(decide_open_outcome(true, true, Some(&rename)).is_err());
    let write = RefusedCall::Write {
        path: ".relate/schema/schema.cypher.tmp-0123456789abcdef0123456789abcdef".into(),
    };
    assert!(decide_open_outcome(true, true, Some(&write)).is_err());
    let mixed = RefusedCall::Remove {
        paths: vec![
            "nodes/0-262144-0123456789abcdef0123456789abcdef.parquet".into(),
            "relationships/0-262144-0123456789abcdef0123456789abcdef.parquet".into(),
        ],
    };
    assert!(decide_open_outcome(true, true, Some(&mixed)).is_err());
    assert!(decide_open_outcome(true, true, Some(&RefusedCall::Remove { paths: vec![] })).is_err());
    // An open failing without a kill is a finding.
    assert!(decide_open_outcome(false, false, None).is_err());
}

/// The permitted names are anchored to the engine's own grammar: a
/// temporary is `<stem>.tmp-<32 lowercase hex>` as the FINAL component
/// (outside the WAL, whose temporaries are a pinned defect with its own
/// decision), a node part is `nodes/<lo>-<hi>[-<32 hex>].parquet` directly in
/// that directory. Anything that merely contains the pieces is a finding.
#[test]
fn the_permitted_removal_names_are_anchored_to_the_engine_grammar() {
    const HEX: &str = "0123456789abcdef0123456789abcdef";
    let swallowed = |path: &str| decide_open_outcome(true, true, Some(&removal(path)));
    let ok = OpenOutcome::SwallowedCleanup;
    // The shapes the engine writes (a temporary beside its destination; a
    // node part with a generation, and the legacy fixed spelling).
    assert_eq!(swallowed(&format!("schema.cypher.tmp-{HEX}")), Ok(ok));
    assert_eq!(
        swallowed(&format!(".relate/schema/schema.cypher.tmp-{HEX}")),
        Ok(ok)
    );
    assert_eq!(swallowed(&format!("nodes/0-262144-{HEX}.parquet")), Ok(ok));
    assert_eq!(swallowed("nodes/0-262144.parquet"), Ok(ok));
    for (what, path) in [
        (
            "`.tmp-` in a directory component",
            format!("a.tmp-{HEX}/schema.cypher"),
        ),
        (
            "`.tmp-` mid-name with a suffix after the token",
            format!("schema.cypher.tmp-{HEX}.bak"),
        ),
        ("a short token", "schema.cypher.tmp-ab12".to_string()),
        (
            "an upper-case token",
            format!("schema.cypher.tmp-{}", HEX.to_uppercase()),
        ),
        (
            "a 31-character token",
            format!("schema.cypher.tmp-{}", &HEX[1..]),
        ),
        ("an empty stem", format!(".tmp-{HEX}")),
        (
            "a WAL segment temporary",
            format!("wal/00000001.log.tmp-{HEX}"),
        ),
        ("a WAL segment name", "wal/00000001.log".to_string()),
        ("a nested part", format!("nodes/x/0-262144-{HEX}.parquet")),
        (
            "a part in another directory",
            format!("data/nodes/0-262144-{HEX}.parquet"),
        ),
        (
            "a part with a short generation",
            "nodes/0-262144-ab12.parquet".to_string(),
        ),
        (
            "a part with a leading-zero id",
            format!("nodes/00-262144-{HEX}.parquet"),
        ),
        ("a part with hi <= lo", format!("nodes/5-5-{HEX}.parquet")),
        (
            "a part with a non-numeric id",
            format!("nodes/a-262144-{HEX}.parquet"),
        ),
        (
            "a part with an extra field",
            format!("nodes/0-262144-{HEX}-x.parquet"),
        ),
        (
            "a part without the extension",
            format!("nodes/0-262144-{HEX}"),
        ),
    ] {
        assert!(swallowed(&path).is_err(), "{what}: {path}");
    }
}

/// A removal the kill hit, with `before` served just ahead of it: what the
/// permission judges is the killed call, never the served neighbour.
fn killed_after(
    before: impl FnOnce(&CrashVfs),
    killed: impl FnOnce(&CrashVfs),
) -> Option<RefusedCall> {
    let vfs = CrashVfs::over(Arc::new(MemoryVfs::new()), true);
    for path in [
        "nodes/0-262144-0123456789abcdef0123456789abcdef.parquet",
        "relationships/0-262144-cd34.parquet",
        ".relate/schema/schema.cypher.tmp-0123456789abcdef0123456789abcdef",
        "stray",
    ] {
        atomic_write(&*vfs, path, b"x").expect("the disk is seeded");
    }
    vfs.arm_crash_after(1);
    before(&vfs);
    killed(&vfs);
    assert_eq!(vfs.state(), CrashState::Dead, "the kill fired");
    vfs.refused_call()
}

#[test]
fn a_kill_on_a_forbidden_removal_right_after_a_permitted_one_is_a_finding() {
    let killed = killed_after(
        |vfs| {
            vfs.remove_file("nodes/0-262144-0123456789abcdef0123456789abcdef.parquet")
                .unwrap()
        },
        |vfs| {
            assert!(vfs
                .remove_file("relationships/0-262144-cd34.parquet")
                .is_err())
        },
    );
    // The permitted removal was the last call served; the call the kill hit
    // was the forbidden one, and it is the one judged.
    assert_eq!(killed, Some(removal("relationships/0-262144-cd34.parquet")));
    assert!(decide_open_outcome(true, true, killed.as_ref()).is_err());
}

#[test]
fn a_kill_on_a_permitted_removal_is_excused_whatever_the_served_neighbour_was() {
    let killed = killed_after(
        |vfs| vfs.rename("stray", "stray2").unwrap(),
        |vfs| {
            assert!(vfs
                .remove_file(".relate/schema/schema.cypher.tmp-0123456789abcdef0123456789abcdef")
                .is_err())
        },
    );
    assert_eq!(
        killed,
        Some(removal(
            ".relate/schema/schema.cypher.tmp-0123456789abcdef0123456789abcdef"
        ))
    );
    assert_eq!(
        decide_open_outcome(true, true, killed.as_ref()),
        Ok(OpenOutcome::SwallowedCleanup)
    );
}
