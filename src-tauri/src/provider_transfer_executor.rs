// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Provider-backed transfer executor for the shared orchestrator.
//!
//! ## Status (post DAG-ENGINE A-branch convergence)
//!
//! The flag-gated single-file / batch / sync routing this module used to
//! own has been removed (SG-T18). The shared graph engine is the
//! production path for every transfer; the legacy
//! `JoinSet`-based `execute_batch` has been deleted from
//! `transfer_orchestrator`.
//!
//! What still lives here:
//!
//! - [`ProviderDownloadExecutor`] / [`ProviderUploadExecutor`]: the
//!   per-file [`TransferExecutor`] implementations the DAG batch runner
//!   calls into through `execute_with_session`. They own the
//!   per-provider clone pool, the per-file resource lease, and the
//!   delta-batch session reuse, so collapsing them inline into the
//!   shaped batch runner is a non-trivial re-home, deferred to the
//!   v4.x cleanup window.
//! - `provider_segmented_*` helpers: the eligibility gate + window-
//!   worker driver for the GUI's intra-file segmented download.
//!   Will move under `providers::multi_thread` once the shaped-graph
//!   segmented runner consumes them directly (SG-T13 wired the
//!   builder; the actual eligibility gate move is the follow-up).
//! - [`ProviderListSessionModel`]: pure session-model enum the scan
//!   layer consumes. The plan migrated `resolve_session_model` proper
//!   to `transfer_dag/probe.rs`; the enum follows once the scan layer
//!   imports it from there.
//!
//! The original SG-T19 goal of deleting this file outright is filed as
//! accepted technical debt (see `docs/dev/roadmap/APPENDIX-DAG-ENGINE/STATUS_TODO.md`):
//! the convergence target is reached, the legacy hand-rolled
//! orchestrator is gone, and the helpers that remain are pure
//! infrastructure that the DAG runners already consume rather than a
//! parallel scheduling path.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::providers::{
    MultipartHandle, ProviderListExecutorKind, ProviderTransferExecutorKind, ProviderType,
    StorageProvider, UploadedPart,
};
use crate::transfer_dag::{
    Capability, TransferCapabilities, TransferSessionLease, TransferSessionPoolHandle,
};
use crate::transfer_domain::{TransferEntry, TransferFailure, TransferOutcome};
use crate::transfer_event_sink::TransferEventSink;
use crate::transfer_multipart::{
    clone_multipart_worker, transfer_failure_from_message, MultipartLayout,
};
use crate::transfer_orchestrator::TransferExecutor;

/// DAG-P2-07: per-file whole-file attempt counts shared by the download and
/// upload executors. Keyed by entry id, removed on read
/// ([`TransferExecutor::take_transfer_attempts`]) so a long-lived executor
/// accumulates nothing. First try counts as 1; retries = attempts - 1.
type AttemptCounts = std::sync::Mutex<std::collections::HashMap<String, u32>>;

fn note_transfer_attempt(counts: &AttemptCounts, entry_id: &str, attempt: u32) {
    counts
        .lock()
        .expect("attempt counts poisoned")
        .insert(entry_id.to_string(), attempt);
}

fn take_transfer_attempts(counts: &AttemptCounts, entry_id: &str) -> Option<u32> {
    counts
        .lock()
        .expect("attempt counts poisoned")
        .remove(entry_id)
}
use crate::transfer_settings::{
    download_segments_preference_for, resolve_transfer_settings_for_capabilities,
    ResolvedTransferSettings, TransferSettingsInput, DEFAULT_MAX_CONCURRENT, MAX_MAX_CONCURRENT,
    MIN_MAX_CONCURRENT,
};
use crate::upload_resume::{append_and_check, Appended, UploadAction, UploadResumeStore};

/// Minimum file size before intra-file range parallelism kicks in
/// (GTC-1). Below this, the per-stream overhead dominates the WAN gain
/// — see `2026-05-19_baseline-run-report.md` honest read.
///
/// This is the DEFAULT threshold only: a measured default, not a safety
/// invariant. An explicit user cutoff (`SegmentCutoff::Explicit`) replaces
/// it; the per-window minimum below stays in force either way.
const SEGMENTED_DOWNLOAD_FILE_FLOOR: u64 = 8 * 1024 * 1024;

/// Minimum chunk size per segment. Shared by every segmented-download path
/// through `plan_segment_count` (pget included): never split below 1 MiB to
/// avoid pathological fragmentation. Final segment count is reduced until
/// each window meets this floor.
const SEGMENTED_DOWNLOAD_MIN_CHUNK_SIZE: u64 = 1024 * 1024;

/// Maximum bytes per `read_range` sub-call inside a window worker.
/// Mirrors `PGET_SUB_READ_SIZE` so a single range request never grows
/// unbounded on very large files.
const SEGMENTED_DOWNLOAD_SUB_READ_SIZE: u64 = 64 * 1024 * 1024;

/// Ceiling on the bytes all window workers may hold at once.
///
/// `read_range` returns a `Vec`, so a sub-read is materialised whole before it
/// is written. The per-request cap above bounds ONE of those and says so, and
/// that was read as bounding the download. It does not: the workers run
/// concurrently, `max_parallel` equals the segment count, and the peak is their
/// product.
///
/// The arithmetic is worse below the cap than above it. A sub-read is
/// `min(window, 64 MiB)` and a window is the file divided by the segments, so
/// under a gigabyte the sub-read IS the window and every worker holds a
/// sixteenth of the file. A 500 MB download peaks near 500 MB, a 200 MB one
/// near 200 MB, and only past a gigabyte does the per-request cap begin to
/// bite. The protection starts exactly where the ratio stops being surprising.
///
/// So the aggregate is capped too, and the per-request cap stays for what it
/// was always for. What this buys is paid in round trips: on FTP each sub-read
/// is a REST plus RETR on a new data connection, with a TLS handshake when the
/// channel is protected, so a smaller sub-read means more of them. The number
/// below is therefore a starting point that wants measuring on a real link, not
/// a tuned value, and the direction of doubt is stated: too small costs speed
/// on every large download, too large costs memory on every concurrent one.
///
/// One caveat belongs here rather than in whoever reads it later. This is a
/// ceiling only while the floor below it does not win: `segmented_sub_read_size`
/// raises the per-segment share back up to `SEGMENTED_DOWNLOAD_MIN_CHUNK_SIZE`
/// when the division falls under it, so the aggregate stays inside the budget
/// only while `segments * MIN_CHUNK_SIZE` still fits, that is up to 128
/// segments. Past that the floor wins and the peak grows with the count again.
/// The count is clamped to 16 in `plan_segment_count`, eight
/// times clear of that edge, so today the ceiling is real. It stops being real
/// if that clamp is raised or if `max_workers` is allowed to exceed it, and
/// that constant lives in another function, which is why the dependency is
/// written down here and asserted in `segmented_planned_peak_bytes`.
const SEGMENTED_DOWNLOAD_TOTAL_READ_BUDGET: u64 = 128 * 1024 * 1024;

/// Bytes a single `read_range` may ask for, given how many windows are running.
///
/// Separated from the loop so the memory a download plans to use can be
/// checked without running one: the peak is decided here, by arithmetic, and a
/// test that asserts it does not scale with the file is a statement about the
/// property rather than about one observed run.
pub fn segmented_sub_read_size(segments: usize, window_len: u64) -> u64 {
    let share = SEGMENTED_DOWNLOAD_TOTAL_READ_BUDGET / (segments.max(1) as u64);
    window_len
        .min(SEGMENTED_DOWNLOAD_SUB_READ_SIZE)
        .min(share.max(SEGMENTED_DOWNLOAD_MIN_CHUNK_SIZE))
}

/// What a segmented download of `file_size` plans to hold in memory at once.
///
/// Zero when the file is not segmented at all.
pub fn segmented_planned_peak_bytes(file_size: u64, requested: u32, max_workers: usize) -> u64 {
    let segments = plan_segment_count(
        file_size,
        requested as usize,
        max_workers,
        SegmentCutoff::Default,
        0,
    );
    if segments < 2 {
        return 0;
    }
    let window = file_size / segments as u64;
    let peak = segmented_sub_read_size(segments, window) * segments as u64;
    // The budget is a ceiling only while the minimum-chunk floor does not
    // overrule it, which it starts doing past 128 segments. Fail loudly here if
    // the clamp that keeps us clear of that edge ever moves, rather than
    // letting the peak quietly grow with the segment count again.
    debug_assert!(
        peak <= SEGMENTED_DOWNLOAD_TOTAL_READ_BUDGET,
        "the aggregate budget no longer holds: {segments} segments plan {peak} bytes, \
         over the {SEGMENTED_DOWNLOAD_TOTAL_READ_BUDGET} budget, because the minimum chunk \
         size now overrules the share"
    );
    peak
}

/// Where the segmented-download size threshold comes from.
///
/// The same question ("segment this file, and into how many windows?") gets
/// one answer everywhere through [`plan_segment_count`]; this type is how the
/// caller states the threshold half of that answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentCutoff {
    /// No user-provided cutoff (GUI, sync, cross-profile, an executor built
    /// without `with_download_cutoff`): the measured 8 MiB engine floor
    /// (GTC-1) decides, exactly as before.
    Default,
    /// A cutoff the user explicitly asked for (CLI flag or environment
    /// variable). It wins over the 8 MiB engine floor; the provider's own
    /// floor still applies, and the 1 MiB minimum window keeps files under
    /// 2 MiB on a single stream regardless.
    Explicit(u64),
}

impl SegmentCutoff {
    /// Effective size threshold after folding in the provider floor.
    pub fn threshold(self, provider_floor: u64) -> u64 {
        match self {
            SegmentCutoff::Default => SEGMENTED_DOWNLOAD_FILE_FLOOR.max(provider_floor),
            SegmentCutoff::Explicit(cutoff) => cutoff.max(provider_floor),
        }
    }
}

/// The single window planner for every segmented-download path (single
/// file, batch, `pget`, memory budget): clamp to 16, every window at least
/// 1 MiB (`SEGMENTED_DOWNLOAD_MIN_CHUNK_SIZE`), `0` = do not segment.
///
/// `max_streams` is the per-path hard cap (provider maximum, pool leases,
/// pget's 16). The aggregate memory budget documented on
/// `SEGMENTED_DOWNLOAD_TOTAL_READ_BUDGET` depends on the 16 clamp living
/// here and nowhere else.
pub fn plan_segment_count(
    file_size: u64,
    requested_streams: usize,
    max_streams: usize,
    cutoff: SegmentCutoff,
    provider_floor: u64,
) -> usize {
    if requested_streams <= 1 || max_streams == 0 || file_size < cutoff.threshold(provider_floor) {
        return 0;
    }
    let segments = (requested_streams as u64).clamp(1, 16);
    let bounded = if file_size / segments < SEGMENTED_DOWNLOAD_MIN_CHUNK_SIZE {
        file_size / SEGMENTED_DOWNLOAD_MIN_CHUNK_SIZE
    } else {
        segments
    };
    let bounded = bounded.min(max_streams as u64);
    if bounded <= 1 {
        0
    } else {
        bounded as usize
    }
}

fn is_plain_github_provider(provider: &mut dyn StorageProvider) -> bool {
    provider.provider_type() == ProviderType::GitHub
        && !crate::crypt_overlay_provider::is_crypt_overlay_provider(provider)
}

fn segmented_runtime_request(
    provider_type: ProviderType,
    settings: &ResolvedTransferSettings,
    session_max_leases: usize,
) -> (u32, usize) {
    let sftp_tuning = (provider_type == ProviderType::Sftp)
        .then_some(settings.sftp_download_preset)
        .flatten()
        .map(|preset| preset.resolve());
    (
        sftp_tuning
            .map(|tuning| tuning.connections as u32)
            .unwrap_or(settings.download_segments.count()),
        sftp_tuning
            .map(|tuning| tuning.connections)
            .unwrap_or(session_max_leases),
    )
}

/// Eligibility probe for the segmented download path. Returns
/// `Some(N)` (the final segment count after pool cap + provider
/// capability) when the segmented path can be attempted, or `None`
/// when the caller must use a single-stream download. The capability
/// flags this gates on are the same PD-CLI-CONV-E / PD-SFTP-1 /
/// PD-FTP-1 flips: real session pool kind + strict concurrent range.
/// The size threshold and the window count both come from
/// [`plan_segment_count`] applied to `cutoff` and the provider floor.
pub fn provider_segmented_download_eligible(
    primary: &dyn StorageProvider,
    file_size: u64,
    requested_segments: u32,
    max_workers: usize,
    cutoff: SegmentCutoff,
) -> Option<usize> {
    // Capability gate 1: must be a real clone-backed session pool.
    if !matches!(
        primary.transfer_executor_kind(),
        ProviderTransferExecutorKind::HttpClonePool
            | ProviderTransferExecutorKind::SftpConnectionPool
            | ProviderTransferExecutorKind::FtpConnectionPool
    ) {
        return None;
    }

    // Capability gate 2: provider must advertise strict concurrent range
    // download. XFER-01: accept `SupportedAfterProbe` as well as `Supported`,
    // since the runtime range read (and the single-stream fallback on failure)
    // validates providers that can only confirm range safety after a live probe
    // (e.g. several WebDAV servers). `Experimental`/`Unsupported` stay excluded.
    if !matches!(
        primary
            .transfer_capabilities()
            .strict_concurrent_range_download,
        Capability::Supported | Capability::SupportedAfterProbe
    ) {
        return None;
    }

    // Probe `clone_for_transfer()` once so we never start the
    // orchestration on a provider that lies about its pool kind.
    if primary.clone_for_transfer().is_err() {
        return None;
    }

    let segments = plan_segment_count(
        file_size,
        requested_segments as usize,
        max_workers,
        cutoff,
        primary.multi_thread_cutoff_floor(),
    );
    if segments < 2 {
        None
    } else {
        Some(segments)
    }
}

/// A user cancellation is independent of provider text and remote filenames.
#[derive(Debug, thiserror::Error)]
pub enum SegmentedDownloadError {
    #[error("segmented download: Transfer cancelled by user")]
    Cancelled,
    #[error("{0}")]
    Failed(String),
    #[error("{message}")]
    Unavailable {
        message: String,
        reason: &'static str,
    },
    /// A range connection the provider refused to create, with its typed
    /// error: an owner change stays the typed `TargetChanged`.
    #[error("{message}")]
    CloneRefused {
        message: String,
        error: crate::providers::ProviderError,
    },
}

/// Why a run stopped before its windows: a range connection was refused.
const CLONE_REFUSED: &str = "an independent range connection could not be created";

/// Why a run stopped before its windows: the object no longer has the planned size.
const SOURCE_SIZE_CHANGED: &str = "the source size no longer matches the segmented plan";

/// Why a finished segmented download is not published, as the notice says it.
const SOURCE_NOT_VERIFIED: &str =
    "the source changed or could not be verified after the segmented transfer";

/// Why a run stopped on a window that was answered but not usable.
const WINDOW_REFUSED: &str = "a ranged response or its version check was refused";

impl SegmentedDownloadError {
    fn unavailable(message: String, reason: &'static str) -> Self {
        Self::Unavailable { message, reason }
    }

    /// Safe terminal diagnostics, separate from errors containing paths,
    /// provider response bodies or credentials. Cancellation is never a fallback.
    pub fn fallback_reason(&self) -> Option<&'static str> {
        match self {
            Self::Cancelled => None,
            Self::Unavailable { reason, .. } => Some(reason),
            Self::Failed(_) => Some("the segmented download failed"),
            Self::CloneRefused { .. } => Some(CLONE_REFUSED),
        }
    }

    /// Call only when the caller actually selects its fallback download.
    pub fn report_fallback(&self) {
        if let Some(reason) = self.fallback_reason() {
            crate::providers::report_warning(format!(
                "segmented download unavailable: {reason}; using the provider download path"
            ));
        }
    }

    /// Whether the object or the server turned the windows down: the object
    /// changed or could not be shown to be the one they read, a window was
    /// refused, or a pin was refused twice. No transport failed, so one stream
    /// can read it on this same attempt, with or without retries left.
    pub(crate) fn refused_by_the_source(&self) -> bool {
        use crate::providers::multi_thread::PinRefusal;
        matches!(
            self,
            Self::Unavailable { reason, .. }
                if *reason == SOURCE_SIZE_CHANGED
                    || *reason == SOURCE_NOT_VERIFIED
                    || *reason == WINDOW_REFUSED
                    || *reason == crate::providers::content_check::ASSEMBLED_DIFFERS
                    || *reason == PinRefusal::SourceChanged(String::new()).notice()
                    || *reason == PinRefusal::PinUnsupported.notice()
        )
    }

    /// Identify user cancellation without interpreting provider text or paths.
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

/// Run the segmented (intra-file range) download path against the
/// shared transport-agnostic engine. The caller is responsible for the
/// capability gate (use [`provider_segmented_download_eligible`]) and
/// for any retry/fallback envelope: this function returns `Ok(())` on
/// success and `Err(_)` on hard failure (no implicit fallback).
///
/// Every range read is charged to the process-wide speed limiter
/// (`transfer_dag::throttle`) before it is made: `read_range` goes around the
/// byte loops the limiter paces, so a capped download through this path ran at
/// full speed on every pool.
///
/// On entry: `segments >= 2`, `file_size` at/above the threshold the caller's
/// `SegmentCutoff` produced in [`provider_segmented_download_eligible`], and
/// `primary.clone_for_transfer()` is honestly supported.
///
/// On exit: `local_path` is renamed atomically from its `.aerosegtmp`
/// sibling on success; on any error the engine's `SegmentedTemp` removes
/// the temporary while it still holds its claim.
pub async fn run_provider_segmented_download(
    primary: &mut dyn StorageProvider,
    remote_path: &str,
    local_path: &str,
    file_size: u64,
    segments: usize,
    on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    cancel_token: CancellationToken,
) -> Result<(), SegmentedDownloadError> {
    // A publish refused for its content reports like any other: the single
    // stream that takes over is checked in its turn.
    let expected = tokio::select! {
        biased;
        _ = cancel_token.cancelled() => return Err(SegmentedDownloadError::Cancelled),
        expected = primary.content_digest(remote_path, Some(file_size)) => expected,
    };
    crate::providers::content_check::ContentCheck::expecting(expected, local_path)
        .scope(run_provider_segmented_download_with(
            crate::transfer_dag::governor::global(),
            primary,
            remote_path,
            local_path,
            file_size,
            segments,
            on_progress,
            cancel_token,
        ))
        .await
}

/// [`run_provider_segmented_download`] charging an explicit governor.
///
/// The windows are pinned to the first reading of the object. A server that
/// refuses that pin on an object one more reading finds unchanged is read
/// once more for this file without `If-Match`, each answer compared with the
/// first reading's entity tag and the reading after the windows deciding the
/// publish; a replacement is refused either way.
#[allow(clippy::too_many_arguments)]
async fn run_provider_segmented_download_with(
    governor: Arc<crate::transfer_dag::governor::GlobalTransferGovernor>,
    primary: &mut dyn StorageProvider,
    remote_path: &str,
    local_path: &str,
    file_size: u64,
    segments: usize,
    on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    cancel_token: CancellationToken,
) -> Result<(), SegmentedDownloadError> {
    use crate::providers::multi_thread::{
        parallel_refused, read_range_source_through, share_progress, PinRefusal,
    };

    if segments < 2 {
        return Err(SegmentedDownloadError::Failed(
            "segmented download: refusing to run with fewer than 2 segments".to_string(),
        ));
    }

    // What the object looks like before the windows start. Each worker reads
    // a different window, so an object replaced while they run is assembled
    // out of two versions, with every window the length it asked for and the
    // total exactly right: nothing downstream can tell. The reading is used
    // twice, to pin the ranges where the provider has a validator and to
    // refuse the publish if the object moved anyway.
    // Read on the caller's session, which is open and idle while the windows
    // run on their own: opening one costs a full handshake on SFTP and FTP,
    // about 1.3 seconds each, and that cost would be paid per file.
    let reading = tokio::select! {
        biased;
        _ = cancel_token.cancelled() => return Err(SegmentedDownloadError::Cancelled),
        reading = read_range_source_through(primary, remote_path) => reading,
    };
    let before = match reading {
        Ok(reading) => match reading.matches_planned_size(file_size) {
            Ok(()) => reading,
            Err(why) => {
                return Err(SegmentedDownloadError::unavailable(
                    parallel_refused("segmented download", remote_path, &why),
                    SOURCE_SIZE_CHANGED,
                ))
            }
        },
        Err(why) => {
            return Err(SegmentedDownloadError::unavailable(
                parallel_refused("segmented download", remote_path, &why),
                "source metadata could not be read before the segmented transfer",
            ))
        }
    };

    // A server that answers 412 to every pinned window of an object that did
    // not change refuses If-Match; it did not see a replacement. The windows
    // are read once more, for this file only and with no pin, and the reading
    // after them compares entity tag, size and time with `before`, as for a
    // server that ignores the header: anything that moved is refused there.
    let (pinned_progress, unpinned_progress) = share_progress(on_progress);
    let pinned = run_provider_segmented_windows(
        governor.clone(),
        primary,
        remote_path,
        local_path,
        file_size,
        segments,
        pinned_progress,
        cancel_token.clone(),
        &before,
        true,
    )
    .await;
    match pinned {
        // The reason is a fixed phrase, never a path, so a file name cannot
        // pass for this verdict.
        Err(SegmentedDownloadError::Unavailable {
            ref message,
            reason,
        }) if reason == PinRefusal::PinUnsupported.notice() => {
            tracing::warn!(
                "{message}; reading the windows again without If-Match, checked by the reading after them"
            );
            run_provider_segmented_windows(
                governor,
                primary,
                remote_path,
                local_path,
                file_size,
                segments,
                unpinned_progress,
                cancel_token,
                &before,
                false,
            )
            .await
        }
        other => other,
    }
}

/// One attempt of [`run_provider_segmented_download_with`]: the windows, then
/// the reading compared with `before` that decides whether the file is
/// published. Every worker knows the version `before` names; with `send_pin`
/// each range carries it as `If-Match`, without it each answer is compared
/// with it ([`StorageProvider::read_ranges_unpinned`]).
#[allow(clippy::too_many_arguments)]
async fn run_provider_segmented_windows(
    governor: Arc<crate::transfer_dag::governor::GlobalTransferGovernor>,
    primary: &mut dyn StorageProvider,
    remote_path: &str,
    local_path: &str,
    file_size: u64,
    segments: usize,
    on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    cancel_token: CancellationToken,
    before: &crate::providers::multi_thread::RangeSourceFingerprint,
    send_pin: bool,
) -> Result<(), SegmentedDownloadError> {
    use crate::providers::multi_thread::{
        range_read_failed, range_source_changed_through, read_range_paced_with,
        replace_failed_range_worker, run_concurrent_range_download, settle_range_attempt,
        source_changed, ConcurrentRangeConfig, ConcurrentRangeOutcome, PinRefusal, SegmentedRun,
    };
    use crate::providers::ProviderError;
    use std::collections::VecDeque;
    use std::path::{Path, PathBuf};

    // Pre-acquire N independent workers. The first failure aborts the
    // segmented path so the caller can fall back to single-stream.
    let mut workers: Vec<Box<dyn StorageProvider>> = Vec::with_capacity(segments);
    for i in 0..segments {
        if cancel_token.is_cancelled() {
            return Err(SegmentedDownloadError::Cancelled);
        }
        match primary.clone_for_transfer() {
            Ok(mut w) => {
                w.set_range_validator(before.validator());
                if !send_pin {
                    w.read_ranges_unpinned(before.size());
                }
                workers.push(w);
            }
            Err(e) => {
                for mut w in workers {
                    let _ = w.disconnect().await;
                }
                return Err(SegmentedDownloadError::CloneRefused {
                    message: format!(
                        "segmented download: clone {} of {} failed: {}",
                        i + 1,
                        segments,
                        e
                    ),
                    error: e,
                });
            }
        }
    }

    // A window that fails with a recoverable error is attempted again from
    // its mark (`write_range_resuming`) on the worker its failure left here.
    let pool = Arc::new(tokio::sync::Mutex::new(VecDeque::from(workers)));
    let remote_owned = remote_path.to_string();
    let validator = before.validator();

    let cfg = ConcurrentRangeConfig {
        final_path: PathBuf::from(local_path),
        provider_type: primary.provider_type(),
        endpoint_identity: primary.endpoint_identity(),
        total_size: file_size,
        streams: segments,
        max_streams: segments,
        max_parallel: segments,
    };

    let write_one_range =
        move |start_off: u64,
              end_off: u64,
              temp_path: PathBuf,
              aggregate: Arc<std::sync::atomic::AtomicU64>,
              cancel: CancellationToken,
              mark: crate::providers::multi_thread::RangeMark| {
            let pool = pool.clone();
            let remote = remote_owned.clone();
            let validator = validator.clone();
            let governor = governor.clone();
            async move {
                use std::sync::atomic::Ordering;
                use tokio::io::{AsyncSeekExt, AsyncWriteExt};

                let mut provider = {
                    let mut guard = pool.lock().await;
                    guard.pop_front().ok_or_else(|| {
                        ProviderError::TransferFailed(
                            "segmented download: worker pool exhausted (internal invariant)"
                                .to_string(),
                        )
                    })?
                };

                let window_len = end_off - start_off + 1;
                let mut file = tokio::fs::OpenOptions::new()
                    .write(true)
                    .open(&temp_path)
                    .await
                    .map_err(ProviderError::IoError)?;
                file.seek(std::io::SeekFrom::Start(start_off))
                    .await
                    .map_err(ProviderError::IoError)?;

                let mut written = 0u64;
                let copied: Result<(), ProviderError> = async {
                    while written < window_len {
                        if cancel.is_cancelled() {
                            let _ = provider.disconnect().await;
                            return Err(ProviderError::TransferFailed(
                                "Transfer cancelled by user".to_string(),
                            ));
                        }
                        let data = read_range_paced_with(
                            &governor,
                            provider.as_mut(),
                            &remote,
                            start_off + written,
                            window_len - written,
                            segmented_sub_read_size(segments, window_len),
                        )
                        .await
                        .map_err(|e| {
                            range_read_failed("segmented download", start_off + written, e)
                        })?;
                        if data.is_empty() {
                            let _ = provider.disconnect().await;
                            return Err(ProviderError::TransferFailed(format!(
                                "segmented download: short read at offset {} ({} of {} bytes, window [{}, {}])",
                                start_off + written,
                                written,
                                window_len,
                                start_off,
                                end_off
                            )));
                        }
                        file.write_all(&data)
                            .await
                            .map_err(ProviderError::IoError)?;
                        written += data.len() as u64;
                        aggregate.fetch_add(data.len() as u64, Ordering::Relaxed);
                        mark.advance(start_off + written);
                    }
                    Ok(())
                }
                .await;
                if let Err(e) = settle_range_attempt(&mut file, copied).await {
                    let (next, e) = replace_failed_range_worker(provider, validator, e).await;
                    pool.lock().await.push_back(next);
                    return Err(e);
                }
                file.flush().await.map_err(ProviderError::IoError)?;
                let _ = provider.disconnect().await;

                if written != window_len {
                    return Err(ProviderError::TransferFailed(format!(
                        "segmented download: window [{}, {}] wrote {} bytes, expected {}",
                        start_off, end_off, written, window_len
                    )));
                }
                Ok(ConcurrentRangeOutcome::Completed)
            }
        };

    // Internal fail-fast cancels this child, while the caller's token retains
    // an unambiguous user-cancellation signal for the typed outcome below.
    let outcome = run_concurrent_range_download(
        cfg,
        write_one_range,
        cancel_token.child_token(),
        on_progress,
    )
    .await;
    if cancel_token.is_cancelled() {
        // An error already cleans its claimed temporary in the range engine,
        // and a temporary owned by another run whose claim we failed to
        // acquire is never ours to remove. A completed run handed its
        // temporary back to us: dropping it removes it under its claim.
        drop(outcome);
        return Err(SegmentedDownloadError::Cancelled);
    }

    // A 412 to the pin: the object moved, or the server refuses If-Match on the
    // version it still serves. The reading a completed run takes tells which,
    // once for the file.
    if matches!(outcome, Err(ProviderError::PinRefused(_))) {
        let changed = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return Err(SegmentedDownloadError::Cancelled),
            changed = range_source_changed_through(primary, remote_path, before) => changed,
        };
        let verdict = PinRefusal::from_second_reading(changed);
        return Err(SegmentedDownloadError::unavailable(
            verdict.message("segmented download", remote_path),
            verdict.notice(),
        ));
    }

    match outcome {
        Ok(SegmentedRun::Completed(temp)) => {
            // The temporary stays claimed through this reading and the rename.
            let changed = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => {
                    temp.discard();
                    return Err(SegmentedDownloadError::Cancelled);
                }
                changed = range_source_changed_through(primary, remote_path, before) => changed,
            };
            // Read without If-Match, a replacement restored before that reading
            // leaves it unmoved; the content shows it where an MD5 is published.
            let changed = match changed {
                None if !send_pin => tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => {
                        temp.discard();
                        return Err(SegmentedDownloadError::Cancelled);
                    }
                    changed = temp.differs_from_md5(before.content_md5()) => changed,
                },
                other => other,
            };
            // Validation can finish in the same tick as Stop. Refuse publication
            // even when the metadata future won the race.
            if cancel_token.is_cancelled() {
                temp.discard();
                return Err(SegmentedDownloadError::Cancelled);
            }
            match changed {
                Some(what) => {
                    temp.discard();
                    Err(SegmentedDownloadError::unavailable(
                        source_changed("segmented download", remote_path, &what),
                        SOURCE_NOT_VERIFIED,
                    ))
                }
                None => {
                    // It reads the whole file: a Stop does not wait for it, and
                    // nothing is published after one.
                    let checked = tokio::select! {
                        biased;
                        _ = cancel_token.cancelled() => None,
                        checked = temp.check_content(Path::new(local_path)) => Some(checked),
                    };
                    let Some(checked) = checked else {
                        temp.discard();
                        return Err(SegmentedDownloadError::Cancelled);
                    };
                    if let Err(differs) = checked {
                        temp.discard();
                        return Err(SegmentedDownloadError::unavailable(
                            format!("segmented download: {differs}"),
                            crate::providers::content_check::ASSEMBLED_DIFFERS,
                        ));
                    }
                    match temp.publish(Path::new(local_path)).await {
                        Ok(()) => Ok(()),
                        Err(e) => Err(SegmentedDownloadError::unavailable(
                            format!("segmented download: finalize failed: {}", e),
                            "the segmented temporary could not be published",
                        )),
                    }
                }
            }
        }
        Ok(SegmentedRun::ServerIgnoredRange) => Err(SegmentedDownloadError::unavailable(
            "segmented download: server ignored Range; falling back to single-stream".to_string(),
            "the server ignored Range",
        )),
        Err(e) => {
            let reason = if matches!(e, ProviderError::ParallelRefused(_)) {
                WINDOW_REFUSED
            } else {
                "a segmented range transfer failed"
            };
            Err(SegmentedDownloadError::unavailable(
                format!("segmented download: {}", e),
                reason,
            ))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderExecutorSessionModel {
    LockedSingle {
        provider_type: Option<ProviderType>,
    },
    HttpClonePool {
        provider_type: ProviderType,
        max_leases: usize,
    },
    /// SFTP: N independent SSH connections re-dialled by clone workers
    /// (PD-SFTP-1). Same clone-worker dispatch as `HttpClonePool`; the
    /// session pool is labelled `Sftp`, never `HttpClone`.
    SftpConnectionPool {
        provider_type: ProviderType,
        max_leases: usize,
    },
    /// FTP: N independent FTP connections re-dialled by clone workers
    /// (PD-FTP-1, the FTP mirror of `SftpConnectionPool`). Same
    /// clone-worker dispatch; the session pool is labelled `Ftp`, never
    /// `HttpClone`. Distinct from the legacy executor-managed
    /// `FtpSessionPool` GUI path (which never reaches this resolver).
    FtpConnectionPool {
        provider_type: ProviderType,
        max_leases: usize,
    },
}

impl ProviderExecutorSessionModel {
    pub(crate) fn locked(provider_type: Option<ProviderType>) -> Self {
        Self::LockedSingle { provider_type }
    }

    fn session_pool(&self, label: &'static str) -> TransferSessionPoolHandle {
        match self {
            Self::LockedSingle { .. } => TransferSessionPoolHandle::legacy_single(label),
            Self::HttpClonePool { max_leases, .. } => {
                TransferSessionPoolHandle::http_clone(label, *max_leases)
            }
            Self::SftpConnectionPool { max_leases, .. } => {
                TransferSessionPoolHandle::sftp_connection(label, *max_leases)
            }
            Self::FtpConnectionPool { max_leases, .. } => {
                TransferSessionPoolHandle::ftp_connection(label, *max_leases)
            }
        }
    }

    fn is_clone_pool(&self) -> bool {
        matches!(
            self,
            Self::HttpClonePool { .. }
                | Self::SftpConnectionPool { .. }
                | Self::FtpConnectionPool { .. }
        )
    }

    /// Lease budget the resolver committed to. `LockedSingle` is 1;
    /// every pool kind carries its own resolved `max_leases`.
    pub fn max_leases(&self) -> usize {
        match self {
            Self::LockedSingle { .. } => 1,
            Self::HttpClonePool { max_leases, .. } => *max_leases,
            Self::SftpConnectionPool { max_leases, .. } => *max_leases,
            Self::FtpConnectionPool { max_leases, .. } => *max_leases,
        }
    }

    pub fn provider_type(&self) -> Option<ProviderType> {
        match self {
            Self::LockedSingle { provider_type } => *provider_type,
            Self::HttpClonePool { provider_type, .. }
            | Self::SftpConnectionPool { provider_type, .. }
            | Self::FtpConnectionPool { provider_type, .. } => Some(*provider_type),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderListSessionModel {
    LockedSingle {
        provider_type: Option<ProviderType>,
    },
    HttpClonePool {
        provider_type: ProviderType,
        max_leases: usize,
    },
}

impl ProviderListSessionModel {
    pub(crate) fn locked(provider_type: Option<ProviderType>) -> Self {
        Self::LockedSingle { provider_type }
    }

    pub fn session_pool(&self, label: &'static str) -> TransferSessionPoolHandle {
        match self {
            Self::LockedSingle { .. } => TransferSessionPoolHandle::legacy_single(label),
            Self::HttpClonePool { max_leases, .. } => {
                TransferSessionPoolHandle::http_list_clone(label, *max_leases)
            }
        }
    }

    pub fn max_leases(&self) -> usize {
        match self {
            Self::LockedSingle { .. } => 1,
            Self::HttpClonePool { max_leases, .. } => *max_leases,
        }
    }

    pub fn is_clone_pool(&self) -> bool {
        matches!(self, Self::HttpClonePool { .. })
    }
}

/// Decide the transfer session model purely from a provider's transfer
/// capabilities and declared executor kind (DAG-ENGINE F3-T06).
///
/// This is the executor-kind decision extracted as a pure function: no async,
/// no mutex lock, no I/O. `can_clone` is the one fact a probe must supply
/// (`clone_for_transfer().is_ok()`), and `advertised_max_sessions` is the
/// provider's fallback lease count when the capabilities do not pin one.
///
/// The decision is byte-identical to the previous inline logic; isolating it
/// makes the capability-driven choice unit-testable without a live provider.
pub fn resolve_session_model(
    provider_type: ProviderType,
    caps: &TransferCapabilities,
    executor_kind: ProviderTransferExecutorKind,
    can_clone: bool,
    advertised_max_sessions: u16,
    max_concurrent: usize,
) -> ProviderExecutorSessionModel {
    let scheduler_can_parallelize = caps.file_parallel == Capability::Supported
        && caps.session_pool == Capability::Supported
        && can_clone;

    if !scheduler_can_parallelize {
        return ProviderExecutorSessionModel::locked(Some(provider_type));
    }

    let max_leases = caps
        .max_file_slots
        .unwrap_or(advertised_max_sessions)
        .max(1) as usize;
    let max_leases = max_leases.min(max_concurrent.max(1)).max(1);

    match executor_kind {
        ProviderTransferExecutorKind::HttpClonePool => {
            ProviderExecutorSessionModel::HttpClonePool {
                provider_type,
                max_leases,
            }
        }
        ProviderTransferExecutorKind::SftpConnectionPool => {
            ProviderExecutorSessionModel::SftpConnectionPool {
                provider_type,
                max_leases,
            }
        }
        ProviderTransferExecutorKind::FtpConnectionPool => {
            ProviderExecutorSessionModel::FtpConnectionPool {
                provider_type,
                max_leases,
            }
        }
        ProviderTransferExecutorKind::LockedSingle => {
            ProviderExecutorSessionModel::locked(Some(provider_type))
        }
    }
}

/// Compose a runtime-truthful capability snapshot (DAG-P1-01).
///
/// Starts from the provider's advertised [`StorageProvider::transfer_capabilities`]
/// and forces a conservative single-lease profile when the declared executor
/// kind is not pool-backed or the live `clone_for_transfer` probe fails.
/// Advertised multipart/range/checksum fields are preserved so batch shaping
/// still sees protocol truth; only the file-parallel ceiling is demoted.
pub fn compose_runtime_transfer_capabilities(
    advertised: &TransferCapabilities,
    executor_kind: ProviderTransferExecutorKind,
    can_clone: bool,
) -> TransferCapabilities {
    let mut caps = advertised.clone();
    let kind_is_pool = matches!(
        executor_kind,
        ProviderTransferExecutorKind::HttpClonePool
            | ProviderTransferExecutorKind::SftpConnectionPool
            | ProviderTransferExecutorKind::FtpConnectionPool
    );
    let can_realize_file_parallel = kind_is_pool
        && can_clone
        && caps.file_parallel == Capability::Supported
        && caps.session_pool == Capability::Supported;

    if !can_realize_file_parallel {
        caps.file_parallel = Capability::Unsupported;
        caps.session_pool = Capability::Unsupported;
        caps.max_file_slots = Some(1);
    } else {
        // Keep a positive ceiling so settings/session resolution has a bound.
        let slots = caps.max_file_slots.unwrap_or(1).max(1);
        caps.max_file_slots = Some(slots);
    }
    caps
}

/// Align a capability snapshot with the session model the executor actually
/// selected. A locked model can never realize file-parallel even if earlier
/// probes looked optimistic.
pub fn finalize_capabilities_for_session_model(
    caps: &TransferCapabilities,
    session_model: &ProviderExecutorSessionModel,
) -> TransferCapabilities {
    let mut out = caps.clone();
    if !session_model.is_clone_pool() {
        out.file_parallel = Capability::Unsupported;
        out.session_pool = Capability::Unsupported;
        out.max_file_slots = Some(1);
    }
    out
}

/// Resolve session model and the executor-owned capability snapshot together.
///
/// Uses one provider lock, one clone probe, and finalizes capabilities against
/// the chosen session model so advertised file-parallel cannot outlive a
/// locked outcome.
pub async fn resolve_provider_executor_runtime(
    provider: &Arc<Mutex<Option<Box<dyn StorageProvider>>>>,
    max_concurrent: usize,
) -> (ProviderExecutorSessionModel, TransferCapabilities) {
    let provider_lock = provider.lock().await;
    let Some(provider) = provider_lock.as_ref() else {
        return (
            ProviderExecutorSessionModel::locked(None),
            TransferCapabilities::default(),
        );
    };

    let mut advertised = provider.transfer_capabilities();
    // Bind the Auto policy to this same live provider snapshot, even when a
    // provider overrides `transfer_capabilities` with a minimal snapshot.
    advertised.preferred_download_segments =
        Some(download_segments_preference_for(provider.provider_type()));
    let kind = provider.transfer_executor_kind();
    let can_clone = provider.clone_for_transfer().is_ok();
    let runtime_caps = compose_runtime_transfer_capabilities(&advertised, kind, can_clone);
    let model = resolve_session_model(
        provider.provider_type(),
        &runtime_caps,
        kind,
        can_clone,
        provider.transfer_executor_max_sessions(),
        max_concurrent,
    );
    let executor_caps = finalize_capabilities_for_session_model(&runtime_caps, &model);
    (model, executor_caps)
}

/// Resolve user settings, session ownership and executor capabilities from one
/// live provider snapshot.
///
/// Keeping this composition atomic prevents a successful settings probe from
/// being followed by a failed executor probe that would leave public
/// `max_concurrent` above the actual session-pool capacity.
pub async fn resolve_provider_transfer_runtime(
    provider: &Arc<Mutex<Option<Box<dyn StorageProvider>>>>,
    input: TransferSettingsInput,
) -> (
    ResolvedTransferSettings,
    ProviderExecutorSessionModel,
    TransferCapabilities,
) {
    let requested_max_concurrent = input
        .max_concurrent
        .unwrap_or(DEFAULT_MAX_CONCURRENT)
        .clamp(MIN_MAX_CONCURRENT, MAX_MAX_CONCURRENT) as usize;
    let (session_model, capabilities) =
        resolve_provider_executor_runtime(provider, requested_max_concurrent).await;
    let runtime_settings = resolve_transfer_settings_for_capabilities(input, &capabilities);
    tracing::info!(
        "download streams requested: {}",
        runtime_settings.download_segments
    );

    debug_assert_eq!(
        runtime_settings.max_concurrent as usize,
        session_model.max_leases(),
        "effective settings and executor session capacity must share one snapshot"
    );

    (runtime_settings, session_model, capabilities)
}

/// Thin async wrapper over [`resolve_session_model`]: locks the provider,
/// gathers the capability inputs and the `clone_for_transfer` probe, then
/// delegates the decision to the pure function.
pub async fn resolve_provider_executor_session_model(
    provider: &Arc<Mutex<Option<Box<dyn StorageProvider>>>>,
    max_concurrent: usize,
) -> ProviderExecutorSessionModel {
    resolve_provider_executor_runtime(provider, max_concurrent)
        .await
        .0
}

pub async fn resolve_provider_list_session_model(
    provider: &Arc<Mutex<Option<Box<dyn StorageProvider>>>>,
    requested_checkers: usize,
) -> ProviderListSessionModel {
    let provider_lock = provider.lock().await;
    let Some(provider) = provider_lock.as_ref() else {
        return ProviderListSessionModel::locked(None);
    };

    let provider_type = provider.provider_type();
    let caps = provider.transfer_capabilities();
    let scanner_can_clone =
        provider.list_executor_kind() == ProviderListExecutorKind::HttpClonePool;
    let scheduler_can_parallelize =
        caps.list_parallel == Capability::Supported && provider.clone_for_list().is_ok();

    if scanner_can_clone && scheduler_can_parallelize {
        let advertised = caps
            .max_checker_slots
            .unwrap_or_else(|| provider.list_executor_max_sessions())
            .max(1) as usize;
        ProviderListSessionModel::HttpClonePool {
            provider_type,
            max_leases: advertised.min(requested_checkers.max(1)).max(1),
        }
    } else {
        ProviderListSessionModel::locked(Some(provider_type))
    }
}

/// Warm-connection reuse pool shared by the clone-pool transfer executors
/// (PD-FTP-2). A worker that opted in via
/// [`StorageProvider::supports_transfer_worker_reuse`] and finished a file
/// cleanly is parked here; the next file pops it and reuses its live
/// connection instead of paying a fresh control handshake. The pool is
/// bounded implicitly by the session-lease semaphore (never more than
/// `max_leases` workers are alive at once), so no explicit cap is needed.
/// Providers that do not opt in are never parked, so their branch keeps the
/// exact per-file re-dial behaviour and the pool stays empty for them.
#[derive(Clone, Default)]
struct WarmWorkerPool {
    workers: Arc<Mutex<Vec<WarmWorker>>>,
}

/// How many files one warm connection serves before it is retired and the
/// next file dials afresh. A session that lives across thousands of files
/// accumulates state no single transfer would ever see (the review battery of
/// 2026-09-06 hit the SFTP client's open-handle counter on 4 of 5000 files
/// with unbounded reuse); rclone's pools retire connections the same way.
/// 128 files amortise the handshake to well under 1% per file on a WAN link.
const WARM_WORKER_MAX_FILES: u32 = 128;

/// A clone worker together with the number of files it has already served.
struct WarmWorker {
    provider: Box<dyn StorageProvider>,
    files_served: u32,
}

impl WarmWorker {
    fn fresh(provider: Box<dyn StorageProvider>) -> Self {
        Self {
            provider,
            files_served: 0,
        }
    }
}

impl WarmWorkerPool {
    /// Pop a parked warm worker, if any is available for reuse.
    async fn take(&self) -> Option<WarmWorker> {
        self.workers.lock().await.pop()
    }

    /// Park a worker for the next file to reuse, but only when it opted into
    /// reuse AND its last transfer succeeded: a failed or skipped transfer may
    /// leave the control/data stream desynced, so that connection is dropped
    /// (closed on `Box` drop) rather than recycled. A worker that has served
    /// [`WARM_WORKER_MAX_FILES`] files is retired the same way.
    async fn park(&self, mut worker: WarmWorker, outcome: &TransferOutcome) {
        worker.files_served = worker.files_served.saturating_add(1);
        if matches!(outcome, TransferOutcome::Success)
            && worker.provider.supports_transfer_worker_reuse()
            && worker.files_served < WARM_WORKER_MAX_FILES
        {
            self.workers.lock().await.push(worker);
        }
    }
}

/// [`ProviderDownloadExecutor::takes_files_while_listing`] for an executor
/// built from `model` and `capabilities`, before it exists.
pub fn download_takes_files_while_listing(
    model: &ProviderExecutorSessionModel,
    capabilities: &TransferCapabilities,
) -> bool {
    model.is_clone_pool()
        && !download_groups_bulk(&finalize_capabilities_for_session_model(
            capabilities,
            model,
        ))
}

/// True when downloads go out in native bulks
/// ([`TransferExecutor::bulk_group_key`]).
fn download_groups_bulk(capabilities: &TransferCapabilities) -> bool {
    capabilities.bulk_download == Capability::Supported
        && !capabilities.resume_download.is_available()
}

pub struct ProviderDownloadExecutor {
    sink: Arc<dyn TransferEventSink>,
    provider: Arc<Mutex<Option<Box<dyn StorageProvider>>>>,
    runtime_settings: ResolvedTransferSettings,
    cancel_token: CancellationToken,
    session_model: ProviderExecutorSessionModel,
    /// Runtime capability snapshot used by the batch DAG builder (DAG-P1-01).
    capabilities: TransferCapabilities,
    /// Caller-specific fan-out threshold, in addition to the shared size floor.
    download_cutoff: SegmentCutoff,
    /// Whole-file attempts per entry id (DAG-P2-07 retry telemetry).
    attempt_counts: AttemptCounts,
    /// Warm-connection reuse pool (PD-FTP-2). Clone-pool workers that finished
    /// a file successfully are parked here so the next file reuses their live
    /// connection instead of re-dialling, matching how rclone amortises the
    /// per-file control handshake. Only providers that opt in via
    /// [`StorageProvider::supports_transfer_worker_reuse`] are ever returned
    /// here, so non-opted transports (SFTP, HTTP clone) keep the exact
    /// per-file re-dial behaviour and this pool stays empty for them.
    warm_workers: WarmWorkerPool,
}

impl ProviderDownloadExecutor {
    pub fn new(
        sink: Arc<dyn TransferEventSink>,
        provider: Arc<Mutex<Option<Box<dyn StorageProvider>>>>,
        runtime_settings: ResolvedTransferSettings,
        cancel_token: CancellationToken,
        session_model: ProviderExecutorSessionModel,
        capabilities: TransferCapabilities,
    ) -> Self {
        Self {
            sink,
            provider,
            runtime_settings,
            cancel_token,
            capabilities: finalize_capabilities_for_session_model(&capabilities, &session_model),
            session_model,
            download_cutoff: SegmentCutoff::Default,
            attempt_counts: AttemptCounts::default(),
            warm_workers: WarmWorkerPool::default(),
        }
    }

    /// True when a folder's files can start while the folder is still being
    /// listed ([`crate::transfer_orchestrator::execute_batch_live`]): each
    /// file runs on a session of its own, so a listing on the connected one
    /// overlaps them. A single shared session runs the listing and the files
    /// one after the other anyway, and a native bulk plans its groups over the
    /// whole list, so both keep the known list.
    pub fn takes_files_while_listing(&self) -> bool {
        self.session_model.is_clone_pool() && !download_groups_bulk(&self.capabilities)
    }

    /// Apply a caller's segmented-download cutoff. The default
    /// (`SegmentCutoff::Default`) leaves existing callers on the measured
    /// 8 MiB engine floor; `SegmentCutoff::Explicit` lets a user's cutoff
    /// replace it. At execution time the threshold is raised to the
    /// provider's `multi_thread_cutoff_floor`, matching the single-file
    /// setter, and the window count comes from `plan_segment_count`.
    pub fn with_download_cutoff(mut self, cutoff: SegmentCutoff) -> Self {
        self.download_cutoff = cutoff;
        self
    }

    /// A worker for one file; the provider's typed refusal (an owner change, a
    /// cancellation) is kept, never turned into text.
    async fn clone_worker(&self) -> Result<WarmWorker, crate::providers::ProviderError> {
        if let Some(worker) = self.warm_workers.take().await {
            return Ok(worker);
        }
        let provider_lock = self.provider.lock().await;
        provider_lock
            .as_ref()
            .ok_or(crate::providers::ProviderError::NotConnected)
            .and_then(|provider| provider.clone_for_transfer())
            .map(WarmWorker::fresh)
    }

    async fn execute_locked(&self, entry: TransferEntry) -> TransferOutcome {
        let mut provider_lock = self.provider.lock().await;
        match provider_lock.as_mut() {
            Some(provider) => self.execute_with_provider(entry, provider.as_mut()).await,
            None => self.failed_download(
                entry,
                DownloadAttemptFailure::Text("Provider disconnected".to_string()),
            ),
        }
    }

    async fn execute_with_provider(
        &self,
        mut entry: TransferEntry,
        provider: &mut dyn StorageProvider,
    ) -> TransferOutcome {
        let file_transfer_id = entry.id.clone();
        self.emit_download_start(&entry, &file_transfer_id);

        let destination = std::path::PathBuf::from(&entry.local_path);
        if crate::providers::seen_local::check(&destination).is_err() {
            return self.failed_download(entry, DownloadAttemptFailure::LocalChanged);
        }

        let retry_policy = self.runtime_settings.retry_policy();
        let mut last_error = DownloadAttemptFailure::Text(String::new());

        // Kept across attempts: a retry after a refusal reads the moved object too.
        let mut source_refused = false;
        for attempt in 0..=retry_policy.max_retries {
            if self.cancel_token.is_cancelled() {
                last_error = DownloadAttemptFailure::Cancelled;
                break;
            }

            if attempt > 0 {
                let delay = retry_policy.delay_for_attempt(attempt);
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
                    _ = self.cancel_token.cancelled() => {
                        last_error = DownloadAttemptFailure::Cancelled;
                        break;
                    }
                }
            }

            // Meter every attempt actually made (first try included) before
            // it runs, so a cancel during backoff or mid-transfer still
            // leaves an honest count behind.
            note_transfer_attempt(&self.attempt_counts, &entry.id, attempt + 1);
            match self
                .download_attempt(
                    provider,
                    &mut entry,
                    &file_transfer_id,
                    attempt,
                    &mut source_refused,
                )
                .await
            {
                Ok(()) => {
                    crate::preserve_remote_mtime(&entry.local_path, entry.modified.as_deref());
                    self.emit_download_complete(&entry, &file_transfer_id);
                    return TransferOutcome::Success;
                }
                Err(error) => {
                    last_error = error;
                    if crate::providers::seen_local::was_refused(&destination)
                        && !last_error.is_cancellation()
                    {
                        last_error = DownloadAttemptFailure::LocalChanged;
                        break;
                    }
                    // The next attempt forgets a refusal inside the provider.
                    source_refused |= provider.download_was_refused();
                    if attempt_is_over(self.cancel_token.is_cancelled(), &last_error) {
                        break;
                    }
                    if attempt >= retry_policy.max_retries
                        || !last_error.retryable(&entry.remote_path)
                    {
                        break;
                    }
                    warn!(
                        "Retrying provider download {} (attempt {}/{}): {}",
                        entry.remote_path,
                        attempt + 1,
                        retry_policy.max_retries,
                        last_error.text()
                    );
                }
            }
        }

        crate::providers::seen_local::left_in_part(&destination).await;
        self.failed_download(entry, last_error)
    }

    async fn download_attempt(
        &self,
        provider: &mut dyn StorageProvider,
        entry: &mut TransferEntry,
        file_transfer_id: &str,
        attempt: u32,
        source_refused: &mut bool,
    ) -> Result<(), DownloadAttemptFailure> {
        let remote_path = entry.remote_path.clone();
        let local_path = entry.local_path.clone();

        // Only a part that recorded the version it was started from counts;
        // the provider then checks that version against the file as it is now.
        let partial_offset = if resumes_from_the_temporary(
            attempt,
            provider.supports_resume(),
            crate::providers::atomic_write::inplace_active(),
        ) {
            crate::providers::atomic_write::resumable_part_len(std::path::Path::new(&local_path))
                .await
        } else {
            0
        };

        // GTC-1: opportunistic intra-file range parallelism.
        //
        // Gated on (attempt == 0 && no .aerotmp resume) so a hard
        // failure in the segmented path cleanly degrades to the legacy
        // single-stream path on the next retry, preserving the existing
        // retry envelope. The capability check inside
        // `try_segmented_download_attempt` re-locks the session model,
        // provider capability flag, and file-size floor honestly.
        // One stream taking over from refused windows on this attempt counts
        // from zero: the mark keeps the bar where the windows left it.
        let mark = crate::providers::multi_thread::ProgressMark::default();
        let (requested_segments, _) = segmented_runtime_request(
            provider.provider_type(),
            &self.runtime_settings,
            self.session_model.max_leases(),
        );
        if attempt == 0 && partial_offset == 0 && requested_segments > 1 {
            match self
                .try_segmented_download_attempt(
                    provider,
                    entry,
                    Some(download_progress_callback(
                        Arc::clone(&self.sink),
                        self.cancel_token.clone(),
                        file_transfer_id,
                        entry,
                        mark.clone(),
                    )),
                )
                .await
            {
                SegmentedAttempt::NotTaken => {}
                SegmentedAttempt::Finished(result) => return result,
                SegmentedAttempt::Refused => {
                    *source_refused = true;
                    self.read_entry_again(provider, entry).await;
                }
            }
        }
        let file_size = entry.size;

        let progress_cb = Some(download_progress_callback(
            Arc::clone(&self.sink),
            self.cancel_token.clone(),
            file_transfer_id,
            entry,
            mark,
        ));

        let size_based_secs = file_size / 50_000;
        let effective_timeout = self
            .runtime_settings
            .timeout_seconds
            .max(size_based_secs + self.runtime_settings.timeout_seconds)
            + crate::providers::content_check::allowance(file_size).as_secs();

        if *source_refused {
            provider.expect_moved_source();
        }
        let dl_future = if partial_offset > 0 {
            tracing::info!(
                "Resuming download from {} bytes (attempt {}): {}",
                partial_offset,
                attempt,
                remote_path
            );
            provider.resume_download_checked(&remote_path, &local_path, partial_offset, progress_cb)
        } else {
            provider.download_checked(
                &remote_path,
                &local_path,
                (file_size > 0).then_some(file_size),
                progress_cb,
            )
        };

        // FINDING-4 Part B: race the in-flight download against the session
        // cancel token so a user Stop drops the current file promptly instead of
        // only taking effect at the next file/retry boundary. Dropping the future
        // tears the transport stream down (russh SFTP is async).
        let cancel = self.cancel_token.clone();
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(DownloadAttemptFailure::Cancelled),
            res = tokio::time::timeout(Duration::from_secs(effective_timeout), dl_future) => {
                match res {
                    Ok(result) => result.map_err(DownloadAttemptFailure::Provider),
                    Err(_) => Err(DownloadAttemptFailure::TimedOut(effective_timeout)),
                }
            }
        };
        // The response that carried the bytes knows better than any reading
        // before it, and better than the listing if a fallback ran inside the
        // provider, which this path cannot see.
        if result.is_ok() {
            if let Some(time) = provider.take_download_time(*source_refused) {
                entry.modified = Some(time);
            }
        }
        result
    }

    /// What one stream is about to read may not be what the listing saw: its
    /// size sets the time limit and its time goes on the local file. One reading,
    /// only after a refusal. If it fails the listing stands: an old time makes the
    /// next sync see the remote as newer and download again, which loses nothing.
    /// A provider whose transfer reports a time replaces this one after the
    /// download. Otherwise a replacement dated before the listed time is the case
    /// this misses: the local file looks newer and a sync skips the remote until
    /// it passes that time. Clearing the time is worse, the local write time is
    /// later still.
    async fn read_entry_again(
        &self,
        provider: &mut dyn StorageProvider,
        entry: &mut TransferEntry,
    ) {
        let limit = Duration::from_secs(self.runtime_settings.timeout_seconds);
        let reading = tokio::select! {
            biased;
            _ = self.cancel_token.cancelled() => return,
            reading = tokio::time::timeout(limit, provider.stat(&entry.remote_path)) => reading,
        };
        if let Ok(Ok(fresh)) = reading {
            if fresh.size > 0 {
                entry.size = fresh.size;
            }
            if let Some(time) = fresh.modified {
                if crate::parse_remote_mtime(&time).is_some() {
                    entry.modified = Some(time);
                }
            }
        }
    }

    /// Try the segmented (intra-file range) download path. A hard failure
    /// finishes the attempt: the caller's retry envelope is responsible for the
    /// next one, which is single-stream because the segmented branch is gated
    /// on `attempt == 0`.
    async fn try_segmented_download_attempt(
        &self,
        primary: &mut dyn StorageProvider,
        entry: &TransferEntry,
        on_progress: Option<crate::providers::multi_thread::ProgressCallback>,
    ) -> SegmentedAttempt {
        let file_size = entry.size;
        // R21: the threshold folds the caller's cutoff (explicit, or the
        // measured 8 MiB default) with the provider's own floor, so the batch
        // path applies the same bound as the single-file
        // `set_multi_thread_download` setter.
        if file_size
            < self
                .download_cutoff
                .threshold(primary.multi_thread_cutoff_floor())
        {
            return SegmentedAttempt::NotTaken;
        }

        // Single-source-of-truth gate: capability + session-pool kind +
        // anti-fragmentation count + pool-cap clamp.
        let (requested_segments, max_segments) = segmented_runtime_request(
            primary.provider_type(),
            &self.runtime_settings,
            self.session_model.max_leases(),
        );
        let Some(segments) = provider_segmented_download_eligible(
            primary,
            file_size,
            requested_segments,
            max_segments,
            self.download_cutoff,
        ) else {
            return SegmentedAttempt::NotTaken;
        };

        let outcome = run_provider_segmented_download(
            primary,
            &entry.remote_path,
            &entry.local_path,
            file_size,
            segments,
            on_progress,
            self.cancel_token.clone(),
        )
        .await;
        match outcome {
            Ok(()) => SegmentedAttempt::Finished(Ok(())),
            // The object turned the windows down: one stream reads it on this
            // attempt, so a run with no retries left does not fail the file.
            Err(e) if !self.cancel_token.is_cancelled() && e.refused_by_the_source() => {
                e.report_fallback();
                SegmentedAttempt::Refused
            }
            Err(e) => {
                if !self.cancel_token.is_cancelled() {
                    if let Some(reason) = e.fallback_reason() {
                        crate::providers::report_warning(format!(
                            "segmented download unavailable: {reason}; subsequent attempts use the provider download path"
                        ));
                    }
                }
                // A refused clone keeps its typed error, as the direct clone
                // path does: an owner change stops the job's queued items.
                SegmentedAttempt::Finished(Err(match e {
                    e if e.is_cancelled() => DownloadAttemptFailure::Cancelled,
                    SegmentedDownloadError::CloneRefused { error, .. } => {
                        DownloadAttemptFailure::Provider(error)
                    }
                    e => DownloadAttemptFailure::Text(e.to_string()),
                }))
            }
        }
    }

    fn emit_download_start(&self, entry: &TransferEntry, file_transfer_id: &str) {
        self.sink.emit_transfer_event(crate::TransferEvent {
            event_type: "file_start".to_string(),
            transfer_id: file_transfer_id.to_string(),
            filename: entry.display_name.clone(),
            direction: "download".to_string(),
            message: Some(format!("Downloading: {}", entry.remote_path)),
            progress: Some(crate::TransferProgress {
                transfer_id: file_transfer_id.to_string(),
                filename: entry.display_name.clone(),
                transferred: 0,
                total: entry.size,
                percentage: 0,
                speed_bps: 0,
                eta_seconds: 0,
                direction: "download".to_string(),
                total_files: None,
                path: None,
            }),
            path: Some(entry.remote_path.clone()),
            delta_stats: None,
            fallback_reason: None,
        });
    }

    fn emit_download_complete(&self, entry: &TransferEntry, file_transfer_id: &str) {
        self.sink.emit_transfer_event(crate::TransferEvent {
            event_type: "file_complete".to_string(),
            transfer_id: file_transfer_id.to_string(),
            filename: entry.display_name.clone(),
            direction: "download".to_string(),
            message: Some(format!("Downloaded: {}", entry.display_name)),
            progress: None,
            path: Some(entry.remote_path.clone()),
            delta_stats: None,
            fallback_reason: None,
        });
    }

    fn failed_download(
        &self,
        entry: TransferEntry,
        last_error: DownloadAttemptFailure,
    ) -> TransferOutcome {
        // Typed: a cancellation is our flag or the provider's typed one, an
        // owner change the typed `TargetChanged`; the domain carrier keeps
        // congestion and Retry-After while the public event stays redacted.
        let failure = if self.cancel_token.is_cancelled() {
            DownloadAttemptFailure::Cancelled.into_failure()
        } else {
            last_error.into_failure()
        };

        self.sink.emit_transfer_event(crate::TransferEvent {
            event_type: "file_error".to_string(),
            transfer_id: entry.id,
            filename: entry.display_name.clone(),
            direction: "download".to_string(),
            message: Some(failure.message.clone()),
            progress: None,
            path: Some(entry.remote_path.clone()),
            delta_stats: None,
            fallback_reason: None,
        });

        TransferOutcome::Failed(failure)
    }
}

/// How one download attempt failed. A cancellation and an owner change are
/// the typed variants only: the text of a provider's error is the server's
/// sentence and never decides either (a server can write the cancellation
/// phrase or the `CONNECTION_CHANGED: ` marker into it).
#[derive(Debug)]
enum DownloadAttemptFailure {
    Provider(crate::providers::ProviderError),
    TimedOut(u64),
    Cancelled,
    /// The file at the destination was saved after the comparison
    /// ([`crate::providers::seen_local`]): it stays, and no attempt helps.
    LocalChanged,
    /// Text with no typed error behind it (no worker, no provider, a
    /// segmented reading): its class only, never an owner change.
    Text(String),
}

impl DownloadAttemptFailure {
    /// The text the retry classification reads and the log shows.
    fn text(&self) -> String {
        match self {
            Self::Provider(error) => error.to_string(),
            Self::TimedOut(seconds) => format!("Download timed out after {seconds} seconds"),
            Self::Cancelled => "Transfer cancelled by user".into(),
            Self::LocalChanged => crate::providers::seen_local::CHANGED.into(),
            Self::Text(text) => text.clone(),
        }
    }

    /// Whether another attempt may help: a typed provider error by its own
    /// directive (`TransferError::from_provider`: an owner change or a
    /// permanent refusal is never retried, whatever its detail says, a
    /// "timeout" included); a timeout yes; text by its class.
    fn retryable(&self, path: &str) -> bool {
        match self {
            Self::Provider(error) => {
                crate::transfer_dag::TransferError::from_provider(error).retry
                    != crate::transfer_dag::error::RetryDirective::Never
            }
            Self::TimedOut(_) => true,
            Self::Cancelled | Self::LocalChanged => false,
            Self::Text(text) => crate::sync::classify_sync_error(text, Some(path)).retryable,
        }
    }

    fn is_cancellation(&self) -> bool {
        matches!(
            self,
            Self::Cancelled | Self::Provider(crate::providers::ProviderError::Cancelled)
        )
    }

    fn into_failure(self) -> TransferFailure {
        match self {
            Self::Cancelled | Self::Provider(crate::providers::ProviderError::Cancelled) => {
                TransferFailure::new(
                    crate::transfer_domain::TransferFailureKind::Cancelled,
                    "Transfer cancelled by user",
                    false,
                )
            }
            // Typed: only `ProviderError::TargetChanged` is an owner change.
            Self::Provider(error) => TransferFailure::from_transfer_error(
                &crate::transfer_dag::TransferError::from_provider(&error),
            ),
            Self::TimedOut(seconds) => TransferFailure::new(
                crate::transfer_domain::TransferFailureKind::Timeout,
                format!("Download timed out after {seconds} seconds"),
                true,
            ),
            Self::LocalChanged => TransferFailure::new(
                crate::transfer_domain::TransferFailureKind::LocalIo,
                crate::providers::seen_local::CHANGED,
                false,
            ),
            Self::Text(text) => TransferFailure::from_transfer_error(
                &crate::transfer_dag::TransferError::from_untrusted_text(text),
            ),
        }
    }
}

/// An upload error does not prove whether its write committed. Retain the
/// provider's typed error for safe presentation, but never replay a whole file.
#[derive(Debug)]
enum UploadAttemptFailure {
    Provider(crate::providers::ProviderError),
    TimedOut(u64),
    Cancelled,
    /// Stopped or timed out once the provider had asked the server to end the
    /// upload: the file may be there.
    Unconfirmed,
}

impl UploadAttemptFailure {
    /// Whether the file may be stored whatever stopped the upload, so a Stop
    /// does not make it a plain cancellation.
    fn is_unconfirmed(&self) -> bool {
        match self {
            Self::Unconfirmed => true,
            Self::Provider(error) => crate::providers::was_applied(error),
            Self::TimedOut(_) | Self::Cancelled => false,
        }
    }

    fn into_failure(self) -> TransferFailure {
        use crate::providers::ProviderError;
        let (mut failure, uncertain) = match self {
            Self::Cancelled | Self::Provider(ProviderError::Cancelled) => {
                return TransferFailure::new(
                    crate::transfer_domain::TransferFailureKind::Cancelled,
                    "Transfer cancelled by user",
                    false,
                );
            }
            Self::Unconfirmed => {
                let kind = crate::transfer_domain::TransferFailureKind::SessionUnconfirmed;
                let message = crate::transfer_domain::user_facing_transfer_failure_message(&kind);
                return TransferFailure::new(kind, message, false);
            }
            Self::Provider(error) => {
                // Preserve typed redaction for permanent refusals. Classification
                // decorates diagnostics only; it never authorizes write replay.
                let failure = TransferFailure::from_transfer_error(
                    &crate::transfer_dag::TransferError::from_provider(&error),
                );
                let uncertain = !matches!(
                    error,
                    ProviderError::AlreadyExists(_)
                        | ProviderError::InvalidPath(_)
                        | ProviderError::InvalidConfig(_)
                        | ProviderError::NotFound(_)
                        | ProviderError::NotSupported(_)
                        | ProviderError::AuthenticationFailed(_)
                        | ProviderError::HostKeyRejected(_)
                        | ProviderError::PermissionDenied(_)
                        | ProviderError::FileTooLarge(_)
                        | ProviderError::QuotaExceeded(_)
                        | ProviderError::ReadOnly(_)
                        | ProviderError::RestrictedChar { .. }
                ) && failure.retryable;
                (failure, uncertain)
            }
            Self::TimedOut(seconds) => (
                TransferFailure::new(
                    crate::transfer_domain::TransferFailureKind::Timeout,
                    format!("Upload timed out after {seconds} seconds"),
                    false,
                ),
                true,
            ),
        };
        if uncertain {
            failure.message = format!(
                "Upload outcome uncertain: {}. Check the destination before retrying.",
                failure.message,
            );
        }
        // Carry terminalness through the domain-to-DAG adapter too: diagnostic
        // words such as "timeout" must not reopen an outer retry budget.
        failure.retryable = false;
        failure
    }
}

pub struct ProviderUploadExecutor {
    no_clobber: bool,
    sink: Arc<dyn TransferEventSink>,
    provider: Arc<Mutex<Option<Box<dyn StorageProvider>>>>,
    runtime_settings: ResolvedTransferSettings,
    commit_message: Option<String>,
    cancel_token: CancellationToken,
    session_model: ProviderExecutorSessionModel,
    /// Runtime capability snapshot used by the batch DAG builder (DAG-P1-01).
    capabilities: TransferCapabilities,
    /// Whole-file attempts per entry id (DAG-P2-07 retry telemetry).
    attempt_counts: AttemptCounts,
    /// Warm-connection reuse pool (PD-FTP-2), the upload twin of
    /// [`ProviderDownloadExecutor::warm_workers`]. See its doc for the
    /// opt-in + success gating that keeps non-FTP transports untouched.
    warm_workers: WarmWorkerPool,
    /// Where interrupted uploads are recorded when the caller chose it, `None`
    /// inside for nowhere. Not chosen: the store of this installation.
    upload_resume_store: Option<Option<UploadResumeStore>>,
    /// Go on from an earlier interrupted upload where its record proves the
    /// partial on the server, instead of only recording this one.
    resume_uploads: bool,
}

impl ProviderUploadExecutor {
    pub fn new(
        sink: Arc<dyn TransferEventSink>,
        provider: Arc<Mutex<Option<Box<dyn StorageProvider>>>>,
        runtime_settings: ResolvedTransferSettings,
        commit_message: Option<String>,
        cancel_token: CancellationToken,
        session_model: ProviderExecutorSessionModel,
        capabilities: TransferCapabilities,
    ) -> Self {
        Self {
            no_clobber: false,
            sink,
            provider,
            runtime_settings,
            commit_message,
            cancel_token,
            capabilities: finalize_capabilities_for_session_model(&capabilities, &session_model),
            session_model,
            attempt_counts: AttemptCounts::default(),
            warm_workers: WarmWorkerPool::default(),
            upload_resume_store: None,
            resume_uploads: false,
        }
    }

    /// Resume the files an earlier run left halfway (`put -r --partial`).
    /// A partial that is not proved to be ours is still replaced whole.
    pub fn with_resume_uploads(mut self, resume: bool) -> Self {
        self.resume_uploads = resume;
        self
    }

    /// Record interrupted uploads in `store` instead of the default one.
    pub fn with_upload_resume_store(mut self, store: Option<UploadResumeStore>) -> Self {
        self.upload_resume_store = Some(store);
        self
    }

    pub fn with_no_clobber(mut self, no_clobber: bool) -> Self {
        self.no_clobber = no_clobber;
        if no_clobber {
            // Only the conditional whole-file operation carries the server
            // precondition; ordinary bulk/multipart/resume must not bypass it.
            self.capabilities.bulk_upload = Capability::Unsupported;
            self.capabilities.multipart_upload = Capability::Unsupported;
            self.capabilities.resume_upload = Capability::Unsupported;
            self.capabilities.offset_upload = Capability::Unsupported;
            self.capabilities.upload_session = Capability::Unsupported;
        }
        self
    }

    /// A worker for one file; the provider's typed refusal (an owner change, a
    /// cancellation) is kept, never turned into text.
    async fn clone_worker(&self) -> Result<WarmWorker, crate::providers::ProviderError> {
        if let Some(worker) = self.warm_workers.take().await {
            return Ok(worker);
        }
        let provider_lock = self.provider.lock().await;
        provider_lock
            .as_ref()
            .ok_or(crate::providers::ProviderError::NotConnected)
            .and_then(|provider| provider.clone_for_transfer())
            .map(WarmWorker::fresh)
    }

    async fn execute_locked(&self, entry: TransferEntry) -> TransferOutcome {
        let mut provider_lock = self.provider.lock().await;
        match provider_lock.as_mut() {
            Some(provider) => self.execute_with_provider(entry, provider.as_mut()).await,
            None => self.failed_upload(entry, "Provider disconnected".to_string()),
        }
    }

    async fn execute_with_provider(
        &self,
        entry: TransferEntry,
        provider: &mut dyn StorageProvider,
    ) -> TransferOutcome {
        let file_transfer_id = entry.id.clone();
        let file_size = transfer_entry_upload_size(&entry).await;
        self.emit_upload_start(&entry, &file_transfer_id, file_size);

        if self.cancel_token.is_cancelled() {
            return self.failed_upload(entry, "Transfer cancelled by user".into());
        }
        // Name refusals are permanent per-file failures. Validate before any
        // I/O, retaining the actionable restricted-character reason.
        if let Err(error) =
            crate::restricted_chars::validate_path(provider.provider_type(), &entry.remote_path)
        {
            return self.emit_upload_failure(
                entry,
                TransferFailure::new(
                    crate::transfer_domain::TransferFailureKind::InvalidPath,
                    error.to_string(),
                    false,
                ),
            );
        }

        // Providers own safe request/part recovery and lazy session preparation
        // (including pinned host keys and carried working directories). A whole
        // upload must never be replayed here after an uncertain acknowledgement.
        note_transfer_attempt(&self.attempt_counts, &entry.id, 1);
        match self
            .upload_attempt(provider, &entry, &file_transfer_id, file_size)
            .await
        {
            Ok(false) => {
                self.sink.emit_transfer_event(crate::TransferEvent {
                    event_type: "file_skip".into(),
                    transfer_id: file_transfer_id.clone(),
                    filename: entry.display_name.clone(),
                    direction: "upload".into(),
                    message: Some("Skipped: destination already exists".into()),
                    progress: None,
                    path: Some(entry.remote_path.clone()),
                    delta_stats: None,
                    fallback_reason: None,
                });
                TransferOutcome::Skipped {
                    reason: "Destination already exists".into(),
                }
            }
            Ok(true) => {
                self.emit_upload_complete(&entry, &file_transfer_id);
                TransferOutcome::Success
            }
            Err(error) => {
                if self.cancel_token.is_cancelled() && !error.is_unconfirmed() {
                    return self.failed_upload(entry, "Transfer cancelled by user".into());
                }
                self.emit_upload_failure(entry, error.into_failure())
            }
        }
    }

    async fn upload_attempt(
        &self,
        provider: &mut dyn StorageProvider,
        entry: &TransferEntry,
        file_transfer_id: &str,
        file_size: u64,
    ) -> Result<bool, UploadAttemptFailure> {
        let remote_path = entry.remote_path.clone();
        let local_path = entry.local_path.clone();
        let commit_message = self.commit_message.clone();
        let size_secs = file_size / 50_000;
        let eff_timeout = self
            .runtime_settings
            .timeout_seconds
            .max(size_secs + self.runtime_settings.timeout_seconds);

        if self.no_clobber && !provider.supports_upload_if_absent() {
            return Err(UploadAttemptFailure::Provider(
                crate::providers::ProviderError::NotSupported(
                    "Provider cannot guarantee a create-only upload".into(),
                ),
            ));
        }
        if is_plain_github_provider(provider) {
            let github = provider
                .as_any_mut()
                .downcast_mut::<crate::providers::github::GitHubProvider>()
                .ok_or_else(|| {
                    UploadAttemptFailure::Provider(crate::providers::ProviderError::NotSupported(
                        "Failed to access GitHub provider".into(),
                    ))
                })?;
            let upload = async {
                match tokio::time::timeout(
                    Duration::from_secs(eff_timeout),
                    github.upload_file(&local_path, &remote_path, commit_message.as_deref()),
                )
                .await
                {
                    Ok(result) => result.map_err(UploadAttemptFailure::Provider),
                    Err(_) => Err(UploadAttemptFailure::TimedOut(eff_timeout)),
                }
            };
            return tokio::select! {
                biased;
                _ = self.cancel_token.cancelled() => {
                    Err(UploadAttemptFailure::Cancelled)
                }
                result = upload => result.map(|()|true),
            };
        }

        let sink = Arc::clone(&self.sink);
        let transfer_id = file_transfer_id.to_string();
        let display_name = entry.display_name.clone();
        let remote_path_for_progress = entry.remote_path.clone();
        let cancel_token = self.cancel_token.clone();
        // FINDING-4 Part B: separate handle to race the in-flight upload against
        // a user Stop (the one above is moved into the progress closure).
        let cancel_race = self.cancel_token.clone();
        let speed_meter = crate::transfer_speed::SpeedMeter::new();

        let progress: Option<Box<dyn Fn(u64, u64) + Send>> =
            Some(Box::new(move |transferred, total| {
                if cancel_token.is_cancelled() {
                    return;
                }

                let percentage = if total > 0 {
                    ((transferred as f64 / total as f64) * 100.0) as u8
                } else {
                    0
                };
                let speed = speed_meter.bps(transferred);
                let remaining = total.max(file_size).saturating_sub(transferred);
                let eta = if speed > 0 {
                    (remaining as f64 / speed as f64) as u64
                } else {
                    0
                };

                sink.emit_transfer_event(crate::TransferEvent {
                    event_type: "progress".to_string(),
                    transfer_id: transfer_id.clone(),
                    filename: display_name.clone(),
                    direction: "upload".to_string(),
                    message: None,
                    progress: Some(crate::TransferProgress {
                        transfer_id: transfer_id.clone(),
                        filename: display_name.clone(),
                        transferred,
                        total: total.max(file_size),
                        percentage,
                        speed_bps: speed,
                        eta_seconds: eta as u32,
                        direction: "upload".to_string(),
                        total_files: None,
                        path: None,
                    }),
                    path: Some(remote_path_for_progress.clone()),
                    delta_stats: None,
                    fallback_reason: None,
                });
            }));
        provider.forget_finish();
        let upload = async {
            if self.no_clobber {
                provider
                    .upload_if_absent(&local_path, &remote_path, progress)
                    .await
            } else {
                // Recorded as every other upload, so Resume can go on from an
                // interruption here. Dropped by a Stop or the timeout, the
                // ticket keeps the record.
                let default_store;
                let store = match &self.upload_resume_store {
                    Some(chosen) => chosen.as_ref(),
                    None => {
                        default_store = UploadResumeStore::default_store();
                        default_store.as_ref()
                    }
                };
                let plan = crate::upload_resume::plan_upload(
                    provider,
                    store,
                    &local_path,
                    &remote_path,
                    self.resume_uploads,
                )
                .await?;
                // `Some` holds the callback of a whole upload still to do.
                let whole = match plan.action {
                    UploadAction::Resume { offset, proof } => {
                        match append_and_check(
                            provider,
                            &local_path,
                            &remote_path,
                            offset,
                            &proof,
                            progress,
                        )
                        .await?
                        {
                            Appended::Done => None,
                            // Nothing was sent: the whole file, under the same
                            // record.
                            Appended::Refused { on_progress, .. } => Some(on_progress),
                        }
                    }
                    UploadAction::Whole => Some(progress),
                };
                if let Some(progress) = whole {
                    provider.upload(&local_path, &remote_path, progress).await?;
                }
                if let Some(ticket) = plan.ticket {
                    ticket.completed();
                }
                Ok(())
            }
        };
        let upload_fut = tokio::time::timeout(
            Duration::from_secs(eff_timeout),
            crate::providers::commit_message::with(commit_message.as_deref(), upload),
        );
        let outcome = tokio::select! {
            biased;
            _ = cancel_race.cancelled() => Err(UploadAttemptFailure::Cancelled),
            res = upload_fut => match res {
                Ok(Ok(()))=>Ok(true),
                Ok(Err(crate::providers::ProviderError::AlreadyExists(_))) if self.no_clobber=>Ok(false),
                Ok(Err(error))=>Err(UploadAttemptFailure::Provider(error)),
                Err(_) => Err(UploadAttemptFailure::TimedOut(eff_timeout)),
            },
        };
        match outcome {
            Err(UploadAttemptFailure::Cancelled | UploadAttemptFailure::TimedOut(_))
                if provider.finish_was_in_flight() =>
            {
                Err(UploadAttemptFailure::Unconfirmed)
            }
            outcome => outcome,
        }
    }

    fn emit_upload_start(&self, entry: &TransferEntry, file_transfer_id: &str, file_size: u64) {
        self.sink.emit_transfer_event(crate::TransferEvent {
            event_type: "file_start".to_string(),
            transfer_id: file_transfer_id.to_string(),
            filename: entry.display_name.clone(),
            direction: "upload".to_string(),
            message: Some(format!("Uploading: {}", entry.remote_path)),
            progress: Some(crate::TransferProgress {
                transfer_id: file_transfer_id.to_string(),
                filename: entry.display_name.clone(),
                transferred: 0,
                total: file_size,
                percentage: 0,
                speed_bps: 0,
                eta_seconds: 0,
                direction: "upload".to_string(),
                total_files: None,
                path: None,
            }),
            path: Some(entry.remote_path.clone()),
            delta_stats: None,
            fallback_reason: None,
        });
    }

    fn emit_upload_complete(&self, entry: &TransferEntry, file_transfer_id: &str) {
        self.sink.emit_transfer_event(crate::TransferEvent {
            event_type: "file_complete".to_string(),
            transfer_id: file_transfer_id.to_string(),
            filename: entry.display_name.clone(),
            direction: "upload".to_string(),
            message: Some(format!("Uploaded: {}", entry.display_name)),
            progress: None,
            path: Some(entry.remote_path.clone()),
            delta_stats: None,
            fallback_reason: None,
        });
    }

    fn failed_upload(&self, entry: TransferEntry, last_error: String) -> TransferOutcome {
        // The token, never the text (U12).
        let failure = if self.cancel_token.is_cancelled() {
            TransferFailure::new(
                crate::transfer_domain::TransferFailureKind::Cancelled,
                "Transfer cancelled by user",
                false,
            )
        } else {
            TransferFailure::from_raw_message(&last_error)
        };

        self.emit_upload_failure(entry, failure)
    }

    fn emit_upload_failure(
        &self,
        entry: TransferEntry,
        failure: TransferFailure,
    ) -> TransferOutcome {
        self.sink.emit_transfer_event(crate::TransferEvent {
            event_type: "file_error".to_string(),
            transfer_id: entry.id,
            filename: entry.display_name.clone(),
            direction: "upload".to_string(),
            message: Some(failure.message.clone()),
            progress: None,
            path: Some(entry.remote_path.clone()),
            delta_stats: None,
            fallback_reason: None,
        });

        TransferOutcome::Failed(failure)
    }
}

#[async_trait]
impl TransferExecutor for ProviderDownloadExecutor {
    fn is_transfer_cancelled(&self) -> bool {
        self.cancel_token.is_cancelled()
    }

    fn bulk_group_key(&self, entry: &TransferEntry) -> Option<String> {
        if !download_groups_bulk(&self.capabilities) {
            return None;
        }
        crate::transfer_bulk::group_key(entry, false)
    }

    async fn execute_bulk_with_session(
        &self,
        entries: Vec<TransferEntry>,
        session: TransferSessionLease,
        cancel: Arc<std::sync::atomic::AtomicBool>,
    ) -> Vec<TransferOutcome> {
        for entry in &entries {
            note_transfer_attempt(&self.attempt_counts, &entry.id, 1);
        }
        let outcomes = crate::transfer_bulk::execute_provider_bulk(
            &self.provider,
            &self.sink,
            &entries,
            false,
            &self.cancel_token,
            &cancel,
            self.runtime_settings.timeout_seconds,
        )
        .await;
        drop(session);
        outcomes
    }

    fn provider_type(&self) -> Option<ProviderType> {
        self.session_model.provider_type()
    }

    async fn endpoint_identity(&self) -> crate::transfer_dag::EndpointIdentity {
        let provider = self.provider.lock().await;
        provider
            .as_ref()
            .map(|provider| provider.endpoint_identity())
            .unwrap_or_else(|| {
                crate::transfer_dag::EndpointIdentity::new(
                    self.provider_type()
                        .map(|provider| provider.to_string())
                        .unwrap_or_else(|| "unknown".to_string()),
                    "provider-download-disconnected",
                    "",
                )
            })
    }

    fn transfer_capabilities(&self) -> TransferCapabilities {
        self.capabilities.clone()
    }

    fn session_pool(&self, _max_concurrent: usize) -> TransferSessionPoolHandle {
        self.session_model.session_pool("provider-download")
    }

    async fn execute(&self, entry: TransferEntry) -> TransferOutcome {
        self.execute_locked(entry).await
    }

    fn take_transfer_attempts(&self, entry_id: &str) -> Option<u32> {
        take_transfer_attempts(&self.attempt_counts, entry_id)
    }

    async fn execute_with_session(
        &self,
        entry: TransferEntry,
        session_lease: TransferSessionLease,
    ) -> TransferOutcome {
        if !self.session_model.is_clone_pool() {
            let outcome = self.execute_locked(entry).await;
            drop(session_lease);
            return outcome;
        }

        let outcome = match self.clone_worker().await {
            Ok(mut worker) => {
                let outcome = self
                    .execute_with_provider(entry, worker.provider.as_mut())
                    .await;
                // PD-FTP-2: return the still-warm worker to the pool (gated on
                // opt-in + success) so the next file reuses its connection.
                // Parked before releasing the lease, so the waiter that wakes
                // on the freed permit finds it ready to pop.
                self.warm_workers.park(worker, &outcome).await;
                outcome
            }
            Err(error) => self.failed_download(entry, DownloadAttemptFailure::Provider(error)),
        };
        drop(session_lease);
        outcome
    }
}

#[async_trait]
impl TransferExecutor for ProviderUploadExecutor {
    fn bulk_group_key(&self, entry: &TransferEntry) -> Option<String> {
        if self.capabilities.bulk_upload != Capability::Supported
            || self.capabilities.resume_upload.is_available()
        {
            return None;
        }
        crate::transfer_bulk::group_key(entry, true)
    }

    async fn execute_bulk_with_session(
        &self,
        entries: Vec<TransferEntry>,
        session: TransferSessionLease,
        cancel: Arc<std::sync::atomic::AtomicBool>,
    ) -> Vec<TransferOutcome> {
        for entry in &entries {
            note_transfer_attempt(&self.attempt_counts, &entry.id, 1);
        }
        let outcomes = crate::transfer_bulk::execute_provider_bulk(
            &self.provider,
            &self.sink,
            &entries,
            true,
            &self.cancel_token,
            &cancel,
            self.runtime_settings.timeout_seconds,
        )
        .await;
        drop(session);
        outcomes
    }

    fn provider_type(&self) -> Option<ProviderType> {
        self.session_model.provider_type()
    }

    async fn endpoint_identity(&self) -> crate::transfer_dag::EndpointIdentity {
        let provider = self.provider.lock().await;
        provider
            .as_ref()
            .map(|provider| provider.endpoint_identity())
            .unwrap_or_else(|| {
                crate::transfer_dag::EndpointIdentity::new(
                    self.provider_type()
                        .map(|provider| provider.to_string())
                        .unwrap_or_else(|| "unknown".to_string()),
                    "provider-upload-disconnected",
                    "",
                )
            })
    }

    fn transfer_capabilities(&self) -> TransferCapabilities {
        self.capabilities.clone()
    }

    fn session_pool(&self, _max_concurrent: usize) -> TransferSessionPoolHandle {
        self.session_model.session_pool("provider-upload")
    }

    async fn execute(&self, entry: TransferEntry) -> TransferOutcome {
        self.execute_locked(entry).await
    }

    fn take_transfer_attempts(&self, entry_id: &str) -> Option<u32> {
        take_transfer_attempts(&self.attempt_counts, entry_id)
    }

    async fn execute_with_session(
        &self,
        entry: TransferEntry,
        session_lease: TransferSessionLease,
    ) -> TransferOutcome {
        if !self.session_model.is_clone_pool() {
            let outcome = self.execute_locked(entry).await;
            drop(session_lease);
            return outcome;
        }

        let outcome = match self.clone_worker().await {
            Ok(mut worker) => {
                let outcome = self
                    .execute_with_provider(entry, worker.provider.as_mut())
                    .await;
                // PD-FTP-2: park the warm worker for the next file (opt-in +
                // success gated), the upload twin of the download path.
                self.warm_workers.park(worker, &outcome).await;
                outcome
            }
            Err(error) => {
                if self.cancel_token.is_cancelled() {
                    self.failed_upload(entry, "Transfer cancelled by user".into())
                } else {
                    self.emit_upload_failure(
                        entry,
                        UploadAttemptFailure::Provider(error).into_failure(),
                    )
                }
            }
        };
        drop(session_lease);
        outcome
    }

    // ---- DAG-P1-03: real per-part multipart wire contract --------------------

    fn supports_multipart_wire(&self) -> bool {
        self.capabilities.multipart_upload.is_available()
    }

    fn is_transfer_cancelled(&self) -> bool {
        self.cancel_token.is_cancelled()
    }

    async fn multipart_begin(
        &self,
        entry: &TransferEntry,
        layout: &MultipartLayout,
    ) -> Result<MultipartHandle, TransferFailure> {
        if self.cancel_token.is_cancelled() {
            return Err(crate::transfer_multipart::cancelled_failure());
        }
        let mut provider_lock = self.provider.lock().await;
        let provider = provider_lock.as_mut().ok_or_else(|| {
            transfer_failure_from_message("Provider disconnected", Some(&entry.remote_path))
        })?;
        crate::restricted_chars::validate_path(provider.provider_type(), &entry.remote_path)
            .map_err(|e| transfer_failure_from_message(&e.to_string(), Some(&entry.remote_path)))?;
        let begin = provider.begin_multipart_upload(
            &entry.remote_path,
            layout.total_size,
            Some(&layout.content_type),
            Some(&entry.local_path),
        );
        tokio::select! {
            biased;
            _ = self.cancel_token.cancelled() => {
                Err(crate::transfer_multipart::cancelled_failure())
            }
            result = begin => result.map_err(|e| {
                crate::transfer_multipart::transfer_failure_from_provider(
                    &e,
                    Some(&entry.remote_path),
                )
            }),
        }
    }

    async fn multipart_upload_part(
        &self,
        entry: &TransferEntry,
        handle: &MultipartHandle,
        part_number: u32,
        data: Vec<u8>,
    ) -> Result<UploadedPart, TransferFailure> {
        self.multipart_upload_part_body(
            entry,
            handle,
            part_number,
            crate::transfer_multipart::PartBody::owned(data),
        )
        .await
    }

    async fn multipart_upload_part_body(
        &self,
        entry: &TransferEntry,
        handle: &MultipartHandle,
        part_number: u32,
        body: crate::transfer_multipart::PartBody,
    ) -> Result<UploadedPart, TransferFailure> {
        if self.cancel_token.is_cancelled() {
            return Err(crate::transfer_multipart::cancelled_failure());
        }

        // Prefer an independent clone when the provider supports it so part
        // nodes can overlap under the chunk budget without holding the
        // primary session mutex for the entire PUT body.
        let cloned_worker = {
            let mut guard = self.provider.lock().await;
            let provider = guard.as_mut().ok_or_else(|| {
                transfer_failure_from_message("Provider disconnected", Some(&entry.remote_path))
            })?;
            clone_multipart_worker(provider.as_mut())
        };

        // DAG-P2-05: thread the `PartBody` to the provider's streaming entry
        // point. Streaming-capable providers avoid materializing the whole part;
        // the rest fall back to their owned-buffer `upload_part` via the default.
        let upload = async {
            if let Some(mut worker) = cloned_worker {
                worker.upload_part_body(handle, part_number, body).await
            } else {
                let mut guard = self.provider.lock().await;
                let provider = guard
                    .as_mut()
                    .ok_or(crate::providers::ProviderError::NotConnected)?;
                provider.upload_part_body(handle, part_number, body).await
            }
        };

        tokio::select! {
            biased;
            _ = self.cancel_token.cancelled() => {
                Err(crate::transfer_multipart::cancelled_failure())
            }
            result = upload => result.map_err(|e| {
                crate::transfer_multipart::transfer_failure_from_provider(
                    &e,
                    Some(&entry.local_path),
                )
            }),
        }
    }

    async fn multipart_complete(
        &self,
        entry: &TransferEntry,
        handle: MultipartHandle,
        parts: Vec<UploadedPart>,
    ) -> Result<(), TransferFailure> {
        let unused = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.multipart_complete_tracked(entry, handle, parts, unused)
            .await
    }

    async fn multipart_complete_tracked(
        &self,
        entry: &TransferEntry,
        handle: MultipartHandle,
        parts: Vec<UploadedPart>,
        finish_dispatched: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), TransferFailure> {
        if self.cancel_token.is_cancelled() {
            return Err(crate::transfer_multipart::cancelled_failure());
        }
        let mut provider_lock = self.provider.lock().await;
        if self.cancel_token.is_cancelled() {
            return Err(crate::transfer_multipart::cancelled_failure());
        }
        let provider = provider_lock.as_mut().ok_or_else(|| {
            transfer_failure_from_message("Provider disconnected", Some(&entry.remote_path))
        })?;
        let unsafe_abort = provider.abort_after_finish_is_unsafe();
        if unsafe_abort {
            // Do NOT set `finish_dispatched` here: the provider flips it only
            // after any request-limiter wait, right before the HTTP finish send.
            provider.set_finish_dispatch_signal(Some(Arc::clone(&finish_dispatched)));
        }
        let outcome = {
            let complete = provider.complete_multipart_upload(handle, parts);
            tokio::select! {
                biased;
                _ = self.cancel_token.cancelled() => {
                    if unsafe_abort && finish_dispatched.load(std::sync::atomic::Ordering::SeqCst) {
                        // Cancellation arrived after the finish HTTP request was
                        // actually dispatched: do not abort the session.
                        Err(crate::transfer_domain::TransferFailure::new(
                            crate::transfer_domain::TransferFailureKind::SessionUnconfirmed,
                            crate::transfer_domain::user_facing_transfer_failure_message(
                                &crate::transfer_domain::TransferFailureKind::SessionUnconfirmed,
                            ),
                            false,
                        ))
                    } else {
                        Err(crate::transfer_multipart::cancelled_failure())
                    }
                }
                result = complete => result.map_err(|e| {
                    if crate::providers::was_applied(&e) {
                        return crate::transfer_domain::TransferFailure::new(
                            crate::transfer_domain::TransferFailureKind::SessionUnconfirmed,
                            crate::transfer_domain::user_facing_transfer_failure_message(
                                &crate::transfer_domain::TransferFailureKind::SessionUnconfirmed,
                            ),
                            false,
                        );
                    }
                    if unsafe_abort {
                        // Definite refusal: restore drop-abort protection while
                        // the caller runs `abort_multipart_file`.
                        finish_dispatched.store(false, std::sync::atomic::Ordering::SeqCst);
                    }
                    crate::transfer_multipart::transfer_failure_from_provider(
                        &e,
                        Some(&entry.remote_path),
                    )
                }),
            }
        };
        if unsafe_abort {
            provider.set_finish_dispatch_signal(None);
        }
        outcome
    }

    async fn multipart_abort(&self, entry: &TransferEntry, handle: MultipartHandle) {
        let mut provider_lock = self.provider.lock().await;
        if let Some(provider) = provider_lock.as_mut() {
            if let Err(error) = provider.abort_multipart_upload(handle).await {
                warn!(
                    "Best-effort multipart abort failed for {}: {}",
                    entry.remote_path, error
                );
            }
        }
    }

    fn multipart_emit_file_start(&self, entry: &TransferEntry, total_size: u64) {
        self.emit_upload_start(entry, &entry.id, total_size);
    }

    fn multipart_emit_file_complete(&self, entry: &TransferEntry) {
        self.emit_upload_complete(entry, &entry.id);
    }

    fn multipart_emit_file_error(&self, entry: &TransferEntry, failure: &TransferFailure) {
        self.sink.emit_transfer_event(crate::TransferEvent {
            event_type: "file_error".to_string(),
            transfer_id: entry.id.clone(),
            filename: entry.display_name.clone(),
            direction: "upload".to_string(),
            message: Some(failure.message.clone()),
            progress: None,
            path: Some(entry.remote_path.clone()),
            delta_stats: None,
            fallback_reason: None,
        });
    }
}

async fn transfer_entry_upload_size(entry: &TransferEntry) -> u64 {
    if entry.size > 0 {
        entry.size
    } else {
        tokio::fs::metadata(&entry.local_path)
            .await
            .map(|m| m.len())
            .unwrap_or(0)
    }
}

/// Is this attempt over, whoever stopped it?
///
/// Split out because it is the only part that decides anything, and inside the
/// loop it cannot be reached without a provider, a runtime and a live socket. A
/// branch that changes behaviour and cannot be reached by a test is where a
/// regression hides.
///
/// It answers ONE question with both available sources. The loop used to
/// consult only the local flag while the failure built at the end consulted the
/// message too, so a cancellation the PROVIDER reported was retried to the
/// policy limit and only then labelled cancelled: two readers of the same
/// question, disagreeing, with the wasteful answer running first.
fn attempt_is_over(locally_cancelled: bool, last_error: &DownloadAttemptFailure) -> bool {
    locally_cancelled || last_error.is_cancellation()
}

/// How the segmented path left one download attempt.
enum SegmentedAttempt {
    /// Not applicable: one stream reads the file, as listed.
    NotTaken,
    /// Done, or failed in a way the retry envelope answers.
    Finished(Result<(), DownloadAttemptFailure>),
    /// The object or the server turned the windows down: one stream reads it on
    /// this same attempt.
    Refused,
}

/// The progress callback of one download attempt, reporting to the executor's
/// sink. The bar shows `mark`; speed and time left follow the bytes this path is
/// really moving, so a path catching up on the mark does not read as stalled.
fn download_progress_callback(
    sink: Arc<dyn crate::transfer_event_sink::TransferEventSink>,
    cancel_token: CancellationToken,
    transfer_id: &str,
    entry: &TransferEntry,
    mark: crate::providers::multi_thread::ProgressMark,
) -> crate::providers::multi_thread::ProgressCallback {
    let transfer_id = transfer_id.to_string();
    let display_name = entry.display_name.clone();
    let remote_path = entry.remote_path.clone();
    let file_size = entry.size;
    let speed_meter = crate::transfer_speed::SpeedMeter::new();
    Box::new(move |moved, reported| {
        if cancel_token.is_cancelled() {
            return;
        }
        // The count, the total and the percentage all answer to one total: what
        // the path reading the file reports, or the listing when it reports none.
        let total = if reported > 0 { reported } else { file_size };
        let transferred = mark.shown(moved, total);
        let percentage = if total > 0 {
            ((transferred as f64 / total as f64) * 100.0) as u8
        } else {
            0
        };
        let speed = speed_meter.bps(moved);
        let remaining = total.saturating_sub(moved);
        let eta = if speed > 0 {
            (remaining as f64 / speed as f64) as u64
        } else {
            0
        };
        sink.emit_transfer_event(crate::TransferEvent {
            event_type: "progress".to_string(),
            transfer_id: transfer_id.clone(),
            filename: display_name.clone(),
            direction: "download".to_string(),
            message: None,
            progress: Some(crate::TransferProgress {
                transfer_id: transfer_id.clone(),
                filename: display_name.clone(),
                transferred,
                total,
                percentage,
                speed_bps: speed,
                eta_seconds: eta as u32,
                direction: "download".to_string(),
                total_files: None,
                path: None,
            }),
            path: Some(remote_path.clone()),
            delta_stats: None,
            fallback_reason: None,
        });
    })
}

/// Whether a download retry goes on from the `.aerotmp` an earlier attempt
/// left. Not in place: an in-place download writes the destination itself and
/// leaves no `.aerotmp`, so one found there was left by an earlier download
/// out of place, and its length is no offset into this one (the provider's
/// resume would go on from the destination and append the remote bytes from
/// one offset at another).
fn resumes_from_the_temporary(attempt: u32, supports_resume: bool, inplace: bool) -> bool {
    attempt > 0 && supports_resume && !inplace
}

#[cfg(test)]
mod tests {
    /// One stream taking over from refused windows: the bar holds where they
    /// left it, while speed and time left follow the bytes really moving.
    #[test]
    fn a_fallback_holds_the_bar_and_keeps_measuring_its_speed() {
        #[derive(Default)]
        struct Recorder(std::sync::Mutex<Vec<crate::TransferProgress>>);
        impl crate::transfer_event_sink::TransferEventSink for Recorder {
            fn emit_transfer_event(&self, event: crate::TransferEvent) {
                self.0.lock().unwrap().extend(event.progress);
            }
        }
        let recorder = Arc::new(Recorder::default());
        let entry = TransferEntry {
            id: "big".to_string(),
            display_name: "big".to_string(),
            remote_path: "/big".to_string(),
            local_path: "/tmp/big".to_string(),
            size: 1000,
            modified: None,
        };
        let mark = crate::providers::multi_thread::ProgressMark::default();
        let callback = || {
            download_progress_callback(
                recorder.clone(),
                CancellationToken::new(),
                "id",
                &entry,
                mark.clone(),
            )
        };
        callback()(800, 1000);
        let fallback = callback();
        fallback(10, 1000);
        std::thread::sleep(Duration::from_millis(150));
        fallback(110, 1000);
        fallback(900, 1000);
        {
            let seen = recorder.0.lock().unwrap();
            let bar: Vec<u64> = seen.iter().map(|p| p.transferred).collect();
            assert_eq!(bar, [800, 800, 800, 900]);
            assert_eq!(seen[2].percentage, 80);
            assert!(seen[2].speed_bps > 0, "the stream is moving bytes");
            assert!(seen[2].eta_seconds > 0, "890 bytes are left to read");
        }

        // The unpinned pass and the provider fallbacks share one callback, so
        // their real count has to reach it through `share_progress`.
        recorder.0.lock().unwrap().clear();
        let (pinned, unpinned) =
            crate::providers::multi_thread::share_progress(Some(download_progress_callback(
                recorder.clone(),
                CancellationToken::new(),
                "id",
                &entry,
                crate::providers::multi_thread::ProgressMark::default(),
            )));
        let (pinned, unpinned) = (pinned.unwrap(), unpinned.unwrap());
        pinned(800, 1000);
        unpinned(10, 1000);
        std::thread::sleep(Duration::from_millis(150));
        unpinned(110, 1000);
        {
            let seen = recorder.0.lock().unwrap();
            assert_eq!(seen[2].transferred, 800, "the bar holds");
            assert!(seen[2].speed_bps > 0, "the unpinned pass is moving bytes");
            assert!(seen[2].eta_seconds > 0, "890 bytes are left to read");
        }

        // A replacement shorter than the listing: all three answer to one total.
        recorder.0.lock().unwrap().clear();
        let shorter = callback();
        shorter(500, 500);
        let seen = recorder.0.lock().unwrap();
        assert_eq!(
            (seen[0].transferred, seen[0].total, seen[0].percentage),
            (500, 500, 100)
        );
    }

    /// Only a refusal by the object or the server goes straight to one stream;
    /// a failure of the transport keeps the attempt it has.
    #[test]
    fn only_the_object_refusing_the_windows_takes_one_stream_at_once() {
        use crate::providers::multi_thread::PinRefusal;
        let refused = |reason| SegmentedDownloadError::unavailable(String::new(), reason);
        assert!(refused(SOURCE_SIZE_CHANGED).refused_by_the_source());
        assert!(refused(SOURCE_NOT_VERIFIED).refused_by_the_source());
        assert!(refused(PinRefusal::SourceChanged(String::new()).notice()).refused_by_the_source());
        assert!(refused(PinRefusal::PinUnsupported.notice()).refused_by_the_source());
        assert!(refused(WINDOW_REFUSED).refused_by_the_source());
        assert!(refused(crate::providers::content_check::ASSEMBLED_DIFFERS).refused_by_the_source());
        assert!(!refused("a segmented range transfer failed").refused_by_the_source());
        assert!(!SegmentedDownloadError::Cancelled.refused_by_the_source());
    }

    #[test]
    fn segmented_notices_exclude_error_details_and_cancellation() {
        // The process-wide warning queue is one for every test of the run.
        let _warning_queue = crate::providers::WARNING_QUEUE_TEST_LOCK.blocking_lock();
        use super::SegmentedDownloadError;
        let _ = crate::providers::take_warnings();
        let error = SegmentedDownloadError::unavailable(
            "https://host/private?token=secret: refusing to read it in parallel".into(),
            "an independent range connection could not be created",
        );
        error.report_fallback();
        assert_eq!(crate::providers::take_warnings(), vec![
            "segmented download unavailable: an independent range connection could not be created; using the provider download path"
        ]);
        SegmentedDownloadError::Cancelled.report_fallback();
        assert!(crate::providers::take_warnings().is_empty());
    }

    #[test]
    fn a_retry_in_place_does_not_resume_from_a_temporary() {
        assert!(super::resumes_from_the_temporary(1, true, false));
        assert!(!super::resumes_from_the_temporary(1, true, true));
        assert!(!super::resumes_from_the_temporary(0, true, false));
        assert!(!super::resumes_from_the_temporary(1, false, false));
    }

    /// A cancellation the provider reported ends the attempt, like our own flag.
    ///
    /// Before, only the local flag was consulted here while the failure built
    /// at the end consulted the message as well, so a provider cancellation was
    /// retried to the policy limit and only then labelled cancelled. The retry
    /// was wasted work against an operation nobody wanted finished.
    #[test]
    fn a_cancellation_ends_the_attempt_whichever_side_reported_it() {
        use super::DownloadAttemptFailure as Failure;
        use crate::providers::ProviderError;
        let server = |text: &str| Failure::Provider(ProviderError::Other(text.into()));
        assert!(super::attempt_is_over(
            true,
            &server("connection reset by peer")
        ));
        assert!(super::attempt_is_over(
            false,
            &Failure::Provider(ProviderError::Cancelled)
        ));
        assert!(super::attempt_is_over(false, &Failure::Cancelled));

        // An ordinary failure still gets its retries.
        assert!(!super::attempt_is_over(
            false,
            &server("connection reset by peer")
        ));
        // A server's sentence that says "cancelled" is not a cancellation.
        assert!(!super::attempt_is_over(
            false,
            &server("Transfer cancelled by user")
        ));
        assert!(!super::attempt_is_over(
            false,
            &server("the transfer could not be cancelled")
        ));
    }

    /// 4557680629: a server's text that opens with the owner-change marker,
    /// carried by a provider error on the download executor's path, is not an
    /// owner change, and its cancellation phrase is not a cancellation; only
    /// the typed errors are.
    #[test]
    fn a_server_marker_on_the_download_path_is_not_an_owner_change() {
        use super::DownloadAttemptFailure as Failure;
        use crate::providers::ProviderError;
        use crate::transfer_domain::TransferFailureKind;
        let forged = Failure::Provider(ProviderError::Other(
            "CONNECTION_CHANGED: the authorization changed; reconnect and compare again".into(),
        ));
        assert_ne!(
            forged.into_failure().kind,
            TransferFailureKind::TargetChanged
        );
        let phrase = Failure::Provider(ProviderError::Other("Transfer cancelled by user".into()));
        assert_ne!(phrase.into_failure().kind, TransferFailureKind::Cancelled);
        assert_eq!(
            Failure::Provider(ProviderError::TargetChanged)
                .into_failure()
                .kind,
            TransferFailureKind::TargetChanged
        );
        assert_eq!(
            Failure::Provider(ProviderError::Cancelled)
                .into_failure()
                .kind,
            TransferFailureKind::Cancelled
        );
    }
    /// The memory a segmented download plans to hold does not grow with the
    /// file.
    ///
    /// Two sizes, not one, and the assertion is that the peak does NOT scale.
    /// A single figure, however small, is a statement about that one run; the
    /// question the defect asks is whether the number follows the input.
    ///
    /// It followed it. `read_range` returns a `Vec`, so a sub-read is held
    /// whole, the workers run concurrently with `max_parallel` equal to the
    /// segment count, and the peak is their product. The per-request cap of
    /// 64 MiB bounds one of them and reads as though it bounded the download.
    ///
    /// Below a gigabyte it never applied at all: the sub-read is
    /// `min(window, 64 MiB)` and the window is the file over the segments, so
    /// each worker held a sixteenth of the file and the peak was the whole
    /// thing. A 200 MB download planned 200 MB, a 500 MB one planned 500 MB,
    /// and nobody would look for a memory defect at those sizes.
    #[test]
    fn the_planned_peak_does_not_follow_the_file_size() {
        const MB: u64 = 1024 * 1024;
        let peak = |size: u64| segmented_planned_peak_bytes(size, 16, 16);

        let small = peak(200 * MB);
        let large = peak(25 * 1024 * MB);

        assert!(
            small > 0 && large > 0,
            "both sizes must actually segment, or this compares nothing: {small} and {large}"
        );
        assert!(
            large <= small.saturating_mul(2),
            "the peak follows the input: {} MB of file plans {} MB, {} MB of file plans {} MB",
            200,
            small / MB,
            25 * 1024,
            large / MB
        );
        assert!(
            large <= SEGMENTED_DOWNLOAD_TOTAL_READ_BUDGET,
            "the aggregate exceeds its own budget: {} MB",
            large / MB
        );

        // The size that used to be exactly the file: 500 MB over 16 windows is
        // 31 MB each, under the per-request cap, so the cap never saw it.
        let mid = peak(500 * MB);
        assert!(
            mid <= SEGMENTED_DOWNLOAD_TOTAL_READ_BUDGET,
            "a 500 MB download plans {} MB, which is the whole file",
            mid / MB
        );
    }

    /// The floor still holds, so the budget cannot split a download into
    /// pathologically small requests.
    ///
    /// The cost of the cap is paid in round trips, and on FTP each sub-read is
    /// a REST plus RETR on a fresh data connection. Dividing the budget by the
    /// segments must not drive the request below the size this file already
    /// refuses to go under for exactly that reason.
    #[test]
    fn the_budget_never_asks_for_less_than_the_minimum_chunk() {
        for segments in [2usize, 4, 8, 16, 64] {
            let sub = segmented_sub_read_size(segments, 4 * 1024 * 1024 * 1024);
            assert!(
                sub >= SEGMENTED_DOWNLOAD_MIN_CHUNK_SIZE,
                "{segments} segments planned a {sub}-byte request, under the floor"
            );
        }
    }

    /// Where the budget stops being a ceiling, stated instead of discovered.
    ///
    /// The floor overrules the share, so the aggregate stays inside the budget
    /// only while `segments * MIN_CHUNK_SIZE` still fits: at 128 segments the
    /// product is exactly the budget, and past that the floor wins and the peak
    /// grows with the count again. The segment count is clamped to 16 elsewhere,
    /// so the margin today is eightfold. This test exists because that clamp is
    /// in another function: it pins where the edge is, so raising the clamp past
    /// it fails here rather than silently uncapping every large download.
    #[test]
    fn the_budget_holds_only_while_the_floor_does_not_overrule_it() {
        let aggregate = |segments: usize| {
            segmented_sub_read_size(segments, 4 * 1024 * 1024 * 1024) * segments as u64
        };

        assert_eq!(
            aggregate(128),
            SEGMENTED_DOWNLOAD_TOTAL_READ_BUDGET,
            "128 segments is the last count the budget still bounds"
        );
        assert!(
            aggregate(129) > SEGMENTED_DOWNLOAD_TOTAL_READ_BUDGET,
            "past the edge the floor is supposed to win; if it does not, the \
             arithmetic this note describes has changed"
        );

        // The count the code actually reaches, held a declared distance from
        // that edge rather than merely inside it.
        //
        // This assertion is a tripwire, and it is deliberately strung at the
        // current value, so it fires at the first movement. That means it
        // fires LONG BEFORE anything breaks: the edge is 128 segments, and a
        // clamp of 24 would still plan well inside the budget while failing
        // here. So the message has to say that it is the declared margin that
        // was crossed and not the budget, and print both numbers, or it sends
        // whoever raised the clamp for a good reason looking for a fault that
        // is not there.
        //
        // The margin is stated against the edge and not against the budget on
        // purpose. Both are eight times the same arithmetic today, but raising
        // the budget alone would widen the permitted clamp by itself, with
        // nobody having decided to; written this way the widening at least
        // reads as a change to how far from the edge we insist on staying.
        const EDGE_SEGMENTS: u64 =
            SEGMENTED_DOWNLOAD_TOTAL_READ_BUDGET / SEGMENTED_DOWNLOAD_MIN_CHUNK_SIZE;
        const DECLARED_MARGIN: u64 = 8;
        let clamped =
            plan_segment_count(4 * 1024 * 1024 * 1024, 64, 16, SegmentCutoff::Default, 0) as u64;
        assert!(
            clamped * DECLARED_MARGIN <= EDGE_SEGMENTS,
            "the segment count is no longer {DECLARED_MARGIN} times clear of the edge: \
             {clamped} segments against an edge of {EDGE_SEGMENTS}. This is the declared \
             margin, NOT the budget: a peak of {} bytes is still inside the {} byte budget, \
             and nothing is broken. Either restore the margin or decide, in writing, that \
             a smaller one is the one being defended.",
            clamped * SEGMENTED_DOWNLOAD_MIN_CHUNK_SIZE,
            SEGMENTED_DOWNLOAD_TOTAL_READ_BUDGET
        );
    }

    use super::*;
    use crate::transfer_dag::SessionLeaseKind;

    #[test]
    fn effective_segments_below_file_floor_returns_zero() {
        // 4 MiB file with 4 segments requested: below the 8 MiB floor,
        // segmented path must be skipped.
        let n = plan_segment_count(4 * 1024 * 1024, 4, 16, SegmentCutoff::Default, 0);
        assert_eq!(n, 0);
    }

    #[test]
    fn effective_segments_single_request_returns_zero() {
        // Even a large file with `segments == 1` is just single-stream.
        let n = plan_segment_count(64 * 1024 * 1024, 1, 16, SegmentCutoff::Default, 0);
        assert_eq!(n, 0);
    }

    #[test]
    fn effective_segments_full_file_above_floor_returns_request() {
        // 64 MiB / 4 = 16 MiB per chunk, well above the 1 MiB
        // anti-fragmentation floor.
        let n = plan_segment_count(64 * 1024 * 1024, 4, 16, SegmentCutoff::Default, 0);
        assert_eq!(n, 4);
    }

    #[test]
    fn effective_segments_caps_to_max_16() {
        // The executor itself clamps to 16 inside `effective_segments`
        // (`download_segments` is also clamped at resolve time, but the
        // helper must stay defensive).
        let n = plan_segment_count(1024 * 1024 * 1024, 64, 16, SegmentCutoff::Default, 0);
        assert_eq!(n, 16);
    }

    #[test]
    fn effective_segments_anti_fragmentation_drops_count() {
        // 9 MiB / 16 segments would mean ~576 KiB per chunk, below the
        // 1 MiB minimum. The helper must reduce the count so each chunk
        // is at least 1 MiB.
        let n = plan_segment_count(9 * 1024 * 1024, 16, 16, SegmentCutoff::Default, 0);
        // 9 MiB / 1 MiB = 9 → cap at 9.
        assert_eq!(n, 9);
    }

    #[test]
    fn sftp_preset_segment_request_is_not_clamped_to_file_lease_cap() {
        let settings = ResolvedTransferSettings {
            requested_max_concurrent: 4,
            max_concurrent: 4,
            retry_count: 3,
            timeout_seconds: 30,
            download_segments: crate::transfer_settings::ResolvedDownloadSegments::explicit(1),
            sftp_download_preset: Some(
                crate::sftp_download_tuning::SftpDownloadPreset::MaximumTested,
            ),
        };

        assert_eq!(
            segmented_runtime_request(ProviderType::Sftp, &settings, 4),
            (12, 12)
        );
        assert_eq!(
            segmented_runtime_request(ProviderType::S3, &settings, 4),
            (1, 4)
        );
    }

    #[test]
    fn locked_provider_model_uses_single_legacy_lease() {
        let model = ProviderExecutorSessionModel::locked(Some(ProviderType::Sftp));
        let pool = model.session_pool("provider-test");

        assert_eq!(pool.capacity().kind, SessionLeaseKind::LegacySingle);
        assert_eq!(pool.capacity().max_leases, 1);
    }

    #[test]
    fn http_clone_provider_model_clamps_to_resolved_capacity() {
        let model = ProviderExecutorSessionModel::HttpClonePool {
            provider_type: ProviderType::S3,
            max_leases: 4,
        };
        let pool = model.session_pool("provider-test");

        assert_eq!(pool.capacity().kind, SessionLeaseKind::HttpClone);
        assert_eq!(pool.capacity().max_leases, 4);
    }

    #[test]
    fn sftp_connection_model_uses_sftp_lease_kind_not_http() {
        let model = ProviderExecutorSessionModel::SftpConnectionPool {
            provider_type: ProviderType::Sftp,
            max_leases: 4,
        };
        let pool = model.session_pool("provider-test");

        assert!(model.is_clone_pool());
        assert_eq!(pool.capacity().kind, SessionLeaseKind::Sftp);
        assert_eq!(pool.capacity().max_leases, 4);
    }

    #[test]
    fn ftp_connection_model_uses_ftp_lease_kind_not_http() {
        // PD-FTP-1 (CLI multi-file admission): the FTP mirror of the SFTP
        // pool must count as a clone pool so the shared CLI batch path
        // (`run_shared_provider_{download,upload}_batch` `is_pool_backed`
        // gate) admits FTP instead of dropping it to the legacy re-dial
        // fallback, and its leases must be labelled `Ftp`, never `HttpClone`.
        let model = ProviderExecutorSessionModel::FtpConnectionPool {
            provider_type: ProviderType::Ftp,
            max_leases: 4,
        };
        let pool = model.session_pool("provider-test");

        assert!(model.is_clone_pool());
        assert_eq!(model.max_leases(), 4);
        assert_eq!(pool.capacity().kind, SessionLeaseKind::Ftp);
        assert_eq!(pool.capacity().max_leases, 4);
    }

    #[test]
    fn locked_list_model_uses_single_legacy_lease() {
        let model = ProviderListSessionModel::locked(Some(ProviderType::WebDav));
        let pool = model.session_pool("provider-list-test");

        assert_eq!(pool.capacity().kind, SessionLeaseKind::LegacySingle);
        assert_eq!(pool.capacity().max_leases, 1);
    }

    #[test]
    fn http_clone_list_model_uses_list_lease_kind() {
        let model = ProviderListSessionModel::HttpClonePool {
            provider_type: ProviderType::S3,
            max_leases: 3,
        };
        let pool = model.session_pool("provider-list-test");

        assert_eq!(pool.capacity().kind, SessionLeaseKind::HttpList);
        assert_eq!(pool.capacity().max_leases, 3);
    }

    // ---- F3-T06: pure executor-kind resolver --------------------------------

    /// Capabilities that advertise a real parallel session pool.
    fn parallel_caps() -> TransferCapabilities {
        TransferCapabilities {
            file_parallel: Capability::Supported,
            session_pool: Capability::Supported,
            ..TransferCapabilities::default()
        }
    }

    #[test]
    fn resolve_session_model_locks_when_not_parallelizable() {
        // file_parallel Unsupported: locked regardless of the executor kind.
        let model = resolve_session_model(
            ProviderType::S3,
            &TransferCapabilities::default(),
            ProviderTransferExecutorKind::HttpClonePool,
            true,
            8,
            4,
        );
        assert!(matches!(
            model,
            ProviderExecutorSessionModel::LockedSingle { .. }
        ));
    }

    #[test]
    fn resolve_session_model_locks_when_clone_is_unavailable() {
        // The capabilities advertise a pool, but the clone probe failed.
        let model = resolve_session_model(
            ProviderType::Ftp,
            &parallel_caps(),
            ProviderTransferExecutorKind::FtpConnectionPool,
            false,
            8,
            4,
        );
        assert!(matches!(
            model,
            ProviderExecutorSessionModel::LockedSingle { .. }
        ));
    }

    #[test]
    fn resolve_session_model_clamps_http_clone_leases_to_max_concurrent() {
        let caps = TransferCapabilities {
            max_file_slots: Some(8),
            ..parallel_caps()
        };
        let model = resolve_session_model(
            ProviderType::S3,
            &caps,
            ProviderTransferExecutorKind::HttpClonePool,
            true,
            8,
            3,
        );
        match model {
            ProviderExecutorSessionModel::HttpClonePool { max_leases, .. } => {
                assert_eq!(max_leases, 3, "user max_concurrent caps the lease count");
            }
            other => panic!("expected HttpClonePool, got {other:?}"),
        }
    }

    #[test]
    fn resolve_session_model_keeps_sftp_and_ftp_kinds_distinct() {
        let caps = TransferCapabilities {
            max_file_slots: Some(4),
            ..parallel_caps()
        };
        let sftp = resolve_session_model(
            ProviderType::Sftp,
            &caps,
            ProviderTransferExecutorKind::SftpConnectionPool,
            true,
            4,
            8,
        );
        assert!(matches!(
            sftp,
            ProviderExecutorSessionModel::SftpConnectionPool { max_leases: 4, .. }
        ));
        let ftp = resolve_session_model(
            ProviderType::Ftp,
            &caps,
            ProviderTransferExecutorKind::FtpConnectionPool,
            true,
            4,
            8,
        );
        assert!(matches!(
            ftp,
            ProviderExecutorSessionModel::FtpConnectionPool { max_leases: 4, .. }
        ));
    }

    #[test]
    fn resolve_session_model_falls_back_to_advertised_sessions_without_caps_slots() {
        // max_file_slots None: the provider's advertised count is the source.
        let caps = TransferCapabilities {
            max_file_slots: None,
            ..parallel_caps()
        };
        let model = resolve_session_model(
            ProviderType::S3,
            &caps,
            ProviderTransferExecutorKind::HttpClonePool,
            true,
            6,
            16,
        );
        match model {
            ProviderExecutorSessionModel::HttpClonePool { max_leases, .. } => {
                assert_eq!(max_leases, 6, "advertised session count is the fallback");
            }
            other => panic!("expected HttpClonePool, got {other:?}"),
        }
    }

    // ---- DAG-P1-01: runtime capability composition -------------------------

    #[test]
    fn compose_runtime_caps_keeps_http_clone_ceiling_when_clone_ok() {
        let advertised = TransferCapabilities {
            file_parallel: Capability::Supported,
            session_pool: Capability::Supported,
            max_file_slots: Some(8),
            multipart_upload: Capability::Supported,
            max_chunk_slots: Some(4),
            ..TransferCapabilities::default()
        };
        let caps = compose_runtime_transfer_capabilities(
            &advertised,
            ProviderTransferExecutorKind::HttpClonePool,
            true,
        );
        assert_eq!(caps.file_parallel, Capability::Supported);
        assert_eq!(caps.session_pool, Capability::Supported);
        assert_eq!(caps.max_file_slots, Some(8));
        assert_eq!(caps.multipart_upload, Capability::Supported);
        assert_eq!(caps.max_chunk_slots, Some(4));
    }

    #[test]
    fn compose_runtime_caps_serializes_when_clone_probe_fails() {
        let advertised = TransferCapabilities {
            file_parallel: Capability::Supported,
            session_pool: Capability::Supported,
            max_file_slots: Some(8),
            multipart_upload: Capability::Supported,
            ..TransferCapabilities::default()
        };
        let caps = compose_runtime_transfer_capabilities(
            &advertised,
            ProviderTransferExecutorKind::HttpClonePool,
            false,
        );
        assert_eq!(caps.file_parallel, Capability::Unsupported);
        assert_eq!(caps.session_pool, Capability::Unsupported);
        assert_eq!(caps.max_file_slots, Some(1));
        // Multipart advertisement is independent of file-pool feasibility.
        assert_eq!(caps.multipart_upload, Capability::Supported);
    }

    #[test]
    fn compose_runtime_caps_serializes_locked_single_kind() {
        let advertised = TransferCapabilities {
            file_parallel: Capability::Supported,
            session_pool: Capability::Supported,
            max_file_slots: Some(4),
            ..TransferCapabilities::default()
        };
        let caps = compose_runtime_transfer_capabilities(
            &advertised,
            ProviderTransferExecutorKind::LockedSingle,
            true,
        );
        assert_eq!(caps.file_parallel, Capability::Unsupported);
        assert_eq!(caps.max_file_slots, Some(1));
    }

    #[test]
    fn finalize_caps_forces_serial_for_locked_session_model() {
        let advertised = TransferCapabilities {
            file_parallel: Capability::Supported,
            session_pool: Capability::Supported,
            max_file_slots: Some(8),
            ..TransferCapabilities::default()
        };
        let model = ProviderExecutorSessionModel::locked(Some(ProviderType::S3));
        let caps = finalize_capabilities_for_session_model(&advertised, &model);
        assert_eq!(caps.file_parallel, Capability::Unsupported);
        assert_eq!(caps.max_file_slots, Some(1));
    }

    #[test]
    fn s3_provider_executor_snapshot_exposes_clone_pool_ceiling() {
        use crate::providers::s3::S3Provider;
        use crate::providers::{S3Config, StorageProvider};

        let provider = S3Provider::new(S3Config {
            endpoint: Some("http://localhost:9000".to_string()),
            region: "us-east-1".to_string(),
            access_key_id: "key".to_string(),
            secret_access_key: secrecy::SecretString::from("secret".to_string()),
            session_token: None,
            role_arn: None,
            role_external_id: None,
            role_session_name: None,
            role_duration_seconds: None,
            role_mfa_serial: None,
            role_mfa_token_code: None,
            bucket: "bucket".to_string(),
            prefix: None,
            path_style: true,
            storage_class: None,
            sse_mode: None,
            sse_kms_key_id: None,
            verify_cert: true,
            allow_cleartext_endpoint: false,
            skip_dir_markers: false,
            filen_desktop_bridge: false,
        })
        .expect("s3 provider");

        let advertised = provider.transfer_capabilities();
        let can_clone = provider.clone_for_transfer().is_ok();
        assert!(can_clone, "S3 clone_for_transfer must succeed offline");
        let caps = compose_runtime_transfer_capabilities(
            &advertised,
            provider.transfer_executor_kind(),
            can_clone,
        );
        assert_eq!(caps.file_parallel, Capability::Supported);
        assert_eq!(caps.session_pool, Capability::Supported);
        assert_eq!(caps.max_file_slots, Some(8));
        assert!(caps.max_file_slots.unwrap() > 1);

        let model = resolve_session_model(
            ProviderType::S3,
            &caps,
            provider.transfer_executor_kind(),
            can_clone,
            provider.transfer_executor_max_sessions(),
            4,
        );
        assert!(model.is_clone_pool());
        assert_eq!(model.max_leases(), 4);
    }

    /// The GUI sends `undefined` for "Auto" streams: the runtime resolver fills
    /// the provider's measured default from the live provider (S3: 4), and an
    /// explicit value is kept as is.
    #[tokio::test]
    async fn runtime_resolver_fills_the_measured_stream_default_for_auto() {
        use crate::providers::s3::S3Provider;
        use crate::providers::S3Config;
        let make = || {
            Box::new(
                S3Provider::new(S3Config {
                    endpoint: Some("http://localhost:9000".to_string()),
                    region: "us-east-1".to_string(),
                    access_key_id: "key".to_string(),
                    secret_access_key: secrecy::SecretString::from("secret".to_string()),
                    session_token: None,
                    role_arn: None,
                    role_external_id: None,
                    role_session_name: None,
                    role_duration_seconds: None,
                    role_mfa_serial: None,
                    role_mfa_token_code: None,
                    bucket: "bucket".to_string(),
                    prefix: None,
                    path_style: true,
                    storage_class: None,
                    sse_mode: None,
                    sse_kms_key_id: None,
                    verify_cert: true,
                    allow_cleartext_endpoint: false,
                    skip_dir_markers: false,
                    filen_desktop_bridge: false,
                })
                .expect("s3 provider"),
            ) as Box<dyn StorageProvider>
        };
        let holder = Arc::new(Mutex::new(Some(make())));
        let (auto, _, _) =
            resolve_provider_transfer_runtime(&holder, TransferSettingsInput::default()).await;
        assert_eq!(
            auto.download_segments.count(),
            4,
            "Auto on S3 is the measured 4 streams"
        );
        let (explicit, _, _) = resolve_provider_transfer_runtime(
            &holder,
            TransferSettingsInput {
                download_segments: crate::transfer_settings::DownloadSegmentsRequest::Explicit(2),
                ..TransferSettingsInput::default()
            },
        )
        .await;
        assert_eq!(
            explicit.download_segments.count(),
            2,
            "an explicit value is kept"
        );
    }

    #[test]
    fn webdav_provider_executor_snapshot_exposes_clone_pool_ceiling() {
        // Issue #591: vanilla WebDAV must resolve to HttpClonePool so GUI
        // folder downloads honour max_concurrent instead of LockedSingle.
        use crate::providers::webdav::WebDavProvider;
        use crate::providers::{StorageProvider, WebDavConfig};

        let provider = WebDavProvider::new(WebDavConfig {
            url: "https://dav.example.com/".to_string(),
            username: "user".to_string(),
            password: secrecy::SecretString::from("pass".to_string()),
            initial_path: None,
            provider_id: None,
            verify_cert: true,
            anonymous: false,
        })
        .expect("webdav provider");

        let advertised = provider.transfer_capabilities();
        let can_clone = provider.clone_for_transfer().is_ok();
        assert!(can_clone, "WebDAV clone_for_transfer must succeed offline");
        let caps = compose_runtime_transfer_capabilities(
            &advertised,
            provider.transfer_executor_kind(),
            can_clone,
        );
        assert_eq!(caps.file_parallel, Capability::Supported);
        assert_eq!(caps.session_pool, Capability::Supported);
        assert_eq!(caps.max_file_slots, Some(8));

        let model = resolve_session_model(
            ProviderType::WebDav,
            &caps,
            provider.transfer_executor_kind(),
            can_clone,
            provider.transfer_executor_max_sessions(),
            8,
        );
        assert!(model.is_clone_pool());
        assert_eq!(model.max_leases(), 8);
    }

    #[test]
    fn azure_provider_executor_snapshot_exposes_clone_pool_ceiling() {
        use crate::providers::azure::AzureProvider;
        use crate::providers::{AzureConfig, StorageProvider};

        let provider = AzureProvider::new(AzureConfig {
            account_name: "myacc".to_string(),
            access_key: secrecy::SecretString::from("dGVzdGtleQ==".to_string()),
            container: "mycontainer".to_string(),
            sas_token: None,
            endpoint: None,
        });
        let advertised = provider.transfer_capabilities();
        let can_clone = provider.clone_for_transfer().is_ok();
        let caps = compose_runtime_transfer_capabilities(
            &advertised,
            provider.transfer_executor_kind(),
            can_clone,
        );
        assert_eq!(caps.file_parallel, Capability::Supported);
        assert_eq!(caps.max_file_slots, Some(8));
        assert!(can_clone);
    }

    #[test]
    fn b2_provider_executor_snapshot_requires_connection_for_clone() {
        use crate::providers::b2::{B2Config, B2Provider};
        use crate::providers::StorageProvider;

        let provider = B2Provider::new(B2Config {
            application_key_id: "id".into(),
            application_key: secrecy::SecretString::new("k".into()),
            bucket: "b".into(),
            initial_path: None,
        });
        let advertised = provider.transfer_capabilities();
        // Disconnected B2 refuses clone; runtime composition must not claim
        // a file-parallel ceiling the executor cannot realize.
        let can_clone = provider.clone_for_transfer().is_ok();
        assert!(!can_clone);
        let caps = compose_runtime_transfer_capabilities(
            &advertised,
            provider.transfer_executor_kind(),
            can_clone,
        );
        assert_eq!(caps.file_parallel, Capability::Unsupported);
        assert_eq!(caps.max_file_slots, Some(1));
        // When connected, advertised kind still carries the true ceiling.
        assert_eq!(
            provider.transfer_executor_kind(),
            ProviderTransferExecutorKind::HttpClonePool
        );
        assert!(provider.transfer_executor_max_sessions() > 1);
    }

    #[tokio::test]
    async fn connected_b2_runtime_snapshot_and_settings_share_one_pool_ceiling() {
        use crate::providers::b2::B2Provider;

        let provider: Arc<Mutex<Option<Box<dyn StorageProvider>>>> = Arc::new(Mutex::new(Some(
            Box::new(B2Provider::connected_test_fixture()),
        )));
        let (settings, model, capabilities) = resolve_provider_transfer_runtime(
            &provider,
            TransferSettingsInput {
                max_concurrent: Some(4),
                ..TransferSettingsInput::default()
            },
        )
        .await;

        assert_eq!(settings.requested_max_concurrent, 4);
        assert_eq!(settings.max_concurrent, 4);
        assert_eq!(model.max_leases(), 4);
        assert!(model.is_clone_pool());
        assert_eq!(capabilities.file_parallel, Capability::Supported);
        assert!(capabilities.max_file_slots.unwrap_or(1) > 1);
    }

    #[test]
    fn clone_alone_does_not_activate_file_parallel_without_pool_kind() {
        // Composer gate: a successful clone_for_transfer probe is not enough
        // when the declared executor kind is LockedSingle. WebDAV now
        // advertises HttpClonePool (issue #591); this still locks providers
        // that clone for parts but keep a single-lease batch executor.
        let advertised = TransferCapabilities {
            file_parallel: Capability::Unsupported,
            session_pool: Capability::Unsupported,
            max_file_slots: Some(1),
            ..TransferCapabilities::default()
        };
        let caps = compose_runtime_transfer_capabilities(
            &advertised,
            ProviderTransferExecutorKind::LockedSingle,
            true, // clone ok for Nextcloud parts
        );
        assert_eq!(caps.file_parallel, Capability::Unsupported);
        assert_eq!(caps.max_file_slots, Some(1));
    }

    // ---- DAG-P2-07: whole-file retry attempt metering ---------------------

    /// Scripted download provider: fails the first `fail_first_n` attempts
    /// with a retryable error, optionally cancelling the run on a given call.
    #[derive(Clone)]
    struct ScriptedRanges {
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        downloads: Arc<std::sync::atomic::AtomicUsize>,
        fail: bool,
        block_metadata: Option<usize>,
        cancel_on_metadata: Option<CancellationToken>,
        metadata_calls: Arc<std::sync::atomic::AtomicUsize>,
        stall: Option<Arc<StallOnce>>,
    }

    /// A server that stops answering once, at `at`, on one connection: the
    /// read that covers `at` returns only the bytes before it, the next one
    /// (starting at `at`) times out, and every later read is served. The
    /// content is `(offset % 251)`; `reads` gets the offset of every read,
    /// `timeline` its start (on tokio's clock) and length. `size` is what
    /// `stat` reports for the object.
    struct StallOnce {
        at: u64,
        size: u64,
        fired: std::sync::atomic::AtomicBool,
        reads: std::sync::Mutex<Vec<u64>>,
        timeline: std::sync::Mutex<Vec<(tokio::time::Instant, u64)>>,
        clones: std::sync::atomic::AtomicUsize,
    }

    impl StallOnce {
        fn at(at: u64) -> Arc<Self> {
            Self::sized(at, 2 * 1024 * 1024)
        }

        /// A server that never stalls, for an object of `size` bytes.
        fn serving(size: u64) -> Arc<Self> {
            Self::sized(u64::MAX, size)
        }

        fn sized(at: u64, size: u64) -> Arc<Self> {
            Arc::new(Self {
                at,
                size,
                fired: std::sync::atomic::AtomicBool::new(false),
                reads: std::sync::Mutex::new(Vec::new()),
                timeline: std::sync::Mutex::new(Vec::new()),
                clones: std::sync::atomic::AtomicUsize::new(0),
            })
        }

        fn read(
            &self,
            offset: u64,
            length: u64,
        ) -> Result<Vec<u8>, crate::providers::ProviderError> {
            use std::sync::atomic::Ordering;
            self.reads.lock().unwrap().push(offset);
            self.timeline
                .lock()
                .unwrap()
                .push((tokio::time::Instant::now(), length));
            let mut end = offset + length;
            if !self.fired.load(Ordering::SeqCst) {
                if offset == self.at {
                    self.fired.store(true, Ordering::SeqCst);
                    return Err(crate::providers::ProviderError::Timeout);
                }
                if offset < self.at && self.at < end {
                    end = self.at;
                }
            }
            Ok((offset..end).map(|o| (o % 251) as u8).collect())
        }
    }

    struct FlakyDownloadProvider {
        calls: std::sync::atomic::AtomicUsize,
        fail_first_n: usize,
        cancel_on_call: Option<(usize, CancellationToken)>,
        reusable: bool,
        ranges: Option<ScriptedRanges>,
        cancel_on_mkdir: Option<CancellationToken>,
        upload_calls: usize,
        carried_time: Option<String>,
        stat_reading: StatReading,
        moved_source_expected: bool,
        native_refusal: bool,
        upload_script: Option<UploadScript>,
        /// The error of a failed download, in place of a retryable timeout.
        failure: Option<fn() -> crate::providers::ProviderError>,
        /// The error `clone_for_transfer` refuses with, when set.
        clone_refusal: Option<fn() -> crate::providers::ProviderError>,
        /// How many clones succeed before `clone_refusal` applies.
        clones_before_refusal: usize,
        clone_calls: std::sync::atomic::AtomicUsize,
    }

    /// A writer that prepares its own lazy session before committing. Its
    /// generic connect method must never replace that provider-owned path.
    #[derive(Default)]
    struct UploadScript {
        disconnected: bool,
        prepare_calls: usize,
        committed: usize,
        response_error: Option<crate::providers::ProviderError>,
        stall_after_commit: bool,
        cancel_during_prepare: Option<CancellationToken>,
        cancel_after_commit: Option<CancellationToken>,
        managed: bool,
        /// The finish mark of the provider, left up by the upload before.
        finish_in_flight: bool,
        /// Whether what this upload commits is its finish, which raises it.
        ends_with_a_finish: bool,
    }

    /// What the fake's `stat` does when it has no scripted ranges.
    #[derive(Clone, Default)]
    enum StatReading {
        #[default]
        Unscripted,
        Stalls,
        Answers(u64, Option<String>),
    }

    impl FlakyDownloadProvider {
        fn fail_first(n: usize) -> Self {
            Self {
                calls: std::sync::atomic::AtomicUsize::new(0),
                fail_first_n: n,
                cancel_on_call: None,
                reusable: false,
                ranges: None,
                cancel_on_mkdir: None,
                upload_calls: 0,
                carried_time: None,
                stat_reading: StatReading::default(),
                moved_source_expected: false,
                native_refusal: false,
                upload_script: None,
                failure: None,
                clone_refusal: None,
                clones_before_refusal: 0,
                clone_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn cancel_on(mut self, call: usize, token: CancellationToken) -> Self {
            self.cancel_on_call = Some((call, token));
            self
        }

        /// Opt this mock into warm-worker reuse (PD-FTP-2), like `FtpProvider`.
        fn reusable(mut self) -> Self {
            self.reusable = true;
            self
        }
    }

    #[async_trait]
    impl StorageProvider for FlakyDownloadProvider {
        fn clone_for_transfer(
            &self,
        ) -> Result<Box<dyn StorageProvider>, crate::providers::ProviderError> {
            let call = self
                .clone_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some(refusal) = self
                .clone_refusal
                .filter(|_| call >= self.clones_before_refusal)
            {
                return Err(refusal());
            }
            if self.ranges.is_none() {
                return Err(crate::providers::ProviderError::NotSupported(
                    "clone".to_string(),
                ));
            }
            let mut worker = Self::fail_first(0);
            worker.ranges = self.ranges.clone();
            if let Some(stall) = self.ranges.as_ref().and_then(|r| r.stall.as_ref()) {
                stall
                    .clones
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(Box::new(worker))
        }
        fn take_download_time(&mut self, source_refused: bool) -> Option<String> {
            self.carried_time.take().filter(|_| source_refused)
        }
        fn expect_moved_source(&mut self) {
            self.moved_source_expected = true;
        }
        fn download_was_refused(&self) -> bool {
            self.native_refusal
        }
        fn transfer_executor_kind(&self) -> ProviderTransferExecutorKind {
            if self.ranges.is_some() {
                ProviderTransferExecutorKind::HttpClonePool
            } else {
                ProviderTransferExecutorKind::LockedSingle
            }
        }
        fn transfer_capabilities(&self) -> TransferCapabilities {
            TransferCapabilities {
                strict_concurrent_range_download: if self.ranges.is_some() {
                    Capability::Supported
                } else {
                    Capability::Unsupported
                },
                ..TransferCapabilities::default()
            }
        }

        async fn read_range(
            &mut self,
            _path: &str,
            offset: u64,
            length: u64,
        ) -> Result<Vec<u8>, crate::providers::ProviderError> {
            let ranges = self.ranges.as_ref().expect("scripted range provider");
            ranges.started.notify_one();
            if let Some(stall) = &ranges.stall {
                return stall.read(offset, length);
            }
            if ranges.fail {
                return Err(crate::providers::ProviderError::TransferFailed(format!(
                    "scripted range failure for {_path}"
                )));
            }
            if ranges.block_metadata.is_none() && ranges.cancel_on_metadata.is_none() {
                ranges.release.notified().await;
            }
            Ok(vec![0; length as usize])
        }
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn supports_transfer_worker_reuse(&self) -> bool {
            self.reusable
        }
        fn provider_type(&self) -> ProviderType {
            ProviderType::S3
        }
        fn display_name(&self) -> String {
            "flaky-download".to_string()
        }
        fn manages_upload_retries(&self) -> bool {
            self.upload_script
                .as_ref()
                .is_none_or(|script| script.managed)
        }
        async fn connect(&mut self) -> Result<(), crate::providers::ProviderError> {
            assert!(
                self.upload_script.is_none(),
                "upload preparation must stay inside the provider"
            );
            Ok(())
        }
        async fn disconnect(&mut self) -> Result<(), crate::providers::ProviderError> {
            Ok(())
        }
        fn is_connected(&self) -> bool {
            self.upload_script
                .as_ref()
                .is_none_or(|script| !script.disconnected)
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
            if let Some(ranges) = &self.ranges {
                ranges
                    .downloads
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if call <= self.fail_first_n {
                if let Some((cancel_call, token)) = &self.cancel_on_call {
                    if call == *cancel_call {
                        token.cancel();
                    }
                }
                if let Some(failure) = self.failure {
                    return Err(failure());
                }
                // "timeout" classifies as retryable via classify_sync_error.
                return Err(crate::providers::ProviderError::TransferFailed(
                    "connection timeout mid-stream".to_string(),
                ));
            }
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
            self.upload_calls += 1;
            if let Some(script) = &mut self.upload_script {
                if script.disconnected {
                    script.prepare_calls += 1;
                    if let Some(cancel) = &script.cancel_during_prepare {
                        cancel.cancel();
                        std::future::pending::<()>().await;
                    }
                    script.disconnected = false;
                }
                script.committed += 1;
                script.finish_in_flight |= script.ends_with_a_finish;
                if let Some(cancel) = &script.cancel_after_commit {
                    cancel.cancel();
                    std::future::pending::<()>().await;
                }
                if script.stall_after_commit {
                    std::future::pending::<()>().await;
                }
                if let Some(error) = script.response_error.take() {
                    return Err(error);
                }
            }
            Ok(())
        }
        fn finish_was_in_flight(&self) -> bool {
            self.upload_script
                .as_ref()
                .is_some_and(|script| script.finish_in_flight)
        }
        fn forget_finish(&mut self) {
            if let Some(script) = &mut self.upload_script {
                script.finish_in_flight = false;
            }
        }
        fn supports_upload_if_absent(&self) -> bool {
            true
        }
        /// The first `fail_first_n` create-only attempts lose their answer
        /// (retryable); every later one finds the name taken.
        async fn upload_if_absent(
            &mut self,
            _local_path: &str,
            remote_path: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), crate::providers::ProviderError> {
            self.upload_calls += 1;
            if self.upload_calls <= self.fail_first_n {
                return Err(crate::providers::ProviderError::TransferFailed(
                    "connection timeout mid-stream".to_string(),
                ));
            }
            Err(crate::providers::ProviderError::AlreadyExists(
                remote_path.to_string(),
            ))
        }
        async fn mkdir(&mut self, _path: &str) -> Result<(), crate::providers::ProviderError> {
            if let Some(cancel) = &self.cancel_on_mkdir {
                cancel.cancel();
            }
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
            path: &str,
        ) -> Result<crate::providers::RemoteEntry, crate::providers::ProviderError> {
            match self.stat_reading.clone() {
                StatReading::Unscripted => {}
                StatReading::Stalls => std::future::pending::<()>().await,
                StatReading::Answers(size, modified) => {
                    let mut entry = crate::providers::RemoteEntry::file(
                        "flaky".to_string(),
                        path.to_string(),
                        size,
                    );
                    entry.modified = modified;
                    return Ok(entry);
                }
            }
            if let Some(ranges) = &self.ranges {
                let call = ranges
                    .metadata_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    + 1;
                if call == 2 {
                    if let Some(cancel) = &ranges.cancel_on_metadata {
                        cancel.cancel();
                    }
                }
                if ranges.block_metadata == Some(call) {
                    ranges.started.notify_one();
                    ranges.release.notified().await;
                }
                return Ok(crate::providers::RemoteEntry::file(
                    "large.bin".to_string(),
                    "/large.bin".to_string(),
                    ranges.stall.as_ref().map_or(2 * 1024 * 1024, |s| s.size),
                ));
            }
            Err(crate::providers::ProviderError::NotSupported(
                "stat".to_string(),
            ))
        }
        async fn size(&mut self, _path: &str) -> Result<u64, crate::providers::ProviderError> {
            Ok(2)
        }
        async fn exists(&mut self, _path: &str) -> Result<bool, crate::providers::ProviderError> {
            Ok(true)
        }
        async fn keep_alive(&mut self) -> Result<(), crate::providers::ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, crate::providers::ProviderError> {
            Ok("flaky-download".to_string())
        }
    }

    #[tokio::test]
    async fn segmented_stop_interrupts_blocked_ranges_and_removes_temporary() {
        let state = crate::provider_commands::ProviderState::new();
        let session = state.current_cancel_token().await;
        let ranges = ScriptedRanges {
            started: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
            downloads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            fail: false,
            block_metadata: None,
            cancel_on_metadata: None,
            metadata_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            stall: None,
        };
        let mut provider = FlakyDownloadProvider::fail_first(0);
        provider.ranges = Some(ranges.clone());
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("large.bin");
        let temp = crate::providers::multi_thread::segmented_temp_path_for(&target);
        let download = run_provider_segmented_download(
            &mut provider,
            "/large.bin",
            target.to_str().unwrap(),
            2 * 1024 * 1024,
            2,
            None,
            session.child_token(),
        );
        tokio::pin!(download);
        tokio::select! {
            result = &mut download => panic!("blocked range completed before Stop: {result:?}"),
            _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("no range started"),
            _ = ranges.started.notified() => {},
        }
        assert!(temp.exists(), "the in-flight temporary exists before Stop");
        state.request_cancel().await;
        let error = tokio::time::timeout(Duration::from_secs(1), &mut download)
            .await
            .expect("Stop must interrupt a blocked read promptly")
            .unwrap_err();
        assert!(error.is_cancelled(), "{error}");
        assert!(!temp.exists(), "Stop removes the segmented temporary");
        assert!(!target.exists(), "Stop does not publish a partial target");
        assert_eq!(
            ranges.downloads.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    /// A window whose connection stops answering is read again from where it
    /// stopped, on a connection of its own, and the download completes. It
    /// used to fail whole: the timeout came back as a transfer failure, and
    /// the window had no worker left to try again with.
    #[tokio::test(start_paused = true)]
    async fn segmented_window_that_times_out_resumes_from_its_mark() {
        const MIB: u64 = 1024 * 1024;
        let stall = StallOnce::at(MIB + 1000);
        let ranges = ScriptedRanges {
            started: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
            downloads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            fail: false,
            block_metadata: None,
            cancel_on_metadata: None,
            metadata_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            stall: Some(stall.clone()),
        };
        let mut provider = FlakyDownloadProvider::fail_first(0);
        provider.ranges = Some(ranges);
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("large.bin");
        run_provider_segmented_download(
            &mut provider,
            "/large.bin",
            target.to_str().unwrap(),
            2 * MIB,
            2,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("the stalled window resumes and the download completes");

        let mut second_window: Vec<u64> = stall
            .reads
            .lock()
            .unwrap()
            .iter()
            .copied()
            .filter(|&offset| offset >= MIB)
            .collect();
        second_window.sort_unstable();
        assert_eq!(second_window, vec![MIB, MIB + 1000, MIB + 1000]);
        // Two workers for the windows, one more for the retry.
        assert_eq!(stall.clones.load(std::sync::atomic::Ordering::SeqCst), 3);
        let file = std::fs::read(&target).unwrap();
        assert_eq!(file.len() as u64, 2 * MIB);
        for (o, byte) in file.iter().enumerate() {
            assert_eq!(*byte, ((o as u64) % 251) as u8, "byte mismatch at {o}");
        }
    }

    /// `read_in_order` (the reader `hashsum` uses instead of a temporary file)
    /// hands every byte over once and in its order, and a window whose read
    /// times out is read again from where it stopped, on a fresh worker.
    #[tokio::test(start_paused = true)]
    async fn an_in_order_read_resumes_a_stalled_window_and_keeps_the_order() {
        const MIB: u64 = 1024 * 1024;
        let stall = StallOnce::at(MIB + 1000);
        let ranges = ScriptedRanges {
            started: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
            downloads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            fail: false,
            block_metadata: None,
            cancel_on_metadata: None,
            metadata_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            stall: Some(stall.clone()),
        };
        let mut primary = FlakyDownloadProvider::fail_first(0);
        primary.ranges = Some(ranges);
        let workers = vec![
            primary.clone_for_transfer().unwrap(),
            primary.clone_for_transfer().unwrap(),
        ];
        let mut seen = Vec::new();
        let (read, workers) = crate::providers::multi_thread::read_in_order(
            workers,
            "/large.bin",
            3 * MIB,
            None,
            MIB,
            &CancellationToken::new(),
            |bytes| seen.extend_from_slice(bytes),
        )
        .await;
        read.expect("the stalled window is read again and the read completes");

        assert_eq!(workers.len(), 2, "every worker comes back");
        assert_eq!(seen.len() as u64, 3 * MIB);
        for (o, byte) in seen.iter().enumerate() {
            assert_eq!(*byte, ((o as u64) % 251) as u8, "byte mismatch at {o}");
        }
        let mut second_window: Vec<u64> = stall
            .reads
            .lock()
            .unwrap()
            .iter()
            .copied()
            .filter(|offset| (MIB..2 * MIB).contains(offset))
            .collect();
        second_window.sort_unstable();
        assert_eq!(second_window, vec![MIB, MIB + 1000, MIB + 1000]);
        // Two workers for the windows, one more for the retry.
        assert_eq!(stall.clones.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    /// A segmented download under a speed limit never reads ahead of it: by
    /// any moment, the reads made add up to no more than the limiter's bucket
    /// had granted (one second of the cap to start, then the cap), and every
    /// byte is charged once. It used to charge nothing, so a download large
    /// enough to be segmented (GUI, sync, cross-profile) ignored the limit.
    #[tokio::test(start_paused = true)]
    async fn segmented_download_reads_no_faster_than_the_speed_limit() {
        use crate::transfer_dag::governor::{
            GlobalTransferGovernor, GovernorConfig, TransferDirection,
        };
        const MIB: u64 = 1024 * 1024;
        let size = 12 * MIB;
        let cap = 2 * MIB;
        let stall = StallOnce::serving(size);
        let ranges = ScriptedRanges {
            started: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
            downloads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            fail: false,
            block_metadata: None,
            cancel_on_metadata: None,
            metadata_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            stall: Some(stall.clone()),
        };
        let mut provider = FlakyDownloadProvider::fail_first(0);
        provider.ranges = Some(ranges);
        let governor = GlobalTransferGovernor::new(GovernorConfig {
            buffer_bytes: 0,
            bandwidth_bps: 0,
            endpoint_slots: 4,
            disk_device_slots: 4,
        });
        governor.set_transfer_limits(0, cap);
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("large.bin");
        let started = tokio::time::Instant::now();
        run_provider_segmented_download_with(
            governor.clone(),
            &mut provider,
            "/large.bin",
            target.to_str().unwrap(),
            size,
            4,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("a capped segmented download completes");

        let mut timeline = stall.timeline.lock().unwrap().clone();
        timeline.sort_by_key(|(at, _)| *at);
        let mut read = 0u64;
        for (at, length) in &timeline {
            read += length;
            let allowed = cap as f64 * (*at - started).as_secs_f64() + cap as f64;
            assert!(
                read as f64 <= allowed + 1024.0,
                "{read} bytes read by {:?}, the limit allows {allowed:.0}",
                *at - started
            );
        }
        assert_eq!(read, size);
        assert_eq!(
            governor
                .directional_bandwidth(TransferDirection::Download)
                .granted_bytes(),
            size
        );
        let file = std::fs::read(&target).unwrap();
        assert_eq!(file.len() as u64, size);
        for (o, byte) in file.iter().enumerate() {
            assert_eq!(*byte, ((o as u64) % 251) as u8, "byte mismatch at {o}");
        }
    }

    /// The in-order reader (`hashsum`, `dedupe`) holds the speed limit the
    /// same way: no read runs ahead of what the bucket had granted, and every
    /// byte is charged once. It charged each read after it came, so the first
    /// read of every worker went through unpaced.
    #[tokio::test(start_paused = true)]
    async fn an_in_order_read_reads_no_faster_than_the_speed_limit() {
        use crate::transfer_dag::governor::{
            GlobalTransferGovernor, GovernorConfig, TransferDirection,
        };
        const MIB: u64 = 1024 * 1024;
        let size = 12 * MIB;
        let cap = 2 * MIB;
        let stall = StallOnce::serving(size);
        let ranges = ScriptedRanges {
            started: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
            downloads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            fail: false,
            block_metadata: None,
            cancel_on_metadata: None,
            metadata_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            stall: Some(stall.clone()),
        };
        let mut primary = FlakyDownloadProvider::fail_first(0);
        primary.ranges = Some(ranges);
        let workers = (0..4)
            .map(|_| primary.clone_for_transfer().unwrap())
            .collect();
        let governor = GlobalTransferGovernor::new(GovernorConfig {
            buffer_bytes: 0,
            bandwidth_bps: 0,
            endpoint_slots: 4,
            disk_device_slots: 4,
        });
        governor.set_transfer_limits(0, cap);
        let started = tokio::time::Instant::now();
        let mut seen = 0u64;
        let (read, _workers) = crate::providers::multi_thread::read_in_order_with(
            &governor,
            workers,
            "/large.bin",
            size,
            None,
            3 * MIB,
            &CancellationToken::new(),
            |bytes| seen += bytes.len() as u64,
        )
        .await;
        read.expect("a capped in-order read completes");

        let mut timeline = stall.timeline.lock().unwrap().clone();
        timeline.sort_by_key(|(at, _)| *at);
        let mut sent = 0u64;
        for (at, length) in &timeline {
            sent += length;
            let allowed = cap as f64 * (*at - started).as_secs_f64() + cap as f64;
            assert!(
                sent as f64 <= allowed + 1024.0,
                "{sent} bytes read by {:?}, the limit allows {allowed:.0}",
                *at - started
            );
        }
        assert_eq!(sent, size);
        assert_eq!(seen, size);
        assert_eq!(
            governor
                .directional_bandwidth(TransferDirection::Download)
                .granted_bytes(),
            size
        );
    }

    #[tokio::test]
    async fn segmented_stop_interrupts_metadata_before_and_after_ranges() {
        for metadata_call in [1, 2] {
            let session = CancellationToken::new();
            let ranges = ScriptedRanges {
                started: Arc::new(tokio::sync::Notify::new()),
                release: Arc::new(tokio::sync::Notify::new()),
                downloads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                fail: false,
                block_metadata: Some(metadata_call),
                cancel_on_metadata: None,
                metadata_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                stall: None,
            };
            let mut provider = FlakyDownloadProvider::fail_first(0);
            provider.ranges = Some(ranges.clone());
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("large.bin");
            std::fs::write(&target, b"original target").unwrap();
            let temp = crate::providers::multi_thread::segmented_temp_path_for(&target);
            let download = run_provider_segmented_download(
                &mut provider,
                "/large.bin",
                target.to_str().unwrap(),
                2 * 1024 * 1024,
                2,
                None,
                session.child_token(),
            );
            tokio::pin!(download);
            // Range-start notifications are also sent during the post-range case.
            // Poll until the selected metadata request has entered its block.
            loop {
                tokio::select! {
                    result = &mut download => panic!("metadata phase {metadata_call} completed before Stop: {result:?}"),
                    _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("metadata phase did not start"),
                    _ = ranges.started.notified() => {},
                }
                if ranges
                    .metadata_calls
                    .load(std::sync::atomic::Ordering::SeqCst)
                    >= metadata_call
                {
                    break;
                }
            }
            session.cancel();
            let error = tokio::time::timeout(Duration::from_secs(1), &mut download)
                .await
                .expect("Stop must interrupt blocked metadata promptly")
                .unwrap_err();
            assert!(error.is_cancelled(), "{error}");
            assert!(
                !temp.exists(),
                "metadata cancellation removes the temporary"
            );
            assert_eq!(std::fs::read(&target).unwrap(), b"original target");
        }
    }

    #[tokio::test]
    async fn segmented_stop_at_metadata_completion_does_not_publish() {
        let session = CancellationToken::new();
        let ranges = ScriptedRanges {
            started: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
            downloads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            fail: false,
            block_metadata: None,
            cancel_on_metadata: Some(session.clone()),
            metadata_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            stall: None,
        };
        let mut provider = FlakyDownloadProvider::fail_first(0);
        provider.ranges = Some(ranges);
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("large.bin");
        std::fs::write(&target, b"original target").unwrap();
        let error = run_provider_segmented_download(
            &mut provider,
            "/large.bin",
            target.to_str().unwrap(),
            2 * 1024 * 1024,
            2,
            None,
            session.child_token(),
        )
        .await
        .unwrap_err();
        assert!(error.is_cancelled(), "{error}");
        assert!(!crate::providers::multi_thread::segmented_temp_path_for(&target).exists());
        assert_eq!(std::fs::read(&target).unwrap(), b"original target");
    }

    #[tokio::test]
    async fn segmented_failure_does_not_cancel_the_session_or_prevent_fallback() {
        let session = CancellationToken::new();
        let ranges = ScriptedRanges {
            started: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
            downloads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            fail: true,
            block_metadata: None,
            cancel_on_metadata: None,
            metadata_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            stall: None,
        };
        let mut provider = FlakyDownloadProvider::fail_first(0);
        provider.ranges = Some(ranges.clone());
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("large.bin");
        let error = run_provider_segmented_download(
            &mut provider,
            "/cancelled.bin",
            target.to_str().unwrap(),
            2 * 1024 * 1024,
            2,
            None,
            session.child_token(),
        )
        .await
        .unwrap_err();
        assert!(
            !session.is_cancelled(),
            "internal range fail-fast must stay operation-local"
        );
        assert!(!error.is_cancelled(), "{error}");
        assert!(error.to_string().contains("cancelled.bin"));
        assert!(!crate::providers::multi_thread::segmented_temp_path_for(&target).exists());
        provider
            .download("/cancelled.bin", target.to_str().unwrap(), None)
            .await
            .unwrap();
        assert_eq!(
            ranges.downloads.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(std::fs::read(target).unwrap(), b"ok");
    }

    #[tokio::test]
    async fn cross_profile_stop_during_destination_setup_prevents_upload() {
        let session = CancellationToken::new();
        let mut source = FlakyDownloadProvider::fail_first(0);
        let mut dest = FlakyDownloadProvider::fail_first(0);
        dest.cancel_on_mkdir = Some(session.clone());
        let options = crate::cross_profile_transfer::CrossProfileCopyOptions {
            cancel_token: session,
            ..Default::default()
        };
        let error = crate::cross_profile_transfer::copy_one_file_with_options(
            &mut source,
            &mut dest,
            "/source.bin",
            "/parent/target.bin",
            None,
            options,
        )
        .await
        .unwrap_err();
        assert!(
            crate::transfer_dag::error::message_names_a_cancellation(&error.to_string()),
            "{error}"
        );
        assert_eq!(
            source.calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the source was already staged before Stop"
        );
        assert_eq!(
            dest.upload_calls, 0,
            "Stop during destination setup prevents the upload from starting"
        );
    }

    #[tokio::test]
    async fn warm_worker_pool_retires_a_worker_after_its_file_quota() {
        // A reusable worker comes back from the pool until it has served
        // WARM_WORKER_MAX_FILES files, then it is dropped and the next file
        // dials afresh: no session lives long enough to accumulate the state a
        // single transfer never sees.
        let pool = WarmWorkerPool::default();
        let worker: Box<dyn StorageProvider> =
            Box::new(FlakyDownloadProvider::fail_first(0).reusable());
        pool.park(WarmWorker::fresh(worker), &TransferOutcome::Success)
            .await;
        for served in 1..WARM_WORKER_MAX_FILES {
            let worker = pool
                .take()
                .await
                .unwrap_or_else(|| panic!("worker must still be parked after {served} files"));
            assert_eq!(worker.files_served, served);
            pool.park(worker, &TransferOutcome::Success).await;
        }
        assert!(
            pool.take().await.is_none(),
            "a worker that served its quota is retired, not parked"
        );
    }

    #[tokio::test]
    async fn warm_worker_pool_recycles_only_opted_in_successful_workers() {
        // PD-FTP-2: the reuse pool must recycle a warm worker ONLY when the
        // provider opted in AND the transfer succeeded. Every other case drops
        // the worker (connection closed on `Box` drop), which is what keeps
        // SFTP / HTTP-clone transports on their exact per-file re-dial path.
        let pool = WarmWorkerPool::default();
        assert!(pool.take().await.is_none(), "an empty pool yields nothing");

        // Opted-in worker after a success: recycled.
        let worker: Box<dyn StorageProvider> =
            Box::new(FlakyDownloadProvider::fail_first(0).reusable());
        pool.park(WarmWorker::fresh(worker), &TransferOutcome::Success)
            .await;
        assert!(
            pool.take().await.is_some(),
            "opted-in worker after success is recycled"
        );
        assert!(pool.take().await.is_none(), "only one worker was parked");

        // Opted-in worker after a failure: dropped, never recycled.
        let worker: Box<dyn StorageProvider> =
            Box::new(FlakyDownloadProvider::fail_first(0).reusable());
        let failure = TransferOutcome::Failed(TransferFailure::new(
            crate::transfer_domain::TransferFailureKind::Unknown,
            "boom",
            false,
        ));
        pool.park(WarmWorker::fresh(worker), &failure).await;
        assert!(
            pool.take().await.is_none(),
            "a failed transfer never recycles its connection"
        );

        // Non-opted-in worker after a success: dropped (SFTP/HTTP unchanged).
        let worker: Box<dyn StorageProvider> = Box::new(FlakyDownloadProvider::fail_first(0));
        pool.park(WarmWorker::fresh(worker), &TransferOutcome::Success)
            .await;
        assert!(
            pool.take().await.is_none(),
            "a provider that did not opt in is never recycled"
        );
    }

    #[tokio::test]
    async fn rejected_upload_name_is_validated_once_without_transfer_attempts() {
        let scripted = crate::transfer_bulk::tests::ScriptedBulk {
            kind: Some(ProviderType::Proton),
            ..Default::default()
        };
        let kind_queries = scripted.kind_queries.clone();
        let singles = scripted.singles.clone();
        let executor = ProviderUploadExecutor::new(
            Arc::new(crate::transfer_event_sink::NoopTransferSink),
            Arc::new(Mutex::new(Some(
                Box::new(scripted) as Box<dyn StorageProvider>
            ))),
            ResolvedTransferSettings {
                requested_max_concurrent: 1,
                max_concurrent: 1,
                retry_count: 3,
                timeout_seconds: 30,
                download_segments: crate::transfer_settings::ResolvedDownloadSegments::explicit(1),
                sftp_download_preset: None,
            },
            None,
            CancellationToken::new(),
            ProviderExecutorSessionModel::locked(Some(ProviderType::Proton)),
            TransferCapabilities::default(),
        );
        let dir = tempfile::tempdir().unwrap();
        let mut entry = retry_entry(dir.path());
        entry.remote_path = "/my-files/bad\0name.txt".into();
        let outcome = executor.execute(entry).await;
        assert_eq!(
            kind_queries.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the provider kind is queried once for name validation, outside retries"
        );
        let TransferOutcome::Failed(failure) = outcome else {
            panic!("invalid name must fail: {outcome:?}");
        };
        assert_eq!(
            failure.kind,
            crate::transfer_domain::TransferFailureKind::InvalidPath
        );
        assert!(!failure.retryable);
        assert!(failure.message.contains("U+0000"), "{failure:?}");
        assert_eq!(
            executor.take_transfer_attempts("flaky"),
            None,
            "a validation rejection must not enter the transfer retry loop"
        );
        assert!(singles.lock().unwrap().is_empty());
    }

    /// The reading before the stream can already be old when the stream starts,
    /// so what carried the bytes has the last word, and only after a refusal.
    #[tokio::test]
    async fn the_time_of_what_carried_the_bytes_replaces_the_one_read_before() {
        const LISTED: &str = "2000-01-01T00:00:00Z";
        const CARRIED: &str = "2026-10-21T07:28:00Z";
        for (refused, modified) in [(true, CARRIED), (false, LISTED)] {
            let mut provider = FlakyDownloadProvider::fail_first(0);
            provider.carried_time = Some(CARRIED.to_string());
            let executor = retry_download_executor(
                FlakyDownloadProvider::fail_first(0),
                0,
                CancellationToken::new(),
            );
            let dir = tempfile::tempdir().unwrap();
            let mut entry = retry_entry(dir.path());
            entry.modified = Some(LISTED.to_string());
            let mut source_refused = refused;
            executor
                .download_attempt(&mut provider, &mut entry, "id", 1, &mut source_refused)
                .await
                .unwrap();
            assert_eq!(entry.modified.as_deref(), Some(modified), "{refused}");
        }
    }

    /// A range connection refused for an owner change after the eligibility
    /// probe keeps its type on the segmented path: the attempt fails as an
    /// owner change (which stops the remaining queued items), as the direct
    /// clone path's does, never as an ordinary text failure.
    #[tokio::test]
    async fn a_typed_clone_refusal_keeps_its_kind_on_the_segmented_path() {
        use crate::providers::ProviderError;
        // The refused clone reports the fallback notice: held for the whole
        // test, so another test's exact queue assertion never sees it.
        let _warning_queue = crate::providers::WARNING_QUEUE_TEST_LOCK.lock().await;
        let mut provider = FlakyDownloadProvider::fail_first(0);
        provider.ranges = Some(ScriptedRanges {
            started: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
            downloads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            fail: false,
            block_metadata: None,
            cancel_on_metadata: None,
            metadata_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            stall: None,
        });
        // The reading before the windows finds the planned size.
        provider.stat_reading = StatReading::Answers(64 * 1024 * 1024, None);
        // The eligibility probe clones; the windows' clones are refused.
        provider.clone_refusal = Some(|| ProviderError::TargetChanged);
        provider.clones_before_refusal = 1;
        let executor = ProviderDownloadExecutor::new(
            Arc::new(crate::transfer_event_sink::NoopTransferSink),
            Arc::new(Mutex::new(None)),
            ResolvedTransferSettings {
                requested_max_concurrent: 1,
                max_concurrent: 1,
                retry_count: 0,
                timeout_seconds: 30,
                download_segments: crate::transfer_settings::ResolvedDownloadSegments::explicit(2),
                sftp_download_preset: None,
            },
            CancellationToken::new(),
            ProviderExecutorSessionModel::HttpClonePool {
                provider_type: ProviderType::S3,
                max_leases: 4,
            },
            TransferCapabilities::default(),
        );
        let dir = tempfile::tempdir().unwrap();
        let mut entry = retry_entry(dir.path());
        entry.size = 64 * 1024 * 1024;
        match executor
            .try_segmented_download_attempt(&mut provider, &entry, None)
            .await
        {
            SegmentedAttempt::Finished(Err(failure)) => {
                assert!(
                    matches!(
                        failure,
                        DownloadAttemptFailure::Provider(ProviderError::TargetChanged)
                    ),
                    "{}",
                    failure.text()
                );
                assert_eq!(
                    failure.into_failure().kind,
                    crate::transfer_domain::TransferFailureKind::TargetChanged
                );
            }
            SegmentedAttempt::NotTaken => panic!("the segmented path was not taken"),
            SegmentedAttempt::Refused => panic!("refused by the source"),
            SegmentedAttempt::Finished(Ok(())) => panic!("finished"),
        }
        assert!(
            provider
                .clone_calls
                .load(std::sync::atomic::Ordering::SeqCst)
                >= 2
        );
    }

    /// Windows the source refuses do not end the attempt: the same call goes on
    /// with one stream, and the entry takes the time of what carried the bytes.
    #[tokio::test]
    async fn a_refusal_of_the_windows_reaches_the_stream_of_the_same_attempt() {
        const LISTED: &str = "2000-01-01T00:00:00Z";
        const CARRIED: &str = "2026-10-21T07:28:00Z";
        let mut provider = FlakyDownloadProvider::fail_first(0);
        provider.ranges = Some(ScriptedRanges {
            started: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
            downloads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            fail: false,
            block_metadata: None,
            cancel_on_metadata: None,
            metadata_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            stall: None,
        });
        provider.carried_time = Some(CARRIED.to_string());
        // Planned on the listing's size; the reading before the windows finds
        // the object is another size now.
        provider.stat_reading = StatReading::Answers(2, None);
        let executor = ProviderDownloadExecutor::new(
            Arc::new(crate::transfer_event_sink::NoopTransferSink),
            Arc::new(Mutex::new(None)),
            ResolvedTransferSettings {
                requested_max_concurrent: 1,
                max_concurrent: 1,
                retry_count: 0,
                timeout_seconds: 30,
                download_segments: crate::transfer_settings::ResolvedDownloadSegments::explicit(2),
                sftp_download_preset: None,
            },
            CancellationToken::new(),
            ProviderExecutorSessionModel::HttpClonePool {
                provider_type: ProviderType::S3,
                max_leases: 4,
            },
            TransferCapabilities::default(),
        );
        let dir = tempfile::tempdir().unwrap();
        let mut entry = retry_entry(dir.path());
        entry.size = 64 * 1024 * 1024;
        entry.modified = Some(LISTED.to_string());
        let mut source_refused = false;
        executor
            .download_attempt(&mut provider, &mut entry, "id", 0, &mut source_refused)
            .await
            .unwrap();
        assert!(source_refused);
        assert_eq!(entry.modified.as_deref(), Some(CARRIED));
        assert_eq!(std::fs::read(&entry.local_path).unwrap(), b"ok");
        assert!(provider.moved_source_expected);
    }

    /// The reading after a refusal takes what it can use and leaves the rest as
    /// listed, and a Stop does not wait for a server that does not answer.
    #[tokio::test]
    async fn a_refused_entry_is_read_again_only_for_what_the_reading_knows() {
        const LISTED: &str = "2000-01-01T00:00:00Z";
        const READ: &str = "2026-10-21T07:28:00Z";
        for (reading, size, modified) in [
            (StatReading::Answers(7, Some(READ.to_string())), 7, READ),
            (StatReading::Answers(0, None), 2, LISTED),
            (
                StatReading::Answers(7, Some("2026-09-24 19:41".to_string())),
                7,
                LISTED,
            ),
            (StatReading::Stalls, 2, LISTED),
        ] {
            let stalls = matches!(reading, StatReading::Stalls);
            let mut provider = FlakyDownloadProvider::fail_first(0);
            provider.stat_reading = reading;
            let cancel = CancellationToken::new();
            if stalls {
                cancel.cancel();
            }
            let executor = retry_download_executor(FlakyDownloadProvider::fail_first(0), 0, cancel);
            let dir = tempfile::tempdir().unwrap();
            let mut entry = retry_entry(dir.path());
            entry.modified = Some(LISTED.to_string());
            tokio::time::timeout(
                Duration::from_secs(5),
                executor.read_entry_again(&mut provider, &mut entry),
            )
            .await
            .expect("a Stop does not wait for the reading");
            assert_eq!(entry.size, size);
            assert_eq!(entry.modified.as_deref(), Some(modified));
        }
    }

    fn retry_download_executor(
        provider: FlakyDownloadProvider,
        retry_count: u32,
        cancel_token: CancellationToken,
    ) -> ProviderDownloadExecutor {
        ProviderDownloadExecutor::new(
            Arc::new(crate::transfer_event_sink::NoopTransferSink),
            Arc::new(Mutex::new(Some(
                Box::new(provider) as Box<dyn StorageProvider>
            ))),
            ResolvedTransferSettings {
                requested_max_concurrent: 1,
                max_concurrent: 1,
                retry_count,
                timeout_seconds: 30,
                download_segments: crate::transfer_settings::ResolvedDownloadSegments::explicit(1),
                sftp_download_preset: None,
            },
            cancel_token,
            ProviderExecutorSessionModel::locked(Some(ProviderType::S3)),
            TransferCapabilities::default(),
        )
    }

    fn retry_entry(dir: &std::path::Path) -> TransferEntry {
        TransferEntry {
            id: "flaky".to_string(),
            display_name: "flaky".to_string(),
            remote_path: "/remote/flaky".to_string(),
            local_path: dir.join("out.bin").to_string_lossy().to_string(),
            size: 2,
            modified: None,
        }
    }

    /// D12: a worker the provider refuses to clone for an owner change keeps
    /// that type through `clone_worker`: the file fails as an owner change
    /// (which stops the whole job), never as an ordinary text failure.
    #[tokio::test]
    async fn a_typed_clone_refusal_keeps_its_kind() {
        use crate::providers::ProviderError;
        let mut provider = FlakyDownloadProvider::fail_first(0);
        provider.clone_refusal = Some(|| ProviderError::TargetChanged);
        let executor = ProviderDownloadExecutor::new(
            Arc::new(crate::transfer_event_sink::NoopTransferSink),
            Arc::new(Mutex::new(Some(
                Box::new(provider) as Box<dyn StorageProvider>
            ))),
            ResolvedTransferSettings {
                requested_max_concurrent: 1,
                max_concurrent: 1,
                retry_count: 2,
                timeout_seconds: 30,
                download_segments: crate::transfer_settings::ResolvedDownloadSegments::explicit(1),
                sftp_download_preset: None,
            },
            CancellationToken::new(),
            ProviderExecutorSessionModel::HttpClonePool {
                provider_type: ProviderType::S3,
                max_leases: 2,
            },
            TransferCapabilities::default(),
        );
        let dir = tempfile::tempdir().unwrap();
        let lease = executor
            .session_pool(1)
            .acquire()
            .await
            .expect("a pool lease");
        match executor
            .execute_with_session(retry_entry(dir.path()), lease)
            .await
        {
            TransferOutcome::Failed(failure) => assert_eq!(
                failure.kind,
                crate::transfer_domain::TransferFailureKind::TargetChanged
            ),
            other => panic!("{other:?}"),
        }
    }

    /// D13: a typed permanent failure is never retried, whatever its detail
    /// says: one provider call for an owner change and for a not-found whose
    /// text mentions a timeout; a retryable failure still gets its retries.
    #[tokio::test]
    async fn a_typed_permanent_download_failure_is_not_retried() {
        use crate::providers::ProviderError;
        for (failure, attempts) in [
            (
                (|| ProviderError::TargetChanged) as fn() -> ProviderError,
                1,
            ),
            (
                || ProviderError::NotFound("lookup timeout: no such object".into()),
                1,
            ),
            (
                || ProviderError::TransferFailed("connection timeout mid-stream".into()),
                3,
            ),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let mut provider = FlakyDownloadProvider::fail_first(10);
            provider.failure = Some(failure);
            let executor = retry_download_executor(provider, 2, CancellationToken::new());
            let outcome = executor.execute(retry_entry(dir.path())).await;
            assert!(!matches!(outcome, TransferOutcome::Success), "{outcome:?}");
            assert_eq!(
                executor.take_transfer_attempts("flaky"),
                Some(attempts),
                "{:?}",
                failure()
            );
        }
    }

    /// A download that follows a comparison fails at once on a file saved since,
    /// with nothing read; one the user asked for replaces the file as always.
    #[tokio::test]
    async fn a_file_saved_after_the_comparison_is_kept_by_the_executor() {
        use crate::providers::seen_local::{expect, SeenLocal, CHANGED};
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("out.bin");
        std::fs::write(&local, b"compared").unwrap();
        let held = expect(&local, SeenLocal::now(&local));
        std::fs::write(&local, b"saved by the user").unwrap();
        let run = || {
            let provider = FlakyDownloadProvider::fail_first(0);
            retry_download_executor(provider, 2, CancellationToken::new())
        };
        let executor = run();
        match executor.execute(retry_entry(dir.path())).await {
            TransferOutcome::Failed(failure) => {
                assert_eq!(failure.message, CHANGED);
                assert!(!failure.retryable, "the same download is refused again");
            }
            other => panic!("the saved file was replaced: {other:?}"),
        }
        assert_eq!(std::fs::read(&local).unwrap(), b"saved by the user");
        drop(held);
        let outcome = run().execute(retry_entry(dir.path())).await;
        assert!(matches!(outcome, TransferOutcome::Success), "{outcome:?}");
        assert_eq!(std::fs::read(&local).unwrap(), b"ok", "asked by the user");
    }

    /// One injected failure then success: exactly one retry is metered, and
    /// the count is consumed on read so it cannot be double counted.
    #[tokio::test]
    async fn whole_file_retry_meters_one_retry_after_single_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let executor = retry_download_executor(
            FlakyDownloadProvider::fail_first(1),
            2,
            CancellationToken::new(),
        );

        let outcome = executor.execute(retry_entry(dir.path())).await;
        assert!(
            matches!(outcome, TransferOutcome::Success),
            "retry must recover: {outcome:?}"
        );
        assert_eq!(
            executor.take_transfer_attempts("flaky"),
            Some(2),
            "two attempts (first try + one retry)"
        );
        assert_eq!(
            executor.take_transfer_attempts("flaky"),
            None,
            "consumed once, never double counted"
        );
    }

    /// A refusal inside the provider is gone when the retry begins: the executor
    /// carries it, or the retry reads the moved object and keeps the listed time.
    #[tokio::test]
    async fn a_retry_after_a_refusal_inside_the_provider_takes_its_time() {
        const CARRIED: &str = "2026-10-21T07:28:00Z";
        let dir = tempfile::tempdir().expect("tempdir");
        let mut provider = FlakyDownloadProvider::fail_first(1);
        provider.native_refusal = true;
        provider.carried_time = Some(CARRIED.to_string());
        let executor = retry_download_executor(provider, 2, CancellationToken::new());
        let mut entry = retry_entry(dir.path());
        entry.modified = Some("2000-01-01T00:00:00Z".to_string());
        let local = entry.local_path.clone();
        let outcome = executor.execute(entry).await;
        assert!(matches!(outcome, TransferOutcome::Success), "{outcome:?}");
        let written =
            filetime::FileTime::from_last_modification_time(&std::fs::metadata(&local).unwrap())
                .unix_seconds();
        assert_eq!(written, crate::parse_remote_mtime(CARRIED).unwrap());
    }

    /// A create-only upload whose first attempt lost its answer may have
    /// stored the file. Never send it again or mistake that write for a skip.
    /// A name taken on the first attempt is still a skip.
    #[tokio::test]
    async fn a_create_only_upload_with_a_lost_answer_is_not_replayed_or_skipped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("in.bin");
        std::fs::write(&local, b"ok").expect("local file");
        for (lost_answers, expect_skip) in [(1, false), (0, true)] {
            let executor = ProviderUploadExecutor::new(
                Arc::new(crate::transfer_event_sink::NoopTransferSink),
                Arc::new(Mutex::new(Some(
                    Box::new(FlakyDownloadProvider::fail_first(lost_answers))
                        as Box<dyn StorageProvider>,
                ))),
                ResolvedTransferSettings {
                    requested_max_concurrent: 1,
                    max_concurrent: 1,
                    retry_count: 2,
                    timeout_seconds: 30,
                    download_segments: crate::transfer_settings::ResolvedDownloadSegments::explicit(
                        1,
                    ),
                    sftp_download_preset: None,
                },
                None,
                CancellationToken::new(),
                ProviderExecutorSessionModel::locked(Some(ProviderType::S3)),
                TransferCapabilities::default(),
            )
            .with_no_clobber(true);
            let outcome = executor
                .execute(TransferEntry {
                    id: "create-only".to_string(),
                    display_name: "in.bin".to_string(),
                    remote_path: "/remote/in.bin".to_string(),
                    local_path: local.to_string_lossy().to_string(),
                    size: 2,
                    modified: None,
                })
                .await;
            assert_eq!(executor.take_transfer_attempts("create-only"), Some(1));
            if expect_skip {
                assert!(
                    matches!(outcome, TransferOutcome::Skipped { .. }),
                    "{outcome:?}"
                );
            } else {
                assert!(matches!(outcome, TransferOutcome::Failed(_)), "{outcome:?}");
            }
        }
    }

    fn retry_upload_executor(cancel: CancellationToken) -> ProviderUploadExecutor {
        ProviderUploadExecutor::new(
            Arc::new(crate::transfer_event_sink::NoopTransferSink),
            Arc::new(Mutex::new(None)),
            ResolvedTransferSettings {
                requested_max_concurrent: 1,
                max_concurrent: 1,
                retry_count: 2,
                timeout_seconds: 1,
                download_segments: crate::transfer_settings::ResolvedDownloadSegments::explicit(1),
                sftp_download_preset: None,
            },
            None,
            cancel,
            ProviderExecutorSessionModel::locked(Some(ProviderType::S3)),
            TransferCapabilities::default(),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn upload_retry_never_replays_a_write_after_a_lost_response() {
        use crate::providers::ProviderError;
        for managed in [false, true] {
            for error in [
                ProviderError::Timeout,
                ProviderError::NetworkError("response reset".into()),
                ProviderError::ConnectionFailed("response lost after commit".into()),
                ProviderError::ConnectionLost("response lost after commit".into()),
                ProviderError::NotConnected,
                ProviderError::ServerError("HTTP 503".into()),
                ProviderError::TransferFailed("connection timeout mid-stream".into()),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let mut provider = FlakyDownloadProvider::fail_first(0);
                provider.upload_script = Some(UploadScript {
                    response_error: Some(error),
                    managed,
                    ..UploadScript::default()
                });
                let executor = retry_upload_executor(CancellationToken::new());
                let outcome = executor
                    .execute_with_provider(retry_entry(dir.path()), &mut provider)
                    .await;
                let TransferOutcome::Failed(failure) = outcome else {
                    panic!("a lost acknowledgement is an error, not a second write: {outcome:?}");
                };
                assert!(!failure.retryable, "{failure:?}");
                assert_eq!(
                    failure.to_transfer_error().retry,
                    crate::transfer_dag::RetryDirective::Never
                );
                assert!(
                    failure.message.contains("Check the destination"),
                    "{failure:?}"
                );
                assert_eq!(provider.upload_calls, 1);
                assert_eq!(provider.upload_script.as_ref().unwrap().committed, 1);
                assert_eq!(executor.take_transfer_attempts("flaky"), Some(1));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn upload_retry_timeout_after_commit_does_not_send_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut provider = FlakyDownloadProvider::fail_first(0);
        provider.upload_script = Some(UploadScript {
            stall_after_commit: true,
            ..UploadScript::default()
        });
        let executor = retry_upload_executor(CancellationToken::new());
        let outcome = executor
            .execute_with_provider(retry_entry(dir.path()), &mut provider)
            .await;
        let TransferOutcome::Failed(failure) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(!failure.retryable);
        assert_eq!(
            failure.to_transfer_error().retry,
            crate::transfer_dag::RetryDirective::Never
        );
        assert!(failure.message.contains("timed out"));
        assert_eq!(provider.upload_calls, 1);
        assert_eq!(provider.upload_script.as_ref().unwrap().committed, 1);
        assert_eq!(executor.take_transfer_attempts("flaky"), Some(1));
    }

    #[tokio::test(start_paused = true)]
    async fn upload_retry_leaves_lazy_session_preparation_inside_the_provider() {
        for managed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut provider = FlakyDownloadProvider::fail_first(0);
            provider.upload_script = Some(UploadScript {
                disconnected: true,
                managed,
                ..UploadScript::default()
            });
            let executor = retry_upload_executor(CancellationToken::new());
            // connect() panics for this scripted writer: upload() must retain
            // its own preparation, as FTP/SFTP do with cwd and host-key pins.
            let outcome = executor
                .execute_with_provider(retry_entry(dir.path()), &mut provider)
                .await;
            assert!(matches!(outcome, TransferOutcome::Success), "{outcome:?}");
            assert_eq!(provider.upload_script.as_ref().unwrap().prepare_calls, 1);
            assert_eq!(provider.upload_script.as_ref().unwrap().committed, 1);
            assert_eq!(provider.upload_calls, 1);
            assert_eq!(executor.take_transfer_attempts("flaky"), Some(1));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn upload_retry_create_only_existing_name_skips_and_lost_answer_fails_once() {
        for lost_answers in [0, 1] {
            let dir = tempfile::tempdir().unwrap();
            let mut provider = FlakyDownloadProvider::fail_first(lost_answers);
            provider.upload_script = Some(UploadScript::default());
            let executor = retry_upload_executor(CancellationToken::new()).with_no_clobber(true);
            let outcome = executor
                .execute_with_provider(retry_entry(dir.path()), &mut provider)
                .await;
            match outcome {
                TransferOutcome::Skipped { .. } if lost_answers == 0 => {}
                TransferOutcome::Failed(failure) if lost_answers == 1 => {
                    assert!(!failure.retryable);
                    assert_eq!(
                        failure.to_transfer_error().retry,
                        crate::transfer_dag::RetryDirective::Never
                    );
                }
                other => panic!("unexpected create-only outcome: {other:?}"),
            }
            assert_eq!(provider.upload_calls, 1);
            assert_eq!(executor.take_transfer_attempts("flaky"), Some(1));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn upload_retry_cancellation_never_starts_or_restarts_a_write() {
        for when in ["before", "provider-prepare", "after-commit"] {
            let dir = tempfile::tempdir().unwrap();
            let cancel = CancellationToken::new();
            let mut provider = FlakyDownloadProvider::fail_first(0);
            provider.upload_script = Some(UploadScript {
                disconnected: true,
                cancel_during_prepare: (when == "provider-prepare").then(|| cancel.clone()),
                cancel_after_commit: (when == "after-commit").then(|| cancel.clone()),
                ..UploadScript::default()
            });
            if when == "before" {
                cancel.cancel();
            }
            let executor = retry_upload_executor(cancel);
            let outcome = executor
                .execute_with_provider(retry_entry(dir.path()), &mut provider)
                .await;
            let TransferOutcome::Failed(failure) = outcome else {
                panic!("{outcome:?}");
            };
            assert_eq!(
                failure.kind,
                crate::transfer_domain::TransferFailureKind::Cancelled
            );
            assert!(!failure.retryable);
            assert_eq!(provider.upload_calls, usize::from(when != "before"));
            assert_eq!(
                provider.upload_script.as_ref().unwrap().prepare_calls,
                usize::from(when != "before")
            );
            assert_eq!(
                provider.upload_script.as_ref().unwrap().committed,
                usize::from(when == "after-commit")
            );
            assert_eq!(
                executor.take_transfer_attempts("flaky"),
                (when != "before").then_some(1)
            );
        }
    }

    /// A Stop or a timeout after the provider asked the server to end the
    /// upload: the file may be there, so it is neither cancelled nor a plain
    /// timeout. A Stop before the upload starts, or while its provider prepares
    /// the file as an overlay does, is a cancellation, whatever the upload
    /// before it left behind.
    #[tokio::test(start_paused = true)]
    async fn a_whole_upload_stopped_while_it_ends_is_unconfirmed() {
        use crate::transfer_domain::TransferFailureKind;
        for when in ["stop", "timeout", "before", "prepare"] {
            let dir = tempfile::tempdir().unwrap();
            let cancel = CancellationToken::new();
            let mut provider = FlakyDownloadProvider::fail_first(0);
            provider.upload_script = Some(UploadScript {
                cancel_after_commit: (when == "stop").then(|| cancel.clone()),
                stall_after_commit: when == "timeout",
                disconnected: when == "prepare",
                cancel_during_prepare: (when == "prepare").then(|| cancel.clone()),
                finish_in_flight: true,
                ends_with_a_finish: true,
                ..UploadScript::default()
            });
            let executor = retry_upload_executor(cancel.clone());
            let entry = retry_entry(dir.path());
            if when == "before" {
                // Straight to the attempt: the check at the start would see it.
                cancel.cancel();
                let attempt = executor
                    .upload_attempt(&mut provider, &entry, "flaky", 2)
                    .await;
                assert!(matches!(attempt, Err(UploadAttemptFailure::Cancelled)));
                assert_eq!(provider.upload_calls, 0);
                continue;
            }
            let outcome = executor.execute_with_provider(entry, &mut provider).await;
            let TransferOutcome::Failed(failure) = outcome else {
                panic!("{when}: {outcome:?}");
            };
            let expected = match when {
                "prepare" => TransferFailureKind::Cancelled,
                _ => TransferFailureKind::SessionUnconfirmed,
            };
            assert_eq!(failure.kind, expected, "{when}: {failure:?}");
            assert!(!failure.retryable, "{when}");
            assert_eq!(provider.upload_calls, 1, "{when}");
        }
    }

    /// The same through each overlay, which prepares the file and hands it to
    /// the provider inside: the mark is read there, and one an earlier upload
    /// left is taken away there before the next starts.
    #[tokio::test]
    async fn an_upload_through_an_overlay_reads_the_mark_of_its_provider() {
        use crate::transfer_domain::TransferFailureKind;
        for overlay in ["crypt", "compress"] {
            for ends_with_a_finish in [true, false] {
                let case = format!("{overlay}, asked to end: {ends_with_a_finish}");
                let dir = tempfile::tempdir().unwrap();
                let entry = retry_entry(dir.path());
                std::fs::write(&entry.local_path, b"ok").unwrap();
                let cancel = CancellationToken::new();
                let mut inner = FlakyDownloadProvider::fail_first(0);
                inner.upload_script = Some(UploadScript {
                    cancel_after_commit: Some(cancel.clone()),
                    finish_in_flight: true,
                    ends_with_a_finish,
                    ..UploadScript::default()
                });
                let inner = Box::new(inner);
                let mut provider: Box<dyn StorageProvider> = match overlay {
                    "crypt" => Box::new(crate::crypt_overlay_provider::CryptOverlayProvider::new(
                        inner,
                        crate::crypt_overlay_provider::OverlayKeys::AeroCrypt {
                            master_key: [7; 32],
                            config: crate::aerocrypt::overlay::OverlayConfig::v3_bootstrap([7; 32]),
                        },
                        "/",
                    )),
                    _ => Box::new(
                        crate::compress_overlay_provider::CompressOverlayProvider::new(inner, 3),
                    ),
                };
                assert!(provider.finish_was_in_flight(), "{case}: an earlier one");
                let outcome = retry_upload_executor(cancel)
                    .execute_with_provider(entry, provider.as_mut())
                    .await;
                let TransferOutcome::Failed(failure) = outcome else {
                    panic!("{case}: {outcome:?}");
                };
                let expected = match ends_with_a_finish {
                    true => TransferFailureKind::SessionUnconfirmed,
                    false => TransferFailureKind::Cancelled,
                };
                assert_eq!(failure.kind, expected, "{case}: {failure:?}");
                assert!(!failure.retryable, "{case}");
                assert_eq!(
                    provider.finish_was_in_flight(),
                    ends_with_a_finish,
                    "{case}"
                );
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn upload_retry_keeps_a_permanent_refusal_safely_redacted() {
        let dir = tempfile::tempdir().unwrap();
        let mut provider = FlakyDownloadProvider::fail_first(0);
        provider.upload_script = Some(UploadScript {
            response_error: Some(crate::providers::ProviderError::InvalidPath(
                "timeout is part of this filename".into(),
            )),
            ..UploadScript::default()
        });
        let executor = retry_upload_executor(CancellationToken::new());
        let outcome = executor
            .execute_with_provider(retry_entry(dir.path()), &mut provider)
            .await;
        let TransferOutcome::Failed(failure) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(!failure.retryable);
        assert_eq!(
            failure.to_transfer_error().retry,
            crate::transfer_dag::RetryDirective::Never
        );
        assert_eq!(
            failure.kind,
            crate::transfer_domain::TransferFailureKind::NotFound
        );
        assert_eq!(failure.message, "Requested file or path was not found");
        assert!(!failure.message.contains("outcome uncertain"));
        assert_eq!(provider.upload_calls, 1);
    }

    /// A clean first-try success meters one attempt => zero retries.
    #[tokio::test]
    async fn whole_file_clean_run_meters_a_single_attempt() {
        let dir = tempfile::tempdir().expect("tempdir");
        let executor = retry_download_executor(
            FlakyDownloadProvider::fail_first(0),
            2,
            CancellationToken::new(),
        );

        let outcome = executor.execute(retry_entry(dir.path())).await;
        assert!(matches!(outcome, TransferOutcome::Success));
        assert_eq!(executor.take_transfer_attempts("flaky"), Some(1));
    }

    /// Cancel landing during the second attempt: only the two attempts
    /// actually made are metered (retries == 1), never the full envelope.
    #[tokio::test]
    async fn whole_file_cancel_meters_only_attempts_actually_made() {
        let dir = tempfile::tempdir().expect("tempdir");
        let token = CancellationToken::new();
        let provider = FlakyDownloadProvider::fail_first(10).cancel_on(2, token.clone());
        let executor = retry_download_executor(provider, 5, token);

        let outcome = executor.execute(retry_entry(dir.path())).await;
        assert!(
            matches!(outcome, TransferOutcome::Failed(_)),
            "a cancelled run fails: {outcome:?}"
        );
        assert_eq!(
            executor.take_transfer_attempts("flaky"),
            Some(2),
            "cancel during attempt 2 leaves exactly two made attempts"
        );
    }
}
