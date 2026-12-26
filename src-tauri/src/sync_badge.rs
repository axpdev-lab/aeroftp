//! AeroFTP Mission Green Badge - File sync status tracking and Nautilus extension integration
//!
//! This module provides:
//! - Unix socket server for file manager extensions (Nextcloud-compatible protocol)
//! - Per-file sync state tracking with LRU eviction
//! - Shell extension installation for Nautilus/Nemo
//! - GIO emblem fallback support

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, RwLock};
use tracing::{error, info, warn};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(any(unix, windows))]
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::UnixListener;
#[cfg(any(unix, windows))]
use tokio::sync::broadcast;

/// Maximum line length for socket protocol reads (prevents memory exhaustion DoS)
#[cfg(any(unix, windows))]
const MAX_LINE_LENGTH: usize = 8192;

// ============================================================================
// Types
// ============================================================================

/// Sync badge states for individual files
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncBadgeState {
    Synced,   // OK - file is synced
    Syncing,  // SYNC - sync in progress
    Error,    // ERROR - sync error
    Ignored,  // IGNORE - excluded from sync
    Conflict, // CONFLICT - merge conflict
    New,      // NEW - new file pending upload
}

impl SyncBadgeState {
    /// Convert to Nextcloud protocol status string
    pub fn to_status_str(self) -> &'static str {
        match self {
            SyncBadgeState::Synced => "OK",
            SyncBadgeState::Syncing => "SYNC",
            SyncBadgeState::Error => "ERROR",
            SyncBadgeState::Ignored => "IGNORE",
            SyncBadgeState::Conflict => "CONFLICT",
            SyncBadgeState::New => "NEW",
        }
    }
}

/// Complete packaged badge publication tuple kept together across publication,
/// post-register replay, and lock-scoped application (Contract D).
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone)]
pub struct PackagedBadgePublication {
    pub canonical_root: String,
    pub epoch: Option<u64>,
    pub seq: u64,
    pub state: SyncBadgeState,
    pub scope: Option<crate::cloud_filter_packaged_policy::PackagedSyncScopeSnapshot>,
}

/// Outcome of applying a packaged badge publication to Windows Cloud Filter.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackagedBadgeCommitOutcome {
    Applied,
    SkippedStale,
    /// At least one verified candidate failed handle/USN validation at commit
    /// time; root was kept NOT_IN_SYNC and needs follow-up verification.
    NeedsReconciliation,
}

/// Leaf-lock ordering gate for packaged badge updates (per canonical root).
/// Innermost of the global lock order at `PACKAGED_BADGE_COMMIT_LOCK`: no other
/// lock is taken while `PACKAGED_BADGE_GATE` is held.
#[derive(Debug, Default, Clone)]
struct PackagedRootBadgeGateState {
    active_epoch: Option<u64>,
    min_valid_epoch: u64,
    latest_published_seq: u64,
    last_applied_seq: u64,
}

#[derive(Debug, Default)]
struct PackagedBadgeGateRegistry {
    stop_epoch_barrier: u64,
    roots: HashMap<String, PackagedRootBadgeGateState>,
}

/// The newest stop epoch asked for, set before the stop waits for the lock.
static STOP_REQUESTED_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether a stop newer than `epoch` was asked for: a commit of that epoch
/// ends at its next file instead of keeping the stop, and the quit, waiting.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn packaged_commit_is_stopped(epoch: Option<u64>) -> bool {
    let stop = STOP_REQUESTED_EPOCH.load(std::sync::atomic::Ordering::SeqCst);
    epoch.is_some_and(|epoch| epoch < stop)
}

/// Serialization lock shared by `invalidate_packaged_badge_state_for_stop`
/// and packaged CFAPI badge commits (`run_serialized_packaged_badge_commit`),
/// preventing a Stop invalidation from completing between gate admission and
/// the CFAPI `IN_SYNC` write.
///
/// Global lock order (strict DAG, never invert):
/// `BACKGROUND_SYNC_HANDLE -> PACKAGED_OPS_LOCK -> PACKAGED_BADGE_COMMIT_LOCK -> BADGE_TRACKER -> PACKAGED_BADGE_GATE`.
static PACKAGED_BADGE_COMMIT_LOCK: LazyLock<std::sync::Mutex<()>> =
    LazyLock::new(|| std::sync::Mutex::new(()));

/// Result of running a packaged badge commit serialized against Stop
/// invalidation.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PackagedBadgeSerializedCommit<T> {
    Committed(T),
    Skipped(crate::cloud_filter_packaged_policy::PackagedBadgeUpdateDecision),
}

/// Execute a packaged badge write serialized with
/// [`invalidate_packaged_badge_state_for_stop`] under
/// `PACKAGED_BADGE_COMMIT_LOCK`:
/// 1. Acquires `PACKAGED_BADGE_COMMIT_LOCK`.
/// 2. Evaluates `check_packaged_badge_gate`; if not `Apply`, returns
///    `Ok(Skipped(decision))` without running `write_fn`.
/// 3. Runs `write_fn()` while still holding `PACKAGED_BADGE_COMMIT_LOCK`, so
///    any concurrent Stop invalidation waits until the commit finishes and
///    cannot complete mid-write.
/// 4. On `Ok(value)`, calls `mark_packaged_badge_applied` when `should_mark`
///    returns `true` before releasing the lock.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn run_serialized_packaged_badge_commit<T, E>(
    canonical_root: &str,
    published_seq: u64,
    published_epoch: Option<u64>,
    active_connection_epoch: Option<u64>,
    should_mark: impl FnOnce(&T) -> bool,
    write_fn: impl FnOnce() -> Result<T, E>,
) -> Result<PackagedBadgeSerializedCommit<T>, E> {
    let _commit_guard = PACKAGED_BADGE_COMMIT_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let decision = check_packaged_badge_gate(
        canonical_root,
        published_seq,
        published_epoch,
        active_connection_epoch,
    );
    if decision != crate::cloud_filter_packaged_policy::PackagedBadgeUpdateDecision::Apply {
        return Ok(PackagedBadgeSerializedCommit::Skipped(decision));
    }
    let value = write_fn()?;
    if should_mark(&value) {
        mark_packaged_badge_applied(canonical_root, published_seq, published_epoch);
    }
    Ok(PackagedBadgeSerializedCommit::Committed(value))
}

static PACKAGED_BADGE_GATE: LazyLock<std::sync::Mutex<PackagedBadgeGateRegistry>> =
    LazyLock::new(|| std::sync::Mutex::new(PackagedBadgeGateRegistry::default()));

/// Current monotonic stop-epoch barrier (test helper so isolated unit tests
/// choose epochs above any prior test's stop barrier).
#[cfg(test)]
pub(crate) fn current_packaged_stop_epoch_barrier() -> u64 {
    PACKAGED_BADGE_GATE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .stop_epoch_barrier
}

/// Register a newly published packaged badge event for `(canonical_root, epoch)`
/// and return its monotonic sequence number (`0` if `epoch` is older than a
/// newer active epoch or the monotonic stop-epoch barrier).
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn record_packaged_badge_publication_seq(
    canonical_root: &str,
    epoch: Option<u64>,
) -> u64 {
    let mut reg = PACKAGED_BADGE_GATE
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let global_barrier = reg.stop_epoch_barrier;
    if global_barrier > 0 && epoch.is_none_or(|ep| ep < global_barrier) {
        return 0;
    }
    let entry = reg.roots.entry(canonical_root.to_string()).or_default();
    if entry.min_valid_epoch > 0 && epoch.is_none_or(|ep| ep < entry.min_valid_epoch) {
        return 0;
    }
    match (entry.active_epoch, epoch) {
        (Some(cur), Some(new)) if new < cur => return 0,
        (cur, Some(new)) if cur != Some(new) => {
            entry.active_epoch = Some(new);
            entry.latest_published_seq = 0;
            entry.last_applied_seq = 0;
        }
        (Some(_), None) => return 0,
        _ => {}
    }
    entry.latest_published_seq = entry.latest_published_seq.saturating_add(1);
    entry.latest_published_seq
}

/// Check under `PACKAGED_OPS_LOCK` whether `(canonical_root, seq, epoch)` may
/// mutate CFAPI state given the live connection's `active_connection_epoch`.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn check_packaged_badge_gate(
    canonical_root: &str,
    published_seq: u64,
    published_epoch: Option<u64>,
    active_connection_epoch: Option<u64>,
) -> crate::cloud_filter_packaged_policy::PackagedBadgeUpdateDecision {
    let reg = PACKAGED_BADGE_GATE
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if reg.stop_epoch_barrier > 0
        && (published_epoch.is_none_or(|ep| ep < reg.stop_epoch_barrier)
            || active_connection_epoch.is_none_or(|ep| ep < reg.stop_epoch_barrier))
    {
        return crate::cloud_filter_packaged_policy::PackagedBadgeUpdateDecision::StaleEpoch;
    }
    let Some(entry) = reg.roots.get(canonical_root) else {
        return crate::cloud_filter_packaged_policy::PackagedBadgeUpdateDecision::StaleEpoch;
    };
    if entry.min_valid_epoch > 0
        && (published_epoch.is_none_or(|ep| ep < entry.min_valid_epoch)
            || active_connection_epoch.is_none_or(|ep| ep < entry.min_valid_epoch))
    {
        return crate::cloud_filter_packaged_policy::PackagedBadgeUpdateDecision::StaleEpoch;
    }
    if entry.active_epoch != active_connection_epoch {
        return crate::cloud_filter_packaged_policy::PackagedBadgeUpdateDecision::StaleEpoch;
    }
    crate::cloud_filter_packaged_policy::decide_packaged_badge_update(
        published_seq,
        published_epoch,
        active_connection_epoch,
        entry.latest_published_seq,
        entry.last_applied_seq,
    )
}

/// Record that `(canonical_root, seq, epoch)` succeeded so duplicate replays
/// of this completed sequence are skipped while failed events remain retryable.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn mark_packaged_badge_applied(
    canonical_root: &str,
    published_seq: u64,
    published_epoch: Option<u64>,
) {
    let mut reg = PACKAGED_BADGE_GATE
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if let Some(entry) = reg.roots.get_mut(canonical_root) {
        if entry.active_epoch == published_epoch && published_seq > entry.last_applied_seq {
            entry.last_applied_seq = published_seq;
        }
    }
}

/// Invalidate packaged badge publications and gate state belonging to stopped
/// epochs (`epoch < stop_epoch` or untagged), retaining a monotonic stop-epoch
/// barrier so a draining worker publishing an older epoch immediately after
/// Stop (before disconnect or any new worker publication) is rejected.
///
/// Serializes with in-flight packaged badge commits via
/// `PACKAGED_BADGE_COMMIT_LOCK` so Stop invalidation can never complete while
/// a previously admitted commit is still writing `IN_SYNC`.
pub fn invalidate_packaged_badge_state_for_stop(stop_epoch: u64) {
    // Seen by a commit in progress, which holds the lock this waits for and
    // can have a mark to write for every file of the pair.
    STOP_REQUESTED_EPOCH.fetch_max(stop_epoch, std::sync::atomic::Ordering::SeqCst);
    let _commit_guard = PACKAGED_BADGE_COMMIT_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    {
        let mut tracker = BADGE_TRACKER.write().unwrap_or_else(|p| p.into_inner());
        tracker
            .packaged_publications
            .retain(|_, pub_entry| pub_entry.epoch.is_some_and(|ep| ep >= stop_epoch));
    }
    let mut reg = PACKAGED_BADGE_GATE
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    reg.stop_epoch_barrier = reg.stop_epoch_barrier.max(stop_epoch);
    for entry in reg.roots.values_mut() {
        entry.min_valid_epoch = entry.min_valid_epoch.max(stop_epoch);
        if entry.active_epoch.is_none_or(|ep| ep < stop_epoch) {
            entry.active_epoch = None;
            entry.latest_published_seq = 0;
            entry.last_applied_seq = 0;
        }
    }
}

/// What was left out of the folder `root` of a pair, as absolute paths. True
/// for a link on this computer.
struct LeftOut {
    root: PathBuf,
    paths: HashMap<PathBuf, bool>,
}

/// File sync state tracker with LRU eviction
struct SyncStateTracker {
    /// Per-file sync states
    states: HashMap<PathBuf, SyncBadgeState>,
    /// Last packaged publication tuple per canonical root (keeps root, epoch,
    /// seq, state, and proofs together for post-register replay).
    packaged_publications: HashMap<String, PackagedBadgePublication>,
    /// LRU access order (front = most recent)
    access_order: VecDeque<PathBuf>,
    /// Registered sync root directories
    sync_roots: Vec<PathBuf>,
    /// What the last full scan of each folder pair (by its id, None for the
    /// main configuration) left out, and the incremental passes since: links,
    /// unreadable paths, names the server holds twice. Two pairs may share a
    /// folder. Outside `states`, whose every entry a cycle marks as synced.
    left_out: HashMap<Option<String>, LeftOut>,
    /// Max tracked files before LRU eviction
    max_entries: usize,
}

impl SyncStateTracker {
    fn new() -> Self {
        Self {
            states: HashMap::new(),
            packaged_publications: HashMap::new(),
            access_order: VecDeque::new(),
            sync_roots: Vec::new(),
            left_out: HashMap::new(),
            max_entries: 100_000,
        }
    }

    /// Update state for a file and touch LRU
    fn set_state(&mut self, path: PathBuf, state: SyncBadgeState) {
        self.access_order.retain(|p| p != &path);
        self.access_order.push_front(path.clone());
        self.states.insert(path, state);

        // Evict LRU if over limit
        while self.states.len() > self.max_entries {
            if let Some(oldest) = self.access_order.pop_back() {
                self.states.remove(&oldest);
            }
        }
    }

    /// Get state for a file (touches LRU)
    fn get_state(&mut self, path: &Path) -> Option<SyncBadgeState> {
        if let Some(&state) = self.states.get(path) {
            let path_buf = path.to_path_buf();
            self.access_order.retain(|p| p != &path_buf);
            self.access_order.push_front(path_buf);
            Some(state)
        } else {
            None
        }
    }

    /// Check if path is inside a sync root
    fn is_in_sync_root(&self, path: &Path) -> bool {
        self.sync_roots.iter().any(|root| path.starts_with(root))
    }

    /// Register a sync root
    fn add_sync_root(&mut self, root: PathBuf) {
        if !self.sync_roots.contains(&root) {
            self.sync_roots.push(root);
        }
    }

    /// The status a file manager shows. A path left out is `IGNORE`, and a
    /// folder that holds one has no emblem where it would have the green one.
    fn status_of(&mut self, path: &Path) -> &'static str {
        let status = match self.get_state(path) {
            Some(state) => state.to_status_str(),
            None if self.is_in_sync_root(path) => "OK",
            None => return "NOP",
        };
        if status != SyncBadgeState::Synced.to_status_str() {
            return status;
        }
        let left_out = || self.left_out.values().flat_map(|left| left.paths.keys());
        if left_out().any(|left| path.starts_with(left)) {
            SyncBadgeState::Ignored.to_status_str()
        } else if left_out().any(|left| left.starts_with(path)) {
            "NOP"
        } else {
            status
        }
    }

    /// Replace what the last full scan of `pair`, on its folder `root`, left out.
    fn set_left_out(&mut self, pair: Option<&str>, root: &Path, paths: HashMap<PathBuf, bool>) {
        let pair = pair.map(str::to_owned);
        if paths.is_empty() {
            self.left_out.remove(&pair);
        } else {
            let root = root.to_path_buf();
            self.left_out.insert(pair, LeftOut { root, paths });
        }
    }

    /// Add what an incremental pass of `pair` left out: it saw only the paths
    /// that changed, so what the last full scan left out stays.
    fn add_left_out(&mut self, pair: Option<&str>, root: &Path, paths: HashMap<PathBuf, bool>) {
        if paths.is_empty() {
            return;
        }
        match self.left_out.get_mut(&pair.map(str::to_owned)) {
            Some(left) if left.root == root => left.paths.extend(paths),
            _ => self.set_left_out(pair, root, paths),
        }
    }

    /// Forget what was left out for a pair that is gone from `pairs`, or that
    /// has another local folder there: no scan of its own replaces it any
    /// more. The main configuration syncs only while there are no pairs.
    fn keep_left_out_of(&mut self, pairs: &[crate::cloud_pairs::CloudPathPair]) {
        self.left_out.retain(|of, left| match of {
            Some(id) => pairs
                .iter()
                .any(|pair| pair.id == *id && pair.local_path == left.root),
            None => pairs.is_empty(),
        });
    }

    /// What the last full scans left out, links on this computer aside: those
    /// are excluded, not waiting to be synced.
    #[cfg(any(windows, test))]
    fn left_out_but_links(&self) -> Vec<PathBuf> {
        let left_out = self.left_out.values().flat_map(|left| &left.paths);
        left_out
            .filter(|(path, was_link)| !**was_link || !is_link(path))
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// Clear all tracked states
    fn clear_all(&mut self) {
        self.left_out.clear();
        self.states.clear();
        self.packaged_publications.clear();
        self.access_order.clear();
    }
}

// ============================================================================
// Global State
// ============================================================================

static BADGE_TRACKER: LazyLock<Arc<RwLock<SyncStateTracker>>> =
    LazyLock::new(|| Arc::new(RwLock::new(SyncStateTracker::new())));

static BADGE_SERVER_RUNNING: AtomicBool = AtomicBool::new(false);

#[cfg(any(unix, windows))]
static SHUTDOWN_TX: LazyLock<Arc<RwLock<Option<broadcast::Sender<()>>>>> =
    LazyLock::new(|| Arc::new(RwLock::new(None)));

// ============================================================================
// Path Validation (audit fix: require absolute, block control chars)
// ============================================================================

/// Validate path for security: null bytes, length, traversal, absolute, control chars
fn validate_path(path: &str) -> Result<PathBuf, String> {
    if path.contains('\0') {
        return Err("Path contains null bytes".to_string());
    }

    // Block newlines and carriage returns (protocol injection prevention)
    if path.contains('\n') || path.contains('\r') {
        return Err("Path contains control characters".to_string());
    }

    if path.len() > 4096 {
        return Err("Path too long".to_string());
    }

    // Block UNC paths on Windows (network traversal prevention: audit fix SBA-005)
    #[cfg(windows)]
    if path.starts_with(r"\\") {
        return Err("UNC network paths not allowed".to_string());
    }

    let path_buf = PathBuf::from(path);

    // Require absolute path (audit fix GB-003)
    if !path_buf.is_absolute() {
        return Err("Path must be absolute".to_string());
    }

    for component in path_buf.components() {
        if component == Component::ParentDir {
            return Err("Path contains '..' components".to_string());
        }
    }

    Ok(path_buf)
}

// ============================================================================
// Bounded Line Reader (audit fix GB-001: prevent memory exhaustion)
// ============================================================================

/// Read a line from any AsyncBufRead with a maximum length limit.
/// Uses fill_buf() to enforce the limit BEFORE growing the output buffer,
/// preventing memory exhaustion from malicious clients sending huge lines.
/// The intermediate `to_vec()` is bounded by BufReader's internal buffer (~8KB).
#[cfg(any(unix, windows))]
async fn read_line_limited_generic<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut String,
) -> Result<usize, String> {
    buf.clear();
    let mut total = 0usize;

    loop {
        // Peek at buffered data and copy relevant chunk (releases borrow for consume)
        let chunk = {
            let available = reader
                .fill_buf()
                .await
                .map_err(|e| format!("Read error: {}", e))?;

            if available.is_empty() {
                return Ok(total); // EOF
            }

            // Copy up to newline (bounded by BufReader internal buffer, typically 8KB)
            if let Some(pos) = available.iter().position(|&b| b == b'\n') {
                available[..=pos].to_vec()
            } else {
                available.to_vec()
            }
        };
        // `available` dropped here: reader borrow released

        let chunk_len = chunk.len();
        let found_newline = chunk.last() == Some(&b'\n');

        // Check limit BEFORE appending to output buffer
        if total + chunk_len > MAX_LINE_LENGTH {
            reader.consume(chunk_len);
            return Err(format!(
                "Line exceeds maximum length of {} bytes",
                MAX_LINE_LENGTH
            ));
        }

        let s = std::str::from_utf8(&chunk).map_err(|e| format!("UTF-8 error: {}", e))?;
        buf.push_str(s);
        total += chunk_len;
        reader.consume(chunk_len);

        if found_newline {
            return Ok(total);
        }
    }
}

/// Handle a single protocol line from any AsyncBufRead + AsyncWrite pair.
#[cfg(any(unix, windows))]
async fn handle_protocol_line_generic<R, W>(
    line: &str,
    reader: &mut R,
    writer: &mut W,
) -> Result<(), String>
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    if line == "VERSION:" {
        writer
            .write_all(b"VERSION:1.0:AeroCloud\n")
            .await
            .map_err(|e| format!("Write error: {}", e))?;
        return Ok(());
    }

    if line == "RETRIEVE_FILE_STATUS" {
        let mut path_line = String::new();
        read_line_limited_generic(reader, &mut path_line).await?;

        let path_line = path_line.trim();
        if !path_line.starts_with("path\t") {
            return Err("Expected 'path\\t' line".to_string());
        }

        let path_str = &path_line[5..];
        let path = validate_path(path_str)?;

        let mut done_line = String::new();
        read_line_limited_generic(reader, &mut done_line).await?;

        if done_line.trim() != "done" {
            return Err("Expected 'done' line".to_string());
        }

        let status = {
            let mut tracker = BADGE_TRACKER.write().unwrap_or_else(|p| p.into_inner());
            tracker.status_of(&path).to_string()
        };

        let safe_path = path_str.replace(['\n', '\r'], "");
        let response = format!("STATUS:{}:{}\ndone\n", status, safe_path);
        writer
            .write_all(response.as_bytes())
            .await
            .map_err(|e| format!("Write error: {}", e))?;

        return Ok(());
    }

    Ok(())
}

/// Idle timeout for connected clients (audit fix SBA-004)
#[cfg(any(unix, windows))]
const CLIENT_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Handle a client connection using generic reader/writer with rate limiting, idle timeout and shutdown.
#[cfg(any(unix, windows))]
async fn handle_client_generic<R, W>(
    reader: R,
    mut writer: W,
    conn_id: u32,
    mut shutdown_rx: broadcast::Receiver<()>,
) where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    info!("Client {} connected", conn_id);

    let mut buf_reader = BufReader::new(reader);
    let mut line_buf = String::new();

    let mut window_start = std::time::Instant::now();
    let mut window_count = 0u32;

    loop {
        line_buf.clear();

        tokio::select! {
            result = tokio::time::timeout(CLIENT_IDLE_TIMEOUT, read_line_limited_generic(&mut buf_reader, &mut line_buf)) => {
                match result {
                    Ok(Ok(0)) => break, // EOF
                    Ok(Ok(_)) => {
                        let elapsed = window_start.elapsed();
                        if elapsed.as_secs() >= 1 {
                            window_start = std::time::Instant::now();
                            window_count = 0;
                        }
                        window_count += 1;
                        if window_count > 100 {
                            warn!("Client {} exceeded rate limit (100/s), closing", conn_id);
                            break;
                        }

                        let line = line_buf.trim();
                        if line.is_empty() {
                            continue;
                        }

                        if let Err(e) = handle_protocol_line_generic(line, &mut buf_reader, &mut writer).await {
                            error!("Client {} protocol error: {}", conn_id, e);
                            break;
                        }
                    }
                    Ok(Err(e)) => {
                        error!("Client {} error: {}", conn_id, e);
                        break;
                    }
                    Err(_) => {
                        info!("Client {} idle timeout ({}s), closing", conn_id, CLIENT_IDLE_TIMEOUT.as_secs());
                        break;
                    }
                }
            }
            _ = shutdown_rx.recv() => {
                info!("Client {} received shutdown signal", conn_id);
                break;
            }
        }
    }

    info!("Client {} disconnected", conn_id);
}

// ============================================================================
// Public API Functions
// ============================================================================

/// Initialize and start the badge server
#[cfg(unix)]
pub async fn start_badge_server(_app_handle: tauri::AppHandle) -> Result<(), String> {
    if BADGE_SERVER_RUNNING.load(Ordering::Acquire) {
        return Err("Badge server already running".to_string());
    }

    let socket_path = get_socket_path()?;
    info!("Starting badge server at {:?}", socket_path);

    // Create socket directory
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create socket dir: {}", e))?;

        // Set directory permissions to 0700
        let metadata =
            std::fs::metadata(parent).map_err(|e| format!("Failed to get dir metadata: {}", e))?;
        let mut permissions = metadata.permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(parent, permissions)
            .map_err(|e| format!("Failed to set dir permissions: {}", e))?;
    }

    // Remove existing socket file unconditionally (audit fix GB-009: avoid TOCTOU)
    let _ = std::fs::remove_file(&socket_path);

    // Create Unix socket listener
    let listener =
        UnixListener::bind(&socket_path).map_err(|e| format!("Failed to bind socket: {}", e))?;

    // Set socket permissions to 0600
    let metadata = std::fs::metadata(&socket_path)
        .map_err(|e| format!("Failed to get socket metadata: {}", e))?;
    let mut permissions = metadata.permissions();
    permissions.set_mode(0o600);
    std::fs::set_permissions(&socket_path, permissions)
        .map_err(|e| format!("Failed to set socket permissions: {}", e))?;

    // Create shutdown channel
    let (shutdown_tx, _) = broadcast::channel(1);
    *SHUTDOWN_TX.write().unwrap_or_else(|p| p.into_inner()) = Some(shutdown_tx.clone());

    BADGE_SERVER_RUNNING.store(true, Ordering::Release);

    // Concurrent connection limiter (audit fix GB-002: Semaphore instead of counter)
    let semaphore = Arc::new(tokio::sync::Semaphore::new(10));

    // Daemon spawn: shutdown via `SHUTDOWN_TX` broadcast channel, not
    // `AbortOnDrop`. This server is started from a Tauri setup hook that
    // does not own a cancel scope, so there is no parent handle to bind to.
    // Exempt from the "no spawn-without-handle" rule per AUDIT-POST-FIX CL-1.
    tokio::spawn(async move {
        let mut shutdown_rx = shutdown_tx.subscribe();
        let mut conn_id = 0u32;
        loop {
            tokio::select! {
                result = listener.accept() => {
                    match result {
                        Ok((stream, _)) => {
                            let permit = match semaphore.clone().try_acquire_owned() {
                                Ok(permit) => permit,
                                Err(_) => {
                                    warn!("Max concurrent connections (10) reached, rejecting");
                                    drop(stream);
                                    continue;
                                }
                            };
                            conn_id = conn_id.wrapping_add(1);
                            let client_shutdown_rx = shutdown_tx.subscribe();
                            let id = conn_id;
                            // Per-client task: exits when client disconnects
                            // OR the shared `client_shutdown_rx` fires. Semaphore
                            // permit drops with the task; no handle retention
                            // needed. See AUDIT-POST-FIX CL-1.
                            tokio::spawn(async move {
                                handle_client(stream, id, client_shutdown_rx).await;
                                drop(permit);
                            });
                        }
                        Err(e) => {
                            error!("Failed to accept connection: {}", e);
                        }
                    }
                }
                _ = shutdown_rx.recv() => {
                    info!("Shutdown signal received, stopping accept loop");
                    break;
                }
            }
        }
    });

    info!("Badge server started successfully");
    Ok(())
}

// ============================================================================
// Windows Named Pipe Server Implementation
// ============================================================================

#[cfg(windows)]
const PIPE_NAME: &str = r"\\.\pipe\aerocloud-sync";

#[cfg(windows)]
pub async fn start_badge_server(_app_handle: tauri::AppHandle) -> Result<(), String> {
    use tokio::net::windows::named_pipe::ServerOptions;

    if BADGE_SERVER_RUNNING.load(Ordering::Acquire) {
        return Err("Badge server already running".to_string());
    }

    info!("Starting Named Pipe badge server at {}", PIPE_NAME);

    // Test-create the first pipe instance to fail fast
    let first_pipe = ServerOptions::new()
        .first_pipe_instance(true) // Prevent pipe squatting (security)
        .reject_remote_clients(true) // Block network access (local-only IPC)
        .create(PIPE_NAME)
        .map_err(|e| format!("Failed to create named pipe: {}", e))?;

    // Create shutdown channel
    let (shutdown_tx, _) = broadcast::channel(1);
    *SHUTDOWN_TX.write().unwrap_or_else(|p| p.into_inner()) = Some(shutdown_tx.clone());

    BADGE_SERVER_RUNNING.store(true, Ordering::Release);

    let semaphore = Arc::new(tokio::sync::Semaphore::new(10));

    // Daemon spawn (Windows named pipe accept loop): shutdown via
    // `SHUTDOWN_TX` broadcast channel. Same rationale as the Unix path
    // above. See AUDIT-POST-FIX CL-1.
    tokio::spawn(async move {
        let mut shutdown_rx = shutdown_tx.subscribe();
        let mut conn_id = 0u32;
        let mut server = first_pipe;

        loop {
            tokio::select! {
                result = server.connect() => {
                    match result {
                        Ok(()) => {
                            let permit = match semaphore.clone().try_acquire_owned() {
                                Ok(permit) => permit,
                                Err(_) => {
                                    warn!("Max concurrent pipe connections (10) reached, rejecting");
                                    // Create new pipe for next client, drop current
                                    match ServerOptions::new().reject_remote_clients(true).create(PIPE_NAME) {
                                        Ok(new_pipe) => server = new_pipe,
                                        Err(e) => {
                                            error!("Failed to create replacement pipe: {}", e);
                                            break;
                                        }
                                    }
                                    continue;
                                }
                            };

                            conn_id = conn_id.wrapping_add(1);
                            let client_shutdown_rx = shutdown_tx.subscribe();
                            let id = conn_id;

                            // Split the connected pipe for the client
                            let (reader, writer) = tokio::io::split(server);

                            // Per-client task: same rationale as the Unix path
                            // (see AUDIT-POST-FIX CL-1).
                            tokio::spawn(async move {
                                handle_client_generic(reader, writer, id, client_shutdown_rx).await;
                                drop(permit);
                            });

                            // Create a new pipe instance for the next client
                            match ServerOptions::new().create(PIPE_NAME) {
                                Ok(new_pipe) => server = new_pipe,
                                Err(e) => {
                                    error!("Failed to create next pipe instance: {}", e);
                                    break;
                                }
                            }
                        }
                        Err(e) => {
                            error!("Named pipe accept error: {}", e);
                        }
                    }
                }
                _ = shutdown_rx.recv() => {
                    info!("Shutdown signal received, stopping pipe accept loop");
                    break;
                }
            }
        }
    });

    info!("Named Pipe badge server started successfully");
    Ok(())
}

#[cfg(not(any(unix, windows)))]
pub async fn start_badge_server(_app_handle: tauri::AppHandle) -> Result<(), String> {
    Err("Badge server not supported on this platform".to_string())
}

/// Stop the badge server and clean up
#[cfg(unix)]
pub async fn stop_badge_server() {
    if !BADGE_SERVER_RUNNING.load(Ordering::Acquire) {
        return;
    }

    info!("Stopping badge server");

    // Send shutdown signal (audit fix GB-005: handle poisoned lock)
    if let Some(tx) = SHUTDOWN_TX
        .write()
        .unwrap_or_else(|p| p.into_inner())
        .take()
    {
        let _ = tx.send(());
    }

    // Remove socket file
    if let Ok(socket_path) = get_socket_path() {
        let _ = std::fs::remove_file(socket_path);
    }

    BADGE_SERVER_RUNNING.store(false, Ordering::Release);
    info!("Badge server stopped");
}

#[cfg(windows)]
pub async fn stop_badge_server() {
    if !BADGE_SERVER_RUNNING.load(Ordering::Acquire) {
        return;
    }

    info!("Stopping Named Pipe badge server");

    if let Some(tx) = SHUTDOWN_TX
        .write()
        .unwrap_or_else(|p| p.into_inner())
        .take()
    {
        let _ = tx.send(());
    }

    // Named pipes are kernel objects: no file cleanup needed
    BADGE_SERVER_RUNNING.store(false, Ordering::Release);
    info!("Named Pipe badge server stopped");
}

#[cfg(not(any(unix, windows)))]
pub async fn stop_badge_server() {
    // No-op on unsupported platforms
}

/// Update state for all files in a directory (recursive)
pub async fn update_directory_state(dir: &Path, state: SyncBadgeState) {
    update_directory_state_with_scope(dir, state, None).await;
}

/// Record a packaged badge publication in `BADGE_TRACKER.packaged_publications`
/// so both immediate commits and post-registration replay read the exact same
/// `(canonical_root, epoch, seq, state, scope)` tuple. Returns `None` when the
/// publication is `Unchanged` or rejected by the stop-epoch barrier.
#[cfg(any(windows, test))]
pub(crate) fn store_packaged_publication(
    dir_buf: &Path,
    state: SyncBadgeState,
    worker_epoch: Option<u64>,
    cycle_scope: Option<crate::cloud_filter_packaged_policy::PackagedSyncScopeSnapshot>,
) -> Option<PackagedBadgePublication> {
    if cycle_scope.as_ref().is_some_and(|scope| {
        scope.root_outcome == crate::cloud_filter_packaged_policy::RootBadgeOutcome::Unchanged
    }) {
        return None;
    }
    let canonical_root = crate::cloud_filter_packaged_policy::canonical_packaged_root_key(dir_buf);
    // The number is given and the tuple stored under one lock: between the two,
    // a later publication could be stored and then replaced by this older one,
    // which the gate refuses at the replay.
    let mut tracker = BADGE_TRACKER.write().unwrap_or_else(|p| p.into_inner());
    let seq = record_packaged_badge_publication_seq(&canonical_root, worker_epoch);
    if seq == 0 {
        return None;
    }
    let publication = PackagedBadgePublication {
        canonical_root: canonical_root.clone(),
        epoch: worker_epoch,
        seq,
        state,
        scope: cycle_scope,
    };
    let paths_to_update: Vec<PathBuf> = tracker
        .states
        .keys()
        .filter(|p| p.starts_with(dir_buf))
        .cloned()
        .collect();
    for path in paths_to_update {
        tracker.set_state(path, state);
    }
    // Track the root directory itself so its badge state is known.
    tracker.set_state(dir_buf.to_path_buf(), state);
    tracker
        .packaged_publications
        .insert(canonical_root, publication.clone());
    Some(publication)
}

#[cfg(test)]
pub(crate) fn latest_packaged_publication_for_test(dir: &Path) -> Option<PackagedBadgePublication> {
    let canonical = crate::cloud_filter_packaged_policy::canonical_packaged_root_key(dir);
    let tracker = BADGE_TRACKER.read().unwrap_or_else(|p| p.into_inner());
    tracker.packaged_publications.get(&canonical).cloned()
}

/// Update state for all files in a directory (recursive), forwarding an
/// optional pre-cycle exclusion snapshot and worker epoch on packaged (MSIX)
/// Windows builds.
pub async fn update_directory_state_with_scope_for_epoch(
    dir: &Path,
    state: SyncBadgeState,
    worker_epoch: Option<u64>,
    cycle_scope: Option<crate::cloud_filter_packaged_policy::PackagedSyncScopeSnapshot>,
) -> PackagedBadgeCommitOutcome {
    let dir_buf = dir.to_path_buf();

    #[cfg(windows)]
    if crate::windows_packaging::is_packaged() {
        let Some(publication) =
            store_packaged_publication(&dir_buf, state, worker_epoch, cycle_scope)
        else {
            return PackagedBadgeCommitOutcome::SkippedStale;
        };

        let dir_clone = dir_buf.clone();
        return match tokio::task::spawn_blocking(move || {
            crate::cloud_filter_packaged::update_packaged_directory_state_for_publication(
                &dir_clone,
                &publication,
            )
        })
        .await
        {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(e)) => {
                warn!(
                    "Packaged Cloud Filter directory state failed for {:?}: {}",
                    dir, e
                );
                PackagedBadgeCommitOutcome::NeedsReconciliation
            }
            Err(e) => {
                warn!("Packaged Cloud Filter directory state task failed: {}", e);
                PackagedBadgeCommitOutcome::NeedsReconciliation
            }
        };
    }

    #[cfg(not(windows))]
    let _ = (worker_epoch, cycle_scope);

    {
        let mut tracker = BADGE_TRACKER.write().unwrap_or_else(|p| p.into_inner());

        let paths_to_update: Vec<PathBuf> = tracker
            .states
            .keys()
            .filter(|p| p.starts_with(&dir_buf))
            .cloned()
            .collect();

        for path in paths_to_update {
            tracker.set_state(path, state);
        }
    }

    notify_update(dir).await;
    PackagedBadgeCommitOutcome::Applied
}

pub async fn update_directory_state_with_scope(
    dir: &Path,
    state: SyncBadgeState,
    cycle_scope: Option<crate::cloud_filter_packaged_policy::PackagedSyncScopeSnapshot>,
) {
    let _ = update_directory_state_with_scope_for_epoch(dir, state, None, cycle_scope).await;
}

/// Register a sync root directory with an epoch guard for packaged (MSIX) builds.
///
/// The guard is re-checked under the packaged provider lock before connecting
/// and again before post-registration badge reconciliation, so a Start racing
/// with Stop/Pause cannot leave an orphaned connection behind. Returns the
/// post-registration replay commit outcome so callers can arm reconciliation
/// with backoff if any verified candidate diverged during replay.
pub async fn register_sync_root_for_epoch(
    path: PathBuf,
    admitted_epoch: u64,
    should_proceed: impl Fn() -> bool + Send + Sync + 'static,
) -> PackagedBadgeCommitOutcome {
    #[cfg(windows)]
    {
        if crate::windows_packaging::is_packaged() {
            let should_proceed = std::sync::Arc::new(should_proceed);
            if !should_proceed() {
                return PackagedBadgeCommitOutcome::SkippedStale;
            }
            {
                let mut tracker = BADGE_TRACKER.write().unwrap_or_else(|p| p.into_inner());
                tracker.add_sync_root(path.clone());
            }
            let config = crate::cloud_config::load_cloud_config();
            let path_clone = path.clone();
            let proceed_for_register = std::sync::Arc::clone(&should_proceed);
            match tokio::task::spawn_blocking(move || {
                crate::cloud_filter_packaged::register_and_connect_root_for_epoch(
                    &path_clone,
                    config.server_profile_id.as_deref(),
                    &config.server_profile,
                    Some(admitted_epoch),
                    move || proceed_for_register(),
                )
            })
            .await
            {
                Ok(Ok(())) => {
                    if !should_proceed() {
                        return PackagedBadgeCommitOutcome::SkippedStale;
                    }
                    // Reconcile if the SAME worker epoch already recorded a
                    // publication while registration was running, reusing the
                    // original `(canonical_root, epoch, seq, state, scope)`
                    // tuple without re-stamping a newer epoch.
                    let canonical_root =
                        crate::cloud_filter_packaged_policy::canonical_packaged_root_key(&path);
                    let pending_pub = {
                        let tracker = BADGE_TRACKER.read().unwrap_or_else(|p| p.into_inner());
                        tracker
                            .packaged_publications
                            .get(&canonical_root)
                            .filter(|pub_entry| pub_entry.epoch == Some(admitted_epoch))
                            .cloned()
                    };
                    if let Some(publication) = pending_pub {
                        let dir_clone = path.clone();
                        return match tokio::task::spawn_blocking(move || {
                            crate::cloud_filter_packaged::update_packaged_directory_state_for_publication(
                                &dir_clone,
                                &publication,
                            )
                        })
                        .await
                        {
                            Ok(Ok(outcome)) => outcome,
                            Ok(Err(e)) => {
                                warn!(
                                    "Packaged Cloud Filter post-register reconcile failed for {:?}: {}",
                                    path, e
                                );
                                PackagedBadgeCommitOutcome::NeedsReconciliation
                            }
                            Err(e) => {
                                warn!(
                                    "Packaged Cloud Filter post-register reconcile task failed: {}",
                                    e
                                );
                                PackagedBadgeCommitOutcome::NeedsReconciliation
                            }
                        };
                    }
                    return PackagedBadgeCommitOutcome::Applied;
                }
                Ok(Err(e)) => {
                    warn!(
                        "Packaged Cloud Filter registration failed for {:?}: {}",
                        path, e
                    );
                    return PackagedBadgeCommitOutcome::NeedsReconciliation;
                }
                Err(e) => {
                    warn!("Packaged Cloud Filter registration task failed: {}", e);
                    return PackagedBadgeCommitOutcome::NeedsReconciliation;
                }
            }
        }
    }
    let _ = (admitted_epoch, should_proceed);
    register_sync_root(path).await;
    PackagedBadgeCommitOutcome::Applied
}

/// Whether `path` itself is a link on this computer.
pub(crate) fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
}

/// Paths relative to `root` as the tracker holds them ([`LeftOut`]).
fn left_out_paths<'a>(root: &Path, paths: impl Iterator<Item = &'a str>) -> HashMap<PathBuf, bool> {
    paths
        .map(|path| root.join(path))
        .map(|path| (path.clone(), is_link(&path)))
        .collect()
}

/// Replace what the last full scan of a folder pair (None: the main
/// configuration) left out, as paths relative to its folder `root`.
pub fn set_left_out<'a>(pair: Option<&str>, root: &Path, paths: impl Iterator<Item = &'a str>) {
    let paths = left_out_paths(root, paths);
    let mut tracker = BADGE_TRACKER.write().unwrap_or_else(|p| p.into_inner());
    tracker.set_left_out(pair, root, paths);
}

/// Add what an incremental pass of a folder pair left out
/// ([`SyncStateTracker::add_left_out`]).
pub(crate) fn add_left_out<'a>(
    pair: Option<&str>,
    root: &Path,
    paths: impl Iterator<Item = &'a str>,
) {
    let paths = left_out_paths(root, paths);
    let mut tracker = BADGE_TRACKER.write().unwrap_or_else(|p| p.into_inner());
    tracker.add_left_out(pair, root, paths);
}

/// The part of [`register_sync_root`] that stays in this process. On Windows
/// the rest registers a real cloud folder for the user, which no ordinary test
/// may do: the disk stays under the cloud filter until Windows restarts.
#[cfg(test)]
pub(crate) fn track_sync_root_for_test(root: &Path) {
    let mut tracker = BADGE_TRACKER.write().unwrap_or_else(|p| p.into_inner());
    tracker.add_sync_root(root.to_path_buf());
}

/// What a file manager is told of `path`.
#[cfg(test)]
pub(crate) fn status_for_test(path: &Path) -> &'static str {
    let mut tracker = BADGE_TRACKER.write().unwrap_or_else(|p| p.into_inner());
    tracker.status_of(path)
}

/// See [`SyncStateTracker::left_out_but_links`].
#[cfg(windows)]
pub(crate) fn left_out_but_links() -> Vec<PathBuf> {
    let tracker = BADGE_TRACKER.read().unwrap_or_else(|p| p.into_inner());
    tracker.left_out_but_links()
}

/// The folder pairs were saved as `pairs`: see
/// [`SyncStateTracker::keep_left_out_of`].
pub(crate) fn keep_left_out_of(pairs: &[crate::cloud_pairs::CloudPathPair]) {
    let mut tracker = BADGE_TRACKER.write().unwrap_or_else(|p| p.into_inner());
    tracker.keep_left_out_of(pairs);
}

/// Register a sync root directory
pub async fn register_sync_root(path: PathBuf) {
    {
        let mut tracker = BADGE_TRACKER.write().unwrap_or_else(|p| p.into_inner());
        tracker.add_sync_root(path.clone());
    }

    // On Windows, also register with Cloud Filter API for native Explorer badges.
    #[cfg(windows)]
    {
        if crate::windows_packaging::is_packaged() {
            let config = crate::cloud_config::load_cloud_config();
            let path_clone = path.clone();
            match tokio::task::spawn_blocking(move || {
                crate::cloud_filter_packaged::register_and_connect_root(
                    &path_clone,
                    config.server_profile_id.as_deref(),
                    &config.server_profile,
                )
            })
            .await
            {
                Ok(Ok(())) => {
                    // Reconcile only an untagged legacy publication if one
                    // exists; epoch-tagged worker publications are replayed
                    // exclusively by `register_sync_root_for_epoch`.
                    let canonical_root =
                        crate::cloud_filter_packaged_policy::canonical_packaged_root_key(&path);
                    let pending_pub = {
                        let tracker = BADGE_TRACKER.read().unwrap_or_else(|p| p.into_inner());
                        tracker
                            .packaged_publications
                            .get(&canonical_root)
                            .filter(|pub_entry| pub_entry.epoch.is_none())
                            .cloned()
                    };
                    if let Some(publication) = pending_pub {
                        let dir_clone = path.clone();
                        match tokio::task::spawn_blocking(move || {
                            crate::cloud_filter_packaged::update_packaged_directory_state_for_publication(
                                &dir_clone,
                                &publication,
                            )
                        })
                        .await
                        {
                            Ok(Ok(_)) => {}
                            Ok(Err(e)) => warn!(
                                "Packaged Cloud Filter post-register reconcile failed for {:?}: {}",
                                path, e
                            ),
                            Err(e) => warn!(
                                "Packaged Cloud Filter post-register reconcile task failed: {}",
                                e
                            ),
                        }
                    }
                }
                Ok(Err(e)) => {
                    warn!(
                        "Packaged Cloud Filter registration failed for {:?}: {}",
                        path, e
                    )
                }
                Err(e) => warn!("Packaged Cloud Filter registration task failed: {}", e),
            }
        } else {
            // The candidate is persisted inside the registration call, in the
            // same serialized boundary as the API mutation: if the sidecar
            // write fails, the root is not registered.
            if let Err(e) = crate::cloud_filter_badge::register_cloud_sync_root(
                &path,
                crate::cloud_filter_policy::PROVIDER_NAME,
            ) {
                warn!("Cloud Filter registration failed for {:?}: {}", path, e);
            }
        }
    }
}

/// Heal Cloud Filter sync roots owned by AeroFTP at startup (tracker #237).
///
/// Removes only roots whose stored identity (or legacy provider name+version)
/// marks them as ours and whose path is the root itself; foreign or ambiguous
/// roots are never touched. Runs in every build, including the Store package,
/// so a root left behind by an unpackaged 4.2.x install is cleaned up.
pub async fn heal_cloud_roots_on_startup() {
    #[cfg(windows)]
    {
        let config = crate::cloud_config::load_cloud_config();
        let packaged = crate::windows_packaging::is_packaged();
        let extra = vec![config.local_folder.clone()];
        // When AeroCloud is enabled on an unpackaged build the live root is
        // re-registered by start_background_sync: exclude it from the heal
        // candidates and keep it in the sidecar, all inside the heal call's
        // serialized boundary (sidecar read + rewrite under the ops lock).
        let (keep, exclude): (Vec<std::path::PathBuf>, Vec<std::path::PathBuf>) =
            if config.enabled && !packaged {
                (
                    vec![config.local_folder.clone()],
                    vec![config.local_folder.clone()],
                )
            } else {
                (Vec::new(), Vec::new())
            };
        match crate::cloud_filter_badge::heal_orphan_roots(&extra, &keep, &exclude) {
            Ok(_failed) => {}
            Err(e) => warn!("Cloud Filter heal on startup: {}", e),
        }
        if packaged {
            // Strict load for packaged startup heal: a transient read/parse
            // failure must NEVER look like `enabled = false` and unregister an
            // active MSIX sync root.
            let strict_cfg = match crate::cloud_config::load_cloud_config_strict() {
                Ok(cfg) => Some(cfg),
                Err(e) => {
                    warn!(
                        "Packaged Cloud Filter startup heal keeping existing roots because cloud config could not be read: {}",
                        e
                    );
                    None
                }
            };
            match tokio::task::spawn_blocking(move || {
                crate::cloud_filter_packaged::heal_and_check_crash_on_startup(strict_cfg.as_ref())
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(e)) => warn!("Packaged Cloud Filter startup check failed: {}", e),
                Err(e) => warn!("Packaged Cloud Filter startup task failed: {}", e),
            }
        }
    }
}

/// Clear all tracked states
pub async fn clear_all_states() {
    let mut tracker = BADGE_TRACKER.write().unwrap_or_else(|p| p.into_inner());
    tracker.clear_all();
}

/// Disconnect only packaged (MSIX) Cloud Filter sync roots registered by
/// `stale_epoch`, re-checking worker state under the packaged ops lock so a
/// superseded Start cannot disconnect a connection owned by a newer worker.
pub async fn disconnect_packaged_sync_roots_for_stale_epoch(
    stale_epoch: u64,
    read_worker_state: impl FnOnce() -> (u64, bool) + Send + 'static,
) {
    #[cfg(windows)]
    {
        if crate::windows_packaging::is_packaged() {
            match tokio::task::spawn_blocking(move || {
                crate::cloud_filter_packaged::disconnect_packaged_roots_for_stale_epoch(
                    stale_epoch,
                    read_worker_state,
                )
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(e)) => warn!("Packaged Cloud Filter stale-epoch disconnect failed: {}", e),
                Err(e) => warn!(
                    "Packaged Cloud Filter stale-epoch disconnect task failed: {}",
                    e
                ),
            }
            return;
        }
    }
    let _ = (stale_epoch, read_worker_state);
}

/// Disconnect packaged (MSIX) Cloud Filter sync roots belonging to epochs
/// strictly older than `stop_epoch` (or untagged connections for that exact
/// stop epoch), re-checking worker state under the packaged ops lock so an
/// ordinary Stop racing with a newer Start cannot disconnect the new worker.
pub async fn disconnect_packaged_sync_roots_for_stop(
    stop_epoch: u64,
    read_worker_state: impl FnOnce() -> (u64, bool) + Send + 'static,
) {
    invalidate_packaged_badge_state_for_stop(stop_epoch);
    #[cfg(windows)]
    {
        if crate::windows_packaging::is_packaged() {
            match tokio::task::spawn_blocking(move || {
                crate::cloud_filter_packaged::disconnect_packaged_roots_for_stop(
                    stop_epoch,
                    read_worker_state,
                )
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(e)) => warn!("Packaged Cloud Filter stop disconnect failed: {}", e),
                Err(e) => warn!("Packaged Cloud Filter stop disconnect task failed: {}", e),
            }
            return;
        }
    }
    let _ = (stop_epoch, read_worker_state);
}

// ============================================================================
// Unix Socket Server Implementation
// ============================================================================

#[cfg(unix)]
fn get_socket_path() -> Result<PathBuf, String> {
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").ok();

    if let Some(runtime_dir) = runtime_dir {
        let socket_dir = PathBuf::from(runtime_dir).join("aerocloud");
        Ok(socket_dir.join("socket"))
    } else {
        // Fallback: use real UID (audit fix GB-004: was using PID)
        // SAFETY: libc::getuid() takes no arguments and has no preconditions; it only returns the real user id used in the fallback socket path.
        let uid = unsafe { libc::getuid() };
        let socket_dir = PathBuf::from(format!("/tmp/aerocloud-{}", uid));
        Ok(socket_dir.join("socket"))
    }
}

/// Unix socket client handler: delegates to generic handler
#[cfg(unix)]
async fn handle_client(
    stream: tokio::net::UnixStream,
    conn_id: u32,
    shutdown_rx: broadcast::Receiver<()>,
) {
    let (reader, writer) = stream.into_split();
    handle_client_generic(reader, writer, conn_id, shutdown_rx).await;
}

#[cfg(unix)]
async fn notify_update(path: &Path) {
    // Placeholder for future push notification to connected clients.
    // Currently clients poll via RETRIEVE_FILE_STATUS.
    let _ = path;
}

#[cfg(windows)]
async fn notify_update(path: &Path) {
    // Update Windows Cloud Filter sync state for Explorer badges.
    if crate::windows_packaging::is_packaged() {
        let path_buf = path.to_path_buf();
        if let Some(state) = {
            let mut tracker = BADGE_TRACKER.write().unwrap_or_else(|p| p.into_inner());
            tracker.get_state(path)
        } {
            match tokio::task::spawn_blocking(move || {
                crate::cloud_filter_packaged::set_packaged_file_state(&path_buf, state)
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    warn!(
                        "Packaged Cloud Filter badge update failed for {:?}: {}",
                        path, e
                    )
                }
                Err(e) => warn!("Packaged Cloud Filter badge update task failed: {}", e),
            }
        }
        return;
    }
    if let Some(state) = {
        let mut tracker = BADGE_TRACKER.write().unwrap_or_else(|p| p.into_inner());
        tracker.get_state(path)
    } {
        if let Err(e) = crate::cloud_filter_badge::set_cloud_sync_state(path, state) {
            warn!("Cloud Filter badge update failed for {:?}: {}", path, e);
        }
    }
}

#[cfg(not(any(unix, windows)))]
async fn notify_update(_path: &Path) {
    // No-op on unsupported platforms
}

// ============================================================================
// GIO Emblem Support
// ============================================================================

// ============================================================================
// Shell Extension Installation
// ============================================================================

/// Install Nautilus/Nemo Python extensions (Linux only)
#[cfg(target_os = "linux")]
pub fn install_shell_extension() -> Result<String, String> {
    let home = std::env::var("HOME").map_err(|_| "HOME not set".to_string())?;
    let home_path = PathBuf::from(home);

    let nautilus_extension = include_str!("../resources/aerocloud_nautilus.py");
    let nemo_extension = include_str!("../resources/aerocloud_nemo.py");

    // Nautilus
    let nautilus_dir = home_path.join(".local/share/nautilus-python/extensions");
    std::fs::create_dir_all(&nautilus_dir)
        .map_err(|e| format!("Failed to create Nautilus dir: {}", e))?;

    let nautilus_file = nautilus_dir.join("aerocloud.py");
    std::fs::write(&nautilus_file, nautilus_extension)
        .map_err(|e| format!("Failed to write Nautilus extension: {}", e))?;

    // Set 0644 permissions (audit fix GB-011)
    let mut perms = std::fs::metadata(&nautilus_file)
        .map_err(|e| format!("metadata: {}", e))?
        .permissions();
    perms.set_mode(0o644);
    std::fs::set_permissions(&nautilus_file, perms).map_err(|e| format!("permissions: {}", e))?;

    // Nemo
    let nemo_dir = home_path.join(".local/share/nemo-python/extensions");
    std::fs::create_dir_all(&nemo_dir).map_err(|e| format!("Failed to create Nemo dir: {}", e))?;

    let nemo_file = nemo_dir.join("aerocloud.py");
    std::fs::write(&nemo_file, nemo_extension)
        .map_err(|e| format!("Failed to write Nemo extension: {}", e))?;

    let mut perms = std::fs::metadata(&nemo_file)
        .map_err(|e| format!("metadata: {}", e))?
        .permissions();
    perms.set_mode(0o644);
    std::fs::set_permissions(&nemo_file, perms).map_err(|e| format!("permissions: {}", e))?;

    // Install emblems
    install_emblems(&home_path)?;

    Ok("Shell extensions installed successfully! Click \"Restart File Manager\" below to activate badges, or restart it manually later.".to_string())
}

/// Install FinderSync extension guide (macOS)
#[cfg(target_os = "macos")]
pub fn install_shell_extension() -> Result<String, String> {
    Ok("FinderSync extension is bundled with AeroFTP. Enable it in System Settings > Extensions > Finder Extensions > AeroFTP Finder Sync. The extension communicates with AeroFTP via Unix socket to display sync status badges in Finder.".to_string())
}

#[cfg(windows)]
pub fn install_shell_extension() -> Result<String, String> {
    Ok("Sync badges are managed automatically via Windows Cloud Filter API. No manual installation needed.".to_string())
}

#[cfg(not(any(unix, windows)))]
pub fn install_shell_extension() -> Result<String, String> {
    Err("Shell extensions not supported on this platform".to_string())
}

/// Uninstall Nautilus/Nemo shell extensions (Linux only)
#[cfg(target_os = "linux")]
pub fn uninstall_shell_extension() -> Result<String, String> {
    let home = std::env::var("HOME").map_err(|_| "HOME not set".to_string())?;
    let home_path = PathBuf::from(home);

    let nautilus_file = home_path
        .join(".local/share/nautilus-python/extensions")
        .join("aerocloud.py");
    if nautilus_file.exists() {
        std::fs::remove_file(&nautilus_file)
            .map_err(|e| format!("Failed to remove Nautilus extension: {}", e))?;
    }

    let nemo_file = home_path
        .join(".local/share/nemo-python/extensions")
        .join("aerocloud.py");
    if nemo_file.exists() {
        std::fs::remove_file(&nemo_file)
            .map_err(|e| format!("Failed to remove Nemo extension: {}", e))?;
    }

    uninstall_emblems(&home_path)?;

    Ok(
        "Shell extensions removed. Click \"Restart File Manager\" below or restart it manually."
            .to_string(),
    )
}

/// Disable FinderSync extension guide (macOS)
#[cfg(target_os = "macos")]
pub fn uninstall_shell_extension() -> Result<String, String> {
    Ok("Disable AeroFTP Finder Sync in System Settings > Extensions > Finder Extensions. The extension will stop showing sync badges in Finder.".to_string())
}

#[cfg(windows)]
pub fn uninstall_shell_extension() -> Result<String, String> {
    if crate::windows_packaging::is_packaged() {
        crate::cloud_filter_packaged::unregister_all_packaged_roots()?;
    } else {
        crate::cloud_filter_badge::cleanup_all_roots()?;
    }
    Ok("Cloud Filter sync roots deregistered. Explorer badges removed.".to_string())
}

#[cfg(not(any(unix, windows)))]
pub fn uninstall_shell_extension() -> Result<String, String> {
    Err("Shell extensions not supported on this platform".to_string())
}

#[cfg(target_os = "linux")]
fn install_emblems(home_path: &Path) -> Result<(), String> {
    let emblem_dir = home_path.join(".local/share/icons/hicolor/scalable/emblems");
    std::fs::create_dir_all(&emblem_dir)
        .map_err(|e| format!("Failed to create emblem dir: {}", e))?;

    let emblems = [
        ("emblem-aerocloud-synced.svg", EMBLEM_SYNCED_SVG),
        ("emblem-aerocloud-syncing.svg", EMBLEM_SYNCING_SVG),
        ("emblem-aerocloud-error.svg", EMBLEM_ERROR_SVG),
        ("emblem-aerocloud-ignored.svg", EMBLEM_IGNORED_SVG),
        ("emblem-aerocloud-conflict.svg", EMBLEM_CONFLICT_SVG),
        ("emblem-aerocloud-new.svg", EMBLEM_NEW_SVG),
    ];

    for (filename, content) in &emblems {
        let emblem_file = emblem_dir.join(filename);
        std::fs::write(&emblem_file, content)
            .map_err(|e| format!("Failed to write emblem {}: {}", filename, e))?;
    }

    let _ = std::process::Command::new("gtk-update-icon-cache")
        .arg(home_path.join(".local/share/icons/hicolor"))
        .output();

    Ok(())
}

#[cfg(target_os = "linux")]
fn uninstall_emblems(home_path: &Path) -> Result<(), String> {
    let emblem_dir = home_path.join(".local/share/icons/hicolor/scalable/emblems");

    let emblems = [
        "emblem-aerocloud-synced.svg",
        "emblem-aerocloud-syncing.svg",
        "emblem-aerocloud-error.svg",
        "emblem-aerocloud-ignored.svg",
        "emblem-aerocloud-conflict.svg",
        "emblem-aerocloud-new.svg",
    ];

    for filename in &emblems {
        let emblem_file = emblem_dir.join(filename);
        if emblem_file.exists() {
            std::fs::remove_file(&emblem_file)
                .map_err(|e| format!("Failed to remove emblem {}: {}", filename, e))?;
        }
    }

    let _ = std::process::Command::new("gtk-update-icon-cache")
        .arg(home_path.join(".local/share/icons/hicolor"))
        .output();

    Ok(())
}

// Emblem SVG content (minimal 16x16 icons): Linux GIO only
#[cfg(target_os = "linux")]
const EMBLEM_SYNCED_SVG: &str = r##"<?xml version="1.0" encoding="UTF-8"?>
<svg width="16" height="16" version="1.1" xmlns="http://www.w3.org/2000/svg">
  <circle cx="8" cy="8" r="6" fill="#10b981"/>
  <path d="M5 8 L7 10 L11 6" stroke="white" stroke-width="2" fill="none"/>
</svg>"##;

#[cfg(target_os = "linux")]
const EMBLEM_SYNCING_SVG: &str = r##"<?xml version="1.0" encoding="UTF-8"?>
<svg width="16" height="16" version="1.1" xmlns="http://www.w3.org/2000/svg">
  <circle cx="8" cy="8" r="6" fill="#3b82f6"/>
  <path d="M8 4 L8 8 L11 8" stroke="white" stroke-width="2" fill="none"/>
</svg>"##;

#[cfg(target_os = "linux")]
const EMBLEM_ERROR_SVG: &str = r##"<?xml version="1.0" encoding="UTF-8"?>
<svg width="16" height="16" version="1.1" xmlns="http://www.w3.org/2000/svg">
  <circle cx="8" cy="8" r="6" fill="#ef4444"/>
  <path d="M6 6 L10 10 M10 6 L6 10" stroke="white" stroke-width="2"/>
</svg>"##;

#[cfg(target_os = "linux")]
const EMBLEM_IGNORED_SVG: &str = r##"<?xml version="1.0" encoding="UTF-8"?>
<svg width="16" height="16" version="1.1" xmlns="http://www.w3.org/2000/svg">
  <circle cx="8" cy="8" r="6" fill="#6b7280"/>
  <path d="M6 8 L10 8" stroke="white" stroke-width="2"/>
</svg>"##;

#[cfg(target_os = "linux")]
const EMBLEM_CONFLICT_SVG: &str = r##"<?xml version="1.0" encoding="UTF-8"?>
<svg width="16" height="16" version="1.1" xmlns="http://www.w3.org/2000/svg">
  <circle cx="8" cy="8" r="6" fill="#f59e0b"/>
  <path d="M8 5 L8 9 M8 11 L8 12" stroke="white" stroke-width="2"/>
</svg>"##;

#[cfg(target_os = "linux")]
const EMBLEM_NEW_SVG: &str = r##"<?xml version="1.0" encoding="UTF-8"?>
<svg width="16" height="16" version="1.1" xmlns="http://www.w3.org/2000/svg">
  <circle cx="8" cy="8" r="6" fill="#8b5cf6"/>
  <path d="M8 5 L8 11 M5 8 L11 8" stroke="white" stroke-width="2"/>
</svg>"##;

// ============================================================================
// Tauri Commands
// ============================================================================

#[tauri::command]
pub async fn install_shell_extension_cmd() -> Result<String, String> {
    install_shell_extension()
}

#[tauri::command]
pub async fn uninstall_shell_extension_cmd() -> Result<String, String> {
    uninstall_shell_extension()
}

/// Gracefully restart the user's file manager (Nautilus/Nemo) to pick up extension changes.
/// Uses `nautilus -q` / `nemo -q` which ask Nautilus/Nemo to quit cleanly
/// (the desktop environment auto-restarts them when a folder is opened).
#[cfg(target_os = "linux")]
#[tauri::command]
pub async fn restart_file_manager_cmd() -> Result<String, String> {
    let mut restarted = Vec::new();

    // Try Nautilus (GNOME)
    if std::process::Command::new("nautilus")
        .arg("-q")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok()
    {
        restarted.push("Nautilus");
    }

    // Try Nemo (Cinnamon)
    if std::process::Command::new("nemo")
        .arg("-q")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok()
    {
        restarted.push("Nemo");
    }

    if restarted.is_empty() {
        Ok("No file manager found to restart. Open a folder to load the extensions.".to_string())
    } else {
        Ok(format!(
            "{} restarted. Open a folder to see the badges!",
            restarted.join(" & ")
        ))
    }
}

/// Restart Finder to reload FinderSync extension.
/// `killall Finder` is the standard macOS way to restart Finder (it auto-relaunches).
#[cfg(target_os = "macos")]
#[tauri::command]
pub async fn restart_file_manager_cmd() -> Result<String, String> {
    let status = std::process::Command::new("killall")
        .arg("Finder")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();

    match status {
        Ok(s) if s.success() => {
            Ok("Finder restarted. FinderSync extension will reload automatically.".to_string())
        }
        _ => Ok(
            "Could not restart Finder. Open a Finder window to reload the extension.".to_string(),
        ),
    }
}

/// Refresh Windows Explorer shell to pick up badge changes via SHChangeNotify.
#[cfg(windows)]
#[tauri::command]
pub async fn restart_file_manager_cmd() -> Result<String, String> {
    use windows::Win32::UI::Shell::SHChangeNotify;
    use windows::Win32::UI::Shell::SHCNE_ASSOCCHANGED;
    use windows::Win32::UI::Shell::SHCNF_IDLIST;

    // SAFETY: SHCNE_ASSOCCHANGED accepts null item pointers with SHCNF_IDLIST; None/None refreshes associations without reading any item.
    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
    }

    Ok("Explorer refreshed. Sync badges will update automatically.".to_string())
}

#[cfg(not(any(unix, windows)))]
#[tauri::command]
pub async fn restart_file_manager_cmd() -> Result<String, String> {
    Err("File manager restart not supported on this platform".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Requested 275: every path of a sync folder without a state of its own
    /// read `OK`, a link that was never copied and the folder around it too.
    #[test]
    fn no_green_emblem_on_what_was_left_out_nor_on_the_folder_around_it() {
        let root = PathBuf::from("/cloud");
        let mut tracker = SyncStateTracker::new();
        tracker.add_sync_root(root.clone());
        assert_eq!(tracker.status_of(&root), "OK", "setup: nothing left out");
        tracker.set_left_out(
            None,
            &root,
            HashMap::from([(root.join("album/link"), true)]),
        );
        for (path, status) in [
            ("", "NOP"),
            ("album", "NOP"),
            ("album/link", "IGNORE"),
            ("album/link/inside.txt", "IGNORE"),
            ("album/photo.jpg", "OK"),
            ("album/link-2", "OK"),
        ] {
            assert_eq!(tracker.status_of(&root.join(path)), status, "{path:?}");
        }
        // A state that is not the green one says more: it stays.
        tracker.set_state(root.clone(), SyncBadgeState::Error);
        assert_eq!(tracker.status_of(&root), "ERROR");
        assert_eq!(tracker.status_of(Path::new("/elsewhere")), "NOP");
    }

    /// Two pairs may sync one folder: a scan of one that left nothing out does
    /// not make green what the other left out, and a pair that is gone does
    /// not hold the green back.
    #[test]
    fn what_a_pair_left_out_outlasts_the_scan_of_another_pair_of_the_folder() {
        let root = PathBuf::from("/cloud");
        let mut tracker = SyncStateTracker::new();
        tracker.add_sync_root(root.clone());
        let twice = root.join("album/twice.txt");
        let left = || HashMap::from([(twice.clone(), false)]);
        let pair = |id: &str| crate::cloud_pairs::CloudPathPair {
            id: id.to_string(),
            local_path: root.clone(),
            ..crate::cloud_pairs::CloudPathPair::from_legacy(&Default::default())
        };
        let album = root.join("album");
        tracker.set_left_out(Some("one"), &root, left());
        tracker.set_left_out(Some("two"), &root, HashMap::new());
        assert_eq!(tracker.status_of(&album), "NOP", "the scan of the other");
        tracker.keep_left_out_of(&[pair("one"), pair("two")]);
        assert_eq!(tracker.status_of(&twice), "IGNORE", "both are still there");
        tracker.set_left_out(Some("one"), &root, HashMap::new());
        assert_eq!(
            tracker.status_of(&album),
            "OK",
            "its own scan found it whole"
        );

        tracker.set_left_out(Some("one"), &root, left());
        tracker.keep_left_out_of(&[pair("two")]);
        assert_eq!(tracker.status_of(&album), "OK", "its pair is gone");

        tracker.set_left_out(None, &root, left());
        tracker.keep_left_out_of(&[]);
        assert_eq!(tracker.status_of(&album), "NOP", "no pairs: the main one");
        tracker.keep_left_out_of(&[pair("one")]);
        assert_eq!(tracker.status_of(&album), "OK", "pairs sync in its place");
    }

    /// An old link flag cannot exclude the file now at that path.
    #[test]
    fn a_regular_replacement_of_a_link_is_pending() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("item");
        let mut tracker = SyncStateTracker::new();
        tracker.set_left_out(None, root.path(), HashMap::from([(file.clone(), true)]));
        std::fs::write(&file, b"new").unwrap();
        assert_eq!(tracker.left_out_but_links(), [file]);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_not_among_what_is_left_to_mark() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let link = root.join("album/link");
        std::fs::create_dir(root.join("album")).unwrap();
        std::os::unix::fs::symlink("missing", &link).unwrap();
        let mut tracker = SyncStateTracker::new();
        tracker.set_left_out(
            None,
            &root,
            HashMap::from([
                (root.join("album/link"), true),
                (root.join("papers/twice.txt"), false),
            ]),
        );
        assert_eq!(
            tracker.left_out_but_links(),
            [root.join("papers/twice.txt")]
        );
        std::fs::remove_file(&link).unwrap();
        std::fs::write(&link, b"file").unwrap();
        assert!(tracker.left_out_but_links().contains(&link));
    }

    /// A pair that is off, and moved to another folder, never scans the old
    /// one again: what it left out there does not keep the emblem of the pair
    /// that still syncs it.
    #[test]
    fn a_pair_moved_to_another_folder_takes_what_it_left_out_with_it() {
        let root = PathBuf::from("/cloud");
        let mut tracker = SyncStateTracker::new();
        tracker.add_sync_root(root.clone());
        let twice = root.join("twice.txt");
        let left = || HashMap::from([(twice.clone(), false)]);
        let pair = |id: &str, folder: &str| crate::cloud_pairs::CloudPathPair {
            id: id.to_string(),
            local_path: folder.into(),
            enabled: false,
            ..crate::cloud_pairs::CloudPathPair::from_legacy(&Default::default())
        };
        tracker.set_left_out(Some("one"), &root, left());
        tracker.keep_left_out_of(&[pair("one", "/cloud"), pair("two", "/cloud")]);
        assert_eq!(tracker.status_of(&twice), "IGNORE", "not moved: it stays");
        tracker.keep_left_out_of(&[pair("one", "/elsewhere"), pair("two", "/cloud")]);
        assert_eq!(tracker.status_of(&twice), "OK");
        assert_eq!(tracker.status_of(&root), "OK");

        // A pass on the new folder does not bring the old one's back.
        tracker.set_left_out(Some("one"), &root, left());
        let new = PathBuf::from("/elsewhere");
        let link = HashMap::from([(new.join("link"), true)]);
        tracker.add_left_out(Some("one"), &new, link);
        assert_eq!(tracker.status_of(&twice), "OK");
    }
}

#[cfg(test)]
mod stop_tests {
    use super::*;

    /// A stop waits for the commit in progress, and that commit is told of the
    /// stop while it still holds the lock, so it can end at its next file.
    #[test]
    fn a_commit_in_progress_learns_of_a_stop() {
        // The stops of the tests are counted in one place, and they take turns.
        let _serial = crate::background_sync_quit_guard_tests::TEST_SERIALIZE.blocking_lock();
        let epoch = crate::note_background_sync_stop();
        assert!(
            !packaged_commit_is_stopped(Some(epoch)),
            "setup: no stop yet"
        );
        let guard = PACKAGED_BADGE_COMMIT_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let stop = std::thread::spawn(crate::note_background_sync_stop);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !packaged_commit_is_stopped(Some(epoch)) {
            assert!(
                std::time::Instant::now() < deadline,
                "the commit never learns of the stop"
            );
            std::thread::yield_now();
        }
        assert!(!stop.is_finished(), "the stop still waits for the commit");
        drop(guard);
        stop.join().unwrap();
    }
}
