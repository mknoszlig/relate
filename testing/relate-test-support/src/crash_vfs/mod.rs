//! A crash-injecting [`Vfs`]: forwards every call to a real inner VFS,
//! records an event trace of every mutating call, and builds the images a
//! crash could leave behind from that trace.
//!
//! Test-support only, behind the off-by-default `crash_vfs` feature; enable
//! it from a `[dev-dependencies]` entry, never a normal dependency.
//!
//! # Shape
//!
//! - [`CrashVfs`] is the recording wrapper. Its live behaviour is the inner
//!   VFS's, so a real filesystem does real renames and syncs. After
//!   [`CrashVfs::crash_now`] (or an armed [`CrashVfs::arm_crash_after`] firing)
//!   every call fails and records nothing: the store a crashed process
//!   leaves behind is exactly the trace so far.
//! - [`VfsEvent`] is the trace vocabulary; writes carry their bytes.
//! - [`crash_points`], [`persistence_choices`] and [`crash_image`] are pure
//!   functions of a trace, so one enumeration serves any inner VFS.
//! - [`materialize_memory`] and [`materialize_native`] turn an image back
//!   into a VFS to reopen; [`CrashVfs::over_image`] wraps one with its
//!   content seeded as durable, so a crash inside a recovery open traces too.
//!
//! # Crash kinds ([`Persistence`])
//!
//! `Kill` keeps everything written (the page cache survives). `PowerLoss`
//! keeps only synced file content and synced directory entries.
//! `Torn` is `PowerLoss` plus one unsynced write kept as its first `at`
//! bytes (earlier unsynced operations on that file kept whole).
//! `DirOrder` is `PowerLoss` plus a chosen subset of the pending directory
//! entry operations; an unsynced rename is enumerated both applied and not.
//! `ZeroFill` (opt-in) is `PowerLoss` where one file keeps its unsynced
//! length but reads zeros past its synced bytes. `OutOfOrder` (opt-in,
//! [`out_of_order_choices`]) is `PowerLoss` where one unsynced write persists
//! while the earlier unsynced writes of its file read as zeros: a hole, then
//! data. The [`PersistenceBound`]
//! states which of these an enumeration covers, and the [`CrashPolicy`] the
//! trusted-base choices (what a file sync and a directory sync make durable).
//!
//! # Example
//!
//! ```
//! use relate_storage::{MemoryVfs, Vfs, VfsOpen};
//! use relate_test_support::crash_vfs::{
//!     crash_image, CrashPolicy, CrashVfs, EntryDurability, Persistence,
//! };
//! use std::sync::Arc;
//!
//! let vfs = CrashVfs::over(Arc::new(MemoryVfs::new()), true);
//! let mut f = vfs.open("seg", VfsOpen::create_truncate()).unwrap();
//! f.write_all(b"head").unwrap();
//! f.sync_all().unwrap();
//! f.write_all(b"tail").unwrap(); // never synced
//! vfs.sync_dir("").unwrap();
//!
//! let trace = vfs.trace();
//! let policy = CrashPolicy::pessimistic(EntryDurability::FileSyncPersists);
//! let loss = crash_image(&trace, trace.len(), &Persistence::PowerLoss, &policy).unwrap();
//! assert_eq!(loss.file("seg"), Some(&b"head"[..]));
//! let kill = crash_image(&trace, trace.len(), &Persistence::Kill, &policy).unwrap();
//! assert_eq!(kill.file("seg"), Some(&b"headtail"[..]));
//! ```

mod enumerate;
mod image;
mod materialize;
mod trace;
mod vfs;

#[cfg(test)]
mod fixtures;
#[cfg(test)]
mod image_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod trace_tests;

pub use enumerate::{out_of_order_choices, persistence_choices, DirOrderBound, PersistenceBound};
pub use image::{crash_image, CrashImage, ImageError};
pub use materialize::{materialize_memory, materialize_native};
pub use trace::{crash_points, Annotation, VfsEvent};
pub use vfs::{CrashState, CrashVfs, RefusedCall};

/// What a crash leaves persisted, as a policy over the event trace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Persistence {
    /// Everything written persists (a killed process; the page cache lives).
    Kill,
    /// Only synced file content and synced directory entries persist.
    PowerLoss,
    /// Power loss, except the unsynced write at trace index `write` persists
    /// as its first `at` bytes (`0 < at < len` is a tear; `at` must be
    /// shorter than the write) and every earlier unsynced operation on that
    /// file persists whole.
    Torn { write: usize, at: u64 },
    /// Power loss, except the pending directory entry operations at these
    /// trace indices also persist (applied in trace order, the others lost).
    DirOrder { keep: Vec<usize> },
    /// Power loss, except the file at `path` keeps its full length with the
    /// unsynced bytes reading as zeros. Opt-in: see [`PersistenceBound`].
    ZeroFill { path: String },
    /// Power loss, except the unsynced write at trace index `write` persists
    /// whole while every earlier unsynced write to the same file reads as
    /// zeros (its length kept) and every later unsynced operation is lost: a
    /// file system that writes the pages of one file back out of order. The
    /// image has a hole of zeros followed by data. Opt-in, through
    /// [`out_of_order_choices`].
    OutOfOrder { write: usize },
}

/// Which directory syncs make a cross-directory rename durable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenameDurability {
    /// Durable once both the source and the target directory have been
    /// synced after the rename (POSIX gives no weaker guarantee). A
    /// same-directory rename needs that one directory.
    BothParents,
    /// Durable once either parent has been synced: what a journaling file
    /// system that orders a rename atomically across directories gives.
    EitherParent,
}

impl RenameDurability {
    /// Whether a rename is durable after a directory sync: `listed` is
    /// whether the synced directory was one of its still-awaited parents,
    /// `still_awaiting` how many awaited parents remain after that sync.
    fn satisfied(self, listed: bool, still_awaiting: usize) -> bool {
        match self {
            Self::BothParents => listed && still_awaiting == 0,
            Self::EitherParent => listed,
        }
    }
}

/// Whether syncing a file also makes that file's own new directory entry
/// durable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryDurability {
    /// A file sync persists the file's own new entry (true in practice on
    /// ext4 and APFS).
    FileSyncPersists,
    /// Only a directory sync persists a new entry (strict POSIX).
    DirSyncOnly,
}

/// The trusted-base choice a crash image depends on. The default is
/// pessimistic: see [`CrashPolicy::pessimistic`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CrashPolicy {
    /// What a file sync makes durable of its own new entry. Enumerations run
    /// both values.
    pub entry_durability: EntryDurability,
    /// Which directory syncs make a cross-directory rename durable.
    pub rename_durability: RenameDurability,
}

impl CrashPolicy {
    /// The pessimistic model: the only ordering assumed is that a completed
    /// sync of a file or of a directory is durable. A cross-directory rename
    /// needs both parents synced (`rename_durability` is fixed at
    /// [`RenameDurability::BothParents`]); `entry_durability` is as given.
    pub const fn pessimistic(entry_durability: EntryDurability) -> Self {
        Self {
            entry_durability,
            rename_durability: RenameDurability::BothParents,
        }
    }

    /// The explicit opt-in journaling profile: a file sync persists its new
    /// entry and a cross-directory rename is durable once either parent is
    /// synced. Weaker crash coverage than [`CrashPolicy::pessimistic`].
    pub const fn journaling_optimistic() -> Self {
        Self {
            entry_durability: EntryDurability::FileSyncPersists,
            rename_durability: RenameDurability::EitherParent,
        }
    }
}

impl Default for CrashPolicy {
    /// Pessimistic, with [`EntryDurability::DirSyncOnly`] (strict POSIX).
    fn default() -> Self {
        Self::pessimistic(EntryDurability::DirSyncOnly)
    }
}
