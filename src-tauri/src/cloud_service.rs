// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// AeroCloud Sync Service
// Background synchronization between local and remote folders
// Supports multi-protocol providers: FTP, WebDAV, S3, etc.
// NOTE: Some items prepared for Phase 5+ background sync loop
#![allow(dead_code)]
#![allow(unused_imports)]

use crate::cloud_config::{
    self, validate_compress_level, CloudConfig, CloudSyncStatus, ConflictStrategy,
};
use crate::cloud_pairs;
use crate::cloud_provider_factory;
use crate::compress_overlay_provider::CompressOverlayProvider;
use crate::credential_store;
use crate::crypt_overlay_provider;
use crate::providers::{
    ProviderError, ProviderType, RemoteEntry as ProviderRemoteEntry, StorageProvider,
};
use crate::sync::{
    build_comparison_results_with_index, classify_with_summary, decide_sync_action,
    normalize_relative_key, save_sync_index, validate_relative_path, CloudRemoteObservation,
    CloudTransferReceipt, CompareDirection, CompareOptions, FileComparison, FileInfo, SyncAction,
    SyncIndex, SyncIndexEntry, SyncStatus, SYNC_INDEX_VERSION, UNSETTLED_BASELINE,
};
// file_watcher module available for Phase 3A+ watcher integration
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio::sync::{mpsc, Mutex, RwLock};

mod bulk;
mod download_stage;
mod incremental;
mod root_identity;
pub use incremental::{
    prepare_incremental, prepare_incremental_with_store, run_pair_incremental_cycle,
    IncrementalHints, IncrementalPlan, IncrementalPrep, LocalChanges, REMOTE_WORK_LIMIT,
};

/// Minimum file count for the count-based mass-deletion safeguards.
const MASS_DELETE_FLOOR: usize = 10;

/// Bound a local safety probe while allowing it to stop at the first syncable file.
const LOCAL_SOURCE_PROBE_LIMIT: usize = 100_000;

/// Identity of the directory scanned, independent of ordinary child changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
struct LocalRootIdentity {
    /// A mount instance or native directory token prevents dev/inode reuse.
    generation: Option<[u8; 32]>,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(not(unix))]
    created: std::time::SystemTime,
}

impl LocalRootIdentity {
    /// Fail closed when the root or its replacement cannot be identified.
    fn read(root: &Path) -> Option<Self> {
        let file = root_identity::open_directory(root)?;
        Self::from_file(&file)
    }

    fn from_file(file: &std::fs::File) -> Option<Self> {
        let metadata = file.metadata().ok()?;
        if !metadata.is_dir() {
            return None;
        }
        let generation = root_identity::guard(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                generation,
                device: metadata.dev(),
                inode: metadata.ino(),
            })
        }
        #[cfg(not(unix))]
        {
            Some(Self {
                generation,
                created: metadata.created().ok()?,
            })
        }
    }
}

/// Sync task to be executed
#[derive(Debug, Clone)]
pub enum SyncTask {
    /// Full sync of all files
    FullSync,
    /// Sync specific files that changed
    IncrementalSync { paths: Vec<PathBuf> },
    /// Download specific file
    Download {
        remote_path: String,
        local_path: PathBuf,
    },
    /// Upload specific file
    Upload {
        local_path: PathBuf,
        remote_path: String,
    },
    /// Stop the service
    Stop,
}

/// Generate a Dropbox-style conflict filename.
/// Example: `report.pdf` → `report (AeroCloud conflict 2026-03-26 14-30-22 myhost).pdf`
/// `copy` above 1 numbers a second copy of the same second.
fn conflict_rename(local_path: &Path, copy: u32) -> String {
    let stem = local_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = local_path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let ts = chrono::Utc::now().format("%Y-%m-%d %H-%M-%S");
    let host = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "unknown".to_string());
    let number = if copy > 1 {
        format!(" {copy}")
    } else {
        String::new()
    };
    format!("{stem} (AeroCloud conflict {ts} {host}{number}){ext}")
}

/// Move `local_path` to a conflict name of its own next to it, never over a
/// file that has that name already: an earlier copy of the same second.
fn set_aside_as_conflict(local_path: &Path) -> std::io::Result<PathBuf> {
    for copy in 1..=100 {
        let aside = local_path.with_file_name(conflict_rename(local_path, copy));
        if download_stage::publish(local_path, &aside, &download_stage::Destination::Absent)? {
            return Ok(aside);
        }
    }
    Err(std::io::ErrorKind::AlreadyExists.into())
}

/// Archive a local file to `.aeroversions/` before a sync deletes it, mirroring
/// the archive-before-overwrite path. Without this, a delete propagated from a
/// remote-side disappearance (`SyncAction::DeleteLocal`) was permanent, while an
/// overwrite of the same file WAS recoverable — an inconsistent gap. Best-effort:
/// a failed archive is logged, not fatal, matching the overwrite path.
/// CLAUDE-AV-B3-08.
fn archive_before_propagated_delete(config: &CloudConfig, local_path: &Path) {
    let versioning = crate::sync_versioning::SyncVersioning::new(
        &config.local_folder,
        config.versioning_strategy.clone(),
    );
    if versioning.is_enabled() {
        if let Err(e) = versioning.archive(local_path) {
            tracing::warn!("Versioning archive before delete failed: {}", e);
        }
    }
}

/// Result of a sync operation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncedFileDetail {
    pub path: String,
    pub direction: String,
    pub size: u64,
}

/// One entry the cycle decided not to move, and why.
///
/// `skipped` is a single number over several different situations: an object
/// whose name this platform cannot represent, a directory that needs nothing
/// done, a file the rules exclude. Reported from real use: "the junk files left
/// on the server show up as skipped: 2 every run, with no explanation", and the
/// count was about to become more ambiguous rather than less, because once
/// directories stop being counted as uploads they land in this same number.
///
/// The reason already exists on the comparison (`sync_reason`) and was being
/// discarded at the moment of counting. Keeping it costs one push per skip and
/// turns a number you have to guess at into one you can read.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkippedEntry {
    pub path: String,
    pub reason: String,
    pub is_dir: bool,
    /// A never-synced destination file needs an explicit AeroSync decision.
    #[serde(default)]
    pub needs_review: bool,
}

/// Result of a sync operation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncOperationResult {
    pub uploaded: u32,
    pub downloaded: u32,
    pub deleted: u32,
    pub skipped: u32,
    /// What `skipped` is made of. `serde(default)` so a result serialized by an
    /// older build still deserializes.
    #[serde(default)]
    pub skipped_details: Vec<SkippedEntry>,
    pub conflicts: u32,
    pub errors: Vec<String>,
    pub duration_secs: u64,
    pub file_details: Vec<SyncedFileDetail>,
}

/// What the remote walk of a cycle saw: its files, whether it saw the whole
/// tree, and by name what it did not see.
struct RemoteScan {
    files: HashMap<String, FileInfo>,
    complete: bool,
    boundaries: crate::sync_core::ScanBoundaries,
}

/// The scanned + compared sync plan produced by `build_sync_plan_with_provider`.
/// Internal seam shared by the real executor and the `--dry-run` preview.
struct SyncPlan {
    inventory_complete: bool,
    update_policy: UpdatePolicy,
    /// A refused destructive cycle is reported in preview and execution, and
    /// does not advance the last known good baseline.
    delete_refusal: Option<String>,
    inspection_errors: Vec<String>,
    remote_observations: HashMap<String, CloudRemoteObservation>,
    comparisons: Vec<FileComparison>,
    /// Identical files the baseline has to learn (see
    /// [`crate::sync::CompareReport::mirrored`]). Not executed.
    mirrored: Vec<FileComparison>,
    index: Option<SyncIndex>,
    /// The date of the index stored when this plan was made, its takeover
    /// included; the save that ends the cycle is refused if another run
    /// published since. `index` can be None with an index stored (of another
    /// profile).
    stored_date: Option<DateTime<Utc>>,
    local_str: String,
    remote_str: String,
    /// Baseline paths gone from both sides, forgotten when the cycle ends
    /// clean (see [`CloudService::gone_on_both`]).
    gone_on_both: Vec<String>,
    /// Why the takeover of an earlier setup's index was not saved before the
    /// transfers. A clean cycle saves it with its own index.
    takeover_unsaved: Option<String>,
}

/// Timestamp and deletion authority from this cycle's actual scans. The
/// preview, bulk path, executor and baseline all consume the same policy.
#[derive(Clone, Copy, Default)]
struct UpdatePolicy {
    window: crate::sync_core::mtime::ModifyWindow,
    allow_orphan_deletes: bool,
    root_identity: Option<LocalRootIdentity>,
}

impl UpdatePolicy {
    /// One-way Update never writes back to the source and never decides
    /// which copy is newer from size, conflict preferences or sync history.
    fn action(self, config: &CloudConfig, row: &FileComparison) -> SyncAction {
        let upload = config.sync_direction == CompareDirection::LocalToRemote;
        let (source, destination) = if upload {
            (row.local_info.as_ref(), row.remote_info.as_ref())
        } else {
            (row.remote_info.as_ref(), row.local_info.as_ref())
        };
        let transfer = if upload {
            SyncAction::Upload
        } else {
            SyncAction::Download
        };
        match (source, destination) {
            (None, Some(_))
                if row.previously_synced
                    && !config.preserve_remote_deletes
                    && self.allow_orphan_deletes
                    && !row.is_dir =>
            {
                if upload {
                    SyncAction::DeleteRemote
                } else {
                    SyncAction::DeleteLocal
                }
            }
            (Some(_), None) => transfer,
            (Some(source), Some(destination)) => {
                if source.is_dir != destination.is_dir {
                    return SyncAction::AskUser;
                }
                if source.is_dir || row.status == SyncStatus::Identical {
                    return SyncAction::Skip;
                }
                match self.window.order(
                    source.modified.map(|time| time.timestamp()),
                    destination.modified.map(|time| time.timestamp()),
                ) {
                    Some(std::cmp::Ordering::Less) => SyncAction::Skip,
                    Some(_) => transfer,
                    None => SyncAction::AskUser,
                }
            }
            _ => SyncAction::Skip,
        }
    }

    /// A file this device never synced is not evidence of a source deletion.
    /// Keep it out of the baseline and report the explicit manual decision.
    fn untracked_destination(config: &CloudConfig, row: &FileComparison) -> bool {
        if !config.update_only
            || config.preserve_remote_deletes
            || row.previously_synced
            || row.is_dir
            || row.name_match_blocked
        {
            return false;
        }
        match config.sync_direction {
            CompareDirection::LocalToRemote => {
                row.local_info.is_none() && row.remote_info.is_some()
            }
            CompareDirection::RemoteToLocal => {
                row.remote_info.is_none() && row.local_info.is_some()
            }
            CompareDirection::Bidirectional => false,
        }
    }
}

/// Which paths the scans of a pair list, by the rules `scan_local_folder` and
/// `scan_remote_folder_with_provider` apply: `.aeroignore`, the exclude list,
/// the excluded folders. Local links and unreadable local folders are the
/// bound's part (see `CloudService::bound_local_scan_paths`). The full sync
/// forgets by it what is gone from both sides, and the incremental pass picks
/// by it the paths it syncs, so the two read the same rules.
struct ScanScope {
    aeroignore: Option<crate::sync_ignore::AeroIgnore>,
    excludes: crate::sync_exclude::ExcludeMatcher,
    excluded_folders: Vec<String>,
}

impl ScanScope {
    fn new(config: &CloudConfig) -> Result<Self, String> {
        Ok(Self {
            aeroignore: crate::sync_ignore::AeroIgnore::load(&config.local_folder),
            // An invalid configured exclude fails the cycle, as it fails the scan.
            excludes: crate::sync::compile_excludes(&config.exclude_patterns)?,
            excluded_folders: config
                .excluded_folders
                .iter()
                .map(|folder| folder.trim_matches('/').to_string())
                .filter(|folder| !folder.is_empty())
                .collect(),
        })
    }

    fn decision(&self, key: &str, is_dir: bool) -> crate::sync_ignore::ScanDecision {
        crate::sync_ignore::scan_decision(self.aeroignore.as_ref(), key, is_dir, &self.excludes)
    }

    /// Whether `key` is an excluded folder or sits under one.
    fn excluded_folder(&self, key: &str) -> bool {
        self.excluded_folders.iter().any(|folder| {
            key == folder
                || key
                    .strip_prefix(folder.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        })
    }

    /// Whether the scans walk down to `key`: no folder above it is left out.
    fn reaches(&self, key: &str) -> bool {
        key.match_indices('/').all(|(end, _)| {
            let folder = &key[..end];
            self.decision(folder, true) != crate::sync_ignore::ScanDecision::Skip
                && !self.excluded_folder(folder)
        })
    }

    /// Whether both scans list `key` itself. The remote scan lists an
    /// excluded folder itself (it only does not walk into it) and the local
    /// scan does not, so the stricter local rule is the one both meet.
    fn lists(&self, key: &str, is_dir: bool) -> bool {
        validate_relative_path(key).is_ok()
            && self.reaches(key)
            && self.decision(key, is_dir) == crate::sync_ignore::ScanDecision::Keep
            && !(is_dir && self.excluded_folder(key))
    }

    /// Whether the scans walk into the folder `key`.
    fn walks(&self, key: &str) -> bool {
        validate_relative_path(key).is_ok()
            && self.reaches(key)
            && self.decision(key, true) != crate::sync_ignore::ScanDecision::Skip
            && !self.excluded_folder(key)
    }
}

/// A file conflict that needs resolution
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileConflict {
    pub relative_path: String,
    pub local_modified: Option<DateTime<Utc>>,
    pub remote_modified: Option<DateTime<Utc>>,
    pub local_size: u64,
    pub remote_size: u64,
    pub status: SyncStatus,
}

type KeepBothFenceTokenMap = Arc<std::sync::Mutex<HashMap<String, Vec<(String, String)>>>>;

/// Whether the user stopped AeroCloud (Stop, Pause or Disable), or turned off
/// the folder pair, after a cycle began. The app, its commands and the CLI all
/// give one; `None` is a run that nothing can stop.
pub type StopSignal = Arc<dyn Fn() -> bool + Send + Sync>;

/// A file kept from a download: the key of its baseline, and a size neither side
/// has.
type KeptFile = (Option<String>, u64);

/// Cloud Sync Service state
pub struct CloudService {
    config: Arc<RwLock<CloudConfig>>,
    status: Arc<RwLock<CloudSyncStatus>>,
    conflicts: Arc<RwLock<Vec<FileConflict>>>,
    task_tx: Option<mpsc::Sender<SyncTask>>,
    app_handle: Option<AppHandle>,
    /// What each transfer of the running cycle left (relative path), for the
    /// baseline.
    landed: Arc<std::sync::Mutex<HashMap<String, Landed>>>,
    /// When each upload of the cycle ended, for the baseline's `uploaded_at`.
    uploads_ended: Arc<std::sync::Mutex<HashMap<String, DateTime<Utc>>>>,
    /// Runtime protections must not become successful transfers in the baseline.
    withheld_updates: Arc<std::sync::Mutex<HashMap<String, (String, bool)>>>,
    /// Files kept because they were saved after the scan, or during their
    /// download, by path: the key of their baseline, and a size neither side
    /// has. The next cycle would replace them, by the newer time with no
    /// history, and by a baseline of the same size and time otherwise: they get
    /// `UNSETTLED_BASELINE`, read as a conflict that no time settles and that
    /// grants no deletion.
    kept_from_download: Arc<std::sync::Mutex<HashMap<String, KeptFile>>>,
    /// Folders of [`download_stage`] the last local scan found, for the cycle
    /// that follows it to sweep.
    left_stages: Arc<std::sync::Mutex<Vec<PathBuf>>>,
    cloud_receipts: Arc<std::sync::Mutex<HashMap<String, CloudTransferReceipt>>>,
    // Outer None is allowed only for anonymous test/injected providers; a real unresolved account fails closed.
    connection_identity: Option<Option<String>>,
    /// Read before every delete ([`Self::withhold_delete_after_stop`]).
    stop: Option<StopSignal>,
    /// Where an old-preset Jianguoyun profile opened for this run
    /// ([`crate::sync::DavFolderTarget`]): the baseline is read only when it
    /// was made in that folder, and the one this run publishes records it.
    dav_folder: Option<crate::sync::DavFolderTarget>,
    /// The endpoint the connection was built for
    /// ([`cloud_provider_factory::OpenedCloudProvider::endpoint`]), which a
    /// watcher plan is checked against before it runs.
    connection_endpoint: Option<String>,
    /// The account the connection reads for
    /// ([`cloud_provider_factory::OpenedCloudProvider::reads_account`]),
    /// which a watcher plan is checked against before it runs.
    connection_account: Option<i64>,
    revoked_receipts: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// Keys whose on-disk baseline was dropped before a KeepBoth rename and
    /// whose download did not land with the original local path left absent.
    /// Error writeback (`save_unsettled_into`) strips these from the planning
    /// snapshot so it never restores a baseline for an empty local path.
    dropped_baselines: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// Relative paths whose KeepBoth download landed in this cycle. Even if
    /// another file in the cycle fails and `save_unsettled_into` runs, these
    /// landed baselines must advance to the new downloaded copy instead of
    /// falling back to the stale planning snapshot.
    keepboth_landed: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// Exact index keys owned by each landed KeepBoth row (`relative_path` ->
    /// exact local/relative/baseline keys). Used for exact-key cleanup on root
    /// swap or intent-creation failure without collapsing independent Unicode
    /// twins (7AWzXe, 7AWzXk).
    keepboth_landed_owned: Arc<std::sync::Mutex<HashMap<String, Vec<String>>>>,
    /// Pre-rename recovery fence tokens created by `drop_baseline_for` for each
    /// KeepBoth row (`relative_path` -> intent tokens). Retired once the
    /// KeepBoth download lands locally so a subsequent baseline-publication
    /// failure does not leave an active fence that would repeat KeepBoth on the
    /// next cycle (7AOzFw).
    keepboth_fence_tokens: KeepBothFenceTokenMap,
    /// Relative paths whose KeepBoth download failed and whose original local
    /// copy was successfully restored to its path (so error writeback may
    /// re-establish the prior baseline for that copy with a fresh intent token).
    keepboth_restored: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    #[cfg(test)]
    before_keepboth_rename: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Runs between the archiving of a local file and its deletion or the
    /// download that replaces it.
    #[cfg(test)]
    after_local_archive: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Runs between the read of the index and the save of its takeover.
    #[cfg(test)]
    before_takeover: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    before_intent_begin: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    before_index_save: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    fail_keepboth_intent_begin: bool,
    #[cfg(test)]
    fail_keepboth_fence_begin: bool,
    #[cfg(test)]
    fail_keepboth_rename: bool,
    receipt_root_cache:
        std::sync::Mutex<Option<(PathBuf, LocalRootIdentity, Option<serde_json::Value>)>>,
    #[cfg(test)]
    native_root_reads: std::sync::atomic::AtomicUsize,
    /// Files of the running cycle that kept changing while they uploaded
    /// (relative path): the cycle reports them once its baseline is saved.
    unsettled: Arc<std::sync::Mutex<Vec<String>>>,
    /// Files a previous cycle left unsettled (their baseline is
    /// `UNSETTLED_BASELINE`), read with the index each plan loads.
    left_unsettled: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// How long an upload waits for its file to be left alone (see
    /// `SEND_QUIET_WINDOW`), a field so a test can give it a length.
    send_quiet_window: std::time::Duration,
    /// See `SEND_QUIET_BOUND`, a field for the same reason.
    send_quiet_bound: std::time::Duration,
}

/// What a transfer left, for the baseline: the time it left on the local file
/// and, when it is not the scan's, the size it sent.
#[derive(Debug, Clone, Copy)]
struct Landed {
    size: Option<u64>,
    modified: DateTime<Utc>,
    remote_size: Option<u64>,
    remote_modified: Option<DateTime<Utc>>,
    destination_side: CompareDirection,
    /// Local root identity observed when reading `config.local_folder` for
    /// this landed download, preventing an A -> B -> A root swap from
    /// publishing root B's metadata under root A (review 6213921265,
    /// cloud_service.rs:2102).
    root_identity: Option<LocalRootIdentity>,
}

/// A local file's state as an upload reads it (see
/// `CloudService::local_file_state`). Two of them are compared by
/// [`Self::is_kept_by`] alone.
#[derive(Debug, Clone, Copy)]
struct LocalFileState {
    len: u64,
    modified: Option<DateTime<Utc>>,
    /// Its number, where the disk keeps it (`crate::file_identity`).
    number: Option<(u64, u64)>,
    /// When it was created, on Windows.
    created: u64,
    /// Its change time, on Unix.
    changed: (i64, i64),
}

impl LocalFileState {
    fn of(path: &Path, meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        let (created, changed) = {
            use std::os::unix::fs::MetadataExt;
            (0, (meta.ctime(), meta.ctime_nsec()))
        };
        // A save that renames a new file over the old one changes this time.
        #[cfg(windows)]
        let (created, changed) = {
            use std::os::windows::fs::MetadataExt;
            (meta.creation_time(), (0, 0))
        };
        #[cfg(not(any(unix, windows)))]
        let (created, changed) = (0, (0, 0));
        Self {
            len: meta.len(),
            modified: meta.modified().ok().map(DateTime::<Utc>::from),
            number: crate::file_identity::kept_number(path, meta),
            created,
            changed,
        }
    }

    /// Whether nobody saved or replaced the file between this look at its path
    /// and `now`, a later one. A save moves the change time on, also one that
    /// renames a new file over the old one. A change time that goes back is not
    /// one: exFAT does not store it, and reads the modification time in its
    /// place. Another file with an earlier one, brought there with its folder,
    /// shows by its number; on a disk that makes the numbers up, and on none
    /// other, it does not if its size and its date are the same.
    fn is_kept_by(&self, now: &Self) -> bool {
        (self.len, self.modified, self.created, self.number)
            == (now.len, now.modified, now.created, now.number)
            && now.changed <= self.changed
    }
}

/// The size `entry` gives of the file it describes, when it can be compared
/// with a local file: none for an FTP size that could not be read, and on
/// Proton Drive none without the size the uploader claimed, since the listed
/// size is then the stored, encrypted one, which never matches.
fn comparable_remote_size(provider_type: ProviderType, entry: &ProviderRemoteEntry) -> Option<u64> {
    if crate::providers::ftp_listing::size_is_unreadable(entry) {
        return None;
    }
    if let Some(claimed) = entry
        .metadata
        .get("claimed_size")
        .and_then(|size| size.parse().ok())
    {
        return Some(claimed);
    }
    (provider_type != ProviderType::Proton).then_some(entry.size)
}

/// How many times one cycle sends a file that keeps changing while it goes
/// up. After that the cycle leaves it: the next one reads a conflict, where a
/// remote copy recorded as the synced one would hide the edit.
const UPLOAD_SENDS_WHILE_EDITED: usize = 3;

/// How long a file must have been left alone before an upload reads it. A
/// write inside the tick of the file's timestamps moves none of them (the
/// change time moves at the kernel's timer tick on Linux, and shares the 2 s
/// time field on FAT), so a file read sooner could change unseen. Zero under
/// test, whose files are written by the test itself right before.
const SEND_QUIET_WINDOW: std::time::Duration = if cfg!(test) {
    std::time::Duration::ZERO
} else {
    std::time::Duration::from_secs(2)
};

/// The longest an upload waits for its file to be left alone, over all its
/// sends in a cycle: a file written without pause is then sent as it is, and
/// the resend loop reads it again without waiting any more.
const SEND_QUIET_BOUND: std::time::Duration = std::time::Duration::from_secs(10);

/// How far ahead of the clock a file's time may be and still read as a change
/// now: FAT rounds the last write up to its 2 s field, and a share's clock
/// can run ahead (on Unix its change time comes from the server too).
const AHEAD_READ_AS_NOW: std::time::Duration = std::time::Duration::from_secs(2);

impl CloudService {
    /// Create a new cloud service
    pub fn new() -> Self {
        Self {
            config: Arc::new(RwLock::new(CloudConfig::default())),
            status: Arc::new(RwLock::new(CloudSyncStatus::NotConfigured)),
            conflicts: Arc::new(RwLock::new(Vec::new())),
            task_tx: None,
            app_handle: None,
            landed: Arc::default(),
            uploads_ended: Arc::default(),
            stop: None,
            withheld_updates: Arc::default(),
            kept_from_download: Arc::default(),
            left_stages: Arc::default(),
            cloud_receipts: Arc::default(),
            connection_identity: None,
            dav_folder: None,
            connection_endpoint: None,
            connection_account: None,
            revoked_receipts: Arc::default(),
            dropped_baselines: Arc::default(),
            keepboth_landed: Arc::default(),
            keepboth_landed_owned: Arc::default(),
            keepboth_fence_tokens: Arc::default(),
            keepboth_restored: Arc::default(),
            #[cfg(test)]
            before_keepboth_rename: None,
            #[cfg(test)]
            after_local_archive: None,
            #[cfg(test)]
            before_takeover: None,
            #[cfg(test)]
            before_intent_begin: None,
            #[cfg(test)]
            before_index_save: None,
            #[cfg(test)]
            fail_keepboth_intent_begin: false,
            #[cfg(test)]
            fail_keepboth_fence_begin: false,
            #[cfg(test)]
            fail_keepboth_rename: false,
            receipt_root_cache: std::sync::Mutex::new(None),
            #[cfg(test)]
            native_root_reads: std::sync::atomic::AtomicUsize::new(0),
            unsettled: Arc::default(),
            left_unsettled: Arc::default(),
            send_quiet_window: SEND_QUIET_WINDOW,
            send_quiet_bound: SEND_QUIET_BOUND,
        }
    }

    /// Note the time a transfer left on the local file, read now: the
    /// baseline records it, and a local edit made later in the cycle stays a
    /// change the next cycle sees.
    fn note_landed(&self, config: &CloudConfig, relative_path: &str) {
        self.note_landed_at(config, relative_path, relative_path);
    }

    /// Like [`Self::note_landed`], reading metadata from the exact on-disk
    /// `local_rel` spelling while indexing the landed record under
    /// `relative_path` so genuine Unicode NFC/NFD aliases verify cleanly.
    fn note_landed_at(&self, config: &CloudConfig, relative_path: &str, local_rel: &str) {
        let root_before = LocalRootIdentity::read(&config.local_folder);
        let on_disk = std::fs::metadata(config.local_folder.join(local_rel))
            .ok()
            .and_then(|meta| {
                meta.modified()
                    .ok()
                    .map(|time| (meta.len(), DateTime::<Utc>::from(time)))
            });
        let root_after = LocalRootIdentity::read(&config.local_folder);
        if let (Some((size, modified)), Some(root_id)) = (on_disk, root_before) {
            if root_after == Some(root_id) {
                self.note_landed_as(
                    relative_path,
                    Landed {
                        destination_side: CompareDirection::RemoteToLocal,
                        remote_size: None,
                        remote_modified: None,
                        size: Some(size),
                        modified,
                        root_identity: Some(root_id),
                    },
                );
            }
        }
    }

    /// Note what a transfer left as the caller established it, without
    /// reading the disk again.
    fn note_landed_as(&self, relative_path: &str, what: Landed) {
        if let Ok(mut landed) = self.landed.lock() {
            landed.insert(relative_path.to_string(), what);
        }
    }

    /// Note when an upload ended, read as it returned: the steps after it
    /// (a stat, a listing) must not widen what reads as our own stamp.
    fn note_upload_ended(&self, relative_path: &str, ended: DateTime<Utc>) {
        if let Ok(mut uploads) = self.uploads_ended.lock() {
            uploads.insert(relative_path.to_string(), ended);
        }
    }

    /// The local file as an upload reads it: size and time, and on Unix its
    /// change time. The change time moves on an in-place save that puts the
    /// time back, and on one that renames a new file over the old one, except
    /// on FAT, where it is the modification time. It does not move inside the
    /// tick of the timestamps themselves (on FAT the 2 s time field, exFAT
    /// keeps 10 ms, Linux moves it at the kernel's timer tick): the quiet
    /// window before each send covers that. Stores through a shared memory
    /// map to pages already dirty move no time at all, and no reading of the
    /// metadata sees them.
    fn local_file_state(path: &Path) -> Option<LocalFileState> {
        std::fs::metadata(path)
            .ok()
            .map(|meta| LocalFileState::of(path, &meta))
    }

    /// Whether the file at `path` is still the one read as `sent`.
    fn local_file_is_still(path: &Path, sent: &LocalFileState) -> bool {
        Self::local_file_state(path).is_some_and(|now| sent.is_kept_by(&now))
    }

    /// Whether the file at `path` is still the one the scan listed in `row`.
    /// One that changed since, or is gone, is not; one that cannot be looked at
    /// is an error, and the caller touches nothing.
    fn local_file_is_as_scanned(path: &Path, row: &FileComparison) -> Result<bool, String> {
        let Some(scanned) = &row.local_info else {
            return Ok(false);
        };
        let now = match std::fs::symlink_metadata(path) {
            Ok(now) => now,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(format!("cannot check the local path: {e}")),
        };
        Ok(now.is_file()
            && now.len() == scanned.size
            && now.modified().ok().map(DateTime::<Utc>::from) == scanned.modified)
    }

    /// Whether the download of `row` may write to `path`: the file there is
    /// still the one the scan listed, or there is still none. If not, the row
    /// is withheld, and the next cycle decides with a new scan. A name this disk
    /// does not accept goes on: the download fails and says why. Any other path
    /// that cannot be looked at is an error, never a file changed here. One-way
    /// Update has its own check, [`Self::recheck_update_transfer`].
    fn download_may_replace(
        &self,
        config: &CloudConfig,
        row: &FileComparison,
        path: &Path,
    ) -> Result<bool, String> {
        use std::io::ErrorKind;
        if config.update_only && config.sync_direction != CompareDirection::Bidirectional {
            return Ok(true);
        }
        if row.local_info.is_some() {
            let as_scanned = Self::local_file_is_as_scanned(path, row)
                .map_err(|e| format!("Download failed: {e}"))?;
            if as_scanned {
                return Ok(true);
            }
            self.keep_from_download(row, path);
            return Ok(self.withhold_update(row, "Changed after the scan; kept for the next cycle"));
        }
        match std::fs::symlink_metadata(path) {
            Ok(_) => {
                self.keep_from_download(row, path);
                Ok(self.withhold_update(
                    row,
                    "A file is already at this path; kept for the next cycle",
                ))
            }
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidFilename) => {
                Ok(true)
            }
            Err(e) => Err(format!("Download failed: cannot check the local path: {e}")),
        }
    }

    const STAGE_BUSY: &'static str =
        "Another AeroFTP is downloading into this folder; kept for the next cycle";

    fn unchecked_destination(e: std::io::Error) -> String {
        format!("Download failed: cannot check the local path: {e}")
    }

    /// The folder the download of `local_path` goes through, in a folder that
    /// exists. `None` while another process is using it.
    fn open_stage(local_path: &Path) -> Result<Option<download_stage::Stage>, String> {
        let parent = local_path.parent().unwrap_or(local_path);
        download_stage::Stage::open(parent)
            .map_err(|e| format!("Download failed: cannot prepare the download: {e}"))
    }

    /// Put the finished download `staged` at `local_path`, with the remote
    /// time, so the next cycle reads the two sides as the same. The time goes
    /// on before the move: after it, a file saved here since would get it. A
    /// destination that is no longer `before` is kept, and the row withheld:
    /// the next cycle decides with a new scan. One-way Update asks for a
    /// review, as for any destination changed after the scan.
    fn place_download(
        &self,
        config: &CloudConfig,
        row: &FileComparison,
        staged: &Path,
        local_path: &Path,
        before: &download_stage::Destination,
    ) -> Result<bool, String> {
        crate::preserve_remote_mtime_dt(
            staged,
            row.remote_info.as_ref().and_then(|remote| remote.modified),
        );
        let placed = download_stage::publish(staged, local_path, before);
        if !matches!(placed, Ok(true)) {
            let _ = std::fs::remove_file(staged);
        }
        if placed.map_err(|e| format!("Download failed: {e}"))? {
            return Ok(true);
        }
        self.keep_from_download(row, local_path);
        if config.update_only && config.sync_direction != CompareDirection::Bidirectional {
            return Ok(self.withhold_review_update(
                row,
                "Destination changed during the download; kept for review in AeroSync",
            ));
        }
        Ok(self.withhold_update(row, "Changed during the download; kept for the next cycle"))
    }

    /// Note that the file at `path` was kept from the download of `row`
    /// (`kept_from_download`). One gone meanwhile is no file to keep: its
    /// baseline stays, and says it was deleted.
    fn keep_from_download(&self, row: &FileComparison, path: &Path) {
        let Ok(here) = std::fs::symlink_metadata(path) else {
            return;
        };
        let sizes = [
            Some(here.len()),
            row.remote_info.as_ref().map(|remote| remote.size),
        ];
        let neither = (0..).find(|size| !sizes.contains(&Some(*size)));
        if let (Some(size), Ok(mut kept)) = (neither, self.kept_from_download.lock()) {
            kept.insert(row.relative_path.clone(), (row.baseline_key.clone(), size));
        }
    }

    /// Give the files of `kept_from_download` their entry in `files`, in place
    /// of the one they had.
    fn mark_kept_from_download(&self, files: &mut HashMap<String, SyncIndexEntry>) {
        let Ok(kept) = self.kept_from_download.lock() else {
            return;
        };
        for (path, (baseline_key, size)) in kept.iter() {
            if let Some(key) = baseline_key {
                files.remove(key);
            }
            files.insert(
                path.clone(),
                SyncIndexEntry {
                    size: *size,
                    modified: Some(UNSETTLED_BASELINE),
                    is_dir: false,
                    uploaded_at: None,
                },
            );
        }
    }

    /// Wait until `path` has been left alone for `window`, until `deadline`
    /// at the latest (see `SEND_QUIET_WINDOW`). A file that cannot be read is
    /// not waited for: the upload reports what is wrong with it.
    async fn wait_until_quiet(
        path: &Path,
        window: std::time::Duration,
        deadline: tokio::time::Instant,
    ) {
        while let Some(quiet_for) = Self::quiet_for(path) {
            let now = tokio::time::Instant::now();
            if quiet_for >= window || now >= deadline {
                return;
            }
            tokio::time::sleep((window - quiet_for).min(deadline - now)).await;
        }
    }

    /// How long ago `path` last changed, by its time and, on Unix, its change
    /// time (see `quiet_age`).
    fn quiet_for(path: &Path) -> Option<std::time::Duration> {
        let meta = std::fs::metadata(path).ok()?;
        #[cfg(unix)]
        let changed = {
            use std::os::unix::fs::MetadataExt;
            u64::try_from(meta.ctime()).ok().map(|secs| {
                std::time::UNIX_EPOCH
                    + std::time::Duration::new(secs, meta.ctime_nsec().clamp(0, 999_999_999) as u32)
            })
        };
        #[cfg(not(unix))]
        let changed = None;
        Self::quiet_age(
            std::time::SystemTime::now(),
            [meta.modified().ok(), changed],
        )
    }

    /// The age at `now` of the youngest of `times`. A time at most
    /// `AHEAD_READ_AS_NOW` ahead of the clock is a change now; one further
    /// ahead (a stamp from a server whose clock is well ahead, a copied time)
    /// says nothing about the last write and is left out.
    fn quiet_age(
        now: std::time::SystemTime,
        times: [Option<std::time::SystemTime>; 2],
    ) -> Option<std::time::Duration> {
        times
            .into_iter()
            .flatten()
            .filter_map(|time| match now.duration_since(time) {
                Ok(age) => Some(age),
                Err(ahead) if ahead.duration() <= AHEAD_READ_AS_NOW => {
                    Some(std::time::Duration::ZERO)
                }
                Err(_) => None,
            })
            .min()
    }

    fn forget_landed(&self) {
        if let Ok(mut cache) = self.receipt_root_cache.lock() {
            *cache = None;
        }
        if let Ok(mut landed) = self.landed.lock() {
            landed.clear();
        }
        if let Ok(mut uploads) = self.uploads_ended.lock() {
            uploads.clear();
        }
        if let Ok(mut withheld) = self.withheld_updates.lock() {
            withheld.clear();
        }
        if let Ok(mut kept) = self.kept_from_download.lock() {
            kept.clear();
        }
        if let Ok(mut revoked) = self.revoked_receipts.lock() {
            revoked.clear();
        }
        if let Ok(mut dropped) = self.dropped_baselines.lock() {
            dropped.clear();
        }
        if let Ok(mut kb) = self.keepboth_landed.lock() {
            kb.clear();
        }
        if let Ok(mut owned) = self.keepboth_landed_owned.lock() {
            owned.clear();
        }
        if let Ok(mut fences) = self.keepboth_fence_tokens.lock() {
            fences.clear();
        }
        if let Ok(mut kr) = self.keepboth_restored.lock() {
            kr.clear();
        }
    }

    /// Give the manual recovery route that the active direction policy allows.
    fn unsettled_message(config: &CloudConfig, path: &str) -> String {
        if config.update_only && config.sync_direction != CompareDirection::Bidirectional {
            format!("{path}: source changed during upload; left unsettled. Review both copies in AeroSync and explicitly resolve the transfer before resuming One-way Update")
        } else {
            format!("{path}: it kept changing while it uploaded; the next cycle reads it as a conflict, asked about under PreferNewer or PreferRemote until one cycle runs under PreferLocal (sends the local copy) or KeepBoth")
        }
    }

    /// The files of the cycle that kept changing while they uploaded, taken:
    /// the cycle ends with none left.
    fn take_unsettled(&self) -> Vec<String> {
        self.unsettled
            .lock()
            .map(|mut unsettled| std::mem::take(&mut *unsettled))
            .unwrap_or_default()
    }

    /// Initialize with config and optional app handle for status events
    pub async fn init(&self, config: CloudConfig) {
        let mut cfg = self.config.write().await;
        *cfg = config;

        if cfg.enabled {
            let mut status = self.status.write().await;
            *status = CloudSyncStatus::Idle {
                last_sync: cfg.last_sync,
                next_sync: None,
            };
        }
    }

    /// Set app handle for emitting status change events
    pub fn set_app_handle(&mut self, handle: AppHandle) {
        self.app_handle = Some(handle);
    }

    /// Get current sync status
    pub async fn get_status(&self) -> CloudSyncStatus {
        self.status.read().await.clone()
    }

    /// Set sync status and emit event
    pub async fn set_status(&self, new_status: CloudSyncStatus) {
        let mut status = self.status.write().await;
        *status = new_status.clone();

        // Emit status change event
        if let Some(app) = &self.app_handle {
            let _ = app.emit("cloud_status_change", &new_status);
        }
    }

    /// Set the status a cycle ends with. A pause or a Disable that came while
    /// it ran is what the user asked since, and the file has it: it stays on
    /// screen, whatever the outcome.
    async fn set_end_status(&self, outcome: CloudSyncStatus) {
        let status = match crate::cloud_config::load_cloud_config_strict() {
            Ok(now) if !now.enabled => CloudSyncStatus::NotConfigured,
            Ok(now) if now.paused => CloudSyncStatus::Paused,
            _ => outcome,
        };
        self.set_status(status).await;
    }

    /// Emit `cloud-reauth-required` when a provider error signals a revoked or
    /// invalid OAuth token (4shared OAuth 1.0a cannot be refreshed silently).
    ///
    /// Returns `true` if the notification was emitted so callers can decide
    /// whether to abort the current sync cycle. Returns `false` otherwise.
    fn notify_reauth_if_token_revoked(&self, provider: &str, error_message: &str) -> bool {
        if !error_message.contains("token_revoked") {
            return false;
        }
        if let Some(app) = &self.app_handle {
            let _ = app.emit(
                "cloud-reauth-required",
                serde_json::json!({
                    "provider": provider,
                    "reason": "token_revoked",
                    "message": error_message,
                }),
            );
        }
        true
    }

    /// Get pending conflicts
    pub async fn get_conflicts(&self) -> Vec<FileConflict> {
        self.conflicts.read().await.clone()
    }

    /// Clear conflicts
    pub async fn clear_conflicts(&self) {
        let mut conflicts = self.conflicts.write().await;
        conflicts.clear();
    }

    // --- Task 1/2 helpers: index-aware sync + safety gate + post-sync baseline ---

    fn load_index_checked(&self, config: &CloudConfig) -> Result<Option<SyncIndex>, String> {
        Ok(self.load_index_dated(config)?.0)
    }

    /// The index this run may read, and the date of the stored one, which may
    /// be of another profile and not read at all: what tells at the end of the
    /// run whether another one published since.
    #[allow(clippy::type_complexity)]
    fn load_index_dated(
        &self,
        config: &CloudConfig,
    ) -> Result<(Option<SyncIndex>, Option<DateTime<Utc>>), String> {
        let local = config.local_folder.to_string_lossy().to_string();
        let remote = config.remote_folder.clone();
        // A baseline is reused only in the folder it was made in: the saved
        // Jianguoyun `dav` answer moves the folder under the same paths and
        // profile id (`history_serves_dav_folder`).
        let stored = crate::sync::load_sync_index(&local, &remote)?;
        let stored_date = stored.as_ref().and_then(|index| index.stored_date);
        let index = crate::sync::bind_index_to_dav_folder(
            crate::sync::bind_index_to_profile(stored, config.server_profile_id.as_deref()),
            self.dav_folder.as_ref(),
        );
        // Another setup's index detects changes and decides no deletion.
        let index = crate::sync::bind_index_to_setup(index, config.setup_id.as_deref());
        Ok((index, stored_date))
    }

    #[cfg(test)]
    fn load_index(&self, config: &CloudConfig) -> Option<SyncIndex> {
        self.load_index_checked(config).ok().flatten()
    }

    /// Exact index keys owned by `row` (its local spelling, relative path, and
    /// resolved baseline key). Never collapses independent Unicode twins that
    /// share an NFC form (7AWzXe).
    fn row_owned_keys(row: &FileComparison) -> Vec<String> {
        let local = row
            .local_relative_path
            .as_deref()
            .unwrap_or(&row.relative_path);
        let mut keys = Vec::new();
        for candidate in [
            Some(local),
            Some(row.relative_path.as_str()),
            row.baseline_key.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if !keys.iter().any(|existing| existing == candidate) {
                keys.push(candidate.to_string());
            }
        }
        keys
    }

    /// Deduplicate exact intent paths while preserving each exact spelling so
    /// `sync::begin_sync_intents` can group by NFC for token uniqueness while
    /// recording only the exact keys owned by this batch in `intent_exact`
    /// (7AWzYV, 7AOb2u).
    fn dedup_exact_paths(paths: impl IntoIterator<Item = String>) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for path in paths {
            if seen.insert(path.clone()) {
                out.push(path);
            }
        }
        out
    }

    /// Drop only the exact `key` from `idx` (files, receipts, remote metadata,
    /// and its remote-spelling mapping), never colliding with an independent
    /// Unicode twin that shares the same NFC form (7AWzXe).
    fn drop_exact_key(idx: &mut SyncIndex, key: &str) {
        idx.files.remove(key);
        idx.cloud_receipts.remove(key);
        idx.cloud_remote_metadata.remove(key);
        if let Some(remote) = idx.remote_spellings.remove(key) {
            if !idx.files.contains_key(&remote) {
                idx.cloud_remote_metadata.remove(&remote);
            }
        }
    }

    /// Record keys whose baseline must stay dropped if error writeback runs
    /// later in this cycle (KeepBoth failed to land and the original local
    /// path was not restored). Drops only the spellings accepted for `row`,
    /// never an unrelated stale `remote_spellings` entry.
    fn record_dropped_baseline(&self, row: &FileComparison) {
        if let Ok(mut dropped) = self.dropped_baselines.lock() {
            for key in Self::row_owned_keys(row) {
                dropped.insert(key);
            }
        }
    }

    /// Wrapper around `begin_sync_intents` for establishing the pre-rename
    /// KeepBoth recovery fence so tests can inject a fence-creation failure
    /// before any baseline is dropped (7AYfRC).
    fn begin_keepboth_fence(
        &self,
        local: &str,
        remote: &str,
        paths: &[String],
    ) -> Result<Vec<String>, String> {
        #[cfg(test)]
        if self.fail_keepboth_fence_begin {
            return Err("injected KeepBoth recovery fence creation failure".to_string());
        }
        crate::sync::begin_sync_intents(local, remote, paths)
    }

    /// Establish a durable active recovery fence BEFORE dropping the on-disk
    /// baseline and Cloud receipts for `row` (only the spellings belonging to
    /// `row`, never a stale `remote_spellings` target), then atomically persist
    /// the dropped baseline while keeping the recovery fence active (`active=1`,
    /// 7AW0GU, 7AYfRC).
    ///
    /// Ordering guarantee:
    /// - If fence creation fails, the operation stops before any baseline is
    ///   dropped or any file is renamed.
    /// - If the process stops after fence creation and before/during rename,
    ///   the active fence keeps the pair as `Conflict` on the next cycle instead
    ///   of letting a newer remote overwrite the local edit.
    /// - If the process exits after rename and before download, the missing
    ///   baseline plus active fence prevents delete propagation so the remote
    ///   copy is downloaded.
    fn drop_baseline_for(&self, config: &CloudConfig, row: &FileComparison) -> Result<(), String> {
        let loaded = self.load_index_checked(config)?;
        let owned = Self::row_owned_keys(row);
        let local_str = config.local_folder.to_string_lossy().into_owned();
        // Establish the active recovery fence FIRST, before any baseline drop
        // or receipt revocation, so a fence-creation failure leaves the prior
        // baseline intact (7AYfRC).
        let fence_tokens = self.begin_keepboth_fence(&local_str, &config.remote_folder, &owned)?;
        self.revoke_cloud_receipt(row);
        if let Some(mut index) = loaded {
            let mut removed_paths: Vec<String> = Vec::new();
            for key in &owned {
                let mut hit = index.files.remove(key).is_some();
                hit |= index.cloud_receipts.remove(key).is_some();
                if hit && !removed_paths.iter().any(|p| p == key) {
                    removed_paths.push(key.clone());
                }
            }
            if !removed_paths.is_empty() {
                // Atomically persist the dropped baseline and retirement tick
                // while keeping `fence_tokens` active (`active = 1`) in SQLite.
                crate::sync::save_sync_index_keeping_active_fences(&index, &fence_tokens)?;
                self.record_dropped_baseline(row);
            }
        }
        if let Ok(mut fences) = self.keepboth_fence_tokens.lock() {
            let pairs: Vec<(String, String)> = owned.into_iter().zip(fence_tokens).collect();
            fences.insert(row.relative_path.clone(), pairs);
        }
        Ok(())
    }

    /// Load explicit transfer proofs; legacy baseline entries grant no Cloud delete authority.
    fn remember_cloud_receipts(&self, index: Option<&SyncIndex>) {
        if let Ok(mut receipts) = self.cloud_receipts.lock() {
            *receipts = index
                .map(|index| {
                    index
                        .cloud_receipts
                        .iter()
                        .filter(|(key, _)| {
                            !index.unverified_keys.contains(*key)
                                && !index.history_only_keys.contains(*key)
                        })
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect()
                })
                .unwrap_or_default();
        }
    }

    /// Open and identify the same directory the cycle verified. Native volume
    /// and file IDs survive remounts; a mount fallback requires a nonreused token.
    fn receipt_root_key(
        config: &CloudConfig,
        expected: Option<LocalRootIdentity>,
    ) -> Option<serde_json::Value> {
        let expected = expected?;
        // A transient native probe failure must not turn a dev/inode-only
        // scan guard into a usable persisted identity on a later probe.
        expected.generation?;
        let file = root_identity::open_directory(&config.local_folder)?;
        if LocalRootIdentity::from_file(&file) != Some(expected) {
            return None;
        }
        root_identity::native(&file).or_else(|| root_identity::mount_bound(&file))
    }

    fn cached_receipt_root_key(
        &self,
        config: &CloudConfig,
        expected: Option<LocalRootIdentity>,
    ) -> Option<serde_json::Value> {
        let expected = expected?;
        if let Ok(cache) = self.receipt_root_cache.lock() {
            if let Some((_, _, key)) = cache
                .as_ref()
                .filter(|(path, identity, _)| path == &config.local_folder && *identity == expected)
            {
                return key.clone();
            }
        }
        #[cfg(test)]
        self.native_root_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let key = Self::receipt_root_key(config, Some(expected));
        if let Ok(mut cache) = self.receipt_root_cache.lock() {
            *cache = Some((config.local_folder.clone(), expected, key.clone()));
        }
        key
    }

    /// Bind proofs to the actual profile, pair and mounted root without persisting credentials.
    #[cfg(test)]
    fn receipt_scope(config: &CloudConfig) -> String {
        Self::receipt_scope_at_root(config, LocalRootIdentity::read(&config.local_folder))
    }

    #[cfg(test)]
    fn receipt_scope_at_root(
        config: &CloudConfig,
        root_identity: Option<LocalRootIdentity>,
    ) -> String {
        Self::receipt_scope_with_key(config, Self::receipt_root_key(config, root_identity))
    }

    fn receipt_scope_with_key(config: &CloudConfig, root: Option<serde_json::Value>) -> String {
        use sha2::Digest;
        let profile = config
            .server_profile_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .unwrap_or(&config.server_profile);
        let identity = serde_json::json!({
            "profile": profile,
            "protocol": config.protocol_type,
            "local": config.local_folder, "remote": config.remote_folder,
            "root_identity": root,
            "compress": config.compress_enabled,
        });
        format!(
            "{:x}",
            sha2::Sha256::digest(identity.to_string().as_bytes())
        )
    }

    /// Add the factory's resolved target; unknown authenticated accounts cannot authorize deletion.
    fn effective_receipt_scope(&self, config: &CloudConfig) -> Option<String> {
        let key =
            self.cached_receipt_root_key(config, LocalRootIdentity::read(&config.local_folder))?;
        self.bind_receipt_scope(config, Self::receipt_scope_with_key(config, Some(key)))
    }

    /// Reuse a logical remote clock only when raw LIST and the local baseline
    /// are unchanged. This cache cannot create or substitute transfer proof.
    fn cached_remote_observation<'a>(
        index: Option<&'a SyncIndex>,
        scope: Option<&str>,
        row: &FileComparison,
    ) -> Option<&'a CloudRemoteObservation> {
        let index = index?;
        let remote = row.remote_info.as_ref()?;
        let local = row.local_info.as_ref()?;
        let local_key = row
            .local_relative_path
            .as_deref()
            .unwrap_or(&row.relative_path);
        let baseline_key = row.baseline_key.as_deref().unwrap_or(local_key);
        if index.unverified_keys.contains(baseline_key) {
            return None;
        }
        if index
            .files
            .get(baseline_key)
            .is_some_and(|baseline| baseline.modified == Some(UNSETTLED_BASELINE))
        {
            return None;
        }
        let remote_key = row
            .remote_relative_path
            .as_deref()
            .unwrap_or(&row.relative_path);
        let prior = index.cloud_remote_metadata.get(remote_key)?;
        // Same-spelling Identical rows need not exist in comparator history.
        // The observation's verified local snapshot is separate bookkeeping.
        if prior.local_key != local_key
            || prior.local.is_dir
            || prior.local.modified.is_none()
            || prior.local.modified == Some(UNSETTLED_BASELINE)
            || prior.local.size != local.size
            || prior.local.modified != local.modified
        {
            return None;
        }
        let listed = &prior.listed;
        (Some(prior.scope.as_str()) == scope
            && listed.path == remote.path
            && listed.name == remote.name
            && listed.size == remote.size
            && listed.modified == remote.modified
            && listed.is_dir == remote.is_dir
            && listed.checksum == remote.checksum
            && listed.checksum_alg == remote.checksum_alg)
            .then_some(prior)
    }

    /// Mutation attempts retire metadata observations even if the write failed.
    fn retain_remote_observations(
        &self,
        mut observations: HashMap<String, CloudRemoteObservation>,
        rows: &[FileComparison],
    ) -> HashMap<String, CloudRemoteObservation> {
        let Ok(revoked) = self.revoked_receipts.lock() else {
            return HashMap::new();
        };
        for row in rows {
            let local = row
                .local_relative_path
                .as_deref()
                .unwrap_or(&row.relative_path);
            if revoked.contains(local)
                || row
                    .baseline_key
                    .as_ref()
                    .is_some_and(|key| revoked.contains(key))
            {
                observations.remove(
                    row.remote_relative_path
                        .as_deref()
                        .unwrap_or(&row.relative_path),
                );
            }
        }
        observations
    }

    fn bind_receipt_scope(&self, config: &CloudConfig, base: String) -> Option<String> {
        use sha2::Digest;
        match &self.connection_identity {
            Some(Some(identity)) => Some(format!(
                "{:x}",
                sha2::Sha256::digest(format!("{base}:{identity}").as_bytes())
            )),
            Some(None) => None,
            None if config.server_profile.is_empty() => Some(base),
            None => None,
        }
    }

    /// Match both actual path identities and the side this transfer established.
    fn cloud_receipt_for(
        &self,
        config: &CloudConfig,
        row: &FileComparison,
    ) -> Option<CloudTransferReceipt> {
        let local = row
            .local_relative_path
            .as_deref()
            .unwrap_or(&row.relative_path);
        let remote = row
            .remote_relative_path
            .as_deref()
            .unwrap_or(&row.relative_path);
        let scope = self.effective_receipt_scope(config)?;
        let receipts = self.cloud_receipts.lock().ok()?;
        let matches = |receipt: &&CloudTransferReceipt| {
            receipt.remote_key == remote
                && receipt.destination_side == config.sync_direction
                && receipt.scope == scope
        };
        receipts
            .get(local)
            .filter(matches)
            .or_else(|| {
                if row.local_info.is_none() {
                    row.baseline_key
                        .as_ref()
                        .and_then(|key| receipts.get(key))
                        .filter(matches)
                } else {
                    None
                }
            })
            .cloned()
    }

    /// Keep comparator history distinct from the authority used by background Update.
    fn apply_cloud_authority(&self, config: &CloudConfig, rows: &mut [FileComparison]) {
        if config.update_only && config.sync_direction != CompareDirection::Bidirectional {
            for row in rows {
                // When the remote source is absent, the generic classifier may project its
                // local spelling. Only the exact counterpart recorded by this transfer is probed.
                if row.remote_info.is_none() && row.local_info.is_some() {
                    let local = row
                        .local_relative_path
                        .as_deref()
                        .unwrap_or(&row.relative_path);
                    let projected = row
                        .remote_relative_path
                        .as_deref()
                        .unwrap_or(&row.relative_path);
                    if projected == local {
                        let recorded = self
                            .cloud_receipts
                            .lock()
                            .ok()
                            .and_then(|receipts| receipts.get(local).cloned());
                        if let Some(receipt) = recorded.filter(|receipt| {
                            receipt.destination_side == config.sync_direction
                                && Some(receipt.scope.clone())
                                    == self.effective_receipt_scope(config)
                        }) {
                            row.remote_relative_path = Some(receipt.remote_key);
                        }
                    }
                }
                row.previously_synced = self.cloud_receipt_for(config, row).is_some();
            }
        }
    }

    /// Compare metadata with the destination actually left by the last stabilized transfer.
    fn receipt_matches(
        config: &CloudConfig,
        receipt: &CloudTransferReceipt,
        size: u64,
        modified: Option<DateTime<Utc>>,
    ) -> bool {
        !receipt.destination.is_dir
            && receipt.destination.modified.is_some()
            && receipt.destination.modified != Some(UNSETTLED_BASELINE)
            && receipt.destination.size == size
            && if Self::is_pre_utc_fix_filelu_receipt(config, receipt) {
                // Its time is the old reading, never a real instant: an exact
                // match would accept a same-size file uploaded 4 or 5 hours
                // before the one AeroCloud wrote (moved in, or restored from a
                // version or the trash, keeps its upload time).
                Self::pre_utc_fix_filelu_receipt(config, receipt, modified)
            } else {
                receipt.destination.modified == modified
            }
    }

    /// Whether `receipt` is a FileLu upload receipt saved before FileLu times
    /// were read as US Eastern: unmarked, on the remote side, for a FileLu
    /// pair. Its time is the old reading of FileLu's clock, so it is compared
    /// only through [`Self::pre_utc_fix_filelu_receipt`].
    fn is_pre_utc_fix_filelu_receipt(config: &CloudConfig, receipt: &CloudTransferReceipt) -> bool {
        config.protocol_type == "filelu"
            && !receipt.utc_remote_time
            && receipt.destination_side == CompareDirection::LocalToRemote
    }

    /// Only for FileLu upload receipts written before FileLu times were read
    /// as US Eastern (4.2.6 and earlier): such a receipt holds the old reading,
    /// 4 or 5 hours early, of the very time FileLu still lists. Without this
    /// every such file would read as changed on the server, and a local
    /// deletion would never reach it. The first saved cycle rewrites those
    /// receipts with the real time ([`Self::refresh_pre_utc_fix_filelu_receipts`]),
    /// so this branch only serves receipts that cycle has not seen yet.
    ///
    /// A receipt marked `utc_remote_time` (minted or migrated since the fix)
    /// never matches this way: its time is already the real one, and reading
    /// the listed time back 4 or 5 hours would let a same-size replacement
    /// uploaded exactly that much later pass as the file AeroCloud wrote.
    fn pre_utc_fix_filelu_receipt(
        config: &CloudConfig,
        receipt: &CloudTransferReceipt,
        modified: Option<DateTime<Utc>>,
    ) -> bool {
        Self::is_pre_utc_fix_filelu_receipt(config, receipt)
            && modified
                .and_then(crate::providers::filelu::pre_utc_fix_reading)
                .is_some_and(|old| receipt.destination.modified == Some(old))
    }

    /// Rewrite, with the real time, every FileLu upload receipt written before
    /// FileLu times were read as US Eastern whose file this cycle listed on the
    /// server with the same size, so the old reading does not outlive the
    /// first saved cycle, within the active receipt scope only. Only the time
    /// changes, and the receipt is marked
    /// `utc_remote_time` so the old reading is never tried on it again: a
    /// receipt is never minted, moved or extended here.
    fn refresh_pre_utc_fix_filelu_receipts(
        receipts: &mut HashMap<String, CloudTransferReceipt>,
        rows: &[FileComparison],
        config: &CloudConfig,
        scope: Option<&str>,
    ) {
        // Only receipts of the connection this cycle listed: a cycle under
        // another account or root must not touch them.
        let Some(scope) = scope else {
            return;
        };
        for row in rows.iter().filter(|row| !row.is_dir) {
            let Some(listed) = row.remote_info.as_ref().filter(|info| !info.is_dir) else {
                continue;
            };
            let local = row
                .local_relative_path
                .as_deref()
                .unwrap_or(&row.relative_path);
            let remote = row
                .remote_relative_path
                .as_deref()
                .unwrap_or(&row.relative_path);
            let Some(receipt) = receipts
                .get_mut(local)
                .filter(|receipt| receipt.remote_key == remote && receipt.scope == scope)
            else {
                continue;
            };
            if !receipt.destination.is_dir
                && receipt.destination.size == listed.size
                && Self::pre_utc_fix_filelu_receipt(config, receipt, listed.modified)
            {
                receipt.destination.modified = listed.modified;
                receipt.utc_remote_time = true;
            }
        }
    }

    /// Changed or unverifiable destination-only files require an explicit foreground decision.
    fn changed_destination_reason(
        &self,
        config: &CloudConfig,
        row: &FileComparison,
    ) -> Option<String> {
        if !config.update_only || config.preserve_remote_deletes || row.is_dir {
            return None;
        }
        let destination = match config.sync_direction {
            CompareDirection::LocalToRemote if row.local_info.is_none() => row.remote_info.as_ref(),
            CompareDirection::RemoteToLocal if row.remote_info.is_none() => row.local_info.as_ref(),
            _ => return None,
        }?;
        let receipt = self.cloud_receipt_for(config, row)?;
        (!Self::receipt_matches(config, &receipt, destination.size, destination.modified)).then(||
            "Destination changed or cannot be verified against the last AeroCloud transfer; kept. Review both sides in AeroSync before deciding on deletion.".to_string())
    }

    /// Revoke persisted proof before an attempted mutation; error writeback saves it too.
    /// Keep the cycle's planning snapshot immutable so baseline writeback still
    /// resolves a successfully executed delete as a delete, rather than a Skip.
    fn revoke_cloud_receipt(&self, row: &FileComparison) {
        let local = row
            .local_relative_path
            .as_deref()
            .unwrap_or(&row.relative_path);
        let keys = std::iter::once(local).chain(row.baseline_key.as_deref());
        for key in keys {
            if let Ok(mut revoked) = self.revoked_receipts.lock() {
                revoked.insert(key.to_string());
            }
        }
    }

    /// Mint proof only from completed, stabilized Cloud transfers, never Skip or mirrored rows.
    fn receipts_after(
        &self,
        rows: &[FileComparison],
        config: &CloudConfig,
        prior: Option<&SyncIndex>,
        files: &HashMap<String, SyncIndexEntry>,
        captured_root: Option<LocalRootIdentity>,
    ) -> HashMap<String, CloudTransferReceipt> {
        let mut receipts = prior
            .map(|index| index.cloud_receipts.clone())
            .unwrap_or_default();
        receipts.retain(|key, _| {
            files.contains_key(key)
                && prior.is_none_or(|index| !index.unverified_keys.contains(key))
        });
        if let Ok(revoked) = self.revoked_receipts.lock() {
            for key in revoked.iter() {
                receipts.remove(key);
            }
        }
        Self::refresh_pre_utc_fix_filelu_receipts(
            &mut receipts,
            rows,
            config,
            self.effective_receipt_scope(config).as_deref(),
        );
        // A root swapped after the last successful transfer cannot inherit that
        // transfer's proof. Keep old scopes and persisted revocations, but never
        // mint or rebind a receipt to the replacement directory.
        if captured_root.is_none() || LocalRootIdentity::read(&config.local_folder) != captured_root
        {
            return receipts;
        }
        let Some(root_key) = self.cached_receipt_root_key(config, captured_root) else {
            return receipts;
        };
        let Some(scope) =
            self.bind_receipt_scope(config, Self::receipt_scope_with_key(config, Some(root_key)))
        else {
            return receipts;
        };
        let Ok(landed) = self.landed.lock() else {
            return receipts;
        };
        for row in rows
            .iter()
            .filter(|row| !row.is_dir && !row.name_match_blocked)
        {
            let local = row
                .local_relative_path
                .as_deref()
                .unwrap_or(&row.relative_path);
            let Some(done) = landed.get(&row.relative_path) else {
                continue;
            };
            receipts.remove(local);
            if done.modified == UNSETTLED_BASELINE
                || done.root_identity.is_some_and(|r| Some(r) != captured_root)
            {
                continue;
            }
            let (destination_side, destination) = match done.destination_side {
                CompareDirection::LocalToRemote => {
                    let Some(size) = done.remote_size else {
                        continue;
                    };
                    (
                        CompareDirection::LocalToRemote,
                        SyncIndexEntry {
                            size,
                            modified: done.remote_modified,
                            is_dir: false,
                            uploaded_at: None,
                        },
                    )
                }
                CompareDirection::RemoteToLocal => {
                    let Some(size) = done.size else {
                        continue;
                    };
                    (
                        CompareDirection::RemoteToLocal,
                        SyncIndexEntry {
                            size,
                            modified: Some(done.modified),
                            is_dir: false,
                            uploaded_at: None,
                        },
                    )
                }
                _ => continue,
            };
            receipts.insert(
                local.to_string(),
                CloudTransferReceipt {
                    scope: scope.clone(),
                    remote_key: row
                        .remote_relative_path
                        .as_deref()
                        .unwrap_or(&row.relative_path)
                        .to_string(),
                    destination_side,
                    destination,
                    utc_remote_time: true,
                },
            );
        }
        receipts
    }

    /// Resolve the action for a comparison EXACTLY as the executor does, so the
    /// post-sync baseline is derived from the same decision that actually ran.
    /// Conflicts/size mismatches go through the configured conflict strategy;
    /// every other status goes through the central `decide_sync_action`.
    /// Directory deletes are downgraded to `Skip`: AeroCloud removes files, not
    /// directories, so counting or executing a dir delete would inflate the
    /// report and orphan the tree.
    fn resolve_action(
        &self,
        config: &CloudConfig,
        comparison: &FileComparison,
        policy: UpdatePolicy,
    ) -> SyncAction {
        if comparison.name_match_blocked {
            return SyncAction::Skip;
        }
        // On Windows a key containing `\` cannot name a file of its own: the
        // local scan keys with `/`, so such a key only comes from a remote
        // object whose name holds a literal backslash, and `join` would turn it
        // into a path that aliases the nested file (`sub\b.txt` IS
        // `sub/b.txt`). Downloading it overwrites that file with another
        // object's contents, and deleting it acts on a name the user cannot
        // see. Before G111 this scanner created exactly such objects on Unix
        // servers; they are left alone here rather than guessed at.
        #[cfg(windows)]
        if comparison.relative_path.contains('\\') {
            return SyncAction::Skip;
        }
        let left_unsettled = || {
            self.left_unsettled
                .lock()
                .is_ok_and(|left| left.contains(&comparison.relative_path))
        };
        if config.update_only && config.sync_direction != CompareDirection::Bidirectional {
            if left_unsettled() {
                return SyncAction::AskUser;
            }
            if self
                .changed_destination_reason(config, comparison)
                .is_some()
            {
                return SyncAction::Skip;
            }
            let orphan = match config.sync_direction {
                CompareDirection::LocalToRemote => {
                    comparison.local_info.is_none() && comparison.remote_info.is_some()
                }
                CompareDirection::RemoteToLocal => {
                    comparison.remote_info.is_none() && comparison.local_info.is_some()
                }
                _ => false,
            };
            if orphan && !comparison.is_dir && self.cloud_receipt_for(config, comparison).is_none()
            {
                return SyncAction::Skip;
            }
            return policy.action(config, comparison);
        }
        let action = match &comparison.status {
            // A file a previous cycle left unsettled: the remote holds one of
            // its sends, possibly torn, and a backend that sets its own time
            // makes that send look newer. It is asked, not settled by time or
            // by a preference for the remote; under PreferLocal the local
            // file, complete, is still sent.
            SyncStatus::Conflict | SyncStatus::SizeMismatch
                if matches!(
                    config.conflict_strategy,
                    ConflictStrategy::PreferNewer | ConflictStrategy::PreferRemote
                ) && left_unsettled() =>
            {
                SyncAction::AskUser
            }
            SyncStatus::Conflict | SyncStatus::SizeMismatch => match config.conflict_strategy {
                ConflictStrategy::AskUser => SyncAction::AskUser,
                ConflictStrategy::KeepBoth => SyncAction::KeepBoth,
                ConflictStrategy::PreferLocal => SyncAction::Upload,
                ConflictStrategy::PreferRemote => SyncAction::Download,
                ConflictStrategy::PreferNewer => {
                    let local_time = comparison.local_info.as_ref().and_then(|i| i.modified);
                    let remote_time = comparison.remote_info.as_ref().and_then(|i| i.modified);
                    match (local_time, remote_time) {
                        (Some(l), Some(r)) if l > r => SyncAction::Upload,
                        (Some(l), Some(r)) if r > l => SyncAction::Download,
                        _ => SyncAction::AskUser,
                    }
                }
            },
            _ => decide_sync_action(
                &comparison.status,
                &config.sync_direction,
                comparison.previously_synced,
                config.preserve_remote_deletes,
            ),
        };
        if comparison.is_dir && matches!(action, SyncAction::DeleteLocal | SyncAction::DeleteRemote)
        {
            return SyncAction::Skip;
        }
        action
    }

    /// Note which files a previous cycle left unsettled (see
    /// `left_unsettled`).
    fn remember_unsettled(&self, index: Option<&SyncIndex>) {
        let unsettled = index
            .map(|index| {
                index
                    .files
                    .iter()
                    .filter(|(_, entry)| entry.modified == Some(UNSETTLED_BASELINE))
                    .map(|(path, _)| path.clone())
                    .collect()
            })
            .unwrap_or_default();
        if let Ok(mut left) = self.left_unsettled.lock() {
            *left = unsettled;
        }
    }

    /// How many files would have a delete propagated this cycle.
    fn count_pending_deletes(
        &self,
        config: &CloudConfig,
        comparisons: &[FileComparison],
        policy: UpdatePolicy,
    ) -> usize {
        comparisons
            .iter()
            .filter(|c| {
                matches!(
                    self.resolve_action(config, c, policy),
                    SyncAction::DeleteLocal | SyncAction::DeleteRemote
                )
            })
            .count()
    }

    /// Whether the delete-propagation safety gate should trip this cycle. Trips
    /// when a prior baseline existed AND either the scan that produced the
    /// listings was incomplete, or a whole side is empty, or the pending deletes
    /// exceed half of the prior baseline: a mass disappearance is far more likely
    /// a transient/partial listing failure than a deliberate user delete. The
    /// floor keeps tiny folders from tripping on a legitimate "delete most of a
    /// 3-file folder".
    ///
    /// Half of the entries `with_authority`: the others
    /// ([`Self::count_with_authority`]) can cause no delete, and counted they
    /// would let every file that can be deleted go. The floor stays on the whole
    /// baseline, the size of the folder.
    ///
    /// `scan_incomplete` is the only signal that does not reason about counts: a
    /// scanner that swallowed a listing error returns a map that LOOKS complete,
    /// so the files it could not see are indistinguishable from files the user
    /// deleted. Any count-based heuristic is downstream of a lie, hence the
    /// unconditional trip. (CLAUDE-AV-B3-11)
    fn delete_safety_trips(
        prior_count: usize,
        with_authority: usize,
        local_empty: bool,
        remote_empty: bool,
        pending_deletes: usize,
        scan_incomplete: bool,
    ) -> bool {
        if prior_count == 0 {
            return false;
        }
        if scan_incomplete {
            return true;
        }
        if local_empty || remote_empty {
            return true;
        }
        prior_count >= MASS_DELETE_FLOOR && pending_deletes * 2 > with_authority
    }

    /// The entries of the baseline that can cause a delete: files, whose last
    /// transfer settled, of this setup.
    fn count_with_authority(index: &SyncIndex) -> usize {
        index
            .files
            .iter()
            .filter(|(key, entry)| {
                !entry.is_dir
                    && entry.modified != Some(UNSETTLED_BASELINE)
                    && !index.history_only_keys.contains(*key)
            })
            .count()
    }

    /// Bound deletion of proven, unchanged Cloud destinations against the
    /// complete destination count on every full scan.
    fn update_delete_safety_trips(pending_deletes: usize, destination_files: usize) -> bool {
        pending_deletes >= MASS_DELETE_FLOOR && pending_deletes > destination_files / 2
    }

    /// Persist the post-sync baseline so the NEXT cycle can tell a deleted file
    /// (was baselined, now gone on one side) from a genuinely new file (never
    /// baselined). See [`Self::post_sync_baseline`] for how it is computed.
    /// Wrapper around `begin_sync_intents_if_observed` so tests can inject a
    /// token creation failure (7AOzFw) and recovery writeback never replaces a
    /// newer run's active fence on the same destination key (7Abf08).
    fn begin_keepboth_intents_checked(
        &self,
        local: &str,
        remote: &str,
        paths: &[String],
        expected_active: &HashMap<String, String>,
    ) -> Result<Vec<String>, String> {
        #[cfg(test)]
        if let Some(hook) = &self.before_intent_begin {
            hook();
        }
        #[cfg(test)]
        if self.fail_keepboth_intent_begin {
            return Err("injected KeepBoth intent begin failure".to_string());
        }
        crate::sync::begin_sync_intents_if_observed(local, remote, paths, expected_active)
    }

    fn expected_active_tokens_for(&self, prior: Option<&SyncIndex>) -> HashMap<String, String> {
        let mut expected = prior
            .map(|idx| idx.pending_recovery_tokens.clone())
            .unwrap_or_default();
        if let Ok(fences) = self.keepboth_fence_tokens.lock() {
            for pairs in fences.values() {
                for (path, token) in pairs {
                    expected.insert(path.clone(), token.clone());
                }
            }
        }
        expected
    }

    fn save_post_sync_index(
        &self,
        plan: &SyncPlan,
        result: &mut SyncOperationResult,
        config: &CloudConfig,
    ) {
        // Only persist on a clean run (no errors) to avoid advancing the
        // "last known good" snapshot on a partial/broken cycle. The one thing
        // such a cycle still records is the sentinel of a file that kept
        // changing while it uploaded: without it the next cycle reads the
        // remote's last send, possibly torn, as the newer copy.
        if !result.errors.is_empty() {
            let saves = self.save_unsettled_into(
                &plan.local_str,
                &plan.remote_str,
                &plan.comparisons,
                plan.index.as_ref(),
                plan.stored_date,
                config.server_profile_id.as_deref(),
                Some((config, plan.update_policy.root_identity)),
                &mut result.errors,
            );
            // Nothing after the takeover wrote the index: what it withholds
            // stays withheld, and the user is told why.
            if let Some(e) = plan.takeover_unsaved.as_ref().filter(|_| !saves) {
                result
                    .errors
                    .push(format!("Failed to save AeroCloud sync index: {e}"));
            }
            return;
        }
        let mut rows = plan.comparisons.clone();
        rows.extend(plan.mirrored.iter().cloned());
        let mut files =
            self.post_sync_baseline(&rows, config, plan.index.as_ref(), plan.update_policy);
        // Gone on both sides: nothing left to track. Kept, the entry would
        // read a file created later at the same path as synced, and deleted.
        for key in &plan.gone_on_both {
            files.remove(key);
        }
        let remote_spellings = crate::sync::spellings_after_baseline(
            &rows,
            plan.index.as_ref().map(|index| &index.remote_spellings),
            &files,
        );
        let cloud_receipts = self.receipts_after(
            &rows,
            config,
            plan.index.as_ref(),
            &files,
            plan.update_policy.root_identity,
        );
        let mut idx = SyncIndex {
            // The profile this pair syncs with, so that a switch of that
            // profile's client can move the baseline (Requested 79).
            profile_id: config.server_profile_id.clone(),
            // Carried over from #854 when the two branches met here: the index
            // this writes is a v2 index, and a freshly written one has nothing
            // unverified in it, because `unverified_keys` marks only the keys a
            // migration rewrote on read.
            version: SYNC_INDEX_VERSION,
            last_sync: Utc::now(),
            local_path: plan.local_str.clone(),
            remote_path: plan.remote_str.clone(),
            files,
            remote_spellings,
            cloud_receipts,
            cloud_remote_metadata: self
                .retain_remote_observations(plan.remote_observations.clone(), &rows),
            unverified_keys: Default::default(),
            pending_recovery_keys: Default::default(),
            pending_recovery_tokens: Default::default(),
            target_identity: None,
            // The folder this run opened (`history_serves_dav_folder`).
            dav_folder: self.dav_folder.as_ref().map(|target| target.opened.clone()),
            // An index this cycle could not take over (an incomplete scan)
            // keeps the setup it was read with, and stays history.
            setup_id: plan
                .index
                .as_ref()
                .map_or_else(|| config.setup_id.clone(), |index| index.setup_id.clone()),
            withheld_keys: self.still_withheld(
                &rows,
                config,
                plan.index.as_ref(),
                plan.update_policy,
            ),
            history_only_keys: Default::default(),
            read_seq: plan.index.as_ref().and_then(|index| index.read_seq),
            stored_date: None,
        };
        // KeepBoth intent tokens are published only while the local root is
        // the one the cycle captured; after a root swap the old baselines must
        // not pass the stale-publication check (7AOzFr). A missing captured
        // root counts as a mismatch.
        let root_unchanged = plan.update_policy.root_identity.is_some()
            && LocalRootIdentity::read(&config.local_folder) == plan.update_policy.root_identity;
        let (keepboth_tokens, conditional_retire_tokens) = {
            let kb_rels = self
                .keepboth_landed
                .lock()
                .map(|rows| rows.clone())
                .unwrap_or_default();
            let kb_owned_map = self
                .keepboth_landed_owned
                .lock()
                .map(|rows| rows.clone())
                .unwrap_or_default();
            let landed = self
                .landed
                .lock()
                .map(|rows| rows.clone())
                .unwrap_or_default();
            let mut kb_exact_keys: Vec<String> = Vec::new();
            let mut fallback_rows_by_rel: Option<HashMap<&str, Vec<&FileComparison>>> = None;
            for rel in &kb_rels {
                let owned_keys: Vec<String> = if let Some(owned) = kb_owned_map.get(rel) {
                    owned.clone()
                } else {
                    let mut keys = vec![rel.clone()];
                    let by_rel = fallback_rows_by_rel.get_or_insert_with(|| {
                        let mut map: HashMap<&str, Vec<&FileComparison>> = HashMap::new();
                        for r in &rows {
                            map.entry(r.relative_path.as_str()).or_default().push(r);
                        }
                        map
                    });
                    if let Some(matched) = by_rel.get(rel.as_str()) {
                        for row in matched {
                            keys.extend(Self::row_owned_keys(row));
                        }
                    }
                    keys
                };
                // Require the KeepBoth download to have landed on the captured
                // root (not a replacement root in an A -> B -> A swap, and not
                // missing a landing observation; 7Aa1QV).
                let landed_on_captured_root = landed.get(rel).is_some_and(|done| {
                    done.modified != UNSETTLED_BASELINE
                        && plan.update_policy.root_identity.is_some()
                        && done.root_identity == plan.update_policy.root_identity
                });
                if !root_unchanged || !landed_on_captured_root {
                    for key in &owned_keys {
                        Self::drop_exact_key(&mut idx, key);
                    }
                } else {
                    kb_exact_keys.extend(owned_keys);
                }
            }
            let kb_exact_keys = Self::dedup_exact_paths(kb_exact_keys);
            // Also retire durable recovery fences for any non-KeepBoth row
            // that completed a verified transfer in this clean cycle (7AW0GU).
            // Match by exact row-owned keys (never collapsing by NFC) so an
            // independent Unicode twin cannot retire the other twin's active
            // recovery fence (7AYfRH). Observed alias fence tokens are retired
            // conditionally (`WHERE pair=?1 AND token=?2`) instead of minting a
            // new intent on the alias key, so a newer run's replacement fence
            // is never overwritten (7Aa1QT).
            let mut recovery_publish_keys: Vec<String> = Vec::new();
            let mut conditional_retire: Vec<String> = Vec::new();
            if root_unchanged {
                if let Some(prior) = plan.index.as_ref() {
                    if !prior.pending_recovery_keys.is_empty() {
                        let pending_exact: std::collections::HashSet<&str> = prior
                            .pending_recovery_keys
                            .iter()
                            .filter(|k| prior.unverified_keys.contains(*k))
                            .map(String::as_str)
                            .collect();
                        for row in &rows {
                            let Some(done) = landed.get(&row.relative_path) else {
                                continue;
                            };
                            if done.modified == UNSETTLED_BASELINE
                                || plan.update_policy.root_identity.is_none()
                                || done.root_identity != plan.update_policy.root_identity
                            {
                                continue;
                            }
                            let key = row
                                .local_relative_path
                                .as_deref()
                                .unwrap_or(&row.relative_path);
                            let matches_exact = !row.recovery_fence_keys.is_empty()
                                || Self::row_owned_keys(row)
                                    .iter()
                                    .any(|k| pending_exact.contains(k.as_str()))
                                || row
                                    .remote_relative_path
                                    .as_deref()
                                    .is_some_and(|r| pending_exact.contains(r));
                            if idx.files.contains_key(key) && matches_exact {
                                recovery_publish_keys.push(key.to_string());
                                conditional_retire
                                    .extend(row.recovery_fence_tokens.iter().cloned());
                            }
                        }
                    }
                }
            }
            let conditional_retire = Self::dedup_exact_paths(conditional_retire);
            // Only publish exact keys that actually exist in `idx.files`
            // for landed KeepBoth rows (plus verified recovery transfers;
            // 7AaEWr), falling back to `kb_exact_keys` if none matched.
            let mut publish_paths: Vec<String> = kb_exact_keys
                .iter()
                .filter(|key| idx.files.contains_key(*key))
                .cloned()
                .collect();
            if publish_paths.is_empty() && !kb_exact_keys.is_empty() {
                publish_paths = kb_exact_keys.clone();
            }
            publish_paths.extend(recovery_publish_keys.iter().cloned());
            let publish_paths = Self::dedup_exact_paths(publish_paths);
            if publish_paths.is_empty() {
                (Vec::new(), conditional_retire)
            } else {
                let expected_active = self.expected_active_tokens_for(plan.index.as_ref());
                match self.begin_keepboth_intents_checked(
                    &idx.local_path,
                    &idx.remote_path,
                    &publish_paths,
                    &expected_active,
                ) {
                    Ok(tokens) => (tokens, conditional_retire),
                    Err(e) => {
                        // Never publish a KeepBoth or recovery baseline whose
                        // intent tokens are missing or superseded by a newer
                        // run's active fence; drop only the exact owned keys
                        // and keep observed fences active (7AOzFw, 7AWzXe,
                        // 7Abf08).
                        result.errors.push(format!(
                            "KeepBoth intent creation failed for {} path(s): {}",
                            publish_paths.len(),
                            e
                        ));
                        for key in kb_exact_keys.iter().chain(recovery_publish_keys.iter()) {
                            Self::drop_exact_key(&mut idx, key);
                        }
                        (Vec::new(), Vec::new())
                    }
                }
            }
        };
        #[cfg(test)]
        if let Some(hook) = &self.before_index_save {
            hook();
        }
        // Re-check LocalRootIdentity right inside the SQLite commit transaction
        // whenever publishing KeepBoth or recovery baselines so a root swap
        // between the initial check and the write never commits a baseline or
        // retires recovery fences against a replacement root (7AaEWT, 7Aa1Qz).
        let commit_root_check = || -> Result<(), String> {
            if plan.update_policy.root_identity.is_some()
                && LocalRootIdentity::read(&config.local_folder) == plan.update_policy.root_identity
            {
                Ok(())
            } else {
                Err("Local root changed before index commit".to_string())
            }
        };
        let publishes_landings =
            !keepboth_tokens.is_empty() || !conditional_retire_tokens.is_empty();
        let save_res = crate::sync::save_sync_index_read_at(
            &idx,
            &keepboth_tokens,
            &conditional_retire_tokens,
            plan.stored_date,
            publishes_landings.then_some(&commit_root_check as &dyn Fn() -> Result<(), String>),
        );
        if let Err(e) = save_res {
            // Another run published since this one read the index. Its index
            // stays, and the next cycle compares with it.
            let changed = e == crate::sync::INDEX_CHANGED;
            if changed {
                self.add_unsent_to_newer_index(&idx);
            }
            let root_changed = e.contains("Local root changed before index commit");
            let superseded = e.contains("Sync intent was superseded");
            // Saving the index failed after `begin_keepboth_intents` minted new
            // active tokens for already-landed KeepBoth / recovery downloads:
            // - if the local root swapped, a newer intent superseded this
            //   run or another run published, keep the fences active (and do
            //   NOT publish the baseline) so the next scan protects the
            //   remote file;
            // - otherwise retire ONLY those exact tokens (`WHERE pair=?1 AND
            //   token=?2`) so a disk error does not rearm KeepBoth (7AOzFw).
            if !keepboth_tokens.is_empty() && !root_changed && !superseded && !changed {
                if let Err(retire_err) = crate::sync::retire_sync_intent_tokens(
                    &idx.local_path,
                    &idx.remote_path,
                    &keepboth_tokens,
                ) {
                    tracing::warn!(
                        "Failed to retire KeepBoth tokens after index save error: {}",
                        retire_err
                    );
                }
            }
            tracing::warn!("Failed to save AeroCloud sync index: {}", e);
            result
                .errors
                .push(format!("Failed to save AeroCloud sync index: {}", e));
        } else {
            tracing::debug!(
                "Saved AeroCloud sync index for pair ({} tracked files)",
                idx.files.len()
            );
        }
    }

    /// `idx` was refused because another run published since this one read the
    /// index. Add to the newer one only the files this run sent and could not
    /// settle ([`crate::sync::add_unsent_to_stored_index`]).
    fn add_unsent_to_newer_index(&self, idx: &SyncIndex) {
        let mut sent: Vec<String> = self
            .unsettled
            .lock()
            .map(|paths| paths.clone())
            .unwrap_or_default();
        // The watcher's pass has already reported, and forgotten, the first.
        if let Ok(landed) = self.landed.lock() {
            sent.extend(
                landed
                    .iter()
                    .filter(|(_, done)| done.modified == UNSETTLED_BASELINE)
                    .map(|(path, _)| path.clone()),
            );
        }
        let unsent = sent
            .into_iter()
            .filter_map(|path| {
                let entry = idx.files.get(&path)?;
                (entry.modified == Some(UNSETTLED_BASELINE)).then(|| (path, entry.clone()))
            })
            .collect();
        if let Err(e) =
            crate::sync::add_unsent_to_stored_index(idx, unsent, self.dav_folder.as_ref())
        {
            tracing::warn!(
                "Failed to record the unsettled uploads in the newer AeroCloud index: {e}"
            );
        }
    }

    /// Record in the prior index, and in nothing else, the sentinel of each
    /// file of this cycle that kept changing while it uploaded. False when there
    /// was nothing to record, and so no save; one that fails is in `errors`.
    #[allow(clippy::too_many_arguments)]
    fn save_unsettled_into(
        &self,
        local: &str,
        remote: &str,
        comparisons: &[FileComparison],
        prior_index: Option<&SyncIndex>,
        stored_date: Option<DateTime<Utc>>,
        profile_id: Option<&str>,
        transfer_context: Option<(&CloudConfig, Option<LocalRootIdentity>)>,
        errors: &mut Vec<String>,
    ) -> bool {
        let unsettled = self
            .unsettled
            .lock()
            .map(|unsettled| unsettled.clone())
            .unwrap_or_default();
        let revoked = self
            .revoked_receipts
            .lock()
            .map(|keys| keys.clone())
            .unwrap_or_default();
        let dropped = self
            .dropped_baselines
            .lock()
            .map(|keys| keys.clone())
            .unwrap_or_default();
        let keepboth_landed = self
            .keepboth_landed
            .lock()
            .map(|keys| keys.clone())
            .unwrap_or_default();
        let keepboth_landed_owned = self
            .keepboth_landed_owned
            .lock()
            .map(|rows| rows.clone())
            .unwrap_or_default();
        let keepboth_restored = self
            .keepboth_restored
            .lock()
            .map(|keys| keys.clone())
            .unwrap_or_default();
        let landed_snapshot = self
            .landed
            .lock()
            .map(|rows| rows.clone())
            .unwrap_or_default();
        let has_landed_recovery = prior_index.is_some_and(|prior| {
            if prior.pending_recovery_keys.is_empty() {
                return false;
            }
            let pending_exact: std::collections::HashSet<&str> = prior
                .pending_recovery_keys
                .iter()
                .filter(|k| prior.unverified_keys.contains(*k))
                .map(String::as_str)
                .collect();
            comparisons.iter().any(|row| {
                landed_snapshot
                    .get(&row.relative_path)
                    .is_some_and(|done| done.modified != UNSETTLED_BASELINE)
                    && (!row.recovery_fence_keys.is_empty()
                        || Self::row_owned_keys(row)
                            .iter()
                            .any(|k| pending_exact.contains(k.as_str()))
                        || row
                            .remote_relative_path
                            .as_deref()
                            .is_some_and(|r| pending_exact.contains(r)))
            })
        });
        if unsettled.is_empty()
            && revoked.is_empty()
            && dropped.is_empty()
            && keepboth_landed.is_empty()
            && keepboth_restored.is_empty()
            && !has_landed_recovery
            && self
                .kept_from_download
                .lock()
                .map_or(true, |kept| kept.is_empty())
        {
            return false;
        }
        // KeepBoth tokens are published only while the local root is the one
        // the cycle captured; a missing captured root counts as a mismatch
        // (7AOzFr).
        let root_unchanged = match transfer_context {
            Some((config, captured_root)) => {
                captured_root.is_some()
                    && LocalRootIdentity::read(&config.local_folder) == captured_root
            }
            None => true,
        };
        let mut idx = prior_index.cloned().unwrap_or_else(|| SyncIndex {
            profile_id: None,
            version: SYNC_INDEX_VERSION,
            last_sync: Utc::now(),
            local_path: local.to_string(),
            remote_path: remote.to_string(),
            files: HashMap::new(),
            remote_spellings: Default::default(),
            cloud_receipts: Default::default(),
            cloud_remote_metadata: Default::default(),
            unverified_keys: Default::default(),
            pending_recovery_keys: Default::default(),
            pending_recovery_tokens: Default::default(),
            target_identity: None,
            dav_folder: None,
            setup_id: transfer_context.and_then(|(config, _)| config.setup_id.clone()),
            withheld_keys: Default::default(),
            history_only_keys: Default::default(),
            read_seq: None,
            stored_date: None,
        });
        // The prior's date would hide this publication from another run
        // (`save_sync_index_if_unchanged`).
        idx.last_sync = Utc::now();
        // The prior index was migrated when it was loaded, and the keys the
        // migration could not vouch for are not saved with it: written back
        // they would be trusted, and a file never synced would read as synced
        // (its local copy deleted the next cycle). Left out, they read as
        // never synced, as the compare reads them now.
        for key in revoked {
            idx.cloud_receipts.remove(&key);
            let remote = idx.remote_spellings.get(&key).unwrap_or(&key);
            idx.cloud_remote_metadata.remove(remote);
        }
        // KeepBoth rows whose download did not land and whose original local
        // path was not restored must not have their old baseline written back
        // from the planning snapshot. Remove only the keys recorded for those
        // rows, never an unrelated stale `remote_spellings` target. A restored
        // row keeps its old baseline while the root is unchanged: the restored
        // copy occupies that path and matches it (7ALiVF).
        for key in &dropped {
            if root_unchanged && keepboth_restored.contains(key) {
                continue;
            }
            Self::drop_exact_key(&mut idx, key);
        }
        idx.cloud_remote_metadata =
            self.retain_remote_observations(idx.cloud_remote_metadata, comparisons);
        let unverified = std::mem::take(&mut idx.unverified_keys);
        idx.files.retain(|path, _| !unverified.contains(path));
        idx.cloud_receipts
            .retain(|path, _| !unverified.contains(path));
        for path in unsettled {
            let size = comparisons
                .iter()
                .find(|c| c.relative_path == path)
                .and_then(|c| c.local_info.as_ref())
                .map_or(0, |info| info.size);
            idx.files.insert(
                path,
                SyncIndexEntry {
                    size,
                    modified: Some(UNSETTLED_BASELINE),
                    is_dir: false,
                    uploaded_at: None,
                },
            );
        }
        self.mark_kept_from_download(&mut idx.files);
        // Their names on the server stay known, as a clean save has it: by the
        // local spelling alone the next upload would make a second file there.
        // An ambiguous pair proves no name.
        for row in comparisons.iter().filter(|row| !row.name_match_blocked) {
            let marked = idx
                .files
                .get(&row.relative_path)
                .is_some_and(|entry| entry.modified == Some(UNSETTLED_BASELINE));
            let remote = row.remote_relative_path.as_ref();
            if let Some(remote) = remote.filter(|name| marked && **name != row.relative_path) {
                idx.remote_spellings
                    .insert(row.relative_path.clone(), remote.clone());
            }
        }
        // Snapshot the root-independent state (prior verified entries + newly
        // recorded UNSETTLED_BASELINE upload sentinels) BEFORE adding any
        // root-dependent KeepBoth/recovery baselines so a late root swap at
        // commit time can still persist unrelated unsettled sentinels while
        // omitting root-dependent entries and retaining recovery fences
        // (7Aa1QX).
        let mut root_swap_fallback_idx = idx.clone();
        // A failure elsewhere must not erase proof of transfers that really
        // completed. Advance landed identities for one-way update-only runs
        // and (only while the local root identity matches the scan's root) for
        // KeepBoth transfers whose prior baseline was dropped before the
        // rename and whose new download landed. Restored KeepBoth rows are
        // published only on an unchanged root as well; after a root swap both
        // restored and landed KeepBoth keys (already retired before rename)
        // must be dropped from the outgoing snapshot so stale-publication does
        // not reject unrelated unsettled-upload sentinels (7AOzFr, 7AWzXk).
        let mut keepboth_publish_paths: Vec<String> = if root_unchanged {
            keepboth_restored.iter().cloned().collect()
        } else {
            for key in &keepboth_restored {
                Self::drop_exact_key(&mut idx, key);
            }
            for rel in &keepboth_landed {
                if let Some(owned) = keepboth_landed_owned.get(rel) {
                    for key in owned {
                        Self::drop_exact_key(&mut idx, key);
                    }
                } else {
                    Self::drop_exact_key(&mut idx, rel);
                }
                for row in comparisons.iter().filter(|r| &r.relative_path == rel) {
                    for key in Self::row_owned_keys(row) {
                        Self::drop_exact_key(&mut idx, &key);
                    }
                }
            }
            Vec::new()
        };
        let mut conditional_retire_tokens: Vec<String> = Vec::new();
        let mut landed_publish_keys: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        if let Some((config, captured_root)) = transfer_context {
            let advance_all_landed =
                config.update_only && config.sync_direction != CompareDirection::Bidirectional;
            let advance_keepboth = !keepboth_landed.is_empty() && root_unchanged;
            let advance_recovery = has_landed_recovery && root_unchanged;
            if advance_all_landed || advance_keepboth || advance_recovery {
                let pending_recovery_exact: std::collections::HashSet<&str> = prior_index
                    .map(|prior| {
                        prior
                            .pending_recovery_keys
                            .iter()
                            .filter(|k| prior.unverified_keys.contains(*k))
                            .map(String::as_str)
                            .collect()
                    })
                    .unwrap_or_default();
                let mut transferred = Vec::new();
                for row in comparisons
                    .iter()
                    .filter(|row| !row.is_dir && !row.name_match_blocked)
                {
                    let is_kb = advance_keepboth && keepboth_landed.contains(&row.relative_path);
                    let key = row
                        .local_relative_path
                        .as_deref()
                        .unwrap_or(&row.relative_path);
                    let is_recovery = advance_recovery
                        && (!row.recovery_fence_keys.is_empty()
                            || Self::row_owned_keys(row)
                                .iter()
                                .any(|k| pending_recovery_exact.contains(k.as_str()))
                            || row
                                .remote_relative_path
                                .as_deref()
                                .is_some_and(|r| pending_recovery_exact.contains(r)));
                    if !advance_all_landed && !is_kb && !is_recovery {
                        continue;
                    }
                    let Some(done) = landed_snapshot.get(&row.relative_path).filter(|done| {
                        done.modified != UNSETTLED_BASELINE
                            && if is_kb || is_recovery {
                                captured_root.is_some() && done.root_identity == captured_root
                            } else {
                                !done.root_identity.is_some_and(|r| Some(r) != captured_root)
                            }
                    }) else {
                        if is_kb {
                            for owned in Self::row_owned_keys(row) {
                                Self::drop_exact_key(&mut idx, &owned);
                            }
                        }
                        continue;
                    };
                    let Some(size) = done.size else {
                        continue;
                    };
                    if let Some(old) = row.baseline_key.as_ref().filter(|old| old.as_str() != key) {
                        idx.files.remove(old);
                    }
                    idx.files.insert(
                        key.to_string(),
                        SyncIndexEntry {
                            size,
                            modified: Some(done.modified),
                            is_dir: false,
                            uploaded_at: None,
                        },
                    );
                    if is_kb || is_recovery {
                        keepboth_publish_paths.push(key.to_string());
                        landed_publish_keys.insert(key.to_string());
                        if key != row.relative_path {
                            keepboth_publish_paths.push(row.relative_path.clone());
                            landed_publish_keys.insert(row.relative_path.clone());
                        }
                        conditional_retire_tokens.extend(row.recovery_fence_tokens.iter().cloned());
                    }
                    transferred.push(row.clone());
                }
                idx.remote_spellings = crate::sync::spellings_after_baseline(
                    &transferred,
                    Some(&idx.remote_spellings),
                    &idx.files,
                );
                idx.cloud_receipts = self.receipts_after(
                    &transferred,
                    config,
                    Some(&idx),
                    &idx.files,
                    captured_root,
                );
            }
        }
        idx.profile_id = profile_id.map(str::to_string);
        idx.dav_folder = self.dav_folder.as_ref().map(|target| target.opened.clone());
        let mut conditional_retire_tokens = Self::dedup_exact_paths(conditional_retire_tokens);
        let deduped_publish = Self::dedup_exact_paths(keepboth_publish_paths);
        let tokens = if deduped_publish.is_empty() {
            Vec::new()
        } else {
            let expected_active = self.expected_active_tokens_for(prior_index);
            match self.begin_keepboth_intents_checked(
                &idx.local_path,
                &idx.remote_path,
                &deduped_publish,
                &expected_active,
            ) {
                Ok(tokens) => tokens,
                Err(e) => {
                    // Never publish KeepBoth/recovery baselines whose intent
                    // tokens are missing or superseded, and NEVER retire their
                    // observed recovery fences without publishing a baseline
                    // (7AOzFw, 7AWzXe, 7Abf08, 7Abf0_).
                    errors.push(format!(
                        "KeepBoth intent creation failed for {} path(s): {}",
                        deduped_publish.len(),
                        e
                    ));
                    conditional_retire_tokens.clear();
                    for key in &deduped_publish {
                        Self::drop_exact_key(&mut idx, key);
                    }
                    for rel in &keepboth_landed {
                        if let Some(owned) = keepboth_landed_owned.get(rel) {
                            for key in owned {
                                Self::drop_exact_key(&mut idx, key);
                            }
                        }
                    }
                    Vec::new()
                }
            }
        };
        #[cfg(test)]
        if let Some(hook) = &self.before_index_save {
            hook();
        }
        // Revalidate LocalRootIdentity right at the SQLite commit point when
        // publishing KeepBoth or recovery baselines so a root swap after the
        // initial writeback check never commits a recovery baseline or retires
        // its fence (7AaEWY, 7Aa1Qz).
        let landings = transfer_context
            .filter(|_| !tokens.is_empty() || !conditional_retire_tokens.is_empty());
        let commit_root_check = || -> Result<(), String> {
            let Some((config, captured_root)) = landings else {
                return Ok(());
            };
            if captured_root.is_some()
                && LocalRootIdentity::read(&config.local_folder) == captured_root
            {
                Ok(())
            } else {
                Err("Local root changed before index commit".to_string())
            }
        };
        let save_res = crate::sync::save_sync_index_read_at(
            &idx,
            &tokens,
            &conditional_retire_tokens,
            stored_date,
            Some(&commit_root_check),
        );
        if let Err(e) = save_res {
            let root_changed = e.contains("Local root changed before index commit");
            let superseded = e.contains("Sync intent was superseded");
            if root_changed || superseded {
                // Late root swap OR superseded recovery token rejected
                // KeepBoth/recovery baselines: retain all recovery fences,
                // drop all root-dependent KeepBoth and recovery keys from the
                // fallback snapshot, and still persist unrelated
                // UNSETTLED_BASELINE upload sentinels (7Aa1QX, 7Abf1C).
                root_swap_fallback_idx.profile_id = profile_id.map(str::to_string);
                root_swap_fallback_idx.dav_folder =
                    self.dav_folder.as_ref().map(|target| target.opened.clone());
                for key in &keepboth_restored {
                    Self::drop_exact_key(&mut root_swap_fallback_idx, key);
                }
                for key in &landed_publish_keys {
                    Self::drop_exact_key(&mut root_swap_fallback_idx, key);
                }
                for rel in &keepboth_landed {
                    if let Some(owned) = keepboth_landed_owned.get(rel) {
                        for key in owned {
                            Self::drop_exact_key(&mut root_swap_fallback_idx, key);
                        }
                    } else {
                        Self::drop_exact_key(&mut root_swap_fallback_idx, rel);
                    }
                    for row in comparisons.iter().filter(|r| &r.relative_path == rel) {
                        for key in Self::row_owned_keys(row) {
                            Self::drop_exact_key(&mut root_swap_fallback_idx, &key);
                        }
                    }
                }
                if let Err(fallback_err) = crate::sync::save_sync_index_read_at(
                    &root_swap_fallback_idx,
                    &[],
                    &[],
                    stored_date,
                    None,
                ) {
                    if fallback_err == crate::sync::INDEX_CHANGED {
                        self.add_unsent_to_newer_index(&root_swap_fallback_idx);
                    }
                    tracing::warn!(
                        "Failed to persist root-independent unsettled sentinels after root swap/supersession: {}",
                        fallback_err
                    );
                }
            } else if e == crate::sync::INDEX_CHANGED {
                // Another run published since this one read the index: its
                // index stays, and so do the fences, for the next cycle to
                // compare.
                self.add_unsent_to_newer_index(&idx);
            } else {
                // Retire ONLY tokens where EVERY path covered by that token is
                // landed (never a token shared with any `keepboth_restored`
                // path, and never when a root swap aborted commit; 7AOzFw,
                // 7AaEWZ, 7AaEWY).
                let unsafe_tokens: std::collections::HashSet<&str> = deduped_publish
                    .iter()
                    .zip(tokens.iter())
                    .filter(|(p, _)| {
                        keepboth_restored.contains(*p) || !landed_publish_keys.contains(*p)
                    })
                    .map(|(_, tok)| tok.as_str())
                    .collect();
                let mut seen_tokens: std::collections::HashSet<&str> =
                    std::collections::HashSet::new();
                let landed_tokens: Vec<String> = deduped_publish
                    .iter()
                    .zip(tokens.iter())
                    .filter(|(p, tok)| {
                        landed_publish_keys.contains(*p)
                            && !unsafe_tokens.contains(tok.as_str())
                            && seen_tokens.insert(tok.as_str())
                    })
                    .map(|(_, tok)| tok.clone())
                    .collect();
                if !landed_tokens.is_empty() {
                    if let Err(retire_err) = crate::sync::retire_sync_intent_tokens(
                        &idx.local_path,
                        &idx.remote_path,
                        &landed_tokens,
                    ) {
                        tracing::warn!(
                            "Failed to retire KeepBoth tokens after partial index save error: {}",
                            retire_err
                        );
                    }
                }
            }
            tracing::warn!("Failed to save AeroCloud sync index: {}", e);
            errors.push(format!("Failed to save AeroCloud sync index: {}", e));
        }
        true
    }

    /// Restore migrated-key authority only after a complete comparison proves both copies identical.
    fn verify_migrated_baseline(
        prior: &mut SyncIndex,
        locals: &HashMap<String, FileInfo>,
        remotes: &HashMap<String, FileInfo>,
        options: &CompareOptions,
        direction: CompareDirection,
    ) {
        for key in prior.unverified_keys.clone() {
            // A key an interrupted run fenced is unverified for another
            // reason: equal copies do not say which of them the run wrote,
            // so it stays an interrupted-sync conflict for the user, with no
            // baseline and no receipt.
            if prior.pending_recovery_keys.contains(&key) {
                continue;
            }
            let (Some(local), Some(remote)) = (locals.get(&key), remotes.get(&key)) else {
                continue;
            };
            let checked = classify_with_summary(
                HashMap::from([(key.clone(), local.clone())]),
                HashMap::from([(key.clone(), remote.clone())]),
                options,
                None,
            );
            if checked.summary.examined_count == 1
                && checked.summary.identical_count == 1
                && checked.differences.is_empty()
                && checked.mirrored.is_empty()
            {
                if let Some(entry) = Self::baseline_entry_for(
                    &SyncAction::Skip,
                    direction,
                    Some(local),
                    Some(remote),
                    false,
                ) {
                    prior.files.insert(key.clone(), entry);
                    prior.unverified_keys.remove(&key);
                }
            }
        }
    }

    /// Take over the index of an earlier setup, after a scan that saw both
    /// sides whole. A file equal on both sides, now or by what the index
    /// recorded, has its deletion authority back; one on a single side, or
    /// that differs, stays withheld until a cycle transfers it or sees it
    /// equal. Returns whether anything changed that a restart must find.
    fn settle_setup(
        prior: &mut SyncIndex,
        config: &CloudConfig,
        locals: &HashMap<String, FileInfo>,
        remotes: &HashMap<String, FileInfo>,
        quarantined: &std::collections::HashSet<String>,
        options: &CompareOptions,
    ) -> bool {
        let mut changed = prior.setup_id != config.setup_id;
        prior.setup_id = config.setup_id.clone();
        // Names one side holds in more than one Unicode spelling: which of them
        // an entry is about, only the comparison of the whole inventories says.
        let mut twins = std::collections::HashSet::new();
        if !prior.history_only_keys.is_empty() {
            for side in [locals, remotes] {
                let mut seen = std::collections::HashSet::new();
                for name in side.keys().map(|key| crate::sync::nfc_path(key)) {
                    if seen.contains(&name) {
                        twins.insert(name);
                    } else {
                        seen.insert(name);
                    }
                }
            }
        }
        for key in prior.history_only_keys.clone() {
            // An interrupted run, or a migration, withholds it for its own
            // reason, and gives it back in its own way.
            if prior.unverified_keys.contains(&key) {
                continue;
            }
            let remote_key = prior.remote_spellings.get(&key).unwrap_or(&key);
            if [&key, remote_key]
                .iter()
                .any(|name| twins.contains(&crate::sync::nfc_path(name)))
            {
                continue;
            }
            // Its remote side could not be read in this scan.
            if quarantined.contains(&key) || quarantined.contains(remote_key) {
                continue;
            }
            let (Some(local), Some(remote), Some(entry)) = (
                locals.get(&key),
                remotes.get(remote_key),
                prior.files.get(&key),
            ) else {
                continue;
            };
            let identical = |history: Option<&SyncIndex>| {
                let checked = classify_with_summary(
                    HashMap::from([(key.clone(), local.clone())]),
                    HashMap::from([(key.clone(), remote.clone())]),
                    options,
                    history,
                );
                checked.summary.examined_count == 1
                    && checked.summary.identical_count == 1
                    && checked.differences.is_empty()
            };
            if !(local.is_dir && remote.is_dir) {
                let mut history = SyncIndex::new(String::new(), String::new());
                history.files.insert(key.clone(), entry.clone());
                if !identical(Some(&history)) {
                    continue;
                }
                // Equal now, whatever the entry recorded: it is the baseline
                // of this content. Otherwise the entry itself vouches for it.
                if identical(None) {
                    if let Some(entry) = Self::baseline_entry_for(
                        &SyncAction::Skip,
                        config.sync_direction,
                        Some(local),
                        Some(remote),
                        false,
                    ) {
                        prior.files.insert(key.clone(), entry);
                    }
                }
            }
            prior.history_only_keys.remove(&key);
            changed = true;
        }
        prior.withheld_keys = prior.history_only_keys.clone();
        changed
    }

    /// The keys of `prior` that still decide no deletion after the cycle of
    /// `rows`: those it did not transfer. A row left alone (a conflict for the
    /// user, a difference a one-way folder tolerates) has not converged. When
    /// such a row moves its baseline to another spelling
    /// ([`Self::post_sync_baseline`]), the mark goes with it.
    fn still_withheld(
        &self,
        rows: &[FileComparison],
        config: &CloudConfig,
        prior: Option<&SyncIndex>,
        policy: UpdatePolicy,
    ) -> std::collections::HashSet<String> {
        let mut withheld = prior
            .map(|index| index.withheld_keys.clone())
            .unwrap_or_default();
        if withheld.is_empty() {
            return withheld;
        }
        let Ok(refused) = self.withheld_updates.lock().map(|rows| rows.clone()) else {
            return withheld;
        };
        for row in rows {
            if row.name_match_blocked || refused.contains_key(&row.relative_path) {
                continue;
            }
            if matches!(
                self.resolve_action(config, row, policy),
                SyncAction::Upload | SyncAction::Download | SyncAction::KeepBoth
            ) {
                for key in Self::row_owned_keys(row) {
                    withheld.remove(&key);
                }
            } else if row
                .baseline_key
                .as_ref()
                .is_some_and(|key| withheld.contains(key))
            {
                // The save drops the mark of a key that is no longer there.
                withheld.insert(row.relative_path.clone());
            }
        }
        withheld
    }

    /// The baseline to persist after a clean cycle. The comparator OMITS
    /// Identical files, so the baseline is carried FORWARD from the prior index
    /// and only the changed files (the `comparisons`) are applied as deltas:
    /// deletes remove the entry, synced files upsert the source-of-truth side,
    /// and every action that yields no entry (unresolved conflicts, a one-sided
    /// Skip) leaves the prior entry untouched. Rebuilding from `comparisons`
    /// alone would drop every Identical file and silently wipe the baseline,
    /// and removing an entry on anything but a delete would turn a file that
    /// was synced back into a new one. A path gone from both sides is in no
    /// comparison: the caller forgets it (see [`Self::gone_on_both`]).
    /// A blocked name match is not a synced file. A file paired with a
    /// directory, or an ambiguous spelling, is skipped with both sides
    /// present, and recording that skip would let a later cycle treat the
    /// survivor as previously synced and delete it. The prior entry stays.
    fn post_sync_baseline(
        &self,
        comparisons: &[FileComparison],
        config: &CloudConfig,
        prior_index: Option<&SyncIndex>,
        policy: UpdatePolicy,
    ) -> HashMap<String, SyncIndexEntry> {
        let mut index_files: HashMap<String, SyncIndexEntry> =
            prior_index.map(|i| i.files.clone()).unwrap_or_default();
        // A migration candidate is not proof of a previous sync. A clean save
        // must not silently convert an unverified one-sided key into authority.
        if let Some(prior) = prior_index {
            index_files.retain(|key, _| !prior.unverified_keys.contains(key));
        }
        let withheld = match self.withheld_updates.lock() {
            Ok(rows) => rows.clone(),
            Err(_) => return index_files,
        };
        // Retire prior identities before any new baseline is written. A
        // download can reuse a deleted local name while another row deletes
        // its old mapped remote counterpart; row order must not erase it.
        for c in comparisons.iter().filter(|c| !c.name_match_blocked) {
            if withheld.contains_key(&c.relative_path) {
                continue;
            }
            let action = self.resolve_action(config, c, policy);
            if matches!(action, SyncAction::DeleteLocal | SyncAction::DeleteRemote) {
                index_files.remove(c.baseline_key.as_deref().unwrap_or(&c.relative_path));
            } else if Self::baseline_entry_for(
                &action,
                config.sync_direction,
                c.local_info.as_ref(),
                c.remote_info.as_ref(),
                c.is_dir,
            )
            .is_some()
            {
                if let Some(key) = c
                    .baseline_key
                    .as_ref()
                    .filter(|key| *key != &c.relative_path)
                {
                    index_files.remove(key);
                }
            }
        }
        for c in comparisons {
            if c.name_match_blocked || withheld.contains_key(&c.relative_path) {
                continue;
            }
            let action = self.resolve_action(config, c, policy);
            if matches!(action, SyncAction::DeleteLocal | SyncAction::DeleteRemote) {
                continue;
            } else if let Some(mut entry) = Self::baseline_entry_for(
                &action,
                config.sync_direction,
                c.local_info.as_ref(),
                c.remote_info.as_ref(),
                c.is_dir,
            ) {
                // The next cycle reads the local side against this time with
                // the local clock, so it must be the time the transfer left on
                // the local file: an upload is stamped with the server's time
                // on the provider path (kept, the scan's time would read as a
                // change on both sides, a conflict every cycle), and a download
                // from a backend that lists no time (FTP `LIST` dates) keeps
                // the file's own (without it, the local side would be compared
                // by size alone). It is the time read when the transfer ended,
                // not now: a same-size edit made later in the cycle must stay a
                // change the next cycle sees.
                if matches!(
                    action,
                    SyncAction::Upload | SyncAction::Download | SyncAction::KeepBoth
                ) && !c.is_dir
                {
                    if let Some(landed) = self
                        .landed
                        .lock()
                        .ok()
                        .and_then(|landed| landed.get(&c.relative_path).copied())
                    {
                        entry.modified = Some(landed.modified);
                        if let Some(size) = landed.size {
                            entry.size = size;
                        }
                    }
                    // When this upload ended, not now: a remote edit made later
                    // in the cycle must stay an edit.
                    if matches!(action, SyncAction::Upload) {
                        entry.uploaded_at = self
                            .uploads_ended
                            .lock()
                            .ok()
                            .and_then(|uploads| uploads.get(&c.relative_path).copied());
                    }
                }
                index_files.insert(c.relative_path.clone(), entry);
            }
        }
        self.mark_kept_from_download(&mut index_files);
        index_files
    }

    /// Pick the baseline `SyncIndexEntry` for a file that stayed in sync this
    /// cycle, recording the SOURCE-of-truth side so the next cycle sees it
    /// unchanged instead of a spurious conflict:
    /// - `Upload` converged remote onto local  -> record local
    /// - `Download` converged local onto remote -> record remote
    /// - `KeepBoth` moved the local copy aside under a conflict name and put
    ///   the remote copy at the path -> record remote, as for `Download`.
    ///   Recording nothing left the old baseline, against which the path
    ///   (the remote copy, changed) and the remote both read as changed: the
    ///   next cycle saw the same conflict and set aside another copy, one
    ///   per cycle. The copy set aside is a new local file the next cycle
    ///   sends.
    /// - `Skip` records the AUTHORITATIVE side for the direction: local for
    ///   send-only (LocalToRemote), remote for receive-only (RemoteToLocal),
    ///   either for Bidirectional (Skip there means Identical). Recording the
    ///   authoritative side is what makes a tolerated one-sided edit in a
    ///   directional folder stay tolerated across cycles instead of being
    ///   reverted the following cycle by baseline bookkeeping.
    /// - `Skip` of a file present on ONE side only records nothing. In a
    ///   one-way folder that Skip is the decision to leave a never-synced
    ///   file alone (a local-only file under receive-only, a remote-only one
    ///   under send-only). Recording it would make the next cycle read the
    ///   same file as previously synced and, in mirror mode, delete it: the
    ///   file spared on cycle 1 would be removed on cycle 2. An entry that
    ///   already exists is left as it is by the caller, so a file that WAS
    ///   synced keeps its baseline. Directories are exempt: they are never
    ///   deleted here, and a kept one must stay tracked.
    ///
    /// Returns `None` for actions that must not advance the baseline
    /// (`AskUser`); deletes are handled by the caller.
    fn baseline_entry_for(
        action: &SyncAction,
        direction: CompareDirection,
        local_info: Option<&FileInfo>,
        remote_info: Option<&FileInfo>,
        is_dir: bool,
    ) -> Option<SyncIndexEntry> {
        let info = match action {
            SyncAction::Upload => local_info,
            SyncAction::Download | SyncAction::KeepBoth => remote_info,
            SyncAction::Skip if !is_dir && (local_info.is_none() || remote_info.is_none()) => {
                return None;
            }
            SyncAction::Skip => match direction {
                CompareDirection::RemoteToLocal => remote_info.or(local_info),
                _ => local_info.or(remote_info),
            },
            _ => None,
        };
        match info {
            Some(fi) => Some(SyncIndexEntry {
                size: fi.size,
                modified: fi.modified,
                is_dir,
                uploaded_at: None,
            }),
            // A kept directory carries no size/mtime but must stay tracked so it
            // is not treated as new (and re-created) every cycle.
            None if is_dir && matches!(action, SyncAction::Skip) => Some(SyncIndexEntry {
                size: 0,
                modified: None,
                is_dir: true,
                uploaded_at: None,
            }),
            None => None,
        }
    }

    /// Scan both sides, load the prior index, build the index-aware comparison
    /// set, and apply the mass-delete safety gate. Shared source of truth for
    /// the real executor ([`Self::perform_full_sync_with_provider`]) and the
    /// read-only preview ([`Self::preview_full_sync_with_provider`]) so a
    /// `--dry-run` plan is derived from byte-identical inputs to a real run.
    async fn build_sync_plan_with_provider<P: StorageProvider + ?Sized>(
        &self,
        provider: &mut P,
        config: &CloudConfig,
        ensure_remote: bool,
    ) -> Result<SyncPlan, String> {
        // Execution can initialize a missing receive-only destination; preview stays read-only.
        if ensure_remote
            && config.sync_direction == CompareDirection::RemoteToLocal
            && !config.local_folder.exists()
        {
            std::fs::create_dir_all(&config.local_folder).map_err(|error| error.to_string())?;
        }
        let scan_root_identity = LocalRootIdentity::read(&config.local_folder);
        // Probe the remote folder. A real run creates it if missing (check first:
        // some providers like FileLu create duplicates if mkdir is called on an
        // existing folder). A preview (`ensure_remote == false`) must NOT mutate
        // the target: if the folder is absent it is treated as empty instead.
        //
        // A failed `cd` is not proof the folder is absent (a timeout, a denial),
        // and the preview below reads "absent" as a complete, empty remote. So a
        // `cd` error is settled by `exists`, which answers false only for a
        // NotFound; one that cannot answer either stops the plan.
        let remote_present = match provider.cd(&config.remote_folder).await {
            Ok(()) => true,
            Err(cd_error) => match provider.exists(&config.remote_folder).await {
                Ok(present) => present,
                Err(e) => {
                    return Err(format!(
                        "Cannot open remote folder {} ({cd_error}) nor check that it exists: {e}",
                        config.remote_folder
                    ))
                }
            },
        };
        if !remote_present && ensure_remote {
            // One `mkdir` creates ONE level, so a remote folder whose parents do
            // not exist yet failed here and then failed every upload under it
            // with "No such file". Reported from real use, setting up a pair
            // whose remote folder was two levels deep. `ensure_remote_dir` walks
            // the chain top-down and absorbs the "already exists" errors; it is
            // the helper the manual sync and the DAG path already use, so this
            // stops being the one place with a weaker rule.
            crate::sync::ensure_remote_dir(provider, &config.remote_folder).await;
            if let Err(e) = provider.cd(&config.remote_folder).await {
                tracing::warn!(
                    "Failed to create remote folder {}: {}",
                    config.remote_folder,
                    e
                );
            }
        }

        // Get file listings
        // CLAUDE-AV-B3-16: local scan reports completeness (see scan_local_folder).
        let (mut local_files, local_complete) = self.scan_local_folder(config).await?;
        // A preview changes nothing, and may run next to a cycle.
        if ensure_remote {
            if let Ok(mut left) = self.left_stages.lock() {
                left.drain(..).for_each(|dir| download_stage::sweep(&dir));
            }
        }
        let (mut remote_files, remote_complete, remote_boundaries) =
            if remote_present || ensure_remote {
                match self
                    .scan_remote_folder_with_provider(provider, config)
                    .await
                {
                    Ok(scan) => (scan.files, scan.complete, scan.boundaries),
                    Err(e) => {
                        // Propagate OAuth 1.0a token revocation to the UI before returning.
                        // Without this, 4shared failures during scan only surface as a generic
                        // sync error with no actionable recovery path.
                        self.notify_reauth_if_token_revoked(&config.protocol_type, &e);
                        return Err(e);
                    }
                }
            } else {
                // Preview against a not-yet-created remote: nothing is there, so every
                // local file reads as new. No mkdir, no scan, no mutation. The empty
                // map is the TRUTH about that remote, not a failed listing, so it
                // counts as a complete scan.
                (
                    HashMap::new(),
                    true,
                    crate::sync_core::ScanBoundaries::default(),
                )
            };

        let local_str = config.local_folder.to_string_lossy().to_string();
        let remote_str = config.remote_folder.clone();
        // A remote folder that did not list holds files the plan cannot see:
        // left in, each local file under it reads as LocalOnly and goes up
        // over a remote copy nobody compared it with. Both sides of every
        // such subtree stay out of this cycle (their baseline entries are
        // carried forward), and a scan that missed a part it cannot name
        // refuses the cycle, as the GUI Compare does.
        // Baseline cleanup below keeps what the remote scan did not see.
        let unseen_remote = remote_boundaries.clone();
        Self::bound_scan_paths(
            &local_str,
            &mut local_files,
            &mut remote_files,
            remote_boundaries,
        )?;

        // Load prior sync index (if any) for delete propagation + conflict detection.
        let (mut index, stored_date) = self.load_index_dated(config).unwrap_or_default();
        self.remember_unsettled(index.as_ref());
        let prior_count = index.as_ref().map_or(0, |i| i.files.len());
        let local_len = local_files.len();
        let remote_len = remote_files.len();
        let local_file_count = local_files.values().filter(|file| !file.is_dir).count();
        let remote_file_count = remote_files.values().filter(|file| !file.is_dir).count();
        // Only a scan that saw the whole tree can say a path is gone.
        let gone_on_both = if local_complete && remote_complete {
            Self::gone_on_both(
                config,
                &local_str,
                &local_files,
                &remote_files,
                index.as_ref(),
                &unseen_remote,
            )?
        } else {
            Vec::new()
        };

        // Enable checksum comparison when provider supplies content hashes (e.g. FileLu)
        let has_checksums = remote_files.values().any(|f| f.checksum.is_some());

        // Build comparison (index-aware). Skip size comparison when the provider does NOT
        // report an exact logical size (a deferred-size crypt overlay, e.g.
        // legacy AeroCrypt v1/v2): the local plaintext size never equals the
        // on-wire ciphertext size, so comparing them would flag every unchanged
        // file as different and re-sync it every cycle. Such a provider is
        // compared on timestamp + the AEAD tag. rclone-crypt / AeroCrypt v3 and
        // every non-crypt provider report exact sizes and keep the size check.
        let options = CompareOptions {
            compare_timestamp: true,
            compare_size: provider.reports_exact_size(),
            compare_checksum: has_checksums,
            exclude_patterns: config.exclude_patterns.clone(),
            direction: config.sync_direction,
            // The scans read `.aeroignore`; the compare reads the same rule.
            aeroignore: crate::sync_ignore::AeroIgnore::load(&config.local_folder)
                .map(std::sync::Arc::new),
            modify_window: crate::sync_core::mtime::ModifyWindow::against_provider(
                None, &*provider,
            ),
            ..Default::default()
        };
        if !options.modify_window.compares_times() {
            log_size_only_window("AeroCloud", config, options.modify_window);
        }

        // Inspect only rows that can change a decision, not every unchanged or
        // never-transferred destination file. LIST remains the global alias context.
        self.remember_cloud_receipts(index.as_ref());
        let mut inspection_errors = Vec::new();
        let mut remote_observations = HashMap::new();
        let mut quarantined = std::collections::HashSet::new();
        if config.update_only && config.sync_direction != CompareDirection::Bidirectional {
            let scope = self.effective_receipt_scope(config);
            let initial = classify_with_summary(
                local_files.clone(),
                remote_files.clone(),
                &options,
                index.as_ref(),
            );
            let mut candidates = initial.differences;
            self.apply_cloud_authority(config, &mut candidates);
            for row in candidates
                .iter()
                .filter(|row| !row.is_dir && !row.name_match_blocked)
            {
                let Some(info) = row.remote_info.as_ref().filter(|info| !info.is_dir) else {
                    continue;
                };
                let relevant = row.local_info.is_some()
                    || config.sync_direction == CompareDirection::RemoteToLocal
                    || (!config.preserve_remote_deletes
                        && self.cloud_receipt_for(config, row).is_some());
                if !relevant {
                    continue;
                }
                let key = row
                    .remote_relative_path
                    .as_deref()
                    .unwrap_or(&row.relative_path);
                if let Some(prior) =
                    Self::cached_remote_observation(index.as_ref(), scope.as_deref(), row)
                {
                    if let Some(snapshot) = remote_files.get_mut(key) {
                        *snapshot = prior.logical.clone();
                    }
                    remote_observations.insert(key.to_string(), prior.clone());
                    continue;
                }
                match incremental::remote_state(provider, &info.path).await {
                    Ok(Some(current)) if !current.is_dir => {
                        let key = row
                            .remote_relative_path
                            .as_deref()
                            .unwrap_or(&row.relative_path);
                        if let Some(snapshot) = remote_files.get_mut(key) {
                            snapshot.size = current.size;
                            snapshot.checksum = current.metadata.get("content_hash").cloned();
                            snapshot.checksum_alg = None;
                            snapshot.modified = current
                                .modified
                                .as_deref()
                                .and_then(crate::parse_remote_datetime);
                            if let (Some(scope), Some(local)) =
                                (scope.as_ref(), row.local_info.as_ref())
                            {
                                remote_observations.insert(
                                    key.to_string(),
                                    CloudRemoteObservation {
                                        scope: scope.clone(),
                                        listed: info.clone(),
                                        logical: snapshot.clone(),
                                        local_key: row
                                            .local_relative_path
                                            .as_deref()
                                            .unwrap_or(&row.relative_path)
                                            .to_string(),
                                        local: SyncIndexEntry {
                                            size: local.size,
                                            modified: local.modified,
                                            is_dir: local.is_dir,
                                            uploaded_at: None,
                                        },
                                    },
                                );
                            }
                        }
                    }
                    outcome => {
                        let reason = match outcome {
                            Err(error) => format!(
                                "Remote metadata unavailable: {error}; file kept for a later scan"
                            ),
                            Ok(None) => {
                                "Remote file disappeared during scan; file kept for a later scan"
                                    .to_string()
                            }
                            _ => "Remote file changed type during scan; file kept for a later scan"
                                .to_string(),
                        };
                        inspection_errors.push(format!("{}: {reason}", row.relative_path));
                        quarantined.insert(row.relative_path.clone());
                        self.withhold_update(row, &reason);
                    }
                }
            }
        }

        // Exact-name migrated keys regain trust only from verified, identical
        // copies on both sides of this full scan, never from a one-sided skip.
        if let Some(prior) = index.as_mut() {
            Self::verify_migrated_baseline(
                prior,
                &local_files,
                &remote_files,
                &options,
                config.sync_direction,
            );
        }
        let mut takeover_unsaved = None;
        if let Some(prior) = index.as_mut().filter(|prior| {
            prior.setup_id != config.setup_id || !prior.history_only_keys.is_empty()
        }) {
            #[cfg(test)]
            if let Some(hook) = &self.before_takeover {
                hook();
            }
            let whole = local_complete && remote_complete;
            if whole
                && Self::settle_setup(
                    prior,
                    config,
                    &local_files,
                    &remote_files,
                    &quarantined,
                    &options,
                )
                && ensure_remote
            {
                // Before the transfers: a file that fails in every cycle must
                // not keep the others from their authority. Unsaved, the
                // index stays another setup's, and is history again.
                // Not so the index AeroSync published for its server: saved
                // here it would no longer name that server, and a cycle that
                // stops now would cost AeroSync its history. Nor an index
                // rebuilt without the history that is stored (of another
                // profile or `dav` folder). Those are replaced after the
                // transfers: by a clean cycle, and by one with errors when it
                // has something of its own to record (`save_unsettled_into`),
                // where what is withheld stays withheld.
                let saved = if prior.target_identity.is_some() || !prior.is_the_stored_history() {
                    crate::sync::sync_index_is_as_read(prior)
                } else {
                    crate::sync::save_sync_index_if_unchanged(prior)
                };
                match saved {
                    Ok(true) => {}
                    // This plan would put the older index back at its end.
                    // Nothing was transferred yet: the next cycle reads the
                    // newer one.
                    Ok(false) => return Err(crate::sync::INDEX_CHANGED.to_string()),
                    Err(e) => {
                        tracing::warn!("Failed to save the AeroCloud index of a new setup: {e}");
                        takeover_unsaved = Some(e);
                    }
                }
            }
        }
        let report = classify_with_summary(local_files, remote_files, &options, index.as_ref());
        if let Some(prior) = index.as_ref().filter(|_| ensure_remote) {
            let kept = report
                .differences
                .iter()
                .filter(|row| {
                    !row.is_dir
                        && matches!(row.status, SyncStatus::LocalOnly | SyncStatus::RemoteOnly)
                        && row
                            .baseline_key
                            .as_ref()
                            .is_some_and(|key| prior.history_only_keys.contains(key))
                })
                .count();
            if kept > 0 {
                tracing::info!(
                    "AeroCloud: {kept} file(s) synced by an earlier setup are on one side only: \
                     synced as new, not deleted"
                );
            }
        }
        let mut comparisons = report.differences;
        let mirrored = report.mirrored;
        self.remember_cloud_receipts(index.as_ref());
        self.apply_cloud_authority(config, &mut comparisons);
        for row in &mut comparisons {
            if quarantined.contains(&row.relative_path) {
                row.name_match_blocked = true;
            }
        }

        // A provider whose successful listing can omit a stored object
        // (`listing_is_authoritative() == false`, ImageKit) cannot authorise
        // deleting a local file by that file's absence: the same rule
        // `sync::remote_listing_delete_guard` applies on the shared path.
        if !provider.listing_is_authoritative()
            && !(config.update_only && config.sync_direction != CompareDirection::Bidirectional)
        {
            for c in &mut comparisons {
                if c.status == SyncStatus::LocalOnly {
                    c.previously_synced = false;
                }
            }
        }

        // Safety gate: refuse to propagate deletes when a mass disappearance
        // looks like a transient/partial listing failure (a whole side empty,
        // or deletes exceeding half the baseline) rather than a real user delete.
        // CLAUDE-AV-B3-16: either side incomplete trips the gate.
        let mut update_policy = UpdatePolicy {
            window: options.modify_window,
            root_identity: scan_root_identity,
            // A partial or non-authoritative source cannot authorize orphan
            // removal, including the first run with no prior sync index.
            allow_orphan_deletes: (if config.sync_direction == CompareDirection::LocalToRemote {
                local_file_count > 0
            } else {
                remote_file_count > 0
            }) && local_complete
                && remote_complete
                && inspection_errors.is_empty()
                && (config.sync_direction != CompareDirection::RemoteToLocal
                    || provider.listing_is_authoritative()),
        };
        let pending_deletes = self.count_pending_deletes(config, &comparisons, update_policy);
        let destination_files = if config.sync_direction == CompareDirection::LocalToRemote {
            remote_file_count
        } else {
            local_file_count
        };
        let delete_refusal = (config.update_only
            && config.sync_direction != CompareDirection::Bidirectional
            && Self::update_delete_safety_trips(pending_deletes, destination_files))
        .then(|| {
            format!(
                "AeroCloud safety gate: blocked {pending_deletes} deletes out of {destination_files} destination files (at least {MASS_DELETE_FLOOR} and more than half). To proceed with intentional deletes, open the same source and destination in AeroSync, select Mirror with One-way Update, review the plan and confirm the deletions."
            )
        });
        if let Some(reason) = &delete_refusal {
            tracing::warn!("{}", reason);
            update_policy.allow_orphan_deletes = false;
        }
        // Counted here: the takeover above gives entries their authority back.
        let with_authority = index.as_ref().map_or(0, Self::count_with_authority);
        if Self::delete_safety_trips(
            prior_count,
            with_authority,
            local_len == 0,
            remote_len == 0,
            pending_deletes,
            !remote_complete || !local_complete,
        ) {
            update_policy.allow_orphan_deletes = false;
            tracing::warn!(
                "AeroCloud safety gate (provider): {} pending deletes vs {} baselined, {} of them able to delete (L:{} R:{}, local scan complete: {}, remote scan complete: {}). Disabling delete propagation this cycle to prevent accidental wipe.",
                pending_deletes,
                prior_count,
                with_authority,
                local_len,
                remote_len,
                local_complete,
                remote_complete
            );
            for c in &mut comparisons {
                if !(config.update_only && config.sync_direction != CompareDirection::Bidirectional)
                    && (c.status == SyncStatus::LocalOnly || c.status == SyncStatus::RemoteOnly)
                {
                    c.previously_synced = false;
                }
            }
        }

        Ok(SyncPlan {
            inventory_complete: inspection_errors.is_empty()
                && local_complete
                && remote_complete
                && provider.listing_is_authoritative(),
            update_policy,
            delete_refusal,
            inspection_errors,
            remote_observations,
            comparisons,
            mirrored,
            stored_date: index
                .as_ref()
                .map_or(stored_date, |index| index.stored_date),
            index,
            local_str,
            remote_str,
            gone_on_both,
            takeover_unsaved,
        })
    }

    /// Read-only `--dry-run` preview: scan and compare both sides exactly like a
    /// real run, then tally the action each file WOULD receive without touching
    /// the provider (no upload/download/delete) and without persisting the index.
    /// Reuses [`Self::resolve_action`], the same decision the executor runs, so
    /// the preview and a subsequent real sync agree.
    pub async fn preview_full_sync_with_provider<P: StorageProvider + ?Sized>(
        &self,
        provider: &mut P,
    ) -> Result<SyncOperationResult, String> {
        let config = self.config.read().await.clone();

        if !config.enabled {
            return Err("AeroCloud is not enabled".to_string());
        }

        let start_time = std::time::Instant::now();
        self.forget_landed();

        let SyncPlan {
            comparisons,
            update_policy,
            delete_refusal,
            inspection_errors,
            ..
        } = self
            .build_sync_plan_with_provider(provider, &config, false)
            .await?;

        let mut result = SyncOperationResult {
            uploaded: 0,
            downloaded: 0,
            deleted: 0,
            skipped: 0,
            skipped_details: Vec::new(),
            conflicts: 0,
            errors: inspection_errors
                .into_iter()
                .chain(delete_refusal)
                .collect(),
            duration_secs: 0,
            file_details: Vec::new(),
        };

        for comparison in &comparisons {
            // Mirror the executor: a traversal-crafted path is an error there, so
            // the preview reports it as one rather than tallying its intended action.
            if validate_relative_path(&comparison.relative_path).is_err() {
                result.errors.push(format!(
                    "{}: invalid relative path",
                    comparison.relative_path
                ));
                continue;
            }
            match self.resolve_action(&config, comparison, update_policy) {
                SyncAction::AskUser => result.conflicts += 1,
                action => self.record_sync_action(&mut result, &config, comparison, &action),
            }
        }

        result.duration_secs = start_time.elapsed().as_secs();
        Ok(result)
    }

    /// Perform a full sync using any StorageProvider (multi-protocol support)
    /// This is the new unified sync method that works with FTP, WebDAV, S3, etc.
    pub async fn perform_full_sync_with_provider<P: StorageProvider + ?Sized>(
        &self,
        provider: &mut P,
    ) -> Result<SyncOperationResult, String> {
        let config = self.config.read().await.clone();

        if !config.enabled {
            return Err("AeroCloud is not enabled".to_string());
        }

        let start_time = std::time::Instant::now();
        self.forget_landed();

        // Update status to syncing
        self.set_status(CloudSyncStatus::Syncing {
            current_file: "Scanning files...".to_string(),
            progress: 0.0,
            files_done: 0,
            files_total: 0,
        })
        .await;

        // Scan both sides, build the index-aware comparison set, and apply the
        // mass-delete safety gate (shared with the `--dry-run` preview so both
        // derive from byte-identical inputs).
        let plan = match self
            .build_sync_plan_with_provider(provider, &config, true)
            .await
        {
            Ok(plan) => plan,
            Err(message) => {
                // Or the panel shows a scan that never ends.
                self.set_end_status(CloudSyncStatus::Error {
                    message: message.clone(),
                })
                .await;
                return Err(message);
            }
        };
        let comparisons = &plan.comparisons;

        let total_files = comparisons.len() as u32;
        let mut result = SyncOperationResult {
            uploaded: 0,
            downloaded: 0,
            deleted: 0,
            skipped: 0,
            skipped_details: Vec::new(),
            conflicts: 0,
            errors: plan
                .inspection_errors
                .iter()
                .cloned()
                .chain(plan.delete_refusal.iter().cloned())
                .collect(),
            duration_secs: 0,
            file_details: Vec::new(),
        };

        // Process each comparison
        // P1-7: Throttle status updates to every 100 files or 500ms to reduce lock contention
        let mut last_status_update = std::time::Instant::now();
        let status_interval = std::time::Duration::from_millis(500);
        let mut ahead = bulk::BulkAhead::new(plan.update_policy);
        for (index, comparison) in comparisons.iter().enumerate() {
            // Update progress (throttled)
            let is_last = index == comparisons.len() - 1;
            if index % 100 == 0 || is_last || last_status_update.elapsed() >= status_interval {
                self.set_status(CloudSyncStatus::Syncing {
                    current_file: comparison.relative_path.clone(),
                    progress: (index as f64 / total_files.max(1) as f64) * 100.0,
                    files_done: index as u32,
                    files_total: total_files,
                })
                .await;
                last_status_update = std::time::Instant::now();
            }

            match self
                .next_outcome(provider, &config, comparisons, index, &mut ahead)
                .await
            {
                Ok(action) => match action {
                    SyncAction::AskUser => {
                        result.conflicts += 1;
                        self.push_conflict(comparison).await;
                    }
                    _ => self.record_sync_action(&mut result, &config, comparison, &action),
                },
                Err(e) => {
                    result
                        .errors
                        .push(format!("{}: {}", comparison.relative_path, e));

                    // Detect token revocation (e.g. 4shared OAuth 1.0a) and notify frontend.
                    // OAuth 1.0a tokens cannot be refreshed: abort sync and prompt user.
                    if self.notify_reauth_if_token_revoked(&config.protocol_type, &e) {
                        result
                            .errors
                            .push("Sync aborted: re-authorization required".to_string());
                        break;
                    }
                }
            }
        }

        result.duration_secs = start_time.elapsed().as_secs();

        // Update last_sync in memory, drop the async guard, then RMW the on-disk
        // config under the shared file lock. Holding self.config across the
        // blocking filesystem write would pin the async worker for the whole I/O.
        let now = Utc::now();
        {
            let mut cfg = self.config.write().await;
            cfg.last_sync = Some(now);
        }
        if let Err(e) = crate::cloud_config::with_cloud_config_mut(|disk| {
            disk.last_sync = Some(now);
            Ok(())
        }) {
            tracing::warn!("Failed to persist cloud last_sync: {e}");
        }

        // Persist the post-sync baseline (index) for delete propagation on next cycles.
        self.save_post_sync_index(&plan, &mut result, &config);

        // After the save, which a cycle with errors skips: the baseline of a
        // file that kept changing while it uploaded is what makes the next
        // cycle read it as a conflict.
        for path in self.take_unsettled() {
            result.errors.push(Self::unsettled_message(&config, &path));
        }

        // Update status
        if result.conflicts > 0 {
            self.set_end_status(CloudSyncStatus::HasConflicts {
                count: result.conflicts,
            })
            .await;
        } else if !result.errors.is_empty() {
            self.set_end_status(CloudSyncStatus::Error {
                message: format!("{} errors during sync", result.errors.len()),
            })
            .await;
        } else {
            self.set_end_status(CloudSyncStatus::Idle {
                last_sync: Some(Utc::now()),
                next_sync: None,
            })
            .await;
        }

        // Emit sync complete event
        if let Some(app) = &self.app_handle {
            let _ = app.emit(
                "cloud_sync_complete",
                Self::completion_payload(
                    &config,
                    &result,
                    plan.inventory_complete && result.errors.is_empty(),
                ),
            );
        }

        Ok(result)
    }

    /// Add a conflict left for the user to the list (capped at 10K to prevent
    /// unbounded growth).
    async fn push_conflict(&self, comparison: &FileComparison) {
        let mut conflicts = self.conflicts.write().await;
        if conflicts.len() < 10_000 {
            conflicts.push(FileConflict {
                relative_path: comparison.relative_path.clone(),
                local_modified: comparison.local_info.as_ref().and_then(|i| i.modified),
                remote_modified: comparison.remote_info.as_ref().and_then(|i| i.modified),
                local_size: comparison.local_info.as_ref().map_or(0, |i| i.size),
                remote_size: comparison.remote_info.as_ref().map_or(0, |i| i.size),
                status: comparison.status.clone(),
            });
        }
    }

    /// Scope review inventory to one pair; partial watcher events cannot clear other warnings.
    fn completion_payload(
        config: &CloudConfig,
        result: &SyncOperationResult,
        complete: bool,
    ) -> serde_json::Value {
        let mut value = serde_json::json!(result);
        value["review_scope"] = serde_json::json!([
            config.server_profile_id,
            config.server_profile,
            config.local_folder,
            config.remote_folder
        ])
        .to_string()
        .into();
        value["review_inventory_complete"] = serde_json::json!(complete);
        value
    }

    /// Record successful work or a named safety skip for GUI and CLI consumers.
    fn record_sync_action(
        &self,
        result: &mut SyncOperationResult,
        config: &CloudConfig,
        comparison: &FileComparison,
        action: &SyncAction,
    ) {
        match action {
            SyncAction::Upload => {
                result.uploaded += 1;
                if !comparison.is_dir {
                    result.file_details.push(SyncedFileDetail {
                        path: comparison.relative_path.clone(),
                        direction: "upload".to_string(),
                        size: comparison.local_info.as_ref().map(|i| i.size).unwrap_or(0),
                    });
                }
            }
            SyncAction::Download => {
                result.downloaded += 1;
                if !comparison.is_dir {
                    result.file_details.push(SyncedFileDetail {
                        path: comparison.relative_path.clone(),
                        direction: "download".to_string(),
                        size: comparison.remote_info.as_ref().map(|i| i.size).unwrap_or(0),
                    });
                }
            }
            SyncAction::KeepBoth => {
                result.downloaded += 1;
                if !comparison.is_dir {
                    result.file_details.push(SyncedFileDetail {
                        path: comparison.relative_path.clone(),
                        direction: "download".to_string(),
                        size: comparison.remote_info.as_ref().map(|i| i.size).unwrap_or(0),
                    });
                }
            }
            SyncAction::DeleteLocal | SyncAction::DeleteRemote => result.deleted += 1,
            SyncAction::Skip => {
                result.skipped += 1;
                let changed_reason = self.changed_destination_reason(config, comparison);
                let runtime_reason = self
                    .withheld_updates
                    .lock()
                    .ok()
                    .and_then(|rows| rows.get(&comparison.relative_path).cloned());
                let needs_review = UpdatePolicy::untracked_destination(config, comparison)
                    || changed_reason.is_some()
                    || runtime_reason.as_ref().is_some_and(|(_, review)| *review);
                let reason = if let Some((reason, _)) = runtime_reason {
                    reason
                } else if let Some(reason) = changed_reason {
                    reason
                } else if needs_review {
                    "No AeroCloud transfer receipt can be verified for this destination and the current account/root; file kept. Open the same source and destination in AeroSync, select Mirror with One-way Update, review the plan and confirm any intended deletions.".to_string()
                } else {
                    comparison.sync_reason.clone()
                };
                if needs_review {
                    tracing::warn!("AeroCloud: {}: {}", comparison.relative_path, reason);
                }
                result.skipped_details.push(SkippedEntry {
                    path: comparison.relative_path.clone(),
                    reason,
                    is_dir: comparison.is_dir,
                    needs_review,
                });
            }
            SyncAction::AskUser => {}
        }
    }

    /// A local link was skipped, not deleted. Bound both sides before comparing
    /// so its remote twin cannot authorize a delete or a download through the
    /// link. The shared bound also covers links in a file's parent directories
    /// and unreadable local prefixes. Entries outside these paths still sync;
    /// the existing baseline carry-forward retains entries we did not compare.
    fn bound_local_scan_paths(
        local_root: &str,
        locals: &mut HashMap<String, FileInfo>,
        remotes: &mut HashMap<String, FileInfo>,
    ) {
        // No remote boundaries, so nothing can refuse.
        let _ = Self::bound_scan_paths(
            local_root,
            locals,
            remotes,
            crate::sync_core::ScanBoundaries::default(),
        );
    }

    /// [`Self::bound_local_scan_paths`] plus what the remote scan did not
    /// see: every unseen remote path leaves both sides, with everything under
    /// it. `Err` when the remote scan missed a part it cannot name.
    fn bound_scan_paths(
        local_root: &str,
        locals: &mut HashMap<String, FileInfo>,
        remotes: &mut HashMap<String, FileInfo>,
        remote_boundaries: crate::sync_core::ScanBoundaries,
    ) -> Result<(), String> {
        let bound = crate::sync_core::ScanBound::for_sync(
            local_root,
            locals.keys().map(String::as_str),
            remotes.keys().map(String::as_str),
            &crate::sync_core::ScanBoundaries::default(),
            remote_boundaries,
        );
        if let Some(refusal) = bound.refusal() {
            return Err(format!("AeroCloud sync not run: {refusal}"));
        }
        locals.retain(|path, _| !bound.covers(path));
        remotes.retain(|path, _| !bound.covers(path));
        Ok(())
    }

    /// The baseline paths gone from both sides since the last cycle: deleted
    /// here and on another device in between. The compare reads only the
    /// scanned paths, so no comparison names them, and the carry-forward of
    /// [`Self::post_sync_baseline`] kept them for good: a file created later
    /// at one of them read as synced before and deleted on the other side
    /// (a new local file deleted locally, a new remote one on the remote).
    ///
    /// For complete scans only (the caller's check), and only for paths both
    /// scans would list: a path the rules leave out (`.aeroignore`, the
    /// exclude list, an excluded folder), or one behind a local link or an
    /// unreadable local folder, is absent from both by design and keeps its
    /// entry. Forgetting a path never deletes anything: a file the scans
    /// missed without saying so is at worst copied back where it was deleted,
    /// which is the side the delete safety gate errs on too. A path under
    /// what the remote scan left unseen (`remote_boundaries`, a remote
    /// download stage folder among them) or under a local stage folder keeps
    /// its entry too: neither scan looked there.
    fn gone_on_both(
        config: &CloudConfig,
        local_root: &str,
        locals: &HashMap<String, FileInfo>,
        remotes: &HashMap<String, FileInfo>,
        index: Option<&SyncIndex>,
        remote_boundaries: &crate::sync_core::ScanBoundaries,
    ) -> Result<Vec<String>, String> {
        let Some(index) = index else {
            return Ok(Vec::new());
        };
        let scope = ScanScope::new(config)?;
        let candidates: Vec<&str> = index
            .files
            .iter()
            .filter(|(key, entry)| {
                !locals.contains_key(*key)
                    && !remotes.contains_key(index.remote_spellings.get(*key).unwrap_or(*key))
                    && scope.lists(key, entry.is_dir)
            })
            .map(|(key, _)| key.as_str())
            .collect();
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        // What `bound_scan_paths` leaves out, for these paths: a local link,
        // stage or unreadable folder above one, or the path itself a link,
        // asked of the disk in the local spelling; and what the remote scan
        // did not see, asked in the spelling the remote has the path in (a
        // key `cafe\u{301}/...` recorded as `café/...` there sits under a
        // remote boundary named `café/...`). The scans' own bound probes only
        // the paths the remote lists.
        let local_bound = crate::sync_core::ScanBound::for_sync(
            local_root,
            std::iter::empty(),
            candidates.iter().copied(),
            &crate::sync_core::ScanBoundaries::default(),
            crate::sync_core::ScanBoundaries::default(),
        );
        let remote_bound = crate::sync_core::ScanBound::for_sync(
            local_root,
            std::iter::empty(),
            std::iter::empty(),
            &crate::sync_core::ScanBoundaries::default(),
            remote_boundaries.clone(),
        );
        Ok(candidates
            .into_iter()
            .filter(|key| {
                let remote = index
                    .remote_spellings
                    .get(*key)
                    .map_or(*key, String::as_str);
                !local_bound.covers(key) && !remote_bound.covers(remote)
            })
            .map(str::to_string)
            .collect())
    }

    /// Scan local folder and build file info map.
    ///
    /// Returns the local index plus whether the scan saw the WHOLE tree. A
    /// `false` completeness flag means at least one entry could not be stated
    /// (permission flake, transient FS error), a mid-listing iterator error
    /// was swallowed, or the 100K index cap truncated the walk: the map then
    /// understates the local side and must never drive delete propagation.
    /// Mirrors `scan_remote_folder_with_provider`'s completeness contract.
    /// (CLAUDE-AV-B3-16)
    async fn scan_local_folder(
        &self,
        config: &CloudConfig,
    ) -> Result<(HashMap<String, FileInfo>, bool), String> {
        let mut files = HashMap::new();
        let mut complete = true;
        let mut stages = Vec::new();
        let base_path = &config.local_folder;

        // Absent root stays a complete empty map: the empty-side safety gate
        // (local_empty with a prior baseline) already protects delete
        // propagation, matching the pre-existing first-run / not-yet-created
        // local-folder path. Do not reclassify it as incomplete.
        if !base_path.exists() {
            return Ok((files, true));
        }

        // Load .aeroignore from sync root (if present)
        let aeroignore = crate::sync_ignore::AeroIgnore::load(base_path);
        // An invalid configured exclude fails the cycle instead of being dropped.
        let excludes = crate::sync::compile_excludes(&config.exclude_patterns)?;

        // Recursive scan with a completeness flag: unstattable entries used to
        // be `Err(_) => continue`, which made a baselined file that became
        // unstattable look RemoteOnly and could drive DeleteRemote.
        // (CLAUDE-AV-B3-16)
        #[allow(clippy::too_many_arguments)]
        fn scan_recursive(
            base: &PathBuf,
            current: &PathBuf,
            files: &mut HashMap<String, FileInfo>,
            complete: &mut bool,
            stages: &mut Vec<PathBuf>,
            exclude: &crate::sync_exclude::ExcludeMatcher,
            excluded_folders: &[String],
            aeroignore: Option<&crate::sync_ignore::AeroIgnore>,
        ) -> Result<(), String> {
            let entries = std::fs::read_dir(current)
                .map_err(|e| format!("Failed to read directory: {}", e))?;

            for entry_result in entries {
                // CLAUDE-AV-B3-16: was `entries.flatten()`, which silently
                // dropped mid-listing iterator errors and understated the tree.
                let entry = match entry_result {
                    Ok(e) => e,
                    Err(_) => {
                        *complete = false;
                        continue;
                    }
                };
                let path = entry.path();
                // Use symlink_metadata to avoid following symlinks (CF-007)
                let metadata = match path.symlink_metadata() {
                    Ok(m) => m,
                    Err(_) => {
                        // CLAUDE-AV-B3-16: an unstattable entry is invisible to
                        // the comparator. Keep skipping it (do not invent a
                        // fake FileInfo) but mark the scan incomplete so the
                        // delete safety gate refuses to act on the lie.
                        *complete = false;
                        continue;
                    }
                };

                if metadata.is_dir()
                    && crate::providers::atomic_write::is_download_staging_name(&entry.file_name())
                {
                    if entry.file_name() == download_stage::NAME {
                        stages.push(path);
                    }
                    continue;
                }

                // Skip symlinks entirely to prevent symlink-following attacks
                if metadata.file_type().is_symlink() {
                    continue;
                }

                // G111: the key has to use `/` on every platform. The remote
                // scanner below builds its own keys with `format!("{}/{}", ..)`,
                // and `build_comparison_results_with_index` unions the two sets
                // of keys verbatim, so a native `sub\b.txt` here would never
                // meet the `sub/b.txt` that comes back from the server: the same
                // copy reads as local-only and remote-only at once.
                //
                // This key is not only compared, it is *used*: the upload builds
                // the destination as `format!("{}/{}", remote_folder, key)`, so
                // the native form would put the file at `/remote/sub\b.txt` on
                // the server. `excluded_folders` also matches it with
                // `starts_with("{folder}/")`, so a selective-sync rule on a
                // nested folder never fired on Windows.
                //
                // (`should_exclude` is NOT part of the argument: it already
                // splits on both separators and normalizes multi-segment
                // patterns, so ignore rules were never affected.)
                //
                // The sibling scanners (`aeroftp_cli.rs`, and the two in
                // `lib.rs` that feed the same comparison) have always done this;
                // this one was the outlier.
                let relative = normalize_relative_key(
                    &path
                        .strip_prefix(base)
                        .map_err(|e| e.to_string())?
                        .to_string_lossy(),
                );

                let is_dir = metadata.is_dir();

                // Check exclusions: .aeroignore first (with negation), then config patterns
                let decision =
                    crate::sync_ignore::scan_decision(aeroignore, &relative, is_dir, exclude);
                if decision == crate::sync_ignore::ScanDecision::Skip {
                    continue;
                }

                // Selective sync: skip directories listed in excluded_folders
                if is_dir
                    && excluded_folders.iter().any(|ef| {
                        let ef_norm = ef.trim_matches('/');
                        relative == ef_norm || relative.starts_with(&format!("{}/", ef_norm))
                    })
                {
                    continue;
                }
                if decision == crate::sync_ignore::ScanDecision::WalkOnly {
                    scan_recursive(
                        base,
                        &path,
                        files,
                        complete,
                        stages,
                        exclude,
                        excluded_folders,
                        aeroignore,
                    )?;
                    continue;
                }

                let modified = metadata.modified().ok().map(DateTime::<Utc>::from);

                let size = if is_dir { 0 } else { metadata.len() };

                // P1-6: Cap file index at 100K to prevent unbounded memory growth.
                // A truncated scan is an INCOMPLETE scan: report it so the delete
                // gate refuses to act on it. Mirrors the remote scanner.
                // (CLAUDE-AV-B3-16)
                if files.len() >= 100_000 {
                    tracing::warn!("Local file index cap reached (100K), truncating scan");
                    *complete = false;
                    return Ok(());
                }

                files.insert(
                    relative.clone(),
                    FileInfo {
                        name: entry.file_name().to_string_lossy().to_string(),
                        path: path.to_string_lossy().to_string(),
                        size,
                        modified,
                        is_dir,
                        checksum_alg: None,
                        checksum: None,
                    },
                );

                if is_dir {
                    scan_recursive(
                        base,
                        &path,
                        files,
                        complete,
                        stages,
                        exclude,
                        excluded_folders,
                        aeroignore,
                    )?;
                }
            }

            Ok(())
        }

        scan_recursive(
            base_path,
            base_path,
            &mut files,
            &mut complete,
            &mut stages,
            &excludes,
            &config.excluded_folders,
            aeroignore.as_ref(),
        )?;
        if let Ok(mut left) = self.left_stages.lock() {
            *left = stages;
        }
        Ok((files, complete))
    }

    /// Scan remote folder using any StorageProvider (multi-protocol support)
    /// Returns the remote index plus whether the scan saw the WHOLE tree. A
    /// `false` completeness flag means at least one directory was skipped (a
    /// failed cd/list, the depth limit, the index cap), so the map understates
    /// the remote and must never drive delete propagation. (CLAUDE-AV-B3-11)
    async fn scan_remote_folder_with_provider<P: StorageProvider + ?Sized>(
        &self,
        provider: &mut P,
        config: &CloudConfig,
    ) -> Result<RemoteScan, String> {
        let mut files = HashMap::new();
        let mut complete = true;
        // What the walk did not see, by name, so the plan stays out of it on
        // both sides; a gap it cannot name refuses the cycle.
        let mut boundaries = crate::sync_core::ScanBoundaries::default();
        let base_path = &config.remote_folder;
        // Load .aeroignore from local sync root (applies to remote paths too)
        let aeroignore = crate::sync_ignore::AeroIgnore::load(&config.local_folder);
        let excludes = crate::sync::compile_excludes(&config.exclude_patterns)?;

        // Stack-based recursive scan with depth tracking
        // (base_path, relative_prefix, depth)
        let mut stack: Vec<(String, String, u32)> = vec![(base_path.clone(), String::new(), 0)];
        // Each folder's path is built from its parent and the name the
        // listing gives, so a name such as `../d1`, `d1/../..` or
        // `up/../../elsewhere` leads back to the folder, above it or out of
        // it while reading as a new path every time. A folder is listed only
        // when `WalkScope` allows it (strictly under the sync folder, not the
        // folder listed or above it, not listed already); one it does not
        // follow hides what it holds, so the scan is incomplete.
        let mut scope = crate::sync_core::WalkScope::new(base_path);
        const MAX_DEPTH: u32 = 64;

        while let Some((current_path, relative_prefix, depth)) = stack.pop() {
            if depth > MAX_DEPTH {
                tracing::warn!("Remote scan depth limit reached at {}", current_path);
                complete = false;
                boundaries.unseen(&relative_prefix, "depth_limit", Some(true));
                continue;
            }

            // Navigate to directory
            if provider.cd(&current_path).await.is_err() {
                complete = false;
                boundaries.unseen(&relative_prefix, "list_error", Some(true));
                continue;
            }

            // List files using provider
            let entries = match provider.list(".").await {
                Ok(list) => list,
                Err(_) => {
                    complete = false;
                    boundaries.unseen(&relative_prefix, "list_error", Some(true));
                    continue;
                }
            };

            for entry in entries {
                let relative_path = if relative_prefix.is_empty() {
                    entry.name.clone()
                } else {
                    format!("{}/{}", relative_prefix, entry.name)
                };
                let child_path = format!("{}/{}", current_path, entry.name);
                use crate::sync_core::WalkStep;
                match scope.locate(&current_path, &child_path) {
                    WalkStep::Follow => {}
                    step => {
                        tracing::warn!(
                            "Remote scan: skipping {}: the listing of {} names it, but {}",
                            child_path,
                            current_path,
                            step.explain()
                        );
                        complete = false;
                        boundaries.unseen(&relative_path, step.reason(), Some(entry.is_dir));
                        continue;
                    }
                }

                // A download's private stage folder is left out of the local
                // scan. Read here it would hold files present on this side
                // only, and a send-only cycle would delete them: it is a
                // boundary instead, which keeps both sides of it, and their
                // baseline entries, out of the cycle.
                if entry.is_dir
                    && crate::providers::atomic_write::is_download_staging_name(
                        std::ffi::OsStr::new(&entry.name),
                    )
                {
                    boundaries.unseen(&relative_path, "download_stage", Some(true));
                    continue;
                }

                // Check exclusions: .aeroignore first, then config patterns
                let decision = crate::sync_ignore::scan_decision(
                    aeroignore.as_ref(),
                    &relative_path,
                    entry.is_dir,
                    &excludes,
                );
                if decision == crate::sync_ignore::ScanDecision::Skip {
                    continue;
                }

                // A walk-only directory is not listed; its children decide alone.
                if decision == crate::sync_ignore::ScanDecision::Keep {
                    // P1-6: Cap file index at 100K to prevent unbounded memory growth.
                    // A truncated scan is an INCOMPLETE scan: report it so the delete
                    // gate refuses to act on it. (CLAUDE-AV-B3-11)
                    if files.len() >= 100_000 {
                        tracing::warn!("Remote file index cap reached (100K), truncating scan");
                        boundaries.unbounded.get_or_insert("entry_cap");
                        return Ok(RemoteScan {
                            files,
                            complete: false,
                            boundaries,
                        });
                    }

                    files.insert(
                        relative_path.clone(),
                        FileInfo {
                            name: entry.name.clone(),
                            path: format!("{}/{}", current_path, entry.name),
                            size: entry.size,
                            modified: entry
                                .modified
                                .as_deref()
                                .and_then(crate::parse_remote_datetime),
                            is_dir: entry.is_dir,
                            // Use provider-supplied content hash if available (e.g. FileLu).
                            // Enables hash-based comparison for providers that don't preserve mtime.
                            checksum_alg: None,
                            checksum: entry.metadata.get("content_hash").cloned(),
                        },
                    );
                }

                if entry.is_dir {
                    // Selective sync: skip excluded folders (don't descend)
                    let is_excluded = config.excluded_folders.iter().any(|ef| {
                        let ef_norm = ef.trim_matches('/');
                        relative_path == ef_norm
                            || relative_path.starts_with(&format!("{}/", ef_norm))
                    });
                    if is_excluded {
                        continue;
                    }

                    if scope.admit(&current_path, &child_path) == crate::sync_core::WalkStep::Follow
                    {
                        stack.push((child_path, relative_path, depth + 1));
                    } else {
                        tracing::warn!("Skipping already-visited directory: {}", child_path);
                    }
                }
            }
        }

        Ok(RemoteScan {
            files,
            complete,
            boundaries,
        })
    }

    /// Process a single file comparison using any StorageProvider
    /// What an upload the remote now holds leaves for the baseline, from the
    /// remote entry read right after it (a `stat`, or the listing of its
    /// folder after a bulk) and the local state `sent` that went up, unchanged
    /// since. `exact_sizes` is the provider's type when it reports the size of
    /// what it stores exactly.
    #[allow(clippy::too_many_arguments)]
    fn settle_upload(
        &self,
        relative_path: &str,
        local_path: &Path,
        local_root: &Path,
        upload_root_before: Option<LocalRootIdentity>,
        sent: LocalFileState,
        uploaded: Option<&ProviderRemoteEntry>,
        exact_sizes: Option<ProviderType>,
    ) {
        let verified_root = upload_root_before
            .filter(|before| LocalRootIdentity::read(local_root) == Some(*before));
        if let Some(provider_type) = exact_sizes {
            if uploaded
                .and_then(|entry| comparable_remote_size(provider_type, entry))
                .is_some_and(|size| size != sent.len)
            {
                // The remote is not what was sent: another client
                // wrote it between the end of the upload and the
                // stat (an overlay that reports the size on the
                // wire, compressed or encrypted, never matches, and
                // is not asked, nor is an FTP size that could not
                // be read). The local file is not stamped with a time
                // that belongs to that write, and the baseline
                // records what was sent: the next cycle reads the
                // remote as changed.
                tracing::info!(
                    "AeroCloud: '{}' changed on the remote right after the upload",
                    relative_path
                );
                if let Some(modified) = sent.modified {
                    self.note_landed_as(
                        relative_path,
                        Landed {
                            destination_side: CompareDirection::LocalToRemote,
                            remote_size: None,
                            remote_modified: None,
                            size: Some(sent.len),
                            modified,
                            root_identity: verified_root,
                        },
                    );
                }
                return;
            }
        }
        let server_time = uploaded
            .and_then(|entry| entry.modified.as_deref())
            .and_then(crate::parse_remote_datetime)
            .and_then(|dt| DateTime::<Utc>::from_timestamp(dt.timestamp(), 0));
        let stamped = server_time.filter(|dt| {
            filetime::set_file_mtime(
                local_path,
                filetime::FileTime::from_unix_time(dt.timestamp(), 0),
            )
            .is_ok()
        });
        // A remote that gives no time, or a stamp that could
        // not be applied, leaves the time the file had when it
        // was sent: the remote's own time then differs from it,
        // and the next cycle downloads the same content once
        // more (a local edit made before that cycle reads as a
        // conflict).
        if let Some(modified) = stamped.or(sent.modified) {
            self.note_landed_as(
                relative_path,
                Landed {
                    destination_side: CompareDirection::LocalToRemote,
                    remote_size: uploaded.map(|entry| entry.size),
                    remote_modified: uploaded
                        .and_then(|entry| entry.modified.as_deref())
                        .and_then(crate::parse_remote_datetime),
                    size: Some(sent.len),
                    modified,
                    root_identity: verified_root,
                },
            );
        }
    }

    /// Find a real source file using the full scan's exclusions and link rules.
    /// Unreadable or excessively large probes cannot authorize deletion.
    fn local_source_has_syncable_file(config: &CloudConfig) -> Result<bool, String> {
        let scope = ScanScope::new(config)?;
        let mut folders = vec![(config.local_folder.clone(), String::new())];
        let mut inspected = 0;
        while let Some((folder, prefix)) = folders.pop() {
            for entry in std::fs::read_dir(folder).map_err(|e| e.to_string())? {
                let entry = entry.map_err(|e| e.to_string())?;
                inspected += 1;
                if inspected > LOCAL_SOURCE_PROBE_LIMIT {
                    return Err(
                        "local source probe exceeded its safety bound; run a full scan".into(),
                    );
                }
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                if crate::providers::atomic_write::is_download_staging_dir_name(&name)
                    && entry.file_type().map_err(|e| e.to_string())?.is_dir()
                {
                    continue;
                }
                let key = if prefix.is_empty() {
                    name
                } else {
                    format!("{prefix}/{name}")
                };
                let meta = entry.path().symlink_metadata().map_err(|e| e.to_string())?;
                if meta.file_type().is_symlink() {
                    continue;
                }
                if meta.is_dir() && scope.walks(&key) {
                    folders.push((entry.path(), key));
                } else if meta.is_file() && scope.lists(&key, false) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Record a runtime safety skip without promoting it to a successful sync.
    fn withhold_update(&self, comparison: &FileComparison, reason: &str) -> bool {
        if let Ok(mut rows) = self.withheld_updates.lock() {
            rows.insert(
                comparison.relative_path.clone(),
                (reason.to_string(), false),
            );
        }
        false
    }

    /// True, and the delete withheld, when AeroCloud was stopped after this
    /// cycle began ([`StopSignal`]): a file deleted once AeroCloud reads as
    /// stopped is the user's own, on that side alone. Its baseline entry stays, so the next
    /// cycle decides again. Read right before the delete, after any wait.
    fn withhold_delete_after_stop(&self, comparison: &FileComparison) -> bool {
        let stopped = self.stop.as_ref().is_some_and(|stopped| stopped());
        if stopped {
            self.withhold_update(
                comparison,
                "AeroCloud was stopped before this delete; kept for the next cycle",
            );
        }
        stopped
    }

    /// A changed destination requires a visible manual decision, including runtime-only changes.
    fn withhold_review_update(&self, row: &FileComparison, reason: &str) -> bool {
        if let Ok(mut rows) = self.withheld_updates.lock() {
            rows.insert(row.relative_path.clone(), (reason.to_string(), true));
        }
        false
    }

    /// Re-read an orphan destination against its actual transferred metadata.
    async fn update_remote_destination_is_unchanged<P: StorageProvider + ?Sized>(
        &self,
        provider: &mut P,
        config: &CloudConfig,
        row: &FileComparison,
        path: &str,
    ) -> Result<bool, String> {
        let Some(receipt) = self.cloud_receipt_for(config, row) else {
            return Ok(self.withhold_review_update(
                row,
                "No verified AeroCloud receipt; destination kept for review",
            ));
        };
        let current = incremental::remote_state(provider, path).await?;
        let matches = current.as_ref().is_some_and(|entry| {
            !entry.is_dir
                && Self::receipt_matches(
                    config,
                    &receipt,
                    entry.size,
                    entry
                        .modified
                        .as_deref()
                        .and_then(crate::parse_remote_datetime),
                )
        });
        if !matches {
            return Ok(self.withhold_review_update(row, "Destination changed after the scan or cannot be verified; kept for review in AeroSync"));
        }
        Ok(true)
    }

    /// Re-read the destination immediately before a one-way Update transfer.
    /// This narrows the scan/write race; unconditional provider writes cannot
    /// eliminate a writer arriving between this check and the transfer itself.
    async fn recheck_update_transfer<P: StorageProvider + ?Sized>(
        &self,
        provider: &mut P,
        config: &CloudConfig,
        comparison: &FileComparison,
        policy: UpdatePolicy,
    ) -> Result<bool, String> {
        if !config.update_only
            || config.sync_direction == CompareDirection::Bidirectional
            || comparison.is_dir
        {
            return Ok(true);
        }
        let local_rel = comparison
            .local_relative_path
            .as_deref()
            .unwrap_or(&comparison.relative_path);
        let remote_rel = comparison
            .remote_relative_path
            .as_deref()
            .unwrap_or(&comparison.relative_path);
        validate_relative_path(local_rel)?;
        validate_relative_path(remote_rel)?;
        let upload = config.sync_direction == CompareDirection::LocalToRemote;
        if upload && comparison.remote_info.is_none() && !provider.listing_is_authoritative() {
            return Err("Update cannot prove this destination is absent: its listing is not authoritative; review it in AeroSync".into());
        }
        let remote_path = format!(
            "{}/{}",
            config.remote_folder.trim_end_matches('/'),
            remote_rel
        );
        let remote = incremental::remote_state(provider, &remote_path).await?;
        if policy.root_identity.is_none()
            || LocalRootIdentity::read(&config.local_folder) != policy.root_identity
        {
            return Err("Update local root changed or is unavailable; compare again".into());
        }
        incremental::local_source_is_absent(&config.local_folder, local_rel)?;
        let local_path = config.local_folder.join(local_rel);
        let local = match std::fs::symlink_metadata(&local_path) {
            Ok(meta) if meta.is_file() => Some(meta),
            Ok(_) => return Err("Update source/destination changed type; compare again".into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("Update cannot inspect local file: {e}")),
        };
        if remote.as_ref().is_some_and(|entry| entry.is_dir) {
            return Err("Update source/destination changed type; compare again".into());
        }
        let local_time = local
            .as_ref()
            .and_then(|meta| meta.modified().ok())
            .map(DateTime::<Utc>::from);
        let remote_time = remote
            .as_ref()
            .and_then(|entry| entry.modified.as_deref())
            .and_then(crate::parse_remote_datetime);
        let (source, destination, destination_present) = if upload {
            if local.is_none() {
                return Err("Update source disappeared; compare again".into());
            }
            (local_time, remote_time, remote.is_some())
        } else {
            let Some(current) = remote.as_ref() else {
                return Err("Update source disappeared; compare again".into());
            };
            if comparison.remote_info.as_ref().is_none_or(|scanned| {
                scanned.modified != remote_time || scanned.size != current.size
            }) {
                return Err("Update source changed since the scan; compare again".into());
            }
            (remote_time, local_time, local.is_some())
        };
        if !destination_present {
            return Ok(true);
        }
        match policy.window.order(
            source.map(|time| time.timestamp()),
            destination.map(|time| time.timestamp()),
        ) {
            Some(std::cmp::Ordering::Less) => Ok(self.withhold_update(
                comparison,
                "Destination became newer after the scan; kept for the next comparison",
            )),
            Some(_) => Ok(true),
            None => Err("Update cannot compare current timestamps; compare again".into()),
        }
    }

    /// Execute one comparison, rechecking Update transfers and destructive
    /// source absence after any earlier asynchronous work in the cycle.
    async fn process_comparison_with_provider<P: StorageProvider + ?Sized>(
        &self,
        provider: &mut P,
        config: &CloudConfig,
        comparison: &FileComparison,
        policy: UpdatePolicy,
    ) -> Result<SyncAction, String> {
        // Validate relative_path against traversal attacks (CF-004)
        validate_relative_path(&comparison.relative_path)?;

        let local_rel = comparison
            .local_relative_path
            .as_deref()
            .unwrap_or(&comparison.relative_path);
        let remote_rel = comparison
            .remote_relative_path
            .as_deref()
            .unwrap_or(&comparison.relative_path);
        validate_relative_path(local_rel)?;
        validate_relative_path(remote_rel)?;

        // Resolve via the shared decision so the executed action and the
        // recorded post-sync baseline are always derived the same way.
        let action = self.resolve_action(config, comparison, policy);
        // Whether the transfer left the local file as the baseline may
        // record it (false for a file edited while it was uploaded).
        let mut landed = true;

        // Execute action using provider methods
        match &action {
            SyncAction::Upload => {
                let remote_path = format!(
                    "{}/{}",
                    config.remote_folder.trim_end_matches('/'),
                    remote_rel
                );

                if comparison.is_dir {
                    // Create remote directory
                    if let Err(e) = provider.mkdir(&remote_path).await {
                        // Directory might already exist, log but don't fail
                        tracing::debug!("mkdir {} (may exist): {}", remote_path, e);
                    }
                } else if let Some(local_info) = &comparison.local_info {
                    // Ensure parent directory exists on remote (check first to avoid duplicates)
                    if let Some(parent) = std::path::Path::new(remote_rel).parent() {
                        if !parent.as_os_str().is_empty() {
                            let parent_path = format!(
                                "{}/{}",
                                config.remote_folder.trim_end_matches('/'),
                                parent.to_string_lossy()
                            );
                            if provider.cd(&parent_path).await.is_err() {
                                // Recursive for the same reason as the remote
                                // root above: a file at `a/b/c.txt` needs both
                                // `a` and `a/b`, and one mkdir only ever made
                                // the last one.
                                crate::sync::ensure_remote_dir(provider, &parent_path).await;
                            }
                        }
                    }

                    // Sent again while it changes as it goes up, a few times:
                    // what the remote holds must be a version of the file the
                    // baseline can name. After the stat, the local file is
                    // read again and compared with what was read right before
                    // the upload (size, time, inode, change time), with no
                    // round trip between that reading and the stamp.
                    let local_path = std::path::Path::new(&local_info.path);
                    landed = false;
                    let mut sends = 0;
                    // One bound for all the sends of this file in this cycle.
                    let quiet_deadline = tokio::time::Instant::now() + self.send_quiet_bound;
                    loop {
                        sends += 1;
                        Self::wait_until_quiet(local_path, self.send_quiet_window, quiet_deadline)
                            .await;
                        let upload_root_before = LocalRootIdentity::read(&config.local_folder);
                        let sent = Self::local_file_state(local_path);
                        if !self
                            .recheck_update_transfer(provider, config, comparison, policy)
                            .await?
                        {
                            return Ok(SyncAction::Skip);
                        }
                        tracing::info!(
                            "AeroCloud: uploading local '{}' ({} bytes) to remote '{}'",
                            local_info.path,
                            sent.map_or(local_info.size, |state| state.len),
                            remote_path
                        );
                        self.revoke_cloud_receipt(comparison);
                        provider
                            .upload(&local_info.path, &remote_path, None)
                            .await
                            .map_err(|e| format!("Upload failed: {}", e))?;
                        self.note_upload_ended(&comparison.relative_path, Utc::now());

                        // After upload, stat the remote file to get the server-assigned mtime,
                        // then apply it to the local file so both sides match.
                        // This prevents ping-pong re-sync on all providers (SFTP, FTP, WebDAV, S3, cloud APIs).
                        let uploaded = provider.stat(&remote_path).await;
                        if let Err(e) = &uploaded {
                            tracing::debug!(
                                "Could not stat remote file after upload (non-fatal): {}",
                                e
                            );
                        }
                        let Some(sent) =
                            sent.filter(|sent| Self::local_file_is_still(local_path, sent))
                        else {
                            if sends < UPLOAD_SENDS_WHILE_EDITED
                                && !(config.update_only
                                    && config.sync_direction != CompareDirection::Bidirectional)
                            {
                                tracing::info!(
                                    "AeroCloud: '{}' changed while it uploaded; sending it again",
                                    comparison.relative_path
                                );
                                continue;
                            }
                            // The remote holds one of the sends. The baseline
                            // names no time either side has, so the next cycle
                            // reads both as changed, a conflict, whatever time
                            // the server gives the remote (the scan's time
                            // could read identical within the 2 s window), and
                            // the cycle reports the file.
                            tracing::warn!(
                                "AeroCloud: '{}' kept changing while it uploaded; left as a conflict",
                                comparison.relative_path
                            );
                            self.note_landed_as(
                                &comparison.relative_path,
                                Landed {
                                    destination_side: CompareDirection::LocalToRemote,
                                    remote_size: None,
                                    remote_modified: None,
                                    size: None,
                                    modified: UNSETTLED_BASELINE,
                                    root_identity: None,
                                },
                            );
                            if let Ok(mut unsettled) = self.unsettled.lock() {
                                unsettled.push(comparison.relative_path.clone());
                            }
                            break;
                        };
                        self.settle_upload(
                            &comparison.relative_path,
                            local_path,
                            &config.local_folder,
                            upload_root_before,
                            sent,
                            uploaded.as_ref().ok(),
                            provider
                                .reports_exact_size()
                                .then(|| provider.provider_type()),
                        );
                        break;
                    }
                }
            }
            SyncAction::Download => {
                let local_path = config.local_folder.join(local_rel);

                if comparison.is_dir {
                    // Create local directory
                    if let Err(e) = std::fs::create_dir_all(&local_path) {
                        tracing::warn!(
                            "Failed to create directory {}: {}",
                            local_path.display(),
                            e
                        );
                    }
                } else if let Some(remote_info) = &comparison.remote_info {
                    let before = download_stage::Destination::read(&local_path);
                    if !self
                        .recheck_update_transfer(provider, config, comparison, policy)
                        .await?
                    {
                        return Ok(SyncAction::Skip);
                    }
                    // Archive existing file before overwrite (versioning)
                    if local_path.exists() {
                        let versioning = crate::sync_versioning::SyncVersioning::new(
                            &config.local_folder,
                            config.versioning_strategy.clone(),
                        );
                        if versioning.is_enabled() {
                            if let Err(e) = versioning.archive(&local_path) {
                                tracing::warn!("Versioning archive failed: {}", e);
                            }
                        }
                    }

                    // Ensure parent directory exists
                    if let Some(parent) = local_path.parent() {
                        if let Err(e) = std::fs::create_dir_all(parent) {
                            tracing::warn!(
                                "Failed to create directory {}: {}",
                                parent.display(),
                                e
                            );
                        }
                    }

                    #[cfg(test)]
                    if let Some(hook) = &self.after_local_archive {
                        hook();
                    }
                    // Read last: archiving a large file takes time.
                    if !self.download_may_replace(config, comparison, &local_path)? {
                        return Ok(SyncAction::Skip);
                    }
                    let before = before.map_err(Self::unchecked_destination)?;
                    let Some(stage) = Self::open_stage(&local_path)? else {
                        self.withhold_update(comparison, Self::STAGE_BUSY);
                        return Ok(SyncAction::Skip);
                    };
                    let staged = stage.path_for(&local_path);
                    // A part an interrupted download left beside the file.
                    let _ = crate::providers::atomic_write::hand_over_resumable_part(
                        &local_path,
                        &staged,
                    )
                    .await;
                    self.revoke_cloud_receipt(comparison);
                    provider
                        .download_checked(
                            &remote_info.path,
                            &staged.to_string_lossy(),
                            (remote_info.size > 0).then_some(remote_info.size),
                            None,
                        )
                        .await
                        .map_err(|e| format!("Download failed: {}", e))?;
                    if !self.place_download(config, comparison, &staged, &local_path, &before)? {
                        return Ok(SyncAction::Skip);
                    }
                }
            }
            SyncAction::KeepBoth if !comparison.is_dir => {
                let local_path = config.local_folder.join(local_rel);
                // Persist the dropped baseline BEFORE any filesystem change:
                // if the process exits during the download below, the next
                // cycle must not read this file as baselined and missing
                // locally, or two-way delete propagation would remove the
                // remote copy.
                self.drop_baseline_for(config, comparison)?;
                #[cfg(test)]
                if let Some(hook) = &self.before_keepboth_rename {
                    hook();
                }
                // Rename local file with Dropbox-style conflict suffix to preserve both versions
                let mut set_aside = None;
                if local_path.exists() {
                    #[cfg(test)]
                    if self.fail_keepboth_rename {
                        self.record_dropped_baseline(comparison);
                        return Err(
                            "Failed to preserve local copy before download: injected rename failure"
                                .to_string(),
                        );
                    }
                    match set_aside_as_conflict(&local_path) {
                        Ok(conflict_path) => set_aside = Some(conflict_path),
                        Err(e) => {
                            // Baseline was retired and fenced before the rename;
                            // strip it from any error writeback snapshot so the
                            // active recovery fence stays intact and sibling
                            // unsettled entries can still save (7AW0GU).
                            self.record_dropped_baseline(comparison);
                            return Err(format!(
                                "Failed to preserve local copy before download: {}",
                                e
                            ));
                        }
                    }
                }
                // Download remote version to original path
                if let Some(remote_info) = &comparison.remote_info {
                    if let Some(parent) = local_path.parent() {
                        if let Err(e) = std::fs::create_dir_all(parent) {
                            tracing::warn!(
                                "Failed to create directory {}: {}",
                                parent.display(),
                                e
                            );
                        }
                    }
                    self.revoke_cloud_receipt(comparison);
                    // The download is staged inside the local folder, so an
                    // A -> B -> A root swap during download causes the staged
                    // file to land in B and be absent in A at rename time (the
                    // stage of A was emptied when it was opened), preventing a
                    // baseline from ever being recorded for a file that landed
                    // in another root (7Abf0v, 7Abf1G).
                    let root_before_dl = LocalRootIdentity::read(&config.local_folder);
                    let stage = Self::open_stage(&local_path)
                        .and_then(|stage| stage.ok_or_else(|| Self::STAGE_BUSY.to_string()));
                    let staging_path = stage
                        .as_ref()
                        .map(|stage| stage.path_for(&local_path))
                        .unwrap_or_default();
                    let downloaded = match &stage {
                        Ok(_) => provider
                            .download_checked(
                                &remote_info.path,
                                &staging_path.to_string_lossy(),
                                (remote_info.size > 0).then_some(remote_info.size),
                                None,
                            )
                            .await
                            .map_err(|e| e.to_string()),
                        Err(e) => Err(e.clone()),
                    };
                    let finalized = match downloaded {
                        Err(e) => {
                            let _ = std::fs::remove_file(&staging_path);
                            Err(format!("KeepBoth download failed: {}", e))
                        }
                        Ok(()) => {
                            let root_after_dl = LocalRootIdentity::read(&config.local_folder);
                            if policy.root_identity.is_some()
                                && (root_before_dl != policy.root_identity
                                    || root_after_dl != policy.root_identity)
                            {
                                let _ = std::fs::remove_file(&staging_path);
                                Err("KeepBoth local root changed during download".to_string())
                            } else {
                                // The remote time goes on before the move, as
                                // for a Download. The path was emptied above:
                                // a file saved there since is not replaced.
                                crate::preserve_remote_mtime_dt(
                                    &staging_path,
                                    remote_info.modified,
                                );
                                match download_stage::publish(
                                    &staging_path,
                                    &local_path,
                                    &download_stage::Destination::Absent,
                                ) {
                                    Ok(false) => {
                                        let _ = std::fs::remove_file(&staging_path);
                                        Err("KeepBoth download not put in place: a file was saved there meanwhile"
                                            .to_string())
                                    }
                                    Ok(true) => {
                                        let root_after_rename =
                                            LocalRootIdentity::read(&config.local_folder);
                                        if policy.root_identity.is_some()
                                            && root_after_rename != policy.root_identity
                                        {
                                            Err("KeepBoth local root changed while finalizing download"
                                                .to_string())
                                        } else {
                                            Ok(())
                                        }
                                    }
                                    Err(e) => {
                                        let _ = std::fs::remove_file(&staging_path);
                                        Err(format!(
                                            "KeepBoth downloaded file missing from captured root: {}",
                                            e
                                        ))
                                    }
                                }
                            }
                        }
                    };
                    if let Err(e) = finalized {
                        // The path must not read as a local deletion next cycle,
                        // which a two-way sync would carry to the remote copy. A
                        // file that appeared there meanwhile is not replaced.
                        let root_still_captured = policy.root_identity.is_none()
                            || LocalRootIdentity::read(&config.local_folder)
                                == policy.root_identity;
                        let Some(copy) = set_aside.as_ref().filter(|_| root_still_captured) else {
                            // Never restore or retire fences on a replacement
                            // root or when no set-aside copy exists: keep the
                            // baseline dropped and the recovery fence active.
                            self.record_dropped_baseline(comparison);
                            return Err(e);
                        };
                        let restored = if local_path.exists() {
                            Err("the path holds a file again".to_string())
                        } else {
                            std::fs::rename(copy, &local_path).map_err(|why| why.to_string())
                        };
                        return Err(match restored {
                            Ok(()) => {
                                if let Ok(mut kr) = self.keepboth_restored.lock() {
                                    let local = comparison
                                        .local_relative_path
                                        .as_deref()
                                        .unwrap_or(&comparison.relative_path);
                                    kr.insert(local.to_string());
                                    kr.insert(comparison.relative_path.clone());
                                    if let Some(b) = comparison.baseline_key.as_deref() {
                                        kr.insert(b.to_string());
                                    }
                                }
                                e
                            }
                            Err(why) => {
                                self.record_dropped_baseline(comparison);
                                format!(
                                    "{}; the local copy stays at {} ({})",
                                    e,
                                    copy.display(),
                                    why
                                )
                            }
                        });
                    }
                    // The original path now holds the remote copy with the
                    // remote time, as after a Download, and the baseline
                    // records it (see `baseline_entry_for`).
                    // Record landing metadata BEFORE retiring the pre-rename
                    // active recovery fence, and retire the fence ONLY if
                    // `note_landed_at` verified the file on the captured root
                    // (7AOzFw, 7Abf0v, 7Abf1G).
                    self.note_landed_at(config, &comparison.relative_path, local_rel);
                    let verified_on_captured_root = self
                        .landed
                        .lock()
                        .ok()
                        .and_then(|m| m.get(&comparison.relative_path).copied())
                        .is_some_and(|done| {
                            policy.root_identity.is_none()
                                || done.root_identity == policy.root_identity
                        })
                        && (policy.root_identity.is_none()
                            || LocalRootIdentity::read(&config.local_folder)
                                == policy.root_identity);
                    if verified_on_captured_root {
                        let fence_tokens: Vec<String> = self
                            .keepboth_fence_tokens
                            .lock()
                            .ok()
                            .and_then(|mut fences| fences.remove(&comparison.relative_path))
                            .unwrap_or_default()
                            .into_iter()
                            .map(|(_, tok)| tok)
                            .collect();
                        if !fence_tokens.is_empty() {
                            let local_str = config.local_folder.to_string_lossy().into_owned();
                            if let Err(e) = crate::sync::retire_sync_intent_tokens(
                                &local_str,
                                &config.remote_folder,
                                &fence_tokens,
                            ) {
                                tracing::warn!(
                                    "AeroCloud: failed to retire landed KeepBoth fence for '{}': {}",
                                    comparison.relative_path,
                                    e
                                );
                            }
                        }
                        if let Ok(mut kb) = self.keepboth_landed.lock() {
                            kb.insert(comparison.relative_path.clone());
                        }
                        if let Ok(mut owned) = self.keepboth_landed_owned.lock() {
                            owned.insert(
                                comparison.relative_path.clone(),
                                Self::row_owned_keys(comparison),
                            );
                        }
                    } else {
                        self.record_dropped_baseline(comparison);
                        return Err(
                            "KeepBoth download could not be verified on the captured local root"
                                .to_string(),
                        );
                    }
                }
            }
            SyncAction::DeleteRemote if !comparison.is_dir => {
                let remote_path = format!(
                    "{}/{}",
                    config.remote_folder.trim_end_matches('/'),
                    remote_rel
                );
                if config.update_only
                    && config.sync_direction == CompareDirection::LocalToRemote
                    && !self
                        .update_remote_destination_is_unchanged(
                            provider,
                            config,
                            comparison,
                            &remote_path,
                        )
                        .await?
                {
                    return Ok(SyncAction::Skip);
                }
                // Recheck after the asynchronous destination stat, immediately before deletion.
                if config.update_only && config.sync_direction == CompareDirection::LocalToRemote {
                    if policy.root_identity.is_none()
                        || LocalRootIdentity::read(&config.local_folder) != policy.root_identity
                    {
                        return Err(
                            "AeroCloud local source root changed or is unavailable; delete refused"
                                .into(),
                        );
                    }
                    if !Self::local_source_has_syncable_file(config)? {
                        return Err(
                            "AeroCloud local source has no syncable files; delete refused".into(),
                        );
                    }
                    let source_key = comparison.baseline_key.as_deref().unwrap_or(local_rel);
                    validate_relative_path(source_key)?;
                    if !incremental::local_source_is_absent(&config.local_folder, source_key)?
                        || (source_key != local_rel
                            && !incremental::local_source_is_absent(
                                &config.local_folder,
                                local_rel,
                            )?)
                    {
                        self.withhold_update(
                            comparison,
                            "Source was recreated after the scan; destination kept",
                        );
                        return Ok(SyncAction::Skip);
                    }
                }
                if self.withhold_delete_after_stop(comparison) {
                    return Ok(SyncAction::Skip);
                }
                self.revoke_cloud_receipt(comparison);
                provider
                    .delete(&remote_path)
                    .await
                    .map_err(|e| format!("Delete propagation (remote) failed: {}", e))?;
                tracing::info!("AeroCloud: delete propagated to remote '{}'", remote_path);
            }
            SyncAction::DeleteLocal if !comparison.is_dir => {
                if config.update_only && config.sync_direction == CompareDirection::RemoteToLocal {
                    let remote_path = format!(
                        "{}/{}",
                        config.remote_folder.trim_end_matches('/'),
                        remote_rel
                    );
                    if incremental::remote_state(provider, &remote_path)
                        .await?
                        .is_some()
                    {
                        self.withhold_update(
                            comparison,
                            "Source was recreated after the scan; destination kept",
                        );
                        return Ok(SyncAction::Skip);
                    }
                }
                if config.update_only && config.sync_direction == CompareDirection::RemoteToLocal {
                    if policy.root_identity.is_none()
                        || LocalRootIdentity::read(&config.local_folder) != policy.root_identity
                    {
                        return Err(
                            "Update local root changed or is unavailable; delete refused".into(),
                        );
                    }
                    incremental::local_source_is_absent(&config.local_folder, local_rel)?;
                    let current = std::fs::symlink_metadata(config.local_folder.join(local_rel))
                        .map_err(|e| e.to_string())?;
                    let receipt = self.cloud_receipt_for(config, comparison);
                    if !current.is_file()
                        || !receipt.as_ref().is_some_and(|receipt| {
                            Self::receipt_matches(
                                config,
                                receipt,
                                current.len(),
                                current.modified().ok().map(DateTime::<Utc>::from),
                            )
                        })
                    {
                        self.withhold_review_update(comparison, "Destination changed after the scan or cannot be verified; kept for review in AeroSync");
                        return Ok(SyncAction::Skip);
                    }
                }
                if self.withhold_delete_after_stop(comparison) {
                    return Ok(SyncAction::Skip);
                }
                let local_path = config.local_folder.join(local_rel);
                let unchecked = |e: String| format!("Delete propagation (local) failed: {e}");
                if local_path
                    .try_exists()
                    .map_err(|e| unchecked(format!("cannot check the local path: {e}")))?
                {
                    archive_before_propagated_delete(config, &local_path);
                    #[cfg(test)]
                    if let Some(hook) = &self.after_local_archive {
                        hook();
                    }
                    // Read last: archiving a large file takes time.
                    if !Self::local_file_is_as_scanned(&local_path, comparison)
                        .map_err(unchecked)?
                    {
                        if config.update_only
                            && config.sync_direction == CompareDirection::RemoteToLocal
                        {
                            self.withhold_review_update(
                                comparison,
                                "Destination changed after the scan; kept for review in AeroSync",
                            );
                        } else {
                            self.withhold_update(
                                comparison,
                                "Changed after the scan; kept for the next cycle",
                            );
                        }
                        return Ok(SyncAction::Skip);
                    }
                    // Archiving takes time: AeroCloud may be stopped by now.
                    if self.withhold_delete_after_stop(comparison) {
                        return Ok(SyncAction::Skip);
                    }
                    self.revoke_cloud_receipt(comparison);
                    std::fs::remove_file(&local_path)
                        .map_err(|e| format!("Delete propagation (local) failed: {}", e))?;
                    tracing::info!(
                        "AeroCloud: delete propagated to local '{}'",
                        local_path.display()
                    );
                }
            }
            _ => {}
        }

        if landed
            && matches!(action, SyncAction::Upload | SyncAction::Download)
            && !comparison.is_dir
        {
            self.note_landed_at(config, &comparison.relative_path, local_rel);
        }
        Ok(action)
    }
}

/// Unified helper for one AeroCloud config sync (connect + optional overlay stack +
/// ensure remote + full or preview sync + disconnect).
///
/// This is the single implementation of the previously duplicated sequence:
/// - `lib.rs:perform_background_sync_inner` (background/manual)
/// - `bin/aeroftp_cli.rs:cmd_aerocloud_sync` (one-shot CLI)
///
/// Later multi-pair (and overlay stack work) will call this once per pair.
/// cd/mkdir/ensure is handled inside the plan builders; callers no longer
/// duplicate it.
///
/// The overlay stack is composed by [`open_aerocloud_connection`].
///
/// `store` is passed explicitly (from_cache() or opened vault) so CLI and GUI
/// paths both work. `config` must have protocol_type resolved (CLI does the
/// vault lookup before calling because `set` can run vault-less).
pub async fn sync_one_config(
    config: CloudConfig,
    store: Option<&credential_store::CredentialStore>,
    app: Option<AppHandle>,
    dry_run: bool,
    stop: Option<StopSignal>,
) -> Result<SyncOperationResult, String> {
    let mut config = config;
    let opened = open_aerocloud_connection(&mut config, store, !dry_run).await?;
    if !dry_run {
        // "Sync now" is a full scan: the background scheduler counts it, so
        // a provider's floor between two scans spans it too. It is recorded
        // under the key the scheduler reads the entry by after this
        // connect: the placed folder's when a `~/...` folder was placed and
        // saved here (its ledger state moved with it), the saved one's when
        // the placement is for this run only.
        crate::cloud_scan_schedule::ledger()
            .record_full_scan(&opened.scheduler_key(&config), std::time::Instant::now());
    }
    sync_opened_config(config, opened, app, dry_run, stop).await
}

async fn sync_opened_config(
    config: CloudConfig,
    opened: ConnectedCloudProvider,
    app: Option<AppHandle>,
    dry_run: bool,
    stop: Option<StopSignal>,
) -> Result<SyncOperationResult, String> {
    let scheduler_key = opened.scheduler_key(&config);
    let mut provider = opened.provider;
    // A manual "Sync now" connects here, not through the background cycle, so
    // it is the one that must tell the scheduler what the provider said about
    // scanning. Without it the floor (Tigris, Fastly: 30 minutes) is not known
    // when the first scan of a pair is a manual one, and a short configured
    // interval could scan again at once.
    crate::cloud_scan_schedule::ledger().learn(&scheduler_key, ProviderScanTraits::of(&*provider));

    // NOTE: explicit cd/mkdir that used to sit between wrap and service here
    // (and in the old inner) has been removed: build_sync_plan_with_provider
    // (used by both preview and perform) centralizes ensure_remote.

    let mut svc = CloudService::new();
    svc.stop = stop;
    svc.connection_identity = Some(opened.identity);
    svc.dav_folder = opened.dav_folder.clone();
    if let Some(handle) = app {
        svc.set_app_handle(handle);
    }
    svc.init(config.clone()).await;

    let sync_result = if dry_run {
        svc.preview_full_sync_with_provider(&mut *provider).await
    } else {
        svc.perform_full_sync_with_provider(&mut *provider).await
    };

    let _ = provider.disconnect().await;

    sync_result
}

/// Connect the provider of an AeroCloud config and compose its overlay
/// stack: crypt is resolved from the saved profile first, then AeroCompress
/// wraps it as the outer layer when `config.compress_enabled` is true. Every
/// AeroCloud cycle, full or incremental, reaches the remote through this
/// stack, so names an overlay rewrites are rewritten the same way on both.
#[cfg(test)]
pub(crate) async fn open_aerocloud_provider(
    config: &CloudConfig,
    store: Option<&credential_store::CredentialStore>,
) -> Result<Box<dyn StorageProvider>, String> {
    let mut config = config.clone();
    Ok(open_aerocloud_connection(&mut config, store, true)
        .await?
        .provider)
}

pub(crate) struct ConnectedCloudProvider {
    provider: Box<dyn StorageProvider>,
    identity: Option<String>,
    /// [`cloud_provider_factory::OpenedCloudProvider::endpoint`].
    endpoint: Option<String>,
    /// [`cloud_provider_factory::OpenedCloudProvider::reads_account`].
    account: Option<i64>,
    /// The remote folder the saved settings still hold when this connect
    /// placed the folder for its run only (nothing saved): the scheduler
    /// reads the entry under that folder's key next time.
    saved_folder: Option<String>,
    /// [`cloud_provider_factory::OpenedCloudProvider::dav_folder`].
    dav_folder: Option<crate::sync::DavFolderTarget>,
}

impl ConnectedCloudProvider {
    /// The key the scheduler keeps `config`'s entry under after this
    /// connect: the placed folder's when the placement was saved (the scan
    /// ledger moved with it), the saved folder's when it was for this run
    /// only. A scan recorded or requested under any other key is never read.
    fn scheduler_key(&self, config: &CloudConfig) -> String {
        match &self.saved_folder {
            Some(folder) => crate::cloud_scan_schedule::pair_key(&CloudConfig {
                remote_folder: folder.clone(),
                ..config.clone()
            }),
            None => crate::cloud_scan_schedule::pair_key(config),
        }
    }
}

/// A profile id as `select_aerocloud_profile` reads it: blank means none.
fn pinned_profile_id(id: Option<&str>) -> Option<&str> {
    id.map(str::trim).filter(|id| !id.is_empty())
}

/// The saved profiles a connection's references reach, as
/// `select_aerocloud_profile` resolves them: `connected` is the profile the
/// connection used, `by_name` the one a reference carrying only the config's
/// profile name selects now. Names are not unique, so the two differ when the
/// config is pinned to a homonym that is not the first of its name.
/// `connected` is `None` when no saved profile matched and the connection
/// used the config's own credentials (a legacy config): `by_reference` then
/// says whether the config's reference still selects no profile.
#[derive(Clone)]
pub(crate) struct ProfileResolution {
    pub(crate) connected: Option<String>,
    pub(crate) by_name: Option<String>,
    /// The profile the running config's own reference (its id, else its
    /// name) selects now.
    pub(crate) by_reference: Option<String>,
    /// False without an unlocked vault: no name was resolved, so `by_name`
    /// and `by_reference` say nothing.
    pub(crate) names_read: bool,
    /// The account the connection began with
    /// ([`cloud_provider_factory::OpenedCloudProvider::account`]): the names
    /// are resolved on its list, the endpoint is compared with its settings,
    /// and nothing is written once another account is active (U9). `None`
    /// outside a captured connection (tests): the active list.
    pub(crate) captured: Option<crate::user_partitions::GuiAccountSnapshot>,
}

impl ProfileResolution {
    /// `connected` comes from the connection, which carries the id of the one
    /// profile read that chose it: re-reading the list here could name
    /// another profile if it changed while connecting. Without an unlocked
    /// vault no name resolves, so only an entry pinned to the connected id
    /// can be placed.
    #[cfg(test)]
    pub(crate) fn for_connection(
        store: Option<&credential_store::CredentialStore>,
        config: &CloudConfig,
        connected: Option<String>,
    ) -> Result<Self, String> {
        Self::for_captured_connection(store, config, connected, None)
    }

    /// [`Self::for_connection`] for a connection that captured `captured`:
    /// the names are resolved on that account's list, whichever is active.
    pub(crate) fn for_captured_connection(
        store: Option<&credential_store::CredentialStore>,
        config: &CloudConfig,
        connected: Option<String>,
        captured: Option<&crate::user_partitions::GuiAccountSnapshot>,
    ) -> Result<Self, String> {
        let captured = captured.cloned();
        let Some(store) = store else {
            return Ok(Self {
                connected,
                by_name: None,
                by_reference: None,
                names_read: false,
                captured,
            });
        };
        let reads = captured.as_ref().map(|account| {
            account
                .user
                .unwrap_or(crate::user_partitions::LEGACY_ONLY_ACCOUNT)
        });
        let profiles = crate::user_partitions::mcp_list_server_profiles(store, reads)?;
        let id_of = |profile: Option<&serde_json::Value>| {
            profile
                .and_then(|p| p.get("id"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
        };
        Ok(Self {
            connected,
            by_name: id_of(crate::crypt_overlay_provider::select_aerocloud_profile(
                &profiles,
                None,
                &config.server_profile,
            )),
            by_reference: id_of(crate::crypt_overlay_provider::select_aerocloud_profile(
                &profiles,
                config.server_profile_id.as_deref(),
                &config.server_profile,
            )),
            names_read: true,
            captured,
        })
    }

    /// The account the names and the endpoint are read for: the captured
    /// one, the legacy owner only for a legacy capture; `None`, the active.
    fn reads_account(&self) -> Option<i64> {
        self.captured.as_ref().map(|account| {
            account
                .user
                .unwrap_or(crate::user_partitions::LEGACY_ONLY_ACCOUNT)
        })
    }
}

/// Whether a stored profile reference reaches the profile the running config
/// connected to: a reference pinned by id when it is that id, a reference by
/// name when it is the running config's name and that name selects the
/// connected profile. A homonymous profile's login folder never lands in an
/// entry that resolves elsewhere; that entry's own connect places it.
///
/// A legacy connection, made with the config's own credentials because no
/// saved profile matched, reaches the entries that carry the running config's
/// own reference while that reference still selects no saved profile: they
/// connect with the same credentials. Without the names read nothing is known
/// of that, and nothing is placed.
fn same_server_profile(
    stored_id: Option<&str>,
    stored_name: &str,
    config: &CloudConfig,
    resolution: &ProfileResolution,
) -> bool {
    let Some(connected) = resolution.connected.as_deref() else {
        return resolution.names_read
            && resolution.by_reference.is_none()
            && pinned_profile_id(stored_id)
                == pinned_profile_id(config.server_profile_id.as_deref())
            && stored_name == config.server_profile;
    };
    match pinned_profile_id(stored_id) {
        Some(stored) => stored == connected,
        None => {
            stored_name == config.server_profile && resolution.by_name.as_deref() == Some(connected)
        }
    }
}

/// Where a `~/...` or bare relative remote folder lands under the login folder on the
/// connected provider, written nowhere: a preview syncs against it without
/// changing the saved target. On a protocol with a login folder (SFTP, SCP,
/// FTP, FTPS) a `/~/...` value names a literal `~` directory written by
/// mistake: it is refused with the correction, never synced. Elsewhere `~`
/// has no meaning and the folder is used as written. `None` when there is
/// nothing to place.
pub(crate) async fn place_login_relative_remote_folder(
    provider: &mut dyn StorageProvider,
    config: &CloudConfig,
) -> Result<Option<String>, String> {
    // A saved folder with a `..` step or a NUL (written by hand, or saved
    // before the saves refused it) is refused before anything is placed or
    // synced against it; its `.` and empty steps are kept as saved.
    crate::cloud_config::refuse_a_saved_remote_folder(&config.remote_folder)?;
    // The connected provider decides, not the config's protocol field, which a
    // legacy config may leave empty.
    if !matches!(
        provider.provider_type(),
        ProviderType::Sftp | ProviderType::Scp | ProviderType::Ftp | ProviderType::Ftps
    ) {
        return Ok(None);
    }
    let remote = config.remote_folder.as_str();
    if remote == "/~" || remote.starts_with("/~/") {
        return Err(
            "the remote folder names a literal '~' directory under the root: write the \
             login folder as '~/...' (without the leading '/') or an absolute path"
                .to_string(),
        );
    }
    // A bare relative folder (`docs`) is opened under the login folder on
    // these protocols, as `~/docs` is: placed now, before any `cd`, so no
    // relative `CWD` is ever sent from a folder the session moved to (a
    // probe that entered `docs` then read the scan's `docs` as `docs/docs`).
    let form = crate::crypt_overlay_provider::login_relative_form(remote, true);
    if !crate::crypt_overlay_provider::is_login_relative_scope(&form) {
        return Ok(None);
    }
    let placed = crate::crypt_overlay_provider::resolve_home_scope(provider, &form)
        .await?
        .ok_or_else(|| "the remote folder could not be placed".to_string())?;
    // The placed folder is the server's login folder plus the saved rest, and
    // is saved and read back by the saved rule, which takes `\` as a
    // separator too (a Windows-backed server reads it so). A login folder
    // with a `..` step under that rule is refused here, before anything is
    // saved or synced, and never saved for the next sync to refuse.
    if crate::util::path_location::saved_location_problem(&placed).is_some() {
        return Err(
            "the server's login folder contains a '..' step (a backslash counts as a \
             separator): set the remote folder as an absolute path"
                .to_string(),
        );
    }
    Ok(Some(placed))
}

/// A test's edit between the placement's first read and its locked writes,
/// as another window saving meanwhile would make. Tests that set it run
/// under the scratch-config lock, one at a time.
#[cfg(test)]
static BETWEEN_PLACEMENT_READ_AND_WRITE: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>> =
    std::sync::Mutex::new(None);

/// A test's edit after the caller resolved the profile names and before the
/// placement locks the profile list, as a rename in another window would.
#[cfg(test)]
static BEFORE_PLACEMENT_LOCK: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>> =
    std::sync::Mutex::new(None);

/// Place a `~/...` remote folder under the login folder on the connected
/// provider and persist the absolute value, so the index identity is born on
/// the folder the session opens and never on the `~` form. Refusals as
/// [`place_login_relative_remote_folder`]. Returns the placed absolute path,
/// `None` when the remote folder was already absolute.
///
/// With `store`, the profile names are resolved again while the saved
/// profile list is locked ([`crate::user_partitions::ProfileListLock`], which
/// every writer of the list takes, a rename, a delete, an import or a save
/// alike), and stay locked until the placement is written: a name that moves
/// to another profile meanwhile never carries this login folder there.
/// Under the same lock the saved settings must still name `endpoint`, the
/// endpoint the connection was built for
/// ([`cloud_provider_factory::OpenedCloudProvider::endpoint`]): a profile
/// edited to another host, port, user or starting folder since the connect
/// keeps its entries as they were, and so does a connection whose endpoint
/// is unknown. The session still syncs the folder it placed.
/// Without a store (tests, a locked vault) `resolution` is used as given.
pub(crate) async fn anchor_login_relative_remote_folder(
    provider: &mut dyn StorageProvider,
    config: &CloudConfig,
    resolution: &ProfileResolution,
    store: Option<&credential_store::CredentialStore>,
    endpoint: Option<&str>,
) -> Result<Option<String>, String> {
    anchor_and_save_login_relative_remote_folder(provider, config, resolution, store, endpoint)
        .await
        .map(|placed| placed.map(|(folder, _)| folder))
}

/// [`anchor_login_relative_remote_folder`], with whether the placed folder
/// is for this run only: `true` when the saved entry still names the `~`
/// form under its key, so the scheduler reads it there next time.
async fn anchor_and_save_login_relative_remote_folder(
    provider: &mut dyn StorageProvider,
    config: &CloudConfig,
    resolution: &ProfileResolution,
    store: Option<&credential_store::CredentialStore>,
    endpoint: Option<&str>,
) -> Result<Option<(String, bool)>, String> {
    let Some(placed) = place_login_relative_remote_folder(provider, config).await? else {
        return Ok(None);
    };
    #[cfg(test)]
    if let Some(edit) = BEFORE_PLACEMENT_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        edit();
    }
    // The lock before the config and pairs write locks, which no holder of
    // those takes after them; nothing below awaits while it is held.
    let (profiles_locked, resolution) = match store {
        Some(store) => (
            Some(crate::user_partitions::ProfileListLock::acquire_for_path(
                &crate::user_partitions::cli_db_path()?,
            )?),
            ProfileResolution::for_captured_connection(
                Some(store),
                config,
                resolution.connected.clone(),
                resolution.captured.as_ref(),
            )?,
        ),
        None => (None, resolution.clone()),
    };
    // A filesystem without file locks gives a holder that excludes no other
    // writer: a rename could move a profile name between the resolution
    // above and the writes below. The placed folder is then used for this
    // run only, as for an endpoint the settings no longer name, and the next
    // connect places it again.
    if profiles_locked
        .as_ref()
        .is_some_and(|lock| !lock.is_exclusive())
    {
        tracing::warn!(
            "AeroCloud: the profile list cannot be locked on this filesystem: the placed \
             remote folder is used for this run only"
        );
        return Ok(Some((placed, true)));
    }
    let resolution = &resolution;
    // Each entry, read now, must still connect to the endpoint the session
    // reached: its own protocol and connection parameters, and the saved
    // profile it selects as it is now. An entry that cannot say (no
    // endpoint from the connect, settings that no longer read) is left as it
    // was.
    let reaches_the_endpoint = |entry: &CloudConfig| {
        let Some(store) = store else {
            return true;
        };
        let reaches = endpoint.is_some()
            && matches!(
                cloud_provider_factory::current_endpoint_fingerprint(
                    store,
                    entry,
                    resolution.reads_account(),
                ),
                Ok(Some(now)) if Some(now.as_str()) == endpoint
            );
        if !reaches {
            // The folder stays out of the log, as it stays out of every
            // refusal: a saved value may carry a token.
            tracing::warn!(
                "AeroCloud: the settings of '{}' changed since this connect: its remote \
                 folder is placed for this run only",
                entry.server_profile
            );
        }
        reaches
    };
    let unresolved = config.remote_folder.clone();
    // Persist on the raw provider's answer, before any overlay wraps it: the
    // `~` form only exists to be placed once. Each file is written only when
    // it holds an entry to place: a strict read decides, so a file that cannot
    // be read is an error and is never rewritten, and a file with nothing to
    // place keeps its bytes. The mutation re-checks under the write lock.
    let config_unplaced = |stored: &CloudConfig| {
        stored.remote_folder == unresolved
            && stored.local_folder == config.local_folder
            && same_server_profile(
                stored.server_profile_id.as_deref(),
                &stored.server_profile,
                config,
                resolution,
            )
            && reaches_the_endpoint(stored)
    };
    // Profile names are not unique: the local folder is part of the pair's
    // identity (`pair_key`), so an homonymous pair on another machine keeps
    // its own `~` form until its own connect places it.
    // A pair names its profile without an id, so it resolves by name: a
    // connection pinned by id may have reached another homonymous profile.
    let pair_unplaced = |pair: &cloud_pairs::CloudPathPair| {
        pair.remote_path == unresolved
            && same_server_profile(None, &pair.server_profile, config, resolution)
            && pair.local_path == config.local_folder
            && reaches_the_endpoint(&pair.to_cloud_config())
    };
    // Both files are read before either is written, so an unreadable one
    // leaves the other untouched too.
    // The key the scheduler keeps an entry under: its profile resolved as
    // the worker resolves it, and its folders. An entry this connect does
    // not place keeps syncing under its own key; only one on this config's
    // `~` key (the same profile, under another name) keeps that key in use.
    let key_of = |entry: &CloudConfig| {
        let mut entry = entry.clone();
        cloud_provider_factory::resolve_scheduler_profile(store, &mut entry);
        crate::cloud_scan_schedule::pair_key(&entry)
    };
    let from = key_of(config);
    let keeps_the_key = |entry: &CloudConfig| key_of(entry) == from;
    let stored_config = cloud_config::load_cloud_config_strict()?;
    let stored_pairs = cloud_pairs::load_cloud_pairs_config_strict()?;
    let place_config = config_unplaced(&stored_config);
    let place_pairs = stored_pairs.pairs.iter().any(pair_unplaced);
    let mut key_still_used = !place_config && keeps_the_key(&stored_config);
    if !place_pairs {
        key_still_used |= stored_pairs
            .pairs
            .iter()
            .any(|pair| keeps_the_key(&pair.to_cloud_config()));
    }
    #[cfg(test)]
    if let Some(edit) = BETWEEN_PLACEMENT_READ_AND_WRITE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        edit();
    }
    // The placement was resolved for the account the connection began with
    // (U9): written while another one is active, it would carry that
    // account's login folder into entries this one resolves. The account is
    // compared and the files written in one critical section (the session
    // and the active-account row held, the profile list already locked): a
    // switch first refuses the run with nothing persisted.
    let mut write = || -> Result<bool, String> {
        let mut persisted = false;
        if place_config {
            persisted |= cloud_config::with_cloud_config_mut(|stored| {
                let unplaced = config_unplaced(stored);
                if unplaced {
                    stored.remote_folder = placed.clone();
                } else {
                    key_still_used |= keeps_the_key(stored);
                }
                Ok(unplaced)
            })?;
        }
        if place_pairs {
            persisted |= cloud_pairs::with_cloud_pairs_mut(|pairs| {
                let mut moved = false;
                for pair in pairs.pairs.iter_mut() {
                    if pair_unplaced(pair) {
                        pair.remote_path = placed.clone();
                        moved = true;
                    } else {
                        key_still_used |= keeps_the_key(&pair.to_cloud_config());
                    }
                }
                Ok(moved)
            })?;
        }
        Ok(persisted)
    };
    let persisted = match resolution.captured.as_ref() {
        Some(captured) => crate::credential_store::off_async_worker(|| {
            crate::user_partitions::with_gui_account_snapshot_without_the_list_lock(captured, write)
        })?,
        None => write()?,
    };
    // The saved entries now carry the absolute folder, so the scheduler
    // reads them under its key: what the scan ledger held under the `~` key
    // (a request, a floor) moves with them. Every caller that places, the
    // manual sync, the background cycles and the folder picker, goes
    // through here. When an entry left unplaced still syncs under the `~`
    // key (the same profile, named as it was before a rename), the state is
    // copied, not moved: both keys keep a request until each one's scan
    // answers it. An entry of another profile on the same folders has a key
    // of its own, and keeps nothing of this one.
    if persisted {
        let placed_config = CloudConfig {
            remote_folder: placed.clone(),
            ..config.clone()
        };
        let to = key_of(&placed_config);
        let mut ledger = crate::cloud_scan_schedule::ledger();
        if key_still_used {
            ledger.copied(&from, &to);
        } else {
            ledger.moved(&from, &to);
        }
    }
    // Nothing written while an entry still syncs under the `~` key (its
    // settings no longer reach this endpoint): the placement was for this run
    // only. Nothing written because an earlier connect placed it: the files
    // already name the placed folder.
    Ok(Some((placed, !persisted && key_still_used)))
}

/// Preserve the identity of the exact factory connection through the validated overlay stack.
///
/// `config` is taken mutable because a `~/...` remote folder is placed under
/// the login folder here and the absolute value written back into it: every
/// caller then syncs the folder the session actually opened, never the `~`
/// form.
async fn open_aerocloud_connection(
    config: &mut CloudConfig,
    store: Option<&credential_store::CredentialStore>,
    persist_placement: bool,
) -> Result<ConnectedCloudProvider, String> {
    if !config.enabled {
        return Err("AeroCloud is not enabled".to_string());
    }
    if config.server_profile.is_empty() {
        return Err(
            "AeroCloud has no server profile. Set one with the GUI or `aeroftp aerocloud set --profile <name>`."
                .to_string(),
        );
    }

    // Fail-closed on a locked vault (audit A-H1). The per-profile crypt-overlay
    // binding lives in the credential store; without it we cannot prove the
    // profile is not bound to a zero-knowledge overlay. Proceeding would skip
    // the crypt wrap while the compress layer (gated only on config) still runs,
    // uploading AECP-wrapped plaintext to a remote the user configured for
    // encryption and mis-reading prior ciphertext back as legacy. Direct-auth
    // providers already fail without the vault; OAuth providers can connect from
    // the token cache, so this guard is the one place that closes the gap. Refuse
    // before connecting so a locked vault never opens a session at all.
    let store = store.ok_or_else(|| {
        "vault is locked: refusing AeroCloud sync (cannot verify the profile's \
         encryption binding). Unlock the vault and retry."
            .to_string()
    })?;

    // A folder a failed Proton Drive mode switch left spelled for the other
    // mode is not synced until it is repaired.
    crate::proton_mode_switch::refuse_an_unrepaired_folder(config, store)?;

    // The protocol the saved profile speaks, as the placement check reads it.
    cloud_provider_factory::apply_saved_profile_protocol(store, config);
    let opened = cloud_provider_factory::create_cloud_connection(config)
        .await
        .map_err(|e| format!("failed to connect provider: {e}"))?;
    // The scheduler keys the pair by the profile this connection used.
    if opened.profile_id.is_some() {
        config.resolved_profile_id = opened.profile_id.clone();
    }
    compose_aerocloud_connection(opened, config, store, persist_placement).await
}

/// The part of [`open_aerocloud_connection`] after the connect: place the
/// remote folder, then wrap the overlays of the profile the connection used.
/// Split at the connect so a test can change the saved profiles in between,
/// as an edit made while connecting would.
async fn compose_aerocloud_connection(
    opened: cloud_provider_factory::OpenedCloudProvider,
    config: &mut CloudConfig,
    store: &credential_store::CredentialStore,
    persist_placement: bool,
) -> Result<ConnectedCloudProvider, String> {
    // The account every read below answers for: the captured one, or the
    // legacy owner only (never the active account for a legacy capture, U9).
    let reads = opened.reads_account();
    let mut provider = opened.provider;
    let Some(account) = reads else {
        let _ = provider.disconnect().await;
        return Err("the connection captured no account".into());
    };
    // A `~/...` remote folder is placed under the login folder here, on the
    // raw provider (through the overlay `~` is a ciphertext name), and the
    // absolute value persisted: the cycle below, its index identity and every
    // later connect read the placed folder, never the `~` form.
    // A preview places the folder for its own run only: the saved target
    // changes when a cycle that executes places it.
    // The placement reads the profiles of the captured account, and writes
    // nothing once another one is active.
    let remote_folder = if persist_placement {
        let resolution = ProfileResolution::for_captured_connection(
            Some(store),
            config,
            opened.profile_id.clone(),
            opened.account.as_ref(),
        )?;
        anchor_and_save_login_relative_remote_folder(
            &mut *provider,
            config,
            &resolution,
            Some(store),
            opened.endpoint.as_deref(),
        )
        .await?
    } else {
        place_login_relative_remote_folder(&mut *provider, config)
            .await?
            .map(|placed| (placed, false))
    };
    let mut saved_folder = None;
    if let Some((placed, run_only)) = remote_folder {
        if run_only {
            saved_folder = Some(config.remote_folder.clone());
        }
        config.remote_folder = placed;
    }
    let composed = wrap_aerocloud_connection(
        provider,
        opened.overlay_binding,
        opened.profile_id,
        config,
        store,
        account,
        opened.account.as_ref(),
    )
    .await;
    // A connect that fails after a placement for this run only gives the
    // config back with the saved folder: the caller files the failure under
    // the key the scheduler reads the saved entry by.
    if composed.is_err() {
        if let Some(saved) = &saved_folder {
            config.remote_folder = saved.clone();
        }
    }
    let provider = composed?;
    Ok(ConnectedCloudProvider {
        provider,
        identity: opened.identity,
        endpoint: opened.endpoint,
        account: Some(account),
        saved_folder,
        dav_folder: opened.dav_folder,
    })
}

/// The overlays of [`compose_aerocloud_connection`], on the folder placed.
/// `account` is the one the connection reads for and `captured` its
/// snapshot (U9): the binding and the overlay stack are that account's, and
/// an unchanged snapshot at the end proves no switch happened meanwhile.
async fn wrap_aerocloud_connection(
    mut provider: Box<dyn StorageProvider>,
    overlay_binding: serde_json::Value,
    profile_id: Option<String>,
    config: &CloudConfig,
    store: &credential_store::CredentialStore,
    account: i64,
    captured: Option<&crate::user_partitions::GuiAccountSnapshot>,
) -> Result<Box<dyn StorageProvider>, String> {
    if cloud_provider_factory::current_overlay_binding(config, store, Some(account))?
        != overlay_binding
    {
        let _ = provider.disconnect().await;
        return Err("Profile encryption binding changed while connecting; retry the cycle".into());
    }

    // The overlay comes from the profile the connection used, never from a
    // second resolution of the name, which could pick a homonym.
    provider = crypt_overlay_provider::build_aerocloud_overlay_stack(
        provider,
        profile_id
            .as_deref()
            .or(config.server_profile_id.as_deref()),
        &config.server_profile,
        store,
        account,
    )
    .await
    .map_err(|e| format!("overlay stack refused the sync: {e}"))?;
    // Mixed mode passes writes outside the overlay anchor through as
    // plaintext: a sync target that resolved elsewhere (a persisted folder
    // from another login home, a hand-set absolute path) must be refused
    // here, before any transfer, not uploaded cleartext.
    if let Err(e) = ensure_remote_folder_within_overlay(&mut *provider, &config.remote_folder) {
        let _ = provider.disconnect().await;
        return Err(e);
    }
    if config.compress_enabled {
        validate_compress_level(config.compress_level)?;
        provider = Box::new(CompressOverlayProvider::new(
            provider,
            config.compress_level,
        ));
    }
    if cloud_provider_factory::current_overlay_binding(config, store, Some(account))?
        != overlay_binding
    {
        let _ = provider.disconnect().await;
        return Err(
            "Profile encryption binding changed during overlay composition; retry the cycle".into(),
        );
    }
    // The overlay stack read the profile and its keys for the active account.
    // The snapshot carries the activation revision, so an unchanged one
    // proves that account was the connection's all along (A, B, A included).
    if let Some(captured) = captured {
        if let Err(error) = crate::credential_store::off_async_worker(|| {
            cloud_provider_factory::account_unchanged(captured)
        }) {
            let _ = provider.disconnect().await;
            return Err(error);
        }
    }
    Ok(provider)
}

/// Refuse a sync whose remote folder sits outside the resolved crypt overlay
/// anchor. The overlay's mixed mode encrypts writes strictly below the scope
/// and passes everything else through as plaintext, so an out-of-scope target
/// (a folder persisted under a previous login home, or a hand-set absolute
/// path) would upload cleartext next to the vault it was meant to protect.
/// The containment test is the overlay's own
/// ([`crypt_overlay_provider::CryptOverlayProvider::covers`]):
/// the anchor itself and the paths below it, in either spelling the provider
/// reads as the same folder, are in scope, anything else is not. A provider
/// without a crypt overlay, a whole-remote scope and a relative target
/// (encrypted in full) are all unrestricted.
fn ensure_remote_folder_within_overlay(
    provider: &mut dyn StorageProvider,
    remote_folder: &str,
) -> Result<(), String> {
    let Some(overlay) = provider
        .as_any_mut()
        .downcast_mut::<crypt_overlay_provider::CryptOverlayProvider>()
    else {
        return Ok(());
    };
    if overlay.covers(remote_folder) {
        return Ok(());
    }
    Err(
        "The AeroCloud remote folder is outside the profile's encrypted overlay folder: \
         refusing to sync plaintext outside it"
            .to_string(),
    )
}

/// What a connected provider said about how a pair may be scanned, for the
/// background scheduler to remember between cycles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderScanTraits {
    /// [`StorageProvider::min_full_scan_interval`] of the composed stack.
    pub min_full_scan_interval: Option<Duration>,
    /// [`StorageProvider::reports_exact_size`] of the composed stack: the
    /// incremental pass reads local sizes against the baseline only when it
    /// is true.
    pub exact_sizes: bool,
}

/// Tell the shared scan ledger what a connected provider said about scanning
/// (its full-scan floor, exact sizes), under the pair's key. The background
/// cycle reports the same traits through its report; a manual "Sync now"
/// connects on its own path and uses this.
pub(crate) fn remember_scan_traits(config: &CloudConfig, provider: &dyn StorageProvider) {
    crate::cloud_scan_schedule::ledger().learn(
        &crate::cloud_scan_schedule::pair_key(config),
        ProviderScanTraits::of(provider),
    );
}

impl ProviderScanTraits {
    pub(crate) fn of(provider: &dyn StorageProvider) -> Self {
        Self {
            min_full_scan_interval: provider.min_full_scan_interval(),
            exact_sizes: provider.reports_exact_size(),
        }
    }
}

/// One pair's background cycle: what it did, whether it scanned the whole
/// remote folder, and what the provider said about scanning.
#[derive(Debug, Clone)]
pub struct PairCycleReport {
    pub result: SyncOperationResult,
    /// Whether the cycle listed the whole remote folder (a full sync).
    pub ran_full_scan: bool,
    /// `None` when the cycle never connected.
    pub traits: Option<ProviderScanTraits>,
    /// The paths an incremental pass could not sync, for the worker to try
    /// again (a full scan reads them all anyway, and reports none).
    pub failed_paths: Vec<FailedPath>,
    /// The scheduler key of the config the connection opened: the remote
    /// folder may have been placed (`~/...` resolved under the login folder)
    /// during connect, so it can differ from the key the caller computed
    /// before the cycle.
    pub placed_key: String,
}

/// A pair's background cycle that failed. A failure after the connection
/// still carries what the provider said about scanning: the floor it
/// declared holds the next scans of the pair back even while the error
/// lasts, and a failure that dropped it would let a fallback scan run every
/// cycle.
#[derive(Debug, Clone)]
pub struct PairCycleError {
    pub message: String,
    /// `None` when the cycle never connected.
    pub traits: Option<ProviderScanTraits>,
    /// The incremental pass refused a plan that no longer matches the pair
    /// (config or local root changed since the watcher prepared it): the
    /// worker answers with a full scan instead of dropping the changes.
    pub needs_full_scan: bool,
    /// The scheduler key of the config the connection ended with: the remote
    /// folder may have been placed (`~/...` resolved under the login folder)
    /// during connect, so it can differ from the key the caller computed
    /// before the cycle. When the connect itself failed it is the key of the
    /// config as far as the attempt mutated it.
    pub placed_key: String,
}

impl PairCycleError {
    pub(crate) fn before_connecting(message: String, placed_key: String) -> Self {
        Self {
            message,
            traits: None,
            needs_full_scan: false,
            placed_key,
        }
    }
}

/// A path an incremental pass could not sync, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedPath {
    /// Relative to the pair's local folder.
    pub key: String,
    pub error: String,
}

/// A full sync of one pair, for the background worker: [`sync_one_config`]
/// that also reports the provider's scan traits.
pub async fn run_pair_full_cycle(
    config: CloudConfig,
    store: Option<&credential_store::CredentialStore>,
    app: Option<AppHandle>,
    stop: Option<StopSignal>,
) -> Result<PairCycleReport, PairCycleError> {
    let mut config = config;
    let opened = match open_aerocloud_connection(&mut config, store, true).await {
        Ok(opened) => opened,
        Err(message) => {
            return Err(PairCycleError::before_connecting(
                message,
                crate::cloud_scan_schedule::pair_key(&config),
            ));
        }
    };
    let placed_key = opened.scheduler_key(&config);
    let mut provider = opened.provider;
    let traits = ProviderScanTraits::of(&*provider);
    let mut svc = CloudService::new();
    svc.stop = stop;
    svc.connection_identity = Some(opened.identity);
    svc.dav_folder = opened.dav_folder.clone();
    if let Some(handle) = app {
        svc.set_app_handle(handle);
    }
    svc.init(config).await;
    let result = svc.perform_full_sync_with_provider(&mut *provider).await;
    let _ = provider.disconnect().await;
    match result {
        Ok(result) => Ok(PairCycleReport {
            result,
            ran_full_scan: true,
            traits: Some(traits),
            failed_paths: Vec::new(),
            placed_key,
        }),
        Err(message) => Err(PairCycleError {
            message,
            traits: Some(traits),
            needs_full_scan: false,
            placed_key,
        }),
    }
}

/// State that a folder pair is compared by size only: a warning the first
/// time in this process, debug afterwards, so a folder synced every minute does
/// not repeat the same warning in the log every cycle.
fn log_size_only_window(
    label: &str,
    config: &CloudConfig,
    window: crate::sync_core::mtime::ModifyWindow,
) {
    let pair = format!(
        "{}\u{0}{}",
        config.local_folder.display(),
        config.remote_folder
    );
    if first_size_only_notice(pair) {
        tracing::warn!("{label}: {}", window.describe());
    } else {
        tracing::debug!("{label}: {}", window.describe());
    }
}

/// Whether this is the first size-only notice for `pair` in this process.
fn first_size_only_notice(pair: String) -> bool {
    static WARNED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    WARNED
        .get_or_init(Default::default)
        .lock()
        .map(|mut warned| warned.insert(pair))
        .unwrap_or(true)
}

impl Default for CloudService {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
pub(crate) mod baseline_tests {
    use super::*;

    fn fi(size: u64, mtime_secs: i64) -> FileInfo {
        FileInfo {
            name: "f".to_string(),
            path: "/f".to_string(),
            size,
            modified: Some(DateTime::<Utc>::from_timestamp(mtime_secs, 0).unwrap()),
            is_dir: false,
            checksum: None,
            checksum_alg: None,
        }
    }

    fn dir_info() -> FileInfo {
        let mut d = fi(0, 0);
        d.is_dir = true;
        d
    }

    fn cmp(
        status: SyncStatus,
        local: Option<FileInfo>,
        remote: Option<FileInfo>,
        previously_synced: bool,
        is_dir: bool,
    ) -> FileComparison {
        FileComparison {
            local_relative_path: None,
            remote_relative_path: None,
            name_match_blocked: false,
            relative_path: "f.txt".to_string(),
            status,
            local_info: local,
            remote_info: remote,
            is_dir,
            sync_reason: String::new(),
            previously_synced,
            baseline_key: None,
            recovery_fence_keys: Vec::new(),
            recovery_fence_tokens: Vec::new(),
        }
    }

    fn cfg(direction: CompareDirection, preserve: bool, strategy: ConflictStrategy) -> CloudConfig {
        CloudConfig {
            sync_direction: direction,
            preserve_remote_deletes: preserve,
            conflict_strategy: strategy,
            ..Default::default()
        }
    }

    #[test]
    fn identical_cloud_config_cannot_reuse_proof_from_a_different_resolved_connection() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let config = CloudConfig {
            local_folder: root.path().into(),
            update_only: true,
            sync_direction: CompareDirection::LocalToRemote,
            ..Default::default()
        };
        let row = cmp(SyncStatus::RemoteOnly, None, Some(fi(7, 1000)), true, false);
        let mut svc = CloudService::new();
        svc.connection_identity = Some(Some("resolved-host-account-one".into()));
        svc.cloud_receipts.lock().unwrap().insert(
            "f.txt".into(),
            CloudTransferReceipt {
                scope: svc.effective_receipt_scope(&config).unwrap(),
                remote_key: "f.txt".into(),
                destination_side: CompareDirection::LocalToRemote,
                utc_remote_time: true,
                destination: SyncIndexEntry {
                    size: 7,
                    modified: fi(7, 1000).modified,
                    is_dir: false,
                    uploaded_at: None,
                },
            },
        );
        assert!(svc.cloud_receipt_for(&config, &row).is_some());
        svc.connection_identity = Some(Some("resolved-host-account-two".into()));
        assert!(svc.cloud_receipt_for(&config, &row).is_none());
        svc.connection_identity = Some(None);
        assert!(svc.cloud_receipt_for(&config, &row).is_none());
    }

    #[test]
    fn a_durable_identity_receipt_authorizes_update_only_cleanup() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let config = CloudConfig {
            local_folder: root.path().into(),
            update_only: true,
            preserve_remote_deletes: false,
            sync_direction: CompareDirection::LocalToRemote,
            ..Default::default()
        };
        let mut svc = CloudService::new();
        svc.connection_identity = Some(Some("durable@example.test".into()));
        svc.cloud_receipts.lock().unwrap().insert(
            "f.txt".into(),
            CloudTransferReceipt {
                scope: svc.effective_receipt_scope(&config).unwrap(),
                remote_key: "f.txt".into(),
                destination_side: CompareDirection::LocalToRemote,
                utc_remote_time: true,
                destination: SyncIndexEntry {
                    size: 7,
                    modified: fi(7, 1000).modified,
                    is_dir: false,
                    uploaded_at: None,
                },
            },
        );
        let mut rows = vec![cmp(
            SyncStatus::RemoteOnly,
            None,
            Some(fi(7, 1000)),
            false,
            false,
        )];
        svc.apply_cloud_authority(&config, &mut rows);
        assert!(rows[0].previously_synced);
        assert_eq!(
            svc.resolve_action(
                &config,
                &rows[0],
                UpdatePolicy {
                    allow_orphan_deletes: true,
                    ..UpdatePolicy::default()
                }
            ),
            SyncAction::DeleteRemote
        );
    }

    /// A FileLu upload receipt saved before the fix still proves the unchanged
    /// remote file; a marked receipt, another gap, another provider or a local
    /// destination does not.
    #[test]
    fn a_filelu_upload_receipt_from_before_the_utc_fix_still_proves_the_remote_file() {
        // FileLu lists the file as "2026-04-17 16:29:19" (US Eastern). The old
        // receipt holds that string read as UTC; the listing now reads it as
        // the real instant, 20:29:19Z. Same file, same receipt.
        let old = crate::parse_remote_datetime("2026-04-17 16:29:19").unwrap();
        let now = crate::parse_remote_datetime("2026-04-17T20:29:19Z").unwrap();
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let config_for = |protocol: &str, direction: CompareDirection| CloudConfig {
            local_folder: root.path().into(),
            update_only: true,
            preserve_remote_deletes: false,
            sync_direction: direction,
            protocol_type: protocol.to_string(),
            ..Default::default()
        };
        let reason_with = |config: &CloudConfig,
                           utc_remote_time: bool,
                           receipt_time,
                           listed_time: DateTime<Utc>| {
            let svc = CloudService::new();
            let receipt = CloudTransferReceipt {
                scope: svc.effective_receipt_scope(config).unwrap(),
                remote_key: "f.txt".into(),
                destination_side: config.sync_direction,
                utc_remote_time,
                destination: SyncIndexEntry {
                    size: 7,
                    modified: Some(receipt_time),
                    is_dir: false,
                    uploaded_at: None,
                },
            };
            svc.cloud_receipts
                .lock()
                .unwrap()
                .insert("f.txt".into(), receipt);
            let listed = fi(7, listed_time.timestamp());
            let row = if config.sync_direction == CompareDirection::LocalToRemote {
                cmp(SyncStatus::RemoteOnly, None, Some(listed), true, false)
            } else {
                cmp(SyncStatus::LocalOnly, Some(listed), None, true, false)
            };
            svc.changed_destination_reason(config, &row)
        };
        // A receipt saved before the fix.
        let reason = |config: &CloudConfig, receipt_time, listed_time| {
            reason_with(config, false, receipt_time, listed_time)
        };
        let filelu = config_for("filelu", CompareDirection::LocalToRemote);
        assert_eq!(reason(&filelu, old, now), None);
        // Its time is the old reading, never a real instant, so the listed
        // time is never compared to it as one: a same-size file whose real
        // upload time equals the stored wall-clock value (uploaded 4 hours
        // before the original, then moved in or restored) is a change, and so
        // is a listing that happens to equal the stored value.
        assert!(reason(&filelu, old, old).is_some());
        assert!(reason(&filelu, now, now).is_some());
        // A receipt minted or migrated since the fix holds the real time: a
        // same-size file replaced on the server exactly 4 hours later (the
        // old reading of its time is the receipt's) is a change, never the
        // file AeroCloud wrote.
        let later = now + chrono::Duration::hours(4);
        assert!(reason_with(&filelu, true, now, later).is_some());
        assert_eq!(reason_with(&filelu, true, now, now), None);
        assert!(reason_with(&filelu, true, old, now).is_some());
        // Any other gap is still a change on the server.
        let hour = chrono::Duration::hours(1);
        assert!(reason(&filelu, old + hour, now).is_some());
        assert!(reason(&filelu, old, now + hour).is_some());
        // Only FileLu times moved, and only a remote destination holds them.
        let sftp = config_for("sftp", CompareDirection::LocalToRemote);
        assert!(reason(&sftp, old, now).is_some());
        assert_eq!(reason(&sftp, now, now), None);
        let download = config_for("filelu", CompareDirection::RemoteToLocal);
        assert!(reason(&download, old, now).is_some());
    }

    /// The first saved cycle rewrites an unmarked FileLu receipt of its own
    /// scope with the real time and marks it; every other receipt is left as it
    /// was.
    #[test]
    fn the_first_saved_cycle_rewrites_a_pre_utc_fix_filelu_receipt_with_the_real_time() {
        let old = crate::parse_remote_datetime("2026-04-17 16:29:19").unwrap();
        let now = crate::parse_remote_datetime("2026-04-17T20:29:19Z").unwrap();
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let config_for = |protocol: &str| CloudConfig {
            local_folder: root.path().into(),
            update_only: true,
            preserve_remote_deletes: false,
            sync_direction: CompareDirection::LocalToRemote,
            protocol_type: protocol.to_string(),
            ..Default::default()
        };
        let entry = |modified| SyncIndexEntry {
            size: 7,
            modified: Some(modified),
            is_dir: false,
            uploaded_at: None,
        };
        let saved_in = |config: &CloudConfig,
                        foreign_scope: bool,
                        utc_remote_time: bool,
                        receipt_time,
                        listed: FileInfo| {
            let svc = CloudService::new();
            let receipt = CloudTransferReceipt {
                scope: if foreign_scope {
                    "another-connection".into()
                } else {
                    svc.effective_receipt_scope(config).unwrap()
                },
                remote_key: "f.txt".into(),
                destination_side: CompareDirection::LocalToRemote,
                utc_remote_time,
                destination: entry(receipt_time),
            };
            let files: HashMap<String, SyncIndexEntry> = [("f.txt".into(), entry(old))].into();
            let prior = SyncIndex {
                profile_id: None,
                version: SYNC_INDEX_VERSION,
                last_sync: Utc::now(),
                local_path: String::new(),
                remote_path: String::new(),
                files: files.clone(),
                remote_spellings: Default::default(),
                cloud_receipts: [("f.txt".into(), receipt)].into(),
                cloud_remote_metadata: Default::default(),
                unverified_keys: Default::default(),
                pending_recovery_keys: Default::default(),
                pending_recovery_tokens: Default::default(),
                target_identity: None,
                dav_folder: None,
                setup_id: None,
                withheld_keys: Default::default(),
                history_only_keys: Default::default(),
                read_seq: None,
                stored_date: None,
            };
            let row = cmp(
                SyncStatus::Identical,
                Some(fi(7, 1)),
                Some(listed),
                true,
                false,
            );
            let saved = svc.receipts_after(&[row], config, Some(&prior), &files, None);
            let receipt = &saved["f.txt"];
            (receipt.destination.modified, receipt.utc_remote_time)
        };
        let saved_with = |config: &CloudConfig, utc_remote_time: bool, receipt_time, listed| {
            saved_in(config, false, utc_remote_time, receipt_time, listed)
        };
        // A receipt saved before the fix; the time alone.
        let saved_time = |config: &CloudConfig, receipt_time, listed: FileInfo| {
            saved_with(config, false, receipt_time, listed).0
        };
        let filelu = config_for("filelu");
        let listed = fi(7, now.timestamp());
        assert_eq!(
            saved_with(&filelu, false, old, listed.clone()),
            (Some(now), true)
        );
        // Unmigrated stays unmarked, so the next cycle can still migrate it.
        assert_eq!(
            saved_with(&filelu, false, old, fi(8, now.timestamp())),
            (Some(old), false)
        );
        // A marked receipt is never moved through the old reading, even when
        // the listed file is a same-size replacement 4 hours later.
        let later = fi(7, (now + chrono::Duration::hours(4)).timestamp());
        assert_eq!(saved_with(&filelu, true, now, later), (Some(now), true));
        // A receipt of another connection is never touched by this cycle.
        assert_eq!(
            saved_in(&filelu, true, false, old, listed.clone()),
            (Some(old), false)
        );
        // Already right, another gap, another size, another provider: untouched.
        assert_eq!(saved_time(&filelu, now, listed.clone()), Some(now));
        let hour = chrono::Duration::hours(1);
        assert_eq!(
            saved_time(&filelu, old + hour, listed.clone()),
            Some(old + hour)
        );
        assert_eq!(saved_time(&filelu, old, fi(8, now.timestamp())), Some(old));
        assert_eq!(saved_time(&config_for("sftp"), old, listed), Some(old));
    }

    #[test]
    fn receipt_lookup_filters_a_projected_twin_before_using_explicit_baseline_identity() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let config = CloudConfig {
            local_folder: root.path().into(),
            update_only: true,
            sync_direction: CompareDirection::LocalToRemote,
            ..Default::default()
        };
        let svc = CloudService::new();
        let scope = svc.effective_receipt_scope(&config).unwrap();
        let nfc = "café.txt";
        let nfd = "cafe\u{301}.txt";
        let proof = |remote: &str| CloudTransferReceipt {
            scope: scope.clone(),
            remote_key: remote.into(),
            destination_side: CompareDirection::LocalToRemote,
            utc_remote_time: true,
            destination: SyncIndexEntry {
                size: 7,
                modified: fi(7, 1000).modified,
                is_dir: false,
                uploaded_at: None,
            },
        };
        svc.cloud_receipts.lock().unwrap().extend([
            (nfc.into(), proof("other-object")),
            (nfd.into(), proof(nfc)),
        ]);
        let mut row = cmp(SyncStatus::RemoteOnly, None, Some(fi(7, 1000)), true, false);
        row.relative_path = nfc.into();
        row.local_relative_path = Some(nfc.into());
        row.remote_relative_path = Some(nfc.into());
        row.baseline_key = Some(nfd.into());
        assert!(svc.cloud_receipt_for(&config, &row).is_some());
        row.baseline_key = None;
        assert!(svc.cloud_receipt_for(&config, &row).is_none());
        row.baseline_key = Some(nfd.into());
        row.local_info = Some(fi(7, 1000));
        assert!(svc.cloud_receipt_for(&config, &row).is_none());
    }

    #[test]
    fn unverified_one_sided_baseline_cannot_gain_delete_authority_on_reload() {
        let config = CloudConfig {
            update_only: true,
            ..cfg(
                CompareDirection::LocalToRemote,
                false,
                ConflictStrategy::PreferLocal,
            )
        };
        let svc = CloudService::new();
        let mut index = SyncIndex::new("/local".into(), "/remote".into());
        index.files.insert(
            "f.txt".into(),
            SyncIndexEntry {
                size: 5,
                modified: fi(5, 1000).modified,
                is_dir: false,
                uploaded_at: None,
            },
        );
        index.unverified_keys.insert("f.txt".into());
        for _ in 0..3 {
            let row = cmp(
                SyncStatus::RemoteOnly,
                None,
                Some(fi(5, 1000)),
                index.files.contains_key("f.txt") && !index.unverified_keys.contains("f.txt"),
                false,
            );
            let policy = UpdatePolicy {
                allow_orphan_deletes: true,
                ..Default::default()
            };
            assert_eq!(svc.resolve_action(&config, &row, policy), SyncAction::Skip);
            index.files = svc.post_sync_baseline(&[row], &config, Some(&index), policy);
            assert!(!index.files.contains_key("f.txt"));
            index.unverified_keys.clear();
            index = serde_json::from_str(&serde_json::to_string(&index).unwrap()).unwrap();
        }
    }

    /// A key fenced by an interrupted run sits in both `unverified_keys` and
    /// `pending_recovery_keys`. Equal copies on both sides do not restore its
    /// trust: its marker, its fence and its old baseline stay, while a key
    /// that only a migration rewrote is verified beside it.
    #[test]
    fn a_pending_recovery_key_is_not_verified_as_a_migrated_baseline() {
        let old = SyncIndexEntry {
            size: 9,
            modified: fi(9, 900).modified,
            is_dir: false,
            uploaded_at: None,
        };
        let mut index = SyncIndex::new("/local".into(), "/remote".into());
        for key in ["fenced.txt", "migrated.txt"] {
            index.files.insert(key.into(), old.clone());
            index.unverified_keys.insert(key.into());
        }
        index.pending_recovery_keys.insert("fenced.txt".into());
        let files = HashMap::from([
            ("fenced.txt".to_string(), fi(5, 1000)),
            ("migrated.txt".to_string(), fi(5, 1000)),
        ]);
        CloudService::verify_migrated_baseline(
            &mut index,
            &files,
            &files,
            &CompareOptions::default(),
            CompareDirection::LocalToRemote,
        );
        assert!(index.unverified_keys.contains("fenced.txt"));
        assert!(index.pending_recovery_keys.contains("fenced.txt"));
        assert_eq!(
            index.files["fenced.txt"].size, 9,
            "its baseline is untouched"
        );
        assert!(!index.unverified_keys.contains("migrated.txt"));
        assert_eq!(index.files["migrated.txt"].size, 5);
        assert!(index.cloud_receipts.is_empty());
    }

    /// Taking over the index of an earlier setup gives the deletion authority
    /// back only to a file seen equal on both sides. No entry is dropped, so
    /// what changed is still known.
    #[test]
    fn a_setup_takeover_releases_only_files_equal_on_both_sides() {
        let entry = |size| SyncIndexEntry {
            size,
            modified: fi(size, 1000).modified,
            is_dir: false,
            uploaded_at: None,
        };
        let mut index = SyncIndex::new("/local".into(), "/remote".into());
        let held = ["differs", "fenced", "here", "nowhere", "there", "unread"];
        for key in held.into_iter().chain(["equal"]) {
            index.files.insert(key.into(), entry(5));
        }
        index.unverified_keys.insert("fenced".into());
        index.setup_id = Some("one".into());
        let mut index = crate::sync::bind_index_to_setup(Some(index), Some("two")).unwrap();
        let side = |names: &[&str], differs: u64| -> HashMap<String, FileInfo> {
            names
                .iter()
                .map(|name| (name.to_string(), fi(5, 1000)))
                .chain([("differs".to_string(), fi(differs, 9000))])
                .collect()
        };
        let locals = side(&["equal", "fenced", "here", "unread"], 6);
        let remotes = side(&["equal", "fenced", "there", "unread"], 7);
        let config = CloudConfig {
            setup_id: Some("two".into()),
            ..Default::default()
        };
        let unread = std::collections::HashSet::from(["unread".to_string()]);
        let settle = |index: &mut SyncIndex| {
            CloudService::settle_setup(
                index,
                &config,
                &locals,
                &remotes,
                &unread,
                &CompareOptions::default(),
            )
        };
        assert!(settle(&mut index));
        assert_eq!(index.setup_id.as_deref(), Some("two"));
        assert_eq!(index.files.len(), 7);
        assert_eq!(index.withheld_keys, held.map(String::from).into());
        assert_eq!(index.history_only_keys, index.withheld_keys);
        assert!(!settle(&mut index), "nothing left to publish");
    }

    #[test]
    fn migrated_key_verified_on_both_sides_keeps_history_but_not_cloud_authority() {
        let mut index = SyncIndex::new("/local".into(), "/remote".into());
        index.files.insert(
            "f.txt".into(),
            SyncIndexEntry {
                size: 9,
                modified: fi(9, 900).modified,
                is_dir: false,
                uploaded_at: None,
            },
        );
        index.unverified_keys.insert("f.txt".into());
        let files = HashMap::from([("f.txt".into(), fi(5, 1000))]);
        CloudService::verify_migrated_baseline(
            &mut index,
            &files,
            &files,
            &CompareOptions::default(),
            CompareDirection::LocalToRemote,
        );
        assert!(index.unverified_keys.is_empty());
        assert!(index.cloud_receipts.is_empty());
        assert_eq!(index.files["f.txt"].size, 5);
        let row = cmp(SyncStatus::RemoteOnly, None, Some(fi(5, 1000)), true, false);
        let config = CloudConfig {
            update_only: true,
            ..cfg(
                CompareDirection::LocalToRemote,
                false,
                ConflictStrategy::PreferLocal,
            )
        };
        assert_eq!(
            CloudService::new().resolve_action(
                &config,
                &row,
                UpdatePolicy {
                    allow_orphan_deletes: true,
                    ..Default::default()
                }
            ),
            SyncAction::Skip
        );
    }

    #[test]
    fn mapped_remote_survivor_is_not_forgotten_as_gone_on_both() {
        let root = tempfile::tempdir().unwrap();
        let config = CloudConfig {
            local_folder: root.path().into(),
            ..Default::default()
        };
        let mut index = SyncIndex::new(root.path().display().to_string(), "/remote".into());
        index.files.insert(
            "local-name".into(),
            SyncIndexEntry {
                size: 5,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        index
            .remote_spellings
            .insert("local-name".into(), "remote-name".into());
        let remote = HashMap::from([("remote-name".into(), fi(5, 1000))]);
        assert!(CloudService::gone_on_both(
            &config,
            &root.path().display().to_string(),
            &HashMap::new(),
            &remote,
            Some(&index),
            &crate::sync_core::ScanBoundaries::default(),
        )
        .unwrap()
        .is_empty());
    }

    /// CodeRabbit review 6432505740 on #1666: a baseline key spelled one way
    /// here (`cafe\u{301}`, decomposed) and recorded the other way on the
    /// remote (`café`) sits under a remote stage folder named in the remote
    /// spelling. The cleanup asked the remote boundaries in the local
    /// spelling, missed it, and a clean save dropped the entry. It now asks
    /// them in the remote spelling the baseline recorded; without that
    /// record the key is read in its own spelling, and is forgotten.
    #[test]
    fn a_remote_stage_bounds_a_baseline_key_spelled_differently_on_the_remote() {
        let root = tempfile::tempdir().unwrap();
        let config = CloudConfig {
            local_folder: root.path().into(),
            ..Default::default()
        };
        let key = "cafe\u{301}/.aeroftp-fallback-dl-x/photo.jpg";
        let mut boundaries = crate::sync_core::ScanBoundaries::default();
        boundaries.unseen(
            "caf\u{e9}/.aeroftp-fallback-dl-x",
            "download_stage",
            Some(true),
        );
        for recorded in [true, false] {
            let mut index = SyncIndex::new(root.path().display().to_string(), "/remote".into());
            index.files.insert(
                key.into(),
                SyncIndexEntry {
                    size: 5,
                    modified: None,
                    is_dir: false,
                    uploaded_at: None,
                },
            );
            if recorded {
                index.remote_spellings.insert(
                    key.into(),
                    "caf\u{e9}/.aeroftp-fallback-dl-x/photo.jpg".into(),
                );
            }
            let gone = CloudService::gone_on_both(
                &config,
                &root.path().display().to_string(),
                &HashMap::new(),
                &HashMap::new(),
                Some(&index),
                &boundaries,
            )
            .unwrap();
            if recorded {
                assert!(
                    gone.is_empty(),
                    "the remote stage keeps the entry: {gone:?}"
                );
            } else {
                assert_eq!(gone, vec![key.to_string()], "the control");
            }
        }
    }

    #[test]
    fn one_way_update_keeps_newer_destinations_and_deletes_only_baselined_orphans() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let svc = CloudService::new();
        for direction in [
            CompareDirection::LocalToRemote,
            CompareDirection::RemoteToLocal,
        ] {
            for strategy in [
                ConflictStrategy::PreferLocal,
                ConflictStrategy::PreferRemote,
                ConflictStrategy::KeepBoth,
            ] {
                svc.cloud_receipts.lock().unwrap().clear();
                let config = CloudConfig {
                    local_folder: root.path().into(),
                    update_only: true,
                    ..cfg(direction, false, strategy)
                };
                let upload = direction == CompareDirection::LocalToRemote;
                // Even a conflict from a prior baseline cannot turn a
                // one-way Update into a write back to its source.
                let row = cmp(
                    SyncStatus::Conflict,
                    Some(fi(3, if upload { 1000 } else { 2000 })),
                    Some(fi(9, if upload { 2000 } else { 1000 })),
                    true,
                    false,
                );
                assert_eq!(
                    svc.resolve_action(&config, &row, UpdatePolicy::default()),
                    SyncAction::Skip
                );
                let mut orphan = cmp(
                    if upload {
                        SyncStatus::RemoteOnly
                    } else {
                        SyncStatus::LocalOnly
                    },
                    (!upload).then(|| fi(7, 1000)),
                    upload.then(|| fi(7, 1000)),
                    false,
                    false,
                );
                let delete = if upload {
                    SyncAction::DeleteRemote
                } else {
                    SyncAction::DeleteLocal
                };
                let allowed = UpdatePolicy {
                    allow_orphan_deletes: true,
                    ..Default::default()
                };
                assert_eq!(
                    svc.resolve_action(&config, &orphan, allowed),
                    SyncAction::Skip
                );
                assert!(UpdatePolicy::untracked_destination(&config, &orphan));
                orphan.previously_synced = true;
                let destination = if upload {
                    orphan.remote_info.as_ref()
                } else {
                    orphan.local_info.as_ref()
                }
                .unwrap();
                svc.cloud_receipts.lock().unwrap().insert(
                    orphan.relative_path.clone(),
                    CloudTransferReceipt {
                        scope: CloudService::receipt_scope(&config),
                        remote_key: orphan.relative_path.clone(),
                        destination_side: direction,
                        utc_remote_time: true,
                        destination: SyncIndexEntry {
                            size: destination.size,
                            modified: destination.modified,
                            is_dir: false,
                            uploaded_at: None,
                        },
                    },
                );
                assert_eq!(
                    svc.resolve_action(
                        &config,
                        &orphan,
                        UpdatePolicy {
                            allow_orphan_deletes: true,
                            ..Default::default()
                        }
                    ),
                    delete
                );
                let safe = UpdatePolicy::default();
                assert_eq!(svc.resolve_action(&config, &orphan, safe), SyncAction::Skip);
                let additive = CloudConfig {
                    preserve_remote_deletes: true,
                    ..config
                };
                assert_eq!(
                    svc.resolve_action(&additive, &orphan, UpdatePolicy::default()),
                    SyncAction::Skip
                );
            }
        }
    }

    #[test]
    fn one_way_update_does_not_guess_dates_or_apply_bidirectional_policy() {
        let svc = CloudService::new();
        let config = CloudConfig {
            update_only: true,
            ..cfg(
                CompareDirection::LocalToRemote,
                false,
                ConflictStrategy::PreferRemote,
            )
        };
        let row = cmp(
            SyncStatus::Conflict,
            Some(fi(3, 1000)),
            Some(fi(9, 1001)),
            true,
            false,
        );
        assert_eq!(
            svc.resolve_action(&config, &row, UpdatePolicy::default()),
            SyncAction::Upload
        );
        let no_dates = UpdatePolicy {
            window: crate::sync_core::mtime::ModifyWindow::LEGACY_FTP,
            ..Default::default()
        };
        assert_eq!(
            svc.resolve_action(&config, &row, no_dates),
            SyncAction::AskUser
        );
        let bidirectional = CloudConfig {
            sync_direction: CompareDirection::Bidirectional,
            ..config
        };
        assert_eq!(
            svc.resolve_action(&bidirectional, &row, UpdatePolicy::default()),
            SyncAction::Download
        );
    }

    // ---- baseline_entry_for: record the source-of-truth side ----

    // Download must record the REMOTE side (the content that landed locally),
    // not the pre-download local side, else next cycle both sides differ from
    // the baseline and the file surfaces as a spurious Conflict.
    #[test]
    fn download_records_remote_side_not_stale_local() {
        let local = fi(10, 1000);
        let remote = fi(20, 2000);
        let entry = CloudService::baseline_entry_for(
            &SyncAction::Download,
            CompareDirection::Bidirectional,
            Some(&local),
            Some(&remote),
            false,
        )
        .expect("download should record a baseline");
        assert_eq!(entry.size, 20);
        assert_eq!(
            entry.modified,
            Some(DateTime::<Utc>::from_timestamp(2000, 0).unwrap())
        );
    }

    #[test]
    fn upload_records_local_side() {
        let local = fi(30, 3000);
        let remote = fi(10, 1000);
        let entry = CloudService::baseline_entry_for(
            &SyncAction::Upload,
            CompareDirection::Bidirectional,
            Some(&local),
            Some(&remote),
            false,
        )
        .expect("upload should record a baseline");
        assert_eq!(entry.size, 30);
    }

    // Receive-only Skip (a tolerated local edit) must follow the REMOTE
    // authoritative side, so the local edit stays tolerated next cycle instead
    // of being reverted by baseline bookkeeping.
    #[test]
    fn skip_receive_only_records_remote_authoritative_side() {
        let local = fi(30, 3000);
        let remote = fi(10, 1000);
        let entry = CloudService::baseline_entry_for(
            &SyncAction::Skip,
            CompareDirection::RemoteToLocal,
            Some(&local),
            Some(&remote),
            false,
        )
        .unwrap();
        assert_eq!(
            entry.size, 10,
            "receive-only baseline follows the remote side"
        );
    }

    #[test]
    fn skip_send_only_records_local_authoritative_side() {
        let local = fi(30, 3000);
        let remote = fi(99, 9000);
        let entry = CloudService::baseline_entry_for(
            &SyncAction::Skip,
            CompareDirection::LocalToRemote,
            Some(&local),
            Some(&remote),
            false,
        )
        .unwrap();
        assert_eq!(entry.size, 30, "send-only baseline follows the local side");
    }

    #[test]
    fn askuser_and_deletes_do_not_advance_baseline() {
        let local = fi(1, 1);
        let remote = fi(2, 2);
        for action in [
            SyncAction::AskUser,
            SyncAction::DeleteLocal,
            SyncAction::DeleteRemote,
        ] {
            assert!(
                CloudService::baseline_entry_for(
                    &action,
                    CompareDirection::Bidirectional,
                    Some(&local),
                    Some(&remote),
                    false
                )
                .is_none(),
                "action {:?} must not advance baseline",
                action
            );
        }
    }

    /// A one-way mirror must not baseline a file it chose to leave alone:
    /// otherwise the file spared on the first cycle reads as previously synced
    /// on the second and is deleted. Both directions, since the send-only case
    /// deletes on the server, where nothing archives it.
    #[test]
    fn a_skipped_one_sided_file_gets_no_baseline() {
        let file = fi(7, 700);
        for (direction, local, remote) in [
            (CompareDirection::RemoteToLocal, Some(&file), None),
            (CompareDirection::LocalToRemote, None, Some(&file)),
        ] {
            assert!(
                CloudService::baseline_entry_for(
                    &SyncAction::Skip,
                    direction,
                    local,
                    remote,
                    false
                )
                .is_none(),
                "{direction:?}: a never-synced one-sided file must not enter the baseline"
            );
        }
    }

    /// The consequence, one level up: a one-sided Skip adds nothing, but it must
    /// not remove what is there either. A file synced earlier and now left on
    /// one side under preserve keeps its entry, so turning preserve off later
    /// still propagates its delete; only a delete removes an entry.
    #[test]
    fn a_one_sided_skip_neither_adds_nor_removes_a_baseline() {
        let svc = CloudService::new();
        let entry = |size| SyncIndexEntry {
            size,
            modified: None,
            is_dir: false,
            uploaded_at: None,
        };
        let mut prior = SyncIndex::new("/l".to_string(), "/r".to_string());
        prior.files.insert("synced.txt".to_string(), entry(1));
        prior.files.insert("gone.txt".to_string(), entry(2));
        let mut synced = cmp(SyncStatus::RemoteOnly, None, Some(fi(1, 1)), true, false);
        synced.relative_path = "synced.txt".to_string();
        let mut never = cmp(SyncStatus::RemoteOnly, None, Some(fi(3, 3)), false, false);
        never.relative_path = "never.txt".to_string();
        let mut gone = cmp(SyncStatus::LocalOnly, Some(fi(2, 2)), None, true, false);
        gone.relative_path = "gone.txt".to_string();

        // Send-only with preserve: both remote-only files are Skipped.
        let preserve = cfg(
            CompareDirection::LocalToRemote,
            true,
            ConflictStrategy::AskUser,
        );
        let files = svc.post_sync_baseline(
            &[synced.clone(), never.clone()],
            &preserve,
            Some(&prior),
            UpdatePolicy::default(),
        );
        assert!(
            files.contains_key("synced.txt"),
            "a Skip must not drop a synced file's entry"
        );
        assert!(
            !files.contains_key("never.txt"),
            "a Skip must not baseline a never-synced file"
        );

        // Bidirectional: the local-only previously synced file is a delete.
        let bidi = cfg(
            CompareDirection::Bidirectional,
            false,
            ConflictStrategy::AskUser,
        );
        let files = svc.post_sync_baseline(&[gone], &bidi, Some(&prior), UpdatePolicy::default());
        assert!(
            !files.contains_key("gone.txt"),
            "a delete removes the entry"
        );
        assert!(
            files.contains_key("synced.txt"),
            "untouched entries carry forward"
        );
    }

    /// A file paired with a directory is skipped with both sides present.
    /// Recording that skip makes the local file look previously synced once
    /// the remote directory disappears, and the next cycle deletes it.
    #[test]
    fn a_blocked_name_match_does_not_become_a_synced_baseline() {
        fn named(name: &str, size: u64, is_dir: bool) -> FileInfo {
            let mut info = if is_dir {
                dir_info()
            } else {
                fi(size, 1_700_000_000)
            };
            info.name = name.to_string();
            info.path = name.to_string();
            info
        }
        let svc = CloudService::new();
        let config = cfg(
            CompareDirection::Bidirectional,
            false,
            ConflictStrategy::AskUser,
        );
        let mut local = HashMap::new();
        local.insert("notes".to_string(), named("notes", 8, false));
        let mut remote = HashMap::new();
        remote.insert("notes".to_string(), named("notes", 4096, true));
        remote.insert("other.txt".to_string(), named("other.txt", 1, false));
        let report =
            crate::sync::classify_with_summary(local, remote, &CompareOptions::default(), None);
        let collision = report
            .differences
            .iter()
            .find(|c| c.relative_path == "notes")
            .expect("the file/directory pair is reported");
        assert!(collision.name_match_blocked);
        assert!(collision.local_info.is_some() && collision.remote_info.is_some());

        let mut prior = SyncIndex::new("/l".to_string(), "/r".to_string());
        prior.files.insert(
            "notes".to_string(),
            SyncIndexEntry {
                size: 1,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        prior.files.insert(
            "keep.txt".to_string(),
            SyncIndexEntry {
                size: 4,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        let kept = svc.post_sync_baseline(
            &report.differences,
            &config,
            Some(&prior),
            UpdatePolicy::default(),
        );
        assert_eq!(
            kept.get("notes").map(|e| (e.size, e.is_dir)),
            Some((1, false)),
            "a blocked match must not replace the prior entry"
        );
        assert_eq!(kept.get("keep.txt").map(|e| e.size), Some(4));

        let cycle1 =
            svc.post_sync_baseline(&report.differences, &config, None, UpdatePolicy::default());
        assert!(
            !cycle1.contains_key("notes"),
            "a blocked match must not enter the baseline"
        );
        let mut index = SyncIndex::new("/l".to_string(), "/r".to_string());
        index.files = cycle1;

        // The remote directory is gone. Another remote file remains, so the
        // local file is a one-sided survivor, not an empty remote.
        let mut local2 = HashMap::new();
        local2.insert("notes".to_string(), named("notes", 8, false));
        let mut remote2 = HashMap::new();
        remote2.insert("other.txt".to_string(), named("other.txt", 1, false));
        let report2 = crate::sync::classify_with_summary(
            local2,
            remote2,
            &CompareOptions::default(),
            Some(&index),
        );
        let survivor = report2
            .differences
            .iter()
            .find(|c| c.relative_path == "notes")
            .expect("the local file is still compared");
        assert!(!survivor.previously_synced);
        assert_eq!(
            decide_sync_action(
                &survivor.status,
                &config.sync_direction,
                survivor.previously_synced,
                config.preserve_remote_deletes,
            ),
            SyncAction::Upload
        );
    }

    #[test]
    fn a_new_download_reusing_a_deleted_local_name_keeps_its_baseline() {
        let svc = CloudService::new();
        let config = cfg(
            CompareDirection::Bidirectional,
            false,
            ConflictStrategy::AskUser,
        );
        let local = "cafe\u{301}.txt";
        let remote = "café.txt";
        let mut prior = SyncIndex::new("/l".into(), "/r".into());
        prior.files.insert(
            local.into(),
            SyncIndexEntry {
                size: 8,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        prior.remote_spellings.insert(local.into(), remote.into());
        let mut delete = cmp(
            SyncStatus::RemoteOnly,
            None,
            Some(fi(8, 1_700_000_000)),
            true,
            false,
        );
        delete.relative_path = remote.into();
        delete.baseline_key = Some(local.into());
        let mut download = cmp(
            SyncStatus::RemoteOnly,
            None,
            Some(fi(19, 1_700_000_000)),
            false,
            false,
        );
        download.relative_path = local.into();
        for rows in [
            vec![delete.clone(), download.clone()],
            vec![download.clone(), delete.clone()],
        ] {
            let files =
                svc.post_sync_baseline(&rows, &config, Some(&prior), UpdatePolicy::default());
            assert_eq!(files[local].size, 19);
            assert_eq!(files.len(), 1);
        }
    }

    #[test]
    fn shark_review_exact_unicode_twins_keep_both_baselines() {
        let svc = CloudService::new();
        let config = cfg(
            CompareDirection::Bidirectional,
            false,
            ConflictStrategy::AskUser,
        );
        let remote = HashMap::from([
            ("café.txt".to_string(), fi(8, 1_700_000_000)),
            ("cafe\u{301}.txt".to_string(), fi(19, 1_700_000_000)),
        ]);
        let mut prior = SyncIndex::new("/l".into(), "/r".into());
        prior.files = remote
            .iter()
            .map(|(key, info)| {
                (
                    key.clone(),
                    SyncIndexEntry {
                        size: info.size,
                        modified: info.modified,
                        is_dir: false,
                        uploaded_at: None,
                    },
                )
            })
            .collect();
        let mut local = remote.clone();
        local.insert("café.txt".into(), fi(9, 1_700_000_100));
        let report = crate::sync::classify_with_summary(
            local,
            remote,
            &CompareOptions::default(),
            Some(&prior),
        );
        assert_eq!(report.summary.identical_count, 1);
        let mut rows = report.differences;
        rows.extend(report.mirrored);
        let baseline =
            svc.post_sync_baseline(&rows, &config, Some(&prior), UpdatePolicy::default());
        assert_eq!(
            baseline.len(),
            2,
            "independent exact pairs must not collapse: {:?}",
            baseline.keys()
        );
    }

    /// The legacy remote spelling is what proved the file was synced. The
    /// delete row is keyed by the local spelling. Forgetting only that key
    /// leaves the remote one, so a file created again under the same
    /// canonical name is deleted instead of uploaded.
    #[test]
    fn a_delete_forgets_the_legacy_spelling_that_authorized_it() {
        fn named(name: &str, size: u64) -> FileInfo {
            let mut info = fi(size, 1_700_000_000);
            info.name = name.to_string();
            info.path = name.to_string();
            info
        }
        let svc = CloudService::new();
        let config = cfg(
            CompareDirection::Bidirectional,
            false,
            ConflictStrategy::AskUser,
        );
        let local_name = "cafe\u{301}.txt";
        let mut local = HashMap::new();
        local.insert(local_name.to_string(), named(local_name, 8));
        let mut remote = HashMap::new();
        remote.insert("other.txt".to_string(), named("other.txt", 1));
        let mut prior = SyncIndex::new("/l".to_string(), "/r".to_string());
        prior.files.insert(
            "café.txt".to_string(),
            SyncIndexEntry {
                size: 8,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        let report = crate::sync::classify_with_summary(
            local,
            remote,
            &CompareOptions::default(),
            Some(&prior),
        );
        let row = report
            .differences
            .iter()
            .find(|c| c.relative_path == local_name)
            .expect("the local spelling is compared");
        assert!(row.previously_synced);
        assert_eq!(
            decide_sync_action(
                &row.status,
                &config.sync_direction,
                row.previously_synced,
                config.preserve_remote_deletes,
            ),
            SyncAction::DeleteLocal
        );

        let files = svc.post_sync_baseline(
            &report.differences,
            &config,
            Some(&prior),
            UpdatePolicy::default(),
        );
        assert!(
            !files.contains_key("café.txt") && !files.contains_key(local_name),
            "both spellings of the deleted file leave the baseline: {:?}",
            files.keys().collect::<Vec<_>>()
        );
        assert!(files.contains_key("other.txt"));

        let mut index = SyncIndex::new("/l".to_string(), "/r".to_string());
        index.files = files;
        let mut recreated = HashMap::new();
        recreated.insert(local_name.to_string(), named(local_name, 9));
        let mut remote2 = HashMap::new();
        remote2.insert("other.txt".to_string(), named("other.txt", 1));
        let again = crate::sync::classify_with_summary(
            recreated,
            remote2,
            &CompareOptions::default(),
            Some(&index),
        );
        let survivor = again
            .differences
            .iter()
            .find(|c| c.relative_path == local_name)
            .expect("the recreated file is compared");
        assert!(!survivor.previously_synced);
        assert_eq!(
            decide_sync_action(
                &survivor.status,
                &config.sync_direction,
                survivor.previously_synced,
                config.preserve_remote_deletes,
            ),
            SyncAction::Upload
        );
    }

    /// An identical file is not a difference row. Its two spellings still have
    /// to reach the baseline, or the watcher later stats the local name and
    /// uploads a second object.
    #[test]
    fn an_identical_pair_with_two_spellings_is_remembered() {
        fn named(name: &str, size: u64) -> FileInfo {
            let mut info = fi(size, 1_700_000_000);
            info.name = name.to_string();
            info.path = name.to_string();
            info
        }
        let local_name = "cafe\u{301}.txt";
        let remote_name = "café.txt";
        let mut local = HashMap::new();
        local.insert(local_name.to_string(), named(local_name, 8));
        local.insert("plain.txt".to_string(), named("plain.txt", 4));
        let mut remote = HashMap::new();
        remote.insert(remote_name.to_string(), named(remote_name, 8));
        remote.insert("plain.txt".to_string(), named("plain.txt", 4));
        let report =
            crate::sync::classify_with_summary(local, remote, &CompareOptions::default(), None);
        assert!(
            report
                .differences
                .iter()
                .all(|row| row.relative_path != local_name),
            "an identical file is not a difference row"
        );
        assert_eq!(report.mirrored.len(), 1);
        let row = &report.mirrored[0];
        assert_eq!(row.relative_path, local_name);
        assert_eq!(row.remote_relative_path.as_deref(), Some(remote_name));

        let svc = CloudService::new();
        let config = cfg(
            CompareDirection::Bidirectional,
            false,
            ConflictStrategy::AskUser,
        );
        let files =
            svc.post_sync_baseline(&report.mirrored, &config, None, UpdatePolicy::default());
        assert!(files.contains_key(local_name));
        assert!(!files.contains_key(remote_name));
        let spellings = crate::sync::spellings_after_baseline(&report.mirrored, None, &files);
        assert_eq!(
            spellings.get(local_name).map(String::as_str),
            Some(remote_name)
        );
    }

    /// Send-only, preserving remote files: the local copy is gone and the
    /// remote-only row is a skip, keyed by the remote spelling. The local key
    /// stays in the baseline. Its remote spelling has to stay with it, or the
    /// next recreate stats the local name and uploads a second object.
    #[test]
    fn a_skipped_remote_row_keeps_the_local_keys_remote_spelling() {
        let local_name = "cafe\u{301}.txt";
        let remote_name = "café.txt";
        let svc = CloudService::new();
        let config = cfg(
            CompareDirection::LocalToRemote,
            true,
            ConflictStrategy::AskUser,
        );
        let mut prior = SyncIndex::new("/l".to_string(), "/r".to_string());
        prior.files.insert(
            local_name.to_string(),
            SyncIndexEntry {
                size: 8,
                modified: Some(DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap()),
                is_dir: false,
                uploaded_at: None,
            },
        );
        prior
            .remote_spellings
            .insert(local_name.to_string(), remote_name.to_string());

        let mut row = cmp(
            SyncStatus::RemoteOnly,
            None,
            Some(fi(8, 1_700_000_000)),
            true,
            false,
        );
        row.relative_path = remote_name.to_string();
        row.remote_relative_path = Some(remote_name.to_string());
        row.baseline_key = Some(local_name.to_string());
        assert_eq!(
            svc.resolve_action(&config, &row, UpdatePolicy::default()),
            SyncAction::Skip
        );

        let files = svc.post_sync_baseline(
            std::slice::from_ref(&row),
            &config,
            Some(&prior),
            UpdatePolicy::default(),
        );
        assert!(files.contains_key(local_name));
        assert!(!files.contains_key(remote_name));
        let spellings = crate::sync::spellings_after_baseline(
            std::slice::from_ref(&row),
            Some(&prior.remote_spellings),
            &files,
        );
        assert_eq!(
            spellings.get(local_name).map(String::as_str),
            Some(remote_name)
        );

        // A mirror delete of that same row still drops the mapping, because
        // the local key itself leaves the baseline.
        let mirror = cfg(
            CompareDirection::LocalToRemote,
            false,
            ConflictStrategy::AskUser,
        );
        assert_eq!(
            svc.resolve_action(&mirror, &row, UpdatePolicy::default()),
            SyncAction::DeleteRemote
        );
        let gone = svc.post_sync_baseline(
            std::slice::from_ref(&row),
            &mirror,
            Some(&prior),
            UpdatePolicy::default(),
        );
        assert!(!gone.contains_key(local_name));
        let dropped = crate::sync::spellings_after_baseline(
            std::slice::from_ref(&row),
            Some(&prior.remote_spellings),
            &gone,
        );
        assert!(dropped.is_empty(), "{dropped:?}");
    }

    /// Major 1 (re-review of #949): a download recorded the REMOTE side's time
    /// as the baseline, and a backend listing no comparable time (FTP with
    /// `LIST` dates) gives none. The local side, compared against the baseline
    /// with the local clock, then had no time to compare and went by size
    /// alone: a same-size local edit of every file that came from the server
    /// went unseen, and the next remote change overwrote it. With no remote
    /// time the baseline takes the downloaded file's own.
    #[test]
    fn a_download_without_a_remote_time_records_the_local_file_time() {
        let root = tempfile::tempdir().expect("local root");
        let file = root.path().join("f.txt");
        std::fs::write(&file, b"payload").unwrap();
        let landed = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(landed)
            .unwrap();
        let mut remote = fi(7, 0);
        remote.modified = None;
        let downloaded = cmp(
            SyncStatus::RemoteNewer,
            Some(fi(3, 1)),
            Some(remote),
            true,
            false,
        );
        let mut config = cfg(
            CompareDirection::Bidirectional,
            false,
            ConflictStrategy::AskUser,
        );
        config.local_folder = root.path().to_path_buf();
        let svc = CloudService::new();
        // The download ends; a same-size edit lands later in the cycle.
        svc.note_landed(&config, "f.txt");
        stamp(&file, 1_750_000_000);
        let files = svc.post_sync_baseline(&[downloaded], &config, None, UpdatePolicy::default());
        let entry = files.get("f.txt").expect("the download is recorded");
        assert_eq!(entry.size, 7);
        assert_eq!(
            entry.modified,
            DateTime::<Utc>::from_timestamp(1_700_000_000, 0),
            "the time the download left, of the local clock, not the later edit's"
        );
    }

    /// m4 (third review of #949): after an upload the provider path stamps
    /// the local file with the server's time, and the baseline kept the time
    /// the file had before: the next cycle saw both sides differ from it and
    /// raised a conflict every cycle (AskUser asking again, KeepBoth making
    /// copies, PreferLocal uploading again). The baseline takes the local
    /// file's time as the upload left it, not as it is when the cycle ends
    /// (CodeRabbit on #949: a same-size edit made in between would be
    /// recorded as synced).
    #[test]
    fn an_upload_records_the_local_time_after_the_stamp() {
        let root = tempfile::tempdir().expect("local root");
        let file = root.path().join("f.txt");
        std::fs::write(&file, b"payload").unwrap();
        let stamped = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(stamped)
            .unwrap();
        let uploaded = cmp(
            SyncStatus::LocalNewer,
            Some(fi(7, 1_700_000_000)),
            Some(fi(3, 1)),
            true,
            false,
        );
        let mut config = cfg(
            CompareDirection::Bidirectional,
            false,
            ConflictStrategy::AskUser,
        );
        config.local_folder = root.path().to_path_buf();
        let svc = CloudService::new();
        let before = Utc::now();
        svc.note_upload_ended("f.txt", Utc::now());
        let after = Utc::now();
        svc.note_landed(&config, "f.txt");
        stamp(&file, 1_850_000_000);
        std::thread::sleep(std::time::Duration::from_millis(5));
        let files = svc.post_sync_baseline(&[uploaded], &config, None, UpdatePolicy::default());
        let entry = files.get("f.txt").expect("the upload is recorded");
        assert_eq!(entry.size, 7);
        let ended = entry.uploaded_at.expect("an upload is dated");
        assert!(
            before <= ended && ended <= after,
            "dated when the upload ended, not when the index is written"
        );
        assert_eq!(
            entry.modified,
            DateTime::<Utc>::from_timestamp(1_800_000_000, 0),
            "the time after the stamp, not the scan's nor the later edit's"
        );
    }

    fn stamp(file: &std::path::Path, secs: u64) {
        std::fs::File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
            .unwrap();
    }

    /// What the stamping provider's `stat` gives as the file's time.
    #[derive(Default, Clone, Copy, Debug)]
    enum StatTime {
        /// One server time for every file: a server that stamps its own.
        #[default]
        Fixed,
        /// The local file's time as it is when the remote is read: SFTP, and
        /// FTP with MFMT, stamp the remote from the local file.
        LocalFile,
        /// That time plus one second: a server's own time in step with the
        /// local clock, inside the 2 s window.
        LocalFilePlusOne,
    }

    /// Accepts every upload, records what it sent, and reports the file with
    /// the time `stat_time` says: the provider path stamps that time on the
    /// local file after an upload.
    #[derive(Default)]
    struct StampingProvider {
        /// Saves the local file again (same size, a new time) during this
        /// many uploads, the first ones.
        edits_during_upload: usize,
        /// Those saves put the file's old time back: only its change time
        /// moves.
        edits_keep_time: bool,
        /// Saves this local file again, same size, while the remote is read
        /// after the first upload.
        edit_during_stat: Option<std::path::PathBuf>,
        stat_time: StatTime,
        /// The size `stat` reports instead of the size sent: another client
        /// wrote the file right after the upload, or an overlay that reports
        /// the size on the wire.
        stat_size: Option<u64>,
        /// Reports sizes that are not the plain size (an overlay).
        inexact_size: bool,
        /// Refuses the upload of the local file with this name.
        refused: Option<&'static str>,
        /// Reports the size as FTP does when its listing gives none: 0, and
        /// the marker that says so.
        size_unreadable: bool,
        /// What each upload sent, in order.
        sent: Vec<Vec<u8>>,
        /// The local file of the last upload.
        local: Option<std::path::PathBuf>,
    }

    #[async_trait::async_trait]
    impl StorageProvider for StampingProvider {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn provider_type(&self) -> crate::providers::ProviderType {
            crate::providers::ProviderType::Sftp
        }
        fn display_name(&self) -> String {
            "stamping".to_string()
        }
        fn reports_exact_size(&self) -> bool {
            !self.inexact_size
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
            _remote_path: &str,
            _local_path: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("download".to_string()))
        }
        async fn download_to_bytes(
            &mut self,
            _remote_path: &str,
        ) -> Result<Vec<u8>, ProviderError> {
            Err(ProviderError::NotSupported("download_to_bytes".to_string()))
        }
        async fn upload(
            &mut self,
            local_path: &str,
            _remote_path: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            if self.refused.is_some_and(|name| local_path.ends_with(name)) {
                return Err(ProviderError::PermissionDenied(local_path.to_string()));
            }
            self.sent.push(std::fs::read(local_path).unwrap());
            self.local = Some(std::path::PathBuf::from(local_path));
            let n = self.sent.len();
            if n <= self.edits_during_upload {
                let local = std::path::Path::new(local_path);
                if self.edits_keep_time {
                    // Past the clock tick of the file's own last change.
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    let time = std::fs::metadata(local).unwrap().modified().unwrap();
                    std::fs::write(local, format!("EDIT{n:02}!")).unwrap();
                    std::fs::File::options()
                        .write(true)
                        .open(local)
                        .unwrap()
                        .set_modified(time)
                        .unwrap();
                } else {
                    std::fs::write(local, format!("EDIT{n:02}!")).unwrap();
                    stamp(local, 1_750_000_000 + n as u64);
                }
            }
            Ok(())
        }
        async fn mkdir(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn delete(&mut self, _path: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("delete".to_string()))
        }
        async fn rmdir(&mut self, _path: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("rmdir".to_string()))
        }
        async fn rmdir_recursive(&mut self, _path: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("rmdir_recursive".to_string()))
        }
        async fn rename(&mut self, _from: &str, _to: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("rename".to_string()))
        }
        async fn stat(&mut self, path: &str) -> Result<ProviderRemoteEntry, ProviderError> {
            if let Some(local) = self.edit_during_stat.take() {
                std::fs::write(&local, b"EDITED!").unwrap();
                stamp(&local, 1_750_000_000);
            }
            let size = self
                .stat_size
                .or_else(|| self.sent.last().map(|bytes| bytes.len() as u64))
                .unwrap_or(7);
            let local_time = || {
                let local = self.local.as_ref().expect("stat after an upload");
                DateTime::<Utc>::from(std::fs::metadata(local).unwrap().modified().unwrap())
            };
            let time = match self.stat_time {
                StatTime::Fixed => server_time(),
                StatTime::LocalFile => local_time(),
                StatTime::LocalFilePlusOne => local_time() + chrono::Duration::seconds(1),
            };
            let mut entry = ProviderRemoteEntry::file("f.txt".to_string(), path.to_string(), size);
            entry.modified = Some(time.format("%Y-%m-%d %H:%M:%S").to_string());
            if self.size_unreadable {
                entry.size = 0;
                entry.metadata.insert(
                    crate::providers::ftp_listing::SIZE_UNREADABLE.to_string(),
                    "1".to_string(),
                );
            }
            Ok(entry)
        }
        async fn size(&mut self, _path: &str) -> Result<u64, ProviderError> {
            Ok(7)
        }
        async fn exists(&mut self, _path: &str) -> Result<bool, ProviderError> {
            Ok(true)
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("stamping".to_string())
        }
    }

    /// The time `StampingProvider` reports for every file.
    fn server_time() -> DateTime<Utc> {
        chrono::NaiveDateTime::parse_from_str("2027-01-15 08:00:00", "%Y-%m-%d %H:%M:%S")
            .unwrap()
            .and_utc()
    }

    /// Upload `f.txt` (as the scan saw it: its size on disk, 1_700_000_000)
    /// through `provider`, then classify the next cycle: the local file as it
    /// is on disk, the remote as the provider lists it, against the baseline
    /// this cycle wrote.
    async fn upload_then_next_cycle(
        provider: &mut StampingProvider,
        root: &std::path::Path,
    ) -> (HashMap<String, SyncIndexEntry>, SyncStatus) {
        let file = root.join("f.txt");
        let mut local = fi(std::fs::metadata(&file).unwrap().len(), 1_700_000_000);
        local.path = file.to_string_lossy().into_owned();
        let uploaded = cmp(
            SyncStatus::LocalNewer,
            Some(local),
            Some(fi(3, 1)),
            true,
            false,
        );
        let mut config = cfg(
            CompareDirection::Bidirectional,
            false,
            ConflictStrategy::AskUser,
        );
        config.local_folder = root.to_path_buf();
        config.remote_folder = "/remote".to_string();
        let svc = CloudService::new();
        svc.process_comparison_with_provider(provider, &config, &uploaded, UpdatePolicy::default())
            .await
            .expect("the upload succeeds");
        let baseline = svc.post_sync_baseline(&[uploaded], &config, None, UpdatePolicy::default());
        let meta = std::fs::metadata(&file).unwrap();
        let mut now_local = fi(meta.len(), 0);
        now_local.modified = Some(DateTime::<Utc>::from(meta.modified().unwrap()));
        // The remote as the next cycle lists it.
        let listed = provider.stat("/remote/f.txt").await.unwrap();
        let mut remote = fi(listed.size, 0);
        remote.modified = listed
            .modified
            .as_deref()
            .and_then(crate::parse_remote_datetime);
        let index = SyncIndex {
            profile_id: None,
            version: SYNC_INDEX_VERSION,
            last_sync: Utc::now(),
            local_path: root.to_string_lossy().into_owned(),
            remote_path: "/remote".to_string(),
            files: baseline.clone(),
            remote_spellings: Default::default(),
            cloud_receipts: Default::default(),
            cloud_remote_metadata: Default::default(),
            unverified_keys: Default::default(),
            pending_recovery_keys: Default::default(),
            pending_recovery_tokens: Default::default(),
            target_identity: None,
            dav_folder: None,
            setup_id: None,
            withheld_keys: Default::default(),
            history_only_keys: Default::default(),
            read_seq: None,
            stored_date: None,
        };
        let next = build_comparison_results_with_index(
            HashMap::from([("f.txt".to_string(), now_local)]),
            HashMap::from([("f.txt".to_string(), remote)]),
            &CompareOptions {
                compare_size: provider.reports_exact_size(),
                ..CompareOptions::default()
            },
            Some(&index),
        );
        let status = next
            .iter()
            .find(|c| c.relative_path == "f.txt")
            .map(|c| c.status.clone())
            .unwrap_or(SyncStatus::Identical);
        (baseline, status)
    }

    /// Update records uncertainty instead of retrying against its own newer server stamp.
    #[tokio::test]
    async fn update_upload_changed_during_its_own_send_stays_unsettled() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("f.txt");
        std::fs::write(&file, b"payload").unwrap();
        stamp(&file, 1_900_000_000);
        let mut local = fi(7, 1_900_000_000);
        local.path = file.display().to_string();
        let row = cmp(
            SyncStatus::LocalNewer,
            Some(local),
            Some(fi(3, 1)),
            true,
            false,
        );
        let config = CloudConfig {
            update_only: true,
            local_folder: root.path().into(),
            remote_folder: "/remote".into(),
            ..cfg(
                CompareDirection::LocalToRemote,
                false,
                ConflictStrategy::PreferLocal,
            )
        };
        let mut provider = StampingProvider {
            edits_during_upload: 1,
            ..Default::default()
        };
        let svc = CloudService::new();
        let policy = UpdatePolicy {
            root_identity: LocalRootIdentity::read(root.path()),
            ..Default::default()
        };
        assert_eq!(
            svc.process_comparison_with_provider(&mut provider, &config, &row, policy)
                .await
                .unwrap(),
            SyncAction::Upload
        );
        assert_eq!(provider.sent.len(), 1);
        let files = svc.post_sync_baseline(&[row], &config, None, policy);
        assert_eq!(files["f.txt"].modified, Some(UNSETTLED_BASELINE));
        assert_eq!(std::fs::read(&file).unwrap(), b"EDIT01!");
        assert_eq!(svc.take_unsettled(), vec!["f.txt"]);
    }

    /// Run `body` with an isolated AeroFTP data root on every platform (Linux,
    /// macOS, Windows) under `crate::test_env::lock()`, restoring the previous
    /// test data root even on unwind (7AOOuv).
    pub(crate) fn with_isolated_index(body: impl std::future::Future<Output = ()>) {
        struct DataRootGuard(Option<PathBuf>);
        impl Drop for DataRootGuard {
            fn drop(&mut self) {
                let _ = crate::portable::set_test_data_root(self.0.take());
            }
        }
        let _env = crate::test_env::lock();
        let data = tempfile::tempdir().unwrap();
        let _guard = DataRootGuard(crate::portable::set_test_data_root(Some(
            data.path().to_path_buf(),
        )));
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(body);
    }

    struct IndexCleanupGuard(Option<PathBuf>);
    impl Drop for IndexCleanupGuard {
        fn drop(&mut self) {
            if let Some(path) = &self.0 {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// Full review of #1685, Major data integrity: a KeepBoth download that a
    /// process exit interrupts after the local rename must not put the remote
    /// copy at risk on the next cycle. The baseline is dropped and SAVED
    /// BEFORE the rename (pinned at the pre-rename seam, 7AOOux/7AOOuz), a
    /// stale concurrent index snapshot is rejected (7AOOul), and a companion
    /// file keeps the local side non-empty so the empty-side guard cannot mask
    /// the dropped baseline.
    #[test]
    fn a_keepboth_interrupted_after_the_rename_keeps_the_remote_copy() {
        with_isolated_index(async {
            let root = tempfile::tempdir().unwrap();
            let local_str = root.path().to_string_lossy().into_owned();
            let _cleanup = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local_str, "/remote"))),
            );
            let local = root.path().join("f.txt");
            let companion = root.path().join("keep.txt");
            std::fs::write(&local, b"local-v1").unwrap();
            std::fs::write(&companion, b"same-both-sides").unwrap();
            let mut config = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::KeepBoth,
            );
            config.enabled = true;
            config.local_folder = root.path().to_path_buf();
            config.remote_folder = "/remote".to_string();
            let mut provider = MemoryProvider {
                cwd: "/remote".to_string(),
                fail_download_path: Some("/remote/f.txt".to_string()),
                ..Default::default()
            };
            provider.put("/remote/f.txt", b"remote-v1");
            provider.put("/remote/keep.txt", b"same-both-sides");
            // A prior cycle synced f.txt and keep.txt.
            let mut index = SyncIndex::new(local_str, config.remote_folder.clone());
            index.files.insert(
                "f.txt".to_string(),
                SyncIndexEntry {
                    size: 8,
                    modified: Some(Utc::now()),
                    is_dir: false,
                    uploaded_at: None,
                },
            );
            index.files.insert(
                "keep.txt".to_string(),
                SyncIndexEntry {
                    size: 15,
                    modified: Some(Utc::now()),
                    is_dir: false,
                    uploaded_at: None,
                },
            );
            save_sync_index(&index).unwrap();

            // Capture a stale snapshot read BEFORE KeepBoth drops f.txt.
            let stale_snapshot = crate::sync::load_sync_index_for_profile(
                &config.local_folder.to_string_lossy(),
                &config.remote_folder,
                None,
            )
            .unwrap()
            .expect("stale snapshot");

            // Pin persistence AT the pre-rename seam (7AOOuz): before rename
            // runs, the on-disk index must already lack f.txt while local f.txt
            // still exists at its original path.
            let mut svc = CloudService::new();
            let seam_hit = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let seam_hit_clone = seam_hit.clone();
            let seam_cfg = config.clone();
            let seam_local = local.clone();
            svc.before_keepboth_rename = Some(Arc::new(move || {
                assert!(
                    seam_local.exists(),
                    "seam must fire BEFORE std::fs::rename moves f.txt"
                );
                let on_disk = crate::sync::load_sync_index_for_profile(
                    &seam_cfg.local_folder.to_string_lossy(),
                    &seam_cfg.remote_folder,
                    None,
                )
                .unwrap()
                .expect("index on disk before rename");
                assert!(
                    !on_disk.files.contains_key("f.txt"),
                    "f.txt baseline must already be persisted as dropped before rename"
                );
                seam_hit_clone.store(true, std::sync::atomic::Ordering::SeqCst);
            }));

            let row = cmp(
                SyncStatus::Conflict,
                Some(fi(8, 1_900_000_000)),
                Some(fi(9, 1_900_000_001)),
                true,
                false,
            );
            let action = svc
                .process_comparison_with_provider(
                    &mut provider,
                    &config,
                    &row,
                    UpdatePolicy::default(),
                )
                .await;
            assert!(
                action.is_err(),
                "the interrupted download reports the failure"
            );
            assert!(
                seam_hit.load(std::sync::atomic::Ordering::SeqCst),
                "pre-rename seam must have executed"
            );

            // A concurrent run publishing the stale snapshot read before the
            // KeepBoth drop must be rejected (7AOOul).
            let stale_res = save_sync_index(&stale_snapshot);
            assert!(
                stale_res.is_err(),
                "stale snapshot restoring dropped KeepBoth baseline must be rejected"
            );

            // Simulate the kill after the rename: f.txt is empty while keep.txt
            // remains present (so empty-side guard does not trigger). Next
            // cycle must re-download f.txt, never delete remote.
            std::fs::remove_file(&local).unwrap();
            let mut next_provider = MemoryProvider {
                cwd: "/remote".to_string(),
                ..Default::default()
            };
            next_provider.put("/remote/f.txt", b"remote-v1");
            next_provider.put("/remote/keep.txt", b"same-both-sides");
            let svc2 = CloudService::new();
            svc2.init(config.clone()).await;
            let result = svc2
                .perform_full_sync_with_provider(&mut next_provider)
                .await
                .unwrap();
            assert_eq!(result.deleted, 0, "{result:?}");
            assert!(
                next_provider.stored.contains_key("/remote/f.txt"),
                "the remote copy must survive the next cycle"
            );
            assert!(local.exists(), "the remote copy must be re-downloaded");
            assert_eq!(std::fs::read(&local).unwrap(), b"remote-v1");
        });
    }

    /// CodeRabbit #1685 (7AOOux): with a valid readable baseline, an injected
    /// index save failure in `drop_baseline_for` must abort KeepBoth before
    /// renaming `f.txt` so no conflict copy is created.
    #[test]
    fn keepboth_aborts_before_rename_on_index_save_error() {
        with_isolated_index(async {
            let root = tempfile::tempdir().unwrap();
            let local_str = root.path().to_string_lossy().into_owned();
            let local = root.path().join("f.txt");
            std::fs::write(&local, b"local-v1").unwrap();
            let mut config = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::KeepBoth,
            );
            config.enabled = true;
            config.local_folder = root.path().to_path_buf();
            config.remote_folder = "/remote".to_string();
            let mut index = SyncIndex::new(local_str, config.remote_folder.clone());
            index.files.insert(
                "f.txt".to_string(),
                SyncIndexEntry {
                    size: 8,
                    modified: Some(Utc::now()),
                    is_dir: false,
                    uploaded_at: None,
                },
            );
            save_sync_index(&index).unwrap();

            let mut provider = MemoryProvider {
                cwd: "/remote".to_string(),
                ..Default::default()
            };
            provider.put("/remote/f.txt", b"remote-v1");

            let svc = CloudService::new();
            let _fail_save = crate::sync::fail_next_sync_index_save_for_test(
                &index.local_path,
                &index.remote_path,
                "injected KeepBoth index save failure",
            );
            let row = cmp(
                SyncStatus::Conflict,
                Some(fi(8, 1_900_000_000)),
                Some(fi(9, 1_900_000_001)),
                true,
                false,
            );
            let err = svc
                .process_comparison_with_provider(
                    &mut provider,
                    &config,
                    &row,
                    UpdatePolicy::default(),
                )
                .await
                .expect_err("index save error must abort KeepBoth before rename");
            assert!(
                err.contains("injected KeepBoth index save failure"),
                "{err}"
            );
            assert!(local.exists(), "local file must remain untouched");
            assert_eq!(std::fs::read(&local).unwrap(), b"local-v1");
            let entries: Vec<_> = std::fs::read_dir(root.path()).unwrap().collect();
            assert_eq!(
                entries.len(),
                1,
                "no conflict copy may be created on save error"
            );
        });
    }

    /// Greptile #1685 (7AOb2u) & CodeRabbit (7AYfRb): NFC and NFD spellings of
    /// the same filename passed in one batch share one underlying intent token
    /// while preserving positional output length (`tokens.len() == paths.len()`)
    /// so positional bulk IPC callers (`remoteSyncRunner.ts`) never fail.
    #[test]
    fn keepboth_intent_paths_deduplicate_nfc_and_nfd_spellings() {
        with_isolated_index(async {
            let root = tempfile::tempdir().unwrap();
            let local_str = root.path().to_string_lossy().into_owned();
            let nfc = "caf\u{00e9}.txt".to_string();
            let nfd = "cafe\u{0301}.txt".to_string();
            let distinct = "plain.txt".to_string();
            let exact =
                CloudService::dedup_exact_paths(vec![nfc.clone(), nfd.clone(), distinct.clone()]);
            assert_eq!(
                exact.len(),
                3,
                "exact dedup preserves all distinct spellings"
            );
            let mut idx = SyncIndex::new(local_str.clone(), "/remote".to_string());
            let entry = SyncIndexEntry {
                size: 10,
                modified: Some(Utc::now()),
                is_dir: false,
                uploaded_at: None,
            };
            idx.files.insert(nfc, entry.clone());
            idx.files.insert(distinct, entry);
            let tokens = crate::sync::begin_sync_intents(&local_str, "/remote", &exact).unwrap();
            assert_eq!(
                tokens.len(),
                exact.len(),
                "positional IPC requires one token per input path"
            );
            assert_ne!(
                tokens[0], tokens[1],
                "independent NFC and NFD spellings must receive distinct intent tokens so one twin cannot overwrite or retire the other's fence (7AaEWS, 7AaEWZ)"
            );
            assert_ne!(
                tokens[0], tokens[2],
                "distinct filename control must receive its own intent token"
            );
            crate::sync::save_sync_index_with_intents(&idx, &tokens)
                .expect("positional NFC/NFD + distinct intent tokens must save cleanly");
        });
    }

    /// CodeRabbit #1685 (7ALiVC): a read/parse error when loading the sync
    /// index must abort KeepBoth fail-closed before renaming the local file.
    #[test]
    fn keepboth_aborts_before_rename_on_index_load_error() {
        with_isolated_index(async {
            let root = tempfile::tempdir().unwrap();
            let local_str = root.path().to_string_lossy().into_owned();
            let index_path = crate::sync::sync_index_dir()
                .unwrap()
                .join(crate::sync::index_filename(&local_str, "/remote"));
            let _cleanup = IndexCleanupGuard(Some(index_path.clone()));
            std::fs::write(&index_path, b"{not valid json").unwrap();

            let local = root.path().join("f.txt");
            std::fs::write(&local, b"local-v1").unwrap();
            let mut config = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::KeepBoth,
            );
            config.enabled = true;
            config.local_folder = root.path().to_path_buf();
            config.remote_folder = "/remote".to_string();
            let mut provider = MemoryProvider {
                cwd: "/remote".to_string(),
                ..Default::default()
            };
            provider.put("/remote/f.txt", b"remote-v1");

            let svc = CloudService::new();
            let row = cmp(
                SyncStatus::Conflict,
                Some(fi(8, 1_900_000_000)),
                Some(fi(9, 1_900_000_001)),
                true,
                false,
            );
            let err = svc
                .process_comparison_with_provider(
                    &mut provider,
                    &config,
                    &row,
                    UpdatePolicy::default(),
                )
                .await
                .expect_err("corrupt sync index must fail KeepBoth closed");
            assert!(
                err.contains("parse sync index") || err.contains("read sync index"),
                "unexpected error: {err}"
            );
            assert!(local.exists(), "local file must stay at its original path");
            assert_eq!(std::fs::read(&local).unwrap(), b"local-v1");
            let entries: Vec<_> = std::fs::read_dir(root.path()).unwrap().collect();
            assert_eq!(entries.len(), 1, "no conflict copy may be created on error");
        });
    }

    /// CodeRabbit #1685 (7ALiVF): error writeback (`save_unsettled_into`) must
    /// NOT restore a KeepBoth baseline when the download failed and the
    /// original local path stayed absent, yet MUST keep the old baseline when
    /// the local copy was restored to the original path.
    #[test]
    fn keepboth_error_writeback_drops_unrestored_and_keeps_restored_baseline() {
        with_isolated_index(async {
            // Case 1: download fails AND restore fails -> original path absent ->
            // error writeback must keep f.txt removed so next cycle re-downloads.
            let root1 = tempfile::tempdir().unwrap();
            let local_str1 = root1.path().to_string_lossy().into_owned();
            let _cleanup1 = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local_str1, "/remote"))),
            );
            let local1 = root1.path().join("f.txt");
            std::fs::write(&local1, b"local-v2-changed").unwrap();
            let mut config1 = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::KeepBoth,
            );
            config1.enabled = true;
            config1.local_folder = root1.path().to_path_buf();
            config1.remote_folder = "/remote".to_string();
            let prior_time = Utc::now() - chrono::Duration::hours(2);
            let mut idx1 = SyncIndex::new(local_str1, config1.remote_folder.clone());
            idx1.files.insert(
                "f.txt".to_string(),
                SyncIndexEntry {
                    size: 8,
                    modified: Some(prior_time),
                    is_dir: false,
                    uploaded_at: None,
                },
            );
            save_sync_index(&idx1).unwrap();

            let mut provider1 = MemoryProvider {
                cwd: "/remote".to_string(),
                fail_download_path: Some("/remote/f.txt".to_string()),
                remove_local_siblings_on_failed_download: true,
                ..Default::default()
            };
            provider1.put("/remote/f.txt", b"remote-v2-changed");
            let svc1 = CloudService::new();
            svc1.init(config1.clone()).await;
            let res1 = svc1
                .perform_full_sync_with_provider(&mut provider1)
                .await
                .unwrap();
            assert!(
                !res1.errors.is_empty(),
                "KeepBoth failure expected: {res1:?}"
            );
            assert!(!local1.exists(), "original path left absent");
            let reloaded1 = svc1.load_index(&config1).expect("index on disk");
            assert!(
                !reloaded1.files.contains_key("f.txt"),
                "error writeback must not restore dropped baseline for absent local path"
            );

            // Next cycle must re-download remote-v2-changed, never delete it.
            let mut next_provider = MemoryProvider {
                cwd: "/remote".to_string(),
                ..Default::default()
            };
            next_provider.put("/remote/f.txt", b"remote-v2-changed");
            let svc_next = CloudService::new();
            svc_next.init(config1.clone()).await;
            let res_next = svc_next
                .perform_full_sync_with_provider(&mut next_provider)
                .await
                .unwrap();
            assert_eq!(res_next.deleted, 0, "{res_next:?}");
            assert!(next_provider.stored.contains_key("/remote/f.txt"));
            assert_eq!(std::fs::read(&local1).unwrap(), b"remote-v2-changed");

            // Case 2: download fails AND local copy IS restored to original path ->
            // error writeback keeps the old baseline (matches the restored copy).
            let root2 = tempfile::tempdir().unwrap();
            let local_str2 = root2.path().to_string_lossy().into_owned();
            let _cleanup2 = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local_str2, "/remote"))),
            );
            let local2 = root2.path().join("f.txt");
            std::fs::write(&local2, b"local-v2-changed").unwrap();
            let mut config2 = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::KeepBoth,
            );
            config2.enabled = true;
            config2.local_folder = root2.path().to_path_buf();
            config2.remote_folder = "/remote".to_string();
            let mut idx2 = SyncIndex::new(local_str2, config2.remote_folder.clone());
            idx2.files.insert(
                "f.txt".to_string(),
                SyncIndexEntry {
                    size: 8,
                    modified: Some(prior_time),
                    is_dir: false,
                    uploaded_at: None,
                },
            );
            save_sync_index(&idx2).unwrap();

            let mut provider2 = MemoryProvider {
                cwd: "/remote".to_string(),
                fail_download_path: Some("/remote/f.txt".to_string()),
                ..Default::default()
            };
            provider2.put("/remote/f.txt", b"remote-v2-changed");
            let svc2 = CloudService::new();
            svc2.init(config2.clone()).await;
            let res2 = svc2
                .perform_full_sync_with_provider(&mut provider2)
                .await
                .unwrap();
            assert!(
                !res2.errors.is_empty(),
                "KeepBoth failure expected: {res2:?}"
            );
            assert!(local2.exists(), "local copy was restored");
            assert_eq!(std::fs::read(&local2).unwrap(), b"local-v2-changed");
            let reloaded2 = svc2.load_index(&config2).expect("index on disk");
            assert!(
                reloaded2.files.contains_key("f.txt"),
                "error writeback must keep old baseline when local copy was restored"
            );

            // Case 3: KeepBoth transfer LANDS while another row in the same
            // cycle fails -> error writeback must advance f.txt to its new
            // landed baseline (size of remote-v2-changed = 17, not old 8).
            let root3 = tempfile::tempdir().unwrap();
            let local_str3 = root3.path().to_string_lossy().into_owned();
            let _cleanup3 = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local_str3, "/remote"))),
            );
            let local3 = root3.path().join("f.txt");
            std::fs::write(&local3, b"local-v2-changed").unwrap();
            let mut config3 = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::KeepBoth,
            );
            config3.enabled = true;
            config3.local_folder = root3.path().to_path_buf();
            config3.remote_folder = "/remote".to_string();
            let mut idx3 = SyncIndex::new(local_str3, config3.remote_folder.clone());
            idx3.files.insert(
                "f.txt".to_string(),
                SyncIndexEntry {
                    size: 8,
                    modified: Some(prior_time),
                    is_dir: false,
                    uploaded_at: None,
                },
            );
            save_sync_index(&idx3).unwrap();

            let mut provider3 = MemoryProvider {
                cwd: "/remote".to_string(),
                fail_download_path: Some("/remote/other.txt".to_string()),
                ..Default::default()
            };
            provider3.put("/remote/f.txt", b"remote-v2-changed");
            provider3.put("/remote/other.txt", b"fails-to-download");
            let svc3 = CloudService::new();
            svc3.init(config3.clone()).await;
            let res3 = svc3
                .perform_full_sync_with_provider(&mut provider3)
                .await
                .unwrap();
            assert!(
                !res3.errors.is_empty(),
                "sibling download failure expected: {res3:?}"
            );
            assert_eq!(std::fs::read(&local3).unwrap(), b"remote-v2-changed");
            let reloaded3 = svc3.load_index(&config3).expect("index on disk");
            let entry3 = reloaded3
                .files
                .get("f.txt")
                .expect("landed KeepBoth row must keep a baseline on partial error");
            assert_eq!(
                entry3.size, 17,
                "error writeback must advance landed KeepBoth baseline to the downloaded copy"
            );
        });
    }

    /// CodeRabbit #1685 (7AOzFr, error path): when the local root was replaced
    /// during the cycle, the error writeback must not publish KeepBoth tokens
    /// and must drop the restored/landed keys from the outgoing snapshot.
    #[test]
    fn keepboth_writeback_after_root_swap_publishes_no_tokens_and_drops_keys() {
        with_isolated_index(async {
            let entry = SyncIndexEntry {
                size: 8,
                modified: Some(Utc::now()),
                is_dir: false,
                uploaded_at: None,
            };
            for swapped in [false, true] {
                let base = tempfile::tempdir().unwrap();
                let root = base.path().join("active");
                std::fs::create_dir(&root).unwrap();
                std::fs::write(root.join("keep.txt"), b"keep").unwrap();
                let local_str = root.to_string_lossy().into_owned();
                let _cleanup = IndexCleanupGuard(
                    crate::sync::sync_index_dir()
                        .ok()
                        .map(|dir| dir.join(crate::sync::index_filename(&local_str, "/kb-root"))),
                );
                let config = CloudConfig {
                    enabled: true,
                    local_folder: root.clone(),
                    remote_folder: "/kb-root".into(),
                    ..Default::default()
                };
                let captured = LocalRootIdentity::read(&root);
                let mut prior = SyncIndex::new(local_str.clone(), "/kb-root".into());
                prior.files.insert("f.txt".to_string(), entry.clone());

                let svc = CloudService::new();
                svc.keepboth_restored
                    .lock()
                    .unwrap()
                    .insert("f.txt".to_string());
                svc.keepboth_landed
                    .lock()
                    .unwrap()
                    .insert("f.txt".to_string());

                if swapped {
                    std::fs::rename(&root, base.path().join("original")).unwrap();
                    std::fs::create_dir(&root).unwrap();
                }

                let mut errors = Vec::new();
                svc.save_unsettled_into(
                    &local_str,
                    "/kb-root",
                    &[],
                    Some(&prior),
                    stored_date_of(&local_str, "/kb-root"),
                    None,
                    Some((&config, captured)),
                    &mut errors,
                );
                let saved = crate::sync::load_sync_index(&local_str, "/kb-root")
                    .unwrap()
                    .expect("index written");
                if swapped {
                    assert!(
                        !saved.files.contains_key("f.txt"),
                        "root swap: KeepBoth key must be dropped from the snapshot"
                    );
                    assert!(
                        !saved.cloud_receipts.contains_key("f.txt"),
                        "root swap: KeepBoth receipt must be dropped"
                    );
                } else {
                    assert!(
                        saved.files.contains_key("f.txt"),
                        "unchanged root: restored KeepBoth baseline is kept"
                    );
                }
            }
        });
    }

    /// Greptile P1 on the KeepBoth root-swap drop: the drop keys are
    /// NFC-deduplicated while index keys keep their original spelling, so the
    /// removal must match under every spelling or an NFD twin (and its old
    /// folder history) survives in the outgoing snapshot.
    #[test]
    fn root_swap_drops_keepboth_key_under_every_spelling() {
        with_isolated_index(async {
            let entry = SyncIndexEntry {
                size: 8,
                modified: Some(Utc::now()),
                is_dir: false,
                uploaded_at: None,
            };
            let base = tempfile::tempdir().unwrap();
            let root = base.path().join("active");
            std::fs::create_dir(&root).unwrap();
            let local_str = root.to_string_lossy().into_owned();
            let _cleanup = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local_str, "/kb-root"))),
            );
            let config = CloudConfig {
                enabled: true,
                local_folder: root.clone(),
                remote_folder: "/kb-root".into(),
                ..Default::default()
            };
            let captured = LocalRootIdentity::read(&root);
            // NFD spelling of the NFC key recorded for the KeepBoth row.
            let nfd = "e\u{301}.txt".to_string();
            let nfc = crate::sync::nfc_path(&nfd);
            assert_ne!(nfd, nfc, "test needs a decomposable spelling");
            let receipt = CloudTransferReceipt {
                scope: "test".into(),
                remote_key: nfd.clone(),
                destination_side: CompareDirection::Bidirectional,
                destination: entry.clone(),
                utc_remote_time: true,
            };
            let mut prior = SyncIndex::new(local_str.clone(), "/kb-root".into());
            prior.files.insert(nfd.clone(), entry.clone());
            prior.cloud_receipts.insert(nfd.clone(), receipt);
            prior.cloud_remote_metadata.insert(
                nfd.clone(),
                CloudRemoteObservation {
                    scope: "test".into(),
                    listed: FileInfo {
                        name: nfd.clone(),
                        path: format!("/kb-root/{nfd}"),
                        size: 8,
                        modified: Some(Utc::now()),
                        is_dir: false,
                        checksum: None,
                        checksum_alg: None,
                    },
                    logical: FileInfo {
                        name: nfd.clone(),
                        path: format!("/kb-root/{nfd}"),
                        size: 8,
                        modified: Some(Utc::now()),
                        is_dir: false,
                        checksum: None,
                        checksum_alg: None,
                    },
                    local_key: nfd.clone(),
                    local: entry.clone(),
                },
            );
            let svc = CloudService::new();
            // A genuine alias pair records both its row-owned exact keys
            // (local NFC and prior baseline NFD) when restored.
            {
                let mut kr = svc.keepboth_restored.lock().unwrap();
                kr.insert(nfc.clone());
                kr.insert(nfd.clone());
            }
            std::fs::rename(&root, base.path().join("original")).unwrap();
            std::fs::create_dir(&root).unwrap();
            let mut errors = Vec::new();
            svc.save_unsettled_into(
                &local_str,
                "/kb-root",
                &[],
                Some(&prior),
                stored_date_of(&local_str, "/kb-root"),
                None,
                Some((&config, captured)),
                &mut errors,
            );
            let saved = crate::sync::load_sync_index(&local_str, "/kb-root")
                .unwrap()
                .expect("index written");
            for key in [&nfd, &nfc] {
                assert!(
                    !saved.files.contains_key(key),
                    "root swap: KeepBoth key must be dropped under every spelling (files: {key})"
                );
                assert!(
                    !saved.cloud_receipts.contains_key(key),
                    "root swap: receipt must be dropped under every spelling ({key})"
                );
                assert!(
                    !saved.cloud_remote_metadata.contains_key(key),
                    "root swap: remote metadata must be dropped under every spelling ({key})"
                );
            }
        });
    }

    /// CodeRabbit #1685 (7AOzFr, clean path + 7AOzFw) & Greptile (7AT-n-):
    /// on a clean cycle the KeepBoth tokens follow the root check too, and a
    /// token-creation failure is reported in the cycle result with no baseline
    /// published, including for NFD filenames whose normalized intent path
    /// differs from the stored index key.
    #[test]
    fn clean_cycle_keepboth_publication_follows_root_and_reports_token_failure() {
        with_isolated_index(async {
            for filename in ["f.txt", "cafe\u{0301}.txt"] {
                let nfc = crate::sync::nfc_path(filename);
                for (swapped, fail_begin) in [(false, false), (true, false), (false, true)] {
                    let base = tempfile::tempdir().unwrap();
                    let root = base.path().join("active");
                    std::fs::create_dir(&root).unwrap();
                    let local_str = root.to_string_lossy().into_owned();
                    let _cleanup =
                        IndexCleanupGuard(crate::sync::sync_index_dir().ok().map(|dir| {
                            dir.join(crate::sync::index_filename(&local_str, "/remote"))
                        }));
                    let local = root.join(filename);
                    std::fs::write(&local, b"local-v1").unwrap();
                    let mut config = cfg(
                        CompareDirection::Bidirectional,
                        false,
                        ConflictStrategy::KeepBoth,
                    );
                    config.enabled = true;
                    config.local_folder = root.clone();
                    config.remote_folder = "/remote".to_string();
                    let mut provider = MemoryProvider {
                        cwd: "/remote".to_string(),
                        ..Default::default()
                    };
                    provider.put(&format!("/remote/{filename}"), b"remote-v1");
                    let mut svc = CloudService::new();
                    svc.fail_keepboth_intent_begin = fail_begin;
                    svc.init(config.clone()).await;
                    let plan = svc
                        .build_sync_plan_with_provider(&mut provider, &config, false)
                        .await
                        .unwrap();
                    for row in &plan.comparisons {
                        svc.process_comparison_with_provider(
                            &mut provider,
                            &config,
                            row,
                            plan.update_policy,
                        )
                        .await
                        .unwrap();
                    }
                    assert!(
                        svc.keepboth_landed.lock().unwrap().contains(filename),
                        "KeepBoth must have landed ({filename}, {swapped}, {fail_begin})"
                    );
                    if swapped {
                        std::fs::rename(&root, base.path().join("original")).unwrap();
                        std::fs::create_dir(&root).unwrap();
                    }
                    let mut result = SyncOperationResult {
                        uploaded: 0,
                        downloaded: 1,
                        deleted: 0,
                        skipped: 0,
                        skipped_details: Vec::new(),
                        conflicts: 0,
                        errors: Vec::new(),
                        duration_secs: 0,
                        file_details: Vec::new(),
                    };
                    svc.save_post_sync_index(&plan, &mut result, &config);
                    let saved = crate::sync::load_sync_index(&local_str, "/remote")
                        .unwrap()
                        .expect("index written");
                    if swapped {
                        assert!(
                            !saved.files.contains_key(filename) && !saved.files.contains_key(&nfc),
                            "root swap: clean path must not publish the KeepBoth baseline ({filename})"
                        );
                    } else if fail_begin {
                        assert!(
                            result
                                .errors
                                .iter()
                                .any(|e| e.contains("KeepBoth intent creation failed")),
                            "token creation failure must be reported: {result:?}"
                        );
                        assert!(
                            !saved.files.contains_key(filename) && !saved.files.contains_key(&nfc),
                            "no baseline may be published when intent tokens are missing ({filename})"
                        );
                        // Subsequent cycle (7AOzFw): after a landed KeepBoth
                        // transfer failed to publish its baseline, the next
                        // comparison must classify the now-equal pair as
                        // Identical (not Conflict) and must NOT repeat the
                        // KeepBoth rename or create a second conflict copy.
                        let conflict_copies_before: Vec<String> = std::fs::read_dir(&root)
                            .unwrap()
                            .filter_map(|e| e.ok())
                            .map(|e| e.file_name().to_string_lossy().into_owned())
                            .filter(|n| n.contains("conflict"))
                            .collect();
                        assert_eq!(
                            conflict_copies_before.len(),
                            1,
                            "cycle 1 must have created exactly one conflict copy ({filename}): {conflict_copies_before:?}"
                        );
                        let svc2 = CloudService::new();
                        svc2.init(config.clone()).await;
                        let plan2 = svc2
                            .build_sync_plan_with_provider(&mut provider, &config, false)
                            .await
                            .unwrap();
                        assert!(
                            plan2
                                .index
                                .as_ref()
                                .is_none_or(|idx| idx.pending_recovery_keys.is_empty()),
                            "landed KeepBoth fence must be retired before next cycle ({filename}): {:?}",
                            plan2.index.as_ref().map(|idx| &idx.pending_recovery_keys)
                        );
                        assert!(
                            !plan2.comparisons.iter().any(|c| {
                                c.relative_path == filename
                                    || crate::sync::nfc_path(&c.relative_path) == nfc
                            }),
                            "subsequent cycle must classify landed KeepBoth pair as Identical (omitted from differences), not Conflict ({filename}): {:?}",
                            plan2.comparisons
                        );
                        for r in &plan2.comparisons {
                            svc2.process_comparison_with_provider(
                                &mut provider,
                                &config,
                                r,
                                plan2.update_policy,
                            )
                            .await
                            .unwrap();
                        }
                        assert!(
                            svc2.keepboth_landed.lock().unwrap().is_empty(),
                            "subsequent cycle must not re-run KeepBoth ({filename})"
                        );
                        let conflict_copies_after: Vec<String> = std::fs::read_dir(&root)
                            .unwrap()
                            .filter_map(|e| e.ok())
                            .map(|e| e.file_name().to_string_lossy().into_owned())
                            .filter(|n| n.contains("conflict"))
                            .collect();
                        assert_eq!(
                            conflict_copies_after, conflict_copies_before,
                            "subsequent cycle must not create a duplicate conflict copy ({filename})"
                        );
                        assert_eq!(
                            std::fs::read(&local).unwrap(),
                            b"remote-v1",
                            "original path must remain the downloaded remote copy ({filename})"
                        );
                    } else {
                        assert!(
                            saved.files.contains_key(filename),
                            "unchanged root: landed KeepBoth baseline is published ({filename})"
                        );
                        assert!(result.errors.is_empty(), "{result:?}");
                    }
                }
            }
        });
    }

    /// CodeRabbit review 6213152952 (cloud_service.rs:1807 / 7AOzFw): if
    /// `save_sync_index_with_intents` fails AFTER `begin_keepboth_intents`
    /// succeeds for a landed KeepBoth transfer, those newly minted tokens must
    /// be retired so the next cycle classifies the pair as Identical rather
    /// than re-running KeepBoth.
    #[test]
    fn keepboth_failed_index_save_after_token_begin_does_not_rearm_fence() {
        with_isolated_index(async {
            let base = tempfile::tempdir().unwrap();
            let root = base.path().join("active");
            std::fs::create_dir(&root).unwrap();
            let local_str = root.to_string_lossy().into_owned();
            let _cleanup = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local_str, "/remote"))),
            );
            let local = root.join("f.txt");
            std::fs::write(&local, b"local-v1").unwrap();
            let mut config = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::KeepBoth,
            );
            config.enabled = true;
            config.local_folder = root.clone();
            config.remote_folder = "/remote".to_string();
            let mut provider = MemoryProvider {
                cwd: "/remote".to_string(),
                ..Default::default()
            };
            provider.put("/remote/f.txt", b"remote-v1");
            let svc = CloudService::new();
            svc.init(config.clone()).await;
            let plan = svc
                .build_sync_plan_with_provider(&mut provider, &config, false)
                .await
                .unwrap();
            for row in &plan.comparisons {
                svc.process_comparison_with_provider(
                    &mut provider,
                    &config,
                    row,
                    plan.update_policy,
                )
                .await
                .unwrap();
            }
            let _fail_save = crate::sync::fail_next_sync_index_save_for_test(
                &local_str,
                "/remote",
                "injected atomic_write failure after begin_keepboth_intents",
            );
            let mut result = SyncOperationResult {
                uploaded: 0,
                downloaded: 1,
                deleted: 0,
                skipped: 0,
                skipped_details: Vec::new(),
                conflicts: 0,
                errors: Vec::new(),
                duration_secs: 0,
                file_details: Vec::new(),
            };
            svc.save_post_sync_index(&plan, &mut result, &config);
            assert!(
                result
                    .errors
                    .iter()
                    .any(|e| e.contains("Failed to save AeroCloud sync index")),
                "index save failure must be reported: {result:?}"
            );

            // Next cycle must see no pending recovery fence and classify f.txt as Identical.
            let svc2 = CloudService::new();
            svc2.init(config.clone()).await;
            let plan2 = svc2
                .build_sync_plan_with_provider(&mut provider, &config, false)
                .await
                .unwrap();
            assert!(
                plan2
                    .index
                    .as_ref()
                    .is_none_or(|idx| idx.pending_recovery_keys.is_empty()),
                "failed save must not leave KeepBoth fence active: {:?}",
                plan2.index.as_ref().map(|i| &i.pending_recovery_keys)
            );
            assert!(
                !plan2.comparisons.iter().any(|c| c.relative_path == "f.txt"),
                "landed KeepBoth file must classify as Identical on next cycle: {:?}",
                plan2.comparisons
            );
        });
    }

    /// CodeRabbit #1685 (7AYfRC): `drop_baseline_for` must create the recovery
    /// fence BEFORE dropping the baseline, so a fence-creation failure leaves
    /// the prior baseline intact and the next scan classifies both edited
    /// copies as `Conflict` rather than letting a newer remote overwrite local.
    #[test]
    fn keepboth_fence_failure_preserves_baseline_and_next_scan_stays_conflict() {
        with_isolated_index(async {
            let base = tempfile::tempdir().unwrap();
            let root = base.path().join("active");
            std::fs::create_dir(&root).unwrap();
            let local_str = root.to_string_lossy().into_owned();
            let _cleanup = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local_str, "/remote"))),
            );
            let base_time = Utc::now() - chrono::Duration::seconds(600);
            let local_edit_time = Utc::now() - chrono::Duration::seconds(120);
            let remote_newer_time = Utc::now() - chrono::Duration::seconds(10);

            let local = root.join("doc.txt");
            std::fs::write(&local, b"local-edit-precious").unwrap();
            crate::preserve_remote_mtime_dt(&local, Some(local_edit_time));

            // Persist a prior baseline predating both edits.
            let mut prior = SyncIndex::new(local_str.clone(), "/remote".to_string());
            prior.files.insert(
                "doc.txt".to_string(),
                SyncIndexEntry {
                    size: 4,
                    modified: Some(base_time),
                    is_dir: false,
                    uploaded_at: None,
                },
            );
            crate::sync::save_sync_index_with_intents(&prior, &[]).unwrap();

            let mut config = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::KeepBoth,
            );
            config.enabled = true;
            config.local_folder = root.clone();
            config.remote_folder = "/remote".to_string();
            let mut provider = MemoryProvider {
                cwd: "/remote".to_string(),
                ..Default::default()
            };
            provider.put_at("/remote/doc.txt", b"remote-newer-v2", remote_newer_time);

            let mut svc = CloudService::new();
            svc.fail_keepboth_fence_begin = true;
            svc.init(config.clone()).await;
            let plan = svc
                .build_sync_plan_with_provider(&mut provider, &config, false)
                .await
                .unwrap();
            let row = plan
                .comparisons
                .iter()
                .find(|c| c.relative_path == "doc.txt")
                .expect("doc.txt is in conflict");
            assert_eq!(row.status, SyncStatus::Conflict);
            let err = svc
                .process_comparison_with_provider(&mut provider, &config, row, plan.update_policy)
                .await
                .expect_err("injected fence failure must abort KeepBoth before dropping baseline");
            assert!(err.contains("fence"), "{err}");

            // Prior baseline must remain intact on disk.
            let loaded = crate::sync::load_sync_index(&local_str, "/remote")
                .unwrap()
                .expect("baseline index intact");
            assert!(
                loaded.files.contains_key("doc.txt"),
                "failed fence creation must not drop the baseline"
            );

            // Next scan still classifies both edited copies as Conflict (never RemoteNewer/Download).
            let svc2 = CloudService::new();
            svc2.init(config.clone()).await;
            let plan2 = svc2
                .build_sync_plan_with_provider(&mut provider, &config, false)
                .await
                .unwrap();
            let row2 = plan2
                .comparisons
                .iter()
                .find(|c| c.relative_path == "doc.txt")
                .expect("doc.txt present on next scan");
            assert_eq!(
                row2.status,
                SyncStatus::Conflict,
                "local edit must stay Conflict and never be overwritten by newer remote"
            );
            assert_ne!(
                svc2.resolve_action(&config, row2, plan2.update_policy),
                SyncAction::Download
            );
            assert_eq!(std::fs::read(&local).unwrap(), b"local-edit-precious");
        });
    }

    /// CodeRabbit #1685 (7AYfRH): a failed KeepBoth rename on NFC `café.txt`
    /// must fence only that exact pair, NEVER an unchanged independent NFD
    /// twin `cafe\u{0301}.txt` on disk; meanwhile a genuine alias (NFD local
    /// paired with NFC remote) must still be fenced as Conflict.
    #[test]
    fn keepboth_failed_rename_fence_does_not_fence_independent_unicode_twin_but_fences_genuine_alias(
    ) {
        with_isolated_index(async {
            let nfc = "caf\u{00e9}.txt";
            let nfd = "cafe\u{0301}.txt";

            // Case 1: independent NFC + NFD twins on both sides.
            {
                let base = tempfile::tempdir().unwrap();
                let root = base.path().join("twins");
                std::fs::create_dir(&root).unwrap();
                let local_str = root.to_string_lossy().into_owned();
                let _cleanup = IndexCleanupGuard(
                    crate::sync::sync_index_dir()
                        .ok()
                        .map(|dir| dir.join(crate::sync::index_filename(&local_str, "/remote"))),
                );
                let t_equal = Utc::now() - chrono::Duration::seconds(300);
                std::fs::write(root.join(nfc), b"nfc-local-edit").unwrap();
                std::fs::write(root.join(nfd), b"nfd-unchanged").unwrap();
                crate::preserve_remote_mtime_dt(&root.join(nfd), Some(t_equal));

                // Skip on filesystems that normalize filenames (e.g. APFS/HFS+)
                // where NFC and NFD cannot coexist as independent files.
                let entries: Vec<String> = std::fs::read_dir(&root)
                    .unwrap()
                    .filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect();
                if entries.len() == 2 {
                    let mut config = cfg(
                        CompareDirection::Bidirectional,
                        false,
                        ConflictStrategy::KeepBoth,
                    );
                    config.enabled = true;
                    config.local_folder = root.clone();
                    config.remote_folder = "/remote".to_string();
                    let mut provider = MemoryProvider {
                        cwd: "/remote".to_string(),
                        ..Default::default()
                    };
                    provider.put(&format!("/remote/{nfc}"), b"nfc-remote-edit");
                    provider.put_at(&format!("/remote/{nfd}"), b"nfd-unchanged", t_equal);

                    let mut svc = CloudService::new();
                    svc.fail_keepboth_rename = true;
                    svc.init(config.clone()).await;
                    let plan = svc
                        .build_sync_plan_with_provider(&mut provider, &config, false)
                        .await
                        .unwrap();
                    let nfc_row = plan
                        .comparisons
                        .iter()
                        .find(|c| c.relative_path == nfc)
                        .expect("NFC row in conflict");
                    assert!(svc
                        .process_comparison_with_provider(
                            &mut provider,
                            &config,
                            nfc_row,
                            plan.update_policy,
                        )
                        .await
                        .is_err());

                    // Next cycle: NFC stays Conflict; independent unchanged NFD stays Identical!
                    let svc2 = CloudService::new();
                    svc2.init(config.clone()).await;
                    let plan2 = svc2
                        .build_sync_plan_with_provider(&mut provider, &config, false)
                        .await
                        .unwrap();
                    let nfc_row2 = plan2
                        .comparisons
                        .iter()
                        .find(|c| c.relative_path == nfc)
                        .expect("fenced NFC row must remain Conflict");
                    assert_eq!(nfc_row2.status, SyncStatus::Conflict);
                    assert!(
                        !plan2.comparisons.iter().any(|c| c.relative_path == nfd),
                        "unchanged independent NFD twin must NOT be fenced as Conflict: {:?}",
                        plan2.comparisons
                    );
                }
            }

            // Case 2: genuine alias control (local NFD paired with remote NFC).
            {
                let base = tempfile::tempdir().unwrap();
                let root = base.path().join("alias");
                std::fs::create_dir(&root).unwrap();
                let local_str = root.to_string_lossy().into_owned();
                let _cleanup = IndexCleanupGuard(
                    crate::sync::sync_index_dir()
                        .ok()
                        .map(|dir| dir.join(crate::sync::index_filename(&local_str, "/remote"))),
                );
                let t_base = Utc::now() - chrono::Duration::seconds(600);
                let t_edit = Utc::now() - chrono::Duration::seconds(120);
                std::fs::write(root.join(nfd), b"alias-v1-local").unwrap();
                crate::preserve_remote_mtime_dt(&root.join(nfd), Some(t_edit));

                let mut prior = SyncIndex::new(local_str.clone(), "/remote".to_string());
                prior.files.insert(
                    nfd.to_string(),
                    SyncIndexEntry {
                        size: 4,
                        modified: Some(t_base),
                        is_dir: false,
                        uploaded_at: None,
                    },
                );
                prior
                    .remote_spellings
                    .insert(nfd.to_string(), nfc.to_string());
                crate::sync::save_sync_index_with_intents(&prior, &[]).unwrap();

                let mut config = cfg(
                    CompareDirection::Bidirectional,
                    false,
                    ConflictStrategy::KeepBoth,
                );
                config.enabled = true;
                config.local_folder = root.clone();
                config.remote_folder = "/remote".to_string();
                let mut provider = MemoryProvider {
                    cwd: "/remote".to_string(),
                    ..Default::default()
                };
                provider.put_at(&format!("/remote/{nfc}"), b"alias-v2-remote", Utc::now());

                let mut svc = CloudService::new();
                svc.fail_keepboth_rename = true;
                svc.init(config.clone()).await;
                let plan = svc
                    .build_sync_plan_with_provider(&mut provider, &config, false)
                    .await
                    .unwrap();
                let alias_row = plan
                    .comparisons
                    .iter()
                    .find(|c| c.relative_path == nfd || c.relative_path == nfc)
                    .expect("alias row present");
                assert_eq!(alias_row.status, SyncStatus::Conflict);
                assert!(svc
                    .process_comparison_with_provider(
                        &mut provider,
                        &config,
                        alias_row,
                        plan.update_policy,
                    )
                    .await
                    .is_err());

                // Even if metadata converges, the genuine alias MUST remain fenced as Conflict.
                let svc2 = CloudService::new();
                svc2.init(config.clone()).await;
                let plan2 = svc2
                    .build_sync_plan_with_provider(&mut provider, &config, false)
                    .await
                    .unwrap();
                let alias_row2 = plan2
                    .comparisons
                    .iter()
                    .find(|c| c.relative_path == nfd || c.relative_path == nfc)
                    .expect("genuine alias must remain fenced as Conflict");
                assert_eq!(alias_row2.status, SyncStatus::Conflict);
            }
        });
    }

    /// CodeRabbit review 6213152952 (cloud_service.rs:1882): after an
    /// interrupted KeepBoth rename leaves a recovery fence, if the next cycle's
    /// ordinary Download lands while a sibling transfer fails, partial
    /// writeback (`save_unsettled_into`) must still retire the recovery fence so
    /// the following cycle classifies the pair as Identical.
    #[test]
    fn partial_writeback_retires_fence_for_landed_recovery_download_when_sibling_fails() {
        with_isolated_index(async {
            let base = tempfile::tempdir().unwrap();
            let root = base.path().join("recovery-partial");
            std::fs::create_dir(&root).unwrap();
            let local_str = root.to_string_lossy().into_owned();
            let _cleanup = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local_str, "/remote"))),
            );
            let t_remote = Utc::now() - chrono::Duration::seconds(60);

            // Simulate state left after an interrupted KeepBoth rename:
            // active recovery fence for "rec.txt", no local "rec.txt" yet.
            crate::sync::begin_sync_intents(&local_str, "/remote", &["rec.txt".to_string()])
                .unwrap();

            let mut config = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::KeepBoth,
            );
            config.enabled = true;
            config.local_folder = root.clone();
            config.remote_folder = "/remote".to_string();
            let mut provider = MemoryProvider {
                cwd: "/remote".to_string(),
                ..Default::default()
            };
            provider.put_at("/remote/rec.txt", b"recovered-data", t_remote);

            let svc = CloudService::new();
            svc.init(config.clone()).await;
            let plan = svc
                .build_sync_plan_with_provider(&mut provider, &config, false)
                .await
                .unwrap();
            let rec_row = plan
                .comparisons
                .iter()
                .find(|c| c.relative_path == "rec.txt")
                .expect("rec.txt scheduled for download");
            svc.process_comparison_with_provider(
                &mut provider,
                &config,
                rec_row,
                plan.update_policy,
            )
            .await
            .unwrap();
            // Simulate a sibling transfer failing -> triggers `save_unsettled_into`.
            let mut errors = vec!["sibling failed".to_string()];
            svc.save_unsettled_into(
                &plan.local_str,
                &plan.remote_str,
                &plan.comparisons,
                plan.index.as_ref(),
                plan.stored_date,
                None,
                Some((&config, plan.update_policy.root_identity)),
                &mut errors,
            );
            assert_eq!(errors, vec!["sibling failed".to_string()]);

            // Next cycle: no pending recovery key and rec.txt classifies as Identical.
            let svc2 = CloudService::new();
            svc2.init(config.clone()).await;
            let plan2 = svc2
                .build_sync_plan_with_provider(&mut provider, &config, false)
                .await
                .unwrap();
            assert!(
                plan2
                    .index
                    .as_ref()
                    .is_none_or(|idx| idx.pending_recovery_keys.is_empty()),
                "partial writeback must retire landed recovery download fence: {:?}",
                plan2.index.as_ref().map(|i| &i.pending_recovery_keys)
            );
            assert!(
                !plan2
                    .comparisons
                    .iter()
                    .any(|c| c.relative_path == "rec.txt"),
                "recovered file must classify as Identical on next cycle: {:?}",
                plan2.comparisons
            );
        });
    }

    /// CodeRabbit #1685 (7AOzFw) & Greptile (7AT-n-): on partial-error
    /// writeback (`save_unsettled_into`), a KeepBoth intent-creation failure
    /// must drop the NFD baseline key (not only the NFC-normalized spelling),
    /// its receipt, and its remote metadata, and report the failure in errors.
    #[test]
    fn partial_error_keepboth_token_failure_drops_nfd_key_and_reports_error() {
        with_isolated_index(async {
            let root = tempfile::tempdir().unwrap();
            let local_str = root.path().to_string_lossy().into_owned();
            let _cleanup = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local_str, "/remote"))),
            );
            let nfd = "cafe\u{0301}.txt".to_string();
            let nfc = "caf\u{00e9}.txt".to_string();
            let prior_time = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
            let local = root.path().join(&nfd);
            std::fs::write(&local, b"local-v2-changed").unwrap();

            let mut config = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::KeepBoth,
            );
            config.enabled = true;
            config.local_folder = root.path().to_path_buf();
            config.remote_folder = "/remote".to_string();

            let mut prior = SyncIndex::new(local_str.clone(), "/remote".to_string());
            prior.files.insert(
                nfd.clone(),
                SyncIndexEntry {
                    size: 8,
                    modified: Some(prior_time),
                    is_dir: false,
                    uploaded_at: None,
                },
            );
            save_sync_index(&prior).unwrap();

            let mut provider = MemoryProvider {
                cwd: "/remote".to_string(),
                fail_download_path: Some("/remote/other.txt".to_string()),
                ..Default::default()
            };
            provider.put(&format!("/remote/{nfd}"), b"remote-v2-changed");
            provider.put("/remote/other.txt", b"fails-to-download");

            let mut svc = CloudService::new();
            svc.fail_keepboth_intent_begin = true;
            svc.init(config.clone()).await;
            let res = svc
                .perform_full_sync_with_provider(&mut provider)
                .await
                .unwrap();

            assert!(
                res.errors
                    .iter()
                    .any(|e| e.contains("KeepBoth intent creation failed")),
                "partial-error token creation failure must be reported: {res:?}"
            );
            assert!(
                !res.errors
                    .iter()
                    .any(|e| e.contains("Failed to save AeroCloud sync index")),
                "save_unsettled_into must save cleanly after dropping the NFD key under every spelling: {res:?}"
            );
            let saved = crate::sync::load_sync_index(&local_str, "/remote")
                .unwrap()
                .expect("index written");
            for key in [&nfd, &nfc] {
                assert!(
                    !saved.files.contains_key(key),
                    "partial-error token failure must drop NFD/NFC baseline key ({key})"
                );
                assert!(
                    !saved.cloud_receipts.contains_key(key),
                    "partial-error token failure must drop receipt ({key})"
                );
                assert!(
                    !saved.cloud_remote_metadata.contains_key(key),
                    "partial-error token failure must drop remote metadata ({key})"
                );
            }
        });
    }

    /// CodeRabbit #1685 (7AWzXe): KeepBoth error writeback must remove only
    /// the exact keys owned by the failed KeepBoth row, preserving the
    /// baseline and receipt of an independent Unicode twin (NFC vs NFD), while
    /// still dropping both row-owned spellings for a genuine alias pair.
    #[test]
    fn keepboth_failure_preserves_independent_unicode_twin_and_drops_genuine_alias() {
        with_isolated_index(async {
            let nfc = "caf\u{00e9}.txt".to_string();
            let nfd = "cafe\u{0301}.txt".to_string();
            assert_ne!(nfc, nfd);
            let entry = SyncIndexEntry {
                size: 12,
                modified: Some(Utc::now()),
                is_dir: false,
                uploaded_at: None,
            };
            let mk_receipt = |k: &str| CloudTransferReceipt {
                scope: "test".into(),
                remote_key: k.to_string(),
                destination_side: CompareDirection::Bidirectional,
                destination: entry.clone(),
                utc_remote_time: true,
            };

            // Case 1: Independent NFC and NFD twins coexist in the index.
            // KeepBoth fails on the NFC row without restoring it -> only NFC
            // is dropped; the NFD twin's baseline and receipt survive intact.
            let root1 = tempfile::tempdir().unwrap();
            let local1 = root1.path().to_string_lossy().into_owned();
            let _cleanup1 = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local1, "/twins"))),
            );
            let mut prior1 = SyncIndex::new(local1.clone(), "/twins".into());
            prior1.files.insert(nfc.clone(), entry.clone());
            prior1.files.insert(nfd.clone(), entry.clone());
            prior1.cloud_receipts.insert(nfc.clone(), mk_receipt(&nfc));
            prior1.cloud_receipts.insert(nfd.clone(), mk_receipt(&nfd));

            let nfc_row = FileComparison {
                relative_path: nfc.clone(),
                local_relative_path: Some(nfc.clone()),
                remote_relative_path: Some(nfc.clone()),
                name_match_blocked: false,
                status: SyncStatus::Conflict,
                local_info: None,
                remote_info: None,
                is_dir: false,
                sync_reason: String::new(),
                previously_synced: true,
                baseline_key: Some(nfc.clone()),
                recovery_fence_keys: Vec::new(),
                recovery_fence_tokens: Vec::new(),
            };
            let svc1 = CloudService::new();
            svc1.record_dropped_baseline(&nfc_row);
            let mut errors1 = Vec::new();
            svc1.save_unsettled_into(
                &local1,
                "/twins",
                &[nfc_row],
                Some(&prior1),
                stored_date_of(&local1, "/twins"),
                None,
                None,
                &mut errors1,
            );
            assert!(errors1.is_empty(), "unexpected errors: {errors1:?}");
            let saved1 = crate::sync::load_sync_index(&local1, "/twins")
                .unwrap()
                .expect("index written");
            assert!(
                !saved1.files.contains_key(&nfc) && !saved1.cloud_receipts.contains_key(&nfc),
                "failed NFC row must be dropped"
            );
            assert!(
                saved1.files.contains_key(&nfd) && saved1.cloud_receipts.contains_key(&nfd),
                "independent NFD twin baseline and receipt must remain intact"
            );

            // Case 2 (control): Genuine alias pair (local NFD mapped to prior
            // NFC baseline) fails KeepBoth -> both row-owned spellings drop.
            let root2 = tempfile::tempdir().unwrap();
            let local2 = root2.path().to_string_lossy().into_owned();
            let _cleanup2 = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local2, "/alias"))),
            );
            let mut prior2 = SyncIndex::new(local2.clone(), "/alias".into());
            prior2.files.insert(nfc.clone(), entry.clone());
            prior2.cloud_receipts.insert(nfc.clone(), mk_receipt(&nfc));
            prior2.remote_spellings.insert(nfc.clone(), nfd.clone());

            let alias_row = FileComparison {
                relative_path: nfd.clone(),
                local_relative_path: Some(nfd.clone()),
                remote_relative_path: Some(nfc.clone()),
                name_match_blocked: false,
                status: SyncStatus::Conflict,
                local_info: None,
                remote_info: None,
                is_dir: false,
                sync_reason: String::new(),
                previously_synced: true,
                baseline_key: Some(nfc.clone()),
                recovery_fence_keys: Vec::new(),
                recovery_fence_tokens: Vec::new(),
            };
            let svc2 = CloudService::new();
            svc2.record_dropped_baseline(&alias_row);
            let mut errors2 = Vec::new();
            svc2.save_unsettled_into(
                &local2,
                "/alias",
                &[alias_row],
                Some(&prior2),
                stored_date_of(&local2, "/alias"),
                None,
                None,
                &mut errors2,
            );
            assert!(errors2.is_empty(), "unexpected errors: {errors2:?}");
            let saved2 = crate::sync::load_sync_index(&local2, "/alias")
                .unwrap()
                .expect("index written");
            assert!(
                !saved2.files.contains_key(&nfc)
                    && !saved2.files.contains_key(&nfd)
                    && !saved2.cloud_receipts.contains_key(&nfc)
                    && !saved2.cloud_receipts.contains_key(&nfd),
                "genuine alias pair must drop both row-owned spellings"
            );
        });
    }

    /// CodeRabbit #1685 (7AWzXk): a landed-only KeepBoth row (not in
    /// `keepboth_restored`) whose prior baseline was retired before the rename
    /// must be dropped from the error snapshot when the local root swaps, so
    /// stale-publication does not reject unrelated unsettled-upload sentinels.
    #[test]
    fn keepboth_landed_only_root_swap_drops_retired_entry_and_persists_sibling_sentinel() {
        with_isolated_index(async {
            let base = tempfile::tempdir().unwrap();
            let root = base.path().join("active");
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join("f.txt"), b"local-v2").unwrap();
            std::fs::write(root.join("sibling.txt"), b"partial-upload").unwrap();
            let local_str = root.to_string_lossy().into_owned();
            let _cleanup = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local_str, "/kb-swap"))),
            );
            let config = CloudConfig {
                enabled: true,
                local_folder: root.clone(),
                remote_folder: "/kb-swap".into(),
                ..Default::default()
            };
            let captured = LocalRootIdentity::read(&root);
            let prior_time = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
            let mut initial = SyncIndex::new(local_str.clone(), "/kb-swap".into());
            initial.files.insert(
                "f.txt".to_string(),
                SyncIndexEntry {
                    size: 8,
                    modified: Some(prior_time),
                    is_dir: false,
                    uploaded_at: None,
                },
            );
            save_sync_index(&initial).unwrap();

            // Load planning snapshot with read_seq BEFORE pre-rename retirement.
            let prior = crate::sync::load_sync_index(&local_str, "/kb-swap")
                .unwrap()
                .expect("loaded prior index");

            let kb_row = FileComparison {
                relative_path: "f.txt".to_string(),
                local_relative_path: Some("f.txt".to_string()),
                remote_relative_path: Some("f.txt".to_string()),
                name_match_blocked: false,
                status: SyncStatus::Conflict,
                local_info: None,
                remote_info: None,
                is_dir: false,
                sync_reason: String::new(),
                previously_synced: true,
                baseline_key: Some("f.txt".to_string()),
                recovery_fence_keys: Vec::new(),
                recovery_fence_tokens: Vec::new(),
            };
            let sibling_row = FileComparison {
                relative_path: "sibling.txt".to_string(),
                local_relative_path: Some("sibling.txt".to_string()),
                remote_relative_path: Some("sibling.txt".to_string()),
                name_match_blocked: false,
                status: SyncStatus::LocalNewer,
                local_info: Some(FileInfo {
                    name: "sibling.txt".into(),
                    path: "sibling.txt".into(),
                    size: 14,
                    modified: Some(Utc::now()),
                    is_dir: false,
                    checksum: None,
                    checksum_alg: None,
                }),
                remote_info: None,
                is_dir: false,
                sync_reason: String::new(),
                previously_synced: false,
                baseline_key: None,
                recovery_fence_keys: Vec::new(),
                recovery_fence_tokens: Vec::new(),
            };

            let svc = CloudService::new();
            // Real pre-rename retirement on disk.
            svc.drop_baseline_for(&config, &kb_row).unwrap();
            // Mark f.txt as LANDED ONLY (never restored), plus sibling unsettled.
            svc.keepboth_landed
                .lock()
                .unwrap()
                .insert("f.txt".to_string());
            svc.keepboth_landed_owned
                .lock()
                .unwrap()
                .insert("f.txt".to_string(), vec!["f.txt".to_string()]);
            svc.unsettled
                .lock()
                .unwrap()
                .push("sibling.txt".to_string());

            // Swap the local root before error writeback runs.
            std::fs::rename(&root, base.path().join("original")).unwrap();
            std::fs::create_dir(&root).unwrap();

            let mut errors = Vec::new();
            svc.save_unsettled_into(
                &local_str,
                "/kb-swap",
                &[kb_row, sibling_row],
                Some(&prior),
                stored_date_of(&local_str, "/kb-swap"),
                None,
                Some((&config, captured)),
                &mut errors,
            );
            assert!(
                errors.is_empty(),
                "error writeback must save cleanly after dropping landed KeepBoth key: {errors:?}"
            );
            let saved = crate::sync::load_sync_index(&local_str, "/kb-swap")
                .unwrap()
                .expect("index saved");
            assert!(
                !saved.files.contains_key("f.txt"),
                "landed KeepBoth key must be absent after root swap"
            );
            assert_eq!(
                saved.files.get("sibling.txt").and_then(|e| e.modified),
                Some(UNSETTLED_BASELINE),
                "sibling unsettled-upload sentinel must persist on disk"
            );
        });
    }

    /// CodeRabbit #1685 (7AW0GU): KeepBoth must keep a durable recovery fence
    /// until the operation has a verified outcome.
    /// 1) If the local rename fails (e.g. read-only dir), both edited copies
    ///    remain present; once permissions recover, the next cycle with a newer
    ///    remote mtime still classifies the pair as Conflict and retries
    ///    KeepBoth instead of overwriting the local edit.
    /// 2) If interrupted after rename with only the remote copy present, the
    ///    fence still prevents delete propagation so the next cycle downloads
    ///    the remote copy and retires the fence cleanly.
    #[test]
    fn keepboth_failed_rename_keeps_conflict_and_interrupted_rename_downloads_remote() {
        with_isolated_index(async {
            let prior_time = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
            let local_edit_time = chrono::DateTime::from_timestamp(1_700_000_100, 0).unwrap();
            let remote_newer_time = chrono::DateTime::from_timestamp(1_700_000_500, 0).unwrap();

            // Outcome 1: local rename fails -> next cycle keeps Conflict even
            // when remote mtime is newer than local.
            let root1 = tempfile::tempdir().unwrap();
            let local_str1 = root1.path().to_string_lossy().into_owned();
            let _cleanup1 = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local_str1, "/remote"))),
            );
            let local_file1 = root1.path().join("f.txt");
            std::fs::write(&local_file1, b"precious-local-edit").unwrap();
            crate::preserve_remote_mtime_dt(&local_file1, Some(local_edit_time));

            let mut config1 = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::KeepBoth,
            );
            config1.enabled = true;
            config1.local_folder = root1.path().to_path_buf();
            config1.remote_folder = "/remote".to_string();

            let mut idx1 = SyncIndex::new(local_str1.clone(), "/remote".to_string());
            idx1.files.insert(
                "f.txt".to_string(),
                SyncIndexEntry {
                    size: 8,
                    modified: Some(prior_time),
                    is_dir: false,
                    uploaded_at: None,
                },
            );
            save_sync_index(&idx1).unwrap();

            let mut provider1 = MemoryProvider {
                cwd: "/remote".to_string(),
                ..Default::default()
            };
            provider1.stored.insert(
                "/remote/f.txt".to_string(),
                (
                    b"remote-newer-version".to_vec(),
                    remote_newer_time.to_rfc3339(),
                ),
            );

            let mut svc1 = CloudService::new();
            svc1.fail_keepboth_rename = true;
            svc1.init(config1.clone()).await;
            let res1 = svc1
                .perform_full_sync_with_provider(&mut provider1)
                .await
                .unwrap();
            assert!(
                res1.errors
                    .iter()
                    .any(|e| e.contains("Failed to preserve local copy before download")),
                "expected rename failure in cycle 1: {res1:?}"
            );
            assert_eq!(
                std::fs::read(&local_file1).unwrap(),
                b"precious-local-edit",
                "local edit must remain intact after rename failure"
            );

            // Next cycle after permissions recover: remote is newer than local,
            // yet the durable recovery fence forces Conflict -> KeepBoth
            // preserves local edit into a conflict copy instead of overwriting.
            svc1.fail_keepboth_rename = false;
            let plan_after = svc1
                .build_sync_plan_with_provider(&mut provider1, &config1, false)
                .await
                .unwrap();
            let row_after = plan_after
                .comparisons
                .iter()
                .find(|c| c.relative_path == "f.txt")
                .expect("f.txt must appear in comparison");
            assert_eq!(
                row_after.status,
                SyncStatus::Conflict,
                "recovery fence must keep failed-rename pair as Conflict even with newer remote"
            );
            let res1_retry = svc1
                .perform_full_sync_with_provider(&mut provider1)
                .await
                .unwrap();
            assert!(
                res1_retry.errors.is_empty(),
                "retry should succeed: {res1_retry:?}"
            );
            assert_eq!(
                std::fs::read(&local_file1).unwrap(),
                b"remote-newer-version",
                "remote copy lands at original path"
            );
            let preserved_conflict_copy = std::fs::read_dir(root1.path())
                .unwrap()
                .filter_map(|e| e.ok())
                .any(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    name != "f.txt"
                        && std::fs::read(e.path())
                            .map(|b| b == b"precious-local-edit")
                            .unwrap_or(false)
                });
            assert!(
                preserved_conflict_copy,
                "local edit must be preserved in a conflict copy, never overwritten"
            );

            // Outcome 2: interrupted after rename (only remote copy present) ->
            // fence still prevents delete propagation, next cycle downloads
            // remote copy and retires the fence cleanly.
            let root2 = tempfile::tempdir().unwrap();
            let local_str2 = root2.path().to_string_lossy().into_owned();
            let _cleanup2 = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local_str2, "/remote"))),
            );
            let local_file2 = root2.path().join("f.txt");
            std::fs::write(&local_file2, b"local-v2").unwrap();
            let mut config2 = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::KeepBoth,
            );
            config2.enabled = true;
            config2.local_folder = root2.path().to_path_buf();
            config2.remote_folder = "/remote".to_string();
            let mut idx2 = SyncIndex::new(local_str2.clone(), "/remote".to_string());
            idx2.files.insert(
                "f.txt".to_string(),
                SyncIndexEntry {
                    size: 8,
                    modified: Some(prior_time),
                    is_dir: false,
                    uploaded_at: None,
                },
            );
            save_sync_index(&idx2).unwrap();

            let mut provider2 = MemoryProvider {
                cwd: "/remote".to_string(),
                ..Default::default()
            };
            provider2.put("/remote/f.txt", b"remote-must-survive");
            let svc2 = CloudService::new();
            svc2.init(config2.clone()).await;
            let row2 = FileComparison {
                relative_path: "f.txt".into(),
                local_relative_path: Some("f.txt".into()),
                remote_relative_path: Some("f.txt".into()),
                name_match_blocked: false,
                status: SyncStatus::Conflict,
                local_info: None,
                remote_info: None,
                is_dir: false,
                sync_reason: String::new(),
                previously_synced: true,
                baseline_key: Some("f.txt".into()),
                recovery_fence_keys: Vec::new(),
                recovery_fence_tokens: Vec::new(),
            };
            svc2.drop_baseline_for(&config2, &row2).unwrap();
            // Simulate rename completed + process crash before download.
            std::fs::rename(&local_file2, root2.path().join("f (conflict).txt")).unwrap();

            let res2 = svc2
                .perform_full_sync_with_provider(&mut provider2)
                .await
                .unwrap();
            assert!(
                res2.errors.is_empty(),
                "recovery download should succeed: {res2:?}"
            );
            assert!(
                provider2.stored.contains_key("/remote/f.txt"),
                "remote copy must never be deleted by two-way propagation"
            );
            assert_eq!(
                std::fs::read(&local_file2).unwrap(),
                b"remote-must-survive",
                "remote copy must be re-downloaded to original local path"
            );
            // Subsequent cycle must be clean (fence retired, no repeat conflict).
            let plan_clean = svc2
                .build_sync_plan_with_provider(&mut provider2, &config2, false)
                .await
                .unwrap();
            assert!(
                plan_clean
                    .comparisons
                    .iter()
                    .all(|c| c.relative_path != "f.txt"),
                "recovery fence must be retired once the download lands cleanly"
            );
        });
    }

    /// 7AaEWT + 7AaEWY + 7AaEWZ + 7AaEWr + Minor (cloud_service.rs:2102):
    /// 1) Swapping the local root right before index commit (after initial
    ///    `root_unchanged` passed) rejects committing KeepBoth/recovery
    ///    baselines and keeps fences active so the next scan retains the remote
    ///    file instead of deleting it.
    /// 2) Partial writeback with mixed restored NFD + landed NFC and an
    ///    injected save failure retires ONLY the landed NFC token while keeping
    ///    the restored NFD fence active.
    /// 3) Alias recovery (`NFD` fence, remote/local now `NFC`) carries the
    ///    matched NFD fence key into writeback and retires it cleanly so the
    ///    next cycle stops re-downloading.
    #[cfg(target_os = "linux")]
    #[test]
    fn keepboth_commit_root_recheck_shared_token_safety_and_alias_fence_retirement() {
        with_isolated_index(async {
            let prior_time = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();

            // --- Part 1 (7AaEWT): Root swaps between initial root_unchanged check
            // and SQLite index commit in clean KeepBoth writeback ---
            let base = tempfile::tempdir().unwrap();
            let root = base.path().join("root");
            let parked = base.path().join("root-a");
            let replacement = base.path().join("root-b");
            std::fs::create_dir(&root).unwrap();
            std::fs::create_dir(&replacement).unwrap();
            std::fs::write(root.join("f.txt"), b"local-edit").unwrap();
            std::fs::write(replacement.join("companion.txt"), b"other-root").unwrap();
            let local_str = root.to_string_lossy().into_owned();
            let _cleanup1 = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local_str, "/root-commit"))),
            );
            let mut config = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::KeepBoth,
            );
            config.enabled = true;
            config.local_folder = root.clone();
            config.remote_folder = "/root-commit".to_string();
            let mut idx0 = SyncIndex::new(local_str.clone(), "/root-commit".into());
            idx0.files.insert(
                "f.txt".into(),
                SyncIndexEntry {
                    size: 5,
                    modified: Some(prior_time),
                    is_dir: false,
                    uploaded_at: None,
                },
            );
            save_sync_index(&idx0).unwrap();

            let mut provider = MemoryProvider {
                cwd: "/root-commit".into(),
                ..Default::default()
            };
            provider.put("/root-commit/f.txt", b"remote-must-survive");

            let mut svc = CloudService::new();
            let r_swap = root.clone();
            let p_swap = parked.clone();
            let b_swap = replacement.clone();
            svc.before_index_save = Some(Arc::new(move || {
                if r_swap.exists() && b_swap.exists() {
                    std::fs::rename(&r_swap, &p_swap).unwrap();
                    std::fs::rename(&b_swap, &r_swap).unwrap();
                }
            }));
            svc.init(config.clone()).await;
            let res = svc
                .perform_full_sync_with_provider(&mut provider)
                .await
                .unwrap();
            assert!(
                res.errors.iter().any(|e| e.contains("Local root changed")),
                "commit-time root swap must reject index save: {:?}",
                res.errors
            );
            let saved = crate::sync::load_sync_index(&local_str, "/root-commit")
                .unwrap()
                .unwrap();
            assert!(
                !saved.files.contains_key("f.txt"),
                "landed key must NOT be published against swapped root"
            );

            // Next scan against replacement root (which lacks f.txt) must NOT
            // delete remote f.txt!
            let svc_next = CloudService::new();
            svc_next.init(config.clone()).await;
            let res_next = svc_next
                .perform_full_sync_with_provider(&mut provider)
                .await
                .unwrap();
            assert!(res_next.errors.is_empty(), "{:?}", res_next.errors);
            assert!(
                provider.stored.contains_key("/root-commit/f.txt"),
                "remote file must survive next scan after commit-time root swap"
            );

            // --- Part 2 (7AaEWZ): Mixed restored NFD + landed NFC with injected
            // save failure preserves NFD fence while retiring landed NFC ---
            let nfc = "caf\u{00e9}.txt".to_string();
            let nfd = "cafe\u{0301}.txt".to_string();
            let dir2 = tempfile::tempdir().unwrap();
            let local2 = dir2.path().to_string_lossy().into_owned();
            std::fs::write(dir2.path().join(&nfc), b"landed-nfc").unwrap();
            std::fs::write(dir2.path().join(&nfd), b"restored-nfd").unwrap();
            let _cleanup2 = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local2, "/mixed-fail"))),
            );
            let mut config2 = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::KeepBoth,
            );
            config2.enabled = true;
            config2.local_folder = dir2.path().to_path_buf();
            config2.remote_folder = "/mixed-fail".to_string();
            let captured2 = LocalRootIdentity::read(dir2.path());
            let mut prior2 = SyncIndex::new(local2.clone(), "/mixed-fail".into());
            prior2.files.insert(
                nfd.clone(),
                SyncIndexEntry {
                    size: 12,
                    modified: Some(prior_time),
                    is_dir: false,
                    uploaded_at: None,
                },
            );
            save_sync_index(&prior2).unwrap();

            let nfc_row = FileComparison {
                relative_path: nfc.clone(),
                local_relative_path: Some(nfc.clone()),
                remote_relative_path: Some(nfc.clone()),
                name_match_blocked: false,
                status: SyncStatus::Conflict,
                local_info: None,
                remote_info: None,
                is_dir: false,
                sync_reason: String::new(),
                previously_synced: true,
                baseline_key: Some(nfc.clone()),
                recovery_fence_keys: Vec::new(),
                recovery_fence_tokens: Vec::new(),
            };
            let nfd_row = FileComparison {
                relative_path: nfd.clone(),
                local_relative_path: Some(nfd.clone()),
                remote_relative_path: Some(nfd.clone()),
                name_match_blocked: false,
                status: SyncStatus::Conflict,
                local_info: None,
                remote_info: None,
                is_dir: false,
                sync_reason: String::new(),
                previously_synced: true,
                baseline_key: Some(nfd.clone()),
                recovery_fence_keys: Vec::new(),
                recovery_fence_tokens: Vec::new(),
            };
            let svc2 = CloudService::new();
            svc2.note_landed(&config2, &nfc);
            svc2.keepboth_landed.lock().unwrap().insert(nfc.clone());
            svc2.keepboth_restored.lock().unwrap().insert(nfd.clone());
            let _fail_guard = crate::sync::fail_next_sync_index_save_for_test(
                &local2,
                "/mixed-fail",
                "injected partial save failure",
            );
            let mut errs2 = Vec::new();
            svc2.save_unsettled_into(
                &local2,
                "/mixed-fail",
                &[nfc_row, nfd_row],
                Some(&prior2),
                stored_date_of(&local2, "/mixed-fail"),
                None,
                Some((&config2, captured2)),
                &mut errs2,
            );
            assert!(errs2
                .iter()
                .any(|e| e.contains("injected partial save failure")));
            let reloaded2 = crate::sync::load_sync_index(&local2, "/mixed-fail")
                .unwrap()
                .unwrap();
            assert!(
                reloaded2.pending_recovery_keys.contains(&nfd),
                "restored NFD fence must remain active after save failure: {:?}",
                reloaded2.pending_recovery_keys
            );
            assert!(
                !reloaded2.pending_recovery_keys.contains(&nfc),
                "landed NFC token must be retired after save failure: {:?}",
                reloaded2.pending_recovery_keys
            );

            // --- Part 3 (7AaEWr + 7Aa1QY): Alias recovery where active fence
            // names NFD and both sides now hold NFC with identical size &
            // timestamp -> PreferRemote downloads once, retires the NFD fence,
            // and the next cycle is completely clean ---
            let dir3 = tempfile::tempdir().unwrap();
            let local3 = dir3.path().to_string_lossy().into_owned();
            let fixed_ts = 1_700_000_000i64;
            let fixed_dt = chrono::DateTime::<chrono::Utc>::from_timestamp(fixed_ts, 0).unwrap();
            std::fs::write(dir3.path().join(&nfc), b"remote-alias").unwrap();
            stamp(&dir3.path().join(&nfc), fixed_ts as u64);
            let _cleanup3 = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local3, "/alias-rec"))),
            );
            let mut config3 = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::PreferRemote,
            );
            config3.enabled = true;
            config3.local_folder = dir3.path().to_path_buf();
            config3.remote_folder = "/alias-rec".to_string();
            let mut provider3 = MemoryProvider {
                cwd: "/alias-rec".into(),
                ..Default::default()
            };
            provider3.put_at("/alias-rec/caf\u{00e9}.txt", b"remote-alias", fixed_dt);
            // Create active NFD fence in SQLite.
            crate::sync::begin_sync_intents(&local3, "/alias-rec", std::slice::from_ref(&nfd))
                .unwrap();
            let svc3 = CloudService::new();
            svc3.init(config3.clone()).await;
            let res3 = svc3
                .perform_full_sync_with_provider(&mut provider3)
                .await
                .unwrap();
            assert!(res3.errors.is_empty(), "{:?}", res3.errors);
            assert_eq!(
                res3.downloaded, 1,
                "first cycle must actually recover the fenced equal NFC alias pair"
            );
            let reloaded3 = crate::sync::load_sync_index(&local3, "/alias-rec")
                .unwrap()
                .expect("index saved after alias recovery");
            assert!(
                !reloaded3.pending_recovery_keys.contains(&nfd),
                "NFD alias fence must be retired in SQLite after verified NFC recovery: {:?}",
                reloaded3.pending_recovery_keys
            );
            let plan3 = svc3
                .build_sync_plan_with_provider(&mut provider3, &config3, false)
                .await
                .unwrap();
            assert!(
                plan3.comparisons.iter().all(|c| c.relative_path != nfc),
                "NFD alias fence must stay retired on subsequent scan: {:?}",
                plan3.comparisons
            );

            // --- Part 4 (7Aa1QT): If a newer KeepBoth run replaces the NFD
            // fence before the NFC alias writeback commits, writeback MUST NOT
            // overwrite or retire the newer NFD fence (both event orders). ---
            let dir4 = tempfile::tempdir().unwrap();
            let local4 = dir4.path().to_string_lossy().into_owned();
            std::fs::write(dir4.path().join(&nfc), b"remote-alias").unwrap();
            stamp(&dir4.path().join(&nfc), fixed_ts as u64);
            let _cleanup4 = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local4, "/alias-race"))),
            );
            let mut config4 = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::PreferRemote,
            );
            config4.enabled = true;
            config4.local_folder = dir4.path().to_path_buf();
            config4.remote_folder = "/alias-race".to_string();
            let mut provider4 = MemoryProvider {
                cwd: "/alias-race".into(),
                ..Default::default()
            };
            provider4.put_at("/alias-race/caf\u{00e9}.txt", b"remote-alias", fixed_dt);
            crate::sync::begin_sync_intents(&local4, "/alias-race", std::slice::from_ref(&nfd))
                .unwrap();
            let local4_c = local4.clone();
            let nfd_c = nfd.clone();
            let newer_tok_slot: std::sync::Arc<std::sync::Mutex<Option<String>>> =
                std::sync::Arc::new(std::sync::Mutex::new(None));
            let newer_tok_hook = std::sync::Arc::clone(&newer_tok_slot);
            let mut svc4 = CloudService::new();
            svc4.before_index_save = Some(std::sync::Arc::new(move || {
                // Concurrent newer KeepBoth cycle replaces the NFD fence before
                // the NFC alias cycle writes its index.
                let toks = crate::sync::begin_sync_intents(
                    &local4_c,
                    "/alias-race",
                    std::slice::from_ref(&nfd_c),
                )
                .unwrap();
                *newer_tok_hook.lock().unwrap() = Some(toks[0].clone());
            }));
            svc4.init(config4.clone()).await;
            let res4 = svc4
                .perform_full_sync_with_provider(&mut provider4)
                .await
                .unwrap();
            assert!(res4.errors.is_empty(), "{:?}", res4.errors);
            assert_eq!(res4.downloaded, 1);
            let newer_tok = newer_tok_slot
                .lock()
                .unwrap()
                .clone()
                .expect("before_index_save hook ran");
            let reloaded4 = crate::sync::load_sync_index(&local4, "/alias-race")
                .unwrap()
                .expect("index saved");
            assert!(
                reloaded4.pending_recovery_keys.contains(&nfd),
                "newer NFD fence must remain active after stale NFC alias writeback: {:?}",
                reloaded4.pending_recovery_keys
            );
            assert_eq!(
                reloaded4.pending_recovery_tokens.get(&nfd),
                Some(&newer_tok),
                "newer NFD fence generation must not be overwritten by alias writeback"
            );

            // --- Part 5 (7Aa1QV): KeepBoth A -> B -> A where download landed in
            // replacement root B and A was remounted before writeback -> baseline
            // omitted and recovery fence preserved; unchanged-root control succeeds. ---
            let parent5 = tempfile::tempdir().unwrap();
            let root_a = parent5.path().join("sync");
            let root_b = parent5.path().join("replacement");
            std::fs::create_dir_all(&root_a).unwrap();
            std::fs::create_dir_all(&root_b).unwrap();
            std::fs::write(root_a.join("f.txt"), b"local-a").unwrap();
            std::fs::write(root_b.join("f.txt"), b"from-b").unwrap();
            let local5 = root_a.to_string_lossy().into_owned();
            let _cleanup5 = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local5, "/kb-aba"))),
            );
            let mut config5 = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::KeepBoth,
            );
            config5.enabled = true;
            config5.local_folder = root_a.clone();
            config5.remote_folder = "/kb-aba".to_string();
            let root_id_a = LocalRootIdentity::read(&root_a).expect("root A identity");
            let root_id_b = LocalRootIdentity::read(&root_b).expect("root B identity");
            assert_ne!(root_id_a, root_id_b);

            // Create active KeepBoth recovery fence for f.txt.
            crate::sync::begin_sync_intents(&local5, "/kb-aba", &["f.txt".to_string()]).unwrap();
            let svc5 = CloudService::new();
            svc5.keepboth_landed.lock().unwrap().insert("f.txt".into());
            svc5.keepboth_landed_owned
                .lock()
                .unwrap()
                .insert("f.txt".into(), vec!["f.txt".into()]);
            // Record landing on root B while plan captured root A (and root A is
            // currently mounted at writeback: A -> B -> A).
            svc5.note_landed_as(
                "f.txt",
                Landed {
                    destination_side: CompareDirection::RemoteToLocal,
                    remote_size: None,
                    remote_modified: None,
                    size: Some(6),
                    modified: fixed_dt,
                    root_identity: Some(root_id_b),
                },
            );
            let row5 = FileComparison {
                local_relative_path: Some("f.txt".into()),
                remote_relative_path: Some("f.txt".into()),
                name_match_blocked: false,
                relative_path: "f.txt".into(),
                status: SyncStatus::Conflict,
                local_info: Some(FileInfo {
                    name: "f.txt".into(),
                    path: "f.txt".into(),
                    size: 7,
                    modified: Some(fixed_dt),
                    is_dir: false,
                    checksum: None,
                    checksum_alg: None,
                }),
                remote_info: Some(FileInfo {
                    name: "f.txt".into(),
                    path: "f.txt".into(),
                    size: 6,
                    modified: Some(fixed_dt),
                    is_dir: false,
                    checksum: None,
                    checksum_alg: None,
                }),
                is_dir: false,
                sync_reason: String::new(),
                previously_synced: true,
                baseline_key: Some("f.txt".into()),
                recovery_fence_keys: Vec::new(),
                recovery_fence_tokens: Vec::new(),
            };
            let mut plan5 = SyncPlan {
                inventory_complete: true,
                takeover_unsaved: None,
                delete_refusal: None,
                inspection_errors: Vec::new(),
                gone_on_both: Vec::new(),
                local_str: local5.clone(),
                remote_str: "/kb-aba".into(),
                index: None,
                stored_date: None,
                comparisons: vec![row5.clone()],
                mirrored: Vec::new(),
                remote_observations: HashMap::new(),
                update_policy: UpdatePolicy {
                    root_identity: Some(root_id_a),
                    ..UpdatePolicy::default()
                },
            };
            let mut res5 = SyncOperationResult {
                uploaded: 0,
                downloaded: 1,
                deleted: 0,
                skipped: 0,
                skipped_details: Vec::new(),
                errors: Vec::new(),
                conflicts: 0,
                duration_secs: 0,
                file_details: Vec::new(),
            };
            svc5.save_post_sync_index(&plan5, &mut res5, &config5);
            let reloaded5 = crate::sync::load_sync_index(&local5, "/kb-aba")
                .unwrap()
                .expect("index exists");
            assert!(
                !reloaded5.files.contains_key("f.txt"),
                "KeepBoth download that landed in root B must NOT publish a baseline for root A"
            );
            assert!(
                reloaded5.pending_recovery_keys.contains("f.txt"),
                "KeepBoth recovery fence must stay active after A -> B -> A mismatch"
            );

            // Control: a fresh scan observing the retained fence token succeeds
            // when the landing identity MATCHES root A.
            plan5.stored_date = reloaded5.stored_date;
            plan5.index = Some(reloaded5);
            svc5.note_landed_as(
                "f.txt",
                Landed {
                    destination_side: CompareDirection::RemoteToLocal,
                    remote_size: None,
                    remote_modified: None,
                    size: Some(7),
                    modified: fixed_dt,
                    root_identity: Some(root_id_a),
                },
            );
            let mut res5_ok = SyncOperationResult {
                uploaded: 0,
                downloaded: 1,
                deleted: 0,
                skipped: 0,
                skipped_details: Vec::new(),
                errors: Vec::new(),
                conflicts: 0,
                duration_secs: 0,
                file_details: Vec::new(),
            };
            svc5.save_post_sync_index(&plan5, &mut res5_ok, &config5);
            assert!(res5_ok.errors.is_empty(), "{:?}", res5_ok.errors);
            let reloaded5_ok = crate::sync::load_sync_index(&local5, "/kb-aba")
                .unwrap()
                .expect("index exists");
            assert!(
                reloaded5_ok.files.contains_key("f.txt"),
                "unchanged-root KeepBoth landing must publish baseline"
            );
            assert!(
                !reloaded5_ok.pending_recovery_keys.contains("f.txt"),
                "unchanged-root KeepBoth landing must retire its fence"
            );

            // --- Part 6 (7Aa1QX): Late root swap during partial writeback with
            // BOTH a landed recovery download AND an unrelated unsettled upload
            // -> recovery baseline omitted & fence preserved, while unrelated
            // UNSETTLED_BASELINE sentinel IS persisted cleanly. ---
            let parent6 = tempfile::tempdir().unwrap();
            let active6 = parent6.path().join("sync");
            let parked6 = parent6.path().join("parked");
            let repl6 = parent6.path().join("replacement");
            std::fs::create_dir_all(&active6).unwrap();
            std::fs::create_dir_all(&repl6).unwrap();
            std::fs::write(active6.join("rec.txt"), b"recovered").unwrap();
            std::fs::write(active6.join("sibling.txt"), b"uploading").unwrap();
            let local6 = active6.to_string_lossy().into_owned();
            let _cleanup6 = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local6, "/late-unsettled"))),
            );
            let mut config6 = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::PreferRemote,
            );
            config6.enabled = true;
            config6.local_folder = active6.clone();
            config6.remote_folder = "/late-unsettled".to_string();
            let captured6 = LocalRootIdentity::read(&active6);
            crate::sync::begin_sync_intents(&local6, "/late-unsettled", &["rec.txt".to_string()])
                .unwrap();
            let prior6 = crate::sync::load_sync_index(&local6, "/late-unsettled")
                .unwrap()
                .expect("fenced index loaded");
            let rec_tok = prior6
                .pending_recovery_tokens
                .get("rec.txt")
                .cloned()
                .unwrap();

            let mut svc6 = CloudService::new();
            svc6.note_landed(&config6, "rec.txt");
            svc6.unsettled
                .lock()
                .unwrap()
                .push("sibling.txt".to_string());
            let act_swap = active6.clone();
            let park_swap = parked6.clone();
            let repl_swap = repl6.clone();
            svc6.before_index_save = Some(std::sync::Arc::new(move || {
                // Swap the local root AFTER save_unsettled_into's initial
                // root_unchanged check and right BEFORE the SQLite commit check.
                std::fs::rename(&act_swap, &park_swap).unwrap();
                std::fs::rename(&repl_swap, &act_swap).unwrap();
            }));
            let comp6 = vec![
                FileComparison {
                    local_relative_path: Some("rec.txt".into()),
                    remote_relative_path: Some("rec.txt".into()),
                    name_match_blocked: false,
                    relative_path: "rec.txt".into(),
                    status: SyncStatus::Conflict,
                    local_info: None,
                    remote_info: None,
                    is_dir: false,
                    sync_reason: String::new(),
                    previously_synced: false,
                    baseline_key: None,
                    recovery_fence_keys: vec!["rec.txt".into()],
                    recovery_fence_tokens: vec![rec_tok],
                },
                FileComparison {
                    local_relative_path: Some("sibling.txt".into()),
                    remote_relative_path: Some("sibling.txt".into()),
                    name_match_blocked: false,
                    relative_path: "sibling.txt".into(),
                    status: SyncStatus::LocalNewer,
                    local_info: Some(FileInfo {
                        name: "sibling.txt".into(),
                        path: "sibling.txt".into(),
                        size: 9,
                        modified: Some(fixed_dt),
                        is_dir: false,
                        checksum: None,
                        checksum_alg: None,
                    }),
                    remote_info: None,
                    is_dir: false,
                    sync_reason: String::new(),
                    previously_synced: false,
                    baseline_key: None,
                    recovery_fence_keys: Vec::new(),
                    recovery_fence_tokens: Vec::new(),
                },
            ];
            let mut errs6 = Vec::new();
            svc6.save_unsettled_into(
                &local6,
                "/late-unsettled",
                &comp6,
                Some(&prior6),
                stored_date_of(&local6, "/late-unsettled"),
                None,
                Some((&config6, captured6)),
                &mut errs6,
            );
            assert!(
                errs6.iter().any(|e| e.contains("Local root changed")),
                "late root swap must still report commit refusal: {errs6:?}"
            );
            let reloaded6 = crate::sync::load_sync_index(&local6, "/late-unsettled")
                .unwrap()
                .expect("fallback index saved");
            assert_eq!(
                reloaded6
                    .files
                    .get("sibling.txt")
                    .and_then(|e| e.modified),
                Some(UNSETTLED_BASELINE),
                "unrelated unsettled upload sentinel must persist even when late root swap rejects recovery writeback"
            );
            assert!(
                !reloaded6.files.contains_key("rec.txt"),
                "root-dependent recovery baseline must be omitted after late root swap"
            );
            assert!(
                reloaded6.pending_recovery_keys.contains("rec.txt"),
                "recovery fence must stay active after late root swap"
            );
        });
    }

    /// Greptile 7AbZQK / CodeRabbit 7Abf05: `PreferLocal` recovery upload must
    /// record source root identity so an unchanged-root upload retires its
    /// recovery fence and leaves the next scan clean, while a root swap during
    /// the upload refuses recovery retirement and preserves the fence.
    #[test]
    fn keepboth_prefer_local_recovery_upload_completes_on_same_root_and_refuses_on_swapped_root() {
        with_isolated_index(async {
            let fixed_ts = 1_700_000_000u64;
            let fixed_dt =
                chrono::DateTime::<chrono::Utc>::from_timestamp(fixed_ts as i64, 0).unwrap();

            // Case 1: Unchanged root -> PreferLocal uploads once, retires fence,
            // next scan is completely clean.
            let dir1 = tempfile::tempdir().unwrap();
            let local1 = dir1.path().to_string_lossy().into_owned();
            std::fs::write(dir1.path().join("f.txt"), b"local-wins").unwrap();
            stamp(&dir1.path().join("f.txt"), fixed_ts);
            let _cleanup1 = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local1, "/pref-local"))),
            );
            let mut config1 = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::PreferLocal,
            );
            config1.enabled = true;
            config1.local_folder = dir1.path().to_path_buf();
            config1.remote_folder = "/pref-local".to_string();
            let mut provider1 = MemoryProvider {
                cwd: "/pref-local".into(),
                ..Default::default()
            };
            provider1.put_at("/pref-local/f.txt", b"local-wins", fixed_dt);
            crate::sync::begin_sync_intents(&local1, "/pref-local", &["f.txt".to_string()])
                .unwrap();

            let svc1 = CloudService::new();
            svc1.init(config1.clone()).await;
            let res1 = svc1
                .perform_full_sync_with_provider(&mut provider1)
                .await
                .unwrap();
            assert!(res1.errors.is_empty(), "{:?}", res1.errors);
            assert_eq!(res1.uploaded, 1);
            let reloaded1 = crate::sync::load_sync_index(&local1, "/pref-local")
                .unwrap()
                .expect("index saved");
            assert!(
                !reloaded1.pending_recovery_keys.contains("f.txt"),
                "verified PreferLocal recovery upload must retire fence: {:?}",
                reloaded1.pending_recovery_keys
            );
            let plan1 = svc1
                .build_sync_plan_with_provider(&mut provider1, &config1, false)
                .await
                .unwrap();
            assert!(
                plan1.comparisons.is_empty(),
                "next scan after PreferLocal recovery upload must be clean: {:?}",
                plan1.comparisons
            );

            // Case 2: Root replaced during upload -> fence MUST remain active.
            let parent2 = tempfile::tempdir().unwrap();
            let active2 = parent2.path().join("sync");
            let parked2 = parent2.path().join("parked");
            let repl2 = parent2.path().join("replacement");
            std::fs::create_dir_all(&active2).unwrap();
            std::fs::create_dir_all(&repl2).unwrap();
            std::fs::write(active2.join("f.txt"), b"local-wins").unwrap();
            stamp(&active2.join("f.txt"), fixed_ts);
            let local2 = active2.to_string_lossy().into_owned();
            let _cleanup2 = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local2, "/pref-local-swap"))),
            );
            let mut config2 = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::PreferLocal,
            );
            config2.enabled = true;
            config2.local_folder = active2.clone();
            config2.remote_folder = "/pref-local-swap".to_string();
            let a_sw = active2.clone();
            let p_sw = parked2.clone();
            let r_sw = repl2.clone();
            let mut provider2 = MemoryProvider {
                cwd: "/pref-local-swap".into(),
                on_after_upload: Some(Arc::new(move || {
                    std::fs::rename(&a_sw, &p_sw).unwrap();
                    std::fs::rename(&r_sw, &a_sw).unwrap();
                })),
                ..Default::default()
            };
            provider2.put_at("/pref-local-swap/f.txt", b"local-wins", fixed_dt);
            crate::sync::begin_sync_intents(&local2, "/pref-local-swap", &["f.txt".to_string()])
                .unwrap();

            let svc2 = CloudService::new();
            svc2.init(config2.clone()).await;
            let _ = svc2.perform_full_sync_with_provider(&mut provider2).await;
            let reloaded2 = crate::sync::load_sync_index(&local2, "/pref-local-swap")
                .unwrap()
                .expect("index exists");
            assert!(
                reloaded2.pending_recovery_keys.contains("f.txt"),
                "root replacement during PreferLocal upload must keep recovery fence active"
            );
        });
    }

    /// 7Abf0v + 7Abf1G: real KeepBoth transfer where local root swaps A -> B
    /// during `download_checked` and returns B -> A before `note_landed` (with
    /// a different file sitting at `f.txt` in A) MUST NOT record a baseline or
    /// retire the original recovery fence. Windows does not rename a folder in
    /// which a file is open, and a download keeps the lock of its own folder
    /// open there: the swap cannot happen.
    #[cfg_attr(
        windows,
        ignore = "Windows refuses to rename the folder of a running download"
    )]
    #[test]
    fn keepboth_real_transfer_a_b_a_root_swap_leaves_baseline_absent_and_fence_active() {
        with_isolated_index(async {
            let parent = tempfile::tempdir().unwrap();
            let root_a = parent.path().join("sync");
            let parked_a = parent.path().join("parked-a");
            let root_b = parent.path().join("root-b");
            std::fs::create_dir_all(&root_a).unwrap();
            std::fs::create_dir_all(&root_b).unwrap();
            let t1 = 1_700_000_000u64;
            let t2 = 1_700_000_120i64;
            let dt1 = chrono::DateTime::<chrono::Utc>::from_timestamp(t1 as i64, 0).unwrap();
            let dt2 = chrono::DateTime::<chrono::Utc>::from_timestamp(t2, 0).unwrap();
            std::fs::write(root_a.join("f.txt"), b"local-edited").unwrap();
            stamp(&root_a.join("f.txt"), t1 + 60);
            let local_str = root_a.to_string_lossy().into_owned();
            let _cleanup = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local_str, "/kb-real-aba"))),
            );
            // Save a prior baseline so KeepBoth drops it and creates a fence.
            let mut prior = SyncIndex::new(local_str.clone(), "/kb-real-aba".into());
            prior.files.insert(
                "f.txt".into(),
                SyncIndexEntry {
                    size: 4,
                    modified: Some(dt1),
                    is_dir: false,
                    uploaded_at: None,
                },
            );
            crate::sync::save_sync_index(&prior).unwrap();

            let mut config = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::KeepBoth,
            );
            config.enabled = true;
            config.local_folder = root_a.clone();
            config.remote_folder = "/kb-real-aba".to_string();

            let ra1 = root_a.clone();
            let pa1 = parked_a.clone();
            let rb1 = root_b.clone();
            let ra2 = root_a.clone();
            let pa2 = parked_a.clone();
            let rb2 = root_b.clone();
            let mut provider = MemoryProvider {
                cwd: "/kb-real-aba".into(),
                // Swap A -> B right before download writes bytes (bytes land in B).
                on_before_download: Some(Arc::new(move || {
                    std::fs::rename(&ra1, &pa1).unwrap();
                    std::fs::rename(&rb1, &ra1).unwrap();
                })),
                // Swap B -> A right after download writes bytes, and place an
                // unrelated file at `f.txt` in A before landing observation runs.
                on_after_download: Some(Arc::new(move || {
                    std::fs::rename(&ra2, &rb2).unwrap();
                    std::fs::rename(&pa2, &ra2).unwrap();
                    std::fs::write(ra2.join("f.txt"), b"unrelated-in-a").unwrap();
                })),
                ..Default::default()
            };
            provider.put_at("/kb-real-aba/f.txt", b"remote-edited-v2", dt2);

            let svc = CloudService::new();
            svc.init(config.clone()).await;
            let res = svc
                .perform_full_sync_with_provider(&mut provider)
                .await
                .unwrap();
            assert!(
                !res.errors.is_empty(),
                "A -> B -> A download swap must fail the KeepBoth transfer"
            );
            let reloaded = crate::sync::load_sync_index(&local_str, "/kb-real-aba")
                .unwrap()
                .expect("index exists");
            assert!(
                !reloaded.files.contains_key("f.txt"),
                "A -> B -> A KeepBoth swap must NOT record a baseline for f.txt"
            );
            assert!(
                reloaded.pending_recovery_keys.contains("f.txt"),
                "original KeepBoth recovery fence must stay active after A -> B -> A swap"
            );
        });
    }

    /// 7Abf08 + 7Abf0_ + 7Abf1C + Outside-diff incremental.rs:776:
    /// 1) Newer fence created on `f.txt` BEFORE `begin_keepboth_intents` survives.
    /// 2) Failed `begin_keepboth_intents` in partial writeback keeps observed
    ///    fence active (never retired via conditional_retire_tokens); control
    ///    where intent creation succeeds retires the fence cleanly.
    /// 3) Superseded recovery token + root change in partial writeback still
    ///    persists unrelated `UNSETTLED_BASELINE` upload sentinels.
    /// 4) Watcher incremental KeepBoth against a stored baseline publishes with
    ///    recovery authority and preserves deletion history on reload.
    #[test]
    fn keepboth_generation_guard_partial_fence_retention_and_watcher_publication() {
        with_isolated_index(async {
            let fixed_ts = 1_700_000_000u64;
            let fixed_dt =
                chrono::DateTime::<chrono::Utc>::from_timestamp(fixed_ts as i64, 0).unwrap();

            // --- Part 1 (7Abf08): Replacement fence before begin_keepboth_intents ---
            let dir1 = tempfile::tempdir().unwrap();
            let local1 = dir1.path().to_string_lossy().into_owned();
            std::fs::write(dir1.path().join("f.txt"), b"v1").unwrap();
            stamp(&dir1.path().join("f.txt"), fixed_ts);
            let _cleanup1 =
                IndexCleanupGuard(crate::sync::sync_index_dir().ok().map(|dir| {
                    dir.join(crate::sync::index_filename(&local1, "/gen-before-begin"))
                }));
            let mut config1 = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::PreferRemote,
            );
            config1.enabled = true;
            config1.local_folder = dir1.path().to_path_buf();
            config1.remote_folder = "/gen-before-begin".to_string();
            let mut provider1 = MemoryProvider {
                cwd: "/gen-before-begin".into(),
                ..Default::default()
            };
            provider1.put_at("/gen-before-begin/f.txt", b"v1", fixed_dt);
            crate::sync::begin_sync_intents(&local1, "/gen-before-begin", &["f.txt".to_string()])
                .unwrap();
            let newer_slot: Arc<std::sync::Mutex<Option<String>>> =
                Arc::new(std::sync::Mutex::new(None));
            let newer_hook = Arc::clone(&newer_slot);
            let local1_c = local1.clone();
            let mut svc1 = CloudService::new();
            svc1.before_intent_begin = Some(Arc::new(move || {
                let toks = crate::sync::begin_sync_intents(
                    &local1_c,
                    "/gen-before-begin",
                    &["f.txt".to_string()],
                )
                .unwrap();
                *newer_hook.lock().unwrap() = Some(toks[0].clone());
            }));
            svc1.init(config1.clone()).await;
            let res1 = svc1
                .perform_full_sync_with_provider(&mut provider1)
                .await
                .unwrap();
            assert!(!res1.errors.is_empty());
            let newer_tok = newer_slot.lock().unwrap().clone().unwrap();
            let reloaded1 = crate::sync::load_sync_index(&local1, "/gen-before-begin")
                .unwrap()
                .expect("index exists");
            assert_eq!(
                reloaded1.pending_recovery_tokens.get("f.txt"),
                Some(&newer_tok),
                "newer fence created before begin_keepboth_intents must not be replaced"
            );

            // --- Part 2 (7Abf0_): Failed begin_keepboth_intents in partial writeback
            // MUST NOT retire conditional_retire_tokens; control succeeds. ---
            let dir2 = tempfile::tempdir().unwrap();
            let local2 = dir2.path().to_string_lossy().into_owned();
            std::fs::write(dir2.path().join("rec.txt"), b"ok").unwrap();
            let _cleanup2 =
                IndexCleanupGuard(crate::sync::sync_index_dir().ok().map(|dir| {
                    dir.join(crate::sync::index_filename(&local2, "/partial-begin-fail"))
                }));
            let mut config2 = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::PreferRemote,
            );
            config2.enabled = true;
            config2.local_folder = dir2.path().to_path_buf();
            config2.remote_folder = "/partial-begin-fail".to_string();
            let cap2 = LocalRootIdentity::read(dir2.path());
            crate::sync::begin_sync_intents(
                &local2,
                "/partial-begin-fail",
                &["rec.txt".to_string()],
            )
            .unwrap();
            let prior2 = crate::sync::load_sync_index(&local2, "/partial-begin-fail")
                .unwrap()
                .unwrap();
            let rec_tok2 = prior2
                .pending_recovery_tokens
                .get("rec.txt")
                .cloned()
                .unwrap();
            let comp2 = vec![FileComparison {
                local_relative_path: Some("rec.txt".into()),
                remote_relative_path: Some("rec.txt".into()),
                name_match_blocked: false,
                relative_path: "rec.txt".into(),
                status: SyncStatus::Conflict,
                local_info: None,
                remote_info: None,
                is_dir: false,
                sync_reason: String::new(),
                previously_synced: false,
                baseline_key: None,
                recovery_fence_keys: vec!["rec.txt".into()],
                recovery_fence_tokens: vec![rec_tok2.clone()],
            }];
            let mut svc2_fail = CloudService::new();
            svc2_fail.fail_keepboth_intent_begin = true;
            svc2_fail.note_landed(&config2, "rec.txt");
            let mut errs2 = Vec::new();
            svc2_fail.save_unsettled_into(
                &local2,
                "/partial-begin-fail",
                &comp2,
                Some(&prior2),
                stored_date_of(&local2, "/partial-begin-fail"),
                None,
                Some((&config2, cap2)),
                &mut errs2,
            );
            assert!(!errs2.is_empty());
            let reloaded2_fail = crate::sync::load_sync_index(&local2, "/partial-begin-fail")
                .unwrap()
                .unwrap();
            assert!(
                reloaded2_fail.pending_recovery_keys.contains("rec.txt"),
                "failed begin_keepboth_intents must keep observed fence active"
            );
            assert!(!reloaded2_fail.files.contains_key("rec.txt"));

            // Control: intent creation succeeds -> baseline saved and fence retired.
            let svc2_ok = CloudService::new();
            svc2_ok.note_landed(&config2, "rec.txt");
            let mut errs2_ok = Vec::new();
            svc2_ok.save_unsettled_into(
                &local2,
                "/partial-begin-fail",
                &comp2,
                Some(&prior2),
                stored_date_of(&local2, "/partial-begin-fail"),
                None,
                Some((&config2, cap2)),
                &mut errs2_ok,
            );
            assert!(errs2_ok.is_empty(), "{errs2_ok:?}");
            let reloaded2_ok = crate::sync::load_sync_index(&local2, "/partial-begin-fail")
                .unwrap()
                .unwrap();
            assert!(reloaded2_ok.files.contains_key("rec.txt"));
            assert!(!reloaded2_ok.pending_recovery_keys.contains("rec.txt"));

            // --- Part 3 (7Abf1C): Superseded recovery token + root change in
            // partial writeback still persists sibling UNSETTLED_BASELINE. ---
            let parent3 = tempfile::tempdir().unwrap();
            let active3 = parent3.path().join("sync");
            let parked3 = parent3.path().join("parked");
            let repl3 = parent3.path().join("repl");
            std::fs::create_dir_all(&active3).unwrap();
            std::fs::create_dir_all(&repl3).unwrap();
            std::fs::write(active3.join("rec.txt"), b"ok").unwrap();
            std::fs::write(active3.join("sib.txt"), b"sib").unwrap();
            let local3 = active3.to_string_lossy().into_owned();
            let _cleanup3 = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local3, "/superseded-sib"))),
            );
            let mut config3 = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::PreferRemote,
            );
            config3.enabled = true;
            config3.local_folder = active3.clone();
            config3.remote_folder = "/superseded-sib".to_string();
            let cap3 = LocalRootIdentity::read(&active3);
            crate::sync::begin_sync_intents(&local3, "/superseded-sib", &["rec.txt".to_string()])
                .unwrap();
            let prior3 = crate::sync::load_sync_index(&local3, "/superseded-sib")
                .unwrap()
                .unwrap();
            let rec_tok3 = prior3
                .pending_recovery_tokens
                .get("rec.txt")
                .cloned()
                .unwrap();
            let local3_hook = local3.clone();
            let a3 = active3.clone();
            let p3 = parked3.clone();
            let r3 = repl3.clone();
            let mut svc3 = CloudService::new();
            svc3.note_landed(&config3, "rec.txt");
            svc3.unsettled.lock().unwrap().push("sib.txt".to_string());
            svc3.before_index_save = Some(Arc::new(move || {
                // Supersede the newly minted token AND swap the local root before commit.
                crate::sync::begin_sync_intents(
                    &local3_hook,
                    "/superseded-sib",
                    &["rec.txt".to_string()],
                )
                .unwrap();
                std::fs::rename(&a3, &p3).unwrap();
                std::fs::rename(&r3, &a3).unwrap();
            }));
            let comp3 = vec![
                FileComparison {
                    local_relative_path: Some("rec.txt".into()),
                    remote_relative_path: Some("rec.txt".into()),
                    name_match_blocked: false,
                    relative_path: "rec.txt".into(),
                    status: SyncStatus::Conflict,
                    local_info: None,
                    remote_info: None,
                    is_dir: false,
                    sync_reason: String::new(),
                    previously_synced: false,
                    baseline_key: None,
                    recovery_fence_keys: vec!["rec.txt".into()],
                    recovery_fence_tokens: vec![rec_tok3],
                },
                FileComparison {
                    local_relative_path: Some("sib.txt".into()),
                    remote_relative_path: Some("sib.txt".into()),
                    name_match_blocked: false,
                    relative_path: "sib.txt".into(),
                    status: SyncStatus::LocalNewer,
                    local_info: Some(FileInfo {
                        name: "sib.txt".into(),
                        path: "sib.txt".into(),
                        size: 3,
                        modified: Some(fixed_dt),
                        is_dir: false,
                        checksum: None,
                        checksum_alg: None,
                    }),
                    remote_info: None,
                    is_dir: false,
                    sync_reason: String::new(),
                    previously_synced: false,
                    baseline_key: None,
                    recovery_fence_keys: Vec::new(),
                    recovery_fence_tokens: Vec::new(),
                },
            ];
            let mut errs3 = Vec::new();
            svc3.save_unsettled_into(
                &local3,
                "/superseded-sib",
                &comp3,
                Some(&prior3),
                stored_date_of(&local3, "/superseded-sib"),
                None,
                Some((&config3, cap3)),
                &mut errs3,
            );
            assert!(
                errs3.iter().any(|e| e.contains("superseded")),
                "expected supersession error: {errs3:?}"
            );
            let reloaded3 = crate::sync::load_sync_index(&local3, "/superseded-sib")
                .unwrap()
                .unwrap();
            assert_eq!(
                reloaded3.files.get("sib.txt").and_then(|e| e.modified),
                Some(UNSETTLED_BASELINE),
                "sibling UNSETTLED_BASELINE must persist even when recovery token is superseded"
            );
            assert!(reloaded3.pending_recovery_keys.contains("rec.txt"));

            // --- Part 4 (Outside-diff incremental.rs:776): Watcher incremental
            // KeepBoth against a stored baseline publishes with recovery
            // authority and preserves deletion history after reload. ---
            let dir4 = tempfile::tempdir().unwrap();
            let local4 = dir4.path().to_string_lossy().into_owned();
            let t_base = 1_700_000_000u64;
            let dt_base =
                chrono::DateTime::<chrono::Utc>::from_timestamp(t_base as i64, 0).unwrap();
            let dt_rem =
                chrono::DateTime::<chrono::Utc>::from_timestamp(t_base as i64 + 120, 0).unwrap();
            std::fs::write(dir4.path().join("f.txt"), b"local-v2").unwrap();
            stamp(&dir4.path().join("f.txt"), t_base + 60);
            let _cleanup4 = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|dir| dir.join(crate::sync::index_filename(&local4, "/watcher-kb"))),
            );
            let mut base4 = SyncIndex::new(local4.clone(), "/watcher-kb".into());
            base4.files.insert(
                "f.txt".into(),
                SyncIndexEntry {
                    size: 4,
                    modified: Some(dt_base),
                    is_dir: false,
                    uploaded_at: None,
                },
            );
            crate::sync::save_sync_index(&base4).unwrap();

            let mut config4 = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::KeepBoth,
            );
            config4.enabled = true;
            config4.local_folder = dir4.path().to_path_buf();
            config4.remote_folder = "/watcher-kb".to_string();
            let mut provider4 = MemoryProvider {
                cwd: "/watcher-kb".into(),
                ..Default::default()
            };
            provider4.put_at("/watcher-kb/f.txt", b"remote-v2-longer", dt_rem);

            let changes = LocalChanges {
                paths: vec![dir4.path().join("f.txt")],
                renames: Vec::new(),
            };
            let prep = prepare_incremental_with_store(
                &config4,
                None,
                &changes,
                IncrementalHints { compare_size: true },
            )
            .expect("prepare incremental");
            let IncrementalPrep::Work { plan, .. } = prep else {
                panic!("expected incremental Work plan");
            };
            let svc4 = CloudService::new();
            svc4.init(config4.clone()).await;
            let run4 = svc4
                .perform_incremental_sync_with_provider(&mut provider4, plan, None)
                .await
                .unwrap();
            let incremental::IncrementalRun::Done(res4, _) = run4 else {
                panic!("expected Done incremental run");
            };
            assert!(
                res4.errors.is_empty(),
                "watcher KeepBoth must publish cleanly without stale-publication rejection: {:?}",
                res4.errors
            );
            let reloaded4 = crate::sync::load_sync_index(&local4, "/watcher-kb")
                .unwrap()
                .expect("index saved");
            assert_eq!(
                reloaded4.files.get("f.txt").map(|e| e.size),
                Some(16),
                "reloaded index must hold the new downloaded KeepBoth baseline"
            );
            assert!(
                !reloaded4.pending_recovery_keys.contains("f.txt"),
                "watcher KeepBoth fence must be retired after verified publication"
            );
        });
    }

    /// Apollo BLOCKER 1: a KeepBoth download on a genuine NFD-local /
    /// NFC-remote Unicode alias must stat `local_rel` (not `relative_path`) so
    /// landing verification succeeds, baseline is published, and the recovery
    /// fence is retired cleanly.
    #[test]
    fn keepboth_genuine_nfd_local_nfc_remote_alias_verifies_and_retires_fence() {
        with_isolated_index(async {
            let dir = tempfile::tempdir().unwrap();
            let local_str = dir.path().to_string_lossy().into_owned();
            let nfd = "cafe\u{301}.txt";
            let nfc = "caf\u{00e9}.txt";
            let _cleanup = IndexCleanupGuard(
                crate::sync::sync_index_dir()
                    .ok()
                    .map(|d| d.join(crate::sync::index_filename(&local_str, "/alias-kb"))),
            );
            let t_base = 1_700_000_000u64;
            let dt_base =
                chrono::DateTime::<chrono::Utc>::from_timestamp(t_base as i64, 0).unwrap();
            let dt_rem =
                chrono::DateTime::<chrono::Utc>::from_timestamp((t_base + 120) as i64, 0).unwrap();

            // Write NFD local file (modified after baseline).
            std::fs::write(dir.path().join(nfd), b"local-nfd-v2").unwrap();
            stamp(&dir.path().join(nfd), t_base + 60);
            if cfg!(target_os = "linux") {
                assert!(
                    !dir.path().join(nfc).exists(),
                    "Linux ext4 must keep NFD and NFC distinct to exercise note_landed_at"
                );
            }

            // Prior baseline mapped NFD local -> NFC remote.
            let mut base = SyncIndex::new(local_str.clone(), "/alias-kb".into());
            base.files.insert(
                nfd.into(),
                SyncIndexEntry {
                    size: 4,
                    modified: Some(dt_base),
                    is_dir: false,
                    uploaded_at: None,
                },
            );
            base.remote_spellings.insert(nfd.into(), nfc.into());
            crate::sync::save_sync_index(&base).unwrap();

            let mut config = cfg(
                CompareDirection::Bidirectional,
                false,
                ConflictStrategy::KeepBoth,
            );
            config.enabled = true;
            config.local_folder = dir.path().to_path_buf();
            config.remote_folder = "/alias-kb".to_string();

            let mut provider = MemoryProvider {
                cwd: "/alias-kb".into(),
                ..Default::default()
            };
            provider.put_at(&format!("/alias-kb/{nfc}"), b"remote-nfc-v2-longer", dt_rem);

            let svc = CloudService::new();
            svc.init(config.clone()).await;
            let res = svc
                .perform_full_sync_with_provider(&mut provider)
                .await
                .unwrap();
            assert!(
                res.errors.is_empty(),
                "KeepBoth on genuine NFD-local / NFC-remote alias must verify and publish cleanly: {:?}",
                res.errors
            );
            assert_eq!(
                std::fs::read(dir.path().join(nfd)).unwrap(),
                b"remote-nfc-v2-longer",
                "remote NFC copy must land at the existing NFD local path"
            );
            let reloaded = crate::sync::load_sync_index(&local_str, "/alias-kb")
                .unwrap()
                .expect("index saved");
            assert!(
                reloaded.pending_recovery_keys.is_empty(),
                "verified KeepBoth alias download must retire its recovery fence: {:?}",
                reloaded.pending_recovery_keys
            );
            assert_eq!(
                reloaded.files.get(nfd).map(|e| e.size),
                Some(20),
                "reloaded index must record the new downloaded baseline under local spelling"
            );
        });
    }

    /// Apollo BLOCKER 2: in `perform_incremental_sync_with_provider`, when a
    /// KeepBoth download fails and restores the original local file
    /// (`kb_restored`), a subsequent non-root-swap index save failure must NOT
    /// retire the `kb_restored` recovery fence token.
    #[test]
    fn keepboth_incremental_restored_save_failure_retains_recovery_fence() {
        with_isolated_index(async {
            for fail_download in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let local_str = dir.path().to_string_lossy().into_owned();
                let t_base = 1_700_000_000u64;
                let dt_base =
                    chrono::DateTime::<chrono::Utc>::from_timestamp(t_base as i64, 0).unwrap();
                let dt_rem =
                    chrono::DateTime::<chrono::Utc>::from_timestamp((t_base + 120) as i64, 0)
                        .unwrap();

                std::fs::write(dir.path().join("f.txt"), b"local-v2-edit").unwrap();
                stamp(&dir.path().join("f.txt"), t_base + 60);

                let mut base = SyncIndex::new(local_str.clone(), "/inc-restored-fail".into());
                base.files.insert(
                    "f.txt".into(),
                    SyncIndexEntry {
                        size: 4,
                        modified: Some(dt_base),
                        is_dir: false,
                        uploaded_at: None,
                    },
                );
                crate::sync::save_sync_index(&base).unwrap();

                let mut config = cfg(
                    CompareDirection::Bidirectional,
                    false,
                    ConflictStrategy::KeepBoth,
                );
                config.enabled = true;
                config.local_folder = dir.path().to_path_buf();
                config.remote_folder = "/inc-restored-fail".to_string();

                let mut provider = MemoryProvider {
                    cwd: "/inc-restored-fail".into(),
                    fail_download_path: fail_download.then(|| "/inc-restored-fail/f.txt".into()),
                    ..Default::default()
                };
                provider.put_at("/inc-restored-fail/f.txt", b"remote-v2-longer", dt_rem);

                let changes = LocalChanges {
                    paths: vec![dir.path().join("f.txt")],
                    renames: Vec::new(),
                };
                let prep = prepare_incremental_with_store(
                    &config,
                    None,
                    &changes,
                    IncrementalHints { compare_size: true },
                )
                .expect("prepare incremental");
                let IncrementalPrep::Work { plan, .. } = prep else {
                    panic!("expected incremental Work plan");
                };

                let mut svc = CloudService::new();
                // Trigger a non-root-swap index save error (`sync_parent_dir` failure)
                // after the checked begin mints the new token.
                svc.before_intent_begin = Some(Arc::new(|| {
                    crate::sync::fail_next_dir_sync_for_test();
                }));
                svc.init(config.clone()).await;
                let run = svc
                    .perform_incremental_sync_with_provider(&mut provider, plan, None)
                    .await
                    .unwrap();
                let incremental::IncrementalRun::Done(res, _) = run else {
                    panic!("expected Done incremental run");
                };
                assert!(
                    res.errors
                        .iter()
                        .any(|e| e.contains("Failed to save AeroCloud sync index")),
                    "expected index save error to be reported: {:?}",
                    res.errors
                );
                let reloaded = crate::sync::load_sync_index(&local_str, "/inc-restored-fail")
                    .unwrap()
                    .expect("index exists");
                assert_eq!(
                    std::fs::read(dir.path().join("f.txt")).unwrap(),
                    if fail_download {
                        &b"local-v2-edit"[..]
                    } else {
                        &b"remote-v2-longer"[..]
                    },
                    "the case must exercise an actually restored or landed download"
                );
                assert_eq!(
                    reloaded.pending_recovery_keys.contains("f.txt"),
                    fail_download,
                    "after the same index save failure, only the restored download keeps its fence"
                );
            }
        });
    }

    /// Major 1 (fourth review of #949), m2 of the fifth and Major 1 of the
    /// sixth: a same-size edit saved while the file uploaded went unseen. The
    /// remote held the copy before the edit, stamped with a time the baseline
    /// then recorded: the server's own (the fourth review), or on SFTP and on
    /// FTP with MFMT the local file's, read after the upload, which is the
    /// edit's (the sixth), so the next cycle read the pair as identical. A
    /// file that changed while it went up is sent again in the same cycle,
    /// and the remote holds the edit, whatever time the server gives it.
    ///
    /// The edit may change the size too (the scan read 5 bytes).
    #[tokio::test]
    async fn an_edit_during_an_upload_is_sent_again() {
        for stat_time in [
            StatTime::Fixed,
            StatTime::LocalFile,
            StatTime::LocalFilePlusOne,
        ] {
            for scanned in [&b"payload"[..], &b"12345"[..]] {
                let root = tempfile::tempdir().expect("local root");
                let file = root.path().join("f.txt");
                std::fs::write(&file, scanned).unwrap();
                stamp(&file, 1_700_000_000);
                let mut provider = StampingProvider {
                    edits_during_upload: 1,
                    stat_time,
                    ..Default::default()
                };
                let (_, next) = upload_then_next_cycle(&mut provider, root.path()).await;
                let case = format!("{stat_time:?}, {} bytes scanned", scanned.len());
                assert_eq!(provider.sent.len(), 2, "{case}");
                assert_eq!(
                    provider.sent[1], b"EDIT01!",
                    "the remote holds the edit ({case})"
                );
                assert_eq!(next, SyncStatus::Identical, "{case}");
            }
        }
    }

    /// Nit of the fifth verification: a same-size save that leaves the file's
    /// time where it was (within its tick, or put back) passes a check of
    /// size and time. The upload reads the file's change time too.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_edit_that_keeps_size_and_time_is_sent_again() {
        let root = tempfile::tempdir().expect("local root");
        let file = root.path().join("f.txt");
        std::fs::write(&file, b"payload").unwrap();
        stamp(&file, 1_700_000_000);
        let mut provider = StampingProvider {
            edits_during_upload: 1,
            edits_keep_time: true,
            ..Default::default()
        };
        upload_then_next_cycle(&mut provider, root.path()).await;
        assert_eq!(provider.sent.len(), 2, "the save was not seen");
        assert_eq!(provider.sent[1], b"EDIT01!");
    }

    /// A file that keeps changing while it goes up is sent a bounded number
    /// of times, then left: the next cycle reads a conflict, not a remote copy
    /// recorded as the synced state (which, on SFTP, reads identical).
    #[tokio::test]
    async fn a_file_that_keeps_changing_while_it_uploads_is_left_as_a_conflict() {
        for stat_time in [
            StatTime::Fixed,
            StatTime::LocalFile,
            StatTime::LocalFilePlusOne,
        ] {
            let root = tempfile::tempdir().expect("local root");
            let file = root.path().join("f.txt");
            std::fs::write(&file, b"payload").unwrap();
            stamp(&file, 1_700_000_000);
            let mut provider = StampingProvider {
                edits_during_upload: usize::MAX,
                stat_time,
                ..Default::default()
            };
            let (baseline, next) = upload_then_next_cycle(&mut provider, root.path()).await;
            assert_eq!(
                provider.sent.len(),
                3,
                "three sends, then it is left ({stat_time:?})"
            );
            assert_ne!(
                provider.sent.last().unwrap(),
                &std::fs::read(&file).unwrap(),
                "the remote still holds an older send ({stat_time:?})"
            );
            assert_eq!(
                baseline.get("f.txt").and_then(|entry| entry.modified),
                Some(DateTime::<Utc>::UNIX_EPOCH),
                "a time neither side has ({stat_time:?})"
            );
            assert_eq!(next, SyncStatus::Conflict, "{stat_time:?}");
        }
    }

    /// Minor 2 (verification of the sixth round): with the scan's time as the
    /// baseline, a burst of same-size edits right after the scan, and a
    /// server time within 2 s of it, the next cycle read identical over the
    /// last send. The baseline now names a time neither side has, and the
    /// cycle reports the file, after saving the baseline (a cycle with
    /// errors saves none, and the conflict would be lost with it).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_that_keeps_changing_is_reported_after_its_baseline_is_saved() {
        let _env = crate::test_env::lock();
        let data = tempfile::tempdir().unwrap();
        let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", data.path());
        let outcome = std::panic::catch_unwind(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(async {
                    let local = tempfile::tempdir().unwrap();
                    std::fs::write(local.path().join("f.txt"), b"payload").unwrap();
                    let config = CloudConfig {
                        enabled: true,
                        local_folder: local.path().to_path_buf(),
                        remote_folder: "/keeps-changing".into(),
                        sync_direction: CompareDirection::Bidirectional,
                        ..Default::default()
                    };
                    let mut provider = StampingProvider {
                        edits_during_upload: usize::MAX,
                        ..Default::default()
                    };
                    let svc = CloudService::new();
                    svc.init(config.clone()).await;
                    let result = svc
                        .perform_full_sync_with_provider(&mut provider)
                        .await
                        .unwrap();
                    assert_eq!(provider.sent.len(), 3);
                    assert_eq!(
                        result.errors,
                        vec![
                            "f.txt: it kept changing while it uploaded; the next cycle reads it as a conflict, asked about under PreferNewer or PreferRemote until one cycle runs under PreferLocal (sends the local copy) or KeepBoth"
                                .to_string()
                        ]
                    );
                    let baseline = svc.load_index(&config).expect("the baseline is saved");
                    assert_eq!(
                        baseline.files.get("f.txt").and_then(|entry| entry.modified),
                        Some(DateTime::<Utc>::UNIX_EPOCH)
                    );
                })
        });
        match prev_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    /// Minor 1 (verification of the sixth round): a save inside the tick of
    /// the file's timestamps moves none of them, so an upload reads its file
    /// only once it has been left alone for the quiet window (300 ms here),
    /// its change time included, and waits no longer than the bound.
    #[tokio::test]
    async fn an_upload_waits_for_its_file_to_be_left_alone() {
        let window = std::time::Duration::from_millis(300);
        let at_least = window - std::time::Duration::from_millis(50);
        let root = tempfile::tempdir().expect("local root");
        let file = root.path().join("f.txt");
        std::fs::write(&file, b"payload").unwrap();
        let mut local = fi(7, 1_700_000_000);
        local.path = file.to_string_lossy().into_owned();
        let uploaded = cmp(
            SyncStatus::LocalNewer,
            Some(local),
            Some(fi(3, 1)),
            true,
            false,
        );
        let mut config = cfg(
            CompareDirection::Bidirectional,
            false,
            ConflictStrategy::AskUser,
        );
        config.local_folder = root.path().to_path_buf();
        config.remote_folder = "/remote".to_string();
        let mut svc = CloudService::new();
        svc.send_quiet_window = window;
        let started = std::time::Instant::now();
        svc.process_comparison_with_provider(
            &mut StampingProvider::default(),
            &config,
            &uploaded,
            UpdatePolicy::default(),
        )
        .await
        .expect("the upload succeeds");
        assert!(
            started.elapsed() >= at_least,
            "a file written just now was sent after {:?}",
            started.elapsed()
        );

        // Left alone past the window: no wait. Tokio's clock is paused around
        // this one call, so it moves only if the call sleeps, and a loaded
        // runner cannot move it; the file's age is still read on the real
        // clock.
        std::fs::write(&file, b"payload").unwrap();
        tokio::time::sleep(window + std::time::Duration::from_millis(50)).await;
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        CloudService::wait_until_quiet(&file, window, started + SEND_QUIET_BOUND).await;
        assert_eq!(
            tokio::time::Instant::now(),
            started,
            "a file left alone past the window is read without a wait"
        );
        tokio::time::resume();

        // Written without pause: the bound ends the wait.
        std::fs::write(&file, b"payload").unwrap();
        let started = std::time::Instant::now();
        CloudService::wait_until_quiet(
            &file,
            std::time::Duration::from_secs(60),
            tokio::time::Instant::now() + window,
        )
        .await;
        let waited = started.elapsed();
        assert!(
            waited >= at_least && waited < std::time::Duration::from_secs(5),
            "{waited:?}"
        );

        // An old time put back on a file written just now: only the change
        // time says so.
        #[cfg(unix)]
        {
            tokio::time::sleep(window + std::time::Duration::from_millis(50)).await;
            std::fs::write(&file, b"payload").unwrap();
            stamp(&file, 1_700_000_000);
            let started = std::time::Instant::now();
            CloudService::wait_until_quiet(
                &file,
                window,
                tokio::time::Instant::now() + SEND_QUIET_BOUND,
            )
            .await;
            assert!(started.elapsed() >= at_least, "{:?}", started.elapsed());
        }
    }

    /// Nit of the verification of the final round, after #956: an FTP stat
    /// whose size could not be read reports 0 with a marker, and the check for
    /// another client's write read that 0 as a different size: no stamp, and a
    /// redundant download the next cycle. A size that says nothing is not
    /// compared.
    #[tokio::test]
    async fn an_unreadable_remote_size_is_not_read_as_another_write() {
        let root = tempfile::tempdir().expect("local root");
        let file = root.path().join("f.txt");
        std::fs::write(&file, b"payload").unwrap();
        stamp(&file, 1_700_000_000);
        let mut provider = StampingProvider {
            size_unreadable: true,
            ..Default::default()
        };
        let (baseline, _) = upload_then_next_cycle(&mut provider, root.path()).await;
        assert_eq!(
            baseline.get("f.txt").and_then(|entry| entry.modified),
            Some(server_time()),
            "the server's time, stamped on the local file"
        );
    }

    /// m1 (verification of 34bf4fdf): the prior index a cycle with errors
    /// adds its sentinels to was migrated when it was loaded, and the keys the
    /// migration could not vouch for live in `unverified_keys`, which is not
    /// saved: written back, they became trusted, and a file whose upload had
    /// failed read as already synced and was deleted locally the next cycle.
    /// They are left out, read as never synced.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_cycle_with_errors_does_not_trust_keys_a_migration_could_not_vouch_for() {
        let _env = crate::test_env::lock();
        let data = tempfile::tempdir().unwrap();
        let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", data.path());
        let outcome = std::panic::catch_unwind(|| {
            let entry = |size| SyncIndexEntry {
                size,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            };
            let prior = SyncIndex {
                profile_id: None,
                version: SYNC_INDEX_VERSION,
                last_sync: Utc::now(),
                local_path: "/l/unverified".to_string(),
                remote_path: "/unverified".to_string(),
                files: HashMap::from([
                    ("sub/b.txt".to_string(), entry(3)),
                    ("kept.txt".to_string(), entry(4)),
                ]),
                remote_spellings: Default::default(),
                cloud_receipts: Default::default(),
                cloud_remote_metadata: Default::default(),
                unverified_keys: std::collections::HashSet::from(["sub/b.txt".to_string()]),
                pending_recovery_keys: Default::default(),
                pending_recovery_tokens: Default::default(),
                target_identity: None,
                dav_folder: None,
                setup_id: None,
                withheld_keys: Default::default(),
                history_only_keys: Default::default(),
                read_seq: None,
                stored_date: None,
            };
            let svc = CloudService::new();
            svc.unsettled.lock().unwrap().push("f.txt".to_string());
            svc.save_unsettled_into(
                "/l/unverified",
                "/unverified",
                &[],
                Some(&prior),
                stored_date_of("/l/unverified", "/unverified"),
                None,
                None,
                &mut Vec::new(),
            );
            let saved = crate::sync::load_sync_index("/l/unverified", "/unverified")
                .unwrap()
                .expect("the sentinel is recorded");
            assert!(
                !saved.files.contains_key("sub/b.txt"),
                "a key the migration could not vouch for was saved as trusted"
            );
            assert!(saved.files.contains_key("kept.txt"));
            assert_eq!(
                saved.files.get("f.txt").and_then(|entry| entry.modified),
                Some(UNSETTLED_BASELINE)
            );
        });
        match prev_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    /// F1 (verification of the final round): a time ahead of the clock was
    /// left out, so a file whose only times were a little ahead was never
    /// waited for. FAT rounds the last write up to its 2 s field, and a
    /// share's clock can run ahead (its change time comes from the server
    /// too): two same-size saves a second apart both read 12 s, and the
    /// second one was recorded as synced. Up to 2 s ahead is a change now;
    /// further ahead says nothing about the last write.
    #[test]
    fn a_time_just_ahead_of_the_clock_reads_as_a_change_now() {
        let now = std::time::SystemTime::now();
        let ahead = |secs| Some(now + std::time::Duration::from_secs(secs));
        let behind = |secs| Some(now - std::time::Duration::from_secs(secs));
        assert_eq!(
            CloudService::quiet_age(now, [ahead(1), ahead(2)]),
            Some(std::time::Duration::ZERO)
        );
        assert_eq!(
            CloudService::quiet_age(now, [behind(5), ahead(1)]),
            Some(std::time::Duration::ZERO)
        );
        assert_eq!(CloudService::quiet_age(now, [ahead(60), None]), None);
        assert_eq!(
            CloudService::quiet_age(now, [behind(5), ahead(60)]),
            Some(std::time::Duration::from_secs(5))
        );
    }

    /// F4 (verification of the final round): a file written without pause
    /// (a log, a database, a disk image) waited the whole bound before each
    /// of its three sends, in series, and held up every file after it. The
    /// bound is the file's, once per cycle. The clock is paused so the
    /// waits are measured, not the runner's load.
    #[tokio::test(start_paused = true)]
    async fn a_file_written_without_pause_waits_the_bound_once() {
        let root = tempfile::tempdir().expect("local root");
        let file = root.path().join("f.txt");
        std::fs::write(&file, b"payload").unwrap();
        let mut local = fi(7, 1_700_000_000);
        local.path = file.to_string_lossy().into_owned();
        let uploaded = cmp(
            SyncStatus::LocalNewer,
            Some(local),
            Some(fi(3, 1)),
            true,
            false,
        );
        let mut config = cfg(
            CompareDirection::Bidirectional,
            false,
            ConflictStrategy::AskUser,
        );
        config.local_folder = root.path().to_path_buf();
        config.remote_folder = "/remote".to_string();
        let mut svc = CloudService::new();
        svc.send_quiet_window = std::time::Duration::from_secs(60);
        svc.send_quiet_bound = std::time::Duration::from_millis(300);
        let mut provider = StampingProvider {
            edits_during_upload: usize::MAX,
            ..Default::default()
        };
        let started = tokio::time::Instant::now();
        svc.process_comparison_with_provider(
            &mut provider,
            &config,
            &uploaded,
            UpdatePolicy::default(),
        )
        .await
        .expect("the upload succeeds");
        let took = started.elapsed();
        assert_eq!(provider.sent.len(), 3);
        assert!(
            took >= std::time::Duration::from_millis(300)
                && took < std::time::Duration::from_millis(600),
            "three sends of a file written without pause waited {took:?}"
        );
    }

    /// F3 (verification of the final round): a cycle in which another file
    /// failed saved no index, so the sentinel of a file that kept changing
    /// was lost and the next cycle read the partial send as the newer copy.
    /// A cycle with errors still records the sentinels, and only them.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_cycle_with_errors_keeps_the_sentinel_of_a_file_that_kept_changing() {
        let _env = crate::test_env::lock();
        let data = tempfile::tempdir().unwrap();
        let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", data.path());
        let outcome = std::panic::catch_unwind(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(async {
                    let local = tempfile::tempdir().unwrap();
                    std::fs::write(local.path().join("f.txt"), b"payload").unwrap();
                    std::fs::write(local.path().join("refused.txt"), b"refused").unwrap();
                    let config = CloudConfig {
                        enabled: true,
                        local_folder: local.path().to_path_buf(),
                        remote_folder: "/with-errors".into(),
                        sync_direction: CompareDirection::Bidirectional,
                        ..Default::default()
                    };
                    let mut provider = StampingProvider {
                        edits_during_upload: usize::MAX,
                        refused: Some("refused.txt"),
                        ..Default::default()
                    };
                    let svc = CloudService::new();
                    svc.init(config.clone()).await;
                    let result = svc
                        .perform_full_sync_with_provider(&mut provider)
                        .await
                        .unwrap();
                    assert_eq!(result.errors.len(), 2, "{:?}", result.errors);
                    let baseline = svc.load_index(&config).expect("the sentinel is recorded");
                    assert_eq!(
                        baseline.files.get("f.txt").and_then(|entry| entry.modified),
                        Some(DateTime::<Utc>::UNIX_EPOCH)
                    );
                    assert!(
                        !baseline.files.contains_key("refused.txt"),
                        "a cycle with errors advanced another file's baseline"
                    );
                })
        });
        match prev_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    /// Major of the sixth verification: an overlay that reports the size on
    /// the wire (AeroCompress, a legacy AeroCrypt: 13 bytes of header at
    /// least) never gives back the size sent, and the check for another
    /// client's write fired on every upload through it: no stamp, and the
    /// remote read as changed the next cycle (a download, and a conflict for
    /// an edit made meanwhile). The check is left to exact-size providers,
    /// as the comparison leaves sizes to them.
    #[tokio::test]
    async fn an_upload_through_an_overlay_that_reports_the_size_on_the_wire_is_in_sync() {
        let root = tempfile::tempdir().expect("local root");
        let file = root.path().join("f.txt");
        std::fs::write(&file, b"payload").unwrap();
        stamp(&file, 1_700_000_000);
        let mut provider = StampingProvider {
            inexact_size: true,
            stat_size: Some(7 + 13),
            ..Default::default()
        };
        let (_, next) = upload_then_next_cycle(&mut provider, root.path()).await;
        assert_eq!(next, SyncStatus::Identical);
    }

    /// m1 (verification of the fourth round): a save made while the remote
    /// is read after the upload is caught before the stamp, and sent again.
    #[tokio::test]
    async fn an_edit_while_the_remote_is_read_is_sent_again() {
        let root = tempfile::tempdir().expect("local root");
        let file = root.path().join("f.txt");
        std::fs::write(&file, b"payload").unwrap();
        stamp(&file, 1_700_000_000);
        let mut provider = StampingProvider {
            edit_during_stat: Some(file.clone()),
            ..Default::default()
        };
        let (_, next) = upload_then_next_cycle(&mut provider, root.path()).await;
        assert_eq!(provider.sent.len(), 2);
        assert_eq!(provider.sent[1], b"EDITED!", "the remote holds the edit");
        assert_eq!(next, SyncStatus::Identical);
    }

    /// Minor 3 (verification of the fifth round): another client's write
    /// between the end of the upload and the stat is not the synced state.
    /// The stat's size is not the size sent: the local file is not stamped
    /// with that write's time, and the next cycle reads the remote as changed.
    #[tokio::test]
    async fn a_remote_written_right_after_the_upload_is_read_as_changed() {
        let root = tempfile::tempdir().expect("local root");
        let file = root.path().join("f.txt");
        std::fs::write(&file, b"payload").unwrap();
        stamp(&file, 1_700_000_000);
        let mut provider = StampingProvider {
            stat_size: Some(9),
            ..Default::default()
        };
        let (baseline, next) = upload_then_next_cycle(&mut provider, root.path()).await;
        assert_eq!(
            std::fs::metadata(&file).unwrap().modified().unwrap(),
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000),
            "the local file keeps its own time"
        );
        let entry = baseline.get("f.txt").expect("the upload is recorded");
        assert_eq!(
            (entry.size, entry.modified),
            (7, DateTime::<Utc>::from_timestamp(1_700_000_000, 0)),
            "what was sent"
        );
        assert_eq!(next, SyncStatus::RemoteNewer);
    }

    /// Through the provider executor: an upload is stamped with the server's
    /// time, the time is noted as the transfer ends, and the baseline records
    /// it even when the file is edited before the cycle is over.
    #[tokio::test]
    async fn an_upload_through_the_provider_path_records_the_stamp() {
        let root = tempfile::tempdir().expect("local root");
        let file = root.path().join("f.txt");
        std::fs::write(&file, b"payload").unwrap();
        stamp(&file, 1_700_000_000);
        let mut local = fi(7, 1_700_000_000);
        local.path = file.to_string_lossy().into_owned();
        let uploaded = cmp(
            SyncStatus::LocalNewer,
            Some(local),
            Some(fi(3, 1)),
            true,
            false,
        );
        let mut config = cfg(
            CompareDirection::Bidirectional,
            false,
            ConflictStrategy::AskUser,
        );
        config.local_folder = root.path().to_path_buf();
        config.remote_folder = "/remote".to_string();
        let svc = CloudService::new();
        let action = svc
            .process_comparison_with_provider(
                &mut StampingProvider::default(),
                &config,
                &uploaded,
                UpdatePolicy::default(),
            )
            .await
            .expect("the upload succeeds");
        assert!(matches!(action, SyncAction::Upload));
        stamp(&file, 1_900_000_000);
        let files = svc.post_sync_baseline(&[uploaded], &config, None, UpdatePolicy::default());
        let server_time =
            chrono::NaiveDateTime::parse_from_str("2027-01-15 08:00:00", "%Y-%m-%d %H:%M:%S")
                .unwrap()
                .and_utc();
        assert_eq!(
            files.get("f.txt").and_then(|entry| entry.modified),
            Some(server_time),
            "the server's time, stamped on the local file after the upload"
        );
    }

    /// The size-only window is stated once per folder pair and process, not
    /// every cycle of a folder synced every minute.
    #[test]
    fn a_size_only_window_is_noticed_once_per_pair() {
        let pair = || "/l/notice-once\u{0}/r/notice-once".to_string();
        assert!(first_size_only_notice(pair()));
        assert!(!first_size_only_notice(pair()));
        assert!(first_size_only_notice("/l/other\u{0}/r/other".to_string()));
    }

    #[test]
    fn kept_directory_is_tracked() {
        let entry = CloudService::baseline_entry_for(
            &SyncAction::Skip,
            CompareDirection::Bidirectional,
            None,
            None,
            true,
        )
        .unwrap();
        assert!(entry.is_dir);
    }

    // ---- resolve_action: executor / baseline consistency ----

    // Finding 4: in a directional folder a Conflict must follow the configured
    // conflict strategy (AskUser here), NOT decide_sync_action's "local wins".
    #[test]
    fn resolve_action_conflict_uses_strategy_not_directional_upload() {
        let svc = CloudService::new();
        let c = cmp(
            SyncStatus::Conflict,
            Some(fi(1, 1)),
            Some(fi(2, 2)),
            true,
            false,
        );
        let config = cfg(
            CompareDirection::LocalToRemote,
            true,
            ConflictStrategy::AskUser,
        );
        assert_eq!(
            svc.resolve_action(&config, &c, UpdatePolicy::default()),
            SyncAction::AskUser
        );
    }

    // Finding 5: a directory that would be delete-propagated is downgraded to
    // Skip so it is neither executed nor counted as a delete.
    #[test]
    fn resolve_action_directory_delete_downgraded_to_skip() {
        let svc = CloudService::new();
        let c = cmp(SyncStatus::RemoteOnly, None, Some(dir_info()), true, true);
        let config = cfg(
            CompareDirection::Bidirectional,
            true,
            ConflictStrategy::AskUser,
        );
        assert_eq!(
            svc.resolve_action(&config, &c, UpdatePolicy::default()),
            SyncAction::Skip
        );
    }

    #[test]
    fn resolve_action_file_delete_still_propagates() {
        let svc = CloudService::new();
        let c = cmp(SyncStatus::RemoteOnly, None, Some(fi(5, 5)), true, false);
        let config = cfg(
            CompareDirection::Bidirectional,
            true,
            ConflictStrategy::AskUser,
        );
        assert_eq!(
            svc.resolve_action(&config, &c, UpdatePolicy::default()),
            SyncAction::DeleteRemote
        );
    }

    /// G111 aftermath: a remote object whose name holds a literal backslash
    /// (what the pre-fix scanner uploaded to a Unix server) is neither
    /// downloaded, which would overwrite the nested file it aliases on Windows,
    /// nor deleted, whether or not it is in the baseline. Every direction, and
    /// mirror mode included.
    #[test]
    #[cfg(windows)]
    fn a_remote_name_with_a_backslash_is_left_alone_on_windows() {
        let svc = CloudService::new();
        for direction in [
            CompareDirection::Bidirectional,
            CompareDirection::RemoteToLocal,
            CompareDirection::LocalToRemote,
        ] {
            for previously_synced in [false, true] {
                let mut c = cmp(
                    SyncStatus::RemoteOnly,
                    None,
                    Some(fi(5, 5)),
                    previously_synced,
                    false,
                );
                c.relative_path = "sub\\b.txt".to_string();
                let config = cfg(direction, false, ConflictStrategy::AskUser);
                assert_eq!(
                    svc.resolve_action(&config, &c, UpdatePolicy::default()),
                    SyncAction::Skip,
                    "{direction:?}, previously_synced={previously_synced}"
                );
            }
        }
    }

    // ---- delete_safety_trips: mass-wipe guard ----

    #[test]
    fn safety_trips_on_empty_side_and_mass_delete_but_not_normal() {
        // Whole side empty with a prior baseline -> trip.
        assert!(CloudService::delete_safety_trips(
            20, 20, true, false, 0, false
        ));
        // More than half of a >= floor baseline pending delete -> trip.
        assert!(CloudService::delete_safety_trips(
            20, 20, false, false, 11, false
        ));
        // A few deletes out of many -> no trip.
        assert!(!CloudService::delete_safety_trips(
            20, 20, false, false, 3, false
        ));
        // Tiny folder below the floor deleting most -> no trip (deliberate).
        assert!(!CloudService::delete_safety_trips(
            3, 3, false, false, 3, false
        ));
        // No prior baseline (first sync) -> never trip.
        assert!(!CloudService::delete_safety_trips(
            0, 0, true, true, 0, false
        ));
    }

    #[test]
    fn safety_trips_on_incomplete_scan_regardless_of_counts() {
        // An incomplete scan makes every count a lie: the files the scanner
        // could not see are indistinguishable from files the user deleted. Trip
        // even when the counts look perfectly benign (a single delete out of a
        // healthy baseline, neither side empty). (CLAUDE-AV-B3-11)
        assert!(CloudService::delete_safety_trips(
            20, 20, false, false, 1, true
        ));
        // Same shape WITHOUT the incomplete flag stays a normal, allowed delete:
        // proves the trip comes from completeness, not from the counts.
        assert!(!CloudService::delete_safety_trips(
            20, 20, false, false, 1, false
        ));
        // Below the mass-delete floor too: the floor must not excuse a blind scan.
        assert!(CloudService::delete_safety_trips(
            3, 3, false, false, 1, true
        ));
        // Nor does a baseline that is mostly withheld, whatever it can delete.
        assert!(CloudService::delete_safety_trips(
            40, 2, false, false, 1, true
        ));
        // No prior baseline still wins: nothing was ever baselined, so there is
        // nothing to delete and nothing to protect.
        assert!(!CloudService::delete_safety_trips(
            0, 0, false, false, 0, true
        ));
    }

    /// Codex L2 3536: the full AeroCloud scan, and the probe that looks for a
    /// real source file before a delete, leave a download's private stage
    /// folder out at any depth, as the incremental scan and the watchers do.
    /// No exclude is configured.
    #[tokio::test]
    async fn the_full_scan_and_the_source_probe_skip_a_download_stage_folder() {
        let root = tempfile::tempdir().unwrap();
        let stage = root.path().join("album").join(".aeroftp-fallback-dl-Ab12");
        std::fs::create_dir_all(stage.join("nested")).unwrap();
        std::fs::write(stage.join("photo.jpg"), b"staged").unwrap();
        std::fs::write(stage.join("nested").join("deep.jpg"), b"staged").unwrap();
        let config = CloudConfig {
            local_folder: root.path().to_path_buf(),
            exclude_patterns: Vec::new(),
            ..Default::default()
        };
        assert!(
            !CloudService::local_source_has_syncable_file(&config).unwrap(),
            "a staged file is no source"
        );

        std::fs::write(root.path().join("album").join("photo.jpg"), b"published").unwrap();
        let (files, complete) = CloudService::new()
            .scan_local_folder(&config)
            .await
            .unwrap();
        assert!(complete);
        assert!(files.contains_key("album/photo.jpg"), "{:?}", files.keys());
        assert!(
            files.keys().all(|key| !key.contains(".aeroftp-")),
            "{:?}",
            files.keys()
        );
        assert!(CloudService::local_source_has_syncable_file(&config).unwrap());
    }

    // ---- CLAUDE-AV-B3-16: local scan completeness ----

    #[cfg(unix)]
    #[tokio::test]
    async fn literal_unix_paths_scan_reaches_an_escaped_reincluded_child() {
        let root = tempfile::tempdir().unwrap();
        for folder in [r"dir\name", "dir/name"] {
            std::fs::create_dir_all(root.path().join(folder)).unwrap();
            for file in ["keep.txt", "drop.txt"] {
                std::fs::write(root.path().join(folder).join(file), file).unwrap();
            }
        }
        std::fs::write(
            root.path().join(".aeroignore"),
            "/dir\\\\name/\n!/dir\\\\name/keep.txt\n",
        )
        .unwrap();
        let config = CloudConfig {
            local_folder: root.path().to_path_buf(),
            exclude_patterns: vec!["**".into()],
            ..Default::default()
        };
        let (files, complete) = CloudService::new()
            .scan_local_folder(&config)
            .await
            .unwrap();
        assert!(complete);
        assert_eq!(files.len(), 1, "{:?}", files.keys());
        assert!(files.contains_key(r"dir\name/keep.txt"));
    }

    #[cfg(unix)]
    struct ModeReset<'a>(&'a std::path::Path);

    #[cfg(unix)]
    impl Drop for ModeReset<'_> {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o755));
        }
    }

    /// Whether a folder without permissions refuses a look inside. Not to root,
    /// which reads it anyway: a test that closes one has nothing to see there.
    #[cfg(target_os = "linux")]
    pub(crate) fn a_folder_can_be_closed() -> bool {
        use std::os::unix::fs::PermissionsExt;
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("file");
        std::fs::write(&file, "x").unwrap();
        let _restore = ModeReset(folder.path());
        std::fs::set_permissions(folder.path(), std::fs::Permissions::from_mode(0o000)).unwrap();
        let closed = std::fs::metadata(&file).is_err();
        if !closed {
            eprintln!("running as root: chmod cannot close a folder, skipping");
        }
        closed
    }

    /// An escaped anchored negation used to make `may_reinclude_below` true
    /// for every excluded directory, so a scan entered trees that cannot
    /// match. An unreadable unrelated directory is the proof: entering it
    /// fails the scan, skipping it leaves the scan successful.
    #[cfg(unix)]
    #[tokio::test]
    async fn literal_unix_paths_escaped_negation_does_not_enter_unrelated_trees() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let literal = root.path().join(r"dir\name");
        std::fs::create_dir_all(&literal).unwrap();
        std::fs::write(literal.join("keep.txt"), "keep").unwrap();
        let other = root.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("secret.txt"), "secret").unwrap();
        std::fs::write(
            root.path().join(".aeroignore"),
            "/dir\\\\name/\n!/dir\\\\name/keep.txt\n",
        )
        .unwrap();
        let _restore = ModeReset(&other);
        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(
            std::fs::read_dir(&other).is_err(),
            "mode 000 must be unreadable or this test cannot see an unwanted walk"
        );
        let config = CloudConfig {
            local_folder: root.path().to_path_buf(),
            exclude_patterns: vec!["**".into()],
            ..Default::default()
        };
        let (files, complete) = CloudService::new()
            .scan_local_folder(&config)
            .await
            .expect("an unrelated unreadable tree must not be entered");
        assert!(complete);
        assert_eq!(files.len(), 1, "{:?}", files.keys());
        assert!(files.contains_key(r"dir\name/keep.txt"));
    }

    /// A wildcard negation is still allowed to match below any excluded
    /// directory. The same unreadable tree must therefore be entered.
    #[cfg(unix)]
    #[tokio::test]
    async fn literal_unix_paths_wildcard_negation_still_enters_excluded_trees() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let other = root.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("secret.txt"), "secret").unwrap();
        std::fs::write(root.path().join(".aeroignore"), "!/dir\\\\name/*.txt\n").unwrap();
        let _restore = ModeReset(&other);
        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o000)).unwrap();
        let config = CloudConfig {
            local_folder: root.path().to_path_buf(),
            exclude_patterns: vec!["**".into()],
            ..Default::default()
        };
        let scanned = CloudService::new().scan_local_folder(&config).await;
        assert!(
            scanned.is_err(),
            "a wildcard negation must still enter the excluded tree, got {scanned:?}"
        );
    }

    #[tokio::test]
    async fn local_scan_complete_on_clean_readable_tree() {
        // A fully readable tree must stay complete: the new completeness flag
        // must not change delete behaviour for clean full local scans.
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("a.txt"), b"a").expect("write a");
        std::fs::create_dir(dir.path().join("sub")).expect("mkdir");
        std::fs::write(dir.path().join("sub/b.txt"), b"b").expect("write b");

        let svc = CloudService::new();
        let config = CloudConfig {
            local_folder: dir.path().to_path_buf(),
            ..Default::default()
        };
        let (files, complete) = svc
            .scan_local_folder(&config)
            .await
            .expect("scan should succeed");

        assert!(complete, "a clean readable tree is a complete local scan");
        assert!(files.contains_key("a.txt"));
        assert!(files.contains_key("sub/b.txt"));
        // G111: the key shape is the contract, not an implementation detail.
        //
        // Asserted only on Windows, and against the filesystem rather than
        // against the code: a backslash cannot appear in a Windows file name,
        // so "no key carries one" is true by construction and stays red if
        // `normalize_relative_key` is ever reduced to the identity. The first
        // version of this check read `*k == normalize_relative_key(k)`, which
        // compared the function under test with itself and would have survived
        // exactly that mutation. Off Windows there is nothing to state: the
        // native separator is already `/`, and a backslash there is a legal
        // character that this scanner must not touch.
        #[cfg(windows)]
        assert!(
            files.keys().all(|k| !k.contains('\\')),
            "scan keys must not carry the native separator, got {:?}",
            files.keys().collect::<Vec<_>>()
        );
        // Call-site wiring: both sides complete must NOT trip on a single delete.
        let local_complete = complete;
        let remote_complete = true;
        assert!(!CloudService::delete_safety_trips(
            20,
            20,
            false,
            false,
            1,
            !remote_complete || !local_complete,
        ));
    }

    /// G111, the defect itself rather than the shape of the key.
    ///
    /// `build_comparison_results_with_index` unions the two key sets verbatim,
    /// so if the local scan keeps the platform separator the same file arrives
    /// twice: once as `sub\b.txt` (local only, an upload) and once as
    /// `sub/b.txt` (remote only, a download). Asserting on the union is what
    /// pins the bug; asserting on the key alone only pins its spelling.
    #[tokio::test]
    async fn a_nested_file_meets_its_remote_twin_as_a_single_comparison() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("sub")).expect("mkdir");
        std::fs::write(dir.path().join("sub/b.txt"), b"b").expect("write b");

        let svc = CloudService::new();
        let config = CloudConfig {
            local_folder: dir.path().to_path_buf(),
            ..Default::default()
        };
        let (local_files, _complete) = svc
            .scan_local_folder(&config)
            .await
            .expect("scan should succeed");

        // What every remote scanner produces: keys joined with `/`.
        let mut remote_files: HashMap<String, FileInfo> = HashMap::new();
        remote_files.insert("sub/b.txt".to_string(), fi(1, 1_700_000_000));

        let comparisons = build_comparison_results_with_index(
            local_files,
            remote_files,
            &CompareOptions::default(),
            None,
        );

        let nested: Vec<&String> = comparisons
            .iter()
            .map(|c| &c.relative_path)
            .filter(|p| p.ends_with("b.txt"))
            .collect();
        assert_eq!(
            nested.len(),
            1,
            "one file on both sides must compare once, got {:?}",
            nested
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn local_scan_reports_incomplete_when_entry_unstattable() {
        // Classic Unix: directory mode r-- (0o400) lets readdir list names, but
        // path resolution for lstat/symlink_metadata needs search (x). That is
        // exactly the pre-fix silent-drop path: the entry vanishes from the map
        // and a baselined remote file would read as RemoteOnly / DeleteRemote.
        // (CLAUDE-AV-B3-16)
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("secret.txt"), b"x").expect("write");

        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o400))
            .expect("chmod r--");

        let svc = CloudService::new();
        let config = CloudConfig {
            local_folder: dir.path().to_path_buf(),
            ..Default::default()
        };
        let result = svc.scan_local_folder(&config).await;

        // Always restore so TempDir cleanup can remove the tree.
        let _ = std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700));

        let (files, complete) = result.expect("scan should not hard-error");
        assert!(
            !complete,
            "an unstattable local entry must mark the scan incomplete"
        );
        assert!(
            !files.contains_key("secret.txt"),
            "unstattable entry stays out of the map (no fake FileInfo)"
        );
        // Call-site equivalent: !remote_complete || !local_complete with remote
        // clean and local incomplete must trip the gate (benign counts).
        let local_complete = complete;
        let remote_complete = true;
        assert!(CloudService::delete_safety_trips(
            20,
            20,
            false,
            false,
            1,
            !remote_complete || !local_complete,
        ));
    }

    #[tokio::test]
    async fn local_scan_absent_root_is_complete_empty_map() {
        // Pre-existing contract: a not-yet-created local folder is a complete
        // empty listing (first-run path). Delete safety still trips via the
        // local_empty count path when a prior baseline exists; do not reclassify
        // as scan_incomplete. (CLAUDE-AV-B3-16)
        let dir = tempfile::tempdir().expect("tempdir");
        let gone = dir.path().join("never-existed");

        let svc = CloudService::new();
        let config = CloudConfig {
            local_folder: gone,
            ..Default::default()
        };
        let (files, complete) = svc
            .scan_local_folder(&config)
            .await
            .expect("absent root is Ok");

        assert!(files.is_empty());
        assert!(
            complete,
            "absent local root stays a complete empty map (empty-side gate covers it)"
        );
    }

    // ---- a path gone from both sides leaves the baseline ----

    /// A remote folder held in memory, listed in full (an authoritative
    /// listing). Listing `broken` fails, which leaves the scan incomplete.
    #[derive(Default)]
    struct MemoryProvider {
        cwd: String,
        /// Absolute path -> (content, time).
        stored: HashMap<String, (Vec<u8>, String)>,
        broken: Option<String>,
        list_time: Option<String>,
        list_time_overrides: HashMap<String, String>,
        fail_download_path: Option<String>,
        remove_local_siblings_on_failed_download: bool,
        fail_upload: bool,
        fail_upload_path: Option<String>,
        fail_stat_path: Option<String>,
        stat_calls: Vec<String>,
        scan_floor: Option<Duration>,
        /// The login folder the provider recorded at connect, as FTP keeps
        /// the post-login `PWD`.
        login_folder: Option<String>,
        /// `None` answers SFTP; `Some(Ftp)` exercises the FTP rule that a
        /// missing login folder fails closed instead of a `cd("~")`.
        kind: Option<crate::providers::ProviderType>,
        on_before_download: Option<Arc<dyn Fn() + Send + Sync>>,
        on_after_download: Option<Arc<dyn Fn() + Send + Sync>>,
        on_after_upload: Option<Arc<dyn Fn() + Send + Sync>>,
    }

    impl MemoryProvider {
        /// A file another device put on the remote.
        fn put(&mut self, path: &str, content: &[u8]) {
            self.stored.insert(
                path.to_string(),
                (content.to_vec(), Utc::now().to_rfc3339()),
            );
        }

        fn put_at(&mut self, path: &str, content: &[u8], modified: chrono::DateTime<Utc>) {
            self.stored
                .insert(path.to_string(), (content.to_vec(), modified.to_rfc3339()));
        }

        fn entry(&self, path: &str) -> Option<ProviderRemoteEntry> {
            let (content, time) = self.stored.get(path)?;
            let name = path.rsplit('/').next().unwrap_or(path).to_string();
            let mut entry = ProviderRemoteEntry::file(name, path.to_string(), content.len() as u64);
            entry.modified = Some(time.clone());
            Some(entry)
        }
    }

    #[async_trait::async_trait]
    impl StorageProvider for MemoryProvider {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn provider_type(&self) -> crate::providers::ProviderType {
            self.kind.unwrap_or(crate::providers::ProviderType::Sftp)
        }
        fn login_folder_hint(&self) -> Option<String> {
            self.login_folder.clone()
        }
        fn display_name(&self) -> String {
            "memory".to_string()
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
            if self.broken.as_deref() == Some(self.cwd.as_str()) {
                return Err(ProviderError::Other("listing failed".to_string()));
            }
            let prefix = format!("{}/", self.cwd);
            let mut folders = std::collections::BTreeSet::new();
            let mut out = Vec::new();
            for path in self.stored.keys() {
                let Some(rest) = path.strip_prefix(&prefix) else {
                    continue;
                };
                match rest.split_once('/') {
                    Some((folder, _)) => {
                        folders.insert(folder.to_string());
                    }
                    None => {
                        if let Some(mut entry) = self.entry(path) {
                            if let Some(time) = self
                                .list_time_overrides
                                .get(path)
                                .or(self.list_time.as_ref())
                            {
                                entry.modified = Some(time.clone());
                            }
                            out.push(entry);
                        }
                    }
                }
            }
            out.extend(folders.into_iter().map(|folder| {
                let path = format!("{prefix}{folder}");
                ProviderRemoteEntry::directory(folder, path)
            }));
            Ok(out)
        }
        async fn pwd(&mut self) -> Result<String, ProviderError> {
            Ok(self.cwd.clone())
        }
        async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
            self.cwd = path.trim_end_matches('/').to_string();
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
            if self.fail_download_path.as_deref() == Some(remote_path) {
                if self.remove_local_siblings_on_failed_download {
                    // The folder of the destination, not the private one
                    // the download goes through.
                    let parent = std::path::Path::new(local_path)
                        .parent()
                        .and_then(std::path::Path::parent);
                    if let Some(parent) = parent {
                        if let Ok(entries) = std::fs::read_dir(parent) {
                            for entry in entries.flatten() {
                                let _ = std::fs::remove_file(entry.path());
                            }
                        }
                    }
                }
                return Err(ProviderError::Other("fixture download refused".into()));
            }
            if let Some(hook) = &self.on_before_download {
                hook();
            }
            let (content, _) = self
                .stored
                .get(remote_path)
                .ok_or_else(|| ProviderError::NotFound(remote_path.to_string()))?;
            // As the writers of the real providers do.
            if let Some(parent) = std::path::Path::new(local_path).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let res = std::fs::write(local_path, content)
                .map_err(|e| ProviderError::Other(e.to_string()));
            if let Some(hook) = &self.on_after_download {
                hook();
            }
            res
        }
        async fn download_to_bytes(&mut self, remote_path: &str) -> Result<Vec<u8>, ProviderError> {
            self.stored
                .get(remote_path)
                .map(|(content, _)| content.clone())
                .ok_or_else(|| ProviderError::NotFound(remote_path.to_string()))
        }
        async fn upload(
            &mut self,
            local_path: &str,
            remote_path: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            if self.fail_upload || self.fail_upload_path.as_deref() == Some(remote_path) {
                return Err(ProviderError::Other("fixture upload refused".into()));
            }
            let content =
                std::fs::read(local_path).map_err(|e| ProviderError::Other(e.to_string()))?;
            let time: DateTime<Utc> = std::fs::metadata(local_path)
                .and_then(|meta| meta.modified())
                .map_err(|e| ProviderError::Other(e.to_string()))?
                .into();
            self.stored
                .insert(remote_path.to_string(), (content, time.to_rfc3339()));
            if let Some(hook) = &self.on_after_upload {
                hook();
            }
            Ok(())
        }
        async fn mkdir(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
            self.stored
                .remove(path)
                .map(|_| ())
                .ok_or_else(|| ProviderError::NotFound(path.to_string()))
        }
        async fn rmdir(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rmdir_recursive(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rename(&mut self, _from: &str, _to: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("rename".to_string()))
        }
        async fn stat(&mut self, path: &str) -> Result<ProviderRemoteEntry, ProviderError> {
            self.stat_calls.push(path.to_string());
            if self.fail_stat_path.as_deref() == Some(path) {
                return Err(ProviderError::Other("fixture stat unavailable".into()));
            }
            self.entry(path)
                .ok_or_else(|| ProviderError::NotFound(path.to_string()))
        }
        async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
            self.stored
                .get(path)
                .map(|(content, _)| content.len() as u64)
                .ok_or_else(|| ProviderError::NotFound(path.to_string()))
        }
        async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
            Ok(self.stored.contains_key(path))
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("memory".to_string())
        }
        fn min_full_scan_interval(&self) -> Option<Duration> {
            self.scan_floor
        }
    }

    /// Run `body` with the sync index under a scratch `XDG_CONFIG_HOME`, which
    /// moves the AeroFTP data root on Linux only. Synchronous, so the shared
    /// environment lock (a std mutex) is never held across an `.await`.
    #[cfg(target_os = "linux")]
    fn with_scratch_index(body: impl std::future::Future<Output = ()>) {
        let _env = crate::test_env::lock();
        let data = tempfile::tempdir().unwrap();
        let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", data.path());
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(body)
        }));
        match prev_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn manual_sync_records_the_connected_providers_scan_floor() {
        with_scratch_index(async {
            let local = tempfile::tempdir().unwrap();
            let floor = Duration::from_secs(30 * 60);
            let config = CloudConfig {
                enabled: true,
                local_folder: local.path().into(),
                remote_folder: "/manual-scan-traits".into(),
                sync_direction: CompareDirection::Bidirectional,
                ..Default::default()
            };
            let key = crate::cloud_scan_schedule::pair_key(&config);
            let start = std::time::Instant::now();
            crate::cloud_scan_schedule::ledger().record_full_scan(&key, start);
            let opened = ConnectedCloudProvider {
                provider: Box::new(MemoryProvider {
                    scan_floor: Some(floor),
                    ..Default::default()
                }),
                identity: None,
                endpoint: None,
                account: None,
                saved_folder: None,
                dav_folder: None,
            };
            sync_opened_config(config, opened, None, true, None)
                .await
                .unwrap();
            let five_minutes = Duration::from_secs(5 * 60);
            assert!(
                !crate::cloud_scan_schedule::ledger().scheduled_full_scan_due(
                    &key,
                    start + five_minutes,
                    five_minutes,
                )
            );
            assert!(
                crate::cloud_scan_schedule::ledger().scheduled_full_scan_due(
                    &key,
                    start + floor,
                    five_minutes,
                )
            );
        });
    }

    /// A `~/...` remote folder is placed under the login folder on the first
    /// connect and the absolute value persisted: the pair whose local folder
    /// matches moves, an homonymous pair on another machine keeps its `~`
    /// form until its own connect places it.
    #[test]
    #[cfg(target_os = "linux")]
    fn anchor_places_a_login_relative_remote_folder_and_persists_the_pair() {
        with_scratch_index(async {
            let local_a = std::path::PathBuf::from("/sync/a");
            let local_b = std::path::PathBuf::from("/sync/b");
            let pair_for = |local: &std::path::Path| {
                crate::cloud_pairs::CloudPathPair::from_legacy(&CloudConfig {
                    enabled: true,
                    local_folder: local.to_path_buf(),
                    remote_folder: "~/docs".to_string(),
                    server_profile: "nas".to_string(),
                    protocol_type: "sftp".to_string(),
                    ..Default::default()
                })
            };
            cloud_pairs::with_cloud_pairs_mut(|pairs| {
                pairs.pairs = vec![pair_for(&local_a), pair_for(&local_b)];
                Ok(())
            })
            .unwrap();
            // The legacy single config resolves the same way.
            cloud_config::with_cloud_config_mut(|stored| {
                stored.remote_folder = "~/docs".to_string();
                stored.server_profile = "nas".to_string();
                stored.local_folder = local_a.clone();
                Ok(())
            })
            .unwrap();

            let config = CloudConfig {
                enabled: true,
                local_folder: local_a.clone(),
                remote_folder: "~/docs".to_string(),
                server_profile: "nas".to_string(),
                protocol_type: "sftp".to_string(),
                ..Default::default()
            };
            let mut provider = MemoryProvider {
                login_folder: Some("/home/u".to_string()),
                ..Default::default()
            };
            let placed = anchor_login_relative_remote_folder(
                &mut provider,
                &config,
                &resolved_as("p"),
                None,
                None,
            )
            .await
            .unwrap();
            assert_eq!(placed.as_deref(), Some("/home/u/docs"));

            let pairs = cloud_pairs::load_cloud_pairs_config();
            assert_eq!(pairs.pairs[0].remote_path, "/home/u/docs");
            assert_eq!(pairs.pairs[1].remote_path, "~/docs");
            let stored = cloud_config::load_cloud_config();
            assert_eq!(stored.remote_folder, "/home/u/docs");

            // A second connect finds the absolute value and places nothing.
            let config = CloudConfig {
                remote_folder: "/home/u/docs".to_string(),
                ..config
            };
            let placed = anchor_login_relative_remote_folder(
                &mut provider,
                &config,
                &resolved_as("p"),
                None,
                None,
            )
            .await
            .unwrap();
            assert_eq!(placed, None);
        });
    }

    /// A connection whose profile name selects the profile it connected to.
    fn resolved_as(id: &str) -> ProfileResolution {
        ProfileResolution {
            connected: Some(id.to_string()),
            by_name: Some(id.to_string()),
            by_reference: Some(id.to_string()),
            names_read: true,
            captured: None,
        }
    }

    /// Profile names are not unique: an entry is placed only when its own
    /// reference reaches the profile the connection used. A reference pinned
    /// by id must be that id; a reference by name must select it. A
    /// homonymous profile's login folder never lands in another profile's
    /// configuration.
    #[test]
    #[cfg(target_os = "linux")]
    fn anchor_places_only_entries_that_reach_the_connected_profile() {
        with_scratch_index(async {
            let local = std::path::PathBuf::from("/sync/a");
            let by_name = CloudConfig {
                enabled: true,
                local_folder: local.clone(),
                remote_folder: "~/docs".to_string(),
                server_profile: "nas".to_string(),
                protocol_type: "sftp".to_string(),
                ..Default::default()
            };
            let reset = || {
                cloud_pairs::with_cloud_pairs_mut(|pairs| {
                    pairs.pairs = vec![crate::cloud_pairs::CloudPathPair::from_legacy(&by_name)];
                    Ok(())
                })
                .unwrap();
                cloud_config::with_cloud_config_mut(|stored| {
                    stored.remote_folder = "~/docs".to_string();
                    stored.server_profile = "nas".to_string();
                    stored.server_profile_id = Some("id-a".to_string());
                    stored.local_folder = local.clone();
                    Ok(())
                })
                .unwrap();
            };
            let mut provider = MemoryProvider {
                login_folder: Some("/home/u".to_string()),
                ..Default::default()
            };

            // Connected by name to id-b, the first profile named "nas": the
            // pair (by name) is placed, the configuration pinned to id-a is not.
            reset();
            anchor_login_relative_remote_folder(
                &mut provider,
                &by_name,
                &resolved_as("id-b"),
                None,
                None,
            )
            .await
            .unwrap();
            assert_eq!(
                cloud_pairs::load_cloud_pairs_config().pairs[0].remote_path,
                "/home/u/docs"
            );
            assert_eq!(cloud_config::load_cloud_config().remote_folder, "~/docs");

            // Pinned to id-a while "nas" selects id-b: the configuration is
            // placed, the pair (by name, so id-b) keeps its `~` form.
            reset();
            let by_id = CloudConfig {
                server_profile_id: Some("id-a".to_string()),
                ..by_name.clone()
            };
            let homonym = ProfileResolution {
                connected: Some("id-a".to_string()),
                by_name: Some("id-b".to_string()),
                by_reference: Some("id-a".to_string()),
                names_read: true,
                captured: None,
            };
            anchor_login_relative_remote_folder(&mut provider, &by_id, &homonym, None, None)
                .await
                .unwrap();
            assert_eq!(
                cloud_pairs::load_cloud_pairs_config().pairs[0].remote_path,
                "~/docs"
            );
            assert_eq!(
                cloud_config::load_cloud_config().remote_folder,
                "/home/u/docs"
            );

            // Pinned to id-a and "nas" selects id-a: both reach it, both placed.
            reset();
            anchor_login_relative_remote_folder(
                &mut provider,
                &by_id,
                &resolved_as("id-a"),
                None,
                None,
            )
            .await
            .unwrap();
            assert_eq!(
                cloud_pairs::load_cloud_pairs_config().pairs[0].remote_path,
                "/home/u/docs"
            );
            assert_eq!(
                cloud_config::load_cloud_config().remote_folder,
                "/home/u/docs"
            );
        });
    }

    /// Placing a `~/...` folder against a `cloud_pairs.json` that does not
    /// parse is an error, and neither file is written: the pairs keep their
    /// bytes and the legacy config keeps its `~` form.
    #[test]
    #[cfg(target_os = "linux")]
    fn anchor_with_an_unparseable_pairs_file_writes_nothing() {
        with_scratch_index(async {
            cloud_config::with_cloud_config_mut(|stored| {
                stored.remote_folder = "~/docs".to_string();
                stored.server_profile = "nas".to_string();
                stored.local_folder = std::path::PathBuf::from("/sync/a");
                Ok(())
            })
            .unwrap();
            let pairs_path = cloud_pairs::get_pairs_path();
            let bytes = b"{ not json".as_slice();
            std::fs::write(&pairs_path, bytes).unwrap();
            let config = CloudConfig {
                enabled: true,
                local_folder: std::path::PathBuf::from("/sync/a"),
                remote_folder: "~/docs".to_string(),
                server_profile: "nas".to_string(),
                protocol_type: "sftp".to_string(),
                ..Default::default()
            };
            let mut provider = MemoryProvider {
                login_folder: Some("/home/u".to_string()),
                ..Default::default()
            };
            let err = anchor_login_relative_remote_folder(
                &mut provider,
                &config,
                &resolved_as("p"),
                None,
                None,
            )
            .await
            .unwrap_err();
            assert!(err.contains("parse"), "{err}");
            assert_eq!(std::fs::read(&pairs_path).unwrap(), bytes);
            assert_eq!(cloud_config::load_cloud_config().remote_folder, "~/docs");
        });
    }

    /// A placement with no entry to place rewrites no file: a pairs file
    /// holding only other folders keeps its exact bytes, and an absent
    /// legacy config is not created.
    /// A pair edited between the placement's first read and its locked
    /// write (another window saved it meanwhile) no longer names the `~`
    /// form: the write re-checks under the lock, places nothing over the
    /// edit, and saves nothing, so the file keeps the bytes the edit wrote.
    #[cfg(target_os = "linux")]
    #[test]
    fn anchor_leaves_a_pair_edited_after_its_first_read() {
        with_scratch_index(async {
            let pairs_path = cloud_pairs::get_pairs_path();
            std::fs::create_dir_all(pairs_path.parent().unwrap()).unwrap();
            let pair = |remote: &str| -> cloud_pairs::CloudPathPair {
                serde_json::from_value(serde_json::json!({
                    "id": "p1",
                    "name": "docs",
                    "local_path": "/sync/a",
                    "remote_path": remote,
                    "enabled": true,
                    "server_profile": "nas",
                }))
                .unwrap()
            };
            let compact = |remote: &str| {
                serde_json::to_vec(&cloud_pairs::CloudPairsConfig {
                    pairs: vec![pair(remote)],
                    ..Default::default()
                })
                .unwrap()
            };
            std::fs::write(&pairs_path, compact("~/docs")).unwrap();
            let edited = compact("/srv/elsewhere");
            {
                let pairs_path = pairs_path.clone();
                let edited = edited.clone();
                *BETWEEN_PLACEMENT_READ_AND_WRITE.lock().unwrap() = Some(Box::new(move || {
                    std::fs::write(&pairs_path, &edited).unwrap()
                }));
            }
            let config_path = cloud_config::get_config_path();
            let _ = std::fs::remove_file(&config_path);
            let config = CloudConfig {
                enabled: true,
                local_folder: std::path::PathBuf::from("/sync/a"),
                remote_folder: "~/docs".to_string(),
                server_profile: "nas".to_string(),
                protocol_type: "sftp".to_string(),
                ..Default::default()
            };
            let mut provider = MemoryProvider {
                login_folder: Some("/home/u".to_string()),
                ..Default::default()
            };
            let placed = anchor_login_relative_remote_folder(
                &mut provider,
                &config,
                &resolved_as("p"),
                None,
                None,
            )
            .await
            .unwrap();
            assert_eq!(placed.as_deref(), Some("/home/u/docs"));
            assert!(BETWEEN_PLACEMENT_READ_AND_WRITE.lock().unwrap().is_none());
            assert_eq!(std::fs::read(&pairs_path).unwrap(), edited);
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn anchor_rewrites_no_file_without_an_entry_to_place() {
        with_scratch_index(async {
            let pairs_path = cloud_pairs::get_pairs_path();
            std::fs::create_dir_all(pairs_path.parent().unwrap()).unwrap();
            let other: cloud_pairs::CloudPathPair = serde_json::from_value(serde_json::json!({
                "id": "p1",
                "name": "other",
                "local_path": "/sync/b",
                "remote_path": "/srv/other",
                "enabled": true,
                "server_profile": "nas",
            }))
            .unwrap();
            let bytes = serde_json::to_vec(&cloud_pairs::CloudPairsConfig {
                pairs: vec![other],
                ..Default::default()
            })
            .unwrap();
            std::fs::write(&pairs_path, &bytes).unwrap();
            let config_path = cloud_config::get_config_path();
            let _ = std::fs::remove_file(&config_path);
            let config = CloudConfig {
                enabled: true,
                local_folder: std::path::PathBuf::from("/sync/a"),
                remote_folder: "~/docs".to_string(),
                server_profile: "nas".to_string(),
                protocol_type: "sftp".to_string(),
                ..Default::default()
            };
            let mut provider = MemoryProvider {
                login_folder: Some("/home/u".to_string()),
                ..Default::default()
            };
            let placed = anchor_login_relative_remote_folder(
                &mut provider,
                &config,
                &resolved_as("p"),
                None,
                None,
            )
            .await
            .unwrap();
            assert_eq!(placed.as_deref(), Some("/home/u/docs"));
            assert_eq!(std::fs::read(&pairs_path).unwrap(), bytes);
            assert!(!config_path.exists());
        });
    }

    /// A `/~/...` remote folder already on disk names a literal `~`
    /// directory: refused with the correction, never synced.
    #[test]
    #[cfg(target_os = "linux")]
    fn anchor_refuses_a_literal_tilde_remote_folder() {
        with_scratch_index(async {
            let config = CloudConfig {
                remote_folder: "/~/docs".to_string(),
                ..Default::default()
            };
            let mut provider = MemoryProvider::default();
            let err = anchor_login_relative_remote_folder(
                &mut provider,
                &config,
                &resolved_as("p"),
                None,
                None,
            )
            .await
            .unwrap_err();
            assert!(err.contains("literal '~' directory"), "{err}");
            assert!(err.contains("'~/...'"), "{err}");
            assert!(
                !err.contains("/~/docs"),
                "the refusal names the folder: {err}"
            );
            let config = CloudConfig {
                remote_folder: "/~/https://user:pa55word@example.com/docs".to_string(),
                ..Default::default()
            };
            let err = anchor_login_relative_remote_folder(
                &mut MemoryProvider::default(),
                &config,
                &resolved_as("p"),
                None,
                None,
            )
            .await
            .unwrap_err();
            assert!(err.contains("literal '~' directory"), "{err}");
            assert!(
                !err.contains("pa55word"),
                "the refusal carries the password: {err}"
            );
        });
    }

    /// A server whose login folder holds `\..\` places a `~/...` folder the
    /// saved rule reads as a parent step: refused at placement, without the
    /// folder in the text, and the saved `~/docs` is left as it was, so no
    /// later sync reads back a value the rule refuses.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_login_folder_with_a_backslash_parent_step_is_refused_and_never_saved() {
        with_scratch_index(async {
            cloud_config::with_cloud_config_mut(|stored| {
                stored.remote_folder = "~/docs".to_string();
                stored.server_profile = "p".to_string();
                stored.local_folder = std::path::PathBuf::from("/sync/a");
                Ok(())
            })
            .unwrap();
            let config = cloud_config::load_cloud_config_strict().unwrap();
            for kind in [None, Some(crate::providers::ProviderType::Ftp)] {
                let mut provider = MemoryProvider {
                    login_folder: Some(r"/home/a\..\b".to_string()),
                    kind,
                    ..Default::default()
                };
                let err = anchor_login_relative_remote_folder(
                    &mut provider,
                    &config,
                    &resolved_as("p"),
                    None,
                    None,
                )
                .await
                .unwrap_err();
                assert!(err.contains("login folder contains a '..' step"), "{err}");
                assert!(
                    !err.contains("/home"),
                    "the refusal names the folder: {err}"
                );
                assert_eq!(
                    cloud_config::load_cloud_config_strict()
                        .unwrap()
                        .remote_folder,
                    "~/docs"
                );
            }
            // The control: the same login folder without the step is placed.
            let mut provider = MemoryProvider {
                login_folder: Some(r"/home/a\b".to_string()),
                ..Default::default()
            };
            let placed = place_login_relative_remote_folder(&mut provider, &config)
                .await
                .unwrap();
            assert_eq!(placed.as_deref(), Some(r"/home/a\b/docs"));
        });
    }

    /// A saved folder with a `..` step or a NUL (written by hand, or saved
    /// before the saves refused it) is refused before it is placed or synced
    /// against, on every protocol, and named as written. A `.` or empty step
    /// in a saved folder is left as saved: it names the same folder on the
    /// server, and refusing it would stop a sync that works.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_saved_folder_is_refused_before_placing_only_for_a_parent_step_or_a_nul() {
        with_scratch_index(async {
            for kind in [
                crate::providers::ProviderType::WebDav,
                crate::providers::ProviderType::Sftp,
            ] {
                let mut provider = MemoryProvider {
                    kind: Some(kind),
                    ..Default::default()
                };
                let config = |remote: &str| CloudConfig {
                    remote_folder: remote.to_string(),
                    ..Default::default()
                };
                for remote in ["/docs/../private", "~/docs/../a", "/docs/a\0b"] {
                    let err = place_login_relative_remote_folder(&mut provider, &config(remote))
                        .await
                        .expect_err(remote);
                    assert!(
                        !err.contains(remote) && !err.contains(&remote.replace('\0', "\\0")),
                        "the refusal names the folder: {err}"
                    );
                }
                for remote in ["/backup//docs", "/srv/./cloud", "/docs/"] {
                    assert_eq!(
                        place_login_relative_remote_folder(&mut provider, &config(remote))
                            .await
                            .unwrap(),
                        None,
                        "{remote}"
                    );
                }
            }
        });
    }

    /// A folder saved before the rule with a doubled slash or a `.` step runs
    /// its cycle as before: the server receives the folder byte for byte as
    /// saved, never a normalized form. One with a `..` step is refused before
    /// any command names it.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_cycle_sends_a_saved_folder_as_saved_and_refuses_a_parent_step_first() {
        with_scratch_index(async {
            let ftp = scripted_ftp_server("/home/u").await;
            let (_vault_dir, store, _guard) = open_test_vault();
            seed_ftp_profile(&store, "srv_saved", ftp.port, None);
            let commands_since = |from: usize| ftp.log.lock().unwrap()[from..].join("\n");
            for (remote, normalized) in [
                ("/backup//docs", "/backup/docs"),
                ("/srv/./cloud", "/srv/cloud"),
            ] {
                let from = ftp.log.lock().unwrap().len();
                let local = tempfile::tempdir().unwrap();
                std::fs::write(local.path().join("note.txt"), b"hello").unwrap();
                let config = aerocloud_config(local.path(), remote, "srv_saved");
                let report = run_pair_full_cycle(config, Some(&store), None, None)
                    .await
                    .unwrap();
                assert!(
                    report.result.errors.is_empty(),
                    "{remote}: {:?}",
                    report.result.errors
                );
                assert_eq!(report.result.uploaded, 1, "{remote}");
                let log = commands_since(from);
                assert!(
                    log.contains(&format!("STOR {remote}/note.txt")),
                    "commands:\n{log}"
                );
                assert!(!log.contains(normalized), "commands:\n{log}");
            }
            let from = ftp.log.lock().unwrap().len();
            let local = tempfile::tempdir().unwrap();
            std::fs::write(local.path().join("note.txt"), b"hello").unwrap();
            let config = aerocloud_config(local.path(), "/srv/../x", "srv_saved");
            let err = match run_pair_full_cycle(config, Some(&store), None, None).await {
                Err(err) => err.message,
                Ok(report) => report.result.errors.join("; "),
            };
            assert!(err.contains("contains a '..' step"), "{err}");
            assert!(
                !err.contains("/srv/../x"),
                "the refusal names the folder: {err}"
            );
            let log = commands_since(from);
            assert!(
                !log.contains("/srv") && !log.contains("/x") && !log.contains("STOR"),
                "commands:\n{log}"
            );
        });
    }

    /// Without a login folder (WebDAV here) `~` is an ordinary name: a
    /// `/~/docs` or `~/docs` target is used as written, neither refused nor
    /// placed.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_tilde_is_an_ordinary_name_without_a_login_folder() {
        with_scratch_index(async {
            let mut provider = MemoryProvider {
                kind: Some(crate::providers::ProviderType::WebDav),
                ..Default::default()
            };
            for remote in ["/~/docs", "~/docs"] {
                let config = CloudConfig {
                    remote_folder: remote.to_string(),
                    ..Default::default()
                };
                let placed = place_login_relative_remote_folder(&mut provider, &config)
                    .await
                    .unwrap();
                assert_eq!(placed, None, "{remote}");
            }
        });
    }

    /// An FTP session whose post-login `PWD` did not answer cannot place a
    /// `~/...` remote folder: `cd("~")` is not portable there, so the anchor
    /// fails closed and nothing is persisted.
    #[test]
    #[cfg(target_os = "linux")]
    fn anchor_on_ftp_without_a_login_pwd_fails_and_persists_nothing() {
        with_scratch_index(async {
            cloud_config::with_cloud_config_mut(|stored| {
                stored.remote_folder = "~/docs".to_string();
                stored.server_profile = "nas".to_string();
                stored.local_folder = std::path::PathBuf::from("/sync/a");
                Ok(())
            })
            .unwrap();
            let config = CloudConfig {
                enabled: true,
                local_folder: std::path::PathBuf::from("/sync/a"),
                remote_folder: "~/docs".to_string(),
                server_profile: "nas".to_string(),
                protocol_type: "ftp".to_string(),
                ..Default::default()
            };
            let mut provider = MemoryProvider {
                kind: Some(crate::providers::ProviderType::Ftp),
                login_folder: None,
                ..Default::default()
            };
            let err = anchor_login_relative_remote_folder(
                &mut provider,
                &config,
                &resolved_as("p"),
                None,
                None,
            )
            .await
            .unwrap_err();
            assert!(err.contains("did not report its login folder"), "{err}");
            assert_eq!(
                cloud_config::load_cloud_config().remote_folder,
                "~/docs",
                "a refused placement must not persist"
            );
        });
    }

    /// A minimal FTP server for the AeroCloud cycle tests: answers the control
    /// conversation, logs every command line, and serves an empty listing over
    /// a PASV data connection. `login_dir` is what `PWD` reports after login,
    /// which is where the FTP provider anchors its login-relative paths.
    #[derive(Default)]
    pub(crate) struct ScriptedFtpControl {
        pub(crate) reject_connections: std::sync::atomic::AtomicBool,
        pub(crate) refused_connections: std::sync::atomic::AtomicUsize,
        pub(crate) hold_upload_reply: std::sync::atomic::AtomicBool,
        pub(crate) uploaded: tokio::sync::Notify,
        pub(crate) release_upload_reply: tokio::sync::Notify,
        pub(crate) received: std::sync::Mutex<Vec<(String, Vec<u8>)>>,
    }

    pub(crate) struct ScriptedFtp {
        pub(crate) port: u16,
        pub(crate) log: Arc<std::sync::Mutex<Vec<String>>>,
        pub(crate) control: Arc<ScriptedFtpControl>,
    }

    pub(crate) async fn scripted_ftp_server(login_dir: &'static str) -> ScriptedFtp {
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let log = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let task_log = log.clone();
        let control = Arc::new(ScriptedFtpControl::default());
        let task_control = Arc::clone(&control);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let task_log = task_log.clone();
                let control = Arc::clone(&task_control);
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    if control.reject_connections.load(Ordering::SeqCst) {
                        control.refused_connections.fetch_add(1, Ordering::SeqCst);
                        let _ = write.write_all(b"421 Service unavailable\r\n").await;
                        return;
                    }
                    let _ = write.write_all(b"220 AeroFTP test server\r\n").await;
                    let mut reader = BufReader::new(read);
                    let mut data: Option<tokio::net::TcpListener> = None;
                    // The folder the session stands in, as a server keeps it:
                    // a relative `CWD` is joined to it and logged resolved as
                    // `=CWD <folder>`; one that leaves the login folder is
                    // refused.
                    let mut cwd = login_dir.to_string();
                    let mut line = String::new();
                    loop {
                        line.clear();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            break;
                        }
                        let cmd = line.trim_end_matches(['\r', '\n']).to_string();
                        let verb = cmd.split_whitespace().next().unwrap_or("").to_uppercase();
                        task_log.lock().unwrap().push(cmd.clone());
                        if matches!(
                            verb.as_str(),
                            "MLSD" | "MLST" | "LIST" | "NLST" | "RETR" | "STOR" | "APPE"
                        ) {
                            let _ = write.write_all(b"150 Opening data connection\r\n").await;
                            if let Some(listener) = data.take() {
                                if let Ok((mut conn, _)) = listener.accept().await {
                                    match verb.as_str() {
                                        "STOR" | "APPE" => {
                                            let mut sink = Vec::new();
                                            let _ = tokio::io::AsyncReadExt::read_to_end(
                                                &mut conn, &mut sink,
                                            )
                                            .await;
                                            control
                                                .received
                                                .lock()
                                                .unwrap()
                                                .push((cmd.clone(), sink));
                                            control.uploaded.notify_one();
                                        }
                                        "MLSD" | "MLST" => {}
                                        _ => {
                                            let _ = conn.write_all(b"total 0\r\n").await;
                                        }
                                    }
                                    let _ = tokio::io::AsyncWriteExt::shutdown(&mut conn).await;
                                }
                            }
                            if matches!(verb.as_str(), "STOR" | "APPE")
                                && control.hold_upload_reply.swap(false, Ordering::SeqCst)
                            {
                                control.release_upload_reply.notified().await;
                            }
                            let _ = write.write_all(b"226 Transfer complete\r\n").await;
                            continue;
                        }
                        let reply = match verb.as_str() {
                            "USER" => "331 Password required".to_string(),
                            "PASS" => "230 Logged in".to_string(),
                            "PWD" | "XPWD" => format!("257 \"{cwd}\""),
                            "CWD" | "XCWD" => {
                                let arg = cmd.split_once(' ').map(|(_, a)| a).unwrap_or("");
                                let target = if arg.starts_with('/') {
                                    arg.trim_end_matches('/').to_string()
                                } else {
                                    format!("{}/{}", cwd.trim_end_matches('/'), arg)
                                };
                                let target = if target.is_empty() {
                                    "/".into()
                                } else {
                                    target
                                };
                                task_log.lock().unwrap().push(format!("=CWD {target}"));
                                if !arg.starts_with('/')
                                    && !target.starts_with(&format!("{login_dir}/"))
                                {
                                    "550 No such directory".to_string()
                                } else {
                                    cwd = target;
                                    "250 OK".to_string()
                                }
                            }
                            "CDUP" | "XCUP" => {
                                cwd = match cwd.rfind('/') {
                                    Some(0) | None => "/".to_string(),
                                    Some(at) => cwd[..at].to_string(),
                                };
                                "250 OK".to_string()
                            }
                            "TYPE" | "OPTS" | "PBSZ" | "PROT" | "NOOP" => "200 OK".to_string(),
                            "SYST" => "215 UNIX Type: L8".to_string(),
                            "FEAT" => "211-Features:\r\n UTF8\r\n211 End".to_string(),
                            "PASV" => {
                                let listener =
                                    tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                                let port = listener.local_addr().unwrap().port();
                                data = Some(listener);
                                format!(
                                    "227 Entering Passive Mode (127,0,0,1,{},{})",
                                    port / 256,
                                    port % 256
                                )
                            }
                            "EPSV" => {
                                let listener =
                                    tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                                let port = listener.local_addr().unwrap().port();
                                data = Some(listener);
                                format!("229 Entering Extended Passive Mode (|||{port}|)")
                            }
                            "MKD" | "XMKD" => "257 \"created\"".to_string(),
                            "RMD" | "XRMD" | "DELE" => "250 OK".to_string(),
                            "RNFR" => "350 Ready for RNTO".to_string(),
                            "RNTO" => "250 OK".to_string(),
                            "QUIT" => {
                                let _ = write.write_all(b"221 Bye\r\n").await;
                                break;
                            }
                            "MDTM" | "SIZE" | "MLST" | "STAT" => "550 Not available".to_string(),
                            _ => "502 Not implemented".to_string(),
                        };
                        if write
                            .write_all(format!("{reply}\r\n").as_bytes())
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });
        ScriptedFtp { port, log, control }
    }

    /// Clears the process-wide cached vault on drop so a test vault never
    /// leaks into the next test.
    pub(crate) struct VaultGuard;
    impl Drop for VaultGuard {
        fn drop(&mut self) {
            credential_store::CredentialStore::clear_cache();
        }
    }

    /// An unlocked test vault cached for `create_cloud_connection`, plus the
    /// guard that clears the cache when the test ends.
    pub(crate) fn open_test_vault() -> (
        tempfile::TempDir,
        credential_store::CredentialStore,
        VaultGuard,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.db");
        let key = [0x24; 32];
        credential_store::CredentialStore::write_test_vault(&path, &key);
        credential_store::CredentialStore::cache_vault(path, key);
        let store = credential_store::CredentialStore::from_cache().expect("vault cached");
        (dir, store, VaultGuard)
    }

    /// Seed the legacy profiles blob and the `server_<id>` credential the
    /// factory reads, the way a saved FTP profile is stored.
    pub(crate) fn seed_ftp_profile(
        store: &credential_store::CredentialStore,
        id: &str,
        port: u16,
        overlay: Option<serde_json::Value>,
    ) {
        let mut profile = serde_json::json!({
            "id": id,
            "name": "nas",
            "protocol": "ftp",
            "host": "127.0.0.1",
            "port": port,
            "username": "u",
            "options": {"tlsMode": "none"},
        });
        if let Some(overlay) = overlay {
            profile["aeroCryptOverlay"] = overlay;
        }
        let mut profiles: Vec<serde_json::Value> = store
            .get("config_server_profiles")
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        profiles.push(profile);
        store
            .store(
                "config_server_profiles",
                &serde_json::json!(profiles).to_string(),
            )
            .unwrap();
        store.store(&format!("server_{id}"), "pw").unwrap();
    }

    /// Seed the keystore secrets an AeroCrypt binding unlocks from, so the
    /// overlay stack resolves without a remote marker (headerless).
    fn seed_aerocrypt_overlay(store: &credential_store::CredentialStore, id: &str) {
        use base64::Engine as _;
        let salt = crate::aerocrypt::overlay::random_salt_v3();
        let tmp = crate::aerocrypt::overlay::OverlayConfig::v3_bootstrap(salt);
        let master_key =
            crate::aerocrypt::overlay::derive_master_key(&tmp, "overlay-pass").unwrap();
        let config_json = crate::aerocrypt::overlay::init_config_v3(&salt, &master_key).unwrap();
        let salt_b64 = base64::engine::general_purpose::STANDARD.encode(salt);
        store
            .store(&format!("aerocrypt_overlay_pw_{id}"), "overlay-pass")
            .unwrap();
        store
            .store(&format!("aerocrypt_overlay_salt_{id}"), &salt_b64)
            .unwrap();
        store
            .store(&format!("aerocrypt_overlay_config_{id}"), &config_json)
            .unwrap();
    }

    pub(crate) fn aerocloud_config(local: &std::path::Path, remote: &str, id: &str) -> CloudConfig {
        CloudConfig {
            enabled: true,
            server_profile: "nas".to_string(),
            server_profile_id: Some(id.to_string()),
            protocol_type: "ftp".to_string(),
            connection_params: serde_json::json!({}),
            local_folder: local.to_path_buf(),
            remote_folder: remote.to_string(),
            exclude_patterns: Vec::new(),
            sync_direction: CompareDirection::Bidirectional,
            ..CloudConfig::default()
        }
    }

    /// A `~/docs` pair on a full cycle writes under the placed login folder
    /// (`/home/u/docs`), never under a literal `~`: `run_pair_full_cycle`
    /// applies the folder `open_aerocloud_connection` placed, like the other
    /// two cycle paths already did.
    #[test]
    #[cfg(target_os = "linux")]
    fn full_cycle_places_a_login_relative_folder_under_the_login_dir() {
        with_scratch_index(async {
            let ftp = scripted_ftp_server("/home/u").await;
            let (_vault_dir, store, _guard) = open_test_vault();
            seed_ftp_profile(&store, "srv_full", ftp.port, None);
            let local = tempfile::tempdir().unwrap();
            std::fs::write(local.path().join("note.txt"), b"hello").unwrap();
            let config = aerocloud_config(local.path(), "~/docs", "srv_full");
            cloud_pairs::with_cloud_pairs_mut(|pairs| {
                pairs
                    .pairs
                    .push(crate::cloud_pairs::CloudPathPair::from_legacy(&config));
                Ok(())
            })
            .unwrap();
            cloud_config::with_cloud_config_mut(|stored| {
                stored.remote_folder = "~/docs".to_string();
                stored.server_profile = "nas".to_string();
                stored.local_folder = local.path().to_path_buf();
                Ok(())
            })
            .unwrap();

            let report = run_pair_full_cycle(config, Some(&store), None, None)
                .await
                .unwrap();
            assert!(
                report.result.errors.is_empty(),
                "full cycle errors: {:?}",
                report.result.errors
            );
            assert!(report.result.uploaded >= 1, "the local file must upload");
            let log = ftp.log.lock().unwrap().join("\n");
            assert!(log.contains("/home/u/docs"), "commands:\n{log}");
            assert!(!log.contains('~'), "commands:\n{log}");
            assert_eq!(
                cloud_config::load_cloud_config().remote_folder,
                "/home/u/docs"
            );
        });
    }

    /// A bare relative saved folder (`docs`) is placed under the login folder
    /// like `~/docs`, before any `cd`: the server never receives a relative
    /// `CWD` from a folder the session already moved to (a probe entered
    /// `docs`, then the scan's `cd("docs")` reached `docs/docs`), the file
    /// lands in `/home/u/docs` and the saved config reads that folder.
    #[test]
    #[cfg(target_os = "linux")]
    fn full_cycle_places_a_bare_relative_folder_before_any_cwd() {
        with_scratch_index(async {
            let ftp = scripted_ftp_server("/home/u").await;
            let (_vault_dir, store, _guard) = open_test_vault();
            seed_ftp_profile(&store, "srv_bare", ftp.port, None);
            let local = tempfile::tempdir().unwrap();
            std::fs::write(local.path().join("note.txt"), b"hello").unwrap();
            let config = aerocloud_config(local.path(), "docs", "srv_bare");
            let stored = config.clone();
            cloud_config::with_cloud_config_mut(move |disk| {
                *disk = stored;
                Ok(())
            })
            .unwrap();

            let report = run_pair_full_cycle(config, Some(&store), None, None)
                .await
                .unwrap();
            assert!(
                report.result.errors.is_empty(),
                "{:?}",
                report.result.errors
            );
            assert_eq!(report.result.uploaded, 1);
            let log = ftp.log.lock().unwrap().join("\n");
            assert!(
                log.contains("STOR /home/u/docs/note.txt"),
                "commands:\n{log}"
            );
            assert!(!log.contains("docs/docs"), "commands:\n{log}");
            assert!(
                !log.lines().any(|l| l == "CWD docs"),
                "a relative CWD was sent:\n{log}"
            );
            assert_eq!(
                cloud_config::load_cloud_config().remote_folder,
                "/home/u/docs"
            );
        });
    }

    /// A login folder with a `\` in a name (`/home/a\b` on a POSIX server)
    /// places `~/docs` under it as the server spells it: the session never
    /// enters `/home/a/b/docs`, another folder the user may also have.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_backslash_in_the_login_folder_is_kept_on_the_wire() {
        with_scratch_index(async {
            let ftp = scripted_ftp_server("/home/a\\b").await;
            let (_vault_dir, store, _guard) = open_test_vault();
            seed_ftp_profile(&store, "srv_bs", ftp.port, None);
            let local = tempfile::tempdir().unwrap();
            std::fs::write(local.path().join("note.txt"), b"hello").unwrap();
            let config = aerocloud_config(local.path(), "~/docs", "srv_bs");
            let stored = config.clone();
            cloud_config::with_cloud_config_mut(move |disk| {
                *disk = stored;
                Ok(())
            })
            .unwrap();

            let report = run_pair_full_cycle(config, Some(&store), None, None)
                .await
                .unwrap();
            assert!(
                report.result.errors.is_empty(),
                "{:?}",
                report.result.errors
            );
            let log = ftp.log.lock().unwrap().join("\n");
            assert!(
                log.contains("STOR /home/a\\b/docs/note.txt"),
                "commands:\n{log}"
            );
            assert!(!log.contains("/home/a/b"), "commands:\n{log}");
            assert_eq!(
                cloud_config::load_cloud_config().remote_folder,
                "/home/a\\b/docs"
            );
        });
    }

    /// A preview places a `~/...` folder for its own run only: both saved
    /// files keep their exact bytes, and the preview still reads the placed
    /// folder, never a literal `~`.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_dry_run_places_the_folder_without_saving_it() {
        with_scratch_index(async {
            let ftp = scripted_ftp_server("/home/u").await;
            let (_vault_dir, store, _guard) = open_test_vault();
            seed_ftp_profile(&store, "srv_dry", ftp.port, None);
            let local = tempfile::tempdir().unwrap();
            std::fs::write(local.path().join("note.txt"), b"hello").unwrap();
            let config = aerocloud_config(local.path(), "~/docs", "srv_dry");
            cloud_pairs::with_cloud_pairs_mut(|pairs| {
                pairs
                    .pairs
                    .push(crate::cloud_pairs::CloudPathPair::from_legacy(&config));
                Ok(())
            })
            .unwrap();
            cloud_config::with_cloud_config_mut(|stored| {
                *stored = config.clone();
                Ok(())
            })
            .unwrap();
            let config_bytes = std::fs::read(cloud_config::get_config_path()).unwrap();
            let pairs_bytes = std::fs::read(cloud_pairs::get_pairs_path()).unwrap();

            sync_one_config(config, Some(&store), None, true, None)
                .await
                .unwrap();

            assert_eq!(
                std::fs::read(cloud_config::get_config_path()).unwrap(),
                config_bytes
            );
            assert_eq!(
                std::fs::read(cloud_pairs::get_pairs_path()).unwrap(),
                pairs_bytes
            );
            let log = ftp.log.lock().unwrap().join("\n");
            assert!(!log.contains('~'), "commands:\n{log}");
        });
    }

    /// The connected profile is the one the connection carries, never a
    /// re-read: if the list changed while connecting, the re-read would name
    /// another profile. Only the name lookup reads the list as it is now.
    /// Replace the saved profiles with `(id, name)` FTP profiles, written
    /// where `mcp_list_active_server_profiles` reads them (the active
    /// account's list once the first read migrated the vault), by the same
    /// writer the GUI uses, which takes the profile list lock.
    fn set_saved_profiles(store: &credential_store::CredentialStore, profiles: &[(&str, &str)]) {
        set_saved_profiles_speaking(store, profiles, "ftp");
    }

    fn set_saved_profiles_speaking(
        store: &credential_store::CredentialStore,
        profiles: &[(&str, &str)],
        protocol: &str,
    ) {
        let list: Vec<serde_json::Value> = profiles
            .iter()
            .map(|(id, name)| {
                serde_json::json!({
                    "id": id, "name": name, "protocol": protocol, "host": "127.0.0.1",
                    "port": 21, "username": "u", "options": {"tlsMode": "none"},
                })
            })
            .collect();
        crate::user_partitions::init_or_migrate_cli(store).unwrap();
        let mut conn = crate::user_partitions::open_or_init_cli().unwrap();
        let root_key = store.derive_user_partition_wrapping_key();
        crate::user_partitions::replace_active_server_profiles(&mut conn, &root_key, &list)
            .unwrap();
        let read = crate::user_partitions::mcp_list_active_server_profiles(store).unwrap();
        assert_eq!(read.len(), profiles.len());
    }

    /// The endpoint a connection made now for `config` would carry, as the
    /// factory fingerprints it.
    fn connected_endpoint(
        store: &credential_store::CredentialStore,
        config: &CloudConfig,
    ) -> Option<String> {
        cloud_provider_factory::current_endpoint_fingerprint(store, config, None).unwrap()
    }

    /// A config and a pair, both by the name "nas", on `~/docs` from `/sync/a`.
    fn seed_unplaced_entries() -> CloudConfig {
        let config = CloudConfig {
            enabled: true,
            local_folder: "/sync/a".into(),
            remote_folder: "~/docs".to_string(),
            server_profile: "nas".to_string(),
            protocol_type: "sftp".to_string(),
            ..Default::default()
        };
        let pair = crate::cloud_pairs::CloudPathPair::from_legacy(&config);
        cloud_pairs::with_cloud_pairs_mut(|pairs| {
            pairs.pairs = vec![pair];
            Ok(())
        })
        .unwrap();
        let stored = config.clone();
        cloud_config::with_cloud_config_mut(move |disk| {
            *disk = stored;
            Ok(())
        })
        .unwrap();
        config
    }

    fn saved_forms() -> (String, String) {
        (
            cloud_config::load_cloud_config().remote_folder,
            cloud_pairs::load_cloud_pairs_config().pairs[0]
                .remote_path
                .clone(),
        )
    }

    /// A pair added without the vault (`aerocloud pair add` in a script)
    /// stores the default `"ftp"`; on an SFTP profile its connect speaks
    /// SFTP, and the placement check reads the pair through the same
    /// correction, so the placed folder IS saved. Before, the check
    /// fingerprinted the stored FTP value, which never matched the SFTP
    /// connection, and the pair kept `~/docs` on disk forever. A pair added
    /// with the vault open is saved with the protocol its profile speaks.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_pair_saved_as_ftp_on_an_sftp_profile_saves_its_placement() {
        with_scratch_index(async {
            let (_vault_dir, store, _guard) = open_test_vault();
            set_saved_profiles_speaking(&store, &[("srv_s", "nas")], "sftp");
            let _ = std::fs::remove_file(cloud_config::get_config_path());
            for vault_open_at_add in [false, true] {
                let mut pair = cloud_pairs::new_cloud_path_pair(
                    "p1".into(),
                    "docs".into(),
                    "/sync/a".into(),
                    "~/docs".into(),
                    "nas".into(),
                );
                if vault_open_at_add {
                    cloud_provider_factory::apply_saved_profile_protocol_to_pair(&store, &mut pair);
                    assert_eq!(pair.protocol_type, "sftp");
                } else {
                    assert_eq!(pair.protocol_type, "ftp", "stored as the CLI stores it");
                }
                cloud_pairs::with_cloud_pairs_mut(|pairs| {
                    pairs.pairs = vec![pair.clone()];
                    Ok(())
                })
                .unwrap();
                // The connection, as `open_aerocloud_connection` makes it.
                let mut config = pair.to_cloud_config();
                cloud_provider_factory::apply_saved_profile_protocol(&store, &mut config);
                assert_eq!(config.protocol_type, "sftp");
                let resolution =
                    ProfileResolution::for_connection(Some(&store), &config, Some("srv_s".into()))
                        .unwrap();
                let mut provider = MemoryProvider {
                    kind: Some(crate::providers::ProviderType::Sftp),
                    login_folder: Some("/home/u".to_string()),
                    ..Default::default()
                };
                let placed = anchor_login_relative_remote_folder(
                    &mut provider,
                    &config,
                    &resolution,
                    Some(&store),
                    connected_endpoint(&store, &config).as_deref(),
                )
                .await
                .unwrap();
                assert_eq!(placed.as_deref(), Some("/home/u/docs"));
                assert_eq!(
                    cloud_pairs::load_cloud_pairs_config().pairs[0].remote_path,
                    "/home/u/docs",
                    "vault open at add: {vault_open_at_add}"
                );
            }
        });
    }

    /// Two accounts on one vault, the first active: its id, the second's, and
    /// a connection to the partition database. The first holds `nas` as
    /// `srv_a`; the second holds `profiles` as given.
    fn two_accounts(
        store: &credential_store::CredentialStore,
        second_profiles: &[serde_json::Value],
    ) -> (i64, i64, rusqlite::Connection) {
        use crate::user_partitions as partitions;
        set_saved_profiles(store, &[("srv_a", "nas")]);
        let mut conn = partitions::open_or_init_cli().unwrap();
        let root_key = store.derive_user_partition_wrapping_key();
        let first = partitions::get_active_user(&conn)
            .unwrap()
            .expect("first account");
        let second = partitions::create_user(&mut conn, &root_key, "Second", None, None, None)
            .expect("second account");
        partitions::replace_server_profiles_for(&mut conn, &root_key, second.id, second_profiles)
            .expect("the second account's profiles");
        partitions::set_active_user(&conn, first.id).unwrap();
        (first.id, second.id, conn)
    }

    /// U9 on #1568's placement (combined tree): the connection captured the
    /// first account, and the second is activated after the connect, before
    /// the placement takes the profile-list lock (a switch takes that lock
    /// too, so none lands while the placement holds it). The run is refused
    /// and neither the config nor the pair is written: the `~` form stays on
    /// disk. Control: without the switch both are placed.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_switch_before_the_placement_write_refuses_and_persists_nothing() {
        with_scratch_index(async {
            use crate::user_partitions as partitions;
            // The tests switch the active account.
            let _partition = partitions::test_lock();
            let (_vault_dir, store, _guard) = open_test_vault();
            let (first, second, conn) = two_accounts(&store, &[]);
            for switch in [false, true] {
                partitions::set_active_user(&conn, first).unwrap();
                let config = seed_unplaced_entries();
                let captured = partitions::gui_account_snapshot().unwrap();
                assert_eq!(captured.user, Some(first));
                let resolution = ProfileResolution::for_captured_connection(
                    Some(&store),
                    &config,
                    Some("srv_a".into()),
                    Some(&captured),
                )
                .unwrap();
                if switch {
                    *BEFORE_PLACEMENT_LOCK.lock().unwrap() = Some(Box::new(move || {
                        let conn = crate::user_partitions::open_or_init_cli().unwrap();
                        crate::user_partitions::set_active_user(&conn, second).unwrap();
                    }));
                }
                let mut provider = MemoryProvider {
                    login_folder: Some("/home/u".to_string()),
                    ..Default::default()
                };
                let placed = anchor_login_relative_remote_folder(
                    &mut provider,
                    &config,
                    &resolution,
                    Some(&store),
                    connected_endpoint(&store, &config).as_deref(),
                )
                .await;
                if switch {
                    let err = placed.unwrap_err();
                    assert!(err.starts_with("ACCOUNT_CHANGED:"), "{err}");
                    assert_eq!(
                        saved_forms(),
                        ("~/docs".to_string(), "~/docs".to_string()),
                        "nothing persisted across the switch"
                    );
                } else {
                    assert_eq!(placed.unwrap().as_deref(), Some("/home/u/docs"));
                    assert_eq!(
                        saved_forms(),
                        ("/home/u/docs".to_string(), "/home/u/docs".to_string())
                    );
                }
            }
        });
    }

    /// U9 on #1568's placement reads (combined tree): the second account
    /// holds a homonym `nas` (`srv_x`) on another host and is active by the
    /// time the placement resolves. The names resolve on the captured first
    /// account's list and the endpoint is that account's settings; read on
    /// the active list they would be the homonym's.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_placement_reads_the_captured_accounts_profiles_across_a_switch() {
        with_scratch_index(async {
            use crate::user_partitions as partitions;
            // The tests switch the active account.
            let _partition = partitions::test_lock();
            let (_vault_dir, store, _guard) = open_test_vault();
            let homonym = serde_json::json!({
                "id": "srv_x", "name": "nas", "protocol": "ftp", "host": "10.9.9.9",
                "port": 2121, "username": "x", "options": {"tlsMode": "none"},
            });
            let (first, second, conn) = two_accounts(&store, &[homonym]);
            let config = CloudConfig {
                enabled: true,
                remote_folder: "~/docs".to_string(),
                server_profile: "nas".to_string(),
                ..Default::default()
            };
            let captured = partitions::gui_account_snapshot().unwrap();
            assert_eq!(captured.user, Some(first));
            let first_endpoint = connected_endpoint(&store, &config);
            partitions::set_active_user(&conn, second).unwrap();
            let active = ProfileResolution::for_connection(Some(&store), &config, None).unwrap();
            assert_eq!(
                active.by_name.as_deref(),
                Some("srv_x"),
                "the control reads the active list"
            );
            assert_ne!(connected_endpoint(&store, &config), first_endpoint);

            let resolution = ProfileResolution::for_captured_connection(
                Some(&store),
                &config,
                Some("srv_a".into()),
                Some(&captured),
            )
            .unwrap();
            assert_eq!(resolution.by_name.as_deref(), Some("srv_a"));
            assert_eq!(resolution.by_reference.as_deref(), Some("srv_a"));
            assert_eq!(
                cloud_provider_factory::current_endpoint_fingerprint(
                    &store,
                    &config,
                    resolution.reads_account()
                )
                .unwrap(),
                first_endpoint,
                "the endpoint is the captured account's settings"
            );
        });
    }

    /// The protocol is a read made for the connection (combined tree): a
    /// caller read it on the first account's list (`ftp`), then the second
    /// account, whose `nas` speaks SFTP, was activated before the capture.
    /// The connection is built with the captured second account's protocol,
    /// so its endpoint is the one its saved entries name and the placement
    /// is persisted, not demoted to this run. Without a switch a config
    /// that still carries the default `ftp` on an SFTP profile connects with
    /// SFTP too. And `create_cloud_connection` dispatches on that config.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_connection_takes_the_captured_accounts_protocol() {
        with_scratch_index(async {
            use crate::user_partitions as partitions;
            // The tests switch the active account.
            let _partition = partitions::test_lock();
            let (_vault_dir, store, _guard) = open_test_vault();
            let sftp = serde_json::json!({
                "id": "srv_a", "name": "nas", "protocol": "sftp", "host": "127.0.0.1",
                "port": 22, "username": "u", "options": {},
            });
            let (_first, second, conn) = two_accounts(&store, &[sftp]);
            let mut config = CloudConfig {
                enabled: true,
                remote_folder: "~/docs".to_string(),
                server_profile: "nas".to_string(),
                ..Default::default()
            };
            cloud_provider_factory::apply_saved_profile_protocol(&store, &mut config);
            assert_eq!(
                config.protocol_type, "ftp",
                "the pre-read, on the first account"
            );
            partitions::set_active_user(&conn, second).unwrap();
            let reads = partitions::gui_account_snapshot().unwrap().user;
            assert_eq!(reads, Some(second));

            let connecting =
                cloud_provider_factory::connecting_config(Some(&store), &config, reads);
            assert_eq!(connecting.protocol_type, "sftp");
            let built = cloud_provider_factory::connecting_endpoint(&store, &config, reads);
            assert!(built.is_some());
            assert_eq!(
                built,
                cloud_provider_factory::current_endpoint_fingerprint(&store, &config, reads)
                    .unwrap(),
                "the connection's endpoint is the one its entries name"
            );

            // No switch: the default `ftp` on the SFTP profile connects with SFTP.
            let default = CloudConfig {
                protocol_type: "ftp".to_string(),
                ..config.clone()
            };
            assert_eq!(
                cloud_provider_factory::connecting_config(Some(&store), &default, reads)
                    .protocol_type,
                "sftp"
            );
            // A config whose profile the account does not hold keeps its own.
            let unknown = CloudConfig {
                server_profile: "elsewhere".to_string(),
                protocol_type: "webdav".to_string(),
                ..config.clone()
            };
            assert_eq!(
                cloud_provider_factory::connecting_config(Some(&store), &unknown, reads)
                    .protocol_type,
                "webdav"
            );

            let source = include_str!("cloud_provider_factory.rs");
            let body = &source[source
                .find("pub(crate) async fn create_cloud_connection(")
                .unwrap()..];
            let body = &body[..body.find("\n}\n").unwrap()];
            let built_at = body
                .find("connecting_config(store.as_ref(), config, reads)")
                .unwrap();
            let dispatched_at = body.find("open_cloud_connection(&config, reads)").unwrap();
            assert!(
                built_at < dispatched_at,
                "the dispatch reads the captured protocol"
            );
        });
    }

    /// The name check and the placement write happen while the saved profile
    /// list is locked: a rename that moved the name to another profile after
    /// the caller resolved it is read under the lock, and the entries by that
    /// name keep their `~` form; while the placement writes, no profile
    /// writer can take the list.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_profile_name_moved_before_the_placement_keeps_the_tilde_form() {
        with_scratch_index(async {
            let (_vault_dir, store, _guard) = open_test_vault();
            let login = || MemoryProvider {
                login_folder: Some("/home/u".to_string()),
                ..Default::default()
            };
            for moved in [false, true] {
                set_saved_profiles(&store, &[("srv_a", "nas"), ("srv_b", "other")]);
                let config = seed_unplaced_entries();
                let resolution =
                    ProfileResolution::for_connection(Some(&store), &config, Some("srv_a".into()))
                        .unwrap();
                assert_eq!(resolution.by_name.as_deref(), Some("srv_a"));
                if moved {
                    // Another window renames srv_a and gives its name to srv_b.
                    *BEFORE_PLACEMENT_LOCK.lock().unwrap() = Some(Box::new(|| {
                        let store = credential_store::CredentialStore::from_cache().unwrap();
                        set_saved_profiles(&store, &[("srv_a", "old"), ("srv_b", "nas")]);
                    }));
                }
                *BETWEEN_PLACEMENT_READ_AND_WRITE.lock().unwrap() = Some(Box::new(|| {
                    let busy = crate::user_partitions::ProfileListLock::acquire_within(
                        &crate::user_partitions::cli_db_path().unwrap(),
                        Duration::ZERO,
                    );
                    assert_eq!(
                        busy.err().as_deref(),
                        Some(crate::user_partitions::PROFILE_LIST_BUSY)
                    );
                }));
                let placed = anchor_and_save_login_relative_remote_folder(
                    &mut login(),
                    &config,
                    &resolution,
                    Some(&store),
                    connected_endpoint(&store, &config).as_deref(),
                )
                .await
                .unwrap();
                // Nothing written while the entries keep the `~` form under
                // this key: the placement was for this run only, and the
                // scheduler goes on reading the `~` key.
                assert_eq!(
                    placed,
                    Some(("/home/u/docs".to_string(), moved)),
                    "moved {moved}"
                );
                assert!(BEFORE_PLACEMENT_LOCK.lock().unwrap().is_none());
                assert!(BETWEEN_PLACEMENT_READ_AND_WRITE.lock().unwrap().is_none());
                let expected = if moved { "~/docs" } else { "/home/u/docs" };
                assert_eq!(
                    saved_forms(),
                    (expected.to_string(), expected.to_string()),
                    "moved {moved}"
                );
            }
            // The lock is released with the placement.
            crate::user_partitions::ProfileListLock::acquire_within(
                &crate::user_partitions::cli_db_path().unwrap(),
                Duration::ZERO,
            )
            .unwrap();
        });
    }

    /// A connection with no saved profile (the config's own credentials)
    /// places the folder in the entries that carry its reference, so the
    /// saved config and the next cycle read the folder this one synced. An
    /// entry whose name now selects a saved profile connects there and keeps
    /// its `~` form, and without the names read nothing is placed.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_connection_without_a_saved_profile_places_its_own_entries() {
        with_scratch_index(async {
            let (_vault_dir, store, _guard) = open_test_vault();
            let login = || MemoryProvider {
                login_folder: Some("/home/u".to_string()),
                ..Default::default()
            };
            set_saved_profiles(&store, &[("srv_x", "elsewhere")]);
            // The credentials the config's own connection logs in with.
            store
                .store(
                    "server_nas",
                    r#"{"server":"127.0.0.1:22","username":"u","password":"pw"}"#,
                )
                .unwrap();
            let config = seed_unplaced_entries();
            let resolution =
                ProfileResolution::for_connection(Some(&store), &config, None).unwrap();
            let placed = anchor_login_relative_remote_folder(
                &mut login(),
                &config,
                &resolution,
                Some(&store),
                connected_endpoint(&store, &config).as_deref(),
            )
            .await
            .unwrap();
            assert_eq!(placed.as_deref(), Some("/home/u/docs"));
            assert_eq!(
                saved_forms(),
                ("/home/u/docs".to_string(), "/home/u/docs".to_string())
            );
            // The reloaded config is the folder the cycle synced: a second
            // connect places nothing and keeps it.
            let reloaded = cloud_config::load_cloud_config();
            assert_eq!(reloaded.remote_folder, "/home/u/docs");
            let again = ProfileResolution::for_connection(Some(&store), &reloaded, None).unwrap();
            assert_eq!(
                anchor_login_relative_remote_folder(
                    &mut login(),
                    &reloaded,
                    &again,
                    Some(&store),
                    connected_endpoint(&store, &reloaded).as_deref()
                )
                .await
                .unwrap(),
                None
            );

            // A saved profile took the name meanwhile: those entries connect
            // through it now.
            let config = seed_unplaced_entries();
            let resolution =
                ProfileResolution::for_connection(Some(&store), &config, None).unwrap();
            *BEFORE_PLACEMENT_LOCK.lock().unwrap() = Some(Box::new(|| {
                let store = credential_store::CredentialStore::from_cache().unwrap();
                set_saved_profiles(&store, &[("srv_x", "nas")]);
            }));
            anchor_login_relative_remote_folder(
                &mut login(),
                &config,
                &resolution,
                Some(&store),
                connected_endpoint(&store, &config).as_deref(),
            )
            .await
            .unwrap();
            assert_eq!(saved_forms(), ("~/docs".to_string(), "~/docs".to_string()));

            // Locked vault: no name was read.
            set_saved_profiles(&store, &[("srv_x", "elsewhere")]);
            let config = seed_unplaced_entries();
            let unread = ProfileResolution::for_connection(None, &config, None).unwrap();
            anchor_login_relative_remote_folder(&mut login(), &config, &unread, None, None)
                .await
                .unwrap();
            assert_eq!(saved_forms(), ("~/docs".to_string(), "~/docs".to_string()));
        });
    }

    /// The placement moves the pair's scan ledger state with the entries it
    /// saves: a full scan asked for under the `~` key is due under the
    /// absolute key the scheduler reads next, whoever placed it (the manual
    /// sync, a background cycle, the folder picker). A placement that saves
    /// nothing leaves the ledger where it was.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_placement_moves_the_scan_ledger_with_the_saved_entries() {
        with_scratch_index(async {
            let login = || MemoryProvider {
                login_folder: Some("/home/u".to_string()),
                ..Default::default()
            };
            let seed = |local: &str| {
                let config = CloudConfig {
                    local_folder: local.into(),
                    ..seed_unplaced_entries()
                };
                let pair = crate::cloud_pairs::CloudPathPair::from_legacy(&config);
                cloud_pairs::with_cloud_pairs_mut(|pairs| {
                    pairs.pairs = vec![pair];
                    Ok(())
                })
                .unwrap();
                let stored = config.clone();
                cloud_config::with_cloud_config_mut(move |disk| {
                    *disk = stored;
                    Ok(())
                })
                .unwrap();
                config
            };
            let key = crate::cloud_scan_schedule::pair_key;
            let now = std::time::Instant::now();

            // Placed and saved: the request follows the entries.
            let config = seed("/sync/ledger-moves");
            let tilde_key = key(&config);
            crate::cloud_scan_schedule::ledger()
                .request_full_scan(&tilde_key, "the watcher lost events");
            let resolution = ProfileResolution::for_connection(None, &config, None).unwrap();
            let resolution = ProfileResolution {
                names_read: true,
                ..resolution
            };
            let placed =
                anchor_login_relative_remote_folder(&mut login(), &config, &resolution, None, None)
                    .await
                    .unwrap();
            assert_eq!(placed.as_deref(), Some("/home/u/docs"));
            let placed_key = key(&cloud_config::load_cloud_config());
            assert_ne!(placed_key, tilde_key);
            {
                let ledger = crate::cloud_scan_schedule::ledger();
                assert!(ledger.pending_full_scan_due(&placed_key, now));
                assert!(!ledger.pending_full_scan_due(&tilde_key, now));
            }

            // Nothing saved (the names were not read): the request stays
            // under the key the entries still carry.
            let config = seed("/sync/ledger-stays");
            let tilde_key = key(&config);
            crate::cloud_scan_schedule::ledger()
                .request_full_scan(&tilde_key, "the watcher lost events");
            let unread = ProfileResolution::for_connection(None, &config, None).unwrap();
            anchor_login_relative_remote_folder(&mut login(), &config, &unread, None, None)
                .await
                .unwrap();
            assert_eq!(cloud_config::load_cloud_config().remote_folder, "~/docs");
            let ledger = crate::cloud_scan_schedule::ledger();
            assert!(ledger.pending_full_scan_due(&tilde_key, now));
            assert!(!ledger.pending_full_scan_due(
                &key(&CloudConfig {
                    remote_folder: "/home/u/docs".to_string(),
                    ..config
                }),
                now
            ));
        });
    }

    /// The configuration pinned to id-a is placed while the pair on the same
    /// folders resolves by name to id-b and keeps its `~` form. The pair is
    /// another profile: it syncs under a key of its own, so the request asked
    /// for under id-a's `~` key moves to the placed key, and the pair's own
    /// request stays where it was. When both entries reach id-a, the state
    /// moves too. An entry left on id-a's `~` key itself (id-a under the name
    /// it had before a rename) keeps that key in use: the request is copied.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_pair_left_on_the_tilde_key_keeps_its_scan_request() {
        with_scratch_index(async {
            let key = crate::cloud_scan_schedule::pair_key;
            let local = std::path::PathBuf::from("/sync/homonym-ledger");
            let by_id = CloudConfig {
                enabled: true,
                local_folder: local.clone(),
                remote_folder: "~/docs".to_string(),
                server_profile: "nas".to_string(),
                server_profile_id: Some("id-a".to_string()),
                protocol_type: "sftp".to_string(),
                ..Default::default()
            };
            let reset = || {
                let pair = crate::cloud_pairs::CloudPathPair::from_legacy(&by_id);
                cloud_pairs::with_cloud_pairs_mut(|pairs| {
                    pairs.pairs = vec![pair];
                    Ok(())
                })
                .unwrap();
                let stored = by_id.clone();
                cloud_config::with_cloud_config_mut(move |disk| {
                    *disk = stored;
                    Ok(())
                })
                .unwrap();
            };
            let tilde_key = key(&by_id);
            let placed_key = key(&CloudConfig {
                remote_folder: "/home/u/docs".to_string(),
                ..by_id.clone()
            });
            let now = std::time::Instant::now();
            let mut provider = MemoryProvider {
                login_folder: Some("/home/u".to_string()),
                ..Default::default()
            };

            reset();
            let pair_key = key(&cloud_pairs::load_cloud_pairs_config().pairs[0].to_cloud_config());
            assert_ne!(pair_key, tilde_key, "the pair names its profile by name");
            {
                let mut ledger = crate::cloud_scan_schedule::ledger();
                ledger.request_full_scan(&tilde_key, "the watcher lost events");
                ledger.request_full_scan(&pair_key, "the pair's own request");
            }
            let homonym = ProfileResolution {
                connected: Some("id-a".to_string()),
                by_name: Some("id-b".to_string()),
                by_reference: Some("id-a".to_string()),
                names_read: true,
                captured: None,
            };
            anchor_login_relative_remote_folder(&mut provider, &by_id, &homonym, None, None)
                .await
                .unwrap();
            assert_eq!(
                cloud_config::load_cloud_config().remote_folder,
                "/home/u/docs"
            );
            assert_eq!(
                cloud_pairs::load_cloud_pairs_config().pairs[0].remote_path,
                "~/docs"
            );
            {
                let mut ledger = crate::cloud_scan_schedule::ledger();
                assert!(
                    !ledger.pending_full_scan_due(&tilde_key, now),
                    "another profile's pair kept id-a's request"
                );
                assert!(ledger.pending_full_scan_due(&placed_key, now));
                assert!(
                    ledger.pending_full_scan_due(&pair_key, now),
                    "the pair's own request stays"
                );
                ledger.record_full_scan(&pair_key, now);
            }

            // Both entries reach the connected profile: nothing is left on
            // the `~` key, so the state moves.
            reset();
            {
                let mut ledger = crate::cloud_scan_schedule::ledger();
                ledger.record_full_scan(&placed_key, now);
                ledger.request_full_scan(&tilde_key, "the watcher lost events");
            }
            let both = ProfileResolution {
                connected: Some("id-a".to_string()),
                by_name: Some("id-a".to_string()),
                by_reference: Some("id-a".to_string()),
                names_read: true,
                captured: None,
            };
            anchor_login_relative_remote_folder(&mut provider, &by_id, &both, None, None)
                .await
                .unwrap();
            assert_eq!(
                cloud_pairs::load_cloud_pairs_config().pairs[0].remote_path,
                "/home/u/docs"
            );
            {
                let ledger = crate::cloud_scan_schedule::ledger();
                assert!(
                    !ledger.pending_full_scan_due(&tilde_key, now),
                    "nothing is left on the `~` key"
                );
                assert!(
                    ledger.pending_full_scan_due(&placed_key, now),
                    "the request moved"
                );
            }

            // id-a was "old-nas" when the configuration was pinned to it, and
            // the pair names it "nas" as it is called now: one profile, one
            // key. The configuration is placed (pinned to the connected id),
            // the pair is not (its name is not the running config's), and it
            // still syncs under the `~` key.
            let (_vault_dir, store, _guard) = open_test_vault();
            set_saved_profiles_speaking(&store, &[("id-a", "nas")], "sftp");
            let renamed = CloudConfig {
                server_profile: "old-nas".to_string(),
                ..by_id.clone()
            };
            let pair = crate::cloud_pairs::CloudPathPair::from_legacy(&by_id);
            cloud_pairs::with_cloud_pairs_mut(|pairs| {
                pairs.pairs = vec![pair];
                Ok(())
            })
            .unwrap();
            let stored = renamed.clone();
            cloud_config::with_cloud_config_mut(move |disk| {
                *disk = stored;
                Ok(())
            })
            .unwrap();
            crate::cloud_scan_schedule::ledger().record_full_scan(&placed_key, now);
            crate::cloud_scan_schedule::ledger()
                .request_full_scan(&tilde_key, "the watcher lost events");
            let resolution =
                ProfileResolution::for_connection(Some(&store), &renamed, Some("id-a".into()))
                    .unwrap();
            anchor_login_relative_remote_folder(
                &mut provider,
                &renamed,
                &resolution,
                Some(&store),
                connected_endpoint(&store, &renamed).as_deref(),
            )
            .await
            .unwrap();
            assert_eq!(
                saved_forms(),
                ("/home/u/docs".to_string(), "~/docs".to_string())
            );
            let ledger = crate::cloud_scan_schedule::ledger();
            assert!(
                ledger.pending_full_scan_due(&tilde_key, now),
                "the pair on id-a's `~` key lost its request"
            );
            assert!(
                ledger.pending_full_scan_due(&placed_key, now),
                "the request was not copied to the placed key"
            );
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn the_resolution_keeps_the_profile_the_connection_used() {
        with_scratch_index(async {
            let (_vault_dir, store, _guard) = open_test_vault();
            // "nas" now selects srv_b; the connection was made with srv_a.
            seed_ftp_profile(&store, "srv_b", 21, None);
            let config = CloudConfig {
                server_profile: "nas".to_string(),
                server_profile_id: Some("srv_a".to_string()),
                ..Default::default()
            };
            let resolution =
                ProfileResolution::for_connection(Some(&store), &config, Some("srv_a".into()))
                    .unwrap();
            assert_eq!(resolution.connected.as_deref(), Some("srv_a"));
            assert_eq!(resolution.by_name.as_deref(), Some("srv_b"));
        });
    }

    /// A remote folder persisted under a previous login home must not sync
    /// once the profile's login-relative overlay resolves beneath the new
    /// one: mixed mode would upload it plaintext, so the cycle refuses
    /// before any transfer.
    #[test]
    #[cfg(target_os = "linux")]
    fn full_cycle_refuses_a_folder_persisted_under_another_login_home() {
        with_scratch_index(async {
            let ftp = scripted_ftp_server("/srv/u").await;
            let (_vault_dir, store, _guard) = open_test_vault();
            let overlay = serde_json::json!({
                "enabled": true,
                "kind": "aerocrypt",
                "remoteScope": "~/docs",
                "withHeader": false,
            });
            seed_ftp_profile(&store, "srv_move", ftp.port, Some(overlay));
            seed_aerocrypt_overlay(&store, "srv_move");
            let local = tempfile::tempdir().unwrap();
            std::fs::write(local.path().join("note.txt"), b"hello").unwrap();
            // The absolute value the first connect persisted under /home/u.
            let config = aerocloud_config(local.path(), "/home/u/docs", "srv_move");

            let err = run_pair_full_cycle(config, Some(&store), None, None)
                .await
                .unwrap_err();
            // The refusal says why, and names neither folder: a path may
            // carry a password or a token.
            assert!(
                err.message
                    .contains("outside the profile's encrypted overlay folder")
                    && !err.message.contains("/home/u/docs")
                    && !err.message.contains("/srv/u/docs"),
                "the refusal must say why without naming the folders: {}",
                err.message
            );
            let log = ftp.log.lock().unwrap().join("\n");
            assert!(!log.contains("STOR"), "no upload may happen:\n{log}");
        });
    }

    /// The overlay is wrapped for the profile the connection used. A profile
    /// list edited while connecting (the connected profile renamed, a
    /// homonym with the same binding but none of its keys saved under the
    /// name) passes both binding checks, so only the connected id keeps the
    /// overlay on the keys of the profile the session belongs to: resolved
    /// again by name, the overlay finds no keys and the cycle fails.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_overlay_follows_the_connected_profile_when_the_name_moves() {
        with_scratch_index(async {
            let ftp = scripted_ftp_server("/home/u").await;
            let (_vault_dir, store, _guard) = open_test_vault();
            let binding = serde_json::json!({
                "enabled": true,
                "kind": "aerocrypt",
                "remoteScope": "/docs",
                "withHeader": false,
            });
            seed_ftp_profile(&store, "srv_a", ftp.port, Some(binding));
            seed_aerocrypt_overlay(&store, "srv_a");
            // As at startup, the legacy list is migrated into the active
            // account before any connection: the connect captures that
            // account, and the rename below writes where it read.
            crate::user_partitions::init_or_migrate_cli(&store).unwrap();
            let local = tempfile::tempdir().unwrap();
            let mut config = aerocloud_config(local.path(), "/docs/sync", "srv_a");
            config.server_profile_id = None;

            let opened = cloud_provider_factory::create_cloud_connection(&config)
                .await
                .unwrap();
            assert_eq!(opened.profile_id.as_deref(), Some("srv_a"));
            // Meanwhile srv_a is renamed and srv_b takes its name, written
            // where the connect read the list (the active account's).
            let mut profiles =
                crate::user_partitions::mcp_list_active_server_profiles(&store).unwrap();
            assert_eq!(profiles.len(), 1);
            let mut homonym = profiles[0].clone();
            homonym["id"] = serde_json::json!("srv_b");
            profiles[0]["name"] = serde_json::json!("old");
            profiles.push(homonym);
            let mut conn = crate::user_partitions::open_or_init_cli().unwrap();
            let root_key = store.derive_user_partition_wrapping_key();
            crate::user_partitions::replace_active_server_profiles(&mut conn, &root_key, &profiles)
                .unwrap();
            let names = crate::user_partitions::mcp_list_active_server_profiles(&store).unwrap();
            assert_eq!(
                crate::crypt_overlay_provider::select_aerocloud_profile(&names, None, "nas")
                    .and_then(|p| p["id"].as_str()),
                Some("srv_b")
            );

            let mut composed = compose_aerocloud_connection(opened, &mut config, &store, false)
                .await
                .unwrap_or_else(|e| panic!("{e}"));
            // The overlay is on: a folder outside its anchor is refused.
            assert!(
                ensure_remote_folder_within_overlay(&mut *composed.provider, "/elsewhere").is_err()
            );
        });
    }

    /// The profile a connection used is edited to another endpoint (host,
    /// port, user, starting folder) after the connect, under the same id and
    /// name: the login folder this session found belongs to the old
    /// endpoint, so the placement keeps the saved `~` form for the next
    /// connect to place, while this run still syncs the folder it opened. An
    /// unedited profile is placed and saved.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_profile_edited_after_the_connect_keeps_the_tilde_form() {
        with_scratch_index(async {
            let ftp = scripted_ftp_server("/home/u").await;
            let (_vault_dir, store, _guard) = open_test_vault();
            seed_ftp_profile(&store, "srv_e", ftp.port, None);
            let original = crate::user_partitions::mcp_list_active_server_profiles(&store).unwrap();
            let write_profiles = |profiles: &[serde_json::Value]| {
                let mut conn = crate::user_partitions::open_or_init_cli().unwrap();
                let root_key = store.derive_user_partition_wrapping_key();
                crate::user_partitions::replace_active_server_profiles(
                    &mut conn, &root_key, profiles,
                )
                .unwrap();
            };
            let local = tempfile::tempdir().unwrap();
            let edits: [(&str, Option<(&str, serde_json::Value)>); 5] = [
                ("unedited", None),
                ("host", Some(("host", serde_json::json!("localhost")))),
                ("port", Some(("port", serde_json::json!(ftp.port + 1)))),
                ("user", Some(("username", serde_json::json!("v")))),
                (
                    "starting folder",
                    Some(("initialPath", serde_json::json!("/srv"))),
                ),
            ];
            for (what, edit) in edits {
                write_profiles(&original);
                let mut config = aerocloud_config(local.path(), "~/docs", "srv_e");
                let stored = config.clone();
                cloud_config::with_cloud_config_mut(move |disk| {
                    *disk = stored;
                    Ok(())
                })
                .unwrap();
                let pair = crate::cloud_pairs::CloudPathPair::from_legacy(&config);
                cloud_pairs::with_cloud_pairs_mut(|pairs| {
                    pairs.pairs = vec![pair];
                    Ok(())
                })
                .unwrap();

                let opened = cloud_provider_factory::create_cloud_connection(&config)
                    .await
                    .unwrap_or_else(|e| panic!("{what}: {e}"));
                assert!(opened.endpoint.is_some(), "{what}");
                if let Some((field, value)) = &edit {
                    let mut edited = original.clone();
                    edited[0][*field] = value.clone();
                    write_profiles(&edited);
                }
                let composed = compose_aerocloud_connection(opened, &mut config, &store, true)
                    .await
                    .unwrap_or_else(|e| panic!("{what}: {e}"));
                drop(composed);

                assert_eq!(config.remote_folder, "/home/u/docs", "{what}: this run");
                let expected = if edit.is_some() {
                    "~/docs"
                } else {
                    "/home/u/docs"
                };
                assert_eq!(
                    cloud_config::load_cloud_config().remote_folder,
                    expected,
                    "{what}: saved config"
                );
                assert_eq!(
                    cloud_pairs::load_cloud_pairs_config().pairs[0].remote_path,
                    expected,
                    "{what}: saved pair"
                );
            }
        });
    }

    /// A config with no saved profile connects through the legacy
    /// credentials (`server_<name>` and its connection parameters): its
    /// `~/docs` folder is placed and saved like a profile's, and the watcher
    /// pass prepared from the config as reloaded runs as a pass on the placed
    /// folder, not as a refused plan answered with a full scan.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_legacy_connection_places_its_folder_and_its_next_pass_stays_incremental() {
        with_scratch_index(async {
            let ftp = scripted_ftp_server("/home/u").await;
            let (_vault_dir, store, _guard) = open_test_vault();
            store
                .store(
                    "server_legacy",
                    &serde_json::json!({"server": "127.0.0.1", "username": "u", "password": "pw"})
                        .to_string(),
                )
                .unwrap();
            let local = tempfile::tempdir().unwrap();
            let config = CloudConfig {
                server_profile: "legacy".to_string(),
                server_profile_id: None,
                connection_params: serde_json::json!({"port": ftp.port, "tls_mode": "none"}),
                ..aerocloud_config(local.path(), "~/docs", "unused")
            };
            let saved = config.clone();
            cloud_config::with_cloud_config_mut(move |disk| {
                *disk = saved;
                Ok(())
            })
            .unwrap();
            let report = run_pair_full_cycle(config, Some(&store), None, None)
                .await
                .unwrap_or_else(|e| panic!("full scan: {}", e.message));
            assert!(
                report.result.errors.is_empty(),
                "{:?}",
                report.result.errors
            );
            let reloaded = cloud_config::load_cloud_config_strict().unwrap();
            assert_eq!(reloaded.remote_folder, "/home/u/docs");

            std::fs::write(local.path().join("next.txt"), b"next").unwrap();
            let changes = LocalChanges {
                paths: vec![local.path().join("next.txt")],
                renames: Vec::new(),
            };
            let plan = match prepare_incremental_with_store(
                &reloaded,
                Some(&store),
                &changes,
                IncrementalHints { compare_size: true },
            )
            .unwrap()
            {
                IncrementalPrep::Work { plan, .. } => plan,
                IncrementalPrep::Settled { .. } => {
                    panic!("expected a work plan, every path settled")
                }
                IncrementalPrep::FullScanOnly(reason) => panic!("expected a work plan: {reason}"),
            };
            let report =
                run_pair_incremental_cycle(reloaded, Some(&store), None, plan, false, None)
                    .await
                    .unwrap_or_else(|e| panic!("the pass was refused: {}", e.message));
            assert!(!report.ran_full_scan);
            let log = ftp.log.lock().unwrap().join("\n");
            assert!(
                log.contains("STOR /home/u/docs/next.txt"),
                "commands:\n{log}"
            );
        });
    }

    /// Without file locks the profile list lock excludes no other writer: a
    /// connect then syncs the folder it placed and saves nothing, so a rename
    /// meanwhile cannot carry this login folder to another profile's entry.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_placement_without_file_locks_is_for_this_run_only() {
        with_scratch_index(async {
            let ftp = scripted_ftp_server("/home/u").await;
            let (_vault_dir, store, _guard) = open_test_vault();
            seed_ftp_profile(&store, "srv_l", ftp.port, None);
            // As at startup, the legacy list is migrated into the active
            // account before any connection, so no read during the run
            // activates an account the connection did not capture.
            crate::user_partitions::init_or_migrate_cli(&store).unwrap();
            let local = tempfile::tempdir().unwrap();
            for locks in [false, true] {
                let mut config = aerocloud_config(local.path(), "~/docs", "srv_l");
                let stored = config.clone();
                cloud_config::with_cloud_config_mut(move |disk| {
                    *disk = stored;
                    Ok(())
                })
                .unwrap();
                let opened = cloud_provider_factory::create_cloud_connection(&config)
                    .await
                    .unwrap();
                crate::user_partitions::NO_FILE_LOCKS_IN_TEST.set(!locks);
                let composed =
                    compose_aerocloud_connection(opened, &mut config, &store, true).await;
                crate::user_partitions::NO_FILE_LOCKS_IN_TEST.set(false);
                let composed = composed.unwrap();
                assert_eq!(
                    config.remote_folder, "/home/u/docs",
                    "locks {locks}: this run"
                );
                let saved = cloud_config::load_cloud_config();
                assert_eq!(
                    saved.remote_folder,
                    if locks { "/home/u/docs" } else { "~/docs" },
                    "locks {locks}: saved config"
                );
                // The run reports the key the scheduler reads the saved
                // entry by: a recovery requested and answered under it is
                // seen there, never left pending under another key.
                let read_by = crate::cloud_scan_schedule::pair_key(&saved);
                let reported = composed.scheduler_key(&config);
                assert_eq!(reported, read_by, "locks {locks}");
                let now = std::time::Instant::now();
                let mut ledger = crate::cloud_scan_schedule::ledger();
                ledger.request_full_scan(&reported, "a discarded plan");
                assert!(ledger.pending_full_scan_due(&read_by, now), "locks {locks}");
                ledger.record_full_scan(&reported, now);
                assert!(
                    !ledger.pending_full_scan_due(&read_by, now),
                    "locks {locks}"
                );
                drop(ledger);
                drop(composed);
            }
        });
    }

    /// A connect that places the folder for this run only and then fails
    /// (here the compression level, checked after the placement) files the
    /// failure under the key the scheduler reads the saved entry by: a
    /// recovery requested under it is seen as still pending there.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_run_only_placement_that_fails_afterwards_keeps_the_saved_key() {
        with_scratch_index(async {
            let ftp = scripted_ftp_server("/home/u").await;
            let (_vault_dir, store, _guard) = open_test_vault();
            seed_ftp_profile(&store, "srv_l", ftp.port, None);
            let local = tempfile::tempdir().unwrap();
            let mut config = aerocloud_config(local.path(), "~/docs", "srv_l");
            config.compress_enabled = true;
            config.compress_level = 99;
            let stored = config.clone();
            cloud_config::with_cloud_config_mut(move |disk| {
                *disk = stored;
                Ok(())
            })
            .unwrap();
            let read_by = crate::cloud_scan_schedule::pair_key(&cloud_config::load_cloud_config());
            crate::cloud_scan_schedule::ledger().request_full_scan(&read_by, "a discarded plan");
            crate::user_partitions::NO_FILE_LOCKS_IN_TEST.set(true);
            let failed = run_pair_full_cycle(config, Some(&store), None, None).await;
            crate::user_partitions::NO_FILE_LOCKS_IN_TEST.set(false);
            let failed = failed.expect_err("an invalid compression level connected");
            assert_eq!(cloud_config::load_cloud_config().remote_folder, "~/docs");
            assert_eq!(failed.placed_key, read_by);
            let now = std::time::Instant::now();
            assert!(crate::cloud_scan_schedule::ledger().pending_full_scan_due(&read_by, now));
        });
    }

    /// A folder a failed Proton Drive mode switch left spelled for the other
    /// mode is not synced: the cycle is refused before it connects. Once the
    /// profile is in that mode, the hold is forgotten and the cycle connects.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_folder_a_failed_mode_switch_left_is_not_synced_until_repaired() {
        use crate::proton_mode_switch::{HeldFolder, ProtonMode, SwitchTargets, UnrepairedSwitch};
        with_scratch_index(async {
            let ftp = scripted_ftp_server("/home/u").await;
            let (_vault_dir, store, _guard) = open_test_vault();
            seed_ftp_profile(&store, "srv_h", ftp.port, None);
            let local = tempfile::tempdir().unwrap();
            let mut config = aerocloud_config(local.path(), "/docs", "srv_h");
            // Refused right after the connect, so a cycle let through ends there.
            config.compress_enabled = true;
            config.compress_level = 99;
            crate::proton_mode_switch::DiskTargets {
                store: &store,
                user_id: None,
            }
            .hold_syncs(&UnrepairedSwitch {
                profile_id: "srv_h".to_string(),
                profile_name: "nas".to_string(),
                to: ProtonMode::Native,
                folders: vec![HeldFolder {
                    pair: None,
                    folder: "/docs".to_string(),
                }],
            })
            .unwrap();

            crate::user_partitions::NO_FILE_LOCKS_IN_TEST.set(true);
            let held = run_pair_full_cycle(config.clone(), Some(&store), None, None).await;
            let held = held.expect_err("a held folder synced").message;
            assert!(held.contains("AeroCloud sync held"), "{held}");
            assert!(
                !held.contains("/docs"),
                "the refusal names the folder: {held}"
            );
            assert!(crate::proton_mode_switch::unrepaired_path().exists());

            // The profile switched to native mode, in the list the connection reads.
            let user = crate::user_partitions::cli_get_active_user(&store)
                .unwrap()
                .expect("the vault has an active user")
                .id;
            crate::user_partitions::cli_update_server_profiles_for_user(
                &store,
                user,
                |profiles: &mut Vec<serde_json::Value>| {
                    profiles[0]["options"]["proton_mode"] = serde_json::json!("native");
                    true
                },
            )
            .unwrap();
            let after = run_pair_full_cycle(config, Some(&store), None, None).await;
            crate::user_partitions::NO_FILE_LOCKS_IN_TEST.set(false);
            let after = after
                .expect_err("an invalid compression level synced")
                .message;
            assert!(!after.contains("AeroCloud sync held"), "{after}");
            assert!(!crate::proton_mode_switch::unrepaired_path().exists());
        });
    }

    /// The profile a plan was prepared for is checked on its own: on a
    /// connection that reports no endpoint (an OAuth provider, a Yandex
    /// profile) to another profile, the pass is refused with the rescan
    /// answer before any provider call, though the config identity, which
    /// leaves the resolved profile out, is the same. The same profile runs.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_plan_is_refused_on_another_profile_without_an_endpoint() {
        with_scratch_index(async {
            let local = tempfile::tempdir().unwrap();
            let mut config = aerocloud_config(local.path(), "/docs", "srv_a");
            config.server_profile_id = None;
            config.resolved_profile_id = Some("srv_a".to_string());
            crate::sync::save_sync_index(&crate::sync::SyncIndex::new(
                local.path().to_string_lossy().into_owned(),
                "/docs".to_string(),
            ))
            .unwrap();
            for (connected_to, runs) in [("srv_b", false), ("srv_a", true)] {
                let name = format!("{connected_to}.txt");
                std::fs::write(local.path().join(&name), b"a").unwrap();
                let changes = LocalChanges {
                    paths: vec![local.path().join(&name)],
                    renames: Vec::new(),
                };
                let plan = match prepare_incremental(
                    &config,
                    &changes,
                    IncrementalHints { compare_size: true },
                )
                .unwrap()
                {
                    IncrementalPrep::Work { plan, .. } => plan,
                    _ => panic!("{connected_to}: expected a work plan"),
                };
                let mut connected = config.clone();
                connected.resolved_profile_id = Some(connected_to.to_string());
                let svc = CloudService::new();
                svc.init(connected).await;
                let mut provider = MemoryProvider::default();
                let outcome = svc
                    .perform_incremental_sync_with_provider(&mut provider, plan, None)
                    .await;
                if runs {
                    assert!(outcome.is_ok(), "{:?}", outcome.err());
                    assert!(provider.stored.contains_key(&format!("/docs/{name}")));
                } else {
                    let err = outcome.err().expect("the plan ran on another profile");
                    assert!(err.contains("another profile or endpoint"), "{err}");
                    assert!(err.contains("discard plan"), "{err}");
                    assert!(provider.stat_calls.is_empty() && provider.stored.is_empty());
                }
            }
        });
    }

    /// A watcher plan reads its baseline before any connection, so before
    /// the Jianguoyun `dav` answer is known: on a connection that opened
    /// another `dav` folder than the one the baseline was made in, the pass
    /// is refused with the rescan answer before any provider call, and the
    /// full scan reads that history as recovery only. A baseline made in the
    /// folder the connection opened runs (review on #1712).
    #[test]
    #[cfg(target_os = "linux")]
    fn a_plan_is_refused_in_another_dav_folder_than_its_baseline() {
        with_scratch_index(async {
            let target = |opened: &str| crate::sync::DavFolderTarget {
                opened: opened.to_string(),
                before_probe: "/".to_string(),
            };
            for (recorded, opened, runs) in [
                (None, "/dav/", false),
                (Some("/dav/"), "/", false),
                (None, "/", true),
                (Some("/dav/"), "/dav/", true),
            ] {
                let local = tempfile::tempdir().unwrap();
                let config = aerocloud_config(local.path(), "/docs", "srv_a");
                let mut baseline = crate::sync::SyncIndex::new(
                    local.path().to_string_lossy().into_owned(),
                    "/docs".to_string(),
                );
                baseline.profile_id = config.server_profile_id.clone();
                baseline.dav_folder = recorded.map(str::to_string);
                crate::sync::save_sync_index(&baseline).unwrap();
                std::fs::write(local.path().join("new.txt"), b"a").unwrap();
                let changes = LocalChanges {
                    paths: vec![local.path().join("new.txt")],
                    renames: Vec::new(),
                };
                let plan = match prepare_incremental(
                    &config,
                    &changes,
                    IncrementalHints { compare_size: true },
                )
                .unwrap()
                {
                    IncrementalPrep::Work { plan, .. } => plan,
                    _ => panic!("{recorded:?} -> {opened}: expected a work plan"),
                };
                let mut svc = CloudService::new();
                svc.dav_folder = Some(target(opened));
                svc.init(config.clone()).await;
                let mut provider = MemoryProvider::default();
                let outcome = svc
                    .perform_incremental_sync_with_provider(&mut provider, plan, None)
                    .await;
                if runs {
                    assert!(
                        outcome.is_ok(),
                        "{recorded:?} -> {opened}: {:?}",
                        outcome.err()
                    );
                    assert!(provider.stored.contains_key("/docs/new.txt"));
                } else {
                    let err = outcome
                        .err()
                        .unwrap_or_else(|| panic!("{recorded:?} -> {opened}: the plan ran"));
                    assert!(err.contains("another dav folder"), "{err}");
                    assert!(err.contains("discard plan"), "{err}");
                    assert!(provider.stat_calls.is_empty() && provider.stored.is_empty());
                    let kept = crate::sync::load_sync_index_for_profile(
                        &local.path().to_string_lossy(),
                        "/docs",
                        config.server_profile_id.as_deref(),
                    )
                    .unwrap()
                    .unwrap();
                    assert_eq!(
                        kept.dav_folder.as_deref(),
                        recorded,
                        "the history is not saved again for the other folder"
                    );
                }
            }
        });
    }

    /// A watcher pass ends by saving the baseline it was planned on. When
    /// another run published the index of the folders since, the pass is
    /// refused with the rescan answer before any provider call, and the newer
    /// index stays. Two passes in a row with nobody in between both run. With
    /// no index at all, intents of a stopped run included, there is no pass to
    /// plan, so none can meet an index that appeared since.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_plan_is_refused_over_an_index_published_since_it_was_made() {
        with_scratch_index(async {
            let local = tempfile::tempdir().unwrap();
            let root = local.path().to_string_lossy().into_owned();
            let config = aerocloud_config(local.path(), "/docs", "srv_a");
            let prepare = |name: &str| {
                std::fs::write(local.path().join(name), b"a").unwrap();
                let changes = LocalChanges {
                    paths: vec![local.path().join(name)],
                    renames: Vec::new(),
                };
                prepare_incremental(&config, &changes, IncrementalHints { compare_size: true })
                    .unwrap()
            };
            let plan = |name: &str| match prepare(name) {
                IncrementalPrep::Work { plan, .. } => plan,
                _ => panic!("{name}: expected a work plan"),
            };
            let none = |name: &str| matches!(prepare(name), IncrementalPrep::FullScanOnly(_));
            assert!(none("one.txt"), "no index");
            crate::sync::begin_sync_intents(&root, "/docs", &["one.txt".into()]).unwrap();
            assert!(none("one.txt"), "intents and no index");

            let mut provider = MemoryProvider::default();
            let run = |plan, mut provider: MemoryProvider| {
                let config = config.clone();
                async move {
                    let svc = CloudService::new();
                    svc.init(config).await;
                    let outcome = svc
                        .perform_incremental_sync_with_provider(&mut provider, plan, None)
                        .await;
                    (outcome.map(|_| ()), provider)
                }
            };
            let first = full_cycle(&mut provider, config.clone()).await;
            assert!(first.errors.is_empty(), "{:?}", first.errors);
            for name in ["two.txt", "three.txt"] {
                let outcome;
                (outcome, provider) = run(plan(name), provider).await;
                assert!(outcome.is_ok(), "{name}, nobody in between: {outcome:?}");
                assert!(provider.stored.contains_key(&format!("/docs/{name}")));
            }

            let late = plan("four.txt");
            let mut other = crate::sync::load_sync_index_for_profile(
                &root,
                "/docs",
                config.server_profile_id.as_deref(),
            )
            .unwrap()
            .unwrap();
            other.files.get_mut("two.txt").unwrap().size = 99;
            other.last_sync = Utc::now();
            crate::sync::save_sync_index(&other).unwrap();
            let file = crate::sync::sync_index_dir()
                .unwrap()
                .join(crate::sync::index_filename(&root, "/docs"));
            let published = std::fs::read(&file).unwrap();
            provider.stat_calls.clear();
            let (outcome, provider) = run(late, provider).await;
            assert!(
                std::fs::read(&file).unwrap() == published,
                "the newer index was replaced"
            );
            let err = outcome.expect_err("the pass ran on an older baseline");
            assert!(err.contains("discard plan"), "{err}");
            assert!(provider.stat_calls.is_empty());
            assert!(!provider.stored.contains_key("/docs/four.txt"));
        });
    }

    /// A hand-set absolute remote folder outside the overlay anchor is
    /// refused the same way: nothing uploads cleartext beside the vault.
    #[test]
    #[cfg(target_os = "linux")]
    fn full_cycle_refuses_an_absolute_folder_outside_the_overlay_scope() {
        with_scratch_index(async {
            let ftp = scripted_ftp_server("/home/u").await;
            let (_vault_dir, store, _guard) = open_test_vault();
            let overlay = serde_json::json!({
                "enabled": true,
                "kind": "aerocrypt",
                "remoteScope": "/docs",
                "withHeader": false,
            });
            seed_ftp_profile(&store, "srv_elsewhere", ftp.port, Some(overlay));
            seed_aerocrypt_overlay(&store, "srv_elsewhere");
            let local = tempfile::tempdir().unwrap();
            std::fs::write(local.path().join("note.txt"), b"hello").unwrap();
            let config = aerocloud_config(local.path(), "/altrove", "srv_elsewhere");

            let err = run_pair_full_cycle(config, Some(&store), None, None)
                .await
                .unwrap_err();
            // The refusal says why, and names neither folder: a path may
            // carry a password or a token.
            assert!(
                err.message
                    .contains("outside the profile's encrypted overlay folder")
                    && !err.message.contains("/altrove")
                    && !err.message.contains("/docs"),
                "the refusal must say why without naming the folders: {}",
                err.message
            );
            let log = ftp.log.lock().unwrap().join("\n");
            assert!(!log.contains("STOR"), "no upload may happen:\n{log}");
        });
    }

    /// A manual first "Sync now" on a `~/...` folder records its full scan
    /// under the key of the folder the connect placed and saved, the key the
    /// scheduler reads on its next tick: the interval and the provider's
    /// floor hold the next scheduled scan back, and a full scan asked for
    /// under the `~` key before the placement is answered, not left pending.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_manual_first_sync_records_its_scan_under_the_placed_key() {
        with_scratch_index(async {
            let ftp = scripted_ftp_server("/home/u").await;
            let (_vault_dir, store, _guard) = open_test_vault();
            seed_ftp_profile(&store, "srv_manual", ftp.port, None);
            let local = tempfile::tempdir().unwrap();
            let config = aerocloud_config(local.path(), "~/docs", "srv_manual");
            cloud_config::with_cloud_config_mut(|stored| {
                *stored = config.clone();
                Ok(())
            })
            .unwrap();
            let tilde_key = crate::cloud_scan_schedule::pair_key(&config);
            crate::cloud_scan_schedule::ledger()
                .request_full_scan(&tilde_key, "the watcher lost events");
            let start = std::time::Instant::now();

            sync_one_config(config.clone(), Some(&store), None, false, None)
                .await
                .unwrap_or_else(|e| panic!("{e}"));

            let reloaded = cloud_config::load_cloud_config();
            assert_eq!(reloaded.remote_folder, "/home/u/docs");
            let placed_key = crate::cloud_scan_schedule::pair_key(&reloaded);
            assert_ne!(placed_key, tilde_key);
            let five_minutes = Duration::from_secs(5 * 60);
            let ledger = crate::cloud_scan_schedule::ledger();
            assert!(!ledger.scheduled_full_scan_due(&placed_key, start, five_minutes));
            assert!(ledger.scheduled_full_scan_due(
                &placed_key,
                start + five_minutes + Duration::from_secs(60),
                five_minutes
            ));
            assert!(!ledger.pending_full_scan_due(&placed_key, start + five_minutes));
            // The ledger is shared by the process: only this pair's keys are read.
            assert!(
                !ledger.pending_full_scan_due(&tilde_key, start + five_minutes),
                "nothing pends under the `~` key"
            );
        });
    }

    /// A watcher plan prepared while the remote folder still read `~/docs`
    /// is refused once the connect places it: the pass fails closed before
    /// any write, asks for a full scan, and the next full cycle syncs the
    /// placed absolute folder. The history kept under `~/docs` belongs to the
    /// folder an older build opened by sending `~/docs` as written, which many
    /// servers open as a folder literally named `~`: a file it lists that is
    /// missing from `/home/u/docs` is uploaded, never deleted locally. The
    /// placement is saved, so the passes after the scan stay incremental.
    #[test]
    #[cfg(target_os = "linux")]
    fn incremental_plan_prepared_on_the_tilde_form_is_refused_then_full_scanned() {
        with_scratch_index(async {
            let ftp = scripted_ftp_server("/home/u").await;
            let (_vault_dir, store, _guard) = open_test_vault();
            seed_ftp_profile(&store, "srv_plan", ftp.port, None);
            let local = tempfile::tempdir().unwrap();
            // A baseline the pair would have from before placement existed,
            // keyed on the `~` form, plus a local file the watcher reports.
            // `old.txt` is unchanged since that baseline, so read against it
            // the file would only be missing remotely.
            std::fs::write(local.path().join("old.txt"), b"old").unwrap();
            std::fs::File::options()
                .write(true)
                .open(local.path().join("old.txt"))
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000))
                .unwrap();
            let mut index = crate::sync::SyncIndex::new(
                local.path().to_string_lossy().into_owned(),
                "~/docs".to_string(),
            );
            index.files.insert(
                "old.txt".to_string(),
                crate::sync::SyncIndexEntry {
                    size: 3,
                    modified: chrono::DateTime::<chrono::Utc>::from_timestamp(1_700_000_000, 0),
                    is_dir: false,
                    uploaded_at: None,
                },
            );
            crate::sync::save_sync_index(&index).unwrap();
            std::fs::write(local.path().join("new.txt"), b"new").unwrap();

            let config = aerocloud_config(local.path(), "~/docs", "srv_plan");
            cloud_config::with_cloud_config_mut(|stored| {
                *stored = config.clone();
                Ok(())
            })
            .unwrap();
            let changes = LocalChanges {
                paths: vec![local.path().join("new.txt")],
                renames: Vec::new(),
            };
            let prep = prepare_incremental_with_store(
                &config,
                Some(&store),
                &changes,
                IncrementalHints { compare_size: true },
            )
            .unwrap();
            let plan = match prep {
                IncrementalPrep::Work { plan, .. } => plan,
                IncrementalPrep::Settled { .. } => {
                    panic!("expected a work plan, every path settled")
                }
                IncrementalPrep::FullScanOnly(reason) => {
                    panic!("expected a work plan, full scan only: {reason}")
                }
            };

            let err =
                run_pair_incremental_cycle(config.clone(), Some(&store), None, plan, false, None)
                    .await
                    .unwrap_err();
            assert!(
                err.message.contains("configuration changed"),
                "the stale plan must be refused: {}",
                err.message
            );
            assert!(
                err.needs_full_scan,
                "the worker must answer the refusal with a full scan"
            );
            // The worker asks the full scan under the key of the config the
            // connect opened, not the `~` key it computed before the cycle:
            // the pending request must land where the next turn's reloaded
            // config will look for it.
            let tilde_key = crate::cloud_scan_schedule::pair_key(&config);
            let mut placed = config.clone();
            placed.remote_folder = "/home/u/docs".to_string();
            let placed_key = crate::cloud_scan_schedule::pair_key(&placed);
            assert_eq!(
                err.placed_key, placed_key,
                "the error must carry the key of the config the connect opened"
            );
            let mut ledger = crate::cloud_scan_schedule::ScanLedger::default();
            ledger.request_full_scan(&err.placed_key, &err.message);
            let now = std::time::Instant::now();
            assert!(
                ledger.pending_full_scan_due(&placed_key, now),
                "the placed pair waits for its full scan"
            );
            assert!(
                !ledger.pending_full_scan_due(&tilde_key, now),
                "nothing may pend under the `~` key the config no longer has"
            );
            let log = ftp.log.lock().unwrap().join("\n");
            assert!(
                !log.contains("STOR"),
                "the refused pass wrote nothing:\n{log}"
            );

            // The next cycle is the full scan the worker asked for, on the
            // placed absolute folder.
            let report = run_pair_full_cycle(config, Some(&store), None, None)
                .await
                .unwrap();
            assert!(
                report.result.errors.is_empty(),
                "{:?}",
                report.result.errors
            );
            // Every ledger write of the cycle lands under the placed key:
            // the scan just run answers the placed pair's schedule, and the
            // `~` key the config no longer has stays untouched.
            assert_eq!(report.placed_key, placed_key);
            ledger.record_full_scan(&report.placed_key, now);
            if let Some(traits) = report.traits {
                ledger.learn(&report.placed_key, traits);
            }
            let user_interval = std::time::Duration::from_secs(5 * 60);
            assert!(
                !ledger.scheduled_full_scan_due(&placed_key, now, user_interval),
                "the placed pair just scanned"
            );
            assert!(
                ledger.scheduled_full_scan_due(&tilde_key, now, user_interval),
                "nothing may be recorded under the `~` key"
            );
            let log = ftp.log.lock().unwrap().join("\n");
            assert!(log.contains("/home/u/docs"), "commands:\n{log}");
            assert!(!log.contains('~'), "commands:\n{log}");
            // The file the `~` history lists, unchanged locally and absent
            // from the placed folder, is uploaded, never deleted locally.
            assert!(local.path().join("old.txt").exists());
            assert!(
                log.lines()
                    .any(|command| command.starts_with("STOR") && command.contains("old.txt")),
                "commands:\n{log}"
            );

            // The connect saved the placed folder, so the watcher's next
            // plans carry its identity and run as incremental passes.
            let stored = cloud_config::load_cloud_config_strict().unwrap();
            assert_eq!(stored.remote_folder, "/home/u/docs");
            for name in ["second.txt", "third.txt"] {
                std::fs::write(local.path().join(name), name.as_bytes()).unwrap();
                let changes = LocalChanges {
                    paths: vec![local.path().join(name)],
                    renames: Vec::new(),
                };
                let plan = match prepare_incremental_with_store(
                    &stored,
                    Some(&store),
                    &changes,
                    IncrementalHints { compare_size: true },
                )
                .unwrap()
                {
                    IncrementalPrep::Work { plan, .. } => plan,
                    _ => panic!("{name}: expected a work plan"),
                };
                let report = run_pair_incremental_cycle(
                    stored.clone(),
                    Some(&store),
                    None,
                    plan,
                    false,
                    None,
                )
                .await
                .unwrap_or_else(|e| panic!("{name}: {}", e.message));
                assert!(!report.ran_full_scan, "{name}");
                assert_eq!(report.placed_key, placed_key, "{name}");
            }
            let log = ftp.log.lock().unwrap().join("\n");
            assert!(
                log.lines()
                    .any(|command| command.starts_with("STOR") && command.contains("third.txt")),
                "commands:\n{log}"
            );
        });
    }

    /// A watcher plan runs only on the profile and the endpoint it was
    /// prepared for. Another profile taking the saved name, or the same
    /// profile edited to another server, refuses the pass with the rescan
    /// answer before any command names a file; the same profile on the same
    /// server runs it.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_watcher_plan_runs_only_on_the_profile_and_endpoint_it_was_prepared_for() {
        with_scratch_index(async {
            let ftp = scripted_ftp_server("/home/u").await;
            let other = scripted_ftp_server("/home/u").await;
            let (_vault_dir, store, _guard) = open_test_vault();
            seed_ftp_profile(&store, "srv_a", ftp.port, None);
            // After the first read the list lives in the account's partition:
            // an edit is written there, as the profile editor writes it.
            let save_profile = |id: &str, port: u16| {
                let mut profiles =
                    crate::user_partitions::mcp_list_active_server_profiles(&store).unwrap();
                profiles[0]["id"] = serde_json::json!(id);
                profiles[0]["port"] = serde_json::json!(port);
                let mut conn = crate::user_partitions::open_or_init_cli().unwrap();
                let root_key = store.derive_user_partition_wrapping_key();
                crate::user_partitions::replace_active_server_profiles(
                    &mut conn, &root_key, &profiles,
                )
                .unwrap();
                store.store(&format!("server_{id}"), "pw").unwrap();
            };
            let local = tempfile::tempdir().unwrap();
            // By name, as a config the setup saved before ids is: the name
            // can pass to another profile.
            let mut config = aerocloud_config(local.path(), "/home/u/docs", "srv_a");
            config.server_profile_id = None;
            cloud_config::with_cloud_config_mut(|stored| {
                *stored = config.clone();
                Ok(())
            })
            .unwrap();
            run_pair_full_cycle(config.clone(), Some(&store), None, None)
                .await
                .unwrap_or_else(|e| panic!("full scan: {}", e.message));
            let prepare = |name: &str| {
                std::fs::write(local.path().join(name), name.as_bytes()).unwrap();
                let changes = LocalChanges {
                    paths: vec![local.path().join(name)],
                    renames: Vec::new(),
                };
                match prepare_incremental_with_store(
                    &config,
                    Some(&store),
                    &changes,
                    IncrementalHints { compare_size: true },
                )
                .unwrap()
                {
                    IncrementalPrep::Work { plan, .. } => plan,
                    _ => panic!("{name}: expected a work plan"),
                }
            };
            let touched = |log: &[String]| {
                log.iter()
                    .filter(|command| {
                        [
                            "STOR", "RETR", "RNFR", "RNTO", "DELE", "MKD", "RMD", "MLST", "SIZE",
                            "MDTM", "MFMT",
                        ]
                        .iter()
                        .any(|verb| command.starts_with(verb))
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            };

            // The same profile on the same server: the pass runs.
            let plan = prepare("same.txt");
            let report =
                run_pair_incremental_cycle(config.clone(), Some(&store), None, plan, false, None)
                    .await
                    .unwrap_or_else(|e| panic!("unchanged: {}", e.message));
            assert!(!report.ran_full_scan);
            assert!(ftp
                .log
                .lock()
                .unwrap()
                .iter()
                .any(|command| command.starts_with("STOR") && command.contains("same.txt")));

            // The same profile edited to another server since the plan.
            let plan = prepare("host.txt");
            save_profile("srv_a", other.port);
            let before = ftp.log.lock().unwrap().len();
            let err =
                run_pair_incremental_cycle(config.clone(), Some(&store), None, plan, false, None)
                    .await
                    .unwrap_err();
            assert!(
                err.message.contains("another profile or endpoint"),
                "{}",
                err.message
            );
            assert!(
                err.needs_full_scan,
                "the worker must answer with a full scan"
            );
            let log = other.log.lock().unwrap().clone();
            assert!(
                log.iter().any(|command| command.starts_with("USER")),
                "{log:?}"
            );
            assert_eq!(touched(&log), Vec::<String>::new(), "{log:?}");
            assert_eq!(ftp.log.lock().unwrap().len(), before);
            save_profile("srv_a", ftp.port);

            // Another profile under the saved name, on the same server and
            // account (so the endpoint alone would not tell them apart).
            let plan = prepare("who.txt");
            save_profile("srv_b", ftp.port);
            let before = ftp.log.lock().unwrap().len();
            let err =
                run_pair_incremental_cycle(config.clone(), Some(&store), None, plan, false, None)
                    .await
                    .unwrap_err();
            assert!(
                err.message.contains("another profile or endpoint"),
                "{}",
                err.message
            );
            assert!(
                err.needs_full_scan,
                "the worker must answer with a full scan"
            );
            let log = ftp.log.lock().unwrap()[before..].to_vec();
            assert!(
                log.iter().any(|command| command.starts_with("USER")),
                "{log:?}"
            );
            assert_eq!(touched(&log), Vec::<String>::new(), "{log:?}");
        });
    }

    /// A full scan, then two watcher passes, each as the background worker
    /// runs it: the config `enabled_cloud_configs` reads, a plan prepared
    /// from it, and the incremental cycle on that plan. Both passes must run
    /// as passes: one refused for a changed configuration is answered with a
    /// full scan, and the next pass is refused again.
    async fn scan_then_two_watcher_passes(
        store: &credential_store::CredentialStore,
        local: &std::path::Path,
        ftp: &ScriptedFtp,
        plans_with: &str,
    ) {
        let configs = crate::enabled_cloud_configs();
        assert_eq!(configs.len(), 1, "one enabled config");
        run_pair_full_cycle(configs[0].clone(), Some(store), None, None)
            .await
            .unwrap_or_else(|e| panic!("full scan: {}", e.message));
        for name in ["first.txt", "second.txt"] {
            std::fs::write(local.join(name), name.as_bytes()).unwrap();
            let config = crate::enabled_cloud_configs().remove(0);
            let changes = LocalChanges {
                paths: vec![local.join(name)],
                renames: Vec::new(),
            };
            let plan = match prepare_incremental_with_store(
                &config,
                Some(store),
                &changes,
                IncrementalHints { compare_size: true },
            )
            .unwrap()
            {
                IncrementalPrep::Work { plan, .. } => plan,
                _ => panic!("{name}: expected a work plan"),
            };
            let report = run_pair_incremental_cycle(config, Some(store), None, plan, false, None)
                .await
                .unwrap_or_else(|e| panic!("{name}: the pass was refused: {}", e.message));
            assert!(!report.ran_full_scan, "{name}: a pass, not a full scan");
        }
        let log = ftp.log.lock().unwrap().join("\n");
        assert!(
            log.lines()
                .any(|command| command.starts_with("STOR") && command.contains("second.txt")),
            "commands:\n{log}"
        );
        assert_eq!(
            crate::enabled_cloud_configs()[0].protocol_type,
            plans_with,
            "the protocol the watcher plans with"
        );
    }

    /// The legacy config, with no folder pairs, saved with the default
    /// `"ftp"` on a profile that speaks another protocol (here the reverse,
    /// `"sftp"` stored on an FTP profile, so the scripted server answers):
    /// the watcher plans with the protocol the connect takes, so its passes
    /// are not refused. Before, only the pair branch took it, and every pass
    /// of a legacy config was refused and paid a full remote scan.
    #[test]
    #[cfg(target_os = "linux")]
    fn legacy_config_with_a_stale_protocol_keeps_its_watcher_passes_incremental() {
        with_scratch_index(async {
            let ftp = scripted_ftp_server("/home/u").await;
            let (_vault_dir, store, _guard) = open_test_vault();
            seed_ftp_profile(&store, "srv_w", ftp.port, None);
            let local = tempfile::tempdir().unwrap();
            let mut config = aerocloud_config(local.path(), "/home/u/docs", "srv_w");
            config.protocol_type = "sftp".to_string();
            cloud_config::with_cloud_config_mut(|stored| {
                *stored = config.clone();
                Ok(())
            })
            .unwrap();
            scan_then_two_watcher_passes(&store, local.path(), &ftp, "ftp").await;
        });
    }

    /// The same on a folder pair, so both branches of
    /// `enabled_cloud_configs` leave with the saved profile's protocol.
    #[test]
    #[cfg(target_os = "linux")]
    fn pair_with_a_stale_protocol_keeps_its_watcher_passes_incremental() {
        with_scratch_index(async {
            let ftp = scripted_ftp_server("/home/u").await;
            let (_vault_dir, store, _guard) = open_test_vault();
            seed_ftp_profile(&store, "srv_w", ftp.port, None);
            let local = tempfile::tempdir().unwrap();
            let mut pair = cloud_pairs::new_cloud_path_pair(
                "p1".into(),
                "docs".into(),
                local.path().to_path_buf(),
                "/home/u/docs".into(),
                "nas".into(),
            );
            pair.protocol_type = "sftp".to_string();
            cloud_pairs::with_cloud_pairs_mut(|pairs| {
                pairs.pairs = vec![pair];
                Ok(())
            })
            .unwrap();
            scan_then_two_watcher_passes(&store, local.path(), &ftp, "ftp").await;
        });
    }

    /// The worker keys a pair by the profile its config selects, resolved by
    /// the rule the connect uses. Profile A has id `srv_a` and name `srv_b`,
    /// profile B has id `srv_b`: a config naming `srv_b` selects A, so it
    /// shares A's key and never B's. Of two profiles named `nas`, a config
    /// naming `nas` selects the first and shares only its key.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_worker_keys_a_pair_by_the_profile_its_config_selects() {
        with_scratch_index(async {
            let (_vault_dir, store, _guard) = open_test_vault();
            let key_of = |server_profile: &str, id: Option<&str>| {
                let config = CloudConfig {
                    enabled: true,
                    server_profile: server_profile.to_string(),
                    server_profile_id: id.map(str::to_string),
                    local_folder: "/sync/a".into(),
                    remote_folder: "/docs".to_string(),
                    ..Default::default()
                };
                cloud_config::with_cloud_config_mut(|stored| {
                    *stored = config.clone();
                    Ok(())
                })
                .unwrap();
                crate::cloud_scan_schedule::pair_key(&crate::enabled_cloud_configs()[0])
            };
            set_saved_profiles(&store, &[("srv_a", "srv_b"), ("srv_b", "Backup")]);
            assert_eq!(key_of("srv_b", None), key_of("Backup", Some("srv_a")));
            assert_ne!(key_of("srv_b", None), key_of("Backup", Some("srv_b")));
            set_saved_profiles(&store, &[("p1", "nas"), ("p2", "nas")]);
            assert_eq!(key_of("nas", None), key_of("nas", Some("p1")));
            assert_ne!(key_of("nas", None), key_of("nas", Some("p2")));
        });
    }

    /// A name-only config read while the vault was locked is keyed by its
    /// name; once the vault opens it is keyed by its profile's id. The full
    /// scan the watcher asked for under the first key is still due under the
    /// second, so the scheduler runs it instead of an incremental pass, and
    /// nothing stays pending under a key no config has.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_full_scan_asked_before_the_vault_opened_is_kept_for_the_resolved_key() {
        with_scratch_index(async {
            let config = CloudConfig {
                enabled: true,
                server_profile: "nas".to_string(),
                local_folder: "/sync/unlock-test".into(),
                remote_folder: "/docs".to_string(),
                ..Default::default()
            };
            let stored = config.clone();
            cloud_config::with_cloud_config_mut(move |disk| {
                *disk = stored;
                Ok(())
            })
            .unwrap();
            let locked_key = crate::cloud_scan_schedule::pair_key(&config);
            assert!(locked_key.starts_with("name:"), "{locked_key}");
            crate::cloud_scan_schedule::ledger()
                .request_full_scan(&locked_key, "the watcher lost events");

            let (_vault_dir, store, _guard) = open_test_vault();
            set_saved_profiles(&store, &[("srv_u", "nas")]);
            let resolved = crate::enabled_cloud_configs().remove(0);
            let key = crate::cloud_scan_schedule::pair_key(&resolved);
            assert!(key.starts_with("id:srv_u"), "{key}");
            let ledger = crate::cloud_scan_schedule::ledger();
            let job = crate::cloud_scan_schedule::choose_pair_job(
                &ledger,
                &key,
                std::time::Instant::now(),
                std::time::Duration::from_secs(3600),
                false,
                false,
                true,
            );
            assert_eq!(job, crate::cloud_scan_schedule::PairJob::FullScan);
            assert!(!ledger.pending_full_scan_due(&locked_key, std::time::Instant::now()));
        });
    }

    /// A saved profile with no protocol leaves the stored one, which the
    /// connect then speaks too, so the passes stay incremental. A config
    /// whose profile is gone keeps its stored protocol as well, and its cycle
    /// fails before connecting without asking a full scan, so nothing loops.
    #[test]
    #[cfg(target_os = "linux")]
    fn legacy_config_without_a_saved_protocol_keeps_the_stored_one() {
        with_scratch_index(async {
            let ftp = scripted_ftp_server("/home/u").await;
            let (_vault_dir, store, _guard) = open_test_vault();
            seed_ftp_profile(&store, "srv_w", ftp.port, None);
            let mut profiles: Vec<serde_json::Value> =
                serde_json::from_str(&store.get("config_server_profiles").unwrap()).unwrap();
            profiles[0].as_object_mut().unwrap().remove("protocol");
            store
                .store(
                    "config_server_profiles",
                    &serde_json::json!(profiles).to_string(),
                )
                .unwrap();
            let local = tempfile::tempdir().unwrap();
            let config = aerocloud_config(local.path(), "/home/u/docs", "srv_w");
            cloud_config::with_cloud_config_mut(|stored| {
                *stored = config.clone();
                Ok(())
            })
            .unwrap();
            scan_then_two_watcher_passes(&store, local.path(), &ftp, "ftp").await;

            let mut gone = config.clone();
            gone.server_profile = "gone".to_string();
            gone.server_profile_id = Some("srv_gone".to_string());
            gone.protocol_type = "sftp".to_string();
            cloud_config::with_cloud_config_mut(|stored| {
                *stored = gone.clone();
                Ok(())
            })
            .unwrap();
            let configs = crate::enabled_cloud_configs();
            assert_eq!(configs[0].protocol_type, "sftp", "the stored protocol");
            let err = run_pair_full_cycle(configs[0].clone(), Some(&store), None, None)
                .await
                .unwrap_err();
            assert!(!err.needs_full_scan, "{}", err.message);
        });
    }

    const GONE_REMOTE: &str = "/gone-on-both";

    /// A Skip/Identical/mirrored bookkeeping entry is not a transfer receipt.
    #[test]
    #[cfg(target_os = "linux")]
    fn update_never_transferred_pairs_remain_protected_after_source_deletion() {
        with_scratch_index(async {
            for upload in [true, false] {
                for kind in ["newer", "identical", "mirrored"] {
                    let root = tempfile::tempdir().unwrap();
                    let config = CloudConfig {
                        enabled: true,
                        update_only: true,
                        preserve_remote_deletes: false,
                        sync_direction: if upload {
                            CompareDirection::LocalToRemote
                        } else {
                            CompareDirection::RemoteToLocal
                        },
                        local_folder: root.path().into(),
                        remote_folder: "/proof".into(),
                        ..Default::default()
                    };
                    let local_key = if kind == "mirrored" {
                        "café.txt"
                    } else {
                        "photo"
                    };
                    let remote_key = if kind == "mirrored" {
                        "cafe\u{301}.txt"
                    } else {
                        "photo"
                    };
                    let mut provider = MemoryProvider::default();
                    let local_path = root.path().join(local_key);
                    let remote_path = format!("/proof/{remote_key}");
                    let source = b"old bytes";
                    let destination = if kind == "newer" {
                        &b"sole newer copy"[..]
                    } else {
                        &source[..]
                    };
                    std::fs::write(&local_path, if upload { &source[..] } else { destination })
                        .unwrap();
                    let local_time = if !upload && kind == "newer" {
                        1_800_000_000
                    } else {
                        1_700_000_000
                    };
                    filetime::set_file_mtime(
                        &local_path,
                        filetime::FileTime::from_unix_time(local_time, 0),
                    )
                    .unwrap();
                    let remote_time = if upload && kind == "newer" {
                        1_800_000_000
                    } else {
                        1_700_000_000
                    };
                    provider.stored.insert(
                        remote_path.clone(),
                        (
                            (if upload { destination } else { &source[..] }).to_vec(),
                            DateTime::<Utc>::from_timestamp(remote_time, 0)
                                .unwrap()
                                .to_rfc3339(),
                        ),
                    );
                    // A syncable companion keeps empty-source protection from masking missing provenance.
                    std::fs::write(root.path().join("keep"), b"keep").unwrap();
                    filetime::set_file_mtime(
                        root.path().join("keep"),
                        filetime::FileTime::from_unix_time(1_700_000_000, 0),
                    )
                    .unwrap();
                    provider.stored.insert(
                        "/proof/keep".into(),
                        (
                            b"keep".to_vec(),
                            DateTime::<Utc>::from_timestamp(1_700_000_000, 0)
                                .unwrap()
                                .to_rfc3339(),
                        ),
                    );
                    let svc = CloudService::new();
                    svc.init(config.clone()).await;
                    let first = svc
                        .perform_full_sync_with_provider(&mut provider)
                        .await
                        .unwrap();
                    assert_eq!(first.uploaded + first.downloaded, 0, "{upload}/{kind}");
                    assert!(svc.load_index(&config).unwrap().cloud_receipts.is_empty());
                    if upload {
                        std::fs::remove_file(&local_path).unwrap();
                    } else {
                        provider.stored.remove(&remote_path);
                    }
                    for _ in 0..3 {
                        let preview = svc
                            .preview_full_sync_with_provider(&mut provider)
                            .await
                            .unwrap();
                        let result = svc
                            .perform_full_sync_with_provider(&mut provider)
                            .await
                            .unwrap();
                        assert_eq!((preview.deleted, result.deleted), (0, 0), "{upload}/{kind}");
                        assert!(
                            result.skipped_details.iter().any(|row| row.needs_review),
                            "{upload}/{kind}"
                        );
                        let kept = if upload {
                            provider.stored[&remote_path].0.clone()
                        } else {
                            std::fs::read(&local_path).unwrap()
                        };
                        assert_eq!(kept, destination);
                        assert!(svc.load_index(&config).unwrap().cloud_receipts.is_empty());
                    }
                }
            }
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn update_legacy_v2_slash_bookkeeping_never_authorizes_a_delete() {
        with_scratch_index(async {
            for upload in [true, false] {
                let root = tempfile::tempdir().unwrap();
                let config = CloudConfig {
                    enabled: true,
                    update_only: true,
                    preserve_remote_deletes: false,
                    sync_direction: if upload {
                        CompareDirection::LocalToRemote
                    } else {
                        CompareDirection::RemoteToLocal
                    },
                    local_folder: root.path().into(),
                    remote_folder: "/legacy".into(),
                    ..Default::default()
                };
                let mut provider = MemoryProvider::default();
                let mut legacy =
                    SyncIndex::new(root.path().to_string_lossy().into_owned(), "/legacy".into());
                legacy.version = 2;
                legacy.files.insert(
                    "photo".into(),
                    SyncIndexEntry {
                        size: 9,
                        modified: DateTime::<Utc>::from_timestamp(1_700_000_000, 0),
                        is_dir: false,
                        uploaded_at: None,
                    },
                );
                let raw = serde_json::to_string(&legacy).unwrap();
                assert!(!raw.contains("cloud_receipts"));
                save_sync_index(&serde_json::from_str(&raw).unwrap()).unwrap();
                if upload {
                    provider.put("/legacy/photo", b"sole copy");
                } else {
                    std::fs::write(root.path().join("photo"), b"sole copy").unwrap();
                }
                std::fs::write(root.path().join("keep"), b"keep").unwrap();
                provider.put("/legacy/keep", b"keep");
                let svc = CloudService::new();
                svc.init(config.clone()).await;
                for _ in 0..3 {
                    let result = svc
                        .perform_full_sync_with_provider(&mut provider)
                        .await
                        .unwrap();
                    assert_eq!(result.deleted, 0);
                    assert!(result
                        .skipped_details
                        .iter()
                        .any(|row| row.path == "photo" && row.needs_review));
                    assert!(!svc
                        .load_index(&config)
                        .unwrap()
                        .cloud_receipts
                        .contains_key("photo"));
                }
            }
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn update_changed_transferred_destination_is_kept_with_its_original_receipt() {
        with_scratch_index(async {
            for upload in [true, false] {
                let root = tempfile::tempdir().unwrap();
                let config = CloudConfig {
                    enabled: true,
                    update_only: true,
                    preserve_remote_deletes: false,
                    sync_direction: if upload {
                        CompareDirection::LocalToRemote
                    } else {
                        CompareDirection::RemoteToLocal
                    },
                    local_folder: root.path().into(),
                    remote_folder: "/changed".into(),
                    ..Default::default()
                };
                let mut provider = MemoryProvider::default();
                for key in ["photo", "keep"] {
                    if upload {
                        std::fs::write(root.path().join(key), b"sent bytes").unwrap();
                    } else {
                        provider.put(&format!("/changed/{key}"), b"sent bytes");
                    }
                }
                let svc = CloudService::new();
                svc.init(config.clone()).await;
                let first = svc
                    .perform_full_sync_with_provider(&mut provider)
                    .await
                    .unwrap();
                assert!(first.errors.is_empty(), "{:?}", first.errors);
                let prior = svc.load_index(&config).unwrap();
                assert!(prior.cloud_receipts.contains_key("photo"), "{upload}");
                let receipt = serde_json::to_value(&prior.cloud_receipts["photo"]).unwrap();
                if upload {
                    provider.put("/changed/photo", b"new phone modification");
                    std::fs::remove_file(root.path().join("photo")).unwrap();
                } else {
                    std::fs::write(root.path().join("photo"), b"new local modification").unwrap();
                    provider.stored.remove("/changed/photo");
                }
                for _ in 0..3 {
                    let result = svc
                        .perform_full_sync_with_provider(&mut provider)
                        .await
                        .unwrap();
                    assert_eq!(result.deleted, 0);
                    assert!(
                        result.skipped_details.iter().any(|row| row.path == "photo"
                            && row.needs_review
                            && row.reason.contains("Destination changed")),
                        "{:?}",
                        result.skipped_details
                    );
                    assert_eq!(
                        serde_json::to_value(
                            &svc.load_index(&config).unwrap().cloud_receipts["photo"]
                        )
                        .unwrap(),
                        receipt
                    );
                }
            }
        });
    }

    /// A replacement root cannot inherit proof captured after a transfer from the original tree.
    #[test]
    #[cfg(target_os = "linux")]
    fn update_receipt_writeback_cannot_rebind_a_completed_transfer_to_a_replaced_root() {
        with_scratch_index(async {
            for upload in [true, false] {
                let base = tempfile::tempdir().unwrap();
                let root = base.path().join("active");
                std::fs::create_dir(&root).unwrap();
                std::fs::write(root.join("keep"), b"keep").unwrap();
                let config = CloudConfig {
                    enabled: true,
                    update_only: true,
                    preserve_remote_deletes: false,
                    local_folder: root.clone(),
                    remote_folder: "/root-swap".into(),
                    sync_direction: if upload {
                        CompareDirection::LocalToRemote
                    } else {
                        CompareDirection::RemoteToLocal
                    },
                    ..Default::default()
                };
                let mut provider = MemoryProvider::default();
                provider.put("/root-swap/keep", b"keep");
                if upload {
                    std::fs::write(root.join("photo"), b"actual transfer").unwrap();
                } else {
                    provider.put("/root-swap/photo", b"actual transfer");
                }
                let svc = CloudService::new();
                svc.init(config.clone()).await;
                let plan = svc
                    .build_sync_plan_with_provider(&mut provider, &config, false)
                    .await
                    .unwrap();
                for row in &plan.comparisons {
                    svc.process_comparison_with_provider(
                        &mut provider,
                        &config,
                        row,
                        plan.update_policy,
                    )
                    .await
                    .unwrap();
                }
                let files =
                    svc.post_sync_baseline(&plan.comparisons, &config, None, plan.update_policy);
                let original = svc.receipts_after(
                    &plan.comparisons,
                    &config,
                    None,
                    &files,
                    plan.update_policy.root_identity,
                );
                assert!(original.contains_key("photo"));
                std::fs::rename(&root, base.path().join("original")).unwrap();
                std::fs::create_dir(&root).unwrap();
                let replacement = svc.receipts_after(
                    &plan.comparisons,
                    &config,
                    None,
                    &files,
                    plan.update_policy.root_identity,
                );
                assert!(
                    replacement.is_empty(),
                    "a completed transfer must not mint proof for another physical root"
                );
                let mut prior = SyncIndex::new(
                    root.to_string_lossy().into_owned(),
                    config.remote_folder.clone(),
                );
                prior.files = files.clone();
                prior.cloud_receipts = original.clone();
                let prior_svc = CloudService::new();
                let kept = prior_svc.receipts_after(
                    &plan.comparisons,
                    &config,
                    Some(&prior),
                    &files,
                    plan.update_policy.root_identity,
                );
                assert_eq!(
                    serde_json::to_value(&kept).unwrap(),
                    serde_json::to_value(&original).unwrap(),
                    "old proof keeps its original scope"
                );
                prior.cloud_receipts = kept;
                prior_svc.remember_cloud_receipts(Some(&prior));
                let row = plan
                    .comparisons
                    .iter()
                    .find(|row| row.relative_path == "photo")
                    .unwrap();
                assert!(prior_svc.cloud_receipt_for(&config, row).is_none());
                prior_svc.revoke_cloud_receipt(row);
                let revoked = prior_svc.receipts_after(
                    &plan.comparisons,
                    &config,
                    Some(&prior),
                    &files,
                    plan.update_policy.root_identity,
                );
                assert!(
                    !revoked.contains_key("photo"),
                    "root change must not bypass persisted revocation"
                );
            }
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn update_transient_account_identity_preserves_proof_without_minting() {
        with_scratch_index(async {
            for upload in [true, false] {
                let root = tempfile::tempdir().unwrap();
                let config = CloudConfig {
                    enabled: true,
                    update_only: true,
                    preserve_remote_deletes: false,
                    local_folder: root.path().into(),
                    remote_folder: "/identity".into(),
                    sync_direction: if upload {
                        CompareDirection::LocalToRemote
                    } else {
                        CompareDirection::RemoteToLocal
                    },
                    ..Default::default()
                };
                let mut provider = MemoryProvider::default();
                std::fs::write(root.path().join("keep"), b"keep").unwrap();
                provider.put("/identity/keep", b"keep");
                if upload {
                    std::fs::write(root.path().join("photo"), b"photo").unwrap();
                } else {
                    provider.put("/identity/photo", b"photo");
                }
                let mut svc = CloudService::new();
                svc.connection_identity = Some(Some("account-one".into()));
                svc.init(config.clone()).await;
                assert!(svc
                    .perform_full_sync_with_provider(&mut provider)
                    .await
                    .unwrap()
                    .errors
                    .is_empty());
                let before =
                    serde_json::to_value(svc.load_index(&config).unwrap().cloud_receipts).unwrap();
                svc.connection_identity = Some(None);
                assert!(svc
                    .perform_full_sync_with_provider(&mut provider)
                    .await
                    .unwrap()
                    .errors
                    .is_empty());
                assert_eq!(
                    serde_json::to_value(svc.load_index(&config).unwrap().cloud_receipts).unwrap(),
                    before
                );
                // A new transfer while identity is unavailable cannot acquire proof.
                if upload {
                    std::fs::write(root.path().join("unknown"), b"unknown").unwrap();
                } else {
                    provider.put("/identity/unknown", b"unknown");
                }
                svc.perform_full_sync_with_provider(&mut provider)
                    .await
                    .unwrap();
                assert!(!svc
                    .load_index(&config)
                    .unwrap()
                    .cloud_receipts
                    .contains_key("unknown"));
                svc.connection_identity = Some(Some("account-one".into()));
                if upload {
                    std::fs::remove_file(root.path().join("photo")).unwrap();
                } else {
                    provider.stored.remove("/identity/photo");
                }
                assert_eq!(
                    svc.perform_full_sync_with_provider(&mut provider)
                        .await
                        .unwrap()
                        .deleted,
                    1
                );
            }
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn update_inspects_changed_rows_not_the_unchanged_tree() {
        with_scratch_index(async {
            let root = tempfile::tempdir().unwrap();
            let config = CloudConfig {
                enabled: true,
                update_only: true,
                preserve_remote_deletes: true,
                local_folder: root.path().into(),
                remote_folder: "/scale".into(),
                sync_direction: CompareDirection::LocalToRemote,
                ..Default::default()
            };
            let mut provider = MemoryProvider::default();
            for i in 0..1000 {
                let name = format!("file{i}");
                let path = root.path().join(&name);
                std::fs::write(&path, b"same").unwrap();
                filetime::set_file_mtime(
                    &path,
                    filetime::FileTime::from_unix_time(1_700_000_000, 0),
                )
                .unwrap();
                provider.stored.insert(
                    format!("/scale/{name}"),
                    (b"same".to_vec(), "2023-11-14T22:13:20Z".into()),
                );
            }
            provider.put("/scale/untracked", b"remote only");
            let svc = CloudService::new();
            svc.init(config.clone()).await;
            let preview = svc
                .preview_full_sync_with_provider(&mut provider)
                .await
                .unwrap();
            assert!(preview.errors.is_empty());
            assert!(provider.stat_calls.is_empty());
            std::fs::write(root.path().join("file1"), b"changed").unwrap();
            let preview = svc
                .preview_full_sync_with_provider(&mut provider)
                .await
                .unwrap();
            assert_eq!(preview.uploaded, 1);
            assert_eq!(provider.stat_calls.len(), 1);
            provider.stat_calls.clear();
            let run = svc
                .perform_full_sync_with_provider(&mut provider)
                .await
                .unwrap();
            assert!(run.errors.is_empty(), "{:?}", run.errors);
            assert_eq!(run.uploaded, 1);
            assert!(
                provider.stat_calls.len() <= 4,
                "{}",
                provider.stat_calls.len()
            );
        });
    }

    /// Server LIST clocks (S3) must warm once, not require a HEAD per unchanged file forever.
    /// The connection AeroCloud opens reports where an old-preset Jianguoyun
    /// profile opens (the folder `history_serves_dav_folder` reads): the
    /// real `dav` folder for a stored "present", the account root for
    /// "absent" and for no answer, each against the account root it opened
    /// before the probe; nothing for any other profile.
    #[test]
    #[cfg(target_os = "linux")]
    fn an_aerocloud_connection_reports_the_dav_folder_it_opens() {
        with_scratch_index(async {
            // Every path is a folder.
            let app = axum::Router::new().fallback(axum::routing::any(
                |method: axum::http::Method, uri: axum::http::Uri| async move {
                    use axum::response::IntoResponse;
                    if method.as_str() != "PROPFIND" {
                        return axum::http::StatusCode::METHOD_NOT_ALLOWED.into_response();
                    }
                    let path = uri.path();
                    (
                        axum::http::StatusCode::MULTI_STATUS,
                        format!(
                            r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:"><d:response><d:href>{path}</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"#
                        ),
                    )
                        .into_response()
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                axum::serve(listener, app).await.ok();
            });
            let (_vault_dir, store, _guard) = open_test_vault();
            let local = tempfile::tempdir().unwrap();
            let target = |opened: &str| crate::sync::DavFolderTarget {
                opened: opened.to_string(),
                before_probe: "/".to_string(),
            };
            for (provider, answer, expected) in [
                ("jianguoyun", Some("present"), Some(target("/dav/"))),
                ("jianguoyun", Some("absent"), Some(target("/"))),
                ("jianguoyun", None, Some(target("/"))),
                ("", Some("present"), None),
            ] {
                let mut profile = serde_json::json!({
                    "id": "srv_jg", "name": "jg", "providerId": provider,
                    "protocol": "webdav", "host": format!("http://{addr}/dav"),
                    "port": addr.port(), "username": "a@b.c", "initialPath": "/dav/",
                });
                if let Some(answer) = answer {
                    profile[crate::jianguoyun_dav_folder::FIELD] = serde_json::json!(answer);
                }
                store
                    .store(
                        "config_server_profiles",
                        &serde_json::json!([profile]).to_string(),
                    )
                    .unwrap();
                store.store("server_srv_jg", "pw").unwrap();
                let mut config = aerocloud_config(local.path(), "/", "srv_jg");
                config.server_profile = "jg".to_string();
                config.protocol_type = "webdav".to_string();
                let opened = cloud_provider_factory::create_cloud_connection(&config)
                    .await
                    .unwrap_or_else(|e| panic!("{provider} {answer:?}: {e}"));
                assert_eq!(opened.dav_folder, expected, "{provider} {answer:?}");
            }
        });
    }

    /// Review on #1712: a saved Jianguoyun `dav` answer belongs to the
    /// profile's login. When the structured credential authenticates as
    /// another user, AeroCloud ignores the saved "present" and opens the
    /// account root, as the plain legacy profile did before the probe; a
    /// credential for the profile's own user keeps the `dav` folder.
    #[test]
    #[cfg(target_os = "linux")]
    fn an_aerocloud_connection_ignores_the_saved_dav_answer_of_another_login() {
        with_scratch_index(async {
            let app = axum::Router::new().fallback(axum::routing::any(
                |method: axum::http::Method, uri: axum::http::Uri| async move {
                    use axum::response::IntoResponse;
                    if method.as_str() != "PROPFIND" {
                        return axum::http::StatusCode::METHOD_NOT_ALLOWED.into_response();
                    }
                    let path = uri.path();
                    (
                        axum::http::StatusCode::MULTI_STATUS,
                        format!(
                            r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:"><d:response><d:href>{path}</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"#
                        ),
                    )
                        .into_response()
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                axum::serve(listener, app).await.ok();
            });
            let (_vault_dir, store, _guard) = open_test_vault();
            let local = tempfile::tempdir().unwrap();
            let target = |opened: &str| crate::sync::DavFolderTarget {
                opened: opened.to_string(),
                before_probe: "/".to_string(),
            };
            for (login, expected) in [
                ("other@b.c", Some(target("/"))),
                ("a@b.c", Some(target("/dav/"))),
            ] {
                let mut profile = serde_json::json!({
                    "id": "srv_jg", "name": "jg", "providerId": "jianguoyun",
                    "protocol": "webdav", "host": format!("http://{addr}/dav"),
                    "port": addr.port(), "username": "a@b.c", "initialPath": "/dav/",
                });
                profile[crate::jianguoyun_dav_folder::FIELD] = serde_json::json!("present");
                store
                    .store(
                        "config_server_profiles",
                        &serde_json::json!([profile]).to_string(),
                    )
                    .unwrap();
                store
                    .store(
                        "server_srv_jg",
                        &serde_json::json!({ "username": login, "password": "pw" }).to_string(),
                    )
                    .unwrap();
                let mut config = aerocloud_config(local.path(), "/", "srv_jg");
                config.server_profile = "jg".to_string();
                config.protocol_type = "webdav".to_string();
                let opened = cloud_provider_factory::create_cloud_connection(&config)
                    .await
                    .unwrap_or_else(|e| panic!("{login}: {e}"));
                assert_eq!(opened.dav_folder, expected, "{login}");
            }
        });
    }

    /// Review on #1712 (I4341): a saved Jianguoyun `dav` answer is about
    /// the endpoint the profile names. A scheme-less profile answered on
    /// its own port, opened by a job whose override moves the port, reads
    /// as unanswered and opens the account root of the override endpoint;
    /// the same job on the profile's own port, with the same login, keeps
    /// the `dav` folder, and an override to anonymous mode on that port
    /// does not.
    #[test]
    #[cfg(target_os = "linux")]
    fn an_aerocloud_override_endpoint_ignores_the_saved_dav_answer() {
        with_scratch_index(async {
            let serve = || async {
                let app = axum::Router::new().fallback(axum::routing::any(
                    |method: axum::http::Method, uri: axum::http::Uri| async move {
                        use axum::response::IntoResponse;
                        if method.as_str() != "PROPFIND" {
                            return axum::http::StatusCode::METHOD_NOT_ALLOWED.into_response();
                        }
                        let path = uri.path();
                        (
                            axum::http::StatusCode::MULTI_STATUS,
                            format!(
                                r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:"><d:response><d:href>{path}</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"#
                            ),
                        )
                            .into_response()
                    },
                ));
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                tokio::spawn(async move {
                    axum::serve(listener, app).await.ok();
                });
                port
            };
            let saved_port = serve().await;
            let job_port = serve().await;
            let (_vault_dir, store, _guard) = open_test_vault();
            let local = tempfile::tempdir().unwrap();
            let target = |opened: &str| crate::sync::DavFolderTarget {
                opened: opened.to_string(),
                before_probe: "/".to_string(),
            };
            let mut profile = serde_json::json!({
                "id": "srv_jg", "name": "jg", "providerId": "jianguoyun",
                "protocol": "webdav", "host": "127.0.0.1/dav", "port": saved_port,
                "username": "a@b.c", "initialPath": "/dav/",
                "options": { "webdavScheme": "http" },
            });
            profile[crate::jianguoyun_dav_folder::FIELD] = serde_json::json!("present");
            store
                .store(
                    "config_server_profiles",
                    &serde_json::json!([profile]).to_string(),
                )
                .unwrap();
            store
                .store(
                    "server_srv_jg",
                    &serde_json::json!({ "username": "a@b.c", "password": "pw" }).to_string(),
                )
                .unwrap();
            // The third job keeps the profile's port and login but opens it
            // anonymously: the answer recorded with the account's login is
            // not about that session (review on #1712, I4341 and M08).
            for (port, anonymous, expected) in [
                (job_port, false, Some(target("/"))),
                (saved_port, false, Some(target("/dav/"))),
                (saved_port, true, Some(target("/"))),
            ] {
                let mut config = aerocloud_config(local.path(), "/", "srv_jg");
                config.server_profile = "jg".to_string();
                config.protocol_type = "webdav".to_string();
                config.connection_params = if anonymous {
                    serde_json::json!({ "port": port.to_string(), "anonymous": true })
                } else {
                    serde_json::json!({ "port": port.to_string() })
                };
                let opened = cloud_provider_factory::create_cloud_connection(&config)
                    .await
                    .unwrap_or_else(|e| panic!("port {port}: {e}"));
                assert_eq!(
                    opened.dav_folder, expected,
                    "port {port} anonymous {anonymous}"
                );
                // The saved profile keeps its answer: only this connection
                // reads it as unanswered.
                let raw = store.get("config_server_profiles").unwrap();
                let saved: Vec<serde_json::Value> = serde_json::from_str(&raw).unwrap();
                assert_eq!(saved[0][crate::jianguoyun_dav_folder::FIELD], "present");
            }
        });
    }

    /// The background incremental cycle reads the `dav` folder its own
    /// connection opened (review on #1712): an old-preset Jianguoyun profile
    /// whose stored answer opens the real `dav` folder refuses a watcher plan
    /// whose baseline the account root made (it records no folder), before
    /// any upload, and asks for a full scan; a baseline the `dav` folder made
    /// runs, and the history the pass saves records that folder.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_incremental_cycle_binds_its_baseline_to_the_dav_folder_it_opened() {
        with_scratch_index(async {
            type Puts = std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, usize>>>;
            let puts: Puts = Default::default();
            let seen = puts.clone();
            let app = axum::Router::new().fallback(axum::routing::any(
                move |method: axum::http::Method, uri: axum::http::Uri, body: axum::body::Bytes| {
                    let puts = seen.clone();
                    async move {
                        use axum::response::IntoResponse;
                        let path = uri.path().to_string();
                        match method.as_str() {
                            "PUT" => {
                                puts.lock().unwrap().insert(path, body.len());
                                axum::http::StatusCode::CREATED.into_response()
                            }
                            "PROPFIND" => {
                                let stored = puts.lock().unwrap().get(&path).copied();
                                let props = match stored {
                                    Some(len) => format!(
                                        "<d:resourcetype/><d:getcontentlength>{len}</d:getcontentlength><d:getlastmodified>Tue, 14 Nov 2023 22:13:20 GMT</d:getlastmodified>"
                                    ),
                                    None if path.trim_end_matches('/').ends_with(".txt") => {
                                        return axum::http::StatusCode::NOT_FOUND.into_response()
                                    }
                                    None => "<d:resourcetype><d:collection/></d:resourcetype>".to_string(),
                                };
                                (
                                    axum::http::StatusCode::MULTI_STATUS,
                                    format!(
                                        r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:"><d:response><d:href>{path}</d:href><d:propstat><d:prop>{props}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"#
                                    ),
                                )
                                    .into_response()
                            }
                            "MKCOL" => axum::http::StatusCode::METHOD_NOT_ALLOWED.into_response(),
                            _ => axum::http::StatusCode::NO_CONTENT.into_response(),
                        }
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                axum::serve(listener, app).await.ok();
            });
            let (_vault_dir, store, _guard) = open_test_vault();
            let mut profile = serde_json::json!({
                "id": "srv_jg", "name": "jg", "providerId": "jianguoyun",
                "protocol": "webdav", "host": format!("http://{addr}/dav"),
                "port": addr.port(), "username": "a@b.c", "initialPath": "/dav/",
            });
            profile[crate::jianguoyun_dav_folder::FIELD] = serde_json::json!("present");
            store
                .store(
                    "config_server_profiles",
                    &serde_json::json!([profile]).to_string(),
                )
                .unwrap();
            store.store("server_srv_jg", "pw").unwrap();

            for (recorded, refused) in [(None, true), (Some("/dav/"), false)] {
                puts.lock().unwrap().clear();
                let local = tempfile::tempdir().unwrap();
                let mut config = aerocloud_config(local.path(), "/docs", "srv_jg");
                config.server_profile = "jg".to_string();
                config.protocol_type = "webdav".to_string();
                cloud_config::with_cloud_config_mut(|stored| {
                    *stored = config.clone();
                    Ok(())
                })
                .unwrap();
                let mut baseline = crate::sync::SyncIndex::new(
                    local.path().to_string_lossy().into_owned(),
                    "/docs".to_string(),
                );
                baseline.profile_id = Some("srv_jg".to_string());
                baseline.dav_folder = recorded.map(str::to_string);
                crate::sync::save_sync_index(&baseline).unwrap();
                std::fs::write(local.path().join("new.txt"), b"new").unwrap();
                let changes = LocalChanges {
                    paths: vec![local.path().join("new.txt")],
                    renames: Vec::new(),
                };
                let plan = match prepare_incremental_with_store(
                    &config,
                    Some(&store),
                    &changes,
                    IncrementalHints { compare_size: true },
                )
                .unwrap()
                {
                    IncrementalPrep::Work { plan, .. } => plan,
                    _ => panic!("{recorded:?}: expected a work plan"),
                };
                let outcome = run_pair_incremental_cycle(
                    config.clone(),
                    Some(&store),
                    None,
                    plan,
                    false,
                    None,
                )
                .await;
                let saved = crate::sync::load_sync_index_for_profile(
                    &local.path().to_string_lossy(),
                    "/docs",
                    Some("srv_jg"),
                )
                .unwrap()
                .unwrap();
                if refused {
                    let err = outcome.expect_err("a root baseline ran in the dav folder");
                    assert!(
                        err.message.contains("another dav folder"),
                        "{}",
                        err.message
                    );
                    assert!(err.needs_full_scan, "the worker answers with a full scan");
                    assert!(puts.lock().unwrap().is_empty(), "nothing uploaded");
                    assert_eq!(
                        saved.dav_folder, None,
                        "the root's history is not re-stamped"
                    );
                } else {
                    let report = outcome.unwrap_or_else(|e| panic!("{}", e.message));
                    assert!(
                        report.result.errors.is_empty(),
                        "{:?}",
                        report.result.errors
                    );
                    assert!(
                        puts.lock()
                            .unwrap()
                            .keys()
                            .any(|path| path.ends_with("/docs/new.txt")),
                        "{:?}",
                        puts.lock().unwrap()
                    );
                    assert_eq!(saved.dav_folder.as_deref(), Some("/dav/"));
                }
            }
        });
    }

    /// AeroCloud reuses a baseline only in the folder it was made in (review
    /// on #1712): an old-preset Jianguoyun job synced the account root
    /// before the `dav` probe existed (an index that records no folder).
    /// While the saved answer keeps the account root, that history is the
    /// baseline; once only the saved answer changes to the real `dav`
    /// folder, the same paths and profile id name another folder, and its
    /// listing is planned without the account root's history: the local file
    /// that history knew is uploaded, never taken for one deleted remotely.
    /// The history that run publishes records the `dav` folder and serves it
    /// again, not the account root.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_baseline_is_reused_only_in_the_dav_folder_it_was_made_in() {
        with_scratch_index(async {
            let root = tempfile::tempdir().unwrap();
            let config = CloudConfig {
                enabled: true,
                local_folder: root.path().into(),
                remote_folder: "/jg".into(),
                ..Default::default()
            };
            std::fs::write(root.path().join("a.txt"), b"same").unwrap();
            let mut provider = MemoryProvider::default();
            provider.stored.insert(
                "/jg/a.txt".into(),
                (b"same".to_vec(), "2023-11-14T22:13:20Z".into()),
            );
            let target = |opened: &str| crate::sync::DavFolderTarget {
                opened: opened.to_string(),
                before_probe: "/".to_string(),
            };
            let service = |dav_folder: Option<crate::sync::DavFolderTarget>| {
                let mut svc = CloudService::new();
                svc.dav_folder = dav_folder;
                svc
            };

            // The run before the probe existed: no folder recorded.
            let before = service(None);
            before.init(config.clone()).await;
            let first = before
                .perform_full_sync_with_provider(&mut provider)
                .await
                .unwrap();
            assert!(first.errors.is_empty(), "{:?}", first.errors);
            let legacy = before
                .load_index(&config)
                .expect("the account root's history");
            assert!(legacy.files.contains_key("a.txt"));
            assert_eq!(legacy.dav_folder, None);

            // Same folder (the answer keeps the account root): reused.
            let at_root = service(Some(target("/")));
            assert!(at_root
                .load_index(&config)
                .is_some_and(|index| index.files.contains_key("a.txt")));

            // Only the saved answer changes: the real `dav` folder, whose
            // listing does not hold `a.txt`.
            provider.stored.clear();
            provider.stored.insert(
                "/jg/b.txt".into(),
                (b"dav".to_vec(), "2023-11-14T22:13:20Z".into()),
            );
            let in_dav = service(Some(target("/dav/")));
            in_dav.init(config.clone()).await;
            assert!(
                in_dav
                    .load_index(&config)
                    .is_some_and(|index| index.files.is_empty()),
                "no account-root baseline entries (the read point survives)"
            );
            let moved = in_dav
                .perform_full_sync_with_provider(&mut provider)
                .await
                .unwrap();
            assert!(moved.errors.is_empty(), "{:?}", moved.errors);
            assert!(
                root.path().join("a.txt").exists(),
                "never deleted as gone remotely"
            );
            assert!(
                provider.stored.contains_key("/jg/a.txt"),
                "the file the old history knew is uploaded to the dav folder"
            );
            assert!(root.path().join("b.txt").exists());

            // That run's history records the `dav` folder: it serves the
            // `dav` folder, and not the account root any more.
            let published = in_dav
                .load_index(&config)
                .expect("the dav folder's history");
            assert_eq!(published.dav_folder.as_deref(), Some("/dav/"));
            assert!(service(Some(target("/dav/"))).load_index(&config).is_some());
            assert!(service(Some(target("/")))
                .load_index(&config)
                .is_some_and(|index| index.files.is_empty()));
            assert!(service(None)
                .load_index(&config)
                .is_some_and(|index| index.files.is_empty()));
        });
    }

    /// A small WebDAV server over an in-memory tree, for full AeroCloud
    /// cycles through the real connection: PROPFIND (depth 0 and 1), GET,
    /// PUT, MKCOL and DELETE. Every file reports one fixed modification time.
    /// Each method and path the server receives is logged.
    struct DavTree {
        files: std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>>,
        log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        addr: std::net::SocketAddr,
    }

    const DAV_TREE_MTIME: &str = "Tue, 14 Nov 2023 22:13:20 GMT";

    async fn serve_dav_tree(dirs: &[&str], files: &[(&str, &[u8])]) -> DavTree {
        use std::collections::{BTreeMap, BTreeSet};
        let file_map: BTreeMap<String, Vec<u8>> = files
            .iter()
            .map(|(path, body)| (path.to_string(), body.to_vec()))
            .collect();
        let dir_set: BTreeSet<String> = dirs.iter().map(|d| d.to_string()).collect();
        let files = std::sync::Arc::new(std::sync::Mutex::new(file_map));
        let dirs = std::sync::Arc::new(std::sync::Mutex::new(dir_set));
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (f, d, l) = (files.clone(), dirs.clone(), log.clone());
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method,
                  uri: axum::http::Uri,
                  headers: axum::http::HeaderMap,
                  body: axum::body::Bytes| {
                let (files, dirs, log) = (f.clone(), d.clone(), l.clone());
                async move {
                    use axum::response::IntoResponse;
                    let decoded = percent_encoding::percent_decode_str(uri.path())
                        .decode_utf8_lossy()
                        .to_string();
                    let path = match decoded.trim_end_matches('/') {
                        "" => "/".to_string(),
                        trimmed => trimmed.to_string(),
                    };
                    log.lock().unwrap().push(format!("{method} {path}"));
                    let file_props = |len: usize| {
                        format!("<d:resourcetype/><d:getcontentlength>{len}</d:getcontentlength><d:getlastmodified>{DAV_TREE_MTIME}</d:getlastmodified>")
                    };
                    let dir_props = "<d:resourcetype><d:collection/></d:resourcetype>";
                    let response = |href: &str, props: &str| {
                        format!(r#"<d:response><d:href>{href}</d:href><d:propstat><d:prop>{props}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"#)
                    };
                    match method.as_str() {
                        "PROPFIND" => {
                            let files = files.lock().unwrap();
                            let dirs = dirs.lock().unwrap();
                            let mut doc = String::from(
                                r#"<?xml version="1.0" encoding="utf-8"?><d:multistatus xmlns:d="DAV:">"#,
                            );
                            if let Some(body) = files.get(&path) {
                                doc.push_str(&response(&path, &file_props(body.len())));
                            } else if dirs.contains(&path) {
                                let folder = format!("{}/", path.trim_end_matches('/'));
                                doc.push_str(&response(&folder, dir_props));
                                let depth = headers
                                    .get("depth")
                                    .and_then(|v| v.to_str().ok())
                                    .unwrap_or("1");
                                if depth != "0" {
                                    let child = |p: &String| {
                                        p.strip_prefix(folder.as_str())
                                            .is_some_and(|rest| !rest.is_empty() && !rest.contains('/'))
                                    };
                                    for dir in dirs.iter().filter(|p| child(p)) {
                                        doc.push_str(&response(&format!("{dir}/"), dir_props));
                                    }
                                    for (file, body) in files.iter().filter(|(p, _)| child(p)) {
                                        doc.push_str(&response(file, &file_props(body.len())));
                                    }
                                }
                            } else {
                                return axum::http::StatusCode::NOT_FOUND.into_response();
                            }
                            doc.push_str("</d:multistatus>");
                            (axum::http::StatusCode::MULTI_STATUS, doc).into_response()
                        }
                        "GET" => match files.lock().unwrap().get(&path) {
                            Some(body) => (
                                axum::http::StatusCode::OK,
                                [("last-modified", DAV_TREE_MTIME)],
                                body.clone(),
                            )
                                .into_response(),
                            None => axum::http::StatusCode::NOT_FOUND.into_response(),
                        },
                        "PUT" => {
                            files.lock().unwrap().insert(path, body.to_vec());
                            axum::http::StatusCode::CREATED.into_response()
                        }
                        "MKCOL" => {
                            if dirs.lock().unwrap().insert(path) {
                                axum::http::StatusCode::CREATED.into_response()
                            } else {
                                axum::http::StatusCode::METHOD_NOT_ALLOWED.into_response()
                            }
                        }
                        "DELETE" => {
                            let removed = files.lock().unwrap().remove(&path).is_some()
                                || dirs.lock().unwrap().remove(&path);
                            if removed {
                                axum::http::StatusCode::NO_CONTENT.into_response()
                            } else {
                                axum::http::StatusCode::NOT_FOUND.into_response()
                            }
                        }
                        _ => axum::http::StatusCode::METHOD_NOT_ALLOWED.into_response(),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        DavTree { files, log, addr }
    }

    /// The full AeroCloud cycle binds its history to the `dav` folder its
    /// connection opened (review on #1712, 4883553070), through the real
    /// connection (`run_pair_full_cycle`). An old-preset Jianguoyun job at
    /// `/` whose saved answer keeps the account root makes its history there
    /// (its first cycle uploads two files and downloads the `dav` folder's
    /// file), and reuses it while the answer is unchanged: a file removed on
    /// the server is removed locally too. Then only the saved answer changes
    /// to the real `dav` folder: the same `/` names another folder, and the
    /// next full cycle plans it without the account root's history. The
    /// local files that history knew are uploaded into the `dav` folder, and
    /// none is deleted locally as one gone remotely.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_full_cycle_reuses_its_history_only_in_the_dav_folder_it_opened() {
        with_scratch_index(async {
            // The account root is `/dav`; its real `dav` folder holds b.txt.
            let dav =
                serve_dav_tree(&["/", "/dav", "/dav/dav"], &[("/dav/dav/b.txt", b"dav")]).await;
            let addr = dav.addr;
            let (_vault_dir, store, _guard) = open_test_vault();
            let mut profile = serde_json::json!({
                "id": "srv_jg", "name": "jg", "providerId": "jianguoyun",
                "protocol": "webdav", "host": format!("http://{addr}/dav"),
                "port": addr.port(), "username": "a@b.c", "initialPath": "/dav/",
            });
            profile[crate::jianguoyun_dav_folder::FIELD] = serde_json::json!("absent");
            store
                .store(
                    "config_server_profiles",
                    &serde_json::json!([profile]).to_string(),
                )
                .unwrap();
            store.store("server_srv_jg", "pw").unwrap();
            let local = tempfile::tempdir().unwrap();
            for (name, body) in [("a.txt", b"same"), ("c.txt", b"gone")] {
                let path = local.path().join(name);
                std::fs::write(&path, body).unwrap();
                filetime::set_file_mtime(
                    &path,
                    filetime::FileTime::from_unix_time(1_700_000_000, 0),
                )
                .unwrap();
            }
            let mut config = aerocloud_config(local.path(), "/", "srv_jg");
            config.server_profile = "jg".to_string();
            config.protocol_type = "webdav".to_string();
            let stored = config.clone();
            cloud_config::with_cloud_config_mut(move |disk| {
                *disk = stored;
                Ok(())
            })
            .unwrap();
            let cycle = || async {
                let report = run_pair_full_cycle(config.clone(), Some(&store), None, None)
                    .await
                    .unwrap_or_else(|e| panic!("{} {:?}", e.message, dav.log.lock().unwrap()));
                assert!(
                    report.result.errors.is_empty(),
                    "{:?}",
                    report.result.errors
                );
                report.result
            };
            let writes = || {
                dav.log
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|line| !line.starts_with("PROPFIND") && !line.starts_with("GET"))
                    .cloned()
                    .collect::<Vec<_>>()
            };
            let stored_file = |path: &str| dav.files.lock().unwrap().get(path).cloned();

            // History made at the account root.
            let first = cycle().await;
            assert_eq!(first.uploaded, 2, "{first:?}");
            assert_eq!(stored_file("/dav/a.txt").as_deref(), Some(&b"same"[..]));
            assert_eq!(stored_file("/dav/c.txt").as_deref(), Some(&b"gone"[..]));
            assert!(local.path().join("dav/b.txt").exists(), "{first:?}");
            dav.log.lock().unwrap().clear();

            // The answer is unchanged: the history is reused, so a file
            // removed on the server is one deleted remotely.
            dav.files.lock().unwrap().remove("/dav/c.txt");
            let reused = cycle().await;
            assert!(
                !local.path().join("c.txt").exists(),
                "the account root's history serves the account root: {reused:?}"
            );
            assert!(local.path().join("a.txt").exists());
            assert!(writes().is_empty(), "{:?}", writes());

            // Only the saved answer changes, in the list the connection
            // reads: the real `dav` folder, which holds neither `a.txt` nor
            // a `dav` folder.
            let user = crate::user_partitions::cli_get_active_user(&store)
                .unwrap()
                .expect("the vault has an active user")
                .id;
            crate::user_partitions::cli_update_server_profiles_for_user(
                &store,
                user,
                |profiles: &mut Vec<serde_json::Value>| {
                    profiles[0][crate::jianguoyun_dav_folder::FIELD] = serde_json::json!("present");
                    true
                },
            )
            .unwrap();
            dav.log.lock().unwrap().clear();
            let moved = cycle().await;
            for name in ["a.txt", "dav/b.txt"] {
                assert!(
                    local.path().join(name).exists(),
                    "{name} is never deleted as gone remotely: {moved:?}"
                );
            }
            assert_eq!(moved.deleted, 0, "{moved:?}");
            assert_eq!(
                stored_file("/dav/dav/a.txt").as_deref(),
                Some(&b"same"[..]),
                "the file the old history knew is uploaded into the dav folder: {:?}",
                writes()
            );
            assert!(
                writes().iter().all(|line| !line.starts_with("DELETE")),
                "{:?}",
                writes()
            );
            assert!(local.path().join("b.txt").exists(), "the dav folder's file");
            assert_eq!(
                stored_file("/dav/a.txt").as_deref(),
                Some(&b"same"[..]),
                "the account root is left as it was"
            );
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn update_reuses_persisted_stat_clocks_only_for_unchanged_scoped_snapshots() {
        with_scratch_index(async {
            let root = tempfile::tempdir().unwrap();
            let config = CloudConfig {
                enabled: true,
                update_only: true,
                preserve_remote_deletes: true,
                local_folder: root.path().into(),
                remote_folder: "/s3-clock".into(),
                sync_direction: CompareDirection::LocalToRemote,
                ..Default::default()
            };
            let mut provider = MemoryProvider {
                list_time: Some("2030-01-01T00:00:00Z".into()),
                ..Default::default()
            };
            for i in 0..1000 {
                let name = format!("file{i}");
                let path = root.path().join(&name);
                std::fs::write(&path, b"same").unwrap();
                filetime::set_file_mtime(
                    &path,
                    filetime::FileTime::from_unix_time(1_700_000_000, 0),
                )
                .unwrap();
                provider.stored.insert(
                    format!("/s3-clock/{name}"),
                    (b"same".to_vec(), "2023-11-14T22:13:20Z".into()),
                );
            }
            let mut first = CloudService::new();
            first.connection_identity = Some(Some("account-a".into()));
            first.init(config.clone()).await;
            assert!(first
                .perform_full_sync_with_provider(&mut provider)
                .await
                .unwrap()
                .errors
                .is_empty());
            assert_eq!(
                provider.stat_calls.len(),
                1000,
                "first scan must verify unknown logical dates"
            );
            let index = first.load_index(&config).unwrap();
            assert_eq!(index.cloud_remote_metadata.len(), 1000);
            assert!(
                index.cloud_receipts.is_empty(),
                "normalization never creates transfer authority"
            );
            let mut next = CloudService::new();
            next.connection_identity = Some(Some("account-a".into()));
            next.init(config.clone()).await;
            provider.stat_calls.clear();
            next.preview_full_sync_with_provider(&mut provider)
                .await
                .unwrap();
            assert!(
                provider.stat_calls.is_empty(),
                "preview reuses persisted, unchanged LIST snapshots"
            );
            assert!(next
                .perform_full_sync_with_provider(&mut provider)
                .await
                .unwrap()
                .errors
                .is_empty());
            assert!(
                provider.stat_calls.is_empty(),
                "clean cycles reuse the cache across service instances"
            );
            provider
                .list_time_overrides
                .insert("/s3-clock/file2".into(), "2031-01-01T00:00:00Z".into());
            next.perform_full_sync_with_provider(&mut provider)
                .await
                .unwrap();
            assert_eq!(
                provider.stat_calls,
                vec!["/s3-clock/file2"],
                "changed raw LIST invalidates only that entry"
            );
            provider.stat_calls.clear();
            std::fs::write(root.path().join("file1"), b"changed local").unwrap();
            let preview = next
                .preview_full_sync_with_provider(&mut provider)
                .await
                .unwrap();
            assert_eq!(preview.uploaded, 1);
            assert_eq!(provider.stat_calls, vec!["/s3-clock/file1"]);
            provider.stat_calls.clear();
            assert!(next
                .perform_full_sync_with_provider(&mut provider)
                .await
                .unwrap()
                .errors
                .is_empty());
            assert!(provider.stat_calls.len() <= 4);
            assert!(
                !next
                    .load_index(&config)
                    .unwrap()
                    .cloud_remote_metadata
                    .contains_key("file1"),
                "attempted writes invalidate old observations"
            );
            provider.stat_calls.clear();
            next.connection_identity = Some(Some("account-b".into()));
            next.preview_full_sync_with_provider(&mut provider)
                .await
                .unwrap();
            assert_eq!(
                provider.stat_calls.len(),
                1000,
                "another target cannot borrow cached logical clocks"
            );
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn update_unknown_identity_and_partial_failure_retain_only_untouched_prior_proof() {
        with_scratch_index(async {
            for upload in [true, false] {
                let root = tempfile::tempdir().unwrap();
                let config = CloudConfig {
                    enabled: true,
                    update_only: true,
                    preserve_remote_deletes: true,
                    local_folder: root.path().into(),
                    remote_folder: "/unknown-partial".into(),
                    sync_direction: if upload {
                        CompareDirection::LocalToRemote
                    } else {
                        CompareDirection::RemoteToLocal
                    },
                    ..Default::default()
                };
                let mut provider = MemoryProvider::default();
                for key in ["keep", "touched"] {
                    if upload {
                        std::fs::write(root.path().join(key), b"original").unwrap();
                    } else {
                        provider.put(&format!("/unknown-partial/{key}"), b"original");
                    }
                }
                let mut svc = CloudService::new();
                svc.connection_identity = Some(Some("known".into()));
                svc.init(config.clone()).await;
                assert!(svc
                    .perform_full_sync_with_provider(&mut provider)
                    .await
                    .unwrap()
                    .errors
                    .is_empty());
                let prior = svc.load_index(&config).unwrap();
                assert_eq!(prior.cloud_receipts.len(), 2);
                svc.connection_identity = Some(None);
                if upload {
                    std::fs::write(root.path().join("unknown"), b"new source").unwrap();
                    std::fs::write(root.path().join("touched"), b"changed source").unwrap();
                    filetime::set_file_mtime(
                        root.path().join("touched"),
                        filetime::FileTime::from_unix_time(2_000_000_000, 0),
                    )
                    .unwrap();
                    provider.fail_upload_path = Some("/unknown-partial/touched".into());
                } else {
                    provider.put("/unknown-partial/unknown", b"new source");
                    provider.stored.insert(
                        "/unknown-partial/touched".into(),
                        (b"changed source".to_vec(), "2033-05-18T03:33:20Z".into()),
                    );
                    provider.fail_download_path = Some("/unknown-partial/touched".into());
                }
                let run = svc
                    .perform_full_sync_with_provider(&mut provider)
                    .await
                    .unwrap();
                assert!(!run.errors.is_empty());
                assert_eq!(if upload { run.uploaded } else { run.downloaded }, 1);
                let after = svc.load_index(&config).unwrap();
                assert_eq!(after.cloud_receipts.len(), 1);
                assert_eq!(
                    serde_json::to_value(after.cloud_receipts.get("keep")).unwrap(),
                    serde_json::to_value(prior.cloud_receipts.get("keep")).unwrap()
                );
                assert!(!after.cloud_receipts.contains_key("touched"));
                assert!(!after.cloud_receipts.contains_key("unknown"));
                svc.connection_identity = Some(Some("known".into()));
                provider.fail_upload_path = None;
                provider.fail_download_path = None;
                assert!(svc
                    .perform_full_sync_with_provider(&mut provider)
                    .await
                    .unwrap()
                    .errors
                    .is_empty());
                assert!(
                    !svc.load_index(&config)
                        .unwrap()
                        .cloud_receipts
                        .contains_key("unknown"),
                    "identity recovery cannot mint from Identical"
                );
            }
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn partial_errors_preserve_ordinary_and_bidirectional_comparison_baselines() {
        with_scratch_index(async {
            for (direction, update_only) in [
                (CompareDirection::Bidirectional, true),
                (CompareDirection::Bidirectional, false),
                (CompareDirection::LocalToRemote, false),
            ] {
                let root = tempfile::tempdir().unwrap();
                let config = CloudConfig {
                    enabled: true,
                    update_only,
                    preserve_remote_deletes: true,
                    local_folder: root.path().into(),
                    remote_folder: "/ordinary-partial".into(),
                    sync_direction: direction,
                    ..Default::default()
                };
                std::fs::write(root.path().join("good"), b"actual success").unwrap();
                std::fs::write(root.path().join("bad"), b"failure").unwrap();
                let mut prior = SyncIndex::new(
                    root.path().to_string_lossy().into_owned(),
                    config.remote_folder.clone(),
                );
                prior.files.insert(
                    "previous".into(),
                    SyncIndexEntry {
                        size: 7,
                        modified: Some(DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap()),
                        is_dir: false,
                        uploaded_at: None,
                    },
                );
                prior
                    .remote_spellings
                    .insert("previous".into(), "previous-alias".into());
                save_sync_index(&prior).unwrap();
                let mut provider = MemoryProvider {
                    fail_upload_path: Some("/ordinary-partial/bad".into()),
                    ..Default::default()
                };
                let svc = CloudService::new();
                svc.init(config.clone()).await;
                let run = svc
                    .perform_full_sync_with_provider(&mut provider)
                    .await
                    .unwrap();
                assert!(!run.errors.is_empty());
                assert_eq!(run.uploaded, 1);
                let after = svc.load_index(&config).unwrap();
                assert_eq!(
                    serde_json::to_value(after.files).unwrap(),
                    serde_json::to_value(prior.files).unwrap()
                );
                assert_eq!(after.remote_spellings, prior.remote_spellings);
            }
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_recycled_device_inode_cannot_hit_another_mount_generation_cache() {
        let root = tempfile::tempdir().unwrap();
        let config = CloudConfig {
            local_folder: root.path().into(),
            ..Default::default()
        };
        let current = LocalRootIdentity::read(root.path()).unwrap();
        let mut old = current;
        old.generation = Some([0x7f; 32]);
        assert_ne!(old, current);
        let svc = CloudService::new();
        let stale = serde_json::json!({"kind":"obsolete mount"});
        *svc.receipt_root_cache.lock().unwrap() =
            Some((config.local_folder.clone(), old, Some(stale.clone())));
        assert_ne!(
            svc.cached_receipt_root_key(&config, Some(current)),
            Some(stale)
        );
        *svc.receipt_root_cache.lock().unwrap() =
            Some((config.local_folder.clone(), current, None));
        assert!(
            svc.effective_receipt_scope(&config).is_none(),
            "missing native/mount identity cannot hash into usable authority"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn update_partial_failure_keeps_successful_transfer_receipts_and_aliases() {
        with_scratch_index(async {
            for upload in [true, false] {
                let root = tempfile::tempdir().unwrap();
                let local = root.path().join("café.txt");
                let remote = "/partial/cafe\u{301}.txt";
                let config = CloudConfig {
                    enabled: true,
                    update_only: true,
                    preserve_remote_deletes: false,
                    local_folder: root.path().into(),
                    remote_folder: "/partial".into(),
                    sync_direction: if upload {
                        CompareDirection::LocalToRemote
                    } else {
                        CompareDirection::RemoteToLocal
                    },
                    ..Default::default()
                };
                let mut provider = MemoryProvider::default();
                std::fs::write(
                    &local,
                    if upload {
                        &b"actual source"[..]
                    } else {
                        &b"old"[..]
                    },
                )
                .unwrap();
                filetime::set_file_mtime(
                    &local,
                    filetime::FileTime::from_unix_time(
                        if upload { 1_800_000_000 } else { 1_600_000_000 },
                        0,
                    ),
                )
                .unwrap();
                provider.stored.insert(
                    remote.into(),
                    (
                        (if upload {
                            &b"old"[..]
                        } else {
                            &b"actual source"[..]
                        })
                        .to_vec(),
                        "2023-11-14T22:13:20Z".into(),
                    ),
                );
                if upload {
                    std::fs::write(root.path().join("bad"), b"bad source").unwrap();
                    provider.fail_upload_path = Some("/partial/bad".into());
                } else {
                    provider.put("/partial/bad", b"bad source");
                    provider.fail_stat_path = Some("/partial/bad".into());
                }
                let svc = CloudService::new();
                svc.init(config.clone()).await;
                let result = svc
                    .perform_full_sync_with_provider(&mut provider)
                    .await
                    .unwrap();
                assert!(!result.errors.is_empty());
                assert_eq!(result.uploaded + result.downloaded, 1, "{result:?}");
                let saved = svc.load_index(&config).unwrap();
                assert!(saved.cloud_receipts.contains_key("café.txt"));
                assert!(!saved.cloud_receipts.contains_key("bad"));
                assert!(!saved.files.contains_key("bad"));
                provider.fail_stat_path = None;
                provider.fail_upload_path = None;
                if upload {
                    std::fs::remove_file(&local).unwrap();
                } else {
                    provider.stored.remove(remote);
                }
                let run = svc
                    .perform_full_sync_with_provider(&mut provider)
                    .await
                    .unwrap();
                assert!(run.errors.is_empty(), "{:?}", run.errors);
                assert_eq!(run.deleted, 1, "{run:?}");
            }
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn native_root_identity_is_resolved_once_for_a_large_orphan_plan() {
        with_scratch_index(async {
            let root = tempfile::tempdir().unwrap();
            std::fs::write(root.path().join("keep"), b"keep").unwrap();
            let config = CloudConfig {
                enabled: true,
                update_only: true,
                preserve_remote_deletes: false,
                local_folder: root.path().into(),
                remote_folder: "/many".into(),
                sync_direction: CompareDirection::LocalToRemote,
                ..Default::default()
            };
            let mut provider = MemoryProvider::default();
            provider.put("/many/keep", b"keep");
            let mut index = SyncIndex::new(
                root.path().to_string_lossy().into_owned(),
                config.remote_folder.clone(),
            );
            let scope = CloudService::receipt_scope(&config);
            for i in 0..1000 {
                let key = format!("file{i}");
                provider.stored.insert(
                    format!("/many/{key}"),
                    (b"data".to_vec(), "2023-11-14T22:13:20Z".into()),
                );
                let state = SyncIndexEntry {
                    size: 4,
                    modified: Some(DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap()),
                    is_dir: false,
                    uploaded_at: None,
                };
                index.files.insert(key.clone(), state.clone());
                index.cloud_receipts.insert(
                    key.clone(),
                    CloudTransferReceipt {
                        scope: scope.clone(),
                        remote_key: key,
                        destination_side: CompareDirection::LocalToRemote,
                        utc_remote_time: true,
                        destination: state,
                    },
                );
            }
            save_sync_index(&index).unwrap();
            let svc = CloudService::new();
            svc.init(config).await;
            let preview = svc
                .preview_full_sync_with_provider(&mut provider)
                .await
                .unwrap();
            assert!(!preview.errors.is_empty(), "mass gate must remain active");
            assert_eq!(
                svc.native_root_reads
                    .load(std::sync::atomic::Ordering::Relaxed),
                1
            );
        });
    }

    #[test]
    fn stable_profile_and_root_identity_ignore_display_and_compression_level() {
        let mut config = CloudConfig {
            server_profile_id: Some("stable-id".into()),
            server_profile: "old label".into(),
            compress_enabled: true,
            ..Default::default()
        };
        let root =
            Some(serde_json::json!({"kind":"native-test","volume":"uuid","file":"native-file-id"}));
        let before = CloudService::receipt_scope_with_key(&config, root.clone());
        config.server_profile = "renamed".into();
        config.compress_level = 9;
        assert_eq!(
            CloudService::receipt_scope_with_key(&config, root.clone()),
            before
        );
        let other = Some(
            serde_json::json!({"kind":"native-test","volume":"other-uuid","file":"native-file-id"}),
        );
        assert_ne!(CloudService::receipt_scope_with_key(&config, other), before);
        let other =
            Some(serde_json::json!({"kind":"native-test","volume":"uuid","file":"other-file-id"}));
        assert_ne!(CloudService::receipt_scope_with_key(&config, other), before);
    }

    /// Exact recorded alias identity survives source disappearance without borrowing other names.
    #[test]
    #[cfg(target_os = "linux")]
    fn update_transferred_alias_receipt_survives_source_removal_and_checks_recreation() {
        with_scratch_index(async {
            for upload in [true, false] {
                for recreate in [true, false] {
                    let root = tempfile::tempdir().unwrap();
                    let config = CloudConfig {
                        enabled: true,
                        update_only: true,
                        preserve_remote_deletes: false,
                        sync_direction: if upload {
                            CompareDirection::LocalToRemote
                        } else {
                            CompareDirection::RemoteToLocal
                        },
                        local_folder: root.path().into(),
                        remote_folder: "/alias".into(),
                        ..Default::default()
                    };
                    let local = root.path().join("café.txt");
                    let remote = "/alias/cafe\u{301}.txt";
                    std::fs::write(
                        &local,
                        if upload {
                            &b"source contents"[..]
                        } else {
                            &b"old"[..]
                        },
                    )
                    .unwrap();
                    filetime::set_file_mtime(
                        &local,
                        filetime::FileTime::from_unix_time(
                            if upload { 1_700_000_000 } else { 1_600_000_000 },
                            0,
                        ),
                    )
                    .unwrap();
                    let mut provider = MemoryProvider::default();
                    provider.stored.insert(
                        remote.into(),
                        (
                            (if upload {
                                &b"old"[..]
                            } else {
                                &b"source contents"[..]
                            })
                            .to_vec(),
                            DateTime::<Utc>::from_timestamp(
                                if upload { 1_600_000_000 } else { 1_700_000_000 },
                                0,
                            )
                            .unwrap()
                            .to_rfc3339(),
                        ),
                    );
                    std::fs::write(root.path().join("keep"), b"keep").unwrap();
                    provider.put("/alias/keep", b"keep");
                    let svc = CloudService::new();
                    svc.init(config.clone()).await;
                    let first = svc
                        .perform_full_sync_with_provider(&mut provider)
                        .await
                        .unwrap();
                    assert!(first.errors.is_empty(), "{:?}", first.errors);
                    assert!(svc
                        .load_index(&config)
                        .unwrap()
                        .cloud_receipts
                        .contains_key("café.txt"));
                    if upload {
                        std::fs::remove_file(&local).unwrap();
                    } else {
                        provider.stored.remove(remote);
                    }
                    let plan = svc
                        .build_sync_plan_with_provider(&mut provider, &config, false)
                        .await
                        .unwrap();
                    let row = plan
                        .comparisons
                        .iter()
                        .find(|row| row.relative_path.contains("caf"))
                        .unwrap();
                    assert_eq!(
                        svc.resolve_action(&config, row, plan.update_policy),
                        if upload {
                            SyncAction::DeleteRemote
                        } else {
                            SyncAction::DeleteLocal
                        },
                        "{row:?}"
                    );
                    if recreate {
                        if upload {
                            std::fs::write(&local, b"recreated local source").unwrap();
                        } else {
                            provider.put(remote, b"recreated remote source");
                        }
                        assert_eq!(
                            svc.process_comparison_with_provider(
                                &mut provider,
                                &config,
                                row,
                                plan.update_policy
                            )
                            .await
                            .unwrap(),
                            SyncAction::Skip
                        );
                        assert!(local.exists() && provider.stored.contains_key(remote));
                    } else {
                        let result = svc
                            .perform_full_sync_with_provider(&mut provider)
                            .await
                            .unwrap();
                        assert_eq!(result.deleted, 1, "{:?}", result);
                        assert!(!svc
                            .load_index(&config)
                            .unwrap()
                            .files
                            .contains_key("café.txt"));
                        assert!(!svc
                            .load_index(&config)
                            .unwrap()
                            .cloud_receipts
                            .contains_key("café.txt"));
                    }
                }
            }
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn update_failed_overwrite_revokes_old_receipt_without_advancing_comparison_history() {
        with_scratch_index(async {
            let root = tempfile::tempdir().unwrap();
            let config = CloudConfig {
                enabled: true,
                update_only: true,
                preserve_remote_deletes: false,
                sync_direction: CompareDirection::LocalToRemote,
                local_folder: root.path().into(),
                remote_folder: "/failed".into(),
                ..Default::default()
            };
            let mut provider = MemoryProvider::default();
            for key in ["photo", "keep"] {
                std::fs::write(root.path().join(key), b"original").unwrap();
            }
            let svc = CloudService::new();
            svc.init(config.clone()).await;
            assert!(svc
                .perform_full_sync_with_provider(&mut provider)
                .await
                .unwrap()
                .errors
                .is_empty());
            let before = svc.load_index(&config).unwrap();
            assert!(before.cloud_receipts.contains_key("photo"));
            std::fs::write(root.path().join("photo"), b"edited source").unwrap();
            filetime::set_file_mtime(
                root.path().join("photo"),
                filetime::FileTime::from_unix_time(2_000_000_000, 0),
            )
            .unwrap();
            provider.fail_upload = true;
            let failed = svc
                .perform_full_sync_with_provider(&mut provider)
                .await
                .unwrap();
            assert!(!failed.errors.is_empty());
            let saved = svc.load_index(&config).unwrap();
            assert!(!saved.cloud_receipts.contains_key("photo"));
            assert_eq!(
                serde_json::to_value(&saved.files).unwrap(),
                serde_json::to_value(&before.files).unwrap()
            );
            provider.fail_upload = false;
            std::fs::remove_file(root.path().join("photo")).unwrap();
            let next = svc
                .perform_full_sync_with_provider(&mut provider)
                .await
                .unwrap();
            assert_eq!(next.deleted, 0);
            assert_eq!(provider.stored["/failed/photo"].0, b"original");
            assert!(next
                .skipped_details
                .iter()
                .any(|entry| entry.path == "photo" && entry.needs_review));
        });
    }

    /// S3's LIST upload clock and Swift fractional list dates cannot invalidate a stable STAT snapshot.
    #[test]
    #[cfg(target_os = "linux")]
    fn update_plan_and_executor_use_the_same_provider_stat_clock() {
        with_scratch_index(async {
            for listed in ["2030-01-01T00:00:00Z", "2023-11-14T22:13:20.123456Z"] {
                for newer_destination in [true, false] {
                    let root = tempfile::tempdir().unwrap();
                    let config = CloudConfig {
                        enabled: true,
                        update_only: true,
                        sync_direction: CompareDirection::RemoteToLocal,
                        local_folder: root.path().into(),
                        remote_folder: "/clock".into(),
                        ..Default::default()
                    };
                    let mut provider = MemoryProvider {
                        list_time: Some(listed.into()),
                        ..Default::default()
                    };
                    provider.stored.insert(
                        "/clock/photo".into(),
                        (
                            b"remote source".to_vec(),
                            DateTime::<Utc>::from_timestamp(1_700_000_000, 0)
                                .unwrap()
                                .to_rfc3339(),
                        ),
                    );
                    std::fs::write(root.path().join("photo"), b"local destination").unwrap();
                    filetime::set_file_mtime(
                        root.path().join("photo"),
                        filetime::FileTime::from_unix_time(
                            if newer_destination {
                                1_800_000_000
                            } else {
                                1_600_000_000
                            },
                            0,
                        ),
                    )
                    .unwrap();
                    let svc = CloudService::new();
                    svc.init(config.clone()).await;
                    let preview = svc
                        .preview_full_sync_with_provider(&mut provider)
                        .await
                        .unwrap();
                    let result = svc
                        .perform_full_sync_with_provider(&mut provider)
                        .await
                        .unwrap();
                    assert!(result.errors.is_empty(), "{:?}", result.errors);
                    assert_eq!(preview.downloaded, u32::from(!newer_destination));
                    assert_eq!(result.downloaded, preview.downloaded);
                    assert_eq!(
                        std::fs::read(root.path().join("photo")).unwrap(),
                        if newer_destination {
                            &b"local destination"[..]
                        } else {
                            &b"remote source"[..]
                        }
                    );
                }
            }
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn one_way_update_preview_and_real_run_agree_without_a_baseline() {
        with_scratch_index(async {
            for direction in [
                CompareDirection::LocalToRemote,
                CompareDirection::RemoteToLocal,
            ] {
                let local = tempfile::tempdir().unwrap();
                let upload = direction == CompareDirection::LocalToRemote;
                let mut provider = MemoryProvider::default();
                let remote = "/update-only";
                let write_local = |name: &str, bytes: &[u8], secs: u64| {
                    let path = local.path().join(name);
                    std::fs::write(&path, bytes).unwrap();
                    std::fs::File::open(&path)
                        .unwrap()
                        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs))
                        .unwrap();
                };
                // Local and remote deliberately contain different bytes and
                // lengths; both copies of the newer destination must survive.
                write_local(
                    "keep",
                    b"local version",
                    if upload { 1_700_000_000 } else { 1_700_001_000 },
                );
                provider.stored.insert(
                    format!("{remote}/keep"),
                    (
                        b"remote newer or older version".to_vec(),
                        DateTime::<Utc>::from_timestamp(
                            if upload { 1_700_001_000 } else { 1_700_000_000 },
                            0,
                        )
                        .unwrap()
                        .to_rfc3339(),
                    ),
                );
                if upload {
                    write_local("new", b"source only", 1_700_000_000);
                    provider.put(&format!("{remote}/orphan"), b"destination only");
                } else {
                    provider.put(&format!("{remote}/new"), b"source only");
                    write_local("orphan", b"destination only", 1_700_000_000);
                }
                let before_local = std::fs::read(local.path().join("keep")).unwrap();
                let before_remote = provider.stored[&format!("{remote}/keep")].0.clone();
                let svc = CloudService::new();
                svc.init(CloudConfig {
                    enabled: true,
                    local_folder: local.path().into(),
                    remote_folder: remote.into(),
                    sync_direction: direction,
                    update_only: true,
                    preserve_remote_deletes: false,
                    // The preference must not reverse the one-way direction.
                    conflict_strategy: if upload {
                        ConflictStrategy::PreferRemote
                    } else {
                        ConflictStrategy::PreferLocal
                    },
                    ..Default::default()
                })
                .await;
                for round in 0..3 {
                    let preview = svc
                        .preview_full_sync_with_provider(&mut provider)
                        .await
                        .unwrap();
                    assert_eq!(preview.deleted, 0);
                    assert_eq!(
                        (preview.uploaded, preview.downloaded),
                        if round > 0 {
                            (0, 0)
                        } else if upload {
                            (1, 0)
                        } else {
                            (0, 1)
                        }
                    );
                    assert_eq!(
                        provider.stored.contains_key(&format!("{remote}/orphan")),
                        upload
                    );
                    assert_eq!(local.path().join("orphan").exists(), !upload);
                    let result = svc
                        .perform_full_sync_with_provider(&mut provider)
                        .await
                        .unwrap();
                    assert!(result.errors.is_empty(), "{:?}", result.errors);
                    assert_eq!(
                        (result.uploaded, result.downloaded, result.deleted),
                        (preview.uploaded, preview.downloaded, preview.deleted)
                    );
                    assert_eq!(
                        std::fs::read(local.path().join("keep")).unwrap(),
                        before_local
                    );
                    assert_eq!(provider.stored[&format!("{remote}/keep")].0, before_remote);
                    assert_eq!(local.path().join("orphan").exists(), !upload);
                    assert_eq!(
                        provider.stored.contains_key(&format!("{remote}/orphan")),
                        upload
                    );
                    let warnings: Vec<_> = result
                        .skipped_details
                        .iter()
                        .filter(|entry| entry.needs_review)
                        .collect();
                    assert_eq!(warnings.len(), 1);
                    assert_eq!(warnings[0].path, "orphan");
                    assert!(warnings[0].reason.contains("AeroSync"));
                    assert!(preview
                        .skipped_details
                        .iter()
                        .any(|entry| entry.path == "orphan" && entry.needs_review));
                    assert!(!svc
                        .load_index(&*svc.config.read().await)
                        .unwrap()
                        .files
                        .contains_key("orphan"));
                    if upload {
                        assert_eq!(provider.stored[&format!("{remote}/new")].0, b"source only");
                    } else {
                        assert_eq!(
                            std::fs::read(local.path().join("new")).unwrap(),
                            b"source only"
                        );
                    }
                }
            }
        });
    }

    #[test]
    fn update_delete_limit_counts_files_and_keeps_the_small_folder_allowance() {
        assert!(!CloudService::update_delete_safety_trips(9, 9));
        assert!(!CloudService::update_delete_safety_trips(10, 20));
        assert!(CloudService::update_delete_safety_trips(10, 19));
        assert!(CloudService::update_delete_safety_trips(20, 20));
    }

    // The scratch-index fixture isolates the application data root through XDG only on Linux.
    #[test]
    #[cfg(target_os = "linux")]
    fn one_way_update_first_cycle_untracked_files_stay_out_of_the_baseline() {
        with_scratch_index(async {
            for direction in [
                CompareDirection::LocalToRemote,
                CompareDirection::RemoteToLocal,
            ] {
                let local = tempfile::tempdir().unwrap();
                let upload = direction == CompareDirection::LocalToRemote;
                let mut provider = MemoryProvider::default();
                let remote = "/mass-update-only";
                for i in 0..3 {
                    let name = format!("source-{i}");
                    if upload {
                        std::fs::write(local.path().join(name), b"source").unwrap();
                    } else {
                        provider.put(&format!("{remote}/{name}"), b"source");
                    }
                }
                for i in 0..20 {
                    let name = format!("orphan-{i}");
                    if upload {
                        provider.put(&format!("{remote}/{name}"), b"destination");
                    } else {
                        std::fs::write(local.path().join(name), b"destination").unwrap();
                    }
                }
                let svc = CloudService::new();
                svc.init(CloudConfig {
                    enabled: true,
                    local_folder: local.path().into(),
                    remote_folder: remote.into(),
                    sync_direction: direction,
                    update_only: true,
                    preserve_remote_deletes: false,
                    ..Default::default()
                })
                .await;
                // Repeating the cycle cannot convert refused orphans into
                // deletion authority via a newly saved baseline.
                for _ in 0..2 {
                    let preview = svc
                        .preview_full_sync_with_provider(&mut provider)
                        .await
                        .unwrap();
                    assert_eq!(preview.deleted, 0);
                    assert!(preview.errors.is_empty(), "{:?}", preview.errors);
                    assert_eq!(
                        preview
                            .skipped_details
                            .iter()
                            .filter(|entry| entry.needs_review)
                            .count(),
                        20
                    );
                    let result = svc
                        .perform_full_sync_with_provider(&mut provider)
                        .await
                        .unwrap();
                    assert_eq!(result.deleted, 0);
                    assert_eq!(result.errors, preview.errors);
                    assert_eq!(
                        result
                            .skipped_details
                            .iter()
                            .filter(|entry| entry.needs_review)
                            .count(),
                        20
                    );
                    assert!(!svc
                        .load_index(&*svc.config.read().await)
                        .unwrap()
                        .files
                        .keys()
                        .any(|name| name.starts_with("orphan-")));
                    for i in 0..20 {
                        let name = format!("orphan-{i}");
                        let bytes = if upload {
                            provider.stored[&format!("{remote}/{name}")].0.clone()
                        } else {
                            std::fs::read(local.path().join(name)).unwrap()
                        };
                        assert_eq!(bytes, b"destination");
                    }
                }
            }
        });
    }

    // The scratch-index fixture relocates the application data root only on Linux.
    #[test]
    #[cfg(target_os = "linux")]
    fn one_way_update_baselined_deletes_respect_the_mass_limit() {
        with_scratch_index(async {
            for direction in [
                CompareDirection::LocalToRemote,
                CompareDirection::RemoteToLocal,
            ] {
                for removed in [1, 20] {
                    let local = tempfile::tempdir().unwrap();
                    let upload = direction == CompareDirection::LocalToRemote;
                    let remote = "/baselined-update";
                    let mut provider = MemoryProvider::default();
                    for i in 0..removed + 3 {
                        let name = format!("file-{i}");
                        if upload {
                            std::fs::write(local.path().join(name), b"synced bytes").unwrap();
                        } else {
                            provider.put(&format!("{remote}/{name}"), b"synced bytes");
                        }
                    }
                    let svc = CloudService::new();
                    let config = CloudConfig {
                        enabled: true,
                        local_folder: local.path().into(),
                        remote_folder: remote.into(),
                        sync_direction: direction,
                        update_only: true,
                        preserve_remote_deletes: false,
                        ..Default::default()
                    };
                    svc.init(config.clone()).await;
                    let first = svc
                        .perform_full_sync_with_provider(&mut provider)
                        .await
                        .unwrap();
                    assert!(first.errors.is_empty(), "{:?}", first.errors);
                    let original_receipts =
                        serde_json::to_value(svc.load_index(&config).unwrap().cloud_receipts)
                            .unwrap();
                    let original_baseline =
                        serde_json::to_value(svc.load_index(&config).unwrap().files).unwrap();
                    assert_eq!(original_baseline.as_object().unwrap().len(), removed + 3);
                    for i in 0..removed {
                        let name = format!("file-{i}");
                        if upload {
                            std::fs::remove_file(local.path().join(name)).unwrap();
                        } else {
                            provider.stored.remove(&format!("{remote}/{name}"));
                        }
                    }
                    let preview = svc
                        .preview_full_sync_with_provider(&mut provider)
                        .await
                        .unwrap();
                    let result = svc
                        .perform_full_sync_with_provider(&mut provider)
                        .await
                        .unwrap();
                    let expected = if removed == 1 { 1 } else { 0 };
                    assert_eq!(preview.deleted, expected);
                    assert_eq!(result.deleted, expected);
                    assert_eq!(preview.errors, result.errors);
                    assert_eq!(result.errors.is_empty(), removed == 1);
                    assert!(result
                        .skipped_details
                        .iter()
                        .all(|entry| !entry.needs_review));
                    for i in 0..removed {
                        let name = format!("file-{i}");
                        let present = if upload {
                            provider.stored.contains_key(&format!("{remote}/{name}"))
                        } else {
                            local.path().join(name).exists()
                        };
                        assert_eq!(present, removed == 20);
                    }
                    if removed == 20 {
                        assert_eq!(
                            serde_json::to_value(svc.load_index(&config).unwrap().files).unwrap(),
                            original_baseline
                        );
                        assert_eq!(
                            serde_json::to_value(svc.load_index(&config).unwrap().cloud_receipts)
                                .unwrap(),
                            original_receipts
                        );
                        assert!(result.errors[0].contains("blocked 20 deletes"));
                        let again = svc
                            .perform_full_sync_with_provider(&mut provider)
                            .await
                            .unwrap();
                        assert_eq!(again.deleted, 0);
                        assert!(again
                            .skipped_details
                            .iter()
                            .all(|entry| !entry.needs_review));
                        assert_eq!(
                            serde_json::to_value(svc.load_index(&config).unwrap().files).unwrap(),
                            original_baseline
                        );
                        assert_eq!(
                            serde_json::to_value(svc.load_index(&config).unwrap().cloud_receipts)
                                .unwrap(),
                            original_receipts
                        );
                    }
                }
            }
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn one_way_update_incomplete_first_scan_does_not_delete_visible_orphans() {
        with_scratch_index(async {
            let local = tempfile::tempdir().unwrap();
            std::fs::write(local.path().join("new"), b"source only").unwrap();
            let mut provider = MemoryProvider {
                broken: Some("/update-only/broken".into()),
                ..Default::default()
            };
            provider.put("/update-only/broken/invisible", b"cannot list this folder");
            provider.put("/update-only/orphan", b"visible destination only");
            let svc = CloudService::new();
            svc.init(CloudConfig {
                enabled: true,
                local_folder: local.path().into(),
                remote_folder: "/update-only".into(),
                sync_direction: CompareDirection::LocalToRemote,
                update_only: true,
                preserve_remote_deletes: false,
                ..Default::default()
            })
            .await;
            let preview = svc
                .preview_full_sync_with_provider(&mut provider)
                .await
                .unwrap();
            assert_eq!(preview.deleted, 0);
            let result = svc
                .perform_full_sync_with_provider(&mut provider)
                .await
                .unwrap();
            assert_eq!(result.deleted, 0);
            assert!(provider.stored.contains_key("/update-only/orphan"));
            assert!(provider
                .stored
                .contains_key("/update-only/broken/invisible"));
        });
    }

    fn gone_config(local: &std::path::Path) -> CloudConfig {
        CloudConfig {
            enabled: true,
            local_folder: local.to_path_buf(),
            remote_folder: GONE_REMOTE.into(),
            sync_direction: CompareDirection::Bidirectional,
            ..Default::default()
        }
    }

    /// Sync `names` up in a first clean cycle, then delete `gone.txt` here and,
    /// as another device would, on the remote.
    async fn synced_then_gone_on_both(
        svc: &CloudService,
        provider: &mut MemoryProvider,
        local: &std::path::Path,
        names: &[&str],
    ) {
        for name in names {
            let path = local.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, name).unwrap();
        }
        svc.init(gone_config(local)).await;
        let first = svc.perform_full_sync_with_provider(provider).await.unwrap();
        assert!(first.errors.is_empty(), "{:?}", first.errors);
        assert_eq!(first.file_details.len(), names.len());
        std::fs::remove_file(local.join("gone.txt")).unwrap();
        provider.stored.remove(&format!("{GONE_REMOTE}/gone.txt"));
    }

    /// `gone_config` as one setup of the wizard saves it.
    fn setup_config(local: &std::path::Path, setup: Option<&str>) -> CloudConfig {
        CloudConfig {
            setup_id: setup.map(str::to_string),
            ..gone_config(local)
        }
    }

    /// A clean cycle over `names`, in the setup `setup`.
    async fn synced_in_setup(
        provider: &mut MemoryProvider,
        local: &std::path::Path,
        setup: Option<&str>,
        names: &[&str],
    ) {
        for name in names {
            std::fs::write(local.join(name), name).unwrap();
        }
        let first = full_cycle(provider, setup_config(local, setup)).await;
        assert!(first.errors.is_empty(), "{:?}", first.errors);
        assert_eq!(first.uploaded as usize, names.len());
    }

    /// One full cycle of a service that remembers nothing of an earlier one,
    /// as after a restart.
    async fn full_cycle(provider: &mut MemoryProvider, config: CloudConfig) -> SyncOperationResult {
        let svc = CloudService::new();
        svc.init(config).await;
        svc.perform_full_sync_with_provider(provider).await.unwrap()
    }

    /// Most of the baseline is withheld, and most of what can still delete is
    /// gone on this computer: the gate measures the deletes against those files
    /// alone, not against the ones that can cause none.
    #[cfg(target_os = "linux")]
    #[test]
    fn withheld_files_do_not_hide_a_mass_deletion_from_the_gate() {
        with_scratch_index(async {
            let local = tempfile::tempdir().unwrap();
            let mut provider = MemoryProvider::default();
            let own: Vec<String> = (0..10).map(|i| format!("own{i}.txt")).collect();
            let held: Vec<String> = (0..30).map(|i| format!("held{i:02}.txt")).collect();
            let names: Vec<&str> = own.iter().chain(&held).map(String::as_str).collect();
            synced_in_setup(&mut provider, local.path(), Some("one"), &names).await;

            // The withheld ones are on this side only, and stay withheld.
            let root = local.path().to_string_lossy().into_owned();
            let mut index = crate::sync::load_sync_index(&root, GONE_REMOTE)
                .unwrap()
                .unwrap();
            index.withheld_keys = held.iter().cloned().collect();
            crate::sync::save_sync_index(&index).unwrap();
            for name in &held {
                provider.stored.remove(&format!("{GONE_REMOTE}/{name}"));
            }
            for name in &own[..8] {
                std::fs::remove_file(local.path().join(name)).unwrap();
            }

            let cycle = full_cycle(&mut provider, setup_config(local.path(), Some("one"))).await;
            assert_eq!(cycle.deleted, 0);
            for name in &names {
                let there = format!("{GONE_REMOTE}/{name}");
                assert!(provider.stored.contains_key(&there), "{there}");
                assert!(local.path().join(name).exists(), "{name}");
            }
        });
    }

    /// The gate counts only what can be deleted: folders, which AeroCloud never
    /// deletes, and files whose last transfer never settled make a folder
    /// larger, not a mass deletion smaller.
    #[cfg(target_os = "linux")]
    #[test]
    fn folders_and_unsettled_files_do_not_hide_a_mass_deletion() {
        with_scratch_index(async {
            for unsettled in [false, true] {
                let case = if unsettled { "unsettled" } else { "folders" };
                let local = tempfile::tempdir().unwrap();
                let mut provider = MemoryProvider::default();
                let own: Vec<String> = (0..10).map(|i| format!("own{i}.txt")).collect();
                let names: Vec<&str> = own.iter().map(String::as_str).collect();
                synced_in_setup(&mut provider, local.path(), Some("one"), &names).await;

                // Neither is on any side now: what is left is only history.
                let root = local.path().to_string_lossy().into_owned();
                let mut index = crate::sync::load_sync_index(&root, GONE_REMOTE)
                    .unwrap()
                    .unwrap();
                assert_eq!(index.files.len(), 10, "setup, {case}");
                for i in 0..30 {
                    let entry = SyncIndexEntry {
                        size: 0,
                        modified: unsettled.then_some(UNSETTLED_BASELINE),
                        is_dir: !unsettled,
                        uploaded_at: None,
                    };
                    index.files.insert(format!("other{i:02}"), entry);
                }
                crate::sync::save_sync_index(&index).unwrap();
                for name in &own[..8] {
                    std::fs::remove_file(local.path().join(name)).unwrap();
                }

                let config = setup_config(local.path(), Some("one"));
                let cycle = full_cycle(&mut provider, config).await;
                assert_eq!(cycle.deleted, 0, "{case}");
                for name in &names {
                    let there = format!("{GONE_REMOTE}/{name}");
                    assert!(provider.stored.contains_key(&there), "{case}: {there}");
                }
            }
        });
    }

    /// AeroCloud stopped after the scan read a deletion, while an earlier file
    /// uploads or while the local copy is archived: the copy on the other side
    /// stays, and so does its baseline entry, so the next cycle of the same
    /// setup still deletes it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_stop_after_the_scan_holds_the_deletes_back() {
        use std::sync::atomic::{AtomicBool, Ordering};
        with_scratch_index(async {
            for (deleted_locally, while_archiving) in [(true, false), (false, false), (false, true)]
            {
                let case = format!("locally: {deleted_locally}, archiving: {while_archiving}");
                let local = tempfile::tempdir().unwrap();
                let mut provider = MemoryProvider::default();
                let config = setup_config(local.path(), Some("one"));
                synced_in_setup(
                    &mut provider,
                    local.path(),
                    Some("one"),
                    &["keep.txt", "off.txt"],
                )
                .await;
                let here = local.path().join("off.txt");
                let there = format!("{GONE_REMOTE}/off.txt");
                if deleted_locally {
                    std::fs::remove_file(&here).unwrap();
                } else {
                    provider.stored.remove(&there).unwrap();
                }
                std::fs::write(local.path().join("a-new.txt"), b"new").unwrap();

                let stopped = Arc::new(AtomicBool::new(false));
                let stop: Arc<dyn Fn() + Send + Sync> = {
                    let stopped = stopped.clone();
                    Arc::new(move || stopped.store(true, Ordering::SeqCst))
                };
                let mut svc = CloudService::new();
                svc.stop = Some({
                    let stopped = stopped.clone();
                    Arc::new(move || stopped.load(Ordering::SeqCst))
                });
                if while_archiving {
                    svc.after_local_archive = Some(stop);
                } else {
                    provider.on_after_upload = Some(stop);
                }
                svc.init(config.clone()).await;
                let cycle = svc
                    .perform_full_sync_with_provider(&mut provider)
                    .await
                    .unwrap();
                provider.on_after_upload = None;
                assert!(stopped.load(Ordering::SeqCst), "{case}");
                assert!(cycle.errors.is_empty(), "{case}: {:?}", cycle.errors);
                assert_eq!((cycle.uploaded, cycle.deleted), (1, 0), "{case}");
                assert_eq!(here.exists(), !deleted_locally, "{case}");
                assert_eq!(
                    provider.stored.contains_key(&there),
                    deleted_locally,
                    "{case}"
                );

                let next = full_cycle(&mut provider, config).await;
                assert!(next.errors.is_empty(), "{case}: {:?}", next.errors);
                assert_eq!(next.deleted, 1, "{case}");
                assert!(!here.exists() && !provider.stored.contains_key(&there));
            }
        });
    }

    /// The reported case: AeroCloud disabled, a file deleted on one side,
    /// AeroCloud set up again on the same folders and profile. The index of
    /// the first setup is still there, and read as authority it deleted the
    /// surviving copy in the first cycle, unasked. Both ways round the file
    /// comes back, as it is on the side that kept it. Once that cycle is
    /// clean, a deletion is a deletion again.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_setup_restores_a_file_deleted_while_aerocloud_was_off() {
        with_scratch_index(async {
            for deleted_locally in [true, false] {
                let local = tempfile::tempdir().unwrap();
                let mut provider = MemoryProvider::default();
                synced_in_setup(
                    &mut provider,
                    local.path(),
                    Some("one"),
                    &["keep.txt", "off.txt"],
                )
                .await;
                let here = local.path().join("off.txt");
                let there = format!("{GONE_REMOTE}/off.txt");
                // Edited on the side that keeps it, too.
                if deleted_locally {
                    std::fs::remove_file(&here).unwrap();
                    provider.put(&there, b"edited while off");
                } else {
                    provider.stored.remove(&there).unwrap();
                    std::fs::write(&here, b"edited while off").unwrap();
                }

                let two = setup_config(local.path(), Some("two"));
                let again = full_cycle(&mut provider, two.clone()).await;
                assert!(again.errors.is_empty(), "{:?}", again.errors);
                assert_eq!(again.deleted, 0, "deleted locally: {deleted_locally}");
                assert_eq!(std::fs::read(&here).unwrap(), b"edited while off");
                assert_eq!(provider.stored[&there].0, b"edited while off");

                // The setup has seen both sides: its deletions propagate.
                if deleted_locally {
                    std::fs::remove_file(&here).unwrap();
                } else {
                    provider.stored.remove(&there).unwrap();
                }
                let later = full_cycle(&mut provider, two).await;
                assert!(later.errors.is_empty(), "{:?}", later.errors);
                assert_eq!(later.deleted, 1, "deleted locally: {deleted_locally}");
                assert!(!here.exists());
                assert!(!provider.stored.contains_key(&there));
                assert!(local.path().join("keep.txt").exists());
            }
        });
    }

    /// AeroCloud running in setup `one`, with one pair on the same folders.
    fn running_with_a_pair(local: &std::path::Path) {
        let running = setup_config(local, Some("one"));
        crate::cloud_pairs::with_cloud_pairs_mut(|stored| {
            stored.pairs = vec![crate::cloud_pairs::CloudPathPair::from_legacy(&running)];
            Ok(())
        })
        .unwrap();
        crate::cloud_config::with_cloud_config_mut(|stored| {
            *stored = running;
            Ok(())
        })
        .unwrap();
    }

    /// The pairs can be read and not written when Disable has to renew them.
    /// `aerocloud pair sync` runs them with AeroCloud off, so a Disable that went
    /// on would leave them the history of a setup that has ended, and a file
    /// deleted on one side since would be deleted on the other. It is refused,
    /// with both files as they were, and works once the pairs can be written.
    #[test]
    fn a_disable_that_cannot_renew_the_pairs_is_refused() {
        with_isolated_index(async {
            let local = tempfile::tempdir().unwrap();
            let mut provider = MemoryProvider::default();
            let names = ["keep.txt", "off.txt"];
            synced_in_setup(&mut provider, local.path(), Some("one"), &names).await;
            running_with_a_pair(local.path());
            let pairs = crate::cloud_pairs::get_pairs_path();
            let config = crate::cloud_config::get_config_path();
            let files = || {
                (
                    std::fs::read(&pairs).unwrap(),
                    std::fs::read(&config).unwrap(),
                )
            };
            let before = files();
            // The save writes there first: it fails, the read does not.
            let blocked = pairs.with_extension("tmp");
            std::fs::create_dir(&blocked).unwrap();
            let refused = crate::end_setup();
            std::fs::remove_dir(&blocked).unwrap();
            if refused.is_err() {
                assert!(files() == before, "a refused Disable changed a file");
                crate::end_setup().unwrap();
            }
            assert!(!crate::cloud_config::load_cloud_config().enabled);

            std::fs::remove_file(local.path().join("off.txt")).unwrap();
            let stored = crate::cloud_pairs::load_cloud_pairs_config_strict().unwrap();
            let synced = full_cycle(&mut provider, stored.pairs[0].to_cloud_config()).await;
            assert!(synced.errors.is_empty(), "{:?}", synced.errors);
            assert!(
                provider
                    .stored
                    .contains_key(&format!("{GONE_REMOTE}/off.txt")),
                "the copy left was deleted by a pair sync after Disable"
            );
            assert!(local.path().join("off.txt").exists());
            let err = refused.expect_err("refused");
            assert!(err.contains(&*pairs.to_string_lossy()), "{err}");
        });
    }

    /// A pairs file that cannot be read now may be read later, with the setup
    /// its pairs had: Disable is refused. One whose content is damaged holds no
    /// pair to sync, and one that is not there holds none: Disable goes on.
    #[test]
    fn a_disable_goes_on_only_over_pairs_that_cannot_sync() {
        with_isolated_index(async {
            let local = tempfile::tempdir().unwrap();
            let pairs = crate::cloud_pairs::get_pairs_path();
            let mut wrong = Vec::new();
            for (case, content, ends) in [
                ("unreadable", None, false),
                ("not JSON", Some(b"{".as_slice()), true),
                ("not text", Some(b"\xff\xfe".as_slice()), true),
                ("missing", None, true),
            ] {
                running_with_a_pair(local.path());
                std::fs::remove_file(&pairs).unwrap();
                match content {
                    Some(bytes) => std::fs::write(&pairs, bytes).unwrap(),
                    // A folder in its place: there, and no read of it works.
                    None if !ends => std::fs::create_dir(&pairs).unwrap(),
                    None => {}
                }
                let ended = crate::end_setup();
                let off = !crate::cloud_config::load_cloud_config().enabled;
                if ended.is_ok() != ends || off != ends {
                    wrong.push(format!("{case}: {ended:?}, off: {off}"));
                }
                if let Err(e) = &ended {
                    assert!(e.contains(&*pairs.to_string_lossy()), "{case}: {e}");
                }
                if content.is_some() {
                    assert_eq!(std::fs::read(&pairs).ok().as_deref(), content, "{case}");
                    std::fs::remove_file(&pairs).unwrap();
                } else if !ends {
                    std::fs::remove_dir(&pairs).unwrap();
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        });
    }

    /// The setup that goes on is not a new one: after a restart, an app
    /// update (neither the config nor the index records a setup) or a
    /// reinstall that keeps the config, a deletion propagates as before.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_continuing_setup_still_propagates_a_deletion() {
        with_scratch_index(async {
            for setup in [Some("one"), None] {
                let local = tempfile::tempdir().unwrap();
                let mut provider = MemoryProvider::default();
                synced_in_setup(&mut provider, local.path(), setup, &["keep.txt", "off.txt"]).await;
                std::fs::remove_file(local.path().join("off.txt")).unwrap();
                let next = full_cycle(&mut provider, setup_config(local.path(), setup)).await;
                assert!(next.errors.is_empty(), "{:?}", next.errors);
                assert_eq!(next.deleted, 1, "{setup:?}");
                assert!(!provider
                    .stored
                    .contains_key(&format!("{GONE_REMOTE}/off.txt")));
            }
        });
    }

    /// The old index still says which files changed: one edited on both sides
    /// while AeroCloud was off is a conflict, not a newer copy that wins.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_setup_still_reads_a_file_edited_on_both_sides_as_a_conflict() {
        with_scratch_index(async {
            let local = tempfile::tempdir().unwrap();
            let mut provider = MemoryProvider::default();
            synced_in_setup(&mut provider, local.path(), Some("one"), &["both.txt"]).await;
            let here = local.path().join("both.txt");
            std::fs::write(&here, b"edited here").unwrap();
            filetime::set_file_mtime(&here, filetime::FileTime::from_unix_time(1_900_000_000, 0))
                .unwrap();
            let there = format!("{GONE_REMOTE}/both.txt");
            provider.stored.insert(
                there.clone(),
                (
                    b"edited there too".to_vec(),
                    "2031-01-01T00:00:00+00:00".into(),
                ),
            );
            let config = CloudConfig {
                conflict_strategy: ConflictStrategy::AskUser,
                ..setup_config(local.path(), Some("two"))
            };
            let again = full_cycle(&mut provider, config).await;
            assert_eq!(again.conflicts, 1, "{:?}", again.errors);
            assert_eq!(std::fs::read(&here).unwrap(), b"edited here");
            assert_eq!(provider.stored[&there].0, b"edited there too");
        });
    }

    /// The match is strict: an older app version drops the setup from the file
    /// it saves, so one side without it is another setup, not any setup.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_setup_recorded_on_one_side_only_is_another_setup() {
        with_scratch_index(async {
            for (index, config) in [(Some("one"), None), (None, Some("two"))] {
                let local = tempfile::tempdir().unwrap();
                let mut provider = MemoryProvider::default();
                synced_in_setup(&mut provider, local.path(), index, &["keep.txt", "off.txt"]).await;
                std::fs::remove_file(local.path().join("off.txt")).unwrap();
                let next = full_cycle(&mut provider, setup_config(local.path(), config)).await;
                assert!(next.errors.is_empty(), "{:?}", next.errors);
                assert_eq!(next.deleted, 0, "index {index:?}, config {config:?}");
                assert!(local.path().join("off.txt").exists());
            }
        });
    }

    /// The authority comes back file by file. One file that fails in every
    /// cycle never gets it, also across a restart, and does not hold the
    /// others: a deletion of a file seen equal on both sides propagates while
    /// the failing one still fails.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_that_always_fails_withholds_only_its_own_deletion() {
        with_scratch_index(async {
            let local = tempfile::tempdir().unwrap();
            let mut provider = MemoryProvider::default();
            synced_in_setup(
                &mut provider,
                local.path(),
                Some("one"),
                &["keep.txt", "stuck.txt", "later.txt"],
            )
            .await;
            std::fs::remove_file(local.path().join("stuck.txt")).unwrap();
            let stuck = format!("{GONE_REMOTE}/stuck.txt");
            provider.fail_download_path = Some(stuck.clone());
            let two = setup_config(local.path(), Some("two"));
            let first = full_cycle(&mut provider, two.clone()).await;
            assert!(!first.errors.is_empty());
            assert_eq!(first.deleted, 0);

            std::fs::remove_file(local.path().join("later.txt")).unwrap();
            let second = full_cycle(&mut provider, two).await;
            assert!(!second.errors.is_empty());
            assert_eq!(second.deleted, 1);
            assert!(!provider
                .stored
                .contains_key(&format!("{GONE_REMOTE}/later.txt")));
            assert!(provider.stored.contains_key(&stuck));
        });
    }

    /// A cycle of the old setup that ends after the new one was saved writes
    /// its own setup: the index stays history for the new one.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_late_save_of_the_old_setup_gives_the_new_one_no_authority() {
        with_scratch_index(async {
            let local = tempfile::tempdir().unwrap();
            let mut provider = MemoryProvider::default();
            let names = ["keep.txt", "off.txt"];
            synced_in_setup(&mut provider, local.path(), Some("one"), &names).await;
            let two = setup_config(local.path(), Some("two"));
            full_cycle(&mut provider, two.clone()).await;
            // The late one, then a deletion before the next cycle.
            full_cycle(&mut provider, setup_config(local.path(), Some("one"))).await;
            std::fs::remove_file(local.path().join("off.txt")).unwrap();
            let next = full_cycle(&mut provider, two).await;
            assert_eq!(next.deleted, 0, "{:?}", next.errors);
            assert!(local.path().join("off.txt").exists());
        });
    }

    /// AeroSync saves the index of the same two folders. What its run wrote is
    /// no deletion authority for AeroCloud.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_page_save_gives_aerocloud_no_authority() {
        with_scratch_index(async {
            let local = tempfile::tempdir().unwrap();
            let mut provider = MemoryProvider::default();
            synced_in_setup(&mut provider, local.path(), Some("one"), &["keep.txt"]).await;
            let one = setup_config(local.path(), Some("one"));
            // AeroSync sends a second file and publishes its index.
            let root = local.path().to_string_lossy().into_owned();
            std::fs::write(local.path().join("page.txt"), b"page.txt").unwrap();
            provider.put(&format!("{GONE_REMOTE}/page.txt"), b"page.txt");
            let mut page = crate::sync::load_sync_index(&root, GONE_REMOTE)
                .unwrap()
                .unwrap();
            let entry = page.files["keep.txt"].clone();
            page.files.insert("page.txt".into(), entry);
            crate::sync::save_sync_index_from_page(&page, &[], &[], "target", None).unwrap();

            std::fs::remove_file(local.path().join("page.txt")).unwrap();
            let next = full_cycle(&mut provider, one).await;
            assert!(next.errors.is_empty(), "{:?}", next.errors);
            assert_eq!(next.deleted, 0);
            assert!(local.path().join("page.txt").exists());
        });
    }

    /// The remote folder is saved as `~/docs` and becomes absolute only on the
    /// first connect. The index of the first setup is under the absolute one,
    /// which nothing knew at setup time: it is still another setup's.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_setup_with_a_login_relative_folder_deletes_nothing_either() {
        with_scratch_index(async {
            let local = tempfile::tempdir().unwrap();
            let mut provider = MemoryProvider {
                login_folder: Some("/home/u".to_string()),
                ..Default::default()
            };
            let absolute = CloudConfig {
                remote_folder: "/home/u/docs".into(),
                server_profile: "nas".into(),
                protocol_type: "sftp".into(),
                ..setup_config(local.path(), Some("one"))
            };
            for name in ["keep.txt", "off.txt"] {
                std::fs::write(local.path().join(name), name).unwrap();
            }
            let first = full_cycle(&mut provider, absolute.clone()).await;
            assert_eq!(first.uploaded, 2, "{:?}", first.errors);
            std::fs::remove_file(local.path().join("off.txt")).unwrap();

            // Disabled, and set up again as the wizard saves it.
            let saved = CloudConfig {
                remote_folder: "~/docs".into(),
                setup_id: Some("two".into()),
                ..absolute
            };
            cloud_config::with_cloud_config_mut(|stored| {
                *stored = saved.clone();
                Ok(())
            })
            .unwrap();
            let placed = anchor_login_relative_remote_folder(
                &mut provider,
                &saved,
                &resolved_as("p"),
                None,
                None,
            )
            .await
            .unwrap();
            assert_eq!(placed.as_deref(), Some("/home/u/docs"));
            let next = full_cycle(&mut provider, cloud_config::load_cloud_config()).await;
            assert!(next.errors.is_empty(), "{:?}", next.errors);
            assert_eq!(next.deleted, 0);
            assert!(local.path().join("off.txt").exists());
        });
    }

    /// A file that kept changing while it uploaded never had one content on
    /// both sides. Gone from one side afterwards, it is copied back: the other
    /// side may hold edits that were never sent. One that settled is still
    /// deleted, on either side.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_that_never_settled_is_not_deleted() {
        with_scratch_index(async {
            for (remote_gone, settled) in
                [(true, false), (false, false), (true, true), (false, true)]
            {
                let local = tempfile::tempdir().unwrap();
                let mut provider = MemoryProvider::default();
                let names = ["keep.txt", "moving.txt"];
                synced_in_setup(&mut provider, local.path(), Some("one"), &names).await;
                let root = local.path().to_string_lossy().into_owned();
                let mut index = crate::sync::load_sync_index(&root, GONE_REMOTE)
                    .unwrap()
                    .unwrap();
                if !settled {
                    index.files.get_mut("moving.txt").unwrap().modified = Some(UNSETTLED_BASELINE);
                }
                crate::sync::save_sync_index(&index).unwrap();
                let here = local.path().join("moving.txt");
                let there = format!("{GONE_REMOTE}/moving.txt");
                if remote_gone {
                    provider.stored.remove(&there).unwrap();
                } else {
                    std::fs::remove_file(&here).unwrap();
                }
                // The copy left holds an edit the other side never had.
                let edit = b"an edit never sent".as_slice();
                if !settled && remote_gone {
                    std::fs::write(&here, edit).unwrap();
                } else if !settled {
                    provider.put(&there, edit);
                }
                let next = full_cycle(&mut provider, setup_config(local.path(), Some("one"))).await;
                assert!(next.errors.is_empty(), "{:?}", next.errors);
                let case = format!("gone from the remote: {remote_gone}, settled: {settled}");
                assert_eq!(next.deleted, u32::from(settled), "{case}");
                let kept = (!settled).then_some(edit);
                assert_eq!(std::fs::read(&here).ok().as_deref(), kept, "{case}");
                let sent = provider.stored.get(&there).map(|(content, _)| &content[..]);
                assert_eq!(sent, kept, "{case}");
            }
        });
    }

    /// A file edited on one side and deleted on the other: the edit is copied
    /// back, whichever side holds it, even when its size is the same. An
    /// unedited file is still deleted, also when it was received, and on a
    /// server that dates a file by its upload.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_edit_outlives_a_deletion_on_the_other_side() {
        with_scratch_index(async {
            let old = DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap();
            let set_time = |file: &std::path::Path, time: DateTime<Utc>| {
                filetime::set_file_mtime(
                    file,
                    filetime::FileTime::from_unix_time(time.timestamp(), 0),
                )
                .unwrap();
            };
            let mut wrong = Vec::new();
            for origin in ["sent", "dated by the server", "received"] {
                for remote_gone in [true, false] {
                    for edit in [None, Some("a longer edit"), Some("NOTE.TXT")] {
                        let local = tempfile::tempdir().unwrap();
                        let mut provider = MemoryProvider::default();
                        let config = setup_config(local.path(), Some("one"));
                        let here = local.path().join("note.txt");
                        let there = format!("{GONE_REMOTE}/note.txt");
                        std::fs::write(local.path().join("keep.txt"), "keep").unwrap();
                        if origin == "received" {
                            provider.put_at(&there, b"note.txt", old);
                        } else {
                            std::fs::write(&here, "note.txt").unwrap();
                            set_time(&here, old);
                        }
                        let first = full_cycle(&mut provider, config.clone()).await;
                        assert!(first.errors.is_empty(), "{:?}", first.errors);
                        if origin == "dated by the server" {
                            let root = local.path().to_string_lossy().into_owned();
                            let index = crate::sync::load_sync_index(&root, GONE_REMOTE)
                                .unwrap()
                                .unwrap();
                            let ended = index.files["note.txt"].uploaded_at.unwrap();
                            provider.put_at(&there, b"note.txt", ended);
                        }

                        if remote_gone {
                            provider.stored.remove(&there).unwrap();
                            if let Some(edit) = edit {
                                std::fs::write(&here, edit).unwrap();
                                set_time(&here, old + chrono::Duration::seconds(1000));
                            }
                        } else {
                            std::fs::remove_file(&here).unwrap();
                            if let Some(edit) = edit {
                                let later = Utc::now() + chrono::Duration::seconds(60);
                                provider.put_at(&there, edit.as_bytes(), later);
                            }
                        }
                        let next = full_cycle(&mut provider, config).await;
                        assert!(next.errors.is_empty(), "{:?}", next.errors);
                        let left = std::fs::read(&here).ok();
                        let sent = provider
                            .stored
                            .get(&there)
                            .map(|(content, _)| content.clone());
                        let kept = edit.map(|edit| edit.as_bytes().to_vec());
                        if (next.deleted, &left, &sent) != (u32::from(edit.is_none()), &kept, &kept)
                        {
                            wrong.push(format!(
                                "{origin}, gone from the remote: {remote_gone}, edit: {edit:?}: {} deleted",
                                next.deleted
                            ));
                        }
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        });
    }

    /// The same new version put on both sides without AeroCloud (sent by hand,
    /// or restored from the same copy) is what both sides hold: deleted on one
    /// side after a cycle saw it, it is deleted on the other.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_version_put_on_both_sides_by_hand_is_history_again() {
        with_scratch_index(async {
            for remote_gone in [true, false] {
                let local = tempfile::tempdir().unwrap();
                let mut provider = MemoryProvider::default();
                let names = ["keep.txt", "note.txt"];
                synced_in_setup(&mut provider, local.path(), Some("one"), &names).await;
                let config = setup_config(local.path(), Some("one"));
                let here = local.path().join("note.txt");
                let there = format!("{GONE_REMOTE}/note.txt");
                let time = DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap();
                std::fs::write(&here, "a new version").unwrap();
                stamp(&here, 1_700_000_000);
                provider.put_at(&there, b"a new version", time);
                let seen = full_cycle(&mut provider, config.clone()).await;
                assert!(seen.errors.is_empty(), "{:?}", seen.errors);
                assert_eq!((seen.uploaded, seen.downloaded, seen.deleted), (0, 0, 0));

                if remote_gone {
                    provider.stored.remove(&there).unwrap();
                } else {
                    std::fs::remove_file(&here).unwrap();
                }
                let next = full_cycle(&mut provider, config).await;
                assert!(next.errors.is_empty(), "{:?}", next.errors);
                assert_eq!(next.deleted, 1, "gone from the remote: {remote_gone}");
                assert!(!here.exists() && !provider.stored.contains_key(&there));
            }
        });
    }

    /// The version put on both sides by hand was not uploaded by AeroCloud. If
    /// it is dated before the last upload, an edit made on the server dated
    /// between the two is an edit, not the server's stamp on that upload.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_version_put_by_hand_forgets_the_last_upload() {
        with_scratch_index(async {
            let first_at = 1_700_000_000;
            let local = tempfile::tempdir().unwrap();
            let mut provider = MemoryProvider::default();
            let config = setup_config(local.path(), Some("one"));
            let here = local.path().join("note.txt");
            let there = format!("{GONE_REMOTE}/note.txt");
            let at = |secs| DateTime::<Utc>::from_timestamp(secs, 0).unwrap();
            std::fs::write(local.path().join("keep.txt"), "keep").unwrap();
            std::fs::write(&here, "version1").unwrap();
            stamp(&here, first_at);
            let first = full_cycle(&mut provider, config.clone()).await;
            assert!(first.errors.is_empty(), "{:?}", first.errors);

            // The same size every time: only the dates tell them apart.
            std::fs::write(&here, "version2").unwrap();
            stamp(&here, first_at + 1000);
            provider.put_at(&there, b"version2", at(first_at as i64 + 1000));
            let seen = full_cycle(&mut provider, config.clone()).await;
            assert!(seen.errors.is_empty(), "{:?}", seen.errors);
            assert_eq!((seen.uploaded, seen.downloaded, seen.deleted), (0, 0, 0));

            provider.put_at(&there, b"version3", at(first_at as i64 + 2000));
            std::fs::remove_file(&here).unwrap();
            let next = full_cycle(&mut provider, config).await;
            assert!(next.errors.is_empty(), "{:?}", next.errors);
            assert_eq!(next.deleted, 0);
            assert_eq!(provider.stored[&there].0, b"version3");
            assert_eq!(std::fs::read(&here).unwrap(), b"version3");
        });
    }

    /// Two files whose names differ only in Unicode form, and an old index that
    /// maps one onto the other. The version equal across the two names is not
    /// the history of either file: the remote edit is still read as one.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_version_equal_under_another_spelling_is_not_history() {
        with_scratch_index(async {
            let (decomposed, composed) = ("cafe\u{301}.txt", "caf\u{e9}.txt");
            // The setup that wrote the index, and one that takes it over.
            for current in ["one", "two"] {
                let local = tempfile::tempdir().unwrap();
                let mut provider = MemoryProvider::default();
                let config = setup_config(local.path(), Some(current));
                for (name, content, secs) in [
                    (decomposed, "version2", 2_000_u64),
                    (composed, "one1", 1_000),
                ] {
                    std::fs::write(local.path().join(name), content).unwrap();
                    stamp(&local.path().join(name), secs);
                }
                let at = |secs| DateTime::<Utc>::from_timestamp(secs, 0).unwrap();
                let there = |name: &str| format!("{GONE_REMOTE}/{name}");
                provider.put_at(&there(composed), b"version2", at(2_000));
                provider.put_at(&there(decomposed), b"another file 123", at(4_000));
                let root = local.path().to_string_lossy().into_owned();
                let mut index = SyncIndex::new(root, GONE_REMOTE.into());
                index.setup_id = Some("one".into());
                index.files.insert(
                    decomposed.into(),
                    SyncIndexEntry {
                        size: 4,
                        modified: Some(at(1_000)),
                        is_dir: false,
                        uploaded_at: None,
                    },
                );
                index
                    .remote_spellings
                    .insert(decomposed.into(), composed.into());
                crate::sync::save_sync_index(&index).unwrap();

                let svc = CloudService::new();
                svc.init(config.clone()).await;
                let plan = svc
                    .build_sync_plan_with_provider(&mut provider, &config, false)
                    .await
                    .unwrap();
                let row = plan
                    .comparisons
                    .iter()
                    .find(|row| row.relative_path == composed)
                    .unwrap();
                assert_eq!(row.status, SyncStatus::RemoteNewer, "setup {current}");
                full_cycle(&mut provider, config).await;
                assert_eq!(
                    provider.stored[&there(composed)].0,
                    b"version2",
                    "setup {current}: the edit made there is not overwritten"
                );
            }
        });
    }

    /// A cycle that ends with an error records nothing, not even a version it
    /// saw on both sides. The next clean one does.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_cycle_does_not_record_a_version_put_by_hand() {
        with_scratch_index(async {
            let local = tempfile::tempdir().unwrap();
            let mut provider = MemoryProvider::default();
            let names = ["keep.txt", "note.txt"];
            synced_in_setup(&mut provider, local.path(), Some("one"), &names).await;
            let config = setup_config(local.path(), Some("one"));
            let root = local.path().to_string_lossy().into_owned();
            let recorded = || {
                let index = crate::sync::load_sync_index(&root, GONE_REMOTE)
                    .unwrap()
                    .unwrap();
                index.files["note.txt"].size
            };
            assert_eq!(recorded(), 8);
            std::fs::write(local.path().join("note.txt"), "a new version").unwrap();
            stamp(&local.path().join("note.txt"), 1_700_000_000);
            let time = DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap();
            provider.put_at(&format!("{GONE_REMOTE}/note.txt"), b"a new version", time);

            std::fs::write(local.path().join("fails.txt"), "x").unwrap();
            provider.fail_upload_path = Some(format!("{GONE_REMOTE}/fails.txt"));
            let failed = full_cycle(&mut provider, config.clone()).await;
            assert_eq!(failed.errors.len(), 1, "{:?}", failed.errors);
            assert_eq!(recorded(), 8, "nothing recorded");

            provider.fail_upload_path = None;
            let clean = full_cycle(&mut provider, config).await;
            assert!(clean.errors.is_empty(), "{:?}", clean.errors);
            assert_eq!(recorded(), 13);
        });
    }

    /// A one-way mirror deletes at the destination what left the source, but
    /// not a copy edited there since: it stays, cycle after cycle.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_mirror_keeps_a_copy_edited_at_the_destination() {
        with_scratch_index(async {
            for to_remote in [true, false] {
                for edited in [true, false] {
                    let local = tempfile::tempdir().unwrap();
                    let mut provider = MemoryProvider::default();
                    let config = CloudConfig {
                        sync_direction: if to_remote {
                            CompareDirection::LocalToRemote
                        } else {
                            CompareDirection::RemoteToLocal
                        },
                        preserve_remote_deletes: false,
                        ..setup_config(local.path(), Some("one"))
                    };
                    let here = local.path().join("note.txt");
                    let there = format!("{GONE_REMOTE}/note.txt");
                    for name in ["keep.txt", "note.txt"] {
                        if to_remote {
                            std::fs::write(local.path().join(name), "sent").unwrap();
                        } else {
                            provider.put(&format!("{GONE_REMOTE}/{name}"), b"sent");
                        }
                    }
                    let first = full_cycle(&mut provider, config.clone()).await;
                    assert!(first.errors.is_empty(), "{:?}", first.errors);
                    assert_eq!(first.uploaded + first.downloaded, 2);

                    if to_remote {
                        std::fs::remove_file(&here).unwrap();
                    } else {
                        provider.stored.remove(&there).unwrap();
                    }
                    if edited && to_remote {
                        provider.put(&there, b"edited there");
                    } else if edited {
                        std::fs::write(&here, "edited here").unwrap();
                    }
                    let case = format!("to the remote: {to_remote}, edited: {edited}");
                    for cycle in 0..2 {
                        let next = full_cycle(&mut provider, config.clone()).await;
                        assert!(next.errors.is_empty(), "{:?}", next.errors);
                        assert_eq!(
                            (next.uploaded, next.downloaded, next.deleted),
                            (0, 0, u32::from(!edited && cycle == 0)),
                            "{case}"
                        );
                        assert_eq!(here.exists(), edited && !to_remote, "{case}");
                        let left = provider.stored.contains_key(&there);
                        assert_eq!(left, edited && to_remote, "{case}");
                    }
                }
            }
        });
    }

    /// In one-way Update a destination that changed after the scan is kept for
    /// the user to review, with its receipt, as one that changed before it.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_update_destination_changed_after_the_scan_is_kept_for_review() {
        with_scratch_index(async {
            let local = tempfile::tempdir().unwrap();
            let mut provider = MemoryProvider::default();
            let config = CloudConfig {
                sync_direction: CompareDirection::RemoteToLocal,
                preserve_remote_deletes: false,
                update_only: true,
                ..setup_config(local.path(), Some("one"))
            };
            for name in ["keep.txt", "note.txt"] {
                provider.put(&format!("{GONE_REMOTE}/{name}"), b"sent");
            }
            let first = full_cycle(&mut provider, config.clone()).await;
            assert!(first.errors.is_empty(), "{:?}", first.errors);
            provider.stored.remove(&format!("{GONE_REMOTE}/note.txt"));

            let mut svc = CloudService::new();
            let here = local.path().join("note.txt");
            let file = here.clone();
            svc.after_local_archive = Some(Arc::new(move || {
                std::fs::write(&file, "edited while it was archived").unwrap();
            }));
            svc.init(config.clone()).await;
            let plan = svc
                .build_sync_plan_with_provider(&mut provider, &config, false)
                .await
                .unwrap();
            let row = plan
                .comparisons
                .iter()
                .find(|row| row.relative_path == "note.txt")
                .unwrap();
            assert_eq!(
                svc.resolve_action(&config, row, plan.update_policy),
                SyncAction::DeleteLocal
            );
            let done = svc
                .process_comparison_with_provider(&mut provider, &config, row, plan.update_policy)
                .await
                .unwrap();
            assert_eq!(done, SyncAction::Skip);
            assert_eq!(
                std::fs::read(&here).unwrap(),
                b"edited while it was archived"
            );
            assert!(svc.cloud_receipt_for(&config, row).is_some());
            // Marked where it was found: the row still holds the scan's state,
            // which a change made since would leave looking untouched.
            let marked = svc.withheld_updates.lock().unwrap()["note.txt"].1;
            assert!(marked, "to be reviewed");
        });
    }

    /// The local file is edited between the scan and the deletion the plan
    /// holds for it: it is kept, and the next cycle sends it. Left alone, it is
    /// deleted as planned.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_edited_after_the_scan_is_not_deleted() {
        with_scratch_index(async {
            for edited in [true, false] {
                let local = tempfile::tempdir().unwrap();
                let mut provider = MemoryProvider::default();
                let names = ["keep.txt", "note.txt"];
                synced_in_setup(&mut provider, local.path(), Some("one"), &names).await;
                let here = local.path().join("note.txt");
                let there = format!("{GONE_REMOTE}/note.txt");
                provider.stored.remove(&there).unwrap();

                let config = setup_config(local.path(), Some("one"));
                let svc = CloudService::new();
                svc.init(config.clone()).await;
                let plan = svc
                    .build_sync_plan_with_provider(&mut provider, &config, false)
                    .await
                    .unwrap();
                let row = plan
                    .comparisons
                    .iter()
                    .find(|row| row.relative_path == "note.txt")
                    .unwrap();
                assert_eq!(
                    svc.resolve_action(&config, row, plan.update_policy),
                    SyncAction::DeleteLocal
                );
                if edited {
                    std::fs::write(&here, "edited after the scan").unwrap();
                }
                let done = svc
                    .process_comparison_with_provider(
                        &mut provider,
                        &config,
                        row,
                        plan.update_policy,
                    )
                    .await
                    .unwrap();
                assert_eq!(here.exists(), edited);
                if !edited {
                    assert_eq!(done, SyncAction::DeleteLocal);
                    continue;
                }
                assert_eq!(done, SyncAction::Skip);
                let baseline = svc.post_sync_baseline(
                    std::slice::from_ref(row),
                    &config,
                    plan.index.as_ref(),
                    plan.update_policy,
                );
                assert!(baseline.contains_key("note.txt"), "still history");
                let next = full_cycle(&mut provider, config).await;
                assert!(next.errors.is_empty(), "{:?}", next.errors);
                assert_eq!(next.deleted, 0);
                assert_eq!(provider.stored[&there].0, b"edited after the scan");
            }
        });
    }

    /// A download replaces only the file the scan saw. One edited here since,
    /// or created where there was none, is kept, and the next cycle decides
    /// with a new scan. Left alone, the file is downloaded as planned.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_download_keeps_what_was_written_here_after_the_scan() {
        with_scratch_index(async {
            for (name, written) in [
                ("note.txt", true),
                ("new.txt", true),
                ("note.txt", false),
                ("new.txt", false),
            ] {
                let local = tempfile::tempdir().unwrap();
                let mut provider = MemoryProvider::default();
                let names = ["keep.txt", "note.txt"];
                synced_in_setup(&mut provider, local.path(), Some("one"), &names).await;
                let here = local.path().join(name);
                let there = format!("{GONE_REMOTE}/{name}");
                let later = Utc::now() + chrono::Duration::hours(1);
                provider.put_at(&there, b"changed on the server", later);

                let config = setup_config(local.path(), Some("one"));
                let mut svc = CloudService::new();
                if written {
                    let file = here.clone();
                    svc.after_local_archive = Some(Arc::new(move || {
                        std::fs::write(&file, "written after the scan").unwrap();
                    }));
                }
                svc.init(config.clone()).await;
                let plan = svc
                    .build_sync_plan_with_provider(&mut provider, &config, false)
                    .await
                    .unwrap();
                let row = plan
                    .comparisons
                    .iter()
                    .find(|row| row.relative_path == name)
                    .unwrap();
                assert_eq!(
                    svc.resolve_action(&config, row, plan.update_policy),
                    SyncAction::Download
                );
                let done = svc
                    .process_comparison_with_provider(
                        &mut provider,
                        &config,
                        row,
                        plan.update_policy,
                    )
                    .await
                    .unwrap();
                let content = std::fs::read(&here).unwrap();
                if !written {
                    assert_eq!(done, SyncAction::Download, "{name}");
                    assert_eq!(content, b"changed on the server", "{name}");
                    continue;
                }
                assert_eq!(content, b"written after the scan", "{name}");
                assert_eq!(done, SyncAction::Skip, "{name}");
                let reason = svc.withheld_updates.lock().unwrap()[name].0.clone();
                let expected = if name == "note.txt" {
                    "Changed after the scan"
                } else {
                    "A file is already at this path"
                };
                assert!(reason.starts_with(expected), "{name}: {reason}");
                let before = plan.index.as_ref().unwrap().files.get(name);
                assert_eq!(before.is_some(), name == "note.txt", "setup: {name}");
                let mut result = SyncOperationResult {
                    uploaded: 0,
                    downloaded: 0,
                    deleted: 0,
                    skipped: 1,
                    skipped_details: Vec::new(),
                    conflicts: 0,
                    errors: Vec::new(),
                    duration_secs: 0,
                    file_details: Vec::new(),
                };
                svc.save_post_sync_index(&plan, &mut result, &config);
                assert!(result.errors.is_empty(), "setup: {:?}", result.errors);
                let saved = crate::sync::load_sync_index(&plan.local_str, GONE_REMOTE);
                let entry = &saved.unwrap().unwrap().files[name];
                assert_eq!(entry.modified, Some(UNSETTLED_BASELINE), "{name}");
                // Two versions, the server's the newer: the next cycle asks, and
                // neither is touched.
                let next = full_cycle(&mut provider, config).await;
                assert_eq!(next.conflicts, 1, "{name}: {:?}", next.errors);
                assert_eq!(std::fs::read(&here).unwrap(), b"written after the scan");
                assert_eq!(provider.stored[&there].0, b"changed on the server");
            }
        });
    }

    /// A file kept from a download, or one that changed while it uploaded, in a
    /// cycle where another one failed, with a baseline under the server's
    /// spelling of its name, as older versions left it: the server's name stays
    /// known, or the next upload would make a second file there. An ambiguous
    /// pair, marked by an earlier cycle, gets no name.
    #[test]
    fn a_marked_file_keeps_its_name_on_the_server_when_another_file_fails() {
        with_isolated_index(async {
            for case in ["kept", "unsettled", "ambiguous"] {
                let (here, there) = ("cafe\u{301}.txt", "caf\u{e9}.txt");
                let local = tempfile::tempdir().unwrap();
                let root = local.path().to_string_lossy().into_owned();
                std::fs::write(local.path().join(here), "edited here").unwrap();
                let entry = SyncIndexEntry {
                    size: 3,
                    modified: Some(Utc::now()),
                    is_dir: false,
                    uploaded_at: None,
                };
                let mut prior = SyncIndex::new(root.clone(), "/kept".into());
                prior.files.insert(there.to_string(), entry);
                let mut found = HashMap::new();
                found.insert(there.to_string(), fi(9, 1_900_000_000));
                let mut on_disk = HashMap::new();
                on_disk.insert(here.to_string(), fi(3, 1_700_000_000));
                let options = CompareOptions::default();
                let mut rows =
                    crate::sync::classify_with_summary(on_disk, found, &options, Some(&prior))
                        .differences;
                assert_eq!(rows.len(), 1, "setup: one file under two spellings");
                assert_eq!(rows[0].relative_path, here, "setup");
                assert_eq!(rows[0].baseline_key.as_deref(), Some(there), "setup");

                let svc = CloudService::new();
                let unsettled = |name: &str| svc.unsettled.lock().unwrap().push(name.into());
                match case {
                    "kept" => svc.keep_from_download(&rows[0], &local.path().join(here)),
                    "unsettled" => unsettled(here),
                    _ => {
                        rows[0].name_match_blocked = true;
                        let marked = SyncIndexEntry {
                            size: 3,
                            modified: Some(UNSETTLED_BASELINE),
                            is_dir: false,
                            uploaded_at: None,
                        };
                        prior.files.insert(here.to_string(), marked);
                        unsettled("other.txt");
                    }
                }
                let mut errors = vec!["another file failed".to_string()];
                svc.save_unsettled_into(
                    &root,
                    "/kept",
                    &rows,
                    Some(&prior),
                    None,
                    None,
                    None,
                    &mut errors,
                );
                assert_eq!(errors.len(), 1, "setup: saved: {errors:?}");
                let saved = crate::sync::load_sync_index(&root, "/kept")
                    .unwrap()
                    .expect("setup: saved");
                assert_eq!(
                    saved.files[here].modified,
                    Some(UNSETTLED_BASELINE),
                    "setup, {case}"
                );
                let recorded = saved.remote_spellings.get(here).map(String::as_str);
                if case == "ambiguous" {
                    assert_eq!(recorded, None, "an ambiguous pair got a name");
                    continue;
                }
                assert_eq!(recorded, Some(there), "{case}: the name is lost");
                assert_eq!(
                    crate::sync::RemoteKeyIndex::build(&saved)
                        .project(here)
                        .as_deref(),
                    Some(there),
                    "{case}: the next upload goes to another name"
                );
            }
        });
    }

    /// The files under `local`, by relative path. `.aeroversions` is left out.
    #[cfg(target_os = "linux")]
    fn files_under(local: &std::path::Path) -> std::collections::BTreeMap<String, String> {
        walkdir::WalkDir::new(local)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_file())
            .map(|e| {
                let name = e.path().strip_prefix(local).unwrap();
                let content = std::fs::read(e.path()).unwrap();
                (
                    name.to_string_lossy().into_owned(),
                    String::from_utf8(content).unwrap(),
                )
            })
            .filter(|(name, _)| !name.starts_with(".aeroversions"))
            .collect()
    }

    /// A file saved here while its download runs is kept, with its own time,
    /// and nothing of the download stays behind. The cycles after it settle
    /// the two versions as the user chose, then have nothing left to do.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_saved_during_its_download_is_kept_and_then_settled() {
        const SAVED: &str = "saved here during the download";
        const SERVER: &str = "changed on the server";
        with_scratch_index(async {
            for (name, strategy) in [
                ("note.txt", ConflictStrategy::PreferLocal),
                ("new.txt", ConflictStrategy::PreferLocal),
                ("note.txt", ConflictStrategy::KeepBoth),
                ("new.txt", ConflictStrategy::KeepBoth),
                ("note.txt", ConflictStrategy::AskUser),
                ("new.txt", ConflictStrategy::AskUser),
                // No time settles a file kept in its download.
                ("note.txt", ConflictStrategy::PreferNewer),
                ("new.txt", ConflictStrategy::PreferNewer),
            ] {
                let case = format!("{name}, {strategy:?}");
                let local = tempfile::tempdir().unwrap();
                let mut provider = MemoryProvider::default();
                let names = ["keep.txt", "note.txt"];
                synced_in_setup(&mut provider, local.path(), Some("one"), &names).await;
                let here = local.path().join(name);
                let there = format!("{GONE_REMOTE}/{name}");
                let later = Utc::now() + chrono::Duration::hours(1);
                provider.put_at(&there, SERVER.as_bytes(), later);
                let config = CloudConfig {
                    conflict_strategy: strategy.clone(),
                    ..setup_config(local.path(), Some("one"))
                };
                let saves = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let (file, count) = (here.clone(), saves.clone());
                provider.on_before_download = Some(Arc::new(move || {
                    std::fs::write(&file, SAVED).unwrap();
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }));

                let first = full_cycle(&mut provider, config.clone()).await;
                provider.on_before_download = None;
                assert_eq!(
                    saves.load(std::sync::atomic::Ordering::SeqCst),
                    1,
                    "setup, {case}: one download ran, and the file was saved in it"
                );
                assert_eq!(
                    std::fs::read_to_string(&here).unwrap(),
                    SAVED,
                    "{case}: the file saved here"
                );
                let time = DateTime::<Utc>::from(here.metadata().unwrap().modified().unwrap());
                assert!(time < later, "{case}: the saved file keeps its own time");
                assert_eq!(
                    files_under(local.path()).len(),
                    if name == "new.txt" { 3 } else { 2 },
                    "{case}: nothing else is left here"
                );
                assert!(first.errors.is_empty(), "{case}: {:?}", first.errors);
                assert_eq!(first.downloaded, 0, "{case}");
                assert!(
                    first
                        .skipped_details
                        .iter()
                        .any(|row| row.path == name && row.reason.starts_with("Changed during")),
                    "{case}: {:?}",
                    first.skipped_details
                );

                if matches!(
                    strategy,
                    ConflictStrategy::AskUser | ConflictStrategy::PreferNewer
                ) {
                    // The user is asked, and neither version is touched.
                    let next = full_cycle(&mut provider, config).await;
                    assert_eq!(next.conflicts, 1, "{case}: {:?}", next.errors);
                    assert_eq!(std::fs::read_to_string(&here).unwrap(), SAVED);
                    assert_eq!(provider.stored[&there].0, SERVER.as_bytes());
                    continue;
                }
                let mut settled = false;
                for _ in 0..4 {
                    let next = full_cycle(&mut provider, config.clone()).await;
                    assert!(next.errors.is_empty(), "{case}: {:?}", next.errors);
                    settled = (next.uploaded, next.downloaded, next.conflicts) == (0, 0, 0);
                    if settled {
                        break;
                    }
                }
                assert!(settled, "{case}: the same work comes back at every cycle");
                let here_now: Vec<String> = files_under(local.path()).into_values().collect();
                let there_now: Vec<String> = provider
                    .stored
                    .values()
                    .map(|(content, _)| String::from_utf8(content.clone()).unwrap())
                    .collect();
                for (side, versions) in [("here", here_now), ("on the server", there_now)] {
                    let has = |text: &str| versions.iter().any(|version| version == text);
                    assert!(has(SAVED), "{case}: the saved version {side}");
                    assert_eq!(
                        has(SERVER),
                        strategy == ConflictStrategy::KeepBoth,
                        "{case}: the server's version {side}"
                    );
                }
            }
        });
    }

    /// A file saved here with the size its baseline has, and a time the
    /// comparison cannot tell from it, looks as if it never changed: kept from
    /// its download, it is not replaced by the next cycle either, whatever
    /// moment it was saved at.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_kept_file_that_looks_like_its_baseline_is_not_replaced_later() {
        const MINE: &str = "my notes";
        with_scratch_index(async {
            for during in [true, false] {
                let local = tempfile::tempdir().unwrap();
                let mut provider = MemoryProvider::default();
                let names = ["keep.txt", "note.txt"];
                synced_in_setup(&mut provider, local.path(), Some("one"), &names).await;
                let here = local.path().join("note.txt");
                let there = format!("{GONE_REMOTE}/note.txt");
                let old = std::fs::metadata(&here).unwrap();
                assert_eq!(old.len(), MINE.len() as u64, "setup: the same size");
                let later = Utc::now() + chrono::Duration::hours(1);
                provider.put_at(&there, b"changed on the server", later);
                // During the download the very same time, as a program that puts
                // it back leaves it; after the scan, one within the tolerance.
                let after = std::time::Duration::from_millis(if during { 0 } else { 900 });
                let time = filetime::FileTime::from_system_time(old.modified().unwrap() + after);
                let file = here.clone();
                let save: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                    std::fs::write(&file, MINE).unwrap();
                    filetime::set_file_mtime(&file, time).unwrap();
                });

                let config = setup_config(local.path(), Some("one"));
                let mut svc = CloudService::new();
                if during {
                    provider.on_before_download = Some(save);
                } else {
                    svc.after_local_archive = Some(save);
                }
                svc.init(config.clone()).await;
                let first = svc
                    .perform_full_sync_with_provider(&mut provider)
                    .await
                    .unwrap();
                provider.on_before_download = None;
                let case = format!("during the download: {during}");
                assert_eq!(first.downloaded, 0, "{case}: {:?}", first.errors);
                assert_eq!(std::fs::read_to_string(&here).unwrap(), MINE, "{case}");

                let next = full_cycle(&mut provider, config).await;
                assert_eq!(
                    std::fs::read_to_string(&here).unwrap(),
                    MINE,
                    "{case}: replaced by the next cycle"
                );
                assert_eq!(next.conflicts, 1, "{case}: {:?}", next.errors);
            }
        });
    }

    /// Another AeroFTP downloads into the folder: the files wait for the next
    /// cycle, their old content here, and that one's are left alone.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_download_into_a_folder_in_use_waits_for_the_next_cycle() {
        with_scratch_index(async {
            for strategy in [ConflictStrategy::AskUser, ConflictStrategy::KeepBoth] {
                let case = format!("{strategy:?}");
                let keep_both = strategy == ConflictStrategy::KeepBoth;
                let local = tempfile::tempdir().unwrap();
                let mut provider = MemoryProvider::default();
                let names = ["keep.txt", "note.txt"];
                synced_in_setup(&mut provider, local.path(), Some("one"), &names).await;
                let here = local.path().join("note.txt");
                let there = format!("{GONE_REMOTE}/note.txt");
                let later = Utc::now() + chrono::Duration::hours(1);
                provider.put_at(&there, b"changed on the server", later);
                let mine = if keep_both { "edited here" } else { "note.txt" };
                if keep_both {
                    std::fs::write(&here, mine).unwrap();
                }
                let stage = local.path().join(download_stage::NAME);
                std::fs::create_dir(&stage).unwrap();
                let lock = std::fs::File::create(stage.join("aerocloud.aerolock")).unwrap();
                lock.try_lock().expect("setup: the other AeroFTP has it");
                std::fs::write(stage.join("theirs.txt"), "finished").unwrap();
                let config = CloudConfig {
                    conflict_strategy: strategy,
                    ..setup_config(local.path(), Some("one"))
                };

                let first = full_cycle(&mut provider, config.clone()).await;
                assert_eq!(first.downloaded, 0, "{case}");
                assert_eq!(std::fs::read_to_string(&here).unwrap(), mine, "{case}");
                assert!(stage.join("theirs.txt").exists(), "{case}: theirs");
                let said = first
                    .skipped_details
                    .iter()
                    .map(|row| row.reason.clone())
                    .chain(first.errors.iter().cloned())
                    .any(|text| text.contains(CloudService::STAGE_BUSY));
                assert!(said, "{case}: {first:?}");

                drop(lock);
                let next = full_cycle(&mut provider, config).await;
                assert!(next.errors.is_empty(), "{case}: {:?}", next.errors);
                assert_eq!(
                    std::fs::read_to_string(&here).unwrap(),
                    "changed on the server",
                    "{case}: free again"
                );
                let copies = files_under(local.path());
                let kept = copies.values().any(|content| content == mine);
                assert_eq!(kept, keep_both, "{case}: {copies:?}");
            }
        });
    }

    /// In one-way Update a destination edited during its download is kept, and
    /// marked for the user to review: the next cycle does not replace it.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_update_destination_saved_during_its_download_is_kept_for_review() {
        with_scratch_index(async {
            let local = tempfile::tempdir().unwrap();
            let mut provider = MemoryProvider::default();
            let config = CloudConfig {
                sync_direction: CompareDirection::RemoteToLocal,
                update_only: true,
                ..setup_config(local.path(), Some("one"))
            };
            let there = format!("{GONE_REMOTE}/note.txt");
            provider.put(&there, b"sent");
            let first = full_cycle(&mut provider, config.clone()).await;
            assert_eq!(first.downloaded, 1, "setup: {:?}", first.errors);
            let later = Utc::now() + chrono::Duration::hours(1);
            provider.put_at(&there, b"changed on the server", later);
            let here = local.path().join("note.txt");
            // A new file that carries the size and the time of the old one.
            let old = std::fs::metadata(&here).unwrap();
            let time = filetime::FileTime::from_last_modification_time(&old);
            let file = here.clone();
            provider.on_before_download = Some(Arc::new(move || {
                std::fs::write(&file, "mine").unwrap();
                filetime::set_file_mtime(&file, time).unwrap();
            }));
            assert_eq!(old.len(), 4, "setup: the same size");
            let next = full_cycle(&mut provider, config.clone()).await;
            provider.on_before_download = None;
            assert_eq!(std::fs::read_to_string(&here).unwrap(), "mine");
            let row = next
                .skipped_details
                .iter()
                .find(|row| row.path == "note.txt")
                .unwrap_or_else(|| panic!("reported: {next:?}"));
            assert!(row.needs_review, "{row:?}");
            assert!(
                row.reason.contains("changed during the download"),
                "{row:?}"
            );
            let after = full_cycle(&mut provider, config).await;
            assert_eq!(after.downloaded, 0, "{after:?}");
            assert_eq!(
                std::fs::read_to_string(&here).unwrap(),
                "mine",
                "replaced by the next cycle"
            );
        });
    }

    /// Copies set aside in the same second each keep their content: with five
    /// in a row at least two share their second.
    #[test]
    fn copies_set_aside_in_the_same_second_are_all_kept() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.txt");
        let versions = ["one", "two", "three", "four", "five"];
        for version in versions {
            std::fs::write(&file, version).unwrap();
            let aside = set_aside_as_conflict(&file).unwrap();
            assert!(!file.exists(), "{version}: moved");
            assert_eq!(std::fs::read_to_string(aside).unwrap(), version);
        }
        let mut kept: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect();
        kept.sort();
        let mut versions = versions.map(String::from);
        versions.sort();
        assert_eq!(kept, versions);
    }

    /// Keep both sets the local file aside and downloads the server's in its
    /// place. A file saved at that place meanwhile is kept, with its own time,
    /// and so are the two versions it joins; the cycles after it end with all
    /// three here and on the server.
    #[cfg(target_os = "linux")]
    #[test]
    fn keep_both_keeps_a_file_saved_where_its_download_goes() {
        with_scratch_index(async {
            let local = tempfile::tempdir().unwrap();
            let mut provider = MemoryProvider::default();
            let names = ["keep.txt", "note.txt"];
            synced_in_setup(&mut provider, local.path(), Some("one"), &names).await;
            let here = local.path().join("note.txt");
            let there = format!("{GONE_REMOTE}/note.txt");
            let later = Utc::now() + chrono::Duration::hours(1);
            provider.put_at(&there, b"changed on the server", later);
            std::fs::write(&here, "edited before the cycle").unwrap();
            let config = CloudConfig {
                conflict_strategy: ConflictStrategy::KeepBoth,
                ..setup_config(local.path(), Some("one"))
            };
            let file = here.clone();
            provider.on_before_download = Some(Arc::new(move || {
                assert!(!file.exists(), "setup: the local file was set aside");
                std::fs::write(&file, "saved during the download").unwrap();
            }));

            let first = full_cycle(&mut provider, config.clone()).await;
            provider.on_before_download = None;
            assert_eq!(
                std::fs::read_to_string(&here).unwrap(),
                "saved during the download"
            );
            let time = DateTime::<Utc>::from(here.metadata().unwrap().modified().unwrap());
            assert!(time < later, "the saved file keeps its own time");
            assert!(
                first
                    .errors
                    .iter()
                    .any(|e| e.contains("a file was saved there meanwhile")),
                "{:?}",
                first.errors
            );

            let mut settled = false;
            for _ in 0..5 {
                let next = full_cycle(&mut provider, config.clone()).await;
                assert!(next.errors.is_empty(), "{:?}", next.errors);
                settled = (next.uploaded, next.downloaded, next.conflicts) == (0, 0, 0);
                if settled {
                    break;
                }
            }
            assert!(settled, "the same work comes back at every cycle");
            let here_now: Vec<String> = files_under(local.path()).into_values().collect();
            for version in [
                "edited before the cycle",
                "saved during the download",
                "changed on the server",
            ] {
                assert!(
                    here_now.iter().any(|v| v == version),
                    "{version}: {here_now:?}"
                );
                assert!(
                    provider
                        .stored
                        .values()
                        .any(|(content, _)| content == version.as_bytes()),
                    "{version}: on the server"
                );
            }
        });
    }

    /// What a crash left of a download is never sent, and the next cycle
    /// removes it. A recent part stays for the resume, and a preview removes
    /// nothing.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_cycle_removes_what_a_crash_left_of_a_download() {
        with_scratch_index(async {
            let local = tempfile::tempdir().unwrap();
            let mut provider = MemoryProvider::default();
            synced_in_setup(&mut provider, local.path(), Some("one"), &["keep.txt"]).await;
            std::fs::create_dir(local.path().join("docs")).unwrap();
            std::fs::write(local.path().join("docs/note.txt"), "note").unwrap();
            let first = full_cycle(&mut provider, setup_config(local.path(), Some("one"))).await;
            assert!(first.errors.is_empty(), "setup: {:?}", first.errors);
            let on_server = provider.stored.len();
            assert_eq!(on_server, 2, "setup: both files are on the server");
            let stages = [
                local.path().join(download_stage::NAME),
                local.path().join("docs").join(download_stage::NAME),
            ];
            for stage in &stages {
                std::fs::create_dir(stage).unwrap();
                std::fs::write(stage.join("aerocloud.aerolock"), "").unwrap();
                std::fs::write(stage.join("done.txt"), "finished, never placed").unwrap();
            }
            let part = stages[1].join("big.bin.aerotmp");
            std::fs::write(&part, "half").unwrap();
            let config = CloudConfig {
                // Not even the default patterns are there to hide it.
                exclude_patterns: Vec::new(),
                ..setup_config(local.path(), Some("one"))
            };

            let svc = CloudService::new();
            svc.init(config.clone()).await;
            svc.build_sync_plan_with_provider(&mut provider, &config, false)
                .await
                .unwrap();
            assert!(
                stages.iter().all(|stage| stage.join("done.txt").exists()),
                "a preview removes nothing"
            );

            let next = full_cycle(&mut provider, config).await;
            assert!(next.errors.is_empty(), "{:?}", next.errors);
            assert_eq!(next.uploaded, 0, "nothing of it is sent");
            assert_eq!(provider.stored.len(), on_server);
            assert!(!stages[0].exists(), "the folder of the crash is removed");
            assert!(!stages[1].join("done.txt").exists());
            assert_eq!(std::fs::read(&part).unwrap(), b"half", "kept to resume");
        });
    }

    /// A destination that cannot be written, or not even looked at, is an error
    /// of its row, not a file changed here: a name this disk does not accept,
    /// and a folder whose place a file took after the scan.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_destination_the_disk_refuses_is_an_error_not_a_skip() {
        let local = tempfile::tempdir().unwrap();
        std::fs::write(local.path().join("folder"), "mine").unwrap();
        let mut provider = MemoryProvider::default();
        let config = setup_config(local.path(), Some("one"));
        for name in ["n".repeat(300), "folder/new.txt".to_string()] {
            let there = format!("{GONE_REMOTE}/{name}");
            provider.put(&there, b"from the server");
            let mut remote = fi(15, 1_700_000_000);
            remote.path = there;
            let mut row = cmp(SyncStatus::RemoteOnly, None, Some(remote), false, false);
            row.relative_path = name;
            let svc = CloudService::new();
            let policy = UpdatePolicy::default();
            assert_eq!(
                svc.resolve_action(&config, &row, policy),
                SyncAction::Download
            );
            let done = svc
                .process_comparison_with_provider(&mut provider, &config, &row, policy)
                .await;
            assert!(
                done.as_ref().is_err_and(|e| e.contains("Download failed")),
                "{done:?}"
            );
            assert!(svc.withheld_updates.lock().unwrap().is_empty());
        }
        assert_eq!(std::fs::read(local.path().join("folder")).unwrap(), b"mine");
    }

    /// The scan listed the file, and its folder can no longer be entered: that
    /// is an error of the row, not a file changed here, and the file stays,
    /// whether the row downloads over it or deletes it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_scanned_file_that_cannot_be_looked_at_is_an_error_not_a_skip() {
        use std::os::unix::fs::PermissionsExt;
        if !a_folder_can_be_closed() {
            return;
        }
        with_scratch_index(async {
            for deletes in [false, true] {
                let local = tempfile::tempdir().unwrap();
                let mut provider = MemoryProvider::default();
                let folder = local.path().join("docs");
                std::fs::create_dir(&folder).unwrap();
                for name in ["keep.txt", "docs/note.txt"] {
                    std::fs::write(local.path().join(name), name).unwrap();
                }
                let first =
                    full_cycle(&mut provider, setup_config(local.path(), Some("one"))).await;
                assert!(first.errors.is_empty(), "{:?}", first.errors);
                let there = format!("{GONE_REMOTE}/docs/note.txt");
                if deletes {
                    provider.stored.remove(&there).unwrap();
                } else {
                    let later = Utc::now() + chrono::Duration::hours(1);
                    provider.put_at(&there, b"changed on the server", later);
                }
                let config = setup_config(local.path(), Some("one"));
                for closed_before_the_archive in [true, false] {
                    let mut svc = CloudService::new();
                    svc.init(config.clone()).await;
                    let plan = svc
                        .build_sync_plan_with_provider(&mut provider, &config, false)
                        .await
                        .unwrap();
                    let row = plan
                        .comparisons
                        .iter()
                        .find(|row| row.relative_path == "docs/note.txt")
                        .unwrap();
                    let planned = if deletes {
                        SyncAction::DeleteLocal
                    } else {
                        SyncAction::Download
                    };
                    assert_eq!(
                        svc.resolve_action(&config, row, plan.update_policy),
                        planned
                    );
                    let _restore = ModeReset(&folder);
                    let closed = folder.clone();
                    let close = move || {
                        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000))
                            .unwrap();
                    };
                    if closed_before_the_archive {
                        close();
                    } else {
                        svc.after_local_archive = Some(Arc::new(close));
                    }
                    let done = svc
                        .process_comparison_with_provider(
                            &mut provider,
                            &config,
                            row,
                            plan.update_policy,
                        )
                        .await;
                    let case = format!("{planned:?}, closed first: {closed_before_the_archive}");
                    assert!(
                        done.as_ref()
                            .is_err_and(|e| e.contains("cannot check the local path")),
                        "{case}: {done:?}"
                    );
                    assert!(svc.withheld_updates.lock().unwrap().is_empty(), "{case}");
                    drop(_restore);
                    assert_eq!(
                        std::fs::read(folder.join("note.txt")).unwrap(),
                        b"docs/note.txt",
                        "{case}"
                    );
                }
            }
        });
    }

    /// A cycle that stops in its scan shows the error, not a scan that never
    /// ends. A pause or a Disable that came during the scan is what the user
    /// asked since: a cycle leaves it on screen, whether it stops or goes to
    /// its end.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_cycle_ends_on_its_outcome_unless_aerocloud_was_paused_or_disabled() {
        with_scratch_index(async {
            let mut wrong = Vec::new();
            for stops in [true, false] {
                for (meanwhile, shown) in [
                    ("nothing", if stops { "error" } else { "idle" }),
                    ("a pause", "paused"),
                    ("a Disable", "not_configured"),
                ] {
                    let local = tempfile::tempdir().unwrap();
                    let mut provider = MemoryProvider::default();
                    synced_in_setup(&mut provider, local.path(), Some("one"), &["keep.txt"]).await;
                    let two = setup_config(local.path(), Some("two"));
                    crate::cloud_config::save_cloud_config(&two).unwrap();
                    let root = local.path().to_string_lossy().into_owned();
                    let mut svc = CloudService::new();
                    svc.before_takeover = Some(Arc::new(move || {
                        crate::cloud_config::with_cloud_config_mut(|now| {
                            now.paused = meanwhile == "a pause";
                            now.enabled = meanwhile != "a Disable";
                            Ok(())
                        })
                        .unwrap();
                        if stops {
                            // Another run publishes: this one stops.
                            let index = SyncIndex::new(root.clone(), GONE_REMOTE.into());
                            crate::sync::save_sync_index(&index).unwrap();
                        }
                    }));
                    svc.init(two).await;
                    let done = svc.perform_full_sync_with_provider(&mut provider).await;
                    assert_eq!(done.is_err(), stops, "the premise: {done:?}");
                    let status = serde_json::to_value(svc.get_status().await).unwrap();
                    if status["type"] != shown {
                        wrong.push(format!("stops {stops}, {meanwhile}: {status}"));
                    }
                    if stops && shown == "error" {
                        assert_eq!(status["message"], crate::sync::INDEX_CHANGED);
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        });
    }

    /// The date a run that read the index now would remember.
    fn stored_date_of(local: &str, remote: &str) -> Option<DateTime<Utc>> {
        crate::sync::load_sync_index(local, remote)
            .unwrap()
            .and_then(|index| index.stored_date)
    }

    /// The index as the file stores it.
    #[cfg(target_os = "linux")]
    fn stored_index(root: &str) -> serde_json::Value {
        let path = crate::sync::sync_index_dir()
            .unwrap()
            .join(crate::sync::index_filename(root, GONE_REMOTE));
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    /// A version older than setups reads the file and knows nothing of what is
    /// withheld: it must not find those entries, nor their receipts, where it
    /// reads its deletion authority. This version finds them as they were.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_older_version_finds_no_authority_in_what_is_withheld() {
        with_scratch_index(async {
            let local = tempfile::tempdir().unwrap();
            let mut provider = MemoryProvider::default();
            let names = ["keep.txt", "off.txt"];
            synced_in_setup(&mut provider, local.path(), Some("one"), &names).await;
            let root = local.path().to_string_lossy().into_owned();
            let load = || {
                crate::sync::load_sync_index(&root, GONE_REMOTE)
                    .unwrap()
                    .unwrap()
            };
            let before = load();
            assert!(before.cloud_receipts.contains_key("off.txt"));
            std::fs::remove_file(local.path().join("off.txt")).unwrap();
            let two = setup_config(local.path(), Some("two"));
            let interrupted = CloudService::new();
            interrupted.init(two.clone()).await;
            interrupted
                .build_sync_plan_with_provider(&mut provider, &two, true)
                .await
                .unwrap();
            drop(interrupted);

            let stored = stored_index(&root);
            for map in ["files", "cloud_receipts"] {
                assert!(stored[map].get("keep.txt").is_some(), "{map}");
                assert!(stored[map].get("off.txt").is_none(), "{map}");
            }
            let after = load();
            assert_eq!(after.withheld_keys, ["off.txt".to_string()].into());
            for index in [&before, &after] {
                assert_eq!(index.files["off.txt"].size, 7);
            }
            assert_eq!(
                serde_json::to_value(&after.cloud_receipts).unwrap(),
                serde_json::to_value(&before.cloud_receipts).unwrap()
            );
            // The file comes back, and its deletion is a deletion again.
            let clean = full_cycle(&mut provider, two).await;
            assert!(clean.errors.is_empty(), "{:?}", clean.errors);
            assert!(stored_index(&root)["files"].get("off.txt").is_some());
            assert!(load().withheld_keys.is_empty());
        });
    }

    /// Another run publishes the index of the same folders after this cycle
    /// read it: AeroSync, or a cycle of another process that ends with an error
    /// or sets a copy aside, and records only that. The cycle stops before its
    /// transfers and puts the older index back nowhere: neither in the takeover
    /// nor in its last save. The next one reads the newer index and takes it over.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_takeover_does_not_replace_an_index_published_since_it_was_read() {
        with_scratch_index(async {
            let mut wrong = Vec::new();
            for publisher in ["page", "page twice", "failed cycle", "keep both"] {
                let local = tempfile::tempdir().unwrap();
                let mut provider = MemoryProvider::default();
                let names = ["keep.txt", "note.txt"];
                synced_in_setup(&mut provider, local.path(), Some("one"), &names).await;
                let root = local.path().to_string_lossy().into_owned();
                let one = setup_config(local.path(), Some("one"));
                let two = setup_config(local.path(), Some("two"));
                let mut setup = Some("one");
                if publisher == "page twice" {
                    // The index the cycle reads is AeroSync's already.
                    let page = crate::sync::load_sync_index(&root, GONE_REMOTE)
                        .unwrap()
                        .unwrap();
                    crate::sync::remove_sync_index(&root, GONE_REMOTE);
                    crate::sync::save_sync_index_from_page(&page, &[], &[], "target", None)
                        .unwrap();
                    setup = None;
                }
                let mut svc = CloudService::new();
                let published = root.clone();
                svc.before_takeover = Some(Arc::new(move || {
                    let other = CloudService::new();
                    let mut index = crate::sync::load_sync_index(&published, GONE_REMOTE)
                        .unwrap()
                        .unwrap();
                    match publisher {
                        "page" | "page twice" => {
                            index.files.get_mut("note.txt").unwrap().size = 99;
                            index.last_sync = Utc::now();
                            crate::sync::save_sync_index_from_page(
                                &index,
                                &[],
                                &[],
                                "target",
                                None,
                            )
                            .unwrap();
                        }
                        "failed cycle" => {
                            other.unsettled.lock().unwrap().push("note.txt".into());
                            let mut errors = Vec::new();
                            other.save_unsettled_into(
                                &published,
                                GONE_REMOTE,
                                &[],
                                Some(&index),
                                index.stored_date,
                                None,
                                None,
                                &mut errors,
                            );
                            assert!(errors.is_empty(), "{errors:?}");
                        }
                        _ => {
                            let row = FileComparison {
                                relative_path: "note.txt".into(),
                                local_relative_path: None,
                                remote_relative_path: None,
                                name_match_blocked: false,
                                status: SyncStatus::Conflict,
                                local_info: None,
                                remote_info: None,
                                is_dir: false,
                                sync_reason: String::new(),
                                previously_synced: true,
                                baseline_key: Some("note.txt".into()),
                                recovery_fence_keys: Vec::new(),
                                recovery_fence_tokens: Vec::new(),
                            };
                            other.drop_baseline_for(&one, &row).unwrap();
                        }
                    }
                }));
                std::fs::write(local.path().join("new.txt"), "new").unwrap();
                svc.init(two.clone()).await;
                let stopped = svc.perform_full_sync_with_provider(&mut provider).await;
                let stored = crate::sync::load_sync_index(&root, GONE_REMOTE)
                    .unwrap()
                    .unwrap();
                let note = stored.files.get("note.txt");
                let kept = match publisher {
                    "page" | "page twice" => note.is_some_and(|note| note.size == 99),
                    "failed cycle" => {
                        note.is_some_and(|note| note.modified == Some(UNSETTLED_BASELINE))
                    }
                    _ => note.is_none(),
                };
                if !kept || stored.setup_id.as_deref() != setup {
                    wrong.push(format!("{publisher}: replaced"));
                }
                let new = format!("{GONE_REMOTE}/new.txt");
                if !stopped
                    .as_ref()
                    .is_err_and(|e| e == crate::sync::INDEX_CHANGED)
                    || provider.stored.contains_key(&new)
                {
                    wrong.push(format!("{publisher}: not stopped, {stopped:?}"));
                }
                full_cycle(&mut provider, two).await;
                if stored_index(&root)["setup_id"] != "two" || !provider.stored.contains_key(&new) {
                    wrong.push(format!("{publisher}: the next cycle did not take over"));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        });
    }

    /// How a run ends, and saves its index.
    #[cfg(target_os = "linux")]
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum End {
        Clean,
        WithErrors,
        /// With errors, and a newer run took the fence of a file it set aside:
        /// the save falls back to what does not depend on it.
        Superseded,
        Watcher,
    }

    /// A run that sets aside a copy of `f.txt`, edited on both sides, and sends
    /// `busy.txt`, which never stops changing. Right before it saves its index,
    /// `publish` runs. Returns the errors of the run.
    #[cfg(target_os = "linux")]
    async fn a_run_that_ends(
        end: End,
        provider: &mut MemoryProvider,
        config: &CloudConfig,
        publish: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Vec<String> {
        let folder = config.local_folder.clone();
        let root = folder.to_string_lossy().into_owned();
        std::fs::write(folder.join("f.txt"), "edited here").unwrap();
        provider.put(&format!("{GONE_REMOTE}/f.txt"), b"edited there too");
        let busy = folder.join("busy.txt");
        std::fs::write(&busy, "busy").unwrap();
        let mut paths = vec![folder.join("f.txt"), busy.clone()];
        if matches!(end, End::WithErrors | End::Superseded) {
            std::fs::write(folder.join("bad.txt"), "bad").unwrap();
            paths.push(folder.join("bad.txt"));
            provider.fail_upload_path = Some(format!("{GONE_REMOTE}/bad.txt"));
        }
        provider.on_after_upload = Some(Arc::new(move || {
            use std::io::Write;
            let mut file = std::fs::File::options().append(true).open(&busy).unwrap();
            file.write_all(b"+").unwrap();
        }));
        let mut svc = CloudService::new();
        svc.before_index_save = Some(Arc::new(move || {
            if end == End::Superseded {
                crate::sync::begin_sync_intents(&root, GONE_REMOTE, &["f.txt".into()]).unwrap();
            }
            if let Some(publish) = &publish {
                publish();
            }
        }));
        svc.init(config.clone()).await;
        let result = if end == End::Watcher {
            let changes = incremental::LocalChanges {
                paths,
                renames: Vec::new(),
            };
            let hints = incremental::IncrementalHints { compare_size: true };
            let incremental::IncrementalPrep::Work { plan, .. } =
                incremental::prepare_incremental(config, &changes, hints).unwrap()
            else {
                panic!("the premise: work for the remote");
            };
            let run = svc
                .perform_incremental_sync_with_provider(provider, plan, None)
                .await
                .unwrap();
            let incremental::IncrementalRun::Done(result, _) = run else {
                panic!("the premise: a pass that ends");
            };
            result
        } else {
            svc.perform_full_sync_with_provider(provider).await.unwrap()
        };
        assert_eq!(result.downloaded, 1, "{end:?}, the premise: {result:?}");
        assert!(
            result.errors.iter().any(|e| e.starts_with("busy.txt: ")),
            "{end:?}, the premise: never settled, {:?}",
            result.errors
        );
        provider.on_after_upload = None;
        provider.fail_upload_path = None;
        result.errors
    }

    #[cfg(target_os = "linux")]
    fn keep_both_config(local: &std::path::Path) -> CloudConfig {
        CloudConfig {
            conflict_strategy: ConflictStrategy::KeepBoth,
            ..setup_config(local, Some("one"))
        }
    }

    /// Two runs of the same folders at once, in two processes, and the one that
    /// read the older index ends last. However it ends, the index the other
    /// published stays, with what it withholds. The older run adds to it only
    /// the file whose upload never settled, and leaves active the fence of the
    /// one it set aside. When nobody published it saves its own index.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_run_does_not_replace_an_index_published_since_it_was_read() {
        with_scratch_index(async {
            let mut wrong = Vec::new();
            for end in [End::Clean, End::WithErrors, End::Superseded, End::Watcher] {
                for published in [true, false] {
                    let case = format!("{end:?}, published {published}");
                    let local = tempfile::tempdir().unwrap();
                    let mut provider = MemoryProvider::default();
                    let names = ["f.txt", "keep.txt", "off.txt"];
                    synced_in_setup(&mut provider, local.path(), Some("one"), &names).await;
                    let root = local.path().to_string_lossy().into_owned();
                    let before = stored_date_of(&root, GONE_REMOTE);
                    let theirs = Arc::new(std::sync::Mutex::new(serde_json::Value::Null));
                    let publish: Arc<dyn Fn() + Send + Sync> = {
                        let (root, theirs) = (root.clone(), theirs.clone());
                        Arc::new(move || {
                            let mut index = crate::sync::load_sync_index(&root, GONE_REMOTE)
                                .unwrap()
                                .unwrap();
                            index.setup_id = Some("two".into());
                            index.withheld_keys = ["off.txt".to_string()].into();
                            index.last_sync = Utc::now();
                            crate::sync::save_sync_index(&index).unwrap();
                            *theirs.lock().unwrap() = stored_index(&root);
                        })
                    };
                    let config = keep_both_config(local.path());
                    let errors =
                        a_run_that_ends(end, &mut provider, &config, published.then_some(publish))
                            .await;

                    let now = crate::sync::load_sync_index(&root, GONE_REMOTE)
                        .unwrap()
                        .unwrap();
                    if now.files.get("busy.txt").and_then(|busy| busy.modified)
                        != Some(UNSETTLED_BASELINE)
                    {
                        wrong.push(format!("{case}: the unsettled upload is lost"));
                    }
                    let fenced = now.pending_recovery_keys.contains("f.txt");
                    if fenced != (published || end == End::Superseded) {
                        wrong.push(format!("{case}: fence of the copy set aside {fenced}"));
                    }
                    if now.stored_date == before {
                        wrong.push(format!("{case}: the index keeps its older date"));
                    }
                    let refused = errors
                        .iter()
                        .any(|e| e.contains("Failed to save AeroCloud sync index"));
                    if refused != (published || end == End::Superseded) {
                        wrong.push(format!("{case}: reported {errors:?}"));
                    }
                    if published {
                        let mut stored = stored_index(&root);
                        let mut theirs = theirs.lock().unwrap().clone();
                        assert!(theirs["withheld_files"].get("off.txt").is_some());
                        stored["files"].as_object_mut().unwrap().remove("busy.txt");
                        for index in [&mut stored, &mut theirs] {
                            index.as_object_mut().unwrap().remove("last_sync");
                        }
                        if stored != theirs {
                            wrong.push(format!("{case}: replaced"));
                        }
                    } else if now.setup_id.as_deref() != Some("one") {
                        wrong.push(format!("{case}: not saved"));
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        });
    }

    /// What the older index would cost. The other run saw `back.txt` gone from
    /// both sides and forgot it; then someone put the file back on the remote,
    /// as it was. Read against the older index it is a file deleted here, and
    /// the remote copy goes too. The next run brings it down instead.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_put_back_after_another_run_forgot_it_is_not_deleted() {
        with_scratch_index(async {
            let mut wrong = Vec::new();
            for end in [End::Clean, End::WithErrors, End::Superseded, End::Watcher] {
                let local = tempfile::tempdir().unwrap();
                let mut provider = MemoryProvider::default();
                let names = ["back.txt", "f.txt", "keep.txt"];
                synced_in_setup(&mut provider, local.path(), Some("one"), &names).await;
                let root = local.path().to_string_lossy().into_owned();
                let back = local.path().join("back.txt");
                let publish: Arc<dyn Fn() + Send + Sync> = {
                    let (root, back) = (root.clone(), back.clone());
                    Arc::new(move || {
                        std::fs::remove_file(&back).unwrap();
                        let mut index = crate::sync::load_sync_index(&root, GONE_REMOTE)
                            .unwrap()
                            .unwrap();
                        index.files.remove("back.txt").unwrap();
                        index.cloud_receipts.remove("back.txt");
                        index.last_sync = Utc::now();
                        crate::sync::save_sync_index(&index).unwrap();
                    })
                };
                let config = keep_both_config(local.path());
                a_run_that_ends(end, &mut provider, &config, Some(publish)).await;
                full_cycle(&mut provider, config).await;
                let there = provider
                    .stored
                    .contains_key(&format!("{GONE_REMOTE}/back.txt"));
                if !there || !back.exists() {
                    wrong.push(format!("{end:?}: there {there}, here {}", back.exists()));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        });
    }

    /// The stored index is of another profile on the same folders, so this run
    /// reads none. It still saves its own when nobody published meanwhile, and
    /// leaves the other profile's alone when it was published again.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_run_that_reads_no_index_knows_the_date_of_the_stored_one() {
        with_scratch_index(async {
            let mut wrong = Vec::new();
            for with_errors in [false, true] {
                for published in [false, true] {
                    let case = format!("with errors {with_errors}, published {published}");
                    let local = tempfile::tempdir().unwrap();
                    let mut provider = MemoryProvider::default();
                    std::fs::write(local.path().join("keep.txt"), "keep.txt").unwrap();
                    let mut other = setup_config(local.path(), Some("one"));
                    other.server_profile_id = Some("other".into());
                    let first = full_cycle(&mut provider, other.clone()).await;
                    assert!(first.errors.is_empty(), "{:?}", first.errors);

                    let mine = CloudConfig {
                        server_profile_id: Some("mine".into()),
                        ..other
                    };
                    let root = local.path().to_string_lossy().into_owned();
                    let mut svc = CloudService::new();
                    assert!(svc.load_index_checked(&mine).unwrap().is_none());
                    if with_errors {
                        svc.unsettled.lock().unwrap().push("busy.txt".into());
                        std::fs::write(local.path().join("bad.txt"), "bad").unwrap();
                        provider.fail_upload_path = Some(format!("{GONE_REMOTE}/bad.txt"));
                    }
                    let theirs = Arc::new(std::sync::Mutex::new(serde_json::Value::Null));
                    if published {
                        let (root, theirs) = (root.clone(), theirs.clone());
                        svc.before_index_save = Some(Arc::new(move || {
                            let mut index = crate::sync::load_sync_index(&root, GONE_REMOTE)
                                .unwrap()
                                .unwrap();
                            index.last_sync = Utc::now();
                            crate::sync::save_sync_index(&index).unwrap();
                            *theirs.lock().unwrap() = stored_index(&root);
                        }));
                    }
                    svc.init(mine).await;
                    let result = svc
                        .perform_full_sync_with_provider(&mut provider)
                        .await
                        .unwrap();
                    let refused = result
                        .errors
                        .iter()
                        .any(|e| e.ends_with(crate::sync::INDEX_CHANGED));
                    let stored = stored_index(&root);
                    let kept = if published {
                        stored == *theirs.lock().unwrap()
                    } else {
                        stored["profile_id"] == "mine"
                    };
                    if refused != published || !kept {
                        wrong.push(format!("{case}: kept {kept}, {:?}", result.errors));
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        });
    }

    /// The index is AeroSync's, a file was deleted here since, and the first
    /// cycle of a new setup is not clean: the deleted file cannot be brought
    /// back, and another one kept changing while it uploaded. That cycle
    /// records the second in the index, and takes it over with it. After a
    /// restart the deleted file still comes back, on no word of the older
    /// history, and a file that was seen equal on both sides has its
    /// authority: its deletion is a deletion.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_cycle_with_errors_takes_over_the_index_of_aerosync_and_keeps_what_is_withheld() {
        with_scratch_index(async {
            let local = tempfile::tempdir().unwrap();
            let mut provider = MemoryProvider::default();
            let names = ["busy.txt", "off.txt", "same.txt"];
            synced_in_setup(&mut provider, local.path(), None, &names).await;
            let root = local.path().to_string_lossy().into_owned();
            let page = crate::sync::load_sync_index(&root, GONE_REMOTE)
                .unwrap()
                .unwrap();
            crate::sync::remove_sync_index(&root, GONE_REMOTE);
            crate::sync::save_sync_index_from_page(&page, &[], &[], "target", None).unwrap();
            assert!(!stored_index(&root)["target_identity"].is_null());
            std::fs::remove_file(local.path().join("off.txt")).unwrap();

            let there = |name: &str| format!("{GONE_REMOTE}/{name}");
            provider.fail_download_path = Some(there("off.txt"));
            let mut svc = CloudService::new();
            let unsettled = svc.unsettled.clone();
            svc.before_takeover = Some(Arc::new(move || {
                unsettled.lock().unwrap().push("busy.txt".into());
            }));
            svc.init(setup_config(local.path(), Some("two"))).await;
            let first = svc
                .perform_full_sync_with_provider(&mut provider)
                .await
                .unwrap();
            assert!(!first.errors.is_empty(), "the premise: not a clean cycle");
            let taken = stored_index(&root);
            assert_eq!(
                taken["setup_id"], "two",
                "taken over by a cycle with errors"
            );
            assert!(taken["target_identity"].is_null(), "no longer AeroSync's");
            assert!(taken["files"].get("off.txt").is_none(), "withheld");

            // A restart: only what the file holds is known.
            provider.fail_download_path = None;
            std::fs::remove_file(local.path().join("same.txt")).unwrap();
            full_cycle(&mut provider, setup_config(local.path(), Some("two"))).await;
            assert_eq!(
                std::fs::read(local.path().join("off.txt")).unwrap(),
                b"off.txt",
                "the deleted file comes back"
            );
            assert!(provider.stored.contains_key(&there("off.txt")));
            assert!(
                !provider.stored.contains_key(&there("same.txt")),
                "the file seen equal keeps its authority"
            );
            assert!(!local.path().join("same.txt").exists());
        });
    }

    /// The index is the one AeroSync published for its server, and a file was
    /// deleted here since. A new setup of AeroCloud on the same folders stops
    /// before its transfers: the index is as AeroSync left it, and AeroSync still
    /// proposes the deletion. The first clean cycle takes the index over.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_interrupted_takeover_leaves_the_history_of_aerosync() {
        with_scratch_index(async {
            let local = tempfile::tempdir().unwrap();
            let mut provider = MemoryProvider::default();
            let names = ["keep.txt", "off.txt"];
            synced_in_setup(&mut provider, local.path(), None, &names).await;
            let root = local.path().to_string_lossy().into_owned();
            let load = || {
                crate::sync::load_sync_index_for_target(&root, GONE_REMOTE, None, "target")
                    .unwrap()
                    .unwrap()
            };
            let page = load();
            crate::sync::remove_sync_index(&root, GONE_REMOTE);
            crate::sync::save_sync_index_from_page(&page, &[], &[], "target", None).unwrap();
            let file = crate::sync::sync_index_dir()
                .unwrap()
                .join(crate::sync::index_filename(&root, GONE_REMOTE));
            let published = std::fs::read(&file).unwrap();
            std::fs::remove_file(local.path().join("off.txt")).unwrap();

            let two = setup_config(local.path(), Some("two"));
            let svc = CloudService::new();
            svc.init(two.clone()).await;
            let plan = svc
                .build_sync_plan_with_provider(&mut provider, &two, true)
                .await
                .unwrap();
            assert!(plan.takeover_unsaved.is_none(), "not a failed save");
            // What AeroSync compares: the copy left on the server.
            let there = plan
                .comparisons
                .iter()
                .find(|row| row.relative_path == "off.txt")
                .and_then(|row| row.remote_info.clone())
                .expect("the premise");
            let rows = crate::sync::build_comparison_results_with_index(
                HashMap::new(),
                [("off.txt".to_string(), there)].into(),
                &CompareOptions::default(),
                Some(&load()),
            );
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].status, SyncStatus::RemoteOnly);
            assert!(rows[0].previously_synced, "AeroSync restores the file");
            assert!(
                std::fs::read(&file).unwrap() == published,
                "the index changed"
            );

            let clean = full_cycle(&mut provider, two).await;
            assert!(clean.errors.is_empty(), "{:?}", clean.errors);
            assert_eq!(stored_index(&root)["setup_id"], "two");
        });
    }

    /// What a new setup finds on its folders when its index is rebuilt after
    /// the read, and what the rebuilt index leaves out.
    #[cfg(target_os = "linux")]
    #[derive(Clone, Copy)]
    struct Rebuilt {
        stored: bool,
        other_profile: bool,
        other_folder: bool,
        pending: bool,
    }

    /// The index a new setup reads is rebuilt, so its date is not the one of
    /// the file. The cycle goes to its end and sends the new file, and the next
    /// one is clean. One that stops before its transfers leaves what is stored
    /// as it was. When another run publishes meanwhile, the cycle still stops.
    #[cfg(target_os = "linux")]
    async fn a_rebuilt_index_is_taken_over(case: Rebuilt) {
        let local = tempfile::tempdir().unwrap();
        let mut provider = MemoryProvider::default();
        let root = local.path().to_string_lossy().into_owned();
        std::fs::write(local.path().join("keep.txt"), "keep.txt").unwrap();
        if case.stored {
            let mut one = setup_config(local.path(), Some("one"));
            one.server_profile_id = case.other_profile.then(|| "other".to_string());
            let first = full_cycle(&mut provider, one).await;
            assert!(first.errors.is_empty(), "{:?}", first.errors);
        }
        std::fs::write(local.path().join("new.txt"), "new").unwrap();
        if case.pending {
            // A run that stopped before it published.
            crate::sync::begin_sync_intents(&root, GONE_REMOTE, &["new.txt".into()]).unwrap();
        }
        let file = crate::sync::sync_index_dir()
            .unwrap()
            .join(crate::sync::index_filename(&root, GONE_REMOTE));
        let before = std::fs::read(&file).ok();
        assert_eq!(before.is_some(), case.stored, "the premise");
        let mut two = setup_config(local.path(), Some("two"));
        two.server_profile_id = case.other_profile.then(|| "mine".to_string());
        let service = || {
            let mut svc = CloudService::new();
            svc.dav_folder = case.other_folder.then(|| crate::sync::DavFolderTarget {
                opened: "/dav/".into(),
                before_probe: "/".into(),
            });
            svc
        };

        let svc = service();
        svc.init(two.clone()).await;
        let plan = svc
            .build_sync_plan_with_provider(&mut provider, &two, true)
            .await
            .expect("nobody published");
        assert!(plan.takeover_unsaved.is_none());
        let rebuilt = plan.index.as_ref().expect("the premise");
        assert!(rebuilt.files.is_empty(), "the premise: rebuilt");
        assert!(
            std::fs::read(&file).ok() == before,
            "the stored index changed before the transfers"
        );

        let mut svc = service();
        let published = root.clone();
        svc.before_takeover = Some(Arc::new(move || {
            let index = SyncIndex::new(published.clone(), GONE_REMOTE.into());
            crate::sync::save_sync_index(&index).unwrap();
        }));
        svc.init(two.clone()).await;
        let stopped = svc.perform_full_sync_with_provider(&mut provider).await;
        assert!(
            stopped
                .as_ref()
                .is_err_and(|e| e == crate::sync::INDEX_CHANGED),
            "{stopped:?}"
        );
        match &before {
            Some(before) => std::fs::write(&file, before).unwrap(),
            None => std::fs::remove_file(&file).unwrap(),
        }

        let uploads = if case.stored { [1, 0] } else { [2, 0] };
        for uploaded in uploads {
            let svc = service();
            svc.init(two.clone()).await;
            let done = svc
                .perform_full_sync_with_provider(&mut provider)
                .await
                .expect("the cycle goes to its end");
            assert!(done.errors.is_empty(), "{:?}", done.errors);
            assert_eq!(done.uploaded, uploaded);
            assert_eq!(done.conflicts, 0);
            assert_eq!(stored_index(&root)["setup_id"], "two");
        }
        assert!(provider
            .stored
            .contains_key(&format!("{GONE_REMOTE}/new.txt")));
    }

    /// The first sync of the folders stopped before it published an index, and
    /// left its intents.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_setup_takes_over_folders_with_intents_and_no_index() {
        with_scratch_index(a_rebuilt_index_is_taken_over(Rebuilt {
            stored: false,
            other_profile: false,
            other_folder: false,
            pending: true,
        }));
    }

    /// The Jianguoyun profile opens another `dav` folder than the one of the
    /// stored index, with intents of an interrupted run and without.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_setup_takes_over_the_index_of_another_dav_folder() {
        for pending in [false, true] {
            with_scratch_index(a_rebuilt_index_is_taken_over(Rebuilt {
                stored: true,
                other_profile: false,
                other_folder: true,
                pending,
            }));
        }
    }

    /// The stored index is of another profile, and an interrupted run left its
    /// intents.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_setup_takes_over_the_index_of_another_profile() {
        with_scratch_index(a_rebuilt_index_is_taken_over(Rebuilt {
            stored: true,
            other_profile: true,
            other_folder: false,
            pending: true,
        }));
    }

    /// The takeover could not be saved. A clean cycle saves the same later, and
    /// so does one that fails after it began a transfer: nothing to report. One
    /// that fails before any transfer saves nothing, and says it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_takeover_that_was_not_saved_is_reported_when_nothing_saves_it_later() {
        use std::os::unix::fs::PermissionsExt;
        with_scratch_index(async {
            for (case, errors, setup) in [
                ("clean", 0, "two"),
                ("upload refused", 1, "two"),
                ("folder closed", 2, "one"),
            ] {
                if case == "folder closed" && !a_folder_can_be_closed() {
                    continue;
                }
                let local = tempfile::tempdir().unwrap();
                let mut provider = MemoryProvider::default();
                let folder = local.path().join("docs");
                std::fs::create_dir(&folder).unwrap();
                for name in ["keep.txt", "docs/note.txt"] {
                    std::fs::write(local.path().join(name), name).unwrap();
                }
                let one = setup_config(local.path(), Some("one"));
                let first = full_cycle(&mut provider, one).await;
                assert!(first.errors.is_empty(), "{:?}", first.errors);

                let mut svc = CloudService::new();
                svc.init(setup_config(local.path(), Some("two"))).await;
                let _restore = ModeReset(&folder);
                if case == "upload refused" {
                    std::fs::write(local.path().join("fails.txt"), "x").unwrap();
                    provider.fail_upload_path = Some(format!("{GONE_REMOTE}/fails.txt"));
                } else if case == "folder closed" {
                    let later = Utc::now() + chrono::Duration::hours(1);
                    let there = format!("{GONE_REMOTE}/docs/note.txt");
                    provider.put_at(&there, b"changed on the server", later);
                    let closed = folder.clone();
                    svc.before_takeover = Some(Arc::new(move || {
                        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000))
                            .unwrap();
                    }));
                }
                let root = local.path().to_string_lossy().into_owned();
                let _full = crate::sync::fail_next_sync_index_save_for_test(
                    &root,
                    GONE_REMOTE,
                    "disk full",
                );
                let done = svc
                    .perform_full_sync_with_provider(&mut provider)
                    .await
                    .unwrap();
                assert_eq!(done.errors.len(), errors, "{case}: {:?}", done.errors);
                let told = done.errors.iter().any(|e| e.contains("disk full"));
                assert_eq!(told, setup == "one", "{case}: {:?}", done.errors);
                assert_eq!(stored_index(&root)["setup_id"], setup, "{case}");
            }
        });
    }

    /// The app stops after the new setup took over the index and before any
    /// transfer. The restart finds an index of its own setup, in which the file
    /// on one side only is still history: it is copied, not deleted.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_interruption_before_the_transfers_leaves_the_file_to_be_copied() {
        with_scratch_index(async {
            for deleted_locally in [true, false] {
                let local = tempfile::tempdir().unwrap();
                let mut provider = MemoryProvider::default();
                let names = ["keep.txt", "off.txt"];
                synced_in_setup(&mut provider, local.path(), Some("one"), &names).await;
                let here = local.path().join("off.txt");
                let there = format!("{GONE_REMOTE}/off.txt");
                if deleted_locally {
                    std::fs::remove_file(&here).unwrap();
                } else {
                    provider.stored.remove(&there).unwrap();
                }
                let two = setup_config(local.path(), Some("two"));
                let interrupted = CloudService::new();
                interrupted.init(two.clone()).await;
                interrupted
                    .build_sync_plan_with_provider(&mut provider, &two, true)
                    .await
                    .unwrap();
                drop(interrupted);

                let next = full_cycle(&mut provider, two).await;
                assert!(next.errors.is_empty(), "{:?}", next.errors);
                assert_eq!(next.deleted, 0, "deleted locally: {deleted_locally}");
                assert!(here.exists());
                assert!(provider.stored.contains_key(&there));
            }
        });
    }

    /// A first cycle that fails gives the failing file no authority: the next
    /// cycle, after a restart, brings it back.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_first_cycle_of_a_new_setup_grants_no_deletion() {
        with_scratch_index(async {
            let local = tempfile::tempdir().unwrap();
            let mut provider = MemoryProvider::default();
            synced_in_setup(
                &mut provider,
                local.path(),
                Some("one"),
                &["keep.txt", "off.txt"],
            )
            .await;
            std::fs::remove_file(local.path().join("off.txt")).unwrap();
            let there = format!("{GONE_REMOTE}/off.txt");
            let two = setup_config(local.path(), Some("two"));
            provider.fail_download_path = Some(there.clone());
            let failed = full_cycle(&mut provider, two.clone()).await;
            assert!(!failed.errors.is_empty());
            assert!(provider.stored.contains_key(&there));
            provider.fail_download_path = None;
            let again = full_cycle(&mut provider, two).await;
            assert!(again.errors.is_empty(), "{:?}", again.errors);
            assert_eq!(again.deleted, 0);
            assert_eq!(
                std::fs::read(local.path().join("off.txt")).unwrap(),
                b"off.txt"
            );
        });
    }

    /// A file deleted here and on another device between two cycles is in
    /// neither scan, so no comparison named it and its baseline entry stayed
    /// for good. A file created later at that path then read as synced before
    /// and was deleted on the other side: a new local file deleted locally, a
    /// new remote one on the remote. The clean cycle that sees the path gone
    /// from both complete scans forgets it, and each new file is copied.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_path_gone_from_both_sides_is_forgotten_so_a_new_file_there_is_copied() {
        with_scratch_index(async {
            for new_on_remote in [false, true] {
                let local = tempfile::tempdir().unwrap();
                let mut provider = MemoryProvider::default();
                let svc = CloudService::new();
                synced_then_gone_on_both(
                    &svc,
                    &mut provider,
                    local.path(),
                    &["keep.txt", "gone.txt"],
                )
                .await;

                let second = svc
                    .perform_full_sync_with_provider(&mut provider)
                    .await
                    .unwrap();
                assert!(second.errors.is_empty(), "{:?}", second.errors);
                let baseline = svc.load_index(&gone_config(local.path())).unwrap();
                assert!(baseline.files.contains_key("keep.txt"));
                assert!(
                    !baseline.files.contains_key("gone.txt"),
                    "a path gone from both sides stays in the baseline"
                );

                let remote_path = format!("{GONE_REMOTE}/gone.txt");
                if new_on_remote {
                    provider.put(&remote_path, b"a new remote file");
                } else {
                    std::fs::write(local.path().join("gone.txt"), b"a new local file").unwrap();
                }
                let third = svc
                    .perform_full_sync_with_provider(&mut provider)
                    .await
                    .unwrap();
                assert!(third.errors.is_empty(), "{:?}", third.errors);
                assert_eq!(third.deleted, 0, "new on the remote: {new_on_remote}");
                let expected: &[u8] = if new_on_remote {
                    b"a new remote file"
                } else {
                    b"a new local file"
                };
                assert_eq!(
                    std::fs::read(local.path().join("gone.txt")).unwrap(),
                    expected
                );
                assert_eq!(provider.stored[&remote_path].0, expected);
            }
        });
    }

    /// Audit 4.2.5 A03: a remote folder whose listing fails while writes
    /// still work (a read-denied folder, a transient error) hides what it
    /// holds. Left in the plan, each local file under it read as LocalOnly
    /// and went up over the remote copy the scan never saw, with or without a
    /// baseline. Both sides of that folder stay out of the cycle: zero writes
    /// into it, its baseline entries kept, the rest of the tree synced. A scan
    /// that cannot list the sync folder itself refuses the cycle.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_remote_folder_that_did_not_list_gets_no_upload() {
        with_scratch_index(async {
            let hidden = format!("{GONE_REMOTE}/blocked/report.txt");
            let added = format!("{GONE_REMOTE}/blocked/new.txt");
            for with_baseline in [false, true] {
                let local = tempfile::tempdir().unwrap();
                std::fs::create_dir_all(local.path().join("blocked")).unwrap();
                std::fs::write(local.path().join("blocked/report.txt"), b"local copy").unwrap();
                std::fs::write(local.path().join("keep.txt"), b"keep").unwrap();
                let mut provider = MemoryProvider::default();
                let svc = CloudService::new();
                svc.init(gone_config(local.path())).await;
                if with_baseline {
                    let first = svc
                        .perform_full_sync_with_provider(&mut provider)
                        .await
                        .unwrap();
                    assert!(first.errors.is_empty(), "{:?}", first.errors);
                }
                // Another device writes a newer remote copy; then the folder
                // stops listing, and a new local file appears under it.
                provider.put(&hidden, b"newer remote copy");
                provider.broken = Some(format!("{GONE_REMOTE}/blocked"));
                std::fs::write(local.path().join("blocked/new.txt"), b"new").unwrap();
                std::fs::write(local.path().join("later.txt"), b"later").unwrap();

                let run = svc
                    .perform_full_sync_with_provider(&mut provider)
                    .await
                    .unwrap();
                assert_eq!(
                    provider.stored[&hidden].0, b"newer remote copy",
                    "baseline {with_baseline}: the unseen remote copy was overwritten"
                );
                assert!(
                    !provider.stored.contains_key(&added),
                    "baseline {with_baseline}: an upload reached the folder that did not list"
                );
                assert_eq!(
                    std::fs::read(local.path().join("blocked/report.txt")).unwrap(),
                    b"local copy"
                );
                assert!(
                    provider
                        .stored
                        .contains_key(&format!("{GONE_REMOTE}/later.txt")),
                    "baseline {with_baseline}: the rest of the tree still syncs ({:?})",
                    run.errors
                );
                if with_baseline {
                    let baseline = svc.load_index(&gone_config(local.path())).unwrap();
                    assert!(baseline.files.contains_key("blocked/report.txt"));
                }
            }

            // The sync folder itself does not list: nothing to bound around,
            // so the cycle is refused and writes nothing.
            let local = tempfile::tempdir().unwrap();
            std::fs::write(local.path().join("a.txt"), b"a").unwrap();
            let mut provider = MemoryProvider {
                broken: Some(GONE_REMOTE.to_string()),
                ..MemoryProvider::default()
            };
            provider.put(&format!("{GONE_REMOTE}/a.txt"), b"remote a");
            let svc = CloudService::new();
            svc.init(gone_config(local.path())).await;
            let refused = svc.perform_full_sync_with_provider(&mut provider).await;
            assert!(refused.is_err(), "{refused:?}");
            assert_eq!(
                provider.stored[&format!("{GONE_REMOTE}/a.txt")].0,
                b"remote a"
            );
        });
    }

    /// Both sides emptied (the folder cleared here and on the remote): the
    /// mass-delete gate trips on the empty sides, and the cycle still forgets
    /// what is gone from both. Kept, the old names would read as synced once
    /// the folder fills again, and a new file reusing one would be deleted.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_folder_emptied_on_both_sides_leaves_an_empty_baseline() {
        with_scratch_index(async {
            let local = tempfile::tempdir().unwrap();
            let mut provider = MemoryProvider::default();
            let svc = CloudService::new();
            synced_then_gone_on_both(
                &svc,
                &mut provider,
                local.path(),
                &["gone.txt", "sub/a.txt"],
            )
            .await;
            std::fs::remove_dir_all(local.path().join("sub")).unwrap();
            provider.stored.clear();
            let second = svc
                .perform_full_sync_with_provider(&mut provider)
                .await
                .unwrap();
            assert!(second.errors.is_empty(), "{:?}", second.errors);
            let baseline = svc.load_index(&gone_config(local.path())).unwrap();
            assert!(baseline.files.is_empty(), "{:?}", baseline.files.keys());
        });
    }

    /// Requested 79: AeroCloud records in the baseline the profile it syncs
    /// with, so that a Proton Drive switch of that profile can move it, and
    /// does not take as its baseline an index another profile wrote for the
    /// same pair of folders. `aeroftp-cli aerocloud sync` runs this engine too
    /// (`sync_one_config`).
    #[cfg(target_os = "linux")]
    #[test]
    fn the_baseline_records_the_profile_and_ignores_another_profiles() {
        with_scratch_index(async {
            let local = tempfile::tempdir().unwrap();
            std::fs::write(local.path().join("a.txt"), b"a").unwrap();
            let mut provider = MemoryProvider::default();
            let svc = CloudService::new();
            let config = CloudConfig {
                server_profile_id: Some("srv_p1".into()),
                ..gone_config(local.path())
            };
            svc.init(config.clone()).await;
            let first = svc
                .perform_full_sync_with_provider(&mut provider)
                .await
                .unwrap();
            assert!(first.errors.is_empty(), "{:?}", first.errors);
            let baseline = svc.load_index(&config).unwrap();
            assert_eq!(baseline.profile_id.as_deref(), Some("srv_p1"));
            let other = CloudConfig {
                server_profile_id: Some("srv_p2".into()),
                ..config.clone()
            };
            assert!(svc.load_index(&other).is_none());
            let unbound = CloudConfig {
                server_profile_id: None,
                ..config
            };
            assert!(svc.load_index(&unbound).is_some());
        });
    }

    /// A path the scans leave out by design is absent from both of them and is
    /// not gone: `.aeroignore`, the exclude list, an excluded folder (and what
    /// is under it), a local link or what sits behind one. Only the plain
    /// path the scans would list is forgotten.
    #[test]
    fn a_path_the_scans_leave_out_keeps_its_entry() {
        let local = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(local.path().join(".aeroignore"), "ignored/\n").unwrap();
        let keys = [
            ("gone.txt", false),
            ("debug.log", false),
            ("cache", true),
            ("cache/blob.bin", false),
            ("private", true),
            ("private/notes.txt", false),
            ("ignored/a.txt", false),
        ];
        #[cfg(unix)]
        {
            let target = outside.path();
            std::fs::write(target.join("f"), b"f").unwrap();
            std::os::unix::fs::symlink(target, local.path().join("linked")).unwrap();
            std::os::unix::fs::symlink(target.join("f"), local.path().join("link.txt")).unwrap();
        }
        let links: &[(&str, bool)] = if cfg!(unix) {
            &[("linked/a.txt", false), ("link.txt", false)]
        } else {
            &[]
        };
        let config = CloudConfig {
            local_folder: local.path().to_path_buf(),
            exclude_patterns: vec!["*.log".to_string(), "cache".to_string()],
            excluded_folders: vec!["/private/".to_string()],
            ..Default::default()
        };
        let index = SyncIndex {
            profile_id: None,
            version: SYNC_INDEX_VERSION,
            last_sync: Utc::now(),
            local_path: local.path().to_string_lossy().into_owned(),
            remote_path: GONE_REMOTE.to_string(),
            files: keys
                .iter()
                .chain(links)
                .map(|(key, is_dir)| {
                    let entry = SyncIndexEntry {
                        size: 1,
                        modified: None,
                        is_dir: *is_dir,
                        uploaded_at: None,
                    };
                    (key.to_string(), entry)
                })
                .collect(),
            remote_spellings: Default::default(),
            cloud_receipts: Default::default(),
            cloud_remote_metadata: Default::default(),
            unverified_keys: Default::default(),
            pending_recovery_keys: Default::default(),
            pending_recovery_tokens: Default::default(),
            target_identity: None,
            dav_folder: None,
            setup_id: None,
            withheld_keys: Default::default(),
            history_only_keys: Default::default(),
            read_seq: None,
            stored_date: None,
        };
        let gone = CloudService::gone_on_both(
            &config,
            &local.path().to_string_lossy(),
            &HashMap::new(),
            &HashMap::new(),
            Some(&index),
            &crate::sync_core::ScanBoundaries::default(),
        )
        .unwrap();
        assert_eq!(gone, vec!["gone.txt".to_string()]);
    }

    /// A scan that did not see the whole tree cannot say a path is gone: the
    /// cycle forgets nothing, whichever side was incomplete.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_incomplete_scan_forgets_nothing() {
        use std::os::unix::fs::PermissionsExt;
        with_scratch_index(async {
            for remote_incomplete in [true, false] {
                let local = tempfile::tempdir().unwrap();
                let mut provider = MemoryProvider::default();
                let svc = CloudService::new();
                synced_then_gone_on_both(
                    &svc,
                    &mut provider,
                    local.path(),
                    &["keep.txt", "gone.txt", "sub/a.txt"],
                )
                .await;
                let drafts = local.path().join("drafts");
                if remote_incomplete {
                    provider.broken = Some(format!("{GONE_REMOTE}/sub"));
                } else {
                    // Listed but not searchable: its entries cannot be stated.
                    std::fs::create_dir(&drafts).unwrap();
                    std::fs::write(drafts.join("note.txt"), b"x").unwrap();
                    std::fs::set_permissions(&drafts, std::fs::Permissions::from_mode(0o400))
                        .unwrap();
                }
                let second = svc.perform_full_sync_with_provider(&mut provider).await;
                if !remote_incomplete {
                    std::fs::set_permissions(&drafts, std::fs::Permissions::from_mode(0o700))
                        .unwrap();
                }
                let second = second.unwrap();
                assert!(second.errors.is_empty(), "{:?}", second.errors);
                let baseline = svc.load_index(&gone_config(local.path())).unwrap();
                assert!(
                    baseline.files.contains_key("gone.txt"),
                    "forgotten on an incomplete scan (remote incomplete: {remote_incomplete})"
                );
            }
        });
    }
}

// SECVAL-B (2026-09-19), lead 5: AeroCloud on a provider whose successful
// listing can omit a stored object (ImageKit: `listing_is_authoritative()` is
// false). Run with XDG_CONFIG_HOME pointing at a scratch folder: the sync index
// and cloud config are written under the data root.
#[cfg(test)]
mod secval_b_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Stores what is uploaded, lists every stored object EXCEPT `omit`
    /// (the ImageKit Media Library behaviour measured on 2026-08-01).
    struct OmittingProvider {
        cwd: String,
        stored: HashMap<String, (u64, String)>,
        omit: Vec<String>,
        deletes: Arc<AtomicUsize>,
    }

    fn parent_and_name(p: &str) -> (String, String) {
        let p = p.trim_end_matches('/');
        match p.rfind('/') {
            Some(0) => ("/".to_string(), p[1..].to_string()),
            Some(i) => (p[..i].to_string(), p[i + 1..].to_string()),
            None => ("/".to_string(), p.to_string()),
        }
    }

    #[async_trait::async_trait]
    impl StorageProvider for OmittingProvider {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn provider_type(&self) -> crate::providers::ProviderType {
            crate::providers::ProviderType::ImageKit
        }
        fn display_name(&self) -> String {
            "omitting".to_string()
        }
        fn listing_is_authoritative(&self) -> bool {
            false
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
            let mut out = Vec::new();
            let mut directories = std::collections::HashSet::new();
            for (full, (size, mtime)) in &self.stored {
                if let Some(rest) = full.strip_prefix(&format!("{}/", self.cwd)) {
                    if let Some((name, _)) = rest.split_once('/') {
                        if directories.insert(name.to_string()) {
                            out.push(ProviderRemoteEntry::directory(
                                name.to_string(),
                                format!("{}/{}", self.cwd, name),
                            ));
                        }
                        continue;
                    }
                }
                let (parent, name) = parent_and_name(full);
                if parent == self.cwd && !self.omit.contains(&name) {
                    let mut e = ProviderRemoteEntry::directory(name.clone(), full.clone());
                    e.is_dir = false;
                    e.size = *size;
                    e.modified = Some(mtime.clone());
                    out.push(e);
                }
            }
            Ok(out)
        }
        async fn pwd(&mut self) -> Result<String, ProviderError> {
            Ok(self.cwd.clone())
        }
        async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
            self.cwd = path.trim_end_matches('/').to_string();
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
            Err(ProviderError::NotSupported("download".to_string()))
        }
        async fn download_to_bytes(
            &mut self,
            _remote_path: &str,
        ) -> Result<Vec<u8>, ProviderError> {
            Err(ProviderError::NotSupported("download_to_bytes".to_string()))
        }
        async fn upload(
            &mut self,
            local_path: &str,
            remote_path: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            let meta =
                std::fs::metadata(local_path).map_err(|e| ProviderError::Other(e.to_string()))?;
            let mtime: DateTime<Utc> = meta.modified().unwrap().into();
            self.stored
                .insert(remote_path.to_string(), (meta.len(), mtime.to_rfc3339()));
            Ok(())
        }
        async fn mkdir(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
            self.deletes.fetch_add(1, Ordering::SeqCst);
            self.stored.remove(path);
            Ok(())
        }
        async fn rmdir(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rmdir_recursive(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rename(&mut self, _from: &str, _to: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("rename".to_string()))
        }
        async fn stat(&mut self, path: &str) -> Result<ProviderRemoteEntry, ProviderError> {
            let (size, mtime) = self
                .stored
                .get(path)
                .cloned()
                .ok_or_else(|| ProviderError::NotFound(path.to_string()))?;
            let (_, name) = parent_and_name(path);
            let mut e = ProviderRemoteEntry::directory(name, path.to_string());
            e.is_dir = false;
            e.size = size;
            e.modified = Some(mtime);
            Ok(e)
        }
        async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
            self.stored
                .get(path)
                .map(|(s, _)| *s)
                .ok_or_else(|| ProviderError::NotFound(path.to_string()))
        }
        async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
            Ok(self.stored.contains_key(path))
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("omitting".to_string())
        }
    }

    // The AeroCloud stack wraps the provider in AeroCompress (compress_enabled)
    // and/or a crypt overlay; the wrapper must carry the inner provider's answer.
    #[test]
    fn lead5_overlay_keeps_the_inner_listing_authority() {
        let inner = OmittingProvider {
            cwd: "/".into(),
            stored: HashMap::new(),
            omit: vec![],
            deletes: Arc::new(AtomicUsize::new(0)),
        };
        assert!(!inner.listing_is_authoritative());
        let wrapped = CompressOverlayProvider::new(Box::new(inner), 3);
        assert!(
            !wrapped.listing_is_authoritative(),
            "CompressOverlayProvider reports the trait default `true` over a non-authoritative provider"
        );
    }

    // Linux only: the sync index lives under the AeroFTP data root, which
    // `XDG_CONFIG_HOME` moves on Linux only, and the property under test does
    // not depend on the platform. Synchronous, so the shared environment lock
    // (a std mutex) is never held across an `.await`.
    #[cfg(target_os = "linux")]
    #[test]
    fn lead5_unlisted_object_does_not_delete_the_local_file() {
        let _env = crate::test_env::lock();
        let data = tempfile::tempdir().unwrap();
        let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", data.path());
        let outcome = std::panic::catch_unwind(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(lead5_body())
        });
        match prev_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn local_symlink_keeps_remote_file_and_prior_baseline() {
        let _env = crate::test_env::lock();
        let data = tempfile::tempdir().unwrap();
        let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", data.path());
        let outcome = std::panic::catch_unwind(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(async {
                    for (directory_link, root_link) in [(false, false), (true, false), (true, true)]
                    {
                        let root = tempfile::tempdir().unwrap();
                        let local = root.path().join("local");
                        if root_link {
                            // A root explicitly chosen through a symlink stays
                            // usable; only links below that root bound the run.
                            let backing = root.path().join("backing");
                            std::fs::create_dir(&backing).unwrap();
                            std::os::unix::fs::symlink(&backing, &local).unwrap();
                        } else {
                            std::fs::create_dir(&local).unwrap();
                        }
                        let linked_file = if directory_link {
                            "linked/data.txt"
                        } else {
                            "linked.txt"
                        };
                        if directory_link {
                            std::fs::create_dir(local.join("linked")).unwrap();
                        }
                        for name in ["keep.txt", linked_file, "deleted.txt"] {
                            std::fs::write(local.join(name), name).unwrap();
                        }
                        let config = CloudConfig {
                            enabled: true,
                            local_folder: local.clone(),
                            remote_folder: "/symlink-review".into(),
                            sync_direction: CompareDirection::Bidirectional,
                            ..Default::default()
                        };
                        let deletes = Arc::new(AtomicUsize::new(0));
                        let mut provider = OmittingProvider {
                            cwd: "/".into(),
                            stored: HashMap::new(),
                            omit: vec![],
                            deletes: deletes.clone(),
                        };
                        let svc = CloudService::new();
                        svc.init(config.clone()).await;
                        let first = svc
                            .perform_full_sync_with_provider(&mut provider)
                            .await
                            .unwrap();
                        assert!(first.errors.is_empty(), "{:?}", first.errors);
                        assert_eq!(first.file_details.len(), 3);

                        // The bytes still exist behind a link; the scan intentionally
                        // does not follow it. This is not a user deletion.
                        let target = root.path().join("relocated.txt");
                        let link_path = local.join(if directory_link {
                            "linked"
                        } else {
                            linked_file
                        });
                        std::fs::rename(&link_path, &target).unwrap();
                        std::os::unix::fs::symlink(&target, &link_path).unwrap();
                        std::fs::remove_file(local.join("deleted.txt")).unwrap();
                        let second = svc
                            .perform_full_sync_with_provider(&mut provider)
                            .await
                            .unwrap();
                        assert!(second.errors.is_empty(), "{:?}", second.errors);
                        assert!(
                            provider
                                .stored
                                .contains_key(&format!("/symlink-review/{linked_file}")),
                            "AeroCloud deleted the remote twin of a skipped local symlink"
                        );
                        assert_eq!(second.deleted, 1, "only the real deletion is propagated");
                        assert_eq!(deletes.load(Ordering::SeqCst), 1);
                        let target_file = if directory_link {
                            target.join("data.txt")
                        } else {
                            target
                        };
                        assert_eq!(std::fs::read(&target_file).unwrap(), linked_file.as_bytes());
                        let baseline = svc.load_index(&config).unwrap();
                        assert!(baseline.files.contains_key(linked_file));
                        assert!(!baseline.files.contains_key("deleted.txt"));

                        // Without a baseline this same unseen path reads as a new
                        // remote file. It must not cause a download through the link.
                        let mut empty_baseline = baseline;
                        empty_baseline.files.clear();
                        save_sync_index(&empty_baseline).unwrap();
                        let fresh = svc
                            .perform_full_sync_with_provider(&mut provider)
                            .await
                            .unwrap();
                        assert!(fresh.errors.is_empty(), "{:?}", fresh.errors);
                        assert_eq!(fresh.downloaded, 0);
                        assert_eq!(std::fs::read(&target_file).unwrap(), linked_file.as_bytes());
                    }
                })
        });
        match prev_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    /// F2 (verification of the final round): a file left unsettled (it kept
    /// changing through every send) reads as a conflict next cycle, and
    /// PreferNewer settled it by time: on a backend that sets its own time
    /// the remote, the last send, possibly torn, looked newer and was
    /// downloaded over the complete local file; PreferRemote did the same.
    /// Such a conflict is asked; PreferLocal still sends the local file.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_conflict_on_an_unsettled_file_is_asked_not_settled_by_time() {
        let _env = crate::test_env::lock();
        let data = tempfile::tempdir().unwrap();
        let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", data.path());
        let outcome = std::panic::catch_unwind(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(async {
                    for (strategy, asked) in [
                        (ConflictStrategy::PreferNewer, true),
                        (ConflictStrategy::PreferRemote, true),
                        (ConflictStrategy::PreferLocal, false),
                    ] {
                        let local = tempfile::tempdir().unwrap();
                        let file = local.path().join("f.txt");
                        std::fs::write(&file, b"payload").unwrap();
                        std::fs::File::options()
                            .write(true)
                            .open(&file)
                            .unwrap()
                            .set_modified(
                                std::time::UNIX_EPOCH
                                    + std::time::Duration::from_secs(1_750_000_000),
                            )
                            .unwrap();
                        let config = CloudConfig {
                            enabled: true,
                            local_folder: local.path().to_path_buf(),
                            remote_folder: "/unsettled".into(),
                            sync_direction: CompareDirection::Bidirectional,
                            conflict_strategy: strategy.clone(),
                            ..Default::default()
                        };
                        save_sync_index(&SyncIndex {
                            profile_id: None,
                            version: SYNC_INDEX_VERSION,
                            last_sync: Utc::now(),
                            local_path: local.path().to_string_lossy().into_owned(),
                            remote_path: "/unsettled".to_string(),
                            files: HashMap::from([(
                                "f.txt".to_string(),
                                SyncIndexEntry {
                                    size: 7,
                                    modified: Some(DateTime::<Utc>::UNIX_EPOCH),
                                    is_dir: false,
                                    uploaded_at: None,
                                },
                            )]),
                            remote_spellings: Default::default(),
                            cloud_receipts: Default::default(),
                            cloud_remote_metadata: Default::default(),
                            unverified_keys: Default::default(),
                            pending_recovery_keys: Default::default(),
                            pending_recovery_tokens: Default::default(),
                            target_identity: None,
                            dav_folder: None,
                            setup_id: None,
                            withheld_keys: Default::default(),
                            history_only_keys: Default::default(),
                            read_seq: None,
                            stored_date: None,
                        })
                        .unwrap();
                        let remote_time = DateTime::<Utc>::from_timestamp(1_760_000_000, 0)
                            .unwrap()
                            .to_rfc3339();
                        let mut provider = OmittingProvider {
                            cwd: "/".into(),
                            stored: HashMap::from([(
                                "/unsettled/f.txt".to_string(),
                                (7, remote_time),
                            )]),
                            omit: vec![],
                            deletes: Arc::new(AtomicUsize::new(0)),
                        };
                        let svc = CloudService::new();
                        svc.init(config).await;
                        let plan = svc
                            .preview_full_sync_with_provider(&mut provider)
                            .await
                            .unwrap();
                        if asked {
                            assert_eq!((plan.conflicts, plan.downloaded), (1, 0), "{strategy:?}");
                        } else {
                            assert_eq!(plan.uploaded, 1, "{strategy:?}");
                        }
                    }
                })
        });
        match prev_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    #[cfg(target_os = "linux")]
    async fn lead5_body() {
        let root = tempfile::tempdir().unwrap();
        let local = root.path().join("AeroCloud");
        std::fs::create_dir_all(&local).unwrap();
        for i in 1..=5 {
            std::fs::write(local.join(format!("photo{i}.jpg")), format!("jpeg {i}")).unwrap();
        }
        let config = CloudConfig {
            enabled: true,
            local_folder: local.clone(),
            remote_folder: format!("/secval-{}", std::process::id()),
            protocol_type: "imagekit".to_string(),
            sync_direction: CompareDirection::Bidirectional,
            ..CloudConfig::default()
        };
        eprintln!(
            "defaults: direction={:?} versioning={:?}",
            config.sync_direction, config.versioning_strategy
        );
        let deletes = Arc::new(AtomicUsize::new(0));
        let mut provider = OmittingProvider {
            cwd: "/".into(),
            stored: HashMap::new(),
            omit: vec!["photo3.jpg".to_string()],
            deletes: deletes.clone(),
        };
        let svc = CloudService::new();
        svc.init(config.clone()).await;

        let r1 = svc
            .perform_full_sync_with_provider(&mut provider)
            .await
            .unwrap();
        eprintln!(
            "cycle 1: uploaded={} deleted={} errors={:?}",
            r1.uploaded, r1.deleted, r1.errors
        );
        assert_eq!(r1.uploaded, 5);
        assert!(provider.stored.len() == 5, "the object IS stored remotely");

        let r2 = svc
            .perform_full_sync_with_provider(&mut provider)
            .await
            .unwrap();
        let still_there = local.join("photo3.jpg").exists();
        let archived = local.join(".aeroversions").exists();
        eprintln!(
            "cycle 2: uploaded={} deleted={} errors={:?}; local photo3.jpg exists={still_there}; .aeroversions present={archived}; remote deletes={}",
            r2.uploaded,
            r2.deleted,
            r2.errors,
            deletes.load(Ordering::SeqCst)
        );
        assert!(
            still_there,
            "AeroCloud deleted a local file because a non-authoritative listing omitted it"
        );
    }
}

#[cfg(test)]
mod walk_scope_tests {
    use super::*;

    /// CodeRabbit CLI on #1666: the local scan leaves a download stage folder
    /// out. The remote scan read the folder of the same name, so its files
    /// were present on the remote only and a send-only cycle with a baseline
    /// would delete them. The remote scan bounds the folder instead: neither
    /// side plans anything under it, and the file next to it still syncs.
    #[tokio::test]
    async fn a_stage_folder_bounds_both_sides_of_a_cycle() {
        use crate::providers::RemoteEntry;
        let local = tempfile::tempdir().expect("temp dir");
        std::fs::write(local.path().join("keep.txt"), b"data").unwrap();
        let stage = local.path().join("album").join(".aeroftp-fallback-dl-x");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("photo.jpg"), b"data").unwrap();
        let dirs = [
            (
                "/root",
                vec![
                    RemoteEntry::file("keep.txt".into(), "/root/keep.txt".into(), 4),
                    RemoteEntry::directory("album".into(), "/root/album".into()),
                ],
            ),
            (
                "/root/album",
                vec![RemoteEntry::directory(
                    ".aeroftp-fallback-dl-x".into(),
                    "/root/album/.aeroftp-fallback-dl-x".into(),
                )],
            ),
            (
                "/root/album/.aeroftp-fallback-dl-x",
                vec![RemoteEntry::file(
                    "photo.jpg".into(),
                    "/root/album/.aeroftp-fallback-dl-x/photo.jpg".into(),
                    4,
                )],
            ),
        ]
        .into_iter()
        .map(|(path, entries)| (path.to_string(), entries))
        .collect();
        let mut provider = crate::sync_core::scan::tests::WalkTreeProvider::new(dirs, false);
        let config = CloudConfig {
            local_folder: local.path().to_path_buf(),
            remote_folder: "/root".into(),
            ..Default::default()
        };
        let svc = CloudService::new();
        let (mut locals, local_complete) = svc.scan_local_folder(&config).await.unwrap();
        let RemoteScan {
            files: mut remotes,
            complete,
            boundaries,
        } = svc
            .scan_remote_folder_with_provider(&mut provider, &config)
            .await
            .unwrap();
        assert!(local_complete && complete);
        assert!(
            boundaries
                .unseen
                .iter()
                .any(|unseen| unseen.rel_path == "album/.aeroftp-fallback-dl-x"),
            "{:?}",
            boundaries.unseen
        );
        CloudService::bound_scan_paths(
            &local.path().to_string_lossy(),
            &mut locals,
            &mut remotes,
            boundaries,
        )
        .unwrap();
        for side in [&locals, &remotes] {
            assert!(
                side.keys().all(|path| !path.contains(".aeroftp-")),
                "{:?}",
                side.keys()
            );
        }
        assert!(locals.contains_key("keep.txt") && remotes.contains_key("keep.txt"));
    }

    /// CodeRabbit on #1666 (review 6431368305): a remote regular file named
    /// like a local download stage folder has no counterpart in the local
    /// scan, which leaves the stage out, and read as remote only, which a
    /// cycle with a baseline deletes. The local stage now bounds that path on
    /// both sides; the companion file still syncs. With the baseline entry
    /// seeded, the unbounded scans plan the remote delete (the control), the
    /// bounded ones plan nothing at that path, and the baseline cleanup keeps
    /// the entry, which neither scan looked at.
    #[tokio::test]
    async fn a_local_stage_folder_bounds_a_remote_file_of_its_name() {
        use crate::providers::RemoteEntry;
        let local = tempfile::tempdir().expect("temp dir");
        std::fs::write(local.path().join("keep.txt"), b"data").unwrap();
        let stage = local.path().join("album").join(".aeroftp-fallback-dl-x");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("photo.jpg"), b"data").unwrap();
        let dirs = [
            (
                "/root",
                vec![
                    RemoteEntry::file("keep.txt".into(), "/root/keep.txt".into(), 4),
                    RemoteEntry::directory("album".into(), "/root/album".into()),
                ],
            ),
            (
                "/root/album",
                vec![RemoteEntry::file(
                    ".aeroftp-fallback-dl-x".into(),
                    "/root/album/.aeroftp-fallback-dl-x".into(),
                    4,
                )],
            ),
        ]
        .into_iter()
        .map(|(path, entries)| (path.to_string(), entries))
        .collect();
        let mut provider = crate::sync_core::scan::tests::WalkTreeProvider::new(dirs, false);
        let config = CloudConfig {
            local_folder: local.path().to_path_buf(),
            remote_folder: "/root".into(),
            ..Default::default()
        };
        let svc = CloudService::new();
        let (mut locals, _) = svc.scan_local_folder(&config).await.unwrap();
        let RemoteScan {
            files: mut remotes,
            boundaries,
            ..
        } = svc
            .scan_remote_folder_with_provider(&mut provider, &config)
            .await
            .unwrap();
        assert!(remotes.contains_key("album/.aeroftp-fallback-dl-x"));
        let root = local.path().to_string_lossy().into_owned();
        let mut index = SyncIndex::new(root.clone(), "/root".into());
        for key in ["keep.txt", "album/.aeroftp-fallback-dl-x"] {
            index.files.insert(
                key.into(),
                SyncIndexEntry {
                    size: 4,
                    modified: None,
                    is_dir: false,
                    uploaded_at: None,
                },
            );
        }
        let delete_config = CloudConfig {
            sync_direction: CompareDirection::Bidirectional,
            preserve_remote_deletes: false,
            conflict_strategy: ConflictStrategy::AskUser,
            ..Default::default()
        };
        let options = CompareOptions::default();
        let planned = |locals: &HashMap<String, FileInfo>, remotes: &HashMap<String, FileInfo>| {
            classify_with_summary(locals.clone(), remotes.clone(), &options, Some(&index))
                .differences
                .into_iter()
                .map(|row| {
                    let action = svc.resolve_action(&delete_config, &row, UpdatePolicy::default());
                    (row.relative_path, action)
                })
                .collect::<Vec<_>>()
        };
        let blind = planned(&locals, &remotes);
        assert!(
            blind
                .iter()
                .any(|(path, action)| path == "album/.aeroftp-fallback-dl-x"
                    && *action == SyncAction::DeleteRemote),
            "the control: unbounded, the baseline deletes the remote file: {blind:?}"
        );
        let unseen_remote = boundaries.clone();
        CloudService::bound_scan_paths(&root, &mut locals, &mut remotes, boundaries).unwrap();
        assert!(
            !remotes.contains_key("album/.aeroftp-fallback-dl-x"),
            "{:?}",
            remotes.keys()
        );
        assert!(locals.contains_key("keep.txt") && remotes.contains_key("keep.txt"));
        let bounded = planned(&locals, &remotes);
        assert!(
            bounded
                .iter()
                .all(|(path, action)| path != "album/.aeroftp-fallback-dl-x"
                    && !matches!(action, SyncAction::DeleteRemote | SyncAction::DeleteLocal)),
            "{bounded:?}"
        );
        let gone = CloudService::gone_on_both(
            &config,
            &root,
            &locals,
            &remotes,
            Some(&index),
            &unseen_remote,
        )
        .unwrap();
        assert!(
            gone.is_empty(),
            "the local stage keeps its baseline entry: {gone:?}"
        );
    }

    /// CodeRabbit on #1666 (review 6431368305): a remote download stage
    /// folder bounds both scans, but the baseline cleanup asked only about
    /// local links and unreadable folders, so the baseline entries under the
    /// stage read as gone on both sides and a clean save dropped them. The
    /// cleanup now keeps what the remote scan did not see.
    #[tokio::test]
    async fn a_remote_stage_folder_keeps_its_baseline_entries() {
        use crate::providers::RemoteEntry;
        let local = tempfile::tempdir().expect("temp dir");
        std::fs::write(local.path().join("keep.txt"), b"data").unwrap();
        let dirs = [
            (
                "/root",
                vec![
                    RemoteEntry::file("keep.txt".into(), "/root/keep.txt".into(), 4),
                    RemoteEntry::directory(
                        ".aeroftp-fallback-dl-x".into(),
                        "/root/.aeroftp-fallback-dl-x".into(),
                    ),
                ],
            ),
            (
                "/root/.aeroftp-fallback-dl-x",
                vec![RemoteEntry::file(
                    "photo.jpg".into(),
                    "/root/.aeroftp-fallback-dl-x/photo.jpg".into(),
                    4,
                )],
            ),
        ]
        .into_iter()
        .map(|(path, entries)| (path.to_string(), entries))
        .collect();
        let mut provider = crate::sync_core::scan::tests::WalkTreeProvider::new(dirs, false);
        let config = CloudConfig {
            local_folder: local.path().to_path_buf(),
            remote_folder: "/root".into(),
            ..Default::default()
        };
        let svc = CloudService::new();
        let (mut locals, _) = svc.scan_local_folder(&config).await.unwrap();
        let RemoteScan {
            files: mut remotes,
            boundaries,
            ..
        } = svc
            .scan_remote_folder_with_provider(&mut provider, &config)
            .await
            .unwrap();
        let unseen_remote = boundaries.clone();
        let root = local.path().to_string_lossy().into_owned();
        CloudService::bound_scan_paths(&root, &mut locals, &mut remotes, boundaries).unwrap();
        let mut index = SyncIndex::new(root.clone(), "/root".into());
        for key in ["keep.txt", ".aeroftp-fallback-dl-x/photo.jpg"] {
            index.files.insert(
                key.into(),
                SyncIndexEntry {
                    size: 4,
                    modified: None,
                    is_dir: false,
                    uploaded_at: None,
                },
            );
        }
        let gone = CloudService::gone_on_both(
            &config,
            &root,
            &locals,
            &remotes,
            Some(&index),
            &unseen_remote,
        )
        .unwrap();
        assert!(gone.is_empty(), "{gone:?}");
        // Without what the remote scan left unseen, the entry is gone.
        let blind = CloudService::gone_on_both(
            &config,
            &root,
            &locals,
            &remotes,
            Some(&index),
            &crate::sync_core::ScanBoundaries::default(),
        )
        .unwrap();
        assert_eq!(blind, vec![".aeroftp-fallback-dl-x/photo.jpg".to_string()]);
    }

    /// The AeroCloud remote scan builds each folder's path from its parent
    /// and the name the listing gives, and its visited set compared those
    /// strings: a name that leads back to the folder (`../d1`) or above it
    /// (`d1/../..`) or out of it (`up/../../elsewhere`) is a new string each
    /// time, so the scan went down to its depth cap or indexed `/top.txt`
    /// and `/elsewhere/big.bin` as files of the sync folder. It indexes each
    /// path under the folder once, and a folder it does not follow makes
    /// the scan incomplete, which keeps deletes from propagating.
    #[tokio::test]
    async fn the_cloud_scan_indexes_each_path_under_the_folder_once() {
        let local = tempfile::tempdir().expect("temp dir");
        for shape in crate::sync_core::scan::tests::stray_listings() {
            let case = shape.case;
            let mut provider = shape.provider();
            let config = CloudConfig {
                local_folder: local.path().to_path_buf(),
                remote_folder: "/root".into(),
                ..Default::default()
            };
            let svc = CloudService::new();
            let RemoteScan {
                files,
                complete,
                boundaries,
            } = svc
                .scan_remote_folder_with_provider(&mut provider, &config)
                .await
                .unwrap_or_else(|e| panic!("{case}: {e}"));
            let mut indexed: Vec<String> = files.keys().cloned().collect();
            indexed.sort();
            let mut expected: Vec<String> = shape
                .files
                .iter()
                .chain(shape.folders)
                .map(|p| p.to_string())
                .collect();
            expected.sort();
            assert_eq!(indexed, expected, "{case}");
            assert_eq!(complete, shape.refused == 0, "{case}");
            // A folder the walk refused is named, so a cycle stays out of it
            // instead of reading what it holds as absent (audit 4.2.5 A03).
            assert_eq!(boundaries.unseen.is_empty(), shape.refused == 0, "{case}");
            assert!(boundaries.unbounded.is_none(), "{case}");
        }
    }
}
