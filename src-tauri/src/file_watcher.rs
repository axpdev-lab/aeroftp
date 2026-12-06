// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// AeroSync Filesystem Watcher
// Dropbox-style real-time change detection using notify 9 + notify-debouncer-full 0.8
// Replaces dead watcher.rs (226 lines) with production-grade implementation

#[cfg(test)]
use notify::event::{CreateKind, RemoveKind};
use notify::event::{ModifyKind, RenameMode};
use notify::{
    Config, EventKind, EventKindMask, PollWatcher, RecommendedWatcher, RecursiveMode, Watcher,
};
use notify_debouncer_full::{new_debouncer_opt, DebounceEventResult, Debouncer, RecommendedCache};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{error, info, warn};

/// Cumulative count of `try_send` drops, throttled to one log line per
/// `WATCHER_DROP_LOG_INTERVAL` drops to avoid log spam under burst load.
static WATCHER_DROP_COUNT: AtomicU64 = AtomicU64::new(0);
const WATCHER_DROP_LOG_INTERVAL: u64 = 100;

fn record_watcher_drop(source: &'static str, err: impl std::fmt::Display) {
    let n = WATCHER_DROP_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    if n == 1 || n.is_multiple_of(WATCHER_DROP_LOG_INTERVAL) {
        warn!(
            "Watcher channel saturated at {} (total drops={}, last error={})",
            source, n, err
        );
    }
}

// ---------------------------------------------------------------------------
// Configuration constants
// ---------------------------------------------------------------------------

/// Debounce quiet period: events are batched until no new events arrive for this duration
const DEBOUNCE_TIMEOUT: Duration = Duration::from_millis(1500);

/// Tick rate for the debouncer's internal polling loop
const DEBOUNCE_TICK_RATE: Duration = Duration::from_millis(250);

/// Poll interval for PollWatcher fallback (used on network filesystems)
const POLL_INTERVAL: Duration = Duration::from_secs(5);

/// inotify subdirectory threshold: warn and consider PollWatcher fallback
const INOTIFY_SUBDIR_THRESHOLD: usize = 8000;

/// Health heartbeat timeout: if no events or heartbeats for this duration, consider unhealthy
#[allow(dead_code)] // Used by status() method
const HEALTH_TIMEOUT: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// Watcher operating mode
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum WatcherMode {
    /// Native OS watcher (inotify/FSEvents/ReadDirectoryChangesW) with debouncer
    Native,
    /// Poll-based watcher (for network filesystems, NFS, CIFS)
    Poll,
    /// Automatic: try native first, fall back to poll if issues detected
    #[default]
    Auto,
}

/// Current watcher health status
#[allow(dead_code)] // Used by status() method and Tauri command
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatcherStatus {
    /// Whether the watcher is currently running
    pub running: bool,
    /// Active watcher mode
    pub mode: WatcherMode,
    /// Path being watched
    pub watched_path: Option<String>,
    /// Number of events received since start
    pub events_received: u64,
    /// Last event timestamp (ISO 8601)
    pub last_event_at: Option<String>,
    /// Whether watcher is considered healthy
    pub healthy: bool,
    /// Warning message (e.g., inotify limit approaching)
    pub warning: Option<String>,
}

impl Default for WatcherStatus {
    fn default() -> Self {
        Self {
            running: false,
            mode: WatcherMode::Auto,
            watched_path: None,
            events_received: 0,
            last_event_at: None,
            healthy: true,
            warning: None,
        }
    }
}

/// A filesystem change event (our internal representation)
#[derive(Debug, Clone)]
pub struct WatcherEvent {
    /// Paths that changed
    pub paths: Vec<PathBuf>,
    /// Renames the debouncer matched up, as `(from, to)`, both inside the
    /// watched tree. Both paths are in `paths` too: a consumer that does not
    /// read renames still sees a removal and a creation.
    pub renames: Vec<(PathBuf, PathBuf)>,
    /// The watcher lost track of the tree (the kernel's event queue
    /// overflowed, or it could not watch part of the tree): `paths` is not
    /// everything that changed, and only a full scan sees the rest.
    pub overflow: bool,
    /// Kind of change
    #[allow(dead_code)] // Populated but not yet consumed; will be used by sync engine
    pub kind: WatcherEventKind,
}

/// Simplified event kind for sync engine consumption
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WatcherEventKind {
    Created,
    Modified,
    Removed,
    Renamed,
    Other,
}

impl WatcherEventKind {
    fn from_notify(kind: &EventKind) -> Self {
        match kind {
            EventKind::Create(_) => Self::Created,
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => Self::Renamed,
            EventKind::Modify(_) => Self::Modified,
            EventKind::Remove(_) => Self::Removed,
            _ => Self::Other,
        }
    }
}

// ---------------------------------------------------------------------------
// Exclude patterns: reusable filter for watcher events
// ---------------------------------------------------------------------------

/// Suffix patterns to exclude from watcher events (temp files, editor saves)
const EXCLUDE_SUFFIXES: &[&str] = &[
    "~",
    ".swp",
    ".swo",
    ".swn",
    ".tmp",
    ".bak",
    ".crdownload",
    ".part",
    ".partial",
];

/// Exact filename matches to exclude (OS metadata files)
const EXCLUDE_EXACT: &[&str] = &["Thumbs.db", "desktop.ini"];

/// Known non-content hidden files/directories to exclude.
/// User dotfiles like .env, .dockerignore, .editorconfig, .htaccess are NOT excluded.
const EXCLUDED_HIDDEN: &[&str] = &[
    ".git",
    ".svn",
    ".hg",
    ".bzr", // VCS
    ".DS_Store",
    ".Spotlight-V100", // macOS
    ".Trashes",
    ".fseventsd",  // macOS
    ".Trash-1000", // Linux trash
    ".cache",
    ".local", // XDG caches
    ".npm",
    ".yarn",
    ".pnpm-store", // package managers
    "__pycache__",
    ".pytest_cache", // Python
    ".aerosync-tmp", // AeroSync temp
    ".aeroversions", // AeroCloud file versioning
];

/// Check if a path should be excluded from sync based on common patterns.
/// This is a quick pre-filter before the full sync exclude list is consulted.
///
/// Only excludes specific known non-content items. User dotfiles like `.env`,
/// `.dockerignore`, `.editorconfig`, `.htaccess` are preserved.
pub fn should_exclude_path(path: &Path) -> bool {
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        if crate::sync_exclude::is_vault_sync_artifact(name) {
            return true;
        }
        // Check suffix patterns (temp/editor files)
        for suffix in EXCLUDE_SUFFIXES {
            if name.ends_with(suffix) {
                return true;
            }
        }

        // Check exact filename matches (OS metadata)
        for exact in EXCLUDE_EXACT {
            if name == *exact {
                return true;
            }
        }

        // Check against known non-content hidden dirs/files (blacklist approach)
        for excluded in EXCLUDED_HIDDEN {
            if name == *excluded {
                return true;
            }
        }
    }

    // Check path components for VCS directories and download staging
    if path.parent().is_some_and(|parent| {
        parent.components().any(|component| {
            crate::providers::atomic_write::is_download_staging_name(component.as_os_str())
        })
    }) || path
        .file_name()
        .is_some_and(crate::providers::atomic_write::is_download_staging_name)
        && path.symlink_metadata().is_ok_and(|meta| meta.is_dir())
    {
        return true;
    }
    for component in path.components() {
        if let Some(s) = component.as_os_str().to_str() {
            if s == ".git" || s == ".svn" || s == ".hg" || s == ".bzr" {
                return true;
            }
            // A vault artifact folder (repack staging, extraction and strip
            // scratch) hides every write inside it, as the sync rule does.
            if crate::sync_exclude::is_vault_sync_artifact(s) {
                return true;
            }
        }
    }

    false
}

/// What one debounced batch says changed: the unique paths, the renames the
/// debouncer matched up, and whether the kernel asked for a rescan.
#[derive(Debug, Default, PartialEq)]
struct BatchChanges {
    paths: Vec<PathBuf>,
    renames: Vec<(PathBuf, PathBuf)>,
    overflow: bool,
}

/// Collect the changes of a debounced batch. A rename is kept as a pair only
/// when neither side is a path the quick filter drops (an editor's `x.tmp`
/// renamed over `x` is a write of `x`, not a rename of a synced file). A
/// rescan event carries no path: it says the kernel dropped events, which the
/// batch reports as `overflow` instead of losing.
fn collect_changes<'a>(events: impl IntoIterator<Item = &'a notify::Event>) -> BatchChanges {
    let mut seen = HashSet::new();
    let mut changes = BatchChanges::default();

    for event in events {
        if event.need_rescan() {
            changes.overflow = true;
        }
        if let (EventKind::Modify(ModifyKind::Name(RenameMode::Both)), [from, to]) =
            (&event.kind, event.paths.as_slice())
        {
            if !should_exclude_path(from) && !should_exclude_path(to) {
                changes.renames.push((from.clone(), to.clone()));
            }
        }
        for path in &event.paths {
            if is_download_stage_event(&event.kind, path) {
                continue;
            }
            if !should_exclude_path(path) && seen.insert(path.clone()) {
                changes.paths.push(path.clone());
            }
        }
    }

    changes
}

/// Whether an event is about a download stage folder itself (what it holds
/// is already dropped through its parent). [`should_exclude_path`] can only
/// tell a stage from a file of the same name while the folder exists, and a
/// stage is often created and removed inside one debounce window, so its
/// events arrive after it is gone. The event kind says it when the backend
/// knows (inotify and FSEvents report folders as such): a folder is a stage,
/// a file with the reserved prefix is reported. A backend that does not say
/// (`Any`, as on Windows) falls back to the path, and a name with the
/// reserved prefix that no longer exists is taken for a stage.
fn is_download_stage_event(kind: &EventKind, path: &Path) -> bool {
    if !path
        .file_name()
        .is_some_and(crate::providers::atomic_write::is_download_staging_name)
    {
        return false;
    }
    match kind {
        EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder) => true,
        EventKind::Create(CreateKind::File) | EventKind::Remove(RemoveKind::File) => false,
        _ => match path.symlink_metadata() {
            Ok(meta) => meta.is_dir(),
            Err(_) => true,
        },
    }
}

/// Whether a watcher error means events were lost. A path that vanished
/// before it could be watched (a temporary folder) loses nothing: its own
/// removal is reported. Reaching the watch limit, or an error the backend
/// does not explain, leaves part of the tree unwatched.
fn error_loses_events(error: &notify::Error) -> bool {
    match &error.kind {
        notify::ErrorKind::PathNotFound | notify::ErrorKind::WatchNotFound => false,
        notify::ErrorKind::Io(io) => io.kind() != std::io::ErrorKind::NotFound,
        notify::ErrorKind::Generic(_)
        | notify::ErrorKind::InvalidConfig(_)
        | notify::ErrorKind::MaxFilesWatch
        | notify::ErrorKind::WatchStartFailed => true,
        // `ErrorKind` is non-exhaustive: a kind added later is not explained,
        // so it counts as lost events and the consumer rescans.
        _ => true,
    }
}

/// The debouncer settings of the native watcher. The tick never exceeds the
/// quiet period, which the debouncer refuses (a 100 ms debounce would fail to
/// start with the 250 ms default tick). The backend reports the core kinds
/// plus a close after a write: a program that writes through a memory map
/// produces nothing else, while an open or a read-only close changes nothing.
/// notify-debouncer-full 0.8 drops every access kind by default.
fn debouncer_config(timeout: Duration) -> notify_debouncer_full::Config {
    notify_debouncer_full::Config::default()
        .with_timeout(timeout)
        .with_tick_rate(DEBOUNCE_TICK_RATE.min(timeout))
        .with_notify_config(
            Config::default().with_event_kinds(EventKindMask::CORE | EventKindMask::ACCESS_CLOSE),
        )
}

// ---------------------------------------------------------------------------
// inotify limit detection (Linux only)
// ---------------------------------------------------------------------------

/// Count subdirectories under a path (non-recursive depth limit for safety)
fn count_subdirectories(path: &Path) -> usize {
    walkdir::WalkDir::new(path)
        .min_depth(1)
        .max_depth(20) // Safety limit
        .follow_links(false) // Never follow symlinks: prevents escape from sync root
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_dir())
        .take(20_000) // Early exit: stop counting after threshold to prevent DoS
        .count()
}

/// Check if the path has too many subdirectories for inotify
/// Returns (count, should_warn, should_fallback_to_poll)
pub fn check_inotify_capacity(path: &Path) -> (usize, bool, bool) {
    let count = count_subdirectories(path);
    let should_warn = count > INOTIFY_SUBDIR_THRESHOLD / 2; // Warn at 50%
    let should_fallback = count > INOTIFY_SUBDIR_THRESHOLD;
    (count, should_warn, should_fallback)
}

// ---------------------------------------------------------------------------
// FileWatcher
// ---------------------------------------------------------------------------

/// AeroSync filesystem watcher with debouncing and health monitoring.
///
/// Uses `notify-debouncer-full` for event batching and deduplication.
/// Supports automatic fallback from native OS watcher to PollWatcher
/// when network filesystems or inotify limits are detected.
pub struct FileWatcher {
    /// Sender to push watcher events to the async sync engine
    event_tx: mpsc::Sender<WatcherEvent>,
    /// Native debounced watcher (if using native mode)
    native_watcher: Option<Debouncer<RecommendedWatcher, RecommendedCache>>,
    /// Poll-based watcher (if using poll mode)
    poll_watcher: Option<PollWatcher>,
    /// Currently watched path
    watched_path: Option<PathBuf>,
    /// Active mode
    mode: WatcherMode,
    /// Event counter
    events_received: Arc<std::sync::atomic::AtomicU64>,
    /// Last event time
    last_event_at: Arc<std::sync::Mutex<Option<Instant>>>,
    /// Running flag
    running: Arc<AtomicBool>,
    /// Debounce quiet period for the native debouncer (configurable via
    /// `with_debounce_ms`; defaults to `DEBOUNCE_TIMEOUT`).
    debounce_timeout: Duration,
    /// Set when an event could not be delivered (the channel was full) or the
    /// backend reported an error that loses events. The consumer reads and
    /// clears it: what was dropped is unknown, so it needs a full scan.
    lost_events: Arc<AtomicBool>,
}

impl FileWatcher {
    /// Create a new FileWatcher with the given event channel sender.
    ///
    /// The receiver end should be consumed by the sync engine's
    /// `tokio::select!` loop to trigger incremental syncs.
    pub fn new(event_tx: mpsc::Sender<WatcherEvent>) -> Self {
        Self {
            event_tx,
            native_watcher: None,
            poll_watcher: None,
            watched_path: None,
            mode: WatcherMode::Auto,
            events_received: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            last_event_at: Arc::new(std::sync::Mutex::new(None)),
            running: Arc::new(AtomicBool::new(false)),
            debounce_timeout: DEBOUNCE_TIMEOUT,
            lost_events: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The flag this watcher sets when it loses events (see `lost_events`).
    /// Shared, so the consumer can poll it while the watcher runs.
    pub fn lost_events(&self) -> Arc<AtomicBool> {
        self.lost_events.clone()
    }

    /// Override the native debouncer's quiet period. Clamped to [100, 60000] ms.
    /// Takes effect at the next `start()`.
    pub fn with_debounce_ms(mut self, ms: u64) -> Self {
        self.debounce_timeout = Duration::from_millis(ms.clamp(100, 60_000));
        self
    }

    /// Start watching a directory.
    ///
    /// In `Auto` mode, checks inotify capacity on Linux and falls back
    /// to PollWatcher if the directory tree is too large.
    pub fn start(&mut self, path: &Path, mode: WatcherMode) -> Result<(), String> {
        // Stop any existing watcher
        self.stop();

        let resolved_mode = match mode {
            WatcherMode::Auto => {
                #[cfg(target_os = "linux")]
                {
                    let (count, should_warn, should_fallback) = check_inotify_capacity(path);
                    if should_fallback {
                        warn!(
                            "Directory has {} subdirectories (threshold: {}), using PollWatcher",
                            count, INOTIFY_SUBDIR_THRESHOLD
                        );
                        WatcherMode::Poll
                    } else {
                        if should_warn {
                            warn!(
                                "Directory has {} subdirectories, approaching inotify limit",
                                count
                            );
                        }
                        WatcherMode::Native
                    }
                }
                #[cfg(not(target_os = "linux"))]
                {
                    WatcherMode::Native
                }
            }
            other => other,
        };

        match resolved_mode {
            WatcherMode::Native | WatcherMode::Auto => self.start_native(path),
            WatcherMode::Poll => self.start_poll(path),
        }?;

        self.watched_path = Some(path.to_path_buf());
        self.mode = resolved_mode;
        self.running.store(true, Ordering::SeqCst);

        info!(
            "FileWatcher started on {:?} in {:?} mode",
            path, resolved_mode
        );
        Ok(())
    }

    /// Start native debounced watcher
    fn start_native(&mut self, path: &Path) -> Result<(), String> {
        let tx = self.event_tx.clone();
        let events_received = self.events_received.clone();
        let last_event_at = self.last_event_at.clone();

        let lost_events = self.lost_events.clone();
        let debounce_timeout = self.debounce_timeout;
        let mut debouncer = new_debouncer_opt::<_, RecommendedWatcher, RecommendedCache>(
            debouncer_config(debounce_timeout),
            move |result: DebounceEventResult| {
                match result {
                    Ok(events) => {
                        let BatchChanges {
                            paths,
                            renames,
                            overflow,
                        } = collect_changes(events.iter().map(|e| &e.event));
                        if paths.is_empty() && !overflow {
                            return;
                        }

                        // Determine primary event kind from first event
                        let kind = events
                            .first()
                            .map(|e| WatcherEventKind::from_notify(&e.event.kind))
                            .unwrap_or(WatcherEventKind::Other);

                        let event = WatcherEvent {
                            paths,
                            renames,
                            overflow,
                            kind,
                        };

                        events_received.fetch_add(1, Ordering::Relaxed);
                        if let Ok(mut guard) = last_event_at.lock() {
                            *guard = Some(Instant::now());
                        }

                        // Non-blocking send: a full channel drops the event,
                        // and the flag tells the consumer something was lost.
                        if let Err(e) = tx.try_send(event) {
                            lost_events.store(true, Ordering::SeqCst);
                            record_watcher_drop("debounced", e);
                        }
                    }
                    Err(errors) => {
                        for e in errors {
                            error!("Watcher error: {:?}", e);
                            if error_loses_events(&e) {
                                lost_events.store(true, Ordering::SeqCst);
                            }
                        }
                    }
                }
            },
            RecommendedCache::new(),
        )
        .map_err(|e| format!("Failed to create debounced watcher: {}", e))?;

        debouncer
            .watch(path, RecursiveMode::Recursive)
            .map_err(|e| format!("Failed to watch path {:?}: {}", path, e))?;

        self.native_watcher = Some(debouncer);
        Ok(())
    }

    /// Start poll-based watcher (fallback for network filesystems)
    fn start_poll(&mut self, path: &Path) -> Result<(), String> {
        let tx = self.event_tx.clone();
        let events_received = self.events_received.clone();
        let last_event_at = self.last_event_at.clone();

        let lost_events = self.lost_events.clone();
        let config = Config::default().with_poll_interval(POLL_INTERVAL);

        let mut watcher = PollWatcher::new(
            move |result: Result<notify::Event, notify::Error>| match result {
                Ok(event) => {
                    let BatchChanges {
                        paths,
                        renames,
                        overflow,
                    } = collect_changes(std::iter::once(&event));

                    if paths.is_empty() && !overflow {
                        return;
                    }

                    let kind = WatcherEventKind::from_notify(&event.kind);
                    let watcher_event = WatcherEvent {
                        paths,
                        renames,
                        overflow,
                        kind,
                    };

                    events_received.fetch_add(1, Ordering::Relaxed);
                    if let Ok(mut guard) = last_event_at.lock() {
                        *guard = Some(Instant::now());
                    }

                    if let Err(e) = tx.try_send(watcher_event) {
                        lost_events.store(true, Ordering::SeqCst);
                        record_watcher_drop("poll", e);
                    }
                }
                Err(e) => {
                    error!("Poll watcher error: {:?}", e);
                    if error_loses_events(&e) {
                        lost_events.store(true, Ordering::SeqCst);
                    }
                }
            },
            config,
        )
        .map_err(|e| format!("Failed to create poll watcher: {}", e))?;

        watcher
            .watch(path, RecursiveMode::Recursive)
            .map_err(|e| format!("Failed to poll-watch path {:?}: {}", path, e))?;

        self.poll_watcher = Some(watcher);
        Ok(())
    }

    /// Stop watching
    pub fn stop(&mut self) {
        if let Some(debouncer) = self.native_watcher.take() {
            debouncer.stop_nonblocking();
            info!("Native watcher stopped");
        }

        if let Some(mut watcher) = self.poll_watcher.take() {
            if let Some(path) = &self.watched_path {
                let _ = watcher.unwatch(path);
            }
            info!("Poll watcher stopped");
        }

        self.running.store(false, Ordering::SeqCst);
        self.watched_path = None;
    }

    /// Get current watcher status for UI display
    #[allow(dead_code)] // Used in unit tests and Tauri command
    pub fn status(&self) -> WatcherStatus {
        let last_event_str = self.last_event_at.lock().ok().and_then(|guard| {
            guard.map(|instant| {
                let elapsed = instant.elapsed();
                format!("{}s ago", elapsed.as_secs())
            })
        });

        let healthy = if self.running.load(Ordering::SeqCst) {
            // Healthy if we've received events recently or just started
            self.last_event_at
                .lock()
                .ok()
                .and_then(|guard| guard.map(|i| i.elapsed() < HEALTH_TIMEOUT))
                .unwrap_or(true) // Healthy if never received events (just started)
        } else {
            false
        };

        WatcherStatus {
            running: self.running.load(Ordering::SeqCst),
            mode: self.mode,
            watched_path: self.watched_path.as_ref().map(|p| p.display().to_string()),
            events_received: self.events_received.load(Ordering::Relaxed),
            last_event_at: last_event_str,
            healthy,
            warning: None,
        }
    }

    /// Check if the watcher is currently running
    #[allow(dead_code)] // Used in unit tests
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }
}

impl Drop for FileWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit425_watcher_ignores_destination_probe_descendants() {
        assert!(should_exclude_path(Path::new(
            "/sync/.aeroftp-name-probe-Ab12/CASE"
        )));
        assert!(!should_exclude_path(Path::new("/sync/photos/café.txt")));
    }

    #[test]
    fn test_should_exclude_git() {
        assert!(should_exclude_path(Path::new("/project/.git/objects/abc")));
        assert!(should_exclude_path(Path::new(".git")));
    }

    #[test]
    fn test_should_exclude_temp_files() {
        assert!(should_exclude_path(Path::new("document.swp")));
        assert!(should_exclude_path(Path::new("file.tmp")));
        assert!(should_exclude_path(Path::new("backup.bak")));
        assert!(should_exclude_path(Path::new("download.crdownload")));
        assert!(should_exclude_path(Path::new("file.partial")));
    }

    #[test]
    fn test_should_exclude_os_files() {
        assert!(should_exclude_path(Path::new(".DS_Store")));
        assert!(should_exclude_path(Path::new("Thumbs.db")));
        assert!(should_exclude_path(Path::new("desktop.ini")));
    }

    #[test]
    fn test_should_not_exclude_normal_files() {
        assert!(!should_exclude_path(Path::new("document.txt")));
        assert!(!should_exclude_path(Path::new("photo.jpg")));
        assert!(!should_exclude_path(Path::new("src/main.rs")));
        assert!(!should_exclude_path(Path::new("Cargo.toml")));
    }

    #[test]
    fn test_should_not_exclude_aerosync_files() {
        assert!(!should_exclude_path(Path::new(".aerosync")));
        assert!(!should_exclude_path(Path::new(".aeroagent")));
    }

    #[test]
    fn test_should_exclude_known_hidden_dirs() {
        // Known non-content hidden items are excluded
        assert!(should_exclude_path(Path::new(".cache")));
        assert!(should_exclude_path(Path::new(".npm")));
        assert!(should_exclude_path(Path::new(".Trash-1000")));
        assert!(should_exclude_path(Path::new("__pycache__")));
        assert!(should_exclude_path(Path::new(".bzr")));
    }

    #[test]
    fn test_should_not_exclude_user_dotfiles() {
        // User dotfiles must NOT be excluded
        assert!(!should_exclude_path(Path::new(".env")));
        assert!(!should_exclude_path(Path::new(".dockerignore")));
        assert!(!should_exclude_path(Path::new(".editorconfig")));
        assert!(!should_exclude_path(Path::new(".htaccess")));
        assert!(!should_exclude_path(Path::new(".eslintrc")));
        assert!(!should_exclude_path(Path::new(".prettierrc")));
        assert!(!should_exclude_path(Path::new(".gitignore")));
    }

    #[test]
    fn test_watcher_event_kind_from_notify() {
        assert_eq!(
            WatcherEventKind::from_notify(&EventKind::Create(CreateKind::File)),
            WatcherEventKind::Created
        );
        assert_eq!(
            WatcherEventKind::from_notify(&EventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Content
            ))),
            WatcherEventKind::Modified
        );
        assert_eq!(
            WatcherEventKind::from_notify(&EventKind::Remove(RemoveKind::File)),
            WatcherEventKind::Removed
        );
        assert_eq!(
            WatcherEventKind::from_notify(&EventKind::Modify(ModifyKind::Name(RenameMode::Both))),
            WatcherEventKind::Renamed
        );
    }

    #[test]
    fn test_watcher_status_default() {
        let status = WatcherStatus::default();
        assert!(!status.running);
        assert_eq!(status.mode, WatcherMode::Auto);
        assert!(status.watched_path.is_none());
        assert_eq!(status.events_received, 0);
        assert!(status.healthy);
        assert!(status.warning.is_none());
    }

    #[test]
    fn test_watcher_mode_serde() {
        let modes = vec![WatcherMode::Native, WatcherMode::Poll, WatcherMode::Auto];
        for mode in modes {
            let json = serde_json::to_string(&mode).unwrap();
            let parsed: WatcherMode = serde_json::from_str(&json).unwrap();
            assert_eq!(mode, parsed);
        }
    }

    #[test]
    fn test_inotify_capacity_check() {
        // Test with current directory (should not panic)
        let (count, _, _) = check_inotify_capacity(Path::new("."));
        assert!(count < 1_000_000); // Sanity check
    }

    #[test]
    fn test_file_watcher_lifecycle() {
        let (tx, _rx) = mpsc::channel(100);
        let mut watcher = FileWatcher::new(tx);

        assert!(!watcher.is_running());

        let status = watcher.status();
        assert!(!status.running);
        assert_eq!(status.events_received, 0);

        watcher.stop(); // Should not panic on double-stop
    }

    fn event(kind: EventKind, paths: &[&str]) -> notify::Event {
        let mut event = notify::Event::new(kind);
        for path in paths {
            event = event.add_path(PathBuf::from(path));
        }
        event
    }

    /// A rename the debouncer matched up travels as a pair, and both of its
    /// paths still travel as changed paths, once each.
    #[test]
    fn a_matched_rename_is_kept_as_a_pair() {
        let events = [
            event(
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
                &["/sync/a.txt", "/sync/b.txt"],
            ),
            event(EventKind::Modify(ModifyKind::Any), &["/sync/b.txt"]),
        ];
        let changes = collect_changes(events.iter());
        assert_eq!(
            changes.renames,
            vec![(PathBuf::from("/sync/a.txt"), PathBuf::from("/sync/b.txt"))]
        );
        assert_eq!(
            changes.paths,
            vec![PathBuf::from("/sync/a.txt"), PathBuf::from("/sync/b.txt")]
        );
        assert!(!changes.overflow);
    }

    /// An editor that writes `x.tmp` and renames it over `x` wrote `x`: the
    /// pair is dropped with the filtered side, and `x` stays a changed path.
    #[test]
    fn a_rename_from_a_filtered_path_is_a_write() {
        let events = [event(
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
            &["/sync/x.tmp", "/sync/x"],
        )];
        let changes = collect_changes(events.iter());
        assert!(changes.renames.is_empty());
        assert_eq!(changes.paths, vec![PathBuf::from("/sync/x")]);
    }

    /// Writes inside a vault artifact folder never reach a sync batch; an
    /// ordinary file renamed out of one is still a write of that file.
    #[test]
    fn writes_inside_vault_staging_folders_are_not_changes() {
        let events = [
            event(
                EventKind::Modify(ModifyKind::Any),
                &["/sync/.aerovault-repack-Abc123/decrypted.txt"],
            ),
            event(
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
                &[
                    "/sync/.aerovault-repack-Abc123/report.txt",
                    "/sync/report.txt",
                ],
            ),
        ];
        let changes = collect_changes(events.iter());
        assert!(changes.renames.is_empty());
        assert_eq!(changes.paths, vec![PathBuf::from("/sync/report.txt")]);
    }

    /// CodeRabbit CLI on #1666: a download stage created and removed inside
    /// one debounce window is gone when the batch is read, and its events
    /// used to pass the filter. A folder event with the reserved prefix is
    /// dropped whether or not the folder still exists; a regular file with
    /// the same prefix is still a change.
    #[test]
    fn a_stage_already_removed_is_not_a_change() {
        let stage = "/sync/no-such-dir/.aeroftp-fallback-dl-Ab12";
        let events = [
            event(EventKind::Create(CreateKind::Folder), &[stage]),
            event(EventKind::Remove(RemoveKind::Folder), &[stage]),
            event(EventKind::Remove(RemoveKind::Any), &[stage]),
            event(
                EventKind::Remove(RemoveKind::File),
                &["/sync/no-such-dir/.aeroftp-proton-dl-notes.txt"],
            ),
        ];
        let changes = collect_changes(events.iter());
        assert_eq!(
            changes.paths,
            vec![PathBuf::from(
                "/sync/no-such-dir/.aeroftp-proton-dl-notes.txt"
            )]
        );
    }

    /// The kernel's overflow arrives as a rescan event with no path. It used
    /// to be dropped with the other empty batches; it is the one batch that
    /// says events were lost.
    #[test]
    fn a_rescan_event_is_reported_as_an_overflow() {
        let rescan = notify::Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan);
        let changes = collect_changes(std::iter::once(&rescan));
        assert!(changes.overflow);
        assert!(changes.paths.is_empty());
    }

    #[test]
    fn only_errors_that_unwatch_part_of_the_tree_lose_events() {
        assert!(!error_loses_events(&notify::Error::path_not_found()));
        assert!(!error_loses_events(&notify::Error::io(
            std::io::Error::from(std::io::ErrorKind::NotFound)
        )));
        assert!(error_loses_events(&notify::Error::new(
            notify::ErrorKind::MaxFilesWatch
        )));
        assert!(error_loses_events(&notify::Error::generic("queue")));
        // FSEvents could not start the stream: the tree is not watched at all.
        assert!(error_loses_events(&notify::Error::new(
            notify::ErrorKind::WatchStartFailed
        )));
    }

    /// The tick follows a quiet period shorter than the default tick, and the
    /// backend keeps the close after a write while dropping opens and
    /// read-only closes.
    #[test]
    fn the_debouncer_config_keeps_close_after_write_and_a_valid_tick() {
        let kinds = EventKindMask::CORE | EventKindMask::ACCESS_CLOSE;
        let expected = |timeout: Duration, tick: Duration| {
            notify_debouncer_full::Config::default()
                .with_timeout(timeout)
                .with_tick_rate(tick)
                .with_notify_config(Config::default().with_event_kinds(kinds))
        };
        assert_eq!(
            debouncer_config(DEBOUNCE_TIMEOUT),
            expected(DEBOUNCE_TIMEOUT, DEBOUNCE_TICK_RATE)
        );
        let short = Duration::from_millis(100);
        assert_eq!(debouncer_config(short), expected(short, short));
        assert!(!kinds.contains(EventKindMask::ACCESS_OPEN));
        assert!(!kinds.contains(EventKindMask::ACCESS_CLOSE_NOWRITE));
    }

    /// The real native watcher on inotify: a read (an open and a read-only
    /// close) reaches nothing, while a file opened for writing and closed
    /// with nothing written (an open and a close after a write, as a
    /// memory-mapped write) is delivered. `collect_changes` does not filter
    /// access kinds itself, so the backend mask is what decides both.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_native_watcher_drops_reads_and_delivers_a_close_after_a_write() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("mapped.bin");
        std::fs::write(&file, b"x").unwrap();
        let (tx, mut rx) = mpsc::channel(16);
        let mut watcher = FileWatcher::new(tx).with_debounce_ms(100);
        watcher.start_native(dir.path()).unwrap();
        std::thread::sleep(Duration::from_millis(200));

        assert_eq!(std::fs::read(&file).unwrap(), b"x");
        std::thread::sleep(Duration::from_millis(600));
        assert!(rx.try_recv().is_err(), "a read was delivered");

        drop(std::fs::OpenOptions::new().write(true).open(&file).unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        let event = loop {
            match rx.try_recv() {
                Ok(event) => break event,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(e) => panic!("a close after a write was not delivered: {e:?}"),
            }
        };
        assert!(
            event.paths.iter().any(|p| p.ends_with("mapped.bin")),
            "{event:?}"
        );
        watcher.stop();
    }

    /// The shortest debounce the setting accepts starts a real watcher: the
    /// debouncer refuses a tick longer than its quiet period.
    #[test]
    fn the_shortest_debounce_starts_a_native_watcher() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::channel(4);
        let mut watcher = FileWatcher::new(tx).with_debounce_ms(0);
        watcher.start_native(dir.path()).unwrap();
        watcher.stop();
    }

    /// A full channel drops the event; the flag is what tells the consumer.
    #[test]
    fn the_lost_events_flag_is_shared_with_the_consumer() {
        let (tx, _rx) = mpsc::channel(1);
        let watcher = FileWatcher::new(tx);
        let flag = watcher.lost_events();
        watcher.lost_events.store(true, Ordering::SeqCst);
        assert!(flag.swap(false, Ordering::SeqCst));
        assert!(!watcher.lost_events.load(Ordering::SeqCst));
    }

    #[test]
    fn test_with_debounce_ms_clamps() {
        let (tx, _rx) = mpsc::channel(100);
        // Default (no override) keeps the compile-time default.
        let w = FileWatcher::new(tx.clone());
        assert_eq!(w.debounce_timeout, DEBOUNCE_TIMEOUT);
        // A normal value passes through unchanged.
        let w = FileWatcher::new(tx.clone()).with_debounce_ms(3000);
        assert_eq!(w.debounce_timeout, Duration::from_millis(3000));
        // Below the floor clamps up to 100ms (never a busy 0/1ms debouncer).
        let w = FileWatcher::new(tx.clone()).with_debounce_ms(0);
        assert_eq!(w.debounce_timeout, Duration::from_millis(100));
        // Above the ceiling clamps down to 60s.
        let w = FileWatcher::new(tx).with_debounce_ms(999_999);
        assert_eq!(w.debounce_timeout, Duration::from_millis(60_000));
    }
}
