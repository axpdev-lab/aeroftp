// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! AeroCloud incremental sync: the paths the watcher saw change, one by one.
//!
//! A full sync lists the whole remote folder. Between two full scans the
//! watcher says which local paths changed, and this pass syncs those paths
//! only. It reads each one on disk and against the baseline first, and asks
//! the remote about a path (one `stat`) only when the local side changed
//! since the baseline. The answer goes through the classifier, conflict
//! strategy and executor the full sync uses, so a path ends where a full sync
//! would have put it. It lists a remote folder only where the server may
//! hold several files of one name (Google Drive, MEGA), which no `stat` tells.
//!
//! What it cannot see is a change made on the remote by another device: that
//! arrives with the next full scan. For the same reason it never deletes a
//! local file because its remote copy is gone. That is a remote change, and
//! the full scan decides it behind its safety gate, which knows a remote
//! folder that vanished as a whole from a few files deleted on purpose.

#[cfg(test)]
use super::open_aerocloud_provider;
use super::{
    CloudService, FailedPath, PairCycleError, PairCycleReport, ProviderScanTraits, ScanScope,
    SkippedEntry, SyncOperationResult, UpdatePolicy,
};
use crate::cloud_config::{CloudConfig, CloudSyncStatus};
use crate::credential_store;
use crate::providers::{ProviderError, ProviderType, RemoteEntry, StorageProvider};
use crate::sync::{
    classify_with_summary, decide_sync_action, local_changed_since, normalize_relative_key,
    timestamps_equal, CompareDirection, CompareOptions, ComparedPath, FileComparison, FileInfo,
    SyncAction, SyncIndex, SyncIndexEntry, SyncStatus, SYNC_INDEX_VERSION,
};
use crate::sync_core::mtime::ModifyWindow;
use crate::sync_ignore::AeroIgnore;
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use tauri::AppHandle;

/// The most paths that need the remote one incremental pass takes on while a
/// full scan is allowed. Past it one listing of the folder costs less than a
/// `stat` per path, and the scheduler runs the full scan instead. When the
/// provider's floor keeps the full scan away, the pass takes them all.
pub const REMOTE_WORK_LIMIT: usize = 500;

/// The most local entries one pass reads while it expands the folders that
/// changed (a folder moved in, renamed or removed). Past it the change is a
/// whole tree, which only a full scan reads. Small under test, whose trees
/// the test writes.
const LOCAL_EXPANSION_LIMIT: usize = if cfg!(test) { 64 } else { 50_000 };

/// More renames than this in one pass are not tried on the remote one by
/// one: they are synced as removals and creations.
const RENAME_LIMIT: usize = 256;

/// What the watcher reported for one pair since its last cycle, as absolute
/// local paths. Lost events are not here: the scheduler answers them with a
/// full scan (see `crate::cloud_scan_schedule`).
#[derive(Debug, Clone, Default)]
pub struct LocalChanges {
    pub paths: Vec<PathBuf>,
    /// `(from, to)`: their paths are in `paths` too.
    pub renames: Vec<(PathBuf, PathBuf)>,
}

impl LocalChanges {
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.renames.is_empty()
    }
}

/// What the scheduler knows about a pair's provider before connecting.
#[derive(Debug, Clone, Copy)]
pub struct IncrementalHints {
    /// Whether local sizes are read against the baseline. False for a pair
    /// whose provider does not report exact sizes (an overlay that sizes on
    /// the wire, whose baseline size is the wire's). Unknown reads as true,
    /// which can only send more paths to the remote, never fewer.
    pub compare_size: bool,
}

/// The incremental pass for one pair, planned on the local side.
pub enum IncrementalPrep {
    /// Every changed path settled without asking the remote.
    Settled { full_scan_wanted: Option<String> },
    /// Some paths need the remote.
    Work {
        plan: Box<IncrementalPlan>,
        full_scan_wanted: Option<String>,
    },
    /// No incremental pass can run: only a full scan can sync the pair.
    FullScanOnly(String),
}

/// The paths of one incremental pass that need the remote.
pub struct IncrementalPlan {
    config_identity: serde_json::Value,
    root_identity: Option<super::LocalRootIdentity>,
    /// The saved profile the plan's baseline was read for
    /// ([`CloudConfig::resolved_profile_id`], which the identity above
    /// leaves out), and the endpoint the saved settings named then
    /// ([`crate::cloud_provider_factory::current_endpoint_fingerprint`]):
    /// the pass runs only on a connection to both.
    profile_id: Option<String>,
    endpoint: Option<String>,
    /// The account the plan was prepared on (the account a connection reads
    /// for, [`crate::cloud_provider_factory::OpenedCloudProvider::reads_account`]):
    /// two accounts can hold a profile with the same id (an import), and an
    /// app-login profile has no endpoint to tell them apart.
    account: Option<i64>,
    renames: Vec<PlannedRename>,
    /// Relative key -> the local copy, `None` when it is gone.
    work: BTreeMap<String, Option<FileInfo>>,
    /// Identity and version proofs captured AT PLANNING TIME for local paths
    /// inspected by `Disk::entry`, so any replacement (even same-size/same-mtime)
    /// during subsequent remote stats is rejected before certification.
    work_proofs: HashMap<String, crate::cloud_filter_packaged_policy::VerifiedLocalProof>,
    /// The baseline, with the planned renames applied.
    index: SyncIndex,
    /// Exact raw `.aeroignore` text read when planning this incremental pass.
    plan_aeroignore_raw: Option<String>,
}

/// Invalidate prepared work on rule, profile or root changes; scan time is only bookkeeping.
fn config_identity(config: &CloudConfig) -> Result<serde_json::Value, String> {
    let mut value = serde_json::to_value(config).map_err(|error| error.to_string())?;
    if let Some(fields) = value.as_object_mut() {
        fields.remove("last_sync");
    }
    Ok(value)
}

impl IncrementalPlan {
    /// How many remote round trips the plan starts with: one per path, one
    /// per rename.
    pub fn remote_work(&self) -> usize {
        self.work.len() + self.renames.len()
    }
}

/// A local rename to replay on the remote, so the copy there moves instead
/// of being deleted and sent again.
struct PlannedRename {
    from: String,
    to: String,
    is_dir: bool,
    /// The baseline entries the rename moved, `(old key, new key)`.
    moved: Vec<(String, String)>,
    /// What the renamed paths need when the remote refuses the rename: the
    /// old ones a delete, the new ones an upload.
    fallback: BTreeMap<String, Option<FileInfo>>,
}

impl PlannedRename {
    /// Move the baseline entries under `from` to `to`.
    fn apply(&mut self, index: &mut SyncIndex) {
        let old_keys: Vec<String> = index
            .files
            .keys()
            .filter(|key| *key == &self.from || is_under(key, &self.from))
            .cloned()
            .collect();
        for old in old_keys {
            let new = format!("{}{}", self.to, &old[self.from.len()..]);
            if let Some(entry) = index.files.remove(&old) {
                index.files.insert(new.clone(), entry);
                self.moved.push((old, new));
            }
        }
    }

    /// Put the moved entries back.
    fn restore(&self, index: &mut SyncIndex) {
        for (old, new) in &self.moved {
            if let Some(entry) = index.files.remove(new) {
                index.files.insert(old.clone(), entry);
            }
        }
    }
}

/// A local path as the full scan would read it.
#[derive(Debug, Clone)]
enum Local {
    File(FileInfo),
    Dir(FileInfo),
    Absent,
    /// A link, a path under one, or a path that cannot be read: the scan
    /// leaves it out, so nothing is decided about it.
    Skipped,
}

impl Local {
    fn info(&self) -> Option<&FileInfo> {
        match self {
            Local::File(info) | Local::Dir(info) => Some(info),
            Local::Absent | Local::Skipped => None,
        }
    }
}

/// Whether `path` is strictly below the folder `dir` (both relative keys).
fn is_under(path: &str, dir: &str) -> bool {
    path.len() > dir.len() && path.starts_with(dir) && path.as_bytes()[dir.len()] == b'/'
}

/// A legacy alias must not be the literal name of another local sibling.
/// Read actual directory names: `exists(alias)` also succeeds for the same
/// object on normalization-insensitive filesystems such as macOS APFS.
fn legacy_alias_is_unoccupied(
    root: &Path,
    requested: &str,
    alias: &str,
    listings: &mut HashMap<PathBuf, Option<HashSet<std::ffi::OsString>>>,
) -> bool {
    let mut parent = root.to_path_buf();
    for (want, candidate) in requested.split('/').zip(alias.split('/')) {
        if want != candidate {
            let names = listings.entry(parent.clone()).or_insert_with(|| {
                match std::fs::read_dir(&parent) {
                    Ok(entries) => entries
                        .map(|entry| entry.map(|e| e.file_name()))
                        .collect::<Result<HashSet<_>, _>>()
                        .ok(),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(HashSet::new()),
                    Err(_) => None,
                }
            });
            let Some(names) = names else { return false };
            if names.contains(std::ffi::OsStr::new(candidate)) {
                return false;
            }
        }
        parent.push(candidate);
    }
    true
}

/// Whether one path is the other or under it.
fn related(a: &str, b: &str) -> bool {
    a == b || is_under(a, b) || is_under(b, a)
}

/// Reads local paths the way the full scan does: links are not followed.
struct Disk<'a> {
    root: &'a Path,
    /// The root with its links resolved, when that is another path: FSEvents
    /// reports paths under it (`/var` is `/private/var` on macOS).
    resolved_root: Option<PathBuf>,
    /// Folder key -> whether it is a link or unreadable.
    blocked: HashMap<String, bool>,
    /// Identity/version proofs captured at the exact moment `Disk::entry`
    /// stated each local path during planning.
    proofs: HashMap<String, crate::cloud_filter_packaged_policy::VerifiedLocalProof>,
}

impl<'a> Disk<'a> {
    fn new(root: &'a Path) -> Self {
        Self {
            root,
            resolved_root: root.canonicalize().ok().filter(|resolved| resolved != root),
            blocked: HashMap::new(),
            proofs: HashMap::new(),
        }
    }

    /// The relative key of an absolute path under the root, `None` for the
    /// root itself, a path outside it, or a name that is not UTF-8 (the scan
    /// keys such a name lossily, and the lossy key names no file on disk: read
    /// as gone, it would delete the remote copy).
    fn key(&self, path: &Path) -> Option<String> {
        let relative = match path.strip_prefix(self.root) {
            Ok(relative) => relative,
            Err(_) => path.strip_prefix(self.resolved_root.as_deref()?).ok()?,
        };
        let key = normalize_relative_key(relative.to_str()?);
        (!key.is_empty()).then_some(key)
    }

    /// Whether a folder above `key` is a link or cannot be read.
    fn under_blocked(&mut self, key: &str) -> bool {
        let root = self.root;
        key.match_indices('/').any(|(end, _)| {
            let prefix = &key[..end];
            *self.blocked.entry(prefix.to_string()).or_insert_with(|| {
                match std::fs::symlink_metadata(root.join(prefix)) {
                    Ok(meta) => meta.file_type().is_symlink(),
                    Err(e) => e.kind() != std::io::ErrorKind::NotFound,
                }
            })
        })
    }

    fn entry(&mut self, key: &str) -> Local {
        if self.under_blocked(key) {
            return Local::Skipped;
        }
        let path = self.root.join(key);
        let name = key.rsplit('/').next().unwrap_or(key).to_string();
        self.read_local_with_proof(key, &path, name)
    }

    /// Shared local metadata + identity/USN proof capture used by both
    /// `Disk::entry` and `Disk::walk` so walked descendants carry planning-time
    /// proofs without triggering artificial divergence during execution.
    fn read_local_with_proof(&mut self, key: &str, path: &Path, name: String) -> Local {
        let captured_proof = if CloudService::should_collect_verified_proofs() {
            CloudService::capture_scan_proof(path)
        } else {
            None
        };
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() => Local::Skipped,
            Ok(meta) => {
                let local = local_info(path, &meta, name);
                if let (Some(proof), Some(info)) = (captured_proof, local.info()) {
                    if CloudService::proof_matches_file_info(&proof, info) {
                        self.proofs.insert(key.to_string(), proof);
                    }
                }
                local
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Local::Absent,
            Err(_) => Local::Skipped,
        }
    }

    /// Read the folder `key` and everything the scan walks under it into
    /// `out`, spending `budget`. `Err` when the budget runs out.
    fn walk(
        &mut self,
        key: &str,
        scope: &ScanScope,
        out: &mut BTreeMap<String, Local>,
        budget: &mut usize,
    ) -> Result<(), ()> {
        // A folder that cannot be read keeps what it holds for the full scan.
        let Ok(entries) = std::fs::read_dir(self.root.join(key)) else {
            return Ok(());
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let child = format!("{key}/{name}");
            let local = self.read_local_with_proof(&child, &path, name.clone());
            if matches!(local, Local::Skipped | Local::Absent) {
                continue;
            }
            // A bulk download stages its files beside their destination
            // (Proton, MEGAcmd): partial files there are never content, as
            // for the full scan and the watchers.
            let is_dir = matches!(local, Local::Dir(_));
            if is_dir && crate::providers::atomic_write::is_download_staging_dir_name(&name) {
                self.proofs.remove(&child);
                continue;
            }
            *budget = budget.checked_sub(1).ok_or(())?;
            out.insert(child.clone(), local);
            if is_dir && scope.walks(&child) {
                self.walk(&child, scope, out, budget)?;
            }
        }
        Ok(())
    }
}

fn local_info(path: &Path, meta: &std::fs::Metadata, name: String) -> Local {
    let is_dir = meta.is_dir();
    let info = FileInfo {
        name,
        path: path.to_string_lossy().into_owned(),
        size: if is_dir { 0 } else { meta.len() },
        modified: meta.modified().ok().map(DateTime::<Utc>::from),
        is_dir,
        checksum: None,
        checksum_alg: None,
    };
    if is_dir {
        Local::Dir(info)
    } else {
        Local::File(info)
    }
}

/// Plan the incremental pass for `changes`: everything decided on the local
/// side, before any connection. Loads the pair's baseline.
pub fn prepare_incremental(
    config: &CloudConfig,
    changes: &LocalChanges,
    hints: IncrementalHints,
) -> Result<IncrementalPrep, String> {
    prepare_incremental_with_store(config, None, changes, hints)
}

/// [`prepare_incremental`], with the profile and the endpoint the saved
/// settings in `store` name now bound to the plan: the background worker's
/// form. The profile is resolved as the worker resolves it when `config`
/// does not carry it yet. A plan prepared without a store binds the profile
/// `config` carries and no endpoint, and runs only on a connection that
/// reports the same: a profile unknown at prepare and known at the connect
/// is a difference, and the pass is refused.
pub fn prepare_incremental_with_store(
    config: &CloudConfig,
    store: Option<&credential_store::CredentialStore>,
    changes: &LocalChanges,
    hints: IncrementalHints,
) -> Result<IncrementalPrep, String> {
    let mut config = config.clone();
    crate::cloud_provider_factory::resolve_scheduler_profile(store, &mut config);
    let config = &config;
    // The endpoint the saved settings name now, when they can be read (a
    // direct-auth profile in an open vault); `None` otherwise. Read on the
    // active account's list: the plan is prepared before any connection
    // captures one. The connection's own endpoint, read for its captured
    // account, must equal it or the pass is refused, and a switch after the
    // capture is refused by the connection's own account check.
    // The account is captured first and the endpoint read for it, as a
    // connection reads its endpoint for the account it captured.
    let account = store.and_then(|_| {
        crate::user_partitions::gui_account_snapshot()
            .ok()
            .map(|account| {
                account
                    .user
                    .unwrap_or(crate::user_partitions::LEGACY_ONLY_ACCOUNT)
            })
    });
    let endpoint = store.and_then(|store| {
        crate::cloud_provider_factory::current_endpoint_fingerprint(store, config, account)
            .ok()
            .flatten()
    });
    let local = config.local_folder.to_string_lossy().to_string();
    // An index that cannot be read is no baseline, as the full sync reads it.
    let index = crate::sync::load_sync_index_for_profile(
        &local,
        &config.remote_folder,
        config.server_profile_id.as_deref(),
    )
    .ok()
    .flatten();
    let mut prep = plan(config, index, changes, hints)?;
    if let IncrementalPrep::Work { plan, .. } = &mut prep {
        plan.endpoint = endpoint;
        plan.account = account;
    }
    Ok(prep)
}

fn plan(
    config: &CloudConfig,
    index: Option<SyncIndex>,
    changes: &LocalChanges,
    hints: IncrementalHints,
) -> Result<IncrementalPrep, String> {
    plan_with_packaged(
        config,
        index,
        changes,
        hints,
        crate::windows_packaging::is_packaged(),
    )
}

fn plan_with_packaged(
    config: &CloudConfig,
    index: Option<SyncIndex>,
    changes: &LocalChanges,
    hints: IncrementalHints,
    packaged: bool,
) -> Result<IncrementalPrep, String> {
    let root = config.local_folder.as_path();
    if !root.is_dir() {
        return Err(format!(
            "{}: the local folder is missing; nothing is synced until it is back",
            root.display()
        ));
    }
    let root_identity = super::LocalRootIdentity::read(root);
    if index
        .as_ref()
        .is_some_and(|index| index.setup_id != config.setup_id)
    {
        return Ok(IncrementalPrep::FullScanOnly(
            "the baseline is of an earlier setup: only a full scan can take it over".to_string(),
        ));
    }
    let Some(mut index) = crate::sync::bind_index_to_setup(index, config.setup_id.as_deref())
    else {
        return Ok(IncrementalPrep::FullScanOnly(
            "the pair has no baseline yet".to_string(),
        ));
    };
    if !index.unverified_keys.is_empty() {
        // Written back by a pass that compared only a few of them, they would
        // read as synced (see `save_unsettled_into`); a full scan compares
        // them all.
        return Ok(IncrementalPrep::FullScanOnly(
            "the baseline holds paths an older index wrote that only a full scan can confirm"
                .to_string(),
        ));
    }
    let scope = ScanScope::new_with_packaged(config, packaged)?;
    let mut disk = Disk::new(root);
    let mut full_scan_wanted = None;

    let mut touched: BTreeSet<String> = changes
        .paths
        .iter()
        .filter_map(|path| disk.key(path))
        .collect();
    let mut candidates = Vec::new();
    for (from, to) in &changes.renames {
        match (disk.key(from), disk.key(to)) {
            (Some(from), Some(to)) if from != to => {
                touched.insert(from.clone());
                touched.insert(to.clone());
                candidates.push((from, to));
            }
            (from, to) => touched.extend(from.into_iter().chain(to)),
        }
    }
    if touched.contains(".aeroignore") {
        // What the new rules include that the old ones left out was never
        // reported by the watcher: only a full scan reads it.
        full_scan_wanted = Some("the .aeroignore rules changed".to_string());
    }

    // A remote rename could replace a newer destination without consulting
    // its timestamp. One-way Update compares both paths before any write.
    let mut renames =
        if config.update_only && config.sync_direction != CompareDirection::Bidirectional {
            Vec::new()
        } else {
            plan_renames(&candidates, &mut index, &mut disk, &scope, config)
        };

    // Every path the changes reach: the changed ones, what a folder that
    // changed holds on disk, and what the baseline holds under it (a folder
    // replaced or removed leaves baseline entries no event names).
    let too_many = || {
        Ok(IncrementalPrep::FullScanOnly(
            "too many local paths changed at once".to_string(),
        ))
    };
    let mut locals: BTreeMap<String, Local> = BTreeMap::new();
    let mut budget = LOCAL_EXPANSION_LIMIT;
    let baseline_keys: BTreeSet<String> = index.files.keys().cloned().collect();
    for key in &touched {
        let local = disk.entry(key);
        let walk = matches!(local, Local::Dir(_)) && scope.walks(key);
        locals.insert(key.clone(), local);
        if walk && disk.walk(key, &scope, &mut locals, &mut budget).is_err() {
            return too_many();
        }
        // `/` sorts right before `0`: the range is every key under `key/`.
        for below in baseline_keys.range(format!("{key}/")..format!("{key}0")) {
            if !locals.contains_key(below) {
                let Some(left) = budget.checked_sub(1) else {
                    return too_many();
                };
                budget = left;
                let local = disk.entry(below);
                locals.insert(below.clone(), local);
            }
        }
    }

    let mut work = BTreeMap::new();
    for (key, local) in &locals {
        let base = index.files.get(key);
        let is_dir = match local {
            Local::Dir(_) => true,
            Local::File(_) => false,
            Local::Absent => base.is_some_and(|entry| entry.is_dir),
            Local::Skipped => continue,
        };
        // Outside the scan's rules: neither side of it is synced.
        if !scope.lists(key, is_dir) {
            continue;
        }
        match (local, base) {
            (Local::File(info), Some(entry))
                if !entry.is_dir && !changed_since(info, entry, hints.compare_size) => {}
            (Local::Dir(_), Some(entry)) if entry.is_dir => {}
            (Local::Absent, None)
                if config.update_only
                    && config.sync_direction == CompareDirection::LocalToRemote =>
            {
                // A remove event can name a file this device never synced.
                // Stat the destination so it can be kept and reported, never
                // inferred to be a user-approved delete from the event alone.
                work.insert(key.clone(), None);
            }
            (Local::Absent, None) => {}
            (Local::Absent, Some(_)) => {
                work.insert(key.clone(), None);
            }
            (Local::File(info) | Local::Dir(info), _) => {
                work.insert(key.clone(), Some(info.clone()));
            }
            (Local::Skipped, _) => {}
        }
    }

    // What each rename's paths need if the remote refuses it: the moved
    // baseline entries read as deleted, the new paths as new.
    for rename in &mut renames {
        for (old, new) in &rename.moved {
            let is_dir = index.files.get(new).is_some_and(|entry| entry.is_dir);
            if scope.lists(old, is_dir) {
                rename.fallback.insert(old.clone(), None);
            }
        }
        for (key, local) in &locals {
            if key == &rename.to || is_under(key, &rename.to) {
                if let Some(info) = local.info().filter(|info| scope.lists(key, info.is_dir)) {
                    rename.fallback.insert(key.clone(), Some(info.clone()));
                }
            }
        }
    }

    if work.is_empty() && renames.is_empty() {
        return Ok(IncrementalPrep::Settled { full_scan_wanted });
    }
    if root_identity != super::LocalRootIdentity::read(root) {
        return Err("AeroCloud local root changed during watcher preparation; discard plan".into());
    }
    Ok(IncrementalPrep::Work {
        plan: Box::new(IncrementalPlan {
            config_identity: config_identity(config)?,
            root_identity,
            profile_id: config.resolved_profile_id.clone(),
            endpoint: None,
            account: None,
            renames,
            work,
            work_proofs: disk.proofs,
            index,
            plan_aeroignore_raw: scope.aeroignore_raw,
        }),
        full_scan_wanted,
    })
}

/// Whether the local file changed since the baseline, as the classifier reads
/// it, and more readily: a time either side lacks reads as a change, so the
/// remote is asked rather than the path settled on a guess.
fn changed_since(local: &FileInfo, entry: &SyncIndexEntry, compare_size: bool) -> bool {
    local.modified.is_none()
        || entry.modified.is_none()
        || local_changed_since(local, entry, compare_size)
}

/// The renames among `candidates` that can be replayed on the remote, with
/// their baseline entries moved in `index`. A rename qualifies when it is a
/// pure move a full sync would turn into "delete the old remote copy, send
/// the new local one": the old path is gone locally and synced, the new one
/// exists locally with the same kind and nothing synced at or under it, the
/// pair's direction sends new files and propagates local deletes, and no
/// other rename of the pass touches the same paths (each must stand alone,
/// since the remote may refuse any of them).
fn plan_renames(
    candidates: &[(String, String)],
    index: &mut SyncIndex,
    disk: &mut Disk<'_>,
    scope: &ScanScope,
    config: &CloudConfig,
) -> Vec<PlannedRename> {
    let mut planned = Vec::new();
    if candidates.len() > RENAME_LIMIT {
        return planned;
    }
    let deletes_remote = decide_sync_action(
        &SyncStatus::RemoteOnly,
        &config.sync_direction,
        true,
        config.preserve_remote_deletes,
    ) == SyncAction::DeleteRemote;
    let uploads = decide_sync_action(
        &SyncStatus::LocalOnly,
        &config.sync_direction,
        false,
        config.preserve_remote_deletes,
    ) == SyncAction::Upload;
    if !deletes_remote || !uploads {
        return planned;
    }
    let literal_endpoints: Vec<bool> = {
        let remote_keys = crate::sync::RemoteKeyIndex::build(index);
        candidates
            .iter()
            .map(|(from, to)| {
                remote_keys.project(from).as_deref() == Some(from.as_str())
                    && remote_keys.project(to).as_deref() == Some(to.as_str())
            })
            .collect()
    };
    for (i, (from, to)) in candidates.iter().enumerate() {
        let overlaps = candidates
            .iter()
            .enumerate()
            .any(|(j, (other_from, other_to))| {
                i != j
                    && [other_from, other_to]
                        .iter()
                        .any(|other| related(from, other) || related(to, other))
            });
        if overlaps || related(from, to) {
            continue;
        }
        // A folder may have no row of its own (a backend that lists none)
        // while the files under it are synced.
        let is_dir = match index.files.get(from) {
            Some(entry) => entry.is_dir,
            None if index.files.keys().any(|key| is_under(key, from)) => true,
            None => continue,
        };
        let kind_matches = match disk.entry(to) {
            Local::Dir(_) => is_dir,
            Local::File(_) => !is_dir,
            Local::Absent | Local::Skipped => false,
        };
        if !kind_matches
            || !matches!(disk.entry(from), Local::Absent)
            || !scope.lists(from, is_dir)
            || !scope.lists(to, is_dir)
            || index.files.keys().any(|key| key == to || is_under(key, to))
        {
            continue;
        }
        // Fast rename uses literal paths. If either endpoint (or a child)
        // has another remote identity, let the ordinary mapped paths handle
        // it instead of moving a possibly unrelated literal remote sibling.
        if !literal_endpoints[i]
            || index
                .remote_spellings
                .keys()
                .any(|key| key == from || is_under(key, from))
        {
            continue;
        }
        // A rename moves the remote copy on the word of the baseline, as a
        // deletion does.
        if index
            .history_only_keys
            .iter()
            .any(|key| key == from || is_under(key, from))
        {
            continue;
        }
        let mut rename = PlannedRename {
            from: from.clone(),
            to: to.clone(),
            is_dir,
            moved: Vec::new(),
            fallback: BTreeMap::new(),
        };
        rename.apply(index);
        planned.push(rename);
    }
    planned
}

/// What the remote holds at `path`: `None` when nothing. A `stat` that fails
/// for another reason than absence is settled by `exists`, the way the full
/// sync settles a failed `cd` of its folder; one that cannot answer either
/// is an error, never an absence.
pub(super) async fn remote_state<P: StorageProvider + ?Sized>(
    provider: &mut P,
    path: &str,
) -> Result<Option<RemoteEntry>, String> {
    match provider.stat(path).await {
        Ok(entry) => Ok(Some(entry)),
        Err(ProviderError::NotFound(_)) => Ok(None),
        Err(stat_error) => match provider.exists(path).await {
            Ok(false) => Ok(None),
            Ok(true) => Err(format!("it exists but cannot be read: {stat_error}")),
            Err(e) => Err(format!("{stat_error}; checking it exists failed too: {e}")),
        },
    }
}

/// The names each remote folder a pass looked into holds more than once.
type DoubledNames = HashMap<String, HashMap<String, Option<bool>>>;

/// The first part of `key`, a path under `remote_root`, whose name the server
/// holds more than once, and whether it is a folder (see
/// [`crate::sync_core::scan::doubled_names`]). A request by path reaches one
/// of the copies, so the pass leaves such a path to the user, as the full scan
/// does. Asked only of the servers that allow it, one listing per folder.
async fn doubled_part<P: StorageProvider + ?Sized>(
    provider: &mut P,
    remote_root: &str,
    key: &str,
    listed: &mut DoubledNames,
) -> Result<Option<(String, Option<bool>)>, String> {
    if !matches!(
        provider.provider_type(),
        ProviderType::GoogleDrive | ProviderType::Mega
    ) {
        return Ok(None);
    }
    let mut folder = remote_root.to_string();
    let mut start = 0;
    for name in key.split('/') {
        let end = start + name.len();
        if !listed.contains_key(&folder) {
            let path = if folder.is_empty() { "/" } else { &folder };
            let names = match provider.list(path).await {
                Ok(entries) => crate::sync_core::scan::doubled_names(&entries),
                // Not there yet, so nothing under it is there twice.
                Err(ProviderError::NotFound(_)) => return Ok(None),
                Err(e) => return Err(e.to_string()),
            };
            listed.insert(folder.clone(), names);
        }
        if let Some(is_dir) = listed[&folder].get(name) {
            return Ok(Some((key[..end].to_string(), *is_dir)));
        }
        folder = format!("{folder}/{name}");
        start = end + 1;
    }
    Ok(None)
}

/// The first folder above `key`, a path under `remote_root`, that is a link on
/// the server. A request by path goes through it, to files that can lie outside
/// the sync folder, so the pass leaves what is under it alone, as the full scan
/// does. Asked only of the servers that have links, one `stat` per folder. The
/// path itself is not asked about: the caller reads it anyway.
async fn link_above<P: StorageProvider + ?Sized>(
    provider: &mut P,
    remote_root: &str,
    key: &str,
    asked: &mut HashMap<String, bool>,
) -> Result<Option<String>, String> {
    if !matches!(
        provider.provider_type(),
        ProviderType::Sftp
            | ProviderType::Scp
            | ProviderType::Ftp
            | ProviderType::Ftps
            | ProviderType::Local
    ) {
        return Ok(None);
    }
    for (end, _) in key.match_indices('/') {
        let folder = &key[..end];
        let is_link = match asked.get(folder) {
            Some(is_link) => *is_link,
            None => {
                // Not there yet, so neither is anything under it.
                let Some(entry) =
                    remote_state(provider, &format!("{remote_root}/{folder}")).await?
                else {
                    return Ok(None);
                };
                asked.insert(folder.to_string(), entry.is_symlink);
                entry.is_symlink
            }
        };
        if is_link {
            return Ok(Some(folder.to_string()));
        }
    }
    Ok(None)
}

/// The remote copy as the full scan's listing would describe it.
fn remote_info(key: &str, path: &str, entry: &RemoteEntry) -> FileInfo {
    FileInfo {
        name: key.rsplit('/').next().unwrap_or(key).to_string(),
        path: path.to_string(),
        size: if entry.is_dir { 0 } else { entry.size },
        modified: entry
            .modified
            .as_deref()
            .and_then(crate::parse_remote_datetime),
        is_dir: entry.is_dir,
        checksum_alg: None,
        checksum: entry.metadata.get("content_hash").cloned(),
    }
}

/// Give `info` the time the full scan's listing would, where a `stat` tells
/// another one: an S3 object sent with its source time has that in `stat` and
/// the time of its upload in the listing. The source time stays when it is the
/// baseline's: our own upload recorded it there, and the listed time is then
/// the server's stamp on that upload, not a change.
fn date_as_listed(
    info: &mut FileInfo,
    entry: &RemoteEntry,
    baseline: Option<&SyncIndexEntry>,
    window: ModifyWindow,
) {
    let listed = entry
        .metadata
        .get(crate::providers::s3::LISTED_TIME_KEY)
        .and_then(|time| crate::parse_remote_datetime(time));
    if listed.is_some()
        && baseline.is_none_or(|known| !timestamps_equal(info.modified, known.modified, window))
    {
        info.modified = listed;
    }
}

/// Whether the local folder holds nothing, or is gone: a pass that would
/// propagate deletes from such a folder trips the safety gate.
pub(super) fn local_root_is_empty(root: &Path) -> bool {
    std::fs::read_dir(root).map_or(true, |mut entries| entries.next().is_none())
}

/// Distinguish confirmed absence from an unreadable path or a parent link.
pub(super) fn local_source_is_absent(root: &Path, key: &str) -> Result<bool, String> {
    match Disk::new(root).entry(key) {
        Local::Absent => Ok(true),
        Local::File(_) | Local::Dir(_) => Ok(false),
        Local::Skipped => Err("source path cannot be safely inspected; deletion refused".into()),
    }
}

/// How an executed pass ended.
pub(super) enum IncrementalRun {
    /// With the paths that failed.
    Done(SyncOperationResult, Vec<FailedPath>),
    /// The remote refused renames whose paths, synced one by one, came to
    /// more than the pass takes. What ran is reported; the rest needs a full
    /// scan.
    TooLarge(SyncOperationResult),
}

struct IncrementalReport {
    paths: HashSet<String>,
    settled: Vec<String>,
}

impl CloudService {
    /// Run `plan` against `provider` and save the baseline it leaves.
    /// Publishes landed/restored KeepBoth rows through the root-checked
    /// KeepBoth intent path so dropped baselines can re-establish cleanly and
    /// surfaces any publication failure in `result.errors` (review 6214652803
    /// outside-diff, incremental.rs:776).
    pub(super) async fn perform_incremental_sync_with_provider<P: StorageProvider + ?Sized>(
        &self,
        provider: &mut P,
        plan: Box<IncrementalPlan>,
        work_limit: Option<usize>,
    ) -> Result<IncrementalRun, String> {
        let config = self.config.read().await.clone();
        let captured_root = plan.root_identity;
        let prior_index = plan.index.clone();
        let (mut run, mut index, report) =
            self.stage_incremental(provider, plan, work_limit).await?;
        let root_unchanged = captured_root.is_some()
            && super::LocalRootIdentity::read(&config.local_folder) == captured_root;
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
        let kb_restored = self
            .keepboth_restored
            .lock()
            .map(|rows| rows.clone())
            .unwrap_or_default();
        let landed = self
            .landed
            .lock()
            .map(|rows| rows.clone())
            .unwrap_or_default();
        let mut publish_paths: Vec<String> = Vec::new();
        let mut landed_publish_keys: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        for rel in &kb_rels {
            let owned = kb_owned_map
                .get(rel)
                .cloned()
                .unwrap_or_else(|| vec![rel.clone()]);
            let landed_on_captured = landed.get(rel).is_some_and(|done| {
                done.modified != super::UNSETTLED_BASELINE
                    && captured_root.is_some()
                    && done.root_identity == captured_root
            });
            if !root_unchanged || !landed_on_captured {
                for key in &owned {
                    Self::drop_exact_key(&mut index, key);
                }
            } else {
                for key in owned.into_iter().filter(|k| index.files.contains_key(k)) {
                    landed_publish_keys.insert(key.clone());
                    publish_paths.push(key);
                }
            }
        }
        if root_unchanged {
            publish_paths.extend(kb_restored.iter().cloned());
        } else {
            for key in &kb_restored {
                Self::drop_exact_key(&mut index, key);
            }
        }
        let publish_paths = Self::dedup_exact_paths(publish_paths);
        let published_set: std::collections::HashSet<&str> =
            publish_paths.iter().map(String::as_str).collect();
        // Drop any baseline that KeepBoth already retired on disk before a
        // failed/unrestored download so the incremental index save never
        // resurrects it.
        if let Ok(dropped) = self.dropped_baselines.lock() {
            for key in dropped.iter() {
                if !published_set.contains(key.as_str()) {
                    Self::drop_exact_key(&mut index, key);
                }
            }
        }
        let mut conditional_retire_tokens: Vec<String> = Vec::new();
        let mut save_error: Option<String> = None;
        let tokens = if publish_paths.is_empty() {
            Vec::new()
        } else {
            let expected_active = self.expected_active_tokens_for(Some(&prior_index));
            for key in &publish_paths {
                if let Some(tok) = expected_active.get(key) {
                    if !conditional_retire_tokens.contains(tok) {
                        conditional_retire_tokens.push(tok.clone());
                    }
                }
            }
            match self.begin_keepboth_intents_checked(
                &index.local_path,
                &index.remote_path,
                &publish_paths,
                &expected_active,
            ) {
                Ok(toks) => toks,
                Err(e) => {
                    for key in &publish_paths {
                        Self::drop_exact_key(&mut index, key);
                    }
                    conditional_retire_tokens.clear();
                    save_error = Some(format!(
                        "KeepBoth intent creation failed for {} path(s): {}",
                        publish_paths.len(),
                        e
                    ));
                    Vec::new()
                }
            }
        };
        #[cfg(test)]
        if let Some(hook) = &self.before_index_save {
            hook();
        }
        // A pass too large to finish gives back the plan's index, with its date.
        index.last_sync = Utc::now();
        let publishes_landings = !tokens.is_empty() || !conditional_retire_tokens.is_empty();
        let commit_root_check = || -> Result<(), String> {
            if captured_root.is_some()
                && super::LocalRootIdentity::read(&config.local_folder) == captured_root
            {
                Ok(())
            } else {
                Err("Local root changed before index commit".to_string())
            }
        };
        let save_res = crate::sync::save_sync_index_read_at(
            &index,
            &tokens,
            &conditional_retire_tokens,
            prior_index.stored_date,
            publishes_landings.then_some(&commit_root_check as &dyn Fn() -> Result<(), String>),
        );
        if let Err(e) = save_res {
            // Another run published since the plan read the index: its index
            // and the fences stay, and the next cycle compares.
            let changed = e == crate::sync::INDEX_CHANGED;
            if changed {
                self.add_unsent_to_newer_index(&index);
            }
            let root_changed = e.contains("Local root changed before index commit");
            let superseded = e.contains("Sync intent was superseded");
            if !tokens.is_empty() && !root_changed && !superseded && !changed {
                // Only retire newly minted tokens for landed KeepBoth downloads;
                // never retire fences for `kb_restored` paths whose conflict is
                // still unresolved (mirroring `cloud_service::save_unsettled_into`).
                let unsafe_tokens: std::collections::HashSet<&str> = publish_paths
                    .iter()
                    .zip(tokens.iter())
                    .filter(|(path, _)| {
                        kb_restored.contains(path.as_str())
                            || !landed_publish_keys.contains(path.as_str())
                    })
                    .map(|(_, tok)| tok.as_str())
                    .collect();
                let safe_to_retire: Vec<String> = tokens
                    .iter()
                    .filter(|tok| !unsafe_tokens.contains(tok.as_str()))
                    .cloned()
                    .collect();
                if !safe_to_retire.is_empty() {
                    let _ = crate::sync::retire_sync_intent_tokens(
                        &index.local_path,
                        &index.remote_path,
                        &safe_to_retire,
                    );
                }
            }
            tracing::warn!("Failed to save AeroCloud sync index: {}", e);
            save_error = Some(format!("Failed to save AeroCloud sync index: {}", e));
        }
        self.finish_incremental(&config, &mut run, report, save_error)
            .await;
        Ok(run)
    }

    // In-memory tests deliberately do not write an index.
    #[cfg(test)]
    pub(super) async fn execute_incremental<P: StorageProvider + ?Sized>(
        &self,
        provider: &mut P,
        plan: Box<IncrementalPlan>,
        work_limit: Option<usize>,
    ) -> Result<(IncrementalRun, SyncIndex), String> {
        let config = self.config.read().await.clone();
        let (mut run, index, report) = self.stage_incremental(provider, plan, work_limit).await?;
        self.finish_incremental(&config, &mut run, report, None)
            .await;
        Ok((run, index))
    }

    /// Run `plan` against `provider`: the renames first, then one `stat` per
    /// path, the classifier, the delete gate and the executor. Returns the
    /// baseline to save: the plan's, with each operation that succeeded
    /// applied and nothing else. A path that failed keeps its old entry, so
    /// the next pass or scan reads it as it read it now.
    async fn stage_incremental<P: StorageProvider + ?Sized>(
        &self,
        provider: &mut P,
        plan: Box<IncrementalPlan>,
        work_limit: Option<usize>,
    ) -> Result<(IncrementalRun, SyncIndex, Option<IncrementalReport>), String> {
        let config = self.config.read().await.clone();
        if !config.enabled {
            return Err("AeroCloud is not enabled".to_string());
        }
        if config_identity(&config)? != plan.config_identity {
            return Err("AeroCloud configuration changed after watcher preparation; discard plan and run a full scan".into());
        }
        // The baseline belongs to the profile and the endpoint the plan was
        // read for: a connection to another profile (a homonym chosen since),
        // or to the same profile edited to another host, user or starting
        // folder, would read that account's files against it. Unknown on one
        // side only is a difference too.
        // The same holds for the account: two accounts with a profile of the
        // same id and no endpoint (an app login) would pass the checks above.
        if plan.profile_id != config.resolved_profile_id
            || plan.endpoint != self.connection_endpoint
            || plan.account != self.connection_account
        {
            return Err("AeroCloud connected to another profile or endpoint than the watcher plan was prepared for; discard plan and run a full scan".into());
        }
        // The baseline was read before any connection, so before the
        // Jianguoyun `dav` answer was known: a history made in another `dav`
        // folder than the one this connection opened would be read against
        // this folder's files and saved again as its history. The full scan
        // reads it as recovery only (`bind_index_to_dav_folder`).
        if !crate::sync::history_serves_dav_folder(
            plan.index.dav_folder.as_deref(),
            self.dav_folder.as_ref(),
        ) {
            return Err("AeroCloud opened another dav folder than the baseline of the watcher plan was made in; discard plan and run a full scan".into());
        }
        // A watcher plan can outlive the mounted/renamed local root. Refuse
        // before any remote rename or write, rather than interpreting its
        // disappearance as a batch of user deletes.
        if !config.local_folder.is_dir() {
            return Err("AeroCloud local folder is unavailable; incremental sync refused".into());
        }
        if plan.root_identity != super::LocalRootIdentity::read(&config.local_folder) {
            return Err(
                "AeroCloud local root changed after watcher preparation; discard plan".into(),
            );
        }
        // The pass ends by saving the baseline it was planned on. When another
        // run (AeroSync, the CLI) published the index of these folders since,
        // that save would put the older one back over it, and what the pass
        // decides would come from it. One that cannot be read is not known to
        // be the same.
        if !crate::sync::sync_index_is_as_read(&plan.index).unwrap_or(false) {
            return Err("The AeroCloud index changed after watcher preparation; discard plan and run a full scan".into());
        }
        let start = std::time::Instant::now();
        let IncrementalPlan {
            renames,
            mut work,
            work_proofs,
            mut index,
            root_identity,
            ..
        } = *plan;
        let local_str = config.local_folder.to_string_lossy().to_string();
        let remote_root = config.remote_folder.trim_end_matches('/').to_string();
        let mut result = SyncOperationResult {
            uploaded: 0,
            downloaded: 0,
            deleted: 0,
            skipped: 0,
            skipped_details: Vec::new(),
            conflicts: 0,
            errors: Vec::new(),
            duration_secs: 0,
            file_details: Vec::new(),
        };
        self.forget_landed();
        self.reset_cycle_verification_state();
        self.set_status(CloudSyncStatus::Syncing {
            current_file: "Checking changed files...".to_string(),
            progress: 0.0,
            files_done: 0,
            files_total: (work.len() + renames.len()) as u32,
        })
        .await;

        for rename in renames {
            match self.rename_on_remote(provider, &remote_root, &rename).await {
                Ok(()) => {
                    tracing::info!(
                        "AeroCloud: renamed '{}' to '{}' on the remote",
                        rename.from,
                        rename.to
                    );
                    // A remote rename moves the remote entry without verifying
                    // its content or descendants against disk: never certify
                    // baseline-derived paths as IN_SYNC, and flag reconciliation.
                    self.note_pending_reconciliation();
                    self.note_retry_full_scan();
                }
                Err(reason) => {
                    tracing::info!(
                        "AeroCloud: '{}' -> '{}' not renamed on the remote ({}); syncing the paths one by one",
                        rename.from,
                        rename.to,
                        reason
                    );
                    rename.restore(&mut index);
                    work.extend(rename.fallback);
                }
            }
        }
        if work_limit.is_some_and(|limit| work.len() > limit) {
            result.duration_secs = start.elapsed().as_secs();
            return Ok((IncrementalRun::TooLarge(result), index, None));
        }

        let mut failed = Vec::new();
        // The remote copy of each path, read one by one.
        let mut locals = HashMap::new();
        let mut remotes = HashMap::new();
        let mut gone_on_both = Vec::new();
        // Read on both sides by this pass, and the same there or gone from both:
        // what was open about them is settled.
        let mut settled = Vec::new();
        // Watcher key -> remote spelling, when the baseline names a different
        // parent than the key the watcher reported. A comparison that still
        // carries the local spelling is pointed here before the upload.
        let mut projected: HashMap<String, String> = HashMap::new();
        // One pass over the baseline. Each watcher path below only looks up.
        let remote_keys = crate::sync::RemoteKeyIndex::build(&index);
        let mut alias_listings = HashMap::new();
        let mut listed = DoubledNames::new();
        let mut folders = HashMap::new();
        // What the pass leaves alone on both sides, and whether it is a folder.
        let mut left_alone: BTreeMap<String, Option<bool>> = BTreeMap::new();
        let modify_window = ModifyWindow::against_provider(None, &*provider);
        // A one-way Update compares the times of `stat`, in the full scan too.
        let compares_listed_times =
            !config.update_only || config.sync_direction == CompareDirection::Bidirectional;
        for (key, local) in &work {
            // The watcher key is the local spelling. A file the baseline
            // already names is read at that object's spelling. A new child
            // borrows its parent's. An ambiguous parent is not guessed.
            let Some(remote_key) = remote_keys.project_checked(key, |requested, alias| {
                legacy_alias_is_unoccupied(
                    &config.local_folder,
                    requested,
                    alias,
                    &mut alias_listings,
                )
            }) else {
                self.note_pending_reconciliation();
                self.note_retry_full_scan();
                result.skipped += 1;
                result.skipped_details.push(SkippedEntry {
                    path: key.clone(),
                    reason: "this path has an ambiguous or occupied remote spelling; it waits for the next full scan".to_string(),
                    is_dir: local.as_ref().is_some_and(|info| info.is_dir),
                    needs_review: false,
                    left_out: false,
                    deferred: true,
                });
                continue;
            };
            if remote_key != *key {
                projected.insert(key.clone(), remote_key.clone());
            }
            let remote_path = format!("{remote_root}/{remote_key}");
            let state = match doubled_part(provider, &remote_root, &remote_key, &mut listed).await {
                Ok(Some((path, is_dir))) => {
                    left_alone.insert(path, is_dir);
                    continue;
                }
                Ok(None) => {
                    match link_above(provider, &remote_root, &remote_key, &mut folders).await {
                        Ok(Some(link)) => {
                            left_alone.insert(link, Some(true));
                            continue;
                        }
                        Ok(None) => remote_state(provider, &remote_path).await,
                        Err(e) => Err(e),
                    }
                }
                Err(e) => Err(e),
            };
            let remote_copy = match state {
                Ok(Some(entry)) if entry.is_dir && !entry.is_walkable_dir() => {
                    left_alone.insert(remote_key.to_string(), Some(true));
                    continue;
                }
                Ok(Some(entry)) => {
                    let mut info = remote_info(&remote_key, &remote_path, &entry);
                    if compares_listed_times {
                        let baseline = index.files.get(key);
                        let baseline = baseline.or_else(|| index.files.get(&remote_key));
                        date_as_listed(&mut info, &entry, baseline, modify_window);
                    }
                    Some(info)
                }
                Ok(None) => None,
                Err(e) => {
                    self.notify_reauth_if_token_revoked(&config.protocol_type, &e);
                    result
                        .errors
                        .push(format!("{key}: cannot read the remote copy: {e}"));
                    failed.push(FailedPath {
                        key: key.clone(),
                        error: e,
                    });
                    continue;
                }
            };
            if let Some(info) = local {
                if Self::should_collect_verified_proofs() {
                    // Use ONLY the identity/USN proof captured at planning time,
                    // verifying disk has NOT diverged (even via a same-size,
                    // same-mtime replacement) during the remote stat await.
                    // Any divergent path is EXCLUDED immediately from comparison
                    // so it can never trigger a Download/Upload/Delete over the
                    // concurrent local modification.
                    match (
                        work_proofs.get(key).copied(),
                        Self::capture_scan_proof(Path::new(&info.path)),
                    ) {
                        (Some(planned), Some(current))
                            if planned.is_unchanged_in(&current)
                                && Self::proof_matches_file_info(&planned, info) =>
                        {
                            self.record_local_proof(key, planned);
                        }
                        _ => {
                            projected.remove(key);
                            self.note_pending_reconciliation();
                            self.note_retry_full_scan();
                            result.skipped += 1;
                            result.skipped_details.push(SkippedEntry {
                                path: key.clone(),
                                reason: "Local path changed after incremental planning; deferred to full scan".to_string(),
                                is_dir: info.is_dir,
                                needs_review: false,
                                left_out: false,
                                deferred: true,
                            });
                            continue;
                        }
                    }
                }
                if let Some(remote) = remote_copy {
                    remotes.insert(remote_key.to_string(), remote);
                }
                locals.insert(key.clone(), info.clone());
            } else {
                // Destination was absent at planning time: verify it is still
                // absent before allowing comparison or baseline retirement.
                if Self::should_collect_verified_proofs() {
                    let local_path = config.local_folder.join(key);
                    let still_absent = matches!(
                        std::fs::symlink_metadata(&local_path),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound
                    );
                    if !still_absent {
                        projected.remove(key);
                        self.note_pending_reconciliation();
                        self.note_retry_full_scan();
                        result.skipped += 1;
                        result.skipped_details.push(SkippedEntry {
                            path: key.clone(),
                            reason: "Local path appeared after incremental planning; deferred to full scan".to_string(),
                            is_dir: false,
                            needs_review: false,
                            left_out: false,
                            deferred: true,
                        });
                        continue;
                    }
                }
                match remote_copy {
                    Some(remote) => {
                        remotes.insert(remote_key.to_string(), remote);
                    }
                    None => {
                        // The checked projection has no other local owner.
                        // Retire only that one exact/legacy baseline, not twins.
                        let baseline = if index.files.contains_key(key) {
                            key
                        } else {
                            &remote_key
                        };
                        gone_on_both.push(baseline.to_string());
                        settled.push(key.clone());
                    }
                }
            }
        }
        let bound = Self::bound_local_scan_paths(&local_str, &mut locals, &mut remotes);
        let mut left_out = SkippedEntry::left_out_of(&bound, &Default::default());
        left_out.extend(
            left_alone
                .into_iter()
                .map(|(path, is_dir)| SkippedEntry::left_out(path, is_dir)),
        );
        self.note_left_out(&config.local_folder, &left_out);
        crate::sync_badge::add_left_out(
            config.pair_id.as_deref(),
            &config.local_folder,
            left_out.iter().map(|entry| entry.path.as_str()),
        );
        result.skipped += left_out.len() as u32;
        result.skipped_details.extend(left_out);

        // The options the full plan compares with (`build_sync_plan_with_provider`).
        let (exec_aeroignore, exec_aeroignore_raw) =
            AeroIgnore::load_with_raw(&config.local_folder);
        self.record_aeroignore_raw(exec_aeroignore_raw);
        let packaged = self.use_packaged_download_guard();
        let options = CompareOptions {
            compare_timestamp: true,
            compare_size: provider.reports_exact_size(),
            compare_checksum: remotes.values().any(|f| f.checksum.is_some()),
            exclude_patterns: crate::cloud_filter_packaged_policy::effective_exclude_patterns(
                &config.exclude_patterns,
                packaged,
            ),
            direction: config.sync_direction,
            aeroignore: exec_aeroignore.map(std::sync::Arc::new),
            modify_window,
            reserve_packaged_root_desktop_ini: packaged,
            collect_identical_files: Self::should_collect_verified_proofs(),
            ..Default::default()
        };
        if !options.modify_window.compares_times() {
            super::log_size_only_window("AeroCloud", &config, options.modify_window);
        }
        self.remember_unsettled(Some(&index));
        let mut same = Vec::new();
        for (key, _) in locals.iter().filter(|(_, info)| !info.is_dir) {
            let remote = projected.get(key).unwrap_or(key);
            if remotes.get(remote).is_some_and(|info| !info.is_dir) {
                same.push(ComparedPath {
                    local_path: key.clone(),
                    remote_path: remote.clone(),
                    is_dir: false,
                    saved_versions: false,
                });
            }
        }
        let report = classify_with_summary(locals, remotes, &options, Some(&index));
        self.record_verified_identical_files(&report.identical_local_files);
        // The compare gives no row to a file that is the same on both sides,
        // nor to one it leaves out, which it did not compare.
        let mut rows: HashSet<&String> = HashSet::new();
        for row in &report.differences {
            rows.insert(&row.relative_path);
            rows.extend(&row.remote_relative_path);
        }
        same.retain(|p| !rows.contains(&p.local_path) && !rows.contains(&p.remote_path));
        let left_out = options.paths_left_out(&same);
        let left_out = left_out.unwrap_or_else(|_| vec![true; same.len()]);
        let compared = same.into_iter().zip(left_out).filter(|(_, out)| !out);
        settled.extend(compared.map(|(path, _)| path.local_path));
        let mut comparisons = report.differences;
        // A new child is absent from the remote inventory, so pairing keeps
        // the local spelling. The parent projection above is where the bytes
        // belong. A row that already names another remote path is left as the
        // classifier paired it.
        for comparison in &mut comparisons {
            if comparison.name_match_blocked {
                continue;
            }
            let Some(remote) = projected.get(&comparison.relative_path) else {
                continue;
            };
            let current = comparison
                .remote_relative_path
                .as_deref()
                .unwrap_or(comparison.relative_path.as_str());
            if current == comparison.relative_path {
                comparison.remote_relative_path = Some(remote.clone());
            }
        }
        self.remember_cloud_receipts(Some(&index));
        self.apply_cloud_authority(&config, &mut comparisons);
        if !provider.listing_is_authoritative()
            && !(config.update_only && config.sync_direction != CompareDirection::Bidirectional)
        {
            for c in &mut comparisons {
                if c.status == SyncStatus::LocalOnly {
                    c.previously_synced = false;
                }
            }
        }

        let mut update_policy = UpdatePolicy {
            window: options.modify_window,
            root_identity,
            // This bounded pass stats only changed paths, not the entire
            // destination. Missing remote copies are deferred to a full scan
            // below. Unknown remove events are inspected only to report a
            // never-synced destination file; deletion still needs a baseline.
            // A failed stat stays out of the comparisons altogether.
            allow_orphan_deletes: config.sync_direction == CompareDirection::LocalToRemote
                && if config.update_only {
                    match CloudService::local_source_has_syncable_file(&config) {
                        Ok(found) => found,
                        Err(error) => {
                            result.errors.push(format!("Update orphan deletes disabled: cannot inspect local source: {error}"));
                            false
                        }
                    }
                } else {
                    !local_root_is_empty(&config.local_folder)
                },
        };

        // A local file whose remote copy is gone reads as deleted on the
        // remote: a remote change, left to the full scan and its gate. One
        // edited here since is not such a row: it is sent.
        let (deferred, mut comparisons): (Vec<FileComparison>, Vec<FileComparison>) =
            comparisons.into_iter().partition(|c| {
                self.resolve_action(&config, c, update_policy) == SyncAction::DeleteLocal
            });
        for c in &deferred {
            self.note_pending_reconciliation();
            result.skipped += 1;
            result.skipped_details.push(SkippedEntry {
                path: c.relative_path.clone(),
                reason: "the remote copy is gone; deletes from the remote side wait for the next full scan".to_string(),
                is_dir: c.is_dir,
                needs_review: false,
                left_out: false,
                deferred: true,
            });
        }

        // The full sync's gate, on what this pass can see: the baseline, the
        // local folder, and the deletes it would propagate.
        let prior_count = index.files.len();
        let with_authority = Self::count_with_authority(&index);
        let pending_deletes = self.count_pending_deletes(&config, &comparisons, update_policy);
        // A bounded watcher pass has no complete destination count. A batch
        // that could trip the destination-relative gate needs the full scan;
        // when that scan is rate-limited, keep its deletes until it is allowed.
        if config.update_only
            && config.sync_direction != CompareDirection::Bidirectional
            && Self::update_delete_safety_trips(pending_deletes, pending_deletes)
        {
            if work_limit.is_some() {
                return Ok((IncrementalRun::TooLarge(result), index, None));
            }
            update_policy.allow_orphan_deletes = false;
            result.errors.push("Update deletes deferred: a full destination scan is required to evaluate the mass-delete limit".into());
        }
        let local_empty = local_root_is_empty(&config.local_folder);
        if Self::delete_safety_trips(
            prior_count,
            with_authority,
            local_empty,
            false,
            pending_deletes,
            false,
        ) {
            update_policy.allow_orphan_deletes = false;
            tracing::warn!(
                "AeroCloud safety gate (incremental): {} pending deletes vs {} baselined, {} of them able to delete (local folder empty: {}). Disabling delete propagation this pass to prevent accidental wipe.",
                pending_deletes,
                prior_count,
                with_authority,
                local_empty
            );
            for c in &mut comparisons {
                if !(config.update_only && config.sync_direction != CompareDirection::Bidirectional)
                    && (c.status == SyncStatus::LocalOnly || c.status == SyncStatus::RemoteOnly)
                {
                    c.previously_synced = false;
                }
            }
        }

        let total = comparisons.len();
        for comparison in &comparisons {
            self.capture_observed_recovery_backups(&config, comparison);
        }
        self.clear_conflicts().await;
        let mut done = Vec::with_capacity(total);
        let mut ahead = super::bulk::BulkAhead::new(update_policy);
        for (i, comparison) in comparisons.iter().enumerate() {
            self.set_status(CloudSyncStatus::Syncing {
                current_file: comparison.relative_path.clone(),
                progress: (i as f64 / total.max(1) as f64) * 100.0,
                files_done: i as u32,
                files_total: total as u32,
            })
            .await;
            match self
                .next_outcome(provider, &config, &comparisons, i, &mut ahead)
                .await
            {
                Ok(SyncAction::AskUser) => {
                    result.conflicts += 1;
                    self.push_conflict(comparison).await;
                    done.push(comparison.clone());
                }
                Ok(action) => {
                    if matches!(action, SyncAction::DeleteLocal | SyncAction::DeleteRemote) {
                        settled.push(comparison.relative_path.clone());
                    }
                    self.record_sync_action(&mut result, &config, comparison, &action);
                    self.finalize_completed_action(&config, comparison, &action);
                    if action == SyncAction::Skip {
                        if comparison.status == SyncStatus::Identical
                            && !comparison.name_match_blocked
                        {
                            let local_rel = comparison
                                .local_relative_path
                                .as_deref()
                                .unwrap_or(&comparison.relative_path);
                            if Self::should_collect_verified_proofs() {
                                if let Some(proof) = self.lookup_local_proof(local_rel) {
                                    if comparison.is_dir
                                        || comparison.local_info.as_ref().is_some_and(|info| {
                                            Self::proof_matches_file_info(&proof, info)
                                        })
                                    {
                                        self.record_verified_entry(
                                            crate::cloud_filter_packaged_policy::VerifiedLocalEntry {
                                                relative_path: local_rel.to_string(),
                                                is_dir: comparison.is_dir,
                                                proof,
                                            },
                                        );
                                    }
                                }
                            }
                        } else if comparison.status != SyncStatus::Identical {
                            self.note_pending_reconciliation();
                        }
                    }
                    done.push(comparison.clone());
                }
                Err(e) => {
                    result
                        .errors
                        .push(format!("{}: {}", comparison.relative_path, e));
                    failed.push(FailedPath {
                        key: comparison.relative_path.clone(),
                        error: e.clone(),
                    });
                    if self.notify_reauth_if_token_revoked(&config.protocol_type, &e) {
                        result
                            .errors
                            .push("Sync aborted: re-authorization required".to_string());
                        break;
                    }
                }
            }
        }

        // Identical, so never executed, but the baseline has to learn them.
        done.extend(report.mirrored);
        let mut files = self.post_sync_baseline(&done, &config, Some(&index), update_policy);
        for key in gone_on_both {
            files.remove(&key);
        }
        let remote_spellings =
            crate::sync::spellings_after_baseline(&done, Some(&index.remote_spellings), &files);
        let cloud_receipts = self.receipts_after(
            &done,
            &config,
            Some(&index),
            &files,
            update_policy.root_identity,
        );
        let saved = SyncIndex {
            profile_id: config.server_profile_id.clone(),
            version: SYNC_INDEX_VERSION,
            last_sync: Utc::now(),
            local_path: local_str,
            remote_path: config.remote_folder.clone(),
            files,
            remote_spellings,
            cloud_receipts,
            cloud_remote_metadata: self
                .retain_remote_observations(index.cloud_remote_metadata.clone(), &comparisons),
            unverified_keys: Default::default(),
            pending_recovery_keys: Default::default(),
            pending_recovery_tokens: Default::default(),
            target_identity: None,
            dav_folder: self.dav_folder.as_ref().map(|target| target.opened.clone()),
            setup_id: index.setup_id.clone(),
            withheld_keys: self.still_withheld(&done, &config, Some(&index), update_policy),
            history_only_keys: Default::default(),
            read_seq: index.read_seq,
            stored_date: None,
        };

        result.duration_secs = start.elapsed().as_secs();
        for path in self.take_unsettled() {
            result.errors.push(Self::unsettled_message(&config, &path));
        }
        let paths = comparisons
            .into_iter()
            .map(|c| c.relative_path)
            .chain(failed.iter().map(|f| f.key.clone()))
            .collect();
        Ok((
            IncrementalRun::Done(result, failed),
            saved,
            Some(IncrementalReport { paths, settled }),
        ))
    }

    async fn finish_incremental(
        &self,
        config: &CloudConfig,
        run: &mut IncrementalRun,
        report: Option<IncrementalReport>,
        save_error: Option<String>,
    ) {
        let result = match run {
            IncrementalRun::Done(result, _) | IncrementalRun::TooLarge(result) => result,
        };
        // Persistence errors describe the cycle, never a file. Keep them out
        // of the path index but include them in both status and completion.
        if let Some(report) = &report {
            let paths = report.paths.iter().map(String::as_str).collect();
            let conflicts = self.conflicts.read().await.paths.clone();
            crate::cloud_open_items::record(
                config,
                result,
                &paths,
                &report.settled,
                conflicts,
                false,
                false,
            );
        }
        result.errors.extend(save_error);
        let Some(report) = report else { return };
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
            // The status says when files last synced. The config's
            // `last_sync` is not moved: it dates the last full scan, and
            // the countdown to the next one is read from it.
            self.set_end_status(CloudSyncStatus::Idle {
                last_sync: Some(Utc::now()),
                next_sync: None,
            })
            .await;
        }
        self.emit_completion_events(config, result, false, false, report.settled)
            .await;
    }

    /// Replay one local rename on the remote. Refuses, leaving the remote as
    /// it was, when the new name is taken there or the old copy is gone or
    /// of another kind: then the paths are synced one by one.
    async fn rename_on_remote<P: StorageProvider + ?Sized>(
        &self,
        provider: &mut P,
        remote_root: &str,
        rename: &PlannedRename,
    ) -> Result<(), String> {
        let from = format!("{remote_root}/{}", rename.from);
        let to = format!("{remote_root}/{}", rename.to);
        let mut listed = DoubledNames::new();
        let mut folders = HashMap::new();
        for key in [&rename.from, &rename.to] {
            if let Some(link) = link_above(provider, remote_root, key, &mut folders).await? {
                return Err(format!("'{link}' is a link on the server"));
            }
            if let Some((path, _)) = doubled_part(provider, remote_root, key, &mut listed).await? {
                return Err(format!("the server holds '{path}' more than once"));
            }
        }
        if remote_state(provider, &to).await?.is_some() {
            return Err("the new name is taken on the remote".to_string());
        }
        // A bridge can acknowledge the previous upload before a fresh
        // connection can stat it. Do not turn that window into a fallback
        // delete/upload. Folders are virtual prefixes, not readable objects.
        if !rename.is_dir {
            provider
                .prepare_file_move(&from)
                .await
                .map_err(|e| e.to_string())?;
        }
        match remote_state(provider, &from).await? {
            Some(entry) if entry.is_dir && !entry.is_walkable_dir() => {
                return Err("the remote copy is a link".to_string())
            }
            Some(entry) if entry.is_dir == rename.is_dir => {}
            Some(_) => return Err("the remote copy is of another kind".to_string()),
            None => return Err("the remote copy is gone".to_string()),
        }
        if let Some((parent, _)) = rename.to.rsplit_once('/') {
            let parent_path = format!("{remote_root}/{parent}");
            if provider.cd(&parent_path).await.is_err() {
                crate::sync::ensure_remote_dir(provider, &parent_path).await;
            }
        }
        provider.rename(&from, &to).await.map_err(|e| e.to_string())
    }
}

/// An incremental pass for one pair, for the background worker: connect,
/// run `plan`, disconnect. When the remote refuses renames and their paths
/// come to more than the pass takes, and `full_scan_allowed`, the full scan
/// runs on the same connection.
pub async fn run_pair_incremental_cycle(
    config: CloudConfig,
    store: Option<&credential_store::CredentialStore>,
    app: Option<AppHandle>,
    plan: Box<IncrementalPlan>,
    full_scan_allowed: bool,
    stop: Option<super::StopSignal>,
) -> Result<PairCycleReport, PairCycleError> {
    let mut config = config;
    let opened = match super::open_aerocloud_connection(&mut config, store, true).await {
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
    svc.connection_endpoint = opened.endpoint;
    svc.connection_account = opened.account;
    // The Jianguoyun `dav` folder this connection opened: the baseline check
    // in `execute_incremental`, the history the pass saves and the full scan
    // a too-large pass falls back to all read it.
    svc.dav_folder = opened.dav_folder;
    if let Some(handle) = app {
        svc.set_app_handle(handle);
    }
    svc.init(config.clone()).await;
    svc.record_aeroignore_raw(plan.plan_aeroignore_raw.clone());
    let work_limit = full_scan_allowed.then_some(REMOTE_WORK_LIMIT);
    let outcome = svc
        .perform_incremental_sync_with_provider(&mut *provider, plan, work_limit)
        .await;
    let report = match outcome {
        Ok(IncrementalRun::Done(result, failed_paths)) => Ok(PairCycleReport {
            result,
            ran_full_scan: false,
            traits: Some(traits),
            failed_paths,
            placed_key: placed_key.clone(),
            aeroignore_snapshots: svc.take_cycle_aeroignore_raws(),
            verified_entries: svc.take_cycle_verified_entries(),
            has_pending_reconciliation: svc.take_pending_reconciliation(),
            needs_retry_full_scan: svc.take_needs_retry_full_scan(),
            preserved_backups: svc.take_merged_preserved_backups(&config),
            wrote_local_files: svc.take_wrote_local_files(),
        }),
        Ok(IncrementalRun::TooLarge(partial)) => svc
            .perform_full_sync_with_provider(&mut *provider)
            .await
            .map(|mut full| {
                full.errors.splice(0..0, partial.errors);
                full.duration_secs += partial.duration_secs;
                svc.build_full_cycle_report(&config, full, traits, placed_key.clone())
            }),
        Err(e) => Err(e),
    };
    let _ = provider.disconnect().await;
    report.map_err(|message| PairCycleError {
        needs_full_scan: plan_discarded_for_rescan(&message),
        message,
        traits: Some(traits),
        placed_key,
    })
}

/// True when an incremental pass refused a plan the pair outgrew (the config
/// identity or the local root changed after the watcher prepared it): both
/// refusals tell the caller to discard the plan and run a full scan, so the
/// worker schedules one instead of settling the changes away.
fn plan_discarded_for_rescan(message: &str) -> bool {
    message.contains("discard plan")
}

#[cfg(test)]
#[path = "incremental_tests.rs"]
mod tests;
