//! The recording, forwarding [`CrashVfs`].

use std::collections::BTreeSet;
use std::io::SeekFrom;
use std::sync::{Arc, Mutex, MutexGuard};

use relate_core::{Error, Result};
use relate_storage::{MemoryVfs, Vfs, VfsFile, VfsMeta, VfsOpen};

use super::image::{ancestors, norm};
use super::{Annotation, CrashImage, VfsEvent};

/// Whether the wrapper still serves calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrashState {
    /// Every call is served and recorded.
    Live,
    /// Live, until `remaining` more mutating calls have been served; the
    /// next one finds the process dead.
    Armed { remaining: usize },
    /// The process is gone: every call fails and records nothing.
    Dead,
}

struct Shared {
    trace: Vec<VfsEvent>,
    state: CrashState,
    /// The mutating call the arming budget killed, once one did.
    refused: Option<RefusedCall>,
}

/// The mutating call a [`CrashVfs::arm_crash_after`] budget killed: the call
/// that found the process dead and never reached the inner VFS, so the trace
/// does not hold it (its last event is the last call that was served).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefusedCall {
    /// A create, truncate or exclusive create of the file.
    Open { path: String },
    /// A write to the file.
    Write { path: String },
    /// `sync_all` on the file.
    FileSync { path: String },
    /// `durability_barrier` on the file.
    Barrier { path: String },
    /// A resize of the file.
    SetLen { path: String },
    /// A removal of these file entries (`remove_file` or `remove_files`).
    Remove { paths: Vec<String> },
    /// A removal of the entry at `path` and everything beneath it (the empty
    /// path is the whole namespace).
    RemoveTree { path: String },
    /// A rename of one file entry.
    Rename { from: String, to: String },
    /// `sync_dir` on the directory.
    DirSync { dir: String },
}

/// What a call does to the store, which decides whether a crashed or
/// exhausted wrapper still serves it.
#[derive(Clone, Copy)]
enum Call {
    /// Never mutates: served unless dead.
    Read,
    /// Mutates: also refused, and the process dies, once the arming budget
    /// is spent.
    Mutate,
}

impl Shared {
    /// Whether a call is served now: the one place the crash state is read.
    fn admit(&mut self, call: Call) -> Result<()> {
        match (self.state, call) {
            (CrashState::Dead, _) => Err(crashed()),
            (CrashState::Armed { remaining: 0 }, Call::Mutate) => {
                self.state = CrashState::Dead;
                Err(crashed())
            }
            (CrashState::Live | CrashState::Armed { .. }, _) => Ok(()),
        }
    }
}

/// The one poison-tolerant lock on the shared state.
fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

/// A [`Vfs`] that forwards to `inner` and records every mutating call as a
/// [`VfsEvent`]. See the [module docs](super) for the crash model.
///
/// Directories are not traced: `create_dir_all` forwards unrecorded, and the
/// trace models file entries only.
pub struct CrashVfs {
    inner: Arc<dyn Vfs>,
    durable: bool,
    shared: Arc<Mutex<Shared>>,
}

fn crashed() -> Error {
    Error::io("crashed")
}

impl CrashVfs {
    /// Wrap `inner`, which must be empty (anything already in it is not in
    /// the trace, so no image would hold it; use [`CrashVfs::over_image`] to
    /// start from content). `durable` is what [`Vfs::durable`] reports, so a
    /// memory-backed disk can still run the barrier and `sync_dir` paths a
    /// durable VFS must implement.
    ///
    /// ```
    /// use relate_storage::{MemoryVfs, Vfs, VfsOpen};
    /// use relate_test_support::crash_vfs::{CrashVfs, VfsEvent};
    /// use std::sync::Arc;
    /// let vfs = CrashVfs::over(Arc::new(MemoryVfs::new()), true);
    /// vfs.open("f", VfsOpen::create_truncate()).unwrap();
    /// assert_eq!(vfs.trace(), vec![VfsEvent::Create { path: "f".into() }]);
    /// ```
    pub fn over(inner: Arc<dyn Vfs>, durable: bool) -> Arc<Self> {
        Arc::new(Self {
            inner,
            durable,
            shared: Arc::new(Mutex::new(Shared {
                trace: Vec::new(),
                state: CrashState::Live,
                refused: None,
            })),
        })
    }

    /// A [`CrashVfs`] over a fresh memory VFS holding `img`, the image's
    /// files traced as created, written, synced and directory-synced, so
    /// every later crash image keeps them under every persistence choice.
    /// This is how a recovery open on a crash image is itself traced.
    ///
    /// ```
    /// use relate_storage::read_to_vec;
    /// use relate_test_support::crash_vfs::{CrashImage, CrashVfs};
    /// let img = CrashImage::new([("w/seg".to_owned(), b"x".to_vec())]);
    /// let vfs = CrashVfs::over_image(&img, true).unwrap();
    /// assert_eq!(read_to_vec(&*vfs, "w/seg").unwrap(), b"x");
    /// ```
    pub fn over_image(img: &CrashImage, durable: bool) -> Result<Arc<Self>> {
        let this = Self::over(Arc::new(MemoryVfs::new()), durable);
        let mut dirs: BTreeSet<String> = BTreeSet::from([String::new()]);
        for (path, bytes) in img.iter() {
            let mut file = this.open(path, VfsOpen::create_truncate())?;
            file.write_all(bytes)?;
            file.sync_all()?;
            dirs.extend(ancestors(path));
        }
        for dir in &dirs {
            this.sync_dir(dir)?;
        }
        Ok(this)
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        lock(&self.shared)
    }

    /// Append a harness marker to the trace (dropped once dead).
    pub fn mark(&self, a: Annotation) {
        let mut shared = self.lock();
        if shared.admit(Call::Read).is_ok() {
            shared.trace.push(VfsEvent::Mark(a));
        }
    }

    /// The events recorded so far.
    pub fn trace(&self) -> Vec<VfsEvent> {
        self.lock().trace.clone()
    }

    /// How many events are recorded so far (without cloning the trace).
    pub fn trace_len(&self) -> usize {
        self.lock().trace.len()
    }

    /// The wrapper's state.
    pub fn state(&self) -> CrashState {
        self.lock().state
    }

    /// The process dies now: every later call fails and records nothing.
    pub fn crash_now(&self) {
        self.lock().state = CrashState::Dead;
    }

    /// Let `mutating_calls` more mutating calls (a write, sync, rename,
    /// create, remove, resize or directory sync) through, then die: the next
    /// mutating call fails without reaching the inner VFS. This stops a
    /// running operation (an open, a checkpoint) part-way.
    pub fn arm_crash_after(&self, mutating_calls: usize) {
        let mut shared = self.lock();
        shared.state = CrashState::Armed {
            remaining: mutating_calls,
        };
        shared.refused = None;
    }

    /// The mutating call the arming budget killed, if one did since the last
    /// [`CrashVfs::arm_crash_after`]: not the last event of the trace (that
    /// is the last call served), but the call that found the budget spent.
    /// Calls a dead process refuses afterwards do not replace it.
    pub fn refused_call(&self) -> Option<RefusedCall> {
        self.lock().refused.clone()
    }

    /// The process comes back: the wrapper serves calls again over the same
    /// trace and the same disk, as after a kill that restarts the process on
    /// what it left behind (every write it made persisted; a power loss
    /// is a [`crate::crash_vfs::crash_image`] instead). Calls the dead
    /// process refused stay absent from the trace.
    ///
    /// ```
    /// use relate_storage::{MemoryVfs, Vfs, VfsOpen};
    /// use relate_test_support::crash_vfs::{CrashState, CrashVfs};
    /// use std::sync::Arc;
    /// let vfs = CrashVfs::over(Arc::new(MemoryVfs::new()), true);
    /// vfs.arm_crash_after(0);
    /// assert!(vfs.open("f", VfsOpen::create_truncate()).is_err());
    /// vfs.revive();
    /// assert_eq!(vfs.state(), CrashState::Live);
    /// assert!(vfs.open("f", VfsOpen::create_truncate()).is_ok());
    /// ```
    pub fn revive(&self) {
        self.lock().state = CrashState::Live;
    }

    /// Serve a call that never mutates, unless dead.
    fn read<R>(&self, f: impl FnOnce() -> Result<R>) -> Result<R> {
        self.lock().admit(Call::Read)?;
        f()
    }

    /// Serve a mutating call: `f` runs the inner call and names the events
    /// it caused, which are recorded only if it succeeds. The lock is held
    /// across `f`, so the trace order is the order calls reached the inner
    /// VFS.
    fn mutate<R>(
        &self,
        call: impl FnOnce() -> RefusedCall,
        f: impl FnOnce() -> Result<(R, Vec<VfsEvent>)>,
    ) -> Result<R> {
        mutate(&self.shared, call, f)
    }
}

/// [`CrashVfs::mutate`], reachable from a file handle that holds only the
/// shared state. A call that records no event does not spend the arming
/// budget, but one that is out of budget dies before running.
fn mutate<R>(
    shared: &Mutex<Shared>,
    call: impl FnOnce() -> RefusedCall,
    f: impl FnOnce() -> Result<(R, Vec<VfsEvent>)>,
) -> Result<R> {
    let mut guard = lock(shared);
    let out_of_budget = guard.state == (CrashState::Armed { remaining: 0 });
    if let Err(refusal) = guard.admit(Call::Mutate) {
        if out_of_budget {
            guard.refused = Some(call());
        }
        return Err(refusal);
    }
    let (value, events) = f()?;
    if !events.is_empty() {
        if let CrashState::Armed { remaining } = guard.state {
            guard.state = CrashState::Armed {
                remaining: remaining - 1,
            };
        }
        guard.trace.extend(events);
    }
    Ok(value)
}

impl Vfs for CrashVfs {
    fn durable(&self) -> bool {
        self.durable
    }

    fn create_dir_all(&self, path: &str) -> Result<()> {
        self.read(|| self.inner.create_dir_all(path))
    }

    fn create_dir_all_for_atomic(&self, path: &str) -> Result<()> {
        self.read(|| self.inner.create_dir_all_for_atomic(path))
    }

    fn list_dir(&self, path: &str) -> Result<Vec<String>> {
        self.read(|| self.inner.list_dir(path))
    }

    fn exists(&self, path: &str) -> Result<bool> {
        self.read(|| self.inner.exists(path))
    }

    fn metadata(&self, path: &str) -> Result<VfsMeta> {
        self.read(|| self.inner.metadata(path))
    }

    fn open(&self, path: &str, opts: VfsOpen) -> Result<Box<dyn VfsFile>> {
        let file = if opts.reads_only() {
            self.read(|| self.inner.open(path, opts))?
        } else {
            self.mutate(
                || RefusedCall::Open {
                    path: norm(path).into_owned(),
                },
                || {
                    let existed = self.inner.exists(path)?;
                    let file = self.inner.open(path, opts)?;
                    let events = if !existed {
                        vec![VfsEvent::Create {
                            path: norm(path).into_owned(),
                        }]
                    } else if opts.truncate {
                        vec![VfsEvent::SetLen {
                            path: norm(path).into_owned(),
                            len: 0,
                        }]
                    } else {
                        Vec::new()
                    };
                    Ok((file, events))
                },
            )?
        };
        Ok(self.wrap(path, file, opts.append))
    }

    fn open_exclusive(&self, path: &str) -> Result<Option<Box<dyn VfsFile>>> {
        let file = self.mutate(
            || RefusedCall::Open {
                path: norm(path).into_owned(),
            },
            || {
                let file = self.inner.open_exclusive(path)?;
                let events = file
                    .as_ref()
                    .map(|_| {
                        vec![VfsEvent::Create {
                            path: norm(path).into_owned(),
                        }]
                    })
                    .unwrap_or_default();
                Ok((file, events))
            },
        )?;
        Ok(file.map(|f| self.wrap(path, f, false)))
    }

    fn remove_file(&self, path: &str) -> Result<()> {
        self.mutate(
            || RefusedCall::Remove {
                paths: vec![norm(path).into_owned()],
            },
            || {
                let existed = self.inner.exists(path)?;
                self.inner.remove_file(path)?;
                let events = if existed {
                    vec![VfsEvent::Remove {
                        path: norm(path).into_owned(),
                    }]
                } else {
                    Vec::new()
                };
                Ok(((), events))
            },
        )
    }

    fn remove_files(&self, paths: &[String]) -> Result<()> {
        self.mutate(
            || RefusedCall::Remove {
                paths: paths.iter().map(|p| norm(p).into_owned()).collect(),
            },
            || {
                let mut events: Vec<VfsEvent> = Vec::new();
                for path in paths {
                    let event = VfsEvent::Remove {
                        path: norm(path).into_owned(),
                    };
                    if self.inner.exists(path)? && !events.contains(&event) {
                        events.push(event);
                    }
                }
                self.inner.remove_files(paths)?;
                Ok(((), events))
            },
        )
    }

    fn remove_dir_all(&self, path: &str) -> Result<()> {
        self.mutate(
            || RefusedCall::RemoveTree {
                path: norm(path).into_owned(),
            },
            || {
                self.inner.remove_dir_all(path)?;
                Ok((
                    (),
                    vec![VfsEvent::RemoveTree {
                        path: norm(path).into_owned(),
                    }],
                ))
            },
        )
    }

    fn empty_namespace(&self) -> Result<()> {
        self.mutate(
            || RefusedCall::RemoveTree {
                path: String::new(),
            },
            || {
                self.inner.empty_namespace()?;
                Ok((
                    (),
                    vec![VfsEvent::RemoveTree {
                        path: String::new(),
                    }],
                ))
            },
        )
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.mutate(
            || RefusedCall::Rename {
                from: norm(from).into_owned(),
                to: norm(to).into_owned(),
            },
            || {
                self.inner.rename(from, to)?;
                Ok((
                    (),
                    vec![VfsEvent::Rename {
                        from: norm(from).into_owned(),
                        to: norm(to).into_owned(),
                    }],
                ))
            },
        )
    }

    fn sync_dir(&self, path: &str) -> Result<()> {
        self.mutate(
            || RefusedCall::DirSync {
                dir: norm(path).into_owned(),
            },
            || {
                self.inner.sync_dir(path)?;
                Ok((
                    (),
                    vec![VfsEvent::DirSync {
                        dir: norm(path).into_owned(),
                    }],
                ))
            },
        )
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn take_writer_lease(&self) -> Option<relate_storage::WriterLease> {
        // A dead process takes no lease: `None` is the trait's refusal.
        self.read(|| Ok(self.inner.take_writer_lease()))
            .ok()
            .flatten()
    }
}

impl CrashVfs {
    fn wrap(&self, path: &str, inner: Box<dyn VfsFile>, append: bool) -> Box<dyn VfsFile> {
        Box::new(CrashFile {
            inner,
            shared: Arc::clone(&self.shared),
            path: norm(path).into_owned(),
            append,
        })
    }
}

struct CrashFile {
    inner: Box<dyn VfsFile>,
    shared: Arc<Mutex<Shared>>,
    path: String,
    append: bool,
}

impl CrashFile {
    fn live(&self) -> Result<()> {
        lock(&self.shared).admit(Call::Read)
    }
}

impl VfsFile for CrashFile {
    fn write_all(&mut self, buf: &[u8]) -> Result<()> {
        let (shared, inner, path, append) =
            (&self.shared, &mut self.inner, &self.path, self.append);
        mutate(
            shared,
            || RefusedCall::Write { path: path.clone() },
            || {
                let off = if append {
                    inner.len()?
                } else {
                    inner.stream_position()?
                };
                inner.write_all(buf)?;
                let events = if buf.is_empty() {
                    Vec::new()
                } else {
                    vec![VfsEvent::Write {
                        path: path.clone(),
                        off,
                        data: buf.to_vec(),
                    }]
                };
                Ok(((), events))
            },
        )
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> Result<()> {
        self.live()?;
        self.inner.read_exact(buf)
    }

    fn seek(&mut self, pos: SeekFrom) -> Result<u64> {
        self.live()?;
        self.inner.seek(pos)
    }

    fn sync_all(&mut self) -> Result<()> {
        let (shared, inner, path) = (&self.shared, &mut self.inner, &self.path);
        mutate(
            shared,
            || RefusedCall::FileSync { path: path.clone() },
            || {
                inner.sync_all()?;
                Ok(((), vec![VfsEvent::FileSync { path: path.clone() }]))
            },
        )
    }

    fn durability_barrier(&mut self) -> Result<()> {
        let (shared, inner, path) = (&self.shared, &mut self.inner, &self.path);
        mutate(
            shared,
            || RefusedCall::Barrier { path: path.clone() },
            || {
                inner.durability_barrier()?;
                Ok(((), vec![VfsEvent::Barrier { path: path.clone() }]))
            },
        )
    }

    fn set_len(&mut self, len: u64) -> Result<()> {
        let (shared, inner, path) = (&self.shared, &mut self.inner, &self.path);
        mutate(
            shared,
            || RefusedCall::SetLen { path: path.clone() },
            || {
                inner.set_len(len)?;
                Ok((
                    (),
                    vec![VfsEvent::SetLen {
                        path: path.clone(),
                        len,
                    }],
                ))
            },
        )
    }

    fn len(&self) -> Result<u64> {
        self.live()?;
        self.inner.len()
    }
}
