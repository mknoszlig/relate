//! The two known engine defects of the recovery open that a kill inside the
//! `Database` open can reach, pinned narrowly (ADR-1011), as the storage
//! crate's `open_pins` pins them on the bare WAL. This is a second copy of
//! that module's decisions on purpose: its helpers sit in another crate's
//! test tree and are bound to the WAL's canonical state, while this model
//! reads the WAL directory's listing and the rows.
//!
//! # Pinned engine defects
//!
//! These are known engine defects; this gate passing is not a clean bill for
//! the open. Rows are always held strictly equal to a clean open's: a pin
//! permits a difference in the WAL directory only.
//!
//! - **Layout shortfall** (ticket: REL8-4373): a kill after the tail trim and
//!   before the fresh active segment exists leaves one segment where a clean
//!   open gives two. Permitted only when the kill fired inside the open and
//!   the segment count is short by exactly one ([`decide_layout`]).
//! - **Temporary-file litter** (ticket: REL8-4374): a kill at an early open
//!   budget leaves `<segment>.log.tmp-<hash>` beside the segment, which no
//!   later open removes. Permitted only after a fired kill inside the open,
//!   only for a name `<segment>.log.tmp-*` whose segment a clean open also
//!   lists, and at most one per segment ([`decide_litter`]); any other name a
//!   clean open does not list is red.
//!
//! - **Uncertain-outcome refusal** (ticket: REL8-4382): after a chain of
//!   three killed commits a commit is refused with `uncertain WAL outcome
//!   after safe LSN .. ; close and reopen` in `everysecond` and `snapshot`
//!   (never in `full`); a reopen clears it with every acknowledged row kept.
//!   Permitted only where the measuring helper drops a scenario that hit it,
//!   only that exact step failure, only in those three modes
//!   ([`decide_refusal`]); a sampled sequence that reaches it stays red.
//!
//! The controls named `..._pins_...` go red with "no longer reproduces" when
//! the engine stops showing the defect, so each permission is removed with its
//! fix.

use relate_test_support::crash_vfs::RefusedCall;

use super::oracle::Check;
use super::Mode;

/// How the segment count of the open after a kill compares with a clean open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LayoutVerdict {
    Same,
    /// One segment short, after a fired kill: the pinned defect.
    PinnedShortfall,
}

impl LayoutVerdict {
    pub(super) fn is_pinned(self) -> bool {
        self == Self::PinnedShortfall
    }
}

/// Whether the open after a kill left files a clean open does not list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LitterVerdict {
    Clean,
    /// The pinned defect: `files` temporary files, one per repaired segment.
    PinnedTmp {
        files: usize,
    },
}

impl LitterVerdict {
    pub(super) fn is_pinned(self) -> bool {
        matches!(self, Self::PinnedTmp { .. })
    }
}

/// Both verdicts of one killed open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OpenVerdict {
    pub(super) layout: LayoutVerdict,
    pub(super) litter: LitterVerdict,
}

/// The pinned defects; each owns the "engine fixed" decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OpenPin {
    Layout,
    Litter,
    /// The refused commit after three killed ones ([`decide_refusal`]).
    Refusal,
}

impl OpenPin {
    /// `Err` when a control's sequence no longer drove the defect (`hits` is
    /// the permitted-and-counted occurrences): the engine is fixed, so the
    /// permission goes.
    pub(super) fn still_reproduces(self, hits: usize) -> Result<(), String> {
        if hits > 0 {
            return Ok(());
        }
        let (name, ticket, cue) = match self {
            Self::Layout => (
                "layout shortfall",
                "REL8-4373",
                "decide_layout and the shortfall arm",
            ),
            Self::Litter => ("temporary-file litter", "REL8-4374", "decide_litter"),
            Self::Refusal => (
                "uncertain-outcome refusal",
                "REL8-4382",
                "decide_refusal and the measuring helper's use of it",
            ),
        };
        Err(format!(
            "the pinned {name} no longer reproduces: the engine defect is fixed, remove this permission ({ticket}): delete {cue} in open_kill_pins.rs and its control"
        ))
    }
}

/// The segment files of a WAL directory listing (temporary files excluded).
fn segments(listing: &[String]) -> usize {
    listing.iter().filter(|name| name.ends_with(".log")).count()
}

/// The open after a kill may differ in its segment count from a clean open
/// only by the pinned shortfall.
pub(super) fn decide_layout(
    fired: bool,
    after: &[String],
    clean: &[String],
) -> Result<LayoutVerdict, String> {
    let (have, want) = (segments(after), segments(clean));
    if have == want {
        return Ok(LayoutVerdict::Same);
    }
    if fired && have + 1 == want {
        return Ok(LayoutVerdict::PinnedShortfall);
    }
    Err(format!(
        "the open after a kill inside the open lists {have} wal segments, a clean open lists {want} (kill fired: {fired}): only a kill that fired inside the open, with a count short by exactly one, is the pinned layout defect (REL8-4373); engine defect, file it with this sequence"
    ))
}

/// The segment a temporary name `<segment>.log.tmp-<rest>` repairs, if it is
/// one.
fn tmp_segment(name: &str) -> Option<String> {
    let (stem, rest) = name.split_once(".log.tmp-")?;
    (!stem.is_empty() && !rest.is_empty()).then(|| format!("{stem}.log"))
}

/// A name the open after a kill lists and a clean open does not must be the
/// pinned litter: a `<segment>.log.tmp-*` file beside a segment a clean open
/// lists, left by a kill that fired inside the open, at most one per segment.
pub(super) fn decide_litter(
    fired: bool,
    after: &[String],
    clean: &[String],
) -> Result<LitterVerdict, String> {
    let extra: Vec<&String> = after.iter().filter(|name| !clean.contains(name)).collect();
    if extra.is_empty() {
        return Ok(LitterVerdict::Clean);
    }
    if !fired {
        return Err(format!(
            "the open lists {extra:?} that a clean open does not, though no kill fired inside it: litter without a kill is never the pinned defect (REL8-4374); engine defect, file it with this sequence"
        ));
    }
    let mut repaired: Vec<String> = Vec::new();
    for name in &extra {
        let Some(segment) = tmp_segment(name).filter(|segment| clean.contains(segment)) else {
            return Err(format!(
                "the open after a kill lists {name:?}, which a clean open does not and which is no `<segment>.log.tmp-*` file beside a segment a clean open lists: only that litter is the pinned defect (REL8-4374); engine defect, file it with this sequence"
            ));
        };
        if repaired.contains(&segment) {
            return Err(format!(
                "the open after a kill left a second temporary file for {segment}: the pinned litter (REL8-4374) is at most one per repaired segment; engine defect, file it with this sequence"
            ));
        }
        repaired.push(segment);
    }
    Ok(LitterVerdict::PinnedTmp {
        files: repaired.len(),
    })
}

/// Both judgments of one killed open's WAL directory.
pub(super) fn decide_open(
    fired: bool,
    after: &[String],
    clean: &[String],
) -> Result<OpenVerdict, String> {
    Ok(OpenVerdict {
        layout: decide_layout(fired, after, clean)?,
        litter: decide_litter(fired, after, clean)?,
    })
}

/// The exact refusal of the pinned defect: the text before the two LSNs and
/// the remedy the engine names after them.
const REFUSAL_PREFIX: &str = "commit failed: storage error: uncertain WAL outcome after safe LSN ";
const REFUSAL_SUFFIX: &str = "; close and reopen";

/// Whether a failed step is the pinned refusal (ticket: REL8-4382): a commit
/// step failure ([`Check::StepFailed`]) with exactly that text, in `everysecond`,
/// `snapshot` or on the memory disk. `Ok` only for it; every other failed step,
/// the same text in `full`, or another check, is a finding.
pub(super) fn decide_refusal(mode: Mode, check: Check, detail: &str) -> Result<(), String> {
    let pinned_mode = matches!(mode, Mode::EverySecond | Mode::Snapshot | Mode::Memory);
    let exact = detail.starts_with(REFUSAL_PREFIX) && detail.ends_with(REFUSAL_SUFFIX);
    if check == Check::StepFailed && pinned_mode && exact {
        return Ok(());
    }
    Err(format!(
        "{mode:?}: a failed step ({check:?}) is not the pinned uncertain-outcome refusal, which is only a commit failing with `{REFUSAL_PREFIX}..{REFUSAL_SUFFIX}` in everysecond, snapshot or memory (REL8-4382): {detail}; engine defect, file it with this sequence"
    ))
}

/// How the open under a kill ended, judged by [`decide_open_outcome`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OpenOutcome {
    /// The open succeeded and the process lived, or the open failed because
    /// the process died.
    Consistent,
    /// The open succeeded although the process died: the call the kill hit
    /// was the best-effort removal of a leftover temporary file or of an obsolete
    /// snapshot part, whose failure the open does not report.
    SwallowedCleanup,
}

/// Exactly 32 lowercase hexadecimal characters: the token the engine appends
/// to a temporary name and puts in a snapshot part's generation.
fn is_lower_hex_32(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A temporary file the engine's atomic write leaves: the FINAL path
/// component is `<non-empty stem>.tmp-<32 lowercase hex>`, nothing looser (a
/// `.tmp-` in a directory component, or a near-miss suffix, is no temporary).
/// A WAL segment's temporary is not one: it is the pinned litter defect, which
/// has its own decision (`decide_litter`).
fn is_engine_temp(path: &str) -> bool {
    if path.starts_with("wal/") {
        return false;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once(".tmp-")
        .is_some_and(|(stem, hex)| !stem.is_empty() && is_lower_hex_32(hex))
}

/// A canonical snapshot id: decimal digits, no leading zero.
fn is_canonical_id(text: &str) -> bool {
    !text.is_empty()
        && (text.len() == 1 || !text.starts_with('0'))
        && text.bytes().all(|b| b.is_ascii_digit())
}

/// A snapshot node part: `nodes/<lo>-<hi>[-<32 hex generation>].parquet`
/// directly in that directory, with canonical ids and `hi > lo`.
fn is_node_part(path: &str) -> bool {
    let Some(file) = path.strip_prefix("nodes/") else {
        return false;
    };
    let Some(stem) = file.strip_suffix(".parquet") else {
        return false;
    };
    let mut fields = stem.split('-');
    let (Some(lo), Some(hi)) = (fields.next(), fields.next()) else {
        return false;
    };
    let ids = is_canonical_id(lo)
        && is_canonical_id(hi)
        && matches!((lo.parse::<i64>(), hi.parse::<i64>()), (Ok(l), Ok(h)) if h > l);
    let generation = fields.next().is_none_or(is_lower_hex_32);
    ids && generation && fields.next().is_none()
}

/// The names whose removal the open does not report: an engine temporary
/// file, or a part directly under `nodes/`, the one snapshot directory a
/// swallowed removal was seen in (`relationships/` and `ontology/` parts are
/// never permitted: none was seen).
fn is_best_effort_cleanup(path: &str) -> bool {
    is_engine_temp(path) || is_node_part(path)
}

/// An open that fails exactly when the process died is the rule. The one
/// exception is an open whose killed call (the mutating call the kill hit,
/// which the disk never served, so it is not the trace's last event) is a
/// removal of `*.tmp-*` leftovers or of obsolete snapshot parts (`nodes/`
/// `*.parquet`) only: that cleanup is best effort, so the open returns `Ok`
/// over a dead process (the second open and its comparison with a clean open
/// still judge what the disk holds). Any other success over a dead process,
/// an open failing on its own, or a killed call that is not such a removal
/// (another operation, or a removal of any other name), is a finding.
pub(super) fn decide_open_outcome(
    attempt_ok: bool,
    died: bool,
    killed_call: Option<&RefusedCall>,
) -> Result<OpenOutcome, String> {
    match (attempt_ok, died) {
        (true, false) | (false, true) => Ok(OpenOutcome::Consistent),
        (true, true) => match killed_call {
            Some(RefusedCall::Remove { paths })
                if !paths.is_empty() && paths.iter().all(|p| is_best_effort_cleanup(p)) =>
            {
                Ok(OpenOutcome::SwallowedCleanup)
            }
            _ => Err(format!(
                "the open reported success while the process died, and the call the kill hit was not a removal of temporary files or obsolete snapshot parts only (killed call: {killed_call:?}): only a swallowed best-effort removal of `*.tmp-*` leftovers or snapshot `nodes/` `*.parquet` parts is permitted"
            )),
        },
        (false, false) => Err("the open failed on its own, with no kill fired inside it".to_string()),
    }
}
