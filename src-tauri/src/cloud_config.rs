// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// AeroCloud Configuration Module
// Persistent cloud sync configuration storage
#![allow(dead_code)]

use crate::cloud_filter_policy::{
    exclusion_verdict, heal_entry_action, keep_volume_guid, retain_after_api, DirIdentity,
    ExclusionVerdict, HealAction,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

/// Serializes concurrent writes to the cloud config file
static CONFIG_WRITE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// Refusal of a write while another AeroFTP process (the app, the CLI) is
/// saving the same AeroCloud settings file. Names no path.
pub const AEROCLOUD_SETTINGS_BUSY: &str =
    "Another AeroFTP process is saving the AeroCloud settings; nothing was saved, try again";

/// Refusal of a writer that takes the lock of an AeroCloud settings file
/// while this thread holds one already: see [`SettingsFileLock`].
pub(crate) const SETTINGS_LOCK_ORDER: &str =
    "An AeroCloud settings file was locked while another was held; nothing was saved";

thread_local! {
    /// Whether this thread holds a [`SettingsFileLock`].
    static HOLDS_A_SETTINGS_FILE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The lock every read-modify-write and every whole-file save of an AeroCloud
/// settings file (`cloud_config.json`, `cloud_pairs.json`) takes next to the
/// process lock: the GUI and the CLI are separate processes, and the process
/// lock orders neither against the other. It is the
/// [`ProfileListLock`](crate::user_partitions::ProfileListLock) of the file
/// itself (`cloud_config.write-lock`), with its wait, its refusal and its
/// filesystems without file locks, where the write goes on as it did before
/// the lock existed.
///
/// One order, for every process: the profile-list lock first, then at most
/// one settings file lock, and nothing else while that is held. A settings
/// file lock is a leaf: its holder reads, merges and writes one file and
/// takes no other lock but the one of the answers on old versions, whose holder
/// takes none, so no two processes can wait on each other. A second
/// settings file lock in the same thread is refused ([`SETTINGS_LOCK_ORDER`]);
/// a source check pins the rest (no profile-list lock, no other settings
/// write, no await inside a mutation).
///
/// Held only by synchronous code: the guard is not `Send`, so no spawned
/// future can hold it across an await. What releases it: the guard's drop at the
/// end of the write, the unwinding of a panic (the same drop), the drop of a
/// future cancelled while it held one, and on process death the system,
/// which closes the file and the lock with it.
pub(crate) struct SettingsFileLock {
    _held: crate::user_partitions::ProfileListLock,
    /// Not `Send`: the thread mark is cleared on the thread that set it.
    _this_thread: std::marker::PhantomData<*const ()>,
}

/// The two locks of one settings write. The file lock is released first,
/// so the next writer of this process finds it free when it gets the
/// process lock.
pub(crate) struct SettingsWriteLock<'a> {
    _file: SettingsFileLock,
    _process: std::sync::MutexGuard<'a, ()>,
}

impl SettingsFileLock {
    /// The process lock of the file, then its file lock: the order of every
    /// writer of both files. A thread that holds one already is refused
    /// before it waits on either.
    pub(crate) fn acquire_with<'a>(
        process: &'a Mutex<()>,
        path: &Path,
    ) -> Result<SettingsWriteLock<'a>, String> {
        refuse_a_second_settings_lock()?;
        let process = process
            .lock()
            .map_err(|_| "AeroCloud settings write lock poisoned".to_string())?;
        Ok(SettingsWriteLock {
            _file: Self::acquire(path)?,
            _process: process,
        })
    }

    fn acquire(path: &Path) -> Result<Self, String> {
        refuse_a_second_settings_lock()?;
        let held =
            crate::user_partitions::ProfileListLock::acquire_for_path(path).map_err(|e| {
                if e == crate::user_partitions::PROFILE_LIST_BUSY {
                    AEROCLOUD_SETTINGS_BUSY.to_string()
                } else {
                    // The lock's own words name the profile list; the cause after
                    // them is the system's, which names no path.
                    let cause = e.split_once(": ").map_or(e.as_str(), |(_, cause)| cause);
                    format!("Failed to lock the AeroCloud settings; nothing was saved: {cause}")
                }
            })?;
        HOLDS_A_SETTINGS_FILE.set(true);
        Ok(Self {
            _held: held,
            _this_thread: std::marker::PhantomData,
        })
    }
}

fn refuse_a_second_settings_lock() -> Result<(), String> {
    if HOLDS_A_SETTINGS_FILE.get() {
        return Err(SETTINGS_LOCK_ORDER.to_string());
    }
    Ok(())
}

impl Drop for SettingsFileLock {
    fn drop(&mut self) {
        HOLDS_A_SETTINGS_FILE.set(false);
    }
}

/// Cloud sync configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudConfig {
    /// Is cloud sync enabled (config valid and user opted-in)
    pub enabled: bool,
    /// Paused by user. Config is retained but background sync is stopped until resumed.
    #[serde(default)]
    pub paused: bool,
    /// Which pause that is: a new value every time the user pauses
    /// ([`CloudConfig::start_pause`]). Resume leaves it, so a Resume that fails
    /// puts the same pause back. None for one saved before pauses had an id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_id: Option<String>,
    /// Custom display name for this cloud connection
    #[serde(default)]
    pub cloud_name: String,
    /// Local folder to sync (e.g., ~/Documents/AeroCloud)
    pub local_folder: PathBuf,
    /// Remote folder on FTP server (e.g., /cloud/)
    pub remote_folder: String,
    /// Name of the saved server profile to use
    pub server_profile: String,
    /// Stable id of that profile. Names are not unique, so a config that
    /// carries the id is resolved by it; `None` for a config written before
    /// the id was stored, which keeps resolving by exact name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_profile_id: Option<String>,
    /// The account of this computer whose profile that is, as
    /// `cloud_account` records it: the config syncs only while it is the
    /// active one. None without accounts, and for a config saved before it was
    /// recorded, until its account is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Set where the app reads the config, never saved: `paused` is true
    /// because the config waits for its account, not because the user paused.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub waits_for_account: bool,
    /// The id of the saved profile this config selects, as the connect
    /// selects it: set where a config is read to sync (the background worker)
    /// and by the connect from the profile it used. The scheduler keys a
    /// pair by it ([`crate::cloud_scan_schedule::pair_key`]), so the same
    /// profile is one key whether a config names it by id or by name, and two
    /// profiles never share one. Never saved, and not part of a config's
    /// identity.
    #[serde(skip)]
    pub resolved_profile_id: Option<String>,
    /// Which setup of these folders this is: a new value every time the user
    /// sets AeroCloud up, or moves it to other folders or another profile
    /// ([`new_setup_id`]). A sync index of another setup is history, never
    /// authority for a deletion ([`crate::sync::bind_index_to_setup`]): what
    /// happened to the files while AeroCloud was off is not a change this
    /// setup was asked to propagate. None for a config saved before setups
    /// were recorded, which keeps the authority of the index it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_id: Option<String>,
    /// The folder pair a cycle runs this for
    /// ([`crate::cloud_pairs::CloudPathPair::id`]); None for the main
    /// configuration. Never saved.
    #[serde(skip)]
    pub pair_id: Option<String>,
    /// Sync interval in seconds (0 = disabled)
    pub sync_interval_secs: u64,
    /// Enable real-time sync on file changes
    pub sync_on_change: bool,
    /// Start sync automatically when app launches
    pub sync_on_startup: bool,
    /// Patterns to exclude from sync
    pub exclude_patterns: Vec<String>,
    /// Last successful sync timestamp
    pub last_sync: Option<DateTime<Utc>>,
    /// Conflict resolution strategy
    pub conflict_strategy: ConflictStrategy,
    /// Public URL base for sharing links (e.g., https://cloud.example.com/)
    /// If set, enables "Share Link" functionality
    #[serde(default)]
    pub public_url_base: Option<String>,
    /// Sync direction for this AeroCloud folder (Task 2).
    /// Default Bidirectional for back-compat with existing configs.
    #[serde(default)]
    pub sync_direction: crate::sync::CompareDirection,
    /// For send-only / receive-only: when true (default), do not propagate
    /// deletes toward the read side (additive backup semantics). When false
    /// the folder acts as a mirror and will delete on the target side, except
    /// a copy edited there since the last sync, which stays.
    #[serde(default = "default_preserve_remote_deletes")]
    pub preserve_remote_deletes: bool,
    /// One-way Update keeps newer destinations; deletion requires a proven Cloud
    /// transfer to this side and unchanged destination metadata. Old indices grant no proof.
    #[serde(default)]
    pub update_only: bool,
    /// Enable the AeroCompress overlay for this AeroCloud target.
    /// When combined with an AeroCrypt-bound profile, compression is applied
    /// before encryption. Without crypt, this is the transparent A2 overlay.
    #[serde(default)]
    pub compress_enabled: bool,
    /// zstd compression level for AeroCompress. Defaults to balanced level 3.
    #[serde(default = "default_compress_level")]
    pub compress_level: i32,
    /// Protocol type for the cloud connection (e.g., "ftp", "sftp", "googledrive", "s3")
    /// Default: "ftp" for backward compatibility with existing configs
    #[serde(default = "default_protocol_type")]
    pub protocol_type: String,
    /// Protocol-specific connection parameters stored as JSON
    /// FTP: {} (uses server_profile credentials from vault)
    /// S3: {"bucket": "...", "region": "...", "endpoint": "..."}
    /// OAuth2: {"client_id": "...", "client_secret": "...", "region": "..."}
    #[serde(default)]
    pub connection_params: serde_json::Value,
    /// Selective sync: remote folders excluded from sync.
    /// Paths are relative to remote_folder (e.g., ["backup/old", "media/raw"]).
    #[serde(default)]
    pub excluded_folders: Vec<String>,
    /// File versioning strategy for pre-overwrite/pre-delete archiving.
    #[serde(default)]
    pub versioning_strategy: crate::sync_versioning::VersioningStrategy,
    /// Real-time watcher debounce quiet period, in milliseconds. Filesystem
    /// events are batched until no new events arrive for this long before a
    /// watcher-triggered sync fires. Default 1500ms. Applied when the watcher
    /// (re)starts; clamped to [100, 60000] at use.
    #[serde(default = "default_watcher_debounce_ms")]
    pub watcher_debounce_ms: u64,
    /// Minimum seconds between two watcher-triggered syncs (cooldown). Prevents
    /// a feedback loop where a sync writes files the watcher then re-detects.
    /// Default 30s. 0 disables the cooldown. Read fresh each sync cycle.
    #[serde(default = "default_watcher_cooldown_secs")]
    pub watcher_cooldown_secs: u64,
}

fn default_protocol_type() -> String {
    "ftp".to_string()
}

fn default_preserve_remote_deletes() -> bool {
    true
}

pub fn default_compress_level() -> i32 {
    3
}

pub fn validate_compress_level(level: i32) -> Result<(), String> {
    if (1..=22).contains(&level) {
        Ok(())
    } else {
        Err(format!(
            "invalid compression level {level}: expected an integer in 1..=22"
        ))
    }
}

fn default_watcher_debounce_ms() -> u64 {
    1500
}

fn default_watcher_cooldown_secs() -> u64 {
    30
}

/// How to handle file conflicts
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ConflictStrategy {
    /// Always ask the user
    #[default]
    AskUser,
    /// Keep both files (rename with timestamp)
    KeepBoth,
    /// Prefer local version
    PreferLocal,
    /// Prefer remote version
    PreferRemote,
    /// Use newer file based on timestamp
    PreferNewer,
}

impl Default for CloudConfig {
    fn default() -> Self {
        // Default local folder: ~/Documents/AeroCloud
        let local_folder = dirs::document_dir()
            .unwrap_or_else(|| dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")))
            .join("AeroCloud");

        Self {
            enabled: false,
            paused: false,
            pause_id: None,
            cloud_name: String::new(),
            local_folder,
            remote_folder: "/cloud/".to_string(),
            server_profile: String::new(),
            server_profile_id: None,
            account: None,
            waits_for_account: false,
            resolved_profile_id: None,
            setup_id: None,
            pair_id: None,
            sync_interval_secs: 86400, // 24 hours (watcher handles real-time, this is safety net)
            sync_on_change: true,
            sync_on_startup: false,
            exclude_patterns: vec![
                "node_modules".to_string(),
                ".git".to_string(),
                ".DS_Store".to_string(),
                "Thumbs.db".to_string(),
                "__pycache__".to_string(),
                "*.pyc".to_string(),
                ".env".to_string(),
                "target".to_string(),
                "*.tmp".to_string(),
                "*.swp".to_string(),
                "~*".to_string(),
                ".aeroignore".to_string(),
                ".aeroversions".to_string(),
                crate::sync_exclude::VAULT_LOCK_EXCLUDE_PATTERN.to_string(),
            ],
            excluded_folders: Vec::new(),
            versioning_strategy: crate::sync_versioning::VersioningStrategy::default(),
            last_sync: None,
            conflict_strategy: ConflictStrategy::default(),
            public_url_base: None,
            protocol_type: default_protocol_type(),
            connection_params: serde_json::Value::Null,
            sync_direction: crate::sync::CompareDirection::Bidirectional,
            preserve_remote_deletes: default_preserve_remote_deletes(),
            update_only: false,
            compress_enabled: false,
            compress_level: default_compress_level(),
            watcher_debounce_ms: default_watcher_debounce_ms(),
            watcher_cooldown_secs: default_watcher_cooldown_secs(),
        }
    }
}

impl CloudConfig {
    /// The user pauses AeroCloud, again if it was paused already.
    pub fn start_pause(&mut self) {
        self.paused = true;
        self.pause_id = Some(uuid::Uuid::new_v4().to_string());
    }

    /// The pause AeroCloud is in, by its id: empty for one without. None when
    /// it is not paused.
    pub fn pause(&self) -> Option<String> {
        self.paused
            .then(|| self.pause_id.clone().unwrap_or_default())
    }
}

/// Current cloud sync status
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CloudSyncStatus {
    /// Not configured
    #[default]
    NotConfigured,
    /// Idle, waiting for next sync
    Idle {
        last_sync: Option<DateTime<Utc>>,
        next_sync: Option<DateTime<Utc>>,
    },
    /// Currently syncing
    Syncing {
        current_file: String,
        progress: f64,
        files_done: u32,
        files_total: u32,
    },
    /// Paused by user
    Paused,
    /// Has conflicts that need resolution
    HasConflicts { count: u32 },
    /// Error state
    Error { message: String },
}

/// Cloud sync statistics
#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CloudStats {
    pub files_synced: u64,
    pub bytes_uploaded: u64,
    pub bytes_downloaded: u64,
    pub last_sync_duration_secs: u64,
    pub total_local_files: u64,
    pub total_remote_files: u64,
}

/// Get the path to the cloud config file
pub(crate) fn get_config_path() -> PathBuf {
    crate::portable::aeroftp_data_root()
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")))
        .join("cloud_config.json")
}

/// Path of the sidecar listing the Windows Cloud Filter sync roots this
/// install registered (tracker #237 heal).
fn sync_roots_path() -> PathBuf {
    get_config_path().with_file_name("cloud_sync_roots.json")
}

/// One persisted sync-root candidate: the path plus the volume GUID path
/// (`\\?\Volume{...}\`) of the volume the root was registered on, when known.
/// The GUID is independent of the drive letter, so a letter reused by another
/// volume is detected as a different volume. Old sidecars hold plain path
/// strings: those read back with `volume_guid: None` (volume unknown).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncRootEntry {
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_guid: Option<String>,
}

/// Sidecar read compatibility: the new object form, or a legacy plain path.
#[derive(Deserialize)]
#[serde(untagged)]
enum SyncRootEntryCompat {
    Full(SyncRootEntry),
    Legacy(PathBuf),
}

impl From<SyncRootEntryCompat> for SyncRootEntry {
    fn from(compat: SyncRootEntryCompat) -> Self {
        match compat {
            SyncRootEntryCompat::Full(entry) => entry,
            SyncRootEntryCompat::Legacy(path) => SyncRootEntry {
                path,
                volume_guid: None,
            },
        }
    }
}

/// Strict read for the write path: only NotFound means an empty list; any
/// other read error or an unparseable file must not be clobbered.
fn read_sync_roots_strict(path: &Path) -> Result<Vec<SyncRootEntry>, String> {
    match fs::read_to_string(path) {
        Ok(content) => serde_json::from_str::<Vec<SyncRootEntryCompat>>(&content)
            .map(|entries| entries.into_iter().map(SyncRootEntry::from).collect())
            .map_err(|e| format!("parse {}: {}", path.display(), e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("read {}: {}", path.display(), e)),
    }
}

fn write_sync_roots_at(path: &Path, roots: &[SyncRootEntry]) -> Result<(), String> {
    let json = serde_json::to_string_pretty(roots).map_err(|e| e.to_string())?;
    crate::sync::atomic_write(path, json.as_bytes())
}

/// Merge the sidecar content after a heal: the roots that failed (retry
/// later) plus the roots the caller wants to keep (e.g. the live root),
/// deduplicated by the full entry (path + volume).
pub fn merge_sidecar_roots(failed: &[SyncRootEntry], keep: &[SyncRootEntry]) -> Vec<SyncRootEntry> {
    let mut out: Vec<SyncRootEntry> = Vec::new();
    for entry in failed.iter().chain(keep.iter()) {
        if !out.contains(entry) {
            out.push(entry.clone());
        }
    }
    out
}

/// Strict read of the sidecar (only NotFound is an empty list). The caller
/// must hold the Cloud Filter ops lock, so the read and the later rewrite
/// stay in one serialized boundary.
pub(crate) fn read_registered_sync_roots_locked() -> Result<Vec<SyncRootEntry>, String> {
    read_sync_roots_strict(&sync_roots_path())
}

/// Record a candidate root before it is registered with the Cloud Filter API,
/// together with the volume GUID of the volume it sits on when resolvable.
/// The caller must hold the Cloud Filter ops lock: load/merge/write runs in
/// the same serialized boundary as the API mutation, so a startup heal cannot
/// overwrite a just-persisted candidate. A re-registration of the same path
/// on a different volume is kept as a separate record; the previous record is
/// never overwritten. Only NotFound is an empty list; any other read error
/// aborts without writing.
pub(crate) fn note_registered_sync_root_locked(
    path: &Path,
    volume_guid: Option<String>,
) -> Result<(), String> {
    let sidecar = sync_roots_path();
    let mut roots = read_sync_roots_strict(&sidecar)?;
    let entry = SyncRootEntry {
        path: path.to_path_buf(),
        volume_guid,
    };
    if !roots.contains(&entry) {
        roots.push(entry);
        write_sync_roots_at(&sidecar, &roots)?;
    }
    Ok(())
}

/// Compute the sidecar entries for the explicit keep list (e.g. the live
/// root) after a heal pass. For each keep path `p`:
/// - `current_guid(p)`, the volume mounted right now, is authoritative;
/// - else the GUID resolved for `p` during the heal pass (`pass_guid`, which
///   also carries the excluded-spelling aliases recorded in the Excluded arm);
/// - else the recorded GUID, only when every record of that path agrees:
///   the persisted records with `e.path == p` union the `excluded_records`
///   with `ex == p`.
///
/// A known GUID is never overwritten with `None` by a failed lookup, and a
/// GUID from another volume's record of the same path is never copied over.
pub fn keep_entries_for(
    keep: &[PathBuf],
    persisted: &[SyncRootEntry],
    excluded_records: &[(PathBuf, Option<String>)],
    pass_guid: &[(PathBuf, String)],
    mut current_guid: impl FnMut(&Path) -> Option<String>,
) -> Vec<SyncRootEntry> {
    keep.iter()
        .map(|p| {
            let current = current_guid(p);
            let resolved_in_pass = pass_guid
                .iter()
                .find(|(path, _)| path == p)
                .map(|(_, g)| g.as_str());
            let mut recorded_for_path: Vec<Option<&str>> = persisted
                .iter()
                .filter(|e| &e.path == p)
                .map(|e| e.volume_guid.as_deref())
                .collect();
            recorded_for_path.extend(
                excluded_records
                    .iter()
                    .filter(|(ex, _)| ex == p)
                    .map(|(_, g)| g.as_deref()),
            );
            SyncRootEntry {
                path: p.clone(),
                volume_guid: keep_volume_guid(
                    current.as_deref(),
                    resolved_in_pass,
                    &recorded_for_path,
                ),
            }
        })
        .collect()
}

/// One heal pass over the persisted sync roots plus `extra`, with every OS
/// touch injected: `facts` (absence_facts), `volume` (volume_guid_of_dir),
/// `identity` (path_dir_identity), `unregister` (unregister_if_owned_inner)
/// and `save_roots` (save_registered_sync_roots_locked). The Windows
/// `heal_orphan_roots` wrapper calls this with the real Win32 functions; the
/// unit tests drive it end to end with scripted lookups, so the production
/// exclusion-to-sidecar rewrite is covered on every CI runner. The sidecar is
/// read strictly at the start, in the same serialized boundary as the rewrite
/// at the end (the caller holds the ops lock). Returns the failed paths; a
/// save error is propagated without overwriting the file.
#[allow(clippy::too_many_arguments)]
pub fn run_heal_pass_with(
    extra: &[PathBuf],
    keep: &[PathBuf],
    exclude: &[PathBuf],
    persisted: Vec<SyncRootEntry>,
    facts: &mut dyn FnMut(&Path) -> Option<(bool, bool)>,
    volume: &mut dyn FnMut(&Path) -> Option<String>,
    identity: &mut dyn FnMut(&Path) -> Option<DirIdentity>,
    unregister: &mut dyn FnMut(&Path) -> Result<bool, String>,
    save_roots: &mut dyn FnMut(&[SyncRootEntry]) -> Result<(), String>,
) -> Result<Vec<PathBuf>, String> {
    // Persisted entries carry the volume GUID recorded at registration;
    // `extra` candidates are not persisted (current config folder or the
    // synthetic default): a persisted entry with the same path wins.
    let mut all: Vec<(SyncRootEntry, bool)> = persisted.iter().map(|e| (e.clone(), true)).collect();
    for p in extra.iter() {
        if !persisted.iter().any(|e| &e.path == p) {
            all.push((
                SyncRootEntry {
                    path: p.clone(),
                    volume_guid: None,
                },
                false,
            ));
        }
    }
    let mut candidates: Vec<(SyncRootEntry, bool)> = Vec::new();
    // Candidates that may be the live root under a different path spelling,
    // on a reused drive letter, or on an unverifiable/absent volume: never
    // deregistered here, kept in the sidecar for a retry.
    let mut retry: Vec<SyncRootEntry> = Vec::new();
    // Dedup by the full entry: two records of the same path on different
    // volumes are separate candidates and must both survive the heal.
    let mut seen: Vec<SyncRootEntry> = Vec::new();
    // Volume GUID resolved in this pass per path, for entries that went to
    // the API path with a resolvable volume (used as keep fallback). The
    // Excluded arm also aliases the candidate's volume under each excluded
    // spelling, so a keep path with different casing still finds it.
    let mut pass_guid: Vec<(PathBuf, String)> = Vec::new();
    // (excluded spelling, candidate volume GUID) pairs learned in the
    // Excluded arm, used as keep fallback records for the excluded path.
    let mut excluded_records: Vec<(PathBuf, Option<String>)> = Vec::new();
    for (entry, is_persisted) in all {
        if seen.contains(&entry) {
            continue;
        }
        seen.push(entry.clone());
        let p = entry.path.clone();
        // NotFound confirmed (no reparse follow) -> absent; anything else
        // (exists or an uncertain metadata error) counts as exists, so the
        // candidate still reaches the Cloud Filter API by path.
        let (exists, parent_ok) = match facts(&p) {
            Some((_not_found, parent_ok)) => (false, parent_ok),
            None => (true, true),
        };
        let current = if exists {
            volume(&p)
        } else {
            match p.parent() {
                Some(par) => volume(par),
                None => None,
            }
        };
        match heal_entry_action(
            exists,
            parent_ok,
            entry.volume_guid.as_deref(),
            current.as_deref(),
            is_persisted,
        ) {
            HealAction::Drop => {
                tracing::info!(
                    "Heal candidate {:?} is absent on its recorded volume (or never persisted): dropped from the sidecar",
                    p
                );
                continue;
            }
            HealAction::Keep => {
                tracing::warn!(
                    "Heal candidate {:?} is on a reused or unverifiable volume: kept for retry, no cleanup on the mounted volume",
                    p
                );
                retry.push(entry);
                continue;
            }
            HealAction::Api => {
                if let Some(g) = &current {
                    pass_guid.push((p.clone(), g.clone()));
                }
            }
        }
        let candidate_id = identity(&p);
        let mut verdict = ExclusionVerdict::Distinct;
        let mut excluded_by: Vec<PathBuf> = Vec::new();
        for ex in exclude.iter() {
            match exclusion_verdict(ex == &p, candidate_id, identity(ex)) {
                ExclusionVerdict::Excluded => {
                    verdict = ExclusionVerdict::Excluded;
                    excluded_by.push(ex.clone());
                }
                ExclusionVerdict::Inconclusive => {
                    if verdict != ExclusionVerdict::Excluded {
                        verdict = ExclusionVerdict::Inconclusive;
                    }
                }
                ExclusionVerdict::Distinct => {}
            }
        }
        match verdict {
            ExclusionVerdict::Excluded => {
                // Carry what exclusion learned into the keep fallback first:
                // alias the candidate's volume under each excluded spelling,
                // before `entry` is possibly moved into `retry` below.
                for ex in &excluded_by {
                    excluded_records.push((ex.clone(), entry.volume_guid.clone()));
                    if let Some(g) = &current {
                        pass_guid.push((ex.clone(), g.clone()));
                    }
                }
                // A persisted entry with an unknown volume is retained here:
                // exclusion says nothing about the original volume.
                if retain_after_api(entry.volume_guid.as_deref(), is_persisted) {
                    tracing::info!(
                        "Heal candidate {:?} is excluded but has no recorded volume: kept for retry",
                        p
                    );
                    retry.push(entry);
                }
            }
            ExclusionVerdict::Inconclusive => {
                tracing::warn!(
                    "Heal candidate {:?} may be the live root under a different spelling: kept for retry",
                    p
                );
                retry.push(entry);
            }
            ExclusionVerdict::Distinct => candidates.push((entry, is_persisted)),
        }
    }

    let mut removed = 0usize;
    let mut failed: Vec<SyncRootEntry> = Vec::new();
    for (entry, is_persisted) in &candidates {
        match unregister(&entry.path) {
            Ok(true) => {
                removed += 1;
                // A persisted entry with an unknown volume is never dropped:
                // a removal on the volume mounted now says nothing about the
                // original volume.
                if retain_after_api(entry.volume_guid.as_deref(), *is_persisted) {
                    tracing::info!(
                        "Heal candidate {:?}: removed the owned root on the mounted volume, but no recorded volume: kept for retry",
                        entry.path
                    );
                    retry.push(entry.clone());
                }
            }
            Ok(false) => {
                // A persisted entry with an unknown volume is retained on an
                // API miss: a miss on the volume mounted now says nothing
                // about the original volume. Info level: this repeats at
                // every startup.
                if retain_after_api(entry.volume_guid.as_deref(), *is_persisted) {
                    tracing::info!(
                        "Heal candidate {:?} has no recorded volume and no owned root here: kept for retry",
                        entry.path
                    );
                    retry.push(entry.clone());
                }
            }
            Err(e) => {
                tracing::warn!("Failed to heal sync root {:?}: {}", entry.path, e);
                failed.push(entry.clone());
            }
        }
    }
    tracing::info!(
        "Cloud Filter heal: {} owned orphan root(s) removed",
        removed
    );
    // Failed and inconclusive candidates stay persisted for a retry, together
    // with the explicit keep list.
    // Keep paths (e.g. the live root) are re-tagged with the volume GUID
    // mounted right now; on resolution failure the GUID resolved in this
    // pass is used (including the excluded-spelling aliases), and only when
    // all records of the path agree on one GUID is that recorded GUID kept.
    // A known GUID is never overwritten with None, and a GUID from another
    // volume's record is never copied.
    let keep_entries: Vec<SyncRootEntry> =
        keep_entries_for(keep, &persisted, &excluded_records, &pass_guid, |p| {
            volume(p)
        });
    let sidecar = merge_sidecar_roots(&failed, &keep_entries);
    let sidecar = merge_sidecar_roots(&sidecar, &retry);
    // Propagate a writer error: Disable must not lose the only persisted copy
    // of a root whose deregistration failed when the retry was not saved.
    save_roots(&sidecar)?;
    Ok(failed.into_iter().map(|e| e.path).collect())
}

/// Overwrite the persisted roots atomically (heal results). The caller must
/// hold the Cloud Filter ops lock.
pub(crate) fn save_registered_sync_roots_locked(roots: &[SyncRootEntry]) -> Result<(), String> {
    write_sync_roots_at(&sync_roots_path(), roots)
}

/// Load cloud configuration from disk
pub fn load_cloud_config() -> CloudConfig {
    load_cloud_config_unlocked()
}

fn load_cloud_config_unlocked() -> CloudConfig {
    let config_path = get_config_path();

    if config_path.exists() {
        match fs::read_to_string(&config_path) {
            Ok(content) => match serde_json::from_str(&content) {
                Ok(config) => return config,
                Err(e) => {
                    tracing::warn!(
                        "Failed to parse cloud config: {}",
                        crate::util::describe_json_error(&e)
                    );
                }
            },
            Err(e) => {
                tracing::warn!("Failed to read cloud config: {}", e);
            }
        }
    }

    CloudConfig::default()
}

/// Strict load for the write path at an explicit location: a missing file
/// is the default, a file that exists but cannot be read or parsed is an
/// error, so a mutator never treats it as empty and overwrites what it
/// could not read. `exists()` is deliberately not used: it reports false on
/// metadata errors too, which would pick the default and lose the file.
fn load_cloud_config_strict_at(path: &Path) -> Result<CloudConfig, String> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(CloudConfig::default());
        }
        Err(e) => {
            return Err(format!(
                "Failed to read cloud config '{}': {}",
                path.display(),
                e
            ));
        }
    };
    serde_json::from_str(&content).map_err(|e| {
        format!(
            "Failed to parse cloud config '{}': {}",
            path.display(),
            crate::util::describe_json_error(&e)
        )
    })
}

/// Strict load at the real config path: callers that read before they save
/// (the CLI commands, which save through [`save_settings_edit`]) use this so
/// an unreadable file is an error instead of an empty config.
pub fn load_cloud_config_strict() -> Result<CloudConfig, String> {
    load_cloud_config_strict_at(&get_config_path())
}

/// Load → mutate → save under one write lock, at an explicit path.
///
/// Use this for every read-modify-write of `cloud_config.json`. Taking the lock
/// only around `save_cloud_config` still allows two concurrent mutators on the
/// blocking pool to both load the same snapshot and last-write-win (lost
/// update). The main-thread command path used to serialise this for free;
/// `spawn_blocking` does not.
pub fn with_cloud_config_mut_at<F, T>(path: &Path, f: F) -> Result<T, String>
where
    F: FnOnce(&mut CloudConfig) -> Result<T, String>,
{
    let _lock = SettingsFileLock::acquire_with(&CONFIG_WRITE_LOCK, path)?;
    let mut config = load_cloud_config_strict_at(path)?;
    let before = serde_json::to_value(&config).ok();
    let out = f(&mut config)?;
    // A mutation that changed nothing writes nothing: the file keeps its
    // bytes, and a save that would fail cannot fail a no-op.
    if before.is_none() || serde_json::to_value(&config).ok() != before {
        save_cloud_config_unlocked_at(&config, path)?;
    }
    Ok(out)
}

/// The configuration a settings save writes over `stored`, the file as it is
/// now, from `draft`, the settings the user edited after reading them as
/// `read_as`. What the file gained since that read and the user did not
/// edit stays as stored: the remote folder a sync placed under the login
/// folder, the time of the last sync, the pause. The placed folder and the
/// last sync belong to the target they were written for: a draft that moves
/// to another target (profile, account, local folder, protocol or connection
/// parameters) inherits neither. When the setup itself moved
/// (AeroCloud enabled or disabled, another profile, local folder, protocol
/// or connection parameters, or a setup started again on the same ones), the
/// draft belongs to a configuration that was replaced, and the save is refused.
pub fn settings_save(
    stored: &CloudConfig,
    read_as: &CloudConfig,
    mut draft: CloudConfig,
) -> Result<CloudConfig, String> {
    let setup = |config: &CloudConfig| {
        (
            config.enabled,
            config.server_profile_id.clone(),
            config.server_profile.clone(),
            config.local_folder.clone(),
            config.protocol_type.clone(),
            config.connection_params.clone(),
        )
    };
    if setup(stored) != setup(read_as) || stored.setup_id != read_as.setup_id {
        return Err(
            "The AeroCloud configuration changed since these settings were opened: open them \
             again to edit it as it is now"
                .to_string(),
        );
    }
    let target = |config: &CloudConfig| {
        let (_, profile_id, profile, local, protocol, params) = setup(config);
        let account = config.account.clone();
        (profile_id, profile, local, protocol, params, account)
    };
    if target(&draft) == target(read_as) {
        if draft.remote_folder == read_as.remote_folder {
            draft.remote_folder = stored.remote_folder.clone();
        }
        draft.last_sync = stored.last_sync;
    } else {
        draft.last_sync = None;
    }
    draft.paused = stored.paused;
    draft.pause_id = stored.pause_id.clone();
    draft.waits_for_account = false;
    // The account recorded since the read stays; one the edit chose, with
    // the profile, replaces it.
    if draft.account == read_as.account && same_profile(read_as, &draft) {
        draft.account = stored.account.clone();
    }
    draft.setup_id = if draft.enabled && !stored.enabled {
        // Turned on again: what happened meanwhile is not this setup's.
        Some(new_setup_id())
    } else {
        setup_id_after_edit(stored, &draft)
    };
    Ok(draft)
}

/// A value no earlier setup had, for [`CloudConfig::setup_id`].
pub fn new_setup_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// The connection parameters that say where a config connects. An unknown one
/// counts: taking a move for the same setup could delete, the reverse copies.
fn destination_params(
    config: &CloudConfig,
) -> std::collections::BTreeMap<&str, &serde_json::Value> {
    let how_not_where = |key: &str| {
        let key = key.to_ascii_lowercase();
        crate::cloud_provider_factory::is_secret_option(&key)
            || ["tls", "ssl", "cert", "timeout"]
                .iter()
                .any(|word| key.contains(word))
    };
    config
        .connection_params
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, _)| !how_not_where(key))
        .map(|(key, value)| (key.as_str(), value))
        .collect()
}

/// Whether two configs name the same profile: by id where both carry one,
/// else by name.
pub(crate) fn same_profile(one: &CloudConfig, other: &CloudConfig) -> bool {
    match (&one.server_profile_id, &other.server_profile_id) {
        (Some(one), Some(other)) => one == other,
        _ => one.server_profile == other.server_profile,
    }
}

/// The [`CloudConfig::setup_id`] of `edited`, saved over `stored`: the same
/// setup while it syncs the same folders with the same profile, a new one
/// when the edit moved it. Folders it returns to later may hold an index from
/// the first time, which knows nothing of what happened since. A profile
/// renamed, or whose id is recorded for the first time, is the same profile,
/// and what does not change the destination (a password, TLS, a timeout) is
/// the same setup: a new one brings back the files deleted since the last
/// cycle, so a harmless edit must not make it. Another account is another
/// setup, whatever the profile is called: the index of the first account's
/// server decides no deletion on the second's. An entry that only gets its
/// own account recorded is not edited, and does not come here
/// (`cloud_account::record_known_accounts`).
pub(crate) fn setup_id_after_edit(stored: &CloudConfig, edited: &CloudConfig) -> Option<String> {
    let same_profile = same_profile(stored, edited) && stored.account == edited.account;
    // The protocol of a config that names a profile is a copy of the
    // profile's, corrected when the vault opens: not a move.
    let same_protocol =
        !edited.server_profile.is_empty() || stored.protocol_type == edited.protocol_type;
    let same_setup = same_profile
        && same_protocol
        && stored.local_folder == edited.local_folder
        && stored.remote_folder == edited.remote_folder
        && destination_params(stored) == destination_params(edited);
    if same_setup {
        stored.setup_id.clone()
    } else {
        Some(new_setup_id())
    }
}

/// Saves `config`, the settings edited from `read_as` (the configuration
/// read before the edit), and returns the configuration saved: the file is
/// read, merged by [`settings_save`] and written under its locks, so what
/// another writer (the app, the CLI, a placement) saved meanwhile is never
/// lost. The settings view and the CLI save through it. An edit that starts a
/// new setup makes each pair a new one first
/// ([`crate::cloud_pairs::start_new_setups_at`]); if it cannot, nothing is
/// saved, and if the config then cannot be saved the pairs get theirs back.
pub fn save_settings_edit(
    config: CloudConfig,
    read_as: &CloudConfig,
) -> Result<CloudConfig, String> {
    save_settings_edit_at(
        &get_config_path(),
        &crate::cloud_pairs::get_pairs_path(),
        config,
        read_as,
    )
}

fn save_settings_edit_at(
    path: &Path,
    pairs_path: &Path,
    config: CloudConfig,
    read_as: &CloudConfig,
) -> Result<CloudConfig, String> {
    let mut renewed = None;
    loop {
        let saved = with_cloud_config_mut_at(path, |stored| {
            let saved = settings_save(stored, read_as, config.clone())?;
            // A folder kept as saved (another setting edited) follows the saved rule.
            refuse_an_unusable_remote_folder(
                &saved.remote_folder,
                Some(stored.remote_folder.as_str()),
            )?;
            if saved.setup_id != stored.setup_id && renewed.is_none() {
                return Ok(None);
            }
            *stored = saved.clone();
            Ok(Some(saved))
        });
        // The pairs are written outside the lock of the config, which admits
        // no second one.
        match saved {
            Ok(Some(saved)) => {
                if let Some(changes) = &renewed {
                    crate::cloud_pairs::commit_setups(changes);
                }
                return Ok(saved);
            }
            Ok(None) => renewed = Some(crate::cloud_pairs::start_new_setups_at(pairs_path)?),
            Err(e) => {
                if let Some(renewed) = &renewed {
                    crate::cloud_pairs::restore_setups_at(pairs_path, renewed);
                }
                return Err(e);
            }
        }
    }
}

pub fn with_cloud_config_mut<F, T>(f: F) -> Result<T, String>
where
    F: FnOnce(&mut CloudConfig) -> Result<T, String>,
{
    with_cloud_config_mut_at(&get_config_path(), f)
}

/// Save cloud configuration to disk (serialized via write lock, atomic temp+rename).
/// For tests only: a whole-file save of a configuration read earlier would
/// put back what another writer saved since, so every other save merges
/// ([`with_cloud_config_mut`], [`save_settings_edit`]) or resets
/// ([`save_cloud_config_unchecked`]).
#[cfg(test)]
pub(crate) fn save_cloud_config(config: &CloudConfig) -> Result<(), String> {
    let _lock = SettingsFileLock::acquire_with(&CONFIG_WRITE_LOCK, &get_config_path())?;
    save_cloud_config_unlocked(config)
}

/// Save that may overwrite even an unreadable file. ONLY for explicit resets
/// where starting from defaults is the user's intent: the setup wizard
/// (`setup_aerocloud`) and `disable_aerocloud`. Every other save goes through
/// [`save_cloud_config`], which refuses to destroy a file it cannot read.
pub fn save_cloud_config_unchecked(config: &CloudConfig) -> Result<(), String> {
    let path = get_config_path();
    let _lock = SettingsFileLock::acquire_with(&CONFIG_WRITE_LOCK, &path)?;
    save_cloud_config_unlocked_at_force(config, &path)
}

#[cfg(test)]
fn save_cloud_config_unlocked(config: &CloudConfig) -> Result<(), String> {
    save_cloud_config_unlocked_at(config, &get_config_path())
}

fn save_cloud_config_unlocked_at(config: &CloudConfig, config_path: &Path) -> Result<(), String> {
    // A full-file save built on a default config must never destroy a file
    // that exists but cannot be read or parsed (same rule as the strict
    // loaders: NotFound is the only "absent" that may be overwritten).
    match fs::read_to_string(config_path) {
        Ok(content) => {
            if serde_json::from_str::<CloudConfig>(&content).is_err() {
                return Err(format!(
                    "Refusing to overwrite unreadable cloud config '{}'",
                    config_path.display()
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "Cannot read existing cloud config '{}': {}",
                config_path.display(),
                e
            ));
        }
    }
    save_cloud_config_unlocked_at_force(config, config_path)
}

fn save_cloud_config_unlocked_at_force(
    config: &CloudConfig,
    config_path: &Path,
) -> Result<(), String> {
    // Ensure parent directory exists
    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create config directory: {}", e))?;
    }

    let content = serde_json::to_string_pretty(config)
        .map_err(|e| format!("Failed to serialize config: {}", e))?;

    let before = fs::read(config_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<CloudConfig>(&bytes).ok());

    // Atomic write: temp file + rename to prevent corruption on crash
    let tmp_path = config_path.with_extension("tmp");
    fs::write(&tmp_path, content).map_err(|e| format!("Failed to write temp config: {}", e))?;
    // Before the new settings hold: if they are not saved, the user is asked again.
    if let Some(before) = before {
        crate::cloud_versions_cleanup::forget_changed(&[before], std::slice::from_ref(config))?;
    }
    fs::rename(&tmp_path, config_path)
        .map_err(|e| format!("Failed to rename temp config: {}", e))?;

    tracing::info!("Cloud config saved to {:?}", config_path);
    Ok(())
}

/// Ensure the local cloud folder exists
pub fn ensure_cloud_folder(config: &CloudConfig) -> Result<PathBuf, String> {
    let path = &config.local_folder;

    if !path.exists() {
        fs::create_dir_all(path).map_err(|e| format!("Failed to create cloud folder: {}", e))?;
        tracing::info!("Created cloud folder: {:?}", path);
    }

    Ok(path.clone())
}

/// Protocol types that require a saved server profile with credentials
const SERVER_PROTOCOLS: &[&str] = &["ftp", "ftps", "sftp", "webdav"];

/// Protocol types that require absolute remote paths
const ABSOLUTE_PATH_PROTOCOLS: &[&str] = &["ftp", "ftps", "sftp", "webdav"];

/// A remote folder the user wrote is used as written: joined to the login
/// folder, compared with the listing paths, the badges and the share link.
/// A `.`, `..` or empty step (a doubled slash) would name another folder
/// there, so every surface that saves one (the setup, the settings, the
/// pairs, the CLI) refuses it, as written, on every protocol: it is never
/// collapsed into the folder it might have meant
/// ([`crate::util::path_location`]). `saved` is the folder already saved in
/// that place: a save that keeps it unchanged (another setting edited) is
/// refused only for a `..` step or a NUL, so a folder saved before this rule
/// with a doubled slash or a `.` step keeps saving and syncing as before.
pub fn refuse_an_unusable_remote_folder(
    remote_folder: &str,
    saved: Option<&str>,
) -> Result<(), String> {
    if saved == Some(remote_folder) {
        return refuse_a_saved_remote_folder(remote_folder);
    }
    crate::util::path_location::refuse_an_unusable_location("remote folder", remote_folder)
}

/// A remote folder already saved, read again (a sync cycle, the picker): only
/// a `..` step or a NUL is refused, which change where it points; `.` and
/// empty steps are kept and sent to the server as saved.
pub fn refuse_a_saved_remote_folder(remote_folder: &str) -> Result<(), String> {
    crate::util::path_location::refuse_a_saved_location("remote folder", remote_folder)
}

/// Validate cloud configuration
pub fn validate_config(config: &CloudConfig) -> Result<(), String> {
    // Server-based protocols require a server_profile for credential lookup
    if SERVER_PROTOCOLS.contains(&config.protocol_type.as_str()) && config.server_profile.is_empty()
    {
        return Err("No server profile selected".to_string());
    }

    // OAuth2 providers need an OAuth app: the saved profile's (resolved from the
    // vault at connect time), or the one a config written by the old setup
    // wizard carries in connection_params.
    let oauth_providers = [
        "googledrive",
        "dropbox",
        "onedrive",
        "box",
        "pcloud",
        "zohoworkdrive",
    ];
    if oauth_providers.contains(&config.protocol_type.as_str()) && config.server_profile.is_empty()
    {
        let params = config.connection_params.as_object();
        if params.is_none()
            || params.is_some_and(|p| {
                p.get("client_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .is_empty()
            })
        {
            return Err(
                "OAuth2 provider requires a server profile or client_id in connection_params"
                    .to_string(),
            );
        }
    }

    if config.remote_folder.is_empty() {
        return Err("Remote folder cannot be empty".to_string());
    }

    // Only server protocols require absolute paths; cloud providers accept "/" or relative.
    // A `~/...` folder is accepted on the login-relative protocols (SFTP, SCP,
    // FTP, FTPS): it names a folder under the login folder and is placed to an
    // absolute path on the first connect. WebDAV and a bare relative stay refused.
    if ABSOLUTE_PATH_PROTOCOLS.contains(&config.protocol_type.as_str())
        && !config.remote_folder.starts_with('/')
        && !(crate::crypt_overlay_provider::is_login_relative_scope(&config.remote_folder)
            && crate::crypt_overlay_provider::login_relative_protocol(&config.protocol_type))
    {
        return Err("Remote folder must be an absolute path for server protocols".to_string());
    }
    refuse_an_unusable_remote_folder(&config.remote_folder, None)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sync-root sidecar round-trips and reads back empty on NotFound
    /// (tracker #237 heal persistence).
    #[test]
    fn sync_roots_sidecar_round_trips_and_defaults_to_empty() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("cloud_sync_roots.json");
        assert!(read_sync_roots_strict(&path).unwrap().is_empty());
        let a = SyncRootEntry {
            path: PathBuf::from("C:\\AeroCloud"),
            volume_guid: Some("\\\\?\\Volume{aaaaaaaa-0000-0000-0000-000000000000}\\".to_string()),
        };
        let b = SyncRootEntry {
            path: PathBuf::from("D:\\Other"),
            volume_guid: None,
        };
        write_sync_roots_at(&path, std::slice::from_ref(&a)).unwrap();
        write_sync_roots_at(&path, &[a.clone(), b.clone()]).unwrap();
        assert_eq!(read_sync_roots_strict(&path).unwrap(), vec![a, b]);
    }

    /// wLUR: the sidecar holds `E:\Cloud` with GUID G, the configured keep
    /// path is `E:\cloud` (different casing), the candidate was Excluded (the
    /// alias was recorded in `excluded_records`), and the current-volume
    /// lookup fails: the sidecar rewrite must keep G, not None.
    #[test]
    fn keep_entries_for_uses_the_excluded_spelling_alias() {
        let g = "\\\\?\\Volume{G}\\";
        let persisted = vec![SyncRootEntry {
            path: PathBuf::from("E:\\Cloud"),
            volume_guid: Some(g.to_string()),
        }];
        let keep = vec![PathBuf::from("E:\\cloud")];
        let excluded_records = vec![(PathBuf::from("E:\\cloud"), Some(g.to_string()))];
        let out = keep_entries_for(&keep, &persisted, &excluded_records, &[], |_| None);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].path, PathBuf::from("E:\\cloud"));
        assert_eq!(out[0].volume_guid.as_deref(), Some(g));
    }

    /// Two excluded records for the same keep path carry different GUIDs:
    /// the agreement rule yields None (each record keeps its own retry path),
    /// never a GUID copied from another volume's record.
    #[test]
    fn keep_entries_for_conflicting_guid_records_yield_none() {
        let keep = vec![PathBuf::from("E:\\cloud")];
        let excluded_records = vec![
            (
                PathBuf::from("E:\\cloud"),
                Some("\\\\?\\Volume{G1}\\".to_string()),
            ),
            (
                PathBuf::from("E:\\cloud"),
                Some("\\\\?\\Volume{G2}\\".to_string()),
            ),
        ];
        let out = keep_entries_for(&keep, &[], &excluded_records, &[], |_| None);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].volume_guid, None);
    }

    /// The pass-resolved alias is the other keep fallback: the Excluded arm
    /// pushed `(E:\cloud, G)` into `pass_guid`, the current-volume lookup
    /// fails, and no record exists: the rewrite must still keep G.
    #[test]
    fn keep_entries_for_uses_the_pass_guid_alias() {
        let g = "\\\\?\\Volume{G}\\";
        let keep = vec![PathBuf::from("E:\\cloud")];
        let pass_guid = vec![(PathBuf::from("E:\\cloud"), g.to_string())];
        let out = keep_entries_for(&keep, &[], &[], &pass_guid, |_| None);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].volume_guid.as_deref(), Some(g));
    }

    /// The volume mounted right now is authoritative for the live root: it
    /// wins over any recorded or pass-resolved GUID.
    #[test]
    fn keep_entries_for_current_volume_wins() {
        let keep = vec![PathBuf::from("E:\\cloud")];
        let excluded_records = vec![(
            PathBuf::from("E:\\cloud"),
            Some("\\\\?\\Volume{G}\\".to_string()),
        )];
        let out = keep_entries_for(&keep, &[], &excluded_records, &[], |_| {
            Some("\\\\?\\Volume{H}\\".to_string())
        });
        assert_eq!(out[0].volume_guid.as_deref(), Some("\\\\?\\Volume{H}\\"));
    }

    /// wLUR end to end (CodeRabbit 7442076530): persisted `E:\Cloud` with an
    /// unknown volume, keep and exclude spelled `E:\cloud`. The volume
    /// lookup returns A on the first call (candidate evaluation) and None
    /// on the keep lookup: the saved sidecar must hold `E:\cloud` with A,
    /// never None. Drives the production pass via `run_heal_pass_with`, no
    /// hand-built aliases.
    #[test]
    fn run_heal_pass_with_keeps_excluded_alias_volume_across_casing() {
        let vol_a = "\\\\?\\Volume{A}\\";
        let persisted = vec![SyncRootEntry {
            path: PathBuf::from("E:\\Cloud"),
            volume_guid: None,
        }];
        let keep = vec![PathBuf::from("E:\\cloud")];
        let exclude = vec![PathBuf::from("E:\\cloud")];
        let id: DirIdentity = (7, 42);
        let mut calls = 0usize;
        let mut volume = |_p: &Path| {
            calls += 1;
            if calls == 1 {
                Some(vol_a.to_string())
            } else {
                None
            }
        };
        let mut saved: Option<Vec<SyncRootEntry>> = None;
        let failed = run_heal_pass_with(
            &[],
            &keep,
            &exclude,
            persisted,
            &mut |_p: &Path| None, // the path exists
            &mut volume,
            &mut |_p: &Path| Some(id),  // same directory for both spellings
            &mut |_p: &Path| Ok(false), // API miss
            &mut |roots: &[SyncRootEntry]| {
                saved = Some(roots.to_vec());
                Ok(())
            },
        );
        assert!(failed.unwrap().is_empty());
        let saved = saved.unwrap();
        let keep_entry = saved
            .iter()
            .find(|e| e.path == Path::new("E:\\cloud"))
            .expect("keep entry in the sidecar");
        assert_eq!(keep_entry.volume_guid.as_deref(), Some(vol_a));
        assert!(!saved
            .iter()
            .any(|e| e.path == Path::new("E:\\cloud") && e.volume_guid.is_none()));
    }

    /// Second wLUR axis: with every volume lookup failing, the keep entry's
    /// GUID comes from the persisted records only when all of them agree on
    /// it (never copied from another volume's record).
    #[test]
    fn run_heal_pass_with_recorded_guid_when_all_records_agree() {
        let vol_a = "\\\\?\\Volume{A}\\";
        let persisted = vec![SyncRootEntry {
            path: PathBuf::from("E:\\Cloud"),
            volume_guid: Some(vol_a.to_string()),
        }];
        let keep = vec![PathBuf::from("E:\\Cloud")];
        let exclude = vec![PathBuf::from("E:\\Cloud")];
        let id: DirIdentity = (7, 42);
        let mut saved: Option<Vec<SyncRootEntry>> = None;
        let failed = run_heal_pass_with(
            &[],
            &keep,
            &exclude,
            persisted,
            &mut |_p: &Path| None,
            &mut |_p: &Path| None, // the volume never resolves
            &mut |_p: &Path| Some(id),
            &mut |_p: &Path| Ok(false),
            &mut |roots: &[SyncRootEntry]| {
                saved = Some(roots.to_vec());
                Ok(())
            },
        );
        assert!(failed.unwrap().is_empty());
        let saved = saved.unwrap();
        let keep_entry = saved
            .iter()
            .find(|e| e.path == Path::new("E:\\Cloud"))
            .expect("keep entry in the sidecar");
        assert_eq!(keep_entry.volume_guid.as_deref(), Some(vol_a));
    }

    /// Conflicting persisted records for the same path: the keep entry is
    /// saved with None (nothing is copied from another volume's record) and
    /// both records survive in the sidecar as retries.
    #[test]
    fn run_heal_pass_with_conflicting_records_keep_none_and_both_retries() {
        let vol_a = "\\\\?\\Volume{A}\\";
        let vol_b = "\\\\?\\Volume{B}\\";
        let persisted = vec![
            SyncRootEntry {
                path: PathBuf::from("E:\\Cloud"),
                volume_guid: Some(vol_a.to_string()),
            },
            SyncRootEntry {
                path: PathBuf::from("E:\\Cloud"),
                volume_guid: Some(vol_b.to_string()),
            },
        ];
        let keep = vec![PathBuf::from("E:\\Cloud")];
        let exclude = vec![PathBuf::from("E:\\Cloud")];
        let id: DirIdentity = (7, 42);
        let mut saved: Option<Vec<SyncRootEntry>> = None;
        let failed = run_heal_pass_with(
            &[],
            &keep,
            &exclude,
            persisted,
            &mut |_p: &Path| None,
            &mut |_p: &Path| None, // the volume never resolves
            &mut |_p: &Path| Some(id),
            &mut |_p: &Path| Ok(false),
            &mut |roots: &[SyncRootEntry]| {
                saved = Some(roots.to_vec());
                Ok(())
            },
        );
        assert!(failed.unwrap().is_empty());
        let saved = saved.unwrap();
        let keep_entry = saved
            .iter()
            .find(|e| e.path == Path::new("E:\\Cloud") && e.volume_guid.is_none())
            .expect("keep entry with None in the sidecar");
        assert_eq!(keep_entry.volume_guid, None);
        assert!(saved
            .iter()
            .any(|e| e.path == Path::new("E:\\Cloud") && e.volume_guid.as_deref() == Some(vol_a)));
        assert!(saved
            .iter()
            .any(|e| e.path == Path::new("E:\\Cloud") && e.volume_guid.as_deref() == Some(vol_b)));
    }

    /// A legacy sidecar holding plain path strings reads back with an unknown
    /// volume, so those entries are never dropped on absence alone.
    #[test]
    fn sync_roots_sidecar_reads_legacy_plain_paths_as_unknown_volume() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("cloud_sync_roots.json");
        std::fs::write(&path, r#"["C:\\AeroCloud","D:\\Other"]"#).unwrap();
        assert_eq!(
            read_sync_roots_strict(&path).unwrap(),
            vec![
                SyncRootEntry {
                    path: PathBuf::from("C:\\AeroCloud"),
                    volume_guid: None,
                },
                SyncRootEntry {
                    path: PathBuf::from("D:\\Other"),
                    volume_guid: None,
                },
            ]
        );
    }

    /// After a heal the sidecar keeps the failed roots (retry) and the live
    /// root, deduplicated; a root whose verify/read failed is never dropped.
    #[test]
    fn merge_sidecar_keeps_failed_and_active_roots() {
        let failed = vec![SyncRootEntry {
            path: PathBuf::from("C:\\Failed"),
            volume_guid: None,
        }];
        let keep = vec![
            SyncRootEntry {
                path: PathBuf::from("C:\\Live"),
                volume_guid: None,
            },
            SyncRootEntry {
                path: PathBuf::from("C:\\Failed"),
                volume_guid: None,
            },
        ];
        assert_eq!(
            merge_sidecar_roots(&failed, &keep),
            vec![
                SyncRootEntry {
                    path: PathBuf::from("C:\\Failed"),
                    volume_guid: None,
                },
                SyncRootEntry {
                    path: PathBuf::from("C:\\Live"),
                    volume_guid: None,
                },
            ]
        );
        assert!(merge_sidecar_roots(&[], &[]).is_empty());
    }

    /// Two records of the same path on different volumes (a re-registration on
    /// another volume must not overwrite the previous record) plus the live
    /// root carrying its own current GUID all survive a heal merge.
    #[test]
    fn merge_sidecar_keeps_same_path_records_on_different_volumes() {
        let vol_a = "\\\\?\\Volume{aaaaaaaa-0000-0000-0000-000000000000}\\";
        let vol_b = "\\\\?\\Volume{bbbbbbbb-0000-0000-0000-000000000000}\\";
        let vol_c = "\\\\?\\Volume{cccccccc-0000-0000-0000-000000000000}\\";
        let on_a = SyncRootEntry {
            path: PathBuf::from("E:\\Cloud"),
            volume_guid: Some(vol_a.to_string()),
        };
        let on_b = SyncRootEntry {
            path: PathBuf::from("E:\\Cloud"),
            volume_guid: Some(vol_b.to_string()),
        };
        let live = SyncRootEntry {
            path: PathBuf::from("C:\\Live"),
            volume_guid: Some(vol_c.to_string()),
        };
        let out = merge_sidecar_roots(&[on_a.clone(), on_b.clone()], std::slice::from_ref(&live));
        assert_eq!(out, vec![on_a, on_b, live]);
    }

    /// A `cloud_config.json` that exists but does not parse is an error on
    /// the write path: the mutator reports it and the file bytes stay
    /// untouched, never overwritten by an empty config.
    /// A mutation that changes nothing writes nothing: the file keeps its
    /// exact bytes (a save would rewrite them in its own layout). A change
    /// is still saved.
    #[test]
    fn a_mutation_that_changes_nothing_leaves_the_config_file_alone() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("cloud_config.json");
        let compact = serde_json::to_string(&CloudConfig::default()).unwrap();
        std::fs::write(&path, &compact).unwrap();
        with_cloud_config_mut_at(&path, |_| Ok(())).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), compact);
        with_cloud_config_mut_at(&path, |config| {
            config.remote_folder = "/placed".to_string();
            Ok(())
        })
        .unwrap();
        assert_eq!(
            load_cloud_config_strict_at(&path).unwrap().remote_folder,
            "/placed"
        );
    }

    #[test]
    fn an_unparseable_config_is_never_overwritten() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("cloud_config.json");
        let bytes = b"{ not json".as_slice();
        std::fs::write(&path, bytes).unwrap();
        let err = with_cloud_config_mut_at(&path, |_| Ok(())).unwrap_err();
        assert!(err.contains("parse"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    /// A full-file save must refuse to overwrite a config that exists but
    /// does not parse: the GUI/settings save path would otherwise turn an
    /// unreadable file into defaults.
    /// The reset path really overwrites a config the guarded save refuses:
    /// the setup wizard and `disable_aerocloud` must still work when the
    /// A parse error names the kind and position, never the value: a
    /// credential in a mistyped field must not reach the log or the webview.
    #[test]
    fn a_parse_error_does_not_quote_the_config_values() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("cloud_config.json");
        std::fs::write(&path, r#"{"enabled": "SENTINEL-SECRET"}"#).unwrap();
        let err = load_cloud_config_strict_at(&path).unwrap_err();
        assert!(err.contains("parse"), "{err}");
        assert!(!err.contains("SENTINEL-SECRET"), "{err}");
    }

    /// file is corrupt, since resetting it is how the user recovers.
    #[test]
    fn the_reset_save_overwrites_an_unparseable_config() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("cloud_config.json");
        std::fs::write(&path, b"{ not json").unwrap();
        assert!(save_cloud_config_unlocked_at(&CloudConfig::default(), &path).is_err());
        save_cloud_config_unlocked_at_force(&CloudConfig::default(), &path).unwrap();
        assert!(load_cloud_config_strict_at(&path).is_ok());
    }

    /// Only the two explicit resets may bypass the guard: every caller of
    /// `save_cloud_config_unchecked` in the crate sits inside
    /// `save_new_setup` or `end_setup`, the setup and Disable. A new caller elsewhere
    /// would silently reopen the overwrite-an-unreadable-file path.
    #[test]
    fn only_the_explicit_resets_call_the_unchecked_save() {
        fn rust_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    rust_files(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push(path);
                }
            }
        }
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rust_files(&src, &mut files);
        let mut callers = std::collections::BTreeSet::new();
        for file in files {
            if file.file_name().is_some_and(|n| n == "cloud_config.rs") {
                continue;
            }
            let code = std::fs::read_to_string(&file).unwrap();
            for (at, _) in code.match_indices("save_cloud_config_unchecked(") {
                let before = &code[..at];
                let fn_at = before.rfind("fn ").expect("call outside any fn");
                let name: String = before[fn_at + 3..]
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                callers.insert(name);
            }
        }
        let expected: std::collections::BTreeSet<String> = ["end_setup", "save_new_setup"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(callers, expected);
    }

    #[test]
    fn a_save_refuses_to_overwrite_an_unparseable_config() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("cloud_config.json");
        let bytes = b"{ not json".as_slice();
        std::fs::write(&path, bytes).unwrap();
        let err = save_cloud_config_unlocked_at(&CloudConfig::default(), &path).unwrap_err();
        assert!(err.contains("Refusing to overwrite"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        // A parseable existing config may still be overwritten.
        let good = serde_json::to_vec(&CloudConfig::default()).unwrap();
        std::fs::write(&path, &good).unwrap();
        save_cloud_config_unlocked_at(&CloudConfig::default(), &path).unwrap();
        assert_ne!(std::fs::read(&path).unwrap(), bytes);
    }

    /// Same guard on a metadata error: an unreadable FILE (permissions
    /// removed from the file itself, directory still writable) makes the
    /// save fail instead of overwriting it through tmp+rename.
    #[cfg(unix)]
    #[test]
    fn a_save_refuses_when_the_config_file_is_unreadable() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: libc::geteuid() has no arguments or preconditions; as root chmod cannot block the write, so the test skips itself here.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("running as root: chmod cannot block the write, skipping");
            return;
        }
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("cloud_config.json");
        // A file that parses: only the read can make the save refuse it.
        let bytes = serde_json::to_vec(&CloudConfig {
            enabled: true,
            ..Default::default()
        })
        .unwrap();
        let bytes = bytes.as_slice();
        assert!(serde_json::from_slice::<CloudConfig>(bytes).is_ok());
        std::fs::write(&path, bytes).unwrap();
        struct PermGuard(std::path::PathBuf);
        impl Drop for PermGuard {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o644));
            }
        }
        let _guard = PermGuard(path.clone());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let err = save_cloud_config_unlocked_at(&CloudConfig::default(), &path).unwrap_err();
        assert!(
            err.contains("Cannot read"),
            "not refused for the read: {err}"
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    /// An absent `cloud_config.json` still takes the default-plus-save path.
    #[test]
    fn an_absent_config_still_saves() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("cloud_config.json");
        with_cloud_config_mut_at(&path, |config| {
            config.enabled = true;
            Ok(())
        })
        .unwrap();
        let saved: CloudConfig =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(saved.enabled);
    }

    /// A metadata error on the config (unreadable parent directory) is an
    /// error, not a missing file: the closure never runs and nothing is
    /// written back.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_config_dir_is_an_error_not_a_default() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: libc::geteuid() has no arguments or preconditions; as root chmod cannot block the read, so the test skips itself here.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("running as root: chmod cannot block the read, skipping");
            return;
        }
        let data = tempfile::tempdir().unwrap();
        let dir = data.path().join("cfg");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("cloud_config.json");
        // A file that parses: only the read can make the save refuse it.
        let bytes = serde_json::to_vec(&CloudConfig {
            enabled: true,
            ..Default::default()
        })
        .unwrap();
        let bytes = bytes.as_slice();
        assert!(serde_json::from_slice::<CloudConfig>(bytes).is_ok());
        std::fs::write(&path, bytes).unwrap();
        struct PermGuard(std::path::PathBuf);
        impl Drop for PermGuard {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let _guard = PermGuard(dir.clone());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let mut ran = false;
        let err = with_cloud_config_mut_at(&path, |_| {
            ran = true;
            Ok(())
        })
        .unwrap_err();
        assert!(!ran, "closure must not run on an unreadable config: {err}");
        // The lock beside the file is the first to meet the closed folder:
        // the refusal says so, with the system's cause.
        assert!(
            err.contains("Permission denied"),
            "not refused for the folder: {err}"
        );
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn test_default_config() {
        let config = CloudConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.sync_interval_secs, 86400);
        assert!(config.sync_on_change);
        assert!(!config.exclude_patterns.is_empty());
    }

    #[test]
    fn test_conflict_strategy_default() {
        let strategy = ConflictStrategy::default();
        assert_eq!(strategy, ConflictStrategy::AskUser);
    }

    #[test]
    fn test_validate_config() {
        let mut config = CloudConfig::default();

        // Should fail - no server profile (FTP default)
        assert!(validate_config(&config).is_err());

        config.server_profile = "MyServer".to_string();

        // Should pass now
        assert!(validate_config(&config).is_ok());

        // Should fail - empty remote folder
        config.remote_folder = String::new();
        assert!(validate_config(&config).is_err());

        // Should fail - relative path for FTP
        config.remote_folder = "cloud/".to_string();
        assert!(validate_config(&config).is_err());
    }

    /// A `..` under the login folder is refused where a folder is saved, in
    /// every spelling, and kept as written in the message; an absolute
    /// folder, or one on a protocol that does not open under the login
    /// folder, is not this rule's.
    #[test]
    fn a_folder_that_is_not_plain_is_refused_on_every_protocol() {
        for protocol in ["sftp", "scp", "ftp", "ftps", "webdav", "s3", "googledrive"] {
            for folder in [
                "~/..",
                "~/docs/../shared",
                "docs/../x",
                "~/a\\..\\b",
                "/srv/../etc",
                "/docs/./a",
                "~//docs",
                "/docs//a",
            ] {
                let config = CloudConfig {
                    server_profile: "nas".to_string(),
                    protocol_type: protocol.to_string(),
                    remote_folder: folder.to_string(),
                    connection_params: serde_json::json!({"bucket": "b", "client_id": "c"}),
                    ..CloudConfig::default()
                };
                assert!(validate_config(&config).is_err(), "{protocol} {folder}");
                let err = refuse_an_unusable_remote_folder(folder, None).unwrap_err();
                assert!(!err.contains(folder), "the refusal names the folder: {err}");
            }
            for folder in ["~/docs", "~/docs..x", "~/..docs", "/srv/data/", "/", "~"] {
                assert!(
                    refuse_an_unusable_remote_folder(folder, None).is_ok(),
                    "{protocol} {folder}"
                );
            }
        }
    }

    #[test]
    fn test_validate_config_cloud_providers() {
        // S3 does not require server_profile or absolute path
        let config = CloudConfig {
            protocol_type: "s3".to_string(),
            remote_folder: "my-prefix/".to_string(),
            connection_params: serde_json::json!({"bucket": "my-bucket", "region": "us-east-1"}),
            ..Default::default()
        };
        assert!(validate_config(&config).is_ok());

        // OAuth2 requires client_id
        let config_oauth_empty = CloudConfig {
            protocol_type: "googledrive".to_string(),
            remote_folder: "my-prefix/".to_string(),
            connection_params: serde_json::json!({}),
            ..Default::default()
        };
        assert!(validate_config(&config_oauth_empty).is_err());

        let config_oauth_valid = CloudConfig {
            protocol_type: "googledrive".to_string(),
            remote_folder: "my-prefix/".to_string(),
            connection_params: serde_json::json!({"client_id": "abc123", "client_secret": "secret"}),
            ..Default::default()
        };
        assert!(validate_config(&config_oauth_valid).is_ok());

        // A saved OAuth profile carries its app: no params needed.
        let config_oauth_profile = CloudConfig {
            protocol_type: "zohoworkdrive".to_string(),
            server_profile: "MyZoho".to_string(),
            remote_folder: "/cloud/".to_string(),
            connection_params: serde_json::Value::Null,
            ..Default::default()
        };
        assert!(
            validate_config(&config_oauth_profile).is_ok(),
            "an OAuth profile must be accepted without inline client credentials"
        );
    }

    #[test]
    fn test_default_protocol_type_backward_compat() {
        // Simulate loading an old config without protocol_type
        let json = r#"{"enabled":true,"local_folder":"/tmp","remote_folder":"/cloud/","server_profile":"MyFTP","sync_interval_secs":3600,"sync_on_change":true,"sync_on_startup":false,"exclude_patterns":[],"conflict_strategy":"ask_user"}"#;
        let config: CloudConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.protocol_type, "ftp");
        assert!(config.connection_params.is_null());
    }

    #[test]
    fn test_watcher_knobs_default() {
        let config = CloudConfig::default();
        assert_eq!(config.watcher_debounce_ms, 1500);
        assert_eq!(config.watcher_cooldown_secs, 30);
    }

    #[test]
    fn test_compress_fields_default_and_backward_compat() {
        let config = CloudConfig::default();
        assert!(!config.compress_enabled);
        assert_eq!(config.compress_level, 3);

        let json = r#"{"enabled":true,"local_folder":"/tmp","remote_folder":"/cloud/","server_profile":"MyFTP","sync_interval_secs":3600,"sync_on_change":true,"sync_on_startup":false,"exclude_patterns":[],"conflict_strategy":"ask_user"}"#;
        let parsed: CloudConfig = serde_json::from_str(json).unwrap();
        assert!(!parsed.compress_enabled);
        assert_eq!(parsed.compress_level, 3);
    }

    #[test]
    fn test_validate_compress_level() {
        assert!(validate_compress_level(1).is_ok());
        assert!(validate_compress_level(22).is_ok());
        assert!(validate_compress_level(0).is_err());
        assert!(validate_compress_level(23).is_err());
    }

    #[test]
    fn test_watcher_knobs_backward_compat() {
        // An old config predating the watcher knobs must deserialize with the
        // documented defaults, not fail or zero them out.
        let json = r#"{"enabled":true,"local_folder":"/tmp","remote_folder":"/cloud/","server_profile":"MyFTP","sync_interval_secs":3600,"sync_on_change":true,"sync_on_startup":false,"exclude_patterns":[],"conflict_strategy":"ask_user"}"#;
        let config: CloudConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.watcher_debounce_ms, 1500);
        assert_eq!(config.watcher_cooldown_secs, 30);
    }

    #[test]
    fn test_watcher_knobs_explicit_roundtrip() {
        // Explicit values (including a 0 cooldown, meaning "no cooldown") survive
        // a serialize/deserialize round-trip unchanged.
        let config = CloudConfig {
            watcher_debounce_ms: 3000,
            watcher_cooldown_secs: 0,
            ..Default::default()
        };
        let json = serde_json::to_string(&config).unwrap();
        let parsed: CloudConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.watcher_debounce_ms, 3000);
        assert_eq!(parsed.watcher_cooldown_secs, 0);
    }

    /// The same rule as a pair's: a settings draft that moves AeroCloud to
    /// another target keeps its own folder and has not synced there; on the
    /// same target the placed folder and the last sync stay.
    #[test]
    fn a_settings_draft_moved_to_another_target_inherits_nothing_its_old_target_wrote() {
        let synced = chrono::Utc::now();
        // The read already carries a sync of the old target, so a draft that
        // moves keeps it unless the save clears it.
        let read_as = CloudConfig {
            enabled: true,
            server_profile_id: Some("srv_a".to_string()),
            server_profile: "nas".to_string(),
            protocol_type: "sftp".to_string(),
            remote_folder: "~/docs".to_string(),
            local_folder: "/sync".into(),
            last_sync: Some(synced - chrono::Duration::hours(1)),
            account: Some("the first account".to_string()),
            ..Default::default()
        };
        let stored = CloudConfig {
            remote_folder: "/home/a/docs".to_string(),
            last_sync: Some(synced),
            ..read_as.clone()
        };
        let moves: [fn(&mut CloudConfig); 6] = [
            |c| c.server_profile_id = Some("srv_b".to_string()),
            |c| c.account = Some("the second account".to_string()),
            |c| c.server_profile = "other".to_string(),
            |c| c.local_folder = "/elsewhere".into(),
            |c| c.protocol_type = "ftp".to_string(),
            |c| c.connection_params = serde_json::json!({ "port": 2222 }),
        ];
        for (at, moved) in moves.iter().enumerate() {
            let mut draft = read_as.clone();
            moved(&mut draft);
            let saved = settings_save(&stored, &read_as, draft).unwrap();
            assert_eq!(saved.remote_folder, "~/docs", "move {at}");
            assert_eq!(saved.last_sync, None, "move {at}");
        }
        let mut same = read_as.clone();
        same.paused = !same.paused;
        let saved = settings_save(&stored, &read_as, same).unwrap();
        assert_eq!(saved.remote_folder, "/home/a/docs");
        assert_eq!(saved.last_sync, Some(synced));
    }

    /// Every pause is another one, also over a pause, and Resume keeps the id:
    /// one that fails puts the same pause back. A settings window opened before
    /// a Resume and a new pause saves the pause AeroCloud is in now, and its id.
    #[test]
    fn a_settings_save_keeps_the_pause_aerocloud_is_in() {
        let mut stored = CloudConfig {
            enabled: true,
            ..Default::default()
        };
        assert_eq!(stored.pause(), None);
        stored.start_pause();
        let read_as = stored.clone();
        let first = stored.pause().unwrap();
        assert!(!first.is_empty());

        stored.paused = false;
        assert_eq!(stored.pause(), None);
        stored.paused = true;
        assert_eq!(stored.pause().as_deref(), Some(first.as_str()));

        stored.start_pause();
        assert_ne!(stored.pause(), Some(first), "another pause");
        let mut draft = read_as.clone();
        draft.sync_interval_secs += 60;
        let saved = settings_save(&stored, &read_as, draft).unwrap();
        assert_eq!(saved.sync_interval_secs, read_as.sync_interval_secs + 60);
        assert_eq!(saved.pause(), stored.pause());

        let older: CloudConfig = {
            let mut json = serde_json::to_value(&stored).unwrap();
            json.as_object_mut().unwrap().remove("pause_id").unwrap();
            serde_json::from_value(json).unwrap()
        };
        assert_eq!(older.pause().as_deref(), Some(""), "a pause without an id");
    }

    /// Another process holding the lock of a settings file (here a second
    /// open file, which the system orders as it orders another process)
    /// makes every writer of that file wait, then refuse with words that
    /// name no path, and the file keeps its bytes. Once it is free, the same
    /// write goes through.
    #[test]
    fn a_settings_write_waits_for_another_process_then_refuses_and_writes_nothing() {
        let data = tempfile::tempdir().unwrap();
        let config = data.path().join("cloud_config.json");
        let pairs = data.path().join("cloud_pairs.json");
        std::fs::write(
            &config,
            serde_json::to_vec(&CloudConfig::default()).unwrap(),
        )
        .unwrap();
        std::fs::write(&pairs, br#"{"pairs": []}"#).unwrap();
        let held = |file: &Path| {
            let lock = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(file.with_extension("write-lock"))
                .unwrap();
            lock.lock().unwrap();
            lock
        };
        type Write<'a> = Box<dyn Fn() -> Result<(), String> + 'a>;
        let writes: [(&str, &Path, Write); 3] = [
            (
                "config",
                &config,
                Box::new(|| {
                    with_cloud_config_mut_at(&config, |c| {
                        c.enabled = true;
                        Ok(())
                    })
                }),
            ),
            (
                "settings edit",
                &config,
                Box::new(|| {
                    let read_as = load_cloud_config_strict_at(&config)?;
                    let edit = CloudConfig {
                        enabled: true,
                        ..read_as.clone()
                    };
                    save_settings_edit_at(&config, &pairs, edit, &read_as).map(|_| ())
                }),
            ),
            (
                "pairs",
                &pairs,
                Box::new(|| {
                    crate::cloud_pairs::with_cloud_pairs_mut_at(&pairs, |p| {
                        p.parallel_pairs = true;
                        Ok(())
                    })
                }),
            ),
        ];
        for (name, file, write) in &writes {
            let before = std::fs::read(file).unwrap();
            let other = held(file);
            let started = std::time::Instant::now();
            let err = write().unwrap_err();
            assert_eq!(err, AEROCLOUD_SETTINGS_BUSY, "{name}");
            assert!(
                started.elapsed() >= std::time::Duration::from_millis(250),
                "{name}"
            );
            assert!(!err.contains(data.path().to_str().unwrap()), "{name}");
            assert_eq!(std::fs::read(file).unwrap(), before, "{name}");
            drop(other);
            write().unwrap();
            assert_ne!(std::fs::read(file).unwrap(), before, "{name}");
            std::fs::write(file, &before).unwrap();
        }
    }

    /// The CLI saves an edit as the settings view does: what another writer
    /// saved between its read and its write (a placed folder, a sync time)
    /// stays, and only what the command changed is written. The merge holds
    /// without file locks, so it is not the lock that keeps the placement.
    #[test]
    fn a_command_edit_keeps_what_another_writer_saved_after_its_read() {
        let data = tempfile::tempdir().unwrap();
        let config = data.path().join("cloud_config.json");
        let pairs = data.path().join("cloud_pairs.json");
        crate::user_partitions::NO_FILE_LOCKS_IN_TEST.set(true);
        let read_as = CloudConfig {
            server_profile: "nas".to_string(),
            remote_folder: "~/docs".to_string(),
            local_folder: "/sync".into(),
            ..Default::default()
        };
        save_cloud_config_unlocked_at(&read_as, &config).unwrap();
        let synced = chrono::Utc::now();
        with_cloud_config_mut_at(&config, |stored| {
            stored.remote_folder = "/home/u/docs".to_string();
            stored.last_sync = Some(synced);
            Ok(())
        })
        .unwrap();
        let edit = CloudConfig {
            enabled: true,
            ..read_as.clone()
        };
        let saved = save_settings_edit_at(&config, &pairs, edit, &read_as);
        crate::user_partitions::NO_FILE_LOCKS_IN_TEST.set(false);
        let saved = saved.unwrap();
        let stored = load_cloud_config_strict_at(&config).unwrap();
        for c in [&saved, &stored] {
            assert!(c.enabled);
            assert_eq!(c.remote_folder, "/home/u/docs");
            assert_eq!(c.last_sync, Some(synced));
        }
    }

    /// A settings file lock is a leaf. A thread that holds one is refused a
    /// second, the config's or the pairs', before it waits on either, so it
    /// can never wait on another process while holding one; the mark goes
    /// with the guard, also when a panic unwinds it.
    #[test]
    fn a_settings_lock_is_never_taken_while_one_is_held() {
        let data = tempfile::tempdir().unwrap();
        let config = data.path().join("cloud_config.json");
        let pairs = data.path().join("cloud_pairs.json");
        save_cloud_config_unlocked_at(&CloudConfig::default(), &config).unwrap();
        std::fs::write(&pairs, br#"{"pairs": []}"#).unwrap();
        let pairs_before = std::fs::read(&pairs).unwrap();
        // Called through a value, as a helper would be: the source check
        // below sees only the closure's own text.
        let into_pairs = || crate::cloud_pairs::with_cloud_pairs_mut_at(&pairs, |_| Ok(()));
        let into_config = || with_cloud_config_mut_at(&config, |_| Ok(()));
        // Each the other's. The same file again is refused the same way; it
        // is left out so that a guard that stopped refusing fails this test
        // instead of hanging it on the process lock.
        let nested = with_cloud_config_mut_at(&config, |c| {
            c.enabled = true;
            Ok(into_pairs())
        })
        .unwrap();
        assert_eq!(nested.unwrap_err(), SETTINGS_LOCK_ORDER);
        assert_eq!(std::fs::read(&pairs).unwrap(), pairs_before);
        let nested =
            crate::cloud_pairs::with_cloud_pairs_mut_at(&pairs, |_| Ok(into_config())).unwrap();
        assert_eq!(nested.unwrap_err(), SETTINGS_LOCK_ORDER);
        // Released at the end of each write: the next one goes through.
        into_pairs().unwrap();
        into_config().unwrap();
        let unwound = std::panic::catch_unwind(|| {
            let _held = SettingsFileLock::acquire(&config).unwrap();
            panic!("a holder that panics");
        });
        assert!(unwound.is_err());
        assert!(!HOLDS_A_SETTINGS_FILE.get());
        let other = std::fs::File::open(config.with_extension("write-lock")).unwrap();
        other.try_lock().unwrap();
    }

    /// A future dropped while it holds a settings file lock (a cancelled
    /// command) releases it with the guard: the file lock of its open file
    /// goes with the file, and the thread mark with the drop.
    #[test]
    fn a_future_dropped_while_it_holds_a_settings_lock_releases_it() {
        let data = tempfile::tempdir().unwrap();
        let config = data.path().join("cloud_config.json");
        let lock_file = config.with_extension("write-lock");
        let mut holder = Box::pin(async {
            let _held = SettingsFileLock::acquire(&config).unwrap();
            std::future::pending::<()>().await;
        });
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(std::future::Future::poll(holder.as_mut(), &mut cx).is_pending());
        assert!(HOLDS_A_SETTINGS_FILE.get());
        let other = std::fs::File::open(&lock_file).unwrap();
        assert!(matches!(
            other.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(holder);
        assert!(!HOLDS_A_SETTINGS_FILE.get());
        other.try_lock().unwrap();
    }

    /// The panel and the settings read `type`. Without it every status fell
    /// into their default, so a paused AeroCloud was shown as synced.
    #[test]
    fn a_cloud_status_names_its_type() {
        let types = [
            (CloudSyncStatus::NotConfigured, "not_configured"),
            (
                CloudSyncStatus::Idle {
                    last_sync: None,
                    next_sync: None,
                },
                "idle",
            ),
            (
                CloudSyncStatus::Syncing {
                    current_file: "a".into(),
                    progress: 1.0,
                    files_done: 1,
                    files_total: 2,
                },
                "syncing",
            ),
            (CloudSyncStatus::Paused, "paused"),
            (CloudSyncStatus::HasConflicts { count: 3 }, "has_conflicts"),
            (
                CloudSyncStatus::Error {
                    message: "m".into(),
                },
                "error",
            ),
        ];
        for (status, name) in types {
            assert_eq!(serde_json::to_value(&status).unwrap()["type"], name);
        }
        let conflicts = serde_json::to_value(CloudSyncStatus::HasConflicts { count: 3 }).unwrap();
        assert_eq!(conflicts["count"], 3);
    }

    /// A settings edit keeps the setup unless it moves it. A config saved
    /// before setups were recorded stays without one, so an app update alone
    /// changes nothing, and the page cannot set or clear the value.
    #[test]
    fn a_settings_edit_is_a_new_setup_only_when_it_moves_the_sync() {
        let stored = CloudConfig {
            enabled: true,
            server_profile: "nas".into(),
            server_profile_id: Some("srv_1".into()),
            local_folder: "/l".into(),
            remote_folder: "/r".into(),
            setup_id: Some("first".into()),
            ..Default::default()
        };
        let save = |stored: &CloudConfig, edit: &dyn Fn(&mut CloudConfig)| {
            let mut draft = stored.clone();
            draft.setup_id = None;
            edit(&mut draft);
            settings_save(stored, stored, draft).unwrap().setup_id
        };
        let first = Some("first".to_string());
        assert_eq!(save(&stored, &|c| c.sync_interval_secs = 60), first);
        assert_eq!(save(&stored, &|c| c.enabled = false), first);
        assert_eq!(
            save(&stored, &|c| c.server_profile = "renamed".into()),
            first
        );
        for moved in [
            save(&stored, &|c| c.remote_folder = "/other".into()),
            save(&stored, &|c| c.local_folder = "/other".into()),
            save(&stored, &|c| c.server_profile_id = Some("srv_2".into())),
            save(&stored, &|c| {
                c.connection_params = serde_json::json!({"bucket": "b"})
            }),
        ] {
            assert!(moved.is_some());
            assert_ne!(moved, first);
        }
        for how in [
            "password",
            "filen_api_key",
            "tls_mode",
            "verify_cert",
            "timeout_secs",
        ] {
            assert_eq!(
                save(&stored, &|c| c.connection_params =
                    serde_json::json!({how: "x"})),
                first,
                "{how} does not move the sync"
            );
        }
        // Turned on again: what was deleted while it was off is not its own.
        let off = CloudConfig {
            enabled: false,
            ..stored.clone()
        };
        let on_again = save(&off, &|c| c.enabled = true);
        assert!(on_again.is_some());
        assert_ne!(on_again, first);
        let older = CloudConfig {
            setup_id: None,
            server_profile_id: None,
            ..stored
        };
        assert_eq!(save(&older, &|c| c.sync_interval_secs = 60), None);
        assert_eq!(
            save(&older, &|c| c.server_profile_id = Some("srv_1".into())),
            None
        );
    }

    /// A view that saves twice edits, the second time, the configuration the
    /// first save returned, the new setup of a moved folder included. One that
    /// still holds the read of before that setup is refused.
    #[test]
    fn a_save_goes_on_from_the_one_before_and_not_from_an_older_setup() {
        let data = tempfile::tempdir().unwrap();
        let config = data.path().join("cloud_config.json");
        let pairs = data.path().join("cloud_pairs.json");
        let first = CloudConfig {
            enabled: true,
            server_profile: "nas".into(),
            local_folder: "/l".into(),
            remote_folder: "/r".into(),
            ..Default::default()
        };
        save_cloud_config_unlocked_at(&first, &config).unwrap();
        assert!(first.setup_id.is_none(), "saved before setups had an id");
        let save = |read_as: &CloudConfig, edit: &dyn Fn(&mut CloudConfig)| {
            let mut draft = read_as.clone();
            edit(&mut draft);
            save_settings_edit_at(&config, &pairs, draft, read_as)
        };
        let same = save(&first, &|c| c.sync_interval_secs = 60).unwrap();
        assert!(same.setup_id.is_none());
        let moved = save(&same, &|c| c.remote_folder = "/other".into()).unwrap();
        assert!(moved.setup_id.is_some());
        let again = save(&moved, &|c| c.sync_interval_secs = 90).unwrap();
        assert_eq!(again.setup_id, moved.setup_id);
        assert_eq!(again.sync_interval_secs, 90);
        let off = save(&again, &|c| c.enabled = false).unwrap();
        let on = save(&off, &|c| c.enabled = true).unwrap();
        assert_ne!(on.setup_id, off.setup_id);
        save(&on, &|c| c.sync_interval_secs = 120).unwrap();

        let err = save(&again, &|c| c.sync_interval_secs = 30).unwrap_err();
        assert!(err.contains("changed since these settings were opened"));
        let stored = load_cloud_config_strict_at(&config).unwrap();
        assert_eq!(stored.sync_interval_secs, 120);
    }

    /// The order every process follows, checked on the source: no mutation
    /// of a settings file (the closure given to `with_cloud_config_mut`,
    /// `with_cloud_pairs_mut` or `edit_cloud_pairs`, anywhere in the crate, tests included) takes
    /// the profile-list lock, writes a settings file, or awaits. The
    /// profile-list lock is therefore always taken before a settings lock,
    /// and a settings lock never waits on anything but its own file.
    #[test]
    fn no_settings_mutation_takes_another_lock_or_awaits() {
        fn rust_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    rust_files(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push(path);
                }
            }
        }
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rust_files(&src, &mut files);
        let calls = [
            "with_cloud_config_mut(",
            "with_cloud_config_mut_at(",
            "with_cloud_pairs_mut(",
            "with_cloud_pairs_mut_at(",
            "mutate_pairs_at(",
            "edit_cloud_pairs(",
        ];
        let forbidden = [
            "ProfileListLock",
            "SettingsFileLock",
            "with_cloud_config_mut",
            "with_cloud_pairs_mut",
            "mutate_pairs_at",
            "edit_cloud_pairs",
            "save_cloud_config",
            "save_cloud_pairs_config",
            "save_settings_edit",
            ".await",
            "block_on",
        ];
        let mut mutations = 0;
        let mut offenders = Vec::new();
        for file in files {
            let code = std::fs::read_to_string(&file).unwrap();
            for call in calls {
                for (at, _) in code.match_indices(call) {
                    // A definition, a longer name, or this test's own list.
                    if code[..at].ends_with("fn ")
                        || code[..at]
                            .ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '"')
                    {
                        continue;
                    }
                    let open = at + call.len();
                    let mut depth = 1;
                    let mut end = open;
                    for (i, c) in code[open..].char_indices() {
                        match c {
                            '(' => depth += 1,
                            ')' => depth -= 1,
                            _ => {}
                        }
                        if depth == 0 {
                            end = open + i;
                            break;
                        }
                    }
                    assert!(end > open, "{}: unbalanced call", file.display());
                    let body = &code[open..end];
                    mutations += 1;
                    for word in forbidden {
                        if body.contains(word) {
                            let line = code[..at].lines().count();
                            offenders.push(format!("{}:{line} {word}", file.display()));
                        }
                    }
                }
            }
        }
        assert!(mutations > 40, "{mutations}");
        assert!(offenders.is_empty(), "{offenders:#?}");
    }
}
