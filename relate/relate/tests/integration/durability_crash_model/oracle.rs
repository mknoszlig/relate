//! What a recovered store may hold, derived from the trace alone.
//!
//! The driver marks the trace around every commit (`begin`, `ack`) and after
//! every completed checkpoint (`ckpt_ok`). The floors here are read from those
//! marks and from the `Barrier` and `FileSync` events the engine itself
//! issued: the oracle never runs recovery to learn what recovery should do.
//! A floor derived from observed barriers cannot catch a barrier that never
//! ran (the floor just drops), which is what the liveness test is for.

use std::hash::{Hash, Hasher};

use relate::{Database, Value};
use relate_test_support::crash_vfs::{Annotation, CrashImage, VfsEvent};

use super::Mode;

/// Marker tags the driver writes into the trace.
pub const BEGIN: &str = "begin";
pub const ACK: &str = "ack";
pub const CKPT_OK: &str = "ckpt_ok";

/// The check a violation failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Check {
    /// The recovered rows are not a prefix of the attempted commit order
    /// (a hole, a phantom, or a reordering).
    NotPrefix,
    /// A batch commit survived in part.
    SplitBatch,
    /// Fewer commits survived than the mode promises.
    BelowFloor,
    /// More commits survived than were ever attempted.
    AboveCeiling,
    /// The recovery open (or the read after it) failed.
    OpenFailed,
    /// A commit or checkpoint failed without a kill to cause it.
    StepFailed,
    /// Full mode acknowledged a commit before its last WAL write was barriered.
    AckBeforeBarrier,
    /// The open after a kill inside the open differs from a clean open of
    /// the same disk (rows, or WAL files outside the pinned defects).
    KilledOpenDiffers,
}

/// Where the checked state came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Restart,
    Kill,
    Cut,
    LastStep,
    Run,
    /// The open after a kill inside the recovery open.
    KilledOpen,
}

/// One finding: the check, where it was seen, and what to read next.
#[derive(Clone, Debug)]
pub struct Violation {
    pub check: Check,
    pub source: Source,
    pub detail: String,
    pub excerpt: String,
}

/// A commit's window in the trace: the indexes of its `begin` and `ack` marks
/// and the number of rows the store held once it was acknowledged.
#[derive(Clone, Copy, Debug)]
pub struct Window {
    pub begin: usize,
    pub ack: usize,
    pub count: usize,
}

fn field(mark: &Annotation, index: usize) -> usize {
    usize::try_from(mark.fields[index]).expect("a mark field fits usize")
}

/// The acknowledged commits whose `ack` mark precedes trace position `at`.
/// A `begin` with no `ack` (a killed commit) is overwritten by the next one.
pub fn windows(trace: &[VfsEvent], at: usize) -> Vec<Window> {
    let mut open = None;
    let mut out = Vec::new();
    for (index, event) in trace[..at.min(trace.len())].iter().enumerate() {
        match event {
            VfsEvent::Mark(m) if m.tag == BEGIN => open = Some(index),
            VfsEvent::Mark(m) if m.tag == ACK => {
                if let Some(begin) = open.take() {
                    out.push(Window {
                        begin,
                        ack: index,
                        count: field(m, 0),
                    });
                }
            }
            _ => {}
        }
    }
    out
}

fn is_wal(path: &str) -> bool {
    path.starts_with(&super::wal_prefix())
}

/// Whether the write at `index` is a segment's magic header: a write lying
/// wholly inside `[0, MAGIC.len())` and the first write to the segment since
/// its latest `Create`. The rotation (possibly detached) writes it when it
/// creates the segment; it is never a commit's frame, so it needs no barrier
/// of its own. A frame at offset 0 of a segment, a write that reaches past the
/// header, or a later write to the same file is not a header.
fn is_segment_header(trace: &[VfsEvent], index: usize, path: &str, off: u64, len: usize) -> bool {
    let magic = relate_storage::MAGIC.len() as u64;
    if off.saturating_add(len as u64) > magic {
        return false;
    }
    for event in trace[..index].iter().rev() {
        match event {
            VfsEvent::Create { path: p } if p == path => return true,
            VfsEvent::Write { path: p, .. } if p == path => return false,
            _ => {}
        }
    }
    false
}

/// The index of the last write to each WAL file inside `trace[from..to]`,
/// segment headers aside.
fn last_wal_writes(trace: &[VfsEvent], from: usize, to: usize) -> Vec<(&str, usize)> {
    let mut last: Vec<(&str, usize)> = Vec::new();
    for (index, event) in trace[from..to].iter().enumerate() {
        if let VfsEvent::Write { path, off, data } = event {
            if is_wal(path) && !is_segment_header(trace, from + index, path, *off, data.len()) {
                match last.iter_mut().find(|(p, _)| *p == path.as_str()) {
                    Some(entry) => entry.1 = from + index,
                    None => last.push((path.as_str(), from + index)),
                }
            }
        }
    }
    last
}

/// Whether a barrier or file sync on `path` lies in `trace[after + 1..until]`.
fn barriered(trace: &[VfsEvent], path: &str, after: usize, until: usize) -> bool {
    trace[after + 1..until].iter().any(
        |event| matches!(event, VfsEvent::FileSync { path: p } | VfsEvent::Barrier { path: p } if p == path),
    )
}

/// The most rows a barrier completed before `at` covers: a commit counts when
/// every WAL file its window wrote is barriered after that file's last write.
pub fn barriered_seq(trace: &[VfsEvent], at: usize) -> usize {
    windows(trace, at)
        .into_iter()
        .filter(|w| {
            let writes = last_wal_writes(trace, w.begin, w.ack);
            !writes.is_empty()
                && writes
                    .iter()
                    .all(|(path, last)| barriered(trace, path, *last, at))
        })
        .map(|w| w.count)
        .max()
        .unwrap_or(0)
}

/// The rows the latest completed checkpoint before `at` made durable.
pub fn checkpointed_seq(trace: &[VfsEvent], at: usize) -> usize {
    trace[..at.min(trace.len())]
        .iter()
        .filter_map(|event| match event {
            VfsEvent::Mark(m) if m.tag == CKPT_OK => Some(field(m, 0)),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

/// How many rows a power cut after `at` events must leave, by mode. `base` is
/// the rows the current disk was seeded with (a cut image is seeded synced).
pub fn cut_floor(mode: Mode, trace: &[VfsEvent], at: usize, base: usize) -> usize {
    let promised = match mode {
        Mode::Memory => return 0,
        Mode::Full => windows(trace, at)
            .iter()
            .map(|w| w.count)
            .max()
            .unwrap_or(0),
        Mode::EverySecond => barriered_seq(trace, at),
        Mode::Snapshot => 0,
    };
    promised.max(checkpointed_seq(trace, at)).max(base)
}

/// Full mode's audit: each acknowledged commit's last write to every WAL file
/// is barriered before its `ack` mark.
pub fn audit_acks(trace: &[VfsEvent]) -> Result<(), String> {
    for w in windows(trace, trace.len()) {
        for (path, last) in last_wal_writes(trace, w.begin, w.ack) {
            if !barriered(trace, path, last, w.ack) {
                return Err(format!(
                    "the commit acknowledged at trace index {} left its last write to {path} (index {last}) unbarriered\n{}",
                    w.ack,
                    window(trace, w.begin, w.ack)
                ));
            }
        }
    }
    Ok(())
}

/// Every event of `trace[from..=to]` with its trace index (a write shows its
/// path, offset and length, not its bytes): a commit's whole window.
pub fn window(trace: &[VfsEvent], from: usize, to: usize) -> String {
    let hi = (to + 1).min(trace.len());
    let mut lines = vec![format!("window {from}..={to} of {} events:", trace.len())];
    for (index, event) in trace.iter().enumerate().take(hi).skip(from) {
        lines.push(match event {
            VfsEvent::Write { path, off, data } => {
                format!("{index:5} Write {path} off {off} len {}", data.len())
            }
            other => format!("{index:5} {other:?}"),
        });
    }
    lines.join("\n")
}

/// What a recovered store is judged against.
pub struct Expect<'a> {
    /// Every row value ever attempted, in commit order.
    pub attempted: &'a [i64],
    /// The row counts that end a commit (0 included).
    pub bounds: &'a [usize],
    pub floor: usize,
    pub ceiling: usize,
}

/// Judge the recovered rows `rows` (sorted): a prefix of the attempted order
/// that ends on a commit boundary, within the floor and the ceiling.
pub fn judge(rows: &[i64], e: &Expect<'_>) -> Result<(), (Check, String)> {
    if rows.len() > e.attempted.len() || rows != &e.attempted[..rows.len()] {
        return Err((
            Check::NotPrefix,
            format!(
                "recovered {rows:?}, not a prefix of the attempted {:?}",
                e.attempted
            ),
        ));
    }
    if !e.bounds.contains(&rows.len()) {
        return Err((
            Check::SplitBatch,
            format!(
                "recovered {rows:?}: a batch survived in part (boundaries {:?})",
                e.bounds
            ),
        ));
    }
    if rows.len() < e.floor {
        return Err((
            Check::BelowFloor,
            format!(
                "recovered {} rows, the floor is {}: {rows:?}",
                rows.len(),
                e.floor
            ),
        ));
    }
    if rows.len() > e.ceiling {
        return Err((
            Check::AboveCeiling,
            format!(
                "recovered {} rows, the ceiling is {}: {rows:?}",
                rows.len(),
                e.ceiling
            ),
        ));
    }
    Ok(())
}

/// The trace around `at`: every mark, and the WAL and publication events
/// (barrier, file sync, remove, rename, directory sync) in the 48 events
/// before it and 4 after.
pub fn excerpt(trace: &[VfsEvent], at: usize) -> String {
    let lo = at.saturating_sub(48);
    let hi = (at + 4).min(trace.len());
    let mut lines = vec![format!("trace has {} events; crash at {at}", trace.len())];
    for (index, event) in trace.iter().enumerate() {
        let keep = match event {
            VfsEvent::Mark(_) => true,
            VfsEvent::Barrier { .. }
            | VfsEvent::FileSync { .. }
            | VfsEvent::Remove { .. }
            | VfsEvent::Rename { .. }
            | VfsEvent::DirSync { .. } => (lo..hi).contains(&index),
            _ => false,
        };
        if keep {
            let marker = if index == at { ">" } else { " " };
            lines.push(format!("{marker}{index:5} {event:?}"));
        }
    }
    lines.join("\n")
}

/// The `seq` of every `:C` row, in order.
pub fn read_rows(db: &Database) -> Result<Vec<i64>, String> {
    let result = db
        .connect()
        .and_then(|mut c| c.query("MATCH (n:C) RETURN n.seq AS s ORDER BY s"))
        .map_err(|e| format!("read failed: {e}"))?;
    result
        .rows
        .iter()
        .map(|row| {
            match row
                .first()
                .expect("`RETURN n.seq AS s` yields one column per row")
            {
                Value::Int(i) => Ok(*i),
                other => Err(format!("a seq of {other:?}")),
            }
        })
        .collect()
}

/// A content hash of `img` mixed with `key`.
pub fn fingerprint(img: &CrashImage, key: impl Hash) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    img.iter().collect::<Vec<_>>().hash(&mut hasher);
    key.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod header_filter_tests {
    use super::*;

    fn mark(tag: &str, fields: Vec<u64>) -> VfsEvent {
        VfsEvent::Mark(Annotation {
            tag: tag.to_string(),
            fields,
        })
    }

    fn write(path: &str, off: u64, len: usize) -> VfsEvent {
        VfsEvent::Write {
            path: path.to_string(),
            off,
            data: vec![0; len],
        }
    }

    fn create(path: &str) -> VfsEvent {
        VfsEvent::Create {
            path: path.to_string(),
        }
    }

    fn wal(name: &str) -> String {
        format!("{}{name}", super::super::wal_prefix())
    }

    /// begin, the commit's frame on `old` (barriered), the rotation creating
    /// `new` and writing `second` to it, ack.
    fn rotated_commit(new_write: VfsEvent, old: &str, new: &str) -> Vec<VfsEvent> {
        vec![
            mark(BEGIN, vec![1, 2]),
            write(old, 8, 112),
            VfsEvent::Barrier {
                path: old.to_string(),
            },
            create(new),
            new_write,
            mark(ACK, vec![2]),
        ]
    }

    #[test]
    fn a_rotated_segments_header_inside_the_window_needs_no_barrier() {
        let (old, new) = (wal("00000002.log"), wal("00000003.log"));
        let trace = rotated_commit(write(&new, 0, relate_storage::MAGIC.len()), &old, &new);
        assert_eq!(audit_acks(&trace), Ok(()));
    }

    #[test]
    fn a_frame_at_offset_zero_of_a_segment_is_still_audited() {
        let (old, new) = (wal("00000002.log"), wal("00000003.log"));
        // Wholly inside [0, MAGIC.len()) is not enough on its own: this write
        // reaches past the header, so it is a frame and must be barriered.
        let past = relate_storage::MAGIC.len() + 4;
        let trace = rotated_commit(write(&new, 0, past), &old, &new);
        assert!(audit_acks(&trace).is_err());
    }

    #[test]
    fn a_second_small_write_to_a_segment_is_not_its_header() {
        let (old, new) = (wal("00000002.log"), wal("00000003.log"));
        let magic = relate_storage::MAGIC.len();
        let mut trace = rotated_commit(write(&new, 0, magic), &old, &new);
        // A later write to the same file inside the window, even a short one
        // at offset 0, is no longer "the first write since Create".
        trace.insert(5, write(&new, 0, 4));
        assert!(audit_acks(&trace).is_err());
    }

    #[test]
    fn a_short_write_with_no_create_is_not_a_header() {
        let old = wal("00000002.log");
        let trace = vec![
            mark(BEGIN, vec![1, 2]),
            write(&old, 0, 4),
            mark(ACK, vec![2]),
        ];
        assert!(audit_acks(&trace).is_err());
    }
}
