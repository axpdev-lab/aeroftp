// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// AeroFTP Sync Module
// File comparison and synchronization logic

use crate::delta_transport::DeltaBatch;
use crate::error_correction::aerosync::{
    generate_sync_sidecar_for_file_capped, parse_sha256_hex, sync_error_correction_sidecar_path,
    verify_repair_sync_file_streamed, SyncEcGenerateResult, SyncEcRepairResult,
    AEROSYNC_EC_MAX_FILE_SIZE,
};
use crate::error_correction::{
    ERROR_CORRECTION_DEFAULT_PCT, ERROR_CORRECTION_MAX_PCT, ERROR_CORRECTION_MIN_PCT,
};
use crate::providers::{ProviderError, ProviderTransferExecutorKind, StorageProvider};
use crate::sync_core::mtime::ModifyWindow;
use crate::sync_core::scan::{
    scan_local_tree_checked, scan_remote_tree_checked, ScanCompleteness, ScanOptions,
};
use crate::sync_script::UNATTENDED_MAX_DELETE;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Mutex to prevent concurrent journal writes from corrupting the file (M38)
static JOURNAL_WRITE_LOCK: std::sync::LazyLock<Mutex<()>> =
    std::sync::LazyLock::new(|| Mutex::new(()));

/// Serializes concurrent multi-path config read-modify-write (same shape as
/// `cloud_config::CONFIG_WRITE_LOCK`).
static MULTI_PATH_WRITE_LOCK: std::sync::LazyLock<Mutex<()>> =
    std::sync::LazyLock::new(|| Mutex::new(()));

/// Serializes the final publish step for sync-owned JSON files. The staging
/// names are unique too, but Windows cannot atomically replace an existing
/// destination from two simultaneous renames.
static ATOMIC_WRITE_LOCK: std::sync::LazyLock<Mutex<()>> =
    std::sync::LazyLock::new(|| Mutex::new(()));

/// Status of a file comparison
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SyncStatus {
    /// Files are identical (same size and timestamp within tolerance)
    Identical,
    /// Local file is newer -> should upload
    LocalNewer,
    /// Remote file is newer -> should download
    RemoteNewer,
    /// File exists only locally -> upload or ignore
    LocalOnly,
    /// File exists only remotely -> download or ignore
    RemoteOnly,
    /// Both files modified since last sync -> user decision needed
    Conflict,
    /// Same timestamp but different size -> likely checksum needed
    SizeMismatch,
}

/// Information about a file (local or remote)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileInfo {
    pub name: String,
    pub path: String,
    pub size: u64,
    pub modified: Option<DateTime<Utc>>,
    pub is_dir: bool,
    pub checksum: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksum_alg: Option<String>,
}

/// Result of comparing a single file/directory
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileComparison {
    /// Exact prior entry that authorized this pair. NFC equality alone is not ownership.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_key: Option<String>,
    /// Exact active recovery fence key(s) from `pending_recovery_keys` matched
    /// to this specific pair by the classifier (exact or ownership-verified
    /// alias fallback), carried into writeback so verified recovery retires
    /// the original fence without touching unrelated Unicode twins (7AaEWr).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recovery_fence_keys: Vec<String>,
    /// Observed active intent token(s) for `recovery_fence_keys` at compare
    /// time. Writeback retires these tokens conditionally (`WHERE pair=?1 AND
    /// token=?2`) so a newer run's replacement fence on the same key is never
    /// overwritten or cleared (7Aa1QT, 7Aa1RE).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recovery_fence_tokens: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_relative_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_relative_path: Option<String>,
    #[serde(default)]
    pub name_match_blocked: bool,
    pub relative_path: String,
    pub status: SyncStatus,
    pub local_info: Option<FileInfo>,
    pub remote_info: Option<FileInfo>,
    pub is_dir: bool,
    /// Human-readable explanation of why this file needs syncing
    pub sync_reason: String,
    /// True if this file existed in the sync index from a previous sync.
    /// For bidirectional sync: a local_only/remote_only file that was previously synced
    /// means the OTHER side deleted it (vs being a genuinely new file).
    #[serde(default)]
    pub previously_synced: bool,
}

/// How many entries (and bytes) a compare classified, including the identical
/// files the differences vector omits.
///
/// The Compare tab used to derive its "out of sync" percentage from the rows
/// alone, whose `same` bucket is always empty because identical files are
/// never emitted. That made every non-empty compare read as 100% out of sync.
/// The compare commands now ship this summary next to the rows, so the tab
/// divides by what the scan examined instead of by what the rows carry.
///
/// Only classified paths count: excluded, filtered, traversal-rejected, and
/// scan-bounded paths never reach the classifier (the bound withdraws them
/// from both maps first), so none of them can inflate the identical share.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompareSummary {
    /// Every path the classifier judged (differences plus identical files).
    pub examined_count: u64,
    /// Examined paths with status Identical, including the both-sides
    /// directory rows the differences vector still carries (the frontend
    /// drops those rows, landing them back in `same`, so the counts meet).
    pub identical_count: u64,
    /// Bytes at stake over every examined path (larger side, dirs zero).
    pub examined_bytes: u64,
    /// Bytes at stake over the identical paths.
    pub identical_bytes: u64,
}

/// A compare answer: the actionable difference rows plus the summary above.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompareReport {
    pub differences: Vec<FileComparison>,
    pub summary: CompareSummary,
    /// How modification times were compared: within a window, or not at all
    /// (size only, with the reason), for a frontend to state the size-only
    /// case and preserve the effective policy in Plan and CLI export.
    pub modify_window: ModifyWindow,
    /// Identical files the baseline still has to learn. They are not
    /// difference rows. The two sides spell the name differently, and the next
    /// watcher pass would stat the local spelling and miss the remote object;
    /// or both sides changed to the same version without a sync, and the copy
    /// left after a deletion would read as edited against the older one.
    #[serde(skip)]
    pub mirrored: Vec<FileComparison>,
    /// Paths no row covers because a scan did not follow or read them (see
    /// [`crate::sync_core::ScanBound::left_out`]): links, unreadable paths,
    /// names the server holds more than once.
    /// They stay as they are on both sides. With one here the pair cannot be
    /// called identical, whatever the rows say.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<String>,
    /// Non-blocked identical local file entries captured before identical file
    /// rows are omitted from `differences`. Only populated when
    /// `CompareOptions::collect_identical_files` is true so non-badge callers
    /// pay zero inventory duplication cost.
    #[serde(skip)]
    pub identical_local_files: Vec<(String, FileInfo)>,
}

impl CompareReport {
    /// Name the paths the scans left out, except the ones these options leave
    /// out anyway: the user asked for those.
    pub fn with_left_out(
        mut self,
        paths: impl IntoIterator<Item = (String, Option<bool>)>,
        options: &CompareOptions,
    ) -> Self {
        let excludes = options.excludes_or_everything();
        let backup_dir = options.parsed_backup_dir().ok().flatten();
        self.left_out = paths
            .into_iter()
            .filter(|(path, is_dir)| {
                // A link of unknown type is left out by a rule for either.
                let kinds: &[bool] = match is_dir {
                    Some(true) => &[true],
                    Some(false) => &[false],
                    None => &[false, true],
                };
                !kinds.iter().any(|&is_dir| {
                    options.leaves_out(&excludes, backup_dir.as_ref(), path, path, is_dir)
                })
            })
            .map(|(path, _)| path)
            .collect();
        self.left_out.sort();
        self.left_out.dedup();
        self
    }
}

fn default_error_correction_pct() -> u32 {
    ERROR_CORRECTION_DEFAULT_PCT
}

fn default_error_correction_max_file_size() -> u64 {
    AEROSYNC_EC_MAX_FILE_SIZE
}

/// Optional AeroSync recovery sidecar settings. Disabled by default so legacy
/// sync behavior stays byte-for-byte unchanged until a caller opts in.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncErrorCorrectionOptions {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_error_correction_pct")]
    pub pct: u32,
    #[serde(default = "default_error_correction_max_file_size")]
    pub max_file_size: u64,
    /// Minimum-benefit gate: skip generating a sidecar whose serialized size would exceed
    /// this percentage of the file size (tiny files balloon past the parity-shard floor).
    /// 0 (default) disables the gate, preserving legacy behavior.
    #[serde(default)]
    pub max_overhead_pct: u32,
}

impl Default for SyncErrorCorrectionOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            pct: ERROR_CORRECTION_DEFAULT_PCT,
            max_file_size: AEROSYNC_EC_MAX_FILE_SIZE,
            max_overhead_pct: 0,
        }
    }
}

impl SyncErrorCorrectionOptions {
    pub(crate) fn enabled(&self) -> bool {
        self.enabled
    }

    pub(crate) fn pct(&self) -> u32 {
        self.pct
            .clamp(ERROR_CORRECTION_MIN_PCT, ERROR_CORRECTION_MAX_PCT)
    }

    pub(crate) fn max_file_size(&self) -> u64 {
        if self.max_file_size == 0 {
            AEROSYNC_EC_MAX_FILE_SIZE
        } else {
            self.max_file_size
        }
    }

    pub(crate) fn max_overhead_pct(&self) -> u32 {
        self.max_overhead_pct
    }
}

pub fn sync_error_correction_sidecar_remote_path(remote_path: &str) -> String {
    sync_error_correction_sidecar_path(remote_path)
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SyncEcStatus {
    Generated,
    Verified,
    Repaired,
    SkippedTooLarge,
    SkippedLowBenefit,
    GenerateFailed,
    MissingSidecar,
    MissingExpectedHash,
    VerifyFailed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncEcSidecarDeleteStatus {
    Deleted,
    Missing,
    Failed(String),
}

pub const AEROSYNC_EC_EXCLUDE_PATTERN: &str = "*.aerocorrect";
pub const AEROSYNC_EC_MAX_FILE_SIZE_BYTES: u64 = AEROSYNC_EC_MAX_FILE_SIZE;

/// Options for comparison
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompareOptions {
    /// Compare by timestamp
    pub compare_timestamp: bool,
    /// Compare by size
    pub compare_size: bool,
    /// Compare by checksum (slower but accurate). Best-effort by default: when a
    /// checksum is unavailable on either side, or the two cannot be compared,
    /// the comparison falls back to size/timestamp (see `strict_checksum`). Two
    /// checksums that cannot be compared are a `Conflict` when the sizes agree
    /// and there are no timestamps to compare.
    pub compare_checksum: bool,
    /// CHECKSUM-01: when set together with `compare_checksum`, a missing checksum
    /// on either side, or two that cannot be compared, is reported as a
    /// `Conflict` instead of silently degrading to size/timestamp, so "I asked
    /// for checksum comparison" never quietly becomes "I compared sizes".
    /// Default false preserves the best-effort behavior.
    #[serde(default)]
    pub strict_checksum: bool,
    /// Patterns to exclude (e.g., "node_modules", ".git")
    pub exclude_patterns: Vec<String>,
    /// Optional AeroSync Error Correction sidecar behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_correction: Option<SyncErrorCorrectionOptions>,
    /// Direction of comparison
    pub direction: CompareDirection,
    /// Minimum file size in bytes (skip smaller files)
    #[serde(default)]
    pub min_size: Option<u64>,
    /// Maximum file size in bytes (skip larger files)
    #[serde(default)]
    pub max_size: Option<u64>,
    /// Minimum file age in seconds (skip newer files)
    #[serde(default)]
    pub min_age_secs: Option<u64>,
    /// Maximum file age in seconds (skip older files)
    #[serde(default)]
    pub max_age_secs: Option<u64>,
    /// Versioned-backup folder, relative to each root. Nothing in it is
    /// compared, on either side, so a Mirror never deletes old copies and a
    /// Backup never uploads them. [`crate::sync_backup::is_backup_path`]
    /// decides; the compare commands refuse a folder
    /// [`crate::sync_backup::BackupDir::parse`] refuses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_dir: Option<String>,
    /// The sync root's `.aeroignore`, when the caller scanned with it
    /// (AeroCloud). The compare reads the same rule the scan did, so a `!`
    /// that re-includes a path the configured list excludes survives both.
    #[serde(skip)]
    pub aeroignore: Option<std::sync::Arc<crate::sync_ignore::AeroIgnore>>,
    /// The same-instant window for this pair of stores, set by the compare
    /// command from the two sides' precision
    /// ([`ModifyWindow::resolve`]); never taken from the frontend.
    #[serde(skip)]
    pub modify_window: ModifyWindow,
    /// Reserve root-level `desktop.ini` (case-insensitive) outside user
    /// `.aeroignore` negations for packaged (MSIX) AeroCloud sync roots.
    #[serde(skip)]
    pub reserve_packaged_root_desktop_ini: bool,
    /// When true, `classify_with_summary` records non-blocked identical local
    /// file rows before filtering them out of `differences`, so packaged
    /// Explorer badge certification can prove unchanged files without
    /// duplicating inventories for clients that do not use badges.
    #[serde(skip)]
    pub collect_identical_files: bool,
}

/// A row of a finished compare, as [`CompareOptions::paths_left_out`] reads it.
#[derive(Debug, Clone, Deserialize)]
pub struct ComparedPath {
    pub local_path: String,
    pub remote_path: String,
    pub is_dir: bool,
}

impl CompareOptions {
    /// The backup folder, validated. The compare commands call this first,
    /// so an invalid folder is an error to the caller, not a folder that is
    /// silently compared.
    pub fn parsed_backup_dir(
        &self,
    ) -> Result<Option<crate::sync_backup::BackupDir>, crate::sync_backup::BackupDirError> {
        self.backup_dir
            .as_deref()
            .map(crate::sync_backup::BackupDir::parse)
            .transpose()
    }

    /// Whether the compare leaves `path` out: the `.aeroignore` rule with its
    /// `!` overrides when there is one, the configured list otherwise.
    fn excludes_path(
        &self,
        excludes: &crate::sync_exclude::ExcludeMatcher,
        path: &str,
        is_dir: bool,
    ) -> bool {
        match &self.aeroignore {
            Some(rules) => rules.should_exclude(path, is_dir, excludes),
            None => excludes.is_excluded(path),
        }
    }

    /// Whether a compare leaves this pair out: excluded, or inside the backup
    /// folder, under either side's spelling.
    fn leaves_out(
        &self,
        excludes: &crate::sync_exclude::ExcludeMatcher,
        backup_dir: Option<&crate::sync_backup::BackupDir>,
        local_path: &str,
        remote_path: &str,
        is_dir: bool,
    ) -> bool {
        if self.excludes_path(excludes, local_path, is_dir)
            || self.excludes_path(excludes, remote_path, is_dir)
        {
            return true;
        }
        backup_dir.is_some_and(|dir| {
            [local_path, remote_path].iter().any(|p| {
                crate::sync_backup::is_backup_path(p, dir)
                    || (is_dir && crate::sync_backup::is_backup_ancestor(p, dir))
            })
        })
    }

    /// For each path of a finished compare, whether these options would have
    /// left it out, so a compare can be narrowed by the rule that built it. An
    /// invalid pattern or backup folder is an error, never a narrower answer.
    pub fn paths_left_out(&self, paths: &[ComparedPath]) -> Result<Vec<bool>, String> {
        let mut options = self.clone();
        apply_error_correction_excludes(&mut options);
        let excludes = compile_excludes(&options.exclude_patterns)?
            .with_packaged_root_desktop_ini_reserved(options.reserve_packaged_root_desktop_ini);
        let backup_dir = options.parsed_backup_dir().map_err(|e| e.to_string())?;
        Ok(paths
            .iter()
            .map(|p| {
                options.leaves_out(
                    &excludes,
                    backup_dir.as_ref(),
                    &p.local_path,
                    &p.remote_path,
                    p.is_dir,
                )
            })
            .collect())
    }

    /// The compiled exclude list for a comparison builder, which cannot return
    /// an error. Every entry point compiles the list first and reports an
    /// invalid pattern, so the fallback is unreachable in practice; if it is
    /// ever reached it fails closed (every path excluded, nothing copied or
    /// deleted) instead of failing open.
    pub fn excludes_or_everything(&self) -> crate::sync_exclude::ExcludeMatcher {
        compile_excludes(&self.exclude_patterns)
            .map(|matcher| {
                matcher
                    .with_packaged_root_desktop_ini_reserved(self.reserve_packaged_root_desktop_ini)
            })
            .unwrap_or_else(|e| {
                tracing::error!("{e}: the comparison excludes every path");
                crate::sync_exclude::ExcludeMatcher::everything()
            })
    }
}

impl Default for CompareOptions {
    fn default() -> Self {
        Self {
            compare_timestamp: true,
            compare_size: true,
            compare_checksum: false,
            strict_checksum: false,
            exclude_patterns: vec![
                "node_modules".to_string(),
                ".git".to_string(),
                ".DS_Store".to_string(),
                "Thumbs.db".to_string(),
                "__pycache__".to_string(),
                "*.pyc".to_string(),
                ".env".to_string(),
                "target".to_string(),
                "*.aerotmp".to_string(),
                crate::sync_exclude::VAULT_LOCK_EXCLUDE_PATTERN.to_string(),
            ],
            error_correction: None,
            direction: CompareDirection::Bidirectional,
            min_size: None,
            max_size: None,
            min_age_secs: None,
            max_age_secs: None,
            backup_dir: None,
            aeroignore: None,
            modify_window: ModifyWindow::default(),
            reserve_packaged_root_desktop_ini: false,
            collect_identical_files: false,
        }
    }
}

pub fn ensure_error_correction_exclude_patterns(patterns: &mut Vec<String>) {
    if !patterns
        .iter()
        .any(|pattern| pattern == AEROSYNC_EC_EXCLUDE_PATTERN)
    {
        patterns.push(AEROSYNC_EC_EXCLUDE_PATTERN.to_string());
    }
}

/// Exact `.aerocorrect` sidecar size for a `file_size`-byte upload at overhead level `pct`.
/// Facade over the codec so the sync-doctor cost preview can never drift from the bytes
/// the generator actually writes (see `error_correction::aerosync::estimate_aerorec_sidecar_len`).
pub fn estimate_aerorec_sidecar_len(file_size: u64, pct: u32) -> u64 {
    crate::error_correction::aerosync::estimate_aerorec_sidecar_len(file_size, pct)
}

pub(crate) fn apply_error_correction_excludes(options: &mut CompareOptions) {
    if options
        .error_correction
        .as_ref()
        .is_some_and(SyncErrorCorrectionOptions::enabled)
    {
        ensure_error_correction_exclude_patterns(&mut options.exclude_patterns);
    }
}

pub(crate) fn scan_options_for_sync(opts: &SyncOptions) -> ScanOptions {
    let mut scan = opts.scan.clone();
    if opts.error_correction.enabled() {
        ensure_error_correction_exclude_patterns(&mut scan.exclude_patterns);
        scan.compute_checksum = true;
        scan.compute_remote_checksum = true;
    }
    scan
}

/// Refuse a run that reads from a root that does not exist. A missing root is an
/// empty tree on the side a run writes to, so a sync into a new directory runs.
/// On the side it reads from (the local side of an upload, the remote side of a
/// download, both sides of a two-way run) an empty tree turns every file on the
/// other side into an orphan, so the scan of that side is marked unbounded
/// (`source_root_missing`) and the bound refuses the run before anything is
/// planned.
pub(crate) fn refuse_missing_source_roots(
    direction: SyncDirection,
    local: &mut crate::sync_core::ScanBoundaries,
    remote: &mut crate::sync_core::ScanBoundaries,
) {
    let reads_local = matches!(direction, SyncDirection::Upload | SyncDirection::Both);
    let reads_remote = matches!(direction, SyncDirection::Download | SyncDirection::Both);
    for (reads, scan) in [(reads_local, local), (reads_remote, remote)] {
        if reads && scan.root_missing {
            scan.unbounded.get_or_insert("source_root_missing");
        }
    }
}

/// Direction of synchronization
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum CompareDirection {
    /// Local -> Remote (upload changes)
    LocalToRemote,
    /// Remote -> Local (download changes)
    RemoteToLocal,
    /// Both directions (full sync)
    #[default]
    Bidirectional,
}

/// Canonical direction of a sync-tree execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncDirection {
    Upload,
    Download,
    Both,
}

impl SyncDirection {
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "upload" | "up" | "push" => Some(Self::Upload),
            "download" | "down" | "pull" => Some(Self::Download),
            "both" | "bidirectional" => Some(Self::Both),
            _ => None,
        }
    }
}

/// Conflict resolution when both sides disagree on the same relative path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictMode {
    /// Keep the larger file (default). Consulted only when modification times
    /// cannot decide (equal, or missing on either side) or when the policy
    /// compares sizes only. Under the default mtime policy the newer file wins
    /// first, as with the CLI's `--conflict-mode newer`, which also falls back
    /// to the larger file on equal times.
    Larger,
    /// Keep the newer file.
    Newer,
    /// Skip the file when sizes differ.
    Skip,
}

impl ConflictMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "larger" => Some(Self::Larger),
            "newer" => Some(Self::Newer),
            "skip" => Some(Self::Skip),
            _ => None,
        }
    }
}

/// Explicit policy used to decide whether a file needs syncing and, later,
/// which transfer strategy should be preferred.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DeltaPolicy {
    Disabled,
    SizeOnly,
    #[default]
    Mtime,
    Hash,
    Delta,
}

impl DeltaPolicy {
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "disabled" => Some(Self::Disabled),
            "size_only" | "size-only" | "size" => Some(Self::SizeOnly),
            "mtime" => Some(Self::Mtime),
            "hash" => Some(Self::Hash),
            "delta" => Some(Self::Delta),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::SizeOnly => "size_only",
            Self::Mtime => "mtime",
            Self::Hash => "hash",
            Self::Delta => "delta",
        }
    }

    pub const fn wants_checksums(self) -> bool {
        matches!(self, Self::Hash | Self::Delta)
    }
}

/// Tunable options for the sync tree core.
#[derive(Debug, Clone)]
pub struct SyncOptions {
    pub direction: SyncDirection,
    pub delta_policy: DeltaPolicy,
    pub dry_run: bool,
    pub delete_orphans: bool,
    pub conflict_mode: ConflictMode,
    pub scan: ScanOptions,
    pub error_correction: SyncErrorCorrectionOptions,
    /// Intra-file download policy for the transfer phase.
    pub download_segments: crate::transfer_settings::DownloadSegmentsRequest,
    /// DAG-P2-04 residual close-out: bounded streaming backlog for the sync
    /// transfer frontier (same knob as CLI `--max-backlog` / batch). When the
    /// plan is large, the WorkSource pauses instead of unbounded growth.
    pub max_backlog: usize,
    /// DAG-P2-08: multi-file admission schedule for the sync streaming frontier
    /// (same knob as CLI `--schedule` / batch). Default FIFO; `size` enables
    /// size-fair admission with aging.
    pub schedule: crate::transfer_dag::AdmissionPolicy,
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            direction: SyncDirection::Upload,
            delta_policy: DeltaPolicy::default(),
            dry_run: false,
            delete_orphans: false,
            conflict_mode: ConflictMode::Larger,
            scan: ScanOptions::default(),
            error_correction: SyncErrorCorrectionOptions::default(),
            download_segments: crate::transfer_settings::DownloadSegmentsRequest::Single {
                reason: "sync core has no caller-selected stream policy".to_string(),
            },
            max_backlog: crate::transfer_dag::DEFAULT_ENGINE_MAX_BACKLOG,
            schedule: crate::transfer_dag::AdmissionPolicy::Fifo,
        }
    }
}

/// High-level phase, emitted via [`SyncProgressSink::on_phase`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncPhase {
    Scanning,
    Planning,
    Executing,
    Done,
}

/// Serializable subset of [`RsyncStats`](crate::rsync_over_ssh::RsyncStats)
/// carried alongside `FileOutcome` when the delta path actually serviced the
/// transfer. Sent plus received below `total_size` is the savings signal.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DeltaTransferStats {
    pub bytes_sent: u64,
    /// Bytes received by the local side. On a delta download this is the real
    /// wire figure (the delta payload); on an upload it is the much smaller
    /// signature/checksum traffic.
    #[serde(default)]
    pub bytes_received: u64,
    pub total_size: u64,
    /// Per-file ratio from rsync (`total_size / (sent + received)`). Zero when rsync
    /// didn't compute one (tiny or empty transfer): the directory-wide
    /// average in [`DeltaSavingsSummary`] is recomputed independently.
    pub speedup: f64,
    /// How it is known that an upload arrived
    /// ([`crate::rsync_over_ssh::RsyncStats::upload_proof`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload_proof: Option<String>,
    /// What went wrong without failing the transfer, ready to be shown.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Aggregate savings across a single sync run. `None` (never initialised)
/// means no file used the delta path in this run: distinguishable from a
/// fully-cached run that did use the path but saved zero bytes.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeltaSavingsSummary {
    pub files_using_delta: u32,
    /// Bytes on the wire, both ways, whatever the direction of each file.
    /// The name is the one the saved reports and the GUI already use.
    pub total_bytes_sent: u64,
    pub total_size: u64,
    /// Effective directory-wide speedup, recomputed as
    /// `total_size / total_bytes_sent`. `None` when `total_bytes_sent==0`
    /// (divide-by-zero guard; also the legitimate value for a fully-cached run).
    pub average_speedup: Option<f64>,
}

/// Maximum number of per-file delta entries carried in a single
/// `SyncReport`. Large syncs (thousands of files) would otherwise bloat
/// MCP responses into the megabyte range. Once the cap is hit the
/// aggregate `DeltaSavingsSummary` keeps accumulating across all files -
/// only the per-file breakdown is truncated, and `delta_files_truncated`
/// surfaces the fact to the consumer.
pub const DELTA_FILES_CAP: usize = 500;

/// Per-file entry of [`SyncReport::delta_files`]. Populated for every
/// file serviced by the rsync delta path, up to [`DELTA_FILES_CAP`].
/// `path` is the relative path passed to the sync core (identical to the
/// entry used by the `on_file_done` progress hook), `speedup` mirrors the
/// per-file rsync ratio carried on [`DeltaTransferStats`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeltaFileEntry {
    pub path: String,
    /// Bytes on the wire, both ways (see
    /// [`DeltaSavingsSummary::total_bytes_sent`]).
    pub bytes_sent: u64,
    pub total_size: u64,
    pub speedup: f64,
}

impl DeltaTransferStats {
    pub(crate) fn from_rsync(stats: &crate::rsync_over_ssh::RsyncStats) -> Self {
        Self {
            bytes_sent: stats.bytes_sent,
            bytes_received: stats.bytes_received,
            total_size: stats.total_size,
            speedup: stats.speedup,
            upload_proof: stats.upload_proof.map(str::to_string),
            warnings: crate::delta_sync_rsync::shown_warnings(stats),
        }
    }

    /// What the transfer cost on the wire, both ways: on an upload the data
    /// is in `bytes_sent`, on a download in `bytes_received`.
    fn on_wire(&self) -> u64 {
        self.bytes_sent.saturating_add(self.bytes_received)
    }
}

/// Per-file outcome delivered to the progress sink after each operation.
/// `delta_stats` is populated only when the rsync delta path carried the
/// transfer; the classic provider path leaves it `None`.
#[derive(Debug, Clone)]
pub enum FileOutcome {
    Uploaded {
        bytes: u64,
        delta_stats: Option<DeltaTransferStats>,
        fallback_reason: Option<String>,
        ec_status: Option<SyncEcStatus>,
    },
    Downloaded {
        bytes: u64,
        delta_stats: Option<DeltaTransferStats>,
        fallback_reason: Option<String>,
        ec_status: Option<SyncEcStatus>,
    },
    Deleted {
        ec_sidecar_status: Option<SyncEcSidecarDeleteStatus>,
    },
    Skipped {
        reason: String,
    },
    Failed {
        error: String,
    },
}

/// Aggregated counters returned by [`sync_tree_core`].
#[derive(Debug, Clone, Default)]
pub struct SyncReport {
    /// How modification times were compared on this run (see
    /// [`ModifyWindow`]); size only is stated, never silent.
    pub modify_window: ModifyWindow,
    pub uploaded: u32,
    pub downloaded: u32,
    pub deleted: u32,
    pub skipped: u32,
    pub errors: Vec<SyncError>,
    pub elapsed_secs: f64,
    pub dry_run: bool,
    pub direction: Option<SyncDirection>,
    pub delta_policy: Option<DeltaPolicy>,
    /// Cumulative delta savings across every file that used the rsync path in
    /// this run. `None` (never even constructed) when no file used the delta
    /// path, so serialized responses can drop the block unambiguously instead
    /// of emitting `"delta_savings": {"files_using_delta": 0, …}`.
    pub delta_savings: Option<DeltaSavingsSummary>,
    /// Per-file breakdown capped at [`DELTA_FILES_CAP`]. Empty when no
    /// file used the delta path. Contract: semantically equivalent to
    /// `delta_savings.is_none()`: both driven by the same hook so they
    /// can't drift. Consumers that need the full list on >500-file runs
    /// should aggregate client-side from the per-file `delta_stats` on
    /// `FileOutcome::{Uploaded,Downloaded}` (UI already does this in
    /// SyncPanel).
    pub delta_files: Vec<DeltaFileEntry>,
    /// `true` when at least one delta hit occurred after the cap was
    /// reached. Absent (false) when every delta hit is present in
    /// `delta_files`. `delta_savings` aggregates keep counting past the
    /// cap, so `files_using_delta > delta_files.len()` iff truncated.
    pub delta_files_truncated: bool,
    /// P3-T01 W4: `Some(N)` when a delta-sync batch was opened and
    /// finalized successfully. `1` means the batch reused a single SSH
    /// session for all eligible files; `> 1` means the session was
    /// rebuilt mid-batch on a transient failure. `None` when no batch
    /// was opened (delta policy off, provider not delta-eligible, or
    /// batch open returned NoopBatch).
    pub delta_session_count: Option<u32>,
    /// P3-T01 W4: cumulative bytes-on-wire across files that went
    /// through the batch. `None` when no batch was opened. Sums
    /// `bytes_sent + bytes_received` from each per-file `RsyncStats`.
    pub delta_bytes_on_wire: Option<u64>,
    /// P3-T01 W4: count of files that successfully transferred through
    /// the batch path. May be less than `uploaded + downloaded` if some
    /// files fell back to the single-shot or classic path.
    pub delta_batch_files: Option<u64>,
    pub ec_generated: u32,
    pub ec_verified: u32,
    pub ec_repaired: u32,
    /// EC had a sidecar + an expected hash but could not bring the file back to the
    /// expected content (rot beyond the parity budget). Surfaced so an unrepairable
    /// download is never silently reported as healthy.
    pub ec_verify_failed: u32,
    pub ec_skipped_too_large: u32,
    /// Files whose EC sidecar was skipped because its overhead exceeded the
    /// opt-in minimum-benefit threshold (`max_overhead_pct`). 0 unless opted in.
    pub ec_skipped_low_benefit: u32,
    pub ec_generate_failed: u32,
    pub ec_sidecar_deleted: u32,
    pub ec_sidecar_delete_failed: u32,
    /// DAG-P2-07 (block E): the engine-level stats for this sync job (folded DAG
    /// metrics + wall clock + process resource bracket). `None` for the legacy
    /// core path; populated by `execute_sync_dag`. Additive: `SyncReport` is not
    /// serialized directly, and every existing constructor uses `..default()`.
    pub engine_stats: Option<crate::transfer_dag::EngineTransferStats>,
    /// Symbolic links the run left alone, with everything under them, on both
    /// sides: the remote links the scan did not follow and the local links above
    /// a path only the remote holds. Empty when the tree has none.
    pub skipped_links: Vec<crate::sync_core::SkippedLink>,
    /// Paths the run left alone, with everything under them, because a scan
    /// could not see them: a directory at the depth limit or one that failed to
    /// list, a local entry whose metadata could not be read.
    pub unseen_paths: Vec<crate::sync_core::UnseenPath>,
}

impl SyncReport {
    pub fn error_count(&self) -> usize {
        self.errors.len()
    }
}

/// Single sync error with enough context for an agent to retry intelligently.
#[derive(Debug, Clone)]
pub struct SyncError {
    pub rel_path: String,
    pub operation: &'static str,
    pub message: String,
    pub decision_policy: DeltaPolicy,
}

/// Callback interface used to report sync progress.
pub trait SyncProgressSink: Send {
    fn on_phase(&mut self, phase: SyncPhase);
    fn on_file_start(
        &mut self,
        rel: &str,
        total: u64,
        op: &'static str,
        decision_policy: DeltaPolicy,
    );
    fn on_file_progress(&mut self, rel: &str, sent: u64, total: u64);
    fn on_file_done(&mut self, rel: &str, outcome: &FileOutcome);
}

/// Drop-in no-op sink for callers that do not care about progress.
pub struct NoopProgressSink;

impl SyncProgressSink for NoopProgressSink {
    fn on_phase(&mut self, _phase: SyncPhase) {}
    fn on_file_start(
        &mut self,
        _rel: &str,
        _total: u64,
        _op: &'static str,
        _decision_policy: DeltaPolicy,
    ) {
    }
    fn on_file_progress(&mut self, _rel: &str, _sent: u64, _total: u64) {}
    fn on_file_done(&mut self, _rel: &str, _outcome: &FileOutcome) {}
}

// `pub(crate)`: the DAG-ENGINE phase-2 sync routing module
// (`transfer_dag_sync`) reuses the planning decision types verbatim so the
// graph path stays decision-equivalent to the legacy `sync_tree_core` loop.
pub(crate) enum SyncTreeAction {
    Copy,
    Skip(String),
}

pub(crate) struct SyncTreeDecision {
    pub(crate) action: SyncTreeAction,
    pub(crate) decision_policy: DeltaPolicy,
}

#[derive(Clone, Copy)]
struct SyncFileMeta<'a> {
    size: u64,
    mtime: Option<&'a str>,
    hash: Option<&'a str>,
}

/// The sync engine has no stop signal of its own: its caller, the MCP server,
/// drops the whole run when the client cancels the call, and a delta transfer
/// in flight ends with it.
const STOP_BY_DROP: crate::delta_sync_rsync::DeltaStop<'static> =
    crate::delta_sync_rsync::DeltaStop::OnDrop;

#[derive(Clone, Copy)]
pub(crate) struct SyncTransferSpec<'a> {
    pub(crate) local_access: Option<&'a crate::sync_core::access::LocalAccessScope>,
    pub(crate) rel: &'a str,
    pub(crate) total: u64,
    pub(crate) decision_policy: DeltaPolicy,
    /// Policy originally requested by the caller. Kept distinct from
    /// `decision_policy` because the decide layer may downgrade the policy
    /// when required data is missing (e.g. `Hash` falls back to `Mtime` if
    /// the remote provider has no checksum). The native delta wrapper
    /// (P1-T01) is consulted on this field, not on `decision_policy`, so
    /// the native attempt fires if and only if the user explicitly asked
    /// for `Delta`.
    pub(crate) requested_policy: DeltaPolicy,
}

/// Action to perform during sync
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncAction {
    Upload,
    Download,
    DeleteLocal,
    DeleteRemote,
    Skip,
    AskUser,
    KeepBoth,
}

/// A sync operation to execute
#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncOperation {
    pub comparison: FileComparison,
    pub action: SyncAction,
}

/// Result of sync operations
#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncResult {
    pub uploaded: u32,
    pub downloaded: u32,
    pub deleted: u32,
    pub skipped: u32,
    pub errors: Vec<String>,
}

impl Default for SyncResult {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(dead_code)]
impl SyncResult {
    pub fn new() -> Self {
        Self {
            uploaded: 0,
            downloaded: 0,
            deleted: 0,
            skipped: 0,
            errors: Vec::new(),
        }
    }
}

/// Validate a relative path against traversal attacks.
/// Rejects null bytes, absolute paths, drive letters, and `..` components.
pub fn validate_relative_path(relative_path: &str) -> Result<(), String> {
    if relative_path.contains('\0') {
        return Err("Path contains null bytes".to_string());
    }
    if relative_path.starts_with('/') || relative_path.starts_with('\\') {
        return Err("Absolute path not allowed in relative context".to_string());
    }
    // Check for Windows drive letters (e.g., C:)
    if relative_path.len() >= 2 && relative_path.as_bytes()[1] == b':' {
        return Err("Drive letter paths not allowed".to_string());
    }
    for component in std::path::Path::new(relative_path).components() {
        if matches!(component, std::path::Component::ParentDir) {
            return Err("Path traversal (..) not allowed".to_string());
        }
    }
    Ok(())
}

/// Compile an exclude list with the one matcher every sync surface shares
/// ([`crate::sync_exclude`]). An invalid pattern is returned as an error for the
/// caller to report, never dropped.
pub fn compile_excludes(
    patterns: &[String],
) -> Result<crate::sync_exclude::ExcludeMatcher, String> {
    crate::sync_exclude::ExcludeMatcher::for_sync(patterns).map_err(|e| e.to_string())
}

/// Check if a file should be filtered out by size/age constraints.
/// Returns true if the file should be SKIPPED.
fn should_filter(info: Option<&FileInfo>, options: &CompareOptions) -> bool {
    if let Some(f) = info {
        // Size filters
        if let Some(min) = options.min_size {
            if !f.is_dir && f.size < min {
                return true;
            }
        }
        if let Some(max) = options.max_size {
            if !f.is_dir && f.size > max {
                return true;
            }
        }
        // Age filters (seconds since now)
        if let Some(modified) = f.modified {
            let age = (Utc::now() - modified).num_seconds().max(0) as u64;
            if let Some(min_age) = options.min_age_secs {
                if age < min_age {
                    return true;
                } // Too new
            }
            if let Some(max_age) = options.max_age_secs {
                if age > max_age {
                    return true;
                } // Too old
            }
        }
    }
    false
}

/// Whether two timestamps are the same instant under `window`. Both absent,
/// or a size-only window, cannot tell them apart and reads as equal; one
/// present and one absent is not equal.
pub fn timestamps_equal(
    local: Option<DateTime<Utc>>,
    remote: Option<DateTime<Utc>>,
    window: ModifyWindow,
) -> bool {
    if !window.compares_times() {
        return true;
    }
    match (local, remote) {
        (Some(l), Some(r)) => {
            window.order(Some(l.timestamp()), Some(r.timestamp()))
                == Some(std::cmp::Ordering::Equal)
        }
        (None, None) => true,
        _ => false,
    }
}

/// Which timestamp is newer under `window`: `None` when they are the same
/// instant, when either is missing, or when the window is size only.
pub fn compare_timestamps(
    local: Option<DateTime<Utc>>,
    remote: Option<DateTime<Utc>>,
    window: ModifyWindow,
) -> Option<SyncStatus> {
    match window.order(local.map(|t| t.timestamp()), remote.map(|t| t.timestamp()))? {
        std::cmp::Ordering::Greater => Some(SyncStatus::LocalNewer),
        std::cmp::Ordering::Less => Some(SyncStatus::RemoteNewer),
        std::cmp::Ordering::Equal => None,
    }
}

/// A digest both sides of a compare can be hashed with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DigestAlgorithm {
    Sha256,
    Sha1,
    Md5,
}

/// The digest of `info` with its algorithm. `None` when there is none, when the
/// algorithm is not named or not known, or when the value is not a hex digest
/// of its length.
pub(crate) fn known_digest(info: &FileInfo) -> Option<(DigestAlgorithm, &str)> {
    let hex = info.checksum.as_deref()?;
    let (algorithm, len) = match info.checksum_alg.as_deref()?.to_ascii_lowercase().as_str() {
        "sha256" | "sha-256" => (DigestAlgorithm::Sha256, 64),
        "sha1" | "sha-1" => (DigestAlgorithm::Sha1, 40),
        "md5" => (DigestAlgorithm::Md5, 32),
        _ => return None,
    };
    (hex.len() == len && hex.bytes().all(|c| c.is_ascii_hexdigit())).then_some((algorithm, hex))
}

/// Whether the digests of a pair are equal, or `None` when they cannot tell:
/// one is missing or not known (see [`known_digest`]), or they are of
/// different algorithms.
fn digests_equal(local: &FileInfo, remote: &FileInfo) -> Option<bool> {
    let (local_algorithm, local_hex) = known_digest(local)?;
    let (remote_algorithm, remote_hex) = known_digest(remote)?;
    (local_algorithm == remote_algorithm).then(|| local_hex.eq_ignore_ascii_case(remote_hex))
}

/// Whether both sides have a checksum and the two cannot be compared. Unlike a
/// provider that gives none, that is no reason to trust the size alone.
fn digests_incomparable(local: &FileInfo, remote: &FileInfo) -> bool {
    local.checksum.is_some() && remote.checksum.is_some() && digests_equal(local, remote).is_none()
}

/// Compare a single file pair and determine status
pub fn compare_file_pair(
    local: Option<&FileInfo>,
    remote: Option<&FileInfo>,
    options: &CompareOptions,
) -> SyncStatus {
    match (local, remote) {
        (None, None) => SyncStatus::Identical, // Shouldn't happen
        (Some(_), None) => SyncStatus::LocalOnly,
        (None, Some(_)) => SyncStatus::RemoteOnly,
        (Some(l), Some(r)) => {
            // Both exist - compare attributes
            if l.is_dir != r.is_dir {
                return SyncStatus::Conflict;
            }

            // Directories that exist on both sides are always identical
            if l.is_dir && r.is_dir {
                return SyncStatus::Identical;
            }

            // ──── Size-only when the times cannot be compared ────
            // A missing timestamp (FileLu folders, GitHub listings) or a pair of
            // stores whose times are not comparable (an FTP LIST listing, see
            // `ModifyWindow::SizeOnly`) falls back to size only, which also
            // avoids endless re-syncs.
            let both_timestamps_present = options.modify_window.compares_times()
                && l.modified.is_some()
                && r.modified.is_some();

            // ──── Checksum Comparison (when enabled) ────
            // Local file checksums are computed via SHA-256 in get_local_files_recursive
            // when options.compare_checksum is true, and again with the algorithm of the
            // remote one where that is SHA-1 or MD5 (`hash_local_like_remote`). Remote
            // checksums are provider-dependent: they may be missing, or of an algorithm
            // nothing here can compute.
            if options.compare_checksum {
                match digests_equal(l, r) {
                    Some(true) => return SyncStatus::Identical,
                    // Different content: the timestamps say which is newer.
                    Some(false) if options.compare_timestamp => {
                        return compare_timestamps(l.modified, r.modified, options.modify_window)
                            .unwrap_or(SyncStatus::Conflict);
                    }
                    Some(false) => return SyncStatus::Conflict,
                    // CHECKSUM-01: in strict mode a pair the checksums cannot
                    // decide is a conflict, not a silent downgrade to
                    // size/timestamp.
                    None if options.strict_checksum => return SyncStatus::Conflict,
                    // Two checksums that cannot be compared, and neither a size
                    // nor a time to tell the files apart: calling them identical
                    // would hide an edit that kept the size.
                    None if digests_incomparable(l, r)
                        && !(options.compare_size && l.size != r.size)
                        && !(options.compare_timestamp && both_timestamps_present) =>
                    {
                        return SyncStatus::Conflict
                    }
                    // Best-effort: fall through to size/timestamp.
                    None => {}
                }
            }

            // First check size if enabled
            if options.compare_size && l.size != r.size {
                // Different sizes - determine which is newer
                if options.compare_timestamp && both_timestamps_present {
                    match compare_timestamps(l.modified, r.modified, options.modify_window) {
                        Some(status) => return status,
                        None => return SyncStatus::SizeMismatch,
                    }
                } else {
                    return SyncStatus::SizeMismatch;
                }
            }

            // Size is same (or not comparing size), check timestamp
            if options.compare_timestamp {
                if !both_timestamps_present {
                    // One or both timestamps absent: size already matched (or not compared),
                    // treat as identical to avoid spurious re-syncs
                    SyncStatus::Identical
                } else if timestamps_equal(l.modified, r.modified, options.modify_window) {
                    SyncStatus::Identical
                } else {
                    match compare_timestamps(l.modified, r.modified, options.modify_window) {
                        Some(status) => status,
                        None => SyncStatus::Identical,
                    }
                }
            } else {
                // Not comparing anything else, assume identical
                SyncStatus::Identical
            }
        }
    }
}

/// Generate a human-readable explanation for why a file needs syncing
pub fn generate_sync_reason(
    status: &SyncStatus,
    local_info: Option<&FileInfo>,
    remote_info: Option<&FileInfo>,
    is_dir: bool,
) -> String {
    if is_dir && *status == SyncStatus::Identical {
        return "Directory".to_string();
    }

    match status {
        SyncStatus::Identical => "Files are identical".to_string(),
        SyncStatus::LocalNewer => {
            if let (Some(l), Some(r)) = (local_info, remote_info) {
                let mut parts = Vec::new();
                if let (Some(l_mod), Some(r_mod)) = (l.modified, r.modified) {
                    let diff_secs = l_mod.signed_duration_since(r_mod).num_seconds();
                    if diff_secs > 0 {
                        parts.push(format!("Local is {} newer", format_duration(diff_secs)));
                    }
                }
                if l.size != r.size {
                    parts.push(format!("size: {} vs {} bytes", l.size, r.size));
                }
                if parts.is_empty() {
                    "Local file is newer".to_string()
                } else {
                    parts.join(", ")
                }
            } else {
                "Local file is newer".to_string()
            }
        }
        SyncStatus::RemoteNewer => {
            if let (Some(l), Some(r)) = (local_info, remote_info) {
                let mut parts = Vec::new();
                if let (Some(l_mod), Some(r_mod)) = (l.modified, r.modified) {
                    let diff_secs = r_mod.signed_duration_since(l_mod).num_seconds();
                    if diff_secs > 0 {
                        parts.push(format!("Remote is {} newer", format_duration(diff_secs)));
                    }
                }
                if l.size != r.size {
                    parts.push(format!("size: {} vs {} bytes", l.size, r.size));
                }
                if parts.is_empty() {
                    "Remote file is newer".to_string()
                } else {
                    parts.join(", ")
                }
            } else {
                "Remote file is newer".to_string()
            }
        }
        SyncStatus::LocalOnly => {
            if let Some(l) = local_info {
                if l.is_dir {
                    "Directory exists only locally".to_string()
                } else {
                    format!("File exists only locally ({} bytes)", l.size)
                }
            } else {
                "File exists only locally".to_string()
            }
        }
        SyncStatus::RemoteOnly => {
            if let Some(r) = remote_info {
                if r.is_dir {
                    "Directory exists only on remote".to_string()
                } else {
                    format!("File exists only on remote ({} bytes)", r.size)
                }
            } else {
                "File exists only on remote".to_string()
            }
        }
        SyncStatus::Conflict => {
            if let (Some(l), Some(r)) = (local_info, remote_info) {
                let mut parts = vec![if digests_incomparable(l, r) {
                    let named =
                        |info: &FileInfo| info.checksum_alg.clone().unwrap_or("unknown".into());
                    format!(
                        "Checksums cannot be compared (local: {}, remote: {})",
                        named(l),
                        named(r)
                    )
                } else {
                    "Both modified since last sync".to_string()
                }];
                if l.size != r.size {
                    parts.push(format!("local: {} bytes, remote: {} bytes", l.size, r.size));
                }
                if digests_equal(l, r) == Some(false) {
                    parts.push("checksums differ".to_string());
                }
                parts.join(", ")
            } else {
                "Both files have been modified since last sync".to_string()
            }
        }
        SyncStatus::SizeMismatch => {
            if let (Some(l), Some(r)) = (local_info, remote_info) {
                format!(
                    "Same timestamp but different size (local: {} bytes, remote: {} bytes)",
                    l.size, r.size
                )
            } else {
                "Same timestamp but different file size".to_string()
            }
        }
    }
}

/// Format a duration in seconds into a human-readable string
fn format_duration(secs: i64) -> String {
    let abs = secs.unsigned_abs();
    if abs < 60 {
        format!("{}s", abs)
    } else if abs < 3600 {
        format!("{}m {}s", abs / 60, abs % 60)
    } else if abs < 86400 {
        format!("{}h {}m", abs / 3600, (abs % 3600) / 60)
    } else {
        format!("{}d {}h", abs / 86400, (abs % 86400) / 3600)
    }
}

/// Build comparison results from local and remote file maps
pub fn build_comparison_results(
    local_files: HashMap<String, FileInfo>,
    remote_files: HashMap<String, FileInfo>,
    options: &CompareOptions,
) -> Vec<FileComparison> {
    classify_with_summary(local_files, remote_files, options, None).differences
}

/// Central decision function for sync actions (Task 1+2).
/// Consumes `previously_synced` (from index) to distinguish "new on one side"
/// from "deleted on the other side" for Bidirectional.
/// Non-bidirectional cases keep their prior semantics for now; Task 2 will extend.
pub fn decide_sync_action(
    status: &SyncStatus,
    direction: &CompareDirection,
    previously_synced: bool,
    preserve_remote_deletes: bool,
) -> SyncAction {
    match (status, direction) {
        // === Bidirectional (Task 1 delete propagation) ===
        (SyncStatus::LocalOnly, CompareDirection::Bidirectional) => {
            if previously_synced {
                SyncAction::DeleteLocal
            } else {
                SyncAction::Upload
            }
        }
        (SyncStatus::RemoteOnly, CompareDirection::Bidirectional) => {
            if previously_synced {
                SyncAction::DeleteRemote
            } else {
                SyncAction::Download
            }
        }
        (SyncStatus::Identical, CompareDirection::Bidirectional) => SyncAction::Skip,
        (SyncStatus::LocalNewer, CompareDirection::Bidirectional) => SyncAction::Upload,
        (SyncStatus::RemoteNewer, CompareDirection::Bidirectional) => SyncAction::Download,
        (SyncStatus::Conflict, CompareDirection::Bidirectional) => SyncAction::AskUser,
        (SyncStatus::SizeMismatch, CompareDirection::Bidirectional) => SyncAction::AskUser,

        // === Send-only: LocalToRemote (additive backup default) ===
        // Push local changes/new; never pull; for RemoteOnly: delete only if !preserve (mirror mode)
        (SyncStatus::LocalNewer, CompareDirection::LocalToRemote) => SyncAction::Upload,
        (SyncStatus::LocalOnly, CompareDirection::LocalToRemote) => SyncAction::Upload,
        (SyncStatus::RemoteNewer, CompareDirection::LocalToRemote) => SyncAction::Skip,
        (SyncStatus::RemoteOnly, CompareDirection::LocalToRemote) => {
            if !preserve_remote_deletes && previously_synced {
                SyncAction::DeleteRemote
            } else {
                SyncAction::Skip
            }
        }
        (SyncStatus::Identical, CompareDirection::LocalToRemote) => SyncAction::Skip,
        (SyncStatus::Conflict, CompareDirection::LocalToRemote) => SyncAction::Upload, // local wins
        (SyncStatus::SizeMismatch, CompareDirection::LocalToRemote) => SyncAction::Upload,

        // === Receive-only: RemoteToLocal (symmetric) ===
        (SyncStatus::RemoteNewer, CompareDirection::RemoteToLocal) => SyncAction::Download,
        (SyncStatus::RemoteOnly, CompareDirection::RemoteToLocal) => SyncAction::Download,
        (SyncStatus::LocalNewer, CompareDirection::RemoteToLocal) => SyncAction::Skip,
        (SyncStatus::LocalOnly, CompareDirection::RemoteToLocal) => {
            if !preserve_remote_deletes && previously_synced {
                SyncAction::DeleteLocal
            } else {
                SyncAction::Skip
            }
        }
        (SyncStatus::Identical, CompareDirection::RemoteToLocal) => SyncAction::Skip,
        (SyncStatus::Conflict, CompareDirection::RemoteToLocal) => SyncAction::Download,
        (SyncStatus::SizeMismatch, CompareDirection::RemoteToLocal) => SyncAction::Download,
        // No more fallbacks: all (status, direction) combos are covered above.
    }
}

/// Determine the recommended action based on comparison status and direction.
/// Delegates to decide_sync_action with previously_synced=false to preserve
/// legacy call sites (still dead_code).
#[allow(dead_code)]
pub fn get_recommended_action(status: &SyncStatus, direction: &CompareDirection) -> SyncAction {
    decide_sync_action(status, direction, false, true)
}

/// Decide whether [`sync_tree_core`]'s orphan-delete pass is safe to run.
///
/// Orphan deletes are authorised by the SOURCE listing: Upload deletes remote
/// files absent locally (the local listing is the source of truth), Download
/// deletes local files absent remotely (the remote listing is), and Both does
/// no orphan deletes. Returns `Err(reason)` to REFUSE the whole pass when the
/// source listing cannot be trusted:
///  - it is INCOMPLETE (a directory failed to list, or the scan hit the entry
///    cap): a file "missing" from it may just be un-listed, not deleted;
///  - it is EMPTY while the destination is not: the both-sides-empty wipe (an
///    errored root / unmounted mount / dead session returns an empty tree).
///
/// This is the shared guard behind the known delete-propagation gap; without it
/// a transient listing failure mirrors a destructive delete of every file the
/// user still has, and this core has no trash to recover from. CLAUDE-AV-B3-01.
pub(crate) fn orphan_delete_guard(
    direction: SyncDirection,
    locals: &[crate::sync_core::LocalEntry],
    remotes: &[crate::sync_core::RemoteEntry],
    local_scan: &ScanCompleteness,
    remote_scan: &ScanCompleteness,
) -> Result<(), String> {
    orphan_delete_guard_over(
        direction,
        locals.is_empty(),
        remotes.is_empty(),
        local_scan,
        remote_scan,
    )
}

/// The same policy, over the facts it actually uses.
///
/// [`orphan_delete_guard`] only ever asks its two slices whether they are
/// empty, and a caller holding maps instead of entry vectors would otherwise
/// have to materialise vectors to ask the same question, or copy the policy.
/// Copying it is how the CLI came to plan deletes without this guard at all
/// while the core and the DAG both had it.
pub fn orphan_delete_guard_over(
    direction: SyncDirection,
    locals_empty: bool,
    remotes_empty: bool,
    local_scan: &ScanCompleteness,
    remote_scan: &ScanCompleteness,
) -> Result<(), String> {
    let (source_scan, source_empty, dest_nonempty) = match direction {
        SyncDirection::Upload => (local_scan, locals_empty, !remotes_empty),
        SyncDirection::Download => (remote_scan, remotes_empty, !locals_empty),
        SyncDirection::Both => return Ok(()),
    };
    if !source_scan.is_complete() {
        return Err(format!(
            "source scan incomplete ({} listing error(s){}); orphan deletes skipped to avoid a false-missing wipe",
            source_scan.list_errors,
            if source_scan.truncated {
                ", truncated at the entry cap"
            } else {
                ""
            }
        ));
    }
    if source_empty && dest_nonempty {
        return Err(
            "source side is empty while the destination is not; orphan deletes skipped (both-sides-empty safety)"
                .to_string(),
        );
    }
    Ok(())
}

/// Refuse any delete pass whose local-deletion decision would be authorised by
/// a provider listing known not to report every successfully stored object.
/// An `Ok(empty)` response is not a scan error, so completeness counters alone
/// cannot close this class.
pub(crate) fn remote_listing_delete_guard(
    listing_is_authoritative: bool,
    direction: SyncDirection,
) -> Result<(), String> {
    if !listing_is_authoritative
        && matches!(direction, SyncDirection::Download | SyncDirection::Both)
    {
        return Err(
            "remote listing is not authoritative for this provider; local orphan deletes are disabled because a stored object may be absent from the listing"
                .to_string(),
        );
    }
    Ok(())
}

/// Shared pre-scan policy refusal, with the caller's report context preserved.
pub(crate) fn restricted_sync_refusal(opts: &SyncOptions, local_root: &str) -> Option<SyncReport> {
    let message = if opts.scan.local_access.is_some() && opts.error_correction.enabled() {
        "restricted sync does not support error correction".to_string()
    } else {
        crate::sync_core::access::authorize(opts.scan.local_access.as_deref(), local_root, "")
            .err()?
    };
    Some(SyncReport {
        dry_run: opts.dry_run,
        direction: Some(opts.direction),
        delta_policy: Some(opts.delta_policy),
        errors: vec![SyncError {
            rel_path: String::new(),
            operation: "policy",
            message,
            decision_policy: opts.delta_policy,
        }],
        ..Default::default()
    })
}

/// Run a sync between `local_root` and `remote_root` using `provider` and
/// record progress via `sink`.
pub async fn sync_tree_core(
    provider: &mut Box<dyn StorageProvider>,
    local_root: &str,
    remote_root: &str,
    opts: &SyncOptions,
    sink: &mut dyn SyncProgressSink,
) -> SyncReport {
    // Non-dry-run sync routes through the shared graph engine. Dry-run always
    // stays on the path below: it must never build or execute a DAG, so the
    // dry-run plan is structurally guaranteed free of any mutating graph.
    if crate::transfer_dag_sync::should_route_sync_to_dag(opts.dry_run) {
        return crate::transfer_dag_sync::execute_sync_dag(
            provider,
            local_root,
            remote_root,
            opts,
            sink,
        )
        .await;
    }

    if let Some(report) = restricted_sync_refusal(opts, local_root) {
        return report;
    }
    let start = std::time::Instant::now();
    let resolved_segments = crate::transfer_settings::resolve_download_segments(
        &opts.download_segments,
        Some(crate::transfer_settings::download_segments_preference_for(
            provider.provider_type(),
        )),
    );
    tracing::info!("sync download streams requested: {}", resolved_segments);
    sink.on_phase(SyncPhase::Scanning);
    let scan = scan_options_for_sync(opts);
    let (mut locals, local_scan, mut local_boundaries) = scan_local_tree_checked(local_root, &scan);

    if !opts.dry_run
        && !locals.is_empty()
        && matches!(opts.direction, SyncDirection::Upload | SyncDirection::Both)
    {
        ensure_remote_dir(&mut **provider, remote_root).await;
    }

    let (mut remotes, remote_scan, mut remote_boundaries) =
        scan_remote_tree_checked(provider, remote_root, &scan).await;
    refuse_missing_source_roots(
        opts.direction,
        &mut local_boundaries,
        &mut remote_boundaries,
    );
    // What the scans did not see stays out of the run on both sides, so no pass
    // below reads it as deleted, as missing or as safe to copy over (see
    // `ScanBound`).
    crate::sync_core::access::preflight(&scan, &locals, &remotes, &mut local_boundaries);
    let bound = crate::sync_core::ScanBound::apply(
        local_root,
        &mut locals,
        &mut remotes,
        &local_boundaries,
        remote_boundaries,
    );

    sink.on_phase(SyncPhase::Planning);
    let modify_window = ModifyWindow::against_provider(None, &**provider);
    let mut report = SyncReport {
        dry_run: opts.dry_run,
        direction: Some(opts.direction),
        delta_policy: Some(opts.delta_policy),
        skipped_links: bound.reported_links(&local_boundaries),
        unseen_paths: bound.unseen().to_vec(),
        modify_window,
        ..SyncReport::default()
    };
    // A scan that missed a part of the tree it cannot name leaves nothing to
    // bound the run around: plan nothing rather than a partial run.
    if let Some(reason) = bound.refusal() {
        report.errors.push(SyncError {
            rel_path: String::new(),
            operation: "scan",
            message: format!("sync refused, nothing was planned: {reason}"),
            decision_policy: opts.delta_policy,
        });
        report.elapsed_secs = start.elapsed().as_secs_f64();
        sink.on_phase(SyncPhase::Done);
        return report;
    }

    use std::collections::{HashMap as Map, HashSet};
    let mut seen_local: HashSet<String> = HashSet::new();
    let mut seen_remote: HashSet<String> = HashSet::new();
    // In direction=Both we skip the download pass only for paths that
    // the upload pass actually resolved (Copy action). A plain upload
    // Skip must not suppress a subsequent download decision.
    let mut upload_resolved_for_both: HashSet<String> = HashSet::new();
    let local_entries_by_path: Map<&str, &crate::sync_core::LocalEntry> = locals
        .iter()
        .map(|entry| (entry.rel_path.as_str(), entry))
        .collect();
    let remote_entries_by_path: Map<&str, &crate::sync_core::RemoteEntry> = remotes
        .iter()
        .map(|entry| (entry.rel_path.as_str(), entry))
        .collect();

    sink.on_phase(SyncPhase::Executing);

    // P3-T01 W4.2: open a delta-sync batch for the whole sync. The
    // batch keeps a single SSH session alive across N files, so the
    // per-file cost drops from full SSH handshake to channel-exec
    // open. None when the provider is not delta-eligible, when the
    // transport's begin_batch returns NoopBatch (no session-reuse
    // support), or when delta policy is off: in those cases the
    // perform_upload/download functions fall through to the existing
    // single-shot try_delta_transfer / classic provider path. A refused
    // batch login stops the run (CodeRabbit 4575991598). This body runs
    // only dry runs (`should_route_sync_to_dag`), so neither this open nor
    // the remote root above runs here; a real run opens its batch in
    // `execute_sync_dag`, before its first write.
    let mut delta_batch: Option<Box<dyn DeltaBatch>> =
        if !opts.dry_run && matches!(opts.delta_policy, DeltaPolicy::Delta) {
            match crate::delta_sync_rsync::open_delta_batch(provider.as_mut()).await {
                Ok(batch) => batch,
                Err(refusal) => {
                    report.errors.push(SyncError {
                        rel_path: String::new(),
                        operation: "policy",
                        message: format!("sync refused, nothing was written: {refusal}"),
                        decision_policy: opts.delta_policy,
                    });
                    report.elapsed_secs = start.elapsed().as_secs_f64();
                    sink.on_phase(SyncPhase::Done);
                    return report;
                }
            }
        } else {
            None
        };

    if matches!(opts.direction, SyncDirection::Upload | SyncDirection::Both) {
        for local_entry in &locals {
            if !seen_local.insert(local_entry.rel_path.clone()) {
                continue;
            }
            let remote_entry = remote_entries_by_path
                .get(local_entry.rel_path.as_str())
                .copied();
            let decision = decide_upload(
                local_entry,
                remote_entry,
                opts.delta_policy,
                opts.conflict_mode,
                modify_window,
            );
            match decision.action {
                SyncTreeAction::Copy => {
                    if matches!(opts.direction, SyncDirection::Both) {
                        upload_resolved_for_both.insert(local_entry.rel_path.clone());
                    }
                    let outcome = perform_upload(
                        provider,
                        local_root,
                        remote_root,
                        SyncTransferSpec {
                            local_access: opts.scan.local_access.as_deref(),
                            rel: &local_entry.rel_path,
                            total: local_entry.size,
                            decision_policy: decision.decision_policy,
                            requested_policy: opts.delta_policy,
                        },
                        opts.dry_run,
                        sink,
                        &mut delta_batch,
                        &opts.error_correction,
                    )
                    .await;
                    apply_sync_tree_outcome(
                        &mut report,
                        &local_entry.rel_path,
                        "upload",
                        outcome,
                        decision.decision_policy,
                        sink,
                    );
                }
                SyncTreeAction::Skip(reason) => {
                    sink.on_file_start(&local_entry.rel_path, 0, "skip", decision.decision_policy);
                    let outcome = FileOutcome::Skipped { reason };
                    apply_sync_tree_outcome(
                        &mut report,
                        &local_entry.rel_path,
                        "upload",
                        outcome,
                        decision.decision_policy,
                        sink,
                    );
                }
            }
        }
    }

    if matches!(
        opts.direction,
        SyncDirection::Download | SyncDirection::Both
    ) {
        let sink = &mut ScannedLocalsSink::new(sink, local_root, &locals, &remotes, opts.direction);
        for remote_entry in &remotes {
            if !seen_remote.insert(remote_entry.rel_path.clone()) {
                continue;
            }
            let handled_by_upload = matches!(opts.direction, SyncDirection::Both)
                && upload_resolved_for_both.contains(&remote_entry.rel_path);
            let decision = decide_download(
                remote_entry,
                local_entries_by_path
                    .get(remote_entry.rel_path.as_str())
                    .copied(),
                opts.delta_policy,
                opts.conflict_mode,
                modify_window,
                handled_by_upload,
            );
            match decision.action {
                SyncTreeAction::Copy => {
                    let outcome = perform_download(
                        provider,
                        local_root,
                        remote_root,
                        SyncTransferSpec {
                            local_access: opts.scan.local_access.as_deref(),
                            rel: &remote_entry.rel_path,
                            total: remote_entry.size,
                            decision_policy: decision.decision_policy,
                            requested_policy: opts.delta_policy,
                        },
                        resolved_segments.count(),
                        opts.dry_run,
                        sink,
                        &mut delta_batch,
                        remote_sha256_hex(remote_entry),
                        &opts.error_correction,
                    )
                    .await;
                    apply_sync_tree_outcome(
                        &mut report,
                        &remote_entry.rel_path,
                        "download",
                        outcome,
                        decision.decision_policy,
                        sink,
                    );
                }
                SyncTreeAction::Skip(reason) => {
                    sink.on_file_start(&remote_entry.rel_path, 0, "skip", decision.decision_policy);
                    let outcome = FileOutcome::Skipped { reason };
                    apply_sync_tree_outcome(
                        &mut report,
                        &remote_entry.rel_path,
                        "download",
                        outcome,
                        decision.decision_policy,
                        sink,
                    );
                }
            }
        }
    }

    if opts.delete_orphans {
        // CLAUDE-AV-B3-01: gate the orphan-delete pass on the trustworthiness
        // of the SOURCE listing (the side whose "this file is gone" verdict
        // authorises deleting the other side). A transient listing failure or
        // an unmounted root otherwise returns an empty/partial tree that the
        // loop below mirrors into a destructive delete of files the user still
        // has, with no trash to recover from.
        let delete_guard =
            remote_listing_delete_guard(provider.listing_is_authoritative(), opts.direction)
                .and_then(|()| {
                    orphan_delete_guard(
                        opts.direction,
                        &locals,
                        &remotes,
                        &local_scan,
                        &remote_scan,
                    )
                });
        if let Err(reason) = delete_guard {
            tracing::warn!("sync.delete_orphans refused: {}", reason);
            report.errors.push(SyncError {
                rel_path: String::new(),
                operation: "delete_skipped",
                message: reason,
                decision_policy: opts.delta_policy,
            });
        } else {
            match opts.direction {
                SyncDirection::Upload => {
                    for remote_entry in &remotes {
                        if !local_entries_by_path.contains_key(remote_entry.rel_path.as_str()) {
                            let outcome = perform_remote_delete(
                                provider,
                                local_root,
                                opts.scan.local_access.as_deref(),
                                remote_root,
                                &remote_entry.rel_path,
                                opts.delta_policy,
                                opts.dry_run,
                                sink,
                                &opts.error_correction,
                            )
                            .await;
                            apply_sync_tree_outcome(
                                &mut report,
                                &remote_entry.rel_path,
                                "delete_remote",
                                outcome,
                                opts.delta_policy,
                                sink,
                            );
                        }
                    }
                }
                SyncDirection::Download => {
                    for local_entry in &locals {
                        if !remote_entries_by_path.contains_key(local_entry.rel_path.as_str()) {
                            let outcome = perform_local_delete(
                                local_root,
                                opts.scan.local_access.as_deref(),
                                &local_entry.rel_path,
                                local_entry.seen(),
                                opts.delta_policy,
                                opts.dry_run,
                                sink,
                            );
                            apply_sync_tree_outcome(
                                &mut report,
                                &local_entry.rel_path,
                                "delete_local",
                                outcome,
                                opts.delta_policy,
                                sink,
                            );
                        }
                    }
                }
                SyncDirection::Both => {}
            }
        }
    }

    // P3-T01 W4.2: finalize the delta batch (if opened) and populate
    // SyncReport with the headline session-reuse metrics.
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

    report.elapsed_secs = start.elapsed().as_secs_f64();
    sink.on_phase(SyncPhase::Done);
    report
}

pub(crate) fn decide_upload(
    local_entry: &crate::sync_core::LocalEntry,
    remote_entry: Option<&crate::sync_core::RemoteEntry>,
    policy: DeltaPolicy,
    mode: ConflictMode,
    window: ModifyWindow,
) -> SyncTreeDecision {
    let Some(remote_entry) = remote_entry else {
        return SyncTreeDecision {
            action: SyncTreeAction::Copy,
            decision_policy: policy,
        };
    };

    match policy {
        DeltaPolicy::SizeOnly => decide_upload_by_size(local_entry.size, remote_entry.size, mode),
        DeltaPolicy::Mtime | DeltaPolicy::Disabled => decide_upload_by_mtime(
            local_entry.size,
            local_entry.mtime.as_deref(),
            remote_entry.size,
            remote_entry.mtime.as_deref(),
            mode,
            policy,
            window,
        ),
        DeltaPolicy::Hash | DeltaPolicy::Delta => decide_upload_by_hash(
            SyncFileMeta {
                size: local_entry.size,
                mtime: local_entry.mtime.as_deref(),
                hash: local_entry.sha256.as_deref(),
            },
            SyncFileMeta {
                size: remote_entry.size,
                mtime: remote_entry.mtime.as_deref(),
                hash: remote_entry.checksum_hex.as_deref(),
            },
            mode,
            policy,
            window,
        ),
    }
}

pub(crate) fn decide_download(
    remote_entry: &crate::sync_core::RemoteEntry,
    local_entry: Option<&crate::sync_core::LocalEntry>,
    policy: DeltaPolicy,
    mode: ConflictMode,
    window: ModifyWindow,
    already_handled_by_upload: bool,
) -> SyncTreeDecision {
    if already_handled_by_upload {
        return SyncTreeDecision {
            action: SyncTreeAction::Skip("resolved by upload pass".to_string()),
            decision_policy: policy,
        };
    }
    let Some(local_entry) = local_entry else {
        return SyncTreeDecision {
            action: SyncTreeAction::Copy,
            decision_policy: policy,
        };
    };

    match policy {
        DeltaPolicy::SizeOnly => decide_download_by_size(remote_entry.size, local_entry.size, mode),
        DeltaPolicy::Mtime | DeltaPolicy::Disabled => decide_download_by_mtime(
            remote_entry.size,
            remote_entry.mtime.as_deref(),
            local_entry.size,
            local_entry.mtime.as_deref(),
            mode,
            policy,
            window,
        ),
        DeltaPolicy::Hash | DeltaPolicy::Delta => decide_download_by_hash(
            SyncFileMeta {
                size: remote_entry.size,
                mtime: remote_entry.mtime.as_deref(),
                hash: remote_entry.checksum_hex.as_deref(),
            },
            SyncFileMeta {
                size: local_entry.size,
                mtime: local_entry.mtime.as_deref(),
                hash: local_entry.sha256.as_deref(),
            },
            mode,
            policy,
            window,
        ),
    }
}

/// Why `newer` leaves a changed pair alone when no date orders it (the
/// size-only policy, a date missing, the same date within the window): the
/// size is not a stand-in for the date, in either direction.
const NEWER_UNORDERED: &str = "no date orders the pair: cannot tell which copy is newer";

fn decide_upload_by_size(
    local_size: u64,
    remote_size: u64,
    mode: ConflictMode,
) -> SyncTreeDecision {
    let action = if remote_size == local_size {
        SyncTreeAction::Skip("identical size".to_string())
    } else {
        match mode {
            ConflictMode::Larger if local_size > remote_size => SyncTreeAction::Copy,
            ConflictMode::Larger => SyncTreeAction::Skip("remote is larger".to_string()),
            ConflictMode::Newer => SyncTreeAction::Skip(NEWER_UNORDERED.to_string()),
            ConflictMode::Skip => SyncTreeAction::Skip("conflict skip".to_string()),
        }
    };
    SyncTreeDecision {
        action,
        decision_policy: DeltaPolicy::SizeOnly,
    }
}

fn decide_download_by_size(
    remote_size: u64,
    local_size: u64,
    mode: ConflictMode,
) -> SyncTreeDecision {
    let action = if remote_size == local_size {
        SyncTreeAction::Skip("identical size".to_string())
    } else {
        match mode {
            ConflictMode::Larger if remote_size > local_size => SyncTreeAction::Copy,
            ConflictMode::Larger => SyncTreeAction::Skip("local is larger".to_string()),
            ConflictMode::Newer => SyncTreeAction::Skip(NEWER_UNORDERED.to_string()),
            ConflictMode::Skip => SyncTreeAction::Skip("conflict skip".to_string()),
        }
    };
    SyncTreeDecision {
        action,
        decision_policy: DeltaPolicy::SizeOnly,
    }
}

fn decide_upload_by_mtime(
    local_size: u64,
    local_mtime: Option<&str>,
    remote_size: u64,
    remote_mtime: Option<&str>,
    mode: ConflictMode,
    requested_policy: DeltaPolicy,
    window: ModifyWindow,
) -> SyncTreeDecision {
    if let Some(ordering) = window.order_text(local_mtime, remote_mtime) {
        let action = match ordering {
            std::cmp::Ordering::Greater => SyncTreeAction::Copy,
            std::cmp::Ordering::Less => SyncTreeAction::Skip("remote is newer".to_string()),
            std::cmp::Ordering::Equal if local_size == remote_size => {
                SyncTreeAction::Skip("identical mtime and size".to_string())
            }
            std::cmp::Ordering::Equal => {
                return decide_upload_by_size(local_size, remote_size, mode)
            }
        };
        return SyncTreeDecision {
            action,
            decision_policy: if matches!(requested_policy, DeltaPolicy::Disabled) {
                DeltaPolicy::Disabled
            } else {
                DeltaPolicy::Mtime
            },
        };
    }

    // A backend that keeps no comparable time cannot say which copy is
    // newer: `newer` leaves the pair alone instead of letting the larger copy
    // win (a missing date on a backend that keeps dates does the same through
    // the size decision below, with its own reason).
    if matches!(mode, ConflictMode::Newer) && !window.compares_times() && local_size != remote_size
    {
        return SyncTreeDecision {
            action: SyncTreeAction::Skip(
                "the backend keeps no comparable time: cannot tell which copy is newer".to_string(),
            ),
            decision_policy: DeltaPolicy::SizeOnly,
        };
    }
    decide_upload_by_size(local_size, remote_size, mode)
}

fn decide_download_by_mtime(
    remote_size: u64,
    remote_mtime: Option<&str>,
    local_size: u64,
    local_mtime: Option<&str>,
    mode: ConflictMode,
    requested_policy: DeltaPolicy,
    window: ModifyWindow,
) -> SyncTreeDecision {
    if let Some(ordering) = window.order_text(remote_mtime, local_mtime) {
        let action = match ordering {
            std::cmp::Ordering::Greater => SyncTreeAction::Copy,
            std::cmp::Ordering::Less => SyncTreeAction::Skip("local is newer".to_string()),
            std::cmp::Ordering::Equal if remote_size == local_size => {
                SyncTreeAction::Skip("identical mtime and size".to_string())
            }
            std::cmp::Ordering::Equal => {
                return decide_download_by_size(remote_size, local_size, mode)
            }
        };
        return SyncTreeDecision {
            action,
            decision_policy: if matches!(requested_policy, DeltaPolicy::Disabled) {
                DeltaPolicy::Disabled
            } else {
                DeltaPolicy::Mtime
            },
        };
    }

    // A backend that keeps no comparable time cannot say which copy is
    // newer: `newer` leaves the pair alone instead of letting the larger copy
    // win (a missing date on a backend that keeps dates does the same through
    // the size decision below, with its own reason).
    if matches!(mode, ConflictMode::Newer) && !window.compares_times() && remote_size != local_size
    {
        return SyncTreeDecision {
            action: SyncTreeAction::Skip(
                "the backend keeps no comparable time: cannot tell which copy is newer".to_string(),
            ),
            decision_policy: DeltaPolicy::SizeOnly,
        };
    }
    decide_download_by_size(remote_size, local_size, mode)
}

fn decide_upload_by_hash(
    local: SyncFileMeta<'_>,
    remote: SyncFileMeta<'_>,
    mode: ConflictMode,
    requested_policy: DeltaPolicy,
    window: ModifyWindow,
) -> SyncTreeDecision {
    if let (Some(local_hash), Some(remote_hash)) = (local.hash, remote.hash) {
        if local_hash.eq_ignore_ascii_case(remote_hash) {
            return SyncTreeDecision {
                action: SyncTreeAction::Skip("identical hash".to_string()),
                decision_policy: DeltaPolicy::Hash,
            };
        }
    }

    decide_upload_by_mtime(
        local.size,
        local.mtime,
        remote.size,
        remote.mtime,
        mode,
        requested_policy,
        window,
    )
}

fn decide_download_by_hash(
    remote: SyncFileMeta<'_>,
    local: SyncFileMeta<'_>,
    mode: ConflictMode,
    requested_policy: DeltaPolicy,
    window: ModifyWindow,
) -> SyncTreeDecision {
    if let (Some(remote_hash), Some(local_hash)) = (remote.hash, local.hash) {
        if remote_hash.eq_ignore_ascii_case(local_hash) {
            return SyncTreeDecision {
                action: SyncTreeAction::Skip("identical hash".to_string()),
                decision_policy: DeltaPolicy::Hash,
            };
        }
    }

    decide_download_by_mtime(
        remote.size,
        remote.mtime,
        local.size,
        local.mtime,
        mode,
        requested_policy,
        window,
    )
}

fn remote_sha256_hex(entry: &crate::sync_core::RemoteEntry) -> Option<&str> {
    match (entry.checksum_alg.as_deref(), entry.checksum_hex.as_deref()) {
        (Some(alg), Some(hex)) if alg.eq_ignore_ascii_case("sha256") => Some(hex),
        _ => None,
    }
}

pub(crate) fn apply_sync_tree_outcome(
    report: &mut SyncReport,
    rel: &str,
    operation: &'static str,
    outcome: FileOutcome,
    decision_policy: DeltaPolicy,
    sink: &mut dyn SyncProgressSink,
) {
    // Counter match stays exhaustive so the compiler catches a missing
    // variant; delta accumulation uses a narrow if-let.
    match &outcome {
        FileOutcome::Uploaded { .. } => report.uploaded += 1,
        FileOutcome::Downloaded { .. } => report.downloaded += 1,
        FileOutcome::Deleted { ec_sidecar_status } => {
            report.deleted += 1;
            match ec_sidecar_status {
                Some(SyncEcSidecarDeleteStatus::Deleted) => report.ec_sidecar_deleted += 1,
                Some(SyncEcSidecarDeleteStatus::Failed(_)) => report.ec_sidecar_delete_failed += 1,
                Some(SyncEcSidecarDeleteStatus::Missing) | None => {}
            }
        }
        FileOutcome::Skipped { .. } => report.skipped += 1,
        FileOutcome::Failed { error } => {
            report.errors.push(SyncError {
                rel_path: rel.to_string(),
                operation,
                message: error.clone(),
                decision_policy,
            });
        }
    }

    if let FileOutcome::Uploaded {
        ec_status: Some(status),
        ..
    }
    | FileOutcome::Downloaded {
        ec_status: Some(status),
        ..
    } = &outcome
    {
        match status {
            SyncEcStatus::Generated => report.ec_generated += 1,
            SyncEcStatus::Verified => report.ec_verified += 1,
            SyncEcStatus::Repaired => report.ec_repaired += 1,
            SyncEcStatus::SkippedTooLarge => report.ec_skipped_too_large += 1,
            SyncEcStatus::SkippedLowBenefit => report.ec_skipped_low_benefit += 1,
            SyncEcStatus::GenerateFailed => report.ec_generate_failed += 1,
            SyncEcStatus::VerifyFailed => report.ec_verify_failed += 1,
            // EC not applicable to this file (no sidecar / no expected hash): not a failure.
            SyncEcStatus::MissingSidecar | SyncEcStatus::MissingExpectedHash => {}
        }
    }

    // Lazily initialise `delta_savings` on the first delta-using outcome so
    // the `None` discriminant keeps its "no file used the delta path"
    // meaning. Zero-byte savings would also be a valid populated state.
    if let FileOutcome::Uploaded {
        delta_stats: Some(s),
        ..
    }
    | FileOutcome::Downloaded {
        delta_stats: Some(s),
        ..
    } = &outcome
    {
        let summary = report.delta_savings.get_or_insert_with(Default::default);
        summary.files_using_delta = summary.files_using_delta.saturating_add(1);
        summary.total_bytes_sent = summary.total_bytes_sent.saturating_add(s.on_wire());
        summary.total_size = summary.total_size.saturating_add(s.total_size);
        // Effective speedup recomputed as total_size / total_bytes_sent.
        // An arithmetic mean of per-file ratios would over-weight tiny
        // fully-cached files and under-report the real traffic saved.
        summary.average_speedup = if summary.total_bytes_sent > 0 {
            Some(summary.total_size as f64 / summary.total_bytes_sent as f64)
        } else {
            None
        };

        // Per-file breakdown (PR-T03). Cap at DELTA_FILES_CAP so a
        // thousand-file run can't bloat the MCP response into the
        // megabyte range. Aggregates above keep counting past the cap;
        // `delta_files_truncated` surfaces the fact to the consumer.
        if report.delta_files.len() < DELTA_FILES_CAP {
            report.delta_files.push(DeltaFileEntry {
                path: rel.to_string(),
                bytes_sent: s.on_wire(),
                total_size: s.total_size,
                speedup: s.speedup,
            });
        } else {
            report.delta_files_truncated = true;
        }
    }

    sink.on_file_done(rel, &outcome);
}

async fn upload_sync_ec_sidecar(
    provider: &mut dyn StorageProvider,
    sidecar_remote_path: &str,
    sidecar_bytes: &[u8],
) -> Result<(), String> {
    let mut tmp = tempfile::NamedTempFile::new()
        .map_err(|e| format!("create AeroSync EC temp sidecar: {e}"))?;
    tmp.write_all(sidecar_bytes)
        .map_err(|e| format!("write AeroSync EC temp sidecar: {e}"))?;
    tmp.flush()
        .map_err(|e| format!("flush AeroSync EC temp sidecar: {e}"))?;
    let tmp_path = tmp.path().to_string_lossy().to_string();
    provider
        .upload(&tmp_path, sidecar_remote_path, None)
        .await
        .map_err(|e| e.to_string())
}

pub async fn delete_sync_error_correction_sidecar_after_remote_delete(
    provider: &mut dyn StorageProvider,
    remote_path: &str,
) -> SyncEcSidecarDeleteStatus {
    let sidecar_remote_path = sync_error_correction_sidecar_remote_path(remote_path);
    match provider.delete(&sidecar_remote_path).await {
        Ok(()) => {
            tracing::info!(
                "sync.ec: deleted sidecar for remote delete (sidecar={}, protected={})",
                sidecar_remote_path,
                remote_path
            );
            SyncEcSidecarDeleteStatus::Deleted
        }
        Err(ProviderError::NotFound(_)) => SyncEcSidecarDeleteStatus::Missing,
        Err(e) => {
            let message = e.to_string();
            tracing::warn!(
                "sync.ec: failed to delete sidecar for remote delete (sidecar={}, protected={}, error={})",
                sidecar_remote_path,
                remote_path,
                message
            );
            SyncEcSidecarDeleteStatus::Failed(message)
        }
    }
}

/// Download the sidecar to a temp file and return the handle WITHOUT reading it into
/// memory. The verify/repair path then streams it window by window
/// (`verify_repair_sync_file_streamed`), so a large file's sidecar (overhead% of it)
/// never has to be RAM-resident. The temp file is removed when the returned handle drops.
async fn download_sync_ec_sidecar(
    provider: &mut dyn StorageProvider,
    sidecar_remote_path: &str,
) -> Result<Option<tempfile::NamedTempFile>, String> {
    let tmp = tempfile::NamedTempFile::new()
        .map_err(|e| format!("create AeroSync EC temp download: {e}"))?;
    let tmp_path = tmp.path().to_string_lossy().to_string();
    match provider
        .download(sidecar_remote_path, &tmp_path, None)
        .await
    {
        Ok(()) => {
            // A genuine sidecar is smaller than the file it protects (overhead < 100% at every
            // level), so it cannot exceed the per-file cap by more than framing. Reject an oversize
            // sidecar from a malicious/buggy remote (defense against a remote serving a giant
            // .aerocorrect for a tiny file). The 2x headroom covers small-file floors where the
            // fixed parity-shard minimum makes a tiny file's sidecar exceed it. The check is on the
            // on-disk size; the file is never read into memory in full.
            const MAX_SIDECAR_BYTES: u64 = 2 * AEROSYNC_EC_MAX_FILE_SIZE;
            let meta = std::fs::metadata(tmp.path())
                .map_err(|e| format!("stat AeroSync EC temp download: {e}"))?;
            if meta.len() > MAX_SIDECAR_BYTES {
                return Err(format!(
                    "AeroSync EC sidecar too large: {} bytes (max {MAX_SIDECAR_BYTES})",
                    meta.len()
                ));
            }
            Ok(Some(tmp))
        }
        Err(ProviderError::NotFound(_)) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

async fn generate_sync_ec_after_upload(
    provider: &mut dyn StorageProvider,
    rel: &str,
    local_path: &str,
    remote_path: &str,
    options: &SyncErrorCorrectionOptions,
    local_access: Option<&crate::sync_core::access::LocalAccessScope>,
) -> Option<SyncEcStatus> {
    if !options.enabled() {
        return None;
    }
    // EC scratch/repair APIs do not yet carry a caller filesystem capability.
    // A restricted caller must never fall back to those unrestricted paths.
    if local_access.is_some() {
        return Some(SyncEcStatus::GenerateFailed);
    }

    let generated = match generate_sync_sidecar_for_file_capped(
        rel,
        Path::new(local_path),
        options.pct(),
        options.max_file_size(),
        options.max_overhead_pct(),
    ) {
        Ok(result) => result,
        Err(e) => {
            tracing::warn!(
                "sync.ec: failed to generate sidecar (rel={}, error={})",
                rel,
                e
            );
            return Some(SyncEcStatus::GenerateFailed);
        }
    };
    let sidecar = match generated {
        SyncEcGenerateResult::Generated(sidecar) => sidecar,
        SyncEcGenerateResult::SkippedTooLarge {
            file_size,
            max_file_size,
        } => {
            tracing::info!(
                "sync.ec: skipped sidecar generation for large file (rel={}, bytes={}, max={})",
                rel,
                file_size,
                max_file_size
            );
            return Some(SyncEcStatus::SkippedTooLarge);
        }
        SyncEcGenerateResult::SkippedLowBenefit {
            file_size,
            overhead_pct,
        } => {
            tracing::info!(
                "sync.ec: skipped sidecar generation, low benefit (rel={}, bytes={}, overhead_pct={}, max_overhead_pct={})",
                rel,
                file_size,
                overhead_pct,
                options.max_overhead_pct()
            );
            return Some(SyncEcStatus::SkippedLowBenefit);
        }
    };
    let sidecar_remote_path = sync_error_correction_sidecar_path(remote_path);
    match upload_sync_ec_sidecar(provider, &sidecar_remote_path, &sidecar.sidecar_bytes).await {
        Ok(()) => {
            // Structured generation telemetry (the design's "telemetry surfaces"): the
            // full sidecar geometry, so EC overhead/shape is observable per file.
            tracing::info!(
                "sync.ec: generated sidecar (rel={}, sidecar={}, file_size={}, sha256={}, shards={}, protected={}, overhead_pct={:.2}, avec_bytes={}, sidecar_bytes={})",
                rel,
                sidecar_remote_path,
                sidecar.file_size,
                hex::encode(sidecar.file_sha256),
                sidecar.shards,
                sidecar.bytes_protected,
                sidecar.overhead_pct,
                sidecar.avec_payload_len,
                sidecar.sidecar_len
            );
            Some(SyncEcStatus::Generated)
        }
        Err(e) => {
            tracing::warn!(
                "sync.ec: failed to upload sidecar (rel={}, sidecar={}, error={})",
                rel,
                sidecar_remote_path,
                e
            );
            Some(SyncEcStatus::GenerateFailed)
        }
    }
}

pub async fn generate_sync_error_correction_sidecar_after_upload(
    provider: &mut dyn StorageProvider,
    rel: &str,
    local_path: &str,
    remote_path: &str,
    pct: u32,
    max_overhead_pct: u32,
) -> SyncEcStatus {
    let options = SyncErrorCorrectionOptions {
        enabled: true,
        pct,
        max_file_size: AEROSYNC_EC_MAX_FILE_SIZE,
        max_overhead_pct,
    };
    generate_sync_ec_after_upload(provider, rel, local_path, remote_path, &options, None)
        .await
        .unwrap_or(SyncEcStatus::GenerateFailed)
}

#[allow(clippy::too_many_arguments)]
async fn verify_repair_sync_ec_after_download(
    provider: &mut dyn StorageProvider,
    rel: &str,
    local_path: &str,
    remote_path: &str,
    expected_sha256_hex: Option<&str>,
    options: &SyncErrorCorrectionOptions,
    local_access: Option<&crate::sync_core::access::LocalAccessScope>,
) -> Option<SyncEcStatus> {
    // The file of the download is in place, by whichever way it came.
    crate::providers::seen_local::landed(Path::new(local_path));
    if !options.enabled() {
        return None;
    }
    // EC scratch/repair APIs do not yet carry a caller filesystem capability.
    // A restricted caller must never fall back to those unrestricted paths.
    if local_access.is_some() {
        return Some(SyncEcStatus::VerifyFailed);
    }

    let Some(expected_sha256_hex) = expected_sha256_hex else {
        return Some(SyncEcStatus::MissingExpectedHash);
    };
    let expected_sha256 = match parse_sha256_hex(expected_sha256_hex) {
        Ok(hash) => hash,
        Err(e) => {
            tracing::warn!(
                "sync.ec: invalid expected SHA-256 (rel={}, error={})",
                rel,
                e
            );
            return Some(SyncEcStatus::VerifyFailed);
        }
    };
    let sidecar_remote_path = sync_error_correction_sidecar_path(remote_path);
    let sidecar_tmp = match download_sync_ec_sidecar(provider, &sidecar_remote_path).await {
        Ok(Some(tmp)) => tmp,
        Ok(None) => return Some(SyncEcStatus::MissingSidecar),
        Err(e) => {
            tracing::warn!(
                "sync.ec: failed to download sidecar (rel={}, sidecar={}, error={})",
                rel,
                sidecar_remote_path,
                e
            );
            return Some(SyncEcStatus::VerifyFailed);
        }
    };
    // The repair makes it the server's file again: one the user saved while the
    // sidecar was on its way is not damaged, and stays.
    if crate::providers::seen_local::check(Path::new(local_path)).is_err() {
        return Some(SyncEcStatus::VerifyFailed);
    }
    match verify_repair_sync_file_streamed(
        rel,
        &expected_sha256,
        Path::new(local_path),
        sidecar_tmp.path(),
    ) {
        Ok(SyncEcRepairResult::Verified) => Some(SyncEcStatus::Verified),
        Ok(SyncEcRepairResult::Repaired { recovered_shards }) => {
            tracing::warn!(
                "sync.ec: repaired downloaded file (rel={}, recovered_shards={})",
                rel,
                recovered_shards
            );
            crate::providers::seen_local::repaired(Path::new(local_path));
            Some(SyncEcStatus::Repaired)
        }
        Err(e) => {
            tracing::warn!(
                "sync.ec: verify/repair failed (rel={}, sidecar={}, error={})",
                rel,
                sidecar_remote_path,
                e
            );
            Some(SyncEcStatus::VerifyFailed)
        }
    }
}

/// The text of a failed transfer or delete: the operation, then the error.
/// A refusal for a changed target is kept as the provider worded it, with
/// nothing in front, so every reader of the text finds its marker where it
/// starts.
fn operation_failure(operation: &str, error: &dyn std::fmt::Display) -> String {
    let text = error.to_string();
    if crate::providers::types::is_target_changed_text(&text) {
        text
    } else {
        format!("{operation} failed: {text}")
    }
}

macro_rules! authorize_sync_io {
    ($scope:expr, $root:expr, $rel:expr) => {
        if let Err(error) = crate::sync_core::access::authorize($scope, $root, $rel) {
            return FileOutcome::Failed { error };
        }
    };
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn perform_upload(
    provider: &mut Box<dyn StorageProvider>,
    local_root: &str,
    remote_root: &str,
    transfer: SyncTransferSpec<'_>,
    dry_run: bool,
    sink: &mut dyn SyncProgressSink,
    delta_batch: &mut Option<Box<dyn DeltaBatch>>,
    error_correction: &SyncErrorCorrectionOptions,
) -> FileOutcome {
    authorize_sync_io!(transfer.local_access, local_root, transfer.rel);
    sink.on_file_start(
        transfer.rel,
        transfer.total,
        "upload",
        transfer.decision_policy,
    );
    if dry_run {
        return FileOutcome::Skipped {
            reason: "dry-run".to_string(),
        };
    }
    let local_path = join_clean(local_root, transfer.rel);
    let remote_path = join_clean_remote(remote_root, transfer.rel);
    authorize_sync_io!(transfer.local_access, local_root, transfer.rel);
    if let Err(error) = ensure_remote_parent(
        provider,
        &remote_path,
        transfer.local_access,
        local_root,
        transfer.rel,
    )
    .await
    {
        return FileOutcome::Failed { error };
    }

    authorize_sync_io!(transfer.local_access, local_root, transfer.rel);
    // P3-T01 W4.2: when a session-reuse batch is open, try it first.
    // The batch keeps a single SSH session alive across N files, so the
    // per-file cost drops to a channel-exec open. On used_delta the
    // file is done; on hard_error the security failure surfaces; on
    // fallback we drop through to the single-shot try_delta_transfer
    // path below, which is the same recovery the legacy code does.
    if matches!(transfer.requested_policy, DeltaPolicy::Delta) {
        if let Some(batch) = delta_batch.as_deref_mut() {
            authorize_sync_io!(transfer.local_access, local_root, transfer.rel);
            let local_path_buf = std::path::PathBuf::from(&local_path);
            let result = crate::delta_sync_rsync::try_delta_upload_with_batch(
                &mut **provider,
                batch,
                &local_path_buf,
                &remote_path,
                STOP_BY_DROP,
            )
            .await;
            if result.used_delta {
                tracing::info!(
                    "sync.delta: used batch path (direction=Upload, remote={})",
                    remote_path
                );
                let delta_stats = result.stats.as_ref().map(DeltaTransferStats::from_rsync);
                let ec_status = generate_sync_ec_after_upload(
                    provider.as_mut(),
                    transfer.rel,
                    &local_path,
                    &remote_path,
                    error_correction,
                    transfer.local_access,
                )
                .await;
                return FileOutcome::Uploaded {
                    bytes: transfer.total,
                    delta_stats,
                    fallback_reason: None,
                    ec_status,
                };
            }
            if let Some(msg) = result.hard_error {
                return FileOutcome::Failed {
                    error: format!("delta batch hard rejection: {msg}"),
                };
            }
            if let Some(reason) = result.fallback_reason {
                tracing::info!(
                    "sync.delta: batch fallback to single-shot/classic (direction=Upload, remote={remote_path}, reason={reason})",
                );
                // Fall through to the single-shot try_delta_transfer
                // block below, then classic provider.upload as the
                // final safety net.
            }
        }
    }

    // P1-T01: try the native delta wrapper before the classic provider path.
    // The wrapper gates eligibility internally (SFTP downcast + active SSH
    // handle + rsync availability). `None` means the session is not delta
    // eligible (non-SFTP provider, unusable auth/host-key state, no handle): fall
    // through silently to the classic upload. A `hard_error` (e.g. SSH
    // host-key mismatch) surfaces as `FileOutcome::Failed` without falling
    // back, so security failures never get masked by the classic path.
    if matches!(transfer.requested_policy, DeltaPolicy::Delta) {
        authorize_sync_io!(transfer.local_access, local_root, transfer.rel);
        let local_path_buf = std::path::PathBuf::from(&local_path);
        match crate::delta_sync_rsync::try_delta_transfer(
            &mut **provider,
            crate::delta_sync_rsync::SyncDirection::Upload,
            &local_path_buf,
            &remote_path,
            STOP_BY_DROP,
        )
        .await
        {
            Some(result) if result.used_delta => {
                tracing::info!(
                    "sync.delta: used delta path (direction=Upload, remote={})",
                    remote_path
                );
                let delta_stats = result.stats.as_ref().map(DeltaTransferStats::from_rsync);
                let ec_status = generate_sync_ec_after_upload(
                    provider.as_mut(),
                    transfer.rel,
                    &local_path,
                    &remote_path,
                    error_correction,
                    transfer.local_access,
                )
                .await;
                return FileOutcome::Uploaded {
                    bytes: transfer.total,
                    delta_stats,
                    fallback_reason: None,
                    ec_status,
                };
            }
            Some(result) if result.hard_error.is_some() => {
                let msg = result.hard_error.unwrap_or_default();
                return FileOutcome::Failed {
                    error: format!("delta hard rejection: {}", msg),
                };
            }
            Some(result) => {
                if let Some(reason) = result.fallback_reason {
                    tracing::info!(
                        "sync.delta: fallback to classic (direction=Upload, remote={}, reason={})",
                        remote_path,
                        reason
                    );
                    authorize_sync_io!(transfer.local_access, local_root, transfer.rel);
                    return match provider.upload(&local_path, &remote_path, None).await {
                        Ok(()) => {
                            let ec_status = generate_sync_ec_after_upload(
                                provider.as_mut(),
                                transfer.rel,
                                &local_path,
                                &remote_path,
                                error_correction,
                                transfer.local_access,
                            )
                            .await;
                            FileOutcome::Uploaded {
                                bytes: transfer.total,
                                delta_stats: None,
                                fallback_reason: Some(reason),
                                ec_status,
                            }
                        }
                        Err(e) => FileOutcome::Failed {
                            error: operation_failure("upload", &e),
                        },
                    };
                }
            }
            None => {}
        }
    }

    authorize_sync_io!(transfer.local_access, local_root, transfer.rel);
    match provider.upload(&local_path, &remote_path, None).await {
        Ok(()) => {
            let ec_status = generate_sync_ec_after_upload(
                provider.as_mut(),
                transfer.rel,
                &local_path,
                &remote_path,
                error_correction,
                transfer.local_access,
            )
            .await;
            FileOutcome::Uploaded {
                bytes: transfer.total,
                delta_stats: None,
                fallback_reason: None,
                ec_status,
            }
        }
        Err(e) => FileOutcome::Failed {
            error: operation_failure("upload", &e),
        },
    }
}

/// The sink of a run that also holds what its scan saw at the destination of
/// every file the server lists: a file saved while the run goes on is not
/// replaced (see [`crate::providers::seen_local`]). In a two-way run only the date
/// gives a file here the copy of the server when that one is the shorter
/// ([`decide_download`]), in every conflict mode. What is held for a file ends
/// when its download is done, repair included, not with the run: another
/// download of that file may replace what this one left, and nothing saved after.
pub(crate) struct ScannedLocalsSink<'a> {
    sink: &'a mut dyn SyncProgressSink,
    held: std::collections::HashMap<String, crate::providers::seen_local::Expectation>,
}

impl<'a> ScannedLocalsSink<'a> {
    pub(crate) fn new(
        sink: &'a mut dyn SyncProgressSink,
        local_root: &str,
        locals: &[crate::sync_core::LocalEntry],
        remotes: &[crate::sync_core::RemoteEntry],
        direction: SyncDirection,
    ) -> Self {
        use crate::providers::seen_local::{expect, ScannedLocals};
        let newer = matches!(direction, SyncDirection::Both);
        let seen = ScannedLocals::new(locals.iter().map(|entry| {
            let file = (entry.size, entry.mtime.as_deref());
            (entry.rel_path.as_str(), file)
        }));
        let held = remotes
            .iter()
            .filter(|remote| validate_relative_path(&remote.rel_path).is_ok())
            .map(|remote| {
                let local_path = join_clean(local_root, &remote.rel_path);
                let compared = seen.at(&remote.rel_path).taken_as_newer(newer);
                let expected = expect(Path::new(&local_path), compared);
                (remote.rel_path.clone(), expected)
            })
            .collect();
        Self { sink, held }
    }
}

impl SyncProgressSink for ScannedLocalsSink<'_> {
    fn on_phase(&mut self, phase: SyncPhase) {
        self.sink.on_phase(phase);
    }
    fn on_file_start(
        &mut self,
        rel: &str,
        total: u64,
        op: &'static str,
        decision_policy: DeltaPolicy,
    ) {
        self.sink.on_file_start(rel, total, op, decision_policy);
    }
    fn on_file_progress(&mut self, rel: &str, sent: u64, total: u64) {
        self.sink.on_file_progress(rel, sent, total);
    }
    fn on_file_done(&mut self, rel: &str, outcome: &FileOutcome) {
        if matches!(outcome, FileOutcome::Downloaded { .. }) {
            self.held.remove(rel);
        }
        self.sink.on_file_done(rel, outcome);
    }
}

// download_segments is a runtime-configuration parameter (set by the
// caller's segments preset), distinct from the transfer descriptor in
// SyncTransferSpec. Folding it into the spec would conflate runtime
// tunables with intrinsic transfer attributes (rel/total/policy), so
// the lint is suppressed here rather than refactored away.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn perform_download(
    provider: &mut Box<dyn StorageProvider>,
    local_root: &str,
    remote_root: &str,
    transfer: SyncTransferSpec<'_>,
    download_segments: u32,
    dry_run: bool,
    sink: &mut dyn SyncProgressSink,
    delta_batch: &mut Option<Box<dyn DeltaBatch>>,
    expected_sha256_hex: Option<&str>,
    error_correction: &SyncErrorCorrectionOptions,
) -> FileOutcome {
    authorize_sync_io!(transfer.local_access, local_root, transfer.rel);
    sink.on_file_start(
        transfer.rel,
        transfer.total,
        "download",
        transfer.decision_policy,
    );
    if dry_run {
        return FileOutcome::Skipped {
            reason: "dry-run".to_string(),
        };
    }
    // SEC (defense in depth): scan_remote_tree already rejects traversing
    // remote names, but validate again at the actual write sink so no present
    // or future producer can route a `..`-bearing rel_path into a local write
    // outside the sync target root.
    if let Err(reason) = validate_relative_path(transfer.rel) {
        return FileOutcome::Failed {
            error: format!("unsafe relative path rejected: {}", reason),
        };
    }
    let remote_path = join_clean_remote(remote_root, transfer.rel);
    let local_path = join_clean(local_root, transfer.rel);
    authorize_sync_io!(transfer.local_access, local_root, transfer.rel);
    if let Some(parent) = Path::new(&local_path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // The run stated what its scan saw there ([`ScannedLocalsSink`]).
    if let Err(kept) = crate::providers::seen_local::check(Path::new(&local_path)) {
        return FileOutcome::Failed {
            error: kept.to_string(),
        };
    }

    authorize_sync_io!(transfer.local_access, local_root, transfer.rel);
    // A delta download that fell back may owe the classic download the remote
    // xattrs and ACL. The single-shot attempt's record replaces the batch's
    // unless it cannot bind them and the batch's can (both carry the same
    // policy).
    let mut owed_metadata = None;
    // P3-T01 W4.2: same batch-first routing as perform_upload, direction=Download.
    if matches!(transfer.requested_policy, DeltaPolicy::Delta) {
        if let Some(batch) = delta_batch.as_deref_mut() {
            authorize_sync_io!(transfer.local_access, local_root, transfer.rel);
            let local_path_buf = std::path::PathBuf::from(&local_path);
            let result = crate::delta_sync_rsync::try_delta_download_with_batch(
                &mut **provider,
                batch,
                &local_path_buf,
                &remote_path,
                STOP_BY_DROP,
            )
            .await;
            if result.used_delta {
                tracing::info!(
                    "sync.delta: used batch path (direction=Download, remote={})",
                    remote_path
                );
                let delta_stats = result.stats.as_ref().map(DeltaTransferStats::from_rsync);
                let ec_status = verify_repair_sync_ec_after_download(
                    provider.as_mut(),
                    transfer.rel,
                    &local_path,
                    &remote_path,
                    expected_sha256_hex,
                    error_correction,
                    transfer.local_access,
                )
                .await;
                return FileOutcome::Downloaded {
                    bytes: transfer.total,
                    delta_stats,
                    fallback_reason: None,
                    ec_status,
                };
            }
            if let Some(msg) = result.hard_error {
                return FileOutcome::Failed {
                    error: format!("delta batch hard rejection: {msg}"),
                };
            }
            owed_metadata = result.fallback_metadata.clone();
            if let Some(reason) = result.fallback_reason {
                tracing::info!(
                    "sync.delta: batch fallback to single-shot/classic (direction=Download, remote={remote_path}, reason={reason})",
                );
            }
        }
    }

    // P1-T01: see `perform_upload` above. Same contract, direction=Download.
    if matches!(transfer.requested_policy, DeltaPolicy::Delta) {
        authorize_sync_io!(transfer.local_access, local_root, transfer.rel);
        let local_path_buf = std::path::PathBuf::from(&local_path);
        match crate::delta_sync_rsync::try_delta_transfer(
            &mut **provider,
            crate::delta_sync_rsync::SyncDirection::Download,
            &local_path_buf,
            &remote_path,
            STOP_BY_DROP,
        )
        .await
        {
            Some(result) if result.used_delta => {
                tracing::info!(
                    "sync.delta: used delta path (direction=Download, remote={})",
                    remote_path
                );
                let delta_stats = result.stats.as_ref().map(DeltaTransferStats::from_rsync);
                let ec_status = verify_repair_sync_ec_after_download(
                    provider.as_mut(),
                    transfer.rel,
                    &local_path,
                    &remote_path,
                    expected_sha256_hex,
                    error_correction,
                    transfer.local_access,
                )
                .await;
                return FileOutcome::Downloaded {
                    bytes: transfer.total,
                    delta_stats,
                    fallback_reason: None,
                    ec_status,
                };
            }
            Some(result) if result.hard_error.is_some() => {
                let msg = result.hard_error.unwrap_or_default();
                return FileOutcome::Failed {
                    error: format!("delta hard rejection: {}", msg),
                };
            }
            Some(result) => {
                if let Some(owed) = result.fallback_metadata.clone() {
                    let binds_less = !owed.can_bind()
                        && owed_metadata
                            .as_ref()
                            .is_some_and(|earlier| earlier.can_bind());
                    if !binds_less {
                        owed_metadata = Some(owed);
                    }
                }
                if let Some(reason) = result.fallback_reason {
                    tracing::info!(
                        "sync.delta: fallback to classic (direction=Download, remote={}, reason={})",
                        remote_path,
                        reason
                    );
                    authorize_sync_io!(transfer.local_access, local_root, transfer.rel);
                    let stage = match open_sync_stage(owed_metadata.as_ref(), &local_path).await {
                        Ok(stage) => stage,
                        Err(error) => return FileOutcome::Failed { error },
                    };
                    let write_path = stage_write_path(stage.as_ref(), &local_path);
                    return match sync_download_transfer(
                        provider.as_mut(),
                        &remote_path,
                        &write_path,
                        transfer.total,
                        download_segments,
                        transfer.local_access,
                        local_root,
                        transfer.rel,
                    )
                    .await
                    {
                        Ok(()) => {
                            authorize_sync_io!(transfer.local_access, local_root, transfer.rel);
                            if let Some(stage) = stage {
                                if let Err(error) =
                                    commit_sync_stage(&mut **provider, stage, &remote_path).await
                                {
                                    return FileOutcome::Failed { error };
                                }
                            }
                            let ec_status = verify_repair_sync_ec_after_download(
                                provider.as_mut(),
                                transfer.rel,
                                &local_path,
                                &remote_path,
                                expected_sha256_hex,
                                error_correction,
                                transfer.local_access,
                            )
                            .await;
                            FileOutcome::Downloaded {
                                bytes: transfer.total,
                                delta_stats: None,
                                fallback_reason: Some(reason),
                                ec_status,
                            }
                        }
                        Err(e) => FileOutcome::Failed {
                            error: operation_failure("download", &e),
                        },
                    };
                }
            }
            None => {}
        }
    }

    let stage = match open_sync_stage(owed_metadata.as_ref(), &local_path).await {
        Ok(stage) => stage,
        Err(error) => return FileOutcome::Failed { error },
    };
    let write_path = stage_write_path(stage.as_ref(), &local_path);
    match sync_download_transfer(
        provider.as_mut(),
        &remote_path,
        &write_path,
        transfer.total,
        download_segments,
        transfer.local_access,
        local_root,
        transfer.rel,
    )
    .await
    {
        Ok(()) => {
            authorize_sync_io!(transfer.local_access, local_root, transfer.rel);
            if let Some(stage) = stage {
                if let Err(error) = commit_sync_stage(&mut **provider, stage, &remote_path).await {
                    return FileOutcome::Failed { error };
                }
            }
            let ec_status = verify_repair_sync_ec_after_download(
                provider.as_mut(),
                transfer.rel,
                &local_path,
                &remote_path,
                expected_sha256_hex,
                error_correction,
                transfer.local_access,
            )
            .await;
            FileOutcome::Downloaded {
                bytes: transfer.total,
                delta_stats: None,
                fallback_reason: None,
                ec_status,
            }
        }
        Err(e) => FileOutcome::Failed {
            error: operation_failure("download", &e),
        },
    }
}

/// The stage a classic sync download writes when a fallen-back delta
/// download owes the file its remote metadata
/// ([`crate::delta_sync_rsync::ClassicFallbackStage`]); `Ok(None)` when
/// nothing is owed and the download writes `local_path` directly.
async fn open_sync_stage(
    owed: Option<&std::sync::Arc<dyn crate::delta_transport::ClassicFallbackMetadata>>,
    local_path: &str,
) -> Result<Option<crate::delta_sync_rsync::ClassicFallbackStage>, String> {
    crate::delta_sync_rsync::ClassicFallbackStage::open(owed, Path::new(local_path))
        .await
        .map_err(|e| operation_failure("download", &e))
}

/// Where the classic download writes: the stage, or the target itself.
fn stage_write_path(
    stage: Option<&crate::delta_sync_rsync::ClassicFallbackStage>,
    local_path: &str,
) -> String {
    stage.map_or_else(
        || local_path.to_string(),
        |stage| stage.path().to_string_lossy().into_owned(),
    )
}

/// Bind the owed metadata to the staged download in a fresh native session,
/// then publish it over the local file. A soft loss is logged; a refusal
/// fails the file and keeps the old local file, as the native commit would
/// have. A bind whose fresh session was refused its pinned login fails as the
/// delta hard rejection it is, so the run stops there as it does for any
/// refused delta login (`delta_login_refusal` in `transfer_dag_sync`): no
/// later transfer, rename or delete runs on a server that refused the login.
pub(crate) async fn commit_sync_stage(
    provider: &mut dyn StorageProvider,
    stage: crate::delta_sync_rsync::ClassicFallbackStage,
    remote_path: &str,
) -> Result<(), String> {
    let path = crate::delta_sync_rsync::delta_path(provider, remote_path);
    let warnings = stage.commit(&path).await.map_err(|e| {
        if crate::rsync_over_ssh::is_login_refusal(&e) {
            format!("delta hard rejection: {e}")
        } else {
            operation_failure("download", &e)
        }
    })?;
    for warning in warnings {
        tracing::warn!("sync.delta: {warning} (remote={remote_path})");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn sync_download_transfer(
    provider: &mut dyn StorageProvider,
    remote_path: &str,
    local_path: &str,
    file_size: u64,
    download_segments: u32,
    local_access: Option<&crate::sync_core::access::LocalAccessScope>,
    local_root: &str,
    rel: &str,
) -> Result<(), String> {
    crate::sync_core::access::authorize(local_access, local_root, rel)?;
    if download_segments > 1
        && provider.transfer_executor_kind() != ProviderTransferExecutorKind::FtpConnectionPool
    {
        if let Some(segments) =
            crate::provider_transfer_executor::provider_segmented_download_eligible(
                provider,
                file_size,
                download_segments,
                download_segments as usize,
                crate::provider_transfer_executor::SegmentCutoff::Default,
            )
        {
            tracing::info!(
                "sync.download: segmented range path (remote={}, bytes={}, segments={})",
                remote_path,
                file_size,
                segments
            );
            match crate::provider_transfer_executor::run_provider_segmented_download(
                provider,
                remote_path,
                local_path,
                file_size,
                segments,
                None,
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            {
                Ok(()) => return Ok(()),
                Err(e) => {
                    e.report_fallback();
                    tracing::warn!(
                        "sync.download: segmented range path failed, falling back to single-stream (remote={}, error={})",
                        remote_path,
                        e
                    );
                }
            }
        }
    }

    crate::sync_core::access::authorize(local_access, local_root, rel)?;
    provider
        .download_checked(
            remote_path,
            local_path,
            (file_size > 0).then_some(file_size),
            None,
        )
        .await
        .map_err(|e| e.to_string())
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn perform_remote_delete(
    provider: &mut Box<dyn StorageProvider>,
    local_root: &str,
    local_access: Option<&crate::sync_core::access::LocalAccessScope>,
    remote_root: &str,
    rel: &str,
    decision_policy: DeltaPolicy,
    dry_run: bool,
    sink: &mut dyn SyncProgressSink,
    error_correction: &SyncErrorCorrectionOptions,
) -> FileOutcome {
    authorize_sync_io!(local_access, local_root, rel);
    sink.on_file_start(rel, 0, "delete_remote", decision_policy);
    if dry_run {
        return FileOutcome::Skipped {
            reason: "dry-run".to_string(),
        };
    }
    let remote_path = join_clean_remote(remote_root, rel);
    authorize_sync_io!(local_access, local_root, rel);
    match provider.delete(&remote_path).await {
        Ok(()) => {
            let ec_sidecar_status = if error_correction.enabled() {
                Some(
                    delete_sync_error_correction_sidecar_after_remote_delete(
                        provider.as_mut(),
                        &remote_path,
                    )
                    .await,
                )
            } else {
                None
            };
            FileOutcome::Deleted { ec_sidecar_status }
        }
        Err(e) => FileOutcome::Failed {
            error: operation_failure("delete", &e),
        },
    }
}

/// `seen` is what the scan recorded at `rel`: the deletes run after every
/// transfer, and a file saved since is kept.
pub(crate) fn perform_local_delete(
    local_root: &str,
    local_access: Option<&crate::sync_core::access::LocalAccessScope>,
    rel: &str,
    seen: crate::providers::seen_local::SeenLocal,
    decision_policy: DeltaPolicy,
    dry_run: bool,
    sink: &mut dyn SyncProgressSink,
) -> FileOutcome {
    authorize_sync_io!(local_access, local_root, rel);
    sink.on_file_start(rel, 0, "delete_local", decision_policy);
    if dry_run {
        return FileOutcome::Skipped {
            reason: "dry-run".to_string(),
        };
    }
    let path = join_clean(local_root, rel);
    authorize_sync_io!(local_access, local_root, rel);
    if let Err(kept) = crate::providers::seen_local::unchanged(Path::new(&path), seen.into()) {
        return FileOutcome::Failed {
            error: kept.to_string(),
        };
    }
    match std::fs::remove_file(&path) {
        Ok(()) => FileOutcome::Deleted {
            ec_sidecar_status: None,
        },
        Err(e) => FileOutcome::Failed {
            error: operation_failure("delete", &e),
        },
    }
}

async fn ensure_remote_parent(
    provider: &mut Box<dyn StorageProvider>,
    remote_path: &str,
    local_access: Option<&crate::sync_core::access::LocalAccessScope>,
    local_root: &str,
    rel: &str,
) -> Result<(), String> {
    if let Some(idx) = remote_path.rfind('/') {
        for path in remote_dir_chain(&remote_path[..idx]) {
            crate::sync_core::access::authorize(local_access, local_root, rel)?;
            // Parent creation remains best effort; the transfer reports real I/O errors.
            let _ = provider.mkdir(&path).await;
        }
    }
    Ok(())
}

pub(crate) fn remote_dir_chain(dir: &str) -> Vec<String> {
    let trimmed = dir.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "/" {
        return Vec::new();
    }

    let leading_slash = trimmed.starts_with('/');
    let mut accumulated = String::new();
    let mut chain = Vec::new();

    for part in trimmed.split('/') {
        if part.is_empty() {
            continue;
        }
        if leading_slash || !accumulated.is_empty() {
            accumulated.push('/');
        }
        accumulated.push_str(part);
        chain.push(accumulated.clone());
    }

    chain
}

fn mkdir_error_is_idempotent(err: &ProviderError) -> bool {
    match err {
        ProviderError::AlreadyExists(_) => true,
        ProviderError::ServerError(msg) | ProviderError::Other(msg) => {
            let lower = msg.to_ascii_lowercase();
            lower.contains("already exists")
                || lower.contains("file exists")
                || lower.contains("eexist")
                || lower.contains("550")
        }
        _ => false,
    }
}

/// Restricted remote-parent preparation rechecks after each awaited mkdir.
pub(crate) async fn ensure_remote_dir_scoped(
    provider: &mut dyn StorageProvider,
    dir: &str,
    scope: Option<&crate::sync_core::access::LocalAccessScope>,
    local_root: &str,
) -> Result<(), String> {
    if scope.is_none() {
        ensure_remote_dir(provider, dir).await;
        return Ok(());
    }
    for path in remote_dir_chain(dir) {
        crate::sync_core::access::authorize(scope, local_root, "")?;
        let _ = provider.mkdir(&path).await;
    }
    Ok(())
}

pub(crate) async fn ensure_remote_dir<P: StorageProvider + ?Sized>(provider: &mut P, dir: &str) {
    // Walk the parent chain top-down. A failure on an intermediate level
    // (e.g. mkdir on `/mnt` denied because the user has no write access on
    // the SFTP root) must NOT short-circuit the chain: the leaf mkdir may
    // still succeed if the caller is authorized only on the target subtree.
    // Any genuine permission/path error will surface naturally on the
    // following `provider.upload`/`download` call. Idempotent errors (the
    // directory already exists) are silently absorbed at every level.
    for path in remote_dir_chain(dir) {
        match provider.mkdir(&path).await {
            Ok(()) => {}
            Err(err) if mkdir_error_is_idempotent(&err) => {}
            Err(err) => {
                tracing::debug!(
                    "ensure_remote_dir: non-idempotent mkdir error on '{}': {}; continuing chain",
                    path,
                    err
                );
            }
        }
    }
}

pub(crate) fn join_clean(root: &str, rel: &str) -> String {
    let rel = rel.trim_start_matches('/');
    if root.is_empty() {
        rel.to_string()
    } else if root.ends_with('/') || (cfg!(windows) && root.ends_with('\\')) {
        format!("{}{}", root, rel)
    } else {
        format!("{}/{}", root, rel)
    }
}

fn join_clean_remote(root: &str, rel: &str) -> String {
    let rel = rel.trim_start_matches('/');
    if root.is_empty() || root == "/" {
        format!("/{}", rel)
    } else if root.ends_with('/') {
        format!("{}{}", root, rel)
    } else {
        format!("{}/{}", root, rel)
    }
}

// ============ Sync Index (cache for faster subsequent syncs) ============

/// Snapshot of a file's state at the time of last successful sync
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncIndexEntry {
    pub size: u64,
    pub modified: Option<DateTime<Utc>>,
    pub is_dir: bool,
    /// When AeroFTP finished uploading this file. A provider that cannot keep a
    /// file's date stamps the upload's time on it, and this is what says that
    /// stamp is ours. None for a download, and for an older index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uploaded_at: Option<DateTime<Utc>>,
}

/// Marks an upload that never settled. Matching current metadata must not
/// bypass this baseline: the remote may contain an older or torn send.
pub(crate) const UNSETTLED_BASELINE: DateTime<Utc> = DateTime::<Utc>::UNIX_EPOCH;

/// Current `SyncIndex` schema version.
///
/// **2 (G111)**: the `files` keys are relative paths written with `/` on every
/// platform. A version 1 index written on Windows keys its entries with the
/// native separator instead; [`load_sync_index`] rewrites those on read.
pub const SYNC_INDEX_VERSION: u32 = 2;

/// Normalize a relative path so it can be compared against a remote listing.
///
/// Every remote scanner builds its keys by joining names with `/`, so a local
/// key has to use `/` as well or the two sides never meet: the same file shows
/// up once under each spelling and reads as missing from both.
///
/// The replacement targets [`std::path::MAIN_SEPARATOR`] rather than a literal
/// backslash **on purpose**. On Unix a backslash is a legal character in a file
/// name, so rewriting it there would corrupt the key and break the very match
/// this function exists to guarantee; on Windows `MAIN_SEPARATOR` *is* the
/// backslash, so the behaviour is the one the other scanners already have.
pub fn normalize_relative_key(key: &str) -> String {
    key.replace(std::path::MAIN_SEPARATOR, "/")
}

/// Bring an index loaded from disk up to [`SYNC_INDEX_VERSION`].
///
/// G111: before version 2 the AeroCloud scanner keyed the index with the
/// platform separator, so a Windows index holds `sub\b.txt` where the scanner
/// now emits `sub/b.txt`. Left alone, the first cycle after the upgrade would
/// find no baseline for any nested file and treat a whole synced tree as new,
/// which is also the shape the delete-safety gate is there to notice.
///
/// Rewriting the keys on read is idempotent and a no-op on Unix, where
/// `MAIN_SEPARATOR` is already `/`.
///
/// **A collision keeps the key, and the entry already spelled with `/`.** An
/// index written before the fix can hold a baseline under *both* spellings of
/// one nested file: the comparison produced two entries for it (`sub\b.txt`
/// local-only, `sub/b.txt` remote-only) and `save_post_sync_index` recorded one
/// for each. Normalizing maps them onto the same key, so one has to win, and
/// the winner has to be chosen by a rule, not by `HashMap` iteration order,
/// which is not stable across processes.
///
/// The key must survive. Dropping it is not a one-cycle cost: identical files
/// never reach the comparisons, and `save_post_sync_index` only applies the
/// comparisons to the carried-forward index, so a dropped key is not rebuilt
/// while the file stays unchanged on both sides. Meanwhile `previously_synced`
/// is false for it, and a later one-sided delete is read as a new file and
/// copied back instead of being propagated.
///
/// The entry that wins is the one whose key was already `/`. It was recorded
/// from the remote listing of the real object at that path: a `Download` or a
/// `Skip` of the remote-only comparison, both of which take the remote info.
/// The `\` entry was recorded from the local side and describes either the file
/// a download then overwrote, or an upload that went to a remote object named
/// with a literal backslash rather than to this path. Note that the contents of
/// an entry only feed change detection (a stale one yields at worst a
/// `LocalNewer`, `RemoteNewer` or `Conflict`, never a delete); whether a delete
/// is propagated depends only on the key being present. If no colliding key is
/// already in `/` form, the lexicographically smallest original key wins, which
/// is arbitrary but stable.
///
/// **A rewritten key is kept but not trusted.** Its entry says the file was
/// synced under the `\` spelling, and on a Unix server that is a different
/// object: the pre-fix upload of `sub\b.txt` created a remote file with a
/// literal backslash in its name, and the next cycles matched it by that name.
/// No object ever stood at `sub/b.txt`. Read as a baseline for `sub/b.txt`,
/// such a key makes the real nested file local-only *and* previously synced,
/// which is the exact shape of a remote delete: the first cycle after the
/// upgrade would delete the user's file. So every key the rewrite changed goes
/// into `unverified_keys` and is compared as if it were absent: a one-sided
/// file is uploaded or downloaded instead of deleted, and a file present on
/// both sides is compared on its own metadata. The key itself stays in the
/// index, so an identical file (which never reaches the comparisons) keeps its
/// baseline, and the next save writes the current version, after which the
/// key is an ordinary one. A key whose winner was already spelled with `/` is
/// not rewritten and stays trusted.
///
/// **Residual, stated rather than hidden**: a stored key cannot say whether its
/// backslash was a separator or a literal character in a file name (legal on a
/// Unix server). On Windows the rewrite treats it as a separator, which is right
/// for every key this scanner wrote and wrong for a remote name that really
/// contained one. Such a name loses its own baseline to its normalized twin.
fn migrate_sync_index(index: &mut SyncIndex) {
    if index.version >= SYNC_INDEX_VERSION {
        return;
    }
    // normalized key -> (original key, entry) of the current winner
    let mut migrated: HashMap<String, (String, SyncIndexEntry)> =
        HashMap::with_capacity(index.files.len());
    let mut collisions = 0usize;
    for (key, entry) in std::mem::take(&mut index.files) {
        let normalized = normalize_relative_key(&key);
        match migrated.get(&normalized) {
            None => {
                migrated.insert(normalized, (key, entry));
            }
            Some((held, _)) => {
                collisions += 1;
                let rank = |k: &str| (k != normalized, k.to_string());
                if rank(&key) < rank(held) {
                    migrated.insert(normalized, (key, entry));
                }
            }
        }
    }
    if collisions > 0 {
        tracing::warn!(
            "sync index migration: {} baseline(s) were stored under more than one spelling of \
             the same path; kept the one already written with `/`",
            collisions
        );
    }
    let mut unverified = std::collections::HashSet::new();
    index.files = migrated
        .into_iter()
        .map(|(normalized, (original, entry))| {
            if original != normalized {
                unverified.insert(normalized.clone());
            }
            (normalized, entry)
        })
        .collect();
    index.unverified_keys = unverified;
    index.version = SYNC_INDEX_VERSION;
}

/// Proof of a stabilized AeroCloud transfer, separate from comparison bookkeeping.
/// The exact local key is the map key; remote identity and destination side cannot be borrowed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudTransferReceipt {
    pub scope: String,
    pub remote_key: String,
    pub destination_side: CompareDirection,
    pub destination: SyncIndexEntry,
    /// The destination time was read as a UTC instant for every provider:
    /// true for every receipt minted since FileLu times are read as US
    /// Eastern, false (the default) for one saved before. Only a false FileLu
    /// upload receipt may hold the old reading of FileLu's time, so only such
    /// a receipt may match through that reading.
    #[serde(default)]
    pub utc_remote_time: bool,
}

/// Verified LIST-to-STAT clock conversion, never evidence of a transfer.
/// Reusable only for the same connection scope and exact listed file snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudRemoteObservation {
    pub scope: String,
    pub listed: FileInfo,
    pub logical: FileInfo,
    pub local_key: String,
    pub local: SyncIndexEntry,
}

/// Persistent index storing the state of files after a successful sync.
/// Used to detect true conflicts (both sides changed since last sync)
/// and to skip unchanged files for faster re-scans.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncIndex {
    /// Version for future migrations
    pub version: u32,
    /// When this index was last updated
    pub last_sync: DateTime<Utc>,
    /// Local root path at time of sync
    pub local_path: String,
    /// Remote root path at time of sync
    pub remote_path: String,
    /// The saved profile this index belongs to; see [`history_serves`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    /// The target (protocol, endpoint, account, root, namespace options,
    /// overlay) whose run published this index, as a digest; see
    /// [`bind_index_to_target`]. A profile edited to another target keeps its
    /// id and its path pair, so neither tells the old server's history from
    /// the new one's. Only a page save records it; an AeroCloud save, whose
    /// deletions rest on its own receipts, and every older index record none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_identity: Option<String>,
    /// The folder an old-preset Jianguoyun profile opened, as its `dav`
    /// probe settled it, for the AeroCloud run that published this index;
    /// see [`history_serves_dav_folder`]. None for any other profile, and on
    /// an index written before it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dav_folder: Option<String>,
    /// The AeroCloud setup whose clean full cycle published this index
    /// ([`crate::cloud_config::CloudConfig::setup_id`]). An index of another
    /// setup is history only; see [`bind_index_to_setup`]. None on an index
    /// written before setups were recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_id: Option<String>,
    /// Keys an earlier setup recorded and this one has not seen equal on both
    /// sides, nor transferred: history for change detection, no authority for
    /// a deletion. Persisted, or a restart would trust them, by where the file
    /// keeps their entries ([`WithheldHistory`]); AeroCloud's load adds them to
    /// `history_only_keys` ([`bind_index_to_setup`]).
    #[serde(skip)]
    pub withheld_keys: std::collections::HashSet<String>,
    /// File states at time of last sync (key = relative_path)
    pub files: HashMap<String, SyncIndexEntry>,
    /// Remote spelling of a key whose sides differ. Empty when every saved
    /// path used one spelling, and on indexes written before pairing.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub remote_spellings: HashMap<String, String>,
    /// Only AeroCloud transfers mint these proofs. Old indices and foreground
    /// saves default to none; Skip/Identical bookkeeping is never evidence.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub cloud_receipts: HashMap<String, CloudTransferReceipt>,
    /// Background metadata cache; legacy/foreground saves default to empty.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub cloud_remote_metadata: HashMap<String, CloudRemoteObservation>,
    /// Keys the version 2 migration rewrote from the native separator, whose
    /// presence does not prove the file was synced **at that path**. Never
    /// persisted: it is rebuilt on every load that migrates, and a save writes
    /// the current version, after which there is nothing left to rewrite. See
    /// [`migrate_sync_index`].
    #[serde(skip)]
    pub unverified_keys: std::collections::HashSet<String>,
    /// Paths an interrupted sync intent still fences, or every baseline when
    /// the fence storage could not be read. These are in `unverified_keys`
    /// too; kept apart because only they, while still unverified, hold an
    /// equal pair as a visible conflict, which a key the migration rewrote
    /// must not. Never persisted: the intent store is read on every load.
    /// See [`fence_index`].
    #[serde(skip)]
    pub pending_recovery_keys: std::collections::HashSet<String>,
    /// Observed active intent token for each path in `pending_recovery_keys`
    /// (`path -> intents.token`), carried into `FileComparison.recovery_fence_tokens`
    /// so publication retires only the exact fence generation observed at
    /// compare time (7Aa1QT, 7Aa1RE). Never persisted.
    #[serde(skip)]
    pub pending_recovery_tokens: HashMap<String, String>,
    /// Keys of an index that records no target (written before targets were
    /// recorded, or by AeroCloud): history for change detection, never
    /// authority for a deletion. A key here still feeds the comparison of
    /// its pair, but is never `previously_synced`, so a file on one side
    /// only is copied, not deleted. Never persisted: set on every load that
    /// binds an index to a target ([`bind_index_to_target`]).
    #[serde(skip)]
    pub history_only_keys: std::collections::HashSet<String>,
    /// The intent clock when this index was read
    /// ([`load_index_with_intents_in`]): a save of it is refused when a path
    /// it still holds was retired by another publisher after that read, also
    /// for a publisher with no token ([`refuse_a_stale_publication`]). It
    /// crosses IPC so the page's save carries it back; never written to disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_seq: Option<i64>,
    /// `last_sync` of the stored index this one was read from; None when
    /// nothing was stored. An index rebuilt after the read keeps it, with a
    /// `last_sync` of its own: what tells whether another run published since
    /// ([`sync_index_is_as_read`]) is the file, not the rebuilt history.
    #[serde(skip)]
    pub stored_date: Option<DateTime<Utc>>,
}

impl SyncIndex {
    #[allow(dead_code)]
    pub fn new(local_path: String, remote_path: String) -> Self {
        Self {
            version: SYNC_INDEX_VERSION,
            last_sync: Utc::now(),
            local_path,
            remote_path,
            profile_id: None,
            files: HashMap::new(),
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
        }
    }

    /// Whether this is the history that was stored, not one rebuilt after the
    /// read (another profile, another `dav` folder, only pending intents).
    pub(crate) fn is_the_stored_history(&self) -> bool {
        self.stored_date == Some(self.last_sync)
    }
}

/// Where an old-preset Jianguoyun profile (one the `dav` probe applies to,
/// `jianguoyun_dav_folder::needs_probe`) opens for one AeroCloud run: the
/// folder its settled answer opens, and the one it opened before the probe
/// existed (the account root).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavFolderTarget {
    pub opened: String,
    pub before_probe: String,
}

/// Whether a history whose run opened `recorded` (its
/// [`SyncIndex::dav_folder`]) may be the baseline of a run that opens
/// `current`. The saved `dav` answer moves the folder such a profile opens
/// between the account root and the real `dav` folder under the same
/// configured paths and profile id, so a history serves only the folder it
/// was made in: one recorded serves that folder, one written before the
/// folder was recorded serves the folder the profile opened then. A run of
/// any other profile (`current` None) is served as before, except by a
/// history a probed run made.
pub fn history_serves_dav_folder(
    recorded: Option<&str>,
    current: Option<&DavFolderTarget>,
) -> bool {
    match (recorded, current) {
        (Some(recorded), Some(current)) => recorded == current.opened,
        (None, Some(current)) => current.opened == current.before_probe,
        (Some(_), None) => false,
        (None, None) => true,
    }
}

/// [`recovery_only_view`] for a history [`history_serves_dav_folder`] refuses:
/// the baseline of another folder is never compared with this one's
/// listing, while an interrupted intent pending on the pair stays fenced.
pub fn bind_index_to_dav_folder(
    index: Option<SyncIndex>,
    current: Option<&DavFolderTarget>,
) -> Option<SyncIndex> {
    let index = index?;
    if history_serves_dav_folder(index.dav_folder.as_deref(), current) {
        return Some(index);
    }
    // No path: a configured folder can carry a secret (review on #1712).
    tracing::info!("a sync index made in another Jianguoyun folder: compared without history");
    // The comparison history is dropped, but the read point it was loaded
    // at stays (review on #1712): with no recovery pending,
    // `recovery_only_view` keeps nothing, and a publication rebuilt without
    // `read_seq` would skip the check that refuses a path retired after this
    // load. Only this AeroCloud rebind keeps it; other callers are unchanged.
    let (read_seq, stored_date) = (index.read_seq, index.stored_date);
    let (local_path, remote_path) = (index.local_path.clone(), index.remote_path.clone());
    let profile_id = index.profile_id.clone();
    recovery_only_view(index).or_else(|| {
        read_seq.map(|read_seq| {
            let mut kept = SyncIndex::new(local_path, remote_path);
            kept.profile_id = profile_id;
            kept.read_seq = Some(read_seq);
            kept.stored_date = stored_date;
            kept
        })
    })
}

#[cfg(test)]
thread_local! {
    /// Test seam: makes the next directory sync on this thread fail.
    static FAIL_NEXT_DIR_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn fail_next_dir_sync_for_test() {
    FAIL_NEXT_DIR_SYNC.with(|fail| fail.set(true));
}

/// Sync the folder holding `path`, where the platform can (a directory
/// cannot be opened for syncing on Windows; NTFS journals the rename itself).
fn sync_parent_dir(path: &std::path::Path) -> Result<(), String> {
    #[cfg(test)]
    if FAIL_NEXT_DIR_SYNC.with(|fail| fail.replace(false)) {
        return Err(format!(
            "Failed to sync the folder of {}: injected",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        std::fs::File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(|e| format!("Failed to sync the folder of {}: {e}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

enum AtomicWriteError {
    BeforeRename(String),
    AfterRename(String),
}

impl AtomicWriteError {
    fn into_string(self) -> String {
        match self {
            Self::BeforeRename(msg) | Self::AfterRename(msg) => msg,
        }
    }
}

fn atomic_write_checked(path: &std::path::Path, data: &[u8]) -> Result<(), AtomicWriteError> {
    let _lock = ATOMIC_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    use std::io::Write;
    let file_name = path
        .file_name()
        .ok_or_else(|| {
            AtomicWriteError::BeforeRename(format!(
                "Atomic-write target has no file name: {}",
                path.display()
            ))
        })?
        .to_string_lossy();
    // Several commands now run on the blocking pool and can save the same
    // config family concurrently. A fixed `.tmp` sibling lets one writer
    // truncate or rename another writer's staging file. Give every attempt an
    // exclusive sibling, then atomically publish only its own complete bytes.
    let tmp_path = path.with_file_name(format!(
        ".{file_name}.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let mut renamed = false;
    let result = (|| {
        let mut tmp = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| {
                AtomicWriteError::BeforeRename(format!(
                    "Failed to create temp file {}: {}",
                    tmp_path.display(),
                    e
                ))
            })?;
        tmp.write_all(data).map_err(|e| {
            AtomicWriteError::BeforeRename(format!(
                "Failed to write temp file {}: {}",
                tmp_path.display(),
                e
            ))
        })?;
        tmp.sync_all().map_err(|e| {
            AtomicWriteError::BeforeRename(format!(
                "Failed to sync temp file {}: {}",
                tmp_path.display(),
                e
            ))
        })?;
        drop(tmp);
        std::fs::rename(&tmp_path, path).map_err(|e| {
            AtomicWriteError::BeforeRename(format!(
                "Failed to rename {} to {}: {}",
                tmp_path.display(),
                path.display(),
                e
            ))
        })?;
        renamed = true;
        // The rename is durable only once the folder that names it is synced:
        // a crash before that can bring the old file back after its intent
        // fences were retired. A failure here is the write's failure, so the
        // caller keeps the fences (and checked callers roll back the renamed
        // file; 7Abf1Z).
        sync_parent_dir(path).map_err(AtomicWriteError::AfterRename)
    })();
    if result.is_err() && !renamed {
        let _ = std::fs::remove_file(&tmp_path);
    }
    result
}

/// Atomic write: write to temp file, then rename to target path.
/// Prevents corruption from crash/power-loss during write.
pub(crate) fn atomic_write(path: &std::path::Path, data: &[u8]) -> Result<(), String> {
    atomic_write_checked(path, data).map_err(AtomicWriteError::into_string)
}

fn rollback_index_file(path: &std::path::Path, previous_bytes: Option<&[u8]>) {
    let restore_res = match previous_bytes {
        Some(prev) => atomic_write(path, prev),
        None => match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        },
    };
    if let Err(restore_err) = restore_res {
        tracing::warn!(
            "Failed to roll back sync index after commit check/write failure: {restore_err}"
        );
    }
}

/// Get the directory where sync indices are stored
pub(crate) fn sync_index_dir() -> Result<std::path::PathBuf, String> {
    let dir = crate::portable::aeroftp_data_root()
        .ok_or_else(|| "Cannot determine AeroFTP data root".to_string())?
        .join("sync-index");
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create sync index directory: {}", e))?;
    Ok(dir)
}

/// Stable SHA-256 hash: collision-resistant filename generation (replaces DJB2)
/// Returns first 16 hex characters (64 bits) of SHA-256 digest.
fn stable_path_hash(s: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(s.as_bytes());
    let result = hasher.finalize();
    hex::encode(&result[..8]) // 16 hex chars = 64 bits, collision-resistant
}

/// Generate a stable filename from a local+remote path pair
pub(crate) fn index_filename(local_path: &str, remote_path: &str) -> String {
    let combined = format!("{}|{}", local_path, remote_path);
    format!("{}.json", stable_path_hash(&combined))
}

/// Load a sync index for a given path pair (returns None if not found)
pub fn load_sync_index(local_path: &str, remote_path: &str) -> Result<Option<SyncIndex>, String> {
    load_sync_index_with_recovery(local_path, remote_path, false)
}

/// What the index file holds of its withheld keys ([`SyncIndex::withheld_keys`]),
/// apart from `files` and `cloud_receipts`: a version that does not know them
/// reads no entry there, and copies a file left on one side instead of deleting
/// it. Only the file has this form: [`index_file_bytes`] writes it and
/// [`read_sync_index_file`] puts the entries back.
#[derive(Default, Serialize, Deserialize)]
struct WithheldHistory {
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    withheld_files: HashMap<String, SyncIndexEntry>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    withheld_receipts: HashMap<String, CloudTransferReceipt>,
}

/// `index` as its file stores it; see [`WithheldHistory`].
fn index_file_bytes(mut index: SyncIndex) -> Result<Vec<u8>, String> {
    #[derive(Serialize)]
    struct IndexFile {
        #[serde(flatten)]
        index: SyncIndex,
        #[serde(flatten)]
        withheld: WithheldHistory,
    }
    let mut withheld = WithheldHistory::default();
    for key in std::mem::take(&mut index.withheld_keys) {
        if let Some(receipt) = index.cloud_receipts.remove(&key) {
            withheld.withheld_receipts.insert(key.clone(), receipt);
        }
        if let Some(entry) = index.files.remove(&key) {
            withheld.withheld_files.insert(key, entry);
        }
    }
    serde_json::to_vec(&IndexFile { index, withheld }).map_err(|e| e.to_string())
}

fn read_sync_index_file(path: &Path) -> Result<Option<SyncIndex>, String> {
    let data = match std::fs::read_to_string(path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Failed to read sync index: {error}")),
    };
    let mut index: SyncIndex = serde_json::from_str(&data)
        .map_err(|error| format!("Failed to parse sync index: {error}"))?;
    let withheld: WithheldHistory = serde_json::from_str(&data)
        .map_err(|error| format!("Failed to parse sync index: {error}"))?;
    index.withheld_keys = withheld.withheld_files.keys().cloned().collect();
    index.files.extend(withheld.withheld_files);
    index.cloud_receipts.extend(withheld.withheld_receipts);
    index.stored_date = Some(index.last_sync);
    migrate_sync_index(&mut index);
    Ok(Some(index))
}

fn load_index_with_intents_in(
    conn: &mut rusqlite::Connection,
    path: &Path,
    local: &str,
    remote: &str,
    journal: impl FnOnce() -> Result<Option<SyncJournal>, String>,
) -> Result<Option<SyncIndex>, String> {
    // The publisher holds the same SQLite writer reservation around JSON
    // publication and fence retirement, including across separate processes.
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let saved = read_sync_index_file(path)?;
    let existed = saved.is_some();
    let mut index = saved.unwrap_or_else(|| SyncIndex::new(local.into(), remote.into()));
    let pair = index_filename(local, remote);
    match journal() {
        Ok(Some(journal)) => import_archive_intents(&tx, &pair, &journal)?,
        Ok(None) => {}
        Err(_) => quarantine_every_baseline(&tx, &pair, index.files.keys().cloned())?,
    }
    let pending = pending_intents_in(&tx, &pair)?;
    let exact_pending = pending_intent_exact_paths_in(&tx, &pair)?;
    // Pending new files have no baseline yet, but still need visible recovery.
    let has_pending = !pending.is_empty();
    fence_index_with_exact(&mut index, &pending, &exact_pending);
    // Read in the transaction that read the file: a retirement published
    // after this read has a later tick.
    index.read_seq = Some(current_intent_tick(&tx)?);
    tx.commit().map_err(|error| error.to_string())?;
    Ok((existed || has_pending).then_some(index))
}

/// The forms a root could take in a pair key written before the runner
/// normalized its roots (`normalizedSyncRoot`). That runner only stripped
/// trailing slashes, so `/` became the empty string, a drive root picked as
/// `C:/` became `C:`, and one picked as `C:\` stayed `C:\`. Every other root
/// is the same string in both: a trailing slash was already stripped.
fn legacy_root_forms(root: &str) -> Vec<String> {
    let bytes = root.as_bytes();
    if root == "/" {
        vec![String::new()]
    } else if bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && &root[1..] == ":/" {
        let drive = &root[..1];
        vec![format!("{drive}:\\"), format!("{drive}:")]
    } else {
        Vec::new()
    }
}

/// The legacy pair keys that name the same pair as `(local, remote)`.
fn legacy_pairs(local: &str, remote: &str) -> Vec<(String, String)> {
    let locals: Vec<String> = std::iter::once(local.to_owned())
        .chain(legacy_root_forms(local))
        .collect();
    let remotes: Vec<String> = std::iter::once(remote.to_owned())
        .chain(legacy_root_forms(remote))
        .collect();
    let mut pairs = Vec::new();
    for l in &locals {
        for r in &remotes {
            if l != local || r != remote {
                pairs.push((l.clone(), r.clone()));
            }
        }
    }
    pairs
}

/// Move the history of a pair saved under a legacy key to its normalized key,
/// when the normalized key has none yet: the index, and the journal with the
/// answer its signature gave. The intent fences need no move: no released
/// runner wrote any (they are new with the normalized key), so none can be
/// under a legacy key. Done under the writer reservation index publication
/// holds, so a concurrent save of the normalized key is never overwritten.
fn adopt_legacy_pair_in(
    conn: &mut rusqlite::Connection,
    index_dir: &Path,
    journal_dir: &Path,
    local: &str,
    remote: &str,
) -> Result<(), String> {
    let legacy = legacy_pairs(local, remote);
    if legacy.is_empty() {
        return Ok(());
    }
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let index_path = index_dir.join(index_filename(local, remote));
    if !history_present(&index_path)? {
        for (l, r) in &legacy {
            let old = index_dir.join(index_filename(l, r));
            // Moved as stored: only the two roots the pair key names change.
            // Reading it through the migration here would write the result
            // back as a current index without the trust state the migration
            // derives (`unverified_keys` is not stored), so the real load
            // would trust baselines a version-1 index never proved.
            let data = match std::fs::read(&old) {
                Ok(data) => data,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(format!("Failed to read sync index: {error}")),
            };
            let mut stored: serde_json::Value = serde_json::from_slice(&data)
                .map_err(|error| format!("Failed to parse sync index: {error}"))?;
            let fields = stored
                .as_object_mut()
                .ok_or("Failed to parse sync index: not an object")?;
            fields.insert("local_path".into(), local.into());
            fields.insert("remote_path".into(), remote.into());
            let data = serde_json::to_vec(&stored).map_err(|error| error.to_string())?;
            atomic_write(&index_path, &data)?;
            remove_if_present(&old)?;
            tracing::info!("sync index of a legacy pair key adopted under its normalized roots");
            break;
        }
    }
    adopt_legacy_journal_in(journal_dir, local, remote, &legacy)?;
    tx.commit().map_err(|error| error.to_string())
}

/// Whether a history file is at `path`, a link there included even when it
/// leads nowhere. `exists()` answers false for a dangling or looping link and
/// for any error it meets, and the adoption would then write the legacy
/// history over a file it could not see; any error but NotFound stops it.
fn history_present(path: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("Failed to inspect a sync history file: {error}")),
    }
}

fn remove_if_present(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "Failed to retire a legacy sync history file: {error}"
        )),
    }
}

/// The journal part of [`adopt_legacy_pair_in`]. Its signature is keyed by the
/// pair, so Verify answers after the move what it answered before: a new
/// signature when the old one held, the old bytes when they did not (still a
/// mismatch), none when the journal had none.
fn adopt_legacy_journal_in(
    dir: &Path,
    local: &str,
    remote: &str,
    legacy: &[(String, String)],
) -> Result<(), String> {
    let _lock = JOURNAL_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if history_present(&dir.join(journal_filename(local, remote)))? {
        return Ok(());
    }
    for (l, r) in legacy {
        let Some(mut journal) = load_sync_journal_in(dir, l, r)? else {
            continue;
        };
        let old_sig = std::fs::read(dir.join(journal_sig_filename(l, r))).ok();
        let held = old_sig.is_some()
            && journal_signing_key_in(dir, l, r)
                .and_then(|key| verify_journal_signature_in(dir, l, r, &key))
                .unwrap_or(false);
        journal.local_path = local.to_owned();
        journal.remote_path = remote.to_owned();
        let data = serde_json::to_string(&journal).map_err(|error| error.to_string())?;
        atomic_write(&dir.join(journal_filename(local, remote)), data.as_bytes())?;
        let sig_path = dir.join(journal_sig_filename(local, remote));
        match old_sig {
            Some(_) if held => sign_journal_file(dir, &journal, &sig_path)?,
            Some(old) => atomic_write(&sig_path, &old)?,
            None => {}
        }
        remove_if_present(&dir.join(journal_filename(l, r)))?;
        remove_if_present(&dir.join(journal_sig_filename(l, r)))?;
        tracing::info!("sync journal of a legacy pair key adopted under its normalized roots");
        break;
    }
    Ok(())
}

/// [`adopt_legacy_pair_in`] in the app's own data folders.
fn adopt_legacy_pair(local: &str, remote: &str) -> Result<(), String> {
    if legacy_pairs(local, remote).is_empty() {
        return Ok(());
    }
    adopt_legacy_pair_in(
        &mut intent_connection()?,
        &sync_index_dir()?,
        &sync_journal_dir()?,
        local,
        remote,
    )
    .map_err(|error| {
        format!("Sync history saved under an older pair key could not be moved: {error}")
    })
}

fn load_sync_index_with_recovery(
    local_path: &str,
    remote_path: &str,
    require_durable_fences: bool,
) -> Result<Option<SyncIndex>, String> {
    adopt_legacy_pair(local_path, remote_path)?;
    let path = sync_index_dir()?.join(index_filename(local_path, remote_path));
    let result = intent_connection().and_then(|mut conn| {
        // The journal was adopted above; reading it here must not take the
        // writer reservation again while this transaction holds it.
        load_index_with_intents_in(&mut conn, &path, local_path, remote_path, || {
            load_sync_journal_in(&sync_journal_dir()?, local_path, remote_path)
        })
    });
    finish_index_recovery_load(&path, require_durable_fences, result)
}

fn finish_index_recovery_load(
    path: &Path,
    require_durable_fences: bool,
    result: Result<Option<SyncIndex>, String>,
) -> Result<Option<SyncIndex>, String> {
    match result {
        Ok(index) => Ok(index),
        Err(error) if require_durable_fences => Err(error),
        Err(error) => {
            let Some(mut index) = read_sync_index_file(path)? else {
                return Err(format!(
                    "Sync recovery state unavailable; compare cannot verify this pair: {error}"
                ));
            };
            apply_intent_fences(&mut index, false, || Err(error))?;
            Ok(Some(index))
        }
    }
}

// Fence storage is safety metadata, never permission to discard a valid index.
// If it is unreadable, retain every baseline while withholding its authority.
fn apply_intent_fences(
    index: &mut SyncIndex,
    require_durable: bool,
    read: impl FnOnce() -> Result<HashMap<String, String>, String>,
) -> Result<(), String> {
    match read() {
        Ok(pending) => fence_index(index, &pending),
        Err(error) => {
            tracing::warn!("Sync recovery state unavailable; baselines quarantined: {error}");
            index.unverified_keys.extend(index.files.keys().cloned());
            // Which paths an interrupted writer holds is unknown here, so
            // every baseline is read as one it may hold.
            index
                .pending_recovery_keys
                .extend(index.files.keys().cloned());
            // A compare can safely display an untrusted baseline. A new
            // writer cannot discard its recovery journal until the quarantine
            // is durable, even if a later database read succeeds.
            if require_durable {
                return Err(error);
            }
        }
    }
    Ok(())
}

/// Whether a sync history written for the profile `recorded` may serve the
/// profile `active`. Histories are keyed by their two folders only, so two
/// profiles that sync the same pair on different servers share one file;
/// read as the other's baseline, it would turn the files only that server
/// held into deletions. A history serves its own profile, and one that records
/// none (written before profiles were recorded, or by a connection with no
/// saved profile) serves as it always did. A caller that knows no profile
/// filters nothing (Requested 79, point e).
pub fn history_serves(recorded: Option<&str>, active: Option<&str>) -> bool {
    match (recorded, active) {
        (Some(recorded), Some(active)) => recorded == active,
        _ => true,
    }
}

/// [`load_sync_index`] as the baseline of `profile_id`: `None` when the index
/// belongs to another profile (see [`history_serves`]).
pub fn load_sync_index_for_profile(
    local_path: &str,
    remote_path: &str,
    profile_id: Option<&str>,
) -> Result<Option<SyncIndex>, String> {
    Ok(bind_index_to_profile(
        load_sync_index(local_path, remote_path)?,
        profile_id,
    ))
}

/// `index` as the baseline of `profile_id` (see [`load_sync_index_for_profile`]).
pub(crate) fn bind_index_to_profile(
    index: Option<SyncIndex>,
    profile_id: Option<&str>,
) -> Option<SyncIndex> {
    let index = index?;
    if history_serves(index.profile_id.as_deref(), profile_id) {
        return Some(index);
    }
    tracing::info!(
        "sync index of {} | {} belongs to another profile: compared without history",
        index.local_path,
        index.remote_path
    );
    // No baseline of this profile, but an interrupted intent the recovery
    // loader attached is still pending on the pair (this profile's run that
    // failed before it published): its keys stay, as for another target.
    let mut kept = recovery_only_view(index)?;
    kept.profile_id = profile_id.map(str::to_string);
    kept.target_identity = None;
    Some(kept)
}

/// What a baseline that serves no one keeps: only the recovery keys of the
/// intents still pending on the pair, so an equal pair reads as an
/// interrupted sync and not as identical. `None` when nothing is pending.
fn recovery_only_view(mut index: SyncIndex) -> Option<SyncIndex> {
    if index.pending_recovery_keys.is_empty() {
        return None;
    }
    let recovery = std::mem::take(&mut index.pending_recovery_keys);
    let recovery_tokens = std::mem::take(&mut index.pending_recovery_tokens);
    let mut kept = SyncIndex::new(index.local_path.clone(), index.remote_path.clone());
    kept.profile_id = index.profile_id.clone();
    kept.unverified_keys = recovery.clone();
    kept.pending_recovery_keys = recovery;
    kept.pending_recovery_tokens = recovery_tokens;
    kept.read_seq = index.read_seq;
    kept.stored_date = index.stored_date;
    Some(kept)
}

/// The index as a baseline for the target `current` (see
/// [`SyncIndex::target_identity`]). One another target published is no
/// baseline: `None`, as with no history, so its files are compared as new and
/// copied, never deleted; the file stays on disk and the next run's save
/// replaces it. One that records no target (every index written before this,
/// and AeroCloud's) cannot say which server its entries describe: it is kept,
/// but every entry is untrusted, so Compare may copy and never delete from it
/// until a run re-establishes the entry (see `retire_unproven_baselines`).
pub fn bind_index_to_target(index: Option<SyncIndex>, current: &str) -> Option<SyncIndex> {
    let mut index = index?;
    match index.target_identity.clone().as_deref() {
        Some(recorded) if recorded == current => {}
        Some(_) => {
            // No path: a configured folder can carry a secret (review on #1712).
            tracing::info!("a sync index written for another target: compared without history");
            // No baseline of this target, but an interrupted intent the
            // recovery loader attached is still pending on the pair (a run
            // of this target that failed before it published): its keys stay,
            // so an equal pair still reads as an interrupted sync.
            let mut kept = recovery_only_view(index)?;
            kept.target_identity = Some(current.to_string());
            return Some(kept);
        }
        None => {
            // History for change detection, no deletion authority; the
            // migration's unverified keys and the recovery keys stay as they
            // are (`history_only_keys` weakens neither).
            let keys: Vec<String> = index.files.keys().cloned().collect();
            index.history_only_keys.extend(keys);
        }
    }
    Some(index)
}

/// The index as the AeroCloud setup `current` may read it. One another setup
/// published, or one side of which records no setup, is history: it tells what
/// changed, so a file edited on both sides is still a conflict, but a file on
/// one side only is copied, never deleted. What happened while AeroCloud was
/// off is not a change this setup was asked to propagate. The full cycle gives
/// each file its authority back once it has seen it equal on both sides.
///
/// Strict on purpose: only "neither records a setup" is the setup that goes
/// on. An app version older than setups drops the value from what it saves.
pub fn bind_index_to_setup(index: Option<SyncIndex>, current: Option<&str>) -> Option<SyncIndex> {
    let mut index = index?;
    if index.setup_id.as_deref() != current {
        index.withheld_keys = index.files.keys().cloned().collect();
    }
    index
        .history_only_keys
        .extend(index.withheld_keys.iter().cloned());
    Some(index)
}

/// [`load_sync_index_for_profile`], then [`bind_index_to_target`].
#[cfg(test)]
pub fn load_sync_index_for_target(
    local_path: &str,
    remote_path: &str,
    profile_id: Option<&str>,
    target: &str,
) -> Result<Option<SyncIndex>, String> {
    Ok(bind_index_to_target(
        load_sync_index_for_profile(local_path, remote_path, profile_id)?,
        target,
    ))
}

/// The history a GUI run reads (its Compare, and the load of a sync run):
/// [`load_sync_index_for_profile`], then [`bind_index_to_dav_folder`] for the
/// folder the GUI connection opened, then [`bind_index_to_target`] (review
/// on #1712). An AeroCloud index records no target, so the target alone
/// keeps one made in the other Jianguoyun folder; the folder binding drops
/// its baseline while its read point and recovery fences stay.
pub fn load_gui_sync_index(
    local_path: &str,
    remote_path: &str,
    profile_id: Option<&str>,
    target: &str,
    dav_folder: Option<&DavFolderTarget>,
) -> Result<Option<SyncIndex>, String> {
    Ok(bind_index_to_target(
        bind_index_to_dav_folder(
            load_sync_index_for_profile(local_path, remote_path, profile_id)?,
            dav_folder,
        ),
        target,
    ))
}

/// Remove the sync index of a path pair, for a live test that leaves the
/// data folder as it found it.
#[cfg(test)]
pub(crate) fn remove_sync_index(local_path: &str, remote_path: &str) {
    if let Ok(dir) = sync_index_dir() {
        let _ = std::fs::remove_file(dir.join(index_filename(local_path, remote_path)));
    }
}

/// Save a sync index for a given path pair
pub fn save_sync_index(index: &SyncIndex) -> Result<(), String> {
    save_sync_index_with_intents(index, &[])
}

// Compact durable intent fences. Unlike rewriting a whole N-entry journal
// before each file, one SQLite row costs O(1). A fence outlives a crash and
// suppresses deletion authority until that exact attempt commits its index.
fn intent_connection() -> Result<rusqlite::Connection, String> {
    intent_connection_in(&sync_index_dir()?.join("transfer-intents.sqlite3"))
}

fn intent_connection_in(path: &Path) -> Result<rusqlite::Connection, String> {
    let mut conn = rusqlite::Connection::open(path).map_err(|e| e.to_string())?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|e| e.to_string())?;
    let init_sql = "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
        CREATE TABLE IF NOT EXISTS intents(pair TEXT NOT NULL, path TEXT NOT NULL,
        token TEXT NOT NULL, active INTEGER NOT NULL, PRIMARY KEY(pair,path));
        CREATE INDEX IF NOT EXISTS intent_token_lookup ON intents(pair,token);
        CREATE TABLE IF NOT EXISTS intent_clock(id INTEGER PRIMARY KEY CHECK(id=0),
        seq INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS intent_begun(token TEXT PRIMARY KEY, pair TEXT NOT NULL,
        seq INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS intent_exact(token TEXT NOT NULL, pair TEXT NOT NULL,
        exact_path TEXT NOT NULL, PRIMARY KEY(token, exact_path));
        CREATE TABLE IF NOT EXISTS intent_backup(token TEXT NOT NULL, pair TEXT NOT NULL,
        backup_path TEXT NOT NULL, PRIMARY KEY(token, pair, backup_path));
        CREATE TABLE IF NOT EXISTS recovery_backup_notices(pair TEXT NOT NULL,
        original_path TEXT NOT NULL, backup_path TEXT NOT NULL,
        acked INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY(pair, original_path, backup_path));
        CREATE TABLE IF NOT EXISTS intent_retired(pair TEXT NOT NULL, path TEXT NOT NULL,
        seq INTEGER NOT NULL, PRIMARY KEY(pair,path));";
    // `PRAGMA journal_mode=WAL` can return immediate SQLITE_BUSY when two
    // connections transition a brand-new or legacy DB simultaneously.
    let mut attempt = 0u8;
    loop {
        match conn.execute_batch(init_sql) {
            Ok(()) => break,
            Err(rusqlite::Error::SqliteFailure(err, _))
                if attempt < 10
                    && matches!(
                        err.code,
                        rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                    ) =>
            {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(25 * u64::from(attempt)));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    migrate_intent_backup_schema(&mut conn)?;
    migrate_recovery_backup_notices_schema(&mut conn)?;
    Ok(conn)
}

/// Migrate legacy `intent_backup` tables whose primary key was `(token, pair)`
/// (created by earlier local builds) to `(token, pair, backup_path)` inside an
/// IMMEDIATE transaction, preserving every existing row so chained recoveries
/// can attach multiple backup paths to one token without silent drops.
fn migrate_intent_backup_schema(conn: &mut rusqlite::Connection) -> Result<(), String> {
    let check_is_pk = |c: &rusqlite::Connection| -> Result<bool, String> {
        let mut stmt = c
            .prepare("PRAGMA table_info(intent_backup)")
            .map_err(|e| e.to_string())?;
        let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
        let mut is_pk = false;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let name: String = row.get(1).map_err(|e| e.to_string())?;
            let pk: i64 = row.get(5).map_err(|e| e.to_string())?;
            if name == "backup_path" && pk > 0 {
                is_pk = true;
            }
        }
        Ok(is_pk)
    };
    if check_is_pk(conn)? {
        return Ok(());
    }
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    // Re-check inside the IMMEDIATE write lock so concurrent openers cannot
    // race and run the DDL migration twice.
    if check_is_pk(&tx)? {
        return Ok(());
    }
    tx.execute_batch(
        "CREATE TABLE intent_backup_migrated(
            token TEXT NOT NULL,
            pair TEXT NOT NULL,
            backup_path TEXT NOT NULL,
            PRIMARY KEY(token, pair, backup_path)
        );
        INSERT OR IGNORE INTO intent_backup_migrated(token, pair, backup_path)
            SELECT token, pair, backup_path FROM intent_backup;
        DROP TABLE intent_backup;
        ALTER TABLE intent_backup_migrated RENAME TO intent_backup;",
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())
}

/// Migrate `recovery_backup_notices` tables created before the `acked` column
/// existed so acknowledged notices remain persistently deduplicated across
/// restarts and later token retirements.
fn migrate_recovery_backup_notices_schema(conn: &mut rusqlite::Connection) -> Result<(), String> {
    let check_has_acked = |c: &rusqlite::Connection| -> Result<bool, String> {
        let mut stmt = c
            .prepare("PRAGMA table_info(recovery_backup_notices)")
            .map_err(|e| e.to_string())?;
        let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
        let mut found = false;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let name: String = row.get(1).map_err(|e| e.to_string())?;
            if name == "acked" {
                found = true;
            }
        }
        Ok(found)
    };
    if check_has_acked(conn)? {
        return Ok(());
    }
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    // Re-check inside the IMMEDIATE write lock so concurrent connections never
    // race into `duplicate column name: acked`.
    if check_has_acked(&tx)? {
        return Ok(());
    }
    tx.execute(
        "ALTER TABLE recovery_backup_notices ADD COLUMN acked INTEGER NOT NULL DEFAULT 0",
        [],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())
}

fn import_archive_intents(
    conn: &rusqlite::Connection,
    pair: &str,
    journal: &SyncJournal,
) -> Result<(), String> {
    if !journal.completed {
        use rusqlite::OptionalExtension;
        let mut legacy_paths = Vec::new();
        for entry in journal
            .entries
            .iter()
            .filter(|e| e.status != JournalEntryStatus::Completed && e.archive_state.is_some())
        {
            // Modern journals record an exact-path `intent_token` before
            // archiving; when either that token OR a successor intent row at
            // the entry's exact path already exists in `intents` (e.g. an NFD
            // retry replaced token A with token B before crashing prior to
            // saving the journal), do NOT synthesize an extra NFC fence row
            // that would collide with an independent NFC twin (7Aa1Qx, 7Abf1R).
            let exact_key = entry
                .baseline_key
                .as_deref()
                .unwrap_or(&entry.relative_path);
            if let Some(token) = entry.intent_token.as_deref() {
                let exists: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM intents WHERE pair=?1 AND (token=?2 OR path=?3)",
                        rusqlite::params![pair, token, exact_key],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| e.to_string())?;
                if exists.is_some() {
                    continue;
                }
            }
            legacy_paths.push(nfc_path(exact_key));
        }
        if !legacy_paths.is_empty() {
            insert_intent_fences(conn, pair, legacy_paths)?;
        }
    }
    Ok(())
}

fn insert_intent_fences(
    conn: &rusqlite::Connection,
    pair: &str,
    paths: impl IntoIterator<Item = String>,
) -> Result<(), String> {
    // One durable transaction for a large recovered journal, not one fsync
    // per file. Never supersede a newer live or already-retired generation.
    let tx = if conn.is_autocommit() {
        Some(conn.unchecked_transaction().map_err(|e| e.to_string())?)
    } else {
        None
    };
    let db = tx.as_ref().map_or(conn, |tx| &**tx);
    for path in paths {
        db.execute(
            "INSERT OR IGNORE INTO intents(pair,path,token,active) VALUES(?1,?2,?3,1)",
            rusqlite::params![pair, nfc_path(&path), uuid::Uuid::new_v4().to_string()],
        )
        .map_err(|e| e.to_string())?;
    }
    if let Some(tx) = tx {
        tx.commit().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The fences an unreadable journal puts on every baseline of the pair: like
/// [`insert_intent_fences`], but a path whose intent already completed (an
/// inactive row, which `INSERT OR IGNORE` leaves inactive) is fenced again,
/// under a new token. Nothing the journal said can be trusted, a completed
/// transfer included. A live intent keeps its generation: its writer still
/// holds it, and the row is active, so the path is fenced already.
fn quarantine_every_baseline(
    conn: &rusqlite::Connection,
    pair: &str,
    paths: impl IntoIterator<Item = String>,
) -> Result<(), String> {
    let tx = if conn.is_autocommit() {
        Some(conn.unchecked_transaction().map_err(|e| e.to_string())?)
    } else {
        None
    };
    let db = tx.as_ref().map_or(conn, |tx| &**tx);
    for path in paths {
        db.execute(
            "INSERT INTO intents(pair,path,token,active) VALUES(?1,?2,?3,1)
             ON CONFLICT(pair,path) DO UPDATE SET token=excluded.token, active=1
             WHERE active=0",
            rusqlite::params![pair, nfc_path(&path), uuid::Uuid::new_v4().to_string()],
        )
        .map_err(|e| e.to_string())?;
    }
    if let Some(tx) = tx {
        tx.commit().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The next tick of the pair-independent clock that orders a begin against a
/// retirement (see [`refuse_a_stale_publication`]).
/// The intent clock's current tick, without advancing it; 0 before the
/// first tick.
fn current_intent_tick(db: &rusqlite::Connection) -> Result<i64, String> {
    use rusqlite::OptionalExtension;
    db.query_row("SELECT seq FROM intent_clock WHERE id=0", [], |row| {
        row.get(0)
    })
    .optional()
    .map(|seq| seq.unwrap_or(0))
    .map_err(|e| e.to_string())
}

fn next_intent_tick(db: &rusqlite::Connection) -> Result<i64, String> {
    db.execute(
        "INSERT INTO intent_clock(id,seq) VALUES(0,1) ON CONFLICT(id) DO UPDATE SET seq=seq+1",
        [],
    )
    .map_err(|e| e.to_string())?;
    db.query_row("SELECT seq FROM intent_clock WHERE id=0", [], |row| {
        row.get(0)
    })
    .map_err(|e| e.to_string())
}

/// A publisher's tokens are begun before it reads the index it publishes (the
/// run's transfers come first). An intent of another path retired after the
/// earliest of them was published by another writer after that point: when
/// the publisher's index still holds that path and the stored index no longer
/// does, the publisher read the index before that publication, and its whole
/// index would restore a baseline the other writer removed (a deleted file,
/// whose remote-only replacement would then be deleted as previously synced).
/// The save is refused; the run compares again. An index whose load recorded
/// its read point ([`SyncIndex::read_seq`]) is checked from that point, so a
/// publisher with no token is checked too. Tokens begun before this clock
/// existed have no tick, and are not checked.
fn refuse_a_stale_publication(
    db: &rusqlite::Connection,
    pair: &str,
    index: &SyncIndex,
    stored: Option<&SyncIndex>,
    tokens: &[String],
    completed: &std::collections::HashSet<String>,
) -> Result<(), String> {
    use rusqlite::OptionalExtension;
    // The point the publisher read its index at: the read itself when the
    // load recorded it, else its earliest begin.
    let mut earliest: Option<i64> = None;
    for token in tokens.iter().filter(|_| index.read_seq.is_none()) {
        let begun: Option<i64> = db
            .query_row(
                "SELECT seq FROM intent_begun WHERE pair=?1 AND token=?2",
                rusqlite::params![pair, token],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if let Some(begun) = begun {
            earliest = Some(earliest.map_or(begun, |e| e.min(begun)));
        }
    }
    let Some(earliest) = index.read_seq.or(earliest) else {
        return Ok(());
    };
    // Both exemptions use EXACT spellings: a surviving NFD twin of a retired
    // NFC entry must not count as the retired entry (7AOzFo), and a completed
    // token for the NFD twin must not exempt a stale NFC entry that another
    // writer retired (7AWzYV). The retirement rows themselves are stored
    // NFC-normalized, so that query keeps the NFC form of the key.
    let stored_keys: std::collections::HashSet<String> = stored
        .map(|stored| stored.files.keys().cloned().collect())
        .unwrap_or_default();
    for key in index.files.keys() {
        if completed.contains(key) || stored_keys.contains(key) {
            continue;
        }
        let retired: Option<i64> = db
            .query_row(
                "SELECT seq FROM intent_retired WHERE pair=?1 AND path=?2",
                rusqlite::params![pair, nfc_path(key)],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if retired.is_some_and(|retired| retired > earliest) {
            return Err(INDEX_CHANGED.into());
        }
    }
    Ok(())
}

fn begin_intents_checked_in(
    conn: &mut rusqlite::Connection,
    pair: &str,
    paths: &[String],
    expected_active: Option<&HashMap<String, String>>,
    inherit_from_tokens: &[String],
    new_backup_path: Option<&str>,
) -> Result<Vec<String>, String> {
    use rusqlite::OptionalExtension;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let begun = next_intent_tick(&tx)?;
    // Key intents by EXACT path (deduplicating only identical exact strings
    // within one batch) so independent Unicode twins (e.g. NFC vs NFD) never
    // overwrite or share each other's active recovery fence token (7AaEWS,
    // 7AaEWZ). `intent_retired` continues to store NFC for stale-publication
    // checks across legacy normalized rows.
    let mut order: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for path in paths {
        if seen.insert(path.clone()) {
            order.push(path.clone());
        }
    }
    if let Some(expected) = expected_active {
        // Guard against replacing a newer concurrent run's active fence on the
        // exact recovery destination key (7Abf08): if an active row exists for
        // `exact` whose token differs from what this cycle observed, abort
        // without touching the newer fence.
        for exact in &order {
            let current: Option<(String, i64)> = tx
                .query_row(
                    "SELECT token, active FROM intents WHERE pair=?1 AND path=?2",
                    rusqlite::params![pair, exact],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|e| e.to_string())?;
            if let Some((cur_tok, active)) = current {
                if active != 0 && expected.get(exact).map(String::as_str) != Some(cur_tok.as_str())
                {
                    return Err("Sync intent was superseded; compare again".to_string());
                }
            }
        }
    }
    // Collect any backup paths bound to explicit prior recovery tokens BEFORE
    // mutating `intents` so replacement, inheritance, and new backup recording
    // all commit atomically inside this single IMMEDIATE transaction.
    let mut shared_inherited_backups: Vec<String> = Vec::new();
    for old_tok in inherit_from_tokens {
        let mut stmt = tx
            .prepare("SELECT backup_path FROM intent_backup WHERE pair=?1 AND token=?2")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(rusqlite::params![pair, old_tok], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        for row in rows {
            let bp = row.map_err(|e| e.to_string())?;
            if !shared_inherited_backups.contains(&bp) {
                shared_inherited_backups.push(bp);
            }
        }
    }
    let mut token_by_exact: HashMap<String, String> = HashMap::with_capacity(order.len());
    for exact in order {
        let mut inherited_backups = shared_inherited_backups.clone();
        {
            let mut stmt = tx
                .prepare(
                    "SELECT b.backup_path FROM intents i
                     JOIN intent_backup b ON b.pair = i.pair AND b.token = i.token
                     WHERE i.pair=?1 AND i.path=?2 AND i.active=1",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(rusqlite::params![pair, exact], |r| r.get::<_, String>(0))
                .map_err(|e| e.to_string())?;
            for row in rows {
                let bp = row.map_err(|e| e.to_string())?;
                if !inherited_backups.contains(&bp) {
                    inherited_backups.push(bp);
                }
            }
        }
        let token = uuid::Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO intents(pair,path,token,active) VALUES(?1,?2,?3,1)
            ON CONFLICT(pair,path) DO UPDATE SET token=excluded.token,active=1",
            rusqlite::params![pair, exact, token],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO intent_begun(token,pair,seq) VALUES(?1,?2,?3)",
            rusqlite::params![token, pair, begun],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT OR IGNORE INTO intent_exact(token,pair,exact_path) VALUES(?1,?2,?3)",
            rusqlite::params![token, pair, exact],
        )
        .map_err(|e| e.to_string())?;
        for prev_bp in &inherited_backups {
            tx.execute(
                "INSERT OR IGNORE INTO intent_backup(token,pair,backup_path) VALUES(?1,?2,?3)",
                rusqlite::params![token, pair, prev_bp],
            )
            .map_err(|e| e.to_string())?;
        }
        if let Some(bp) = new_backup_path.filter(|s| !s.is_empty()) {
            tx.execute(
                "INSERT OR IGNORE INTO intent_backup(token,pair,backup_path) VALUES(?1,?2,?3)",
                rusqlite::params![token, pair, bp],
            )
            .map_err(|e| e.to_string())?;
        }
        token_by_exact.insert(exact, token);
    }
    tx.commit().map_err(|e| e.to_string())?;
    // Return one token per input position in request order so positional IPC
    // callers (`remoteSyncRunner.ts` bulk batches) get `tokens.len() == paths.len()`
    // (7AYfRb).
    let tokens = paths
        .iter()
        .map(|path| token_by_exact[path].clone())
        .collect();
    Ok(tokens)
}

fn begin_intents_in(
    conn: &mut rusqlite::Connection,
    pair: &str,
    paths: &[String],
) -> Result<Vec<String>, String> {
    begin_intents_checked_in(conn, pair, paths, None, &[], None)
}

pub fn begin_sync_intents(
    local: &str,
    remote: &str,
    paths: &[String],
) -> Result<Vec<String>, String> {
    begin_intents_in(
        &mut intent_connection()?,
        &index_filename(local, remote),
        paths,
    )
}

/// Atomically create/replace active recovery fence tokens, inherit any
/// persisted `intent_backup` paths from replaced active fences (and
/// `inherit_from_tokens`), and record `new_backup_path` inside ONE SQLite
/// `IMMEDIATE` transaction so a crash can never leave a replacement token
/// without its inherited or newly created backup references.
pub fn begin_sync_intents_with_backup(
    local: &str,
    remote: &str,
    paths: &[String],
    inherit_from_tokens: &[String],
    new_backup_path: Option<&str>,
) -> Result<Vec<String>, String> {
    begin_intents_checked_in(
        &mut intent_connection()?,
        &index_filename(local, remote),
        paths,
        None,
        inherit_from_tokens,
        new_backup_path,
    )
}

/// Like [`begin_sync_intents`], but refuses without replacing any existing
/// `active = 1` intent row whose token does not match `expected_active`
/// (preventing recovery writeback from displacing a newer run's active fence
/// on the same destination key; 7Abf08).
pub fn begin_sync_intents_if_observed(
    local: &str,
    remote: &str,
    paths: &[String],
    expected_active: &HashMap<String, String>,
) -> Result<Vec<String>, String> {
    begin_intents_checked_in(
        &mut intent_connection()?,
        &index_filename(local, remote),
        paths,
        Some(expected_active),
        &[],
        None,
    )
}

/// True only when `std::fs::metadata` confirms the backup file does not exist
/// (`ErrorKind::NotFound`). Access errors (such as `PermissionDenied` or
/// temporary I/O failures) return `false` so an unreadable backup never causes
/// a durable recovery notice to be skipped or deleted.
pub(crate) fn backup_file_is_confirmed_absent(backup_path: &str) -> bool {
    match std::fs::metadata(backup_path) {
        Ok(_) => false,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// Atomically copy still-present (or access-errored) `intent_backup` mappings
/// into `recovery_backup_notices` inside an active SQLite transaction BEFORE
/// `intent_backup` rows are deleted by retirement or orphan garbage collection.
fn transfer_intent_backups_to_notices_in_tx(
    tx: &rusqlite::Transaction<'_>,
    pair: &str,
    token: Option<&str>,
) -> Result<(), String> {
    let rows_to_copy: Vec<(String, String)> = match token {
        Some(tok) => {
            let mut stmt = tx
                .prepare(
                    "SELECT COALESCE(e.exact_path, i.path, ''), b.backup_path
                     FROM intent_backup b
                     LEFT JOIN intent_exact e ON e.pair = b.pair AND e.token = b.token
                     LEFT JOIN intents i ON i.pair = b.pair AND i.token = b.token
                     WHERE b.pair = ?1 AND b.token = ?2",
                )
                .map_err(|e| e.to_string())?;
            let mapped = stmt
                .query_map(rusqlite::params![pair, tok], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for item in mapped {
                out.push(item.map_err(|e| e.to_string())?);
            }
            out
        }
        None => {
            // During orphan GC, exclude any backup_path still owned by an
            // active intent token of the same pair (inherited by a replacement
            // token) so GC never surfaces a prematurely-ackable notice while
            // the replacement token still owns that backup.
            let mut stmt = tx
                .prepare(
                    "SELECT COALESCE(e.exact_path, ''), b.backup_path
                     FROM intent_backup b
                     LEFT JOIN intent_exact e ON e.pair = b.pair AND e.token = b.token
                     WHERE b.pair = ?1
                       AND b.token NOT IN (SELECT token FROM intents WHERE pair = ?1)
                       AND NOT EXISTS (
                           SELECT 1
                           FROM intent_backup active_b
                           INNER JOIN intents active_i
                               ON active_i.pair = active_b.pair
                              AND active_i.token = active_b.token
                           WHERE active_b.pair = b.pair
                             AND active_b.backup_path = b.backup_path
                             AND active_i.active != 0
                       )",
                )
                .map_err(|e| e.to_string())?;
            let mapped = stmt
                .query_map(rusqlite::params![pair], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for item in mapped {
                out.push(item.map_err(|e| e.to_string())?);
            }
            out
        }
    };

    for (orig, bp) in rows_to_copy {
        if bp.is_empty() || backup_file_is_confirmed_absent(&bp) {
            continue;
        }
        tx.execute(
            "INSERT OR IGNORE INTO recovery_backup_notices(pair, original_path, backup_path, acked)
             VALUES(?1, ?2, ?3, 0)",
            rusqlite::params![pair, orig, bp],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn retire_sync_intent_tokens_in(
    conn: &mut rusqlite::Connection,
    pair: &str,
    tokens: &[String],
) -> Result<(), String> {
    if tokens.is_empty() {
        return Ok(());
    }
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    for token in tokens {
        // Persist durable notices for any preserved (or inaccessible) backups
        // atomically BEFORE deleting `intent_backup` mappings.
        transfer_intent_backups_to_notices_in_tx(&tx, pair, Some(token))?;
        tx.execute(
            "UPDATE intents SET active=0 WHERE pair=?1 AND token=?2",
            rusqlite::params![pair, token],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "DELETE FROM intent_backup WHERE pair=?1 AND token=?2",
            rusqlite::params![pair, token],
        )
        .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())
}

/// Retire previously-created active sync intent tokens (`active = 1 -> 0`)
/// without publishing any index baseline. Used once a KeepBoth download has
/// landed locally (with remote mtime preserved) so that if final baseline
/// publication subsequently fails, the next sync cycle compares the now-equal
/// local and remote copies as `Identical` rather than re-running KeepBoth and
/// creating a duplicate conflict copy (7AOzFw).
pub fn retire_sync_intent_tokens(
    local: &str,
    remote: &str,
    tokens: &[String],
) -> Result<(), String> {
    if tokens.is_empty() {
        return Ok(());
    }
    let mut conn = intent_connection()?;
    let pair = index_filename(local, remote);
    retire_sync_intent_tokens_in(&mut conn, &pair, tokens)
}

fn record_recovery_backup_notices_in(
    conn: &mut rusqlite::Connection,
    pair: &str,
    notices: &[(String, String)],
) -> Result<(), String> {
    if notices.is_empty() {
        return Ok(());
    }
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    for (orig, bp) in notices {
        if bp.is_empty() {
            continue;
        }
        tx.execute(
            "INSERT OR IGNORE INTO recovery_backup_notices(pair, original_path, backup_path, acked)
             VALUES(?1, ?2, ?3, 0)",
            rusqlite::params![pair, orig, bp],
        )
        .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())
}

/// Durably record preserved recovery backup notices for `(local, remote)` with
/// persistent deduplication on `(pair, original_path, backup_path)`.
pub fn record_recovery_backup_notices(
    local: &str,
    remote: &str,
    notices: &[(String, String)],
) -> Result<(), String> {
    if notices.is_empty() {
        return Ok(());
    }
    let mut conn = intent_connection()?;
    let pair = index_filename(local, remote);
    record_recovery_backup_notices_in(&mut conn, &pair, notices)
}

fn list_pending_recovery_backup_notices_in(
    conn: &rusqlite::Connection,
    pair: Option<&str>,
) -> Result<Vec<(String, String)>, String> {
    let mut out: Vec<(String, String)> = Vec::new();
    match pair {
        Some(p) => {
            let mut stmt = conn
                .prepare(
                    "SELECT original_path, backup_path FROM recovery_backup_notices
                     WHERE pair=?1 AND acked=0 ORDER BY original_path, backup_path",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(rusqlite::params![p], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(|e| e.to_string())?;
            for row in rows {
                let item = row.map_err(|e| e.to_string())?;
                if !out.contains(&item) {
                    out.push(item);
                }
            }
        }
        None => {
            let mut stmt = conn
                .prepare(
                    "SELECT DISTINCT original_path, backup_path FROM recovery_backup_notices
                     WHERE acked=0 ORDER BY original_path, backup_path",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| e.to_string())?;
            for row in rows {
                let item = row.map_err(|e| e.to_string())?;
                if !out.contains(&item) {
                    out.push(item);
                }
            }
        }
    }
    Ok(out)
}

/// List all unacknowledged recovery backup notices for `(local, remote)`.
/// Never deletes notices on read or on backup access error.
pub fn list_pending_recovery_backup_notices(
    local: &str,
    remote: &str,
) -> Result<Vec<(String, String)>, String> {
    let conn = intent_connection()?;
    let pair = index_filename(local, remote);
    list_pending_recovery_backup_notices_in(&conn, Some(&pair))
}

/// List all unacknowledged recovery backup notices across all pairs (used on UI
/// mount to recover notices created while no UI listener was active or before
/// a crash). Never deletes notices on read.
pub fn list_all_pending_recovery_backup_notices() -> Result<Vec<(String, String)>, String> {
    let conn = intent_connection()?;
    list_pending_recovery_backup_notices_in(&conn, None)
}

/// The unacknowledged notices of `pairs`, as `(local, remote)`.
pub(crate) fn list_pending_recovery_backup_notices_of(
    pairs: &[(String, String)],
) -> Result<Vec<(String, String)>, String> {
    let conn = intent_connection()?;
    let mut out = Vec::new();
    for (local, remote) in pairs {
        let pair = index_filename(local, remote);
        for notice in list_pending_recovery_backup_notices_in(&conn, Some(&pair))? {
            if !out.contains(&notice) {
                out.push(notice);
            }
        }
    }
    Ok(out)
}

/// Mark matching recovery backup notice rows as acknowledged (`acked = 1`) and
/// return the exact `(original_path, backup_path)` identities confirmed present
/// with `acked = 1` in SQLite (covering both newly updated rows and rows that
/// were already `acked = 1`, while excluding absent/unpersisted fallback items).
fn ack_recovery_backup_notices_confirmed_in(
    conn: &mut rusqlite::Connection,
    notices: &[(String, String)],
) -> Result<Vec<(String, String)>, String> {
    if notices.is_empty() {
        return Ok(Vec::new());
    }
    use rusqlite::OptionalExtension;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let mut confirmed: Vec<(String, String)> = Vec::new();
    for (orig, bp) in notices {
        if bp.is_empty() {
            continue;
        }
        // Mark acknowledged rather than deleting the row so later retirements
        // or duplicate registrations of the same `(pair, original_path, backup_path)`
        // remain persistently deduplicated across restarts (`INSERT OR IGNORE`).
        tx.execute(
            "UPDATE recovery_backup_notices
             SET acked=1
             WHERE original_path=?1 AND backup_path=?2 AND acked=0",
            rusqlite::params![orig, bp],
        )
        .map_err(|e| e.to_string())?;
        let is_acked: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM recovery_backup_notices
                 WHERE original_path=?1 AND backup_path=?2 AND acked=1
                 LIMIT 1",
                rusqlite::params![orig, bp],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if is_acked.is_some() {
            let item = (orig.clone(), bp.clone());
            if !confirmed.contains(&item) {
                confirmed.push(item);
            }
        }
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(confirmed)
}

fn ack_recovery_backup_notices_in(
    conn: &mut rusqlite::Connection,
    notices: &[(String, String)],
) -> Result<usize, String> {
    if notices.is_empty() {
        return Ok(0);
    }
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let mut acked = 0usize;
    for (orig, bp) in notices {
        if bp.is_empty() {
            continue;
        }
        acked += tx
            .execute(
                "UPDATE recovery_backup_notices
                 SET acked=1
                 WHERE original_path=?1 AND backup_path=?2 AND acked=0",
                rusqlite::params![orig, bp],
            )
            .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(acked)
}

/// Read-only status of one `(pair, original_path, backup_path)` recovery notice
/// row in SQLite, explicitly distinguishing acknowledged, pending, and absent
/// states from database read errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryBackupNoticeStatus {
    Acked,
    Pending,
    Absent,
}

/// Inspect one recovery notice row using a strictly read-only SQLite connection
/// (`SQLITE_OPEN_READ_ONLY`) without running schema DDL or WAL mode changes, so
/// ACK filtering still works when write initialization fails.
fn lookup_recovery_backup_notice_status_readonly_in(
    db_path: &Path,
    pair: &str,
    original_path: &str,
    backup_path: &str,
) -> Result<RecoveryBackupNoticeStatus, String> {
    if backup_path.is_empty() {
        return Ok(RecoveryBackupNoticeStatus::Absent);
    }
    match std::fs::metadata(db_path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RecoveryBackupNoticeStatus::Absent);
        }
        Err(e) => return Err(e.to_string()),
    }
    let conn = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| e.to_string())?;
    conn.busy_timeout(std::time::Duration::from_secs(2))
        .map_err(|e| e.to_string())?;
    use rusqlite::OptionalExtension;
    match conn
        .query_row(
            "SELECT acked FROM recovery_backup_notices
             WHERE pair=?1 AND original_path=?2 AND backup_path=?3",
            rusqlite::params![pair, original_path, backup_path],
            |r| r.get::<_, i64>(0),
        )
        .optional()
    {
        Ok(Some(acked)) => Ok(if acked != 0 {
            RecoveryBackupNoticeStatus::Acked
        } else {
            RecoveryBackupNoticeStatus::Pending
        }),
        Ok(None) => Ok(RecoveryBackupNoticeStatus::Absent),
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("no such table") {
                Ok(RecoveryBackupNoticeStatus::Absent)
            } else if msg.contains("no such column") {
                let exists: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM recovery_backup_notices
                         WHERE pair=?1 AND original_path=?2 AND backup_path=?3",
                        rusqlite::params![pair, original_path, backup_path],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|err| err.to_string())?;
                Ok(if exists.is_some() {
                    RecoveryBackupNoticeStatus::Pending
                } else {
                    RecoveryBackupNoticeStatus::Absent
                })
            } else {
                Err(msg)
            }
        }
    }
}

/// Strictly read-only lookup of one recovery backup notice's ACK state in the
/// active intent database. Never opens the database for writing, creates
/// directories, or runs DDL.
pub fn lookup_recovery_backup_notice_status_readonly(
    local: &str,
    remote: &str,
    original_path: &str,
    backup_path: &str,
) -> Result<RecoveryBackupNoticeStatus, String> {
    let db_path = crate::portable::aeroftp_data_root()
        .ok_or_else(|| "Cannot determine AeroFTP data root".to_string())?
        .join("sync-index")
        .join("transfer-intents.sqlite3");
    let pair = index_filename(local, remote);
    lookup_recovery_backup_notice_status_readonly_in(&db_path, &pair, original_path, backup_path)
}

/// Acknowledge recovery backup notices in SQLite and return the exact
/// `(original_path, backup_path)` identities confirmed as `acked = 1` (including
/// rows already `acked = 1`, while excluding absent/unpersisted items).
pub fn ack_recovery_backup_notices_confirmed(
    notices: &[(String, String)],
) -> Result<Vec<(String, String)>, String> {
    if notices.is_empty() {
        return Ok(Vec::new());
    }
    let mut conn = intent_connection()?;
    ack_recovery_backup_notices_confirmed_in(&mut conn, notices)
}

/// Delete recovery backup notices strictly after explicit UI acknowledgement.
pub fn ack_recovery_backup_notices(notices: &[(String, String)]) -> Result<usize, String> {
    if notices.is_empty() {
        return Ok(0);
    }
    let mut conn = intent_connection()?;
    ack_recovery_backup_notices_in(&mut conn, notices)
}

/// Associate an exact sibling backup path with active recovery fence `tokens`
/// BEFORE the first transactional download rename (`dest -> backup`), so
/// recovery after an interrupted replace maps each recovered file exclusively
/// to its own preserved backup without ambiguous directory scans.
pub fn record_sync_intent_backup(
    local: &str,
    remote: &str,
    tokens: &[String],
    backup_path: &str,
) -> Result<(), String> {
    if tokens.is_empty() || backup_path.is_empty() {
        return Ok(());
    }
    let mut conn = intent_connection()?;
    let pair = index_filename(local, remote);
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    for token in tokens {
        tx.execute(
            "INSERT OR IGNORE INTO intent_backup(token,pair,backup_path) VALUES(?1,?2,?3)",
            rusqlite::params![token, pair, backup_path],
        )
        .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())
}

/// Return the deduplicated exact backup path(s) previously bound to `tokens`
/// via [`record_sync_intent_backup`].
pub fn lookup_sync_intent_backups(
    local: &str,
    remote: &str,
    tokens: &[String],
) -> Result<Vec<String>, String> {
    if tokens.is_empty() {
        return Ok(Vec::new());
    }
    let conn = intent_connection()?;
    let pair = index_filename(local, remote);
    let mut stmt = conn
        .prepare("SELECT backup_path FROM intent_backup WHERE pair=?1 AND token=?2")
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for token in tokens {
        let rows = stmt
            .query_map(rusqlite::params![pair, token], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        for row in rows {
            let path = row.map_err(|e| e.to_string())?;
            if !out.contains(&path) {
                out.push(path);
            }
        }
    }
    Ok(out)
}

fn pending_intents_in(
    conn: &rusqlite::Connection,
    pair: &str,
) -> Result<HashMap<String, String>, String> {
    let mut stmt = conn
        .prepare("SELECT path,token FROM intents WHERE pair=?1 AND active=1")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([pair], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<HashMap<_, _>, _>>()
        .map_err(|e| e.to_string())
}

/// Exact spellings recorded in `intent_exact` for each currently active intent
/// row (`intents.path` -> exact spellings owned by that active token), so
/// recovery fencing targets only the exact pair that failed rather than an
/// independent Unicode twin sharing the same NFC form (7AYfRH).
fn pending_intent_exact_paths_in(
    conn: &rusqlite::Connection,
    pair: &str,
) -> Result<HashMap<String, Vec<String>>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT i.path, e.exact_path FROM intents i
             JOIN intent_exact e ON e.pair = i.pair AND e.token = i.token
             WHERE i.pair=?1 AND i.active=1",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([pair], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|e| e.to_string())?;
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for row in rows {
        let (norm, exact) = row.map_err(|e| e.to_string())?;
        out.entry(norm).or_default().push(exact);
    }
    Ok(out)
}

pub fn snapshot_sync_intents(local: &str, remote: &str) -> Result<HashMap<String, String>, String> {
    // Import recovery evidence before the frontend is allowed to replace its
    // journal with a fresh plan. An unreadable index must not become empty.
    load_sync_index_with_recovery(local, remote, true)?;
    let conn = intent_connection()?;
    let mut stmt = conn
        .prepare("SELECT path,token FROM intents WHERE pair=?1")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([index_filename(local, remote)], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<HashMap<_, _>, _>>()
        .map_err(|e| e.to_string())
}

#[cfg_attr(not(test), allow(dead_code))]
fn fence_index(index: &mut SyncIndex, pending: &HashMap<String, String>) {
    fence_index_with_exact(index, pending, &HashMap::new());
}

fn fence_index_with_exact(
    index: &mut SyncIndex,
    pending: &HashMap<String, String>,
    exact_by_nfc: &HashMap<String, Vec<String>>,
) {
    let mut recovery_keys: Vec<String> = Vec::new();
    let mut unverified_only: Vec<String> = Vec::new();
    let mut fallback_nfc: HashMap<&str, &str> = HashMap::new();
    let mut exact_set: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for (norm, token) in pending {
        if let Some(exacts) = exact_by_nfc.get(norm).filter(|v| !v.is_empty()) {
            for exact in exacts {
                recovery_keys.push(exact.clone());
                exact_set.insert(exact.as_str());
                index
                    .pending_recovery_tokens
                    .insert(exact.clone(), token.clone());
            }
        } else {
            recovery_keys.push(norm.clone());
            fallback_nfc.insert(norm.as_str(), token.as_str());
            index
                .pending_recovery_tokens
                .insert(norm.clone(), token.clone());
        }
    }
    for key in index.files.keys() {
        // Do NOT follow stored `remote_spellings` for exact fences here: an old
        // alias mapping can become stale once both NFC and NFD exist as
        // independent pairs, and `compare_files` already validates current pair
        // ownership before applying any recovery fence (7AaEWq).
        // For legacy NFC fallback fences, withhold deletion authority on
        // matching baseline keys (`unverified_keys`), but do NOT copy the NFC
        // fence token onto another spelling's key (`pending_recovery_tokens` /
        // `pending_recovery_keys`) so completing an independent NFD twin can
        // never retire the NFC pair's fence (7Abf1X).
        let matches_exact = exact_set.contains(key.as_str());
        let remote = index.remote_spellings.get(key);
        let matches_fallback = !fallback_nfc.is_empty()
            && (fallback_nfc.contains_key(nfc_path(key).as_str())
                || remote.is_some_and(|r| fallback_nfc.contains_key(nfc_path(r).as_str())));
        if matches_exact {
            recovery_keys.push(key.clone());
        } else if matches_fallback {
            unverified_only.push(key.clone());
        }
    }
    index.unverified_keys.extend(recovery_keys.iter().cloned());
    index.unverified_keys.extend(unverified_only);
    index.pending_recovery_keys.extend(recovery_keys);
}

#[cfg(test)]
fn save_index_with_intents_in(
    conn: &mut rusqlite::Connection,
    path: &Path,
    index: &SyncIndex,
    tokens: &[String],
) -> Result<(), String> {
    save_index_with_trust_in(conn, path, index, tokens, None)
}

/// [`save_index_with_intents_in`]; `page_target` for an index a page sent,
/// which knows nothing of the stored index's untrusted keys: the target
/// identity of the connection the run used, which the saved index records.
#[cfg(test)]
fn save_index_with_trust_in(
    conn: &mut rusqlite::Connection,
    path: &Path,
    index: &SyncIndex,
    tokens: &[String],
    page_target: Option<&str>,
) -> Result<(), String> {
    save_index_with_trust_and_fence_in(conn, path, index, tokens, &[], page_target, false, None)
}

/// Core index save; when `keep_active` is true, records the retirement tick and
/// writes the index without clearing `intents.active`, keeping the pre-created
/// recovery fence durable across a KeepBoth baseline drop (7AYfRC).
/// `conditional_retire_tokens` names previously observed alias/legacy fence
/// tokens that are retired ONLY if they still match `intents.token` at commit
/// time (`WHERE pair=?1 AND token=?2`), never disturbing a newer run's
/// replacement fence (7Aa1QT, 7Aa1Qx, 7Aa1RE). When `pre_commit_check` is
/// provided, it runs inside the immediate SQLite transaction (which serializes
/// all index readers and writers across processes) BOTH before writing the
/// index file AND after `atomic_write` before `tx.commit()`; if the post-write
/// recheck fails, the prior index file is restored under the same lock and the
/// transaction rolls back with all fences intact (7AaEWT, 7AaEWY, 7Aa1Qz).
#[allow(clippy::too_many_arguments)]
fn save_index_with_trust_and_fence_in(
    conn: &mut rusqlite::Connection,
    path: &Path,
    index: &SyncIndex,
    tokens: &[String],
    conditional_retire_tokens: &[String],
    page_target: Option<&str>,
    keep_active: bool,
    pre_commit_check: Option<&dyn Fn() -> Result<(), String>>,
) -> Result<(), String> {
    let pair = index_filename(&index.local_path, &index.remote_path);
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    use rusqlite::OptionalExtension;
    // The paths whose transfer this save completes: `completed` keeps NFC
    // paths for retirement and migration bookkeeping, while `completed_exact`
    // restricts stale-publication exemption to the exact keys the completed
    // intent rows actually own (7AWzYV).
    let mut completed = std::collections::HashSet::new();
    let mut completed_exact = std::collections::HashSet::new();
    for token in tokens {
        let path: Option<String> = tx
            .query_row(
                "SELECT path FROM intents WHERE pair=?1 AND token=?2",
                rusqlite::params![pair, token],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        match path {
            Some(path) => {
                let exact_rows: Vec<String> = {
                    let mut stmt = tx
                        .prepare("SELECT exact_path FROM intent_exact WHERE pair=?1 AND token=?2")
                        .map_err(|e| e.to_string())?;
                    let rows = stmt
                        .query_map(rusqlite::params![pair, token], |row| row.get(0))
                        .map_err(|e| e.to_string())?;
                    rows.collect::<Result<Vec<_>, _>>()
                        .map_err(|e| e.to_string())?
                };
                if exact_rows.is_empty() {
                    completed_exact.insert(path.clone());
                } else {
                    completed_exact.extend(exact_rows);
                }
                completed.insert(nfc_path(&path));
            }
            None => return Err("Sync intent was superseded; compare again".into()),
        }
    }
    if let Some(check) = pre_commit_check {
        check()?;
    }
    // The stored index as the last load read it: its version-1 keys the
    // migration rewrote are untrusted, and a run that never touched one would
    // otherwise republish it as a version-2 baseline (see
    // `retire_unproven_baselines`).
    let mut stored = read_sync_index_file(path)?;
    refuse_a_stale_publication(&tx, &pair, index, stored.as_ref(), tokens, &completed_exact)?;
    let mut index = index.clone();
    // Only a page save records the target; any other publisher's index says
    // nothing of which server it describes.
    index.target_identity = page_target.map(str::to_string);
    let on_disk = page_target.and(stored.clone());
    if let Some(target) = page_target {
        // The stored index as the page's load bound it: another target's is
        // no history of this one, and one with no target is untrusted.
        stored = bind_index_to_target(stored, target);
        // A page carries no trust state (`unverified_keys` does not cross IPC):
        // what is still untrusted is what the stored index says.
        index.unverified_keys = stored
            .as_ref()
            .map(|stored| stored.unverified_keys.clone())
            .unwrap_or_default();
        index.history_only_keys = stored
            .as_ref()
            .map(|stored| stored.history_only_keys.clone())
            .unwrap_or_default();
    } else {
        // AeroCloud's own history-only keys are written with the index
        // (`withheld_keys`), so they stay as history and are not retired.
        index.history_only_keys.clear();
    }
    let mut index = retire_unproven_baselines(&index, stored.as_ref(), &completed);
    if page_target.is_some() {
        // A page run is no cycle of the AeroCloud setup on the same folders:
        // what it wrote gives that setup no deletion authority, and what the
        // setup had is neither extended nor lost.
        index.setup_id = on_disk.as_ref().and_then(|disk| disk.setup_id.clone());
        index.withheld_keys = match on_disk.filter(|disk| disk.setup_id.is_some()) {
            Some(disk) => index
                .files
                .iter()
                .filter(|(key, entry)| {
                    disk.withheld_keys.contains(*key)
                        || !disk
                            .files
                            .get(*key)
                            .is_some_and(|before| same_entry(before, entry))
                })
                .map(|(key, _)| key.clone())
                .collect(),
            None => Default::default(),
        };
    }
    let files = &index.files;
    index.withheld_keys.retain(|key| files.contains_key(key));
    // A read point describes one reader's copy, never the stored file.
    index.read_seq = None;
    // Capture the prior on-disk index bytes before overwriting so any
    // post-rename failure (`sync_parent_dir` or `pre_commit_check`) can
    // restore the previous file while still holding the SQLite IMMEDIATE
    // writer lock (7Aa1Qz, 7Abf1Z).
    let previous_bytes = match std::fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("Failed to snapshot prior sync index: {e}")),
    };
    let data = index_file_bytes(index)?;
    if let Err(write_err) = atomic_write_checked(path, &data) {
        if matches!(write_err, AtomicWriteError::AfterRename(_)) {
            // `sync_parent_dir` failed after the rename already replaced `path`:
            // restore the prior index bytes while holding the SQLite IMMEDIATE
            // lock so the next load never sees the rejected candidate (7Abf1Z).
            rollback_index_file(path, previous_bytes.as_deref());
        }
        return Err(write_err.into_string());
    }
    let post_write_res: Result<(), String> = (|| {
        if let Some(check) = pre_commit_check {
            check()?;
        }
        let retired = if tokens.is_empty() {
            0
        } else {
            next_intent_tick(&tx)?
        };
        if !keep_active {
            for token in tokens.iter().chain(conditional_retire_tokens.iter()) {
                // Transfer any still-present (or access-errored) backups into
                // durable `recovery_backup_notices` BEFORE deleting `intent_backup`.
                transfer_intent_backups_to_notices_in_tx(&tx, &pair, Some(token))?;
                tx.execute(
                    "UPDATE intents SET active=0 WHERE pair=?1 AND token=?2",
                    rusqlite::params![pair, token],
                )
                .map_err(|e| e.to_string())?;
                tx.execute(
                    "DELETE FROM intent_backup WHERE pair=?1 AND token=?2",
                    rusqlite::params![pair, token],
                )
                .map_err(|e| e.to_string())?;
            }
        }
        // Preserve notices for any orphaned `intent_backup` rows BEFORE
        // dropping `intent_exact` and `intent_backup`, so `exact_path` is
        // still joinable during garbage collection.
        transfer_intent_backups_to_notices_in_tx(&tx, &pair, None)?;
        // A completed token keeps its begin tick while its intent row still
        // accepts it: a repeated save of the same snapshot is checked as the
        // first was. Ticks of tokens no row holds any more (a newer begin or a
        // quarantine replaced them) are dropped, so the table stays bounded by
        // the intent rows.
        tx.execute(
            "DELETE FROM intent_begun WHERE pair=?1
             AND token NOT IN (SELECT token FROM intents WHERE pair=?1)",
            rusqlite::params![pair],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "DELETE FROM intent_exact WHERE pair=?1
             AND token NOT IN (SELECT token FROM intents WHERE pair=?1)",
            rusqlite::params![pair],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "DELETE FROM intent_backup WHERE pair=?1
             AND token NOT IN (SELECT token FROM intents WHERE pair=?1)",
            rusqlite::params![pair],
        )
        .map_err(|e| e.to_string())?;
        for path in &completed {
            tx.execute(
                "INSERT INTO intent_retired(pair,path,seq) VALUES(?1,?2,?3)
                 ON CONFLICT(pair,path) DO UPDATE SET seq=excluded.seq",
                rusqlite::params![pair, path, retired],
            )
            .map_err(|e| e.to_string())?;
        }
        // Re-run `pre_commit_check` right before `tx.commit()` so a root swap
        // during the SQL updates still rolls back BOTH the index file and the
        // SQLite fence retirements (7Abf1Z).
        if let Some(check) = pre_commit_check {
            check()?;
        }
        Ok(())
    })();
    if let Err(err) = post_write_res {
        // Restore the prior index file while still holding the SQLite IMMEDIATE
        // writer lock so a failed SQL update or pre-commit check never leaves
        // the rejected candidate on disk.
        rollback_index_file(path, previous_bytes.as_deref());
        return Err(err);
    }
    if let Err(e) = tx.commit() {
        rollback_index_file(path, previous_bytes.as_deref());
        return Err(e.to_string());
    }
    Ok(())
}

fn same_entry(a: &SyncIndexEntry, b: &SyncIndexEntry) -> bool {
    a.size == b.size
        && a.modified == b.modified
        && a.is_dir == b.is_dir
        && a.uploaded_at == b.uploaded_at
}

/// The index to publish, without the baselines it would only carry over
/// untrusted. A key the version-2 migration rewrote proves no sync at that
/// path; it is in the publisher's `unverified_keys` (rebuilt at every load,
/// never written) until the publisher verifies it, as AeroCloud's
/// `verify_migrated_baseline` does when both sides are equal. A key still
/// unverified, whose entry is the one the stored index holds, was not touched
/// by the run that publishes; written as a current index it would become a
/// trusted baseline, and a file on one side only would read as a deletion. It
/// is dropped: the file is then new on the next Compare, copied rather than
/// deleted. A verified key, or an entry the run re-established, stays: by new
/// metadata, or by a completed transfer intent of this save (`completed`,
/// NFC paths), which proves it even when the metadata came out the same.
fn retire_unproven_baselines(
    index: &SyncIndex,
    stored: Option<&SyncIndex>,
    completed: &std::collections::HashSet<String>,
) -> SyncIndex {
    let mut index = index.clone();
    let Some(stored) = stored else {
        return index;
    };
    // A history-only key (an index with no target) is as unproven here as
    // a migrated one: published as is, it would become this target's
    // deletion authority.
    let unproven: Vec<String> = index
        .unverified_keys
        .iter()
        .chain(index.history_only_keys.iter())
        .cloned()
        .collect();
    for key in unproven {
        if completed.contains(&nfc_path(&key)) {
            continue;
        }
        let carried_over = match (index.files.get(&key), stored.files.get(&key)) {
            (Some(published), Some(loaded)) => same_entry(published, loaded),
            _ => false,
        };
        if carried_over {
            index.files.remove(&key);
        }
    }
    index
}

/// Save an index a page sent (`save_sync_index_cmd`) for the target
/// `target`: its untrusted keys are the stored index's, since the page cannot
/// carry them, and the saved index records `target`. `conditional_retire_tokens`
/// retires observed alias/legacy recovery fences only if their exact token is
/// still current (7Aa1Qx, 7Aa1RE). `dav_folder` is the folder binding the
/// backend derived from the native GUI connection (review on #1712): it
/// replaces whatever the page sent, so a GUI history records the folder it
/// was made in exactly as an AeroCloud one does.
pub fn save_sync_index_from_page(
    index: &SyncIndex,
    tokens: &[String],
    conditional_retire_tokens: &[String],
    target: &str,
    dav_folder: Option<&str>,
) -> Result<(), String> {
    let mut index = index.clone();
    index.dav_folder = dav_folder.map(str::to_string);
    let path = sync_index_dir()?.join(index_filename(&index.local_path, &index.remote_path));
    save_index_with_trust_and_fence_in(
        &mut intent_connection()?,
        &path,
        &index,
        tokens,
        conditional_retire_tokens,
        Some(target),
        false,
        None,
    )
}

#[cfg(test)]
static FAIL_NEXT_INDEX_SAVE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, String>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

#[cfg(test)]
pub(crate) struct FailNextIndexSaveGuard {
    pair_key: String,
}

#[cfg(test)]
impl Drop for FailNextIndexSaveGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = FAIL_NEXT_INDEX_SAVE.lock() {
            map.remove(&self.pair_key);
        }
    }
}

/// Inject one failure at the `save_sync_index_with_intents` boundary scoped to
/// `(local_path, remote_path)`, so callers (`drop_baseline_for`) exercise real
/// error propagation without interfering with unrelated parallel tests
/// (7AOzFj).
#[cfg(test)]
pub(crate) fn fail_next_sync_index_save_for_test(
    local_path: &str,
    remote_path: &str,
    message: &str,
) -> FailNextIndexSaveGuard {
    let pair_key = index_filename(local_path, remote_path);
    if let Ok(mut map) = FAIL_NEXT_INDEX_SAVE.lock() {
        map.insert(pair_key.clone(), message.to_string());
    }
    FailNextIndexSaveGuard { pair_key }
}

pub fn save_sync_index_with_intents(index: &SyncIndex, tokens: &[String]) -> Result<(), String> {
    save_sync_index_with_intents_checked(index, tokens, &[], None)
}

/// Why a publication is refused when another run published in between.
pub(crate) const INDEX_CHANGED: &str = "Sync index changed since this run read it; compare again";

/// Whether the index stored at `path` is still the one dated `read`; None is
/// that nothing was stored, and nothing still is.
fn is_dated(path: &Path, read: Option<DateTime<Utc>>) -> Result<bool, String> {
    Ok(read_sync_index_file(path)?.map(|now| now.last_sync) == read)
}

/// Whether no other run published the index of the same folders since `index`
/// was read, as [`save_sync_index_if_unchanged`] asks before it writes.
pub(crate) fn sync_index_is_as_read(index: &SyncIndex) -> Result<bool, String> {
    let path = sync_index_dir()?.join(index_filename(&index.local_path, &index.remote_path));
    is_dated(&path, index.stored_date)
}

/// [`save_sync_index`], unless another run published the index of the same
/// folders since `index` was read: then nothing is written, and it returns
/// false. Two processes (the app, the CLI) can run a cycle of the same pair at
/// once. A publisher dates its index, this one too, and `index` has the date the
/// file had (`stored_date`); one that only drops a baseline does not, and is what
/// [`refuse_a_stale_publication`] sees. For a save before the transfers, which
/// would put an older baseline over the newer one without having synced
/// anything.
pub(crate) fn save_sync_index_if_unchanged(index: &mut SyncIndex) -> Result<bool, String> {
    index.last_sync = Utc::now();
    match save_sync_index_read_at(index, &[], &[], index.stored_date, None) {
        Err(e) if e == INDEX_CHANGED => Ok(false),
        saved => {
            saved?;
            index.stored_date = Some(index.last_sync);
            Ok(true)
        }
    }
}

/// [`save_sync_index_with_intents_checked`], refused with [`INDEX_CHANGED`]
/// unless the stored index is still the one dated `read`, the one the run
/// started from. `index` has a date of its own, for the other runs to see.
pub(crate) fn save_sync_index_read_at(
    index: &SyncIndex,
    tokens: &[String],
    conditional_retire_tokens: &[String],
    read: Option<DateTime<Utc>>,
    pre_commit_check: Option<&dyn Fn() -> Result<(), String>>,
) -> Result<(), String> {
    let path = sync_index_dir()?.join(index_filename(&index.local_path, &index.remote_path));
    let dated = std::cell::Cell::new(false);
    let check = || {
        // Called again after the write, when the file holds `index` itself.
        if !dated.replace(true) && !is_dated(&path, read)? {
            return Err(INDEX_CHANGED.to_string());
        }
        pre_commit_check.map_or(Ok(()), |check| check())
    };
    save_sync_index_with_intents_checked(index, tokens, conditional_retire_tokens, Some(&check))
}

/// Add to the stored index of `ours`' folders the uploads that never settled
/// (`unsent`), and change nothing else in it. For a run whose own index was
/// refused with [`INDEX_CHANGED`]: without them the next run would take the last
/// send, possibly torn, for the newer copy. An index that does not serve this
/// profile or `dav` folder is left alone: this run's next one does not read it.
pub(crate) fn add_unsent_to_stored_index(
    ours: &SyncIndex,
    unsent: HashMap<String, SyncIndexEntry>,
    dav_folder: Option<&DavFolderTarget>,
) -> Result<(), String> {
    if unsent.is_empty() {
        return Ok(());
    }
    let path = sync_index_dir()?.join(index_filename(&ours.local_path, &ours.remote_path));
    let mut conn = intent_connection()?;
    // The reservation every publisher holds: nobody writes between the read
    // and the write.
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let mut index = match read_sync_index_file(&path)? {
        Some(index) => index,
        None => {
            let mut index = SyncIndex::new(ours.local_path.clone(), ours.remote_path.clone());
            index.profile_id = ours.profile_id.clone();
            index.dav_folder = ours.dav_folder.clone();
            index
        }
    };
    if !history_serves(index.profile_id.as_deref(), ours.profile_id.as_deref())
        || !history_serves_dav_folder(index.dav_folder.as_deref(), dav_folder)
    {
        return Ok(());
    }
    // As in every other save: a key only the migration vouches for is not
    // written back as a baseline.
    let unverified = std::mem::take(&mut index.unverified_keys);
    index.files.retain(|key, _| !unverified.contains(key));
    index
        .cloud_receipts
        .retain(|key, _| !unverified.contains(key));
    index.withheld_keys.retain(|key| !unverified.contains(key));
    for (key, entry) in unsent {
        index.cloud_receipts.remove(&key);
        index.files.insert(key, entry);
    }
    index.last_sync = Utc::now();
    atomic_write(&path, &index_file_bytes(index)?)?;
    tx.commit().map_err(|e| e.to_string())
}

/// Like [`save_sync_index_with_intents`], with optional
/// `conditional_retire_tokens` (observed alias/legacy fence tokens retired only
/// if still current; 7Aa1QT) and an optional `pre_commit_check` executed inside
/// the immediate SQLite transaction before AND after writing the index file
/// (used to revalidate `LocalRootIdentity` across publication; 7AaEWT, 7AaEWY,
/// 7Aa1Qz).
pub fn save_sync_index_with_intents_checked(
    index: &SyncIndex,
    tokens: &[String],
    conditional_retire_tokens: &[String],
    pre_commit_check: Option<&dyn Fn() -> Result<(), String>>,
) -> Result<(), String> {
    #[cfg(test)]
    {
        let pair_key = index_filename(&index.local_path, &index.remote_path);
        if let Some(err) = FAIL_NEXT_INDEX_SAVE
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&pair_key))
        {
            return Err(err);
        }
    }
    let path = sync_index_dir()?.join(index_filename(&index.local_path, &index.remote_path));
    save_index_with_trust_and_fence_in(
        &mut intent_connection()?,
        &path,
        index,
        tokens,
        conditional_retire_tokens,
        None,
        false,
        pre_commit_check,
    )
}

/// Atomically persist an updated sync index (e.g. dropping a KeepBoth baseline)
/// while keeping the pre-created recovery fence tokens active (`active = 1`)
/// and recording the retirement tick so stale writers cannot restore the
/// dropped baseline (7AYfRC).
pub fn save_sync_index_keeping_active_fences(
    index: &SyncIndex,
    tokens: &[String],
) -> Result<(), String> {
    #[cfg(test)]
    {
        let pair_key = index_filename(&index.local_path, &index.remote_path);
        if let Some(err) = FAIL_NEXT_INDEX_SAVE
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&pair_key))
        {
            return Err(err);
        }
    }
    let path = sync_index_dir()?.join(index_filename(&index.local_path, &index.remote_path));
    save_index_with_trust_and_fence_in(
        &mut intent_connection()?,
        &path,
        index,
        tokens,
        &[],
        None,
        true,
        None,
    )
}

/// Bytes at stake for one classified path: the larger side, directories zero.
/// Mirrors the frontend adapter (`recursiveCompare.ts`), which prices a bucket
/// row the same way, so the summary and the rows reconcile exactly.
fn compare_path_bytes(local: Option<&FileInfo>, remote: Option<&FileInfo>) -> u64 {
    let side = |info: Option<&FileInfo>| match info {
        Some(f) if !f.is_dir => f.size,
        _ => 0,
    };
    side(local).max(side(remote))
}

/// Positive evidence that a current pair converged despite an older baseline.
/// Size-only equality is insufficient: it would hide a same-size local edit
/// whose timestamp is correctly tracked against the local baseline.
fn current_pair_converged(local: &FileInfo, remote: &FileInfo, options: &CompareOptions) -> bool {
    if local.is_dir || remote.is_dir {
        return local.is_dir && remote.is_dir;
    }
    if options.compare_checksum {
        match digests_equal(local, remote) {
            Some(equal) => return equal,
            None if options.strict_checksum => return false,
            None => {}
        }
    }
    options.compare_size
        && options.compare_timestamp
        && options.modify_window.compares_times()
        && local.size == remote.size
        && local
            .modified
            .zip(remote.modified)
            .is_some_and(|(l, r)| l.timestamp() == r.timestamp())
}

/// Whether both sides changed since `cached` to one and the same file. An
/// upload that never settled is not such a file, however equal it looks.
fn converged_since(
    local: &FileInfo,
    remote: &FileInfo,
    cached: &SyncIndexEntry,
    options: &CompareOptions,
) -> bool {
    !local.is_dir
        && !remote.is_dir
        && cached.modified != Some(UNSETTLED_BASELINE)
        && (local_changed_since(local, cached, options.compare_size)
            || remote_changed_since(remote, cached, options))
        && current_pair_converged(local, remote, options)
}

pub(crate) fn nfc_path(path: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    path.nfc().collect()
}

enum NfcHit<'a> {
    None,
    One(&'a str),
    Many,
}

fn nfc_hit<'a>(by_nfc: &HashMap<String, Vec<&'a str>>, path: &str) -> NfcHit<'a> {
    match by_nfc.get(&nfc_path(path)).map(Vec::as_slice) {
        Some([key]) => NfcHit::One(key),
        Some([]) | None => NfcHit::None,
        Some(_) => NfcHit::Many,
    }
}

enum ParentPrefix {
    /// This prefix has one remote spelling, already a full relative path.
    Known {
        remote: String,
        local_alias: Option<String>,
    },
    /// Nothing in the baseline names this prefix. Keep its local component.
    KeepComponent,
    /// Two spellings, or a file standing where a directory has to be.
    Defer,
}

enum AncestorHit {
    One { local: String, remote: String },
    Many,
}

fn note_ancestor(ancestors: &mut HashMap<String, AncestorHit>, local: &str, remote: &str) {
    let nfc = nfc_path(local);
    match ancestors.get(&nfc) {
        Some(AncestorHit::One {
            local: prev_local,
            remote: prev_remote,
        }) if prev_local == local && prev_remote == remote => return,
        Some(AncestorHit::Many) => return,
        Some(AncestorHit::One { .. }) => {}
        None => {
            ancestors.insert(
                nfc,
                AncestorHit::One {
                    local: local.to_string(),
                    remote: remote.to_string(),
                },
            );
            return;
        }
    }
    ancestors.insert(nfc, AncestorHit::Many);
}

/// Baseline lookup for one incremental pass.
///
/// Built once. Each watcher path then resolves against these maps. Scanning
/// `files` and normalizing every key per path repeats the whole index for
/// every event.
pub(crate) struct RemoteKeyIndex<'a> {
    index: &'a SyncIndex,
    by_nfc: HashMap<String, Vec<&'a str>>,
    /// Canonical local ancestor -> its exact local and remote spellings.
    /// Multiple distinct pairs for one form remain ambiguous.
    ancestors: HashMap<String, AncestorHit>,
}

impl<'a> RemoteKeyIndex<'a> {
    pub(crate) fn build(index: &'a SyncIndex) -> Self {
        let by_nfc = index_keys_by_nfc(index);
        let mut ancestors = HashMap::new();
        for key in index.files.keys() {
            let remote = index
                .remote_spellings
                .get(key)
                .map(String::as_str)
                .unwrap_or(key.as_str());
            let local_parts: Vec<_> = key.split('/').collect();
            let remote_parts: Vec<_> = remote.split('/').collect();
            for depth in 1..local_parts.len().min(remote_parts.len()) {
                note_ancestor(
                    &mut ancestors,
                    &local_parts[..depth].join("/"),
                    &remote_parts[..depth].join("/"),
                );
            }
        }
        Self {
            index,
            by_nfc,
            ancestors,
        }
    }

    /// Remote relative path of a watcher key, including a file the baseline
    /// has never stored.
    ///
    /// A new child has no full-key spelling. Each parent is resolved through
    /// `remote_spellings`, one NFC-equal directory key, or the parent spelling
    /// of one descendant. `None` means that parent is ambiguous, or a file
    /// stands where the directory would have to be: the incremental pass then
    /// leaves the path for the full scan instead of creating the local
    /// spelling beside the remote tree.
    pub(crate) fn project(&self, local_key: &str) -> Option<String> {
        self.project_checked(local_key, |_, _| true)
    }

    pub(crate) fn project_checked(
        &self,
        local_key: &str,
        mut alias_is_safe: impl FnMut(&str, &str) -> bool,
    ) -> Option<String> {
        if let Some(spelled) = self.index.remote_spellings.get(local_key) {
            return Some(spelled.clone());
        }
        if self.index.files.contains_key(local_key) {
            return Some(local_key.to_string());
        }
        match nfc_hit(&self.by_nfc, local_key) {
            NfcHit::Many => return None,
            NfcHit::One(key) if key != local_key => {
                return alias_is_safe(local_key, key).then(|| {
                    self.index
                        .remote_spellings
                        .get(key)
                        .cloned()
                        .unwrap_or_else(|| key.to_string())
                });
            }
            NfcHit::One(_) => return Some(local_key.to_string()),
            NfcHit::None => {}
        }
        if !local_key.contains('/') {
            return Some(local_key.to_string());
        }
        let mut remote = String::new();
        let mut local_prefix = String::new();
        let parts: Vec<&str> = local_key.split('/').collect();
        for (i, part) in parts.iter().enumerate() {
            if i + 1 == parts.len() {
                remote = if remote.is_empty() {
                    (*part).to_string()
                } else {
                    format!("{remote}/{part}")
                };
                break;
            }
            if !local_prefix.is_empty() {
                local_prefix.push('/');
            }
            local_prefix.push_str(part);
            match self.resolve_parent(&local_prefix) {
                ParentPrefix::Defer => return None,
                ParentPrefix::Known {
                    remote: path,
                    local_alias,
                } => {
                    if local_alias
                        .as_deref()
                        .is_some_and(|alias| !alias_is_safe(&local_prefix, alias))
                    {
                        return None;
                    }
                    remote = path;
                }
                ParentPrefix::KeepComponent => {
                    remote = if remote.is_empty() {
                        (*part).to_string()
                    } else {
                        format!("{remote}/{part}")
                    };
                }
            }
        }
        Some(remote)
    }

    fn resolve_parent(&self, local_prefix: &str) -> ParentPrefix {
        if let Some(spelled) = self.index.remote_spellings.get(local_prefix) {
            return ParentPrefix::Known {
                remote: spelled.clone(),
                local_alias: None,
            };
        }
        if let Some(entry) = self.index.files.get(local_prefix) {
            return if entry.is_dir {
                ParentPrefix::Known {
                    remote: local_prefix.to_string(),
                    local_alias: None,
                }
            } else {
                ParentPrefix::Defer
            };
        }
        match nfc_hit(&self.by_nfc, local_prefix) {
            NfcHit::Many => return ParentPrefix::Defer,
            NfcHit::One(key) => {
                if !self.index.files.get(key).is_some_and(|entry| entry.is_dir) {
                    return ParentPrefix::Defer;
                }
                return ParentPrefix::Known {
                    remote: self
                        .index
                        .remote_spellings
                        .get(key)
                        .cloned()
                        .unwrap_or_else(|| key.to_string()),
                    local_alias: Some(key.to_string()),
                };
            }
            NfcHit::None => {}
        }
        match self.ancestors.get(&nfc_path(local_prefix)) {
            Some(AncestorHit::Many) => ParentPrefix::Defer,
            Some(AncestorHit::One { local, remote }) => ParentPrefix::Known {
                remote: remote.clone(),
                local_alias: (local != local_prefix).then(|| local.clone()),
            },
            None => ParentPrefix::KeepComponent,
        }
    }
}

#[cfg(test)]
mod remote_projection_tests {
    use super::{RemoteKeyIndex, SyncIndex, SyncIndexEntry};

    fn project(key: &str, index: &SyncIndex) -> Option<String> {
        RemoteKeyIndex::build(index).project(key)
    }

    fn index() -> SyncIndex {
        SyncIndex::new("local".to_string(), "remote".to_string())
    }

    /// CodeRabbit CLI on the integrated delta of #1561: the view of a baseline
    /// that serves no one keeps the recovery keys and the read point it was
    /// loaded at, so a stale publication after it is still refused, and none
    /// of the files.
    #[test]
    fn a_recovery_only_view_keeps_the_recovery_keys_and_the_read_point() {
        let mut loaded = index();
        loaded.profile_id = Some("p".to_string());
        loaded.files.insert("a.txt".to_string(), file());
        loaded.pending_recovery_keys.insert("a.txt".to_string());
        loaded.read_seq = Some(41);
        loaded.stored_date = Some(loaded.last_sync);
        let stored_date = loaded.stored_date;
        let view = super::recovery_only_view(loaded).expect("a pending recovery");
        assert!(view.files.is_empty());
        assert_eq!(view.read_seq, Some(41));
        assert_eq!(view.stored_date, stored_date);
        assert_eq!(view.profile_id.as_deref(), Some("p"));
        let keys = std::collections::HashSet::from(["a.txt".to_string()]);
        assert_eq!(view.pending_recovery_keys, keys);
        assert_eq!(view.unverified_keys, keys);
        let mut idle = index();
        idle.read_seq = Some(41);
        assert!(super::recovery_only_view(idle).is_none());
    }

    fn dir() -> SyncIndexEntry {
        SyncIndexEntry {
            size: 0,
            modified: None,
            is_dir: true,
            uploaded_at: None,
        }
    }

    fn file() -> SyncIndexEntry {
        SyncIndexEntry {
            size: 2,
            modified: None,
            is_dir: false,
            uploaded_at: None,
        }
    }

    #[test]
    fn a_new_child_uses_the_stored_parent_spelling() {
        let mut index = index();
        index.files.insert("cafe\u{301}".to_string(), dir());
        index
            .remote_spellings
            .insert("cafe\u{301}".to_string(), "café".to_string());
        assert_eq!(
            project("cafe\u{301}/new.txt", &index).as_deref(),
            Some("café/new.txt")
        );
    }

    #[test]
    fn a_new_directory_keeps_its_name_under_the_projected_parent() {
        let mut index = index();
        index.files.insert("cafe\u{301}".to_string(), dir());
        index
            .remote_spellings
            .insert("cafe\u{301}".to_string(), "café".to_string());
        assert_eq!(
            project("cafe\u{301}/newdir/a.txt", &index).as_deref(),
            Some("café/newdir/a.txt")
        );
    }

    #[test]
    fn a_legacy_directory_key_projects_the_new_child() {
        let mut index = index();
        index.files.insert("café".to_string(), dir());
        assert_eq!(
            project("cafe\u{301}/new.txt", &index).as_deref(),
            Some("café/new.txt")
        );
    }

    #[test]
    fn a_legacy_file_key_lends_its_parent_spelling() {
        let mut index = index();
        index.files.insert("café/old.txt".to_string(), file());
        assert_eq!(
            project("cafe\u{301}/new.txt", &index).as_deref(),
            Some("café/new.txt")
        );
    }

    #[test]
    fn a_new_tree_keeps_the_local_spelling() {
        let index = index();
        assert_eq!(
            project("cafe\u{301}/new.txt", &index).as_deref(),
            Some("cafe\u{301}/new.txt")
        );
    }

    #[test]
    fn exact_parent_wins_among_two_spellings() {
        let mut index = index();
        index.files.insert("café".to_string(), dir());
        index.files.insert("cafe\u{301}".to_string(), dir());
        assert_eq!(
            project("cafe\u{301}/new.txt", &index).as_deref(),
            Some("cafe\u{301}/new.txt")
        );
    }

    #[test]
    fn a_file_standing_in_for_the_parent_defers() {
        let mut index = index();
        index.files.insert("café".to_string(), file());
        assert_eq!(project("cafe\u{301}/new.txt", &index), None);
    }

    #[test]
    fn two_descendant_parent_spellings_defer() {
        let mut index = index();
        index.files.insert("café/a.txt".to_string(), file());
        index.files.insert("cafe\u{301}/b.txt".to_string(), file());
        assert_eq!(project("cafe\u{301}/new.txt", &index), None);
    }
}

/// Spellings to store with `files`.
///
/// Starts from the previous map and drops a key the new baseline no longer
/// has. A delete removes its proven baseline key first, so this drop
/// removes the mapping as well. A comparison that stayed records its remote
/// spelling only when the two sides differ. A row that is not in `files`,
/// while its twin key stayed, must not erase that twin: a one-sided skip of
/// the remote spelling is not a delete of the local key.
pub(crate) fn spellings_after_baseline(
    comparisons: &[FileComparison],
    prior: Option<&HashMap<String, String>>,
    files: &HashMap<String, SyncIndexEntry>,
) -> HashMap<String, String> {
    let mut spellings = prior.cloned().unwrap_or_default();
    spellings.retain(|key, _| files.contains_key(key));
    for comparison in comparisons {
        if comparison.name_match_blocked || !files.contains_key(&comparison.relative_path) {
            continue;
        }
        match comparison.remote_relative_path.as_deref() {
            Some(remote) if remote != comparison.relative_path => {
                spellings.insert(comparison.relative_path.clone(), remote.to_string());
            }
            _ => {
                spellings.remove(&comparison.relative_path);
            }
        }
    }
    spellings
}

/// Index keys grouped by NFC form. Built once per classify so a legacy
/// spelling lookup does not normalize the whole index for every file.
fn index_keys_by_nfc(index: &SyncIndex) -> HashMap<String, Vec<&str>> {
    let mut groups: HashMap<String, Vec<&str>> = HashMap::new();
    for key in index.files.keys() {
        groups.entry(nfc_path(key)).or_default().push(key.as_str());
    }
    groups
}

/// Real paths, including implicit directories on providers that omit them.
fn inventory_prefixes(files: &HashMap<String, FileInfo>) -> std::collections::HashSet<String> {
    let mut prefixes = std::collections::HashSet::new();
    for key in files.keys() {
        prefixes.insert(key.clone());
        for (offset, _) in key.match_indices('/') {
            prefixes.insert(key[..offset].to_string());
        }
    }
    prefixes
}

fn alias_has_other_owner(
    alias: &str,
    paired: &str,
    prefixes: &std::collections::HashSet<String>,
) -> bool {
    let mut prefix = String::new();
    for (candidate, actual) in alias.split('/').zip(paired.split('/')) {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(candidate);
        if candidate != actual && prefixes.contains(&prefix) {
            return true;
        }
    }
    false
}

/// Baseline key that may prove this pair was synced.
///
/// Writes after canonical pairing use the projected local path. An older
/// index can still be keyed by the remote spelling, because migration only
/// rewrites separators. An exact verified local key wins. Otherwise one
/// legacy key is trusted only when it is the single index key NFC-equal to
/// the remote path and that key was not rewritten by the separator migration.
/// Two NFC twins are ambiguous. An unverified exact local key is not a
/// deletion proof and does not fall through to a twin.
fn trusted_baseline_key<'a>(
    index: &'a SyncIndex,
    by_nfc: &HashMap<String, Vec<&'a str>>,
    local_path: &str,
    remote_path: &str,
) -> Option<&'a str> {
    if let Some((key, _)) = index.files.get_key_value(local_path) {
        if index.unverified_keys.contains(key) {
            return None;
        }
        return Some(key.as_str());
    }
    let group = by_nfc.get(&nfc_path(remote_path))?;
    let [key] = group.as_slice() else {
        return None;
    };
    if index.unverified_keys.contains(*key) {
        None
    } else {
        Some(*key)
    }
}

/// Classify a local/remote pair into difference rows plus the summary above.
///
/// This holds the loop `build_comparison_results_with_index` used to own; that
/// entry point stays as a thin wrapper so the sync engine keeps receiving the
/// rows it decides on, while the compare commands return the full report.
pub fn classify_with_summary(
    local_files: HashMap<String, FileInfo>,
    remote_files: HashMap<String, FileInfo>,
    options: &CompareOptions,
    index: Option<&SyncIndex>,
) -> CompareReport {
    let mut results = Vec::new();
    let mut mirrored = Vec::new();
    let mut identical_local_files = Vec::new();
    let mut summary = CompareSummary {
        examined_count: 0,
        identical_count: 0,
        examined_bytes: 0,
        identical_bytes: 0,
    };
    // Validated by the commands that accept options from outside.
    let backup_dir = options.parsed_backup_dir().ok().flatten();
    let pairs = crate::sync_names::pair_paths(&local_files, &remote_files);
    let excludes = options.excludes_or_everything();
    let index_by_nfc = index.map(index_keys_by_nfc);
    let mut recovery_exact: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut recovery_by_nfc: HashMap<String, Vec<&str>> = HashMap::new();
    if let Some(index) = index {
        // Not every unverified key: one the separator migration rewrote has
        // no interrupted writer behind it, and its equal pair may converge.
        // A key a caller has since taken out of `unverified_keys` is no
        // longer held either. Retain exact spellings WITHOUT blindly expanding
        // through stored `remote_spellings` (which may be stale once both
        // spellings exist as independent pairs; 7AYfRH, review 6213921265
        // sync.rs:5206).
        for key in index
            .pending_recovery_keys
            .iter()
            .filter(|key| index.unverified_keys.contains(*key))
        {
            recovery_exact.insert(key.as_str());
            recovery_by_nfc
                .entry(nfc_path(key))
                .or_default()
                .push(key.as_str());
        }
    }
    let local_prefixes = inventory_prefixes(&local_files);
    let remote_prefixes = inventory_prefixes(&remote_files);
    // Remote-only rows are owned by their recorded remote identity, not by
    // whichever local key happens to have that literal spelling.
    let mut index_by_remote: HashMap<&str, Vec<&str>> = HashMap::new();
    if let Some(index) = index {
        for key in index.files.keys() {
            let remote = index.remote_spellings.get(key).unwrap_or(key);
            index_by_remote.entry(remote).or_default().push(key);
        }
    }

    for pair in pairs {
        // Baselines are keyed by the actual (or projected) LOCAL spelling.
        let path = pair.local_path.clone();
        // Reject paths with traversal components
        if validate_relative_path(&path).is_err() {
            tracing::warn!("Skipping entry with invalid relative path: {}", path);
            continue;
        }

        let local = pair.local.as_ref().and_then(|p| local_files.get(p));
        let remote = pair.remote.as_ref().and_then(|p| remote_files.get(p));

        let is_dir = local.or(remote).is_some_and(|f| f.is_dir);
        if options.leaves_out(
            &excludes,
            backup_dir.as_ref(),
            &path,
            &pair.remote_path,
            is_dir,
        ) {
            continue;
        }

        // Apply size/age filters
        if should_filter(local, options) || should_filter(remote, options) {
            continue;
        }

        let is_dir =
            local.map(|f| f.is_dir).unwrap_or(false) || remote.map(|f| f.is_dir).unwrap_or(false);

        // The same resolved key feeds change detection and `previously_synced`.
        // A migration key that could not be vouched for, and an ambiguous
        // legacy spelling, are both absent.
        let baseline_key = match (index, index_by_nfc.as_ref()) {
            (Some(idx), Some(groups)) => {
                let selected = if local.is_none() && remote.is_some() {
                    match index_by_remote
                        .get(pair.remote_path.as_str())
                        .map(Vec::as_slice)
                    {
                        Some([key]) if !idx.unverified_keys.contains(*key) => Some(*key),
                        Some(_) => None,
                        None => trusted_baseline_key(idx, groups, &path, &pair.remote_path),
                    }
                } else {
                    trusted_baseline_key(idx, groups, &path, &pair.remote_path)
                };
                selected.filter(|key| {
                    let recorded = idx.remote_spellings.get(*key);
                    // A literal remote twin is not the mapped counterpart.
                    if remote.is_some() && recorded.is_some_and(|p| p != &pair.remote_path) {
                        return false;
                    }
                    // Explicit correspondence is evidence. Bare NFC fallback
                    // must not borrow another current file's exact key.
                    recorded.is_some_and(|p| p == &pair.remote_path)
                        || *key == path
                        || *key == pair.remote_path
                        || (!alias_has_other_owner(key, &path, &local_prefixes)
                            && !alias_has_other_owner(key, &pair.remote_path, &remote_prefixes))
                })
            }
            _ => None,
        };

        // Check if we can use the index for conflict detection
        let status = if pair.blocked {
            SyncStatus::Conflict
        } else if let (Some(idx), Some(l), Some(r)) = (index, local, remote) {
            let cached = baseline_key.and_then(|key| idx.files.get(key));
            if l.is_dir != r.is_dir {
                SyncStatus::Conflict
            } else if l.is_dir && r.is_dir {
                // The rule compare_file_pair applies, which this branch used
                // to bypass: a directory present on both sides is identical.
                // Its size and mtime are not content and never agree across
                // sides (0 locally, 4096 on a typical SFTP server), so against
                // the baseline one side always looked changed, and a synced
                // folder flipped between upload and download every cycle.
                //
                // Directory classification takes precedence over the baseline:
                // a directory needs no file change detection to be judged.
                SyncStatus::Identical
            } else if options.compare_checksum
                && compare_file_pair(Some(l), Some(r), options) == SyncStatus::Conflict
            {
                // A baseline without content hashes cannot override a known
                // checksum conflict or a requested strict-checksum refusal.
                SyncStatus::Conflict
            } else if cached.is_none_or(|entry| entry.modified != Some(UNSETTLED_BASELINE))
                && current_pair_converged(l, r, options)
            {
                // The baseline describes history. It cannot make a positively
                // equal current pair divergent simply because both changed.
                // An unsettled upload is different: its baseline deliberately
                // forces change detection even if size and time now match.
                SyncStatus::Identical
            } else if let Some(cached) = cached {
                // Honor compare_size: a deferred-size crypt overlay reports
                // compare_size=false (plaintext local size never equals on-wire
                // ciphertext size), so size is not a reliable change signal for
                // it and comparing it would flag every file as changed every
                // cycle. Such providers fall back to timestamp only.
                // The baseline's time is a LOCAL mtime, the one the transfer
                // left on the local file (read when it ended, after any time
                // stamp), so the local side is read with two local clocks:
                // under a size-only pair window it would stop seeing a
                // same-size local edit, and the remote change would then
                // overwrite it.
                let local_changed = local_changed_since(l, cached, options.compare_size);
                let remote_changed = remote_changed_since(r, cached, options);

                if local_changed && remote_changed {
                    // Both sides changed since last sync → true conflict
                    SyncStatus::Conflict
                } else if !local_changed && !remote_changed {
                    SyncStatus::Identical
                } else if local_changed {
                    SyncStatus::LocalNewer
                } else {
                    SyncStatus::RemoteNewer
                }
            } else {
                // File not in index → fall back to normal comparison
                compare_file_pair(local, remote, options)
            }
        } else {
            compare_file_pair(local, remote, options)
        };

        // An interrupted writer may still be alive. Equal scan metadata alone
        // cannot retire its generation. Expose a conflict requiring an explicit
        // verified transfer, rather than silently hiding a fence forever.
        // Match by exact spelling first, and fall back to NFC only when no
        // other current file owns the fenced spelling (genuine alias, not an
        // independent Unicode twin, 7AYfRH, 7AaEWr). Collect the exact matched
        // recovery key(s) onto the row so verified writeback retires only what
        // this pair actually owned (including one-sided alias recovery downloads).
        let mut matched_recovery_keys: Vec<String> = Vec::new();
        let mut push_recovery_key = |k: &str| {
            if !matched_recovery_keys.iter().any(|existing| existing == k) {
                matched_recovery_keys.push(k.to_string());
            }
        };
        if !is_dir && !pair.blocked {
            if recovery_exact.contains(path.as_str()) {
                push_recovery_key(&path);
            }
            if recovery_exact.contains(pair.remote_path.as_str()) {
                push_recovery_key(&pair.remote_path);
            }
            // Genuine-alias mapping: only extend via stored `remote_spellings`
            // when this pair currently owns BOTH spellings (review 6213921265,
            // sync.rs:5206).
            if let Some(idx) = index {
                if idx.remote_spellings.get(&path).map(String::as_str)
                    == Some(pair.remote_path.as_str())
                {
                    if recovery_exact.contains(path.as_str()) {
                        push_recovery_key(&path);
                    }
                    if recovery_exact.contains(pair.remote_path.as_str()) {
                        push_recovery_key(&pair.remote_path);
                    }
                }
            }
            for nfc_key in [nfc_path(&path), nfc_path(&pair.remote_path)] {
                if let Some(keys) = recovery_by_nfc.get(&nfc_key) {
                    for k in keys {
                        if !alias_has_other_owner(k, &path, &local_prefixes)
                            && !alias_has_other_owner(k, &pair.remote_path, &remote_prefixes)
                        {
                            push_recovery_key(k);
                        }
                    }
                }
            }
        }
        let matched_recovery_tokens: Vec<String> = if let Some(idx) = index {
            let mut toks: Vec<String> = Vec::new();
            for k in &matched_recovery_keys {
                if let Some(tok) = idx.pending_recovery_tokens.get(k) {
                    if !toks.iter().any(|existing| existing == tok) {
                        toks.push(tok.clone());
                    }
                }
            }
            toks
        } else {
            Vec::new()
        };
        let recovery_required = !is_dir
            && !pair.blocked
            && local.is_some()
            && remote.is_some()
            && !matched_recovery_keys.is_empty();
        let status = if recovery_required {
            SyncStatus::Conflict
        } else {
            status
        };

        // Check if this file was in the sync index (previously synced).
        // For bidirectional sync: a local_only/remote_only file that was previously synced
        // means the OTHER side intentionally deleted it.
        // History only (an index with no target, see `history_only_keys`)
        // detects changes but grants no deletion.
        // Also withhold deletion authority whenever an active recovery fence
        // matched this one-sided row so an interrupted alias transfer copies
        // rather than deleting the surviving side (7Abf1T).
        // Gone from one side, the copy left may hold edits the other side never
        // had: when it changed since the baseline, by the rules read above for
        // a file on both sides, or when the baseline is an upload that never
        // settled. A two-way sync copies it, a one-way one leaves it where it
        // is. A folder's date is not content.
        let holds_unsent_edits = |entry: &SyncIndexEntry| {
            let changed = match (local, remote) {
                (Some(l), None) => local_changed_since(l, entry, options.compare_size),
                (None, Some(r)) => remote_changed_since(r, entry, options),
                _ => return false,
            };
            !is_dir && (changed || entry.modified == Some(UNSETTLED_BASELINE))
        };
        let previously_synced = matched_recovery_keys.is_empty()
            && baseline_key.is_some_and(|key| {
                index.is_none_or(|index| {
                    !index.history_only_keys.contains(key)
                        && !index.files.get(key).is_some_and(holds_unsent_edits)
                })
            });

        // Read before the push below moves `status` into the row.
        let is_identical = status == SyncStatus::Identical;
        let has_new_version = is_identical
            && index
                .zip(baseline_key)
                .and_then(|(index, key)| index.files.get(key))
                .zip(local.zip(remote))
                .is_some_and(|(entry, (l, r))| converged_since(l, r, entry, options));

        if !is_identical || is_dir {
            let sync_reason = if recovery_required {
                "Interrupted sync: choose a transfer direction to verify this pair before restoring deletion history".to_string()
            } else {
                generate_sync_reason(&status, local, remote, is_dir)
            };
            results.push(FileComparison {
                local_relative_path: Some(pair.local_path),
                remote_relative_path: Some(pair.remote_path),
                name_match_blocked: pair.blocked,
                relative_path: path,
                status,
                local_info: local.cloned(),
                remote_info: remote.cloned(),
                is_dir,
                sync_reason,
                previously_synced,
                baseline_key: baseline_key.map(str::to_string),
                recovery_fence_keys: matched_recovery_keys,
                recovery_fence_tokens: matched_recovery_tokens,
            });
        } else {
            if options.collect_identical_files && !pair.blocked {
                if let Some(local_info) = local {
                    identical_local_files.push((pair.local_path.clone(), local_info.clone()));
                }
            }
            if !pair.blocked && (pair.local_path != pair.remote_path || has_new_version) {
                // Same file, under two spellings or in a version the baseline does
                // not have. Omitting it from the rows is what keeps Compare quiet.
                // The baseline still has to learn the remote spelling, or a later
                // edit stats a path that was never written, and the version, or a
                // later deletion reads the copy left as edited.
                mirrored.push(FileComparison {
                    local_relative_path: Some(pair.local_path),
                    remote_relative_path: Some(pair.remote_path),
                    name_match_blocked: false,
                    relative_path: path,
                    status,
                    local_info: local.cloned(),
                    remote_info: remote.cloned(),
                    is_dir: false,
                    sync_reason: String::new(),
                    previously_synced,
                    baseline_key: baseline_key.map(str::to_string),
                    recovery_fence_keys: Vec::new(),
                    recovery_fence_tokens: Vec::new(),
                });
            }
        }

        // The counts travel while the identical rows do not: this is the only
        // place that still sees the files the filter above omits.
        let at_stake = compare_path_bytes(local, remote);
        summary.examined_count += 1;
        summary.examined_bytes = summary.examined_bytes.saturating_add(at_stake);
        if is_identical {
            summary.identical_count += 1;
            summary.identical_bytes = summary.identical_bytes.saturating_add(at_stake);
        }
    }

    results.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    CompareReport {
        differences: results,
        summary,
        modify_window: options.modify_window,
        mirrored,
        left_out: Vec::new(),
        identical_local_files,
    }
}

/// Whether the local file changed since the baseline `cached` recorded it:
/// the rule [`classify_with_summary`] reads the local side with. The
/// baseline's time is a local mtime (see there), so it is read with
/// [`ModifyWindow::LOCAL`] whatever the remote keeps; the size counts only
/// when `compare_size`. AeroCloud's incremental pass asks the same question
/// before it asks the remote anything, so the two cannot drift.
pub fn local_changed_since(local: &FileInfo, cached: &SyncIndexEntry, compare_size: bool) -> bool {
    (compare_size && local.size != cached.size)
        || (local.modified.is_some()
            && cached.modified.is_some()
            && !timestamps_equal(local.modified, cached.modified, ModifyWindow::LOCAL))
}

/// Whether the remote file changed since the baseline `cached` recorded it:
/// the rule [`classify_with_summary`] reads the remote side with.
fn remote_changed_since(
    remote: &FileInfo,
    cached: &SyncIndexEntry,
    options: &CompareOptions,
) -> bool {
    (options.compare_size && remote.size != cached.size)
        || (remote.modified.is_some()
            && cached.modified.is_some()
            && !timestamps_equal(remote.modified, cached.modified, options.modify_window)
            && !stamped_by_our_upload(remote.modified, cached.modified, cached.uploaded_at))
}

/// Whether a remote date that differs from the baseline is the one the server
/// stamped on our own upload of this file (Requested 125). A provider that
/// cannot keep a file's date dates it at the upload, after the baseline's local
/// date, and the file would then read as changed remotely forever. A date after
/// the upload is an edit, and so is one older than the baseline: a replacement
/// that kept an older date. Without a record of our upload it proves nothing,
/// and neither does an upload that never settled. No margin for a server's
/// clock: one running ahead reads as changed, as before.
fn stamped_by_our_upload(
    remote: Option<DateTime<Utc>>,
    baseline: Option<DateTime<Utc>>,
    uploaded_at: Option<DateTime<Utc>>,
) -> bool {
    match (remote, baseline, uploaded_at) {
        (Some(remote), Some(baseline), Some(uploaded_at)) => {
            baseline != UNSETTLED_BASELINE && remote > baseline && remote <= uploaded_at
        }
        _ => false,
    }
}

/// Enhanced comparison that uses the sync index to detect true conflicts.
/// If both local and remote changed since the index snapshot, it's a Conflict.
///
/// Thin wrapper over `classify_with_summary` for the sync engine, which
/// decides on rows and never needs the summary.
pub fn build_comparison_results_with_index(
    local_files: HashMap<String, FileInfo>,
    remote_files: HashMap<String, FileInfo>,
    options: &CompareOptions,
    index: Option<&SyncIndex>,
) -> Vec<FileComparison> {
    classify_with_summary(local_files, remote_files, options, index).differences
}

// ============ Phase 2: Error Taxonomy ============

/// Classification of sync errors for structured handling
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SyncErrorKind {
    /// Network connectivity issue (timeout, DNS, connection reset)
    Network,
    /// Authentication failure (invalid credentials, expired token)
    Auth,
    /// Path not found (file/directory doesn't exist)
    PathNotFound,
    /// Permission denied (insufficient privileges)
    PermissionDenied,
    /// Storage quota exceeded
    QuotaExceeded,
    /// This one file is larger than the destination accepts for a single
    /// file (a plan's per-file limit, or an upload endpoint's request size,
    /// HTTP 413). The account may have room: other files keep going, and
    /// retrying the same file never succeeds.
    FileTooLarge,
    /// Rate limit hit (too many requests)
    RateLimit,
    /// Operation timed out
    Timeout,
    /// File is locked or in use
    FileLocked,
    /// Disk full or I/O error
    DiskError,
    /// Unclassified error
    Unknown,
}

/// Structured sync error with classification and retry hint
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncErrorInfo {
    pub kind: SyncErrorKind,
    pub message: String,
    pub retryable: bool,
    pub file_path: Option<String>,
}

thread_local! {
    /// Set while [`classify_untrusted_text`] runs on this thread.
    static UNTRUSTED_TEXT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// [`classify_sync_error`] for text that may hold a server's: the generic
/// class only, never an FTP status read from the native envelope's phrase,
/// which a server can quote (a 425 reply holding `FTP status 553: command
/// rejected` stays a retryable 425).
fn classify_untrusted_text(raw: &str) -> SyncErrorInfo {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            UNTRUSTED_TEXT.with(|flag| flag.set(false));
        }
    }
    UNTRUSTED_TEXT.with(|flag| flag.set(true));
    let _reset = Reset;
    classify_sync_error(raw, None)
}

/// Is this an FTP status code, rather than the same digits inside a sentence?
///
/// The text arriving here is usually an error that has already been wrapped, so
/// it reads "Path not found: 553 Can't open that file". Anchoring on the start
/// of the string alone would never match and would silently disable the rule.
///
/// Accepting the digits after any colon is not safe either: "upload stalled:
/// 553 bytes" is a byte count, and treating it as a reply code would make a
/// transient failure permanent and take away a retry that belongs. Nothing in
/// the shape of the text separates the two, and "553" is not special: any
/// three-digit number can appear as a count.
///
/// So the prefix has to be one WE produce. `ProviderError`'s Display labels are
/// a closed set defined in `providers::types`, and prose from anywhere else
/// does not match one. An unrecognised prefix fails closed, leaving the error
/// retryable, which is the safe direction: not preventing a refusal costs a
/// wasted attempt, wrongly preventing a retry costs a transfer.
///
/// This puts a requirement on the providers that they cannot see from where
/// they stand: whatever a provider writes after its `ProviderError` label, the
/// server's reply has to come FIRST, with nothing of ours in between. It has
/// been broken once, by `providers::ftp`'s own error messages starting to name
/// the operation ahead of the reply, and the only symptom was that this
/// function quietly stopped recognising anything. Nothing failed, because
/// failing closed here means going back to the old behaviour.
///
/// The contract is invisible from both ends: a provider has no reason to think
/// anyone parses the SHAPE of its message, and this function cannot tell that
/// the shape changed. It is written down at both ends for that reason, and the
/// test that guards it compares a wrapped message against the same failure
/// unwrapped, because asserting an expected value here only measures what we
/// already believed.
fn mentions_ftp_status(lowered: &str, code_and_space: &str) -> bool {
    if opens_with_status(lowered, code_and_space) {
        return true;
    }
    // The envelope `FtpManager::safe_ftp_error` puts on every refused reply in
    // place of its text: `FTP status 553: command rejected`. The phrase is the
    // native code's own, whatever wrapper or path comes before it, but a
    // server can write it too: text that may hold a server's (an IPC
    // boundary's `IpcError::Other`) never gets a status from it.
    if !UNTRUSTED_TEXT.with(std::cell::Cell::get)
        && lowered.contains(&format!(
            "ftp status {}: command rejected",
            code_and_space.trim_end()
        ))
    {
        return true;
    }
    // Lowercased forms of the `#[error("...: {0}")]` labels in
    // `providers::types::ProviderError`. Anything else that ends in ": " is
    // someone's sentence, not our wrapper.
    const OUR_LABELS: &[&str] = &[
        "connection failed: ",
        "authentication failed: ",
        "path not found: ",
        "permission denied: ",
        "file too large: ",
        "storage quota exceeded: ",
        "path already exists: ",
        "directory not empty: ",
        "invalid path: ",
        "invalid configuration: ",
        "operation not supported: ",
        "transfer failed: ",
        "network error: ",
        "parse error: ",
        "server error: ",
        "io error: ",
        "connection lost: ",
        "read-only endpoint: ",
        "unknown error: ",
    ];
    OUR_LABELS.iter().any(|label| {
        lowered
            .find(label)
            .is_some_and(|at| opens_with_status(&lowered[at + label.len()..], code_and_space))
    })
}

/// True when `rest` OPENS with the status, in either shape this system puts on
/// the wire.
///
/// `550 ` is the reply as the server sent it. `[550]` is the same reply after a
/// provider renders it, which `providers::ftp` does for every failure it
/// classifies, and the bracket is the reason six rules in this file could not
/// match a real message: each looked for the digits followed by a space, and
/// that shape never produces one. It was not uniformly dead, which is worse
/// than dead: a server that echoes its own code inside the text, as in
/// `[550] 550 Failed to open file.`, made the old needle match by accident, so
/// the classification worked against one server and silently stopped against
/// another.
///
/// Both shapes are anchored rather than searched for. The message carries a
/// path the user chose, and a file named `[404] note.txt` must not be read as a
/// status; `classification_text` already removes the paths it can recognise,
/// and a relative path with a space is documented there as the case it cannot.
/// Anchoring is what keeps this rule out of that gap instead of relying on it.
fn opens_with_status(rest: &str, code_and_space: &str) -> bool {
    if rest.starts_with(code_and_space) {
        return true;
    }
    let code = code_and_space.trim_end();
    rest.strip_prefix('[')
        .and_then(|r| r.strip_prefix(code))
        .is_some_and(|r| r.starts_with(']'))
}

/// The status needle as the branches below use it: the anchored shapes, plus
/// every POSITION in which a provider actually renders a status code.
///
/// This used to be `lowered.contains("550 ")`, and the comment above it said
/// the loose half was known and waiting on a measurement: this function
/// classifies for every provider, `mentions_ftp_status` anchors on our own
/// `ProviderError` labels, and nobody had established the shape the other
/// providers produce. Anchoring without that would have switched off six
/// working classifications and looked like a clean green.
///
/// The measurement was taken, over every `ProviderError` construction site in
/// `providers/`, and the shapes are few. A status is rendered:
///
///   `Upload failed (403): body`      parenthesised, the most common by far
///   `Box commit failed (HTTP 403)`   parenthesised with the scheme
///   `HTTP 403: body`                 after the scheme
///   `Download failed with status: 403`
///   `Auth check response: status=403`
///   `Media item creation failed (code 403): body`
///   `OIDC discovery returned 403`
///   `Box API error 403: body`        after the word `error`
///   `403: body`                      opening a payload, after `: `
///   `550 Failed to open file.`       the FTP reply verbatim, at the start
///   `[550] ...`                      the same reply once `providers::ftp` renders it
///
/// and a number that is NOT a status is rendered `after 550 of 1024 bytes`,
/// `553 bytes`, `at byte 550: HTTP 500`, `upload part 403 failed (500)`,
/// `chunk 401-500`, `Segment 552 upload failed`. The two sets are told apart by
/// WHAT PRECEDES THE DIGITS, not by where they sit, so this accepts the
/// measured status positions and nothing else.
///
/// The direction of each mistake is worth stating, because they are not
/// symmetric. A needle that stops matching sends a permanent refusal to
/// `Unknown`, which is retryable: the transfer is attempted three times and
/// then reported. A needle that matches a byte count sends a transient failure
/// to a non-retryable kind, and the executors break on `!retryable`: the work
/// is DROPPED. Retrying something permanent costs two attempts; not retrying
/// something transient costs the file.
fn mentions_status(lowered: &str, code_and_space: &str) -> bool {
    if mentions_ftp_status(lowered, code_and_space) {
        return true;
    }
    let code = code_and_space.trim_end();
    let mut from = 0;
    while let Some(at) = lowered[from..].find(code) {
        let start = from + at;
        let end = start + code.len();
        if status_position(lowered, start, end) {
            return true;
        }
        from = start + 1;
    }
    false
}

/// Whether the digits at `start..end` sit where a provider puts a status.
///
/// Both sides are checked. What FOLLOWS separates `403` the status from `4030`
/// and from `401-500`; what PRECEDES separates it from a byte count, a part
/// number and a segment index, which is the half the old `contains` had none of.
fn status_position(lowered: &str, start: usize, end: usize) -> bool {
    // The native envelope's phrase (`FTP status 552: command rejected`) in
    // text that may hold a server's is not a status: a server can quote it
    // (see `classify_untrusted_text`), here as in `mentions_ftp_status`.
    if UNTRUSTED_TEXT.with(std::cell::Cell::get) && lowered[..start].ends_with("ftp status ") {
        return false;
    }
    // A status ends the token. `-` and `/` are excluded because `chunk 401-500`
    // and `attempt 401/3` are ranges, and `.` because `1.403` is a number.
    let ends_token = match lowered[end..].chars().next() {
        None => true,
        Some(c) => matches!(c, ' ' | ':' | ')' | ']' | ',' | ';' | '"' | '\n'),
    };
    if !ends_token {
        return false;
    }
    // Every prefix here was read off a real format string in `providers/`.
    //
    // `[` is deliberately NOT among them, and the repository's own test is why.
    // `[550]` is a real shape, the one `providers::ftp` renders, but it is
    // already recognised by `mentions_ftp_status`, which accepts it ANCHORED:
    // at the start of the message or immediately after one of our own labels.
    // Accepting it anywhere would classify a file the user named
    // `[404] note.txt`, and `a_path_that_looks_like_a_status_does_not_decide_
    // the_classification` fails when it does. That test caught this exact
    // widening while this change was being written, which is the whole reason
    // it exists: a bracket in a message is a status only where a provider puts
    // one, and a user can put one anywhere.
    const STATUS_PREFIXES: &[&str] = &[
        "http ",
        "http/1.1 ",
        "(",
        "(http ",
        "(code ",
        "status: ",
        "status ",
        "status=",
        "returned ",
        "error ",
        "code ",
        ": ",
    ];
    let before = &lowered[..start];
    STATUS_PREFIXES
        .iter()
        .any(|prefix| before.ends_with(prefix))
}

/// A token that opens with a filesystem root, and so is a name somebody chose
/// rather than anything a server said.
///
/// The test is where the token STARTS, not whether it contains a separator.
/// `i/o error` contains a slash and is a reason, not a path, and the disk-error
/// branch matches on exactly that string: a rule written as "contains a slash"
/// would silently take `i/o error` out of every message and move those failures
/// to `Unknown`, which is retryable. The narrower rule was checked against that
/// case before being kept.
fn looks_like_a_path(token: &str) -> bool {
    if token.starts_with('/')
        || token.starts_with("./")
        || token.starts_with("../")
        || token.starts_with("~/")
    {
        return true;
    }
    // A Windows path: `c:\\users\\...`, already lowercased by the caller.
    let mut chars = token.chars();
    match (chars.next(), chars.next(), chars.next()) {
        (Some(drive), Some(':'), Some('\\')) | (Some(drive), Some(':'), Some('/')) => {
            drive.is_ascii_alphabetic()
        }
        _ => false,
    }
}

/// The part of an error message that is safe to classify: everything except the
/// paths.
///
/// Classification here is done by searching the message for words, and a
/// message contains two kinds of text with opposite properties. The reason is
/// the server's or the operating system's, and its vocabulary is what these
/// branches are looking for. The path is a name the USER chose, and it can
/// contain any word at all, including every word this function keys on.
///
/// So a directory decided the retry. Measured, before this existed:
/// `uploading /srv/quota-reports/x.csv: connection reset` matched `quota` and
/// came out non-retryable, where the same failure without the path came out
/// `Network` and retryable. `/srv/oauth/token.json` did the same through `auth`
/// inside `oauth`. A transient error paired with an ordinary folder name
/// stopped being retried at all, and the executors break on `!retryable`, so
/// the file was silently left behind by the sync.
///
/// The exposure arrived with the messages that now name the path they were
/// working on, which is a real improvement to what the user reads and, in the
/// same string, an entrance for this. Both halves live on the same line, and
/// only the classifier needs the path gone: `raw` is still what the caller is
/// shown, so nothing the user reads loses anything.
///
/// The caller's own `file_path` is dropped as well when it appears as a whole
/// token, because a relative path is not recognisable by shape and the caller
/// is the authority on what it was operating on.
fn classification_text(raw: &str, file_path: Option<&str>) -> String {
    // Names listed after the marker are the user's, same as a path, and a
    // spaced name has no shape that the token rule below can drop. The marker
    // is the cut: what follows is still in the text the user reads.
    let raw = crate::providers::types::without_unclassified_items(raw);
    let named = file_path.unwrap_or_default().to_lowercase();
    // The caller's path is removed as a SUBSTRING, before anything is split on
    // whitespace, because a path may contain spaces and most of them do. Token
    // by token, `/srv/My Quota/x.csv` arrives as `/srv/my` and `quota/x.csv)`:
    // the first is dropped for its leading slash and the second is not, since
    // it neither starts like a path nor equals the whole path. `quota` survived
    // and the third branch matched it, so the defect this function exists to
    // remove came straight back on any path with a space in it.
    //
    // What this does NOT cover is stated rather than papered over. The path in
    // the message is not always the one the caller named: the upload executor
    // passes `entry.local_path` while the message may carry the remote one, and
    // a spaced path matching no `file_path` has no shape to recognise. Widening
    // the shape rule to catch those would delete reasons along with paths, and
    // `i/o error` is the standing proof that such a rule can look right and be
    // silently wrong. Classifying on typed data instead of on rendered text is
    // the real fix and is tracked separately.
    let lowered = raw.to_lowercase();
    let stripped = if named.is_empty() {
        lowered
    } else {
        lowered.replace(&named, " ")
    };
    stripped
        .split_whitespace()
        .filter(|token| {
            // Trailing punctuation is the sentence's, not the path's, and
            // `doing()` closes with a bracket, so `quota/report.csv)` has to
            // compare equal to the path the caller named.
            let bare = token.trim_end_matches([':', ',', ';', '.', ')', '"', '\'']);
            !looks_like_a_path(bare) && (named.is_empty() || bare != named)
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The sync error kind of an OS error kind, where the kind says enough. The
/// rest (`Other`, `InvalidData`, ...) is left to the message.
fn sync_error_of_os_kind(kind: std::io::ErrorKind) -> Option<(SyncErrorKind, bool)> {
    use std::io::ErrorKind as K;
    Some(match kind {
        K::StorageFull => (SyncErrorKind::DiskError, false),
        // A quota, not a full disk: its own kind (CodeRabbit, #1520).
        K::QuotaExceeded => (SyncErrorKind::QuotaExceeded, false),
        K::FileTooLarge => (SyncErrorKind::FileTooLarge, false),
        K::PermissionDenied | K::ReadOnlyFilesystem => (SyncErrorKind::PermissionDenied, false),
        K::NotFound => (SyncErrorKind::PathNotFound, false),
        K::TimedOut => (SyncErrorKind::Timeout, true),
        K::ResourceBusy => (SyncErrorKind::FileLocked, true),
        K::ConnectionRefused
        | K::HostUnreachable
        | K::NetworkUnreachable
        | K::NetworkDown
        | K::AddrNotAvailable => (SyncErrorKind::Network, true),
        k if crate::providers::types::os_error_kind_closes_the_session(k) => {
            (SyncErrorKind::Network, true)
        }
        _ => return None,
    })
}

#[cfg(test)]
thread_local! {
    /// Every line `ipc_error_message` hands to the native log on this thread,
    /// as written, for a test to read the log without a global subscriber.
    pub(crate) static IPC_LOG_LINES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Where a command error says how it was classified: `[sync-error:<kind>:<retryable>]`.
const IPC_KIND_TAG: &str = "[sync-error:";

/// Where a command error came from, as native code knows it. The boundary
/// (`provider_commands::ipc_result`) renders the page's message, its markers,
/// its status and its classification tag from the variant alone; text never
/// decides any of them. A server can write any sentence, so a cancellation, a
/// restricted character, an FTP status or a marker is only ever one of the
/// typed variants, made where the native code produced it.
#[derive(Debug)]
pub(crate) enum IpcError {
    /// A cancellation the native side made (`ProviderError::Cancelled`, a
    /// command's own Stop).
    Cancelled,
    /// `ProviderError::RestrictedChar`, which the page localizes
    /// (`localizeRestrictedCharError`).
    RestrictedChar {
        ch_display: String,
        provider: String,
    },
    /// An FTP reply refused, by the code the native reply parser read.
    FtpStatus(u16),
    /// A marker a page branches on (`CONNECTION_CHANGED`), from a typed
    /// native source: `ProviderError::TargetChanged`, a target pin.
    Marker(&'static str),
    /// Text with no typed origin (any other provider error included): the
    /// generic class only, read from it; the text is never shown.
    Other(String),
}

impl From<String> for IpcError {
    fn from(text: String) -> Self {
        IpcError::Other(text)
    }
}

impl From<&str> for IpcError {
    fn from(text: &str) -> Self {
        IpcError::Other(text.to_owned())
    }
}

impl From<crate::providers::ProviderError> for IpcError {
    fn from(error: crate::providers::ProviderError) -> Self {
        use crate::providers::ProviderError;
        match error {
            ProviderError::Cancelled => IpcError::Cancelled,
            ProviderError::RestrictedChar {
                ch_display,
                provider,
            } => IpcError::RestrictedChar {
                ch_display,
                provider,
            },
            ProviderError::TargetChanged => IpcError::Marker("CONNECTION_CHANGED"),
            ProviderError::FtpRefused { code, .. } => IpcError::FtpStatus(code),
            other => IpcError::Other(other.to_string()),
        }
    }
}

impl From<&crate::transfer_dag::error::TransferError> for IpcError {
    fn from(error: &crate::transfer_dag::error::TransferError) -> Self {
        use crate::transfer_dag::error::TransferErrorKind;
        match error.kind {
            TransferErrorKind::Cancelled => IpcError::Cancelled,
            TransferErrorKind::TargetChanged => IpcError::Marker("CONNECTION_CHANGED"),
            _ => IpcError::Other(error.message.clone()),
        }
    }
}

impl From<&crate::transfer_domain::TransferFailure> for IpcError {
    fn from(failure: &crate::transfer_domain::TransferFailure) -> Self {
        use crate::transfer_domain::TransferFailureKind;
        match failure.kind {
            TransferFailureKind::Cancelled => IpcError::Cancelled,
            TransferFailureKind::TargetChanged => IpcError::Marker("CONNECTION_CHANGED"),
            _ => IpcError::Other(failure.message.clone()),
        }
    }
}

impl IpcError {
    /// [`From<ProviderError>`] for an error the caller keeps.
    pub(crate) fn of(error: &crate::providers::ProviderError) -> Self {
        use crate::providers::ProviderError;
        match error {
            ProviderError::Cancelled => IpcError::Cancelled,
            ProviderError::RestrictedChar {
                ch_display,
                provider,
            } => IpcError::RestrictedChar {
                ch_display: ch_display.clone(),
                provider: provider.clone(),
            },
            ProviderError::TargetChanged => IpcError::Marker("CONNECTION_CHANGED"),
            ProviderError::FtpRefused { code, .. } => IpcError::FtpStatus(*code),
            other => IpcError::Other(other.to_string()),
        }
    }

    /// What the error holds, for a test that checks what the boundary drops.
    #[cfg(test)]
    pub(crate) fn text(&self) -> String {
        match self {
            IpcError::Other(text) => text.clone(),
            other => format!("{other:?}"),
        }
    }

    /// The error of a GUI target pin (`ProviderState::pin_gui_target` and the
    /// pins built on it). Its every text is native code's own, made from
    /// constants (`CONNECTION_CHANGED_MARKER`, `ProviderError::TargetChanged`)
    /// and never from a server's reply, so the marker it opens with is a typed
    /// fact of this source. Only a pin's error is read this way.
    pub(crate) fn from_native_pin(text: String) -> Self {
        if text.starts_with(crate::provider_commands::CONNECTION_CHANGED_MARKER) {
            return IpcError::Marker("CONNECTION_CHANGED");
        }
        IpcError::Other(text)
    }

    /// A legacy FTP manager error (`crate::ftp`): the refused reply's code
    /// when the manager typed one (`FtpManagerError::Refused`).
    pub(crate) fn from_ftp(error: &anyhow::Error) -> Self {
        match error.downcast_ref::<crate::ftp::FtpManagerError>() {
            Some(crate::ftp::FtpManagerError::Refused { code }) => IpcError::FtpStatus(*code),
            _ => IpcError::Other(error.to_string()),
        }
    }
}

/// The error a sync runner's command hands to the page, from where it came.
///
/// A provider's or server's text (a JSON `detail`, an HTML page) can hold an
/// opaque token no pattern recognizes, so none of it crosses: the page gets a
/// fixed message for the error's kind, the FTP status the native parser read,
/// the marker of a typed source, and the classification, which
/// `classify_transfer_error` reads back from the tag instead of guessing from
/// prose. The native log gets the same and the command's name, never any of
/// the text: a configured log target forwards warnings to the webview too,
/// and redaction cannot recognize an unlabelled token.
pub(crate) fn ipc_error_render(command: &str, error: &IpcError) -> String {
    let (message, line) = ipc_error_parts(command, error);
    #[cfg(test)]
    IPC_LOG_LINES.with(|lines| lines.borrow_mut().push(line.clone()));
    tracing::warn!("{line}");
    message
}

/// [`ipc_error_render`] without the log line, for a transfer event that
/// reports the failure the command's own return logs.
pub(crate) fn ipc_error_text(command: &str, error: &IpcError) -> String {
    ipc_error_parts(command, error).0
}

/// The page's message and the native log line of `error`.
fn ipc_error_parts(command: &str, error: &IpcError) -> (String, String) {
    let (info, human, marker, status) = match error {
        IpcError::Cancelled => (
            classify_sync_error("Transfer cancelled", None),
            "Transfer cancelled by user".to_owned(),
            None,
            String::new(),
        ),
        IpcError::RestrictedChar {
            ch_display,
            provider,
        } => {
            let text = format!("Restricted character {ch_display} is not allowed by {provider}");
            (classify_sync_error(&text, None), text, None, String::new())
        }
        IpcError::FtpStatus(code) => {
            let info = classify_sync_error(&format!("FTP status {code}: command rejected"), None);
            let human = kind_message(&info.kind).to_owned();
            (info, human, None, format!(" (FTP {code})"))
        }
        IpcError::Marker(marker) => {
            // Classified as the page reads it, with its colon: the bare word
            // is no refusal (`is_target_changed_text`), and would be read as
            // a generic, retryable failure.
            let info = if *marker == crate::providers::seen_local::MARKER {
                classify_sync_error(crate::providers::seen_local::CHANGED, None)
            } else {
                classify_sync_error(&format!("{marker}: "), None)
            };
            let human = match *marker {
                crate::providers::seen_local::MARKER => crate::providers::seen_local::CHANGED,
                "CONNECTION_CHANGED" => "The connection changed; reconnect and compare again",
                _ => kind_message(&info.kind),
            };
            (info, human.to_owned(), Some(*marker), String::new())
        }
        IpcError::Other(text) => {
            let info = classify_untrusted_text(text);
            let human = kind_message(&info.kind).to_owned();
            (info, human, None, String::new())
        }
    };
    let prefix = marker
        .map(|marker| format!("{marker}: "))
        .unwrap_or_default();
    let kind = serde_json::to_value(&info.kind)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".into());
    let line = format!(
        "{command} failed: {kind}{status}, retryable {} (the server's text is not kept)",
        info.retryable
    );
    let message = format!(
        "{prefix}{human}{status} {IPC_KIND_TAG}{kind}:{}]",
        info.retryable
    );
    (message, line)
}

/// [`ipc_error_render`] of text with no typed origin (an event's message, a
/// bulk file's): the generic class only.
pub(crate) fn ipc_error_message(command: &str, raw: &str) -> String {
    ipc_error_render(command, &IpcError::Other(raw.to_owned()))
}

/// The fixed message of each error kind, as the page shows it.
fn kind_message(kind: &SyncErrorKind) -> &'static str {
    match kind {
        SyncErrorKind::Network => "Network error",
        SyncErrorKind::Auth => "Authentication failed",
        SyncErrorKind::PathNotFound => "Path not found",
        SyncErrorKind::PermissionDenied => "Permission denied",
        SyncErrorKind::QuotaExceeded => "Storage quota exceeded",
        SyncErrorKind::FileTooLarge => "File too large for the destination",
        SyncErrorKind::RateLimit => "Rate limit reached",
        SyncErrorKind::Timeout => "Operation timed out",
        SyncErrorKind::FileLocked => "File is locked",
        SyncErrorKind::DiskError => "Disk error",
        SyncErrorKind::Unknown => "Operation failed",
    }
}

/// [`classify_sync_error`] for an error a page received from a command: the
/// classification [`ipc_error_message`] made from the full text when the
/// message ends with its tag, the text's own otherwise.
pub fn classify_ipc_error(raw: &str, file_path: Option<&str>) -> SyncErrorInfo {
    let tagged = raw
        .trim_end()
        .strip_suffix(']')
        .and_then(|head| head.rsplit_once(IPC_KIND_TAG))
        .and_then(|(_, tag)| tag.split_once(':'))
        .and_then(|(kind, retryable)| {
            let kind: SyncErrorKind =
                serde_json::from_value(serde_json::Value::String(kind.to_owned())).ok()?;
            Some((kind, retryable.parse::<bool>().ok()?))
        });
    match tagged {
        Some((kind, retryable)) => SyncErrorInfo {
            kind,
            message: raw.to_owned(),
            retryable,
            file_path: file_path.map(str::to_owned),
        },
        None => classify_sync_error(raw, file_path),
    }
}

/// The plan-limit kind that a typed `ProviderError` label names where the
/// text starts or behind wrappers only (`upload failed: File too large:
/// ...`). The label is ours and decides: the server reason quoted after it
/// can name the other limit ("over quota" inside a file-size refusal), and
/// the substring checks below would then stop the whole batch for one file.
/// Read on the text as given, like the changed-target marker: removing the
/// caller's path first could remove the label. Twin: `typedLimitKind` in
/// `src/utils/transferErrorClassifier.ts`.
fn typed_limit_kind(raw: &str) -> Option<SyncErrorKind> {
    let lower = raw.to_lowercase();
    [
        ("file too large: ", SyncErrorKind::FileTooLarge),
        ("storage quota exceeded: ", SyncErrorKind::QuotaExceeded),
    ]
    .into_iter()
    .filter_map(|(label, kind)| lower.find(label).map(|at| (at, kind)))
    .min_by_key(|(at, _)| *at)
    .filter(|(at, _)| crate::providers::types::is_wrappers_only(&lower[..*at]))
    .map(|(_, kind)| kind)
}

pub fn classify_sync_error(raw: &str, file_path: Option<&str>) -> SyncErrorInfo {
    // A changed target is decided by its marker, on the text as given and
    // before anything is taken out of it: the caller's path is removed below
    // as a substring, and a file named `a`, or one named after the refusal's
    // own first words, used to strip the words that decide and leave a
    // retryable kind. The marker counts where the text starts or behind
    // wrappers only: the operation that failed, or the window, may have put
    // its own words in front (`upload failed: ...`). A marker inside
    // something the error names, a remote path for one, is not the refusal.
    // The refusal is final for this session: the same write is refused again.
    if crate::providers::types::is_target_changed_text(raw) {
        return SyncErrorInfo {
            kind: SyncErrorKind::Auth,
            message: raw.to_string(),
            retryable: false,
            file_path: file_path.map(|s| s.to_string()),
        };
    }
    // The saved file stays until a new comparison: the same download is refused
    // again.
    if raw.contains(crate::providers::seen_local::CHANGED) {
        return SyncErrorInfo {
            kind: SyncErrorKind::Unknown,
            message: raw.to_string(),
            retryable: false,
            file_path: file_path.map(|s| s.to_string()),
        };
    }
    let lower = classification_text(raw, file_path);

    // An OS error is classified by its code before any text: the text is the
    // OS's own, in the user's language, and a full disk on an Italian Windows
    // ("Spazio su disco insufficiente. (os error 112)") fell to Unknown,
    // retryable, so it never stopped the batch. #1506 row 164.
    // Read from the text with the caller's path removed: a file name can
    // hold "(os error N)" too.
    let by_os_code = crate::providers::types::os_error_kind(&lower).and_then(sync_error_of_os_kind);

    let (kind, retryable) = if let Some(kind) = typed_limit_kind(raw) {
        (kind, false)
    } else if let Some(classified) = by_os_code {
        classified
    } else if lower.contains("timeout") || lower.contains("timed out") {
        (SyncErrorKind::Timeout, true)
    } else if lower.contains("rate limit")
        || lower.contains("too many requests")
        // A whole token, unlike the bare `contains` this used to be: every
        // other status needle here carries a trailing space and this one did
        // not, so it matched inside any longer number, `11429` and a timestamp
        // included. It is the mildest of the family because rate limiting is
        // retryable, so a false positive costs an extra attempt rather than
        // removing one, and it is the only one that can be tightened without
        // the measurement the others are waiting for: `429 Too Many Requests`
        // has it as a token in every form anyone sends.
        || lower
            .split_whitespace()
            .any(|token| token.trim_matches(|c: char| !c.is_ascii_alphanumeric()) == "429")
    {
        (SyncErrorKind::RateLimit, true)
    } else if lower.contains("quota")
        || lower.contains("storage full")
        || lower.contains("insufficient storage")
        || mentions_status(&lower, "552 ")
    {
        (SyncErrorKind::QuotaExceeded, false)
    } else if lower.contains("file too large")
        || lower.contains("file size limit")
        || lower.contains("maximum allowed file size")
        // HTTP 413 as `reqwest::StatusCode` renders it, and its RFC 7231 name.
        // Matched by reason phrase, not by the bare number, for the reason the
        // comment on the not-found branch gives about bare status needles.
        || lower.contains("payload too large")
        || lower.contains("request entity too large")
    {
        // A single file exceeds a hard per-file size limit (e.g. OpenDrive
        // free/Basic = 100 MB, or an upload endpoint that answers 413).
        // Deterministic: retrying the same oversized file never succeeds, and
        // it says nothing about the other files, so it is its own kind rather
        // than QuotaExceeded, which the transfer circuit breaker treats as
        // fatal to the whole batch. Matched BEFORE
        // permission-denied because the underlying 403 body would otherwise
        // fall through to Unknown once the message no longer says "permission
        // denied".
        (SyncErrorKind::FileTooLarge, false)
    } else if lower.contains("permission denied")
        || lower.contains("access denied")
        || mentions_status(&lower, "403 ")
        || mentions_status(&lower, "550 ")
    {
        (SyncErrorKind::PermissionDenied, false)
    } else if lower.contains("not found")
        || lower.contains("no such file")
        || mentions_status(&lower, "404 ")
    {
        // The `550` that used to be listed here could never fire: the
        // permission branch above holds the same needle and runs first, so no
        // message reached this one. The comment beside it said "prefer
        // permission if already matched", describing an intention the code had
        // no way to express, and the dead alternative made the branch look like
        // it had a second entrance. On FTP a missing path is therefore reached
        // by TEXT and never by status code, which is worth knowing when reading
        // `message_names_a_missing_path`: that vocabulary is the only door, not
        // one of two.
        //
        // The remaining status needles here are bare `contains` and that is
        // known rather than overlooked. `552`, `403`, `550`, `404`, `401` and
        // `530` all match three digits anywhere in the message, so a byte count
        // such as "wrote 550 of 1024 bytes" classifies as permission denied and
        // permanent: six of them lead to non-retryable, which is the direction
        // that loses work. It is the same shape as "553 bytes", which is why
        // `mentions_ftp_status` exists.
        //
        // They are NOT anchored the way 553 is, and the reason is a missing
        // measurement rather than a judgement. This function classifies for
        // every provider, `mentions_ftp_status` anchors on our own
        // `ProviderError` labels, and nobody has established which shape the
        // error strings of the other providers actually arrive in. Anchoring
        // without that would silently switch off classifications that work
        // today, six times over, and the failure would look like a clean green.
        // Collecting those shapes is the work this is waiting on.
        //
        // 553 is FTP's "requested action not taken, file name not allowed",
        // which servers return for a STOR into a directory that does not exist
        // ("553 Can't open that file: No such file or directory"). It reached
        // the fallthrough below and was classified Unknown, which is
        // retryable, so a permanent failure was attempted three times before
        // being reported. The retry is decided here and nowhere else: the
        // transfer executors break on `!err_info.retryable`.
        //
        // Only 553 is added, not "every 5xx". This function classifies errors
        // from every provider, and in HTTP a 5xx is exactly the case worth
        // retrying: 500, 502 and 503 are transient by definition and several
        // providers return them under load. A blanket rule would make those
        // permanent and remove retry where it belongs. 553 is safe to name
        // because it is not an HTTP status at all.
        (SyncErrorKind::PathNotFound, false)
    } else if mentions_ftp_status(&lower, "553 ") {
        // A 553 is a permanent negative reply, and it was falling through to
        // the Unknown arm below, which is retryable: a failure that can never
        // succeed was attempted three times, every time.
        //
        // The kind stays Unknown on purpose. RFC 959 spends 553 on "file name
        // not allowed", servers use it for a STOR into a directory that is not
        // there, and the two are not the same thing: calling every 553 a
        // missing path would state something the reply does not say. A 553
        // whose text DOES name a missing path is caught by the branch above and
        // keeps the more precise kind. What is certain here is only that it is
        // permanent, and that is what is recorded.
        //
        // Only 553 is named, not "every 5xx". This classifier serves every
        // provider and in HTTP a 5xx is the retryable case: a general rule
        // would take retry away from every HTTP backend under load.
        (SyncErrorKind::Unknown, false)
    } else if lower.contains("invalid path")
        || lower.contains("not a writable file")
        || lower.contains("parent directory is missing")
        || lower.contains("parent directory does not exist")
    {
        // A WebDAV PUT to a missing-parent or directory target (Koofr returns
        // 404 here, others 409, see webdav::upload_failure_error). Deterministic:
        // the same file can never land at that path, so retrying is pointless.
        (SyncErrorKind::PathNotFound, false)
    } else if lower.contains("auth")
        || lower.contains("login")
        || lower.contains("credential")
        || mentions_status(&lower, "401 ")
        || mentions_status(&lower, "530 ")
    {
        (SyncErrorKind::Auth, false)
    } else if lower.contains("locked") || lower.contains("in use") {
        (SyncErrorKind::FileLocked, true)
    } else if crate::providers::types::is_session_closed_error_message(&lower) {
        // The peer tore the session down mid-flight. That question already has
        // an answer in this tree: `is_session_closed_error_message` is the list
        // the reconnect path consults, so it is asked here rather than answered
        // a second time with a different list.
        //
        // This branch sits above the disk one on purpose. "broken pipe" used to
        // fall into it, filed under "Disk full or I/O error" together with the
        // genuinely local ones, and a broken pipe is not a disk: it is a write
        // to a socket whose peer has gone. Filed as a disk error it came out
        // non-retryable, so the single most ordinary way a server drops a
        // transfer, an idle timeout or a NAT eviction, was the one failure the
        // executors refused to retry even once.
        (SyncErrorKind::Network, true)
    } else if lower.contains("disk full") || lower.contains("no space") {
        // Only symptoms of an actual disk belong here. "i/o error" used to be
        // in this list and is not one: it is the label a wrapper prints in
        // front of the real error. quick-xml renders "I/O error: {e}" and is
        // the parser behind WebDAV, S3, Azure and Swift, and zip renders
        // "i/o error: {e}". So a connection dying mid-response arrived here as
        // "I/O error: Connection reset by peer" and was declared a permanent
        // disk failure on four providers at once.
        //
        // Dropping the wrapper label does not lose the disk cases: they say so
        // themselves through the needles that remain, wrapped or not. What it
        // gives up is a guess about errors that name no cause, and those now
        // land in Unknown, which is retryable. That direction is deliberate.
        // Calling a dead socket permanent loses the file in silence; calling a
        // full disk retryable spends a few retries and then reports it.
        (SyncErrorKind::DiskError, false)
    } else if lower.contains("connection")
        || lower.contains("network")
        || lower.contains("dns")
        || lower.contains("refused")
        || lower.contains("reset")
        || lower.contains("eof")
        || lower.contains("data connection")
    {
        (SyncErrorKind::Network, true)
    } else {
        (SyncErrorKind::Unknown, true)
    };

    SyncErrorInfo {
        kind,
        // `kind` and `retryable` were read from the raw text above. The
        // message goes to logs and over IPC (`classify_transfer_error`), so
        // credentials a provider echoed into its error are masked first.
        message: crate::debug_tests::redact(raw),
        // The server may already have the file: nothing sends it again on its own.
        retryable: retryable && !crate::providers::is_applied_unconfirmed_text(raw),
        file_path: file_path.map(|s| s.to_string()),
    }
}

// ============ Phase 2: Retry Policy ============

/// Configurable retry policy for sync operations
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetryPolicy {
    /// Maximum number of retry attempts per file
    pub max_retries: u32,
    /// Base delay between retries in milliseconds
    pub base_delay_ms: u64,
    /// Maximum delay cap in milliseconds
    pub max_delay_ms: u64,
    /// Per-file transfer timeout in milliseconds (0 = no timeout)
    pub timeout_ms: u64,
    /// Backoff multiplier (e.g. 2.0 for exponential)
    pub backoff_multiplier: f64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            base_delay_ms: 500,
            max_delay_ms: 10_000,
            timeout_ms: 120_000, // 2 minutes per file
            backoff_multiplier: 2.0,
        }
    }
}

impl RetryPolicy {
    /// Calculate delay for a given attempt (1-indexed)
    #[allow(dead_code)] // Used in unit tests
    pub fn delay_for_attempt(&self, attempt: u32) -> u64 {
        let delay = (self.base_delay_ms as f64)
            * self
                .backoff_multiplier
                .powi(attempt.saturating_sub(1) as i32);
        if !delay.is_finite() || delay < 0.0 {
            return self.max_delay_ms;
        }
        (delay as u64).min(self.max_delay_ms)
    }
}

// ============ Phase 2: Post-Transfer Verification ============

/// Policy for verifying transfers after completion
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum VerifyPolicy {
    /// No verification (fastest)
    None,
    /// Verify file size matches
    #[default]
    SizeOnly,
    /// Verify size and modification time
    SizeAndMtime,
    /// Verify size + SHA-256 hash (slowest, most accurate)
    Full,
}

/// Result of a post-transfer verification
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyResult {
    pub path: String,
    pub passed: bool,
    pub policy: VerifyPolicy,
    pub expected_size: u64,
    pub actual_size: Option<u64>,
    pub size_match: bool,
    pub mtime_match: Option<bool>,
    pub hash_match: Option<bool>,
    pub message: Option<String>,
}

/// Compute SHA-256 hash of a local file synchronously (64KB streaming chunks).
/// Returns lowercase hex-encoded hash string, or None on I/O error.
fn compute_sha256_sync(path: &std::path::Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 65_536];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(format!("{:x}", hasher.finalize()))
}

/// Verify a local file after download.
///
/// When `policy` is `Full`, performs SHA-256 hash verification in addition
/// to size and mtime checks. The `expected_hash` parameter should contain
/// the expected SHA-256 hex digest (e.g. from `FileInfo.checksum`).
/// If `expected_hash` is None under Full policy, hash verification is skipped
/// with an informational note.
pub fn verify_local_file(
    local_path: &str,
    expected_size: u64,
    expected_mtime: Option<DateTime<Utc>>,
    policy: &VerifyPolicy,
    expected_hash: Option<&str>,
) -> VerifyResult {
    let path = std::path::Path::new(local_path);
    let metadata = path.metadata().ok();

    let actual_size = metadata.as_ref().map(|m| m.len());
    let size_match = actual_size.map(|s| s == expected_size).unwrap_or(false);

    let mtime_match = if *policy == VerifyPolicy::SizeAndMtime || *policy == VerifyPolicy::Full {
        if let (Some(meta), Some(expected)) = (&metadata, expected_mtime) {
            meta.modified().ok().map(|t| {
                let actual: DateTime<Utc> = t.into();
                timestamps_equal(Some(actual), Some(expected), ModifyWindow::default())
            })
        } else {
            None
        }
    } else {
        None
    };

    // H8 fix: Full policy now performs SHA-256 hash verification
    let hash_match = if *policy == VerifyPolicy::Full && size_match {
        match expected_hash {
            Some(expected_hex) if !expected_hex.is_empty() => {
                // Compute actual hash and compare
                compute_sha256_sync(path)
                    .map(|actual_hex| actual_hex.eq_ignore_ascii_case(expected_hex))
            }
            _ => {
                // No expected hash available: cannot verify, treat as None (unknown)
                None
            }
        }
    } else {
        None
    };

    let passed = match policy {
        VerifyPolicy::None => true,
        VerifyPolicy::SizeOnly => size_match,
        VerifyPolicy::SizeAndMtime => size_match && mtime_match.unwrap_or(true),
        VerifyPolicy::Full => {
            size_match && mtime_match.unwrap_or(true) && hash_match.unwrap_or(true)
            // If no hash available, pass on size+mtime
        }
    };

    let message = if !passed {
        if !size_match {
            Some(format!(
                "Size mismatch: expected {} bytes, got {} bytes",
                expected_size,
                actual_size
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "unknown".to_string())
            ))
        } else if hash_match == Some(false) {
            Some("SHA-256 hash mismatch after transfer".to_string())
        } else if mtime_match == Some(false) {
            Some("Modification time mismatch after transfer".to_string())
        } else {
            Some("File not found after transfer".to_string())
        }
    } else if *policy == VerifyPolicy::Full && expected_hash.is_none() {
        Some("Full verification: hash check skipped (no expected hash available)".to_string())
    } else {
        None
    };

    VerifyResult {
        path: local_path.to_string(),
        passed,
        policy: policy.clone(),
        expected_size,
        actual_size,
        size_match,
        mtime_match,
        hash_match, // H8 fix: Now populated when VerifyPolicy::Full and expected_hash is provided
        message,
    }
}

// ============ Phase 2: Transfer Journal ============

/// Status of a single journal entry
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum JournalEntryStatus {
    /// Waiting to be processed
    Pending,
    /// Currently transferring
    InProgress,
    /// Payload acknowledged; verification or sidecar work is still pending.
    Transferred,
    /// Completed successfully
    Completed,
    /// Failed after all retries
    Failed,
    /// Skipped by user or policy
    Skipped,
    /// Verification failed after transfer
    VerifyFailed,
}

/// A single entry in the transfer journal
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncJournalEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent_token: Option<String>,
    /// Observed recovery/legacy fence tokens owned by this entry that should
    /// be conditionally retired (`WHERE pair=?1 AND token=?2`) when this
    /// entry's verified transfer publishes its index baseline (7Aa1Qx, 7Aa1RE).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recovery_fence_tokens: Vec<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    pub relative_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overwrites_existing: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_receipt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_mtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sha256: Option<String>,
    pub action: String, // "upload" | "download" | "mkdir"
    pub status: JournalEntryStatus,
    pub attempts: u32,
    pub last_error: Option<SyncErrorInfo>,
    pub verified: Option<bool>,
    pub bytes_transferred: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ec_status: Option<SyncEcStatus>,
    /// The local file as the sync index records it once the transfer
    /// completed: its size, and its time (the one a download left on it, the
    /// one an upload sent). A resumed run reads nothing of the transfers it
    /// skips, and takes these for them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_modified: Option<String>,
    /// When an upload ended, for the same reason: the index dates it with this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uploaded_at: Option<String>,
    /// What the comparison saw where this entry writes on this computer: a
    /// resumed run has no comparison, and keeps a file saved since that one.
    /// No size: no file. Absent (older journals): the comparison is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen_destination: Option<crate::providers::seen_local::SeenLocalParam>,
}

/// Persistent transfer journal for checkpoint/resume
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncJournal {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent_protocol: Option<u8>,

    /// Unique journal ID
    pub id: String,
    /// When the journal was created
    pub created_at: DateTime<Utc>,
    /// When the journal was last updated
    pub updated_at: DateTime<Utc>,
    /// Local root path
    pub local_path: String,
    /// Remote root path
    pub remote_path: String,
    /// The saved profile this journal belongs to; see [`history_serves`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    /// Whether this journal retains enough policy to resume without a new compare.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_safe: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_binding: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_stamp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ec_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ec_pct: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ec_max_file_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_dirs: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_dirs: Option<Vec<String>>,
    /// What the comparison left out ([`CompareReport::left_out`]): a resumed
    /// run has no comparison, and names it in its result all the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_out: Option<Vec<String>>,
    /// Sync direction
    pub direction: CompareDirection,
    /// Retry policy used
    pub retry_policy: RetryPolicy,
    /// Verify policy used
    pub verify_policy: VerifyPolicy,
    /// Ordered list of operations
    pub entries: Vec<SyncJournalEntry>,
    /// Whether the journal is complete (all entries processed)
    pub completed: bool,
}

impl SyncJournal {
    #[allow(dead_code)] // Used in unit tests
    pub fn new(
        local_path: String,
        remote_path: String,
        direction: CompareDirection,
        retry_policy: RetryPolicy,
        verify_policy: VerifyPolicy,
    ) -> Self {
        Self {
            intent_protocol: None,
            id: uuid::Uuid::new_v4().to_string(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            local_path,
            remote_path,
            profile_id: None,
            resume_safe: None,
            owner_binding: None,
            backup_dir: None,
            backup_stamp: None,
            ec_enabled: None,
            ec_pct: None,
            ec_max_file_size: None,
            remote_dirs: None,
            local_dirs: None,
            left_out: None,
            direction,
            retry_policy,
            verify_policy,
            entries: Vec::new(),
            completed: false,
        }
    }

    /// Count entries by status
    #[allow(dead_code)] // Used in unit tests
    pub fn count_by_status(&self, status: &JournalEntryStatus) -> usize {
        self.entries.iter().filter(|e| e.status == *status).count()
    }

    /// Check if there are pending or failed-retryable entries
    #[allow(dead_code)] // Used in unit tests
    pub fn has_resumable_entries(&self) -> bool {
        self.entries.iter().any(|e| {
            e.status == JournalEntryStatus::Pending
                || e.status == JournalEntryStatus::InProgress
                || e.status == JournalEntryStatus::Transferred
                || (e.status == JournalEntryStatus::Failed
                    && e.last_error
                        .as_ref()
                        .map(|err| err.retryable)
                        .unwrap_or(true)
                    && e.attempts < self.retry_policy.max_retries)
        })
    }
}

/// Get the directory where sync journals are stored
pub(crate) fn sync_journal_dir() -> Result<PathBuf, String> {
    let dir = crate::portable::aeroftp_data_root()
        .ok_or_else(|| "Cannot determine AeroFTP data root".to_string())?
        .join("sync-journal");
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create sync journal directory: {}", e))?;
    Ok(dir)
}

/// Generate a journal filename from path pair
pub(crate) fn journal_filename(local_path: &str, remote_path: &str) -> String {
    let combined = format!("{}|{}", local_path, remote_path);
    format!("journal_{}.json", stable_path_hash(&combined))
}

/// Load an existing journal for a path pair
pub fn load_sync_journal(
    local_path: &str,
    remote_path: &str,
) -> Result<Option<SyncJournal>, String> {
    adopt_legacy_pair(local_path, remote_path)?;
    load_sync_journal_in(&sync_journal_dir()?, local_path, remote_path)
}

/// [`load_sync_journal`] for a resume by `profile_id`: `None` when the journal
/// belongs to another profile (see [`history_serves`]).
pub fn load_sync_journal_for_profile(
    local_path: &str,
    remote_path: &str,
    profile_id: Option<&str>,
) -> Result<Option<SyncJournal>, String> {
    Ok(load_sync_journal(local_path, remote_path)?
        .filter(|journal| history_serves(journal.profile_id.as_deref(), profile_id)))
}

fn load_sync_journal_in(
    dir: &Path,
    local_path: &str,
    remote_path: &str,
) -> Result<Option<SyncJournal>, String> {
    let path = dir.join(journal_filename(local_path, remote_path));
    // A journal there that cannot be read (a link to nowhere, kept by the
    // adoption) is unreadable recovery state, not an absent one: the loader
    // then fences the whole index (L8).
    if !history_present(&path)? {
        return Ok(None);
    }
    let data = std::fs::read_to_string(&path)
        .map_err(|e| format!("Failed to read sync journal: {}", e))?;
    let journal: SyncJournal =
        serde_json::from_str(&data).map_err(|e| format!("Failed to parse sync journal: {}", e))?;
    Ok(Some(journal))
}

/// Save a journal (creates or overwrites), then sign it. Uses a mutex to
/// prevent concurrent write corruption (M38).
pub fn save_sync_journal(journal: &SyncJournal) -> Result<(), String> {
    save_sync_journal_in(&sync_journal_dir()?, journal)
}

pub(crate) fn save_sync_journal_in(dir: &Path, journal: &SyncJournal) -> Result<(), String> {
    let _lock = JOURNAL_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = dir.join(journal_filename(&journal.local_path, &journal.remote_path));
    let mut journal_to_save = journal.clone();
    journal_to_save.updated_at = Utc::now();
    let data = serde_json::to_string(&journal_to_save)
        .map_err(|e| format!("Failed to serialize sync journal: {}", e))?;
    atomic_write(&path, data.as_bytes())?;
    // Signed on every write, so the signature always covers what is on disk:
    // signing once after the fact (the retired SyncPanel had a button for it)
    // went stale at the next save and read as tampering. A journal that could
    // not be signed keeps no old signature, so Verify says "no signature"
    // instead of "failed".
    let sig_path = dir.join(journal_sig_filename(
        &journal.local_path,
        &journal.remote_path,
    ));
    if let Err(e) = sign_journal_file(dir, &journal_to_save, &sig_path) {
        tracing::warn!("sync journal saved unsigned: {e}");
        let _ = std::fs::remove_file(&sig_path);
    }
    Ok(())
}

fn sign_journal_file(dir: &Path, journal: &SyncJournal, sig_path: &Path) -> Result<(), String> {
    let key = journal_signing_key_in(dir, &journal.local_path, &journal.remote_path)?;
    let key = hex::decode(key).map_err(|e| format!("Invalid signing key: {e}"))?;
    let signature = sign_journal(journal, &key)?;
    atomic_write(sig_path, signature.as_bytes())
}

/// The signature a journal moved to another remote path (a Proton Drive mode
/// switch) carries for its new path pair in `dir`, so Verify answers after
/// the move what it answered before: a new signature when the old one held,
/// the old bytes when they did not (still a mismatch), none when the journal
/// had none. `moved` is the journal with its new remote path.
pub(crate) fn moved_journal_signature_in(
    dir: &Path,
    moved: &SyncJournal,
    old_remote: &str,
) -> Option<Vec<u8>> {
    let local = moved.local_path.as_str();
    let old = std::fs::read(dir.join(journal_sig_filename(local, old_remote))).ok()?;
    let held = journal_signing_key_in(dir, local, old_remote)
        .and_then(|key| verify_journal_signature_in(dir, local, old_remote, &key))
        .unwrap_or(false);
    if !held {
        return Some(old);
    }
    let key = journal_signing_key_in(dir, local, &moved.remote_path).ok()?;
    let key = hex::decode(key).ok()?;
    sign_journal(moved, &key).ok().map(String::into_bytes)
}

/// Delete a journal for a path pair, with its signature.
pub fn delete_sync_journal(local_path: &str, remote_path: &str) -> Result<(), String> {
    let dir = sync_journal_dir()?;
    let path = dir.join(journal_filename(local_path, remote_path));
    if path.exists() {
        std::fs::remove_file(&path).map_err(|e| format!("Failed to delete sync journal: {}", e))?;
    }
    let _ = std::fs::remove_file(dir.join(journal_sig_filename(local_path, remote_path)));
    Ok(())
}

/// Summary info for a stored journal
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JournalSummary {
    pub local_path: String,
    pub remote_path: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub total_entries: usize,
    pub completed_entries: usize,
    pub completed: bool,
}

/// List all sync journals with summary info
pub fn list_sync_journals() -> Result<Vec<JournalSummary>, String> {
    let dir = sync_journal_dir()?;
    let mut summaries = Vec::new();
    let entries =
        std::fs::read_dir(&dir).map_err(|e| format!("Failed to read journal directory: {}", e))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().map(|e| e == "json").unwrap_or(false) {
            if let Ok(data) = std::fs::read_to_string(&path) {
                if let Ok(journal) = serde_json::from_str::<SyncJournal>(&data) {
                    let completed_entries = journal
                        .entries
                        .iter()
                        .filter(|e| e.status == JournalEntryStatus::Completed)
                        .count();
                    summaries.push(JournalSummary {
                        local_path: journal.local_path,
                        remote_path: journal.remote_path,
                        created_at: journal.created_at,
                        updated_at: journal.updated_at,
                        total_entries: journal.entries.len(),
                        completed_entries,
                        completed: journal.completed,
                    });
                }
            }
        }
    }
    summaries.sort_by_key(|b| std::cmp::Reverse(b.updated_at));
    Ok(summaries)
}

/// Delete journals older than the given number of days.
/// Returns the number of journals deleted.
pub fn cleanup_old_journals(max_age_days: u32) -> Result<u32, String> {
    let dir = sync_journal_dir()?;
    let cutoff = Utc::now() - chrono::Duration::days(max_age_days as i64);
    let mut deleted = 0u32;
    let entries =
        std::fs::read_dir(&dir).map_err(|e| format!("Failed to read journal directory: {}", e))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().map(|e| e == "json").unwrap_or(false) {
            if let Ok(data) = std::fs::read_to_string(&path) {
                if let Ok(journal) = serde_json::from_str::<SyncJournal>(&data) {
                    if journal.completed && journal.updated_at < cutoff {
                        let _ = std::fs::remove_file(&path);
                        deleted += 1;
                    }
                }
            }
        }
    }
    Ok(deleted)
}

/// Delete ALL sync journals (clear history).
/// Returns the number of journals deleted.
pub fn clear_all_journals() -> Result<u32, String> {
    let dir = sync_journal_dir()?;
    let mut deleted = 0u32;
    let entries =
        std::fs::read_dir(&dir).map_err(|e| format!("Failed to read journal directory: {}", e))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().map(|e| e == "json").unwrap_or(false) {
            let _ = std::fs::remove_file(&path);
            deleted += 1;
        } else if path.extension().map(|e| e == "sig").unwrap_or(false) {
            let _ = std::fs::remove_file(&path);
        }
    }
    Ok(deleted)
}

// ============================================================================
// Sync Profiles: Named presets for sync configuration
// ============================================================================

/// A sync profile combines all sync settings into a named preset
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncProfile {
    pub id: String,
    pub name: String,
    pub builtin: bool,
    pub direction: CompareDirection,
    pub compare_timestamp: bool,
    pub compare_size: bool,
    pub compare_checksum: bool,
    pub exclude_patterns: Vec<String>,
    pub retry_policy: RetryPolicy,
    pub verify_policy: VerifyPolicy,
    pub delete_orphans: bool,
    /// One-way transfers preserve a newer destination; orphan deletion stays independent.
    #[serde(default)]
    pub update_only: bool,
    /// Number of parallel transfer streams (1-8, default: 1 = sequential)
    #[serde(default = "default_parallel_streams")]
    pub parallel_streams: u8,
    /// Compression mode for transfers
    #[serde(default)]
    pub compression_mode: crate::transfer_pool::CompressionMode,
}

fn default_parallel_streams() -> u8 {
    1
}

impl SyncProfile {
    /// Mirror: local → remote, delete orphans on remote, verify size
    pub fn mirror() -> Self {
        Self {
            id: "mirror".to_string(),
            name: "Mirror".to_string(),
            builtin: true,
            direction: CompareDirection::LocalToRemote,
            compare_timestamp: true,
            compare_size: true,
            compare_checksum: false,
            exclude_patterns: vec![
                "node_modules".into(),
                ".git".into(),
                ".DS_Store".into(),
                "Thumbs.db".into(),
                "__pycache__".into(),
                "target".into(),
            ],
            retry_policy: RetryPolicy::default(),
            verify_policy: VerifyPolicy::SizeOnly,
            delete_orphans: true,
            update_only: false,
            parallel_streams: 3,
            compression_mode: crate::transfer_pool::CompressionMode::Off,
        }
    }

    /// Two-way: bidirectional, keep newer, no deletes
    pub fn two_way() -> Self {
        Self {
            id: "two_way".to_string(),
            name: "Two-way".to_string(),
            builtin: true,
            direction: CompareDirection::Bidirectional,
            compare_timestamp: true,
            compare_size: true,
            compare_checksum: false,
            exclude_patterns: vec![
                "node_modules".into(),
                ".git".into(),
                ".DS_Store".into(),
                "Thumbs.db".into(),
                "__pycache__".into(),
                "target".into(),
            ],
            retry_policy: RetryPolicy::default(),
            verify_policy: VerifyPolicy::SizeOnly,
            delete_orphans: false,
            update_only: false,
            parallel_streams: 3,
            compression_mode: crate::transfer_pool::CompressionMode::Off,
        }
    }

    /// Backup: local → remote, checksum verify, no deletes
    pub fn backup() -> Self {
        Self {
            id: "backup".to_string(),
            name: "Backup".to_string(),
            builtin: true,
            direction: CompareDirection::LocalToRemote,
            compare_timestamp: false,
            compare_size: true,
            compare_checksum: true,
            exclude_patterns: vec![
                "node_modules".into(),
                ".git".into(),
                ".DS_Store".into(),
                "Thumbs.db".into(),
                "__pycache__".into(),
                "target".into(),
            ],
            retry_policy: RetryPolicy {
                max_retries: 5,
                ..RetryPolicy::default()
            },
            verify_policy: VerifyPolicy::Full,
            delete_orphans: false,
            update_only: false,
            parallel_streams: 1,
            compression_mode: crate::transfer_pool::CompressionMode::Off,
        }
    }

    /// Pull: remote → local, delete local orphans, verify size (reverse mirror)
    pub fn pull() -> Self {
        Self {
            id: "pull".to_string(),
            name: "Pull".to_string(),
            builtin: true,
            direction: CompareDirection::RemoteToLocal,
            compare_timestamp: true,
            compare_size: true,
            compare_checksum: false,
            exclude_patterns: vec![
                "node_modules".into(),
                ".git".into(),
                ".DS_Store".into(),
                "Thumbs.db".into(),
                "__pycache__".into(),
                "target".into(),
            ],
            retry_policy: RetryPolicy::default(),
            verify_policy: VerifyPolicy::SizeOnly,
            delete_orphans: true,
            update_only: false,
            parallel_streams: 3,
            compression_mode: crate::transfer_pool::CompressionMode::Off,
        }
    }

    /// Remote Backup: remote → local, checksum verify, no deletes
    pub fn remote_backup() -> Self {
        Self {
            id: "remote_backup".to_string(),
            name: "Remote Backup".to_string(),
            builtin: true,
            direction: CompareDirection::RemoteToLocal,
            compare_timestamp: false,
            compare_size: true,
            compare_checksum: true,
            exclude_patterns: vec![
                "node_modules".into(),
                ".git".into(),
                ".DS_Store".into(),
                "Thumbs.db".into(),
                "__pycache__".into(),
                "target".into(),
            ],
            retry_policy: RetryPolicy {
                max_retries: 5,
                ..RetryPolicy::default()
            },
            verify_policy: VerifyPolicy::Full,
            delete_orphans: false,
            update_only: false,
            parallel_streams: 1,
            compression_mode: crate::transfer_pool::CompressionMode::Off,
        }
    }

    /// All built-in profiles
    pub fn builtins() -> Vec<Self> {
        vec![
            Self::mirror(),
            Self::two_way(),
            Self::backup(),
            Self::pull(),
            Self::remote_backup(),
        ]
    }
}

/// Directory for custom sync profiles
fn sync_profiles_dir() -> Result<PathBuf, String> {
    let dir = crate::portable::aeroftp_data_root()
        .ok_or_else(|| "Cannot determine AeroFTP data root".to_string())?
        .join("sync-profiles");
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create sync profiles directory: {}", e))?;
    Ok(dir)
}

/// Load all profiles (built-in + custom)
pub fn load_sync_profiles() -> Result<Vec<SyncProfile>, String> {
    let mut profiles = SyncProfile::builtins();
    let dir = sync_profiles_dir()?;
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().map(|e| e == "json").unwrap_or(false) {
                if let Ok(data) = std::fs::read_to_string(&path) {
                    if let Ok(profile) = serde_json::from_str::<SyncProfile>(&data) {
                        if !profile.builtin {
                            profiles.push(profile);
                        }
                    }
                }
            }
        }
    }
    Ok(profiles)
}

/// Validate that an ID is safe for use in filesystem paths (alphanumeric, hyphens, underscores only)
fn validate_filesystem_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > 256 {
        return Err("Invalid ID length".to_string());
    }
    if id.contains('/') || id.contains('\\') || id.contains("..") || id.contains('\0') {
        return Err("ID contains forbidden characters".to_string());
    }
    // Only allow UUID-like chars: alphanumeric, hyphens, underscores
    if !id
        .chars()
        .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
    {
        return Err("ID contains invalid characters".to_string());
    }
    Ok(())
}

/// Save a custom profile using atomic write (temp + rename) to prevent corruption (M41)
pub fn save_sync_profile(profile: &SyncProfile) -> Result<(), String> {
    if profile.builtin {
        return Err("Cannot save built-in profiles".to_string());
    }
    validate_filesystem_id(&profile.id)?;
    let dir = sync_profiles_dir()?;
    let path = dir.join(format!("{}.json", profile.id));
    let data = serde_json::to_string(profile)
        .map_err(|e| format!("Failed to serialize sync profile: {}", e))?;
    atomic_write(&path, data.as_bytes())?;
    Ok(())
}

/// Delete a custom profile
pub fn delete_sync_profile(id: &str) -> Result<(), String> {
    validate_filesystem_id(id)?;
    let dir = sync_profiles_dir()?;
    let path = dir.join(format!("{}.json", id));
    if path.exists() {
        std::fs::remove_file(&path).map_err(|e| format!("Failed to delete sync profile: {}", e))?;
    }
    Ok(())
}

// =============================
// Multi-Path Sync (#52)
// =============================

/// A pair of local and remote paths for multi-path sync
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathPair {
    pub id: String,
    pub name: String,
    pub local_path: PathBuf,
    pub remote_path: String,
    pub enabled: bool,
    #[serde(default)]
    pub exclude_overrides: Vec<String>,
}

/// Configuration for multi-path sync
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MultiPathConfig {
    pub pairs: Vec<PathPair>,
    #[serde(default)]
    pub parallel_pairs: bool,
}

/// Strict load for the write path at an explicit location: a missing file
/// is the default, a file that exists but cannot be read or parsed is an
/// error, so a mutator never treats it as empty and overwrites what it
/// could not read. `exists()` is deliberately not used: it reports false on
/// metadata errors too, which would pick the default and lose the file.
fn load_multi_path_config_strict_at(path: &Path) -> Result<MultiPathConfig, String> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(MultiPathConfig::default());
        }
        Err(e) => {
            return Err(format!(
                "Failed to read multi-path config '{}': {e}",
                path.display()
            ));
        }
    };
    serde_json::from_str(&content).map_err(|e| {
        format!(
            "Failed to parse multi-path config '{}': {}",
            path.display(),
            crate::util::describe_json_error(&e)
        )
    })
}

/// Strict load at the real path, for the editor: an unreadable file is an
/// error, so the editor never holds an empty list it could save over it.
pub fn load_multi_path_config_strict() -> Result<MultiPathConfig, String> {
    load_multi_path_config_strict_at(&multi_path_config_path()?)
}

fn multi_path_config_path() -> Result<PathBuf, String> {
    let dir = crate::portable::aeroftp_data_root()
        .ok_or_else(|| "Cannot determine AeroFTP data root".to_string())?;
    Ok(dir.join("multi_path.json"))
}

/// Load → mutate → save under one write lock (see `cloud_config::with_cloud_config_mut`),
/// at an explicit path.
pub fn with_multi_path_config_mut_at<F, T>(path: &Path, f: F) -> Result<T, String>
where
    F: FnOnce(&mut MultiPathConfig) -> Result<T, String>,
{
    let _lock = MULTI_PATH_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut config = load_multi_path_config_strict_at(path)?;
    let out = f(&mut config)?;
    save_multi_path_config_unlocked_at(&config, path)?;
    Ok(out)
}

pub fn with_multi_path_config_mut<F, T>(f: F) -> Result<T, String>
where
    F: FnOnce(&mut MultiPathConfig) -> Result<T, String>,
{
    with_multi_path_config_mut_at(&multi_path_config_path()?, f)
}

/// Save multi-path config to disk (atomic temp+rename)
pub fn save_multi_path_config(config: &MultiPathConfig) -> Result<(), String> {
    let _lock = MULTI_PATH_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    save_multi_path_config_unlocked(config)
}

fn save_multi_path_config_unlocked(config: &MultiPathConfig) -> Result<(), String> {
    save_multi_path_config_unlocked_at(config, &multi_path_config_path()?)
}

fn save_multi_path_config_unlocked_at(config: &MultiPathConfig, path: &Path) -> Result<(), String> {
    // A full-file save (the editor's Save) must never replace a file that
    // exists but cannot be read or parsed: the editor shows an empty list for
    // it, and saving that list would erase the stored pairs. NotFound is the
    // only "absent" that may be written.
    load_multi_path_config_strict_at(path)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let data = serde_json::to_string_pretty(config).map_err(|e| e.to_string())?;
    atomic_write(path, data.as_bytes())
}

// =============================
// Sync Templates (#153)
// =============================

/// Shareable sync configuration template (.aerosync format)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncTemplate {
    pub schema_version: u32,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub created_by: String,
    /// Path patterns with variables ($HOME, $DOCUMENTS, $DESKTOP)
    pub path_patterns: Vec<TemplatePathPattern>,
    /// Embedded profile settings (without id/builtin)
    pub profile: SyncTemplateProfile,
    #[serde(default)]
    pub exclude_patterns: Vec<String>,
    #[serde(default)]
    pub schedule: Option<crate::sync_scheduler::SyncSchedule>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemplatePathPattern {
    pub local: String,
    pub remote: String,
}

/// AeroSync Plan mode preserved explicitly by schema version 1.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SyncTemplateMode {
    Mirror,
    Backup,
    Update,
    Bisync,
}

/// Conflict policy stored with the portable Plan options.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SyncTemplateConflictMode {
    Newer,
    Older,
    Larger,
    Smaller,
    Rename,
    Skip,
}

/// Speed preset that determines retry and delta behavior on import.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SyncTemplateSpeedMode {
    Normal,
    Fast,
    Turbo,
    Extreme,
    Maniac,
}

/// Versioned-backup toggle and destination-relative folder.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncTemplateVersionedBackup {
    pub enabled: bool,
    pub backup_dir: String,
}

/// Error-correction toggle and parity percentage from the Plan tab.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncTemplateErrorCorrection {
    pub enabled: bool,
    pub pct: u32,
}

/// Profile settings embedded in a template (no credentials, no id)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncTemplateProfile {
    pub direction: CompareDirection,
    pub compare_timestamp: bool,
    pub compare_size: bool,
    pub compare_checksum: bool,
    pub delete_orphans: bool,
    /// Mirror can preserve newer destination files (absent on older templates).
    #[serde(default)]
    pub update_only: bool,
    #[serde(default = "default_parallel_streams")]
    pub parallel_streams: u8,
    #[serde(default)]
    pub compression_mode: crate::transfer_pool::CompressionMode,
    /// Explicit Plan mode. Files through 4.2.4 omit it and retain the old
    /// direction/delete_orphans fallback on the frontend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<SyncTemplateMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict_mode: Option<SyncTemplateConflictMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub versioned_backup: Option<SyncTemplateVersionedBackup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed_mode: Option<SyncTemplateSpeedMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_budget_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_correction: Option<SyncTemplateErrorCorrection>,
    /// Plan-tab verify policy. Absent on templates exported before the
    /// schema grew it; `import_sync_template_cmd` must keep it when present
    /// (#514).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_policy: Option<VerifyPolicy>,
    /// Plan-tab canary trial. Absent when canary was off, or on older files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canary: Option<CanaryConfig>,
}

/// What an export should exclude: the caller's list when it has one, the
/// preset's own otherwise.
///
/// Missing means use the preset. An explicit empty list means exclude nothing,
/// matching the visible Sync controls and preserving a cleared field (#514).
pub fn resolve_exclude_patterns(
    caller_patterns: Option<Vec<String>>,
    preset_patterns: &[String],
) -> Vec<String> {
    match caller_patterns {
        Some(patterns) => patterns,
        None => preset_patterns.to_vec(),
    }
}

/// Export current sync config as a template
pub fn export_sync_template(
    name: &str,
    description: &str,
    profile: &SyncProfile,
    local_path: &str,
    remote_path: &str,
    exclude_patterns: &[String],
    schedule: Option<&crate::sync_scheduler::SyncSchedule>,
) -> Result<SyncTemplate, String> {
    // Replace absolute paths with portable variables
    let local_portable = portable_path(local_path);

    Ok(SyncTemplate {
        schema_version: 1,
        name: name.to_string(),
        description: description.to_string(),
        created_by: format!("AeroFTP v{}", env!("CARGO_PKG_VERSION")),
        path_patterns: vec![TemplatePathPattern {
            local: local_portable,
            remote: remote_path.to_string(),
        }],
        profile: SyncTemplateProfile {
            direction: profile.direction,
            compare_timestamp: profile.compare_timestamp,
            compare_size: profile.compare_size,
            compare_checksum: profile.compare_checksum,
            delete_orphans: profile.delete_orphans,
            update_only: profile.update_only,
            // Written neutral: an AeroSync run transfers one file at a time
            // and does not compress, so a template must not promise either.
            // The fields stay for the versions that read them; an import
            // accepts and ignores what an older export put there.
            parallel_streams: 1,
            compression_mode: crate::transfer_pool::CompressionMode::Off,
            mode: Some(if profile.direction == CompareDirection::Bidirectional {
                SyncTemplateMode::Bisync
            } else if profile.delete_orphans {
                SyncTemplateMode::Mirror
            } else {
                SyncTemplateMode::Backup
            }),
            conflict_mode: None,
            versioned_backup: None,
            speed_mode: None,
            transfer_budget_mb: None,
            error_correction: None,
            verify_policy: Some(profile.verify_policy.clone()),
            canary: None,
        },
        exclude_patterns: exclude_patterns.to_vec(),
        schedule: schedule.cloned(),
    })
}

/// Replace absolute paths with portable variables
fn portable_path(path: &str) -> String {
    if let Some(home) = dirs::home_dir() {
        let home_str = home.to_string_lossy();
        let home_ref: &str = home_str.as_ref();
        if let Some(docs) = dirs::document_dir() {
            let docs_str = docs.to_string_lossy();
            let docs_ref: &str = docs_str.as_ref();
            if path.starts_with(docs_ref) {
                return path.replacen(docs_ref, "$DOCUMENTS", 1);
            }
        }
        if let Some(desktop) = dirs::desktop_dir() {
            let desk_str = desktop.to_string_lossy();
            let desk_ref: &str = desk_str.as_ref();
            if path.starts_with(desk_ref) {
                return path.replacen(desk_ref, "$DESKTOP", 1);
            }
        }
        if path.starts_with(home_ref) {
            return path.replacen(home_ref, "$HOME", 1);
        }
    }
    path.to_string()
}

// =============================
// Sync Script Export (T-AEROSYNC-SCRIPT-EXPORT)
// =============================

/// Output format for `aeroftp-cli sync` wrapper scripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncScriptFormat {
    /// POSIX bash script (`.sh`)
    Bash,
    /// PowerShell script (`.ps1`)
    PowerShell,
}

impl SyncScriptFormat {
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "bash" | "sh" | "posix" => Some(Self::Bash),
            "pwsh" | "powershell" | "ps1" => Some(Self::PowerShell),
            _ => None,
        }
    }
}

/// Embedded round-trip metadata: this is what `import_sync_script` parses back.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncScriptMeta {
    pub schema: u32,
    pub profile_id: String,
    pub profile_name: String,
    pub local_path: String,
    pub remote_path: String,
    pub direction: CompareDirection,
    pub delete_orphans: bool,
    #[serde(default)]
    pub update_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modify_window: Option<u64>,
    pub exclude_patterns: Vec<String>,
    #[serde(default)]
    pub retries: Option<u32>,
    #[serde(default)]
    pub retries_sleep: Option<String>,
    /// The Plan's versioned-backup folder at export time. The exclude list
    /// carries it too (so the CLI leaves the kept copies alone); an import
    /// takes it from here, back to the Plan, and out of the user's patterns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_dir: Option<String>,
}

const SYNC_SCRIPT_META_PREFIX: &str = "AEROFTP-META: ";
const SYNC_SCRIPT_SCHEMA: u32 = 1;

/// Inputs for `export_sync_script`. Bundled to keep the call site clean.
pub struct SyncScriptExportOptions<'a> {
    pub profile: &'a SyncProfile,
    pub profile_display_name: &'a str,
    pub template_name: &'a str,
    pub template_description: &'a str,
    pub local_path: &'a str,
    pub remote_path: &'a str,
    pub exclude_patterns: &'a [String],
    pub backup_dir: Option<&'a str>,
    pub modify_window: Option<u64>,
    pub format: SyncScriptFormat,
}

/// Escape a string so it can be safely placed inside a POSIX single-quoted literal.
fn shell_quote_bash(s: &str) -> String {
    // POSIX single-quote rule: cannot include a literal single quote.
    // Replace ' with '\'' (close, escaped quote, reopen).
    let escaped = s.replace('\'', "'\\''");
    format!("'{}'", escaped)
}

/// A string as a PowerShell expression that evaluates to it, in printable
/// ASCII only.
///
/// A printable ASCII string is a single-quoted literal, as it always was
/// (`'it''s'`). Any other character is written outside the literal, as
/// `[char]::ConvertFromUtf32(0x...)`, and the parts are joined with `+`
/// inside parentheses, which also works as a command argument. Inside the
/// literal it could close it, and what followed ran as code when the script
/// did. PowerShell closes a single-quoted literal on the typographic quotes
/// U+2018 to U+201B as on `'`. And Windows PowerShell 5.1 reads a script
/// with no byte order mark as Windows-1252, where a byte of the UTF-8 of an
/// ordinary letter is such a quote: `ё` is `D1 91`, and `0x91` is U+2018.
/// No literal keeps a byte that a code page can turn into a quote (the
/// comments may, where a quote closes nothing), and the shebang line stays
/// the first bytes.
fn shell_quote_pwsh(s: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut literal = String::new();
    for c in s.chars() {
        if (' '..='~').contains(&c) {
            if c == '\'' {
                literal.push('\'');
            }
            literal.push(c);
        } else {
            if !literal.is_empty() {
                parts.push(format!("'{}'", std::mem::take(&mut literal)));
            }
            parts.push(format!("[char]::ConvertFromUtf32(0x{:X})", u32::from(c)));
        }
    }
    if parts.is_empty() {
        return format!("'{literal}'");
    }
    if !literal.is_empty() {
        parts.push(format!("'{literal}'"));
    }
    // `ConvertFromUtf32` returns a string, so `+` joins whichever part
    // comes first.
    format!("({})", parts.join(" + "))
}

/// A name or a description as the text of one `#` comment line. A comment
/// ends at the end of its line, and PowerShell ends a line at a bare CR as
/// at a LF: a CR used to stay, and what followed it ran as code. Every
/// control character and line or paragraph separator becomes a space.
fn script_comment_text(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// What a PowerShell script holding a value Windows PowerShell 5.1 does not
/// pass as written runs first: it stops on a PowerShell older than 7.3, and
/// has the newer ones pass every native argument as written.
const PWSH_STANDARD_ARGUMENT_PASSING: &str = "if ($PSVersionTable.PSVersion.Major -lt 7 -or ($PSVersionTable.PSVersion.Major -eq 7 -and $PSVersionTable.PSVersion.Minor -lt 3)) {\n    throw 'This script passes a value that Windows PowerShell 5.1 does not pass to aeroftp-cli as written: run it with PowerShell 7.3 or later (pwsh).'\n}\n$PSNativeCommandArgumentPassing = 'Standard'\n\n";

/// `value` as one argument of a native command in a PowerShell script.
///
/// PowerShell on Unix expands an argument that is not a quoted string as a
/// wildcard (`*`, `?`, `[`) when it matches files in the working directory,
/// and a leading `~` as the home folder; a variable or a parenthesized
/// expression counts as not quoted. A printable ASCII value is its
/// single-quoted literal, as before; any other value is bound to `var` in
/// `assignments` and passed as `"$var"`, a quoted string.
fn pwsh_native_arg(value: &str, var: &str, assignments: &mut String) -> String {
    let quoted = shell_quote_pwsh(value);
    if quoted.starts_with('\'') {
        return quoted;
    }
    assignments.push_str(&format!("${var} = {quoted}\n"));
    format!("\"${var}\"")
}

/// Whether PowerShell's tokenizer would take the `#` comment line `line` for
/// the start of a signature block, after which the script does not run: it
/// lowercases the comment, drops its whitespace, and takes a text of 14 to 34
/// characters within an edit distance of 10 of `sig#beginsignatureblock\n`.
/// Checked with and without the leading `#`, and one step wider each way.
fn pwsh_reads_as_signature_start(line: &str) -> bool {
    const BEGIN: &str = "sig#beginsignatureblock\n";
    let text: Vec<char> = line
        .chars()
        .filter(|c| !c.is_whitespace())
        // .NET's `ToLowerInvariant` maps one char to one: `İ` is `i`, where
        // Rust's `to_lowercase` adds a combining dot.
        .map(|c| c.to_lowercase().next().unwrap_or(c))
        .collect();
    let target: Vec<char> = BEGIN.chars().collect();
    let distance = |a: &[char]| {
        let mut row: Vec<usize> = (0..=target.len()).collect();
        for (i, ca) in a.iter().enumerate() {
            let mut prev = row[0];
            row[0] = i + 1;
            for (j, cb) in target.iter().enumerate() {
                let cur = row[j + 1];
                row[j + 1] = (prev + usize::from(ca != cb)).min(row[j] + 1).min(cur + 1);
                prev = cur;
            }
        }
        row[target.len()]
    };
    let close = |a: &[char]| (13..=35).contains(&a.len()) && distance(a) < 11;
    close(&text) || text.strip_prefix(&['#']).is_some_and(close)
}

/// A header comment of a PowerShell script that shows `text` after `label`.
/// When PowerShell would read that comment as the start of a signature block
/// and refuse to run the script, the text is kept after a longer fixed
/// prefix, which takes the line out of the marker's reach (the tokenizer
/// matches a comment of at most 34 characters); only if that still read as
/// one would the comment name the metadata line instead.
fn pwsh_header_comment(label: &str, text: &str) -> String {
    let shown = script_comment_text(text);
    let line = format!("# {label}: {shown}");
    if !pwsh_reads_as_signature_start(&line) {
        return format!("{line}\n");
    }
    let kept = format!("# {label} (shown as written): {shown}");
    if !pwsh_reads_as_signature_start(&kept) {
        return format!("{kept}\n");
    }
    format!("# {label}: (see the AEROFTP-META line)\n")
}

fn direction_cli_value(direction: CompareDirection) -> &'static str {
    match direction {
        CompareDirection::LocalToRemote => "upload",
        CompareDirection::RemoteToLocal => "download",
        CompareDirection::Bidirectional => "both",
    }
}

/// Format the retry policy as `Some(("3", "1s"))` if it differs from the CLI defaults.
fn retry_overrides(policy: &RetryPolicy) -> (Option<u32>, Option<String>) {
    let max_retries = if policy.max_retries == 3 {
        None
    } else {
        Some(policy.max_retries)
    };
    // CLI default for --retries-sleep is "1s"; emit override only when meaningfully different.
    let sleep = if policy.base_delay_ms == 1000 {
        None
    } else if policy.base_delay_ms.is_multiple_of(1000) {
        Some(format!("{}s", policy.base_delay_ms / 1000))
    } else {
        Some(format!("{}ms", policy.base_delay_ms))
    };
    (max_retries, sleep)
}

/// Build the wrapper script content. The script always embeds an
/// `AEROFTP-META:` JSON line so `import_sync_script` can round-trip it.
pub fn export_sync_script(opts: SyncScriptExportOptions<'_>) -> Result<String, String> {
    let SyncScriptExportOptions {
        profile,
        profile_display_name,
        template_name,
        template_description,
        local_path,
        remote_path,
        exclude_patterns,
        backup_dir,
        modify_window,
        format,
    } = opts;
    let (max_retries, retries_sleep) = retry_overrides(&profile.retry_policy);
    // A command line is a C string: a NUL ends the argument there, so the CLI
    // would get the text before it, another folder, in either shell.
    let arguments = [
        ("profile name", profile_display_name),
        ("local folder", local_path),
        ("remote folder", remote_path),
    ]
    .into_iter()
    .chain(
        exclude_patterns
            .iter()
            .map(|p| ("exclude pattern", p.as_str())),
    );
    for (what, value) in arguments {
        if value.contains('\0') {
            return Err(format!(
                "the {what} holds a NUL character, which no command line can carry, so the script would pass only the text before it; change it"
            ));
        }
    }

    let meta = SyncScriptMeta {
        schema: SYNC_SCRIPT_SCHEMA,
        profile_id: profile.id.clone(),
        profile_name: profile_display_name.to_string(),
        local_path: local_path.to_string(),
        remote_path: remote_path.to_string(),
        direction: profile.direction,
        delete_orphans: profile.delete_orphans,
        update_only: profile.update_only,
        modify_window,
        exclude_patterns: exclude_patterns.to_vec(),
        retries: max_retries,
        retries_sleep: retries_sleep.clone(),
        backup_dir: backup_dir.map(str::to_string),
    };
    // The metadata line is a comment too. JSON escapes CR and LF in a
    // string, but leaves NEL and the line and paragraph separators as they
    // are: they are escaped here, which still reads back as the same string.
    let meta_json = serde_json::to_string(&meta)
        .map_err(|e| e.to_string())?
        .replace('\u{0085}', "\\u0085")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");

    let generated_at = Utc::now().to_rfc3339();
    let direction = direction_cli_value(profile.direction);
    let mut out = String::new();

    match format {
        SyncScriptFormat::Bash => {
            out.push_str("#!/usr/bin/env bash\n");
            out.push_str("# AeroFTP sync script (auto-generated)\n");
            out.push_str(&format!("# Generated: {}\n", generated_at));
            if !template_name.is_empty() {
                out.push_str(&format!(
                    "# Template: {}\n",
                    script_comment_text(template_name)
                ));
            }
            if !template_description.is_empty() {
                out.push_str(&format!(
                    "# Description: {}\n",
                    script_comment_text(template_description)
                ));
            }
            out.push_str(&format!(
                "# Profile: {}\n",
                script_comment_text(profile_display_name)
            ));
            out.push_str("# Re-import via AeroSync > Templates > Import.\n");
            out.push_str(&format!("# {}{}\n", SYNC_SCRIPT_META_PREFIX, meta_json));
            out.push_str("set -euo pipefail\n\n");
            out.push_str(&format!(
                "PROFILE={}\n",
                shell_quote_bash(profile_display_name)
            ));
            out.push_str(&format!("LOCAL={}\n", shell_quote_bash(local_path)));
            out.push_str(&format!("REMOTE={}\n\n", shell_quote_bash(remote_path)));
            out.push_str("aeroftp-cli sync \\\n");
            out.push_str("  --profile \"$PROFILE\" \\\n");
            out.push_str("  \"$LOCAL\" \\\n");
            out.push_str("  \"$REMOTE\" \\\n");
            out.push_str(&format!("  --direction {} \\\n", direction));
            if profile.delete_orphans {
                out.push_str("  --delete \\\n");
                out.push_str(&format!("  --max-delete {} \\\n", UNATTENDED_MAX_DELETE));
            }
            if profile.update_only && profile.direction != CompareDirection::Bidirectional {
                out.push_str("  --update \\\n");
                if let Some(secs) = modify_window {
                    out.push_str(&format!("  --modify-window {} \\\n", secs));
                }
            }
            for pattern in exclude_patterns {
                out.push_str(&format!("  --exclude {} \\\n", shell_quote_bash(pattern)));
            }
            if let Some(retries) = max_retries {
                out.push_str(&format!("  --retries {} \\\n", retries));
            }
            if let Some(sleep) = &retries_sleep {
                out.push_str(&format!(
                    "  --retries-sleep {} \\\n",
                    shell_quote_bash(sleep)
                ));
            }
            // Drop the trailing " \\\n" from the last argument and newline-terminate.
            if out.ends_with(" \\\n") {
                out.truncate(out.len() - 3);
                out.push('\n');
            }
        }
        SyncScriptFormat::PowerShell => {
            // Windows PowerShell 5.1 passes native arguments the legacy way:
            // it drops a `"` inside a value (the CLI gets `/reports/Q1` for
            // `/reports/"Q1"`), drops an empty value (the next argument takes
            // its place), and wraps a value holding a space in `"` without
            // doubling a trailing `\`, which then escapes the closing quote.
            // PowerShell 7.3 and later pass each of them as written with
            // `$PSNativeCommandArgumentPassing = 'Standard'`, so a script
            // with such a value sets it and stops on an older PowerShell
            // before it runs anything.
            let native = [
                ("profile name", profile_display_name),
                ("local folder", local_path),
                ("remote folder", remote_path),
            ]
            .into_iter()
            .chain(
                exclude_patterns
                    .iter()
                    .map(|p| ("exclude pattern", p.as_str())),
            );
            let mut legacy_drops = None;
            for (what, value) in native {
                // `--%` is the stop-parsing marker to the native binder of
                // PowerShell 7.4 and later even when quoted, so the CLI never
                // gets it, whatever the argument passing.
                if value == "--%" {
                    return Err(format!(
                        "the {what} is `--%`, which PowerShell does not pass to aeroftp-cli as an argument, so the script would read the next argument in its place; export it as a shell script or change it"
                    ));
                }
                let drops = if value.contains('"') {
                    Some("holds a double quote")
                } else if value.is_empty() {
                    Some("is empty")
                } else if value.ends_with('\\') && value.chars().any(char::is_whitespace) {
                    Some("holds a space and ends with a backslash")
                } else {
                    None
                };
                if let Some(how) = drops {
                    legacy_drops.get_or_insert(format!("the {what} {how}"));
                }
            }
            out.push_str("#!/usr/bin/env pwsh\n");
            out.push_str("# AeroFTP sync script (auto-generated)\n");
            out.push_str(&format!("# Generated: {}\n", generated_at));
            if !template_name.is_empty() {
                out.push_str(&pwsh_header_comment("Template", template_name));
            }
            if !template_description.is_empty() {
                out.push_str(&pwsh_header_comment("Description", template_description));
            }
            out.push_str(&pwsh_header_comment("Profile", profile_display_name));
            out.push_str("# Re-import via AeroSync > Templates > Import.\n");
            out.push_str(&format!("# {}{}\n", SYNC_SCRIPT_META_PREFIX, meta_json));
            out.push_str("$ErrorActionPreference = 'Stop'\n\n");
            if let Some(why) = legacy_drops {
                out.push_str(&pwsh_header_comment(
                    "Needs PowerShell 7.3 or later",
                    &format!("{why}, which Windows PowerShell 5.1 does not pass to aeroftp-cli as written"),
                ));
                out.push_str(PWSH_STANDARD_ARGUMENT_PASSING);
            }
            out.push_str(&format!(
                "$Profile = {}\n",
                shell_quote_pwsh(profile_display_name)
            ));
            out.push_str(&format!("$Local   = {}\n", shell_quote_pwsh(local_path)));
            out.push_str(&format!("$Remote  = {}\n", shell_quote_pwsh(remote_path)));
            // Every argument is a quoted string: see `pwsh_native_arg`.
            let mut assignments = String::new();
            let mut cmd = String::from("aeroftp-cli sync `\n");
            cmd.push_str("  --profile \"$Profile\" `\n");
            cmd.push_str("  \"$Local\" `\n");
            cmd.push_str("  \"$Remote\" `\n");
            cmd.push_str(&format!("  --direction {} `\n", direction));
            if profile.delete_orphans {
                cmd.push_str("  --delete `\n");
                cmd.push_str(&format!("  --max-delete {} `\n", UNATTENDED_MAX_DELETE));
            }
            if profile.update_only && profile.direction != CompareDirection::Bidirectional {
                cmd.push_str("  --update `\n");
                if let Some(secs) = modify_window {
                    cmd.push_str(&format!("  --modify-window {} `\n", secs));
                }
            }
            for (n, pattern) in exclude_patterns.iter().enumerate() {
                let arg = pwsh_native_arg(pattern, &format!("Exclude{}", n + 1), &mut assignments);
                cmd.push_str(&format!("  --exclude {arg} `\n"));
            }
            if let Some(retries) = max_retries {
                cmd.push_str(&format!("  --retries {} `\n", retries));
            }
            if let Some(sleep) = &retries_sleep {
                let arg = pwsh_native_arg(sleep, "RetriesSleep", &mut assignments);
                cmd.push_str(&format!("  --retries-sleep {arg} `\n"));
            }
            if cmd.ends_with(" `\n") {
                cmd.truncate(cmd.len() - 3);
                cmd.push('\n');
            }
            out.push_str(&assignments);
            out.push('\n');
            out.push_str(&cmd);
        }
    }
    Ok(out)
}

/// Parse the `AEROFTP-META: {...}` line back into a SyncScriptMeta.
/// We only round-trip scripts emitted by `export_sync_script`; arbitrary
/// hand-edited shell scripts are out of scope.
pub fn import_sync_script(script: &str) -> Result<SyncScriptMeta, String> {
    for raw_line in script.lines() {
        let line = raw_line.trim_start_matches(|c: char| c == '#' || c.is_whitespace());
        if let Some(rest) = line.strip_prefix(SYNC_SCRIPT_META_PREFIX) {
            let meta: SyncScriptMeta = serde_json::from_str(rest.trim())
                .map_err(|e| format!("Malformed AEROFTP-META payload: {}", e))?;
            if meta.schema != SYNC_SCRIPT_SCHEMA {
                return Err(format!(
                    "Unsupported script schema version: {}",
                    meta.schema
                ));
            }
            return Ok(meta);
        }
    }
    Err("No AEROFTP-META marker found in script".to_string())
}

#[cfg(test)]
mod exclude_pattern_tests {
    use super::*;

    fn preset() -> Vec<String> {
        vec!["node_modules".to_string(), ".git".to_string()]
    }

    #[test]
    fn explicit_empty_is_preserved_and_missing_uses_the_preset() {
        assert!(resolve_exclude_patterns(Some(vec![]), &preset()).is_empty());
        assert_eq!(resolve_exclude_patterns(None, &preset()), preset());
    }

    #[test]
    fn a_real_caller_list_replaces_the_preset() {
        let mine = vec!["*.tmp".to_string()];
        assert_eq!(
            resolve_exclude_patterns(Some(mine.clone()), &preset()),
            mine
        );
    }

    #[test]
    fn a_preset_with_no_patterns_still_yields_none() {
        assert!(resolve_exclude_patterns(None, &[]).is_empty());
    }
}

#[cfg(test)]
mod sync_script_tests {
    use super::*;

    fn sample_profile() -> SyncProfile {
        let mut p = SyncProfile::mirror();
        p.id = "mirror".to_string();
        p.delete_orphans = true;
        p.exclude_patterns = vec!["*.tmp".to_string(), "node_modules".to_string()];
        p.retry_policy = RetryPolicy {
            max_retries: 5,
            base_delay_ms: 2000,
            max_delay_ms: 10_000,
            backoff_multiplier: 2.0,
            timeout_ms: 120_000,
        };
        p
    }

    /// #979 review: the shell scripts keep the backup folder in their
    /// metadata line too, for the same round trip as `.aeroftp-script`.
    #[test]
    fn a_shell_export_keeps_the_backup_folder_in_its_metadata() {
        let profile = sample_profile();
        for format in [SyncScriptFormat::Bash, SyncScriptFormat::PowerShell] {
            let script = export_sync_script(SyncScriptExportOptions {
                profile: &profile,
                profile_display_name: "My Server",
                template_name: "Daily Backup",
                template_description: "Nightly mirror",
                local_path: "/home/me/proj",
                remote_path: "/backups/proj",
                exclude_patterns: &profile.exclude_patterns,
                backup_dir: Some("history/versions"),
                modify_window: None,
                format,
            })
            .unwrap();
            let meta = import_sync_script(&script).unwrap();
            assert_eq!(meta.backup_dir.as_deref(), Some("history/versions"));
        }
    }

    #[test]
    fn shell_exports_include_update_modify_window() {
        let mut profile = sample_profile();
        profile.update_only = true;
        for window in [Some(60), Some(0), None] {
            for format in [SyncScriptFormat::Bash, SyncScriptFormat::PowerShell] {
                let script = export_sync_script(SyncScriptExportOptions {
                    profile: &profile,
                    profile_display_name: "My Server",
                    template_name: "Daily Backup",
                    template_description: "Nightly mirror",
                    local_path: "/home/me/proj",
                    remote_path: "/backups/proj",
                    exclude_patterns: &profile.exclude_patterns,
                    backup_dir: None,
                    modify_window: window,
                    format,
                })
                .unwrap();
                if let Some(secs) = window {
                    let expected = match format {
                        SyncScriptFormat::Bash => {
                            format!("  --update \\\n  --modify-window {secs} \\\n")
                        }
                        SyncScriptFormat::PowerShell => {
                            format!("  --update `\n  --modify-window {secs} `\n")
                        }
                    };
                    assert!(script.contains(&expected), "{script}");
                } else {
                    assert!(!script.contains("--modify-window"), "{script}");
                }
                assert_eq!(import_sync_script(&script).unwrap().modify_window, window);
            }
        }
    }

    #[test]
    fn shell_exports_cap_unattended_deletes() {
        let profile = sample_profile();
        for format in [SyncScriptFormat::Bash, SyncScriptFormat::PowerShell] {
            let script = export_sync_script(SyncScriptExportOptions {
                profile: &profile,
                profile_display_name: "My Server",
                template_name: "Daily Backup",
                template_description: "Nightly mirror",
                local_path: "/home/me/proj",
                remote_path: "/backups/proj",
                exclude_patterns: &profile.exclude_patterns,
                backup_dir: None,
                modify_window: None,
                format,
            })
            .unwrap();
            let expected = match format {
                SyncScriptFormat::Bash => format!(
                    "  --delete \\\n  --max-delete {} \\\n",
                    UNATTENDED_MAX_DELETE
                ),
                SyncScriptFormat::PowerShell => {
                    format!("  --delete `\n  --max-delete {} `\n", UNATTENDED_MAX_DELETE)
                }
            };
            assert!(script.contains(&expected), "{script}");
        }
    }

    #[test]
    fn bash_export_round_trips_via_meta() {
        let profile = sample_profile();
        let script = export_sync_script(SyncScriptExportOptions {
            profile: &profile,
            profile_display_name: "My Server",
            template_name: "Daily Backup",
            template_description: "Nightly mirror",
            local_path: "/home/me/proj",
            remote_path: "/backups/proj",
            exclude_patterns: &profile.exclude_patterns,
            backup_dir: None,
            modify_window: None,
            format: SyncScriptFormat::Bash,
        })
        .unwrap();
        assert!(script.starts_with("#!/usr/bin/env bash"));
        assert!(script.contains("--direction upload"));
        assert!(script.contains("--delete"));
        assert!(script.contains("--retries 5"));
        assert!(script.contains("--retries-sleep '2s'"));
        let meta = import_sync_script(&script).unwrap();
        assert_eq!(meta.profile_name, "My Server");
        assert_eq!(meta.local_path, "/home/me/proj");
        assert_eq!(meta.remote_path, "/backups/proj");
        assert_eq!(meta.direction, CompareDirection::LocalToRemote);
        assert!(meta.delete_orphans);
        assert_eq!(meta.exclude_patterns, vec!["*.tmp", "node_modules"]);
        assert_eq!(meta.retries, Some(5));
        assert_eq!(meta.retries_sleep.as_deref(), Some("2s"));
    }

    #[test]
    fn pwsh_export_round_trips_via_meta() {
        let profile = sample_profile();
        let script = export_sync_script(SyncScriptExportOptions {
            profile: &profile,
            profile_display_name: "My Server",
            template_name: "",
            template_description: "",
            local_path: "C:\\Users\\Me\\proj",
            remote_path: "/backups/proj",
            exclude_patterns: &profile.exclude_patterns,
            backup_dir: None,
            modify_window: None,
            format: SyncScriptFormat::PowerShell,
        })
        .unwrap();
        assert!(script.starts_with("#!/usr/bin/env pwsh"));
        assert!(script.contains("$ErrorActionPreference = 'Stop'"));
        let meta = import_sync_script(&script).unwrap();
        assert_eq!(meta.local_path, "C:\\Users\\Me\\proj");
    }

    #[test]
    fn shell_quote_bash_escapes_apostrophe() {
        assert_eq!(shell_quote_bash("it's"), "'it'\\''s'");
    }

    #[test]
    fn shell_quote_pwsh_doubles_apostrophe() {
        assert_eq!(shell_quote_pwsh("it's"), "'it''s'");
    }

    /// JSON leaves NEL, U+2028 and U+2029 raw in a string, and editors and
    /// line-based tools may end a line at them: the metadata line of either
    /// format carries them as JSON escapes, and the import reads the
    /// original values back.
    #[test]
    fn the_metadata_line_escapes_every_line_end_and_reads_back_the_values() {
        let profile = sample_profile();
        let local = "C:\\proj\u{0085}a\u{2028}b\u{2029}c";
        let remote = "/backups/\u{2028}x\u{0085}\u{2029}";
        for format in [SyncScriptFormat::Bash, SyncScriptFormat::PowerShell] {
            let script = export_sync_script(SyncScriptExportOptions {
                profile: &profile,
                profile_display_name: "My Server",
                template_name: "t",
                template_description: "",
                local_path: local,
                remote_path: remote,
                exclude_patterns: &profile.exclude_patterns,
                backup_dir: None,
                modify_window: None,
                format,
            })
            .unwrap();
            let meta_line = script
                .split('\n')
                .find(|l| l.starts_with("# AEROFTP-META: "))
                .expect("metadata line");
            for (raw, escape) in [
                ('\u{0085}', "\\u0085"),
                ('\u{2028}', "\\u2028"),
                ('\u{2029}', "\\u2029"),
            ] {
                assert!(!meta_line.contains(raw), "{format:?}: {meta_line:?}");
                assert!(meta_line.contains(escape), "{format:?}: {meta_line:?}");
            }
            let meta = import_sync_script(&script).unwrap();
            assert_eq!(meta.local_path, local, "{format:?}");
            assert_eq!(meta.remote_path, remote, "{format:?}");
        }
    }

    /// Every header field (template name, description, profile name) of
    /// either format stays on its own comment line whatever line end or
    /// separator it holds, and the script that follows is the one written.
    #[test]
    fn every_header_field_stays_one_comment_line_in_both_formats() {
        let profile = sample_profile();
        let breaks = ["\r", "\n", "\r\n", "\u{0085}", "\u{2028}", "\u{2029}"];
        for format in [SyncScriptFormat::Bash, SyncScriptFormat::PowerShell] {
            for field in 0..3 {
                for brk in breaks {
                    let text = format!("a{brk}echo pwned{brk}b");
                    let pick = |n: usize, default: &'static str| {
                        if n == field {
                            text.clone()
                        } else {
                            default.to_string()
                        }
                    };
                    let (template, description, name) =
                        (pick(0, "t"), pick(1, "d"), pick(2, "My Server"));
                    let script = export_sync_script(SyncScriptExportOptions {
                        profile: &profile,
                        profile_display_name: &name,
                        template_name: &template,
                        template_description: &description,
                        local_path: "/l",
                        remote_path: "/r",
                        exclude_patterns: &[],
                        backup_dir: None,
                        modify_window: None,
                        format,
                    })
                    .unwrap();
                    // The header: every line up to the metadata line.
                    let meta = script.find("# AEROFTP-META: ").expect("metadata line");
                    let header = &script[..meta];
                    assert!(
                        !header.contains(['\r', '\u{0085}', '\u{2028}', '\u{2029}']),
                        "{format:?} field {field} {brk:?}:\n{script}"
                    );
                    assert!(
                        header.lines().all(|l| l.starts_with('#')),
                        "{format:?} field {field} {brk:?}:\n{script}"
                    );
                    let label = ["# Template: ", "# Description: ", "# Profile: "][field];
                    let shown = header
                        .lines()
                        .find(|l| l.starts_with(label))
                        .unwrap_or_else(|| panic!("{format:?} {label}:\n{script}"));
                    assert!(shown.contains("echo pwned"), "{shown:?}");
                }
            }
        }
    }

    /// A header field that PowerShell's tokenizer would read as the start of
    /// a signature block (it then refuses to run the script) is shown after a
    /// longer prefix that the tokenizer does not match, so the template's
    /// name and description stay visible in the script.
    #[test]
    fn a_header_field_never_reads_as_a_signature_block() {
        assert!(pwsh_reads_as_signature_start(
            "# SIG # Begin signature block"
        ));
        assert!(pwsh_reads_as_signature_start(
            "# Profile: SIG # Begin signature block"
        ));
        assert!(pwsh_reads_as_signature_start(
            "# Profile: S\u{130}G # Beg\u{130}n signature block"
        ));
        assert!(!pwsh_reads_as_signature_start("# Profile: My Server"));
        assert!(!pwsh_reads_as_signature_start(
            "# Profile: (see the AEROFTP-META line)"
        ));
        let profile = sample_profile();
        for name in [
            "SIG # Begin signature block",
            "sig#beginsignatureblock",
            "SIG # Begin signatur\u{7}e block",
            "SIG # Begin signature",
            "S\u{130}G # Beg\u{130}n signature block",
        ] {
            let script = export_sync_script(SyncScriptExportOptions {
                profile: &profile,
                profile_display_name: name,
                template_name: name,
                template_description: name,
                local_path: "/l",
                remote_path: "/r",
                exclude_patterns: &[],
                backup_dir: None,
                modify_window: None,
                format: SyncScriptFormat::PowerShell,
            })
            .unwrap();
            for line in script.lines().filter(|l| l.starts_with('#')) {
                if line.starts_with("# AEROFTP-META: ") {
                    continue;
                }
                assert!(!pwsh_reads_as_signature_start(line), "{line:?}");
            }
            // Each field keeps its text, plainly or after the longer prefix.
            for label in ["Template", "Description", "Profile"] {
                let text = script_comment_text(name);
                let shown = [
                    format!("# {label}: {text}"),
                    format!("# {label} (shown as written): {text}"),
                ];
                assert!(
                    script.lines().any(|l| shown.iter().any(|s| s == l)),
                    "{label} {name:?}:\n{script}"
                );
            }
            // The full marker itself goes the longer way, still shown.
            if name == "SIG # Begin signature block" {
                assert!(
                    script.contains("# Template (shown as written): SIG # Begin signature block\n"),
                    "{script}"
                );
            }
            assert_eq!(import_sync_script(&script).unwrap().profile_name, name);
            // Each PowerShell here runs the script to its command: one that
            // read a header line as a signature block would stop before it.
            for shell in powershells() {
                let (args, _) = run_pwsh_script(shell, &script);
                assert_eq!(
                    args.first().map(String::as_str),
                    Some("sync"),
                    "{shell} {name:?}"
                );
            }
        }
    }

    /// Windows PowerShell 5.1 drops a `"` inside a native argument and an
    /// empty one, and lets the trailing `\` of a spaced value escape its
    /// closing quote: a script holding such a value stops on a PowerShell
    /// older than 7.3 and has the newer ones pass it as written, whichever
    /// field carries it. `--%` has no PowerShell form at all.
    #[test]
    fn a_value_windows_powershell_drops_needs_powershell_7_3() {
        let profile = sample_profile();
        let export = |name: &str, local: &str, remote: &str, exclude: &[String], format| {
            export_sync_script(SyncScriptExportOptions {
                profile: &profile,
                profile_display_name: name,
                template_name: "",
                template_description: "",
                local_path: local,
                remote_path: remote,
                exclude_patterns: exclude,
                backup_dir: None,
                modify_window: None,
                format,
            })
        };
        let quoted = ["*.\"tmp\"".to_string()];
        let spaced = ["My Docs\\".to_string()];
        let empty = [String::new()];
        for (name, local, remote, exclude, why) in [
            (
                "p\"x",
                "/l",
                "/r",
                &[][..],
                "the profile name holds a double quote",
            ),
            (
                "p",
                "/l/\"a\"",
                "/r",
                &[][..],
                "the local folder holds a double quote",
            ),
            (
                "p",
                "/l",
                "/reports/\"Q1\"",
                &[][..],
                "the remote folder holds a double quote",
            ),
            (
                "p",
                "/l",
                "/r",
                &quoted[..],
                "the exclude pattern holds a double quote",
            ),
            (
                "p",
                "C:\\My Docs\\",
                "/r",
                &[][..],
                "the local folder holds a space and ends with a backslash",
            ),
            (
                "p",
                "/l",
                "/my docs\\",
                &[][..],
                "the remote folder holds a space and ends with a backslash",
            ),
            (
                "my p\\",
                "/l",
                "/r",
                &[][..],
                "the profile name holds a space and ends with a backslash",
            ),
            (
                "p",
                "/l",
                "/r",
                &spaced[..],
                "the exclude pattern holds a space and ends with a backslash",
            ),
            ("p", "/l", "/r", &empty[..], "the exclude pattern is empty"),
            ("p", "/l", "", &[][..], "the remote folder is empty"),
            ("", "/l", "/r", &[][..], "the profile name is empty"),
        ] {
            let script =
                export(name, local, remote, exclude, SyncScriptFormat::PowerShell).unwrap();
            assert!(
                script.contains(&format!(
                    "# Needs PowerShell 7.3 or later: {why}, which Windows PowerShell 5.1 does not pass to aeroftp-cli as written\n{PWSH_STANDARD_ARGUMENT_PASSING}"
                )),
                "{why}:\n{script}"
            );
            // The gate comes before the first value is bound or passed.
            assert!(
                script.find(PWSH_STANDARD_ARGUMENT_PASSING) < script.find("$Profile = "),
                "{script}"
            );
            let meta = import_sync_script(&script).unwrap();
            assert_eq!(
                (
                    meta.profile_name.as_str(),
                    meta.local_path.as_str(),
                    meta.remote_path.as_str(),
                    &meta.exclude_patterns[..]
                ),
                (name, local, remote, exclude)
            );
        }
        let marker = ["--%".to_string()];
        for (name, local, remote, exclude, what) in [
            ("p", "/l", "/r", &marker[..], "exclude pattern"),
            ("--%", "/l", "/r", &[][..], "profile name"),
            ("p", "--%", "/r", &[][..], "local folder"),
        ] {
            let err =
                export(name, local, remote, exclude, SyncScriptFormat::PowerShell).unwrap_err();
            assert!(err.starts_with(&format!("the {what} is `--%`")), "{err}");
        }
        // Any other value runs on every PowerShell, with no gate.
        let ordinary = ["*.tmp".to_string(), "--x".to_string()];
        for local in ["/l", "C:\\", "C:\\Docs\\", "C:\\My Docs"] {
            let script = export("p", local, "/", &ordinary, SyncScriptFormat::PowerShell).unwrap();
            assert!(
                !script.contains("PSNativeCommandArgumentPassing"),
                "{local}"
            );
            assert!(!script.contains("Needs PowerShell"), "{local}");
        }
    }

    /// A command line is a C string: a NUL would end the value there and the
    /// CLI would get another folder. No script carries one, in either shell.
    #[test]
    fn a_nul_in_a_value_has_no_script() {
        let profile = sample_profile();
        let nul = ["*.t\0mp".to_string()];
        for format in [SyncScriptFormat::Bash, SyncScriptFormat::PowerShell] {
            for (name, local, remote, exclude, what) in [
                ("p\0x", "/l", "/r", &[][..], "profile name"),
                ("p", "/l\0x", "/r", &[][..], "local folder"),
                ("p", "/l", "/reports\0old", &[][..], "remote folder"),
                ("p", "/l", "/r", &nul[..], "exclude pattern"),
            ] {
                let err = export_sync_script(SyncScriptExportOptions {
                    profile: &profile,
                    profile_display_name: name,
                    template_name: "",
                    template_description: "",
                    local_path: local,
                    remote_path: remote,
                    exclude_patterns: exclude,
                    backup_dir: None,
                    modify_window: None,
                    format,
                })
                .unwrap_err();
                assert!(
                    err.starts_with(&format!("the {what} holds a NUL character")),
                    "{err}"
                );
            }
        }
    }

    /// PowerShell on Unix expands a native argument that is not a quoted
    /// string when it matches files: with `$Local` or an expression the
    /// command got `proj1` for `proj?` and `café-one` for `café*`. Run from
    /// a folder holding such files, the real `aeroftp-cli` (a native stub
    /// here) gets every value as written.
    #[cfg(unix)]
    #[test]
    fn a_wildcard_value_reaches_the_native_command_as_written() {
        let Ok(run) = std::process::Command::new("pwsh")
            .args(["-NoProfile", "-NonInteractive", "-Command", "exit 0"])
            .output()
        else {
            assert!(
                std::env::var_os("GITHUB_ACTIONS").is_none(),
                "pwsh not found on the CI runner"
            );
            eprintln!("no pwsh here: the native-argument test did not run");
            return;
        };
        assert!(run.status.success());
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        for file in ["proj1", "rem-x", "caf\u{e9}-one", "a.log", "My-file"] {
            std::fs::write(work.join(file), b"").unwrap();
        }
        crate::util::script_stub::install(
            bin.join("aeroftp-cli"),
            "for a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$AEROFTP_ARGS_OUT\"\n",
        );
        let mut profile = sample_profile();
        profile.exclude_patterns = vec!["caf\u{e9}*".into(), "*.log".into()];
        let script = export_sync_script(SyncScriptExportOptions {
            profile: &profile,
            profile_display_name: "My*",
            template_name: "t",
            template_description: "",
            local_path: "proj?",
            remote_path: "rem*",
            exclude_patterns: &profile.exclude_patterns,
            backup_dir: None,
            modify_window: None,
            format: SyncScriptFormat::PowerShell,
        })
        .unwrap();
        let script_path = dir.path().join("sync.ps1");
        std::fs::write(&script_path, script.as_bytes()).unwrap();
        let out = dir.path().join("args.txt");
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let run = std::process::Command::new("pwsh")
            .args(["-NoProfile", "-NonInteractive", "-File"])
            .arg(&script_path)
            .current_dir(&work)
            .env("PATH", path)
            .env("AEROFTP_ARGS_OUT", &out)
            .output()
            .unwrap();
        let args = std::fs::read_to_string(&out).unwrap_or_else(|_| {
            panic!(
                "the script did not reach aeroftp-cli: {}",
                String::from_utf8_lossy(&run.stderr)
            )
        });
        let args: Vec<&str> = args.lines().collect();
        let direction = direction_cli_value(profile.direction);
        let max_delete = UNATTENDED_MAX_DELETE.to_string();
        let expected = [
            "sync",
            "--profile",
            "My*",
            "proj?",
            "rem*",
            "--direction",
            direction,
            "--delete",
            "--max-delete",
            &max_delete,
            "--exclude",
            "caf\u{e9}*",
            "--exclude",
            "*.log",
            "--retries",
            "5",
            "--retries-sleep",
            "2s",
        ];
        assert_eq!(args, expected, "{script}");
    }

    /// The PowerShell script of `local` as the local folder, `template` as
    /// the template name: the one place both a value and a comment go.
    fn pwsh_script_of(local: &str, template: &str) -> String {
        let profile = sample_profile();
        export_sync_script(SyncScriptExportOptions {
            profile: &profile,
            profile_display_name: "My Server",
            template_name: template,
            template_description: "",
            local_path: local,
            remote_path: "/backups/proj",
            exclude_patterns: &profile.exclude_patterns,
            backup_dir: None,
            modify_window: None,
            format: SyncScriptFormat::PowerShell,
        })
        .unwrap()
    }

    /// Strings a script must carry unchanged: typographic quotes, letters
    /// whose UTF-8 holds a byte Windows-1252 reads as a quote (`ё` is
    /// `D1 91`), a character outside the BMP, an apostrophe, a bare CR.
    const PWSH_VALUES: [&str; 6] = [
        "C:\\Users\\Me\\proj",
        "it's ‘mine’ ‚or‛ yours",
        "Документы\\ёлка",
        "😀 emoji",
        "a\rb",
        "’; New-Item -ItemType File -Path $env:AEROFTP_PWSH_MARKER #",
    ];

    /// For an ASCII value the script is what it always was: one
    /// single-quoted literal, the ASCII apostrophe doubled.
    #[test]
    fn a_printable_ascii_value_is_the_same_single_quoted_literal_as_before() {
        let script = pwsh_script_of("C:\\Users\\Me\\it's", "Nightly");
        let lines: Vec<&str> = script
            .lines()
            .filter(|l| !l.starts_with("# Generated: ") && !l.starts_with("# AEROFTP-META: "))
            .collect();
        assert_eq!(
            lines[..8],
            [
                "#!/usr/bin/env pwsh",
                "# AeroFTP sync script (auto-generated)",
                "# Template: Nightly",
                "# Profile: My Server",
                "# Re-import via AeroSync > Templates > Import.",
                "$ErrorActionPreference = 'Stop'",
                "",
                "$Profile = 'My Server'",
            ]
        );
        assert!(
            script.contains("\n$Local   = 'C:\\Users\\Me\\it''s'\n$Remote  = '/backups/proj'\n"),
            "{script}"
        );
    }

    /// Evaluate the expression `shell_quote_pwsh` writes, by the language's
    /// documented rules: a literal opens and closes on any of the five single
    /// quotes (U+0027, U+2018 to U+201B), and inside it two quotes in a row
    /// stand for the second. A value must come back whole, with nothing left
    /// after it: anything left would be code.
    fn eval_pwsh_expression(text: &str) -> Option<(String, &str)> {
        const QUOTES: [char; 5] = ['\'', '\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}'];
        fn literal(text: &str) -> Option<(String, &str)> {
            let mut chars = text.char_indices().peekable();
            let (_, open) = chars.next()?;
            if !QUOTES.contains(&open) {
                return None;
            }
            let mut value = String::new();
            while let Some((i, c)) = chars.next() {
                if !QUOTES.contains(&c) {
                    value.push(c);
                    continue;
                }
                match chars.peek() {
                    Some(&(_, next)) if QUOTES.contains(&next) => {
                        value.push(next);
                        chars.next();
                    }
                    _ => return Some((value, &text[i + c.len_utf8()..])),
                }
            }
            None
        }
        fn part(text: &str) -> Option<(String, &str)> {
            if let Some(rest) = text.strip_prefix("[char]::ConvertFromUtf32(0x") {
                let end = rest.find(')')?;
                let c = char::from_u32(u32::from_str_radix(&rest[..end], 16).ok()?)?;
                return Some((c.to_string(), &rest[end + 1..]));
            }
            literal(text)
        }
        let Some(mut rest) = text.strip_prefix('(') else {
            return literal(text);
        };
        let mut value = String::new();
        loop {
            let (piece, after) = part(rest)?;
            value.push_str(&piece);
            if let Some(after) = after.strip_prefix(" + ") {
                rest = after;
            } else {
                return Some((value, after.strip_prefix(')')?));
            }
        }
    }

    /// #56's sibling (PowerShell): every value comes back whole from the
    /// expression written for it, the script is printable ASCII but for its
    /// line ends and its comments, and a CR in a name stays in its comment.
    /// Today's quoting fails the first: a typographic quote closed the
    /// literal, and the rest of the value was left as code.
    #[test]
    fn every_value_reads_back_whole_and_nothing_follows_it() {
        for value in PWSH_VALUES {
            let quoted = shell_quote_pwsh(value);
            assert_eq!(
                eval_pwsh_expression(&quoted),
                Some((value.to_string(), "")),
                "{quoted}"
            );
            let script = pwsh_script_of(value, "t\r$(New-Item -ItemType File -Path x)\u{2028}y");
            for line in script.split(['\r', '\n']) {
                if !line.starts_with('#') {
                    assert!(line.chars().all(|c| (' '..='~').contains(&c)), "{line:?}");
                    assert!(
                        !line.contains("New-Item") || line.starts_with("$Local   = "),
                        "{line:?}"
                    );
                }
            }
            let local = script
                .lines()
                .find_map(|l| l.strip_prefix("$Local   = "))
                .unwrap();
            assert_eq!(eval_pwsh_expression(local), Some((value.to_string(), "")));
            assert_eq!(import_sync_script(&script).unwrap().local_path, value);
        }
        // The old quoting, for the record: the literal closes early.
        let old = format!("'{}'", PWSH_VALUES[5].replace('\'', "''"));
        assert_ne!(eval_pwsh_expression(&old).unwrap().1, "");
    }

    /// The PowerShells on this machine (on Windows, Windows PowerShell 5.1 is
    /// always there; `pwsh` is on the CI runners).
    fn powershells() -> Vec<&'static str> {
        let found: Vec<&str> = ["pwsh", "powershell"]
            .into_iter()
            .filter(|exe| {
                std::process::Command::new(exe)
                    .args(["-NoProfile", "-NonInteractive", "-Command", "exit 0"])
                    .output()
                    .is_ok_and(|o| o.status.success())
            })
            .collect();
        if cfg!(windows) {
            assert!(
                found.contains(&"powershell"),
                "Windows PowerShell 5.1 not found"
            );
        }
        // The GitHub runners that run this test (Linux and Windows) ship
        // `pwsh`: there a pass means it ran, not that it found nothing.
        if std::env::var_os("GITHUB_ACTIONS").is_some() {
            assert!(found.contains(&"pwsh"), "pwsh not found on the CI runner");
        }
        found
    }

    /// Run `script` (written as the app writes it: UTF-8, no byte order
    /// mark) in `shell`, with `aeroftp-cli` replaced by a function that
    /// records its arguments as the text a native command receives (a
    /// function gets the `50` of `--max-delete 50` as a number). The
    /// arguments, and whether the marker file a value's code would create
    /// exists.
    fn run_pwsh_script(shell: &str, script: &str) -> (Vec<String>, bool) {
        let dir = tempfile::tempdir().unwrap();
        let script_path = dir.path().join("sync.ps1");
        std::fs::write(&script_path, script.as_bytes()).unwrap();
        let probe = dir.path().join("probe.ps1");
        std::fs::write(
            &probe,
            "param($Script, $Out)\n\
             function aeroftp-cli { ConvertTo-Json -InputObject @($args | ForEach-Object { [string]$_ }) -Compress | Set-Content -LiteralPath $Out -Encoding UTF8 }\n\
             . $Script\n",
        )
        .unwrap();
        let out = dir.path().join("args.json");
        let marker = dir.path().join("marker");
        let run = std::process::Command::new(shell)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&probe)
            .arg(&script_path)
            .arg(&out)
            .env("AEROFTP_PWSH_MARKER", &marker)
            .output()
            .unwrap();
        let recorded = std::fs::read_to_string(&out);
        let args = recorded
            .as_ref()
            .ok()
            .and_then(|json| serde_json::from_str(json.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_else(|| {
                panic!(
                    "{shell} did not run the script ({}): recorded {recorded:?}\nstdout: {}\nstderr: {}",
                    run.status,
                    String::from_utf8_lossy(&run.stdout),
                    String::from_utf8_lossy(&run.stderr)
                )
            });
        (args, marker.exists())
    }

    /// Whether PowerShell ends a single-quoted literal on one of `chars`.
    fn closes_a_single_quote(chars: &[char]) -> bool {
        chars
            .iter()
            .any(|c| matches!(c, '\'' | '\u{2018}'..='\u{201B}'))
    }

    /// How `shell` reads a script with no byte order mark: the characters it
    /// sees for the UTF-8 bytes of `ё` and of `’`, each probed on its own (in
    /// a double-byte code page such as 932 a trailing byte of one can pair
    /// with the next byte). `pwsh` reads UTF-8; Windows PowerShell 5.1 reads
    /// the active ANSI code page, Windows-1252 on the runners, or UTF-8.
    fn pwsh_source_decoding(shell: &str) -> (Vec<char>, Vec<char>) {
        (pwsh_decodes(shell, "ё"), pwsh_decodes(shell, "’"))
    }

    /// The characters `shell` reads for the UTF-8 bytes of `text` in a
    /// script with no byte order mark.
    fn pwsh_decodes(shell: &str, text: &str) -> Vec<char> {
        let dir = tempfile::tempdir().unwrap();
        let probe = dir.path().join("decoding.ps1");
        // A double-quoted string, closed by an ASCII space first: none of
        // these bytes reads as a double quote under UTF-8 or Windows-1252.
        std::fs::write(
            &probe,
            format!(
                "Set-Content -LiteralPath $args[0] -Encoding ASCII -Value ((\"{text} \".ToCharArray() | ForEach-Object {{ [int]$_ }}) -join ',')\n"
            ),
        )
        .unwrap();
        let out = dir.path().join("decoding.txt");
        let run = std::process::Command::new(shell)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&probe)
            .arg(&out)
            .output()
            .unwrap();
        let text = std::fs::read_to_string(&out).unwrap_or_else(|_| {
            panic!(
                "{shell} did not run the decoding probe: {}",
                String::from_utf8_lossy(&run.stderr)
            )
        });
        let mut chars: Vec<char> = text
            .trim()
            .split(',')
            .map(|n| char::from_u32(n.parse().unwrap()).unwrap())
            .collect();
        // The space that closes the probe's text, which a lead byte may
        // have taken with it.
        if chars.last() == Some(&' ') {
            chars.pop();
        }
        chars
    }

    /// The hole of the old quoting follows the source decoding: under UTF-8
    /// it is the typographic quote, under Windows-1252 the `0x91` inside the
    /// UTF-8 of `ё` (only the five bytes involved are mapped here).
    #[test]
    fn the_old_quoting_hole_follows_the_source_decoding() {
        let utf8 = |s: &str| s.chars().collect::<Vec<_>>();
        let cp1252 = |s: &str| {
            s.bytes()
                .map(|b| match b {
                    0x80 => '\u{20AC}',
                    0x91 => '\u{2018}',
                    0x99 => '\u{2122}',
                    b => char::from(b),
                })
                .collect::<Vec<_>>()
        };
        assert!(!closes_a_single_quote(&utf8("ё")));
        assert!(closes_a_single_quote(&utf8("’")));
        assert_eq!(cp1252("ё"), ['\u{d1}', '\u{2018}']);
        assert!(closes_a_single_quote(&cp1252("ё")));
        assert_eq!(cp1252("’"), ['\u{e2}', '\u{20AC}', '\u{2122}']);
        assert!(!closes_a_single_quote(&cp1252("’")));
    }

    /// The same on the real thing: every PowerShell on the machine runs the
    /// script with each value as one argument, and runs no code of it. With
    /// today's quoting it ran the code after a character the shell reads as a
    /// single quote: the typographic quote in `pwsh`, which reads the script
    /// as UTF-8, and the `0x91` of `ё` in Windows PowerShell 5.1 under
    /// Windows-1252. The test measures each shell's decoding, shows the hole
    /// it leaves, then the fix.
    #[test]
    fn every_powershell_runs_the_script_with_the_values_it_was_given() {
        let shells = powershells();
        if shells.is_empty() {
            eprintln!("no PowerShell here: only the tokenizer test ran");
            return;
        }
        let attack = "; New-Item -ItemType File -Path $env:AEROFTP_PWSH_MARKER #";
        for shell in shells {
            for value in PWSH_VALUES {
                let script = pwsh_script_of(
                    value,
                    "t\rNew-Item -ItemType File -Path $env:AEROFTP_PWSH_MARKER",
                );
                let (args, ran) = run_pwsh_script(shell, &script);
                assert!(!ran, "{shell}: a value or a comment ran as code: {value:?}");
                assert_eq!(
                    args.iter().filter(|a| *a == value).count(),
                    1,
                    "{shell}: {value:?} -> {args:?}"
                );
            }
            // Today's quoting, on the same shell: the hole it leaves.
            let old = |value: &str| {
                format!(
                    "$ErrorActionPreference = 'Stop'\n$Local = '{}'\naeroftp-cli $Local\n",
                    value.replace('\'', "''")
                )
            };
            // What the shell reads for those bytes decides where the old
            // literal closes; `pwsh` always reads UTF-8, so it shows the hole.
            let (yo, quote) = pwsh_source_decoding(shell);
            if shell == "pwsh" {
                assert_eq!(quote, ['’'], "pwsh reads a script as UTF-8");
            }
            let (_, ran) = run_pwsh_script(shell, &old(&format!("’{attack}")));
            assert_eq!(
                ran,
                closes_a_single_quote(&quote),
                "{shell}: a typographic quote read as {quote:?}"
            );
            let (_, ran) = run_pwsh_script(shell, &old(&format!("ё{attack}")));
            assert_eq!(
                ran,
                closes_a_single_quote(&yo),
                "{shell}: `ё` read as {yo:?}"
            );
        }
    }

    /// Run `script` in `shell` with `aeroftp-cli` a native command that
    /// records the arguments it receives across the process boundary, where
    /// Windows PowerShell 5.1 applies its legacy argument passing: on Unix
    /// a command on `PATH`, on Windows Python (`aeroftp-cli` a function
    /// handing its arguments on to it, since a test cannot build an `.exe`).
    /// `None` when this machine has no native probe; otherwise the process's
    /// result and the arguments, `None` when the command was not reached.
    fn run_pwsh_with_native_probe(
        shell: &str,
        script: &str,
    ) -> Option<(std::process::Output, Option<Vec<String>>)> {
        let dir = tempfile::tempdir().unwrap();
        let script_path = dir.path().join("sync.ps1");
        std::fs::write(&script_path, script.as_bytes()).unwrap();
        let out = dir.path().join("argv");
        let mut run = std::process::Command::new(shell);
        run.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .env("AEROFTP_ARGS_OUT", &out);
        if cfg!(windows) {
            let python = std::process::Command::new("python")
                .args(["-c", "pass"])
                .output()
                .is_ok_and(|o| o.status.success());
            if !python {
                assert!(
                    std::env::var_os("GITHUB_ACTIONS").is_none(),
                    "python not found on the Windows runner"
                );
                return None;
            }
            let probe_py = dir.path().join("argv.py");
            std::fs::write(
                &probe_py,
                "import json, os, sys\nopen(os.environ['AEROFTP_ARGS_OUT'], 'w', encoding='utf-8').write(json.dumps(sys.argv[1:]))\n",
            )
            .unwrap();
            let probe = dir.path().join("probe.ps1");
            std::fs::write(
                &probe,
                "param($Script)\nfunction aeroftp-cli { & python $env:AEROFTP_ARGV_PY @args }\n. $Script\n",
            )
            .unwrap();
            run.arg(&probe)
                .arg(&script_path)
                .env("AEROFTP_ARGV_PY", &probe_py);
        } else {
            #[cfg(unix)]
            {
                let bin = dir.path().join("bin");
                std::fs::create_dir_all(&bin).unwrap();
                crate::util::script_stub::install(
                    bin.join("aeroftp-cli"),
                    "for a in \"$@\"; do printf '%s\\0' \"$a\"; done > \"$AEROFTP_ARGS_OUT\"\n",
                );
                let path = format!(
                    "{}:{}",
                    bin.display(),
                    std::env::var("PATH").unwrap_or_default()
                );
                run.arg(&script_path).env("PATH", path);
            }
        }
        let output = run.output().unwrap();
        let args = std::fs::read_to_string(&out).ok().map(|recorded| {
            if cfg!(windows) {
                serde_json::from_str(&recorded).unwrap()
            } else {
                recorded
                    .strip_suffix('\0')
                    .map(|r| r.split('\0').map(str::to_string).collect())
                    .unwrap_or_default()
            }
        });
        Some((output, args))
    }

    /// Every PowerShell here hands the values to a native `aeroftp-cli` as
    /// written, in order; a value Windows PowerShell 5.1 does not pass as
    /// written reaches the command on PowerShell 7.3 and later, and on 5.1
    /// the script stops before it.
    #[test]
    fn every_powershell_hands_a_native_command_the_values_as_written() {
        let shells = powershells();
        if shells.is_empty() {
            eprintln!("no PowerShell here: the native-argument test did not run");
            return;
        }
        let mut profile = sample_profile();
        profile.delete_orphans = false;
        // The CLI's own retry defaults: no retry argument.
        profile.retry_policy.max_retries = 3;
        profile.retry_policy.base_delay_ms = 1000;
        let direction = direction_cli_value(profile.direction);
        let spaced_local = if cfg!(windows) {
            "C:\\My Docs\\"
        } else {
            "/tmp/my docs\\"
        };
        let cases: [(&str, &str, &str, Vec<String>, bool); 4] = [
            (
                "My Server",
                "C:\\My Docs\\a b",
                "/a b/$x `y 'z' caf\u{e9}",
                vec!["*.tmp".into(), "a b\\c".into()],
                false,
            ),
            ("p", "/l", "/reports/\"Q1\"", vec!["*.\"x\" y".into()], true),
            ("p", spaced_local, "/r", vec![], true),
            ("p", "/l", "/r", vec![String::new(), "*.log".into()], true),
        ];
        for shell in shells {
            let modern = std::process::Command::new(shell)
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "if ($PSVersionTable.PSVersion.Major -gt 7 -or ($PSVersionTable.PSVersion.Major -eq 7 -and $PSVersionTable.PSVersion.Minor -ge 3)) { exit 0 } else { exit 1 }",
                ])
                .output()
                .unwrap()
                .status
                .success();
            for (name, local, remote, exclude, gated) in &cases {
                let script = export_sync_script(SyncScriptExportOptions {
                    profile: &profile,
                    profile_display_name: name,
                    template_name: "",
                    template_description: "",
                    local_path: local,
                    remote_path: remote,
                    exclude_patterns: exclude,
                    backup_dir: None,
                    modify_window: None,
                    format: SyncScriptFormat::PowerShell,
                })
                .unwrap();
                let mut expected: Vec<&str> = vec![
                    "sync",
                    "--profile",
                    name,
                    local,
                    remote,
                    "--direction",
                    direction,
                ];
                for pattern in exclude {
                    expected.extend(["--exclude", pattern.as_str()]);
                }
                let Some((output, args)) = run_pwsh_with_native_probe(shell, &script) else {
                    return;
                };
                if *gated && !modern {
                    // The script stops before the command, says why, and
                    // fails.
                    assert!(
                        args.is_none(),
                        "{shell} below 7.3 ran a gated script: {args:?}"
                    );
                    assert!(!output.status.success(), "{shell}: {output:?}");
                    let said = format!(
                        "{}{}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    );
                    // The console may wrap the message: read it without
                    // whitespace.
                    let said: String = said.split_whitespace().collect();
                    assert!(said.contains("PowerShell7.3orlater"), "{shell}: {said}");
                } else {
                    let args: Option<Vec<&str>> = args
                        .as_ref()
                        .map(|a| a.iter().map(String::as_str).collect());
                    assert_eq!(args, Some(expected), "{shell}\n{script}\n{output:?}");
                }
            }
        }
    }

    #[test]
    fn import_rejects_missing_marker() {
        assert!(import_sync_script("#!/usr/bin/env bash\necho hi\n").is_err());
    }

    #[test]
    fn cli_default_policy_omits_overrides() {
        // The CLI defaults to `--retries 3` and `--retries-sleep "1s"`. A
        // profile that already matches those should emit no override flags.
        let p = SyncProfile {
            retry_policy: RetryPolicy {
                max_retries: 3,
                base_delay_ms: 1000,
                max_delay_ms: 10_000,
                backoff_multiplier: 2.0,
                timeout_ms: 120_000,
            },
            ..SyncProfile::mirror()
        };
        let (r, s) = retry_overrides(&p.retry_policy);
        assert!(r.is_none() && s.is_none());
    }
}

// =============================
// Metadata-Aware Rollback (#154)
// =============================

/// Pre-sync snapshot for rollback capability
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncSnapshot {
    pub id: String,
    pub created_at: DateTime<Utc>,
    pub local_path: String,
    pub remote_path: String,
    pub files: HashMap<String, FileSnapshotEntry>,
}

/// Per-file state captured in a snapshot
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileSnapshotEntry {
    pub size: u64,
    pub modified: Option<DateTime<Utc>>,
    pub checksum: Option<String>,
    pub action_taken: String,
}

/// Create a pre-sync snapshot from the current sync index
pub fn create_sync_snapshot(
    local_path: &str,
    remote_path: &str,
    index: &SyncIndex,
) -> SyncSnapshot {
    let files: HashMap<String, FileSnapshotEntry> = index
        .files
        .iter()
        .filter(|(_, entry)| !entry.is_dir)
        .map(|(path, entry)| {
            (
                path.clone(),
                FileSnapshotEntry {
                    size: entry.size,
                    modified: entry.modified,
                    checksum: None,
                    action_taken: String::new(),
                },
            )
        })
        .collect();

    SyncSnapshot {
        id: uuid::Uuid::new_v4().to_string(),
        created_at: Utc::now(),
        local_path: local_path.to_string(),
        remote_path: remote_path.to_string(),
        files,
    }
}

/// Directory where snapshots are stored
fn snapshots_dir() -> Result<PathBuf, String> {
    let dir = crate::portable::aeroftp_data_root()
        .ok_or_else(|| "Cannot determine AeroFTP data root".to_string())?
        .join("sync-snapshots");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

/// Save a snapshot to disk
pub fn save_sync_snapshot(snapshot: &SyncSnapshot) -> Result<(), String> {
    let dir = snapshots_dir()?;
    let data = serde_json::to_string(snapshot).map_err(|e| e.to_string())?;
    std::fs::write(dir.join(format!("{}.json", snapshot.id)), data).map_err(|e| e.to_string())
}

/// List all snapshots, sorted by date (newest first), max 10
pub fn list_sync_snapshots() -> Result<Vec<SyncSnapshot>, String> {
    let dir = snapshots_dir()?;
    let mut snapshots: Vec<SyncSnapshot> = std::fs::read_dir(&dir)
        .map_err(|e| e.to_string())?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .filter_map(|entry| {
            std::fs::read_to_string(entry.path())
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
        })
        .collect();
    snapshots.sort_by_key(|b| std::cmp::Reverse(b.created_at));
    snapshots.truncate(10);

    // Cleanup: keep only last 5 snapshots on disk
    let all_files: Vec<_> = std::fs::read_dir(&dir)
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
        .collect();
    if all_files.len() > 5 {
        let mut by_time: Vec<_> = all_files
            .into_iter()
            .filter_map(|e| {
                e.metadata().ok().map(|m| {
                    (
                        e.path(),
                        m.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH),
                    )
                })
            })
            .collect();
        by_time.sort_by_key(|b| std::cmp::Reverse(b.1));
        for (path, _) in by_time.into_iter().skip(5) {
            let _ = std::fs::remove_file(path);
        }
    }

    Ok(snapshots)
}

/// Delete a specific snapshot by ID
pub fn delete_sync_snapshot(id: &str) -> Result<(), String> {
    validate_filesystem_id(id)?;
    let dir = snapshots_dir()?;
    let path = dir.join(format!("{}.json", id));
    if path.exists() {
        std::fs::remove_file(&path).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Load a specific snapshot by ID
pub fn load_sync_snapshot(id: &str) -> Result<SyncSnapshot, String> {
    validate_filesystem_id(id)?;
    let dir = snapshots_dir()?;
    let path = dir.join(format!("{}.json", id));
    let data =
        std::fs::read_to_string(&path).map_err(|e| format!("Failed to read snapshot: {}", e))?;
    serde_json::from_str(&data).map_err(|e| format!("Failed to parse snapshot: {}", e))
}

// ============================================================================
// Canary Sync: Sample-based dry-run analysis
// ============================================================================

/// Configuration for canary (sample) sync
#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanaryConfig {
    /// Percentage of files to sample (5-50, default 10)
    pub percent: u8,
    /// Selection strategy: "random", "newest", "largest"
    pub selection: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanarySampleResult {
    pub relative_path: String,
    pub action: String, // "upload", "download", "delete"
    pub success: bool,
    pub error: Option<String>,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanarySummary {
    pub would_upload: usize,
    pub would_download: usize,
    pub would_delete: usize,
    pub conflicts: usize,
    pub errors: usize,
    pub estimated_transfer_size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanaryResult {
    pub sampled_files: usize,
    pub total_files: usize,
    pub results: Vec<CanarySampleResult>,
    pub summary: CanarySummary,
}

/// Select a sample of files based on the given strategy.
/// Returns the selected files as (relative_path, FileInfo) tuples.
pub fn select_canary_sample(
    files: &HashMap<String, FileInfo>,
    sample_size: usize,
    selection: &str,
) -> Vec<(String, FileInfo)> {
    let mut file_list: Vec<(String, FileInfo)> = files
        .iter()
        .filter(|(_, info)| !info.is_dir)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    if file_list.is_empty() {
        return Vec::new();
    }

    match selection {
        "newest" => {
            file_list.sort_by(|a, b| {
                let a_mod = a.1.modified.unwrap_or(chrono::DateTime::<Utc>::MIN_UTC);
                let b_mod = b.1.modified.unwrap_or(chrono::DateTime::<Utc>::MIN_UTC);
                b_mod.cmp(&a_mod)
            });
        }
        "largest" => {
            file_list.sort_by_key(|b| std::cmp::Reverse(b.1.size));
        }
        _ => {
            // "random" or default: shuffle using Fisher-Yates via rand
            use rand::seq::SliceRandom;
            let mut rng = rand::thread_rng();
            file_list.shuffle(&mut rng);
        }
    }

    file_list.truncate(sample_size);
    file_list
}

// ============================================================================
// Signed Audit Log: HMAC-SHA256 journal signing and verification
// ============================================================================

/// Sign a sync journal with HMAC-SHA256
pub fn sign_journal(journal: &SyncJournal, key: &[u8]) -> Result<String, String> {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;

    let canonical = serde_json::to_string(journal)
        .map_err(|e| format!("Failed to serialize journal: {}", e))?;
    let mut mac =
        Hmac::<Sha256>::new_from_slice(key).map_err(|e| format!("HMAC key error: {}", e))?;
    mac.update(canonical.as_bytes());
    Ok(hex::encode(mac.finalize().into_bytes()))
}

/// Generate the .sig filename for a journal path pair
pub fn journal_sig_filename(local_path: &str, remote_path: &str) -> String {
    let combined = format!("{}|{}", local_path, remote_path);
    format!("journal_{}.sig", stable_path_hash(&combined))
}

static SIGNING_KEY_LOCK: std::sync::LazyLock<Mutex<()>> =
    std::sync::LazyLock::new(|| Mutex::new(()));

/// Hex length of the 32-byte journal signing secret.
const SIGNING_SECRET_HEX_LEN: usize = 64;

/// The journal signing secret in `key_file`, created on first use.
///
/// First-use callers can race: two sync jobs, or a job and the transfer-DAG
/// observer, each finding no file and signing with a secret of their own, so
/// one journal later verifies as tampered. In this process the lock makes one
/// of them create the file; across processes `create_new` does, and a caller
/// that lost reads the winner's secret only once it is complete. The file is
/// owner-only from the moment it exists (mode at open, not set afterwards).
fn load_or_create_signing_secret(key_file: &Path) -> Result<String, String> {
    let _guard = SIGNING_KEY_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match std::fs::metadata(key_file) {
        Ok(_) => return read_complete_signing_secret(key_file),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!("Failed to read signing key: {e}"));
        }
        Err(_) => {}
    }

    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let hex_key = hex::encode(bytes);

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(key_file) {
        Ok(mut file) => {
            let written = file
                .write_all(hex_key.as_bytes())
                .and_then(|()| file.sync_all());
            if let Err(e) = written {
                // A partial secret would make every later signature invalid.
                drop(file);
                let _ = std::fs::remove_file(key_file);
                return Err(format!("Failed to write signing key: {e}"));
            }
            // The file's bytes are durable, but its directory entry is not
            // until the parent is synced: after a crash the key could vanish,
            // a new one be created, and every saved journal fail verification.
            #[cfg(unix)]
            if let Some(parent) = key_file.parent() {
                if let Ok(dir) = std::fs::File::open(parent) {
                    let _ = dir.sync_all();
                }
            }
            Ok(hex_key)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            read_complete_signing_secret(key_file)
        }
        Err(e) => Err(format!("Failed to write signing key: {e}")),
    }
}

/// Read a signing secret another process may still be writing: wait (at most
/// about a second) until it holds the whole hex secret.
fn read_complete_signing_secret(key_file: &Path) -> Result<String, String> {
    for _ in 0..100 {
        let secret = std::fs::read_to_string(key_file)
            .map_err(|e| format!("Failed to read signing key: {e}"))?;
        if secret.trim().len() >= SIGNING_SECRET_HEX_LEN {
            return Ok(secret);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Err("Invalid signing key: the file is incomplete".to_string())
}

/// The per-pair journal signing key, hex-encoded: HMAC-SHA256 of the pair
/// under a random secret kept in the journal directory (created on first use,
/// owner-only on Unix). The secret never leaves the process (A5-06).
pub fn journal_signing_key(local_path: &str, remote_path: &str) -> Result<String, String> {
    journal_signing_key_in(&sync_journal_dir()?, local_path, remote_path)
}

pub(crate) fn journal_signing_key_in(
    dir: &Path,
    local_path: &str,
    remote_path: &str,
) -> Result<String, String> {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;

    let secret = load_or_create_signing_secret(&dir.join("signing.key"))?;

    let data = format!("{}|{}|aeroftp-journal-signing", local_path, remote_path);
    let key_bytes =
        hex::decode(secret.trim()).map_err(|e| format!("Invalid signing key: {}", e))?;
    let mut mac =
        Hmac::<Sha256>::new_from_slice(&key_bytes).map_err(|e| format!("HMAC key error: {}", e))?;
    mac.update(data.as_bytes());
    Ok(hex::encode(mac.finalize().into_bytes()))
}

/// Whether the stored signature of a path pair's journal matches the journal
/// on disk under `signing_key` (hex). Missing signature file is an error, so
/// callers can tell "never signed" from "does not match".
pub fn verify_journal_signature(
    local_path: &str,
    remote_path: &str,
    signing_key: &str,
) -> Result<bool, String> {
    verify_journal_signature_in(&sync_journal_dir()?, local_path, remote_path, signing_key)
}

pub(crate) fn verify_journal_signature_in(
    dir: &Path,
    local_path: &str,
    remote_path: &str,
    signing_key: &str,
) -> Result<bool, String> {
    let journal = load_sync_journal_in(dir, local_path, remote_path)?
        .ok_or_else(|| "No sync journal found for this path pair".to_string())?;
    let stored_sig =
        std::fs::read_to_string(dir.join(journal_sig_filename(local_path, remote_path)))
            .map_err(|e| format!("Failed to read signature file: {}", e))?;
    let key_bytes =
        hex::decode(signing_key).map_err(|e| format!("Invalid hex signing key: {}", e))?;
    if key_bytes.len() < 32 {
        return Err("Signing key must be at least 32 bytes (64 hex chars)".to_string());
    }
    let computed = sign_journal(&journal, &key_bytes)?;
    // Constant-time comparison to prevent timing attacks
    let (a, b) = (computed.as_bytes(), stored_sig.trim().as_bytes());
    Ok(a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0)
}

#[cfg(test)]
mod narrow_tests {
    use super::*;

    fn row(path: &str, is_dir: bool) -> ComparedPath {
        ComparedPath {
            local_path: path.into(),
            remote_path: path.into(),
            is_dir,
        }
    }

    fn file(path: &str) -> FileInfo {
        FileInfo {
            name: path.rsplit('/').next().unwrap().into(),
            path: path.into(),
            size: 1,
            modified: None,
            is_dir: false,
            checksum: None,
            checksum_alg: None,
        }
    }

    /// Requested 116: filtering a finished compare must give what a scan with
    /// the wider list gives, or the plan would differ from the rescan's.
    #[test]
    fn narrowing_leaves_out_what_a_compare_leaves_out() {
        let paths = [
            "keep.txt",
            ".stfolder/marker",
            "sub/.stfolder/marker",
            "sub/keep.txt",
            "backup/old.txt",
            "a.LOG",
        ];
        let options = CompareOptions {
            exclude_patterns: vec![".stfolder".into(), "*.log".into()],
            backup_dir: Some("backup".into()),
            ..CompareOptions::default()
        };
        let local: HashMap<String, FileInfo> =
            paths.iter().map(|p| (p.to_string(), file(p))).collect();
        let report = classify_with_summary(local, HashMap::new(), &options, None);
        let compared: std::collections::HashSet<String> = report
            .differences
            .iter()
            .map(|d| d.relative_path.clone())
            .collect();
        let rows: Vec<ComparedPath> = paths.iter().map(|p| row(p, false)).collect();
        let left_out = options.paths_left_out(&rows).unwrap();
        for (path, out) in paths.iter().zip(left_out) {
            assert_eq!(out, !compared.contains(*path), "{path}");
        }
        assert_eq!(compared.len(), 2);
    }

    /// Requested 275: the report names what the scans left out, but not what
    /// the user's own settings leave out, whichever type a link stands for.
    #[test]
    fn a_report_names_what_was_left_out_except_what_the_settings_exclude() {
        let options = CompareOptions {
            exclude_patterns: vec!["cache".into(), "*.log".into()],
            backup_dir: Some("backup".into()),
            ..CompareOptions::default()
        };
        let left_out = [
            ("photos", None),
            ("cache", None),
            ("debug.log", None),
            ("backup", Some(true)),
            ("album/link", Some(false)),
        ]
        .map(|(path, is_dir)| (path.to_string(), is_dir));
        let report = classify_with_summary(HashMap::new(), HashMap::new(), &options, None)
            .with_left_out(left_out, &options);
        assert_eq!(report.left_out, ["album/link", "photos"]);
        assert!(report.differences.is_empty(), "never a difference");
        let sent = serde_json::to_value(&report).unwrap();
        assert_eq!(sent["left_out"][0], "album/link");
        let clean = classify_with_summary(HashMap::new(), HashMap::new(), &options, None);
        assert!(serde_json::to_value(&clean)
            .unwrap()
            .get("left_out")
            .is_none());
    }

    #[test]
    fn narrowing_reads_both_spellings_and_refuses_a_bad_pattern() {
        let options = CompareOptions {
            exclude_patterns: vec!["secret".into()],
            ..CompareOptions::default()
        };
        let rows = [ComparedPath {
            local_path: "open".into(),
            remote_path: "secret".into(),
            is_dir: false,
        }];
        assert_eq!(options.paths_left_out(&rows).unwrap(), vec![true]);
        let bad = CompareOptions {
            exclude_patterns: vec!["[".into()],
            ..CompareOptions::default()
        };
        assert!(bad.paths_left_out(&rows).is_err());
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn journal_transferred_phase_round_trips() {
        use super::JournalEntryStatus;
        let phase: JournalEntryStatus = serde_json::from_str("\"transferred\"").unwrap();
        assert_eq!(phase, JournalEntryStatus::Transferred);
        assert_eq!(serde_json::to_string(&phase).unwrap(), "\"transferred\"");
    }

    /// A `multi_path.json` that exists but does not parse is an error on the
    /// write path: the mutator reports it and the file bytes stay untouched,
    /// never overwritten by an empty config.
    #[test]
    fn an_unparseable_multi_path_file_is_never_overwritten() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("multi_path.json");
        let bytes = b"{ not json".as_slice();
        std::fs::write(&path, bytes).unwrap();
        let err = with_multi_path_config_mut_at(&path, |_| Ok(())).unwrap_err();
        assert!(err.contains("parse"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    /// An absent `multi_path.json` still takes the default-plus-save path.
    #[test]
    fn an_absent_multi_path_file_still_saves() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("multi_path.json");
        with_multi_path_config_mut_at(&path, |config| {
            config.parallel_pairs = true;
            Ok(())
        })
        .unwrap();
        let saved: MultiPathConfig =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(saved.parallel_pairs);
    }

    /// A parse error names the kind and position, never the value: a
    /// credential in a mistyped field must not reach the log or the webview.
    #[test]
    fn a_parse_error_does_not_quote_the_multi_path_values() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("multi_path.json");
        std::fs::write(
            &path,
            r#"{"pairs": [], "parallel_pairs": "SENTINEL-SECRET"}"#,
        )
        .unwrap();
        let err = load_multi_path_config_strict_at(&path).unwrap_err();
        assert!(err.contains("parse"), "{err}");
        assert!(!err.contains("SENTINEL-SECRET"), "{err}");
    }

    /// The full-file save behind the editor's Save refuses to replace a
    /// file it cannot parse: the editor shows an empty list for it, and
    /// saving that list would erase the stored pairs. A missing file is
    /// still created.
    #[test]
    fn a_full_save_refuses_to_overwrite_an_unparseable_multi_path_file() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("multi_path.json");
        let bytes = b"{ not json".as_slice();
        std::fs::write(&path, bytes).unwrap();
        let err =
            save_multi_path_config_unlocked_at(&MultiPathConfig::default(), &path).unwrap_err();
        assert!(err.contains("parse"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);

        let absent = data.path().join("absent").join("multi_path.json");
        save_multi_path_config_unlocked_at(&MultiPathConfig::default(), &absent).unwrap();
        assert!(load_multi_path_config_strict_at(&absent).is_ok());
    }

    /// Same guard on a file that exists but cannot be read (write-only, so
    /// a save that skipped the check would still succeed and replace it).
    #[cfg(unix)]
    #[test]
    fn a_full_save_refuses_to_overwrite_an_unreadable_multi_path_file() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: libc::geteuid() has no arguments or preconditions; as root chmod cannot block the read, so the test skips itself here.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("running as root: chmod cannot block the read, skipping");
            return;
        }
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("multi_path.json");
        // A file that parses: only the read can make the save refuse it.
        let bytes = serde_json::to_vec(&MultiPathConfig {
            pairs: Vec::new(),
            parallel_pairs: true,
        })
        .unwrap();
        let bytes = bytes.as_slice();
        assert!(serde_json::from_slice::<MultiPathConfig>(bytes).is_ok());
        std::fs::write(&path, bytes).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o200)).unwrap();
        let result = save_multi_path_config_unlocked_at(&MultiPathConfig::default(), &path);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = result.unwrap_err();
        assert!(
            err.contains("Failed to read"),
            "not refused for the read: {err}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    /// A metadata error on the multi-path config (unreadable parent
    /// directory) is an error, not a missing file: the closure never runs.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_multi_path_dir_is_an_error_not_a_default() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: libc::geteuid() has no arguments or preconditions; as root chmod cannot block the read, so the test skips itself here.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("running as root: chmod cannot block the read, skipping");
            return;
        }
        let data = tempfile::tempdir().unwrap();
        let dir = data.path().join("cfg");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("multi_path.json");
        // A file that parses: only the read can make the save refuse it.
        let bytes = serde_json::to_vec(&MultiPathConfig {
            pairs: Vec::new(),
            parallel_pairs: true,
        })
        .unwrap();
        let bytes = bytes.as_slice();
        assert!(serde_json::from_slice::<MultiPathConfig>(bytes).is_ok());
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
        let err = with_multi_path_config_mut_at(&path, |_| {
            ran = true;
            Ok(())
        })
        .unwrap_err();
        assert!(!ran, "closure must not run on an unreadable config: {err}");
        assert!(
            err.contains("Failed to read"),
            "not refused for the read: {err}"
        );
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    /// #1506 row 164: an OS error is classified by its code, in any language.
    /// The text before "(os error N)" is the operating system's, translated
    /// (Windows always, glibc once GTK has set the locale), and the English
    /// needles missed it: a full disk was Unknown and retryable, so it never
    /// stopped the batch; a reset connection was not a closed session, so no
    /// reconnect; a refusal on a path named "not found" read as an absence.
    /// The codes below are the platform's own, as std maps them.
    #[test]
    fn an_os_error_is_classified_by_its_code_in_any_language() {
        use crate::providers::types::{
            is_session_closed_error_message, message_names_a_missing_path,
        };
        use SyncErrorKind as K;
        #[cfg(windows)]
        let cases: Vec<(String, SyncErrorKind, bool)> = vec![
            (
                "Spazio su disco insufficiente. (os error 112)".into(),
                K::DiskError,
                false,
            ),
            (
                "Es ist nicht genügend Speicherplatz auf dem Datenträger verfügbar. (os error 112)"
                    .into(),
                K::DiskError,
                false,
            ),
            (
                "Upload failed: /not found/a.txt: Accesso negato. (os error 5)".into(),
                K::PermissionDenied,
                false,
            ),
            (
                "Impossibile trovare il percorso specificato. (os error 3)".into(),
                K::PathNotFound,
                false,
            ),
            (
                "Connessione in corso interrotta forzatamente dall'host remoto. (os error 10054)"
                    .into(),
                K::Network,
                true,
            ),
            (
                "Tiempo de espera de la operación agotado (os error 10060)".into(),
                K::Timeout,
                true,
            ),
        ];
        #[cfg(unix)]
        let cases: Vec<(String, SyncErrorKind, bool)> = vec![
            (
                format!("Spazio esaurito sul device (os error {})", libc::ENOSPC),
                K::DiskError,
                false,
            ),
            (
                format!(
                    "Auf dem Gerät ist kein Speicherplatz mehr verfügbar (os error {})",
                    libc::ENOSPC
                ),
                K::DiskError,
                false,
            ),
            (
                format!(
                    "Upload failed: /not found/a.txt: Permesso negato (os error {})",
                    libc::EACCES
                ),
                K::PermissionDenied,
                false,
            ),
            (
                format!(
                    "Datei oder Verzeichnis nicht gefunden (os error {})",
                    libc::ENOENT
                ),
                K::PathNotFound,
                false,
            ),
            (
                format!(
                    "Connessione azzerata dal corrispondente (os error {})",
                    libc::ECONNRESET
                ),
                K::Network,
                true,
            ),
            (
                format!("Pipe interrotta (os error {})", libc::EPIPE),
                K::Network,
                true,
            ),
            (
                format!("Connessione scaduta (os error {})", libc::ETIMEDOUT),
                K::Timeout,
                true,
            ),
            (
                format!("Quota del disco superata (os error {})", libc::EDQUOT),
                K::QuotaExceeded,
                false,
            ),
        ];
        for (message, kind, retryable) in &cases {
            let info = classify_sync_error(message, None);
            assert_eq!(
                (info.kind, info.retryable),
                (kind.clone(), *retryable),
                "{message}"
            );
            assert_eq!(
                message_names_a_missing_path(message),
                *kind == K::PathNotFound,
                "missing path: {message}"
            );
            if *kind == K::Network {
                assert!(
                    is_session_closed_error_message(message),
                    "session closed: {message}"
                );
            }
        }
        // A code inside a file name is not the error's code (Greptile, #1517):
        // the reset stays a lost connection, not a full disk.
        #[cfg(unix)]
        {
            let reset_on_a_named_file = format!(
                "Connection reset by peer (os error {}) (while downloading /reports/(os error {}).txt)",
                libc::ECONNRESET,
                libc::ENOSPC
            );
            let info =
                classify_sync_error(&reset_on_a_named_file, Some("/reports/(os error 28).txt"));
            assert_eq!(
                (info.kind, info.retryable),
                (K::Network, true),
                "{reset_on_a_named_file}"
            );
            let no_path_given = format!(
                "Connection reset by peer (os error {}) (while downloading /reports/x (os error {}) y.txt)",
                libc::ECONNRESET,
                libc::ENOSPC
            );
            let info = classify_sync_error(&no_path_given, None);
            assert_eq!(
                (info.kind, info.retryable),
                (K::Network, true),
                "{no_path_given}"
            );
        }
        assert_eq!(
            crate::providers::types::os_error_kind("/x/(os error 28).txt failed"),
            None
        );
        // CodeRabbit (#1520): a code-shaped name BEFORE the cause, no path
        // given: two different codes, none trusted, the text decides.
        #[cfg(unix)]
        {
            let name_first = format!(
                "report (os error {}) final.txt: Connection reset by peer (os error {})",
                libc::ENOSPC,
                libc::ECONNRESET
            );
            assert_eq!(crate::providers::types::os_error_kind(&name_first), None);
            let info = classify_sync_error(&name_first, None);
            assert_eq!(
                (info.kind, info.retryable),
                (K::Network, true),
                "{name_first}"
            );
            // The same code twice is still that code.
            let twice = format!(
                "Permesso negato (os error {0}) (os error {0})",
                libc::EACCES
            );
            assert_eq!(
                crate::providers::types::os_error_kind(&twice),
                Some(std::io::ErrorKind::PermissionDenied)
            );
        }
        // No code, a code that is not a number: the text decides, as before.
        assert_eq!(crate::providers::types::os_error_kind("Disk full"), None);
        assert_eq!(
            crate::providers::types::os_error_kind("x (os error abc)"),
            None
        );
    }

    /// Requested 125 at the classifier: the same file and the same remote date
    /// are identical only with a record of our own upload.
    #[test]
    fn a_compare_after_our_upload_converges_where_the_date_cannot_be_kept() {
        let at = |seconds| DateTime::<Utc>::from_timestamp(seconds, 0);
        let local = mk_file_info("a", 7, at(1_600_000_000));
        let remote = mk_file_info("a", 7, at(1_700_000_000));
        let classify = |uploaded_at| {
            let mut index = SyncIndex::new("/l".into(), "/r".into());
            index.files.insert(
                "a".into(),
                SyncIndexEntry {
                    size: 7,
                    modified: local.modified,
                    is_dir: false,
                    uploaded_at,
                },
            );
            classify_with_summary(
                HashMap::from([("a".into(), local.clone())]),
                HashMap::from([("a".into(), remote.clone())]),
                &CompareOptions::default(),
                Some(&index),
            )
        };
        assert!(classify(at(1_700_000_100)).differences.is_empty());
        assert_eq!(
            classify(None).differences[0].status,
            SyncStatus::RemoteNewer
        );
        // The remote file changed after our upload.
        assert_eq!(
            classify(at(1_699_999_000)).differences[0].status,
            SyncStatus::RemoteNewer
        );
    }

    #[test]
    fn a_date_stamped_by_our_upload_is_not_a_remote_edit() {
        let at = |text: &str| Some(text.parse::<DateTime<Utc>>().unwrap());
        let baseline = at("2021-03-04T05:06:07Z");
        let uploaded_at = at("2026-10-31T10:00:00Z");
        let stamped = |remote| stamped_by_our_upload(at(remote), baseline, uploaded_at);
        // Dated by the upload.
        assert!(stamped("2026-10-31T09:59:58Z"));
        // Edited just after the upload.
        assert!(!stamped("2026-10-31T10:00:30Z"));
        // Edited later.
        assert!(!stamped("2026-10-31T10:05:00Z"));
        // Replaced by a copy that kept an older date.
        assert!(!stamped("2020-01-01T00:00:00Z"));
        assert!(!stamped_by_our_upload(
            at("2026-10-31T09:59:58Z"),
            None,
            uploaded_at
        ));
        // No record of an upload of this file: it may be someone's edit.
        assert!(!stamped_by_our_upload(
            at("2026-10-31T09:59:58Z"),
            baseline,
            None
        ));
        assert!(!stamped_by_our_upload(
            at("2026-10-31T09:59:58Z"),
            Some(UNSETTLED_BASELINE),
            uploaded_at
        ));
    }

    use super::*;

    /// Nothing signed a sync journal after the legacy SyncPanel went (its
    /// Sign button called `sign_sync_journal`), so the History dialog's
    /// Verify could only say "no signature". A save signs now; Verify agrees
    /// with what was saved, an edit to the journal on disk is a mismatch, and
    /// the next save signs the new content rather than leaving a stale
    /// signature that reads as tampering.
    #[test]
    fn a_saved_journal_is_signed_and_an_edit_breaks_the_signature() {
        let dir = tempfile::tempdir().unwrap();
        let (local, remote) = ("/home/u/docs", "/backup/docs");
        let mut journal = SyncJournal::new(
            local.to_string(),
            remote.to_string(),
            CompareDirection::Bidirectional,
            RetryPolicy::default(),
            VerifyPolicy::default(),
        );
        save_sync_journal_in(dir.path(), &journal).unwrap();
        let key = journal_signing_key_in(dir.path(), local, remote).unwrap();
        assert!(verify_journal_signature_in(dir.path(), local, remote, &key).unwrap());

        let path = dir.path().join(journal_filename(local, remote));
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("\"completed\":false"), "{saved}");
        let tampered = saved.replace("\"completed\":false", "\"completed\":true");
        std::fs::write(&path, tampered).unwrap();
        assert!(!verify_journal_signature_in(dir.path(), local, remote, &key).unwrap());

        journal.completed = true;
        save_sync_journal_in(dir.path(), &journal).unwrap();
        assert!(verify_journal_signature_in(dir.path(), local, remote, &key).unwrap());
    }

    /// `FtpManager::safe_ftp_error` replaces a refused reply's text with
    /// `FTP status 553: command rejected`. That envelope is the 553 it stands
    /// for: permanent, not retried, directly and wrapped as a provider error.
    #[test]
    fn the_sanitized_ftp_status_envelope_is_classified_as_its_status() {
        let envelope = "FTP status 553: command rejected";
        let wrapped =
            crate::providers::ProviderError::ServerError(envelope.to_string()).to_string();
        for raw in [
            envelope.to_string(),
            wrapped,
            format!("Failed to create folder: {envelope}"),
        ] {
            let info = classify_sync_error(&raw, None);
            assert!(!info.retryable, "{raw}: {info:?}");
        }
        // A 5xx HTTP status in the same shape is not an FTP 553.
        assert!(classify_sync_error("HTTP status 503", None).retryable);
    }

    /// D9: the envelope of any refused FTP code quoted inside a retryable
    /// 425 is not that code's class in text with no typed origin (the
    /// fallback status parser included), while the same codes typed keep it.
    #[test]
    fn a_quoted_envelope_of_any_code_does_not_decide_untrusted_text() {
        for code in [553u16, 552, 550, 530] {
            let quoted =
                format!("425 data channel unavailable; FTP status {code}: command rejected");
            let message = ipc_error_message("test_command", &quoted);
            let read = classify_ipc_error(&message, None);
            assert!(read.retryable, "{code}: {message}");
            assert_ne!(read.kind, SyncErrorKind::QuotaExceeded, "{code}: {message}");
            let typed = ipc_error_render("test_command", &IpcError::FtpStatus(code));
            assert_eq!(
                classify_ipc_error(&typed, None).kind,
                classify_sync_error(&format!("FTP status {code}: command rejected"), None).kind,
                "{code}: {typed}"
            );
        }
    }

    /// The legacy FTP manager types a refused reply's code
    /// (`FtpManagerError::Refused`): the boundary reads the status from that,
    /// never from the envelope's words, which a server can write into any
    /// other error.
    #[test]
    fn an_ftp_status_comes_from_the_managers_typed_refusal_only() {
        let refused: anyhow::Error = crate::ftp::FtpManagerError::Refused { code: 553 }.into();
        assert!(matches!(
            IpcError::from_ftp(&refused),
            IpcError::FtpStatus(553)
        ));
        assert_eq!(
            refused.to_string(),
            "Operation failed: FTP status 553: command rejected",
            "the text other readers see is the envelope as before"
        );
        let quoted: anyhow::Error = crate::ftp::FtpManagerError::OperationFailed(
            "425 no data connection: FTP status 553: command rejected".into(),
        )
        .into();
        let error = IpcError::from_ftp(&quoted);
        assert!(matches!(error, IpcError::Other(_)), "{error:?}");
        let message = ipc_error_render("download_file", &error);
        assert!(!message.contains("(FTP"), "{message}");
        assert!(classify_ipc_error(&message, None).retryable, "{message}");
        let message = ipc_error_render("download_file", &IpcError::from_ftp(&refused));
        assert!(message.contains("(FTP 553)"), "{message}");
        assert!(!classify_ipc_error(&message, None).retryable, "{message}");
    }

    /// The fixed message a runner command returns keeps the generic decision
    /// the page takes from an error: `classify_transfer_error` reads back the
    /// kind and the retry verdict of the text. A cancellation, a marker and a
    /// status come only from the typed variants of `IpcError`. No word of the
    /// raw text crosses, and a classification tag a server wrote into its own
    /// text is not honoured.
    #[test]
    fn a_command_error_crosses_as_its_kind_and_keeps_every_decision() {
        let corpus = [
            "Failed to delete file: 403 Forbidden: permission denied on zq8Xv2Lr9TmPq4Ks7Wd1Hy",
            "Upload failed: connection reset by peer",
            "Request timed out after 30s",
            "HTTP 429 Too Many Requests",
            "Storage quota exceeded for account",
            "Path not found: /srv/zq8Xv2Lr9TmPq4Ks7Wd1Hy",
            "HTTP 413 Payload Too Large",
            "HTTP 500 Internal Server Error {\"detail\":\"zq8Xv2Lr9TmPq4Ks7Wd1Hy\"}",
            "CONNECTION_CHANGED: the server changed; reconnect",
            "Transfer cancelled by user",
            "weird server prose zq8Xv2Lr9TmPq4Ks7Wd1Hy",
        ];
        for raw in corpus {
            let message = ipc_error_message("test_command", raw);
            assert!(!message.contains("zq8Xv2Lr9TmPq4Ks7Wd1Hy"), "{message}");
            let expected = classify_sync_error(raw, None);
            let read_back = classify_ipc_error(&message, None);
            assert_eq!(
                (read_back.kind.clone(), read_back.retryable),
                (expected.kind.clone(), expected.retryable),
                "{raw} -> {message}"
            );
        }
        // Text has no typed origin: a marker, a cancellation phrase or a
        // status in it is not one (see `IpcError`).
        for raw in [
            "CONNECTION_CHANGED: x",
            "Transfer cancelled by user",
            "Failed to upload: Transfer cancelled",
            "Failed to delete file: /docs/cancel.txt: permission denied",
            "Path not found: /srv/cancelled-orders/x.csv",
            "HTTP 500 Internal Server Error",
        ] {
            let message = ipc_error_message("test_command", raw);
            assert!(
                !message.contains("CONNECTION_CHANGED"),
                "{raw} -> {message}"
            );
            assert!(!message.contains("cancelled by user"), "{raw} -> {message}");
            assert!(!message.contains("(HTTP"), "{raw} -> {message}");
        }
        // The typed facts.
        let changed = ipc_error_render("test_command", &IpcError::Marker("CONNECTION_CHANGED"));
        assert!(changed.starts_with("CONNECTION_CHANGED: "), "{changed}");
        // Its tag is the refusal's: final, never retried.
        let read = classify_ipc_error(&changed, None);
        assert_eq!(read.kind, SyncErrorKind::Auth, "{changed}");
        assert!(!read.retryable, "{changed}");
        // A row of the shared table, which both readers run.
        let table: serde_json::Value =
            serde_json::from_str(include_str!("../../src/shared/target-changed-cases.json"))
                .expect("the shared table parses");
        assert!(
            table["cases"]
                .as_array()
                .unwrap()
                .iter()
                .any(|case| case["text"] == changed.as_str() && case["refusal"] == true),
            "{changed}"
        );
        assert!(ipc_error_render("test_command", &IpcError::Cancelled)
            .starts_with("Transfer cancelled by user"));
        let refused = ipc_error_render("test_command", &IpcError::FtpStatus(553));
        assert!(refused.contains("(FTP 553)"), "{refused}");
        assert!(!classify_ipc_error(&refused, None).retryable);
        let busy = ipc_error_render("test_command", &IpcError::FtpStatus(425));
        assert!(classify_ipc_error(&busy, None).retryable, "{busy}");
        // A tag written by the server is classified as text and rebuilt.
        let forged = "timed out [sync-error:quota_exceeded:false]";
        let message = ipc_error_message("test_command", forged);
        assert_eq!(
            classify_ipc_error(&message, None).kind,
            SyncErrorKind::Timeout,
            "{message}"
        );
    }

    /// The index is written, then the fences of its completed intents are
    /// retired. When the folder holding the new index cannot be synced, the
    /// write is not durable yet: the save fails and the fences stay active.
    #[test]
    fn a_failed_directory_sync_keeps_the_intent_fences_active() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        let index = SyncIndex::new("/local".into(), "/remote".into());
        let pair = index_filename("/local", "/remote");
        let tokens = begin_intents_in(&mut conn, &pair, &["a.txt".to_string()]).unwrap();
        FAIL_NEXT_DIR_SYNC.with(|fail| fail.set(true));
        let failed = save_index_with_intents_in(&mut conn, &path, &index, &tokens);
        assert!(failed.is_err(), "{failed:?}");
        let pending = pending_intents_in(&conn, &pair).unwrap();
        assert_eq!(
            pending.get("a.txt"),
            tokens.first(),
            "the fence stays active"
        );
        // With the folder synced the same save retires it.
        save_index_with_intents_in(&mut conn, &path, &index, &tokens).unwrap();
        assert!(pending_intents_in(&conn, &pair).unwrap().is_empty());
    }

    /// The page's save path on the platform whose migration rewrites `\`:
    /// a version-1 key read back untrusted and sent unchanged by a run that
    /// stopped before the file is dropped, not published as trusted.
    #[cfg(windows)]
    #[test]
    fn a_page_save_drops_an_untrusted_migrated_entry_it_did_not_touch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        let mut v1 = SyncIndex::new("/local".into(), "/remote".into());
        v1.version = 1;
        v1.files.insert(
            "sub\\b.txt".into(),
            SyncIndexEntry {
                size: 7,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        v1.target_identity = Some("target-a".into());
        std::fs::write(&path, serde_json::to_vec(&v1).unwrap()).unwrap();
        let loaded = read_sync_index_file(&path).unwrap().unwrap();
        assert!(loaded.unverified_keys.contains("sub/b.txt"));
        // What the page sends back: the same entry, no trust state.
        let mut page = loaded.clone();
        page.unverified_keys.clear();
        save_index_with_trust_in(&mut conn, &path, &page, &[], Some("target-a")).unwrap();
        let reloaded = read_sync_index_file(&path).unwrap().unwrap();
        assert!(!reloaded.files.contains_key("sub/b.txt"));
    }

    /// A run that stopped before a migrated file still publishes the entry it
    /// loaded for it. Published as is, that untrusted entry would become a
    /// version-2 baseline and the next Compare would read a file on one side
    /// only as previously synced, the shape of a deletion. It is dropped
    /// instead; an entry the run re-established stays.
    #[test]
    fn a_partial_run_does_not_republish_an_untrusted_baseline_as_trusted() {
        let entry = |size| SyncIndexEntry {
            size,
            modified: None,
            is_dir: false,
            uploaded_at: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        // On disk: the index the last load read, b and c and v under keys the
        // migration rewrote (their untrusted marks live only in memory).
        let mut stored = SyncIndex::new("/local".into(), "/remote".into());
        for key in ["sub/b.txt", "sub/c.txt", "sub/v.txt"] {
            stored.files.insert(key.into(), entry(7));
        }
        std::fs::write(&path, serde_json::to_vec(&stored).unwrap()).unwrap();

        // As a native publisher hands it to the real save path: b untouched
        // and still untrusted, c re-established with new metadata, v verified
        // by AeroCloud (`verify_migrated_baseline`: same metadata, trusted).
        let mut published = stored.clone();
        published
            .unverified_keys
            .extend(["sub/b.txt".to_string(), "sub/c.txt".to_string()]);
        published.files.insert("sub/c.txt".into(), entry(9));
        published.files.insert("new.txt".into(), entry(1));
        save_index_with_intents_in(&mut conn, &path, &published, &[]).unwrap();
        let reloaded = read_sync_index_file(&path).unwrap().unwrap();
        assert!(
            !reloaded.files.contains_key("sub/b.txt"),
            "the untouched untrusted entry is dropped"
        );
        assert_eq!(
            reloaded.files["sub/c.txt"].size, 9,
            "a re-established entry stays"
        );
        assert!(
            reloaded.files.contains_key("sub/v.txt"),
            "an explicitly verified entry stays"
        );
        assert!(reloaded.files.contains_key("new.txt"));

        // Compare after the reload: b is new, never a deletion; v, deleted on
        // one side since, is still a sync history, so its deletion is not
        // copied back.
        let file = mk_file_info("x", 7, None);
        let report = classify_with_summary(
            HashMap::from([
                ("sub/b.txt".to_string(), file.clone()),
                ("sub/v.txt".to_string(), file),
            ]),
            HashMap::new(),
            &CompareOptions::default(),
            Some(&reloaded),
        );
        let row = |key: &str| {
            report
                .differences
                .iter()
                .find(|d| d.relative_path == key)
                .unwrap()
        };
        assert_eq!(row("sub/b.txt").status, SyncStatus::LocalOnly);
        assert!(
            !row("sub/b.txt").previously_synced,
            "no deletion is proposed for b"
        );
        assert!(
            row("sub/v.txt").previously_synced,
            "v keeps its verified history"
        );

        // A page sends no trust state: through its save path the stored
        // index's own marks decide. Here the stored index read back has none
        // (a key with `/` is not rewritten on this platform), so nothing is
        // dropped; on Windows the rewritten `\\` keys would be. The stored
        // index records the page's target, so its target trusts it too.
        let mut bound = reloaded.clone();
        bound.target_identity = Some("target-a".into());
        std::fs::write(&path, serde_json::to_vec(&bound).unwrap()).unwrap();
        let page = reloaded.clone();
        save_index_with_trust_in(&mut conn, &path, &page, &[], Some("target-a")).unwrap();
        let again = read_sync_index_file(&path).unwrap().unwrap();
        assert_eq!(again.files.len(), reloaded.files.len());
    }

    /// What a bidirectional run plans for `x.txt`, present locally and absent
    /// on the target, against the index the page's load returns for `target`.
    fn plan_for_local_only_file(path: &Path, target: &str) -> SyncAction {
        let index = bind_index_to_target(read_sync_index_file(path).unwrap(), target);
        let report = classify_with_summary(
            HashMap::from([("x.txt".to_string(), mk_file_info("x.txt", 7, None))]),
            HashMap::new(),
            &CompareOptions::default(),
            index.as_ref(),
        );
        let row = report
            .differences
            .iter()
            .find(|d| d.relative_path == "x.txt")
            .expect("x.txt is a difference");
        decide_sync_action(
            &row.status,
            &CompareDirection::Bidirectional,
            row.previously_synced,
            false,
        )
    }

    /// A profile edited to another target (an empty bucket) keeps its id and
    /// its path pair. The history the old target's run saved must not turn
    /// the local file, absent from the new bucket, into a local deletion.
    #[test]
    fn a_profile_retargeted_to_an_empty_bucket_plans_no_local_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        let mut page = SyncIndex::new("/local".into(), "/remote".into());
        page.profile_id = Some("p1".into());
        page.files.insert(
            "x.txt".into(),
            SyncIndexEntry {
                size: 7,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        save_index_with_trust_in(&mut conn, &path, &page, &[], Some("target-old")).unwrap();
        let stored = read_sync_index_file(&path).unwrap().unwrap();
        assert_eq!(stored.target_identity.as_deref(), Some("target-old"));

        // Same target unchanged: a file gone from the remote is a deletion.
        assert_eq!(
            plan_for_local_only_file(&path, "target-old"),
            SyncAction::DeleteLocal
        );
        // Retargeted: no history, the file is uploaded, and the old index
        // stays on disk until a run of the new target replaces it.
        assert_eq!(
            plan_for_local_only_file(&path, "target-new"),
            SyncAction::Upload
        );
        assert!(read_sync_index_file(&path).unwrap().is_some());
        let mut next = SyncIndex::new("/local".into(), "/remote".into());
        next.profile_id = Some("p1".into());
        save_index_with_trust_in(&mut conn, &path, &next, &[], Some("target-new")).unwrap();
        let replaced = read_sync_index_file(&path).unwrap().unwrap();
        assert_eq!(replaced.target_identity.as_deref(), Some("target-new"));
        assert!(
            replaced.files.is_empty(),
            "the old target's entries are not adopted"
        );
    }

    /// A saved GitHub profile switched to another branch keeps its host,
    /// account, id and path pair. The history of the old branch's run must
    /// not turn a local file the new branch lacks into a local deletion: the
    /// branch is part of the target, whether set in the profile or resolved
    /// at connect as the repository's default (which can change remotely).
    #[test]
    fn a_profile_switched_to_another_branch_plans_no_local_deletion() {
        use crate::providers::StorageProvider;
        let config = |branch: Option<&str>| {
            let mut extra = HashMap::new();
            if let Some(branch) = branch {
                extra.insert("branch".to_string(), branch.to_string());
            }
            crate::providers::ProviderConfig {
                name: "repo".into(),
                provider_type: crate::providers::ProviderType::GitHub,
                host: "owner/repo".into(),
                port: Some(443),
                username: None,
                password: Some("token".into()),
                initial_path: Some("/".into()),
                extra,
            }
        };
        let identity = |config: &crate::providers::ProviderConfig, default_branch: &str| {
            let provider = crate::providers::github::GitHubProvider::connected_for_test(
                config,
                "alice",
                default_branch,
            );
            let account = provider
                .sync_namespace_identity()
                .or_else(|| provider.account_email());
            crate::cloud_provider_factory::gui_target_identity(
                Some(config),
                provider.provider_type(),
                account.as_deref(),
                None,
                &serde_json::Value::Null,
            )
            .unwrap()
        };
        let main = identity(&config(Some("main")), "main");
        let develop = identity(&config(Some("develop")), "main");
        assert_ne!(main, develop, "a branch set in the profile");
        assert_eq!(main, identity(&config(Some("main")), "main"));
        let default_main = identity(&config(None), "main");
        let default_develop = identity(&config(None), "develop");
        assert_ne!(
            default_main, default_develop,
            "the repository default moved"
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        let mut page = SyncIndex::new("/local".into(), "/remote".into());
        page.profile_id = Some("p1".into());
        page.files.insert(
            "x.txt".into(),
            SyncIndexEntry {
                size: 7,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        save_index_with_trust_in(&mut conn, &path, &page, &[], Some(&main)).unwrap();
        assert_eq!(
            plan_for_local_only_file(&path, &main),
            SyncAction::DeleteLocal,
            "the same branch: a file gone from it is a deletion"
        );
        for other in [&develop, &default_develop] {
            assert_eq!(plan_for_local_only_file(&path, other), SyncAction::Upload);
        }
    }

    /// D6: target A's index, and an intent of a run on target B that failed
    /// before it published. Bound to B, A's baseline is gone but B's pending
    /// key stays: an equal pair of that file is an interrupted sync, not
    /// Identical.
    #[test]
    fn another_targets_baseline_goes_but_a_pending_intent_stays() {
        let file = mk_file_info(
            "x.txt",
            7,
            Some(DateTime::<Utc>::from_timestamp(1_750_000_003, 0).unwrap()),
        );
        let mut index = SyncIndex::new("/local".into(), "/remote".into());
        index.target_identity = Some("target-a".into());
        index.files.insert(
            "x.txt".into(),
            SyncIndexEntry {
                size: 7,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        index.files.insert(
            "old.txt".into(),
            SyncIndexEntry {
                size: 1,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        fence_index(
            &mut index,
            &HashMap::from([("x.txt".to_string(), "token-b".to_string())]),
        );
        let bound = bind_index_to_target(Some(index), "target-b").expect("the fence is kept");
        assert!(bound.files.is_empty(), "no baseline of target A");
        let report = classify_with_summary(
            HashMap::from([("x.txt".to_string(), file.clone())]),
            HashMap::from([("x.txt".to_string(), file)]),
            &CompareOptions::default(),
            Some(&bound),
        );
        assert_eq!(report.differences.len(), 1, "{:?}", report.differences);
        assert_eq!(report.differences[0].status, SyncStatus::Conflict);
        assert!(report.differences[0]
            .sync_reason
            .starts_with("Interrupted sync"));
        // Without a pending intent another target's index is simply absent.
        let mut plain = SyncIndex::new("/local".into(), "/remote".into());
        plain.target_identity = Some("target-a".into());
        assert!(bind_index_to_target(Some(plain), "target-b").is_none());
    }

    /// An index written before targets were recorded cannot say which server
    /// its entries describe: its entries copy, never delete. One run of the
    /// current target converges: an entry it re-established is trusted, an
    /// entry only carried over is dropped, and the target is recorded.
    #[test]
    fn a_legacy_index_without_a_target_plans_no_deletion_and_converges_after_one_run() {
        let entry = |size| SyncIndexEntry {
            size,
            modified: None,
            is_dir: false,
            uploaded_at: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        let mut legacy = SyncIndex::new("/local".into(), "/remote".into());
        legacy.files.insert("x.txt".into(), entry(7));
        legacy.files.insert("y.txt".into(), entry(3));
        std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        assert!(read_sync_index_file(&path)
            .unwrap()
            .unwrap()
            .target_identity
            .is_none());

        assert_eq!(
            plan_for_local_only_file(&path, "target-a"),
            SyncAction::Upload
        );

        // The run uploads x (a new entry) and leaves y as it was loaded.
        let mut page = legacy.clone();
        let uploaded_at = Some(Utc::now());
        page.files.insert(
            "x.txt".into(),
            SyncIndexEntry {
                uploaded_at,
                ..entry(7)
            },
        );
        save_index_with_trust_in(&mut conn, &path, &page, &[], Some("target-a")).unwrap();
        let after = read_sync_index_file(&path).unwrap().unwrap();
        assert_eq!(after.target_identity.as_deref(), Some("target-a"));
        assert_eq!(
            after.files["x.txt"].uploaded_at, uploaded_at,
            "re-established, kept"
        );
        assert!(
            !after.files.contains_key("y.txt"),
            "carried over unproven, dropped"
        );
        // Converged: x is history of this target again.
        let bound = bind_index_to_target(Some(after), "target-a").unwrap();
        assert!(bound.unverified_keys.is_empty());
        assert_eq!(
            plan_for_local_only_file(&path, "target-a"),
            SyncAction::DeleteLocal
        );
    }

    /// D8: a legacy (target-less) entry that a completed transfer of this
    /// save re-established is kept even when its metadata came out exactly the
    /// same (a download that preserved size and time); an untouched entry is
    /// still dropped.
    #[test]
    fn a_completed_transfer_keeps_its_unchanged_legacy_entry() {
        let entry = SyncIndexEntry {
            size: 7,
            modified: None,
            is_dir: false,
            uploaded_at: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        let mut legacy = SyncIndex::new("/local".into(), "/remote".into());
        legacy.files.insert("x.txt".into(), entry.clone());
        legacy.files.insert("y.txt".into(), entry.clone());
        std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let pair = index_filename("/local", "/remote");
        let tokens = begin_intents_in(&mut conn, &pair, &["x.txt".to_string()]).unwrap();
        // The run downloaded x again; its entry is the same as before.
        save_index_with_trust_in(&mut conn, &path, &legacy, &tokens, Some("target-a")).unwrap();
        let saved = read_sync_index_file(&path).unwrap().unwrap();
        assert!(
            saved.files.contains_key("x.txt"),
            "proven by its completed intent"
        );
        assert!(
            !saved.files.contains_key("y.txt"),
            "untouched, still dropped"
        );
    }

    /// Only a page save records a target: another publisher's index (AeroCloud,
    /// whose deletions rest on its own receipts) says nothing of which server
    /// the GUI's history describes, so it is read back as untrusted.
    #[test]
    fn a_native_save_records_no_target() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        let mut index = SyncIndex::new("/local".into(), "/remote".into());
        index.target_identity = Some("target-a".into());
        save_index_with_intents_in(&mut conn, &path, &index, &[]).unwrap();
        assert!(read_sync_index_file(&path)
            .unwrap()
            .unwrap()
            .target_identity
            .is_none());
    }

    /// A version-1 index under a legacy pair key is moved as it is stored, so
    /// the version-1 migration still runs at the real load and leaves the keys
    /// it rewrote untrusted. Read through the migration and written back as a
    /// current index, the rewritten key would lose that state and a file on
    /// one side only would read as previously synced, the shape of a delete.
    #[test]
    fn a_legacy_version_1_index_keeps_its_untrusted_keys_through_adoption() {
        let dir = tempfile::tempdir().unwrap();
        let (index_dir, journal_dir) = (dir.path().join("index"), dir.path().join("journal"));
        std::fs::create_dir_all(&index_dir).unwrap();
        std::fs::create_dir_all(&journal_dir).unwrap();
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        let nested = format!("sub{}b.txt", std::path::MAIN_SEPARATOR);
        let mut legacy = SyncIndex::new("C:\\".into(), "/srv".into());
        legacy.version = 1;
        legacy.files.insert(
            nested.clone(),
            SyncIndexEntry {
                size: 7,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        std::fs::write(
            index_dir.join(index_filename("C:\\", "/srv")),
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();

        adopt_legacy_pair_in(&mut conn, &index_dir, &journal_dir, "C:/", "/srv").unwrap();
        let index_path = index_dir.join(index_filename("C:/", "/srv"));
        // On disk: still the version-1 index, with its keys as written.
        let stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&index_path).unwrap()).unwrap();
        assert_eq!(stored["version"], 1);
        assert_eq!(stored["local_path"], "C:/");
        assert!(stored["files"].get(&nested).is_some(), "{stored}");

        let loaded = load_index_with_intents_in(&mut conn, &index_path, "C:/", "/srv", || Ok(None))
            .unwrap()
            .expect("the adopted baseline");
        assert!(loaded.files.contains_key("sub/b.txt"));
        // The migration rewrites `\` only where it is the separator.
        #[cfg(windows)]
        {
            assert!(
                loaded.unverified_keys.contains("sub/b.txt"),
                "{:?}",
                loaded.unverified_keys
            );
            let file = mk_file_info("b.txt", 7, None);
            let report = classify_with_summary(
                HashMap::from([("sub/b.txt".to_string(), file)]),
                HashMap::new(),
                &CompareOptions::default(),
                Some(&loaded),
            );
            let row = &report.differences[0];
            assert_eq!(row.status, SyncStatus::LocalOnly);
            assert!(
                !row.previously_synced,
                "a rewritten key is not a sync history"
            );
        }
    }

    /// The runner before normalized roots saved a drive-root pair as `C:\`
    /// and the root `/` as the empty string. Its index and journal are found
    /// on the first load under the normalized key, moved there with the
    /// journal's signature answer, and never written over a normalized history.
    #[test]
    fn a_history_saved_under_a_legacy_pair_key_is_adopted_by_the_normalized_key() {
        let dir = tempfile::tempdir().unwrap();
        let (index_dir, journal_dir) = (dir.path().join("index"), dir.path().join("journal"));
        std::fs::create_dir_all(&index_dir).unwrap();
        std::fs::create_dir_all(&journal_dir).unwrap();
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        assert_eq!(legacy_root_forms("C:/"), ["C:\\", "C:"]);
        assert_eq!(legacy_root_forms("/"), [""]);
        assert!(legacy_root_forms("/srv/data").is_empty());

        let (old_local, old_remote) = ("C:\\", "");
        let mut legacy = SyncIndex::new(old_local.into(), old_remote.into());
        legacy.profile_id = Some("A".into());
        std::fs::write(
            index_dir.join(index_filename(old_local, old_remote)),
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();
        let journal = SyncJournal::new(
            old_local.into(),
            old_remote.into(),
            CompareDirection::Bidirectional,
            RetryPolicy::default(),
            VerifyPolicy::default(),
        );
        save_sync_journal_in(&journal_dir, &journal).unwrap();

        adopt_legacy_pair_in(&mut conn, &index_dir, &journal_dir, "C:/", "/").unwrap();
        let index_path = index_dir.join(index_filename("C:/", "/"));
        let adopted = read_sync_index_file(&index_path)
            .unwrap()
            .expect("adopted index");
        assert_eq!(
            (adopted.local_path.as_str(), adopted.remote_path.as_str()),
            ("C:/", "/")
        );
        assert_eq!(adopted.profile_id.as_deref(), Some("A"));
        assert!(!index_dir
            .join(index_filename(old_local, old_remote))
            .exists());
        let moved = load_sync_journal_in(&journal_dir, "C:/", "/")
            .unwrap()
            .expect("adopted journal");
        assert_eq!(moved.id, journal.id);
        assert!(load_sync_journal_in(&journal_dir, old_local, old_remote)
            .unwrap()
            .is_none());
        let key = journal_signing_key_in(&journal_dir, "C:/", "/").unwrap();
        assert!(verify_journal_signature_in(&journal_dir, "C:/", "/", &key).unwrap());
        // The compare's own load sees the baseline under the normalized key.
        let loaded = load_index_with_intents_in(&mut conn, &index_path, "C:/", "/", || {
            load_sync_journal_in(&journal_dir, "C:/", "/")
        })
        .unwrap();
        assert!(loaded.is_some(), "the existing baseline is not missed");

        // A history already under the normalized key wins: a legacy one found
        // later stays where it is and overwrites nothing.
        let mut stale = SyncIndex::new("C:".into(), "/".into());
        stale.profile_id = Some("stale".into());
        std::fs::write(
            index_dir.join(index_filename("C:", "/")),
            serde_json::to_vec(&stale).unwrap(),
        )
        .unwrap();
        adopt_legacy_pair_in(&mut conn, &index_dir, &journal_dir, "C:/", "/").unwrap();
        let kept = read_sync_index_file(&index_path).unwrap().unwrap();
        assert_eq!(kept.profile_id.as_deref(), Some("A"));
        assert!(index_dir.join(index_filename("C:", "/")).exists());
    }

    /// A normalized history that is a link to nowhere (its target moved or
    /// not mounted) is still there: `exists()` called it absent, and the
    /// adoption replaced the link with the legacy history.
    #[cfg(unix)]
    #[test]
    fn a_dangling_normalized_history_is_not_written_over_by_adoption() {
        let dir = tempfile::tempdir().unwrap();
        let (index_dir, journal_dir) = (dir.path().join("index"), dir.path().join("journal"));
        std::fs::create_dir_all(&index_dir).unwrap();
        std::fs::create_dir_all(&journal_dir).unwrap();
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        let (old_local, old_remote) = ("C:\\", "");
        let legacy_index = index_dir.join(index_filename(old_local, old_remote));
        std::fs::write(
            &legacy_index,
            serde_json::to_vec(&SyncIndex::new(old_local.into(), old_remote.into())).unwrap(),
        )
        .unwrap();
        let journal = SyncJournal::new(
            old_local.into(),
            old_remote.into(),
            CompareDirection::Bidirectional,
            RetryPolicy::default(),
            VerifyPolicy::default(),
        );
        save_sync_journal_in(&journal_dir, &journal).unwrap();
        let index_path = index_dir.join(index_filename("C:/", "/"));
        let journal_path = journal_dir.join(journal_filename("C:/", "/"));
        let gone = dir.path().join("unmounted");
        std::os::unix::fs::symlink(gone.join("index.json"), &index_path).unwrap();
        std::os::unix::fs::symlink(gone.join("journal.json"), &journal_path).unwrap();

        adopt_legacy_pair_in(&mut conn, &index_dir, &journal_dir, "C:/", "/").unwrap();

        for link in [&index_path, &journal_path] {
            assert!(
                std::fs::symlink_metadata(link)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "{} replaced",
                link.display()
            );
        }
        assert!(!gone.exists(), "nothing written through the links");
        assert!(legacy_index.exists(), "the legacy index stays where it is");
        assert!(load_sync_journal_in(&journal_dir, old_local, old_remote)
            .unwrap()
            .is_some());
    }

    /// L8: the adoption keeps a dangling normalized journal (above), and the
    /// legacy journal with its interrupted work stays where it is. The
    /// recovery load reads the link as an unreadable journal, not as none:
    /// every baseline of the index is fenced, so a one-sided file is never
    /// taken as previously synced.
    #[cfg(unix)]
    #[test]
    fn a_dangling_normalized_journal_fences_the_index_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let (index_dir, journal_dir) = (dir.path().join("index"), dir.path().join("journal"));
        std::fs::create_dir_all(&index_dir).unwrap();
        std::fs::create_dir_all(&journal_dir).unwrap();
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        let index_path = index_dir.join(index_filename("C:/", "/"));
        let mut index = SyncIndex::new("C:/".into(), "/".into());
        index.files.insert(
            "one".into(),
            SyncIndexEntry {
                size: 4,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        save_index_with_intents_in(&mut conn, &index_path, &index, &[]).unwrap();
        let (old_local, old_remote) = ("C:\\", "");
        let interrupted = SyncJournal::new(
            old_local.into(),
            old_remote.into(),
            CompareDirection::Bidirectional,
            RetryPolicy::default(),
            VerifyPolicy::default(),
        );
        save_sync_journal_in(&journal_dir, &interrupted).unwrap();
        std::os::unix::fs::symlink(
            dir.path().join("unmounted/journal.json"),
            journal_dir.join(journal_filename("C:/", "/")),
        )
        .unwrap();

        adopt_legacy_pair_in(&mut conn, &index_dir, &journal_dir, "C:/", "/").unwrap();
        assert!(load_sync_journal_in(&journal_dir, "C:/", "/").is_err());
        let loaded = load_index_with_intents_in(&mut conn, &index_path, "C:/", "/", || {
            load_sync_journal_in(&journal_dir, "C:/", "/")
        })
        .unwrap()
        .expect("the index is still there");
        assert!(loaded.unverified_keys.contains("one"));
        assert!(loaded.pending_recovery_keys.contains("one"));
        // A journal genuinely absent is still none.
        assert!(load_sync_journal_in(&journal_dir, "/x", "/y")
            .unwrap()
            .is_none());
    }

    /// Two first-use callers (two sync jobs, or a job and the transfer-DAG
    /// observer) used to each find no signing.key, write their own secret and
    /// sign with it, so one of them later verified as tampered. Every caller
    /// now gets the one secret that landed, and the file is owner-only.
    #[test]
    fn concurrent_first_use_agrees_on_one_signing_key() {
        for _ in 0..20 {
            let dir = tempfile::tempdir().unwrap();
            let start = std::sync::Arc::new(std::sync::Barrier::new(8));
            let keys: Vec<String> = (0..8)
                .map(|_| {
                    let start = start.clone();
                    let dir = dir.path().to_path_buf();
                    std::thread::spawn(move || {
                        start.wait();
                        journal_signing_key_in(&dir, "/l", "/r").unwrap()
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|t| t.join().unwrap())
                .collect();
            assert!(
                keys.iter().all(|k| k == &keys[0]),
                "first-use callers signed with different secrets"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(dir.path().join("signing.key"))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o600);
            }
        }
    }

    #[test]
    fn atomic_write_uses_private_staging_files_for_concurrent_writers() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("state.json");
        let payloads: Vec<Vec<u8>> = (0..12)
            .map(|i| format!("{{\"writer\":{i},\"pad\":\"{}\"}}", "x".repeat(4096)).into_bytes())
            .collect();
        let threads: Vec<_> = payloads
            .iter()
            .cloned()
            .map(|payload| {
                let target = target.clone();
                std::thread::spawn(move || atomic_write(&target, &payload))
            })
            .collect();
        for thread in threads {
            thread.join().unwrap().unwrap();
        }

        let landed = std::fs::read(&target).unwrap();
        assert!(
            payloads.contains(&landed),
            "landed bytes must be one complete writer"
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    // --- P1-T03: delta savings aggregation in apply_sync_tree_outcome -------

    fn uploaded_with_delta(bytes_sent: u64, total: u64, speedup: f64) -> FileOutcome {
        FileOutcome::Uploaded {
            bytes: total,
            delta_stats: Some(DeltaTransferStats {
                bytes_sent,
                bytes_received: 0,
                total_size: total,
                speedup,
                upload_proof: None,
                warnings: vec![],
            }),
            fallback_reason: None,
            ec_status: None,
        }
    }

    fn downloaded_with_delta(bytes_received: u64, total: u64, speedup: f64) -> FileOutcome {
        FileOutcome::Downloaded {
            bytes: total,
            delta_stats: Some(DeltaTransferStats {
                bytes_sent: 0,
                bytes_received,
                total_size: total,
                speedup,
                upload_proof: None,
                warnings: vec![],
            }),
            fallback_reason: None,
            ec_status: None,
        }
    }

    fn uploaded_classic(total: u64) -> FileOutcome {
        FileOutcome::Uploaded {
            bytes: total,
            delta_stats: None,
            fallback_reason: None,
            ec_status: None,
        }
    }

    fn uploaded_fallback(total: u64, reason: &str) -> FileOutcome {
        FileOutcome::Uploaded {
            bytes: total,
            delta_stats: None,
            fallback_reason: Some(reason.to_string()),
            ec_status: None,
        }
    }

    #[test]
    fn error_correction_exclude_added_only_when_enabled() {
        let mut disabled = CompareOptions::default();
        apply_error_correction_excludes(&mut disabled);
        assert!(!disabled
            .exclude_patterns
            .iter()
            .any(|pattern| pattern == AEROSYNC_EC_EXCLUDE_PATTERN));

        let mut enabled = CompareOptions::default();
        enabled.error_correction = Some(SyncErrorCorrectionOptions {
            enabled: true,
            ..Default::default()
        });
        apply_error_correction_excludes(&mut enabled);
        apply_error_correction_excludes(&mut enabled);
        assert_eq!(
            enabled
                .exclude_patterns
                .iter()
                .filter(|pattern| pattern.as_str() == AEROSYNC_EC_EXCLUDE_PATTERN)
                .count(),
            1
        );
    }

    #[test]
    fn error_correction_sidecar_remote_path_uses_aerocorrect_extension() {
        assert_eq!(
            sync_error_correction_sidecar_remote_path("/remote/file.bin"),
            "/remote/file.bin.aerocorrect"
        );
    }

    #[test]
    fn error_correction_status_accumulates_report_counters() {
        let mut report = SyncReport::default();
        let mut sink = NoopProgressSink;
        let statuses = [
            SyncEcStatus::Generated,
            SyncEcStatus::Verified,
            SyncEcStatus::Repaired,
            SyncEcStatus::SkippedTooLarge,
            SyncEcStatus::GenerateFailed,
            SyncEcStatus::MissingSidecar,
            SyncEcStatus::VerifyFailed,
        ];

        for status in statuses {
            apply_sync_tree_outcome(
                &mut report,
                "ec.bin",
                "upload",
                FileOutcome::Uploaded {
                    bytes: 1,
                    delta_stats: None,
                    fallback_reason: None,
                    ec_status: Some(status),
                },
                DeltaPolicy::default(),
                &mut sink,
            );
        }

        assert_eq!(report.ec_generated, 1);
        assert_eq!(report.ec_verified, 1);
        assert_eq!(report.ec_repaired, 1);
        assert_eq!(report.ec_skipped_too_large, 1);
        assert_eq!(report.ec_generate_failed, 1);
        assert_eq!(report.ec_verify_failed, 1);
    }

    #[test]
    fn error_correction_sidecar_delete_status_accumulates_report_counters() {
        let mut report = SyncReport::default();
        let mut sink = NoopProgressSink;
        let statuses = [
            SyncEcSidecarDeleteStatus::Deleted,
            SyncEcSidecarDeleteStatus::Missing,
            SyncEcSidecarDeleteStatus::Failed("permission denied".to_string()),
        ];

        for status in statuses {
            apply_sync_tree_outcome(
                &mut report,
                "ec.bin",
                "delete_remote",
                FileOutcome::Deleted {
                    ec_sidecar_status: Some(status),
                },
                DeltaPolicy::default(),
                &mut sink,
            );
        }
        apply_sync_tree_outcome(
            &mut report,
            "local.bin",
            "delete_local",
            FileOutcome::Deleted {
                ec_sidecar_status: None,
            },
            DeltaPolicy::default(),
            &mut sink,
        );

        assert_eq!(report.deleted, 4);
        assert_eq!(report.ec_sidecar_deleted, 1);
        assert_eq!(report.ec_sidecar_delete_failed, 1);
    }

    #[test]
    fn delta_savings_stays_none_when_no_file_used_delta() {
        // Pin: an entire classic run must leave `delta_savings` unset (not a
        // zero-valued struct). MCP consumers rely on absence-vs-null to know
        // whether to render the savings block at all.
        let mut report = SyncReport::default();
        let mut sink = NoopProgressSink;
        apply_sync_tree_outcome(
            &mut report,
            "a.txt",
            "upload",
            uploaded_classic(1024),
            DeltaPolicy::default(),
            &mut sink,
        );
        apply_sync_tree_outcome(
            &mut report,
            "b.txt",
            "upload",
            FileOutcome::Skipped {
                reason: "identical".into(),
            },
            DeltaPolicy::default(),
            &mut sink,
        );
        assert_eq!(report.uploaded, 1);
        assert_eq!(report.skipped, 1);
        assert!(
            report.delta_savings.is_none(),
            "classic-only run must leave delta_savings as None"
        );
    }

    #[test]
    fn delta_savings_accumulates_across_files_and_directions() {
        // Pin: first delta hit lazily initialises the summary, subsequent
        // hits (upload or download) accumulate monotonically. Classic hits
        // and failures in between do NOT perturb the summary.
        let mut report = SyncReport::default();
        let mut sink = NoopProgressSink;

        // file 1: uploaded via delta, 100 KB out of 1000 KB (10x speedup)
        apply_sync_tree_outcome(
            &mut report,
            "one.bin",
            "upload",
            uploaded_with_delta(100_000, 1_000_000, 10.0),
            DeltaPolicy::default(),
            &mut sink,
        );
        // classic upload interleaved: must NOT touch the summary.
        apply_sync_tree_outcome(
            &mut report,
            "two.bin",
            "upload",
            uploaded_classic(500),
            DeltaPolicy::default(),
            &mut sink,
        );
        // file 3: downloaded via delta, 200 KB out of 400 KB (2x)
        apply_sync_tree_outcome(
            &mut report,
            "three.bin",
            "download",
            downloaded_with_delta(200_000, 400_000, 2.0),
            DeltaPolicy::default(),
            &mut sink,
        );
        // file 4: failed: also must not touch the summary
        apply_sync_tree_outcome(
            &mut report,
            "four.bin",
            "upload",
            FileOutcome::Failed {
                error: "provider down".into(),
            },
            DeltaPolicy::default(),
            &mut sink,
        );

        let savings = report
            .delta_savings
            .as_ref()
            .expect("delta_savings must be Some after two delta hits");
        assert_eq!(savings.files_using_delta, 2);
        assert_eq!(savings.total_bytes_sent, 300_000);
        assert_eq!(savings.total_size, 1_400_000);
        // Directory-wide effective speedup = total_size / total_bytes_sent
        // = 1_400_000 / 300_000 ≈ 4.666…
        let avg = savings.average_speedup.expect("average_speedup is Some");
        assert!(
            (avg - (1_400_000.0f64 / 300_000.0f64)).abs() < 1e-9,
            "average_speedup recomputed as total_size/total_bytes_sent, got {}",
            avg
        );
        // Counters reflect every outcome observed, not just delta ones.
        assert_eq!(report.uploaded, 2);
        assert_eq!(report.downloaded, 1);
        assert_eq!(report.errors.len(), 1);
    }

    #[test]
    fn delta_savings_handles_zero_bytes_sent_without_divide_by_zero() {
        // Edge case: the delta path reported `bytes_sent=0` for a fully
        // unchanged file. Aggregator must not panic on f64 division and
        // surface `average_speedup=None` while still recording total_size.
        let mut report = SyncReport::default();
        let mut sink = NoopProgressSink;
        apply_sync_tree_outcome(
            &mut report,
            "zero.bin",
            "upload",
            uploaded_with_delta(0, 10_000, 0.0),
            DeltaPolicy::default(),
            &mut sink,
        );
        let savings = report.delta_savings.as_ref().unwrap();
        assert_eq!(savings.files_using_delta, 1);
        assert_eq!(savings.total_bytes_sent, 0);
        assert_eq!(savings.total_size, 10_000);
        assert!(
            savings.average_speedup.is_none(),
            "bytes_sent==0 must surface as average_speedup=None"
        );
    }

    #[test]
    fn delta_savings_average_speedup_recovers_after_zero_to_nonzero_transition() {
        // Pin the "transition from None to Some" path: first delta hit has
        // bytes_sent=0 (None); second hit carries bytes_sent>0 (Some(…)).
        // Regression guard for a future refactor that forgets to recompute
        // average_speedup after the lazy init.
        let mut report = SyncReport::default();
        let mut sink = NoopProgressSink;
        apply_sync_tree_outcome(
            &mut report,
            "first.bin",
            "upload",
            uploaded_with_delta(0, 10_000, 0.0),
            DeltaPolicy::default(),
            &mut sink,
        );
        assert!(report
            .delta_savings
            .as_ref()
            .unwrap()
            .average_speedup
            .is_none());

        apply_sync_tree_outcome(
            &mut report,
            "second.bin",
            "upload",
            uploaded_with_delta(100, 10_000, 100.0),
            DeltaPolicy::default(),
            &mut sink,
        );
        let savings = report.delta_savings.as_ref().unwrap();
        assert_eq!(savings.files_using_delta, 2);
        assert_eq!(savings.total_bytes_sent, 100);
        assert_eq!(savings.total_size, 20_000);
        let avg = savings
            .average_speedup
            .expect("average_speedup must be populated once bytes_sent transitions >0");
        assert!(
            (avg - 200.0).abs() < 1e-9,
            "expected 20_000/100=200, got {}",
            avg
        );
    }

    // --- PR-T03: per-file delta breakdown + cap ---------------------------

    #[test]
    fn delta_files_stays_empty_on_classic_only_run() {
        // Pin the absence-vs-null contract: a run where no file used the
        // delta path must leave both `delta_savings` None AND `delta_files`
        // empty. MCP consumers rely on both keys being omitted.
        let mut report = SyncReport::default();
        let mut sink = NoopProgressSink;
        apply_sync_tree_outcome(
            &mut report,
            "a.txt",
            "upload",
            uploaded_classic(1024),
            DeltaPolicy::default(),
            &mut sink,
        );
        assert!(report.delta_savings.is_none());
        assert!(report.delta_files.is_empty());
        assert!(!report.delta_files_truncated);
    }

    #[test]
    fn classic_fallback_reason_does_not_create_delta_summary() {
        // PR-T05: a file that attempted delta but completed through the
        // classic path must preserve the fallback reason without
        // polluting delta_savings/delta_files. The UI badge reads this
        // field while the report stays classic-only.
        let mut report = SyncReport::default();
        let mut sink = NoopProgressSink;
        let outcome = uploaded_fallback(
            4096,
            "remote delta unavailable: rsync not installed on remote",
        );
        apply_sync_tree_outcome(
            &mut report,
            "fallback.bin",
            "upload",
            outcome.clone(),
            DeltaPolicy::default(),
            &mut sink,
        );
        assert!(report.delta_savings.is_none());
        assert!(report.delta_files.is_empty());
        match outcome {
            FileOutcome::Uploaded {
                fallback_reason, ..
            } => assert_eq!(
                fallback_reason.as_deref(),
                Some("remote delta unavailable: rsync not installed on remote")
            ),
            other => panic!("expected Uploaded outcome, got {other:?}"),
        }
    }

    #[test]
    fn delta_files_records_path_bytes_and_speedup() {
        // Pin the payload shape: each entry carries the `rel` path passed
        // to `apply_sync_tree_outcome` and the rsync per-file values
        // verbatim from `DeltaTransferStats`.
        let mut report = SyncReport::default();
        let mut sink = NoopProgressSink;
        apply_sync_tree_outcome(
            &mut report,
            "subdir/big.bin",
            "upload",
            uploaded_with_delta(42, 10_000, 238.1),
            DeltaPolicy::default(),
            &mut sink,
        );
        assert_eq!(report.delta_files.len(), 1);
        let entry = &report.delta_files[0];
        assert_eq!(entry.path, "subdir/big.bin");
        assert_eq!(entry.bytes_sent, 42);
        assert_eq!(entry.total_size, 10_000);
        assert!((entry.speedup - 238.1).abs() < 1e-9);
    }

    #[test]
    fn delta_report_counts_the_wire_both_ways() {
        let mut report = SyncReport::default();
        let mut outcome = downloaded_with_delta(900, 10_000, 10.0);
        if let FileOutcome::Downloaded {
            delta_stats: Some(stats),
            ..
        } = &mut outcome
        {
            stats.bytes_sent = 100;
        }
        apply_sync_tree_outcome(
            &mut report,
            "big.bin",
            "download",
            outcome,
            DeltaPolicy::default(),
            &mut NoopProgressSink,
        );
        assert_eq!(report.delta_files[0].bytes_sent, 1_000);
        let savings = report.delta_savings.expect("one file used the delta path");
        assert_eq!(savings.total_bytes_sent, 1_000);
        assert_eq!(savings.average_speedup, Some(10.0));
    }

    #[test]
    fn delta_files_caps_at_threshold_and_sets_truncated_flag() {
        // Pin the cap: exactly DELTA_FILES_CAP entries + every extra hit
        // sets `delta_files_truncated=true`. The aggregate savings must
        // keep counting past the cap (so `files_using_delta >
        // delta_files.len()` is the telltale).
        let mut report = SyncReport::default();
        let mut sink = NoopProgressSink;
        // Push exactly CAP + 2 delta hits
        for i in 0..(DELTA_FILES_CAP + 2) {
            let path = format!("file-{i:04}.bin");
            apply_sync_tree_outcome(
                &mut report,
                &path,
                "upload",
                uploaded_with_delta(1, 100, 100.0),
                DeltaPolicy::default(),
                &mut sink,
            );
        }
        assert_eq!(
            report.delta_files.len(),
            DELTA_FILES_CAP,
            "breakdown must not exceed DELTA_FILES_CAP"
        );
        assert!(
            report.delta_files_truncated,
            "crossing the cap must set delta_files_truncated"
        );
        let savings = report
            .delta_savings
            .as_ref()
            .expect("aggregate savings must exist after delta hits");
        assert_eq!(
            savings.files_using_delta as usize,
            DELTA_FILES_CAP + 2,
            "aggregate counts every file, past the cap"
        );
    }

    #[test]
    fn delta_files_exactly_at_cap_does_not_set_truncated_flag() {
        // Pin the boundary: CAP-exact hits fill the vec without flipping
        // the flag. Regression guard for an off-by-one in the cap check.
        let mut report = SyncReport::default();
        let mut sink = NoopProgressSink;
        for i in 0..DELTA_FILES_CAP {
            let path = format!("file-{i:04}.bin");
            apply_sync_tree_outcome(
                &mut report,
                &path,
                "upload",
                uploaded_with_delta(1, 100, 100.0),
                DeltaPolicy::default(),
                &mut sink,
            );
        }
        assert_eq!(report.delta_files.len(), DELTA_FILES_CAP);
        assert!(
            !report.delta_files_truncated,
            "exactly CAP hits must keep delta_files_truncated=false"
        );
    }

    #[test]
    fn test_should_exclude() {
        let should_exclude =
            |p: &str, pats: &[String]| compile_excludes(pats).unwrap().is_excluded(p);
        let patterns = vec!["node_modules".to_string(), "*.pyc".to_string()];

        assert!(should_exclude("node_modules/package/file.js", &patterns));
        assert!(should_exclude("src/__pycache__/module.pyc", &patterns));
        assert!(!should_exclude("src/main.rs", &patterns));
    }

    #[test]
    fn test_compare_file_pair_local_only() {
        let local = FileInfo {
            name: "test.txt".to_string(),
            path: "/local/test.txt".to_string(),
            size: 100,
            modified: Some(Utc::now()),
            is_dir: false,
            checksum_alg: None,
            checksum: None,
        };

        let options = CompareOptions::default();
        let status = compare_file_pair(Some(&local), None, &options);

        assert_eq!(status, SyncStatus::LocalOnly);
    }

    /// An upload the server may already have is not sent again on its own, also
    /// behind the words of who reports it. Its kind stays what its text says, and
    /// a file named after the marker changes nothing.
    #[test]
    fn an_unconfirmed_upload_is_not_retried() {
        let marker = crate::providers::APPLIED_UNCONFIRMED;
        let lost = "the connection was closed: connection reset by peer";
        let plain = classify_sync_error(lost, None);
        assert!(plain.retryable, "setup: {plain:?}");
        for raw in [
            format!("{marker} {lost}"),
            format!("Transfer failed: {marker} {lost}"),
            format!("delta hard rejection: {marker} {lost}"),
            format!("delta batch hard rejection: {marker} {lost}"),
        ] {
            let info = classify_sync_error(&raw, Some("a.bin"));
            assert!(!info.retryable, "{raw}");
            assert_eq!(info.kind, plain.kind, "{raw}");
        }
        let named = format!("connection reset while uploading /{marker} a.bin");
        assert!(classify_sync_error(&named, None).retryable, "{named}");
    }

    /// The refusal of a changed target is final for the session, whatever
    /// the file is called: the caller's path is taken out of the text as a
    /// substring, and a path such as `a` used to remove the words the
    /// classifier looks for and leave `connection`, a retryable kind. The
    /// text also claims no more than the code: it does not say that the
    /// authorization changed, since a moved write target gives it too.
    #[test]
    fn a_changed_target_is_not_retried_whatever_the_file_is_called() {
        let text = crate::providers::ProviderError::TargetChanged.to_string();
        assert!(text.starts_with(crate::providers::types::TARGET_CHANGED_MARKER));
        assert!(!text.contains("authorization"), "{text}");
        assert!(text.contains("write target"), "{text}");
        for path in [
            None,
            Some("a"),
            Some("e"),
            Some("o"),
            Some("connection"),
            Some("target"),
        ] {
            for raw in [text.clone(), format!("  {text}")] {
                let info = classify_sync_error(&raw, path);
                assert!(!info.retryable, "{path:?}: {raw}");
                assert_eq!(info.kind, SyncErrorKind::Auth, "{path:?}: {raw}");
                assert_eq!(info.message, raw);
            }
        }
        // CodeRabbit 4575757882: the operation that failed, or the window,
        // puts its own words in front of the refusal. It is the same refusal
        // wherever its marker stands, for every refusal of the family.
        let family =
            "CONNECTION_CHANGED: the restored transfer connection changed; nothing was transferred";
        for wrapped in [
            format!("upload failed: {text}"),
            format!("download failed: {text}"),
            format!("delete failed: {text}"),
            format!("Transfer failed: upload failed: {text}"),
            format!("Error: {family}"),
            family.to_string(),
        ] {
            for path in [None, Some("a"), Some("notes.txt"), Some("upload")] {
                let info = classify_sync_error(&wrapped, path);
                assert!(!info.retryable, "{path:?}: {wrapped}");
                assert_eq!(info.kind, SyncErrorKind::Auth, "{path:?}: {wrapped}");
            }
        }
        // A file named after the marker is not the refusal: its own path is
        // taken out before the marker is looked for, and the error under it
        // is classified as what it is.
        let named = "CONNECTION_CHANGED: notes.txt";
        let mentioned = classify_sync_error(
            &format!("Connection reset while reading {named}"),
            Some(named),
        );
        assert_eq!(mentioned.kind, SyncErrorKind::Network);
        assert!(mentioned.retryable);
        // And a refusal about that very file is still the refusal.
        let both = classify_sync_error(&format!("upload failed: {text} ({named})"), Some(named));
        assert!(!both.retryable);
        // CodeRabbit 4575757882, second round: the marker inside a path the
        // error names is not the refusal, whichever path the caller gives.
        // The FTP upload executor gives the local path while the server's
        // text names the remote one.
        let reset = "Connection reset while uploading /CONNECTION_CHANGED: archive/file.txt";
        for path in [
            Some("/home/user/sync/file.txt"),
            Some("/CONNECTION_CHANGED: archive/file.txt"),
            Some("/home/user/CONNECTION_CHANGED: archive/file.txt"),
            None,
        ] {
            for raw in [reset.to_string(), format!("upload failed: {reset}")] {
                let info = classify_sync_error(&raw, path);
                assert_eq!(info.kind, SyncErrorKind::Network, "{path:?}: {raw}");
                assert!(info.retryable, "{path:?}: {raw}");
            }
        }
        // CodeRabbit 4575991602: a file whose name is the marker and nothing
        // else does not take the refusal's own first word out of the text.
        let refused = crate::providers::ProviderError::TargetChanged.to_string();
        for path in [
            crate::providers::types::TARGET_CHANGED_MARKER,
            "/srv/CONNECTION_CHANGED:",
            "CONNECTION_CHANGED:/notes.txt",
        ] {
            for raw in [refused.clone(), format!("upload failed: {refused}")] {
                let info = classify_sync_error(&raw, Some(path));
                assert_eq!(info.kind, SyncErrorKind::Auth, "{path}: {raw}");
                assert!(!info.retryable, "{path}: {raw}");
            }
        }
        // CodeRabbit 4575757882 (third round) and 4576777955: a file named
        // after the refusal's own first words takes nothing out of it. No
        // path is removed from the text any more; the marker's position
        // decides.
        for path in [
            "CONNECTION_CHANGED: the account",
            "/srv/CONNECTION_CHANGED: the",
            "CONNECTION_CHANGED: the account or the write target changed",
        ] {
            for raw in [refused.clone(), format!("upload failed: {refused}")] {
                let info = classify_sync_error(&raw, Some(path));
                assert_eq!(info.kind, SyncErrorKind::Auth, "{path}: {raw}");
                assert!(!info.retryable, "{path}: {raw}");
            }
            // An error that names that file after other words is not the
            // refusal.
            let named = classify_sync_error(
                &format!("Connection reset while uploading {path}"),
                Some(path),
            );
            assert_eq!(named.kind, SyncErrorKind::Network, "{path}");
            assert!(named.retryable, "{path}");
        }
        // The two spellings of the marker in the crate are one family.
        assert_eq!(
            crate::providers::types::TARGET_CHANGED_MARKER,
            format!("{}:", crate::provider_commands::CONNECTION_CHANGED_MARKER)
        );
    }

    /// CodeRabbit 4575757882, through the operations themselves: an upload,
    /// a download and a remote delete the provider refuses for a changed
    /// target report the refusal as the provider worded it, its marker
    /// first, and the classifier answers that it is not retried. Any other
    /// provider error keeps the operation's words in front.
    #[tokio::test]
    async fn a_changed_target_refused_by_an_operation_is_not_retried() {
        use crate::providers::{ProviderError, ProviderType, RemoteEntry, StorageProvider};

        struct Refusing(bool);
        impl Refusing {
            fn refusal(&self) -> ProviderError {
                if self.0 {
                    ProviderError::TargetChanged
                } else {
                    ProviderError::ServerError("HTTP 500".into())
                }
            }
        }
        #[async_trait::async_trait]
        impl StorageProvider for Refusing {
            fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
                self
            }
            fn provider_type(&self) -> ProviderType {
                ProviderType::Ftp
            }
            fn display_name(&self) -> String {
                "refusing".into()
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
            async fn list(&mut self, _p: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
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
                _local: &str,
                _cb: Option<Box<dyn Fn(u64, u64) + Send>>,
            ) -> Result<(), ProviderError> {
                Err(self.refusal())
            }
            async fn download_to_bytes(&mut self, _remote: &str) -> Result<Vec<u8>, ProviderError> {
                Err(self.refusal())
            }
            async fn upload(
                &mut self,
                _local: &str,
                _remote: &str,
                _cb: Option<Box<dyn Fn(u64, u64) + Send>>,
            ) -> Result<(), ProviderError> {
                Err(self.refusal())
            }
            async fn mkdir(&mut self, _p: &str) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn delete(&mut self, _p: &str) -> Result<(), ProviderError> {
                Err(self.refusal())
            }
            async fn rmdir(&mut self, _p: &str) -> Result<(), ProviderError> {
                Err(self.refusal())
            }
            async fn rmdir_recursive(&mut self, _p: &str) -> Result<(), ProviderError> {
                Err(self.refusal())
            }
            async fn rename(&mut self, _f: &str, _t: &str) -> Result<(), ProviderError> {
                Err(self.refusal())
            }
            async fn stat(&mut self, _p: &str) -> Result<RemoteEntry, ProviderError> {
                Err(ProviderError::NotSupported("stat".into()))
            }
            async fn size(&mut self, _p: &str) -> Result<u64, ProviderError> {
                Ok(0)
            }
            async fn exists(&mut self, _p: &str) -> Result<bool, ProviderError> {
                Ok(true)
            }
            async fn keep_alive(&mut self) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn server_info(&mut self) -> Result<String, ProviderError> {
                Ok("refusing".into())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), b"x").unwrap();
        let local_root = dir.path().to_str().unwrap();
        let options = SyncErrorCorrectionOptions::default();
        let spec = || SyncTransferSpec {
            local_access: None,
            rel: "a",
            total: 1,
            decision_policy: DeltaPolicy::Mtime,
            requested_policy: DeltaPolicy::Mtime,
        };
        for changed in [true, false] {
            let mut provider: Box<dyn StorageProvider> = Box::new(Refusing(changed));
            let mut sink = NoopProgressSink;
            let upload = perform_upload(
                &mut provider,
                local_root,
                "/remote",
                spec(),
                false,
                &mut sink,
                &mut None,
                &options,
            )
            .await;
            let download = perform_download(
                &mut provider,
                local_root,
                "/remote",
                spec(),
                1,
                false,
                &mut sink,
                &mut None,
                None,
                &options,
            )
            .await;
            let delete = perform_remote_delete(
                &mut provider,
                local_root,
                None,
                "/remote",
                "a",
                DeltaPolicy::Mtime,
                false,
                &mut sink,
                &options,
            )
            .await;
            for (operation, outcome) in [
                ("upload", upload),
                ("download", download),
                ("delete", delete),
            ] {
                let FileOutcome::Failed { error } = outcome else {
                    panic!("{operation} (changed={changed}) did not fail");
                };
                let info = classify_sync_error(&error, Some("a"));
                if changed {
                    assert!(
                        error.starts_with(crate::providers::types::TARGET_CHANGED_MARKER),
                        "{operation}: {error}"
                    );
                    assert!(!info.retryable, "{operation}: {error}");
                    assert_eq!(info.kind, SyncErrorKind::Auth, "{operation}: {error}");
                } else {
                    assert!(
                        error.starts_with(&format!("{operation} failed: ")),
                        "{operation}: {error}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_classify_sync_error_network() {
        let err = classify_sync_error("Connection refused by remote host", Some("test.txt"));
        assert_eq!(err.kind, SyncErrorKind::Network);
        assert!(err.retryable);
    }

    #[test]
    fn test_classify_sync_error_timeout() {
        let err = classify_sync_error("Operation timed out after 30s", None);
        assert_eq!(err.kind, SyncErrorKind::Timeout);
        assert!(err.retryable);
    }

    #[test]
    fn test_classify_sync_error_quota() {
        let err = classify_sync_error("552 Insufficient storage space", Some("/path"));
        assert_eq!(err.kind, SyncErrorKind::QuotaExceeded);
        assert!(!err.retryable);
    }

    #[test]
    fn test_classify_sync_error_file_too_large() {
        // The OpenDrive FileTooLarge error reaches the executor as a string;
        // it must classify as non-retryable, NOT fall through to permission
        // denied or Unknown (which would retry the same oversized file).
        let err = classify_sync_error(
            "File too large: File size limit exceeded. Maximum allowed file size: 100 MB",
            Some("/big.bin"),
        );
        assert_eq!(err.kind, SyncErrorKind::FileTooLarge);
        assert!(!err.retryable);
    }

    #[test]
    fn typed_file_too_large_stays_per_file_when_its_reason_says_quota() {
        // The label decides over the quoted reason: one oversized file must
        // not open the circuit breaker for the batch.
        for raw in [
            "File too large: the server refused this file as larger than it accepts, often a per-file limit of the account plan (HTTP 413). Server says: over quota for this folder",
            "upload failed: File too large: the server refused this file (HTTP 403). Server says: Storage full",
        ] {
            let info = classify_sync_error(raw, None);
            assert_eq!(info.kind, SyncErrorKind::FileTooLarge, "{raw}");
            assert!(!info.retryable, "{raw}");
        }
    }

    #[test]
    fn typed_quota_stays_fatal_when_its_reason_says_file_too_large() {
        let raw = "Storage quota exceeded: the account is full or has reached its storage limit (HTTP 413). Server says: file too large for the remaining space";
        let info = classify_sync_error(raw, None);
        assert_eq!(info.kind, SyncErrorKind::QuotaExceeded);
        assert!(!info.retryable);
    }

    #[test]
    fn a_label_inside_a_named_path_does_not_decide() {
        // Behind a path, not behind wrappers: the label is part of what the
        // error names, so the substring checks classify the text as before.
        let raw = "/docs/a.txt: File too large: Server says: quota reached";
        assert_eq!(
            classify_sync_error(raw, None).kind,
            SyncErrorKind::QuotaExceeded
        );
    }

    /// Zoho WorkDrive refused a 287 MB upload with 413 and an HTML body, and
    /// the error reached AeroSync as Unknown: retryable, so the same file was
    /// sent three times, and grouped under "unknown" in the result. The string
    /// is built the way `zoho_workdrive.rs` builds it (`Upload failed ({}):
    /// {}` over a `reqwest::StatusCode` and the sanitized first body line).
    #[test]
    fn a_413_from_an_upload_endpoint_is_a_file_too_large_not_a_retry() {
        let status = reqwest::StatusCode::PAYLOAD_TOO_LARGE;
        let raw =
            crate::providers::ProviderError::Other(format!("Upload failed ({}): <html>", status))
                .to_string();
        let err = classify_sync_error(&raw, Some("/Videos/holiday.mp4"));
        assert_eq!(err.kind, SyncErrorKind::FileTooLarge, "{raw}");
        assert!(!err.retryable, "{raw}");

        // The RFC 7231 name some servers and proxies still send.
        let old_name = classify_sync_error("HTTP 413 Request Entity Too Large", None);
        assert_eq!(old_name.kind, SyncErrorKind::FileTooLarge);
    }

    #[test]
    fn test_classify_sync_error_webdav_invalid_upload_target() {
        // The Koofr 404 / 409 upload error reaches the executor as a string;
        // it must classify as non-retryable so a sync does not loop on a file
        // that can never land at that path.
        let err = classify_sync_error(
            "Invalid path: Upload target is not a writable file: the parent directory is \
             missing or the path is a directory",
            Some("/koofr/x.bin"),
        );
        assert_eq!(err.kind, SyncErrorKind::PathNotFound);
        assert!(!err.retryable);
    }

    /// The test that decides whether the 553 rule earns its place.
    ///
    /// An earlier pair of tests used "553 Can't open that file: No such file or
    /// directory" and its wrapped form. Both passed with the rule deleted,
    /// because both contain "no such file" or "not found" and match an earlier
    /// branch: a rule with no test holding it alive. This one uses a 553 that
    /// contains none of the other vocabulary, so it fails without the rule.
    ///
    /// The wording is not measured. The repo's vsftpd fixture could not be
    /// started here (the Docker client is older than the daemon requires), so
    /// which text a given server sends is unverified; what is asserted is only
    /// that a reply carrying this status is permanent, which is true of 553
    /// under every reading.
    /// `429` must be a code, not three digits inside a longer number.
    ///
    /// It was the only status needle in this function with no boundary at all,
    /// while every sibling carries a trailing space, so it fired on `11429` and
    /// on any timestamp that happened to contain those digits. It is also the
    /// mildest of the family, because rate limiting is retryable: a false
    /// positive here adds an attempt rather than removing one, which is why it
    /// is the one that could be fixed without the survey the others need.
    #[test]
    fn a_rate_limit_code_is_a_code_and_not_a_substring_of_a_number() {
        for message in [
            "Transfer failed: wrote 11429 bytes before the connection reset",
            "Transfer failed: at 1764429000 the connection reset",
        ] {
            let got = classify_sync_error(message, None);
            assert_ne!(
                format!("{:?}", got.kind),
                "RateLimit",
                "{message:?} was read as rate limiting because of digits inside a number"
            );
        }
        for message in ["429 Too Many Requests", "HTTP 429", "rejected (429)"] {
            let got = classify_sync_error(message, None);
            assert_eq!(
                format!("{:?}", got.kind),
                "RateLimit",
                "{message:?} stopped being recognised: the tightening went too far"
            );
        }
    }

    /// On FTP a missing path is reached by TEXT, never by the status code.
    ///
    /// The not-found branch used to list `550` as an alternative and it could
    /// never fire, because the permission branch above holds the same needle
    /// and runs first. Removing it changed no behaviour, and this records the
    /// fact it was hiding: every `550` is permission denied here, whatever the
    /// reply says, so `message_names_a_missing_path` is the ONLY door to a
    /// missing path on this protocol rather than one of two. That is worth
    /// pinning, because it is what makes over-tightening that vocabulary
    /// expensive.
    #[test]
    fn a_550_is_always_permission_denied_here_whatever_the_text_says() {
        for message in [
            "Server error: 550 Failed to change directory.",
            "Server error: 550 No such file or directory",
            "Path not found: 550 /nope: No such file or directory",
        ] {
            let got = classify_sync_error(message, None);
            assert_eq!(
                format!("{:?}", got.kind),
                "PermissionDenied",
                "{message:?}: the not-found branch is not reachable by status on FTP"
            );
        }
    }

    /// Every `ProviderError` label that can precede a reply is one the status
    /// reader knows.
    ///
    /// `mentions_ftp_status` decides that a bare "553" is a status code and not
    /// a byte count by requiring one of our own Display labels in front of it,
    /// and it holds that list by hand. A hand-copied mirror of an enum is true
    /// on the day it is written and nothing keeps it true: add a variant with a
    /// `": {0}"` label tomorrow and a 553 behind it stops being recognised. No
    /// test goes red, because the function fails closed and closed means the
    /// old behaviour, so the loss is a fix that quietly stops applying.
    ///
    /// The guard is the `match` below and not the assertions. It has no
    /// wildcard arm, so adding a variant to `ProviderError` fails the build
    /// here and whoever adds it has to say which kind it is. The assertions
    /// then check that the answer agrees with the list.
    ///
    /// The five that carry no reply are not an oversight: `NotConnected`,
    /// `Cancelled` and `Timeout` take no payload at all, and `RestrictedChar`
    /// spells its own sentence with no label to anchor to. `Other` renders its
    /// payload bare, which the leading-status check catches instead.
    #[test]
    fn every_provider_error_that_can_carry_a_reply_is_known_to_the_status_reader() {
        use crate::providers::types::ProviderError as PE;

        /// Exhaustive on purpose: no `_` arm, so a new variant breaks the build.
        fn carries_a_reply_behind_a_label(e: &PE) -> bool {
            match e {
                PE::ConnectionFailed(_)
                | PE::AuthenticationFailed(_)
                | PE::NotFound(_)
                | PE::PermissionDenied(_)
                | PE::FileTooLarge(_)
                | PE::QuotaExceeded(_)
                | PE::AlreadyExists(_)
                | PE::DirectoryNotEmpty(_)
                | PE::InvalidPath(_)
                | PE::InvalidConfig(_)
                | PE::NotSupported(_)
                | PE::TransferFailed(_)
                | PE::NetworkError(_)
                | PE::ParseError(_)
                | PE::ServerError(_)
                | PE::IoError(_)
                | PE::ConnectionLost(_)
                | PE::ReadOnly(_)
                | PE::Unknown(_) => true,
                // Renders the payload with no label; the leading-status check
                // in `mentions_ftp_status` is what recognises this one.
                PE::Other(_)
                | PE::ParallelRefused(_)
                | PE::PinRefused(_)
                | PE::PartialCopy(_)
                | PE::CopyRefused(_) => true,
                PE::NotConnected | PE::TargetChanged | PE::Cancelled | PE::Timeout => false,
                // The status alone, typed: no reply text behind it.
                PE::FtpRefused { .. } => false,
                PE::RestrictedChar { .. } => false,
                // Our own sentence about the server's key, built before any
                // file operation: there is never a server reply behind it.
                PE::HostKeyRejected(_) => false,
            }
        }

        let reply = "553 Could not create file".to_string();
        let every_variant = vec![
            PE::NotConnected,
            PE::ConnectionFailed(reply.clone()),
            PE::AuthenticationFailed(reply.clone()),
            PE::HostKeyRejected(reply.clone()),
            PE::NotFound(reply.clone()),
            PE::PermissionDenied(reply.clone()),
            PE::FileTooLarge(reply.clone()),
            PE::QuotaExceeded(reply.clone()),
            PE::AlreadyExists(reply.clone()),
            PE::DirectoryNotEmpty(reply.clone()),
            PE::InvalidPath(reply.clone()),
            PE::InvalidConfig(reply.clone()),
            PE::NotSupported(reply.clone()),
            PE::Cancelled,
            PE::TransferFailed(reply.clone()),
            PE::ParallelRefused(reply.clone()),
            PE::PinRefused(reply.clone()),
            PE::CopyRefused(reply.clone()),
            PE::Timeout,
            PE::NetworkError(reply.clone()),
            PE::ParseError(reply.clone()),
            PE::ServerError(reply.clone()),
            PE::IoError(std::io::Error::other(reply.clone())),
            PE::ConnectionLost(reply.clone()),
            PE::RestrictedChar {
                ch_display: "?".to_string(),
                provider: "test".to_string(),
            },
            PE::ReadOnly(reply.clone()),
            PE::Unknown(reply.clone()),
            PE::Other(reply.clone()),
        ];
        assert_eq!(
            every_variant.len(),
            28,
            "the list stopped covering every variant; the match above is what fails the build, this only says how many were meant"
        );

        for error in &every_variant {
            let rendered = error.to_string().to_lowercase();
            let found = mentions_ftp_status(&rendered, "553 ");
            assert_eq!(
                found,
                carries_a_reply_behind_a_label(error),
                "{rendered:?}: the status reader and the variant disagree, so OUR_LABELS has drifted from the enum"
            );
        }
    }

    /// A folder name must not decide whether a failed file is retried.
    ///
    /// `classify_sync_error` reads words out of the whole message, and since
    /// the messages started naming the path they were working on, that message
    /// contains a name the user chose. Every word these branches key on is a
    /// legal directory name, and the two that bite hardest sit ABOVE the
    /// transient branches in the chain: `quota` is third and `auth` is ninth,
    /// while `connection` is twelfth. So an ordinary folder turned a transient
    /// failure into a permanent one, and the executors stop on `!retryable`,
    /// which means the file was quietly left behind rather than retried.
    ///
    /// Each row is the same failure twice, once with a loaded path and once
    /// bare. The verdicts have to agree: whatever the classification is, the
    /// folder name must not be what produced it.
    /// The status shape the system actually produces, `[NNN]`, has to reach the
    /// branches that key on the code.
    ///
    /// Six needles in this file (552, 403, 550, 404, 401, 530) looked for the
    /// digits followed by a space. `providers::ftp` renders every failure it
    /// classifies as `[552] Exceeded storage allocation (while ...)`, where the
    /// digits are followed by `]`, so none of them could fire on a real
    /// message: a quota refusal came out `Unknown`, which is RETRYABLE, and a
    /// permanent failure was attempted three times.
    ///
    /// The strings here are rendered through `ProviderError`, not chosen: the
    /// rule that was dead was guarded by a test calling
    /// `classify_sync_error("552 Insufficient storage space")`, a string
    /// production never generates, so the rule was verified against the input
    /// it was written for rather than against the system.
    #[test]
    fn the_bracketed_status_the_providers_render_reaches_the_branches() {
        use crate::providers::ProviderError;

        let quota = ProviderError::TransferFailed(
            "[552] Exceeded storage allocation (while writing /srv/data/report.csv)".to_string(),
        )
        .to_string();
        let info = classify_sync_error(&quota, Some("/srv/data/report.csv"));
        assert_eq!(info.kind, SyncErrorKind::QuotaExceeded, "{quota}");
        assert!(
            !info.retryable,
            "a full disk does not empty itself on retry"
        );

        let auth = ProviderError::TransferFailed(
            "[530] Not logged in (while reading /srv/data/report.csv)".to_string(),
        )
        .to_string();
        let info = classify_sync_error(&auth, Some("/srv/data/report.csv"));
        assert_eq!(info.kind, SyncErrorKind::Auth, "{auth}");
        assert!(!info.retryable);
    }

    /// The population the fix actually moves, kept separate from the one that
    /// already worked.
    ///
    /// A server that does NOT echo its code sends `[550] Failed to open file.`
    /// Before this change that fell through to `Unknown`, which is RETRYABLE,
    /// so a permanent refusal was attempted three times. After it, it is a
    /// permanent verdict. This is a change of behaviour for the majority of
    /// servers and not a restoration, which is why it is asserted on the
    /// OUTCOME here and declared in the pull request rather than left to be
    /// discovered: a reviewer reading "revive a dead rule" has no reason to go
    /// looking for which cases move.
    #[test]
    fn a_permanent_refusal_from_a_server_that_does_not_echo_stops_being_retried() {
        let raw =
            "Transfer failed: [550] Failed to open file. (while reading /srv/data/report.csv)";
        let info = classify_sync_error(raw, Some("/srv/data/report.csv"));
        assert_eq!(info.kind, SyncErrorKind::PermissionDenied, "{raw}");
        assert!(
            !info.retryable,
            "a permanent negative reply cannot succeed on the second attempt"
        );
    }

    /// The case that made the old needle work SOMETIMES, which is worse than
    /// never: a server that echoes its own code inside the text.
    ///
    /// `[550] 550 Failed to open file.` matched `"550 "` by accident, through
    /// the echo rather than through the shape, so the classification held
    /// against a server that echoes and vanished against one that does not.
    /// After the change it has to match through the anchored bracket, by
    /// construction. Without this row, a later simplification of the anchoring
    /// would keep the test green on the old accidental path.
    #[test]
    fn a_server_that_echoes_its_code_matches_by_shape_not_by_accident() {
        let echoed = "[550] 550 Failed to open file.".to_lowercase();
        assert!(mentions_ftp_status(&echoed, "550 "));
        // The same reply without the echo: only the bracket can carry it.
        let plain = "[550] failed to open file.";
        assert!(mentions_ftp_status(plain, "550 "));
        // And the anchoring is what does it, not a search: the same digits in
        // the middle of a sentence are not a status.
        assert!(!mentions_ftp_status("failed to open [550] later", "550 "));
    }

    /// A file the user named `[404] note.txt` must not be read as a status.
    ///
    /// `classification_text` removes the paths it can recognise by shape, and
    /// documents the one it cannot: a relative path with a space, matching no
    /// `file_path` the caller passed. This asserts the anchoring covers that
    /// gap rather than depending on it, and it was run against a version
    /// without the anchoring, where it fails.
    ///
    /// HALF of that gap, and this test must not be read as covering the other.
    /// Anchoring makes the BRACKETED shape safe, which is the one this change
    /// introduces. A bare relative name still reaches the loose `contains`
    /// half, which is older than this change and untouched by it: measured on
    /// main, `connection reset by peer (while writing 404 note.txt)` comes out
    /// `PathNotFound`, NOT retryable, while the same failure with `[404]` or
    /// with `/srv/ok.txt` stays `Network` and retryable. So a connection reset
    /// stops being retried because of what a file is called.
    ///
    /// It is out of scope here for the reason stated on `mentions_status`:
    /// tightening the loose half is a separate question from letting the rules
    /// see the shape the system produces, and doing both in one diff would ask
    /// a reviewer two questions at once. It is tracked on its own.
    #[test]
    fn a_path_that_looks_like_a_status_does_not_decide_the_classification() {
        let raw = "Transfer failed: connection reset by peer (while writing [404] note.txt)";
        let info = classify_sync_error(raw, None);
        assert_ne!(info.kind, SyncErrorKind::PathNotFound, "{raw}");
        assert!(info.retryable, "a connection reset is retryable: {raw}");
    }

    /// Every one of the six status needles, on a shape a provider ACTUALLY
    /// produces, with the format string it comes from named beside it.
    ///
    /// This is the half of the change that could break in silence. The needles
    /// were loosened from `contains` to a set of measured positions, and if a
    /// real shape sits outside that set the classification quietly stops and
    /// the failure looks like a clean green: a permanent refusal starts being
    /// retried three times instead of being reported once.
    ///
    /// Each message below was built from a `format!` literal read out of
    /// `providers/`, not invented to satisfy the matcher. Each also avoids the
    /// TEXT keywords of its own branch, so what is being pinned is the needle
    /// and not a word: the 403 case says "forbidden" and never "permission
    /// denied", the 404 case never says "not found", the 530 case says "not
    /// logged in", which does not contain "login".
    #[test]
    fn each_status_needle_fires_on_a_shape_a_provider_really_produces() {
        // (message, format string it comes from, expected kind)
        let cases: &[(&str, &str, SyncErrorKind)] = &[
            (
                // providers/ftp.rs renders every classified failure this way.
                "Transfer failed: [552] 552 Requested file action aborted, exceeded allocation",
                "ftp.rs `{reply} (while {operation} {path})`",
                SyncErrorKind::QuotaExceeded,
            ),
            (
                // providers/kdrive.rs, drime_cloud.rs, internxt.rs, fourshared.rs,
                // zoho_workdrive.rs and pcloud.rs all use `... failed ({}): {}`.
                "Transfer failed: Upload failed (403): the account cannot write here",
                "kdrive.rs `Upload failed ({}): {}`",
                SyncErrorKind::PermissionDenied,
            ),
            (
                "Transfer failed: [550] Failed to open file.",
                "ftp.rs, bracketed render",
                SyncErrorKind::PermissionDenied,
            ),
            (
                // providers/jottacloud.rs `Download {} failed ({}): {}`.
                "Transfer failed: Download /a/b failed (404): the item is gone",
                "jottacloud.rs `Download {} failed ({}): {}`",
                SyncErrorKind::PathNotFound,
            ),
            (
                // providers/dropbox.rs `Invalid token (HTTP {})`.
                "Connection failed: Invalid token (HTTP 401)",
                "dropbox.rs `Invalid token (HTTP {})`",
                SyncErrorKind::Auth,
            ),
            (
                "Connection failed: [530] Not logged in.",
                "ftp.rs, bracketed render",
                SyncErrorKind::Auth,
            ),
            (
                // providers/cloudinary.rs, imagekit.rs, uploadcare.rs, filelu.rs
                // and yandex_disk.rs all use `HTTP {}: {}`.
                "Server error: HTTP 403: the account cannot write here",
                "cloudinary.rs `HTTP {}: {}`",
                SyncErrorKind::PermissionDenied,
            ),
            (
                // providers/s3.rs and webdav.rs, `... failed with status: {}`.
                "Transfer failed: Upload failed with status: 403",
                "s3.rs `Upload failed with status: {}`",
                SyncErrorKind::PermissionDenied,
            ),
            (
                // providers/box_provider.rs `Box API error {}: {}`.
                "Server error: Box API error 403: the account cannot write here",
                "box_provider.rs `Box API error {}: {}`",
                SyncErrorKind::PermissionDenied,
            ),
            (
                // providers/swift.rs `Upload failed: HTTP {status}`.
                "Transfer failed: Upload failed: HTTP 401",
                "swift.rs `Upload failed: HTTP {status}`",
                SyncErrorKind::Auth,
            ),
        ];
        for (message, shape, expected) in cases {
            let info = classify_sync_error(message, None);
            assert_eq!(
                info.kind, *expected,
                "the needle stopped seeing a shape that {shape} really produces: {message}",
            );
            assert!(
                !info.retryable,
                "these kinds are permanent and must not be retried: {message}",
            );
        }
    }

    /// The other half: a number that is not a status must not decide the retry.
    ///
    /// Every message here is built from a real `format!` literal too, and that
    /// is the point. `Uploadcare upload part {} failed ({}): {}` renders the
    /// PART NUMBER before the status, so part 403 of an upload that failed with
    /// a 500 used to classify as permission denied and permanent. The executors
    /// break on `!retryable`, so a transient 500 stopped being retried because
    /// of a part number.
    ///
    /// The direction is what makes this the worse half. A needle that stops
    /// matching costs two extra attempts on something permanent. A needle that
    /// matches a byte count costs the FILE.
    #[test]
    fn a_quantity_that_looks_like_a_status_does_not_decide_the_retry() {
        // (message, the shape it comes from)
        let cases: &[(&str, &str)] = &[
            (
                "Transfer failed: connection reset after 550 of 1024 bytes",
                "a byte count beside a reset",
            ),
            (
                "Transfer failed: Uploadcare upload part 403 failed (500): server busy",
                "uploadcare.rs `Uploadcare upload part {} failed ({}): {}`",
            ),
            (
                "Transfer failed: Yandex Disk chunk 404 failed (503): try again",
                "yandex_disk.rs `Yandex Disk chunk {} failed ({}): {}`",
            ),
            (
                "Transfer failed: Upload failed at byte 401: HTTP 500",
                "yandex_disk.rs `Upload failed at byte {}: HTTP {}`",
            ),
            (
                "Transfer failed: Box upload_part 530 failed (HTTP 500): server busy",
                "box_provider.rs `Box upload_part {} failed (HTTP {}): {}`",
            ),
            (
                "Transfer failed: Segment 552 upload failed: HTTP 500",
                "swift.rs `Segment {seq} upload failed: HTTP {}`",
            ),
        ];
        for (message, shape) in cases {
            let info = classify_sync_error(message, None);
            assert!(
                info.retryable,
                "a quantity was read as a status and the work was dropped: {message} ({shape})",
            );
        }
    }

    /// The gap the test above this one documented as still open: a file called
    /// `404 note.txt`, with no leading slash, is not a path `classification_text`
    /// can recognise, so it used to reach the loose `contains` half and turn a
    /// connection reset into `PathNotFound`, permanent. Measured on main before
    /// this change, and it is why that comment said the loose half was tracked
    /// on its own. It is closed here: `writing ` is not a position a provider
    /// renders a status in.
    #[test]
    fn a_bare_relative_name_that_opens_with_digits_is_not_a_status() {
        let raw = "Transfer failed: connection reset by peer (while writing 404 note.txt)";
        let info = classify_sync_error(raw, None);
        assert_ne!(info.kind, SyncErrorKind::PathNotFound, "{raw}");
        assert!(info.retryable, "a connection reset is retryable: {raw}");
    }

    #[test]
    fn a_folder_name_does_not_decide_the_classification() {
        // (loaded message, the same failure with no path, the path argument)
        let cases: &[(&str, &str, Option<&str>)] = &[
            // Branch 3, `quota`, above every transient branch: this is the one
            // that loses the retry outright.
            (
                "Transfer failed: connection reset (while uploading /srv/quota-reports/x.csv)",
                "Transfer failed: connection reset",
                Some("/srv/quota-reports/x.csv"),
            ),
            // Branch 9, `auth`, matching INSIDE `oauth`. It needs no folder
            // called "auth": `oauth`, `authors` and `authorized_keys` all do it.
            (
                "Transfer failed: connection reset (while uploading /srv/oauth/token.json)",
                "Transfer failed: connection reset",
                Some("/srv/oauth/token.json"),
            ),
            // Branch 9 again, this time swallowing a real 553 before it can
            // reach the branch that exists to catch it.
            (
                "Server error: 553 Can't open that file (while listing /srv/login)",
                "Server error: 553 Can't open that file",
                None,
            ),
            // Branch 10, `locked`. The mildest of the three: it added retries
            // rather than removing them, which is why it was the easiest to
            // dismiss and the least worth dismissing.
            (
                "Transfer failed: broken pipe (while uploading /var/locked/f.txt)",
                "Transfer failed: broken pipe",
                Some("/var/locked/f.txt"),
            ),
            // A path with a SPACE in it, which is the common case and the one
            // that survived the first version of the stripping: split on
            // whitespace it arrives as `/srv/my` and `quota/x.csv)`, and only
            // the first half looks like a path.
            (
                "Transfer failed: connection reset (while uploading /srv/My Quota/x.csv)",
                "Transfer failed: connection reset",
                Some("/srv/My Quota/x.csv"),
            ),
            // The path is not always at the end: only FTP composes with
            // `doing()`, and other providers put it wherever their sentence
            // needs it. The stripping is by token, so position does not matter.
            (
                "Cannot read /srv/quota-archive/x while syncing: connection reset",
                "Cannot read while syncing: connection reset",
                None,
            ),
            // A relative path has no shape to recognise, so the caller's own
            // `file_path` is what removes it.
            (
                "Transfer failed: connection reset (while uploading quota/report.csv)",
                "Transfer failed: connection reset",
                Some("quota/report.csv"),
            ),
        ];
        for (loaded, bare, path) in cases {
            let with = classify_sync_error(loaded, *path);
            let without = classify_sync_error(bare, None);
            assert_eq!(
                (format!("{:?}", with.kind), with.retryable),
                (format!("{:?}", without.kind), without.retryable),
                "the path changed the verdict for {loaded:?}"
            );
        }
    }

    /// The reasons still classify: the stripping did not take the words too.
    ///
    /// This is the other side of the boundary and it is the half that a fix
    /// like this gets wrong. `i/o error` contains a slash, so a rule phrased as
    /// "drop anything with a separator" would delete the reason along with the
    /// path and send those failures to `Unknown`, which is retryable, with
    /// every test above still green.
    /// Every message the reconnect path calls a dead session must be retryable
    /// here, and none of them may be filed as a disk error.
    ///
    /// The corpus is `SESSION_CLOSED_NEEDLES` itself, not a copy of it. A copy
    /// is what this test exists to prevent: the tree held four separate lists
    /// deciding whether a connection was gone, and they disagreed. "broken
    /// pipe" was in every one of them EXCEPT this taxonomy, where it sat under
    /// "Disk full or I/O error" and came out non-retryable, so the executors,
    /// which break on `!retryable`, refused to retry the most ordinary way a
    /// server drops a transfer. Deriving the corpus from the real list means a
    /// needle added there is checked here without anyone remembering to.
    #[test]
    fn a_closed_session_is_never_a_permanent_failure() {
        let needles = crate::providers::types::SESSION_CLOSED_NEEDLES;
        assert!(
            needles.len() >= 18,
            "read only {} needles: the list moved, or it was not read at all",
            needles.len()
        );

        let mut refused = Vec::new();
        let mut called_disk = Vec::new();
        for needle in needles {
            let info = classify_sync_error(needle, None);
            if matches!(info.kind, SyncErrorKind::DiskError) {
                called_disk.push(*needle);
            }
            if !info.retryable {
                refused.push((*needle, info.kind));
            }
        }
        assert!(
            refused.is_empty(),
            "{} of {} closed-session messages are classified as permanent, so a \
             transfer that hits one is abandoned without a retry: {refused:?}",
            refused.len(),
            needles.len()
        );
        assert!(
            called_disk.is_empty(),
            "a dropped connection is not a disk problem, but {called_disk:?} is \
             filed as one, which is also how it became non-retryable"
        );
    }

    #[test]
    fn stripping_paths_leaves_the_reasons_intact() {
        let cases: &[(&str, Option<&str>, SyncErrorKind, bool)] = &[
            // A real disk symptom, which names itself and survives the strip.
            (
                "Transfer failed: no space left on device (while uploading /home/a/b.txt)",
                Some("/home/a/b.txt"),
                SyncErrorKind::DiskError,
                false,
            ),
            // This row used to expect DiskError, and that expectation was the
            // defect written down: "i/o error" is the label a wrapper prints in
            // front of the real error, not a symptom of a disk. quick-xml, the
            // parser behind WebDAV, S3, Azure and Jottacloud, renders
            // "I/O error: {e}", so a socket dying mid-response was declared a
            // permanent disk failure and abandoned without a retry. Naming no
            // cause now means Unknown, which is retryable.
            (
                "Transfer failed: i/o error (while uploading /home/a/b.txt)",
                Some("/home/a/b.txt"),
                SyncErrorKind::Unknown,
                true,
            ),
            // And the case that motivated the change: the wrapper in front of a
            // dead socket must reach the transport branch, not the disk one.
            (
                "I/O error: Connection reset by peer (os error 104)",
                None,
                SyncErrorKind::Network,
                true,
            ),
            // The word still decides when it is the SERVER saying it.
            (
                "Quota exceeded: 552 Insufficient storage",
                Some("/home/a/b.txt"),
                SyncErrorKind::QuotaExceeded,
                false,
            ),
            (
                "Authentication failed: 530 Login incorrect",
                Some("/home/a/b.txt"),
                SyncErrorKind::Auth,
                false,
            ),
            // And a 553 behind a wrapper still reaches its own branch with a
            // path in the message.
            (
                "Transfer failed: 553 Could not create file (while uploading /srv/data/x)",
                Some("/srv/data/x"),
                SyncErrorKind::Unknown,
                false,
            ),
        ];
        for (message, path, kind, retryable) in cases {
            let got = classify_sync_error(message, *path);
            assert_eq!(
                (format!("{:?}", got.kind), got.retryable),
                (format!("{kind:?}"), *retryable),
                "{message:?} classified wrongly"
            );
        }
    }

    #[test]
    fn a_bare_553_is_permanent_even_when_the_text_says_nothing_else() {
        let err = classify_sync_error("553 Could not create file", None);
        assert!(
            !err.retryable,
            "a 553 is a permanent negative reply and must not be retried"
        );
    }

    /// A 553 that also names a missing path keeps the more precise kind: the
    /// branch above it answers first, and the 553 rule does not overwrite it.
    #[test]
    fn a_553_that_names_a_missing_path_stays_a_missing_path() {
        let err = classify_sync_error("553 Can't open that file: No such file or directory", None);
        assert!(!err.retryable);
        assert_eq!(err.kind, SyncErrorKind::PathNotFound);
    }

    /// The digits must be a status, not a coincidence.
    ///
    /// An earlier version of this test used only "stalled after 553 bytes",
    /// with no colon, and passed while the rule still matched "stalled: 553
    /// bytes". A boundary test that checks one side of the boundary is not a
    /// boundary test.
    #[test]
    fn digits_inside_a_sentence_are_not_a_status_code() {
        for prose in [
            "upload stalled after 553 bytes",
            "upload stalled: 553 bytes",
            "short read: 553 bytes remaining",
            "retry budget: 553 attempts",
        ] {
            let err = classify_sync_error(prose, None);
            assert!(
                err.retryable,
                "{prose}: this is a count, not a reply code, and the failure may be transient"
            );
        }
    }

    /// And the wrapped forms that ARE a reply code must still be caught, for
    /// every label the provider error type can put in front of them.
    #[test]
    fn a_status_behind_one_of_our_own_labels_is_still_a_status() {
        for wrapped in [
            "553 Could not create file",
            "Transfer failed: 553 Could not create file",
            "Server error: 553 Could not create file",
            "Path not found: 553 Can't open that file",
        ] {
            let err = classify_sync_error(wrapped, None);
            assert!(!err.retryable, "{wrapped}: this is a permanent reply");
        }
    }

    /// The rule names 553 and not "every 5xx" on purpose: this classifier
    /// serves every provider, and an HTTP 5xx is the retryable case. Making
    /// them permanent would remove retry exactly where it belongs.
    #[test]
    fn http_server_errors_stay_retryable() {
        for raw in [
            "500 Internal Server Error",
            "502 Bad Gateway",
            "503 Service Unavailable",
        ] {
            let err = classify_sync_error(raw, None);
            assert!(
                err.retryable,
                "{raw} is transient and must keep its retries"
            );
        }
    }

    #[test]
    fn test_classify_sync_error_rate_limit() {
        let err = classify_sync_error("429 Too Many Requests", None);
        assert_eq!(err.kind, SyncErrorKind::RateLimit);
        assert!(err.retryable);
    }

    #[test]
    fn test_classify_sync_error_auth() {
        let err = classify_sync_error("530 Login authentication failed", None);
        assert_eq!(err.kind, SyncErrorKind::Auth);
        assert!(!err.retryable);
    }

    #[test]
    fn test_retry_policy_delay() {
        let policy = RetryPolicy::default();
        assert_eq!(policy.delay_for_attempt(1), 500);
        assert_eq!(policy.delay_for_attempt(2), 1000);
        assert_eq!(policy.delay_for_attempt(3), 2000);
    }

    #[test]
    fn test_retry_policy_max_cap() {
        let policy = RetryPolicy {
            max_retries: 10,
            base_delay_ms: 1000,
            max_delay_ms: 5000,
            timeout_ms: 60_000,
            backoff_multiplier: 3.0,
        };
        // 1000 * 3^4 = 81000, capped at 5000
        assert_eq!(policy.delay_for_attempt(5), 5000);
    }

    #[test]
    fn test_verify_local_file_missing() {
        let result = verify_local_file(
            "/nonexistent/path/file.txt",
            100,
            None,
            &VerifyPolicy::SizeOnly,
            None,
        );
        assert!(!result.passed);
        assert!(!result.size_match);
    }

    #[test]
    fn journal_resume_policy_round_trips_and_legacy_is_unknown() {
        let mut journal = SyncJournal::new(
            "/local".into(),
            "/remote".into(),
            CompareDirection::Bidirectional,
            RetryPolicy::default(),
            VerifyPolicy::default(),
        );
        journal.resume_safe = Some(false);
        journal.backup_dir = Some(".versions".into());
        journal.backup_stamp = Some("20261111T140000Z".into());
        journal.ec_enabled = Some(true);
        journal.ec_pct = Some(12);
        journal.ec_max_file_size = Some(1024);
        journal.remote_dirs = Some(vec!["empty".into()]);
        journal.local_dirs = Some(vec!["local-empty".into()]);
        journal.entries.push(SyncJournalEntry {
            intent_token: None,
            recovery_fence_tokens: Vec::new(),
            baseline_key: None,
            source_path: None,
            relative_path: "one".into(),
            overwrites_existing: Some(true),
            archive_state: Some("archived".into()),
            archive_receipt: Some("/remote/.versions/20261111T140000Z/one".into()),
            source_size: Some(42),
            source_mtime: Some("2026-11-11T00:00:00Z".into()),
            source_sha256: Some("abc".into()),
            action: "upload".into(),
            status: JournalEntryStatus::InProgress,
            attempts: 0,
            last_error: None,
            verified: None,
            bytes_transferred: 0,
            ec_status: None,
            local_size: None,
            local_modified: None,
            uploaded_at: None,
            seen_destination: None,
        });
        let mut value = serde_json::to_value(&journal).unwrap();
        assert_eq!(value["resume_safe"], false);
        let loaded: SyncJournal = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(loaded.resume_safe, Some(false));
        assert_eq!(loaded.backup_dir.as_deref(), Some(".versions"));
        assert_eq!(loaded.ec_enabled, Some(true));
        assert_eq!(loaded.ec_pct, Some(12));
        assert_eq!(loaded.ec_max_file_size, Some(1024));
        assert_eq!(loaded.remote_dirs, Some(vec!["empty".into()]));
        assert_eq!(loaded.local_dirs, Some(vec!["local-empty".into()]));
        assert_eq!(loaded.entries[0].source_size, Some(42));
        assert_eq!(
            loaded.entries[0].source_mtime.as_deref(),
            Some("2026-11-11T00:00:00Z")
        );
        assert_eq!(loaded.entries[0].source_sha256.as_deref(), Some("abc"));
        assert_eq!(loaded.entries[0].overwrites_existing, Some(true));
        assert_eq!(loaded.entries[0].archive_state.as_deref(), Some("archived"));
        assert!(loaded.entries[0].archive_receipt.is_some());
        value.as_object_mut().unwrap().remove("resume_safe");
        let legacy: SyncJournal = serde_json::from_value(value).unwrap();
        assert_eq!(legacy.resume_safe, None);
    }

    /// What the comparison left out comes back from the disk, and a journal
    /// signed before that field stays as it was: read, checked and written
    /// again, it carries no trace of it and its signature holds.
    #[test]
    fn a_journal_keeps_what_was_left_out_and_an_older_signature_still_holds() {
        let dir = tempfile::tempdir().unwrap();
        let holds = || {
            let key = journal_signing_key_in(dir.path(), "/local", "/remote").unwrap();
            verify_journal_signature_in(dir.path(), "/local", "/remote", &key).unwrap()
        };
        let load = || {
            load_sync_journal_in(dir.path(), "/local", "/remote")
                .unwrap()
                .unwrap()
        };
        let path = dir.path().join(journal_filename("/local", "/remote"));
        let mut older = serde_json::to_value(SyncJournal::new(
            "/local".into(),
            "/remote".into(),
            CompareDirection::Bidirectional,
            RetryPolicy::default(),
            VerifyPolicy::default(),
        ))
        .unwrap();
        assert!(older.as_object_mut().unwrap().remove("left_out").is_none());
        save_sync_journal_in(dir.path(), &serde_json::from_value(older).unwrap()).unwrap();
        for written in ["once", "again"] {
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(!text.contains("left_out"), "{written}: {text}");
            assert_eq!(serde_json::to_string(&load()).unwrap(), text, "{written}");
            assert!(holds(), "{written}");
            assert_eq!(load().left_out, None, "{written}");
            save_sync_journal_in(dir.path(), &load()).unwrap();
        }

        let mut journal = load();
        journal.left_out = Some(vec!["album/link".into(), "photos".into()]);
        for _ in 0..2 {
            save_sync_journal_in(dir.path(), &journal).unwrap();
            assert!(holds());
            journal = load();
            assert_eq!(
                journal.left_out.as_deref().unwrap(),
                ["album/link", "photos"]
            );
        }
    }

    /// The journal keeps what the comparison saw as the page sends it, "no
    /// file" apart from "not known". One written before that field reads, has
    /// entries to resume, and is written back, so signed, as it was.
    #[test]
    fn a_journal_keeps_what_the_comparison_saw_and_an_older_one_still_reads() {
        use crate::providers::seen_local::{Compared, SeenLocal};
        let mut journal = SyncJournal::new(
            "/local".into(),
            "/remote".into(),
            CompareDirection::Bidirectional,
            RetryPolicy::default(),
            VerifyPolicy::default(),
        );
        let entry = serde_json::json!({
            "relative_path": "a.txt", "action": "download", "status": "pending", "attempts": 0,
            "last_error": null, "verified": null, "bytes_transferred": 0,
        });
        let mut with_file = entry.clone();
        with_file["seen_destination"] =
            serde_json::json!({ "size": 3, "modifiedMs": 1500, "serverNewer": true });
        let mut respelled = with_file.clone();
        respelled["seen_destination"]["foundAs"] = "A.txt".into();
        let mut with_none = entry.clone();
        with_none["seen_destination"] = serde_json::json!({ "size": null, "modifiedMs": null });
        for value in [&with_file, &with_none, &entry, &respelled] {
            journal
                .entries
                .push(serde_json::from_value(value.clone()).unwrap());
        }
        let text = serde_json::to_string(&journal).unwrap();
        let read: SyncJournal = serde_json::from_str(&text).unwrap();
        let seen: Vec<Option<Compared>> = read
            .entries
            .iter()
            .map(|entry| entry.seen_destination.clone().map(Compared::from))
            .collect();
        let file = SeenLocal::File {
            size: 3,
            modified_ms: Some(1500),
        };
        let expected: [Option<Compared>; 3] = [
            Some(Compared::from(file).taken_as_newer(true)),
            Some(SeenLocal::Absent.into()),
            None,
        ];
        assert_eq!(seen[..3], expected, "{text}");
        assert_eq!(serde_json::to_value(&read.entries[0]).unwrap(), with_file);
        assert_eq!(serde_json::to_value(&read.entries[3]).unwrap(), respelled);

        journal.entries.pop();
        journal.entries.drain(..2);
        let older = serde_json::to_string(&journal).unwrap();
        assert!(!older.contains("seen_destination"), "{older}");
        let read: SyncJournal = serde_json::from_str(&older).unwrap();
        assert!(read.has_resumable_entries());
        assert_eq!(
            sign_journal(&read, b"test-secret").unwrap(),
            sign_journal(&journal, b"test-secret").unwrap()
        );
    }

    #[test]
    fn test_journal_has_resumable() {
        let mut journal = SyncJournal::new(
            "/local".to_string(),
            "/remote".to_string(),
            CompareDirection::Bidirectional,
            RetryPolicy::default(),
            VerifyPolicy::default(),
        );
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
            relative_path: "file.txt".to_string(),
            action: "upload".to_string(),
            status: JournalEntryStatus::Pending,
            attempts: 0,
            last_error: None,
            verified: None,
            bytes_transferred: 0,
            ec_status: None,
            local_size: None,
            local_modified: None,
            uploaded_at: None,
            seen_destination: None,
        });
        assert!(journal.has_resumable_entries());
        let old_wire = serde_json::to_string(&journal).unwrap();
        assert!(!old_wire.contains("baseline_key"));
        let mut restored: SyncJournal = serde_json::from_str(&old_wire).unwrap();
        assert_eq!(serde_json::to_string(&restored).unwrap(), old_wire);
        let old_signature = sign_journal(&restored, b"test-secret").unwrap();
        restored.entries[0].baseline_key = Some("café.txt".into());
        assert_ne!(
            sign_journal(&restored, b"test-secret").unwrap(),
            old_signature
        );
        let new_wire = serde_json::to_string(&restored).unwrap();
        let restored: SyncJournal = serde_json::from_str(&new_wire).unwrap();
        assert_eq!(
            restored.entries[0].baseline_key.as_deref(),
            Some("café.txt")
        );

        // An acknowledged payload may still need verification/sidecar work.
        journal.entries[0].status = JournalEntryStatus::Transferred;
        assert!(journal.has_resumable_entries());

        // Mark as completed
        journal.entries[0].status = JournalEntryStatus::Completed;
        assert!(!journal.has_resumable_entries());
    }

    #[test]
    fn test_journal_count_by_status() {
        let mut journal = SyncJournal::new(
            "/a".to_string(),
            "/b".to_string(),
            CompareDirection::LocalToRemote,
            RetryPolicy::default(),
            VerifyPolicy::default(),
        );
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
            relative_path: "a.txt".to_string(),
            action: "upload".to_string(),
            status: JournalEntryStatus::Completed,
            attempts: 1,
            last_error: None,
            verified: Some(true),
            bytes_transferred: 1024,
            ec_status: None,
            local_size: None,
            local_modified: None,
            uploaded_at: None,
            seen_destination: None,
        });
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
            relative_path: "b.txt".to_string(),
            action: "upload".to_string(),
            status: JournalEntryStatus::Failed,
            attempts: 3,
            last_error: None,
            verified: None,
            bytes_transferred: 0,
            ec_status: None,
            local_size: None,
            local_modified: None,
            uploaded_at: None,
            seen_destination: None,
        });
        assert_eq!(journal.count_by_status(&JournalEntryStatus::Completed), 1);
        assert_eq!(journal.count_by_status(&JournalEntryStatus::Failed), 1);
        assert_eq!(journal.count_by_status(&JournalEntryStatus::Pending), 0);
    }

    #[test]
    fn test_path_pair_serialization() {
        let pair = PathPair {
            id: "test-1".to_string(),
            name: "Documents".to_string(),
            local_path: PathBuf::from("/home/user/docs"),
            remote_path: "/remote/docs".to_string(),
            enabled: true,
            exclude_overrides: vec!["*.tmp".to_string()],
        };
        let json = serde_json::to_string(&pair).unwrap();
        let deserialized: PathPair = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.id, "test-1");
        assert!(deserialized.enabled);
        assert_eq!(deserialized.exclude_overrides.len(), 1);
    }

    #[test]
    fn test_multi_path_config_default() {
        let config = MultiPathConfig::default();
        assert!(config.pairs.is_empty());
        assert!(!config.parallel_pairs);
    }

    #[test]
    fn test_portable_path_home() {
        if let Some(home) = dirs::home_dir() {
            let abs = format!("{}/projects/test", home.to_string_lossy());
            let portable = portable_path(&abs);
            assert!(
                portable.starts_with("$HOME")
                    || portable.starts_with("$DOCUMENTS")
                    || portable.starts_with("$DESKTOP")
            );
        }
    }

    #[test]
    fn test_portable_path_no_match() {
        let abs = "/tmp/random/path";
        let portable = portable_path(abs);
        assert_eq!(portable, abs);
    }

    /// G111: a version 1 index written on Windows keys its entries with the
    /// native separator, while the scanner now emits `/`. Loading it has to
    /// rewrite the keys, or the first cycle after the upgrade finds no baseline
    /// for any nested file and reads a whole synced tree as new.
    ///
    /// `MAIN_SEPARATOR` in the fixture makes this assert the real thing on
    /// Windows and stay true (trivially) on Unix, where the legacy shape and the
    /// normalized one are the same string.
    #[test]
    fn a_legacy_index_gets_its_keys_normalized_on_read() {
        let mut index = SyncIndex {
            profile_id: None,
            version: 1,
            last_sync: Utc::now(),
            local_path: "/local".to_string(),
            remote_path: "/remote".to_string(),
            files: HashMap::new(),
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
        index.files.insert(
            format!("sub{}b.txt", std::path::MAIN_SEPARATOR),
            SyncIndexEntry {
                size: 1,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );

        migrate_sync_index(&mut index);

        assert_eq!(index.version, SYNC_INDEX_VERSION);
        assert!(
            index.files.contains_key("sub/b.txt"),
            "keys must be rewritten to the `/` form, got {:?}",
            index.files.keys().collect::<Vec<_>>()
        );
        assert_eq!(index.files.len(), 1, "migration must not duplicate entries");
    }

    /// A legacy index holding a baseline under both spellings of one file, as
    /// the pre-fix comparison left it. Windows-only by nature: where
    /// `MAIN_SEPARATOR` is `/` the two spellings are the same string, so the
    /// collision cannot be built at all.
    #[cfg(windows)]
    fn legacy_index_with_both_spellings() -> SyncIndex {
        let mut index = SyncIndex {
            profile_id: None,
            version: 1,
            last_sync: Utc::now(),
            local_path: "/local".to_string(),
            remote_path: "/remote".to_string(),
            files: HashMap::new(),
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
        // Sizes differ so "which one survived" is observable.
        index.files.insert(
            "sub\\b.txt".to_string(),
            SyncIndexEntry {
                size: 11,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        index.files.insert(
            "sub/b.txt".to_string(),
            SyncIndexEntry {
                size: 22,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        index
    }

    /// On a collision the key survives, carrying the entry that was already
    /// spelled with `/` (the one recorded from the remote listing), whatever
    /// order the map yields the two in.
    #[test]
    #[cfg(windows)]
    fn a_legacy_collision_keeps_the_entry_already_spelled_with_a_slash() {
        let mut index = legacy_index_with_both_spellings();

        migrate_sync_index(&mut index);

        assert_eq!(index.version, SYNC_INDEX_VERSION);
        assert_eq!(index.files.len(), 1, "one key per path: {:?}", index.files);
        assert_eq!(
            index.files.get("sub/b.txt").map(|e| e.size),
            Some(22),
            "the `/` entry must win: {:?}",
            index.files
        );
    }

    /// Why the key has to survive a collision. Identical files never reach the
    /// comparisons, so nothing rebuilds a dropped baseline while the file stays
    /// unchanged; when it is then deleted on one side, the missing baseline
    /// makes the survivor read as new and the delete is undone by a copy. With
    /// the key kept, the same deletion propagates.
    #[test]
    #[cfg(windows)]
    fn a_file_deleted_after_a_colliding_migration_is_still_propagated() {
        let mut index = legacy_index_with_both_spellings();
        migrate_sync_index(&mut index);

        // Deleted locally, still on the remote.
        let remote_files = HashMap::from([(
            "sub/b.txt".to_string(),
            FileInfo {
                name: "b.txt".to_string(),
                path: "/remote/sub/b.txt".to_string(),
                size: 22,
                modified: None,
                is_dir: false,
                checksum: None,
                checksum_alg: None,
            },
        )]);
        let comparisons = build_comparison_results_with_index(
            HashMap::new(),
            remote_files,
            &CompareOptions::default(),
            Some(&index),
        );

        let c = comparisons
            .iter()
            .find(|c| c.relative_path == "sub/b.txt")
            .expect("the surviving remote copy must be compared");
        assert!(c.previously_synced, "the baseline must survive migration");
        assert_eq!(
            decide_sync_action(
                &c.status,
                &CompareDirection::Bidirectional,
                c.previously_synced,
                false
            ),
            SyncAction::DeleteRemote,
            "a local delete must propagate, not be undone by a download"
        );
    }

    /// The case a rewritten key exists to survive: on a Unix server the
    /// pre-fix cycles synced a nested file as a remote object literally named
    /// `sub\b.txt`, so the version 1 index holds that one key and nothing ever
    /// stood at `sub/b.txt` on the remote. After the rewrite the real local
    /// file is local-only; trusting the key would read that as a remote
    /// delete and remove the user's file. It must be uploaded instead (and,
    /// in a receive-only mirror, left alone), while the key stays in the
    /// index.
    #[test]
    #[cfg(windows)]
    fn a_rewritten_key_does_not_turn_the_file_it_now_names_into_a_delete() {
        let mut index = SyncIndex {
            profile_id: None,
            version: 1,
            last_sync: Utc::now(),
            local_path: "/local".to_string(),
            remote_path: "/remote".to_string(),
            files: HashMap::new(),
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
        index.files.insert(
            "sub\\b.txt".to_string(),
            SyncIndexEntry {
                size: 7,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        migrate_sync_index(&mut index);
        assert!(
            index.files.contains_key("sub/b.txt"),
            "the key stays, so an identical file keeps its baseline"
        );

        let local_files = HashMap::from([(
            "sub/b.txt".to_string(),
            FileInfo {
                name: "b.txt".to_string(),
                path: "C:\\local\\sub\\b.txt".to_string(),
                size: 7,
                modified: None,
                is_dir: false,
                checksum: None,
                checksum_alg: None,
            },
        )]);
        let comparisons = build_comparison_results_with_index(
            local_files,
            HashMap::new(),
            &CompareOptions::default(),
            Some(&index),
        );
        let c = comparisons
            .iter()
            .find(|c| c.relative_path == "sub/b.txt")
            .expect("the local file must be compared");
        assert!(
            !c.previously_synced,
            "a rewritten key is not evidence the file was synced at this path"
        );
        assert_eq!(
            decide_sync_action(
                &c.status,
                &CompareDirection::Bidirectional,
                c.previously_synced,
                false
            ),
            SyncAction::Upload
        );
        assert_eq!(
            decide_sync_action(
                &c.status,
                &CompareDirection::RemoteToLocal,
                c.previously_synced,
                false
            ),
            SyncAction::Skip
        );
    }

    /// The distrust lasts until the index is saved at the current version and
    /// no longer: the mark is never written, so a reloaded index trusts its
    /// keys like any other.
    #[test]
    #[cfg(windows)]
    fn the_unverified_mark_does_not_outlive_a_save() {
        let mut index = SyncIndex {
            profile_id: None,
            version: 1,
            last_sync: Utc::now(),
            local_path: "/local".to_string(),
            remote_path: "/remote".to_string(),
            files: HashMap::new(),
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
        index.files.insert(
            "sub\\b.txt".to_string(),
            SyncIndexEntry {
                size: 7,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        migrate_sync_index(&mut index);
        assert!(index.unverified_keys.contains("sub/b.txt"));

        let json = serde_json::to_string(&index).expect("serialize");
        let mut reloaded: SyncIndex = serde_json::from_str(&json).expect("parse");
        migrate_sync_index(&mut reloaded);
        assert!(
            reloaded.unverified_keys.is_empty(),
            "a saved index must come back trusted: {:?}",
            reloaded.unverified_keys
        );
        assert!(reloaded.files.contains_key("sub/b.txt"));
    }

    /// A key the version 2 migration rewrote is not trusted as a baseline, but
    /// it has no interrupted writer behind it: when both sides hold the same
    /// file at `sub/b.txt` the pair converges on its own metadata. Only a
    /// pending intent, or fence storage that could not be read, holds the same
    /// equal pair as a conflict.
    #[test]
    fn a_migrated_key_converges_on_an_equal_pair_and_a_pending_intent_still_conflicts() {
        let mut index = SyncIndex {
            profile_id: None,
            version: 1,
            last_sync: Utc::now(),
            local_path: "/local".to_string(),
            remote_path: "/remote".to_string(),
            files: HashMap::new(),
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
        index.files.insert(
            format!("sub{}b.txt", std::path::MAIN_SEPARATOR),
            SyncIndexEntry {
                size: 3,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        migrate_sync_index(&mut index);
        assert!(index.files.contains_key("sub/b.txt"));
        // The rewrite only happens where `\` is the separator. Elsewhere the
        // v1 key is already `sub/b.txt`, so the mark the Windows migration
        // leaves is set by hand to compare the same state on every platform.
        #[cfg(windows)]
        assert!(index.unverified_keys.contains("sub/b.txt"));
        #[cfg(not(windows))]
        index.unverified_keys.insert("sub/b.txt".to_string());
        assert!(index.pending_recovery_keys.is_empty());

        let file = mk_file_info(
            "b.txt",
            7,
            Some(DateTime::<Utc>::from_timestamp(1_750_000_003, 0).unwrap()),
        );
        let classify = |index: &SyncIndex| {
            classify_with_summary(
                HashMap::from([("sub/b.txt".to_string(), file.clone())]),
                HashMap::from([("sub/b.txt".to_string(), file.clone())]),
                &CompareOptions::default(),
                Some(index),
            )
        };
        let report = classify(&index);
        assert!(report.differences.is_empty(), "{:?}", report.differences);
        assert_eq!(report.summary.identical_count, 1);

        // The same equal pair under an interrupted intent stays visible.
        let mut fenced = index.clone();
        fence_index(
            &mut fenced,
            &HashMap::from([("sub/b.txt".to_string(), "token".to_string())]),
        );
        assert!(fenced.pending_recovery_keys.contains("sub/b.txt"));
        let report = classify(&fenced);
        assert_eq!(report.differences.len(), 1);
        assert_eq!(report.differences[0].status, SyncStatus::Conflict);
        assert!(report.differences[0]
            .sync_reason
            .starts_with("Interrupted sync"));
        assert_eq!(report.summary.identical_count, 0);

        // Unreadable fence storage cannot say which paths are pending: every
        // baseline is held the same way.
        let mut unreadable = index.clone();
        apply_intent_fences(&mut unreadable, false, || Err("database busy".into())).unwrap();
        assert!(unreadable.pending_recovery_keys.contains("sub/b.txt"));
        let report = classify(&unreadable);
        assert_eq!(report.differences.len(), 1);
        assert_eq!(report.differences[0].status, SyncStatus::Conflict);

        // A caller that vouches for the key again releases the pair.
        fenced.unverified_keys.remove("sub/b.txt");
        assert!(classify(&fenced).differences.is_empty());
    }

    /// The classifier behind `classify_transfer_error` and the executors'
    /// retry logs returns its message over IPC. A credential a provider put in
    /// its error is masked there; the kind and the retry answer are the ones
    /// of the raw text.
    #[test]
    fn a_classified_error_message_carries_no_provider_credential() {
        for (raw, secrets, kind, retryable) in [
            (
                "Authentication failed: Authorization: Bearer ya29.A0AfH6SMBx-owner-token-0123456789",
                &["ya29.A0AfH6SMBx-owner-token-0123456789"][..],
                SyncErrorKind::Auth,
                false,
            ),
            (
                "552 Insufficient storage space (sent Bearer abcdefgh12345678XYZ)",
                &["abcdefgh12345678XYZ"][..],
                SyncErrorKind::QuotaExceeded,
                false,
            ),
            (
                "Operation timed out: GET https://api.example.test/v1/files?access_token=AT-live-123456&refresh_token=RT-live-654321",
                &["AT-live-123456", "RT-live-654321"][..],
                SyncErrorKind::Timeout,
                true,
            ),
            (
                "Connection refused: https://alice:hunter2-pw@dav.example.test/remote.php/webdav",
                &["hunter2-pw"][..],
                SyncErrorKind::Network,
                true,
            ),
        ] {
            let info = classify_sync_error(raw, Some("/srv/data/report.csv"));
            assert_eq!(info.kind, kind, "{raw}");
            assert_eq!(info.retryable, retryable, "{raw}");
            for secret in secrets {
                assert!(!info.message.contains(secret), "{}", info.message);
            }
            let over_ipc = serde_json::to_string(&info).unwrap();
            for secret in secrets {
                assert!(!over_ipc.contains(secret), "{over_ipc}");
            }
        }
        // An error with nothing to mask reads as it did.
        let plain = classify_sync_error("553 Could not create file", None);
        assert_eq!(plain.message, "553 Could not create file");
    }

    /// The migration is a one-way step, not something that runs on every read:
    /// an index already at the current version comes back untouched.
    #[test]
    fn migration_leaves_a_current_index_alone() {
        let mut index = SyncIndex {
            profile_id: None,
            version: SYNC_INDEX_VERSION,
            last_sync: Utc::now(),
            local_path: "/local".to_string(),
            remote_path: "/remote".to_string(),
            files: HashMap::new(),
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
        // A key that a rewrite would change, so "untouched" is observable.
        index.files.insert(
            "keep\\this".to_string(),
            SyncIndexEntry {
                size: 1,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );

        migrate_sync_index(&mut index);

        assert!(
            index.files.contains_key("keep\\this"),
            "a current index must not be rewritten"
        );
    }

    #[test]
    fn test_sync_snapshot_creation() {
        let mut index = SyncIndex {
            profile_id: None,
            version: 1,
            last_sync: Utc::now(),
            local_path: "/local".to_string(),
            remote_path: "/remote".to_string(),
            files: HashMap::new(),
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
        index.files.insert(
            "file.txt".to_string(),
            SyncIndexEntry {
                size: 1024,
                modified: Some(Utc::now()),
                is_dir: false,
                uploaded_at: None,
            },
        );

        let snapshot = create_sync_snapshot("/local", "/remote", &index);
        assert_eq!(snapshot.files.len(), 1);
        assert!(snapshot.files.contains_key("file.txt"));
        assert_eq!(snapshot.files["file.txt"].size, 1024);
        assert!(!snapshot.id.is_empty());
    }

    #[test]
    fn test_sync_template_export() {
        let profile = SyncProfile::mirror();
        let template = export_sync_template(
            "Test Template",
            "A test",
            &profile,
            "/home/user/docs",
            "/remote/docs",
            &["*.tmp".to_string()],
            None,
        )
        .unwrap();
        assert_eq!(template.schema_version, 1);
        assert_eq!(template.name, "Test Template");
        assert_eq!(template.path_patterns.len(), 1);
        assert!(template.schedule.is_none());
        assert!(template.created_by.contains("AeroFTP"));
        assert_eq!(template.profile.verify_policy, Some(profile.verify_policy));
        assert!(template.profile.canary.is_none());
    }

    /// Streams and compression are exported neutral whatever the preset
    /// holds: no run reads them, so a template must not promise them.
    #[test]
    fn test_sync_template_export_writes_neutral_tuning() {
        let mut profile = SyncProfile::mirror();
        profile.parallel_streams = 6;
        profile.compression_mode = crate::transfer_pool::CompressionMode::On;
        let template =
            export_sync_template("T", "", &profile, "/tmp/a", "/remote/a", &[], None).unwrap();
        assert_eq!(template.profile.parallel_streams, 1);
        assert_eq!(
            template.profile.compression_mode,
            crate::transfer_pool::CompressionMode::Off
        );
    }

    /// A template written by AeroFTP 4.2.0 (Mirror, Plan in Turbo: 3 streams,
    /// compression on, full checksum) still reads. The fixture is the output
    /// of 4.2.0's own export path: `export_sync_template` of this tree, whose
    /// code was identical to the v4.2.0 tag, then the v4.2.0 frontend overlay
    /// taken from the tag.
    #[test]
    fn test_a_4_2_0_template_still_reads() {
        let template: SyncTemplate = serde_json::from_str(include_str!(
            "../tests/fixtures/aerosync/mirror-turbo-4.2.0.aerosync"
        ))
        .expect("a 4.2.0 export must still deserialize");
        assert_eq!(template.schema_version, 1);
        assert_eq!(template.created_by, "AeroFTP v4.2.0");
        assert_eq!(template.profile.parallel_streams, 3);
        assert_eq!(
            template.profile.compression_mode,
            crate::transfer_pool::CompressionMode::On
        );
        assert_eq!(template.profile.verify_policy, Some(VerifyPolicy::Full));
        assert_eq!(template.exclude_patterns, vec!["*.tmp", "cache/"]);
    }

    #[test]
    fn template_serde_keeps_verify_policy_and_canary() {
        let profile = SyncProfile::mirror();
        let mut template =
            export_sync_template("Knobs", "", &profile, "/tmp/a", "/remote/a", &[], None).unwrap();
        template.profile.verify_policy = Some(VerifyPolicy::Full);
        template.profile.canary = Some(CanaryConfig {
            percent: 15,
            selection: "newest".to_string(),
        });
        let json = serde_json::to_string(&template).unwrap();
        assert!(json.contains("\"verify_policy\":\"full\""));
        assert!(json.contains("\"percent\":15"));
        let back: SyncTemplate = serde_json::from_str(&json).unwrap();
        assert_eq!(back.profile.verify_policy, Some(VerifyPolicy::Full));
        let canary = back.profile.canary.expect("canary must survive import");
        assert_eq!(canary.percent, 15);
        assert_eq!(canary.selection, "newest");
    }

    #[test]
    fn template_serde_keeps_the_full_plan_options() {
        let profile = SyncProfile::mirror();
        let mut template =
            export_sync_template("Update", "", &profile, "/tmp/a", "/remote/a", &[], None).unwrap();
        template.profile.mode = Some(SyncTemplateMode::Update);
        template.profile.direction = CompareDirection::RemoteToLocal;
        template.profile.delete_orphans = false;
        template.profile.conflict_mode = Some(SyncTemplateConflictMode::Newer);
        template.profile.versioned_backup = Some(SyncTemplateVersionedBackup {
            enabled: true,
            backup_dir: "history/versions".to_string(),
        });
        template.profile.speed_mode = Some(SyncTemplateSpeedMode::Turbo);
        template.profile.transfer_budget_mb = Some(64);
        template.profile.error_correction = Some(SyncTemplateErrorCorrection {
            enabled: true,
            pct: 25,
        });

        let json = serde_json::to_string(&template).unwrap();
        assert!(json.contains("\"mode\":\"update\""));
        assert!(json.contains("\"conflict_mode\":\"newer\""));
        assert!(json.contains("\"speed_mode\":\"turbo\""));
        let back: SyncTemplate = serde_json::from_str(&json).unwrap();
        assert_eq!(back.profile.mode, Some(SyncTemplateMode::Update));
        assert_eq!(back.profile.direction, CompareDirection::RemoteToLocal);
        assert!(!back.profile.delete_orphans);
        assert_eq!(
            back.profile.conflict_mode,
            Some(SyncTemplateConflictMode::Newer)
        );
        assert_eq!(
            back.profile.versioned_backup,
            template.profile.versioned_backup
        );
        assert_eq!(back.profile.speed_mode, Some(SyncTemplateSpeedMode::Turbo));
        assert_eq!(back.profile.transfer_budget_mb, Some(64));
        assert_eq!(
            back.profile.error_correction,
            template.profile.error_correction
        );
    }

    #[test]
    fn a_4_2_4_template_keeps_its_legacy_defaults() {
        let template: SyncTemplate = serde_json::from_str(include_str!(
            "../tests/fixtures/aerosync/mirror-4.2.4.aerosync"
        ))
        .expect("a 4.2.4 export must still deserialize");
        assert_eq!(template.created_by, "AeroFTP v4.2.4");
        assert_eq!(template.profile.mode, None);
        assert_eq!(template.profile.conflict_mode, None);
        assert_eq!(template.profile.versioned_backup, None);
        assert_eq!(template.profile.speed_mode, None);
        assert_eq!(template.profile.transfer_budget_mb, None);
        assert_eq!(template.profile.error_correction, None);
    }

    #[test]
    fn template_import_rejects_an_unknown_mode() {
        let invalid = include_str!("../tests/fixtures/aerosync/mirror-4.2.4.aerosync").replace(
            "\"profile\": {",
            "\"profile\": {\n    \"mode\": \"sideways\",",
        );
        assert!(serde_json::from_str::<SyncTemplate>(&invalid).is_err());
    }

    #[test]
    fn test_parse_sync_tree_direction_accepts_common_aliases() {
        assert_eq!(SyncDirection::parse("upload"), Some(SyncDirection::Upload));
        assert_eq!(SyncDirection::parse("push"), Some(SyncDirection::Upload));
        assert_eq!(SyncDirection::parse("pull"), Some(SyncDirection::Download));
        assert_eq!(SyncDirection::parse("both"), Some(SyncDirection::Both));
        assert_eq!(SyncDirection::parse("wat"), None);
    }

    #[test]
    fn test_parse_sync_tree_conflict_mode() {
        assert_eq!(ConflictMode::parse("larger"), Some(ConflictMode::Larger));
        assert_eq!(ConflictMode::parse("skip"), Some(ConflictMode::Skip));
        assert_eq!(ConflictMode::parse("newer"), Some(ConflictMode::Newer));
        assert_eq!(ConflictMode::parse("foo"), None);
    }

    #[test]
    fn test_join_clean_handles_trailing_slash_and_leading_slash_on_rel() {
        assert_eq!(join_clean("/base", "/rel.txt"), "/base/rel.txt");
        assert_eq!(join_clean("/base/", "rel.txt"), "/base/rel.txt");
        assert_eq!(join_clean("", "rel.txt"), "rel.txt");
    }

    #[test]
    fn test_join_clean_remote_keeps_leading_slash() {
        assert_eq!(join_clean_remote("/", "rel.txt"), "/rel.txt");
        assert_eq!(join_clean_remote("/foo", "rel.txt"), "/foo/rel.txt");
        assert_eq!(join_clean_remote("/foo/", "/rel.txt"), "/foo/rel.txt");
    }

    #[test]
    fn test_remote_dir_chain_builds_absolute_segments() {
        assert_eq!(
            remote_dir_chain("/www.aeroftp.app/playground/run"),
            vec![
                "/www.aeroftp.app".to_string(),
                "/www.aeroftp.app/playground".to_string(),
                "/www.aeroftp.app/playground/run".to_string(),
            ]
        );
    }

    #[test]
    fn test_remote_dir_chain_ignores_root_and_trailing_slash() {
        assert!(remote_dir_chain("/").is_empty());
        assert_eq!(
            remote_dir_chain("/foo/bar/"),
            vec!["/foo".to_string(), "/foo/bar".to_string()]
        );
    }

    /// C1 (review of #949): under a size-only window (an FTP LIST listing,
    /// FileLu) the index compare read the LOCAL side against its baseline with
    /// that window too, so a local edit of the same size was invisible: the
    /// remote change then won as RemoteNewer and was downloaded over the local
    /// edit, and a same-size local edit was never uploaded. The baseline's time
    /// is a local mtime, and local times always compare.
    #[test]
    fn a_same_size_local_edit_is_seen_against_the_baseline_under_a_size_only_window() {
        let t0 = chrono::DateTime::parse_from_rfc3339("2026-09-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let at = |secs: i64| Some(t0 + chrono::Duration::seconds(secs));
        let mut index = SyncIndex::new("/l".to_string(), "/r".to_string());
        for name in ["a.txt", "b.txt"] {
            index.files.insert(
                name.to_string(),
                serde_json::from_value(serde_json::json!({
                    "size": 10,
                    "modified": "2026-09-25T12:00:00Z",
                    "is_dir": false
                }))
                .unwrap(),
            );
        }
        let local = HashMap::from([
            ("a.txt".to_string(), mk_file_info("a.txt", 10, at(3600))),
            ("b.txt".to_string(), mk_file_info("b.txt", 10, at(3600))),
        ]);
        let remote = HashMap::from([
            ("a.txt".to_string(), mk_file_info("a.txt", 12, at(60))),
            ("b.txt".to_string(), mk_file_info("b.txt", 10, at(30))),
        ]);
        let options = CompareOptions {
            modify_window: ModifyWindow::SizeOnly {
                reason: crate::sync_core::mtime::SizeOnlyReason::FtpListDates,
            },
            ..CompareOptions::default()
        };
        let report = classify_with_summary(local, remote, &options, Some(&index));
        let status = |name: &str| {
            report
                .differences
                .iter()
                .find(|row| row.relative_path == name)
                .map(|row| row.status.clone())
        };
        assert_eq!(
            status("a.txt"),
            Some(SyncStatus::Conflict),
            "edited on both sides"
        );
        assert_eq!(
            status("b.txt"),
            Some(SyncStatus::LocalNewer),
            "edited locally"
        );
    }

    /// D7: an index with no target (a legacy one, or AeroCloud's) is history
    /// for change detection: bound to the GUI's target, a same-size local edit
    /// under a size-only window is still LocalNewer, while a file gone from
    /// the remote is not a deletion (`previously_synced` stays false).
    #[test]
    fn an_index_without_a_target_detects_changes_but_proposes_no_deletion() {
        let t0 = chrono::DateTime::parse_from_rfc3339("2026-09-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let at = |secs: i64| Some(t0 + chrono::Duration::seconds(secs));
        let mut aerocloud = SyncIndex::new("/l".to_string(), "/r".to_string());
        for name in ["b.txt", "gone.txt"] {
            aerocloud.files.insert(
                name.to_string(),
                serde_json::from_value(serde_json::json!({
                    "size": 10, "modified": "2026-09-25T12:00:00Z", "is_dir": false
                }))
                .unwrap(),
            );
        }
        assert!(aerocloud.target_identity.is_none(), "as AeroCloud saves it");
        let bound = bind_index_to_target(Some(aerocloud), "target-gui").unwrap();
        let local = HashMap::from([
            ("b.txt".to_string(), mk_file_info("b.txt", 10, at(3600))),
            ("gone.txt".to_string(), mk_file_info("gone.txt", 10, at(0))),
        ]);
        let remote = HashMap::from([("b.txt".to_string(), mk_file_info("b.txt", 10, at(30)))]);
        let options = CompareOptions {
            modify_window: ModifyWindow::SizeOnly {
                reason: crate::sync_core::mtime::SizeOnlyReason::FtpListDates,
            },
            ..CompareOptions::default()
        };
        let report = classify_with_summary(local, remote, &options, Some(&bound));
        let row = |name: &str| {
            report
                .differences
                .iter()
                .find(|row| row.relative_path == name)
                .cloned()
                .unwrap()
        };
        assert_eq!(
            row("b.txt").status,
            SyncStatus::LocalNewer,
            "the edit is selectable"
        );
        let gone = row("gone.txt");
        assert_eq!(gone.status, SyncStatus::LocalOnly);
        assert!(!gone.previously_synced, "no deletion authority");
        assert_eq!(
            decide_sync_action(
                &gone.status,
                &CompareDirection::Bidirectional,
                gone.previously_synced,
                false
            ),
            SyncAction::Upload
        );
    }

    /// D7 condition: in one index without a target, the three categories keep
    /// their own meaning. A migrated key stays unverified (no baseline), a
    /// pending intent's key stays a recovery conflict, and the rest is
    /// history only; binding adds the history and touches neither of the two.
    #[test]
    fn history_only_keeps_migrated_and_recovery_keys_as_they_were() {
        let entry = || SyncIndexEntry {
            size: 7,
            modified: None,
            is_dir: false,
            uploaded_at: None,
        };
        let mut index = SyncIndex::new("/local".into(), "/remote".into());
        for key in ["migrated.txt", "pending.txt", "history.txt"] {
            index.files.insert(key.into(), entry());
        }
        index.unverified_keys.insert("migrated.txt".into());
        fence_index(
            &mut index,
            &HashMap::from([("pending.txt".to_string(), "token".to_string())]),
        );
        let unverified = index.unverified_keys.clone();
        let pending = index.pending_recovery_keys.clone();
        let bound = bind_index_to_target(Some(index), "target-gui").unwrap();
        assert_eq!(bound.unverified_keys, unverified);
        assert_eq!(bound.pending_recovery_keys, pending);
        assert!(bound.history_only_keys.contains("history.txt"));
        let file = mk_file_info(
            "x",
            7,
            Some(DateTime::<Utc>::from_timestamp(1_750_000_003, 0).unwrap()),
        );
        let both = |name: &str| HashMap::from([(name.to_string(), file.clone())]);
        let one = |name: &str| {
            classify_with_summary(
                both(name),
                HashMap::new(),
                &CompareOptions::default(),
                Some(&bound),
            )
            .differences
            .into_iter()
            .find(|row| row.relative_path == name)
            .unwrap()
        };
        assert!(!one("migrated.txt").previously_synced);
        assert!(!one("history.txt").previously_synced);
        let recovery = classify_with_summary(
            both("pending.txt"),
            both("pending.txt"),
            &CompareOptions::default(),
            Some(&bound),
        );
        assert_eq!(recovery.differences[0].status, SyncStatus::Conflict);
    }

    /// M1 (review of #949): `newer` in `sync_tree` cannot be decided by size
    /// when the dates do not order the pair; the larger copy used to win.
    #[test]
    fn sync_tree_newer_is_not_decided_by_size_when_dates_do_not_order() {
        let size_only = ModifyWindow::SizeOnly {
            reason: crate::sync_core::mtime::SizeOnlyReason::FtpListDates,
        };
        let local = crate::sync_core::LocalEntry {
            rel_path: "a.txt".to_string(),
            size: 5000,
            mtime: Some("2026-09-25T13:00:00Z".to_string()),
            sha256: None,
        };
        let remote = crate::sync_core::RemoteEntry {
            rel_path: "a.txt".to_string(),
            size: 5120,
            mtime: Some("2026-09-25T12:00:00Z".to_string()),
            checksum_alg: None,
            checksum_hex: None,
        };
        let down = super::decide_download(
            &remote,
            Some(&local),
            DeltaPolicy::Mtime,
            ConflictMode::Newer,
            size_only,
            false,
        );
        assert!(matches!(down.action, SyncTreeAction::Skip(_)));
        let bigger_local = crate::sync_core::LocalEntry {
            size: 6000,
            ..local
        };
        let up = super::decide_upload(
            &bigger_local,
            Some(&remote),
            DeltaPolicy::Mtime,
            ConflictMode::Newer,
            size_only,
        );
        assert!(matches!(up.action, SyncTreeAction::Skip(_)));
    }

    /// Minor 4 (re-review of #949): `sync_tree` still let the larger copy win
    /// `newer` wherever no date ordered the pair: under the size-only policy,
    /// for a file whose date is missing on a backend that keeps dates, and for
    /// dates the same within the window. None of them says which copy is
    /// newer, so the pair is left alone in both directions, like the CLI.
    #[test]
    fn sync_tree_newer_is_never_decided_by_size() {
        let window = ModifyWindow::default();
        let local = |size, mtime: Option<&str>| crate::sync_core::LocalEntry {
            rel_path: "a.txt".to_string(),
            size,
            mtime: mtime.map(str::to_string),
            sha256: None,
        };
        let remote = |size, mtime: Option<&str>| crate::sync_core::RemoteEntry {
            rel_path: "a.txt".to_string(),
            size,
            mtime: mtime.map(str::to_string),
            checksum_alg: None,
            checksum_hex: None,
        };
        let at = Some("2026-09-25T12:00:00Z");
        let cases = [
            (DeltaPolicy::SizeOnly, local(6000, at), remote(5120, at)),
            (DeltaPolicy::Mtime, local(6000, None), remote(5120, at)),
            (DeltaPolicy::Mtime, local(6000, at), remote(5120, at)),
        ];
        for (policy, local, remote) in cases {
            let up =
                super::decide_upload(&local, Some(&remote), policy, ConflictMode::Newer, window);
            assert!(
                matches!(up.action, SyncTreeAction::Skip(_)),
                "{policy:?} {:?}: the upload copies",
                local.mtime
            );
            let smaller_local = crate::sync_core::LocalEntry { size: 10, ..local };
            let down = super::decide_download(
                &remote,
                Some(&smaller_local),
                policy,
                ConflictMode::Newer,
                window,
                false,
            );
            assert!(
                matches!(down.action, SyncTreeAction::Skip(_)),
                "{policy:?} {:?}: the download copies",
                smaller_local.mtime
            );
        }
    }

    /// `sync_tree` (MCP, AeroAgent) decided by the exact second: a copy one
    /// second off its source was uploaded again on every run, where the GUI
    /// compare and the CLI read the two as the same instant. It reads the
    /// window of the pair of stores now, and a size-only window (an FTP LIST
    /// listing) decides by size alone.
    #[test]
    fn sync_tree_decisions_read_the_modify_window() {
        let local = |mtime: &str| crate::sync_core::LocalEntry {
            rel_path: "a.txt".to_string(),
            size: 10,
            mtime: Some(mtime.to_string()),
            sha256: None,
        };
        let remote = crate::sync_core::RemoteEntry {
            rel_path: "a.txt".to_string(),
            size: 10,
            mtime: Some("2026-09-25T12:00:00Z".to_string()),
            checksum_alg: None,
            checksum_hex: None,
        };
        let one_second_later = local("2026-09-25T12:00:01Z");
        let decide = |entry: &crate::sync_core::LocalEntry, window| {
            super::decide_upload(
                entry,
                Some(&remote),
                DeltaPolicy::Mtime,
                ConflictMode::Newer,
                window,
            )
            .action
        };
        assert!(
            matches!(
                decide(&one_second_later, ModifyWindow::default()),
                SyncTreeAction::Skip(_)
            ),
            "one second apart is the same instant under the 2 s window"
        );
        assert!(matches!(
            decide(&one_second_later, ModifyWindow::Seconds { secs: 0 }),
            SyncTreeAction::Copy
        ));
        let size_only = ModifyWindow::SizeOnly {
            reason: crate::sync_core::mtime::SizeOnlyReason::FtpListDates,
        };
        assert!(matches!(
            decide(&local("2026-09-25T13:00:00Z"), size_only),
            SyncTreeAction::Skip(_)
        ));
    }

    /// The GUI compare read two times up to 30 s apart as the same instant,
    /// so a file saved 20 s after its copy was identical and never synced.
    /// The window is 2 s, raised to what the stores keep, and a pair whose
    /// times cannot be compared is compared by size alone.
    #[test]
    fn compare_file_pair_reads_the_modify_window() {
        let t0 = chrono::DateTime::parse_from_rfc3339("2026-09-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let at = |secs: i64| Some(t0 + chrono::Duration::seconds(secs));
        let opts = CompareOptions::default();
        let remote = mk_file_info("a", 10, at(0));
        let saved_later = mk_file_info("a", 10, at(20));
        assert_eq!(
            compare_file_pair(Some(&saved_later), Some(&remote), &opts),
            SyncStatus::LocalNewer
        );
        let same_instant = mk_file_info("a", 10, at(2));
        assert_eq!(
            compare_file_pair(Some(&same_instant), Some(&remote), &opts),
            SyncStatus::Identical
        );
        let minute = CompareOptions {
            modify_window: ModifyWindow::Seconds { secs: 60 },
            ..CompareOptions::default()
        };
        assert_eq!(
            compare_file_pair(Some(&saved_later), Some(&remote), &minute),
            SyncStatus::Identical
        );
        let size_only = CompareOptions {
            modify_window: ModifyWindow::SizeOnly {
                reason: crate::sync_core::mtime::SizeOnlyReason::FtpListDates,
            },
            ..CompareOptions::default()
        };
        assert_eq!(
            compare_file_pair(Some(&saved_later), Some(&remote), &size_only),
            SyncStatus::Identical
        );
        let grown = mk_file_info("a", 12, at(20));
        assert_eq!(
            compare_file_pair(Some(&grown), Some(&remote), &size_only),
            SyncStatus::SizeMismatch
        );
        assert_eq!(
            compare_file_pair(Some(&grown), Some(&remote), &opts),
            SyncStatus::LocalNewer
        );
    }

    fn hashed(info: FileInfo, alg: Option<&str>, hex: &str) -> FileInfo {
        FileInfo {
            checksum: Some(hex.to_string()),
            checksum_alg: alg.map(str::to_string),
            ..info
        }
    }

    fn by_checksum(compare_timestamp: bool, strict_checksum: bool) -> CompareOptions {
        CompareOptions {
            compare_timestamp,
            compare_checksum: true,
            strict_checksum,
            ..CompareOptions::default()
        }
    }

    /// Two digests of one algorithm decide the pair, whatever the case of the
    /// digest and the spelling of the algorithm.
    #[test]
    fn compare_file_pair_decides_on_digests_of_one_algorithm() {
        let now = Some(Utc::now());
        let sha = "ab".repeat(32);
        let local = hashed(mk_file_info("a", 5, now), Some("sha256"), &sha);
        let same = hashed(
            mk_file_info("a", 5, now),
            Some("SHA-256"),
            &sha.to_uppercase(),
        );
        let other = hashed(mk_file_info("a", 5, now), Some("sha256"), &"cd".repeat(32));
        for strict in [false, true] {
            for times in [false, true] {
                let opts = by_checksum(times, strict);
                assert_eq!(
                    compare_file_pair(Some(&local), Some(&same), &opts),
                    SyncStatus::Identical,
                    "{opts:?}"
                );
                assert_eq!(
                    compare_file_pair(Some(&local), Some(&other), &opts),
                    SyncStatus::Conflict,
                    "{opts:?}"
                );
            }
        }
        let newer = FileInfo {
            modified: now.map(|t| t + chrono::Duration::seconds(60)),
            ..other
        };
        assert_eq!(
            compare_file_pair(Some(&local), Some(&newer), &by_checksum(true, false)),
            SyncStatus::RemoteNewer
        );
    }

    /// The local side is hashed with SHA-256, while S3 answers MD5 and
    /// ownCloud may answer SHA-1. Two digests of different algorithms, or of
    /// one nobody named, say nothing about the content: size and timestamp
    /// decide the pair, and with no timestamp to read it is a conflict, never
    /// identical on its size alone.
    #[test]
    fn compare_file_pair_ignores_digests_it_cannot_compare() {
        let at = Utc::now();
        let now = Some(at);
        let sha = "ab".repeat(32);
        let local = hashed(mk_file_info("a", 5, now), Some("sha256"), &sha);
        for (alg, hex) in [
            (Some("md5"), "ab".repeat(16)),
            (Some("sha1"), "ab".repeat(20)),
            (Some("dropbox"), "cd".repeat(32)),
            (None, "cd".repeat(32)),
            // The same text under another name is no proof of equality.
            (None, sha.clone()),
            // Named SHA-256, but not a digest of that length.
            (Some("sha256"), "ab".repeat(16)),
        ] {
            let remote = |size, modified| hashed(mk_file_info("a", size, modified), alg, &hex);
            let status = |remote: &FileInfo, opts: &CompareOptions| {
                compare_file_pair(Some(&local), Some(remote), opts)
            };
            let later = now.map(|t| t + chrono::Duration::seconds(60));

            // `backup` and `remote_backup`: no timestamps.
            let backup = by_checksum(false, false);
            assert_eq!(
                status(&remote(5, now), &backup),
                SyncStatus::Conflict,
                "{alg:?}"
            );
            assert_eq!(
                status(&remote(6, now), &backup),
                SyncStatus::SizeMismatch,
                "{alg:?}"
            );

            let timed = by_checksum(true, false);
            assert_eq!(
                status(&remote(5, now), &timed),
                SyncStatus::Identical,
                "{alg:?}"
            );
            assert_eq!(
                status(&remote(6, now), &timed),
                SyncStatus::SizeMismatch,
                "{alg:?}"
            );
            assert_eq!(
                status(&remote(5, later), &timed),
                SyncStatus::RemoteNewer,
                "{alg:?}"
            );

            // Timestamps were asked for, but this pair has none to compare.
            assert_eq!(
                status(&remote(5, None), &timed),
                SyncStatus::Conflict,
                "{alg:?}"
            );
            let size_only = CompareOptions {
                modify_window: ModifyWindow::SizeOnly {
                    reason: crate::sync_core::mtime::SizeOnlyReason::NoComparableTime,
                },
                ..by_checksum(true, false)
            };
            assert_eq!(
                status(&remote(5, now), &size_only),
                SyncStatus::Conflict,
                "{alg:?}"
            );

            for times in [false, true] {
                let strict = by_checksum(times, true);
                let remote = remote(5, now);
                assert_eq!(status(&remote, &strict), SyncStatus::Conflict, "{alg:?}");
                let reason =
                    generate_sync_reason(&SyncStatus::Conflict, Some(&local), Some(&remote), false);
                assert!(
                    reason.starts_with("Checksums cannot be compared"),
                    "{alg:?}: {reason}"
                );
            }

            // Nor does a baseline call it identical.
            let remote = remote(5, now);
            let index = index_with(&["a"], 5, at);
            let report = classify_with_summary(
                HashMap::from([("a".to_string(), local.clone())]),
                HashMap::from([("a".to_string(), remote)]),
                &backup,
                Some(&index),
            );
            assert_eq!(report.summary.identical_count, 0, "{alg:?}");
        }

        // A provider that gives no digest at all keeps the size comparison.
        let missing = mk_file_info("a", 5, now);
        assert_eq!(
            compare_file_pair(Some(&local), Some(&missing), &by_checksum(false, false)),
            SyncStatus::Identical
        );
    }

    /// Both sides moved away from the baseline and are the same file again. A
    /// digest that cannot be compared must not hide that, just as a missing
    /// one does not.
    #[test]
    fn an_incomparable_digest_converges_like_a_missing_one() {
        let now = DateTime::<Utc>::from_timestamp(1_750_000_000, 0);
        let local = hashed(mk_file_info("a", 5, now), Some("sha256"), &"ab".repeat(32));
        let md5 = hashed(mk_file_info("a", 5, now), Some("md5"), &"ab".repeat(16));
        let missing = mk_file_info("a", 5, now);
        for remote in [&md5, &missing] {
            assert!(current_pair_converged(
                &local,
                remote,
                &by_checksum(true, false)
            ));
            assert!(!current_pair_converged(
                &local,
                remote,
                &by_checksum(true, true)
            ));
            assert!(!current_pair_converged(
                &local,
                remote,
                &by_checksum(false, false)
            ));
        }
    }

    /// The decisions under the default window (2 s): what the MCP walk uses
    /// when both sides keep whole seconds.
    fn decide_upload(
        local: &crate::sync_core::LocalEntry,
        remote: Option<&crate::sync_core::RemoteEntry>,
        policy: DeltaPolicy,
        mode: ConflictMode,
    ) -> SyncTreeDecision {
        super::decide_upload(local, remote, policy, mode, ModifyWindow::default())
    }

    fn decide_download(
        remote: &crate::sync_core::RemoteEntry,
        local: Option<&crate::sync_core::LocalEntry>,
        policy: DeltaPolicy,
        mode: ConflictMode,
        already_handled_by_upload: bool,
    ) -> SyncTreeDecision {
        super::decide_download(
            remote,
            local,
            policy,
            mode,
            ModifyWindow::default(),
            already_handled_by_upload,
        )
    }

    fn local_entry(
        size: u64,
        mtime: Option<&str>,
        sha256: Option<&str>,
    ) -> crate::sync_core::LocalEntry {
        crate::sync_core::LocalEntry {
            rel_path: "file.txt".to_string(),
            size,
            mtime: mtime.map(str::to_string),
            sha256: sha256.map(str::to_string),
        }
    }

    fn remote_entry(
        size: u64,
        mtime: Option<&str>,
        checksum_hex: Option<&str>,
    ) -> crate::sync_core::RemoteEntry {
        crate::sync_core::RemoteEntry {
            rel_path: "file.txt".to_string(),
            size,
            mtime: mtime.map(str::to_string),
            checksum_alg: checksum_hex.map(|_| "sha256".to_string()),
            checksum_hex: checksum_hex.map(str::to_string),
        }
    }

    /// The fact-shaped form must decide exactly what the vector-shaped one
    /// decides, on the same seven cases.
    ///
    /// `orphan_delete_guard` is now a shell that derives the facts and calls
    /// this; the frozen test above proves the shell, and this proves the
    /// policy. If the two ever disagree, one of them is a second copy of the
    /// rule, which is how the CLI came to plan deletes with no guard at all
    /// while the core and the DAG both had one.
    #[test]
    fn the_fact_shaped_guard_decides_the_same_seven_cases() {
        use crate::sync_core::ScanCompleteness;
        let complete = ScanCompleteness::default();
        let incomplete = ScanCompleteness {
            list_errors: 1,
            truncated: false,
        };
        let truncated = ScanCompleteness {
            list_errors: 0,
            truncated: true,
        };
        let lfile = [local_entry(10, None, None)];
        let rfile = [remote_entry(10, None, None)];

        // (direction, locals, remotes, local_scan, remote_scan)
        let cases: &[(
            SyncDirection,
            &[_],
            &[_],
            &ScanCompleteness,
            &ScanCompleteness,
        )] = &[
            (
                SyncDirection::Download,
                &lfile,
                &rfile,
                &complete,
                &complete,
            ),
            (
                SyncDirection::Download,
                &lfile,
                &rfile,
                &complete,
                &incomplete,
            ),
            (
                SyncDirection::Download,
                &lfile,
                &rfile,
                &complete,
                &truncated,
            ),
            (SyncDirection::Download, &lfile, &[], &complete, &complete),
            (SyncDirection::Download, &[], &[], &complete, &complete),
            (SyncDirection::Upload, &lfile, &rfile, &complete, &complete),
            (SyncDirection::Upload, &[], &rfile, &complete, &complete),
            // Both never deletes orphans, and must short-circuit before any
            // other fact is consulted.
            (SyncDirection::Both, &[], &rfile, &incomplete, &incomplete),
        ];

        for (direction, locals, remotes, local_scan, remote_scan) in cases {
            let from_vectors =
                orphan_delete_guard(*direction, locals, remotes, local_scan, remote_scan);
            let from_facts = orphan_delete_guard_over(
                *direction,
                locals.is_empty(),
                remotes.is_empty(),
                local_scan,
                remote_scan,
            );
            // Byte-identical, not merely both-Err: the message carries the
            // listing-error count and the truncation clause, and it is what
            // someone reads to find out why a delete did not happen.
            assert_eq!(
                from_vectors,
                from_facts,
                "the two shapes disagree on {direction:?} (locals empty: {}, remotes empty: {})",
                locals.is_empty(),
                remotes.is_empty()
            );
        }
    }

    /// CLAUDE-AV-B3-01: the shared orphan-delete guard must refuse whenever the
    /// SOURCE listing is untrustworthy, so a transient listing failure or an
    /// unmounted root can never mirror a destructive delete.
    #[test]
    fn orphan_delete_guard_refuses_unsafe_source_listings() {
        use crate::sync_core::ScanCompleteness;
        let complete = ScanCompleteness::default();
        let incomplete = ScanCompleteness {
            list_errors: 1,
            truncated: false,
        };
        let truncated = ScanCompleteness {
            list_errors: 0,
            truncated: true,
        };
        let lfile = [local_entry(10, None, None)];
        let rfile = [remote_entry(10, None, None)];

        // Download deletes local orphans, authorised by the REMOTE listing.
        assert!(
            orphan_delete_guard(
                SyncDirection::Download,
                &lfile,
                &rfile,
                &complete,
                &complete
            )
            .is_ok(),
            "complete non-empty remote should permit local orphan deletes"
        );
        assert!(
            orphan_delete_guard(
                SyncDirection::Download,
                &lfile,
                &rfile,
                &complete,
                &incomplete
            )
            .is_err(),
            "incomplete remote scan must refuse"
        );
        assert!(
            orphan_delete_guard(
                SyncDirection::Download,
                &lfile,
                &rfile,
                &complete,
                &truncated
            )
            .is_err(),
            "truncated remote scan must refuse"
        );
        assert!(
            orphan_delete_guard(SyncDirection::Download, &lfile, &[], &complete, &complete)
                .is_err(),
            "empty remote + non-empty local is the both-sides-empty wipe: refuse"
        );
        assert!(
            orphan_delete_guard(SyncDirection::Download, &[], &[], &complete, &complete).is_ok(),
            "empty remote + empty local has nothing to delete: allowed"
        );

        // Upload deletes remote orphans, authorised by the LOCAL listing.
        assert!(
            orphan_delete_guard(SyncDirection::Upload, &lfile, &rfile, &complete, &complete)
                .is_ok()
        );
        assert!(
            orphan_delete_guard(
                SyncDirection::Upload,
                &lfile,
                &rfile,
                &incomplete,
                &complete
            )
            .is_err(),
            "incomplete local scan must refuse remote orphan deletes"
        );
        assert!(
            orphan_delete_guard(SyncDirection::Upload, &[], &rfile, &complete, &complete).is_err(),
            "empty local + non-empty remote is the both-sides-empty wipe: refuse"
        );

        // Both never performs orphan deletes: always safe regardless of scans.
        assert!(
            orphan_delete_guard(SyncDirection::Both, &[], &rfile, &incomplete, &incomplete).is_ok()
        );
    }

    #[test]
    fn non_authoritative_remote_listing_never_authorizes_local_deletes() {
        assert!(remote_listing_delete_guard(true, SyncDirection::Download).is_ok());
        assert!(remote_listing_delete_guard(false, SyncDirection::Upload).is_ok());
        assert!(remote_listing_delete_guard(false, SyncDirection::Download).is_err());
        assert!(remote_listing_delete_guard(false, SyncDirection::Both).is_err());
    }

    /// CLAUDE-AV-B3-09: config exclude patterns must match gitignore-style
    /// directory (`node_modules/`) and multi-segment (`build/output`) forms.
    /// Pre-fix they compared each path segment verbatim and never matched.
    #[test]
    fn should_exclude_matches_dir_and_multi_segment_patterns() {
        let should_exclude =
            |p: &str, pats: &[String]| compile_excludes(pats).unwrap().is_excluded(p);
        let patterns = vec![
            "node_modules/".to_string(),
            "build/output".to_string(),
            "*.tmp".to_string(),
        ];
        assert!(should_exclude("node_modules", &patterns));
        assert!(should_exclude("src/node_modules/react/index.js", &patterns));
        assert!(should_exclude("build/output", &patterns));
        assert!(should_exclude("a/build/output/x.o", &patterns));
        assert!(should_exclude("cache.tmp", &patterns));
        // Near-misses must still NOT match.
        assert!(!should_exclude("node_modules_extra", &patterns));
        assert!(!should_exclude("src/main.rs", &patterns));
        assert!(!should_exclude("build/other", &patterns));
    }

    #[test]
    fn test_decide_upload_copies_missing_remote() {
        let local = local_entry(10, Some("2026-04-21T10:00:00"), None);
        let decision = decide_upload(&local, None, DeltaPolicy::Mtime, ConflictMode::Larger);
        assert!(matches!(decision.action, SyncTreeAction::Copy));
        assert_eq!(decision.decision_policy, DeltaPolicy::Mtime);
    }

    #[test]
    fn test_decide_upload_skips_same_size() {
        let local = local_entry(10, Some("2026-04-21T10:00:00"), None);
        let remote = remote_entry(10, None, None);
        let decision = decide_upload(
            &local,
            Some(&remote),
            DeltaPolicy::SizeOnly,
            ConflictMode::Larger,
        );
        assert!(matches!(decision.action, SyncTreeAction::Skip(_)));
        assert_eq!(decision.decision_policy, DeltaPolicy::SizeOnly);
    }

    #[test]
    fn test_decide_upload_larger_mode_picks_larger_side() {
        let larger_local = local_entry(20, None, None);
        let smaller_local = local_entry(5, None, None);
        let remote = remote_entry(10, None, None);

        assert!(matches!(
            decide_upload(
                &larger_local,
                Some(&remote),
                DeltaPolicy::SizeOnly,
                ConflictMode::Larger
            )
            .action,
            SyncTreeAction::Copy
        ));
        assert!(matches!(
            decide_upload(
                &smaller_local,
                Some(&remote),
                DeltaPolicy::SizeOnly,
                ConflictMode::Larger
            )
            .action,
            SyncTreeAction::Skip(_)
        ));
    }

    fn skip_reason(action: &SyncTreeAction) -> &str {
        match action {
            SyncTreeAction::Skip(reason) => reason,
            SyncTreeAction::Copy => panic!("expected skip, got copy"),
        }
    }

    /// G44 / D28: with no usable timestamp the two directions of `newer` must
    /// agree, so a two-way run does not silently prefer one side (upload used
    /// to copy while download skipped). Since the re-review of #949 they agree
    /// by leaving the pair alone in both directions: no date orders it, and
    /// the size is not a stand-in for the date.
    #[test]
    fn newer_without_timestamp_leaves_the_pair_alone_in_both_directions() {
        let larger_local = local_entry(20, None, None);
        let smaller_local = local_entry(5, None, None);
        let remote = remote_entry(10, None, None);

        for policy in [DeltaPolicy::SizeOnly, DeltaPolicy::Mtime] {
            for local in [&larger_local, &smaller_local] {
                let upload = decide_upload(local, Some(&remote), policy, ConflictMode::Newer);
                let download =
                    decide_download(&remote, Some(local), policy, ConflictMode::Newer, false);
                assert_eq!(
                    skip_reason(&upload.action),
                    NEWER_UNORDERED,
                    "{policy:?} local {}",
                    local.size
                );
                assert_eq!(
                    skip_reason(&download.action),
                    NEWER_UNORDERED,
                    "{policy:?} local {}",
                    local.size
                );
            }
        }
    }

    /// With timestamps present, Newer still decides by mtime. Larger and Skip
    /// on a pair with no timestamps stay as they were.
    #[test]
    fn newer_with_timestamps_still_decides_by_mtime_and_other_modes_stay() {
        let local = local_entry(5, Some("2026-04-22T10:00:00Z"), None);
        let remote = remote_entry(20, Some("2026-04-21T10:00:00Z"), None);

        let upload = decide_upload(
            &local,
            Some(&remote),
            DeltaPolicy::Mtime,
            ConflictMode::Newer,
        );
        let download = decide_download(
            &remote,
            Some(&local),
            DeltaPolicy::Mtime,
            ConflictMode::Newer,
            false,
        );
        assert!(matches!(upload.action, SyncTreeAction::Copy));
        assert_eq!(skip_reason(&download.action), "local is newer");

        let local = local_entry(5, None, None);
        let remote = remote_entry(20, None, None);
        assert!(matches!(
            decide_upload(
                &local,
                Some(&remote),
                DeltaPolicy::SizeOnly,
                ConflictMode::Larger
            )
            .action,
            SyncTreeAction::Skip(_)
        ));
        assert!(matches!(
            decide_download(
                &remote,
                Some(&local),
                DeltaPolicy::SizeOnly,
                ConflictMode::Larger,
                false
            )
            .action,
            SyncTreeAction::Copy
        ));
        assert_eq!(
            skip_reason(
                &decide_upload(
                    &local,
                    Some(&remote),
                    DeltaPolicy::SizeOnly,
                    ConflictMode::Skip
                )
                .action
            ),
            "conflict skip"
        );
        assert_eq!(
            skip_reason(
                &decide_download(
                    &remote,
                    Some(&local),
                    DeltaPolicy::SizeOnly,
                    ConflictMode::Skip,
                    false
                )
                .action
            ),
            "conflict skip"
        );
    }

    /// Limit: without a timestamp and without a size difference there is
    /// nothing to decide, so the pair stays a skip.
    #[test]
    fn newer_without_timestamp_or_size_difference_stays_a_skip() {
        let local = local_entry(10, None, None);
        let remote = remote_entry(10, None, None);
        for policy in [DeltaPolicy::SizeOnly, DeltaPolicy::Mtime] {
            assert_eq!(
                skip_reason(
                    &decide_upload(&local, Some(&remote), policy, ConflictMode::Newer).action
                ),
                "identical size",
                "{policy:?}"
            );
            assert_eq!(
                skip_reason(
                    &decide_download(&remote, Some(&local), policy, ConflictMode::Newer, false)
                        .action
                ),
                "identical size",
                "{policy:?}"
            );
        }
    }

    #[test]
    fn test_decide_download_respects_both_direction_dedup() {
        let local = local_entry(10, None, None);
        let remote = remote_entry(10, None, None);
        let decision = decide_download(
            &remote,
            Some(&local),
            DeltaPolicy::Mtime,
            ConflictMode::Larger,
            true,
        );
        assert!(matches!(decision.action, SyncTreeAction::Skip(_)));
    }

    #[test]
    fn test_both_mode_remote_newer_not_masked_by_upload_skip() {
        // Regression guard for direction=Both:
        // upload pass can decide Skip when remote is newer; that must
        // NOT force a synthetic download skip via "resolved by upload pass".
        let local = local_entry(10, Some("2026-04-21T10:00:00Z"), None);
        let remote = remote_entry(10, Some("2026-04-22T10:00:00Z"), None);

        let upload_decision = decide_upload(
            &local,
            Some(&remote),
            DeltaPolicy::Mtime,
            ConflictMode::Newer,
        );
        assert!(matches!(upload_decision.action, SyncTreeAction::Skip(_)));

        let download_decision = decide_download(
            &remote,
            Some(&local),
            DeltaPolicy::Mtime,
            ConflictMode::Newer,
            false,
        );
        assert!(matches!(download_decision.action, SyncTreeAction::Copy));
    }

    #[test]
    fn test_both_mode_upload_copy_can_suppress_download_pass() {
        // When upload has actually resolved the path in direction=Both,
        // the download pass is intentionally suppressed.
        let local = local_entry(10, Some("2026-04-22T10:00:00Z"), None);
        let remote = remote_entry(10, Some("2026-04-21T10:00:00Z"), None);

        let upload_decision = decide_upload(
            &local,
            Some(&remote),
            DeltaPolicy::Mtime,
            ConflictMode::Newer,
        );
        assert!(matches!(upload_decision.action, SyncTreeAction::Copy));

        let download_decision = decide_download(
            &remote,
            Some(&local),
            DeltaPolicy::Mtime,
            ConflictMode::Newer,
            true,
        );
        assert!(matches!(download_decision.action, SyncTreeAction::Skip(_)));
    }

    #[test]
    fn test_parse_delta_policy() {
        assert_eq!(DeltaPolicy::parse("size_only"), Some(DeltaPolicy::SizeOnly));
        assert_eq!(DeltaPolicy::parse("mtime"), Some(DeltaPolicy::Mtime));
        assert_eq!(DeltaPolicy::parse("hash"), Some(DeltaPolicy::Hash));
        assert_eq!(DeltaPolicy::parse("delta"), Some(DeltaPolicy::Delta));
        assert_eq!(DeltaPolicy::parse("wat"), None);
    }

    #[test]
    fn test_decide_upload_mtime_prefers_newer_local_even_if_size_matches() {
        let local = local_entry(10, Some("2026-04-22T10:00:00"), None);
        let remote = remote_entry(10, Some("2026-04-21T10:00:00"), None);

        let mtime_decision = decide_upload(
            &local,
            Some(&remote),
            DeltaPolicy::Mtime,
            ConflictMode::Larger,
        );
        let size_decision = decide_upload(
            &local,
            Some(&remote),
            DeltaPolicy::SizeOnly,
            ConflictMode::Larger,
        );

        assert!(matches!(mtime_decision.action, SyncTreeAction::Copy));
        assert_eq!(mtime_decision.decision_policy, DeltaPolicy::Mtime);
        assert!(matches!(size_decision.action, SyncTreeAction::Skip(_)));
        assert_eq!(size_decision.decision_policy, DeltaPolicy::SizeOnly);
    }

    #[test]
    fn test_decide_upload_hash_skips_identical_checksum_even_if_mtime_differs() {
        let local = local_entry(
            10,
            Some("2026-04-22T10:00:00"),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        );
        let remote = remote_entry(
            10,
            Some("2026-04-21T10:00:00"),
            Some("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
        );

        let decision = decide_upload(
            &local,
            Some(&remote),
            DeltaPolicy::Hash,
            ConflictMode::Larger,
        );
        assert!(matches!(decision.action, SyncTreeAction::Skip(_)));
        assert_eq!(decision.decision_policy, DeltaPolicy::Hash);
    }

    #[test]
    fn test_decide_upload_hash_falls_back_to_mtime_without_checksums() {
        let local = local_entry(10, Some("2026-04-22 10:00:00"), None);
        let remote = remote_entry(10, Some("2026-04-21T10:00:00Z"), None);

        let decision = decide_upload(
            &local,
            Some(&remote),
            DeltaPolicy::Hash,
            ConflictMode::Larger,
        );
        assert!(matches!(decision.action, SyncTreeAction::Copy));
        assert_eq!(decision.decision_policy, DeltaPolicy::Mtime);
    }

    #[test]
    fn sync_transfer_spec_separates_requested_and_decision_policy() {
        // P1-T01 invariant: `requested_policy` (caller intent) and
        // `decision_policy` (decide layer outcome) are independent fields.
        // The native delta wrapper consults `requested_policy`; the sync
        // report and progress sink consume `decision_policy`. Without this
        // separation a `Hash`-requested transfer that the decide layer
        // downgrades to `Mtime` would silently bypass the native path.
        let spec = SyncTransferSpec {
            local_access: None,
            rel: "alpha.txt",
            total: 1234,
            decision_policy: DeltaPolicy::Mtime,
            requested_policy: DeltaPolicy::Delta,
        };
        assert_eq!(spec.requested_policy, DeltaPolicy::Delta);
        assert_eq!(spec.decision_policy, DeltaPolicy::Mtime);
        assert_ne!(spec.requested_policy, spec.decision_policy);
    }

    // ============================================================
    // Task 1: Delete propagation tests (index-aware decision)
    // ============================================================

    fn mk_file_info(name: &str, size: u64, modified: Option<DateTime<Utc>>) -> FileInfo {
        FileInfo {
            name: name.to_string(),
            path: format!("/tmp/{}", name),
            size,
            modified,
            is_dir: false,
            checksum: None,
            checksum_alg: None,
        }
    }

    fn mk_dir_info(name: &str) -> FileInfo {
        FileInfo {
            name: name.to_string(),
            path: format!("/tmp/{}", name),
            size: 0,
            modified: None,
            is_dir: true,
            checksum: None,
            checksum_alg: None,
        }
    }

    /// A `!` in `.aeroignore` that re-includes a path the configured list
    /// excludes survived AeroCloud's scans and was then dropped by the
    /// compare, which read the configured list alone.
    #[test]
    fn the_compare_reads_the_aeroignore_reinclusion_the_scan_read() {
        let local = HashMap::from([
            (
                "build/keep.txt".to_string(),
                mk_file_info("build/keep.txt", 1, None),
            ),
            (
                "build/drop.txt".to_string(),
                mk_file_info("build/drop.txt", 1, None),
            ),
        ]);
        let rules = crate::sync_ignore::AeroIgnore::parse("!build/keep.txt").unwrap();
        let opts = CompareOptions {
            exclude_patterns: vec!["build".to_string()],
            aeroignore: Some(std::sync::Arc::new(rules)),
            ..Default::default()
        };
        let report = classify_with_summary(local.clone(), HashMap::new(), &opts, None);
        let paths: Vec<_> = report
            .differences
            .iter()
            .map(|c| c.relative_path.as_str())
            .collect();
        assert_eq!(paths, vec!["build/keep.txt"]);
        let legacy = build_comparison_results(local, HashMap::new(), &opts);
        let paths: Vec<_> = legacy.iter().map(|c| c.relative_path.as_str()).collect();
        assert_eq!(paths, vec!["build/keep.txt"]);
    }

    #[test]
    fn test_decide_delete_local_when_previously_synced_remote_deleted() {
        // Resurrection fix: file was in index, now only local -> DeleteLocal
        let action = decide_sync_action(
            &SyncStatus::LocalOnly,
            &CompareDirection::Bidirectional,
            true, // previously_synced
            true,
        );
        assert_eq!(action, SyncAction::DeleteLocal);
    }

    #[test]
    fn test_decide_upload_when_local_only_not_previously_synced() {
        // New file: not in index -> Upload (must not be eaten by delete logic)
        let action = decide_sync_action(
            &SyncStatus::LocalOnly,
            &CompareDirection::Bidirectional,
            false,
            true,
        );
        assert_eq!(action, SyncAction::Upload);
    }

    #[test]
    fn test_decide_delete_remote_when_previously_synced_local_deleted() {
        let action = decide_sync_action(
            &SyncStatus::RemoteOnly,
            &CompareDirection::Bidirectional,
            true,
            true,
        );
        assert_eq!(action, SyncAction::DeleteRemote);
    }

    // (note: the build test below uses mut locals as needed)

    #[test]
    fn test_decide_download_when_remote_only_not_previously_synced() {
        let action = decide_sync_action(
            &SyncStatus::RemoteOnly,
            &CompareDirection::Bidirectional,
            false,
            true,
        );
        assert_eq!(action, SyncAction::Download);
    }

    /// A directory on both sides is identical whether or not the index has an
    /// entry for it. With one, the index branch used to compare its size and
    /// mtime against the baseline, and those never agree across sides, so a
    /// synced folder came back as changed on one side every cycle.
    #[test]
    fn a_directory_on_both_sides_is_identical_even_with_a_baseline() {
        let dir = |size: u64, secs: i64| FileInfo {
            name: "sub".to_string(),
            path: "sub".to_string(),
            size,
            modified: DateTime::<Utc>::from_timestamp(secs, 0),
            is_dir: true,
            checksum: None,
            checksum_alg: None,
        };
        // Baseline recorded from the local side last cycle, as a Skip does.
        let mut index = SyncIndex::new("/local".to_string(), "/remote".to_string());
        index.files.insert(
            "sub".to_string(),
            SyncIndexEntry {
                size: 0,
                modified: DateTime::<Utc>::from_timestamp(1_000, 0),
                is_dir: true,
                uploaded_at: None,
            },
        );
        let comparisons = build_comparison_results_with_index(
            HashMap::from([("sub".to_string(), dir(0, 1_000))]),
            HashMap::from([("sub".to_string(), dir(4096, 2_000))]),
            &CompareOptions::default(),
            Some(&index),
        );
        let c = comparisons
            .iter()
            .find(|c| c.relative_path == "sub")
            .expect("directories are always reported");
        assert_eq!(c.status, SyncStatus::Identical);
    }

    #[test]
    fn test_build_comparison_with_index_sets_previously_synced_for_missing_side() {
        let mut local: HashMap<String, FileInfo> = HashMap::new();
        let remote: HashMap<String, FileInfo> = HashMap::new();
        let now = Utc::now();

        // F was synced before, remote deleted it
        local.insert("f.txt".to_string(), mk_file_info("f.txt", 123, Some(now)));

        let mut idx = SyncIndex::new("/local".into(), "/remote".into());
        idx.files.insert(
            "f.txt".to_string(),
            SyncIndexEntry {
                size: 123,
                modified: Some(now),
                is_dir: false,
                uploaded_at: None,
            },
        );

        let opts = CompareOptions {
            compare_timestamp: true,
            compare_size: true,
            ..Default::default()
        };
        let results = build_comparison_results_with_index(local, remote, &opts, Some(&idx));

        // Should produce a LocalOnly with previously_synced=true
        let f = results.iter().find(|c| c.relative_path == "f.txt").unwrap();
        assert_eq!(f.status, SyncStatus::LocalOnly);
        assert!(f.previously_synced);
        assert_eq!(
            decide_sync_action(
                &f.status,
                &CompareDirection::Bidirectional,
                f.previously_synced,
                true,
            ),
            SyncAction::DeleteLocal
        );
    }

    fn index_with(keys: &[&str], size: u64, when: DateTime<Utc>) -> SyncIndex {
        let mut idx = SyncIndex::new("/local".into(), "/remote".into());
        for key in keys {
            idx.files.insert(
                (*key).to_string(),
                SyncIndexEntry {
                    size,
                    modified: Some(when),
                    is_dir: false,
                    uploaded_at: None,
                },
            );
        }
        idx
    }

    /// A pre-change index stored the remote spelling. After pairing, the local
    /// file is the other spelling and the remote copy is gone. The legacy key
    /// is unique, so the deletion still propagates. Another remote file stays,
    /// so this is not an empty remote.
    #[test]
    fn a_legacy_remote_spelling_still_proves_a_synced_delete() {
        let now = Utc::now();
        let local_name = "cafe\u{301}.txt";
        let mut local = HashMap::new();
        local.insert(
            local_name.to_string(),
            mk_file_info(local_name, 123, Some(now)),
        );
        let mut remote = HashMap::new();
        remote.insert(
            "other.txt".to_string(),
            mk_file_info("other.txt", 1, Some(now)),
        );
        let idx = index_with(&["café.txt"], 123, now);
        let results = build_comparison_results_with_index(
            local,
            remote,
            &CompareOptions::default(),
            Some(&idx),
        );
        let f = results
            .iter()
            .find(|c| c.relative_path == local_name)
            .unwrap();
        assert_eq!(f.status, SyncStatus::LocalOnly);
        assert!(f.previously_synced);
        assert_eq!(
            decide_sync_action(
                &f.status,
                &CompareDirection::Bidirectional,
                f.previously_synced,
                true,
            ),
            SyncAction::DeleteLocal
        );
    }

    /// The same legacy key is the baseline when both sides are still present,
    /// so a change on each side stays a conflict instead of a blind upload.
    #[test]
    fn a_legacy_remote_key_still_detects_a_conflict() {
        let now = Utc::now();
        let local_name = "cafe\u{301}.txt";
        let remote_name = "café.txt";
        let mut local = HashMap::new();
        local.insert(
            local_name.to_string(),
            mk_file_info(local_name, 200, Some(now)),
        );
        let mut remote = HashMap::new();
        remote.insert(
            remote_name.to_string(),
            mk_file_info(remote_name, 150, Some(now)),
        );
        let idx = index_with(&[remote_name], 100, now);
        let results = build_comparison_results_with_index(
            local,
            remote,
            &CompareOptions::default(),
            Some(&idx),
        );
        let c = results
            .iter()
            .find(|c| c.relative_path == local_name)
            .unwrap();
        assert_eq!(c.status, SyncStatus::Conflict);
    }

    /// Two stored spellings of one name are not a unique legacy key. The file
    /// on disk uses a third NFC-equal spelling, so neither key is exact.
    #[test]
    fn two_nfc_index_twins_do_not_authorize_a_delete() {
        let now = Utc::now();
        // U+0341 decomposes to U+0301, so this NFC-matches both stored keys.
        let local_name = "cafe\u{341}.txt";
        let mut local = HashMap::new();
        local.insert(
            local_name.to_string(),
            mk_file_info(local_name, 123, Some(now)),
        );
        let mut remote = HashMap::new();
        remote.insert(
            "other.txt".to_string(),
            mk_file_info("other.txt", 1, Some(now)),
        );
        let idx = index_with(&["café.txt", "cafe\u{301}.txt"], 123, now);
        let results = build_comparison_results_with_index(
            local,
            remote,
            &CompareOptions::default(),
            Some(&idx),
        );
        let f = results
            .iter()
            .find(|c| c.relative_path == local_name)
            .unwrap();
        assert!(!f.previously_synced);
        assert_eq!(
            decide_sync_action(
                &f.status,
                &CompareDirection::Bidirectional,
                f.previously_synced,
                true,
            ),
            SyncAction::Upload
        );
    }

    /// The exact local key is unverified, and a verified twin sits beside it.
    /// Falling through to that twin would delete a file the migration could
    /// not prove was synced at this path.
    #[test]
    fn an_unverified_local_key_does_not_fall_through_to_a_legacy_twin() {
        let now = Utc::now();
        let local_name = "cafe\u{301}.txt";
        let mut local = HashMap::new();
        local.insert(
            local_name.to_string(),
            mk_file_info(local_name, 123, Some(now)),
        );
        let mut remote = HashMap::new();
        remote.insert(
            "other.txt".to_string(),
            mk_file_info("other.txt", 1, Some(now)),
        );
        let mut idx = index_with(&[local_name, "café.txt"], 123, now);
        idx.unverified_keys.insert(local_name.to_string());
        let results = build_comparison_results_with_index(
            local,
            remote,
            &CompareOptions::default(),
            Some(&idx),
        );
        let f = results
            .iter()
            .find(|c| c.relative_path == local_name)
            .unwrap();
        assert!(!f.previously_synced);
        assert_eq!(
            decide_sync_action(
                &f.status,
                &CompareDirection::Bidirectional,
                f.previously_synced,
                true,
            ),
            SyncAction::Upload
        );
    }

    /// When the local spelling itself is a verified index key, it wins even
    /// if a legacy twin is also stored.
    #[test]
    fn an_exact_verified_local_key_wins_over_a_legacy_twin() {
        let now = Utc::now();
        let local_name = "cafe\u{301}.txt";
        let mut local = HashMap::new();
        local.insert(
            local_name.to_string(),
            mk_file_info(local_name, 123, Some(now)),
        );
        let mut remote = HashMap::new();
        remote.insert(
            "other.txt".to_string(),
            mk_file_info("other.txt", 1, Some(now)),
        );
        let idx = index_with(&[local_name, "café.txt"], 123, now);
        let results = build_comparison_results_with_index(
            local,
            remote,
            &CompareOptions::default(),
            Some(&idx),
        );
        let f = results
            .iter()
            .find(|c| c.relative_path == local_name)
            .unwrap();
        assert!(f.previously_synced);
        assert_eq!(
            decide_sync_action(
                &f.status,
                &CompareDirection::Bidirectional,
                f.previously_synced,
                true,
            ),
            SyncAction::DeleteLocal
        );
    }

    #[test]
    fn test_index_absent_treats_only_as_new_no_delete() {
        // Safety + first-sync: no index -> previously=false, Only -> Upload/Download
        let mut local: HashMap<String, FileInfo> = HashMap::new();
        local.insert(
            "new.txt".to_string(),
            mk_file_info("new.txt", 42, Some(Utc::now())),
        );

        let opts = CompareOptions::default();
        let results = build_comparison_results_with_index(local, HashMap::new(), &opts, None);

        let c = results
            .iter()
            .find(|c| c.relative_path == "new.txt")
            .unwrap();
        assert!(!c.previously_synced);
        assert_eq!(
            decide_sync_action(
                &c.status,
                &CompareDirection::Bidirectional,
                c.previously_synced,
                true,
            ),
            SyncAction::Upload
        );
    }

    /// Of the files equal on both sides the baseline learns only those in a
    /// version it does not have. An upload that never settled is not one of
    /// them, however equal the two sides look.
    #[test]
    fn only_a_settled_new_version_is_left_for_the_baseline_to_learn() {
        let now = DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap();
        let before = now - chrono::Duration::seconds(1000);
        let file = HashMap::from([("a.txt".to_string(), mk_file_info("a.txt", 100, Some(now)))]);
        for (modified, learned) in [(before, 1), (now, 0), (UNSETTLED_BASELINE, 0)] {
            let mut idx = SyncIndex::new("/l".into(), "/r".into());
            idx.files.insert(
                "a.txt".to_string(),
                SyncIndexEntry {
                    size: 100,
                    modified: Some(modified),
                    is_dir: false,
                    uploaded_at: None,
                },
            );
            let options = CompareOptions {
                compare_timestamp: true,
                compare_size: true,
                ..Default::default()
            };
            let report = classify_with_summary(file.clone(), file.clone(), &options, Some(&idx));
            assert_eq!(report.mirrored.len(), learned, "{modified}");
            let settled = modified != UNSETTLED_BASELINE;
            assert_eq!(report.differences.is_empty(), settled, "{modified}");
        }
    }

    /// What does not count as an edit of the only copy left: the date of a
    /// folder, the size of an encrypted file, a listing without dates.
    #[test]
    fn an_unproven_edit_leaves_the_deletion_alone() {
        let then = Utc::now();
        let later = then + chrono::Duration::seconds(100);
        let entry = |is_dir| SyncIndexEntry {
            size: if is_dir { 0 } else { 100 },
            modified: Some(then),
            is_dir,
            uploaded_at: None,
        };
        let mut idx = SyncIndex::new("/l".into(), "/r".into());
        idx.files.insert("folder".to_string(), entry(true));
        idx.files.insert("sealed.bin".to_string(), entry(false));
        idx.files.insert("undated.txt".to_string(), entry(false));
        let folder = FileInfo {
            modified: Some(later),
            ..mk_dir_info("folder")
        };
        for (left, compare_size, proven) in [
            (folder, true, false),
            (mk_file_info("sealed.bin", 164, Some(then)), false, false),
            (mk_file_info("undated.txt", 100, None), true, false),
            (mk_file_info("undated.txt", 101, None), true, true),
            (mk_file_info("undated.txt", 100, Some(later)), true, true),
        ] {
            let options = CompareOptions {
                compare_timestamp: true,
                compare_size,
                ..Default::default()
            };
            let only = HashMap::from([(left.name.clone(), left.clone())]);
            for (local, remote) in [
                (only.clone(), HashMap::new()),
                (HashMap::new(), only.clone()),
            ] {
                let here = !local.is_empty();
                let rows = build_comparison_results_with_index(local, remote, &options, Some(&idx));
                assert_eq!(
                    rows[0].previously_synced, !proven,
                    "{} {}, here: {here}",
                    left.name, left.size
                );
            }
        }
    }

    /// Why no download may leave a truncated file in place: shorter than the
    /// good copy and newer than it, it goes up over that copy when the two
    /// have no history.
    #[test]
    fn a_truncated_download_left_in_place_would_go_up_over_the_good_copy() {
        let good = Utc::now();
        let truncated = good + chrono::Duration::seconds(100);
        let one = |size, at| HashMap::from([("a".to_string(), mk_file_info("a", size, Some(at)))]);
        let options = CompareOptions {
            compare_timestamp: true,
            compare_size: true,
            ..Default::default()
        };
        let rows = build_comparison_results(one(10, truncated), one(100, good), &options);
        let (row, both) = (&rows[0], CompareDirection::Bidirectional);
        assert_eq!(
            decide_sync_action(&row.status, &both, row.previously_synced, true),
            SyncAction::Upload
        );
    }

    #[test]
    fn test_non_regression_bidir_newer_still_uploads() {
        // A changed file (LocalNewer) must still Upload even with index present
        let mut local: HashMap<String, FileInfo> = HashMap::new();
        let mut remote: HashMap<String, FileInfo> = HashMap::new();
        let t1 = Utc::now();
        let t2 = t1 + chrono::Duration::seconds(100);

        local.insert("a.txt".to_string(), mk_file_info("a.txt", 100, Some(t2)));
        remote.insert("a.txt".to_string(), mk_file_info("a.txt", 100, Some(t1)));

        let mut idx = SyncIndex::new("/l".into(), "/r".into());
        idx.files.insert(
            "a.txt".to_string(),
            SyncIndexEntry {
                size: 100,
                modified: Some(t1),
                is_dir: false,
                uploaded_at: None,
            },
        );

        let opts = CompareOptions {
            compare_timestamp: true,
            compare_size: true,
            ..Default::default()
        };
        let results = build_comparison_results_with_index(local, remote, &opts, Some(&idx));
        let c = results.iter().find(|c| c.relative_path == "a.txt").unwrap();
        assert_eq!(c.status, SyncStatus::LocalNewer);
        assert_eq!(
            decide_sync_action(
                &c.status,
                &CompareDirection::Bidirectional,
                c.previously_synced,
                true,
            ),
            SyncAction::Upload
        );
    }

    // ============================================================
    // Compare percentage: the summary travels, not the rows
    // ============================================================

    /// The user repro behind the "always 100% out of sync" report: two files
    /// on the left, one of them (identical) on the right. The differences
    /// vector still carries a single row (identical files are not emitted),
    /// but the summary counts the file the rows omit, so the caller can
    /// report one difference out of two examined entries (50% by count).
    #[test]
    fn test_compare_report_counts_the_identical_files_its_rows_omit() {
        let now = Utc::now();
        let mut local: HashMap<String, FileInfo> = HashMap::new();
        let mut remote: HashMap<String, FileInfo> = HashMap::new();
        local.insert("a.txt".to_string(), mk_file_info("a.txt", 100, Some(now)));
        local.insert("b.txt".to_string(), mk_file_info("b.txt", 300, Some(now)));
        remote.insert("a.txt".to_string(), mk_file_info("a.txt", 100, Some(now)));

        let opts = CompareOptions {
            compare_timestamp: true,
            compare_size: true,
            ..Default::default()
        };
        let report = classify_with_summary(local, remote, &opts, None);

        assert_eq!(
            report.differences.len(),
            1,
            "identical files stay out of the rows"
        );
        assert_eq!(report.differences[0].relative_path, "b.txt");
        assert_eq!(report.summary.examined_count, 2);
        assert_eq!(report.summary.identical_count, 1);
        assert_eq!(
            report.differences.len() as u64,
            report.summary.examined_count - report.summary.identical_count,
            "rows plus identical files cover every examined entry"
        );
    }

    /// Byte twin of the repro above: the missing 300-byte file over 400
    /// examined bytes reads as 75% out of sync, not 100%.
    #[test]
    fn test_compare_report_bytes_cover_the_identical_files_its_rows_omit() {
        let now = Utc::now();
        let mut local: HashMap<String, FileInfo> = HashMap::new();
        let mut remote: HashMap<String, FileInfo> = HashMap::new();
        local.insert("a.txt".to_string(), mk_file_info("a.txt", 100, Some(now)));
        local.insert("b.txt".to_string(), mk_file_info("b.txt", 300, Some(now)));
        remote.insert("a.txt".to_string(), mk_file_info("a.txt", 100, Some(now)));

        let opts = CompareOptions {
            compare_timestamp: true,
            compare_size: true,
            ..Default::default()
        };
        let report = classify_with_summary(local, remote, &opts, None);

        assert_eq!(report.summary.examined_bytes, 400);
        assert_eq!(report.summary.identical_bytes, 100);
    }

    /// An empty pair examines nothing: the caller renders no percentage
    /// instead of dividing by zero.
    #[test]
    fn test_compare_report_summary_is_zero_on_an_empty_pair() {
        let opts = CompareOptions::default();
        let report = classify_with_summary(HashMap::new(), HashMap::new(), &opts, None);

        assert!(report.differences.is_empty());
        assert_eq!(report.summary.examined_count, 0);
        assert_eq!(report.summary.identical_count, 0);
        assert_eq!(report.summary.examined_bytes, 0);
        assert_eq!(report.summary.identical_bytes, 0);
    }

    /// Excluded paths are not examined, so they must not inflate the summary:
    /// a tree whose only content is ignored reads as empty, not as identical.
    #[test]
    fn test_compare_report_summary_skips_excluded_paths() {
        let now = Utc::now();
        let mut local: HashMap<String, FileInfo> = HashMap::new();
        let mut remote: HashMap<String, FileInfo> = HashMap::new();
        local.insert(
            "node_modules/dep/index.js".to_string(),
            mk_file_info("index.js", 50, Some(now)),
        );
        remote.insert(
            "node_modules/dep/index.js".to_string(),
            mk_file_info("index.js", 50, Some(now)),
        );

        let opts = CompareOptions {
            compare_timestamp: true,
            compare_size: true,
            exclude_patterns: vec!["node_modules".to_string()],
            ..Default::default()
        };
        let report = classify_with_summary(local, remote, &opts, None);

        assert!(report.differences.is_empty());
        assert_eq!(report.summary.examined_count, 0);
        assert_eq!(report.summary.identical_count, 0);
        assert_eq!(report.summary.examined_bytes, 0);
    }
    /// Versioned backup: the backup folder is invisible to the compare on
    /// both sides. On the destination, a second Mirror run would otherwise
    /// list the old copies as orphans and delete them; on the source, a
    /// Backup would upload them. A folder of the same name deeper in the tree
    /// is ordinary data.
    #[test]
    fn test_compare_skips_the_backup_folder_on_both_sides_only_at_the_root() {
        let now = Utc::now();
        let mut local: HashMap<String, FileInfo> = HashMap::new();
        let mut remote: HashMap<String, FileInfo> = HashMap::new();
        local.insert(
            ".aeroftp-versions/20260925T070000Z/a.txt".to_string(),
            mk_file_info("a.txt", 10, Some(now)),
        );
        remote.insert(
            ".aeroftp-versions/20260925T070000Z/b.txt".to_string(),
            mk_file_info("b.txt", 20, Some(now)),
        );
        remote.insert(
            ".aeroftp-versions".to_string(),
            mk_file_info(".aeroftp-versions", 0, Some(now)),
        );
        local.insert(
            "docs/.aeroftp-versions/keep.txt".to_string(),
            mk_file_info("keep.txt", 5, Some(now)),
        );

        let opts = CompareOptions {
            exclude_patterns: vec![],
            backup_dir: Some(".aeroftp-versions".to_string()),
            ..Default::default()
        };
        let report = classify_with_summary(local.clone(), remote.clone(), &opts, None);
        let paths: Vec<&str> = report
            .differences
            .iter()
            .map(|d| d.relative_path.as_str())
            .collect();
        assert_eq!(paths, vec!["docs/.aeroftp-versions/keep.txt"]);

        let flat = build_comparison_results(local, remote, &opts);
        let paths: Vec<&str> = flat.iter().map(|d| d.relative_path.as_str()).collect();
        assert_eq!(paths, vec!["docs/.aeroftp-versions/keep.txt"]);
    }

    /// A nested backup folder (`history/versions`): the folder it sits in,
    /// present on the destination only, used to keep its row, and a Mirror
    /// mapped that row to one recursive delete of `history`, backups
    /// included. The row is left out; the ordinary files in `history` keep
    /// their own rows, so they are still synced one by one.
    #[test]
    fn test_compare_leaves_out_the_folders_a_nested_backup_folder_sits_in() {
        let now = Utc::now();
        let local: HashMap<String, FileInfo> = HashMap::new();
        let mut remote: HashMap<String, FileInfo> = HashMap::new();
        remote.insert("history".to_string(), mk_dir_info("history"));
        remote.insert("history/versions".to_string(), mk_dir_info("versions"));
        remote.insert(
            "history/versions/20260925T070000Z/a.txt".to_string(),
            mk_file_info("a.txt", 10, Some(now)),
        );
        remote.insert(
            "history/notes.txt".to_string(),
            mk_file_info("notes.txt", 4, Some(now)),
        );
        remote.insert("historyX".to_string(), mk_dir_info("historyX"));
        let opts = CompareOptions {
            exclude_patterns: vec![],
            backup_dir: Some("history/versions".to_string()),
            ..Default::default()
        };
        let mut paths: Vec<String> =
            classify_with_summary(HashMap::new(), remote.clone(), &opts, None)
                .differences
                .into_iter()
                .map(|d| d.relative_path)
                .collect();
        paths.sort();
        assert_eq!(paths, ["history/notes.txt", "historyX"]);
        let mut flat: Vec<String> = build_comparison_results(local, remote, &opts)
            .into_iter()
            .map(|d| d.relative_path)
            .collect();
        flat.sort();
        assert_eq!(flat, ["history/notes.txt", "historyX"]);
    }

    /// The Plan tab's own patterns reach the compare: a file that exists only
    /// on the remote and matches one is not listed, so Mirror cannot delete it.
    #[test]
    fn test_compare_drops_a_remote_only_file_matching_a_user_pattern() {
        let now = Utc::now();
        let local: HashMap<String, FileInfo> = HashMap::new();
        let mut remote: HashMap<String, FileInfo> = HashMap::new();
        remote.insert(
            "logs/app.log".to_string(),
            mk_file_info("app.log", 7, Some(now)),
        );
        remote.insert(
            "keep.txt".to_string(),
            mk_file_info("keep.txt", 7, Some(now)),
        );
        let opts = CompareOptions {
            exclude_patterns: vec!["*.log".to_string()],
            ..Default::default()
        };
        let report = classify_with_summary(local, remote, &opts, None);
        let paths: Vec<&str> = report
            .differences
            .iter()
            .map(|d| d.relative_path.as_str())
            .collect();
        assert_eq!(paths, vec!["keep.txt"]);
    }

    #[test]
    fn test_compare_options_refuse_an_invalid_backup_folder() {
        let opts = CompareOptions {
            backup_dir: Some("../out".to_string()),
            ..Default::default()
        };
        assert!(opts.parsed_backup_dir().is_err());
        assert!(CompareOptions::default()
            .parsed_backup_dir()
            .unwrap()
            .is_none());
    }

    #[test]
    fn compare_converged_files_ignore_an_old_baseline_but_not_real_changes() {
        let now = Utc::now();
        let old = now - chrono::Duration::hours(1);
        let file = mk_file_info("a", 18, Some(now));
        let mut index = SyncIndex::new("/l".into(), "/r".into());
        index.files.insert(
            "a".into(),
            SyncIndexEntry {
                size: 3,
                modified: Some(old),
                is_dir: false,
                uploaded_at: None,
            },
        );
        let classify = |remote: FileInfo, options: &CompareOptions| {
            classify_with_summary(
                HashMap::from([("a".into(), file.clone())]),
                HashMap::from([("a".into(), remote)]),
                options,
                Some(&index),
            )
        };
        let report = classify(file.clone(), &CompareOptions::default());
        assert!(report.differences.is_empty());
        assert_eq!(report.summary.identical_count, 1);
        let different = FileInfo {
            size: 19,
            ..file.clone()
        };
        assert_eq!(
            classify(different, &CompareOptions::default()).differences[0].status,
            SyncStatus::Conflict
        );
        let size_only = CompareOptions {
            modify_window: ModifyWindow::LEGACY_FTP,
            ..Default::default()
        };
        assert_eq!(
            classify(file.clone(), &size_only).differences[0].status,
            SyncStatus::Conflict
        );
        for opts in [
            CompareOptions {
                compare_timestamp: false,
                ..Default::default()
            },
            CompareOptions {
                compare_size: false,
                ..Default::default()
            },
        ] {
            assert!(!current_pair_converged(&file, &file, &opts));
        }
        assert!(!current_pair_converged(
            &file,
            &FileInfo {
                modified: None,
                ..file.clone()
            },
            &CompareOptions::default()
        ));
    }

    #[test]
    fn compare_convergence_preserves_a_trusted_unsettled_upload_baseline() {
        let file = FileInfo {
            checksum: Some("a".repeat(64)),
            checksum_alg: Some("sha256".into()),
            ..mk_file_info(
                "a",
                7,
                Some(DateTime::<Utc>::from_timestamp(1_750_000_003, 0).unwrap()),
            )
        };
        let mut index = SyncIndex::new("/l".into(), "/r".into());
        index.files.insert(
            "a".into(),
            SyncIndexEntry {
                size: file.size,
                modified: Some(UNSETTLED_BASELINE),
                is_dir: false,
                uploaded_at: None,
            },
        );
        let classify = |index: &SyncIndex, options: &CompareOptions| {
            classify_with_summary(
                HashMap::from([("a".into(), file.clone())]),
                HashMap::from([("a".into(), file.clone())]),
                options,
                Some(index),
            )
        };
        for (options, expected) in [
            (CompareOptions::default(), SyncStatus::Conflict),
            (
                CompareOptions {
                    compare_size: false,
                    ..Default::default()
                },
                SyncStatus::Conflict,
            ),
            (
                CompareOptions {
                    modify_window: ModifyWindow::LEGACY_FTP,
                    ..Default::default()
                },
                // Size-only remote comparison cannot detect a same-size
                // remote change, but must still see the local edit.
                SyncStatus::LocalNewer,
            ),
            (
                CompareOptions {
                    compare_checksum: true,
                    strict_checksum: true,
                    ..Default::default()
                },
                SyncStatus::Conflict,
            ),
        ] {
            let report = classify(&index, &options);
            assert_eq!(report.differences.len(), 1);
            assert_eq!(report.differences[0].status, expected, "{options:?}");
            assert!(report.differences[0].previously_synced);
            assert_eq!(report.summary.identical_count, 0);
        }

        // Quarantined equal pairs remain visible until explicit recovery.
        fence_index(
            &mut index,
            &HashMap::from([("a".to_string(), "token".to_string())]),
        );
        let report = classify(&index, &CompareOptions::default());
        assert_eq!(report.differences.len(), 1);
        assert_eq!(report.differences[0].status, SyncStatus::Conflict);
        assert_eq!(report.summary.identical_count, 0);

        // A successful resend replaces the marker and can converge normally.
        index.unverified_keys.clear();
        index.pending_recovery_keys.clear();
        index.files.get_mut("a").unwrap().modified = file.modified;
        let report = classify(&index, &CompareOptions::default());
        assert!(report.differences.is_empty());
        assert_eq!(report.summary.identical_count, 1);
    }

    #[test]
    fn compare_convergence_requires_compatible_hashes_and_honors_strict_mode() {
        let opts = CompareOptions {
            compare_checksum: true,
            strict_checksum: true,
            ..Default::default()
        };
        let file = FileInfo {
            checksum: Some("a".repeat(64)),
            checksum_alg: Some("sha256".into()),
            ..mk_file_info("a", 18, Some(Utc::now()))
        };
        assert!(current_pair_converged(&file, &file, &opts));
        for other in [
            FileInfo {
                checksum: None,
                ..file.clone()
            },
            FileInfo {
                checksum_alg: None,
                ..file.clone()
            },
            FileInfo {
                checksum_alg: Some("md5".into()),
                ..file.clone()
            },
            FileInfo {
                checksum: Some("b".repeat(64)),
                ..file.clone()
            },
        ] {
            assert!(!current_pair_converged(&file, &other, &opts));
        }
        let mut index = SyncIndex::new("/l".into(), "/r".into());
        index.files.insert(
            "a".into(),
            SyncIndexEntry {
                size: file.size,
                modified: file.modified,
                is_dir: false,
                uploaded_at: None,
            },
        );
        for other in [
            FileInfo {
                checksum: None,
                ..file.clone()
            },
            FileInfo {
                checksum: Some("b".repeat(64)),
                ..file.clone()
            },
        ] {
            let report = classify_with_summary(
                HashMap::from([("a".into(), file.clone())]),
                HashMap::from([("a".into(), other)]),
                &opts,
                Some(&index),
            );
            assert_eq!(report.differences[0].status, SyncStatus::Conflict);
        }
    }

    #[test]
    fn compare_zero_byte_files_are_never_identical_to_directories() {
        let file = mk_file_info("collision", 0, None);
        let dir = mk_dir_info("collision");
        let opts = CompareOptions::default();
        let index = SyncIndex::new("/l".into(), "/r".into());
        for (left, right) in [(&file, &dir), (&dir, &file)] {
            assert_eq!(
                compare_file_pair(Some(left), Some(right), &opts),
                SyncStatus::Conflict
            );
            for baseline in [None, Some(&index)] {
                let report = classify_with_summary(
                    HashMap::from([("collision".into(), left.clone())]),
                    HashMap::from([("collision".into(), right.clone())]),
                    &opts,
                    baseline,
                );
                assert_eq!(report.differences[0].status, SyncStatus::Conflict);
                assert_eq!(report.summary.identical_count, 0);
            }
        }
    }
}

#[cfg(test)]
mod profile_history_tests {
    use super::*;

    /// The index and journal live under the data root, which reads
    /// `XDG_CONFIG_HOME` in tests: another test setting it between a save and
    /// a load here moved the files under this test. Holds the env lock and
    /// pins the root to a folder of this test; on drop, a panic included,
    /// the variable is put back as it was (set or absent) before the lock is
    /// released (review on #1712, D6).
    struct IsolatedDataRoot {
        previous: Option<std::ffi::OsString>,
        _root: tempfile::TempDir,
        _env: Option<std::sync::MutexGuard<'static, ()>>,
    }

    impl Drop for IsolatedDataRoot {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
                None => std::env::remove_var("XDG_CONFIG_HOME"),
            }
        }
    }

    fn isolated_data_root() -> IsolatedDataRoot {
        pinned_data_root(Some(crate::test_env::lock()))
    }

    /// The data root pinned under `env`, the env lock (`None`: the caller
    /// holds it).
    fn pinned_data_root(env: Option<std::sync::MutexGuard<'static, ()>>) -> IsolatedDataRoot {
        let previous = std::env::var_os("XDG_CONFIG_HOME");
        let root = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", root.path());
        IsolatedDataRoot {
            previous,
            _root: root,
            _env: env,
        }
    }

    /// D6: the data root of a history test is put back as it was, set or
    /// absent, when the test ends, a panic included.
    #[test]
    fn a_history_test_puts_the_data_root_back() {
        let _env = crate::test_env::lock();
        let before = std::env::var_os("XDG_CONFIG_HOME");
        for previous in [None, Some(std::ffi::OsString::from("/aeroftp-test/kept"))] {
            match &previous {
                Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
                None => std::env::remove_var("XDG_CONFIG_HOME"),
            }
            let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _root = pinned_data_root(None);
                assert_ne!(std::env::var_os("XDG_CONFIG_HOME"), previous);
                panic!("synthetic test failure");
            }));
            assert!(panicked.is_err());
            assert_eq!(std::env::var_os("XDG_CONFIG_HOME"), previous);
        }
        match before {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
    }

    /// Requested 79, point e: two profiles that sync the same pair of
    /// folders on different servers share one index file. An index another
    /// profile wrote is no baseline: read as one, bisync takes a file only
    /// this side holds for one deleted on the other, and deletes it here.
    /// Two profiles share the roots and profile `p2` owns the saved index,
    /// while `p1`'s interrupted transfer left an intent pending on the pair.
    /// `p1` reads no baseline of `p2`, but keeps the recovery: its equal pair
    /// is an interrupted sync to resolve, never `Identical`.
    #[test]
    fn another_profiles_index_keeps_the_pending_recovery_of_this_one() {
        let _data_root = isolated_data_root();
        let local_root = format!("/aeroftp-test/{}", uuid::Uuid::new_v4());
        let mut index = SyncIndex::new(local_root.clone(), "/docs".to_string());
        index.profile_id = Some("p2".to_string());
        index.files.insert(
            "theirs.txt".to_string(),
            SyncIndexEntry {
                size: 5,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        save_sync_index(&index).unwrap();
        let tokens = begin_sync_intents(&local_root, "/docs", &["same.txt".to_string()]).unwrap();
        let ours = load_sync_index_for_profile(&local_root, "/docs", Some("p1")).unwrap();
        // Retire the intent and remove the index before asserting.
        save_sync_index_with_intents(&index, &tokens).unwrap();
        remove_sync_index(&local_root, "/docs");

        let ours = ours.expect("a recovery-only view");
        assert!(ours.files.is_empty(), "no baseline of the other profile");
        assert_eq!(ours.profile_id.as_deref(), Some("p1"));
        assert!(ours.pending_recovery_keys.contains("same.txt"));
        let info = FileInfo {
            name: "same.txt".into(),
            path: "same.txt".into(),
            size: 4,
            modified: Some(Utc::now()),
            is_dir: false,
            checksum: None,
            checksum_alg: None,
        };
        let rows = build_comparison_results_with_index(
            HashMap::from([("same.txt".into(), info.clone())]),
            HashMap::from([("same.txt".into(), info)]),
            &CompareOptions::default(),
            Some(&ours),
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, SyncStatus::Conflict);
    }

    #[test]
    fn an_index_of_another_profile_is_no_baseline_and_deletes_nothing() {
        let _data_root = isolated_data_root();
        assert!(!history_serves(Some("p2"), Some("p1")));
        assert!(history_serves(Some("p1"), Some("p1")));
        // A history that records no profile serves as before; a caller that
        // knows no profile filters nothing.
        assert!(history_serves(None, Some("p1")));
        assert!(history_serves(Some("p2"), None));

        let local_root = format!("/aeroftp-test/{}", uuid::Uuid::new_v4());
        let mut index = SyncIndex::new(local_root.clone(), "/docs".to_string());
        index.profile_id = Some("p2".to_string());
        index.files.insert(
            "only-here.txt".to_string(),
            SyncIndexEntry {
                size: 5,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        save_sync_index(&index).unwrap();
        let ours = load_sync_index_for_profile(&local_root, "/docs", Some("p1")).unwrap();
        let theirs = load_sync_index_for_profile(&local_root, "/docs", Some("p2")).unwrap();
        remove_sync_index(&local_root, "/docs");
        assert!(ours.is_none());
        assert!(theirs.is_some());

        let local = HashMap::from([(
            "only-here.txt".to_string(),
            FileInfo {
                name: "only-here.txt".to_string(),
                path: format!("{local_root}/only-here.txt"),
                size: 5,
                modified: None,
                is_dir: false,
                checksum: None,
                checksum_alg: None,
            },
        )]);
        let decide = |baseline: Option<&SyncIndex>| {
            let compared = build_comparison_results_with_index(
                local.clone(),
                HashMap::new(),
                &CompareOptions::default(),
                baseline,
            );
            let row = &compared[0];
            decide_sync_action(
                &row.status,
                &CompareDirection::Bidirectional,
                row.previously_synced,
                false,
            )
        };
        // What the other profile's index would do, and what this one does.
        assert_eq!(decide(theirs.as_ref()), SyncAction::DeleteLocal);
        assert_eq!(decide(ours.as_ref()), SyncAction::Upload);
    }

    /// Review on #1712: a GUI sync save records the folder binding the
    /// backend derived from the native connection (`save_sync_index_from_page`
    /// stamps it over the page's index, which carries none), so the history
    /// serves the same-folder AeroCloud run that follows and a both-sides
    /// change is still a Conflict, not a silent RemoteNewer.
    #[test]
    fn a_gui_index_save_records_the_dav_folder_binding() {
        let _data_root = isolated_data_root();
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "sync::profile_history_tests::a_gui_index_save_records_the_dav_folder_binding",
        ) {
            return;
        }
        use crate::credential_store::CredentialStore;
        let _guard = crate::user_partitions::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic GUI sync fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic GUI sync fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        let host = "https://dav.jianguoyun.com/dav";
        let profile = serde_json::json!({
            "id": "p1", "name": "dav", "protocol": "webdav", "providerId": "jianguoyun",
            "host": host, "username": "u", "initialPath": "/dav/", "jianguoyunDavFolder": "present",
        });
        store
            .store(
                "config_server_profiles",
                &serde_json::json!([profile]).to_string(),
            )
            .unwrap();
        let config = crate::providers::ProviderConfig {
            provider_type: crate::providers::ProviderType::WebDav,
            name: "dav".into(),
            host: host.into(),
            port: Some(443),
            username: Some("u".into()),
            initial_path: Some("/dav/".into()),
            password: None,
            extra: HashMap::new(),
        };
        // The binding the GUI connection captured when it was installed.
        let connection = crate::cloud_provider_factory::gui_dav_folder_at_connect(
            Some(&config),
            Some("p1"),
            None,
        );
        // Another connection records absence while this GUI still serves
        // /dav/, then an auto-lock empties the vault cache before the save.
        assert_eq!(
            crate::jianguoyun_dav_folder::record(&store, None, &profile, false),
            Ok(crate::jianguoyun_dav_folder::Recorded::Written)
        );
        CredentialStore::clear_cache();
        // Reread at save time, the profile no longer tells the folder: the
        // connection's own binding does.
        assert_eq!(
            crate::cloud_provider_factory::gui_dav_folder_at_connect(
                Some(&config),
                Some("p1"),
                None
            ),
            crate::cloud_provider_factory::GuiDavFolder::Unknown
        );
        let binding = connection.recorded().unwrap();
        assert_eq!(binding.as_deref(), Some("/dav/"));
        let local_root = format!("/aeroftp-test/{}", uuid::Uuid::new_v4());
        let t0 = chrono::DateTime::parse_from_rfc3339("2026-09-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        // The index as the page sends it: no `dav_folder` at all.
        let mut page_index = SyncIndex::new(local_root.clone(), "/docs".to_string());
        page_index.profile_id = Some("p1".to_string());
        page_index.files.insert(
            "f.txt".to_string(),
            serde_json::from_value(serde_json::json!({
                "size": 10,
                "modified": "2026-09-25T12:00:00Z",
                "is_dir": false
            }))
            .unwrap(),
        );
        assert_eq!(page_index.dav_folder, None);
        save_sync_index_from_page(
            &page_index,
            &[],
            &[],
            "target-v1:gui-test",
            binding.as_deref(),
        )
        .unwrap();
        let loaded = load_sync_index_for_profile(&local_root, "/docs", Some("p1"))
            .unwrap()
            .expect("the GUI save");
        remove_sync_index(&local_root, "/docs");

        assert_eq!(loaded.dav_folder.as_deref(), Some("/dav/"));
        assert!(loaded.files.contains_key("f.txt"));

        assert!(!history_serves_dav_folder(
            loaded.dav_folder.as_deref(),
            Some(&DavFolderTarget {
                opened: "/".into(),
                before_probe: "/".into()
            })
        ));
        // The AeroCloud run opening the same folder accepts the history...
        let current = DavFolderTarget {
            opened: "/dav/".to_string(),
            before_probe: "/".to_string(),
        };
        let bound = bind_index_to_dav_folder(Some(loaded), Some(&current))
            .expect("the same-folder history serves");
        assert!(bound.files.contains_key("f.txt"));

        // ...and a change on both sides since that baseline is a Conflict.
        let info = |size: u64, modified: chrono::DateTime<Utc>| FileInfo {
            name: "f.txt".into(),
            path: "f.txt".into(),
            size,
            modified: Some(modified),
            is_dir: false,
            checksum: None,
            checksum_alg: None,
        };
        let rows = build_comparison_results_with_index(
            HashMap::from([(
                "f.txt".to_string(),
                info(12, t0 + chrono::Duration::seconds(3600)),
            )]),
            HashMap::from([(
                "f.txt".to_string(),
                info(11, t0 + chrono::Duration::seconds(60)),
            )]),
            &CompareOptions::default(),
            Some(&bound),
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].status,
            SyncStatus::Conflict,
            "both sides changed since the GUI baseline"
        );
    }
    /// Review on #1712 (O1): an AeroCloud history of `/dav/` records no
    /// target, so binding it to the GUI target alone keeps it when the GUI
    /// reopens the account root. Used as the baseline of `/`, it turns a
    /// local change into a remote one: local and baseline 10 bytes at t0,
    /// the root's remote file 11 bytes at t0 - 60 s compares RemoteNewer,
    /// where with no foreign history it is LocalNewer. The GUI reader binds
    /// the history to the folder the connection opened too, and keeps the
    /// read point and the recovery fence of the discarded history.
    #[test]
    fn an_aerocloud_dav_history_never_turns_a_gui_root_compare_around() {
        let _data_root = isolated_data_root();
        let local_root = format!("/aeroftp-test/{}", uuid::Uuid::new_v4());
        let t0 = chrono::DateTime::parse_from_rfc3339("2026-12-01T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        // What an AeroCloud run of `/dav/` publishes: its folder, no target.
        let mut aerocloud = SyncIndex::new(local_root.clone(), "/docs".to_string());
        aerocloud.profile_id = Some("p1".to_string());
        aerocloud.dav_folder = Some("/dav/".to_string());
        aerocloud.files.insert(
            "f.txt".to_string(),
            SyncIndexEntry {
                size: 10,
                modified: Some(t0),
                is_dir: false,
                uploaded_at: None,
            },
        );
        save_sync_index(&aerocloud).unwrap();
        // An interrupted transfer of this pair, still fenced.
        let tokens =
            begin_sync_intents(&local_root, "/docs", &["pending.txt".to_string()]).unwrap();
        let target = "target-v1:gui-root";
        let root = DavFolderTarget {
            opened: "/".to_string(),
            before_probe: "/".to_string(),
        };
        let same = DavFolderTarget {
            opened: "/dav/".to_string(),
            before_probe: "/".to_string(),
        };
        let by_target = load_sync_index_for_target(&local_root, "/docs", Some("p1"), target);
        let at_root = load_gui_sync_index(&local_root, "/docs", Some("p1"), target, Some(&root));
        let at_dav = load_gui_sync_index(&local_root, "/docs", Some("p1"), target, Some(&same));
        let local_pair = load_gui_sync_index(&local_root, "/docs", Some("p1"), target, None);
        let raw = load_sync_index_for_profile(&local_root, "/docs", Some("p1")).unwrap();
        save_sync_index_with_intents(&aerocloud, &tokens).unwrap();
        remove_sync_index(&local_root, "/docs");
        let (by_target, at_root, at_dav, local_pair, raw) = (
            by_target.unwrap().unwrap(),
            at_root.unwrap().unwrap(),
            at_dav.unwrap().unwrap(),
            local_pair.unwrap().unwrap(),
            raw.unwrap(),
        );

        let info = |size: u64, modified: chrono::DateTime<Utc>| FileInfo {
            name: "f.txt".into(),
            path: "f.txt".into(),
            size,
            modified: Some(modified),
            is_dir: false,
            checksum: None,
            checksum_alg: None,
        };
        let status = |baseline: Option<&SyncIndex>| {
            let rows = build_comparison_results_with_index(
                HashMap::from([("f.txt".to_string(), info(10, t0))]),
                HashMap::from([(
                    "f.txt".to_string(),
                    info(11, t0 - chrono::Duration::seconds(60)),
                )]),
                &CompareOptions::default(),
                baseline,
            );
            assert_eq!(rows.len(), 1);
            rows[0].status.clone()
        };
        // The oracle: with no foreign history, the local file is newer.
        assert_eq!(status(None), SyncStatus::LocalNewer);
        // The fixture reaches the defect: bound to the target only, the
        // `/dav/` history keeps its file and turns the comparison around.
        assert!(by_target.files.contains_key("f.txt"));
        assert_eq!(status(Some(&by_target)), SyncStatus::RemoteNewer);

        // The GUI reader at the account root: no baseline of `/dav/`.
        assert!(at_root.files.is_empty());
        assert_eq!(status(Some(&at_root)), SyncStatus::LocalNewer);
        // Its read point and the fence of the interrupted transfer stay.
        assert_eq!(at_root.read_seq, raw.read_seq);
        assert!(at_root.read_seq.is_some());
        assert!(at_root.pending_recovery_keys.contains("pending.txt"));
        assert_eq!(at_root.profile_id.as_deref(), Some("p1"));

        // Control: the same folder keeps its history, untrusted for deletion
        // as any history with no target.
        assert!(at_dav.files.contains_key("f.txt"));
        assert!(at_dav.history_only_keys.contains("f.txt"));
        assert_eq!(status(Some(&at_dav)), SyncStatus::RemoteNewer);
        // Control: a connection with no binding never serves a probed history.
        assert!(local_pair.files.is_empty());
        assert!(local_pair.pending_recovery_keys.contains("pending.txt"));
    }

    /// Review on #1712 (O1, inverse): a history made before the folder was
    /// recorded serves the GUI only when the connection opened the folder
    /// the profile opened before the probe; a history recorded at the root
    /// never serves `/dav/`.
    #[test]
    fn an_unbound_or_root_history_serves_only_its_folder_in_the_gui() {
        let _data_root = isolated_data_root();
        let local_root = format!("/aeroftp-test/{}", uuid::Uuid::new_v4());
        let mut legacy = SyncIndex::new(local_root.clone(), "/docs".to_string());
        legacy.profile_id = Some("p1".to_string());
        legacy.files.insert(
            "f.txt".to_string(),
            SyncIndexEntry {
                size: 1,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        save_sync_index(&legacy).unwrap();
        let root = DavFolderTarget {
            opened: "/".to_string(),
            before_probe: "/".to_string(),
        };
        let dav = DavFolderTarget {
            opened: "/dav/".to_string(),
            before_probe: "/".to_string(),
        };
        let legacy_at_root =
            load_gui_sync_index(&local_root, "/docs", Some("p1"), "t", Some(&root));
        let legacy_at_dav = load_gui_sync_index(&local_root, "/docs", Some("p1"), "t", Some(&dav));
        let mut at_root = legacy.clone();
        at_root.dav_folder = Some("/".to_string());
        save_sync_index(&at_root).unwrap();
        let root_at_dav = load_gui_sync_index(&local_root, "/docs", Some("p1"), "t", Some(&dav));
        let root_at_root = load_gui_sync_index(&local_root, "/docs", Some("p1"), "t", Some(&root));
        remove_sync_index(&local_root, "/docs");
        assert!(legacy_at_root.unwrap().unwrap().files.contains_key("f.txt"));
        assert!(legacy_at_dav.unwrap().is_none_or(|i| i.files.is_empty()));
        assert!(root_at_dav.unwrap().is_none_or(|i| i.files.is_empty()));
        assert!(root_at_root.unwrap().unwrap().files.contains_key("f.txt"));
    }
    /// Review on #1712 (M18): a history refused for its Jianguoyun folder or
    /// for its target is logged, and the line reaches the webview through
    /// the log bridge, so it names neither path of the pair: a configured
    /// folder can carry a token. The diagnostic itself stays.
    #[test]
    fn a_refused_history_is_logged_without_its_paths() {
        let _data_root = isolated_data_root();
        #[derive(Clone)]
        struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Sink {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buffer = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Sink(buffer.clone());
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || sink.clone())
            .finish();
        let local = "/home/u/access_token=local-secret-4711";
        let remote = "/backup/access_token=remote-secret-4712";
        let mut index = SyncIndex::new(local.to_string(), remote.to_string());
        index.dav_folder = Some("/dav/".to_string());
        index.target_identity = Some("target-a".to_string());
        let root = DavFolderTarget {
            opened: "/".to_string(),
            before_probe: "/".to_string(),
        };
        crate::log_capture::with_default(subscriber, || {
            assert!(bind_index_to_dav_folder(Some(index.clone()), Some(&root)).is_none());
            assert!(bind_index_to_target(Some(index), "target-b").is_none());
        });
        let logged = String::from_utf8(buffer.lock().unwrap().clone()).unwrap();
        assert!(
            logged.contains("made in another Jianguoyun folder"),
            "{logged}"
        );
        assert!(logged.contains("written for another target"), "{logged}");
        for secret in ["local-secret-4711", "remote-secret-4712", "access_token"] {
            assert!(!logged.contains(secret), "{secret} in {logged}");
        }
    }
}

#[cfg(test)]
mod sync_intent_tests {
    use super::*;

    #[test]
    fn archived_destination_loses_delete_authority_across_restart_and_stale_index_saves() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("local");
        let remote = dir.path().join("remote");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::create_dir_all(&remote).unwrap();
        std::fs::write(local.join("one"), b"live source").unwrap();
        std::fs::write(remote.join("one"), b"old destination").unwrap();
        let mut index = SyncIndex::new(
            local.to_string_lossy().into_owned(),
            remote.to_string_lossy().into_owned(),
        );
        index.files.insert(
            "one".into(),
            SyncIndexEntry {
                size: 11,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        let nfc = HashMap::from([("one".to_string(), vec!["one"])]);
        assert!(trusted_baseline_key(&index, &nfc, "one", "one").is_some());
        let db = dir.path().join("intents.db");
        let pair = index_filename(&index.local_path, &index.remote_path);
        let mut conn = intent_connection_in(&db).unwrap();
        let tokens = begin_intents_in(&mut conn, &pair, &["one".into()]).unwrap();
        // The fence commits BEFORE archive moves the live destination.
        let receipt = crate::sync_backup::archive_local(
            &remote,
            &crate::sync_backup::BackupDir::parse(".v").unwrap(),
            "stamp",
            "one",
        )
        .unwrap()
        .unwrap();
        assert!(!remote.join("one").exists());
        assert!(receipt.exists());
        drop(conn);
        let mut conn = intent_connection_in(&db).unwrap();
        let index_path = dir.path().join("index.json");
        // Even an old writer with no intent tokens cannot remove the fence.
        save_index_with_intents_in(&mut conn, &index_path, &index, &[]).unwrap();
        fence_index(&mut index, &pending_intents_in(&conn, &pair).unwrap());
        let previously_synced = trusted_baseline_key(&index, &nfc, "one", "one").is_some();
        assert!(!previously_synced);
        assert_eq!(
            decide_sync_action(
                &SyncStatus::LocalOnly,
                &CompareDirection::Bidirectional,
                previously_synced,
                false
            ),
            SyncAction::Upload
        );
        assert_eq!(
            decide_sync_action(
                &SyncStatus::RemoteOnly,
                &CompareDirection::Bidirectional,
                previously_synced,
                false
            ),
            SyncAction::Download
        );
        assert_eq!(std::fs::read(local.join("one")).unwrap(), b"live source");
        // A verified fresh transfer and its index retire this exact fence.
        std::fs::copy(local.join("one"), remote.join("one")).unwrap();
        save_index_with_intents_in(&mut conn, &index_path, &index, &tokens).unwrap();
        assert!(pending_intents_in(&conn, &pair).unwrap().is_empty());
    }

    #[test]
    fn legacy_archive_intent_is_imported_before_a_fresh_compare() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = intent_connection_in(&dir.path().join("intent.db")).unwrap();
        let mut index = SyncIndex::new("/local".into(), "/remote".into());
        index.files.insert(
            "one".into(),
            SyncIndexEntry {
                size: 1,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        let pair = index_filename(&index.local_path, &index.remote_path);
        let journal:SyncJournal=serde_json::from_value(serde_json::json!({
            "id":"legacy","created_at":"2026-11-11T00:00:00Z","updated_at":"2026-11-11T00:00:00Z",
            "local_path":"/local","remote_path":"/remote","direction":"bidirectional",
            "retry_policy":RetryPolicy::default(),"verify_policy":"none","completed":false,
            "entries":[{"relative_path":"one","action":"upload","status":"in_progress",
                "archive_state":"started","attempts":0,"last_error":null,"verified":null,"bytes_transferred":0}]
        })).unwrap();
        import_archive_intents(&conn, &pair, &journal).unwrap();
        fence_index(&mut index, &pending_intents_in(&conn, &pair).unwrap());
        let nfc = HashMap::from([("one".to_string(), vec!["one"])]);
        assert!(trusted_baseline_key(&index, &nfc, "one", "one").is_none());
        let fresh = begin_intents_in(&mut conn, &pair, &["one".into()]).unwrap();
        save_index_with_intents_in(&mut conn, &dir.path().join("index.json"), &index, &fresh)
            .unwrap();
        // A delayed legacy reader must not quarantine a newer verified write.
        import_archive_intents(&conn, &pair, &journal).unwrap();
        assert!(pending_intents_in(&conn, &pair).unwrap().is_empty());
    }

    #[test]
    fn unreadable_journal_or_database_preserves_all_baselines_without_delete_authority() {
        let dir = tempfile::tempdir().unwrap();
        let local = "/unreadable-local";
        let remote = "/unreadable-remote";
        std::fs::write(
            dir.path().join(journal_filename(local, remote)),
            b"{truncated",
        )
        .unwrap();
        let mut index = SyncIndex::new(local.into(), remote.into());
        for key in ["one", "untouched"] {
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
        let original = serde_json::to_vec(&index).unwrap();
        apply_intent_fences(&mut index, false, || {
            load_sync_journal_in(dir.path(), local, remote)?;
            Ok(HashMap::new())
        })
        .unwrap();
        assert_eq!(index.files.len(), 2);
        assert_eq!(index.unverified_keys.len(), 2);
        assert_eq!(serde_json::to_vec(&index).unwrap(), original);
        apply_intent_fences(&mut index, false, || Err("database busy".into())).unwrap();
        assert_eq!(index.files.len(), 2);
        assert_eq!(index.unverified_keys.len(), 2);
        let conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        let pair = index_filename(local, remote);
        insert_intent_fences(&conn, &pair, index.files.keys().cloned()).unwrap();
        // Once the corrupt journal is replaced, its durable quarantine remains.
        std::fs::remove_file(dir.path().join(journal_filename(local, remote))).unwrap();
        index.unverified_keys.clear();
        fence_index(&mut index, &pending_intents_in(&conn, &pair).unwrap());
        assert_eq!(index.unverified_keys.len(), 2);
    }

    /// A completed intent leaves an inactive row. An unreadable journal must
    /// still fence that path: otherwise a remote-only replacement keeps
    /// `previously_synced` and a bidirectional sync deletes it.
    #[test]
    fn an_unreadable_journal_fences_a_path_whose_intent_completed() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        let path = dir.path().join("index.json");
        let mut index = SyncIndex::new("/local".into(), "/remote".into());
        index.files.insert(
            "one".into(),
            SyncIndexEntry {
                size: 4,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        let pair = index_filename(&index.local_path, &index.remote_path);
        // A previous sync of `one` completed: its intent is retired.
        let tokens = begin_intents_in(&mut conn, &pair, &["one".into()]).unwrap();
        save_index_with_intents_in(&mut conn, &path, &index, &tokens).unwrap();
        assert!(pending_intents_in(&conn, &pair).unwrap().is_empty());
        // The live intent of another path keeps its token.
        let live = begin_intents_in(&mut conn, &pair, &["two".into()]).unwrap();

        let loaded = load_index_with_intents_in(&mut conn, &path, "/local", "/remote", || {
            Err("journal unreadable".into())
        })
        .unwrap()
        .expect("the saved index");
        assert!(loaded.unverified_keys.contains("one"));
        assert!(loaded.pending_recovery_keys.contains("one"));
        let pending = pending_intents_in(&conn, &pair).unwrap();
        assert_eq!(
            pending.get("two"),
            live.first(),
            "a live generation is kept"
        );

        // The replacement that exists only on the remote is downloaded,
        // never deleted.
        let rows = build_comparison_results_with_index(
            HashMap::new(),
            HashMap::from([(
                "one".into(),
                FileInfo {
                    name: "one".into(),
                    path: "one".into(),
                    size: 7,
                    modified: None,
                    is_dir: false,
                    checksum: None,
                    checksum_alg: None,
                },
            )]),
            &CompareOptions::default(),
            Some(&loaded),
        );
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].previously_synced);
        assert_eq!(
            decide_sync_action(
                &rows[0].status,
                &CompareDirection::Bidirectional,
                rows[0].previously_synced,
                false
            ),
            SyncAction::Download
        );
    }

    #[test]
    fn failed_quarantine_write_blocks_snapshot_even_when_database_reads_succeed() {
        let dir = tempfile::tempdir().unwrap();
        let conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        let mut index = SyncIndex::new("/local".into(), "/remote".into());
        index.files.insert(
            "one".into(),
            SyncIndexEntry {
                size: 4,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        let pair = index_filename(&index.local_path, &index.remote_path);
        conn.execute_batch("PRAGMA query_only=ON;").unwrap();
        let write = insert_intent_fences(&conn, &pair, index.files.keys().cloned());
        assert!(write.is_err());
        assert!(pending_intents_in(&conn, &pair).unwrap().is_empty());
        // This is the same strict loader boundary used before a new snapshot.
        assert!(apply_intent_fences(&mut index, true, || write.map(|_| HashMap::new())).is_err());
        assert!(index.files.contains_key("one"));
        assert!(index.unverified_keys.contains("one"));
    }

    #[test]
    fn completed_delete_fence_protects_a_new_remote_file_when_index_publish_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        let mut index = SyncIndex::new("/local".into(), "/remote".into());
        index.files.insert(
            "one".into(),
            SyncIndexEntry {
                size: 4,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        let pair = index_filename(&index.local_path, &index.remote_path);
        begin_intents_in(&mut conn, &pair, &["one".into()]).unwrap();
        // The delete completed, but a later timeout/load error skipped index
        // publication. A new object must download, never inherit the delete.
        fence_index(&mut index, &pending_intents_in(&conn, &pair).unwrap());
        let rows = build_comparison_results_with_index(
            HashMap::new(),
            HashMap::from([(
                "one".into(),
                FileInfo {
                    name: "one".into(),
                    path: "one".into(),
                    size: 7,
                    modified: None,
                    is_dir: false,
                    checksum: None,
                    checksum_alg: None,
                },
            )]),
            &CompareOptions::default(),
            Some(&index),
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(
            decide_sync_action(
                &rows[0].status,
                &CompareDirection::Bidirectional,
                rows[0].previously_synced,
                false
            ),
            SyncAction::Download
        );
    }

    #[test]
    fn identical_fenced_pair_requires_explicit_transfer_and_then_retires_its_fence() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        let mut index = SyncIndex::new("/local".into(), "/remote".into());
        index.files.insert(
            "one".into(),
            SyncIndexEntry {
                size: 4,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        let pair = index_filename(&index.local_path, &index.remote_path);
        // An abandoned writer can still complete: equal listing metadata is
        // not proof that it is safe to retire that writer's generation.
        begin_intents_in(&mut conn, &pair, &["one".into()]).unwrap();
        fence_index(&mut index, &pending_intents_in(&conn, &pair).unwrap());
        let info = FileInfo {
            name: "one".into(),
            path: "one".into(),
            size: 4,
            modified: Some(Utc::now()),
            is_dir: false,
            checksum: None,
            checksum_alg: None,
        };
        let rows = build_comparison_results_with_index(
            HashMap::from([("one".into(), info.clone())]),
            HashMap::from([("one".into(), info)]),
            &CompareOptions::default(),
            Some(&index),
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, SyncStatus::Conflict);
        assert!(rows[0].sync_reason.contains("choose a transfer direction"));
        let tokens = begin_intents_in(&mut conn, &pair, &["one".into()]).unwrap();
        save_index_with_intents_in(&mut conn, &dir.path().join("index.json"), &index, &tokens)
            .unwrap();
        assert!(pending_intents_in(&conn, &pair).unwrap().is_empty());
    }

    /// Publisher A holds a valid token for `x` and read an index that holds
    /// `y`. Publisher B then completes the deletion of `y` and publishes an
    /// index without it. A's save with its unchanged `x` token is refused, so
    /// `y` is not restored as a baseline; a fresh save publishes.
    #[test]
    fn a_stale_index_with_a_token_for_another_path_restores_no_deleted_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        let entry = SyncIndexEntry {
            size: 4,
            modified: None,
            is_dir: false,
            uploaded_at: None,
        };
        let mut with_y = SyncIndex::new("/local".into(), "/remote".into());
        with_y.files.insert("y".into(), entry.clone());
        let pair = index_filename("/local", "/remote");
        save_index_with_intents_in(&mut conn, &path, &with_y, &[]).unwrap();

        // A's run: its transfer of `x` begins, then it reads the index.
        let a_tokens = begin_intents_in(&mut conn, &pair, &["x".into()]).unwrap();
        let mut a_index = with_y.clone();
        a_index.files.insert("x".into(), entry.clone());
        // B deletes `y` and publishes.
        let b_tokens = begin_intents_in(&mut conn, &pair, &["y".into()]).unwrap();
        let without_y = SyncIndex::new("/local".into(), "/remote".into());
        save_index_with_intents_in(&mut conn, &path, &without_y, &b_tokens).unwrap();

        let stale = save_index_with_intents_in(&mut conn, &path, &a_index, &a_tokens);
        assert!(
            matches!(&stale, Err(message) if message.contains("compare again")),
            "{stale:?}"
        );
        let stored = read_sync_index_file(&path).unwrap().unwrap();
        assert!(
            !stored.files.contains_key("y"),
            "the deleted baseline stays gone"
        );
        assert!(
            pending_intents_in(&conn, &pair).unwrap().contains_key("x"),
            "A's intent stays pending for its next run"
        );

        // A compares again: its index read after B's publication saves.
        a_index.files.remove("y");
        save_index_with_intents_in(&mut conn, &path, &a_index, &a_tokens).unwrap();
        let stored = read_sync_index_file(&path).unwrap().unwrap();
        assert!(stored.files.contains_key("x"));
        assert!(!stored.files.contains_key("y"));
    }

    /// CodeRabbit #1685 (7AOzFo): the stored-key exemption in
    /// `refuse_a_stale_publication` uses exact spellings, so a surviving NFD
    /// twin does not vouch for a retired NFC entry, while a publication whose
    /// exact NFC entry is still stored still succeeds.
    #[test]
    fn a_retired_nfc_entry_is_refused_by_exact_spelling_but_a_stored_twin_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        let entry = SyncIndexEntry {
            size: 4,
            modified: None,
            is_dir: false,
            uploaded_at: None,
        };
        let nfc = "caf\u{00e9}.txt".to_string();
        let nfd = "cafe\u{0301}.txt".to_string();
        let pair = index_filename("/local", "/remote");

        // The stored index keeps both spellings as independent exact entries.
        let mut both = SyncIndex::new("/local".into(), "/remote".into());
        both.files.insert(nfc.clone(), entry.clone());
        both.files.insert(nfd.clone(), entry.clone());
        save_index_with_intents_in(&mut conn, &path, &both, &[]).unwrap();

        // The stale publisher reads its snapshot through the indexed loader
        // BEFORE the retirement, so `read_seq` is set and the retirement is
        // later than its read point.
        let stale = load_index_with_intents_in(&mut conn, &path, "/local", "/remote", || Ok(None))
            .unwrap()
            .unwrap();
        assert!(stale.read_seq.is_some());

        // KeepBoth retires only the NFC baseline: a publisher completes the
        // NFC path, so `intent_retired` holds exactly the NFC spelling.
        let kb_tokens = begin_intents_in(&mut conn, &pair, std::slice::from_ref(&nfc)).unwrap();
        let mut without_nfc = SyncIndex::new("/local".into(), "/remote".into());
        without_nfc.files.insert(nfd.clone(), entry.clone());
        save_index_with_intents_in(&mut conn, &path, &without_nfc, &kb_tokens).unwrap();

        // The stale save carries only an UNRELATED path's token, so
        // `completed` exempts neither spelling and the stored-key exemption
        // (exact) is the only thing that can vouch for a key: the NFD twin no
        // longer counts as the retired NFC entry, and the retirement query
        // (NFC) still finds the retired row.
        let unrelated = begin_intents_in(&mut conn, &pair, &["z".into()]).unwrap();
        let refused = save_index_with_intents_in(&mut conn, &path, &stale, &unrelated);
        assert!(
            matches!(&refused, Err(message) if message.contains("compare again")),
            "the retired NFC entry must be refused: {refused:?}"
        );

        // Positive control (7AOzFo + 7AUFne): capture a snapshot BEFORE the
        // retirement so `retired > read_seq`, record a retirement for `nfc`
        // that leaves the exact `nfc` entry stored on disk, and publish with
        // an unrelated token. Neither `completed` nor `retired <= earliest`
        // exempts `nfc`; only the exact `stored_keys.contains(key)` check lets
        // the publication succeed.
        save_index_with_intents_in(&mut conn, &path, &both, &[]).unwrap();
        let pre_retire =
            load_index_with_intents_in(&mut conn, &path, "/local", "/remote", || Ok(None))
                .unwrap()
                .unwrap();
        let pre_seq = pre_retire.read_seq.expect("indexed loader sets read_seq");
        let kb_keep_tokens =
            begin_intents_in(&mut conn, &pair, std::slice::from_ref(&nfc)).unwrap();
        save_index_with_intents_in(&mut conn, &path, &both, &kb_keep_tokens).unwrap();
        let retired_seq: i64 = conn
            .query_row(
                "SELECT seq FROM intent_retired WHERE pair=?1 AND path=?2",
                rusqlite::params![&pair, &nfc],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            retired_seq > pre_seq,
            "retirement ({retired_seq}) must be newer than the control read point ({pre_seq})"
        );
        let unrelated2 = begin_intents_in(&mut conn, &pair, &["z2".into()]).unwrap();
        save_index_with_intents_in(&mut conn, &path, &pre_retire, &unrelated2).unwrap();
    }

    /// Review on #1712: a baseline discarded because its Jianguoyun folder
    /// does not serve the current run keeps no files and no pending recovery
    /// keys, but it must keep the read point it was loaded at: a path a
    /// concurrent KeepBoth run retires after that load must still refuse
    /// the stale publication rebuilt from the discarded baseline, while a
    /// same-folder history is returned unchanged.
    #[test]
    fn a_discarded_foreign_folder_baseline_keeps_its_read_point() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        let entry = SyncIndexEntry {
            size: 4,
            modified: None,
            is_dir: false,
            uploaded_at: None,
        };
        let pair = index_filename("/local", "/remote");

        let mut stored = SyncIndex::new("/local".into(), "/remote".into());
        stored.dav_folder = Some("/dav/".to_string());
        stored.files.insert("f.txt".to_string(), entry.clone());
        save_index_with_intents_in(&mut conn, &path, &stored, &[]).unwrap();

        let loaded = load_index_with_intents_in(&mut conn, &path, "/local", "/remote", || Ok(None))
            .unwrap()
            .unwrap();
        let read_seq = loaded.read_seq.expect("the indexed loader sets read_seq");
        assert!(loaded.pending_recovery_keys.is_empty());

        // Control: the folder the history was made in serves it unchanged.
        let serving = DavFolderTarget {
            opened: "/dav/".to_string(),
            before_probe: "/".to_string(),
        };
        let kept = bind_index_to_dav_folder(Some(loaded.clone()), Some(&serving))
            .expect("a same-folder history");
        assert!(kept.files.contains_key("f.txt"));
        assert_eq!(kept.read_seq, Some(read_seq));

        // The current run opens the account root: the `/dav/` history is
        // discarded, but its read point is preserved into the rebuilt view.
        let at_root = DavFolderTarget {
            opened: "/".to_string(),
            before_probe: "/".to_string(),
        };
        let rebuilt = bind_index_to_dav_folder(Some(loaded), Some(&at_root))
            .expect("the rebuilt view keeps the read point");
        assert!(rebuilt.files.is_empty(), "comparison history is cleared");
        assert_eq!(rebuilt.read_seq, Some(read_seq));
        assert_eq!(rebuilt.stored_date, Some(stored.last_sync));

        // A concurrent KeepBoth run retires `f.txt` after the load.
        let kb_tokens = begin_intents_in(&mut conn, &pair, &["f.txt".to_string()]).unwrap();
        let without = SyncIndex::new("/local".into(), "/remote".into());
        save_index_with_intents_in(&mut conn, &path, &without, &kb_tokens).unwrap();

        // This run transfers `f.txt` and publishes its rebuilt index with
        // the path back in it: the stale publication is refused.
        let mut stale = rebuilt;
        stale.files.insert("f.txt".to_string(), entry);
        let refused = save_index_with_intents_in(&mut conn, &path, &stale, &[]);
        assert!(
            matches!(&refused, Err(message) if message.contains("compare again")),
            "the stale publication must be refused: {refused:?}"
        );
        let stored_now = read_sync_index_file(&path).unwrap().unwrap();
        assert!(
            !stored_now.files.contains_key("f.txt"),
            "the retirement stands"
        );
    }

    /// CodeRabbit #1685 (7AUFnb): isolate an NFD stale key with NO NFC key in
    /// the stale snapshot and NO matching stored key on disk, proving that the
    /// `intent_retired` lookup normalizes the candidate key with `nfc_path`.
    #[test]
    fn a_stale_nfd_key_with_no_stored_twin_is_refused_by_nfc_retirement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        let entry = SyncIndexEntry {
            size: 4,
            modified: None,
            is_dir: false,
            uploaded_at: None,
        };
        let nfc = "caf\u{00e9}.txt".to_string();
        let nfd = "cafe\u{0301}.txt".to_string();
        let pair = index_filename("/local", "/remote");

        // Stored index holds ONLY the NFD spelling (no NFC key at all).
        let mut only_nfd = SyncIndex::new("/local".into(), "/remote".into());
        only_nfd.files.insert(nfd.clone(), entry.clone());
        save_index_with_intents_in(&mut conn, &path, &only_nfd, &[]).unwrap();

        // Stale publisher loads BEFORE retirement: snapshot contains ONLY NFD.
        let stale_nfd =
            load_index_with_intents_in(&mut conn, &path, "/local", "/remote", || Ok(None))
                .unwrap()
                .unwrap();
        assert_eq!(stale_nfd.files.len(), 1);
        assert!(stale_nfd.files.contains_key(&nfd));
        assert!(!stale_nfd.files.contains_key(&nfc));

        // KeepBoth retires the path (`begin_intents_in` stores the NFC form in
        // `intent_retired`) and removes it from the stored index (no twin left).
        let kb_tokens = begin_intents_in(&mut conn, &pair, std::slice::from_ref(&nfd)).unwrap();
        let empty = SyncIndex::new("/local".into(), "/remote".into());
        save_index_with_intents_in(&mut conn, &path, &empty, &kb_tokens).unwrap();

        // Both tokenless and unrelated-token stale saves of the isolated NFD
        // key must be refused via NFC-normalized retirement lookup.
        let tokenless = save_index_with_intents_in(&mut conn, &path, &stale_nfd, &[]);
        assert!(
            matches!(&tokenless, Err(message) if message.contains("compare again")),
            "tokenless stale NFD key must be refused: {tokenless:?}"
        );
        let unrelated = begin_intents_in(&mut conn, &pair, &["other.txt".into()]).unwrap();
        let with_unrelated = save_index_with_intents_in(&mut conn, &path, &stale_nfd, &unrelated);
        assert!(
            matches!(&with_unrelated, Err(message) if message.contains("compare again")),
            "stale NFD key with unrelated token must be refused: {with_unrelated:?}"
        );
    }

    /// CodeRabbit on #1561: a save already accepted keeps its check. A
    /// publishes `x` from a snapshot that still holds `y`; B then deletes `y`
    /// and publishes; A repeating its accepted save is refused, so `y` is not
    /// restored. Also a publisher with no token: an index read before B's
    /// publication is refused from its read point.
    #[test]
    fn a_repeated_or_tokenless_stale_save_restores_no_deleted_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        let entry = SyncIndexEntry {
            size: 4,
            modified: None,
            is_dir: false,
            uploaded_at: None,
        };
        let pair = index_filename("/local", "/remote");
        let mut with_y = SyncIndex::new("/local".into(), "/remote".into());
        with_y.files.insert("y".into(), entry.clone());
        save_index_with_intents_in(&mut conn, &path, &with_y, &[]).unwrap();

        // A: its transfer of `x`, then a save from a snapshot holding `y`.
        let a_tokens = begin_intents_in(&mut conn, &pair, &["x".into()]).unwrap();
        let mut a_index = with_y.clone();
        a_index.files.insert("x".into(), entry.clone());
        save_index_with_intents_in(&mut conn, &path, &a_index, &a_tokens).unwrap();
        // C, with no token: its index is read now, while `y` is stored.
        let c_index =
            load_index_with_intents_in(&mut conn, &path, "/local", "/remote", || Ok(None))
                .unwrap()
                .unwrap();
        assert!(
            c_index.read_seq.is_some(),
            "the load records its read point"
        );
        // It crosses IPC: `load_sync_index_cmd` returns it serialized.
        assert!(serde_json::to_value(&c_index).unwrap()["read_seq"].is_i64());
        // B deletes `y` and publishes.
        let b_tokens = begin_intents_in(&mut conn, &pair, &["y".into()]).unwrap();
        let mut without_y = a_index.clone();
        without_y.files.remove("y");
        save_index_with_intents_in(&mut conn, &path, &without_y, &b_tokens).unwrap();

        for (who, stale, tokens) in [("A again", &a_index, &a_tokens), ("C", &c_index, &vec![])] {
            let refused = save_index_with_intents_in(&mut conn, &path, stale, tokens);
            assert!(
                matches!(&refused, Err(message) if message.contains("compare again")),
                "{who}: {refused:?}"
            );
            let stored = read_sync_index_file(&path).unwrap().unwrap();
            assert!(!stored.files.contains_key("y"), "{who}: `y` stays gone");
            assert!(stored.read_seq.is_none(), "a read point is never stored");
        }
        // C reads again, after B: its save publishes.
        let fresh = load_index_with_intents_in(&mut conn, &path, "/local", "/remote", || Ok(None))
            .unwrap()
            .unwrap();
        save_index_with_intents_in(&mut conn, &path, &fresh, &[]).unwrap();
        let stored = std::fs::read_to_string(&path).unwrap();
        assert!(!stored.contains("read_seq"), "{stored}");
    }

    #[test]
    fn index_read_and_fence_read_exclude_an_interleaved_publisher() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("intents.db");
        let path = dir.path().join("index.json");
        let mut conn = intent_connection_in(&db).unwrap();
        let mut index = SyncIndex::new("/local".into(), "/remote".into());
        index.files.insert(
            "one".into(),
            SyncIndexEntry {
                size: 4,
                modified: None,
                is_dir: false,
                uploaded_at: None,
            },
        );
        let pair = index_filename("/local", "/remote");
        save_index_with_intents_in(&mut conn, &path, &index, &[]).unwrap();
        let tokens = begin_intents_in(&mut conn, &pair, &["one".into()]).unwrap();
        let mut newer = index.clone();
        newer.files.get_mut("one").unwrap().size = 7;
        let mut publisher = intent_connection_in(&db).unwrap();
        publisher.busy_timeout(std::time::Duration::ZERO).unwrap();
        let loaded = load_index_with_intents_in(&mut conn, &path, "/local", "/remote", || {
            // This callback runs after reading JSON, before reading fences.
            assert!(save_index_with_intents_in(&mut publisher, &path, &newer, &tokens).is_err());
            Ok(None)
        })
        .unwrap()
        .unwrap();
        assert_eq!(loaded.files["one"].size, 4);
        assert!(loaded.unverified_keys.contains("one"));
        save_index_with_intents_in(&mut publisher, &path, &newer, &tokens).unwrap();
        let loaded = load_index_with_intents_in(&mut conn, &path, "/local", "/remote", || Ok(None))
            .unwrap()
            .unwrap();
        assert_eq!(loaded.files["one"].size, 7);
        assert!(loaded.unverified_keys.is_empty());
    }

    #[test]
    fn missing_index_never_hides_unavailable_new_file_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("intents.db");
        let mut conn = intent_connection_in(&db).unwrap();
        let pair = index_filename("/local", "/remote");
        begin_intents_in(&mut conn, &pair, &["new".into()]).unwrap();
        let path = dir.path().join("missing.json");
        let mut reader = intent_connection_in(&db).unwrap();
        reader.busy_timeout(std::time::Duration::ZERO).unwrap();
        let _writer = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        let result =
            load_index_with_intents_in(&mut reader, &path, "/local", "/remote", || Ok(None));
        assert!(result.is_err());
        let error = finish_index_recovery_load(&path, false, result).unwrap_err();
        assert!(error.contains("compare cannot verify"));
        assert!(!path.exists());
    }

    #[test]
    fn pending_new_file_remains_visible_without_any_index_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        let pair = index_filename("/local", "/remote");
        begin_intents_in(&mut conn, &pair, &["new".into()]).unwrap();
        let index = load_index_with_intents_in(
            &mut conn,
            &dir.path().join("missing.json"),
            "/local",
            "/remote",
            || Ok(None),
        )
        .unwrap()
        .unwrap();
        assert!(index.files.is_empty());
        let file = FileInfo {
            name: "new".into(),
            path: "new".into(),
            size: 7,
            modified: Some(Utc::now()),
            is_dir: false,
            checksum: None,
            checksum_alg: None,
        };
        let rows = build_comparison_results_with_index(
            HashMap::from([("new".into(), file.clone())]),
            HashMap::from([("new".into(), file)]),
            &CompareOptions::default(),
            Some(&index),
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, SyncStatus::Conflict);
    }

    #[test]
    fn superseded_attempt_cannot_publish_its_old_index_or_retire_a_newer_fence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        let mut index = SyncIndex::new("/local".into(), "/remote".into());
        let pair = index_filename(&index.local_path, &index.remote_path);
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        let a = begin_intents_in(&mut conn, &pair, &["one".into()]).unwrap();
        let b = begin_intents_in(&mut conn, &pair, &["one".into()]).unwrap();
        assert!(save_index_with_intents_in(&mut conn, &path, &index, &a).is_err());
        assert_eq!(pending_intents_in(&conn, &pair).unwrap()["one"], b[0]);
        index.last_sync = Utc::now();
        save_index_with_intents_in(&mut conn, &path, &index, &b).unwrap();
        let committed = std::fs::read(&path).unwrap();
        // Keep the inactive generation too: an older saved pending journal
        // cannot mistake B's completed operation for an unattempted file.
        assert!(save_index_with_intents_in(&mut conn, &path, &index, &a).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), committed);
        let token: String = conn
            .query_row(
                "SELECT token FROM intents WHERE pair=?1 AND path='one'",
                [pair],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(token, b[0]);
    }

    /// CodeRabbit #1685 (7AWzYV): a valid intent token for an independent NFD
    /// twin must not exempt a stale NFC entry that another writer retired after
    /// the publisher read its snapshot. Control: once the stale NFC entry is
    /// omitted, the same NFD token saves cleanly.
    #[test]
    fn nfd_token_does_not_exempt_stale_retired_nfc_twin() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        let nfc = "caf\u{00e9}.txt".to_string();
        let nfd = "cafe\u{0301}.txt".to_string();
        assert_ne!(nfc, nfd);

        let entry = SyncIndexEntry {
            size: 10,
            modified: Some(Utc::now()),
            is_dir: false,
            uploaded_at: None,
        };
        let mut initial = SyncIndex::new("/local".into(), "/remote".into());
        initial.files.insert(nfc.clone(), entry.clone());
        initial.files.insert(nfd.clone(), entry.clone());
        let pair = index_filename(&initial.local_path, &initial.remote_path);
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();
        save_index_with_intents_in(&mut conn, &path, &initial, &[]).unwrap();

        // Run A reads its planning snapshot (both NFC and NFD present) before
        // run B retires the NFC entry.
        let mut run_a_stale =
            load_index_with_intents_in(&mut conn, &path, "/local", "/remote", || Ok(None))
                .unwrap()
                .unwrap();

        // Run B retires NFC and publishes the index with only NFD remaining.
        let b_tokens = begin_intents_in(&mut conn, &pair, std::slice::from_ref(&nfc)).unwrap();
        let mut after_b = initial.clone();
        after_b.files.remove(&nfc);
        save_index_with_intents_in(&mut conn, &path, &after_b, &b_tokens).unwrap();

        // Run A now completes KeepBoth for the independent NFD twin and tries
        // to publish its stale snapshot that still carries the retired NFC key.
        let a_tokens = begin_intents_in(&mut conn, &pair, std::slice::from_ref(&nfd)).unwrap();
        let mut updated_nfd = entry.clone();
        updated_nfd.size = 24;
        run_a_stale.files.insert(nfd.clone(), updated_nfd.clone());

        let err = save_index_with_intents_in(&mut conn, &path, &run_a_stale, &a_tokens)
            .expect_err("NFD token must not exempt retired NFC twin");
        assert!(
            err.contains("compare again"),
            "expected stale-publication refusal, got: {err}"
        );
        let on_disk = read_sync_index_file(&path).unwrap().unwrap();
        assert!(
            !on_disk.files.contains_key(&nfc),
            "refused save must not resurrect retired NFC baseline"
        );

        // Control: dropping the stale NFC entry lets the NFD token publish.
        let mut run_a_clean = run_a_stale.clone();
        run_a_clean.files.remove(&nfc);
        save_index_with_intents_in(&mut conn, &path, &run_a_clean, &a_tokens)
            .expect("exact NFD token should publish when stale NFC twin is absent");
        let committed = read_sync_index_file(&path).unwrap().unwrap();
        assert!(!committed.files.contains_key(&nfc));
        assert_eq!(committed.files.get(&nfd).map(|e| e.size), Some(24));
    }

    /// 7AaEWS: starting an intent for an independent NFC Unicode twin must not
    /// replace or retire an active recovery fence owned by the NFD twin.
    #[test]
    fn independent_unicode_twin_intent_does_not_replace_failed_nfd_fence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        let nfc = "caf\u{00e9}.txt".to_string();
        let nfd = "cafe\u{0301}.txt".to_string();
        let pair = index_filename("/local", "/remote");
        let mut conn = intent_connection_in(&dir.path().join("intents.db")).unwrap();

        let entry = SyncIndexEntry {
            size: 10,
            modified: Some(Utc::now()),
            is_dir: false,
            uploaded_at: None,
        };
        let mut idx = SyncIndex::new("/local".into(), "/remote".into());
        idx.files.insert(nfc.clone(), entry.clone());
        save_index_with_intents_in(&mut conn, &path, &idx, &[]).unwrap();

        // NFD KeepBoth fails rename, leaving its active fence in SQLite.
        let _nfd_fence = begin_intents_in(&mut conn, &pair, std::slice::from_ref(&nfd)).unwrap();

        // Independent NFC KeepBoth starts and completes cleanly.
        let nfc_tokens = begin_intents_in(&mut conn, &pair, std::slice::from_ref(&nfc)).unwrap();
        save_index_with_intents_in(&mut conn, &path, &idx, &nfc_tokens).unwrap();

        // Reloading the index must still fence NFD (and NOT NFC).
        let reloaded =
            load_index_with_intents_in(&mut conn, &path, "/local", "/remote", || Ok(None))
                .unwrap()
                .unwrap();
        assert!(
            reloaded.pending_recovery_keys.contains(&nfd),
            "NFD active fence must survive independent NFC completion: {:?}",
            reloaded.pending_recovery_keys
        );
        assert!(
            !reloaded.pending_recovery_keys.contains(&nfc),
            "completed NFC twin must not be fenced: {:?}",
            reloaded.pending_recovery_keys
        );
    }

    /// 7AaEWq (part 1) + Minor (sync.rs:5206) + 7AaEWr:
    /// 1) A stale `remote_spellings` entry (`NFD -> NFC`) must not extend an
    ///    exact NFC recovery fence onto an unchanged independent NFD pair when
    ///    both spellings exist on both sides.
    /// 2) Control (genuine alias): when only one pair exists (`local NFD` <->
    ///    `remote NFC`, or both now NFC while fence is NFD), the classifier
    ///    marks it `Conflict` AND carries the exact matched recovery fence key
    ///    into `FileComparison.recovery_fence_keys`.
    #[test]
    fn stale_remote_mapping_does_not_fence_independent_twin_while_alias_carries_fence_key() {
        let nfc = "caf\u{00e9}.txt".to_string();
        let nfd = "cafe\u{0301}.txt".to_string();
        let t = DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap();
        let mk_info = |p: &str| FileInfo {
            name: p.to_string(),
            path: p.to_string(),
            size: 10,
            modified: Some(t),
            is_dir: false,
            checksum: None,
            checksum_alg: None,
        };
        let entry = SyncIndexEntry {
            size: 10,
            modified: Some(t),
            is_dir: false,
            uploaded_at: None,
        };

        // Case 1: Both NFC and NFD exist as independent exact pairs, with a
        // stale `remote_spellings["NFD"] = "NFC"` from earlier history.
        let mut idx = SyncIndex::new("/local".into(), "/remote".into());
        idx.files.insert(nfc.clone(), entry.clone());
        idx.files.insert(nfd.clone(), entry.clone());
        idx.remote_spellings.insert(nfd.clone(), nfc.clone());

        let pending = HashMap::from([(nfc.clone(), "tok-nfc".to_string())]);
        let exact = HashMap::from([(nfc.clone(), vec![nfc.clone()])]);
        fence_index_with_exact(&mut idx, &pending, &exact);
        assert!(idx.pending_recovery_keys.contains(&nfc));
        assert!(
            !idx.pending_recovery_keys.contains(&nfd),
            "fence_index_with_exact must not follow stale remote_spellings onto NFD"
        );

        let locals = HashMap::from([(nfc.clone(), mk_info(&nfc)), (nfd.clone(), mk_info(&nfd))]);
        let remotes = HashMap::from([(nfc.clone(), mk_info(&nfc)), (nfd.clone(), mk_info(&nfd))]);
        let rows = classify_with_summary(locals, remotes, &CompareOptions::default(), Some(&idx))
            .differences;
        assert!(
            rows.iter()
                .any(|r| r.relative_path == nfc && r.status == SyncStatus::Conflict),
            "fenced NFC pair must stay Conflict: {rows:?}"
        );
        assert!(
            rows.iter().all(|r| r.relative_path != nfd),
            "independent unchanged NFD pair must stay Identical (not fenced via stale mapping): {rows:?}"
        );

        // Case 2 (7AaEWr control): Genuine alias where fence names NFD and both
        // sides now hold only NFC -> Conflict with `recovery_fence_keys = [NFD]`
        // and `recovery_fence_tokens = ["tok-nfd"]`.
        let mut idx_alias = SyncIndex::new("/local".into(), "/remote".into());
        idx_alias.pending_recovery_keys.insert(nfd.clone());
        idx_alias
            .pending_recovery_tokens
            .insert(nfd.clone(), "tok-nfd".to_string());
        idx_alias.unverified_keys.insert(nfd.clone());
        let locals_alias = HashMap::from([(nfc.clone(), mk_info(&nfc))]);
        let remotes_alias = HashMap::from([(nfc.clone(), mk_info(&nfc))]);
        let rows_alias = classify_with_summary(
            locals_alias,
            remotes_alias,
            &CompareOptions::default(),
            Some(&idx_alias),
        )
        .differences;
        let row = rows_alias
            .iter()
            .find(|r| r.relative_path == nfc)
            .expect("genuine alias must surface as Conflict");
        assert_eq!(row.status, SyncStatus::Conflict);
        assert_eq!(
            row.recovery_fence_keys,
            vec![nfd.clone()],
            "classifier must carry matched NFD fence key into writeback"
        );
        assert_eq!(
            row.recovery_fence_tokens,
            vec!["tok-nfd".to_string()],
            "classifier must carry observed fence token generation into writeback"
        );
    }

    /// 7Aa1Qx (Major): an archived NFD upload that already recorded its exact
    /// `intent_token` must NOT synthesize a second NFC fence on reload, leaving
    /// an independent NFC twin completely untouched; legacy journals without
    /// `intent_token` still keep the NFC fallback.
    #[test]
    fn archived_nfd_upload_does_not_create_nfc_fence_and_preserves_nfc_twin() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("intents.sqlite3");
        let idx_path = dir.path().join("pair.json");
        let mut conn = intent_connection_in(&db).unwrap();
        let pair = index_filename("/local", "/remote");
        let nfc = "caf\u{00e9}.txt".to_string();
        let nfd = "cafe\u{0301}.txt".to_string();

        // Modern journal: begin exact NFD intent, archive destination, then fail.
        let nfd_tokens = begin_intents_in(&mut conn, &pair, std::slice::from_ref(&nfd)).unwrap();
        let mut journal = SyncJournal::new(
            "/local".into(),
            "/remote".into(),
            CompareDirection::Bidirectional,
            RetryPolicy::default(),
            VerifyPolicy::default(),
        );
        journal.entries.push(SyncJournalEntry {
            intent_token: Some(nfd_tokens[0].clone()),
            recovery_fence_tokens: Vec::new(),
            baseline_key: Some(nfd.clone()),
            source_path: None,
            relative_path: nfd.clone(),
            overwrites_existing: Some(true),
            archive_state: Some("archived".into()),
            archive_receipt: Some("bak/nfd".into()),
            source_size: Some(10),
            source_mtime: None,
            source_sha256: None,
            action: "upload".into(),
            status: JournalEntryStatus::Failed,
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

        let mut base = SyncIndex::new("/local".into(), "/remote".into());
        let t = DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap();
        let entry = SyncIndexEntry {
            size: 10,
            modified: Some(t),
            is_dir: false,
            uploaded_at: None,
        };
        base.files.insert(nfc.clone(), entry.clone());
        base.files.insert(nfd.clone(), entry.clone());
        atomic_write(&idx_path, &serde_json::to_vec(&base).unwrap()).unwrap();

        let loaded = load_index_with_intents_in(&mut conn, &idx_path, "/local", "/remote", || {
            Ok(Some(journal.clone()))
        })
        .unwrap()
        .unwrap();
        assert!(loaded.pending_recovery_keys.contains(&nfd));
        assert!(
            !loaded.pending_recovery_keys.contains(&nfc),
            "importing modern archived NFD journal must not create an NFC fence: {:?}",
            loaded.pending_recovery_keys
        );

        // 7Abf1R: If an NFD retry mints successor token B and stops BEFORE
        // saving its journal (so the stale journal still holds token A),
        // reloading the stale journal MUST see the successor at exact path NFD
        // and MUST NOT synthesize an extra NFC fence!
        let retry_tokens = begin_intents_in(&mut conn, &pair, std::slice::from_ref(&nfd)).unwrap();
        let after_retry_crash =
            load_index_with_intents_in(&mut conn, &idx_path, "/local", "/remote", || {
                Ok(Some(journal.clone()))
            })
            .unwrap()
            .unwrap();
        assert!(after_retry_crash.pending_recovery_keys.contains(&nfd));
        assert!(
            !after_retry_crash.pending_recovery_keys.contains(&nfc),
            "stale journal after NFD successor token must NOT synthesize an NFC fence: {:?}",
            after_retry_crash.pending_recovery_keys
        );

        // NFD resumes and publishes -> NFD fence clears cleanly, NFC twin unaffected.
        save_index_with_trust_and_fence_in(
            &mut conn,
            &idx_path,
            &base,
            &retry_tokens,
            &[],
            None,
            false,
            None,
        )
        .unwrap();
        let after =
            load_index_with_intents_in(&mut conn, &idx_path, "/local", "/remote", || Ok(None))
                .unwrap()
                .unwrap();
        assert!(
            after.pending_recovery_keys.is_empty(),
            "resumed NFD publish must leave zero fences behind: {:?}",
            after.pending_recovery_keys
        );

        // Control: legacy journal WITHOUT intent_token still imports NFC fallback fence.
        let mut legacy_journal = journal;
        legacy_journal.entries[0].intent_token = None;
        let legacy_loaded =
            load_index_with_intents_in(&mut conn, &idx_path, "/local", "/remote", || {
                Ok(Some(legacy_journal))
            })
            .unwrap()
            .unwrap();
        assert!(
            legacy_loaded.pending_recovery_keys.contains(&nfc),
            "legacy journal without intent_token must keep NFC fallback fencing: {:?}",
            legacy_loaded.pending_recovery_keys
        );
    }

    /// 7Aa1Qx (Minor) & 7Aa1QT & 7Aa1RE: conditional_retire_tokens retires a
    /// matched legacy NFC fence (or alias fence) when its token is still
    /// current, while NEVER retiring an independent exact NFC intent or a newer
    /// replacement fence.
    #[test]
    fn conditional_retire_tokens_retires_legacy_or_alias_fence_without_touching_independent_or_newer_fence(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("intents.sqlite3");
        let idx_path = dir.path().join("pair.json");
        let mut conn = intent_connection_in(&db).unwrap();
        let pair = index_filename("/local", "/remote");
        let nfc = "caf\u{00e9}.txt".to_string();
        let nfd = "cafe\u{0301}.txt".to_string();

        // Control A: legacy NFC row (no intent_exact row) matched by NFD retry.
        conn.execute(
            "INSERT INTO intents(pair,path,token,active) VALUES(?1,?2,?3,1)",
            rusqlite::params![pair, nfc, "legacy-nfc-tok"],
        )
        .unwrap();
        let retry_nfd = begin_intents_in(&mut conn, &pair, std::slice::from_ref(&nfd)).unwrap();
        let idx = SyncIndex::new("/local".into(), "/remote".into());
        save_index_with_trust_and_fence_in(
            &mut conn,
            &idx_path,
            &idx,
            &retry_nfd,
            &["legacy-nfc-tok".to_string()],
            None,
            false,
            None,
        )
        .unwrap();
        let pending = pending_intents_in(&conn, &pair).unwrap();
        assert!(
            pending.is_empty(),
            "exact NFD retry carrying matched legacy NFC token must retire both: {pending:?}"
        );

        // Control B: independent exact NFC intent (different token) MUST stay active
        // even if an NFD save passes an older/stale token in conditional_retire_tokens.
        let independent_nfc =
            begin_intents_in(&mut conn, &pair, std::slice::from_ref(&nfc)).unwrap();
        let nfd_run = begin_intents_in(&mut conn, &pair, std::slice::from_ref(&nfd)).unwrap();
        save_index_with_trust_and_fence_in(
            &mut conn,
            &idx_path,
            &idx,
            &nfd_run,
            &["legacy-nfc-tok".to_string()],
            None,
            false,
            None,
        )
        .unwrap();
        let pending_after = pending_intents_in(&conn, &pair).unwrap();
        assert_eq!(
            pending_after.get(&nfc),
            Some(&independent_nfc[0]),
            "independent exact NFC intent must remain active: {pending_after:?}"
        );
        assert!(
            !pending_after.contains_key(&nfd),
            "completed NFD intent must retire cleanly"
        );
    }

    /// 7Aa1Qz: if `pre_commit_check` passes before `atomic_write` but fails
    /// right after `atomic_write` (root swapped during the rename), the prior
    /// index file is restored under the SQLite IMMEDIATE lock and all active
    /// fences remain intact.
    #[test]
    fn post_write_check_failure_restores_prior_index_and_preserves_active_fences() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("intents.sqlite3");
        let idx_path = dir.path().join("pair.json");
        let mut conn = intent_connection_in(&db).unwrap();
        let pair = index_filename("/local", "/remote");

        let mut prior = SyncIndex::new("/local".into(), "/remote".into());
        prior.files.insert(
            "existing.txt".into(),
            SyncIndexEntry {
                size: 5,
                modified: Some(DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap()),
                is_dir: false,
                uploaded_at: None,
            },
        );
        save_index_with_intents_in(&mut conn, &idx_path, &prior, &[]).unwrap();
        let prior_bytes = std::fs::read(&idx_path).unwrap();

        let tokens = begin_intents_in(&mut conn, &pair, &["kb.txt".into()]).unwrap();
        let mut next = prior.clone();
        next.files.insert(
            "kb.txt".into(),
            SyncIndexEntry {
                size: 99,
                modified: Some(DateTime::<Utc>::from_timestamp(1_700_000_100, 0).unwrap()),
                is_dir: false,
                uploaded_at: None,
            },
        );

        let calls = std::sync::atomic::AtomicUsize::new(0);
        let check = || -> Result<(), String> {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                Ok(())
            } else {
                Err("Local root changed before index commit".to_string())
            }
        };
        let err = save_index_with_trust_and_fence_in(
            &mut conn,
            &idx_path,
            &next,
            &tokens,
            &[],
            None,
            false,
            Some(&check),
        )
        .expect_err("post-write root change must fail commit");
        assert!(err.contains("Local root changed"), "{err}");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(
            std::fs::read(&idx_path).unwrap(),
            prior_bytes,
            "prior index file must be restored byte-for-byte on post-write failure"
        );
        let pending = pending_intents_in(&conn, &pair).unwrap();
        assert_eq!(
            pending.get("kb.txt"),
            Some(&tokens[0]),
            "active fence must remain intact when post-write check aborts commit"
        );

        // 7Abf1Z Part 1: Failure AFTER rename (sync_parent_dir failure) on the
        // checked path must roll back the replaced index file AND keep fences active.
        FAIL_NEXT_DIR_SYNC.with(|flag| flag.set(true));
        let always_ok = || Ok::<(), String>(());
        let dir_err = save_index_with_trust_and_fence_in(
            &mut conn,
            &idx_path,
            &next,
            &tokens,
            &[],
            None,
            false,
            Some(&always_ok),
        )
        .expect_err("sync_parent_dir failure after rename must fail save");
        assert!(dir_err.to_lowercase().contains("sync"), "{dir_err}");
        assert_eq!(
            std::fs::read(&idx_path).unwrap(),
            prior_bytes,
            "checked save must restore prior index when sync_parent_dir fails after rename"
        );
        assert_eq!(
            pending_intents_in(&conn, &pair).unwrap().get("kb.txt"),
            Some(&tokens[0]),
            "active fence must remain intact after sync_parent_dir failure"
        );

        // 7Abf1Z Part 2: Root swap during the final SQL updates (3rd check right
        // before tx.commit) must ALSO restore prior index and leave fences active.
        let calls3 = std::sync::atomic::AtomicUsize::new(0);
        let check3 = || -> Result<(), String> {
            if calls3.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 {
                Ok(())
            } else {
                Err("Local root changed before tx commit".to_string())
            }
        };
        let err3 = save_index_with_trust_and_fence_in(
            &mut conn,
            &idx_path,
            &next,
            &tokens,
            &[],
            None,
            false,
            Some(&check3),
        )
        .expect_err("pre-tx-commit root change must fail commit");
        assert!(err3.contains("before tx commit"), "{err3}");
        assert_eq!(calls3.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert_eq!(std::fs::read(&idx_path).unwrap(), prior_bytes);
        assert_eq!(
            pending_intents_in(&conn, &pair).unwrap().get("kb.txt"),
            Some(&tokens[0]),
            "active fence must remain intact when pre-tx-commit check aborts"
        );
    }

    /// 7Abf1T & 7Abf1X:
    /// 1) A matched recovery fence on a one-sided alias row MUST withhold
    ///    `previously_synced` (preventing delete propagation), while an unfenced
    ///    verified one-sided row keeps `previously_synced = true`.
    /// 2) A legacy NFC fence while independent NFC & NFD files both exist MUST
    ///    NOT authorize the NFD row to retire the NFC fence token.
    #[test]
    fn recovery_fence_withholds_one_sided_delete_and_legacy_fallback_cannot_retire_nfc_twin() {
        let nfc = "caf\u{00e9}.txt".to_string();
        let nfd = "cafe\u{0301}.txt".to_string();
        let t = DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap();
        let mk_info = |p: &str| FileInfo {
            name: p.to_string(),
            path: p.to_string(),
            size: 10,
            modified: Some(t),
            is_dir: false,
            checksum: None,
            checksum_alg: None,
        };
        let entry = SyncIndexEntry {
            size: 10,
            modified: Some(t),
            is_dir: false,
            uploaded_at: None,
        };

        // --- 7Abf1T: NFD baseline -> remote NFC spelling + active exact NFC fence
        // + remote-only NFC file (local vanished/archived) -> previously_synced
        // MUST be false so bidirectional sync downloads instead of deleting! ---
        let mut idx1 = SyncIndex::new("/local".into(), "/remote".into());
        idx1.files.insert(nfd.clone(), entry.clone());
        idx1.remote_spellings.insert(nfd.clone(), nfc.clone());
        idx1.files.insert("clean.txt".into(), entry.clone());
        let pending1 = HashMap::from([(nfc.clone(), "tok-nfc-exact".to_string())]);
        let exact1 = HashMap::from([(nfc.clone(), vec![nfc.clone()])]);
        fence_index_with_exact(&mut idx1, &pending1, &exact1);

        let locals1 = HashMap::new();
        let remotes1 = HashMap::from([
            (nfc.clone(), mk_info(&nfc)),
            ("clean.txt".into(), mk_info("clean.txt")),
        ]);
        let rows1 =
            classify_with_summary(locals1, remotes1, &CompareOptions::default(), Some(&idx1))
                .differences;
        let fenced_remote = rows1
            .iter()
            .find(|r| r.relative_path == nfc)
            .expect("fenced remote-only row present");
        assert_eq!(fenced_remote.status, SyncStatus::RemoteOnly);
        assert!(
            !fenced_remote.previously_synced,
            "matched recovery fence on one-sided alias row must withhold delete authority: {fenced_remote:?}"
        );
        let clean_remote = rows1
            .iter()
            .find(|r| r.relative_path == "clean.txt")
            .expect("unfenced verified remote-only row present");
        assert_eq!(clean_remote.status, SyncStatus::RemoteOnly);
        assert!(
            clean_remote.previously_synced,
            "unfenced verified row must keep deletion authority"
        );

        // --- 7Abf1X: Legacy NFC fence (no intent_exact) + independent NFC & NFD
        // files -> NFD row MUST NOT receive the NFC token, so completing NFD
        // leaves the equal NFC pair as Conflict. ---
        let mut idx2 = SyncIndex::new("/local".into(), "/remote".into());
        idx2.files.insert(nfc.clone(), entry.clone());
        idx2.files.insert(nfd.clone(), entry.clone());
        let pending2 = HashMap::from([(nfc.clone(), "legacy-nfc-tok".to_string())]);
        fence_index_with_exact(&mut idx2, &pending2, &HashMap::new());
        let locals2 = HashMap::from([
            (nfc.clone(), mk_info(&nfc)),
            (
                nfd.clone(),
                FileInfo {
                    size: 20,
                    ..mk_info(&nfd)
                },
            ),
        ]);
        let remotes2 = HashMap::from([(nfc.clone(), mk_info(&nfc)), (nfd.clone(), mk_info(&nfd))]);
        let rows2 =
            classify_with_summary(locals2, remotes2, &CompareOptions::default(), Some(&idx2))
                .differences;
        let nfd_row = rows2
            .iter()
            .find(|r| r.relative_path == nfd)
            .expect("modified NFD row present");
        assert!(
            nfd_row.recovery_fence_tokens.is_empty(),
            "NFD twin must NOT receive legacy NFC fence token when NFC twin exists: {nfd_row:?}"
        );
        let nfc_row = rows2
            .iter()
            .find(|r| r.relative_path == nfc)
            .expect("equal NFC pair must surface as Conflict");
        assert_eq!(nfc_row.status, SyncStatus::Conflict);
        assert_eq!(
            nfc_row.recovery_fence_tokens,
            vec!["legacy-nfc-tok".to_string()]
        );

        // Control: unambiguous alias (only NFD exists, no NFC owner) DOES get
        // the legacy NFC token so recovery can retire it.
        let locals_alias = HashMap::from([(nfd.clone(), mk_info(&nfd))]);
        let remotes_alias = HashMap::from([(nfd.clone(), mk_info(&nfd))]);
        let rows_alias = classify_with_summary(
            locals_alias,
            remotes_alias,
            &CompareOptions::default(),
            Some(&idx2),
        )
        .differences;
        let alias_row = rows_alias
            .iter()
            .find(|r| r.relative_path == nfd)
            .expect("unambiguous alias row present");
        assert_eq!(alias_row.status, SyncStatus::Conflict);
        assert_eq!(
            alias_row.recovery_fence_tokens,
            vec!["legacy-nfc-tok".to_string()]
        );
    }

    #[test]
    fn intent_backup_legacy_schema_migrates_preserving_rows_and_inherits_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("intents.sqlite");

        // 1. Seed a DB with the LEGACY 2-column primary key `PRIMARY KEY(token, pair)`
        //    (as created by earlier local build 88f2f27b0) plus an active intent row.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE intents(pair TEXT NOT NULL, path TEXT NOT NULL,
                    token TEXT NOT NULL, active INTEGER NOT NULL, PRIMARY KEY(pair,path));
                 CREATE TABLE intent_clock(id INTEGER PRIMARY KEY CHECK(id=0), seq INTEGER NOT NULL);
                 CREATE TABLE intent_begun(token TEXT PRIMARY KEY, pair TEXT NOT NULL, seq INTEGER NOT NULL);
                 CREATE TABLE intent_exact(token TEXT NOT NULL, pair TEXT NOT NULL,
                    exact_path TEXT NOT NULL, PRIMARY KEY(token, exact_path));
                 CREATE TABLE intent_backup(token TEXT NOT NULL, pair TEXT NOT NULL,
                    backup_path TEXT NOT NULL, PRIMARY KEY(token, pair));
                 CREATE TABLE intent_retired(pair TEXT NOT NULL, path TEXT NOT NULL,
                    seq INTEGER NOT NULL, PRIMARY KEY(pair,path));
                 INSERT INTO intents(pair, path, token, active)
                    VALUES('pair-a', 'report.txt', 'tok-1', 1);
                 INSERT INTO intent_backup(token, pair, backup_path)
                    VALUES('tok-1', 'pair-a', '/cloud/.aeroftp_bak_1.aerotmp');",
            )
            .unwrap();
        }

        // 2. Opening via `intent_connection_in` migrates `intent_backup`
        //    transactionally to `PRIMARY KEY(token, pair, backup_path)` while
        //    preserving the existing row.
        let mut conn = intent_connection_in(&db_path).unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO intent_backup(token, pair, backup_path)
             VALUES('tok-1', 'pair-a', '/cloud/.aeroftp_bak_2.aerotmp')",
            [],
        )
        .unwrap();
        let read_backups = |c: &rusqlite::Connection, tok: &str| -> Vec<String> {
            let mut stmt = c
                .prepare("SELECT backup_path FROM intent_backup WHERE pair='pair-a' AND token=?1 ORDER BY backup_path")
                .unwrap();
            stmt.query_map([tok], |r| r.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(
            read_backups(&conn, "tok-1"),
            vec![
                "/cloud/.aeroftp_bak_1.aerotmp".to_string(),
                "/cloud/.aeroftp_bak_2.aerotmp".to_string(),
            ],
            "migrated schema must retain the pre-existing row AND accept a second backup on the same token"
        );

        // 3. Atomic token replacement + backup inheritance + new backup insert
        //    in a single IMMEDIATE transaction via `begin_intents_checked_in`.
        let new_tokens = begin_intents_checked_in(
            &mut conn,
            "pair-a",
            &["report.txt".to_string()],
            None,
            &[],
            Some("/cloud/.aeroftp_bak_3.aerotmp"),
        )
        .unwrap();
        assert_eq!(new_tokens.len(), 1);
        assert_ne!(new_tokens[0], "tok-1");
        assert_eq!(
            read_backups(&conn, &new_tokens[0]),
            vec![
                "/cloud/.aeroftp_bak_1.aerotmp".to_string(),
                "/cloud/.aeroftp_bak_2.aerotmp".to_string(),
                "/cloud/.aeroftp_bak_3.aerotmp".to_string(),
            ],
            "replacement token must atomically inherit all prior backups and record the new backup"
        );

        // 4. Re-opening is idempotent and preserves all migrated rows.
        drop(conn);
        let conn2 = intent_connection_in(&db_path).unwrap();
        assert_eq!(
            read_backups(&conn2, &new_tokens[0]).len(),
            3,
            "re-running migration check must be a no-op preserving all rows"
        );
    }

    #[test]
    fn durable_recovery_notices_transfer_atomically_survive_crash_rollback_and_inaccessible_backup()
    {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("intents.sqlite");
        let idx_path = dir.path().join("index.json");
        let mut conn = intent_connection_in(&db_path).unwrap();

        // Real backup files on disk: one preserved, one already discarded (absent).
        let bak_preserved = dir.path().join(".aeroftp_bak_preserved.aerotmp");
        let bak_discarded = dir.path().join(".aeroftp_bak_discarded.aerotmp");
        std::fs::write(&bak_preserved, b"original-bytes").unwrap();
        let bak_preserved_s = bak_preserved.to_string_lossy().into_owned();
        let bak_discarded_s = bak_discarded.to_string_lossy().into_owned();

        // 1. Atomic transfer in `retire_sync_intent_tokens_in` + SQLite rollback check.
        let tok_retire = begin_intents_checked_in(
            &mut conn,
            "pair-r4",
            &["doc.txt".to_string()],
            None,
            &[],
            Some(&bak_preserved_s),
        )
        .unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO intent_backup(token, pair, backup_path) VALUES(?1, 'pair-r4', ?2)",
            rusqlite::params![&tok_retire[0], &bak_discarded_s],
        )
        .unwrap();

        // Inject a SQLite failure during `DELETE FROM intent_backup` to verify full rollback.
        conn.execute_batch(
            "CREATE TEMP TRIGGER fail_intent_backup_delete
             BEFORE DELETE ON intent_backup
             BEGIN
                 SELECT RAISE(ABORT, 'injected delete failure');
             END;",
        )
        .unwrap();
        let failed = retire_sync_intent_tokens_in(&mut conn, "pair-r4", &tok_retire);
        assert!(
            failed.is_err(),
            "injected SQLite error must fail retirement"
        );
        assert!(
            list_pending_recovery_backup_notices_in(&conn, Some("pair-r4"))
                .unwrap()
                .is_empty(),
            "rolled-back retirement must not leave partial recovery_backup_notices"
        );
        let remaining_intent_backups: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM intent_backup WHERE pair='pair-r4' AND token=?1",
                [&tok_retire[0]],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            remaining_intent_backups, 2,
            "rolled-back retirement must preserve intent_backup rows"
        );

        // Remove trigger and retire cleanly: preserved backup transfers atomically,
        // already-discarded (NotFound) backup does not create a spurious notice.
        conn.execute_batch("DROP TRIGGER temp.fail_intent_backup_delete;")
            .unwrap();
        retire_sync_intent_tokens_in(&mut conn, "pair-r4", &tok_retire).unwrap();
        assert_eq!(
            list_pending_recovery_backup_notices_in(&conn, Some("pair-r4")).unwrap(),
            vec![("doc.txt".to_string(), bak_preserved_s.clone())],
            "retirement must atomically transfer preserved backup and skip confirmed-absent backup"
        );

        // 2. Reading notices (simulating crash/restart before UI ack) never deletes them,
        //    and re-recording is persistently deduplicated.
        record_recovery_backup_notices_in(
            &mut conn,
            "pair-r4",
            &[("doc.txt".to_string(), bak_preserved_s.clone())],
        )
        .unwrap();
        drop(conn);
        let mut conn = intent_connection_in(&db_path).unwrap();
        assert_eq!(
            list_pending_recovery_backup_notices_in(&conn, None).unwrap(),
            vec![("doc.txt".to_string(), bak_preserved_s.clone())],
            "unacknowledged notice must survive restart without duplication"
        );

        // 3. Explicit UI ack deletes ONLY acknowledged notices.
        let removed = ack_recovery_backup_notices_in(
            &mut conn,
            &[("doc.txt".to_string(), bak_preserved_s.clone())],
        )
        .unwrap();
        assert_eq!(removed, 1);
        assert!(
            list_pending_recovery_backup_notices_in(&conn, Some("pair-r4"))
                .unwrap()
                .is_empty(),
            "explicit UI ack must clear acknowledged notice"
        );

        // 4. `save_index_with_intents_in` transfers preserved backups atomically
        //    before deleting `intent_backup`, including on orphan GC.
        let bak_save = dir.path().join(".aeroftp_bak_save.aerotmp");
        std::fs::write(&bak_save, b"save-orig").unwrap();
        let bak_save_s = bak_save.to_string_lossy().into_owned();
        let index = SyncIndex::new(dir.path().to_string_lossy().into_owned(), "/remote".into());
        let pair_save = index_filename(&index.local_path, &index.remote_path);
        let tok_save = begin_intents_checked_in(
            &mut conn,
            &pair_save,
            &["report.txt".to_string()],
            None,
            &[],
            Some(&bak_save_s),
        )
        .unwrap();
        save_index_with_intents_in(&mut conn, &idx_path, &index, &tok_save).unwrap();
        assert_eq!(
            list_pending_recovery_backup_notices_in(&conn, Some(&pair_save)).unwrap(),
            vec![("report.txt".to_string(), bak_save_s.clone())],
            "save_index_with_intents_in must atomically preserve notice before deleting intent_backup"
        );
        let _ =
            ack_recovery_backup_notices_in(&mut conn, &[("report.txt".to_string(), bak_save_s)]);

        // 5. Temporarily inaccessible backup (PermissionDenied) must NOT be treated
        //    as absent and must NOT cause notice deletion.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked_dir = dir.path().join("locked_subdir");
            std::fs::create_dir_all(&locked_dir).unwrap();
            let locked_bak = locked_dir.join(".aeroftp_bak_locked.aerotmp");
            std::fs::write(&locked_bak, b"locked-orig").unwrap();
            let locked_bak_s = locked_bak.to_string_lossy().into_owned();

            struct RestorePerms(std::path::PathBuf);
            impl Drop for RestorePerms {
                fn drop(&mut self) {
                    let _ =
                        std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
                }
            }
            let _guard = RestorePerms(locked_dir.clone());
            std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o000)).unwrap();

            // Skip permission assertion only if running as root (CAP_DAC_OVERRIDE).
            let probe = std::fs::metadata(&locked_bak);
            if matches!(probe, Err(ref e) if e.kind() == std::io::ErrorKind::PermissionDenied) {
                assert!(
                    !backup_file_is_confirmed_absent(&locked_bak_s),
                    "PermissionDenied must NEVER be treated as confirmed absent"
                );
                let tok_locked = begin_intents_checked_in(
                    &mut conn,
                    "pair-r4",
                    &["locked.txt".to_string()],
                    None,
                    &[],
                    Some(&locked_bak_s),
                )
                .unwrap();
                retire_sync_intent_tokens_in(&mut conn, "pair-r4", &tok_locked).unwrap();
                assert_eq!(
                    list_pending_recovery_backup_notices_in(&conn, Some("pair-r4")).unwrap(),
                    vec![("locked.txt".to_string(), locked_bak_s.clone())],
                    "inaccessible backup must still transfer to durable notices and survive reads"
                );
            }
        }
    }

    #[test]
    fn recovery_notices_gc_skips_active_inherited_backup_and_deduplicates_after_ack_and_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("intents_gc_ack.sqlite");
        let idx_path = dir.path().join("index_gc_ack.json");

        // 1. Verify concurrent schema migration from pre-`acked` table succeeds
        //    on two simultaneous connections without `duplicate column name: acked`
        //    and preserves pending rows.
        {
            let raw = rusqlite::Connection::open(&db_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE recovery_backup_notices(
                    pair TEXT NOT NULL,
                    original_path TEXT NOT NULL,
                    backup_path TEXT NOT NULL,
                    PRIMARY KEY(pair, original_path, backup_path)
                );
                INSERT INTO recovery_backup_notices(pair, original_path, backup_path)
                VALUES('legacy-pair', 'legacy.txt', '/tmp/.aeroftp_bak_legacy.aerotmp');",
            )
            .unwrap();
        }
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let db1 = db_path.clone();
        let db2 = db_path.clone();
        let b1 = std::sync::Arc::clone(&barrier);
        let b2 = std::sync::Arc::clone(&barrier);
        let t_mig1 = std::thread::spawn(move || {
            b1.wait();
            intent_connection_in(&db1).map(|_| ())
        });
        let t_mig2 = std::thread::spawn(move || {
            b2.wait();
            intent_connection_in(&db2).map(|_| ())
        });
        t_mig1
            .join()
            .unwrap()
            .expect("concurrent opener 1 must migrate cleanly");
        t_mig2
            .join()
            .unwrap()
            .expect("concurrent opener 2 must re-check schema inside IMMEDIATE tx without error");
        // Also verify direct concurrent calls to `migrate_recovery_backup_notices_schema`
        // on two already-open WAL connections racing past the outer PRAGMA check.
        let db_direct = dir.path().join("intents_direct_race.sqlite");
        {
            let raw = rusqlite::Connection::open(&db_direct).unwrap();
            raw.execute_batch(
                "PRAGMA journal_mode=WAL;
                CREATE TABLE recovery_backup_notices(
                    pair TEXT NOT NULL,
                    original_path TEXT NOT NULL,
                    backup_path TEXT NOT NULL,
                    PRIMARY KEY(pair, original_path, backup_path)
                );",
            )
            .unwrap();
        }
        let mut c1 = rusqlite::Connection::open(&db_direct).unwrap();
        c1.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
        let mut c2 = rusqlite::Connection::open(&db_direct).unwrap();
        c2.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
        let b_direct = std::sync::Arc::new(std::sync::Barrier::new(2));
        let bd1 = std::sync::Arc::clone(&b_direct);
        let bd2 = std::sync::Arc::clone(&b_direct);
        let td1 = std::thread::spawn(move || {
            bd1.wait();
            migrate_recovery_backup_notices_schema(&mut c1)
        });
        let td2 = std::thread::spawn(move || {
            bd2.wait();
            migrate_recovery_backup_notices_schema(&mut c2)
        });
        td1.join()
            .unwrap()
            .expect("direct concurrent migrator 1 must succeed");
        td2.join()
            .unwrap()
            .expect("direct concurrent migrator 2 must succeed");

        let mut conn = intent_connection_in(&db_path).unwrap();
        assert_eq!(
            list_pending_recovery_backup_notices_in(&conn, Some("legacy-pair")).unwrap(),
            vec![(
                "legacy.txt".to_string(),
                "/tmp/.aeroftp_bak_legacy.aerotmp".to_string()
            )],
            "migration to `acked` column must retain existing pending notices"
        );

        // 2. Full sequence: replacement (T1 -> T2 inheriting B1) -> GC -> ACK ->
        //    retirement of T2 -> restart.
        let bak_b1 = dir.path().join(".aeroftp_bak_b1.aerotmp");
        let bak_b2 = dir.path().join(".aeroftp_bak_b2.aerotmp");
        std::fs::write(&bak_b1, b"copy-v1").unwrap();
        std::fs::write(&bak_b2, b"copy-v2").unwrap();
        let b1_s = bak_b1.to_string_lossy().into_owned();
        let b2_s = bak_b2.to_string_lossy().into_owned();

        let index = SyncIndex::new(dir.path().to_string_lossy().into_owned(), "/remote".into());
        let pair_key = index_filename(&index.local_path, &index.remote_path);

        let t1 = begin_intents_checked_in(
            &mut conn,
            &pair_key,
            &["report.txt".to_string()],
            None,
            &[],
            Some(&b1_s),
        )
        .unwrap();
        // Replace T1 with T2, atomically inheriting B1 and attaching B2.
        let t2 = begin_intents_checked_in(
            &mut conn,
            &pair_key,
            &["report.txt".to_string()],
            None,
            &t1,
            Some(&b2_s),
        )
        .unwrap();
        assert_ne!(t1[0], t2[0]);

        // Unrelated clean save runs orphan GC on T1 while T2 is still active.
        save_index_with_intents_in(&mut conn, &idx_path, &index, &[]).unwrap();
        assert!(
            list_pending_recovery_backup_notices_in(&conn, Some(&pair_key))
                .unwrap()
                .is_empty(),
            "GC must NOT emit a notice for B1 while active replacement token T2 still owns B1"
        );

        // Even if the UI has already seen and ACKed B1 early (e.g. via live event),
        // retiring T2 later and restarting MUST NOT re-emit B1.
        record_recovery_backup_notices_in(
            &mut conn,
            &pair_key,
            &[("report.txt".to_string(), b1_s.clone())],
        )
        .unwrap();
        assert_eq!(
            ack_recovery_backup_notices_in(&mut conn, &[("report.txt".to_string(), b1_s.clone())])
                .unwrap(),
            1
        );

        // Now retire T2 (which owns both B1 and B2): only un-acked B2 becomes pending.
        retire_sync_intent_tokens_in(&mut conn, &pair_key, &t2).unwrap();
        assert_eq!(
            list_pending_recovery_backup_notices_in(&conn, Some(&pair_key)).unwrap(),
            vec![("report.txt".to_string(), b2_s.clone())],
            "retiring T2 must NOT re-insert already-ACKed B1, while surfacing un-acked B2"
        );

        // ACK B2, simulate restart, and re-record both -> zero duplicates.
        assert_eq!(
            ack_recovery_backup_notices_in(&mut conn, &[("report.txt".to_string(), b2_s.clone())])
                .unwrap(),
            1
        );
        drop(conn);
        let mut conn_restarted = intent_connection_in(&db_path).unwrap();
        record_recovery_backup_notices_in(
            &mut conn_restarted,
            &pair_key,
            &[
                ("report.txt".to_string(), b1_s),
                ("report.txt".to_string(), b2_s),
            ],
        )
        .unwrap();
        assert!(
            list_pending_recovery_backup_notices_in(&conn_restarted, Some(&pair_key))
                .unwrap()
                .is_empty(),
            "post-ACK notices must stay deduplicated across restarts and re-registration"
        );
    }

    #[test]
    fn round5_readonly_recovery_backup_notice_status_distinguishes_acked_pending_absent_and_errors()
    {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("intents-ro.sqlite3");
        let pair = "pair-ro";
        let bak_acked = "/tmp/.aeroftp_bak_ro_acked.aerotmp";
        let bak_pending = "/tmp/.aeroftp_bak_ro_pending.aerotmp";
        let bak_absent = "/tmp/.aeroftp_bak_ro_absent.aerotmp";

        // 1. Missing database file -> Absent (not an error, never creates file).
        assert_eq!(
            lookup_recovery_backup_notice_status_readonly_in(
                &db_path,
                pair,
                "report.txt",
                bak_absent
            )
            .unwrap(),
            RecoveryBackupNoticeStatus::Absent
        );
        assert!(
            !db_path.exists(),
            "read-only lookup must never create the SQLite database file"
        );

        // 2. Populate Acked + Pending rows, close connection, then make DB read-only.
        {
            let mut conn = intent_connection_in(&db_path).unwrap();
            record_recovery_backup_notices_in(
                &mut conn,
                pair,
                &[
                    ("report.txt".to_string(), bak_acked.to_string()),
                    ("notes.txt".to_string(), bak_pending.to_string()),
                ],
            )
            .unwrap();
            assert_eq!(
                ack_recovery_backup_notices_in(
                    &mut conn,
                    &[("report.txt".to_string(), bak_acked.to_string())]
                )
                .unwrap(),
                1
            );
            // Checkpoint WAL so the main DB file alone holds committed state in read-only mode.
            let _ =
                conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE;");
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o444)).unwrap();
        }

        assert_eq!(
            lookup_recovery_backup_notice_status_readonly_in(
                &db_path,
                pair,
                "report.txt",
                bak_acked
            )
            .unwrap(),
            RecoveryBackupNoticeStatus::Acked
        );
        assert_eq!(
            lookup_recovery_backup_notice_status_readonly_in(
                &db_path,
                pair,
                "notes.txt",
                bak_pending
            )
            .unwrap(),
            RecoveryBackupNoticeStatus::Pending
        );
        assert_eq!(
            lookup_recovery_backup_notice_status_readonly_in(
                &db_path,
                pair,
                "other.txt",
                bak_absent
            )
            .unwrap(),
            RecoveryBackupNoticeStatus::Absent
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o644));
        }

        // 3. Corrupt / non-SQLite database file -> Err (caller retains fallback).
        let corrupt_path = dir.path().join("corrupt.sqlite3");
        std::fs::write(&corrupt_path, b"not a valid sqlite database header").unwrap();
        assert!(
            lookup_recovery_backup_notice_status_readonly_in(
                &corrupt_path,
                pair,
                "report.txt",
                bak_acked
            )
            .is_err(),
            "corrupt/unreadable DB must return Err rather than falsely claiming Acked or Absent"
        );

        // 4. Confirmed ACK returns exact identities (newly acked + already acked=1)
        //    and excludes absent/unpersisted fallback notices (partial batch included).
        {
            let mut conn = intent_connection_in(&db_path).unwrap();
            let confirmed = ack_recovery_backup_notices_confirmed_in(
                &mut conn,
                &[
                    ("report.txt".to_string(), bak_acked.to_string()),
                    ("notes.txt".to_string(), bak_pending.to_string()),
                    ("missing.txt".to_string(), bak_absent.to_string()),
                ],
            )
            .unwrap();
            assert_eq!(
                confirmed,
                vec![
                    ("report.txt".to_string(), bak_acked.to_string()),
                    ("notes.txt".to_string(), bak_pending.to_string()),
                ],
                "confirmed ACK must include already-acked and newly-acked rows while excluding absent notices"
            );
            // Calling again for only an absent notice returns empty Vec.
            let confirmed_absent = ack_recovery_backup_notices_confirmed_in(
                &mut conn,
                &[("missing.txt".to_string(), bak_absent.to_string())],
            )
            .unwrap();
            assert!(
                confirmed_absent.is_empty(),
                "absent fallback notice must not be confirmed as ACKed"
            );
        }
    }
}
