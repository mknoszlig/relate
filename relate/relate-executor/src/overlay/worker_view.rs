//! `Send + Sync` read-only snapshot projection of [`ExecGraph`] for parallel
//! morsel workers.
//!
//! [`ExecGraph`] itself is `!Sync` because it holds `Cell`/`OnceCell` counters
//! and an optional `&RefCell<WriteScratch>` write overlay. When no pending
//! writes exist, [`ExecGraph::shared_read_view`] extracts the immutable,
//! thread-safe fields into [`SharedReadView`], which workers materialize into
//! independent stack-local [`ExecGraph`] views.

use std::cell::{Cell, OnceCell};
use std::sync::Arc;

use relate_core::{CancelToken, TransactionClock};

use crate::csv::CsvReader;
use crate::exec::kernels::construct_memo::ConstructMemos;
use crate::graph::{Graph, PropStore, SchemaSnapshot};

use super::budget::{ExpressionBudgetCounter, MemoLive, NestedEvalCounter};
use super::spelled::SpelledNames;
use super::tx_metadata::TxMetadata;
use super::value_frame::ActiveValueStack;
use super::ExecGraph;

/// Immutable, `Send + Sync` read-only view of a committed MVCC snapshot,
/// derived from an [`ExecGraph`] with no pending writes.
#[derive(Clone)]
pub(crate) struct SharedReadView<'a> {
    base: &'a Graph,
    schema: Option<&'a SchemaSnapshot>,
    pinned_ts: u64,
    cancel: Option<&'a CancelToken>,
    expression_limit: Option<u64>,
    memo_live: MemoLive,
    ontology_document: Option<&'a str>,
    transaction_clock: Option<TransactionClock>,
    serving_store: Option<Arc<dyn PropStore>>,
    query_threads: usize,
}

const _: () = {
    fn assert_send_sync<T: Send + Sync>() {}
    fn check() {
        assert_send_sync::<SharedReadView<'_>>();
    }
    let _ = check;
};

impl<'a> SharedReadView<'a> {
    /// Materialize a stack-local [`ExecGraph`] for one worker thread with
    /// fresh `!Sync` per-worker counters and the pre-resolved property store.
    pub(crate) fn materialize(&self) -> ExecGraph<'a> {
        let serving_store = OnceCell::new();
        let _ = serving_store.set(self.serving_store.clone());
        ExecGraph {
            base: self.base,
            schema: self.schema,
            scratch: None,
            pinned_ts: self.pinned_ts,
            cancel: self.cancel,
            cancel_ticks: Cell::new(0),
            nested_evals: NestedEvalCounter::new(self.base.nested_eval_budget()),
            expression_budget: ExpressionBudgetCounter::default(),
            expression_limit: self.expression_limit,
            construct_memos: ConstructMemos::new(self.memo_live.clone()),
            memo_live: self.memo_live.clone(),
            ontology_document: self.ontology_document,
            transaction_clock: self.transaction_clock,
            transaction_metadata: None,
            statement_metadata: TxMetadata::default(),
            csv: CsvReader::new(self.base.csv_policy()),
            spelled: SpelledNames::default(),
            active_values: ActiveValueStack::default(),
            serving_store,
            query_threads: OnceCell::from(self.query_threads),
            tx_registry: None,
        }
    }
}

impl<'a> ExecGraph<'a> {
    /// The query thread count this statement runs under
    /// ([`relate_core::resolve_query_threads`]), resolved once per view. The
    /// parallel gates ask on every clause run, so an expression subquery asks
    /// per outer row, and on Linux each resolution opens and reads the cgroup
    /// CPU quota files. Holding it for the statement, not the process, keeps
    /// a limit changed at run time visible to the next statement.
    pub(crate) fn query_threads(&self) -> usize {
        *self
            .query_threads
            .get_or_init(relate_core::resolve_query_threads)
    }

    /// Project this view into a `Send + Sync` [`SharedReadView`] for parallel
    /// read-only workers, or return `None` when uncommitted writes exist in
    /// the overlay scratch.
    ///
    /// Pre-resolves the attached property store once on the coordinator before
    /// spawning workers so workers never race on lazy store resolution.
    pub(crate) fn shared_read_view(&self) -> Option<SharedReadView<'a>> {
        if !self.has_no_pending_writes() {
            return None;
        }
        let serving_store = self.resolved_store().cloned();
        Some(SharedReadView {
            base: self.base,
            schema: self.schema,
            pinned_ts: self.snapshot_ts(),
            cancel: self.cancel,
            expression_limit: self.expression_limit,
            memo_live: self.memo_live.clone(),
            ontology_document: self.ontology_document,
            transaction_clock: self.transaction_clock,
            serving_store,
            query_threads: self.query_threads(),
        })
    }

    /// Bytes recorded in this view's expression construction telemetry counter.
    pub(crate) fn expression_budget_bytes(&self) -> u64 {
        self.expression_budget.bytes()
    }

    /// Fold `bytes` of worker expression construction telemetry back into this
    /// coordinator view.
    pub(crate) fn record_expression_bytes(&self, bytes: u64) {
        self.expression_budget.record(bytes);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    /// One view answers one thread count, its workers inherit it, and the
    /// next statement's view resolves afresh.
    #[test]
    fn the_thread_count_is_resolved_once_per_view() {
        let g = Graph::default();
        let view = ExecGraph::read(&g);
        assert_eq!(
            relate_core::with_query_threads(4, || view.query_threads()),
            4
        );
        relate_core::with_query_threads(2, || {
            assert_eq!(view.query_threads(), 4);
            let worker = view.shared_read_view().expect("no pending writes");
            assert_eq!(worker.materialize().query_threads(), 4);
            assert_eq!(ExecGraph::read(&g).query_threads(), 2);
        });
    }
}
