//! The defects this model has found and not yet seen fixed, by strict
//! signature (ADR-0985 decision 6): the check that failed, where the judged
//! state came from, the modes it appears in, and the steps without which the
//! sequence cannot cause it. The list may only shrink: a finding no entry
//! explains fails the run, and an entry whose witnesses stop reproducing
//! fails too. This is a second copy of the storage crash model's list shape
//! on purpose: that crate's explainer is bound to its own model.

use super::oracle::{Check, Source, Violation};
use super::{Mode, Policy, Step};

/// One confirmed defect awaiting its tracking record.
pub struct DbExpectedFailure {
    /// The tracking record.
    pub ticket: &'static str,
    pub summary: &'static str,
    /// The modes the defect shows in.
    pub modes: &'static [Mode],
    /// The check it fails, and where the judged state came from.
    pub check: Check,
    pub sources: &'static [Source],
    /// The one power-cut route the defect also shows through, matched by its
    /// typed outcome; `None` when the defect has no such route. A `Cut`
    /// finding is never explained by `sources`.
    pub cut: Option<CutRoute>,
    /// Whether the sequence holds the steps the defect needs.
    pub enabled_by: fn(&[Step]) -> bool,
    /// The shortest sequences found that show it; each must keep doing so.
    pub witnesses: &'static [(Mode, &'static [Step])],
    /// Modes whose witness is `[Commit, KillInCheckpoint, Commit]` with the
    /// kill landing right after the checkpoint's first manifest rename. The
    /// call count of that point depends on the snapshot codec the build has,
    /// so it is read from a measured checkpoint, never written as a literal.
    pub rename_witnesses: &'static [Mode],
    /// Whether the defect lives in the Parquet snapshot codec's multi-file
    /// publication (parts, then the manifest). A build without the codec
    /// publishes one `graph.json` by atomic rename and must NOT show it:
    /// the witness is then asserted clean, so neither build skips the check.
    pub parquet_only: bool,
}

/// A defect's power-cut route: the open after a cut fails with this error in
/// these modes, and nothing else cut-shaped is excused.
pub struct CutRoute {
    /// The error text the failed open carries.
    pub detail: &'static str,
    /// Whether the sequence holds the steps the route needs: a killed
    /// checkpoint, then the power cut (no write need follow it).
    pub enabled_by: fn(&[Step]) -> bool,
    /// One deterministic sequence per mode that shows it; each must keep
    /// failing, and a mode with no witness is not excused.
    pub witnesses: &'static [(Mode, &'static [Step])],
}

impl CutRoute {
    /// Whether an open failing with `detail` after a power cut in `mode` is
    /// this route.
    fn explains(&self, mode: Mode, detail: &str) -> bool {
        self.witnesses.iter().any(|(m, _)| *m == mode) && detail.contains(self.detail)
    }
}

impl DbExpectedFailure {
    /// Every witness of this defect: the literal step tables and the ones
    /// derived from the measured manifest-rename call count.
    fn all_witnesses(&self) -> Vec<(Mode, Vec<Step>)> {
        let derived = self.rename_witnesses.iter().map(|mode| {
            let after = super::first_manifest_rename_calls(*mode);
            (
                *mode,
                vec![Step::Commit, Step::KillInCheckpoint { after }, Step::Commit],
            )
        });
        let literal = self
            .witnesses
            .iter()
            .map(|(mode, steps)| (*mode, steps.to_vec()));
        literal.chain(derived).collect()
    }

    /// Whether this defect applies to the build's snapshot codec: a
    /// Parquet-only defect cannot show without the codec.
    fn applicable(&self) -> bool {
        !self.parquet_only || cfg!(feature = "parquet")
    }

    /// Whether `violation`, found by `steps` in `mode`, is this defect.
    pub fn explains(&self, mode: Mode, steps: &[Step], violation: &Violation) -> bool {
        self.modes.contains(&mode)
            && self.applicable()
            && self.check == violation.check
            && match violation.source {
                Source::Cut => self.cut.as_ref().is_some_and(|route| {
                    route.explains(mode, &violation.detail) && (route.enabled_by)(steps)
                }),
                source => self.sources.contains(&source) && (self.enabled_by)(steps),
            }
    }
}

fn is_write(step: &Step) -> bool {
    matches!(step, Step::Commit | Step::CommitBatch(_) | Step::Checkpoint)
}

/// Whether a step satisfying `first` is followed by a commit or a checkpoint.
fn then_writes(steps: &[Step], first: fn(&Step) -> bool) -> bool {
    steps
        .iter()
        .position(first)
        .is_some_and(|at| steps[at + 1..].iter().any(is_write))
}

/// Whether a killed checkpoint is followed by a power cut.
fn killed_checkpoint_then_cut(steps: &[Step]) -> bool {
    steps.iter().position(checkpoint_kill).is_some_and(|at| {
        steps[at + 1..]
            .iter()
            .any(|s| matches!(s, Step::PowerCut { .. }))
    })
}

fn checkpoint_kill(step: &Step) -> bool {
    matches!(step, Step::KillInCheckpoint { .. })
}

fn kill(step: &Step) -> bool {
    matches!(
        step,
        Step::KillInCommit { .. } | Step::KillInCheckpoint { .. }
    )
}

/// The engine's error text of the REL8-4151 cut route: a manifest the open
/// cannot find beside a snapshot object it names.
const CUT_DETAIL: &str = "manifest.json is missing but snapshot object";

/// The confirmed defects. The list may only shrink.
pub const DB_EXPECTED_FAILURES: [DbExpectedFailure; 2] = [
    DbExpectedFailure {
        ticket: "REL8-4150",
        summary: "a store on a non-durable VFS recycles the WAL segment a recovery left closed without a dump, \
                  so the next commit after a killed commit or checkpoint loses an acknowledged row on a plain reopen",
        modes: &[Mode::Memory],
        check: Check::NotPrefix,
        sources: &[Source::Restart, Source::Kill, Source::LastStep],
        cut: None,
        enabled_by: |steps| then_writes(steps, kill),
        witnesses: &[
            (
                Mode::Memory,
                &[
                    Step::Commit,
                    Step::KillInCommit { after: 1 },
                    Step::Commit,
                    Step::Restart,
                ],
            ),
            (
                Mode::Memory,
                &[
                    Step::Commit,
                    Step::KillInCheckpoint { after: 1 },
                    Step::Commit,
                    Step::Restart,
                ],
            ),
        ],
        rename_witnesses: &[],
        parquet_only: false,
    },
    DbExpectedFailure {
        ticket: "REL8-4151",
        summary: "a checkpoint killed between its manifest rename and the directory sync leaves a rename the next \
                  process treats as durable: the following checkpoint publishes parts before the manifest entry is \
                  durable, so a power cut that keeps the part but not the rename leaves a store that refuses to open",
        modes: &[Mode::Full, Mode::EverySecond, Mode::Snapshot],
        check: Check::OpenFailed,
        sources: &[Source::LastStep],
        // The same open error, reached through a power cut right after a
        // second killed checkpoint (REL8-4151): one deterministic witness per disk mode where it reproduces.
        cut: Some(CutRoute {
            detail: CUT_DETAIL,
            enabled_by: |steps| killed_checkpoint_then_cut(steps),
            witnesses: &[
                (
                    Mode::Full,
                    &[
                        Step::Commit,
                        Step::KillInCheckpoint { after: 1 },
                        Step::KillInCheckpoint { after: 4 },
                        Step::KillInCheckpoint { after: 4 },
                        Step::PowerCut {
                            policy: Policy::Strict,
                        },
                    ],
                ),
                (
                    Mode::EverySecond,
                    &[
                        Step::Commit,
                        Step::KillInCommit { after: 1 },
                        Step::KillInCheckpoint { after: 4 },
                        Step::KillInCheckpoint { after: 4 },
                        Step::PowerCut {
                            policy: Policy::Strict,
                        },
                    ],
                ),
                (
                    Mode::Snapshot,
                    &[
                        Step::KillInCheckpoint { after: 4 },
                        Step::Commit,
                        Step::KillInCheckpoint { after: 5 },
                        Step::PowerCut {
                            policy: Policy::Kill,
                        },
                    ],
                ),
            ],
        }),
        enabled_by: |steps| then_writes(steps, checkpoint_kill),
        witnesses: &[],
        rename_witnesses: &[Mode::Snapshot, Mode::Full],
        parquet_only: true,
    },
];

/// The retired reopen-barrier defect (REL8-3886): the two witnesses that
/// showed it — a killed commit or a relaxed-mode restart followed by a
/// checkpoint and a commit — recover the whole prefix now that a reopen
/// adopts the segment unsynced and a barrier covers every earlier unsynced
/// segment first.
#[test]
fn the_retired_reopen_barrier_witnesses_run_clean() {
    for (mode, steps) in [
        (
            Mode::Full,
            &[
                Step::KillInCommit { after: 3 },
                Step::KillInCheckpoint { after: 2 },
                Step::Commit,
            ][..],
        ),
        (
            Mode::EverySecond,
            &[
                Step::Commit,
                Step::Restart,
                Step::KillInCheckpoint { after: 2 },
                Step::Commit,
            ][..],
        ),
    ] {
        if let Err(violation) = super::run_deep(mode, steps) {
            panic!("{mode:?} {}: {}", super::literal(steps), violation.detail);
        }
    }
}

/// The cut route of each listed defect still fails on its deterministic
/// witness; when it stops, the engine is fixed and the permission goes.
#[test]
fn the_cut_routes_still_reproduce() {
    for entry in &DB_EXPECTED_FAILURES {
        let Some(route) = &entry.cut else { continue };
        for (mode, steps) in route.witnesses {
            if !entry.applicable() {
                // A build without the codec publishes one `graph.json` by
                // atomic rename and must not show the route.
                let found = super::run_deep(*mode, steps).err().map(|v| v.detail);
                assert_eq!(
                    found,
                    None,
                    "{} shows via Cut without its codec on {mode:?} {}",
                    entry.ticket,
                    super::literal(steps)
                );
                continue;
            }
            let shown = super::run_deep(*mode, steps)
                .err()
                .is_some_and(|violation| entry.explains(*mode, steps, &violation));
            assert!(
                shown,
                "{} no longer reproduces via Cut on {mode:?} {}: remove this permission and this control ({})",
                entry.ticket,
                super::literal(steps),
                entry.summary
            );
        }
    }
}

/// Each listed defect still reproduces on its witnesses; a fix retires its
/// entry.
#[test]
fn the_listed_db_defects_still_reproduce() {
    for entry in &DB_EXPECTED_FAILURES {
        for (mode, steps) in entry.all_witnesses() {
            let steps = &steps[..];
            let found = super::run_deep(mode, steps).err();
            if !entry.applicable() {
                assert!(
                    found.is_none(),
                    "{} is a Parquet-codec defect but shows without the codec on {mode:?} {}: {:?}",
                    entry.ticket,
                    super::literal(steps),
                    found.map(|v| v.detail)
                );
                continue;
            }
            let shown = found.is_some_and(|violation| entry.explains(mode, steps, &violation));
            assert!(
                shown,
                "defect no longer reproduces on {mode:?} {}: remove {} from DB_EXPECTED_FAILURES ({})",
                super::literal(steps),
                entry.ticket,
                entry.summary
            );
        }
    }
}

/// The REL8-4151 cut route is matched by its typed outcome and nothing wider:
/// the check, the source, the disk mode and the error text must all agree.
#[cfg(test)]
mod cut_route_tests {
    use super::*;

    const ROUTE_TEXT: &str =
        "manifest.json is missing but snapshot object `nodes/part-0.parquet` exists";

    fn finding(check: Check, source: Source, detail: &str) -> Violation {
        Violation {
            check,
            source,
            detail: detail.to_string(),
            excerpt: String::new(),
        }
    }

    fn entry() -> &'static DbExpectedFailure {
        DB_EXPECTED_FAILURES
            .iter()
            .find(|e| e.ticket == "REL8-4151")
            .expect("the entry is listed")
    }

    fn witness() -> &'static [Step] {
        entry().cut.as_ref().expect("a cut route").witnesses[0].1
    }

    fn pinned_modes() -> Vec<Mode> {
        let route = entry().cut.as_ref().expect("a cut route");
        route.witnesses.iter().map(|(mode, _)| *mode).collect()
    }

    #[test]
    fn the_pinned_cut_outcome_is_explained() {
        assert_eq!(pinned_modes().len(), 3, "full, everysecond and snapshot");
        let found = finding(Check::OpenFailed, Source::Cut, ROUTE_TEXT);
        for mode in pinned_modes() {
            assert_eq!(
                entry().explains(mode, witness(), &found),
                entry().applicable(),
                "{mode:?}"
            );
        }
    }

    #[test]
    fn a_cut_with_no_killed_checkpoint_before_it_stays_red() {
        let found = finding(Check::OpenFailed, Source::Cut, ROUTE_TEXT);
        let steps = [
            Step::Commit,
            Step::PowerCut {
                policy: Policy::Kill,
            },
        ];
        assert!(!entry().explains(Mode::Snapshot, &steps, &found));
    }

    #[test]
    fn a_cut_after_two_killed_checkpoints_with_no_write_between_is_explained() {
        let found = finding(Check::OpenFailed, Source::Cut, ROUTE_TEXT);
        let steps = [
            Step::Commit,
            Step::KillInCheckpoint { after: 6 },
            Step::KillInOpen { after: 0 },
            Step::KillInCheckpoint { after: 4 },
            Step::PowerCut {
                policy: Policy::Strict,
            },
        ];
        assert_eq!(
            entry().explains(Mode::Snapshot, &steps, &found),
            entry().applicable()
        );
    }

    #[test]
    fn another_open_error_text_stays_red() {
        let found = finding(Check::OpenFailed, Source::Cut, "the WAL is torn at lsn 4");
        assert!(!entry().explains(Mode::Snapshot, witness(), &found));
    }

    #[test]
    fn the_memory_disk_stays_red() {
        let found = finding(Check::OpenFailed, Source::Cut, ROUTE_TEXT);
        assert!(!entry().explains(Mode::Memory, witness(), &found));
    }

    #[test]
    fn another_check_or_source_stays_red() {
        let text = ROUTE_TEXT;
        assert!(!entry().explains(
            Mode::Snapshot,
            witness(),
            &finding(Check::NotPrefix, Source::Cut, text)
        ));
        assert!(!entry().explains(
            Mode::Snapshot,
            witness(),
            &finding(Check::OpenFailed, Source::Restart, text)
        ));
    }

    #[test]
    fn a_defect_without_a_cut_route_excuses_no_cut_finding() {
        let other = DB_EXPECTED_FAILURES
            .iter()
            .find(|e| e.cut.is_none())
            .expect("an entry without a cut route");
        let found = finding(Check::OpenFailed, Source::Cut, ROUTE_TEXT);
        assert!(!other.explains(Mode::Snapshot, witness(), &found));
    }
}
