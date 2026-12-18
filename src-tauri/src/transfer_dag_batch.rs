// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! DAG-ENGINE phase 2: the multi-file batch transfer path through `execute_dag`.
//!
//! [`crate::transfer_orchestrator::execute_batch`] is the single chokepoint
//! for every multi-file transfer in the app: GUI drag&drop, GUI file-list
//! batch operations, the FTP batch path in `lib.rs`, the CLI file-level batch,
//! and cross-profile transfers. This module is the bridge that routes that
//! chokepoint through the shared graph engine.
//!
//! ## Scope
//!
//! [`execute_batch_dag`] builds one [`BatchDag`](crate::transfer_dag::BatchDag)
//! from the batch entries (one seven-node single-file sub-DAG per file) and
//! runs it through [`execute_dag`]. The graph's single
//! [`TransferResourceManager`](crate::transfer_dag::TransferResourceManager) is
//! the only node-level concurrency governor; DAG-P2-01 makes its buffer-byte
//! pool the process-global governor's while slot classes stay per-job.
//!
//! ## DAG-P1-03 — real per-part multipart wire I/O
//!
//! When the executor advertises multipart and implements
//! [`TransferExecutor::supports_multipart_wire`], shaped `UploadPart` nodes
//! each perform one provider `upload_part` call over an exact local byte
//! range. One multipart session is begun lazily per file; `CommitTemp`
//! completes once (or aborts once after in-flight parts drain). File/session
//! ownership is a single session-pool lease per multipart file — not one
//! lease per part. Plain `UploadFile` / `DownloadFile` stay on the whole-file
//! `execute_with_session` contract.
//!
//! ## Payload-compatible contract
//!
//! - `emit_batch_started` / `emit_batch_progress` / `emit_batch_completed`
//!   are produced at the same lifecycle points with the same payload shapes.
//! - A failed file does NOT abort the batch (DAG-P1-04): whole-file transfer
//!   nodes and multipart `CommitTemp` report
//!   [`NodeOutcome::FileFailedButGraphContinues`] after exactly-once snapshot
//!   accounting, so DAG/AIMD see a typed file-local failure while independent
//!   files continue. Part nodes still return [`NodeOutcome::Completed`] so
//!   siblings drain; the single file-class AIMD signal is at commit.
//! - Cancellation leaves unstarted files untouched and unaccounted, and is
//!   never treated as congestion.
//! - Preflight unsupported-multipart failures are accounted once before graph
//!   execution (not congestion); part/commit nodes for those entries no-op.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::future::BoxFuture;
use tokio::sync::Mutex;

use crate::transfer_dag::executor::{execute_dag, DagNodeRunner, NodeFuture, NodeOutcome};
use crate::transfer_dag::graph::{TransferNode, TransferNodeKind};
use crate::transfer_dag::{
    AimdConfig, AimdController, DagObserver, DiskLeaseRequest, EngineTransferStats, FileAdmission,
    StreamingConfig, TransferCapabilities, TransferDagBuilder, TransferDagMetrics,
    TransferDirection, TransferGraphProfile, TransferPriority, TransferResourceManager,
    TransferSessionLease, TransferSessionPoolHandle, TransferWorkItem, WorkSource,
};
use crate::transfer_domain::{
    BatchProgressSnapshot, TransferBatchConfig, TransferBatchResult,
    TransferDirection as DomainTransferDirection, TransferEntry, TransferFailure,
    TransferFailureKind, TransferOutcome,
};
use crate::transfer_event_sink::TransferEventSink;
use crate::transfer_multipart::{
    cancelled_failure, unsupported_multipart_failure, MultipartFileState, MultipartLayout,
};
use crate::transfer_orchestrator::{ProgressObserver, TransferBatch, TransferExecutor};

/// Per-multipart-file runtime: shared driver state + one session lease.
struct MultipartFileRuntime {
    state: Arc<MultipartFileState>,
    /// One file/session lease for the whole multipart lifecycle.
    /// `None` = not yet acquired; acquire is serialised by this mutex.
    session_lease: Mutex<SessionLeaseSlot>,
    /// Process-global endpoint plus local-device lease for the multipart file.
    /// Held from AcquireResource through terminal commit/abort so individual
    /// part nodes cannot bypass the provider-job governor.
    governor_lease: Mutex<Option<crate::transfer_dag::GovernorJobLease>>,
    /// Owns a second handle until complete or an awaited abort returns. The
    /// state's take_for_abort consumes its handle before doing any wire I/O.
    abort_guard: std::sync::Mutex<Option<MultipartAbortGuard>>,
    /// Set by the executor right before dispatching a provider finish whose
    /// post-dispatch abort is unsafe (e.g. kDrive). Cleared again if the
    /// finish returns a definite refusal.
    finish_dispatched: Arc<AtomicBool>,
    /// The local file as it was before any part was read from it. The parts
    /// are read at their own offsets, concurrently, so a file rewritten
    /// meanwhile would be completed as a mixture of two versions; the complete
    /// is refused unless the file still matches this observation and the size
    /// the parts were cut for.
    source: crate::providers::upload_source::UploadSource,
}

impl MultipartFileRuntime {
    fn disarm_abort_guard(&self) {
        if let Some(mut guard) = self
            .abort_guard
            .lock()
            .expect("abort guard poisoned")
            .take()
        {
            guard.abort = None;
        }
    }
}

/// Batch uploads have no durable resume checkpoint: a destroyed graph must
/// clean up its remote parts. Keep this owner separate from MultipartFileState,
/// which the single-file runner also uses for intentionally resumable uploads.
struct MultipartAbortGuard {
    abort: Option<BoxFuture<'static, ()>>,
    finish_dispatched: Arc<AtomicBool>,
}

impl MultipartAbortGuard {
    fn new<E>(
        executor: &Arc<E>,
        entry: &TransferEntry,
        handle: &crate::providers::MultipartHandle,
        finish_dispatched: Arc<AtomicBool>,
    ) -> Self
    where
        E: TransferExecutor + Send + Sync + 'static,
    {
        let executor = Arc::clone(executor);
        let entry = entry.clone();
        let handle = handle.clone();
        Self {
            abort: Some(Box::pin(async move {
                executor.multipart_abort(&entry, handle).await;
            })),
            finish_dispatched,
        }
    }
}

impl Drop for MultipartAbortGuard {
    fn drop(&mut self) {
        if self.finish_dispatched.load(Ordering::SeqCst) {
            let _ = self.abort.take();
            return;
        }
        let Some(abort) = self.abort.take() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(abort);
            }
            Err(_) => tracing::warn!(
                "Batch multipart upload dropped without a Tokio runtime; remote cleanup unavailable"
            ),
        }
    }
}

enum SessionLeaseSlot {
    /// No acquire attempted yet.
    Vacant,
    /// Lease held for the multipart file lifecycle.
    Held(#[allow(dead_code)] TransferSessionLease),
    /// Acquire failed; siblings must drain without I/O.
    Failed,
}

/// Per-file counters the batch node runners can attest (DAG-P2-07). Bytes
/// land only on a successful file terminal; retries come from the executor's
/// own attempt metering (first try excluded). Folded into the file's subgraph
/// metrics at the end of [`run_one_batch_file`].
#[derive(Default)]
struct FileMetricCounters {
    bytes: std::sync::atomic::AtomicU64,
    retries: std::sync::atomic::AtomicU32,
    /// A whole-file node has counted this file in the snapshot's `active` and
    /// not yet accounted its terminal. Read only when the graph stops on an
    /// engine fault, which skips the node's own accounting.
    whole_file_active: AtomicBool,
}

/// Run a multi-file batch transfer through the graph engine.
///
/// A drop-in replacement for [`crate::transfer_orchestrator::execute_batch`]:
/// same arguments, same [`TransferBatchResult`].
pub async fn execute_batch_dag<E>(
    sink: Arc<dyn TransferEventSink>,
    batch: TransferBatch,
    executor: Arc<E>,
    cancel: Arc<AtomicBool>,
    progress_observer: Option<ProgressObserver>,
) -> TransferBatchResult
where
    E: TransferExecutor + Send + Sync + 'static,
{
    execute_batch_dag_body(sink, batch, None, executor, cancel, progress_observer, None).await
}

/// Run a batch whose entries arrive while it runs: a folder download whose
/// scan is still listing sends each file as it finds it, and the batch ends
/// once `entries` closes and every file it sent is settled. `batch.entries`
/// are taken first. Totals grow with the entries; the result counts every
/// entry that arrived.
pub async fn execute_batch_dag_live<E>(
    sink: Arc<dyn TransferEventSink>,
    batch: TransferBatch,
    entries: tokio::sync::mpsc::Receiver<TransferEntry>,
    executor: Arc<E>,
    cancel: Arc<AtomicBool>,
    progress_observer: Option<ProgressObserver>,
) -> TransferBatchResult
where
    E: TransferExecutor + Send + Sync + 'static,
{
    execute_batch_dag_body(
        sink,
        batch,
        Some(entries),
        executor,
        cancel,
        progress_observer,
        None,
    )
    .await
}

/// DAG-P2-06: the single construction point for the batch/sync whole-file AIMD
/// controller. It binds learned tuning to `endpoint` under the
/// [`crate::transfer_dag::AdaptiveWorkload::BatchSyncFile`] shape. The registry
/// is a parameter so the wire-level test can inject a fresh instance and assert
/// the key this site records under; production passes the process-global
/// registry via [`crate::transfer_dag::global_profile_registry`].
fn batch_aimd_controller(
    budget: &crate::transfer_dag::TransferBudget,
    provider_type: Option<crate::providers::ProviderType>,
    endpoint: crate::transfer_dag::EndpointIdentity,
    registry: Arc<crate::transfer_dag::AdaptiveProfileRegistry>,
    config: AimdConfig,
) -> Arc<AimdController> {
    use crate::transfer_dag::{AdaptiveProfileKey, AdaptiveWorkload};
    Arc::new(AimdController::from_budget_for_profile(
        budget,
        provider_type,
        AdaptiveProfileKey::new(endpoint, AdaptiveWorkload::BatchSyncFile),
        registry,
        config,
    ))
}

/// Test-only entry that injects a pre-built AIMD controller so probes can
/// assert target decrease without live network or process-global state.
#[cfg(test)]
async fn execute_batch_dag_with_aimd<E>(
    sink: Arc<dyn TransferEventSink>,
    batch: TransferBatch,
    executor: Arc<E>,
    cancel: Arc<AtomicBool>,
    progress_observer: Option<ProgressObserver>,
    aimd: Arc<AimdController>,
) -> TransferBatchResult
where
    E: TransferExecutor + Send + Sync + 'static,
{
    execute_batch_dag_body(
        sink,
        batch,
        None,
        executor,
        cancel,
        progress_observer,
        Some(aimd),
    )
    .await
}

/// The batch body. `live`, when present, keeps feeding entries after
/// `batch.entries`; see [`execute_batch_dag_live`].
async fn execute_batch_dag_body<E>(
    sink: Arc<dyn TransferEventSink>,
    batch: TransferBatch,
    live: Option<tokio::sync::mpsc::Receiver<TransferEntry>>,
    executor: Arc<E>,
    cancel: Arc<AtomicBool>,
    progress_observer: Option<ProgressObserver>,
    aimd_override: Option<Arc<AimdController>>,
) -> TransferBatchResult
where
    E: TransferExecutor + Send + Sync + 'static,
{
    let started_at = Instant::now();
    // DAG-P2-07 (block E): bracket the whole job with a process resource
    // sample. `begin()` is `None` off Linux or when `/proc` is unreadable, so
    // the delta is honestly absent rather than a fabricated zero.
    let resource_guard = crate::proc_stats::ResourceSampleGuard::begin();
    let TransferBatch {
        id,
        display_name,
        direction,
        config,
        entries,
    } = batch;
    let total = entries.len() as u32;
    let dag_direction = match direction {
        DomainTransferDirection::Download => TransferDirection::Download,
        DomainTransferDirection::Upload => TransferDirection::Upload,
    };

    sink.emit_batch_started(serde_json::json!({
        "batch_id": id.clone(),
        "display_name": display_name,
        "direction": direction,
        "total": total,
    }));

    let progress = Arc::new(Mutex::new(BatchProgressSnapshot {
        batch_id: id,
        total,
        bytes_total: entries.iter().map(|entry| entry.size).sum(),
        ..BatchProgressSnapshot::default()
    }));

    // DAG-P1-01/P1-02: consume exactly the executor's runtime capability
    // snapshot for graph shape and budget ceilings.
    let caps: TransferCapabilities = executor.transfer_capabilities();
    // DAG-P2-04: the whole job graph is no longer materialized up front. The
    // known entry list is streamed through a bounded backlog; each file's
    // shaped subgraph is expanded only when it is admitted into the active set
    // (see `run_one_batch_file`), so peak resident nodes stay
    // O(active_file_cap * nodes_per_file), not O(total_files * nodes_per_file).

    let max_concurrent = config.max_concurrent.max(1) as usize;
    let session_pool = Arc::new(executor.session_pool(max_concurrent));
    // DAG-P1-03: expose resolved chunk/disk-read credits from capabilities.
    // DAG-P2-01: borrow the buffer-byte pool from the process-global governor so
    // concurrent batch jobs share one memory cap; slot classes remain per-job.
    let resource_manager = crate::transfer_dag::governor::global()
        .child_manager(config.transfer_budget_for_capabilities(&caps));
    let provider_type = executor.provider_type();

    // DAG-P2-06: seed from / learn into this endpoint's whole-file profile.
    // Skipped entirely when a test injects an explicit controller override.
    let aimd = match aimd_override {
        Some(aimd) => aimd,
        None => {
            let endpoint = executor.endpoint_identity().await;
            batch_aimd_controller(
                &resource_manager.budget(),
                provider_type,
                endpoint,
                crate::transfer_dag::global_profile_registry(),
                AimdConfig::runtime(),
            )
        }
    };

    let store = Arc::new(BatchEntries::new(entries));

    // Everything shared across the whole batch. Only a file's subgraph, its
    // node bindings, and its multipart runtime are built fresh on admission.
    let ctx = Arc::new(BatchStreamContext {
        sink: Arc::clone(&sink),
        executor: Arc::clone(&executor),
        cancel: Arc::clone(&cancel),
        progress: Arc::clone(&progress),
        progress_observer,
        entries: Arc::clone(&store),
        session_pool,
        resource_manager,
        aimd,
        caps,
        dag_direction,
    });

    let streaming_config = batch_streaming_config(&config, &ctx.caps);
    // DAG-P2-07 (block C, job-level attribution): the owning TTFB guard wraps
    // the whole frontier, so every per-file subgraph's execute_dag nests and
    // each real HTTP first-byte sample is counted exactly once for the job
    // (per-file subgraph metrics report ttfb_samples == 0). Folded below.
    let ttfb_guard = crate::transfer_dag::ttfb::TtfbRecorder::install();
    let mut streaming_summary = match live {
        // Stream the known entry list through a bounded backlog and a bounded
        // active set. A file's transfer subgraph exists only while it is
        // admitted.
        None => {
            let known = store.snapshot();
            let groups = Arc::new(crate::transfer_bulk::plan_groups(&known, executor.as_ref()));
            let source = BatchGroupsWorkSource {
                entries: Arc::new(known),
                groups: Arc::clone(&groups),
                direction: dag_direction,
                next: 0,
            };
            crate::transfer_dag::run_streaming(source, streaming_config, move |item, admission| {
                let ctx = Arc::clone(&ctx);
                let group = groups[item.index].clone();
                async move {
                    if group.len() > 1 {
                        run_bulk_batch_group(group, admission, ctx).await
                    } else {
                        let mut item = item;
                        item.index = group[0];
                        run_one_batch_file(item, admission, ctx).await
                    }
                }
            })
            .await
        }
        // Entries still arriving go one file at a time: a native bulk plans
        // its groups over the whole list, so a caller with a bulk-capable
        // executor runs the known-list path instead.
        Some(rx) => {
            let source = BatchLiveWorkSource {
                store: Arc::clone(&store),
                rx,
                progress: Arc::clone(&progress),
                cancel: Arc::clone(&cancel),
                direction: dag_direction,
                next: 0,
            };
            crate::transfer_dag::run_streaming(source, streaming_config, move |item, admission| {
                run_one_batch_file(item, admission, Arc::clone(&ctx))
            })
            .await
        }
    };
    let (ttfb_nanos, ttfb_samples) = ttfb_guard.totals();
    drop(ttfb_guard);
    streaming_summary.metrics.ttfb_nanos_total = streaming_summary
        .metrics
        .ttfb_nanos_total
        .saturating_add(ttfb_nanos);
    streaming_summary.metrics.ttfb_samples = streaming_summary
        .metrics
        .ttfb_samples
        .saturating_add(u32::try_from(ttfb_samples).unwrap_or(u32::MAX));
    // The frontier's fold keeps the max of per-file `slot_peak`, which is 1
    // for a whole file whatever ran beside it. The job-level value is the
    // most files that held a transfer session together (#591).
    streaming_summary.metrics.slot_peak = progress.lock().await.peak_active;
    let cancelled = cancel.load(Ordering::Relaxed) || executor.is_transfer_cancelled();

    // DAG-P2-07 (block E): the frontier folded every per-file subgraph metrics
    // into one job-level total. Combine it with the wall clock and the process
    // resource bracket into the single engine-level stats source, then surface
    // it on the result (CLI reads it in-band), publish it for the MCP accessor,
    // and emit the one GUI job-end event. This replaces the former
    // diagnostics-only `tracing::debug` of the job totals. The wall clock is
    // sampled once and reused for the result's `duration_ms`.
    let wall_clock = started_at.elapsed();
    let mut engine_stats = EngineTransferStats::from_job(
        streaming_summary.metrics.clone(),
        wall_clock.as_millis() as u64,
        resource_guard.and_then(|g| g.finish()),
    );
    // The stats are still published/emitted on a cancelled job (the data is
    // real), now labeled so consumers can tell a torn-down job from a
    // completed one.
    engine_stats.cancelled = cancelled;
    crate::transfer_dag::engine_stats::publish(engine_stats.clone());
    // The `transfer_engine_stats` GUI event is batch-only for now: the sync
    // runner sees only a `SyncProgressSink`, which has no transfer-event
    // plumbing, so sync stats travel in-band on the `SyncReport` and through
    // the MCP store.
    sink.emit_engine_stats(&engine_stats);

    let snapshot = progress.lock().await.clone();
    let batch_result = TransferBatchResult {
        completed: snapshot.completed,
        skipped: snapshot.skipped,
        failed: snapshot.failed,
        total: snapshot.total,
        cancelled,
        duration_ms: wall_clock.as_millis() as u64,
        engine_stats: Some(engine_stats),
    };

    sink.emit_batch_completed(&batch_result);

    batch_result
}

/// State shared across every file of one streaming batch run. Cloned (Arc) into
/// each admitted file's execution; the file-specific subgraph, node bindings,
/// and multipart runtime are built per file in [`run_one_batch_file`].
struct BatchStreamContext<E> {
    sink: Arc<dyn TransferEventSink>,
    executor: Arc<E>,
    cancel: Arc<AtomicBool>,
    progress: Arc<Mutex<BatchProgressSnapshot>>,
    progress_observer: Option<ProgressObserver>,
    entries: Arc<BatchEntries>,
    session_pool: Arc<TransferSessionPoolHandle>,
    resource_manager: TransferResourceManager,
    aimd: Arc<AimdController>,
    caps: TransferCapabilities,
    dag_direction: TransferDirection,
}

/// A lazy [`WorkSource`] over a known batch entry list. It yields one work item
/// per entry on demand, so the frontier never allocates a second O(total_files)
/// vector alongside the caller's entries.
#[cfg(test)]
struct BatchEntriesWorkSource {
    entries: Arc<Vec<TransferEntry>>,
    direction: TransferDirection,
    next: usize,
}

#[async_trait]
#[cfg(test)]
impl WorkSource for BatchEntriesWorkSource {
    async fn next_item(&mut self) -> Option<TransferWorkItem> {
        let index = self.next;
        let entry = self.entries.get(index)?;
        self.next += 1;
        Some(TransferWorkItem::new(
            entry.id.clone(),
            index,
            entry.size,
            self.direction,
        ))
    }

    fn known_total(&self) -> Option<usize> {
        Some(self.entries.len())
    }
}

/// The entries of one batch, by index. A live batch appends as its entries
/// arrive; a file reads its own entry once admitted.
struct BatchEntries(std::sync::RwLock<Vec<TransferEntry>>);

impl BatchEntries {
    fn new(entries: Vec<TransferEntry>) -> Self {
        Self(std::sync::RwLock::new(entries))
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Vec<TransferEntry>> {
        self.0
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn get(&self, index: usize) -> TransferEntry {
        self.read()[index].clone()
    }

    fn snapshot(&self) -> Vec<TransferEntry> {
        self.read().clone()
    }

    /// Appends `entry`; returns its index.
    fn push(&self, entry: TransferEntry) -> usize {
        let mut entries = self
            .0
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.push(entry);
        entries.len() - 1
    }

    fn len(&self) -> usize {
        self.read().len()
    }
}

/// A [`WorkSource`] over the entries a batch already has, then over the ones
/// still arriving on `rx`. Each arrival joins the store and the batch totals
/// before it is handed to the frontier. A stop ends the source at once, even
/// while the sender is still open.
struct BatchLiveWorkSource {
    store: Arc<BatchEntries>,
    rx: tokio::sync::mpsc::Receiver<TransferEntry>,
    progress: Arc<Mutex<BatchProgressSnapshot>>,
    cancel: Arc<AtomicBool>,
    direction: TransferDirection,
    next: usize,
}

#[async_trait]
impl WorkSource for BatchLiveWorkSource {
    async fn next_item(&mut self) -> Option<TransferWorkItem> {
        if self.next >= self.store.len() {
            let entry = loop {
                if self.cancel.load(Ordering::Relaxed) {
                    return None;
                }
                tokio::select! {
                    received = self.rx.recv() => break received?,
                    _ = tokio::time::sleep(LIVE_SOURCE_STOP_POLL) => {}
                }
            };
            {
                let mut progress = self.progress.lock().await;
                progress.total = progress.total.saturating_add(1);
                progress.bytes_total = progress.bytes_total.saturating_add(entry.size);
            }
            self.store.push(entry);
        }
        let index = self.next;
        let entry = self.store.get(index);
        self.next += 1;
        Some(TransferWorkItem::new(
            entry.id,
            index,
            entry.size,
            self.direction,
        ))
    }
}

/// How often a live source waiting for its next entry looks at the stop flag.
const LIVE_SOURCE_STOP_POLL: Duration = Duration::from_millis(50);

/// Native bulks are one wire work unit in the same bounded DAG frontier.
/// They retain file-level identities/results, with one session/governor lease
/// held for the native invocation. No future command can touch queued groups.
struct BatchGroupsWorkSource {
    entries: Arc<Vec<TransferEntry>>,
    groups: Arc<crate::transfer_bulk::BulkGroups>,
    direction: TransferDirection,
    next: usize,
}

#[async_trait]
impl WorkSource for BatchGroupsWorkSource {
    async fn next_item(&mut self) -> Option<TransferWorkItem> {
        let index = self.next;
        let group = self.groups.get(index)?;
        self.next += 1;
        let size = group.iter().map(|&i| self.entries[i].size).sum();
        Some(TransferWorkItem::new(
            self.entries[group[0]].id.clone(),
            index,
            size,
            self.direction,
        ))
    }
    fn known_total(&self) -> Option<usize> {
        Some(self.groups.len())
    }
}

async fn run_bulk_batch_group<E>(
    indices: Vec<usize>,
    mut admission: FileAdmission,
    ctx: Arc<BatchStreamContext<E>>,
) -> TransferDagMetrics
where
    E: TransferExecutor + Send + Sync + 'static,
{
    if ctx.cancel.load(Ordering::Relaxed) || ctx.executor.is_transfer_cancelled() {
        return TransferDagMetrics::default();
    }
    let group = Arc::new(
        indices
            .iter()
            .map(|&i| ctx.entries.get(i))
            .collect::<Vec<_>>(),
    );
    let shaped = TransferDagBuilder::single_file(ctx.dag_direction);
    admission.materialize_nodes(shaped.dag.nodes().len());
    let settled = Arc::new(std::sync::Mutex::new(vec![false; group.len()]));
    let active = Arc::new(AtomicBool::new(false));
    let bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let runner: Arc<dyn DagNodeRunner> = {
        let ctx = Arc::clone(&ctx);
        let group = Arc::clone(&group);
        let settled = Arc::clone(&settled);
        let active = Arc::clone(&active);
        let bytes = Arc::clone(&bytes);
        Arc::new(move |node: TransferNode| -> NodeFuture {
            let ctx = Arc::clone(&ctx);
            let group = Arc::clone(&group);
            let settled = Arc::clone(&settled);
            let active = Arc::clone(&active);
            let bytes = Arc::clone(&bytes);
            Box::pin(async move {
                if !matches!(
                    node.kind,
                    TransferNodeKind::UploadFile | TransferNodeKind::DownloadFile
                ) {
                    return NodeOutcome::Completed;
                }
                if ctx.cancel.load(Ordering::Relaxed) || ctx.executor.is_transfer_cancelled() {
                    return NodeOutcome::Completed;
                }
                let endpoint = ctx.executor.endpoint_identity().await;
                let disks: Vec<_> = group
                    .iter()
                    .flat_map(|entry| match ctx.dag_direction {
                        TransferDirection::Upload => {
                            vec![DiskLeaseRequest::read(entry.local_path.clone())]
                        }
                        TransferDirection::Download => {
                            crate::providers::multi_thread::download_job_disk_requests(
                                std::path::Path::new(&entry.local_path),
                            )
                        }
                    })
                    .collect();
                let leases = acquire_session_then_job(
                    &ctx.session_pool,
                    &crate::transfer_dag::governor::global(),
                    endpoint,
                    disks,
                    || ctx.cancel.load(Ordering::Relaxed) || ctx.executor.is_transfer_cancelled(),
                )
                .await;
                let outcomes = match leases {
                    Ok(None) => return NodeOutcome::Completed,
                    Ok(Some((session, _job))) => {
                        {
                            let mut progress = ctx.progress.lock().await;
                            // Peak sessions remains physical (one native call),
                            // while active is the number of submitted files.
                            mark_file_active(&mut progress);
                            progress.active =
                                progress.active.saturating_add((group.len() - 1) as u32);
                        }
                        active.store(true, Ordering::Release);
                        // Keep _job alive across the full wire call.
                        ctx.executor
                            .execute_bulk_with_session(
                                group.as_ref().clone(),
                                session,
                                Arc::clone(&ctx.cancel),
                            )
                            .await
                    }
                    Err(error) => group
                        .iter()
                        .map(|entry| {
                            let failure = TransferFailure::new(
                                TransferFailureKind::Unknown,
                                format!("Transfer session acquisition failed: {error}"),
                                false,
                            );
                            emit_checkout_failure(
                                ctx.sink.as_ref(),
                                entry,
                                ctx.dag_direction,
                                &failure,
                            );
                            TransferOutcome::Failed(failure)
                        })
                        .collect(),
                };
                let mut node_outcome = NodeOutcome::Completed;
                let was_active = active.load(Ordering::Acquire);
                for (index, entry) in group.iter().enumerate() {
                    let outcome = outcomes.get(index).cloned().unwrap_or_else(|| {
                        TransferOutcome::Failed(TransferFailure::new(
                            TransferFailureKind::Unknown,
                            "Bulk executor returned incomplete outcomes; destination state unknown",
                            false,
                        ))
                    });
                    if let TransferOutcome::Failed(_) = &outcome {
                        node_outcome = node_outcome_for_file_result(&outcome);
                    }
                    let success_bytes = if matches!(outcome, TransferOutcome::Success) {
                        entry.size
                    } else {
                        0
                    };
                    bytes.fetch_add(success_bytes, Ordering::Relaxed);
                    ctx.executor.take_transfer_attempts(&entry.id);
                    account_outcome(
                        &ctx.progress,
                        &ctx.sink,
                        ctx.progress_observer.as_ref(),
                        outcome,
                        success_bytes,
                        was_active,
                    )
                    .await;
                    settled.lock().expect("bulk settlement poisoned")[index] = true;
                }
                active.store(false, Ordering::Release);
                node_outcome
            })
        })
    };
    let observer = Arc::new(crate::transfer_dag::observer::CollectingDagObserver::default());
    let mut metrics = match execute_dag(
        &shaped.dag,
        &ctx.resource_manager,
        runner,
        Arc::clone(&observer) as Arc<dyn DagObserver>,
        Some(Arc::clone(&ctx.aimd)),
    )
    .await
    {
        Ok(summary) => summary.metrics,
        Err(error) => {
            for (index, entry) in group.iter().enumerate() {
                if settled.lock().expect("bulk settlement poisoned")[index] {
                    continue;
                }
                let failure = TransferFailure::new(
                    TransferFailureKind::Unknown,
                    format!("Bulk graph stopped; destination state unknown: {error}"),
                    false,
                );
                crate::transfer_bulk::emit_event(
                    ctx.sink.as_ref(),
                    entry,
                    ctx.dag_direction == TransferDirection::Upload,
                    "file_error",
                    Some(&failure),
                );
                account_outcome(
                    &ctx.progress,
                    &ctx.sink,
                    ctx.progress_observer.as_ref(),
                    TransferOutcome::Failed(failure),
                    0,
                    active.load(Ordering::Acquire),
                )
                .await;
            }
            observer.metrics()
        }
    };
    let moved = bytes.load(Ordering::Relaxed);
    metrics.logical_bytes = moved;
    metrics.wire_bytes = moved;
    metrics.bytes_transferred = moved;
    if ctx.dag_direction == TransferDirection::Download {
        metrics.local_payload_bytes = moved;
    }
    metrics
}

/// DAG-P2-04: map batch config + capabilities to the streaming frontier bounds.
///
/// The backlog cap honors the CLI `--max-backlog` knob (`config.max_backlog`).
/// The active-file window saturates the resolved file-slot budget with a small
/// pipeline headroom for structural prefix nodes (discover/acquire are free
/// no-ops, so a large fixed floor would only multiply idle multipart graphs).
/// A ceiling of [`DEFAULT_ACTIVE_FILE_WINDOW`](crate::transfer_dag::DEFAULT_ACTIVE_FILE_WINDOW)
/// (or `file_slots` when higher) keeps peak materialization bounded.
fn batch_streaming_config(
    config: &TransferBatchConfig,
    caps: &TransferCapabilities,
) -> StreamingConfig {
    let file_slots = config
        .transfer_budget_for_capabilities(caps)
        .file_slots
        .max(1) as usize;
    StreamingConfig::for_file_slots(file_slots, config.max_backlog).with_admission(config.schedule)
}

/// Observe the local file of a multipart upload at admission, before any part
/// is read. The parts are cut from the scan's `entry.size`, so a file that no
/// longer has that size (grown or shrunk since the scan) is refused rather than
/// uploaded truncated or padded; the next scan plans it again.
async fn observe_multipart_source(
    entry: &TransferEntry,
) -> Result<crate::providers::upload_source::UploadSource, TransferFailure> {
    let refused = |message: String| TransferFailure {
        kind: TransferFailureKind::LocalIo,
        message,
        retryable: false,
        retry_after_secs: None,
    };
    let source = crate::providers::upload_source::UploadSource::observe(&entry.local_path)
        .await
        .map_err(|e| {
            refused(format!(
                "multipart upload: {} cannot be read before its parts are: {e}",
                entry.local_path
            ))
        })?;
    if source.size() != entry.size {
        return Err(refused(format!(
            "multipart upload: {} has {} bytes but its parts were planned for {} bytes; nothing was sent",
            entry.local_path,
            source.size(),
            entry.size
        )));
    }
    Ok(source)
}

/// Account `entry` as failed with `failure` before its subgraph runs: the
/// executor reports the file error and the batch progress counts one failure.
async fn fail_before_graph<E>(
    ctx: &BatchStreamContext<E>,
    entry: &TransferEntry,
    failure: TransferFailure,
) where
    E: TransferExecutor + Send + Sync + 'static,
{
    ctx.executor.multipart_emit_file_error(entry, &failure);
    let snapshot_clone = {
        let mut snapshot = ctx.progress.lock().await;
        snapshot.failed += 1;
        snapshot.clone()
    };
    ctx.sink.emit_batch_progress(&snapshot_clone);
    if let Some(observer) = ctx.progress_observer.as_ref() {
        observer(snapshot_clone);
    }
}

/// Execute one admitted batch file: expand its shaped subgraph template, bind
/// the shared node runners to this single entry, and run it through
/// [`execute_dag`] with the batch-wide resource manager, AIMD controller, and
/// session pool. The subgraph is dropped when this returns, so peak resident
/// nodes stay `O(active_file_cap * nodes_per_file)`.
///
/// Behavioral parity with the former single-graph path is preserved because the
/// per-node work is the same `run_whole_file_node` / `run_multipart_part_node` /
/// `run_multipart_commit_node`, bound here to a one-element entry slice.
///
/// Returns this file's metrics (executor timing plus runner-attested bytes and
/// retries) so the streaming frontier can fold them into the job-level total;
/// a file that never reaches the graph contributes zero.
async fn run_one_batch_file<E>(
    item: TransferWorkItem,
    mut admission: FileAdmission,
    ctx: Arc<BatchStreamContext<E>>,
) -> TransferDagMetrics
where
    E: TransferExecutor + Send + Sync + 'static,
{
    // Cancel mid-batch: do not expand or run remaining files. In-flight files
    // still observe the flag inside their node runners (legacy accounting).
    if ctx.cancel.load(Ordering::Relaxed) || ctx.executor.is_transfer_cancelled() {
        return TransferDagMetrics::default();
    }

    let entry = ctx.entries.get(item.index);

    // Expand the file subgraph template only now, on admission.
    let shaped = TransferDagBuilder::shaped_file(ctx.dag_direction, &ctx.caps, entry.size);
    admission.materialize_nodes(shaped.dag.nodes().len());

    let is_multipart = shaped.transfer.len() > 1;

    // Preflight: a multipart-shaped file without a wire contract fails closed
    // exactly once (same contract as the former pre-graph preflight); no
    // transfer nodes run for it.
    if is_multipart && !ctx.executor.supports_multipart_wire() {
        fail_before_graph(&ctx, &entry, unsupported_multipart_failure()).await;
        return TransferDagMetrics::default();
    }

    // A multipart file reads its parts at their offsets concurrently, so the
    // complete is checked against the file as it is now, before any part is
    // read. A file that cannot be observed, or no longer has the size its
    // parts are cut for, fails here, before a session or a part is spent on
    // it.
    let multipart_source = if is_multipart {
        match observe_multipart_source(&entry).await {
            Ok(source) => Some(source),
            Err(failure) => {
                fail_before_graph(&ctx, &entry, failure).await;
                return TransferDagMetrics::default();
            }
        }
    } else {
        None
    };

    // Bind this subgraph's local node ids to the single admitted entry (index 0
    // of a one-element slice), so the shared node runners are reused verbatim
    // without an O(total_files) side array.
    let entries_one: Arc<Vec<TransferEntry>> = Arc::new(vec![entry.clone()]);
    let mut node_to_entry: HashMap<usize, usize> = HashMap::new();
    for &node_id in &shaped.transfer {
        node_to_entry.insert(node_id, 0);
    }
    let multipart_runtime: Option<Arc<MultipartFileRuntime>> =
        if let Some(source) = multipart_source {
            let profile = TransferGraphProfile::resolve(ctx.dag_direction, &ctx.caps, entry.size);
            let layout = MultipartLayout::from_profile(
                entry.size,
                profile.upload_parts,
                profile.preferred_chunk_size,
                &entry.local_path,
            );
            let node_to_part: HashMap<usize, u32> = shaped
                .transfer
                .iter()
                .enumerate()
                .map(|(idx, node_id)| (*node_id, (idx + 1) as u32))
                .collect();
            debug_assert_eq!(layout.total_size, source.size());
            let state = MultipartFileState::new(layout, node_to_part);
            node_to_entry.insert(shaped.acquire, 0);
            node_to_entry.insert(shaped.commit, 0);
            Some(Arc::new(MultipartFileRuntime {
                state,
                session_lease: Mutex::new(SessionLeaseSlot::Vacant),
                governor_lease: Mutex::new(None),
                abort_guard: std::sync::Mutex::new(None),
                finish_dispatched: Arc::new(AtomicBool::new(false)),
                source,
            }))
        } else {
            None
        };

    let node_to_entry = Arc::new(node_to_entry);
    let multipart_runtimes: Arc<Vec<Option<Arc<MultipartFileRuntime>>>> =
        Arc::new(vec![multipart_runtime]);
    // No preflight entries reach the graph (handled above), so this stays empty.
    let preflight_failed = Arc::new(std::sync::Mutex::new(
        std::collections::HashSet::<usize>::new(),
    ));
    let file_counters = Arc::new(FileMetricCounters::default());

    let runner: Arc<dyn DagNodeRunner> = {
        let sink = Arc::clone(&ctx.sink);
        let executor = Arc::clone(&ctx.executor);
        let cancel = Arc::clone(&ctx.cancel);
        let progress = Arc::clone(&ctx.progress);
        let progress_observer = ctx.progress_observer.clone();
        let entries = Arc::clone(&entries_one);
        let node_to_entry = Arc::clone(&node_to_entry);
        let session_pool = Arc::clone(&ctx.session_pool);
        let multipart_runtimes = Arc::clone(&multipart_runtimes);
        let preflight_failed = Arc::clone(&preflight_failed);
        let file_counters = Arc::clone(&file_counters);
        // Same process governor both file shapes acquire, session lease first.
        let governor = crate::transfer_dag::governor::global();
        Arc::new(move |node: TransferNode| -> NodeFuture {
            let sink = Arc::clone(&sink);
            let executor = Arc::clone(&executor);
            let cancel = Arc::clone(&cancel);
            let progress = Arc::clone(&progress);
            let progress_observer = progress_observer.clone();
            let entries = Arc::clone(&entries);
            let node_to_entry = Arc::clone(&node_to_entry);
            let session_pool = Arc::clone(&session_pool);
            let multipart_runtimes = Arc::clone(&multipart_runtimes);
            let preflight_failed = Arc::clone(&preflight_failed);
            let file_counters = Arc::clone(&file_counters);
            let governor = Arc::clone(&governor);
            Box::pin(async move {
                match node.kind {
                    TransferNodeKind::AcquireResource => {
                        let Some(&index) = node_to_entry.get(&node.id) else {
                            return NodeOutcome::Completed;
                        };
                        let Some(runtime) = multipart_runtimes[index].as_ref() else {
                            return NodeOutcome::Completed;
                        };
                        acquire_multipart_file(
                            runtime,
                            &entries[index],
                            &executor,
                            &cancel,
                            &session_pool,
                            &progress,
                            &governor,
                        )
                        .await
                    }
                    TransferNodeKind::DownloadFile | TransferNodeKind::UploadFile => {
                        let direction = match node.kind {
                            TransferNodeKind::DownloadFile => TransferDirection::Download,
                            TransferNodeKind::UploadFile => TransferDirection::Upload,
                            _ => unreachable!("whole-file branch has one of two kinds"),
                        };
                        run_whole_file_node(
                            node.id,
                            direction,
                            &node_to_entry,
                            &entries,
                            &executor,
                            &cancel,
                            &session_pool,
                            &governor,
                            &progress,
                            &sink,
                            progress_observer.as_ref(),
                            &file_counters,
                        )
                        .await
                    }
                    TransferNodeKind::UploadPart => {
                        run_multipart_part_node(
                            node.id,
                            &node_to_entry,
                            &entries,
                            &multipart_runtimes,
                            &preflight_failed,
                            &executor,
                            &cancel,
                        )
                        .await
                    }
                    TransferNodeKind::CommitTemp => {
                        run_multipart_commit_node(
                            node.id,
                            &node_to_entry,
                            &entries,
                            &multipart_runtimes,
                            &preflight_failed,
                            &executor,
                            &cancel,
                            &progress,
                            &sink,
                            progress_observer.as_ref(),
                            &file_counters,
                        )
                        .await
                    }
                    // Structural anchors: discover / verify / preserve / emit.
                    _ => NodeOutcome::Completed,
                }
            })
        })
    };

    let observer = Arc::new(crate::transfer_dag::observer::CollectingDagObserver::default());
    let mut metrics = match execute_dag(
        &shaped.dag,
        &ctx.resource_manager,
        runner,
        Arc::clone(&observer) as Arc<dyn DagObserver>,
        Some(Arc::clone(&ctx.aimd)),
    )
    .await
    {
        Ok(summary) => summary.metrics,
        Err(error) => {
            tracing::warn!("Batch transfer file graph stopped early: {}", error);
            // An engine fault (a panicked node task, a stuck scheduler) never
            // reaches the terminal node that would have accounted the file.
            settle_file_after_graph_fault(
                &ctx,
                &entry,
                multipart_runtimes[0].as_deref(),
                &file_counters,
                &error,
            )
            .await;
            // The executor's single finalize still ran for a graph that
            // entered the scheduling loop: keep the partial wait/run/slot_peak
            // the file measured instead of dropping them with its bytes.
            observer.metrics()
        }
    };

    // Fold runner-attested totals into the executor's timing metrics. Byte
    // semantics are directional (upload moves no local payload; a download
    // materializes the whole object locally).
    let bytes = file_counters.bytes.load(Ordering::Relaxed);
    metrics.logical_bytes = metrics.logical_bytes.saturating_add(bytes);
    metrics.wire_bytes = metrics.wire_bytes.saturating_add(bytes);
    if ctx.dag_direction == TransferDirection::Download {
        metrics.local_payload_bytes = metrics.local_payload_bytes.saturating_add(bytes);
    }
    metrics.bytes_transferred = metrics.bytes_transferred.saturating_add(bytes);
    metrics.retries = metrics
        .retries
        .saturating_add(file_counters.retries.load(Ordering::Relaxed));
    metrics
}

/// How often a pending checkout looks at the stop flag.
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Stays pending until `is_cancelled` is true, then completes with `false`.
async fn wait_until_cancelled(is_cancelled: impl Fn() -> bool) -> bool {
    loop {
        if is_cancelled() {
            return false;
        }
        tokio::time::sleep(CANCEL_POLL_INTERVAL).await;
    }
}

/// Session lease, then the governor job.
///
/// Whole-file and multipart nodes both come through here, so the two gates
/// are always taken in one order. `is_cancelled` stays pending while the file
/// should run. A stop drops the in-flight checkout, or the session just taken,
/// and no governor job is acquired.
async fn acquire_session_then_job(
    session_pool: &crate::transfer_dag::TransferSessionPoolHandle,
    governor: &crate::transfer_dag::GlobalTransferGovernor,
    endpoint: crate::transfer_dag::EndpointIdentity,
    disk_requests: impl IntoIterator<Item = DiskLeaseRequest>,
    is_cancelled: impl Fn() -> bool,
) -> Result<
    Option<(
        crate::transfer_dag::TransferSessionLease,
        crate::transfer_dag::GovernorJobLease,
    )>,
    crate::transfer_dag::SessionPoolError,
> {
    // The waiter is pending across a long checkout, so Stop does not sit
    // through every timeout retry. The check after a successful checkout
    // closes the gap while that waiter is asleep.
    let mut acquire_fut = std::pin::pin!(session_pool.acquire());
    let mut wanted_fut = std::pin::pin!(wait_until_cancelled(&is_cancelled));
    let session = tokio::select! {
        biased;
        wanted = &mut wanted_fut => {
            if !wanted {
                return Ok(None);
            }
            acquire_fut.await?
        }
        result = &mut acquire_fut => result?,
    };
    if is_cancelled() {
        return Ok(None);
    }
    let job = governor
        .acquire_job(endpoint, TransferPriority::Background, disk_requests)
        .await;
    Ok(Some((session, job)))
}

/// The executor never runs when checkout fails, so the per-file pair is emitted here.
fn emit_checkout_failure(
    sink: &dyn TransferEventSink,
    entry: &TransferEntry,
    direction: TransferDirection,
    failure: &TransferFailure,
) {
    let direction = match direction {
        TransferDirection::Upload => "upload",
        TransferDirection::Download => "download",
    };
    let verb = if direction == "download" {
        "Downloading"
    } else {
        "Uploading"
    };
    sink.emit_transfer_event(crate::TransferEvent {
        event_type: "file_start".to_string(),
        transfer_id: entry.id.clone(),
        filename: entry.display_name.clone(),
        direction: direction.to_string(),
        message: Some(format!("{verb}: {}", entry.remote_path)),
        progress: Some(crate::TransferProgress {
            transfer_id: entry.id.clone(),
            filename: entry.display_name.clone(),
            transferred: 0,
            total: entry.size,
            percentage: 0,
            speed_bps: 0,
            eta_seconds: 0,
            direction: direction.to_string(),
            total_files: None,
            path: None,
        }),
        path: Some(entry.remote_path.clone()),
        delta_stats: None,
        fallback_reason: None,
    });
    sink.emit_transfer_event(crate::TransferEvent {
        event_type: "file_error".to_string(),
        transfer_id: entry.id.clone(),
        filename: entry.display_name.clone(),
        direction: direction.to_string(),
        message: Some(failure.message.clone()),
        progress: None,
        path: Some(entry.remote_path.clone()),
        delta_stats: None,
        fallback_reason: None,
    });
}

#[allow(clippy::too_many_arguments)]
async fn run_whole_file_node<E>(
    node_id: usize,
    direction: TransferDirection,
    node_to_entry: &HashMap<usize, usize>,
    entries: &[crate::transfer_domain::TransferEntry],
    executor: &Arc<E>,
    cancel: &AtomicBool,
    session_pool: &crate::transfer_dag::TransferSessionPoolHandle,
    governor: &crate::transfer_dag::GlobalTransferGovernor,
    progress: &Mutex<BatchProgressSnapshot>,
    sink: &Arc<dyn TransferEventSink>,
    progress_observer: Option<&ProgressObserver>,
    file_counters: &FileMetricCounters,
) -> NodeOutcome
where
    E: TransferExecutor + Send + Sync + 'static,
{
    let Some(&entry_index) = node_to_entry.get(&node_id) else {
        return NodeOutcome::Completed;
    };
    let entry = entries[entry_index].clone();

    if cancel.load(Ordering::Relaxed) {
        return NodeOutcome::Completed;
    }

    let endpoint = executor.endpoint_identity().await;
    // A download also names the segmented sibling. Identity follows a symlink,
    // and that sibling can be another device. Same device collapses to one slot.
    let disk_requests = match direction {
        TransferDirection::Upload => vec![DiskLeaseRequest::read(entry.local_path.clone())],
        TransferDirection::Download => crate::providers::multi_thread::download_job_disk_requests(
            std::path::Path::new(&entry.local_path),
        ),
    };
    // Batches are background work. The endpoint and local-device permits are
    // held only while this file's session is active, preserving file-level
    // parallelism across different endpoints and disks.
    let (session_lease, _job_lease) =
        match acquire_session_then_job(session_pool, governor, endpoint, disk_requests, || {
            cancel.load(Ordering::Relaxed)
        })
        .await
        {
            Ok(Some(leases)) => leases,
            Ok(None) => return NodeOutcome::Completed,
            Err(error) => {
                tracing::warn!("Transfer session acquisition failed: {}", error);
                // Session-pool acquire failure is visible and non-fatal, but never
                // congestion (Unknown kind → no AIMD decrease).
                let failure = TransferFailure::new(
                    TransferFailureKind::Unknown,
                    format!("Transfer session acquisition failed: {error}"),
                    true,
                );
                emit_checkout_failure(sink.as_ref(), &entry, direction, &failure);
                // Not counted in `active` yet (that happens once the session and
                // the job lease are held), so there is nothing to take back.
                account_outcome(
                    progress,
                    sink,
                    progress_observer,
                    TransferOutcome::Failed(failure.clone()),
                    0,
                    false,
                )
                .await;
                return node_outcome_for_file_result(&TransferOutcome::Failed(failure));
            }
        };

    mark_file_active(&mut *progress.lock().await);
    file_counters
        .whole_file_active
        .store(true, Ordering::Release);

    let outcome = executor
        .execute_with_session(entry.clone(), session_lease)
        .await;

    // Consume the executor's attempt metering (first try excluded => actual
    // retries). Unmetered executors honestly contribute zero.
    if let Some(attempts) = executor.take_transfer_attempts(&entry.id) {
        file_counters
            .retries
            .fetch_add(attempts.saturating_sub(1), Ordering::Relaxed);
    }
    let bytes = match &outcome {
        TransferOutcome::Success => entry.size,
        _ => 0,
    };
    if bytes > 0 {
        file_counters.bytes.fetch_add(bytes, Ordering::Relaxed);
    }
    // Exactly-once snapshot/event accounting, then the typed node outcome so
    // DAG/AIMD see the file terminal without aborting the batch graph.
    let node_outcome = node_outcome_for_file_result(&outcome);
    file_counters
        .whole_file_active
        .store(false, Ordering::Release);
    account_outcome(progress, sink, progress_observer, outcome, bytes, true).await;
    node_outcome
}

/// Settle a file whose subgraph stopped on an engine fault (a panicked node
/// task, a stuck scheduler). Such a stop skips the file's terminal node, so
/// without this a begun multipart upload stays open on the server, the file
/// stays in the snapshot's `active` count and the batch result never counts
/// it. A file its own terminal node already accounted is left alone; a file
/// that never started stays unaccounted, as a file stopped before its start
/// does.
async fn settle_file_after_graph_fault<E>(
    ctx: &BatchStreamContext<E>,
    entry: &TransferEntry,
    multipart: Option<&MultipartFileRuntime>,
    file_counters: &FileMetricCounters,
    error: &crate::transfer_dag::executor::DagExecutionError,
) where
    E: TransferExecutor + Send + Sync + 'static,
{
    let fault = TransferFailure::new(
        TransferFailureKind::Unknown,
        format!("Transfer stopped by an engine fault: {error}"),
        false,
    );
    let Some(runtime) = multipart else {
        if file_counters
            .whole_file_active
            .swap(false, Ordering::AcqRel)
        {
            account_outcome(
                &ctx.progress,
                &ctx.sink,
                ctx.progress_observer.as_ref(),
                TransferOutcome::Failed(fault),
                0,
                true,
            )
            .await;
        }
        return;
    };

    let state = &runtime.state;
    abort_multipart_file(&ctx.executor, entry, runtime).await;
    let lease_was_held = {
        let mut slot = runtime.session_lease.lock().await;
        let held = matches!(*slot, SessionLeaseSlot::Held(_));
        *slot = SessionLeaseSlot::Vacant;
        held
    };
    *runtime.governor_lease.lock().await = None;
    // Same rule as CommitTemp: a file that holds its session, or that already
    // recorded a failure, has started and is accounted exactly once.
    if (lease_was_held || state.has_failure().await) && state.claim_account() {
        let failure = state.take_first_failure().await.unwrap_or(fault);
        ctx.executor.multipart_emit_file_error(entry, &failure);
        account_outcome(
            &ctx.progress,
            &ctx.sink,
            ctx.progress_observer.as_ref(),
            TransferOutcome::Failed(failure),
            0,
            lease_was_held,
        )
        .await;
    }
}

/// Whether a multipart node must stop (#591).
///
/// `cancel` is the batch flag: "start no further file". It stops a file whose
/// multipart session has not begun yet. A begun file is in flight, and like a
/// single-shot file in flight it only stops on a hard cancel, which reaches
/// the executor (`is_transfer_cancelled`: the token every caller cancels on a
/// hard stop). Without this split the GUI's first Stop, which promises the
/// files in flight finish, aborted a large S3/B2/Azure upload part-way.
fn multipart_should_stop(cancel: &AtomicBool, hard_cancelled: bool, begun: bool) -> bool {
    hard_cancelled || (!begun && cancel.load(Ordering::Relaxed))
}

/// A file now holds a transfer session: count it and keep the high-water.
///
/// `peak_active` is the job's real file concurrency. The streaming frontier
/// cannot measure it: it folds per-file subgraphs, each of which runs one
/// transfer node, so their `slot_peak` is 1 whatever ran beside them.
fn mark_file_active(snapshot: &mut BatchProgressSnapshot) {
    snapshot.active += 1;
    snapshot.peak_active = snapshot.peak_active.max(snapshot.active);
}

/// Acquire file-lifetime leases before scheduling any chunk nodes. A waiting
/// second file must not hold the chunk credit the first file needs to finish
/// and release its session. AcquireResource has no scarce node resources.
///
/// The session lease is taken before the governor job, the same order as
/// [`run_whole_file_node`]. Both leases, and the multipart begin below, still
/// finish before this function returns, so chunk nodes stay unscheduled until
/// the file holds its session (#1182).
async fn acquire_multipart_file<E>(
    runtime: &MultipartFileRuntime,
    entry: &TransferEntry,
    executor: &Arc<E>,
    cancel: &AtomicBool,
    session_pool: &TransferSessionPoolHandle,
    progress: &Mutex<BatchProgressSnapshot>,
    governor: &crate::transfer_dag::GlobalTransferGovernor,
) -> NodeOutcome
where
    E: TransferExecutor + Send + Sync + 'static,
{
    let state = &runtime.state;
    if state.has_failure().await
        || multipart_should_stop(cancel, executor.is_transfer_cancelled(), state.is_begun())
    {
        return NodeOutcome::Completed;
    }

    // One session lease per multipart file. The mutex serialises siblings so
    // they never race the slot. The session is taken before the governor job,
    // inside [`acquire_session_then_job`], and both are stored before the
    // mutex is released. Chunk nodes stay unscheduled until this function
    // returns (#1182).
    {
        let mut slot = runtime.session_lease.lock().await;
        match &*slot {
            SessionLeaseSlot::Held(_) => {}
            SessionLeaseSlot::Failed => {
                return NodeOutcome::Completed;
            }
            SessionLeaseSlot::Vacant => {
                // Re-check cancel before acquiring a lease for an unstarted file.
                if multipart_should_stop(cancel, executor.is_transfer_cancelled(), state.is_begun())
                {
                    return NodeOutcome::Completed;
                }
                let endpoint = executor.endpoint_identity().await;
                match acquire_session_then_job(
                    session_pool,
                    governor,
                    endpoint,
                    [DiskLeaseRequest::read(entry.local_path.clone())],
                    || {
                        multipart_should_stop(
                            cancel,
                            executor.is_transfer_cancelled(),
                            state.is_begun(),
                        )
                    },
                )
                .await
                {
                    Ok(Some((session, job))) => {
                        *slot = SessionLeaseSlot::Held(session);
                        mark_file_active(&mut *progress.lock().await);
                        // Held until CommitTemp completes or aborts the file, so
                        // parallel parts cannot each take a fresh endpoint slot
                        // or evade the local disk-device cap.
                        *runtime.governor_lease.lock().await = Some(job);
                    }
                    Ok(None) => return NodeOutcome::Completed,
                    Err(error) => {
                        tracing::warn!("Multipart session acquisition failed: {}", error);
                        *slot = SessionLeaseSlot::Failed;
                        drop(slot);
                        *runtime.governor_lease.lock().await = None;
                        state
                            .record_failure(TransferFailure {
                                kind: TransferFailureKind::Unknown,
                                message: format!("Transfer session acquisition failed: {error}"),
                                retryable: true,
                                retry_after_secs: None,
                            })
                            .await;
                        return NodeOutcome::Completed;
                    }
                }
            }
        }
    }

    if multipart_should_stop(cancel, executor.is_transfer_cancelled(), state.is_begun()) {
        if state.is_begun() {
            state.record_failure(cancelled_failure()).await;
        }
        return NodeOutcome::Completed;
    }
    if state.has_failure().await {
        return NodeOutcome::Completed;
    }

    // Lazy begin once under the begin gate.
    ensure_multipart_begun(executor, entry, runtime).await;

    if state.has_failure().await {
        return NodeOutcome::Completed;
    }
    NodeOutcome::Completed
}

#[allow(clippy::too_many_arguments)]
async fn run_multipart_part_node<E>(
    node_id: usize,
    node_to_entry: &HashMap<usize, usize>,
    entries: &[crate::transfer_domain::TransferEntry],
    multipart_runtimes: &[Option<Arc<MultipartFileRuntime>>],
    preflight_failed: &std::sync::Mutex<std::collections::HashSet<usize>>,
    executor: &Arc<E>,
    cancel: &AtomicBool,
) -> NodeOutcome
where
    E: TransferExecutor + Send + Sync + 'static,
{
    let Some(&entry_index) = node_to_entry.get(&node_id) else {
        return NodeOutcome::Completed;
    };
    if preflight_failed
        .lock()
        .expect("preflight set")
        .contains(&entry_index)
    {
        return NodeOutcome::Completed;
    }
    let Some(runtime) = multipart_runtimes
        .get(entry_index)
        .and_then(|r| r.as_ref())
        .cloned()
    else {
        return NodeOutcome::Completed;
    };
    let entry = entries[entry_index].clone();
    let state = Arc::clone(&runtime.state);

    // Already failed: drain as no-op so siblings finish before commit.
    if state.has_failure().await {
        return NodeOutcome::Completed;
    }

    // Pre-cancel before begin/lease: leave the file unaccounted (legacy contract).
    // After begin, record cancellation so CommitTemp aborts once.
    let cancelled_now =
        multipart_should_stop(cancel, executor.is_transfer_cancelled(), state.is_begun());
    if cancelled_now {
        if state.is_begun() {
            state.record_failure(cancelled_failure()).await;
        }
        return NodeOutcome::Completed;
    }

    let Some(part_number) = state.part_number_for_node(node_id) else {
        state
            .record_failure(TransferFailure {
                kind: TransferFailureKind::Unknown,
                message: format!("UploadPart node {node_id} not mapped to a part number"),
                retryable: false,
                retry_after_secs: None,
            })
            .await;
        return NodeOutcome::Completed;
    };

    if multipart_should_stop(cancel, executor.is_transfer_cancelled(), state.is_begun()) {
        if state.is_begun() {
            state.record_failure(cancelled_failure()).await;
        }
        return NodeOutcome::Completed;
    }

    let handle = match state.clone_handle().await {
        Some(h) => h,
        None => {
            if !state.has_failure().await {
                state
                    .record_failure(TransferFailure {
                        kind: TransferFailureKind::Unknown,
                        message: "Multipart session was not begun".to_string(),
                        retryable: false,
                        retry_after_secs: None,
                    })
                    .await;
            }
            return NodeOutcome::Completed;
        }
    };

    let (offset, len) = match state.layout().part_range(part_number) {
        Ok(range) => range,
        Err(failure) => {
            state.record_failure(failure).await;
            return NodeOutcome::Completed;
        }
    };

    // DAG-P2-05: hand the part as a disk slice, not an owned buffer. Streaming
    // providers read a bounded window; owning providers materialize it inside
    // `multipart_upload_part_body`. Both stay inside the held `buffer_bytes`
    // lease, and a read error surfaces as a typed part failure from the call.
    if multipart_should_stop(cancel, executor.is_transfer_cancelled(), state.is_begun()) {
        // Session already begun: cancel is a terminal file failure.
        state.record_failure(cancelled_failure()).await;
        return NodeOutcome::Completed;
    }

    match executor
        .multipart_upload_part_body(
            &entry,
            &handle,
            part_number,
            // Every read of the part is tied to the file observed before the
            // first one, not only the commit check: a path swapped away and
            // back between two parts would otherwise pass that check.
            crate::transfer_multipart::PartBody::pinned_disk_slice(
                entry.local_path.clone(),
                offset,
                len,
                runtime.source.file_id(),
            ),
        )
        .await
    {
        Ok(receipt) => {
            if let Err(failure) = state.store_receipt_for_part(part_number, receipt).await {
                state.record_failure(failure).await;
            }
        }
        Err(failure) => {
            state.record_failure(failure).await;
        }
    }

    // File failures still return Completed so sibling parts and unrelated
    // files drain (DAG-P1-04 policy). Abort is deferred to CommitTemp.
    NodeOutcome::Completed
}

/// Serialize lazy begin so only one part opens the provider session.
async fn ensure_multipart_begun<E>(
    executor: &Arc<E>,
    entry: &crate::transfer_domain::TransferEntry,
    runtime: &MultipartFileRuntime,
) where
    E: TransferExecutor + Send + Sync + 'static,
{
    let state = &runtime.state;
    state
        .with_begin_gate(async {
            if !state.needs_begin().await || state.has_failure().await {
                return;
            }
            if state.claim_start_event() {
                executor.multipart_emit_file_start(entry, state.layout().total_size);
            }
            if executor.is_transfer_cancelled() {
                state.record_failure(cancelled_failure()).await;
                return;
            }
            match executor.multipart_begin(entry, state.layout()).await {
                Ok(handle) => {
                    // Arm synchronously before install_handle can yield. A
                    // dropped begin node must never lose a returned upload ID.
                    *runtime.abort_guard.lock().expect("abort guard poisoned") =
                        Some(MultipartAbortGuard::new(
                            executor,
                            entry,
                            &handle,
                            Arc::clone(&runtime.finish_dispatched),
                        ));
                    state.install_handle(handle).await;
                }
                Err(failure) => {
                    state.record_failure(failure).await;
                }
            }
        })
        .await;
}

#[allow(clippy::too_many_arguments)]
async fn run_multipart_commit_node<E>(
    node_id: usize,
    node_to_entry: &HashMap<usize, usize>,
    entries: &[crate::transfer_domain::TransferEntry],
    multipart_runtimes: &[Option<Arc<MultipartFileRuntime>>],
    preflight_failed: &std::sync::Mutex<std::collections::HashSet<usize>>,
    executor: &Arc<E>,
    cancel: &AtomicBool,
    progress: &Mutex<BatchProgressSnapshot>,
    sink: &Arc<dyn TransferEventSink>,
    progress_observer: Option<&ProgressObserver>,
    file_counters: &FileMetricCounters,
) -> NodeOutcome
where
    E: TransferExecutor + Send + Sync + 'static,
{
    let Some(&entry_index) = node_to_entry.get(&node_id) else {
        return NodeOutcome::Completed;
    };
    if preflight_failed
        .lock()
        .expect("preflight set")
        .contains(&entry_index)
    {
        return NodeOutcome::Completed;
    }
    let Some(runtime) = multipart_runtimes
        .get(entry_index)
        .and_then(|r| r.as_ref())
        .cloned()
    else {
        return NodeOutcome::Completed;
    };
    let entry = entries[entry_index].clone();
    let state = Arc::clone(&runtime.state);

    // All part nodes have drained (DAG dependency). Decide complete vs abort.
    let cancel_flag =
        multipart_should_stop(cancel, executor.is_transfer_cancelled(), state.is_begun());
    let lease_was_held = {
        let slot = runtime.session_lease.lock().await;
        matches!(*slot, SessionLeaseSlot::Held(_))
    };

    // Pre-cancel / cancel-before-begin: leave the file unaccounted (legacy).
    if !state.is_begun() && !state.has_failure().await && (cancel_flag || !lease_was_held) {
        if lease_was_held {
            let mut snapshot = progress.lock().await;
            snapshot.active = snapshot.active.saturating_sub(1);
        }
        let mut slot = runtime.session_lease.lock().await;
        *slot = SessionLeaseSlot::Vacant;
        *runtime.governor_lease.lock().await = None;
        return NodeOutcome::Completed;
    }

    if cancel_flag {
        state.record_failure(cancelled_failure()).await;
    }

    let outcome = decide_multipart_file_outcome(executor, &entry, &runtime).await;
    // Capture the node outcome before moving `outcome` into accounting.
    let node_outcome = node_outcome_for_file_result(&outcome);

    if state.claim_account() {
        let bytes = match &outcome {
            TransferOutcome::Success => entry.size,
            _ => 0,
        };
        if bytes > 0 {
            file_counters.bytes.fetch_add(bytes, Ordering::Relaxed);
        }
        account_outcome(
            progress,
            sink,
            progress_observer,
            outcome,
            bytes,
            lease_was_held,
        )
        .await;
    }

    // Release the one file/session lease after terminal decision (and after
    // the single file-class feedback will be applied by the executor).
    {
        let mut slot = runtime.session_lease.lock().await;
        *slot = SessionLeaseSlot::Vacant;
    }
    *runtime.governor_lease.lock().await = None;
    node_outcome
}

/// Map a batch file terminal into the DAG node outcome (DAG-P1-04).
///
/// Success and skip remain honest healthy completions. Failures — including
/// cancellation — become [`NodeOutcome::FileFailedButGraphContinues`] so the
/// executor can count them, release dependents, and apply at most one
/// file-class AIMD decrease for the D2 congestion set. Graph-fatal
/// [`NodeOutcome::Failed`] is reserved for true scheduler/engine faults.
fn node_outcome_for_file_result(outcome: &TransferOutcome) -> NodeOutcome {
    match outcome {
        TransferOutcome::Success | TransferOutcome::Skipped { .. } => NodeOutcome::Completed,
        TransferOutcome::Failed(failure) => {
            NodeOutcome::FileFailedButGraphContinues(failure.to_transfer_error())
        }
    }
}

async fn decide_multipart_file_outcome<E>(
    executor: &Arc<E>,
    entry: &crate::transfer_domain::TransferEntry,
    runtime: &MultipartFileRuntime,
) -> TransferOutcome
where
    E: TransferExecutor + Send + Sync + 'static,
{
    let state = &runtime.state;
    if state.has_failure().await {
        abort_multipart_file(executor, entry, runtime).await;
        let failure = state
            .take_first_failure()
            .await
            .unwrap_or_else(cancelled_failure);
        executor.multipart_emit_file_error(entry, &failure);
        return TransferOutcome::Failed(failure);
    }

    if !state.has_all_receipts().await {
        let count = state.receipt_count().await;
        let failure = TransferFailure {
            kind: TransferFailureKind::Unknown,
            message: format!(
                "multipart receipt count {count} != expected {}",
                state.layout().total_parts
            ),
            retryable: false,
            retry_after_secs: None,
        };
        abort_multipart_file(executor, entry, runtime).await;
        executor.multipart_emit_file_error(entry, &failure);
        return TransferOutcome::Failed(failure);
    }

    // The parts were read at their offsets concurrently: refuse the complete
    // if the file no longer matches its admission observation.
    if let Err(changed) = runtime.source.ensure_unchanged("multipart upload").await {
        let message = changed.to_string();
        let failure = TransferFailure {
            kind: TransferFailureKind::LocalIo,
            message,
            retryable: false,
            retry_after_secs: None,
        };
        abort_multipart_file(executor, entry, runtime).await;
        executor.multipart_emit_file_error(entry, &failure);
        return TransferOutcome::Failed(failure);
    }

    let Some(handle) = state.clone_handle().await else {
        let failure = TransferFailure {
            kind: TransferFailureKind::Unknown,
            message: "multipart complete without handle".to_string(),
            retryable: false,
            retry_after_secs: None,
        };
        executor.multipart_emit_file_error(entry, &failure);
        return TransferOutcome::Failed(failure);
    };

    let parts = state.take_sorted_receipts().await;
    match executor
        .multipart_complete_tracked(entry, handle, parts, Arc::clone(&runtime.finish_dispatched))
        .await
    {
        Ok(()) => {
            runtime.disarm_abort_guard();
            state.clear_handle_after_complete().await;
            executor.multipart_emit_file_complete(entry);
            TransferOutcome::Success
        }
        Err(failure) => {
            // A finish that may already have stored the file must not be
            // cancelled: the DELETE would remove a session kDrive may have
            // closed onto the written file.
            if failure.kind == TransferFailureKind::SessionUnconfirmed {
                runtime.disarm_abort_guard();
                executor.multipart_emit_file_error(entry, &failure);
                return TransferOutcome::Failed(failure);
            }
            // Complete-time failure keeps the handle available for one abort.
            abort_multipart_file(executor, entry, runtime).await;
            executor.multipart_emit_file_error(entry, &failure);
            TransferOutcome::Failed(failure)
        }
    }
}

async fn abort_multipart_file<E>(
    executor: &Arc<E>,
    entry: &TransferEntry,
    runtime: &MultipartFileRuntime,
) where
    E: TransferExecutor + Send + Sync + 'static,
{
    if let Some(handle) = runtime.state.take_for_abort().await {
        executor.multipart_abort(entry, handle).await;
        // Stay armed throughout the await: destruction of this request must
        // resend the abort even though the state no longer owns its handle.
        runtime.disarm_abort_guard();
    }
}

async fn account_outcome(
    progress: &Mutex<BatchProgressSnapshot>,
    sink: &Arc<dyn TransferEventSink>,
    progress_observer: Option<&ProgressObserver>,
    outcome: TransferOutcome,
    success_bytes: u64,
    dec_active: bool,
) {
    let snapshot_clone = {
        let mut snapshot = progress.lock().await;
        if dec_active {
            snapshot.active = snapshot.active.saturating_sub(1);
        }
        match &outcome {
            TransferOutcome::Success => {
                snapshot.completed += 1;
                snapshot.bytes_transferred += success_bytes;
            }
            TransferOutcome::Skipped { .. } => {
                snapshot.skipped += 1;
            }
            TransferOutcome::Failed(_) => {
                snapshot.failed += 1;
            }
        }
        snapshot.clone()
    };
    sink.emit_batch_progress(&snapshot_clone);
    if let Some(observer) = progress_observer {
        observer(snapshot_clone);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{MultipartHandle, UploadedPart};
    use crate::transfer_dag::TransferSessionPoolHandle;
    use crate::transfer_domain::{
        TransferBatchConfig, TransferEntry, TransferFailure, TransferFailureKind,
    };
    use crate::transfer_multipart::MultipartLayout;
    use crate::TransferEvent;
    use async_trait::async_trait;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    // DAG-P2-06 (wire-level): the batch construction point binds learned tuning
    // to its endpoint under the whole-file BatchSyncFile workload key.
    #[test]
    fn batch_aimd_controller_records_under_the_batch_sync_key() {
        use crate::transfer_dag::{
            AdaptiveClass, AdaptiveProfileConfig, AdaptiveProfileKey, AdaptiveProfileRegistry,
            AdaptiveWorkload, EndpointIdentity, TransferBudget,
        };
        let registry = Arc::new(AdaptiveProfileRegistry::new(
            AdaptiveProfileConfig::default(),
        ));
        let endpoint = EndpointIdentity::new("s3", "wire-test-host", "wire-acct");
        let budget = TransferBudget::from_file_slots(8);
        let ctrl = batch_aimd_controller(
            &budget,
            Some(crate::providers::ProviderType::S3),
            endpoint.clone(),
            registry.clone(),
            AimdConfig::default(),
        );
        assert_eq!(
            ctrl.profile_key().map(|k| k.workload),
            Some(AdaptiveWorkload::BatchSyncFile)
        );
        ctrl.on_congestion(AdaptiveClass::File);
        let snapshot = registry.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(
            snapshot[0].key,
            AdaptiveProfileKey::new(endpoint, AdaptiveWorkload::BatchSyncFile)
        );
        assert_eq!(snapshot[0].file, Some(4));
    }
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;
    use tokio::sync::Barrier;

    /// (file id, part number) → (failure kind, optional Retry-After secs).
    type TypedPartFailMap =
        std::collections::HashMap<(String, u32), (TransferFailureKind, Option<u64>)>;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum MultipartPause {
        Begin,
        Part,
        Complete,
        Abort,
    }

    type PartHook = StdMutex<Option<Box<dyn FnMut(u32) + Send>>>;

    /// Scripted whole-file executor with optional multipart wire log.
    struct MockExecutor {
        fail: HashSet<String>,
        /// Entries whose `execute` panics inside the node task, driving the
        /// executor's TaskPanicked engine fault (the batch Err path).
        panic: HashSet<String>,
        /// Typed whole-file failure overrides (kind + optional Retry-After secs).
        fail_typed: StdMutex<std::collections::HashMap<String, (TransferFailureKind, Option<u64>)>>,
        skip: HashSet<String>,
        executed: StdMutex<Vec<String>>,
        in_flight: AtomicUsize,
        peak: AtomicUsize,
        session_capacity: usize,
        capabilities: TransferCapabilities,
        transfer_calls: AtomicUsize,
        /// When true, implements multipart wire methods.
        multipart_wire: bool,
        begin_calls: AtomicUsize,
        part_calls: AtomicUsize,
        complete_calls: AtomicUsize,
        abort_calls: AtomicUsize,
        aborted_uploads: StdMutex<Vec<MultipartHandle>>,
        pause_multipart: Option<MultipartPause>,
        paused_once: AtomicBool,
        pause_entered: tokio::sync::Notify,
        part_numbers: StdMutex<Vec<u32>>,
        part_byte_lens: StdMutex<Vec<u64>>,
        part_in_flight: AtomicUsize,
        part_peak: AtomicUsize,
        part_delay: Duration,
        fail_begin_for: StdMutex<HashSet<String>>,
        fail_part: StdMutex<Option<(String, u32)>>,
        /// Typed part failure overrides keyed by (file id, part number).
        fail_part_typed: StdMutex<TypedPartFailMap>,
        /// (file id, part number) whose upload panics inside the node task,
        /// driving the executor's TaskPanicked engine fault on a multipart file.
        panic_part: StdMutex<Option<(String, u32)>>,
        fail_complete_for: StdMutex<HashSet<String>>,
        /// Complete returns after counting one finish, as an unconfirmed session.
        unconfirmed_complete_for: StdMutex<HashSet<String>>,
        /// Complete returns a custom provider-derived failure after counting one finish.
        complete_error_for: StdMutex<HashMap<String, TransferFailure>>,
        cancelled: AtomicBool,
        /// Scripted per-entry attempt counts for the DAG-P2-07 retry metric.
        metered_attempts: StdMutex<std::collections::HashMap<String, u32>>,
        /// When set, `execute` blocks on this barrier instead of the fixed
        /// sleep: deterministic proof that N files are concurrently resident
        /// (the concurrency tests rendezvous here; a serialized scheduler
        /// deadlocks the barrier and the test's timeout fails).
        rendezvous: Option<Arc<Barrier>>,
        /// Run with each part number once its body has been read, before the
        /// part is recorded: a test changes the source between parts here.
        part_hook: PartHook,
        /// Every file error the batch reported, in order.
        file_errors: StdMutex<Vec<TransferFailure>>,
    }

    impl MockExecutor {
        fn new(session_capacity: usize) -> Self {
            Self {
                fail: HashSet::new(),
                panic: HashSet::new(),
                fail_typed: StdMutex::new(std::collections::HashMap::new()),
                skip: HashSet::new(),
                executed: StdMutex::new(Vec::new()),
                in_flight: AtomicUsize::new(0),
                peak: AtomicUsize::new(0),
                session_capacity,
                capabilities: TransferCapabilities::default(),
                transfer_calls: AtomicUsize::new(0),
                multipart_wire: false,
                file_errors: StdMutex::new(Vec::new()),
                begin_calls: AtomicUsize::new(0),
                part_calls: AtomicUsize::new(0),
                complete_calls: AtomicUsize::new(0),
                abort_calls: AtomicUsize::new(0),
                aborted_uploads: StdMutex::new(Vec::new()),
                pause_multipart: None,
                paused_once: AtomicBool::new(false),
                pause_entered: tokio::sync::Notify::new(),
                part_numbers: StdMutex::new(Vec::new()),
                part_byte_lens: StdMutex::new(Vec::new()),
                part_in_flight: AtomicUsize::new(0),
                part_peak: AtomicUsize::new(0),
                part_delay: Duration::from_millis(15),
                fail_begin_for: StdMutex::new(HashSet::new()),
                fail_part: StdMutex::new(None),
                fail_part_typed: StdMutex::new(std::collections::HashMap::new()),
                panic_part: StdMutex::new(None),
                fail_complete_for: StdMutex::new(HashSet::new()),
                unconfirmed_complete_for: StdMutex::new(HashSet::new()),
                complete_error_for: StdMutex::new(HashMap::new()),
                cancelled: AtomicBool::new(false),
                metered_attempts: StdMutex::new(std::collections::HashMap::new()),
                rendezvous: None,
                part_hook: StdMutex::new(None),
            }
        }

        /// Script the attempt count `take_transfer_attempts` reports once for
        /// `id` (first try included, mirroring the production executors).
        fn set_metered_attempts(&self, id: &str, attempts: u32) {
            self.metered_attempts
                .lock()
                .unwrap()
                .insert(id.to_string(), attempts);
        }

        fn set_typed_fail(
            &self,
            id: &str,
            kind: TransferFailureKind,
            retry_after_secs: Option<u64>,
        ) {
            self.fail_typed
                .lock()
                .unwrap()
                .insert(id.to_string(), (kind, retry_after_secs));
        }

        fn set_typed_part_fail(
            &self,
            id: &str,
            part: u32,
            kind: TransferFailureKind,
            retry_after_secs: Option<u64>,
        ) {
            self.fail_part_typed
                .lock()
                .unwrap()
                .insert((id.to_string(), part), (kind, retry_after_secs));
        }

        fn with_capabilities(mut self, capabilities: TransferCapabilities) -> Self {
            self.capabilities = capabilities;
            self
        }

        fn with_multipart_wire(mut self) -> Self {
            self.multipart_wire = true;
            self
        }

        async fn pause_once_at(&self, stage: MultipartPause) {
            if self.pause_multipart == Some(stage)
                && !self.paused_once.swap(true, AtomicOrdering::SeqCst)
            {
                self.pause_entered.notify_one();
                std::future::pending::<()>().await;
            }
        }

        /// Hold every `execute` call on this barrier instead of the fixed
        /// sleep, so the test provably fills the concurrent window.
        fn with_rendezvous(mut self, barrier: Arc<Barrier>) -> Self {
            self.rendezvous = Some(barrier);
            self
        }

        fn executed(&self) -> Vec<String> {
            self.executed.lock().unwrap().clone()
        }

        fn peak(&self) -> usize {
            self.peak.load(AtomicOrdering::SeqCst)
        }

        fn transfer_calls(&self) -> usize {
            self.transfer_calls.load(AtomicOrdering::SeqCst)
        }

        fn part_peak(&self) -> usize {
            self.part_peak.load(AtomicOrdering::SeqCst)
        }
    }

    #[async_trait]
    impl TransferExecutor for MockExecutor {
        async fn execute(&self, entry: TransferEntry) -> TransferOutcome {
            self.transfer_calls.fetch_add(1, AtomicOrdering::SeqCst);
            let now = self.in_flight.fetch_add(1, AtomicOrdering::SeqCst) + 1;
            self.peak.fetch_max(now, AtomicOrdering::SeqCst);
            match &self.rendezvous {
                Some(barrier) => {
                    barrier.wait().await;
                }
                None => {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            }
            self.in_flight.fetch_sub(1, AtomicOrdering::SeqCst);
            self.executed.lock().unwrap().push(entry.id.clone());

            if self.panic.contains(&entry.id) {
                // Engine fault: the node task dies, execute_dag surfaces
                // TaskPanicked after the earlier anchor nodes already
                // measured their wait/run timing.
                panic!("synthetic executor panic");
            }

            if let Some((kind, retry_after)) =
                self.fail_typed.lock().unwrap().get(&entry.id).copied()
            {
                let mut failure = TransferFailure::new(
                    kind,
                    crate::transfer_domain::user_facing_transfer_failure_message(&kind),
                    true,
                );
                failure.retry_after_secs = retry_after;
                TransferOutcome::Failed(failure)
            } else if self.fail.contains(&entry.id) {
                TransferOutcome::Failed(TransferFailure::new(
                    TransferFailureKind::Unknown,
                    "mock failure",
                    false,
                ))
            } else if self.skip.contains(&entry.id) {
                TransferOutcome::Skipped {
                    reason: "mock skip".to_string(),
                }
            } else {
                TransferOutcome::Success
            }
        }

        fn transfer_capabilities(&self) -> TransferCapabilities {
            self.capabilities.clone()
        }

        fn take_transfer_attempts(&self, entry_id: &str) -> Option<u32> {
            self.metered_attempts.lock().unwrap().remove(entry_id)
        }

        fn session_pool(&self, max_concurrent: usize) -> TransferSessionPoolHandle {
            TransferSessionPoolHandle::http_clone(
                "mock",
                self.session_capacity.min(max_concurrent).max(1),
            )
        }

        fn multipart_emit_file_error(&self, _entry: &TransferEntry, failure: &TransferFailure) {
            self.file_errors.lock().unwrap().push(failure.clone());
        }

        fn supports_multipart_wire(&self) -> bool {
            self.multipart_wire
        }

        fn is_transfer_cancelled(&self) -> bool {
            self.cancelled.load(Ordering::Relaxed)
        }

        async fn multipart_begin(
            &self,
            entry: &TransferEntry,
            _layout: &MultipartLayout,
        ) -> Result<MultipartHandle, TransferFailure> {
            self.pause_once_at(MultipartPause::Begin).await;
            if self.cancelled.load(Ordering::Relaxed) {
                return Err(cancelled_failure());
            }
            if self.fail_begin_for.lock().unwrap().contains(&entry.id) {
                return Err(TransferFailure::new(
                    TransferFailureKind::RemoteIo,
                    "mock begin failure",
                    false,
                ));
            }
            self.begin_calls.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(MultipartHandle {
                upload_id: format!("up-{}", entry.id),
                remote_path: entry.remote_path.clone(),
            })
        }

        async fn multipart_upload_part(
            &self,
            entry: &TransferEntry,
            _handle: &MultipartHandle,
            part_number: u32,
            data: Vec<u8>,
        ) -> Result<UploadedPart, TransferFailure> {
            self.pause_once_at(MultipartPause::Part).await;
            if self.cancelled.load(Ordering::Relaxed) {
                return Err(cancelled_failure());
            }
            let panics = matches!(
                &*self.panic_part.lock().unwrap(),
                Some((id, n)) if id == &entry.id && *n == part_number
            );
            if panics {
                panic!("synthetic part panic");
            }
            if let Some((kind, retry_after)) = self
                .fail_part_typed
                .lock()
                .unwrap()
                .get(&(entry.id.clone(), part_number))
                .copied()
            {
                let mut failure = TransferFailure::new(
                    kind,
                    crate::transfer_domain::user_facing_transfer_failure_message(&kind),
                    true,
                );
                failure.retry_after_secs = retry_after;
                return Err(failure);
            }
            if let Some((ref id, n)) = *self.fail_part.lock().unwrap() {
                if id == &entry.id && n == part_number {
                    return Err(TransferFailure::new(
                        TransferFailureKind::RemoteIo,
                        format!("mock part {part_number} failure"),
                        false,
                    ));
                }
            }
            if let Some(hook) = self.part_hook.lock().unwrap().as_mut() {
                hook(part_number);
            }
            let now = self.part_in_flight.fetch_add(1, AtomicOrdering::SeqCst) + 1;
            self.part_peak.fetch_max(now, AtomicOrdering::SeqCst);
            self.part_calls.fetch_add(1, AtomicOrdering::SeqCst);
            self.part_numbers.lock().unwrap().push(part_number);
            self.part_byte_lens.lock().unwrap().push(data.len() as u64);
            tokio::time::sleep(self.part_delay).await;
            self.part_in_flight.fetch_sub(1, AtomicOrdering::SeqCst);
            // Intentionally return receipt with part_number as-is; complete sorts.
            Ok(UploadedPart {
                part_number,
                etag: format!("etag-{part_number}"),
            })
        }

        async fn multipart_complete(
            &self,
            entry: &TransferEntry,
            _handle: MultipartHandle,
            parts: Vec<UploadedPart>,
        ) -> Result<(), TransferFailure> {
            self.pause_once_at(MultipartPause::Complete).await;
            if self.fail_complete_for.lock().unwrap().contains(&entry.id) {
                return Err(TransferFailure::new(
                    TransferFailureKind::RemoteIo,
                    "mock complete failure",
                    false,
                ));
            }
            if let Some(failure) = self
                .complete_error_for
                .lock()
                .unwrap()
                .get(&entry.id)
                .cloned()
            {
                self.complete_calls.fetch_add(1, AtomicOrdering::SeqCst);
                return Err(failure);
            }
            if self
                .unconfirmed_complete_for
                .lock()
                .unwrap()
                .contains(&entry.id)
            {
                self.complete_calls.fetch_add(1, AtomicOrdering::SeqCst);
                return Err(TransferFailure::new(
                    TransferFailureKind::SessionUnconfirmed,
                    crate::transfer_domain::user_facing_transfer_failure_message(
                        &TransferFailureKind::SessionUnconfirmed,
                    ),
                    false,
                ));
            }
            // Prove receipts arrive sorted.
            let nums: Vec<u32> = parts.iter().map(|p| p.part_number).collect();
            let mut sorted = nums.clone();
            sorted.sort();
            assert_eq!(nums, sorted, "complete must receive sorted receipts");
            self.complete_calls.fetch_add(1, AtomicOrdering::SeqCst);
            self.executed.lock().unwrap().push(entry.id.clone());
            Ok(())
        }

        async fn multipart_abort(&self, _entry: &TransferEntry, handle: MultipartHandle) {
            self.pause_once_at(MultipartPause::Abort).await;
            self.aborted_uploads.lock().unwrap().push(handle);
            self.abort_calls.fetch_add(1, AtomicOrdering::SeqCst);
        }
    }

    #[derive(Default)]
    struct CountingSink {
        started: AtomicUsize,
        progress: AtomicUsize,
        completed: AtomicUsize,
    }

    impl TransferEventSink for CountingSink {
        fn emit_transfer_event(&self, _event: TransferEvent) {}
        fn emit_batch_started(&self, _payload: serde_json::Value) {
            self.started.fetch_add(1, AtomicOrdering::SeqCst);
        }
        fn emit_batch_progress(&self, _snapshot: &BatchProgressSnapshot) {
            self.progress.fetch_add(1, AtomicOrdering::SeqCst);
        }
        fn emit_batch_completed(&self, _result: &TransferBatchResult) {
            self.completed.fetch_add(1, AtomicOrdering::SeqCst);
        }
    }

    fn entry(id: &str, size: u64) -> TransferEntry {
        TransferEntry {
            id: id.to_string(),
            display_name: id.to_string(),
            remote_path: format!("/remote/{id}"),
            local_path: format!("/local/{id}"),
            size,
            modified: None,
        }
    }

    #[test]
    fn checkout_failure_emits_file_start_then_file_error() {
        struct Recording(std::sync::Mutex<Vec<TransferEvent>>);
        impl TransferEventSink for Recording {
            fn emit_transfer_event(&self, event: TransferEvent) {
                self.0.lock().expect("events").push(event);
            }
        }

        let sink = Recording(std::sync::Mutex::new(Vec::new()));
        let failure = TransferFailure::new(
            TransferFailureKind::Unknown,
            "Transfer session acquisition failed: timed out",
            true,
        );
        super::emit_checkout_failure(
            &sink,
            &entry("report.csv", 12),
            super::TransferDirection::Download,
            &failure,
        );
        let events = sink.0.lock().expect("events").clone();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event_type, "file_start");
        assert_eq!(events[0].transfer_id, "report.csv");
        assert_eq!(events[0].direction, "download");
        assert_eq!(events[0].path.as_deref(), Some("/remote/report.csv"));
        assert!(events[0].progress.is_some());
        assert_eq!(events[1].event_type, "file_error");
        assert_eq!(
            events[1].message.as_deref(),
            Some("Transfer session acquisition failed: timed out")
        );
    }

    /// Paused time: the clock moves only to the next timer, so a stalled
    /// runner cannot stretch the measurement, and a checkout that ignores the
    /// stop runs into the cap instead of hanging the suite.
    #[tokio::test(start_paused = true)]
    async fn checkout_wait_stops_when_the_file_is_no_longer_wanted() {
        struct NeverPool;

        #[async_trait]
        impl crate::transfer_dag::session_pool::TransferSessionPool for NeverPool {
            async fn acquire(
                &self,
            ) -> Result<
                crate::transfer_dag::TransferSessionLease,
                crate::transfer_dag::SessionPoolError,
            > {
                std::future::pending::<()>().await;
                unreachable!("pending checkout")
            }

            fn label(&self) -> &str {
                "never"
            }

            fn kind(&self) -> crate::transfer_dag::SessionLeaseKind {
                crate::transfer_dag::SessionLeaseKind::Ftp
            }

            fn capacity(&self) -> crate::transfer_dag::SessionPoolCapacity {
                crate::transfer_dag::SessionPoolCapacity {
                    kind: crate::transfer_dag::SessionLeaseKind::Ftp,
                    label: "never".to_string(),
                    max_leases: 1,
                }
            }
        }

        const STOP_AFTER: Duration = Duration::from_millis(40);
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&cancel);
        tokio::spawn(async move {
            tokio::time::sleep(STOP_AFTER).await;
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        });

        let started = tokio::time::Instant::now();
        let governor =
            crate::transfer_dag::GlobalTransferGovernor::new(crate::transfer_dag::GovernorConfig {
                buffer_bytes: 0,
                bandwidth_bps: 0,
                endpoint_slots: 4,
                disk_device_slots: 4,
            });
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            super::acquire_session_then_job(
                &crate::transfer_dag::TransferSessionPoolHandle::new(NeverPool),
                &governor,
                crate::transfer_dag::EndpointIdentity::new("ftp", "127.0.0.1", "test"),
                std::iter::empty(),
                || cancel.load(std::sync::atomic::Ordering::Relaxed),
            ),
        )
        .await
        .expect("checkout kept waiting after stop")
        .expect("stopping a checkout is not a pool error");
        assert!(
            result.is_none(),
            "a stopped file must not take the governor job"
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed <= STOP_AFTER + super::CANCEL_POLL_INTERVAL,
            "the stop must be seen within one poll interval, it was seen after {elapsed:?}"
        );
    }

    fn entry_with_local(id: &str, size: u64, local_path: &str) -> TransferEntry {
        TransferEntry {
            id: id.to_string(),
            display_name: id.to_string(),
            remote_path: format!("/remote/{id}"),
            local_path: local_path.to_string(),
            size,
            modified: None,
        }
    }

    fn batch(entries: Vec<TransferEntry>, max_concurrent: u32) -> TransferBatch {
        TransferBatch {
            id: "batch-1".to_string(),
            display_name: "Test batch".to_string(),
            direction: DomainTransferDirection::Download,
            config: TransferBatchConfig {
                max_concurrent,
                max_retries: 0,
                timeout_ms: 30_000,
                max_backlog: crate::transfer_domain::default_transfer_max_backlog(),
                schedule: Default::default(),
            },
            entries,
        }
    }

    fn upload_batch(entries: Vec<TransferEntry>, max_concurrent: u32) -> TransferBatch {
        TransferBatch {
            id: "batch-up".to_string(),
            display_name: "Upload batch".to_string(),
            direction: DomainTransferDirection::Upload,
            config: TransferBatchConfig {
                max_concurrent,
                max_retries: 0,
                timeout_ms: 30_000,
                max_backlog: crate::transfer_domain::default_transfer_max_backlog(),
                schedule: Default::default(),
            },
            entries,
        }
    }

    fn multipart_caps(max_chunk: u16, chunk_size: u64) -> TransferCapabilities {
        TransferCapabilities {
            file_parallel: crate::transfer_dag::Capability::Supported,
            session_pool: crate::transfer_dag::Capability::Supported,
            multipart_upload: crate::transfer_dag::Capability::Supported,
            max_file_slots: Some(8),
            max_chunk_slots: Some(max_chunk),
            preferred_chunk_size: Some(chunk_size),
            multipart_threshold: 0,
            ..TransferCapabilities::default()
        }
    }

    fn write_temp_file(bytes: usize) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("source.bin");
        let data: Vec<u8> = (0..bytes).map(|i| (i % 256) as u8).collect();
        std::fs::write(&path, data).expect("write");
        (dir, path)
    }

    /// A live batch transfers the files it already has while its entries
    /// are still arriving: the first file runs before the sender closes.
    #[tokio::test]
    async fn a_live_batch_starts_before_its_entries_end() {
        let executor = Arc::new(MockExecutor::new(4));
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let run = tokio::spawn(execute_batch_dag_live(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            batch(Vec::new(), 4),
            rx,
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        ));
        tx.send(entry("a", 100)).await.unwrap();
        // Wall time bounds only a red run: a green one sees the file at once.
        let mut started = false;
        for _ in 0..3000 {
            if executor.executed().contains(&"a".to_string()) {
                started = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tx.send(entry("b", 200)).await.unwrap();
        drop(tx);
        let result = run.await.unwrap();
        assert!(started, "the first file waited for the last entry");
        assert_eq!((result.total, result.completed), (2, 2));
        assert_eq!(executor.executed().len(), 2);
    }

    /// A live batch stopped while its entries are still open ends without
    /// waiting for them to close, and says it was cancelled.
    #[tokio::test]
    async fn a_stopped_live_batch_ends_while_its_entries_are_open() {
        let executor = Arc::new(MockExecutor::new(4));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let run = tokio::spawn(execute_batch_dag_live(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            batch(Vec::new(), 4),
            rx,
            Arc::clone(&executor),
            Arc::clone(&cancel),
            None,
        ));
        tx.send(entry("a", 100)).await.unwrap();
        cancel.store(true, AtomicOrdering::SeqCst);
        let result = tokio::time::timeout(Duration::from_secs(30), run)
            .await
            .expect("the stopped batch waited for its entries to close")
            .unwrap();
        assert!(result.cancelled);
        drop(tx);
    }

    /// Entries that end early, as when the scan feeding them fails, leave a
    /// batch of what arrived: every arrived file is counted, and an outcome
    /// other than success (a skip, as no-clobber gives) is counted as such.
    #[tokio::test]
    async fn a_live_batch_counts_what_arrived() {
        let mut executor = MockExecutor::new(2);
        executor.skip.insert("b".to_string());
        let executor = Arc::new(executor);
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let run = tokio::spawn(execute_batch_dag_live(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            batch(vec![entry("a", 100)], 2),
            rx,
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        ));
        tx.send(entry("b", 200)).await.unwrap();
        tx.send(entry("c", 300)).await.unwrap();
        drop(tx);
        let result = run.await.unwrap();
        assert_eq!(result.total, 3);
        assert_eq!((result.completed, result.skipped, result.failed), (2, 1, 0));
        let stats = result.engine_stats.expect("engine stats");
        assert_eq!(stats.metrics.bytes_transferred, 400);
    }

    #[tokio::test]
    async fn batch_dag_executes_every_entry_and_counts_outcomes() {
        let mut executor = MockExecutor::new(1);
        executor.fail.insert("c".to_string());
        executor.skip.insert("b".to_string());
        let executor = Arc::new(executor);
        let sink = Arc::new(CountingSink::default());

        let result = execute_batch_dag(
            Arc::clone(&sink) as Arc<dyn TransferEventSink>,
            batch(vec![entry("a", 100), entry("b", 200), entry("c", 300)], 1),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;

        assert_eq!(result.total, 3);
        assert_eq!(result.completed, 1);
        assert_eq!(result.skipped, 1);
        assert_eq!(result.failed, 1);
        assert!(!result.cancelled);
        assert_eq!(executor.executed().len(), 3);
        assert_eq!(sink.started.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(sink.completed.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(sink.progress.load(AtomicOrdering::SeqCst), 3);
    }

    /// DAG-P2-07 (block E): `execute_batch_dag` surfaces the single engine-level
    /// stats source on the result. The folded byte total and a real wall clock
    /// are present; the byte triple matches the completed downloads.
    #[tokio::test]
    async fn batch_dag_surfaces_engine_stats_on_the_result() {
        let executor = Arc::new(MockExecutor::new(4));
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            batch(vec![entry("a", 100), entry("b", 200), entry("c", 300)], 2),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;

        assert_eq!(result.completed, 3);
        let stats = result
            .engine_stats
            .expect("block E: the result carries the engine stats source");
        assert_eq!(
            stats.metrics.bytes_transferred, 600,
            "job total folds every completed file's bytes"
        );
        assert_eq!(stats.metrics.logical_bytes, 600);
        assert!(
            stats.metrics.slot_peak >= 1,
            "a run that dispatched work has a non-zero slot peak"
        );
        // wall_clock_ms is real elapsed time; it can round to zero on a fast
        // mock run, so assert the field exists rather than a positive lower
        // bound. `resources` is Some on Linux CI, None elsewhere: never asserted
        // as a fabricated value.
        let _ = stats.wall_clock_ms;
        // The same snapshot was published to the process-global store the MCP
        // accessor reads.
        assert!(crate::transfer_dag::engine_stats::latest().is_some());
    }

    /// DAG-P2-07 (block E): a cancelled batch still surfaces its real folded
    /// stats, now labeled `cancelled: true` so MCP/GUI consumers can tell the
    /// torn-down job from a completed one.
    #[tokio::test]
    async fn batch_dag_cancelled_job_surfaces_engine_stats_labeled_cancelled() {
        let executor = Arc::new(MockExecutor::new(1));
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            batch(vec![entry("a", 1), entry("b", 1)], 1),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(true)),
            None,
        )
        .await;

        assert!(result.cancelled);
        let stats = result
            .engine_stats
            .expect("a cancelled job still surfaces its real stats");
        assert!(
            stats.cancelled,
            "the engine stats label the torn-down job as cancelled"
        );
    }

    /// Runs one batch of `files` entries at `max_concurrent` against
    /// `endpoint`, building its controller from `registry` exactly as
    /// production builds it from the process-global one, and returns the most
    /// files the executor saw in flight together.
    async fn run_learning_job(
        registry: &Arc<crate::transfer_dag::AdaptiveProfileRegistry>,
        endpoint: &crate::transfer_dag::EndpointIdentity,
        files: usize,
        max_concurrent: u32,
    ) -> (TransferBatchResult, usize) {
        let aimd = batch_aimd_controller(
            &crate::transfer_dag::TransferBudget::from_file_slots(max_concurrent as u16),
            Some(crate::providers::ProviderType::WebDav),
            endpoint.clone(),
            Arc::clone(registry),
            AimdConfig::default(),
        );
        let executor = Arc::new(MockExecutor::new(8));
        let entries = (0..files).map(|i| entry(&format!("f{i}"), 1_000)).collect();
        let result = execute_batch_dag_with_aimd(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            batch(entries, max_concurrent),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
            aimd,
        )
        .await;
        (result, executor.peak())
    }

    /// #591: what a batch learns about a server must not make the next one
    /// slower without a congestion signal. The former job-end loop compared
    /// throughput across unlike jobs and, fed a concurrency of 1 by the
    /// frontier's fold, taught a server "one file at a time" after any two
    /// batches: a one-file job, then a faster eight-file job, and every batch
    /// after that ran serially. Each sequence here failed that way.
    #[tokio::test]
    async fn job_history_without_congestion_never_narrows_the_next_batch() {
        let sequences: [(&str, &[(usize, u32)]); 3] = [
            (
                "one file, then a selection",
                &[(1, 8), (8, 8), (8, 8), (2, 8), (8, 8)],
            ),
            (
                "setting raised from 1 to 8",
                &[(8, 1), (8, 8), (8, 2), (8, 8)],
            ),
            (
                "lower setting, then wider",
                &[(8, 3), (8, 8), (3, 8), (16, 8), (16, 8)],
            ),
        ];
        for (name, jobs) in sequences {
            let registry = Arc::new(crate::transfer_dag::AdaptiveProfileRegistry::new(
                crate::transfer_dag::AdaptiveProfileConfig::default(),
            ));
            let endpoint = crate::transfer_dag::EndpointIdentity::new("webdav", name, "");
            for (job, &(files, max_concurrent)) in jobs.iter().enumerate() {
                let (result, peak) =
                    run_learning_job(&registry, &endpoint, files, max_concurrent).await;
                assert_eq!(result.completed as usize, files, "{name}, job {job}");
                assert_eq!(
                    peak,
                    files.min(max_concurrent as usize),
                    "{name}, job {job}: {files} files at {max_concurrent} slots"
                );
            }
            assert!(
                registry.is_empty(),
                "{name}: a job without congestion teaches the server nothing"
            );
        }
    }

    /// The job's `slot_peak` is the most files that transferred together.
    /// The frontier folds per-file subgraphs, each of which reports 1 for a
    /// whole file, so before this the engine stats said 1 for every batch.
    #[tokio::test]
    async fn engine_stats_report_the_files_that_ran_together() {
        let registry = Arc::new(crate::transfer_dag::AdaptiveProfileRegistry::new(
            crate::transfer_dag::AdaptiveProfileConfig::default(),
        ));
        let endpoint = crate::transfer_dag::EndpointIdentity::new("webdav", "slot-peak", "");
        let (result, peak) = run_learning_job(&registry, &endpoint, 8, 8).await;
        assert_eq!(peak, 8);
        let stats = result.engine_stats.expect("a drained batch has stats");
        assert_eq!(stats.metrics.slot_peak, 8);

        let (result, peak) = run_learning_job(&registry, &endpoint, 6, 2).await;
        assert_eq!(peak, 2);
        assert_eq!(result.engine_stats.expect("stats").metrics.slot_peak, 2);
    }

    #[tokio::test]
    async fn batch_dag_failed_file_does_not_abort_remaining() {
        let mut executor = MockExecutor::new(1);
        executor.fail.insert("first".to_string());
        let executor = Arc::new(executor);

        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            batch(
                vec![entry("first", 10), entry("second", 20), entry("third", 30)],
                1,
            ),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;

        assert_eq!(result.failed, 1);
        assert_eq!(result.completed, 2);
        let executed = executor.executed();
        assert_eq!(executed.len(), 3, "a failed file must not abort the batch");
        assert!(executed.contains(&"second".to_string()));
        assert!(executed.contains(&"third".to_string()));
    }

    /// Deterministic AIMD for concurrency proofs: disabled (no shrink) and
    /// isolated from the process-global profile registry. Under a full
    /// `cargo test --lib` run, other suites seed `BatchSyncFile` for the
    /// shared mock endpoint (`unknown`/`batch-executor`); a learned File
    /// target of 1 would serialize dispatch and deadlock a 2-party
    /// rendezvous barrier until the outer timeout (Nightly Telemetry flake).
    fn concurrency_proof_aimd(file_slots: usize) -> Arc<crate::transfer_dag::AimdController> {
        use crate::transfer_dag::{AimdConfig, AimdController};
        Arc::new(AimdController::new(
            file_slots,
            1,
            1,
            1,
            AimdConfig {
                disabled: true,
                ..AimdConfig::default()
            },
        ))
    }

    fn concurrency_proof_caps(max_file_slots: u16) -> TransferCapabilities {
        TransferCapabilities {
            file_parallel: crate::transfer_dag::Capability::Supported,
            session_pool: crate::transfer_dag::Capability::Supported,
            max_file_slots: Some(max_file_slots),
            ..TransferCapabilities::default()
        }
    }

    #[tokio::test]
    async fn batch_dag_respects_file_slot_concurrency() {
        // Rendezvous barrier: the first two files must be concurrently
        // resident for the batch to finish at all, so peak==2 no longer
        // depends on a 15 ms wall-clock window. If the scheduler ignored the
        // slot cap, peak would exceed 2 and the assert below fails; if it
        // serialized, the barrier never releases and the timeout fails.
        //
        // Inject a disabled AIMD so process-global adaptive learning from
        // sibling tests cannot shrink File permits below 2 (see helper).
        let gate = Arc::new(Barrier::new(2));
        let executor = Arc::new(
            MockExecutor::new(8)
                .with_capabilities(concurrency_proof_caps(2))
                .with_rendezvous(Arc::clone(&gate)),
        );
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            execute_batch_dag_with_aimd(
                Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
                batch(
                    vec![entry("a", 1), entry("b", 1), entry("c", 1), entry("d", 1)],
                    2,
                ),
                Arc::clone(&executor),
                Arc::new(AtomicBool::new(false)),
                None,
                concurrency_proof_aimd(2),
            ),
        )
        .await
        .expect("two files must meet the rendezvous barrier under file_slots=2");

        assert_eq!(result.completed, 4);
        assert_eq!(executor.peak(), 2, "file_slots=2 must cap concurrency at 2");
    }

    #[tokio::test]
    async fn batch_dag_serializes_when_one_file_slot() {
        let executor = Arc::new(MockExecutor::new(8));
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            batch(vec![entry("a", 1), entry("b", 1), entry("c", 1)], 1),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;

        assert_eq!(result.completed, 3);
        assert_eq!(executor.peak(), 1, "file_slots=1 must force serialization");
    }

    #[tokio::test]
    async fn batch_dag_cancellation_skips_transfers() {
        let executor = Arc::new(MockExecutor::new(1));
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            batch(vec![entry("a", 1), entry("b", 1)], 1),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(true)),
            None,
        )
        .await;

        assert!(result.cancelled);
        assert_eq!(result.completed, 0);
        assert_eq!(result.failed, 0);
        assert!(
            executor.executed().is_empty(),
            "a pre-cancelled batch transfers nothing"
        );
    }

    #[tokio::test]
    async fn batch_dag_empty_batch_emits_lifecycle_and_zero_result() {
        let executor = Arc::new(MockExecutor::new(1));
        let sink = Arc::new(CountingSink::default());
        let result = execute_batch_dag(
            Arc::clone(&sink) as Arc<dyn TransferEventSink>,
            batch(vec![], 1),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;

        assert_eq!(result.total, 0);
        assert_eq!(result.completed, 0);
        assert!(executor.executed().is_empty());
        assert_eq!(sink.started.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(sink.completed.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(sink.progress.load(AtomicOrdering::SeqCst), 0);
    }

    #[tokio::test]
    async fn batch_dag_progress_observer_fires_once_per_file() {
        let executor = Arc::new(MockExecutor::new(1));
        let observed = Arc::new(AtomicUsize::new(0));
        let progress_observer: ProgressObserver = {
            let observed = Arc::clone(&observed);
            Arc::new(move |_snapshot| {
                observed.fetch_add(1, AtomicOrdering::SeqCst);
            })
        };

        execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            batch(vec![entry("a", 1), entry("b", 1)], 1),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            Some(progress_observer),
        )
        .await;

        assert_eq!(observed.load(AtomicOrdering::SeqCst), 2);
    }

    use crate::transfer_dag::session_pool::{
        SessionLeaseKind, SessionPoolCapacity, SessionPoolError, TransferSessionLease,
        TransferSessionPool,
    };

    struct AlwaysFailingPool;

    #[async_trait]
    impl TransferSessionPool for AlwaysFailingPool {
        async fn acquire(&self) -> Result<TransferSessionLease, SessionPoolError> {
            Err(SessionPoolError::Closed {
                kind: SessionLeaseKind::HttpClone,
                label: "always-failing".to_string(),
            })
        }
        fn label(&self) -> &str {
            "always-failing"
        }
        fn kind(&self) -> SessionLeaseKind {
            SessionLeaseKind::HttpClone
        }
        fn capacity(&self) -> SessionPoolCapacity {
            SessionPoolCapacity {
                kind: SessionLeaseKind::HttpClone,
                label: "always-failing".to_string(),
                max_leases: 1,
            }
        }
    }

    struct FailingPoolExecutor;

    #[async_trait]
    impl TransferExecutor for FailingPoolExecutor {
        async fn execute(&self, _entry: TransferEntry) -> TransferOutcome {
            unreachable!("execute() is unreachable when session_pool.acquire() always fails")
        }
        fn session_pool(&self, _max_concurrent: usize) -> TransferSessionPoolHandle {
            TransferSessionPoolHandle::new(AlwaysFailingPool)
        }
    }

    #[test]
    fn default_executor_capabilities_are_conservative_serial() {
        let executor = MockExecutor::new(1);
        let caps = executor.transfer_capabilities();
        assert_eq!(
            caps.file_parallel,
            crate::transfer_dag::Capability::Unsupported
        );
        assert_eq!(caps.max_file_slots, Some(1));
        assert_eq!(
            caps.multipart_upload,
            crate::transfer_dag::Capability::Unsupported
        );
        assert!(!executor.supports_multipart_wire());
    }

    #[tokio::test]
    async fn batch_dag_uses_executor_capability_snapshot_not_defaults() {
        let caps = multipart_caps(4, 5 * 1024 * 1024);
        let file_size = 20 * 1024 * 1024;
        let (_dir, path) = write_temp_file(file_size as usize);
        let executor = Arc::new(
            MockExecutor::new(4)
                .with_capabilities(caps)
                .with_multipart_wire(),
        );
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            upload_batch(
                vec![entry_with_local("big", file_size, path.to_str().unwrap())],
                4,
            ),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;
        assert_eq!(result.completed, 1);
        // Real per-part I/O: 1 begin + N parts + 1 complete, zero whole-file.
        assert_eq!(executor.transfer_calls(), 0);
        assert_eq!(executor.begin_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(executor.part_calls.load(AtomicOrdering::SeqCst), 4);
        assert_eq!(executor.complete_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(executor.abort_calls.load(AtomicOrdering::SeqCst), 0);
    }

    #[tokio::test]
    async fn batch_dag_independent_file_overlap_for_enabled_executor() {
        // Rendezvous barrier: two files must overlap for the batch to finish,
        // deterministically. A serialized scheduler deadlocks the barrier and
        // the timeout fails the test. Disabled AIMD: see concurrency_proof_aimd.
        let gate = Arc::new(Barrier::new(2));
        let executor = Arc::new(
            MockExecutor::new(4)
                .with_capabilities(concurrency_proof_caps(4))
                .with_rendezvous(Arc::clone(&gate)),
        );
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            execute_batch_dag_with_aimd(
                Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
                batch(
                    vec![entry("a", 1), entry("b", 1), entry("c", 1), entry("d", 1)],
                    4,
                ),
                Arc::clone(&executor),
                Arc::new(AtomicBool::new(false)),
                None,
                concurrency_proof_aimd(4),
            ),
        )
        .await
        .expect("independent files must overlap for a pool-enabled executor");
        assert_eq!(result.completed, 4);
        assert!(
            executor.peak() > 1,
            "independent files must overlap for a pool-enabled executor (peak={})",
            executor.peak()
        );
        assert!(executor.peak() <= 4);
    }

    #[tokio::test]
    async fn batch_dag_peak_bounded_by_min_of_file_slots_and_session_pool() {
        // Rendezvous barrier: the session pool (2 leases) must admit two
        // concurrent files for the batch to finish, so peak==2 is proven
        // without relying on sleep timing. Exceeding the pool cap trips the
        // assert; serializing trips the timeout. Disabled AIMD: see helper.
        let gate = Arc::new(Barrier::new(2));
        let executor = Arc::new(
            MockExecutor::new(2)
                .with_capabilities(concurrency_proof_caps(8))
                .with_rendezvous(Arc::clone(&gate)),
        );
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            execute_batch_dag_with_aimd(
                Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
                batch(
                    vec![entry("a", 1), entry("b", 1), entry("c", 1), entry("d", 1)],
                    4,
                ),
                Arc::clone(&executor),
                Arc::new(AtomicBool::new(false)),
                None,
                concurrency_proof_aimd(4),
            ),
        )
        .await
        .expect("the session pool must admit two concurrent files");
        assert_eq!(result.completed, 4);
        assert_eq!(executor.peak(), 2);
    }

    #[tokio::test]
    async fn batch_dag_session_pool_acquire_failure_is_counted_in_snapshot() {
        let executor = Arc::new(FailingPoolExecutor);
        let sink = Arc::new(CountingSink::default());
        let observed = Arc::new(AtomicUsize::new(0));
        let progress_observer: ProgressObserver = {
            let observed = Arc::clone(&observed);
            Arc::new(move |_snapshot| {
                observed.fetch_add(1, AtomicOrdering::SeqCst);
            })
        };

        let result = execute_batch_dag(
            Arc::clone(&sink) as Arc<dyn TransferEventSink>,
            batch(vec![entry("a", 1), entry("b", 1), entry("c", 1)], 2),
            executor,
            Arc::new(AtomicBool::new(false)),
            Some(progress_observer),
        )
        .await;

        assert_eq!(result.total, 3);
        assert_eq!(result.failed, 3);
        assert_eq!(result.completed, 0);
        assert_eq!(result.skipped, 0);
        assert_eq!(sink.progress.load(AtomicOrdering::SeqCst), 3);
        assert_eq!(observed.load(AtomicOrdering::SeqCst), 3);
    }

    // ---------------- DAG-P1-03 multipart wire tests -------------------------

    async fn wait_for_multipart_tasks(executor: &Arc<MockExecutor>) {
        // Dropping nested JoinSets aborts their tasks asynchronously. Waiting
        // for all executor owners also drains any Drop-scheduled abort.
        tokio::time::timeout(Duration::from_secs(5), async {
            while Arc::strong_count(executor) != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("all node and abort tasks must release the executor");
    }

    async fn drop_multipart_batch_at(stage: MultipartPause) {
        let (_dir, path) = write_temp_file(24);
        let mut exec = MockExecutor::new(4)
            .with_capabilities(multipart_caps(4, 8))
            .with_multipart_wire();
        exec.pause_multipart = Some(stage);
        if stage == MultipartPause::Abort {
            *exec.fail_part.lock().unwrap() = Some(("dropped".into(), 1));
        }
        let executor = Arc::new(exec);
        let sink = Arc::new(CountingSink::default());
        let task = tokio::spawn(execute_batch_dag(
            Arc::clone(&sink) as Arc<dyn TransferEventSink>,
            upload_batch(
                vec![entry_with_local("dropped", 24, path.to_str().unwrap())],
                4,
            ),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        ));
        tokio::time::timeout(Duration::from_secs(5), executor.pause_entered.notified())
            .await
            .expect("the batch must reach the selected in-flight operation");
        // Destroy the actual batch task, with neither cancellation flag set.
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        wait_for_multipart_tasks(&executor).await;
        let begun = stage != MultipartPause::Begin;
        assert_eq!(
            executor.begin_calls.load(AtomicOrdering::SeqCst),
            usize::from(begun)
        );
        assert_eq!(
            executor.abort_calls.load(AtomicOrdering::SeqCst),
            usize::from(begun)
        );
        assert_eq!(executor.complete_calls.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(sink.completed.load(AtomicOrdering::SeqCst), 0);
        let aborted = executor.aborted_uploads.lock().unwrap();
        if begun {
            assert_eq!(aborted[0].upload_id, "up-dropped");
            assert_eq!(aborted[0].remote_path, "/remote/dropped");
        } else {
            assert!(aborted.is_empty());
        }
    }

    #[tokio::test]
    async fn multipart_batch_hard_drop_during_part_aborts_the_open_upload() {
        drop_multipart_batch_at(MultipartPause::Part).await;
    }

    #[tokio::test]
    async fn multipart_batch_hard_drop_during_complete_aborts_the_open_upload() {
        drop_multipart_batch_at(MultipartPause::Complete).await;
    }

    #[tokio::test]
    async fn multipart_batch_hard_drop_during_abort_resends_the_abort() {
        drop_multipart_batch_at(MultipartPause::Abort).await;
    }

    #[tokio::test]
    async fn multipart_batch_hard_drop_before_begin_has_nothing_to_abort() {
        drop_multipart_batch_at(MultipartPause::Begin).await;
    }

    #[tokio::test]
    async fn multipart_batch_one_begin_n_parts_one_complete_zero_aborts() {
        let chunk = 8 * 1024;
        let file_size = 24 * 1024; // 3 parts
        let (_dir, path) = write_temp_file(file_size);
        let executor = Arc::new(
            MockExecutor::new(4)
                .with_capabilities(multipart_caps(4, chunk as u64))
                .with_multipart_wire(),
        );
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            upload_batch(
                vec![entry_with_local(
                    "m",
                    file_size as u64,
                    path.to_str().unwrap(),
                )],
                4,
            ),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;
        wait_for_multipart_tasks(&executor).await;
        assert_eq!(result.completed, 1);
        assert_eq!(result.failed, 0);
        assert_eq!(executor.begin_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(executor.part_calls.load(AtomicOrdering::SeqCst), 3);
        assert_eq!(executor.complete_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(executor.abort_calls.load(AtomicOrdering::SeqCst), 0);
        let mut nums = executor.part_numbers.lock().unwrap().clone();
        nums.sort();
        assert_eq!(nums, vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn multipart_batch_exact_byte_ranges_match_layout_helper() {
        use crate::transfer_dag::multipart_part_byte_len;
        let chunk = 10u64;
        let file_size = 25u64; // parts: 10, 10, 5
        let (_dir, path) = write_temp_file(file_size as usize);
        let executor = Arc::new(
            MockExecutor::new(4)
                .with_capabilities(multipart_caps(4, chunk))
                .with_multipart_wire(),
        );
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            upload_batch(
                vec![entry_with_local("r", file_size, path.to_str().unwrap())],
                4,
            ),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;
        assert_eq!(result.completed, 1);
        let lens = executor.part_byte_lens.lock().unwrap().clone();
        let expected: Vec<u64> = (0..3)
            .map(|i| multipart_part_byte_len(file_size, i, 3, chunk))
            .collect();
        // Order of completion may differ; compare as multisets.
        let mut got = lens;
        let mut exp = expected;
        got.sort();
        exp.sort();
        assert_eq!(got, exp);
        assert_eq!(got.iter().sum::<u64>(), file_size);
    }

    #[tokio::test]
    async fn multipart_batch_cap1_preserves_monotonic_wire_order() {
        let chunk = 8u64;
        let file_size = 24u64;
        let (_dir, path) = write_temp_file(file_size as usize);
        let mut exec = MockExecutor::new(4)
            .with_capabilities(multipart_caps(1, chunk))
            .with_multipart_wire();
        exec.part_delay = Duration::from_millis(5);
        let executor = Arc::new(exec);
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            upload_batch(
                vec![entry_with_local("s", file_size, path.to_str().unwrap())],
                4,
            ),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;
        assert_eq!(result.completed, 1);
        let nums = executor.part_numbers.lock().unwrap().clone();
        assert_eq!(nums, vec![1, 2, 3], "cap=1 must wire parts in order");
        assert_eq!(executor.part_peak(), 1);
    }

    #[tokio::test]
    async fn multipart_batch_cap_gt1_shows_real_part_overlap() {
        let chunk = 8u64;
        let file_size = 32u64; // 4 parts
        let (_dir, path) = write_temp_file(file_size as usize);
        let mut exec = MockExecutor::new(4)
            .with_capabilities(multipart_caps(4, chunk))
            .with_multipart_wire();
        exec.part_delay = Duration::from_millis(40);
        let executor = Arc::new(exec);
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            upload_batch(
                vec![entry_with_local("o", file_size, path.to_str().unwrap())],
                4,
            ),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;
        assert_eq!(result.completed, 1);
        assert!(
            executor.part_peak() > 1,
            "cap>1 must overlap parts (peak={})",
            executor.part_peak()
        );
        assert!(executor.part_peak() <= 4);
    }

    #[tokio::test]
    async fn multipart_batch_budget_exposes_chunk_slots() {
        let config = TransferBatchConfig {
            max_concurrent: 3,
            max_retries: 0,
            timeout_ms: 30_000,
            max_backlog: crate::transfer_domain::default_transfer_max_backlog(),
            schedule: Default::default(),
        };
        let caps = multipart_caps(4, 1024);
        let budget = config.transfer_budget_for_capabilities(&caps);
        assert_eq!(budget.file_slots, 3);
        assert_eq!(budget.chunk_slots, 4);
        assert!(budget.disk_read_slots >= 4);
    }

    #[tokio::test]
    async fn multipart_batch_begin_failure_no_part_complete_one_failed() {
        let chunk = 8u64;
        let file_size = 24u64;
        let (_dir, path) = write_temp_file(file_size as usize);
        let exec = MockExecutor::new(4)
            .with_capabilities(multipart_caps(4, chunk))
            .with_multipart_wire();
        exec.fail_begin_for
            .lock()
            .unwrap()
            .insert("bad".to_string());
        let executor = Arc::new(exec);
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            upload_batch(
                vec![entry_with_local("bad", file_size, path.to_str().unwrap())],
                4,
            ),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;
        assert_eq!(result.failed, 1);
        assert_eq!(result.completed, 0);
        assert_eq!(executor.part_calls.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(executor.complete_calls.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(executor.abort_calls.load(AtomicOrdering::SeqCst), 0);
    }

    #[tokio::test]
    async fn multipart_batch_part_failure_aborts_once_and_continues_sibling_file() {
        let chunk = 8u64;
        let file_size = 24u64;
        let (_dir, path_a) = write_temp_file(file_size as usize);
        let (_dir2, path_b) = write_temp_file(file_size as usize);
        let exec = MockExecutor::new(4)
            .with_capabilities(multipart_caps(4, chunk))
            .with_multipart_wire();
        *exec.fail_part.lock().unwrap() = Some(("fail".to_string(), 2));
        let executor = Arc::new(exec);
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            upload_batch(
                vec![
                    entry_with_local("fail", file_size, path_a.to_str().unwrap()),
                    entry_with_local("ok", file_size, path_b.to_str().unwrap()),
                ],
                4,
            ),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;
        wait_for_multipart_tasks(&executor).await;
        assert_eq!(result.failed, 1);
        assert_eq!(result.completed, 1);
        assert_eq!(executor.abort_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(executor.complete_calls.load(AtomicOrdering::SeqCst), 1);
        assert!(executor.executed().contains(&"ok".to_string()));
    }

    /// Last batch snapshot a test observer saw.
    fn last_snapshot_observer() -> (
        Arc<StdMutex<Option<BatchProgressSnapshot>>>,
        crate::transfer_orchestrator::ProgressObserver,
    ) {
        let last = Arc::new(StdMutex::new(None));
        let sink = Arc::clone(&last);
        let observer: crate::transfer_orchestrator::ProgressObserver =
            Arc::new(move |snapshot| *sink.lock().unwrap() = Some(snapshot));
        (last, observer)
    }

    /// An engine fault inside a multipart file (a part task panics) skips
    /// CommitTemp. The begun upload is still aborted once, the file is counted
    /// failed once and leaves `active`, and the sibling file completes.
    #[tokio::test]
    async fn multipart_engine_fault_aborts_the_upload_and_settles_the_file() {
        let chunk = 8u64;
        let file_size = 24u64;
        let (_dir, path_a) = write_temp_file(file_size as usize);
        let (_dir2, path_b) = write_temp_file(file_size as usize);
        let exec = MockExecutor::new(4)
            .with_capabilities(multipart_caps(4, chunk))
            .with_multipart_wire();
        *exec.panic_part.lock().unwrap() = Some(("doomed".to_string(), 2));
        let executor = Arc::new(exec);
        let (last, observer) = last_snapshot_observer();
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            upload_batch(
                vec![
                    entry_with_local("doomed", file_size, path_a.to_str().unwrap()),
                    entry_with_local("ok", file_size, path_b.to_str().unwrap()),
                ],
                4,
            ),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            Some(observer),
        )
        .await;
        assert_eq!(result.failed, 1, "the faulted file is counted failed");
        assert_eq!(result.completed, 1);
        assert_eq!(executor.begin_calls.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(executor.abort_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(executor.complete_calls.load(AtomicOrdering::SeqCst), 1);
        let last = last.lock().unwrap().clone().expect("a snapshot");
        assert_eq!(last.active, 0, "no file is left active");
        assert_eq!(last.failed + last.completed, 2);
    }

    /// The whole-file sibling: an engine fault inside `execute` leaves the
    /// file counted failed and out of `active`, not dropped from the totals.
    #[tokio::test]
    async fn whole_file_engine_fault_settles_the_file() {
        let mut executor = MockExecutor::new(2);
        executor.panic.insert("doomed".to_string());
        let executor = Arc::new(executor);
        let (last, observer) = last_snapshot_observer();
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            batch(vec![entry("doomed", 100), entry("ok", 200)], 2),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            Some(observer),
        )
        .await;
        assert_eq!(result.failed, 1, "the faulted file is counted failed");
        assert_eq!(result.completed, 1);
        let last = last.lock().unwrap().clone().expect("a snapshot");
        assert_eq!(last.active, 0, "no file is left active");
    }

    #[tokio::test]
    async fn multipart_batch_complete_failure_aborts_once() {
        let chunk = 8u64;
        let file_size = 16u64;
        let (_dir, path) = write_temp_file(file_size as usize);
        let exec = MockExecutor::new(4)
            .with_capabilities(multipart_caps(4, chunk))
            .with_multipart_wire();
        exec.fail_complete_for
            .lock()
            .unwrap()
            .insert("c".to_string());
        let executor = Arc::new(exec);
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            upload_batch(
                vec![entry_with_local("c", file_size, path.to_str().unwrap())],
                4,
            ),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;
        wait_for_multipart_tasks(&executor).await;
        assert_eq!(result.failed, 1);
        assert_eq!(executor.complete_calls.load(AtomicOrdering::SeqCst), 0);
        // complete was attempted (fail before increment) — check abort
        assert_eq!(executor.abort_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(executor.part_calls.load(AtomicOrdering::SeqCst), 2);
    }

    #[tokio::test]
    async fn multipart_batch_unconfirmed_complete_is_not_aborted() {
        let chunk = 8u64;
        let file_size = 16u64;
        let (_dir, path) = write_temp_file(file_size as usize);
        let exec = MockExecutor::new(4)
            .with_capabilities(multipart_caps(4, chunk))
            .with_multipart_wire();
        exec.unconfirmed_complete_for
            .lock()
            .unwrap()
            .insert("c".to_string());
        let executor = Arc::new(exec);
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            upload_batch(
                vec![entry_with_local("c", file_size, path.to_str().unwrap())],
                4,
            ),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;
        wait_for_multipart_tasks(&executor).await;
        assert_eq!(result.failed, 1);
        assert_eq!(executor.complete_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(executor.abort_calls.load(AtomicOrdering::SeqCst), 0);
        let errors = executor.file_errors.lock().unwrap().clone();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].kind, TransferFailureKind::SessionUnconfirmed);
    }

    #[tokio::test]
    async fn multipart_batch_refusal_quoting_marker_still_aborts() {
        let chunk = 8u64;
        let file_size = 16u64;
        let (_dir, path) = write_temp_file(file_size as usize);

        // Case 1: a server 422 refusal whose body quotes APPLIED_UNCONFIRMED
        // must not become SessionUnconfirmed: it must still abort the open
        // session and preserve its retryability.
        let refusal_provider = crate::providers::ProviderError::TransferFailed(format!(
            "Nextcloud assemble failed: 422 {} rejected",
            crate::providers::APPLIED_UNCONFIRMED
        ));
        let refusal_failure =
            crate::transfer_multipart::transfer_failure_from_provider(&refusal_provider, None);
        assert_ne!(
            refusal_failure.kind,
            TransferFailureKind::SessionUnconfirmed
        );
        assert!(refusal_failure.retryable);

        let exec_refusal = MockExecutor::new(4)
            .with_capabilities(multipart_caps(4, chunk))
            .with_multipart_wire();
        exec_refusal
            .complete_error_for
            .lock()
            .unwrap()
            .insert("r".to_string(), refusal_failure.clone());
        let executor_refusal = Arc::new(exec_refusal);
        let result_refusal = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            upload_batch(
                vec![entry_with_local("r", file_size, path.to_str().unwrap())],
                4,
            ),
            Arc::clone(&executor_refusal),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;
        wait_for_multipart_tasks(&executor_refusal).await;
        assert_eq!(result_refusal.failed, 1);
        assert_eq!(
            executor_refusal.complete_calls.load(AtomicOrdering::SeqCst),
            1
        );
        assert_eq!(executor_refusal.abort_calls.load(AtomicOrdering::SeqCst), 1);
        let refusal_errors = executor_refusal.file_errors.lock().unwrap().clone();
        assert_eq!(refusal_errors.len(), 1);
        assert_ne!(
            refusal_errors[0].kind,
            TransferFailureKind::SessionUnconfirmed
        );
        assert!(refusal_errors[0].retryable);

        // Case 2: a genuine marker-prefixed unconfirmed finish must stay
        // SessionUnconfirmed (non-retryable) and skip abort.
        let genuine_provider =
            crate::providers::applied_unconfirmed("finish timed out after sending".to_string());
        let genuine_failure =
            crate::transfer_multipart::transfer_failure_from_provider(&genuine_provider, None);
        assert_eq!(
            genuine_failure.kind,
            TransferFailureKind::SessionUnconfirmed
        );
        assert!(!genuine_failure.retryable);

        let exec_genuine = MockExecutor::new(4)
            .with_capabilities(multipart_caps(4, chunk))
            .with_multipart_wire();
        exec_genuine
            .complete_error_for
            .lock()
            .unwrap()
            .insert("g".to_string(), genuine_failure);
        let executor_genuine = Arc::new(exec_genuine);
        let result_genuine = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            upload_batch(
                vec![entry_with_local("g", file_size, path.to_str().unwrap())],
                4,
            ),
            Arc::clone(&executor_genuine),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;
        wait_for_multipart_tasks(&executor_genuine).await;
        assert_eq!(result_genuine.failed, 1);
        assert_eq!(
            executor_genuine.complete_calls.load(AtomicOrdering::SeqCst),
            1
        );
        assert_eq!(executor_genuine.abort_calls.load(AtomicOrdering::SeqCst), 0);
        let genuine_errors = executor_genuine.file_errors.lock().unwrap().clone();
        assert_eq!(genuine_errors.len(), 1);
        assert_eq!(
            genuine_errors[0].kind,
            TransferFailureKind::SessionUnconfirmed
        );
        assert!(!genuine_errors[0].retryable);
    }

    #[tokio::test]
    async fn multipart_batch_pre_cancel_no_begin_part_complete_abort() {
        let chunk = 8u64;
        let file_size = 24u64;
        let (_dir, path) = write_temp_file(file_size as usize);
        let executor = Arc::new(
            MockExecutor::new(4)
                .with_capabilities(multipart_caps(4, chunk))
                .with_multipart_wire(),
        );
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            upload_batch(
                vec![entry_with_local("x", file_size, path.to_str().unwrap())],
                4,
            ),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(true)),
            None,
        )
        .await;
        assert!(result.cancelled);
        assert_eq!(result.completed, 0);
        assert_eq!(result.failed, 0);
        assert_eq!(executor.begin_calls.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(executor.part_calls.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(executor.complete_calls.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(executor.abort_calls.load(AtomicOrdering::SeqCst), 0);
    }

    /// #591: the batch flag means "start no further file". The GUI's first
    /// Stop raises only that flag and promises the files in flight finish; a
    /// multipart file whose session has begun is in flight, so it must not be
    /// aborted part-way by it. Before the fix every part node re-read the flag
    /// and the file was aborted after its first part.
    async fn run_multipart_with_stop_on_first_part(
        files: usize,
        max_concurrent: u32,
        hard: bool,
    ) -> (TransferBatchResult, Arc<MockExecutor>) {
        let chunk = 8u64;
        let file_size = 24u64; // 3 parts each
        let dir = tempfile::tempdir().expect("tempdir");
        let entries = (0..files)
            .map(|i| {
                let path = dir.path().join(format!("source{i}.bin"));
                std::fs::write(&path, vec![7u8; file_size as usize]).expect("write");
                entry_with_local(&format!("m{i}"), file_size, path.to_str().unwrap())
            })
            .collect();
        let mut mock = MockExecutor::new(4)
            .with_capabilities(multipart_caps(1, chunk))
            .with_multipart_wire();
        mock.part_delay = Duration::from_millis(40);
        let executor = Arc::new(mock);
        let stop = Arc::new(AtomicBool::new(false));
        let watcher = {
            let executor = Arc::clone(&executor);
            let stop = Arc::clone(&stop);
            tokio::spawn(async move {
                while executor.part_calls.load(AtomicOrdering::SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                if hard {
                    // A hard cancel reaches the executor's token as well.
                    executor.cancelled.store(true, Ordering::Relaxed);
                }
                stop.store(true, Ordering::Relaxed);
            })
        };
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            upload_batch(entries, max_concurrent),
            Arc::clone(&executor),
            Arc::clone(&stop),
            None,
        )
        .await;
        watcher.await.expect("watcher");
        (result, executor)
    }

    /// A local file rewritten while its parts are in flight is not completed:
    /// the parts are read at their own offsets, so the object would be a
    /// mixture of two versions. The session is aborted instead (before the
    /// check the complete was sent).
    #[tokio::test]
    async fn multipart_upload_of_a_file_rewritten_during_its_parts_is_not_completed() {
        let chunk = 8u64;
        let file_size = 24u64; // 3 parts
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("source.bin");
        std::fs::write(&path, vec![b'A'; file_size as usize]).expect("write");
        let entries = vec![entry_with_local("m", file_size, path.to_str().unwrap())];
        let mut mock = MockExecutor::new(4)
            .with_capabilities(multipart_caps(1, chunk))
            .with_multipart_wire();
        mock.part_delay = Duration::from_millis(40);
        let executor = Arc::new(mock);
        let rewriter = {
            let executor = Arc::clone(&executor);
            let path = path.clone();
            tokio::spawn(async move {
                while executor.part_calls.load(AtomicOrdering::SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
                std::fs::write(&path, vec![b'B'; file_size as usize]).unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(modified + Duration::from_secs(5))
                    .unwrap();
            })
        };
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            upload_batch(entries, 4),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;
        rewriter.await.expect("rewriter");
        assert_eq!(result.failed, 1, "{result:?}");
        assert_eq!(result.completed, 0);
        assert_eq!(executor.complete_calls.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(executor.abort_calls.load(AtomicOrdering::SeqCst), 1);
    }

    /// Parts cut for a size the file no longer has when the upload starts are
    /// never sent, whether the file grew (they would upload it truncated) or
    /// shrank (they would read past its end): the file fails at admission,
    /// before its multipart session is begun.
    #[tokio::test]
    async fn multipart_upload_planned_for_another_size_fails_before_its_session() {
        for actual in [30usize, 16] {
            let chunk = 8u64;
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("source.bin");
            std::fs::write(&path, vec![b'A'; actual]).expect("write");
            // The scan saw 24 bytes; the file has `actual` by the time the upload runs.
            let entries = vec![entry_with_local("m", 24, path.to_str().unwrap())];
            let executor = Arc::new(
                MockExecutor::new(4)
                    .with_capabilities(multipart_caps(1, chunk))
                    .with_multipart_wire(),
            );
            let result = execute_batch_dag(
                Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
                upload_batch(entries, 4),
                Arc::clone(&executor),
                Arc::new(AtomicBool::new(false)),
                None,
            )
            .await;
            assert_eq!(result.failed, 1, "{result:?}");
            assert_eq!(executor.begin_calls.load(AtomicOrdering::SeqCst), 0);
            assert_eq!(executor.part_calls.load(AtomicOrdering::SeqCst), 0);
            assert_eq!(executor.complete_calls.load(AtomicOrdering::SeqCst), 0);
            assert_eq!(executor.abort_calls.load(AtomicOrdering::SeqCst), 0);
            let errors = executor.file_errors.lock().unwrap();
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert_eq!(errors[0].kind, TransferFailureKind::LocalIo);
            assert!(!errors[0].retryable, "a refused plan is not retried as is");
            assert!(
                errors[0].message.contains(&format!(
                    "has {actual} bytes but its parts were planned for 24 bytes"
                )),
                "{}",
                errors[0].message
            );
        }
    }

    /// A multipart file that cannot be observed fails before its multipart
    /// session is begun or any part is read: the complete could never be
    /// checked.
    #[tokio::test]
    async fn multipart_upload_of_a_file_that_cannot_be_observed_fails_before_its_parts() {
        let entries = vec![entry("missing", 24)];
        let executor = Arc::new(
            MockExecutor::new(4)
                .with_capabilities(multipart_caps(1, 8))
                .with_multipart_wire(),
        );
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            upload_batch(entries, 4),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;
        assert_eq!(result.failed, 1, "{result:?}");
        assert_eq!(executor.begin_calls.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(executor.part_calls.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(executor.complete_calls.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(executor.abort_calls.load(AtomicOrdering::SeqCst), 0);
        let errors = executor.file_errors.lock().unwrap();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].kind, TransferFailureKind::LocalIo);
        assert!(
            !errors[0].retryable,
            "an unreadable source is not retried as is"
        );
        assert!(
            errors[0]
                .message
                .contains("cannot be read before its parts are"),
            "{}",
            errors[0].message
        );
    }

    #[tokio::test]
    async fn multipart_soft_stop_after_begin_lets_the_file_finish() {
        let (result, executor) = run_multipart_with_stop_on_first_part(1, 4, false).await;
        assert_eq!(result.completed, 1, "{result:?}");
        assert_eq!(result.failed, 0);
        assert_eq!(executor.part_calls.load(AtomicOrdering::SeqCst), 3);
        assert_eq!(executor.complete_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(executor.abort_calls.load(AtomicOrdering::SeqCst), 0);
    }

    #[tokio::test]
    async fn multipart_soft_stop_starts_no_further_file() {
        let (result, executor) = run_multipart_with_stop_on_first_part(2, 1, false).await;
        assert_eq!(
            result.completed, 1,
            "the file in flight finishes: {result:?}"
        );
        assert_eq!(
            executor.begin_calls.load(AtomicOrdering::SeqCst),
            1,
            "the second file never begins"
        );
        assert_eq!(executor.abort_calls.load(AtomicOrdering::SeqCst), 0);
    }

    #[tokio::test]
    async fn multipart_hard_cancel_after_begin_still_aborts_the_file() {
        let (result, executor) = run_multipart_with_stop_on_first_part(1, 4, true).await;
        assert_eq!(result.completed, 0, "{result:?}");
        assert_eq!(executor.complete_calls.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(executor.abort_calls.load(AtomicOrdering::SeqCst), 1);
    }

    /// Swap `path` to another file of the same length and time, keeping the
    /// original aside, or put the original back. Both ends of the swap leave
    /// size, time and identity of the original, which is the case a check at
    /// the commit alone cannot see.
    fn swap_source(path: &std::path::Path, to_other: bool) {
        let aside = path.with_extension("original");
        if to_other {
            let mtime = std::fs::metadata(path).unwrap().modified().unwrap();
            let len = std::fs::metadata(path).unwrap().len() as usize;
            std::fs::rename(path, &aside).expect("set the original aside");
            std::fs::write(path, vec![0xEEu8; len]).expect("write the other file");
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(mtime)
                .unwrap();
        } else {
            #[cfg(windows)]
            std::fs::remove_file(path).expect("remove the other file");
            std::fs::rename(&aside, path).expect("restore the original");
        }
    }

    /// A path swapped to another file after the first part and restored
    /// after the second must not commit a mixture: every part read is pinned
    /// to the file observed before the first, so the second part is refused
    /// at its read and is never sent.
    #[tokio::test]
    async fn multipart_batch_refuses_a_part_read_from_a_swapped_path() {
        let chunk = 8u64;
        let file_size = 24u64;
        let (_dir, path) = write_temp_file(file_size as usize);
        let mut mock = MockExecutor::new(4)
            .with_capabilities(multipart_caps(1, chunk))
            .with_multipart_wire();
        let hook_path = path.clone();
        mock.part_hook = StdMutex::new(Some(Box::new(move |part| match part {
            1 => swap_source(&hook_path, true),
            2 => swap_source(&hook_path, false),
            _ => {}
        })));
        let executor = Arc::new(mock);
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            upload_batch(
                vec![entry_with_local("swap", file_size, path.to_str().unwrap())],
                1,
            ),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;
        assert_eq!(result.completed, 0, "{result:?}");
        assert_eq!(result.failed, 1, "{result:?}");
        assert_eq!(
            executor.part_calls.load(AtomicOrdering::SeqCst),
            1,
            "the part read from the other file is refused before it is sent"
        );
        assert_eq!(executor.complete_calls.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(executor.abort_calls.load(AtomicOrdering::SeqCst), 1);
    }

    #[tokio::test]
    async fn multipart_batch_progress_once_per_file_bytes_after_complete() {
        let chunk = 8u64;
        let file_size = 24u64;
        let (_dir, path) = write_temp_file(file_size as usize);
        let executor = Arc::new(
            MockExecutor::new(4)
                .with_capabilities(multipart_caps(4, chunk))
                .with_multipart_wire(),
        );
        let sink = Arc::new(CountingSink::default());
        let result = execute_batch_dag(
            Arc::clone(&sink) as Arc<dyn TransferEventSink>,
            upload_batch(
                vec![entry_with_local("p", file_size, path.to_str().unwrap())],
                4,
            ),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;
        assert_eq!(result.completed, 1);
        // One progress emission for the one file (not per part).
        assert_eq!(sink.progress.load(AtomicOrdering::SeqCst), 1);
        // Bytes credited after complete (via result bookkeeping in snapshot).
        // We don't expose snapshot; completed=1 and size accounted in run.
        assert_eq!(result.failed, 0);
    }

    #[tokio::test]
    async fn multipart_batch_conservative_executor_fails_preflight() {
        // Multipart caps but no wire support → fail closed, no silent default.
        let caps = multipart_caps(4, 8);
        let file_size = 24u64;
        let (_dir, path) = write_temp_file(file_size as usize);
        let executor = Arc::new(MockExecutor::new(4).with_capabilities(caps));
        assert!(!executor.supports_multipart_wire());
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            upload_batch(
                vec![entry_with_local("c", file_size, path.to_str().unwrap())],
                4,
            ),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;
        assert_eq!(result.failed, 1);
        assert_eq!(result.completed, 0);
        assert_eq!(executor.begin_calls.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(executor.part_calls.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(executor.transfer_calls(), 0);
    }

    #[tokio::test]
    async fn multipart_batch_session_lease_bounds_concurrent_files() {
        // Session capacity 1: two multipart files must serialize on lease.
        let chunk = 8u64;
        let file_size = 16u64;
        let (_d1, p1) = write_temp_file(file_size as usize);
        let (_d2, p2) = write_temp_file(file_size as usize);
        let mut exec = MockExecutor::new(1)
            .with_capabilities(multipart_caps(4, chunk))
            .with_multipart_wire();
        exec.part_delay = Duration::from_millis(20);
        let executor = Arc::new(exec);
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            upload_batch(
                vec![
                    entry_with_local("a", file_size, p1.to_str().unwrap()),
                    entry_with_local("b", file_size, p2.to_str().unwrap()),
                ],
                4,
            ),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;
        assert_eq!(result.completed, 2);
        // Two begins, two completes — session released between files.
        assert_eq!(executor.begin_calls.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(executor.complete_calls.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(executor.abort_calls.load(AtomicOrdering::SeqCst), 0);
    }

    /// One session slot and one governor slot. Both files enter the session
    /// acquire before either is admitted, and the governor slot is still free
    /// at that point. They then both finish. Chunk scheduling is unchanged:
    /// multipart begin still runs only after both leases are held.
    #[tokio::test]
    async fn whole_file_and_multipart_finish_on_one_session_and_one_governor_slot() {
        use crate::transfer_dag::session_pool::TwoPartySessionPool;
        use crate::transfer_dag::{DiskDirection, GlobalTransferGovernor, GovernorConfig};

        let (_dir, path) = write_temp_file(16);
        let path_str = path.to_str().expect("utf8 temp path").to_string();
        let governor = GlobalTransferGovernor::new(GovernorConfig {
            buffer_bytes: 0,
            bandwidth_bps: 0,
            endpoint_slots: 1,
            disk_device_slots: 1,
        });
        let executor = Arc::new(
            MockExecutor::new(1)
                .with_multipart_wire()
                .with_rendezvous(Arc::new(Barrier::new(1))),
        );
        let endpoint = executor.endpoint_identity().await;
        let endpoint_gov = governor.endpoint(&endpoint);
        let disk_gov = governor.disk_for_path(&path);
        let session_pool =
            TransferSessionPoolHandle::new(TwoPartySessionPool::new("lease-order", {
                let endpoint_gov = Arc::clone(&endpoint_gov);
                let disk_gov = Arc::clone(&disk_gov);
                move || {
                    assert_eq!(
                        endpoint_gov.available_ops(),
                        1,
                        "endpoint slot taken before both files were waiting on the session"
                    );
                    assert_eq!(
                        disk_gov.available(DiskDirection::Read),
                        1,
                        "disk slot taken before both files were waiting on the session"
                    );
                }
            }));
        let progress = Mutex::new(BatchProgressSnapshot {
            batch_id: "lease-order".into(),
            total: 2,
            ..BatchProgressSnapshot::default()
        });
        let sink: Arc<dyn TransferEventSink> = Arc::new(CountingSink::default());
        let cancel = AtomicBool::new(false);
        let file_counters = FileMetricCounters::default();
        let whole = entry_with_local("whole", 16, &path_str);
        let multi = entry_with_local("multi", 16, &path_str);
        let nodes = HashMap::from([(0usize, 0usize)]);
        let entries = vec![whole];
        let runtime = Arc::new(MultipartFileRuntime {
            state: MultipartFileState::new(
                MultipartLayout::from_profile(16, 2, 8, &path_str),
                HashMap::new(),
            ),
            session_lease: Mutex::new(SessionLeaseSlot::Vacant),
            governor_lease: Mutex::new(None),
            abort_guard: std::sync::Mutex::new(None),
            finish_dispatched: Arc::new(AtomicBool::new(false)),
            source: crate::providers::upload_source::UploadSource::observe(&path_str)
                .await
                .expect("observe the temp file"),
        });

        let whole_outcome = run_whole_file_node(
            0,
            TransferDirection::Upload,
            &nodes,
            &entries,
            &executor,
            &cancel,
            &session_pool,
            governor.as_ref(),
            &progress,
            &sink,
            None,
            &file_counters,
        );
        let multi_outcome = async {
            let outcome = acquire_multipart_file(
                &runtime,
                &multi,
                &executor,
                &cancel,
                &session_pool,
                &progress,
                governor.as_ref(),
            )
            .await;
            // The file keeps its leases until commit. Release them so the
            // other file, if it is waiting on the one session slot, can finish.
            *runtime.session_lease.lock().await = SessionLeaseSlot::Vacant;
            *runtime.governor_lease.lock().await = None;
            outcome
        };

        let (whole_outcome, multi_outcome) = tokio::join!(whole_outcome, multi_outcome);
        assert_eq!(whole_outcome, NodeOutcome::Completed);
        assert_eq!(multi_outcome, NodeOutcome::Completed);
        assert_eq!(executor.begin_calls.load(AtomicOrdering::SeqCst), 1);
        assert!(executor.executed().contains(&"whole".to_string()));
        assert_eq!(endpoint_gov.available_ops(), 1);
        assert_eq!(disk_gov.available(DiskDirection::Read), 1);
    }

    #[test]
    fn whole_file_dedupe_seam_absent_from_production_batch_runner() {
        // Production code must not keep the whole-file multipart no-op seam.
        // Strip the test module so this assertion itself cannot match.
        let src = include_str!("transfer_dag_batch.rs");
        let prod = src.split("#[cfg(test)]").next().expect("prod section");
        assert!(
            !prod.contains("entry_transferred"),
            "production batch runner must not contain the whole-file dedupe seam"
        );
    }

    // ── DAG-P1-04: typed file failures → AIMD without aborting the batch ──

    #[tokio::test]
    async fn p1_04_whole_file_429_halves_file_target_and_sibling_completes() {
        use crate::transfer_dag::adaptive::{AdaptiveClass, AimdConfig, AimdController};

        let executor = MockExecutor::new(8);
        executor.set_typed_fail("bad", TransferFailureKind::RateLimited, Some(12));
        let executor = Arc::new(executor);
        let sink = Arc::new(CountingSink::default());
        let aimd = Arc::new(AimdController::new(8, 1, 1, 1, AimdConfig::default()));

        let result = execute_batch_dag_with_aimd(
            Arc::clone(&sink) as Arc<dyn TransferEventSink>,
            batch(vec![entry("bad", 100), entry("good", 200)], 8),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
            Arc::clone(&aimd),
        )
        .await;

        assert_eq!(result.failed, 1, "snapshot counts one failure");
        assert_eq!(result.completed, 1, "independent file completes");
        assert!(!result.cancelled);
        assert_eq!(aimd.target(AdaptiveClass::File), 4, "8 → 4 on typed 429");
        // Exactly one progress event per file (failed + success).
        assert_eq!(sink.progress.load(AtomicOrdering::SeqCst), 2);
        let executed = executor.executed();
        assert!(executed.contains(&"good".to_string()));
        assert!(executed.contains(&"bad".to_string()));
    }

    #[tokio::test]
    async fn p1_04_whole_file_non_congestion_does_not_shrink() {
        use crate::transfer_dag::adaptive::{AdaptiveClass, AimdConfig, AimdController};

        for kind in [
            TransferFailureKind::Auth,
            TransferFailureKind::NotFound,
            TransferFailureKind::PermissionDenied,
            TransferFailureKind::QuotaExceeded,
            TransferFailureKind::FileTooLarge,
            TransferFailureKind::LocalIo,
            TransferFailureKind::RemoteIo,
            TransferFailureKind::Unknown,
        ] {
            let executor = MockExecutor::new(8);
            executor.set_typed_fail("bad", kind, None);
            let executor = Arc::new(executor);
            let aimd = Arc::new(AimdController::new(8, 1, 1, 1, AimdConfig::default()));
            let result = execute_batch_dag_with_aimd(
                Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
                batch(vec![entry("bad", 10), entry("good", 20)], 8),
                Arc::clone(&executor),
                Arc::new(AtomicBool::new(false)),
                None,
                Arc::clone(&aimd),
            )
            .await;
            assert_eq!(result.failed, 1, "{kind:?}");
            assert_eq!(result.completed, 1, "{kind:?}");
            assert_eq!(
                aimd.target(AdaptiveClass::File),
                8,
                "{kind:?} must not shrink"
            );
        }
    }

    #[tokio::test]
    async fn p1_04_session_acquire_failure_visible_not_congestion() {
        use crate::transfer_dag::adaptive::{AdaptiveClass, AimdConfig, AimdController};

        let aimd = Arc::new(AimdController::new(8, 1, 1, 1, AimdConfig::default()));
        let result = execute_batch_dag_with_aimd(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            batch(vec![entry("a", 1), entry("b", 1)], 8),
            Arc::new(FailingPoolExecutor),
            Arc::new(AtomicBool::new(false)),
            None,
            Arc::clone(&aimd),
        )
        .await;
        assert_eq!(result.failed, 2);
        assert_eq!(result.completed, 0);
        assert_eq!(
            aimd.target(AdaptiveClass::File),
            8,
            "session-acquire Unknown is not congestion"
        );
    }

    #[tokio::test]
    async fn p1_04_multipart_part_failure_one_file_decrease_not_two() {
        use crate::transfer_dag::adaptive::{AdaptiveClass, AimdConfig, AimdController};

        // Two parts; both can fail, but commit is the single file terminal →
        // at most one File-class decrease.
        let caps = multipart_caps(4, 8);
        let file_size = 16u64;
        let (_dir, path) = write_temp_file(file_size as usize);
        let executor = MockExecutor::new(4)
            .with_capabilities(caps)
            .with_multipart_wire();
        // Both sibling parts fail with congestion; first-wins records one
        // RateLimited and commit must apply exactly one File-class decrease.
        executor.set_typed_part_fail("mp", 1, TransferFailureKind::RateLimited, Some(20));
        executor.set_typed_part_fail("mp", 2, TransferFailureKind::RateLimited, Some(20));
        let executor = Arc::new(executor);
        let aimd = Arc::new(AimdController::new(8, 4, 1, 1, AimdConfig::default()));

        let result = execute_batch_dag_with_aimd(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            upload_batch(
                vec![entry_with_local("mp", file_size, path.to_str().unwrap())],
                8,
            ),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
            Arc::clone(&aimd),
        )
        .await;

        assert_eq!(result.failed, 1);
        assert_eq!(result.completed, 0);
        assert_eq!(
            executor.abort_calls.load(AtomicOrdering::SeqCst),
            1,
            "abort once after parts drain"
        );
        assert_eq!(
            executor.complete_calls.load(AtomicOrdering::SeqCst),
            0,
            "complete must not run after part failure"
        );
        // One multiplicative decrease (8→4), not two (would be 8→4→2).
        assert_eq!(
            aimd.target(AdaptiveClass::File),
            4,
            "two failing parts → one file-class decrease at CommitTemp"
        );
    }

    #[tokio::test]
    async fn p1_04_multipart_failure_does_not_stop_independent_plain_file() {
        use crate::transfer_dag::adaptive::{AdaptiveClass, AimdConfig, AimdController};

        let caps = multipart_caps(4, 8);
        let file_size = 16u64;
        let (_dir, path) = write_temp_file(file_size as usize);
        let executor = MockExecutor::new(4)
            .with_capabilities(caps)
            .with_multipart_wire();
        // Congestion on one multipart file; independent sibling multipart continues.
        executor.set_typed_part_fail("bad", 1, TransferFailureKind::RateLimited, None);
        let executor = Arc::new(executor);
        let aimd = Arc::new(AimdController::new(8, 4, 1, 1, AimdConfig::default()));
        let (_dir2, path2) = write_temp_file(file_size as usize);

        let result = execute_batch_dag_with_aimd(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            upload_batch(
                vec![
                    entry_with_local("bad", file_size, path.to_str().unwrap()),
                    entry_with_local("good", file_size, path2.to_str().unwrap()),
                ],
                8,
            ),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
            Arc::clone(&aimd),
        )
        .await;

        assert_eq!(result.failed, 1);
        assert_eq!(result.completed, 1, "independent multipart file completes");
        assert_eq!(aimd.target(AdaptiveClass::File), 4);
        assert!(executor.executed().contains(&"good".to_string()));
    }

    #[tokio::test]
    async fn p1_04_multipart_begin_failure_surfaces_once_at_commit() {
        let caps = multipart_caps(4, 8);
        let file_size = 16u64;
        let (_dir, path) = write_temp_file(file_size as usize);
        let executor = MockExecutor::new(4)
            .with_capabilities(caps)
            .with_multipart_wire();
        executor
            .fail_begin_for
            .lock()
            .unwrap()
            .insert("b".to_string());
        let executor = Arc::new(executor);
        let sink = Arc::new(CountingSink::default());
        let result = execute_batch_dag(
            Arc::clone(&sink) as Arc<dyn TransferEventSink>,
            upload_batch(
                vec![entry_with_local("b", file_size, path.to_str().unwrap())],
                4,
            ),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;
        assert_eq!(result.failed, 1);
        assert_eq!(sink.progress.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(executor.complete_calls.load(AtomicOrdering::SeqCst), 0);
        // begin attempted; abort may or may not run depending on begun flag.
        assert_eq!(executor.part_calls.load(AtomicOrdering::SeqCst), 0);
    }

    #[tokio::test]
    async fn p1_04_successful_and_skipped_not_reported_as_failures() {
        let mut executor = MockExecutor::new(2);
        executor.skip.insert("s".to_string());
        let executor = Arc::new(executor);
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            batch(vec![entry("ok", 10), entry("s", 20)], 2),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;
        assert_eq!(result.completed, 1);
        assert_eq!(result.skipped, 1);
        assert_eq!(result.failed, 0);
    }

    #[tokio::test]
    async fn p1_04_mixed_success_failure_cancel_totals() {
        let mut executor = MockExecutor::new(4);
        executor.set_typed_fail("f", TransferFailureKind::Timeout, None);
        executor.skip.insert("s".to_string());
        let executor = Arc::new(executor);
        let cancel = Arc::new(AtomicBool::new(false));
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            batch(vec![entry("ok", 50), entry("f", 60), entry("s", 70)], 4),
            Arc::clone(&executor),
            Arc::clone(&cancel),
            None,
        )
        .await;
        assert_eq!(result.completed, 1);
        assert_eq!(result.failed, 1);
        assert_eq!(result.skipped, 1);
        assert_eq!(result.total, 3);
        assert!(!result.cancelled);
        // Bytes: only the successful file credits size.
        // Snapshot bytes aren't on result; completed/failed/skipped is the contract.
    }

    #[tokio::test]
    async fn p1_04_cancel_flag_is_not_congestion() {
        use crate::transfer_dag::adaptive::{AdaptiveClass, AimdConfig, AimdController};

        let executor = Arc::new(MockExecutor::new(4));
        let aimd = Arc::new(AimdController::new(8, 1, 1, 1, AimdConfig::default()));
        let result = execute_batch_dag_with_aimd(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            batch(vec![entry("a", 1), entry("b", 1)], 8),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(true)),
            None,
            Arc::clone(&aimd),
        )
        .await;
        assert!(result.cancelled);
        assert_eq!(result.failed, 0);
        assert_eq!(result.completed, 0);
        assert_eq!(aimd.target(AdaptiveClass::File), 8);
    }

    #[tokio::test]
    async fn p1_04_aimd_disabled_leaves_ceiling() {
        use crate::transfer_dag::adaptive::{AdaptiveClass, AimdConfig, AimdController};

        let executor = MockExecutor::new(8);
        executor.set_typed_fail("bad", TransferFailureKind::RateLimited, None);
        let executor = Arc::new(executor);
        let cfg = AimdConfig {
            disabled: true,
            ..AimdConfig::default()
        };
        let aimd = Arc::new(AimdController::new(8, 1, 1, 1, cfg));
        let result = execute_batch_dag_with_aimd(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            batch(vec![entry("bad", 10), entry("good", 20)], 8),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
            Arc::clone(&aimd),
        )
        .await;
        assert_eq!(result.failed, 1);
        assert_eq!(result.completed, 1);
        assert_eq!(aimd.target(AdaptiveClass::File), 8);
    }

    #[test]
    fn p1_04_node_outcome_mapping_success_skip_fail() {
        let ok = node_outcome_for_file_result(&TransferOutcome::Success);
        assert_eq!(ok, NodeOutcome::Completed);

        let skip = node_outcome_for_file_result(&TransferOutcome::Skipped { reason: "x".into() });
        assert_eq!(skip, NodeOutcome::Completed);

        let failure = TransferFailure::new(
            TransferFailureKind::RateLimited,
            "Transfer rate limit reached",
            true,
        )
        .with_retry_after_secs(30);
        let cont = node_outcome_for_file_result(&TransferOutcome::Failed(failure));
        match cont {
            NodeOutcome::FileFailedButGraphContinues(e) => {
                assert_eq!(e.kind, crate::transfer_dag::TransferErrorKind::RateLimited);
                assert_eq!(e.retry_after, Some(Duration::from_secs(30)));
                assert_eq!(e.scope, crate::transfer_dag::FailureScope::File);
            }
            other => panic!("expected continuing failure, got {other:?}"),
        }
    }

    // DAG-P2-04: the CLI --max-backlog knob maps to the streaming engine's
    // bounded backlog cap.
    #[test]
    fn batch_streaming_config_honors_max_backlog() {
        let caps = TransferCapabilities::default();
        let mut config = TransferBatchConfig {
            max_concurrent: 4,
            max_retries: 0,
            timeout_ms: 30_000,
            max_backlog: 5_000,
            schedule: Default::default(),
        };
        let cfg = batch_streaming_config(&config, &caps);
        assert_eq!(cfg.backlog_cap, 5_000, "backlog cap follows --max-backlog");

        config.max_backlog = 20_000;
        let cfg = batch_streaming_config(&config, &caps);
        assert_eq!(cfg.backlog_cap, 20_000, "a larger knob widens the backlog");

        // Active set saturates file slots with small pipeline headroom and stays
        // at/under the default window ceiling; backlog never drops below active.
        assert!(cfg.active_file_cap >= 4, "active set at least file_slots");
        assert!(
            cfg.active_file_cap <= crate::transfer_dag::DEFAULT_ACTIVE_FILE_WINDOW.max(4),
            "active set respects the default ceiling"
        );
        assert!(cfg.backlog_cap >= cfg.active_file_cap);
    }

    #[test]
    fn batch_streaming_active_set_tracks_file_slots_not_a_fixed_floor() {
        let caps = TransferCapabilities::default();
        // Serial budget: pipeline headroom only, not a forced 64-wide active set.
        let serial = TransferBatchConfig {
            max_concurrent: 1,
            max_retries: 0,
            timeout_ms: 30_000,
            max_backlog: 1_000,
            schedule: Default::default(),
        };
        let cfg = batch_streaming_config(&serial, &caps);
        assert_eq!(cfg.active_file_cap, 3, "1 file slot + 2 pipeline headroom");

        // High concurrency: ceiling clamps at DEFAULT_ACTIVE_FILE_WINDOW when
        // slots stay at/under that window.
        let wide = TransferBatchConfig {
            max_concurrent: 32,
            max_retries: 0,
            timeout_ms: 30_000,
            max_backlog: 10_000,
            schedule: Default::default(),
        };
        let cfg = batch_streaming_config(&wide, &caps);
        assert_eq!(
            cfg.active_file_cap,
            34.min(crate::transfer_dag::DEFAULT_ACTIVE_FILE_WINDOW),
            "32 slots + 2 headroom, capped by default window"
        );
    }

    // DAG-P2-04: a batch with more files than the active window streams to
    // completion — subgraphs are admitted, retired, and re-admitted without the
    // whole job graph ever being materialized.
    #[tokio::test]
    async fn batch_streaming_completes_more_files_than_the_active_window() {
        let executor = Arc::new(MockExecutor::new(8));
        let entries: Vec<TransferEntry> = (0..100).map(|i| entry(&format!("f{i}"), 1)).collect();
        let count = entries.len() as u32;
        let result = execute_batch_dag(
            Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
            batch(entries, 4),
            Arc::clone(&executor),
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;

        assert_eq!(result.completed, count);
        assert_eq!(result.total, count);
        assert_eq!(
            executor.executed().len(),
            count as usize,
            "every file transferred through the streaming frontier"
        );
    }

    // ---- DAG-P2-07: job-level metrics over the streaming frontier --------

    /// Build the same per-file streaming wiring `execute_batch_dag_inner`
    /// uses, so tests can observe the job-level `StreamingSummary.metrics`.
    fn batch_metrics_ctx(
        executor: Arc<MockExecutor>,
        entries: Arc<Vec<TransferEntry>>,
        dag_direction: TransferDirection,
    ) -> Arc<BatchStreamContext<MockExecutor>> {
        use crate::transfer_dag::{
            AdaptiveProfileConfig, AdaptiveProfileRegistry, EndpointIdentity, TransferBudget,
        };
        let caps = executor.transfer_capabilities();
        let session_pool = Arc::new(executor.session_pool(2));
        let resource_manager = crate::transfer_dag::governor::global()
            .child_manager(TransferBudget::from_file_slots(2));
        let aimd = batch_aimd_controller(
            &resource_manager.budget(),
            executor.provider_type(),
            EndpointIdentity::new("mock", "batch-metrics-test", ""),
            Arc::new(AdaptiveProfileRegistry::new(
                AdaptiveProfileConfig::default(),
            )),
            AimdConfig::default(),
        );
        Arc::new(BatchStreamContext {
            sink: Arc::new(CountingSink::default()),
            executor,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(Mutex::new(BatchProgressSnapshot {
                batch_id: "metrics".to_string(),
                total: entries.len() as u32,
                bytes_total: entries.iter().map(|entry| entry.size).sum(),
                ..BatchProgressSnapshot::default()
            })),
            progress_observer: None,
            entries: Arc::new(BatchEntries::new(entries.as_ref().clone())),
            session_pool,
            resource_manager,
            aimd,
            caps,
            dag_direction,
        })
    }

    /// Two-plus files through the streaming frontier: the job-level byte
    /// totals equal the sum of per-file sizes (the per-subgraph merge works),
    /// with direction-honest local-payload semantics.
    #[tokio::test]
    async fn batch_streaming_folds_per_file_bytes_into_job_total() {
        for (dag_direction, expect_local) in [
            (TransferDirection::Download, 600u64),
            (TransferDirection::Upload, 0u64),
        ] {
            let entries: Arc<Vec<TransferEntry>> =
                Arc::new(vec![entry("a", 100), entry("b", 200), entry("c", 300)]);
            let executor = Arc::new(MockExecutor::new(4));
            let ctx = batch_metrics_ctx(Arc::clone(&executor), Arc::clone(&entries), dag_direction);
            let source = BatchEntriesWorkSource {
                entries,
                direction: dag_direction,
                next: 0,
            };
            let summary = crate::transfer_dag::run_streaming(
                source,
                StreamingConfig::for_file_slots(2, 16),
                move |item, admission| {
                    let ctx = Arc::clone(&ctx);
                    async move { run_one_batch_file(item, admission, ctx).await }
                },
            )
            .await;

            assert_eq!(summary.items_admitted, 3);
            assert_eq!(
                summary.metrics.bytes_transferred, 600,
                "{dag_direction:?}: job total must sum per-file bytes"
            );
            assert_eq!(summary.metrics.logical_bytes, 600);
            assert_eq!(summary.metrics.wire_bytes, 600);
            assert_eq!(
                summary.metrics.local_payload_bytes, expect_local,
                "{dag_direction:?}: local payload only materializes on download"
            );
            assert_eq!(summary.metrics.retries, 0, "clean runs have no retries");
            assert!(
                summary.metrics.run_nanos_total > 0,
                "executor timing survives the per-subgraph merge"
            );
            assert!(summary.metrics.slot_peak >= 1);
        }
    }

    /// Metered attempts flow from the executor through the per-file subgraph
    /// into the job total: one retry on `flaky`, none on `ok`.
    #[tokio::test]
    async fn batch_streaming_counts_executor_metered_retries() {
        let entries: Arc<Vec<TransferEntry>> =
            Arc::new(vec![entry("ok", 100), entry("flaky", 200)]);
        let executor = Arc::new(MockExecutor::new(4));
        executor.set_metered_attempts("ok", 1);
        executor.set_metered_attempts("flaky", 2);
        let ctx = batch_metrics_ctx(
            Arc::clone(&executor),
            Arc::clone(&entries),
            TransferDirection::Download,
        );
        let source = BatchEntriesWorkSource {
            entries,
            direction: TransferDirection::Download,
            next: 0,
        };
        let summary = crate::transfer_dag::run_streaming(
            source,
            StreamingConfig::for_file_slots(2, 16),
            move |item, admission| {
                let ctx = Arc::clone(&ctx);
                async move { run_one_batch_file(item, admission, ctx).await }
            },
        )
        .await;

        assert_eq!(summary.items_admitted, 2);
        assert_eq!(summary.metrics.bytes_transferred, 300);
        assert_eq!(
            summary.metrics.retries, 1,
            "attempts minus the first try, summed over files"
        );
    }

    /// DAG-P2-07 fix wave (M2): a file whose subgraph stops early on an
    /// engine fault still contributes the executor timing its nodes measured
    /// before the stop (the finalize reported it to the observer), while its
    /// byte counters stay honestly zero.
    #[tokio::test]
    async fn batch_streaming_keeps_failed_file_executor_timing() {
        let entries: Arc<Vec<TransferEntry>> = Arc::new(vec![entry("doomed", 100)]);
        let mut executor = MockExecutor::new(4);
        executor.panic.insert("doomed".to_string());
        let executor = Arc::new(executor);
        let ctx = batch_metrics_ctx(
            Arc::clone(&executor),
            Arc::clone(&entries),
            TransferDirection::Download,
        );
        let source = BatchEntriesWorkSource {
            entries,
            direction: TransferDirection::Download,
            next: 0,
        };
        let summary = crate::transfer_dag::run_streaming(
            source,
            StreamingConfig::for_file_slots(2, 16),
            move |item, admission| {
                let ctx = Arc::clone(&ctx);
                async move { run_one_batch_file(item, admission, ctx).await }
            },
        )
        .await;

        assert_eq!(summary.items_admitted, 1);
        assert_eq!(
            summary.metrics.bytes_transferred, 0,
            "a failed file attests no bytes"
        );
        assert_eq!(summary.metrics.logical_bytes, 0);
        assert_eq!(summary.metrics.wire_bytes, 0);
        assert!(
            summary.metrics.run_nanos_total > 0,
            "the anchor nodes' measured run timing must survive the early stop"
        );
        assert!(
            summary.metrics.wait_nanos_total > 0,
            "the anchor nodes' measured wait timing must survive the early stop"
        );
        assert!(summary.metrics.slot_peak >= 1);
    }

    // ---- The provider ceiling is delivered, not only declared ---------------

    /// A pool-backed provider that counts the sessions actually in flight.
    /// Every `clone_for_transfer` is a session; `download` holds its session
    /// at a rendezvous until `parties` of them are open at once, so a batch
    /// finishes only if the executor really runs that many in parallel.
    struct SessionCountingProvider {
        ceiling: u16,
        in_flight: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
        rendezvous: Arc<Barrier>,
    }

    impl SessionCountingProvider {
        fn new(ceiling: u16, parties: usize) -> Self {
            Self {
                ceiling,
                in_flight: Arc::new(AtomicUsize::new(0)),
                peak: Arc::new(AtomicUsize::new(0)),
                rendezvous: Arc::new(Barrier::new(parties)),
            }
        }
    }

    #[async_trait]
    impl crate::providers::StorageProvider for SessionCountingProvider {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn provider_type(&self) -> crate::providers::ProviderType {
            crate::providers::ProviderType::Sftp
        }
        fn display_name(&self) -> String {
            "session-counting".to_string()
        }
        fn transfer_executor_kind(&self) -> crate::providers::ProviderTransferExecutorKind {
            crate::providers::ProviderTransferExecutorKind::SftpConnectionPool
        }
        fn transfer_executor_max_sessions(&self) -> u16 {
            self.ceiling
        }
        fn clone_for_transfer(
            &self,
        ) -> Result<Box<dyn crate::providers::StorageProvider>, crate::providers::ProviderError>
        {
            Ok(Box::new(Self {
                ceiling: self.ceiling,
                in_flight: Arc::clone(&self.in_flight),
                peak: Arc::clone(&self.peak),
                rendezvous: Arc::clone(&self.rendezvous),
            }))
        }
        async fn connect(&mut self) -> Result<(), crate::providers::ProviderError> {
            Ok(())
        }
        async fn disconnect(&mut self) -> Result<(), crate::providers::ProviderError> {
            Ok(())
        }
        fn is_connected(&self) -> bool {
            true
        }
        async fn list(
            &mut self,
            _path: &str,
        ) -> Result<Vec<crate::providers::RemoteEntry>, crate::providers::ProviderError> {
            Ok(Vec::new())
        }
        async fn pwd(&mut self) -> Result<String, crate::providers::ProviderError> {
            Ok("/".to_string())
        }
        async fn cd(&mut self, _path: &str) -> Result<(), crate::providers::ProviderError> {
            Ok(())
        }
        async fn cd_up(&mut self) -> Result<(), crate::providers::ProviderError> {
            Ok(())
        }
        async fn download(
            &mut self,
            _remote_path: &str,
            local_path: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), crate::providers::ProviderError> {
            let now = self.in_flight.fetch_add(1, AtomicOrdering::SeqCst) + 1;
            self.peak.fetch_max(now, AtomicOrdering::SeqCst);
            self.rendezvous.wait().await;
            self.in_flight.fetch_sub(1, AtomicOrdering::SeqCst);
            std::fs::write(local_path, b"ok").map_err(crate::providers::ProviderError::IoError)
        }
        async fn download_to_bytes(
            &mut self,
            _remote_path: &str,
        ) -> Result<Vec<u8>, crate::providers::ProviderError> {
            Ok(Vec::new())
        }
        async fn upload(
            &mut self,
            _local_path: &str,
            _remote_path: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), crate::providers::ProviderError> {
            Ok(())
        }
        async fn mkdir(&mut self, _path: &str) -> Result<(), crate::providers::ProviderError> {
            Ok(())
        }
        async fn delete(&mut self, _path: &str) -> Result<(), crate::providers::ProviderError> {
            Ok(())
        }
        async fn rmdir(&mut self, _path: &str) -> Result<(), crate::providers::ProviderError> {
            Ok(())
        }
        async fn rmdir_recursive(
            &mut self,
            _path: &str,
        ) -> Result<(), crate::providers::ProviderError> {
            Ok(())
        }
        async fn rename(
            &mut self,
            _from: &str,
            _to: &str,
        ) -> Result<(), crate::providers::ProviderError> {
            Ok(())
        }
        async fn stat(
            &mut self,
            _path: &str,
        ) -> Result<crate::providers::RemoteEntry, crate::providers::ProviderError> {
            Err(crate::providers::ProviderError::NotFound(_path.to_string()))
        }
        async fn size(&mut self, _path: &str) -> Result<u64, crate::providers::ProviderError> {
            Ok(2)
        }
        async fn exists(&mut self, _path: &str) -> Result<bool, crate::providers::ProviderError> {
            Ok(false)
        }
        async fn keep_alive(&mut self) -> Result<(), crate::providers::ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, crate::providers::ProviderError> {
            Ok("mock".to_string())
        }
    }

    /// Run a download batch of `files` entries at `requested` parallelism
    /// through the real provider executor, resolved the way the CLI and the
    /// GUI resolve it (capabilities from the provider, session model from the
    /// capabilities), and return the peak number of sessions open at once.
    async fn peak_sessions_delivered(ceiling: u16, requested: u32, files: usize) -> usize {
        use crate::provider_transfer_executor::{
            resolve_provider_executor_runtime, ProviderDownloadExecutor,
        };
        use crate::transfer_settings::{
            resolve_transfer_settings_for_capabilities, TransferSettingsInput,
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let counting = SessionCountingProvider::new(ceiling, files);
        let peak = Arc::clone(&counting.peak);
        let provider: Arc<Mutex<Option<Box<dyn crate::providers::StorageProvider>>>> =
            Arc::new(Mutex::new(Some(Box::new(counting))));
        let (model, caps) = resolve_provider_executor_runtime(&provider, requested as usize).await;
        let settings = resolve_transfer_settings_for_capabilities(
            TransferSettingsInput {
                max_concurrent: Some(requested),
                ..TransferSettingsInput::default()
            },
            &caps,
        );
        let executor = Arc::new(ProviderDownloadExecutor::new(
            Arc::new(CountingSink::default()),
            provider,
            settings,
            tokio_util::sync::CancellationToken::new(),
            model,
            caps,
        ));
        let entries = (0..files)
            .map(|i| {
                entry_with_local(
                    &format!("f{i}"),
                    2,
                    dir.path().join(format!("f{i}")).to_str().unwrap(),
                )
            })
            .collect();
        let outcome = tokio::time::timeout(
            Duration::from_secs(20),
            execute_batch_dag_with_aimd(
                Arc::new(CountingSink::default()) as Arc<dyn TransferEventSink>,
                batch(entries, requested),
                executor,
                Arc::new(AtomicBool::new(false)),
                None,
                concurrency_proof_aimd(requested as usize),
            ),
        )
        .await;
        match outcome {
            Ok(result) => {
                assert_eq!(result.completed, files as u32, "every file must land");
                peak.load(AtomicOrdering::SeqCst)
            }
            // The rendezvous never filled: fewer sessions than `files` were
            // ever open at once. Report what was delivered instead of hanging.
            Err(_) => peak.load(AtomicOrdering::SeqCst),
        }
    }

    /// The defect was not a ceiling that could not be raised: it was
    /// `--parallel 8` reaching the pool as 4 with nothing said. This watches
    /// the door: with the SFTP ceiling the provider advertises, 8 requested
    /// files are open on 8 sessions at once, and a request above the ceiling
    /// is delivered at the ceiling.
    #[tokio::test]
    async fn sftp_pool_delivers_the_requested_parallelism_up_to_the_provider_ceiling() {
        use crate::providers::sftp::SftpProvider;
        use crate::providers::{SftpConfig, StorageProvider};
        let sftp = SftpProvider::new(SftpConfig {
            host: "example.com".to_string(),
            port: 22,
            username: "user".to_string(),
            password: Some(secrecy::SecretString::from("pass".to_string())),
            private_key_path: None,
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            trust_unknown_hosts: false,
        });
        let ceiling = sftp.transfer_executor_max_sessions();

        assert_eq!(
            peak_sessions_delivered(ceiling, 8, 8).await,
            8,
            "--parallel 8 must open 8 sessions under the SFTP ceiling"
        );
        assert_eq!(
            peak_sessions_delivered(ceiling, 32, ceiling as usize).await,
            ceiling as usize,
            "a request above the ceiling is delivered at the ceiling"
        );
    }
}
