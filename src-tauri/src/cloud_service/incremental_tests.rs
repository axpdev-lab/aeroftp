// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Tests of the incremental pass: a remote in memory that records every
//! call, and the local side in a temporary folder. The baseline is passed in
//! and read back, never saved, so most tests do not touch the data folder. One
//! that reaches it (a full plan reads the saved index, KeepBoth records its
//! transfer, the status a pass ends with follows the saved config) runs in
//! `with_isolated_index`: other tests move that folder.

use super::*;
use crate::cloud_config::ConflictStrategy;
use crate::cloud_service::baseline_tests::with_isolated_index;
use crate::cloud_service::StoreProofs;
use crate::compress_overlay_provider::CompressOverlayProvider;
use crate::crypt_overlay_provider::{CryptOverlayProvider, OverlayKeys};
use crate::providers::ProviderType;
use crate::rclone_crypt::{FilenameEncryption, RcloneCryptKeys};
use crate::sync::CompareDirection;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The time every "previously synced" file has on both sides.
const SYNCED_AT: i64 = 1_700_000_000;

#[derive(Default)]
struct RemoteState {
    /// A listing names the folders too.
    lists_dirs: bool,
    /// The folders a listing names; the other `dirs` can only be entered.
    listed_dirs: BTreeSet<String>,
    /// Path -> (bytes, mtime in Unix seconds).
    files: BTreeMap<String, (Vec<u8>, i64)>,
    cwd: String,
    /// Path -> the source time an S3 object was sent with: `stat` gives it as
    /// the file's time and keeps the listed one, in `files`, in the metadata.
    source_times: BTreeMap<String, i64>,
    dirs: BTreeSet<String>,
    /// The server's clock: each upload is stamped with the next tick.
    clock: i64,
    refuse_rename: bool,
    refuse_upload: bool,
    refuse_delete: bool,
    refuse_download: bool,
    /// Written, once, by a download that is about to be refused: an edit that
    /// lands while it runs.
    edit_during_download: Option<PathBuf>,
    /// Optional hook run inside `MemRemote::download` before refusal/write so
    /// tests can simulate rollback failures or root swaps mid-KeepBoth.
    on_download: Option<Box<dyn FnOnce() + Send>>,
    unpublished: BTreeSet<String>,
    readiness_calls: Vec<String>,
    readiness_fails: bool,
    /// Paths whose `stat` and `exists` fail with a connection error.
    unreadable: BTreeSet<String>,
    floor: Option<Duration>,
    stats: Vec<String>,
    on_stat: Option<Box<dyn FnOnce() + Send>>,
    lists: usize,
    /// What the server claims to be; SFTP when unset.
    kind: Option<ProviderType>,
    /// Paths the server holds two objects at: `list` gives both, each with its
    /// id, and every other call reaches one.
    twice: BTreeSet<String>,
    /// Folders in `dirs` that are links on the server.
    links: BTreeSet<String>,
    uploads: Vec<String>,
    downloads: Vec<String>,
    deletes: Vec<String>,
    renames: Vec<(String, String)>,
    /// A native bulk, as Proton Drive's in CLI mode, and its calls.
    bulk: bool,
    non_authoritative: bool,
    bulks: Vec<Vec<String>>,
    /// Optional local file mutation applied mid-`upload_bulk` to exercise the
    /// `UNSETTLED` upload branch (`bulk.rs:349-355`).
    mutate_during_bulk: Option<(std::path::PathBuf, Vec<u8>)>,
}

/// A remote in memory, shared so a test still reads it once an overlay owns
/// the provider.
#[derive(Clone)]
struct MemRemote(Arc<Mutex<RemoteState>>);

impl MemRemote {
    fn new() -> Self {
        let state = RemoteState {
            dirs: BTreeSet::from(["/remote".to_string()]),
            clock: SYNCED_AT + 1_000,
            cwd: "/remote".into(),
            ..RemoteState::default()
        };
        Self(Arc::new(Mutex::new(state)))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, RemoteState> {
        self.0.lock().unwrap()
    }

    fn put(&self, path: &str, bytes: &[u8], mtime: i64) {
        self.state()
            .files
            .insert(path.to_string(), (bytes.to_vec(), mtime));
    }

    fn calls_to(&self, path: &str) -> usize {
        self.state().stats.iter().filter(|p| *p == path).count()
    }
}

fn parent_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn not_found(path: &str) -> ProviderError {
    ProviderError::NotFound(path.to_string())
}

#[async_trait::async_trait]
impl StorageProvider for MemRemote {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn provider_type(&self) -> ProviderType {
        self.state().kind.unwrap_or(ProviderType::Sftp)
    }
    fn display_name(&self) -> String {
        "memory".to_string()
    }
    fn listing_is_authoritative(&self) -> bool {
        !self.state().non_authoritative
    }

    fn min_full_scan_interval(&self) -> Option<Duration> {
        self.state().floor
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
        let mut state = self.state();
        state.lists += 1;
        let path = if path == "." {
            state.cwd.as_str()
        } else {
            path.trim_end_matches('/')
        };
        let folders = state
            .dirs
            .iter()
            .filter(|p| state.lists_dirs && !p.is_empty() && parent_of(p) == path)
            .map(|p| RemoteEntry::directory(p.rsplit('/').next().unwrap().to_string(), p.clone()));
        let copies = state
            .twice
            .iter()
            .filter(|p| parent_of(p) == path)
            .flat_map(|p| [(p, "copy-1"), (p, "copy-2")])
            .map(|(p, id)| {
                crate::sync_core::scan::tests::listed_with_id(
                    p,
                    state.dirs.contains(p),
                    1,
                    ("id", id),
                )
            });
        let entries = state
            .files
            .iter()
            .filter(|(p, _)| parent_of(p) == path && !state.twice.contains(*p))
            .map(|(p, (bytes, mtime))| {
                let mut entry = RemoteEntry::file(
                    p.rsplit('/').next().unwrap().to_string(),
                    p.clone(),
                    bytes.len() as u64,
                );
                entry.modified = DateTime::<Utc>::from_timestamp(*mtime, 0)
                    .map(|time| time.format("%Y-%m-%d %H:%M:%S").to_string());
                entry
            })
            .chain(copies)
            .chain(folders)
            .chain(
                state
                    .listed_dirs
                    .iter()
                    .filter(|dir| parent_of(dir) == path)
                    .map(|dir| {
                        let name = dir.rsplit('/').next().unwrap();
                        RemoteEntry::directory(name.to_string(), dir.clone())
                    }),
            )
            .collect();
        Ok(entries)
    }
    async fn pwd(&mut self) -> Result<String, ProviderError> {
        Ok(self.state().cwd.clone())
    }
    async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
        let mut state = self.state();
        let path = path.trim_end_matches('/');
        if state.dirs.contains(path) {
            state.cwd = path.to_string();
            Ok(())
        } else {
            Err(not_found(path))
        }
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
        let mut state = self.state();
        state.downloads.push(remote_path.to_string());
        if let Some(hook) = state.on_download.take() {
            hook();
        }
        if state.refuse_download {
            if let Some(path) = state.edit_during_download.take() {
                std::fs::write(path, b"edited meanwhile").map_err(ProviderError::IoError)?;
            }
            return Err(ProviderError::Other("fixture download refused".into()));
        }
        let (bytes, _) = state
            .files
            .get(remote_path)
            .ok_or_else(|| not_found(remote_path))?;
        std::fs::write(local_path, bytes).map_err(ProviderError::IoError)
    }
    async fn download_to_bytes(&mut self, remote_path: &str) -> Result<Vec<u8>, ProviderError> {
        self.state()
            .files
            .get(remote_path)
            .map(|(bytes, _)| bytes.clone())
            .ok_or_else(|| not_found(remote_path))
    }
    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let bytes = std::fs::read(local_path).map_err(ProviderError::IoError)?;
        let mut state = self.state();
        if state.refuse_upload {
            return Err(ProviderError::Other("fixture upload refused".into()));
        }
        if !state.dirs.contains(parent_of(remote_path)) {
            return Err(not_found(parent_of(remote_path)));
        }
        state.clock += 10;
        let at = state.clock;
        state.uploads.push(remote_path.to_string());
        state.files.insert(remote_path.to_string(), (bytes, at));
        Ok(())
    }
    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        self.state()
            .dirs
            .insert(path.trim_end_matches('/').to_string());
        Ok(())
    }
    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        let mut state = self.state();
        state.deletes.push(path.to_string());
        if state.refuse_delete {
            return Err(ProviderError::Other("delete refused".into()));
        }
        state
            .files
            .remove(path)
            .map(|_| ())
            .ok_or_else(|| not_found(path))
    }
    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        self.state().dirs.remove(path);
        Ok(())
    }
    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        self.rmdir(path).await
    }
    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        let mut state = self.state();
        if state.refuse_rename {
            return Err(ProviderError::NotSupported("rename".to_string()));
        }
        if !state.dirs.contains(parent_of(to)) {
            return Err(not_found(parent_of(to)));
        }
        state.renames.push((from.to_string(), to.to_string()));
        let moved = |path: &str| {
            (path == from || path.starts_with(&format!("{from}/")))
                .then(|| format!("{to}{}", &path[from.len()..]))
        };
        let files: Vec<(String, String)> = state
            .files
            .keys()
            .filter_map(|p| moved(p).map(|new| (p.clone(), new)))
            .collect();
        let dirs: Vec<(String, String)> = state
            .dirs
            .iter()
            .filter_map(|p| moved(p).map(|new| (p.clone(), new)))
            .collect();
        if files.is_empty() && dirs.is_empty() {
            return Err(not_found(from));
        }
        for (old, new) in files {
            let entry = state.files.remove(&old).unwrap();
            state.files.insert(new, entry);
        }
        for (old, new) in dirs {
            state.dirs.remove(&old);
            state.dirs.insert(new);
        }
        Ok(())
    }
    async fn prepare_file_move(&mut self, path: &str) -> Result<(), ProviderError> {
        let mut state = self.state();
        state.readiness_calls.push(path.to_string());
        if state.readiness_fails {
            return Err(ProviderError::TransferFailed(
                "bridge has not published the source".into(),
            ));
        }
        state.unpublished.remove(path);
        Ok(())
    }
    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        let mut state = self.state();
        state.stats.push(path.to_string());
        if let Some(hook) = state.on_stat.take() {
            hook();
        }
        if state.unpublished.contains(path) {
            return Err(not_found(path));
        }
        if state.unreadable.contains(path) {
            return Err(ProviderError::ConnectionFailed("reset by peer".to_string()));
        }
        let name = path.rsplit('/').next().unwrap_or(path).to_string();
        if let Some((bytes, mtime)) = state.files.get(path) {
            let mut entry = RemoteEntry::file(name, path.to_string(), bytes.len() as u64);
            let text = |secs: i64| {
                DateTime::<Utc>::from_timestamp(secs, 0)
                    .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
            };
            entry.modified = text(*mtime);
            if let Some(source) = state.source_times.get(path) {
                entry.metadata.extend(
                    text(*mtime)
                        .map(|listed| (crate::providers::s3::LISTED_TIME_KEY.to_string(), listed)),
                );
                entry.modified = text(*source);
            }
            Ok(entry)
        } else if state.dirs.contains(path) {
            let mut entry = RemoteEntry::directory(name, path.to_string());
            entry.is_symlink = state.links.contains(path);
            Ok(entry)
        } else {
            Err(not_found(path))
        }
    }
    async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
        self.state()
            .files
            .get(path)
            .map(|(bytes, _)| bytes.len() as u64)
            .ok_or_else(|| not_found(path))
    }
    async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
        let state = self.state();
        if state.unreadable.contains(path) {
            return Err(ProviderError::ConnectionFailed("reset by peer".to_string()));
        }
        Ok(state.files.contains_key(path) || state.dirs.contains(path))
    }
    async fn keep_alive(&mut self) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn server_info(&mut self) -> Result<String, ProviderError> {
        Ok("memory".to_string())
    }
    fn supports_bulk_upload(&self) -> bool {
        self.state().bulk
    }
    async fn upload_bulk(
        &mut self,
        items: &[crate::providers::bulk::BulkTransferItem],
        _progress: Option<crate::providers::bulk::BulkProgress>,
    ) -> Result<Vec<crate::providers::bulk::BulkTransferOutcome>, ProviderError> {
        let mut state = self.state();
        state
            .bulks
            .push(items.iter().map(|i| i.remote_path.clone()).collect());
        let res = items
            .iter()
            .map(|item| {
                let bytes = std::fs::read(&item.local_path).unwrap();
                state.clock += 10;
                let at = state.clock;
                state.files.insert(item.remote_path.clone(), (bytes, at));
                crate::providers::bulk::BulkTransferOutcome::Completed
            })
            .collect();
        if let Some((mutate_path, new_bytes)) = state.mutate_during_bulk.take() {
            std::fs::write(&mutate_path, &new_bytes).unwrap();
        }
        Ok(res)
    }
}

fn pair(root: &Path) -> CloudConfig {
    CloudConfig {
        enabled: true,
        local_folder: root.to_path_buf(),
        remote_folder: "/remote".to_string(),
        sync_direction: CompareDirection::Bidirectional,
        exclude_patterns: Vec::new(),
        ..CloudConfig::default()
    }
}

fn empty_index(config: &CloudConfig) -> SyncIndex {
    SyncIndex::new(
        config.local_folder.to_string_lossy().into_owned(),
        config.remote_folder.clone(),
    )
}

fn set_mtime(path: &Path, secs: i64) {
    filetime::set_file_mtime(path, filetime::FileTime::from_unix_time(secs, 0)).unwrap();
}

/// A file a previous full sync left identical on both sides.
fn synced(index: &mut SyncIndex, remote: &MemRemote, root: &Path, key: &str, bytes: &[u8]) {
    let path = root.join(key);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, bytes).unwrap();
    set_mtime(&path, SYNCED_AT);
    let mut parent = String::from("/remote");
    for dir in key
        .split('/')
        .rev()
        .skip(1)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        parent = format!("{parent}/{dir}");
        remote.state().dirs.insert(parent.clone());
    }
    remote.put(&format!("/remote/{key}"), bytes, SYNCED_AT);
    index.files.insert(
        key.to_string(),
        SyncIndexEntry {
            size: bytes.len() as u64,
            modified: DateTime::<Utc>::from_timestamp(SYNCED_AT, 0),
            is_dir: false,
            uploaded_at: None,
        },
    );
    // This fixture models a real prior Cloud send, not arbitrary comparator bookkeeping.
    index.cloud_receipts.insert(
        key.to_string(),
        crate::sync::CloudTransferReceipt {
            scope: CloudService::receipt_scope(&pair(root)),
            remote_key: key.to_string(),
            destination_side: CompareDirection::LocalToRemote,
            utc_remote_time: true,
            destination: index.files[key].clone(),
        },
    );
}

fn changes(root: &Path, paths: &[&str], renames: &[(&str, &str)]) -> LocalChanges {
    LocalChanges {
        paths: paths.iter().map(|p| root.join(p)).collect(),
        renames: renames
            .iter()
            .map(|(from, to)| (root.join(from), root.join(to)))
            .collect(),
    }
}

const EXACT: IncrementalHints = IncrementalHints { compare_size: true };

fn prep(config: &CloudConfig, index: &SyncIndex, paths: &[&str]) -> IncrementalPrep {
    plan(
        config,
        Some(index.clone()),
        &changes(&config.local_folder, paths, &[]),
        EXACT,
    )
    .unwrap()
}

fn work(prep: IncrementalPrep) -> Box<IncrementalPlan> {
    match prep {
        IncrementalPrep::Work { plan, .. } => plan,
        IncrementalPrep::Settled { .. } => panic!("expected work, every path settled"),
        IncrementalPrep::FullScanOnly(reason) => panic!("expected work, full scan only: {reason}"),
    }
}

fn settled(prep: &IncrementalPrep) -> bool {
    matches!(
        prep,
        IncrementalPrep::Settled {
            full_scan_wanted: None
        }
    )
}

async fn execute<P: StorageProvider + ?Sized>(
    config: &CloudConfig,
    plan: Box<IncrementalPlan>,
    provider: &mut P,
    work_limit: Option<usize>,
) -> (IncrementalRun, SyncIndex) {
    let svc = CloudService::new();
    svc.init(config.clone()).await;
    svc.execute_incremental(provider, plan, work_limit)
        .await
        .expect("the pass runs")
}

fn done(run: IncrementalRun) -> (SyncOperationResult, Vec<FailedPath>) {
    match run {
        IncrementalRun::Done(result, failed) => (result, failed),
        IncrementalRun::TooLarge(_) => panic!("expected the pass to finish"),
    }
}

/// The watcher never acts on the index of an earlier setup: a deletion it saw
/// waits for the full scan, which reads that index as history only. A pass of
/// the setup that wrote the index goes on as before, and so does one where
/// neither records a setup.
#[test]
fn the_index_of_another_setup_is_left_to_a_full_scan() {
    let dir = tempfile::tempdir().unwrap();
    let remote = MemRemote::new();
    let config = |setup: Option<&str>| CloudConfig {
        setup_id: setup.map(str::to_string),
        ..pair(dir.path())
    };
    let mut index = empty_index(&config(None));
    synced(&mut index, &remote, dir.path(), "off.txt", b"synced");
    std::fs::remove_file(dir.path().join("off.txt")).unwrap();
    for (recorded, current, full_only) in [
        (Some("one"), Some("two"), true),
        (None, Some("two"), true),
        (Some("one"), Some("one"), false),
        (Some("one"), None, true),
        (None, None, false),
    ] {
        index.setup_id = recorded.map(str::to_string);
        let prep = prep(&config(current), &index, &["off.txt"]);
        assert_eq!(
            matches!(prep, IncrementalPrep::FullScanOnly(_)),
            full_only,
            "index of {recorded:?}, config of {current:?}"
        );
    }
}

/// A rename moves the remote copy on the word of the baseline. A withheld file,
/// or a folder that holds one, has no such word: its paths go one by one, and
/// nothing is deleted on the remote.
#[tokio::test]
async fn a_withheld_file_is_not_renamed_on_the_remote() {
    for (withheld, moved) in [(None, true), (Some("docs/a.txt"), false)] {
        for (from, to) in [("docs/a.txt", "docs/b.txt"), ("docs", "papers")] {
            let root = tempfile::tempdir().unwrap();
            let config = CloudConfig {
                setup_id: Some("one".into()),
                ..pair(root.path())
            };
            let mut remote = MemRemote::new();
            let mut index = empty_index(&config);
            index.setup_id = Some("one".into());
            synced(&mut index, &remote, root.path(), "docs/a.txt", b"text");
            index.withheld_keys = withheld.map(String::from).into_iter().collect();
            std::fs::rename(root.path().join(from), root.path().join(to)).unwrap();
            let prep = plan(
                &config,
                Some(index),
                &changes(root.path(), &[from, to], &[(from, to)]),
                EXACT,
            )
            .unwrap();
            let IncrementalPrep::Work { plan, .. } = prep else {
                assert!(!moved, "{from}: a full scan takes it");
                continue;
            };
            assert_eq!(
                plan.renames.len(),
                usize::from(moved),
                "{from}, {withheld:?}"
            );
            execute(&config, plan, &mut remote, None).await;
            let state = remote.state();
            assert_eq!(state.renames.len(), usize::from(moved), "{from}");
            assert_eq!(
                state.files.contains_key("/remote/docs/a.txt"),
                !moved,
                "{from}, {withheld:?}"
            );
        }
    }
}

/// In one-way Update a deletion needs the receipt of the transfer. The receipt
/// of a withheld file is of another setup: the copy left is kept.
#[tokio::test]
async fn a_withheld_file_has_no_receipt_for_a_one_way_deletion() {
    for withheld in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let config = CloudConfig {
            update_only: true,
            preserve_remote_deletes: false,
            sync_direction: CompareDirection::LocalToRemote,
            setup_id: Some("one".into()),
            ..pair(root.path())
        };
        let mut remote = MemRemote::new();
        let mut index = empty_index(&config);
        std::fs::write(root.path().join("photo"), b"old").unwrap();
        set_mtime(&root.path().join("photo"), SYNCED_AT);
        index.setup_id = Some("one".into());
        synced(&mut index, &remote, root.path(), "keep", b"keep");
        let sent = work(prep(&config, &index, &["photo"]));
        let (run, mut saved) = execute(&config, sent, &mut remote, None).await;
        assert!(done(run).0.errors.is_empty());
        assert!(saved.cloud_receipts.contains_key("photo"));
        if withheld {
            saved.withheld_keys.insert("photo".into());
        }
        let bound = crate::sync::bind_index_to_setup(Some(saved), Some("one"));
        std::fs::remove_file(root.path().join("photo")).unwrap();
        let row = update_row(&config, &remote, "photo", true);
        let svc = CloudService::new();
        svc.init(config.clone()).await;
        svc.remember_cloud_receipts(bound.as_ref());
        let policy = UpdatePolicy {
            root_identity: super::super::LocalRootIdentity::read(root.path()),
            allow_orphan_deletes: true,
            ..Default::default()
        };
        let expected = if withheld {
            SyncAction::Skip
        } else {
            SyncAction::DeleteRemote
        };
        assert_eq!(svc.resolve_action(&config, &row, policy), expected);
    }
}

/// A file of a withheld entry comes back here in another Unicode spelling, equal
/// to the remote copy. The baseline moves to the new spelling, and so does the
/// mark: after a restart its deletion is still not trusted.
#[cfg(target_os = "linux")]
#[test]
fn a_withheld_mark_follows_the_baseline_to_another_spelling() {
    let _env = crate::test_env::lock();
    let data = tempfile::tempdir().unwrap();
    let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
    std::env::set_var("XDG_CONFIG_HOME", data.path());
    let outcome = std::panic::catch_unwind(|| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (decomposed, composed) = ("cafe\u{301}.txt", "caf\u{e9}.txt");
            let root = tempfile::tempdir().unwrap();
            let config = CloudConfig {
                setup_id: Some("one".into()),
                ..pair(root.path())
            };
            let mut remote = MemRemote::new();
            let mut index = empty_index(&config);
            index.setup_id = Some("one".into());
            synced(&mut index, &remote, root.path(), composed, b"text");
            index.withheld_keys.insert(composed.into());
            std::fs::rename(root.path().join(composed), root.path().join(decomposed)).unwrap();

            let pass = work(prep(&config, &index, &[decomposed]));
            let (run, saved) = execute(&config, pass, &mut remote, None).await;
            assert!(done(run).0.errors.is_empty());
            assert!(remote.state().uploads.is_empty(), "equal: nothing is sent");
            assert!(saved.files.contains_key(decomposed), "the premise");
            assert!(!saved.files.contains_key(composed), "the premise");
            crate::sync::save_sync_index(&saved).unwrap();
            let loaded = crate::sync::load_sync_index(&saved.local_path, "/remote").unwrap();
            let bound = crate::sync::bind_index_to_setup(loaded, Some("one")).unwrap();
            assert_eq!(
                bound.history_only_keys,
                [decomposed.to_string()].into(),
                "still history after a restart"
            );
        });
    });
    match prev_xdg {
        Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
        None => std::env::remove_var("XDG_CONFIG_HOME"),
    }
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

/// Failed watcher writes are excluded from `done`, but must retire cached clocks.
#[tokio::test]
async fn failed_watcher_mutations_retire_only_the_touched_metadata_observation() {
    for upload in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let mut config = pair(root.path());
        config.update_only = true;
        config.sync_direction = if upload {
            CompareDirection::LocalToRemote
        } else {
            CompareDirection::RemoteToLocal
        };
        let mut remote = MemRemote::new();
        let mut index = empty_index(&config);
        for key in ["changed", "untouched"] {
            std::fs::write(root.path().join(key), b"old").unwrap();
            set_mtime(&root.path().join(key), SYNCED_AT);
            remote.put(&format!("/remote/{key}"), b"old", SYNCED_AT);
            index.files.insert(
                key.into(),
                SyncIndexEntry {
                    size: 3,
                    modified: DateTime::<Utc>::from_timestamp(SYNCED_AT, 0),
                    is_dir: false,
                    uploaded_at: None,
                },
            );
            let file = FileInfo {
                name: key.into(),
                path: format!("/remote/{key}"),
                size: 3,
                modified: DateTime::<Utc>::from_timestamp(SYNCED_AT, 0),
                is_dir: false,
                checksum: None,
                checksum_alg: None,
            };
            index.cloud_remote_metadata.insert(
                key.into(),
                crate::sync::CloudRemoteObservation {
                    scope: "fixture-scope".into(),
                    listed: file.clone(),
                    logical: file,
                    local_key: key.into(),
                    local: index.files[key].clone(),
                },
            );
        }
        std::fs::write(root.path().join("changed"), b"new local").unwrap();
        set_mtime(&root.path().join("changed"), SYNCED_AT + 10);
        if upload {
            remote.state().refuse_upload = true;
        } else {
            remote.put("/remote/changed", b"new remote", SYNCED_AT + 100);
            remote.state().refuse_download = true;
        }
        let (run, saved) = execute(
            &config,
            work(prep(&config, &index, &["changed"])),
            &mut remote,
            None,
        )
        .await;
        let (result, failed) = done(run);
        assert!(!result.errors.is_empty());
        assert_eq!(failed.len(), 1);
        assert!(!saved.cloud_remote_metadata.contains_key("changed"));
        assert!(saved.cloud_remote_metadata.contains_key("untouched"));
    }
}

/// A probe failure after stat must finish the pass and report its normal error state.
#[test]
fn a_failed_update_source_probe_disables_deletes_and_completes_the_pass() {
    with_isolated_index(async {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("source");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("new"), b"source").unwrap();
        let mut config = pair(&root);
        config.update_only = true;
        config.sync_direction = CompareDirection::LocalToRemote;
        crate::cloud_config::with_cloud_config_mut(|stored| {
            *stored = config.clone();
            Ok(())
        })
        .unwrap();
        let prepared = work(prep(&config, &empty_index(&config), &["new"]));
        let mut remote = MemRemote::new();
        let source = root.clone();
        let retired = fixture.path().join("retired");
        remote.state().on_stat = Some(Box::new(move || {
            std::fs::rename(&source, retired).unwrap();
            std::fs::write(source, b"not a directory").unwrap();
        }));
        let svc = CloudService::new();
        svc.init(config.clone()).await;
        let (run, _) = svc
            .execute_incremental(&mut remote, prepared, None)
            .await
            .expect("probe error is an operation result, not an aborted pass");
        let (result, _) = done(run);
        assert!(result
            .errors
            .iter()
            .any(|error| error.contains("cannot inspect local source")));
        assert_eq!(result.deleted, 0);
        assert!(remote.state().deletes.is_empty());
        assert!(matches!(
            *svc.status.read().await,
            CloudSyncStatus::Error { .. }
        ));
    });
}

/// The class defect: a watcher event used to run a full sync that listed the
/// whole remote folder. A new file now costs one `stat` before the upload
/// (and the one after it that every upload makes), and no listing; the
/// event its own time stamp raises then settles on the local side.
#[tokio::test]
async fn a_new_file_is_sent_after_one_stat_and_no_listing() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    std::fs::write(root.path().join("new.txt"), b"hello").unwrap();
    let index = empty_index(&config);

    let plan = work(prep(&config, &index, &["new.txt"]));
    assert_eq!(plan.remote_work(), 1);
    let (run, saved) = execute(&config, plan, &mut remote, None).await;
    let (result, failed) = done(run);

    assert_eq!(result.uploaded, 1);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert!(failed.is_empty());
    assert_eq!(remote.state().lists, 0, "no listing");
    assert_eq!(remote.state().files["/remote/new.txt"].0, b"hello");
    assert_eq!(remote.calls_to("/remote/new.txt"), 2);
    assert!(
        settled(&prep(&config, &saved, &["new.txt"])),
        "the event of the upload's own time stamp asks the remote nothing"
    );
}

/// The baseline a pass leaves records the profile it synced with, as the full
/// sync's does: one that recorded none would serve any profile, so another
/// server's sync of the same folders would read it as its own and turn files
/// only that server holds into deletions.
#[tokio::test]
async fn the_baseline_of_a_pass_records_its_profile() {
    let root = tempfile::tempdir().unwrap();
    let mut config = pair(root.path());
    config.server_profile_id = Some("srv_p1".to_string());
    let mut remote = MemRemote::new();
    std::fs::write(root.path().join("new.txt"), b"hello").unwrap();
    let index = empty_index(&config);

    let plan = work(prep(&config, &index, &["new.txt"]));
    let (run, saved) = execute(&config, plan, &mut remote, None).await;
    assert_eq!(done(run).0.uploaded, 1);
    assert_eq!(saved.profile_id.as_deref(), Some("srv_p1"));
}

/// On a provider with a native bulk (Proton Drive in CLI mode starts one
/// program per call) the new files of a pass go up in one call, and one
/// listing of their folder replaces the `stat` after each upload.
#[tokio::test]
async fn a_pass_sends_its_new_files_in_one_bulk() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    remote.state().bulk = true;
    let names = ["a.txt", "b.txt", "c.txt"];
    for name in names {
        std::fs::write(root.path().join(name), name).unwrap();
    }
    let index = empty_index(&config);

    let plan = work(prep(&config, &index, &names));
    let (run, saved) = execute(&config, plan, &mut remote, None).await;
    let (result, failed) = done(run);
    assert_eq!(result.uploaded, 3);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert!(failed.is_empty());
    for name in names {
        assert_eq!(
            remote.calls_to(&format!("/remote/{name}")),
            1,
            "only the stat before"
        );
        assert!(saved.files.contains_key(name));
    }
    let state = remote.state();
    assert_eq!(
        state.bulks,
        [vec!["/remote/a.txt", "/remote/b.txt", "/remote/c.txt"]]
    );
    assert!(state.uploads.is_empty(), "no single-file upload");
    assert_eq!(state.lists, 1, "one listing instead of a stat per file");
}

/// A file the watcher reports but that matches its baseline (written by the
/// last cycle, touched without a change) needs nothing from the remote.
#[tokio::test]
async fn an_unchanged_file_settles_without_the_remote() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let remote = MemRemote::new();
    let mut index = empty_index(&config);
    synced(&mut index, &remote, root.path(), "doc.txt", b"same");
    assert!(settled(&prep(&config, &index, &["doc.txt"])));
    // Nor does a path that never existed on either side (a temporary file).
    assert!(settled(&prep(&config, &index, &["gone.tmp"])));
}

#[tokio::test]
async fn a_modified_file_is_sent_over_its_unchanged_remote_copy() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    synced(&mut index, &remote, root.path(), "doc.txt", b"v1");
    std::fs::write(root.path().join("doc.txt"), b"v2 longer").unwrap();

    let (run, saved) = execute(
        &config,
        work(prep(&config, &index, &["doc.txt"])),
        &mut remote,
        None,
    )
    .await;
    let (result, _) = done(run);
    assert_eq!(result.uploaded, 1);
    assert_eq!(remote.state().files["/remote/doc.txt"].0, b"v2 longer");
    assert_eq!(saved.files["doc.txt"].size, 9);
}

/// The watcher key is the local spelling. The bytes live at the remote
/// spelling. Statting the local spelling misses, and a bidirectional pass
/// then treats the edit as a remote delete and skips it.
async fn edited_spelling_uploads_the_remote_object(
    root: &std::path::Path,
    index: &SyncIndex,
    remote: &mut MemRemote,
    local_key: &str,
    remote_key: &str,
) {
    let config = pair(root);
    let path = root.join(local_key);
    std::fs::write(&path, b"v2 longer").unwrap();
    let plan = work(prep(&config, index, &[local_key]));
    let (run, saved) = execute(&config, plan, remote, None).await;
    let (result, failed) = done(run);
    assert_eq!(result.uploaded, 1, "{:?}", result.errors);
    assert_eq!(result.deleted, 0);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert!(failed.is_empty());
    assert_eq!(
        remote.state().files[&format!("/remote/{remote_key}")].0,
        b"v2 longer"
    );
    assert!(
        !remote
            .state()
            .files
            .contains_key(&format!("/remote/{local_key}")),
        "the pass must not create a second object at the local spelling"
    );
    assert_eq!(remote.calls_to(&format!("/remote/{local_key}")), 0);
    assert_eq!(saved.files.get(local_key).map(|entry| entry.size), Some(9));
    assert!(!saved.files.contains_key(remote_key));
    assert_eq!(
        saved.remote_spellings.get(local_key).map(String::as_str),
        Some(remote_key)
    );
}

#[tokio::test]
async fn an_edited_local_spelling_updates_the_remote_object() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    let local_key = "cafe\u{301}.txt";
    let remote_key = "café.txt";
    index.files.insert(
        local_key.to_string(),
        SyncIndexEntry {
            size: 2,
            modified: chrono::DateTime::<chrono::Utc>::from_timestamp(SYNCED_AT, 0),
            is_dir: false,
            uploaded_at: None,
        },
    );
    index
        .remote_spellings
        .insert(local_key.to_string(), remote_key.to_string());
    remote.put(&format!("/remote/{remote_key}"), b"v1", SYNCED_AT);
    edited_spelling_uploads_the_remote_object(
        root.path(),
        &index,
        &mut remote,
        local_key,
        remote_key,
    )
    .await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn shark_review_new_unicode_twin_never_overwrites_its_existing_sibling() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    let nfc = "café.txt";
    let nfd = "cafe\u{301}.txt";
    synced(&mut index, &remote, root.path(), nfc, b"original");
    std::fs::write(root.path().join(nfd), b"new independent twin bytes").unwrap();
    let (run, _) = execute(
        &config,
        work(prep(&config, &index, &[nfd])),
        &mut remote,
        None,
    )
    .await;
    let (result, _) = done(run);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(
        remote.state().files[&format!("/remote/{nfc}")].0,
        b"original",
        "a newly created sibling is not a legacy alias"
    );
}

#[tokio::test]
async fn a_legacy_remote_key_still_points_the_watcher_at_the_remote_object() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    let local_key = "cafe\u{301}.txt";
    let remote_key = "café.txt";
    index.files.insert(
        remote_key.to_string(),
        SyncIndexEntry {
            size: 2,
            modified: chrono::DateTime::<chrono::Utc>::from_timestamp(SYNCED_AT, 0),
            is_dir: false,
            uploaded_at: None,
        },
    );
    remote.put(&format!("/remote/{remote_key}"), b"v1", SYNCED_AT);
    edited_spelling_uploads_the_remote_object(
        root.path(),
        &index,
        &mut remote,
        local_key,
        remote_key,
    )
    .await;
}

/// A new file under a parent whose remote spelling differs must be created
/// in that remote directory. Statting and uploading the local spelling
/// would leave a second directory beside the one the baseline already maps.
#[tokio::test]
async fn a_new_local_child_is_uploaded_under_the_remote_parent_spelling() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    let parent = "cafe\u{301}";
    let remote_parent = "café";
    index.files.insert(
        parent.to_string(),
        SyncIndexEntry {
            size: 0,
            modified: None,
            is_dir: true,
            uploaded_at: None,
        },
    );
    index
        .remote_spellings
        .insert(parent.to_string(), remote_parent.to_string());
    remote
        .state()
        .dirs
        .insert(format!("/remote/{remote_parent}"));
    let local_key = format!("{parent}/new.txt");
    std::fs::create_dir_all(root.path().join(parent)).unwrap();
    std::fs::write(root.path().join(&local_key), b"hello").unwrap();

    let (run, saved) = execute(
        &config,
        work(prep(&config, &index, &[&local_key])),
        &mut remote,
        None,
    )
    .await;
    let (result, failed) = done(run);
    assert_eq!(result.uploaded, 1, "{:?}", result.errors);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert!(failed.is_empty());
    assert_eq!(
        remote.state().files[&format!("/remote/{remote_parent}/new.txt")].0,
        b"hello"
    );
    assert!(
        !remote.state().dirs.contains(&format!("/remote/{parent}")),
        "the pass must not create the local spelling of the parent"
    );
    assert_eq!(
        saved.remote_spellings.get(&local_key).map(String::as_str),
        Some("café/new.txt")
    );
    assert!(saved.files.contains_key(&local_key));
}

/// An exact tracked parent is evidence even when a canonical sibling exists.
#[tokio::test]
async fn an_exact_parent_spelling_wins_among_tracked_twins() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    for key in ["café", "cafe\u{301}"] {
        index.files.insert(
            key.to_string(),
            SyncIndexEntry {
                size: 0,
                modified: None,
                is_dir: true,
                uploaded_at: None,
            },
        );
        remote.state().dirs.insert(format!("/remote/{key}"));
    }
    let local_key = "cafe\u{301}/new.txt";
    std::fs::create_dir_all(root.path().join("cafe\u{301}")).unwrap();
    std::fs::write(root.path().join(local_key), b"hello").unwrap();

    let (run, saved) = execute(
        &config,
        work(prep(&config, &index, &[local_key])),
        &mut remote,
        None,
    )
    .await;
    let (result, _) = done(run);
    assert_eq!(result.uploaded, 1, "{:?}", result.errors);
    assert_eq!(result.skipped, 0);
    assert_eq!(
        remote.state().files[&format!("/remote/{local_key}")].0,
        b"hello"
    );
    assert!(!remote.state().files.contains_key("/remote/café/new.txt"));
    assert!(saved.files.contains_key(local_key));
}

/// The `stat` is the conflict check: a remote copy that changed since the
/// baseline too is a conflict, asked about, never overwritten.
#[tokio::test]
async fn a_file_changed_on_both_sides_is_a_conflict_not_an_upload() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    synced(&mut index, &remote, root.path(), "doc.txt", b"v1");
    std::fs::write(root.path().join("doc.txt"), b"local edit").unwrap();
    remote.put("/remote/doc.txt", b"remote edit!", SYNCED_AT + 500);

    let (run, saved) = execute(
        &config,
        work(prep(&config, &index, &["doc.txt"])),
        &mut remote,
        None,
    )
    .await;
    let (result, _) = done(run);
    assert_eq!(result.conflicts, 1);
    assert_eq!(result.uploaded, 0);
    assert!(remote.state().uploads.is_empty());
    assert_eq!(remote.state().files["/remote/doc.txt"].0, b"remote edit!");
    assert_eq!(saved.files["doc.txt"].size, 2, "the baseline stays");
}

/// The panel keeps the conflicts of each pair from what the event names: the
/// files, whether the cycle went through the whole pair, and the pair in the
/// form `pairOfScope` and `isScopeOf` read in `CloudPanel.tsx`.
#[tokio::test]
async fn the_event_of_a_cycle_names_its_conflicts_and_its_pair() {
    let root = tempfile::tempdir().unwrap();
    let config = CloudConfig {
        server_profile: "nas".to_string(),
        ..pair(root.path())
    };
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    synced(&mut index, &remote, root.path(), "doc.txt", b"v1");
    synced(&mut index, &remote, root.path(), "fine.txt", b"v1");
    std::fs::write(root.path().join("doc.txt"), b"local edit").unwrap();
    std::fs::write(root.path().join("fine.txt"), b"local edit").unwrap();
    remote.put("/remote/doc.txt", b"remote edit!", SYNCED_AT + 500);

    let svc = CloudService::new();
    svc.init(config.clone()).await;
    let plan = work(prep(&config, &index, &["doc.txt", "fine.txt"]));
    let (run, _) = svc
        .execute_incremental(&mut remote, plan, None)
        .await
        .expect("the pass runs");
    let (result, _) = done(run);
    assert_eq!((result.conflicts, result.uploaded), (1, 1));

    let quick = svc.cycle_payload(&config, &result, false, false, &[]).await;
    assert_eq!(quick["conflict_paths"], serde_json::json!(["doc.txt"]));
    assert_eq!(quick["conflicts_complete"], false);
    assert_eq!(quick["file_details"][0]["path"], "fine.txt");
    let scope: serde_json::Value =
        serde_json::from_str(quick["review_scope"].as_str().unwrap()).unwrap();
    assert_eq!(
        scope,
        serde_json::json!([null, "nas", root.path(), "/remote"])
    );
    let mut row = crate::sync::FileComparison {
        relative_path: String::new(),
        local_relative_path: None,
        remote_relative_path: None,
        name_match_blocked: false,
        status: SyncStatus::RemoteOnly,
        local_info: None,
        remote_info: None,
        is_dir: false,
        sync_reason: String::new(),
        previously_synced: false,
        baseline_key: None,
        recovery_fence_keys: Vec::new(),
        recovery_fence_tokens: Vec::new(),
    };
    for n in 0..10_000 {
        row.relative_path = format!("extra-{n}");
        svc.push_conflict(&row).await;
    }
    assert_eq!(svc.get_conflicts().await.len(), 10_000);
    let full = svc.cycle_payload(&config, &result, true, true, &[]).await;
    assert_eq!(full["conflict_paths"].as_array().unwrap().len(), 10_001);
    assert_eq!(full["conflicts_complete"], true);
}

#[tokio::test]
async fn one_way_update_incremental_bulk_keeps_newer_files_and_propagates_deletes() {
    for bulk in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let config = CloudConfig {
            sync_direction: CompareDirection::LocalToRemote,
            update_only: true,
            preserve_remote_deletes: false,
            conflict_strategy: ConflictStrategy::PreferRemote,
            ..pair(root.path())
        };
        let mut remote = MemRemote::new();
        remote.state().bulk = bulk;
        let mut index = empty_index(&config);
        for name in ["keep", "older", "older2", "gone"] {
            synced(&mut index, &remote, root.path(), name, b"original");
        }
        std::fs::write(root.path().join("keep"), b"local edit").unwrap();
        set_mtime(&root.path().join("keep"), SYNCED_AT + 10);
        remote.put("/remote/keep", b"newer remote edit", SYNCED_AT + 100);
        std::fs::write(root.path().join("older"), b"source update").unwrap();
        set_mtime(&root.path().join("older"), SYNCED_AT + 100);
        std::fs::write(root.path().join("older2"), b"second source update").unwrap();
        set_mtime(&root.path().join("older2"), SYNCED_AT + 100);
        std::fs::remove_file(root.path().join("gone")).unwrap();
        let (run, _) = execute(
            &config,
            work(prep(&config, &index, &["keep", "older", "older2", "gone"])),
            &mut remote,
            None,
        )
        .await;
        let (result, _) = done(run);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(
            (result.uploaded, result.downloaded, result.deleted),
            (2, 0, 1)
        );
        assert_eq!(remote.state().files["/remote/keep"].0, b"newer remote edit");
        assert_eq!(
            std::fs::read(root.path().join("keep")).unwrap(),
            b"local edit"
        );
        assert_eq!(remote.state().files["/remote/older"].0, b"source update");
        assert!(!remote.state().files.contains_key("/remote/gone"));
        assert_eq!(
            remote.state().files["/remote/older2"].0,
            b"second source update"
        );
        assert_eq!(!remote.state().bulks.is_empty(), bulk);
        if bulk {
            assert!(remote.state().bulks.iter().any(|group| group.len() == 2));
        }
    }
}

/// Two accounts can hold a profile with the same id (an import), and an
/// app-login profile has no endpoint: a plan prepared on one account is
/// refused on a connection that reads for the other, before any rename or
/// delete. The same account runs it.
#[tokio::test]
async fn a_plan_prepared_on_another_account_with_the_same_profile_id_is_refused() {
    for (prepared_on, connected_for, runs) in [(Some(7), Some(9), false), (Some(7), Some(7), true)]
    {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = CloudConfig {
            resolved_profile_id: Some("imported-oauth".into()),
            ..pair(root)
        };
        let mut remote = MemRemote::new();
        let mut index = empty_index(&config);
        synced(&mut index, &remote, root, "gone", b"original");
        synced(&mut index, &remote, root, "keep", b"renamed later");
        std::fs::remove_file(root.join("gone")).unwrap();
        std::fs::rename(root.join("keep"), root.join("kept")).unwrap();
        let mut prepared = work(
            plan(
                &config,
                Some(index),
                &changes(root, &["gone", "keep", "kept"], &[("keep", "kept")]),
                EXACT,
            )
            .unwrap(),
        );
        assert!(prepared.endpoint.is_none(), "an app login has no endpoint");
        assert_eq!(prepared.renames.len(), 1, "the plan holds a rename");
        assert!(prepared.work.contains_key("gone"), "and a delete");
        prepared.account = prepared_on;
        let mut svc = CloudService::new();
        svc.connection_account = connected_for;
        svc.init(config).await;
        let outcome = svc.execute_incremental(&mut remote, prepared, None).await;
        let state = remote.state();
        if runs {
            assert!(outcome.is_ok(), "{:?}", outcome.err());
            assert!(state.deletes.contains(&"/remote/gone".to_string()));
        } else {
            assert!(
                matches!(outcome, Err(ref error) if error.contains("another profile or endpoint")),
                "{:?}",
                outcome.err()
            );
            assert!(state.deletes.is_empty());
            assert!(state.renames.is_empty());
            assert!(state.uploads.is_empty());
            assert_eq!(state.files["/remote/gone"].0, b"original");
        }
    }
}

#[tokio::test]
async fn one_way_update_watcher_refuses_a_root_removed_after_prepare() {
    for with_baseline in [false, true] {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("source");
        std::fs::create_dir(&root).unwrap();
        let config = CloudConfig {
            sync_direction: CompareDirection::LocalToRemote,
            update_only: true,
            preserve_remote_deletes: false,
            ..pair(&root)
        };
        let mut remote = MemRemote::new();
        let mut index = empty_index(&config);
        if with_baseline {
            synced(&mut index, &remote, &root, "gone", b"original");
            std::fs::remove_file(root.join("gone")).unwrap();
        }
        remote.put("/remote/untracked", b"never synced", SYNCED_AT);
        std::fs::write(root.join("new"), b"source").unwrap();
        let prepared = work(prep(&config, &index, &["new", "gone", "untracked"]));
        std::fs::rename(&root, parent.path().join("renamed")).unwrap();
        let svc = CloudService::new();
        svc.init(config).await;
        let outcome = svc.execute_incremental(&mut remote, prepared, None).await;
        assert!(matches!(outcome, Err(ref error) if error.contains("local folder is unavailable")));
        let state = remote.state();
        assert!(state.deletes.is_empty());
        assert!(state.uploads.is_empty());
        assert!(state.renames.is_empty());
        assert_eq!(state.files["/remote/untracked"].0, b"never synced");
        if with_baseline {
            assert_eq!(state.files["/remote/gone"].0, b"original");
        }
    }
}

#[tokio::test]
async fn one_way_update_watcher_does_not_delete_from_an_empty_source() {
    let root = tempfile::tempdir().unwrap();
    let config = CloudConfig {
        sync_direction: CompareDirection::LocalToRemote,
        update_only: true,
        preserve_remote_deletes: false,
        ..pair(root.path())
    };
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    synced(&mut index, &remote, root.path(), "gone", b"original");
    std::fs::remove_file(root.path().join("gone")).unwrap();
    remote.put("/remote/untracked", b"never synced", SYNCED_AT);
    let (run, _) = execute(
        &config,
        work(prep(&config, &index, &["gone", "untracked"])),
        &mut remote,
        None,
    )
    .await;
    let (result, _) = done(run);
    assert_eq!(result.deleted, 0);
    assert!(remote.state().deletes.is_empty());
    assert_eq!(remote.state().files["/remote/gone"].0, b"original");
    assert_eq!(remote.state().files["/remote/untracked"].0, b"never synced");
}

#[tokio::test]
async fn one_way_update_watcher_keeps_and_reports_untracked_destinations_every_pass() {
    for direction in [
        CompareDirection::LocalToRemote,
        CompareDirection::RemoteToLocal,
    ] {
        for bulk in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let upload = direction == CompareDirection::LocalToRemote;
            let config = CloudConfig {
                sync_direction: direction,
                update_only: true,
                preserve_remote_deletes: false,
                ..pair(root.path())
            };
            let mut remote = MemRemote::new();
            remote.state().bulk = bulk;
            let mut index = empty_index(&config);
            synced(
                &mut index,
                &remote,
                root.path(),
                "keep",
                b"source stays available",
            );
            if upload {
                synced(
                    &mut index,
                    &remote,
                    root.path(),
                    "gone",
                    b"previously synced",
                );
                std::fs::remove_file(root.path().join("gone")).unwrap();
                remote.put("/remote/phone", b"only copy from lost phone", SYNCED_AT);
            } else {
                std::fs::write(root.path().join("phone"), b"only copy from lost phone").unwrap();
            }
            for round in 0..3 {
                let prepared = work(prep(&config, &index, &["phone", "gone"]));
                let (run, saved) = execute(&config, prepared, &mut remote, None).await;
                let (result, failed) = done(run);
                assert!(failed.is_empty());
                assert!(result.errors.is_empty(), "{:?}", result.errors);
                assert_eq!(result.deleted, u32::from(upload && round == 0));
                let warnings: Vec<_> = result
                    .skipped_details
                    .iter()
                    .filter(|entry| entry.needs_review)
                    .collect();
                assert_eq!(warnings.len(), 1);
                assert_eq!(warnings[0].path, "phone");
                assert!(warnings[0].reason.contains("AeroSync"));
                assert!(!saved.files.contains_key("phone"));
                let bytes = if upload {
                    remote.state().files["/remote/phone"].0.clone()
                } else {
                    std::fs::read(root.path().join("phone")).unwrap()
                };
                assert_eq!(bytes, b"only copy from lost phone");
                assert!(remote
                    .state()
                    .deletes
                    .iter()
                    .all(|path| path == "/remote/gone"));
                index = saved;
            }
        }
    }
}

/// A scan-time comparison, deliberately retained while the next test changes the destination.
fn update_row(
    config: &CloudConfig,
    remote: &MemRemote,
    key: &str,
    synced_before: bool,
) -> FileComparison {
    let local = Disk::new(&config.local_folder).entry(key).info().cloned();
    let path = format!("/remote/{key}");
    let remote_info = remote
        .state()
        .files
        .get(&path)
        .map(|(bytes, time)| FileInfo {
            name: key.into(),
            path: path.clone(),
            size: bytes.len() as u64,
            modified: DateTime::<Utc>::from_timestamp(*time, 0),
            is_dir: false,
            checksum: None,
            checksum_alg: None,
        });
    FileComparison {
        relative_path: key.into(),
        local_relative_path: None,
        remote_relative_path: None,
        status: match (local.is_some(), remote_info.is_some()) {
            (true, true) => SyncStatus::Conflict,
            (true, false) => SyncStatus::LocalOnly,
            _ => SyncStatus::RemoteOnly,
        },
        local_info: local,
        remote_info,
        is_dir: false,
        sync_reason: String::new(),
        previously_synced: synced_before,
        baseline_key: None,
        recovery_fence_keys: Vec::new(),
        recovery_fence_tokens: Vec::new(),
        name_match_blocked: false,
    }
}

/// Explicit receipt for tests whose premise is a previous completed transfer.
fn remember_transferred_fixture(svc: &CloudService, config: &CloudConfig, row: &FileComparison) {
    let destination = match config.sync_direction {
        CompareDirection::LocalToRemote => row.remote_info.as_ref(),
        _ => row.local_info.as_ref(),
    }
    .unwrap();
    svc.cloud_receipts.lock().unwrap().insert(
        row.relative_path.clone(),
        crate::sync::CloudTransferReceipt {
            scope: CloudService::receipt_scope(config),
            remote_key: row
                .remote_relative_path
                .as_deref()
                .unwrap_or(&row.relative_path)
                .to_string(),
            destination_side: config.sync_direction,
            utc_remote_time: true,
            destination: SyncIndexEntry {
                size: destination.size,
                modified: destination.modified,
                is_dir: false,
                uploaded_at: None,
            },
        },
    );
}

#[tokio::test]
async fn update_freshness_guard_covers_single_and_real_bulk_and_preserves_prior_baseline() {
    for upload in [true, false] {
        for bulk in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let config = CloudConfig {
                update_only: true,
                sync_direction: if upload {
                    CompareDirection::LocalToRemote
                } else {
                    CompareDirection::RemoteToLocal
                },
                ..pair(root.path())
            };
            let mut remote = MemRemote::new();
            remote.state().bulk = bulk;
            let mut prior = empty_index(&config);
            for name in ["a", "b", "c"] {
                synced(&mut prior, &remote, root.path(), name, b"original");
                if upload {
                    std::fs::write(root.path().join(name), b"source edit").unwrap();
                    set_mtime(&root.path().join(name), SYNCED_AT + 100);
                } else {
                    remote.put(&format!("/remote/{name}"), b"source edit", SYNCED_AT + 100);
                }
            }
            let rows: Vec<_> = ["a", "b", "c"]
                .iter()
                .map(|name| update_row(&config, &remote, name, true))
                .collect();
            if upload {
                remote.put("/remote/a", b"concurrent newer", SYNCED_AT + 500);
            } else {
                std::fs::write(root.path().join("a"), b"concurrent newer").unwrap();
                set_mtime(&root.path().join("a"), SYNCED_AT + 500);
            }
            let svc = CloudService::new();
            svc.init(config.clone()).await;
            let policy = UpdatePolicy {
                root_identity: super::super::LocalRootIdentity::read(root.path()),
                allow_orphan_deletes: true,
                ..Default::default()
            };
            let mut ahead = super::super::bulk::BulkAhead::new(policy);
            for i in 0..rows.len() {
                let action = svc
                    .next_outcome(&mut remote, &config, &rows, i, &mut ahead)
                    .await
                    .unwrap();
                assert_eq!(
                    action,
                    if i == 0 {
                        SyncAction::Skip
                    } else if upload {
                        SyncAction::Upload
                    } else {
                        SyncAction::Download
                    }
                );
            }
            let kept = if upload {
                remote.state().files["/remote/a"].0.clone()
            } else {
                std::fs::read(root.path().join("a")).unwrap()
            };
            assert_eq!(kept, b"concurrent newer");
            let saved = svc.post_sync_baseline(&rows, &config, Some(&prior), policy);
            assert_eq!(saved["a"].modified, prior.files["a"].modified);
            assert_eq!(saved["a"].size, prior.files["a"].size);
            if bulk && upload {
                assert_eq!(remote.state().bulks[0].len(), 2);
            }
        }
    }
}

#[tokio::test]
async fn update_source_only_upload_refuses_a_non_authoritative_destination() {
    let root = tempfile::tempdir().unwrap();
    let config = CloudConfig {
        update_only: true,
        sync_direction: CompareDirection::LocalToRemote,
        ..pair(root.path())
    };
    let mut remote = MemRemote::new();
    remote.state().non_authoritative = true;
    std::fs::write(root.path().join("new"), b"source").unwrap();
    let row = update_row(&config, &remote, "new", false);
    let svc = CloudService::new();
    svc.init(config.clone()).await;
    let policy = UpdatePolicy {
        root_identity: super::super::LocalRootIdentity::read(root.path()),
        ..Default::default()
    };
    let error = svc
        .process_comparison_with_provider(&mut remote, &config, &row, policy)
        .await
        .unwrap_err();
    assert!(error.contains("not authoritative"));
    assert!(remote.state().uploads.is_empty());
}

#[tokio::test]
async fn update_recreated_source_is_not_propagated_as_a_delete_in_either_direction() {
    for upload in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let config = CloudConfig {
            update_only: true,
            preserve_remote_deletes: false,
            sync_direction: if upload {
                CompareDirection::LocalToRemote
            } else {
                CompareDirection::RemoteToLocal
            },
            ..pair(root.path())
        };
        let mut remote = MemRemote::new();
        let mut prior = empty_index(&config);
        for name in ["keep", "gone"] {
            synced(&mut prior, &remote, root.path(), name, b"original");
        }
        if upload {
            std::fs::remove_file(root.path().join("gone")).unwrap();
        } else {
            remote.state().files.remove("/remote/gone");
        }
        let row = update_row(&config, &remote, "gone", true);
        if upload {
            std::fs::write(root.path().join("gone"), b"recreated").unwrap();
        } else {
            remote.put("/remote/gone", b"recreated", SYNCED_AT + 100);
        }
        let svc = CloudService::new();
        svc.init(config.clone()).await;
        remember_transferred_fixture(&svc, &config, &row);
        let policy = UpdatePolicy {
            allow_orphan_deletes: true,
            root_identity: super::super::LocalRootIdentity::read(root.path()),
            ..Default::default()
        };
        assert_eq!(
            svc.process_comparison_with_provider(&mut remote, &config, &row, policy)
                .await
                .unwrap(),
            SyncAction::Skip
        );
        assert!(remote.state().deletes.is_empty());
        assert!(root.path().join("gone").exists());
        let saved = svc.post_sync_baseline(&[row], &config, Some(&prior), policy);
        assert!(saved.contains_key("gone"));
    }
}

/// Replace a local parent or root while the provider stat yields control.
/// Neither downloads nor propagated deletes may touch the replacement tree.
#[cfg(unix)]
#[tokio::test]
async fn update_rechecks_local_parent_and_root_after_async_stat() {
    for replace_root in [false, true] {
        for delete in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("local");
            let outside = temp.path().join("outside");
            std::fs::create_dir_all(root.join("sub")).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(outside.join("f"), b"outside sole copy").unwrap();
            std::fs::write(root.join("sub/f"), b"old").unwrap();
            set_mtime(&root.join("sub/f"), SYNCED_AT);
            let config = CloudConfig {
                update_only: true,
                preserve_remote_deletes: false,
                sync_direction: CompareDirection::RemoteToLocal,
                ..pair(&root)
            };
            let mut remote = MemRemote::new();
            if !delete {
                remote.put("/remote/sub/f", b"new source", SYNCED_AT + 100);
            }
            let row = update_row(&config, &remote, "sub/f", true);
            let policy = UpdatePolicy {
                root_identity: super::super::LocalRootIdentity::read(&root),
                allow_orphan_deletes: true,
                ..Default::default()
            };
            let moved = temp.path().join("original");
            let replaced = if replace_root {
                root.clone()
            } else {
                root.join("sub")
            };
            let target = outside.clone();
            remote.state().on_stat = Some(Box::new(move || {
                std::fs::rename(&replaced, &moved).unwrap();
                if replace_root {
                    std::fs::create_dir_all(replaced.join("sub")).unwrap();
                    std::fs::write(replaced.join("sub/f"), b"replacement tree").unwrap();
                } else {
                    std::os::unix::fs::symlink(target, replaced).unwrap();
                }
            }));
            let svc = CloudService::new();
            svc.init(config.clone()).await;
            if delete {
                remember_transferred_fixture(&svc, &config, &row);
            }
            let error = svc
                .process_comparison_with_provider(&mut remote, &config, &row, policy)
                .await
                .unwrap_err();
            assert!(!error.is_empty());
            assert_eq!(
                std::fs::read(outside.join("f")).unwrap(),
                b"outside sole copy"
            );
            assert!(remote.state().downloads.is_empty());
            assert!(remote.state().deletes.is_empty());
            if replace_root {
                assert_eq!(
                    std::fs::read(root.join("sub/f")).unwrap(),
                    b"replacement tree"
                );
            }
        }
    }
}

/// A successful but non-authoritative listing cannot retire a saved warning.
#[test]
fn update_incomplete_inventory_cannot_retire_review_notices() {
    with_isolated_index(async {
        let root = tempfile::tempdir().unwrap();
        let config = CloudConfig {
            update_only: true,
            sync_direction: CompareDirection::LocalToRemote,
            ..pair(root.path())
        };
        let mut remote = MemRemote::new();
        remote.state().non_authoritative = true;
        let svc = CloudService::new();
        svc.init(config.clone()).await;
        let plan = svc
            .build_sync_plan_with_provider(&mut remote, &config, true)
            .await
            .unwrap();
        assert!(!plan.inventory_complete);
        let result = SyncOperationResult {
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
        let partial =
            CloudService::completion_payload(&config, &result, plan.inventory_complete, &[]);
        assert_eq!(partial["review_inventory_complete"], false);
        remote.state().non_authoritative = false;
        let complete = svc
            .build_sync_plan_with_provider(&mut remote, &config, true)
            .await
            .unwrap();
        assert!(complete.inventory_complete);
        assert_eq!(
            CloudService::completion_payload(&config, &result, true, &[])["review_scope"],
            partial["review_scope"]
        );
    });
}

#[test]
fn update_receive_initializes_a_missing_destination_only_for_execution() {
    with_isolated_index(async {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("missing");
        let config = CloudConfig {
            update_only: true,
            sync_direction: CompareDirection::RemoteToLocal,
            ..pair(&root)
        };
        let mut remote = MemRemote::new();
        remote.put("/remote/photo", b"sole remote copy", SYNCED_AT);
        let svc = CloudService::new();
        svc.init(config.clone()).await;
        let preview = svc
            .build_sync_plan_with_provider(&mut remote, &config, false)
            .await
            .unwrap();
        assert!(!root.exists());
        assert_eq!(preview.comparisons.len(), 1);
        let plan = svc
            .build_sync_plan_with_provider(&mut remote, &config, true)
            .await
            .unwrap();
        assert!(root.is_dir());
        for row in &plan.comparisons {
            svc.process_comparison_with_provider(&mut remote, &config, row, plan.update_policy)
                .await
                .unwrap();
        }
        assert_eq!(
            std::fs::read(root.join("photo")).unwrap(),
            b"sole remote copy"
        );
    });
}

/// The fresh delete check must catch a modification made after the full plan was built.
#[tokio::test]
async fn update_fresh_delete_keeps_a_destination_changed_after_scan() {
    for upload in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let config = CloudConfig {
            update_only: true,
            preserve_remote_deletes: false,
            sync_direction: if upload {
                CompareDirection::LocalToRemote
            } else {
                CompareDirection::RemoteToLocal
            },
            ..pair(root.path())
        };
        let mut remote = MemRemote::new();
        let mut index = empty_index(&config);
        synced(&mut index, &remote, root.path(), "keep", b"keep");
        std::fs::write(root.path().join("photo"), b"old").unwrap();
        set_mtime(&root.path().join("photo"), SYNCED_AT);
        if upload {
            set_mtime(&root.path().join("photo"), SYNCED_AT + 100);
        } else {
            remote.put("/remote/photo", b"remote source", SYNCED_AT + 100);
        }
        let (run, saved) = execute(
            &config,
            work(prep(&config, &index, &["photo"])),
            &mut remote,
            None,
        )
        .await;
        assert!(done(run).0.errors.is_empty());
        assert!(saved.cloud_receipts.contains_key("photo"));
        if upload {
            std::fs::remove_file(root.path().join("photo")).unwrap();
        } else {
            remote.state().files.remove("/remote/photo");
        }
        let row = update_row(&config, &remote, "photo", true);
        let svc = CloudService::new();
        svc.init(config.clone()).await;
        svc.remember_cloud_receipts(Some(&saved));
        let policy = UpdatePolicy {
            root_identity: super::super::LocalRootIdentity::read(root.path()),
            allow_orphan_deletes: true,
            ..Default::default()
        };
        assert_eq!(
            svc.resolve_action(&config, &row, policy),
            if upload {
                SyncAction::DeleteRemote
            } else {
                SyncAction::DeleteLocal
            }
        );
        if upload {
            remote.put("/remote/photo", b"new phone copy", SYNCED_AT + 900);
        } else {
            std::fs::write(root.path().join("photo"), b"new local copy").unwrap();
        }
        let outcome = svc
            .process_comparison_with_provider(&mut remote, &config, &row, policy)
            .await
            .unwrap();
        assert_eq!(outcome, SyncAction::Skip);
        assert!(remote.state().deletes.is_empty());
        let bytes = if upload {
            remote.state().files["/remote/photo"].0.clone()
        } else {
            std::fs::read(root.path().join("photo")).unwrap()
        };
        assert_eq!(
            bytes,
            if upload {
                b"new phone copy"
            } else {
                b"new local copy"
            }
        );
        let mut result = SyncOperationResult {
            uploaded: 0,
            downloaded: 0,
            deleted: 0,
            skipped: 0,
            skipped_details: vec![],
            conflicts: 0,
            errors: vec![],
            duration_secs: 0,
            file_details: vec![],
        };
        svc.record_sync_action(&mut result, &config, &row, &outcome);
        assert!(result.skipped_details[0].needs_review);
    }
}

/// A proof for another server, root, alias or direction is not authority at this destination.
#[tokio::test]
async fn update_receipt_cannot_be_borrowed_across_profile_root_side_or_alias() {
    let root = tempfile::tempdir().unwrap();
    let config = CloudConfig {
        update_only: true,
        preserve_remote_deletes: false,
        sync_direction: CompareDirection::LocalToRemote,
        ..pair(root.path())
    };
    let remote = MemRemote::new();
    let mut index = empty_index(&config);
    synced(&mut index, &remote, root.path(), "photo", b"sent bytes");
    std::fs::remove_file(root.path().join("photo")).unwrap();
    let row = update_row(&config, &remote, "photo", true);
    let svc = CloudService::new();
    svc.remember_cloud_receipts(Some(&index));
    let policy = UpdatePolicy {
        allow_orphan_deletes: true,
        ..Default::default()
    };
    assert_eq!(
        svc.resolve_action(&config, &row, policy),
        SyncAction::DeleteRemote
    );
    for change in ["profile", "root", "side", "alias"] {
        let mut cfg = config.clone();
        let mut changed = row.clone();
        match change {
            "profile" => cfg.server_profile = "different server".into(),
            "root" => cfg.local_folder = root.path().join("different"),
            "side" => cfg.sync_direction = CompareDirection::RemoteToLocal,
            _ => changed.remote_relative_path = Some("different-photo".into()),
        }
        assert!(svc.cloud_receipt_for(&cfg, &changed).is_none(), "{change}");
    }
}

/// Two-sided skips must remain untrusted even after watcher baseline save/reload.
#[tokio::test]
async fn update_watcher_skip_does_not_create_future_delete_authority() {
    for upload in [true, false] {
        for identical in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let config = CloudConfig {
                update_only: true,
                preserve_remote_deletes: false,
                sync_direction: if upload {
                    CompareDirection::LocalToRemote
                } else {
                    CompareDirection::RemoteToLocal
                },
                ..pair(root.path())
            };
            let mut remote = MemRemote::new();
            let mut index = empty_index(&config);
            synced(&mut index, &remote, root.path(), "keep", b"keep");
            std::fs::write(root.path().join("photo"), b"local").unwrap();
            set_mtime(
                &root.path().join("photo"),
                if !upload && !identical {
                    SYNCED_AT + 500
                } else {
                    SYNCED_AT
                },
            );
            remote.put(
                "/remote/photo",
                if identical { b"local" } else { b"cloud" },
                if upload && !identical {
                    SYNCED_AT + 500
                } else {
                    SYNCED_AT
                },
            );
            let (run, saved) = execute(
                &config,
                work(prep(&config, &index, &["photo"])),
                &mut remote,
                None,
            )
            .await;
            assert_eq!(done(run).0.deleted, 0);
            assert!(!saved.cloud_receipts.contains_key("photo"));
            index = serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
            if upload {
                std::fs::remove_file(root.path().join("photo")).unwrap();
            } else {
                remote.state().files.remove("/remote/photo");
            }
            for _ in 0..3 {
                let (run, saved) = execute(
                    &config,
                    work(prep(&config, &index, &["photo"])),
                    &mut remote,
                    None,
                )
                .await;
                let result = done(run).0;
                assert_eq!(result.deleted, 0);
                assert!(result
                    .skipped_details
                    .iter()
                    .any(|row| row.path == "photo" && row.needs_review));
                assert!(!saved.cloud_receipts.contains_key("photo"));
                let bytes = if upload {
                    remote.state().files["/remote/photo"].0.clone()
                } else {
                    std::fs::read(root.path().join("photo")).unwrap()
                };
                assert_eq!(
                    bytes,
                    if upload && !identical {
                        b"cloud"
                    } else {
                        b"local"
                    }
                );
                index = saved;
            }
        }
    }
}

#[tokio::test]
async fn update_watcher_with_only_excluded_entries_cannot_delete() {
    let root = tempfile::tempdir().unwrap();
    let config = CloudConfig {
        update_only: true,
        preserve_remote_deletes: false,
        sync_direction: CompareDirection::LocalToRemote,
        exclude_patterns: vec!["*.tmp".into()],
        ..pair(root.path())
    };
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    synced(&mut index, &remote, root.path(), "gone", b"original");
    std::fs::remove_file(root.path().join("gone")).unwrap();
    std::fs::write(root.path().join("ignored.tmp"), b"excluded").unwrap();
    let (run, _) = execute(
        &config,
        work(prep(&config, &index, &["gone"])),
        &mut remote,
        None,
    )
    .await;
    assert_eq!(done(run).0.deleted, 0);
    assert!(remote.state().deletes.is_empty());
}

#[tokio::test]
async fn an_incremental_pass_never_touches_saved_versions() {
    let key = ".aeroversions/a~20270101-100000.txt";
    for presence in ["local only", "remote only"] {
        let root = tempfile::tempdir().unwrap();
        let config = CloudConfig {
            preserve_remote_deletes: false,
            exclude_patterns: Vec::new(),
            ..pair(root.path())
        };
        let mut remote = MemRemote::new();
        let mut index = empty_index(&config);
        synced(&mut index, &remote, root.path(), key, b"saved");
        if presence == "local only" {
            remote.state().files.remove(&format!("/remote/{key}"));
        } else {
            std::fs::remove_file(root.path().join(key)).unwrap();
        }

        // Alone it is settled with nothing to do and no full scan asked for.
        // Beside an ordinary change, the pass carries only that one.
        assert!(settled(&prep(&config, &index, &[key])), "{presence}");
        std::fs::write(root.path().join("open.txt"), b"data").unwrap();
        let plan = work(prep(&config, &index, &[key, "open.txt"]));
        assert_eq!(plan.work.keys().collect::<Vec<_>>(), vec!["open.txt"]);
        let (run, _) = execute(&config, plan, &mut remote, None).await;
        let (result, failed) = done(run);
        assert!(failed.is_empty(), "{presence}: {failed:?}");
        assert_eq!(
            (result.uploaded, result.downloaded, result.deleted),
            (1, 0, 0),
            "{presence}"
        );

        let state = remote.state();
        assert!(state.downloads.is_empty(), "{presence}");
        assert!(state.deletes.is_empty(), "{presence}");
        assert_eq!(
            state
                .files
                .get(&format!("/remote/{key}"))
                .map(|row| row.0.as_slice()),
            (presence == "remote only").then_some(&b"saved"[..]),
            "{presence}"
        );
        drop(state);
        assert_eq!(
            std::fs::read(root.path().join(key)).ok().as_deref(),
            (presence == "local only").then_some(&b"saved"[..]),
            "{presence}"
        );
    }
}

/// The full scan, with an index an earlier version left: the saved version it
/// lists, now on one side only, is not a deletion to carry to the other.
#[test]
fn a_full_scan_never_touches_saved_versions() {
    let _store = StoreProofs::hold();
    run_with_isolated_sync_index(|| async {
        let key = ".aeroversions/a~20270101-100000.txt";
        for presence in ["local only", "remote only"] {
            let root = tempfile::tempdir().unwrap();
            let config = CloudConfig {
                preserve_remote_deletes: false,
                ..pair(root.path())
            };
            let mut remote = MemRemote::new();
            {
                let mut state = remote.state();
                state.lists_dirs = true;
                state.dirs.insert("/remote/.aeroversions".to_string());
            }
            let mut index = empty_index(&config);
            for name in [key, "keep-1.txt", "keep-2.txt", "keep-3.txt"] {
                synced(&mut index, &remote, root.path(), name, b"saved");
            }
            // The server shows the folder and the version in it: only the rule
            // keeps the scan out of them.
            let listed = remote.list("/remote").await.unwrap();
            assert!(listed.iter().any(|e| e.is_dir && e.name == ".aeroversions"));
            let held = remote.list("/remote/.aeroversions").await.unwrap();
            assert_eq!(held[0].path, format!("/remote/{key}"));
            crate::sync::save_sync_index(&index).unwrap();
            if presence == "local only" {
                remote.state().files.remove(&format!("/remote/{key}"));
            } else {
                std::fs::remove_file(root.path().join(key)).unwrap();
            }

            let svc = CloudService::new();
            svc.init(config).await;
            let result = svc
                .perform_full_sync_with_provider(&mut remote)
                .await
                .unwrap();

            assert!(result.errors.is_empty(), "{presence}: {:?}", result.errors);
            assert_eq!(
                (result.uploaded, result.downloaded, result.deleted),
                (0, 0, 0),
                "{presence}"
            );
            let on_server = remote.state().files.contains_key(&format!("/remote/{key}"));
            assert_eq!(on_server, presence == "remote only", "{presence}");
            assert!(remote.state().downloads.is_empty(), "{presence}");
            assert_eq!(
                root.path().join(key).exists(),
                presence == "local only",
                "{presence}"
            );
        }
    });
}

#[tokio::test]
async fn watcher_discards_a_prepared_rename_after_retention_or_direction_changes() {
    for change in ["direction", "update", "retention", "remote", "profile"] {
        let root = tempfile::tempdir().unwrap();
        let mut config = CloudConfig {
            sync_direction: CompareDirection::LocalToRemote,
            preserve_remote_deletes: false,
            ..pair(root.path())
        };
        let mut remote = MemRemote::new();
        let mut index = empty_index(&config);
        synced(&mut index, &remote, root.path(), "old", b"original");
        std::fs::rename(root.path().join("old"), root.path().join("new")).unwrap();
        let prepared = work(
            plan(
                &config,
                Some(index),
                &changes(root.path(), &["old", "new"], &[("old", "new")]),
                EXACT,
            )
            .unwrap(),
        );
        match change {
            "direction" => config.sync_direction = CompareDirection::RemoteToLocal,
            "update" => config.update_only = true,
            "retention" => config.preserve_remote_deletes = true,
            "remote" => config.remote_folder = "/other".into(),
            _ => config.server_profile_id = Some("different".into()),
        };
        let svc = CloudService::new();
        svc.init(config).await;
        assert!(svc
            .execute_incremental(&mut remote, prepared, None)
            .await
            .is_err());
        assert!(remote.state().renames.is_empty());
        assert!(remote.state().deletes.is_empty());
    }
}

#[tokio::test]
async fn update_watcher_large_delete_batch_waits_for_destination_full_scan() {
    let root = tempfile::tempdir().unwrap();
    let config = CloudConfig {
        update_only: true,
        preserve_remote_deletes: false,
        sync_direction: CompareDirection::LocalToRemote,
        ..pair(root.path())
    };
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    synced(&mut index, &remote, root.path(), "keep", b"kept");
    let names: Vec<_> = (0..10).map(|i| format!("gone{i}")).collect();
    for name in &names {
        synced(&mut index, &remote, root.path(), name, b"original");
        std::fs::remove_file(root.path().join(name)).unwrap();
    }
    for i in 0..100 {
        index
            .files
            .insert(format!("unrelated{i}"), index.files["keep"].clone());
    }
    let prepared = work(prep(
        &config,
        &index,
        &names.iter().map(String::as_str).collect::<Vec<_>>(),
    ));
    let (run, _) = execute(&config, prepared, &mut remote, Some(REMOTE_WORK_LIMIT)).await;
    assert!(matches!(run, IncrementalRun::TooLarge(_)));
    assert!(remote.state().deletes.is_empty());
    // The provider can defer the full scan while its work is rate-limited.
    let prepared = work(prep(
        &config,
        &index,
        &names.iter().map(String::as_str).collect::<Vec<_>>(),
    ));
    let (run, saved) = execute(&config, prepared, &mut remote, None).await;
    let (result, failed) = done(run);
    assert_eq!(result.deleted, 0);
    assert!(failed.is_empty());
    assert!(remote.state().deletes.is_empty());
    assert!(result
        .errors
        .iter()
        .any(|error| error.contains("full destination scan")));
    assert_eq!(
        serde_json::to_value(&saved.files).unwrap(),
        serde_json::to_value(&index.files).unwrap()
    );
    assert_eq!(
        serde_json::to_value(&saved.cloud_receipts).unwrap(),
        serde_json::to_value(&index.cloud_receipts).unwrap()
    );
}

#[tokio::test]
async fn one_way_update_rename_does_not_replace_a_newer_destination() {
    let root = tempfile::tempdir().unwrap();
    let config = CloudConfig {
        sync_direction: CompareDirection::LocalToRemote,
        update_only: true,
        preserve_remote_deletes: false,
        ..pair(root.path())
    };
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    synced(&mut index, &remote, root.path(), "report.pdf", b"original");
    std::fs::rename(
        root.path().join("report.pdf"),
        root.path().join("final.pdf"),
    )
    .unwrap();
    remote.put(
        "/remote/final.pdf",
        b"newer from another device",
        SYNCED_AT + 1000,
    );
    let prepared = plan(
        &config,
        Some(index),
        &changes(
            root.path(),
            &["report.pdf", "final.pdf"],
            &[("report.pdf", "final.pdf")],
        ),
        EXACT,
    )
    .unwrap();
    let (run, _) = execute(&config, work(prepared), &mut remote, None).await;
    let (result, _) = done(run);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(result.uploaded, 0);
    assert!(remote.state().renames.is_empty());
    assert_eq!(
        remote.state().files["/remote/final.pdf"].0,
        b"newer from another device"
    );
    assert_eq!(
        std::fs::read(root.path().join("final.pdf")).unwrap(),
        b"original"
    );
}

/// A local delete reaches the remote only when the pair propagates deletes
/// that way, as the full sync decides it.
#[tokio::test]
async fn a_local_delete_propagates_only_when_the_pair_allows_it() {
    struct Case {
        direction: CompareDirection,
        preserve_remote_deletes: bool,
        remote_deleted: bool,
        local_restored: bool,
    }
    let cases = [
        Case {
            direction: CompareDirection::Bidirectional,
            preserve_remote_deletes: true,
            remote_deleted: true,
            local_restored: false,
        },
        Case {
            direction: CompareDirection::LocalToRemote,
            preserve_remote_deletes: true,
            remote_deleted: false,
            local_restored: false,
        },
        Case {
            direction: CompareDirection::LocalToRemote,
            preserve_remote_deletes: false,
            remote_deleted: true,
            local_restored: false,
        },
        Case {
            direction: CompareDirection::RemoteToLocal,
            preserve_remote_deletes: false,
            remote_deleted: false,
            local_restored: true,
        },
    ];
    for case in cases {
        let root = tempfile::tempdir().unwrap();
        let config = CloudConfig {
            sync_direction: case.direction,
            preserve_remote_deletes: case.preserve_remote_deletes,
            ..pair(root.path())
        };
        let mut remote = MemRemote::new();
        let mut index = empty_index(&config);
        synced(&mut index, &remote, root.path(), "a.txt", b"aaa");
        synced(&mut index, &remote, root.path(), "keep.txt", b"kkk");
        std::fs::remove_file(root.path().join("a.txt")).unwrap();

        let (run, saved) = execute(
            &config,
            work(prep(&config, &index, &["a.txt"])),
            &mut remote,
            None,
        )
        .await;
        let (result, _) = done(run);
        let label = format!(
            "{:?} preserve={}",
            case.direction, case.preserve_remote_deletes
        );
        assert!(result.errors.is_empty(), "{label}: {:?}", result.errors);
        assert_eq!(
            !remote.state().files.contains_key("/remote/a.txt"),
            case.remote_deleted,
            "{label}"
        );
        assert_eq!(
            saved.files.contains_key("a.txt"),
            !case.remote_deleted,
            "{label}"
        );
        assert_eq!(
            root.path().join("a.txt").exists(),
            case.local_restored,
            "{label}"
        );
        assert_eq!(remote.state().lists, 0, "{label}");
    }
}

#[tokio::test]
async fn a_local_change_in_a_receive_only_pair_is_not_sent() {
    let root = tempfile::tempdir().unwrap();
    let config = CloudConfig {
        sync_direction: CompareDirection::RemoteToLocal,
        ..pair(root.path())
    };
    let mut remote = MemRemote::new();
    std::fs::write(root.path().join("mine.txt"), b"local only").unwrap();
    let (run, saved) = execute(
        &config,
        work(prep(&config, &empty_index(&config), &["mine.txt"])),
        &mut remote,
        None,
    )
    .await;
    let (result, _) = done(run);
    assert_eq!(result.uploaded, 0);
    assert!(remote.state().uploads.is_empty());
    assert!(
        !saved.files.contains_key("mine.txt"),
        "a spared file gets no baseline"
    );
}

/// The exclude list, the excluded folders and `.aeroignore` leave a path out
/// exactly as the scan does: nothing is asked, sent or deleted for it.
#[test]
fn an_excluded_path_is_left_alone() {
    let root = tempfile::tempdir().unwrap();
    let config = CloudConfig {
        exclude_patterns: vec!["*.log".to_string()],
        excluded_folders: vec!["private".to_string()],
        ..pair(root.path())
    };
    std::fs::write(root.path().join(".aeroignore"), "secret/\n").unwrap();
    for dir in ["private", "secret", "open"] {
        std::fs::create_dir(root.path().join(dir)).unwrap();
    }
    for file in ["app.log", "private/x.txt", "secret/y.txt", "open/z.txt"] {
        std::fs::write(root.path().join(file), b"data").unwrap();
    }
    let index = empty_index(&config);
    for excluded in [
        "app.log",
        "private/x.txt",
        "secret/y.txt",
        "private",
        "secret",
    ] {
        assert!(settled(&prep(&config, &index, &[excluded])), "{excluded}");
    }
    let plan = work(prep(
        &config,
        &index,
        &["app.log", "private/x.txt", "secret/y.txt", "open/z.txt"],
    ));
    assert_eq!(plan.work.keys().collect::<Vec<_>>(), vec!["open/z.txt"]);
}

/// The scan does not follow links: a path through one is neither sent nor
/// read as deleted, whatever its baseline says.
#[cfg(unix)]
#[test]
fn a_path_under_a_link_is_left_alone() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("f.txt"), b"elsewhere").unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("link")).unwrap();
    let config = pair(root.path());
    let mut index = empty_index(&config);
    index.files.insert(
        "link/old.txt".to_string(),
        SyncIndexEntry {
            size: 1,
            modified: DateTime::<Utc>::from_timestamp(SYNCED_AT, 0),
            is_dir: false,
            uploaded_at: None,
        },
    );
    assert!(settled(&prep(
        &config,
        &index,
        &["link", "link/f.txt", "link/old.txt"]
    )));
}

/// A folder moved into the pair arrives as one event: its tree is read on
/// disk and sent, the remote is never listed.
#[tokio::test]
async fn a_folder_moved_in_is_walked_and_sent_without_a_listing() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    std::fs::create_dir_all(root.path().join("album/sub")).unwrap();
    for file in ["album/a.jpg", "album/b.jpg", "album/sub/c.jpg"] {
        std::fs::write(root.path().join(file), file.as_bytes()).unwrap();
    }
    let plan = work(prep(&config, &empty_index(&config), &["album"]));
    assert_eq!(plan.remote_work(), 5, "two folders and three files");
    let (run, saved) = execute(&config, plan, &mut remote, None).await;
    let (result, _) = done(run);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    let state = remote.state();
    assert_eq!(state.lists, 0);
    for file in ["album/a.jpg", "album/b.jpg", "album/sub/c.jpg"] {
        assert_eq!(state.files[&format!("/remote/{file}")].0, file.as_bytes());
        assert!(saved.files.contains_key(file));
    }
    assert!(saved.files["album/sub"].is_dir);
}

/// Row 71 review: a bulk download stages partial files in a folder beside
/// their destination (MEGAcmd, Proton). Walking a folder that arrived holds
/// those staging folders out, as the full scan and the watchers do: their
/// files are never sent as content.
#[tokio::test]
async fn a_walked_folder_never_sends_a_download_staging_folder() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    std::fs::create_dir_all(root.path().join("album")).unwrap();
    std::fs::write(root.path().join("album/a.jpg"), b"a").unwrap();
    for staging in [".aeroftp-mega-bulk-Ab12", ".aeroftp-proton-bulk-Cd34"] {
        std::fs::create_dir_all(root.path().join("album").join(staging).join("folder")).unwrap();
        std::fs::write(
            root.path()
                .join("album")
                .join(staging)
                .join("folder/partial.bin"),
            b"partial",
        )
        .unwrap();
    }
    let plan = work(prep(&config, &empty_index(&config), &["album"]));
    assert_eq!(plan.remote_work(), 2, "the folder and its one file");
    let (run, saved) = execute(&config, plan, &mut remote, None).await;
    let (result, _) = done(run);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    let state = remote.state();
    assert_eq!(
        state.files.len(),
        1,
        "{:?}",
        state.files.keys().collect::<Vec<_>>()
    );
    assert!(state.files.contains_key("/remote/album/a.jpg"));
    assert!(
        saved.files.keys().all(|k| !k.contains(".aeroftp-")),
        "{:?}",
        saved.files.keys()
    );
}

/// A rename moves the remote copy: no upload, no delete, and the baseline
/// follows it, for a file and for a folder.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn shark_review_rename_uses_the_recorded_remote_identity() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    let local_key = "cafe\u{301}.txt";
    let remote_key = "café.txt";
    synced(&mut index, &remote, root.path(), local_key, b"tracked");
    remote.state().files.remove(&format!("/remote/{local_key}"));
    remote.put(&format!("/remote/{remote_key}"), b"tracked", SYNCED_AT);
    index
        .remote_spellings
        .insert(local_key.into(), remote_key.into());
    remote.put(
        &format!("/remote/{local_key}"),
        b"independent remote twin",
        SYNCED_AT,
    );
    std::fs::rename(root.path().join(local_key), root.path().join("renamed.txt")).unwrap();
    let prepared = plan(
        &config,
        Some(index),
        &changes(
            root.path(),
            &[local_key, "renamed.txt"],
            &[(local_key, "renamed.txt")],
        ),
        EXACT,
    )
    .unwrap();
    let (run, _) = execute(&config, work(prepared), &mut remote, None).await;
    let (result, _) = done(run);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(
        remote
            .state()
            .files
            .get(&format!("/remote/{local_key}"))
            .map(|f| f.0.as_slice()),
        Some(b"independent remote twin".as_slice())
    );
    assert_eq!(
        remote
            .state()
            .files
            .get("/remote/renamed.txt")
            .map(|f| f.0.as_slice()),
        Some(b"tracked".as_slice())
    );
}

#[tokio::test]
async fn a_rename_moves_the_remote_copy_instead_of_sending_it_again() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    synced(&mut index, &remote, root.path(), "report.pdf", b"pdf");
    synced(&mut index, &remote, root.path(), "photos/one.jpg", b"1");
    synced(&mut index, &remote, root.path(), "photos/two.jpg", b"22");
    index.files.insert(
        "photos".to_string(),
        SyncIndexEntry {
            size: 0,
            modified: None,
            is_dir: true,
            uploaded_at: None,
        },
    );
    std::fs::rename(
        root.path().join("report.pdf"),
        root.path().join("final.pdf"),
    )
    .unwrap();
    std::fs::rename(root.path().join("photos"), root.path().join("pictures")).unwrap();

    let renames = [("report.pdf", "final.pdf"), ("photos", "pictures")];
    let prep = plan(
        &config,
        Some(index),
        &changes(
            root.path(),
            &["report.pdf", "final.pdf", "photos", "pictures"],
            &renames,
        ),
        EXACT,
    )
    .unwrap();
    let plan = work(prep);
    assert_eq!(plan.renames.len(), 2);
    assert!(
        plan.work.is_empty(),
        "the moved baseline settles the new paths"
    );
    let (run, saved) = execute(&config, plan, &mut remote, None).await;
    let (result, _) = done(run);
    assert!(result.errors.is_empty(), "{:?}", result.errors);

    let state = remote.state();
    assert!(state.uploads.is_empty() && state.deletes.is_empty());
    assert_eq!(state.lists, 0);
    assert_eq!(state.files["/remote/final.pdf"].0, b"pdf");
    assert_eq!(state.files["/remote/pictures/two.jpg"].0, b"22");
    assert!(!state.files.contains_key("/remote/report.pdf"));
    for key in [
        "final.pdf",
        "pictures",
        "pictures/one.jpg",
        "pictures/two.jpg",
    ] {
        assert!(saved.files.contains_key(key), "{key}");
    }
    for key in ["report.pdf", "photos", "photos/one.jpg"] {
        assert!(!saved.files.contains_key(key), "{key}");
    }
}

#[tokio::test]
async fn filen_bridge_incremental_rename_waits_before_source_stat() {
    let mut remote = MemRemote::new();
    remote.put("/remote/fresh.dat", b"ok", SYNCED_AT);
    remote
        .state()
        .unpublished
        .insert("/remote/fresh.dat".into());
    let rename = PlannedRename {
        from: "fresh.dat".into(),
        to: "renamed.dat".into(),
        is_dir: false,
        moved: Vec::new(),
        fallback: BTreeMap::new(),
    };
    let outcome = CloudService::new()
        .rename_on_remote(&mut remote, "/remote", &rename)
        .await;
    assert!(outcome.is_ok(), "{outcome:?}");
    let state = remote.state();
    assert_eq!(state.readiness_calls, ["/remote/fresh.dat"]);
    assert_eq!(
        state.renames,
        [("/remote/fresh.dat".into(), "/remote/renamed.dat".into())]
    );
    assert!(state.uploads.is_empty() && state.deletes.is_empty());
}

#[tokio::test]
async fn filen_bridge_incremental_readiness_error_preserves_source() {
    let mut remote = MemRemote::new();
    remote.put("/remote/fresh.dat", b"ok", SYNCED_AT);
    remote.state().readiness_fails = true;
    let rename = PlannedRename {
        from: "fresh.dat".into(),
        to: "renamed.dat".into(),
        is_dir: false,
        moved: Vec::new(),
        fallback: BTreeMap::new(),
    };
    let outcome = CloudService::new()
        .rename_on_remote(&mut remote, "/remote", &rename)
        .await;
    assert!(outcome.unwrap_err().contains("not published"));
    let state = remote.state();
    assert!(state.renames.is_empty());
    assert!(state.files.contains_key("/remote/fresh.dat"));
}

#[tokio::test]
async fn filen_bridge_incremental_folder_is_not_probed_as_an_object() {
    let mut remote = MemRemote::new();
    remote.state().dirs.insert("/remote/folder".into());
    remote.state().readiness_fails = true;
    let rename = PlannedRename {
        from: "folder".into(),
        to: "renamed".into(),
        is_dir: true,
        moved: Vec::new(),
        fallback: BTreeMap::new(),
    };
    let outcome = CloudService::new()
        .rename_on_remote(&mut remote, "/remote", &rename)
        .await;
    assert!(outcome.is_ok(), "{outcome:?}");
    assert!(remote.state().readiness_calls.is_empty());
}

/// What a pass between two full scans leaves out loses its green emblem, with
/// all that is in it, and what the last full scan left out keeps none.
#[test]
fn the_emblem_follows_what_a_pass_leaves_out() {
    run_with_isolated_sync_index(|| async {
        use crate::sync_badge::{set_left_out, status_for_test, track_sync_root_for_test};
        let root = tempfile::tempdir().unwrap();
        let config = CloudConfig {
            pair_id: Some(uuid::Uuid::new_v4().to_string()),
            ..pair(root.path())
        };
        let mut remote = MemRemote::new();
        {
            let mut state = remote.state();
            state.kind = Some(ProviderType::GoogleDrive);
            state.dirs.insert("/remote/album".into());
            state.twice.insert("/remote/album".into());
        }
        std::fs::create_dir(root.path().join("album")).unwrap();
        for name in ["album/new.jpg", "album/old.jpg", "single.txt"] {
            std::fs::write(root.path().join(name), name).unwrap();
        }
        track_sync_root_for_test(root.path());
        let id = config.pair_id.as_deref();
        set_left_out(id, root.path(), ["earlier"].into_iter());
        let status = |path: &str| status_for_test(&root.path().join(path));
        assert_eq!(status("album/old.jpg"), "OK", "setup");

        let index = empty_index(&config);
        let changed = ["album/new.jpg", "single.txt"];
        let (run, _) = execute(
            &config,
            work(prep(&config, &index, &changed)),
            &mut remote,
            None,
        )
        .await;
        let (result, _) = done(run);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(remote.state().uploads, ["/remote/single.txt"]);
        for path in ["album", "album/old.jpg", "earlier"] {
            assert_eq!(status(path), "IGNORE", "{path}");
        }
        assert_eq!(status(""), "NOP", "the folder around them");
        assert_eq!(status("single.txt"), "OK");
        set_left_out(id, root.path(), std::iter::empty());
        assert_eq!(status("album"), "OK", "a full scan found it whole");
    });
}

/// Requested 160, between two full scans: an edit, a deletion, a rename or a
/// new file at a path the server holds twice reaches neither copy. The path is
/// named as left out, its baseline stays for the next full scan, and the rest
/// of the pass goes on.
#[tokio::test]
async fn a_path_the_server_holds_twice_is_left_to_the_user() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    for key in ["edited.txt", "deleted.txt", "old.txt"] {
        synced(&mut index, &remote, root.path(), key, b"synced");
        remote.state().twice.insert(format!("/remote/{key}"));
    }
    {
        let mut state = remote.state();
        state.kind = Some(ProviderType::GoogleDrive);
        state.dirs.insert("/remote/album".into());
        state.twice.insert("/remote/album".into());
    }
    let before = index.clone();
    std::fs::write(root.path().join("edited.txt"), b"edited here").unwrap();
    std::fs::remove_file(root.path().join("deleted.txt")).unwrap();
    std::fs::rename(root.path().join("old.txt"), root.path().join("new.txt")).unwrap();
    std::fs::create_dir_all(root.path().join("album")).unwrap();
    std::fs::write(root.path().join("album/photo.jpg"), b"photo").unwrap();
    std::fs::write(root.path().join("single.txt"), b"single").unwrap();

    let prep = plan(
        &config,
        Some(index),
        &changes(
            root.path(),
            &[
                "edited.txt",
                "deleted.txt",
                "old.txt",
                "new.txt",
                "album/photo.jpg",
                "single.txt",
            ],
            &[("old.txt", "new.txt")],
        ),
        EXACT,
    )
    .unwrap();
    let svc = CloudService::new();
    svc.init(config.clone()).await;
    let (run, saved) = svc
        .execute_incremental(&mut remote, work(prep), None)
        .await
        .expect("the pass runs");
    // What the user has to settle keeps the folder from reading as synced.
    assert!(svc.take_pending_reconciliation());
    let (result, failed) = done(run);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert!(failed.is_empty());
    let named: Vec<&str> = result
        .skipped_details
        .iter()
        .filter(|entry| entry.left_out)
        .map(|entry| entry.path.as_str())
        .collect();
    assert_eq!(named, ["album", "deleted.txt", "edited.txt", "old.txt"]);
    let state = remote.state();
    assert_eq!(state.deletes, Vec::<String>::new());
    assert_eq!(state.renames, Vec::<(String, String)>::new());
    let mut sent = state.uploads.clone();
    sent.sort();
    assert_eq!(sent, ["/remote/new.txt", "/remote/single.txt"]);
    for key in ["edited.txt", "deleted.txt", "old.txt"] {
        let entry = |index: &SyncIndex| {
            let entry = &index.files[key];
            (entry.size, entry.modified)
        };
        assert_eq!(entry(&saved), entry(&before), "{key}");
    }
}

/// Between two full scans, a change under a folder that is a link on the
/// server does not go through it: no upload, deletion or rename there, the link
/// is named as left out, its baseline stays, and the rest of the pass goes on.
#[tokio::test]
async fn a_change_under_a_folder_link_on_the_server_stays_here() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    for key in ["linked/edited", "linked/deleted", "linked/old", "moved.txt"] {
        synced(&mut index, &remote, root.path(), key, b"synced");
    }
    {
        let mut state = remote.state();
        for link in ["/remote/linked", "/remote/alone"] {
            state.dirs.insert(link.into());
            state.links.insert(link.into());
        }
        state.dirs.insert("/remote/real".into());
    }
    let before = index.clone();
    let path = |name: &str| root.path().join(name);
    std::fs::write(path("linked/edited"), b"edited here").unwrap();
    std::fs::remove_file(path("linked/deleted")).unwrap();
    std::fs::rename(path("linked/old"), path("linked/new")).unwrap();
    std::fs::rename(path("moved.txt"), path("linked/moved.txt")).unwrap();
    std::fs::create_dir(path("alone")).unwrap();
    std::fs::create_dir(path("real")).unwrap();
    std::fs::write(path("real/sent.txt"), b"sent").unwrap();

    let prep = plan(
        &config,
        Some(index),
        &changes(
            root.path(),
            &[
                "linked/edited",
                "linked/deleted",
                "linked/old",
                "linked/new",
                "moved.txt",
                "linked/moved.txt",
                "alone",
                "real/sent.txt",
            ],
            &[
                ("linked/old", "linked/new"),
                ("moved.txt", "linked/moved.txt"),
            ],
        ),
        EXACT,
    )
    .unwrap();
    let svc = CloudService::new();
    svc.init(config.clone()).await;
    let (run, saved) = svc
        .execute_incremental(&mut remote, work(prep), None)
        .await
        .expect("the pass runs");
    // What was left out keeps the folder from being certified as synced.
    assert!(svc.take_pending_reconciliation());
    let (result, failed) = done(run);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert!(failed.is_empty());
    let named: Vec<&str> = result
        .skipped_details
        .iter()
        .filter(|entry| entry.left_out)
        .map(|entry| entry.path.as_str())
        .collect();
    assert_eq!(named, ["alone", "linked"]);
    let state = remote.state();
    assert_eq!(state.renames, Vec::<(String, String)>::new());
    assert_eq!(state.uploads, ["/remote/real/sent.txt"]);
    assert!(
        state
            .deletes
            .iter()
            .all(|p| !p.starts_with("/remote/linked/")),
        "{:?}",
        state.deletes
    );
    for key in ["linked/edited", "linked/deleted", "linked/old"] {
        assert_eq!(state.files[&format!("/remote/{key}")].0, b"synced", "{key}");
        let entry = |index: &SyncIndex| {
            let entry = &index.files[key];
            (entry.size, entry.modified)
        };
        assert_eq!(entry(&saved), entry(&before), "{key}");
    }
}

/// A remote that cannot rename gets the full sync's answer: the old copy
/// deleted, the new one sent.
#[tokio::test]
async fn a_rename_the_remote_refuses_is_synced_as_a_delete_and_an_upload() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    remote.state().refuse_rename = true;
    let mut index = empty_index(&config);
    synced(&mut index, &remote, root.path(), "old.txt", b"text");
    std::fs::rename(root.path().join("old.txt"), root.path().join("new.txt")).unwrap();

    let prep = plan(
        &config,
        Some(index),
        &changes(
            root.path(),
            &["old.txt", "new.txt"],
            &[("old.txt", "new.txt")],
        ),
        EXACT,
    )
    .unwrap();
    let (run, saved) = execute(&config, work(prep), &mut remote, None).await;
    let (result, _) = done(run);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!((result.uploaded, result.deleted), (1, 1));
    let state = remote.state();
    assert_eq!(state.files["/remote/new.txt"].0, b"text");
    assert!(!state.files.contains_key("/remote/old.txt"));
    assert!(saved.files.contains_key("new.txt") && !saved.files.contains_key("old.txt"));
}

/// Paths a refused rename leaves to sync one by one count against the pass's
/// limit: past it the pass stops with the baseline as it was, for a full scan.
#[tokio::test]
async fn a_refused_rename_past_the_limit_hands_over_to_a_full_scan() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    remote.state().refuse_rename = true;
    let mut index = empty_index(&config);
    for file in ["d/1", "d/2", "d/3"] {
        synced(&mut index, &remote, root.path(), file, b"x");
    }
    index.files.insert(
        "d".to_string(),
        SyncIndexEntry {
            size: 0,
            modified: None,
            is_dir: true,
            uploaded_at: None,
        },
    );
    std::fs::rename(root.path().join("d"), root.path().join("e")).unwrap();
    let prep = plan(
        &config,
        Some(index),
        &changes(root.path(), &["d", "e"], &[("d", "e")]),
        EXACT,
    )
    .unwrap();
    let (run, saved) = execute(&config, work(prep), &mut remote, Some(2)).await;
    assert!(matches!(run, IncrementalRun::TooLarge(_)));
    assert!(saved.files.contains_key("d/1") && !saved.files.contains_key("e/1"));
    assert!(remote.state().uploads.is_empty() && remote.state().deletes.is_empty());
}

/// A local file whose remote copy is gone reads as deleted on the remote. The
/// pass does not even look at one left as it was synced: the full scan does,
/// whose gate knows a vanished remote folder from a deleted file. One edited
/// here since holds what the remote never had, and is sent like a new file.
#[tokio::test]
async fn a_missing_remote_copy_never_deletes_the_local_file() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    synced(&mut index, &remote, root.path(), "notes.txt", b"v1");
    remote.state().files.clear();
    assert!(matches!(
        prep(&config, &index, &["notes.txt"]),
        IncrementalPrep::Settled { .. }
    ));

    std::fs::write(root.path().join("notes.txt"), b"v2, edited").unwrap();
    let (run, saved) = execute(
        &config,
        work(prep(&config, &index, &["notes.txt"])),
        &mut remote,
        None,
    )
    .await;
    let (result, _) = done(run);
    assert!(root.path().join("notes.txt").exists());
    assert_eq!((result.uploaded, result.deleted, result.skipped), (1, 0, 0));
    assert_eq!(remote.state().files["/remote/notes.txt"].0, b"v2, edited");
    assert!(saved.files.contains_key("notes.txt"));
}

/// The version changed here is already on the remote, sent by hand: nothing to
/// transfer, and it is the baseline from now on, so that a later deletion is
/// not read against the version before it.
#[tokio::test]
async fn a_version_already_on_the_remote_becomes_the_baseline() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    synced(&mut index, &remote, root.path(), "notes.txt", b"v1");
    std::fs::write(root.path().join("notes.txt"), b"version 2").unwrap();
    set_mtime(&root.path().join("notes.txt"), SYNCED_AT + 1000);
    remote.put("/remote/notes.txt", b"version 2", SYNCED_AT + 1000);
    let (run, saved) = execute(
        &config,
        work(prep(&config, &index, &["notes.txt"])),
        &mut remote,
        None,
    )
    .await;
    let (result, _) = done(run);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!((result.uploaded, result.downloaded), (0, 0));
    let entry = &saved.files["notes.txt"];
    assert_eq!(entry.size, 9);
    assert_eq!(
        entry.modified,
        DateTime::<Utc>::from_timestamp(SYNCED_AT + 1000, 0)
    );
}

/// Deleting most of a synced folder at once trips the full sync's gate: no
/// remote copy is deleted.
#[tokio::test]
async fn a_mass_local_delete_trips_the_safety_gate() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    let names: Vec<String> = (0..20).map(|i| format!("f{i:02}.txt")).collect();
    for name in &names {
        synced(&mut index, &remote, root.path(), name, b"data");
    }
    let deleted: Vec<&str> = names[..15].iter().map(String::as_str).collect();
    for name in &deleted {
        std::fs::remove_file(root.path().join(name)).unwrap();
    }
    let (run, _) = execute(
        &config,
        work(prep(&config, &index, &deleted)),
        &mut remote,
        None,
    )
    .await;
    let (result, _) = done(run);
    assert_eq!(result.deleted, 0);
    assert!(remote.state().deletes.is_empty());
    assert_eq!(remote.state().files.len(), 20);
}

/// A `stat` that fails is not an absence: nothing is deleted on its word, the
/// baseline stays, and the path is reported for a retry.
#[tokio::test]
async fn an_unreadable_remote_copy_is_an_error_not_an_absence() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    synced(&mut index, &remote, root.path(), "a.txt", b"aaa");
    std::fs::remove_file(root.path().join("a.txt")).unwrap();
    remote
        .state()
        .unreadable
        .insert("/remote/a.txt".to_string());

    let (run, saved) = execute(
        &config,
        work(prep(&config, &index, &["a.txt"])),
        &mut remote,
        None,
    )
    .await;
    let (result, failed) = done(run);
    assert_eq!(result.deleted, 0);
    assert!(remote.state().files.contains_key("/remote/a.txt"));
    assert!(saved.files.contains_key("a.txt"));
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].key, "a.txt");
}

/// Gone on both sides: the baseline entry goes too. Kept, it would read a
/// new file created later at the same path as synced, and delete it.
#[tokio::test]
async fn a_path_gone_on_both_sides_leaves_the_baseline() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    synced(&mut index, &remote, root.path(), "a.txt", b"aaa");
    std::fs::remove_file(root.path().join("a.txt")).unwrap();
    remote.state().files.clear();
    let (run, saved) = execute(
        &config,
        work(prep(&config, &index, &["a.txt"])),
        &mut remote,
        None,
    )
    .await;
    assert!(done(run).0.errors.is_empty());
    assert!(!saved.files.contains_key("a.txt"));
}

/// A KeepBoth download that fails puts the local copy back: a path left empty
/// reads as a local deletion next cycle, which a two-way sync sends to the remote.
#[test]
fn keep_both_restores_the_local_copy_when_the_download_fails() {
    with_isolated_index(async {
        let root = tempfile::tempdir().unwrap();
        let config = CloudConfig {
            conflict_strategy: ConflictStrategy::KeepBoth,
            ..pair(root.path())
        };
        let mut remote = MemRemote::new();
        let mut index = empty_index(&config);
        synced(&mut index, &remote, root.path(), "plan.txt", b"v1");
        std::fs::write(root.path().join("plan.txt"), b"local edit").unwrap();
        remote.put("/remote/plan.txt", b"remote edit!", SYNCED_AT + 500);
        remote.state().refuse_download = true;

        let (run, _) = execute(
            &config,
            work(prep(&config, &index, &["plan.txt"])),
            &mut remote,
            None,
        )
        .await;
        assert!(!done(run).0.errors.is_empty());
        assert_eq!(
            std::fs::read(root.path().join("plan.txt")).unwrap(),
            b"local edit"
        );
        let copies = std::fs::read_dir(root.path())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains("AeroCloud conflict")
            })
            .count();
        assert_eq!(copies, 0, "nothing stays under a conflict name");
    });
}

/// A file that appeared at the path while the download ran is not replaced: both
/// stay, and the error says where the copy set aside is.
#[test]
fn keep_both_keeps_an_edit_made_during_a_download_that_fails() {
    with_isolated_index(async {
        let root = tempfile::tempdir().unwrap();
        let config = CloudConfig {
            conflict_strategy: ConflictStrategy::KeepBoth,
            ..pair(root.path())
        };
        let mut remote = MemRemote::new();
        let mut index = empty_index(&config);
        synced(&mut index, &remote, root.path(), "plan.txt", b"v1");
        std::fs::write(root.path().join("plan.txt"), b"local edit").unwrap();
        remote.put("/remote/plan.txt", b"remote edit!", SYNCED_AT + 500);
        {
            let mut state = remote.state();
            state.refuse_download = true;
            state.edit_during_download = Some(root.path().join("plan.txt"));
        }

        let (run, _) = execute(
            &config,
            work(prep(&config, &index, &["plan.txt"])),
            &mut remote,
            None,
        )
        .await;
        let (result, _) = done(run);
        assert!(
            result
                .errors
                .iter()
                .any(|e| e.contains("AeroCloud conflict")),
            "{:?}",
            result.errors
        );
        assert_eq!(
            std::fs::read(root.path().join("plan.txt")).unwrap(),
            b"edited meanwhile"
        );
        let copy = std::fs::read_dir(root.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|path| path.to_string_lossy().contains("AeroCloud conflict"))
            .expect("the copy set aside stays");
        assert_eq!(std::fs::read(copy).unwrap(), b"local edit");
    });
}

/// What the folder holds after a KeepBoth: name, content and time of each file,
/// a conflict copy under the name `copy`.
fn files_with_times(root: &Path) -> BTreeMap<String, (Vec<u8>, i64)> {
    std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .map(|path| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let name = if name.contains("AeroCloud conflict") {
                "copy".into()
            } else {
                name
            };
            let time = filetime::FileTime::from_last_modification_time(&path.metadata().unwrap());
            (name, (std::fs::read(&path).unwrap(), time.unix_seconds()))
        })
        .collect()
}

/// The remote copy of a KeepBoth is downloaded but not put at the path, once
/// because the move fails and once because a file was saved there meanwhile.
/// No file of the user is replaced or shows the server's time, with and without
/// the Store's proofs.
#[test]
fn keep_both_that_cannot_place_the_download_leaves_the_files_and_their_times() {
    const LOCAL_AT: i64 = SYNCED_AT + 400;
    const SAVED_AT: i64 = SYNCED_AT + 450;
    const REMOTE_AT: i64 = SYNCED_AT + 500;
    with_isolated_index(async {
        for (store, saved_meanwhile) in [(false, false), (false, true), (true, false), (true, true)]
        {
            let case = format!("store {store}, saved meanwhile {saved_meanwhile}");
            let _proofs = store.then(StoreProofs::hold);
            let root = tempfile::tempdir().unwrap();
            let plan = root.path().join("plan.txt");
            let config = CloudConfig {
                conflict_strategy: ConflictStrategy::KeepBoth,
                ..pair(root.path())
            };
            let mut remote = MemRemote::new();
            let mut index = empty_index(&config);
            synced(&mut index, &remote, root.path(), "plan.txt", b"v1");
            std::fs::write(&plan, b"local edit").unwrap();
            set_mtime(&plan, LOCAL_AT);
            remote.put("/remote/plan.txt", b"remote edit!", REMOTE_AT);
            let mut svc = CloudService::new();
            if saved_meanwhile {
                let path = plan.clone();
                remote.state().on_download = Some(Box::new(move || {
                    std::fs::write(&path, b"saved meanwhile").unwrap();
                    set_mtime(&path, SAVED_AT);
                }));
            } else {
                svc.fail_keepboth_placement = true;
            }
            svc.init(config.clone()).await;

            let run = svc
                .perform_incremental_sync_with_provider(
                    &mut remote,
                    work(prep(&config, &index, &["plan.txt"])),
                    None,
                )
                .await
                .unwrap();
            let (result, _) = done(run);
            assert_eq!(
                remote.state().downloads,
                ["/remote/plan.txt"],
                "setup, {case}: the download ran"
            );
            assert_eq!(result.errors.len(), 1, "{case}: {:?}", result.errors);
            let local = (b"local edit".to_vec(), LOCAL_AT);
            let expected = if saved_meanwhile {
                BTreeMap::from([
                    ("copy".to_string(), local),
                    (
                        "plan.txt".to_string(),
                        (b"saved meanwhile".to_vec(), SAVED_AT),
                    ),
                ])
            } else {
                BTreeMap::from([("plan.txt".to_string(), local)])
            };
            assert_eq!(files_with_times(root.path()), expected, "{case}");
        }
    });
}

/// KeepBoth sets the local copy aside and puts the remote one at the path.
/// The baseline used to stay as it was, so the next cycle read the same
/// conflict and set aside another copy, one per cycle; the watcher's own
/// events after the download made that one every cooldown. The path now
/// settles, and the copy set aside is sent as a new file.
#[test]
fn keep_both_sets_one_copy_aside_not_one_per_cycle() {
    with_isolated_index(async {
        let root = tempfile::tempdir().unwrap();
        let config = CloudConfig {
            conflict_strategy: ConflictStrategy::KeepBoth,
            ..pair(root.path())
        };
        let mut remote = MemRemote::new();
        let mut index = empty_index(&config);
        synced(&mut index, &remote, root.path(), "plan.txt", b"v1");
        std::fs::write(root.path().join("plan.txt"), b"local edit").unwrap();
        remote.put("/remote/plan.txt", b"remote edit!", SYNCED_AT + 500);

        let (run, saved) = execute(
            &config,
            work(prep(&config, &index, &["plan.txt"])),
            &mut remote,
            None,
        )
        .await;
        let (result, _) = done(run);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(
            std::fs::read(root.path().join("plan.txt")).unwrap(),
            b"remote edit!"
        );
        let copies: Vec<String> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains("AeroCloud conflict"))
            .collect();
        assert_eq!(copies.len(), 1);

        // The watcher reports the download and the copy set aside.
        let next = work(prep(&config, &saved, &["plan.txt", copies[0].as_str()]));
        assert_eq!(
            next.work.keys().collect::<Vec<_>>(),
            vec![&copies[0]],
            "the path holds the remote copy the baseline names"
        );
        let (run, _) = execute(&config, next, &mut remote, None).await;
        let (result, _) = done(run);
        assert_eq!(result.uploaded, 1);
        let copies_now = std::fs::read_dir(root.path())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains("AeroCloud conflict")
            })
            .count();
        assert_eq!(copies_now, 1, "no second copy");
    });
}

fn rclone_overlay(inner: MemRemote) -> CryptOverlayProvider {
    let (name_key, data_key, name_tweak) =
        crate::rclone_crypt::derive_keys_with_tweak("overlay-pass", "overlay-salt").unwrap();
    let keys = OverlayKeys::Rclone(RcloneCryptKeys {
        name_key,
        data_key,
        name_tweak,
        filename_encryption: FilenameEncryption::Standard,
        off_suffix: ".bin".to_string(),
        directory_name_encryption: true,
    });
    CryptOverlayProvider::new(Box::new(inner), keys, "/remote")
}

/// The pass reaches the remote through the pair's overlay stack, so a crypt
/// overlay encrypts the names it asks about, sends and renames, exactly as
/// on the full sync's path.
#[tokio::test]
async fn a_crypt_overlay_rewrites_the_names_the_pass_reaches() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let remote = MemRemote::new();
    let mut overlay = rclone_overlay(remote.clone());
    std::fs::create_dir(root.path().join("docs")).unwrap();
    std::fs::write(root.path().join("docs/secret.txt"), b"plaintext body").unwrap();

    let (run, saved) = execute(
        &config,
        work(prep(&config, &empty_index(&config), &["docs/secret.txt"])),
        &mut overlay,
        None,
    )
    .await;
    assert!(done(run).0.errors.is_empty());
    {
        let state = remote.state();
        assert_eq!(state.files.len(), 1);
        let (wire, (bytes, _)) = state.files.iter().next().unwrap();
        assert!(wire.starts_with("/remote/"), "{wire}");
        assert!(!wire.contains("docs") && !wire.contains("secret"), "{wire}");
        assert_ne!(bytes.as_slice(), b"plaintext body");
        assert!(state.stats.iter().all(|p| !p.contains("secret")));
    }

    std::fs::rename(
        root.path().join("docs/secret.txt"),
        root.path().join("docs/renamed.txt"),
    )
    .unwrap();
    let prep = plan(
        &config,
        Some(saved),
        &changes(
            root.path(),
            &["docs/secret.txt", "docs/renamed.txt"],
            &[("docs/secret.txt", "docs/renamed.txt")],
        ),
        EXACT,
    )
    .unwrap();
    let (run, _) = execute(&config, work(prep), &mut overlay, None).await;
    assert!(done(run).0.errors.is_empty());
    {
        let state = remote.state();
        assert_eq!(state.renames.len(), 1);
        let (from, to) = &state.renames[0];
        assert!(!from.contains("secret") && !to.contains("renamed"));
        assert_ne!(from, to);
        assert_eq!(state.uploads.len(), 1, "moved, not sent again");
        assert_eq!(state.readiness_calls.as_slice(), std::slice::from_ref(from));
    }
    let moved = overlay.stat("/remote/docs/renamed.txt").await.unwrap();
    assert_eq!(moved.size, 14);
}

/// The compress overlay keeps names and sizes on the wire: the pass reads no
/// size against the baseline for it, and the upload's own event settles.
#[tokio::test]
async fn a_compress_overlay_is_read_by_time_not_by_its_wire_size() {
    let root = tempfile::tempdir().unwrap();
    let config = CloudConfig {
        compress_enabled: true,
        ..pair(root.path())
    };
    let remote = MemRemote::new();
    let mut overlay = CompressOverlayProvider::new(Box::new(remote.clone()), 3);
    std::fs::write(root.path().join("big.txt"), "a".repeat(4096)).unwrap();
    let hints = IncrementalHints {
        compare_size: false,
    };
    let first = plan(
        &config,
        Some(empty_index(&config)),
        &changes(root.path(), &["big.txt"], &[]),
        hints,
    )
    .unwrap();
    let (run, saved) = execute(&config, work(first), &mut overlay, None).await;
    assert!(done(run).0.errors.is_empty());
    let wire_len = remote.state().files["/remote/big.txt"].0.len();
    assert!(wire_len < 4096, "sent compressed under its own name");
    let again = plan(
        &config,
        Some(saved),
        &changes(root.path(), &["big.txt"], &[]),
        hints,
    )
    .unwrap();
    assert!(settled(&again));
}

#[tokio::test]
async fn filen_bridge_move_preparation_crosses_both_overlays() {
    let remote = MemRemote::new();
    let mut overlay = CompressOverlayProvider::new(Box::new(rclone_overlay(remote.clone())), 3);
    overlay
        .prepare_file_move("/remote/📦-100%.dat")
        .await
        .unwrap();
    let state = remote.state();
    assert_eq!(state.readiness_calls.len(), 1);
    let wire = &state.readiness_calls[0];
    assert!(wire.starts_with("/remote/"));
    assert!(!wire.contains("📦") && !wire.contains("100%"), "{wire}");
}

/// The provider's floor is seen through both overlays.
#[test]
fn the_full_scan_floor_is_forwarded_by_the_overlays() {
    let remote = MemRemote::new();
    assert_eq!(remote.clone().min_full_scan_interval(), None);
    remote.state().floor = Some(Duration::from_secs(3600));
    let compress = CompressOverlayProvider::new(Box::new(remote.clone()), 3);
    assert_eq!(
        compress.min_full_scan_interval(),
        Some(Duration::from_secs(3600))
    );
    let crypt = rclone_overlay(remote.clone());
    assert_eq!(
        crypt.min_full_scan_interval(),
        Some(Duration::from_secs(3600))
    );
    let stacked = CompressOverlayProvider::new(Box::new(rclone_overlay(remote)), 3);
    assert_eq!(
        ProviderScanTraits::of(&stacked).min_full_scan_interval,
        Some(Duration::from_secs(3600))
    );
}

#[test]
fn what_only_a_full_scan_can_answer() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    std::fs::write(root.path().join("a.txt"), b"a").unwrap();
    let paths = changes(root.path(), &["a.txt"], &[]);

    let no_baseline = plan(&config, None, &paths, EXACT).unwrap();
    assert!(matches!(no_baseline, IncrementalPrep::FullScanOnly(_)));

    let mut migrated = empty_index(&config);
    migrated.unverified_keys.insert("a.txt".to_string());
    assert!(matches!(
        plan(&config, Some(migrated), &paths, EXACT).unwrap(),
        IncrementalPrep::FullScanOnly(_)
    ));

    std::fs::write(root.path().join(".aeroignore"), "*.bak\n").unwrap();
    let rules = plan(
        &config,
        Some(empty_index(&config)),
        &changes(root.path(), &[".aeroignore", "a.txt"], &[]),
        EXACT,
    )
    .unwrap();
    assert!(matches!(
        rules,
        IncrementalPrep::Work {
            full_scan_wanted: Some(_),
            ..
        }
    ));

    // A tree larger than the pass reads on disk.
    std::fs::create_dir(root.path().join("tree")).unwrap();
    for i in 0..=LOCAL_EXPANSION_LIMIT {
        std::fs::write(root.path().join(format!("tree/{i}")), b"x").unwrap();
    }
    assert!(matches!(
        plan(
            &config,
            Some(empty_index(&config)),
            &changes(root.path(), &["tree"], &[]),
            EXACT
        )
        .unwrap(),
        IncrementalPrep::FullScanOnly(_)
    ));

    let gone = pair(&root.path().join("missing"));
    assert!(plan(&gone, Some(empty_index(&gone)), &paths, EXACT).is_err());
}

/// A provider that forwards every call to `inner` and counts the listings.
struct CountingLists {
    inner: Box<dyn StorageProvider>,
    lists: Arc<Mutex<usize>>,
}

#[async_trait::async_trait]
impl StorageProvider for CountingLists {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn provider_type(&self) -> ProviderType {
        self.inner.provider_type()
    }
    fn display_name(&self) -> String {
        self.inner.display_name()
    }
    fn mtime_precision(&self) -> Option<Duration> {
        self.inner.mtime_precision()
    }
    fn reports_exact_size(&self) -> bool {
        self.inner.reports_exact_size()
    }
    fn listing_is_authoritative(&self) -> bool {
        self.inner.listing_is_authoritative()
    }
    fn min_full_scan_interval(&self) -> Option<Duration> {
        self.inner.min_full_scan_interval()
    }
    fn manages_upload_retries(&self) -> bool {
        self.inner.manages_upload_retries()
    }
    async fn connect(&mut self) -> Result<(), ProviderError> {
        self.inner.connect().await
    }
    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.inner.disconnect().await
    }
    fn is_connected(&self) -> bool {
        self.inner.is_connected()
    }
    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        *self.lists.lock().unwrap() += 1;
        self.inner.list(path).await
    }
    async fn pwd(&mut self) -> Result<String, ProviderError> {
        self.inner.pwd().await
    }
    async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
        self.inner.cd(path).await
    }
    async fn cd_up(&mut self) -> Result<(), ProviderError> {
        self.inner.cd_up().await
    }
    async fn download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        self.inner.download(remote_path, local_path, progress).await
    }
    async fn download_to_bytes(&mut self, remote_path: &str) -> Result<Vec<u8>, ProviderError> {
        self.inner.download_to_bytes(remote_path).await
    }
    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        self.inner.upload(local_path, remote_path, progress).await
    }
    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        self.inner.mkdir(path).await
    }
    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        self.inner.delete(path).await
    }
    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        self.inner.rmdir(path).await
    }
    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        self.inner.rmdir_recursive(path).await
    }
    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        self.inner.rename(from, to).await
    }
    async fn prepare_file_move(&mut self, path: &str) -> Result<(), ProviderError> {
        self.inner.prepare_file_move(path).await
    }
    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        self.inner.stat(path).await
    }
    async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
        self.inner.size(path).await
    }
    async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
        self.inner.exists(path).await
    }
    async fn keep_alive(&mut self) -> Result<(), ProviderError> {
        self.inner.keep_alive().await
    }
    async fn server_info(&mut self) -> Result<String, ProviderError> {
        self.inner.server_info().await
    }
}

/// Live: an incremental pass against a real saved profile, through the
/// pair's real overlay stack. A full sync sets the baseline in a fresh
/// remote test folder, then a new file, an edit, a rename and a delete are
/// synced by the incremental pass, which must list nothing. The remote
/// folder and the baseline are removed at the end, on failure too.
///
/// `AEROFTP_LIVE_AEROCLOUD_PROFILES` names the profiles (comma separated).
/// Reads the vault the binary reads: the release one with
/// `cargo test --config 'profile.test.package.aeroftp.debug-assertions=false'
/// --lib live_incremental_pass -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "live: writes and removes a test folder on each named saved profile"]
async fn live_incremental_pass_on_saved_profiles() {
    use crate::credential_store::CredentialStore;

    let Ok(names) = std::env::var("AEROFTP_LIVE_AEROCLOUD_PROFILES") else {
        eprintln!("AEROFTP_LIVE_AEROCLOUD_PROFILES is not set: nothing to check");
        return;
    };
    assert_eq!(CredentialStore::init().expect("open the vault"), "OK");
    let store = CredentialStore::from_cache().expect("the vault is open");
    let profiles = crate::user_partitions::mcp_list_active_server_profiles(&store)
        .expect("list the saved profiles");
    let mut failures = Vec::new();
    for name in names.split(',').map(str::trim).filter(|n| !n.is_empty()) {
        let profile = profiles
            .iter()
            .find(|p| p.get("name").and_then(|v| v.as_str()) == Some(name))
            .unwrap_or_else(|| panic!("no saved profile named {name}"));
        let base = profile
            .get("aeroCryptOverlay")
            .filter(|o| o.get("enabled").and_then(|v| v.as_bool()) == Some(true))
            .and_then(|o| o.get("remoteScope"))
            .or_else(|| profile.get("initialPath"))
            .and_then(|v| v.as_str())
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .unwrap_or_default();
        let stamp = Utc::now().format("%Y%m%d-%H%M%S");
        let local = tempfile::tempdir().unwrap();
        let config = CloudConfig {
            enabled: true,
            server_profile: name.to_string(),
            server_profile_id: profile
                .get("id")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            protocol_type: profile
                .get("protocol")
                .and_then(|v| v.as_str())
                .unwrap_or("ftp")
                .to_string(),
            connection_params: serde_json::json!({}),
            local_folder: local.path().to_path_buf(),
            remote_folder: format!("{base}/aerocloud-incremental-live-{stamp}"),
            exclude_patterns: Vec::new(),
            sync_direction: CompareDirection::Bidirectional,
            ..CloudConfig::default()
        };
        let outcome = live_round(&config, &store).await;
        // Clean up whatever the round left, whatever its outcome.
        if let Ok(mut provider) = open_aerocloud_provider(&config, Some(&store)).await {
            if let Err(e) = provider.rmdir_recursive(&config.remote_folder).await {
                eprintln!("{name}: could not remove {}: {e}", config.remote_folder);
            }
            let _ = provider.disconnect().await;
        }
        crate::sync::remove_sync_index(
            &config.local_folder.to_string_lossy(),
            &config.remote_folder,
        );
        match outcome {
            Ok(summary) => eprintln!("OK    {name}: {summary}"),
            Err(e) => {
                eprintln!("FAIL  {name}: {e}");
                failures.push(format!("{name}: {e}"));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

async fn live_round(
    config: &CloudConfig,
    store: &crate::credential_store::CredentialStore,
) -> Result<String, String> {
    let root = config.local_folder.clone();
    std::fs::create_dir(root.join("dir")).unwrap();
    std::fs::write(root.join("edit.txt"), b"first version").unwrap();
    std::fs::write(root.join("keep.txt"), b"renamed later").unwrap();
    std::fs::write(root.join("dir/gone.txt"), b"deleted later").unwrap();

    // The baseline: a full sync, as the scheduler runs it.
    let full = crate::cloud_service::run_pair_full_cycle(config.clone(), Some(store), None, None)
        .await
        .map_err(|e| e.message)?;
    if !full.result.errors.is_empty() {
        return Err(format!("full sync: {:?}", full.result.errors));
    }

    // Local changes, as the watcher reports them. A second passes so a
    // same-size edit moves the time.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    std::fs::write(root.join("new.txt"), b"brand new").unwrap();
    std::fs::write(root.join("edit.txt"), b"second version, longer").unwrap();
    std::fs::rename(root.join("keep.txt"), root.join("kept.txt")).unwrap();
    std::fs::remove_file(root.join("dir/gone.txt")).unwrap();
    let changes = changes(
        &root,
        &[
            "new.txt",
            "edit.txt",
            "keep.txt",
            "kept.txt",
            "dir/gone.txt",
        ],
        &[("keep.txt", "kept.txt")],
    );
    let traits = full.traits.expect("the full sync connected");
    let hints = IncrementalHints {
        compare_size: traits.exact_sizes,
    };
    let plan = match prepare_incremental(config, &changes, hints)? {
        IncrementalPrep::Work { plan, .. } => plan,
        IncrementalPrep::Settled { .. } => return Err("every change settled locally".into()),
        IncrementalPrep::FullScanOnly(reason) => return Err(format!("full scan only: {reason}")),
    };
    let planned = format!(
        "{} path(s) and {} rename(s) for the remote",
        plan.work.len(),
        plan.renames.len()
    );

    let lists = Arc::new(Mutex::new(0usize));
    let mut provider = CountingLists {
        inner: open_aerocloud_provider(config, Some(store)).await?,
        lists: lists.clone(),
    };
    let svc = CloudService::new();
    svc.init(config.clone()).await;
    let run = svc
        .perform_incremental_sync_with_provider(&mut provider, plan, None)
        .await?;
    let (result, failed) = match run {
        IncrementalRun::Done(result, failed) => (result, failed),
        IncrementalRun::TooLarge(_) => return Err("the pass stopped at its limit".into()),
    };
    let listed_during_pass = *lists.lock().unwrap();
    if !result.errors.is_empty() || !failed.is_empty() {
        return Err(format!("incremental pass: {:?}", result.errors));
    }
    if listed_during_pass != 0 {
        return Err(format!("the pass listed {listed_during_pass} folder(s)"));
    }

    // What the remote holds now, read by a listing after the measured pass.
    let mut seen = BTreeMap::new();
    for folder in [
        config.remote_folder.clone(),
        format!("{}/dir", config.remote_folder),
    ] {
        for entry in provider
            .inner
            .list(&folder)
            .await
            .map_err(|e| e.to_string())?
        {
            if !entry.is_dir {
                let key = format!("{}/{}", folder, entry.name);
                seen.insert(key, entry.size);
            }
        }
    }
    let _ = provider.disconnect().await;
    let at = |key: &str| format!("{}/{key}", config.remote_folder);
    for (key, len) in [("new.txt", 9u64), ("edit.txt", 22), ("kept.txt", 13)] {
        match seen.get(&at(key)) {
            Some(size) if !traits.exact_sizes || *size == len => {}
            other => {
                return Err(format!(
                    "{key}: expected {len} bytes, the remote has {other:?}"
                ))
            }
        }
    }
    for key in ["keep.txt", "dir/gone.txt"] {
        if seen.contains_key(&at(key)) {
            return Err(format!("{key} is still on the remote"));
        }
    }
    Ok(format!(
        "{planned}; uploaded {}, deleted {}, 0 listings during the pass",
        result.uploaded, result.deleted
    ))
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_new_unicode_parent_twin_does_not_borrow_the_existing_directory() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    synced(
        &mut index,
        &remote,
        root.path(),
        "café/old.txt",
        b"original",
    );
    remote.put("/remote/café/new.txt", b"remote independent", SYNCED_AT);
    let new = "cafe\u{301}/new.txt";
    std::fs::create_dir_all(root.path().join("cafe\u{301}")).unwrap();
    std::fs::write(root.path().join(new), b"new sibling bytes").unwrap();
    let (run, _) = execute(
        &config,
        work(prep(&config, &index, &[new])),
        &mut remote,
        None,
    )
    .await;
    let (result, _) = done(run);
    assert_eq!(result.skipped, 1);
    assert_eq!(result.uploaded, 0);
    assert_eq!(
        remote.state().files["/remote/café/new.txt"].0,
        b"remote independent"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_new_twin_of_a_mapped_implicit_parent_waits_for_the_full_scan() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    let tracked = "cafe\u{301}/old.txt";
    synced(&mut index, &remote, root.path(), tracked, b"original");
    remote.state().files.remove(&format!("/remote/{tracked}"));
    remote.put("/remote/café/old.txt", b"original", SYNCED_AT);
    index
        .remote_spellings
        .insert(tracked.into(), "café/old.txt".into());
    remote.put("/remote/café/new.txt", b"remote independent", SYNCED_AT);
    std::fs::create_dir_all(root.path().join("café")).unwrap();
    std::fs::write(root.path().join("café/new.txt"), b"new sibling bytes").unwrap();
    let (run, _) = execute(
        &config,
        work(prep(&config, &index, &["café/new.txt"])),
        &mut remote,
        None,
    )
    .await;
    let (result, _) = done(run);
    assert_eq!(result.skipped, 1);
    assert!(result.skipped_details[0].deferred);
    assert_eq!(result.uploaded, 0);
    assert_eq!(
        remote.state().files["/remote/café/new.txt"].0,
        b"remote independent"
    );
}

/// CodeRabbit 4580537989: AeroCloud's full and incremental index constructors
/// carry the loaded `read_seq` until `save_sync_index`. When a GUI sync
/// deletes and retires a path after AeroCloud loaded its baseline, the later
/// AeroCloud save is refused and does not restore the retired baseline.
// `XDG_CONFIG_HOME` moves the data root on Linux only, as for the other
// sync-index tests that set it; elsewhere the index would land in the real
// configuration folder.
#[cfg(target_os = "linux")]
#[test]
fn an_aerocloud_save_after_a_gui_sync_retires_a_path_is_refused() {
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
                for incremental in [false, true] {
                    let root = tempfile::tempdir().unwrap();
                    let config = pair(root.path());
                    let local_str = config.local_folder.to_string_lossy().to_string();
                    let mut remote = MemRemote::new();
                    let mut initial = empty_index(&config);
                    synced(&mut initial, &remote, root.path(), "kept.txt", b"v1");
                    synced(&mut initial, &remote, root.path(), "retired.txt", b"gone");
                    crate::sync::save_sync_index(&initial).unwrap();

                    let svc = CloudService::new();
                    svc.init(config.clone()).await;

                    if !incremental {
                        let plan = svc
                            .build_sync_plan_with_provider(&mut remote, &config, true)
                            .await
                            .unwrap();
                        assert!(
                            plan.index.as_ref().and_then(|i| i.read_seq).is_some(),
                            "full plan loaded read_seq"
                        );
                        let tokens = crate::sync::begin_sync_intents(
                            &local_str,
                            &config.remote_folder,
                            &["retired.txt".to_string()],
                        )
                        .unwrap();
                        let mut gui_index = initial.clone();
                        gui_index.files.remove("retired.txt");
                        crate::sync::save_sync_index_with_intents(&gui_index, &tokens).unwrap();

                        let mut clean = super::super::SyncOperationResult {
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
                        svc.save_post_sync_index(&plan, &mut clean, &config);
                    } else {
                        std::fs::write(root.path().join("kept.txt"), b"v2").unwrap();
                        set_mtime(&root.path().join("kept.txt"), SYNCED_AT + 10);
                        let plan = work(
                            prepare_incremental(
                                &config,
                                &changes(root.path(), &["kept.txt"], &[]),
                                EXACT,
                            )
                            .unwrap(),
                        );
                        assert!(
                            plan.index.read_seq.is_some(),
                            "incremental plan loaded read_seq"
                        );
                        let tokens = crate::sync::begin_sync_intents(
                            &local_str,
                            &config.remote_folder,
                            &["retired.txt".to_string()],
                        )
                        .unwrap();
                        let mut gui_index = initial.clone();
                        gui_index.files.remove("retired.txt");
                        crate::sync::save_sync_index_with_intents(&gui_index, &tokens).unwrap();

                        let (_, saved) = execute(&config, plan, &mut remote, None).await;
                        let refused = crate::sync::save_sync_index(&saved);
                        assert!(
                            matches!(&refused, Err(msg) if msg.contains("compare again")),
                            "incremental stale save must fail: {refused:?}"
                        );
                    }

                    let stored = crate::sync::load_sync_index(&local_str, &config.remote_folder)
                        .unwrap()
                        .unwrap();
                    assert!(
                        !stored.files.contains_key("retired.txt"),
                        "incremental={incremental}: stale AeroCloud save restored retired.txt"
                    );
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

/// Regression: every `.aeroignore` observation (`None`, `Some("")`, and
/// `Some(text)`) recorded via `CloudService::record_aeroignore_raw` is retained
/// verbatim by `take_cycle_aeroignore_raws`, and all 5 planning/execution/disk
/// combinations for `exclude_patterns = ["secret.txt"]` produce the expected
/// packaged badge disposition. Also verifies incremental verified-path tracking.
#[test]
fn record_aeroignore_raw_preserves_absent_and_empty_snapshots() {
    let _store = StoreProofs::hold();
    use crate::cloud_filter_packaged_policy::{
        combine_packaged_tree_sync_dispositions_iter, evaluate_packaged_tree_sync_disposition,
        PackagedTreeSyncDisposition::{Include, Skip},
    };

    let exclude_patterns = vec!["secret.txt".to_string()];
    let cases = [
        (
            "none_then_negated",
            None,
            Some("!secret.txt\n"),
            Some("!secret.txt\n"),
            Skip,
        ),
        (
            "empty_then_negated",
            Some(""),
            Some("!secret.txt\n"),
            Some("!secret.txt\n"),
            Skip,
        ),
        ("ignored_then_none", Some("secret.txt\n"), None, None, Skip),
        (
            "negated_then_none_then_negated",
            Some("!secret.txt\n"),
            None,
            Some("!secret.txt\n"),
            Skip,
        ),
        (
            "negated_throughout",
            Some("!secret.txt\n"),
            Some("!secret.txt\n"),
            Some("!secret.txt\n"),
            Include,
        ),
    ];

    for (label, plan_raw, exec_raw, disk_raw, expected_secret) in cases {
        let svc = CloudService::new();
        svc.record_aeroignore_raw(plan_raw.map(str::to_string));
        svc.record_aeroignore_raw(exec_raw.map(str::to_string));
        let retained = svc.take_cycle_aeroignore_raws();

        // Both distinct planning and execution states must be retained verbatim.
        assert!(
            retained.contains(&plan_raw.map(str::to_string)),
            "case={label}: planning snapshot lost from {retained:?}"
        );
        assert!(
            retained.contains(&exec_raw.map(str::to_string)),
            "case={label}: execution snapshot lost from {retained:?}"
        );

        let secret_disp = combine_packaged_tree_sync_dispositions_iter(
            retained
                .iter()
                .map(|r| r.as_deref())
                .chain(std::iter::once(disk_raw))
                .map(|raw| {
                    evaluate_packaged_tree_sync_disposition(
                        "secret.txt",
                        false,
                        &[],
                        &exclude_patterns,
                        raw,
                    )
                    .unwrap()
                }),
        );
        assert_eq!(secret_disp, expected_secret, "case={label}");

        let report_disp = combine_packaged_tree_sync_dispositions_iter(
            retained
                .iter()
                .map(|r| r.as_deref())
                .chain(std::iter::once(disk_raw))
                .map(|raw| {
                    evaluate_packaged_tree_sync_disposition(
                        "report.txt",
                        false,
                        &[],
                        &exclude_patterns,
                        raw,
                    )
                    .unwrap()
                }),
        );
        assert_eq!(report_disp, Include, "report.txt case={label}");
    }

    // Verified entry recording deduplicates linearly in O(1) average time,
    // preserves insertion order and case sensitivity, and ignores empty paths.
    let svc = CloudService::new();
    let sample_proof = crate::cloud_filter_packaged_policy::VerifiedLocalProof {
        size: 10,
        modified_nanos: Some(1_000),
        volume_serial: Some(1),
        file_index: Some(1),
        usn: Some(10),
        content_sha256: None,
        change_time: None,
    };
    let make_entry = |p: String| crate::cloud_filter_packaged_policy::VerifiedLocalEntry {
        relative_path: p,
        is_dir: false,
        proof: sample_proof,
    };
    svc.record_verified_entry(make_entry(String::new()));
    svc.record_verified_entry(make_entry("Report.txt".to_string()));
    svc.record_verified_entry(make_entry("report.txt".to_string()));
    svc.record_verified_entry(make_entry("Report.txt".to_string()));
    for i in 0..2000 {
        svc.record_verified_entry(make_entry(format!("dir/file_{i}.txt")));
    }
    for i in 0..2000 {
        svc.record_verified_entry(make_entry(format!("dir/file_{i}.txt")));
    }
    let taken = svc.take_cycle_verified_entries();
    assert_eq!(taken.len(), 2002);
    assert_eq!(taken[0].relative_path, "Report.txt");
    assert_eq!(taken[1].relative_path, "report.txt");
    assert_eq!(taken[2].relative_path, "dir/file_0.txt");
    assert_eq!(taken[2001].relative_path, "dir/file_1999.txt");
}

/// P1-2 Round 6 regression: a remote directory rename moves the remote folder
/// without verifying each descendant's existence or content, so baseline-derived
/// descendants MUST NOT enter `verified_paths` (even when one remote file was
/// deleted externally), local files remain intact, and pending reconciliation
/// is flagged.
#[tokio::test]
async fn directory_rename_does_not_certify_missing_remote_descendant() {
    let _store = StoreProofs::hold();
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    synced(&mut index, &remote, root.path(), "photos/a.jpg", b"aaa");
    synced(&mut index, &remote, root.path(), "photos/b.jpg", b"bbb");
    index.files.insert(
        "photos".to_string(),
        SyncIndexEntry {
            size: 0,
            modified: None,
            is_dir: true,
            uploaded_at: None,
        },
    );

    // Delete ONLY the remote copy of a.jpg before renaming locally.
    remote.state().files.remove("/remote/photos/a.jpg");
    std::fs::rename(root.path().join("photos"), root.path().join("pictures")).unwrap();

    let prep = plan(
        &config,
        Some(index),
        &changes(
            root.path(),
            &["photos", "pictures"],
            &[("photos", "pictures")],
        ),
        EXACT,
    )
    .unwrap();
    let plan = work(prep);
    let svc = CloudService::new();
    svc.init(config.clone()).await;
    let (run, _) = svc
        .execute_incremental(&mut remote, plan, None)
        .await
        .expect("incremental pass runs");
    let (result, _) = done(run);
    assert!(result.errors.is_empty(), "{:?}", result.errors);

    // Remote directory rename succeeded.
    let state = remote.state();
    assert_eq!(state.files["/remote/pictures/b.jpg"].0, b"bbb");
    assert!(!state.files.contains_key("/remote/photos/b.jpg"));

    // Baseline-derived descendants must NOT be certified as verified.
    let verified = svc.take_cycle_verified_entries();
    assert!(
        !verified.iter().any(|e| e.relative_path == "pictures/a.jpg"),
        "missing remote descendant pictures/a.jpg must not be in verified_entries: {verified:?}"
    );
    assert!(
        !verified
            .iter()
            .any(|e| e.relative_path == "pictures/b.jpg" || e.relative_path == "pictures"),
        "unverified directory rename paths must not be in verified_entries: {verified:?}"
    );
    assert!(
        svc.take_pending_reconciliation(),
        "unverified remote rename must flag pending reconciliation"
    );

    // Local copies remain completely intact.
    assert_eq!(
        std::fs::read(root.path().join("pictures/a.jpg")).unwrap(),
        b"aaa"
    );
    assert_eq!(
        std::fs::read(root.path().join("pictures/b.jpg")).unwrap(),
        b"bbb"
    );
}

/// P1-2 Round 6 regression: same directory rename scenario when the remote
/// descendant was modified externally instead of deleted.
#[tokio::test]
async fn directory_rename_does_not_certify_modified_remote_descendant() {
    let _store = StoreProofs::hold();
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    synced(&mut index, &remote, root.path(), "photos/a.jpg", b"local-a");
    synced(&mut index, &remote, root.path(), "photos/b.jpg", b"local-b");
    index.files.insert(
        "photos".to_string(),
        SyncIndexEntry {
            size: 0,
            modified: None,
            is_dir: true,
            uploaded_at: None,
        },
    );

    // Modify ONLY the remote copy of a.jpg before renaming locally.
    if let Some(entry) = remote.state().files.get_mut("/remote/photos/a.jpg") {
        entry.0 = b"remote-modified-content".to_vec();
    }
    std::fs::rename(root.path().join("photos"), root.path().join("pictures")).unwrap();

    let prep = plan(
        &config,
        Some(index),
        &changes(
            root.path(),
            &["photos", "pictures"],
            &[("photos", "pictures")],
        ),
        EXACT,
    )
    .unwrap();
    let plan = work(prep);
    let svc = CloudService::new();
    svc.init(config.clone()).await;
    let (run, _) = svc
        .execute_incremental(&mut remote, plan, None)
        .await
        .expect("incremental pass runs");
    let (result, _) = done(run);
    assert!(result.errors.is_empty(), "{:?}", result.errors);

    // Remote directory rename succeeded.
    let state = remote.state();
    assert_eq!(
        state.files["/remote/pictures/a.jpg"].0,
        b"remote-modified-content"
    );

    // Modified remote descendant must NOT be certified as verified.
    let verified = svc.take_cycle_verified_entries();
    assert!(
        !verified.iter().any(|e| e.relative_path == "pictures/a.jpg"),
        "modified remote descendant pictures/a.jpg must not be in verified_entries: {verified:?}"
    );
    assert!(svc.take_pending_reconciliation());

    // Local copies remain completely intact.
    assert_eq!(
        std::fs::read(root.path().join("pictures/a.jpg")).unwrap(),
        b"local-a"
    );
    assert_eq!(
        std::fs::read(root.path().join("pictures/b.jpg")).unwrap(),
        b"local-b"
    );
}

/// P2 Round 7 regression: when `project_checked()` returns `None` for an
/// ambiguous/occupied remote spelling, no transfer occurs, the path does NOT
/// enter `verified_paths`, pending reconciliation IS flagged (driving
/// `RootBadgeOutcome::Pending` and a full-scan request on packaged builds),
/// and both local and remote copies remain intact.
#[tokio::test]
async fn ambiguous_remote_spelling_defers_to_pending_without_certifying_path() {
    let _store = StoreProofs::hold();
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    let tracked = "cafe\u{301}/old.txt";
    synced(&mut index, &remote, root.path(), tracked, b"original");
    remote.state().files.remove(&format!("/remote/{tracked}"));
    remote.put("/remote/café/old.txt", b"original", SYNCED_AT);
    index
        .remote_spellings
        .insert(tracked.into(), "café/old.txt".into());
    remote.put("/remote/café/new.txt", b"remote independent", SYNCED_AT);
    std::fs::create_dir_all(root.path().join("café")).unwrap();
    std::fs::write(root.path().join("café/new.txt"), b"new sibling bytes").unwrap();

    let svc = CloudService::new();
    svc.init(config.clone()).await;
    let (run, _) = svc
        .execute_incremental(
            &mut remote,
            work(prep(&config, &index, &["café/new.txt"])),
            None,
        )
        .await
        .expect("incremental pass runs");
    let (result, _) = done(run);

    assert_eq!(result.uploaded, 0);
    assert_eq!(result.skipped, 1);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert!(
        svc.take_cycle_verified_entries().is_empty(),
        "ambiguous deferred path must not be certified in verified_entries"
    );
    assert!(
        svc.take_pending_reconciliation(),
        "ambiguous deferred path must flag pending reconciliation"
    );
    assert_eq!(
        remote.state().files["/remote/café/new.txt"].0,
        b"remote independent"
    );
    assert_eq!(
        std::fs::read(root.path().join("café/new.txt")).unwrap(),
        b"new sibling bytes"
    );
}

/// Group 7 regression: an incremental pass comparing an equal local and remote
/// file whose baseline is stale (zero transfers) MUST capture the verified
/// entry with its real local spelling and observed version proof before
/// `classify_with_summary` filters identical rows out of `differences`.
#[tokio::test]
async fn incremental_identical_file_with_older_baseline_records_verified_proof() {
    let _store = StoreProofs::hold();
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let mut remote = MemRemote::new();
    let mut index = empty_index(&config);
    // Baseline holds an older size so the incremental planner treats the file
    // as changed locally, while disk and remote already match identically.
    let report_path = root.path().join("report.txt");
    std::fs::write(&report_path, b"same-bytes").unwrap();
    set_mtime(&report_path, SYNCED_AT);
    remote.put("/remote/report.txt", b"same-bytes", SYNCED_AT);
    index.files.insert(
        "report.txt".to_string(),
        SyncIndexEntry {
            size: 1,
            modified: DateTime::<Utc>::from_timestamp(SYNCED_AT - 100, 0),
            is_dir: false,
            uploaded_at: None,
        },
    );

    let svc = CloudService::new();
    svc.init(config.clone()).await;
    let (run, _) = svc
        .execute_incremental(
            &mut remote,
            work(prep(&config, &index, &["report.txt"])),
            None,
        )
        .await
        .expect("incremental pass runs");
    let (result, _) = done(run);
    assert_eq!(result.uploaded, 0);
    assert_eq!(result.downloaded, 0);
    assert!(result.errors.is_empty(), "{:?}", result.errors);

    let verified = svc.take_cycle_verified_entries();
    let entry = verified
        .iter()
        .find(|e| e.relative_path == "report.txt")
        .expect("identical non-dir file must be recorded with proof");
    assert!(!entry.is_dir);
    assert_eq!(entry.proof.size, b"same-bytes".len() as u64);
    assert!(!svc.take_pending_reconciliation());
}

/// [`with_isolated_index`] for a body given as a closure.
fn run_with_isolated_sync_index<F, Fut>(f: F)
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    with_isolated_index(async move { f().await });
}

/// The full syncs of these tests save their index in a folder of their own,
/// never in the one of the user who runs them.
#[test]
fn the_index_of_an_isolated_test_is_in_a_temporary_folder() {
    run_with_isolated_sync_index(|| async {
        let index = crate::sync::sync_index_dir().unwrap();
        assert!(index.starts_with(std::env::temp_dir()), "{index:?}");
    });
}

/// Group 6 regression: a rejected remote `mkdir` on an empty local directory
/// MUST fail (and NOT certify the directory) when the remote directory does
/// not exist OR when a same-name remote file exists, on BOTH incremental and
/// full scans; and succeeds ONLY when an authoritative check confirms the
/// exact remote path is already a directory.
#[test]
fn failed_mkdir_only_succeeds_when_remote_directory_is_authoritatively_confirmed() {
    let _store = StoreProofs::hold();
    run_with_isolated_sync_index(|| async {
        struct DenyMkdirRemote {
            inner: MemRemote,
            create_conflicting_file_on_mkdir: bool,
            /// A folder the server names in the listing of its parent only,
            /// with this name: `stat` does not know it.
            only_listed: Option<&'static str>,
            /// The server has no folders at all.
            no_folders: bool,
        }
        #[async_trait::async_trait]
        impl StorageProvider for DenyMkdirRemote {
            fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
                self
            }
            fn provider_type(&self) -> ProviderType {
                self.inner.provider_type()
            }
            fn display_name(&self) -> String {
                "deny-mkdir".to_string()
            }
            fn is_connected(&self) -> bool {
                true
            }
            async fn connect(&mut self) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn disconnect(&mut self) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn pwd(&mut self) -> Result<String, ProviderError> {
                Ok("/remote".into())
            }
            async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
                self.inner.cd(path).await
            }
            async fn cd_up(&mut self) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
                let mut entries = self.inner.list(path).await?;
                if let Some(name) = self.only_listed {
                    entries.push(RemoteEntry::directory(
                        name.to_string(),
                        format!("{path}/{name}"),
                    ));
                }
                Ok(entries)
            }
            async fn download(
                &mut self,
                r: &str,
                l: &str,
                p: Option<Box<dyn Fn(u64, u64) + Send>>,
            ) -> Result<(), ProviderError> {
                self.inner.download(r, l, p).await
            }
            async fn download_to_bytes(&mut self, r: &str) -> Result<Vec<u8>, ProviderError> {
                self.inner.download_to_bytes(r).await
            }
            async fn upload(
                &mut self,
                l: &str,
                r: &str,
                p: Option<Box<dyn Fn(u64, u64) + Send>>,
            ) -> Result<(), ProviderError> {
                self.inner.upload(l, r, p).await
            }
            async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
                if self.create_conflicting_file_on_mkdir {
                    self.inner.put(path, b"file-not-dir", SYNCED_AT);
                }
                if self.no_folders {
                    return Err(ProviderError::NotSupported("no folders here".to_string()));
                }
                Err(ProviderError::PermissionDenied(format!(
                    "mkdir denied for {path}"
                )))
            }
            async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
                self.inner.delete(path).await
            }
            async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
                self.inner.rmdir(path).await
            }
            async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
                self.inner.rmdir_recursive(path).await
            }
            async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
                self.inner.rename(from, to).await
            }
            async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
                self.inner.stat(path).await
            }
            async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
                self.inner.size(path).await
            }
            async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
                self.inner.exists(path).await
            }
            async fn keep_alive(&mut self) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn server_info(&mut self) -> Result<String, ProviderError> {
                Ok("deny-mkdir".into())
            }
            fn transfer_optimization_hints(&self) -> crate::providers::TransferOptimizationHints {
                crate::providers::TransferOptimizationHints::default()
            }
        }

        // Case 1: mkdir denied and remote dir does NOT exist -> error + not verified
        // (tested on BOTH incremental and full scan).
        let root = tempfile::tempdir().unwrap();
        let config = pair(root.path());
        std::fs::create_dir_all(root.path().join("empty_dir")).unwrap();
        let mut remote = DenyMkdirRemote {
            inner: MemRemote::new(),
            create_conflicting_file_on_mkdir: false,
            only_listed: None,
            no_folders: false,
        };
        let index = empty_index(&config);
        let svc = CloudService::new();
        svc.init(config.clone()).await;
        let (run, _) = svc
            .execute_incremental(
                &mut remote,
                work(prep(&config, &index, &["empty_dir"])),
                None,
            )
            .await
            .unwrap();
        let (inc_res, _) = done(run);
        assert!(!inc_res.errors.is_empty(), "denied mkdir must report error");
        assert!(
            !svc.take_cycle_verified_entries()
                .iter()
                .any(|e| e.relative_path == "empty_dir"),
            "denied mkdir must not certify nonexistent remote dir"
        );

        let full_res = svc
            .perform_full_sync_with_provider(&mut remote)
            .await
            .unwrap();
        assert!(
            !full_res.errors.is_empty(),
            "full scan denied mkdir must report error"
        );
        assert!(!svc
            .take_cycle_verified_entries()
            .iter()
            .any(|e| e.relative_path == "empty_dir"));

        // Case 2: same-name remote FILE appears before/during mkdir -> stat returns
        // `is_dir == false`, so confirm_remote_directory_exists rejects it and
        // mkdir failure propagates as error without certifying `empty_dir`.
        remote.create_conflicting_file_on_mkdir = true;
        let full_conflict_file = svc
            .perform_full_sync_with_provider(&mut remote)
            .await
            .unwrap();
        assert!(
            !full_conflict_file.errors.is_empty(),
            "same-name remote file must fail mkdir confirmation with error"
        );
        assert!(!svc
            .take_cycle_verified_entries()
            .iter()
            .any(|e| e.relative_path == "empty_dir"));
        remote.create_conflicting_file_on_mkdir = false;

        // Case 3: exact remote DIRECTORY already exists -> confirmed, succeeds & verified!
        remote.inner.state().files.remove("/remote/empty_dir");
        remote
            .inner
            .state()
            .dirs
            .insert("/remote/empty_dir".to_string());
        let full_ok = svc
            .perform_full_sync_with_provider(&mut remote)
            .await
            .unwrap();
        assert!(full_ok.errors.is_empty(), "{:?}", full_ok.errors);
        assert!(
            svc.take_cycle_verified_entries()
                .iter()
                .any(|e| e.relative_path == "empty_dir" && e.is_dir),
            "authoritatively confirmed existing remote dir should verify cleanly"
        );

        // Case 4: a server that answers an error for a folder it has, and names
        // it only in the listing of its parent, there also in another Unicode
        // form: no error. When nothing shows it, the error says so, and the
        // other file of the cycle still goes up.
        for (listed, shown) in [
            (Some("cafe\u{301}"), true),
            (Some("caf\u{e9}"), true),
            (Some("other"), false),
            (None, false),
        ] {
            let root = tempfile::tempdir().unwrap();
            let config = pair(root.path());
            std::fs::create_dir(root.path().join("caf\u{e9}")).unwrap();
            std::fs::write(root.path().join("note.txt"), b"note").unwrap();
            let mut remote = DenyMkdirRemote {
                inner: MemRemote::new(),
                create_conflicting_file_on_mkdir: false,
                only_listed: listed,
                no_folders: false,
            };
            assert!(
                remote.stat("/remote/caf\u{e9}").await.is_err(),
                "setup: stat does not know the folder"
            );
            let index = empty_index(&config);
            let (run, _) = execute(
                &config,
                work(prep(&config, &index, &["caf\u{e9}", "note.txt"])),
                &mut remote,
                None,
            )
            .await;
            let (result, _) = done(run);
            assert_eq!(
                remote.inner.state().uploads,
                ["/remote/note.txt"],
                "{listed:?}: the other file goes up"
            );
            if shown {
                assert!(result.errors.is_empty(), "{listed:?}: {:?}", result.errors);
            } else {
                assert_eq!(result.errors.len(), 1, "{listed:?}: {:?}", result.errors);
                assert!(
                    result.errors[0].contains("mkdir denied")
                        && result.errors[0].contains("the server shows no folder there"),
                    "{:?}",
                    result.errors
                );
            }
        }

        // Case 5: a remote without folders (Uploadcare). The folder is reported
        // as left out, the file goes up, the cycle has no error and is saved.
        let root = tempfile::tempdir().unwrap();
        let config = pair(root.path());
        std::fs::create_dir(root.path().join("empty_dir")).unwrap();
        std::fs::write(root.path().join("note.txt"), b"note").unwrap();
        let mut remote = DenyMkdirRemote {
            inner: MemRemote::new(),
            create_conflicting_file_on_mkdir: false,
            only_listed: None,
            no_folders: true,
        };
        let svc = CloudService::new();
        svc.init(config.clone()).await;
        let result = svc
            .perform_full_sync_with_provider(&mut remote)
            .await
            .unwrap();
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(remote.inner.state().uploads, ["/remote/note.txt"]);
        assert_folder_left_out(&config, &result, "empty_dir", "note.txt");
    });
}

/// The cycle reports `folder` as left out, and its saved baseline holds `file`
/// and not the folder: read as synced, it would count as deleted next time.
fn assert_folder_left_out(
    config: &CloudConfig,
    result: &SyncOperationResult,
    folder: &str,
    file: &str,
) {
    assert!(
        result.skipped_details.iter().any(|row| row.path == folder),
        "{:?}",
        result.skipped_details
    );
    let saved = crate::sync::load_sync_index(
        &config.local_folder.to_string_lossy(),
        &config.remote_folder,
    )
    .unwrap()
    .expect("the cycle saved its baseline");
    assert!(saved.files.contains_key(file), "{:?}", saved.files.keys());
    assert!(!saved.files.contains_key(folder));
}

/// An empty remote folder that cannot be created here, for a parent that is
/// read-only, is reported and does not keep the cycle's other work from being
/// saved.
#[cfg(target_os = "linux")]
#[test]
fn a_folder_whose_parent_is_read_only_does_not_fail_the_cycle() {
    use std::os::unix::fs::PermissionsExt;
    if !crate::cloud_service::baseline_tests::a_folder_can_be_closed() {
        return;
    }
    run_with_isolated_sync_index(|| async {
        let root = tempfile::tempdir().unwrap();
        let config = pair(root.path());
        let closed = root.path().join("closed");
        std::fs::create_dir(&closed).unwrap();
        let mode = |mode| std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(mode));
        mode(0o555).unwrap();
        let mut remote = MemRemote::new();
        for there in ["/remote/closed", "/remote/closed/new"] {
            remote.state().dirs.insert(there.into());
            remote.state().listed_dirs.insert(there.into());
        }
        remote.put("/remote/note.txt", b"note", SYNCED_AT);
        let svc = CloudService::new();
        svc.init(config.clone()).await;
        let result = svc.perform_full_sync_with_provider(&mut remote).await;
        mode(0o755).unwrap();
        let result = result.unwrap();
        assert!(!closed.join("new").exists(), "setup: refused");
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(
            std::fs::read(root.path().join("note.txt")).unwrap(),
            b"note"
        );
        assert_folder_left_out(&config, &result, "closed/new", "note.txt");
    });
}

/// Group 1 + Group 2 regression:
/// - A file created AFTER a full scan does not enter `verified_entries`.
/// - Receive-only Update keeping an untracked local file (`needs_review`) sets
///   `has_pending_reconciliation = true`, keeps `needs_retry_full_scan = false`
///   (no retry loop), and omits the kept file from `verified_entries`.
/// - A non-authoritative provider (`listing_is_authoritative() == false`) sets
///   `has_pending_reconciliation = true` and `needs_retry_full_scan = false`.
#[test]
fn full_scan_carries_exact_verified_entries_and_withheld_or_non_authoritative_pending() {
    let _store = StoreProofs::hold();
    run_with_isolated_sync_index(|| async {
        // Part A: receive-only Update keeping untracked local file for review.
        let root = tempfile::tempdir().unwrap();
        let mut config = pair(root.path());
        config.sync_direction = CompareDirection::RemoteToLocal;
        config.update_only = true;
        config.preserve_remote_deletes = false;
        let synced_path = root.path().join("synced.txt");
        std::fs::write(&synced_path, b"match").unwrap();
        set_mtime(&synced_path, SYNCED_AT);
        let untracked_path = root.path().join("untracked_local.txt");
        std::fs::write(&untracked_path, b"keep-me").unwrap();
        set_mtime(&untracked_path, SYNCED_AT);

        let mut remote = MemRemote::new();
        remote.put("/remote/synced.txt", b"match", SYNCED_AT);

        let svc = CloudService::new();
        svc.init(config.clone()).await;
        let res = svc
            .perform_full_sync_with_provider(&mut remote)
            .await
            .unwrap();
        assert!(res.errors.is_empty(), "{:?}", res.errors);
        assert!(res
            .skipped_details
            .iter()
            .any(|s| s.path == "untracked_local.txt" && s.needs_review));

        // Late file created AFTER scan must never appear in verified_entries.
        let late_path = root.path().join("late_after_scan.txt");
        std::fs::write(&late_path, b"late").unwrap();
        set_mtime(&late_path, SYNCED_AT);

        let report = svc.build_full_cycle_report(
            &config,
            res,
            ProviderScanTraits::of(&remote),
            "pair-update".to_string(),
        );
        assert!(
            report.has_pending_reconciliation,
            "review-required kept file must mark full scan pending reconciliation"
        );
        assert!(
            !report.needs_retry_full_scan,
            "policy-withheld skip must not trigger a continuous retry full-scan loop"
        );
        assert!(
            report
                .verified_entries
                .iter()
                .any(|e| e.relative_path == "synced.txt"),
            "genuinely matched file should be verified"
        );
        assert!(
            !report
                .verified_entries
                .iter()
                .any(|e| e.relative_path == "untracked_local.txt"),
            "withheld file must never be certified IN_SYNC"
        );
        assert!(
            !report
                .verified_entries
                .iter()
                .any(|e| e.relative_path == "late_after_scan.txt"),
            "file created after scan must never be certified IN_SYNC"
        );

        // Part B: non-authoritative provider listing -> pending reconciliation, no retry loop.
        let root_na = tempfile::tempdir().unwrap();
        let config_na = pair(root_na.path());
        let ok_path = root_na.path().join("ok.txt");
        std::fs::write(&ok_path, b"ok").unwrap();
        set_mtime(&ok_path, SYNCED_AT);
        let mut non_auth = MemRemote::new();
        non_auth.state().non_authoritative = true;
        non_auth.put("/remote/ok.txt", b"ok", SYNCED_AT);

        let svc_na = CloudService::new();
        svc_na.init(config_na.clone()).await;
        let res_na = svc_na
            .perform_full_sync_with_provider(&mut non_auth)
            .await
            .unwrap();
        let rep_na = svc_na.build_full_cycle_report(
            &config_na,
            res_na,
            ProviderScanTraits::of(&non_auth),
            "pair-na".to_string(),
        );
        assert!(rep_na.has_pending_reconciliation);
        assert!(!rep_na.needs_retry_full_scan);
    });
}

/// P1 finding 2 regression: local file identity/version proof MUST be captured
/// at incremental planning time (`Disk::entry`) and re-checked before
/// comparison. If the local file is replaced during the remote `stat` await
/// with the EXACT SAME size and EXACT SAME mtime (different inode), it MUST NOT
/// be certified as `Identical` and MUST flag pending reconciliation + retry.
#[tokio::test]
async fn incremental_rejects_same_size_same_mtime_replacement_during_remote_stat() {
    let _store = StoreProofs::hold();
    struct SwapOnStatRemote {
        inner: MemRemote,
        swap_target: std::path::PathBuf,
        swapped: std::sync::atomic::AtomicBool,
    }
    #[async_trait::async_trait]
    impl StorageProvider for SwapOnStatRemote {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn provider_type(&self) -> ProviderType {
            self.inner.provider_type()
        }
        fn display_name(&self) -> String {
            "swap-on-stat".to_string()
        }
        fn is_connected(&self) -> bool {
            true
        }
        async fn connect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn disconnect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn pwd(&mut self) -> Result<String, ProviderError> {
            Ok("/remote".into())
        }
        async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
            self.inner.cd(path).await
        }
        async fn cd_up(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
            self.inner.list(path).await
        }
        async fn download(
            &mut self,
            r: &str,
            l: &str,
            p: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            self.inner.download(r, l, p).await
        }
        async fn download_to_bytes(&mut self, r: &str) -> Result<Vec<u8>, ProviderError> {
            self.inner.download_to_bytes(r).await
        }
        async fn upload(
            &mut self,
            l: &str,
            r: &str,
            p: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            self.inner.upload(l, r, p).await
        }
        async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
            self.inner.mkdir(path).await
        }
        async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
            self.inner.delete(path).await
        }
        async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
            self.inner.rmdir(path).await
        }
        async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
            self.inner.rmdir_recursive(path).await
        }
        async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
            self.inner.rename(from, to).await
        }
        async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
            if !self.swapped.swap(true, std::sync::atomic::Ordering::SeqCst) {
                // Replace local file with a brand-new inode carrying DIFFERENT
                // bytes of the EXACT SAME length and EXACT SAME mtime.
                let replacement = self.swap_target.with_file_name("report.swap");
                std::fs::write(&replacement, b"BBBB").unwrap();
                set_mtime(&replacement, SYNCED_AT);
                std::fs::rename(&replacement, &self.swap_target).unwrap();
            }
            self.inner.stat(path).await
        }
        async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
            self.inner.size(path).await
        }
        async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
            self.inner.exists(path).await
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("swap-on-stat".into())
        }
        fn transfer_optimization_hints(&self) -> crate::providers::TransferOptimizationHints {
            crate::providers::TransferOptimizationHints::default()
        }
    }

    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let report_path = root.path().join("report.txt");
    std::fs::write(&report_path, b"AAAA").unwrap();
    set_mtime(&report_path, SYNCED_AT);

    let inner = MemRemote::new();
    inner.put("/remote/report.txt", b"AAAA", SYNCED_AT);
    let mut index = empty_index(&config);
    index.files.insert(
        "report.txt".to_string(),
        SyncIndexEntry {
            size: 1,
            modified: DateTime::<Utc>::from_timestamp(SYNCED_AT - 100, 0),
            is_dir: false,
            uploaded_at: None,
        },
    );

    // Planning captures original inode proof BEFORE remote stat runs.
    let prepared = work(prep(&config, &index, &["report.txt"]));

    let mut remote = SwapOnStatRemote {
        inner,
        swap_target: report_path.clone(),
        swapped: std::sync::atomic::AtomicBool::new(false),
    };
    let svc = CloudService::new();
    svc.init(config.clone()).await;
    let (run, _) = svc
        .execute_incremental(&mut remote, prepared, None)
        .await
        .expect("incremental pass runs");
    let (result, _) = done(run);
    assert!(result.errors.is_empty(), "{:?}", result.errors);

    // Local replacement bytes remain intact and MUST NOT be certified IN_SYNC.
    assert_eq!(std::fs::read(&report_path).unwrap(), b"BBBB");
    assert!(
        svc.take_cycle_verified_entries().is_empty(),
        "replaced file must never inherit planning-time Identical certification"
    );
    assert!(
        svc.take_pending_reconciliation(),
        "diverged planning proof must flag pending reconciliation"
    );
    assert!(
        svc.take_needs_retry_full_scan(),
        "diverged planning proof must request retry reconciliation"
    );
}

/// Review of #1749: the file a KeepBoth download puts in place is certified
/// only with the content that was downloaded. An edit made right after, with the
/// size and the date of the download, is not. Only on NTFS did it pass: any
/// other disk compares the content anyway, so this is red on Windows alone.
#[test]
fn a_keepboth_download_edited_at_once_is_not_certified() {
    let _store = StoreProofs::hold();
    with_isolated_index(async {
        for edited in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let plan = root.path().join("plan.txt");
            let config = CloudConfig {
                conflict_strategy: ConflictStrategy::KeepBoth,
                ..pair(root.path())
            };
            let mut remote = MemRemote::new();
            let mut index = empty_index(&config);
            synced(&mut index, &remote, root.path(), "plan.txt", b"v1");
            std::fs::write(&plan, b"local edit").unwrap();
            set_mtime(&plan, SYNCED_AT + 400);
            remote.put("/remote/plan.txt", b"remote", SYNCED_AT + 500);
            let mut svc = CloudService::new();
            if edited {
                svc.after_keepboth_placement = Some(|path| {
                    let date = std::fs::metadata(path).unwrap().modified().unwrap();
                    std::fs::write(path, b"edited").unwrap();
                    filetime::set_file_mtime(path, filetime::FileTime::from_system_time(date))
                        .unwrap();
                });
            }
            svc.init(config.clone()).await;
            svc.perform_incremental_sync_with_provider(
                &mut remote,
                work(prep(&config, &index, &["plan.txt"])),
                None,
            )
            .await
            .unwrap();
            let expected: &[u8] = if edited { b"edited" } else { b"remote" };
            assert_eq!(std::fs::read(&plan).unwrap(), expected, "setup");
            let certified = svc
                .take_cycle_verified_entries()
                .iter()
                .any(|entry| entry.relative_path == "plan.txt");
            assert_eq!(certified, !edited, "edited {edited}");
        }
    });
}

/// P1 finding 3 regression: guarded staged download preserves both a
/// concurrently created destination file (when pre-download was Absent) and a
/// concurrently replaced file with identical size/mtime (when pre-download was
/// Present), while installing cleanly and returning a verified proof when
/// destination is untouched.
#[test]
fn guarded_staged_download_preserves_concurrent_create_and_edit() {
    let dir = tempfile::tempdir().unwrap();
    let mtime = DateTime::<Utc>::from_timestamp(SYNCED_AT, 0);

    // Case A: destination absent before download, user creates it concurrently.
    let dest_a = dir.path().join("created_meanwhile.txt");
    let expected_a = CloudService::snapshot_download_destination(&dest_a).unwrap();
    assert!(expected_a.is_none());
    let staging_a = dir.path().join(".aeroftp_dl_a.tmp");
    std::fs::write(&staging_a, b"remote-bytes").unwrap();
    // Concurrent local creation while download ran:
    std::fs::write(&dest_a, b"user-created-local").unwrap();
    let err_a =
        CloudService::install_staged_download_guarded(&staging_a, &dest_a, expected_a, mtime, None)
            .unwrap_err();
    assert!(
        err_a.message().contains("created concurrently"),
        "{err_a:?}"
    );
    assert_eq!(std::fs::read(&dest_a).unwrap(), b"user-created-local");
    assert!(!staging_a.exists(), "staging temp file must be cleaned up");

    // Case B: destination existed before download, replaced with SAME size and
    // SAME mtime (different inode) during download.
    let dest_b = dir.path().join("edited_meanwhile.txt");
    std::fs::write(&dest_b, b"OLD1").unwrap();
    set_mtime(&dest_b, SYNCED_AT);
    let expected_b = CloudService::snapshot_download_destination(&dest_b).unwrap();
    assert!(expected_b.is_some());
    let staging_b = dir.path().join(".aeroftp_dl_b.tmp");
    std::fs::write(&staging_b, b"REM1").unwrap();
    // Concurrent same-size, same-mtime replacement:
    let swap_b = dir.path().join("swap_b.tmp");
    std::fs::write(&swap_b, b"USR1").unwrap();
    set_mtime(&swap_b, SYNCED_AT);
    std::fs::rename(&swap_b, &dest_b).unwrap();
    let err_b =
        CloudService::install_staged_download_guarded(&staging_b, &dest_b, expected_b, mtime, None)
            .unwrap_err();
    assert!(
        err_b.message().contains("changed concurrently"),
        "{err_b:?}"
    );
    assert_eq!(std::fs::read(&dest_b).unwrap(), b"USR1");
    assert!(!staging_b.exists(), "staging temp file must be cleaned up");

    // Case C: untouched absent destination -> installs atomically with proof.
    let dest_c = dir.path().join("clean_new.txt");
    let expected_c = CloudService::snapshot_download_destination(&dest_c).unwrap();
    assert!(expected_c.is_none());
    let staging_c = dir.path().join(".aeroftp_dl_c.tmp");
    std::fs::write(&staging_c, b"fresh-remote").unwrap();
    let proof_c =
        CloudService::install_staged_download_guarded(&staging_c, &dest_c, expected_c, mtime, None)
            .expect("untouched absent destination installs cleanly");
    assert_eq!(std::fs::read(&dest_c).unwrap(), b"fresh-remote");
    assert_eq!(proof_c.size, b"fresh-remote".len() as u64);
    assert!(!staging_c.exists());

    // Case D: untouched existing destination -> installs with updated proof.
    let expected_d = CloudService::snapshot_download_destination(&dest_c).unwrap();
    let staging_d = dir.path().join(".aeroftp_dl_d.tmp");
    std::fs::write(&staging_d, b"updated-remote-v2").unwrap();
    let proof_d =
        CloudService::install_staged_download_guarded(&staging_d, &dest_c, expected_d, mtime, None)
            .expect("untouched existing destination updates cleanly");
    assert_eq!(std::fs::read(&dest_c).unwrap(), b"updated-remote-v2");
    assert_eq!(proof_d.size, b"updated-remote-v2".len() as u64);
    assert!(!staging_d.exists());
}

/// P1-1 regression (incremental): when a planned local file diverges during the
/// remote stat await AND the remote has a newer version (so comparison would
/// normally choose `SyncAction::Download`), the divergent path MUST be excluded
/// immediately from comparison so `Download` never runs and the concurrent local
/// modification is 100% preserved.
#[tokio::test]
async fn incremental_diverged_file_excluded_from_download_comparison() {
    let _store = StoreProofs::hold();
    struct SwapBeforeNewerRemoteStat {
        inner: MemRemote,
        swap_target: std::path::PathBuf,
        swapped: std::sync::atomic::AtomicBool,
        download_calls: std::sync::atomic::AtomicUsize,
    }
    #[async_trait::async_trait]
    impl StorageProvider for SwapBeforeNewerRemoteStat {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn provider_type(&self) -> ProviderType {
            self.inner.provider_type()
        }
        fn display_name(&self) -> String {
            "swap-before-download".to_string()
        }
        fn is_connected(&self) -> bool {
            true
        }
        async fn connect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn disconnect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn pwd(&mut self) -> Result<String, ProviderError> {
            Ok("/remote".into())
        }
        async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
            self.inner.cd(path).await
        }
        async fn cd_up(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
            self.inner.list(path).await
        }
        async fn download(
            &mut self,
            r: &str,
            l: &str,
            p: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            self.download_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.download(r, l, p).await
        }
        async fn download_to_bytes(&mut self, r: &str) -> Result<Vec<u8>, ProviderError> {
            self.inner.download_to_bytes(r).await
        }
        async fn upload(
            &mut self,
            l: &str,
            r: &str,
            p: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            self.inner.upload(l, r, p).await
        }
        async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
            self.inner.mkdir(path).await
        }
        async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
            self.inner.delete(path).await
        }
        async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
            self.inner.rmdir(path).await
        }
        async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
            self.inner.rmdir_recursive(path).await
        }
        async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
            self.inner.rename(from, to).await
        }
        async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
            if !self.swapped.swap(true, std::sync::atomic::Ordering::SeqCst) {
                let replacement = self.swap_target.with_file_name("report.swap");
                std::fs::write(&replacement, b"USER-CONCURRENT-EDIT").unwrap();
                set_mtime(&replacement, SYNCED_AT);
                std::fs::rename(&replacement, &self.swap_target).unwrap();
            }
            self.inner.stat(path).await
        }
        async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
            self.inner.size(path).await
        }
        async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
            self.inner.exists(path).await
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("swap-before-download".into())
        }
        fn transfer_optimization_hints(&self) -> crate::providers::TransferOptimizationHints {
            crate::providers::TransferOptimizationHints::default()
        }
    }

    let root = tempfile::tempdir().unwrap();
    let mut config = pair(root.path());
    // Receive-only ensures comparison would choose Download for a newer remote.
    config.sync_direction = CompareDirection::RemoteToLocal;
    let report_path = root.path().join("report.txt");
    std::fs::write(&report_path, b"OLD1").unwrap();
    set_mtime(&report_path, SYNCED_AT);

    let inner = MemRemote::new();
    inner.put("/remote/report.txt", b"REMOTE-NEWER-BYTES", SYNCED_AT + 100);
    let mut index = empty_index(&config);
    index.files.insert(
        "report.txt".to_string(),
        SyncIndexEntry {
            size: 1,
            modified: DateTime::<Utc>::from_timestamp(SYNCED_AT - 100, 0),
            is_dir: false,
            uploaded_at: None,
        },
    );

    let prepared = work(prep(&config, &index, &["report.txt"]));

    let mut remote = SwapBeforeNewerRemoteStat {
        inner,
        swap_target: report_path.clone(),
        swapped: std::sync::atomic::AtomicBool::new(false),
        download_calls: std::sync::atomic::AtomicUsize::new(0),
    };
    let mut svc = CloudService::new();
    svc.force_packaged_download_guard = true;
    svc.init(config.clone()).await;
    let (run, _) = svc
        .execute_incremental(&mut remote, prepared, None)
        .await
        .expect("incremental pass runs");
    let (result, _) = done(run);

    assert_eq!(
        remote
            .download_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "diverged path must be excluded BEFORE comparison and never trigger Download"
    );
    assert_eq!(
        std::fs::read(&report_path).unwrap(),
        b"USER-CONCURRENT-EDIT",
        "concurrent local edit must remain 100% intact"
    );
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert!(result.skipped >= 1);
    assert!(svc.take_cycle_verified_entries().is_empty());
    assert!(svc.take_pending_reconciliation());
    assert!(svc.take_needs_retry_full_scan());
}

/// P1-1 regression (full scan): full-scan downloads carry the ORIGINAL scan
/// destination proof (including Absent = None) all the way into installation,
/// never re-snapshotting disk right before download. Both a concurrently
/// created file (absent at scan) and a concurrently edited file (same size and
/// mtime after scan) are preserved untouched.
#[test]
fn full_scan_download_carries_original_scan_proof_and_preserves_concurrent_changes() {
    let _store = StoreProofs::hold();
    run_with_isolated_sync_index(|| async {
        struct MutateBeforeDownloadRemote {
            inner: MemRemote,
            root: std::path::PathBuf,
            mutated_absent: std::sync::atomic::AtomicBool,
            mutated_existing: std::sync::atomic::AtomicBool,
        }
        #[async_trait::async_trait]
        impl StorageProvider for MutateBeforeDownloadRemote {
            fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
                self
            }
            fn provider_type(&self) -> ProviderType {
                self.inner.provider_type()
            }
            fn display_name(&self) -> String {
                "mutate-before-dl".to_string()
            }
            fn is_connected(&self) -> bool {
                true
            }
            async fn connect(&mut self) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn disconnect(&mut self) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn pwd(&mut self) -> Result<String, ProviderError> {
                Ok("/remote".into())
            }
            async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
                self.inner.cd(path).await
            }
            async fn cd_up(&mut self) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
                self.inner.list(path).await
            }
            async fn download(
                &mut self,
                r: &str,
                l: &str,
                p: Option<Box<dyn Fn(u64, u64) + Send>>,
            ) -> Result<(), ProviderError> {
                if r.ends_with("/absent_at_scan.txt")
                    && !self
                        .mutated_absent
                        .swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    std::fs::write(
                        self.root.join("absent_at_scan.txt"),
                        b"USER-CREATED-AFTER-SCAN",
                    )
                    .unwrap();
                }
                if r.ends_with("/present_at_scan.txt")
                    && !self
                        .mutated_existing
                        .swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    let swap = self.root.join("present_swap.tmp");
                    std::fs::write(&swap, b"USR1").unwrap();
                    set_mtime(&swap, SYNCED_AT);
                    std::fs::rename(&swap, self.root.join("present_at_scan.txt")).unwrap();
                }
                self.inner.download(r, l, p).await
            }
            async fn download_to_bytes(&mut self, r: &str) -> Result<Vec<u8>, ProviderError> {
                self.inner.download_to_bytes(r).await
            }
            async fn upload(
                &mut self,
                l: &str,
                r: &str,
                p: Option<Box<dyn Fn(u64, u64) + Send>>,
            ) -> Result<(), ProviderError> {
                self.inner.upload(l, r, p).await
            }
            async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
                self.inner.mkdir(path).await
            }
            async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
                self.inner.delete(path).await
            }
            async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
                self.inner.rmdir(path).await
            }
            async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
                self.inner.rmdir_recursive(path).await
            }
            async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
                self.inner.rename(from, to).await
            }
            async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
                self.inner.stat(path).await
            }
            async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
                self.inner.size(path).await
            }
            async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
                self.inner.exists(path).await
            }
            async fn keep_alive(&mut self) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn server_info(&mut self) -> Result<String, ProviderError> {
                Ok("mutate-before-dl".into())
            }
            fn transfer_optimization_hints(&self) -> crate::providers::TransferOptimizationHints {
                crate::providers::TransferOptimizationHints::default()
            }
        }

        let root = tempfile::tempdir().unwrap();
        let mut config = pair(root.path());
        config.sync_direction = CompareDirection::RemoteToLocal;
        let present_path = root.path().join("present_at_scan.txt");
        std::fs::write(&present_path, b"OLD1").unwrap();
        set_mtime(&present_path, SYNCED_AT);

        let inner = MemRemote::new();
        inner.put("/remote/absent_at_scan.txt", b"REMOTE-NEW", SYNCED_AT + 50);
        inner.put("/remote/present_at_scan.txt", b"REM1", SYNCED_AT + 50);
        inner.put("/remote/clean_dl.txt", b"CLEAN-REMOTE", SYNCED_AT + 50);

        let mut remote = MutateBeforeDownloadRemote {
            inner,
            root: root.path().to_path_buf(),
            mutated_absent: std::sync::atomic::AtomicBool::new(false),
            mutated_existing: std::sync::atomic::AtomicBool::new(false),
        };
        let mut svc = CloudService::new();
        svc.force_packaged_download_guard = true;
        svc.init(config).await;

        let res = svc
            .perform_full_sync_with_provider(&mut remote)
            .await
            .unwrap();
        // Both concurrent local mutations must be preserved intact.
        assert_eq!(
            std::fs::read(root.path().join("absent_at_scan.txt")).unwrap(),
            b"USER-CREATED-AFTER-SCAN"
        );
        assert_eq!(std::fs::read(&present_path).unwrap(), b"USR1");
        assert_eq!(
            std::fs::read(root.path().join("clean_dl.txt")).unwrap(),
            b"CLEAN-REMOTE"
        );
        assert_eq!(res.errors.len(), 2, "{:?}", res.errors);
        let verified = svc.take_cycle_verified_entries();
        assert!(verified.iter().any(|e| e.relative_path == "clean_dl.txt"));
        assert!(!verified
            .iter()
            .any(|e| e.relative_path == "absent_at_scan.txt"));
        assert!(!verified
            .iter()
            .any(|e| e.relative_path == "present_at_scan.txt"));
        assert!(svc.take_pending_reconciliation());
        assert!(svc.take_needs_retry_full_scan());
    });
}

/// P1-2 regression (fault injection):
/// 1. Fault injected AFTER the first 64 KiB block written during staged
///    download leaves the existing destination 100% byte-for-byte identical
///    (same inode, zero partial overwrite, staging cleaned up).
/// 2. Fault injected during transactional promotion (after destination was
///    moved to recoverable backup) atomically rolls back the original intact.
/// 3. If a concurrent user file occupies destination before rollback, rollback
///    refuses to overwrite the user's file AND preserves the recoverable backup.
#[test]
fn transactional_download_fault_injection_after_first_chunk_and_on_promote_rollback() {
    let _store = StoreProofs::hold();
    run_with_isolated_sync_index(|| async {
        struct FailAfterFirst64KiBRemote {
            inner: MemRemote,
            payload: Vec<u8>,
        }
        #[async_trait::async_trait]
        impl StorageProvider for FailAfterFirst64KiBRemote {
            fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
                self
            }
            fn provider_type(&self) -> ProviderType {
                self.inner.provider_type()
            }
            fn display_name(&self) -> String {
                "fail-after-64k".to_string()
            }
            fn is_connected(&self) -> bool {
                true
            }
            async fn connect(&mut self) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn disconnect(&mut self) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn pwd(&mut self) -> Result<String, ProviderError> {
                Ok("/remote".into())
            }
            async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
                self.inner.cd(path).await
            }
            async fn cd_up(&mut self) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
                self.inner.list(path).await
            }
            async fn download(
                &mut self,
                _r: &str,
                l: &str,
                _p: Option<Box<dyn Fn(u64, u64) + Send>>,
            ) -> Result<(), ProviderError> {
                use std::io::Write;
                let mut f = std::fs::File::create(l).unwrap();
                // Write the first 64 KiB block, then inject a mid-stream I/O fault.
                f.write_all(&self.payload[..64 * 1024]).unwrap();
                f.flush().unwrap();
                Err(ProviderError::Other(
                    "injected I/O failure after first 64 KiB block".to_string(),
                ))
            }
            async fn download_to_bytes(&mut self, r: &str) -> Result<Vec<u8>, ProviderError> {
                self.inner.download_to_bytes(r).await
            }
            async fn upload(
                &mut self,
                l: &str,
                r: &str,
                p: Option<Box<dyn Fn(u64, u64) + Send>>,
            ) -> Result<(), ProviderError> {
                self.inner.upload(l, r, p).await
            }
            async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
                self.inner.mkdir(path).await
            }
            async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
                self.inner.delete(path).await
            }
            async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
                self.inner.rmdir(path).await
            }
            async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
                self.inner.rmdir_recursive(path).await
            }
            async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
                self.inner.rename(from, to).await
            }
            async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
                self.inner.stat(path).await
            }
            async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
                self.inner.size(path).await
            }
            async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
                self.inner.exists(path).await
            }
            async fn keep_alive(&mut self) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn server_info(&mut self) -> Result<String, ProviderError> {
                Ok("fail-after-64k".into())
            }
            fn transfer_optimization_hints(&self) -> crate::providers::TransferOptimizationHints {
                crate::providers::TransferOptimizationHints::default()
            }
        }

        // Part 1: mid-stream fault after first 64 KiB block written.
        let root = tempfile::tempdir().unwrap();
        let mut config = pair(root.path());
        config.sync_direction = CompareDirection::RemoteToLocal;
        let original_bytes = vec![b'O'; 150_000];
        let remote_bytes = vec![b'R'; 150_000];
        let dest = root.path().join("big.bin");
        std::fs::write(&dest, &original_bytes).unwrap();
        set_mtime(&dest, SYNCED_AT);
        let original_proof = CloudService::capture_local_proof(&dest).unwrap();

        let inner = MemRemote::new();
        inner.put("/remote/big.bin", &remote_bytes, SYNCED_AT + 100);
        let mut remote = FailAfterFirst64KiBRemote {
            inner,
            payload: remote_bytes,
        };
        let mut svc = CloudService::new();
        svc.force_packaged_download_guard = true;
        svc.init(config).await;

        let res = svc
            .perform_full_sync_with_provider(&mut remote)
            .await
            .unwrap();
        assert!(!res.errors.is_empty(), "mid-stream fault must report error");
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            original_bytes,
            "original file must be 100% byte-for-byte untouched after first-chunk fault"
        );
        assert_eq!(
            CloudService::capture_local_proof(&dest),
            Some(original_proof),
            "original file identity/inode must be untouched"
        );
        assert!(svc.take_cycle_verified_entries().is_empty());
        let leftovers: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".aerotmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "failed staged download must leave zero .aerotmp leftovers"
        );

        // Part 2 & 3 (Unix): transactional promote fault -> rollback restores
        // original byte-for-byte with the exact same inode, or preserves BOTH
        // a concurrently created file and the recoverable backup.
        #[cfg(not(windows))]
        {
            let mtime = DateTime::<Utc>::from_timestamp(SYNCED_AT + 200, 0);
            let staging_rb = root.path().join(".aeroftp_dl_rb.aerotmp");
            std::fs::write(&staging_rb, b"NEW-REMOTE-DATA").unwrap();
            let mut fail_promote = || Err("injected promote failure after backup".to_string());
            let err_rb = CloudService::install_staged_download_guarded_unix(
                &staging_rb,
                &dest,
                Some(original_proof),
                mtime,
                None,
                Some(&mut fail_promote),
                None,
            )
            .unwrap_err();
            assert!(
                matches!(
                    err_rb,
                    crate::cloud_filter_packaged_policy::TransactionalReplaceError::RolledBackVerified { .. }
                ),
                "{err_rb:?}"
            );
            assert!(
                err_rb.message().contains("original file restored intact"),
                "{err_rb:?}"
            );
            assert_eq!(std::fs::read(&dest).unwrap(), original_bytes);
            assert_eq!(
                CloudService::capture_local_proof(&dest),
                Some(original_proof)
            );
            assert!(!staging_rb.exists());

            let staging_occ = root.path().join(".aeroftp_dl_occ.aerotmp");
            std::fs::write(&staging_occ, b"NEW-REMOTE-DATA").unwrap();
            let dest_clone = dest.clone();
            let mut occupy_and_fail = move || {
                std::fs::write(&dest_clone, b"CONCURRENT-USER-FILE").unwrap();
                Err("injected promote failure with occupied dest".to_string())
            };
            let err_occ = CloudService::install_staged_download_guarded_unix(
                &staging_occ,
                &dest,
                Some(original_proof),
                mtime,
                None,
                Some(&mut occupy_and_fail),
                None,
            )
            .unwrap_err();
            assert!(
                err_occ.message().contains("original backup preserved"),
                "{err_occ:?}"
            );
            assert_eq!(std::fs::read(&dest).unwrap(), b"CONCURRENT-USER-FILE");
            let backups: Vec<_> = std::fs::read_dir(root.path())
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with(".aeroftp_bak_"))
                .collect();
            assert_eq!(backups.len(), 1, "recoverable original backup must be kept");
            assert_eq!(
                std::fs::read(backups[0].path()).unwrap(),
                original_bytes,
                "recoverable backup must hold 100% of original bytes"
            );
            let _ = std::fs::remove_file(backups[0].path());

            // Part 4 (P1-1 regression): post-install verification failure after
            // promotion MUST preserve the recoverable backup on disk, report its
            // path, and leave any concurrent post-install edit at dest untouched.
            std::fs::write(&dest, &original_bytes).unwrap();
            set_mtime(&dest, SYNCED_AT);
            let orig_p4 = CloudService::capture_local_proof(&dest).unwrap();
            let staging_p4 = root.path().join(".aeroftp_dl_p4.aerotmp");
            std::fs::write(&staging_p4, b"PROMOTED-REMOTE-V2").unwrap();
            let dest_for_edit = dest.clone();
            let mut concurrent_post_edit = move || {
                std::fs::write(&dest_for_edit, b"USER-EDITED-RIGHT-AFTER-PROMOTE").unwrap();
                Ok(())
            };
            let err_p4 = CloudService::install_staged_download_guarded_unix(
                &staging_p4,
                &dest,
                Some(orig_p4),
                mtime,
                None,
                None,
                Some(&mut concurrent_post_edit),
            )
            .unwrap_err();
            let preserved_backup_path = match &err_p4 {
                crate::cloud_filter_packaged_policy::TransactionalReplaceError::Unrecovered {
                    message,
                    backup_path: Some(bp),
                    ..
                } => {
                    assert!(
                        message.contains("recoverable original backup preserved at"),
                        "{message}"
                    );
                    assert!(message.contains(bp), "{message}");
                    std::path::PathBuf::from(bp)
                }
                other => panic!("expected Unrecovered with backup_path, got {other:?}"),
            };
            assert_eq!(
                std::fs::read(&dest).unwrap(),
                b"USER-EDITED-RIGHT-AFTER-PROMOTE",
                "concurrent post-install edit at dest must NOT be overwritten"
            );
            assert!(
                preserved_backup_path.exists(),
                "recoverable backup must remain on disk after final verification failure"
            );
            assert_eq!(
                std::fs::read(&preserved_backup_path).unwrap(),
                original_bytes,
                "preserved backup must hold 100% of original bytes"
            );
        }
    });
}

/// P2-3 regression: a watcher event naming ONLY a directory containing newly
/// added descendants (`Disk::walk`) MUST capture planning-time proofs for every
/// walked descendant so execution uploads and certifies them cleanly without
/// artificial proof divergence or full-scan retries.
#[tokio::test]
async fn directory_only_event_with_new_descendants_captures_walk_proofs_cleanly() {
    let _store = StoreProofs::hold();
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    std::fs::create_dir_all(root.path().join("album/sub")).unwrap();
    let a = root.path().join("album/a.jpg");
    let b = root.path().join("album/sub/b.jpg");
    std::fs::write(&a, b"photo-a").unwrap();
    std::fs::write(&b, b"photo-b").unwrap();
    set_mtime(&a, SYNCED_AT);
    set_mtime(&b, SYNCED_AT);

    let index = empty_index(&config);
    // Watcher event reports ONLY the top directory "album", NOT its children.
    let prepared = work(prep(&config, &index, &["album"]));
    assert!(
        prepared.work_proofs.contains_key("album/a.jpg"),
        "Disk::walk must populate planning proof for direct child"
    );
    assert!(
        prepared.work_proofs.contains_key("album/sub/b.jpg"),
        "Disk::walk must populate planning proof for nested descendant"
    );

    let mut remote = MemRemote::new();
    let svc = CloudService::new();
    svc.init(config.clone()).await;
    let (run, _) = svc
        .execute_incremental(&mut remote, prepared, None)
        .await
        .expect("incremental pass runs");
    let (result, _) = done(run);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(result.skipped, 0, "{:?}", result.skipped_details);
    assert_eq!(
        remote
            .state()
            .files
            .get("/remote/album/a.jpg")
            .map(|(b, _)| b.as_slice()),
        Some(b"photo-a".as_slice())
    );
    assert_eq!(
        remote
            .state()
            .files
            .get("/remote/album/sub/b.jpg")
            .map(|(b, _)| b.as_slice()),
        Some(b"photo-b".as_slice())
    );
    let verified = svc.take_cycle_verified_entries();
    assert!(verified.iter().any(|e| e.relative_path == "album/a.jpg"));
    assert!(verified
        .iter()
        .any(|e| e.relative_path == "album/sub/b.jpg"));
    assert!(
        !svc.take_pending_reconciliation(),
        "walked descendants with valid planning proofs must not trigger artificial Pending"
    );
    assert!(
        !svc.take_needs_retry_full_scan(),
        "walked descendants with valid planning proofs must not request artificial full scan"
    );
}

/// P1-2 regression (simulated crash between the two transactional renames):
/// Bidirectional sync pair with previously synced `target.txt` AND a sibling
/// `keep.txt` (so the mass-delete gate does not fire). Remote updates
/// `target.txt` to newer `v2`. During transactional download replacement, the
/// process crashes RIGHT AFTER `drop_baseline_for` + `dest -> backup` and
/// BEFORE `staging -> dest` (zero rollback, zero post-sync save).
///
/// On restart with a brand-new `CloudService`:
/// - `target.txt` MUST NOT propagate `DeleteRemote`!
/// - `target.txt` MUST download cleanly (`REMOTE-V2`)!
/// - The recoverable `.aeroftp_bak_*.aerotmp` backup MUST NOT be uploaded to
///   remote and MUST remain intact on disk with `LOCAL-V1`!
/// - After recovery download commits, the active recovery fence in SQLite is
///   retired cleanly and `target.txt` has a fresh valid baseline!
#[cfg(not(windows))]
#[test]
fn crash_between_download_renames_never_propagates_delete_remote_on_restart() {
    let _store = StoreProofs::hold();
    run_with_isolated_sync_index(|| async {
        let root = tempfile::tempdir().unwrap();
        let mut config = pair(root.path());
        config.sync_direction = CompareDirection::Bidirectional;
        config.preserve_remote_deletes = false;
        let local_str = config.local_folder.to_string_lossy().to_string();

        let target_path = root.path().join("target.txt");
        let keep_path = root.path().join("keep.txt");
        std::fs::write(&target_path, b"LOCAL-V1").unwrap();
        std::fs::write(&keep_path, b"SIBLING-KEEP").unwrap();
        set_mtime(&target_path, SYNCED_AT);
        set_mtime(&keep_path, SYNCED_AT);

        let mut remote = MemRemote::new();

        // Step 1: initial clean full sync uploads BOTH `target.txt` and
        // `keep.txt` and persists their real SQLite baseline.
        let mut svc_init = CloudService::new();
        svc_init.force_packaged_download_guard = true;
        svc_init.init(config.clone()).await;
        let init_res = svc_init
            .perform_full_sync_with_provider(&mut remote)
            .await
            .unwrap();
        assert!(init_res.errors.is_empty(), "{:?}", init_res.errors);
        assert_eq!(init_res.uploaded, 2, "{init_res:?}");
        let baseline_before = crate::sync::load_sync_index(&local_str, &config.remote_folder)
            .unwrap()
            .expect("baseline persisted in SQLite");
        assert!(baseline_before.files.contains_key("target.txt"));
        assert!(baseline_before.files.contains_key("keep.txt"));

        // Step 2: remote updates `target.txt` to strictly newer `REMOTE-V2`
        // (past MemRemote's default clock SYNCED_AT + 1_000).
        remote.put("/remote/target.txt", b"REMOTE-V2", SYNCED_AT + 2_000);

        // Step 3: run sync in a dedicated OS thread with simulated crash right
        // between `dest -> backup` and `staging -> dest` (zero rollback, zero
        // post-sync index save), verifying the exact panic sentinel.
        let config_crash = config.clone();
        let mut remote_crash = remote.clone();
        let crash_result = std::thread::spawn(move || {
            let _store = StoreProofs::hold();
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("crash runtime")
                .block_on(async move {
                    let mut svc_crash = CloudService::new();
                    svc_crash.force_packaged_download_guard = true;
                    svc_crash.simulate_crash_between_download_renames = true;
                    svc_crash.init(config_crash).await;
                    let _ = svc_crash
                        .perform_full_sync_with_provider(&mut remote_crash)
                        .await;
                });
        })
        .join();
        let panic_msg = match crash_result {
            Err(payload) => payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_default(),
            Ok(()) => panic!("crash simulation must unwind right between the two renames"),
        };
        assert!(
            panic_msg.contains("SIMULATED_CRASH_BETWEEN_DOWNLOAD_RENAMES"),
            "unexpected panic payload: {panic_msg}"
        );

        // Verify post-crash state on disk and in SQLite:
        assert!(
            !target_path.exists(),
            "target.txt must be absent on disk in the crash window between renames"
        );
        assert!(keep_path.exists(), "sibling keep.txt stays on disk");
        let crash_backups: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".aeroftp_bak_"))
            .collect();
        assert_eq!(
            crash_backups.len(),
            1,
            "recoverable backup must exist on disk after crash"
        );
        assert_eq!(
            std::fs::read(crash_backups[0].path()).unwrap(),
            b"LOCAL-V1",
            "recoverable backup must hold original LOCAL-V1 bytes"
        );
        let after_crash_idx = crate::sync::load_sync_index(&local_str, &config.remote_folder)
            .unwrap()
            .expect("SQLite index readable after crash");
        assert!(
            !after_crash_idx.files.contains_key("target.txt"),
            "pre-rename drop_baseline_for must have retired target.txt baseline before crash"
        );
        assert!(
            after_crash_idx.pending_recovery_keys.contains("target.txt"),
            "durable active recovery fence for target.txt must survive crash in SQLite"
        );

        // Step 4: simulate process restart with a brand-new CloudService and
        // run bidirectional full sync.
        let mut svc_restart = CloudService::new();
        svc_restart.force_packaged_download_guard = true;
        svc_restart.init(config.clone()).await;
        let restart_res = svc_restart
            .perform_full_sync_with_provider(&mut remote)
            .await
            .unwrap();
        assert!(restart_res.errors.is_empty(), "{:?}", restart_res.errors);
        assert!(
            remote.state().deletes.is_empty(),
            "crash between renames MUST NEVER propagate DeleteRemote on restart: {:?}",
            remote.state().deletes
        );
        assert_eq!(
            remote
                .state()
                .files
                .get("/remote/target.txt")
                .map(|(b, _)| b.as_slice()),
            Some(b"REMOTE-V2".as_slice()),
            "remote copy of target.txt must remain intact"
        );
        assert_eq!(
            std::fs::read(&target_path).unwrap(),
            b"REMOTE-V2",
            "restart must cleanly download REMOTE-V2 into target.txt"
        );
        assert_eq!(std::fs::read(&keep_path).unwrap(), b"SIBLING-KEEP");
        // Backup artifact was NEVER uploaded to remote and remains recoverable on disk.
        assert!(
            !remote
                .state()
                .files
                .keys()
                .any(|k| k.contains(".aeroftp_bak_") || k.contains(".aeroftp_dl_")),
            "internal backup/staging artifacts must never be uploaded to remote: {:?}",
            remote.state().files.keys().collect::<Vec<_>>()
        );
        assert!(
            crash_backups[0].path().exists(),
            "recoverable backup file must remain intact on disk"
        );
        assert_eq!(std::fs::read(crash_backups[0].path()).unwrap(), b"LOCAL-V1");
        // Active recovery fence is retired after verified recovery commit.
        let recovered_idx = crate::sync::load_sync_index(&local_str, &config.remote_folder)
            .unwrap()
            .expect("recovered SQLite index");
        assert!(recovered_idx.files.contains_key("target.txt"));
        assert!(
            !recovered_idx.pending_recovery_keys.contains("target.txt"),
            "active recovery fence should retire cleanly once recovery download commits"
        );
        crate::sync::remove_sync_index(&local_str, &config.remote_folder);
    });
}

/// P1 regression (symmetric packaged-only artifact reservation):
/// - Unpackaged (MSI/NSIS/portable): a previously synced user file named
///   `.aeroftp_bak_report.aerotmp` with a sibling `keep.txt` MUST NOT be hidden
///   locally or deleted remotely; unpackaged bidirectional full + incremental
///   sync keeps working identically to pre-1D behavior.
/// - Packaged (MSIX): `.aeroftp_bak_*.aerotmp` and `.aeroftp_dl_*.aerotmp` are
///   reserved SYMMETRICALLY across local scan, remote scan, incremental plan,
///   and comparison BEFORE `.aeroignore` negations (`!.aeroftp_bak_report.aerotmp`),
///   so a pre-existing baseline + sibling file NEVER triggers `DeleteRemote`
///   even if the local file is absent and `.aeroignore` negates it.
#[test]
fn packaged_download_artifact_reservation_is_symmetric_and_leaves_unpackaged_intact() {
    let _store = StoreProofs::hold();
    run_with_isolated_sync_index(|| async {
        // Part A: Unpackaged bidirectional pair with pre-existing baseline for
        // `.aeroftp_bak_report.aerotmp` + sibling `keep.txt`.
        let root_unpkg = tempfile::tempdir().unwrap();
        let mut cfg_unpkg = pair(root_unpkg.path());
        cfg_unpkg.sync_direction = CompareDirection::Bidirectional;
        cfg_unpkg.preserve_remote_deletes = false;
        let local_unpkg = cfg_unpkg.local_folder.to_string_lossy().to_string();

        let bak_name = ".aeroftp_bak_report.aerotmp";
        let bak_path = root_unpkg.path().join(bak_name);
        let keep_path = root_unpkg.path().join("keep.txt");
        std::fs::write(&bak_path, b"USER-REPORT-V1").unwrap();
        std::fs::write(&keep_path, b"SIBLING").unwrap();
        set_mtime(&bak_path, SYNCED_AT);
        set_mtime(&keep_path, SYNCED_AT);

        let mut remote_unpkg = MemRemote::new();
        let mut init_unpkg = empty_index(&cfg_unpkg);
        synced(
            &mut init_unpkg,
            &remote_unpkg,
            root_unpkg.path(),
            bak_name,
            b"USER-REPORT-V1",
        );
        synced(
            &mut init_unpkg,
            &remote_unpkg,
            root_unpkg.path(),
            "keep.txt",
            b"SIBLING",
        );
        crate::sync::save_sync_index(&init_unpkg).unwrap();

        // Unpackaged full sync: ZERO deletes, file stays intact on both sides.
        let svc_unpkg = CloudService::new();
        assert!(!svc_unpkg.force_packaged_download_guard);
        svc_unpkg.init(cfg_unpkg.clone()).await;
        let res_unpkg = svc_unpkg
            .perform_full_sync_with_provider(&mut remote_unpkg)
            .await
            .unwrap();
        assert!(res_unpkg.errors.is_empty(), "{:?}", res_unpkg.errors);
        assert!(
            remote_unpkg.state().deletes.is_empty(),
            "unpackaged sync must NEVER delete baselined .aeroftp_bak_report.aerotmp: {:?}",
            remote_unpkg.state().deletes
        );
        assert_eq!(
            remote_unpkg
                .state()
                .files
                .get("/remote/.aeroftp_bak_report.aerotmp")
                .map(|(b, _)| b.as_slice()),
            Some(b"USER-REPORT-V1".as_slice())
        );

        // Editing `.aeroftp_bak_report.aerotmp` on unpackaged syncs normally (incremental + full).
        std::fs::write(&bak_path, b"USER-REPORT-V2").unwrap();
        set_mtime(&bak_path, SYNCED_AT + 50);
        let unpkg_inc_prep = plan_with_packaged(
            &cfg_unpkg,
            Some(init_unpkg.clone()),
            &changes(root_unpkg.path(), &[bak_name], &[]),
            EXACT,
            false,
        )
        .unwrap();
        assert!(
            matches!(unpkg_inc_prep, IncrementalPrep::Work { .. }),
            "unpackaged incremental must still sync user files named like .aeroftp_bak_*.aerotmp"
        );
        let res_unpkg_v2 = svc_unpkg
            .perform_full_sync_with_provider(&mut remote_unpkg)
            .await
            .unwrap();
        assert!(res_unpkg_v2.errors.is_empty(), "{:?}", res_unpkg_v2.errors);
        assert_eq!(
            remote_unpkg
                .state()
                .files
                .get("/remote/.aeroftp_bak_report.aerotmp")
                .map(|(b, _)| b.as_slice()),
            Some(b"USER-REPORT-V2".as_slice())
        );
        crate::sync::remove_sync_index(&local_unpkg, &cfg_unpkg.remote_folder);

        // Part B: Packaged (MSIX) bidirectional pair with pre-existing baseline
        // for `.aeroftp_bak_report.aerotmp`, sibling `keep.txt`, AND an explicit
        // `.aeroignore` negation `!.aeroftp_bak_report.aerotmp`.
        let root_pkg = tempfile::tempdir().unwrap();
        let mut cfg_pkg = pair(root_pkg.path());
        cfg_pkg.sync_direction = CompareDirection::Bidirectional;
        cfg_pkg.preserve_remote_deletes = false;
        let local_pkg = cfg_pkg.local_folder.to_string_lossy().to_string();

        // Negation in .aeroignore MUST NOT override packaged reservation!
        std::fs::write(
            root_pkg.path().join(".aeroignore"),
            "!.aeroftp_bak_report.aerotmp\n!.aeroftp_dl_other.aerotmp\n",
        )
        .unwrap();
        let pkg_bak = root_pkg.path().join(bak_name);
        let pkg_keep = root_pkg.path().join("keep.txt");
        std::fs::write(&pkg_bak, b"REMOTE-PREEXISTING").unwrap();
        std::fs::write(&pkg_keep, b"SIBLING").unwrap();
        set_mtime(&pkg_bak, SYNCED_AT);
        set_mtime(&pkg_keep, SYNCED_AT);

        let mut remote_pkg = MemRemote::new();
        let mut init_pkg = empty_index(&cfg_pkg);
        synced(
            &mut init_pkg,
            &remote_pkg,
            root_pkg.path(),
            bak_name,
            b"REMOTE-PREEXISTING",
        );
        synced(
            &mut init_pkg,
            &remote_pkg,
            root_pkg.path(),
            "keep.txt",
            b"SIBLING",
        );
        crate::sync::save_sync_index(&init_pkg).unwrap();

        // Remove the local file so an asymmetric local-only filter would see
        // RemoteOnly + previously_synced -> DeleteRemote!
        std::fs::remove_file(&pkg_bak).unwrap();
        // Also place a local staging file to prove it is never uploaded.
        std::fs::write(
            root_pkg.path().join(".aeroftp_dl_other.aerotmp"),
            b"LOCAL-STAGING",
        )
        .unwrap();

        let mut svc_pkg = CloudService::new();
        svc_pkg.force_packaged_download_guard = true;
        svc_pkg.init(cfg_pkg.clone()).await;
        let res_pkg = svc_pkg
            .perform_full_sync_with_provider(&mut remote_pkg)
            .await
            .unwrap();
        assert!(res_pkg.errors.is_empty(), "{:?}", res_pkg.errors);
        assert!(
            remote_pkg.state().deletes.is_empty(),
            "packaged symmetric reservation must NEVER propagate DeleteRemote: {:?}",
            remote_pkg.state().deletes
        );
        assert_eq!(
            remote_pkg
                .state()
                .files
                .get("/remote/.aeroftp_bak_report.aerotmp")
                .map(|(b, _)| b.as_slice()),
            Some(b"REMOTE-PREEXISTING".as_slice()),
            "remote copy of baselined .aeroftp_bak_report.aerotmp must remain intact"
        );
        assert!(
            !remote_pkg
                .state()
                .files
                .contains_key("/remote/.aeroftp_dl_other.aerotmp"),
            "packaged staging artifact must never be uploaded even under .aeroignore negation"
        );

        // Packaged incremental watcher event on the deleted artifact settles
        // with ZERO work (neither DeleteRemote nor Upload), even under negation!
        let pkg_inc_prep = plan_with_packaged(
            &cfg_pkg,
            Some(init_pkg),
            &changes(
                root_pkg.path(),
                &[bak_name, ".aeroftp_dl_other.aerotmp"],
                &[],
            ),
            EXACT,
            true,
        )
        .unwrap();
        assert!(
            matches!(pkg_inc_prep, IncrementalPrep::Settled { .. }),
            "packaged incremental must symmetrically reserve internal artifacts before .aeroignore negations"
        );
        crate::sync::remove_sync_index(&local_pkg, &cfg_pkg.remote_folder);
    });
}

/// Review of #1749: on a volume without USNs the content of the file a download
/// replaces is read when the download starts, and it stands for the scan only
/// if nothing was saved since. A save that keeps size and date shows by the
/// change time, and the download is refused.
#[test]
fn a_download_does_not_replace_a_file_saved_after_the_scan() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let file = root.path().join("doc.txt");
    std::fs::write(&file, b"edited").unwrap();
    set_mtime(&file, SYNCED_AT);
    let row = crate::sync::FileComparison {
        relative_path: "doc.txt".to_string(),
        local_info: Some(crate::sync::FileInfo {
            name: "doc.txt".to_string(),
            path: file.to_string_lossy().to_string(),
            size: 6,
            modified: std::fs::metadata(&file)
                .unwrap()
                .modified()
                .ok()
                .map(DateTime::<Utc>::from),
            is_dir: false,
            checksum: None,
            checksum_alg: None,
        }),
        baseline_key: None,
        recovery_fence_keys: Vec::new(),
        recovery_fence_tokens: Vec::new(),
        local_relative_path: None,
        remote_relative_path: None,
        name_match_blocked: false,
        status: SyncStatus::RemoteNewer,
        remote_info: None,
        is_dir: false,
        sync_reason: String::new(),
        previously_synced: true,
    };
    let now = CloudService::capture_local_proof(&file).unwrap();
    let svc = CloudService::new();
    // What a scan of such a volume has: no USN and no content.
    let scanned = |change_time| {
        svc.record_local_proof(
            "doc.txt",
            crate::cloud_filter_packaged_policy::VerifiedLocalProof {
                usn: None,
                content_sha256: None,
                change_time,
                ..now
            },
        );
        svc.expected_download_destination_proof(&config, &row, "doc.txt")
    };
    if now.usn.is_none() {
        assert_eq!(scanned(now.change_time), Ok(Some(now)), "setup: unchanged");
    }
    let refused = scanned(Some(1)).expect_err("a file saved since is kept");
    assert!(refused.contains("changed after the scan"), "{refused}");
}

/// N6 regression: when an `Identical` file (via `record_verified_identical_files`)
/// OR an `Identical` directory (via full-scan `SyncStatus::Identical` skip branch)
/// lacks a matching local proof (e.g. edited between metadata collection and
/// proof capture), the engine MUST omit certification AND set BOTH
/// `has_pending_reconciliation = true` and `needs_retry_full_scan = true` on
/// `PairCycleReport`.
#[test]
fn missing_or_mismatched_identical_proof_sets_pending_and_retry_flags() {
    let _store = StoreProofs::hold();
    run_with_isolated_sync_index(|| async {
        // Part A: identical file with stale/mismatched local proof.
        let root = tempfile::tempdir().unwrap();
        let config = pair(root.path());
        let file_path = root.path().join("doc.txt");
        std::fs::write(&file_path, b"v1").unwrap();
        set_mtime(&file_path, SYNCED_AT);

        let svc = CloudService::new();
        svc.init(config.clone()).await;
        // Record a proof whose size does NOT match the scanned FileInfo
        // (simulating an edit between metadata scan and proof capture).
        let stale_proof = crate::cloud_filter_packaged_policy::VerifiedLocalProof {
            size: 999,
            modified_nanos: Some(i128::from(SYNCED_AT) * 1_000_000_000),
            volume_serial: Some(1),
            file_index: Some(42),
            usn: Some(10),
            content_sha256: None,
            change_time: None,
        };
        svc.record_local_proof("doc.txt", stale_proof);
        let scanned_info = crate::sync::FileInfo {
            name: "doc.txt".to_string(),
            path: file_path.to_string_lossy().to_string(),
            size: 2,
            modified: DateTime::<Utc>::from_timestamp(SYNCED_AT, 0),
            is_dir: false,
            checksum: None,
            checksum_alg: None,
        };
        svc.record_verified_identical_files(&[("doc.txt".to_string(), scanned_info.clone())]);

        let report_mismatch = svc.build_full_cycle_report(
            &CloudConfig::default(),
            super::super::SyncOperationResult {
                uploaded: 0,
                downloaded: 0,
                deleted: 0,
                skipped: 0,
                skipped_details: Vec::new(),
                conflicts: 0,
                errors: Vec::new(),
                duration_secs: 0,
                file_details: Vec::new(),
            },
            ProviderScanTraits::of(&MemRemote::new()),
            "pair-mismatch".to_string(),
        );
        assert!(
            report_mismatch.verified_entries.is_empty(),
            "mismatched identical file must never enter verified_entries"
        );
        assert!(
            report_mismatch.has_pending_reconciliation,
            "mismatched identical-file proof must set has_pending_reconciliation"
        );
        assert!(
            report_mismatch.needs_retry_full_scan,
            "mismatched identical-file proof must set needs_retry_full_scan"
        );

        // Part B: identical file with completely MISSING proof (discarded by
        // scan_local_folder because disk changed between metadata and proof).
        svc.reset_cycle_verification_state();
        svc.record_verified_identical_files(&[("doc.txt".to_string(), scanned_info)]);
        let report_missing = svc.build_full_cycle_report(
            &CloudConfig::default(),
            super::super::SyncOperationResult {
                uploaded: 0,
                downloaded: 0,
                deleted: 0,
                skipped: 0,
                skipped_details: Vec::new(),
                conflicts: 0,
                errors: Vec::new(),
                duration_secs: 0,
                file_details: Vec::new(),
            },
            ProviderScanTraits::of(&MemRemote::new()),
            "pair-missing".to_string(),
        );
        assert!(report_missing.verified_entries.is_empty());
        assert!(report_missing.has_pending_reconciliation);
        assert!(report_missing.needs_retry_full_scan);

        // Part C: full-sync identical directory branch with missing local proof
        // (e.g. folder deleted/recreated between scan and proof check).
        let dir_root = tempfile::tempdir().unwrap();
        let dir_cfg = pair(dir_root.path());
        std::fs::create_dir_all(dir_root.path().join("docs")).unwrap();
        let mut remote = MemRemote::new();
        remote.state().dirs.insert("/remote/docs".to_string());

        let svc_dir = CloudService::new();
        svc_dir.init(dir_cfg.clone()).await;
        svc_dir.reset_cycle_verification_state();
        let dir_comparison = crate::sync::FileComparison {
            relative_path: "docs".to_string(),
            local_relative_path: Some("docs".to_string()),
            remote_relative_path: Some("docs".to_string()),
            baseline_key: None,
            is_dir: true,
            status: crate::sync::SyncStatus::Identical,
            local_info: Some(crate::sync::FileInfo {
                name: "docs".to_string(),
                path: dir_root.path().join("docs").to_string_lossy().to_string(),
                size: 0,
                modified: None,
                is_dir: true,
                checksum: None,
                checksum_alg: None,
            }),
            remote_info: None,
            name_match_blocked: false,
            sync_reason: String::new(),
            previously_synced: false,
            recovery_fence_keys: Vec::new(),
            recovery_fence_tokens: Vec::new(),
        };
        assert!(svc_dir.lookup_local_proof("docs").is_none());
        svc_dir.record_verified_identical_comparison(&dir_comparison);
        let report_dir_missing = svc_dir.build_full_cycle_report(
            &CloudConfig::default(),
            super::super::SyncOperationResult {
                uploaded: 0,
                downloaded: 0,
                deleted: 0,
                skipped: 0,
                skipped_details: Vec::new(),
                conflicts: 0,
                errors: Vec::new(),
                duration_secs: 0,
                file_details: Vec::new(),
            },
            ProviderScanTraits::of(&remote),
            "pair-dir-missing".to_string(),
        );
        assert!(
            report_dir_missing.verified_entries.is_empty(),
            "identical directory with missing proof must not enter verified_entries"
        );
        assert!(
            report_dir_missing.has_pending_reconciliation,
            "identical directory with missing proof must set has_pending_reconciliation"
        );
        assert!(
            report_dir_missing.needs_retry_full_scan,
            "identical directory with missing proof must set needs_retry_full_scan"
        );
        let res_ok = svc_dir
            .perform_full_sync_with_provider(&mut remote)
            .await
            .unwrap();
        assert!(res_ok.errors.is_empty(), "{:?}", res_ok.errors);
        crate::sync::remove_sync_index(
            &dir_cfg.local_folder.to_string_lossy(),
            &dir_cfg.remote_folder,
        );
    });
}

/// R3-1 / R3-3 mandatory regression: without NTFS USN, an in-place concurrent
/// edit that changes file content while keeping the EXACT same inode, EXACT
/// same byte length, and EXACT same mtime MUST be rejected by SHA-256 content
/// verification both before backup AND in the post-install verification window.
#[cfg(not(windows))]
#[test]
fn packaged_download_without_usn_rejects_same_size_same_mtime_in_place_content_swap() {
    let _store = StoreProofs::hold();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("secret.bin");
    std::fs::write(&dest, b"AAAA").unwrap();
    set_mtime(&dest, SYNCED_AT);

    // 1. Pre-backup in-place content swap (same inode, same size=4, same mtime):
    let planned_proof = CloudService::capture_local_proof(&dest).unwrap();
    assert!(planned_proof.usn.is_none());
    assert!(planned_proof.content_sha256.is_some());

    // Overwrite IN PLACE (same inode!), then restore the exact original mtime.
    std::fs::write(&dest, b"BBBB").unwrap();
    set_mtime(&dest, SYNCED_AT);
    let after_inplace_edit = CloudService::capture_local_proof(&dest).unwrap();
    assert_eq!(after_inplace_edit.file_index, planned_proof.file_index);
    assert_eq!(after_inplace_edit.size, planned_proof.size);
    assert_eq!(
        after_inplace_edit.modified_nanos,
        planned_proof.modified_nanos
    );
    assert_ne!(
        after_inplace_edit.content_sha256,
        planned_proof.content_sha256
    );

    let staging1 = dir.path().join(".aeroftp_dl_r31.aerotmp");
    std::fs::write(&staging1, b"CCCC").unwrap();
    let mtime = DateTime::<Utc>::from_timestamp(SYNCED_AT + 100, 0);
    let err1 = CloudService::install_staged_download_guarded_unix(
        &staging1,
        &dest,
        Some(planned_proof),
        mtime,
        None,
        None,
        None,
    )
    .unwrap_err();
    assert!(
        err1.message().contains("changed concurrently"),
        "same-inode same-size same-mtime edit without USN must be rejected: {err1:?}"
    );
    assert_eq!(
        std::fs::read(&dest).unwrap(),
        b"BBBB",
        "in-place concurrent edit must be preserved untouched"
    );

    // 2. Post-install window in-place content swap (same inode, same size=4, same mtime):
    let expected2 = CloudService::capture_local_proof(&dest).unwrap();
    let staging2 = dir.path().join(".aeroftp_dl_r33.aerotmp");
    std::fs::write(&staging2, b"DDDD").unwrap();
    let dest_c = dest.clone();
    let mut post_inplace_swap = move || {
        // Modify promoted destination IN PLACE with same length and restore mtime!
        let m = std::fs::metadata(&dest_c).unwrap().modified().unwrap();
        std::fs::write(&dest_c, b"EEEE").unwrap();
        filetime::set_file_mtime(&dest_c, filetime::FileTime::from_system_time(m)).unwrap();
        Ok(())
    };
    let err2 = CloudService::install_staged_download_guarded_unix(
        &staging2,
        &dest,
        Some(expected2),
        mtime,
        None,
        None,
        Some(&mut post_inplace_swap),
    )
    .unwrap_err();
    match &err2 {
        crate::cloud_filter_packaged_policy::TransactionalReplaceError::Unrecovered {
            backup_path: Some(bp),
            ..
        } => {
            assert_eq!(
                std::fs::read(bp).unwrap(),
                b"BBBB",
                "backup must be preserved on post-install content mismatch"
            );
            let _ = std::fs::remove_file(bp);
        }
        other => panic!("expected Unrecovered with preserved backup, got {other:?}"),
    }
    assert_eq!(std::fs::read(&dest).unwrap(), b"EEEE");
}

/// R3-7 mandatory regression: two simultaneous interrupted download replaces in
/// the SAME directory persist their own exact backup paths in SQLite
/// `intent_backup` before the first rename; on restart, each recovered file is
/// associated EXCLUSIVELY with its own backup (zero cross-attribution, zero
/// remote deletions, both backups preserved intact).
#[cfg(not(windows))]
#[test]
fn two_simultaneous_crash_recoveries_in_same_dir_map_each_file_exclusively_to_its_own_backup() {
    let _store = StoreProofs::hold();
    run_with_isolated_sync_index(|| async {
        // Deterministic 2-crash sequence in the SAME directory:
        // Crash 1 on `z_second.txt` (updated first), Crash 2 on `a_first.txt`
        // (sorted BEFORE `z_second.txt`, so Crash 2 hits `a_first.txt` BEFORE
        // `z_second.txt` recovers, leaving BOTH fenced & backed up together!).
        let root2 = tempfile::tempdir().unwrap();
        let mut cfg2 = pair(root2.path());
        cfg2.sync_direction = CompareDirection::Bidirectional;
        let first_p = root2.path().join("a_first.txt");
        let second_p = root2.path().join("z_second.txt");
        let keep_p = root2.path().join("m_keep.txt");
        std::fs::write(&first_p, b"first-orig").unwrap();
        std::fs::write(&second_p, b"second-orig").unwrap();
        std::fs::write(&keep_p, b"keep-orig").unwrap();
        set_mtime(&first_p, SYNCED_AT);
        set_mtime(&second_p, SYNCED_AT);
        set_mtime(&keep_p, SYNCED_AT);

        let mut remote2 = MemRemote::new();
        remote2.put("/remote/a_first.txt", b"first-orig", SYNCED_AT);
        remote2.put("/remote/z_second.txt", b"second-orig", SYNCED_AT);
        remote2.put("/remote/m_keep.txt", b"keep-orig", SYNCED_AT);

        let svc0 = CloudService::new();
        svc0.init(cfg2.clone()).await;
        assert!(svc0
            .perform_full_sync_with_provider(&mut remote2)
            .await
            .unwrap()
            .errors
            .is_empty());

        // Crash 1: only z_second.txt changes on remote.
        remote2.put("/remote/z_second.txt", b"second-v2", SYNCED_AT + 100);
        {
            let cfg_c1 = cfg2.clone();
            let mut remote_c1 = remote2.clone();
            let crash1 = std::thread::spawn(move || {
                let _store = StoreProofs::hold();
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("crash1 runtime")
                    .block_on(async move {
                        let mut svc_c1 = CloudService::new();
                        svc_c1.force_packaged_download_guard = true;
                        svc_c1.simulate_crash_between_download_renames = true;
                        svc_c1.init(cfg_c1).await;
                        let _ = svc_c1.perform_full_sync_with_provider(&mut remote_c1).await;
                    });
            })
            .join();
            assert!(
                crash1.is_err(),
                "crash 1 must unwind between the two renames"
            );
        }
        assert!(!second_p.exists());
        let bak_second = std::fs::read_dir(root2.path())
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(".aeroftp_bak_"))
            })
            .expect("z_second backup must exist");
        assert_eq!(std::fs::read(&bak_second).unwrap(), b"second-orig");

        // Crash 2: a_first.txt changes on remote (sorts BEFORE z_second.txt!).
        remote2.put("/remote/a_first.txt", b"first-v2", SYNCED_AT + 120);
        {
            let cfg_c2 = cfg2.clone();
            let mut remote_c2 = remote2.clone();
            let crash2 = std::thread::spawn(move || {
                let _store = StoreProofs::hold();
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("crash2 runtime")
                    .block_on(async move {
                        let mut svc_c2 = CloudService::new();
                        svc_c2.force_packaged_download_guard = true;
                        svc_c2.simulate_crash_between_download_renames = true;
                        svc_c2.init(cfg_c2).await;
                        let _ = svc_c2.perform_full_sync_with_provider(&mut remote_c2).await;
                    });
            })
            .join();
            assert!(
                crash2.is_err(),
                "crash 2 must unwind between the two renames"
            );
        }
        assert!(!first_p.exists());
        let bak_first = std::fs::read_dir(root2.path())
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p != &bak_second
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with(".aeroftp_bak_"))
            })
            .expect("a_first backup must exist alongside z_second backup");
        assert_eq!(std::fs::read(&bak_first).unwrap(), b"first-orig");

        // Capture the active fence tokens BEFORE recovery retires them so we
        // can also assert SQLite `intent_backup` garbage collection after commit.
        let local_str = cfg2.local_folder.to_string_lossy().to_string();
        let active_tokens_before: Vec<String> =
            crate::sync::snapshot_sync_intents(&local_str, &cfg2.remote_folder)
                .unwrap()
                .into_values()
                .collect();
        assert_eq!(
            crate::sync::lookup_sync_intent_backups(
                &local_str,
                &cfg2.remote_folder,
                &active_tokens_before
            )
            .unwrap()
            .len(),
            2,
            "both backup mappings must be persisted in SQLite intent_backup before recovery"
        );

        // Restart and recover BOTH files simultaneously in one full sync!
        let mut svc_rec = CloudService::new();
        svc_rec.force_packaged_download_guard = true;
        svc_rec.init(cfg2.clone()).await;
        let res_rec = svc_rec
            .perform_full_sync_with_provider(&mut remote2)
            .await
            .unwrap();
        assert!(res_rec.errors.is_empty(), "{:?}", res_rec.errors);
        assert_eq!(
            res_rec.deleted, 0,
            "neither fenced file may be deleted remotely"
        );
        assert_eq!(std::fs::read(&first_p).unwrap(), b"first-v2");
        assert_eq!(std::fs::read(&second_p).unwrap(), b"second-v2");

        // After recovery committed and retired both fences, obsolete SQLite
        // `intent_backup` rows MUST be garbage-collected transactionally.
        assert!(
            crate::sync::lookup_sync_intent_backups(
                &local_str,
                &cfg2.remote_folder,
                &active_tokens_before
            )
            .unwrap()
            .is_empty(),
            "obsolete intent_backup rows must be cleaned up once fences retire"
        );

        // Also verify orphan GC when a newer intent supersedes an older token
        // on the same path before a subsequent index save.
        let tok_old = crate::sync::begin_sync_intents(
            &local_str,
            &cfg2.remote_folder,
            &["orphan.txt".to_string()],
        )
        .unwrap();
        crate::sync::record_sync_intent_backup(
            &local_str,
            &cfg2.remote_folder,
            &tok_old,
            "/tmp/.aeroftp_bak_orphan.aerotmp",
        )
        .unwrap();
        let tok_new = crate::sync::begin_sync_intents(
            &local_str,
            &cfg2.remote_folder,
            &["orphan.txt".to_string()],
        )
        .unwrap();
        assert_ne!(tok_old, tok_new);
        let idx = crate::sync::load_sync_index(&local_str, &cfg2.remote_folder)
            .unwrap()
            .unwrap();
        crate::sync::save_sync_index_with_intents(&idx, &tok_new).unwrap();
        assert!(
            crate::sync::lookup_sync_intent_backups(&local_str, &cfg2.remote_folder, &tok_old)
                .unwrap()
                .is_empty(),
            "superseded orphan intent_backup row must be garbage-collected on save"
        );

        let report_rec = svc_rec.build_full_cycle_report(
            &cfg2,
            res_rec,
            ProviderScanTraits::of(&remote2),
            "pair-two-crash".to_string(),
        );
        let bak_first_str = bak_first.to_string_lossy().to_string();
        let bak_second_str = bak_second.to_string_lossy().to_string();
        assert_eq!(
            report_rec.preserved_backups.len(),
            2,
            "expected exactly two 1-to-1 preserved backup mappings: {:?}",
            report_rec.preserved_backups
        );
        assert!(
            report_rec
                .preserved_backups
                .contains(&("a_first.txt".to_string(), bak_first_str.clone())),
            "a_first.txt must map exclusively to its own backup: {:?}",
            report_rec.preserved_backups
        );
        assert!(
            report_rec
                .preserved_backups
                .contains(&("z_second.txt".to_string(), bak_second_str.clone())),
            "z_second.txt must map exclusively to its own backup: {:?}",
            report_rec.preserved_backups
        );
        // Zero cross-attribution!
        assert!(!report_rec
            .preserved_backups
            .contains(&("a_first.txt".to_string(), bak_second_str)));
        assert!(!report_rec
            .preserved_backups
            .contains(&("z_second.txt".to_string(), bak_first_str)));
        // Both original backup copies stay intact on disk for user recovery.
        assert_eq!(std::fs::read(&bak_first).unwrap(), b"first-orig");
        assert_eq!(std::fs::read(&bak_second).unwrap(), b"second-orig");

        crate::sync::remove_sync_index(&cfg2.local_folder.to_string_lossy(), &cfg2.remote_folder);
    });
}

/// R3-7 P2 regression: simulate a crash AFTER download promotion and BEFORE
/// backup discard / fence retirement (so BOTH the destination file AND its
/// `.aeroftp_bak_*.aerotmp` backup exist on disk while the fence is still
/// active), then verify that recovery via ALL THREE conflict strategies
/// (`PreferRemote`, `PreferLocal`, and `KeepBoth`) preserves and reports the
/// exact original backup reference despite token replacement and SQLite GC.
#[cfg(not(windows))]
#[test]
fn post_promotion_crash_recovery_preserves_backup_notice_across_prefer_remote_prefer_local_and_keep_both(
) {
    let _store = StoreProofs::hold();
    use crate::cloud_config::ConflictStrategy;

    run_with_isolated_sync_index(|| async {
        for (label, strategy) in [
            ("PreferRemote", ConflictStrategy::PreferRemote),
            ("PreferLocal", ConflictStrategy::PreferLocal),
            ("KeepBoth", ConflictStrategy::KeepBoth),
        ] {
            let root = tempfile::tempdir().unwrap();
            let mut cfg = pair(root.path());
            cfg.sync_direction = CompareDirection::Bidirectional;
            cfg.conflict_strategy = strategy;

            let target = root.path().join("report.txt");
            let sibling = root.path().join("other.txt");
            std::fs::write(&target, b"local-orig").unwrap();
            std::fs::write(&sibling, b"other-v1").unwrap();
            set_mtime(&target, SYNCED_AT);
            set_mtime(&sibling, SYNCED_AT);

            let mut remote = MemRemote::new();
            remote.put("/remote/report.txt", b"local-orig", SYNCED_AT);
            remote.put("/remote/other.txt", b"other-v1", SYNCED_AT);

            // 1. Establish initial baseline.
            let svc_init = CloudService::new();
            svc_init.init(cfg.clone()).await;
            assert!(svc_init
                .perform_full_sync_with_provider(&mut remote)
                .await
                .unwrap()
                .errors
                .is_empty());

            // 2. Simulate post-promotion crash:
            //    - Active fence token + exact backup_path recorded in SQLite.
            //    - Prior baseline dropped for `report.txt` while fence stays active.
            //    - Original bytes moved to `bak_path`, promoted download ALREADY
            //      landed at `target`, crash happened BEFORE discard_backup/retire.
            let local_str = cfg.local_folder.to_string_lossy().to_string();
            let bak_path = root.path().join(format!(".aeroftp_bak_{label}.aerotmp"));
            let bak_str = bak_path.to_string_lossy().to_string();
            let fence_tok = crate::sync::begin_sync_intents(
                &local_str,
                &cfg.remote_folder,
                &["report.txt".to_string()],
            )
            .unwrap();
            crate::sync::record_sync_intent_backup(
                &local_str,
                &cfg.remote_folder,
                &fence_tok,
                &bak_str,
            )
            .unwrap();
            let mut idx = crate::sync::load_sync_index(&local_str, &cfg.remote_folder)
                .unwrap()
                .unwrap();
            idx.files.remove("report.txt");
            crate::sync::save_sync_index_keeping_active_fences(&idx, &fence_tok).unwrap();

            std::fs::rename(&target, &bak_path).unwrap();
            std::fs::write(&target, b"promoted-v2").unwrap();
            set_mtime(&target, SYNCED_AT + 100);
            // Remote has v3 so all three strategies actively resolve Conflict.
            remote.put("/remote/report.txt", b"remote-v3", SYNCED_AT + 200);

            // 3. Restart and recover under `strategy`.
            let mut svc_rec = CloudService::new();
            svc_rec.force_packaged_download_guard = true;
            svc_rec.init(cfg.clone()).await;
            let res_rec = svc_rec
                .perform_full_sync_with_provider(&mut remote)
                .await
                .unwrap();
            assert!(
                res_rec.errors.is_empty(),
                "strategy={label}: {:?}",
                res_rec.errors
            );
            assert_eq!(res_rec.deleted, 0, "strategy={label}: zero remote deletes");

            let report = svc_rec.build_full_cycle_report(
                &cfg,
                res_rec,
                ProviderScanTraits::of(&remote),
                format!("pair-{label}"),
            );
            assert!(
                report
                    .preserved_backups
                    .contains(&("report.txt".to_string(), bak_str.clone())),
                "strategy={label} MUST report the pre-existing backup despite token replacement/direction: {:?}",
                report.preserved_backups
            );
            // Physical original backup remains intact on disk.
            assert_eq!(
                std::fs::read(&bak_path).unwrap(),
                b"local-orig",
                "strategy={label}: preserved backup bytes must remain untouched"
            );
            // Verify actual sync direction outcome.
            match label {
                "PreferRemote" => {
                    assert_eq!(std::fs::read(&target).unwrap(), b"remote-v3");
                }
                "PreferLocal" => {
                    assert_eq!(std::fs::read(&target).unwrap(), b"promoted-v2");
                    assert_eq!(
                        remote.state().files.get("/remote/report.txt").unwrap().0,
                        b"promoted-v2"
                    );
                }
                "KeepBoth" => {
                    assert_eq!(std::fs::read(&target).unwrap(), b"remote-v3");
                }
                _ => unreachable!(),
            }
            // Obsolete SQLite mapping for `fence_tok` is cleaned up once retired.
            assert!(
                crate::sync::lookup_sync_intent_backups(&local_str, &cfg.remote_folder, &fence_tok)
                    .unwrap()
                    .is_empty(),
                "strategy={label}: retired fence backup mapping must be GC'd"
            );

            crate::sync::remove_sync_index(&local_str, &cfg.remote_folder);
        }

        // 4. Also verify the `Identical` settle path when a comparison carries
        //    `recovery_fence_tokens` and its backup still exists on disk.
        {
            let root = tempfile::tempdir().unwrap();
            let cfg = pair(root.path());
            let target = root.path().join("same.txt");
            let bak = root.path().join(".aeroftp_bak_identical.aerotmp");
            let bak_str = bak.to_string_lossy().to_string();
            let local_str = cfg.local_folder.to_string_lossy().to_string();
            std::fs::write(&target, b"same-bytes").unwrap();
            std::fs::write(&bak, b"prior-orig").unwrap();
            set_mtime(&target, SYNCED_AT);

            let tok = crate::sync::begin_sync_intents_with_backup(
                &local_str,
                &cfg.remote_folder,
                &["same.txt".to_string()],
                &[],
                Some(&bak_str),
            )
            .unwrap();

            let svc = CloudService::new();
            svc.init(cfg.clone()).await;
            let mut remote = MemRemote::new();
            let cmp = crate::sync::FileComparison {
                relative_path: "same.txt".to_string(),
                local_relative_path: Some("same.txt".to_string()),
                remote_relative_path: Some("same.txt".to_string()),
                baseline_key: None,
                is_dir: false,
                status: crate::sync::SyncStatus::Identical,
                local_info: Some(crate::sync::FileInfo {
                    name: "same.txt".to_string(),
                    path: target.to_string_lossy().to_string(),
                    size: 10,
                    modified: DateTime::<Utc>::from_timestamp(SYNCED_AT, 0),
                    is_dir: false,
                    checksum: None,
                    checksum_alg: None,
                }),
                remote_info: None,
                name_match_blocked: false,
                sync_reason: String::new(),
                previously_synced: false,
                recovery_fence_keys: vec!["same.txt".to_string()],
                recovery_fence_tokens: tok.clone(),
            };
            let action = svc
                .process_comparison_with_provider(
                    &mut remote,
                    &cfg,
                    &cmp,
                    super::super::UpdatePolicy::default(),
                )
                .await
                .unwrap();
            assert_eq!(action, crate::sync::SyncAction::Skip);
            assert_eq!(
                svc.take_merged_preserved_backups(&cfg),
                vec![("same.txt".to_string(), bak_str.clone())],
                "Identical settle with recovery_fence_tokens must emit preserved backup notice"
            );
            let _ = crate::sync::ack_recovery_backup_notices(&[("same.txt".to_string(), bak_str)]);
            crate::sync::remove_sync_index(&local_str, &cfg.remote_folder);
        }
    });
}

/// Round 4 regressions (R4-1, R4-2, R4-4):
/// 1. Native `bulk_upload` in full scan reports preserved backups for a
///    `PreferLocal` recovery joined with a sibling upload, surfaces them in
///    `CloudService::completion_payload` (`Sync Now`), and keeps them durable
///    in SQLite until explicit UI ack.
/// 2. Native `bulk_upload` in an incremental pass captures and reports the
///    exact preserved backup for a `PreferLocal` recovery.
/// 3. An `UNSETTLED` bulk upload (`update_only`, local file modified mid-send)
///    is NOT treated as a settled recovery and emits zero backup notices while
///    leaving the recovery fence active.
/// 4. `DeleteLocal` sets `wrote_local_files = true` while pure `Upload` leaves
///    `wrote_local_files = false`.
#[cfg(not(windows))]
#[test]
fn round4_bulk_recovery_full_incremental_unsettled_sync_now_and_delete_local_mutation() {
    let _store = StoreProofs::hold();
    run_with_isolated_sync_index(|| async {
        // --- Case 1: Full-scan bulk recovery + Sync Now completion_payload + durable notice until UI ack ---
        {
            let root = tempfile::tempdir().unwrap();
            let mut cfg = pair(root.path());
            cfg.sync_direction = CompareDirection::Bidirectional;
            cfg.conflict_strategy = crate::cloud_config::ConflictStrategy::PreferLocal;
            let local_str = cfg.local_folder.to_string_lossy().into_owned();

            let fenced_p = root.path().join("fenced.txt");
            let peer_p = root.path().join("peer.txt");
            let bak_p = root.path().join(".aeroftp_bak_fenced_r4.aerotmp");
            std::fs::write(&fenced_p, b"local-fenced-v2").unwrap();
            std::fs::write(&peer_p, b"local-peer-v2").unwrap();
            std::fs::write(&bak_p, b"local-fenced-v0").unwrap();
            set_mtime(&fenced_p, SYNCED_AT + 50);
            set_mtime(&peer_p, SYNCED_AT + 50);
            let bak_s = bak_p.to_string_lossy().into_owned();

            let tok = crate::sync::begin_sync_intents_with_backup(
                &local_str,
                &cfg.remote_folder,
                &["fenced.txt".to_string()],
                &[],
                Some(&bak_s),
            )
            .unwrap();
            assert_eq!(tok.len(), 1);

            let mut remote = MemRemote::new();
            remote.state().bulk = true;
            remote.put("/remote/fenced.txt", b"remote-fenced-v1", SYNCED_AT + 20);

            let svc = CloudService::new();
            svc.init(cfg.clone()).await;
            let res = svc
                .perform_full_sync_with_provider(&mut remote)
                .await
                .unwrap();
            assert!(res.errors.is_empty(), "errors: {:?}", res.errors);
            assert!(
                !remote.state().bulks.is_empty(),
                "full scan must execute native bulk_upload for the two uploads"
            );
            let reported = svc.take_merged_preserved_backups(&cfg);
            assert_eq!(
                reported,
                vec![("fenced.txt".to_string(), bak_s.clone())],
                "bulk_upload PreferLocal recovery must emit preserved backup"
            );
            // Sync Now completion payload carries snake_case `preserved_backups`.
            let payload = CloudService::completion_payload(&cfg, &res, true, &reported);
            assert_eq!(
                payload["preserved_backups"],
                serde_json::json!([{
                    "originalPath": "fenced.txt",
                    "backupPath": bak_s.clone(),
                }]),
                "Sync Now completion payload must carry preserved_backups"
            );
            // Survives in SQLite until explicit UI ack (simulates crash before UI delivery).
            assert_eq!(
                crate::sync::list_pending_recovery_backup_notices(&local_str, &cfg.remote_folder)
                    .unwrap(),
                vec![("fenced.txt".to_string(), bak_s.clone())]
            );
            assert_eq!(
                crate::sync::ack_recovery_backup_notices(&[(
                    "fenced.txt".to_string(),
                    bak_s.clone()
                )])
                .unwrap(),
                1
            );
            assert!(crate::sync::list_pending_recovery_backup_notices(
                &local_str,
                &cfg.remote_folder
            )
            .unwrap()
            .is_empty());

            // Repeat recovery after ACK + restart while an active fence still points to
            // the same backup: authoritative SQLite acked=1 MUST suppress re-emission in
            // BOTH `take_merged_preserved_backups` and `completion_payload` (no in-memory
            // cache bypass).
            let _ = crate::sync::begin_sync_intents_with_backup(
                &local_str,
                &cfg.remote_folder,
                &["fenced.txt".to_string()],
                &[],
                Some(&bak_s),
            )
            .unwrap();
            std::fs::write(&fenced_p, b"local-fenced-v3").unwrap();
            set_mtime(&fenced_p, SYNCED_AT + 160);
            remote.put("/remote/fenced.txt", b"remote-fenced-v2", SYNCED_AT + 100);
            let svc_repeat = CloudService::new();
            svc_repeat.init(cfg.clone()).await;
            let res_repeat = svc_repeat
                .perform_full_sync_with_provider(&mut remote)
                .await
                .unwrap();
            assert!(
                res_repeat.errors.is_empty(),
                "errors: {:?}",
                res_repeat.errors
            );
            let repeat_backups = svc_repeat.take_merged_preserved_backups(&cfg);
            assert!(
                repeat_backups.is_empty(),
                "already-ACKed backup must NEVER re-enter UI payload on repeat recovery: {:?}",
                repeat_backups
            );
            let repeat_payload =
                CloudService::completion_payload(&cfg, &res_repeat, true, &repeat_backups);
            assert!(
                repeat_payload.get("preserved_backups").is_none(),
                "completion_payload must omit preserved_backups when already ACKed"
            );
            crate::sync::remove_sync_index(&local_str, &cfg.remote_folder);
        }

        // --- Case 2: Incremental bulk recovery ---
        {
            let root = tempfile::tempdir().unwrap();
            let mut cfg = pair(root.path());
            cfg.sync_direction = CompareDirection::Bidirectional;
            cfg.conflict_strategy = crate::cloud_config::ConflictStrategy::PreferLocal;
            let local_str = cfg.local_folder.to_string_lossy().into_owned();

            let fenced_p = root.path().join("fenced.txt");
            let peer_p = root.path().join("peer.txt");
            std::fs::write(&fenced_p, b"orig-fenced").unwrap();
            std::fs::write(&peer_p, b"orig-peer").unwrap();
            set_mtime(&fenced_p, SYNCED_AT);
            set_mtime(&peer_p, SYNCED_AT);

            let mut remote = MemRemote::new();
            remote.put("/remote/fenced.txt", b"orig-fenced", SYNCED_AT);
            remote.put("/remote/peer.txt", b"orig-peer", SYNCED_AT);

            let svc0 = CloudService::new();
            svc0.init(cfg.clone()).await;
            assert!(svc0
                .perform_full_sync_with_provider(&mut remote)
                .await
                .unwrap()
                .errors
                .is_empty());

            // Local edits on both files -> prepare incremental work plan first,
            // then attach an active recovery fence + preserved backup to the
            // plan's index so `perform_incremental_sync_with_provider` exercises
            // `capture_observed_recovery_backups` + native `bulk_upload` +
            // `finalize_completed_action` end-to-end.
            std::fs::write(&fenced_p, b"local-inc-v2").unwrap();
            std::fs::write(&peer_p, b"local-peer-v2").unwrap();
            set_mtime(&fenced_p, SYNCED_AT + 120);
            set_mtime(&peer_p, SYNCED_AT + 120);
            remote.put("/remote/fenced.txt", b"remote-inc-v2", SYNCED_AT + 90);
            remote.state().bulk = true;

            let prep = prepare_incremental(
                &cfg,
                &changes(root.path(), &["fenced.txt", "peer.txt"], &[]),
                EXACT,
            )
            .unwrap();
            let IncrementalPrep::Work { mut plan, .. } = prep else {
                panic!("expected incremental work plan for two changed files");
            };
            let bak_p = root.path().join(".aeroftp_bak_inc_r4.aerotmp");
            std::fs::write(&bak_p, b"orig-fenced").unwrap();
            let bak_s = bak_p.to_string_lossy().into_owned();
            let inc_tok = crate::sync::begin_sync_intents_with_backup(
                &local_str,
                &cfg.remote_folder,
                &["fenced.txt".to_string()],
                &[],
                Some(&bak_s),
            )
            .unwrap();
            plan.index.unverified_keys.insert("fenced.txt".to_string());
            plan.index
                .pending_recovery_keys
                .insert("fenced.txt".to_string());
            plan.index
                .pending_recovery_tokens
                .insert("fenced.txt".to_string(), inc_tok[0].clone());
            let svc_inc = CloudService::new();
            svc_inc.init(cfg.clone()).await;
            let run = svc_inc
                .perform_incremental_sync_with_provider(&mut remote, plan, None)
                .await
                .unwrap();
            let IncrementalRun::Done(res, failed) = run else {
                panic!("expected incremental Done");
            };
            assert!(res.errors.is_empty(), "errors: {:?}", res.errors);
            assert!(failed.is_empty(), "failed: {:?}", failed);
            assert!(
                !remote.state().bulks.is_empty(),
                "incremental pass must use native bulk_upload"
            );
            assert_eq!(
                svc_inc.take_merged_preserved_backups(&cfg),
                vec![("fenced.txt".to_string(), bak_s.clone())],
                "incremental bulk_upload recovery must emit exact preserved backup"
            );
            let _ = crate::sync::ack_recovery_backup_notices(&[("fenced.txt".to_string(), bak_s)]);
            crate::sync::remove_sync_index(&local_str, &cfg.remote_folder);
        }

        // --- Case 3: UNSETTLED bulk upload must NOT emit recovery backup notice ---
        {
            let root = tempfile::tempdir().unwrap();
            let mut cfg = pair(root.path());
            cfg.sync_direction = CompareDirection::LocalToRemote;
            cfg.update_only = true;
            cfg.conflict_strategy = crate::cloud_config::ConflictStrategy::PreferLocal;
            let local_str = cfg.local_folder.to_string_lossy().into_owned();

            let unsettled_p = root.path().join("unsettled.txt");
            let peer_p = root.path().join("peer.txt");
            let bak_p = root.path().join(".aeroftp_bak_unsettled_r4.aerotmp");
            std::fs::write(&unsettled_p, b"initial-send-v1").unwrap();
            std::fs::write(&peer_p, b"peer-send-v1").unwrap();
            std::fs::write(&bak_p, b"previous-local-copy").unwrap();
            set_mtime(&unsettled_p, SYNCED_AT + 50);
            set_mtime(&peer_p, SYNCED_AT + 50);
            let bak_s = bak_p.to_string_lossy().into_owned();

            let tok = crate::sync::begin_sync_intents_with_backup(
                &local_str,
                &cfg.remote_folder,
                &["unsettled.txt".to_string()],
                &[],
                Some(&bak_s),
            )
            .unwrap();

            let mut remote = MemRemote::new();
            remote.state().bulk = true;
            remote.state().mutate_during_bulk =
                Some((unsettled_p.clone(), b"mutated-while-uploading-v2".to_vec()));

            let svc = CloudService::new();
            svc.init(cfg.clone()).await;
            let res = svc
                .perform_full_sync_with_provider(&mut remote)
                .await
                .unwrap();
            assert!(
                !remote.state().bulks.is_empty(),
                "must exercise bulk_upload path"
            );
            assert!(
                !res.errors.is_empty(),
                "unsettled upload must surface an error"
            );
            assert!(
                svc.take_preserved_backups().is_empty(),
                "UNSETTLED bulk upload must NOT emit recovery backup as completed"
            );
            assert!(
                crate::sync::list_pending_recovery_backup_notices(&local_str, &cfg.remote_folder)
                    .unwrap()
                    .is_empty(),
                "UNSETTLED bulk upload must NOT transfer recovery notice as completed"
            );
            assert_eq!(
                crate::sync::lookup_sync_intent_backups(&local_str, &cfg.remote_folder, &tok)
                    .unwrap(),
                vec![bak_s],
                "UNSETTLED bulk upload must keep its active intent_backup mapping intact"
            );
            crate::sync::remove_sync_index(&local_str, &cfg.remote_folder);
        }

        // --- Case 4: DeleteLocal sets wrote_local_files=true; pure Upload leaves false ---
        {
            let root = tempfile::tempdir().unwrap();
            let mut cfg = pair(root.path());
            cfg.sync_direction = CompareDirection::Bidirectional;
            cfg.preserve_remote_deletes = false;
            let local_str = cfg.local_folder.to_string_lossy().into_owned();

            let keep_p = root.path().join("keep.txt");
            let gone_p = root.path().join("gone.txt");
            std::fs::write(&keep_p, b"keep-v1").unwrap();
            std::fs::write(&gone_p, b"gone-v1").unwrap();
            set_mtime(&keep_p, SYNCED_AT);
            set_mtime(&gone_p, SYNCED_AT);

            let mut remote = MemRemote::new();

            let svc0 = CloudService::new();
            svc0.init(cfg.clone()).await;
            let res0 = svc0
                .perform_full_sync_with_provider(&mut remote)
                .await
                .unwrap();
            assert!(res0.errors.is_empty(), "errors: {:?}", res0.errors);
            assert_eq!(res0.uploaded, 2);
            assert!(!svc0.take_wrote_local_files());

            // Delete gone.txt on remote -> DeleteLocal mutates local filesystem.
            remote.state().files.remove("/remote/gone.txt");
            let svc_del = CloudService::new();
            svc_del.init(cfg.clone()).await;
            let res_del = svc_del
                .perform_full_sync_with_provider(&mut remote)
                .await
                .unwrap();
            assert!(res_del.errors.is_empty(), "errors: {:?}", res_del.errors);
            assert!(!gone_p.exists(), "DeleteLocal must remove gone.txt");
            assert!(
                svc_del.take_wrote_local_files(),
                "DeleteLocal must mark wrote_local_files=true for shared-root sibling invalidation"
            );

            // Pure local upload must NOT mark wrote_local_files=true.
            std::fs::write(&keep_p, b"keep-v2-upload-only").unwrap();
            set_mtime(&keep_p, SYNCED_AT + 120);
            let svc_up = CloudService::new();
            svc_up.init(cfg.clone()).await;
            let res_up = svc_up
                .perform_full_sync_with_provider(&mut remote)
                .await
                .unwrap();
            assert!(res_up.errors.is_empty(), "errors: {:?}", res_up.errors);
            assert!(res_up.uploaded >= 1 && res_up.downloaded == 0 && res_up.deleted == 0);
            assert!(
                !svc_up.take_wrote_local_files(),
                "pure Upload must leave wrote_local_files=false to avoid scan ping-pong"
            );
            crate::sync::remove_sync_index(&local_str, &cfg.remote_folder);
        }

        // --- Case 5: A folder that cannot be created here is withheld with wrote_local_files=false,
        //             while post-promote verification failure (backup preserved) marks wrote_local_files=true ---
        {
            let root = tempfile::tempdir().unwrap();
            let mut cfg = pair(root.path());
            cfg.sync_direction = CompareDirection::Bidirectional;
            let local_str = cfg.local_folder.to_string_lossy().into_owned();

            // 5a. Regular file blocks directory creation at `blocked_dir`.
            let blocker = root.path().join("blocked_dir");
            std::fs::write(&blocker, b"file-blocks-mkdir").unwrap();
            let svc_dir_err = CloudService::new();
            svc_dir_err.init(cfg.clone()).await;
            let mut remote = MemRemote::new();
            let dir_cmp = crate::sync::FileComparison {
                relative_path: "blocked_dir".to_string(),
                local_relative_path: Some("blocked_dir".to_string()),
                remote_relative_path: Some("blocked_dir".to_string()),
                baseline_key: None,
                is_dir: true,
                status: crate::sync::SyncStatus::RemoteOnly,
                local_info: None,
                remote_info: Some(crate::sync::FileInfo {
                    name: "blocked_dir".to_string(),
                    path: "/remote/blocked_dir".to_string(),
                    size: 0,
                    modified: DateTime::<Utc>::from_timestamp(SYNCED_AT, 0),
                    is_dir: true,
                    checksum: None,
                    checksum_alg: None,
                }),
                name_match_blocked: false,
                sync_reason: String::new(),
                previously_synced: false,
                recovery_fence_keys: Vec::new(),
                recovery_fence_tokens: Vec::new(),
            };
            let dir_res = svc_dir_err
                .process_comparison_with_provider(
                    &mut remote,
                    &cfg,
                    &dir_cmp,
                    super::super::UpdatePolicy::default(),
                )
                .await;
            assert_eq!(dir_res, Ok(SyncAction::Skip));
            assert!(
                !svc_dir_err.take_wrote_local_files(),
                "failed create_dir_all must NOT set wrote_local_files=true"
            );

            // 5b. Packaged transactional download whose promotion succeeds but post-install
            //     verification fails: preserves backup, returns Err, and sets wrote_local_files=true
            //     because the promoted file mutated the local filesystem.
            let doc_p = root.path().join("verify_fail.txt");
            std::fs::write(&doc_p, b"old-local-copy").unwrap();
            set_mtime(&doc_p, SYNCED_AT);
            remote.put(
                "/remote/verify_fail.txt",
                b"new-remote-copy",
                SYNCED_AT + 80,
            );

            let mut svc_post_fail = CloudService::new();
            svc_post_fail.force_packaged_download_guard = true;
            svc_post_fail.simulate_post_promote_verify_failure = true;
            svc_post_fail.init(cfg.clone()).await;
            let res_post_fail = svc_post_fail
                .perform_full_sync_with_provider(&mut remote)
                .await
                .unwrap();
            assert!(
                !res_post_fail.errors.is_empty(),
                "injected post-promote verification failure must report an error"
            );
            assert_eq!(
                std::fs::read(&doc_p).unwrap(),
                b"new-remote-copy",
                "promoted destination bytes are on disk after post-promote verification failure"
            );
            assert!(
                svc_post_fail.take_wrote_local_files(),
                "successful promotion followed by verification failure MUST mark wrote_local_files=true"
            );
            // The previous copy is announced from now on, not only once a later
            // cycle settles the file.
            let kept: Vec<String> = std::fs::read_dir(root.path())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| std::fs::read(path).is_ok_and(|bytes| bytes == b"old-local-copy"))
                .map(|path| path.to_string_lossy().into_owned())
                .collect();
            assert_eq!(
                kept.len(),
                1,
                "setup: the previous copy is on disk: {kept:?}"
            );
            assert_eq!(
                crate::sync::list_pending_recovery_backup_notices(&local_str, &cfg.remote_folder)
                    .unwrap(),
                [("verify_fail.txt".to_string(), kept[0].clone())],
                "the kept copy is announced"
            );

            // 5c. Initially ABSENT destination whose promotion succeeds (backup_path: None)
            //     and post-install verification fails: must still mark wrote_local_files=true
            //     via explicit `destination_mutated: true`.
            let absent_p = root.path().join("absent_verify_fail.txt");
            assert!(!absent_p.exists());
            let mut remote_absent = MemRemote::new();
            remote_absent.put(
                "/remote/absent_verify_fail.txt",
                b"newly-promoted-bytes",
                SYNCED_AT + 90,
            );
            let mut svc_absent_fail = CloudService::new();
            svc_absent_fail.force_packaged_download_guard = true;
            svc_absent_fail.simulate_post_promote_verify_failure = true;
            svc_absent_fail.init(cfg.clone()).await;
            let res_absent_fail = svc_absent_fail
                .perform_full_sync_with_provider(&mut remote_absent)
                .await
                .unwrap();
            assert!(
                !res_absent_fail.errors.is_empty(),
                "post-promote verification failure on absent destination must report an error"
            );
            assert_eq!(
                std::fs::read(&absent_p).unwrap(),
                b"newly-promoted-bytes",
                "promoted file must exist on disk for absent destination"
            );
            assert!(
                svc_absent_fail.take_wrote_local_files(),
                "successful promotion on initially absent destination followed by verify failure MUST mark wrote_local_files=true"
            );
            crate::sync::remove_sync_index(&local_str, &cfg.remote_folder);
        }
    });
}

/// Round 5 regressions for R5-1 (read-only ACK filtering and retry on fallback
/// recovery backup notices) and R5-2 (`KeepBoth` pre-promotion local mutation
/// tracking across initial rename failure, successful rollback, occupied
/// destination, rollback rename failure, and root swap after set-aside).
#[test]
fn round5_fallback_ack_filtering_and_keepboth_pre_promotion_mutations() {
    let _env = crate::test_env::lock();
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let data_dir = tempfile::tempdir().unwrap();
        let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", data_dir.path());
        struct EnvGuard(Option<std::ffi::OsString>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match &self.0 {
                    Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
                    None => std::env::remove_var("XDG_CONFIG_HOME"),
                }
            }
        }
        let _restore = EnvGuard(prev_xdg);

        // --- R5-1a: Pre-existing ACK + SQLite write failure -> 0 re-emissions ---
        // --- R5-1b: New backup + SQLite write failure -> retained in fallback,
        //            then retried into SQLite when writes recover ---
        {
            let root = tempfile::tempdir().unwrap();
            let cfg = pair(root.path());
            let local_str = cfg.local_folder.to_string_lossy().into_owned();
            let bak_acked = root.path().join(".aeroftp_bak_r5_acked.aerotmp");
            let bak_new = root.path().join(".aeroftp_bak_r5_new.aerotmp");
            std::fs::write(&bak_acked, b"acked-copy").unwrap();
            std::fs::write(&bak_new, b"new-copy").unwrap();
            let bak_acked_s = bak_acked.to_string_lossy().into_owned();
            let bak_new_s = bak_new.to_string_lossy().into_owned();

            // Pre-record and ACK `bak_acked` in SQLite.
            crate::sync::record_recovery_backup_notices(
                &local_str,
                &cfg.remote_folder,
                &[("acked.txt".to_string(), bak_acked_s.clone())],
            )
            .unwrap();
            assert_eq!(
                crate::sync::ack_recovery_backup_notices(&[(
                    "acked.txt".to_string(),
                    bak_acked_s.clone()
                )])
                .unwrap(),
                1
            );

            // Simulate SQLite persistence failure during cycle emission.
            let mut svc = CloudService::new();
            svc.simulate_notice_persist_failure = true;
            {
                let mut observed = svc.cycle_observed_recovery_backups.lock().unwrap();
                observed.insert("acked.txt".to_string(), vec![bak_acked_s.clone()]);
                observed.insert("fresh.txt".to_string(), vec![bak_new_s.clone()]);
            }
            svc.emit_observed_recovery_backups(&cfg, "acked.txt");
            svc.emit_observed_recovery_backups(&cfg, "fresh.txt");

            // While writes still fail: `acked.txt` MUST be suppressed, `fresh.txt` MUST remain visible.
            assert_eq!(
                svc.merged_preserved_backups(&cfg),
                vec![("fresh.txt".to_string(), bak_new_s.clone())],
                "pre-ACKed notice must be suppressed on fallback while new notice stays visible"
            );

            // Once DB writes recover: retrying persists `fresh.txt` into SQLite and never resurrects `acked.txt`.
            svc.simulate_notice_persist_failure = false;
            assert_eq!(
                svc.take_merged_preserved_backups(&cfg),
                vec![("fresh.txt".to_string(), bak_new_s.clone())]
            );
            assert_eq!(
                crate::sync::list_pending_recovery_backup_notices(&local_str, &cfg.remote_folder)
                    .unwrap(),
                vec![("fresh.txt".to_string(), bak_new_s.clone())],
                "recovered DB write must persist the previously failed fallback notice"
            );
            let _ = crate::sync::ack_recovery_backup_notices(&[(
                "fresh.txt".to_string(),
                bak_new_s,
            )]);
        }

        // --- R5-1c: Complete DB unavailability (corrupt DB) -> fallback retained ---
        {
            let broken_xdg = tempfile::tempdir().unwrap();
            let prev = std::env::var_os("XDG_CONFIG_HOME");
            std::env::set_var("XDG_CONFIG_HOME", broken_xdg.path());
            let _inner_restore = EnvGuard(prev);

            let db_dir = crate::portable::aeroftp_data_root()
                .unwrap()
                .join("sync-index");
            std::fs::create_dir_all(&db_dir).unwrap();
            std::fs::write(db_dir.join("transfer-intents.sqlite3"), b"corrupt-db-bytes").unwrap();

            let root = tempfile::tempdir().unwrap();
            let cfg = pair(root.path());
            let bak_unavail = root.path().join(".aeroftp_bak_r5_unavail.aerotmp");
            std::fs::write(&bak_unavail, b"unavail-copy").unwrap();
            let bak_unavail_s = bak_unavail.to_string_lossy().into_owned();

            let svc = CloudService::new();
            svc.cycle_observed_recovery_backups
                .lock()
                .unwrap()
                .insert("unavail.txt".to_string(), vec![bak_unavail_s.clone()]);
            svc.emit_observed_recovery_backups(&cfg, "unavail.txt");
            assert_eq!(
                svc.take_merged_preserved_backups(&cfg),
                vec![("unavail.txt".to_string(), bak_unavail_s)],
                "when both DB write and read-only lookup fail, fallback notice must be retained"
            );
        }

        // --- R5-2: KeepBoth pre-promotion local mutation matrix ---
        let build_keepboth_conflict = |root: &std::path::Path, rel: &str| {
            let cfg = CloudConfig {
                conflict_strategy: ConflictStrategy::KeepBoth,
                ..pair(root)
            };
            let local_p = root.join(rel);
            if let Some(parent) = local_p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            let remote = MemRemote::new();
            let mut index = empty_index(&cfg);
            synced(&mut index, &remote, root, rel, b"v1");
            std::fs::write(&local_p, b"local edit").unwrap();
            set_mtime(&local_p, SYNCED_AT + 400);
            remote.put(&format!("/remote/{rel}"), b"remote edit!", SYNCED_AT + 500);
            let plan = work(prep(&cfg, &index, &[rel]));
            (cfg, remote, plan)
        };

        // R5-2a: Initial set-aside rename fails -> wrote_local_files == false.
        {
            let root = tempfile::tempdir().unwrap();
            let (cfg, mut remote, plan) = build_keepboth_conflict(root.path(), "plan.txt");
            let mut svc = CloudService::new();
            svc.fail_keepboth_rename = true;
            svc.init(cfg.clone()).await;
            let run = svc
                .perform_incremental_sync_with_provider(&mut remote, plan, None)
                .await
                .unwrap();
            assert!(!done(run).0.errors.is_empty());
            assert!(
                !svc.take_wrote_local_files(),
                "failed initial KeepBoth rename leaves disk unchanged (wrote_local_files=false)"
            );
        }

        // R5-2b: Download fails + rollback succeeds -> wrote_local_files == false.
        {
            let root = tempfile::tempdir().unwrap();
            let (cfg, mut remote, plan) = build_keepboth_conflict(root.path(), "plan.txt");
            remote.state().refuse_download = true;
            let svc = CloudService::new();
            svc.init(cfg.clone()).await;
            let run = svc
                .perform_incremental_sync_with_provider(&mut remote, plan, None)
                .await
                .unwrap();
            assert!(!done(run).0.errors.is_empty());
            assert_eq!(std::fs::read(root.path().join("plan.txt")).unwrap(), b"local edit");
            assert!(
                !svc.take_wrote_local_files(),
                "KeepBoth rollback restoring original file must keep wrote_local_files=false"
            );
        }

        // R5-2c: Download fails + destination occupied -> wrote_local_files == true, fence stays active.
        {
            let root = tempfile::tempdir().unwrap();
            let (cfg, mut remote, plan) = build_keepboth_conflict(root.path(), "plan.txt");
            let local_str = cfg.local_folder.to_string_lossy().into_owned();
            {
                let mut st = remote.state();
                st.refuse_download = true;
                st.edit_during_download = Some(root.path().join("plan.txt"));
            }
            let svc = CloudService::new();
            svc.init(cfg.clone()).await;
            let run = svc
                .perform_incremental_sync_with_provider(&mut remote, plan, None)
                .await
                .unwrap();
            assert!(!done(run).0.errors.is_empty());
            assert!(
                svc.take_wrote_local_files(),
                "occupied destination leaving KeepBoth conflict copy on disk must set wrote_local_files=true"
            );
            let idx = crate::sync::load_sync_index(&local_str, &cfg.remote_folder)
                .unwrap()
                .unwrap();
            assert!(
                idx.pending_recovery_keys.contains("plan.txt"),
                "unrecovered KeepBoth must keep recovery fence active"
            );
            crate::sync::remove_sync_index(&local_str, &cfg.remote_folder);
        }

        // R5-2d: Download fails + rollback rename fails -> wrote_local_files == true, fence stays active.
        // Not as root, which renames in a read-only folder anyway.
        #[cfg(unix)]
        if crate::cloud_service::baseline_tests::a_folder_can_be_closed() {
            use std::os::unix::fs::PermissionsExt;
            let root = tempfile::tempdir().unwrap();
            let sub = root.path().join("sub");
            std::fs::create_dir_all(&sub).unwrap();
            let (cfg, mut remote, plan) = build_keepboth_conflict(root.path(), "sub/plan.txt");
            let local_str = cfg.local_folder.to_string_lossy().into_owned();
            let sub_lock = sub.clone();
            {
                let mut st = remote.state();
                st.refuse_download = true;
                st.on_download = Some(Box::new(move || {
                    // Make parent directory read-only after set-aside so rollback rename fails.
                    let _ = std::fs::set_permissions(
                        &sub_lock,
                        std::fs::Permissions::from_mode(0o555),
                    );
                }));
            }
            let svc = CloudService::new();
            svc.init(cfg.clone()).await;
            let run = svc
                .perform_incremental_sync_with_provider(&mut remote, plan, None)
                .await
                .unwrap();
            // Restore directory permissions before assertions/cleanup.
            let _ = std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755));
            assert!(!done(run).0.errors.is_empty());
            assert!(
                svc.take_wrote_local_files(),
                "failed KeepBoth rollback rename leaving set-aside copy on disk must set wrote_local_files=true"
            );
            let idx = crate::sync::load_sync_index(&local_str, &cfg.remote_folder)
                .unwrap()
                .unwrap();
            assert!(
                idx.pending_recovery_keys.contains("sub/plan.txt"),
                "failed KeepBoth rollback must keep recovery fence active"
            );
            crate::sync::remove_sync_index(&local_str, &cfg.remote_folder);
        }

        // R5-2e: Root changed after set-aside succeeded -> early exit sets wrote_local_files == true
        //        and keeps recovery fence active. Windows does not rename a folder in
        //        which a download has files open.
        #[cfg(not(windows))]
        {
            let outer = tempfile::tempdir().unwrap();
            let root = outer.path().join("active_root");
            let moved = outer.path().join("moved_root");
            std::fs::create_dir_all(&root).unwrap();
            let (cfg, mut remote, plan) = build_keepboth_conflict(&root, "plan.txt");
            let local_str = cfg.local_folder.to_string_lossy().into_owned();
            let root_for_hook = root.clone();
            let moved_for_hook = moved.clone();
            {
                let mut st = remote.state();
                st.refuse_download = true;
                st.on_download = Some(Box::new(move || {
                    std::fs::rename(&root_for_hook, &moved_for_hook).unwrap();
                    std::fs::create_dir_all(&root_for_hook).unwrap();
                }));
            }
            let svc = CloudService::new();
            svc.init(cfg.clone()).await;
            let run = svc
                .perform_incremental_sync_with_provider(&mut remote, plan, None)
                .await
                .unwrap();
            assert!(!done(run).0.errors.is_empty());
            assert!(
                svc.take_wrote_local_files(),
                "root swap after successful KeepBoth set-aside must set wrote_local_files=true"
            );
            let idx = crate::sync::load_sync_index(&local_str, &cfg.remote_folder)
                .unwrap()
                .unwrap();
            assert!(
                idx.pending_recovery_keys.contains("plan.txt"),
                "root swap after KeepBoth set-aside must keep recovery fence active"
            );
            crate::sync::remove_sync_index(&local_str, &cfg.remote_folder);
        }
    });
}

/// The watcher pass measures a mass deletion as the full scan does: against the
/// files that can cause one, not against the withheld ones.
#[tokio::test]
async fn withheld_files_do_not_hide_a_mass_deletion_from_the_watcher() {
    for (withheld, deletes) in [(0, 8), (30, 0)] {
        let root = tempfile::tempdir().unwrap();
        let config = CloudConfig {
            setup_id: Some("one".into()),
            ..pair(root.path())
        };
        let mut remote = MemRemote::new();
        let mut index = empty_index(&config);
        index.setup_id = Some("one".into());
        let names: Vec<String> = (0..40).map(|i| format!("f{i:02}.txt")).collect();
        for name in &names {
            synced(&mut index, &remote, root.path(), name, b"data");
        }
        index.withheld_keys = names[40 - withheld..].iter().cloned().collect();
        let deleted: Vec<&str> = names[..8].iter().map(String::as_str).collect();
        for name in &deleted {
            std::fs::remove_file(root.path().join(name)).unwrap();
        }
        let prepared = work(prep(&config, &index, &deleted));
        let (run, _) = execute(&config, prepared, &mut remote, None).await;
        let (result, _) = done(run);
        assert_eq!(result.deleted, deletes, "{withheld} withheld");
        assert_eq!(remote.state().files.len(), 40 - deletes as usize);
    }
}

/// AeroCloud stopped before the pass reaches a deletion the watcher saw: the
/// remote copy stays, and its baseline entry with it.
#[tokio::test]
async fn a_stop_holds_back_the_deletes_of_a_watcher_pass() {
    for stopped in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let config = pair(root.path());
        let mut remote = MemRemote::new();
        let mut index = empty_index(&config);
        for name in ["keep.txt", "off.txt"] {
            synced(&mut index, &remote, root.path(), name, b"data");
        }
        std::fs::remove_file(root.path().join("off.txt")).unwrap();
        let plan = work(prep(&config, &index, &["off.txt"]));
        let mut svc = CloudService::new();
        svc.stop = Some(std::sync::Arc::new(move || stopped));
        svc.init(config.clone()).await;
        let (run, saved) = svc
            .execute_incremental(&mut remote, plan, None)
            .await
            .unwrap();
        let (result, failed) = done(run);
        assert!(failed.is_empty() && result.errors.is_empty());
        assert_eq!(result.deleted, u32::from(!stopped));
        assert_eq!(remote.state().files.len(), 1 + usize::from(stopped));
        assert_eq!(saved.files.contains_key("off.txt"), stopped);
    }
}

/// An S3 pair with `doc.txt` and `keep.txt`, both sent with `source` as their
/// time and in the baseline at `SYNCED_AT`. The listing gives `listed`.
fn s3_pair(config: &CloudConfig, source: i64, listed: i64) -> (MemRemote, SyncIndex) {
    let remote = MemRemote::new();
    let mut index = empty_index(config);
    for key in ["doc.txt", "keep.txt"] {
        synced(&mut index, &remote, &config.local_folder, key, b"v1");
        let path = format!("/remote/{key}");
        remote.put(&path, b"v1", listed);
        remote.state().source_times.insert(path, source);
    }
    remote.state().kind = Some(ProviderType::S3);
    (remote, index)
}

/// The full scan stamps a file it downloads with the listed time. `stat` gives
/// the time the object was sent with, which is no change on the server.
#[tokio::test]
async fn an_edit_of_a_file_downloaded_from_s3_is_sent() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let (mut remote, index) = s3_pair(&config, SYNCED_AT - 5_000, SYNCED_AT);
    std::fs::write(root.path().join("doc.txt"), b"edited here").unwrap();

    let plan = work(prep(&config, &index, &["doc.txt"]));
    let (run, _) = execute(&config, plan, &mut remote, None).await;
    let (result, _) = done(run);
    assert_eq!((result.uploaded, result.conflicts), (1, 0));
    assert_eq!(remote.state().files["/remote/doc.txt"].0, b"edited here");
}

#[tokio::test]
async fn a_file_downloaded_from_s3_and_deleted_here_is_deleted_there() {
    for direction in [
        CompareDirection::Bidirectional,
        CompareDirection::LocalToRemote,
    ] {
        let root = tempfile::tempdir().unwrap();
        let config = CloudConfig {
            sync_direction: direction,
            preserve_remote_deletes: false,
            ..pair(root.path())
        };
        let (mut remote, index) = s3_pair(&config, SYNCED_AT - 5_000, SYNCED_AT);
        std::fs::remove_file(root.path().join("doc.txt")).unwrap();

        let plan = work(prep(&config, &index, &["doc.txt"]));
        let (run, saved) = execute(&config, plan, &mut remote, None).await;
        let (result, _) = done(run);
        assert!(result.errors.is_empty(), "{direction:?}");
        assert_eq!(remote.state().deletes, ["/remote/doc.txt"], "{direction:?}");
        assert!(!root.path().join("doc.txt").exists(), "{direction:?}");
        assert!(!saved.files.contains_key("doc.txt"), "{direction:?}");
    }
}

/// The baseline of our own upload holds the time it was sent with. The server
/// stamped that upload by a clock 10 s ahead, past the end of the upload.
#[tokio::test]
async fn an_edit_after_our_upload_to_s3_is_sent_whatever_the_server_clock() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let (mut remote, mut index) = s3_pair(&config, SYNCED_AT, SYNCED_AT + 11);
    for entry in index.files.values_mut() {
        entry.uploaded_at = DateTime::<Utc>::from_timestamp(SYNCED_AT + 1, 0);
    }
    std::fs::write(root.path().join("doc.txt"), b"edited here").unwrap();

    let plan = work(prep(&config, &index, &["doc.txt"]));
    let (run, _) = execute(&config, plan, &mut remote, None).await;
    let (result, _) = done(run);
    assert_eq!((result.uploaded, result.conflicts), (1, 0));
}

#[tokio::test]
async fn an_s3_object_replaced_on_the_server_is_still_a_conflict() {
    let root = tempfile::tempdir().unwrap();
    let config = pair(root.path());
    let (mut remote, index) = s3_pair(&config, SYNCED_AT - 5_000, SYNCED_AT + 500);
    std::fs::write(root.path().join("doc.txt"), b"edited here").unwrap();

    let plan = work(prep(&config, &index, &["doc.txt"]));
    let (run, _) = execute(&config, plan, &mut remote, None).await;
    let (result, _) = done(run);
    assert_eq!((result.uploaded, result.conflicts), (0, 1));
    assert_eq!(remote.state().files["/remote/doc.txt"].0, b"v1");
}

/// A receive-only pair downloads again a file deleted here. The pass leaves it
/// with the listed time, so the full scan after it has nothing to do.
#[test]
fn a_file_the_pass_downloads_from_s3_is_not_downloaded_again_by_the_full_scan() {
    with_isolated_index(async {
        let root = tempfile::tempdir().unwrap();
        let config = CloudConfig {
            sync_direction: CompareDirection::RemoteToLocal,
            ..pair(root.path())
        };
        let (mut remote, index) = s3_pair(&config, SYNCED_AT - 5_000, SYNCED_AT);
        std::fs::remove_file(root.path().join("doc.txt")).unwrap();

        let plan = work(prep(&config, &index, &["doc.txt"]));
        let (run, saved) = execute(&config, plan, &mut remote, None).await;
        assert!(done(run).0.errors.is_empty());
        assert_eq!(remote.state().downloads, ["/remote/doc.txt"]);

        crate::sync::save_sync_index(&saved).unwrap();
        let svc = CloudService::new();
        svc.init(config).await;
        let full = svc.perform_full_sync_with_provider(&mut remote).await;
        let full = full.unwrap();
        assert!(full.errors.is_empty(), "{:?}", full.errors);
        assert_eq!((full.downloaded, full.uploaded, full.conflicts), (0, 0, 0));
        assert_eq!(remote.state().downloads.len(), 1);
    });
}

/// The overlays hand the listed time through: an edit of a downloaded file is
/// sent, not a conflict, in an encrypted and in a compressed folder.
#[tokio::test]
async fn an_edit_of_a_file_downloaded_from_s3_is_sent_through_the_overlays() {
    for encrypted in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let config = CloudConfig {
            compress_enabled: !encrypted,
            ..pair(root.path())
        };
        let remote = MemRemote::new();
        remote.state().kind = Some(ProviderType::S3);
        let mut provider: Box<dyn StorageProvider> = if encrypted {
            Box::new(rclone_overlay(remote.clone()))
        } else {
            Box::new(CompressOverlayProvider::new(Box::new(remote.clone()), 3))
        };
        let local = root.path().join("doc.txt");
        std::fs::write(&local, b"v1").unwrap();
        provider
            .upload(&local.to_string_lossy(), "/remote/doc.txt", None)
            .await
            .unwrap();
        let wire = remote.state().uploads[0].clone();
        {
            let mut state = remote.state();
            state.files.get_mut(&wire).unwrap().1 = SYNCED_AT;
            state.source_times.insert(wire.clone(), SYNCED_AT - 5_000);
        }
        let mut index = empty_index(&config);
        index.files.insert(
            "doc.txt".to_string(),
            SyncIndexEntry {
                size: 2,
                modified: DateTime::<Utc>::from_timestamp(SYNCED_AT, 0),
                is_dir: false,
                uploaded_at: None,
            },
        );
        std::fs::write(&local, b"edited here").unwrap();

        let hints = IncrementalHints {
            compare_size: encrypted,
        };
        let changed = changes(root.path(), &["doc.txt"], &[]);
        let plan = work(plan(&config, Some(index), &changed, hints).unwrap());
        let (run, _) = execute(&config, plan, &mut *provider, None).await;
        let (result, _) = done(run);
        let label = format!("encrypted: {encrypted}");
        assert_eq!((result.uploaded, result.conflicts), (1, 0), "{label}");
        assert_eq!(remote.state().uploads, [wire.clone(), wire], "{label}");
    }
}

/// The setup window writes the chosen folder with a last `/`. A full scan then
/// asked S3 for `cloud//both.txt`, another object, and downloaded nothing. The
/// paths are the same with and without it, below the folder and at the root.
#[test]
fn a_chosen_folder_that_ends_with_a_slash_names_the_same_objects() {
    with_isolated_index(async {
        for (chosen, folder) in [("/cloud/", "/cloud"), ("/cloud", "/cloud"), ("/", "")] {
            let root = tempfile::tempdir().unwrap();
            let config = CloudConfig {
                remote_folder: chosen.to_string(),
                ..pair(root.path())
            };
            let (both, inner) = (format!("{folder}/both.txt"), format!("{folder}/sub/in.txt"));
            let mut remote = MemRemote::new();
            remote.put(&both, b"v1", SYNCED_AT);
            remote.put(&inner, b"v1", SYNCED_AT);
            {
                let mut state = remote.state();
                state.kind = Some(ProviderType::S3);
                state.lists_dirs = true;
                state.dirs = BTreeSet::from([folder.to_string(), format!("{folder}/sub")]);
            }
            let svc = CloudService::new();
            svc.init(config).await;

            let first = svc.perform_full_sync_with_provider(&mut remote).await;
            let first = first.unwrap();
            assert!(first.errors.is_empty(), "{chosen}: {:?}", first.errors);
            let mut asked = remote.state().downloads.clone();
            asked.sort();
            assert_eq!(asked, [both.clone(), inner.clone()], "{chosen}");
            for name in ["both.txt", "sub/in.txt"] {
                let here = std::fs::read(root.path().join(name)).unwrap();
                assert_eq!(here, b"v1", "{chosen}: {name}");
            }

            std::fs::write(root.path().join("sub/in.txt"), b"edited here").unwrap();
            let second = svc.perform_full_sync_with_provider(&mut remote).await;
            let second = second.unwrap();
            assert!(second.errors.is_empty(), "{chosen}: {:?}", second.errors);
            assert_eq!(second.conflicts, 0, "{chosen}");
            let state = remote.state();
            assert_eq!(state.downloads.len(), 2, "{chosen}: nothing comes again");
            assert_eq!(state.uploads, [inner], "{chosen}");
        }
    });
}

/// The panel reads the open conflicts from here after a restart: a full cycle
/// records the one it leaves, and the next one that no longer finds it takes
/// the file away.
#[test]
fn a_conflict_left_open_is_recorded_until_a_full_cycle_no_longer_finds_it() {
    with_isolated_index(async {
        let root = tempfile::tempdir().unwrap();
        let config = CloudConfig {
            setup_id: Some("one".to_string()),
            ..pair(root.path())
        };
        let doc = root.path().join("doc.txt");
        let mut remote = MemRemote::new();
        remote.put("/remote/doc.txt", b"v1", SYNCED_AT);
        for (step, conflicts) in [("synced", 0), ("changed on both sides", 1), ("settled", 0)] {
            if conflicts == 1 {
                std::fs::write(&doc, b"local edit").unwrap();
                set_mtime(&doc, SYNCED_AT + 300);
                remote.put("/remote/doc.txt", b"remote edit!", SYNCED_AT + 500);
            } else if step == "settled" {
                std::fs::write(&doc, b"remote edit!").unwrap();
                set_mtime(&doc, SYNCED_AT + 500);
            }
            let svc = CloudService::new();
            svc.init(config.clone()).await;
            let result = svc.perform_full_sync_with_provider(&mut remote).await;
            let result = result.unwrap();
            assert!(result.errors.is_empty(), "{step}: {:?}", result.errors);
            assert_eq!(result.conflicts, conflicts, "{step}");
            let open = crate::cloud_open_items::load(&config).conflicts;
            let expected: &[&str] = if conflicts == 1 { &["doc.txt"] } else { &[] };
            assert!(open.iter().eq(expected), "{step}: {open:?}");
            // This pair's file alone: tests that run meanwhile write theirs here.
            let file = crate::cloud_open_items::file_of(&config).unwrap();
            assert_eq!(file.exists(), conflicts == 1, "{step}: its file");
        }
    });
}

/// A conflict settled by hand moves nothing: the quick pass that reads the file
/// and finds it the same on both sides, or gone from both, closes it. One it
/// finds different, or cannot read, stays open, and so does its error.
#[test]
fn a_quick_pass_closes_a_conflict_only_when_it_reads_the_two_sides_the_same() {
    with_isolated_index(async {
        for gone in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let config = pair(root.path());
            let doc = root.path().join("doc.txt");
            let mut remote = MemRemote::new();
            let mut index = empty_index(&config);
            synced(&mut index, &remote, root.path(), "doc.txt", b"v1");
            synced(&mut index, &remote, root.path(), "other.txt", b"v1");
            remote.put("/remote/doc.txt", b"remote edit!", SYNCED_AT + 500);
            let write = |bytes: &[u8], at: i64| {
                std::fs::write(&doc, bytes).unwrap();
                set_mtime(&doc, SYNCED_AT + at);
            };
            let open = || crate::cloud_open_items::load(&config);
            let conflicts = || open().conflicts.into_iter().collect::<Vec<_>>();

            for (bytes, at) in [(&b"local edit"[..], 300), (&b"another edit"[..], 400)] {
                write(bytes, at);
                let plan = work(prep(&config, &index, &["doc.txt"]));
                let (run, _) = execute(&config, plan, &mut remote, None).await;
                assert_eq!(done(run).0.conflicts, 1);
                assert_eq!(conflicts(), ["doc.txt"], "still different");
            }

            if gone {
                std::fs::remove_file(&doc).unwrap();
                remote.state().files.remove("/remote/doc.txt");
            } else {
                write(b"remote edit!", 500);
            }
            let unreadable = "/remote/doc.txt".to_string();
            remote.state().unreadable.insert(unreadable.clone());
            let plan = work(prep(&config, &index, &["doc.txt"]));
            let (run, _) = execute(&config, plan, &mut remote, None).await;
            assert_eq!(done(run).1.len(), 1);
            assert_eq!(conflicts(), ["doc.txt"], "not read");
            assert_eq!(open().errors.len(), 1);

            remote.state().unreadable.remove(&unreadable);
            std::fs::write(root.path().join("other.txt"), b"edited").unwrap();
            let plan = work(prep(&config, &index, &["other.txt"]));
            let (run, _) = execute(&config, plan, &mut remote, None).await;
            assert_eq!(done(run).0.uploaded, 1);
            assert_eq!(conflicts(), ["doc.txt"], "a pass on another file");

            let plan = work(prep(&config, &index, &["doc.txt"]));
            let (run, _) = execute(&config, plan, &mut remote, None).await;
            let (result, _) = done(run);
            assert_eq!(
                (result.conflicts, result.uploaded, result.downloaded),
                (0, 0, 0)
            );
            assert_eq!(open(), Default::default(), "gone: {gone}");
        }
    });
}

/// The same for a file no baseline knows: the compare does not even say that
/// it has to learn it.
#[test]
fn a_conflict_without_a_baseline_closes_when_the_two_sides_are_the_same() {
    with_isolated_index(async {
        let root = tempfile::tempdir().unwrap();
        let config = pair(root.path());
        let mut remote = MemRemote::new();
        let index = empty_index(&config);
        remote.put("/remote/new.txt", b"same", SYNCED_AT);
        let new = root.path().join("new.txt");
        std::fs::write(&new, b"same").unwrap();
        set_mtime(&new, SYNCED_AT);
        let nothing = SyncOperationResult {
            uploaded: 0,
            downloaded: 0,
            deleted: 0,
            skipped: 0,
            skipped_details: Vec::new(),
            conflicts: 1,
            errors: Vec::new(),
            duration_secs: 0,
            file_details: Vec::new(),
        };
        let left = vec!["new.txt".to_string()];
        let paths = HashSet::from(["new.txt"]);
        crate::cloud_open_items::record(&config, &nothing, &paths, &[], left, false, false);
        assert_eq!(crate::cloud_open_items::load(&config).conflicts.len(), 1);

        let plan = work(prep(&config, &index, &["new.txt"]));
        let (run, _) = execute(&config, plan, &mut remote, None).await;
        assert_eq!(done(run).0.conflicts, 0);
        assert_eq!(crate::cloud_open_items::load(&config), Default::default());
    });
}

#[test]
fn guarded_download_keeps_version_history() {
    let _store = StoreProofs::hold();
    run_with_isolated_sync_index(|| async {
        let root = tempfile::tempdir().unwrap();
        let mut config = pair(root.path());
        config.versioning_strategy =
            crate::sync_versioning::VersioningStrategy::Simple { max_copies: 5 };
        let file = root.path().join("target.txt");
        std::fs::write(&file, b"LOCAL-V1").unwrap();
        set_mtime(&file, SYNCED_AT);
        let mut remote = MemRemote::new();
        for update in [false, true] {
            if update {
                remote.put("/remote/target.txt", b"REMOTE-V2", SYNCED_AT + 2000);
            }
            let mut svc = CloudService::new();
            svc.force_packaged_download_guard = true;
            svc.init(config.clone()).await;
            let result = svc
                .perform_full_sync_with_provider(&mut remote)
                .await
                .unwrap();
            assert!(result.errors.is_empty(), "{:?}", result.errors);
        }
        assert_eq!(std::fs::read(file).unwrap(), b"REMOTE-V2");
        assert!(std::fs::read_dir(root.path().join(".aeroversions"))
            .unwrap()
            .flatten()
            .any(|e| std::fs::read(e.path()).is_ok_and(|v| v == b"LOCAL-V1")));
    });
}

#[test]
fn successful_delete_settles_a_previous_error() {
    with_isolated_index(async {
        let root = tempfile::tempdir().unwrap();
        let config = CloudConfig {
            sync_direction: CompareDirection::Bidirectional,
            ..pair(root.path())
        };
        let mut remote = MemRemote::new();
        let mut index = empty_index(&config);
        for name in ["a.txt", "keep.txt"] {
            synced(&mut index, &remote, root.path(), name, b"old");
        }
        std::fs::remove_file(root.path().join("a.txt")).unwrap();
        for retry in [false, true] {
            remote.state().refuse_delete = !retry;
            let (run, _) = execute(
                &config,
                work(prep(&config, &index, &["a.txt"])),
                &mut remote,
                None,
            )
            .await;
            assert_eq!(done(run).0.deleted, u32::from(retry));
            assert_ne!(
                crate::cloud_open_items::load(&config)
                    .errors
                    .contains_key("a.txt"),
                retry
            );
        }
    });
}

#[cfg(unix)]
#[test]
fn skipped_link_does_not_settle_a_conflict_below_it() {
    with_isolated_index(async {
        let root = tempfile::tempdir().unwrap();
        let config = pair(root.path());
        std::os::unix::fs::symlink("missing", root.path().join("sub")).unwrap();
        let svc = CloudService::new();
        svc.init(config.clone()).await;
        let mut remote = MemRemote::new();
        let result = svc
            .perform_full_sync_with_provider(&mut remote)
            .await
            .unwrap();
        crate::cloud_open_items::record(
            &config,
            &result,
            &HashSet::new(),
            &[],
            vec!["sub/f".into(), "settled.txt".into(), "subway/f".into()],
            false,
            false,
        );
        svc.perform_full_sync_with_provider(&mut remote)
            .await
            .unwrap();
        // One the scan did compare is settled, also with a link in the pair.
        let open = crate::cloud_open_items::load(&config).conflicts;
        assert_eq!(open.into_iter().collect::<Vec<_>>(), ["sub/f"]);
    });
}

#[test]
fn an_index_save_error_ends_the_cycle_without_inventing_a_file() {
    with_isolated_index(async {
        let root = tempfile::tempdir().unwrap();
        let config = pair(root.path());
        let mut remote = MemRemote::new();
        let index = empty_index(&config);
        std::fs::write(root.path().join("new.txt"), b"new").unwrap();
        crate::cloud_config::save_cloud_config(&config).unwrap();
        let mut svc = CloudService::new();
        svc.init(config.clone()).await;
        let plan = work(prep(&config, &index, &["new.txt"]));
        // A second publication between prepare and save makes this pass stale.
        svc.before_index_save = Some(Arc::new(move || {
            crate::sync::save_sync_index(&index).unwrap();
        }));
        let run = svc
            .perform_incremental_sync_with_provider(&mut remote, plan, None)
            .await
            .unwrap();
        let (result, _) = done(run);
        assert!(result
            .errors
            .iter()
            .any(|e| e.starts_with("Failed to save AeroCloud sync index:")));
        assert!(matches!(
            svc.get_status().await,
            CloudSyncStatus::Error { .. }
        ));
        let payload = svc.cycle_payload(&config, &result, false, false, &[]).await;
        assert_eq!(payload["errors"], serde_json::json!(&result.errors));
        assert!(crate::cloud_open_items::load(&config).errors.is_empty());
    });
}
