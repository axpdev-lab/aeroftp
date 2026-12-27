// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Durable, versioned checkpoint records for a single native multipart upload.
//!
//! The DAG remains the only scheduler. This module owns only durable facts:
//! identity, an opaque provider session reference, part receipts, attempts and
//! the terminal commit fact. A record is written atomically before a part node
//! reports completion, and the committed record is written before the caller
//! can expose a successful transfer.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const CHECKPOINT_SCHEMA_VERSION: u32 = 4;
pub const DEFAULT_CHECKPOINT_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Upper bound on stored checkpoint records. The TTL scavenger only prunes a
/// record when the very same endpoint is revisited, so a store on a real user's
/// machine can only grow. This cap bounds it: when a new record would exceed the
/// ceiling, the oldest records are evicted first, terminal residue before
/// resumable transfers. The documented cost is that the oldest resumable
/// transfer can be dropped once the store is full of resumable records; the
/// explicit escape for a decommissioned endpoint is `forget_endpoint`.
///
/// A just-opened resumable record sorts after older occupants for
/// `DEFAULT_CHECKPOINT_EVICT_GRACE`, so two concurrent `open_or_create` calls
/// at a full store prefer not to delete each other's opening record. Terminal
/// residue is always first: a commit that just finished is the thing the
/// cap exists to reclaim. The grace is an ordering, not a refused open: a
/// fan-out that fills the 256 slots with fresh in-flight records still
/// evicts the oldest of them and the 257th open succeeds.
pub const DEFAULT_CHECKPOINT_MAX_RECORDS: usize = 256;

/// Window during which a non-terminal record sorts after older eviction
/// candidates. Two `enforce_cap` calls that share a saturated store of
/// same-second timestamps could otherwise pick each other's just-persisted
/// opening record: the previous sort was terminal-first then oldest, and
/// equal timestamps fell through to readdir order. A lock file would
/// serialize every multipart open. Preferring older occupants is enough
/// when any exist; when every occupant is still inside this window the
/// cap still holds by evicting the oldest of them, which is the documented
/// cost of a full store of resumable records.
pub const DEFAULT_CHECKPOINT_EVICT_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointSourceIdentity {
    pub local_path: String,
    pub size: u64,
    /// Negative before 1970 ([`modified_unix_nanos`]). Records written when
    /// such a time was dropped hold `None`, which equals no time read today.
    pub modified_unix_nanos: Option<i128>,
    /// Device and inode, or volume and file index. Absent on a record
    /// written before this field. A later file at the same path with the
    /// same size and modification time still has a different id.
    #[serde(default)]
    pub file_id: Option<(u64, u64)>,
    /// When the file last changed, content or metadata ([`held_change_time`]).
    /// A program can put the modification time back after an edit in place,
    /// not this one. Absent on a record written before this field, and where
    /// the file system keeps none.
    #[serde(default)]
    pub changed_unix_nanos: Option<i128>,
    /// Age at observation, never inferred on reopen. Old records need the same id.
    #[serde(default)]
    pub change_settled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointDestinationIdentity {
    pub provider: String,
    pub protocol: String,
    pub host: String,
    pub account: String,
    pub remote_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointLayout {
    pub total_size: u64,
    pub total_parts: u32,
    pub preferred_part_size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointPartReceipt {
    pub part_number: u32,
    pub etag: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointStatus {
    Prepared,
    Transferring,
    PayloadComplete,
    /// The full payload is durably present (every part receipt is journaled)
    /// AND the truthful pre-commit verification has passed. A record only
    /// reaches this state after `mark_verified`; it can never be manufactured by
    /// schema migration. `Verified` is the mandatory gate before `Committed`.
    Verified,
    Committed,
    Failed,
}

impl CheckpointStatus {
    fn is_terminal(self) -> bool {
        matches!(self, Self::Committed)
    }
}

/// A fresh observation of the local source file taken at verification time.
///
/// Verification compares these observed facts against the durable source
/// identity that produced the uploaded parts. It uses only real facts and makes
/// no provider checksum claim, because a native multipart object is not yet
/// finalized when `VerifyChecksum` runs (it runs before `CommitTemp`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedSource {
    pub exists: bool,
    pub size: u64,
    pub modified_unix_nanos: Option<i128>,
    pub file_id: Option<(u64, u64)>,
}

/// How many lock files a checkpoint store uses at most (see `lock_key`).
const CHECKPOINT_LOCK_STRIPES: u64 = 64;

/// The stripe of `transfer_key`: FNV-1a, so every build and every process
/// maps a key to the same file.
fn checkpoint_lock_stripe(transfer_key: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in transfer_key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash % CHECKPOINT_LOCK_STRIPES
}

/// Identity of the file at `path` (`meta`): Unix `(dev, ino)` or Windows
/// `(dwVolumeSerialNumber, nFileIndex)` via `GetFileInformationByHandle`.
pub fn local_file_id(path: &std::path::Path, meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        let _ = path;
        use std::os::unix::fs::MetadataExt;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        let _ = meta;
        let file = fs::File::open(path).ok()?;
        windows_handle_file_id(&file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, meta);
        None
    }
}

/// Identity of a file this process already holds open, read from the handle
/// itself and never from its path. A part reader checks it right after its
/// open, so the bytes it reads provably come from the file the upload
/// observed: a pathname swapped to another file and back between two parts
/// leaves the same identity at both ends, and only a check on every open
/// handle sees the file that was read in between.
pub async fn open_file_id(file: &tokio::fs::File) -> std::io::Result<Option<(u64, u64)>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata().await?;
        Ok(Some((meta.dev(), meta.ino())))
    }
    #[cfg(windows)]
    {
        Ok(windows_handle_file_id(file))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        Ok(None)
    }
}

/// The modification time in nanoseconds from the Unix epoch, negative before
/// it: two different times never read the same, whichever side they are on.
pub fn modified_unix_nanos(meta: &fs::Metadata) -> Option<i128> {
    let modified = meta.modified().ok()?;
    match modified.duration_since(UNIX_EPOCH) {
        Ok(after) => i128::try_from(after.as_nanos()).ok(),
        Err(before) => i128::try_from(before.duration().as_nanos())
            .ok()
            .map(|nanos| -nanos),
    }
}

/// [`open_file_id`] for a blocking caller holding a `std::fs::File`.
pub fn held_file_id(file: &fs::File) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata().ok()?;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        windows_handle_file_id(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        None
    }
}

/// When the open file last changed, in nanoseconds from the Unix epoch: the
/// Unix `ctime`, the Windows `ChangeTime`. An edit in place moves it even when
/// the modification time is put back. So does a change of the metadata alone
/// (permissions, a hard link), which cannot be told apart. `None` where the
/// file system keeps none.
pub fn held_change_time(file: &fs::File) -> Option<i128> {
    #[cfg(unix)]
    {
        change_time(&file.metadata().ok()?)
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::{
            FileBasicInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO,
        };
        /// 100 ns ticks from 1601, the Windows epoch, to 1970.
        const UNIX_EPOCH_TICKS: i128 = 116_444_736_000_000_000;
        let mut info = FILE_BASIC_INFO::default();
        // SAFETY: `file` is an open handle valid for this call, and `info` is
        // a valid mutable FILE_BASIC_INFO of the size given.
        unsafe {
            GetFileInformationByHandleEx(
                HANDLE(file.as_raw_handle()),
                FileBasicInfo,
                std::ptr::from_mut(&mut info).cast(),
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            )
            .ok()?
        };
        // FAT keeps no change time and answers 0.
        (info.ChangeTime != 0).then(|| (i128::from(info.ChangeTime) - UNIX_EPOCH_TICKS) * 100)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        None
    }
}

/// [`held_change_time`] from metadata already read.
#[cfg(unix)]
pub(crate) fn change_time(meta: &fs::Metadata) -> Option<i128> {
    use std::os::unix::fs::MetadataExt;
    Some(i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()))
}

#[cfg(windows)]
fn windows_handle_file_id(file: &impl std::os::windows::io::AsRawHandle) -> Option<(u64, u64)> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` is an open handle valid for this call, and `info`
    // is a valid mutable BY_HANDLE_FILE_INFORMATION pointer.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info).ok()? };
    let index = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
    Some((u64::from(info.dwVolumeSerialNumber), index))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultipartCheckpoint {
    pub schema_version: u32,
    pub transfer_key: String,
    pub source: CheckpointSourceIdentity,
    pub destination: CheckpointDestinationIdentity,
    pub layout: CheckpointLayout,
    /// Opaque provider session identifier. It is never logged by this module.
    pub upload_id: Option<String>,
    pub receipts: BTreeMap<u32, CheckpointPartReceipt>,
    pub attempts: u32,
    pub status: CheckpointStatus,
    pub updated_unix_secs: u64,
    /// Set before finish is sent and left set when the answer is unknown.
    /// A later open must not restore this session: the finish may already
    /// have stored the file, so sending it again or cancelling it can both
    /// be wrong. Schema 3 records omit the field and stay resumable. A
    /// record that sets it is schema 4, which a schema 3 reader refuses
    /// instead of ignoring the field and restoring the session.
    #[serde(default)]
    pub finish_started: bool,
}

impl MultipartCheckpoint {
    pub fn fresh(
        source: CheckpointSourceIdentity,
        destination: CheckpointDestinationIdentity,
        layout: CheckpointLayout,
    ) -> Self {
        let transfer_key = transfer_key(&source, &destination, &layout);
        Self {
            schema_version: CHECKPOINT_SCHEMA_VERSION,
            transfer_key,
            source,
            destination,
            layout,
            upload_id: None,
            receipts: BTreeMap::new(),
            attempts: 0,
            status: CheckpointStatus::Prepared,
            updated_unix_secs: now_secs(),
            finish_started: false,
        }
    }

    pub fn missing_parts(&self) -> Vec<u32> {
        (1..=self.layout.total_parts)
            .filter(|part| !self.receipts.contains_key(part))
            .collect()
    }

    pub fn is_resumable(&self) -> bool {
        !self.status.is_terminal()
            && self.upload_id.is_some()
            && self
                .receipts
                .keys()
                .all(|part| *part > 0 && *part <= self.layout.total_parts)
    }

    fn transition(&mut self, next: CheckpointStatus) -> Result<(), String> {
        use CheckpointStatus::{
            Committed, Failed, PayloadComplete, Prepared, Transferring, Verified,
        };
        let legal = matches!(
            (self.status, next),
            // Forward progress of one live attempt.
            (Prepared, Transferring)
                | (Transferring, Transferring)
                | (Transferring, PayloadComplete)
                | (PayloadComplete, PayloadComplete)
                | (PayloadComplete, Verified)
                | (Verified, Verified)
                | (Verified, Committed)
                // Reopening a persisted non-terminal record for another attempt
                // rewinds it to Transferring: receipts (the expensive work) are
                // preserved, but verify and commit re-run for real. A durable
                // Verified fact is therefore never trusted across a restart, it
                // is re-derived.
                | (PayloadComplete, Transferring)
                | (Verified, Transferring)
                | (Failed, Transferring)
                // Any live state can fail; a failed record can be retried or
                // re-failed.
                | (Prepared, Failed)
                | (Transferring, Failed)
                | (PayloadComplete, Failed)
                | (Verified, Failed)
                | (Failed, Failed)
        );
        if !legal {
            return Err(format!(
                "illegal checkpoint transition {:?} -> {:?}",
                self.status, next
            ));
        }
        self.status = next;
        self.updated_unix_secs = now_secs();
        Ok(())
    }

    /// Truthful pre-commit verification for a native multipart upload.
    ///
    /// It uses only durable facts plus a fresh observation of the local source
    /// and makes no provider checksum claim: `VerifyChecksum` runs before
    /// `CommitTemp`, so the remote object is not yet finalized and cannot be
    /// hashed without inventing a claim. The check is fail-closed: every part
    /// receipt must be present, the durable layout and source sizes must agree,
    /// and the source on disk must still match the identity that produced the
    /// uploaded parts (size, and modified time when both are known). If the
    /// source changed under the transfer, the committed object would not match
    /// it, so verification fails and commit is blocked.
    pub fn verify_against_source(&self, observed: &ObservedSource) -> Result<(), String> {
        if !self.missing_parts().is_empty() {
            return Err("verification requires every multipart receipt to be present".to_string());
        }
        if self.layout.total_size != self.source.size {
            return Err(format!(
                "durable record inconsistent: layout total {} != source size {}",
                self.layout.total_size, self.source.size
            ));
        }
        if !observed.exists {
            return Err("source file is no longer present at verification".to_string());
        }
        if observed.size != self.source.size {
            return Err(format!(
                "source size changed during transfer: observed {} != durable {}",
                observed.size, self.source.size
            ));
        }
        if let (Some(recorded), Some(seen)) = (
            self.source.modified_unix_nanos,
            observed.modified_unix_nanos,
        ) {
            if recorded != seen {
                return Err("source modification time changed during transfer".to_string());
            }
        }
        match (self.source.file_id, observed.file_id) {
            (Some(recorded), Some(seen)) if recorded != seen => {
                return Err("source file was replaced during transfer".to_string());
            }
            (Some(_), None) => {
                return Err(
                    "source file identity could not be verified during transfer".to_string()
                );
            }
            _ => {}
        }
        Ok(())
    }

    /// True once the durable verified gate has been passed (and not yet
    /// committed). The commit node checks this before finalizing a provider
    /// session so a payload that never verified can never be committed.
    pub fn is_verified(&self) -> bool {
        matches!(self.status, CheckpointStatus::Verified)
    }

    /// True once the terminal committed fact is durable.
    pub fn is_committed(&self) -> bool {
        matches!(self.status, CheckpointStatus::Committed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointOpen {
    pub checkpoint: MultipartCheckpoint,
    pub resumed: bool,
    /// The provider session of the record this one replaced, when nothing can
    /// finish or resume it any more: its parts stay on the server until it is
    /// aborted, and no record names it now.
    pub superseded_upload_id: Option<String>,
}

/// Filesystem store with a caller-selectable root for deterministic tests.
#[derive(Clone)]
pub struct TransferCheckpointStore {
    dir: PathBuf,
    ttl: Duration,
    max_records: usize,
}

/// Owned for the entire run, including abort and removal. The short stripe
/// lock serializes open with unlink, never a network wait.
pub(crate) struct RunLease {
    store: TransferCheckpointStore,
    key: String,
    _held: fs::File,
}

impl Drop for RunLease {
    fn drop(&mut self) {
        if let Ok(_guard) = self.store.lock_key(&self.key) {
            let _ = fs::remove_file(self.store.path_for(&self.key).with_extension("active"));
        }
    }
}

impl TransferCheckpointStore {
    pub(crate) fn try_run(&self, key: &str) -> Result<Option<RunLease>, String> {
        if key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid transfer key".into());
        }
        let _guard = self.lock_key(key)?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.path_for(key).with_extension("active"))
            .map_err(|e| e.to_string())?;
        match file.try_lock() {
            Ok(()) => Ok(Some(RunLease {
                store: self.clone(),
                key: key.to_owned(),
                _held: file,
            })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    pub(crate) fn claim_stale(
        &self,
        record: &MultipartCheckpoint,
    ) -> Result<Option<RunLease>, String> {
        let lease = self.try_run(&record.transfer_key)?;
        if lease.is_some()
            && self
                .load_path(&self.path_for(&record.transfer_key))?
                .as_ref()
                != Some(record)
        {
            return Ok(None);
        }
        Ok(lease)
    }

    pub fn new(dir: impl Into<PathBuf>) -> Result<Self, String> {
        Self::with_ttl(dir, DEFAULT_CHECKPOINT_TTL)
    }

    pub fn with_ttl(dir: impl Into<PathBuf>, ttl: Duration) -> Result<Self, String> {
        Self::with_limits(dir, ttl, DEFAULT_CHECKPOINT_MAX_RECORDS)
    }

    pub fn with_limits(
        dir: impl Into<PathBuf>,
        ttl: Duration,
        max_records: usize,
    ) -> Result<Self, String> {
        let dir = dir.into();
        fs::create_dir_all(&dir)
            .map_err(|e| format!("cannot create transfer checkpoint directory: {e}"))?;
        Ok(Self {
            dir,
            ttl,
            // A store must always be able to hold the record it is opening.
            max_records: max_records.max(1),
        })
    }

    /// The directory this store reads and writes. Tests key a finish probe
    /// by it so one run cannot consume another's hook.
    #[cfg(test)]
    pub(crate) fn directory(&self) -> &Path {
        &self.dir
    }

    pub fn default_store() -> Result<Self, String> {
        let root = crate::portable::aeroftp_data_root().ok_or_else(|| {
            "cannot determine AeroFTP data root for transfer checkpoint".to_string()
        })?;
        Self::new(root.join("transfer-checkpoints"))
    }

    /// Serialize read-modify-write of one record across processes.
    ///
    /// The lock is one of `CHECKPOINT_LOCK_STRIPES` fixed files chosen by the
    /// key, not a file per key. A file per key was never removed (unlinking a
    /// lock file another process may hold or be about to open breaks the
    /// exclusion), so the directory grew by one entry per transfer forever
    /// while the cap bounded only the records. A fixed set bounds it and needs
    /// no cleanup. Two keys on one stripe only wait for each other; that is
    /// safe because no caller holds a lock while taking another: every
    /// holder takes one, does file I/O, and drops it in the same function.
    fn lock_key(&self, transfer_key: &str) -> Result<fs::File, String> {
        let lock_path = self.dir.join(format!(
            "stripe-{:02}.lock",
            checkpoint_lock_stripe(transfer_key)
        ));
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|e| format!("open checkpoint lock {}: {e}", lock_path.display()))?;
        file.lock()
            .map_err(|e| format!("lock checkpoint {}: {e}", lock_path.display()))?;
        Ok(file)
    }

    pub fn open_or_create(
        &self,
        source: CheckpointSourceIdentity,
        destination: CheckpointDestinationIdentity,
        layout: CheckpointLayout,
    ) -> Result<CheckpointOpen, String> {
        let fresh = MultipartCheckpoint::fresh(source, destination, layout);
        // Serialize read-modify-write across processes so a stale opener cannot
        // overwrite a concurrent `mark_finish_started` on the same session.
        let _key_lock = self.lock_key(&fresh.transfer_key)?;
        let path = self.path_for(&fresh.transfer_key);
        // A record this build cannot read is not a resumable record, and this is
        // the third reader that has to say so: propagating the error here failed
        // the transfer outright, when the honest answer is that there is nothing
        // to resume from and a fresh one starts. Overwriting it does cost
        // something, since a future-schema record IS resumable by a newer build,
        // but only for this one transfer key, and only for the transfer the user
        // is relaunching right now. Failing that transfer forever is worse.
        let existing = match self.load_path(&path) {
            Ok(existing) => existing,
            Err(e) => {
                tracing::warn!(
                    "[checkpoint] starting fresh, {} is unreadable: {e}",
                    path.display()
                );
                None
            }
        };
        // The cap runs BEFORE the write, deliberately. `enforce_cap` counts the
        // kept record as one slot whether or not it is on disk yet, so the
        // arithmetic is identical, and running it first means a store that
        // cannot evict refuses to grow instead of reporting failure with the
        // new record already written: the previous order left the record behind
        // and pushed the store past the cap in the very call that said it could
        // not hold it.
        let Some(mut loaded) = existing else {
            self.enforce_cap(&fresh.transfer_key)?;
            self.persist(&fresh)?;
            return Ok(CheckpointOpen {
                checkpoint: fresh,
                resumed: false,
                superseded_upload_id: None,
            });
        };
        // A finish that was already sent is not a resumable session. The old
        // record is replaced and its provider session is left alone: aborting
        // it could remove a file the finish already stored.
        if !same_identity(&loaded, &fresh) || loaded.status.is_terminal() || loaded.finish_started {
            let superseded_upload_id = if loaded.status.is_terminal() || loaded.finish_started {
                None
            } else {
                loaded.upload_id
            };
            self.enforce_cap(&fresh.transfer_key)?;
            self.persist(&fresh)?;
            return Ok(CheckpointOpen {
                checkpoint: fresh,
                resumed: false,
                superseded_upload_id,
            });
        }
        // The number the parts are checked against from here on: a record can
        // hold none, or the one a disk gave the file before.
        if fresh.source.file_id.is_some() {
            loaded.source.file_id = fresh.source.file_id;
        }
        loaded.attempts = loaded.attempts.saturating_add(1);
        loaded.transition(CheckpointStatus::Transferring)?;
        self.persist(&loaded)?;
        Ok(CheckpointOpen {
            checkpoint: loaded,
            resumed: true,
            superseded_upload_id: None,
        })
    }

    pub fn begin(
        &self,
        checkpoint: &mut MultipartCheckpoint,
        upload_id: String,
    ) -> Result<(), String> {
        let _key_lock = self.lock_key(&checkpoint.transfer_key)?;
        if checkpoint.upload_id.is_some()
            && checkpoint.upload_id.as_deref() != Some(upload_id.as_str())
        {
            return Err("checkpoint session identifier changed during one transfer".to_string());
        }
        checkpoint.upload_id = Some(upload_id);
        checkpoint.attempts = checkpoint.attempts.saturating_add(1);
        checkpoint.transition(CheckpointStatus::Transferring)?;
        self.persist(checkpoint)
    }

    pub fn record_receipt(
        &self,
        checkpoint: &mut MultipartCheckpoint,
        receipt: CheckpointPartReceipt,
    ) -> Result<(), String> {
        let _key_lock = self.lock_key(&checkpoint.transfer_key)?;
        if receipt.part_number == 0 || receipt.part_number > checkpoint.layout.total_parts {
            return Err(format!(
                "checkpoint receipt {} is outside layout",
                receipt.part_number
            ));
        }
        if let Some(existing) = checkpoint.receipts.get(&receipt.part_number) {
            if existing != &receipt {
                return Err(format!(
                    "checkpoint receipt {} changed",
                    receipt.part_number
                ));
            }
            return Ok(());
        }
        checkpoint.receipts.insert(receipt.part_number, receipt);
        if checkpoint.missing_parts().is_empty() {
            checkpoint.transition(CheckpointStatus::PayloadComplete)?;
        } else {
            checkpoint.transition(CheckpointStatus::Transferring)?;
        }
        self.persist(checkpoint)
    }

    pub fn mark_failed(&self, checkpoint: &mut MultipartCheckpoint) -> Result<(), String> {
        checkpoint.transition(CheckpointStatus::Failed)?;
        self.persist(checkpoint)
    }

    /// Remember that finish has been sent, before the request is awaited.
    /// A crash or a Stop during the wait leaves the flag set, so the next
    /// open starts a new session instead of sending finish again.
    /// The live record changes only after the journal write succeeds, so a
    /// failed write does not look like a finish that was already sent.
    pub fn mark_finish_started(&self, checkpoint: &mut MultipartCheckpoint) -> Result<(), String> {
        let _key_lock = self.lock_key(&checkpoint.transfer_key)?;
        let mut updated = checkpoint.clone();
        updated.finish_started = true;
        updated.updated_unix_secs = now_secs();
        self.persist(&updated)?;
        *checkpoint = updated;
        Ok(())
    }

    /// Finish answered with a definite refusal, so the session was not stored
    /// and a later open may resume it. The live flag changes only after the
    /// journal write succeeds, so a failed clear leaves it set.
    pub fn clear_finish_started(&self, checkpoint: &mut MultipartCheckpoint) -> Result<(), String> {
        let _key_lock = self.lock_key(&checkpoint.transfer_key)?;
        if !checkpoint.finish_started {
            return Ok(());
        }
        let mut updated = checkpoint.clone();
        updated.finish_started = false;
        updated.updated_unix_secs = now_secs();
        self.persist_unchecked(&updated)?;
        *checkpoint = updated;
        Ok(())
    }

    /// Record the durable `Verified` fact after the caller's truthful
    /// verification passed. Fail-closed: every receipt must be present. A
    /// resumed record can re-enter here from `Transferring` (rewound on reopen)
    /// or `PayloadComplete`; an already `Verified` record is idempotent.
    pub fn mark_verified(&self, checkpoint: &mut MultipartCheckpoint) -> Result<(), String> {
        if !checkpoint.missing_parts().is_empty() {
            return Err("cannot verify a checkpoint with missing multipart receipts".to_string());
        }
        match checkpoint.status {
            CheckpointStatus::Transferring => {
                checkpoint.transition(CheckpointStatus::PayloadComplete)?;
                checkpoint.transition(CheckpointStatus::Verified)?;
            }
            CheckpointStatus::PayloadComplete => {
                checkpoint.transition(CheckpointStatus::Verified)?;
            }
            CheckpointStatus::Verified => {}
            other => {
                return Err(format!("cannot verify a checkpoint in state {other:?}"));
            }
        }
        self.persist(checkpoint)
    }

    pub fn mark_committed(&self, checkpoint: &mut MultipartCheckpoint) -> Result<(), String> {
        if !checkpoint.missing_parts().is_empty() {
            return Err("cannot commit a checkpoint with missing multipart receipts".to_string());
        }
        // Fail-closed: the payload must have passed durable verification first.
        // The state machine forbids PayloadComplete -> Committed, so a payload
        // that never verified can never be committed.
        if checkpoint.status != CheckpointStatus::Verified {
            return Err(format!(
                "cannot commit a checkpoint that is not verified (state {:?})",
                checkpoint.status
            ));
        }
        checkpoint.transition(CheckpointStatus::Committed)?;
        self.persist(checkpoint)
    }

    /// Return expired nonterminal records and remove no files. The caller may
    /// abort the provider session first, then call `remove` only on success.
    pub fn stale_nonterminal(&self) -> Result<Vec<MultipartCheckpoint>, String> {
        let now = now_secs();
        let mut stale = Vec::new();
        for entry in fs::read_dir(&self.dir)
            .map_err(|e| format!("cannot read transfer checkpoint directory: {e}"))?
        {
            let entry = entry.map_err(|e| format!("cannot read checkpoint entry: {e}"))?;
            if entry.path().extension().and_then(|v| v.to_str()) != Some("json") {
                continue;
            }
            // A record this build cannot read is not a reason to fail the
            // transfer that is starting. `migrate` rejects any schema version it
            // does not know, and a downgrade after a bad release is the ordinary
            // way to end up with a future-schema record, since this directory
            // survives installs. Propagating that error here failed EVERY
            // multipart upload to every provider, and `enforce_cap`, the one
            // function that reclaims such a record, runs afterwards and so was
            // never reached. An unreadable record is simply not resumable, which
            // is all this function is asked about.
            match self.load_path(&entry.path()) {
                Ok(Some(record)) => {
                    // A finish already sent must not be aborted by the
                    // scavenger: the session may have stored the file.
                    if !record.status.is_terminal()
                        && !record.finish_started
                        && now.saturating_sub(record.updated_unix_secs) >= self.ttl.as_secs()
                    {
                        stale.push(record);
                    }
                }
                Ok(None) => {}
                Err(e) => tracing::warn!(
                    "[checkpoint] skipping unreadable record {}: {e}",
                    entry.path().display()
                ),
            }
        }
        stale.sort_by(|a, b| a.transfer_key.cmp(&b.transfer_key));
        Ok(stale)
    }

    pub fn remove(&self, transfer_key: &str) -> Result<(), String> {
        let path = self.path_for(transfer_key);
        if path.exists() {
            fs::remove_file(path).map_err(|e| format!("cannot remove transfer checkpoint: {e}"))?;
        }
        Ok(())
    }

    /// Bound the directory to `max_records`. Evicts terminal residue first, then
    /// the oldest resumable records, and never the record identified by `keep`
    /// (the one being opened). An unreadable or corrupt entry still occupies a
    /// slot, so it is treated as the oldest evictable residue and reclaimed.
    /// Non-terminal records newer than `DEFAULT_CHECKPOINT_EVICT_GRACE` sort
    /// after older occupants so a concurrent opener is not the first pick.
    /// They are still evicted if nothing older is available: the cap is a
    /// bound, not a refused open.
    fn enforce_cap(&self, keep: &str) -> Result<(), String> {
        // First pass collects paths only. The store is under its cap on the
        // overwhelming majority of opens, and in that case this function has to
        // cost a `read_dir` and nothing more: `stale_nonterminal` has already
        // read and fully parsed this same directory moments earlier on the
        // transfer's critical path, so parsing it again to discover there is
        // nothing to do was pure duplication, once per file in a batch.
        let mut paths: Vec<PathBuf> = Vec::new();
        for entry in fs::read_dir(&self.dir)
            .map_err(|e| format!("cannot read transfer checkpoint directory: {e}"))?
        {
            let entry = entry.map_err(|e| format!("cannot read checkpoint entry: {e}"))?;
            let path = entry.path();
            if path.extension().and_then(|v| v.to_str()) != Some("json") {
                continue;
            }
            if path.file_stem().and_then(|v| v.to_str()) == Some(keep) {
                continue;
            }
            paths.push(path);
        }
        // The kept record is not in `paths`, so it counts for one slot.
        let total = paths.len() + 1;
        if total <= self.max_records {
            return Ok(());
        }
        let evict = total - self.max_records;
        // Only now, and only because an eviction is actually happening, is the
        // parse worth paying for: terminality is the one fact the directory
        // cannot supply, and it is what orders the eviction.
        let now = now_secs();
        let grace = DEFAULT_CHECKPOINT_EVICT_GRACE.as_secs();
        let mut records: Vec<(PathBuf, bool, u64, bool)> = paths
            .into_iter()
            .map(|path| match self.load_path(&path) {
                Ok(Some(record)) => {
                    let terminal = record.status.is_terminal();
                    let ts = record.updated_unix_secs;
                    // A just-persisted in-flight record belongs to a concurrent
                    // open and sorts last. Terminal residue is never delayed:
                    // reclaiming it is the point of the cap.
                    let fresh = !terminal && now.saturating_sub(ts) < grace;
                    (path, terminal, ts, fresh)
                }
                // Corrupt or vanished: count it as the oldest terminal residue so
                // the cap can reclaim the slot rather than being wedged by it.
                Ok(None) | Err(_) => (path, true, 0, false),
            })
            .collect();
        // Terminal (0), then aged resumable (1), then in-grace resumable (2);
        // within each, oldest first. Fresh records are last, not skipped: a
        // store of 256 in-flight opens still accepts the 257th.
        records.sort_by(|a, b| {
            let rank = |terminal: bool, fresh: bool| -> u8 {
                if terminal {
                    0
                } else if fresh {
                    2
                } else {
                    1
                }
            };
            rank(a.1, a.3).cmp(&rank(b.1, b.3)).then(a.2.cmp(&b.2))
        });
        Self::reclaim_slots(records.into_iter().map(|(path, _, _, _)| path), evict)
    }

    /// Remove every record bound to one destination endpoint, ignoring the
    /// Free `needed` slots by deleting candidates in order, counting only the
    /// deletions THIS caller performed.
    ///
    /// The distinction is the whole function. A candidate that is already gone
    /// when the unlink runs was taken by a concurrent opener, and that opener
    /// took the slot for its own record: the file is gone, and no slot was
    /// freed for us. Counting it as ours is how the cap was exceeded.
    ///
    /// Two opens sharing a saturated store both scanned 256, both computed one
    /// eviction and both selected the same oldest record. One unlinked it, the
    /// other got `NotFound`, counted it, and wrote: 257 records in a store whose
    /// cap is 256, with a wider fan-out overshooting by more. Nothing reported
    /// it, because from inside each call the arithmetic was consistent.
    ///
    /// No lock is needed to fix it, and one was considered before being
    /// rejected. `unlink` IS the mutual exclusion: for a given path exactly one
    /// caller can succeed and every other gets `NotFound`, on Unix and on
    /// Windows alike, across processes and not merely across tasks. What was
    /// missing was not exclusion but bookkeeping: counting somebody else's
    /// success as our own. A lock file would add stale-lock recovery, a
    /// filesystem assumption and a new failure mode to buy a guarantee the
    /// kernel already gives. The GUI and the CLI running at once, which is the
    /// case that makes this real, are covered by the same argument.
    ///
    /// A stuck candidate (permissions, a Windows sharing violation, a read-only
    /// filesystem) is skipped rather than reselected forever, and the call fails
    /// only when the target cannot be met at all, which is the pre-existing
    /// behaviour and the reason this returns an error rather than shrugging.
    fn reclaim_slots(
        candidates: impl IntoIterator<Item = PathBuf>,
        needed: usize,
    ) -> Result<(), String> {
        let mut reclaimed = 0usize;
        let mut vanished = 0usize;
        let mut failures: Vec<String> = Vec::new();
        for path in candidates {
            if reclaimed == needed {
                break;
            }
            match fs::remove_file(&path) {
                Ok(()) => reclaimed += 1,
                // Gone before we got to it: somebody else's eviction, and
                // somebody else's slot. Move to the next candidate.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => vanished += 1,
                Err(e) => failures.push(format!("{}: {e}", path.display())),
            }
        }
        if reclaimed < needed {
            return Err(format!(
                "checkpoint cap reclaimed only {reclaimed} of {needed} records \
                 ({vanished} taken by a concurrent eviction): {}",
                failures.join("; ")
            ));
        }
        Ok(())
    }

    /// per-file remote path. This is the explicit, honest escape for a
    /// decommissioned server: the TTL scavenger only prunes a record when the
    /// same endpoint is revisited, so without this a server you stop using keeps
    /// its records forever. Returns the number of records removed.
    ///
    /// Reached from `aeroftp checkpoints forget`, paired with `endpoints()`
    /// behind `checkpoints list` because the four values below are matched
    /// exactly and nobody could otherwise supply them. There is deliberately no
    /// Tauri command: one existed briefly with nothing in the GUI calling it,
    /// which is an orphan export rather than a second way in.
    /// Every destination endpoint the store currently holds records for, with
    /// how many, newest activity first.
    ///
    /// `forget_endpoint` needs four exact strings to match on, and the provider
    /// field is a Debug-formatted enum rather than anything a user would guess.
    /// Without a way to read them back, the escape would be documented but
    /// unusable in practice, which is most of what was wrong with it.
    pub fn endpoints(&self) -> Result<Vec<(CheckpointDestinationIdentity, usize, u64)>, String> {
        let mut seen: Vec<(CheckpointDestinationIdentity, usize, u64)> = Vec::new();
        for entry in fs::read_dir(&self.dir)
            .map_err(|e| format!("cannot read transfer checkpoint directory: {e}"))?
        {
            let entry = entry.map_err(|e| format!("cannot read checkpoint entry: {e}"))?;
            let path = entry.path();
            if path.extension().and_then(|v| v.to_str()) != Some("json") {
                continue;
            }
            // Unreadable records are skipped rather than fatal, same rule as the
            // other readers: a listing must not be the one operation a corrupt
            // file can still break.
            let Ok(Some(record)) = self.load_path(&path) else {
                continue;
            };
            let d = &record.destination;
            match seen.iter_mut().find(|(id, _, _)| {
                id.provider == d.provider
                    && id.protocol == d.protocol
                    && id.host == d.host
                    && id.account == d.account
            }) {
                Some((_, count, newest)) => {
                    *count += 1;
                    *newest = (*newest).max(record.updated_unix_secs);
                }
                None => seen.push((
                    CheckpointDestinationIdentity {
                        remote_path: String::new(),
                        ..d.clone()
                    },
                    1,
                    record.updated_unix_secs,
                )),
            }
        }
        seen.sort_by_key(|entry| std::cmp::Reverse(entry.2));
        Ok(seen)
    }

    pub fn forget_endpoint(
        &self,
        provider: &str,
        protocol: &str,
        host: &str,
        account: &str,
    ) -> Result<usize, String> {
        let mut removed = 0usize;
        for entry in fs::read_dir(&self.dir)
            .map_err(|e| format!("cannot read transfer checkpoint directory: {e}"))?
        {
            let entry = entry.map_err(|e| format!("cannot read checkpoint entry: {e}"))?;
            let path = entry.path();
            if path.extension().and_then(|v| v.to_str()) != Some("json") {
                continue;
            }
            // Same rule as `stale_nonterminal`: an unreadable record must not
            // stop the sweep the user asked for. It cannot be matched against an
            // endpoint, so it is left for `enforce_cap` to reclaim under actual
            // capacity pressure. Deleting it here on sight would be tempting and
            // wrong: a transient EACCES or EMFILE produces the same error, and
            // destroying a valid resume record because the disk hiccuped costs
            // the user a large transfer.
            let record = match self.load_path(&path) {
                Ok(Some(record)) => record,
                Ok(None) => continue,
                Err(e) => {
                    tracing::warn!(
                        "[checkpoint] skipping unreadable record {}: {e}",
                        path.display()
                    );
                    continue;
                }
            };
            let d = &record.destination;
            if d.provider == provider
                && d.protocol == protocol
                && d.host == host
                && d.account == account
            {
                // Already gone is the end state this asked for, so the sweep is
                // idempotent: a concurrent cleanup must not make a retry fail on
                // a different file every time.
                match fs::remove_file(&path) {
                    Ok(()) => removed += 1,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => removed += 1,
                    Err(e) => return Err(format!("cannot remove transfer checkpoint: {e}")),
                }
            }
        }
        Ok(removed)
    }

    fn path_for(&self, transfer_key: &str) -> PathBuf {
        self.dir.join(format!("{transfer_key}.json"))
    }

    fn load_path(&self, path: &Path) -> Result<Option<MultipartCheckpoint>, String> {
        if !path.exists() {
            return Ok(None);
        }
        let data = fs::read(path).map_err(|e| format!("cannot read transfer checkpoint: {e}"))?;
        let mut record: MultipartCheckpoint = serde_json::from_slice(&data)
            .map_err(|e| format!("cannot parse transfer checkpoint: {e}"))?;
        migrate(&mut record)?;
        Ok(Some(record))
    }

    // Callers that serialize cross-process updates already hold `lock_key()`.
    // Never call `lock_key()` inside `persist` or `persist_unchecked` because
    // `flock` is non-reentrant across distinct file descriptors in one process.
    fn persist(&self, checkpoint: &MultipartCheckpoint) -> Result<(), String> {
        // Refuse to erase a persisted `finish_started = true` for the same
        // upload session via a stale non-clearing write.
        if !checkpoint.finish_started && checkpoint.upload_id.is_some() {
            let path = self.path_for(&checkpoint.transfer_key);
            if let Ok(Some(on_disk)) = self.load_path(&path) {
                if on_disk.finish_started && on_disk.upload_id == checkpoint.upload_id {
                    return Err(
                        "refused to overwrite a sent-finish marker for the same session"
                            .to_string(),
                    );
                }
            }
        }
        self.persist_unchecked(checkpoint)
    }

    fn persist_unchecked(&self, checkpoint: &MultipartCheckpoint) -> Result<(), String> {
        let data = serde_json::to_vec_pretty(checkpoint)
            .map_err(|e| format!("cannot serialize transfer checkpoint: {e}"))?;
        atomic_replace(&self.path_for(&checkpoint.transfer_key), &data)
    }
}

fn same_identity(a: &MultipartCheckpoint, b: &MultipartCheckpoint) -> bool {
    let file_id_compatible = match (a.source.file_id, b.source.file_id) {
        (Some(left), Some(right)) => {
            left == right
                || a.source.change_settled
                    && super::only_renumbered(
                        Path::new(&b.source.local_path),
                        a.source.changed_unix_nanos,
                        b.source.changed_unix_nanos,
                    )
        }
        _ => true,
    };
    a.transfer_key == b.transfer_key
        && a.source.local_path == b.source.local_path
        && a.source.size == b.source.size
        && a.source.modified_unix_nanos == b.source.modified_unix_nanos
        && file_id_compatible
        // Equality, so a record written before this field never matches a file
        // that has one: its parts may be of an older version. Where the file
        // system keeps no change time both sides are `None`, as before.
        && a.source.changed_unix_nanos == b.source.changed_unix_nanos
        && a.destination == b.destination
        && a.layout == b.layout
}

/// Pre-upgrade source key projection: keeps `transfer_key` stable for schema 3
/// checkpoints written before `file_id` existed. Identity mismatches between
/// known `file_id`s are still rejected by `same_identity` and `verify_against_source`,
/// unless the disk only renumbered the file.
/// The change time is left out as well, so a changed source finds the record it
/// replaces, with the provider session to abort.
#[derive(Serialize)]
struct KeySourceIdentity<'a> {
    local_path: &'a str,
    size: u64,
    modified_unix_nanos: Option<i128>,
}

pub(crate) fn transfer_key(
    source: &CheckpointSourceIdentity,
    destination: &CheckpointDestinationIdentity,
    layout: &CheckpointLayout,
) -> String {
    let key_source = KeySourceIdentity {
        local_path: &source.local_path,
        size: source.size,
        modified_unix_nanos: source.modified_unix_nanos,
    };
    let encoded = serde_json::to_vec(&(key_source, destination, layout))
        .expect("checkpoint identity is serializable");
    blake3::hash(&encoded).to_hex().to_string()
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn migrate(record: &mut MultipartCheckpoint) -> Result<(), String> {
    match record.schema_version {
        CHECKPOINT_SCHEMA_VERSION => Ok(()),
        3 => {
            // v3 has no finish marker. A missing field already deserialized
            // as false, so the session stays resumable. A record that says
            // finish was sent is schema 4: a schema 3 reader refuses that
            // version instead of ignoring the field and sending finish again.
            record.schema_version = CHECKPOINT_SCHEMA_VERSION;
            Ok(())
        }
        2 => {
            // v2 introduced PayloadComplete/Committed but had NO durable verify
            // step: provider-complete alone advanced a record to Committed. v3
            // inserts a mandatory Verified state before Committed. Migration must
            // never let an old record become Verified: no v2 status maps to
            // Verified, so a non-terminal v2 record stays exactly where it was
            // and must pass the real VerifyChecksum node before it can commit. A
            // v2 Committed record genuinely finished under v2 semantics, so it
            // stays terminal: open_or_create treats it as terminal and restarts
            // the transfer from a fresh session rather than trusting or reusing
            // the old one. Pure version bump; no status is rewritten.
            record.schema_version = CHECKPOINT_SCHEMA_VERSION;
            Ok(())
        }
        1 => {
            // v1 carried the same identity and receipts but did not distinguish
            // payload-complete from committed. It was never allowed to report
            // visible completion, therefore a legacy terminal is safely retried
            // as payload-complete; it never becomes Verified or Committed by
            // migration and must pass the real verify + commit nodes.
            if record.status == CheckpointStatus::Committed {
                record.status = CheckpointStatus::PayloadComplete;
            }
            record.schema_version = CHECKPOINT_SCHEMA_VERSION;
            Ok(())
        }
        version => Err(format!("unsupported transfer checkpoint schema {version}")),
    }
}

fn atomic_replace(path: &Path, data: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "checkpoint has no parent directory".to_string())?;
    fs::create_dir_all(parent).map_err(|e| format!("cannot create checkpoint parent: {e}"))?;
    let tmp = parent.join(format!(
        ".{}.{}.{}.tmp",
        path.file_name()
            .and_then(|v| v.to_str())
            .unwrap_or("checkpoint"),
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| format!("cannot create checkpoint temporary file: {e}"))?;
    file.write_all(data)
        .and_then(|_| file.sync_all())
        .map_err(|e| format!("cannot write transfer checkpoint: {e}"))?;
    drop(file);
    fs::rename(&tmp, path).map_err(|e| format!("cannot replace transfer checkpoint: {e}"))?;
    // Directory sync makes the rename durable on Unix. Some platforms reject
    // opening a directory as a file, where the atomic rename still remains the
    // correctness boundary and the next write repairs persistence.
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn source() -> CheckpointSourceIdentity {
        CheckpointSourceIdentity {
            local_path: "/tmp/source.bin".into(),
            size: 10,
            modified_unix_nanos: Some(7),
            file_id: None,
            changed_unix_nanos: Some(9),
            change_settled: true,
        }
    }
    fn destination() -> CheckpointDestinationIdentity {
        CheckpointDestinationIdentity {
            provider: "s3".into(),
            protocol: "s3".into(),
            host: "test".into(),
            account: "acct".into(),
            remote_path: "/out.bin".into(),
        }
    }
    fn layout() -> CheckpointLayout {
        CheckpointLayout {
            total_size: 10,
            total_parts: 3,
            preferred_part_size: 4,
        }
    }

    #[test]
    fn restart_reuses_receipts_and_exposes_only_missing_parts() {
        let temp = TempDir::new().unwrap();
        let store = TransferCheckpointStore::new(temp.path()).unwrap();
        let mut first = store
            .open_or_create(source(), destination(), layout())
            .unwrap()
            .checkpoint;
        store.begin(&mut first, "session-1".into()).unwrap();
        store
            .record_receipt(
                &mut first,
                CheckpointPartReceipt {
                    part_number: 1,
                    etag: "a".into(),
                },
            )
            .unwrap();
        store
            .record_receipt(
                &mut first,
                CheckpointPartReceipt {
                    part_number: 3,
                    etag: "c".into(),
                },
            )
            .unwrap();

        let resumed = store
            .open_or_create(source(), destination(), layout())
            .unwrap();
        assert!(resumed.resumed);
        assert_eq!(resumed.checkpoint.upload_id.as_deref(), Some("session-1"));
        assert_eq!(resumed.checkpoint.missing_parts(), vec![2]);
        assert_eq!(resumed.checkpoint.attempts, 2);
    }

    #[test]
    fn commit_requires_every_receipt_and_persists_terminal_fact() {
        let temp = TempDir::new().unwrap();
        let store = TransferCheckpointStore::new(temp.path()).unwrap();
        let mut record = store
            .open_or_create(source(), destination(), layout())
            .unwrap()
            .checkpoint;
        store.begin(&mut record, "session-1".into()).unwrap();
        assert!(store.mark_committed(&mut record).is_err());
        for part in 1..=3 {
            store
                .record_receipt(
                    &mut record,
                    CheckpointPartReceipt {
                        part_number: part,
                        etag: part.to_string(),
                    },
                )
                .unwrap();
        }
        // Fail-closed: an unverified payload cannot be committed.
        assert!(
            store.mark_committed(&mut record).is_err(),
            "commit must be blocked until the payload is durably verified"
        );
        assert_eq!(record.status, CheckpointStatus::PayloadComplete);
        store
            .mark_verified(&mut record)
            .expect("payload verifies once all receipts are present");
        assert_eq!(record.status, CheckpointStatus::Verified);
        store.mark_committed(&mut record).unwrap();
        assert_eq!(record.status, CheckpointStatus::Committed);
        let reopened = store
            .open_or_create(source(), destination(), layout())
            .unwrap();
        assert!(
            !reopened.resumed,
            "committed records are never blindly reported as complete after restart"
        );
    }

    /// Success writes Verified then Committed, in that order, and neither step
    /// can be skipped or reordered.
    #[test]
    fn verify_then_commit_is_ordered_and_neither_step_is_skippable() {
        let temp = TempDir::new().unwrap();
        let store = TransferCheckpointStore::new(temp.path()).unwrap();
        let mut record = store
            .open_or_create(source(), destination(), layout())
            .unwrap()
            .checkpoint;
        store.begin(&mut record, "session-1".into()).unwrap();
        for part in 1..=3 {
            store
                .record_receipt(
                    &mut record,
                    CheckpointPartReceipt {
                        part_number: part,
                        etag: part.to_string(),
                    },
                )
                .unwrap();
        }
        // Commit before verify is refused, leaving the record unchanged.
        assert!(store.mark_committed(&mut record).is_err());
        assert_eq!(record.status, CheckpointStatus::PayloadComplete);
        // Verify, then commit, in order.
        store.mark_verified(&mut record).unwrap();
        assert_eq!(record.status, CheckpointStatus::Verified);
        // Verify is idempotent (a resumed attempt may re-run it).
        store.mark_verified(&mut record).unwrap();
        assert_eq!(record.status, CheckpointStatus::Verified);
        store.mark_committed(&mut record).unwrap();
        assert_eq!(record.status, CheckpointStatus::Committed);
    }

    /// Truthful verification fails closed when the source changed under the
    /// transfer, and a failed verification never advances the record so commit
    /// stays blocked.
    #[test]
    fn verification_fails_closed_and_blocks_commit_when_source_changes() {
        let temp = TempDir::new().unwrap();
        let store = TransferCheckpointStore::new(temp.path()).unwrap();
        let mut record = store
            .open_or_create(source(), destination(), layout())
            .unwrap()
            .checkpoint;
        store.begin(&mut record, "session-1".into()).unwrap();
        for part in 1..=3 {
            store
                .record_receipt(
                    &mut record,
                    CheckpointPartReceipt {
                        part_number: part,
                        etag: part.to_string(),
                    },
                )
                .unwrap();
        }
        // source().size == 10 == layout().total_size. A same-size observation
        // verifies; a changed size or a vanished source does not.
        let matching = ObservedSource {
            exists: true,
            size: 10,
            modified_unix_nanos: Some(7),
            file_id: None,
        };
        assert!(record.verify_against_source(&matching).is_ok());

        let grew = ObservedSource {
            exists: true,
            size: 11,
            modified_unix_nanos: Some(7),
            file_id: None,
        };
        assert!(record.verify_against_source(&grew).is_err());
        let vanished = ObservedSource {
            exists: false,
            size: 10,
            modified_unix_nanos: Some(7),
            file_id: None,
        };
        assert!(record.verify_against_source(&vanished).is_err());
        let retouched = ObservedSource {
            exists: true,
            size: 10,
            modified_unix_nanos: Some(9),
            file_id: None,
        };
        let replaced = ObservedSource {
            exists: true,
            size: 10,
            modified_unix_nanos: Some(7),
            file_id: Some((1, 2)),
        };
        assert!(record.verify_against_source(&retouched).is_err());
        let mut identified = record.clone();
        identified.source.file_id = Some((1, 1));
        assert!(identified.verify_against_source(&replaced).is_err());
        let unverified_id = ObservedSource {
            exists: true,
            size: 10,
            modified_unix_nanos: Some(7),
            file_id: None,
        };
        assert!(
            identified.verify_against_source(&unverified_id).is_err(),
            "missing observed file_id must fail closed when recorded file_id is present"
        );

        // The record is still only PayloadComplete, so commit remains blocked.
        assert_eq!(record.status, CheckpointStatus::PayloadComplete);
        assert!(store.mark_committed(&mut record).is_err());
    }

    /// Parts already sent are used again only for a source unchanged since. A
    /// later change time, or a record that holds none, starts a new session
    /// and hands back the old one, whose parts would otherwise stay on the
    /// server with no record naming them. A session whose finish was sent is
    /// not handed back: aborting it could remove the finished file.
    #[test]
    fn a_source_changed_since_starts_again_and_gives_up_the_old_session() {
        for (case, recorded, now, finish_sent, resumed) in [
            ("unchanged", Some(9), Some(9), false, true),
            ("no change time on this disk", None, None, false, true),
            ("edited in place", Some(9), Some(10), false, false),
            ("older record", None, Some(9), false, false),
            ("finish sent", Some(9), Some(10), true, false),
        ] {
            let dir = TempDir::new().unwrap();
            let store = TransferCheckpointStore::new(dir.path()).unwrap();
            let at = |changed_unix_nanos| CheckpointSourceIdentity {
                changed_unix_nanos,
                ..source()
            };
            let mut first = store
                .open_or_create(at(recorded), destination(), layout())
                .unwrap();
            store
                .begin(&mut first.checkpoint, "session-1".to_string())
                .unwrap();
            if finish_sent {
                store.mark_finish_started(&mut first.checkpoint).unwrap();
            }
            let again = store
                .open_or_create(at(now), destination(), layout())
                .unwrap();
            assert_eq!(again.resumed, resumed, "{case}");
            let handed_back = (!resumed && !finish_sent).then(|| "session-1".to_string());
            assert_eq!(again.superseded_upload_id, handed_back, "{case}");
            let kept = resumed.then(|| "session-1".to_string());
            assert_eq!(again.checkpoint.upload_id, kept, "{case}");
        }
    }

    /// A disk that gives the file another number by itself loses no part
    /// already sent: size and both times say it is the same file. The record
    /// then holds the new number, which the next parts are checked against.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_file_the_disk_renumbered_keeps_its_session() {
        let dir = TempDir::new().unwrap();
        let store = TransferCheckpointStore::new(dir.path()).unwrap();
        let at = |file_id, changed_unix_nanos| CheckpointSourceIdentity {
            local_path: dir.path().to_string_lossy().into_owned(),
            file_id: Some(file_id),
            changed_unix_nanos,
            ..source()
        };
        let mut first = store
            .open_or_create(at((7, 42), Some(9)), destination(), layout())
            .unwrap();
        store
            .begin(&mut first.checkpoint, "session-1".to_string())
            .unwrap();

        let mut recent = first.checkpoint.clone();
        recent.source.change_settled = false;
        let mut later = first.checkpoint.clone();
        later.source.file_id = Some((7, 99));
        assert!(!same_identity(&recent, &later));
        assert!(same_identity(&first.checkpoint, &later));
        let renumbered = store
            .open_or_create(at((7, 99), Some(9)), destination(), layout())
            .unwrap();
        assert!(renumbered.resumed, "the parts sent were given up");
        assert_eq!(renumbered.checkpoint.source.file_id, Some((7, 99)));
        let replaced = store
            .open_or_create(at((7, 42), Some(10)), destination(), layout())
            .unwrap();
        assert!(!replaced.resumed, "the parts of another file were kept");
    }

    #[test]
    fn only_one_runner_can_replace_or_scavenge_a_session() {
        let dir = TempDir::new().unwrap();
        let store = TransferCheckpointStore::new(dir.path()).unwrap();
        let other = TransferCheckpointStore::new(dir.path()).unwrap();
        let mut row = store
            .open_or_create(source(), destination(), layout())
            .unwrap()
            .checkpoint;
        let old = row.clone();
        let lease = store.try_run(&row.transfer_key).unwrap().unwrap();
        assert!(other.try_run(&row.transfer_key).unwrap().is_none());
        assert!(other.claim_stale(&row).unwrap().is_none());
        store.begin(&mut row, "owned".into()).unwrap();
        drop(lease);
        assert!(other.claim_stale(&old).unwrap().is_none());
        assert!(other.try_run(&row.transfer_key).unwrap().is_some());
    }

    /// A record written before the change time was kept still parses.
    #[test]
    fn a_source_recorded_without_a_change_time_is_read_as_unknown() {
        let mut json = serde_json::to_value(source()).unwrap();
        json.as_object_mut().unwrap().remove("changed_unix_nanos");
        let old: CheckpointSourceIdentity = serde_json::from_value(json).unwrap();
        assert_eq!(old.changed_unix_nanos, None);
        assert_eq!(
            transfer_key(&old, &destination(), &layout()),
            transfer_key(&source(), &destination(), &layout())
        );
    }

    /// Times before 1970 stay apart from each other and from no time at all,
    /// through the stored record too: they used to read as the same `None`,
    /// which a record written then still holds.
    #[test]
    fn times_before_1970_are_told_apart() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("old.bin");
        let file = fs::File::create(&path).unwrap();
        let read = |secs: u64| {
            file.set_modified(UNIX_EPOCH - Duration::from_secs(secs))
                .unwrap();
            modified_unix_nanos(&fs::metadata(&path).unwrap())
        };
        assert_eq!(read(100), Some(-100_000_000_000));
        assert_eq!(read(200), Some(-200_000_000_000));
        assert_eq!(read(0), Some(0));

        let mut old = source();
        old.modified_unix_nanos = Some(-100_000_000_000);
        let json = serde_json::to_string(&old).unwrap();
        assert_eq!(
            serde_json::from_str::<CheckpointSourceIdentity>(&json).unwrap(),
            old
        );
        let mut before_the_field_was_signed = source();
        before_the_field_was_signed.modified_unix_nanos = None;
        assert_ne!(
            transfer_key(&old, &destination(), &layout()),
            transfer_key(&before_the_field_was_signed, &destination(), &layout())
        );
    }

    /// A crash between verify and commit is safe: the persisted Verified record
    /// is resumable (not terminal), reopens without discarding receipts, and can
    /// be re-verified then committed. A committed record restarts fresh.
    #[test]
    fn crash_between_verify_and_commit_is_resumable_and_safe() {
        let temp = TempDir::new().unwrap();
        let store = TransferCheckpointStore::new(temp.path()).unwrap();
        let mut record = store
            .open_or_create(source(), destination(), layout())
            .unwrap()
            .checkpoint;
        store.begin(&mut record, "session-1".into()).unwrap();
        for part in 1..=3 {
            store
                .record_receipt(
                    &mut record,
                    CheckpointPartReceipt {
                        part_number: part,
                        etag: part.to_string(),
                    },
                )
                .unwrap();
        }
        store.mark_verified(&mut record).unwrap();
        assert_eq!(record.status, CheckpointStatus::Verified);
        assert!(
            record.is_resumable(),
            "a verified-but-uncommitted record resumes"
        );

        // Simulate a crash before commit: reopen from disk.
        let reopened = store
            .open_or_create(source(), destination(), layout())
            .unwrap();
        assert!(reopened.resumed);
        let mut resumed = reopened.checkpoint;
        assert_eq!(
            resumed.missing_parts(),
            Vec::<u32>::new(),
            "no part is re-uploaded on resume"
        );
        // Reopening rewinds the durable status to Transferring: the verified fact
        // is re-derived, never trusted across the restart.
        assert_eq!(resumed.status, CheckpointStatus::Transferring);
        store.mark_verified(&mut resumed).unwrap();
        store.mark_committed(&mut resumed).unwrap();
        assert_eq!(resumed.status, CheckpointStatus::Committed);

        // A committed record restarts completely fresh (new session).
        let after_commit = store
            .open_or_create(source(), destination(), layout())
            .unwrap();
        assert!(!after_commit.resumed);
        assert!(after_commit.checkpoint.receipts.is_empty());
    }

    /// A v2 record migrates with a pure version bump: a non-terminal v2 record
    /// keeps its exact status (it is NOT promoted to Verified or Committed and
    /// must pass the real verify + commit nodes), and a v2 Committed record
    /// stays terminal so its transfer restarts from a fresh session.
    #[test]
    fn schema_v2_migrates_without_manufacturing_verified_or_committed() {
        let temp = TempDir::new().unwrap();
        let store = TransferCheckpointStore::new(temp.path()).unwrap();

        // v2 payload-complete record: stays payload-complete after migration.
        let mut payload = MultipartCheckpoint::fresh(source(), destination(), layout());
        payload.schema_version = 2;
        payload.upload_id = Some("v2-session".into());
        for part in 1..=3 {
            payload.receipts.insert(
                part,
                CheckpointPartReceipt {
                    part_number: part,
                    etag: part.to_string(),
                },
            );
        }
        payload.status = CheckpointStatus::PayloadComplete;
        let path = store.path_for(&payload.transfer_key);
        fs::write(&path, serde_json::to_vec(&payload).unwrap()).unwrap();
        let migrated = store.load_path(&path).unwrap().unwrap();
        assert_eq!(migrated.schema_version, CHECKPOINT_SCHEMA_VERSION);
        assert_eq!(
            migrated.status,
            CheckpointStatus::PayloadComplete,
            "a v2 payload-complete record is never promoted by migration"
        );

        // v2 committed record: stays terminal, so a reopen starts fresh.
        let mut committed = MultipartCheckpoint::fresh(source(), destination(), layout());
        committed.schema_version = 2;
        committed.status = CheckpointStatus::Committed;
        let cpath = store.path_for(&committed.transfer_key);
        fs::write(&cpath, serde_json::to_vec(&committed).unwrap()).unwrap();
        let migrated_committed = store.load_path(&cpath).unwrap().unwrap();
        assert_eq!(migrated_committed.schema_version, CHECKPOINT_SCHEMA_VERSION);
        assert_eq!(migrated_committed.status, CheckpointStatus::Committed);
        let reopened = store
            .open_or_create(source(), destination(), layout())
            .unwrap();
        assert!(
            !reopened.resumed,
            "a migrated committed record restarts from a fresh session"
        );
    }

    /// Schema 3 is the last reader that has no finish marker. It loads 1, 2
    /// and 3, and refuses anything later. Schema 4 is that refusal: a
    /// downgrade must not ignore `finish_started` and send finish again.
    fn schema_3_reader_loads(version: u32) -> bool {
        matches!(version, 1..=3)
    }

    #[test]
    fn a_schema_3_record_stays_resumable_and_a_sent_finish_is_schema_4() {
        let temp = TempDir::new().unwrap();
        let store = TransferCheckpointStore::new(temp.path()).unwrap();
        // Write a genuine pre-upgrade schema 3 record: key computed without
        // `file_id`, and no `file_id` or `finish_started` fields on disk.
        let mut identified_source = source();
        identified_source.file_id = Some((7, 42));
        let mut record = store
            .open_or_create(source(), destination(), layout())
            .unwrap()
            .checkpoint;
        store.begin(&mut record, "session-1".into()).unwrap();
        let path = store.path_for(&record.transfer_key);
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value["schema_version"] = serde_json::json!(3);
        value.as_object_mut().unwrap().remove("finish_started");
        value["source"].as_object_mut().unwrap().remove("file_id");
        fs::write(&path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();

        // Reopening after upgrade with a live `file_id` must find and resume
        // the pre-upgrade schema 3 record and backfill its `file_id`.
        let reopened = store
            .open_or_create(identified_source.clone(), destination(), layout())
            .unwrap();
        assert!(reopened.resumed, "a schema 3 session is still resumable");
        assert!(!reopened.checkpoint.finish_started);
        assert_eq!(reopened.checkpoint.upload_id.as_deref(), Some("session-1"));
        assert_eq!(reopened.checkpoint.source.file_id, Some((7, 42)));
        assert_eq!(
            reopened.checkpoint.schema_version,
            CHECKPOINT_SCHEMA_VERSION
        );

        // Once pinned to `(7, 42)`, a different file at the same path/size/mtime
        // must be rejected and start a fresh checkpoint.
        let mut replaced_source = source();
        replaced_source.file_id = Some((7, 99));
        let fresh_after_replace = store
            .open_or_create(replaced_source, destination(), layout())
            .unwrap();
        assert!(
            !fresh_after_replace.resumed,
            "a mismatched file_id must start a fresh checkpoint"
        );
        assert!(fresh_after_replace.checkpoint.upload_id.is_none());

        let mut marked = reopened.checkpoint;
        store.mark_finish_started(&mut marked).unwrap();
        let on_disk: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(on_disk["schema_version"], 4);
        assert_eq!(on_disk["finish_started"], true);
        assert!(
            !schema_3_reader_loads(4),
            "the schema 3 reader must refuse a finish that may already be stored"
        );
        assert!(schema_3_reader_loads(3));
    }

    #[test]
    fn stale_open_cannot_erase_a_sent_finish_marker() {
        let temp = TempDir::new().unwrap();
        let store = TransferCheckpointStore::new(temp.path()).unwrap();
        let mut session_a = store
            .open_or_create(source(), destination(), layout())
            .unwrap()
            .checkpoint;
        store.begin(&mut session_a, "session-race".into()).unwrap();

        // Simulate a stale copy captured before process A sets `finish_started`.
        let stale_b = session_a.clone();
        store.mark_finish_started(&mut session_a).unwrap();

        // A stale write for the same session must be refused rather than
        // clearing `finish_started`.
        let err = store
            .persist(&stale_b)
            .expect_err("stale write must not erase finish_started");
        assert!(err.contains("sent-finish marker"), "{err}");

        // A subsequent `open_or_create` must still see `finish_started == true`
        // and refuse to resume the old session.
        let reopened = store
            .open_or_create(source(), destination(), layout())
            .unwrap();
        assert!(
            !reopened.resumed,
            "a session with finish_started must never become resumable again"
        );
        assert!(reopened.checkpoint.upload_id.is_none());
    }

    #[test]
    fn mismatched_identity_starts_fresh_and_never_reuses_receipts() {
        let temp = TempDir::new().unwrap();
        let store = TransferCheckpointStore::new(temp.path()).unwrap();
        let mut record = store
            .open_or_create(source(), destination(), layout())
            .unwrap()
            .checkpoint;
        store.begin(&mut record, "session-1".into()).unwrap();
        store
            .record_receipt(
                &mut record,
                CheckpointPartReceipt {
                    part_number: 1,
                    etag: "a".into(),
                },
            )
            .unwrap();
        let mut changed = destination();
        changed.remote_path = "/other.bin".into();
        let opened = store.open_or_create(source(), changed, layout()).unwrap();
        assert!(!opened.resumed);
        assert!(opened.checkpoint.receipts.is_empty());
    }

    #[test]
    fn schema_v1_migrates_without_trusting_legacy_terminal() {
        let temp = TempDir::new().unwrap();
        let store = TransferCheckpointStore::new(temp.path()).unwrap();
        let mut record = MultipartCheckpoint::fresh(source(), destination(), layout());
        record.schema_version = 1;
        record.status = CheckpointStatus::Committed;
        let path = store.path_for(&record.transfer_key);
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        let migrated = store.load_path(&path).unwrap().unwrap();
        assert_eq!(migrated.schema_version, CHECKPOINT_SCHEMA_VERSION);
        assert_eq!(migrated.status, CheckpointStatus::PayloadComplete);
    }

    #[test]
    fn stale_scavenger_returns_only_expired_nonterminal_records() {
        let temp = TempDir::new().unwrap();
        let store = TransferCheckpointStore::with_ttl(temp.path(), Duration::from_secs(1)).unwrap();
        let mut record = store
            .open_or_create(source(), destination(), layout())
            .unwrap()
            .checkpoint;
        store.begin(&mut record, "session-1".into()).unwrap();
        record.updated_unix_secs = now_secs().saturating_sub(2);
        store.persist(&record).unwrap();
        assert_eq!(store.stale_nonterminal().unwrap().len(), 1);
        store.remove(&record.transfer_key).unwrap();
        assert!(store.stale_nonterminal().unwrap().is_empty());
    }

    /// A session started when a source dated before 1970 was recorded without
    /// a time is not adopted, since that time tells no version, but it still
    /// reaches the cleanup that aborts it on the server.
    #[test]
    fn a_session_recorded_without_a_time_is_cleaned_up() {
        let temp = TempDir::new().unwrap();
        let store = TransferCheckpointStore::with_ttl(temp.path(), Duration::from_secs(1)).unwrap();
        let mut undated = source();
        undated.modified_unix_nanos = None;
        let mut record = store
            .open_or_create(undated.clone(), destination(), layout())
            .unwrap()
            .checkpoint;
        store.begin(&mut record, "session-1".into()).unwrap();
        record.updated_unix_secs = now_secs().saturating_sub(2);
        store.persist(&record).unwrap();

        let mut dated = undated;
        dated.modified_unix_nanos = Some(-100_000_000_000);
        let reopened = store
            .open_or_create(dated, destination(), layout())
            .unwrap();
        assert!(!reopened.resumed);
        assert!(store
            .stale_nonterminal()
            .unwrap()
            .iter()
            .any(|stale| stale.upload_id.as_deref() == Some("session-1")));
    }

    #[test]
    fn a_finish_that_was_started_is_not_resumed() {
        let temp = TempDir::new().unwrap();
        let store = TransferCheckpointStore::with_ttl(temp.path(), Duration::from_secs(1)).unwrap();
        let mut record = store
            .open_or_create(source(), destination(), layout())
            .unwrap()
            .checkpoint;
        store.begin(&mut record, "session-1".into()).unwrap();
        store.mark_finish_started(&mut record).unwrap();
        assert!(record.finish_started);
        record.updated_unix_secs = now_secs().saturating_sub(5);
        store.persist(&record).unwrap();
        assert!(
            store.stale_nonterminal().unwrap().is_empty(),
            "a finish already sent must not be aborted as stale"
        );
        let reopened = store
            .open_or_create(source(), destination(), layout())
            .unwrap();
        assert!(!reopened.resumed, "the old session must not be restored");
        assert!(reopened.checkpoint.upload_id.is_none());
    }

    #[cfg(unix)]
    fn set_mode(path: &std::path::Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(mode);
        fs::set_permissions(path, perms).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_journal_reports_a_failed_checkpoint_delete() {
        let temp = TempDir::new().unwrap();
        let store = TransferCheckpointStore::new(temp.path()).unwrap();
        let mut record = store
            .open_or_create(source(), destination(), layout())
            .unwrap()
            .checkpoint;
        store.begin(&mut record, "session-1".into()).unwrap();
        store.mark_finish_started(&mut record).unwrap();
        set_mode(temp.path(), 0o555);
        let removed = store.remove(&record.transfer_key);
        set_mode(temp.path(), 0o755);
        assert!(
            removed.is_err(),
            "a read-only journal must report the delete: {removed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_finish_marker_leaves_the_resumable_checkpoint() {
        let temp = TempDir::new().unwrap();
        let store = TransferCheckpointStore::new(temp.path()).unwrap();
        let mut record = store
            .open_or_create(source(), destination(), layout())
            .unwrap()
            .checkpoint;
        store.begin(&mut record, "session-1".into()).unwrap();
        set_mode(temp.path(), 0o555);
        let marked = store.mark_finish_started(&mut record);
        set_mode(temp.path(), 0o755);
        assert!(marked.is_err(), "the journal write must fail: {marked:?}");
        assert!(
            !record.finish_started,
            "a failed write must not mark the live record"
        );
        let reopened = store
            .open_or_create(source(), destination(), layout())
            .unwrap();
        assert!(reopened.resumed, "the session must still be resumable");
        assert_eq!(reopened.checkpoint.upload_id.as_deref(), Some("session-1"));
        assert!(!reopened.checkpoint.finish_started);
    }

    fn present_keys(dir: &Path) -> std::collections::HashSet<String> {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|v| v.to_str()) == Some("json"))
            .filter_map(|e| {
                e.path()
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(str::to_string)
            })
            .collect()
    }

    fn record_at(remote: &str, status: CheckpointStatus, ts: u64) -> MultipartCheckpoint {
        let dest = CheckpointDestinationIdentity {
            remote_path: remote.into(),
            ..destination()
        };
        let mut rec = MultipartCheckpoint::fresh(source(), dest, layout());
        rec.status = status;
        rec.updated_unix_secs = ts;
        rec
    }

    #[test]
    fn cap_evicts_oldest_resumable_and_never_the_opening_record() {
        let temp = TempDir::new().unwrap();
        let store =
            TransferCheckpointStore::with_limits(temp.path(), DEFAULT_CHECKPOINT_TTL, 3).unwrap();
        // Five distinct resumable records, strictly ageing oldest to newest.
        let keys: Vec<String> = (0..5u64)
            .map(|i| {
                let rec = record_at(
                    &format!("/f{i}.bin"),
                    CheckpointStatus::Transferring,
                    1000 + i,
                );
                store.persist(&rec).unwrap();
                rec.transfer_key
            })
            .collect();
        // The record being opened is the OLDEST, yet the cap must spare it.
        store.enforce_cap(&keys[0]).unwrap();
        let present = present_keys(temp.path());
        assert_eq!(present.len(), 3);
        assert!(
            present.contains(&keys[0]),
            "opening record is never evicted"
        );
        assert!(present.contains(&keys[4]));
        assert!(present.contains(&keys[3]));
        assert!(!present.contains(&keys[1]));
        assert!(!present.contains(&keys[2]));
    }

    /// The deterministic pin: a candidate that is already gone did not free a
    /// slot for THIS caller, so it must not be counted as one.
    ///
    /// This is the whole defect in one call. The eviction loop treated
    /// `NotFound` as a success, with a comment saying it was "the desired end
    /// state": true of the file, false of the slot. The file was taken by a
    /// concurrent opener that then used the slot for its own record, so the
    /// caller that merely watched it disappear wrote on top of a full store.
    ///
    /// Run against the previous behaviour, `first` survives and nothing is
    /// reclaimed, because the loop stops as soon as it has counted one.
    #[test]
    fn a_vanished_candidate_does_not_count_as_a_slot_we_freed() {
        let temp = TempDir::new().unwrap();
        let taken_by_someone_else = temp.path().join("already-evicted.json");
        let first = temp.path().join("first.json");
        let second = temp.path().join("second.json");
        fs::write(&first, b"{}").unwrap();
        fs::write(&second, b"{}").unwrap();

        TransferCheckpointStore::reclaim_slots(
            [taken_by_someone_else.clone(), first.clone(), second.clone()],
            1,
        )
        .unwrap();

        assert!(
            !first.exists(),
            "the vanished candidate was counted as ours and no slot was actually freed",
        );
        assert!(
            second.exists(),
            "only the one slot that was needed should be reclaimed",
        );
    }

    /// And the failure is reported rather than hidden when the candidates run
    /// out: a store whose only candidates were taken by other openers cannot
    /// grow, and saying so is the contract `enforce_cap` already had.
    #[test]
    fn reclaiming_nothing_is_an_error_and_names_the_reason() {
        let temp = TempDir::new().unwrap();
        let gone = temp.path().join("gone.json");
        let err = TransferCheckpointStore::reclaim_slots([gone], 1).unwrap_err();
        assert!(
            err.contains("reclaimed only 0 of 1"),
            "the error must say how far it got: {err}",
        );
        assert!(
            err.contains("concurrent eviction"),
            "and why, so the next reader is not left guessing: {err}",
        );
    }

    /// What this PR does NOT close, stated as a test would have to be honest
    /// about it rather than left for the next reader to find.
    ///
    /// The counting fix guarantees that each caller frees its OWN slot. It does
    /// not close the window between one caller's delete and its write: a caller
    /// scanning inside it reads capacity that is already spoken for, evicts
    /// nothing and writes, and the store ends one over the cap. That window
    /// exists on `main` today and is unchanged here.
    ///
    /// A concurrency test was written for it and then removed rather than
    /// weakened. It could not distinguish the fixed case from the broken one,
    /// because both overshoot by exactly one and the interleaving cannot be
    /// forced from outside: an assertion that passes either way is decoration,
    /// and decoration in a test file is worse than an absence, because it reads
    /// as coverage. Closing the window needs an exclusive reservation
    /// (`create_new` on the record path, so exactly one opener creates it and
    /// the other takes the resume path it already has), which is a change to
    /// the admission control flow and belongs in its own PR with its own tests.
    /// See `BATON-checkpoint-exclusive-reservation.md`.

    #[test]
    fn cap_evicts_terminal_residue_before_a_newer_resumable() {
        let temp = TempDir::new().unwrap();
        let store =
            TransferCheckpointStore::with_limits(temp.path(), DEFAULT_CHECKPOINT_TTL, 2).unwrap();
        // A committed record that is the NEWEST by time, plus two older resumable
        // records. The cap must still drop the terminal one first.
        let terminal = record_at("/done.bin", CheckpointStatus::Committed, 9000);
        let resumable_old = record_at("/old.bin", CheckpointStatus::Transferring, 1000);
        let resumable_new = record_at("/new.bin", CheckpointStatus::Transferring, 2000);
        for r in [&terminal, &resumable_old, &resumable_new] {
            store.persist(r).unwrap();
        }
        // Opening a fourth, never-persisted key: three on disk, cap 2, evict two.
        store.enforce_cap("opening-key-not-on-disk").unwrap();
        let present = present_keys(temp.path());
        assert_eq!(present.len(), 1);
        assert!(present.contains(&resumable_new.transfer_key));
        assert!(!present.contains(&terminal.transfer_key));
        assert!(!present.contains(&resumable_old.transfer_key));
    }

    /// R-01. When an older occupant exists, a concurrent open must evict that
    /// one rather than a sibling still inside the grace window.
    #[test]
    fn cap_prefers_an_old_record_over_a_fresh_sibling() {
        let temp = TempDir::new().unwrap();
        let store =
            TransferCheckpointStore::with_limits(temp.path(), DEFAULT_CHECKPOINT_TTL, 2).unwrap();
        let now = now_secs();
        let aged = now.saturating_sub(DEFAULT_CHECKPOINT_EVICT_GRACE.as_secs() + 1);
        let old = record_at("/old.bin", CheckpointStatus::Transferring, aged);
        let fresh = record_at("/fresh.bin", CheckpointStatus::Transferring, now);
        store.persist(&old).unwrap();
        store.persist(&fresh).unwrap();
        store
            .enforce_cap("opening-key-not-on-disk")
            .expect("cap must still hold");
        let present = present_keys(temp.path());
        assert_eq!(present.len(), 1);
        assert!(
            present.contains(&fresh.transfer_key),
            "the in-grace sibling is not the first pick"
        );
        assert!(!present.contains(&old.transfer_key));
    }

    /// A DAG fan-out that fills the cap with in-flight records inside the
    /// grace window must still accept the next open. The cap holds by
    /// dropping the oldest occupant, which is the documented cost; the open
    /// itself must not fail.
    #[test]
    fn cap_still_holds_when_every_occupant_is_within_grace() {
        let temp = TempDir::new().unwrap();
        let store =
            TransferCheckpointStore::with_limits(temp.path(), DEFAULT_CHECKPOINT_TTL, 2).unwrap();
        let now = now_secs();
        let older = record_at(
            "/a.bin",
            CheckpointStatus::Transferring,
            now.saturating_sub(1),
        );
        let newer = record_at("/b.bin", CheckpointStatus::Transferring, now);
        store.persist(&older).unwrap();
        store.persist(&newer).unwrap();
        store
            .enforce_cap("opening-key-not-on-disk")
            .expect("a full store of fresh records must not refuse the next open");
        let present = present_keys(temp.path());
        assert_eq!(present.len(), 1, "the cap still holds");
        assert!(present.contains(&newer.transfer_key));
        assert!(!present.contains(&older.transfer_key));
    }

    /// A commit that just finished is residue, not an in-flight opener. The
    /// grace window does not protect it.
    #[test]
    fn cap_still_evicts_fresh_terminal_residue() {
        let temp = TempDir::new().unwrap();
        let store =
            TransferCheckpointStore::with_limits(temp.path(), DEFAULT_CHECKPOINT_TTL, 2).unwrap();
        let now = now_secs();
        let terminal = record_at("/done.bin", CheckpointStatus::Committed, now);
        let live = record_at("/live.bin", CheckpointStatus::Transferring, now);
        store.persist(&terminal).unwrap();
        store.persist(&live).unwrap();
        store
            .enforce_cap("opening-key-not-on-disk")
            .expect("terminal residue must still be reclaimable");
        let present = present_keys(temp.path());
        assert_eq!(present.len(), 1);
        assert!(present.contains(&live.transfer_key));
        assert!(!present.contains(&terminal.transfer_key));
    }

    #[test]
    fn cap_evicts_a_resumable_record_once_the_grace_expires() {
        let temp = TempDir::new().unwrap();
        let store =
            TransferCheckpointStore::with_limits(temp.path(), DEFAULT_CHECKPOINT_TTL, 2).unwrap();
        let expired = now_secs().saturating_sub(DEFAULT_CHECKPOINT_EVICT_GRACE.as_secs() + 1);
        let older = record_at("/old.bin", CheckpointStatus::Transferring, expired - 10);
        let newer = record_at("/new.bin", CheckpointStatus::Transferring, expired);
        store.persist(&older).unwrap();
        store.persist(&newer).unwrap();
        store
            .enforce_cap("opening-key-not-on-disk")
            .expect("expired records are ordinary eviction candidates");
        let present = present_keys(temp.path());
        assert_eq!(present.len(), 1);
        assert!(present.contains(&newer.transfer_key));
        assert!(!present.contains(&older.transfer_key));
    }

    /// Pre-tag audit. Making the cap fail loudly created a worse failure than
    /// the one it fixed: the record was persisted FIRST, so a store that could
    /// not evict returned an error to the caller with the new record already on
    /// disk, growing past the cap in the very call that reported it could not
    /// hold it. And `open_or_create` was the one reader still propagating a read
    /// error, so an unreadable record under this transfer's own key failed the
    /// transfer instead of starting a fresh one.
    #[test]
    fn an_unreadable_own_record_starts_fresh_instead_of_failing() {
        let temp = TempDir::new().unwrap();
        let store = TransferCheckpointStore::new(temp.path()).unwrap();
        let fresh = MultipartCheckpoint::fresh(source(), destination(), layout());
        let path = store.path_for(&fresh.transfer_key);
        // A record written by a schema this build refuses, under the key this
        // transfer is about to use.
        fs::write(&path, br#"{"schema_version":99,"transfer_key":"x"}"#).unwrap();

        let opened = store
            .open_or_create(source(), destination(), layout())
            .expect("an unreadable own record must not fail the transfer");
        assert!(!opened.resumed, "there is nothing to resume from");
        // And it was replaced, not left to wedge the next attempt too.
        let reread = store.load_path(&path).expect("now readable");
        assert!(reread.is_some());
    }

    /// The store survives installs, so a user who downgrades after a bad release
    /// meets a record written by a schema this build refuses. `stale_nonterminal`
    /// runs at the start of EVERY multipart transfer and used to propagate that
    /// error, so one unreadable file failed every upload to every provider, and
    /// `enforce_cap`, which reclaims such records, runs afterwards and was never
    /// reached. Unreadable means not resumable, which is all this is asked.
    #[test]
    fn one_unreadable_record_does_not_fail_every_transfer() {
        let temp = TempDir::new().unwrap();
        let store = TransferCheckpointStore::new(temp.path()).unwrap();
        let good = store
            .open_or_create(source(), destination(), layout())
            .unwrap()
            .checkpoint;
        // A record from a schema this build does not know, plus outright garbage.
        fs::write(
            temp.path().join("future.json"),
            br#"{"schema_version":99,"transfer_key":"future"}"#,
        )
        .unwrap();
        fs::write(temp.path().join("garbage.json"), b"not json at all").unwrap();

        let stale = store
            .stale_nonterminal()
            .expect("must not fail the transfer");
        assert!(stale.iter().all(|r| r.transfer_key != "future"));

        // The sweep must not abort on them either, and must still remove the
        // records it was asked about.
        let removed = store.forget_endpoint("s3", "s3", "test", "acct").unwrap();
        assert_eq!(removed, 1, "the readable matching record must be removed");
        assert!(!store.path_for(&good.transfer_key).exists());
        // The unreadable ones are left for the cap, not deleted on sight: a
        // transient EACCES looks identical and must not destroy a resume record.
        assert!(temp.path().join("future.json").exists());
    }

    /// The cap advertises a hard bound. Ignoring every unlink error made it a
    /// claim instead: an undeletable oldest candidate was reselected forever
    /// while new records kept being accepted.
    #[test]
    fn the_cap_reports_when_it_cannot_evict_enough() {
        let temp = TempDir::new().unwrap();
        let store = TransferCheckpointStore::with_limits(
            temp.path(),
            std::time::Duration::from_secs(3600),
            2,
        )
        .unwrap();
        for p in ["/a.bin", "/b.bin"] {
            let dest = CheckpointDestinationIdentity {
                remote_path: p.into(),
                ..destination()
            };
            let mut rec = store
                .open_or_create(source(), dest, layout())
                .unwrap()
                .checkpoint;
            // Age them past the grace window so this test is about unlink
            // success, not about protecting a concurrent opener.
            rec.updated_unix_secs = now_secs()
                .saturating_sub(DEFAULT_CHECKPOINT_EVICT_GRACE.as_secs().saturating_add(1));
            store.persist(&rec).unwrap();
        }
        // A third open must evict one and succeed while the directory is writable.
        let dest = CheckpointDestinationIdentity {
            remote_path: "/c.bin".into(),
            ..destination()
        };
        store
            .open_or_create(source(), dest, layout())
            .expect("eviction must succeed on a writable store");
        // The cap bounds records, so count records: the stripe `.lock` files
        // beside them are not checkpoints and every store scan already skips
        // them by extension.
        let count = fs::read_dir(temp.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().and_then(|v| v.to_str()) == Some("json"))
            .count();
        assert!(count <= 2, "the cap must hold: {count} records");
    }

    /// Locks do not grow with the transfers: however many records come and
    /// go, the store keeps at most `CHECKPOINT_LOCK_STRIPES` lock files.
    #[test]
    fn lock_files_stay_bounded_however_many_transfers_run() {
        let temp = TempDir::new().unwrap();
        let store = TransferCheckpointStore::with_limits(
            temp.path(),
            std::time::Duration::from_secs(3600),
            4,
        )
        .unwrap();
        for i in 0..300 {
            let dest = CheckpointDestinationIdentity {
                remote_path: format!("/f{i}.bin"),
                ..destination()
            };
            let mut rec = store
                .open_or_create(source(), dest, layout())
                .unwrap()
                .checkpoint;
            // Aged, so the cap may evict it for the next one.
            rec.updated_unix_secs = now_secs()
                .saturating_sub(DEFAULT_CHECKPOINT_EVICT_GRACE.as_secs().saturating_add(1));
            store.persist(&rec).unwrap();
        }
        let locks = fs::read_dir(temp.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().and_then(|v| v.to_str()) == Some("lock"))
            .count();
        assert!(
            locks as u64 <= CHECKPOINT_LOCK_STRIPES,
            "{locks} lock files for 300 transfers"
        );
    }

    /// The stripe of a key is stable across processes and builds.
    #[test]
    fn a_key_always_maps_to_the_same_stripe() {
        assert_eq!(
            checkpoint_lock_stripe(""),
            0xcbf2_9ce4_8422_2325 % CHECKPOINT_LOCK_STRIPES
        );
        assert_eq!(checkpoint_lock_stripe("abc"), checkpoint_lock_stripe("abc"));
        assert!(checkpoint_lock_stripe("any key") < CHECKPOINT_LOCK_STRIPES);
    }

    /// `endpoints()` is what makes the escape usable: `forget_endpoint` matches
    /// four exact strings and `provider` is an internal name, so without a way
    /// to read them back the escape is documented but unusable.
    #[test]
    fn endpoints_groups_records_and_survives_an_unreadable_one() {
        let temp = TempDir::new().unwrap();
        let store = TransferCheckpointStore::new(temp.path()).unwrap();
        for p in ["/a.bin", "/b.bin"] {
            let dest = CheckpointDestinationIdentity {
                remote_path: p.into(),
                ..destination()
            };
            store.open_or_create(source(), dest, layout()).unwrap();
        }
        let other = CheckpointDestinationIdentity {
            account: "other".into(),
            ..destination()
        };
        store.open_or_create(source(), other, layout()).unwrap();
        fs::write(temp.path().join("garbage.json"), b"nope").unwrap();

        let endpoints = store.endpoints().expect("listing must not fail");
        assert_eq!(endpoints.len(), 2, "two distinct accounts");
        let acct = endpoints
            .iter()
            .find(|(id, _, _)| id.account == "acct")
            .expect("acct endpoint");
        assert_eq!(acct.1, 2, "two records grouped under one endpoint");
        // The remote path is not part of the endpoint identity and is cleared,
        // so the four values printed are exactly the four `forget` matches on.
        assert!(acct.0.remote_path.is_empty());
    }

    #[test]
    fn forget_endpoint_removes_only_the_matching_destination() {
        let temp = TempDir::new().unwrap();
        let store = TransferCheckpointStore::new(temp.path()).unwrap();
        // Two files on the endpoint to forget (same account, different paths).
        for p in ["/a.bin", "/b.bin"] {
            let dest = CheckpointDestinationIdentity {
                remote_path: p.into(),
                ..destination()
            };
            store.open_or_create(source(), dest, layout()).unwrap();
        }
        // One file on a different account must survive.
        let other = CheckpointDestinationIdentity {
            account: "other".into(),
            ..destination()
        };
        let survivor = store
            .open_or_create(source(), other, layout())
            .unwrap()
            .checkpoint;
        let removed = store.forget_endpoint("s3", "s3", "test", "acct").unwrap();
        assert_eq!(removed, 2);
        assert!(store.path_for(&survivor.transfer_key).exists());
        // Forgetting an endpoint with no records is zero, not an error.
        assert_eq!(
            store.forget_endpoint("s3", "s3", "nope", "acct").unwrap(),
            0
        );
    }
}
