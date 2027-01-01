// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! DAG-ENGINE shaped-graph wiring: the single-file transfer path through
//! `execute_dag`, with native multipart upload fan-out when the provider
//! advertises the capability.
//!
//! [`crate::transfer_dag`] is the pure, provider-free graph engine. This
//! module is the thin provider-coupled bridge that binds a
//! [`ShapedFileDag`] to a real [`StorageProvider`]: it is the
//! [`DagNodeRunner`] for the single-file shape, including the fan-out variant
//! where the transfer core is N `UploadPart` nodes instead of one
//! `UploadFile`.
//!
//! ## Scope
//!
//! The shaped-graph builder picks between two transfer-core shapes for the
//! seven-node single-file graph:
//!
//! - **Single transfer core**: a `DownloadFile` (download direction) or
//!   `UploadFile` (upload direction). Identical to the original phase-1
//!   wiring; the call path through the runner is byte-identical with the
//!   legacy `provider.download` / `provider.upload`.
//! - **Multipart upload fan-out**: when `direction == Upload` and the
//!   provider's [`TransferCapabilities::multipart_upload`] is available, the
//!   builder emits N `UploadPart` nodes, one per chunk. The runner then
//!   orchestrates `begin_multipart_upload` (lazy, once per session),
//!   `upload_part` (one per `UploadPart` node, parallelizable through the
//!   shared chunk budget), and `complete_multipart_upload` (driven by the
//!   terminal `CommitTemp` node). On any failure the runner best-effort
//!   `abort_multipart_upload` so the provider does not accumulate orphan
//!   upload IDs.
//!
//! The shaped-graph path deliberately keeps the delta, intra-file segmented,
//! resume, and GitHub-commit paths on their legacy code. The GUI
//! ([`crate::provider_commands`]) and CLI (`aeroftp_cli`) entry points run
//! their delta / segmented / resume logic exactly as before and hand only the
//! plain leaf to [`execute_single_file_dag`]. For uploads on a multipart-
//! capable provider the leaf now opens a native multipart session: the
//! observable result is the same finalized object on the remote, with a
//! different on-the-wire control flow.
//!
//! ## Node bindings
//!
//! For the seven-node single-file graph the runner binds:
//!
//! - `DiscoverRemote` / `DiscoverLocal`: no-op. The transfer size is already
//!   resolved by the shared legacy pre-DAG code; re-resolving it here would
//!   add a wire round-trip and break the byte-identical-on-the-wire contract.
//! - `AcquireResource`: no-op (phase 3 hooks the resume-checkpoint fetch).
//! - `DownloadFile` / `UploadFile`: the one real I/O node when the transfer
//!   core is single. Carries the only scarce resource and runs
//!   `provider.download` / `provider.upload` with the caller's progress
//!   callback.
//! - `UploadPart`: one real I/O node per chunk when the transfer core fans
//!   out. The first to enter the runner opens the multipart session under a
//!   per-context mutex; each part reads its slice from disk at the matching
//!   offset and submits it through `provider.upload_part`. Receipts
//!   accumulate in shared state for the commit node.
//! - `ServerSideCopy`: structural anchor in the single-file graph (the
//!   shaped-copy graph is the place where the kind is actually emitted by
//!   the builder); included for forward-compatibility.
//! - `VerifyChecksum`: real node on the durable native-multipart path. It runs
//!   after every `UploadPart` receipt and before `CommitTemp`, so the remote
//!   object is not yet finalized: it makes no provider checksum claim and
//!   instead verifies, from durable facts, that all parts are present and the
//!   local source still matches the identity that produced them, then records
//!   the durable `Verified` fact. On the plain single-transfer-core path there
//!   is no journal, so it is an honest no-op that makes no claim.
//! - `PreserveMetadata`: restores the remote mtime on a downloaded file; a
//!   no-op on the upload direction.
//! - `CommitTemp`: the commit node for native multipart. It is fail-closed on
//!   the durable `Verified` fact, then takes the accumulated parts, sorts by
//!   part number, calls `provider.complete_multipart_upload` to finalize the
//!   object, and records the durable `Committed` fact before reporting success.
//!   For the single transfer core it makes no atomic-commit claim: any temp
//!   rename or in-place boundary is owned by the provider's own download/upload.
//! - `EmitProgress`: no-op terminal node; its completion is the signal a
//!   [`DagObserver`] maps onto the GUI "complete" event.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::providers::copy_stop::stoppable;
use crate::providers::server_copy_progress::stop_before_write;
use crate::providers::{
    MultipartHandle, NoopServerCopyObserver, ProviderError, RemoteEntry, ServerCopyJob,
    ServerCopyObserver, StorageProvider, UploadedPart,
};
use crate::transfer_dag::executor::{
    execute_dag_with_options, DagExecuteOptions, DagNodeRunner, NodeFuture, NodeOutcome,
};
use crate::transfer_dag::graph::{TransferNode, TransferNodeKind};
use crate::transfer_dag::{
    AimdConfig, AimdController, CopyDag, DagObserver, DiskLeaseRequest, FailureScope,
    ObservedOutcome, ShapedFileDag, TransferBudget, TransferCapabilities, TransferDagBuilder,
    TransferDagMetrics, TransferDirection, TransferError, TransferErrorKind, TransferPriority,
};
use crate::transfer_multipart::{clone_multipart_worker, MultipartFileState, MultipartLayout};

/// A per-byte transfer progress callback, as accepted by
/// [`StorageProvider::download`] / [`StorageProvider::upload`].
pub type ProgressCallback = Box<dyn Fn(u64, u64) + Send>;

/// Progress of a native multipart upload, counted on the parts the server has
/// acknowledged. The parts go out from separate `UploadPart` nodes, none of
/// which holds the caller's callback, so a fanned-out upload used to report
/// nothing at all, not even its end, in the CLI and in the GUI alike. Each
/// acknowledged part, and each part a resumed run already holds a receipt
/// for, adds its length; the total is reported only once the session is
/// committed, so a failed commit never shows a completed upload.
struct PartProgress {
    callback: StdMutex<ProgressCallback>,
    total: u64,
    acknowledged: AtomicU64,
}

impl PartProgress {
    fn new(callback: ProgressCallback, total: u64) -> Self {
        callback(0, total);
        Self {
            callback: StdMutex::new(callback),
            total,
            acknowledged: AtomicU64::new(0),
        }
    }

    fn part_done(&self, len: u64) {
        // Parts run in parallel: the count is taken under the callback's lock,
        // so two parts finishing together report in the order they counted
        // and the bar never goes back.
        let callback = self.callback.lock().unwrap_or_else(|e| e.into_inner());
        let now = self.acknowledged.fetch_add(len, Ordering::SeqCst) + len;
        if now < self.total {
            callback(now, self.total);
        }
    }

    fn committed(&self) {
        let callback = self.callback.lock().unwrap_or_else(|e| e.into_inner());
        callback(self.total, self.total);
    }
}

/// The connected-provider handle shared between the GUI command state and the
/// spawned DAG node tasks. `Option` because a session may be disconnected.
pub type SharedProvider = Arc<Mutex<Option<Box<dyn StorageProvider>>>>;

/// The provider while one whole-file upload uses it. The finish mark is the
/// provider's, and the next upload on the connection changes it: on the way
/// out, a cancel that drops the upload included, it is copied to
/// `finish_sent` before the lock opens.
struct WholeUpload<'a> {
    provider: tokio::sync::MutexGuard<'a, Option<Box<dyn StorageProvider>>>,
    finish_sent: &'a AtomicBool,
}

impl Drop for WholeUpload<'_> {
    fn drop(&mut self) {
        let sent = self
            .provider
            .as_ref()
            .is_some_and(|p| p.finish_was_in_flight());
        self.finish_sent.store(sent, Ordering::SeqCst);
    }
}

/// The small synchronous bridge between the durable journal and the async DAG
/// runner. It never schedules work or owns provider permits; it merely makes a
/// durable fact survive before the corresponding node becomes visible as done.
struct DurableMultipartCheckpoint {
    _lease: crate::transfer_dag::checkpoint::RunLease,
    store: crate::transfer_dag::TransferCheckpointStore,
    record: crate::transfer_dag::MultipartCheckpoint,
}

impl DurableMultipartCheckpoint {
    fn restored_handle(&self) -> Option<MultipartHandle> {
        self.record
            .upload_id
            .as_ref()
            .map(|upload_id| MultipartHandle {
                upload_id: upload_id.clone(),
                remote_path: self.record.destination.remote_path.clone(),
            })
    }

    fn restored_receipts(&self) -> Vec<UploadedPart> {
        self.record
            .receipts
            .values()
            .map(|receipt| UploadedPart {
                part_number: receipt.part_number,
                etag: receipt.etag.clone(),
            })
            .collect()
    }

    fn has_receipt(&self, part_number: u32) -> bool {
        self.record.receipts.contains_key(&part_number)
    }

    fn begin(&mut self, handle: &MultipartHandle) -> Result<(), ProviderError> {
        self.store
            .begin(&mut self.record, handle.upload_id.clone())
            .map_err(ProviderError::TransferFailed)
    }

    fn record_receipt(&mut self, receipt: &UploadedPart) -> Result<(), ProviderError> {
        self.store
            .record_receipt(
                &mut self.record,
                crate::transfer_dag::CheckpointPartReceipt {
                    part_number: receipt.part_number,
                    etag: receipt.etag.clone(),
                },
            )
            .map_err(ProviderError::TransferFailed)
    }

    /// Truthful pre-commit verification: check the durable payload facts against
    /// a fresh observation of the local source, then record the durable Verified
    /// fact. Fail-closed: a failed check never advances the record, so the
    /// commit node (which requires Verified) cannot finalize the session.
    fn verify(
        &mut self,
        observed: &crate::transfer_dag::ObservedSource,
    ) -> Result<(), ProviderError> {
        self.record
            .verify_against_source(observed)
            .map_err(ProviderError::TransferFailed)?;
        self.store
            .mark_verified(&mut self.record)
            .map_err(ProviderError::TransferFailed)
    }

    /// Whether the durable verified gate has been passed. The commit node checks
    /// this before finalizing the provider session so an unverified payload can
    /// never be committed or reported as complete.
    fn is_verified(&self) -> bool {
        self.record.is_verified()
    }

    fn mark_committed(&mut self) -> Result<(), ProviderError> {
        self.store
            .mark_committed(&mut self.record)
            .map_err(ProviderError::TransferFailed)
    }

    fn mark_failed(&mut self) {
        let _ = self.store.mark_failed(&mut self.record);
    }

    fn finish_started(&self) -> bool {
        self.record.finish_started
    }

    fn is_committed(&self) -> bool {
        self.record.is_committed()
    }

    #[cfg(test)]
    fn store_dir(&self) -> std::path::PathBuf {
        self.store.directory().to_path_buf()
    }

    fn mark_finish_started(&mut self) -> Result<(), ProviderError> {
        self.store
            .mark_finish_started(&mut self.record)
            .map_err(ProviderError::TransferFailed)
    }

    fn clear_finish_started(&mut self) -> Result<(), ProviderError> {
        self.store
            .clear_finish_started(&mut self.record)
            .map_err(ProviderError::TransferFailed)
    }

    /// Drop the record once its provider session must not be resumed.
    /// A failed delete leaves the file in place; the caller reports it.
    fn remove(&self) -> Result<(), ProviderError> {
        self.store
            .remove(&self.record.transfer_key)
            .map_err(ProviderError::TransferFailed)
    }
}

/// What a multipart upload that fails or is cancelled leaves behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MultipartFailure {
    /// Keep the provider session and its durable checkpoint, so a later run of
    /// the same transfer submits only the missing parts. Every production
    /// transfer.
    KeepForResume,
    /// Abort the provider session and, once the abort succeeded, drop the
    /// checkpoint. For a transfer that will never be resumed, such as a
    /// benchmark payload written to a temp file: kept, its parts would stay on
    /// the provider until a later transfer to the same endpoint scavenged them
    /// past the checkpoint TTL.
    Abort,
}

/// Observe the local source file for pre-commit verification. A stat failure is
/// reported as a non-existent source so verification fails closed rather than
/// silently skipping the check.
///
/// A file the disk only renumbered since `pinned` is reported under the number
/// it had then.
fn observe_source(
    path: &str,
    pinned: Option<crate::transfer_dag::FileMark>,
) -> crate::transfer_dag::ObservedSource {
    // One handle for every fact, as at the checkpoint's creation.
    let opened = std::fs::File::open(path).and_then(|file| {
        let meta = file.metadata()?;
        let seen = held_file_mark(&file);
        let id = match (pinned, seen) {
            (Some(pinned), Some(seen)) if pinned.is_still(&seen, path.as_ref()) => pinned.id(),
            (_, Some(seen)) => seen.id(),
            (_, None) => return Ok((meta, None)),
        };
        Ok((meta, Some(id)))
    });
    match opened {
        Ok((meta, file_id)) => crate::transfer_dag::ObservedSource {
            exists: true,
            size: meta.len(),
            modified_unix_nanos: crate::transfer_dag::modified_unix_nanos(&meta),
            file_id,
        },
        Err(_) => crate::transfer_dag::ObservedSource {
            exists: false,
            size: 0,
            modified_unix_nanos: None,
            file_id: None,
        },
    }
}

fn held_file_mark(file: &std::fs::File) -> Option<crate::transfer_dag::FileMark> {
    let changed = crate::transfer_dag::held_change_time(file);
    crate::transfer_dag::held_file_id(file)
        .map(|id| crate::transfer_dag::FileMark::new(id, changed))
}

/// Provider ownership accepted by the production copy DAG.
///
/// GUI commands keep the connected provider in an optional slot while CLI
/// commands and the WebDAV bridge own a mandatory provider box. Both shapes
/// route through the same runner without moving or duplicating the provider.
///
/// A handle also carries the [`ServerCopyObserver`] its native copies report
/// to: the folder copy and the file graph's `ServerSideCopy` node both reach
/// the provider through [`Self::server_side_copy`], so one observer sees the
/// copy whichever path it takes. The constructors install the no-op one.
#[derive(Clone)]
pub struct CopyProviderHandle {
    slot: CopyProviderSlot,
    server_copy_observer: Arc<dyn ServerCopyObserver>,
}

#[derive(Clone)]
enum CopyProviderSlot {
    Optional(SharedProvider),
    Required(Arc<Mutex<Box<dyn StorageProvider>>>),
}

impl CopyProviderHandle {
    pub fn optional(provider: SharedProvider) -> Self {
        Self {
            slot: CopyProviderSlot::Optional(provider),
            server_copy_observer: Arc::new(NoopServerCopyObserver),
        }
    }

    pub fn required(provider: Arc<Mutex<Box<dyn StorageProvider>>>) -> Self {
        Self {
            slot: CopyProviderSlot::Required(provider),
            server_copy_observer: Arc::new(NoopServerCopyObserver),
        }
    }

    /// Report the native copies made through this handle to `observer`, and
    /// stop them between objects when it asks to.
    pub fn with_server_copy_observer(mut self, observer: Arc<dyn ServerCopyObserver>) -> Self {
        self.server_copy_observer = observer;
        self
    }

    /// Whether the copy's observer asks it to start no further object.
    fn stop_requested(&self) -> bool {
        self.server_copy_observer.should_stop()
    }

    /// The native copy was refused and the copy goes on another way: what it
    /// counted no longer stands.
    fn abandon_server_copy_count(&self) {
        self.server_copy_observer.count_abandoned();
    }

    /// The handle a file-by-file folder copy gives each file: it keeps the
    /// Stop, and drops each file's count, which would add up to a folder
    /// total nobody planned.
    fn stop_only(&self) -> Self {
        Self {
            slot: self.slot.clone(),
            server_copy_observer: Arc::new(StopOnlyObserver(Arc::clone(
                &self.server_copy_observer,
            ))),
        }
    }
}

/// Forwards only [`ServerCopyObserver::should_stop`] and the news of what a copy
/// left on the server: a job still running, an unfinished upload.
struct StopOnlyObserver(Arc<dyn ServerCopyObserver>);

impl ServerCopyObserver for StopOnlyObserver {
    fn planned(&self, _objects: u64, _bytes: Option<u64>) {}

    fn object_done(&self, _key: &str, _bytes: Option<u64>) {}

    fn should_stop(&self) -> bool {
        self.0.should_stop()
    }

    fn server_job_continues(&self) {
        self.0.server_job_continues();
    }

    fn unfinished_upload_remains(&self) {
        self.0.unfinished_upload_remains();
    }
}

impl CopyProviderHandle {
    async fn transfer_capabilities(&self) -> Result<TransferCapabilities, ProviderError> {
        match &self.slot {
            CopyProviderSlot::Optional(provider) => provider
                .lock()
                .await
                .as_ref()
                .map(|provider| provider.transfer_capabilities())
                .ok_or(ProviderError::NotConnected),
            CopyProviderSlot::Required(provider) => {
                Ok(provider.lock().await.transfer_capabilities())
            }
        }
    }

    async fn source_size(&self, path: &str) -> Option<u64> {
        match &self.slot {
            CopyProviderSlot::Optional(provider) => {
                let mut guard = provider.lock().await;
                let provider = guard.as_mut()?;
                stoppable(self.server_copy_observer.as_ref(), provider.size(path))
                    .await
                    .ok()
            }
            CopyProviderSlot::Required(provider) => {
                let mut provider = provider.lock().await;
                stoppable(self.server_copy_observer.as_ref(), provider.size(path))
                    .await
                    .ok()
            }
        }
    }

    async fn endpoint_identity(
        &self,
    ) -> Result<crate::transfer_dag::EndpointIdentity, ProviderError> {
        match &self.slot {
            CopyProviderSlot::Optional(provider) => provider
                .lock()
                .await
                .as_ref()
                .map(|provider| provider.endpoint_identity())
                .ok_or(ProviderError::NotConnected),
            CopyProviderSlot::Required(provider) => Ok(provider.lock().await.endpoint_identity()),
        }
    }

    /// The native copy, up to a job the server accepted: the provider is
    /// locked only until then, and [`Self::finish_server_job`] does the wait.
    async fn start_server_side_copy(
        &self,
        from: &str,
        to: &str,
    ) -> Result<Option<Box<dyn ServerCopyJob>>, ProviderError> {
        let observer = self.server_copy_observer.as_ref();
        match &self.slot {
            CopyProviderSlot::Optional(provider) => {
                let mut guard = provider.lock().await;
                let provider = guard.as_mut().ok_or(ProviderError::NotConnected)?;
                stoppable(
                    observer,
                    provider.start_server_side_copy(from, to, observer),
                )
                .await
            }
            CopyProviderSlot::Required(provider) => {
                let mut provider = provider.lock().await;
                stoppable(
                    observer,
                    provider.start_server_side_copy(from, to, observer),
                )
                .await
            }
        }
    }

    /// Wait for a job [`Self::start_server_side_copy`] left with the server.
    /// The caller has given back the provider and the job slot, and uses
    /// neither for this copy afterwards.
    async fn finish_server_job(
        &self,
        job: Option<Box<dyn ServerCopyJob>>,
    ) -> Result<(), ProviderError> {
        let Some(job) = job else {
            return Ok(());
        };
        let observer = self.server_copy_observer.as_ref();
        observer.server_job_accepted();
        stoppable(observer, job.wait(observer)).await
    }

    async fn stat(&self, path: &str) -> Result<RemoteEntry, ProviderError> {
        match &self.slot {
            CopyProviderSlot::Optional(provider) => {
                let mut guard = provider.lock().await;
                let provider = guard.as_mut().ok_or(ProviderError::NotConnected)?;
                stoppable(self.server_copy_observer.as_ref(), provider.stat(path)).await
            }
            CopyProviderSlot::Required(provider) => {
                let mut provider = provider.lock().await;
                stoppable(self.server_copy_observer.as_ref(), provider.stat(path)).await
            }
        }
    }

    async fn list(&self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        match &self.slot {
            CopyProviderSlot::Optional(provider) => {
                let mut guard = provider.lock().await;
                let provider = guard.as_mut().ok_or(ProviderError::NotConnected)?;
                stoppable(self.server_copy_observer.as_ref(), provider.list(path)).await
            }
            CopyProviderSlot::Required(provider) => {
                let mut provider = provider.lock().await;
                stoppable(self.server_copy_observer.as_ref(), provider.list(path)).await
            }
        }
    }

    // Each of these waits for the provider lock, which another operation may
    // hold for long: the Stop is looked at once the lock is held, right
    // before the I/O starts.

    async fn mkdir(&self, path: &str) -> Result<(), ProviderError> {
        match &self.slot {
            CopyProviderSlot::Optional(provider) => {
                let mut guard = provider.lock().await;
                stop_before_write(self.server_copy_observer.as_ref())?;
                let provider = guard.as_mut().ok_or(ProviderError::NotConnected)?;
                stoppable(self.server_copy_observer.as_ref(), provider.mkdir(path)).await
            }
            CopyProviderSlot::Required(provider) => {
                let mut provider = provider.lock().await;
                stop_before_write(self.server_copy_observer.as_ref())?;
                stoppable(self.server_copy_observer.as_ref(), provider.mkdir(path)).await
            }
        }
    }

    async fn download(&self, remote: &str, local: &str) -> Result<(), ProviderError> {
        match &self.slot {
            CopyProviderSlot::Optional(provider) => {
                let mut guard = provider.lock().await;
                stop_before_write(self.server_copy_observer.as_ref())?;
                let provider = guard.as_mut().ok_or(ProviderError::NotConnected)?;
                stoppable(
                    self.server_copy_observer.as_ref(),
                    provider.download_checked(remote, local, None, None),
                )
                .await
            }
            CopyProviderSlot::Required(provider) => {
                let mut provider = provider.lock().await;
                stop_before_write(self.server_copy_observer.as_ref())?;
                stoppable(
                    self.server_copy_observer.as_ref(),
                    provider.download_checked(remote, local, None, None),
                )
                .await
            }
        }
    }

    async fn upload(&self, local: &str, remote: &str) -> Result<(), ProviderError> {
        match &self.slot {
            CopyProviderSlot::Optional(provider) => {
                let mut guard = provider.lock().await;
                stop_before_write(self.server_copy_observer.as_ref())?;
                let provider = guard.as_mut().ok_or(ProviderError::NotConnected)?;
                stoppable(
                    self.server_copy_observer.as_ref(),
                    provider.upload_copy(local, remote, None),
                )
                .await
            }
            CopyProviderSlot::Required(provider) => {
                let mut provider = provider.lock().await;
                stop_before_write(self.server_copy_observer.as_ref())?;
                stoppable(
                    self.server_copy_observer.as_ref(),
                    provider.upload_copy(local, remote, None),
                )
                .await
            }
        }
    }
}

/// Typed production decision for a copy operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyDecision {
    /// The provider moved the bytes without a local payload path.
    ServerSide,
    /// The shaped graph exposed both payload legs.
    DownloadUpload { trigger: CopyFallbackTrigger },
    /// A folder went file by file: the server copied some of its files, and
    /// the others passed through this host.
    FileByFile {
        trigger: CopyFallbackTrigger,
        server_side: u64,
        relayed: u64,
    },
}

/// Why the production copy path selected the download-upload subgraph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyFallbackTrigger {
    /// Capability shaping selected the two-node core before dispatch.
    CapabilityUnavailable,
    /// A native copy node was dispatched, then rejected at a capability
    /// boundary classified by `should_attempt_copy_fallback`.
    ServerRejected { kind: TransferErrorKind },
}

/// Completed production copy with its observed logical and data-path totals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyDagOutcome {
    pub decision: CopyDecision,
    pub metrics: TransferDagMetrics,
}

/// Observer adapter for a logical copy that can execute a second shaped graph
/// after a recoverable native-copy rejection.
///
/// Node ids from the second graph are offset so lifecycle events remain unique.
/// Executor-level per-graph snapshots are suppressed; `execute_copy_dag`
/// emits one combined logical-vs-wire snapshot after the whole copy completes.
struct CopyDagObserver {
    inner: Arc<dyn DagObserver>,
    node_offset: usize,
}

impl DagObserver for CopyDagObserver {
    fn on_node_start(&self, node_id: usize, kind: TransferNodeKind) {
        self.inner.on_node_start(self.node_offset + node_id, kind);
    }

    fn on_node_complete(&self, node_id: usize, outcome: ObservedOutcome) {
        self.inner
            .on_node_complete(self.node_offset + node_id, outcome);
    }

    fn on_scan_progress(&self, scanned: usize, in_flight: usize) {
        self.inner.on_scan_progress(scanned, in_flight);
    }

    fn on_metrics(&self, _metrics: &TransferDagMetrics) {}
}

/// DAG-P2-07: merges runner-attested byte totals into the executor's final
/// metrics snapshot, so the executor's single finalize stays single. Byte
/// semantics are directional: an upload crosses the provider data path once
/// with no local payload materialization; a download additionally lands the
/// whole object on local disk. `bytes_total` is the logical attestation;
/// `wire_bytes_total` is what actually crossed the wire this run (equal to
/// logical for whole-file transfers, only the re-uploaded parts for a
/// resumed multipart upload).
struct SingleFileMetricsObserver {
    inner: Arc<dyn DagObserver>,
    bytes_total: Arc<AtomicU64>,
    wire_bytes_total: Arc<AtomicU64>,
    direction: TransferDirection,
}

impl DagObserver for SingleFileMetricsObserver {
    fn on_node_start(&self, node_id: usize, kind: TransferNodeKind) {
        self.inner.on_node_start(node_id, kind);
    }

    fn on_node_complete(&self, node_id: usize, outcome: ObservedOutcome) {
        self.inner.on_node_complete(node_id, outcome);
    }

    fn on_scan_progress(&self, scanned: usize, in_flight: usize) {
        self.inner.on_scan_progress(scanned, in_flight);
    }

    fn on_metrics(&self, metrics: &TransferDagMetrics) {
        let logical = self.bytes_total.load(Ordering::SeqCst);
        let wire = self.wire_bytes_total.load(Ordering::SeqCst);
        let mut merged = metrics.clone();
        merged.logical_bytes = merged.logical_bytes.saturating_add(logical);
        merged.wire_bytes = merged.wire_bytes.saturating_add(wire);
        if self.direction == TransferDirection::Download {
            merged.local_payload_bytes = merged.local_payload_bytes.saturating_add(logical);
        }
        merged.bytes_transferred = merged.bytes_transferred.saturating_add(logical);
        self.inner.on_metrics(&merged);
    }
}

/// The form a folder-copy path is checked in: its empty components dropped,
/// refused when one is `.` or `..` (`/other/../src/inner` would pass a prefix
/// check against `/src` while naming a folder inside it). Only the checks use
/// it: the provider receives the path as given, since on S3 `/reports/` (a
/// folder marker) and `/reports` (a file) are different objects.
fn folder_copy_path(path: &str) -> Result<String, ProviderError> {
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    if parts.iter().any(|part| *part == "." || *part == "..") {
        return Err(ProviderError::InvalidPath(format!(
            "{path} holds a . or .. component: a folder copy needs a plain path, nothing was copied"
        )));
    }
    let lead = if path.starts_with('/') { "/" } else { "" };
    Ok(format!("{lead}{}", parts.join("/")))
}

/// Refuses, before any write and for the native and the file-by-file copy
/// alike, a folder copy from or to the root, into the source itself, or onto
/// a path that exists (it would merge two trees). Only `NotFound` means the
/// destination is free: any other `stat` error is returned as it is. On an
/// object store a folder can exist with no object at its name (`dst/a.txt`
/// and no `dst/` marker), so after `NotFound` the destination is listed too:
/// entries mean it exists, an empty listing or `NotFound` means it is free.
/// `Ok(Some(refusal))` is a destination `stat` does not find and the server
/// refuses to list without saying why, as vsftpd does for a folder that is
/// missing and for one that may not be entered: only
/// [`create_unlisted_folder`] may write there. Any other error is returned.
/// The checks compare the [`folder_copy_path`] forms; `stat` and `list` get
/// `to` as given.
async fn folder_copy_preflight(
    provider: &CopyProviderHandle,
    from: &str,
    to: &str,
) -> Result<Option<ProviderError>, ProviderError> {
    let from_root = folder_copy_path(from)?;
    let to_root = folder_copy_path(to)?;
    if from_root.trim_matches('/').is_empty() || to_root.trim_matches('/').is_empty() {
        return Err(ProviderError::InvalidPath(format!(
            "cannot copy the folder {from} to {to}"
        )));
    }
    if to_root == from_root || to_root.starts_with(&format!("{from_root}/")) {
        return Err(ProviderError::InvalidPath(format!(
            "cannot copy the folder {from} into itself ({to})"
        )));
    }
    match provider.stat(to).await {
        Ok(_) => Err(ProviderError::AlreadyExists(format!(
            "{to}: copying a folder onto it would merge the two, nothing was copied"
        ))),
        Err(ProviderError::NotFound(_)) => match provider.list(to).await {
            Ok(entries) if entries.is_empty() => Ok(None),
            Ok(_) => Err(ProviderError::AlreadyExists(format!(
                "{to} holds objects: copying a folder onto it would merge the two, nothing was copied"
            ))),
            Err(ProviderError::NotFound(_)) => Ok(None),
            Err(refusal @ ProviderError::InvalidPath(_)) => Ok(Some(refusal)),
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    }
}

/// Creates `to`, which [`folder_copy_preflight`] could not tell from a folder
/// this account may not see. Only a folder made here and found empty may be
/// copied into: a refused creation, or a folder that still does not list or
/// already holds something, ends the copy before its first file.
async fn create_unlisted_folder(
    provider: &CopyProviderHandle,
    to: &str,
) -> Result<(), ProviderError> {
    if let Err(error) = provider.mkdir(to).await {
        return Err(with_partial_copy_note(
            error,
            &format!("{to} could not be created, and a folder this account cannot open may already be there"),
        ));
    }
    match provider.list(to).await {
        Ok(entries) if entries.is_empty() => Ok(()),
        Ok(_) => Err(ProviderError::AlreadyExists(format!(
            "{to} already holds files: copying a folder onto it would merge the two"
        ))),
        Err(error) => Err(with_partial_copy_note(
            error,
            &format!("{to} cannot be opened, and may be a folder that was already there"),
        )),
    }
}

/// A name from a folder listing must be one path component: a hostile or
/// broken listing (`../victim`, `a/b`) would otherwise read and write
/// outside the two folders. Some servers take `\` as a separator, so a name
/// whose `\`-separated parts include `.` or `..` is refused too; a `\` in an
/// ordinary name is a legal character on Unix servers and stays.
fn listed_name_is_one_component(dir: &str, name: &str) -> Result<(), ProviderError> {
    let unsafe_name = name.is_empty()
        || name.contains('/')
        || name.contains('\0')
        || name.split('\\').any(|part| part == "." || part == "..");
    if unsafe_name {
        return Err(ProviderError::InvalidPath(format!(
            "the listing of {dir} names {name:?}, which is not one path component"
        )));
    }
    Ok(())
}

/// `error` with the partial-copy note added to its message and its variant
/// kept: callers map the variant to an exit code (CLI `cp`) or a status
/// (WebDAV `COPY`), so a denied listing stays `PermissionDenied`. A variant
/// with no message of its own keeps its text, and the note goes to the log.
fn with_partial_copy_note(error: ProviderError, note: &str) -> ProviderError {
    use ProviderError as E;
    let add = |message: String| format!("{message}. {note}");
    match error {
        E::FtpRefused { code, during } => E::FtpRefused {
            code,
            during: format!("{during}. {note}"),
        },
        E::ConnectionFailed(m) => E::ConnectionFailed(add(m)),
        E::AuthenticationFailed(m) => E::AuthenticationFailed(add(m)),
        E::HostKeyRejected(m) => E::HostKeyRejected(add(m)),
        E::NotFound(m) => E::NotFound(add(m)),
        E::PermissionDenied(m) => E::PermissionDenied(add(m)),
        E::FileTooLarge(m) => E::FileTooLarge(add(m)),
        E::QuotaExceeded(m) => E::QuotaExceeded(add(m)),
        E::AlreadyExists(m) => E::AlreadyExists(add(m)),
        E::DirectoryNotEmpty(m) => E::DirectoryNotEmpty(add(m)),
        E::InvalidPath(m) => E::InvalidPath(add(m)),
        E::InvalidConfig(m) => E::InvalidConfig(add(m)),
        E::NotSupported(m) => E::NotSupported(add(m)),
        E::TransferFailed(m) => E::TransferFailed(add(m)),
        E::ParallelRefused(m) => E::ParallelRefused(add(m)),
        E::PinRefused(m) => E::PinRefused(add(m)),
        E::NetworkError(m) => E::NetworkError(add(m)),
        E::ParseError(m) => E::ParseError(add(m)),
        E::ServerError(m) => E::ServerError(add(m)),
        E::IoError(e) => E::IoError(std::io::Error::new(e.kind(), format!("{e}. {note}"))),
        E::ConnectionLost(m) => E::ConnectionLost(add(m)),
        E::ReadOnly(m) => E::ReadOnly(add(m)),
        E::Unknown(m) => E::Unknown(add(m)),
        E::Other(m) => E::Other(add(m)),
        E::PartialCopy(m) => E::PartialCopy(add(m)),
        E::CopyRefused(m) => E::CopyRefused(add(m)),
        other @ (E::TargetChanged
        | E::NotConnected
        | E::Cancelled
        | E::Timeout
        | E::RestrictedChar { .. }) => {
            tracing::warn!(target: "copy_fallback", error = %other, "{note}");
            other
        }
    }
}

/// Forwards each file's events to the folder's observer, with the node ids
/// of the files already copied moved out of the way and their metrics added:
/// progress grows across the folder and the last snapshot is the folder's
/// total, not the last file's.
struct FolderCopyObserver {
    inner: Arc<dyn DagObserver>,
    node_base: AtomicUsize,
    node_next: AtomicUsize,
    done: StdMutex<TransferDagMetrics>,
}

impl FolderCopyObserver {
    /// `node_base` is the first node id the folder may use: past the nodes of
    /// a native copy already reported to `inner`.
    fn new(inner: Arc<dyn DagObserver>, node_base: usize) -> Self {
        Self {
            inner,
            node_base: AtomicUsize::new(node_base),
            node_next: AtomicUsize::new(node_base),
            done: StdMutex::new(TransferDagMetrics::default()),
        }
    }

    /// A file finished: the next file's nodes start after its own, and its
    /// metrics join the base every later snapshot adds to.
    fn file_done(&self, metrics: &TransferDagMetrics) {
        self.node_base
            .store(self.node_next.load(Ordering::SeqCst), Ordering::SeqCst);
        self.done
            .lock()
            .expect("folder copy metrics poisoned")
            .absorb(metrics);
    }

    fn node(&self, node_id: usize) -> usize {
        let id = self.node_base.load(Ordering::SeqCst) + node_id;
        self.node_next.fetch_max(id + 1, Ordering::SeqCst);
        id
    }
}

impl DagObserver for FolderCopyObserver {
    fn on_node_start(&self, node_id: usize, kind: TransferNodeKind) {
        self.inner.on_node_start(self.node(node_id), kind);
    }

    fn on_node_complete(&self, node_id: usize, outcome: ObservedOutcome) {
        self.inner.on_node_complete(self.node(node_id), outcome);
    }

    fn on_scan_progress(&self, scanned: usize, in_flight: usize) {
        self.inner.on_scan_progress(scanned, in_flight);
    }

    fn on_metrics(&self, metrics: &TransferDagMetrics) {
        let mut merged = self
            .done
            .lock()
            .expect("folder copy metrics poisoned")
            .clone();
        merged.absorb(metrics);
        self.inner.on_metrics(&merged);
    }
}

/// Execute one production copy: a file through the shaped file DAG, a folder
/// natively when the provider copies folders, otherwise file by file.
///
/// The file DAG's download-then-upload fallback moves one file: given a
/// folder it failed ("is not a file" on MEGA, "not supported" on Proton).
pub async fn execute_copy_dag(
    provider: CopyProviderHandle,
    from: String,
    to: String,
    observer: Arc<dyn DagObserver>,
) -> Result<CopyDagOutcome, ProviderError> {
    // A stat the provider cannot answer (S3 has no object at a folder name)
    // keeps the file path, where such providers handle folders themselves.
    // When they do not, the source is looked at again before its bytes are
    // moved as one file's.
    let stat = provider.stat(&from).await;
    if !matches!(&stat, Ok(entry) if entry.is_dir) {
        let relay = match native_file_copy(&provider, &from, &to, &observer).await? {
            FileCopyStep::Done(outcome) => return Ok(outcome),
            FileCopyStep::Relay(relay) => relay,
        };
        if matches!(stat, Err(ProviderError::NotFound(_)))
            && folder_without_an_object(&provider, &from).await?
        {
            let unlisted = folder_copy_preflight(&provider, &from, &to).await?;
            return copy_folder_by_files(
                provider,
                &from,
                &to,
                unlisted.is_some(),
                observer,
                relay.trigger,
                relay.node_offset,
            )
            .await;
        }
        return relay_file_copy(provider, from, to, observer, relay).await;
    }
    let mut unlisted = folder_copy_preflight(&provider, &from, &to).await?;
    let caps = provider.transfer_capabilities().await?;
    let trigger = if TransferDagBuilder::shaped_copy(&caps).server_side {
        // A native copy makes the destination itself, and could write into a
        // folder that is there and not shown.
        if let Some(refusal) = unlisted.take() {
            return Err(refusal);
        }
        // The native copy takes the endpoint's job slot, as a file copy's
        // graph does; the slot is given back before a file-by-file fallback,
        // whose per-file graphs take their own.
        let endpoint = provider.endpoint_identity().await?;
        let job_lease = crate::transfer_dag::governor::global()
            .acquire_job(endpoint, TransferPriority::Foreground, Vec::new())
            .await;
        let native = job_lease
            .scope(provider.start_server_side_copy(&from, &to))
            .await;
        match native {
            Ok(job) => {
                provider.finish_server_job(job).await?;
                let metrics = TransferDagMetrics::default();
                observer.on_metrics(&metrics);
                return Ok(CopyDagOutcome {
                    decision: CopyDecision::ServerSide,
                    metrics,
                });
            }
            Err(error) if crate::copy_fallback::should_attempt_copy_fallback(&error) => {
                tracing::warn!(
                    target: "copy_fallback",
                    error = %error,
                    "folder server copy refused, copying its files one by one"
                );
                provider.abandon_server_copy_count();
                CopyFallbackTrigger::ServerRejected {
                    kind: TransferError::from_provider(&error).kind,
                }
            }
            Err(error) => return Err(error),
        }
    } else {
        CopyFallbackTrigger::CapabilityUnavailable
    };
    copy_folder_by_files(
        provider,
        &from,
        &to,
        unlisted.is_some(),
        observer,
        trigger,
        0,
    )
    .await
}

/// Whether `from`, which has no object of its own (`stat` said `NotFound`),
/// is a folder all the same: on an object store the objects under it make it
/// one, or its marker (`from/`) when it is empty. Moved as one file it would
/// fail as not found. A listing that cannot be read is an error, not a "no".
async fn folder_without_an_object(
    provider: &CopyProviderHandle,
    from: &str,
) -> Result<bool, ProviderError> {
    let folder = from.trim_end_matches('/');
    if folder.is_empty() {
        return Ok(false);
    }
    match provider.list(folder).await {
        Ok(entries) if !entries.is_empty() => return Ok(true),
        Ok(_) | Err(ProviderError::NotFound(_)) => {}
        Err(error) => return Err(error),
    }
    match provider.stat(&format!("{folder}/")).await {
        Ok(_) => Ok(true),
        Err(ProviderError::NotFound(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// What a listing of `folder` names to copy: each item once, without the
/// folder's own `.` and `..`. A name that is not one path component is refused,
/// and so are two different items of one name (Google Drive and MEGA keep them):
/// they have one path, which reaches only one of them, and the other would be
/// left out without a word. A repeated entry with no id of its own could be
/// either, so it is refused too.
fn folder_children(
    folder: &str,
    listing: Vec<RemoteEntry>,
) -> Result<Vec<RemoteEntry>, ProviderError> {
    let mut seen = HashMap::new();
    let mut children = Vec::with_capacity(listing.len());
    for entry in listing {
        if entry.name == "." || entry.name == ".." {
            continue;
        }
        listed_name_is_one_component(folder, &entry.name)?;
        let item = (
            entry.is_symlink,
            entry.size,
            entry.modified.clone(),
            entry.metadata.clone(),
        );
        match seen.get(&(entry.name.clone(), entry.is_dir)) {
            // Named twice, copied once: the second time its own copy would be
            // found at the destination.
            Some(first) if *first == item && has_item_id(&entry) => continue,
            Some(first) if *first == item => {
                return Err(ProviderError::InvalidPath(format!(
                    "{folder} lists {:?} twice, and nothing tells whether that is one item or two of the same name: if there are two, rename one of them first",
                    entry.name
                )))
            }
            Some(_) => {
                return Err(ProviderError::InvalidPath(format!(
                    "{folder} holds two different items named {:?}, and a copy by path cannot tell them apart: rename one of them first",
                    entry.name
                )))
            }
            None => {
                seen.insert((entry.name.clone(), entry.is_dir), item);
                children.push(entry);
            }
        }
    }
    Ok(children)
}

/// Whether the provider says which item an entry is: an id of its own, not its
/// parent's.
fn has_item_id(entry: &RemoteEntry) -> bool {
    entry.metadata.iter().any(|(key, value)| {
        let is_id = ["id", "uid", "uuid", "handle"].contains(&key.as_str())
            || (key.ends_with("_id") && !key.starts_with("parent"));
        is_id && !value.is_empty()
    })
}

/// Copy a folder as its files, after [`folder_copy_preflight`]: create `to`,
/// copy each file through the file DAG, descend into subfolders. A link to a
/// folder is not followed (`up -> ..` would copy the tree into itself without
/// end) and is reported in the log; a listed name that is not one path
/// component stops the copy. `unlisted` says that the preflight could not
/// tell whether `to` is there.
async fn copy_folder_by_files(
    provider: CopyProviderHandle,
    from: &str,
    to: &str,
    unlisted: bool,
    observer: Arc<dyn DagObserver>,
    trigger: CopyFallbackTrigger,
    node_base: usize,
) -> Result<CopyDagOutcome, ProviderError> {
    // Children are joined with one `/`, so the roots lose a trailing one.
    let from_root = from.trim_end_matches('/');
    let to_root = to.trim_end_matches('/');
    let provider = provider.stop_only();
    let folder_observer = Arc::new(FolderCopyObserver::new(Arc::clone(&observer), node_base));
    let mut metrics = TransferDagMetrics::default();
    let mut copied_files: u64 = 0;
    let mut relayed: u64 = 0;
    let mut root_created = false;
    let mut pending = vec![(from_root.to_string(), to_root.to_string())];
    let result: Result<(), ProviderError> = async {
        while let Some((source_dir, target_dir)) = pending.pop() {
            // A Stop creates no further folder either: every write of the
            // walk ends with it, not only the files.
            if provider.stop_requested() {
                return Err(ProviderError::Cancelled);
            }
            // Read before the folder is made: a listing that cannot be copied
            // whole leaves nothing of this folder behind.
            let entries = folder_children(&source_dir, provider.list(&source_dir).await?)?;
            if unlisted && !root_created {
                create_unlisted_folder(&provider, &target_dir).await?;
            } else {
                provider.mkdir(&target_dir).await?;
            }
            root_created = true;
            for entry in entries {
                let source = format!("{source_dir}/{}", entry.name);
                let target = format!("{target_dir}/{}", entry.name);
                if entry.is_dir && !entry.is_walkable_dir() {
                    tracing::warn!(
                        target: "copy_fallback",
                        link = %source,
                        "a link to a folder is not followed by a folder copy, it was not copied"
                    );
                    continue;
                }
                if entry.is_walkable_dir() {
                    pending.push((source, target));
                    continue;
                }
                // A Stop starts no further file; the copies made stay.
                if provider.stop_requested() {
                    return Err(ProviderError::Cancelled);
                }
                // The preflight found the destination empty, but reserved
                // nothing: a file another writer put there since is looked
                // for right before this one is written, because not every
                // server can refuse an existing name in the write itself.
                match provider.stat(&target).await {
                    Err(ProviderError::NotFound(_)) => {}
                    Ok(_) => {
                        return Err(ProviderError::AlreadyExists(format!(
                            "{target} appeared at the destination while copying, written by someone else, and was left untouched"
                        )))
                    }
                    Err(error) => return Err(error),
                }
                let child: Arc<dyn DagObserver> = Arc::clone(&folder_observer) as _;
                let outcome =
                    execute_copy_file_dag(provider.clone(), source, target, child).await?;
                metrics.absorb(&outcome.metrics);
                folder_observer.file_done(&outcome.metrics);
                copied_files += 1;
                if outcome.decision != CopyDecision::ServerSide {
                    relayed += 1;
                }
            }
        }
        Ok(())
    }
    .await;
    match result {
        Ok(()) => {
            observer.on_metrics(&metrics);
            let decision = if relayed == copied_files && relayed > 0 {
                CopyDecision::DownloadUpload { trigger }
            } else if relayed > 0 {
                CopyDecision::FileByFile {
                    trigger,
                    server_side: copied_files - relayed,
                    relayed,
                }
            } else {
                // No file, or none that left the server.
                CopyDecision::ServerSide
            };
            Ok(CopyDagOutcome { decision, metrics })
        }
        Err(error @ ProviderError::Cancelled) => Err(error),
        Err(error) => {
            let note = if root_created {
                format!(
                    "The folder copy stopped after {copied_files} files: {to_root} holds a partial copy, {from_root} is unchanged"
                )
            } else {
                format!("Nothing was copied, {from_root} is unchanged")
            };
            Err(with_partial_copy_note(error, &note))
        }
    }
}

/// One file. A folder goes through [`execute_copy_dag`].
///
/// Execute one production copy through [`TransferDagBuilder::shaped_copy`]:
/// [`native_file_copy`], then [`relay_file_copy`] when the server cannot.
async fn execute_copy_file_dag(
    provider: CopyProviderHandle,
    from: String,
    to: String,
    observer: Arc<dyn DagObserver>,
) -> Result<CopyDagOutcome, ProviderError> {
    match native_file_copy(&provider, &from, &to, &observer).await? {
        FileCopyStep::Done(outcome) => Ok(outcome),
        FileCopyStep::Relay(relay) => relay_file_copy(provider, from, to, observer, relay).await,
    }
}

/// Where a file copy stands after its native part.
enum FileCopyStep {
    /// The server copied the file.
    Done(CopyDagOutcome),
    /// The server cannot: nothing was written, and the bytes have to move.
    Relay(FileCopyRelay),
}

/// What the download and upload legs need to know of the native part.
struct FileCopyRelay {
    trigger: CopyFallbackTrigger,
    source_size: u64,
    /// Nodes already reported, so the legs' node ids stay unique.
    node_offset: usize,
}

/// The native part of a file copy. A provider without server-side copy skips
/// it. A recoverable rejection from a dispatched `ServerSideCopy` node is
/// recorded as [`ObservedOutcome::Fallback`] and answered as a relay.
/// Non-recoverable errors retain their typed file scope and never reach the
/// relay; neither does the end of a job the server accepted.
async fn native_file_copy(
    provider: &CopyProviderHandle,
    from: &str,
    to: &str,
    observer: &Arc<dyn DagObserver>,
) -> Result<FileCopyStep, ProviderError> {
    let caps = provider.transfer_capabilities().await?;
    let native = TransferDagBuilder::shaped_copy(&caps);
    let source_size = provider.source_size(from).await.unwrap_or(0);
    if !native.server_side {
        return Ok(FileCopyStep::Relay(FileCopyRelay {
            trigger: CopyFallbackTrigger::CapabilityUnavailable,
            source_size,
            node_offset: 0,
        }));
    }

    let answer = Arc::new(NativeCopyAnswer::default());
    run_copy_shape(
        &native,
        provider.clone(),
        Arc::from(from),
        Arc::from(to),
        None,
        Arc::clone(&answer),
        Arc::new(CopyDagObserver {
            inner: Arc::clone(observer),
            node_offset: 0,
        }),
    )
    .await?;

    let refused = answer
        .refused
        .lock()
        .expect("copy fallback trigger poisoned")
        .take();
    if let Some(trigger) = refused {
        provider.abandon_server_copy_count();
        return Ok(FileCopyStep::Relay(FileCopyRelay {
            trigger,
            source_size,
            node_offset: native.dag.nodes().len(),
        }));
    }
    let job = answer.job.lock().expect("copy job slot poisoned").take();
    provider.finish_server_job(job).await?;

    let metrics = TransferDagMetrics {
        logical_bytes: source_size,
        wire_bytes: 0,
        local_payload_bytes: 0,
        bytes_transferred: source_size,
        ..TransferDagMetrics::default()
    };
    observer.on_metrics(&metrics);
    Ok(FileCopyStep::Done(CopyDagOutcome {
        decision: CopyDecision::ServerSide,
        metrics,
    }))
}

/// Move a file's bytes through this computer: the observable `DownloadFile`
/// then `UploadFile` shape. A Stop starts neither of them.
async fn relay_file_copy(
    provider: CopyProviderHandle,
    from: String,
    to: String,
    observer: Arc<dyn DagObserver>,
    relay: FileCopyRelay,
) -> Result<CopyDagOutcome, ProviderError> {
    let legs = TransferDagBuilder::shaped_copy(&TransferCapabilities::default());
    let staged =
        crate::util::scratch::PrivateTemp::new("object").map_err(ProviderError::IoError)?;
    let temp: Arc<str> = Arc::from(staged.path().to_string_lossy().as_ref());
    let result = run_copy_shape(
        &legs,
        provider,
        Arc::from(from.as_str()),
        Arc::from(to.as_str()),
        Some(temp),
        Arc::default(),
        Arc::new(CopyDagObserver {
            inner: Arc::clone(&observer),
            node_offset: relay.node_offset,
        }),
    )
    .await;
    let local_bytes = std::fs::metadata(staged.path())
        .map(|meta| meta.len())
        .unwrap_or(0);
    drop(staged);
    result?;
    let logical_bytes = relay.source_size.max(local_bytes);
    let metrics = TransferDagMetrics {
        logical_bytes,
        wire_bytes: local_bytes.saturating_mul(2),
        local_payload_bytes: local_bytes,
        bytes_transferred: logical_bytes,
        copy_fallbacks: 1,
        ..TransferDagMetrics::default()
    };
    observer.on_metrics(&metrics);
    Ok(CopyDagOutcome {
        decision: CopyDecision::DownloadUpload {
            trigger: relay.trigger,
        },
        metrics,
    })
}

/// What a `ServerSideCopy` node leaves for after its graph, when the job slot
/// has been given back.
#[derive(Default)]
struct NativeCopyAnswer {
    /// The server refused the copy at a capability boundary.
    refused: StdMutex<Option<CopyFallbackTrigger>>,
    /// The server accepted the copy as a job still to wait for.
    job: StdMutex<Option<Box<dyn ServerCopyJob>>>,
}

#[allow(clippy::too_many_arguments)]
async fn run_copy_shape(
    built: &CopyDag,
    provider: CopyProviderHandle,
    from: Arc<str>,
    to: Arc<str>,
    temp: Option<Arc<str>>,
    native_answer: Arc<NativeCopyAnswer>,
    observer: Arc<dyn DagObserver>,
) -> Result<(), ProviderError> {
    let endpoint = provider.endpoint_identity().await?;
    let disk_requests = temp
        .as_ref()
        .map(|path| {
            vec![
                DiskLeaseRequest::write(path.as_ref()),
                DiskLeaseRequest::read(path.as_ref()),
            ]
        })
        .unwrap_or_default();
    // A user-initiated copy is foreground work. The lease covers the whole
    // graph, so native and download-upload fallback shapes cannot exceed the
    // endpoint or local-device caps between nodes. `scope` publishes the job
    // to spawned nodes, including a `block_on` root with no task id.
    let job_lease = crate::transfer_dag::governor::global()
        .acquire_job(endpoint, TransferPriority::Foreground, disk_requests)
        .await;
    let first_error: Arc<StdMutex<Option<ProviderError>>> = Arc::new(StdMutex::new(None));
    let runner: Arc<dyn DagNodeRunner> = {
        let first_error = Arc::clone(&first_error);
        Arc::new(move |node: TransferNode| -> NodeFuture {
            let provider = provider.clone();
            let from = Arc::clone(&from);
            let to = Arc::clone(&to);
            let temp = temp.clone();
            let first_error = Arc::clone(&first_error);
            let native_answer = Arc::clone(&native_answer);
            Box::pin(async move {
                match node.kind {
                    TransferNodeKind::ServerSideCopy => {
                        match provider.start_server_side_copy(&from, &to).await {
                            Ok(job) => {
                                *native_answer.job.lock().expect("copy job slot poisoned") = job;
                                NodeOutcome::Completed
                            }
                            Err(error)
                                if crate::copy_fallback::should_attempt_copy_fallback(&error) =>
                            {
                                let kind = TransferError::from_provider(&error).kind;
                                *native_answer
                                    .refused
                                    .lock()
                                    .expect("copy fallback trigger poisoned") =
                                    Some(CopyFallbackTrigger::ServerRejected { kind });
                                NodeOutcome::CopyFallback
                            }
                            Err(error) => record_failure(&first_error, error, FailureScope::File),
                        }
                    }
                    TransferNodeKind::DownloadFile => {
                        let Some(temp) = temp.as_deref() else {
                            return record_failure(
                                &first_error,
                                ProviderError::TransferFailed(
                                    "DownloadFile copy node missing temp path".to_string(),
                                ),
                                FailureScope::File,
                            );
                        };
                        match provider.download(&from, temp).await {
                            Ok(()) => NodeOutcome::Completed,
                            Err(error) => record_failure(&first_error, error, FailureScope::File),
                        }
                    }
                    TransferNodeKind::UploadFile => {
                        let Some(temp) = temp.as_deref() else {
                            return record_failure(
                                &first_error,
                                ProviderError::TransferFailed(
                                    "UploadFile copy node missing temp path".to_string(),
                                ),
                                FailureScope::File,
                            );
                        };
                        match provider.upload(temp, &to).await {
                            Ok(()) => NodeOutcome::Completed,
                            Err(error) => record_failure(&first_error, error, FailureScope::File),
                        }
                    }
                    _ => NodeOutcome::Completed,
                }
            })
        })
    };

    // DAG-P2-01: shared process-global buffer-byte pool (see governor.rs).
    let manager =
        crate::transfer_dag::governor::global().child_manager(TransferBudget::from_file_slots(1));
    job_lease
        .scope(async {
            match execute_dag_with_options(
                &built.dag,
                &manager,
                runner,
                observer,
                None,
                DagExecuteOptions::default(),
            )
            .await
            {
                Ok(_) => Ok(()),
                Err(error) => Err(first_error
                    .lock()
                    .expect("copy first-error slot poisoned")
                    .take()
                    .unwrap_or_else(|| ProviderError::TransferFailed(error.to_string()))),
            }
        })
        .await
}

fn cancelled_transfer_error() -> ProviderError {
    ProviderError::TransferFailed("Transfer cancelled by user".to_string())
}

/// The error of an upload stopped after its finish was sent.
fn stopped_while_finishing() -> ProviderError {
    crate::providers::applied_unconfirmed(
        "the finish was in flight when the transfer stopped: refresh the destination and check whether the file exists before trying again"
            .to_string(),
    )
}

/// Finish was sent and the answer does not say whether the file is stored.
/// A user Stop during the wait is that case: the request may already have
/// been accepted.
fn finish_outcome_is_unknown(error: &ProviderError) -> bool {
    crate::providers::was_applied(error)
        || matches!(
            error,
            ProviderError::Cancelled
                | ProviderError::Timeout
                | ProviderError::ConnectionLost(_)
                | ProviderError::NetworkError(_)
        )
        || matches!(
            error,
            ProviderError::TransferFailed(message) if message == "Transfer cancelled by user"
        )
}

/// The next open must not restore this session. A transport failure after
/// finish was entered may mean the server already stored the file. A closed
/// handle must not be restored either, including when deleting the checkpoint
/// fails.
fn finish_should_stay_closed(error: &ProviderError) -> bool {
    finish_outcome_is_unknown(error)
        || crate::providers::is_unresumable_multipart_handle_error(error)
}

/// Test-only gate just before finish takes the provider mutex. The hook
/// is keyed by the checkpoint directory of this run, then the future
/// yields, so a cancel parked inside the hook is observed before the
/// finish marker is written. Another run's directory does not match, so
/// it cannot consume this hook.
#[cfg(test)]
fn finish_lock_probe(dir: &std::path::Path) {
    let hook = FINISH_LOCK_PROBES
        .lock()
        .expect("probe poisoned")
        .remove(dir);
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
type FinishProbeHook = Box<dyn FnOnce() + Send>;
#[cfg(test)]
type FinishProbeMap = HashMap<std::path::PathBuf, FinishProbeHook>;
#[cfg(test)]
static FINISH_LOCK_PROBES: std::sync::LazyLock<std::sync::Mutex<FinishProbeMap>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

async fn race_cancel<T, F>(
    cancel_token: &Option<CancellationToken>,
    fut: F,
) -> Result<T, ProviderError>
where
    F: Future<Output = Result<T, ProviderError>>,
{
    match cancel_token {
        Some(tok) => {
            tokio::select! {
                biased;
                _ = tok.cancelled() => Err(cancelled_transfer_error()),
                result = fut => result,
            }
        }
        None => fut.await,
    }
}

/// Close an old session on the server, with five seconds for its answer.
/// `false` when it did not confirm; an error when the transfer is stopped.
async fn cleanup_session(
    provider: &SharedProvider,
    handle: MultipartHandle,
    cancel: &Option<CancellationToken>,
) -> Result<bool, ProviderError> {
    race_cancel(cancel, async {
        let mut guard = provider.lock().await;
        let p = guard.as_mut().ok_or(ProviderError::NotConnected)?;
        let abort = p.abort_multipart_upload(handle);
        Ok(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(5), abort).await,
            Ok(Ok(()))
        ))
    })
    .await
}

/// Run a plain single-file transfer through the graph engine.
///
/// `built` is the capability-shaped seven-node graph from
/// [`crate::transfer_dag::TransferDagBuilder::shaped_file`]; the caller builds
/// it once so it can also read `built.emit_progress` to construct an observer.
/// `file_size` is the byte length of the source object (the remote object on
/// the download direction, the local object on the upload direction): the
/// runner uses it to slice the local file into multipart chunks when the
/// shape calls for it; on the single-transfer-core shape it is observational
/// only.
///
/// `provider` is locked by the transfer nodes from their spawned tasks: the
/// caller MUST NOT hold a guard on the same mutex across this call or the
/// node would deadlock.
///
/// On the download direction the actual on-disk size after a successful
/// transfer is stored into `report_size` (the observer reports it in the
/// completion event); on the upload direction `report_size` is left at the
/// value the caller seeded it with. The typed [`ProviderError`] of a failed
/// transfer is recovered and returned, so the caller keeps its exact error
/// classification (CLI exit codes, GUI error strings) unchanged.
#[allow(clippy::too_many_arguments)]
pub async fn execute_single_file_dag_with(
    built: &ShapedFileDag,
    provider: SharedProvider,
    remote_path: String,
    local_path: String,
    modified: Option<String>,
    progress_cb: Option<ProgressCallback>,
    observer: Arc<dyn DagObserver>,
    report_size: Arc<AtomicU64>,
    file_size: u64,
    // FINDING-4 Part B: when present, the plain single-file transfer node races
    // its `download` / `upload` against this token so a user Stop
    // (`cancel_transfer` -> `ProviderState::request_cancel`) drops the in-flight
    // future promptly (russh is async, so dropping tears the SFTP stream down)
    // instead of running the current file to completion. The CLI passes one
    // that its Ctrl+C flag raises. `None` = no cancel wrapping.
    cancel_token: Option<CancellationToken>,
    // Where durable multipart checkpoints are journaled, and therefore which
    // orphan records this run is allowed to scavenge and abort. `None` means
    // the real per-user store under the AeroFTP data root, which is what the
    // three production call sites pass.
    //
    // It is a parameter rather than a `default_store()` call inside the body
    // because the body also *acts* on what it finds there: it aborts stale
    // provider sessions whose endpoint matches this one. With no way to
    // inject it, every test that shaped a multipart upload read and wrote the
    // developer's own `~/.config/aeroftp-dev/transfer-checkpoints`, so its
    // result depended on the machine's history rather than on the code. That
    // is not a hypothetical: it is how
    // `cancel_token_keeps_durable_multipart_session_for_resume` came to fail
    // on a residue seven days old (see its comment). Making this explicit at
    // every call site is deliberate — a new test cannot reach the real store
    // by forgetting something.
    checkpoint_store: Option<crate::transfer_dag::TransferCheckpointStore>,
    on_failure: MultipartFailure,
) -> Result<(), ProviderError> {
    let direction = built.direction;
    let remote: Arc<str> = Arc::from(remote_path.as_str());
    let local: Arc<str> = Arc::from(local_path.as_str());
    let modified: Option<Arc<str>> = modified.as_deref().map(Arc::from);
    // The progress callback is consumed once, by the transfer node; the slot
    // makes the runner closure `Fn` (it can hand the callback out without the
    // closure itself being `FnOnce`).
    let progress_slot: Arc<StdMutex<Option<ProgressCallback>>> =
        Arc::new(StdMutex::new(progress_cb));
    // The executor only surfaces a stringified `DagExecutionError`; the typed
    // provider error is stashed here so the caller keeps exact error semantics.
    let first_error: Arc<StdMutex<Option<ProviderError>>> = Arc::new(StdMutex::new(None));
    // Whether the provider was asked to upload the file whole, so that its
    // finish mark speaks of this upload.
    let whole_upload_started = Arc::new(AtomicBool::new(false));
    let whole_upload_finish_sent = Arc::new(AtomicBool::new(false));
    // DAG-P2-07: byte totals the transfer nodes attest at their success
    // points, folded into the metrics snapshot by SingleFileMetricsObserver
    // below. `bytes_total` is the logical (user-visible) total;
    // `wire_bytes_total` counts only payload that actually crossed the wire
    // this run (receipt-backed resumed parts contribute 0 to wire).
    let bytes_total = Arc::new(AtomicU64::new(0));
    let wire_bytes_total = Arc::new(AtomicU64::new(0));

    // Resolve the canonical endpoint once before the durable multipart state
    // is built. The checkpoint identity includes provider + endpoint + remote
    // destination, so receipts cannot bleed across accounts or destinations.
    let (aimd_provider_type, endpoint) = {
        let guard = provider.lock().await;
        let provider = guard.as_ref().ok_or(ProviderError::NotConnected)?;
        (Some(provider.provider_type()), provider.endpoint_identity())
    };

    // The file every part read is pinned to, the one the durable record names.
    let mut pinned_source: Option<crate::transfer_dag::FileMark> = None;
    // The multipart context is set up once, only when the shape actually fans
    // out into N `UploadPart` nodes. When the transfer core is a single
    // `UploadFile` or `DownloadFile`, the context stays `None` and every
    // `UploadPart`/`CommitTemp` branch short-circuits to the legacy no-op.
    let (multipart_state, durable_checkpoint): (
        Option<Arc<MultipartFileState>>,
        Option<Arc<StdMutex<DurableMultipartCheckpoint>>>,
    ) = if direction == TransferDirection::Upload && built.profile.upload_parts > 1 && file_size > 0
    {
        let layout = MultipartLayout::from_profile(
            file_size,
            built.profile.upload_parts,
            built.profile.preferred_chunk_size,
            &local_path,
        );
        let node_to_part: HashMap<usize, u32> = built
            .transfer
            .iter()
            .enumerate()
            .map(|(idx, node_id)| (*node_id, (idx + 1) as u32))
            .collect();
        // Size, time and identity from one open handle, so they describe one
        // file even if the path is swapped while they are read.
        let source_file = std::fs::File::open(&local_path).map_err(ProviderError::IoError)?;
        let source_meta = source_file.metadata().map_err(ProviderError::IoError)?;
        let source_id = crate::transfer_dag::held_file_id(&source_file);
        let changed_unix_nanos = crate::transfer_dag::held_change_time(&source_file);
        pinned_source = held_file_mark(&source_file);
        drop(source_file);
        // Every part read is pinned to this identity: without one the reads
        // cannot be tied to the file observed here, so refuse, as the batch
        // path's `UploadSource::observe` does.
        #[cfg(any(unix, windows))]
        if source_id.is_none() {
            return Err(ProviderError::IoError(std::io::Error::other(format!(
                "Cannot establish local file identity for '{local_path}'"
            ))));
        }
        let source = crate::transfer_dag::CheckpointSourceIdentity {
            local_path: local_path.clone(),
            size: source_meta.len(),
            modified_unix_nanos: crate::transfer_dag::modified_unix_nanos(&source_meta),
            file_id: source_id,
            change_settled: crate::transfer_dag::FileMark::settled_for_resume(changed_unix_nanos),
            changed_unix_nanos,
        };
        let destination = crate::transfer_dag::CheckpointDestinationIdentity {
            provider: format!("{:?}", aimd_provider_type.expect("provider resolved")),
            protocol: endpoint.protocol.clone(),
            host: endpoint.host.clone(),
            account: endpoint.account.clone(),
            remote_path: remote_path.clone(),
        };
        let checkpoint_layout = crate::transfer_dag::CheckpointLayout {
            total_size: layout.total_size,
            total_parts: layout.total_parts,
            preferred_part_size: layout.preferred_part_size,
        };
        let store = match checkpoint_store {
            Some(store) => store,
            None => crate::transfer_dag::TransferCheckpointStore::default_store()
                .map_err(ProviderError::TransferFailed)?,
        };
        // Conservative orphan scavenging: only records past the durable TTL,
        // only for this exact connected endpoint/provider, and only after a
        // successful provider abort. Unknown, current, and failed-abort records
        // stay intact for a later resume or a safer operator decision.
        let stale = store
            .stale_nonterminal()
            .map_err(ProviderError::TransferFailed)?;
        for stale_record in stale.into_iter().filter(|record| {
            record.destination.provider
                == format!(
                    "{:?}",
                    aimd_provider_type.as_ref().expect("provider resolved")
                )
                && record.destination.protocol == endpoint.protocol
                && record.destination.host == endpoint.host
                && record.destination.account == endpoint.account
        }) {
            let Some(_lease) = store
                .claim_stale(&stale_record)
                .map_err(ProviderError::TransferFailed)?
            else {
                continue;
            };
            let Some(upload_id) = stale_record.upload_id.clone() else {
                store
                    .remove(&stale_record.transfer_key)
                    .map_err(ProviderError::TransferFailed)?;
                continue;
            };
            let handle = MultipartHandle {
                upload_id,
                remote_path: stale_record.destination.remote_path.clone(),
            };
            let aborted = cleanup_session(&provider, handle, &cancel_token).await?;
            if aborted {
                store
                    .remove(&stale_record.transfer_key)
                    .map_err(ProviderError::TransferFailed)?;
            }
        }
        let key = crate::transfer_dag::checkpoint::transfer_key(
            &source,
            &destination,
            &checkpoint_layout,
        );
        // A run that was just stopped can take a moment to let go.
        let mut waits = 0;
        let lease = loop {
            if let Some(lease) = store.try_run(&key).map_err(ProviderError::TransferFailed)? {
                break lease;
            }
            if waits == 20 {
                return Err(ProviderError::TransferFailed(
                    "Another upload of this file to the same place is running".into(),
                ));
            }
            waits += 1;
            race_cancel(&cancel_token, async {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                Ok(())
            })
            .await?;
        };
        if cancel_token.as_ref().is_some_and(|t| t.is_cancelled()) {
            return Err(cancelled_transfer_error());
        }
        let opened = store
            .open_or_create(source, destination, checkpoint_layout)
            .map_err(ProviderError::TransferFailed)?;
        // The source changed since the parts of that session were sent, so
        // nothing will finish it. Best effort: a refusal leaves what an
        // upload given up for good leaves, and never stops this one.
        if let Some(upload_id) = opened.superseded_upload_id {
            let handle = MultipartHandle {
                upload_id,
                remote_path: remote_path.clone(),
            };
            if !cleanup_session(&provider, handle, &cancel_token).await? {
                tracing::warn!("could not abort the replaced multipart upload");
            }
        }
        let checkpoint = Arc::new(StdMutex::new(DurableMultipartCheckpoint {
            _lease: lease,
            store,
            record: opened.checkpoint,
        }));
        let state = MultipartFileState::new(layout, node_to_part);
        if opened.resumed {
            let restored = {
                let checkpoint = checkpoint.lock().expect("checkpoint mutex poisoned");
                (checkpoint.restored_handle(), checkpoint.restored_receipts())
            };
            if let Some(handle) = restored.0 {
                state
                    .restore_session(handle, restored.1)
                    .await
                    .map_err(|failure| ProviderError::TransferFailed(failure.message))?;
            }
        }
        (Some(state), Some(checkpoint))
    } else {
        (None, None)
    };
    // A fanned-out upload reports through the parts, not through a transfer
    // node: the callback leaves the slot here, before any node runs.
    let part_progress: Option<Arc<PartProgress>> = multipart_state.as_ref().and_then(|state| {
        progress_slot
            .lock()
            .expect("progress slot poisoned")
            .take()
            .map(|callback| Arc::new(PartProgress::new(callback, state.layout().total_size)))
    });

    let runner: Arc<dyn DagNodeRunner> = {
        // The graph runs each node on a task of its own, where the commit
        // message the caller put around this transfer is not in reach.
        let commit_message = crate::providers::commit_message::current();
        let provider = Arc::clone(&provider);
        let remote = Arc::clone(&remote);
        let local = Arc::clone(&local);
        let modified = modified.clone();
        let progress_slot = Arc::clone(&progress_slot);
        let first_error = Arc::clone(&first_error);
        let whole_upload_started = Arc::clone(&whole_upload_started);
        let whole_upload_finish_sent = Arc::clone(&whole_upload_finish_sent);
        let report_size = Arc::clone(&report_size);
        let carried_time = Arc::new(std::sync::Mutex::new(None::<String>));
        let multipart_state = multipart_state.clone();
        let durable_checkpoint = durable_checkpoint.clone();
        let part_progress = part_progress.clone();
        let cancel_token = cancel_token.clone();
        let bytes_total = Arc::clone(&bytes_total);
        let wire_bytes_total = Arc::clone(&wire_bytes_total);
        Arc::new(move |node: TransferNode| -> NodeFuture {
            let commit_message = commit_message.clone();
            let provider = Arc::clone(&provider);
            let remote = Arc::clone(&remote);
            let local = Arc::clone(&local);
            let modified = modified.clone();
            let progress_slot = Arc::clone(&progress_slot);
            let first_error = Arc::clone(&first_error);
            let whole_upload_started = Arc::clone(&whole_upload_started);
            let whole_upload_finish_sent = Arc::clone(&whole_upload_finish_sent);
            let report_size = Arc::clone(&report_size);
            let carried_time = Arc::clone(&carried_time);
            let multipart_state = multipart_state.clone();
            let durable_checkpoint = durable_checkpoint.clone();
            let part_progress = part_progress.clone();
            let cancel_token = cancel_token.clone();
            let bytes_total = Arc::clone(&bytes_total);
            let wire_bytes_total = Arc::clone(&wire_bytes_total);
            Box::pin(async move {
                match node.kind {
                    TransferNodeKind::DownloadFile => {
                        let cb = progress_slot.lock().expect("progress slot poisoned").take();
                        let mut guard = provider.lock().await;
                        let Some(p) = guard.as_mut() else {
                            return record_failure(
                                &first_error,
                                ProviderError::NotConnected,
                                FailureScope::File,
                            );
                        };
                        let dl = async {
                            p.download_checked(
                                &remote,
                                &local,
                                (file_size > 0).then_some(file_size),
                                cb,
                            )
                            .await
                        };
                        let res = match &cancel_token {
                            Some(tok) => tokio::select! {
                                biased;
                                _ = tok.cancelled() => Err(ProviderError::TransferFailed(
                                    "Transfer cancelled by user".to_string(),
                                )),
                                r = dl => r,
                            },
                            None => dl.await,
                        };
                        match res {
                            Ok(()) => {
                                // Report the real on-disk size; fall back to the
                                // caller-seeded value if the stat fails.
                                if let Ok(meta) = std::fs::metadata(&*local) {
                                    report_size.store(meta.len(), Ordering::SeqCst);
                                    bytes_total.store(meta.len(), Ordering::SeqCst);
                                    wire_bytes_total.store(meta.len(), Ordering::SeqCst);
                                }
                                // A fallback inside the provider read its own
                                // object. Taken under this lock: another transfer
                                // on the session would start a record of its own.
                                *carried_time.lock().expect("carried time poisoned") =
                                    p.take_download_time(false);
                                NodeOutcome::Completed
                            }
                            Err(e) => record_failure(&first_error, e, FailureScope::File),
                        }
                    }
                    TransferNodeKind::UploadFile => {
                        let cb = progress_slot.lock().expect("progress slot poisoned").take();
                        let mut upload = WholeUpload {
                            provider: provider.lock().await,
                            finish_sent: &whole_upload_finish_sent,
                        };
                        let Some(p) = upload.provider.as_mut() else {
                            return record_failure(
                                &first_error,
                                ProviderError::NotConnected,
                                FailureScope::File,
                            );
                        };
                        p.forget_finish();
                        whole_upload_started.store(true, Ordering::SeqCst);
                        let ul = crate::providers::commit_message::with(
                            commit_message.as_deref(),
                            p.upload(&local, &remote, cb),
                        );
                        let res = match &cancel_token {
                            Some(tok) => tokio::select! {
                                biased;
                                _ = tok.cancelled() => Err(ProviderError::TransferFailed(
                                    "Transfer cancelled by user".to_string(),
                                )),
                                r = ul => r,
                            },
                            None => ul.await,
                        };
                        let stopped = cancel_token.as_ref().is_some_and(|t| t.is_cancelled());
                        let res = match res {
                            Err(e) if crate::providers::was_applied(&e) => Err(e),
                            Err(_) if stopped && p.finish_was_in_flight() => {
                                Err(stopped_while_finishing())
                            }
                            res => res,
                        };
                        match res {
                            Ok(()) => {
                                // Whole-file upload: attest the real on-disk
                                // source length (mirrors the download arm).
                                // If the stat fails, keep the caller-declared
                                // size rather than attesting nothing.
                                let attested = std::fs::metadata(&*local)
                                    .map(|meta| meta.len())
                                    .unwrap_or(file_size);
                                bytes_total.store(attested, Ordering::SeqCst);
                                wire_bytes_total.store(attested, Ordering::SeqCst);
                                NodeOutcome::Completed
                            }
                            Err(e) => record_failure(&first_error, e, FailureScope::File),
                        }
                    }
                    TransferNodeKind::UploadPart => {
                        let Some(state) = multipart_state.as_ref() else {
                            return record_failure(
                                &first_error,
                                ProviderError::TransferFailed(
                                    "UploadPart node without multipart context".to_string(),
                                ),
                                FailureScope::Part,
                            );
                        };
                        let Some(part_number) = state.part_number_for_node(node.id) else {
                            return record_failure(
                                &first_error,
                                ProviderError::TransferFailed(format!(
                                    "UploadPart node {} not mapped to a part number",
                                    node.id
                                )),
                                FailureScope::Part,
                            );
                        };
                        // A receipt is durable only after the checkpoint's
                        // atomic write succeeded. On restart, receipt-backed
                        // nodes complete without another provider upload, so
                        // only the missing parts are dispatched to the wire.
                        if durable_checkpoint.as_ref().is_some_and(|checkpoint| {
                            checkpoint
                                .lock()
                                .expect("checkpoint mutex poisoned")
                                .has_receipt(part_number)
                        }) {
                            if let (Some(progress), Ok((_, len))) = (
                                part_progress.as_ref(),
                                state.layout().part_range(part_number),
                            ) {
                                progress.part_done(len);
                            }
                            return NodeOutcome::Completed;
                        }
                        // 1. Lazy begin through the same once-guarded file state
                        //    used by the batch DAG runner.
                        let begin_result: Result<(), ProviderError> = state
                            .with_begin_gate(async {
                                if !state.needs_begin().await {
                                    return Ok(());
                                }
                                let mut guard = provider.lock().await;
                                let Some(p) = guard.as_mut() else {
                                    return Err(ProviderError::NotConnected);
                                };
                                let begin = async {
                                    p.begin_multipart_upload(
                                        &remote,
                                        state.layout().total_size,
                                        Some(&state.layout().content_type),
                                        Some(&local),
                                    )
                                    .await
                                };
                                match race_cancel(&cancel_token, begin).await {
                                    Ok(handle) => {
                                        if let Some(checkpoint) = durable_checkpoint.as_ref() {
                                            checkpoint
                                                .lock()
                                                .expect("checkpoint mutex poisoned")
                                                .begin(&handle)?;
                                        }
                                        state.install_handle(handle).await;
                                        Ok(())
                                    }
                                    Err(error) => Err(error),
                                }
                            })
                            .await;
                        if let Err(error) = begin_result {
                            return record_failure(&first_error, error, FailureScope::Part);
                        }

                        let handle = match state.clone_handle().await {
                            Some(handle) => handle,
                            None => {
                                return record_failure(
                                    &first_error,
                                    ProviderError::TransferFailed(
                                        "Multipart session was not begun".to_string(),
                                    ),
                                    FailureScope::Part,
                                );
                            }
                        };

                        // 2. Resolve this part's byte range from the shared
                        //    validated layout. DAG-P2-05: the slice is handed to
                        //    the provider as a `PartBody::DiskSlice`, not read
                        //    into an owned buffer here; streaming providers read a
                        //    bounded window, owning providers materialize it
                        //    inside `upload_part_body`. Both stay inside the held
                        //    `buffer_bytes` lease.
                        let (offset, len) = match state.layout().part_range(part_number) {
                            Ok(range) => range,
                            Err(failure) => {
                                return record_failure(
                                    &first_error,
                                    ProviderError::TransferFailed(failure.message),
                                    FailureScope::Part,
                                );
                            }
                        };

                        // 3. Upload the part using the resolved handle.
                        let cloned_worker = {
                            let mut guard = provider.lock().await;
                            let Some(p) = guard.as_mut() else {
                                return record_failure(
                                    &first_error,
                                    ProviderError::NotConnected,
                                    FailureScope::Part,
                                );
                            };
                            clone_multipart_worker(p.as_mut())
                        };
                        let upload_result = if let Some(mut worker) = cloned_worker {
                            race_cancel(&cancel_token, async {
                                worker
                                    .upload_part_body(
                                        &handle,
                                        part_number,
                                        crate::transfer_multipart::PartBody::pinned_disk_slice(
                                            local.to_string(),
                                            offset,
                                            len,
                                            pinned_source,
                                        ),
                                    )
                                    .await
                            })
                            .await
                        } else {
                            let mut guard = provider.lock().await;
                            let Some(p) = guard.as_mut() else {
                                return record_failure(
                                    &first_error,
                                    ProviderError::NotConnected,
                                    FailureScope::Part,
                                );
                            };
                            race_cancel(&cancel_token, async {
                                p.upload_part_body(
                                    &handle,
                                    part_number,
                                    crate::transfer_multipart::PartBody::pinned_disk_slice(
                                        local.to_string(),
                                        offset,
                                        len,
                                        pinned_source,
                                    ),
                                )
                                .await
                            })
                            .await
                        };
                        match upload_result {
                            Ok(receipt) => {
                                match state.store_receipt_for_part(part_number, receipt).await {
                                    Ok(()) => {
                                        let receipt = state
                                            .sorted_receipts_snapshot()
                                            .await
                                            .into_iter()
                                            .find(|receipt| receipt.part_number == part_number)
                                            .expect("stored receipt must be present");
                                        if let Some(checkpoint) = durable_checkpoint.as_ref() {
                                            if let Err(error) = checkpoint
                                                .lock()
                                                .expect("checkpoint mutex poisoned")
                                                .record_receipt(&receipt)
                                            {
                                                return record_failure(
                                                    &first_error,
                                                    error,
                                                    FailureScope::Part,
                                                );
                                            }
                                        }
                                        // Attest this part's size on the wire
                                        // only now that its upload succeeded.
                                        // Receipt-backed parts of a resumed
                                        // run return early above and
                                        // contribute 0 to the wire total.
                                        wire_bytes_total.fetch_add(len, Ordering::SeqCst);
                                        if let Some(progress) = part_progress.as_ref() {
                                            progress.part_done(len);
                                        }
                                        NodeOutcome::Completed
                                    }
                                    Err(failure) => record_failure(
                                        &first_error,
                                        ProviderError::TransferFailed(failure.message),
                                        FailureScope::Part,
                                    ),
                                }
                            }
                            Err(e) => record_failure(&first_error, e, FailureScope::Part),
                        }
                    }
                    TransferNodeKind::ServerSideCopy => {
                        // `shaped_file` never emits this kind. Production copy
                        // uses `execute_copy_dag`, whose node boundary records
                        // a typed fallback and then dispatches an observable
                        // DownloadFile -> UploadFile graph. Keep this defensive
                        // binding native-only so no hidden payload fallback can
                        // re-enter through the single-file runner.
                        let mut guard = provider.lock().await;
                        let Some(p) = guard.as_mut() else {
                            return record_failure(
                                &first_error,
                                ProviderError::NotConnected,
                                FailureScope::File,
                            );
                        };
                        match p.server_side_copy(&remote, &local).await {
                            Ok(()) => NodeOutcome::Completed,
                            Err(e) => record_failure(&first_error, e, FailureScope::File),
                        }
                    }
                    TransferNodeKind::CommitTemp => {
                        // For native multipart uploads this is the commit node:
                        // it finalizes the session by submitting the accumulated
                        // parts in part-number order. The handle is CLONED for
                        // the complete call and the slot is cleared only on
                        // success; on a commit-time failure the handle stays in
                        // place so the post-execute abort guard reliably aborts
                        // the orphaned session instead of leaking the upload id
                        // (audit ERR-01). The commit is fail-closed on the
                        // durable Verified fact (P2-03): VerifyChecksum runs
                        // before this node and writes Verified only after a
                        // truthful check, and this node refuses to finalize the
                        // provider session unless that fact is present. So an
                        // unverified payload can never be committed or reported
                        // complete. Ordering is explicit: provider complete,
                        // then the durable Committed fact, then visible success.
                        //
                        // For the single-transfer-core shape (a plain
                        // UploadFile/DownloadFile with no journal) this node
                        // makes NO atomic-commit claim: any temp-file rename or
                        // in-place write boundary is owned by the provider's own
                        // download/upload (see providers::atomic_write), so there
                        // is nothing to commit here and no false claim to make.
                        if let Some(state) = multipart_state.as_ref() {
                            let handle = state.clone_handle().await;
                            if let Some(handle) = handle {
                                if !state.has_all_receipts().await {
                                    return record_failure(
                                        &first_error,
                                        ProviderError::TransferFailed(format!(
                                            "multipart receipt count {} != expected {}",
                                            state.receipt_count().await,
                                            state.layout().total_parts
                                        )),
                                        FailureScope::File,
                                    );
                                }
                                // Fail-closed gate: never finalize the provider
                                // session unless the payload durably verified.
                                if durable_checkpoint.as_ref().is_some_and(|checkpoint| {
                                    !checkpoint
                                        .lock()
                                        .expect("checkpoint mutex poisoned")
                                        .is_verified()
                                }) {
                                    return record_failure(
                                        &first_error,
                                        ProviderError::TransferFailed(
                                            "multipart commit blocked: payload not durably verified"
                                                .to_string(),
                                        ),
                                        FailureScope::File,
                                    );
                                }
                                let parts = state.take_sorted_receipts().await;
                                // The marker is written inside the cancel race,
                                // after the provider mutex is held. A Stop while
                                // that mutex is still taken drops this future
                                // before the marker exists, so the session stays
                                // resumable. Once the marker is durable, a Stop
                                // or a crash during finish cannot restore the
                                // handle and send finish again.
                                let result = race_cancel(&cancel_token, async {
                                    // A test parks here, cancels, and lets the
                                    // select drop this future before the marker
                                    // is written. Production has no hook.
                                    #[cfg(test)]
                                    {
                                        let probe_dir =
                                            durable_checkpoint.as_ref().map(|checkpoint| {
                                                checkpoint
                                                    .lock()
                                                    .expect("checkpoint mutex poisoned")
                                                    .store_dir()
                                            });
                                        if let Some(dir) = probe_dir.as_deref() {
                                            finish_lock_probe(dir);
                                        }
                                        tokio::task::yield_now().await;
                                    }
                                    let mut guard = provider.lock().await;
                                    let Some(p) = guard.as_mut() else {
                                        return Err(ProviderError::NotConnected);
                                    };
                                    if let Some(checkpoint) = durable_checkpoint.as_ref() {
                                        checkpoint
                                            .lock()
                                            .expect("checkpoint mutex poisoned")
                                            .mark_finish_started()?;
                                    }
                                    p.complete_multipart_upload(handle, parts).await
                                })
                                .await;
                                match result {
                                    Ok(()) => {
                                        // The durable Committed fact must land
                                        // before this node reports Completed, and
                                        // mark_committed is itself fail-closed on
                                        // the Verified state. Finish was already
                                        // accepted, so a failed commit is an
                                        // unconfirmed stored file, not a resume
                                        // that sends finish again.
                                        if let Some(checkpoint) = durable_checkpoint.as_ref() {
                                            if let Err(error) = checkpoint
                                                .lock()
                                                .expect("checkpoint mutex poisoned")
                                                .mark_committed()
                                            {
                                                return record_failure(
                                                    &first_error,
                                                    crate::providers::applied_unconfirmed(format!(
                                                        "finish was accepted, but its checkpoint could not be committed ({error}): refresh the destination and check whether the file exists before trying again"
                                                    )),
                                                    FailureScope::File,
                                                );
                                            }
                                        }
                                        state.clear_handle_after_complete().await;
                                        // Multipart upload committed: the
                                        // layout total is the logical byte
                                        // truth for the whole object. The
                                        // wire total was attested per part as
                                        // each upload succeeded, so a resumed
                                        // run counts only the parts it
                                        // actually re-uploaded.
                                        bytes_total
                                            .store(state.layout().total_size, Ordering::SeqCst);
                                        if let Some(progress) = part_progress.as_ref() {
                                            progress.committed();
                                        }
                                        // A test cancels from that callback.
                                        // The yield lets the graph see Stop
                                        // before this node reports success.
                                        #[cfg(test)]
                                        tokio::task::yield_now().await;
                                        NodeOutcome::Completed
                                    }
                                    Err(error) => {
                                        // Read the marker before a definite
                                        // refusal clears it. A Stop that
                                        // arrives before the marker exists has
                                        // not sent finish, so it stays a plain
                                        // cancel and the receipts remain.
                                        let marked =
                                            durable_checkpoint.as_ref().is_some_and(|checkpoint| {
                                                checkpoint
                                                    .lock()
                                                    .expect("checkpoint mutex poisoned")
                                                    .finish_started()
                                            });
                                        let unknown = finish_outcome_is_unknown(&error);
                                        if !finish_should_stay_closed(&error) {
                                            if let Some(checkpoint) = durable_checkpoint.as_ref() {
                                                // A definite refusal did not
                                                // store the file. Clearing the
                                                // flag lets a later open resume
                                                // the missing work. If the clear
                                                // itself fails, the flag stays
                                                // and the next open starts over.
                                                let _ = checkpoint
                                                    .lock()
                                                    .expect("checkpoint mutex poisoned")
                                                    .clear_finish_started();
                                            }
                                        }
                                        let error = if marked
                                            && unknown
                                            && !crate::providers::was_applied(&error)
                                        {
                                            stopped_while_finishing()
                                        } else {
                                            error
                                        };
                                        record_failure(&first_error, error, FailureScope::File)
                                    }
                                }
                            } else {
                                NodeOutcome::Completed
                            }
                        } else {
                            NodeOutcome::Completed
                        }
                    }
                    TransferNodeKind::VerifyChecksum => {
                        // On the durable native-multipart path this is a real
                        // node. It runs after every UploadPart receipt and
                        // BEFORE CommitTemp finalizes the provider session, so
                        // the remote object is not yet finalized and no provider
                        // checksum is claimed here. Instead it verifies, from
                        // durable facts, that every part is present and that the
                        // local source still matches the identity that produced
                        // the uploaded parts, then records the durable Verified
                        // fact. A failed check is terminal for this file: it
                        // never reaches commit or visible completion.
                        if let Some(checkpoint) = durable_checkpoint.as_ref() {
                            let observed = observe_source(&local, pinned_source);
                            if let Err(error) = checkpoint
                                .lock()
                                .expect("checkpoint mutex poisoned")
                                .verify(&observed)
                            {
                                return record_failure(&first_error, error, FailureScope::File);
                            }
                        }
                        // No durable journal (a single UploadFile/DownloadFile
                        // core): the legacy path performs no checksum
                        // verification and makes no claim.
                        NodeOutcome::Completed
                    }
                    TransferNodeKind::PreserveMetadata => {
                        if direction == TransferDirection::Download {
                            let read_time =
                                carried_time.lock().expect("carried time poisoned").take();
                            crate::preserve_remote_mtime(
                                &local,
                                read_time.as_deref().or(modified.as_deref()),
                            );
                        }
                        NodeOutcome::Completed
                    }
                    // DiscoverRemote / DiscoverLocal / AcquireResource /
                    // EmitProgress: structural anchors, no-ops in the current
                    // slice. A single-file graph never produces any other kind.
                    _ => NodeOutcome::Completed,
                }
            })
        })
    };

    // DAG-P2-01: shared process-global buffer-byte pool (see governor.rs).
    let manager = crate::transfer_dag::governor::global().child_manager(single_file_budget(built));
    // A download also names the segmented sibling. Identity follows a symlink,
    // and that sibling can be another device. Same device collapses to one slot.
    let disk_requests = match direction {
        TransferDirection::Upload => vec![DiskLeaseRequest::read(local_path.clone())],
        TransferDirection::Download => crate::providers::multi_thread::download_job_disk_requests(
            std::path::Path::new(&local_path),
        ),
    };
    // Single-file GUI/CLI actions are foreground work. Hold one endpoint and
    // directional local-device lease for the complete graph, including native
    // multipart fan-out and terminal cleanup. `scope` publishes that job to
    // nodes spawned below, including when this future is a `block_on` root
    // with no task id, so a segmented download joins this lease.
    let job_lease = crate::transfer_dag::governor::global()
        .acquire_job(
            endpoint.clone(),
            TransferPriority::Foreground,
            disk_requests,
        )
        .await;

    // AIMD backpressure only helps when a shaped graph has real chunk/http/api
    // concurrency to tune. Plain single-stream providers such as SFTP request
    // only the one file slot, whose ceiling cannot shrink usefully, so keep
    // their dispatch path free of no-op adaptive bookkeeping.
    let aimd = single_file_needs_aimd(built).then(|| {
        // DAG-P2-06: seed from / learn into this endpoint's shaped-file profile.
        single_file_aimd_controller(
            &manager.budget(),
            aimd_provider_type,
            endpoint,
            crate::transfer_dag::global_profile_registry(),
            AimdConfig::runtime(),
        )
    });

    // Graph-scoped cancel is a child of the caller's token (when present) so
    // user Stop and first-part fail-fast both terminate resident siblings
    // within FAIL_FAST_ABORT_GRACE. Production keeps node_timeout = None so
    // valid long transfers are never cut by an arbitrary engine limit.
    let observer: Arc<dyn DagObserver> = Arc::new(SingleFileMetricsObserver {
        inner: observer,
        bytes_total,
        wire_bytes_total,
        direction,
    });
    job_lease
        .scope(async {
            let outcome = execute_dag_with_options(
                &built.dag,
                &manager,
                runner,
                observer,
                aimd,
                DagExecuteOptions {
                    parent_cancel: cancel_token,
                    ..DagExecuteOptions::default()
                },
            )
            .await;

            // A durable multipart session is intentionally preserved after a failure:
            // its journaled receipts are the proof that a restart may submit only the
            // missing parts. Legacy in-memory multipart state keeps the old best-effort
            // abort behavior. Expired durable records are scavenged conservatively by
            // a later connected run, which can abort the matching provider session.
            let mut failure = first_error
                .lock()
                .expect("first-error slot poisoned")
                .take();
            if outcome.is_err() {
                // The graph cancel drops the upload node before it can say that
                // its finish was already sent: the node leaves that behind as
                // it lets the provider go, which the lock waits for. Not the
                // provider's own mark, which another upload may have raised.
                if failure.is_none() && whole_upload_started.load(Ordering::SeqCst) {
                    drop(provider.lock().await);
                    if whole_upload_finish_sent.load(Ordering::SeqCst) {
                        failure = Some(stopped_while_finishing());
                    }
                }
                if let Some(checkpoint) = durable_checkpoint.as_ref() {
                    // A transfer that will not be resumed aborts its session instead,
                    // and drops the record only once the provider confirmed the abort:
                    // a record left behind is still found and retried by the
                    // scavenger, a record dropped too early would orphan the parts.
                    // A handle the provider has already closed (the restart hint,
                    // on the first failure as well as after a resume) cannot be
                    // reused, so the record is dropped and the next try opens a
                    // fresh session. An unconfirmed finish, including a Stop
                    // while finish is in flight, is dropped the same way and is
                    // not aborted, even when the caller asked to abort: keeping
                    // the receipts would restore the handle and send finish
                    // again, and a cancel could remove a file already stored.
                    let finish_started = checkpoint
                        .lock()
                        .expect("checkpoint mutex poisoned")
                        .finish_started();
                    let aborted = !finish_started
                        && on_failure == MultipartFailure::Abort
                        && abort_open_session(multipart_state.as_deref(), &provider).await;
                    let mut checkpoint = checkpoint.lock().expect("checkpoint mutex poisoned");
                    let committed = checkpoint.is_committed();
                    // The graph cancel drops the finish node before it can
                    // record an error. The flag then means finish was already
                    // sent, so an unknown outcome must not look like a plain
                    // cancel. A definite refusal, including a closed handle,
                    // keeps the error the provider returned.
                    let outcome_is_unknown = failure.as_ref().is_none_or(|error| {
                        finish_outcome_is_unknown(error) && !crate::providers::was_applied(error)
                    });
                    // A commit that already landed is not an unknown finish.
                    // The marker stays; it is not cleared to change the message.
                    if finish_started && outcome_is_unknown && !committed {
                        failure = Some(stopped_while_finishing());
                    }
                    if finish_started || drop_multipart_checkpoint(aborted, failure.as_ref()) {
                        if let Err(error) = checkpoint.remove() {
                            if failure.is_none() {
                                failure = Some(error);
                            }
                        }
                    } else {
                        checkpoint.mark_failed();
                    }
                } else if let Some(state) = multipart_state.as_ref() {
                    if !failure.as_ref().is_some_and(crate::providers::was_applied) {
                        if let Some(handle) = state.take_for_abort().await {
                            let mut guard = provider.lock().await;
                            if let Some(p) = guard.as_mut() {
                                let _ = p.abort_multipart_upload(handle).await;
                            }
                        }
                    }
                }
            }

            match outcome {
                Ok(_summary) => Ok(()),
                Err(dag_err) => {
                    Err(failure
                        .unwrap_or_else(|| ProviderError::TransferFailed(dag_err.to_string())))
                }
            }
        })
        .await
}

/// [`execute_single_file_dag_with`] for a production transfer: a failed or
/// cancelled multipart upload keeps its provider session and checkpoint for a
/// resume ([`MultipartFailure::KeepForResume`]).
#[allow(clippy::too_many_arguments)]
pub async fn execute_single_file_dag(
    built: &ShapedFileDag,
    provider: SharedProvider,
    remote_path: String,
    local_path: String,
    modified: Option<String>,
    progress_cb: Option<ProgressCallback>,
    observer: Arc<dyn DagObserver>,
    report_size: Arc<AtomicU64>,
    file_size: u64,
    // FINDING-4 Part B: when present, the plain single-file transfer node races
    // its `download` / `upload` against this token so a user Stop
    // (`cancel_transfer` -> `ProviderState::request_cancel`) drops the in-flight
    // future promptly (russh is async, so dropping tears the SFTP stream down)
    // instead of running the current file to completion. The CLI passes one
    // that its Ctrl+C flag raises. `None` = no cancel wrapping.
    cancel_token: Option<CancellationToken>,
    // Where durable multipart checkpoints are journaled, and therefore which
    // orphan records this run is allowed to scavenge and abort. `None` means
    // the real per-user store under the AeroFTP data root, which is what the
    // three production call sites pass.
    //
    // It is a parameter rather than a `default_store()` call inside the body
    // because the body also *acts* on what it finds there: it aborts stale
    // provider sessions whose endpoint matches this one. With no way to
    // inject it, every test that shaped a multipart upload read and wrote the
    // developer's own `~/.config/aeroftp-dev/transfer-checkpoints`, so its
    // result depended on the machine's history rather than on the code. That
    // is not a hypothetical: it is how
    // `cancel_token_keeps_durable_multipart_session_for_resume` came to fail
    // on a residue seven days old (see its comment). Making this explicit at
    // every call site is deliberate — a new test cannot reach the real store
    // by forgetting something.
    checkpoint_store: Option<crate::transfer_dag::TransferCheckpointStore>,
) -> Result<(), ProviderError> {
    execute_single_file_dag_with(
        built,
        provider,
        remote_path,
        local_path,
        modified,
        progress_cb,
        observer,
        report_size,
        file_size,
        cancel_token,
        checkpoint_store,
        MultipartFailure::KeepForResume,
    )
    .await
}

/// Stash the original [`ProviderError`] for the caller and return a typed
/// node failure so AIMD/cancel decisions never re-parse presentation text.
///
/// `scope` is set only when the node context makes it certain (File for the
/// single-stream transfer core / commit; Part for multipart part nodes).
/// Drop the durable multipart record when this attempt must not resume it.
///
/// `aborted` is a confirmed provider abort. A failure that names
/// [`crate::providers::MULTIPART_RESTART_UPLOAD_HINT`] means the handle is
/// already unusable, including on the first attempt: keeping it would restore
/// a session the provider has closed. An unconfirmed finish
/// ([`crate::providers::was_applied`]) is removed too, without an abort, so
/// the next run cannot restore the handle and send finish again, and a later
/// scavenger cannot cancel a session that may already have stored the file.
/// A plain part failure stays resumable.
fn drop_multipart_checkpoint(aborted: bool, failure: Option<&ProviderError>) -> bool {
    aborted
        || failure.is_some_and(crate::providers::is_unresumable_multipart_handle_error)
        || failure.is_some_and(crate::providers::was_applied)
}

fn record_failure(
    first_error: &Arc<StdMutex<Option<ProviderError>>>,
    error: ProviderError,
    scope: FailureScope,
) -> NodeOutcome {
    let typed = TransferError::from_provider(&error).with_scope(scope);
    let mut slot = first_error.lock().expect("first-error slot poisoned");
    if slot.is_none() {
        *slot = Some(error);
    }
    NodeOutcome::Failed(typed)
}

/// DAG-P2-06: the single construction point for the shaped single-file /
/// native-multipart AIMD controller. It binds learned tuning to `endpoint`
/// under the [`crate::transfer_dag::AdaptiveWorkload::ShapedFile`] shape, which
/// is distinct from the whole-file batch/sync key and the segmented-range key so
/// a chunk/http fan-out tuning cannot bleed across workload shapes. The registry
/// is a parameter so the wire-level test can inject a fresh instance and assert
/// the key this site records under.
fn single_file_aimd_controller(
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
        AdaptiveProfileKey::new(endpoint, AdaptiveWorkload::ShapedFile),
        registry,
        config,
    ))
}

fn single_file_needs_aimd(built: &ShapedFileDag) -> bool {
    built.dag.nodes().iter().any(|node| {
        node.resources.chunk_slots > 0
            || node.resources.http_slots > 0
            || node.resources.api_slots > 0
    })
}

fn single_file_budget(built: &ShapedFileDag) -> TransferBudget {
    // Per-manager buffer budget (env / MemAvailable / fallback). Not process-global.
    let mut budget = TransferBudget::from_file_slots(1).with_resolved_buffer_budget();
    if built.direction == TransferDirection::Upload && built.profile.upload_parts > 1 {
        let chunk_slots = built
            .profile
            .max_chunk_slots
            .max(1)
            .min(built.profile.upload_parts as u16);
        budget.chunk_slots = chunk_slots;
        // Disk-read slots must cover concurrent parts that each hold a lease.
        budget.disk_read_slots = budget.disk_read_slots.max(chunk_slots);
        // Directional: multipart upload never needs disk-write permits.
        budget.disk_write_slots = 1;
    } else if built.direction == TransferDirection::Upload {
        budget.disk_write_slots = 1;
    } else {
        // Download path: no disk-read contention for the payload.
        budget.disk_read_slots = 1;
    }
    budget
}

/// Abort the provider session a multipart upload opened. `true` when the
/// provider confirmed the abort, or when no session had been opened yet.
async fn abort_open_session(state: Option<&MultipartFileState>, provider: &SharedProvider) -> bool {
    let Some(state) = state else {
        return false;
    };
    let Some(handle) = state.take_for_abort().await else {
        return true;
    };
    let mut guard = provider.lock().await;
    match guard.as_mut() {
        Some(p) => p.abort_multipart_upload(handle).await.is_ok(),
        None => false,
    }
}

/// The error a single-file transfer ends with when its cancel token is raised
/// before the transfer finished.
pub fn transfer_cancelled_error() -> ProviderError {
    ProviderError::TransferFailed("Transfer cancelled by user".to_string())
}

/// Where the router sends one plain single-file transfer on `provider`: the
/// shaped DAG or the provider's own `upload` / `download`.
///
/// The hint is the provider's own `router_hint()` (which inspects its config
/// URL), so a profile-based connection gets the right classification even
/// without a URL from the caller. `server_url` survives as a fallback for a
/// provider built without a URL in its config: when the provider says vanilla
/// WebDAV and the caller has a URL with extra signal (a CLI `--profile` lookup
/// that populated it), the URL-allowlist branches get their chance to catch
/// Tab.digital / Koofr / FeliCloud.
pub fn pick_single_file_route(
    provider: &dyn StorageProvider,
    direction: TransferDirection,
    local_path: &str,
    user_override: crate::transfer_router::Override,
    server_url: Option<&str>,
) -> crate::transfer_router::Decision {
    use crate::transfer_router::{hints, Operation, ProviderHint, RouteContext, Router};
    let hint = {
        let provider_hint = provider.router_hint();
        if matches!(provider_hint, ProviderHint::WebDavVanilla) {
            hints::from_provider_type(provider.provider_type(), server_url, None)
        } else {
            provider_hint
        }
    };
    // For Upload the local size is exact. For Download the current hint table
    // has no size-conditional rule, so the placeholder cannot affect the
    // decision and avoids an extra remote stat round-trip.
    let route_size: u64 = match direction {
        TransferDirection::Upload => std::fs::metadata(local_path).map(|m| m.len()).unwrap_or(0),
        TransferDirection::Download => u64::MAX,
    };
    let op = match direction {
        TransferDirection::Upload => Operation::Upload,
        TransferDirection::Download => Operation::Download,
    };
    let ctx = RouteContext::new(hint, op, route_size).with_override(user_override);
    Router::new().pick(ctx)
}

/// Run one plain single-file transfer on the engine `decision` names, and hand
/// the provider back with the result.
///
/// The legacy engine calls the provider directly, without the DAG node graph,
/// for the cases the router flagged as regressing under the shaped engine. The
/// DAG engine shapes the graph from the provider's capabilities and the local
/// size (single `UploadFile` or a multipart fan-out). A raised `cancel` ends
/// either one: the legacy transfer with [`transfer_cancelled_error`], the DAG
/// through its transfer node, which closes itself, guards included, before
/// the graph returns. `on_failure` says what a failed multipart upload leaves
/// behind (see [`MultipartFailure`]).
#[allow(clippy::too_many_arguments)]
pub async fn run_single_file_on_route(
    provider: Box<dyn StorageProvider>,
    decision: &crate::transfer_router::Decision,
    direction: TransferDirection,
    remote_path: &str,
    local_path: &str,
    progress_cb: Option<ProgressCallback>,
    cancel: Option<CancellationToken>,
    on_failure: MultipartFailure,
) -> (Box<dyn StorageProvider>, Result<(), ProviderError>) {
    if decision.engine == crate::transfer_router::Engine::Legacy {
        let mut provider = provider;
        let transfer = async {
            match direction {
                TransferDirection::Upload => {
                    provider.upload(local_path, remote_path, progress_cb).await
                }
                TransferDirection::Download => {
                    provider
                        .download_checked(remote_path, local_path, None, progress_cb)
                        .await
                }
            }
        };
        let result = match cancel {
            Some(token) => tokio::select! {
                biased;
                out = transfer => out,
                () = token.cancelled() => Err(transfer_cancelled_error()),
            },
            None => transfer.await,
        };
        return (provider, result);
    }

    // Capabilities and the local size are resolved before the provider moves
    // into the shared Arc: the shaped-graph builder needs both to decide
    // between the single-`UploadFile` shape and a multipart fan-out on the
    // upload direction. A download still resolves caps so `rate_limited_api`
    // and `resume_download` reach the builder; its file size has no shaping
    // effect today.
    let caps = provider.transfer_capabilities();
    let file_size: u64 = match direction {
        TransferDirection::Upload => std::fs::metadata(local_path).map(|m| m.len()).unwrap_or(0),
        TransferDirection::Download => 0,
    };
    let arc = Arc::new(Mutex::new(Some(provider)));
    let built = TransferDagBuilder::shaped_file(direction, &caps, file_size);
    let report = Arc::new(AtomicU64::new(0));
    let observer: Arc<dyn DagObserver> = Arc::new(crate::transfer_dag::NoopDagObserver);
    let result = execute_single_file_dag_with(
        &built,
        Arc::clone(&arc),
        remote_path.to_string(),
        local_path.to_string(),
        None,
        progress_cb,
        observer,
        report,
        file_size,
        cancel,
        // The real per-user checkpoint store, also when the run will not resume
        // (`on_failure` then removes the record it opened).
        None,
        on_failure,
    )
    .await;
    let provider = arc
        .lock()
        .await
        .take()
        .expect("provider is returned by the single-file DAG");
    (provider, result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{MultipartHandle, ProviderType, RemoteEntry, UploadedPart};
    use crate::transfer_dag::observer::CollectingDagObserver;
    use crate::transfer_dag::{Capability, TransferCapabilities, TransferDagBuilder};

    /// The durable-checkpoint store every test in this module passes to
    /// [`execute_single_file_dag`], rooted in that test's own temp directory.
    ///
    /// Never pass `None` from a test. `None` means the real per-user store
    /// under the AeroFTP data root, and the multipart path does not merely
    /// write there: it scavenges orphan records past the TTL whose endpoint
    /// matches, and aborts the matching provider session. A test that reached
    /// it therefore inherited every previous run's leftovers, on this machine
    /// only, so its result depended on the developer's history rather than on
    /// the code. That is how
    /// `cancel_token_keeps_durable_multipart_session_for_resume` came to fail
    /// on 2026-07-28 against four `slow-mock` records written seven days
    /// earlier, which crossed the TTL that morning; CI never saw it, because a
    /// fresh runner has no history. See
    /// `scavenger_only_aborts_stale_records_from_the_injected_store` for the
    /// behaviour this isolation makes testable on purpose.
    fn test_checkpoint_store(
        dir: &std::path::Path,
    ) -> Option<crate::transfer_dag::TransferCheckpointStore> {
        Some(
            crate::transfer_dag::TransferCheckpointStore::new(dir.join("checkpoints"))
                .expect("per-test checkpoint store"),
        )
    }

    // DAG-P2-06 (wire-level): the shaped single-file construction point binds
    // learned tuning to its endpoint under the ShapedFile workload key, which is
    // distinct from the whole-file and segmented-range keys.
    #[test]
    fn a_closed_session_drops_its_checkpoint_on_the_first_failure() {
        use crate::providers::{applied_unconfirmed, ProviderError, MULTIPART_RESTART_UPLOAD_HINT};
        let closed = ProviderError::TransferFailed(format!(
            "the session was cancelled; {MULTIPART_RESTART_UPLOAD_HINT}"
        ));
        assert!(drop_multipart_checkpoint(false, Some(&closed)));
        let plain = ProviderError::TransferFailed("the chunk failed".into());
        assert!(!drop_multipart_checkpoint(false, Some(&plain)));
        let unconfirmed = applied_unconfirmed(
            "finish was answered 500, which does not say whether it was applied: list its versions again before trying again"
                .into(),
        );
        assert!(drop_multipart_checkpoint(false, Some(&unconfirmed)));
        let left_open = ProviderError::TransferFailed(
            "the session could not be cancelled and was left open".into(),
        );
        assert!(!drop_multipart_checkpoint(false, Some(&left_open)));
        assert!(drop_multipart_checkpoint(true, None));
        assert!(finish_should_stay_closed(&closed));
        assert!(finish_should_stay_closed(&ProviderError::Timeout));
        assert!(finish_should_stay_closed(&ProviderError::ConnectionLost(
            "reset".into()
        )));
        assert!(finish_should_stay_closed(&ProviderError::NetworkError(
            "down".into()
        )));
        assert!(!finish_should_stay_closed(&left_open));
        assert!(!finish_should_stay_closed(&plain));
    }

    /// A finish that may already have stored the file, and a finish the
    /// provider has already closed, must not come back as a resumed session.
    /// The next run opens a new one and uploads the part again. A plain part
    /// failure still resumes; that case is
    /// `resumed_multipart_upload_attests_only_reuploaded_parts_on_the_wire`.
    #[tokio::test]
    async fn an_unconfirmed_or_closed_finish_is_not_resumed() {
        async fn run(error: ProviderError) {
            let dir = tempfile::tempdir().expect("tempdir");
            let local = dir.path().join("source.bin");
            std::fs::write(&local, b"0123456789abcdefghij").expect("write source");
            let begins = Arc::new(AtomicU64::new(0));
            let parts = Arc::new(AtomicU64::new(0));
            let aborted = Arc::new(StdMutex::new(false));
            let completed = Arc::new(StdMutex::new(false));
            let mock = SlowMockProvider::new(
                Arc::new(StdMutex::new(false)),
                Arc::new(StdMutex::new(false)),
            )
            .with_multipart_state(
                Arc::clone(&completed),
                Arc::clone(&aborted),
                Arc::clone(&parts),
            )
            .counting_begins(Arc::clone(&begins))
            .fail_next_complete(error);
            let arc: SharedProvider = Arc::new(Mutex::new(Some(
                Box::new(mock) as Box<dyn crate::providers::StorageProvider>
            )));
            let caps = TransferCapabilities {
                multipart_upload: Capability::Supported,
                preferred_chunk_size: Some(10),
                multipart_threshold: 0,
                max_chunk_slots: Some(1),
                ..TransferCapabilities::default()
            };
            let built = TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 20);
            assert!(
                built.profile.upload_parts > 1,
                "one part never opens a session"
            );
            let first = execute_single_file_dag(
                &built,
                Arc::clone(&arc),
                "/remote.bin".to_string(),
                local.to_string_lossy().to_string(),
                None,
                None,
                Arc::new(crate::transfer_dag::NoopDagObserver) as Arc<dyn DagObserver>,
                Arc::new(AtomicU64::new(20)),
                20,
                Some(CancellationToken::new()),
                test_checkpoint_store(dir.path()),
            )
            .await;
            assert!(first.is_err(), "the scripted finish must fail");
            assert!(!*aborted.lock().unwrap(), "the session must not be aborted");
            let second = execute_single_file_dag(
                &built,
                arc,
                "/remote.bin".to_string(),
                local.to_string_lossy().to_string(),
                None,
                None,
                Arc::new(crate::transfer_dag::NoopDagObserver) as Arc<dyn DagObserver>,
                Arc::new(AtomicU64::new(20)),
                20,
                Some(CancellationToken::new()),
                test_checkpoint_store(dir.path()),
            )
            .await;
            assert!(
                second.is_ok(),
                "the next run starts a new session: {second:?}"
            );
            assert_eq!(
                begins.load(Ordering::SeqCst),
                2,
                "the old handle was restored"
            );
            assert_eq!(
                parts.load(Ordering::SeqCst),
                built.profile.upload_parts as u64 * 2,
                "the old receipts were reused"
            );
            assert!(!*aborted.lock().unwrap());
        }

        run(crate::providers::applied_unconfirmed(
            "finish was answered 500, which does not say whether it was applied: list its versions again before trying again"
                .into(),
        ))
        .await;
        run(ProviderError::TransferFailed(format!(
            "the session was cancelled; {}",
            crate::providers::MULTIPART_RESTART_UPLOAD_HINT
        )))
        .await;
    }

    /// Abort mode still must not cancel a finish that may already be stored.
    #[tokio::test]
    async fn an_unconfirmed_finish_is_not_aborted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("source.bin");
        std::fs::write(&local, b"0123456789abcdefghij").expect("write source");
        let begins = Arc::new(AtomicU64::new(0));
        let aborted = Arc::new(StdMutex::new(false));
        let mock = SlowMockProvider::new(
            Arc::new(StdMutex::new(false)),
            Arc::new(StdMutex::new(false)),
        )
        .with_multipart_state(
            Arc::new(StdMutex::new(false)),
            Arc::clone(&aborted),
            Arc::new(AtomicU64::new(0)),
        )
        .counting_begins(Arc::clone(&begins))
        .fail_next_complete(crate::providers::applied_unconfirmed(
            "finish was answered 500, which does not say whether it was applied: list its versions again before trying again"
                .into(),
        ));
        let arc: SharedProvider = Arc::new(Mutex::new(Some(
            Box::new(mock) as Box<dyn crate::providers::StorageProvider>
        )));
        let caps = TransferCapabilities {
            multipart_upload: Capability::Supported,
            preferred_chunk_size: Some(10),
            multipart_threshold: 0,
            max_chunk_slots: Some(1),
            ..TransferCapabilities::default()
        };
        let built = TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 20);
        let first = execute_single_file_dag_with(
            &built,
            Arc::clone(&arc),
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            Arc::new(crate::transfer_dag::NoopDagObserver) as Arc<dyn DagObserver>,
            Arc::new(AtomicU64::new(20)),
            20,
            Some(CancellationToken::new()),
            test_checkpoint_store(dir.path()),
            MultipartFailure::Abort,
        )
        .await;
        assert!(first.is_err(), "the scripted finish must fail");
        assert!(
            crate::providers::was_applied(&first.unwrap_err()),
            "the unconfirmed finish must keep its marker"
        );
        assert!(
            !*aborted.lock().unwrap(),
            "abort mode must not cancel an unconfirmed finish"
        );
        let second = execute_single_file_dag_with(
            &built,
            arc,
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            Arc::new(crate::transfer_dag::NoopDagObserver) as Arc<dyn DagObserver>,
            Arc::new(AtomicU64::new(20)),
            20,
            Some(CancellationToken::new()),
            test_checkpoint_store(dir.path()),
            MultipartFailure::Abort,
        )
        .await;
        assert!(
            second.is_ok(),
            "the next run starts a new session: {second:?}"
        );
        assert_eq!(
            begins.load(Ordering::SeqCst),
            2,
            "the old handle was restored"
        );
        assert!(!*aborted.lock().unwrap());
    }

    /// The same Stop when the provider uploads the file whole and splits it
    /// itself. A Stop while the file is still prepared, as an overlay does, is
    /// a plain cancel, whatever the upload before it left behind.
    #[tokio::test]
    async fn a_stop_while_a_whole_upload_ends_is_unconfirmed() {
        for finishing in [true, false] {
            let dir = tempfile::tempdir().expect("tempdir");
            let local = dir.path().join("source.bin");
            std::fs::write(&local, b"0123456789").expect("write source");
            let token = CancellationToken::new();
            let mut mock = SlowMockProvider::new(
                Arc::new(StdMutex::new(false)),
                Arc::new(StdMutex::new(false)),
            );
            mock.cancel_during_upload = Some((token.clone(), finishing));
            mock.finish_in_flight = true;
            let built = TransferDagBuilder::shaped_file(
                TransferDirection::Upload,
                &TransferCapabilities::default(),
                10,
            );
            let stopped = execute_single_file_dag(
                &built,
                Arc::new(Mutex::new(Some(
                    Box::new(mock) as Box<dyn crate::providers::StorageProvider>
                ))),
                "/remote.bin".to_string(),
                local.to_string_lossy().to_string(),
                None,
                None,
                Arc::new(crate::transfer_dag::NoopDagObserver) as Arc<dyn DagObserver>,
                Arc::new(AtomicU64::new(10)),
                10,
                Some(token),
                test_checkpoint_store(dir.path()),
            )
            .await
            .expect_err("stopped");
            assert_eq!(
                crate::providers::was_applied(&stopped),
                finishing,
                "stopped while finishing: {finishing}: {stopped}"
            );
        }
    }

    /// The mark of a sent finish is one for the whole connection. An upload
    /// stopped before its own finish is a plain cancel, also when the next
    /// upload has raised the mark before the stop is reported.
    #[tokio::test]
    async fn a_stopped_upload_does_not_report_the_finish_of_the_next_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("source.bin");
        std::fs::write(&local, b"0123456789").expect("write source");
        let token = CancellationToken::new();
        let uploading = Arc::new(tokio::sync::Notify::new());
        let queued = Arc::new(tokio::sync::Notify::new());
        let mut mock = SlowMockProvider::new(
            Arc::new(StdMutex::new(false)),
            Arc::new(StdMutex::new(false)),
        );
        mock.cancel_during_upload = Some((token.clone(), false));
        mock.cancel_once_queued = Some((Arc::clone(&uploading), Arc::clone(&queued)));
        let shared: SharedProvider = Arc::new(Mutex::new(Some(
            Box::new(mock) as Box<dyn crate::providers::StorageProvider>
        )));
        let next = tokio::spawn({
            let shared = Arc::clone(&shared);
            async move {
                uploading.notified().await;
                let turn = shared.lock();
                tokio::pin!(turn);
                assert!(futures_util::poll!(turn.as_mut()).is_pending());
                queued.notify_one();
                let mut marked = SlowMockProvider::new(
                    Arc::new(StdMutex::new(false)),
                    Arc::new(StdMutex::new(false)),
                );
                marked.finish_in_flight = true;
                *turn.await = Some(Box::new(marked) as Box<dyn crate::providers::StorageProvider>);
            }
        });
        let built = TransferDagBuilder::shaped_file(
            TransferDirection::Upload,
            &TransferCapabilities::default(),
            10,
        );
        let stopped = execute_single_file_dag(
            &built,
            Arc::clone(&shared),
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            Arc::new(crate::transfer_dag::NoopDagObserver) as Arc<dyn DagObserver>,
            Arc::new(AtomicU64::new(10)),
            10,
            Some(token),
            test_checkpoint_store(dir.path()),
        )
        .await
        .expect_err("stopped");
        next.await.expect("the next upload");
        assert!(
            shared
                .lock()
                .await
                .as_ref()
                .is_some_and(|p| p.finish_was_in_flight()),
            "the next upload raised the mark"
        );
        assert!(!crate::providers::was_applied(&stopped), "{stopped}");
    }

    /// Stop after finish has started must not cancel the session and must not
    /// send finish again on the same handle.
    #[tokio::test]
    async fn a_stop_during_finish_does_not_resume_or_cancel_the_session() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("source.bin");
        std::fs::write(&local, b"0123456789abcdefghij").expect("write source");
        let begins = Arc::new(AtomicU64::new(0));
        let parts = Arc::new(AtomicU64::new(0));
        let aborted = Arc::new(StdMutex::new(false));
        let token = CancellationToken::new();
        let mock = SlowMockProvider::new(
            Arc::new(StdMutex::new(false)),
            Arc::new(StdMutex::new(false)),
        )
        .with_multipart_state(
            Arc::new(StdMutex::new(false)),
            Arc::clone(&aborted),
            Arc::clone(&parts),
        )
        .counting_begins(Arc::clone(&begins))
        .cancelling_during_complete(token.clone());
        let arc: SharedProvider = Arc::new(Mutex::new(Some(
            Box::new(mock) as Box<dyn crate::providers::StorageProvider>
        )));
        let caps = TransferCapabilities {
            multipart_upload: Capability::Supported,
            preferred_chunk_size: Some(10),
            multipart_threshold: 0,
            max_chunk_slots: Some(1),
            ..TransferCapabilities::default()
        };
        let built = TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 20);
        assert!(
            built.profile.upload_parts > 1,
            "one part never opens a session"
        );
        let first = execute_single_file_dag(
            &built,
            Arc::clone(&arc),
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            Arc::new(crate::transfer_dag::NoopDagObserver) as Arc<dyn DagObserver>,
            Arc::new(AtomicU64::new(20)),
            20,
            Some(token),
            test_checkpoint_store(dir.path()),
        )
        .await;
        let first = first.expect_err("stop during finish must fail");
        assert!(
            crate::providers::was_applied(&first),
            "stop during finish is unconfirmed, not a plain cancel: {first}"
        );
        assert!(
            !*aborted.lock().unwrap(),
            "the session must not be cancelled"
        );
        let second = execute_single_file_dag(
            &built,
            arc,
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            Arc::new(crate::transfer_dag::NoopDagObserver) as Arc<dyn DagObserver>,
            Arc::new(AtomicU64::new(20)),
            20,
            Some(CancellationToken::new()),
            test_checkpoint_store(dir.path()),
        )
        .await;
        assert!(
            second.is_ok(),
            "the next run starts a new session: {second:?}"
        );
        assert_eq!(
            begins.load(Ordering::SeqCst),
            2,
            "finish was sent again on the old handle"
        );
        assert_eq!(
            parts.load(Ordering::SeqCst),
            built.profile.upload_parts as u64 * 2,
            "the old receipts were reused"
        );
        assert!(!*aborted.lock().unwrap());
    }

    /// Another store's finish must not run this run's hook. A global slot
    /// let a parallel commit signal the waiter and block on its release.
    #[test]
    fn a_finish_probe_only_runs_for_its_store() {
        let own = tempfile::tempdir().expect("tempdir");
        let other = tempfile::tempdir().expect("tempdir");
        let hits = Arc::new(AtomicU64::new(0));
        let hits_hook = Arc::clone(&hits);
        super::FINISH_LOCK_PROBES
            .lock()
            .expect("probe poisoned")
            .insert(
                own.path().to_path_buf(),
                Box::new(move || {
                    hits_hook.fetch_add(1, Ordering::SeqCst);
                }),
            );
        super::finish_lock_probe(other.path());
        assert_eq!(hits.load(Ordering::SeqCst), 0, "another store ran the hook");
        super::finish_lock_probe(own.path());
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "this store did not run its hook"
        );
        assert!(!super::FINISH_LOCK_PROBES
            .lock()
            .expect("probe poisoned")
            .contains_key(own.path()));
    }

    /// A Stop that lands after finish has reached the provider mutex, and
    /// before that mutex is taken, has not sent finish. The receipts stay,
    /// and the next run completes the same session.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stop_while_finish_waits_for_the_provider_keeps_the_session() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("source.bin");
        std::fs::write(&local, b"0123456789abcdefghij").expect("write source");
        let begins = Arc::new(AtomicU64::new(0));
        let completes = Arc::new(AtomicU64::new(0));
        let parts = Arc::new(AtomicU64::new(0));
        let aborted = Arc::new(StdMutex::new(false));
        let token = CancellationToken::new();
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let probe_dir = dir.path().join("checkpoints");
        super::FINISH_LOCK_PROBES
            .lock()
            .expect("probe poisoned")
            .insert(
                probe_dir.clone(),
                Box::new(move || {
                    let _ = started_tx.send(());
                    let _ = release_rx.recv();
                }),
            );
        struct ClearProbe(std::path::PathBuf);
        impl Drop for ClearProbe {
            fn drop(&mut self) {
                super::FINISH_LOCK_PROBES
                    .lock()
                    .expect("probe poisoned")
                    .remove(&self.0);
            }
        }
        let _clear = ClearProbe(probe_dir);
        let mock = SlowMockProvider::new(
            Arc::new(StdMutex::new(false)),
            Arc::new(StdMutex::new(false)),
        )
        .with_multipart_state(
            Arc::new(StdMutex::new(false)),
            Arc::clone(&aborted),
            Arc::clone(&parts),
        )
        .counting_begins(Arc::clone(&begins))
        .counting_completes(Arc::clone(&completes));
        let arc: SharedProvider = Arc::new(Mutex::new(Some(
            Box::new(mock) as Box<dyn crate::providers::StorageProvider>
        )));
        let caps = TransferCapabilities {
            multipart_upload: Capability::Supported,
            preferred_chunk_size: Some(10),
            multipart_threshold: 0,
            max_chunk_slots: Some(1),
            ..TransferCapabilities::default()
        };
        let built = TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 20);
        assert!(
            built.profile.upload_parts > 1,
            "one part never opens a session"
        );
        let uploaded = built.profile.upload_parts as u64;
        let local_path = local.to_string_lossy().to_string();
        let store = test_checkpoint_store(dir.path());
        let arc_run = Arc::clone(&arc);
        let token_run = token.clone();
        let run = tokio::spawn(async move {
            execute_single_file_dag(
                &built,
                arc_run,
                "/remote.bin".to_string(),
                local_path,
                None,
                None,
                Arc::new(crate::transfer_dag::NoopDagObserver) as Arc<dyn DagObserver>,
                Arc::new(AtomicU64::new(20)),
                20,
                Some(token_run),
                store,
            )
            .await
        });
        started_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("finish must reach the provider mutex");
        token.cancel();
        release_tx.send(()).expect("release the probe");
        let first = run
            .await
            .expect("the run task finishes")
            .expect_err("stop before finish is sent must fail");
        assert!(
            !crate::providers::was_applied(&first),
            "finish was not sent: {first}"
        );
        assert_eq!(completes.load(Ordering::SeqCst), 0, "finish was entered");
        assert!(
            !*aborted.lock().unwrap(),
            "the session must not be cancelled"
        );
        let second = execute_single_file_dag(
            &TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 20),
            arc,
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            Arc::new(crate::transfer_dag::NoopDagObserver) as Arc<dyn DagObserver>,
            Arc::new(AtomicU64::new(20)),
            20,
            Some(CancellationToken::new()),
            test_checkpoint_store(dir.path()),
        )
        .await;
        assert!(second.is_ok(), "the same session finishes: {second:?}");
        assert_eq!(begins.load(Ordering::SeqCst), 1, "a new session was opened");
        assert_eq!(completes.load(Ordering::SeqCst), 1);
        assert_eq!(
            parts.load(Ordering::SeqCst),
            uploaded,
            "the receipts were uploaded again"
        );
        assert!(!*aborted.lock().unwrap());
    }

    /// A closed session whose checkpoint cannot be deleted must not come back
    /// on the old handle. The journal is locked inside finish, so both the
    /// clear and the delete fail and the start marker stays set.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_closed_session_stays_closed_when_the_checkpoint_cannot_be_removed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let checkpoints = dir.path().join("checkpoints");
        struct RestoreMode(std::path::PathBuf);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = std::fs::metadata(&self.0) {
                    let mut perms = meta.permissions();
                    perms.set_mode(0o755);
                    let _ = std::fs::set_permissions(&self.0, perms);
                }
            }
        }
        let _restore = RestoreMode(checkpoints.clone());
        let local = dir.path().join("source.bin");
        std::fs::write(&local, b"0123456789abcdefghij").expect("write source");
        let begins = Arc::new(AtomicU64::new(0));
        let aborted = Arc::new(StdMutex::new(false));
        let lock_dir = checkpoints.clone();
        let mock = SlowMockProvider::new(
            Arc::new(StdMutex::new(false)),
            Arc::new(StdMutex::new(false)),
        )
        .with_multipart_state(
            Arc::new(StdMutex::new(false)),
            Arc::clone(&aborted),
            Arc::new(AtomicU64::new(0)),
        )
        .counting_begins(Arc::clone(&begins))
        .fail_next_complete(ProviderError::TransferFailed(format!(
            "the session was cancelled; {}",
            crate::providers::MULTIPART_RESTART_UPLOAD_HINT
        )))
        .before_complete(Box::new(move || {
            let mut perms = std::fs::metadata(&lock_dir)
                .expect("checkpoint dir")
                .permissions();
            perms.set_mode(0o555);
            std::fs::set_permissions(&lock_dir, perms).expect("lock journal");
        }));
        let arc: SharedProvider = Arc::new(Mutex::new(Some(
            Box::new(mock) as Box<dyn crate::providers::StorageProvider>
        )));
        let caps = TransferCapabilities {
            multipart_upload: Capability::Supported,
            preferred_chunk_size: Some(10),
            multipart_threshold: 0,
            max_chunk_slots: Some(1),
            ..TransferCapabilities::default()
        };
        let built = TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 20);
        let first = execute_single_file_dag(
            &built,
            Arc::clone(&arc),
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            Arc::new(crate::transfer_dag::NoopDagObserver) as Arc<dyn DagObserver>,
            Arc::new(AtomicU64::new(20)),
            20,
            Some(CancellationToken::new()),
            test_checkpoint_store(dir.path()),
        )
        .await;
        let first = first.expect_err("the closed finish must fail");
        let first_text = first.to_string();
        assert!(
            first_text.contains(crate::providers::MULTIPART_RESTART_UPLOAD_HINT),
            "a closed handle keeps its restart hint: {first_text}"
        );
        assert!(
            !first_text.contains(crate::providers::APPLIED_UNCONFIRMED),
            "a closed handle is not an unconfirmed finish: {first_text}"
        );
        assert!(
            !*aborted.lock().unwrap(),
            "the session must not be cancelled"
        );
        // The first finish locked the journal. The next run must be able to
        // write its own record; only the old one was unremovable.
        if let Ok(meta) = std::fs::metadata(&checkpoints) {
            let mut perms = meta.permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&checkpoints, perms).expect("unlock journal");
        }
        let second = execute_single_file_dag(
            &built,
            arc,
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            Arc::new(crate::transfer_dag::NoopDagObserver) as Arc<dyn DagObserver>,
            Arc::new(AtomicU64::new(20)),
            20,
            Some(CancellationToken::new()),
            test_checkpoint_store(dir.path()),
        )
        .await;
        assert!(
            second.is_ok(),
            "the next run starts a new session: {second:?}"
        );
        assert_eq!(
            begins.load(Ordering::SeqCst),
            2,
            "the closed handle was restored"
        );
    }

    #[test]
    fn single_file_aimd_controller_records_under_the_shaped_file_key() {
        use crate::transfer_dag::{
            AdaptiveClass, AdaptiveProfileConfig, AdaptiveProfileKey, AdaptiveProfileRegistry,
            AdaptiveWorkload, EndpointIdentity, TransferBudget,
        };
        let registry = Arc::new(AdaptiveProfileRegistry::new(
            AdaptiveProfileConfig::default(),
        ));
        let endpoint = EndpointIdentity::new("s3", "wire-test-host", "wire-acct");
        let budget = TransferBudget {
            chunk_slots: 8,
            http_slots: 8,
            ..TransferBudget::from_file_slots(1)
        };
        let ctrl = single_file_aimd_controller(
            &budget,
            Some(ProviderType::S3),
            endpoint.clone(),
            registry.clone(),
            AimdConfig::default(),
        );
        assert_eq!(
            ctrl.profile_key().map(|k| k.workload),
            Some(AdaptiveWorkload::ShapedFile)
        );
        ctrl.on_congestion(AdaptiveClass::Chunk);
        let snapshot = registry.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(
            snapshot[0].key,
            AdaptiveProfileKey::new(endpoint, AdaptiveWorkload::ShapedFile)
        );
        assert_eq!(snapshot[0].chunk, Some(4));
    }

    #[derive(Default)]
    struct CopyMockState {
        server_copy_calls: AtomicU64,
        download_calls: AtomicU64,
        upload_calls: AtomicU64,
        mkdir_calls: AtomicU64,
        files: StdMutex<HashMap<String, Vec<u8>>>,
        dirs: StdMutex<std::collections::BTreeSet<String>>,
        stat_denied: StdMutex<Option<String>>,
        list_denied: StdMutex<Option<String>>,
        listed: StdMutex<Vec<String>>,
        server_copy_args: StdMutex<Vec<(String, String)>>,
        /// An endpoint of the test's own, so a test that fills its job slots
        /// never blocks the other tests' mocks.
        endpoint_host: StdMutex<Option<String>>,
        extra_entries: StdMutex<HashMap<String, Vec<RemoteEntry>>>,
        /// Steps run where a wait of the provider could not see the Stop.
        blind_steps: StdMutex<Vec<&'static str>>,
        /// Answer the copy with a job, which counts as a step too.
        copies_as_job: std::sync::atomic::AtomicBool,
        /// Sources the server refuses to copy, every time.
        refused_copies: StdMutex<Vec<String>>,
        /// A file another writer creates once the copy has made a folder.
        appears_on_mkdir: StdMutex<Option<(String, Vec<u8>)>>,
        /// The staged files uploaded, and whether another user could read them.
        #[cfg(unix)]
        staged: StdMutex<Vec<(String, bool)>>,
    }

    impl CopyMockState {
        fn step(&self, name: &'static str) {
            if !crate::providers::copy_stop::in_copy() {
                self.blind_steps.lock().unwrap().push(name);
            }
        }
    }

    struct MockCopyJob(Arc<CopyMockState>);

    #[async_trait::async_trait]
    impl ServerCopyJob for MockCopyJob {
        async fn wait(self: Box<Self>, _: &dyn ServerCopyObserver) -> Result<(), ProviderError> {
            self.0.step("job");
            Ok(())
        }
    }

    struct DagCopyMockProvider {
        supports_copy: bool,
        server_copy_error: StdMutex<Option<ProviderError>>,
        reported_size: u64,
        state: Arc<CopyMockState>,
    }

    impl DagCopyMockProvider {
        fn new(
            supports_copy: bool,
            server_copy_error: Option<ProviderError>,
            reported_size: u64,
        ) -> (Self, Arc<CopyMockState>) {
            let state = Arc::new(CopyMockState::default());
            state
                .files
                .lock()
                .expect("copy mock files poisoned")
                .insert("/src.bin".to_string(), b"hello aeroftp".to_vec());
            (
                Self {
                    supports_copy,
                    server_copy_error: StdMutex::new(server_copy_error),
                    reported_size,
                    state: Arc::clone(&state),
                },
                state,
            )
        }
    }

    #[async_trait::async_trait]
    impl StorageProvider for DagCopyMockProvider {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }

        fn provider_type(&self) -> ProviderType {
            ProviderType::S3
        }

        fn display_name(&self) -> String {
            "dag-copy-mock".to_string()
        }

        fn endpoint_identity(&self) -> crate::transfer_dag::EndpointIdentity {
            let host = self
                .state
                .endpoint_host
                .lock()
                .expect("copy mock endpoint poisoned")
                .clone()
                .unwrap_or_else(|| self.display_name());
            crate::transfer_dag::EndpointIdentity::new("s3", host, "")
        }

        async fn connect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }

        async fn disconnect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }

        fn is_connected(&self) -> bool {
            true
        }

        async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
            self.state.step("list");
            self.state
                .listed
                .lock()
                .expect("copy mock listed poisoned")
                .push(path.to_string());
            if let Some(denied) = self
                .state
                .list_denied
                .lock()
                .expect("copy mock list_denied poisoned")
                .clone()
            {
                if denied == path {
                    return Err(ProviderError::PermissionDenied(path.to_string()));
                }
            }
            let prefix = format!("{path}/");
            let mut entries = Vec::new();
            for dir in self
                .state
                .dirs
                .lock()
                .expect("copy mock dirs poisoned")
                .iter()
            {
                if let Some(rest) = dir.strip_prefix(&prefix) {
                    if !rest.is_empty() && !rest.contains('/') {
                        entries.push(entry(dir, true, 0));
                    }
                }
            }
            let files = self.state.files.lock().expect("copy mock files poisoned");
            for (file, data) in files.iter() {
                if let Some(rest) = file.strip_prefix(&prefix) {
                    if !rest.is_empty() && !rest.contains('/') {
                        entries.push(entry(file, false, data.len() as u64));
                    }
                }
            }
            if let Some(extra) = self
                .state
                .extra_entries
                .lock()
                .expect("copy mock extra_entries poisoned")
                .get(path)
            {
                entries.extend(extra.clone());
            }
            Ok(entries)
        }

        async fn pwd(&mut self) -> Result<String, ProviderError> {
            Ok("/".to_string())
        }

        async fn cd(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }

        async fn cd_up(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }

        async fn download(
            &mut self,
            remote_path: &str,
            local_path: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            self.state.step("download");
            self.state.download_calls.fetch_add(1, Ordering::SeqCst);
            let data = self
                .state
                .files
                .lock()
                .expect("copy mock files poisoned")
                .get(remote_path)
                .cloned()
                .ok_or_else(|| ProviderError::NotFound(remote_path.to_string()))?;
            // As a real provider does: a temporary beside it, then a rename.
            crate::providers::atomic_write::write_whole(local_path, &data)
                .await
                .map_err(ProviderError::IoError)
        }

        async fn download_to_bytes(&mut self, remote_path: &str) -> Result<Vec<u8>, ProviderError> {
            self.state
                .files
                .lock()
                .expect("copy mock files poisoned")
                .get(remote_path)
                .cloned()
                .ok_or_else(|| ProviderError::NotFound(remote_path.to_string()))
        }

        async fn upload(
            &mut self,
            local_path: &str,
            remote_path: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            self.state.step("upload");
            self.state.upload_calls.fetch_add(1, Ordering::SeqCst);
            #[cfg(unix)]
            self.state.staged.lock().unwrap().push((
                local_path.to_string(),
                crate::util::scratch::others_can_read(std::path::Path::new(local_path)),
            ));
            let data = std::fs::read(local_path).map_err(ProviderError::IoError)?;
            self.state
                .files
                .lock()
                .expect("copy mock files poisoned")
                .insert(remote_path.to_string(), data);
            Ok(())
        }

        async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
            self.state.step("mkdir");
            self.state.mkdir_calls.fetch_add(1, Ordering::SeqCst);
            self.state
                .dirs
                .lock()
                .expect("copy mock dirs poisoned")
                .insert(path.to_string());
            if let Some((file, data)) = self.state.appears_on_mkdir.lock().unwrap().take() {
                self.state.files.lock().unwrap().insert(file, data);
            }
            Ok(())
        }

        async fn delete(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }

        async fn rmdir(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }

        async fn rmdir_recursive(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }

        async fn rename(&mut self, _from: &str, _to: &str) -> Result<(), ProviderError> {
            Ok(())
        }

        async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
            self.state.step("stat");
            if let Some(denied) = self
                .state
                .stat_denied
                .lock()
                .expect("copy mock stat_denied poisoned")
                .clone()
            {
                if denied == path {
                    return Err(ProviderError::PermissionDenied(path.to_string()));
                }
            }
            if self
                .state
                .dirs
                .lock()
                .expect("copy mock dirs poisoned")
                .contains(path)
            {
                return Ok(entry(path, true, 0));
            }
            let files = self.state.files.lock().expect("copy mock files poisoned");
            if let Some(data) = files.get(path) {
                return Ok(entry(path, false, data.len() as u64));
            }
            Err(ProviderError::NotFound(path.to_string()))
        }

        async fn size(&mut self, _path: &str) -> Result<u64, ProviderError> {
            self.state.step("size");
            Ok(self.reported_size)
        }

        async fn exists(&mut self, _path: &str) -> Result<bool, ProviderError> {
            Ok(true)
        }

        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }

        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("dag-copy-mock".to_string())
        }

        fn supports_server_copy(&self) -> bool {
            self.supports_copy
        }

        async fn start_server_side_copy(
            &mut self,
            from: &str,
            to: &str,
            _: &dyn ServerCopyObserver,
        ) -> Result<Option<Box<dyn ServerCopyJob>>, ProviderError> {
            self.server_copy(from, to).await?;
            let job = self.state.copies_as_job.load(Ordering::SeqCst);
            Ok(job
                .then(|| Box::new(MockCopyJob(Arc::clone(&self.state))) as Box<dyn ServerCopyJob>))
        }

        async fn server_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
            self.state.step("server_copy");
            self.state.server_copy_calls.fetch_add(1, Ordering::SeqCst);
            self.state
                .server_copy_args
                .lock()
                .expect("copy mock server copy args poisoned")
                .push((from.to_string(), to.to_string()));
            if let Some(error) = self
                .server_copy_error
                .lock()
                .expect("copy mock error poisoned")
                .take()
            {
                return Err(error);
            }
            if self
                .state
                .refused_copies
                .lock()
                .unwrap()
                .iter()
                .any(|path| path == from)
            {
                return Err(ProviderError::NotSupported(from.to_string()));
            }
            let mut files = self.state.files.lock().expect("copy mock files poisoned");
            if let Some(data) = files.get(from).cloned() {
                files.insert(to.to_string(), data);
            }
            Ok(())
        }
    }

    fn copy_handle(provider: DagCopyMockProvider) -> CopyProviderHandle {
        CopyProviderHandle::optional(Arc::new(Mutex::new(Some(
            Box::new(provider) as Box<dyn StorageProvider>
        ))))
    }

    fn entry(path: &str, is_dir: bool, size: u64) -> RemoteEntry {
        let name = path.rsplit('/').next().unwrap_or_default().to_string();
        let mut entry = if is_dir {
            RemoteEntry::directory(name, path.to_string())
        } else {
            RemoteEntry::file(name, path.to_string(), size)
        };
        entry
            .metadata
            .insert("id".to_string(), format!("id-{path}"));
        entry
    }

    fn seed_tree(state: &CopyMockState) {
        {
            let mut dirs = state.dirs.lock().expect("copy mock dirs poisoned");
            dirs.insert("/src".to_string());
            dirs.insert("/src/sub".to_string());
        }
        let mut files = state.files.lock().expect("copy mock files poisoned");
        files.insert("/src/a.txt".to_string(), b"alpha".to_vec());
        files.insert("/src/sub/b.txt".to_string(), b"beta".to_vec());
    }

    #[tokio::test]
    async fn production_copy_dispatches_one_native_node_with_zero_local_payload() {
        let (provider, state) = DagCopyMockProvider::new(true, None, 13);
        let observer = Arc::new(CollectingDagObserver::default());
        let outcome = execute_copy_dag(
            copy_handle(provider),
            "/src.bin".to_string(),
            "/dst.bin".to_string(),
            Arc::clone(&observer) as Arc<dyn DagObserver>,
        )
        .await
        .expect("native copy DAG");

        assert_eq!(outcome.decision, CopyDecision::ServerSide);
        assert_eq!(outcome.metrics.logical_bytes, 13);
        assert_eq!(outcome.metrics.wire_bytes, 0);
        assert_eq!(outcome.metrics.local_payload_bytes, 0);
        assert_eq!(state.server_copy_calls.load(Ordering::SeqCst), 1);
        assert_eq!(state.download_calls.load(Ordering::SeqCst), 0);
        assert_eq!(state.upload_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            observer
                .started_nodes()
                .iter()
                .filter(|(_, kind)| *kind == TransferNodeKind::ServerSideCopy)
                .count(),
            1
        );
        assert_eq!(observer.metrics(), outcome.metrics);
    }

    /// The bytes of a copy pass through a file no other user can read, which
    /// goes with the copy.
    #[cfg(unix)]
    #[tokio::test]
    async fn no_other_user_can_read_the_file_a_copy_relay_stages() {
        let (provider, state) = DagCopyMockProvider::new(false, None, 13);
        execute_copy_dag(
            copy_handle(provider),
            "/src.bin".to_string(),
            "/dst.bin".to_string(),
            Arc::new(CollectingDagObserver::default()) as Arc<dyn DagObserver>,
        )
        .await
        .expect("relay copy");
        let staged = state.staged.lock().unwrap().clone();
        assert_eq!(staged.len(), 1);
        let (path, readable) = &staged[0];
        assert!(!readable, "another user could read {path}");
        assert!(!std::path::Path::new(path).exists(), "{path} was left");
    }

    #[tokio::test]
    async fn production_copy_without_capability_dispatches_download_then_upload() {
        let (provider, state) = DagCopyMockProvider::new(false, None, 13);
        let observer = Arc::new(CollectingDagObserver::default());
        let outcome = execute_copy_dag(
            copy_handle(provider),
            "/src.bin".to_string(),
            "/dst.bin".to_string(),
            Arc::clone(&observer) as Arc<dyn DagObserver>,
        )
        .await
        .expect("fallback copy DAG");

        assert_eq!(
            outcome.decision,
            CopyDecision::DownloadUpload {
                trigger: CopyFallbackTrigger::CapabilityUnavailable
            }
        );
        assert_eq!(outcome.metrics.logical_bytes, 13);
        assert_eq!(outcome.metrics.wire_bytes, 26);
        assert_eq!(outcome.metrics.local_payload_bytes, 13);
        assert_eq!(outcome.metrics.copy_fallbacks, 1);
        assert_eq!(state.server_copy_calls.load(Ordering::SeqCst), 0);
        assert_eq!(state.download_calls.load(Ordering::SeqCst), 1);
        assert_eq!(state.upload_calls.load(Ordering::SeqCst), 1);
        let transfer_kinds: Vec<TransferNodeKind> = observer
            .started_nodes()
            .into_iter()
            .map(|(_, kind)| kind)
            .filter(|kind| {
                matches!(
                    kind,
                    TransferNodeKind::ServerSideCopy
                        | TransferNodeKind::DownloadFile
                        | TransferNodeKind::UploadFile
                )
            })
            .collect();
        assert_eq!(
            transfer_kinds,
            vec![TransferNodeKind::DownloadFile, TransferNodeKind::UploadFile]
        );
    }

    #[tokio::test]
    async fn recoverable_native_rejection_is_observed_before_payload_fallback() {
        let (provider, state) = DagCopyMockProvider::new(
            true,
            Some(ProviderError::NotSupported("cross-bucket".to_string())),
            13,
        );
        let observer = Arc::new(CollectingDagObserver::default());
        let outcome = execute_copy_dag(
            copy_handle(provider),
            "/src.bin".to_string(),
            "/dst.bin".to_string(),
            Arc::clone(&observer) as Arc<dyn DagObserver>,
        )
        .await
        .expect("rejected native copy falls back");

        assert_eq!(
            outcome.decision,
            CopyDecision::DownloadUpload {
                trigger: CopyFallbackTrigger::ServerRejected {
                    kind: TransferErrorKind::RemoteIo
                }
            }
        );
        assert_eq!(outcome.metrics.logical_bytes, 13);
        assert_eq!(outcome.metrics.wire_bytes, 26);
        assert_eq!(outcome.metrics.local_payload_bytes, 13);
        assert_eq!(state.server_copy_calls.load(Ordering::SeqCst), 1);
        assert_eq!(state.download_calls.load(Ordering::SeqCst), 1);
        assert_eq!(state.upload_calls.load(Ordering::SeqCst), 1);
        let started = observer.started_nodes();
        let native_shape_len = TransferDagBuilder::shaped_copy(&TransferCapabilities {
            server_side_copy: Capability::Supported,
            ..TransferCapabilities::default()
        })
        .dag
        .nodes()
        .len();
        let initial_kinds: Vec<TransferNodeKind> = started
            .iter()
            .filter(|(id, _)| *id < native_shape_len)
            .map(|(_, kind)| *kind)
            .collect();
        assert_eq!(
            initial_kinds,
            vec![
                TransferNodeKind::DiscoverRemote,
                TransferNodeKind::AcquireResource,
                TransferNodeKind::ServerSideCopy
            ],
            "the rejected native graph must stop before its structural tail"
        );
        let server_id = started
            .iter()
            .find(|(_, kind)| *kind == TransferNodeKind::ServerSideCopy)
            .map(|(id, _)| *id)
            .expect("server copy node observed");
        assert!(observer
            .completed_nodes()
            .contains(&(server_id, ObservedOutcome::Fallback)));
        assert!(started
            .iter()
            .any(|(_, kind)| *kind == TransferNodeKind::DownloadFile));
        assert!(started
            .iter()
            .any(|(_, kind)| *kind == TransferNodeKind::UploadFile));
    }

    #[tokio::test]
    async fn permission_and_not_found_fail_at_file_node_without_fallback() {
        for expected in [
            ProviderError::PermissionDenied("403".to_string()),
            ProviderError::NotFound("/src.bin".to_string()),
        ] {
            let (provider, state) = DagCopyMockProvider::new(true, Some(expected), 13);
            let observer = Arc::new(CollectingDagObserver::default());
            let error = execute_copy_dag(
                copy_handle(provider),
                "/src.bin".to_string(),
                "/dst.bin".to_string(),
                Arc::clone(&observer) as Arc<dyn DagObserver>,
            )
            .await
            .expect_err("hard copy error");

            assert!(matches!(
                error,
                ProviderError::PermissionDenied(_) | ProviderError::NotFound(_)
            ));
            assert_eq!(state.server_copy_calls.load(Ordering::SeqCst), 1);
            assert_eq!(state.download_calls.load(Ordering::SeqCst), 0);
            assert_eq!(state.upload_calls.load(Ordering::SeqCst), 0);
            assert!(!observer.started_nodes().iter().any(|(_, kind)| matches!(
                kind,
                TransferNodeKind::DownloadFile | TransferNodeKind::UploadFile
            )));
            assert!(observer
                .completed_nodes()
                .iter()
                .any(|(_, outcome)| *outcome == ObservedOutcome::Failed));
        }
    }

    #[tokio::test]
    async fn object_larger_than_five_gib_stays_on_native_provider_copy() {
        let large_size = 5 * 1024 * 1024 * 1024 + 1;
        let (provider, state) = DagCopyMockProvider::new(true, None, large_size);
        let outcome = execute_copy_dag(
            copy_handle(provider),
            "/src.bin".to_string(),
            "/dst.bin".to_string(),
            Arc::new(crate::transfer_dag::NoopDagObserver),
        )
        .await
        .expect("large native copy");

        assert_eq!(outcome.decision, CopyDecision::ServerSide);
        assert_eq!(outcome.metrics.logical_bytes, large_size);
        assert_eq!(outcome.metrics.wire_bytes, 0);
        assert_eq!(state.server_copy_calls.load(Ordering::SeqCst), 1);
        assert_eq!(state.download_calls.load(Ordering::SeqCst), 0);
        assert_eq!(state.upload_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_folder_without_native_copy_is_copied_file_by_file() {
        let (provider, state) = DagCopyMockProvider::new(false, None, 0);
        seed_tree(&state);
        let observer = Arc::new(CollectingDagObserver::default());
        let outcome = execute_copy_dag(
            copy_handle(provider),
            "/src".to_string(),
            "/dst".to_string(),
            Arc::clone(&observer) as Arc<dyn DagObserver>,
        )
        .await
        .expect("folder copy by files");

        {
            let files = state.files.lock().expect("copy mock files poisoned");
            assert_eq!(
                files.get("/dst/a.txt").map(Vec::as_slice),
                Some(&b"alpha"[..])
            );
            assert_eq!(
                files.get("/dst/sub/b.txt").map(Vec::as_slice),
                Some(&b"beta"[..])
            );
            assert_eq!(
                files.get("/src/a.txt").map(Vec::as_slice),
                Some(&b"alpha"[..])
            );
            assert_eq!(
                files.get("/src/sub/b.txt").map(Vec::as_slice),
                Some(&b"beta"[..])
            );
        }
        {
            let dirs = state.dirs.lock().expect("copy mock dirs poisoned");
            assert!(dirs.contains("/dst"));
            assert!(dirs.contains("/dst/sub"));
        }
        assert_eq!(
            outcome.decision,
            CopyDecision::DownloadUpload {
                trigger: CopyFallbackTrigger::CapabilityUnavailable
            }
        );
        assert_eq!(state.server_copy_calls.load(Ordering::SeqCst), 0);
    }

    /// CodeRabbit on #1752: a Stop raised during the file-by-file walk
    /// creates no further folder, so a tree of empty folders does not end
    /// as a success after it.
    #[tokio::test]
    async fn a_stop_creates_no_further_folder_in_a_file_by_file_copy() {
        struct StopOnceRootExists(Arc<CopyMockState>);
        impl ServerCopyObserver for StopOnceRootExists {
            fn planned(&self, _: u64, _: Option<u64>) {}
            fn object_done(&self, _: &str, _: Option<u64>) {}
            fn should_stop(&self) -> bool {
                self.0
                    .dirs
                    .lock()
                    .expect("copy mock dirs poisoned")
                    .contains("/dst")
            }
        }
        let (provider, state) = DagCopyMockProvider::new(false, None, 0);
        {
            let mut dirs = state.dirs.lock().expect("copy mock dirs poisoned");
            dirs.insert("/src".to_string());
            dirs.insert("/src/sub".to_string());
        }
        let outcome = execute_copy_dag(
            copy_handle(provider)
                .with_server_copy_observer(Arc::new(StopOnceRootExists(Arc::clone(&state)))),
            "/src".to_string(),
            "/dst".to_string(),
            Arc::new(CollectingDagObserver::default()) as Arc<dyn DagObserver>,
        )
        .await;
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        let dirs = state.dirs.lock().expect("copy mock dirs poisoned");
        assert!(!dirs.contains("/dst/sub"), "{dirs:?}");
    }

    /// CodeRabbit on #1752: a Stop pressed while the server refuses a file's
    /// native copy moves none of its bytes through this computer, and one
    /// pressed during the download uploads nothing.
    #[tokio::test]
    async fn a_stop_starts_no_further_leg_of_a_file_copy() {
        struct StopAfter(Arc<CopyMockState>, fn(&CopyMockState) -> &AtomicU64);
        impl ServerCopyObserver for StopAfter {
            fn planned(&self, _: u64, _: Option<u64>) {}
            fn object_done(&self, _: &str, _: Option<u64>) {}
            fn should_stop(&self) -> bool {
                (self.1)(&self.0).load(Ordering::SeqCst) > 0
            }
        }
        type Counter = fn(&CopyMockState) -> &AtomicU64;
        let after: [(Counter, u64); 2] = [
            (|state| &state.server_copy_calls, 0),
            (|state| &state.download_calls, 1),
        ];
        for (counter, downloads) in after {
            let (provider, state) =
                DagCopyMockProvider::new(true, Some(ProviderError::NotSupported("no".into())), 13);
            let outcome = execute_copy_dag(
                copy_handle(provider)
                    .with_server_copy_observer(Arc::new(StopAfter(Arc::clone(&state), counter))),
                "/src.bin".to_string(),
                "/dst.bin".to_string(),
                Arc::new(CollectingDagObserver::default()) as Arc<dyn DagObserver>,
            )
            .await;
            assert!(
                matches!(outcome, Err(ProviderError::Cancelled)),
                "{outcome:?}"
            );
            assert_eq!(state.server_copy_calls.load(Ordering::SeqCst), 1);
            assert_eq!(state.download_calls.load(Ordering::SeqCst), downloads);
            assert_eq!(state.upload_calls.load(Ordering::SeqCst), 0);
        }
    }

    /// CodeRabbit on #1752: a folder that is only a prefix, or only its
    /// marker, has no object `stat` can answer for. Refused natively, or with
    /// no native copy, it is copied as a folder. A missing source is still
    /// not found, and an occupied destination is still refused.
    #[tokio::test]
    async fn a_folder_without_an_object_falls_back_as_a_folder() {
        for native in [true, false] {
            let refusal = || native.then(|| ProviderError::ServerError("HTTP 501".into()));
            let copy = |provider, from: &str| {
                execute_copy_dag(
                    copy_handle(provider),
                    from.to_string(),
                    "/dst".to_string(),
                    Arc::new(CollectingDagObserver::default()) as Arc<dyn DagObserver>,
                )
            };
            let (provider, state) = DagCopyMockProvider::new(native, refusal(), 0);
            state
                .files
                .lock()
                .expect("copy mock files poisoned")
                .insert("/src/a.txt".to_string(), b"alpha".to_vec());
            copy(provider, "/src").await.expect("prefix-only folder");
            assert_eq!(
                state
                    .files
                    .lock()
                    .expect("copy mock files poisoned")
                    .get("/dst/a.txt")
                    .map(Vec::as_slice),
                Some(&b"alpha"[..])
            );

            let (provider, state) = DagCopyMockProvider::new(native, refusal(), 0);
            state
                .dirs
                .lock()
                .expect("copy mock dirs poisoned")
                .insert("/src/".to_string());
            copy(provider, "/src").await.expect("marker-only folder");
            let made = state
                .dirs
                .lock()
                .expect("copy mock dirs poisoned")
                .contains("/dst");
            assert!(made, "native: {native}");

            let (provider, state) = DagCopyMockProvider::new(native, refusal(), 0);
            let missing = copy(provider, "/nothing").await;
            assert!(
                matches!(missing, Err(ProviderError::NotFound(_))),
                "{missing:?}"
            );
            assert_eq!(state.mkdir_calls.load(Ordering::SeqCst), 0);

            let (provider, state) = DagCopyMockProvider::new(native, refusal(), 0);
            {
                let mut files = state.files.lock().expect("copy mock files poisoned");
                files.insert("/src/a.txt".to_string(), b"alpha".to_vec());
                files.insert("/dst/a.txt".to_string(), b"theirs".to_vec());
            }
            let occupied = copy(provider, "/src").await;
            assert!(
                matches!(occupied, Err(ProviderError::AlreadyExists(_))),
                "{occupied:?}"
            );
            assert_eq!(state.upload_calls.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn a_folder_whose_native_copy_is_refused_is_copied_file_by_file() {
        let (provider, state) =
            DagCopyMockProvider::new(true, Some(ProviderError::NotSupported("folder".into())), 0);
        seed_tree(&state);
        let observer = Arc::new(CollectingDagObserver::default());
        let outcome = execute_copy_dag(
            copy_handle(provider),
            "/src".to_string(),
            "/dst".to_string(),
            Arc::clone(&observer) as Arc<dyn DagObserver>,
        )
        .await
        .expect("refused folder copy falls back to files");

        {
            let files = state.files.lock().expect("copy mock files poisoned");
            assert_eq!(
                files.get("/dst/a.txt").map(Vec::as_slice),
                Some(&b"alpha"[..])
            );
            assert_eq!(
                files.get("/dst/sub/b.txt").map(Vec::as_slice),
                Some(&b"beta"[..])
            );
        }
        // The server copied each file itself: nothing passed through here.
        assert_eq!(outcome.decision, CopyDecision::ServerSide);
        assert_eq!(state.download_calls.load(Ordering::SeqCst), 0);
    }

    /// Greptile on #1752: a folder that went file by file said that all of it
    /// passed through this host, however its files were copied.
    #[tokio::test]
    async fn a_file_by_file_copy_tells_how_each_file_was_copied() {
        for (refused, server_side, relayed) in [
            (vec!["/src", "/src/a.txt"], 1, 1),
            (vec!["/src", "/src/a.txt", "/src/sub/b.txt"], 0, 2),
        ] {
            let (provider, state) = DagCopyMockProvider::new(true, None, 0);
            seed_tree(&state);
            *state.refused_copies.lock().unwrap() =
                refused.iter().map(|path| path.to_string()).collect();
            let outcome = execute_copy_dag(
                copy_handle(provider),
                "/src".to_string(),
                "/dst".to_string(),
                Arc::new(CollectingDagObserver::default()) as Arc<dyn DagObserver>,
            )
            .await
            .expect("copied file by file");
            let trigger = CopyFallbackTrigger::ServerRejected {
                kind: TransferErrorKind::RemoteIo,
            };
            let expected = if server_side == 0 {
                CopyDecision::DownloadUpload { trigger }
            } else {
                CopyDecision::FileByFile {
                    trigger,
                    server_side,
                    relayed,
                }
            };
            assert_eq!(outcome.decision, expected);
            assert_eq!(state.download_calls.load(Ordering::SeqCst), relayed);
        }
    }

    /// Greptile on #1752: a file another writer puts at the destination after
    /// the emptiness check is left untouched when the copy reaches it, with
    /// or without a native copy.
    #[tokio::test]
    async fn a_file_by_file_copy_leaves_a_file_that_appeared_meanwhile() {
        for native in [true, false] {
            let refusal = native.then(|| ProviderError::NotSupported("folder".into()));
            let (provider, state) = DagCopyMockProvider::new(native, refusal, 0);
            seed_tree(&state);
            *state.appears_on_mkdir.lock().unwrap() =
                Some(("/dst/a.txt".to_string(), b"theirs".to_vec()));
            let outcome = execute_copy_dag(
                copy_handle(provider),
                "/src".to_string(),
                "/dst".to_string(),
                Arc::new(CollectingDagObserver::default()) as Arc<dyn DagObserver>,
            )
            .await;
            assert!(
                matches!(outcome, Err(ProviderError::AlreadyExists(ref why)) if why.contains("/dst/a.txt appeared")),
                "{outcome:?}"
            );
            let files = state.files.lock().unwrap();
            assert_eq!(files["/dst/a.txt"], b"theirs");
        }
    }

    #[tokio::test]
    async fn a_folder_the_provider_copies_natively_stays_one_server_copy() {
        let (provider, state) = DagCopyMockProvider::new(true, None, 0);
        seed_tree(&state);
        let observer = Arc::new(CollectingDagObserver::default());
        let outcome = execute_copy_dag(
            copy_handle(provider),
            "/src".to_string(),
            "/dst".to_string(),
            Arc::clone(&observer) as Arc<dyn DagObserver>,
        )
        .await
        .expect("native folder copy");

        assert_eq!(outcome.decision, CopyDecision::ServerSide);
        assert_eq!(state.server_copy_calls.load(Ordering::SeqCst), 1);
        assert_eq!(state.download_calls.load(Ordering::SeqCst), 0);
        assert_eq!(state.upload_calls.load(Ordering::SeqCst), 0);
        assert_eq!(state.mkdir_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_folder_copy_into_an_existing_destination_writes_nothing() {
        let (provider, state) = DagCopyMockProvider::new(false, None, 0);
        seed_tree(&state);
        state
            .dirs
            .lock()
            .expect("copy mock dirs poisoned")
            .insert("/dst".to_string());
        let observer = Arc::new(CollectingDagObserver::default());
        let error = execute_copy_dag(
            copy_handle(provider),
            "/src".to_string(),
            "/dst".to_string(),
            Arc::clone(&observer) as Arc<dyn DagObserver>,
        )
        .await
        .expect_err("existing destination refused");

        assert!(matches!(error, ProviderError::AlreadyExists(_)));
        assert_eq!(state.mkdir_calls.load(Ordering::SeqCst), 0);
        assert_eq!(state.upload_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_folder_copy_into_itself_is_refused() {
        let (provider, state) = DagCopyMockProvider::new(false, None, 0);
        seed_tree(&state);
        let observer = Arc::new(CollectingDagObserver::default());
        let error = execute_copy_dag(
            copy_handle(provider),
            "/src".to_string(),
            "/src/inner".to_string(),
            Arc::clone(&observer) as Arc<dyn DagObserver>,
        )
        .await
        .expect_err("copy into itself refused");

        assert!(matches!(error, ProviderError::InvalidPath(_)));
        assert_eq!(state.mkdir_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_file_copy_still_takes_the_file_dag() {
        let (provider, state) = DagCopyMockProvider::new(true, None, 13);
        let observer = Arc::new(CollectingDagObserver::default());
        let outcome = execute_copy_dag(
            copy_handle(provider),
            "/src.bin".to_string(),
            "/dst.bin".to_string(),
            Arc::clone(&observer) as Arc<dyn DagObserver>,
        )
        .await
        .expect("file copy DAG");

        assert_eq!(outcome.decision, CopyDecision::ServerSide);
        assert_eq!(state.server_copy_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_folder_copy_onto_an_existing_folder_writes_nothing_with_or_without_native_copy() {
        for native in [true, false] {
            let (provider, state) = DagCopyMockProvider::new(native, None, 0);
            seed_tree(&state);
            state
                .dirs
                .lock()
                .expect("copy mock dirs poisoned")
                .insert("/dst".to_string());
            let observer = Arc::new(CollectingDagObserver::default());
            let error = execute_copy_dag(
                copy_handle(provider),
                "/src".to_string(),
                "/dst".to_string(),
                Arc::clone(&observer) as Arc<dyn DagObserver>,
            )
            .await
            .expect_err("existing destination refused");
            assert!(matches!(error, ProviderError::AlreadyExists(_)));
            assert_eq!(state.server_copy_calls.load(Ordering::SeqCst), 0);
            assert_eq!(state.mkdir_calls.load(Ordering::SeqCst), 0);
            assert_eq!(state.upload_calls.load(Ordering::SeqCst), 0);

            let (provider, state) = DagCopyMockProvider::new(native, None, 0);
            seed_tree(&state);
            let observer = Arc::new(CollectingDagObserver::default());
            let error = execute_copy_dag(
                copy_handle(provider),
                "/src".to_string(),
                "/src/inner".to_string(),
                Arc::clone(&observer) as Arc<dyn DagObserver>,
            )
            .await
            .expect_err("copy into itself refused");
            assert!(matches!(error, ProviderError::InvalidPath(_)));
            assert_eq!(state.server_copy_calls.load(Ordering::SeqCst), 0);
            assert_eq!(state.mkdir_calls.load(Ordering::SeqCst), 0);
            assert_eq!(state.upload_calls.load(Ordering::SeqCst), 0);
        }
    }

    /// On S3 `/reports/` is a folder marker and `/reports` a different object,
    /// a file: the provider gets the folder path as written, never a spelling
    /// the checks normalized.
    #[tokio::test]
    async fn a_folder_path_reaches_the_provider_as_written() {
        let (provider, state) = DagCopyMockProvider::new(true, None, 0);
        state
            .dirs
            .lock()
            .expect("copy mock dirs poisoned")
            .insert("/reports/".to_string());
        state
            .files
            .lock()
            .expect("copy mock files poisoned")
            .insert("/reports".to_string(), b"a file".to_vec());
        let observer = Arc::new(CollectingDagObserver::default());
        let outcome = execute_copy_dag(
            copy_handle(provider),
            "/reports/".to_string(),
            "/out/".to_string(),
            Arc::clone(&observer) as Arc<dyn DagObserver>,
        )
        .await
        .expect("native folder copy");
        assert_eq!(outcome.decision, CopyDecision::ServerSide);
        assert_eq!(
            *state
                .server_copy_args
                .lock()
                .expect("copy mock server copy args poisoned"),
            vec![("/reports/".to_string(), "/out/".to_string())]
        );
        let files = state.files.lock().expect("copy mock files poisoned");
        assert!(!files.contains_key("/out"), "the file /reports was copied");
        assert!(!files.contains_key("/out/"), "the file /reports was copied");
    }

    /// On an object store `dst/a.txt` can exist with no `dst/` marker: `stat`
    /// answers `NotFound`, so the listing decides, and the copy is refused
    /// before it overwrites `dst/a.txt`.
    #[tokio::test]
    async fn a_destination_holding_objects_without_a_marker_is_refused() {
        for native in [true, false] {
            let (provider, state) = DagCopyMockProvider::new(native, None, 0);
            seed_tree(&state);
            state
                .files
                .lock()
                .expect("copy mock files poisoned")
                .insert("/dst/a.txt".to_string(), b"theirs".to_vec());
            let observer = Arc::new(CollectingDagObserver::default());
            let error = execute_copy_dag(
                copy_handle(provider),
                "/src".to_string(),
                "/dst".to_string(),
                Arc::clone(&observer) as Arc<dyn DagObserver>,
            )
            .await
            .expect_err("a destination holding objects is refused");
            assert!(
                matches!(error, ProviderError::AlreadyExists(_)),
                "{error:?}"
            );
            assert_eq!(state.server_copy_calls.load(Ordering::SeqCst), 0);
            assert_eq!(state.mkdir_calls.load(Ordering::SeqCst), 0);
            assert_eq!(state.upload_calls.load(Ordering::SeqCst), 0);
            let files = state.files.lock().expect("copy mock files poisoned");
            assert_eq!(
                files.get("/dst/a.txt").map(Vec::as_slice),
                Some(&b"theirs"[..])
            );
        }
    }

    /// A native folder copy takes the endpoint's job slot: with every slot
    /// held it does not start, and it runs once one is given back.
    #[tokio::test]
    async fn a_native_folder_copy_waits_for_the_endpoint_slot() {
        let host = "native-folder-copy-lease.test";
        let (provider, state) = DagCopyMockProvider::new(true, None, 0);
        seed_tree(&state);
        *state
            .endpoint_host
            .lock()
            .expect("copy mock endpoint poisoned") = Some(host.to_string());
        let endpoint = crate::transfer_dag::governor::global()
            .endpoint(&crate::transfer_dag::EndpointIdentity::new("s3", host, ""));
        let mut held = Vec::new();
        while endpoint.available_ops() > 0 {
            held.push(endpoint.acquire_op().await);
        }
        let observer: Arc<dyn DagObserver> = Arc::new(CollectingDagObserver::default());
        let copy = tokio::spawn(execute_copy_dag(
            copy_handle(provider),
            "/src".to_string(),
            "/dst".to_string(),
            observer,
        ));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            state.server_copy_calls.load(Ordering::SeqCst),
            0,
            "the native copy started with every endpoint slot held"
        );
        drop(held);
        let outcome = copy.await.expect("copy task").expect("native folder copy");
        assert_eq!(outcome.decision, CopyDecision::ServerSide);
        assert_eq!(state.server_copy_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_destination_with_dot_segments_is_refused_before_any_write() {
        for native in [true, false] {
            let (provider, state) = DagCopyMockProvider::new(native, None, 0);
            seed_tree(&state);
            let observer = Arc::new(CollectingDagObserver::default());
            let error = execute_copy_dag(
                copy_handle(provider),
                "/src".to_string(),
                "/other/../src/inner".to_string(),
                Arc::clone(&observer) as Arc<dyn DagObserver>,
            )
            .await
            .expect_err("dot segments refused");
            assert!(matches!(error, ProviderError::InvalidPath(_)));
            assert_eq!(state.server_copy_calls.load(Ordering::SeqCst), 0);
            assert_eq!(state.mkdir_calls.load(Ordering::SeqCst), 0);
            assert_eq!(state.upload_calls.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn a_destination_stat_error_other_than_not_found_stops_the_copy() {
        let (provider, state) = DagCopyMockProvider::new(false, None, 0);
        seed_tree(&state);
        *state
            .stat_denied
            .lock()
            .expect("copy mock stat_denied poisoned") = Some("/dst".to_string());
        let observer = Arc::new(CollectingDagObserver::default());
        let error = execute_copy_dag(
            copy_handle(provider),
            "/src".to_string(),
            "/dst".to_string(),
            Arc::clone(&observer) as Arc<dyn DagObserver>,
        )
        .await
        .expect_err("stat error stops the copy");
        assert!(matches!(error, ProviderError::PermissionDenied(_)));
        assert_eq!(state.mkdir_calls.load(Ordering::SeqCst), 0);
        assert_eq!(state.upload_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_listed_name_that_leaves_the_folder_is_refused() {
        for hostile in ["../victim", "..\\victim"] {
            let (provider, state) = DagCopyMockProvider::new(false, None, 0);
            seed_tree(&state);
            state
                .files
                .lock()
                .expect("copy mock files poisoned")
                .insert("/victim".to_string(), b"secret".to_vec());
            state
                .extra_entries
                .lock()
                .expect("copy mock extra_entries poisoned")
                .insert(
                    "/src".to_string(),
                    vec![RemoteEntry::file(
                        hostile.to_string(),
                        "/victim".to_string(),
                        6,
                    )],
                );
            let observer = Arc::new(CollectingDagObserver::default());
            let error = execute_copy_dag(
                copy_handle(provider),
                "/src".to_string(),
                "/dst".to_string(),
                Arc::clone(&observer) as Arc<dyn DagObserver>,
            )
            .await
            .expect_err("hostile listed name refused");
            assert!(matches!(error, ProviderError::InvalidPath(_)));
            let files = state.files.lock().expect("copy mock files poisoned");
            assert!(!files.keys().any(|key| key.starts_with("/dst/../")));
            assert_eq!(
                files.get("/victim").map(Vec::as_slice),
                Some(&b"secret"[..])
            );
        }

        // A backslash in an ordinary name is legal on Unix servers: it is copied.
        let (provider, state) = DagCopyMockProvider::new(false, None, 0);
        seed_tree(&state);
        state
            .files
            .lock()
            .expect("copy mock files poisoned")
            .insert("/src/a\\b".to_string(), b"ab".to_vec());
        let observer = Arc::new(CollectingDagObserver::default());
        execute_copy_dag(
            copy_handle(provider),
            "/src".to_string(),
            "/dst".to_string(),
            Arc::clone(&observer) as Arc<dyn DagObserver>,
        )
        .await
        .expect("ordinary name with a backslash is copied");
        let files = state.files.lock().expect("copy mock files poisoned");
        assert_eq!(files.get("/dst/a\\b").map(Vec::as_slice), Some(&b"ab"[..]));
    }

    /// A listing that names an item twice copies it once; before, its own copy
    /// was taken for one another writer had made. Two different items of one
    /// name are refused, because the path reaches only one of them.
    #[tokio::test]
    async fn an_item_listed_twice_is_copied_once_and_two_of_one_name_are_refused() {
        let with = |mut entry: RemoteEntry, key: &str, id: &str| {
            entry.metadata.insert(key.to_string(), id.to_string());
            entry
        };
        let file = |size| RemoteEntry::file("x.txt".to_string(), "/src/x.txt".to_string(), size);
        let folder = || RemoteEntry::directory("new".to_string(), "/src/new".to_string());
        let link = |mut entry: RemoteEntry| {
            entry.is_symlink = true;
            entry
        };
        let different = "two different items named";
        let unknown = "one item or two of the same name";
        for (extra, refused) in [
            (
                vec![entry("/src/a.txt", false, 5), entry("/src/sub", true, 0)],
                None,
            ),
            (vec![entry("/src/a.txt", false, 6)], Some(different)),
            (
                vec![with(folder(), "handle", "1"), with(folder(), "handle", "2")],
                Some(different),
            ),
            // CodeRabbit on #1752: a link to a folder is not copied, so it must
            // not stand for the folder of the same name.
            (
                vec![link(with(folder(), "id", "1")), with(folder(), "id", "1")],
                Some(different),
            ),
            // Bam on #1752: two folders made in the same second look the same.
            (vec![folder(), folder()], Some(unknown)),
            (vec![file(5), file(5)], Some(unknown)),
            (
                vec![
                    with(folder(), "parent_id", "9"),
                    with(folder(), "parent_id", "9"),
                ],
                Some(unknown),
            ),
        ] {
            let (provider, state) = DagCopyMockProvider::new(false, None, 0);
            seed_tree(&state);
            state
                .extra_entries
                .lock()
                .unwrap()
                .insert("/src".to_string(), extra);
            let outcome = execute_copy_dag(
                copy_handle(provider),
                "/src".to_string(),
                "/dst".to_string(),
                Arc::new(CollectingDagObserver::default()) as Arc<dyn DagObserver>,
            )
            .await;
            match refused {
                None => {
                    outcome.expect("copied once");
                    assert_eq!(state.upload_calls.load(Ordering::SeqCst), 2);
                }
                Some(why) => {
                    let error = outcome.unwrap_err().to_string();
                    assert!(error.contains(why), "{error}");
                    // Found before anything was written.
                    assert!(error.contains("Nothing was copied"), "{error}");
                    assert_eq!(state.upload_calls.load(Ordering::SeqCst), 0);
                    assert!(!state.dirs.lock().unwrap().contains("/dst"));
                }
            }
        }
    }

    #[tokio::test]
    async fn a_link_to_a_folder_is_never_followed() {
        let (provider, state) = DagCopyMockProvider::new(false, None, 0);
        seed_tree(&state);
        let mut link = RemoteEntry::directory("up".to_string(), "/src".to_string());
        link.is_symlink = true;
        state
            .extra_entries
            .lock()
            .expect("copy mock extra_entries poisoned")
            .insert("/src/sub".to_string(), vec![link]);
        let observer = Arc::new(CollectingDagObserver::default());
        let outcome = execute_copy_dag(
            copy_handle(provider),
            "/src".to_string(),
            "/dst".to_string(),
            Arc::clone(&observer) as Arc<dyn DagObserver>,
        )
        .await
        .expect("folder copy skips the folder link");
        assert!(matches!(
            outcome.decision,
            CopyDecision::DownloadUpload { .. }
        ));
        {
            let listed = state.listed.lock().expect("copy mock listed poisoned");
            assert!(!listed.contains(&"/src/sub/up".to_string()));
        }
        {
            let dirs = state.dirs.lock().expect("copy mock dirs poisoned");
            assert!(!dirs.contains("/dst/sub/up"));
        }
        let files = state.files.lock().expect("copy mock files poisoned");
        assert_eq!(
            files.get("/dst/a.txt").map(Vec::as_slice),
            Some(&b"alpha"[..])
        );
        assert_eq!(
            files.get("/dst/sub/b.txt").map(Vec::as_slice),
            Some(&b"beta"[..])
        );
    }

    #[tokio::test]
    async fn a_denied_listing_keeps_its_error_kind() {
        let (provider, state) = DagCopyMockProvider::new(false, None, 0);
        seed_tree(&state);
        *state
            .list_denied
            .lock()
            .expect("copy mock list_denied poisoned") = Some("/src/sub".to_string());
        let observer = Arc::new(CollectingDagObserver::default());
        let error = execute_copy_dag(
            copy_handle(provider),
            "/src".to_string(),
            "/dst".to_string(),
            Arc::clone(&observer) as Arc<dyn DagObserver>,
        )
        .await
        .expect_err("denied listing fails");
        match error {
            ProviderError::PermissionDenied(msg) => assert!(msg.contains("partial copy")),
            other => panic!("expected PermissionDenied with the partial-copy note, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_observer_ends_on_the_folder_totals() {
        let (provider, state) = DagCopyMockProvider::new(false, None, 0);
        seed_tree(&state);
        let observer = Arc::new(CollectingDagObserver::default());
        let outcome = execute_copy_dag(
            copy_handle(provider),
            "/src".to_string(),
            "/dst".to_string(),
            Arc::clone(&observer) as Arc<dyn DagObserver>,
        )
        .await
        .expect("folder copy by files");
        assert_eq!(outcome.metrics.logical_bytes, 9);
        assert_eq!(observer.metrics(), outcome.metrics);
        let ids: Vec<usize> = observer.started_nodes().iter().map(|(id, _)| *id).collect();
        let mut unique = ids.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(ids.len(), unique.len(), "node ids must be distinct");

        // An empty folder publishes its snapshot too: the default metrics of
        // a collecting observer would equal the outcome without one, so the
        // snapshot itself is recorded.
        let (provider, state) = DagCopyMockProvider::new(false, None, 0);
        state
            .dirs
            .lock()
            .expect("copy mock dirs poisoned")
            .insert("/src".to_string());
        let observer = Arc::new(LastMetricsObserver::default());
        let outcome = execute_copy_dag(
            copy_handle(provider),
            "/src".to_string(),
            "/dst".to_string(),
            Arc::clone(&observer) as Arc<dyn DagObserver>,
        )
        .await
        .expect("empty folder copy");
        assert_eq!(
            *observer.last.lock().expect("last metrics poisoned"),
            Some(outcome.metrics)
        );
    }

    /// The last metrics snapshot an observer received, `None` before any.
    #[derive(Default)]
    struct LastMetricsObserver {
        last: StdMutex<Option<TransferDagMetrics>>,
    }

    impl DagObserver for LastMetricsObserver {
        fn on_metrics(&self, metrics: &TransferDagMetrics) {
            *self.last.lock().expect("last metrics poisoned") = Some(metrics.clone());
        }
    }

    #[test]
    fn shaped_upload_without_multipart_keeps_single_transfer_core() {
        // A provider with no multipart capability degrades the shaped-file
        // graph back to the seven-node linear chain: exactly one transfer
        // node (`UploadFile`), no fan-out.
        let caps = TransferCapabilities::default();
        let built = TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 100 * 1024);
        assert_eq!(built.transfer.len(), 1);
        assert_eq!(built.profile.upload_parts, 1);
    }

    #[test]
    fn shaped_upload_with_multipart_fans_out_into_parts() {
        // A 24 MiB upload over an 8 MiB chunk profile fans out into 3
        // `UploadPart` nodes. The node_to_part map collected from the
        // built graph respects creation order (transfer[0] = part 1, ...).
        let caps = TransferCapabilities {
            multipart_upload: Capability::Supported,
            preferred_chunk_size: Some(8 * 1024 * 1024),
            multipart_threshold: 0, // unset: fan out at chunk size
            ..TransferCapabilities::default()
        };
        let file_size: u64 = 24 * 1024 * 1024;
        let built = TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, file_size);
        assert_eq!(built.transfer.len(), 3);
        assert_eq!(built.profile.upload_parts, 3);

        let node_to_part: HashMap<usize, u32> = built
            .transfer
            .iter()
            .enumerate()
            .map(|(idx, node_id)| (*node_id, (idx + 1) as u32))
            .collect();
        let part_size = file_size.div_ceil(built.profile.upload_parts as u64);
        assert_eq!(part_size, 8 * 1024 * 1024);
        // The mapping is dense and 1-based.
        let mut parts: Vec<u32> = node_to_part.values().copied().collect();
        parts.sort_unstable();
        assert_eq!(parts, vec![1, 2, 3]);
    }

    #[test]
    fn single_stream_shape_skips_noop_aimd() {
        let caps = TransferCapabilities::default();
        let built =
            TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 100 * 1024 * 1024);

        assert!(
            !single_file_needs_aimd(&built),
            "plain SFTP-like single-stream graphs should not acquire AIMD permits"
        );
    }

    #[test]
    fn multipart_shape_keeps_aimd() {
        let caps = TransferCapabilities {
            multipart_upload: Capability::Supported,
            preferred_chunk_size: Some(8 * 1024 * 1024),
            max_chunk_slots: Some(4),
            multipart_threshold: 0, // unset: fan out at chunk size
            ..TransferCapabilities::default()
        };
        let built =
            TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 24 * 1024 * 1024);

        assert!(
            single_file_needs_aimd(&built),
            "multipart upload graphs still need adaptive chunk dispatch"
        );
    }

    #[test]
    fn multipart_shape_gets_chunk_parallel_budget() {
        let caps = TransferCapabilities {
            multipart_upload: Capability::Supported,
            preferred_chunk_size: Some(8 * 1024 * 1024),
            max_chunk_slots: Some(4),
            multipart_threshold: 0, // unset: fan out at chunk size
            ..TransferCapabilities::default()
        };
        let built =
            TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 40 * 1024 * 1024);

        let budget = single_file_budget(&built);
        assert_eq!(budget.file_slots, 1);
        assert_eq!(budget.chunk_slots, 4);
        assert_eq!(budget.disk_read_slots, 4);
        assert!(
            budget.buffer_bytes >= crate::transfer_dag::MIN_BUFFER_BUDGET_BYTES
                || budget.buffer_bytes == crate::transfer_dag::DEFAULT_BUFFER_BUDGET_BYTES,
            "multipart budget must expose a real buffer pool, got {}",
            budget.buffer_bytes
        );
        // Directional: upload manager need not stockpile write permits.
        assert_eq!(budget.disk_write_slots, 1);
    }

    #[test]
    fn single_stream_shape_keeps_one_chunk_slot() {
        let caps = TransferCapabilities::default();
        let built =
            TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 40 * 1024 * 1024);

        let budget = single_file_budget(&built);
        assert_eq!(budget.file_slots, 1);
        assert_eq!(budget.chunk_slots, 1);
        assert_eq!(budget.disk_read_slots, 1);
        assert!(budget.buffer_bytes > 0);
    }

    #[test]
    fn multipart_part_nodes_request_exact_buffer_bytes() {
        use crate::transfer_dag::multipart_part_byte_len;
        let chunk = 8 * 1024 * 1024u64;
        let file_size = 25 * 1024 * 1024u64;
        let caps = TransferCapabilities {
            multipart_upload: Capability::Supported,
            preferred_chunk_size: Some(chunk),
            max_chunk_slots: Some(4),
            multipart_threshold: 0,
            ..TransferCapabilities::default()
        };
        let built = TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, file_size);
        let parts = built.profile.upload_parts;
        assert!(parts > 1);
        for (idx, &node_id) in built.transfer.iter().enumerate() {
            let req = &built.dag.nodes()[node_id].resources;
            assert_eq!(
                req.buffer_bytes,
                multipart_part_byte_len(file_size, idx, parts, built.profile.preferred_chunk_size)
            );
            assert_eq!(req.disk_write_slots, 0);
            assert_eq!(req.disk_read_slots, 1);
        }
    }

    #[test]
    fn shaped_download_never_fans_out() {
        // Multipart is an upload-only concept. The download direction always
        // produces a single transfer node, even on a multipart-capable
        // capability set.
        let caps = TransferCapabilities {
            multipart_upload: Capability::Supported,
            preferred_chunk_size: Some(4 * 1024 * 1024),
            ..TransferCapabilities::default()
        };
        let built =
            TransferDagBuilder::shaped_file(TransferDirection::Download, &caps, 16 * 1024 * 1024);
        assert_eq!(built.transfer.len(), 1);
        assert_eq!(built.profile.upload_parts, 1);
    }

    /// FINDING-4 Part B: a provider whose `download` / `upload` runs as a slow
    /// chunked loop, so a mid-flight `CancellationToken` can win the
    /// `execute_single_file_dag` race. `*_completed` flips only if the transfer
    /// runs to the end, letting the tests assert the cancel actually aborted it.
    struct SlowMockProvider {
        download_completed: Arc<StdMutex<bool>>,
        upload_completed: Arc<StdMutex<bool>>,
        multipart_completed: Arc<StdMutex<bool>>,
        multipart_aborted: Arc<StdMutex<bool>>,
        multipart_part_started: Arc<AtomicU64>,
        /// Part numbers whose upload fails (a scriptable first-run failure so
        /// resume tests are deterministic, not timing-based).
        multipart_failing_parts: Arc<StdMutex<std::collections::HashSet<u32>>>,
        /// Cancelled from inside `upload_part`, after the part is counted and
        /// before it returns, so "the cancel lands while a part is in flight"
        /// is a fact of the call order rather than a wall-clock race.
        cancel_during_part: Option<CancellationToken>,
        /// Cancelled from inside `upload`, which then never returns, and
        /// whether its own finish has been sent.
        cancel_during_upload: Option<(CancellationToken, bool)>,
        /// That cancel says that the upload runs, and waits until another
        /// transfer is in the queue for the provider.
        cancel_once_queued: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
        finish_in_flight: bool,
        /// How many times this provider opened a session. A resumed handle
        /// must not increment it.
        begin_calls: Arc<AtomicU64>,
        /// Returned from the next `complete_multipart_upload`, once.
        complete_error: Option<ProviderError>,
        /// How many times finish was entered.
        complete_calls: Arc<AtomicU64>,
        /// Cancelled from inside the first finish, after the call has started.
        cancel_during_complete: Option<CancellationToken>,
        /// Runs once inside finish, before its result is returned.
        /// A mutex keeps the provider `Sync`: the hook itself is not.
        before_complete: StdMutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl SlowMockProvider {
        fn new(
            download_completed: Arc<StdMutex<bool>>,
            upload_completed: Arc<StdMutex<bool>>,
        ) -> Self {
            Self {
                download_completed,
                upload_completed,
                multipart_completed: Arc::new(StdMutex::new(false)),
                multipart_aborted: Arc::new(StdMutex::new(false)),
                multipart_part_started: Arc::new(AtomicU64::new(0)),
                multipart_failing_parts: Arc::new(StdMutex::new(std::collections::HashSet::new())),
                cancel_during_part: None,
                cancel_during_upload: None,
                cancel_once_queued: None,
                finish_in_flight: false,
                begin_calls: Arc::new(AtomicU64::new(0)),
                complete_error: None,
                complete_calls: Arc::new(AtomicU64::new(0)),
                cancel_during_complete: None,
                before_complete: StdMutex::new(None),
            }
        }

        /// Cancel `token` from inside the first `upload_part`, so a cancellation
        /// test never has to guess when a part is on the wire.
        fn cancelling_during_part(mut self, token: CancellationToken) -> Self {
            self.cancel_during_part = Some(token);
            self
        }

        fn with_multipart_state(
            mut self,
            completed: Arc<StdMutex<bool>>,
            aborted: Arc<StdMutex<bool>>,
            part_started: Arc<AtomicU64>,
        ) -> Self {
            self.multipart_completed = completed;
            self.multipart_aborted = aborted;
            self.multipart_part_started = part_started;
            self
        }

        fn with_failing_parts(
            mut self,
            failing: Arc<StdMutex<std::collections::HashSet<u32>>>,
        ) -> Self {
            self.multipart_failing_parts = failing;
            self
        }

        fn counting_begins(mut self, begin_calls: Arc<AtomicU64>) -> Self {
            self.begin_calls = begin_calls;
            self
        }

        fn counting_completes(mut self, complete_calls: Arc<AtomicU64>) -> Self {
            self.complete_calls = complete_calls;
            self
        }

        fn fail_next_complete(mut self, error: ProviderError) -> Self {
            self.complete_error = Some(error);
            self
        }

        /// Windows clippy builds this mock without the unix journal test, so
        /// the setter exists only where that test calls it. The field stays:
        /// `complete_multipart_upload` still takes the hook on every platform.
        #[cfg(unix)]
        fn before_complete(self, hook: Box<dyn FnOnce() + Send>) -> Self {
            *self.before_complete.lock().unwrap() = Some(hook);
            self
        }

        /// The first finish cancels `token` and still returns success, so the
        /// runner's cancel race observes a finish that the server accepted.
        fn cancelling_during_complete(mut self, token: CancellationToken) -> Self {
            self.cancel_during_complete = Some(token);
            self
        }
    }

    #[async_trait::async_trait]
    impl crate::providers::StorageProvider for SlowMockProvider {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn provider_type(&self) -> crate::providers::ProviderType {
            crate::providers::ProviderType::Ftp
        }
        fn display_name(&self) -> String {
            "slow-mock".into()
        }
        async fn connect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn disconnect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        fn is_connected(&self) -> bool {
            true
        }
        async fn list(
            &mut self,
            _p: &str,
        ) -> Result<Vec<crate::providers::RemoteEntry>, ProviderError> {
            Ok(vec![])
        }
        async fn pwd(&mut self) -> Result<String, ProviderError> {
            Ok("/".into())
        }
        async fn cd(&mut self, _p: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn cd_up(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn download(
            &mut self,
            _remote: &str,
            local: &str,
            cb: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            for i in 0..30u64 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                if let Some(cb) = &cb {
                    cb(i, 30);
                }
            }
            std::fs::write(local, b"complete").map_err(ProviderError::IoError)?;
            *self.download_completed.lock().unwrap() = true;
            Ok(())
        }
        async fn download_to_bytes(&mut self, _remote: &str) -> Result<Vec<u8>, ProviderError> {
            Ok(vec![])
        }
        async fn upload(
            &mut self,
            _local: &str,
            _remote: &str,
            cb: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            if let Some((token, finishing)) = &self.cancel_during_upload {
                self.finish_in_flight |= *finishing;
                if let Some((uploading, queued)) = &self.cancel_once_queued {
                    uploading.notify_one();
                    queued.notified().await;
                }
                token.cancel();
                std::future::pending::<()>().await;
            }
            for i in 0..30u64 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                if let Some(cb) = &cb {
                    cb(i, 30);
                }
            }
            *self.upload_completed.lock().unwrap() = true;
            Ok(())
        }
        fn finish_was_in_flight(&self) -> bool {
            self.finish_in_flight
        }
        fn forget_finish(&mut self) {
            self.finish_in_flight = false;
        }
        async fn begin_multipart_upload(
            &mut self,
            remote_path: &str,
            _total_size: u64,
            _content_type: Option<&str>,
            _local_source_path: Option<&str>,
        ) -> Result<MultipartHandle, ProviderError> {
            self.begin_calls.fetch_add(1, Ordering::SeqCst);
            Ok(MultipartHandle {
                upload_id: "mock-upload".to_string(),
                remote_path: remote_path.to_string(),
            })
        }
        async fn upload_part(
            &mut self,
            _handle: &MultipartHandle,
            part_number: u32,
            _data: Vec<u8>,
        ) -> Result<UploadedPart, ProviderError> {
            if self
                .multipart_failing_parts
                .lock()
                .unwrap()
                .contains(&part_number)
            {
                return Err(ProviderError::TransferFailed(format!(
                    "mock part {part_number} failure"
                )));
            }
            self.multipart_part_started.fetch_add(1, Ordering::SeqCst);
            if let Some(token) = self.cancel_during_part.as_ref() {
                token.cancel();
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            Ok(UploadedPart {
                part_number,
                etag: format!("etag-{part_number}"),
            })
        }
        async fn complete_multipart_upload(
            &mut self,
            _handle: MultipartHandle,
            _parts: Vec<UploadedPart>,
        ) -> Result<(), ProviderError> {
            let call = self.complete_calls.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                if let Some(token) = self.cancel_during_complete.clone() {
                    token.cancel();
                    // Return to the runner's select before this finish
                    // resolves, so Stop is observed while the request is
                    // still in flight.
                    tokio::task::yield_now().await;
                }
            }
            if let Some(hook) = self.before_complete.lock().unwrap().take() {
                hook();
            }
            if let Some(error) = self.complete_error.take() {
                return Err(error);
            }
            *self.multipart_completed.lock().unwrap() = true;
            Ok(())
        }
        async fn abort_multipart_upload(
            &mut self,
            handle: MultipartHandle,
        ) -> Result<(), ProviderError> {
            if handle.upload_id == "hang-on-abort" {
                std::future::pending::<()>().await;
            }
            *self.multipart_aborted.lock().unwrap() = true;
            Ok(())
        }
        async fn mkdir(&mut self, _p: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn delete(&mut self, _p: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rmdir(&mut self, _p: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rmdir_recursive(&mut self, _p: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rename(&mut self, _f: &str, _t: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn stat(&mut self, _p: &str) -> Result<crate::providers::RemoteEntry, ProviderError> {
            Err(ProviderError::NotSupported("stat".into()))
        }
        async fn size(&mut self, _p: &str) -> Result<u64, ProviderError> {
            Ok(30)
        }
        async fn exists(&mut self, _p: &str) -> Result<bool, ProviderError> {
            Ok(true)
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("slow-mock".into())
        }
    }

    /// A pressed Stop mid-download drops the in-flight future and surfaces a
    /// cancellation error, and the transfer does NOT run to completion.
    #[tokio::test]
    async fn cancel_token_aborts_in_flight_download() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("out.bin");
        let completed = Arc::new(StdMutex::new(false));
        let mock = SlowMockProvider::new(Arc::clone(&completed), Arc::new(StdMutex::new(false)));
        let arc: SharedProvider = Arc::new(Mutex::new(Some(
            Box::new(mock) as Box<dyn crate::providers::StorageProvider>
        )));
        let caps = TransferCapabilities::default();
        let built = TransferDagBuilder::shaped_file(TransferDirection::Download, &caps, 30);
        let report = Arc::new(AtomicU64::new(30));
        let observer: Arc<dyn DagObserver> = Arc::new(crate::transfer_dag::NoopDagObserver);

        let token = CancellationToken::new();
        let canceller = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            canceller.cancel();
        });

        let res = execute_single_file_dag(
            &built,
            arc,
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            observer,
            report,
            30,
            Some(token),
            test_checkpoint_store(dir.path()),
        )
        .await;

        assert!(res.is_err(), "a cancelled transfer must return an error");
        let msg = res.unwrap_err().to_string().to_lowercase();
        assert!(
            crate::transfer_dag::error::message_names_a_cancellation(&msg),
            "the error must be one PRODUCTION would classify as cancelled, not \
             merely one containing the letters: got {msg}"
        );
        assert!(
            !*completed.lock().unwrap(),
            "the download must not run to completion after a mid-flight cancel"
        );
        assert!(
            !local.exists(),
            "no finalized output file should exist after a cancelled download"
        );
    }

    /// The cancel wrapper is transparent on the happy path: an uncancelled
    /// token lets the transfer complete exactly as before.
    #[tokio::test]
    async fn uncancelled_token_completes_download() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("out.bin");
        let completed = Arc::new(StdMutex::new(false));
        let mock = SlowMockProvider::new(Arc::clone(&completed), Arc::new(StdMutex::new(false)));
        let arc: SharedProvider = Arc::new(Mutex::new(Some(
            Box::new(mock) as Box<dyn crate::providers::StorageProvider>
        )));
        let caps = TransferCapabilities::default();
        let built = TransferDagBuilder::shaped_file(TransferDirection::Download, &caps, 30);
        let report = Arc::new(AtomicU64::new(30));
        let observer: Arc<dyn DagObserver> = Arc::new(crate::transfer_dag::NoopDagObserver);

        let res = execute_single_file_dag(
            &built,
            arc,
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            observer,
            report,
            30,
            Some(CancellationToken::new()),
            test_checkpoint_store(dir.path()),
        )
        .await;

        assert!(res.is_ok(), "an uncancelled transfer must succeed: {res:?}");
        assert!(
            *completed.lock().unwrap(),
            "the download should run to completion"
        );
        assert!(local.exists(), "the output file should be finalized");
    }

    #[tokio::test]
    async fn cancel_token_keeps_durable_multipart_session_for_resume() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("source.bin");
        std::fs::write(&local, b"0123456789abcdefghij").expect("write source");

        let multipart_completed = Arc::new(StdMutex::new(false));
        let multipart_aborted = Arc::new(StdMutex::new(false));
        let part_started = Arc::new(AtomicU64::new(0));
        let token = CancellationToken::new();
        let mock = SlowMockProvider::new(
            Arc::new(StdMutex::new(false)),
            Arc::new(StdMutex::new(false)),
        )
        .with_multipart_state(
            Arc::clone(&multipart_completed),
            Arc::clone(&multipart_aborted),
            Arc::clone(&part_started),
        )
        // Cancel from inside the first `upload_part`, after it has been counted
        // and before it returns. The previous shape polled `part_started` from a
        // spawned task and cancelled when it saw the count rise, which reads as
        // "cancel on the observable precondition" but is still a race: the poll
        // has a 5ms granularity against a 200ms window, so on a loaded runner the
        // wake could land after BOTH parts had gone by, the DAG had passed its
        // checkpoint, and the session was aborted. That is the failure this test
        // exists to catch, so it was reporting a scheduling accident as the very
        // regression it guards. Cancelling from the call itself makes "a part is
        // in flight" a fact of the call order, with no timing assumption left.
        .cancelling_during_part(token.clone());
        let arc: SharedProvider = Arc::new(Mutex::new(Some(
            Box::new(mock) as Box<dyn crate::providers::StorageProvider>
        )));
        let caps = TransferCapabilities {
            multipart_upload: Capability::Supported,
            preferred_chunk_size: Some(10),
            multipart_threshold: 0,
            max_chunk_slots: Some(1),
            ..TransferCapabilities::default()
        };
        let built = TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 20);
        assert_eq!(built.profile.upload_parts, 2);
        let report = Arc::new(AtomicU64::new(20));
        let observer: Arc<dyn DagObserver> = Arc::new(crate::transfer_dag::NoopDagObserver);

        let res = execute_single_file_dag(
            &built,
            arc,
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            observer,
            report,
            20,
            Some(token),
            test_checkpoint_store(dir.path()),
        )
        .await;

        assert!(res.is_err(), "a cancelled multipart upload must fail");
        let msg = res.unwrap_err().to_string().to_lowercase();
        assert!(
            crate::transfer_dag::error::message_names_a_cancellation(&msg),
            "the error must be one PRODUCTION would classify as cancelled, not \
             merely one containing the letters: got {msg}"
        );
        assert!(
            part_started.load(Ordering::SeqCst) >= 1,
            "at least one upload part should have been in flight"
        );
        assert!(
            !*multipart_completed.lock().unwrap(),
            "cancelled multipart upload must not be completed"
        );
        assert!(
            !*multipart_aborted.lock().unwrap(),
            "a durable checkpoint keeps the provider session for missing-part resume"
        );
    }

    #[tokio::test]
    async fn stop_interrupts_cleanup_even_with_a_pending_abort() {
        let mock = SlowMockProvider::new(
            Arc::new(StdMutex::new(false)),
            Arc::new(StdMutex::new(false)),
        );
        let provider: SharedProvider =
            Arc::new(Mutex::new(Some(Box::new(mock) as Box<dyn StorageProvider>)));
        let token = CancellationToken::new();
        let cancel = Some(token.clone());
        let handle = MultipartHandle {
            upload_id: "hang-on-abort".into(),
            remote_path: "/dest".into(),
        };
        let mut cleanup = Box::pin(cleanup_session(&provider, handle, &cancel));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut cleanup)
                .await
                .is_err()
        );
        assert!(provider.try_lock().is_err());
        token.cancel();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), cleanup)
                .await
                .unwrap()
                .is_err()
        );
        assert!(provider.try_lock().is_ok());
    }

    /// The mirror of the test above for a transfer that will never be resumed
    /// (a benchmark payload in a temp file): the cancelled multipart upload
    /// aborts its provider session and leaves no checkpoint behind, where
    /// `KeepForResume` keeps both.
    #[tokio::test]
    async fn abort_on_failure_closes_the_session_and_drops_the_checkpoint() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("source.bin");
        std::fs::write(&local, b"0123456789abcdefghij").expect("write source");

        let multipart_completed = Arc::new(StdMutex::new(false));
        let multipart_aborted = Arc::new(StdMutex::new(false));
        let part_started = Arc::new(AtomicU64::new(0));
        let token = CancellationToken::new();
        let mock = SlowMockProvider::new(
            Arc::new(StdMutex::new(false)),
            Arc::new(StdMutex::new(false)),
        )
        .with_multipart_state(
            Arc::clone(&multipart_completed),
            Arc::clone(&multipart_aborted),
            Arc::clone(&part_started),
        )
        .cancelling_during_part(token.clone());
        let arc: SharedProvider = Arc::new(Mutex::new(Some(
            Box::new(mock) as Box<dyn crate::providers::StorageProvider>
        )));
        let caps = TransferCapabilities {
            multipart_upload: Capability::Supported,
            preferred_chunk_size: Some(10),
            multipart_threshold: 0,
            max_chunk_slots: Some(1),
            ..TransferCapabilities::default()
        };
        let built = TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 20);
        assert_eq!(built.profile.upload_parts, 2);
        let store = test_checkpoint_store(dir.path());
        let res = execute_single_file_dag_with(
            &built,
            arc,
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            Arc::new(crate::transfer_dag::NoopDagObserver),
            Arc::new(AtomicU64::new(20)),
            20,
            Some(token),
            store,
            MultipartFailure::Abort,
        )
        .await;

        assert!(res.is_err(), "a cancelled multipart upload must fail");
        assert!(
            *multipart_aborted.lock().unwrap(),
            "a transfer that will not be resumed aborts its provider session"
        );
        assert!(!*multipart_completed.lock().unwrap());
        // Every record is one JSON file in the store directory.
        let left: Vec<_> = std::fs::read_dir(dir.path().join("checkpoints"))
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|e| e.path())
                    .filter(|p| p.extension().and_then(|v| v.to_str()) == Some("json"))
                    .collect()
            })
            .unwrap_or_default();
        assert!(left.is_empty(), "no checkpoint left to resume: {left:?}");
    }

    /// The orphan scavenger reads the store it was handed, and aborts a stale
    /// non-terminal record whose endpoint matches this transfer.
    ///
    /// This is the mechanism that made the test above fail on 2026-07-28, and
    /// nothing exercised it: it ran on `default_store()` against whatever the
    /// developer's machine happened to contain, so it was invisible until it
    /// misfired and then looked like a timing flake. Pinned here on purpose,
    /// with both directions asserted, because "aborts too eagerly" and "never
    /// aborts" are both regressions and one assertion cannot tell them apart.
    ///
    /// Two runs against **one** injected directory. The first is the cancelled
    /// upload above, which leaves a `failed` record: non-terminal, so it is a
    /// resume candidate rather than garbage. The second re-runs against the
    /// same directory through a zero-TTL view of it, which is what "seven days
    /// later" looks like without waiting seven days.
    #[tokio::test]
    async fn scavenger_aborts_a_stale_record_from_the_injected_store() {
        use crate::transfer_dag::TransferCheckpointStore;
        use std::time::Duration;

        let dir = tempfile::tempdir().expect("tempdir");
        let store_dir = dir.path().join("checkpoints");
        let local = dir.path().join("source.bin");
        std::fs::write(&local, b"0123456789abcdefghij").expect("write source");

        // One cancelled multipart upload, purely to leave a real non-terminal
        // record behind. Hand-writing the record would let the test drift from
        // the shape production actually journals.
        let seed_aborted = Arc::new(StdMutex::new(false));
        let token = CancellationToken::new();
        let seed = SlowMockProvider::new(
            Arc::new(StdMutex::new(false)),
            Arc::new(StdMutex::new(false)),
        )
        .with_multipart_state(
            Arc::new(StdMutex::new(false)),
            Arc::clone(&seed_aborted),
            Arc::new(AtomicU64::new(0)),
        )
        .cancelling_during_part(token.clone());
        let caps = TransferCapabilities {
            multipart_upload: Capability::Supported,
            preferred_chunk_size: Some(10),
            multipart_threshold: 0,
            max_chunk_slots: Some(1),
            ..TransferCapabilities::default()
        };
        let built = TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 20);
        let observer: Arc<dyn DagObserver> = Arc::new(crate::transfer_dag::NoopDagObserver);

        let seeded = execute_single_file_dag(
            &built,
            Arc::new(Mutex::new(Some(
                Box::new(seed) as Box<dyn crate::providers::StorageProvider>
            ))),
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            Arc::clone(&observer),
            Arc::new(AtomicU64::new(20)),
            20,
            Some(token),
            Some(TransferCheckpointStore::new(&store_dir).expect("seed store")),
        )
        .await;
        assert!(seeded.is_err(), "the seeding upload is cancelled by design");
        assert!(
            !*seed_aborted.lock().unwrap(),
            "the seeding run must leave the session intact, or there is nothing stale to find"
        );

        let default_view = TransferCheckpointStore::new(&store_dir).expect("default-TTL view");
        assert_eq!(
            default_view.stale_nonterminal().expect("list stale").len(),
            0,
            "a record written seconds ago is not stale under the 7-day TTL: \
             the scavenger must leave a live resume candidate alone"
        );
        let expired_view = TransferCheckpointStore::with_ttl(&store_dir, Duration::from_secs(0))
            .expect("zero-TTL view");
        assert_eq!(
            expired_view.stale_nonterminal().expect("list stale").len(),
            1,
            "the same record is stale once the TTL has passed"
        );

        // Second run, same directory seen through the expired view. The
        // scavenger must now find the seeded record and abort its session.
        let scavenged = Arc::new(StdMutex::new(false));
        let second = SlowMockProvider::new(
            Arc::new(StdMutex::new(false)),
            Arc::new(StdMutex::new(false)),
        )
        .with_multipart_state(
            Arc::new(StdMutex::new(false)),
            Arc::clone(&scavenged),
            Arc::new(AtomicU64::new(0)),
        );
        let _ = execute_single_file_dag(
            &built,
            Arc::new(Mutex::new(Some(
                Box::new(second) as Box<dyn crate::providers::StorageProvider>
            ))),
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            observer,
            Arc::new(AtomicU64::new(20)),
            20,
            Some(CancellationToken::new()),
            Some(TransferCheckpointStore::with_ttl(&store_dir, Duration::from_secs(0)).unwrap()),
        )
        .await;

        assert!(
            *scavenged.lock().unwrap(),
            "the stale record's provider session must be aborted by the scavenger"
        );
    }

    /// A consistent native-multipart upload passes the real VerifyChecksum node
    /// and then commits: the provider session is finalized only after a durable
    /// verified fact, and the happy path still completes end to end.
    #[tokio::test]
    async fn multipart_verifies_then_commits_on_a_consistent_source() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("source.bin");
        std::fs::write(&local, b"0123456789abcdefghij").expect("write source"); // 20 bytes

        let multipart_completed = Arc::new(StdMutex::new(false));
        let multipart_aborted = Arc::new(StdMutex::new(false));
        let part_started = Arc::new(AtomicU64::new(0));
        let mock = SlowMockProvider::new(
            Arc::new(StdMutex::new(false)),
            Arc::new(StdMutex::new(false)),
        )
        .with_multipart_state(
            Arc::clone(&multipart_completed),
            Arc::clone(&multipart_aborted),
            Arc::clone(&part_started),
        );
        let arc: SharedProvider = Arc::new(Mutex::new(Some(
            Box::new(mock) as Box<dyn crate::providers::StorageProvider>
        )));
        let caps = TransferCapabilities {
            multipart_upload: Capability::Supported,
            preferred_chunk_size: Some(10),
            multipart_threshold: 0,
            max_chunk_slots: Some(1),
            ..TransferCapabilities::default()
        };
        let built = TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 20);
        assert_eq!(built.profile.upload_parts, 2);
        let report = Arc::new(AtomicU64::new(20));
        let observer: Arc<dyn DagObserver> = Arc::new(crate::transfer_dag::NoopDagObserver);

        let res = execute_single_file_dag(
            &built,
            arc,
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            observer,
            report,
            20,
            Some(CancellationToken::new()),
            test_checkpoint_store(dir.path()),
        )
        .await;

        assert!(
            res.is_ok(),
            "a consistent multipart upload verifies and commits: {res:?}"
        );
        assert!(
            *multipart_completed.lock().unwrap(),
            "the provider session is finalized only after the durable verified fact"
        );
        assert!(!*multipart_aborted.lock().unwrap());
    }

    /// Replacing the path between parts, keeping size and modification time,
    /// must not finish: the commit checks the file identity, not only those
    /// two facts.
    #[tokio::test]
    async fn a_replaced_path_between_parts_is_not_committed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("source.bin");
        std::fs::write(&local, b"0123456789abcdefghij").expect("write source");
        let mtime = std::fs::metadata(&local)
            .expect("meta")
            .modified()
            .expect("mtime");
        let replaced = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&replaced);
        let path = local.clone();
        let multipart_completed = Arc::new(StdMutex::new(false));
        let mock = SlowMockProvider::new(
            Arc::new(StdMutex::new(false)),
            Arc::new(StdMutex::new(false)),
        )
        .with_multipart_state(
            Arc::clone(&multipart_completed),
            Arc::new(StdMutex::new(false)),
            Arc::new(AtomicU64::new(0)),
        );
        let arc: SharedProvider = Arc::new(Mutex::new(Some(
            Box::new(mock) as Box<dyn crate::providers::StorageProvider>
        )));
        let caps = TransferCapabilities {
            multipart_upload: Capability::Supported,
            preferred_chunk_size: Some(10),
            multipart_threshold: 0,
            max_chunk_slots: Some(1),
            ..TransferCapabilities::default()
        };
        let built = TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 20);
        let res = execute_single_file_dag(
            &built,
            arc,
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            Some(Box::new(move |sent, total| {
                if sent > 0 && sent < total && !flag.swap(true, Ordering::SeqCst) {
                    let replacement = path.with_extension("replacement");
                    std::fs::write(&replacement, b"ABCDEFGHIJabcdefghij").expect("replace");
                    std::fs::File::options()
                        .write(true)
                        .open(&replacement)
                        .expect("open")
                        .set_modified(mtime)
                        .expect("mtime");
                    #[cfg(windows)]
                    std::fs::remove_file(&path).expect("remove");
                    std::fs::rename(&replacement, &path).expect("rename");
                }
            })),
            Arc::new(crate::transfer_dag::NoopDagObserver) as Arc<dyn DagObserver>,
            Arc::new(AtomicU64::new(20)),
            20,
            Some(CancellationToken::new()),
            test_checkpoint_store(dir.path()),
        )
        .await;
        let err = res.expect_err("a replaced file is not committed");
        assert!(err.to_string().contains("replaced"), "{err:?}");
        assert!(replaced.load(Ordering::SeqCst));
        assert!(!*multipart_completed.lock().unwrap());
    }

    /// The path swapped to another file after the first part and restored
    /// after the second leaves size, time and identity of the original at
    /// both ends, so the commit check alone would pass a mixture. Every part
    /// read is pinned to the observed file: the second part is refused at its
    /// read, never completes, and nothing is committed.
    #[tokio::test]
    async fn a_path_swapped_away_and_back_between_parts_is_not_committed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("source.bin");
        std::fs::write(&local, b"0123456789abcdefghij").expect("write source");
        let mtime = std::fs::metadata(&local)
            .expect("meta")
            .modified()
            .expect("mtime");
        let swapped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let restored = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (swap_flag, restore_flag) = (Arc::clone(&swapped), Arc::clone(&restored));
        let path = local.clone();
        let multipart_completed = Arc::new(StdMutex::new(false));
        let mock = SlowMockProvider::new(
            Arc::new(StdMutex::new(false)),
            Arc::new(StdMutex::new(false)),
        )
        .with_multipart_state(
            Arc::clone(&multipart_completed),
            Arc::new(StdMutex::new(false)),
            Arc::new(AtomicU64::new(0)),
        );
        let arc: SharedProvider = Arc::new(Mutex::new(Some(
            Box::new(mock) as Box<dyn crate::providers::StorageProvider>
        )));
        let caps = TransferCapabilities {
            multipart_upload: Capability::Supported,
            preferred_chunk_size: Some(10),
            multipart_threshold: 0,
            max_chunk_slots: Some(1),
            ..TransferCapabilities::default()
        };
        let built = TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 20);
        let res = execute_single_file_dag(
            &built,
            arc,
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            Some(Box::new(move |sent, total| {
                let aside = path.with_extension("original");
                if sent > 0 && sent < total && !swap_flag.swap(true, Ordering::SeqCst) {
                    std::fs::rename(&path, &aside).expect("set the original aside");
                    std::fs::write(&path, b"ABCDEFGHIJabcdefghij").expect("other file");
                    std::fs::File::options()
                        .write(true)
                        .open(&path)
                        .expect("open")
                        .set_modified(mtime)
                        .expect("mtime");
                } else if sent == total && !restore_flag.swap(true, Ordering::SeqCst) {
                    #[cfg(windows)]
                    std::fs::remove_file(&path).expect("remove");
                    std::fs::rename(&aside, &path).expect("restore the original");
                }
            })),
            Arc::new(crate::transfer_dag::NoopDagObserver) as Arc<dyn DagObserver>,
            Arc::new(AtomicU64::new(20)),
            20,
            Some(CancellationToken::new()),
            test_checkpoint_store(dir.path()),
        )
        .await;
        let err = res.expect_err("a part of another file is not committed");
        assert!(err.to_string().contains("replaced"), "{err:?}");
        assert!(swapped.load(Ordering::SeqCst));
        assert!(
            !restored.load(Ordering::SeqCst),
            "the part read from the other file must be refused, not completed"
        );
        assert!(!*multipart_completed.lock().unwrap());
    }

    /// Stop from the commit progress, after the durable commit, is not told
    /// to check whether the file exists.
    #[tokio::test]
    async fn a_stop_on_the_commit_progress_is_not_an_unknown_finish() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("source.bin");
        std::fs::write(&local, b"0123456789abcdefghij").expect("write source");
        let mock = SlowMockProvider::new(
            Arc::new(StdMutex::new(false)),
            Arc::new(StdMutex::new(false)),
        )
        .with_multipart_state(
            Arc::new(StdMutex::new(false)),
            Arc::new(StdMutex::new(false)),
            Arc::new(AtomicU64::new(0)),
        );
        let arc: SharedProvider = Arc::new(Mutex::new(Some(
            Box::new(mock) as Box<dyn crate::providers::StorageProvider>
        )));
        let caps = TransferCapabilities {
            multipart_upload: Capability::Supported,
            preferred_chunk_size: Some(10),
            multipart_threshold: 0,
            max_chunk_slots: Some(1),
            ..TransferCapabilities::default()
        };
        let built = TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 20);
        let cancel = CancellationToken::new();
        let cancel_from_progress = cancel.clone();
        let res = execute_single_file_dag(
            &built,
            arc,
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            Some(Box::new(move |sent, total| {
                if sent == total {
                    cancel_from_progress.cancel();
                }
            })),
            Arc::new(crate::transfer_dag::NoopDagObserver) as Arc<dyn DagObserver>,
            Arc::new(AtomicU64::new(20)),
            20,
            Some(cancel),
            test_checkpoint_store(dir.path()),
        )
        .await;
        let err = res.expect_err("stop after the commit progress");
        let text = err.to_string();
        assert!(!text.contains("check whether the file exists"), "{text}");
        assert!(!text.contains("Applied, not confirmed"), "{text}");
    }

    /// Run a native-multipart upload of `on_disk` bytes declared as
    /// `declared`, 10-byte parts, recording the progress updates.
    async fn multipart_progress_run(
        on_disk: &[u8],
        declared: u64,
    ) -> (Result<(), ProviderError>, Vec<(u64, u64)>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("source.bin");
        std::fs::write(&local, on_disk).expect("write source");
        let mock = SlowMockProvider::new(
            Arc::new(StdMutex::new(false)),
            Arc::new(StdMutex::new(false)),
        )
        .with_multipart_state(
            Arc::new(StdMutex::new(false)),
            Arc::new(StdMutex::new(false)),
            Arc::new(AtomicU64::new(0)),
        );
        let arc: SharedProvider = Arc::new(Mutex::new(Some(
            Box::new(mock) as Box<dyn crate::providers::StorageProvider>
        )));
        let caps = TransferCapabilities {
            multipart_upload: Capability::Supported,
            preferred_chunk_size: Some(10),
            multipart_threshold: 0,
            max_chunk_slots: Some(1),
            ..TransferCapabilities::default()
        };
        let built = TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, declared);
        assert!(built.profile.upload_parts > 1);
        let updates: Arc<StdMutex<Vec<(u64, u64)>>> = Arc::default();
        let seen = Arc::clone(&updates);
        let res = execute_single_file_dag(
            &built,
            arc,
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            Some(Box::new(move |sent, total| {
                seen.lock().unwrap().push((sent, total));
            })),
            Arc::new(crate::transfer_dag::NoopDagObserver) as Arc<dyn DagObserver>,
            Arc::new(AtomicU64::new(declared)),
            declared,
            Some(CancellationToken::new()),
            test_checkpoint_store(dir.path()),
        )
        .await;
        let updates = updates.lock().unwrap().clone();
        (res, updates)
    }

    /// #368: a fanned-out upload handed the callback to no node, so the CLI
    /// `put` and the GUI single-file upload showed nothing until the end, and
    /// not even the end. Each acknowledged part now moves the bar, and the
    /// total comes only with the commit.
    #[tokio::test]
    async fn multipart_upload_reports_each_acknowledged_part_then_the_commit() {
        let (res, updates) = multipart_progress_run(b"0123456789abcdefghijKLMNOPQRST", 30).await;
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(updates, [(0, 30), (10, 30), (20, 30), (30, 30)]);
    }

    /// A multipart upload that fails before its commit never reports the
    /// total: the bar stops on the parts the server acknowledged.
    #[tokio::test]
    async fn a_multipart_upload_that_is_not_committed_never_reports_completion() {
        // 25 bytes on disk, 20 declared: VerifyChecksum blocks the commit.
        let (res, updates) = multipart_progress_run(b"0123456789abcdefghijKLMNO", 20).await;
        assert!(res.is_err());
        assert!(updates.first() == Some(&(0, 20)), "{updates:?}");
        assert!(
            updates.iter().all(|&(sent, total)| sent < total),
            "{updates:?}"
        );
    }

    /// A native-multipart payload that fails the real VerifyChecksum node never
    /// reaches CommitTemp: the provider session is not finalized and the
    /// transfer surfaces a verification failure rather than a false success.
    #[tokio::test]
    async fn verify_failure_blocks_multipart_commit_and_visible_completion() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("source.bin");
        // 25 bytes on disk, but the caller-declared transfer size is 20: the
        // multipart layout covers only 20 bytes, so 5 source bytes would be lost.
        // VerifyChecksum catches this durable inconsistency and blocks commit.
        std::fs::write(&local, b"0123456789abcdefghijKLMNO").expect("write source"); // 25 bytes

        let multipart_completed = Arc::new(StdMutex::new(false));
        let multipart_aborted = Arc::new(StdMutex::new(false));
        let part_started = Arc::new(AtomicU64::new(0));
        let mock = SlowMockProvider::new(
            Arc::new(StdMutex::new(false)),
            Arc::new(StdMutex::new(false)),
        )
        .with_multipart_state(
            Arc::clone(&multipart_completed),
            Arc::clone(&multipart_aborted),
            Arc::clone(&part_started),
        );
        let arc: SharedProvider = Arc::new(Mutex::new(Some(
            Box::new(mock) as Box<dyn crate::providers::StorageProvider>
        )));
        let caps = TransferCapabilities {
            multipart_upload: Capability::Supported,
            preferred_chunk_size: Some(10),
            multipart_threshold: 0,
            max_chunk_slots: Some(1),
            ..TransferCapabilities::default()
        };
        let built = TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 20);
        assert_eq!(built.profile.upload_parts, 2);
        let report = Arc::new(AtomicU64::new(20));
        let observer: Arc<dyn DagObserver> = Arc::new(crate::transfer_dag::NoopDagObserver);

        let res = execute_single_file_dag(
            &built,
            arc,
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            observer,
            report,
            20,
            Some(CancellationToken::new()),
            test_checkpoint_store(dir.path()),
        )
        .await;

        assert!(
            res.is_err(),
            "verification must fail closed on a size-inconsistent payload"
        );
        let msg = res.unwrap_err().to_string().to_lowercase();
        assert!(
            msg.contains("inconsistent") || msg.contains("layout"),
            "error should be a verification failure, got: {msg}"
        );
        assert!(
            !*multipart_completed.lock().unwrap(),
            "a payload that fails verification is never committed or reported complete"
        );
    }

    /// A plain single-transfer-core upload (no multipart, no durable journal)
    /// makes no atomic-commit claim: CommitTemp finalizes nothing, so the
    /// provider's own `upload` owns the write and no multipart commit is called.
    #[tokio::test]
    async fn plain_single_file_upload_makes_no_commit_claim() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("source.bin");
        std::fs::write(&local, b"hello aeroftp").expect("write source");

        let upload_completed = Arc::new(StdMutex::new(false));
        let multipart_completed = Arc::new(StdMutex::new(false));
        let multipart_aborted = Arc::new(StdMutex::new(false));
        let part_started = Arc::new(AtomicU64::new(0));
        let mock = SlowMockProvider::new(
            Arc::new(StdMutex::new(false)),
            Arc::clone(&upload_completed),
        )
        .with_multipart_state(
            Arc::clone(&multipart_completed),
            Arc::clone(&multipart_aborted),
            Arc::clone(&part_started),
        );
        let arc: SharedProvider = Arc::new(Mutex::new(Some(
            Box::new(mock) as Box<dyn crate::providers::StorageProvider>
        )));
        // Default capabilities: no multipart, so the shape is a single
        // UploadFile core with a no-op CommitTemp.
        let caps = TransferCapabilities::default();
        let built = TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 13);
        assert_eq!(built.profile.upload_parts, 1);
        let report = Arc::new(AtomicU64::new(13));
        let observer: Arc<dyn DagObserver> = Arc::new(crate::transfer_dag::NoopDagObserver);

        let res = execute_single_file_dag(
            &built,
            arc,
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            observer,
            report,
            13,
            Some(CancellationToken::new()),
            test_checkpoint_store(dir.path()),
        )
        .await;

        assert!(res.is_ok(), "a plain upload completes: {res:?}");
        assert!(
            *upload_completed.lock().unwrap(),
            "the provider's own upload owns the write"
        );
        assert!(
            !*multipart_completed.lock().unwrap(),
            "a plain single-file path never claims a multipart commit"
        );
        assert_eq!(
            part_started.load(Ordering::SeqCst),
            0,
            "no multipart part is ever uploaded on the single-transfer-core path"
        );
    }

    /// DAG-P2-07: a successful whole-file download attests its on-disk byte
    /// total in the final metrics snapshot (logical == wire == local payload).
    #[tokio::test]
    async fn single_file_download_reports_bytes_in_final_metrics() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("out.bin");
        let mock = SlowMockProvider::new(
            Arc::new(StdMutex::new(false)),
            Arc::new(StdMutex::new(false)),
        );
        let arc: SharedProvider = Arc::new(Mutex::new(Some(
            Box::new(mock) as Box<dyn crate::providers::StorageProvider>
        )));
        let caps = TransferCapabilities::default();
        let built = TransferDagBuilder::shaped_file(TransferDirection::Download, &caps, 30);
        let report = Arc::new(AtomicU64::new(30));
        let observer = Arc::new(CollectingDagObserver::default());

        let res = execute_single_file_dag(
            &built,
            arc,
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            Arc::clone(&observer) as Arc<dyn DagObserver>,
            report,
            30,
            Some(CancellationToken::new()),
            test_checkpoint_store(dir.path()),
        )
        .await;
        assert!(res.is_ok(), "download completes: {res:?}");

        // The mock writes b"complete" (8 bytes).
        let metrics = observer.metrics();
        assert_eq!(metrics.bytes_transferred, 8);
        assert_eq!(metrics.logical_bytes, 8);
        assert_eq!(metrics.wire_bytes, 8);
        assert_eq!(metrics.local_payload_bytes, 8);
        assert!(metrics.run_nanos_total > 0, "the transfer node ran");
        assert!(metrics.slot_peak >= 1);
    }

    /// DAG-P2-07: a successful whole-file upload attests the real on-disk
    /// source size (not the caller-declared value) with no local payload
    /// materialization (local stays 0).
    #[tokio::test]
    async fn single_file_upload_reports_bytes_without_local_payload() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("source.bin");
        std::fs::write(&local, b"hello aeroftp").expect("write source"); // 13 bytes
        let mock = SlowMockProvider::new(
            Arc::new(StdMutex::new(false)),
            Arc::new(StdMutex::new(false)),
        );
        let arc: SharedProvider = Arc::new(Mutex::new(Some(
            Box::new(mock) as Box<dyn crate::providers::StorageProvider>
        )));
        let caps = TransferCapabilities::default();
        // The declared size (5) deliberately disagrees with the on-disk
        // length (13): attestation must follow the real file, not the caller.
        let built = TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 5);
        let report = Arc::new(AtomicU64::new(5));
        let observer = Arc::new(CollectingDagObserver::default());

        let res = execute_single_file_dag(
            &built,
            arc,
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            Arc::clone(&observer) as Arc<dyn DagObserver>,
            report,
            5,
            Some(CancellationToken::new()),
            test_checkpoint_store(dir.path()),
        )
        .await;
        assert!(res.is_ok(), "upload completes: {res:?}");

        let metrics = observer.metrics();
        assert_eq!(metrics.bytes_transferred, 13);
        assert_eq!(metrics.logical_bytes, 13);
        assert_eq!(metrics.wire_bytes, 13);
        assert_eq!(metrics.local_payload_bytes, 0);
    }

    /// DAG-P2-07 fix wave (10a): a cancelled single-file download attests no
    /// bytes in the final metrics snapshot: the transfer node never reached
    /// its success point, so every byte counter stays zero.
    #[tokio::test]
    async fn cancelled_single_file_download_reports_zero_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("out.bin");
        let completed = Arc::new(StdMutex::new(false));
        let mock = SlowMockProvider::new(Arc::clone(&completed), Arc::new(StdMutex::new(false)));
        let arc: SharedProvider = Arc::new(Mutex::new(Some(
            Box::new(mock) as Box<dyn crate::providers::StorageProvider>
        )));
        let caps = TransferCapabilities::default();
        let built = TransferDagBuilder::shaped_file(TransferDirection::Download, &caps, 30);
        let report = Arc::new(AtomicU64::new(30));
        let observer = Arc::new(CollectingDagObserver::default());

        let token = CancellationToken::new();
        let canceller = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            canceller.cancel();
        });

        let res = execute_single_file_dag(
            &built,
            arc,
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            Arc::clone(&observer) as Arc<dyn DagObserver>,
            report,
            30,
            Some(token),
            test_checkpoint_store(dir.path()),
        )
        .await;

        assert!(res.is_err(), "a cancelled transfer must return an error");
        assert!(!*completed.lock().unwrap());
        let metrics = observer.metrics();
        assert_eq!(metrics.bytes_transferred, 0);
        assert_eq!(metrics.logical_bytes, 0);
        assert_eq!(metrics.wire_bytes, 0);
        assert_eq!(metrics.local_payload_bytes, 0);
    }

    /// DAG-P2-07 fix wave (M4): a resumed multipart upload keeps the layout
    /// total as its logical bytes but attests on the wire only the parts it
    /// actually re-uploaded this run (receipt-backed parts contribute 0).
    #[tokio::test]
    async fn resumed_multipart_upload_attests_only_reuploaded_parts_on_the_wire() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("source.bin");
        std::fs::write(&local, b"0123456789abcdefghij").expect("write source"); // 20 bytes

        let multipart_completed = Arc::new(StdMutex::new(false));
        let multipart_aborted = Arc::new(StdMutex::new(false));
        let part_started = Arc::new(AtomicU64::new(0));
        // First run: part 2 fails deterministically after part 1's receipt is
        // durable, leaving a resumable checkpoint with one of two parts.
        let failing_parts: Arc<StdMutex<std::collections::HashSet<u32>>> =
            Arc::new(StdMutex::new(std::collections::HashSet::from([2])));
        let mock = SlowMockProvider::new(
            Arc::new(StdMutex::new(false)),
            Arc::new(StdMutex::new(false)),
        )
        .with_multipart_state(
            Arc::clone(&multipart_completed),
            Arc::clone(&multipart_aborted),
            Arc::clone(&part_started),
        )
        .with_failing_parts(Arc::clone(&failing_parts));
        let arc: SharedProvider = Arc::new(Mutex::new(Some(
            Box::new(mock) as Box<dyn crate::providers::StorageProvider>
        )));
        let caps = TransferCapabilities {
            multipart_upload: Capability::Supported,
            preferred_chunk_size: Some(10),
            multipart_threshold: 0,
            max_chunk_slots: Some(1),
            ..TransferCapabilities::default()
        };
        let built = TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 20);
        assert_eq!(built.profile.upload_parts, 2);

        let first = execute_single_file_dag(
            &built,
            Arc::clone(&arc),
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            Arc::new(crate::transfer_dag::NoopDagObserver) as Arc<dyn DagObserver>,
            Arc::new(AtomicU64::new(20)),
            20,
            Some(CancellationToken::new()),
            test_checkpoint_store(dir.path()),
        )
        .await;
        assert!(
            first.is_err(),
            "the scripted part-2 failure must stop the first run"
        );
        assert!(
            !*multipart_aborted.lock().unwrap(),
            "a durable checkpoint keeps the provider session for resume"
        );

        // Second run: no scripted failure. Part 1 is receipt-backed and skips
        // its upload; only part 2 crosses the wire.
        failing_parts.lock().unwrap().clear();
        let observer = Arc::new(CollectingDagObserver::default());
        let second = execute_single_file_dag(
            &built,
            arc,
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            Arc::clone(&observer) as Arc<dyn DagObserver>,
            Arc::new(AtomicU64::new(20)),
            20,
            Some(CancellationToken::new()),
            test_checkpoint_store(dir.path()),
        )
        .await;
        assert!(second.is_ok(), "the resumed run commits: {second:?}");

        let metrics = observer.metrics();
        assert_eq!(metrics.bytes_transferred, 20);
        assert_eq!(metrics.logical_bytes, 20);
        assert_eq!(
            metrics.wire_bytes, 10,
            "only the re-uploaded part crosses the wire on resume"
        );
        assert!(metrics.wire_bytes < metrics.logical_bytes);
        assert_eq!(metrics.local_payload_bytes, 0);
    }

    /// DAG-P2-07: a committed native-multipart upload attests the layout
    /// total at the commit node, not per part (bytes are counted once).
    #[tokio::test]
    async fn multipart_upload_reports_layout_bytes_once_at_commit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("source.bin");
        std::fs::write(&local, b"0123456789abcdefghij").expect("write source"); // 20 bytes

        let mock = SlowMockProvider::new(
            Arc::new(StdMutex::new(false)),
            Arc::new(StdMutex::new(false)),
        );
        let arc: SharedProvider = Arc::new(Mutex::new(Some(
            Box::new(mock) as Box<dyn crate::providers::StorageProvider>
        )));
        let caps = TransferCapabilities {
            multipart_upload: Capability::Supported,
            preferred_chunk_size: Some(10),
            multipart_threshold: 0,
            max_chunk_slots: Some(1),
            ..TransferCapabilities::default()
        };
        let built = TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 20);
        assert_eq!(built.profile.upload_parts, 2);
        let report = Arc::new(AtomicU64::new(20));
        let observer = Arc::new(CollectingDagObserver::default());

        let res = execute_single_file_dag(
            &built,
            arc,
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            Arc::clone(&observer) as Arc<dyn DagObserver>,
            report,
            20,
            Some(CancellationToken::new()),
            test_checkpoint_store(dir.path()),
        )
        .await;
        assert!(res.is_ok(), "multipart upload commits: {res:?}");

        let metrics = observer.metrics();
        assert_eq!(metrics.bytes_transferred, 20);
        assert_eq!(metrics.logical_bytes, 20);
        assert_eq!(metrics.wire_bytes, 20);
        assert_eq!(metrics.local_payload_bytes, 0);
    }

    #[tokio::test]
    async fn read_chunk_returns_exact_slice() {
        // The slicing helper underpins the multipart per-part disk read;
        // verify it returns the right bytes for an inner-and-tail slice.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("source.bin");
        let mut content = Vec::with_capacity(20);
        for i in 0u8..20 {
            content.push(i);
        }
        std::fs::write(&path, &content).expect("write fixture");

        let inner = crate::transfer_multipart::read_chunk(path.to_str().unwrap(), 5, 8)
            .await
            .expect("read inner");
        assert_eq!(inner, content[5..13]);

        let tail = crate::transfer_multipart::read_chunk(path.to_str().unwrap(), 16, 4)
            .await
            .expect("read tail");
        assert_eq!(tail, content[16..20]);
    }

    /// DAG-P2-07 (block C): a provider whose data path goes through the
    /// shared `send_with_retry` choke point. The single-file runner never
    /// measures anything itself; the choke point publishes the honest
    /// first-byte sample and the executor folds it at the single finalize.
    struct HttpFixtureMockProvider {
        addr: std::net::SocketAddr,
        /// What a fallback inside the provider would have read.
        carried_time: Option<String>,
    }

    impl HttpFixtureMockProvider {
        async fn get_body(&self, url: &str) -> Result<Vec<u8>, ProviderError> {
            let client = reqwest::Client::new();
            let request = client
                .get(url)
                .build()
                .map_err(|e| ProviderError::TransferFailed(e.to_string()))?;
            let response = crate::providers::send_with_retry(
                &client,
                request,
                &crate::providers::HttpRetryConfig::default(),
            )
            .await
            .map_err(|e| ProviderError::TransferFailed(e.to_string()))?;
            response
                .bytes()
                .await
                .map(|b| b.to_vec())
                .map_err(|e| ProviderError::TransferFailed(e.to_string()))
        }
    }

    #[async_trait::async_trait]
    impl crate::providers::StorageProvider for HttpFixtureMockProvider {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn take_download_time(&mut self, _source_refused: bool) -> Option<String> {
            self.carried_time.take()
        }
        fn provider_type(&self) -> crate::providers::ProviderType {
            crate::providers::ProviderType::WebDav
        }
        fn display_name(&self) -> String {
            "http-fixture-mock".into()
        }
        async fn connect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn disconnect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        fn is_connected(&self) -> bool {
            true
        }
        async fn list(
            &mut self,
            _p: &str,
        ) -> Result<Vec<crate::providers::RemoteEntry>, ProviderError> {
            Ok(vec![])
        }
        async fn pwd(&mut self) -> Result<String, ProviderError> {
            Ok("/".into())
        }
        async fn cd(&mut self, _p: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn cd_up(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn download(
            &mut self,
            _remote: &str,
            local: &str,
            _cb: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            let body = self
                .get_body(&format!("http://{}/object", self.addr))
                .await?;
            std::fs::write(local, body).map_err(ProviderError::IoError)
        }
        async fn download_to_bytes(&mut self, _remote: &str) -> Result<Vec<u8>, ProviderError> {
            self.get_body(&format!("http://{}/object", self.addr)).await
        }
        async fn upload(
            &mut self,
            _local: &str,
            _remote: &str,
            _cb: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn begin_multipart_upload(
            &mut self,
            remote_path: &str,
            _total_size: u64,
            _content_type: Option<&str>,
            _local_source_path: Option<&str>,
        ) -> Result<MultipartHandle, ProviderError> {
            Ok(MultipartHandle {
                upload_id: "fixture-upload".to_string(),
                remote_path: remote_path.to_string(),
            })
        }
        async fn upload_part(
            &mut self,
            _handle: &MultipartHandle,
            part_number: u32,
            data: Vec<u8>,
        ) -> Result<UploadedPart, ProviderError> {
            let client = reqwest::Client::new();
            let request = client
                .put(format!("http://{}/part-{part_number}", self.addr))
                .body(data)
                .build()
                .map_err(|e| ProviderError::TransferFailed(e.to_string()))?;
            let response = crate::providers::send_with_retry(
                &client,
                request,
                &crate::providers::HttpRetryConfig::default(),
            )
            .await
            .map_err(|e| ProviderError::TransferFailed(e.to_string()))?;
            if !response.status().is_success() {
                return Err(ProviderError::TransferFailed(format!(
                    "part {part_number} rejected: {}",
                    response.status()
                )));
            }
            Ok(UploadedPart {
                part_number,
                etag: format!("etag-{part_number}"),
            })
        }
        async fn complete_multipart_upload(
            &mut self,
            _handle: MultipartHandle,
            _parts: Vec<UploadedPart>,
        ) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn abort_multipart_upload(
            &mut self,
            _handle: MultipartHandle,
        ) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn mkdir(&mut self, _p: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn delete(&mut self, _p: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rmdir(&mut self, _p: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rmdir_recursive(&mut self, _p: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rename(&mut self, _f: &str, _t: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn stat(&mut self, _p: &str) -> Result<crate::providers::RemoteEntry, ProviderError> {
            Err(ProviderError::NotSupported("stat".into()))
        }
        async fn size(&mut self, _p: &str) -> Result<u64, ProviderError> {
            Ok(30)
        }
        async fn exists(&mut self, _p: &str) -> Result<bool, ProviderError> {
            Ok(true)
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("http-fixture-mock".into())
        }
    }

    /// A fallback inside the provider read another object than the listing saw,
    /// so its time goes on the file. A caller that gave no time, as `get` does,
    /// sets one after the run: the node leaves the provider's reading for it.
    #[tokio::test]
    async fn the_metadata_node_uses_the_time_a_provider_fallback_read() {
        use crate::transfer_dag::ttfb::test_fixture::{
            spawn_delayed_http_fixture, FixtureResponse,
        };
        const LISTED: &str = "2000-01-01T00:00:00Z";
        const CARRIED: &str = "2026-10-21T07:28:00Z";
        for given in [Some(LISTED.to_string()), None] {
            let addr =
                spawn_delayed_http_fixture(std::time::Duration::from_millis(1), 1, |_headers| {
                    FixtureResponse::ok("payload")
                })
                .await;
            let dir = tempfile::tempdir().expect("tempdir");
            let local = dir.path().join("out.bin");
            let arc: SharedProvider =
                Arc::new(Mutex::new(Some(Box::new(HttpFixtureMockProvider {
                    addr,
                    carried_time: Some(CARRIED.to_string()),
                })
                    as Box<dyn crate::providers::StorageProvider>)));
            let caps = TransferCapabilities::default();
            let built = TransferDagBuilder::shaped_file(TransferDirection::Download, &caps, 7);
            let res = execute_single_file_dag(
                &built,
                Arc::clone(&arc),
                "/remote.bin".to_string(),
                local.to_string_lossy().to_string(),
                given.clone(),
                None,
                Arc::new(crate::transfer_dag::NoopDagObserver),
                Arc::new(AtomicU64::new(7)),
                7,
                Some(CancellationToken::new()),
                test_checkpoint_store(dir.path()),
            )
            .await;
            assert!(res.is_ok(), "fixture download completes: {res:?}");
            let left = arc
                .lock()
                .await
                .as_mut()
                .and_then(|provider| provider.take_download_time(false));
            let written = filetime::FileTime::from_last_modification_time(
                &std::fs::metadata(&local).unwrap(),
            )
            .unix_seconds();
            assert_eq!(written, crate::parse_remote_mtime(CARRIED).unwrap());
            assert_eq!(left, None, "taken by the node");
        }
    }

    /// DAG-P2-07 (block C): the whole-file single GET runner is honestly
    /// measurable through the shared choke point: one download request
    /// reaching headers folds exactly one first-byte sample into the run
    /// metrics the observer receives at the single finalize.
    #[tokio::test]
    async fn single_file_download_folds_one_ttfb_sample_from_send_with_retry() {
        use crate::transfer_dag::ttfb::test_fixture::{
            spawn_delayed_http_fixture, FixtureResponse,
        };

        let addr = spawn_delayed_http_fixture(std::time::Duration::from_millis(50), 1, |_head| {
            FixtureResponse::ok("payload")
        })
        .await;

        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("out.bin");
        let arc: SharedProvider = Arc::new(Mutex::new(Some(Box::new(HttpFixtureMockProvider {
            addr,
            carried_time: None,
        })
            as Box<dyn crate::providers::StorageProvider>)));
        let caps = TransferCapabilities::default();
        let built = TransferDagBuilder::shaped_file(TransferDirection::Download, &caps, 7);
        let report = Arc::new(AtomicU64::new(7));
        let observer = Arc::new(CollectingDagObserver::default());

        let res = execute_single_file_dag(
            &built,
            arc,
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            Arc::clone(&observer) as Arc<dyn DagObserver>,
            report,
            7,
            Some(CancellationToken::new()),
            test_checkpoint_store(dir.path()),
        )
        .await;
        assert!(res.is_ok(), "fixture download completes: {res:?}");

        let metrics = observer.metrics();
        assert_eq!(
            metrics.ttfb_samples, 1,
            "one download request reaching headers is exactly one sample"
        );
        assert!(
            metrics.ttfb_nanos_total >= std::time::Duration::from_millis(40).as_nanos() as u64,
            "sampled TTFB {}ns below the 50ms fixture first-byte delay",
            metrics.ttfb_nanos_total
        );
    }

    /// DAG-P2-07 (block C): the multipart part path is honestly measurable
    /// through the same choke point: each `UploadPart` node PUT that reaches
    /// headers folds its own first-byte sample, so a 2-part fan-out reports
    /// exactly 2 samples.
    #[tokio::test]
    async fn multipart_upload_folds_one_ttfb_sample_per_part() {
        use crate::transfer_dag::ttfb::test_fixture::{
            spawn_delayed_http_fixture, FixtureResponse,
        };

        let addr = spawn_delayed_http_fixture(std::time::Duration::from_millis(20), 2, |_head| {
            FixtureResponse::ok("ack")
        })
        .await;

        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("source.bin");
        std::fs::write(&local, b"0123456789abcdefghij").expect("write source"); // 20 bytes

        let arc: SharedProvider = Arc::new(Mutex::new(Some(Box::new(HttpFixtureMockProvider {
            addr,
            carried_time: None,
        })
            as Box<dyn crate::providers::StorageProvider>)));
        let caps = TransferCapabilities {
            multipart_upload: Capability::Supported,
            preferred_chunk_size: Some(10),
            multipart_threshold: 0,
            max_chunk_slots: Some(1),
            ..TransferCapabilities::default()
        };
        let built = TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 20);
        assert_eq!(built.profile.upload_parts, 2);
        let report = Arc::new(AtomicU64::new(20));
        let observer = Arc::new(CollectingDagObserver::default());

        let res = execute_single_file_dag(
            &built,
            arc,
            "/remote.bin".to_string(),
            local.to_string_lossy().to_string(),
            None,
            None,
            Arc::clone(&observer) as Arc<dyn DagObserver>,
            report,
            20,
            Some(CancellationToken::new()),
            test_checkpoint_store(dir.path()),
        )
        .await;
        assert!(res.is_ok(), "multipart fixture upload commits: {res:?}");

        let metrics = observer.metrics();
        assert_eq!(
            metrics.ttfb_samples, 2,
            "two part PUTs reaching headers are exactly two samples"
        );
        assert!(
            metrics.ttfb_nanos_total >= std::time::Duration::from_millis(30).as_nanos() as u64,
            "two 20ms-delayed parts must total >= 30ms, got {}ns",
            metrics.ttfb_nanos_total
        );
    }

    #[test]
    fn with_partial_copy_note_keeps_quota_exceeded_variant_and_appends_note() {
        let note = "destination holds a partial copy";
        let annotated = with_partial_copy_note(
            ProviderError::QuotaExceeded("WebDAV 507 Insufficient Storage".to_string()),
            note,
        );
        assert!(
            matches!(&annotated, ProviderError::QuotaExceeded(m) if m.contains(note)),
            "QuotaExceeded must keep its variant and carry the partial copy note: {annotated:?}"
        );
    }

    #[test]
    fn with_partial_copy_note_keeps_ftp_refused_code_message_and_appends_note() {
        let annotated = with_partial_copy_note(
            ProviderError::FtpRefused {
                code: 550,
                during: "upload refused".to_string(),
            },
            "destination holds a partial copy",
        );
        match annotated {
            ProviderError::FtpRefused { code, during } => {
                assert_eq!(code, 550);
                assert_eq!(during, "upload refused. destination holds a partial copy");
            }
            other => panic!("FtpRefused variant was not preserved: {other:?}"),
        }
    }

    /// CodeRabbit on #1752: a partial copy keeps its variant (never a
    /// fallback) and gains the note on what the destination holds.
    #[test]
    fn with_partial_copy_note_keeps_partial_copy_variant_and_appends_note() {
        let annotated = with_partial_copy_note(
            ProviderError::PartialCopy("copied 2 of 5 objects".to_string()),
            "destination holds a partial copy",
        );
        assert!(
            matches!(&annotated, ProviderError::PartialCopy(m) if m == "copied 2 of 5 objects. destination holds a partial copy"),
            "PartialCopy must keep its variant, message and note: {annotated:?}"
        );
        assert!(!crate::copy_fallback::should_attempt_copy_fallback(
            &annotated
        ));
    }

    /// CodeRabbit on #1752: the file-by-file handle forwards the news that a
    /// stopped wait left a server job or an unfinished upload, so the end of
    /// the copy can still say so. It drops the counts, and the news that a job
    /// was accepted: that is one file of a walk which still needs the
    /// connection, so the target must stay pinned.
    #[test]
    fn the_stop_only_observer_forwards_what_a_copy_left_on_the_server() {
        #[derive(Default)]
        struct Outer {
            continues: std::sync::atomic::AtomicBool,
            upload_remains: std::sync::atomic::AtomicBool,
            counted: std::sync::atomic::AtomicUsize,
        }
        impl ServerCopyObserver for Outer {
            fn planned(&self, _: u64, _: Option<u64>) {
                self.counted
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            fn object_done(&self, _: &str, _: Option<u64>) {
                self.counted
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            fn should_stop(&self) -> bool {
                false
            }
            fn server_job_continues(&self) {
                self.continues
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            fn unfinished_upload_remains(&self) {
                self.upload_remains
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            fn server_job_accepted(&self) {
                self.counted
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let outer = Arc::new(Outer::default());
        let adapter = StopOnlyObserver(Arc::clone(&outer) as Arc<dyn ServerCopyObserver>);
        adapter.planned(3, None);
        adapter.object_done("a", None);
        adapter.server_job_accepted();
        adapter.server_job_continues();
        assert!(outer.continues.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!outer
            .upload_remains
            .load(std::sync::atomic::Ordering::SeqCst));
        adapter.unfinished_upload_remains();
        assert!(outer
            .upload_remains
            .load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(outer.counted.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn with_partial_copy_note_keeps_parallel_refused_variant_and_appends_note() {
        let annotated = with_partial_copy_note(
            ProviderError::ParallelRefused("parallel copy refused".to_string()),
            "destination holds a partial copy",
        );
        assert!(
            matches!(&annotated, ProviderError::ParallelRefused(m) if m == "parallel copy refused. destination holds a partial copy"),
            "ParallelRefused must keep its variant, message and note: {annotated:?}"
        );
    }

    #[test]
    fn with_partial_copy_note_keeps_pin_refused_variant_and_appends_note() {
        let annotated = with_partial_copy_note(
            ProviderError::PinRefused("pinned copy refused".to_string()),
            "destination holds a partial copy",
        );
        assert!(
            matches!(&annotated, ProviderError::PinRefused(m) if m == "pinned copy refused. destination holds a partial copy"),
            "PinRefused must keep its variant, message and note: {annotated:?}"
        );
    }

    #[test]
    fn with_partial_copy_note_keeps_io_error_kind_message_and_appends_note() {
        let annotated = with_partial_copy_note(
            ProviderError::IoError(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "source read failed",
            )),
            "destination holds a partial copy",
        );
        match annotated {
            ProviderError::IoError(error) => {
                assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
                assert_eq!(
                    error.to_string(),
                    "source read failed. destination holds a partial copy"
                );
            }
            other => panic!("IoError variant was not preserved: {other:?}"),
        }
    }

    /// Every step of a copy, on either way, runs where the provider's own
    /// waits (a refused request, a new login) see the Stop.
    #[tokio::test]
    async fn every_step_of_a_copy_sees_the_stop() {
        // A connection that may be gone, and one a caller holds for sure.
        let cases = [(true, false), (false, false), (false, true)]
            .into_iter()
            .flat_map(|(native, folder)| [(native, folder, false), (native, folder, true)]);
        for (native, folder, required) in cases {
            let (provider, state) = DagCopyMockProvider::new(native, None, 13);
            state.copies_as_job.store(true, Ordering::SeqCst);
            let (from, to) = if folder {
                ("/src", "/dst")
            } else {
                ("/src.bin", "/dst.bin")
            };
            if folder {
                state.dirs.lock().unwrap().insert("/src".to_string());
            }
            let handle = if required {
                CopyProviderHandle::required(Arc::new(Mutex::new(Box::new(provider))))
            } else {
                copy_handle(provider)
            };
            execute_copy_dag(
                handle,
                from.to_string(),
                to.to_string(),
                Arc::new(CollectingDagObserver::default()) as Arc<dyn DagObserver>,
            )
            .await
            .expect("copy");
            let ran = [
                state.server_copy_calls.load(Ordering::SeqCst),
                state.upload_calls.load(Ordering::SeqCst),
                state.mkdir_calls.load(Ordering::SeqCst),
            ];
            assert!(ran.iter().sum::<u64>() > 0, "{ran:?}");
            assert_eq!(*state.blind_steps.lock().unwrap(), Vec::<&str>::new());
        }
    }
}
