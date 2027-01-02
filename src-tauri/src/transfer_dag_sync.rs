// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! DAG-ENGINE phase 2: the sync-session transfer path through `execute_dag`.
//!
//! [`crate::sync::sync_tree_core`] is the shared sync engine: the MCP
//! `sync_tree` tool and the `sync_core` re-export both run through it. This
//! module is the flag-gated bridge that routes that engine through the shared
//! graph engine instead of its hand-rolled interleaved decide/perform loop.
//!
//! ## Shape of the sync graph
//!
//! A sync session has one global discovery prefix
//! (`DiscoverLocal` + `DiscoverRemote` -> `Compare`) and one per-file transfer
//! chain below `Compare` for every upload/download the plan resolved. The
//! graph is static, so the scan and the compare must finish *before* the
//! graph can be built: the discover/compare nodes are structural anchors,
//! and the real scan happens in [`execute_sync_dag`]'s planning phase.
//!
//! ## What this actually buys
//!
//! A normal sync can own independent `clone_for_transfer` workers, bounded by
//! the provider's live session ceiling and the graph's file slots. A requested
//! rsync delta sync retains the primary provider and one `DeltaBatch` in an
//! exclusive serial lane. Routing both modes through the graph buys:
//!
//! - **Parallel discovery and normal-file transfer.** The local filesystem
//!   walk overlaps the remote scan, and clone-backed providers can execute
//!   bounded whole-file nodes concurrently.
//! - **Structural uniformity** with the single-file (phase 1) and batch
//!   (phase 2) graphs: one scheduler, one observability surface, and the
//!   foundation phase 3 needs to make capability-aware nodes (server-side
//!   copy, multipart, resume, AIMD) benefit sync for free.
//! - **A provably non-mutating dry-run.** Dry-run never reaches this module:
//!   the [`crate::sync::sync_tree_core`] guard excludes it, so the dry-run
//!   plan output cannot build or execute a graph by construction.
//!
//! ## Byte-identical contract
//!
//! The per-file decisions are computed by the same pure `decide_upload` /
//! `decide_download` the legacy core uses, from the same pre-transfer scan
//! snapshots, so the plan is decision-equivalent. The real per-file I/O is
//! the same `perform_upload` / `perform_download`, holding the same single
//! delta-sync batch session across files.
//!
//! The contract is counter-based, the same precedent the phase-2 batch path
//! set: identical [`SyncReport`] counters, the same set of `on_file_*` sink
//! events (one per file), the same delta-batch session metrics, the same
//! journal format. One deliberate, documented difference: skip events are
//! emitted in the planning order up front, then the transfers, then the
//! orphan deletes; the legacy core interleaves skips with transfers in scan
//! order. Same events, same counts, grouped by phase instead of interleaved.
//!
//! ## Dry-run gate
//!
//! A dry-run sync never routes through the DAG path: the plan output must
//! be provably non-mutating, and gating on the action up front (in
//! [`should_route_sync_to_dag`]) makes that a structural guarantee rather
//! than a convention buried in the executor.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;

use crate::delta_transport::DeltaBatch;
use crate::provider_transfer_executor::compose_runtime_transfer_capabilities;
use crate::providers::{ProviderTransferExecutorKind, StorageProvider};
use crate::sync::{
    apply_sync_tree_outcome, decide_download, decide_upload, perform_download,
    perform_local_delete, perform_remote_delete, perform_upload, scan_options_for_sync,
    DeltaPolicy, FileOutcome, SyncDirection, SyncError, SyncOptions, SyncPhase, SyncProgressSink,
    SyncReport, SyncTransferSpec, SyncTreeAction,
};
use crate::sync_core::mtime::ModifyWindow;
use crate::sync_core::scan::{
    scan_local_tree_checked, scan_remote_tree_checked, LocalEntry, RemoteEntry, ScanCompleteness,
};
use async_trait::async_trait;

use crate::transfer_dag::executor::{execute_dag, DagNodeRunner, NodeFuture, NodeOutcome};
use crate::transfer_dag::graph::{TransferNode, TransferNodeKind};
use crate::transfer_dag::{
    AimdConfig, AimdController, DagObserver, DiskLeaseRequest, EngineTransferStats, FileAdmission,
    StreamingConfig, TransferBudget, TransferCapabilities, TransferDagBuilder, TransferDagMetrics,
    TransferDirection, TransferPriority, TransferWorkItem, WorkSource,
};

/// Bounded capacity of the transfer-job channel. The DAG file-slot budget is
/// the actual normal-file cap; this channel is bounded dispatch headroom.
const JOB_CHANNEL_CAPACITY: usize = 32;

/// Whether a sync call should route through the graph engine.
///
/// Dry-run is the only exit: the plan output must be provably non-mutating,
/// so a dry-run sync never builds or executes a mutating graph. Every other
/// sync call routes through [`execute_sync_dag`].
pub fn should_route_sync_to_dag(dry_run: bool) -> bool {
    !dry_run
}

/// One resolved transfer in a sync plan, in plan order.
#[derive(Clone)]
struct PlannedTransfer {
    local_access: Option<Arc<crate::sync_core::access::LocalAccessScope>>,
    rel: String,
    /// `"upload"` or `"download"`: the operation label the legacy core
    /// passes to `apply_sync_tree_outcome`.
    op: &'static str,
    total: u64,
    decision_policy: DeltaPolicy,
    expected_sha256_hex: Option<String>,
}

fn remote_sha256_hex(entry: &RemoteEntry) -> Option<String> {
    match (entry.checksum_alg.as_deref(), entry.checksum_hex.as_deref()) {
        (Some(alg), Some(hex)) if alg.eq_ignore_ascii_case("sha256") => Some(hex.to_string()),
        _ => None,
    }
}

/// Resolve all local devices before admitting the sync job. A mounted subtree
/// or a symlinked file can live on a different device from the root. Nested
/// segmented downloads reuse this lease, so their final and sibling paths must
/// already be covered. Retain only one path per device/direction, even for a
/// large plan; the governor acquires that set in its global order.
fn sync_job_disk_requests(
    local_root: &str,
    transfers: &[PlannedTransfer],
) -> Vec<DiskLeaseRequest> {
    use crate::transfer_dag::governor::DiskDeviceIdentity;
    let mut requests = std::collections::BTreeMap::new();
    let mut add = |request: DiskLeaseRequest| {
        requests
            .entry((
                DiskDeviceIdentity::for_path(&request.path),
                request.direction,
            ))
            .or_insert(request);
    };
    let scope = transfers.first().and_then(|t| t.local_access.as_deref());
    if crate::sync_core::access::authorize(scope, local_root, "").is_err() {
        return Vec::new();
    }
    add(DiskLeaseRequest::read(local_root));
    add(DiskLeaseRequest::write(local_root));
    for transfer in transfers {
        if crate::sync_core::access::authorize(
            transfer.local_access.as_deref(),
            local_root,
            &transfer.rel,
        )
        .is_err()
        {
            continue;
        }
        // Same path construction as perform_upload/perform_download.
        let path = crate::sync::join_clean(local_root, &transfer.rel);
        if transfer.op == "upload" {
            add(DiskLeaseRequest::read(path));
        } else {
            for request in crate::providers::multi_thread::download_job_disk_requests(
                std::path::Path::new(&path),
            ) {
                add(request);
            }
        }
    }
    requests.into_values().collect()
}

/// One resolved skip in a sync plan.
struct PlannedSkip {
    rel: String,
    /// `"upload"` or `"download"`: the operation label, identical to the
    /// legacy core's `apply_sync_tree_outcome` call for a skipped file.
    apply_op: &'static str,
    reason: String,
    decision_policy: DeltaPolicy,
}

/// One resolved orphan deletion in a sync plan.
struct PlannedDelete {
    rel: String,
    /// `"delete_remote"` or `"delete_local"`.
    op: &'static str,
    /// What the scan recorded, for a local file: one saved since is kept.
    seen: crate::providers::seen_local::SeenLocal,
}

/// The fully resolved plan of a sync session, computed before any transfer.
struct SyncDagPlan {
    transfers: Vec<PlannedTransfer>,
    skips: Vec<PlannedSkip>,
    deletes: Vec<PlannedDelete>,
}

/// Resolve a sync session into an ordered plan from the pre-transfer scan
/// snapshots.
///
/// This mirrors the two-pass structure of [`crate::sync::sync_tree_core`]
/// (upload pass over `locals`, download pass over `remotes`, then orphan
/// deletes) but collects the decisions instead of performing them inline.
/// The decision functions `decide_upload` / `decide_download` are pure and
/// read only the scan snapshots, so collecting the whole plan up front is
/// decision-equivalent to the legacy interleaved loop.
fn plan_sync_dag(
    locals: &[LocalEntry],
    remotes: &[RemoteEntry],
    opts: &SyncOptions,
    window: ModifyWindow,
) -> SyncDagPlan {
    use std::collections::{HashMap as Map, HashSet};

    let mut seen_local: HashSet<String> = HashSet::new();
    let mut seen_remote: HashSet<String> = HashSet::new();
    // In direction=Both, a download is suppressed only for paths the upload
    // pass actually resolved with a Copy; a plain upload Skip must not
    // suppress a later download decision.
    let mut upload_resolved_for_both: HashSet<String> = HashSet::new();
    let local_by_path: Map<&str, &LocalEntry> = locals
        .iter()
        .map(|entry| (entry.rel_path.as_str(), entry))
        .collect();
    let remote_by_path: Map<&str, &RemoteEntry> = remotes
        .iter()
        .map(|entry| (entry.rel_path.as_str(), entry))
        .collect();

    let mut transfers: Vec<PlannedTransfer> = Vec::new();
    let mut skips: Vec<PlannedSkip> = Vec::new();

    if matches!(opts.direction, SyncDirection::Upload | SyncDirection::Both) {
        for local_entry in locals {
            if !seen_local.insert(local_entry.rel_path.clone()) {
                continue;
            }
            let remote_entry = remote_by_path.get(local_entry.rel_path.as_str()).copied();
            let decision = decide_upload(
                local_entry,
                remote_entry,
                opts.delta_policy,
                opts.conflict_mode,
                window,
            );
            match decision.action {
                SyncTreeAction::Copy => {
                    if matches!(opts.direction, SyncDirection::Both) {
                        upload_resolved_for_both.insert(local_entry.rel_path.clone());
                    }
                    transfers.push(PlannedTransfer {
                        local_access: opts.scan.local_access.clone(),
                        rel: local_entry.rel_path.clone(),
                        op: "upload",
                        total: local_entry.size,
                        decision_policy: decision.decision_policy,
                        expected_sha256_hex: None,
                    });
                }
                SyncTreeAction::Skip(reason) => {
                    skips.push(PlannedSkip {
                        rel: local_entry.rel_path.clone(),
                        apply_op: "upload",
                        reason,
                        decision_policy: decision.decision_policy,
                    });
                }
            }
        }
    }

    if matches!(
        opts.direction,
        SyncDirection::Download | SyncDirection::Both
    ) {
        for remote_entry in remotes {
            if !seen_remote.insert(remote_entry.rel_path.clone()) {
                continue;
            }
            let handled_by_upload = matches!(opts.direction, SyncDirection::Both)
                && upload_resolved_for_both.contains(&remote_entry.rel_path);
            let decision = decide_download(
                remote_entry,
                local_by_path.get(remote_entry.rel_path.as_str()).copied(),
                opts.delta_policy,
                opts.conflict_mode,
                window,
                handled_by_upload,
            );
            match decision.action {
                SyncTreeAction::Copy => {
                    transfers.push(PlannedTransfer {
                        local_access: opts.scan.local_access.clone(),
                        rel: remote_entry.rel_path.clone(),
                        op: "download",
                        total: remote_entry.size,
                        decision_policy: decision.decision_policy,
                        expected_sha256_hex: remote_sha256_hex(remote_entry),
                    });
                }
                SyncTreeAction::Skip(reason) => {
                    skips.push(PlannedSkip {
                        rel: remote_entry.rel_path.clone(),
                        apply_op: "download",
                        reason,
                        decision_policy: decision.decision_policy,
                    });
                }
            }
        }
    }

    let mut deletes: Vec<PlannedDelete> = Vec::new();
    if opts.delete_orphans {
        match opts.direction {
            SyncDirection::Upload => {
                for remote_entry in remotes {
                    if !local_by_path.contains_key(remote_entry.rel_path.as_str()) {
                        deletes.push(PlannedDelete {
                            rel: remote_entry.rel_path.clone(),
                            op: "delete_remote",
                            seen: crate::providers::seen_local::SeenLocal::Absent,
                        });
                    }
                }
            }
            SyncDirection::Download => {
                for local_entry in locals {
                    if !remote_by_path.contains_key(local_entry.rel_path.as_str()) {
                        deletes.push(PlannedDelete {
                            rel: local_entry.rel_path.clone(),
                            op: "delete_local",
                            seen: local_entry.seen(),
                        });
                    }
                }
            }
            SyncDirection::Both => {}
        }
    }

    SyncDagPlan {
        transfers,
        skips,
        deletes,
    }
}

/// The session lane selected before a transfer node is dispatched.
///
/// A requested rsync delta run retains the primary provider and its one
/// `DeltaBatch` for the whole session. Normal sync runs use only independent
/// `clone_for_transfer` workers, never the primary session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncTransferLane {
    NormalPool,
    DeltaExclusive,
}

fn transfer_lane(requested_policy: DeltaPolicy) -> SyncTransferLane {
    if matches!(requested_policy, DeltaPolicy::Delta) {
        SyncTransferLane::DeltaExclusive
    } else {
        SyncTransferLane::NormalPool
    }
}

fn is_clone_backed_executor(kind: ProviderTransferExecutorKind) -> bool {
    matches!(
        kind,
        ProviderTransferExecutorKind::HttpClonePool
            | ProviderTransferExecutorKind::SftpConnectionPool
            | ProviderTransferExecutorKind::FtpConnectionPool
    )
}

/// Snapshot runtime capabilities and take ownership of normal-file workers.
///
/// The caller keeps the primary provider. Delta always uses that primary and
/// therefore deliberately receives no clone workers. For normal syncs we
/// create every worker through the existing `clone_for_transfer` contract;
/// a partial allocation is discarded and the call falls back to one primary
/// serial lane rather than overclaiming the provider's session ceiling.
async fn prepare_normal_file_workers(
    provider: &mut Box<dyn StorageProvider>,
    requested_policy: DeltaPolicy,
) -> (TransferCapabilities, Vec<Box<dyn StorageProvider>>) {
    let advertised = provider.transfer_capabilities();
    let executor_kind = provider.transfer_executor_kind();

    if matches!(requested_policy, DeltaPolicy::Delta) || !is_clone_backed_executor(executor_kind) {
        return (
            compose_runtime_transfer_capabilities(&advertised, executor_kind, false),
            Vec::new(),
        );
    }

    let ceiling = advertised
        .max_file_slots
        .unwrap_or_else(|| provider.transfer_executor_max_sessions())
        .min(provider.transfer_executor_max_sessions())
        .max(1) as usize;
    // A one-session "pool" cannot add parallelism. Keep the established
    // primary serial path in that case, avoiding a needless extra login.
    if ceiling < 2 {
        return (
            compose_runtime_transfer_capabilities(&advertised, executor_kind, false),
            Vec::new(),
        );
    }

    let mut workers = Vec::with_capacity(ceiling);
    for _ in 0..ceiling {
        match provider.clone_for_transfer() {
            Ok(worker) => workers.push(worker),
            Err(error) => {
                tracing::info!(
                    "sync normal file pool demoted to serial after clone allocation failed: {}",
                    error
                );
                for mut worker in workers {
                    let _ = worker.disconnect().await;
                }
                return (
                    compose_runtime_transfer_capabilities(&advertised, executor_kind, false),
                    Vec::new(),
                );
            }
        }
    }

    (
        compose_runtime_transfer_capabilities(&advertised, executor_kind, true),
        workers,
    )
}

/// A transfer node handing one planned file off to the ownership driver.
struct TransferJob {
    /// Index into [`SyncDagPlan::transfers`].
    transfer_index: usize,
    lane: SyncTransferLane,
    /// Resolved once the driver has performed the transfer. Carries the byte
    /// attestation for this file (zero on failure/skip) so the admitted
    /// subgraph can attest per-file byte totals (DAG-P2-07).
    ack: oneshot::Sender<SyncByteAttestation>,
}

/// Byte attestation the sync driver sends through the job ack. `logical` is
/// the user-visible operation size; `wire` is what actually crossed the
/// provider data path (the rsync delta payload when the delta path carried
/// the transfer, the full size otherwise).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SyncByteAttestation {
    logical: u64,
    wire: u64,
}

/// Byte attestation of a sync file outcome (zero for skip/failure). Logical
/// stays the user-visible `bytes`; when the rsync delta path carried the
/// transfer the wire figure is the real delta traffic (`bytes_sent` on
/// upload, `bytes_received` on download) instead of the full file size.
/// Paths without an honest wire figure fall back to the logical size.
fn sync_outcome_bytes(outcome: &FileOutcome) -> SyncByteAttestation {
    match outcome {
        FileOutcome::Uploaded {
            bytes, delta_stats, ..
        } => SyncByteAttestation {
            logical: *bytes,
            wire: delta_stats
                .as_ref()
                .map(|stats| stats.bytes_sent)
                .unwrap_or(*bytes),
        },
        FileOutcome::Downloaded {
            bytes, delta_stats, ..
        } => SyncByteAttestation {
            logical: *bytes,
            wire: delta_stats
                .as_ref()
                .map(|stats| stats.bytes_received)
                .unwrap_or(*bytes),
        },
        _ => SyncByteAttestation::default(),
    }
}

/// Build the node runner for a sync graph.
///
/// Every structural node (discover / compare / acquire / verify / preserve /
/// commit / emit) is a no-op anchor. Only the real `DownloadFile` /
/// `UploadFile` nodes carry work: each one looks up its plan index, hands a
/// [`TransferJob`] to the driver, and waits for the acknowledgement before
/// reporting completion, so the graph's `EmitProgress` terminal fires only
/// after the real transfer finished.
///
/// A node always reports [`NodeOutcome::Completed`]: a failed file is
/// recorded in the [`SyncReport`] by the driver, never on the graph, exactly
/// like the phase-2 batch path. The graph therefore never aborts mid-sync.
///
/// DAG-P2-04: production now streams per-file subgraphs through
/// [`run_one_sync_file`], which replicates this node -> job handoff for one
/// admitted transfer. This multi-file builder is retained as test scaffolding
/// that exercises the same dedup/handoff contract against a whole plan graph.
#[cfg(test)]
fn build_sync_runner(
    node_to_index: Arc<HashMap<usize, usize>>,
    transfer_dispatched: Arc<std::sync::Mutex<Vec<bool>>>,
    job_tx: mpsc::Sender<TransferJob>,
    lanes: Arc<Vec<SyncTransferLane>>,
) -> Arc<dyn DagNodeRunner> {
    Arc::new(move |node: TransferNode| -> NodeFuture {
        let node_to_index = Arc::clone(&node_to_index);
        let transfer_dispatched = Arc::clone(&transfer_dispatched);
        let job_tx = job_tx.clone();
        let lanes = Arc::clone(&lanes);
        Box::pin(async move {
            if !matches!(
                node.kind,
                TransferNodeKind::DownloadFile
                    | TransferNodeKind::UploadFile
                    | TransferNodeKind::UploadPart
            ) {
                return NodeOutcome::Completed;
            }
            let Some(&transfer_index) = node_to_index.get(&node.id) else {
                return NodeOutcome::Completed;
            };
            // Multiple `UploadPart` nodes can map to the same plan entry
            // under multipart fan-out. The sync driver's `perform_upload`
            // / `perform_download` is per-file: only the first part to win
            // the dispatch guard hands off a `TransferJob`; the others
            // become structural no-ops and let the graph drain.
            {
                let mut dispatched = transfer_dispatched.lock().expect("dispatch lock poisoned");
                if dispatched[transfer_index] {
                    return NodeOutcome::Completed;
                }
                dispatched[transfer_index] = true;
            }
            let (ack_tx, ack_rx) = oneshot::channel::<SyncByteAttestation>();
            if job_tx
                .send(TransferJob {
                    transfer_index,
                    lane: lanes[transfer_index],
                    ack: ack_tx,
                })
                .await
                .is_err()
            {
                // The driver is gone; nothing more this node can do.
                return NodeOutcome::Completed;
            }
            let _ = ack_rx.await;
            NodeOutcome::Completed
        })
    })
}

/// DAG-P2-04: state shared across every transfer of one streaming sync run.
/// Cloned (Arc) into each admitted transfer; only the per-file subgraph and its
/// dispatch guard are built per file in [`run_one_sync_file`].
struct SyncStreamContext {
    caps: TransferCapabilities,
    manager: crate::transfer_dag::TransferResourceManager,
    aimd: Arc<AimdController>,
    lane: SyncTransferLane,
}

/// A lazy [`WorkSource`] over the precomputed sync transfer plan. Yields one
/// work item per planned transfer on demand. The plan stays a plain vector —
/// allowed by the streaming contract as a plan iterator, not a full executable
/// node graph for N files.
#[cfg(test)]
struct SyncTransfersWorkSource {
    transfers: Arc<Vec<PlannedTransfer>>,
    next: usize,
}

struct GroupedSyncWorkSource {
    transfers: Arc<Vec<PlannedTransfer>>,
    groups: Arc<crate::transfer_bulk::BulkGroups>,
    next: usize,
}

#[async_trait]
impl WorkSource for GroupedSyncWorkSource {
    async fn next_item(&mut self) -> Option<TransferWorkItem> {
        let group = self.groups.get(self.next)?;
        self.next += 1;
        // The driver finds a bulk by its first planned transfer.
        let transfer = &self.transfers[group[0]];
        let size = group.iter().map(|&i| self.transfers[i].total).sum();
        let direction = if transfer.op == "upload" {
            TransferDirection::Upload
        } else {
            TransferDirection::Download
        };
        Some(TransferWorkItem::new(
            transfer.rel.clone(),
            group[0],
            size,
            direction,
        ))
    }
    fn known_total(&self) -> Option<usize> {
        Some(self.groups.len())
    }
}

fn sync_bulk_groups(
    transfers: &[PlannedTransfer],
    caps: &TransferCapabilities,
    local_root: &str,
    remote_root: &str,
    policy: DeltaPolicy,
    ec: bool,
) -> crate::transfer_bulk::BulkGroups {
    use crate::transfer_domain::TransferEntry;
    let entries: Vec<_> = transfers
        .iter()
        .enumerate()
        .map(|(index, t)| TransferEntry {
            id: index.to_string(),
            display_name: t.rel.clone(),
            local_path: crate::sync::join_clean(local_root, &t.rel),
            remote_path: format!("{}/{}", remote_root.trim_end_matches('/'), t.rel),
            size: t.total,
            modified: None,
        })
        .collect();
    crate::transfer_bulk::plan_groups_by_key(&entries, |entry| {
        let transfer = &transfers[entry.id.parse::<usize>().ok()?];
        if matches!(policy, DeltaPolicy::Delta)
            || caps.session_pool.is_available()
            || ec
            || transfer.expected_sha256_hex.is_some()
            || crate::sync::validate_relative_path(&transfer.rel).is_err()
        {
            return None;
        }
        let upload = transfer.op == "upload";
        let cap = if upload {
            caps.bulk_upload
        } else {
            caps.bulk_download
        };
        if cap != crate::transfer_dag::Capability::Supported
            || (if upload {
                caps.resume_upload
            } else {
                caps.resume_download
            })
            .is_available()
        {
            return None;
        }
        crate::transfer_bulk::group_key(entry, upload).map(|key| format!("{}:{key}", transfer.op))
    })
}

/// Called only for an explicitly admitted group on the primary serial lane.
/// EC/checksum/delta work retains the established per-file path. Dropping the
/// enclosing sync drops the owned native process and its staging directory.
/// `None` asks the driver to run that transfer on the per-file path: the item
/// never reached the wire, or failed there for a transient reason.
fn refused_bulk_members(
    transfers: &[&PlannedTransfer],
    local_root: &str,
) -> Option<Vec<Option<FileOutcome>>> {
    let results: Vec<_> = transfers
        .iter()
        .map(|t| {
            crate::sync_core::access::authorize(t.local_access.as_deref(), local_root, &t.rel)
                .and_then(|()| {
                    if t.op != "download" {
                        return Ok(());
                    }
                    // A file saved after the scan is kept.
                    let local_path = crate::sync::join_clean(local_root, &t.rel);
                    crate::providers::seen_local::check(std::path::Path::new(&local_path))
                        .map_err(|kept| kept.to_string())
                })
                .err()
                .map(|error| FileOutcome::Failed { error })
        })
        .collect();
    results.iter().any(Option::is_some).then_some(results)
}

async fn perform_sync_bulk(
    provider: &mut Box<dyn StorageProvider>,
    transfers: &[&PlannedTransfer],
    local_root: &str,
    remote_root: &str,
    sink: &mut dyn SyncProgressSink,
) -> Vec<Option<FileOutcome>> {
    use crate::transfer_bulk::{bulk_item, settle_bulk_outcome, BulkSettlement};
    if let Some(refused) = refused_bulk_members(transfers, local_root) {
        return refused;
    }
    let upload = transfers[0].op == "upload";
    let items: Vec<_> = transfers
        .iter()
        .map(|t| {
            bulk_item(
                &crate::sync::join_clean(local_root, &t.rel),
                &format!("{}/{}", remote_root.trim_end_matches('/'), t.rel),
                t.total,
            )
        })
        .collect();
    for transfer in transfers {
        sink.on_file_start(
            &transfer.rel,
            transfer.total,
            transfer.op,
            transfer.decision_policy,
        );
    }
    if upload {
        if let Some(parent) = crate::providers::bulk::remote_parent(&items[0].remote_path) {
            for path in crate::sync::remote_dir_chain(parent) {
                if let Some(refused) = refused_bulk_members(transfers, local_root) {
                    return refused;
                }
                let _ = provider.mkdir(&path).await;
            }
        }
    }
    if let Some(refused) = refused_bulk_members(transfers, local_root) {
        return refused;
    }
    // Keep only the latest trustworthy sample per file; this remains bounded
    // by MAX_BULK_FILES even if a future adapter streams many progress updates.
    let samples = Arc::new(std::sync::Mutex::new(vec![None; items.len()]));
    let observed = Arc::clone(&samples);
    let callback = Some(Box::new(move |index, sent, total| {
        if let Some(sample) = observed
            .lock()
            .expect("bulk sync progress poisoned")
            .get_mut(index)
        {
            *sample = Some((sent, total));
        }
    }) as crate::providers::bulk::BulkProgress);
    let result = if upload {
        provider.upload_bulk(&items, callback).await
    } else {
        provider.download_bulk(&items, callback).await
    };
    let results = match result {
        Ok(results) if results.len() == items.len() => results,
        Ok(_) => crate::providers::bulk::uncertain_items(
            items.len(),
            "Bulk sync returned incomplete outcomes; destination state unknown",
        ),
        // The call was refused before any file reached the wire: a transport
        // failure sends every file to the single-file path, as it does for a
        // file the bulk lost the same way; any other refusal is final.
        Err(error) if crate::providers::bulk::error_goes_back_to_single_file(&error) => {
            return refused_bulk_members(transfers, local_root)
                .unwrap_or_else(|| transfers.iter().map(|_| None).collect());
        }
        Err(error) => {
            return transfers
                .iter()
                .map(|_| {
                    Some(FileOutcome::Failed {
                        error: error.to_string(),
                    })
                })
                .collect()
        }
    };
    transfers
        .iter()
        .zip(&items)
        .zip(results)
        .enumerate()
        .map(|(index, ((transfer, item), result))| {
            if let Some((sent, total)) = samples.lock().expect("bulk sync progress poisoned")[index]
            {
                sink.on_file_progress(&transfer.rel, sent, total);
            }
            if let Err(error) = crate::sync_core::access::authorize(
                transfer.local_access.as_deref(),
                local_root,
                &transfer.rel,
            ) {
                return Some(FileOutcome::Failed { error });
            }
            match settle_bulk_outcome(result, &item.local_path) {
                BulkSettlement::Done if upload => Some(FileOutcome::Uploaded {
                    bytes: transfer.total,
                    delta_stats: None,
                    fallback_reason: None,
                    ec_status: None,
                }),
                BulkSettlement::Done => Some(FileOutcome::Downloaded {
                    bytes: transfer.total,
                    delta_stats: None,
                    fallback_reason: None,
                    ec_status: None,
                }),
                BulkSettlement::SingleFile => None,
                BulkSettlement::Failed(failure) => Some(FileOutcome::Failed {
                    error: failure.message,
                }),
            }
        })
        .collect()
}

#[async_trait]
#[cfg(test)]
impl WorkSource for SyncTransfersWorkSource {
    async fn next_item(&mut self) -> Option<TransferWorkItem> {
        let index = self.next;
        let transfer = self.transfers.get(index)?;
        self.next += 1;
        let direction = match transfer.op {
            "upload" => TransferDirection::Upload,
            _ => TransferDirection::Download,
        };
        Some(TransferWorkItem::new(
            transfer.rel.clone(),
            index,
            transfer.total,
            direction,
        ))
    }

    fn known_total(&self) -> Option<usize> {
        Some(self.transfers.len())
    }
}

/// Execute one admitted sync transfer: expand its shaped subgraph, hand the
/// transfer off to the ownership driver exactly once, and drop the subgraph
/// when done.
///
/// The transfer-core nodes dedup through a per-file guard, so a multipart-shaped
/// upload still hands off a single [`TransferJob`] and its remaining
/// `UploadPart` nodes drain as structural no-ops — the same per-file
/// `perform_upload` / `perform_download` contract as before. Node permits, AIMD,
/// and observers stay on real nodes via [`execute_dag`]; the real per-file I/O,
/// the bounded worker pool, and the exclusive delta lane stay in
/// [`drive_sync_transfers`].
///
/// Returns this file's metrics (executor timing plus the driver-attested byte
/// totals from the job ack) so the streaming frontier folds them into the
/// job-level total (DAG-P2-07).
async fn run_one_sync_file(
    item: TransferWorkItem,
    mut admission: FileAdmission,
    ctx: Arc<SyncStreamContext>,
    job_tx: mpsc::Sender<TransferJob>,
) -> TransferDagMetrics {
    let shaped = TransferDagBuilder::shaped_file(item.direction, &ctx.caps, item.size);
    admission.materialize_nodes(shaped.dag.nodes().len());

    let transfer_index = item.index;
    let lane = ctx.lane;
    let dispatched = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Byte attestation from the driver through the job ack (zero until then).
    let acked_logical = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let acked_wire = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let acked_logical_out = Arc::clone(&acked_logical);
    let acked_wire_out = Arc::clone(&acked_wire);

    let runner: Arc<dyn DagNodeRunner> = Arc::new(move |node: TransferNode| -> NodeFuture {
        let job_tx = job_tx.clone();
        let dispatched = Arc::clone(&dispatched);
        let acked_logical = Arc::clone(&acked_logical);
        let acked_wire = Arc::clone(&acked_wire);
        Box::pin(async move {
            if !matches!(
                node.kind,
                TransferNodeKind::DownloadFile
                    | TransferNodeKind::UploadFile
                    | TransferNodeKind::UploadPart
            ) {
                return NodeOutcome::Completed;
            }
            // Per-file dedup: only the first transfer-core node hands off a job;
            // multipart parts become structural no-ops so the graph drains.
            if dispatched.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return NodeOutcome::Completed;
            }
            let (ack_tx, ack_rx) = oneshot::channel::<SyncByteAttestation>();
            if job_tx
                .send(TransferJob {
                    transfer_index,
                    lane,
                    ack: ack_tx,
                })
                .await
                .is_err()
            {
                // The driver is gone; nothing more this node can do.
                return NodeOutcome::Completed;
            }
            if let Ok(attestation) = ack_rx.await {
                acked_logical.store(attestation.logical, std::sync::atomic::Ordering::SeqCst);
                acked_wire.store(attestation.wire, std::sync::atomic::Ordering::SeqCst);
            }
            NodeOutcome::Completed
        })
    });

    let observer = Arc::new(crate::transfer_dag::observer::CollectingDagObserver::default());
    let mut metrics = match execute_dag(
        &shaped.dag,
        &ctx.manager,
        runner,
        Arc::clone(&observer) as Arc<dyn DagObserver>,
        Some(Arc::clone(&ctx.aimd)),
    )
    .await
    {
        Ok(summary) => summary.metrics,
        Err(error) => {
            tracing::warn!("Sync transfer file graph stopped early: {}", error);
            // The executor's single finalize still ran for a graph that
            // entered the scheduling loop: keep the partial wait/run/slot_peak
            // the file measured instead of dropping them with its bytes.
            observer.metrics()
        }
    };

    // Fold driver-attested bytes into the executor's timing metrics. Logical
    // is the user-visible size; wire is the real delta payload when the rsync
    // delta path carried the transfer, the logical size otherwise. Local
    // payload semantics are directional (a download materializes the whole
    // object locally).
    let logical = acked_logical_out.load(std::sync::atomic::Ordering::SeqCst);
    let wire = acked_wire_out.load(std::sync::atomic::Ordering::SeqCst);
    metrics.logical_bytes = metrics.logical_bytes.saturating_add(logical);
    metrics.wire_bytes = metrics.wire_bytes.saturating_add(wire);
    if item.direction == TransferDirection::Download {
        metrics.local_payload_bytes = metrics.local_payload_bytes.saturating_add(logical);
    }
    metrics.bytes_transferred = metrics.bytes_transferred.saturating_add(logical);
    metrics
}

/// Progress produced by an independent normal-file worker.
///
/// Workers never borrow the session's caller-owned sink. They record events
/// and return them to the ownership driver, which is the only code that calls
/// the real sink and aggregates the report. This keeps callback ordering
/// coherent when files complete out of plan order.
enum RecordedProgress {
    Start {
        rel: String,
        total: u64,
        op: &'static str,
        decision_policy: DeltaPolicy,
    },
    Progress {
        rel: String,
        sent: u64,
        total: u64,
    },
}

struct RecordingProgressSink {
    events: Vec<RecordedProgress>,
    last_progress: HashMap<String, Instant>,
}

impl RecordingProgressSink {
    fn replay(self, sink: &mut dyn SyncProgressSink) {
        for event in self.events {
            match event {
                RecordedProgress::Start {
                    rel,
                    total,
                    op,
                    decision_policy,
                } => sink.on_file_start(&rel, total, op, decision_policy),
                RecordedProgress::Progress { rel, sent, total } => {
                    sink.on_file_progress(&rel, sent, total)
                }
            }
        }
    }
}

impl SyncProgressSink for RecordingProgressSink {
    fn on_phase(&mut self, _phase: SyncPhase) {}

    fn on_file_start(
        &mut self,
        rel: &str,
        total: u64,
        op: &'static str,
        decision_policy: DeltaPolicy,
    ) {
        self.events.push(RecordedProgress::Start {
            rel: rel.to_string(),
            total,
            op,
            decision_policy,
        });
    }

    fn on_file_progress(&mut self, rel: &str, sent: u64, total: u64) {
        // Preserve the P0-08 upper bound even before the caller's own
        // throttling sink sees a worker's replayed events. A terminal update
        // is always retained so a completed file cannot look stalled.
        let now = Instant::now();
        let emit = sent >= total
            || self
                .last_progress
                .get(rel)
                .is_none_or(|last| now.duration_since(*last).as_millis() >= 100);
        if emit {
            self.last_progress.insert(rel.to_string(), now);
            self.events.push(RecordedProgress::Progress {
                rel: rel.to_string(),
                sent,
                total,
            });
        }
    }

    fn on_file_done(&mut self, _rel: &str, _outcome: &FileOutcome) {}
}

struct NormalWorkerCompletion {
    worker: Box<dyn StorageProvider>,
    job: TransferJob,
    outcome: FileOutcome,
    progress: RecordingProgressSink,
}

#[allow(clippy::too_many_arguments)]
async fn perform_sync_transfer(
    provider: &mut Box<dyn StorageProvider>,
    delta_batch: &mut Option<Box<dyn DeltaBatch>>,
    transfer: &PlannedTransfer,
    local_root: &str,
    remote_root: &str,
    download_segments: u32,
    requested_policy: DeltaPolicy,
    sink: &mut dyn SyncProgressSink,
    error_correction: &crate::sync::SyncErrorCorrectionOptions,
) -> FileOutcome {
    let spec = SyncTransferSpec {
        local_access: transfer.local_access.as_deref(),
        rel: &transfer.rel,
        total: transfer.total,
        decision_policy: transfer.decision_policy,
        requested_policy,
    };
    match transfer.op {
        "upload" => {
            perform_upload(
                provider,
                local_root,
                remote_root,
                spec,
                false,
                sink,
                delta_batch,
                error_correction,
            )
            .await
        }
        _ => {
            perform_download(
                provider,
                local_root,
                remote_root,
                spec,
                download_segments,
                false,
                sink,
                delta_batch,
                transfer.expected_sha256_hex.as_deref(),
                error_correction,
            )
            .await
        }
    }
}

/// Transfers running right now and the most that ran together. Counted around
/// `perform_sync_transfer` itself: a finished clone task stays in the
/// `JoinSet` until the driver joins it, so `JoinSet::len()` can count a
/// transfer that already ended beside one that just started.
#[derive(Default)]
struct RunningTransfers {
    now: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
}

impl RunningTransfers {
    fn enter(self: &Arc<Self>) -> RunningTransferGuard {
        use std::sync::atomic::Ordering;
        let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        RunningTransferGuard(Arc::clone(self))
    }

    fn peak(&self) -> u32 {
        let peak = self.peak.load(std::sync::atomic::Ordering::SeqCst);
        u32::try_from(peak).unwrap_or(u32::MAX)
    }
}

struct RunningTransferGuard(Arc<RunningTransfers>);

impl Drop for RunningTransferGuard {
    fn drop(&mut self) {
        self.0.now.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_normal_worker(
    workers: &mut VecDeque<Box<dyn StorageProvider>>,
    jobs: &mut JoinSet<NormalWorkerCompletion>,
    running: &Arc<RunningTransfers>,
    job: TransferJob,
    transfer: PlannedTransfer,
    local_root: String,
    remote_root: String,
    download_segments: u32,
    requested_policy: DeltaPolicy,
    error_correction: crate::sync::SyncErrorCorrectionOptions,
) {
    let mut worker = workers
        .pop_front()
        .expect("normal worker dispatch must have a clone lease");
    let running = Arc::clone(running);
    // The sync driver already holds one job for the whole tree. A segmented
    // file on this worker joins that job instead of taking a slot the driver
    // does not release until every file has finished.
    let inherited_job = crate::transfer_dag::governor::current_job_share();
    jobs.spawn(async move {
        let _inherited_job = inherited_job.map(|share| share.enter());
        let mut progress = RecordingProgressSink {
            events: Vec::new(),
            last_progress: HashMap::new(),
        };
        let mut no_delta_batch = None;
        let _running = running.enter();
        let outcome = perform_sync_transfer(
            &mut worker,
            &mut no_delta_batch,
            &transfer,
            &local_root,
            &remote_root,
            download_segments,
            requested_policy,
            &mut progress,
            &error_correction,
        )
        .await;
        NormalWorkerCompletion {
            worker,
            job,
            outcome,
            progress,
        }
    });
}

/// Drain transfer jobs while retaining explicit session ownership.
///
/// Normal files receive one independent clone worker each and are bounded by
/// both the graph's file slots and the worker vector. Delta files never leave
/// this driver: they retain the primary provider plus its one `DeltaBatch`, so
/// no two delta operations can overlap. Report aggregation and calls to the
/// caller-owned progress sink remain here, after each worker returns.
///
/// Returns the most transfers that ran at once, clone workers and the primary
/// session together, counted around each transfer (`RunningTransfers`). That
/// is the job's real file concurrency; the frontier's fold of per-file
/// subgraphs cannot see it.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn drive_sync_transfers(
    job_rx: mpsc::Receiver<TransferJob>,
    provider: &mut Box<dyn StorageProvider>,
    delta_batch: &mut Option<Box<dyn DeltaBatch>>,
    report: &mut SyncReport,
    sink: &mut dyn SyncProgressSink,
    transfers: &[PlannedTransfer],
    local_root: &str,
    remote_root: &str,
    download_segments: u32,
    requested_policy: DeltaPolicy,
    error_correction: &crate::sync::SyncErrorCorrectionOptions,
    normal_workers: Vec<Box<dyn StorageProvider>>,
) -> u32 {
    drive_sync_transfers_with_bulk(
        job_rx,
        provider,
        delta_batch,
        report,
        sink,
        transfers,
        local_root,
        remote_root,
        download_segments,
        requested_policy,
        error_correction,
        normal_workers,
        &[],
        &mut None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn drive_sync_transfers_with_bulk(
    mut job_rx: mpsc::Receiver<TransferJob>,
    provider: &mut Box<dyn StorageProvider>,
    delta_batch: &mut Option<Box<dyn DeltaBatch>>,
    report: &mut SyncReport,
    sink: &mut dyn SyncProgressSink,
    transfers: &[PlannedTransfer],
    local_root: &str,
    remote_root: &str,
    download_segments: u32,
    requested_policy: DeltaPolicy,
    error_correction: &crate::sync::SyncErrorCorrectionOptions,
    normal_workers: Vec<Box<dyn StorageProvider>>,
    bulk_groups: &[Vec<usize>],
    refused: &mut Option<String>,
) -> u32 {
    let bulk_by_first: std::collections::HashMap<usize, &Vec<usize>> = bulk_groups
        .iter()
        .filter(|group| group.len() > 1)
        .map(|group| (group[0], group))
        .collect();
    let mut workers = VecDeque::from(normal_workers);
    let mut normal_jobs = JoinSet::new();
    let mut pending_normals: VecDeque<TransferJob> = VecDeque::new();
    let mut channel_closed = false;
    let running = Arc::new(RunningTransfers::default());

    loop {
        // A refused delta login stops the run: what is queued is not started.
        if let Some(refusal) = refused.as_deref() {
            while let Some(job) = pending_normals.pop_front() {
                let transfer = &transfers[job.transfer_index];
                apply_sync_tree_outcome(
                    report,
                    &transfer.rel,
                    transfer.op,
                    stopped_outcome(refusal),
                    transfer.decision_policy,
                    sink,
                );
                let _ = job.ack.send(SyncByteAttestation::default());
            }
        }
        while refused.is_none() && !workers.is_empty() {
            let Some(job) = pending_normals.pop_front() else {
                break;
            };
            let transfer = transfers[job.transfer_index].clone();
            spawn_normal_worker(
                &mut workers,
                &mut normal_jobs,
                &running,
                job,
                transfer,
                local_root.to_string(),
                remote_root.to_string(),
                download_segments,
                requested_policy,
                error_correction.clone(),
            );
        }

        if channel_closed && normal_jobs.is_empty() && pending_normals.is_empty() {
            break;
        }

        tokio::select! {
            joined = normal_jobs.join_next(), if !normal_jobs.is_empty() => {
                match joined.expect("normal worker set is non-empty") {
                    Ok(completion) => {
                        workers.push_back(completion.worker);
                        completion.progress.replay(sink);
                        let transfer = &transfers[completion.job.transfer_index];
                        // A transfer in flight when the run stopped ends and
                        // is reported as it ended.
                        if refused.is_none() {
                            *refused = delta_login_refusal(&completion.outcome);
                        }
                        let attestation = sync_outcome_bytes(&completion.outcome);
                        apply_sync_tree_outcome(
                            report,
                            &transfer.rel,
                            transfer.op,
                            completion.outcome,
                            transfer.decision_policy,
                            sink,
                        );
                        let _ = completion.job.ack.send(attestation);
                    }
                    Err(error) => {
                        // A provider worker panic is an executor fault, just
                        // like a panic in the legacy serial driver. Log it
                        // rather than fabricating a successful completion.
                        tracing::error!("sync normal worker task stopped: {}", error);
                    }
                }
            }
            received = job_rx.recv(), if !channel_closed => {
                match received {
                    Some(job) if refused.is_some() => {
                        let transfer = &transfers[job.transfer_index];
                        let outcome = stopped_outcome(refused.as_deref().unwrap_or_default());
                        apply_sync_tree_outcome(report, &transfer.rel, transfer.op, outcome, transfer.decision_policy, sink);
                        let _ = job.ack.send(SyncByteAttestation::default());
                    }
                    Some(job) if matches!(job.lane, SyncTransferLane::NormalPool) && !workers.is_empty() => {
                        let transfer = transfers[job.transfer_index].clone();
                        spawn_normal_worker(
                            &mut workers,
                            &mut normal_jobs,
                            &running,
                            job,
                            transfer,
                            local_root.to_string(),
                            remote_root.to_string(),
                            download_segments,
                            requested_policy,
                            error_correction.clone(),
                        );
                    }
                    Some(job) if matches!(job.lane, SyncTransferLane::NormalPool) && normal_jobs.is_empty() => {
                        // A native bulk consumes only the explicitly admitted
                        // range, with one primary session and one graph ack.
                        if let Some(group) = bulk_by_first.get(&job.transfer_index) {
                            let members: Vec<&PlannedTransfer> = group.iter().map(|&i| &transfers[i]).collect();
                            let primary_running = running.enter();
                            let outcomes = if refused.is_some() {
                                members.iter().map(|_| None).collect()
                            } else {
                                perform_sync_bulk(provider, &members, local_root, remote_root, sink).await
                            };
                            let mut attestation = SyncByteAttestation::default();
                            for (transfer, outcome) in members.into_iter().zip(outcomes) {
                                let outcome = match outcome {
                                    Some(outcome) => outcome,
                                    None => perform_unless_refused(
                                        refused,
                                        provider,
                                        delta_batch,
                                        transfer,
                                        local_root,
                                        remote_root,
                                        download_segments,
                                        requested_policy,
                                        sink,
                                        error_correction,
                                    ).await,
                                };
                                let bytes = sync_outcome_bytes(&outcome);
                                attestation.logical += bytes.logical;
                                attestation.wire += bytes.wire;
                                apply_sync_tree_outcome(report, &transfer.rel, transfer.op, outcome, transfer.decision_policy, sink);
                            }
                            drop(primary_running);
                            let _ = job.ack.send(attestation);
                            continue;
                        }
                        // No honest clone pool was available. Reuse the
                        // primary session exactly as the former serial driver.
                        let transfer = &transfers[job.transfer_index];
                        let primary_running = running.enter();
                        let outcome = perform_unless_refused(
                            refused,
                            provider,
                            delta_batch,
                            transfer,
                            local_root,
                            remote_root,
                            download_segments,
                            requested_policy,
                            sink,
                            error_correction,
                        ).await;
                        drop(primary_running);
                        let attestation = sync_outcome_bytes(&outcome);
                        apply_sync_tree_outcome(report, &transfer.rel, transfer.op, outcome, transfer.decision_policy, sink);
                        let _ = job.ack.send(attestation);
                    }
                    Some(job) if matches!(job.lane, SyncTransferLane::NormalPool) => {
                        pending_normals.push_back(job);
                    }
                    Some(job) => {
                        // Delta retains the primary provider and the one
                        // session-backed batch. This branch is deliberately
                        // awaited in the driver, making the lane serial even
                        // when normal clone tasks are in flight.
                        let transfer = &transfers[job.transfer_index];
                        let primary_running = running.enter();
                        let outcome = perform_unless_refused(
                            refused,
                            provider,
                            delta_batch,
                            transfer,
                            local_root,
                            remote_root,
                            download_segments,
                            requested_policy,
                            sink,
                            error_correction,
                        ).await;
                        drop(primary_running);
                        let attestation = sync_outcome_bytes(&outcome);
                        apply_sync_tree_outcome(report, &transfer.rel, transfer.op, outcome, transfer.decision_policy, sink);
                        let _ = job.ack.send(attestation);
                    }
                    None => channel_closed = true,
                }
            }
        }
    }
    running.peak()
}

/// The outcome of a transfer the run did not start: the delta login was
/// refused before it (CodeRabbit review 5907590915, the complement of
/// 4575991598).
fn stopped_outcome(refusal: &str) -> FileOutcome {
    FileOutcome::Failed {
        error: format!("sync stopped, the delta login was refused: {refusal}"),
    }
}

/// The refusal a transfer's outcome reports, when its delta login was
/// refused (by the refusal's kind, `rsync_over_ssh::is_login_refusal`): the
/// failures `sync::perform_upload` and `sync::perform_download` write for a
/// delta hard rejection. Any other failure, a protocol fault included,
/// stays the file's own.
fn delta_login_refusal(outcome: &FileOutcome) -> Option<String> {
    let FileOutcome::Failed { error } = outcome else {
        return None;
    };
    let rejection = error
        .strip_prefix("delta batch hard rejection: ")
        .or_else(|| error.strip_prefix("delta hard rejection: "))?;
    crate::rsync_over_ssh::is_login_refusal(rejection).then(|| rejection.to_string())
}

/// [`perform_sync_transfer`], unless the run stopped on a refused delta
/// login; a refusal this transfer meets stops it from here on.
#[allow(clippy::too_many_arguments)]
async fn perform_unless_refused(
    refused: &mut Option<String>,
    provider: &mut Box<dyn StorageProvider>,
    delta_batch: &mut Option<Box<dyn DeltaBatch>>,
    transfer: &PlannedTransfer,
    local_root: &str,
    remote_root: &str,
    download_segments: u32,
    requested_policy: DeltaPolicy,
    sink: &mut dyn SyncProgressSink,
    error_correction: &crate::sync::SyncErrorCorrectionOptions,
) -> FileOutcome {
    if let Some(refusal) = refused.as_deref() {
        return stopped_outcome(refusal);
    }
    let outcome = perform_sync_transfer(
        provider,
        delta_batch,
        transfer,
        local_root,
        remote_root,
        download_segments,
        requested_policy,
        sink,
        error_correction,
    )
    .await;
    *refused = delta_login_refusal(&outcome);
    outcome
}

/// Run a full sync session through the graph engine.
///
/// DAG-P2-06: the single construction point for the sync whole-file AIMD
/// controller. It binds learned tuning to `endpoint` under the
/// [`crate::transfer_dag::AdaptiveWorkload::BatchSyncFile`] shape, the same
/// workload key batch uses, so both whole-file surfaces to one endpoint share a
/// learned safe target. The registry is a parameter so the wire-level test can
/// inject a fresh instance and assert the key this site records under.
fn sync_aimd_controller(
    budget: &crate::transfer_dag::TransferBudget,
    provider_type: crate::providers::ProviderType,
    endpoint: crate::transfer_dag::EndpointIdentity,
    registry: Arc<crate::transfer_dag::AdaptiveProfileRegistry>,
    config: AimdConfig,
) -> Arc<AimdController> {
    use crate::transfer_dag::{AdaptiveProfileKey, AdaptiveWorkload};
    Arc::new(AimdController::from_budget_for_profile(
        budget,
        Some(provider_type),
        AdaptiveProfileKey::new(endpoint, AdaptiveWorkload::BatchSyncFile),
        registry,
        config,
    ))
}

/// A drop-in replacement for [`crate::sync::sync_tree_core`]: same arguments,
/// same [`SyncReport`]. Reached for every non-dry-run sync; only a dry-run
/// sync diverts to the legacy interleaved path (kept exclusively for the
/// plan-output guarantee, see [`should_route_sync_to_dag`]).
pub async fn execute_sync_dag(
    provider: &mut Box<dyn StorageProvider>,
    local_root: &str,
    remote_root: &str,
    opts: &SyncOptions,
    sink: &mut dyn SyncProgressSink,
) -> SyncReport {
    if let Some(report) = crate::sync::restricted_sync_refusal(opts, local_root) {
        return report;
    }
    let start = Instant::now();
    let resolved_segments = crate::transfer_settings::resolve_download_segments(
        &opts.download_segments,
        Some(crate::transfer_settings::download_segments_preference_for(
            provider.provider_type(),
        )),
    );
    tracing::info!("sync DAG download streams requested: {}", resolved_segments);
    // DAG-P2-07 (block E): bracket the whole sync job with a process resource
    // sample; `None` off Linux or when `/proc` is unreadable, never fabricated.
    let resource_guard = crate::proc_stats::ResourceSampleGuard::begin();
    // DAG-P2-07 (block E): the job-level DAG metrics folded by the streaming
    // frontier, captured out of the transfers block below so the single
    // engine-stats source can be built once at job end.
    let mut job_metrics: Option<TransferDagMetrics> = None;

    // Phase 1: Scanning. The local filesystem walk runs on a blocking thread
    // while the network-bound remote scan runs on the provider, so the two
    // overlap instead of running back to back.
    sink.on_phase(SyncPhase::Scanning);
    let scan = scan_options_for_sync(opts);
    let local_handle = {
        let root = local_root.to_string();
        let scan_opts = scan.clone();
        tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            tests::panic_if_local_scan_is_rigged(&root);
            scan_local_tree_checked(&root, &scan_opts)
        })
    };
    let (mut remotes, remote_scan, mut remote_boundaries) =
        scan_remote_tree_checked(provider, remote_root, &scan).await;
    // `scan_local_tree_checked` never fails: it returns what it saw with its
    // completeness and boundaries, so the only way the join returns `Err` is a
    // panic inside the blocking thread. `.unwrap_or_default()` would silently
    // turn that panic into an empty local listing, which then drives a "no
    // uploads needed" decision through the planner: the run would report
    // success while the local side was never scanned. Surface the panic as a
    // hard `SyncError` on the report so the caller sees the failure, and refuse
    // the run: with no local listing every local file reads as missing, so a
    // download would copy over files it never compared. The local scan is a gap
    // with no name, which the refusal below turns into an empty plan
    // (CLAUDE-AV-B3-01).
    let (mut locals, local_scan, mut local_boundaries, local_scan_panic) = match local_handle.await
    {
        Ok((entries, completeness, boundaries)) => (entries, completeness, boundaries, None),
        Err(join_err) => {
            eprintln!("[execute_sync_dag] local scan task failed: {}", join_err);
            (
                Vec::new(),
                ScanCompleteness {
                    list_errors: 1,
                    truncated: false,
                },
                crate::sync_core::ScanBoundaries {
                    unbounded: Some("scan_task_failed"),
                    ..Default::default()
                },
                Some(join_err.to_string()),
            )
        }
    };
    crate::sync::refuse_missing_source_roots(
        opts.direction,
        &mut local_boundaries,
        &mut remote_boundaries,
    );
    // What the scans did not see stays out of the plan on both sides, so no copy
    // or orphan delete reaches into it (see `ScanBound`).
    crate::sync_core::access::preflight(&scan, &locals, &remotes, &mut local_boundaries);
    let reads_local = opts.direction != SyncDirection::Download;
    let reads_remote = opts.direction != SyncDirection::Upload;
    let saved_versions = crate::sync_core::saved_versions_left_out(
        [
            reads_local.then_some(&local_boundaries),
            reads_remote.then_some(&remote_boundaries),
        ],
        scan.files_from.as_ref(),
    );
    let bound = crate::sync_core::ScanBound::apply(
        local_root,
        &mut locals,
        &mut remotes,
        &local_boundaries,
        remote_boundaries,
    );

    // Phase 2: Planning. Decisions read only the pre-transfer scan
    // snapshots, so resolving the whole plan up front is decision-equivalent
    // to the legacy interleaved decide/perform loop.
    sink.on_phase(SyncPhase::Planning);
    let modify_window = ModifyWindow::against_provider(None, &**provider);
    let mut report = SyncReport {
        dry_run: opts.dry_run,
        direction: Some(opts.direction),
        delta_policy: Some(opts.delta_policy),
        saved_versions,
        skipped_links: bound.reported_links(&local_boundaries),
        unseen_paths: bound.unseen().to_vec(),
        modify_window,
        ..SyncReport::default()
    };
    if let Some(msg) = local_scan_panic {
        report.errors.push(SyncError {
            rel_path: local_root.to_string(),
            operation: "scan",
            message: format!("local scan task failed: {}", msg),
            decision_policy: opts.delta_policy,
        });
    }
    // A scan that missed a part of the tree it cannot name leaves nothing to
    // bound the plan around: plan nothing rather than a partial run.
    if let Some(reason) = bound.refusal() {
        report.errors.push(SyncError {
            rel_path: String::new(),
            operation: "scan",
            message: format!("sync refused, nothing was planned: {reason}"),
            decision_policy: opts.delta_policy,
        });
        finish_sync_report(&mut report, start, None, resource_guard);
        sink.on_phase(SyncPhase::Done);
        return report;
    }

    // CLAUDE-AV-B3-01: same orphan-delete guard as the legacy core. When the
    // source listing is untrustworthy (incomplete, or empty while the other
    // side is not), plan the run WITHOUT orphan deletes and record why, so a
    // transient listing failure cannot mirror a destructive delete here either.
    let dag_opts;
    let plan_opts = if opts.delete_orphans {
        let delete_guard = crate::sync::remote_listing_delete_guard(
            provider.listing_is_authoritative(),
            opts.direction,
        )
        .and_then(|()| {
            crate::sync::orphan_delete_guard(
                opts.direction,
                &locals,
                &remotes,
                &local_scan,
                &remote_scan,
            )
        });
        match delete_guard {
            Ok(()) => opts,
            Err(reason) => {
                tracing::warn!("sync.delete_orphans refused (dag): {}", reason);
                report.errors.push(SyncError {
                    rel_path: String::new(),
                    operation: "delete_skipped",
                    message: reason,
                    decision_policy: opts.delta_policy,
                });
                dag_opts = SyncOptions {
                    delete_orphans: false,
                    ..opts.clone()
                };
                &dag_opts
            }
        }
    } else {
        opts
    };
    let plan = plan_sync_dag(&locals, &remotes, plan_opts, modify_window);

    // Phase 3: Executing.
    sink.on_phase(SyncPhase::Executing);

    // Open the delta-sync batch once for the whole session: a single SSH
    // session reused across every eligible file, exactly like the legacy
    // core. `None` when delta policy is off or the provider is not
    // delta-eligible. Opened before the first write (the remote root
    // below): a refused batch login stops the run with nothing written
    // (CodeRabbit 4575991598).
    let mut delta_batch: Option<Box<dyn DeltaBatch>> =
        if matches!(opts.delta_policy, DeltaPolicy::Delta) {
            match crate::delta_sync_rsync::open_delta_batch(provider.as_mut()).await {
                Ok(batch) => batch,
                Err(refusal) => {
                    report.errors.push(SyncError {
                        rel_path: String::new(),
                        operation: "policy",
                        message: format!("sync refused, nothing was written: {refusal}"),
                        decision_policy: opts.delta_policy,
                    });
                    finish_sync_report(&mut report, start, None, resource_guard);
                    sink.on_phase(SyncPhase::Done);
                    return report;
                }
            }
        } else {
            None
        };

    // Mirror the legacy gate: create the remote root only for an
    // upload-bearing sync that actually has local files to push. Running
    // this after the scans (rather than before the remote scan, as the
    // legacy core does) is decision-equivalent: `scan_remote_tree` already
    // tolerates a missing directory by returning an empty listing.
    if !locals.is_empty() && matches!(opts.direction, SyncDirection::Upload | SyncDirection::Both) {
        if let Err(message) = crate::sync::ensure_remote_dir_scoped(
            provider.as_mut(),
            remote_root,
            opts.scan.local_access.as_deref(),
            local_root,
        )
        .await
        {
            report.errors.push(SyncError {
                rel_path: String::new(),
                operation: "policy",
                message,
                decision_policy: opts.delta_policy,
            });
            finish_sync_report(&mut report, start, None, resource_guard);
            sink.on_phase(SyncPhase::Done);
            return report;
        }
    }

    // Skips carry no I/O: emit them up front in plan order, before the
    // transfer graph runs.
    for skip in &plan.skips {
        sink.on_file_start(&skip.rel, 0, "skip", skip.decision_policy);
        apply_sync_tree_outcome(
            &mut report,
            &skip.rel,
            skip.apply_op,
            FileOutcome::Skipped {
                reason: skip.reason.clone(),
            },
            skip.decision_policy,
            sink,
        );
    }

    // Snapshot the provider exactly once for this sync execution. Normal
    // whole-file work receives all of the independently cloned sessions the
    // provider honestly advertises; a delta request retains the primary
    // session and intentionally demotes the normal pool to one serial lane.
    let (sync_caps, normal_workers) =
        prepare_normal_file_workers(provider, opts.delta_policy).await;

    // Raised by a transfer whose delta login was refused (the batch's
    // reconnect, or a per-file login with no batch): the run stops there.
    let mut refused: Option<String> = None;
    // A file saved after the scan is not replaced.
    let downloads = matches!(
        opts.direction,
        SyncDirection::Download | SyncDirection::Both
    );
    let listed = if downloads { remotes.as_slice() } else { &[] };
    let sink =
        &mut crate::sync::ScannedLocalsSink::new(sink, local_root, &locals, listed, opts.direction);
    if !plan.transfers.is_empty() {
        let endpoint = provider.endpoint_identity();
        // Acquire the entire plan's devices before entering any worker. A
        // nested segmented download may reuse this job without another slot;
        // it must not silently lose a mounted subtree's disk cap.
        let job_lease = crate::transfer_dag::governor::global()
            .acquire_job(
                endpoint.clone(),
                TransferPriority::Background,
                sync_job_disk_requests(local_root, &plan.transfers),
            )
            .await;
        // DAG-P2-04: the transfer set is no longer materialized as one static
        // `from_sync_plan_shaped` graph of N chains. The precomputed plan (a
        // plan iterator, decision-equivalent as before) is streamed through a
        // bounded backlog; each transfer's shaped subgraph is expanded only when
        // it is admitted into the bounded active set (`run_one_sync_file`) and
        // dropped when it completes, so peak resident nodes stay
        // O(active_file_cap * nodes_per_file), not O(total_transfers). The real
        // per-file I/O, the bounded worker pool, the exclusive delta lane, and
        // out-of-order report aggregation all remain in `drive_sync_transfers`.
        let transfers = Arc::new(plan.transfers);

        // The manager is the existing bounded DAG resource model. Its file cap
        // equals the live clone ceiling, or one after an honest demotion. Delta
        // work is additionally serialized by the ownership driver. DAG-P2-01:
        // the buffer-byte pool is the process-global governor's, shared with
        // every concurrent job; the slot classes stay per-job.
        let manager = crate::transfer_dag::governor::global().child_manager(
            TransferBudget::from_file_slots(sync_caps.max_file_slots.unwrap_or(1))
                .clamped_for_capabilities(&sync_caps),
        );
        let provider_type = provider.provider_type();
        // AIMD backpressure (F3-T05) uses the same bounded file resource as the
        // normal clone lane. A serial demotion retains the conservative one-slot
        // behavior. DAG-P2-06: seed from / learn into this endpoint's whole-file
        // profile, shared with batch under the same workload key.
        let aimd = sync_aimd_controller(
            &manager.budget(),
            provider_type,
            endpoint,
            crate::transfer_dag::global_profile_registry(),
            AimdConfig::runtime(),
        );

        // All transfers share one lane decision (delta vs normal pool) because
        // they share the requested delta policy.
        let lane = transfer_lane(opts.delta_policy);
        // Same production policy as batch (`StreamingConfig::for_file_slots`),
        // with backlog from SyncOptions (CLI --max-backlog when the caller sets
        // it; default DEFAULT_ENGINE_MAX_BACKLOG).
        let file_slots = sync_caps.max_file_slots.unwrap_or(1).max(1) as usize;
        let streaming_config = StreamingConfig::for_file_slots(file_slots, opts.max_backlog)
            .with_admission(opts.schedule);
        let bulk_groups = Arc::new(sync_bulk_groups(
            &transfers,
            &sync_caps,
            local_root,
            remote_root,
            opts.delta_policy,
            opts.error_correction.enabled(),
        ));
        let ctx = Arc::new(SyncStreamContext {
            caps: sync_caps,
            manager,
            aimd,
            lane,
        });

        // Channel must not be narrower than the active set: otherwise admitted
        // files block on send while holding a materialized subgraph.
        let job_channel_cap = JOB_CHANNEL_CAPACITY.max(streaming_config.active_file_cap);
        let (job_tx, job_rx) = mpsc::channel::<TransferJob>(job_channel_cap);

        // The streaming frontier (which expands and schedules per-file
        // subgraphs) and the real I/O driver (borrowing the provider) run
        // concurrently on this task. Each admitted subgraph hands its transfer
        // to the driver over a `job_tx` clone; when the frontier finishes, every
        // clone is dropped, the channel closes, and the driver loop ends.
        let source = GroupedSyncWorkSource {
            transfers: Arc::clone(&transfers),
            groups: Arc::clone(&bulk_groups),
            next: 0,
        };
        let stream_tx = job_tx.clone();
        // Drop the original handle so only the frontier's clones keep the
        // channel open; the driver sees close once the frontier is done.
        drop(job_tx);
        // DAG-P2-07 (block C, job-level attribution): the owning TTFB guard
        // wraps the whole frontier, so every per-transfer subgraph's
        // execute_dag nests and each real HTTP first-byte sample is counted
        // exactly once for the job (per-file subgraph metrics report
        // ttfb_samples == 0). Folded into the job metrics after the join.
        let ttfb_guard = crate::transfer_dag::ttfb::TtfbRecorder::install();
        let stream_future = async move {
            crate::transfer_dag::run_streaming(source, streaming_config, move |item, admission| {
                let ctx = Arc::clone(&ctx);
                let job_tx = stream_tx.clone();
                async move { run_one_sync_file(item, admission, ctx, job_tx).await }
            })
            .await
        };
        let driver_future = drive_sync_transfers_with_bulk(
            job_rx,
            provider,
            &mut delta_batch,
            &mut report,
            sink,
            transfers.as_slice(),
            local_root,
            remote_root,
            resolved_segments.count(),
            opts.delta_policy,
            &opts.error_correction,
            normal_workers,
            &bulk_groups,
            &mut refused,
        );
        // Workers are spawned while the driver is polled. The scope keeps this
        // job visible to them, including when the sync future is a `block_on`
        // root and has no task id for the job map.
        let (mut stream_summary, peak_running) = job_lease
            .scope(async { tokio::join!(stream_future, driver_future) })
            .await;
        // The frontier's fold keeps the max of per-file `slot_peak`, 1 for a
        // whole file whatever ran beside it. The driver knows how many ran
        // together (#591).
        stream_summary.metrics.slot_peak = peak_running;
        let (ttfb_nanos, ttfb_samples) = ttfb_guard.totals();
        drop(ttfb_guard);
        stream_summary.metrics.ttfb_nanos_total = stream_summary
            .metrics
            .ttfb_nanos_total
            .saturating_add(ttfb_nanos);
        stream_summary.metrics.ttfb_samples = stream_summary
            .metrics
            .ttfb_samples
            .saturating_add(u32::try_from(ttfb_samples).unwrap_or(u32::MAX));
        // DAG-P2-07 (block E): capture the folded job-level totals for the
        // single engine-stats source, built once at job end below. This
        // replaces the former diagnostics-only `tracing::debug`.
        job_metrics = Some(stream_summary.metrics);
    }

    // A delta login refused in the run: the transfers it had not started are
    // reported refused (above), and no later mutating step runs: the orphan
    // deletes below (remote and local, with their sidecars), the only ones
    // this core has after its transfers. A delta run has no normal workers
    // (`prepare_normal_file_workers`), so no other transfer is in flight when
    // it stops. Same exit as the batch-open refusal.
    if let Some(refusal) = refused {
        report.errors.push(SyncError {
            rel_path: String::new(),
            operation: "policy",
            message: format!("sync stopped, the delta login was refused: {refusal}"),
            decision_policy: opts.delta_policy,
        });
        finish_sync_report(&mut report, start, job_metrics, resource_guard);
        sink.on_phase(SyncPhase::Done);
        return report;
    }

    // Orphan deletion runs after every transfer, while the delta batch is
    // still open, exactly like the legacy core.
    for delete in &plan.deletes {
        let outcome = match delete.op {
            "delete_remote" => {
                perform_remote_delete(
                    provider,
                    local_root,
                    opts.scan.local_access.as_deref(),
                    remote_root,
                    &delete.rel,
                    opts.delta_policy,
                    false,
                    sink,
                    &opts.error_correction,
                )
                .await
            }
            _ => perform_local_delete(
                local_root,
                opts.scan.local_access.as_deref(),
                &delete.rel,
                delete.seen,
                opts.delta_policy,
                false,
                sink,
            ),
        };
        apply_sync_tree_outcome(
            &mut report,
            &delete.rel,
            delete.op,
            outcome,
            opts.delta_policy,
            sink,
        );
    }

    // Finalize the delta batch and surface the session-reuse metrics,
    // identical to the legacy core.
    if let Some(batch) = delta_batch.take() {
        match batch.finalize().await {
            Ok(stats) => {
                tracing::info!(
                    "sync.delta: batch finalize ok: files_transferred={}, session_count={}, bytes_on_wire={}, partial={}",
                    stats.files_transferred,
                    stats.session_count,
                    stats.bytes_on_wire,
                    stats.partial,
                );
                report.delta_session_count = Some(stats.session_count);
                report.delta_bytes_on_wire = Some(stats.bytes_on_wire);
                report.delta_batch_files = Some(stats.files_transferred);
            }
            Err(e) => {
                tracing::warn!("sync.delta: batch finalize failed: {e}");
            }
        }
    }

    finish_sync_report(&mut report, start, job_metrics, resource_guard);

    sink.on_phase(SyncPhase::Done);
    report
}

/// DAG-P2-07 (block E): close a sync report the way every exit of the DAG route
/// does. Build the single engine-stats source once from the folded job totals,
/// the real wall clock, and the process resource bracket; attach it to the
/// report (read in-band by programmatic/GUI callers) and publish it for the
/// out-of-band MCP accessor. A sync that transferred nothing (`job_metrics` is
/// `None`), a refused one included, still publishes an honest empty-metrics
/// snapshot with the real wall clock and resource delta, so the accessor never
/// keeps answering with an earlier run's numbers.
fn finish_sync_report(
    report: &mut SyncReport,
    start: Instant,
    job_metrics: Option<TransferDagMetrics>,
    resource_guard: Option<crate::proc_stats::ResourceSampleGuard>,
) {
    report.elapsed_secs = start.elapsed().as_secs_f64();
    let engine_stats = EngineTransferStats::from_job(
        job_metrics.unwrap_or_default(),
        start.elapsed().as_millis() as u64,
        resource_guard.and_then(|g| g.finish()),
    );
    crate::transfer_dag::engine_stats::publish(engine_stats.clone());
    report.engine_stats = Some(engine_stats);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{ProviderError, ProviderType, RemoteEntry as ProviderRemoteEntry};
    use crate::sync::{
        CompareDirection, JournalEntryStatus, RetryPolicy, SyncJournal, SyncJournalEntry,
        VerifyPolicy,
    };
    use crate::transfer_dag::observer::SyncJournalDagObserver;
    use crate::transfer_dag::TransferResourceManager;
    use crate::transfer_dag::{
        Capability, NoopDagObserver, OrderedDagObserver, SyncDagAction, SyncDagItem,
    };
    use std::any::Any;

    #[cfg(windows)]
    #[tokio::test]
    async fn sync_job_coalesces_windows_files_and_enforces_one_volume_cap() {
        use crate::transfer_dag::governor::{GlobalTransferGovernor, GovernorConfig};
        use crate::transfer_dag::EndpointIdentity;
        use std::time::Duration;

        let root = tempfile::tempdir().unwrap();
        let mut transfers = Vec::new();
        for i in 0..32 {
            let rel = format!("dir-{i}/payload.bin");
            let path = root.path().join(&rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"x").unwrap();
            transfers.push(planned_upload(&rel, DeltaPolicy::Disabled));
        }
        let requests = sync_job_disk_requests(root.path().to_str().unwrap(), &transfers);
        assert_eq!(
            requests.len(),
            2,
            "one volume needs only root read/write requests"
        );
        let gov = GlobalTransferGovernor::new(GovernorConfig {
            buffer_bytes: crate::transfer_dag::resources::BUFFER_QUANTUM_BYTES,
            bandwidth_bps: 0,
            endpoint_slots: 1,
            disk_device_slots: 1,
        });
        let lease = tokio::time::timeout(
            Duration::from_secs(2),
            gov.acquire_job(
                EndpointIdentity::new("sftp", "windows-sync.test", "alice"),
                TransferPriority::Background,
                requests,
            ),
        )
        .await
        .expect("same-volume requests reacquired a held disk slot");
        let pending = gov.acquire_job(
            EndpointIdentity::new("sftp", "independent.test", "bob"),
            TransferPriority::Foreground,
            [DiskLeaseRequest::read(
                root.path().join("dir-31/payload.bin"),
            )],
        );
        tokio::pin!(pending);
        assert!(
            futures_util::poll!(&mut pending).is_pending(),
            "another file on the same volume bypassed the disk cap"
        );
        drop(lease);
        let other = tokio::time::timeout(Duration::from_secs(2), pending)
            .await
            .expect("volume cap was not released");
        assert_eq!(gov.disk_count(), 1);
        drop(other);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sync_job_waits_for_a_mounted_subtree_and_nested_download_reuses_its_slot() {
        use crate::transfer_dag::governor::{
            current_job_share, DiskDeviceIdentity, GlobalTransferGovernor, GovernorConfig,
        };
        use crate::transfer_dag::{DiskDirection, EndpointIdentity};
        use std::time::Duration;

        let root = tempfile::tempdir().unwrap();
        if !std::path::Path::new("/dev/shm").is_dir() {
            return;
        }
        let mounted = tempfile::tempdir_in("/dev/shm").unwrap();
        if DiskDeviceIdentity::for_path(root.path()) == DiskDeviceIdentity::for_path(mounted.path())
        {
            return;
        }
        // A directory link exercises the same metadata.dev() resolution as a
        // mounted subtree, without requiring mount privileges in CI.
        std::os::unix::fs::symlink(mounted.path(), root.path().join("mounted")).unwrap();
        let mut transfer = planned_upload("mounted/big.bin", DeltaPolicy::Disabled);
        transfer.op = "download";
        let requests = sync_job_disk_requests(root.path().to_str().unwrap(), &[transfer]);
        let gov = GlobalTransferGovernor::new(GovernorConfig {
            buffer_bytes: crate::transfer_dag::resources::BUFFER_QUANTUM_BYTES,
            bandwidth_bps: 0,
            endpoint_slots: 1,
            disk_device_slots: 1,
        });
        let endpoint = EndpointIdentity::new("sftp", "sync-mount.test", "alice");
        let other = gov
            .acquire_job(
                EndpointIdentity::new("sftp", "independent.test", "bob"),
                TransferPriority::Foreground,
                [DiskLeaseRequest::write(mounted.path())],
            )
            .await;
        let pending = gov.acquire_job(endpoint.clone(), TransferPriority::Background, requests);
        tokio::pin!(pending);
        assert!(
            futures_util::poll!(&mut pending).is_pending(),
            "sync was admitted while the file's disk was occupied"
        );
        drop(other);
        let job = tokio::time::timeout(Duration::from_secs(2), pending)
            .await
            .expect("sync did not start after the disk was released");
        let root_disk = gov.disk_for_path(root.path());
        let mounted_disk = gov.disk_for_path(mounted.path());
        assert_eq!(root_disk.available(DiskDirection::Write), 0);
        assert_eq!(mounted_disk.available(DiskDirection::Write), 0);
        let file = root.path().join("mounted/big.bin");
        job.scope(async {
            let share = current_job_share().unwrap();
            let child_gov = Arc::clone(&gov);
            let worker = tokio::spawn(async move {
                let _joined = share.enter();
                child_gov
                    .acquire_job(
                        endpoint,
                        TransferPriority::Foreground,
                        crate::providers::multi_thread::download_job_disk_requests(&file),
                    )
                    .await
            });
            let nested = tokio::time::timeout(Duration::from_secs(2), worker)
                .await
                .expect("nested download reacquired a held slot")
                .unwrap();
            drop(nested);
            assert_eq!(root_disk.available(DiskDirection::Write), 0);
            assert_eq!(mounted_disk.available(DiskDirection::Write), 0);
        })
        .await;
        assert_eq!(root_disk.available(DiskDirection::Write), 1);
        assert_eq!(mounted_disk.available(DiskDirection::Write), 1);
    }

    #[cfg(unix)]
    #[test]
    fn sync_job_covers_upload_devices_and_both_download_paths() {
        use crate::transfer_dag::governor::DiskDeviceIdentity;
        use crate::transfer_dag::DiskDirection;
        let root = tempfile::tempdir().unwrap();
        if !std::path::Path::new("/dev/shm").is_dir() {
            return;
        }
        let target_dir = tempfile::tempdir_in("/dev/shm").unwrap();
        if DiskDeviceIdentity::for_path(root.path())
            == DiskDeviceIdentity::for_path(target_dir.path())
        {
            return;
        }
        let target = target_dir.path().join("data");
        std::fs::write(&target, b"x").unwrap();
        std::os::unix::fs::symlink(&target, root.path().join("data")).unwrap();
        let mut download = planned_upload("data", DeltaPolicy::Disabled);
        download.op = "download";
        let requests = sync_job_disk_requests(
            root.path().to_str().unwrap(),
            &[planned_upload("data", DeltaPolicy::Disabled), download],
        );
        let keys: std::collections::BTreeSet<_> = requests
            .iter()
            .map(|r| (DiskDeviceIdentity::for_path(&r.path), r.direction))
            .collect();
        for path in [root.path(), target_dir.path()] {
            for direction in [DiskDirection::Read, DiskDirection::Write] {
                assert!(keys.contains(&(DiskDeviceIdentity::for_path(path), direction)));
            }
        }
        assert_eq!(requests.len(), 4, "same-device requests must coalesce");
    }

    // DAG-P2-06 (wire-level): the sync construction point binds learned tuning
    // to its endpoint under the whole-file BatchSyncFile workload key (shared
    // with batch so both whole-file surfaces to one endpoint learn together).
    #[test]
    fn sync_aimd_controller_records_under_the_batch_sync_key() {
        use crate::transfer_dag::{
            AdaptiveClass, AdaptiveProfileConfig, AdaptiveProfileKey, AdaptiveProfileRegistry,
            AdaptiveWorkload, EndpointIdentity, TransferBudget,
        };
        let registry = Arc::new(AdaptiveProfileRegistry::new(
            AdaptiveProfileConfig::default(),
        ));
        let endpoint = EndpointIdentity::new("sftp", "wire-test-host", "wire-acct");
        let budget = TransferBudget::from_file_slots(8);
        let ctrl = sync_aimd_controller(
            &budget,
            ProviderType::S3,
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
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;
    use tokio::sync::Barrier;

    #[derive(Default)]
    struct TestSyncSink {
        starts: Vec<String>,
        done: Vec<String>,
        phases: Vec<SyncPhase>,
        deny_on_execute: Option<Arc<std::sync::atomic::AtomicBool>>,
    }

    impl SyncProgressSink for TestSyncSink {
        fn on_phase(&mut self, phase: SyncPhase) {
            if matches!(phase, SyncPhase::Executing) {
                if let Some(denied) = &self.deny_on_execute {
                    denied.store(true, Ordering::SeqCst);
                }
            }
            self.phases.push(phase);
        }

        fn on_file_start(
            &mut self,
            rel: &str,
            _total: u64,
            _op: &'static str,
            _decision_policy: DeltaPolicy,
        ) {
            self.starts.push(rel.to_string());
        }

        fn on_file_progress(&mut self, _rel: &str, _sent: u64, _total: u64) {}

        fn on_file_done(&mut self, rel: &str, _outcome: &FileOutcome) {
            self.done.push(rel.to_string());
        }
    }

    struct BarrierProviderState {
        barrier: Arc<Barrier>,
        active: AtomicUsize,
        peak: AtomicUsize,
        clone_allowed: bool,
    }

    struct BarrierProvider {
        state: Arc<BarrierProviderState>,
    }

    impl BarrierProvider {
        fn new(barrier_parties: usize, clone_allowed: bool) -> (Self, Arc<BarrierProviderState>) {
            let state = Arc::new(BarrierProviderState {
                barrier: Arc::new(Barrier::new(barrier_parties)),
                active: AtomicUsize::new(0),
                peak: AtomicUsize::new(0),
                clone_allowed,
            });
            (
                Self {
                    state: Arc::clone(&state),
                },
                state,
            )
        }

        async fn enter_transfer(&self) {
            let active = self.state.active.fetch_add(1, Ordering::SeqCst) + 1;
            let mut observed = self.state.peak.load(Ordering::SeqCst);
            while active > observed {
                match self.state.peak.compare_exchange_weak(
                    observed,
                    active,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => break,
                    Err(next) => observed = next,
                }
            }
            self.state.barrier.wait().await;
            self.state.active.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl StorageProvider for BarrierProvider {
        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }

        fn provider_type(&self) -> ProviderType {
            ProviderType::Ftp
        }

        fn display_name(&self) -> String {
            "barrier-sync".to_string()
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
        async fn list(&mut self, _path: &str) -> Result<Vec<ProviderRemoteEntry>, ProviderError> {
            Ok(Vec::new())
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
            _remote: &str,
            _local: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            self.enter_transfer().await;
            Ok(())
        }
        async fn download_to_bytes(&mut self, _remote: &str) -> Result<Vec<u8>, ProviderError> {
            Ok(Vec::new())
        }
        async fn upload(
            &mut self,
            _local: &str,
            _remote: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            self.enter_transfer().await;
            Ok(())
        }
        async fn mkdir(&mut self, _path: &str) -> Result<(), ProviderError> {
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
        async fn stat(&mut self, _path: &str) -> Result<ProviderRemoteEntry, ProviderError> {
            Err(ProviderError::NotSupported("stat".to_string()))
        }
        async fn size(&mut self, _path: &str) -> Result<u64, ProviderError> {
            Ok(1)
        }
        async fn exists(&mut self, _path: &str) -> Result<bool, ProviderError> {
            Ok(true)
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("barrier".to_string())
        }

        fn transfer_capabilities(&self) -> TransferCapabilities {
            TransferCapabilities {
                file_parallel: Capability::Supported,
                session_pool: Capability::Supported,
                max_file_slots: Some(2),
                ..TransferCapabilities::default()
            }
        }

        fn transfer_executor_kind(&self) -> ProviderTransferExecutorKind {
            ProviderTransferExecutorKind::FtpConnectionPool
        }

        fn transfer_executor_max_sessions(&self) -> u16 {
            2
        }

        fn clone_for_transfer(&self) -> Result<Box<dyn StorageProvider>, ProviderError> {
            if self.state.clone_allowed {
                Ok(Box::new(Self {
                    state: Arc::clone(&self.state),
                }))
            } else {
                Err(ProviderError::NotSupported("clone".to_string()))
            }
        }
    }

    // ---- dry-run gate ----------------------------------------------------

    /// The dry-run gate is the only thing that diverts a sync away from the
    /// DAG runner. Every other call must route through it.
    #[test]
    fn dry_run_is_the_only_exit_from_the_dag_runner() {
        assert!(should_route_sync_to_dag(false));
        assert!(
            !should_route_sync_to_dag(true),
            "dry-run must never route to the mutating graph"
        );
    }

    // ---- plan_sync_dag ----------------------------------------------------

    fn local(rel: &str, size: u64) -> LocalEntry {
        LocalEntry {
            rel_path: rel.to_string(),
            size,
            mtime: None,
            sha256: None,
        }
    }

    fn remote(rel: &str, size: u64) -> RemoteEntry {
        RemoteEntry {
            rel_path: rel.to_string(),
            size,
            mtime: None,
            checksum_alg: None,
            checksum_hex: None,
        }
    }

    fn opts(direction: SyncDirection) -> SyncOptions {
        SyncOptions {
            direction,
            delta_policy: DeltaPolicy::SizeOnly,
            dry_run: false,
            delete_orphans: false,
            conflict_mode: crate::sync::ConflictMode::Newer,
            scan: Default::default(),
            error_correction: Default::default(),
            download_segments: crate::transfer_settings::DownloadSegmentsRequest::Single {
                reason: "test fixture uses a single stream".to_string(),
            },
            max_backlog: crate::transfer_dag::DEFAULT_ENGINE_MAX_BACKLOG,
            schedule: crate::transfer_dag::AdmissionPolicy::Fifo,
        }
    }

    fn planned_upload(rel: &str, policy: DeltaPolicy) -> PlannedTransfer {
        PlannedTransfer {
            local_access: None,
            rel: rel.to_string(),
            op: "upload",
            total: 1,
            decision_policy: policy,
            expected_sha256_hex: None,
        }
    }

    #[tokio::test]
    async fn requested103_bulk_mixed_terminal_mapping_and_allowed_native_bulk() {
        use crate::transfer_bulk::tests::ScriptedBulk;
        let home = tempfile::tempdir().unwrap();
        let scope = crate::sync_core::scan::tests::requested103_scope(home.path());
        let mut transfers = [
            planned_upload("allowed.txt", DeltaPolicy::SizeOnly),
            planned_upload(".ssh/new/key", DeltaPolicy::SizeOnly),
        ];
        for transfer in &mut transfers {
            transfer.local_access = Some(scope.clone());
        }
        let scripted = ScriptedBulk::default();
        let bulks = scripted.bulks.clone();
        let mut provider: Box<dyn StorageProvider> = Box::new(scripted);
        let outcomes = perform_sync_bulk(
            &mut provider,
            &transfers.iter().collect::<Vec<_>>(),
            home.path().to_str().unwrap(),
            "/root",
            &mut TestSyncSink::default(),
        )
        .await;
        assert_eq!(outcomes.len(), 2);
        assert!(outcomes[0].is_none());
        assert!(matches!(outcomes[1], Some(FileOutcome::Failed { .. })));
        assert!(bulks.lock().unwrap().is_empty());
        transfers[1].rel = "another.txt".into();
        let outcomes = perform_sync_bulk(
            &mut provider,
            &transfers.iter().collect::<Vec<_>>(),
            home.path().to_str().unwrap(),
            "/root",
            &mut TestSyncSink::default(),
        )
        .await;
        assert!(outcomes
            .iter()
            .all(|o| matches!(o, Some(FileOutcome::Uploaded { .. }))));
        assert_eq!(bulks.lock().unwrap().len(), 1);
    }

    /// A sync replaces the file its scan saw and no other. While the first file
    /// comes down, the user saves that one, one that waits its turn, one the scan
    /// did not find and one the server does not hold, to be deleted last: all four
    /// stay, and each is reported.
    #[tokio::test]
    async fn a_file_saved_while_the_sync_runs_is_kept() {
        use crate::providers::seen_local::CHANGED;
        use crate::sync_core::scan::tests::WalkTreeProvider;
        let home = tempfile::tempdir().unwrap();
        let at = |name: &str| home.path().join(name);
        let names = [
            "a-during.txt",
            "b-queued.txt",
            "c-created.txt",
            "d-untouched.txt",
        ];
        let remote = names
            .iter()
            .map(|name| ProviderRemoteEntry::file(name.to_string(), format!("/root/{name}"), 4))
            .collect();
        for name in [
            "a-during.txt",
            "b-queued.txt",
            "d-untouched.txt",
            "e-orphan.txt",
            "f-orphan-untouched.txt",
        ] {
            std::fs::write(at(name), b"old").unwrap();
        }
        let saved = [
            "a-during.txt",
            "b-queued.txt",
            "c-created.txt",
            "e-orphan.txt",
        ];
        let mut tree = WalkTreeProvider::new(HashMap::from([("/root".into(), remote)]), false);
        tree.publishes = true;
        tree.saved_meanwhile = saved
            .iter()
            .map(|name| (at(name), b"saved by the user".to_vec()))
            .collect();
        let events = tree.events.clone();
        let mut provider: Box<dyn StorageProvider> = Box::new(tree);
        let mut options = opts(SyncDirection::Download);
        options.conflict_mode = crate::sync::ConflictMode::Larger;
        options.delete_orphans = true;
        let report = crate::sync::sync_tree_core(
            &mut provider,
            home.path().to_str().unwrap(),
            "/root",
            &options,
            &mut TestSyncSink::default(),
        )
        .await;
        let downloads: Vec<String> = events
            .lock()
            .unwrap()
            .iter()
            .filter(|(op, _)| op == "download")
            .map(|(_, path)| path.clone())
            .collect();
        assert_eq!(
            downloads.first().map(String::as_str),
            Some("/root/a-during.txt"),
            "setup: the save happens during the download of a-during.txt"
        );
        for name in saved {
            assert_eq!(
                std::fs::read(at(name)).unwrap(),
                b"saved by the user",
                "{name}: the saved file was replaced"
            );
            assert!(
                report
                    .errors
                    .iter()
                    .any(|e| e.rel_path == name && e.message.contains(CHANGED)),
                "{name}: not reported: {:?}",
                report.errors
            );
        }
        assert_eq!(std::fs::read(at("d-untouched.txt")).unwrap(), b"data");
        assert!(!at("f-orphan-untouched.txt").exists(), "not deleted");
        assert_eq!(
            downloads,
            ["/root/a-during.txt", "/root/d-untouched.txt"],
            "nothing is downloaded over a file saved in the queue, nor twice"
        );
        assert_eq!(report.errors.len(), saved.len(), "{:?}", report.errors);
    }

    /// An upload that was cut left the beginning of the file on the server,
    /// dated now. A two-way sync, in whatever conflict mode, takes that copy as
    /// the newer one and keeps the local file; a shorter file with other
    /// content comes down, and so does either when the user asks for downloads.
    #[tokio::test]
    async fn a_two_way_sync_keeps_the_file_the_server_has_only_the_beginning_of() {
        use crate::providers::seen_local::CHANGED;
        use crate::sync::ConflictMode;
        use crate::sync_core::scan::tests::WalkTreeProvider;
        const WHOLE: &[u8] = b"data and the rest of it";
        for (direction, mode, here, kept) in [
            (SyncDirection::Both, ConflictMode::Newer, WHOLE, true),
            (SyncDirection::Both, ConflictMode::Larger, WHOLE, true),
            (
                SyncDirection::Both,
                ConflictMode::Newer,
                &b"another text"[..],
                false,
            ),
            (SyncDirection::Download, ConflictMode::Newer, WHOLE, false),
        ] {
            let case = format!("{direction:?}, {mode:?}, {} bytes", here.len());
            let home = tempfile::tempdir().unwrap();
            let file = home.path().join("a.txt");
            std::fs::write(&file, here).unwrap();
            // Every file of this server reads `data`.
            let mut entry = ProviderRemoteEntry::file("a.txt".into(), "/root/a.txt".into(), 4);
            entry.modified = Some("2099-01-01T00:00:00Z".into());
            let mut tree =
                WalkTreeProvider::new(HashMap::from([("/root".into(), vec![entry])]), false);
            tree.publishes = true;
            let events = tree.events.clone();
            let mut provider: Box<dyn StorageProvider> = Box::new(tree);
            let mut options = opts(direction);
            options.delta_policy = DeltaPolicy::Mtime;
            options.conflict_mode = mode;
            // The run after a refusal finds the same two copies.
            for run in 1..=if kept { 2 } else { 1 } {
                let report = crate::sync::sync_tree_core(
                    &mut provider,
                    home.path().to_str().unwrap(),
                    "/root",
                    &options,
                    &mut TestSyncSink::default(),
                )
                .await;
                let asked = |(op, _): &&(String, String)| op == "download";
                let downloads = events.lock().unwrap().iter().filter(asked).count();
                assert_eq!(downloads, run, "setup, {case}: one download each run");
                if kept {
                    assert_eq!(std::fs::read(&file).unwrap(), WHOLE, "{case}, run {run}");
                    assert_eq!(report.errors.len(), 1, "{case}: {:?}", report.errors);
                    assert!(report.errors[0].message.contains(CHANGED), "{case}");
                } else {
                    assert_eq!(std::fs::read(&file).unwrap(), b"data", "{case}");
                    assert!(report.errors.is_empty(), "{case}: {:?}", report.errors);
                }
            }
        }
    }

    /// `Foo.txt` here, `foo.txt` on the server. On Windows and on a Mac the
    /// download opens `Foo.txt`: it was taken for a file created after the scan
    /// and refused in every run. Elsewhere they are two files.
    #[tokio::test]
    async fn a_file_spelled_in_another_case_here_is_downloaded() {
        use crate::sync_core::scan::tests::WalkTreeProvider;
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("Foo.txt"), b"old").unwrap();
        let remote = vec![ProviderRemoteEntry::file(
            "foo.txt".to_string(),
            "/root/foo.txt".to_string(),
            4,
        )];
        let mut tree = WalkTreeProvider::new(HashMap::from([("/root".into(), remote)]), false);
        tree.publishes = true;
        let mut provider: Box<dyn StorageProvider> = Box::new(tree);
        let report = crate::sync::sync_tree_core(
            &mut provider,
            home.path().to_str().unwrap(),
            "/root",
            &opts(SyncDirection::Download),
            &mut TestSyncSink::default(),
        )
        .await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(std::fs::read(home.path().join("foo.txt")).unwrap(), b"data");
    }

    /// Two downloads of one file, stated before either ran. The run downloads
    /// `a.txt` first and goes on; the user saves it meanwhile. The other download
    /// may replace what the run left there, not what the user saved.
    #[tokio::test]
    async fn a_file_is_over_when_its_download_is_done_not_with_the_run() {
        use crate::providers::seen_local::{check, expect, SeenLocal};
        use crate::sync_core::scan::tests::WalkTreeProvider;

        /// Saves `path` as soon as the run reports `a.txt` done.
        struct SavesDuringTheRun(Option<std::path::PathBuf>, Vec<String>);
        impl SyncProgressSink for SavesDuringTheRun {
            fn on_phase(&mut self, _: SyncPhase) {}
            fn on_file_start(&mut self, _: &str, _: u64, _: &'static str, _: DeltaPolicy) {}
            fn on_file_progress(&mut self, _: &str, _: u64, _: u64) {}
            fn on_file_done(&mut self, rel: &str, outcome: &FileOutcome) {
                assert!(
                    matches!(outcome, FileOutcome::Downloaded { .. }),
                    "setup: {rel}: {outcome:?}"
                );
                self.1.push(rel.to_string());
                if let Some(path) = self.0.as_ref().filter(|_| rel == "a.txt") {
                    std::fs::write(path, b"saved by the user").unwrap();
                }
            }
        }

        for saved in [true, false] {
            let home = tempfile::tempdir().unwrap();
            let a = home.path().join("a.txt");
            std::fs::write(&a, b"old").unwrap();
            let remote = ["a.txt", "b.txt"]
                .iter()
                .map(|name| ProviderRemoteEntry::file(name.to_string(), format!("/root/{name}"), 4))
                .collect();
            let mut tree = WalkTreeProvider::new(HashMap::from([("/root".into(), remote)]), false);
            tree.publishes = true;
            let mut provider: Box<dyn StorageProvider> = Box::new(tree);
            let mut options = opts(SyncDirection::Download);
            options.conflict_mode = crate::sync::ConflictMode::Larger;

            let _other = expect(&a, SeenLocal::now(&a));
            let mut sink = SavesDuringTheRun(saved.then(|| a.clone()), Vec::new());
            crate::sync::sync_tree_core(
                &mut provider,
                home.path().to_str().unwrap(),
                "/root",
                &options,
                &mut sink,
            )
            .await;
            assert_eq!(sink.1, ["a.txt", "b.txt"], "setup: the run goes on after a");
            assert_eq!(check(&a).is_err(), saved, "saved during the run: {saved}");
        }
    }

    #[tokio::test]
    async fn requested103_sync_upload_download_both_and_symmetric_orphans() {
        use crate::sync_core::scan::tests::{requested103_scope, requested103_tree};
        for direction in [
            SyncDirection::Upload,
            SyncDirection::Download,
            SyncDirection::Both,
        ] {
            for dry_run in [false, true] {
                let home = tempfile::tempdir().unwrap();
                std::fs::create_dir(home.path().join(".ssh")).unwrap();
                std::fs::write(home.path().join(".ssh/key"), b"secret fixture").unwrap();
                let allowed: &[u8] = if direction == SyncDirection::Download {
                    b"x"
                } else {
                    b"different-size"
                };
                std::fs::write(home.path().join("allowed.txt"), allowed).unwrap();
                std::fs::write(home.path().join("local-orphan.txt"), b"fixture").unwrap();
                let tree = requested103_tree(false);
                let events = tree.events.clone();
                let mut provider: Box<dyn StorageProvider> = Box::new(tree);
                let mut options = opts(direction);
                options.dry_run = dry_run;
                options.conflict_mode = crate::sync::ConflictMode::Larger;
                options.delete_orphans = direction != SyncDirection::Both;
                options.scan.local_access = Some(requested103_scope(home.path()));
                let report = crate::sync::sync_tree_core(
                    &mut provider,
                    home.path().to_str().unwrap(),
                    "/root",
                    &options,
                    &mut TestSyncSink::default(),
                )
                .await;
                assert!(
                    report.errors.is_empty(),
                    "{direction:?}, {dry_run}: {:?}",
                    report.errors
                );
                assert!(report
                    .unseen_paths
                    .iter()
                    .any(|e| e.rel_path == ".ssh" && e.reason == "policy_denied"));
                assert_eq!(
                    std::fs::read(home.path().join(".ssh/key")).unwrap(),
                    b"secret fixture"
                );
                let events = events.lock().unwrap();
                assert!(
                    events.iter().all(|(_, path)| !path.contains(".ssh")),
                    "{events:?}"
                );
                if !dry_run {
                    assert!(
                        events
                            .iter()
                            .any(|(op, path)| (op == "upload" || op == "download")
                                && path == "/root/allowed.txt"),
                        "{events:?}"
                    );
                    match direction {
                        SyncDirection::Upload => assert!(events
                            .iter()
                            .any(|(op, path)| op == "delete" && path == "/root/orphan.txt")),
                        SyncDirection::Download => {
                            assert!(!home.path().join("local-orphan.txt").exists())
                        }
                        _ => {}
                    }
                } else {
                    assert!(events.iter().all(|(op, _)| op == "list"));
                    assert!(home.path().join("local-orphan.txt").exists());
                }
            }
        }
    }

    #[tokio::test]
    async fn requested103_missing_local_protected_download_and_delete_sinks() {
        use crate::sync_core::scan::tests::{requested103_scope, requested103_tree};
        let home = tempfile::tempdir().unwrap();
        let scope = requested103_scope(home.path());
        let tree = requested103_tree(false);
        let events = tree.events.clone();
        let mut provider: Box<dyn StorageProvider> = Box::new(tree);
        for policy in [DeltaPolicy::SizeOnly, DeltaPolicy::Delta] {
            let mut transfer = planned_upload(".ssh/new/key", policy);
            transfer.op = "download";
            transfer.local_access = Some(scope.clone());
            let outcome = perform_sync_transfer(
                &mut provider,
                &mut None,
                &transfer,
                home.path().to_str().unwrap(),
                "/root",
                4,
                policy,
                &mut TestSyncSink::default(),
                &Default::default(),
            )
            .await;
            assert!(matches!(outcome, FileOutcome::Failed { .. }));
        }
        let outcome = perform_remote_delete(
            &mut provider,
            home.path().to_str().unwrap(),
            Some(&scope),
            "/root",
            ".ssh/key",
            DeltaPolicy::SizeOnly,
            false,
            &mut TestSyncSink::default(),
            &Default::default(),
        )
        .await;
        assert!(matches!(outcome, FileOutcome::Failed { .. }));
        let outcome = perform_local_delete(
            home.path().to_str().unwrap(),
            Some(&scope),
            ".ssh/key",
            crate::providers::seen_local::SeenLocal::Absent,
            DeltaPolicy::SizeOnly,
            false,
            &mut TestSyncSink::default(),
        );
        assert!(matches!(outcome, FileOutcome::Failed { .. }));
        assert!(events.lock().unwrap().is_empty());
        assert!(!home.path().join(".ssh").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn requested103_delta_batch_fallback_rechecks_before_single_and_classic() {
        use crate::rsync_over_ssh::{RsyncError, RsyncStats};
        struct SwapBatch {
            root: std::path::PathBuf,
            calls: Arc<std::sync::atomic::AtomicUsize>,
        }
        #[async_trait]
        impl DeltaBatch for SwapBatch {
            async fn upload(
                &mut self,
                _: &std::path::Path,
                _: &str,
            ) -> Result<RsyncStats, RsyncError> {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::fs::remove_file(self.root.join("alias")).unwrap();
                std::os::unix::fs::symlink(self.root.join(".ssh"), self.root.join("alias"))
                    .unwrap();
                Err(RsyncError::TooSmall {
                    size: 4,
                    threshold: 1024,
                })
            }
            async fn download(
                &mut self,
                _: &str,
                local: &std::path::Path,
            ) -> Result<RsyncStats, RsyncError> {
                self.upload(local, "unused").await
            }
            fn cancel(&self) {}
            async fn finalize(
                self: Box<Self>,
            ) -> Result<crate::delta_transport::BatchStats, RsyncError> {
                Ok(Default::default())
            }
        }
        for op in ["upload", "download"] {
            let home = tempfile::tempdir().unwrap();
            std::fs::create_dir(home.path().join("safe")).unwrap();
            std::fs::create_dir(home.path().join(".ssh")).unwrap();
            std::fs::write(home.path().join("safe/key"), b"data").unwrap();
            std::os::unix::fs::symlink(home.path().join("safe"), home.path().join("alias"))
                .unwrap();
            let tree = crate::sync_core::scan::tests::requested103_tree(false);
            let events = tree.events.clone();
            let mut provider: Box<dyn StorageProvider> = Box::new(tree);
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mut batch: Option<Box<dyn DeltaBatch>> = Some(Box::new(SwapBatch {
                root: home.path().into(),
                calls: calls.clone(),
            }));
            let mut transfer = planned_upload("alias/key", DeltaPolicy::Delta);
            transfer.op = op;
            transfer.local_access = Some(crate::sync_core::scan::tests::requested103_scope(
                home.path(),
            ));
            let outcome = perform_sync_transfer(
                &mut provider,
                &mut batch,
                &transfer,
                home.path().to_str().unwrap(),
                "/root",
                1,
                DeltaPolicy::Delta,
                &mut TestSyncSink::default(),
                &Default::default(),
            )
            .await;
            assert!(matches!(outcome, FileOutcome::Failed { .. }));
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert!(events
                .lock()
                .unwrap()
                .iter()
                .all(|(op, _)| op != "upload" && op != "download"));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn requested103_clone_worker_revalidates_after_canonical_swap() {
        use crate::sync_core::scan::tests::{requested103_scope, requested103_tree};
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join("safe")).unwrap();
        std::fs::create_dir(home.path().join(".ssh")).unwrap();
        std::os::unix::fs::symlink(home.path().join("safe"), home.path().join("alias")).unwrap();
        let mut transfer = planned_upload("alias/key", DeltaPolicy::SizeOnly);
        transfer.local_access = Some(requested103_scope(home.path()));
        std::fs::remove_file(home.path().join("alias")).unwrap();
        std::os::unix::fs::symlink(home.path().join(".ssh"), home.path().join("alias")).unwrap();
        let tree = requested103_tree(false);
        let events = tree.events.clone();
        let mut workers: VecDeque<Box<dyn StorageProvider>> =
            VecDeque::from(vec![Box::new(tree) as Box<dyn StorageProvider>]);
        let mut jobs = JoinSet::new();
        let (ack, _) = oneshot::channel();
        spawn_normal_worker(
            &mut workers,
            &mut jobs,
            &Arc::new(RunningTransfers::default()),
            TransferJob {
                transfer_index: 0,
                lane: SyncTransferLane::NormalPool,
                ack,
            },
            transfer,
            home.path().to_str().unwrap().into(),
            "/root".into(),
            1,
            DeltaPolicy::SizeOnly,
            Default::default(),
        );
        let completion = jobs.join_next().await.unwrap().unwrap();
        assert!(matches!(completion.outcome, FileOutcome::Failed { .. }));
        assert!(events.lock().unwrap().is_empty());
    }

    /// `Err` from a native bulk means nothing reached the wire. A transport
    /// failure hands every file back to the driver's single-file path (`None`),
    /// any other refusal is the file's final failure.
    #[tokio::test]
    async fn a_refused_sync_bulk_sends_transient_failures_back_to_the_single_file_path() {
        use crate::providers::ProviderError as E;
        use crate::transfer_bulk::tests::ScriptedBulk;
        let transfers = [
            planned_upload("a/1.txt", DeltaPolicy::SizeOnly),
            planned_upload("a/2.txt", DeltaPolicy::SizeOnly),
        ];
        let members: Vec<&PlannedTransfer> = transfers.iter().collect();
        let transient: [fn() -> E; 3] = [
            || E::Timeout,
            || E::ConnectionLost("peer closed".into()),
            || E::ServerError("503 service unavailable".into()),
        ];
        for refusal in transient {
            let mut provider: Box<dyn StorageProvider> = Box::new(ScriptedBulk {
                refusal: Some(refusal),
                ..Default::default()
            });
            let outcomes = perform_sync_bulk(
                &mut provider,
                &members,
                "/tmp/local",
                "/remote",
                &mut TestSyncSink::default(),
            )
            .await;
            assert!(
                outcomes.iter().all(Option::is_none) && outcomes.len() == 2,
                "{:?} must go back to the single-file path",
                refusal()
            );
        }
        let mut provider: Box<dyn StorageProvider> = Box::new(ScriptedBulk {
            refusal: Some(|| E::PermissionDenied("read-only share".into())),
            ..Default::default()
        });
        let outcomes = perform_sync_bulk(
            &mut provider,
            &members,
            "/tmp/local",
            "/remote",
            &mut TestSyncSink::default(),
        )
        .await;
        assert_eq!(outcomes.len(), 2);
        for outcome in outcomes {
            match outcome {
                Some(FileOutcome::Failed { error }) => assert!(error.contains("read-only share")),
                other => panic!("a final refusal is the file's failure: {other:?}"),
            }
        }
    }

    #[test]
    fn bulk_sync_preserves_delta_ec_checksum_resume_and_clone_paths() {
        use crate::transfer_dag::Capability;
        let transfers = vec![
            planned_upload("first.bin", DeltaPolicy::SizeOnly),
            planned_upload("second.bin", DeltaPolicy::SizeOnly),
        ];
        let caps = TransferCapabilities {
            bulk_upload: Capability::Supported,
            ..Default::default()
        };
        let plan = |caps: &TransferCapabilities, policy, ec| {
            sync_bulk_groups(&transfers, caps, "/tmp/local", "/remote", policy, ec)
        };
        assert_eq!(plan(&caps, DeltaPolicy::SizeOnly, false), vec![vec![0, 1]]);
        assert_eq!(
            plan(&caps, DeltaPolicy::Delta, false),
            vec![vec![0], vec![1]]
        );
        assert_eq!(
            plan(&caps, DeltaPolicy::SizeOnly, true),
            vec![vec![0], vec![1]]
        );
        let mut safe_caps = caps.clone();
        safe_caps.resume_upload = Capability::Supported;
        assert_eq!(
            plan(&safe_caps, DeltaPolicy::SizeOnly, false),
            vec![vec![0], vec![1]]
        );
        safe_caps = caps.clone();
        safe_caps.session_pool = Capability::Supported;
        assert_eq!(
            plan(&safe_caps, DeltaPolicy::SizeOnly, false),
            vec![vec![0], vec![1]]
        );
        let mut checksummed = transfers;
        checksummed[1].expected_sha256_hex = Some("ab".repeat(32));
        assert_eq!(
            sync_bulk_groups(
                &checksummed,
                &caps,
                "/tmp/local",
                "/remote",
                DeltaPolicy::SizeOnly,
                false
            ),
            vec![vec![0], vec![1]]
        );
    }

    #[tokio::test]
    async fn normal_clone_workers_are_barrier_parallel_and_report_out_of_order_safely() {
        let (primary, state) = BarrierProvider::new(2, true);
        let mut primary: Box<dyn StorageProvider> = Box::new(primary);
        let (caps, workers) =
            prepare_normal_file_workers(&mut primary, DeltaPolicy::SizeOnly).await;
        assert_eq!(caps.max_file_slots, Some(2));
        assert_eq!(workers.len(), 2);

        let transfers = vec![
            planned_upload("first.bin", DeltaPolicy::SizeOnly),
            planned_upload("second.bin", DeltaPolicy::SizeOnly),
        ];
        let (tx, rx) = mpsc::channel(JOB_CHANNEL_CAPACITY);
        let (first_ack_tx, first_ack_rx) = oneshot::channel();
        let (second_ack_tx, second_ack_rx) = oneshot::channel();
        tx.send(TransferJob {
            transfer_index: 0,
            lane: SyncTransferLane::NormalPool,
            ack: first_ack_tx,
        })
        .await
        .unwrap();
        tx.send(TransferJob {
            transfer_index: 1,
            lane: SyncTransferLane::NormalPool,
            ack: second_ack_tx,
        })
        .await
        .unwrap();
        drop(tx);

        let mut delta_batch = None;
        let mut report = SyncReport::default();
        let mut sink = TestSyncSink::default();
        let peak_running = tokio::time::timeout(
            Duration::from_secs(1),
            drive_sync_transfers(
                rx,
                &mut primary,
                &mut delta_batch,
                &mut report,
                &mut sink,
                &transfers,
                "/local",
                "/remote",
                1,
                DeltaPolicy::SizeOnly,
                &Default::default(),
                workers,
            ),
        )
        .await
        .expect("two clone workers must meet the barrier");
        assert_eq!(
            peak_running, 2,
            "the driver reports the transfers that ran together (#591)"
        );

        assert!(first_ack_rx.await.is_ok());
        assert!(second_ack_rx.await.is_ok());
        assert_eq!(state.peak.load(Ordering::SeqCst), 2);
        assert_eq!(report.uploaded, 2);
        assert_eq!(report.error_count(), 0);
        assert_eq!(sink.starts.len(), 2);
        assert_eq!(sink.done.len(), 2);
        assert!(sink.starts.iter().all(|rel| sink.done.contains(rel)));
    }

    /// A clone task that finished stays in the driver's `JoinSet` until it is
    /// joined. If the next job arrives in that window, both `select!` arms
    /// are ready and either may win; the two transfers ran one after the
    /// other and must not be counted as overlapping. The driver is polled by
    /// hand so the window is opened on purpose: an idle driver would join the
    /// finished task as soon as it woke. Before, `JoinSet::len()` was the
    /// measure and about half of these rounds reported 2.
    #[tokio::test]
    async fn a_finished_unjoined_worker_is_not_counted_as_running() {
        use futures_util::FutureExt;
        for round in 0..16 {
            let (primary, state) = BarrierProvider::new(1, true);
            let mut primary: Box<dyn StorageProvider> = Box::new(primary);
            let (_caps, workers) =
                prepare_normal_file_workers(&mut primary, DeltaPolicy::SizeOnly).await;
            assert_eq!(workers.len(), 2);
            let transfers = vec![
                planned_upload("first.bin", DeltaPolicy::SizeOnly),
                planned_upload("second.bin", DeltaPolicy::SizeOnly),
            ];
            let (tx, rx) = mpsc::channel(JOB_CHANNEL_CAPACITY);
            let mut delta_batch = None;
            let mut report = SyncReport::default();
            let mut sink = TestSyncSink::default();
            let correction = crate::sync::SyncErrorCorrectionOptions::default();
            let peak_running = {
                let mut driver = std::pin::pin!(drive_sync_transfers(
                    rx,
                    &mut primary,
                    &mut delta_batch,
                    &mut report,
                    &mut sink,
                    &transfers,
                    "/local",
                    "/remote",
                    1,
                    DeltaPolicy::SizeOnly,
                    &correction,
                    workers,
                ));

                let (first_ack, mut first_rx) = oneshot::channel();
                tx.send(TransferJob {
                    transfer_index: 0,
                    lane: SyncTransferLane::NormalPool,
                    ack: first_ack,
                })
                .await
                .unwrap();
                // One poll: the driver takes the job and spawns its clone task.
                assert!((&mut driver).now_or_never().is_none());
                // Let that task run to its end without polling the driver, so
                // it sits finished and unjoined (no ack yet: joining sends it).
                for _ in 0..1_000 {
                    if state.peak.load(Ordering::SeqCst) == 1
                        && state.active.load(Ordering::SeqCst) == 0
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                for _ in 0..50 {
                    tokio::task::yield_now().await;
                }
                assert!(
                    first_rx.try_recv().is_err(),
                    "round {round}: still unjoined"
                );

                let (second_ack, _second_rx) = oneshot::channel();
                tx.send(TransferJob {
                    transfer_index: 1,
                    lane: SyncTransferLane::NormalPool,
                    ack: second_ack,
                })
                .await
                .unwrap();
                drop(tx);
                loop {
                    if let Some(peak) = (&mut driver).now_or_never() {
                        break peak;
                    }
                    tokio::task::yield_now().await;
                }
            };
            assert_eq!(report.uploaded, 2, "round {round}");
            assert_eq!(state.peak.load(Ordering::SeqCst), 1, "round {round}");
            assert_eq!(
                peak_running, 1,
                "round {round}: the uploads never overlapped"
            );
        }
    }

    #[tokio::test]
    async fn delta_lane_is_serial_and_clone_failure_demotes_to_primary() {
        let (primary, state) = BarrierProvider::new(1, false);
        let mut primary: Box<dyn StorageProvider> = Box::new(primary);
        let (caps, workers) =
            prepare_normal_file_workers(&mut primary, DeltaPolicy::SizeOnly).await;
        assert_eq!(caps.max_file_slots, Some(1));
        assert!(workers.is_empty());

        let transfers = vec![
            planned_upload("delta-one.bin", DeltaPolicy::Delta),
            planned_upload("delta-two.bin", DeltaPolicy::Delta),
        ];
        let (tx, rx) = mpsc::channel(JOB_CHANNEL_CAPACITY);
        let (first_ack_tx, first_ack_rx) = oneshot::channel();
        let (second_ack_tx, second_ack_rx) = oneshot::channel();
        tx.send(TransferJob {
            transfer_index: 0,
            lane: SyncTransferLane::DeltaExclusive,
            ack: first_ack_tx,
        })
        .await
        .unwrap();
        tx.send(TransferJob {
            transfer_index: 1,
            lane: SyncTransferLane::DeltaExclusive,
            ack: second_ack_tx,
        })
        .await
        .unwrap();
        drop(tx);

        let mut delta_batch = None;
        let mut report = SyncReport::default();
        let mut sink = TestSyncSink::default();
        let peak_running = drive_sync_transfers(
            rx,
            &mut primary,
            &mut delta_batch,
            &mut report,
            &mut sink,
            &transfers,
            "/local",
            "/remote",
            1,
            DeltaPolicy::Delta,
            &Default::default(),
            Vec::new(),
        )
        .await;
        assert_eq!(peak_running, 1, "delta files share the primary session");

        assert!(first_ack_rx.await.is_ok());
        assert!(second_ack_rx.await.is_ok());
        assert_eq!(state.peak.load(Ordering::SeqCst), 1);
        assert_eq!(report.uploaded, 2);
        assert_eq!(report.error_count(), 0);
        assert_eq!(
            transfer_lane(DeltaPolicy::Delta),
            SyncTransferLane::DeltaExclusive
        );
        assert_eq!(
            transfer_lane(DeltaPolicy::Mtime),
            SyncTransferLane::NormalPool
        );
    }

    #[test]
    fn plan_uploads_new_file_and_skips_identical() {
        let locals = vec![local("new.txt", 10), local("same.txt", 20)];
        let remotes = vec![remote("same.txt", 20)];
        let plan = plan_sync_dag(
            &locals,
            &remotes,
            &opts(SyncDirection::Upload),
            ModifyWindow::default(),
        );

        assert_eq!(plan.transfers.len(), 1);
        assert_eq!(plan.transfers[0].rel, "new.txt");
        assert_eq!(plan.transfers[0].op, "upload");
        assert_eq!(plan.transfers[0].total, 10);
        assert_eq!(plan.skips.len(), 1);
        assert_eq!(plan.skips[0].rel, "same.txt");
        assert_eq!(plan.skips[0].apply_op, "upload");
        assert!(plan.deletes.is_empty());
    }

    #[test]
    fn plan_downloads_new_remote_file_only() {
        let locals = vec![local("here.txt", 5)];
        let remotes = vec![remote("here.txt", 5), remote("only-remote.txt", 99)];
        let plan = plan_sync_dag(
            &locals,
            &remotes,
            &opts(SyncDirection::Download),
            ModifyWindow::default(),
        );

        assert_eq!(plan.transfers.len(), 1);
        assert_eq!(plan.transfers[0].rel, "only-remote.txt");
        assert_eq!(plan.transfers[0].op, "download");
        // The upload pass never runs in download direction.
        assert!(plan.transfers.iter().all(|t| t.op == "download"));
    }

    #[test]
    fn plan_both_direction_leaves_a_pair_without_dates_alone() {
        // A file on both sides with different sizes and no timestamp: `newer`
        // cannot tell which copy is newer, so neither pass copies it, whichever
        // side is larger (the size is not a stand-in for the date). The two
        // passes agree, which is what G44 asked of them.
        for (local_size, remote_size) in [(100, 50), (50, 100)] {
            let locals = vec![local("conflict.txt", local_size)];
            let remotes = vec![remote("conflict.txt", remote_size)];
            let plan = plan_sync_dag(
                &locals,
                &remotes,
                &opts(SyncDirection::Both),
                ModifyWindow::default(),
            );

            assert!(plan.transfers.is_empty(), "local {local_size}");
            let mut ops: Vec<&str> = plan.skips.iter().map(|s| s.apply_op).collect();
            ops.sort_unstable();
            assert_eq!(ops, vec!["download", "upload"], "local {local_size}");
            assert!(
                plan.skips
                    .iter()
                    .all(|s| s.reason.contains("no date orders the pair")),
                "{:?}",
                plan.skips.iter().map(|s| &s.reason).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn plan_keeps_uploads_before_downloads_in_plan_order() {
        let locals = vec![local("up-only.txt", 1)];
        let remotes = vec![remote("down-only.txt", 2)];
        let plan = plan_sync_dag(
            &locals,
            &remotes,
            &opts(SyncDirection::Both),
            ModifyWindow::default(),
        );

        assert_eq!(plan.transfers.len(), 2);
        assert_eq!(plan.transfers[0].op, "upload");
        assert_eq!(plan.transfers[1].op, "download");
    }

    #[test]
    fn plan_delete_orphans_marks_the_right_side_per_direction() {
        let locals = vec![local("keep.txt", 1), local("local-orphan.txt", 1)];
        let remotes = vec![remote("keep.txt", 1), remote("remote-orphan.txt", 1)];

        let mut upload = opts(SyncDirection::Upload);
        upload.delete_orphans = true;
        let plan = plan_sync_dag(&locals, &remotes, &upload, ModifyWindow::default());
        assert_eq!(plan.deletes.len(), 1);
        assert_eq!(plan.deletes[0].rel, "remote-orphan.txt");
        assert_eq!(plan.deletes[0].op, "delete_remote");

        let mut download = opts(SyncDirection::Download);
        download.delete_orphans = true;
        let plan = plan_sync_dag(&locals, &remotes, &download, ModifyWindow::default());
        assert_eq!(plan.deletes.len(), 1);
        assert_eq!(plan.deletes[0].rel, "local-orphan.txt");
        assert_eq!(plan.deletes[0].op, "delete_local");

        // Bidirectional sync resolves orphans as transfers, never deletes.
        let mut both = opts(SyncDirection::Both);
        both.delete_orphans = true;
        let plan = plan_sync_dag(&locals, &remotes, &both, ModifyWindow::default());
        assert!(plan.deletes.is_empty());
    }

    #[test]
    fn plan_deduplicates_repeated_scan_entries() {
        let locals = vec![local("dup.txt", 7), local("dup.txt", 7)];
        let plan = plan_sync_dag(
            &locals,
            &[],
            &opts(SyncDirection::Upload),
            ModifyWindow::default(),
        );
        assert_eq!(
            plan.transfers.len(),
            1,
            "a repeated scan path is planned once"
        );
    }

    // ---- runner + driver mechanics ---------------------------------------

    #[tokio::test]
    async fn sync_runner_drives_every_transfer_exactly_once() {
        let items = vec![
            SyncDagItem::new("a.txt", SyncDagAction::Upload),
            SyncDagItem::new("b.txt", SyncDagAction::Download),
            SyncDagItem::new("c.txt", SyncDagAction::Upload),
        ];
        let sync_dag = TransferDagBuilder::from_sync_plan(&items);
        let node_to_index: Arc<HashMap<usize, usize>> = Arc::new(
            sync_dag
                .files
                .iter()
                .enumerate()
                .map(|(index, file)| (file.transfer, index))
                .collect(),
        );

        let (job_tx, mut job_rx) = mpsc::channel::<TransferJob>(JOB_CHANNEL_CAPACITY);
        let transfer_dispatched = Arc::new(StdMutex::new(vec![false; sync_dag.files.len()]));
        let runner = build_sync_runner(
            node_to_index,
            transfer_dispatched,
            job_tx,
            Arc::new(vec![SyncTransferLane::NormalPool; sync_dag.files.len()]),
        );
        let manager = TransferResourceManager::new(TransferBudget::from_file_slots(1));
        let observer: Arc<dyn DagObserver> = Arc::new(NoopDagObserver);

        let seen: Arc<StdMutex<Vec<usize>>> = Arc::new(StdMutex::new(Vec::new()));
        let driver = {
            let seen = Arc::clone(&seen);
            async move {
                while let Some(job) = job_rx.recv().await {
                    seen.lock().unwrap().push(job.transfer_index);
                    let _ = job.ack.send(SyncByteAttestation::default());
                }
            }
        };
        let dag_future = execute_dag(&sync_dag.dag, &manager, runner, observer, None);
        let (dag_result, ()) = tokio::join!(dag_future, driver);

        let summary = dag_result.expect("sync graph must schedule cleanly");
        // 3 prefix nodes + 3 files x 6 chain nodes.
        assert_eq!(summary.nodes_completed, 21);
        let mut seen = seen.lock().unwrap().clone();
        seen.sort_unstable();
        assert_eq!(seen, vec![0, 1, 2], "every transfer is driven exactly once");
    }

    #[tokio::test]
    async fn sync_runner_handles_an_empty_plan() {
        let sync_dag = TransferDagBuilder::from_sync_plan(&[]);
        let node_to_index: Arc<HashMap<usize, usize>> = Arc::new(HashMap::new());
        let (job_tx, mut job_rx) = mpsc::channel::<TransferJob>(JOB_CHANNEL_CAPACITY);
        let transfer_dispatched = Arc::new(StdMutex::new(Vec::new()));
        let runner = build_sync_runner(
            node_to_index,
            transfer_dispatched,
            job_tx,
            Arc::new(Vec::new()),
        );
        let manager = TransferResourceManager::new(TransferBudget::from_file_slots(1));
        let observer: Arc<dyn DagObserver> = Arc::new(NoopDagObserver);

        let driver = async move {
            let mut jobs = 0usize;
            while job_rx.recv().await.is_some() {
                jobs += 1;
            }
            jobs
        };
        let dag_future = execute_dag(&sync_dag.dag, &manager, runner, observer, None);
        let (dag_result, jobs) = tokio::join!(dag_future, driver);

        assert_eq!(jobs, 0, "an empty sync plan hands off no transfer jobs");
        // Only the 3 global discover/compare prefix nodes.
        assert_eq!(dag_result.unwrap().nodes_completed, 3);
    }

    // ---- journal observer interop (F2-T10) -------------------------------

    fn journal_with_pending(paths: &[(&str, &str)]) -> SyncJournal {
        let mut journal = SyncJournal::new(
            "/local".to_string(),
            "/remote".to_string(),
            CompareDirection::Bidirectional,
            RetryPolicy::default(),
            VerifyPolicy::SizeOnly,
        );
        for (rel, action) in paths {
            journal.entries.push(SyncJournalEntry {
                intent_token: None,
                recovery_fence_tokens: Vec::new(),
                overwrites_existing: None,
                archive_state: None,
                archive_receipt: None,
                source_size: None,
                source_mtime: None,
                source_sha256: None,
                baseline_key: None,
                source_path: None,
                relative_path: rel.to_string(),
                action: action.to_string(),
                status: JournalEntryStatus::Pending,
                attempts: 1,
                last_error: None,
                verified: None,
                bytes_transferred: 0,
                ec_status: None,
                local_size: None,
                local_modified: None,
                uploaded_at: None,
                seen_destination: None,
            });
        }
        journal
    }

    #[tokio::test]
    async fn sync_journal_observer_completes_entries_over_the_sync_graph() {
        // The sync graph's per-file EmitProgress terminals must drive the
        // legacy journal to completion, in plan order, so a journal written
        // by the DAG path is interoperable with the legacy resume logic.
        let items = vec![
            SyncDagItem::new("up.txt", SyncDagAction::Upload),
            SyncDagItem::new("down.txt", SyncDagAction::Download),
        ];
        let sync_dag = TransferDagBuilder::from_sync_plan(&items);
        let terminals = sync_dag.journal_terminals_for_plan_order();
        assert_eq!(terminals.len(), 2);

        let journal = Arc::new(std::sync::Mutex::new(journal_with_pending(&[
            ("up.txt", "upload"),
            ("down.txt", "download"),
        ])));
        let persisted = Arc::new(std::sync::Mutex::new(0u32));
        let persist = {
            let persisted = Arc::clone(&persisted);
            Arc::new(move |_journal: &SyncJournal| {
                *persisted.lock().unwrap() += 1;
                Ok(())
            })
        };
        let journal_observer =
            SyncJournalDagObserver::with_persist(Arc::clone(&journal), terminals, persist);
        // "Journal durable first, visible completion second": the journal
        // observer is composed ahead of any visible observer.
        let observer: Arc<dyn DagObserver> = Arc::new(OrderedDagObserver::new(vec![
            Arc::new(journal_observer) as Arc<dyn DagObserver>,
            Arc::new(NoopDagObserver) as Arc<dyn DagObserver>,
        ]));

        let runner: Arc<dyn DagNodeRunner> = Arc::new(|_node: TransferNode| -> NodeFuture {
            Box::pin(async { NodeOutcome::Completed })
        });
        let manager = TransferResourceManager::new(TransferBudget::from_file_slots(1));
        execute_dag(&sync_dag.dag, &manager, runner, observer, None)
            .await
            .expect("sync graph must schedule cleanly");

        let journal = journal.lock().unwrap();
        assert!(
            journal
                .entries
                .iter()
                .all(|entry| entry.status == JournalEntryStatus::Completed),
            "every journal entry must be marked completed"
        );
        assert!(
            journal.completed,
            "a fully transferred journal is completed"
        );
        assert!(
            !journal.has_resumable_entries(),
            "a completed journal has nothing to resume"
        );
        assert!(*persisted.lock().unwrap() >= 1, "the journal was persisted");
    }

    #[test]
    fn partial_journal_stays_resumable_for_the_legacy_path() {
        // A journal interrupted mid-run (flag ON) keeps the standard
        // Pending/Completed split, so the legacy path (flag OFF) resumes it.
        let mut journal = journal_with_pending(&[("a.txt", "upload"), ("b.txt", "upload")]);
        journal.entries[0].status = JournalEntryStatus::Completed;
        assert!(
            journal.has_resumable_entries(),
            "a half-finished journal is resumable regardless of which engine wrote it"
        );
    }

    // ---- graph build cost (F2-T12) ---------------------------------------

    /// How long `graphs` `from_sync_plan` builds of `items` take. The graphs
    /// are kept until the clock is read, so freeing them is never counted.
    fn sync_graph_build_time(items: &[SyncDagItem], graphs: usize) -> Duration {
        let start = Instant::now();
        let built: Vec<_> = (0..graphs)
            .map(|_| TransferDagBuilder::from_sync_plan(items))
            .collect();
        let elapsed = start.elapsed();
        assert!(built.iter().all(|dag| dag.files.len() == items.len()));
        elapsed
    }

    /// A sync graph costs in proportion to its plan: one plan of ten thousand
    /// files costs what ten plans of a thousand cost, while one quadratic step
    /// makes the single plan about ten times dearer. That ratio is pinned, not
    /// a number of milliseconds: a fixed budget measures the runner as much as
    /// the builder (a 50 ms budget failed at 57 ms on a Windows CI job running
    /// thousands of tests in parallel). Both sides build the same number of
    /// files, so they run for about as long and a busy runner preempts either
    /// one alike; a short build timed against a long one slips between
    /// preemptions that the long one cannot. Each side keeps the fastest of
    /// several interleaved runs, so a stall of the test process inflates one
    /// run and not the ratio.
    ///
    /// Since DAG-P2-04 a sync run no longer builds this graph for the whole
    /// plan (each admitted transfer expands its own shaped graph), so the
    /// build is off the watch loop; the builder still has to stay linear for
    /// any caller that builds a graph for a whole plan.
    #[test]
    fn sync_graph_build_cost_grows_linearly_with_the_plan() {
        const FILES: usize = 1_000;
        const SCALE: usize = 10;
        const RUNS: usize = 7;
        // Linear sits at 1, quadratic at SCALE: the bound is about a factor of
        // three from either.
        const MAX_RATIO: f64 = 3.0;

        let plan = |files: usize| -> Vec<SyncDagItem> {
            (0..files)
                .map(|i| SyncDagItem::new(format!("file-{i}.bin"), SyncDagAction::Upload))
                .collect()
        };
        let small = plan(FILES);
        let large = plan(FILES * SCALE);
        let mut best_split = Duration::MAX;
        let mut best_whole = Duration::MAX;
        for _ in 0..RUNS {
            best_split = best_split.min(sync_graph_build_time(&small, SCALE));
            best_whole = best_whole.min(sync_graph_build_time(&large, 1));
        }

        let ratio = best_whole.as_secs_f64() / best_split.as_secs_f64().max(f64::MIN_POSITIVE);
        assert!(
            ratio < MAX_RATIO,
            "one plan of {} files cost {ratio:.2}x what {SCALE} plans of {FILES} cost \
             ({best_whole:?} against {best_split:?}); a linear build stays near 1x, the bound \
             is {MAX_RATIO}x",
            FILES * SCALE
        );
    }

    // ---- DAG-P2-04: streaming sync frontier ------------------------------

    fn sync_stream_ctx() -> Arc<SyncStreamContext> {
        use crate::transfer_dag::{
            AdaptiveProfileConfig, AdaptiveProfileRegistry, EndpointIdentity,
        };
        let registry = Arc::new(AdaptiveProfileRegistry::new(
            AdaptiveProfileConfig::default(),
        ));
        let budget = TransferBudget::from_file_slots(2);
        let manager = TransferResourceManager::new(budget);
        let aimd = sync_aimd_controller(
            &budget,
            ProviderType::Ftp,
            EndpointIdentity::new("ftp", "stream-host", "acct"),
            registry,
            AimdConfig::default(),
        );
        Arc::new(SyncStreamContext {
            caps: TransferCapabilities::default(),
            manager,
            aimd,
            lane: SyncTransferLane::NormalPool,
        })
    }

    /// The streaming sync frontier hands every planned transfer to the driver
    /// exactly once, without materializing a full static graph of N chains.
    #[tokio::test]
    async fn streaming_sync_drives_every_transfer_exactly_once() {
        let transfers = Arc::new(vec![
            planned_upload("a.txt", DeltaPolicy::SizeOnly),
            PlannedTransfer {
                local_access: None,
                rel: "b.txt".to_string(),
                op: "download",
                total: 1,
                decision_policy: DeltaPolicy::SizeOnly,
                expected_sha256_hex: None,
            },
            planned_upload("c.txt", DeltaPolicy::SizeOnly),
        ]);
        let ctx = sync_stream_ctx();

        let (job_tx, mut job_rx) = mpsc::channel::<TransferJob>(JOB_CHANNEL_CAPACITY);
        let seen: Arc<StdMutex<Vec<usize>>> = Arc::new(StdMutex::new(Vec::new()));
        let driver = {
            let seen = Arc::clone(&seen);
            async move {
                while let Some(job) = job_rx.recv().await {
                    seen.lock().unwrap().push(job.transfer_index);
                    let _ = job.ack.send(SyncByteAttestation::default());
                }
            }
        };

        let source = SyncTransfersWorkSource {
            transfers: Arc::clone(&transfers),
            next: 0,
        };
        let stream_tx = job_tx.clone();
        drop(job_tx);
        let stream_future = async move {
            crate::transfer_dag::run_streaming(
                source,
                StreamingConfig {
                    backlog_cap: 8,
                    active_file_cap: 2,
                    admission: crate::transfer_dag::AdmissionPolicy::Fifo,
                },
                move |item, admission| {
                    let ctx = Arc::clone(&ctx);
                    let job_tx = stream_tx.clone();
                    async move { run_one_sync_file(item, admission, ctx, job_tx).await }
                },
            )
            .await
        };
        let (summary, ()) = tokio::join!(stream_future, driver);

        let mut seen = seen.lock().unwrap().clone();
        seen.sort_unstable();
        assert_eq!(seen, vec![0, 1, 2], "every transfer is driven exactly once");
        assert_eq!(summary.items_admitted, 3);
        // Streaming, not a full static graph: peak nodes stay O(active x template).
        assert!(
            summary.peak_active_nodes <= 2 * 7,
            "peak nodes {} exceeded the active-set bound",
            summary.peak_active_nodes
        );
    }

    /// A streaming sync of far more transfers than the active window still hands
    /// off every one, proving admission/retirement re-uses the bounded frontier.
    #[tokio::test]
    async fn streaming_sync_handles_more_transfers_than_the_active_window() {
        let transfers = Arc::new(
            (0..200)
                .map(|i| planned_upload(&format!("f{i}.txt"), DeltaPolicy::SizeOnly))
                .collect::<Vec<_>>(),
        );
        let ctx = sync_stream_ctx();

        let (job_tx, mut job_rx) = mpsc::channel::<TransferJob>(JOB_CHANNEL_CAPACITY);
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let driver = {
            let count = Arc::clone(&count);
            async move {
                while let Some(job) = job_rx.recv().await {
                    count.fetch_add(1, Ordering::SeqCst);
                    let _ = job.ack.send(SyncByteAttestation::default());
                }
            }
        };

        let source = SyncTransfersWorkSource {
            transfers: Arc::clone(&transfers),
            next: 0,
        };
        let stream_tx = job_tx.clone();
        drop(job_tx);
        let stream_future = async move {
            crate::transfer_dag::run_streaming(
                source,
                StreamingConfig {
                    backlog_cap: 16,
                    active_file_cap: 8,
                    admission: crate::transfer_dag::AdmissionPolicy::Fifo,
                },
                move |item, admission| {
                    let ctx = Arc::clone(&ctx);
                    let job_tx = stream_tx.clone();
                    async move { run_one_sync_file(item, admission, ctx, job_tx).await }
                },
            )
            .await
        };
        let (summary, ()) = tokio::join!(stream_future, driver);

        assert_eq!(count.load(Ordering::SeqCst), 200);
        assert_eq!(summary.items_admitted, 200);
        assert!(summary.peak_active_nodes <= 8 * 7);
    }

    /// DAG-P2-07: driver-attested per-file bytes fold into the job-level
    /// total through the streaming frontier (sum of both files), with
    /// direction-honest local-payload semantics.
    #[tokio::test]
    async fn streaming_sync_folds_driver_attested_bytes_into_job_total() {
        let transfers = Arc::new(vec![
            PlannedTransfer {
                local_access: None,
                rel: "up.txt".to_string(),
                op: "upload",
                total: 100,
                decision_policy: DeltaPolicy::SizeOnly,
                expected_sha256_hex: None,
            },
            PlannedTransfer {
                local_access: None,
                rel: "down.txt".to_string(),
                op: "download",
                total: 250,
                decision_policy: DeltaPolicy::SizeOnly,
                expected_sha256_hex: None,
            },
        ]);
        let ctx = sync_stream_ctx();

        let (job_tx, mut job_rx) = mpsc::channel::<TransferJob>(JOB_CHANNEL_CAPACITY);
        // A success-driver: every job acks its planned byte total.
        let driver = {
            let transfers = Arc::clone(&transfers);
            async move {
                while let Some(job) = job_rx.recv().await {
                    // A success-driver: every job acks its planned byte total
                    // (classic path: wire equals logical).
                    let bytes = transfers[job.transfer_index].total;
                    let _ = job.ack.send(SyncByteAttestation {
                        logical: bytes,
                        wire: bytes,
                    });
                }
            }
        };

        let source = SyncTransfersWorkSource {
            transfers: Arc::clone(&transfers),
            next: 0,
        };
        let stream_tx = job_tx.clone();
        drop(job_tx);
        let stream_future = async move {
            crate::transfer_dag::run_streaming(
                source,
                StreamingConfig {
                    backlog_cap: 8,
                    active_file_cap: 2,
                    admission: crate::transfer_dag::AdmissionPolicy::Fifo,
                },
                move |item, admission| {
                    let ctx = Arc::clone(&ctx);
                    let job_tx = stream_tx.clone();
                    async move { run_one_sync_file(item, admission, ctx, job_tx).await }
                },
            )
            .await
        };
        let (summary, ()) = tokio::join!(stream_future, driver);

        assert_eq!(summary.items_admitted, 2);
        assert_eq!(
            summary.metrics.bytes_transferred, 350,
            "job total must sum per-file bytes"
        );
        assert_eq!(summary.metrics.logical_bytes, 350);
        assert_eq!(summary.metrics.wire_bytes, 350);
        assert_eq!(
            summary.metrics.local_payload_bytes, 250,
            "only the download materializes a local payload"
        );
        assert!(
            summary.metrics.run_nanos_total > 0,
            "executor timing survives the per-subgraph merge"
        );
        assert!(summary.metrics.slot_peak >= 1);
    }

    // ---- DAG-P2-07 fix wave (M1): honest wire bytes on the delta path ----

    #[test]
    fn sync_outcome_bytes_attests_delta_wire_not_full_size() {
        // Upload delta: the wire figure is what the local side sent.
        let upload = FileOutcome::Uploaded {
            bytes: 1_000,
            delta_stats: Some(crate::sync::DeltaTransferStats {
                bytes_sent: 120,
                bytes_received: 40,
                total_size: 1_000,
                speedup: 8.0,
            }),
            fallback_reason: None,
            ec_status: None,
        };
        assert_eq!(
            sync_outcome_bytes(&upload),
            SyncByteAttestation {
                logical: 1_000,
                wire: 120,
            },
            "a delta upload's wire bytes are the delta payload, not the file size"
        );

        // Download delta: the wire figure is what the local side received.
        let download = FileOutcome::Downloaded {
            bytes: 1_000,
            delta_stats: Some(crate::sync::DeltaTransferStats {
                bytes_sent: 40,
                bytes_received: 130,
                total_size: 1_000,
                speedup: 7.0,
            }),
            fallback_reason: None,
            ec_status: None,
        };
        assert_eq!(
            sync_outcome_bytes(&download),
            SyncByteAttestation {
                logical: 1_000,
                wire: 130,
            },
            "a delta download's wire bytes are the received delta payload"
        );

        // Classic path: no honest wire figure exists, so wire falls back to
        // the logical size.
        let classic = FileOutcome::Uploaded {
            bytes: 500,
            delta_stats: None,
            fallback_reason: None,
            ec_status: None,
        };
        assert_eq!(
            sync_outcome_bytes(&classic),
            SyncByteAttestation {
                logical: 500,
                wire: 500,
            }
        );

        // Skip/failure attest nothing.
        let skipped = FileOutcome::Skipped {
            reason: "same".to_string(),
        };
        assert_eq!(sync_outcome_bytes(&skipped), SyncByteAttestation::default());
    }

    /// A sync transfer carried by the delta path folds wire_bytes == delta
    /// payload (not the full file size) into the job total through the
    /// frontier, while logical stays the user-visible size.
    #[tokio::test]
    async fn streaming_sync_folds_delta_wire_bytes_into_job_total() {
        let transfers = Arc::new(vec![PlannedTransfer {
            local_access: None,
            rel: "delta.bin".to_string(),
            op: "upload",
            total: 1_000,
            decision_policy: DeltaPolicy::Delta,
            expected_sha256_hex: None,
        }]);
        let ctx = sync_stream_ctx();

        let (job_tx, mut job_rx) = mpsc::channel::<TransferJob>(JOB_CHANNEL_CAPACITY);
        // A delta driver: the file's logical size is 1000 but only the 120
        // byte delta payload crossed the wire.
        let driver = async move {
            while let Some(job) = job_rx.recv().await {
                let _ = job.ack.send(SyncByteAttestation {
                    logical: 1_000,
                    wire: 120,
                });
            }
        };

        let source = SyncTransfersWorkSource {
            transfers: Arc::clone(&transfers),
            next: 0,
        };
        let stream_tx = job_tx.clone();
        drop(job_tx);
        let stream_future = async move {
            crate::transfer_dag::run_streaming(
                source,
                StreamingConfig {
                    backlog_cap: 8,
                    active_file_cap: 2,
                    admission: crate::transfer_dag::AdmissionPolicy::Fifo,
                },
                move |item, admission| {
                    let ctx = Arc::clone(&ctx);
                    let job_tx = stream_tx.clone();
                    async move { run_one_sync_file(item, admission, ctx, job_tx).await }
                },
            )
            .await
        };
        let (summary, ()) = tokio::join!(stream_future, driver);

        assert_eq!(summary.items_admitted, 1);
        assert_eq!(summary.metrics.logical_bytes, 1_000);
        assert_eq!(summary.metrics.bytes_transferred, 1_000);
        assert_eq!(
            summary.metrics.wire_bytes, 120,
            "wire bytes must be the delta payload, not the full file size"
        );
    }

    /// SyncOptions.max_backlog maps into the streaming frontier (residual
    /// close-out of DAG-P2-04: same knob as batch / CLI --max-backlog).
    #[test]
    fn sync_streaming_config_honors_max_backlog() {
        let mut o = opts(SyncDirection::Upload);
        o.max_backlog = 2_500;
        let cfg = StreamingConfig::for_file_slots(4, o.max_backlog);
        assert_eq!(cfg.backlog_cap, 2_500);
        assert_eq!(cfg.active_file_cap, 6);

        o.max_backlog = 50_000;
        let cfg = StreamingConfig::for_file_slots(1, o.max_backlog);
        assert_eq!(cfg.backlog_cap, 50_000);
        assert_eq!(cfg.active_file_cap, 3);
    }

    /// The door of the `sync` command: `sync_tree_core` (what the CLI and the
    /// MCP tools call) lists `checkers` remote directories at once on a
    /// pool-backed provider. A dry run, so nothing but the scan happens.
    #[tokio::test]
    async fn sync_tree_core_scans_the_remote_tree_on_the_list_pool() {
        use crate::sync_core::scan::tests::PoolTreeProvider;
        let counting = PoolTreeProvider::fan(8, 8);
        let peak = Arc::clone(&counting.peak);
        let mut provider: Box<dyn StorageProvider> = Box::new(counting);
        let local = tempfile::tempdir().expect("tempdir");
        let mut options = opts(SyncDirection::Download);
        options.dry_run = true;
        options.scan.disable_recursive_fastpath = true;
        options.scan.checkers = Some(8);
        let mut sink = TestSyncSink::default();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            crate::sync::sync_tree_core(
                &mut provider,
                local.path().to_str().unwrap(),
                "/root",
                &options,
                &mut sink,
            ),
        )
        .await;
        let delivered = peak.load(Ordering::SeqCst);
        let report = outcome.unwrap_or_else(|_| {
            panic!("sync listed at most {delivered} directories at once, 8 requested")
        });
        assert!(
            report.errors.is_empty(),
            "the dry run must finish clean: {:?}",
            report.errors
        );
        // A dry run reports every planned transfer as skipped with the
        // "dry-run" reason, one per directory here, and the sink saw them all.
        assert_eq!(report.skipped, 8, "one planned download per directory");
        assert_eq!(sink.done.len(), 8, "every planned file reached the sink");
        assert_eq!(delivered, 8, "--checkers 8 must list 8 directories at once");
    }

    /// `a.txt` at the root, present on both sides, and `link`, a directory
    /// the provider lists at the root. Under the link's own path the tree
    /// holds what SFTP answers for it: the entries of its target.
    fn tree_with_a_link_dir(
        link_is_symlink: bool,
    ) -> crate::sync_core::scan::tests::PoolTreeProvider {
        use crate::providers::RemoteEntry;
        let mut link = RemoteEntry::directory("link".to_string(), "/root/link".to_string());
        if link_is_symlink {
            link.is_symlink = true;
            link.link_target = Some("real".to_string());
        }
        let mut tree = crate::sync_core::scan::tests::PoolTreeProvider::fan(1, 1);
        tree.dirs = std::collections::HashMap::from([
            (
                "/root".to_string(),
                vec![
                    RemoteEntry::file("a.txt".to_string(), "/root/a.txt".to_string(), 1),
                    link,
                ],
            ),
            (
                "/root/link".to_string(),
                vec![RemoteEntry::file(
                    "x.txt".to_string(),
                    "/root/link/x.txt".to_string(),
                    1,
                )],
            ),
        ]);
        tree
    }

    /// A local tree with `a.txt` and a real directory `link` holding `x.txt`:
    /// what an earlier walk that descended into the remote link left on disk.
    fn local_tree_with_a_real_link_dir() -> tempfile::TempDir {
        let local = tempfile::tempdir().expect("tempdir");
        std::fs::write(local.path().join("a.txt"), b"a").expect("write a.txt");
        std::fs::create_dir(local.path().join("link")).expect("create link/");
        std::fs::write(local.path().join("link/x.txt"), b"x").expect("write link/x.txt");
        // Outside the link and absent on the remote: the delete pass must still
        // reach it, which proves the run got that far.
        std::fs::write(local.path().join("orphan.txt"), b"o").expect("write orphan.txt");
        local
    }

    /// The walker does not descend into a symlinked directory (GAP-A02), so
    /// the link's subtree is absent from the remote scan. A download with
    /// orphan deletes must not read the local files at that path as deleted
    /// on the remote: they are still there, behind the link.
    #[tokio::test]
    async fn sync_download_delete_plans_nothing_under_a_remote_symlinked_dir() {
        let mut provider: Box<dyn StorageProvider> = Box::new(tree_with_a_link_dir(true));
        let local = local_tree_with_a_real_link_dir();
        let mut options = opts(SyncDirection::Download);
        options.dry_run = true;
        options.delete_orphans = true;
        let mut sink = TestSyncSink::default();
        let report = crate::sync::sync_tree_core(
            &mut provider,
            local.path().to_str().unwrap(),
            "/root",
            &options,
            &mut sink,
        )
        .await;
        assert!(
            report.errors.is_empty(),
            "the dry run must finish clean: {:?}",
            report.errors
        );
        assert!(
            !sink.starts.iter().any(|rel| rel.starts_with("link/")),
            "nothing under the skipped link may be planned: {:?}",
            sink.starts
        );
        assert!(
            sink.starts.iter().any(|rel| rel == "orphan.txt"),
            "the delete pass ran and reached the orphan outside the link: {:?}",
            sink.starts
        );
        assert_eq!(
            report.skipped_links,
            vec![crate::sync_core::SkippedLink {
                rel_path: "link".to_string(),
                link_target: Some("real".to_string()),
                is_dir: Some(true),
            }],
            "the report names the remote link it left alone"
        );
    }

    /// The same case on a real run, which takes the DAG route: the local file
    /// under the skipped link is still on disk afterwards.
    #[tokio::test]
    async fn sync_dag_download_delete_keeps_local_files_under_a_remote_symlinked_dir() {
        let mut provider: Box<dyn StorageProvider> = Box::new(tree_with_a_link_dir(true));
        let local = local_tree_with_a_real_link_dir();
        let mut options = opts(SyncDirection::Download);
        options.delete_orphans = true;
        let mut sink = TestSyncSink::default();
        let report = crate::sync::sync_tree_core(
            &mut provider,
            local.path().to_str().unwrap(),
            "/root",
            &options,
            &mut sink,
        )
        .await;
        assert!(
            local.path().join("link/x.txt").exists(),
            "the local file under the skipped link was deleted (errors: {:?})",
            report.errors
        );
        assert!(
            !local.path().join("orphan.txt").exists(),
            "the delete pass ran and removed the orphan outside the link (errors: {:?})",
            report.errors
        );
        assert_eq!(report.deleted, 1);
    }

    /// The mirror case on the local side: the local walk does not follow a
    /// symlinked directory either, so an upload with orphan deletes must not
    /// read the remote files at the link's path as deleted locally.
    #[cfg(unix)]
    #[tokio::test]
    async fn sync_upload_delete_plans_nothing_under_a_local_symlinked_dir() {
        let mut provider: Box<dyn StorageProvider> = Box::new(tree_with_a_link_dir(false));
        let local = tempfile::tempdir().expect("tempdir");
        std::fs::write(local.path().join("a.txt"), b"a").expect("write a.txt");
        std::fs::create_dir(local.path().join("real")).expect("create real/");
        std::fs::write(local.path().join("real/x.txt"), b"x").expect("write real/x.txt");
        std::os::unix::fs::symlink("real", local.path().join("link")).expect("link -> real");
        let mut options = opts(SyncDirection::Upload);
        options.dry_run = true;
        options.delete_orphans = true;
        let mut sink = TestSyncSink::default();
        let report = crate::sync::sync_tree_core(
            &mut provider,
            local.path().to_str().unwrap(),
            "/root",
            &options,
            &mut sink,
        )
        .await;
        assert!(
            report.errors.is_empty(),
            "the dry run must finish clean: {:?}",
            report.errors
        );
        assert!(
            !sink.starts.iter().any(|rel| rel.starts_with("link/")),
            "nothing under the skipped local link may be planned: {:?}",
            sink.starts
        );
        assert_eq!(
            report.skipped_links,
            vec![crate::sync_core::SkippedLink {
                rel_path: "link".to_string(),
                link_target: Some("real".to_string()),
                is_dir: Some(true),
            }],
            "the report names the local link it left alone"
        );
    }

    /// A local symlinked directory with nothing under its path on the remote is
    /// still named in the report: the walk did not load that subtree, and the
    /// run says so even though nothing had to be left out.
    #[cfg(unix)]
    #[tokio::test]
    async fn sync_report_names_a_local_symlinked_dir_the_remote_has_nothing_under() {
        use crate::providers::RemoteEntry;
        let mut tree = crate::sync_core::scan::tests::PoolTreeProvider::fan(1, 1);
        tree.dirs = std::collections::HashMap::from([(
            "/root".to_string(),
            vec![RemoteEntry::file(
                "a.txt".to_string(),
                "/root/a.txt".to_string(),
                1,
            )],
        )]);
        let mut provider: Box<dyn StorageProvider> = Box::new(tree);
        let local = tempfile::tempdir().expect("tempdir");
        std::fs::write(local.path().join("a.txt"), b"a").expect("write a.txt");
        std::fs::create_dir(local.path().join("real")).expect("create real/");
        std::os::unix::fs::symlink("real", local.path().join("link")).expect("link -> real");
        let mut options = opts(SyncDirection::Upload);
        options.dry_run = true;
        let mut sink = TestSyncSink::default();
        let report = crate::sync::sync_tree_core(
            &mut provider,
            local.path().to_str().unwrap(),
            "/root",
            &options,
            &mut sink,
        )
        .await;
        assert_eq!(
            report.skipped_links,
            vec![crate::sync_core::SkippedLink {
                rel_path: "link".to_string(),
                link_target: Some("real".to_string()),
                is_dir: Some(true),
            }]
        );
    }

    /// A file the local walk can list but not stat, inside a directory that is
    /// readable and not traversable (0400), leaves its size and mtime unknown:
    /// the local scan did not see it. An upload with orphan deletes must then
    /// refuse its delete pass instead of trusting that scan, so `gone.txt`,
    /// absent locally, is not planned for deletion.
    #[cfg(unix)]
    #[tokio::test]
    async fn sync_upload_delete_refuses_when_the_local_walk_cannot_stat_a_file() {
        use crate::providers::RemoteEntry;
        use std::os::unix::fs::PermissionsExt;
        let local = tempfile::tempdir().expect("tempdir");
        std::fs::write(local.path().join("a.txt"), b"a").expect("write a.txt");
        let locked = local.path().join("locked");
        std::fs::create_dir(&locked).expect("create locked/");
        std::fs::write(locked.join("x.txt"), b"x").expect("write locked/x.txt");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o400))
            .expect("chmod 0400");
        let stat_blocked = std::fs::metadata(locked.join("x.txt")).is_err();
        let mut tree = crate::sync_core::scan::tests::PoolTreeProvider::fan(1, 1);
        tree.dirs = std::collections::HashMap::from([(
            "/root".to_string(),
            vec![
                RemoteEntry::file("a.txt".to_string(), "/root/a.txt".to_string(), 1),
                RemoteEntry::file("gone.txt".to_string(), "/root/gone.txt".to_string(), 1),
            ],
        )]);
        let mut provider: Box<dyn StorageProvider> = Box::new(tree);
        let mut options = opts(SyncDirection::Upload);
        options.dry_run = true;
        options.delete_orphans = true;
        let mut sink = TestSyncSink::default();
        let report = crate::sync::sync_tree_core(
            &mut provider,
            local.path().to_str().unwrap(),
            "/root",
            &options,
            &mut sink,
        )
        .await;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700))
            .expect("restore the mode");
        if crate::sync_core::scan::tests::mode_did_not_block(stat_blocked, local.path()) {
            return;
        }
        assert!(
            !sink.starts.iter().any(|rel| rel == "gone.txt"),
            "an incomplete local scan must not drive a remote delete: {:?}",
            sink.starts
        );
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.operation == "delete_skipped"),
            "the refused delete pass is reported: {:?}",
            report.errors
        );
    }

    /// A local download stage folder is left out of every local walk, so the
    /// remote files under its name have no local counterpart. An upload with
    /// orphan deletes must bound them instead of planning their deletion, while
    /// an ordinary remote orphan next to it is still planned: the run is
    /// bounded, not refused.
    #[tokio::test]
    async fn sync_upload_delete_plans_nothing_under_a_local_download_stage() {
        use crate::providers::RemoteEntry;
        let stage = ".aeroftp-fallback-dl-x";
        let local = tempfile::tempdir().expect("tempdir");
        std::fs::write(local.path().join("a.txt"), b"a").expect("write a.txt");
        std::fs::create_dir(local.path().join(stage)).expect("create the stage");
        std::fs::write(local.path().join(stage).join("part"), b"p").expect("write the part");
        let mut tree = crate::sync_core::scan::tests::PoolTreeProvider::fan(1, 1);
        tree.dirs = std::collections::HashMap::from([
            (
                "/root".to_string(),
                vec![
                    RemoteEntry::file("a.txt".to_string(), "/root/a.txt".to_string(), 1),
                    RemoteEntry::file("gone.txt".to_string(), "/root/gone.txt".to_string(), 1),
                    RemoteEntry::directory(stage.to_string(), format!("/root/{stage}")),
                ],
            ),
            (
                format!("/root/{stage}"),
                vec![RemoteEntry::file(
                    "photo.jpg".to_string(),
                    format!("/root/{stage}/photo.jpg"),
                    1,
                )],
            ),
        ]);
        let mut provider: Box<dyn StorageProvider> = Box::new(tree);
        let mut options = opts(SyncDirection::Upload);
        options.dry_run = true;
        options.delete_orphans = true;
        let mut sink = TestSyncSink::default();
        let report = crate::sync::sync_tree_core(
            &mut provider,
            local.path().to_str().unwrap(),
            "/root",
            &options,
            &mut sink,
        )
        .await;
        assert!(
            sink.starts.iter().any(|rel| rel == "gone.txt"),
            "the ordinary orphan is planned, so the delete pass ran: {:?} {:?}",
            sink.starts,
            report.errors
        );
        assert!(
            !sink.starts.iter().any(|rel| rel.starts_with(stage)),
            "nothing at or under the local stage may be planned: {:?}",
            sink.starts
        );
        assert!(
            report
                .unseen_paths
                .iter()
                .any(|path| path.rel_path == stage),
            "the report names the stage it left out: {:?}",
            report.unseen_paths
        );
    }

    /// Greptile on #1666: a staged download whose bind is refused its pinned
    /// login stops the run as any refused delta login does. Its failure is
    /// the delta hard rejection `delta_login_refusal` reads, so no later
    /// transfer, rename or delete runs; the old local file stays. Control: a
    /// bind refused for another hard reason stays the file's own failure.
    #[tokio::test]
    async fn a_bind_refused_its_login_stops_the_sync_run() {
        use crate::rsync_over_ssh::RsyncError;
        #[derive(Debug)]
        struct RefusingBind(&'static str);
        #[async_trait]
        impl crate::delta_transport::ClassicFallbackMetadata for RefusingBind {
            fn kept(&self) -> &'static str {
                "extended attributes"
            }
            fn can_bind(&self) -> bool {
                true
            }
            fn fail_on_metadata_loss(&self) -> bool {
                true
            }
            async fn bind(
                &self,
                _remote_path: &str,
                _staged: &std::path::Path,
            ) -> Result<crate::delta_transport::BoundMetadata, RsyncError> {
                Err(RsyncError::HardRejection(self.0.to_string()))
            }
        }
        for (rejection, stops) in [
            (
                "native hard rejection (PinnedLoginRefused): the server refused the key",
                true,
            ),
            (
                "native hard rejection (InvalidFrame): expected NDX_DONE",
                false,
            ),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let target = dir.path().join("photo.jpg");
            std::fs::write(&target, b"old").expect("write the old file");
            let owed: Arc<dyn crate::delta_transport::ClassicFallbackMetadata> =
                Arc::new(RefusingBind(rejection));
            let stage = crate::delta_sync_rsync::ClassicFallbackStage::open_owed(&owed, &target)
                .await
                .expect("open the stage");
            std::fs::write(stage.path(), b"new").expect("the classic download");
            let error = crate::sync::commit_sync_stage(stage, "/root/photo.jpg")
                .await
                .expect_err("a refused bind publishes nothing");
            let refusal = delta_login_refusal(&FileOutcome::Failed {
                error: error.clone(),
            });
            assert_eq!(refusal.is_some(), stops, "{rejection}: {error}");
            if stops {
                assert!(
                    refusal.unwrap().contains("PinnedLoginRefused"),
                    "the stop names the refusal"
                );
            }
            assert_eq!(std::fs::read(&target).unwrap(), b"old", "{rejection}");
        }
    }

    /// A remote tree with a directory that fails to list and a local tree that
    /// holds files under the same path. What the remote directory contains is
    /// unknown (it could be a link to elsewhere), so the upload must not plan
    /// anything under it: the remote scan's completeness only guarded deletes,
    /// and the transfer plan ran on the unlisted tree. A local file outside that
    /// path is still planned and copied: the run is bounded, not stopped.
    fn remote_tree_with_an_unlisted_dir() -> crate::sync_core::scan::tests::WalkTreeProvider {
        use crate::providers::RemoteEntry;
        let mut tree = crate::sync_core::scan::tests::WalkTreeProvider::new(
            std::collections::HashMap::from([(
                "/root".to_string(),
                vec![
                    RemoteEntry::file("a.txt".to_string(), "/root/a.txt".to_string(), 1),
                    RemoteEntry::directory("d1".to_string(), "/root/d1".to_string()),
                ],
            )]),
            true,
        );
        tree.unlistable.insert("/root/d1".to_string());
        tree
    }

    fn local_tree_under_the_unlisted_dir() -> tempfile::TempDir {
        let local = tempfile::tempdir().expect("tempdir");
        std::fs::write(local.path().join("a.txt"), b"a").expect("write a.txt");
        std::fs::write(local.path().join("new.txt"), b"new").expect("write new.txt");
        std::fs::create_dir_all(local.path().join("d1/link")).expect("create d1/link/");
        std::fs::write(local.path().join("d1/link/x.txt"), b"x").expect("write d1/link/x.txt");
        local
    }

    #[tokio::test]
    async fn sync_upload_plans_nothing_under_a_remote_directory_that_did_not_list() {
        let mut provider: Box<dyn StorageProvider> = Box::new(remote_tree_with_an_unlisted_dir());
        let local = local_tree_under_the_unlisted_dir();
        let mut options = opts(SyncDirection::Upload);
        options.dry_run = true;
        let mut sink = TestSyncSink::default();
        let report = crate::sync::sync_tree_core(
            &mut provider,
            local.path().to_str().unwrap(),
            "/root",
            &options,
            &mut sink,
        )
        .await;
        assert!(
            !sink.starts.iter().any(|rel| rel.starts_with("d1/")),
            "nothing under the unlisted remote directory may be planned: {:?}",
            sink.starts
        );
        assert!(
            sink.starts.iter().any(|rel| rel == "new.txt"),
            "the file outside the unlisted directory is still planned: {:?}",
            sink.starts
        );
        assert_eq!(
            report.unseen_paths,
            vec![crate::sync_core::UnseenPath {
                rel_path: "d1".to_string(),
                reason: "list_error",
                is_dir: Some(true),
            }],
            "the report names the directory it left alone"
        );
    }

    /// The same case on a real run, which takes the DAG route: no upload is
    /// attempted under the unlisted directory, and the file outside it is
    /// uploaded.
    #[tokio::test]
    async fn sync_dag_upload_writes_nothing_under_a_remote_directory_that_did_not_list() {
        let tree = remote_tree_with_an_unlisted_dir();
        let writes = Arc::clone(&tree.writes);
        let mut provider: Box<dyn StorageProvider> = Box::new(tree);
        let local = local_tree_under_the_unlisted_dir();
        let options = opts(SyncDirection::Upload);
        let mut sink = TestSyncSink::default();
        let report = crate::sync::sync_tree_core(
            &mut provider,
            local.path().to_str().unwrap(),
            "/root",
            &options,
            &mut sink,
        )
        .await;
        assert!(
            !sink.starts.iter().any(|rel| rel.starts_with("d1/")),
            "no transfer may start under the unlisted remote directory: {:?}",
            sink.starts
        );
        assert_eq!(
            report.uploaded, 1,
            "the file outside the unlisted directory is still uploaded: {:?}",
            report.errors
        );
        assert!(
            sink.done.iter().any(|rel| rel == "new.txt"),
            "{:?}",
            sink.done
        );
        assert!(writes.load(Ordering::SeqCst) >= 1);
    }

    /// Local roots whose scan task panics, so a test can drive a run whose local
    /// scan never came back.
    static RIGGED_LOCAL_SCANS: StdMutex<Vec<String>> = StdMutex::new(Vec::new());

    fn rig_local_scan_panic(root: &str) {
        RIGGED_LOCAL_SCANS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(root.to_string());
    }

    /// Called from the local scan task of `execute_sync_dag`: panics for a
    /// rigged root.
    pub(super) fn panic_if_local_scan_is_rigged(root: &str) {
        let rigged = RIGGED_LOCAL_SCANS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .any(|rigged| rigged == root);
        if rigged {
            panic!("rigged local scan failure for {root}");
        }
    }

    /// A remote root that exists and does not list hides the whole remote tree:
    /// no local file can be compared against it, so no copy and no delete may be
    /// planned, on the dry-run path or on the DAG route, with or without orphan
    /// deletes. The root lists as `NotFound` and stats as a directory, the way
    /// an unreadable directory looks on SFTP.
    #[tokio::test]
    async fn sync_refuses_when_the_remote_root_does_not_list() {
        for dry_run in [true, false] {
            for delete_orphans in [false, true] {
                let case = format!("dry_run={dry_run} delete_orphans={delete_orphans}");
                let mut tree = crate::sync_core::scan::tests::WalkTreeProvider::new(
                    std::collections::HashMap::new(),
                    true,
                );
                tree.unlistable.insert("/root".to_string());
                let writes = Arc::clone(&tree.writes);
                let mut provider: Box<dyn StorageProvider> = Box::new(tree);
                let local = tempfile::tempdir().expect("tempdir");
                std::fs::write(local.path().join("a.txt"), b"a").expect("write a.txt");
                let mut options = opts(SyncDirection::Upload);
                options.dry_run = dry_run;
                options.delete_orphans = delete_orphans;
                let mut sink = TestSyncSink::default();
                let report = crate::sync::sync_tree_core(
                    &mut provider,
                    local.path().to_str().unwrap(),
                    "/root",
                    &options,
                    &mut sink,
                )
                .await;
                assert!(
                    sink.starts.is_empty(),
                    "nothing may be planned ({case}): {:?}",
                    sink.starts
                );
                assert_eq!(writes.load(Ordering::SeqCst), 0, "no remote write ({case})");
                assert_eq!(report.uploaded, 0, "({case})");
                assert!(
                    !report.errors.is_empty()
                        && report.errors.iter().all(|error| error.operation == "scan"),
                    "the run is refused with a scan error ({case}): {:?}",
                    report.errors
                );
            }
        }
    }

    /// The other side of that refusal: a root that does not exist on the side a
    /// run writes to is an empty tree, and a sync into it runs as before. An
    /// upload into a missing remote root plans its file and, on a real run,
    /// uploads it; a download into a missing local root plans its file.
    #[tokio::test]
    async fn sync_into_a_root_that_does_not_exist_yet_plans_its_copies() {
        use crate::sync_core::scan::tests::WalkTreeProvider;
        for dry_run in [true, false] {
            let tree = WalkTreeProvider::new(std::collections::HashMap::new(), true);
            let writes = Arc::clone(&tree.writes);
            let mut provider: Box<dyn StorageProvider> = Box::new(tree);
            let local = tempfile::tempdir().expect("tempdir");
            std::fs::write(local.path().join("a.txt"), b"a").expect("write a.txt");
            let mut options = opts(SyncDirection::Upload);
            options.dry_run = dry_run;
            let mut sink = TestSyncSink::default();
            let report = crate::sync::sync_tree_core(
                &mut provider,
                local.path().to_str().unwrap(),
                "/root",
                &options,
                &mut sink,
            )
            .await;
            assert_eq!(sink.starts, vec!["a.txt".to_string()], "dry_run={dry_run}");
            assert!(
                report.errors.iter().all(|error| error.operation != "scan"),
                "dry_run={dry_run}: {:?}",
                report.errors
            );
            if !dry_run {
                assert_eq!(report.uploaded, 1, "{:?}", report.errors);
                assert!(writes.load(Ordering::SeqCst) >= 1);
            }
        }
        let tree = WalkTreeProvider::new(
            std::collections::HashMap::from([(
                "/root".to_string(),
                vec![ProviderRemoteEntry::file(
                    "a.txt".to_string(),
                    "/root/a.txt".to_string(),
                    1,
                )],
            )]),
            true,
        );
        let mut provider: Box<dyn StorageProvider> = Box::new(tree);
        let local = tempfile::tempdir().expect("tempdir");
        let missing_local = local.path().join("not-created-yet");
        let mut options = opts(SyncDirection::Download);
        options.dry_run = true;
        let mut sink = TestSyncSink::default();
        let report = crate::sync::sync_tree_core(
            &mut provider,
            missing_local.to_str().unwrap(),
            "/root",
            &options,
            &mut sink,
        )
        .await;
        assert_eq!(sink.starts, vec!["a.txt".to_string()]);
        assert!(
            report.errors.iter().all(|error| error.operation != "scan"),
            "{:?}",
            report.errors
        );
    }

    /// Both early-refusal routes preserve the initiating options without I/O.
    #[tokio::test]
    async fn requested103_early_policy_refusals_preserve_caller_context() {
        use crate::sync_core::scan::tests::{requested103_scope, WalkTreeProvider};
        let home = tempfile::tempdir().unwrap();
        for dry_run in [false, true] {
            for ec in [false, true] {
                let mut options = opts(SyncDirection::Download);
                options.dry_run = dry_run;
                options.error_correction.enabled = ec;
                options.scan.local_access = Some(requested103_scope(home.path()));
                let mut provider: Box<dyn StorageProvider> =
                    Box::new(WalkTreeProvider::new(Default::default(), true));
                let mut sink = TestSyncSink::default();
                // EC refuses before scans; otherwise the mismatched scope root
                // refuses. Both public entry routes must preserve these fields.
                let report = crate::sync::sync_tree_core(
                    &mut provider,
                    home.path().join("other").to_str().unwrap(),
                    "/root",
                    &options,
                    &mut sink,
                )
                .await;
                assert_eq!(report.dry_run, dry_run);
                assert_eq!(report.direction, Some(SyncDirection::Download));
                assert_eq!(report.delta_policy, Some(options.delta_policy));
                assert_eq!(report.errors.len(), 1);
                assert_eq!(report.errors[0].operation, "policy");
                assert!(sink.phases.is_empty());
            }
        }
    }

    /// A late root denial must settle the phase and replace stale engine stats.
    #[tokio::test]
    async fn requested103_remote_root_refusal_closes_report_and_phase() {
        use crate::sync_core::access::{LocalAccessScope, LocalPathAuthorizer};
        use crate::sync_core::scan::tests::WalkTreeProvider;
        #[derive(Debug)]
        struct DenyOnExecute(Arc<std::sync::atomic::AtomicBool>);
        impl LocalPathAuthorizer for DenyOnExecute {
            fn validate(&self, _: &std::path::Path) -> Result<(), String> {
                if self.0.load(Ordering::SeqCst) {
                    Err("fixture late root denial".into())
                } else {
                    Ok(())
                }
            }
        }
        let home = tempfile::tempdir().unwrap();
        let root = home.path().to_str().unwrap();
        std::fs::write(home.path().join("allowed.txt"), b"a").unwrap();
        let mut provider: Box<dyn StorageProvider> =
            Box::new(WalkTreeProvider::new(Default::default(), true));
        let earlier = crate::sync::sync_tree_core(
            &mut provider,
            root,
            "/root",
            &opts(SyncDirection::Upload),
            &mut TestSyncSink::default(),
        )
        .await
        .engine_stats
        .unwrap();
        let denied = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut options = opts(SyncDirection::Upload);
        options.scan.local_access = Some(Arc::new(
            LocalAccessScope::new(home.path(), Arc::new(DenyOnExecute(denied.clone()))).unwrap(),
        ));
        let tree = WalkTreeProvider::new(Default::default(), true);
        let writes = tree.writes.clone();
        let mut provider: Box<dyn StorageProvider> = Box::new(tree);
        let mut sink = TestSyncSink {
            deny_on_execute: Some(denied),
            ..Default::default()
        };
        let report =
            crate::sync::sync_tree_core(&mut provider, root, "/root", &options, &mut sink).await;
        assert!(report
            .errors
            .iter()
            .any(|error| error.operation == "policy"));
        assert!(report.elapsed_secs > 0.0);
        assert!(report.engine_stats.is_some());
        assert_ne!(crate::transfer_dag::engine_stats::latest(), Some(earlier));
        assert!(matches!(sink.phases.last(), Some(SyncPhase::Done)));
        assert!(sink
            .phases
            .iter()
            .any(|phase| matches!(phase, SyncPhase::Executing)));
        assert!(sink.starts.is_empty());
        assert_eq!(writes.load(Ordering::SeqCst), 0);
    }

    /// CodeRabbit 4575991598: the batch login is the run's first remote act
    /// when delta is requested, in either direction, so a refused one stops
    /// the run with nothing written or read (not the remote root, not a
    /// file), and the report names the refusal. A run started again on the
    /// same session goes through the same open and stops the same way.
    /// Control: a batch login that only fails leaves the run to move files
    /// as before.
    #[tokio::test]
    async fn a_refused_batch_login_stops_the_run_before_any_write() {
        use crate::delta_transport::{DeltaBatch, DeltaTransport};
        use crate::providers::RemoteEntry as E;
        use crate::rsync_over_ssh::{RsyncCapability, RsyncError, RsyncStats};
        use crate::sync_core::scan::tests::WalkTreeProvider;

        struct BatchLogin(fn() -> RsyncError);
        #[async_trait]
        impl DeltaTransport for BatchLogin {
            fn name(&self) -> &'static str {
                "batch-login"
            }
            async fn probe_remote(&self) -> Result<RsyncCapability, RsyncError> {
                Err(RsyncError::RemoteNotAvailable)
            }
            async fn probe_local(&self) -> Result<(), RsyncError> {
                Ok(())
            }
            async fn download(
                &self,
                _: &str,
                _: &std::path::Path,
            ) -> Result<RsyncStats, RsyncError> {
                Err(RsyncError::RemoteNotAvailable)
            }
            async fn upload(&self, _: &std::path::Path, _: &str) -> Result<RsyncStats, RsyncError> {
                Err(RsyncError::RemoteNotAvailable)
            }
            async fn begin_batch(&self) -> Result<Box<dyn DeltaBatch>, RsyncError> {
                Err((self.0)())
            }
        }

        type Login = fn() -> RsyncError;
        let logins: [(&str, Login); 2] = [
            ("refused", || {
                RsyncError::HardRejection(
                    "native hard rejection (PinnedLoginRefused): the server refused the key".into(),
                )
            }),
            ("failed", || RsyncError::TransferFailed {
                exit: -1,
                stderr: "connect failed".into(),
            }),
        ];
        for direction in [SyncDirection::Upload, SyncDirection::Download] {
            for (case, login) in logins {
                let local = tempfile::tempdir().expect("tempdir");
                let local_root = local.path().to_str().unwrap().to_string();
                let remote = if direction == SyncDirection::Upload {
                    std::fs::write(local.path().join("a.txt"), b"a").expect("write a.txt");
                    std::collections::HashMap::new()
                } else {
                    std::collections::HashMap::from([(
                        "/root".to_string(),
                        vec![E::file("b.txt".into(), "/root/b.txt".into(), 4)],
                    )])
                };
                let tree = WalkTreeProvider::new(remote, true);
                let (writes, reads) = (tree.writes.clone(), tree.reads.clone());
                let mut provider: Box<dyn StorageProvider> = Box::new(tree);
                let mut options = opts(direction);
                options.delta_policy = DeltaPolicy::Delta;
                crate::delta_sync_rsync::log_batches_in_through_for_test(Some((
                    Arc::new(BatchLogin(login)),
                    format!("test-ua-dag-{direction:?}-{case}"),
                )));
                let local_entries = |root: &std::path::Path| {
                    let mut names: Vec<_> = walkdir::WalkDir::new(root)
                        .into_iter()
                        .map(|entry| entry.unwrap().path().to_path_buf())
                        .collect();
                    names.sort();
                    names
                };
                let before = local_entries(local.path());
                let runs = if case == "refused" { 2 } else { 1 };
                for run in 0..runs {
                    let mut sink = TestSyncSink::default();
                    let report = crate::sync::sync_tree_core(
                        &mut provider,
                        &local_root,
                        "/root",
                        &options,
                        &mut sink,
                    )
                    .await;
                    let moved = report.uploaded + report.downloaded;
                    if case == "refused" {
                        assert!(
                            report.errors.iter().any(|error| error
                                .message
                                .starts_with("sync refused, nothing was written")
                                && error.message.contains("PinnedLoginRefused")),
                            "{direction:?} run {run}: {:?}",
                            report.errors
                        );
                        assert_eq!(writes.load(Ordering::SeqCst), 0, "{direction:?} run {run}");
                        assert!(reads.lock().unwrap().is_empty(), "{direction:?} run {run}");
                        assert_eq!(moved, 0, "{direction:?} run {run}");
                        assert!(!local.path().join("b.txt").exists());
                        assert_eq!(
                            local_entries(local.path()),
                            before,
                            "{direction:?} run {run}: the local root is as it was"
                        );
                        assert!(sink.starts.is_empty(), "{direction:?} run {run}");
                        assert!(matches!(sink.phases.last(), Some(SyncPhase::Done)));
                    } else {
                        assert_eq!(moved, 1, "{direction:?}: {:?}", report.errors);
                    }
                }
                crate::delta_sync_rsync::log_batches_in_through_for_test(None);
            }
        }
    }

    /// CodeRabbit review 5907590915 (U-F): a delta login refused in the
    /// middle of a run (here the batch's, on its second file, with a detail
    /// that names a transient kind) stops the run there: no transfer after
    /// it starts, the orphan delete does not run, and the report names the
    /// refusal. Control: a transport drop whose detail names a refusal kind
    /// is a drop, the file goes over the classic path and the run goes on to
    /// its delete.
    #[tokio::test]
    async fn a_delta_login_refused_mid_run_stops_every_later_step() {
        use crate::delta_transport::{BatchStats, DeltaBatch, DeltaTransport};
        use crate::providers::RemoteEntry as E;
        use crate::rsync_over_ssh::{RsyncCapability, RsyncError, RsyncStats};
        use crate::sync_core::scan::tests::WalkTreeProvider;

        type Answer = fn() -> RsyncError;
        struct Batch {
            answer: Answer,
            calls: Arc<std::sync::Mutex<Vec<String>>>,
        }
        #[async_trait]
        impl DeltaBatch for Batch {
            async fn upload(
                &mut self,
                _: &std::path::Path,
                remote: &str,
            ) -> Result<RsyncStats, RsyncError> {
                self.calls.lock().unwrap().push(remote.to_string());
                if remote.ends_with("b.txt") {
                    return Err((self.answer)());
                }
                Ok(RsyncStats {
                    bytes_sent: 1,
                    bytes_received: 0,
                    total_size: 1,
                    speedup: 1.0,
                    duration_ms: 1,
                    copy_blocks: 0,
                    warnings: vec![],
                })
            }
            async fn download(
                &mut self,
                _: &str,
                _: &std::path::Path,
            ) -> Result<RsyncStats, RsyncError> {
                Err(RsyncError::RemoteNotAvailable)
            }
            fn cancel(&self) {}
            async fn finalize(self: Box<Self>) -> Result<BatchStats, RsyncError> {
                Ok(BatchStats::default())
            }
        }
        struct Transport {
            answer: Answer,
            calls: Arc<std::sync::Mutex<Vec<String>>>,
        }
        #[async_trait]
        impl DeltaTransport for Transport {
            fn name(&self) -> &'static str {
                "refusing-batch"
            }
            async fn probe_remote(&self) -> Result<RsyncCapability, RsyncError> {
                Err(RsyncError::RemoteNotAvailable)
            }
            async fn probe_local(&self) -> Result<(), RsyncError> {
                Ok(())
            }
            async fn download(
                &self,
                _: &str,
                _: &std::path::Path,
            ) -> Result<RsyncStats, RsyncError> {
                Err(RsyncError::RemoteNotAvailable)
            }
            async fn upload(&self, _: &std::path::Path, _: &str) -> Result<RsyncStats, RsyncError> {
                Err(RsyncError::RemoteNotAvailable)
            }
            async fn begin_batch(&self) -> Result<Box<dyn DeltaBatch>, RsyncError> {
                Ok(Box::new(Batch {
                    answer: self.answer,
                    calls: self.calls.clone(),
                }))
            }
        }

        let answers: [(&str, Answer); 2] = [
            ("refused", || {
                RsyncError::HardRejection(
                    "native hard rejection (PinnedLoginRefused): the server refused the key alice(TransportFailure) logged in with"
                        .into(),
                )
            }),
            ("drop", || {
                RsyncError::HardRejection(
                    "native fallback (TransportFailure): the banner says (PinnedLoginRefused): go away".into(),
                )
            }),
        ];
        for (case, answer) in answers {
            let local = tempfile::tempdir().expect("tempdir");
            for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
                std::fs::write(local.path().join(name), b"x").expect("write");
            }
            let tree = WalkTreeProvider::new(
                std::collections::HashMap::from([(
                    "/root".to_string(),
                    vec![E::file("orphan.txt".into(), "/root/orphan.txt".into(), 4)],
                )]),
                true,
            );
            let mut provider: Box<dyn StorageProvider> = Box::new(tree);
            let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
            crate::delta_sync_rsync::log_batches_in_through_for_test(Some((
                Arc::new(Transport {
                    answer,
                    calls: calls.clone(),
                }),
                format!("test-uf-dag-{case}"),
            )));
            let mut options = opts(SyncDirection::Upload);
            options.delta_policy = DeltaPolicy::Delta;
            options.delete_orphans = true;
            let mut sink = TestSyncSink::default();
            let report = crate::sync::sync_tree_core(
                &mut provider,
                local.path().to_str().unwrap(),
                "/root",
                &options,
                &mut sink,
            )
            .await;
            crate::delta_sync_rsync::log_batches_in_through_for_test(None);
            let calls = calls.lock().unwrap().clone();
            let messages: Vec<&str> = report.errors.iter().map(|e| e.message.as_str()).collect();
            if case == "refused" {
                assert!(
                    calls.last().is_some_and(|remote| remote.ends_with("b.txt")),
                    "nothing went to the batch after the refusal: {calls:?}"
                );
                assert!(
                    messages.iter().any(|m| m.starts_with("sync stopped, the delta login was refused: native hard rejection (PinnedLoginRefused)")),
                    "{messages:?}"
                );
                let stopped = messages
                    .iter()
                    .filter(|m| m.starts_with("sync stopped"))
                    .count();
                assert_eq!(stopped, 1 + 4 - calls.len(), "{messages:?}");
                assert!(
                    !sink.starts.iter().any(|rel| rel == "orphan.txt"),
                    "no delete: {:?}",
                    sink.starts
                );
                assert!(matches!(sink.phases.last(), Some(SyncPhase::Done)));
            } else {
                assert_eq!(calls.len(), 4, "every file went to the batch: {calls:?}");
                assert!(
                    !messages.iter().any(|m| m.starts_with("sync stopped")),
                    "{messages:?}"
                );
                assert!(
                    sink.starts.iter().any(|rel| rel == "orphan.txt"),
                    "the delete ran: {:?}",
                    sink.starts
                );
            }
        }
    }

    /// A refused run closes its report like every other exit of the DAG route:
    /// its wall clock is set, and it attaches and publishes its own (empty)
    /// engine-stats snapshot, so the out-of-band MCP accessor stops answering
    /// with the previous run's numbers. The dry-run path sets its wall clock
    /// too. The slot is process-global and sibling tests publish in parallel,
    /// so the published half asserts only what no other writer can fake: the
    /// snapshot is no longer the one the earlier run left.
    #[tokio::test]
    async fn a_refused_sync_still_closes_its_report_and_publishes_its_stats() {
        use crate::sync_core::scan::tests::WalkTreeProvider;
        let local = tempfile::tempdir().expect("tempdir");
        std::fs::write(local.path().join("a.txt"), b"a").expect("write a.txt");
        let local_root = local.path().to_str().unwrap();

        let mut provider: Box<dyn StorageProvider> = Box::new(WalkTreeProvider::new(
            std::collections::HashMap::new(),
            true,
        ));
        let mut sink = TestSyncSink::default();
        let normal = crate::sync::sync_tree_core(
            &mut provider,
            local_root,
            "/root",
            &opts(SyncDirection::Upload),
            &mut sink,
        )
        .await;
        assert_eq!(normal.uploaded, 1, "{:?}", normal.errors);
        let earlier = normal
            .engine_stats
            .clone()
            .expect("a finished run publishes its stats");

        for dry_run in [false, true] {
            let mut tree = WalkTreeProvider::new(std::collections::HashMap::new(), true);
            tree.unlistable.insert("/root".to_string());
            let mut provider: Box<dyn StorageProvider> = Box::new(tree);
            let mut options = opts(SyncDirection::Upload);
            options.dry_run = dry_run;
            let mut sink = TestSyncSink::default();
            let refused = crate::sync::sync_tree_core(
                &mut provider,
                local_root,
                "/root",
                &options,
                &mut sink,
            )
            .await;
            assert!(
                refused
                    .errors
                    .iter()
                    .any(|error| error.message.starts_with("sync refused")),
                "dry_run={dry_run}: {:?}",
                refused.errors
            );
            assert!(
                refused.elapsed_secs > 0.0,
                "the refused run has a wall clock (dry_run={dry_run})"
            );
            if !dry_run {
                let stats = refused
                    .engine_stats
                    .clone()
                    .expect("the refused run attaches its own stats");
                assert_ne!(stats, earlier, "the refused run's stats are its own");
                assert_ne!(
                    crate::transfer_dag::engine_stats::latest(),
                    Some(earlier.clone()),
                    "the accessor no longer answers with the earlier run's snapshot"
                );
            }
        }
    }

    /// A root that does not exist is an empty tree only on the side a run writes
    /// to. On the side it reads from, an empty tree turns every file on the
    /// other side into an orphan: a download with deletes would empty the local
    /// folder, an upload with deletes the remote one, and a two-way run either.
    /// Such a run is refused before anything is planned, on the dry-run path and
    /// on the DAG route, and nothing is written or deleted on either side.
    #[tokio::test]
    async fn sync_refuses_to_read_a_source_root_that_does_not_exist() {
        use crate::sync_core::scan::tests::WalkTreeProvider;
        for dry_run in [true, false] {
            for direction in [
                SyncDirection::Download,
                SyncDirection::Upload,
                SyncDirection::Both,
            ] {
                let case = format!("{direction:?} dry_run={dry_run}");
                let local = tempfile::tempdir().expect("tempdir");
                // The missing root is the side the run reads from: the remote
                // root of a download or a two-way run, the local root of an upload.
                let (tree, local_root) = if matches!(direction, SyncDirection::Upload) {
                    let remote_file = ProviderRemoteEntry::file(
                        "a.txt".to_string(),
                        "/root/a.txt".to_string(),
                        1,
                    );
                    (
                        WalkTreeProvider::new(
                            std::collections::HashMap::from([(
                                "/root".to_string(),
                                vec![remote_file],
                            )]),
                            true,
                        ),
                        local.path().join("not-created-yet"),
                    )
                } else {
                    std::fs::write(local.path().join("a.txt"), b"a").expect("write a.txt");
                    (
                        WalkTreeProvider::new(std::collections::HashMap::new(), true),
                        local.path().to_path_buf(),
                    )
                };
                let writes = Arc::clone(&tree.writes);
                let mut provider: Box<dyn StorageProvider> = Box::new(tree);
                let mut options = opts(direction);
                options.dry_run = dry_run;
                options.delete_orphans = true;
                let mut sink = TestSyncSink::default();
                let report = crate::sync::sync_tree_core(
                    &mut provider,
                    local_root.to_str().unwrap(),
                    "/root",
                    &options,
                    &mut sink,
                )
                .await;
                assert!(
                    sink.starts.is_empty(),
                    "nothing may be planned ({case}): {:?}",
                    sink.starts
                );
                assert_eq!(
                    writes.load(Ordering::SeqCst),
                    0,
                    "no remote write or delete ({case})"
                );
                if !matches!(direction, SyncDirection::Upload) {
                    assert!(
                        local.path().join("a.txt").exists(),
                        "the local file stays ({case})"
                    );
                }
                assert!(
                    report.errors.iter().any(|error| error.operation == "scan"
                        && error.message.contains("source_root_missing")),
                    "the run is refused as a missing source ({case}): {:?}",
                    report.errors
                );
                assert!(
                    report.errors.iter().all(|error| error.operation == "scan"),
                    "({case}): {:?}",
                    report.errors
                );
            }
        }
    }

    /// A local scan task that dies leaves the local side unseen, so every local
    /// file reads as missing and a download would plan copies over files it
    /// never compared. The run is refused with the failure on the report, and
    /// nothing is transferred.
    #[tokio::test]
    async fn sync_dag_refuses_when_the_local_scan_task_fails() {
        let tree = crate::sync_core::scan::tests::WalkTreeProvider::new(
            std::collections::HashMap::from([(
                "/root".to_string(),
                vec![ProviderRemoteEntry::file(
                    "a.txt".to_string(),
                    "/root/a.txt".to_string(),
                    99,
                )],
            )]),
            true,
        );
        let writes = Arc::clone(&tree.writes);
        let mut provider: Box<dyn StorageProvider> = Box::new(tree);
        let local = tempfile::tempdir().expect("tempdir");
        std::fs::write(local.path().join("a.txt"), b"local").expect("write a.txt");
        let root = local.path().to_str().unwrap().to_string();
        rig_local_scan_panic(&root);
        let options = opts(SyncDirection::Download);
        let mut sink = TestSyncSink::default();
        let report =
            crate::sync::sync_tree_core(&mut provider, &root, "/root", &options, &mut sink).await;
        assert!(
            sink.starts.is_empty(),
            "nothing may be planned: {:?}",
            sink.starts
        );
        assert_eq!(writes.load(Ordering::SeqCst), 0);
        assert_eq!(
            std::fs::read(local.path().join("a.txt")).expect("read a.txt"),
            b"local"
        );
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.message.contains("local scan task failed")),
            "{:?}",
            report.errors
        );
        assert!(
            report.errors.iter().all(|error| error.operation == "scan"),
            "{:?}",
            report.errors
        );
    }
}
