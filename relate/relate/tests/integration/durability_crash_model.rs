//! A crash model of the whole `Database` over the durability modes
//! (ADR-0966, ADR-0985).
//!
//! The storage crate's crash model drives a bare WAL. This one drives
//! `relate::Database` over a `CrashVfs` through the real commit, checkpoint
//! and open paths, and judges every reopen against what the mode promises.
//!
//! # Workload and oracle
//!
//! Commit `i` is `CREATE (:C {seq: i})` (`seq` unique, never reused); a batch
//! of 2 to 4 is one `UNWIND` transaction. After every reopen the rows
//! `MATCH (n:C) RETURN n.seq ORDER BY n.seq` must (a) be a prefix of the
//! attempted commit order that ends on a commit boundary, (b) number at least
//! the floor and (c) at most the ceiling; the rows then become the history.
//!
//! | Step | floor | ceiling |
//! | --- | --- | --- |
//! | `Restart` (leak, reopen) | every acknowledged commit, all modes | acknowledged |
//! | `KillInCommit` | acknowledged | acknowledged plus the in-doubt commit |
//! | `KillInCheckpoint` | acknowledged | acknowledged |
//! | `PowerCut` | by mode, from the trace (see `oracle`); a memory disk leaves nothing | acknowledged |
//! | `KillInOpen` | the rows of a clean open of the same disk, exactly (see `open_kill`) | the same |
//!
//! The power-cut floor: `Full` every acknowledged commit; `EverySecond` the
//! commits whose WAL writes a `Barrier` or `FileSync` followed, or a
//! completed checkpoint covered; `Snapshot` the completed checkpoints; the
//! memory VFS none. A restart or kill in a relaxed mode does not raise the
//! base the cut image was seeded with. In `Full` the trace is also audited:
//! each acknowledged commit's last WAL write is barriered before its `ack`.
//!
//! # Caveat: observed barriers
//!
//! The `EverySecond` floor comes from barriers the trace shows, so a barrier
//! that never ran only lowers the floor and cannot fail the model. That is
//! why `everysecond_timer_barriers_an_acked_commit` exists: it waits for the
//! timer's barrier and then cuts the power. Making the timer deterministic
//! would need an `OpenOptions` interval or a `Database::sync_wal_now`, a
//! public-API change that needs its own ADR and is not part of this test.
//!
//! # Determinism and tiers
//!
//! Single-threaded, a memory disk, a fixed proptest seed (`PROPTEST_RNG_SEED`
//! rotates it) and 32 cases per mode (`PROPTEST_CASES`), a case being 1 to 12
//! draws, each a step or a kill or cut with `KillInOpen` right after it. Only the
//! `EverySecond` timer reads the clock: a timer barrier or directory sync
//! spends `arm_crash_after` budget, so a shrunk `EverySecond` replay may land
//! on another call; the verdict stays sound because the oracle reads the
//! trace. After the last step, when it is a commit or a checkpoint, every
//! crash point inside it is cut under both persistence policies and the
//! recovered rows judged. The nightly tier adds `PROPTEST_CASES=512`, a
//! rotated seed and `RELATE_DB_CRASH_DEEP=1`, which also enumerates torn
//! writes and directory orders:
//! `RELATE_DB_CRASH_DEEP=1 PROPTEST_CASES=512 PROPTEST_RNG_SEED=$RANDOM
//! cargo test -p relate --test integration durability_crash_model`.
//!
//! # What it cannot see
//!
//! The recovery open of the live store itself (a `KillInOpen` runs on a twin
//! of the image a kill or cut left, `open_kill`), a power cut inside the
//! open, concurrency (one driver thread, group commit of one), a checkpoint racing
//! commits (ADR-0643), `.rl` bundles (no seam below the VFS), the Markdown
//! and structured codecs (default codec only), native directories (memory
//! disk only), followers, the real one-second `EverySecond` window, and
//! writes reordered within one sync window.

mod expected;
mod open_kill;
mod open_kill_cleanup_tests;
mod open_kill_pin_tests;
mod open_kill_pins;
mod open_kill_tests;
mod oracle;
mod settle;
mod sut;

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use proptest::prelude::*;
use proptest::test_runner::{Config, RngSeed, TestError, TestRunner};
use relate::{Database, DurabilityMode, OpenOptions};
use relate_test_support::crash_vfs::{CrashPolicy, CrashVfs, EntryDurability, VfsEvent};

use expected::DB_EXPECTED_FAILURES;
use open_kill::{open_calls_bound, OpenArm, OpenKills};
use oracle::{read_rows, Violation};
use settle::wal_prefix;
use sut::{budget_u8, budgets, first_manifest_rename_calls, kills, Sut};

/// The seed every pull-request run draws from.
const PINNED_SEED: u64 = 0x0db_c4a5;

/// The durability modes the model runs, and the memory disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Full,
    EverySecond,
    Snapshot,
    /// `Full` over a VFS that reports itself non-durable.
    Memory,
}

impl Mode {
    const ALL: [Mode; 4] = [Mode::Full, Mode::EverySecond, Mode::Snapshot, Mode::Memory];

    fn durable(self) -> bool {
        self != Mode::Memory
    }

    /// Whether a commit's measured call count is exact in this mode: the
    /// `EverySecond` timer's barrier can spend kill budget early.
    fn kill_budget_is_exact(self) -> bool {
        match self {
            Mode::Full | Mode::Snapshot | Mode::Memory => true,
            Mode::EverySecond => false,
        }
    }

    fn options(self) -> OpenOptions {
        let durability_mode = match self {
            Mode::Full | Mode::Memory => DurabilityMode::Full,
            Mode::EverySecond => DurabilityMode::EverySecond,
            Mode::Snapshot => DurabilityMode::Snapshot,
        };
        OpenOptions {
            checkpoint_interval: Some(Duration::ZERO),
            durability_mode: Some(durability_mode),
            ..OpenOptions::default()
        }
    }
}

/// The crash policy a power cut or a last-step cut is built under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    /// Strict POSIX: only a directory sync persists a new entry.
    Strict,
    /// A file sync also persists its own new entry (ext4, APFS in practice).
    Kill,
}

impl Policy {
    const BOTH: [Policy; 2] = [Policy::Strict, Policy::Kill];

    fn policy(self) -> CrashPolicy {
        match self {
            Policy::Strict => CrashPolicy::default(),
            Policy::Kill => CrashPolicy::pessimistic(EntryDurability::FileSyncPersists),
        }
    }
}

/// One transition of a sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Commit,
    /// One transaction creating this many nodes (2 to 4).
    CommitBatch(u8),
    Checkpoint,
    Restart,
    PowerCut {
        policy: Policy,
    },
    /// A commit the process dies in after this many mutating calls.
    KillInCommit {
        after: u8,
    },
    /// A checkpoint the process dies in after this many mutating calls.
    KillInCheckpoint {
        after: u8,
    },
    /// The recovery open of the disk the last kill or cut left, before any
    /// open repaired it, with the process killed after this many mutating
    /// calls; then an open that must give what a clean open of that disk
    /// gives (`open_kill`). The live store is untouched.
    KillInOpen {
        after: u8,
    },
}

impl Step {
    /// Whether the crash-point window of the last commit or checkpoint
    /// (`Sut::last`, which `finish` enumerates) survives this step. A commit
    /// or a checkpoint sets its own window. A kill inside the recovery open
    /// runs on a twin of the pre-repair image and never touches the live
    /// disk or its trace, so the window stays valid; every other step
    /// appends to the trace or reopens the store, which ends the window.
    fn keeps_last_window(&self) -> bool {
        match self {
            Step::Commit | Step::CommitBatch(_) | Step::Checkpoint | Step::KillInOpen { .. } => {
                true
            }
            Step::Restart
            | Step::PowerCut { .. }
            | Step::KillInCommit { .. }
            | Step::KillInCheckpoint { .. } => false,
        }
    }

    /// The step as Rust source, for pasting into `REPLAYS`.
    fn literal(&self) -> String {
        match self {
            Step::Commit => "Step::Commit".into(),
            Step::CommitBatch(k) => format!("Step::CommitBatch({k})"),
            Step::Checkpoint => "Step::Checkpoint".into(),
            Step::Restart => "Step::Restart".into(),
            Step::PowerCut { policy } => format!("Step::PowerCut {{ policy: Policy::{policy:?} }}"),
            Step::KillInCommit { after } => format!("Step::KillInCommit {{ after: {after} }}"),
            Step::KillInCheckpoint { after } => {
                format!("Step::KillInCheckpoint {{ after: {after} }}")
            }
            Step::KillInOpen { after } => format!("Step::KillInOpen {{ after: {after} }}"),
        }
    }
}

fn literal(steps: &[Step]) -> String {
    let items: Vec<String> = steps.iter().map(Step::literal).collect();
    format!("&[{}]", items.join(", "))
}

/// Whether a run forces the deep enumeration on or leaves it to the
/// environment.
#[derive(Clone, Copy)]
enum Deep {
    FromEnv,
    On,
}

/// Run `steps` on a fresh store in `mode`, the deep enumeration as the
/// environment sets it.
fn run(mode: Mode, steps: &[Step]) -> Result<(), Violation> {
    run_at(mode, steps, Deep::FromEnv)
}

/// Run `steps` on a fresh store in `mode` with the deep enumeration forced
/// on.
fn run_deep(mode: Mode, steps: &[Step]) -> Result<(), Violation> {
    run_at(mode, steps, Deep::On)
}

/// [`run`] with `deep` chosen.
fn run_at(mode: Mode, steps: &[Step], deep: Deep) -> Result<(), Violation> {
    run_tallied(mode, steps, deep, OpenArm::Drawn).0
}

/// [`run_at`] with the kills inside an open it drew counted, and the census
/// mutant `arm` applied to the open's image.
fn run_tallied(
    mode: Mode,
    steps: &[Step],
    deep: Deep,
    arm: OpenArm,
) -> (Result<(), Violation>, OpenKills) {
    let mut sut = match Sut::new(mode, deep) {
        Ok(sut) => sut,
        Err(violation) => return (Err(violation), OpenKills::default()),
    };
    sut.open_image = arm.image();
    let outcome = (|| {
        for step in steps {
            sut.step(*step)?;
            if let Some(fired) = sut.fired {
                kills(mode)[0].fetch_add(1, Ordering::Relaxed);
                kills(mode)[1].fetch_add(usize::from(fired), Ordering::Relaxed);
            }
        }
        sut.finish()
    })();
    (outcome, std::mem::take(&mut sut.open_kills))
}

/// [`run`], with a finding a listed defect explains passing.
fn verdict(mode: Mode, steps: &[Step]) -> Result<(), String> {
    expected_or_fail(mode, steps, run(mode, steps))
}

/// `outcome` of running `steps` in `mode`, with a finding a listed defect
/// explains passing.
fn expected_or_fail(
    mode: Mode,
    steps: &[Step],
    outcome: Result<(), Violation>,
) -> Result<(), String> {
    match outcome {
        Ok(()) => Ok(()),
        Err(v)
            if DB_EXPECTED_FAILURES
                .iter()
                .any(|e| e.explains(mode, steps, &v)) =>
        {
            Ok(())
        }
        Err(v) => Err(format!(
            "{:?} ({:?}) in {mode:?}: {}\n{}",
            v.check, v.source, v.detail, v.excerpt
        )),
    }
}

/// Compile-time guard: a new `Step` variant must be named here, which is
/// where `step_strategy` below must also draw it.
fn _every_step_is_drawn(step: Step) {
    match step {
        Step::Commit
        | Step::CommitBatch(_)
        | Step::Checkpoint
        | Step::Restart
        | Step::PowerCut { .. }
        | Step::KillInCommit { .. }
        | Step::KillInCheckpoint { .. }
        | Step::KillInOpen { .. } => {}
    }
}

/// The step strategy with `arm` applied to the kill inside the open: the
/// honest arm, or a census mutant (`open_kill_tests`).
fn step_strategy_with(mode: Mode, arm: OpenArm) -> impl Strategy<Value = Step> {
    let b = budgets(mode);
    let open = open_kill_step(mode, arm);
    prop_oneof![
        6 => Just(Step::Commit),
        1 => (2u8..=4).prop_map(Step::CommitBatch),
        2 => Just(Step::Checkpoint),
        1 => Just(Step::Restart),
        1 => prop::sample::select(&Policy::BOTH[..]).prop_map(|policy| Step::PowerCut { policy }),
        1 => (0..budget_u8(b.commit)).prop_map(|after| Step::KillInCommit { after }),
        // In range for a checkpoint with or without a commit pending.
        1 => (0..budget_u8(b.dirty.min(b.clean))).prop_map(|after| Step::KillInCheckpoint { after }),
        1 => open,
    ]
}

/// A kill inside the recovery open, its budget drawn below the mode's
/// measured open (or the census mutant `arm` in its place).
fn open_kill_step(mode: Mode, arm: OpenArm) -> impl Strategy<Value = Step> {
    (0..budget_u8(open_calls_bound(mode))).prop_map(move |n| arm.step(n))
}

/// A kill or a cut with the recovery open of the disk it left killed right
/// after: the open that has a torn tail to repair.
fn kill_then_open_kill(mode: Mode, arm: OpenArm) -> impl Strategy<Value = Vec<Step>> {
    let b = budgets(mode);
    let left = prop_oneof![
        3 => (0..budget_u8(b.commit)).prop_map(|after| Step::KillInCommit { after }),
        1 => (0..budget_u8(b.dirty.min(b.clean))).prop_map(|after| Step::KillInCheckpoint { after }),
        1 => prop::sample::select(&Policy::BOTH[..]).prop_map(|policy| Step::PowerCut { policy }),
    ];
    (left, open_kill_step(mode, arm)).prop_map(|(left, open)| vec![left, open])
}

/// One to twelve draws, each a step or a kill or cut with the open of its
/// disk killed right after, as the steps of one sequence.
fn sequence_strategy(mode: Mode, arm: OpenArm) -> impl Strategy<Value = Vec<Step>> {
    let draw = prop_oneof![
        15 => step_strategy_with(mode, arm).prop_map(|step| vec![step]),
        8 => kill_then_open_kill(mode, arm),
    ];
    prop::collection::vec(draw, 1..=12).prop_map(|draws| draws.concat())
}

fn config() -> Config {
    let mut config = Config {
        failure_persistence: None,
        ..Config::default()
    };
    if std::env::var_os("PROPTEST_CASES").is_none() {
        config.cases = 32;
    }
    if matches!(config.rng_seed, RngSeed::Random) {
        config.rng_seed = RngSeed::Fixed(PINNED_SEED);
    }
    config
}

fn sampled(mode: Mode) {
    let config = config();
    let seed = config.rng_seed;
    let mut runner = TestRunner::new(config);
    let strategy = sequence_strategy(mode, OpenArm::Drawn);
    let outcome = runner.run(&strategy, |steps| {
        verdict(mode, &steps).map_err(TestCaseError::fail)
    });
    let (drawn, fired) = (
        kills(mode)[0].load(Ordering::Relaxed),
        kills(mode)[1].load(Ordering::Relaxed),
    );
    eprintln!("{mode:?}: {fired} of {drawn} drawn kills fired inside their step");
    if let Err(error) = outcome {
        let (reason, steps) = match error {
            TestError::Fail(reason, steps) => (reason.to_string(), steps),
            TestError::Abort(reason) => panic!("proptest aborted: {reason}"),
        };
        panic!(
            "durability crash model violated\nmode: {mode:?}\nseed: {seed:?}\nreplay: (Mode::{mode:?}, {})\n{reason}",
            literal(&steps)
        );
    }
}

#[test]
fn full_sampled_sequences_hold() {
    sampled(Mode::Full);
}

#[test]
fn everysecond_sampled_sequences_hold() {
    sampled(Mode::EverySecond);
}

#[test]
fn snapshot_sampled_sequences_hold() {
    sampled(Mode::Snapshot);
}

#[test]
fn memory_sampled_sequences_hold() {
    sampled(Mode::Memory);
}

/// Sequences a past failure shrank to, pasted from a failure report. Each
/// must stay green once its defect is fixed.
const REPLAYS: &[(Mode, &[Step])] = &[];

#[test]
fn replay_regressions() {
    for (mode, steps) in REPLAYS {
        verdict(*mode, steps).unwrap_or_else(|e| panic!("{mode:?} {}: {e}", literal(steps)));
    }
}

/// A drawn kill is spent inside its step. Every commit budget below the
/// measured call count fires and the count itself does not (except in
/// `EverySecond`, whose timer's barrier can spend budget early); a checkpoint
/// kill fires for every `after`, with a commit pending and without.
#[test]
fn kill_budgets_are_spent_inside_their_step() {
    for mode in Mode::ALL {
        let b = budgets(mode);
        for after in 0..=budget_u8(b.commit) {
            let mut sut = Sut::new(mode, Deep::FromEnv).expect("store");
            sut.step(Step::Commit).expect("a commit");
            sut.step(Step::KillInCommit { after })
                .expect("the kill step");
            let fired = sut.fired.expect("a kill step reports");
            if usize::from(after) < b.commit {
                assert!(fired, "{mode:?} commit kill after {after} did not fire");
            } else if mode.kill_budget_is_exact() {
                assert!(
                    !fired,
                    "{mode:?} commit kill after {after} outlived the commit"
                );
            }
        }
        for (pending, calls) in [(false, b.clean), (true, b.dirty)] {
            for after in 0..budget_u8(calls) {
                let mut sut = Sut::new(mode, Deep::FromEnv).expect("store");
                if pending {
                    sut.step(Step::Commit).expect("a commit");
                }
                sut.step(Step::KillInCheckpoint { after })
                    .expect("the kill step");
                assert_eq!(
                    sut.fired,
                    Some(true),
                    "{mode:?} kill after {after} ({pending})"
                );
            }
        }
    }
}

/// A kill declared past the checkpoint's cost fails loudly.
#[test]
#[should_panic(expected = "is past the")]
fn a_checkpoint_kill_past_its_budget_is_refused() {
    let mut sut = Sut::new(Mode::Full, Deep::FromEnv).expect("store");
    let after = budget_u8(budgets(Mode::Full).clean);
    let _ = sut.step(Step::KillInCheckpoint { after });
}

/// The `:memory:` store: commits and a checkpoint are visible (no crash model
/// applies; nothing is durable).
#[test]
fn memory_uri_smoke() {
    let db = Database::open_with(":memory:", Mode::Full.options()).expect("open :memory:");
    let mut conn = db.connect().expect("connect");
    conn.query("CREATE (:C {seq: 1})").expect("commit");
    conn.query("UNWIND [2, 3] AS s CREATE (:C {seq: s})")
        .expect("batch");
    db.checkpoint().expect("checkpoint");
    drop(conn);
    assert_eq!(read_rows(&db).expect("rows"), vec![1, 2, 3]);
}

/// `EverySecond`'s timer barriers an acknowledged commit: wait (at most 3 s)
/// for a WAL barrier in the trace, cut the power, and the commit survives.
/// Outside the proptest because it reads the clock; it is the only check that
/// fails when the timer never barriers, which the floor cannot (see the
/// module doc).
#[test]
fn everysecond_timer_barriers_an_acked_commit() {
    let mut sut = Sut::new(Mode::EverySecond, Deep::FromEnv).expect("store");
    sut.step(Step::Commit).expect("a commit");
    let started = Instant::now();
    let barriered = |vfs: &CrashVfs| {
        vfs.trace()
            .iter()
            .any(|e| matches!(e, VfsEvent::Barrier { path } if path.starts_with(&wal_prefix())))
    };
    while !barriered(&sut.vfs) && started.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        barriered(&sut.vfs),
        "no WAL barrier within 3 s of an acknowledged commit"
    );
    sut.step(Step::PowerCut {
        policy: Policy::Strict,
    })
    .expect("the commit survives a cut");
    assert_eq!(sut.model.history, vec![0]);
}
