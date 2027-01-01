// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Cross-profile transfer Tauri commands.
//!
//! Exposes plan/execute/cancel for cross-profile transfers via the Tauri IPC
//! bridge, reusing the core engine from `cross_profile_transfer.rs`.

use crate::ai_tools::{
    create_copy_destination, create_temp_provider_expecting, load_saved_servers, SavedServerInfo,
};
use crate::cross_profile_transfer::{
    copy_one_file_with_options, failures_with_tally_gap, plan_transfer, skip_existing_decision,
    skip_existing_probe_message, CopyFileOutcome, CrossProfileCopyOptions, CrossProfileFileFailure,
    CrossProfileTransferEntry, CrossProfileTransferPlan, CrossProfileTransferRequest,
    SkipExistingDecision,
};
use crate::transfer_domain::{
    TransferBatchConfig, TransferDirection, TransferEntry, TransferFailure, TransferFailureKind,
    TransferOutcome,
};
use crate::transfer_event_sink::NoopTransferSink;
use crate::transfer_orchestrator::{execute_batch, TransferBatch, TransferExecutor};
use crate::util::{AbortOnDrop, ProviderGuard};
use crate::{TransferEvent, TransferProgress};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::AppHandle;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

const PLAN_TTL_MS: u64 = 15 * 60 * 1000;
const PLAN_SWEEP_INTERVAL: Duration = Duration::from_secs(60);
const CROSS_PROFILE_MAX_CONCURRENT: u32 = 4;
const CROSS_PROFILE_MAX_RETRY: u32 = 3;
const CROSS_PROFILE_RETRY_DELAY: Duration = Duration::from_secs(1);

/// One side of a planned copy. The copy opens its servers again after the
/// plan, once for each file: only while the profile still connects where it
/// did, and to the container it opened then.
#[derive(Debug, Clone)]
pub(crate) struct PlannedServer {
    pub(crate) server: SavedServerInfo,
    pub(crate) container: Option<String>,
    pub(crate) role: &'static str,
}

impl PlannedServer {
    pub(crate) async fn open(&self) -> Result<Box<dyn crate::providers::StorageProvider>, String> {
        let expected = self.server.identity.as_deref();
        let mut provider = if self.role == "destination" {
            create_copy_destination(&self.server, expected).await?
        } else {
            create_temp_provider_expecting(&self.server, expected).await?
        };
        if provider.opened_container() != self.container {
            let _ = provider.disconnect().await;
            return Err(format!(
                "'{}' opens another container than when this copy was planned. Plan the copy again.",
                self.server.name
            ));
        }
        Ok(provider)
    }
}

/// See [`CrossProfilePlanResponse::target_digest`]. A digest, because an
/// identity names the host and the user of a profile.
fn target_digest(source: &PlannedServer, dest: &PlannedServer) -> String {
    use sha2::{Digest, Sha256};
    let side = |side: &PlannedServer| (side.server.identity.clone(), side.container.clone());
    let opened = serde_json::json!([side(source), side(dest)]);
    let bound = serde_json::json!([source.server.account, dest.server.account, opened]);
    hex::encode(Sha256::digest(bound.to_string()))
}

#[derive(Debug, Clone)]
struct StoredCrossProfilePlan {
    source: PlannedServer,
    dest: PlannedServer,
    request: CrossProfileTransferRequest,
    plan: CrossProfileTransferPlan,
    source_mtime_precision: Option<Duration>,
    created_at_ms: u64,
}

// ── State ──────────────────────────────────────────────────────────────────

/// Managed state for cross-profile transfers, holding approved plans and per-transfer cancel flags.
pub struct CrossProfileState {
    approved_plans: Arc<Mutex<HashMap<String, StoredCrossProfilePlan>>>,
    cancel_tokens: Mutex<HashMap<String, CancellationToken>>,
    // Background sweeper task. Spawned lazily by `ensure_sweeper_started`
    // from inside an async Tauri command: `new()` runs during
    // `builder.manage(...)` which is before the Tokio runtime is alive,
    // and even the sync `setup` hook isn't inside a runtime context.
    sweeper: std::sync::Mutex<Option<AbortOnDrop<()>>>,
}

impl CrossProfileState {
    pub fn new() -> Self {
        Self {
            approved_plans: Arc::new(Mutex::new(HashMap::new())),
            cancel_tokens: Mutex::new(HashMap::new()),
            sweeper: std::sync::Mutex::new(None),
        }
    }

    /// Idempotent: arm the periodic TTL sweeper on the first write. Safe to
    /// call from any async context; a second call is a no-op.
    fn ensure_sweeper_started(&self) {
        let mut guard = self.sweeper.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_some() {
            return;
        }
        let plans = Arc::clone(&self.approved_plans);
        *guard = Some(AbortOnDrop::spawn(async move {
            let mut interval = tokio::time::interval(PLAN_SWEEP_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                let cutoff = now_ms().saturating_sub(PLAN_TTL_MS);
                let mut locked = plans.lock().await;
                locked.retain(|_, item| item.created_at_ms >= cutoff);
            }
        }));
    }
}

// ── Request / Response types ───────────────────────────────────────────────

/// Request from the frontend to plan a cross-profile transfer.
#[derive(Debug, Clone, Deserialize)]
pub struct CrossProfilePlanRequest {
    pub source_profile_id: String,
    pub dest_profile_id: String,
    pub source_path: String,
    pub dest_path: String,
    pub recursive: bool,
    pub skip_existing: bool,
}

/// Response returned after planning, with a backend-issued plan ID required for execution.
#[derive(Debug, Clone, Serialize)]
pub struct CrossProfilePlanResponse {
    pub plan_id: String,
    pub source_profile_id: String,
    pub dest_profile_id: String,
    pub source_profile: String,
    pub dest_profile: String,
    pub entries: Vec<CrossProfileTransferEntry>,
    pub directories: Vec<CrossProfileTransferEntry>,
    pub total_files: u64,
    pub total_bytes: u64,
    /// Digest of what both sides opened. A copy of several entries makes one
    /// plan for each, and stops when this differs from the first one's.
    pub target_digest: String,
}

/// Request to execute a previously planned transfer.
#[derive(Debug, Clone, Deserialize)]
pub struct CrossProfileExecuteRequest {
    pub plan_id: String,
}

/// Summary returned to the frontend after execution.
#[derive(Debug, Clone, Serialize)]
pub struct CrossProfileTransferSummary {
    pub transfer_id: String,
    pub planned_files: u64,
    pub transferred_files: u64,
    pub skipped_files: u64,
    pub failed_files: u64,
    /// Planned files that did not land in transferred, skipped, or failed
    /// before reconciliation, plus per-file errors when the runner has them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<crate::cross_profile_transfer::CrossProfileFileFailure>,
    pub total_bytes: u64,
    pub duration_ms: u64,
}

// ── Helpers ────────────────────────────────────────────────────────────────

fn emit_transfer_event(app: &AppHandle, event: TransferEvent) {
    crate::transfer_event_sink::emit_gui_transfer_event(app, event);
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::from_secs(0))
        .as_millis() as u64
}

fn validate_remote_path(path: &str, label: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err(format!("{} must not be empty", label));
    }
    if path.len() > 4096 {
        return Err(format!("{} exceeds 4096 characters", label));
    }
    if path.contains('\0') {
        return Err(format!("{} contains null bytes", label));
    }
    if path.starts_with('-') {
        return Err(format!(
            "{} must not start with '-' (argument injection risk)",
            label
        ));
    }

    let normalized = path.replace('\\', "/");
    for component in normalized.split('/') {
        if component == ".." {
            return Err(format!("{} must not contain '..' path traversal", label));
        }
    }

    Ok(())
}

fn resolve_server_by_id(
    servers: &[SavedServerInfo],
    profile_id: &str,
) -> Result<SavedServerInfo, String> {
    servers
        .iter()
        .find(|server| server.id == profile_id)
        .cloned()
        .ok_or_else(|| format!("Saved profile '{}' not found", profile_id))
}

async fn store_plan(state: &CrossProfileState, plan_id: String, stored: StoredCrossProfilePlan) {
    state.ensure_sweeper_started();
    let mut plans = state.approved_plans.lock().await;
    let cutoff = now_ms().saturating_sub(PLAN_TTL_MS);
    plans.retain(|_, item| item.created_at_ms >= cutoff);
    plans.insert(plan_id, stored);
}

async fn take_plan(
    state: &CrossProfileState,
    plan_id: &str,
) -> Result<StoredCrossProfilePlan, String> {
    let mut plans = state.approved_plans.lock().await;
    let cutoff = now_ms().saturating_sub(PLAN_TTL_MS);
    plans.retain(|_, item| item.created_at_ms >= cutoff);
    plans.remove(plan_id).ok_or_else(|| {
        "Transfer plan not found or expired. Rebuild the plan and approve it again.".to_string()
    })
}

async fn register_cancel_token(state: &CrossProfileState, transfer_id: &str) -> CancellationToken {
    let cancel_token = CancellationToken::new();
    let mut tokens = state.cancel_tokens.lock().await;
    tokens.insert(transfer_id.to_string(), cancel_token.clone());
    cancel_token
}

async fn clear_cancel_token(state: &CrossProfileState, transfer_id: &str) {
    let mut tokens = state.cancel_tokens.lock().await;
    tokens.remove(transfer_id);
}

struct CrossProfileBatchCounters {
    transferred: AtomicU64,
    skipped: AtomicU64,
    failed: AtomicU64,
    terminal: AtomicU64,
    bytes_transferred: AtomicU64,
    cancel_emitted: AtomicBool,
    /// File errors already counted in `failed`. A std mutex: `emit_file_error`
    /// is synchronous and does not hold the guard across an await.
    failures: std::sync::Mutex<Vec<CrossProfileFileFailure>>,
}

impl CrossProfileBatchCounters {
    fn new() -> Self {
        Self {
            transferred: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            terminal: AtomicU64::new(0),
            bytes_transferred: AtomicU64::new(0),
            cancel_emitted: AtomicBool::new(false),
            failures: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn record_failure(&self, failure: CrossProfileFileFailure) {
        self.failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(failure);
    }

    fn record_file_error(&self, failure: CrossProfileFileFailure) {
        self.failed.fetch_add(1, Ordering::Relaxed);
        self.terminal.fetch_add(1, Ordering::Relaxed);
        self.record_failure(failure);
    }

    fn take_failures(&self) -> Vec<CrossProfileFileFailure> {
        std::mem::take(
            &mut *self
                .failures
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }
}

struct CrossProfileExecutor {
    app: AppHandle,
    transfer_id: String,
    source: PlannedServer,
    dest: PlannedServer,
    skip_existing: bool,
    source_mtime_precision: Option<Duration>,
    cancel_token: CancellationToken,
    total: u64,
    speed_meter: crate::transfer_speed::SpeedMeter,
    counters: Arc<CrossProfileBatchCounters>,
}

#[async_trait]
impl TransferExecutor for CrossProfileExecutor {
    async fn execute(&self, entry: TransferEntry) -> TransferOutcome {
        self.execute_entry(entry).await
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_entry_with<OpenFut, CopyFut>(
    entry: &TransferEntry,
    skip_existing: bool,
    source_mtime_precision: Option<Duration>,
    cancel_token: &CancellationToken,
    open_dest: impl FnOnce() -> OpenFut,
    mut copy_once: impl FnMut(bool) -> CopyFut,
    on_cancelled: impl Fn(),
    on_skip: impl Fn(),
    on_start: impl Fn(),
    on_complete: impl Fn(),
    on_error: impl Fn(&crate::providers::ProviderError),
) -> TransferOutcome
where
    OpenFut:
        std::future::Future<Output = Result<Box<dyn crate::providers::StorageProvider>, String>>,
    CopyFut: std::future::Future<Output = Result<CopyFileOutcome, crate::providers::ProviderError>>,
{
    if cancel_token.is_cancelled() {
        on_cancelled();
        return transfer_cancelled();
    }

    let mut create_only = false;
    if skip_existing {
        match open_dest().await {
            Ok(provider) => {
                let mut dest = ProviderGuard::new(provider, "destination");
                match probe_skip_existing(source_mtime_precision, dest.provider_mut(), entry).await
                {
                    Ok(SkipExistingDecision::Skip) => {
                        let _ = dest.disconnect().await;
                        on_skip();
                        return TransferOutcome::Skipped {
                            reason: "Skipped existing destination file".to_string(),
                        };
                    }
                    Ok(SkipExistingDecision::Copy) => {
                        let _ = dest.disconnect().await;
                    }
                    Ok(SkipExistingDecision::CreateOnly) => {
                        let _ = dest.disconnect().await;
                        create_only = true;
                    }
                    Err(err) => {
                        let _ = dest.disconnect().await;
                        if cancel_token.is_cancelled() {
                            on_cancelled();
                            return transfer_cancelled();
                        }
                        let error = skip_probe_failure_error(&entry.local_path, &err);
                        on_error(&error);
                        return transfer_failed(error.to_string());
                    }
                }
            }
            Err(err) => {
                if cancel_token.is_cancelled() {
                    on_cancelled();
                    return transfer_cancelled();
                }
                let error = skip_probe_failure_error(
                    &entry.local_path,
                    &crate::providers::ProviderError::ConnectionFailed(err),
                );
                on_error(&error);
                return transfer_failed(error.to_string());
            }
        }
    }

    on_start();

    let mut last_attempt_err = String::new();
    for attempt in 1..=CROSS_PROFILE_MAX_RETRY {
        if cancel_token.is_cancelled() {
            on_cancelled();
            return transfer_cancelled();
        }

        let result = copy_once(create_only).await;
        match result {
            Ok(CopyFileOutcome::Copied) => {
                on_complete();
                return TransferOutcome::Success;
            }
            Ok(CopyFileOutcome::SkippedExisting) if attempt == 1 => {
                on_skip();
                return TransferOutcome::Skipped {
                    reason: "Skipped existing destination file".to_string(),
                };
            }
            Ok(CopyFileOutcome::SkippedExisting) => {
                // A conflict on a retry does not prove the file predated this
                // transfer: an earlier attempt may have stored it before its
                // answer was lost.
                let error = crate::providers::ProviderError::TransferFailed(format!(
                    "create-only retry conflicted with AlreadyExists after an earlier ambiguous error ({last_attempt_err}); destination state is unconfirmed"
                ));
                on_error(&error);
                return transfer_failed(error.to_string());
            }
            Err(err) if copy_is_over(attempt, &err) => {
                on_error(&err);
                return transfer_failed(err.to_string());
            }
            Err(err) => {
                last_attempt_err = err.to_string();
                tracing::warn!(
                    "cross-profile: attempt {}/{} failed for {}: {}",
                    attempt,
                    CROSS_PROFILE_MAX_RETRY,
                    entry.remote_path,
                    err
                );
                tokio::select! {
                    _ = tokio::time::sleep(CROSS_PROFILE_RETRY_DELAY) => {}
                    _ = cancel_token.cancelled() => {
                        on_cancelled();
                        return transfer_cancelled();
                    }
                }
            }
        }
    }

    transfer_failed("cross-profile retry loop exhausted".to_string())
}

impl CrossProfileExecutor {
    async fn execute_entry(&self, entry: TransferEntry) -> TransferOutcome {
        execute_entry_with(
            &entry,
            self.skip_existing,
            self.source_mtime_precision,
            &self.cancel_token,
            || self.dest.open(),
            |create_only| self.copy_entry_once(&entry, create_only),
            || self.emit_cancelled_once(),
            || self.emit_file_skip(&entry),
            || self.emit_file_start(&entry),
            || self.emit_file_complete(&entry),
            |err| self.emit_file_error(&entry, err),
        )
        .await
    }

    async fn copy_entry_once(
        &self,
        entry: &TransferEntry,
        create_only: bool,
    ) -> Result<CopyFileOutcome, crate::providers::ProviderError> {
        let mut source = ProviderGuard::new(
            self.source
                .open()
                .await
                .map_err(crate::providers::ProviderError::TransferFailed)?,
            "source",
        );
        let mut dest = ProviderGuard::new(
            self.dest
                .open()
                .await
                .map_err(crate::providers::ProviderError::TransferFailed)?,
            "destination",
        );

        let result = copy_one_file_with_options(
            source.provider_mut(),
            dest.provider_mut(),
            &entry.remote_path,
            &entry.local_path,
            entry.modified.as_deref(),
            CrossProfileCopyOptions {
                source_size: Some(entry.size),
                download_segments:
                    crate::transfer_settings::DownloadSegmentsRequest::MeasuredDefault,
                cancel_token: self.cancel_token.clone(),
                create_only,
            },
        )
        .await;

        if let Err(err) = source.disconnect().await {
            tracing::warn!(
                "cross-profile: failed to disconnect source provider: {}",
                err
            );
        }
        if let Err(err) = dest.disconnect().await {
            tracing::warn!(
                "cross-profile: failed to disconnect destination provider: {}",
                err
            );
        }

        result
    }

    fn emit_file_start(&self, entry: &TransferEntry) {
        emit_transfer_event(
            &self.app,
            TransferEvent {
                event_type: "file_start".to_string(),
                transfer_id: self.transfer_id.clone(),
                filename: entry.display_name.clone(),
                direction: "cross-profile".to_string(),
                message: None,
                progress: Some(
                    self.progress(entry, self.counters.terminal.load(Ordering::Relaxed)),
                ),
                path: Some(entry.remote_path.clone()),
                delta_stats: None,
                fallback_reason: None,
            },
        );
    }

    fn emit_file_skip(&self, entry: &TransferEntry) {
        self.counters.skipped.fetch_add(1, Ordering::Relaxed);
        let terminal = self.counters.terminal.fetch_add(1, Ordering::Relaxed) + 1;
        emit_transfer_event(
            &self.app,
            TransferEvent {
                event_type: "file_skip".to_string(),
                transfer_id: self.transfer_id.clone(),
                filename: entry.display_name.clone(),
                direction: "cross-profile".to_string(),
                message: Some("Skipped existing destination file".to_string()),
                progress: Some(self.progress(entry, terminal)),
                path: Some(entry.remote_path.clone()),
                delta_stats: None,
                fallback_reason: None,
            },
        );
    }

    fn emit_file_complete(&self, entry: &TransferEntry) {
        self.counters.transferred.fetch_add(1, Ordering::Relaxed);
        self.counters
            .bytes_transferred
            .fetch_add(entry.size, Ordering::Relaxed);
        let terminal = self.counters.terminal.fetch_add(1, Ordering::Relaxed) + 1;
        emit_transfer_event(
            &self.app,
            TransferEvent {
                event_type: "file_complete".to_string(),
                transfer_id: self.transfer_id.clone(),
                filename: entry.display_name.clone(),
                direction: "cross-profile".to_string(),
                message: None,
                progress: Some(self.progress(entry, terminal)),
                path: Some(entry.remote_path.clone()),
                delta_stats: None,
                fallback_reason: None,
            },
        );
    }

    fn emit_file_error(&self, entry: &TransferEntry, err: &crate::providers::ProviderError) {
        self.counters.record_file_error(CrossProfileFileFailure {
            source_path: entry.remote_path.clone(),
            dest_path: entry.local_path.clone(),
            error: err.to_string(),
        });
        emit_transfer_event(
            &self.app,
            TransferEvent {
                event_type: "file_error".to_string(),
                transfer_id: self.transfer_id.clone(),
                filename: entry.display_name.clone(),
                direction: "cross-profile".to_string(),
                message: Some(err.to_string()),
                progress: None,
                path: Some(entry.remote_path.clone()),
                delta_stats: None,
                fallback_reason: None,
            },
        );
    }

    fn emit_cancelled_once(&self) {
        if self.counters.cancel_emitted.swap(true, Ordering::Relaxed) {
            return;
        }
        emit_transfer_event(
            &self.app,
            TransferEvent {
                event_type: "cancelled".to_string(),
                transfer_id: self.transfer_id.clone(),
                filename: String::new(),
                direction: "cross-profile".to_string(),
                message: Some("Transfer cancelled by user".to_string()),
                progress: None,
                path: None,
                delta_stats: None,
                fallback_reason: None,
            },
        );
    }

    fn progress(&self, entry: &TransferEntry, terminal: u64) -> TransferProgress {
        let bytes = self.counters.bytes_transferred.load(Ordering::Relaxed);
        TransferProgress {
            transfer_id: self.transfer_id.clone(),
            filename: entry.display_name.clone(),
            transferred: terminal,
            total: self.total,
            percentage: ((terminal * 100).checked_div(self.total).unwrap_or(0)).min(100) as u8,
            speed_bps: self.speed_meter.bps(bytes),
            eta_seconds: 0,
            direction: "cross-profile".to_string(),
            total_files: Some(self.total),
            path: Some(entry.remote_path.clone()),
        }
    }
}

/// Whether a failed attempt is the last one: none is left, the destination
/// may already have the file, or a backend reported `AlreadyExists`, which a
/// whole-file retry would meet again.
fn copy_is_over(attempt: u32, err: &crate::providers::ProviderError) -> bool {
    attempt >= CROSS_PROFILE_MAX_RETRY
        || crate::providers::was_applied(err)
        || matches!(err, crate::providers::ProviderError::AlreadyExists(_))
}

async fn probe_skip_existing(
    source_mtime_precision: Option<Duration>,
    dest: &mut dyn crate::providers::StorageProvider,
    entry: &TransferEntry,
) -> Result<SkipExistingDecision, crate::providers::ProviderError> {
    skip_existing_decision(
        source_mtime_precision,
        dest,
        &entry.local_path,
        &entry_to_cross_profile(entry),
    )
    .await
}

fn skip_probe_failure_error(
    dest_path: &str,
    err: &crate::providers::ProviderError,
) -> crate::providers::ProviderError {
    crate::providers::ProviderError::TransferFailed(skip_existing_probe_message(dest_path, err))
}

fn entry_to_cross_profile(entry: &TransferEntry) -> CrossProfileTransferEntry {
    CrossProfileTransferEntry {
        source_path: entry.remote_path.clone(),
        dest_path: entry.local_path.clone(),
        display_name: entry.display_name.clone(),
        size: entry.size,
        modified: entry.modified.clone(),
        is_dir: false,
    }
}

fn transfer_failed(message: String) -> TransferOutcome {
    TransferOutcome::Failed(TransferFailure::new(
        TransferFailureKind::Unknown,
        message,
        false,
    ))
}

fn transfer_cancelled() -> TransferOutcome {
    TransferOutcome::Failed(TransferFailure::new(
        TransferFailureKind::Cancelled,
        "Transfer cancelled by user",
        false,
    ))
}

// ── Tauri Commands ─────────────────────────────────────────────────────────

/// Plan a cross-profile transfer without executing it (dry-run).
/// Returns the full plan plus a backend-issued plan token required for execution.
#[tauri::command]
pub async fn cross_profile_plan(
    state: tauri::State<'_, CrossProfileState>,
    request: CrossProfilePlanRequest,
) -> Result<CrossProfilePlanResponse, String> {
    if request.source_profile_id == request.dest_profile_id {
        return Err("Source and destination must be different saved profiles".to_string());
    }

    validate_remote_path(&request.source_path, "source_path")?;
    validate_remote_path(&request.dest_path, "dest_path")?;

    let servers = load_saved_servers()?;
    let source_server = resolve_server_by_id(&servers, &request.source_profile_id)?;
    let dest_server = resolve_server_by_id(&servers, &request.dest_profile_id)?;

    // The destination first: a refused one is refused before any connection.
    let mut dest = ProviderGuard::new(
        create_copy_destination(&dest_server, dest_server.identity.as_deref()).await?,
        "destination",
    );
    let mut source = ProviderGuard::new(
        create_temp_provider_expecting(&source_server, source_server.identity.as_deref()).await?,
        "source",
    );

    let core_request = CrossProfileTransferRequest {
        source_profile: source_server.name.clone(),
        dest_profile: dest_server.name.clone(),
        source_path: request.source_path.clone(),
        dest_path: request.dest_path.clone(),
        recursive: request.recursive,
        dry_run: true,
        skip_existing: request.skip_existing,
    };

    let plan = plan_transfer(source.provider_mut(), dest.provider_mut(), &core_request)
        .await
        .map_err(|e| format!("Planning failed: {}", e))?;
    // FTP learns whether its dates are comparable from the listing used by
    // planning (MLSD versus LIST), not just from the protocol name.
    let source_mtime_precision = source.provider_mut().mtime_precision();
    let source_container = source.provider_mut().opened_container();
    let dest_container = dest.provider_mut().opened_container();
    if let Err(err) = source.disconnect().await {
        tracing::warn!(
            "cross-profile: failed to disconnect source provider: {}",
            err
        );
    }
    if let Err(err) = dest.disconnect().await {
        tracing::warn!(
            "cross-profile: failed to disconnect destination provider: {}",
            err
        );
    }
    let plan_id = uuid::Uuid::new_v4().to_string();
    let source = PlannedServer {
        server: source_server,
        container: source_container,
        role: "source",
    };
    let dest = PlannedServer {
        server: dest_server,
        container: dest_container,
        role: "destination",
    };
    let target_digest = target_digest(&source, &dest);

    store_plan(
        &state,
        plan_id.clone(),
        StoredCrossProfilePlan {
            source,
            dest,
            request: core_request,
            plan: plan.clone(),
            source_mtime_precision,
            created_at_ms: now_ms(),
        },
    )
    .await;

    Ok(CrossProfilePlanResponse {
        plan_id,
        source_profile_id: request.source_profile_id,
        dest_profile_id: request.dest_profile_id,
        source_profile: plan.source_profile,
        dest_profile: plan.dest_profile,
        entries: plan.entries,
        directories: plan.directories,
        total_files: plan.total_files,
        total_bytes: plan.total_bytes,
        target_digest,
    })
}

/// Execute a previously approved cross-profile transfer with progress events.
#[tauri::command]
pub async fn cross_profile_execute(
    app: AppHandle,
    state: tauri::State<'_, CrossProfileState>,
    request: CrossProfileExecuteRequest,
) -> Result<CrossProfileTransferSummary, String> {
    let transfer_id = request.plan_id.clone();
    let stored = take_plan(&state, &request.plan_id).await?;
    let cancelled = register_cancel_token(&state, &transfer_id).await;

    let result: Result<CrossProfileTransferSummary, String> = async {
        let plan = stored.plan;
        let total = plan.entries.len() as u64;
        let max_concurrent = CROSS_PROFILE_MAX_CONCURRENT.min(total.max(1) as u32);

        emit_transfer_event(
            &app,
            TransferEvent {
                event_type: "start".to_string(),
                transfer_id: transfer_id.clone(),
                filename: format!("{} file(s)", total),
                direction: "cross-profile".to_string(),
                message: Some(format!(
                    "{} -> {}",
                    stored.request.source_profile, stored.request.dest_profile
                )),
                progress: None,
                path: None,
                delta_stats: None,
                fallback_reason: None,
            },
        );

        let start = Instant::now();
        if !plan.directories.is_empty() {
            let mut dest = ProviderGuard::new(stored.dest.open().await?, "destination");
            let directories_result = crate::cross_profile_transfer::ensure_planned_directories(
                dest.provider_mut(),
                &plan.directories,
                || cancelled.is_cancelled(),
            )
            .await;
            let _ = dest.disconnect().await;
            directories_result.map_err(|error| error.to_string())?;
        }
        let counters = Arc::new(CrossProfileBatchCounters::new());
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_watcher = AbortOnDrop::spawn({
            let cancelled = cancelled.clone();
            let cancel_flag = cancel_flag.clone();
            async move {
                cancelled.cancelled().await;
                cancel_flag.store(true, Ordering::Relaxed);
            }
        });
        let executor = Arc::new(CrossProfileExecutor {
            app: app.clone(),
            transfer_id: transfer_id.clone(),
            source: stored.source,
            dest: stored.dest,
            skip_existing: stored.request.skip_existing,
            source_mtime_precision: stored.source_mtime_precision,
            cancel_token: cancelled.clone(),
            total,
            speed_meter: crate::transfer_speed::SpeedMeter::new(),
            counters: counters.clone(),
        });
        let entries = plan
            .entries
            .into_iter()
            .map(|entry| TransferEntry {
                id: entry.source_path.clone(),
                display_name: entry.display_name,
                remote_path: entry.source_path,
                local_path: entry.dest_path,
                size: entry.size,
                modified: entry.modified,
            })
            .collect::<Vec<_>>();
        let batch = TransferBatch {
            id: transfer_id.clone(),
            display_name: format!("{} file(s)", total),
            direction: TransferDirection::Upload,
            config: TransferBatchConfig {
                max_concurrent,
                max_retries: 0,
                timeout_ms: 30_000,
                max_backlog: crate::transfer_domain::default_transfer_max_backlog(),
                schedule: Default::default(),
            },
            entries,
        };

        let batch_result = execute_batch(
            Arc::new(NoopTransferSink),
            batch,
            executor.clone(),
            cancel_flag,
            None,
        )
        .await;
        drop(cancel_watcher);

        let duration_ms = start.elapsed().as_millis() as u64;
        let transferred = counters.transferred.load(Ordering::Relaxed);
        let skipped = counters.skipped.load(Ordering::Relaxed);
        let mut failed = counters.failed.load(Ordering::Relaxed);
        let bytes_transferred = counters.bytes_transferred.load(Ordering::Relaxed);
        let gap =
            crate::cross_profile_transfer::transfer_tally_gap(total, transferred, skipped, failed);
        if gap > 0 {
            failed += gap;
        }
        let failures = failures_with_tally_gap(counters.take_failures(), gap);
        let was_cancelled = batch_result.cancelled || cancelled.is_cancelled();

        if was_cancelled {
            executor.emit_cancelled_once();
        } else {
            emit_transfer_event(
                &app,
                TransferEvent {
                    event_type: "complete".to_string(),
                    transfer_id: transfer_id.clone(),
                    filename: format!(
                        "{} transferred, {} skipped, {} failed",
                        transferred, skipped, failed
                    ),
                    direction: "cross-profile".to_string(),
                    message: None,
                    progress: Some(TransferProgress {
                        transfer_id: transfer_id.clone(),
                        filename: String::new(),
                        transferred: transferred + skipped,
                        total,
                        percentage: 100,
                        speed_bps: (bytes_transferred * 1000)
                            .checked_div(duration_ms)
                            .unwrap_or(0),
                        eta_seconds: 0,
                        direction: "cross-profile".to_string(),
                        total_files: Some(total),
                        path: None,
                    }),
                    path: None,
                    delta_stats: None,
                    fallback_reason: None,
                },
            );
        }

        Ok(CrossProfileTransferSummary {
            transfer_id: transfer_id.clone(),
            planned_files: total,
            transferred_files: transferred,
            skipped_files: skipped,
            failed_files: failed,
            failures,
            total_bytes: bytes_transferred,
            duration_ms,
        })
    }
    .await;

    // Every start must have a terminal event, including failures before the
    // executor exists (destination connection or directory preflight). Stop
    // takes precedence if it arrived while the failed operation was pending.
    if let Err(error) = &result {
        emit_transfer_event(
            &app,
            setup_failure_event(&transfer_id, error, cancelled.is_cancelled()),
        );
    }
    clear_cancel_token(&state, &transfer_id).await;
    result
}

fn setup_failure_event(transfer_id: &str, error: &str, cancelled: bool) -> TransferEvent {
    TransferEvent {
        event_type: if cancelled { "cancelled" } else { "error" }.to_string(),
        transfer_id: transfer_id.to_string(),
        filename: String::new(),
        direction: "cross-profile".to_string(),
        message: Some(if cancelled {
            "Transfer cancelled by user".to_string()
        } else {
            error.to_string()
        }),
        progress: None,
        path: None,
        delta_stats: None,
        fallback_reason: None,
    }
}

/// Cancel an in-progress cross-profile transfer.
#[tauri::command]
pub async fn cross_profile_cancel(
    state: tauri::State<'_, CrossProfileState>,
    transfer_id: String,
) -> Result<(), String> {
    let tokens = state.cancel_tokens.lock().await;
    let token = tokens
        .get(&transfer_id)
        .cloned()
        .ok_or_else(|| format!("Transfer '{}' is not active", transfer_id))?;
    token.cancel();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{applied_unconfirmed, ProviderError};

    /// The plans of one copy are compared by what they opened, not by name.
    #[test]
    fn a_plan_for_another_server_or_container_has_another_digest() {
        let side = |name: &str, host: &str, container: &str| PlannedServer {
            server: crate::ai_tools::saved_server_info(&serde_json::json!({
                "id": "p", "name": name, "protocol": "swift", "host": host}))
            .unwrap(),
            container: Some(container.to_string()),
            role: "source",
        };
        let digest = |s: &PlannedServer| target_digest(s, &side("D", "d.test", "c"));
        let first = digest(&side("S", "a.test", "work"));
        assert_eq!(first, digest(&side("renamed", "a.test", "work")));
        assert_ne!(first, digest(&side("S", "b.test", "work")));
        assert_ne!(first, digest(&side("S", "a.test", "archive")));
        let mut other_account = side("S", "a.test", "work");
        other_account.server.account = Some(2);
        assert_ne!(first, digest(&other_account));
        assert!(!first.contains("a.test"));
    }

    /// A copy the destination may already have made was sent again, up to
    /// three times. Any other failure keeps its attempts.
    #[test]
    fn a_copy_that_may_be_there_is_not_sent_again() {
        let unconfirmed = applied_unconfirmed("the end got no answer".to_string());
        assert!(copy_is_over(1, &unconfirmed));
        let lost = ProviderError::ConnectionLost("reset".to_string());
        assert!(!copy_is_over(1, &lost));
        assert!(!copy_is_over(CROSS_PROFILE_MAX_RETRY - 1, &lost));
        assert!(copy_is_over(CROSS_PROFILE_MAX_RETRY, &lost));
    }

    struct StatProbeDest {
        stat_error: Option<ProviderError>,
        existing: Option<crate::providers::RemoteEntry>,
        stat_calls: usize,
        uploads: usize,
        supports_create_only: bool,
    }

    impl StatProbeDest {
        fn new(
            stat_error: Option<ProviderError>,
            existing: Option<crate::providers::RemoteEntry>,
        ) -> Self {
            Self {
                stat_error,
                existing,
                stat_calls: 0,
                uploads: 0,
                supports_create_only: false,
            }
        }
    }

    #[async_trait::async_trait]
    impl crate::providers::StorageProvider for StatProbeDest {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn provider_type(&self) -> crate::providers::ProviderType {
            crate::providers::ProviderType::Sftp
        }
        fn display_name(&self) -> String {
            "stat-probe".to_string()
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
            _path: &str,
        ) -> Result<Vec<crate::providers::RemoteEntry>, ProviderError> {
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
            _remote_path: &str,
            _local_path: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("download".into()))
        }
        async fn download_to_bytes(
            &mut self,
            _remote_path: &str,
        ) -> Result<Vec<u8>, ProviderError> {
            Err(ProviderError::NotSupported("download_to_bytes".into()))
        }
        fn supports_upload_if_absent(&self) -> bool {
            self.supports_create_only
        }
        async fn upload(
            &mut self,
            _local_path: &str,
            _remote_path: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            self.uploads += 1;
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
        async fn stat(
            &mut self,
            path: &str,
        ) -> Result<crate::providers::RemoteEntry, ProviderError> {
            self.stat_calls += 1;
            if let Some(err) = self.stat_error.take() {
                return Err(err);
            }
            if let Some(existing) = &self.existing {
                return Ok(existing.clone());
            }
            Err(ProviderError::NotFound(path.to_string()))
        }
        async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
            Ok(self.stat(path).await?.size)
        }
        async fn exists(&mut self, _path: &str) -> Result<bool, ProviderError> {
            Ok(true)
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("stat-probe".into())
        }
    }

    fn skip_probe_entry() -> TransferEntry {
        TransferEntry {
            id: "id-1".into(),
            display_name: "f.bin".into(),
            remote_path: "/src/f.bin".into(),
            local_path: "/dst/f.bin".into(),
            size: 5,
            modified: None,
        }
    }

    #[tokio::test]
    async fn skip_probe_errors_fail_the_file_once_without_copying() {
        let cases: Vec<ProviderError> = vec![
            ProviderError::PermissionDenied("acl denied by destination".into()),
            ProviderError::NetworkError("connection reset during HEAD".into()),
            ProviderError::ServerError("503 destination unavailable".into()),
        ];
        for probe_err in cases {
            let exact_reason = probe_err.to_string();
            let entry = skip_probe_entry();
            let counters = CrossProfileBatchCounters::new();
            let cancel = CancellationToken::new();
            let copy_attempts = std::sync::atomic::AtomicUsize::new(0);
            let started = std::sync::atomic::AtomicUsize::new(0);
            let mut probe_err = Some(probe_err);

            let outcome = execute_entry_with(
                &entry,
                true,
                None,
                &cancel,
                move || {
                    let err = probe_err.take();
                    async move {
                        Ok(Box::new(StatProbeDest::new(err, None))
                            as Box<dyn crate::providers::StorageProvider>)
                    }
                },
                |_| {
                    copy_attempts.fetch_add(1, Ordering::Relaxed);
                    async { Ok(CopyFileOutcome::Copied) }
                },
                || {},
                || {
                    counters.skipped.fetch_add(1, Ordering::Relaxed);
                    counters.terminal.fetch_add(1, Ordering::Relaxed);
                },
                || {
                    started.fetch_add(1, Ordering::Relaxed);
                },
                || {
                    counters.transferred.fetch_add(1, Ordering::Relaxed);
                    counters.terminal.fetch_add(1, Ordering::Relaxed);
                },
                |err| {
                    counters.record_file_error(CrossProfileFileFailure {
                        source_path: entry.remote_path.clone(),
                        dest_path: entry.local_path.clone(),
                        error: err.to_string(),
                    });
                },
            )
            .await;

            match outcome {
                TransferOutcome::Failed(f) => {
                    assert!(!f.retryable);
                    assert!(f.message.contains(&exact_reason), "{}", f.message);
                    assert!(f.message.contains(&entry.local_path), "{}", f.message);
                    let recorded = counters.take_failures();
                    assert_eq!(recorded.len(), 1);
                    assert_eq!(recorded[0].error, f.message);
                    assert_eq!(recorded[0].source_path, entry.remote_path);
                    assert_eq!(recorded[0].dest_path, entry.local_path);
                }
                other => panic!("expected failed outcome, got {other:?}"),
            }
            assert_eq!(counters.failed.load(Ordering::Relaxed), 1);
            assert_eq!(counters.terminal.load(Ordering::Relaxed), 1);
            assert_eq!(counters.transferred.load(Ordering::Relaxed), 0);
            assert_eq!(counters.skipped.load(Ordering::Relaxed), 0);
            assert_eq!(started.load(Ordering::Relaxed), 0);
            assert_eq!(
                copy_attempts.load(Ordering::Relaxed),
                0,
                "destination must not be copied over after a probe error"
            );
        }
    }

    #[tokio::test]
    async fn skip_probe_not_found_proceeds_and_matching_entry_skips() {
        let entry = skip_probe_entry();
        let cancel = CancellationToken::new();

        let copy_attempts = std::sync::atomic::AtomicUsize::new(0);
        let outcome = execute_entry_with(
            &entry,
            true,
            None,
            &cancel,
            || async {
                Ok(Box::new(StatProbeDest::new(
                    Some(ProviderError::NotFound("no such file".into())),
                    None,
                ))
                    as Box<dyn crate::providers::StorageProvider>)
            },
            |_| {
                copy_attempts.fetch_add(1, Ordering::Relaxed);
                async { Ok(CopyFileOutcome::Copied) }
            },
            || {},
            || {},
            || {},
            || {},
            |_| {},
        )
        .await;
        assert!(matches!(outcome, TransferOutcome::Success));
        assert_eq!(copy_attempts.load(Ordering::Relaxed), 1);

        let skip_copy_attempts = std::sync::atomic::AtomicUsize::new(0);
        let matching_entry =
            crate::providers::RemoteEntry::file("f.bin".into(), "/dst/f.bin".into(), entry.size);
        let outcome = execute_entry_with(
            &entry,
            true,
            None,
            &cancel,
            move || {
                let existing = matching_entry.clone();
                async move {
                    Ok(Box::new(StatProbeDest::new(None, Some(existing)))
                        as Box<dyn crate::providers::StorageProvider>)
                }
            },
            |_| {
                skip_copy_attempts.fetch_add(1, Ordering::Relaxed);
                async { Ok(CopyFileOutcome::Copied) }
            },
            || {},
            || {},
            || {},
            || {},
            |_| {},
        )
        .await;
        assert!(matches!(outcome, TransferOutcome::Skipped { .. }));
        assert_eq!(skip_copy_attempts.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn destination_open_error_fails_without_copying() {
        let entry = skip_probe_entry();
        let counters = CrossProfileBatchCounters::new();
        let cancel = CancellationToken::new();
        let copy_attempts = std::sync::atomic::AtomicUsize::new(0);

        let outcome = execute_entry_with(
            &entry,
            true,
            None,
            &cancel,
            || async { Err("dial timeout 10s".to_string()) },
            |_| {
                copy_attempts.fetch_add(1, Ordering::Relaxed);
                async { Ok(CopyFileOutcome::Copied) }
            },
            || {},
            || {},
            || {},
            || {},
            |err| {
                counters.record_file_error(CrossProfileFileFailure {
                    source_path: entry.remote_path.clone(),
                    dest_path: entry.local_path.clone(),
                    error: err.to_string(),
                });
            },
        )
        .await;

        match outcome {
            TransferOutcome::Failed(f) => {
                assert!(f
                    .message
                    .contains("skip-existing check failed for /dst/f.bin"));
                assert!(f.message.contains("dial timeout 10s"));
            }
            other => panic!("expected failed outcome, got {other:?}"),
        }
        assert_eq!(counters.failed.load(Ordering::Relaxed), 1);
        assert_eq!(counters.terminal.load(Ordering::Relaxed), 1);
        assert_eq!(copy_attempts.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn skip_probe_not_supported_create_only_and_fail_closed() {
        let entry = skip_probe_entry();
        let cancel = CancellationToken::new();

        // Create-only supported: probe NotSupported runs copy with create_only
        // and maps typed SkippedExisting via on_skip.
        let skips = std::sync::atomic::AtomicUsize::new(0);
        let errors = std::sync::atomic::AtomicUsize::new(0);
        let create_only_flags = std::sync::atomic::AtomicUsize::new(0);
        let outcome = execute_entry_with(
            &entry,
            true,
            None,
            &cancel,
            || async {
                let mut dest = StatProbeDest::new(
                    Some(ProviderError::NotSupported("absence is not proven".into())),
                    None,
                );
                dest.supports_create_only = true;
                Ok(Box::new(dest) as Box<dyn crate::providers::StorageProvider>)
            },
            |create_only| {
                if create_only {
                    create_only_flags.fetch_add(1, Ordering::Relaxed);
                }
                async { Ok(CopyFileOutcome::SkippedExisting) }
            },
            || {},
            || {
                skips.fetch_add(1, Ordering::Relaxed);
            },
            || {},
            || {},
            |_| {
                errors.fetch_add(1, Ordering::Relaxed);
            },
        )
        .await;
        assert!(matches!(outcome, TransferOutcome::Skipped { .. }));
        assert_eq!(create_only_flags.load(Ordering::Relaxed), 1);
        assert_eq!(skips.load(Ordering::Relaxed), 1);
        assert_eq!(errors.load(Ordering::Relaxed), 0);

        // Create-only unsupported: NotSupported probe fails closed, no copy.
        let copy_attempts = std::sync::atomic::AtomicUsize::new(0);
        let outcome = execute_entry_with(
            &entry,
            true,
            None,
            &cancel,
            || async {
                Ok(Box::new(StatProbeDest::new(
                    Some(ProviderError::NotSupported(
                        "no stat and no create-only".into(),
                    )),
                    None,
                ))
                    as Box<dyn crate::providers::StorageProvider>)
            },
            |_| {
                copy_attempts.fetch_add(1, Ordering::Relaxed);
                async { Ok(CopyFileOutcome::Copied) }
            },
            || {},
            || {},
            || {},
            || {},
            |_| {},
        )
        .await;
        match outcome {
            TransferOutcome::Failed(f) => {
                assert!(
                    f.message.contains("no stat and no create-only"),
                    "{}",
                    f.message
                );
            }
            other => panic!("expected failed outcome, got {other:?}"),
        }
        assert_eq!(copy_attempts.load(Ordering::Relaxed), 0);
    }

    struct DagConflictMock {
        is_dest: bool,
        upload_calls: Arc<std::sync::atomic::AtomicUsize>,
        create_only_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl crate::providers::StorageProvider for DagConflictMock {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn provider_type(&self) -> crate::providers::ProviderType {
            crate::providers::ProviderType::ImageKit
        }
        fn display_name(&self) -> String {
            "dag-conflict".into()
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
            _path: &str,
        ) -> Result<Vec<crate::providers::RemoteEntry>, ProviderError> {
            Ok(Vec::new())
        }
        async fn pwd(&mut self) -> Result<String, ProviderError> {
            Ok("/".into())
        }
        async fn cd(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn cd_up(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn download(
            &mut self,
            _remote_path: &str,
            _local_path: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            Err(ProviderError::AlreadyExists(
                "source 409 during download_checked".into(),
            ))
        }
        async fn download_checked(
            &mut self,
            remote_path: &str,
            local_path: &str,
            _size_hint: Option<u64>,
            on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            self.download(remote_path, local_path, on_progress).await
        }
        async fn download_to_bytes(
            &mut self,
            _remote_path: &str,
        ) -> Result<Vec<u8>, ProviderError> {
            Err(ProviderError::AlreadyExists("source 409".into()))
        }
        fn supports_upload_if_absent(&self) -> bool {
            self.is_dest
        }
        async fn upload(
            &mut self,
            _local_path: &str,
            _remote_path: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            self.upload_calls.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        async fn upload_if_absent(
            &mut self,
            _local_path: &str,
            _remote_path: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            self.create_only_calls.fetch_add(1, Ordering::Relaxed);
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
        async fn stat(
            &mut self,
            path: &str,
        ) -> Result<crate::providers::RemoteEntry, ProviderError> {
            Err(ProviderError::NotSupported(format!("no stat for {path}")))
        }
        async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
            Ok(self.stat(path).await?.size)
        }
        async fn exists(&mut self, _path: &str) -> Result<bool, ProviderError> {
            Ok(false)
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("dag-conflict".into())
        }
    }

    #[tokio::test]
    async fn dag_create_only_source_already_exists_fails_without_any_upload() {
        let entry = skip_probe_entry();
        let cancel = CancellationToken::new();
        let upload_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let create_only_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let copy_attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counters = Arc::new(CrossProfileBatchCounters::new());
        let skips = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let outcome = execute_entry_with(
            &entry,
            true,
            None,
            &cancel,
            || async {
                Ok(Box::new(StatProbeDest {
                    supports_create_only: true,
                    ..StatProbeDest::new(
                        Some(ProviderError::NotSupported("no absence proof".into())),
                        None,
                    )
                })
                    as Box<dyn crate::providers::StorageProvider>)
            },
            {
                let upload_calls = Arc::clone(&upload_calls);
                let create_only_calls = Arc::clone(&create_only_calls);
                let copy_attempts = Arc::clone(&copy_attempts);
                move |create_only| {
                    let upload_calls = Arc::clone(&upload_calls);
                    let create_only_calls = Arc::clone(&create_only_calls);
                    copy_attempts.fetch_add(1, Ordering::Relaxed);
                    async move {
                        let mut src = DagConflictMock {
                            is_dest: false,
                            upload_calls: Arc::clone(&upload_calls),
                            create_only_calls: Arc::clone(&create_only_calls),
                        };
                        let mut dst = DagConflictMock {
                            is_dest: true,
                            upload_calls: Arc::clone(&upload_calls),
                            create_only_calls: Arc::clone(&create_only_calls),
                        };
                        copy_one_file_with_options(
                            &mut src,
                            &mut dst,
                            "/src/f.bin",
                            "/dst/f.bin",
                            None,
                            CrossProfileCopyOptions {
                                create_only,
                                ..Default::default()
                            },
                        )
                        .await
                    }
                }
            },
            || {},
            {
                let skips = Arc::clone(&skips);
                move || {
                    skips.fetch_add(1, Ordering::Relaxed);
                }
            },
            || {},
            || {},
            {
                let counters = Arc::clone(&counters);
                let entry = entry.clone();
                move |err: &ProviderError| {
                    counters.record_file_error(CrossProfileFileFailure {
                        source_path: entry.remote_path.clone(),
                        dest_path: entry.local_path.clone(),
                        error: err.to_string(),
                    });
                }
            },
        )
        .await;

        match outcome {
            TransferOutcome::Failed(f) => {
                assert!(
                    f.message.contains("source 409 during download_checked"),
                    "{}",
                    f.message
                );
            }
            other => panic!("expected Failed on source AlreadyExists, got {other:?}"),
        }
        assert_eq!(
            copy_attempts.load(Ordering::Relaxed),
            1,
            "AlreadyExists not retried"
        );
        assert_eq!(skips.load(Ordering::Relaxed), 0, "never counted as skipped");
        assert_eq!(counters.failed.load(Ordering::Relaxed), 1);
        assert_eq!(counters.skipped.load(Ordering::Relaxed), 0);
        assert_eq!(
            upload_calls.load(Ordering::Relaxed),
            0,
            "upload never called"
        );
        assert_eq!(
            create_only_calls.load(Ordering::Relaxed),
            0,
            "upload_if_absent never called"
        );
    }

    #[tokio::test]
    async fn create_only_retry_conflict_after_ambiguous_error_fails_not_skips() {
        let entry = skip_probe_entry();
        let cancel = CancellationToken::new();
        let counters = CrossProfileBatchCounters::new();
        let skips = std::sync::atomic::AtomicUsize::new(0);
        let attempts = std::sync::atomic::AtomicUsize::new(0);

        let outcome = execute_entry_with(
            &entry,
            true,
            None,
            &cancel,
            || async {
                let mut dest = StatProbeDest::new(
                    Some(ProviderError::NotSupported("no absence proof".into())),
                    None,
                );
                dest.supports_create_only = true;
                Ok(Box::new(dest) as Box<dyn crate::providers::StorageProvider>)
            },
            |_| {
                let attempt = attempts.fetch_add(1, Ordering::Relaxed) + 1;
                async move {
                    if attempt == 1 {
                        Err(ProviderError::TransferFailed(
                            "lost upload answer after sending".into(),
                        ))
                    } else {
                        Ok(CopyFileOutcome::SkippedExisting)
                    }
                }
            },
            || {},
            || {
                skips.fetch_add(1, Ordering::Relaxed);
            },
            || {},
            || {},
            |err| {
                counters.record_file_error(CrossProfileFileFailure {
                    source_path: entry.remote_path.clone(),
                    dest_path: entry.local_path.clone(),
                    error: err.to_string(),
                });
            },
        )
        .await;

        match outcome {
            TransferOutcome::Failed(f) => {
                assert!(
                    f.message.contains("unconfirmed") || f.message.contains("ambiguous"),
                    "{}",
                    f.message
                );
                assert!(
                    f.message.contains("lost upload answer after sending"),
                    "{}",
                    f.message
                );
            }
            other => panic!("expected Failed on retry conflict, got {other:?}"),
        }
        assert_eq!(skips.load(Ordering::Relaxed), 0, "on_skip never called");
        assert_eq!(attempts.load(Ordering::Relaxed), 2, "no further retries");
        assert_eq!(counters.failed.load(Ordering::Relaxed), 1);
        assert_eq!(counters.skipped.load(Ordering::Relaxed), 0);
        assert_eq!(counters.transferred.load(Ordering::Relaxed), 0);
        assert_eq!(counters.bytes_transferred.load(Ordering::Relaxed), 0);
        assert_eq!(counters.take_failures().len(), 1);
    }
}
