//! The kill inside the recovery open: the measurement its budget is drawn
//! from, the hand-built controls on the real engine, the planted oracle flaw,
//! the follow-on control and the census of what the strategy draws.

use proptest::prelude::*;
use proptest::test_runner::{TestError, TestRunner};

use super::expected::DB_EXPECTED_FAILURES;
use super::open_kill::{
    open_calls_bound, run_killed_open, ImageSource, OpenArm, OpenKillRun, OpenKills, OpenOracle,
    PreRepair,
};
use super::open_kill_pins::{decide_refusal, OpenPin};
use super::oracle::{Check, Source};
use super::sut::{budget_u8, budgets, open_rows};
use super::{config, run_tallied, sequence_strategy, verdict, Deep, Mode, Policy, Step, Sut};

/// The disk the steps' last kill or cut left, before any open repaired it;
/// `None` when a listed defect (REL8-4150, a memory disk losing a row after a
/// kill) stops the steps short of it, which is no disk to measure.
pub(super) fn try_pre_repair_after(mode: Mode, steps: &[Step]) -> Option<PreRepair> {
    let mut sut = Sut::new(mode, Deep::FromEnv).expect("store");
    for step in steps {
        if let Err(violation) = sut.step(*step) {
            // `EverySecond` and `Snapshot` fail the commit of the chain of three kills
            // `[Commit, KillInCommit { after: 1 }, KillInCommit { after: 3 },
            // KillInCommit { after: 1 }]` with "uncertain WAL outcome", with
            // or without this module: no kill inside an open is involved, and
            // it is no disk to measure.
            // Only the pinned refusal is excused (`decide_refusal`, REL8-4382):
            // any other failed step is a finding, not a scenario to drop.
            let listed = decide_refusal(mode, violation.check, &violation.detail).is_ok()
                || DB_EXPECTED_FAILURES
                    .iter()
                    .any(|e| e.explains(mode, steps, &violation));
            assert!(
                listed,
                "{mode:?} {}: a measuring step: {violation:?}",
                super::literal(steps)
            );
            return None;
        }
    }
    Some(
        sut.pre_repair
            .clone()
            .unwrap_or_else(|| PreRepair::kill_image_of(&sut, None)),
    )
}

/// [`try_pre_repair_after`] for steps no listed defect touches.
fn pre_repair_after(mode: Mode, steps: &[Step]) -> PreRepair {
    try_pre_repair_after(mode, steps).expect("a listed defect stopped the measuring steps")
}

/// The disks a kill or a cut leaves, as a restart finds them, with a name:
/// every kill and cut of a commit, a dirty and a clean checkpoint, after
/// leads that put the live disk through an earlier kill, cut, restart or
/// checkpoint (a store reseeded from a cut image opens more than a fresh one).
pub(super) fn scenarios(mode: Mode) -> Vec<(String, Vec<Step>)> {
    let b = budgets(mode);
    let cut = Step::PowerCut {
        policy: Policy::Strict,
    };
    let leads: [&[Step]; 8] = [
        &[],
        &[Step::Commit],
        &[Step::Commit, Step::Checkpoint, Step::Commit],
        &[Step::Commit, Step::Restart, Step::Commit],
        &[Step::Commit, cut],
        &[Step::Commit, Step::KillInCommit { after: 1 }],
        &[Step::Commit, Step::Checkpoint, Step::Commit, cut],
        &[
            Step::Commit,
            Step::KillInCommit { after: 1 },
            Step::Commit,
            cut,
        ],
    ];
    let commit_kills: Vec<Step> = (0..budget_u8(b.commit))
        .map(|after| Step::KillInCommit { after })
        .collect();
    let cuts = Policy::BOTH.map(|policy| Step::PowerCut { policy });
    let checkpoint_kills =
        (0..budget_u8(b.dirty.min(b.clean))).map(|after| Step::KillInCheckpoint { after });
    // A disk after one kill or cut (every one), and after two in a row (the
    // kills after 1 and 3 calls and a cut, a few of each: the open of a disk
    // reseeded by a cut or killed twice is the longest).
    let twice: Vec<Step> = vec![
        Step::KillInCommit { after: 1 },
        Step::KillInCommit { after: 3 },
        cut,
    ];
    let mut out: Vec<(String, Vec<Step>)> = Vec::new();
    for (n, lead) in leads.iter().enumerate() {
        // The checkpoint kills and a commit pending beyond the lead repeat
        // the same repairs on every lead; the first two leads carry them.
        let mut finals: Vec<Step> = commit_kills.iter().chain(&cuts).copied().collect();
        if n < 2 {
            finals.extend(checkpoint_kills.clone());
        }
        for last in finals {
            for pending in [false, true].into_iter().take(if n < 2 { 2 } else { 1 }) {
                let mut steps = lead.to_vec();
                steps.extend(pending.then_some(Step::Commit));
                steps.push(last);
                out.push((format!("lead {n} pending {pending} then {last:?}"), steps));
            }
        }
        for mid in &twice {
            for last in &twice {
                let mut steps = lead.to_vec();
                steps.extend([*mid, *last]);
                out.push((format!("lead {n} then {mid:?} then {last:?}"), steps));
            }
        }
    }
    out
}

/// The budget `KillInOpen` draws below is the most mutating calls a clean
/// open of a disk a kill or a cut left was measured making, per mode.
#[test]
fn an_open_makes_at_most_the_declared_calls() {
    for mode in Mode::ALL {
        let mut worst = 0;
        let mut report = String::new();
        for (name, steps) in scenarios(mode) {
            let Some(pre) = try_pre_repair_after(mode, &steps) else {
                continue;
            };
            let run = run_killed_open(mode, &pre, u8::MAX, OpenOracle::Fixpoint)
                .unwrap_or_else(|f| panic!("{mode:?} {name}: {f:?}"));
            if run.open_calls > worst {
                report = format!("{name}: {} (settled {})", run.open_calls, run.settled_calls);
            }
            worst = worst.max(run.open_calls);
        }
        eprintln!(
            "{mode:?}: open mutating calls: worst {worst}, bound {}; first at the worst: {report}",
            open_calls_bound(mode)
        );
        assert!(
            worst <= open_calls_bound(mode),
            "{mode:?}: the worst open made {worst} mutating calls: raise open_calls_bound"
        );
    }
}

/// A kill inside the open, at every budget below the bound, after the kills
/// and the cuts that leave something to repair, then a commit and a restart:
/// each open after the kill must hold what a clean open of its disk holds,
/// and a budget below the open's calls kills it (a budget above spares it).
#[test]
fn a_killed_open_agrees_with_a_clean_open_at_every_budget() {
    for mode in Mode::ALL {
        let b = budgets(mode);
        let mut lefts: Vec<Vec<Step>> = Vec::new();
        for after in 0..budget_u8(b.commit) {
            lefts.push(vec![
                Step::Commit,
                Step::Commit,
                Step::KillInCommit { after },
            ]);
        }
        for after in 0..budget_u8(b.dirty) {
            lefts.push(vec![
                Step::Commit,
                Step::Commit,
                Step::KillInCheckpoint { after },
            ]);
        }
        for policy in Policy::BOTH {
            lefts.push(vec![Step::Commit, Step::Commit, Step::PowerCut { policy }]);
        }
        for left in &lefts {
            for after in 0..budget_u8(open_calls_bound(mode)) {
                let mut steps = left.clone();
                steps.extend([Step::KillInOpen { after }, Step::Restart]);
                verdict(mode, &steps)
                    .unwrap_or_else(|e| panic!("{mode:?} {}: {e}", super::literal(&steps)));
            }
        }
        // The live store goes on after the killed open: a commit, a restart.
        for after in 0..budget_u8(open_calls_bound(mode)) {
            let steps = [
                Step::Commit,
                Step::Commit,
                Step::KillInCommit { after: 1 },
                Step::KillInOpen { after },
                Step::Commit,
                Step::Restart,
            ];
            verdict(mode, &steps)
                .unwrap_or_else(|e| panic!("{mode:?} {}: {e}", super::literal(&steps)));
        }
    }
}

/// Whether a budget below the open's calls kills it and a budget at or above
/// spares it (except `EverySecond`, whose timer's barrier can spend budget).
#[test]
fn a_kill_budget_below_the_opens_calls_fires_inside_it() {
    for mode in Mode::ALL {
        let pre = pre_repair_after(
            mode,
            &[Step::Commit, Step::Commit, Step::KillInCommit { after: 1 }],
        );
        let calls = run_killed_open(mode, &pre, u8::MAX, OpenOracle::Fixpoint)
            .expect("a run")
            .open_calls;
        assert!(
            calls > 1,
            "{mode:?}: the torn commit leaves a repair ({calls} calls)"
        );
        for after in 0..=budget_u8(open_calls_bound(mode)) {
            let run = run_killed_open(mode, &pre, after, OpenOracle::Fixpoint).expect("a run");
            run.verdict
                .as_ref()
                .unwrap_or_else(|f| panic!("{mode:?} n = {after}: {f:?}"));
            if mode.kill_budget_is_exact() {
                assert_eq!(
                    run.fired,
                    usize::from(after) < calls,
                    "{mode:?}: a budget below the open's {calls} calls kills it, one above spares it: n = {after}"
                );
            }
        }
    }
}

/// A model flaw: an oracle that predicts the open loses the last row is
/// caught on the real engine (the open after the kill keeps it), while the
/// honest oracle passes the same disk.
#[test]
fn an_oracle_that_loses_a_row_to_a_killed_open_is_caught() {
    for mode in Mode::ALL {
        let steps = [
            Step::Commit,
            Step::Commit,
            Step::KillInCommit { after: 1 },
            Step::KillInOpen { after: 2 },
        ];
        let play = |oracle: OpenOracle| {
            let mut sut = Sut::new(mode, Deep::FromEnv).expect("store");
            sut.open_oracle = oracle;
            steps.iter().try_for_each(|step| sut.step(*step))
        };
        play(OpenOracle::Fixpoint).expect("the honest oracle passes");
        let violation = play(OpenOracle::LosesLastRow).expect_err("a flawed oracle is caught");
        assert_eq!(violation.check, Check::KilledOpenDiffers, "{mode:?}");
        assert_eq!(violation.source, Source::KilledOpen, "{mode:?}");
    }
}

/// The rows the follow-on must leave: a clean open's rows and the one commit
/// made after the open. `Err` names the difference.
fn check_follow_on(got: &[i64], clean: &[i64], seq: i64) -> Result<(), String> {
    let mut want = clean.to_vec();
    want.push(seq);
    if got == want {
        return Ok(());
    }
    Err(format!(
        "after a killed open the store holds {got:?}, not {want:?}: a row was lost or duplicated; engine defect, never covered by a pin, file it with this sequence"
    ))
}

/// How the follow-on plants a flaw its check must reject.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FollowFlaw {
    None,
    /// The commit after the open is skipped.
    LosesCommit,
    /// The commit after the open is made twice.
    DuplicatesCommit,
}

/// The `seq` the follow-on commits, above every row a run can hold.
const FOLLOW_SEQ: i64 = 1_000;

/// On the second open of a killed open: commit, checkpoint, restart (leak and
/// reopen the same disk), and judge the rows.
fn follow_on(mode: Mode, run: OpenKillRun, flaw: FollowFlaw) -> Result<(), String> {
    let db = run.db.expect("the open after the kill is open");
    let commits = match flaw {
        FollowFlaw::None => 1,
        FollowFlaw::LosesCommit => 0,
        FollowFlaw::DuplicatesCommit => 2,
    };
    for _ in 0..commits {
        db.connect()
            .and_then(|mut c| c.query(&format!("CREATE (:C {{seq: {FOLLOW_SEQ}}})")))
            .map_err(|e| format!("the commit after the open failed: {e}"))?;
    }
    db.checkpoint()
        .map_err(|e| format!("the checkpoint after the open failed: {e}"))?;
    db.leak_without_checkpoint();
    run.twin.revive();
    let (db, rows) = open_rows(&run.twin, mode)?;
    db.leak_without_checkpoint();
    check_follow_on(&rows, &run.clean_rows, FOLLOW_SEQ)
}

/// After a killed open at every budget below the bound (the pinned ones
/// included), the store takes a commit and a checkpoint and a restart keeps
/// every row exactly once.
#[test]
fn a_store_left_by_a_killed_open_stays_usable() {
    for mode in Mode::ALL {
        for left in [
            vec![Step::Commit, Step::Commit, Step::KillInCommit { after: 1 }],
            vec![
                Step::Commit,
                Step::Commit,
                Step::KillInCheckpoint { after: 1 },
            ],
        ] {
            let pre = pre_repair_after(mode, &left);
            for after in 0..budget_u8(open_calls_bound(mode)) {
                let run = run_killed_open(mode, &pre, after, OpenOracle::Fixpoint).expect("a run");
                run.verdict
                    .as_ref()
                    .unwrap_or_else(|f| panic!("{mode:?} n = {after}: {f:?}"));
                follow_on(mode, run, FollowFlaw::None)
                    .unwrap_or_else(|f| panic!("{mode:?} {left:?} n = {after}: {f}"));
            }
        }
    }
}

/// A lost or duplicated row fails the follow-on check, on crafted input and
/// on the real engine with a commit left out or made twice.
#[test]
fn the_follow_on_check_rejects_a_lost_or_duplicated_row() {
    assert_eq!(check_follow_on(&[0, 1, 1000], &[0, 1], 1000), Ok(()));
    for got in [&[0, 1][..], &[0, 1000], &[0, 1, 1000, 1000], &[1, 0, 1000]] {
        assert!(check_follow_on(got, &[0, 1], 1000).is_err(), "{got:?}");
    }
    for mode in Mode::ALL {
        let pre = pre_repair_after(
            mode,
            &[Step::Commit, Step::Commit, Step::KillInCommit { after: 1 }],
        );
        for flaw in [FollowFlaw::LosesCommit, FollowFlaw::DuplicatesCommit] {
            let run = run_killed_open(mode, &pre, 2, OpenOracle::Fixpoint).expect("a run");
            let failure = follow_on(mode, run, flaw).expect_err("a planted flaw is caught");
            assert!(
                failure.contains("lost or duplicated"),
                "{mode:?}: {failure}"
            );
        }
    }
}

/// The census of one mode: what `cases` generated sequences did.
struct Census {
    cases: usize,
    with_open_kill: usize,
    kills: OpenKills,
}

fn census(mode: Mode, arm: OpenArm) -> Census {
    // A mutant is judged by its tally alone, so it draws the pull-request
    // case count whatever `PROPTEST_CASES` the nightly tier sets: five mutants
    // per mode at 512 cases would multiply the tier's cost for no extra proof.
    let mut config = config();
    if !arm.judged() {
        config.cases = 32;
    }
    let mut runner = TestRunner::new(config);
    let strategy = sequence_strategy(mode, arm);
    let tally = std::cell::RefCell::new(Census {
        cases: 0,
        with_open_kill: 0,
        kills: OpenKills::default(),
    });
    let outcome = runner.run(&strategy, |steps| {
        let (outcome, kills) = run_tallied(mode, &steps, Deep::FromEnv, arm);
        let mut tally = tally.borrow_mut();
        tally.cases += 1;
        tally.with_open_kill +=
            usize::from(steps.iter().any(|s| matches!(s, Step::KillInOpen { .. })));
        tally.kills.merge(&kills);
        drop(tally);
        if arm.judged() {
            super::expected_or_fail(mode, &steps, outcome).map_err(TestCaseError::fail)
        } else {
            Ok(())
        }
    });
    if let Err(error) = outcome {
        let reason = match error {
            TestError::Fail(reason, steps) => format!("{reason}: {}", super::literal(&steps)),
            TestError::Abort(reason) => panic!("proptest aborted: {reason}"),
        };
        panic!("{mode:?} {arm:?}: {reason}");
    }
    tally.into_inner()
}

/// The least share of generated sequences that must hold a kill inside the
/// open.
const OPEN_KILL_FLOOR_PERCENT: usize = 5;

/// The least number of kills that must really fire inside an open over a
/// mode's cases.
const OPEN_KILL_FIRED_FLOOR: usize = 10;

/// The least number of kills that must fire at a budget `n >= 1`: a run whose
/// every fired kill is at `n = 0` only ever kills the first call.
const OPEN_KILL_BEYOND_FIRST_FLOOR: usize = 6;

/// The least number of kills that must fire inside an open that has a repair
/// to make (the clean open of the image makes more calls than an open of a
/// disk an earlier open repaired): an open of an already repaired disk makes
/// one call, so a kill there never reaches the repair.
const OPEN_KILL_REPAIRING_FLOOR: usize = 10;

/// The census floors: `Err` names the floor the tally is under and the fix.
/// At most one open in this many may make more calls than the bound.
const OPEN_KILL_BEYOND_BOUND_ONE_IN: usize = 20;

fn open_kill_floors(mode: Mode, c: &Census) -> Result<(), String> {
    let k = &c.kills;
    if c.with_open_kill * 100 < c.cases * OPEN_KILL_FLOOR_PERCENT {
        return Err(format!(
            "{mode:?}: KillInOpen is drawn in {} of {} sequences, below {OPEN_KILL_FLOOR_PERCENT}%: raise its weight in sequence_strategy",
            c.with_open_kill, c.cases
        ));
    }
    if k.fired < OPEN_KILL_FIRED_FLOOR {
        return Err(format!(
            "{mode:?}: {} of {} kills inside an open fired, below {OPEN_KILL_FIRED_FLOOR}: draw the budget below open_calls_bound (re-measure it) so the process dies inside the open",
            k.fired, k.drawn
        ));
    }
    if k.fired_beyond_first_call() < OPEN_KILL_BEYOND_FIRST_FLOOR {
        return Err(format!(
            "{mode:?}: {} kills fired inside an open, {} at a budget n >= 1 (fired by n: {:?}), below {OPEN_KILL_BEYOND_FIRST_FLOOR}: the process died at the open's first call; spread the budget over 0..open_calls_bound in open_kill_step",
            k.fired,
            k.fired_beyond_first_call(),
            k.fired_by_budget
        ));
    }
    if k.beyond_bound * OPEN_KILL_BEYOND_BOUND_ONE_IN > k.drawn {
        return Err(format!(
            "{mode:?}: {} of {} opens made more than {} mutating calls (the most seen: {}), over one in {OPEN_KILL_BEYOND_BOUND_ONE_IN}: a kill budget is drawn below the bound, so the tail is never killed; re-measure `open_calls_bound`",
            k.beyond_bound,
            k.drawn,
            open_calls_bound(mode),
            k.max_open_calls
        ));
    }
    if k.fired_repairing < OPEN_KILL_REPAIRING_FLOOR {
        return Err(format!(
            "{mode:?}: {} of {} kills inside an open fired where the open had a repair to make, below {OPEN_KILL_REPAIRING_FLOOR}: a killed open must run on the pre-repair image a kill or a cut left (Sut::pre_repair), not on a disk an open already repaired",
            k.fired_repairing, k.fired
        ));
    }
    Ok(())
}

/// A passing random run says something about the open only if the strategy
/// draws the kill and the process really dies inside the open, at a spread
/// of budgets, on an open that repairs something: the suite's own cases
/// clear every floor, and a strategy arm that never fires, is a plain
/// restart, only draws budget zero, or kills a disk an earlier open already
/// repaired does not.
#[test]
fn the_strategy_kills_inside_the_open_and_the_census_notices_when_it_does_not() {
    let mut seen_pins = (0, 0);
    for mode in Mode::ALL {
        let drawn = census(mode, OpenArm::Drawn);
        let k = &drawn.kills;
        eprintln!(
            "{mode:?}: {} sequences: {} with KillInOpen, {} KillInOpen steps ({} on a pre-repair image, {} on the live disk), {} killed inside the open",
            drawn.cases, drawn.with_open_kill, k.drawn, k.pre_repair_steps, k.live_disk_steps, k.fired
        );
        eprintln!(
            "{mode:?}: fired by budget n: {:?}; fired by the open's total mutating calls: {:?}; max open calls {} (bound {}); fired on a repairing open: {}; swallowed temporary-file removals {}; pin hits: layout shortfall {}, temporary-file litter {}",
            k.fired_by_budget,
            k.fired_by_open_calls,
            k.max_open_calls,
            open_calls_bound(mode),
            k.fired_repairing,
            k.swallowed_cleanups,
            k.layout_pins,
            k.litter_pins
        );
        open_kill_floors(mode, &drawn).expect("the drawn strategy clears the census floors");
        seen_pins = (seen_pins.0 + k.layout_pins, seen_pins.1 + k.litter_pins);
        for arm in [
            OpenArm::NeverFires,
            OpenArm::PlainRestart,
            OpenArm::OnlyZero,
            OpenArm::LiveDisk,
        ] {
            let tally = census(mode, arm);
            let refusal = open_kill_floors(mode, &tally)
                .expect_err("the census must notice an arm that never kills inside the open");
            eprintln!("{arm:?}: {refusal}");
            if arm.image() == ImageSource::LiveDisk {
                assert_eq!(
                    tally.kills.fired_repairing, 0,
                    "{mode:?}: a kill on the repaired live disk never reaches a repair"
                );
            }
        }
    }
    for (pin, hits) in [
        (OpenPin::Layout, seen_pins.0),
        (OpenPin::Litter, seen_pins.1),
    ] {
        eprintln!("census pin hits: {pin:?} {hits}");
    }
}

/// Each floor is red on its own: a tally that clears every floor but one is
/// refused naming that one (the repairing floor is the one that catches a
/// kill on an already repaired disk, whose fired kills sit at budget zero or
/// at the barrier calls a relaxed mode adds).
#[test]
fn every_census_floor_is_red_on_its_own() {
    let healthy = || Census {
        cases: 100,
        with_open_kill: 50,
        kills: OpenKills {
            drawn: 100,
            fired: 40,
            fired_by_budget: vec![10, 10, 10, 10],
            fired_repairing: 30,
            ..OpenKills::default()
        },
    };
    open_kill_floors(Mode::Full, &healthy()).expect("a healthy tally clears every floor");
    let mut few = healthy();
    few.with_open_kill = 4;
    let mut unfired = healthy();
    unfired.kills.fired = OPEN_KILL_FIRED_FLOOR - 1;
    unfired.kills.fired_repairing = 1;
    let mut zero_only = healthy();
    zero_only.kills.fired_by_budget = vec![40];
    let mut repaired = healthy();
    repaired.kills.fired_repairing = OPEN_KILL_REPAIRING_FLOOR - 1;
    for (tally, cue) in [
        (few, "below 5%"),
        (unfired, "kills inside an open fired, below"),
        (zero_only, "n >= 1"),
        (repaired, "had a repair to make"),
    ] {
        let refusal = open_kill_floors(Mode::Full, &tally).expect_err("a floor is red");
        assert!(refusal.contains(cue), "{cue}: {refusal}");
    }
}

/// An open that outgrows the bound is rare in a sampled run (the tail past
/// it is never killed); a bound too low for most opens is red.
#[test]
fn a_bound_most_opens_exceed_is_red() {
    let tally = |beyond_bound| Census {
        cases: 100,
        with_open_kill: 50,
        kills: OpenKills {
            drawn: 100,
            fired: 40,
            fired_by_budget: vec![10, 10, 10, 10],
            fired_repairing: 30,
            beyond_bound,
            max_open_calls: 99,
            ..OpenKills::default()
        },
    };
    open_kill_floors(Mode::Snapshot, &tally(5)).expect("one open in twenty over the bound is fine");
    let refusal = open_kill_floors(Mode::Snapshot, &tally(6)).unwrap_err();
    assert!(
        refusal.contains("re-measure `open_calls_bound`"),
        "{refusal}"
    );
}

/// The census sums each run's tally with `OpenKills::merge`: a bound most
/// opens exceed is red through the merged census too, so the merge cannot
/// drop the counter the floor reads.
#[test]
fn merging_run_tallies_keeps_the_beyond_bound_count() {
    let run = |beyond_bound| OpenKills {
        drawn: 10,
        fired: 4,
        fired_by_budget: vec![1, 1, 1, 1],
        fired_repairing: 3,
        beyond_bound,
        ..OpenKills::default()
    };
    let mut census = OpenKills::default();
    for _ in 0..10 {
        census.merge(&run(1));
    }
    assert_eq!(census.beyond_bound, 10);
    let tally = Census {
        cases: 100,
        with_open_kill: 50,
        kills: census,
    };
    let refusal = open_kill_floors(Mode::Snapshot, &tally).unwrap_err();
    assert!(
        refusal.contains("re-measure `open_calls_bound`"),
        "{refusal}"
    );
}

/// A kill inside the recovery open runs on a twin and leaves the live disk
/// and its trace alone, so the crash-point window of the last commit stays
/// for the end-of-run enumeration; a step that touches the live disk ends it.
#[test]
fn a_kill_inside_the_open_keeps_the_last_commit_window_and_other_steps_end_it() {
    for mode in [Mode::Full, Mode::Snapshot] {
        let mut sut = Sut::new(mode, Deep::FromEnv).expect("store");
        sut.step(Step::Commit).expect("a commit");
        let window = sut.last.expect("a commit sets its window");
        let trace_len = sut.vfs.trace_len();
        sut.step(Step::KillInOpen { after: 0 })
            .expect("a killed open");
        assert_eq!(sut.last, Some(window), "{mode:?}: the window survives");
        assert_eq!(
            sut.vfs.trace_len(),
            trace_len,
            "{mode:?}: the live trace is untouched"
        );
        sut.finish().expect("the window is enumerated and clean");
        sut.step(Step::Restart).expect("a restart");
        assert_eq!(sut.last, None, "{mode:?}: a reopen ends the window");
    }
}

/// A cut after a killed checkpoint and a killed open reads the whole trace,
/// not the window: its verdict does not depend on a `KillInOpen` between.
#[test]
fn a_power_cut_after_a_killed_open_judges_the_same_as_without_it() {
    for mode in [Mode::Full, Mode::Snapshot] {
        let lead = [Step::Commit, Step::KillInCheckpoint { after: 4 }];
        let cut = Step::PowerCut {
            policy: Policy::Kill,
        };
        let run = |with_open: bool| {
            let mut sut = Sut::new(mode, Deep::FromEnv).expect("store");
            for step in lead {
                sut.step(step).expect("the lead runs clean");
            }
            assert_eq!(sut.last, None, "a killed checkpoint ends the window");
            if with_open {
                sut.step(Step::KillInOpen { after: 0 })
                    .expect("a killed open");
                assert_eq!(sut.last, None, "a killed open invents no window");
            }
            let verdict = sut.step(cut).map_err(|v| (v.check, v.detail));
            (verdict, sut.last)
        };
        assert_eq!(run(true), run(false), "{mode:?}");
    }
}
