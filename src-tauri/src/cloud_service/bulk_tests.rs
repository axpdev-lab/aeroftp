// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Tests of AeroCloud's bulk path: a remote in memory with a native bulk,
//! comparisons built by hand, and the loop's call (`next_outcome`) per
//! comparison, so nothing is saved in the data folder.

use super::*;
#[cfg(target_os = "linux")]
use crate::cloud_service::baseline_tests::a_folder_can_be_closed;
use crate::providers::bulk::{BulkProgress, BulkTransferItem};
use crate::providers::{ProviderError, ProviderType};
use crate::sync::{CompareDirection, FileInfo, SyncStatus};
use chrono::{DateTime, Utc};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// The time the remote gives every file it stores.
const SERVER_TIME: &str = "2026-10-24T06:00:00Z";

#[derive(Default)]
struct Remote {
    files: BTreeMap<String, Vec<u8>>,
    bulk_uploads: Vec<Vec<String>>,
    bulk_downloads: Vec<Vec<String>>,
    /// `up <path>` and `down <path>` of the single-file calls.
    singles: Vec<String>,
    stats: usize,
    stat_time: Option<String>,
    lists: Vec<String>,
    /// Names the bulk answers as uncertain (and does not store).
    uncertain: HashSet<String>,
    /// Names the bulk hands back without touching them.
    refused: HashSet<String>,
    /// Names whose download ends in an error, in the bulk or alone.
    broken: HashSet<String>,
    /// A local file rewritten while the bulk sends it.
    edited_while_sent: Option<PathBuf>,
    edited_mtime: Option<i64>,
    /// Swapped once files have been sent, in the bulk or alone.
    swapped_while_sent: Option<Twin>,
    /// By remote path, the local files saved just before its download, in the
    /// bulk or alone, writes what it brought.
    saved_during_download: HashMap<String, PathBuf>,
    /// A local folder that can no longer be entered once the bulk has run.
    #[cfg(target_os = "linux")]
    closed_while_sent: Option<PathBuf>,
    /// Names whose listed size is this instead of the length stored.
    listed_size: HashMap<String, u64>,
    /// Names listed with this size claimed by their uploader.
    claimed: HashMap<String, u64>,
}

/// A folder with the files of another one, the same in name, size and date and
/// with other contents. Its files are older by their change time, so once it is
/// renamed over the first folder only their number tells them apart.
struct Twin {
    folder: PathBuf,
    prepared: PathBuf,
    away: PathBuf,
}

impl Twin {
    fn of(folder: PathBuf, elsewhere: &Path) -> Self {
        let prepared = elsewhere.join("twin");
        std::fs::create_dir(&prepared).unwrap();
        for entry in std::fs::read_dir(&folder).unwrap() {
            let path = entry.unwrap().path();
            let time = |path| {
                filetime::FileTime::from_last_modification_time(&std::fs::metadata(path).unwrap())
            };
            let modified = time(&path);
            let twin = prepared.join(path.file_name().unwrap());
            let size = std::fs::metadata(&path).unwrap().len() as usize;
            // Past the clock tick the file was created in: Windows tells the
            // two apart by that date.
            std::thread::sleep(std::time::Duration::from_millis(50));
            std::fs::write(&twin, "T".repeat(size)).unwrap();
            filetime::set_file_mtime(&twin, modified).unwrap();
            // Past the clock tick of the twin's own change.
            std::thread::sleep(std::time::Duration::from_millis(50));
            filetime::set_file_mtime(&path, modified).unwrap();
            assert_eq!(time(&path), time(&twin), "setup: the same date");
        }
        Self {
            folder,
            prepared,
            away: elsewhere.join("away"),
        }
    }

    fn swap(&self) {
        std::fs::rename(&self.folder, &self.away).unwrap();
        std::fs::rename(&self.prepared, &self.folder).unwrap();
    }
}

#[derive(Clone)]
struct BulkMemory {
    remote: Arc<Mutex<Remote>>,
    kind: ProviderType,
    bulk: bool,
}

impl BulkMemory {
    fn new(bulk: bool) -> Self {
        Self {
            remote: Arc::default(),
            kind: ProviderType::Proton,
            bulk,
        }
    }

    fn remote(&self) -> std::sync::MutexGuard<'_, Remote> {
        self.remote.lock().unwrap()
    }

    fn entry(remote: &Remote, path: &str) -> Option<RemoteEntry> {
        let content = remote.files.get(path)?;
        let name = path.rsplit('/').next().unwrap_or_default().to_string();
        let mut metadata = HashMap::new();
        if let Some(claimed) = remote.claimed.get(&name) {
            metadata.insert("claimed_size".to_string(), claimed.to_string());
        }
        Some(RemoteEntry {
            size: remote
                .listed_size
                .get(&name)
                .copied()
                .unwrap_or(content.len() as u64),
            name,
            path: path.to_string(),
            is_dir: false,
            modified: Some(SERVER_TIME.to_string()),
            permissions: None,
            owner: None,
            group: None,
            is_symlink: false,
            link_target: None,
            mime_type: None,
            metadata,
        })
    }

    fn bulk(&self, items: &[BulkTransferItem], upload: bool) -> Vec<BulkTransferOutcome> {
        let mut remote = self.remote();
        let paths = items.iter().map(|i| i.remote_path.clone()).collect();
        if upload {
            remote.bulk_uploads.push(paths);
        } else {
            remote.bulk_downloads.push(paths);
        }
        let outcomes = items
            .iter()
            .map(|item| {
                let name = item.remote_path.rsplit('/').next().unwrap_or_default();
                if remote.uncertain.contains(name) {
                    return BulkTransferOutcome::Uncertain("the program stopped".into());
                }
                if remote.refused.contains(name) {
                    return BulkTransferOutcome::NotAttempted("not taken".into());
                }
                if upload {
                    let bytes = std::fs::read(&item.local_path).unwrap();
                    remote.files.insert(item.remote_path.clone(), bytes);
                } else {
                    if remote.broken.contains(name) {
                        return BulkTransferOutcome::Failed(broken_download());
                    }
                    let bytes = remote.files[&item.remote_path].clone();
                    if let Some(path) = remote.saved_during_download.remove(&item.remote_path) {
                        std::fs::write(path, "saved during the download").unwrap();
                    }
                    if let Err(e) = std::fs::write(&item.local_path, bytes) {
                        return BulkTransferOutcome::Failed(ProviderError::Other(e.to_string()));
                    }
                }
                BulkTransferOutcome::Completed
            })
            .collect();
        if let Some(twin) = remote.swapped_while_sent.take() {
            twin.swap();
        }
        if let Some(path) = remote.edited_while_sent.take() {
            std::fs::write(&path, b"edited while it went up").unwrap();
            if let Some(time) = remote.edited_mtime {
                filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(time, 0))
                    .unwrap();
            }
        }
        #[cfg(target_os = "linux")]
        if let Some(folder) = remote.closed_while_sent.take() {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        outcomes
    }
}

#[async_trait::async_trait]
impl StorageProvider for BulkMemory {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn provider_type(&self) -> ProviderType {
        self.kind
    }
    fn display_name(&self) -> String {
        "bulk memory".into()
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
        let mut remote = self.remote();
        remote.lists.push(path.to_string());
        let prefix = format!("{}/", path.trim_end_matches('/'));
        Ok(remote
            .files
            .keys()
            .filter(|p| {
                p.strip_prefix(&prefix)
                    .is_some_and(|rest| !rest.contains('/'))
            })
            .filter_map(|p| Self::entry(&remote, p))
            .collect())
    }
    async fn pwd(&mut self) -> Result<String, ProviderError> {
        Ok("/".into())
    }
    async fn cd(&mut self, _: &str) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn cd_up(&mut self) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        _: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let mut remote = self.remote();
        remote.singles.push(format!("down {remote_path}"));
        if remote
            .broken
            .contains(remote_path.rsplit('/').next().unwrap_or_default())
        {
            return Err(broken_download());
        }
        let bytes = remote.files[remote_path].clone();
        if let Some(path) = remote.saved_during_download.remove(remote_path) {
            std::fs::write(path, "saved during the download").unwrap();
        }
        std::fs::write(local_path, bytes).map_err(|e| ProviderError::Other(e.to_string()))
    }
    async fn download_to_bytes(&mut self, path: &str) -> Result<Vec<u8>, ProviderError> {
        Ok(self.remote().files[path].clone())
    }
    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        _: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let mut remote = self.remote();
        remote.singles.push(format!("up {remote_path}"));
        let bytes = std::fs::read(local_path).map_err(|e| ProviderError::Other(e.to_string()))?;
        remote.files.insert(remote_path.to_string(), bytes);
        if let Some(twin) = remote.swapped_while_sent.take() {
            twin.swap();
        }
        Ok(())
    }
    async fn mkdir(&mut self, _: &str) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        self.remote().files.remove(path);
        Ok(())
    }
    async fn rmdir(&mut self, _: &str) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn rmdir_recursive(&mut self, _: &str) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn rename(&mut self, _: &str, _: &str) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        let mut remote = self.remote();
        remote.stats += 1;
        let mut entry =
            Self::entry(&remote, path).ok_or_else(|| ProviderError::NotFound(path.into()))?;
        if let Some(time) = &remote.stat_time {
            entry.modified = Some(time.clone());
        }
        Ok(entry)
    }
    async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
        Ok(self.remote().files.get(path).map_or(0, |b| b.len() as u64))
    }
    async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
        Ok(self.remote().files.contains_key(path))
    }
    async fn keep_alive(&mut self) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn server_info(&mut self) -> Result<String, ProviderError> {
        Ok(String::new())
    }
    fn supports_bulk_upload(&self) -> bool {
        self.bulk
    }
    fn supports_bulk_download(&self) -> bool {
        self.bulk
    }
    async fn upload_bulk(
        &mut self,
        items: &[BulkTransferItem],
        _: Option<BulkProgress>,
    ) -> Result<Vec<BulkTransferOutcome>, ProviderError> {
        Ok(self.bulk(items, true))
    }
    async fn download_bulk(
        &mut self,
        items: &[BulkTransferItem],
        _: Option<BulkProgress>,
    ) -> Result<Vec<BulkTransferOutcome>, ProviderError> {
        Ok(self.bulk(items, false))
    }
}

const BROKEN: &str = "the connection was closed";

fn broken_download() -> ProviderError {
    ProviderError::Other(BROKEN.into())
}

fn config(local: &Path) -> CloudConfig {
    CloudConfig {
        enabled: true,
        local_folder: local.to_path_buf(),
        remote_folder: "/remote".into(),
        sync_direction: CompareDirection::Bidirectional,
        ..Default::default()
    }
}

fn info(path: String, size: u64) -> FileInfo {
    FileInfo {
        name: path.rsplit('/').next().unwrap_or_default().to_string(),
        path,
        size,
        modified: Some(Utc::now()),
        is_dir: false,
        checksum: None,
        checksum_alg: None,
    }
}

fn comparison(relative_path: &str, status: SyncStatus) -> FileComparison {
    FileComparison {
        baseline_key: None,
        recovery_fence_keys: Vec::new(),
        recovery_fence_tokens: Vec::new(),
        local_relative_path: None,
        remote_relative_path: None,
        name_match_blocked: false,
        relative_path: relative_path.to_string(),
        status,
        local_info: None,
        remote_info: None,
        is_dir: false,
        sync_reason: String::new(),
        previously_synced: false,
    }
}

/// `count` new local files under `docs/`, each an upload.
fn new_local_files(local: &Path, count: usize) -> Vec<FileComparison> {
    std::fs::create_dir_all(local.join("docs")).unwrap();
    (0..count)
        .map(|i| {
            let rel = format!("docs/f{i}.txt");
            let path = local.join(&rel);
            std::fs::write(&path, format!("file {i}")).unwrap();
            let mut c = comparison(&rel, SyncStatus::LocalOnly);
            c.local_info = Some(info(
                path.to_string_lossy().to_string(),
                format!("file {i}").len() as u64,
            ));
            c
        })
        .collect()
}

async fn cycle(
    provider: &mut BulkMemory,
    config: &CloudConfig,
    comparisons: &[FileComparison],
) -> (CloudService, Vec<Result<SyncAction, String>>) {
    let svc = CloudService::new();
    let outcomes = cycle_of(&svc, provider, config, comparisons).await;
    (svc, outcomes)
}

async fn cycle_of(
    svc: &CloudService,
    provider: &mut BulkMemory,
    config: &CloudConfig,
    comparisons: &[FileComparison],
) -> Vec<Result<SyncAction, String>> {
    let mut ahead = BulkAhead::new(UpdatePolicy {
        root_identity: super::super::LocalRootIdentity::read(&config.local_folder),
        ..Default::default()
    });
    let mut outcomes = Vec::new();
    for index in 0..comparisons.len() {
        outcomes.push(
            svc.next_outcome(provider, config, comparisons, index, &mut ahead)
                .await,
        );
    }
    outcomes
}

/// A file changed on the server, as a scan lists it. `here` is what the scan
/// found at its local path.
fn changed_on_the_server(
    provider: &BulkMemory,
    local: &Path,
    rel: &str,
    here: Option<&str>,
) -> FileComparison {
    let content = b"from the server";
    let there = format!("/remote/{rel}");
    provider
        .remote()
        .files
        .insert(there.clone(), content.to_vec());
    let mut row = comparison(rel, SyncStatus::RemoteOnly);
    row.remote_info = Some(info(there, content.len() as u64));
    let path = local.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    if let Some(here) = here {
        std::fs::write(&path, here).unwrap();
        let mut scanned = info(path.to_string_lossy().to_string(), here.len() as u64);
        scanned.modified = Some(mtime(&path));
        row.local_info = Some(scanned);
        row.status = SyncStatus::RemoteNewer;
    }
    row
}

fn mtime(path: &Path) -> DateTime<Utc> {
    DateTime::<Utc>::from(std::fs::metadata(path).unwrap().modified().unwrap())
}

fn server_time() -> DateTime<Utc> {
    SERVER_TIME.parse().unwrap()
}

/// Each upload of a cycle started the official program twice on Proton
/// Drive in CLI mode: one upload, one `stat`. Two hundred files now take one
/// call and one listing of their folder, and each is stamped with the time
/// the server gave it, as after its own `stat`.
#[tokio::test]
async fn two_hundred_uploads_take_one_call_and_one_listing() {
    let local = tempfile::tempdir().unwrap();
    let comparisons = new_local_files(local.path(), 200);
    let mut provider = BulkMemory::new(true);
    let (svc, outcomes) = cycle(&mut provider, &config(local.path()), &comparisons).await;
    assert!(outcomes.iter().all(|o| matches!(o, Ok(SyncAction::Upload))));
    let remote = provider.remote();
    assert_eq!(remote.bulk_uploads.len(), 1);
    assert_eq!(remote.bulk_uploads[0].len(), 200);
    assert_eq!((remote.singles.len(), remote.stats), (0, 0));
    assert_eq!(remote.lists, ["/remote/docs"]);
    assert_eq!(mtime(&local.path().join("docs/f7.txt")), server_time());
    assert_eq!(svc.landed.lock().unwrap().len(), 200);
}

/// Enabling Update after a normal real bulk must keep the same metadata channel.
#[tokio::test]
async fn ordinary_bulk_receipts_use_stat_before_update_is_enabled() {
    for kind in [ProviderType::S3, ProviderType::Swift] {
        let local = tempfile::tempdir().unwrap();
        let rows = new_local_files(local.path(), 2);
        let mut provider = BulkMemory::new(true);
        provider.kind = kind;
        provider.remote().stat_time = Some("2023-01-01T00:00:00Z".into());
        let mut cfg = config(local.path());
        cfg.sync_direction = CompareDirection::LocalToRemote;
        let (svc, outcomes) = cycle(&mut provider, &cfg, &rows).await;
        assert!(outcomes.iter().all(|o| matches!(o, Ok(SyncAction::Upload))));
        assert_eq!(provider.remote().bulk_uploads.len(), 1);
        let policy = UpdatePolicy {
            root_identity: super::super::LocalRootIdentity::read(local.path()),
            allow_orphan_deletes: true,
            ..Default::default()
        };
        let files = svc.post_sync_baseline(&rows, &cfg, None, policy);
        let mut index = crate::sync::SyncIndex::new(
            local.path().to_string_lossy().into_owned(),
            cfg.remote_folder.clone(),
        );
        index.cloud_receipts = svc.receipts_after(&rows, &cfg, None, &files, policy.root_identity);
        index.files = files;
        svc.remember_cloud_receipts(Some(&index));
        cfg.update_only = true;
        cfg.preserve_remote_deletes = false;
        std::fs::remove_file(local.path().join("docs/f0.txt")).unwrap();
        let mut orphan = comparison("docs/f0.txt", SyncStatus::RemoteOnly);
        let entry = provider.stat("/remote/docs/f0.txt").await.unwrap();
        let mut remote = info(entry.path, entry.size);
        remote.modified = entry
            .modified
            .as_deref()
            .and_then(crate::parse_remote_datetime);
        orphan.remote_info = Some(remote);
        svc.apply_cloud_authority(&cfg, std::slice::from_mut(&mut orphan));
        assert_eq!(
            svc.resolve_action(&cfg, &orphan, policy),
            SyncAction::DeleteRemote
        );
        assert_eq!(
            svc.process_comparison_with_provider(&mut provider, &cfg, &orphan, policy)
                .await
                .unwrap(),
            SyncAction::DeleteRemote
        );
        assert!(!provider.remote().files.contains_key("/remote/docs/f0.txt"));
    }
}

/// A file rewritten while the bulk sent it goes again on its own, through
/// the single-file path, which settles it as its own sends.
#[tokio::test]
async fn update_bulk_edited_source_keeps_an_unsettled_baseline_without_retrying_own_stamp() {
    let local = tempfile::tempdir().unwrap();
    let rows = new_local_files(local.path(), 3);
    let mut provider = BulkMemory::new(true);
    provider.remote().edited_while_sent = Some(local.path().join("docs/f1.txt"));
    provider.remote().edited_mtime = Some(1_750_000_001);
    let config = CloudConfig {
        update_only: true,
        sync_direction: CompareDirection::LocalToRemote,
        ..config(local.path())
    };
    let (svc, outcomes) = cycle(&mut provider, &config, &rows).await;
    assert!(
        outcomes
            .iter()
            .all(|outcome| matches!(outcome, Ok(SyncAction::Upload))),
        "{outcomes:?}"
    );
    assert!(provider.remote().singles.is_empty());
    let policy = UpdatePolicy {
        root_identity: super::super::LocalRootIdentity::read(local.path()),
        ..Default::default()
    };
    let files = svc.post_sync_baseline(&rows, &config, None, policy);
    assert_eq!(
        files["docs/f1.txt"].modified,
        Some(crate::sync::UNSETTLED_BASELINE)
    );
    let receipts = svc.receipts_after(&rows, &config, None, &files, policy.root_identity);
    assert!(!receipts.contains_key("docs/f1.txt"));
    assert!(receipts.contains_key("docs/f0.txt"));
    assert!(receipts.contains_key("docs/f2.txt"));
    assert_eq!(svc.take_unsettled(), vec!["docs/f1.txt"]);
}

#[tokio::test]
async fn a_file_edited_while_the_bulk_sent_it_goes_again_alone() {
    let local = tempfile::tempdir().unwrap();
    let comparisons = new_local_files(local.path(), 3);
    let mut provider = BulkMemory::new(true);
    provider.remote().edited_while_sent = Some(local.path().join("docs/f1.txt"));
    let (_, outcomes) = cycle(&mut provider, &config(local.path()), &comparisons).await;
    assert!(outcomes.iter().all(|o| matches!(o, Ok(SyncAction::Upload))));
    let remote = provider.remote();
    assert_eq!(remote.singles, ["up /remote/docs/f1.txt"]);
    assert_eq!(
        remote.files["/remote/docs/f1.txt"],
        b"edited while it went up"
    );
}

/// CodeRabbit 5051091362 on #1789: a folder put in the place of the one being
/// sent, its files the same in size and date, was recorded as sent although
/// its contents never were.
#[tokio::test]
async fn a_folder_swapped_while_its_files_went_up_is_sent_again() {
    for bulk in [true, false] {
        let local = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let comparisons = new_local_files(local.path(), 3);
        let mut provider = BulkMemory::new(bulk);
        let twin = Twin::of(local.path().join("docs"), elsewhere.path());
        provider.remote().swapped_while_sent = Some(twin);
        let (_, outcomes) = cycle(&mut provider, &config(local.path()), &comparisons).await;
        assert!(outcomes.iter().all(|o| matches!(o, Ok(SyncAction::Upload))));
        let remote = provider.remote();
        assert!(remote.swapped_while_sent.is_none(), "setup: swapped");
        for i in 0..3 {
            let sent = &remote.files[&format!("/remote/docs/f{i}.txt")];
            assert_eq!(sent, b"TTTTTT", "bulk: {bulk}, f{i}: the old contents");
        }
    }
}

/// The same finding, for the file a download is about to replace: the one in
/// the folder brought there meanwhile is kept.
#[tokio::test]
async fn a_download_keeps_the_files_of_a_folder_swapped_after_the_first_look() {
    for bulk in [true, false] {
        let local = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let mut provider = BulkMemory::new(bulk);
        let names = ["docs/a.txt", "docs/b.txt"];
        let rows =
            names.map(|rel| changed_on_the_server(&provider, local.path(), rel, Some("old")));
        let twin = Twin::of(local.path().join("docs"), elsewhere.path());
        let twin = Mutex::new(Some(twin));
        let mut svc = CloudService::new();
        svc.before_download_check = Some(Arc::new(move || {
            if let Some(twin) = twin.lock().unwrap().take() {
                twin.swap();
            }
        }));
        let config = config(local.path());
        let outcomes = cycle_of(&svc, &mut provider, &config, &rows).await;
        // Alone, the second file is looked at after the swap: it is a download
        // like any other.
        let kept = if bulk { 2 } else { 1 };
        for (index, name) in names.iter().enumerate() {
            let (content, outcome) = if index < kept {
                ("TTT", SyncAction::Skip)
            } else {
                ("from the server", SyncAction::Download)
            };
            let here = std::fs::read_to_string(local.path().join(name)).unwrap();
            assert_eq!(here, content, "bulk: {bulk}, {name}");
            assert_eq!(outcomes[index].as_ref().unwrap(), &outcome, "{name}");
        }
    }
}

/// A file the program may have sent is not sent again in the cycle, and
/// nothing landed is noted for it: the next cycle compares it again.
#[tokio::test]
async fn a_file_that_may_have_reached_the_server_is_left_to_the_next_cycle() {
    let local = tempfile::tempdir().unwrap();
    let comparisons = new_local_files(local.path(), 3);
    let before = mtime(&local.path().join("docs/f2.txt"));
    let mut provider = BulkMemory::new(true);
    provider.remote().uncertain.insert("f2.txt".into());
    let (svc, outcomes) = cycle(&mut provider, &config(local.path()), &comparisons).await;
    assert!(matches!(&outcomes[2], Err(e) if e.contains("the program stopped")));
    assert!(provider.remote().singles.is_empty());
    assert!(!svc.landed.lock().unwrap().contains_key("docs/f2.txt"));
    assert_eq!(mtime(&local.path().join("docs/f2.txt")), before);
    let cfg = config(local.path());
    let files = svc.post_sync_baseline(&comparisons, &cfg, None, UpdatePolicy::default());
    let receipts = svc.receipts_after(
        &comparisons,
        &cfg,
        None,
        &files,
        super::super::LocalRootIdentity::read(local.path()),
    );
    assert!(!receipts.contains_key("docs/f2.txt"));
    assert!(receipts.contains_key("docs/f0.txt"));
}

#[tokio::test]
async fn a_provider_without_the_bulk_stays_on_the_single_file_path() {
    let local = tempfile::tempdir().unwrap();
    let comparisons = new_local_files(local.path(), 3);
    let mut provider = BulkMemory::new(false);
    let (_, outcomes) = cycle(&mut provider, &config(local.path()), &comparisons).await;
    assert!(outcomes.iter().all(|o| matches!(o, Ok(SyncAction::Upload))));
    let remote = provider.remote();
    assert!(remote.bulk_uploads.is_empty());
    assert_eq!((remote.singles.len(), remote.stats), (3, 3));
}

/// A folder between two runs of uploads keeps its place: the files before
/// it go first (a lone one on its own), the folder, then the rest together.
#[tokio::test]
async fn a_folder_between_uploads_keeps_its_place() {
    let local = tempfile::tempdir().unwrap();
    let mut comparisons = new_local_files(local.path(), 3);
    let mut folder = comparison("docs/sub", SyncStatus::LocalOnly);
    folder.is_dir = true;
    std::fs::create_dir_all(local.path().join("docs/sub")).unwrap();
    folder.local_info = Some(FileInfo {
        is_dir: true,
        ..info(
            local.path().join("docs/sub").to_string_lossy().to_string(),
            0,
        )
    });
    comparisons.insert(1, folder);
    let mut provider = BulkMemory::new(true);
    let (_, outcomes) = cycle(&mut provider, &config(local.path()), &comparisons).await;
    assert!(outcomes.iter().all(|o| o.is_ok()), "{outcomes:?}");
    let remote = provider.remote();
    assert_eq!(remote.singles, ["up /remote/docs/f0.txt"]);
    assert_eq!(
        remote.bulk_uploads,
        [vec!["/remote/docs/f1.txt", "/remote/docs/f2.txt"]]
    );
}

/// Downloads of a run keep the copy each one replaces, as on the single-file
/// path, and give each local file the remote's time.
#[tokio::test]
async fn downloads_keep_the_replaced_copy_and_take_the_remote_time() {
    let local = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(local.path().join("docs")).unwrap();
    std::fs::write(local.path().join("docs/f0.txt"), b"old local copy").unwrap();
    let mut provider = BulkMemory::new(true);
    let remote_time = Utc::now() - chrono::Duration::days(3);
    let comparisons: Vec<_> = (0..3)
        .map(|i| {
            let rel = format!("docs/f{i}.txt");
            provider
                .remote()
                .files
                .insert(format!("/remote/{rel}"), format!("remote {i}").into_bytes());
            let mut c = comparison(&rel, SyncStatus::RemoteOnly);
            let mut remote = info(format!("/remote/{rel}"), 8);
            remote.modified = Some(remote_time);
            c.remote_info = Some(remote);
            if i == 0 {
                let path = local.path().join(&rel);
                let mut scanned = info(path.to_string_lossy().to_string(), 14);
                scanned.modified = Some(mtime(&path));
                c.local_info = Some(scanned);
                c.status = SyncStatus::RemoteNewer;
            }
            c
        })
        .collect();
    let mut config = config(local.path());
    config.versioning_strategy =
        crate::sync_versioning::VersioningStrategy::Simple { max_copies: 5 };
    let (svc, outcomes) = cycle(&mut provider, &config, &comparisons).await;
    assert!(outcomes
        .iter()
        .all(|o| matches!(o, Ok(SyncAction::Download))));
    assert_eq!(provider.remote().bulk_downloads.len(), 1);
    assert!(provider.remote().singles.is_empty());
    assert_eq!(
        std::fs::read(local.path().join("docs/f0.txt")).unwrap(),
        b"remote 0"
    );
    let kept: Vec<_> = walkdir::WalkDir::new(local.path())
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file() && e.path().to_string_lossy().contains("f0~"))
        .collect();
    assert_eq!(kept.len(), 1, "the replaced copy is kept once");
    assert_eq!(std::fs::read(kept[0].path()).unwrap(), b"old local copy");
    assert_eq!(
        mtime(&local.path().join("docs/f2.txt")).timestamp(),
        remote_time.timestamp()
    );
    assert_eq!(svc.landed.lock().unwrap().len(), 3);
}

/// What `.aeroversions` holds, by content.
fn kept_versions(local: &Path) -> Vec<String> {
    walkdir::WalkDir::new(local.join(".aeroversions"))
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .map(|e| std::fs::read_to_string(e.path()).unwrap())
        .collect()
}

/// The ways a file comes down: in the bulk, handed back by it, on its own.
/// Whether the provider has a bulk, and whether it hands the files back.
const DOWNLOAD_PATHS: [(bool, bool); 3] = [(true, false), (true, true), (false, false)];

/// A download that fails in every cycle, or brings only the beginning of the
/// file, replaces nothing: each cycle left a whole copy of the local file in
/// `.aeroversions`, until the disk was full.
#[tokio::test]
async fn a_download_that_replaces_nothing_keeps_no_copy() {
    let names = ["a.txt", "b.txt"].map(String::from);
    for (bulk, handed_back) in DOWNLOAD_PATHS {
        for cut in [false, true] {
            let case = format!("bulk: {bulk}, handed back: {handed_back}, cut: {cut}");
            let local = tempfile::tempdir().unwrap();
            let mut provider = BulkMemory::new(bulk);
            let here = if cut {
                "from the server, and the rest of it"
            } else {
                "old"
            };
            let rows = ["docs/a.txt", "docs/b.txt"]
                .map(|rel| changed_on_the_server(&provider, local.path(), rel, Some(here)));
            if handed_back {
                provider.remote().refused = names.clone().into();
            }
            if !cut {
                provider.remote().broken = names.clone().into();
            }
            let config = config(local.path());
            for round in 1..=2 {
                let (_, outcomes) = cycle(&mut provider, &config, &rows).await;
                for outcome in &outcomes {
                    if cut {
                        assert_eq!(outcome, &Ok(SyncAction::Skip), "{case}");
                    } else {
                        assert!(
                            outcome.as_ref().is_err_and(|e| e.contains(BROKEN)),
                            "{case}: {outcome:?}"
                        );
                    }
                }
                assert_eq!(kept_versions(local.path()).len(), 0, "{case}: {round}");
            }
            for name in &names {
                let content = std::fs::read_to_string(local.path().join("docs").join(name));
                assert_eq!(content.unwrap(), here, "{case}");
            }
        }
    }
}

/// A finished download keeps one copy of each file it replaces.
#[tokio::test]
async fn a_finished_download_keeps_the_copy_it_replaces_once() {
    for (bulk, handed_back) in DOWNLOAD_PATHS {
        let case = format!("bulk: {bulk}, handed back: {handed_back}");
        let local = tempfile::tempdir().unwrap();
        let mut provider = BulkMemory::new(bulk);
        let rows = [("docs/a.txt", Some("old")), ("docs/b.txt", None)]
            .map(|(rel, here)| changed_on_the_server(&provider, local.path(), rel, here));
        if handed_back {
            provider.remote().refused = ["a.txt", "b.txt"].map(String::from).into();
        }
        let (_, outcomes) = cycle(&mut provider, &config(local.path()), &rows).await;
        for (row, outcome) in rows.iter().zip(&outcomes) {
            assert_eq!(outcome, &Ok(SyncAction::Download), "{case}");
            let here = std::fs::read_to_string(local.path().join(&row.relative_path));
            assert_eq!(here.unwrap(), "from the server", "{case}");
        }
        assert_eq!(kept_versions(local.path()), ["old"], "{case}");
    }
}

/// A file whose copy cannot be saved in `.aeroversions` is not replaced, and
/// what proves it came from the server stays good.
#[tokio::test]
async fn a_file_whose_version_cannot_be_saved_is_not_replaced() {
    let mut wrong = Vec::new();
    for (bulk, handed_back) in DOWNLOAD_PATHS {
        let case = format!("bulk: {bulk}, handed back: {handed_back}");
        let local = tempfile::tempdir().unwrap();
        let mut provider = BulkMemory::new(bulk);
        let rows = [("docs/a.txt", Some("old")), ("docs/b.txt", None)]
            .map(|(rel, here)| changed_on_the_server(&provider, local.path(), rel, here));
        if handed_back {
            provider.remote().refused = ["a.txt", "b.txt"].map(String::from).into();
        }
        std::fs::write(local.path().join(".aeroversions"), b"in the way").unwrap();
        let (svc, outcomes) = cycle(&mut provider, &config(local.path()), &rows).await;
        let revoked = svc.revoked_receipts.lock().unwrap().clone();
        let read = |name: &str| std::fs::read_to_string(local.path().join("docs").join(name)).ok();
        let now = (read("a.txt"), read("b.txt"));
        if outcomes != [Ok(SyncAction::Skip), Ok(SyncAction::Download)]
            || now != (Some("old".into()), Some("from the server".into()))
            || revoked != ["docs/b.txt".to_string()].into()
        {
            wrong.push(format!(
                "{case}: {outcomes:?}, {now:?}, revoked {revoked:?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A file saved here while the one its download replaces is archived is kept:
/// the last look at the destination comes after the archive.
#[tokio::test]
async fn a_file_saved_while_it_is_archived_is_not_replaced() {
    for (bulk, handed_back) in DOWNLOAD_PATHS {
        let case = format!("bulk: {bulk}, handed back: {handed_back}");
        let local = tempfile::tempdir().unwrap();
        let mut provider = BulkMemory::new(bulk);
        let rows = ["docs/a.txt", "docs/b.txt"]
            .map(|rel| changed_on_the_server(&provider, local.path(), rel, Some("old")));
        if handed_back {
            provider.remote().refused = ["a.txt", "b.txt"].map(String::from).into();
        }
        let files = rows
            .each_ref()
            .map(|row| local.path().join(&row.relative_path));
        let saved = files.clone();
        let mut svc = CloudService::new();
        svc.after_local_archive = Some(Arc::new(move || {
            for file in &saved {
                std::fs::write(file, "saved during the archive").unwrap();
            }
        }));
        let outcomes = cycle_of(&svc, &mut provider, &config(local.path()), &rows).await;
        for (file, outcome) in files.iter().zip(&outcomes) {
            assert_eq!(outcome, &Ok(SyncAction::Skip), "{case}");
            let here = std::fs::read_to_string(file).unwrap();
            assert_eq!(here, "saved during the archive", "{case}");
        }
        // The first file was archived as it was before the save.
        assert_eq!(kept_versions(local.path()), ["old"], "{case}");
    }
}

/// A finished download that cannot take its place, in every cycle, does not
/// leave a copy each time either: the file it did not replace is still there.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_download_that_cannot_take_its_place_keeps_no_copy() {
    use std::os::unix::fs::PermissionsExt;
    if !a_folder_can_be_closed() {
        return;
    }
    for (bulk, handed_back) in DOWNLOAD_PATHS {
        let case = format!("bulk: {bulk}, handed back: {handed_back}");
        let local = tempfile::tempdir().unwrap();
        let mut provider = BulkMemory::new(bulk);
        let rows = ["docs/a.txt", "docs/b.txt"]
            .map(|rel| changed_on_the_server(&provider, local.path(), rel, Some("old")));
        if handed_back {
            provider.remote().refused = ["a.txt", "b.txt"].map(String::from).into();
        }
        let folder = local.path().join("docs");
        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        for round in 1..=2 {
            let mut svc = CloudService::new();
            let read_only = folder.clone();
            svc.after_local_archive = Some(Arc::new(move || mode(&read_only, 0o555)));
            let outcomes = cycle_of(&svc, &mut provider, &config(local.path()), &rows).await;
            mode(&folder, 0o755);
            assert!(outcomes.iter().all(Result::is_err), "{case}: {outcomes:?}");
            for name in ["a.txt", "b.txt"] {
                assert_eq!(std::fs::read(folder.join(name)).unwrap(), b"old", "{case}");
            }
            assert_eq!(kept_versions(local.path()).len(), 0, "{case}: {round}");
            // The move can have reached the files: they prove nothing now.
            let revoked = svc.revoked_receipts.lock().unwrap().clone();
            let both = ["docs/a.txt", "docs/b.txt"].map(String::from);
            assert_eq!(revoked, both.into(), "{case}: {round}");
        }
    }
}

/// What was written at a destination after the scan is kept: an edited file,
/// and one created where the scan saw none. The rest of the run goes through
/// the bulk, and with nothing left no bulk is started.
#[tokio::test]
async fn a_bulk_download_keeps_what_was_written_here_after_the_scan() {
    for untouched in [true, false] {
        let local = tempfile::tempdir().unwrap();
        let mut provider = BulkMemory::new(true);
        let mut rows = vec![
            changed_on_the_server(&provider, local.path(), "docs/f0.txt", Some("old")),
            changed_on_the_server(&provider, local.path(), "docs/f1.txt", None),
        ];
        if untouched {
            rows.push(changed_on_the_server(
                &provider,
                local.path(),
                "docs/f2.txt",
                Some("old"),
            ));
            rows.push(changed_on_the_server(
                &provider,
                local.path(),
                "docs/f3.txt",
                None,
            ));
        }
        let written = [
            local.path().join("docs/f0.txt"),
            local.path().join("docs/f1.txt"),
        ];
        let mut svc = CloudService::new();
        let files = written.clone();
        svc.before_download_check = Some(Arc::new(move || {
            for file in &files {
                std::fs::write(file, "written after the scan").unwrap();
            }
        }));
        let config = config(local.path());
        let outcomes = cycle_of(&svc, &mut provider, &config, &rows).await;
        for file in &written {
            assert_eq!(std::fs::read(file).unwrap(), b"written after the scan");
        }
        for (index, outcome) in outcomes.iter().enumerate() {
            let expected = if index < 2 {
                SyncAction::Skip
            } else {
                SyncAction::Download
            };
            assert_eq!(outcome.as_ref().unwrap(), &expected, "f{index}");
        }
        let remote = provider.remote();
        assert!(remote.singles.is_empty(), "{:?}", remote.singles);
        if !untouched {
            assert!(remote.bulk_downloads.is_empty());
            continue;
        }
        assert_eq!(
            remote.bulk_downloads,
            [["/remote/docs/f2.txt", "/remote/docs/f3.txt"]]
        );
        for name in ["docs/f2.txt", "docs/f3.txt"] {
            assert_eq!(
                std::fs::read(local.path().join(name)).unwrap(),
                b"from the server"
            );
        }
    }
}

/// A file saved here while the bulk downloads it, or while a file the bulk
/// handed back is downloaded alone, is kept, and its row waits for the next
/// cycle. The other files of the group are downloaded.
#[tokio::test]
async fn a_bulk_download_keeps_what_was_saved_here_while_it_ran() {
    let local = tempfile::tempdir().unwrap();
    let mut provider = BulkMemory::new(true);
    let rows = [
        ("docs/edited.txt", Some("old")),
        ("docs/created.txt", None),
        ("docs/alone.txt", Some("old")),
        ("docs/untouched.txt", Some("old")),
        ("docs/new.txt", None),
    ]
    .map(|(rel, here)| changed_on_the_server(&provider, local.path(), rel, here));
    {
        let mut remote = provider.remote();
        remote.refused = ["alone.txt".to_string()].into();
        remote.saved_during_download = rows[..3]
            .iter()
            .map(|row| {
                (
                    format!("/remote/{}", row.relative_path),
                    local.path().join(&row.relative_path),
                )
            })
            .collect();
    }
    let (svc, outcomes) = cycle(&mut provider, &config(local.path()), &rows).await;
    let remote = provider.remote();
    assert_eq!(remote.bulk_downloads.len(), 1, "setup: one bulk");
    assert_eq!(remote.singles, ["down /remote/docs/alone.txt"], "setup");
    assert!(remote.saved_during_download.is_empty(), "setup: all saved");
    for (index, row) in rows.iter().enumerate() {
        let name = &row.relative_path;
        let (content, outcome) = if index < 3 {
            ("saved during the download", SyncAction::Skip)
        } else {
            ("from the server", SyncAction::Download)
        };
        assert_eq!(
            std::fs::read_to_string(local.path().join(name)).unwrap(),
            content,
            "{name}"
        );
        assert_eq!(outcomes[index].as_ref().unwrap(), &outcome, "{name}");
        assert_eq!(
            svc.landed.lock().unwrap().contains_key(name),
            index >= 3,
            "{name}: noted as landed"
        );
    }
    assert_eq!(
        std::fs::read_dir(local.path().join("docs"))
            .unwrap()
            .count(),
        rows.len(),
        "nothing of the download stays behind"
    );
}

/// Another AeroFTP downloads into the folder: the whole group waits for the
/// next cycle, and nothing here or of that one is touched.
#[tokio::test]
async fn a_bulk_download_into_a_folder_in_use_waits() {
    let local = tempfile::tempdir().unwrap();
    let mut provider = BulkMemory::new(true);
    let rows = [("docs/a.txt", Some("old")), ("docs/b.txt", None)]
        .map(|(rel, here)| changed_on_the_server(&provider, local.path(), rel, here));
    let stage = local
        .path()
        .join("docs")
        .join(crate::cloud_service::download_stage::NAME);
    std::fs::create_dir_all(&stage).unwrap();
    let lock = std::fs::File::create(stage.join("aerocloud.aerolock")).unwrap();
    lock.try_lock().expect("setup: the other AeroFTP has it");
    std::fs::write(stage.join("a.txt"), "theirs").unwrap();

    let (svc, outcomes) = cycle(&mut provider, &config(local.path()), &rows).await;
    for (row, outcome) in rows.iter().zip(&outcomes) {
        let name = &row.relative_path;
        assert_eq!(outcome.as_ref().unwrap(), &SyncAction::Skip, "{name}");
        assert_eq!(
            svc.withheld_updates.lock().unwrap()[name].0,
            CloudService::STAGE_BUSY
        );
        let mut result = crate::cloud_service::SyncOperationResult {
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
        svc.record_sync_action(
            &mut result,
            &config(local.path()),
            row,
            outcome.as_ref().unwrap(),
        );
        assert!(
            result.skipped_details[0].deferred,
            "{name}: the panel says so"
        );
    }
    let remote = provider.remote();
    assert!(remote.bulk_downloads.is_empty() && remote.singles.is_empty());
    assert_eq!(
        std::fs::read(local.path().join("docs/a.txt")).unwrap(),
        b"old"
    );
    assert!(!local.path().join("docs/b.txt").exists());
    assert_eq!(std::fs::read(stage.join("a.txt")).unwrap(), b"theirs");
}

/// A file the bulk hands back is downloaded alone, unless it was edited here
/// while the bulk ran.
#[tokio::test]
async fn a_download_the_bulk_hands_back_keeps_a_file_edited_meanwhile() {
    let local = tempfile::tempdir().unwrap();
    let mut provider = BulkMemory::new(true);
    let rows: Vec<_> = (0..3)
        .map(|i| {
            let rel = format!("docs/f{i}.txt");
            changed_on_the_server(&provider, local.path(), &rel, Some("old"))
        })
        .collect();
    let edited = local.path().join("docs/f0.txt");
    {
        let mut remote = provider.remote();
        remote.refused = ["f0.txt", "f1.txt"].map(String::from).into();
        remote.edited_while_sent = Some(edited.clone());
    }
    let (_, outcomes) = cycle(&mut provider, &config(local.path()), &rows).await;
    assert_eq!(std::fs::read(&edited).unwrap(), b"edited while it went up");
    assert_eq!(outcomes[0].as_ref().unwrap(), &SyncAction::Skip);
    for name in ["docs/f1.txt", "docs/f2.txt"] {
        assert_eq!(
            std::fs::read(local.path().join(name)).unwrap(),
            b"from the server"
        );
    }
    assert_eq!(outcomes[1].as_ref().unwrap(), &SyncAction::Download);
    assert_eq!(outcomes[2].as_ref().unwrap(), &SyncAction::Download);
    assert_eq!(provider.remote().singles, ["down /remote/docs/f1.txt"]);
}

/// The bulk hands two files back, and their folder can no longer be entered:
/// each is an error of its row, neither is downloaded alone, and the file of
/// another folder is downloaded.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_download_the_bulk_hands_back_reports_a_file_it_cannot_look_at() {
    use std::os::unix::fs::PermissionsExt;
    if !a_folder_can_be_closed() {
        return;
    }
    let local = tempfile::tempdir().unwrap();
    let mut provider = BulkMemory::new(true);
    let rows = ["docs/f0.txt", "docs/f1.txt", "other/f2.txt"]
        .map(|rel| changed_on_the_server(&provider, local.path(), rel, Some("old")));
    let folder = local.path().join("docs");
    {
        let mut remote = provider.remote();
        remote.refused = ["f0.txt", "f1.txt"].map(String::from).into();
        remote.closed_while_sent = Some(folder.clone());
    }
    let (_, outcomes) = cycle(&mut provider, &config(local.path()), &rows).await;
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
    let remote = provider.remote();
    assert_eq!(remote.bulk_downloads.len(), 1, "the premise");
    // Alone in its folder, the third file never goes to the bulk.
    assert_eq!(remote.singles, ["down /remote/other/f2.txt"]);
    for outcome in &outcomes[..2] {
        assert!(
            outcome
                .as_ref()
                .is_err_and(|e| e.contains("cannot check the local path")),
            "{outcome:?}"
        );
    }
    assert_eq!(outcomes[2].as_ref().unwrap(), &SyncAction::Download);
    for (name, content) in [
        ("docs/f0.txt", &b"old"[..]),
        ("docs/f1.txt", b"old"),
        ("other/f2.txt", b"from the server"),
    ] {
        assert_eq!(std::fs::read(local.path().join(name)).unwrap(), content);
    }
}

/// A destination that cannot be written, or not even looked at, is an error of
/// its row, not a file changed here. The rest of the run is downloaded.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_bulk_download_reports_a_destination_it_cannot_use() {
    let local = tempfile::tempdir().unwrap();
    let mut provider = BulkMemory::new(true);
    let too_long = format!("docs/{}", "n".repeat(300));
    let rows = [
        too_long.as_str(),
        "docs/f1.txt",
        "docs/f2.txt",
        "file/f3.txt",
        "file/f4.txt",
    ]
    .map(|rel| changed_on_the_server(&provider, local.path(), rel, None));
    // A file stands where the folder of the last two should be.
    std::fs::remove_dir(local.path().join("file")).unwrap();
    std::fs::write(local.path().join("file"), "mine").unwrap();
    let (_, outcomes) = cycle(&mut provider, &config(local.path()), &rows).await;
    for index in [0, 3, 4] {
        assert!(outcomes[index].is_err(), "{index}: {:?}", outcomes[index]);
    }
    for index in [1, 2] {
        assert_eq!(outcomes[index].as_ref().unwrap(), &SyncAction::Download);
    }
    assert_eq!(provider.remote().bulk_downloads.len(), 1);
    assert_eq!(std::fs::read(local.path().join("file")).unwrap(), b"mine");
}

/// The scan listed the files and their folder can no longer be entered: each is
/// an error of its row, not a file changed here, and nothing is downloaded.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_bulk_download_reports_a_scanned_file_it_cannot_look_at() {
    use std::os::unix::fs::PermissionsExt;
    if !a_folder_can_be_closed() {
        return;
    }
    let local = tempfile::tempdir().unwrap();
    let mut provider = BulkMemory::new(true);
    let rows = ["docs/f0.txt", "docs/f1.txt"]
        .map(|rel| changed_on_the_server(&provider, local.path(), rel, Some("old")));
    let folder = local.path().join("docs");
    let mode = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let mut svc = CloudService::new();
    let closed = folder.clone();
    svc.before_download_check = Some(Arc::new(move || mode(&closed, 0o000)));
    let outcomes = cycle_of(&svc, &mut provider, &config(local.path()), &rows).await;
    mode(&folder, 0o755);
    for outcome in &outcomes {
        assert!(
            outcome
                .as_ref()
                .is_err_and(|e| e.contains("cannot check the local path")),
            "{outcome:?}"
        );
    }
    assert!(provider.remote().bulk_downloads.is_empty());
    assert_eq!(std::fs::read(folder.join("f0.txt")).unwrap(), b"old");
}

/// Proton Drive lists the stored, encrypted size of a file whose uploader
/// claimed none: a listing (after a bulk) or a `stat` (after one upload)
/// that shows only that size says nothing of what was sent, and the file
/// is stamped with the server's time as usual. A claimed size that differs
/// does say another client wrote it: the file keeps the time it was sent.
#[tokio::test]
async fn only_a_claimed_size_tells_a_proton_file_from_what_was_sent() {
    for bulk in [true, false] {
        for claimed in [false, true] {
            let local = tempfile::tempdir().unwrap();
            let comparisons = new_local_files(local.path(), 2);
            let sent_time = mtime(&local.path().join("docs/f0.txt"));
            let mut provider = BulkMemory::new(bulk);
            if claimed {
                provider.remote().claimed.insert("f0.txt".into(), 9999);
            } else {
                provider.remote().listed_size.insert("f0.txt".into(), 9999);
            }
            let (svc, outcomes) = cycle(&mut provider, &config(local.path()), &comparisons).await;
            assert!(outcomes.iter().all(|o| o.is_ok()));
            let stamped = mtime(&local.path().join("docs/f0.txt"));
            let landed = svc.landed.lock().unwrap()["docs/f0.txt"];
            if claimed {
                assert_eq!(
                    stamped, sent_time,
                    "bulk {bulk}: a different claimed size is another write"
                );
                assert_eq!(landed.modified, sent_time);
            } else {
                assert_eq!(
                    stamped,
                    server_time(),
                    "bulk {bulk}: a storage size is no evidence"
                );
                assert_eq!(landed.modified, server_time());
            }
        }
    }
}

/// P1 finding 1 regression: native bulk downloads write directly to target
/// paths without pre-install identity staging, so they MUST NOT certify
/// downloaded files via a post-transfer path read (preventing a same-size
/// concurrent local edit from receiving `IN_SYNC`).
#[tokio::test]
async fn bulk_download_never_certifies_post_transfer_path_read() {
    let local = tempfile::tempdir().unwrap();
    let mut provider = BulkMemory::new(true);
    let mut comparisons = Vec::new();
    for i in 0..2 {
        let rel = format!("docs/dl_{i}.txt");
        let remote_path = format!("/remote/{rel}");
        provider
            .remote()
            .files
            .insert(remote_path.clone(), b"abcd".to_vec());
        comparisons.push(FileComparison {
            relative_path: rel.clone(),
            local_relative_path: Some(rel),
            remote_relative_path: None,
            name_match_blocked: false,
            status: SyncStatus::RemoteOnly,
            local_info: None,
            remote_info: Some(FileInfo {
                name: format!("dl_{i}.txt"),
                path: remote_path,
                size: 4,
                modified: Some(server_time()),
                is_dir: false,
                checksum_alg: None,
                checksum: None,
            }),
            is_dir: false,
            sync_reason: String::new(),
            previously_synced: false,
            baseline_key: None,
            recovery_fence_keys: Vec::new(),
            recovery_fence_tokens: Vec::new(),
        });
    }
    let (svc, outcomes) = cycle(&mut provider, &config(local.path()), &comparisons).await;
    assert!(outcomes
        .iter()
        .all(|o| matches!(o, Ok(SyncAction::Download))));
    assert!(
        svc.take_cycle_verified_entries().is_empty(),
        "bulk download must not certify files from post-transfer path reads"
    );
}

/// A packaged build installs every download through the guarded single-file
/// path, so nothing of it is handed to the native bulk. A new file is the case
/// the bulk would take: the unguarded service shows that it does.
#[tokio::test]
async fn a_guarded_download_never_goes_through_the_bulk() {
    for guarded in [false, true] {
        let local = tempfile::tempdir().unwrap();
        let mut provider = BulkMemory::new(true);
        let rows: Vec<_> = ["one.txt", "two.txt"]
            .iter()
            .map(|rel| changed_on_the_server(&provider, local.path(), rel, None))
            .collect();
        let mut svc = CloudService::new();
        svc.force_packaged_download_guard = guarded;
        let outcomes = cycle_of(&svc, &mut provider, &config(local.path()), &rows).await;
        assert!(outcomes
            .iter()
            .all(|o| matches!(o, Ok(SyncAction::Download))));
        assert_eq!(provider.remote().bulk_downloads.is_empty(), guarded);
        assert_eq!(provider.remote().singles.len(), if guarded { 2 } else { 0 });
    }
}
