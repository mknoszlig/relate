//! A kill inside the recovery open of the whole `Database` (ADR-0966,
//! ADR-1011): the disk a kill or a cut left, before any open repaired it, is
//! opened with the process killed after `n` mutating calls, the process comes
//! back and opens again, and that second open must hold what a clean open of
//! another copy of the same disk holds.
//!
//! # Why a twin of a recorded image
//!
//! A kill or cut step of this model ends by reopening the live disk
//! (`Sut::reopen`, `Sut::power_cut`), so by the time a later step runs the live
//! disk is repaired and an open of it makes only the calls of a clean disk:
//! a kill there never reaches the repair. The state a recovery open really
//! repairs is the disk as the kill or the cut left it, so that image
//! ([`PreRepair`]) is recorded before the reopen and a `KillInOpen` step runs
//! on a twin built over it. The live `Sut` is untouched by the step: it
//! continues as after the earlier reopen. With no kill or cut before the
//! step the image is the live disk's kill image, which is a clean disk and a
//! trivially short open ([`Provenance::LiveDisk`], counted by the census and
//! never enough to clear its floors).
//!
//! # The oracle
//!
//! The second open must succeed, and its rows must equal the rows of a clean
//! open of a copy of the same image exactly (the fixpoint property); the rows
//! must also be a prefix of the commits attempted when the image was taken,
//! ending on a commit boundary. The WAL directory is compared with the clean
//! open's listing: the two known defects the Database's open reaches are
//! pinned in `open_kill_pins`.
//!
//! # EverySecond
//!
//! The mode's timer thread barriers the WAL a second after the open, so a
//! barrier it spends from the kill budget can move the call a kill lands on;
//! the verdict stays sound because the oracle reads rows and listings, not a
//! predicted call.

use std::sync::Arc;

use relate::Database;
use relate_test_support::crash_vfs::{
    crash_image, CrashImage, CrashPolicy, CrashState, CrashVfs, EntryDurability, Persistence,
    RefusedCall,
};

use super::open_kill_pins::{decide_open, decide_open_outcome, OpenOutcome, OpenVerdict};
use super::oracle::{self, Check, Source, Violation};
use super::settle::codec;
use super::sut::open_rows;
use super::{Mode, Step, Sut};

/// The kill image's policy: a file sync also persists its own new entry.
const KILL_POLICY: CrashPolicy = CrashPolicy::pessimistic(EntryDurability::FileSyncPersists);

/// The most mutating calls a clean open of a disk a kill or a cut left was
/// measured making, per mode (`an_open_makes_at_most_the_declared_calls`, and
/// the maxima of the census runs): a `KillInOpen` draws its budget below it.
pub(super) fn open_calls_bound(mode: Mode) -> usize {
    match mode {
        Mode::Full => 15,
        Mode::EverySecond => 12,
        Mode::Snapshot => 13,
        Mode::Memory => 10,
    }
}

/// A finding of a killed open: the check it failed and what it saw.
pub(super) type Failure = (Check, String);

/// A disk a kill or a cut left, as the recovery open finds it, and the
/// commits attempted when it was taken.
#[derive(Clone)]
pub(super) struct PreRepair {
    pub(super) image: CrashImage,
    /// Every row value attempted, in commit order, the in-doubt commit of a
    /// kill included.
    pub(super) attempted: Vec<i64>,
    /// The row counts that end a commit.
    pub(super) bounds: Vec<usize>,
}

impl PreRepair {
    /// The disk as a kill at the end of `sut`'s trace leaves it.
    pub(super) fn kill_image_of(sut: &Sut, extra: Option<i64>) -> Self {
        let trace = sut.vfs.trace();
        let mut attempted = sut.model.history.clone();
        let mut bounds = sut.model.bounds.clone();
        if let Some(seq) = extra {
            attempted.push(seq);
            bounds.push(attempted.len());
        }
        Self {
            image: crash_image(&trace, trace.len(), &Persistence::Kill, &KILL_POLICY)
                .expect("a recorded trace builds a kill image"),
            attempted,
            bounds,
        }
    }
}

/// Which image a `KillInOpen` step runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ImageSource {
    /// The pre-repair image of the last kill or cut (the live disk's kill
    /// image when none ran yet).
    Recorded,
    /// The mutant: always the live disk's kill image, which an earlier open
    /// has repaired.
    LiveDisk,
}

/// Where the image of one step came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Provenance {
    /// Recorded at a kill or a cut, before any open repaired it.
    PreRepair,
    /// The live disk, which every earlier kill or cut has had reopened.
    LiveDisk,
}

/// What the open after a kill is held to. The honest oracle is the fixpoint;
/// the flawed one is the planted model flaw of the proof control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OpenOracle {
    /// The rows of a clean open of the same image.
    Fixpoint,
    /// A flawed oracle that predicts the open loses the last row.
    LosesLastRow,
}

/// One kill inside an open, on a twin of an image, with the open after it.
pub(super) struct OpenKillRun {
    /// The process died inside the open.
    pub(super) fired: bool,
    /// The open returned `Ok` over the dead process: the kill hit the
    /// best-effort removal of a temporary file ([`decide_open_outcome`]).
    pub(super) swallowed_cleanup: Option<RefusedCall>,
    /// The mutating calls an unkilled open of the image makes.
    pub(super) open_calls: usize,
    /// The mutating calls an open of the disk that clean open left makes: a
    /// disk an earlier open already repaired.
    pub(super) settled_calls: usize,
    pub(super) clean_rows: Vec<i64>,
    pub(super) after_rows: Vec<i64>,
    pub(super) clean_wal: Vec<String>,
    pub(super) after_wal: Vec<String>,
    pub(super) verdict: Result<OpenVerdict, Failure>,
    /// The twin the kill ran on, and the `Database` of its second open.
    pub(super) twin: Arc<CrashVfs>,
    pub(super) db: Option<Database>,
}

impl OpenKillRun {
    /// The clean open made more calls than an open of an already repaired
    /// disk: the kill had something to repair.
    pub(super) fn repairing(&self) -> bool {
        self.open_calls > self.settled_calls
    }
}

/// What an unkilled open of an image gave.
pub(super) struct CleanOpen {
    rows: Vec<i64>,
    /// The mutating calls of the open, as a kill budget counts them (see
    /// [`open_calls`]).
    calls: usize,
    wal: Vec<String>,
    /// The disk the open left, as a kill finds it.
    left: CrashImage,
}

fn wal_listing(vfs: &CrashVfs) -> Vec<String> {
    use relate_storage::Vfs;
    let mut names = vfs
        .list_dir(codec().wal_dir())
        .expect("the store has a wal directory after an open");
    names.sort();
    names
}

/// A kill budget no open spends.
const UNSPENT: usize = 1 << 10;

/// Open `image` on a twin armed to die after `after` mutating calls: whether
/// the process died inside the open. An open the kill interrupted must fail
/// and an open that failed on its own is a defect, not a kill. Returns the
/// budget the twin has left too.
fn open_armed(mode: Mode, image: &CrashImage, after: usize) -> (bool, Option<usize>) {
    let twin = CrashVfs::over_image(image, mode.durable()).expect("the image seeds a disk");
    twin.arm_crash_after(after);
    let attempt = open_rows(&twin, mode);
    let died = twin.state() == CrashState::Dead;
    assert_eq!(
        attempt.is_err(),
        died,
        "an open the kill interrupted reported success, or an open failed on its own: {:?}",
        attempt.as_ref().err()
    );
    let left = match twin.state() {
        CrashState::Armed { remaining } => Some(remaining),
        CrashState::Live | CrashState::Dead => None,
    };
    if let Ok((db, _)) = attempt {
        db.leak_without_checkpoint();
    }
    (died, left)
}

/// The mutating calls an open of `image` makes, as a kill budget counts them:
/// the least budget the open outlives. A call that records no event spends no
/// budget yet still dies once the budget is gone, so the budget an unkilled
/// open spends is only a lower bound; the probes start there.
fn open_calls(mode: Mode, image: &CrashImage) -> usize {
    let (_, left) = open_armed(mode, image, UNSPENT);
    let spent = UNSPENT - left.expect("an unkilled open leaves its budget armed");
    (spent..UNSPENT)
        .find(|after| !open_armed(mode, image, *after).0)
        .expect("an open finishes within its measured budget")
}

pub(super) fn clean_open(mode: Mode, image: &CrashImage) -> Result<CleanOpen, String> {
    let vfs = CrashVfs::over_image(image, mode.durable()).expect("the image seeds a disk");
    let (db, rows) = open_rows(&vfs, mode)?;
    let wal = wal_listing(&vfs);
    db.leak_without_checkpoint();
    let trace = vfs.trace();
    Ok(CleanOpen {
        rows,
        calls: open_calls(mode, image),
        wal,
        left: crash_image(&trace, trace.len(), &Persistence::Kill, &KILL_POLICY)
            .expect("a recorded trace builds a kill image"),
    })
}

/// Open a twin of `pre` with the process killed after `after` mutating
/// calls, open it again, and judge that against a clean open of another twin.
pub(super) fn run_killed_open(
    mode: Mode,
    pre: &PreRepair,
    after: u8,
    oracle: OpenOracle,
) -> Result<OpenKillRun, Failure> {
    let clean = clean_open(mode, &pre.image).map_err(|e| (Check::OpenFailed, e))?;
    let settled = clean_open(mode, &clean.left).map_err(|e| (Check::OpenFailed, e))?;

    let twin = CrashVfs::over_image(&pre.image, mode.durable()).expect("the image seeds a disk");
    twin.arm_crash_after(usize::from(after));
    let attempt = open_rows(&twin, mode);
    let died = twin.state() == CrashState::Dead;
    // The call the kill hit never reached the disk, so it is not the trace's
    // last event (that is the last call served, its neighbour).
    let killed_call = twin.refused_call();
    let swallowed =
        decide_open_outcome(attempt.is_ok(), died, killed_call.as_ref()).map_err(|detail| {
            (
                Check::KilledOpenDiffers,
                format!(
                    "a kill after {after} calls (a clean open makes {} calls): {detail}: {:?}",
                    clean.calls,
                    attempt.as_ref().err()
                ),
            )
        })? == OpenOutcome::SwallowedCleanup;
    if let Ok((db, _)) = attempt {
        db.leak_without_checkpoint();
    }
    twin.revive();
    let (db, after_rows) = open_rows(&twin, mode)
        .map_err(|e| (Check::OpenFailed, format!("the open after the kill: {e}")))?;
    let after_wal = wal_listing(&twin);

    let mut expected = clean.rows.clone();
    if oracle == OpenOracle::LosesLastRow {
        expected.pop();
    }
    let verdict = judge_open(pre, died, &expected, &after_rows, &after_wal, &clean.wal);
    Ok(OpenKillRun {
        fired: died,
        swallowed_cleanup: swallowed.then(|| killed_call.clone()).flatten(),
        open_calls: clean.calls,
        settled_calls: settled.calls,
        clean_rows: clean.rows,
        after_rows,
        clean_wal: clean.wal,
        after_wal,
        verdict,
        twin,
        db: Some(db),
    })
}

/// The open after a kill must hold `expected` rows exactly, a prefix of the
/// attempted commits on a commit boundary, and the WAL files a clean open
/// leaves, up to the two pinned defects.
fn judge_open(
    pre: &PreRepair,
    fired: bool,
    expected: &[i64],
    after_rows: &[i64],
    after_wal: &[String],
    clean_wal: &[String],
) -> Result<OpenVerdict, Failure> {
    let attempted = oracle::Expect {
        attempted: &pre.attempted,
        bounds: &pre.bounds,
        floor: 0,
        ceiling: pre.attempted.len(),
    };
    oracle::judge(after_rows, &attempted)?;
    if after_rows != expected {
        return Err((
            Check::KilledOpenDiffers,
            format!(
                "the open after a kill inside the open holds {after_rows:?}, a clean open of the same disk holds {expected:?}: a commit was lost, gained or reordered; never covered by a pin, file it with this sequence"
            ),
        ));
    }
    decide_open(fired, after_wal, clean_wal).map_err(|d| (Check::KilledOpenDiffers, d))
}

/// The kill-inside-the-open tally of one run (or of a whole census).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct OpenKills {
    /// `KillInOpen` steps run.
    pub(super) drawn: usize,
    /// Of those, the opens the kill interrupted.
    pub(super) fired: usize,
    /// The fired kills by budget `n` (the process dies at call `n + 1`).
    pub(super) fired_by_budget: Vec<usize>,
    /// The fired kills by the mutating calls the same open makes unkilled.
    pub(super) fired_by_open_calls: Vec<usize>,
    /// The fired kills on an open that had a repair to make.
    pub(super) fired_repairing: usize,
    /// The steps that ran on an image of a kill or cut, and on the live disk.
    pub(super) pre_repair_steps: usize,
    pub(super) live_disk_steps: usize,
    /// The most mutating calls any measured open made.
    pub(super) max_open_calls: usize,
    /// Opens that made more mutating calls than [`open_calls_bound`]. The
    /// bound only limits the kill budget the strategy draws; it is not a
    /// correctness property and loosens no oracle: an open past it is judged
    /// exactly like any other (rows, listing, pins), it is just covered less,
    /// because the calls past the bound are never killed. The census keeps
    /// such opens rare.
    pub(super) beyond_bound: usize,
    /// Kills that hit a best-effort temporary-file removal the open swallowed.
    pub(super) swallowed_cleanups: usize,
    /// Permitted-and-counted occurrences of each pinned defect.
    pub(super) layout_pins: usize,
    pub(super) litter_pins: usize,
}

fn bump(counts: &mut Vec<usize>, index: usize, by: usize) {
    if counts.len() <= index {
        counts.resize(index + 1, 0);
    }
    counts[index] += by;
}

impl OpenKills {
    pub(super) fn record(&mut self, mode: Mode, after: u8, from: Provenance, run: &OpenKillRun) {
        self.drawn += 1;
        match from {
            Provenance::PreRepair => self.pre_repair_steps += 1,
            Provenance::LiveDisk => self.live_disk_steps += 1,
        }
        self.max_open_calls = self.max_open_calls.max(run.open_calls);
        self.beyond_bound += usize::from(run.open_calls > open_calls_bound(mode));
        if run.fired {
            self.fired += 1;
            bump(&mut self.fired_by_budget, usize::from(after), 1);
            bump(&mut self.fired_by_open_calls, run.open_calls, 1);
            self.fired_repairing += usize::from(run.repairing());
            self.swallowed_cleanups += usize::from(run.swallowed_cleanup.is_some());
        }
        if let Ok(verdict) = &run.verdict {
            self.layout_pins += usize::from(verdict.layout.is_pinned());
            self.litter_pins += usize::from(verdict.litter.is_pinned());
        }
    }

    /// Fired kills at a budget `n >= 1`.
    pub(super) fn fired_beyond_first_call(&self) -> usize {
        self.fired_by_budget.iter().skip(1).sum()
    }

    pub(super) fn merge(&mut self, other: &Self) {
        self.drawn += other.drawn;
        self.fired += other.fired;
        for (n, c) in other.fired_by_budget.iter().enumerate() {
            bump(&mut self.fired_by_budget, n, *c);
        }
        for (n, c) in other.fired_by_open_calls.iter().enumerate() {
            bump(&mut self.fired_by_open_calls, n, *c);
        }
        self.fired_repairing += other.fired_repairing;
        self.pre_repair_steps += other.pre_repair_steps;
        self.live_disk_steps += other.live_disk_steps;
        self.max_open_calls = self.max_open_calls.max(other.max_open_calls);
        self.beyond_bound += other.beyond_bound;
        self.swallowed_cleanups += other.swallowed_cleanups;
        self.layout_pins += other.layout_pins;
        self.litter_pins += other.litter_pins;
    }
}

impl Sut {
    /// Record the disk a kill (`extra` is its in-doubt commit) leaves, before
    /// the reopen repairs it.
    pub(super) fn record_pre_repair(&mut self, extra: Option<i64>) {
        self.pre_repair = Some(PreRepair::kill_image_of(self, extra));
    }

    /// The image and where it came from, for the next `KillInOpen`.
    fn open_kill_image(&self) -> (Provenance, PreRepair) {
        match (&self.open_image, &self.pre_repair) {
            (ImageSource::Recorded, Some(pre)) => (Provenance::PreRepair, pre.clone()),
            _ => (Provenance::LiveDisk, PreRepair::kill_image_of(self, None)),
        }
    }

    /// Kill the recovery open of the disk the last kill or cut left, after
    /// `after` mutating calls, open it again and judge it against a clean
    /// open. The live store is untouched: it continues as after the earlier
    /// reopen.
    pub(super) fn kill_in_open(&mut self, after: u8) -> Result<(), Violation> {
        let (from, pre) = self.open_kill_image();
        let run = run_killed_open(self.mode, &pre, after, self.open_oracle);
        let run = match run {
            Ok(run) => run,
            Err((check, detail)) => {
                return Err(Violation {
                    check,
                    source: Source::KilledOpen,
                    detail,
                    excerpt: String::new(),
                })
            }
        };
        self.fired = Some(run.fired);
        self.open_kills.record(self.mode, after, from, &run);
        let result = run.verdict.clone();
        if let Some(db) = run.db {
            db.leak_without_checkpoint();
        }
        match result {
            Ok(_) => Ok(()),
            Err((check, detail)) => Err(Violation {
                check,
                source: Source::KilledOpen,
                detail: format!(
                    "a kill after {after} calls (fired: {}, the open makes {}): {detail}",
                    run.fired, run.open_calls
                ),
                excerpt: oracle::excerpt(&run.twin.trace(), run.twin.trace_len()),
            }),
        }
    }
}

/// How the strategy draws the kill inside the open: honestly, or as one of
/// the census mutants the proof test must see go red.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OpenArm {
    Drawn,
    /// The budget always outlives the open.
    NeverFires,
    /// The step is a plain restart.
    PlainRestart,
    /// The budget is always zero.
    OnlyZero,
    /// The kill runs on the live disk an earlier open already repaired.
    LiveDisk,
}

impl OpenArm {
    /// The step this arm draws for a kill budget `n` below the open's bound:
    /// the one place an arm's draw is decided.
    pub(super) fn step(self, n: u8) -> Step {
        match self {
            Self::Drawn | Self::LiveDisk => Step::KillInOpen { after: n },
            Self::NeverFires => Step::KillInOpen { after: u8::MAX },
            Self::PlainRestart => Step::Restart,
            Self::OnlyZero => Step::KillInOpen { after: 0 },
        }
    }

    /// The disk image a `KillInOpen` step of this arm kills the open of.
    pub(super) fn image(self) -> ImageSource {
        match self {
            Self::LiveDisk => ImageSource::LiveDisk,
            Self::Drawn | Self::NeverFires | Self::PlainRestart | Self::OnlyZero => {
                ImageSource::Recorded
            }
        }
    }

    /// Whether the census judges the arm's runs against the model. A mutant is
    /// judged by its tally alone: its runs need not pass the model (the
    /// live-disk arm opens the repaired disk a kill left, where a listed
    /// defect of that disk can show).
    pub(super) fn judged(self) -> bool {
        match self {
            Self::Drawn => true,
            Self::NeverFires | Self::PlainRestart | Self::OnlyZero | Self::LiveDisk => false,
        }
    }
}
