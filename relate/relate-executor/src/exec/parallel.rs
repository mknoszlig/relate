//! Parallel morsel-driven execution over read-only MVCC snapshots.
//!
//! Uses `std::thread::scope` and lock-free `AtomicUsize` work stealing over
//! bounded morsels ([`BATCH_ROWS`] = 1024 nodes, or 64-lane MS-BFS chunks).
//! Always compiles to a serial no-op (`Ok(None)`) on `wasm32`.

#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[cfg(not(target_arch = "wasm32"))]
use relate_core::tokens::{available_headroom, rounded_logical_bytes};
#[cfg(not(target_arch = "wasm32"))]
use relate_core::NodeId;
use relate_core::Result;

use crate::ctx::ExecCtx;
#[cfg(not(target_arch = "wasm32"))]
use crate::exec::parallel_budget::stream_estimated_len;
use crate::exec::parallel_budget::ParallelBudget;
use crate::overlay::ExecGraph;
use crate::pattern_walk::CandidateStream;

#[cfg(not(target_arch = "wasm32"))]
use sources::MorselSourceKind;
pub(crate) use sources::{BatchSource, ChunkSource, MorselSource};
mod sources;
#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::cell::Cell;

    use crate::ctx::{
        add_phase_times, count_node_reads, is_phase_profiling_armed, node_reads, phase_times,
        replace_phase_profiling,
    };
    use crate::exec::profiling::{
        add_memo_counters, add_zone_skips, count_expand_into, count_frontier, count_hop_expands,
        count_neighbor_walks, expand_into_counters, frontier_counters, is_store_profiling_armed,
        memo_counters, replace_store_profiling, store_reads, zone_skips,
    };
    use crate::metrics::{
        ExpandIntoCounters, FrontierCounters, MemoCounters, PhaseTimes, StoreReads,
    };
    use crate::overlay::ExecGraph;

    /// Profiling arm flags captured on the coordinator before spawning workers.
    #[derive(Clone, Copy)]
    pub(super) struct WorkerProfileFlags {
        pub(super) phase_armed: bool,
        pub(super) store_armed: bool,
    }

    impl WorkerProfileFlags {
        pub(super) fn capture() -> Self {
            Self {
                phase_armed: is_phase_profiling_armed(),
                store_armed: is_store_profiling_armed(),
            }
        }
    }

    /// Per-worker PROFILE counter deltas and expression-budget bytes folded
    /// back into the coordinator after `std::thread::scope` joins.
    #[derive(Default)]
    pub(super) struct WorkerProfileDelta {
        node_reads: u64,
        hops: u64,
        neighbor_walks: u64,
        expand_into: ExpandIntoCounters,
        phases: PhaseTimes,
        frontier: FrontierCounters,
        zone_skips: u64,
        memo: MemoCounters,
        expr_bytes: u64,
        /// The indexes the worker's lookups used (ADR-0957), named for the
        /// clause's PROFILE record.
        served: Vec<crate::served::ServedIndex>,
        #[cfg(test)]
        path_fold_bindings: u64,
    }

    /// Snapshot taken on a worker thread after arming coordinator flags; drops
    /// restore the worker thread's prior arm flags even on panic.
    pub(super) struct WorkerProfileGuard {
        flags: WorkerProfileFlags,
        prev_phase: bool,
        prev_store: bool,
        start_node_reads: u64,
        start_store: StoreReads,
        start_expand_into: ExpandIntoCounters,
        start_phases: PhaseTimes,
        start_frontier: FrontierCounters,
        start_zone_skips: u64,
        start_memo: MemoCounters,
        #[cfg(test)]
        start_path_fold_bindings: u64,
    }

    impl WorkerProfileGuard {
        pub(super) fn enter(flags: WorkerProfileFlags) -> Self {
            let prev_phase = replace_phase_profiling(flags.phase_armed);
            let prev_store = replace_store_profiling(flags.store_armed);
            let start_store = if flags.store_armed {
                store_reads()
            } else {
                StoreReads::default()
            };
            let start_expand_into = if flags.store_armed {
                expand_into_counters()
            } else {
                ExpandIntoCounters::default()
            };
            let start_memo = if flags.store_armed {
                memo_counters()
            } else {
                MemoCounters::default()
            };
            let start_phases = if flags.phase_armed {
                phase_times()
            } else {
                PhaseTimes::default()
            };
            Self {
                flags,
                prev_phase,
                prev_store,
                start_node_reads: node_reads(),
                start_store,
                start_expand_into,
                start_phases,
                start_frontier: frontier_counters(),
                start_zone_skips: zone_skips(),
                start_memo,
                #[cfg(test)]
                start_path_fold_bindings: crate::exec::agg_fold::path_fold_bindings(),
            }
        }

        /// Capture the worker's counter deltas. Call **after** dropping all
        /// worker-local `WalkTallies` / `MemoState` owners so their drop
        /// flushes land in TLS first.
        pub(super) fn finish(self, worker_graph: &ExecGraph<'_>) -> WorkerProfileDelta {
            let mut delta = WorkerProfileDelta {
                node_reads: node_reads().saturating_sub(self.start_node_reads),
                frontier: frontier_counters().since(self.start_frontier),
                zone_skips: zone_skips().saturating_sub(self.start_zone_skips),
                expr_bytes: worker_graph.expression_budget_bytes(),
                served: crate::served::take(),
                #[cfg(test)]
                path_fold_bindings: crate::exec::agg_fold::path_fold_bindings()
                    .saturating_sub(self.start_path_fold_bindings),
                ..Default::default()
            };
            if self.flags.store_armed {
                let end_store = store_reads().since(self.start_store);
                delta.hops = end_store.hops;
                delta.neighbor_walks = end_store.neighbor_walks;
                delta.expand_into = expand_into_counters().since(self.start_expand_into);
                delta.memo = memo_counters().since(self.start_memo);
            }
            if self.flags.phase_armed {
                delta.phases = phase_times().since(self.start_phases);
            }
            delta
        }
    }

    impl Drop for WorkerProfileGuard {
        fn drop(&mut self) {
            replace_phase_profiling(self.prev_phase);
            replace_store_profiling(self.prev_store);
        }
    }

    impl WorkerProfileDelta {
        /// Fold this worker's counters and expression telemetry into the
        /// coordinator thread.
        pub(super) fn fold_into(self, coordinator_graph: &ExecGraph<'_>) {
            if self.node_reads > 0 {
                count_node_reads(self.node_reads);
            }
            if self.hops > 0 {
                count_hop_expands(self.hops);
            }
            if self.neighbor_walks > 0 {
                count_neighbor_walks(self.neighbor_walks);
            }
            if self.expand_into.probes > 0 {
                count_expand_into(self.expand_into);
            }
            if self.phases.seek_ns > 0 || self.phases.walk_ns > 0 {
                add_phase_times(self.phases);
            }
            if self.frontier != FrontierCounters::default() {
                count_frontier(self.frontier);
            }
            if self.zone_skips > 0 {
                add_zone_skips(self.zone_skips);
            }
            if self.memo != MemoCounters::default() {
                add_memo_counters(self.memo);
            }
            if self.expr_bytes > 0 {
                coordinator_graph.record_expression_bytes(self.expr_bytes);
            }
            crate::served::absorb(self.served);
            #[cfg(test)]
            if self.path_fold_bindings > 0 {
                crate::exec::agg_fold::note_path_bindings(self.path_fold_bindings);
            }
        }
    }

    // Prevent nested parallel fan-out if a worker ever invokes a helper that
    // checks parallelism.
    thread_local! {
        static IN_PARALLEL_WORKER: Cell<bool> = const { Cell::new(false) };
    }

    pub(super) fn in_parallel_worker() -> bool {
        IN_PARALLEL_WORKER.with(Cell::get)
    }

    pub(super) struct WorkerNestGuard(bool);

    impl WorkerNestGuard {
        pub(super) fn enter() -> Self {
            Self(IN_PARALLEL_WORKER.with(|c| c.replace(true)))
        }
    }

    impl Drop for WorkerNestGuard {
        fn drop(&mut self) {
            IN_PARALLEL_WORKER.with(|c| c.set(self.0));
        }
    }
}

/// Fast pre-check for whether parallel execution can engage on `graph`
/// (threads > 1, not already inside a worker, read-only snapshot without
/// pending writes, and non-`wasm32`). Callers can check this before opening a
/// [`CandidateStream`] so serial runs avoid extra work.
pub(crate) fn can_run_parallel(graph: &ExecGraph<'_>) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = graph;
        false
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        graph.query_threads() > 1
            && !native::in_parallel_worker()
            && graph.shared_read_view().is_some()
    }
}

/// Size worker count from the active ledger's remaining headroom without
/// mutating `peak_bytes`, `peak_reserved`, or the backing `PeakPool`, halving
/// down to `2` if the pool is tight. Each spawned worker retains its own live
/// `WorkspaceCharge` directly against the shared `TokenLedger`.
/// Returns `None` when serial execution should be used (`max_workers <= 1`,
/// already inside a worker, or headroom cannot fit 2 workers).
#[cfg(not(target_arch = "wasm32"))]
fn reserve_workers(max_workers: usize, per_worker_bytes: u64) -> Option<usize> {
    if max_workers <= 1 || native::in_parallel_worker() {
        return None;
    }
    let Some(headroom) = available_headroom() else {
        return Some(max_workers);
    };
    let mut w = max_workers;
    while w >= 2 {
        let needed = rounded_logical_bytes((w as u64).saturating_mul(per_worker_bytes));
        if needed <= headroom {
            return Some(w);
        }
        w /= 2;
    }
    None
}

/// Decide worker count and chunk size via `budget.decide`, then size workers
/// against the active ledger's remaining headroom.
#[cfg(not(target_arch = "wasm32"))]
fn reserve_decision(
    budget: ParallelBudget,
    n_starts: usize,
    configured: usize,
    per_worker_bytes: u64,
) -> Option<(usize, usize)> {
    let decision = budget.decide(n_starts, configured)?;
    let workers = reserve_workers(decision.workers, per_worker_bytes)?;
    Some((workers, decision.chunk_size))
}

/// Run one `NodeId` slice through parallel morsel work-stealing if `budget`
/// and `reserve_workers` admit parallel execution. Returns `Ok(true)` if
/// parallel workers ran, or `Ok(false)` when declined.
#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
fn run_ids_morsels<Acc, Out, Work, Merge>(
    ctx: ExecCtx<'_>,
    shared: &crate::overlay::SharedReadView<'_>,
    configured: usize,
    ids: &[NodeId],
    prior_lids: &[Option<relate_names::LabelId>],
    count_reads: bool,
    budget: ParallelBudget,
    per_worker_bytes: u64,
    abort: &AtomicBool,
    acc: &mut Acc,
    work: &Work,
    merge: &mut Merge,
) -> Result<bool>
where
    Out: Send,
    Work: Fn(ExecCtx<'_>, &MorselSource<'_>) -> Result<Out> + Sync,
    Merge: FnMut(&mut Acc, Out) -> Result<()>,
{
    let Some((workers, chunk_size)) =
        reserve_decision(budget, ids.len(), configured, per_worker_bytes)
    else {
        return Ok(false);
    };
    let cursor = AtomicUsize::new(0);
    let source = MorselSource {
        kind: MorselSourceKind::Ids {
            ids,
            prior_lids,
            chunk_size,
            count_reads,
            cursor: &cursor,
            abort,
        },
    };
    spawn_workers(
        ctx,
        shared,
        workers,
        abort,
        acc,
        |worker_ctx| work(worker_ctx, &source),
        merge,
    )?;
    Ok(true)
}

/// Run a [`CandidateStream`] in parallel across read-only MVCC worker threads
/// using lock-free work stealing over bounded morsels sized by `budget`
/// ([`ParallelBudget::decide`], ADR-0791).
///
/// Returns:
/// - `Ok(None)` when parallel execution is declined (threads <= 1, uncommitted
///   writes in overlay, estimated work below threshold, tight memory pool, or
///   `wasm32`) — caller runs its serial path.
/// - `Ok(Some(acc))` when parallel execution completed and merged all workers.
/// - `Err(e)` when any worker failed (propagating the first error after
///   signaling siblings to abort at the next morsel boundary).
#[allow(clippy::too_many_arguments)]
pub(super) fn run_stream_parallel<Acc, Out, Work, Merge>(
    ctx: ExecCtx<'_>,
    stream: &CandidateStream,
    budget: ParallelBudget,
    per_worker_bytes: u64,
    init_acc: Acc,
    work: Work,
    mut merge: Merge,
) -> Result<Option<Acc>>
where
    Out: Send,
    Work: Fn(ExecCtx<'_>, &MorselSource<'_>) -> Result<Out> + Sync,
    Merge: FnMut(&mut Acc, Out) -> Result<()>,
{
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (
            ctx,
            stream,
            budget,
            per_worker_bytes,
            init_acc,
            work,
            &mut merge,
        );
        Ok(None)
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let configured = ctx.graph.query_threads();
        if configured <= 1 || native::in_parallel_worker() {
            return Ok(None);
        }
        let Some(shared) = ctx.graph.shared_read_view() else {
            return Ok(None);
        };

        match stream {
            CandidateStream::Ids(ids) => {
                let mut acc = init_acc;
                let abort = AtomicBool::new(false);
                if run_ids_morsels(
                    ctx,
                    &shared,
                    configured,
                    ids,
                    &[],
                    false,
                    budget,
                    per_worker_bytes,
                    &abort,
                    &mut acc,
                    &work,
                    &mut merge,
                )? {
                    Ok(Some(acc))
                } else {
                    Ok(None)
                }
            }
            CandidateStream::IdRange(_) | CandidateStream::LabelIdRange { .. } => Ok(None),
            CandidateStream::AllNodes => {
                let span = ctx.graph.base().node_scan_span();
                let Some((workers, chunk_size)) =
                    reserve_decision(budget, span, configured, per_worker_bytes)
                else {
                    return Ok(None);
                };
                let partitions = ctx.graph.node_scan_partitions(workers.saturating_mul(8));
                if partitions.len() < 2 {
                    return Ok(None);
                }
                let mut acc = init_acc;
                let cursor = AtomicUsize::new(0);
                let abort = AtomicBool::new(false);
                let source = MorselSource {
                    kind: MorselSourceKind::Partitions {
                        partitions: &partitions,
                        chunk_size,
                        cursor: &cursor,
                        abort: &abort,
                    },
                };
                spawn_workers(
                    ctx,
                    &shared,
                    workers.min(partitions.len()),
                    &abort,
                    &mut acc,
                    |worker_ctx| work(worker_ctx, &source),
                    &mut merge,
                )?;
                Ok(Some(acc))
            }
            CandidateStream::LabelUnion(labels) => {
                if labels.is_empty() {
                    return Ok(Some(init_acc));
                }
                let total_est = stream_estimated_len(stream, ctx.graph);
                if budget.decide(total_est, configured).is_none() {
                    return Ok(None);
                }
                let mut acc = init_acc;
                let mut prior_lids: Vec<Option<relate_names::LabelId>> =
                    Vec::with_capacity(labels.len());
                for label in labels {
                    let ids = ctx.graph.live_node_ids_with_label(label);
                    if ids.is_empty() {
                        continue;
                    }
                    let _retained = ctx.graph.retain_bytes(
                        u64::try_from(std::mem::size_of_val(ids.as_slice()))
                            .expect("label ids bytes fit in u64"),
                    )?;
                    let halted = AtomicBool::new(false);
                    let sub_budget = budget.scaled_for(ids.len(), total_est.max(ids.len()));
                    if !run_ids_morsels(
                        ctx,
                        &shared,
                        configured,
                        &ids,
                        &prior_lids,
                        true,
                        sub_budget,
                        per_worker_bytes,
                        &halted,
                        &mut acc,
                        &work,
                        &mut merge,
                    )? {
                        let source = MorselSource {
                            kind: MorselSourceKind::SerialIds {
                                ids: &ids,
                                prior_lids: &prior_lids,
                                count_reads: true,
                                halted: &halted,
                            },
                        };
                        let part = work(ctx, &source)?;
                        merge(&mut acc, part)?;
                    }
                    if halted.load(Ordering::Relaxed) {
                        break;
                    }
                    prior_lids.push(ctx.graph.base().interned_label_id(label));
                }
                Ok(Some(acc))
            }
        }
    }
}

/// Signals `abort` on drop unless explicitly disarmed after a normal `Ok`
/// worker return, ensuring sibling workers exit promptly on both errors and
/// panics.
#[cfg(not(target_arch = "wasm32"))]
struct AbortOnDrop<'a> {
    abort: &'a AtomicBool,
    armed: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl<'a> AbortOnDrop<'a> {
    fn new(abort: &'a AtomicBool) -> Self {
        Self { abort, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for AbortOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.abort.store(true, Ordering::Relaxed);
        }
    }
}

/// Canonical scoped worker-pool driver shared by [`run_stream_parallel`] and
/// [`run_chunks_parallel`]. Spawns `workers` threads, folds every worker's
/// PROFILE delta and expression telemetry back into `ctx.graph`, merges
/// outputs, propagates the first error, and rethrows any worker panic after
/// all threads have joined.
#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
fn spawn_workers<Acc, Out, Work, Merge>(
    ctx: ExecCtx<'_>,
    shared: &crate::overlay::SharedReadView<'_>,
    workers: usize,
    abort: &AtomicBool,
    acc: &mut Acc,
    work: Work,
    merge: &mut Merge,
) -> Result<()>
where
    Out: Send,
    Work: Fn(ExecCtx<'_>) -> Result<Out> + Sync,
    Merge: FnMut(&mut Acc, Out) -> Result<()>,
{
    let flags = native::WorkerProfileFlags::capture();
    let carried = ctx.for_worker();

    // SAFETY: `spawn_workers` does not own or drop the caller's `LedgerGuard`;
    // the coordinator's guard remains installed for the entire `std::thread::scope`.
    let results: Vec<std::thread::Result<Result<(Out, native::WorkerProfileDelta)>>> = unsafe {
        relate_core::tokens::with_active_ledger_scope(|ledger_ref| {
            std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(workers);
                for _ in 0..workers {
                    handles.push(s.spawn(|| {
                        relate_core::tokens::with_worker_ledger(ledger_ref, || {
                            let mut abort_guard = AbortOnDrop::new(abort);
                            let _nest = native::WorkerNestGuard::enter();
                            let _membership_index = crate::eval::MembershipIndexGuard::enter();
                            let profile = native::WorkerProfileGuard::enter(flags);
                            let worker_graph = shared.materialize();
                            let worker_ctx = carried.over_graph(&worker_graph);
                            let out = work(worker_ctx)?;
                            abort_guard.disarm();
                            // `work` has returned, so all worker-local `WalkTallies` and
                            // `MemoState` guards have already dropped and flushed into TLS.
                            let delta = profile.finish(&worker_graph);
                            Ok((out, delta))
                        })
                    }));
                }
                handles.into_iter().map(|h| h.join()).collect()
            })
        })
    };

    let mut first_panic: Option<Box<dyn std::any::Any + Send>> = None;
    let mut first_err = None;
    for joined in results {
        match joined {
            Ok(Ok((out, delta))) => {
                delta.fold_into(ctx.graph);
                if first_err.is_none() && first_panic.is_none() {
                    if let Err(e) = merge(acc, out) {
                        first_err = Some(e);
                    }
                }
            }
            Ok(Err(e)) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
            Err(payload) => {
                if first_panic.is_none() {
                    first_panic = Some(payload);
                }
            }
        }
    }
    if let Some(payload) = first_panic {
        std::panic::resume_unwind(payload);
    }
    if let Some(e) = first_err {
        return Err(e);
    }
    Ok(())
}

/// Run chunks of `items` (e.g. 64-lane MS-BFS seed chunks or WCOJ start
/// candidates) in parallel across read-only MVCC worker threads using
/// lock-free work stealing, with worker count and chunk size decided by
/// `budget` ([`ParallelBudget::decide`], ADR-0791).
///
/// Returns `Ok(None)` when serial execution should run (threads <= 1, pending
/// writes, work below `MIN_PARALLEL_WORK_UNITS`, fewer than 2 chunks, tight
/// memory pool, or `wasm32`).
#[allow(clippy::too_many_arguments)]
pub(super) fn run_chunks_parallel<T, Acc, Out, Work, Merge>(
    ctx: ExecCtx<'_>,
    items: &[T],
    budget: ParallelBudget,
    per_worker_bytes: u64,
    init_acc: Acc,
    work: Work,
    mut merge: Merge,
) -> Result<Option<Acc>>
where
    T: Sync,
    Out: Send,
    Work: Fn(ExecCtx<'_>, &ChunkSource<'_, T>) -> Result<Out> + Sync,
    Merge: FnMut(&mut Acc, Out) -> Result<()>,
{
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (
            ctx,
            items,
            budget,
            per_worker_bytes,
            init_acc,
            work,
            &mut merge,
        );
        Ok(None)
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let configured = ctx.graph.query_threads();
        if configured <= 1 || native::in_parallel_worker() {
            return Ok(None);
        }
        let Some(shared) = ctx.graph.shared_read_view() else {
            return Ok(None);
        };
        let Some((workers, chunk_size)) =
            reserve_decision(budget, items.len(), configured, per_worker_bytes)
        else {
            return Ok(None);
        };

        let cursor = AtomicUsize::new(0);
        let abort = AtomicBool::new(false);
        let source = ChunkSource {
            items,
            chunk_size,
            cursor: &cursor,
            abort: &abort,
        };
        let mut acc = init_acc;
        spawn_workers(
            ctx,
            &shared,
            workers,
            &abort,
            &mut acc,
            |worker_ctx| work(worker_ctx, &source),
            &mut merge,
        )?;
        Ok(Some(acc))
    }
}

/// Partition `items` into one contiguous `batch_size`-aligned span per worker
/// (no per-batch queue handoffs) and execute across read-only MVCC workers.
///
/// Returns `Ok(None)` when serial execution should run (threads <= 1, pending
/// writes, fewer than 2 batches, tight memory pool, or `wasm32`).
#[allow(clippy::too_many_arguments)]
pub(super) fn run_spans_parallel<T, Acc, Out, Work, Merge>(
    ctx: ExecCtx<'_>,
    items: &[T],
    batch_size: usize,
    per_worker_bytes: u64,
    init_acc: Acc,
    work: Work,
    mut merge: Merge,
) -> Result<Option<Acc>>
where
    T: Sync,
    Out: Send,
    Work: Fn(ExecCtx<'_>, &[T]) -> Result<Out> + Sync,
    Merge: FnMut(&mut Acc, Out) -> Result<()>,
{
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (
            ctx,
            items,
            batch_size,
            per_worker_bytes,
            init_acc,
            work,
            &mut merge,
        );
        Ok(None)
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let configured = ctx.graph.query_threads();
        if configured <= 1 || native::in_parallel_worker() || batch_size == 0 {
            return Ok(None);
        }
        let num_batches = items.len().div_ceil(batch_size);
        if num_batches < 2 {
            return Ok(None);
        }
        let Some(shared) = ctx.graph.shared_read_view() else {
            return Ok(None);
        };
        let Some(workers) = reserve_workers(configured.min(num_batches), per_worker_bytes) else {
            return Ok(None);
        };

        let next_worker = AtomicUsize::new(0);
        let abort = AtomicBool::new(false);
        let mut acc = init_acc;
        spawn_workers(
            ctx,
            &shared,
            workers,
            &abort,
            &mut acc,
            |worker_ctx| {
                let w = next_worker.fetch_add(1, Ordering::Relaxed);
                let batch_start = (w * num_batches) / workers;
                let batch_end = ((w + 1) * num_batches) / workers;
                let start = (batch_start * batch_size).min(items.len());
                let end = (batch_end * batch_size).min(items.len());
                work(worker_ctx, &items[start..end])
            },
            &mut merge,
        )?;
        Ok(Some(acc))
    }
}
