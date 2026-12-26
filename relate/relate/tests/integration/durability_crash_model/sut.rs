//! The system under test: a `Database` on a `CrashVfs`, the model of what
//! it was driven to hold, and the measured kill budgets. Split from the root
//! module so the harness stays beside `oracle`, `expected` and `settle` and
//! the root stays the mode/step envelope, the `run*` entry points and the
//! tests.

use std::collections::HashSet;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, OnceLock};

use relate::Database;
use relate_storage::MemoryVfs;
use relate_test_support::crash_vfs::{
    crash_image, crash_points, persistence_choices, Annotation, CrashImage, CrashState, CrashVfs,
    Persistence, PersistenceBound, VfsEvent,
};

use super::open_kill::{ImageSource, OpenKills, OpenOracle, PreRepair};
use super::oracle::{self, fingerprint, read_rows, Check, Expect, Source, Violation};
use super::settle::codec;
use super::{Deep, Mode, Policy, Step};

/// The rows the model expects the store to hold, as attempted.
#[derive(Default)]
pub(super) struct Model {
    /// Row values in commit order: acknowledged, or observed after a reopen.
    pub(super) history: Vec<i64>,
    /// The row counts that end a commit.
    pub(super) bounds: Vec<usize>,
    pub(super) next_seq: i64,
    /// Rows the current disk was seeded with by a power cut.
    pub(super) floor_base: usize,
}

/// The mutating calls a commit and a checkpoint make, measured from a trace
/// (the smallest seen, so a kill drawn below it always fires inside the step).
/// A checkpoint publishes less when no commit is pending, so it has two.
#[derive(Clone, Copy, Debug)]
pub(super) struct Budgets {
    pub(super) commit: usize,
    /// A checkpoint with commits not yet published.
    pub(super) dirty: usize,
    /// A checkpoint with nothing new to publish.
    pub(super) clean: usize,
}

/// A measured call count as a kill's `after`.
pub(super) fn budget_u8(calls: usize) -> u8 {
    u8::try_from(calls).expect("a measured call count fits a kill budget")
}

/// The `after` that kills a checkpoint right after its first rename to
/// `manifest.json` (before the directory sync), read from a measured
/// checkpoint with a commit pending: the call index depends on the snapshot
/// codec the build has.
pub(super) fn first_manifest_rename_calls(mode: Mode) -> u8 {
    let mut sut = Sut::new(mode, Deep::FromEnv).expect("measurement store");
    sut.step(Step::Commit).expect("a commit");
    let from = sut.vfs.trace_len();
    sut.step(Step::Checkpoint).expect("a checkpoint");
    let trace = sut.vfs.trace();
    let mut calls = 0;
    for event in trace[from..].iter().filter(|e| e.is_mutating()) {
        calls += 1;
        if matches!(event, VfsEvent::Rename { to, .. } if to == codec().checkpoint_image()) {
            return budget_u8(calls);
        }
    }
    panic!("a checkpoint renames a manifest into place");
}

pub(super) fn mutating(trace: &[VfsEvent]) -> usize {
    trace.iter().filter(|e| e.is_mutating()).count()
}

pub(super) fn budgets(mode: Mode) -> Budgets {
    static CELLS: [OnceLock<Budgets>; 4] = [const { OnceLock::new() }; 4];
    let cell = &CELLS[Mode::ALL.iter().position(|m| *m == mode).expect("a mode")];
    *cell.get_or_init(|| {
        let mut sut = Sut::new(mode, Deep::FromEnv).expect("measurement store");
        let mut b = Budgets {
            commit: usize::MAX,
            dirty: usize::MAX,
            clean: usize::MAX,
        };
        let calls = |sut: &mut Sut, step| {
            let before = mutating(&sut.vfs.trace());
            sut.step(step).expect("a measured step");
            mutating(&sut.vfs.trace()) - before
        };
        b.clean = b.clean.min(calls(&mut sut, Step::Checkpoint));
        for _ in 0..2 {
            b.commit = b.commit.min(calls(&mut sut, Step::Commit));
            b.dirty = b.dirty.min(calls(&mut sut, Step::Checkpoint));
            b.clean = b.clean.min(calls(&mut sut, Step::Checkpoint));
        }
        b
    })
}

/// How many drawn kills fired inside their step.
pub(super) static KILLS: [[AtomicUsize; 2]; 4] =
    [const { [AtomicUsize::new(0), AtomicUsize::new(0)] }; 4];

pub(super) fn kills(mode: Mode) -> &'static [AtomicUsize; 2] {
    &KILLS[Mode::ALL.iter().position(|m| *m == mode).expect("a mode")]
}

/// The system under test: a `Database` on a `CrashVfs`, and the model.
pub(super) struct Sut {
    pub(super) mode: Mode,
    pub(super) vfs: Arc<CrashVfs>,
    pub(super) db: Option<Database>,
    pub(super) model: Model,
    /// The trace window of the last step when it was a commit or checkpoint.
    pub(super) last: Option<(usize, usize)>,
    /// The rows the last completed checkpoint published (what a checkpoint
    /// with nothing pending would not rewrite).
    pub(super) published: usize,
    /// Whether the last-step enumeration also tries torn writes and
    /// directory orders (`RELATE_DB_CRASH_DEEP`).
    pub(super) deep: bool,
    /// Whether the last kill step fired inside its step.
    pub(super) fired: Option<bool>,
    /// The disk the last kill or cut left, before any open repaired it.
    pub(super) pre_repair: Option<PreRepair>,
    /// Which image a `KillInOpen` runs on, and what it is held to (the
    /// census mutants and the planted flaw set these; they are honest here).
    pub(super) open_image: ImageSource,
    pub(super) open_oracle: OpenOracle,
    /// The kills inside a recovery open this run drew.
    pub(super) open_kills: OpenKills,
}

impl Drop for Sut {
    fn drop(&mut self) {
        if let Some(db) = self.db.take() {
            db.leak_without_checkpoint();
        }
    }
}

pub(super) fn violation(
    vfs: &CrashVfs,
    at: usize,
    check: Check,
    source: Source,
    detail: String,
) -> Violation {
    Violation {
        check,
        source,
        detail,
        excerpt: oracle::excerpt(&vfs.trace(), at),
    }
}

/// Open `mode`'s store on `vfs` and read its rows.
pub(super) fn open_rows(vfs: &Arc<CrashVfs>, mode: Mode) -> Result<(Database, Vec<i64>), String> {
    let db = Database::open_vfs(Arc::clone(vfs) as _, mode.options())
        .map_err(|e| format!("open failed: {e}"))?;
    let rows = match read_rows(&db) {
        Ok(rows) => rows,
        Err(e) => {
            db.leak_without_checkpoint();
            return Err(e);
        }
    };
    Ok((db, rows))
}

impl Sut {
    pub(super) fn new(mode: Mode, deep: Deep) -> Result<Self, Violation> {
        let vfs = CrashVfs::over(Arc::new(MemoryVfs::new()), mode.durable());
        let db = Database::open_vfs(Arc::clone(&vfs) as _, mode.options()).map_err(|e| {
            violation(
                &vfs,
                0,
                Check::OpenFailed,
                Source::Run,
                format!("creating open: {e}"),
            )
        })?;
        Ok(Self {
            mode,
            vfs,
            db: Some(db),
            model: Model {
                bounds: vec![0],
                ..Model::default()
            },
            last: None,
            published: 0,
            deep: matches!(deep, Deep::On)
                || std::env::var("RELATE_DB_CRASH_DEEP").is_ok_and(|v| !v.is_empty() && v != "0"),
            fired: None,
            pre_repair: None,
            open_image: ImageSource::Recorded,
            open_oracle: OpenOracle::Fixpoint,
            open_kills: OpenKills::default(),
        })
    }

    pub(super) fn db(&self) -> &Database {
        self.db.as_ref().expect("the handle is open")
    }

    pub(super) fn fail(&self, check: Check, source: Source, detail: String) -> Violation {
        violation(&self.vfs, self.vfs.trace_len(), check, source, detail)
    }

    pub(super) fn query(&self, text: &str) -> relate::Result<()> {
        self.db().connect()?.query(text).map(|_| ())
    }

    /// The statement creating the next `k` rows.
    pub(super) fn commit_text(&self, k: usize) -> (String, i64) {
        let first = self.model.next_seq;
        let text = if k == 1 {
            format!("CREATE (:C {{seq: {first}}})")
        } else {
            format!(
                "UNWIND range({first}, {}) AS s CREATE (:C {{seq: s}})",
                first + k as i64 - 1
            )
        };
        (text, first)
    }

    /// Record `k` rows acknowledged.
    pub(super) fn acked(&mut self, k: usize, first: i64) {
        self.model.history.extend(first..first + k as i64);
        self.model.next_seq = first + k as i64;
        self.model.bounds.push(self.model.history.len());
        self.vfs.mark(Annotation::new(
            oracle::ACK,
            &[self.model.history.len() as u64],
        ));
    }

    pub(super) fn commit(&mut self, k: usize) -> Result<(), Violation> {
        let due = self.checkpoint_due();
        let (text, first) = self.commit_text(k);
        let len = self.model.history.len() as u64;
        self.vfs
            .mark(Annotation::new(oracle::BEGIN, &[len, len + k as u64]));
        let lo = self.vfs.trace_len();
        self.query(&text).map_err(|e| {
            self.fail(
                Check::StepFailed,
                Source::Run,
                format!("commit failed: {e}"),
            )
        })?;
        self.acked(k, first);
        if due {
            self.settle(lo);
        }
        self.last = Some((lo, self.vfs.trace_len()));
        Ok(())
    }

    /// A checkpoint returned `Ok`: everything acknowledged is published.
    pub(super) fn checkpointed(&mut self) {
        let rows = self.model.history.len();
        self.vfs
            .mark(Annotation::new(oracle::CKPT_OK, &[rows as u64]));
        self.published = rows;
    }

    pub(super) fn checkpoint(&mut self) -> Result<(), Violation> {
        let lo = self.vfs.trace_len();
        self.db().checkpoint().map_err(|e| {
            self.fail(
                Check::StepFailed,
                Source::Run,
                format!("checkpoint failed: {e}"),
            )
        })?;
        self.checkpointed();
        self.last = Some((lo, self.vfs.trace_len()));
        Ok(())
    }

    /// Judge reopened `rows` against `attempted` (the history, plus an
    /// in-doubt tail) and adopt them as the history.
    pub(super) fn adopt(
        &mut self,
        rows: Vec<i64>,
        extra: Option<i64>,
        floor: usize,
        ceiling: usize,
        source: Source,
        at: usize,
    ) -> Result<(), Violation> {
        let mut attempted = self.model.history.clone();
        let mut bounds = self.model.bounds.clone();
        if let Some(seq) = extra {
            attempted.push(seq);
            bounds.push(attempted.len());
        }
        let expect = Expect {
            attempted: &attempted,
            bounds: &bounds,
            floor,
            ceiling,
        };
        if let Err((check, detail)) = oracle::judge(&rows, &expect) {
            return Err(violation(&self.vfs, at, check, source, detail));
        }
        bounds.retain(|b| *b <= rows.len());
        self.model.history = rows;
        self.model.bounds = bounds;
        Ok(())
    }

    /// Drop the handle as a dead process leaves it, then reopen on the same
    /// disk and judge what recovery found.
    pub(super) fn reopen(
        &mut self,
        extra: Option<i64>,
        ceiling: usize,
        source: Source,
    ) -> Result<(), Violation> {
        if let Some(db) = self.db.take() {
            db.leak_without_checkpoint();
        }
        if source == Source::Kill {
            self.record_pre_repair(extra);
        }
        self.vfs.revive();
        let at = self.vfs.trace_len();
        let (db, rows) =
            open_rows(&self.vfs, self.mode).map_err(|e| self.fail(Check::OpenFailed, source, e))?;
        self.db = Some(db);
        let floor = self.model.history.len();
        self.adopt(rows, extra, floor, ceiling, source, at)?;
        self.published = self.published.min(self.model.history.len());
        Ok(())
    }

    pub(super) fn kill_commit(&mut self, after: u8) -> Result<(), Violation> {
        let (text, first) = self.commit_text(1);
        let len = self.model.history.len();
        self.vfs.mark(Annotation::new(
            oracle::BEGIN,
            &[len as u64, len as u64 + 1],
        ));
        let due = self.checkpoint_due();
        let lo = self.vfs.trace_len();
        self.vfs.arm_crash_after(usize::from(after));
        let outcome = self.query(&text);
        let dead = self.vfs.state() == CrashState::Dead;
        self.fired = Some(dead);
        match outcome {
            Ok(()) => {
                self.vfs.revive();
                self.acked(1, first);
                if due {
                    self.settle(lo);
                }
                Ok(())
            }
            Err(_) if dead => {
                self.model.next_seq += 1;
                self.reopen(Some(first), len + 1, Source::Kill)
            }
            Err(e) => Err(self.fail(
                Check::StepFailed,
                Source::Run,
                format!("commit failed: {e}"),
            )),
        }
    }

    /// `after` is exact: the kill lands after that many mutating calls of
    /// this checkpoint, which makes `calls` of them (measured per mode, fewer
    /// when nothing is pending). An `after` past that is a refusal, never
    /// a silently reduced kill point.
    pub(super) fn kill_checkpoint(&mut self, after: u8) -> Result<(), Violation> {
        let b = budgets(self.mode);
        let calls = if self.model.history.len() > self.published {
            b.dirty
        } else {
            b.clean
        };
        assert!(
            calls > 0,
            "the measured checkpoint cost for {:?} is 0 calls, so a kill cannot fire inside it",
            self.mode
        );
        assert!(
            usize::from(after) < calls,
            "KillInCheckpoint {{ after: {after} }} is past the {calls} calls this {:?} checkpoint \
             makes: the declared kill point cannot be the executed one",
            self.mode
        );
        self.vfs.arm_crash_after(usize::from(after));
        let outcome = self.db().checkpoint();
        let dead = self.vfs.state() == CrashState::Dead;
        self.fired = Some(dead);
        assert!(
            dead,
            "KillInCheckpoint {{ after: {after} }} did not fire inside the {calls}-call checkpoint"
        );
        match outcome {
            Ok(()) => {
                self.vfs.revive();
                self.checkpointed();
                Ok(())
            }
            Err(_) if dead => self.reopen(None, self.model.history.len(), Source::Kill),
            Err(e) => Err(self.fail(
                Check::StepFailed,
                Source::Run,
                format!("checkpoint failed: {e}"),
            )),
        }
    }

    pub(super) fn power_cut(&mut self, policy: Policy) -> Result<(), Violation> {
        let trace = self.vfs.trace();
        let at = trace.len();
        if let Some(db) = self.db.take() {
            db.leak_without_checkpoint();
        }
        let floor = oracle::cut_floor(self.mode, &trace, at, self.model.floor_base);
        // A memory disk dies with its process: nothing is left to open.
        let img = match self.mode {
            Mode::Memory => CrashImage::new([]),
            _ => crash_image(&trace, at, &Persistence::PowerLoss, &policy.policy())
                .expect("a recorded trace builds an image"),
        };
        self.pre_repair = Some(PreRepair {
            image: img.clone(),
            attempted: self.model.history.clone(),
            bounds: self.model.bounds.clone(),
        });
        let vfs = CrashVfs::over_image(&img, self.mode.durable()).expect("the image seeds a disk");
        let (db, rows) = match open_rows(&vfs, self.mode) {
            Ok(opened) => opened,
            Err(e) => {
                return Err(Violation {
                    check: Check::OpenFailed,
                    source: Source::Cut,
                    detail: e,
                    excerpt: oracle::excerpt(&trace, at),
                })
            }
        };
        let ceiling = self.model.history.len();
        let judged = self.adopt_in(&trace, rows.clone(), floor, ceiling, Source::Cut, at);
        judged?;
        self.model.floor_base = rows.len();
        self.published = oracle::checkpointed_seq(&trace, at).min(rows.len());
        self.vfs = vfs;
        self.db = Some(db);
        self.last = None;
        Ok(())
    }

    /// [`Sut::adopt`] against a trace that is not the live disk's.
    pub(super) fn adopt_in(
        &mut self,
        trace: &[VfsEvent],
        rows: Vec<i64>,
        floor: usize,
        ceiling: usize,
        source: Source,
        at: usize,
    ) -> Result<(), Violation> {
        let attempted = self.model.history.clone();
        let expect = Expect {
            attempted: &attempted,
            bounds: &self.model.bounds,
            floor,
            ceiling,
        };
        if let Err((check, detail)) = oracle::judge(&rows, &expect) {
            return Err(Violation {
                check,
                source,
                detail,
                excerpt: oracle::excerpt(trace, at),
            });
        }
        self.model.bounds.retain(|b| *b <= rows.len());
        self.model.history = rows;
        Ok(())
    }

    pub(super) fn step(&mut self, step: Step) -> Result<(), Violation> {
        self.fired = None;
        if !step.keeps_last_window() {
            self.last = None;
        }
        match step {
            Step::Commit => self.commit(1),
            Step::CommitBatch(k) => self.commit(usize::from(k)),
            Step::Checkpoint => self.checkpoint(),
            Step::Restart => {
                let len = self.model.history.len();
                self.reopen(None, len, Source::Restart)
            }
            Step::PowerCut { policy } => self.power_cut(policy),
            Step::KillInCommit { after } => self.kill_commit(after),
            Step::KillInCheckpoint { after } => self.kill_checkpoint(after),
            Step::KillInOpen { after } => self.kill_in_open(after),
        }
    }

    /// The end-of-run checks: the `Full` ack audit, then every crash point
    /// inside the last commit or checkpoint under both policies.
    pub(super) fn finish(&mut self) -> Result<(), Violation> {
        let trace = self.vfs.trace();
        let audited = match self.mode {
            Mode::Full => oracle::audit_acks(&trace),
            // The relaxed modes acknowledge before a barrier by design; a
            // memory disk has none to audit.
            Mode::EverySecond | Mode::Snapshot | Mode::Memory => Ok(()),
        };
        audited.map_err(|detail| {
            violation(
                &self.vfs,
                trace.len(),
                Check::AckBeforeBarrier,
                Source::Run,
                detail,
            )
        })?;
        let Some((lo, hi)) = self.last.filter(|_| self.mode.durable()) else {
            return Ok(());
        };
        let deep = self.deep;
        let mut seen = HashSet::new();
        for at in crash_points(&trace).filter(|at| *at > lo && *at <= hi) {
            for policy in Policy::BOTH {
                let choices = if deep {
                    persistence_choices(&trace, at, &PersistenceBound::default(), &policy.policy())
                        .expect("choices of a recorded trace")
                } else {
                    vec![Persistence::PowerLoss]
                };
                for choice in choices {
                    self.cut_at(&trace, at, policy, &choice, &mut seen)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn cut_at(
        &self,
        trace: &[VfsEvent],
        at: usize,
        policy: Policy,
        choice: &Persistence,
        seen: &mut HashSet<u64>,
    ) -> Result<(), Violation> {
        let floor = oracle::cut_floor(self.mode, trace, at, self.model.floor_base);
        let ceiling = self.model.history.len();
        let img = crash_image(trace, at, choice, &policy.policy())
            .expect("a recorded trace builds an image");
        if !seen.insert(fingerprint(&img, (floor, ceiling))) {
            return Ok(());
        }
        let found = |check, detail| Violation {
            check,
            source: Source::LastStep,
            detail: format!("{choice:?} under {policy:?}: {detail}"),
            excerpt: oracle::excerpt(trace, at),
        };
        let vfs = CrashVfs::over_image(&img, self.mode.durable()).expect("the image seeds a disk");
        let (db, rows) = open_rows(&vfs, self.mode).map_err(|e| found(Check::OpenFailed, e))?;
        db.leak_without_checkpoint();
        let expect = Expect {
            attempted: &self.model.history,
            bounds: &self.model.bounds,
            floor,
            ceiling,
        };
        oracle::judge(&rows, &expect).map_err(|(check, detail)| found(check, detail))
    }
}
