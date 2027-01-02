//! Atomic file write helper for safe downloads.
//!
//! Prevents 0-byte files by writing to a `.aerotmp` temporary file first,
//! then atomically renaming to the final path only on success.
//! If the download fails mid-stream, the temp file is cleaned up.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::multi_thread::RangeSourceFingerprint;
use super::private_temp;
use super::types::ProviderError;

/// Global flag: when true, skip .aerotmp and write directly to the final path.
/// Set via `set_inplace_mode(true)` from the CLI when --inplace is passed.
static INPLACE_MODE: AtomicBool = AtomicBool::new(false);

/// Enable or disable inplace mode (skip .aerotmp temp files).
pub fn set_inplace_mode(enabled: bool) {
    INPLACE_MODE.store(enabled, Ordering::Relaxed);
}

pub(crate) fn inplace_active() -> bool {
    INPLACE_MODE.load(Ordering::Relaxed)
}

/// Generate the dedicated temp path used by out-of-order read-ahead downloads.
/// It must stay distinct from `.aerotmp`: a pre-sized, out-of-order partial is
/// not safe for the length-based resumable writer to append to or commit.
pub fn readahead_temp_path_for(final_path: &Path) -> PathBuf {
    crate::util::temp_name::sibling(final_path, ".aeroardtmp")
}

/// The record a resumable part keeps of the version of the file it was
/// started from: `<final>.aerosrctmp`, next to its `<final>.aerotmp`.
pub fn part_record_path_for(final_path: &Path) -> PathBuf {
    crate::util::temp_name::sibling(final_path, ".aerosrctmp")
}

/// The record of the part at `temp`, when `temp` is a resumable part.
fn record_of_part(temp: &Path) -> Option<PathBuf> {
    (temp.extension()? == "aerotmp").then(|| temp.with_extension("aerosrctmp"))
}

/// True for a private folder a download fills before it publishes its files
/// (Proton CLI: one per bulk and one per single file; AeroCloud: one per
/// destination folder, `cloud_service::download_stage`; a classic download
/// that owes a failed delta download its remote metadata,
/// `delta_sync_rsync::ClassicFallbackStage`). It sits in the destination
/// folder for the length of the transfer, and a crash can leave it behind:
/// scans and watchers must never take it for content. Destination filename
/// probes use the same protection for their owned private folder, and so
/// does a move across devices for the copy it prepares and the source
/// entries it takes before removing them, and a file version while it is
/// saved or restored (`sync_versioning`).
pub fn is_download_staging_dir_name(name: &str) -> bool {
    name.starts_with(".aeroftp-proton-bulk-")
        || name.starts_with(".aeroftp-mega-bulk-")
        || name.starts_with(".aeroftp-proton-dl-")
        || name.starts_with(".aeroftp-name-probe-")
        || name.starts_with(".aeroftp-fallback-dl-")
        || name.starts_with(".aeroftp-move-")
        || name.starts_with(".aeroftp-version-")
}

/// [`is_download_staging_dir_name`] for an entry name as a directory listing
/// gives it. The prefixes are ASCII, so the lossy form of a name that is not
/// UTF-8 decides the same way. Every walk that plans transfers or compares
/// local trees skips such an entry below its root, with what it holds.
pub fn is_download_staging_name(name: &std::ffi::OsStr) -> bool {
    is_download_staging_dir_name(&name.to_string_lossy())
}

/// True for local download sidecars that filesystem watchers must hide.
pub fn is_download_temp_path(path: &str) -> bool {
    path.ends_with(".aerotmp")
        || path.ends_with(".aeroardtmp")
        || path.ends_with(".aerosegtmp")
        || path.ends_with(".aerosrctmp")
}

/// What a part record holds. `format` lets a later layout be told from this
/// one: a record of another format is no record, and its part starts over.
#[derive(serde::Serialize, serde::Deserialize)]
struct PartRecord {
    format: u32,
    source: RangeSourceFingerprint,
    #[serde(default)]
    provenance: Option<ResumeSource>,
}

const PART_RECORD_FORMAT: u32 = 2;

/// A durable source namespace, separate from its version validators. Only
/// non-secret provider/authority/account/resource identifiers belong here;
/// credentials, bearer tokens and signed download URLs must never be inputs.
/// Store only the digest, preserving case and field boundaries in its input.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct ResumeSource(String);

impl ResumeSource {
    /// A profile is a settings slot, not an authenticated account. Without
    /// the latter, do not let a leftover vouch for a later authorization.
    /// Identified accounts keep the same namespace across token refreshes.
    pub fn account(profile: &str, authenticated_account: Option<&str>) -> String {
        match authenticated_account.filter(|account| !account.is_empty()) {
            Some(account) => serde_json::json!([profile, account]).to_string(),
            None => format!("unidentified:{}", uuid::Uuid::new_v4()),
        }
    }

    pub fn new(provider: &str, endpoint: &str, account: &str, resource: &str) -> Self {
        use sha2::{Digest, Sha256};
        let endpoint = match reqwest::Url::parse(endpoint) {
            Ok(mut url) => {
                let _ = url.set_username("");
                let _ = url.set_password(None);
                url.set_query(None);
                url.set_fragment(None);
                url.to_string()
            }
            Err(_) => endpoint.to_string(),
        };
        let encoded = serde_json::to_vec(&(provider, endpoint, account, resource))
            .expect("source identity strings serialize");
        Self(hex::encode(Sha256::digest(encoded)))
    }
}

/// A record is a few hundred bytes; anything larger is not one.
const PART_RECORD_MAX_BYTES: u64 = 64 * 1024;

/// The version the record at `record` names, or `None` when there is no
/// readable record there. Only a regular file is read: a symlink or a FIFO
/// planted at the name is no record (and a FIFO would block the open).
async fn read_part_record(record: &Path) -> Option<PartRecord> {
    if !fs::symlink_metadata(record).await.ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(record)
        .await
        .ok()?
        .take(PART_RECORD_MAX_BYTES)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    parse_part_record(&bytes)
}

/// [`read_part_record`] off the async runtime.
fn read_part_record_now(record: &Path) -> Option<PartRecord> {
    if !std::fs::symlink_metadata(record).ok()?.is_file() {
        return None;
    }
    parse_part_record(&read_record_bytes(record).ok()?)
}

fn parse_part_record(bytes: &[u8]) -> Option<PartRecord> {
    let parsed: PartRecord = serde_json::from_slice(bytes).ok()?;
    (parsed.format == PART_RECORD_FORMAT).then_some(parsed)
}

/// Write the record at `record`. Whatever is at the name goes first and the
/// record is then created new, so a symlink planted there is replaced, never
/// written through.
async fn write_part_record(
    record: &Path,
    source: &RangeSourceFingerprint,
    provenance: Option<&ResumeSource>,
) -> std::io::Result<()> {
    remove_part_record(record).await;
    let body = serde_json::to_vec(&PartRecord {
        format: PART_RECORD_FORMAT,
        source: source.clone(),
        provenance: provenance.cloned(),
    })
    .map_err(std::io::Error::other)?;
    let mut file = private_temp::create_off_runtime(record).await?;
    file.write_all(&body).await?;
    file.flush().await
}

/// Whether an attempt to remove a record found that there is none. A record's
/// name is longer than its part's: where only the part's fits the limit of the
/// disk, no record was ever written.
fn there_was_no_record(error: &std::io::Error) -> bool {
    use std::io::ErrorKind::{InvalidFilename, NotFound};
    matches!(error.kind(), NotFound | InvalidFilename)
}

/// Remove the record at `record`, if there is one.
async fn remove_part_record(record: &Path) {
    if let Err(e) = fs::remove_file(record).await {
        if !there_was_no_record(&e) {
            tracing::debug!("could not remove {}: {e}", record.display());
        }
    }
}

/// Completion of abandoned resumable writes. A shared future keeps cleanup
/// alive if its runtime or an awaiting retry is cancelled; another retry can
/// drive the same attempt. Independently live writers are never registered.
mod part_settlement {
    use std::collections::HashMap;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex, OnceLock};

    use futures_util::future::{BoxFuture, Shared};
    use futures_util::FutureExt;

    use super::{fs, ClaimedWriter};
    use tokio::io::AsyncWriteExt;

    type Completion = Shared<BoxFuture<'static, Result<(), Arc<io::Error>>>>;

    #[derive(Clone)]
    struct Pending {
        attempt: Arc<()>,
        completion: Completion,
        retry_record: Option<PathBuf>,
    }

    fn pending() -> &'static Mutex<HashMap<PathBuf, Vec<Pending>>> {
        static PENDING: OnceLock<Mutex<HashMap<PathBuf, Vec<Pending>>>> = OnceLock::new();
        PENDING.get_or_init(Mutex::default)
    }

    /// Resolve the parent, never the part itself: aliases of the directory
    /// share a barrier, and a symlink at the part is still refused by open.
    pub(super) async fn key(path: &Path) -> io::Result<PathBuf> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let parent = fs::canonicalize(parent).await?;
        Ok(parent.join(path.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "download path has no filename")
        })?))
    }

    /// [`key`] for a caller that cannot await (a `Drop`).
    pub(super) fn key_now(path: &Path) -> io::Result<PathBuf> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let parent = std::fs::canonicalize(parent)?;
        Ok(parent.join(path.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "download path has no filename")
        })?))
    }

    /// Whether an abandoned attempt on `key` has not settled yet.
    pub(super) fn is_settling(key: &Path) -> bool {
        pending()
            .lock()
            .expect("part settlement mutex poisoned")
            .get(key)
            .is_some_and(|work| !work.is_empty())
    }

    /// Register `operation` as a settlement of `key`: the next measurement,
    /// open or hand-over of that part waits until it has run.
    pub(super) fn defer(
        key: PathBuf,
        operation: impl std::future::Future<Output = io::Result<()>> + Send + 'static,
    ) {
        let completion = operation
            .map(|result| result.map_err(Arc::new))
            .boxed()
            .shared();
        register_completion(key, completion, None);
    }

    pub(super) async fn wait(key: &Path) -> io::Result<()> {
        loop {
            let work: Vec<_> = pending()
                .lock()
                .expect("part settlement mutex poisoned")
                .get(key)
                .cloned()
                .unwrap_or_default();
            if work.is_empty() {
                return Ok(());
            }
            for part in work {
                if let Err(error) = part.completion.await {
                    let Some(record) = part.retry_record else {
                        return Err(super::copy_io_error(&error));
                    };
                    let recovery = {
                        let mut pending = pending().lock().expect("part settlement mutex poisoned");
                        let Some(parts) = pending.get_mut(key) else {
                            continue;
                        };
                        let Some(current) = parts
                            .iter_mut()
                            .find(|p| Arc::ptr_eq(&p.attempt, &part.attempt))
                        else {
                            // Another waiter already owns recovery. Join its
                            // generation on the next pass instead of removing
                            // a record that may belong to a newer writer.
                            continue;
                        };
                        let attempt = Arc::new(());
                        let retry_record = record.clone();
                        let temp = key.to_path_buf();
                        let claim_path = temp.clone();
                        let operation = async move {
                            // Another process may have claimed the part since
                            // the failed owner closed. Invalidate only while
                            // holding the same filesystem claim as an opener.
                            let owner = super::claimed(move || {
                                match super::temp_claim::open_to_append(&claim_path) {
                                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                                        super::temp_claim::create(&claim_path)
                                    }
                                    result => result,
                                }
                            })
                            .await
                            .map_err(Arc::new)?;
                            let result = super::forget_part_record(&record).await;
                            drop(owner);
                            result.map_err(Arc::new)?;
                            discard_invalid_part(temp).await.map_err(Arc::new)
                        }
                        .boxed()
                        .shared();
                        let completion =
                            tracked_completion(key.to_path_buf(), attempt.clone(), operation, true);
                        *current = Pending {
                            attempt,
                            completion: completion.clone(),
                            retry_record: Some(retry_record),
                        };
                        completion
                    };
                    // Progress recovery even if its only waiter is cancelled
                    // after the blocking claim starts. The registry retains
                    // failures; only successful invalidation clears them.
                    drive(recovery.clone());
                    recovery
                        .await
                        .map_err(|error| super::copy_io_error(&error))?;
                }
            }
        }
    }

    pub(super) fn register(
        key: PathBuf,
        mut writer: ClaimedWriter,
        record: Option<PathBuf>,
        write_failed: bool,
    ) {
        let path = key.clone();
        let retry_record = record.clone();
        let completion = async move {
            let flushed = writer.flush().await;
            let discard = record.is_some() && (write_failed || flushed.is_err());
            // A delayed write error invalidates the recorded prefix. Keep
            // the claim until this record is gone, before a retry can open.
            let invalidated = if write_failed || flushed.is_err() {
                if let Some(record) = record {
                    super::forget_part_record(&record).await
                } else {
                    Ok(())
                }
            } else {
                Ok(())
            };
            if let Err(error) = &flushed {
                tracing::warn!(
                    "abandoned download write failed at {}: {error}",
                    path.display()
                );
            }
            // flush joined the local operation. Closing this owner now
            // explicitly unlocks even if a child inherited its descriptor.
            drop(writer);
            invalidated.map_err(Arc::new)?;
            if discard {
                discard_invalid_part(path).await.map_err(Arc::new)?;
            }
            Ok(())
        }
        .boxed()
        .shared();
        register_completion(key, completion, retry_record);
    }

    /// An invalidated failed-write prefix cannot be resumed. Remove it
    /// before clearing the barrier: AtomicFile must not have to guess its
    /// ownership on Windows or filesystems without usable locks. The owner
    /// has closed first, and the existing removal guard refuses live writers.
    async fn discard_invalid_part(temp: PathBuf) -> io::Result<()> {
        // The record is already invalidated: do not unlink it again after
        // removing the part, when a different writer could have its name.
        tokio::task::spawn_blocking(move || super::temp_claim::remove_unless_live(&temp))
            .await
            .map_err(io::Error::other)?
    }

    /// Finalization owns sync/rename/unlink as well as the file. Those local
    /// operations cannot be rolled back by dropping their await, so retain
    /// their entire owner until they end. An independently live operation is
    /// not registered; only abandoning this await installs its barrier.
    pub(super) async fn finish(
        key: PathBuf,
        operation: impl std::future::Future<Output = io::Result<()>> + Send + 'static,
    ) -> io::Result<()> {
        let completion = operation
            .map(|result| result.map_err(Arc::new))
            .boxed()
            .shared();
        let abandoned = Abandoned {
            key,
            completion: Some(completion.clone()),
        };
        let result = completion.await;
        abandoned.no_more();
        result.map_err(|error| super::copy_io_error(&error))
    }

    /// Work that goes on when whoever awaits it is dropped: from then on the
    /// next measurement, open or hand-over of the part waits for its end.
    pub(super) struct Abandoned {
        key: PathBuf,
        completion: Option<Completion>,
    }

    impl Abandoned {
        /// `end` is awaited only if this is dropped before [`Self::no_more`].
        pub(super) fn when_dropped(
            key: &Path,
            end: impl std::future::Future<Output = io::Result<()>> + Send + 'static,
        ) -> Self {
            let completion = end.map(|ended| ended.map_err(Arc::new)).boxed().shared();
            Self {
                key: key.to_path_buf(),
                completion: Some(completion),
            }
        }

        /// It was awaited to its end.
        pub(super) fn no_more(mut self) {
            self.completion = None;
        }
    }

    impl Drop for Abandoned {
        fn drop(&mut self) {
            if let Some(completion) = self.completion.take() {
                register_completion(self.key.clone(), completion, None);
            }
        }
    }

    fn tracked_completion(
        path: PathBuf,
        generation: Arc<()>,
        operation: Completion,
        retain_failure: bool,
    ) -> Completion {
        async move {
            let result = operation.await;
            if result.is_ok() || !retain_failure {
                let mut pending = pending().lock().expect("part settlement mutex poisoned");
                if let Some(parts) = pending.get_mut(&path) {
                    parts.retain(|part| !Arc::ptr_eq(&part.attempt, &generation));
                    if parts.is_empty() {
                        pending.remove(&path);
                    }
                }
            }
            result
        }
        .boxed()
        .shared()
    }

    fn register_completion(key: PathBuf, operation: Completion, retry_record: Option<PathBuf>) {
        let attempt = Arc::new(());
        let completion = tracked_completion(
            key.clone(),
            attempt.clone(),
            operation,
            retry_record.is_some(),
        );
        pending()
            .lock()
            .expect("part settlement mutex poisoned")
            .entry(key)
            .or_default()
            .push(Pending {
                attempt,
                completion: completion.clone(),
                retry_record,
            });
        drive(completion);
    }

    fn drive(completion: Completion) {
        // A runtime is not required at Drop: the next open also polls this
        // shared completion. If this task is aborted, the registry retains it.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Err(error) = completion.await {
                    // A later waiter retries record invalidation. Until it
                    // succeeds, the failed-write prefix stays refused. Normal
                    // finalization errors have already closed their owner.
                    tracing::warn!("could not settle abandoned download part: {error}");
                }
            });
        }
    }
}

fn copy_io_error(error: &std::io::Error) -> std::io::Error {
    error
        .raw_os_error()
        .map(std::io::Error::from_raw_os_error)
        .unwrap_or_else(|| std::io::Error::new(error.kind(), error.to_string()))
}

async fn forget_part_record(record: &Path) -> std::io::Result<()> {
    match fs::remove_file(record).await {
        Err(error) if !there_was_no_record(&error) => Err(error),
        _ => Ok(()),
    }
}

/// The length of the part a download of `final_path` goes on from: its
/// `.aerotmp`, when that keeps a record of the version it was started from.
/// The download then checks the record against the file as it is now, and
/// starts over when they differ.
///
/// A part with no record is removed here, unless a live download holds it,
/// and the length is 0. Such a part may be any writer's leftover (a crash, a
/// download that never keeps parts, another server), so its length is no
/// offset into this file; asking the server for the bytes after it joined
/// two versions, or wrote a tail behind a run of zeros.
pub async fn resumable_part_len(final_path: &Path) -> u64 {
    let temp = AtomicFile::temp_path_for(final_path);
    let Ok(key) = part_settlement::key(&temp).await else {
        return 0;
    };
    if let Err(error) = part_settlement::wait(&key).await {
        tracing::warn!("download part is not safe to resume: {error}");
        return 0;
    }
    let Ok(meta) = fs::symlink_metadata(&temp).await else {
        return 0;
    };
    let record = part_record_path_for(final_path);
    if meta.is_file()
        && read_part_record(&record)
            .await
            .is_some_and(|recorded| names_a_resumable_version(&recorded))
    {
        return meta.len();
    }
    #[cfg(test)]
    hand_over_hook::before_the_part_removal();
    let removed =
        tokio::task::spawn_blocking(move || remove_part_unless_resumable(&temp, &record)).await;
    match removed {
        Ok(Ok(Some(kept))) => kept,
        Ok(Err(e)) => {
            tracing::debug!("a part with no record was kept: {e}");
            0
        }
        _ => 0,
    }
}

/// Whether a part's record names the version the part was started from, so
/// that the part may be resumed (the provider then checks that version).
fn names_a_resumable_version(recorded: &PartRecord) -> bool {
    recorded.provenance.is_some() && recorded.source.pins_a_version()
}

/// [`remove_temp_unless_live`] for a part [`resumable_part_len`] found with
/// no record that names a version. A hand-back puts the part at its name
/// before its record, both under the part's claim: one that finished
/// between that look and this removal left a part that may be resumed. So
/// while this call holds the part, the record is read again, and one that
/// names a version now keeps the part and its record: `Ok(Some(length))`.
fn remove_part_unless_resumable(temp: &Path, record: &Path) -> std::io::Result<Option<u64>> {
    let mut kept = None;
    let removed = temp_claim::remove_unless_live_or_keep(temp, || {
        let is_file = std::fs::symlink_metadata(temp)
            .ok()
            .filter(|meta| meta.is_file());
        if let Some(meta) = is_file.filter(|_| {
            read_part_record_now(record)
                .is_some_and(|recorded| names_a_resumable_version(&recorded))
        }) {
            kept = Some(meta.len());
            return false;
        }
        remove_record_of(temp);
        true
    });
    removed.map(|_| kept)
}

/// Hand the resumable part of a download into `from` (its `.aerotmp` and the
/// record of the version it was started from) over to a download into `to`,
/// so that one goes on from it. A classic download that owes a failed delta
/// download its remote metadata writes into a private stage
/// (`delta_sync_rsync::ClassicFallbackStage`) whose name is new at every
/// attempt: the part is handed into the stage when it opens and back to the
/// target when it closes unpublished, so a retry still resumes. Whether the
/// part may be resumed is decided later, as for any part
/// ([`resumable_part_len`] and the provider's version check).
///
/// `Ok(false)`, with nothing moved, when there is no part with a record, or
/// when `to` already has a part or a record. A part another writer holds is
/// refused by its claim.
///
/// The claim on the part is what reserves the pair, at `from` and then at
/// `to`: every writer that writes a part or its record holds the part's
/// claim first, and every reader that removes a part takes it first, in any
/// process. The part goes first, under a name that refuses one already
/// there (a hard link, or on a filesystem without them, FAT or exFAT, the
/// native rename that refuses an existing name): once it is at `to`, no
/// download can write the record there until the claim ends. The record,
/// a few hundred bytes, is then created new at `to` from its bytes, never
/// moved: nothing a hand-back gives back is ever a name at `to` that someone
/// else could have taken, and the part and its record always arrive
/// together from one source. The record at `from` goes before the part
/// leaves, while the claim still holds `from`, and comes back if the part
/// does.
///
/// Where the claim takes no lock (see [`temp_claim`]: every platform but
/// Linux, and network shares on Linux), nothing reserves the pair, and the
/// hand-back refuses (`Ok(false)`). So does a filesystem with no step that
/// refuses an existing name (an `Err`, logged by the callers): the only step
/// left there is a rename that replaces. Either way the part stays where it
/// is: at the target on a hand-in, and the download in the stage starts from
/// zero; in the stage on a hand-back, and it goes with the stage's folder.
/// So on macOS and Windows, and on a network share, a classic download that
/// owes a failed delta download its metadata never resumes from an earlier
/// attempt's part: it starts from zero each time, as before parts followed
/// a stage. A plain resumable download of the target is not affected.
pub async fn hand_over_resumable_part(from: &Path, to: &Path) -> std::io::Result<bool> {
    // The attempt that left the part may have been abandoned a moment ago and
    // still hold its claim while it flushes (`part_settlement`): the part is
    // taken once that has settled. A part whose abandoned write failed is
    // not resumable, and it stays where it is.
    match part_settlement::key(&AtomicFile::temp_path_for(from)).await {
        Ok(key) => {
            if part_settlement::wait(&key).await.is_err() {
                return Ok(false);
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    }
    let (from, to) = (from.to_path_buf(), to.to_path_buf());
    tokio::task::spawn_blocking(move || hand_over_resumable_part_now(&from, &to))
        .await
        .map_err(std::io::Error::other)?
}

/// [`hand_over_resumable_part`] for a caller that owns `keep`, the owner of
/// the folder `to` lives in, and gets it back with the result. `keep` goes
/// with the blocking handover and comes back through a channel, and it must
/// be the one that gives the part back: its `Drop` hands what is at `to`
/// back to `from` before the folder goes, as [`hand_over_resumable_part_on_close`]
/// does for a stage. When the caller's future is dropped while the
/// handover runs, or after the worker gave `keep` to the channel and before
/// the caller took it (CodeRabbit review 6434452413 on #1666), `keep` is
/// dropped where it is, and its `Drop` is the one hand-back: the folder
/// never goes with the part still in it, and nothing else gives it back. An
/// `Err` says the handover's worker itself failed, and `keep` went with it.
pub async fn hand_over_resumable_part_into<K: Send + 'static>(
    from: &Path,
    to: &Path,
    keep: K,
) -> std::io::Result<(std::io::Result<bool>, K)> {
    match part_settlement::key(&AtomicFile::temp_path_for(from)).await {
        Ok(key) => {
            if part_settlement::wait(&key).await.is_err() {
                return Ok((Ok(false), keep));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Ok(false), keep)),
        Err(e) => return Ok((Err(e), keep)),
    }
    let (from, to) = (from.to_path_buf(), to.to_path_buf());
    let (sent, received) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let handed = hand_over_resumable_part_now(&from, &to);
        #[cfg(test)]
        hand_over_hook::after_the_worker(&to);
        // A caller gone already gets nothing: `keep` comes back in the
        // error and is dropped here, and its `Drop` gives the part back.
        let delivered = sent.send((handed, keep)).is_ok();
        #[cfg(test)]
        hand_over_hook::after_the_send(&to, delivered);
        #[cfg(not(test))]
        let _ = delivered;
    });
    received.await.map_err(std::io::Error::other)
}

/// [`hand_over_resumable_part`] for an owner that closes in a `Drop` and
/// cannot await; `keep` (the folder `from` lives in) is dropped after it.
/// It runs here, unless the attempt that left the part was abandoned and has
/// not settled yet: then it is registered as a settlement of the part of
/// `to`, so the next measurement, open or hand-over of `to` waits until it
/// has run, and `keep` lives until then. A failure is logged: the part is
/// then lost with its folder, as it was before parts followed a stage.
pub fn hand_over_resumable_part_on_close<K: Send + 'static>(from: PathBuf, to: PathBuf, keep: K) {
    let warn = |to: &Path, e: &std::io::Error| {
        tracing::warn!(
            "the partial download of {} could not be kept for a resume: {e}",
            to.display()
        );
    };
    let settling = part_settlement::key_now(&AtomicFile::temp_path_for(&from))
        .is_ok_and(|key| part_settlement::is_settling(&key));
    let key = part_settlement::key_now(&AtomicFile::temp_path_for(&to));
    match (settling, tokio::runtime::Handle::try_current(), key) {
        (true, Ok(_), Ok(key)) => part_settlement::defer(key, async move {
            if let Err(e) = hand_over_resumable_part(&from, &to).await {
                warn(&to, &e);
            }
            drop(keep);
            Ok(())
        }),
        _ => {
            if let Err(e) = hand_over_resumable_part_now(&from, &to) {
                warn(&to, &e);
            }
            drop(keep);
        }
    }
}

fn hand_over_resumable_part_now(from: &Path, to: &Path) -> std::io::Result<bool> {
    let is_file = |path: &Path| -> std::io::Result<bool> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => Ok(meta.is_file()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    };
    let is_there = |path: &Path| -> std::io::Result<bool> {
        match std::fs::symlink_metadata(path) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    };
    let (temp_from, temp_to) = (
        AtomicFile::temp_path_for(from),
        AtomicFile::temp_path_for(to),
    );
    let (record_from, record_to) = (part_record_path_for(from), part_record_path_for(to));
    if !is_file(&temp_from)? || !is_file(&record_from)? {
        return Ok(false);
    }
    if is_there(&temp_to)? || is_there(&record_to)? {
        return Ok(false);
    }
    #[cfg(test)]
    hand_over_hook::after_the_check();
    let claim = temp_claim::open_to_append(&temp_from)?;
    #[cfg(test)]
    let locked = claim.locked() && !hand_over_hook::locks_unused();
    #[cfg(not(test))]
    let locked = claim.locked();
    if !locked {
        tracing::debug!(
            "{} is not handed over: nothing here reserves its name for it",
            temp_from.display()
        );
        return Ok(false);
    }
    let record = read_record_bytes(&record_from)?;
    // While the claim holds the part at `from`, no writer can write a
    // record there: the record goes now, and comes back if the part stays.
    std::fs::remove_file(&record_from)?;
    let restore_record = || {
        if let Err(e) = create_record(&record_from, &record) {
            tracing::debug!(
                "{} lost its record, it will not be resumed: {e}",
                temp_from.display()
            );
        }
    };
    let part = match take_new_name(&temp_from, &temp_to) {
        Ok(Some(part)) => part,
        Ok(None) => {
            restore_record();
            return Ok(false);
        }
        Err(e) => {
            restore_record();
            return Err(e);
        }
    };
    #[cfg(test)]
    hand_over_hook::after_the_part();
    // The part at `to` is under the claim: a record there now was put by
    // something that ignores the claims, and stays its own.
    if let Err(e) = create_record(&record_to, &record) {
        let back = match part {
            // `from` still names the part: its new name goes if it is still
            // there (a second try after a failed one), and only then is the
            // way back decided, from the names and not from what a removal
            // returned: the record comes back once `to` names the part no
            // more and `from` does, also when `to` went with its folder (a
            // stage removed before a removal, or during it). A new name
            // that stays after both tries keeps the record away: the part
            // would have a second name with no record of its own.
            NewName::Linked => {
                if names_the_claimed(&claim, &temp_to) {
                    #[cfg(test)]
                    hand_over_hook::before_the_new_name_removal();
                    #[cfg(test)]
                    let first = if hand_over_hook::new_name_removal_fails() {
                        Err(std::io::Error::other("the removal is refused by the test"))
                    } else {
                        std::fs::remove_file(&temp_to)
                    };
                    #[cfg(not(test))]
                    let first = std::fs::remove_file(&temp_to);
                    if first.is_err() && names_the_claimed(&claim, &temp_to) {
                        let _ = std::fs::remove_file(&temp_to);
                    }
                }
                !names_the_claimed(&claim, &temp_to) && names_the_claimed(&claim, &temp_from)
            }
            // `from` was vacated, and a download may have taken it since.
            NewName::Moved => crate::rename_no_replace(&temp_to, &temp_from).is_ok(),
        };
        if back {
            restore_record();
        } else if part == NewName::Moved && names_the_claimed(&claim, &temp_to) {
            // A part that cannot go back is dropped, rather than left at
            // `to` beside a record that is not its own.
            let _ = std::fs::remove_file(&temp_to);
        }
        return if e.kind() == std::io::ErrorKind::AlreadyExists {
            Ok(false)
        } else {
            Err(e)
        };
    }
    if part == NewName::Linked {
        // The part's last name at `from`, its record gone before it.
        let _ = std::fs::remove_file(&temp_from);
    }
    drop(claim);
    Ok(true)
}

/// The bytes of the record at `record`, a regular file of at most
/// [`PART_RECORD_MAX_BYTES`] (see [`read_part_record`]).
fn read_record_bytes(record: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(record)?
        .take(PART_RECORD_MAX_BYTES)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Creates the record `record` with `bytes`, refusing a name already there.
/// A record this call made whose bytes could not all be written is removed
/// (a short or empty one would refuse every later hand-over at its name, and
/// nothing reads it as the part's), only while the name still holds it, and
/// before the caller lets the claim on its pair go.
fn create_record(record: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = private_temp::create(record)?;
    #[cfg(test)]
    let written = if hand_over_hook::record_write_fails() {
        Err(std::io::Error::other(
            "the record write is refused by the test",
        ))
    } else {
        file.write_all(bytes)
    };
    #[cfg(not(test))]
    let written = file.write_all(bytes);
    if let Err(e) = written {
        if names_the_file(&file, record) {
            let _ = std::fs::remove_file(record);
        }
        return Err(e);
    }
    Ok(())
}

/// Whether `path` names the file `claim` holds. Only a claim that took a
/// lock gets this far, and those are on Linux.
#[cfg(unix)]
fn names_the_claimed(claim: &temp_claim::Claimed, path: &Path) -> bool {
    names_the_file(claim.file(), path)
}

#[cfg(not(unix))]
fn names_the_claimed(_claim: &temp_claim::Claimed, _path: &Path) -> bool {
    false
}

/// Whether `path` names the open file `file`.
#[cfg(unix)]
fn names_the_file(file: &std::fs::File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), std::fs::symlink_metadata(path)) {
        (Ok(held), Ok(named)) => held.dev() == named.dev() && held.ino() == named.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn names_the_file(_file: &std::fs::File, _path: &Path) -> bool {
    false
}

/// How [`take_new_name`] gave a file its new name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NewName {
    /// A hard link: the file has both names until the old one is removed.
    Linked,
    /// A rename that refuses an existing name, where there are no hard links.
    Moved,
}

/// Gives `from`'s file the new name `to`, never replacing a name already at
/// `to` (`Ok(None)` then): a hard link, or where the filesystem has none,
/// the native rename that refuses an existing name. `Err` where neither
/// exists.
fn take_new_name(from: &Path, to: &Path) -> std::io::Result<Option<NewName>> {
    #[cfg(test)]
    let linked = if hand_over_hook::hard_links_unsupported() {
        Err(hard_links_unsupported_error())
    } else {
        std::fs::hard_link(from, to)
    };
    #[cfg(not(test))]
    let linked = std::fs::hard_link(from, to);
    match linked {
        Ok(()) => Ok(Some(NewName::Linked)),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
        Err(e) if has_no_hard_links(&e) => match crate::rename_no_replace(from, to) {
            Ok(()) => Ok(Some(NewName::Moved)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    }
}

/// Whether a failed hard link says the filesystem has none: `EPERM` (FAT,
/// exFAT), `ENOTSUP` / `EOPNOTSUPP` / `ENOSYS` (macOS volumes, SMB, FUSE),
/// as `rename_no_replace` reads them; on Windows `ERROR_INVALID_FUNCTION`
/// and `ERROR_NOT_SUPPORTED` (FAT, exFAT, some network shares).
fn has_no_hard_links(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::Unsupported {
        return true;
    }
    #[cfg(unix)]
    let codes = [libc::EPERM, libc::ENOTSUP, libc::EOPNOTSUPP, libc::ENOSYS];
    #[cfg(windows)]
    let codes = [1, 50];
    #[cfg(not(any(unix, windows)))]
    let codes: [i32; 0] = [];
    error
        .raw_os_error()
        .is_some_and(|code| codes.contains(&code))
}

/// What a hard link answers on a filesystem without them, for the tests.
#[cfg(all(test, unix))]
fn hard_links_unsupported_error() -> std::io::Error {
    std::io::Error::from_raw_os_error(libc::EPERM)
}

#[cfg(all(test, not(unix)))]
fn hard_links_unsupported_error() -> std::io::Error {
    std::io::Error::from(std::io::ErrorKind::Unsupported)
}

/// Whether a claim takes a lock in `dir`, as a hand-over needs (see
/// [`hand_over_resumable_part`]): the tests of a hand-over that goes through
/// check the refusal instead where it does not (macOS, Windows, a share).
#[cfg(test)]
pub(crate) fn claims_lock_in(dir: &Path) -> bool {
    let probe = dir.join(".claims-lock-probe.aerotmp");
    let locked = temp_claim::create(&probe).is_ok_and(|claim| claim.locked());
    let _ = std::fs::remove_file(&probe);
    locked
}

/// The seams of a hand-back, where a test puts the competitor that comes in
/// a window: between the vacancy check and the claim, and between the part's
/// new name and its record's.
#[cfg(test)]
mod hand_over_hook {
    use std::cell::RefCell;

    thread_local! {
        static AFTER_THE_CHECK: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
        static AFTER_THE_PART: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
        static NO_HARD_LINKS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static LOCKS_UNUSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static RECORD_WRITE_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// The next record written on this thread fails after its creation, as
    /// on a full disk.
    pub(super) fn fail_the_next_record_write() {
        RECORD_WRITE_FAILS.with(|flag| flag.set(true));
    }

    pub(super) fn record_write_fails() -> bool {
        RECORD_WRITE_FAILS.with(|flag| flag.replace(false))
    }

    thread_local! {
        static NEW_NAME_REMOVAL_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// The next first removal of a hand-in's new name fails on this
    /// thread, as a transient error would, leaving the name.
    pub(super) fn fail_the_next_new_name_removal() {
        NEW_NAME_REMOVAL_FAILS.with(|flag| flag.set(true));
    }

    pub(super) fn new_name_removal_fails() -> bool {
        NEW_NAME_REMOVAL_FAILS.with(|flag| flag.replace(false))
    }

    /// The filesystem under the test has no hard links, on this thread,
    /// until set back.
    pub(super) fn set_no_hard_links(none: bool) {
        NO_HARD_LINKS.with(|flag| flag.set(none));
    }

    pub(super) fn hard_links_unsupported() -> bool {
        NO_HARD_LINKS.with(std::cell::Cell::get)
    }

    thread_local! {
        static BEFORE_THE_PART_REMOVAL: RefCell<Option<Box<dyn FnOnce()>>> =
            const { RefCell::new(None) };
    }

    /// Runs `hook` once, on this thread, after the next measurement found a
    /// part with no record and before it removes the part.
    pub(super) fn set_before_the_part_removal(hook: impl FnOnce() + 'static) {
        BEFORE_THE_PART_REMOVAL.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn before_the_part_removal() {
        if let Some(hook) = BEFORE_THE_PART_REMOVAL.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }

    /// Runs `hook` once, on this thread, after the next hand-back's check.
    pub(super) fn set(hook: impl FnOnce() + 'static) {
        AFTER_THE_CHECK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn after_the_check() {
        if let Some(hook) = AFTER_THE_CHECK.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }

    /// Runs `hook` once, on this thread, once the next hand-back has given
    /// the part its name at the destination, before its record.
    pub(super) fn set_after_the_part(hook: impl FnOnce() + 'static) {
        AFTER_THE_PART.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn after_the_part() {
        if let Some(hook) = AFTER_THE_PART.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }

    type WorkerHooks =
        std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, Box<dyn FnOnce() + Send>>>;

    /// Keyed by the handover's `to`: the worker runs on a blocking thread,
    /// where a thread-local hook set by the test is not seen.
    static AFTER_THE_WORKER: std::sync::LazyLock<WorkerHooks> =
        std::sync::LazyLock::new(Default::default);

    /// Runs `hook` once, on the worker of the next blocking handover into
    /// `to`, after its handover and before it gives its result back.
    pub(super) fn set_after_the_worker(to: &std::path::Path, hook: impl FnOnce() + Send + 'static) {
        AFTER_THE_WORKER
            .lock()
            .unwrap()
            .insert(to.to_path_buf(), Box::new(hook));
    }

    pub(super) fn after_the_worker(to: &std::path::Path) {
        let hook = AFTER_THE_WORKER.lock().unwrap().remove(to);
        if let Some(hook) = hook {
            hook();
        }
    }

    type SendHooks = std::sync::Mutex<
        std::collections::HashMap<std::path::PathBuf, Box<dyn FnOnce(bool) + Send>>,
    >;

    static AFTER_THE_SEND: std::sync::LazyLock<SendHooks> =
        std::sync::LazyLock::new(Default::default);

    /// Runs `hook` once, on the worker of the next blocking handover into
    /// `to`, once it gave its result to the channel: `true` when the caller
    /// was still there to receive it.
    pub(super) fn set_after_the_send(
        to: &std::path::Path,
        hook: impl FnOnce(bool) + Send + 'static,
    ) {
        AFTER_THE_SEND
            .lock()
            .unwrap()
            .insert(to.to_path_buf(), Box::new(hook));
    }

    pub(super) fn after_the_send(to: &std::path::Path, delivered: bool) {
        let hook = AFTER_THE_SEND.lock().unwrap().remove(to);
        if let Some(hook) = hook {
            hook(delivered);
        }
    }

    thread_local! {
        static BEFORE_THE_NEW_NAME_REMOVAL: RefCell<Option<Box<dyn FnOnce()>>> =
            const { RefCell::new(None) };
    }

    /// Runs `hook` once, on this thread, when the next hand-in whose record
    /// could not be written has found its part at the new name, before it
    /// removes that name.
    pub(super) fn set_before_the_new_name_removal(hook: impl FnOnce() + 'static) {
        BEFORE_THE_NEW_NAME_REMOVAL.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn before_the_new_name_removal() {
        if let Some(hook) = BEFORE_THE_NEW_NAME_REMOVAL.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }

    /// The claims under the test take no lock, on this thread, until set
    /// back: as on a platform or a share where they are not used.
    pub(super) fn set_locks_unused(unused: bool) {
        LOCKS_UNUSED.with(|flag| flag.set(unused));
    }

    pub(super) fn locks_unused() -> bool {
        LOCKS_UNUSED.with(std::cell::Cell::get)
    }
}

/// How a download claims its temporary.
///
/// `AtomicFile` and `ResumableFile` write `<final>.aerotmp`, and so does the
/// delta writer (`aerorsync`, which keeps its own copy of these rules because
/// it may not name app code). Each holds an exclusive lock on the temporary it
/// writes for as long as it writes; the lock goes with the writer, so it ends
/// with the writer however the writer ends (see [`Claimed`] and
/// [`ClaimedWriter`](super::ClaimedWriter)). A temporary found at the name is
/// then a live writer's while its lock is held, and stale otherwise (a
/// download killed, or dropped while its create was on its way): a live one is
/// left alone and the new download fails on it, a stale one is replaced.
///
/// Linux only, on a local filesystem. Windows locks are mandatory, and a second
/// handle of the same process could no longer write the file; Linux turns
/// flock on a CIFS/SMB mount into a whole-file SMB lock, mandatory the same
/// way on Windows servers and most NAS shares; on NFS `flock` can block even
/// when asked not to (which is why Cargo skips it there too); and on other
/// Unix systems a mount's kind is not read, so a share there could be either.
/// In all those places, and where the filesystem cannot lock at all (some
/// FUSE and VM shared folders), the temporary stays unlocked and its writer
/// reserves its name instead ([`super::temp_reservation`]): one found there is
/// live while its name is reserved, and stale otherwise. Both are per machine:
/// two machines writing one path on a shared mount (sshfs, NFS or SMB) do not
/// see each other's, so a writer looks at its temporary once more before it
/// publishes it ([`ClaimedWriter::may_publish`]).
pub(crate) mod temp_claim {
    use super::super::private_temp;
    use super::super::temp_reservation::{self, Reservation};
    use std::io::{Error, ErrorKind, Result};
    use std::path::Path;

    /// What was found at a temporary's name.
    #[derive(Debug, PartialEq, Eq)]
    enum Found {
        /// Nothing holds it: removed.
        Stale,
        /// A writer holds its lock: left alone.
        Live,
        /// This filesystem cannot say: left alone.
        Unknown,
        /// Stale, and kept: asked for while this call held it.
        Kept,
    }

    /// A temporary this process holds: its file, and the claim on it.
    ///
    /// The claim ends when this is dropped, unlocked, not when the last
    /// descriptor of the file closes: a child another thread spawns holds a
    /// copy of every descriptor of the process until it execs, and the lock
    /// belongs to the open file description that copy shares, so a claim
    /// ended by the close alone stayed held into the next download of the
    /// file. It is unlocked only where the claim took a lock: where none was
    /// taken there is nothing to release, and on a network mount the unlock
    /// would be a call to the server.
    #[derive(Debug)]
    pub(crate) struct Claimed {
        /// Always present: taken only by [`Self::into_parts`].
        file: Option<std::fs::File>,
        locked: bool,
        /// Where the file takes no lock.
        reserved: Option<Reservation>,
    }

    impl Claimed {
        fn new(file: std::fs::File, locked: bool, reserved: Option<Reservation>) -> Self {
            Self {
                file: Some(file),
                locked,
                reserved,
            }
        }

        /// The claimed file: where the claim took a lock, the one it holds;
        /// on every platform, the file a holder writes its content through
        /// (a set-aside record).
        pub(crate) fn file(&self) -> &std::fs::File {
            self.file.as_ref().expect("a claim keeps its file")
        }

        /// Whether the claim took a lock (see the module doc for where it
        /// does not).
        pub(crate) fn locked(&self) -> bool {
            self.locked
        }

        /// The file, whether its claim took a lock, and the reservation it has
        /// otherwise, for a holder that ends the claim itself.
        pub(crate) fn into_parts(mut self) -> (std::fs::File, bool, Option<Reservation>) {
            let file = self.file.take().expect("a claim keeps its file");
            (file, self.locked, self.reserved.take())
        }
    }

    impl Drop for Claimed {
        fn drop(&mut self) {
            if let Some(file) = self.file.as_ref().filter(|_| self.locked) {
                let _ = file.unlock();
            }
        }
    }

    /// Create the temporary at `temp` and claim it. One already there is
    /// replaced when stale, and refused otherwise.
    pub(crate) fn create(temp: &Path) -> Result<Claimed> {
        create_with(temp, try_lock)
    }

    /// Reserve the name `temp` for a writer that does not claim its file
    /// itself (the delta writer, a segmented run on Windows): refused while
    /// another writer has it.
    pub(crate) fn reserve(temp: &Path) -> Result<Reservation> {
        temp_reservation::reserve(temp)?.ok_or_else(|| in_use(temp))
    }

    /// Open the temporary at `temp` to go on writing it (a resume), and claim
    /// it: refused while another writer holds it.
    pub(crate) fn open_to_append(temp: &Path) -> Result<Claimed> {
        let uses_locks = locks_usable(temp);
        let mut reserved = if uses_locks {
            None
        } else {
            Some(reserve(temp)?)
        };
        let file = std::fs::OpenOptions::new()
            .append(true)
            .open(temp)
            .map_err(|e| name_too_long(e, temp))?;
        let locked = uses_locks && claim(&file, temp, try_lock)?;
        if !locked && reserved.is_none() {
            reserved = Some(reserve(temp)?);
        }
        // Claimed first: only this download's own part is changed.
        private_temp::restrict(&file);
        Ok(Claimed::new(file, locked, reserved))
    }

    /// Create the temporary of a download that starts over (a fresh resumable
    /// part, a segmented run): as [`create`], and one nobody is known to write
    /// is discarded also where other processes cannot be asked.
    pub(crate) fn create_fresh(temp: &Path) -> Result<Claimed> {
        create_fresh_with(temp, try_lock, locks_usable)
    }

    fn create_fresh_with(
        temp: &Path,
        lock: impl Fn(&std::fs::File) -> std::result::Result<(), std::fs::TryLockError>,
        usable: impl Fn(&Path) -> bool,
    ) -> Result<Claimed> {
        create_claimed(temp, lock, usable(temp), true)
    }

    /// Remove the temporary at `temp` unless a live writer holds it: a stale
    /// one is removed while this call holds its lock, a live one is refused.
    /// Where locks are not used it is removed by name, while this call has that
    /// name reserved.
    pub(crate) fn remove_unless_live(temp: &Path) -> Result<()> {
        remove_unless_live_then(temp, || {})
    }

    /// [`remove_unless_live`] that runs `before_removal` while the stale
    /// temporary is still at its name and held by this call, just before it
    /// goes (where locks are not used, just before the removal by name). A
    /// part's record goes there: once the part's name is free, a hand-back
    /// can put another part and its record at it.
    pub(crate) fn remove_unless_live_then(
        temp: &Path,
        before_removal: impl FnOnce(),
    ) -> Result<()> {
        remove_unless_live_or_keep(temp, || {
            before_removal();
            true
        })
        .map(|_| ())
    }

    /// [`remove_unless_live_then`] whose `before_removal` decides, while it
    /// runs where that one does, whether the temporary goes: `false` keeps
    /// it, and this returns `Ok(false)`. `Ok(true)` when it went or was
    /// already gone.
    pub(crate) fn remove_unless_live_or_keep(
        temp: &Path,
        before_removal: impl FnOnce() -> bool,
    ) -> Result<bool> {
        let mut before_removal = Some(before_removal);
        let mut before = || {
            before_removal
                .take()
                .is_none_or(|before_removal| before_removal())
        };
        match take_if_stale(temp, try_lock, &mut before) {
            Ok(Found::Stale) => Ok(true),
            Ok(Found::Kept) => Ok(false),
            Ok(Found::Live) => Err(in_use(temp)),
            Ok(Found::Unknown) => {
                let _reserved = match reserve(temp) {
                    Err(gone) if gone.kind() == ErrorKind::NotFound => return Ok(true),
                    reserved => reserved?,
                };
                if !before() {
                    return Ok(false);
                }
                match std::fs::remove_file(temp) {
                    Err(gone) if gone.kind() == ErrorKind::NotFound => Ok(true),
                    removed => removed.map(|()| true),
                }
            }
            Err(gone) if gone.kind() == ErrorKind::NotFound => Ok(true),
            Err(e) => Err(e),
        }
    }

    /// What [`remove_if_abandoned_or_keep`] found at its name.
    #[cfg(unix)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Abandoned {
        /// Nothing held it, and `before_removal` let it go: removed.
        Removed,
        /// Nothing held it, and `before_removal` kept it.
        Kept,
        /// A holder has it: nothing was run.
        Held,
        /// This filesystem cannot say whether a holder has it (its locks
        /// are not used there): nothing was run.
        CannotTell,
        /// Not a regular file, or gone: nothing was run.
        NotAFile,
    }

    /// [`remove_unless_live_or_keep`] for a file whose holder may still be
    /// working on what it names, so that nothing is done on a guess:
    /// `before_removal` runs only while this call holds the lock of a file
    /// nothing else holds (its holder is gone), and decides whether it goes
    /// ([`Abandoned::Removed`] or [`Abandoned::Kept`]). Otherwise nothing
    /// is run, and the answer says why.
    #[cfg(unix)]
    pub(crate) fn remove_if_abandoned_or_keep(
        path: &Path,
        before_removal: impl FnOnce() -> bool,
    ) -> Result<Abandoned> {
        if !std::fs::symlink_metadata(path)?.file_type().is_file() {
            return Ok(Abandoned::NotAFile);
        }
        let mut before_removal = Some(before_removal);
        let mut before = || {
            before_removal
                .take()
                .is_none_or(|before_removal| before_removal())
        };
        match take_if_stale(path, try_lock, &mut before) {
            Ok(Found::Stale) => Ok(Abandoned::Removed),
            Ok(Found::Kept) => Ok(Abandoned::Kept),
            Ok(Found::Live) => Ok(Abandoned::Held),
            Ok(Found::Unknown) => Ok(Abandoned::CannotTell),
            Err(gone) if gone.kind() == ErrorKind::NotFound => Ok(Abandoned::NotAFile),
            Err(e) => Err(e),
        }
    }

    fn create_with(
        temp: &Path,
        lock: impl Fn(&std::fs::File) -> std::result::Result<(), std::fs::TryLockError>,
    ) -> Result<Claimed> {
        create_claimed(temp, lock, locks_usable(temp), false)
    }

    /// Create the temporary at `temp`, locked where that works (`uses_locks`
    /// says whether to try) and its name reserved otherwise. `starts_over`
    /// discards one found there that this process does not write, also where
    /// nothing says whether another process does.
    fn create_claimed(
        temp: &Path,
        lock: impl Fn(&std::fs::File) -> std::result::Result<(), std::fs::TryLockError>,
        uses_locks: bool,
        starts_over: bool,
    ) -> Result<Claimed> {
        let mut reserved = if uses_locks {
            None
        } else {
            Some(reserve(temp)?)
        };
        let mut probed = false;
        loop {
            match private_temp::create(temp) {
                Ok(file) => {
                    // A lock this filesystem cannot take keeps the file: the
                    // file this call made is never left behind by a failed
                    // lock.
                    let locked = uses_locks && claim(&file, temp, &lock)?;
                    if !locked && reserved.is_none() {
                        reserved = Some(reserve(temp)?);
                    }
                    return Ok(Claimed::new(file, locked, reserved));
                }
                Err(taken) if taken.kind() == ErrorKind::AlreadyExists && !probed => {
                    probed = true;
                    let found = if uses_locks {
                        take_if_stale(temp, &lock, &mut || true)
                    } else {
                        Ok(Found::Unknown)
                    };
                    match found {
                        Ok(Found::Stale) => continue,
                        // Not asked for here.
                        Ok(Found::Kept) => return Err(in_use(temp)),
                        Ok(Found::Live) => return Err(in_use(temp)),
                        Ok(Found::Unknown) => {
                            let ours = match reserved.take() {
                                Some(ours) => ours,
                                None => reserve(temp)?,
                            };
                            discard_leftover(temp, starts_over || ours.excludes_other_processes())?;
                            reserved = Some(ours);
                        }
                        // The other writer committed or removed it meanwhile.
                        Err(gone) if gone.kind() == ErrorKind::NotFound => continue,
                        Err(e) => return Err(e),
                    }
                }
                Err(taken) if taken.kind() == ErrorKind::AlreadyExists => return Err(in_use(temp)),
                Err(e) => return Err(name_too_long(e, temp)),
            }
        }
    }

    /// Remove what is at `temp`, whose name this call has reserved: a link, as
    /// a link, and a file if `nobody_writes_it`. Anything else is refused.
    fn discard_leftover(temp: &Path, nobody_writes_it: bool) -> Result<()> {
        let kind = match std::fs::symlink_metadata(temp) {
            Err(gone) if gone.kind() == ErrorKind::NotFound => return Ok(()),
            found => found?.file_type(),
        };
        if kind.is_symlink() {
            return remove_leftover_link(temp);
        }
        if !kind.is_file() || !nobody_writes_it {
            return Err(cannot_tell(temp));
        }
        match std::fs::remove_file(temp) {
            Err(gone) if gone.kind() == ErrorKind::NotFound => Ok(()),
            removed => removed,
        }
    }

    /// `e`, from creating or opening the temporary at `temp`, told plainly
    /// when the file system refused the name as too long. The temporary is
    /// the local name plus a suffix of up to 11 bytes (`.aerosegtmp`), cut to
    /// the 255 bytes most file systems take (`util::temp_name`); one with a
    /// lower limit (eCryptfs takes 143) can still refuse it, and the bare
    /// "File name too long" reads as if the name were refused. The name is
    /// not cut further here: a resumed download finds its part again by the
    /// name `util::temp_name` gives, on every file system alike.
    pub(crate) fn name_too_long(e: Error, temp: &Path) -> Error {
        #[cfg(unix)]
        let too_long = e.raw_os_error() == Some(libc::ENAMETOOLONG);
        // ERROR_FILENAME_EXCED_RANGE (206) is only a length error.
        // ERROR_INVALID_NAME (123) is a syntax error too: a short name with a
        // character Windows forbids (`?`, `*`, `:`) fails with it, and
        // "shorten the name" is wrong there, so 123 is a length error only
        // for a name past the 255 UTF-16 unit component limit (#987: the bare
        // 123 reads "The filename, directory name, or volume label syntax is
        // incorrect", which says nothing about the name).
        #[cfg(windows)]
        let too_long = match e.raw_os_error() {
            Some(206) => true,
            Some(123) => {
                use std::os::windows::ffi::OsStrExt;
                temp.file_name()
                    .is_some_and(|name| name.encode_wide().count() > 255)
            }
            _ => false,
        };
        #[cfg(not(any(unix, windows)))]
        let too_long = false;
        if !too_long {
            return e;
        }
        let bytes = temp.file_name().map_or(0, |name| name.len());
        // A name within the folder's own name limit was not refused for its
        // length: the whole path was (a fixed-length temporary in a deep
        // folder), and "shorten the file name" would not help.
        #[cfg(unix)]
        if name_fits_its_folder(temp, bytes) {
            return Error::new(
                ErrorKind::InvalidFilename,
                format!(
                    "Cannot create the download temporary {}: the path is {} bytes, \
                     too long for this file system; download into a shorter folder ({e})",
                    temp.display(),
                    temp.as_os_str().len()
                ),
            );
        }
        Error::new(
            ErrorKind::InvalidFilename,
            format!(
                "Cannot create the download temporary {}: its name is {bytes} bytes, \
                 too long for this file system once the suffix is added to the file \
                 name; shorten the local file name ({e})",
                temp.display()
            ),
        )
    }

    /// Whether a name of `bytes` bytes fits the name limit of the folder that
    /// holds `temp` (`pathconf(_PC_NAME_MAX)`). False when the limit cannot be
    /// read, so the name is then assumed to be what was too long.
    #[cfg(unix)]
    fn name_fits_its_folder(temp: &Path, bytes: usize) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let Some(parent) = temp.parent().filter(|p| !p.as_os_str().is_empty()) else {
            return false;
        };
        let Ok(parent) = std::ffi::CString::new(parent.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: `parent` is a valid NUL-terminated C string that outlives
        // the call; pathconf only reads it.
        let limit = unsafe { libc::pathconf(parent.as_ptr(), libc::_PC_NAME_MAX) };
        limit > 0 && bytes <= limit as usize
    }

    /// `name_too_long` on the raw codes of each platform: only the codes that
    /// mean a name too long are rewritten, everything else passes through.
    #[cfg(all(test, any(unix, windows)))]
    mod name_too_long_tests {
        use super::*;

        /// The temporary of a 250-character name: with ".aerotmp" it is 258
        /// UTF-16 units, past the 255-unit component limit.
        fn over_long_temp() -> std::path::PathBuf {
            Path::new("dir").join(format!("{}.aerotmp", "n".repeat(250)))
        }

        /// Windows CI of #987: a name with no room for the temporary's suffix
        /// fails there with ERROR_INVALID_NAME (123) or
        /// ERROR_FILENAME_EXCED_RANGE (206), never ENAMETOOLONG, and only 206
        /// was read: the download failed with the bare "The filename,
        /// directory name, or volume label syntax is incorrect". 123 is a
        /// syntax error too, so a short name keeps it: a `?` in the file name
        /// is what is wrong there, not the length.
        #[cfg(windows)]
        #[test]
        fn on_windows_a_too_long_name_is_read_from_either_code() {
            for code in [123, 206] {
                let told = name_too_long(Error::from_raw_os_error(code), &over_long_temp());
                assert!(
                    told.to_string().contains("shorten"),
                    "os error {code} was not read as a name too long"
                );
            }
            let short = Path::new("dir").join("report?.txt.aerotmp");
            // 206 is only a length error: a long path under a short name is
            // still told as too long.
            let told = name_too_long(Error::from_raw_os_error(206), &short);
            assert!(told.to_string().contains("shorten"));
            for code in [5, 123] {
                let other = name_too_long(Error::from_raw_os_error(code), &short);
                assert_eq!(
                    other.raw_os_error(),
                    Some(code),
                    "os error {code} on a short name was rewritten"
                );
            }
        }

        /// Only ENAMETOOLONG is rewritten: another error passes through as is.
        #[cfg(unix)]
        #[test]
        fn on_unix_only_a_name_too_long_is_rewritten() {
            let told = name_too_long(
                Error::from_raw_os_error(libc::ENAMETOOLONG),
                &over_long_temp(),
            );
            assert!(told.to_string().contains("shorten"));
            let other = name_too_long(Error::from_raw_os_error(libc::EACCES), &over_long_temp());
            assert_eq!(other.raw_os_error(), Some(libc::EACCES));
        }

        /// CodeRabbit on #987: a short temporary name in a real folder was
        /// told to shorten its file name when ENAMETOOLONG came from the
        /// whole path. It says the path is too long.
        #[cfg(unix)]
        #[test]
        fn on_unix_a_short_name_in_a_long_path_blames_the_path() {
            let dir = tempfile::tempdir().unwrap();
            let temp = dir.path().join(".aeroftp-readahead-0123456789");
            let told =
                name_too_long(Error::from_raw_os_error(libc::ENAMETOOLONG), &temp).to_string();
            assert!(told.contains("the path is"), "{told}");
            assert!(!told.contains("shorten the local file name"), "{told}");
        }
    }

    /// Lock `file`, opened at `path`, for this writer, and say whether a lock
    /// was taken. Refused when another writer holds it, or when the name no
    /// longer points at this file (it was replaced between the open and the
    /// lock); a lock this filesystem cannot take is not an error, and no lock.
    fn claim(
        file: &std::fs::File,
        path: &Path,
        lock: impl Fn(&std::fs::File) -> std::result::Result<(), std::fs::TryLockError>,
    ) -> Result<bool> {
        if !locks_usable(path) {
            return Ok(false);
        }
        match lock(file) {
            Ok(()) if same_file(file, path) => Ok(true),
            Ok(()) => Err(Error::new(
                ErrorKind::AlreadyExists,
                format!(
                    "{} was replaced by another download while it was opened",
                    path.display()
                ),
            )),
            Err(std::fs::TryLockError::WouldBlock) => Err(in_use(path)),
            Err(std::fs::TryLockError::Error(_)) => Ok(false),
        }
    }

    /// Remove the temporary at `temp` if nothing holds it. It is removed
    /// while this call holds its lock, and only if the name still points at
    /// the file that was locked: two calls that find the same stale file
    /// cannot remove the one the first of them then created.
    fn take_if_stale(
        temp: &Path,
        lock: impl Fn(&std::fs::File) -> std::result::Result<(), std::fs::TryLockError>,
        before_removal: &mut dyn FnMut() -> bool,
    ) -> Result<Found> {
        if !locks_usable(temp) || cannot_tell_for_a_test() {
            return Ok(Found::Unknown);
        }
        let meta = std::fs::symlink_metadata(temp)?;
        if meta.file_type().is_symlink() {
            // Removed as a link, never followed.
            if !before_removal() {
                return Ok(Found::Kept);
            }
            remove_leftover_link(temp)?;
            return Ok(Found::Stale);
        }
        if !meta.file_type().is_file() {
            return Ok(Found::Unknown);
        }
        let existing = open_to_probe(temp)?;
        match lock(&existing) {
            Ok(()) => {
                let found = if !same_file(&existing, temp) {
                    Ok(Found::Live)
                } else if before_removal() {
                    let removed = std::fs::remove_file(temp).map(|()| Found::Stale);
                    #[cfg(test)]
                    after_a_stale_removal();
                    removed
                } else {
                    Ok(Found::Kept)
                };
                // Ended by an unlock, not by the close, as a claim is (see
                // `Claimed`): a temporary whose removal failed stays at the
                // name, and a child spawned meanwhile, which holds a copy of
                // the descriptor until it execs, would keep it locked against
                // the next writer.
                let _ = existing.unlock();
                found
            }
            Err(std::fs::TryLockError::WouldBlock) => Ok(Found::Live),
            Err(std::fs::TryLockError::Error(_)) => Ok(Found::Unknown),
        }
    }

    #[cfg(test)]
    thread_local! {
        static CANNOT_TELL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Makes this thread's claims answer as on a filesystem whose locks are
    /// not used, until set back. Only the Linux tests can tell the two apart.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn set_cannot_tell(cannot: bool) {
        CANNOT_TELL.with(|cell| cell.set(cannot));
    }

    fn cannot_tell_for_a_test() -> bool {
        #[cfg(test)]
        return CANNOT_TELL.with(std::cell::Cell::get);
        #[cfg(not(test))]
        false
    }

    #[cfg(test)]
    thread_local! {
        static AFTER_A_STALE_REMOVAL: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Runs `hook` once, on this thread, right after the next stale
    /// temporary is removed, while its lock is still held: where another
    /// writer can first reach the name.
    #[cfg(test)]
    pub(crate) fn set_after_a_stale_removal(hook: impl FnOnce() + 'static) {
        AFTER_A_STALE_REMOVAL.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    #[cfg(test)]
    fn after_a_stale_removal() {
        if let Some(hook) = AFTER_A_STALE_REMOVAL.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }

    /// Open the temporary at `temp` to take its lock. Read only: the lock
    /// needs no more, and a temporary can be read-only (a download killed
    /// after giving it the source's mode and before its rename). Never
    /// through a link, and without waiting on a FIFO put at the name since it
    /// was looked at.
    fn open_to_probe(temp: &Path) -> Result<std::fs::File> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(
            &mut options,
            libc::O_NOFOLLOW | libc::O_NONBLOCK,
        );
        options.open(temp)
    }

    /// Remove the leftover link at `temp`, if the name still holds one. Two
    /// writers that find the same leftover both go to remove it, and the one
    /// that looked first would remove by its name the temporary the other
    /// made there in between. A link takes no lock, so the look and the
    /// removal are made together under a lock on the folder, held for those
    /// two steps only, which every remover of such a link takes (the delta
    /// writer too, in its copy of these rules). Where the locks are not used
    /// no folder is opened (Windows cannot open one) or locked (a network
    /// mount would lock it on its server): the link is removed if the name
    /// still holds one, as the delta writer does there. So it is where the
    /// folder's lock cannot be taken (see `lock_folder`).
    fn remove_leftover_link(temp: &Path) -> Result<()> {
        remove_leftover_link_with(temp, locks_usable, || {})
    }

    /// [`remove_leftover_link`] with the check of whether the locks are
    /// used, and a step run between the look and the removal, so a test can
    /// set the one and act in the other.
    fn remove_leftover_link_with(
        temp: &Path,
        usable: impl FnOnce(&Path) -> bool,
        between: impl FnOnce(),
    ) -> Result<()> {
        let folder = if usable(temp) {
            lock_folder(temp)
        } else {
            None
        };
        let removed = remove_if_link(temp, between);
        if let Some(folder) = folder {
            // Ended by an unlock, not by the close (see `Claimed`).
            let _ = folder.unlock();
        }
        removed
    }

    /// The folder `temp` is in, opened and locked, or `None` where it cannot
    /// be: a folder this process may write but not read cannot be opened,
    /// and a filesystem can refuse the lock. The removal then goes on
    /// without it, as a claim goes on without a lock it cannot take, rather
    /// than leaving the link to fail every later download of the file.
    fn lock_folder(temp: &Path) -> Option<std::fs::File> {
        let folder = std::fs::File::open(folder_of(temp)).ok()?;
        folder.lock().ok()?;
        Some(folder)
    }

    /// Remove `temp` if the name holds a link, after `between`.
    fn remove_if_link(temp: &Path, between: impl FnOnce()) -> Result<()> {
        if !std::fs::symlink_metadata(temp).is_ok_and(|found| found.is_symlink()) {
            return Ok(());
        }
        between();
        match std::fs::remove_file(temp) {
            Err(gone) if gone.kind() == ErrorKind::NotFound => Ok(()),
            removed => removed,
        }
    }

    /// The folder `path` is in.
    fn folder_of(path: &Path) -> &Path {
        match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        }
    }

    fn try_lock(file: &std::fs::File) -> std::result::Result<(), std::fs::TryLockError> {
        file.try_lock()
    }

    fn in_use(temp: &Path) -> Error {
        Error::new(
            ErrorKind::AlreadyExists,
            format!(
                "another download of this file is writing {}",
                temp.display()
            ),
        )
    }

    fn cannot_tell(temp: &Path) -> Error {
        Error::new(
            ErrorKind::AlreadyExists,
            format!(
                "{} already exists: another download may be writing it, and this filesystem cannot say; remove it if none is running",
                temp.display()
            ),
        )
    }

    /// Whether the name still points at the file this handle has open.
    #[cfg(unix)]
    fn same_file(file: &std::fs::File, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        match (file.metadata(), std::fs::symlink_metadata(path)) {
            (Ok(open), Ok(named)) => open.dev() == named.dev() && open.ino() == named.ino(),
            _ => false,
        }
    }

    #[cfg(not(unix))]
    fn same_file(_file: &std::fs::File, _path: &Path) -> bool {
        true
    }

    /// Whether locks are used at all where `path` lives (see the module doc).
    pub(crate) fn locks_usable(path: &Path) -> bool {
        #[cfg(test)]
        if NoLocksUnder::covers(path) {
            return false;
        }
        locks_usable_there(path)
    }

    /// A folder of a test that plays a disk where the locks are not used,
    /// until this is dropped. By folder and not by thread: the writers claim
    /// their temporary on a thread of the pool.
    #[cfg(test)]
    pub(crate) struct NoLocksUnder(std::path::PathBuf);

    #[cfg(test)]
    static NO_LOCKS_UNDER: std::sync::Mutex<Vec<std::path::PathBuf>> =
        std::sync::Mutex::new(Vec::new());

    #[cfg(test)]
    impl NoLocksUnder {
        pub(crate) fn new(folder: &Path) -> Self {
            NO_LOCKS_UNDER.lock().unwrap().push(folder.to_path_buf());
            Self(folder.to_path_buf())
        }

        fn covers(path: &Path) -> bool {
            let folders = NO_LOCKS_UNDER.lock().unwrap();
            folders.iter().any(|folder| path.starts_with(folder))
        }
    }

    #[cfg(test)]
    impl Drop for NoLocksUnder {
        fn drop(&mut self) {
            let mut folders = NO_LOCKS_UNDER.lock().unwrap();
            if let Some(at) = folders.iter().position(|folder| *folder == self.0) {
                folders.remove(at);
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn locks_usable_there(path: &Path) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let Ok(dir) = std::ffi::CString::new(folder_of(path).as_os_str().as_bytes()) else {
            return false;
        };
        let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: `dir` is a NUL-terminated path, and `stat` is a writable
        // buffer of the size `statfs` fills.
        if unsafe { libc::statfs(dir.as_ptr(), stat.as_mut_ptr()) } != 0 {
            // The lock itself will say what it can do.
            return true;
        }
        // SAFETY: `statfs` returned 0, so it filled the buffer.
        let kind = unsafe { stat.assume_init() }.f_type;
        // A filesystem magic is 32 bits, whatever the width of `f_type`.
        locks_usable_on(kind as u32)
    }

    /// Whether a filesystem of this `statfs` type takes the locks: not
    // NFS, where `flock` can block even when asked not to (Cargo skips it
    // there too), and CIFS/SMB, where Linux 5.5 and later turn it into a
    // whole-file SMB lock that is mandatory on Windows servers and most NAS
    // shares: a second handle of the same process could no longer write, and
    // the segmented engine writes its windows through handles of their own.
    #[cfg(target_os = "linux")]
    fn locks_usable_on(kind: u32) -> bool {
        const CIFS_MAGIC_NUMBER: u32 = 0xFF53_4D42;
        const SMB2_MAGIC_NUMBER: u32 = 0xFE53_4D42;
        const SMB_SUPER_MAGIC: u32 = 0x517B;
        ![
            libc::NFS_SUPER_MAGIC as u32,
            CIFS_MAGIC_NUMBER,
            SMB2_MAGIC_NUMBER,
            SMB_SUPER_MAGIC,
        ]
        .contains(&kind)
    }

    /// Only Linux says what a mount is here: elsewhere a network share could
    /// turn the lock into a mandatory one (macOS smbfs maps flock onto SMB
    /// locks), so the temporaries go unlocked, as before these locks.
    #[cfg(all(unix, not(target_os = "linux")))]
    fn locks_usable_there(_path: &Path) -> bool {
        false
    }

    #[cfg(not(unix))]
    fn locks_usable_there(_path: &Path) -> bool {
        false
    }

    /// Where the locks are not used, on every platform.
    #[cfg(test)]
    mod fresh_tests {
        use super::*;

        /// CodeRabbit on 15a1e76d (#951): a download that starts over (open_fresh,
        /// RESUME-01, and a segmented run) discards the part an interrupted one
        /// left, which a resumable download keeps on purpose. Where the locks
        /// are not used (Windows, NFS, SMB) the claim could not tell that part
        /// from a live writer's and refused it, so every later fresh download of
        /// the file failed until the part was removed by hand. There it is
        /// discarded, as before the locks.
        #[test]
        fn a_fresh_download_where_locks_are_not_used_discards_an_interrupted_part() {
            let dir = tempfile::tempdir().unwrap();
            let temp = dir.path().join("f.bin.aerotmp");
            std::fs::write(&temp, b"an interrupted part").unwrap();
            let fresh = create_fresh_with(&temp, try_lock, |_| false);
            assert!(
                fresh.is_ok(),
                "a fresh download was refused over an interrupted part: {:?}",
                fresh.err()
            );
            drop(fresh);
            assert_eq!(
                std::fs::read(&temp).unwrap(),
                b"",
                "the interrupted part was kept under the fresh download"
            );
        }
    }

    #[cfg(all(test, target_os = "linux"))]
    mod tests {
        /// Deep-scan 37: a link standing at the final name is replaced by the
        /// commit, and its target keeps its content.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_commit_replaces_a_link_at_the_name_and_leaves_its_target() {
            let dir = tempfile::tempdir().unwrap();
            let victim = dir.path().join("victim.txt");
            std::fs::write(&victim, b"precious").unwrap();
            let name = dir.path().join("download.bin");
            std::os::unix::fs::symlink(&victim, &name).unwrap();
            let mut file = crate::providers::atomic_write::AtomicFile::new(name.to_str().unwrap())
                .await
                .unwrap();
            file.write_all(b"downloaded").await.unwrap();
            file.commit().await.unwrap();
            assert_eq!(std::fs::read(&victim).unwrap(), b"precious");
            assert!(!std::fs::symlink_metadata(&name)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(std::fs::read(&name).unwrap(), b"downloaded");
        }

        use super::*;

        /// What the name holds when a leftover link is removed is looked at
        /// again: a regular file there now is the temporary another writer
        /// made after removing the same leftover, and is kept.
        #[test]
        fn a_leftover_link_replaced_before_its_removal_is_kept() {
            let dir = tempfile::tempdir().unwrap();
            let temp = dir.path().join("f.bin.aerotmp");
            std::fs::write(&temp, b"the other writer").unwrap();
            remove_leftover_link(&temp).unwrap();
            assert_eq!(std::fs::read(&temp).unwrap(), b"the other writer");
        }

        /// CodeRabbit on #1290: two writers that found the same leftover link
        /// both removed it by name, and the one that looked first could remove
        /// the live temporary the other had made there meanwhile. The other
        /// writer here starts between the first one's look and its removal,
        /// and is given the time to remove the link and make its temporary:
        /// it waits for the folder lock instead.
        #[test]
        fn a_leftover_link_is_removed_while_no_other_writer_can_replace_it() {
            let dir = tempfile::tempdir().unwrap();
            let temp = dir.path().join("f.bin.aerotmp");
            std::os::unix::fs::symlink("sibling.bin", &temp).unwrap();
            let mut other = None;
            remove_leftover_link_with(&temp, locks_usable, || {
                let temp = temp.clone();
                other = Some(std::thread::spawn(move || {
                    remove_leftover_link(&temp).unwrap();
                    std::fs::write(&temp, b"the other writer").unwrap();
                }));
                std::thread::sleep(std::time::Duration::from_millis(200));
            })
            .unwrap();
            other.unwrap().join().unwrap();
            assert_eq!(
                std::fs::read(&temp).map_err(|e| e.kind()),
                Ok(b"the other writer".to_vec()),
                "the other writer's temporary was removed"
            );
        }

        /// Orca on #1290: the folder was opened and locked for a leftover link
        /// wherever the link was found, and Windows cannot open a folder: the
        /// link, which was removed by its name before, would have failed the
        /// download (out of reach while every caller asks first whether the
        /// locks are used). Where they are not, the link is removed while the
        /// folder's lock stays free, and a regular file at the name is still
        /// kept.
        #[test]
        fn a_leftover_link_where_the_locks_are_not_used_is_removed_without_the_folder_lock() {
            let dir = tempfile::tempdir().unwrap();
            let temp = dir.path().join("f.bin.aerotmp");
            std::os::unix::fs::symlink("sibling.bin", &temp).unwrap();
            let other = dir.path().join("g.bin.aerotmp");
            std::fs::write(&other, b"the other writer").unwrap();
            let mut folder_free = None;
            let removed = remove_leftover_link_with(
                &temp,
                |_| false,
                || {
                    let folder = std::fs::File::open(dir.path()).unwrap();
                    let free = folder.try_lock().is_ok();
                    if free {
                        let _ = folder.unlock();
                    }
                    folder_free = Some(free);
                },
            );
            let kept = remove_leftover_link_with(&other, |_| false, || {});
            assert_eq!(removed.map_err(|e| e.kind()), Ok(()));
            assert_eq!(
                folder_free,
                Some(true),
                "the folder was locked where the locks are not used"
            );
            assert_eq!(
                std::fs::symlink_metadata(&temp)
                    .map(|_| ())
                    .map_err(|e| e.kind()),
                Err(ErrorKind::NotFound),
                "the leftover link was kept"
            );
            assert_eq!(kept.map_err(|e| e.kind()), Ok(()));
            assert_eq!(std::fs::read(&other).unwrap(), b"the other writer");
        }

        /// CodeRabbit on #1290: a folder this process may write but not read
        /// cannot be opened, and that made the folder lock an error: a
        /// leftover link there failed every download of the file for as long
        /// as it stayed, where the link was removed by its name before. Such
        /// a folder is one whose lock cannot be taken, and the link is
        /// removed without it, as a claim goes on without a lock it cannot
        /// take.
        #[test]
        fn a_leftover_link_in_a_folder_that_cannot_be_opened_is_replaced() {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let folder = dir.path().join("write-only");
            std::fs::create_dir(&folder).unwrap();
            let sibling = folder.join("sibling.bin");
            std::fs::write(&sibling, b"the sibling").unwrap();
            let temp = folder.join("f.bin.aerotmp");
            std::os::unix::fs::symlink("sibling.bin", &temp).unwrap();
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o300)).unwrap();
            let readable = |folder: &Path| {
                std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o755)).unwrap()
            };
            // Root opens a folder it cannot read: nothing to check there.
            if std::fs::File::open(&folder).is_ok() {
                eprintln!("skipping: this user opens a folder it cannot read");
                readable(&folder);
                return;
            }

            let claim = create(&temp).map(drop);
            readable(&folder);
            assert_eq!(claim.map_err(|e| e.kind()), Ok(()));
            assert!(
                std::fs::symlink_metadata(&temp).is_ok_and(|found| found.is_file()),
                "the claim did not make its temporary in place of the link"
            );
            assert_eq!(std::fs::read(&sibling).unwrap(), b"the sibling");
        }

        /// CodeRabbit on #1290 (the delta writer's copy of these rules): a
        /// stale temporary can be read-only, and its lock was taken through a
        /// writable open, refused: every later download of the file failed on
        /// it until it was removed by hand.
        #[test]
        fn a_read_only_stale_temporary_is_replaced() {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let temp = dir.path().join("f.bin.aerotmp");
            std::fs::write(&temp, b"left by a killed download").unwrap();
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o444)).unwrap();
            let claim = create(&temp).expect("a read-only stale temporary was refused");
            assert_eq!(std::fs::read(&temp).unwrap(), b"");
            drop(claim);
        }

        /// A stale temporary whose removal fails stays at the name. Its lock
        /// ended with the close alone, and a copy of the descriptor (a child
        /// another thread spawned, until it execs; the duplicate kept here)
        /// kept it locked against the next writer of the file.
        #[test]
        fn a_stale_temporary_that_cannot_be_removed_is_left_unlocked() {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let folder = dir.path().join("read-only");
            std::fs::create_dir(&folder).unwrap();
            let temp = folder.join("f.bin.aerotmp");
            std::fs::write(&temp, b"left by a killed download").unwrap();
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).unwrap();
            let writable = |folder: &Path| {
                std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o755)).unwrap()
            };
            // A folder without write permission still takes a removal from
            // root: nothing to check there.
            if std::fs::write(folder.join("probe"), b"").is_ok() {
                eprintln!("skipping: this user removes files from a read-only folder");
                writable(&folder);
                return;
            }
            let inherited = std::cell::RefCell::new(None);
            let lock_and_copy = |file: &std::fs::File| {
                *inherited.borrow_mut() = Some(file.try_clone().unwrap());
                file.try_lock()
            };

            let kept = take_if_stale(&temp, lock_and_copy, &mut || true);
            let probe = std::fs::File::open(&temp).unwrap();
            let free = probe.try_lock().is_ok();
            drop(inherited);
            writable(&folder);
            assert_eq!(
                kept.err().map(|e| e.kind()),
                Some(ErrorKind::PermissionDenied)
            );
            assert!(
                free,
                "the kept temporary stayed locked while a copy of its descriptor was open"
            );
        }

        /// The full `aeroftp-cli` suite of #1279: a claim ended by the close
        /// alone stayed held by a child another test thread spawned, until
        /// that child exec'd, and the next claim of the part was refused. The
        /// copy of the descriptor kept open here is that child's: the claim
        /// still ends when it is dropped.
        #[test]
        fn a_dropped_claim_ends_while_a_copy_of_its_descriptor_is_open() {
            let dir = tempfile::tempdir().unwrap();
            let temp = dir.path().join("f.bin.aerotmp");
            let claim = create(&temp).unwrap();
            assert!(claim.locked(), "a local temporary is locked");
            let inherited = claim.file().try_clone().unwrap();
            drop(claim);
            let again = open_to_append(&temp);
            assert!(
                again.is_ok(),
                "a dropped claim was still held: {:?}",
                again.err()
            );
            drop(inherited);
        }

        /// Where the claim takes no lock it says so, and its drop has nothing
        /// to release (on NFS and SMB, where none is taken, an unlock would be
        /// a call to the server).
        #[test]
        fn a_claim_that_takes_no_lock_says_so() {
            let dir = tempfile::tempdir().unwrap();
            let temp = dir.path().join("f.bin.aerotmp");
            assert!(!create_with(&temp, failing_lock).unwrap().locked());
            let fresh = create_fresh_with(&temp, try_lock, |_| false).unwrap();
            assert!(!fresh.locked());
        }

        fn failing_lock(_file: &std::fs::File) -> std::result::Result<(), std::fs::TryLockError> {
            Err(std::fs::TryLockError::Error(Error::from_raw_os_error(
                libc::EOPNOTSUPP,
            )))
        }

        /// Verification of round 4 of #951 (F1): a filesystem that cannot
        /// lock (some SMB, FUSE and VM shared folders) failed the create after
        /// it had made the file, and the empty temporary it left failed every
        /// later download of the file for good. The writer goes on unlocked,
        /// its name reserved: only a temporary nobody writes is taken.
        #[test]
        fn a_filesystem_without_locks_replaces_only_a_leftover() {
            let dir = tempfile::tempdir().unwrap();
            let temp = dir.path().join("f.bin.aerotmp");
            let live = create_with(&temp, failing_lock).expect("the create must go on unlocked");
            assert_eq!(
                create_with(&temp, failing_lock).err().map(|e| e.kind()),
                Some(ErrorKind::AlreadyExists),
                "a live writer's temporary was taken"
            );
            drop(live);
            std::fs::write(&temp, b"a leftover").unwrap();
            let next = create_with(&temp, failing_lock);
            assert!(next.is_ok(), "refused over a leftover: {:?}", next.err());
            assert_eq!(std::fs::read(&temp).unwrap(), b"");
        }

        /// Where not even the reservation says whether another process writes
        /// a temporary, it is refused as before; a link never is one.
        #[test]
        fn a_temporary_nobody_can_tell_about_is_kept() {
            let dir = tempfile::tempdir().unwrap();
            let temp = dir.path().join("f.bin.aerotmp");
            std::fs::write(&temp, b"maybe live").unwrap();
            assert_eq!(
                discard_leftover(&temp, false).err().map(|e| e.kind()),
                Some(ErrorKind::AlreadyExists)
            );
            assert_eq!(std::fs::read(&temp).unwrap(), b"maybe live");
            discard_leftover(&temp, true).unwrap();
            assert!(!temp.exists());
            let elsewhere = dir.path().join("elsewhere");
            std::fs::write(&elsewhere, b"kept").unwrap();
            std::os::unix::fs::symlink(&elsewhere, &temp).unwrap();
            discard_leftover(&temp, false).expect("a leftover link was refused");
            assert!(std::fs::symlink_metadata(&temp).is_err());
            assert_eq!(std::fs::read(&elsewhere).unwrap(), b"kept");
        }

        /// F3: a name that no longer points at the file a handle has open is
        /// told apart, so a stale temporary is removed only while it is the
        /// one that was locked.
        #[test]
        fn a_replaced_temporary_is_not_the_one_that_was_opened() {
            let dir = tempfile::tempdir().unwrap();
            let temp = dir.path().join("f.bin.aerotmp");
            std::fs::write(&temp, b"first").unwrap();
            let opened = std::fs::File::open(&temp).unwrap();
            assert!(same_file(&opened, &temp));
            let other = dir.path().join("other");
            std::fs::write(&other, b"second").unwrap();
            std::fs::rename(&other, &temp).unwrap();
            assert!(!same_file(&opened, &temp));
        }

        /// Mutation of the final round of #951: `claim` took a file whose name
        /// had been taken over between its open and its lock (a probe removed
        /// it as stale and another download made a new one) for its own. The
        /// replacement is made inside the lock call.
        #[test]
        fn a_claim_on_a_replaced_temporary_is_refused() {
            let dir = tempfile::tempdir().unwrap();
            let temp = dir.path().join("f.bin.aerotmp");
            let other = dir.path().join("other");
            let file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temp)
                .unwrap();
            let replaced_then_locked = |_: &std::fs::File| {
                std::fs::write(&other, b"second").unwrap();
                std::fs::rename(&other, &temp).unwrap();
                Ok(())
            };
            assert_eq!(
                claim(&file, &temp, replaced_then_locked)
                    .err()
                    .map(|e| e.kind()),
                Some(ErrorKind::AlreadyExists)
            );
        }

        /// The same between a probe's open and its lock: the file now at the
        /// name is another writer's, and the probe leaves it.
        #[test]
        fn a_probe_leaves_a_temporary_replaced_before_its_lock() {
            let dir = tempfile::tempdir().unwrap();
            let temp = dir.path().join("f.bin.aerotmp");
            let other = dir.path().join("other");
            std::fs::write(&temp, b"stale").unwrap();
            let replaced_then_locked = |_: &std::fs::File| {
                std::fs::write(&other, b"second").unwrap();
                std::fs::rename(&other, &temp).unwrap();
                Ok(())
            };
            assert_eq!(
                take_if_stale(&temp, replaced_then_locked, &mut || true).unwrap(),
                Found::Live
            );
            assert_eq!(std::fs::read(&temp).unwrap(), b"second");
        }

        /// Verification of 15a1e76d (#951), Major: on a CIFS/SMB mount Linux
        /// (5.5 and later) turns flock into a whole-file SMB lock, mandatory
        /// on Windows servers and most NAS shares, and the segmented engine's
        /// windows, which write through handles of their own, were refused
        /// (EACCES). SMB and CIFS take no locks, as NFS takes none.
        #[cfg(target_os = "linux")]
        #[test]
        fn smb_and_nfs_mounts_take_no_locks() {
            for (kind, usable) in [
                (0xFF53_4D42_u32, false),
                (0xFE53_4D42, false),
                (0x517B, false),
                (0x6969, false),
                (0xEF53, true),
                (0x0102_1994, true),
                (0x9123_683E, true),
            ] {
                assert_eq!(locks_usable_on(kind), usable, "{kind:#x}");
            }
        }

        /// The other side of the fresh create: where the locks are used it
        /// keeps the claim's rules, a live writer's part refused and a stale
        /// one replaced, so discarding without looking is not the fix.
        #[test]
        fn a_fresh_download_where_locks_are_used_keeps_the_claim_rules() {
            let dir = tempfile::tempdir().unwrap();
            let temp = dir.path().join("f.bin.aerotmp");
            let live = create(&temp).unwrap();
            assert_eq!(
                create_fresh(&temp).err().map(|e| e.kind()),
                Some(ErrorKind::AlreadyExists),
                "a fresh download took a live writer's part"
            );
            drop(live);
            std::fs::write(&temp, b"a stale part").unwrap();
            let fresh = create_fresh(&temp);
            assert!(
                fresh.is_ok(),
                "a fresh download was refused over a stale part: {:?}",
                fresh.err()
            );
            drop(fresh);
            assert_eq!(
                std::fs::read(&temp).unwrap(),
                b"",
                "the stale part was kept under the fresh download"
            );
        }

        /// The paths that discard a part by name (a part with no record, an
        /// interrupted delta attempt, a dropped transfer) remove a stale part
        /// and leave a live writer's alone, and a resume claims only a part
        /// nobody writes.
        #[test]
        fn a_part_discarded_or_resumed_by_name_is_not_a_live_writers() {
            let dir = tempfile::tempdir().unwrap();
            let temp = dir.path().join("f.bin.aerotmp");
            let live = create(&temp).unwrap();
            assert_eq!(
                super::super::remove_temp_unless_live(&temp)
                    .err()
                    .map(|e| e.kind()),
                Some(ErrorKind::AlreadyExists)
            );
            assert_eq!(
                open_to_append(&temp).err().map(|e| e.kind()),
                Some(ErrorKind::AlreadyExists)
            );
            assert!(temp.exists(), "a live writer's part was removed");
            drop(live);
            let claim = open_to_append(&temp).expect("a stale part");
            drop(claim);
            super::super::remove_temp_unless_live(&temp).expect("a stale part goes");
            assert!(!temp.exists());
            super::super::remove_temp_unless_live(&temp).expect("nothing there is fine");
        }

        /// A live writer's temporary is refused by a resume, which would
        /// otherwise append into it.
        #[test]
        fn a_resume_does_not_append_into_a_live_writers_temporary() {
            let dir = tempfile::tempdir().unwrap();
            let temp = dir.path().join("f.bin.aerotmp");
            let _live = create(&temp).unwrap();
            assert_eq!(
                open_to_append(&temp).err().map(|e| e.kind()),
                Some(ErrorKind::AlreadyExists)
            );
        }
    }
}

/// Remove the download temporary at `temp` unless a live writer holds it (see
/// [`temp_claim`]). For the paths that discard a part by name: a stale part
/// goes, another download's is left alone and refused.
pub fn remove_temp_unless_live(temp: &Path) -> std::io::Result<()> {
    // The part's record goes with it, while the part is still at its name
    // and held: removed after, by name, it could be the record a hand-back
    // put there with its own part in between. A record left with no part
    // (the part was already gone) is ignored by every reader.
    temp_claim::remove_unless_live_then(temp, || remove_record_of(temp))
}

/// Removes the record of the part at `temp`, if `temp` is a resumable part
/// and its record is there.
fn remove_record_of(temp: &Path) {
    if let Some(record) = record_of_part(temp) {
        if let Err(e) = std::fs::remove_file(&record) {
            if !there_was_no_record(&e) {
                tracing::debug!("could not remove {}: {e}", record.display());
            }
        }
    }
}

/// Run a claim, which is filesystem work, off the async runtime.
async fn claimed(
    claim: impl FnOnce() -> std::io::Result<temp_claim::Claimed> + Send + 'static,
) -> std::io::Result<ClaimedWriter> {
    let claim = tokio::task::spawn_blocking(claim)
        .await
        .map_err(std::io::Error::other)??;
    Ok(ClaimedWriter::of(claim))
}

/// Create the temporary of a download that starts now and claim it, off the
/// async runtime, without the record an earlier download may have left next to
/// it: that must not vouch for the bytes this one writes.
///
/// A download dropped meanwhile does not stop this work, and has no writer yet
/// that would remove the file: [`NewTemp`] owns it from the moment it exists.
/// The next download of the file (`key`) then waits until it is gone, and does
/// not take it for an interrupted part.
async fn claimed_new(
    key: &Path,
    temp: &Path,
    record: &Path,
    create: fn(&Path) -> std::io::Result<temp_claim::Claimed>,
) -> std::io::Result<ClaimedWriter> {
    let (temp, record) = (temp.to_path_buf(), record.to_path_buf());
    // Ends with the work: when the file is made, or when nothing of it is left.
    let (working, ended) = tokio::sync::oneshot::channel::<()>();
    let abandoned = part_settlement::Abandoned::when_dropped(key, async move {
        let _ = ended.await;
        Ok(())
    });
    let new = tokio::task::spawn_blocking(move || {
        let new = NewTemp {
            claim: Some(create(&temp)?),
            temp,
            _working: Some(working),
        };
        #[cfg(test)]
        inplace_open::delay::wait(&new.temp);
        new.remove_record(&record)?;
        Ok(new)
    })
    .await;
    abandoned.no_more();
    new.map_err(std::io::Error::other)?
        .map(NewTemp::into_writer)
}

/// A temporary just created, before the writer that takes it over: dropped, it
/// removes the file, still claimed, by the rule of a writer
/// ([`is_still_at`]).
struct NewTemp {
    /// Always present: taken only by [`Self::into_writer`].
    claim: Option<temp_claim::Claimed>,
    temp: PathBuf,
    /// Dropped after the file and its claim: whoever waits for the end of this
    /// work finds the name free.
    _working: Option<tokio::sync::oneshot::Sender<()>>,
}

impl NewTemp {
    /// Remove the record of an earlier part, or fail: next to the bytes of this
    /// download it would vouch for another version of the file, and a resume
    /// would join the two. The claim makes the name this download's on this
    /// computer. A download on another one that shares the disk can lose its
    /// record here, and its part is then started over, never resumed.
    fn remove_record(&self, record: &Path) -> std::io::Result<()> {
        match std::fs::remove_file(record) {
            Err(e) if !there_was_no_record(&e) => Err(std::io::Error::new(
                e.kind(),
                format!(
                    "{} is left from an earlier download and cannot be removed: {e}",
                    record.display()
                ),
            )),
            _ => Ok(()),
        }
    }

    fn into_writer(mut self) -> ClaimedWriter {
        let claim = self.claim.take().expect("a new temporary keeps its claim");
        ClaimedWriter::of(claim)
    }
}

impl Drop for NewTemp {
    fn drop(&mut self) {
        let ours = |claim: &temp_claim::Claimed| is_still_at(&self.temp, claim.file());
        if self.claim.as_ref().is_some_and(ours) {
            let _ = std::fs::remove_file(&self.temp);
        }
    }
}

/// The file a download writer writes through, and its claim on it (see
/// [`temp_claim::Claimed`], whose rules this keeps for a tokio file).
///
/// The claim ends when this is dropped, unlocked, unless a write is still
/// landing: tokio answers a write once it has handed it to a blocking thread,
/// which holds the file until the write is done, and an unlock then would let
/// another download take the part while that write goes into it. The claim
/// then ends with the close, once the write is done.
pub(crate) struct ClaimedWriter {
    /// Always present: taken only by `Drop`.
    file: Option<fs::File>,
    locked: bool,
    /// Where the file takes no lock: its name, reserved for as long.
    reserved: Option<super::temp_reservation::Reservation>,
}

impl ClaimedWriter {
    /// A file written with no claim (in place, the destination itself).
    fn unclaimed(file: fs::File) -> Self {
        Self {
            file: Some(file),
            locked: false,
            reserved: None,
        }
    }

    fn of(claim: temp_claim::Claimed) -> Self {
        let (file, locked, reserved) = claim.into_parts();
        Self {
            file: Some(fs::File::from_std(file)),
            locked,
            reserved,
        }
    }

    /// The open file, also while a write is still landing in it.
    fn handle(&self) -> std::io::Result<std::fs::File> {
        #[cfg(unix)]
        let handle = std::os::fd::AsFd::as_fd(&**self).try_clone_to_owned()?;
        #[cfg(windows)]
        let handle = std::os::windows::io::AsHandle::as_handle(&**self).try_clone_to_owned()?;
        Ok(handle.into())
    }

    /// An error if the name `temp` is no longer this writer's file: a rename
    /// would publish another download's, half written.
    fn may_publish(&self, temp: &Path) -> std::io::Result<()> {
        may_publish(temp, &self.handle()?)
    }

    /// Whether the name `temp` is still this writer's file, to remove it.
    fn is_at(&self, temp: &Path) -> bool {
        self.handle().is_ok_and(|file| is_still_at(temp, &file))
    }
}

/// See [`ClaimedWriter::may_publish`]. The claim keeps the name from the other
/// writers of this computer; one that shares the disk does not see it, and may
/// have taken the temporary for a leftover.
pub(crate) fn may_publish(temp: &Path, file: &std::fs::File) -> std::io::Result<()> {
    if is_still_at(temp, file) {
        return Ok(());
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!(
            "{} was replaced while this download was writing it, by another one of the same file; download the file again",
            temp.display()
        ),
    ))
}

/// Whether `path` names the open file, so that it can be published or removed
/// by that name. Where the disk does not say ([`crate::file_identity`]) the
/// size and the date decide.
pub(crate) fn is_still_at(path: &Path, file: &std::fs::File) -> bool {
    match crate::file_identity::path_names(path, file) {
        Ok(Some(named)) => named,
        Ok(None) | Err(_) => same_size_and_date(path, file),
    }
}

fn same_size_and_date(path: &Path, file: &std::fs::File) -> bool {
    match (std::fs::symlink_metadata(path), file.metadata()) {
        (Ok(named), Ok(held)) => {
            named.is_file()
                && named.len() == held.len()
                && matches!((named.modified(), held.modified()), (Ok(a), Ok(b)) if a == b)
        }
        _ => false,
    }
}

impl std::ops::Deref for ClaimedWriter {
    type Target = fs::File;

    fn deref(&self) -> &fs::File {
        self.file.as_ref().expect("a writer keeps its file")
    }
}

impl std::ops::DerefMut for ClaimedWriter {
    fn deref_mut(&mut self) -> &mut fs::File {
        self.file.as_mut().expect("a writer keeps its file")
    }
}

impl Drop for ClaimedWriter {
    fn drop(&mut self) {
        let Some(file) = self.file.take().filter(|_| self.locked) else {
            return;
        };
        // `try_into_std` fails exactly while an operation holds the file.
        if let Ok(file) = file.try_into_std() {
            let _ = file.unlock();
        }
    }
}

/// A guard that writes to a temp file and renames on commit.
/// If dropped without calling `commit()`, the temp file is deleted.
/// In inplace mode, writes directly to the final path (no temp, no rename).
pub struct AtomicFile {
    temp_path: PathBuf,
    final_path: PathBuf,
    settlement_key: PathBuf,
    file: ClaimedWriter,
    committed: bool,
    inplace: bool,
}

/// How long [`settle_inplace_opens`] waits before it warns that an open has
/// not returned (a network mount that stopped answering). It goes on
/// waiting: a cleanup that looked before the open landed would keep a file
/// the open then truncates.
const INPLACE_OPEN_SETTLE_WARNING: std::time::Duration = std::time::Duration::from_secs(10);

/// Waits until no in-place open of `path` is in flight. An in-place download
/// opens its target, truncating it, in a blocking task, which a dropped
/// download (Ctrl-C) does not stop: a cleanup that looks at the target before
/// that open lands sees it untouched and keeps it, and the truncate then
/// leaves it empty. A cleanup settles first, so what it reads is what the
/// download left. It waits as long as the open takes, with a warning past
/// [`INPLACE_OPEN_SETTLE_WARNING`]; a second Ctrl-C ends the CLI meanwhile.
pub async fn settle_inplace_opens(path: &Path) {
    settle_inplace_opens_warning_after(path, INPLACE_OPEN_SETTLE_WARNING).await;
}

async fn settle_inplace_opens_warning_after(path: &Path, warning: std::time::Duration) {
    let started = std::time::Instant::now();
    let mut warned = false;
    while inplace_open::in_flight(path) {
        if !warned && started.elapsed() >= warning {
            tracing::warn!(
                "{}: an in-place open is still in flight, waiting for it before the cleanup",
                path.display()
            );
            warned = true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

/// The in-place opens in flight ([`settle_inplace_opens`]): each counted from
/// before its blocking task starts until the open returns in it.
mod inplace_open {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static IN_FLIGHT: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    fn in_flight_list() -> std::sync::MutexGuard<'static, Vec<PathBuf>> {
        IN_FLIGHT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// One open counted in [`IN_FLIGHT`] while it lives.
    struct Counted(PathBuf);

    impl Counted {
        fn start(path: &Path) -> Self {
            in_flight_list().push(path.to_path_buf());
            Self(path.to_path_buf())
        }
    }

    impl Drop for Counted {
        fn drop(&mut self) {
            let mut list = in_flight_list();
            if let Some(at) = list.iter().position(|path| *path == self.0) {
                list.swap_remove(at);
            }
        }
    }

    pub(super) fn in_flight(path: &Path) -> bool {
        in_flight_list().iter().any(|open| open == path)
    }

    /// Opens `path` to write it whole (created, truncated).
    pub(super) async fn open(path: &Path) -> std::io::Result<tokio::fs::File> {
        let counted = Counted::start(path);
        let path = path.to_path_buf();
        let file = tokio::task::spawn_blocking(move || {
            let _counted = counted;
            #[cfg(test)]
            delay::wait(&path);
            let file = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&path)?;
            crate::providers::seen_local::written_in_place(&path);
            Ok::<_, std::io::Error>(file)
        })
        .await
        .map_err(std::io::Error::other)??;
        Ok(tokio::fs::File::from_std(file))
    }

    /// A test holds the open of one path, as a mount that stopped
    /// answering, until it releases it.
    #[cfg(test)]
    pub(super) mod delay {
        use std::path::{Path, PathBuf};
        use std::sync::{Arc, Condvar, Mutex};

        type Gate = Arc<(Mutex<bool>, Condvar)>;

        static HELD: Mutex<Vec<(PathBuf, Gate)>> = Mutex::new(Vec::new());

        /// Releases the open it holds when dropped.
        pub(in super::super) struct Held(Gate);

        impl Held {
            /// Whether an operation is waiting: it has the gate too, next to
            /// this and the list.
            pub(in super::super) fn is_waited_for(&self) -> bool {
                Arc::strong_count(&self.0) > 2
            }
        }

        impl Drop for Held {
            fn drop(&mut self) {
                *self.0 .0.lock().unwrap() = true;
                self.0 .1.notify_all();
            }
        }

        pub(in super::super) fn hold(path: &Path) -> Held {
            let gate: Gate = Arc::new((Mutex::new(false), Condvar::new()));
            HELD.lock()
                .unwrap()
                .push((path.to_path_buf(), gate.clone()));
            Held(gate)
        }

        pub(in super::super) fn wait(path: &Path) {
            let gate = HELD
                .lock()
                .unwrap()
                .iter()
                .find(|(held, _)| held == path)
                .map(|(_, gate)| gate.clone());
            if let Some(gate) = gate {
                let mut released = gate.0.lock().unwrap();
                while !*released {
                    released = gate.1.wait(released).unwrap();
                }
            }
        }
    }
}

impl AtomicFile {
    /// Create a new atomic file writer. The temp file is created immediately.
    /// In inplace mode, writes directly to the final path.
    pub async fn new(final_path: &str) -> Result<Self, std::io::Error> {
        Self::new_in(final_path, inplace_active()).await
    }

    /// [`Self::new`] with the in-place mode given.
    pub(crate) async fn new_in(final_path: &str, inplace: bool) -> Result<Self, std::io::Error> {
        let final_path = PathBuf::from(final_path);
        let temp_path = if inplace {
            final_path.clone()
        } else {
            Self::temp_path_for(&final_path)
        };

        // Ensure parent directory exists
        if let Some(parent) = final_path.parent() {
            fs::create_dir_all(parent).await?;
        }

        let settlement_key = part_settlement::key(&temp_path).await?;
        part_settlement::wait(&settlement_key).await?;
        let file = if inplace {
            ClaimedWriter::unclaimed(inplace_open::open(&temp_path).await?)
        } else {
            let record = part_record_path_for(&final_path);
            claimed_new(&settlement_key, &temp_path, &record, temp_claim::create).await?
        };

        Ok(Self {
            temp_path,
            final_path,
            settlement_key,
            file,
            committed: false,
            inplace,
        })
    }

    /// Get a mutable reference to the underlying file for writing.
    pub fn file_mut(&mut self) -> &mut tokio::fs::File {
        &mut self.file
    }

    /// Write data to the temp file.
    pub async fn write_all(&mut self, buf: &[u8]) -> Result<(), std::io::Error> {
        self.file.write_all(buf).await
    }

    /// Flush and commit: rename temp file to final path.
    /// In inplace mode, no rename is needed (already writing to final path).
    /// Once the rename is asked for, dropping this await lets it finish, and a
    /// retry waits for it: nothing can take back a rename that may still run,
    /// and it publishes whatever has the temporary's name by then.
    pub async fn commit(mut self) -> Result<(), std::io::Error> {
        self.file.flush().await?;
        self.file.sync_all().await?;
        self.file.shutdown().await?;

        let written = if self.inplace {
            &self.final_path
        } else {
            &self.temp_path
        };
        super::content_check::before_publish(written, &self.final_path).await?;

        if self.inplace {
            self.committed = true;
            return Ok(());
        }
        let key = self.settlement_key.clone();
        let publication = super::seen_local::Publication::of(&self.final_path);
        part_settlement::finish(key, async move {
            self.file.may_publish(&self.temp_path)?;
            let temp = self.temp_path.clone();
            let file = self.file.handle()?;
            let close = |mut writer: Self| writer.committed = true;
            rename_off_runtime(temp, file, publication, self, close)
                .await
                .0
        })
        .await
    }

    /// Generate temp path for a given final path.
    fn temp_path_for(path: &Path) -> PathBuf {
        crate::util::temp_name::sibling(path, ".aerotmp")
    }
}

/// The rename that ends a commit, then `close`, which ends the hold of `writer` on
/// the file, as one step. A rename that did not run gives the writer back.
/// Just before it `file`, the temporary at `from`, gets the permissions of the
/// file it becomes ([`private_temp::open_up`]), and loses them again if it stays.
/// `publication` was made before the commit became one that a dropped await does
/// not stop.
async fn rename_off_runtime<W: Send + 'static>(
    from: PathBuf,
    file: std::fs::File,
    publication: super::seen_local::Publication,
    writer: W,
    close: fn(W),
) -> (std::io::Result<()>, Option<W>) {
    let step = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        hold_in_tests(publication.path());
        private_temp::open_up(&file, &from);
        // Closed with the writer: Windows dates a file when its last handle goes.
        let mut open = Some((writer, file));
        let published = publication.publish_and_close(&from, || {
            if let Some((writer, file)) = open.take() {
                drop(file);
                close(writer);
            }
        });
        let writer = open.map(|(writer, file)| {
            private_temp::restrict(&file);
            writer
        });
        (published, writer)
    });
    step.await
        .unwrap_or_else(|stopped| (Err(std::io::Error::other(stopped)), None))
}

/// Where a test can hold a publication that waits for its turn, by its path.
#[cfg(test)]
pub(super) fn hold_in_tests(path: &Path) {
    inplace_open::delay::wait(path);
}

/// Write a whole downloaded body to `final_path`, which keeps what it held
/// until every byte is on disk: a write that fails half way (a full disk)
/// leaves the user's file as it was.
pub async fn write_whole(final_path: &str, bytes: &[u8]) -> Result<(), std::io::Error> {
    let mut atomic = AtomicFile::new(final_path).await?;
    atomic.write_all(bytes).await?;
    atomic.commit().await
}

/// [`write_whole`] for a copy of the open file `reader`, `total` bytes long: a
/// read that breaks off half way leaves the user's file as it was too.
pub(crate) async fn write_from(
    mut reader: fs::File,
    final_path: &str,
    total: u64,
    on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
) -> Result<(), ProviderError> {
    if !inplace_active() {
        refuse_own_source(&reader, Path::new(final_path)).await?;
    }
    let mut atomic = AtomicFile::new(final_path).await?;
    let mut buf = vec![0u8; 1024 * 1024];
    let mut done: u64 = 0;
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        atomic.write_all(&buf[..n]).await?;
        done += n as u64;
        if let Some(ref cb) = on_progress {
            cb(done, total);
        }
    }
    Ok(atomic.commit().await?)
}

/// Refuse to fill `final_path` from a file that has one of the names
/// [`AtomicFile`] clears next to it, or that such a name leads to: a copy of
/// `report.aerosrctmp` to `report` took its source for the record of an earlier
/// part and removed it. The open file is compared, not its path, so a link to it
/// and another spelling are found too.
async fn refuse_own_source(source: &fs::File, final_path: &Path) -> Result<(), ProviderError> {
    let source = source.try_clone().await?.into_std().await;
    for name in [
        AtomicFile::temp_path_for(final_path),
        part_record_path_for(final_path),
    ] {
        if is_still_at(&name, &source) {
            return Err(ProviderError::InvalidPath(format!(
                "{} is the source itself, and a copy to {} needs that name for its own temporary \
                 file: choose another name for the copy",
                name.display(),
                final_path.display()
            )));
        }
    }
    Ok(())
}

impl Drop for AtomicFile {
    fn drop(&mut self) {
        // Best-effort cleanup of temp file (skip in inplace mode: file is the
        // final path), before the claim on its name ends with `file`.
        if !self.committed && !self.inplace && self.file.is_at(&self.temp_path) {
            let _ = std::fs::remove_file(&self.temp_path);
        }
    }
}

/// A download file guard that preserves partial data on failure for later resume.
///
/// On fresh download: writes to `.aerotmp` (like `AtomicFile`).
/// On resume: detects existing `.aerotmp`, opens in append mode at the existing offset.
/// On failure: settles and keeps `.aerotmp` for resume. A failed local write
/// invalidates its version record so that it cannot be resumed as healthy.
/// On success: renames `.aerotmp` to the final path (same as `AtomicFile`).
///
/// Out of place a part keeps a record of the version of the file it was
/// started from (`<final>.aerosrctmp`, see [`part_record_path_for`]). A resume
/// goes on from the part only when the file still is that version: the bytes
/// after the part belong to the version the server has now, and appending
/// them to a part of an older one published a file made of two versions with
/// every check green, or, when the part already had the new length, the old
/// version itself without a byte read.
pub struct ResumableFile {
    temp_path: PathBuf,
    final_path: PathBuf,
    record_path: PathBuf,
    file: ClaimedWriter,
    settlement_key: PathBuf,
    needs_settlement: bool,
    write_error: Option<std::io::Error>,
    committed: bool,
    /// Byte offset we are resuming from (0 = fresh download).
    offset: u64,
    /// The version the part found on open was started from, by its record.
    recorded: Option<RangeSourceFingerprint>,
    /// The source that owns this part, including its account and remote path.
    provenance: Option<ResumeSource>,
    inplace: bool,
}

impl ResumableFile {
    /// Bind a part to a source before comparing its version. A part of a
    /// different source (or an older record with no provenance) starts over.
    pub async fn bind_source(mut self, source: &ResumeSource) -> std::io::Result<Self> {
        if !self.inplace && self.offset > 0 && self.provenance.as_ref() != Some(source) {
            self = self.start_over().await?;
        }
        self.provenance = Some(source.clone());
        Ok(self)
    }

    pub async fn open_for_source(
        final_path: &str,
        version: &RangeSourceFingerprint,
        source: &ResumeSource,
        explicit_resume: bool,
    ) -> std::io::Result<Self> {
        let file = if explicit_resume {
            Self::open_resume(final_path).await?
        } else {
            Self::open(final_path).await?
        };
        file.bind_source(source).await?.bound_to(version).await
    }
    /// Open the writer of a plain download. Out of place it goes on from the
    /// download's own `.aerotmp`, left by an interrupted one. In place it
    /// starts from zero and truncates the destination: a file already there
    /// is the user's, not a part of this download, and taking it for one
    /// reported a file as long as the remote one complete with its old
    /// content, and appended the remote's tail to a shorter one.
    pub async fn open(final_path: &str) -> Result<Self, std::io::Error> {
        Self::open_in(final_path, inplace_active()).await
    }

    /// Open the writer of an explicit resume (`resume_download`, which the
    /// CLI calls for `--partial`): out of place the `.aerotmp`, in place the
    /// destination itself, which the caller measured as the part to go on
    /// from.
    pub async fn open_resume(final_path: &str) -> Result<Self, std::io::Error> {
        Self::open_resume_in(final_path, inplace_active()).await
    }

    /// [`Self::open`] for a download of `source`: a part found out of place
    /// is gone on from only when its record names the version `source` reads
    /// now, and started over otherwise. See [`Self::bound_to`].
    pub async fn open_for(
        final_path: &str,
        source: &RangeSourceFingerprint,
    ) -> Result<Self, std::io::Error> {
        Self::open_in(final_path, inplace_active())
            .await?
            .bound_to(source)
            .await
    }

    /// [`Self::open_resume`] for a download of `source`, bound the same way.
    pub async fn open_resume_for(
        final_path: &str,
        source: &RangeSourceFingerprint,
    ) -> Result<Self, std::io::Error> {
        Self::open_resume_in(final_path, inplace_active())
            .await?
            .bound_to(source)
            .await
    }

    /// Keep the part this writer opened only if it was started from the
    /// version `source` reads now, and record that version for a part that
    /// starts now, before its first byte.
    ///
    /// In place the destination is the part and keeps no record: it goes on
    /// as the caller measured it, as before.
    pub async fn bound_to(mut self, source: &RangeSourceFingerprint) -> std::io::Result<Self> {
        if self.inplace {
            return Ok(self);
        }
        if self.offset > 0 {
            if let Some(why) = source.refuses_part(self.recorded.as_ref(), self.offset) {
                tracing::info!(
                    "partial download {} started over: {}",
                    self.temp_path.display(),
                    why
                );
                self = self.start_over().await?;
            }
        }
        if self.offset == 0 {
            self.record_source(source).await;
        }
        Ok(self)
    }

    /// The version the part found on open was started from, as its record
    /// names it; `None` for a fresh part, a part with no record, and in place.
    pub fn recorded_source(&self) -> Option<&RangeSourceFingerprint> {
        self.recorded.as_ref()
    }

    /// Record `source` as the version this part is started from. Called
    /// before the first byte is written. A source that names no version is
    /// not recorded, and a record that cannot be written leaves the part with
    /// none: either way a later download starts the part over rather than
    /// resume it blind.
    pub async fn record_source(&mut self, source: &RangeSourceFingerprint) {
        if self.inplace {
            return;
        }
        self.recorded = None;
        if !source.pins_a_version() {
            remove_part_record(&self.record_path).await;
            return;
        }
        match write_part_record(&self.record_path, source, self.provenance.as_ref()).await {
            Ok(()) => self.recorded = Some(source.clone()),
            Err(e) => tracing::debug!(
                "{} not recorded, the part will not be resumed: {e}",
                self.record_path.display()
            ),
        }
    }

    /// Discard this part and open a fresh one at the same name.
    pub async fn start_over(self) -> std::io::Result<Self> {
        let final_path = self.final_path.clone();
        let inplace = self.inplace;
        let provenance = self.provenance.clone();
        // A part that cannot be removed fails the fresh open below, which
        // reports it.
        let _ = self.discard().await;
        let mut fresh = Self::fresh_at(final_path, inplace).await?;
        fresh.provenance = provenance;
        Ok(fresh)
    }

    /// [`Self::open`] with the in-place mode given rather than read from the
    /// process-wide flag, which a test cannot set without racing the others.
    async fn open_in(final_path: &str, inplace: bool) -> Result<Self, std::io::Error> {
        if inplace {
            return Self::open_fresh_in(final_path, true).await;
        }
        Self::open_resume_in(final_path, false).await
    }

    /// [`Self::open_resume`] with the in-place mode given.
    async fn open_resume_in(final_path: &str, inplace: bool) -> Result<Self, std::io::Error> {
        let final_path = PathBuf::from(final_path);
        let temp_path = if inplace {
            final_path.clone()
        } else {
            AtomicFile::temp_path_for(&final_path)
        };

        // Ensure parent directory exists
        if let Some(parent) = final_path.parent() {
            fs::create_dir_all(parent).await?;
        }

        let settlement_key = part_settlement::key(&temp_path).await?;
        part_settlement::wait(&settlement_key).await?;

        // A part another writer commits between the look and the open is gone
        // by then: the download starts fresh instead of failing on NotFound.
        let resumed = match fs::symlink_metadata(&temp_path).await {
            Ok(symlink_meta) => {
                if symlink_meta.file_type().is_symlink() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "refusing to resume through symlinked .aerotmp file",
                    ));
                }
                if !symlink_meta.is_file() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "resume target is not a regular file",
                    ));
                }
                // Resume: open existing file in append mode.
                let opened = if inplace {
                    // The destination itself, which the caller measured.
                    fs::OpenOptions::new()
                        .append(true)
                        .open(&temp_path)
                        .await
                        .map(ClaimedWriter::unclaimed)
                } else {
                    // The part is claimed before its length is read: while
                    // another writer holds it, it is refused, not appended to.
                    let temp = temp_path.clone();
                    claimed(move || temp_claim::open_to_append(&temp)).await
                };
                match opened {
                    Ok(file) => {
                        let offset = file.metadata().await?.len();
                        Some((file, offset))
                    }
                    Err(gone) if gone.kind() == std::io::ErrorKind::NotFound => None,
                    Err(e) => return Err(e),
                }
            }
            Err(gone) if gone.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(temp_claim::name_too_long(e, &temp_path)),
        };
        let record_path = part_record_path_for(&final_path);
        let (file, offset, recorded, provenance) = if let Some((file, offset)) = resumed {
            let recorded = if inplace {
                None
            } else {
                read_part_record(&record_path).await
            };
            let (recorded, provenance) = match recorded {
                Some(record) => (Some(record.source), record.provenance),
                None => (None, None),
            };
            (file, offset, recorded, provenance)
        } else {
            // Fresh: create new file
            let file = if inplace {
                ClaimedWriter::unclaimed(inplace_open::open(&temp_path).await?)
            } else {
                claimed_new(
                    &settlement_key,
                    &temp_path,
                    &record_path,
                    temp_claim::create,
                )
                .await?
            };
            (file, 0, None, None)
        };

        Ok(Self {
            temp_path,
            final_path,
            record_path,
            file,
            settlement_key,
            needs_settlement: false,
            write_error: None,
            committed: false,
            offset,
            recorded,
            provenance,
            inplace,
        })
    }

    /// Create a fresh resumable file, discarding any existing partial data.
    pub async fn open_fresh(final_path: &str) -> Result<Self, std::io::Error> {
        Self::open_fresh_in(final_path, inplace_active()).await
    }

    /// [`Self::open_fresh`] with the in-place mode given.
    async fn open_fresh_in(final_path: &str, inplace: bool) -> Result<Self, std::io::Error> {
        Self::fresh_at(PathBuf::from(final_path), inplace).await
    }

    async fn fresh_at(final_path_buf: PathBuf, inplace: bool) -> Result<Self, std::io::Error> {
        let temp_path = if inplace {
            final_path_buf.clone()
        } else {
            AtomicFile::temp_path_for(&final_path_buf)
        };

        if let Some(parent) = final_path_buf.parent() {
            fs::create_dir_all(parent).await?;
        }

        let settlement_key = part_settlement::key(&temp_path).await?;
        part_settlement::wait(&settlement_key).await?;
        let file = if inplace {
            ClaimedWriter::unclaimed(inplace_open::open(&temp_path).await?)
        } else {
            // RESUME-01: open_fresh's contract is to discard any existing partial
            // data. A stale `.aerotmp` from a previous interrupted download would
            // otherwise make create_new fail with AlreadyExists, wedging every
            // retry until the user removes it by hand: the claim replaces a
            // stale one, and refuses one another writer still holds.
            let record = part_record_path_for(&final_path_buf);
            claimed_new(
                &settlement_key,
                &temp_path,
                &record,
                temp_claim::create_fresh,
            )
            .await?
        };

        Ok(Self {
            temp_path,
            record_path: part_record_path_for(&final_path_buf),
            final_path: final_path_buf,
            file,
            settlement_key,
            needs_settlement: false,
            write_error: None,
            committed: false,
            offset: 0,
            recorded: None,
            provenance: None,
            inplace,
        })
    }

    /// Byte offset of existing partial data (0 = fresh download).
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// Whether this writer writes the destination itself (`--inplace`).
    pub fn is_inplace(&self) -> bool {
        self.inplace
    }

    /// The last byte of the part found on open. Read through a handle of its
    /// own: the writer's is append-only.
    pub async fn last_byte(&self) -> std::io::Result<u8> {
        use tokio::io::AsyncSeekExt;
        let Some(at) = self.offset.checked_sub(1) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "the part is empty",
            ));
        };
        let mut file = fs::File::open(&self.temp_path).await?;
        file.seek(std::io::SeekFrom::Start(at)).await?;
        let mut byte = [0u8; 1];
        file.read_exact(&mut byte).await?;
        Ok(byte[0])
    }

    /// Write data to the temp file (appending after any existing partial data).
    pub async fn write_all(&mut self, buf: &[u8]) -> Result<(), std::io::Error> {
        self.needs_settlement = true;
        let written = self.file.write_all(buf).await;
        if let Err(error) = &written {
            self.write_error = Some(copy_io_error(error));
        }
        written
    }

    /// Get a mutable reference to the underlying file for writing.
    pub fn file_mut(&mut self) -> &mut tokio::fs::File {
        self.needs_settlement = true;
        &mut self.file
    }

    /// Join outstanding local writes without publishing or removing the part.
    /// A delayed disk error invalidates its record and overrides the transport
    /// error: the caller must not retry an unreported failed local write.
    pub async fn keep_for_resume(mut self) -> std::io::Result<()> {
        self.flush_for_resume().await
    }

    async fn flush_for_resume(&mut self) -> std::io::Result<()> {
        if let Err(error) = self.file.flush().await {
            self.write_error = Some(error);
        }
        if self.write_error.is_some() && !self.inplace {
            // Leave needs_settlement set until invalidation completes. A
            // cancellation here hands that obligation to the Drop barrier.
            forget_part_record(&self.record_path).await?;
            self.recorded = None;
        }
        if let Some(error) = &self.write_error {
            // After closing this owner, the shared cleanup also removes the
            // unusable part. In-place mode must retain the destination itself.
            self.needs_settlement = !self.inplace;
            return Err(copy_io_error(error));
        }
        self.needs_settlement = false;
        Ok(())
    }

    /// Flush and commit: rename temp file to final path.
    /// In inplace mode, no rename is needed. Once local finalization starts,
    /// dropping its await lets it finish; a retry waits before taking the name.
    pub async fn commit(mut self) -> Result<(), std::io::Error> {
        self.flush_for_resume().await?;
        let written = if self.inplace {
            self.final_path.clone()
        } else {
            self.temp_path.clone()
        };
        let final_path = self.final_path.clone();
        if let Err(differs) = super::content_check::before_publish(&written, &final_path).await {
            // Bytes that do not match are not worth resuming from.
            let _ = self.discard().await;
            return Err(differs);
        }
        let key = self.settlement_key.clone();
        let publication = super::seen_local::Publication::of(&self.final_path);
        part_settlement::finish(key, async move {
            self.file.sync_all().await?;
            self.file.shutdown().await?;
            if !self.inplace {
                self.file.may_publish(&self.temp_path)?;
                let file = self.file.handle()?;
                // The record goes first, while this writer still holds the
                // part: a record removed after rename could be a new writer's.
                remove_part_record(&self.record_path).await;
                let temp = self.temp_path.clone();
                let close = |mut writer: Self| writer.committed = true;
                let (published, writer) =
                    rename_off_runtime(temp, file, publication, self, close).await;
                // A file saved meanwhile stays, and the part goes: without its
                // record nothing goes on from it.
                if let Some(writer) = writer {
                    if published.as_ref().is_err_and(super::seen_local::is_refusal)
                        && writer.file.is_at(&writer.temp_path)
                    {
                        let _ = fs::remove_file(&writer.temp_path).await;
                    }
                }
                return published;
            }
            self.committed = true;
            drop(self);
            Ok(())
        })
        .await
    }

    /// Discard partial data and remove the temp file. If its await is dropped
    /// during local removal, the owner still finishes before a retry can open.
    pub async fn discard(mut self) -> Result<(), std::io::Error> {
        self.flush_for_resume().await?;
        let key = self.settlement_key.clone();
        part_settlement::finish(key, async move {
            self.committed = true;
            self.file.shutdown().await?;
            let removed = if !self.inplace {
                if self.file.is_at(&self.temp_path) {
                    remove_part_record(&self.record_path).await;
                    fs::remove_file(&self.temp_path).await
                } else {
                    // Another download's by now, with its record.
                    Ok(())
                }
            } else {
                fs::remove_file(&self.final_path).await
            };
            drop(self);
            removed
        })
        .await
    }
}

impl Drop for ResumableFile {
    fn drop(&mut self) {
        if !self.committed {
            // INTENTIONALLY keep .aerotmp on failure: this is the whole point
            // of ResumableFile: partial data is preserved for later resume.
            tracing::debug!(
                "ResumableFile: keeping partial download at {}",
                self.temp_path.display()
            );
        }
        // Drop cannot await. An error/cancel/abort may leave a write still
        // landing, so move its owner into registered cleanup before releasing
        // this guard. The next same-process measurement/open awaits only this
        // abandoned attempt; an independent live writer is still refused.
        if self.needs_settlement {
            if let Some(file) = self.file.file.take() {
                let writer = ClaimedWriter {
                    file: Some(file),
                    locked: self.file.locked,
                    reserved: self.file.reserved.take(),
                };
                part_settlement::register(
                    self.settlement_key.clone(),
                    writer,
                    (!self.inplace).then(|| self.record_path.clone()),
                    self.write_error.is_some(),
                );
            }
        }
        // Explicit keep_for_resume joins and closes before it returns. A
        // process/runtime crash instead leaves the usual recoverable part.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every stage prefix is known from a directory listing's name, a name
    /// that is not UTF-8 included; a name that only resembles one is not.
    #[test]
    fn a_stage_folder_name_is_known_from_any_listing() {
        use std::ffi::OsStr;
        for name in [
            ".aeroftp-fallback-dl-Ab12",
            ".aeroftp-proton-bulk-Ab12",
            ".aeroftp-proton-dl-aerocloud.aerolock",
            ".aeroftp-mega-bulk-Ab12",
            ".aeroftp-proton-dl-Ab12",
            ".aeroftp-name-probe-Ab12",
            ".aeroftp-version-Ab12",
        ] {
            assert!(is_download_staging_name(OsStr::new(name)), "{name}");
        }
        for name in [
            "file.bin",
            "aeroftp-fallback-dl-Ab12",
            ".aeroftp-fallback",
            "a.aeroftp-fallback-dl-",
        ] {
            assert!(!is_download_staging_name(OsStr::new(name)), "{name}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            assert!(is_download_staging_name(OsStr::from_bytes(
                b".aeroftp-fallback-dl-\xff"
            )));
        }
    }

    #[test]
    fn resume_source_is_stable_across_auth_refresh_and_separates_namespaces() {
        assert_eq!(
            ResumeSource::account("profile", Some("account")),
            ResumeSource::account("profile", Some("account"))
        );
        assert_ne!(
            ResumeSource::account("profile", Some("account")),
            ResumeSource::account("profile", Some("other"))
        );
        assert_ne!(
            ResumeSource::account("profile", None),
            ResumeSource::account("profile", None)
        );
        let source = ResumeSource::new(
            "webdav",
            "https://user:password@example.test/base?token=old",
            "Alice",
            "/Folder/file",
        );
        assert_eq!(
            source,
            ResumeSource::new(
                "webdav",
                "https://example.test/base?token=refreshed",
                "Alice",
                "/Folder/file"
            )
        );
        for other in [
            ResumeSource::new("sftp", "https://example.test/base", "Alice", "/Folder/file"),
            ResumeSource::new("webdav", "https://other.test/base", "Alice", "/Folder/file"),
            ResumeSource::new(
                "webdav",
                "https://example.test/base",
                "alice",
                "/Folder/file",
            ),
            ResumeSource::new(
                "webdav",
                "https://example.test/base",
                "Alice",
                "/folder/file",
            ),
        ] {
            assert_ne!(source, other);
        }
        let stored = serde_json::to_string(&source).unwrap();
        assert!(
            !stored.contains("password") && !stored.contains("token") && !stored.contains("Alice")
        );
    }

    /// CodeRabbit review 6432505740 on #1666: Ctrl-C drops an in-place
    /// download while its target's open, which truncates it, runs in a
    /// blocking task the drop does not stop. A cleanup that looked then saw
    /// the target untouched and kept it, and the truncate left it empty.
    /// The open is counted until it returns, and the cleanup settles on it
    /// first. Then (review of the fix) the settle gave up after a limit and
    /// the cleanup looked anyway, before an open held longer than that: it
    /// now warns past the limit and waits for the open, so the cleanup that
    /// follows reads the truncated file, which it removes, instead of the
    /// untouched one, which it keeps.
    #[tokio::test]
    async fn an_inplace_open_dropped_in_flight_is_settled_before_the_target_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("file.bin");
        std::fs::write(&target, b"the user's file").unwrap();
        let held = inplace_open::delay::hold(&target);
        let path = target.to_string_lossy().into_owned();
        let mut opening = Box::pin(AtomicFile::new_in(&path, true));
        loop {
            tokio::select! {
                _ = &mut opening => panic!("the held open returned"),
                () = tokio::time::sleep(std::time::Duration::from_millis(5)) => {
                    if inplace_open::in_flight(&target) {
                        break;
                    }
                }
            }
        }
        // Ctrl-C: the download is dropped, its open still held.
        drop(opening);
        let warning = std::time::Duration::from_millis(10);
        let mut settling = Box::pin(settle_inplace_opens_warning_after(&target, warning));
        tokio::select! {
            () = &mut settling => panic!("the settle returned before the open"),
            () = tokio::time::sleep(warning * 10) => {}
        }
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"the user's file",
            "past the warning the open has still not landed"
        );
        drop(held);
        settling.await;
        assert!(!inplace_open::in_flight(&target));
        assert_eq!(
            std::fs::metadata(&target).unwrap().len(),
            0,
            "the open landed before the settle returned"
        );
    }

    /// A download dropped while its temporary is being created: the work that
    /// creates it goes on, and removes it, so the name is free for the next
    /// download, also where locks tell no stale file from a live one.
    #[tokio::test]
    async fn a_writer_dropped_while_its_temp_is_created_leaves_none() {
        for resumable in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("file.bin");
            std::fs::write(&target, b"the user's file").unwrap();
            let path = target.to_string_lossy().into_owned();
            let temp = AtomicFile::temp_path_for(&target);
            let held = inplace_open::delay::hold(&temp);
            let new = || async {
                if resumable {
                    ResumableFile::fresh_at(target.clone(), false)
                        .await
                        .map(drop)
                } else {
                    AtomicFile::new_in(&path, false).await.map(drop)
                }
            };
            {
                let mut creating = Box::pin(new());
                while !temp.exists() {
                    tokio::select! {
                        _ = &mut creating => panic!("setup: the held creation returned"),
                        () = tokio::time::sleep(std::time::Duration::from_millis(5)) => {}
                    }
                }
            }
            assert!(temp.exists(), "setup: dropped once the file existed");
            drop(held);
            let gone = async {
                while temp.exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(10), gone)
                .await
                .unwrap_or_else(|_| panic!("the temporary stays, resumable: {resumable}"));
            assert_eq!(std::fs::read(&target).unwrap(), b"the user's file");
            new().await.expect("the next download is refused");
        }
    }

    /// A download dropped while its temporary is made removes its own only, not
    /// the one another computer on the same disk has put there. The record of
    /// an earlier part goes in any case (CodeRabbit 5051091369 on #1789): kept
    /// where the disk changes the number of a file, it vouched for the bytes of
    /// the download that starts now.
    #[test]
    fn a_new_temporary_drops_the_earlier_record_and_leaves_another_computers_file() {
        use crate::file_identity::{VolumeIs, NEW_FILE_ID_HERE, NO_FILE_ID_HERE};
        for (case, replaced, volume) in [
            ("its own", false, None),
            ("replaced", true, None),
            ("no file ids", false, Some(&NO_FILE_ID_HERE)),
            ("replaced, no file ids", true, Some(&NO_FILE_ID_HERE)),
            ("new file ids", false, Some(&NEW_FILE_ID_HERE)),
            ("replaced, new file ids", true, Some(&NEW_FILE_ID_HERE)),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let temp = dir.path().join("file.bin.aerotmp");
            let record = dir.path().join("file.bin.aerosrctmp");
            let cancelled = NewTemp {
                claim: Some(temp_claim::create_fresh(&temp).unwrap()),
                temp: temp.clone(),
                _working: None,
            };
            std::fs::write(&record, "a record").unwrap();
            if replaced {
                std::fs::rename(&temp, dir.path().join("moved")).unwrap();
                std::fs::write(&temp, "newer").unwrap();
            }
            let _volume = volume.map(VolumeIs::new);
            cancelled.remove_record(&record).unwrap();
            assert!(!record.exists(), "{case}: the record stays");
            drop(cancelled);
            assert_eq!(temp.exists(), replaced, "{case}: the temporary");
        }
    }

    /// The same finding: with the earlier record still there, no download
    /// starts. A folder at its name is one that no removal of a file takes.
    #[tokio::test]
    async fn a_download_is_refused_while_an_earlier_record_cannot_be_removed() {
        for resumable in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("file.bin");
            let record = part_record_path_for(&target);
            std::fs::create_dir(&record).unwrap();
            let started = if resumable {
                ResumableFile::fresh_at(target.clone(), false)
                    .await
                    .map(drop)
            } else {
                AtomicFile::new_in(target.to_str().unwrap(), false)
                    .await
                    .map(drop)
            };
            let refused = started.expect_err("it writes next to a record of other bytes");
            assert!(refused.to_string().contains("earlier"), "{refused}");
            let temp = AtomicFile::temp_path_for(&target);
            assert!(!temp.exists(), "resumable: {resumable}: a temporary stays");
        }
    }

    /// A record's name can be too long for a disk that takes the one of its
    /// part (eCryptfs, about 143 bytes): there is no record then, and that
    /// refused every download of the file.
    #[tokio::test]
    async fn a_record_whose_name_the_disk_does_not_take_refuses_no_download() {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("file.bin.aerotmp");
        let record = dir.path().join("a".repeat(300));
        let refused = std::fs::remove_file(&record).unwrap_err().kind();
        assert_eq!(refused, std::io::ErrorKind::InvalidFilename, "setup");
        let new = NewTemp {
            claim: Some(temp_claim::create_fresh(&temp).unwrap()),
            temp,
            _working: None,
        };
        new.remove_record(&record).expect("a new download");
        forget_part_record(&record).await.expect("a part given up");
    }

    /// CodeRabbit 5051091373 on #1789: a retry found the temporary of a
    /// download cancelled while it was made, took it for an interrupted part,
    /// and lost it when the cancelled work removed it. The retry waits for the
    /// end of that work, where locks are used and where they are not.
    #[tokio::test]
    async fn a_retry_waits_for_a_cancelled_creation_and_publishes() {
        for locks in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let _no_locks = (!locks).then(|| temp_claim::NoLocksUnder::new(dir.path()));
            let target = dir.path().join("file.bin");
            let path = target.to_str().unwrap();
            let temp = AtomicFile::temp_path_for(&target);
            let held = inplace_open::delay::hold(&temp);
            {
                let mut creating = Box::pin(AtomicFile::new_in(path, false));
                while !temp.exists() {
                    tokio::select! {
                        _ = &mut creating => panic!("setup: the held creation returned"),
                        () = tokio::time::sleep(std::time::Duration::from_millis(5)) => {}
                    }
                }
            }
            let mut retry = Box::pin(ResumableFile::open_resume_in(path, false));
            tokio::select! {
                opened = &mut retry => panic!(
                    "locks: {locks}: it did not wait: {:?}",
                    opened.map(|file| file.offset())
                ),
                () = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
            }
            drop(held);
            let mut file = retry.await.expect("the retry is refused");
            assert_eq!(file.offset(), 0, "locks: {locks}: a part of nothing");
            file.write_all(b"whole").await.unwrap();
            file.commit().await.expect("the retry lost its temporary");
            assert_eq!(std::fs::read(&target).unwrap(), b"whole");
        }
    }

    /// A file saved while a finished download is flushed and closed stays: the
    /// question comes with the rename, not before those steps. The part goes with
    /// its record, and a retry is refused too.
    #[tokio::test]
    async fn a_file_saved_while_a_download_is_finalized_stays() {
        use super::super::seen_local::{expect, was_refused, SeenLocal, CHANGED};
        for resumable in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("file.bin");
            std::fs::write(&target, b"compared").unwrap();
            let path = target.to_str().unwrap();
            let _seen = expect(&target, SeenLocal::now(&target));
            let held = inplace_open::delay::hold(&target);
            let mut commit: futures_util::future::BoxFuture<'_, std::io::Result<()>> = if resumable
            {
                let mut file = ResumableFile::fresh_at(target.clone(), false)
                    .await
                    .unwrap();
                file.write_all(b"downloaded").await.unwrap();
                Box::pin(file.commit())
            } else {
                let mut file = AtomicFile::new_in(path, false).await.unwrap();
                file.write_all(b"downloaded").await.unwrap();
                Box::pin(file.commit())
            };
            while !held.is_waited_for() {
                tokio::select! {
                    _ = &mut commit => panic!("setup: the held commit returned"),
                    () = tokio::time::sleep(std::time::Duration::from_millis(5)) => {}
                }
            }
            std::fs::write(&target, b"saved by the user").unwrap();
            drop(held);
            let kept = commit.await.expect_err("the saved file was replaced");
            assert!(kept.to_string().contains(CHANGED), "{kept}");
            assert!(was_refused(&target));
            assert_eq!(std::fs::read(&target).unwrap(), b"saved by the user");
            let left = std::fs::read_dir(dir.path()).unwrap().count();
            assert_eq!(left, 1, "resumable: {resumable}: a temporary was left");
            write_whole(path, b"downloaded")
                .await
                .expect_err("the retry replaced the saved file");
        }
    }

    /// CodeRabbit 5059047253 on #1795: a download dropped while its rename waits
    /// for its turn still runs that rename, and it still keeps a file saved since
    /// the comparison. With nothing saved the file is replaced as before.
    #[tokio::test]
    async fn a_file_saved_while_a_dropped_download_is_finalized_stays() {
        use super::super::seen_local::{expect, is_expected, publish_off_runtime, SeenLocal};
        type Ending = futures_util::future::BoxFuture<'static, ()>;
        for (way, saved) in (0..4).flat_map(|way| [(way, true), (way, false)]) {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("file.bin");
            std::fs::write(&target, b"compared").unwrap();
            let path = target.to_str().unwrap().to_string();
            let seen = expect(&target, SeenLocal::now(&target));
            let held = inplace_open::delay::hold(&target);
            let mut download: Ending = match way {
                0 => {
                    let mut file = AtomicFile::new_in(&path, false).await.unwrap();
                    file.write_all(b"downloaded").await.unwrap();
                    Box::pin(async move { drop((file.commit().await, seen)) })
                }
                1 => {
                    let mut file = ResumableFile::fresh_at(target.clone(), false)
                        .await
                        .unwrap();
                    file.write_all(b"downloaded").await.unwrap();
                    Box::pin(async move { drop((file.commit().await, seen)) })
                }
                2 => {
                    let staged = dir.path().join("staged");
                    std::fs::write(&staged, b"downloaded").unwrap();
                    let to = target.clone();
                    Box::pin(async move { drop((publish_off_runtime(&staged, &to).await, seen)) })
                }
                _ => {
                    let temp = super::super::multi_thread::temp_for_tests(&target, b"downloaded");
                    let to = target.clone();
                    Box::pin(async move { drop((temp.publish(&to).await, seen)) })
                }
            };
            while !held.is_waited_for() {
                tokio::select! {
                    () = &mut download => panic!("setup: the held download returned"),
                    () = tokio::time::sleep(std::time::Duration::from_millis(5)) => {}
                }
            }
            drop(download);
            if saved {
                std::fs::write(&target, b"saved by the user").unwrap();
            }
            drop(held);
            let settled = || {
                let bytes = std::fs::read(&target).unwrap();
                let left = std::fs::read_dir(dir.path()).unwrap().count();
                // The refused staged file is its caller's to remove, and the
                // caller is gone.
                let beside = usize::from(way == 2 && saved);
                (bytes == b"downloaded" || saved) && left == 1 + beside
            };
            // The statement goes with the publication that relies on it, and not
            // before: CodeRabbit 5059796768 on #1795, the saved file beside the
            // staged one looked settled while the rename was still to run.
            for _ in 0..2000 {
                if !is_expected(&target) && settled() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            assert!(!is_expected(&target), "way {way}: it still runs");
            assert!(settled(), "way {way}, saved: {saved}: something was left");
            let kept: &[u8] = if saved {
                b"saved by the user"
            } else {
                b"downloaded"
            };
            assert_eq!(std::fs::read(&target).unwrap(), kept, "way {way}");
        }
    }

    /// CodeRabbit 5052569108 on #1789: the rename of a commit dropped while it
    /// waited to run published the temporary a retry was writing by then.
    #[tokio::test]
    async fn a_dropped_commit_never_publishes_what_a_retry_is_writing() {
        for locks in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let _no_locks = (!locks).then(|| temp_claim::NoLocksUnder::new(dir.path()));
            let target = dir.path().join("file.bin");
            std::fs::write(&target, b"the user's file").unwrap();
            let path = target.to_str().unwrap();
            let temp = AtomicFile::temp_path_for(&target);
            let mut first = AtomicFile::new_in(path, false).await.unwrap();
            first.write_all(b"whole").await.unwrap();
            let held = inplace_open::delay::hold(&target);
            {
                let mut commit = Box::pin(first.commit());
                while !held.is_waited_for() {
                    tokio::select! {
                        _ = &mut commit => panic!("setup: the held commit returned"),
                        () = tokio::time::sleep(std::time::Duration::from_millis(5)) => {}
                    }
                }
            }
            let mut retry = Box::pin(async {
                let mut file = AtomicFile::new_in(path, false).await?;
                file.write_all(b"half").await?;
                file.file_mut().flush().await?;
                Ok::<_, std::io::Error>(file)
            });
            let wait = std::time::Duration::from_millis(200);
            let early = tokio::time::timeout(wait, &mut retry).await;
            assert_eq!(std::fs::read(&target).unwrap(), b"the user's file");
            drop(held);
            let second = match early {
                Err(_) => retry.await,
                Ok(second) => {
                    // The rename that is still to run takes its temporary.
                    while temp.exists() {
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                    second
                }
            };
            assert_eq!(
                String::from_utf8_lossy(&std::fs::read(&target).unwrap()),
                "whole",
                "locks: {locks}: the file of a retry was published half written"
            );
            let mut second = second.expect("the retry is refused");
            second.write_all(b" and the rest").await.unwrap();
            second.commit().await.expect("the retry lost its temporary");
            assert_eq!(std::fs::read(&target).unwrap(), b"half and the rest");
        }
    }

    #[tokio::test]
    async fn equal_versions_of_different_sources_never_share_a_part() {
        let version = version(10, None, Some("2026-10-19 10:00:00"));
        let original = ResumeSource::new("sftp", "host:22", "Alice", "/a");
        for other in [
            ResumeSource::new("sftp", "host:22", "Alice", "/b"),
            ResumeSource::new("sftp", "other:22", "Alice", "/a"),
            ResumeSource::new("sftp", "host:23", "Alice", "/a"),
            ResumeSource::new("sftp", "host:22", "Bob", "/a"),
        ] {
            for bytes in [&b"AAAA"[..], &b"AAAAAAAAAA"[..]] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("target");
                let path = path.to_str().unwrap();
                std::fs::write(path, b"old destination").unwrap();
                let mut part = ResumableFile::open_for_source(path, &version, &original, false)
                    .await
                    .unwrap();
                part.write_all(bytes).await.unwrap();
                part.file_mut().flush().await.unwrap();
                drop(part);
                let same = ResumableFile::open_for_source(path, &version, &original, false)
                    .await
                    .unwrap();
                assert_eq!(same.offset(), bytes.len() as u64);
                drop(same);
                let mut fresh = ResumableFile::open_for_source(path, &version, &other, false)
                    .await
                    .unwrap();
                assert_eq!(fresh.offset(), 0);
                assert_eq!(std::fs::read(path).unwrap(), b"old destination");
                fresh.write_all(b"BBBBBBBBBB").await.unwrap();
                fresh.commit().await.unwrap();
                assert_eq!(std::fs::read(path).unwrap(), b"BBBBBBBBBB");
            }
        }
    }

    #[tokio::test]
    async fn legacy_resume_records_restart_without_losing_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let path = target.to_str().unwrap();
        let version = version(10, Some("same-tag"), None);
        let source = ResumeSource::new("sftp", "host:22", "user", "/file");
        for format in [1, PART_RECORD_FORMAT] {
            std::fs::write(path, b"old destination").unwrap();
            std::fs::write(AtomicFile::temp_path_for(&target), b"AAAAAAAAAA").unwrap();
            let record = PartRecord {
                format,
                source: version.clone(),
                provenance: None,
            };
            std::fs::write(
                part_record_path_for(&target),
                serde_json::to_vec(&record).unwrap(),
            )
            .unwrap();
            let fresh = ResumableFile::open_for_source(path, &version, &source, false)
                .await
                .unwrap();
            assert_eq!(fresh.offset(), 0);
            assert_eq!(std::fs::read(path).unwrap(), b"old destination");
            fresh.discard().await.unwrap();
        }
    }

    #[test]
    fn local_classifier_recognizes_serial_and_readahead_sidecars() {
        assert!(is_download_temp_path("file.bin.aerotmp"));
        assert!(is_download_temp_path("file.bin.aeroardtmp"));
        assert!(is_download_temp_path("file.bin.aerosegtmp"));
        assert!(!is_download_temp_path("file.bin"));
        assert!(!is_download_temp_path("file.bin.aerardtmp"));
    }

    /// Verification of round 3 of #951: two downloads to one local path. The
    /// second must not take the first's `.aerotmp`: that let the first's
    /// commit publish the second's half-written file as complete. It fails
    /// while the first lives, and goes ahead once the first is gone.
    #[tokio::test]
    async fn a_live_writers_temporary_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        let path = path.to_str().unwrap();
        let first = AtomicFile::new(path).await.expect("the first writer");
        let second = AtomicFile::new(path).await;
        assert_eq!(
            second.err().map(|e| e.kind()),
            Some(std::io::ErrorKind::AlreadyExists),
            "a live writer's temporary was taken"
        );
        drop(first);
        let mut third = AtomicFile::new(path)
            .await
            .expect("once the first writer is gone");
        third.write_all(b"new").await.unwrap();
        third.commit().await.unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"new");
    }

    /// Follow-up of #1279: a resumable writer dropped with its part ended its
    /// claim by the close alone, and a child another thread spawned meanwhile,
    /// which holds a copy of every descriptor until it execs, kept it held: the
    /// next download of the file, a retry for one, was refused as another
    /// download writing the part. The copy kept open here is that child's.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_dropped_writers_part_is_resumed_while_a_copy_of_its_descriptor_is_open() {
        use std::os::fd::AsFd;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        let path = path.to_str().unwrap();
        let mut part = ResumableFile::open_in(path, false).await.unwrap();
        part.write_all(b"first").await.unwrap();
        part.file_mut().flush().await.unwrap();
        let inherited = part.file_mut().as_fd().try_clone_to_owned().unwrap();
        drop(part);
        let resumed = ResumableFile::open_in(path, false)
            .await
            .expect("the dropped writer's claim was still held");
        assert_eq!(resumed.offset(), 5);
        drop(inherited);
    }

    /// The other side: tokio answers a write once a blocking thread has it,
    /// and that thread holds the file until the write is done. A writer
    /// dropped meanwhile keeps its claim until then; released at the drop, it
    /// let another download take the part while the write still went into it.
    /// A FIFO nobody reads holds the write in flight for as long as needed.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_writer_dropped_with_a_write_in_flight_keeps_its_claim_until_the_write_lands() {
        use std::io::Read;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("pipe");
        let name = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` is a NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        // Opened to read too, so the open does not wait for a reader.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pipe)
            .unwrap();
        file.try_lock().unwrap();
        let mut writer = ClaimedWriter {
            file: Some(fs::File::from_std(file)),
            locked: true,
            reserved: None,
        };
        // Far more than the pipe holds: the write blocks until it is read.
        let sent = writer.write(&vec![0u8; 1 << 20]).await.unwrap();
        drop(writer);
        let mut probe = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&pipe)
            .unwrap();
        let held_while_writing = matches!(probe.try_lock(), Err(std::fs::TryLockError::WouldBlock));
        // Drained before any assertion: a write left blocked would hang the
        // runtime's shutdown instead of failing the test.
        let mut read = 0;
        let mut buf = vec![0u8; 64 * 1024];
        let mut released = false;
        for _ in 0..10_000 {
            if let Ok(n) = probe.read(&mut buf) {
                read += n;
            }
            if read >= sent && probe.try_lock().is_ok() {
                released = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert!(
            held_while_writing,
            "the claim ended while a write was still going into the file"
        );
        assert!(
            released,
            "the claim outlived the write ({read} of {sent} read)"
        );
    }

    /// Review of round 2 of #951: a `.aerotmp` left by a download that was
    /// killed, or dropped while its create was on its way, made every later
    /// atomic download of the file fail until it was removed by hand. Nothing
    /// holds its lock: it is stale, and replaced.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_atomic_download_replaces_a_stale_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        let temp = dir.path().join("f.bin.aerotmp");
        std::fs::write(&temp, b"stale").unwrap();
        let mut file = AtomicFile::new(path.to_str().unwrap())
            .await
            .expect("a stale temporary must not block the download");
        file.write_all(b"new").await.unwrap();
        file.commit().await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert!(!temp.exists());
    }

    /// Review of 04b35bac (#951): a resume opened the `.aerotmp` a live
    /// download was still writing and appended to it, and its commit then
    /// published the first writer's half, followed by its own bytes, as the
    /// complete file. The resume is refused while the first writer lives, and
    /// the first publishes what it wrote, whole.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_resume_does_not_publish_a_live_writers_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        let path = path.to_str().unwrap();
        let mut first = AtomicFile::new(path).await.expect("the first writer");
        first.write_all(b"first half").await.unwrap();
        let resumed = ResumableFile::open_in(path, false).await;
        assert_eq!(
            resumed.err().map(|e| e.kind()),
            Some(std::io::ErrorKind::AlreadyExists),
            "a resume took a live writer's temporary"
        );
        first.write_all(b", second half").await.unwrap();
        first.commit().await.unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"first half, second half");
    }

    /// Verification of round 4 of #951 (F2): the writers of `.aerotmp` that
    /// took no lock looked stale, and an atomic download removed a resumable
    /// download's part while it was being written. Every writer claims it.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_resumable_part_being_written_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        let path = path.to_str().unwrap();
        let mut part = ResumableFile::open_in(path, false).await.unwrap();
        part.write_all(b"first part").await.unwrap();
        assert_eq!(
            AtomicFile::new(path).await.err().map(|e| e.kind()),
            Some(std::io::ErrorKind::AlreadyExists),
            "a live part was taken"
        );
        // tokio hands a write to a blocking thread: without a flush the drop
        // can come before the bytes reach the file, and the read below then
        // sees an empty part (seen on a loaded CI runner).
        part.file_mut().flush().await.unwrap();
        drop(part);
        assert_eq!(
            std::fs::read(dir.path().join("f.bin.aerotmp")).unwrap(),
            b"first part"
        );
    }

    /// F2 with the delta writer, which keeps its own copy of the rules: it
    /// truncated a temporary another download was still writing, and an
    /// atomic download removed the delta writer's.
    #[cfg(all(target_os = "linux", feature = "aerorsync"))]
    #[tokio::test]
    async fn the_delta_writer_and_an_atomic_download_leave_each_other_alone() {
        use crate::aerorsync::streaming_writer::StreamingAtomicWriter;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        let atomic = AtomicFile::new(path.to_str().unwrap()).await.unwrap();
        assert_eq!(
            StreamingAtomicWriter::new(&path)
                .await
                .err()
                .map(|e| e.kind()),
            Some(std::io::ErrorKind::AlreadyExists),
            "the delta writer truncated a live download's temporary"
        );
        drop(atomic);
        let delta = StreamingAtomicWriter::new(&path).await.unwrap();
        assert_eq!(
            AtomicFile::new(path.to_str().unwrap())
                .await
                .err()
                .map(|e| e.kind()),
            Some(std::io::ErrorKind::AlreadyExists),
            "an atomic download took the delta writer's temporary"
        );
        drop(delta);
    }

    /// Pre-existing Major (verification of round 2 of #951): the segmented
    /// engine pre-sizes its temporary to the whole length, with holes until
    /// every window lands, and named it `.aerotmp`: one left at full size (a
    /// crash, a kill, a second Ctrl-C) was taken for a complete part by the
    /// next resumable download, and published with its holes. It has a name
    /// of its own, which a resumable download never reads.
    #[tokio::test]
    async fn a_segmented_temporary_is_not_a_resumable_part() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        let segmented = crate::providers::multi_thread::segmented_temp_path_for(&path);
        std::fs::File::create(&segmented)
            .unwrap()
            .set_len(4096)
            .unwrap();
        let part = ResumableFile::open_in(path.to_str().unwrap(), false)
            .await
            .unwrap();
        assert_eq!(
            part.offset(),
            0,
            "the engine's temporary was taken for a part"
        );
        assert!(is_download_temp_path(&segmented.to_string_lossy()));
    }

    /// An in-place download over a file the user already has: that file is
    /// the destination, not a part of this download. It was taken for one: a
    /// file as long as the remote one was reported complete with its old
    /// content, and a shorter one had the remote's tail appended to it.
    #[tokio::test]
    async fn an_inplace_download_starts_over_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        std::fs::write(&path, b"old content").unwrap();
        let path = path.to_str().unwrap();
        let mut file = ResumableFile::open_in(path, true).await.unwrap();
        assert_eq!(file.offset(), 0, "the user's file was taken for a part");
        file.write_all(b"new").await.unwrap();
        file.commit().await.unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"new");
    }

    /// An explicit resume in place goes on from the destination: the caller
    /// asked for it, and measured the part there.
    #[tokio::test]
    async fn an_inplace_resume_goes_on_from_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        std::fs::write(&path, b"first part").unwrap();
        let path = path.to_str().unwrap();
        let mut file = ResumableFile::open_resume_in(path, true).await.unwrap();
        assert_eq!(file.offset(), 10);
        file.write_all(b", the rest").await.unwrap();
        file.commit().await.unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"first part, the rest");
    }

    /// Out of place, a plain download still goes on from its own `.aerotmp`,
    /// and leaves a file already at the destination alone until it commits.
    #[tokio::test]
    async fn a_plain_download_goes_on_from_its_own_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        std::fs::write(&path, b"old content").unwrap();
        std::fs::write(dir.path().join("f.bin.aerotmp"), b"first part").unwrap();
        let path = path.to_str().unwrap();
        let mut file = ResumableFile::open_in(path, false).await.unwrap();
        assert_eq!(file.offset(), 10);
        file.write_all(b", the rest").await.unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"old content");
        file.commit().await.unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"first part, the rest");
    }

    /// A local name that fits the file system but leaves no room for the
    /// temporary's suffix failed on every attempt (4.2.1 only made the error
    /// clear): the stress test of the Proton Drive client lost a 244-byte
    /// name so. Its temporaries are cut to fit, and its download writes,
    /// resumes from its part against that part's record, and publishes.
    #[tokio::test]
    async fn a_name_with_no_room_for_the_suffix_downloads_and_resumes() {
        // 244 bytes ("ä" is two), and 250: both fit NAME_MAX (255), neither
        // with ".aerosegtmp" after it.
        for name in [format!("{}.txt", "ä".repeat(120)), "n".repeat(250)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(&name);
            let path = path.to_str().unwrap();

            let mut file = AtomicFile::new(path).await.expect("atomic temporary");
            file.write_all(b"atomic").await.unwrap();
            file.commit().await.unwrap();
            assert_eq!(std::fs::read(path).unwrap(), b"atomic");

            let v1 = version(100, Some("\"v1\""), Some("2026-10-17 10:00:00"));
            leave_part(path, &v1, b"first part").await;
            let mut resumed = ResumableFile::open_for(path, &v1).await.unwrap();
            assert_eq!(resumed.offset(), 10, "{name}: the part was not found again");
            resumed.write_all(b", the rest").await.unwrap();
            resumed.commit().await.unwrap();
            assert_eq!(std::fs::read(path).unwrap(), b"first part, the rest");

            let segmented =
                crate::providers::multi_thread::segmented_temp_path_for(Path::new(path));
            drop(temp_claim::create_fresh(&segmented).expect("segmented temporary"));
            std::fs::remove_file(&segmented).unwrap();
            let readahead = readahead_temp_path_for(Path::new(path));
            std::fs::write(&readahead, b"window").expect("read-ahead temporary");
            std::fs::remove_file(&readahead).unwrap();

            let left: Vec<_> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert_eq!(
                left,
                [std::ffi::OsString::from(&name)],
                "only the file remains"
            );
        }
    }

    /// A version of a remote file, as a provider's stat describes it.
    fn version(size: u64, tag: Option<&str>, modified: Option<&str>) -> RangeSourceFingerprint {
        let mut entry = crate::providers::RemoteEntry::directory(String::new(), String::new());
        entry.is_dir = false;
        entry.size = size;
        entry.modified = modified.map(str::to_string);
        if let Some(tag) = tag {
            entry.metadata.insert("etag".to_string(), tag.to_string());
        }
        RangeSourceFingerprint::of(&entry)
    }

    /// Leave a part of `bytes` behind, started from `source`, as an
    /// interrupted download does.
    async fn leave_part(path: &str, source: &RangeSourceFingerprint, bytes: &[u8]) {
        let provenance = ResumeSource::new("test", "fixture", "account", path);
        let mut part = ResumableFile::open_for_source(path, source, &provenance, false)
            .await
            .unwrap();
        assert_eq!(part.offset(), 0);
        part.write_all(bytes).await.unwrap();
        part.file_mut().flush().await.unwrap();
    }

    /// Waits until the part `leave_part` left at `path` has settled: its
    /// dropped writer holds the claim until then, as the async hand-back
    /// waits for before it takes the part. A test that calls the hand-back
    /// itself, on this thread for its seam, waits here first.
    async fn settle_part(path: &Path) {
        let key = part_settlement::key(&AtomicFile::temp_path_for(path))
            .await
            .unwrap();
        part_settlement::wait(&key).await.unwrap();
    }

    /// CodeRabbit review 6432985200 on #1666: a hand-back puts the part at
    /// the target before its record, both under the part's claim. A
    /// measurement that looked in between saw a part with no record and
    /// removed it once the claim was free, with the record the hand-back
    /// had just written: the progress was lost. The removal now reads the
    /// record again while it holds the part, and keeps both when the record
    /// names a version; with no record the part still goes.
    #[tokio::test]
    async fn a_part_handed_back_while_it_is_measured_is_kept() {
        for handed_back in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let v1 = version(100, Some("\"v1\""), None);
            let target = dir.path().join("f.bin");
            leave_part(target.to_str().unwrap(), &v1, &[b'a'; 10]).await;
            settle_part(&target).await;
            let (temp, record) = (
                AtomicFile::temp_path_for(&target),
                part_record_path_for(&target),
            );
            // The hand-back has put the part at its name, not yet its record.
            let bytes = std::fs::read(&record).unwrap();
            std::fs::remove_file(&record).unwrap();
            if handed_back {
                let record = record.clone();
                hand_over_hook::set_before_the_part_removal(move || {
                    create_record(&record, &bytes).unwrap();
                });
            }
            let len = resumable_part_len(&target).await;
            if handed_back {
                assert_eq!(len, 10, "the part handed back is resumed");
                assert!(temp.exists() && record.exists());
            } else {
                assert_eq!(len, 0);
                assert!(!temp.exists(), "a part with no record still goes");
            }
        }
    }

    /// Where the claims take no lock, a hand-over refuses both ways, and a
    /// test of one that goes through checks that instead: `true` then, and
    /// the test ends. A part handed in stays at the target, one handed back
    /// stays in the stage.
    async fn hand_over_refused_here() -> bool {
        let dir = tempfile::tempdir().unwrap();
        if claims_lock_in(dir.path()) {
            return false;
        }
        let v1 = version(100, Some("\"v1\""), None);
        let target = dir.path().join("f.bin");
        let stage = dir.path().join("stage");
        std::fs::create_dir(&stage).unwrap();
        leave_part(target.to_str().unwrap(), &v1, &[b'a'; 10]).await;
        assert!(!hand_over_resumable_part(&target, &stage.join("f.bin"))
            .await
            .unwrap());
        assert_eq!(resumable_part_len(&target).await, 10, "the hand-in left it");
        let back = dir.path().join("g.bin");
        leave_part(stage.join("g.bin").to_str().unwrap(), &v1, &[b'b'; 10]).await;
        assert!(!hand_over_resumable_part(&stage.join("g.bin"), &back)
            .await
            .unwrap());
        assert_eq!(resumable_part_len(&stage.join("g.bin")).await, 10);
        assert!(
            !AtomicFile::temp_path_for(&back).exists(),
            "nothing handed back"
        );
        true
    }

    /// Requested 16 of #1202: a part is gone on from only while the file is
    /// the version it was started from. Replaced in the meantime, at the
    /// length the part already had, the old resume published the old version
    /// without reading a byte; at any other length it appended the new tail.
    #[tokio::test]
    async fn a_part_is_resumed_only_against_the_version_it_was_started_from() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        let path = path.to_str().unwrap();
        let v1 = version(100, Some("\"v1\""), Some("2026-10-15 10:00:00"));
        leave_part(path, &v1, &[b'a'; 40]).await;

        let same = ResumableFile::open_for(path, &v1).await.unwrap();
        assert_eq!(
            same.offset(),
            40,
            "a part of the same version was not resumed"
        );
        drop(same);

        let replaced = version(100, Some("\"v2\""), Some("2026-10-15 10:00:00"));
        let mut fresh = ResumableFile::open_for(path, &replaced).await.unwrap();
        assert_eq!(fresh.offset(), 0, "a part of a replaced file was resumed");
        assert_eq!(fresh.recorded_source(), Some(&replaced));
        fresh.write_all(b"new").await.unwrap();
        fresh.commit().await.unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"new");
        assert!(
            !part_record_path_for(Path::new(path)).exists(),
            "the record outlived its part"
        );
    }

    /// The other doors of the same check: a part with no record, a part of a
    /// file that changed only its time, and a part longer than the file.
    #[tokio::test]
    async fn a_part_without_a_matching_record_starts_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        let path = path.to_str().unwrap();
        let v1 = version(100, None, Some("2026-10-15 10:00:00"));

        std::fs::write(format!("{path}.aerotmp"), [b'a'; 40]).unwrap();
        let unrecorded = ResumableFile::open_for(path, &v1).await.unwrap();
        assert_eq!(unrecorded.offset(), 0, "a part with no record was resumed");
        drop(unrecorded);

        leave_part(path, &v1, &[b'a'; 40]).await;
        let touched = version(100, None, Some("2026-10-15 10:00:01"));
        let part = ResumableFile::open_for(path, &touched).await.unwrap();
        assert_eq!(
            part.offset(),
            0,
            "a part of a file rewritten in place was resumed"
        );
        drop(part);

        leave_part(path, &touched, &[b'a'; 40]).await;
        let shrunk = version(30, None, Some("2026-10-15 10:00:01"));
        let part = ResumableFile::open_for(path, &shrunk).await.unwrap();
        assert_eq!(part.offset(), 0, "a part longer than the file was resumed");
    }

    /// Size alone names no version: a part recorded with nothing else would
    /// accept any replacement of the same length, so none is recorded and
    /// the part is not resumed.
    #[tokio::test]
    async fn a_source_that_names_no_version_leaves_no_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        let path = path.to_str().unwrap();
        let sized_only = version(100, None, None);
        leave_part(path, &sized_only, &[b'a'; 40]).await;
        assert!(!part_record_path_for(Path::new(path)).exists());
        let part = ResumableFile::open_for(path, &sized_only).await.unwrap();
        assert_eq!(part.offset(), 0);
    }

    /// CodeRabbit CLI on #1666: a recorded part handed to another final
    /// path is measured there and gone from where it was; one with no
    /// record, or a destination that already has a part, moves nothing.
    #[tokio::test]
    async fn a_recorded_part_can_be_handed_to_another_download() {
        if hand_over_refused_here().await {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("f.bin");
        let stage = dir.path().join("stage");
        std::fs::create_dir(&stage).unwrap();
        let to = stage.join("f.bin");
        let v1 = version(100, Some("\"v1\""), None);
        leave_part(from.to_str().unwrap(), &v1, &[b'a'; 40]).await;
        assert!(hand_over_resumable_part(&from, &to).await.unwrap());
        assert_eq!(resumable_part_len(&to).await, 40);
        assert_eq!(resumable_part_len(&from).await, 0);
        assert!(hand_over_resumable_part(&to, &from).await.unwrap());
        assert_eq!(resumable_part_len(&from).await, 40);

        std::fs::write(stage.join("f.bin.aerotmp"), b"other").unwrap();
        assert!(!hand_over_resumable_part(&from, &to).await.unwrap());
        assert_eq!(resumable_part_len(&from).await, 40);

        let bare = dir.path().join("g.bin");
        std::fs::write(dir.path().join("g.bin.aerotmp"), [b'b'; 8]).unwrap();
        assert!(!hand_over_resumable_part(&bare, &stage.join("g.bin"))
            .await
            .unwrap());
        assert!(dir.path().join("g.bin.aerotmp").exists());
    }

    /// CodeRabbit review 6432505740 on #1666: a record created at the
    /// destination whose write then failed (a full disk) stayed there, empty
    /// or short, and every later hand-over at that name refused on it, so
    /// the download restarted from zero each time. The record this hand-over
    /// made is removed, under the claim, and the pair stays whole where it
    /// was; once the write works, the hand-over goes through.
    #[tokio::test]
    async fn a_record_whose_write_fails_is_removed_and_a_later_hand_back_succeeds() {
        if hand_over_refused_here().await {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("stage").join("f.bin");
        std::fs::create_dir(from.parent().unwrap()).unwrap();
        let to = dir.path().join("f.bin");
        let v1 = version(100, Some("\"v1\""), None);
        leave_part(from.to_str().unwrap(), &v1, &[b'a'; 40]).await;
        settle_part(&from).await;
        hand_over_hook::fail_the_next_record_write();
        assert!(hand_over_resumable_part_now(&from, &to).is_err());
        assert!(
            !part_record_path_for(&to).exists(),
            "no record left at the destination"
        );
        assert!(
            !AtomicFile::temp_path_for(&to).exists(),
            "no part left at the destination"
        );
        assert_eq!(
            resumable_part_len(&from).await,
            40,
            "the pair is whole where it was"
        );
        assert!(hand_over_resumable_part_now(&from, &to).unwrap());
        assert_eq!(resumable_part_len(&to).await, 40);
        assert_eq!(resumable_part_len(&from).await, 0);
    }

    /// CodeRabbit on #1666 (review 6431368305): a download, or another
    /// hand-back, that takes the destination's part or record after the
    /// hand-back checked them keeps it. The hand-back refuses, leaves no name
    /// of its own there, and keeps its part and record where they were. The
    /// competitor comes in through the seam between the check and the links,
    /// so the window is hit every run; once with both names, once with the
    /// part alone, its record yet to come.
    #[tokio::test]
    async fn a_hand_back_never_replaces_what_a_writer_took_after_the_check() {
        for with_record in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let from = dir.path().join("stage").join("f.bin");
            std::fs::create_dir(from.parent().unwrap()).unwrap();
            let to = dir.path().join("f.bin");
            let v1 = version(100, Some("\"v1\""), None);
            leave_part(from.to_str().unwrap(), &v1, &[b'a'; 40]).await;
            settle_part(&from).await;
            let (temp_to, record_to) = (AtomicFile::temp_path_for(&to), part_record_path_for(&to));
            {
                let (temp_to, record_to) = (temp_to.clone(), record_to.clone());
                hand_over_hook::set(move || {
                    std::fs::write(&temp_to, b"the live writer's part").unwrap();
                    if with_record {
                        std::fs::write(&record_to, b"the live writer's record").unwrap();
                    }
                });
            }
            assert!(
                !hand_over_resumable_part_now(&from, &to).unwrap(),
                "with_record {with_record}: the hand-back refuses"
            );
            assert_eq!(std::fs::read(&temp_to).unwrap(), b"the live writer's part");
            if with_record {
                assert_eq!(
                    std::fs::read(&record_to).unwrap(),
                    b"the live writer's record"
                );
            } else {
                assert!(!record_to.exists(), "the hand-back took its record back");
            }
            assert_eq!(
                std::fs::read(AtomicFile::temp_path_for(&from)).unwrap(),
                [b'a'; 40],
                "with_record {with_record}: the stage keeps its part"
            );
            assert!(part_record_path_for(&from).is_file());
        }
    }

    /// A filesystem without hard links (FAT, exFAT, the gvfs mounts of
    /// phones) takes each name with the rename that refuses an existing
    /// name: the part and its record go across whole, a writer that took a
    /// name after the check keeps it and the stage keeps its pair, and where
    /// neither step exists nothing moves and the hand-back says why.
    #[tokio::test]
    async fn a_hand_back_without_hard_links_moves_the_pair_without_replacing() {
        if hand_over_refused_here().await {
            return;
        }
        struct NoLinks;
        impl Drop for NoLinks {
            fn drop(&mut self) {
                hand_over_hook::set_no_hard_links(false);
                #[cfg(not(windows))]
                crate::NEITHER_NO_REPLACE_NOR_LINK.with(|neither| neither.set(false));
            }
        }
        let _restore = NoLinks;
        hand_over_hook::set_no_hard_links(true);
        let v1 = version(100, Some("\"v1\""), None);
        let staged = |dir: &tempfile::TempDir| {
            let from = dir.path().join("stage").join("f.bin");
            std::fs::create_dir(from.parent().unwrap()).unwrap();
            (from, dir.path().join("f.bin"))
        };

        let dir = tempfile::tempdir().unwrap();
        let (from, to) = staged(&dir);
        leave_part(from.to_str().unwrap(), &v1, &[b'a'; 40]).await;
        settle_part(&from).await;
        let record = std::fs::read(part_record_path_for(&from)).unwrap();
        assert!(hand_over_resumable_part_now(&from, &to).unwrap());
        assert_eq!(
            std::fs::read(AtomicFile::temp_path_for(&to)).unwrap(),
            [b'a'; 40]
        );
        assert_eq!(std::fs::read(part_record_path_for(&to)).unwrap(), record);
        assert!(!AtomicFile::temp_path_for(&from).exists());
        assert!(!part_record_path_for(&from).exists());
        assert_eq!(resumable_part_len(&to).await, 40);

        for with_record in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let (from, to) = staged(&dir);
            leave_part(from.to_str().unwrap(), &v1, &[b'a'; 40]).await;
            settle_part(&from).await;
            let record = std::fs::read(part_record_path_for(&from)).unwrap();
            let (temp_to, record_to) = (AtomicFile::temp_path_for(&to), part_record_path_for(&to));
            {
                let (temp_to, record_to) = (temp_to.clone(), record_to.clone());
                hand_over_hook::set(move || {
                    std::fs::write(&temp_to, b"the live writer's part").unwrap();
                    if with_record {
                        std::fs::write(&record_to, b"the live writer's record").unwrap();
                    }
                });
            }
            assert!(
                !hand_over_resumable_part_now(&from, &to).unwrap(),
                "with_record {with_record}: the hand-back refuses"
            );
            assert_eq!(std::fs::read(&temp_to).unwrap(), b"the live writer's part");
            if with_record {
                assert_eq!(
                    std::fs::read(&record_to).unwrap(),
                    b"the live writer's record"
                );
            } else {
                assert!(!record_to.exists(), "the record went back to the stage");
            }
            assert_eq!(
                std::fs::read(AtomicFile::temp_path_for(&from)).unwrap(),
                [b'a'; 40],
                "with_record {with_record}: the stage keeps its part"
            );
            assert_eq!(std::fs::read(part_record_path_for(&from)).unwrap(), record);
        }

        #[cfg(not(windows))]
        {
            crate::NEITHER_NO_REPLACE_NOR_LINK.with(|neither| neither.set(true));
            let dir = tempfile::tempdir().unwrap();
            let (from, to) = staged(&dir);
            leave_part(from.to_str().unwrap(), &v1, &[b'a'; 40]).await;
            settle_part(&from).await;
            let refused = hand_over_resumable_part_now(&from, &to).unwrap_err();
            assert!(crate::is_no_replace_unavailable(&refused), "{refused}");
            assert!(!AtomicFile::temp_path_for(&to).exists());
            assert!(!part_record_path_for(&to).exists());
            assert_eq!(
                std::fs::read(AtomicFile::temp_path_for(&from)).unwrap(),
                [b'a'; 40]
            );
            assert!(part_record_path_for(&from).is_file());
        }
    }

    /// Greptile on #1666: two stages that hand their parts back to the same
    /// target at once. The second hand-back passes its check, then the first
    /// runs whole in that window (through the seam). The target ends with
    /// the first stage's part and the first stage's record, never one with
    /// the other's, and the second stage keeps its own pair to resume from.
    #[tokio::test]
    async fn two_competing_hand_backs_leave_one_whole_pair_at_the_target() {
        if hand_over_refused_here().await {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let stage = |name: &str| {
            let from = dir.path().join(name).join("f.bin");
            std::fs::create_dir(from.parent().unwrap()).unwrap();
            from
        };
        let (first, second) = (stage("first"), stage("second"));
        let to = dir.path().join("f.bin");
        let v1 = version(100, Some("\"v1\""), None);
        let v2 = version(100, Some("\"v2\""), None);
        leave_part(first.to_str().unwrap(), &v1, &[b'a'; 40]).await;
        leave_part(second.to_str().unwrap(), &v2, &[b'b'; 30]).await;
        settle_part(&first).await;
        settle_part(&second).await;
        let first_record = std::fs::read(part_record_path_for(&first)).unwrap();
        let second_record = std::fs::read(part_record_path_for(&second)).unwrap();
        assert_ne!(
            first_record, second_record,
            "the records tell the stages apart"
        );
        {
            let (first, to) = (first.clone(), to.clone());
            hand_over_hook::set(move || {
                assert!(
                    hand_over_resumable_part_now(&first, &to).unwrap(),
                    "the first hand-back goes through in the window"
                );
            });
        }
        assert!(
            !hand_over_resumable_part_now(&second, &to).unwrap(),
            "the second hand-back refuses"
        );
        assert_eq!(
            std::fs::read(AtomicFile::temp_path_for(&to)).unwrap(),
            [b'a'; 40]
        );
        assert_eq!(
            std::fs::read(part_record_path_for(&to)).unwrap(),
            first_record,
            "the record at the target is the part's own"
        );
        assert_eq!(
            std::fs::read(AtomicFile::temp_path_for(&second)).unwrap(),
            [b'b'; 30],
            "the second stage keeps its part"
        );
        assert_eq!(
            std::fs::read(part_record_path_for(&second)).unwrap(),
            second_record,
            "and its record"
        );
        assert_eq!(resumable_part_len(&to).await, 40);
    }

    /// Review of #1666: a writer that comes once the part has its name at the
    /// target, before its record. The old hand-back took the record first
    /// and, finding the part's name taken, took back by name what was at the
    /// record's: by then a download could have put its own record there, and
    /// the stage went on with its bytes under that record. Now the part goes
    /// first and its claim holds the target: a download that keeps to the
    /// claims can neither start there nor remove the part. One that ignores
    /// them and writes a record there keeps it, the hand-back refuses and
    /// leaves no part of its own beside it, and the stage keeps its pair, or,
    /// when a move vacated its name and a new download took it, leaves that
    /// download's part with no record of the stage. With hard links and
    /// without them.
    #[tokio::test]
    async fn a_hand_back_never_takes_a_record_written_after_its_part() {
        if hand_over_refused_here().await {
            return;
        }
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                hand_over_hook::set_no_hard_links(false);
            }
        }
        let _restore = Restore;
        let v1 = version(100, Some("\"v1\""), None);
        for (no_links, from_taken) in [(false, false), (true, false), (true, true)] {
            hand_over_hook::set_no_hard_links(no_links);
            let label = format!("no_links {no_links}, from_taken {from_taken}");
            let dir = tempfile::tempdir().unwrap();
            let from = dir.path().join("stage").join("f.bin");
            std::fs::create_dir(from.parent().unwrap()).unwrap();
            let to = dir.path().join("f.bin");
            leave_part(from.to_str().unwrap(), &v1, &[b'a'; 40]).await;
            settle_part(&from).await;
            let record = std::fs::read(part_record_path_for(&from)).unwrap();
            let (temp_from, record_from) = (
                AtomicFile::temp_path_for(&from),
                part_record_path_for(&from),
            );
            let (temp_to, record_to) = (AtomicFile::temp_path_for(&to), part_record_path_for(&to));
            {
                let (temp_from, temp_to, record_to) =
                    (temp_from.clone(), temp_to.clone(), record_to.clone());
                hand_over_hook::set_after_the_part(move || {
                    assert!(temp_claim::create_fresh(&temp_to).is_err());
                    assert!(temp_claim::create(&temp_to).is_err());
                    assert!(temp_claim::open_to_append(&temp_to).is_err());
                    assert!(temp_claim::remove_unless_live(&temp_to).is_err());
                    std::fs::write(&record_to, b"the other writer's record").unwrap();
                    if from_taken {
                        std::fs::write(&temp_from, b"a new download's part").unwrap();
                    }
                });
            }
            assert!(
                !hand_over_resumable_part_now(&from, &to).unwrap(),
                "{label}: the hand-back refuses"
            );
            assert_eq!(
                std::fs::read(&record_to).unwrap(),
                b"the other writer's record",
                "{label}: the record at the target stays its writer's"
            );
            assert!(
                !temp_to.exists(),
                "{label}: no part of the stage beside a record not its own"
            );
            if from_taken {
                assert_eq!(std::fs::read(&temp_from).unwrap(), b"a new download's part");
                assert!(
                    !record_from.exists(),
                    "{label}: no record of the stage beside a part not its own"
                );
            } else {
                assert_eq!(std::fs::read(&temp_from).unwrap(), [b'a'; 40], "{label}");
                assert_eq!(std::fs::read(&record_from).unwrap(), record, "{label}");
                assert_eq!(
                    resumable_part_len(&from).await,
                    40,
                    "{label}: the stage resumes from its own pair"
                );
            }
        }
    }

    /// Review of #1666 (outside the diff): a stage dropped while its part
    /// is handed in, its folder gone between the part's link and the
    /// record's write. The record of the target's part had gone before the
    /// part was linked, and came back only when the link at the stage could
    /// be removed: with the folder gone there was none, and the target kept
    /// a part with no record, which the next measurement discarded. The
    /// record now comes back while the target still names the part.
    #[tokio::test]
    async fn a_hand_in_whose_stage_goes_keeps_the_record_of_the_part() {
        if hand_over_refused_here().await {
            return;
        }
        let v1 = version(100, Some("\"v1\""), None);
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("f.bin");
        let stage = dir.path().join("stage");
        std::fs::create_dir(&stage).unwrap();
        let to = stage.join("f.bin");
        leave_part(from.to_str().unwrap(), &v1, &[b'a'; 40]).await;
        settle_part(&from).await;
        let record = std::fs::read(part_record_path_for(&from)).unwrap();
        {
            let stage = stage.clone();
            hand_over_hook::set_after_the_part(move || {
                std::fs::remove_dir_all(&stage).unwrap();
            });
        }
        let handed = hand_over_resumable_part_now(&from, &to);
        assert!(
            !handed.as_ref().is_ok_and(|moved| *moved),
            "the hand-in does not report a part at a stage that is gone: {handed:?}"
        );
        assert!(!stage.exists());
        assert_eq!(
            std::fs::read(AtomicFile::temp_path_for(&from)).unwrap(),
            [b'a'; 40],
            "the target keeps its part"
        );
        assert_eq!(
            std::fs::read(part_record_path_for(&from)).unwrap(),
            record,
            "and its record"
        );
        assert_eq!(
            resumable_part_len(&from).await,
            40,
            "the target still resumes from its part"
        );
    }

    /// Review of #1666 (round 4): a hand-in whose record cannot be written
    /// removes the part's new name, and a stage that went between the check
    /// of that name and its removal made the removal fail (the name was
    /// already gone) and skipped the record's way back, while `from` still
    /// named the part. The way back is now read from the names: the target
    /// keeps its part, its record and its offset.
    #[tokio::test]
    async fn a_hand_in_whose_stage_goes_as_its_part_leaves_keeps_the_record_of_the_part() {
        if hand_over_refused_here().await {
            return;
        }
        let v1 = version(100, Some("\"v1\""), None);
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("f.bin");
        let stage = dir.path().join("stage");
        std::fs::create_dir(&stage).unwrap();
        let to = stage.join("f.bin");
        leave_part(from.to_str().unwrap(), &v1, &[b'a'; 40]).await;
        settle_part(&from).await;
        let record = std::fs::read(part_record_path_for(&from)).unwrap();
        hand_over_hook::fail_the_next_record_write();
        {
            let stage = stage.clone();
            hand_over_hook::set_before_the_new_name_removal(move || {
                std::fs::remove_dir_all(&stage).unwrap();
            });
        }
        let handed = hand_over_resumable_part_now(&from, &to);
        assert!(
            !handed.as_ref().is_ok_and(|moved| *moved),
            "the hand-in does not report a part at a stage that is gone: {handed:?}"
        );
        assert!(!stage.exists(), "the stage went where the test put it");
        assert_eq!(
            std::fs::read(AtomicFile::temp_path_for(&from)).unwrap(),
            [b'a'; 40],
            "the target keeps its part"
        );
        assert_eq!(
            std::fs::read(part_record_path_for(&from)).unwrap(),
            record,
            "and its record"
        );
        assert_eq!(
            resumable_part_len(&from).await,
            40,
            "the target still resumes from its part"
        );
    }

    /// Review of #1666 (round 4 bis): the way back was decided after the
    /// first removal of the new name, so one that failed and left the name,
    /// followed by a second removal that worked, skipped the record's way
    /// back: the target kept its bytes with no record, which the next
    /// measurement drops. It is now decided after the last try: the new
    /// name is gone, and the target keeps its part, its record and its
    /// offset.
    #[tokio::test]
    async fn a_hand_in_whose_first_removal_of_the_new_name_fails_keeps_the_record_of_the_part() {
        if hand_over_refused_here().await {
            return;
        }
        let v1 = version(100, Some("\"v1\""), None);
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("f.bin");
        let stage = dir.path().join("stage");
        std::fs::create_dir(&stage).unwrap();
        let to = stage.join("f.bin");
        leave_part(from.to_str().unwrap(), &v1, &[b'a'; 40]).await;
        settle_part(&from).await;
        let record = std::fs::read(part_record_path_for(&from)).unwrap();
        hand_over_hook::fail_the_next_record_write();
        hand_over_hook::fail_the_next_new_name_removal();
        let handed = hand_over_resumable_part_now(&from, &to);
        assert!(
            !handed.as_ref().is_ok_and(|moved| *moved),
            "the hand-in reports no part at the stage: {handed:?}"
        );
        assert!(
            !AtomicFile::temp_path_for(&to).exists(),
            "the new name went at the second try"
        );
        assert_eq!(
            std::fs::read(AtomicFile::temp_path_for(&from)).unwrap(),
            [b'a'; 40],
            "the target keeps its part"
        );
        assert_eq!(
            std::fs::read(part_record_path_for(&from)).unwrap(),
            record,
            "and its record"
        );
        assert_eq!(
            resumable_part_len(&from).await,
            40,
            "the target still resumes from its part"
        );
    }

    /// What owns a stage in the tests below, as `ClassicFallbackStage`
    /// does: it gives the part at `staged` back to `target` when it goes.
    struct OwnedStage {
        staged: PathBuf,
        target: PathBuf,
        dir: Option<tempfile::TempDir>,
    }

    impl Drop for OwnedStage {
        fn drop(&mut self) {
            hand_over_resumable_part_on_close(
                self.staged.clone(),
                self.target.clone(),
                self.dir.take(),
            );
        }
    }

    /// CodeRabbit review 6434452413 on #1666: the handover into a stage ran
    /// on a blocking worker with paths only, while its caller owned the
    /// stage; a caller's future dropped once the part and its record were in
    /// the stage removed the stage with them, and the resumable part was
    /// lost. The stage's owner now goes with the worker and comes back
    /// through a channel, and its `Drop` is the one hand-back. Both moments
    /// a caller can go are made here, deterministically: while the worker
    /// still holds the stage (the worker's send then finds no caller), and
    /// after the worker gave it to the channel (the send succeeded, and the
    /// future is dropped without being polled again). Each time the stage
    /// goes, and the target has its part, the same record, and resumes from
    /// it.
    #[tokio::test]
    async fn a_handover_whose_caller_goes_gives_the_part_back_before_the_stage_goes() {
        if hand_over_refused_here().await {
            return;
        }
        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);
        let wait = std::time::Duration::from_secs(10);
        for after_the_send in [false, true] {
            let v1 = version(100, Some("\"v1\""), None);
            let dir = tempfile::tempdir().unwrap();
            let from = dir.path().join("f.bin");
            leave_part(from.to_str().unwrap(), &v1, &[b'a'; 40]).await;
            settle_part(&from).await;
            let record = std::fs::read(part_record_path_for(&from)).unwrap();
            let folder = tempfile::tempdir_in(dir.path()).unwrap();
            let stage_path = folder.path().to_path_buf();
            let to = stage_path.join("f.bin");
            let stage = OwnedStage {
                staged: to.clone(),
                target: from.clone(),
                dir: Some(folder),
            };
            let (reached, at_the_worker) = std::sync::mpsc::channel::<()>();
            let (go, gate) = std::sync::mpsc::channel::<()>();
            let (sent, send_done) = std::sync::mpsc::channel::<bool>();
            let in_the_stage = part_record_path_for(&to);
            hand_over_hook::set_after_the_worker(&to, move || {
                assert!(
                    in_the_stage.exists(),
                    "the part and its record are in the stage"
                );
                let _ = reached.send(());
                let _ = gate.recv();
            });
            hand_over_hook::set_after_the_send(&to, move |delivered| {
                let _ = sent.send(delivered);
            });
            let mut handover = Box::pin(hand_over_resumable_part_into(&from, &to, stage));
            // Polled by hand until the worker holds the stage.
            let deadline = std::time::Instant::now() + wait;
            while at_the_worker.try_recv().is_err() {
                assert!(
                    std::future::Future::poll(handover.as_mut(), &mut context).is_pending(),
                    "the handover waits at the worker"
                );
                assert!(
                    std::time::Instant::now() < deadline,
                    "the worker is reached"
                );
                tokio::task::yield_now().await;
            }
            if after_the_send {
                go.send(()).unwrap();
                assert!(
                    send_done.recv_timeout(wait).unwrap(),
                    "the worker gave the stage to a caller still there"
                );
                drop(handover);
            } else {
                drop(handover);
                go.send(()).unwrap();
                assert!(
                    !send_done.recv_timeout(wait).unwrap(),
                    "the worker found no caller"
                );
            }
            let deadline = std::time::Instant::now() + wait;
            while stage_path.exists() {
                assert!(std::time::Instant::now() < deadline, "the stage goes");
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            assert_eq!(
                std::fs::read(AtomicFile::temp_path_for(&from)).unwrap(),
                [b'a'; 40],
                "the target has its part back ({after_the_send})"
            );
            assert_eq!(
                std::fs::read(part_record_path_for(&from)).unwrap(),
                record,
                "and its record ({after_the_send})"
            );
            assert_eq!(resumable_part_len(&from).await, 40, "and resumes from it");
        }
    }

    /// Where the claims take no lock (every platform but Linux, and network
    /// shares on Linux), nothing reserves the pair at the target, and the
    /// hand-back moves nothing: the stage keeps its part and its record.
    #[tokio::test]
    async fn a_hand_back_where_the_claims_take_no_lock_moves_nothing() {
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                hand_over_hook::set_locks_unused(false);
            }
        }
        let _restore = Restore;
        hand_over_hook::set_locks_unused(true);
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("stage").join("f.bin");
        std::fs::create_dir(from.parent().unwrap()).unwrap();
        let to = dir.path().join("f.bin");
        let v1 = version(100, Some("\"v1\""), None);
        leave_part(from.to_str().unwrap(), &v1, &[b'a'; 40]).await;
        settle_part(&from).await;
        let record = std::fs::read(part_record_path_for(&from)).unwrap();
        assert!(!hand_over_resumable_part_now(&from, &to).unwrap());
        assert!(!AtomicFile::temp_path_for(&to).exists());
        assert!(!part_record_path_for(&to).exists());
        assert_eq!(
            std::fs::read(AtomicFile::temp_path_for(&from)).unwrap(),
            [b'a'; 40]
        );
        assert_eq!(std::fs::read(part_record_path_for(&from)).unwrap(), record);
    }

    /// Review of #1666: a part with no record at the target is a leftover,
    /// removed by `resumable_part_len` (`remove_temp_unless_live`). Its
    /// record was then removed by name once the part's name was free: a
    /// stage that handed its part and record back in between lost its
    /// record, and the next measurement discarded its bytes. The record now
    /// goes while the old part is still held at its name, so the pair handed
    /// back in that window stays whole and resumable.
    #[tokio::test]
    async fn a_leftover_removal_never_takes_the_record_of_a_part_handed_back_after_it() {
        if hand_over_refused_here().await {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("f.bin");
        let stage = dir.path().join("stage").join("f.bin");
        std::fs::create_dir(stage.parent().unwrap()).unwrap();
        let v1 = version(100, Some("\"v1\""), None);
        leave_part(stage.to_str().unwrap(), &v1, &[b'b'; 30]).await;
        settle_part(&stage).await;
        let record = std::fs::read(part_record_path_for(&stage)).unwrap();
        let leftover = AtomicFile::temp_path_for(&target);
        std::fs::write(&leftover, b"a leftover with no record").unwrap();
        {
            let (stage, target) = (stage.clone(), target.clone());
            temp_claim::set_after_a_stale_removal(move || {
                assert!(
                    hand_over_resumable_part_now(&stage, &target).unwrap(),
                    "the hand-back goes through once the leftover's name is free"
                );
            });
        }
        remove_temp_unless_live(&leftover).unwrap();
        assert_eq!(std::fs::read(&leftover).unwrap(), [b'b'; 30]);
        assert_eq!(
            std::fs::read(part_record_path_for(&target)).unwrap(),
            record,
            "the record handed back with the part stays"
        );
        assert_eq!(resumable_part_len(&target).await, 30);
    }

    /// CodeRabbit CLI on #1666: a stage that closes right after its download
    /// was abandoned finds the part still claimed while that attempt
    /// settles. The part is handed back once it has settled, the next
    /// measurement of the target waits for it, and the folder goes after.
    #[tokio::test]
    async fn a_part_still_settling_is_handed_back_once_it_settles() {
        if hand_over_refused_here().await {
            return;
        }
        struct RemoveOnDrop(PathBuf);
        impl Drop for RemoveOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join("stage");
        std::fs::create_dir(&stage).unwrap();
        let from = stage.join("f.bin");
        let to = dir.path().join("f.bin");
        let v1 = version(100, Some("\"v1\""), None);
        leave_part(from.to_str().unwrap(), &v1, &[b'a'; 40]).await;
        hand_over_resumable_part_on_close(from, to.clone(), RemoveOnDrop(stage.clone()));
        assert_eq!(resumable_part_len(&to).await, 40);
        assert!(!stage.exists());
    }

    /// The callers that measure a part before asking a provider to go on
    /// from it count only a recorded one. A part with no record may be a
    /// crash leftover of a download that keeps none, or another server's: FTP
    /// wrote the tail at its length into the destination, behind a run of
    /// zeros when the destination was missing. It is removed instead.
    #[tokio::test]
    async fn only_a_recorded_part_is_offered_for_a_resume() {
        let dir = tempfile::tempdir().unwrap();
        let final_path = dir.path().join("f.bin");
        let temp = dir.path().join("f.bin.aerotmp");
        std::fs::write(&temp, [b'a'; 40]).unwrap();
        assert_eq!(resumable_part_len(&final_path).await, 0);
        assert!(!temp.exists(), "a part with no record was kept");

        let v1 = version(100, Some("\"v1\""), None);
        leave_part(final_path.to_str().unwrap(), &v1, &[b'a'; 40]).await;
        assert_eq!(resumable_part_len(&final_path).await, 40);
        assert!(temp.exists());

        remove_temp_unless_live(&temp).unwrap();
        assert!(
            !part_record_path_for(&final_path).exists(),
            "a part removed by name left its record"
        );
    }

    /// A writer that keeps no part (`AtomicFile`) must not leave an earlier
    /// part's record vouching for the bytes it writes, should it be killed.
    /// Linux only: it replaces the stale part only where the locks tell it
    /// from a live writer's; elsewhere it refuses the name and writes nothing.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_writer_that_keeps_no_part_drops_an_earlier_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        let path = path.to_str().unwrap();
        leave_part(path, &version(100, Some("\"v1\""), None), &[b'a'; 40]).await;
        let atomic = AtomicFile::new(path).await.unwrap();
        assert!(!part_record_path_for(Path::new(path)).exists());
        drop(atomic);
    }

    /// A symlink planted at the record's name is replaced, never written
    /// through, and never read as a record.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlink_at_the_record_is_neither_followed_nor_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        let target = dir.path().join("victim");
        std::fs::write(&target, b"untouched").unwrap();
        let record = part_record_path_for(&path);
        std::os::unix::fs::symlink(&target, &record).unwrap();

        let v1 = version(100, Some("\"v1\""), None);
        leave_part(path.to_str().unwrap(), &v1, &[b'a'; 40]).await;
        assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
        assert!(!std::fs::symlink_metadata(&record).unwrap().is_symlink());

        // The record just written reads back; the same bytes behind a
        // symlink do not.
        assert_eq!(
            read_part_record(&record).await.map(|record| record.source),
            Some(v1.clone())
        );
        std::fs::copy(&record, &target).unwrap();
        std::fs::remove_file(&record).unwrap();
        std::os::unix::fs::symlink(&target, &record).unwrap();
        assert!(read_part_record(&record).await.is_none());
    }
}

/// Requested 95: a retry must observe settled local writes, including when
/// cancellation drops the future rather than returning through its error arm.
/// The writers where a temporary takes no lock: macOS, Windows, network disks.
#[cfg(test)]
mod reserved_writer_tests {
    use super::temp_claim::NoLocksUnder;
    use super::*;
    use crate::providers::temp_reservation::hold_as_another_process;

    struct Setup {
        dir: tempfile::TempDir,
        _no_locks: NoLocksUnder,
    }

    impl Setup {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let _no_locks = NoLocksUnder::new(dir.path());
            std::fs::write(dir.path().join("f.bin"), b"the user's file").unwrap();
            Self { dir, _no_locks }
        }

        fn target(&self) -> String {
            let path = self.dir.path().join("f.bin");
            path.to_string_lossy().into_owned()
        }

        fn temp(&self) -> PathBuf {
            AtomicFile::temp_path_for(Path::new(&self.target()))
        }

        async fn atomic(&self) -> std::io::Result<AtomicFile> {
            AtomicFile::new_in(&self.target(), false).await
        }

        async fn fresh(&self) -> std::io::Result<ResumableFile> {
            ResumableFile::open_fresh_in(&self.target(), false).await
        }

        async fn resumed(&self) -> std::io::Result<ResumableFile> {
            ResumableFile::open_in(&self.target(), false).await
        }

        /// What another computer on the same disk does when it takes the
        /// temporary for a leftover.
        fn replaced_from_another_computer(&self) {
            std::fs::rename(self.temp(), self.dir.path().join("gone")).unwrap();
            std::fs::write(self.temp(), b"half of another down").unwrap();
        }

        fn published(&self) -> Vec<u8> {
            std::fs::read(self.target()).unwrap()
        }
    }

    fn refused<T>(opened: std::io::Result<T>) -> bool {
        opened.is_err_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists)
    }

    /// Requested 281 of the 4.3.0 tracker: after a crash every download of the
    /// same file was refused until its temporary was removed by hand.
    #[tokio::test]
    async fn a_download_after_a_crash_replaces_what_the_crash_left() {
        let setup = Setup::new();
        std::fs::write(setup.temp(), b"left by a crash, and longer").unwrap();
        let mut file = setup
            .atomic()
            .await
            .expect("the download after a crash is refused");
        file.write_all(b"new").await.unwrap();
        file.commit().await.unwrap();
        assert_eq!(setup.published(), b"new");
        assert!(!setup.temp().exists());
    }

    /// The other side: the temporary of a download that runs, here or in
    /// another process (the CLI beside the app), is not a leftover for any
    /// writer, nor for the paths that discard a part.
    #[tokio::test]
    async fn a_temporary_a_download_is_writing_is_refused_to_every_other() {
        let setup = Setup::new();
        for here in [true, false] {
            let mut live = None;
            let mut elsewhere = None;
            if here {
                let mut file = setup.atomic().await.unwrap();
                file.write_all(b"half").await.unwrap();
                file.file_mut().flush().await.unwrap();
                live = Some(file);
            } else {
                std::fs::write(setup.temp(), b"half").unwrap();
                elsewhere = Some(hold_as_another_process(&setup.temp()));
            }
            assert!(refused(setup.atomic().await), "atomic, here: {here}");
            assert!(refused(setup.fresh().await), "fresh, here: {here}");
            assert!(refused(setup.resumed().await), "resumed, here: {here}");
            assert!(
                refused(remove_temp_unless_live(&setup.temp())),
                "discarded, here: {here}"
            );
            assert_eq!(std::fs::read(setup.temp()).unwrap(), b"half", "{here}");
            drop((live, elsewhere));
            setup
                .fresh()
                .await
                .expect("refused after the download ended");
        }
    }

    /// `AtomicFile` removed its temporary by name when it was dropped, also
    /// when a newer download had the name by then.
    #[tokio::test]
    async fn a_dropped_download_removes_its_own_temporary_only() {
        for replaced in [false, true] {
            let setup = Setup::new();
            let mut file = setup.atomic().await.unwrap();
            file.write_all(b"half").await.unwrap();
            file.file_mut().flush().await.unwrap();
            assert!(setup.temp().exists(), "setup: it has a temporary");
            if replaced {
                setup.replaced_from_another_computer();
            }
            drop(file);
            assert_eq!(setup.temp().exists(), replaced, "replaced: {replaced}");
        }
    }

    /// Two computers on one disk do not see each other: the first download
    /// ends in an error, and never publishes the half file of the second.
    #[tokio::test]
    async fn a_download_never_publishes_the_temporary_of_another_computer() {
        for resumable in [false, true] {
            let setup = Setup::new();
            let committed = if resumable {
                let mut file = setup.fresh().await.unwrap();
                file.write_all(b"whole").await.unwrap();
                setup.replaced_from_another_computer();
                file.commit().await
            } else {
                let mut file = setup.atomic().await.unwrap();
                file.write_all(b"whole").await.unwrap();
                setup.replaced_from_another_computer();
                file.commit().await
            };
            assert_eq!(
                setup.published(),
                b"the user's file",
                "resumable: {resumable}"
            );
            assert!(refused(committed), "resumable: {resumable}");
            assert!(setup.temp().exists(), "resumable: {resumable}");
        }
    }

    /// Some network and FUSE disks give a file another number at every look:
    /// that alone is not another file, or every download there would fail.
    #[tokio::test]
    async fn a_disk_that_changes_the_number_of_a_file_still_gets_its_download() {
        use crate::file_identity::{VolumeIs, NEW_FILE_ID_HERE, NO_FILE_ID_HERE};
        for volume in [&NEW_FILE_ID_HERE, &NO_FILE_ID_HERE] {
            let setup = Setup::new();
            let _volume = VolumeIs::new(volume);
            let mut file = setup.atomic().await.unwrap();
            file.write_all(b"whole").await.unwrap();
            file.commit().await.expect("a good download was refused");
            assert_eq!(setup.published(), b"whole");

            let mut file = setup.fresh().await.unwrap();
            file.write_all(b"whole again").await.unwrap();
            file.commit().await.expect("a good download was refused");
            assert_eq!(setup.published(), b"whole again");

            let mut file = setup.atomic().await.unwrap();
            file.write_all(b"whole").await.unwrap();
            setup.replaced_from_another_computer();
            assert!(refused(file.commit().await), "the size tells them apart");
            assert_eq!(setup.published(), b"whole again");
        }
    }
}

#[cfg(test)]
mod resumable_settlement_tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::future::pending;
    use std::task::Poll;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap()
    }

    /// Queue file writes behind a worker controlled by the test. Always
    /// release it on unwind so a failed assertion cannot hang runtime Drop.
    struct ParkedIo {
        release: Option<std::sync::mpsc::Sender<()>>,
        worker: tokio::task::JoinHandle<()>,
    }

    impl ParkedIo {
        async fn new() -> Self {
            let (release, wait) = std::sync::mpsc::channel();
            let (started, ready) = tokio::sync::oneshot::channel();
            let worker = tokio::task::spawn_blocking(move || {
                let _ = started.send(());
                let _ = wait.recv();
            });
            ready.await.unwrap();
            Self {
                release: Some(release),
                worker,
            }
        }

        async fn finish(mut self) {
            self.release.take().unwrap().send(()).unwrap();
            (&mut self.worker).await.unwrap();
        }
    }

    impl Drop for ParkedIo {
        fn drop(&mut self) {
            if let Some(release) = self.release.take() {
                let _ = release.send(());
            }
        }
    }

    fn broken_response() -> reqwest::Response {
        let body = reqwest::Body::wrap_stream(futures_util::stream::iter([
            Ok::<_, std::io::Error>(b"accepted prefix".to_vec()),
            Err(std::io::Error::other("injected response failure")),
        ]));
        http::Response::builder()
            .status(200)
            .header("Content-Length", 100)
            .header("ETag", "\"recorded-version\"")
            .body(body)
            .unwrap()
            .into()
    }

    /// Runs the real HTTP owner. In-place mode avoids a record write before
    /// the streamed bytes, letting the fixture park exactly the last write.
    async fn failed_http_attempt(
        path: &str,
    ) -> (
        bool,
        Result<super::super::HttpResumeStep, crate::providers::ProviderError>,
    ) {
        let part = ResumableFile::open_fresh_in(path, true).await.unwrap();
        let response = broken_response();
        let parked = ParkedIo::new().await;
        let mut progress = None;
        let mut attempt =
            Box::pin(super::super::HttpResume { part }.accept(response, path, &mut progress));
        let first = futures_util::poll!(attempt.as_mut());
        let returned_early = first.is_ready();
        parked.finish().await;
        let outcome = match first {
            Poll::Ready(result) => result,
            Poll::Pending => attempt.await,
        };
        (returned_early, outcome)
    }

    #[test]
    fn a_failed_http_download_settles_its_last_write_before_returning() {
        runtime().block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("file");
            let (early, result) = failed_http_attempt(path.to_str().unwrap()).await;
            let resumed = ResumableFile::open_resume_in(path.to_str().unwrap(), true)
                .await
                .unwrap();
            assert!(result.is_err());
            assert!(
                !early,
                "the HTTP error escaped while its last write was queued"
            );
            assert_eq!(resumed.offset(), b"accepted prefix".len() as u64);
            assert_eq!(std::fs::read(path).unwrap(), b"accepted prefix");
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_http_download_reports_a_delayed_local_write_error() {
        runtime().block_on(async {
            let (_, result) = failed_http_attempt("/dev/full").await;
            assert!(
                matches!(result, Err(crate::providers::ProviderError::IoError(_))),
                "the HTTP body error hid the delayed disk error"
            );
        });
    }

    #[cfg(target_os = "linux")]
    async fn cancelled_part_retry(abort_task: bool, replacement: u8) {
        use std::os::fd::AsFd;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let name = path.to_str().unwrap();
        let mut entry = crate::providers::RemoteEntry::directory("file".into(), "/file".into());
        entry.is_dir = false;
        entry.size = 100;
        entry.metadata.insert("etag".into(), "\"v1\"".into());
        let version = RangeSourceFingerprint::of(&entry);
        let source = ResumeSource::new("test", "fixture", "account", "/file");
        let mut part = ResumableFile::open_for_source(name, &version, &source, false)
            .await
            .unwrap();
        // As with a child spawned before exec, this copy keeps a lock held
        // after the background write closes unless the writer unlocks it.
        let inherited = part.file_mut().as_fd().try_clone_to_owned().unwrap();
        let key = part.settlement_key.clone();
        let parked = ParkedIo::new().await;
        let (written, accepted) = tokio::sync::oneshot::channel();
        let transfer = async move {
            part.write_all(b"accepted prefix").await.unwrap();
            let _ = written.send(());
            pending::<()>().await;
            drop(part);
        };
        if abort_task {
            let task = tokio::spawn(transfer);
            accepted.await.unwrap();
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
        } else {
            tokio::pin!(transfer);
            tokio::select! {
                biased;
                _ = &mut transfer => unreachable!(),
                _ = accepted => {},
            }
            // transfer drops at the end of this branch, as in a timeout.
        }
        let mut cancelled_waiter = Box::pin(part_settlement::wait(&key));
        assert!(matches!(
            futures_util::poll!(cancelled_waiter.as_mut()),
            Poll::Pending
        ));
        drop(cancelled_waiter);
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(dir.path(), &alias).unwrap();
        let alias_path = alias.join("file");
        let mut retry = Box::pin(async {
            let length = resumable_part_len(&path).await;
            let opened = match replacement {
                0 => {
                    ResumableFile::open_for_source(
                        alias_path.to_str().unwrap(),
                        &version,
                        &source,
                        false,
                    )
                    .await
                }
                1 => ResumableFile::open_fresh(name).await,
                _ => {
                    let file = AtomicFile::new(name).await?;
                    file.commit().await?;
                    return Ok::<_, std::io::Error>((length, 0));
                }
            }?;
            Ok((length, opened.offset()))
        });
        // Measure/open while the old write is still pending. No sleeps, no
        // timeout: only release the worker after polling the retry once.
        assert!(matches!(futures_util::poll!(retry.as_mut()), Poll::Pending));
        parked.finish().await;
        let result = retry.await;
        drop(inherited);
        let (length, offset) = result.expect("the abandoned writer kept its claim");
        assert_eq!(length, b"accepted prefix".len() as u64);
        assert_eq!(offset, if replacement == 0 { length } else { 0 });
    }

    #[cfg(target_os = "linux")]
    async fn a_failed_write_invalidates_its_record(explicit: bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, b"previous complete file").unwrap();
        let mut entry = crate::providers::RemoteEntry::directory("file".into(), "/file".into());
        entry.is_dir = false;
        entry.size = 100;
        entry.metadata.insert("etag".into(), "\"v1\"".into());
        let version = RangeSourceFingerprint::of(&entry);
        let source = ResumeSource::new("test", "fixture", "account", "/file");
        let mut part =
            ResumableFile::open_for_source(path.to_str().unwrap(), &version, &source, false)
                .await
                .unwrap();
        part.write_all(b"valid prefix").await.unwrap();
        part.file_mut().flush().await.unwrap();
        // Test-only fault injection: keep the part/record on disk but direct
        // its next write to a real device that reports a delayed ENOSPC.
        let full = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        part.file = ClaimedWriter::unclaimed(fs::File::from_std(full));
        part.write_all(b"unwritten tail").await.unwrap();
        if explicit {
            assert!(part.keep_for_resume().await.is_err());
        } else {
            drop(part);
        }
        assert_eq!(resumable_part_len(&path).await, 0);
        assert!(!part_record_path_for(&path).exists());
        assert_eq!(std::fs::read(path).unwrap(), b"previous complete file");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_explicit_failed_write_cannot_advertise_a_recorded_prefix() {
        runtime().block_on(a_failed_write_invalidates_its_record(true));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_abandoned_failed_write_cannot_advertise_a_recorded_prefix() {
        runtime().block_on(a_failed_write_invalidates_its_record(false));
    }

    #[test]
    fn an_inplace_failed_write_keeps_its_destination() {
        runtime().block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("file");
            let mut part = ResumableFile::open_fresh_in(path.to_str().unwrap(), true)
                .await
                .unwrap();
            part.write_all(b"inplace prefix").await.unwrap();
            part.file_mut().flush().await.unwrap();
            let key = part.settlement_key.clone();
            part.write_error = Some(std::io::Error::other("injected write failure"));
            assert!(part.keep_for_resume().await.is_err());
            part_settlement::wait(&key).await.unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"inplace prefix");
        });
    }

    async fn failed_write_discards_unsafe_part(explicit: bool, recover_record: bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, b"previous complete file").unwrap();
        let mut part = ResumableFile::open_fresh_in(path.to_str().unwrap(), false)
            .await
            .unwrap();
        part.write_all(b"unsafe prefix").await.unwrap();
        part.file_mut().flush().await.unwrap();
        let record = part.record_path.clone();
        let temp = part.temp_path.clone();
        let key = part.settlement_key.clone();
        if recover_record {
            std::fs::create_dir(&record).unwrap();
        } else {
            std::fs::write(&record, b"failed-write record").unwrap();
        }
        part.write_error = Some(std::io::Error::other("injected write failure"));
        if explicit {
            assert!(part.keep_for_resume().await.is_err());
        } else {
            drop(part);
        }
        if recover_record {
            assert!(part_settlement::wait(&key).await.is_err());
            assert!(temp.exists(), "failed invalidation discarded a held part");
            std::fs::remove_dir(&record).unwrap();
            std::fs::write(&record, b"failed-write record").unwrap();
        }
        part_settlement::wait(&key).await.unwrap();
        assert!(!record.exists());
        assert!(
            !temp.exists(),
            "record cleanup left an unsafe part that an unknown-lock filesystem cannot replace"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"previous complete file");
        let fresh = AtomicFile::new(path.to_str().unwrap()).await.unwrap();
        fresh.commit().await.unwrap();
    }

    #[test]
    fn an_explicit_failed_write_discards_its_unsafe_part() {
        runtime().block_on(failed_write_discards_unsafe_part(true, false));
    }

    #[test]
    fn an_abandoned_failed_write_discards_its_unsafe_part() {
        runtime().block_on(failed_write_discards_unsafe_part(false, false));
    }

    #[test]
    fn a_recovered_record_cleanup_discards_its_unsafe_part() {
        runtime().block_on(failed_write_discards_unsafe_part(false, true));
    }

    #[test]
    fn a_cancelled_recovery_releases_its_claim_without_another_waiter() {
        runtime().block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("file");
            let mut part = ResumableFile::open_fresh_in(path.to_str().unwrap(), false)
                .await
                .unwrap();
            part.write_all(b"unsafe prefix").await.unwrap();
            part.file_mut().flush().await.unwrap();
            let record = part.record_path.clone();
            let key = part.settlement_key.clone();
            let temp = part.temp_path.clone();
            std::fs::create_dir(&record).unwrap();
            part.write_error = Some(std::io::Error::other("injected write failure"));
            drop(part);
            assert!(part_settlement::wait(&key).await.is_err());

            std::fs::remove_dir(&record).unwrap();
            std::fs::write(&record, b"failed-write record").unwrap();
            let parked = ParkedIo::new().await;
            let mut only_waiter = Box::pin(part_settlement::wait(&key));
            // Start the recovery's blocking claim behind the parked worker,
            // then abandon the only waiter before that claim can finish.
            assert!(matches!(
                futures_util::poll!(only_waiter.as_mut()),
                Poll::Pending
            ));
            drop(only_waiter);
            parked.finish().await;
            tokio::task::spawn_blocking(|| ()).await.unwrap();

            // Never poll wait again: only the recovery's own driver may
            // finish invalidation and release the independent opener's claim.
            let settled = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if !record.exists() && !temp.exists() {
                        if let Ok(claim) = temp_claim::create(&temp) {
                            break claim;
                        }
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await;
            let independent = settled.unwrap_or_else(|_| {
                let probe = temp_claim::open_to_append(&temp);
                panic!(
                    "cancelled recovery requires another waiter: record_exists={}, independent_claim_error={:?}",
                    record.exists(),
                    probe.err()
                );
            });
            assert!(!record.exists());
            drop(independent);
        });
    }

    async fn retry_after_failed_record_cleanup(replacement: u8) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let name = path.to_str().unwrap();
        std::fs::write(&path, b"previous complete file").unwrap();
        let mut entry = crate::providers::RemoteEntry::directory("file".into(), "/file".into());
        entry.is_dir = false;
        entry.size = 100;
        entry.metadata.insert("etag".into(), "\"v1\"".into());
        let version = RangeSourceFingerprint::of(&entry);
        let source = ResumeSource::new("test", "fixture", "account", "/file");
        let mut part = ResumableFile::open_for_source(name, &version, &source, false)
            .await
            .unwrap();
        part.write_all(b"unsafe prefix").await.unwrap();
        part.file_mut().flush().await.unwrap();
        let record = part.record_path.clone();
        let original_record = std::fs::read(&record).unwrap();
        // A directory deterministically refuses remove_file on every platform,
        // including privileged CI users. The failed write must stay refused.
        std::fs::remove_file(&record).unwrap();
        std::fs::create_dir(&record).unwrap();
        part.write_error = Some(std::io::Error::other("injected write failure"));
        let key = part.settlement_key.clone();
        drop(part);
        for _ in 0..2 {
            assert!(ResumableFile::open_fresh(name).await.is_err());
            assert!(
                ResumableFile::open_for_source(name, &version, &source, false)
                    .await
                    .is_err()
            );
            assert_eq!(resumable_part_len(&path).await, 0);
            assert!(record.is_dir(), "failed invalidation cleared the refusal");
        }
        // Restore removability without deleting the stale source record. The
        // next attempt must invalidate it itself, then permit a fresh owner.
        std::fs::remove_dir(&record).unwrap();
        std::fs::write(&record, &original_record).unwrap();
        #[cfg(target_os = "linux")]
        {
            // Model an independent process that bypasses this registry. Its
            // live claim must protect its source record during recovery too.
            let temp = AtomicFile::temp_path_for(&path);
            let live = claimed(move || temp_claim::open_to_append(&temp))
                .await
                .unwrap();
            if live.locked {
                assert!(ResumableFile::open_fresh(name).await.is_err());
                assert_eq!(std::fs::read(&record).unwrap(), original_record);
            }
            drop(live);
        }
        let parked = ParkedIo::new().await;
        let mut cancelled = Box::pin(part_settlement::wait(&key));
        assert!(matches!(
            futures_util::poll!(cancelled.as_mut()),
            Poll::Pending
        ));
        let mut late_waiter = Box::pin(part_settlement::wait(&key));
        assert!(matches!(
            futures_util::poll!(late_waiter.as_mut()),
            Poll::Pending
        ));
        drop(cancelled);
        parked.finish().await;
        let part = match replacement {
            0 => ResumableFile::open_for_source(name, &version, &source, false).await,
            1 => ResumableFile::open_fresh(name).await,
            _ => {
                let atomic = AtomicFile::new(name)
                    .await
                    .expect("resolved record cleanup still blocks an atomic replacement");
                assert!(!record.exists());
                late_waiter.await.unwrap();
                atomic.commit().await.unwrap();
                return;
            }
        }
        .expect("resolved record cleanup still blocks the next download");
        assert_eq!(part.offset(), 0, "resumed a failed-write prefix");
        assert_eq!(std::fs::metadata(&part.temp_path).unwrap().len(), 0);
        // Another lookup cannot remove the new attempt's source record.
        let new_record = std::fs::read(&record).ok();
        late_waiter.await.unwrap();
        part_settlement::wait(&key).await.unwrap();
        assert_eq!(std::fs::read(&record).ok(), new_record);
        assert_eq!(std::fs::read(&path).unwrap(), b"previous complete file");
        part.discard().await.unwrap();
    }

    #[test]
    fn a_resume_recovers_after_failed_record_cleanup() {
        runtime().block_on(retry_after_failed_record_cleanup(0));
    }

    #[test]
    fn a_fresh_download_recovers_after_failed_record_cleanup() {
        runtime().block_on(retry_after_failed_record_cleanup(1));
    }

    #[test]
    fn an_atomic_download_recovers_after_failed_record_cleanup() {
        runtime().block_on(retry_after_failed_record_cleanup(2));
    }

    /// A cancellation may also arrive during the local finalization, after
    /// the write flush but while sync_all still has the descriptor in a worker.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_retry_waits_for_an_abandoned_local_commit() {
        use std::os::fd::AsFd;
        runtime().block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("file");
            let mut part = ResumableFile::open_in(path.to_str().unwrap(), false)
                .await
                .unwrap();
            part.write_all(b"complete object").await.unwrap();
            part.file_mut().flush().await.unwrap();
            let inherited = part.file_mut().as_fd().try_clone_to_owned().unwrap();
            let key = part_settlement::key(&AtomicFile::temp_path_for(&path))
                .await
                .unwrap();
            let parked = ParkedIo::new().await;
            let mut commit = Box::pin(part.commit());
            assert!(matches!(
                futures_util::poll!(commit.as_mut()),
                Poll::Pending
            ));
            drop(commit);
            // Drive cleanup while the metadata job is definitely still queued.
            let mut settlement = Box::pin(part_settlement::wait(&key));
            let first = futures_util::poll!(settlement.as_mut());
            let settled_early = first.is_ready();
            parked.finish().await;
            match first {
                Poll::Ready(result) => result,
                Poll::Pending => settlement.await,
            }
            .unwrap();
            let reopened = ResumableFile::open_fresh(path.to_str().unwrap()).await;
            drop(inherited);
            assert!(
                !settled_early,
                "the barrier forgot the pending local finalization"
            );
            reopened.expect("the cancelled commit kept its old claim held");
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_cancelled_part_can_be_resumed_with_an_inherited_descriptor_open() {
        runtime().block_on(cancelled_part_retry(false, 0));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_aborted_part_can_be_resumed_with_an_inherited_descriptor_open() {
        runtime().block_on(cancelled_part_retry(true, 0));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_fresh_download_waits_for_an_abandoned_parts_write() {
        runtime().block_on(cancelled_part_retry(false, 1));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_atomic_download_waits_for_an_abandoned_parts_write() {
        runtime().block_on(cancelled_part_retry(false, 2));
    }
}

/// A disk that fills half way through a file, for the tests of a download.
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod full_disk {
    /// What a file takes before its writes fail.
    const ROOM: u64 = 1000;
    /// The body of a download that does not fit.
    pub(crate) const BODY: usize = 4000;

    /// Run `body` in a child process where no file can grow past [`ROOM`]
    /// bytes: the limit is the process's, so it cannot be set next to other
    /// tests. `module` is the caller's `module_path!()`, `test` its name.
    pub(crate) fn run(module: &str, test: &str, body: impl std::future::Future<Output = ()>) {
        const CHILD: &str = "AEROFTP_TEST_FULL_DISK_CHILD";
        let Some(marker) = std::env::var_os(CHILD) else {
            let directory = tempfile::tempdir().unwrap();
            let marker = directory.path().join("child-finished");
            // The harness names a test without the crate.
            let module = module.split_once("::").map_or(module, |(_, rest)| rest);
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &format!("{module}::{test}"), "--test-threads=1"])
                .env(CHILD, &marker)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(marker.exists(), "the child ran no test {module}::{test}");
            return;
        };
        let limit = libc::rlimit {
            rlim_cur: ROOM,
            rlim_max: ROOM,
        };
        // SAFETY: plain libc calls with a live argument. The signal is ignored
        // so that a write past the limit returns an error, as a full disk does.
        unsafe {
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(body);
        std::fs::write(marker, b"").unwrap();
    }

    /// Download `remote` with `provider` over a file already there: the
    /// download fails and the file is whole, with nothing left beside it.
    pub(crate) async fn keeps_the_file_there<P: crate::providers::StorageProvider>(
        provider: &mut P,
        remote: &str,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("mine.txt");
        std::fs::write(&local, b"the user's file").unwrap();
        let outcome = provider
            .download(remote, local.to_str().unwrap(), None)
            .await;
        assert!(outcome.is_err(), "the disk is full");
        assert_eq!(std::fs::read(&local).unwrap(), b"the user's file");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
