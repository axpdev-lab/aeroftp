// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Proof-backed resume for a single-file upload.
//!
//! Appending the tail of a local file to a remote one is safe only when a
//! local record proves this machine started uploading THIS version of the
//! file to THIS destination, and the remote bytes checked match the local
//! ones. Without that proof the whole file is uploaded: a resume is never
//! an error where a plain upload would work. A size check alone is not
//! proof; an older, different remote file of a smaller size used to be
//! appended to, which joined old bytes with a new tail and exited 0.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::credential_store::{lock_file_waiting, out_of_files, FileLockError, HeldLock};
use crate::providers::types::{is_session_closed_error_message, ProviderError};
use crate::providers::StorageProvider;
use crate::transfer_dag::{
    held_change_time, held_file_id, modified_unix_nanos, only_renumbered,
    CheckpointDestinationIdentity, CheckpointSourceIdentity,
};

/// Record schema. A record of any other schema proves nothing.
const UPLOAD_RESUME_SCHEMA_VERSION: u32 = 1;

/// A source smaller than this is sent whole. The proof downloads up to
/// [`HEAD_WINDOW`] + [`TAIL_WINDOW`] and the record costs requests before the
/// upload, so below a few times that size a resume saves too little, and a
/// batch of small files must not pay for it.
const MIN_RESUME_SOURCE_SIZE: u64 = 16 * 1024 * 1024;

/// First bytes compared between the remote partial and the local file.
const HEAD_WINDOW: u64 = 64 * 1024;

/// Last bytes compared. A server that applies WRITEs out of order can leave a
/// hole only among the ones in flight when the session ended, so the window
/// must cover all of them: the hole is then read back as a mismatch and the
/// upload goes whole. The assertion below holds it to the SFTP client's bound.
const TAIL_WINDOW: u64 = 4 * 1024 * 1024;
const _: () = assert!(TAIL_WINDOW >= crate::providers::sftp::MAX_UPLOAD_BYTES_IN_FLIGHT);

/// Records older than this are pruned when the store opens.
const RECORD_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Most records the store keeps; past this the oldest are pruned first.
const MAX_RECORDS: usize = 256;

/// How long a plan waits for a record another upload holds. Long enough for
/// an upload just stopped to let go of it; one still running is not waited
/// for. Shorter in the unit tests, which wait it out.
const LOCK_WAIT: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 10_000 });
const LOCK_RETRY: Duration = Duration::from_millis(100);

/// The file whose lock covers every step that opens, locks or removes a
/// record. It is never removed itself, so nobody can lock a record that is
/// being removed while another upload makes a new one of the same name.
const GUARD: &str = "guard";

/// How long to wait for [`GUARD`]: it is held for a few file operations.
const GUARD_WAIT: Duration = Duration::from_secs(2);

/// What the remote held before the upload that wrote the record started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RemoteBefore {
    /// No remote file existed.
    Absent,
    /// The remote file held this many bytes.
    Size(u64),
    /// The pre-upload stat failed for a reason other than absence. A record
    /// that does not know cannot authorize a resume.
    Unknown,
}

/// One JSON record per destination: what the last upload to it started from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct UploadResumeRecord {
    schema_version: u32,
    source: CheckpointSourceIdentity,
    destination: CheckpointDestinationIdentity,
    remote_before: RemoteBefore,
}

impl UploadResumeRecord {
    /// Written by an upload of this source to this destination.
    fn is_for(
        &self,
        source: &CheckpointSourceIdentity,
        destination: &CheckpointDestinationIdentity,
    ) -> bool {
        self.schema_version == UPLOAD_RESUME_SCHEMA_VERSION
            && same_source(&self.source, source)
            && &self.destination == destination
    }
}

/// The decision for one upload.
#[derive(Debug)]
pub enum UploadAction {
    /// Append the local tail at this offset; the remote bytes checked match
    /// the local ones and a record proves this machine started the upload.
    /// Carried out by [`append_and_check`], which holds the proof to it.
    Resume { offset: u64, proof: ResumeProof },
    /// Send the whole file.
    Whole,
}

/// Which two files the checks were made on, so the append can tell that it
/// still has the same ones.
#[derive(Debug)]
pub struct ResumeProof {
    source: CheckpointSourceIdentity,
    /// The modification time of the remote partial when its bytes were read,
    /// or `None` when the server does not tell.
    remote_modified: Option<String>,
}

/// The plan for one upload, with the ticket holding the record lock.
#[derive(Debug)]
pub struct UploadPlan {
    pub action: UploadAction,
    pub ticket: Option<UploadTicket>,
}

/// A held record lock. Dropping it without [`Self::completed`] keeps the
/// record, so an interrupted upload can be resumed by a later run.
#[derive(Debug)]
pub struct UploadTicket {
    record_path: PathBuf,
    // Held for the whole upload: another process planning an upload to the
    // same destination, of this file or of another one, sees the lock busy and
    // declines, instead of writing a file this upload is writing too (either
    // one may be appending, and the two together leave a file that is
    // neither's).
    _lock: File,
}

impl UploadTicket {
    /// The upload finished: the record has done its job and is removed.
    pub fn completed(self) {
        remove_record(&self.record_path, &self._lock);
    }
}

/// Remove the record at `path`, whose lock `held` is: the one way a holder
/// does it, under the [`GUARD`] (see [`open_record_lock`]).
fn remove_record(path: &Path, held: &File) {
    match lock_guard(path, GUARD_WAIT) {
        // std opens files on Windows with delete sharing, so a held record can
        // be removed there too.
        Ok(Some(_guard)) => {
            let _ = fs::remove_file(path);
        }
        // Emptied, it proves nothing. The next upload to this place, or a
        // prune, takes the file.
        _ => {
            let _ = held.set_len(0);
        }
    }
}

/// Filesystem store of upload-resume records, under
/// `aeroftp_data_root()/upload-resume` in production. The directory is
/// created and pruned on first use, not at construction, so planning an
/// upload that needs no record (a provider without append, a small source)
/// touches no disk. The store holds only paths, sizes, times, ids and the
/// endpoint identity: never file contents or credentials.
pub struct UploadResumeStore {
    dir: PathBuf,
    opened: OnceLock<Result<(), String>>,
}

impl UploadResumeStore {
    /// A store rooted at a caller-chosen directory. Tests pass a temporary
    /// one; production uses [`Self::default_store`].
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            opened: OnceLock::new(),
        }
    }

    /// The production store, or `None` when the data root is unavailable.
    /// A `None` store plans a whole upload without a ticket.
    pub fn default_store() -> Option<Self> {
        #[cfg(test)]
        if let Ok(dir) = tests::DEFAULT_STORE_DIR.try_with(PathBuf::clone) {
            return Some(Self::new(dir));
        }
        let root = crate::portable::aeroftp_data_root()?;
        Some(Self::new(root.join("upload-resume")))
    }

    /// The directory this store reads and writes.
    #[cfg(test)]
    pub(crate) fn directory(&self) -> &Path {
        &self.dir
    }

    /// Create the directory (private to the user) and prune, once.
    fn ensure_open(&self) -> Result<(), String> {
        self.opened.get_or_init(|| self.open_and_prune()).clone()
    }

    fn open_and_prune(&self) -> Result<(), String> {
        fs::create_dir_all(&self.dir)
            .map_err(|e| format!("cannot create upload-resume directory: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Private to the user, as the other local stores of this repo.
            fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("cannot secure upload-resume directory: {e}"))?;
        }
        self.prune();
        Ok(())
    }

    /// Remove records past the TTL and, past [`MAX_RECORDS`], the oldest.
    /// A locked record is never removed: its upload is still running.
    fn prune(&self) {
        let Ok(Some(_guard)) = lock_guard(&self.dir.join(GUARD), GUARD_WAIT) else {
            return;
        };
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        let mut records: Vec<(PathBuf, SystemTime)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !is_record_name(&path) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            records.push((path, meta.modified().unwrap_or(UNIX_EPOCH)));
        }
        // Newest first: they fill the cap, and what is left over is oldest.
        records.sort_by_key(|(_, modified)| std::cmp::Reverse(*modified));
        let now = SystemTime::now();
        let mut kept = 0usize;
        for (path, modified) in records {
            let expired = now
                .duration_since(modified)
                .map(|age| age > RECORD_TTL)
                .unwrap_or(false);
            if !expired && kept < MAX_RECORDS {
                kept += 1;
                continue;
            }
            let removed = match OpenOptions::new().read(true).write(true).open(&path) {
                // The lock goes with `file` at the end.
                Ok(file) => file.try_lock().is_ok() && fs::remove_file(&path).is_ok(),
                Err(_) => false,
            };
            if !removed {
                kept += 1;
            }
        }
    }

    /// The record file for one destination: the blake3 hex of its identity, so
    /// the name leaks nothing. The source is not in it. Uploads of two files to
    /// one destination must share the lock, and the later one must take the
    /// place of the earlier one's record, which says nothing about the bytes
    /// the destination holds from then on.
    fn record_path(&self, destination: &CheckpointDestinationIdentity) -> Result<PathBuf, String> {
        let encoded = serde_json::to_vec(destination)
            .map_err(|e| format!("cannot serialize upload-resume key: {e}"))?;
        Ok(self.dir.join(blake3::hash(&encoded).to_hex().as_str()))
    }
}

/// A record file name is the blake3 hex of its key, nothing else.
fn is_record_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.len() == 64 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
}

/// Take the lock of the [`GUARD`] next to `beside`, or `None` while someone
/// else has it, for longer than `wait`.
fn lock_guard(beside: &Path, wait: Duration) -> std::io::Result<Option<HeldLock>> {
    match lock_file_waiting(&beside.with_file_name(GUARD), wait) {
        Ok(guard) => Ok(Some(guard)),
        Err(FileLockError::Busy) => Ok(None),
        Err(FileLockError::Open(e) | FileLockError::Lock(e)) => Err(e),
    }
}

/// The outcome of the resume checks.
enum ResumeCheck {
    /// The offset, and the remote modification time it was proved at.
    Resume(u64, Option<String>),
    Whole,
    /// The session is gone, which says nothing about the partial.
    LostSession(ProviderError),
}

/// [`reserve_upload`] and [`UploadReservation::plan`] in one, for a caller
/// with nothing to check in between and no retry of its own.
///
/// Checks that lose the session are therefore made once more here, which dials
/// again where the provider can. After a second loss the server is asked
/// whether it answers at all. If it does not, the loss is the error: a whole
/// upload would cut the partial and might never get its bytes back. If it does,
/// the checks are made a last time, since the earlier ones may only have come
/// too soon. Only a server that answers before and after losing that one too
/// cannot serve the checks, and gets the whole file. The record stays as it is
/// either way: a whole upload writes the same source, so its partial can be
/// resumed too.
pub async fn plan_upload(
    provider: &mut dyn StorageProvider,
    store: Option<&UploadResumeStore>,
    local_path: &str,
    remote_path: &str,
    want_resume: bool,
) -> Result<UploadPlan, ProviderError> {
    let mut reservation = reserve_upload(provider, store, local_path, remote_path).await?;
    if want_resume {
        let mut check = reservation.check(provider).await;
        if matches!(check, ResumeCheck::LostSession(_)) {
            check = reservation.check(provider).await;
        }
        if let ResumeCheck::LostSession(e) = check {
            if !answers(provider, remote_path).await {
                return Err(e);
            }
            check = reservation.check(provider).await;
        }
        match check {
            ResumeCheck::Resume(offset, modified) => {
                return Ok(reservation.resume(offset, modified));
            }
            ResumeCheck::LostSession(e) => {
                if !answers(provider, remote_path).await {
                    return Err(e);
                }
                warn!("cannot check the partial of {local_path} ({e}); uploading it whole");
                return Ok(reservation.whole());
            }
            ResumeCheck::Whole => {}
        }
    }
    Ok(reservation.record_and_whole(provider).await)
}

/// Whether the server says anything about `remote_path`, a refusal included.
async fn answers(provider: &mut dyn StorageProvider, remote_path: &str) -> bool {
    !matches!(provider.size(remote_path).await, Err(e) if session_lost(&e))
}

/// One upload that is this caller's to make: no other one to the same
/// destination that keeps a record runs while it is held. Taking it can wait for such an
/// upload to end, and that one can have created the destination, so a caller
/// that must not overwrite looks again before [`Self::plan`]. Until then the
/// record of an earlier, interrupted upload is as that one left it.
pub struct UploadReservation {
    held: Option<HeldRecord>,
    waited: bool,
}

/// The locked record, with what identifies the two sides of the upload.
struct HeldRecord {
    lock_only: bool,
    record_path: PathBuf,
    lock: File,
    local_path: String,
    remote_path: String,
    local_file: File,
    source: CheckpointSourceIdentity,
    destination: CheckpointDestinationIdentity,
}

impl UploadReservation {
    /// Nothing to resume here, now or later: the whole file, no record.
    fn without_record(waited: bool) -> Self {
        Self { held: None, waited }
    }

    /// Whether another upload may have created the destination since the
    /// caller looked. True as well when the record could not be had in the
    /// end: the wait came before that failure.
    pub fn may_have_waited(&self) -> bool {
        self.waited
    }

    /// Give it up without uploading. The record of an earlier upload stays,
    /// since its partial is still there to resume; the empty file that taking
    /// the lock created does not.
    pub fn release(self) {
        let Some(held) = self.held else { return };
        if held.lock.metadata().is_ok_and(|meta| meta.len() == 0) {
            remove_record(&held.record_path, &held.lock);
        }
    }
}

/// Reserve one upload, waiting up to [`LOCK_WAIT`] for another one to the same
/// destination, whatever file it sends. That one still running is an error, and
/// so is no file descriptor left to ask with; every other failure (no store, a
/// file that cannot be read) reserves an upload without a record, which goes
/// whole, because a resume must never be an error where a plain upload would
/// work.
pub async fn reserve_upload(
    provider: &mut dyn StorageProvider,
    store: Option<&UploadResumeStore>,
    local_path: &str,
    remote_path: &str,
) -> Result<UploadReservation, ProviderError> {
    // A provider without an append path never resumes: whole file, no
    // ticket, no extra request. This is also the crypt-overlay answer
    // (supports_resume_upload_append is false there), so a crypt-bound
    // upload writes no record and always re-encrypts whole.
    if !provider.supports_resume_upload_append() {
        return Ok(UploadReservation::without_record(false));
    }

    // A small source is re-sent whole. Local metadata only; no request.
    let local_size = match fs::metadata(local_path) {
        Ok(meta) => meta.len(),
        Err(_) => return Ok(UploadReservation::without_record(false)),
    };
    if local_size < MIN_RESUME_SOURCE_SIZE {
        return Ok(UploadReservation::without_record(false));
    }

    let Some(store) = store else {
        warn!("upload-resume store unavailable; uploading {local_path} whole");
        return Ok(UploadReservation::without_record(false));
    };
    if let Err(e) = store.ensure_open() {
        warn!("upload-resume store unusable ({e}); uploading {local_path} whole");
        return Ok(UploadReservation::without_record(false));
    }

    // Source identity from ONE open handle: size, mtime and file id describe
    // one file even if the path is swapped while they are read. The handle
    // stays open for the window comparisons below.
    let local_abs = std::path::absolute(local_path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| local_path.to_string());
    let local_file = match File::open(local_path) {
        Ok(file) => file,
        Err(e) if out_of_files(&e) => return Err(cannot_ask(remote_path, &e)),
        Err(_) => return Ok(UploadReservation::without_record(false)),
    };
    let Some(source) = source_identity(&local_file, &local_abs) else {
        return Ok(UploadReservation::without_record(false));
    };

    // A target that cannot be told apart from another cannot be proven: two
    // different servers would share one record.
    let target = provider.resume_target(remote_path);
    let lock_only = target.is_none();
    let destination = if let Some(target) = target {
        let Some(absolute_remote_path) = session_absolute(provider, remote_path).await else {
            return Ok(UploadReservation::without_record(false));
        };
        CheckpointDestinationIdentity {
            provider: format!("{:?}", provider.provider_type()),
            protocol: target.protocol,
            host: target.host,
            account: target.account,
            remote_path: absolute_remote_path,
        }
    } else if let Some(path) = provider.local_upload_lock_path(remote_path) {
        CheckpointDestinationIdentity {
            provider: format!("{:?}", provider.provider_type()),
            protocol: "local-lock".into(),
            host: String::new(),
            account: String::new(),
            remote_path: path,
        }
    } else {
        return Ok(UploadReservation::without_record(false));
    };

    let record_path = match store.record_path(&destination) {
        Ok(path) => path,
        Err(e) => {
            warn!("upload-resume record name failed ({e}); uploading {local_path} whole");
            return Ok(UploadReservation::without_record(false));
        }
    };
    let lock = match wait_for_record_lock(&record_path).await {
        Ok(Some(file)) => file,
        // Still busy: writing next to that upload could leave a file that is
        // neither's, and both would report success.
        Ok(None) => {
            return Err(ProviderError::TransferFailed(format!(
                "another upload to {remote_path} is running: try again when it ends"
            )))
        }
        Err(e) if out_of_files(&e) => return Err(cannot_ask(remote_path, &e)),
        Err(e) => {
            let record = record_path.display();
            warn!("cannot lock upload-resume record {record} ({e}); uploading {local_path} whole");
            return Ok(UploadReservation::without_record(true));
        }
    };
    Ok(UploadReservation {
        held: Some(HeldRecord {
            lock_only,
            record_path,
            lock,
            local_path: local_path.to_string(),
            remote_path: remote_path.to_string(),
            local_file,
            source,
            destination,
        }),
        waited: true,
    })
}

/// No file descriptor is left to look at the record with. That passes, and
/// says nothing of another upload to the same place.
fn cannot_ask(remote_path: &str, e: &std::io::Error) -> ProviderError {
    ProviderError::TransferFailed(format!(
        "cannot tell whether another upload to {remote_path} is running ({e}): try again with fewer transfers at once"
    ))
}

/// `remote_path` with the folder a relative name is resolved in, so the same
/// name in two folders is two destinations. `None` when the session cannot
/// tell its folder: a destination that may be another one proves nothing. The
/// result only names the record, every request keeps the path as given.
async fn session_absolute(provider: &mut dyn StorageProvider, remote_path: &str) -> Option<String> {
    if remote_path.starts_with('/') {
        return Some(remote_path.to_string());
    }
    let folder = provider.pwd().await.ok()?;
    folder
        .starts_with('/')
        .then(|| format!("{}/{remote_path}", folder.trim_end_matches('/')))
}

impl UploadReservation {
    /// Plan the reserved upload. `want_resume` is the caller's resume request
    /// (`--partial` or the GUI resume action); a record is written either way,
    /// so a plain upload killed halfway can be resumed by a later run that
    /// asks.
    ///
    /// A lost session is returned as an error, for a caller that runs the
    /// upload again on a new one. Every other failure (a corrupt record, a
    /// mismatched window, a store that cannot write) plans a whole upload.
    pub async fn plan(
        mut self,
        provider: &mut dyn StorageProvider,
        want_resume: bool,
    ) -> Result<UploadPlan, ProviderError> {
        if want_resume {
            match self.check(provider).await {
                ResumeCheck::Resume(offset, modified) => return Ok(self.resume(offset, modified)),
                ResumeCheck::LostSession(e) => return Err(e),
                ResumeCheck::Whole => {}
            }
        }
        Ok(self.record_and_whole(provider).await)
    }

    /// Whether the partial can be resumed, by the record read under the lock,
    /// so two processes never read and write the same record at once.
    async fn check(&mut self, provider: &mut dyn StorageProvider) -> ResumeCheck {
        let Some(held) = self.held.as_mut() else {
            return ResumeCheck::Whole;
        };
        if held.lock_only {
            return ResumeCheck::Whole;
        }
        let Some(record) = read_record(&mut held.lock) else {
            return ResumeCheck::Whole;
        };
        check_resume(
            provider,
            &held.remote_path,
            &record,
            &held.source,
            &held.destination,
            &mut held.local_file,
        )
        .await
    }

    /// Append at the proved offset.
    fn resume(self, offset: u64, remote_modified: Option<String>) -> UploadPlan {
        let Some(held) = self.held else {
            return whole_without_ticket();
        };
        UploadPlan {
            action: UploadAction::Resume {
                offset,
                proof: ResumeProof {
                    source: held.source,
                    remote_modified,
                },
            },
            ticket: Some(UploadTicket {
                record_path: held.record_path,
                _lock: held.lock,
            }),
        }
    }

    /// Send the whole file, with the record as it is.
    fn whole(self) -> UploadPlan {
        let Some(held) = self.held else {
            return whole_without_ticket();
        };
        UploadPlan {
            action: UploadAction::Whole,
            ticket: Some(UploadTicket {
                record_path: held.record_path,
                _lock: held.lock,
            }),
        }
    }

    /// Send the whole file, with a fresh record written BEFORE the upload
    /// starts. The question to the remote feeds only the record; its failure
    /// never stops the upload, it just makes the record prove less. One that
    /// proves nothing never replaces the record of an earlier upload of the
    /// same source: its partial can still be there to resume. The record of
    /// another source always goes: this upload is about to cut its partial.
    async fn record_and_whole(mut self, provider: &mut dyn StorageProvider) -> UploadPlan {
        let Some(held) = self.held.as_mut() else {
            return whole_without_ticket();
        };
        if held.lock_only {
            return self.whole();
        }
        let remote_before = remote_before_upload(provider, &held.remote_path).await;
        if remote_before == RemoteBefore::Unknown
            && read_record(&mut held.lock)
                .is_some_and(|earlier| earlier.is_for(&held.source, &held.destination))
        {
            return self.whole();
        }
        let record = UploadResumeRecord {
            schema_version: UPLOAD_RESUME_SCHEMA_VERSION,
            source: held.source.clone(),
            destination: held.destination.clone(),
            remote_before,
        };
        if let Err(e) = write_record(&mut held.lock, &record) {
            // A store failure never fails the upload: whole file, no ticket.
            let local_path = &held.local_path;
            warn!("cannot write upload-resume record ({e}); uploading {local_path} whole");
            return whole_without_ticket();
        }
        self.whole()
    }
}

/// What the remote holds now. A server can refuse the size of a missing file
/// without saying it is missing (vsftpd: `550 Could not get file size.`), and
/// a record that does not know never resumes, so existence is asked then.
async fn remote_before_upload(
    provider: &mut dyn StorageProvider,
    remote_path: &str,
) -> RemoteBefore {
    match provider.size(remote_path).await {
        Ok(size) => RemoteBefore::Size(size),
        Err(ProviderError::NotFound(_)) => RemoteBefore::Absent,
        Err(e) if session_lost(&e) => RemoteBefore::Unknown,
        Err(_) => match provider.exists(remote_path).await {
            Ok(false) => RemoteBefore::Absent,
            _ => RemoteBefore::Unknown,
        },
    }
}

fn whole_without_ticket() -> UploadPlan {
    UploadPlan {
        action: UploadAction::Whole,
        ticket: None,
    }
}

/// Size, times and file id from the one open handle, so they describe one
/// file even if the path is swapped while they are read.
fn source_identity(file: &File, local_abs: &str) -> Option<CheckpointSourceIdentity> {
    let meta = file.metadata().ok()?;
    let changed_unix_nanos = held_change_time(file);
    Some(CheckpointSourceIdentity {
        local_path: local_abs.to_string(),
        size: meta.len(),
        modified_unix_nanos: modified_unix_nanos(&meta),
        file_id: held_file_id(file),
        change_settled: crate::transfer_dag::FileMark::settled_for_resume(changed_unix_nanos),
        changed_unix_nanos,
    })
}

/// Open the record file (creating it) and take a non-blocking exclusive
/// lock. `Ok(None)` is a busy lock. Any I/O failure is a store failure.
///
/// Both steps are under the [`GUARD`], and so is every removal of a record: a
/// lock is always on the file its path names, whatever the disk says of it.
/// With a guard that cannot be had no record is taken, but one that another
/// upload holds is still busy.
fn open_record_lock(path: &Path) -> std::io::Result<Option<File>> {
    let _guard = match lock_guard(path, Duration::ZERO) {
        Ok(Some(guard)) => guard,
        Ok(None) => return Ok(None),
        Err(e) => {
            let there = OpenOptions::new().read(true).write(true).open(path);
            let busy = there.is_ok_and(|record| {
                matches!(record.try_lock(), Err(std::fs::TryLockError::WouldBlock))
            });
            return if busy { Ok(None) } else { Err(e) };
        }
    };
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Private to the user, as the other local stores of this repo.
        options.mode(0o600);
    }
    let file = options.open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// [`open_record_lock`], tried again for up to [`LOCK_WAIT`] while it is busy
/// or no file descriptor is left.
async fn wait_for_record_lock(path: &Path) -> std::io::Result<Option<File>> {
    let deadline = tokio::time::Instant::now() + LOCK_WAIT;
    loop {
        let tried = open_record_lock(path);
        let passes = match &tried {
            Ok(lock) => lock.is_none(),
            Err(e) => out_of_files(e),
        };
        if !passes || tokio::time::Instant::now() >= deadline {
            return tried;
        }
        tokio::time::sleep(LOCK_RETRY).await;
    }
}

/// A progress callback, as the providers take it.
type Progress = Box<dyn Fn(u64, u64) + Send>;

/// How a resume that did not fail ended.
pub enum Appended {
    /// The remote file is whole.
    Done,
    /// The server refused to append and nothing was sent. The partial was
    /// checked again and is still ours, so the caller sends the whole file,
    /// under the same ticket, with the callback it gets back here.
    Refused {
        error: ProviderError,
        on_progress: Option<Progress>,
    },
}

impl std::fmt::Debug for Appended {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Done => f.write_str("Done"),
            Self::Refused { error, .. } => f.debug_tuple("Refused").field(error).finish(),
        }
    }
}

/// Whether the error is the server refusing the append itself, for good: an
/// account that may store files but not append to them, a server without the
/// command. A whole upload can still work then. Not a full disk, which would
/// stop that one too with the partial already cut, nor a refusal for now.
fn refuses_append(error: &ProviderError) -> bool {
    match error {
        ProviderError::PermissionDenied(_)
        | ProviderError::NotSupported(_)
        | ProviderError::InvalidPath(_) => true,
        ProviderError::FtpRefused { code, .. } => matches!(*code, 500..=504 | 550 | 553),
        _ => false,
    }
}

/// Append the tail of the local file at `offset`, holding both files to the
/// proof.
///
/// Before the append the remote file must still have the modification time it
/// had when it was checked, and the local one must be the file that was
/// checked; otherwise nothing is sent. The provider is handed that open file,
/// so one put at its path meanwhile sends nothing either, and it writes only
/// at the proved offset. No protocol here appends on a condition, so a writer
/// that lands between the last question and the append is looked for
/// afterwards: the windows the plan compared are read again, and the local
/// file, which can have been edited in place, is checked last.
/// A failure is reported, never a success; a rerun plans from what is there.
/// As in the plan, bytes outside the windows are not compared.
///
/// A server that refuses the append before any byte is no failure
/// ([`Appended::Refused`]), as long as the partial is still the one checked:
/// the whole upload that follows overwrites it.
pub async fn append_and_check(
    provider: &mut dyn StorageProvider,
    local_path: &str,
    remote_path: &str,
    offset: u64,
    proof: &ResumeProof,
    on_progress: Option<Progress>,
) -> Result<Appended, ProviderError> {
    let source_changed = || {
        ProviderError::TransferFailed(format!(
            "{local_path} was changed while its upload was being resumed: upload it again"
        ))
    };
    let remote_changed = || {
        ProviderError::TransferFailed(format!(
            "{remote_path} was changed while its upload was being resumed: upload it again whole"
        ))
    };
    if proof.remote_modified.is_some()
        && provider.stat(remote_path).await?.modified != proof.remote_modified
    {
        return Err(remote_changed());
    }
    // After the last wait, and on the handle that is sent.
    let mut local_file = File::open(local_path).map_err(ProviderError::IoError)?;
    if !is_source(&local_file, &proof.source) {
        return Err(source_changed());
    }
    let source = local_file.try_clone().map_err(ProviderError::IoError)?;
    // The callback is lent to the append, and tells whether it sent anything.
    let sent = Arc::new(AtomicBool::new(false));
    let on_progress = Arc::new(Mutex::new(on_progress));
    let lent: Progress = {
        let (sent, on_progress) = (Arc::clone(&sent), Arc::clone(&on_progress));
        Box::new(move |done, total| {
            if done > offset {
                sent.store(true, Ordering::Relaxed);
            }
            if let Ok(Some(on_progress)) = on_progress.lock().as_deref() {
                on_progress(done, total);
            }
        })
    };
    if let Err(error) = provider
        .append_tail(source, remote_path, offset, Some(lent))
        .await
    {
        if sent.load(Ordering::Relaxed) || !refuses_append(&error) {
            return Err(error);
        }
        let still_ours = provider.size(remote_path).await? == offset
            && (proof.remote_modified.is_none()
                || provider.stat(remote_path).await?.modified == proof.remote_modified)
            && windows_match(provider, remote_path, &mut local_file, offset).await?
            && (proof.remote_modified.is_none()
                || provider.stat(remote_path).await?.modified == proof.remote_modified)
            && provider.size(remote_path).await? == offset;
        if !still_ours {
            return Err(remote_changed());
        }
        if !File::open(local_path).is_ok_and(|file| is_source(&file, &proof.source)) {
            return Err(source_changed());
        }
        let on_progress = on_progress.lock().ok().and_then(|mut slot| slot.take());
        return Ok(Appended::Refused { error, on_progress });
    }
    let same_bytes = windows_match(provider, remote_path, &mut local_file, offset).await?;
    if !File::open(local_path).is_ok_and(|file| is_source(&file, &proof.source)) {
        return Err(source_changed());
    }
    if !same_bytes {
        return Err(remote_changed());
    }
    Ok(Appended::Done)
}

/// Whether the open file is the one identified, unchanged since.
fn is_source(file: &File, checked: &CheckpointSourceIdentity) -> bool {
    source_identity(file, &checked.local_path).is_some_and(|current| same_source(checked, &current))
}

/// The record behind the held lock, or `None` when it is absent, empty or
/// unparseable: a corrupt record proves nothing and the upload goes whole.
fn read_record(file: &mut File) -> Option<UploadResumeRecord> {
    let mut data = Vec::new();
    file.seek(SeekFrom::Start(0)).ok()?;
    file.read_to_end(&mut data).ok()?;
    serde_json::from_slice(&data).ok()
}

/// Write the record in place under the held lock. Not an atomic rename:
/// the lock lives on this file's inode, and a rename would move the path
/// onto a new inode another process could lock while this upload still
/// holds the old one, which is exactly the concurrent append the lock
/// exists to prevent. A torn write is fail-closed: the next reader parses
/// garbage and uploads whole. Not synced to disk either: a killed process
/// loses nothing, and after a power cut a missing record means a whole upload
/// while an older one still has to match the source and the remote bytes. A
/// sync per file would make a batch of small files wait on the disk.
fn write_record(file: &mut File, record: &UploadResumeRecord) -> Result<(), String> {
    let data = serde_json::to_vec(record)
        .map_err(|e| format!("cannot serialize upload-resume record: {e}"))?;
    file.seek(SeekFrom::Start(0))
        .and_then(|_| file.set_len(0))
        .and_then(|_| file.write_all(&data))
        .map_err(|e| format!("cannot write upload-resume record: {e}"))
}

/// The resume conditions, each of which must hold. Any error other than a
/// lost session means Whole.
async fn check_resume(
    provider: &mut dyn StorageProvider,
    remote_path: &str,
    record: &UploadResumeRecord,
    source: &CheckpointSourceIdentity,
    destination: &CheckpointDestinationIdentity,
    local_file: &mut File,
) -> ResumeCheck {
    if !record.is_for(source, destination) {
        return ResumeCheck::Whole;
    }
    // Nothing the server says can make this record prove anything, so it is not
    // asked: one that ends the session at the question would otherwise turn
    // every resume into an error, where a plain upload goes through.
    if record.remote_before == RemoteBefore::Unknown {
        return ResumeCheck::Whole;
    }
    let r = match provider.size(remote_path).await {
        Ok(r) => r,
        Err(e) => {
            return if session_lost(&e) {
                ResumeCheck::LostSession(e)
            } else {
                ResumeCheck::Whole
            };
        }
    };
    // A genuine partial of THIS upload: smaller than the local file, larger
    // than nothing, and not the size the remote held before the upload
    // started. That size proves nothing was written, and appending to the
    // old bytes is the corruption this module exists to prevent.
    if r == 0 || r >= source.size || !remote_before_allows(record.remote_before, r) {
        return ResumeCheck::Whole;
    }
    // Asked before the bytes are read: they are then those of this file or of
    // a later one, whose time differs at the append.
    let modified = match provider.stat(remote_path).await {
        Ok(entry) => entry.modified,
        Err(e) if session_lost(&e) => return ResumeCheck::LostSession(e),
        Err(_) => None,
    };
    match windows_match(provider, remote_path, local_file, r).await {
        Ok(true) => ResumeCheck::Resume(r, modified),
        Ok(false) => ResumeCheck::Whole,
        Err(e) => {
            if session_lost(&e) {
                ResumeCheck::LostSession(e)
            } else {
                ResumeCheck::Whole
            }
        }
    }
}

/// Same source: path, size, mtime, change time and file id equal. An unknown
/// time or id equals nothing, not even another unknown one: an edit, or
/// another file put at the path with the same size and time, would not show.
/// A disk that numbers its files anew by itself is recognized by the rest
/// ([`only_renumbered`]).
/// The change time is what shows an edit in place that put the mtime back; a
/// record written before it was kept starts the upload again from zero.
fn same_source(recorded: &CheckpointSourceIdentity, current: &CheckpointSourceIdentity) -> bool {
    recorded.local_path == current.local_path
        && recorded.size == current.size
        && recorded.modified_unix_nanos.is_some()
        && recorded.modified_unix_nanos == current.modified_unix_nanos
        && recorded
            .file_id
            .zip(current.file_id)
            .is_some_and(|(then, now)| {
                then == now
                    || recorded.change_settled
                        && only_renumbered(
                            Path::new(&current.local_path),
                            recorded.changed_unix_nanos,
                            current.changed_unix_nanos,
                        )
            })
        && recorded.changed_unix_nanos.is_some()
        && recorded.changed_unix_nanos == current.changed_unix_nanos
}

/// The remote may have grown since the upload started, but not be exactly
/// what it was before: that size is ambiguous between "the old file is
/// still there" and "the new bytes happen to reach the same length".
fn remote_before_allows(before: RemoteBefore, r: u64) -> bool {
    match before {
        // Absent before and r > 0 now (checked by the caller): the file was
        // created after the upload started.
        RemoteBefore::Absent => true,
        RemoteBefore::Size(s) => r != s,
        RemoteBefore::Unknown => false,
    }
}

/// The head and the tail window of the remote equal the same ranges of the
/// local file. When the partial is smaller than both windows together, all
/// of it is compared, since the windows would overlap.
async fn windows_match(
    provider: &mut dyn StorageProvider,
    remote_path: &str,
    local_file: &mut File,
    r: u64,
) -> Result<bool, ProviderError> {
    if r < HEAD_WINDOW + TAIL_WINDOW {
        let remote = provider.read_range(remote_path, 0, r).await?;
        return Ok(remote.len() as u64 == r && local_range_eq(local_file, 0, &remote));
    }
    let head = provider.read_range(remote_path, 0, HEAD_WINDOW).await?;
    if head.len() as u64 != HEAD_WINDOW || !local_range_eq(local_file, 0, &head) {
        return Ok(false);
    }
    let tail_offset = r - TAIL_WINDOW;
    let tail = provider
        .read_range(remote_path, tail_offset, TAIL_WINDOW)
        .await?;
    Ok(tail.len() as u64 == TAIL_WINDOW && local_range_eq(local_file, tail_offset, &tail))
}

/// Whether the local file holds `expected` at `offset`. A read that fails is
/// a "no": it proves nothing, and its text must not pass for a lost session.
fn local_range_eq(file: &mut File, offset: u64, expected: &[u8]) -> bool {
    let mut buf = vec![0u8; expected.len()];
    file.seek(SeekFrom::Start(offset)).is_ok()
        && file.read_exact(&mut buf).is_ok()
        && buf == expected
}

/// Whether a check failed because the session is gone rather than because
/// of the file or the record. Only these are reported; every other error
/// falls back to a whole upload. An error typed as being about the file says
/// so whatever its text, which carries the path: `/connection reset.bin` that
/// does not exist is a missing file. A provider that dials again by itself
/// (FTP) shows the loss as the failure of the new connection, and a server
/// that is closing answers any command with a 421.
fn session_lost(err: &ProviderError) -> bool {
    let about_the_file = matches!(
        err,
        ProviderError::NotFound(_)
            | ProviderError::PermissionDenied(_)
            | ProviderError::AlreadyExists(_)
            | ProviderError::DirectoryNotEmpty(_)
            | ProviderError::InvalidPath(_)
            | ProviderError::FileTooLarge(_)
            | ProviderError::QuotaExceeded(_)
            | ProviderError::NotSupported(_)
    );
    let no_session = matches!(
        err,
        ProviderError::ConnectionFailed(_)
            | ProviderError::AuthenticationFailed(_)
            | ProviderError::HostKeyRejected(_)
            | ProviderError::FtpRefused { code: 421, .. }
    );
    !about_the_file
        && (no_session || err.is_recoverable() || is_session_closed_error_message(&err.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::types::{ProviderType, RemoteEntry};
    use crate::transfer_dag::governor::EndpointIdentity;
    use std::collections::HashMap;

    /// A scripted failure of the mock's `size`.
    #[derive(Clone, Copy)]
    enum SizeError {
        LostSession,
        /// The provider dialled again and the server was not there.
        Unreachable,
        /// It was there and refused the login.
        LoginRefused,
        /// The server's own goodbye, as a reply.
        Goodbye,
        Permission,
        /// Refused only for a missing file, without saying so (vsftpd).
        RefusedWhenMissing,
    }

    /// Every way a provider says that the server did not answer the question.
    const NO_ANSWER: [SizeError; 4] = [
        SizeError::LostSession,
        SizeError::Unreachable,
        SizeError::LoginRefused,
        SizeError::Goodbye,
    ];

    impl SizeError {
        fn to_provider_error(self) -> ProviderError {
            match self {
                SizeError::LostSession => {
                    ProviderError::ConnectionLost("mock session ended".to_string())
                }
                SizeError::Unreachable => {
                    ProviderError::ConnectionFailed("Connection refused (os error 111)".to_string())
                }
                SizeError::LoginRefused => ProviderError::AuthenticationFailed(
                    "FTP status 530: command rejected".to_string(),
                ),
                SizeError::Goodbye => ProviderError::FtpRefused {
                    code: 421,
                    during: String::new(),
                },
                SizeError::Permission => ProviderError::PermissionDenied("mock".to_string()),
                SizeError::RefusedWhenMissing => {
                    ProviderError::Other("mock: size refused".to_string())
                }
            }
        }
    }

    tokio::task_local! {
        /// The store the desktop command opens within this test.
        pub(super) static DEFAULT_STORE_DIR: PathBuf;
    }

    /// What the mock server holds, by path.
    type RemoteFiles = HashMap<String, Vec<u8>>;

    /// Something else changing those files.
    type RemoteEdit = Box<dyn FnOnce(&mut RemoteFiles) + Send>;

    #[derive(Default)]
    struct MockState {
        files: RemoteFiles,
        append_capable: bool,
        host: String,
        account: String,
        size_calls: usize,
        read_ranges: Vec<(u64, u64)>,
        resume_offsets: Vec<u64>,
        resume_bytes_sent: u64,
        upload_calls: usize,
        size_error: Option<SizeError>,
        /// The modification time `stat` tells, if any.
        modified: Option<String>,
        /// `pwd` fails: the session cannot tell its folder.
        folder_unknown: bool,
        /// How many more `size` questions end the session.
        lost_sessions: usize,
        /// The error those give, [`SizeError::LostSession`] if not set.
        lost_as: Option<SizeError>,
        /// Every read ends the session, which answers again afterwards.
        reads_lose_session: bool,
        /// Told when a read starts, and that read is then never answered.
        unanswered_read: Option<Arc<tokio::sync::Notify>>,
        /// Runs once while `stat` is being answered.
        during_stat: Option<Box<dyn FnOnce() + Send>>,
        /// Runs once while an append is being stored.
        during_resume: Option<RemoteEdit>,
        after_refusal: Option<RemoteEdit>,
        /// The answer to every append, given before a byte is stored.
        append_refused: Option<fn() -> ProviderError>,
        /// The next upload stores this many bytes, then loses the session.
        upload_cut_at: Option<usize>,
    }

    /// An in-memory provider with an append path, counting every request the
    /// plan makes so a test can assert none happened where none should.
    struct MockProvider {
        state: Arc<Mutex<MockState>>,
    }

    impl MockProvider {
        fn new(append_capable: bool) -> (Self, Arc<Mutex<MockState>>) {
            let state = Arc::new(Mutex::new(MockState {
                append_capable,
                host: "mock.host".to_string(),
                account: "mock.account".to_string(),
                ..Default::default()
            }));
            (
                Self {
                    state: Arc::clone(&state),
                },
                state,
            )
        }
    }

    #[async_trait::async_trait]
    impl StorageProvider for MockProvider {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn provider_type(&self) -> ProviderType {
            ProviderType::Sftp
        }
        fn display_name(&self) -> String {
            "mock".to_string()
        }
        fn supports_resume_upload_append(&self) -> bool {
            self.state.lock().unwrap().append_capable
        }
        fn resume_target(&self, _remote_path: &str) -> Option<EndpointIdentity> {
            let st = self.state.lock().unwrap();
            (!st.host.is_empty()).then(|| EndpointIdentity {
                protocol: "mock".to_string(),
                host: st.host.clone(),
                account: st.account.clone(),
            })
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
        async fn list(&mut self, _path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
            Ok(Vec::new())
        }
        async fn pwd(&mut self) -> Result<String, ProviderError> {
            if self.state.lock().unwrap().folder_unknown {
                return Err(ProviderError::Other("mock: no folder".to_string()));
            }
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
            _on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("mock download".to_string()))
        }
        async fn download_to_bytes(
            &mut self,
            _remote_path: &str,
        ) -> Result<Vec<u8>, ProviderError> {
            Err(ProviderError::NotSupported("mock download".to_string()))
        }
        async fn upload(
            &mut self,
            local_path: &str,
            remote_path: &str,
            _on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            let local = std::fs::read(local_path).map_err(ProviderError::IoError)?;
            let mut st = self.state.lock().unwrap();
            st.upload_calls += 1;
            if let Some(cut_at) = st.upload_cut_at.take() {
                st.files
                    .insert(remote_path.to_string(), local[..cut_at].to_vec());
                return Err(SizeError::LostSession.to_provider_error());
            }
            st.files.insert(remote_path.to_string(), local);
            Ok(())
        }
        async fn mkdir(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn delete(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rmdir(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rmdir_recursive(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rename(&mut self, _from: &str, _to: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
            let mut st = self.state.lock().unwrap();
            if let Some(meanwhile) = st.during_stat.take() {
                meanwhile();
            }
            let bytes = st
                .files
                .get(path)
                .ok_or_else(|| ProviderError::NotFound(path.to_string()))?;
            let mut entry = RemoteEntry::file(
                path.rsplit('/').next().unwrap_or(path).to_string(),
                path.to_string(),
                bytes.len() as u64,
            );
            entry.modified = st.modified.clone();
            Ok(entry)
        }
        async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
            let mut st = self.state.lock().unwrap();
            st.size_calls += 1;
            if st.lost_sessions > 0 {
                st.lost_sessions -= 1;
                let lost_as = st.lost_as.unwrap_or(SizeError::LostSession);
                return Err(lost_as.to_provider_error());
            }
            let missing = !st.files.contains_key(path);
            if let Some(err) = st.size_error {
                if missing || !matches!(err, SizeError::RefusedWhenMissing) {
                    return Err(err.to_provider_error());
                }
            }
            st.files
                .get(path)
                .map(|bytes| bytes.len() as u64)
                .ok_or_else(|| ProviderError::NotFound(path.to_string()))
        }
        async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
            Ok(self.state.lock().unwrap().files.contains_key(path))
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("mock".to_string())
        }
        async fn read_range(
            &mut self,
            path: &str,
            offset: u64,
            len: u64,
        ) -> Result<Vec<u8>, ProviderError> {
            let unanswered = self.state.lock().unwrap().unanswered_read.clone();
            if let Some(started) = unanswered {
                started.notify_one();
                std::future::pending::<()>().await;
            }
            let mut st = self.state.lock().unwrap();
            if st.reads_lose_session {
                return Err(SizeError::LostSession.to_provider_error());
            }
            if !st.resume_offsets.is_empty() {
                if let Some(edit) = st.after_refusal.take() {
                    edit(&mut st.files);
                }
            }
            st.read_ranges.push((offset, len));
            let bytes = st
                .files
                .get(path)
                .ok_or_else(|| ProviderError::NotFound(path.to_string()))?;
            let start = (offset as usize).min(bytes.len());
            let end = ((offset + len) as usize).min(bytes.len()).max(start);
            Ok(bytes[start..end].to_vec())
        }
        async fn append_tail(
            &mut self,
            mut source: File,
            remote_path: &str,
            offset: u64,
            _on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            let mut local = Vec::new();
            source
                .read_to_end(&mut local)
                .map_err(ProviderError::IoError)?;
            let mut st = self.state.lock().unwrap();
            st.resume_offsets.push(offset);
            if let Some(meanwhile) = st.during_resume.take() {
                meanwhile(&mut st.files);
            }
            if let Some(refusal) = st.append_refused {
                return Err(refusal());
            }
            st.resume_bytes_sent += (local.len() as u64).saturating_sub(offset);
            st.files
                .entry(remote_path.to_string())
                .or_default()
                .extend_from_slice(&local[offset as usize..]);
            Ok(())
        }
    }

    /// Deterministic content whose windows never match another seed's by
    /// chance.
    fn content(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| seed.wrapping_add((i % 251) as u8))
            .collect()
    }

    fn local_file(dir: &Path, name: &str, bytes: &[u8]) -> String {
        let path = dir.join(name);
        std::fs::write(&path, bytes).expect("write local file");
        path.to_string_lossy().into_owned()
    }

    /// Plan a whole upload and drop the ticket, leaving the record behind as
    /// an interrupted upload does.
    async fn seed_interrupted(
        store: &UploadResumeStore,
        provider: &mut dyn StorageProvider,
        local: &str,
        remote: &str,
    ) {
        let plan = plan_upload(provider, Some(store), local, remote, false)
            .await
            .expect("plan");
        assert!(matches!(plan.action, UploadAction::Whole));
        drop(plan.ticket.expect("a working store writes a record"));
    }

    fn record_files(store: &UploadResumeStore) -> Vec<PathBuf> {
        std::fs::read_dir(store.directory())
            .map(|entries| {
                let paths = entries.flatten().map(|e| e.path());
                paths.filter(|path| is_record_name(path)).collect()
            })
            .unwrap_or_default()
    }

    fn set_mtime(path: &Path, when: SystemTime) {
        OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open for mtime")
            .set_modified(when)
            .expect("set mtime");
    }

    /// Another file at the same path, with the same bytes, size and time.
    fn replace_keeping_size_and_time(path: &str) {
        let modified = fs::metadata(path).unwrap().modified().unwrap();
        // Past the clock tick of the file's own write.
        std::thread::sleep(Duration::from_millis(50));
        let other = format!("{path}.other");
        fs::copy(path, &other).expect("copy");
        set_mtime(Path::new(&other), modified);
        fs::rename(&other, path).expect("replace");
    }

    /// Change one byte of the file in place, then put its time back: same
    /// inode, same size, same modification time (a VeraCrypt container,
    /// `rsync --inplace`, `touch -r`).
    fn edit_in_place_keeping_the_time(path: &str, at: u64) {
        let before = File::open(path).unwrap();
        let modified = before.metadata().unwrap().modified().unwrap();
        // Past the clock tick of the file's own write.
        std::thread::sleep(Duration::from_millis(50));
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .expect("open in place");
        let mut byte = [0u8; 1];
        file.seek(SeekFrom::Start(at)).unwrap();
        file.read_exact(&mut byte).unwrap();
        file.seek(SeekFrom::Start(at)).unwrap();
        file.write_all(&[byte[0] ^ 0xff]).unwrap();
        file.set_modified(modified).unwrap();
        drop(file);
        let after = File::open(path).unwrap();
        let (was, is) = (before.metadata().unwrap(), after.metadata().unwrap());
        assert_eq!(is.modified().unwrap(), modified, "setup: the time moved");
        assert_eq!(is.len(), was.len(), "setup: the size moved");
        assert_eq!(
            held_file_id(&after),
            held_file_id(&before),
            "setup: another file"
        );
    }

    fn remote_bytes(state: &Arc<Mutex<MockState>>, path: &str) -> Vec<u8> {
        state
            .lock()
            .unwrap()
            .files
            .get(path)
            .expect("remote file")
            .clone()
    }

    /// The reported bug: a shorter, different remote file used to be appended
    /// to on a size check alone, joining old bytes with a new tail at exit 0.
    #[tokio::test]
    async fn shorter_different_remote_without_a_record_uploads_whole() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(17 * 1024 * 1024, 7);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(true);
        state
            .lock()
            .unwrap()
            .files
            .insert("/big.bin".to_string(), content(1024 * 1024, 99));

        let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", true)
            .await
            .expect("plan");
        assert!(matches!(plan.action, UploadAction::Whole));
        let ticket = plan.ticket.expect("the whole path writes a fresh record");
        provider
            .upload(&local, "/big.bin", None)
            .await
            .expect("upload");
        ticket.completed();

        assert_eq!(remote_bytes(&state, "/big.bin"), bytes);
        assert!(state.lock().unwrap().resume_offsets.is_empty());
        assert!(
            record_files(&store).is_empty(),
            "a completed upload removes its record"
        );
    }

    /// A server that refuses the size of a missing file without saying it is
    /// missing still leaves a record that can resume: seen live on vsftpd,
    /// where every `--partial` sent the whole file again.
    #[tokio::test]
    async fn a_size_refused_for_a_missing_file_still_records_its_absence() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(true);
        state.lock().unwrap().size_error = Some(SizeError::RefusedWhenMissing);
        let r = 6 * 1024 * 1024;

        seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
        state
            .lock()
            .unwrap()
            .files
            .insert("/big.bin".to_string(), bytes[..r].to_vec());

        let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", true)
            .await
            .expect("plan");
        assert!(matches!(plan.action, UploadAction::Resume { offset, .. } if offset == r as u64));
    }

    /// An interrupted upload of the same source resumes, and only the tail
    /// crosses the wire.
    #[tokio::test]
    async fn interrupted_upload_of_the_same_source_resumes_only_the_tail() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(true);
        let r = 1024 * 1024 + 500 * 1024;

        seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
        state
            .lock()
            .unwrap()
            .files
            .insert("/big.bin".to_string(), bytes[..r].to_vec());

        let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", true)
            .await
            .expect("plan");
        let offset = match plan.action {
            UploadAction::Resume { offset, .. } => offset,
            UploadAction::Whole => panic!("own partial with matching windows must resume"),
        };
        assert_eq!(offset, r as u64);
        let ticket = plan.ticket.expect("a resume holds the record lock");
        provider
            .resume_upload(&local, "/big.bin", offset, None)
            .await
            .expect("resume");
        ticket.completed();

        {
            let st = state.lock().unwrap();
            assert_eq!(st.resume_offsets, vec![r as u64]);
            assert_eq!(
                st.resume_bytes_sent,
                bytes.len() as u64 - r as u64,
                "only the tail is sent"
            );
            assert_eq!(st.upload_calls, 0, "no whole upload ran");
            assert_eq!(st.files["/big.bin"].as_slice(), bytes.as_slice());
        }
        assert!(record_files(&store).is_empty());
    }

    #[tokio::test]
    async fn source_changed_with_the_same_size_uploads_whole() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(true);
        let r = 1024 * 1024;

        seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
        state
            .lock()
            .unwrap()
            .files
            .insert("/big.bin".to_string(), bytes[..r].to_vec());
        // Same size and content, new mtime: a different version. The remote
        // windows still match, so only the source check can refuse.
        set_mtime(
            Path::new(&local),
            SystemTime::now() + Duration::from_secs(10),
        );

        let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", true)
            .await
            .expect("plan");
        assert!(matches!(plan.action, UploadAction::Whole));
        assert!(state.lock().unwrap().resume_offsets.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn replaced_local_file_with_same_size_and_mtime_uploads_whole() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(true);
        let r = 1024 * 1024;

        seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
        let original_mtime = std::fs::metadata(&local)
            .expect("metadata")
            .modified()
            .expect("mtime");
        // Recreate the file while the original still exists, so the inode
        // is certainly another one, then put the same mtime back.
        let replacement = local_dir.path().join("replacement.bin");
        std::fs::write(&replacement, &bytes).expect("write replacement");
        set_mtime(&replacement, original_mtime);
        std::fs::rename(&replacement, &local).expect("rename over");
        state
            .lock()
            .unwrap()
            .files
            .insert("/big.bin".to_string(), bytes[..r].to_vec());

        let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", true)
            .await
            .expect("plan");
        assert!(
            matches!(plan.action, UploadAction::Whole),
            "same size and mtime but another file id must not resume"
        );
    }

    #[tokio::test]
    async fn remote_replaced_by_a_different_file_uploads_whole() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(true);
        let r = 1024 * 1024;

        seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
        // The remote was replaced meanwhile by another, shorter file.
        state
            .lock()
            .unwrap()
            .files
            .insert("/big.bin".to_string(), content(r, 55));

        let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", true)
            .await
            .expect("plan");
        assert!(matches!(plan.action, UploadAction::Whole));
        assert!(state.lock().unwrap().resume_offsets.is_empty());
    }

    #[tokio::test]
    async fn remote_size_equal_to_remote_before_uploads_whole() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(true);
        let r = 1024 * 1024;

        // The remote already held r bytes, content matching, when the first
        // upload started, and still holds exactly r now: only the
        // remote_before rule can refuse the resume (test 2 shows the windows
        // would pass).
        state
            .lock()
            .unwrap()
            .files
            .insert("/big.bin".to_string(), bytes[..r].to_vec());
        seed_interrupted(&store, &mut provider, &local, "/big.bin").await;

        let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", true)
            .await
            .expect("plan");
        assert!(matches!(plan.action, UploadAction::Whole));
        assert!(state.lock().unwrap().resume_offsets.is_empty());
    }

    #[tokio::test]
    async fn wrong_bytes_in_the_tail_window_upload_whole() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let local_len = 20 * 1024 * 1024;
        let r = 5 * 1024 * 1024;
        let bytes = content(local_len, 11);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(true);

        seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
        // r is past head + tail, so the tail window is read on its own. A
        // hole an out-of-order server left inside it must be seen.
        let mut holed = bytes[..r].to_vec();
        let hole_at = r - 1024 * 1024;
        for b in &mut holed[hole_at..hole_at + 4096] {
            *b = 0;
        }
        assert_ne!(
            &holed[hole_at..hole_at + 4096],
            &bytes[hole_at..hole_at + 4096],
            "the hole must actually differ from the local bytes"
        );
        state
            .lock()
            .unwrap()
            .files
            .insert("/big.bin".to_string(), holed);

        let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", true)
            .await
            .expect("plan");
        assert!(matches!(plan.action, UploadAction::Whole));
        assert!(
            state
                .lock()
                .unwrap()
                .read_ranges
                .contains(&(r as u64 - TAIL_WINDOW, TAIL_WINDOW)),
            "the tail window was read and mismatched"
        );
    }

    #[tokio::test]
    async fn provider_without_append_uploads_whole_with_no_extra_request() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(17 * 1024 * 1024, 5);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(false);
        state
            .lock()
            .unwrap()
            .files
            .insert("/big.bin".to_string(), content(1024 * 1024, 9));

        let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", true)
            .await
            .expect("plan");
        assert!(matches!(plan.action, UploadAction::Whole));
        assert!(plan.ticket.is_none());
        {
            let st = state.lock().unwrap();
            assert_eq!(st.size_calls, 0, "no remote request without append");
            assert!(st.read_ranges.is_empty());
        }
        assert!(record_files(&store).is_empty(), "no record is written");

        // The whole upload works, where the size-only resume failed with
        // NotSupported.
        provider
            .upload(&local, "/big.bin", None)
            .await
            .expect("upload");
        assert_eq!(remote_bytes(&state, "/big.bin"), bytes);
    }

    #[tokio::test]
    async fn small_source_uploads_whole_with_no_extra_request() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(512 * 1024, 5);
        let local = local_file(local_dir.path(), "small.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(true);
        state
            .lock()
            .unwrap()
            .files
            .insert("/small.bin".to_string(), content(100 * 1024, 9));

        let plan = plan_upload(&mut provider, Some(&store), &local, "/small.bin", true)
            .await
            .expect("plan");
        assert!(matches!(plan.action, UploadAction::Whole));
        assert!(plan.ticket.is_none());
        assert_eq!(state.lock().unwrap().size_calls, 0);
        assert!(record_files(&store).is_empty());
    }

    #[tokio::test]
    async fn a_busy_record_is_waited_for_and_then_declined() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(true);
        let r = 1024 * 1024;

        seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
        // Another process holds the record lock: its upload is running, and
        // an append at the same time would duplicate bytes.
        let record = record_files(&store).pop().expect("one record");
        // Waited for: a child another test forks holds a copy of the lock just
        // released until it execs.
        let held = wait_for_record_lock(&record)
            .await
            .unwrap()
            .expect("the test holds the lock");
        state
            .lock()
            .unwrap()
            .files
            .insert("/big.bin".to_string(), bytes[..r].to_vec());

        for want_resume in [true, false] {
            let declined =
                plan_upload(&mut provider, Some(&store), &local, "/big.bin", want_resume)
                    .await
                    .expect_err("two uploads of one file to one place");
            assert!(
                matches!(&declined, ProviderError::TransferFailed(m) if m.contains("another upload")),
                "{declined:?}"
            );
        }

        // An upload just stopped lets go of its record: the wait finds it.
        let (plan, ()) = tokio::join!(
            plan_upload(&mut provider, Some(&store), &local, "/big.bin", true),
            async {
                tokio::time::sleep(LOCK_WAIT / 3).await;
                drop(held);
            }
        );
        let plan = plan.expect("the record is free again");
        assert!(matches!(plan.action, UploadAction::Resume { offset, .. } if offset == r as u64));
    }

    /// Two files sent to one destination: the second waits for the first, and
    /// is declined while that one runs, or the append of one could land on the
    /// bytes of the other.
    #[tokio::test]
    async fn uploads_of_two_files_to_one_destination_exclude_each_other() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let first = local_file(local_dir.path(), "first.bin", &content(18 * 1024 * 1024, 3));
        let second = local_file(
            local_dir.path(),
            "second.bin",
            &content(17 * 1024 * 1024, 9),
        );
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, _) = MockProvider::new(true);
        let running = plan_upload(&mut provider, Some(&store), &first, "/x.bin", false)
            .await
            .expect("plan");
        for want_resume in [true, false] {
            let declined = plan_upload(&mut provider, Some(&store), &second, "/x.bin", want_resume)
                .await
                .expect_err("two uploads to one place");
            assert!(
                matches!(&declined, ProviderError::TransferFailed(m) if m.contains("another upload")),
                "{declined:?}"
            );
        }
        // Another destination is not kept waiting.
        let elsewhere = plan_upload(&mut provider, Some(&store), &second, "/y.bin", false).await;
        assert!(elsewhere.expect("another destination").ticket.is_some());

        let (plan, ()) = tokio::join!(
            plan_upload(&mut provider, Some(&store), &second, "/x.bin", false),
            async {
                tokio::time::sleep(LOCK_WAIT / 3).await;
                drop(running);
            }
        );
        assert!(plan
            .expect("the destination is free again")
            .ticket
            .is_some());
    }

    /// Once another file has been sent to its destination, whole or in part,
    /// an interrupted upload has nothing to resume. Where the two files differ
    /// only between the windows nothing but the record can tell, and the tail
    /// of one would be joined to the head of the other.
    #[tokio::test]
    async fn another_file_sent_to_the_destination_ends_the_resume() {
        let local_dir = tempfile::tempdir().unwrap();
        let bytes = content(20 * 1024 * 1024, 3);
        let first = local_file(local_dir.path(), "first.bin", &bytes);
        let mut other = bytes[..17 * 1024 * 1024].to_vec();
        other[8 * 1024 * 1024] ^= 0xff;
        let second = local_file(local_dir.path(), "second.bin", &other);
        for completes in [true, false] {
            let store_dir = tempfile::tempdir().unwrap();
            let store = UploadResumeStore::new(store_dir.path());
            let (mut provider, state) = MockProvider::new(true);
            seed_interrupted(&store, &mut provider, &first, "/x.bin").await;
            let plan = plan_upload(&mut provider, Some(&store), &second, "/x.bin", false)
                .await
                .expect("plan");
            let ticket = plan.ticket.expect("ticket");
            let sent = if completes {
                ticket.completed();
                other.len()
            } else {
                drop(ticket);
                16 * 1024 * 1024
            };
            state
                .lock()
                .unwrap()
                .files
                .insert("/x.bin".to_string(), other[..sent].to_vec());
            let plan = plan_upload(&mut provider, Some(&store), &first, "/x.bin", true)
                .await
                .expect("plan");
            assert!(
                matches!(plan.action, UploadAction::Whole),
                "completes={completes}"
            );
        }
    }

    /// A source rewritten in place with its size and time kept is another
    /// version: joining its tail to the bytes already sent makes a file that
    /// never existed.
    #[tokio::test]
    async fn a_source_edited_in_place_with_its_time_put_back_uploads_whole() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "vault.hc", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(true);
        let r = 8 * 1024 * 1024;

        seed_interrupted(&store, &mut provider, &local, "/vault.hc").await;
        state
            .lock()
            .unwrap()
            .files
            .insert("/vault.hc".to_string(), bytes[..r].to_vec());
        let untouched = plan_upload(&mut provider, Some(&store), &local, "/vault.hc", true)
            .await
            .expect("plan");
        assert!(
            matches!(untouched.action, UploadAction::Resume { .. }),
            "setup: the untouched file must resume"
        );
        drop(untouched);
        // Between the two windows the plan compares.
        edit_in_place_keeping_the_time(&local, 1024 * 1024);

        let plan = plan_upload(&mut provider, Some(&store), &local, "/vault.hc", true)
            .await
            .expect("plan");
        assert!(
            matches!(plan.action, UploadAction::Whole),
            "the partial holds a byte of the older version"
        );
    }

    /// A record written before the change time was kept proves nothing: the
    /// upload starts again from zero, once and with no error, and its new
    /// record resumes the next interruption.
    #[tokio::test]
    async fn a_record_from_before_the_change_time_starts_again_once() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(true);
        let r = 8 * 1024 * 1024;

        seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
        let record = &record_files(&store)[0];
        let mut json: serde_json::Value =
            serde_json::from_slice(&fs::read(record).unwrap()).unwrap();
        json["source"]
            .as_object_mut()
            .unwrap()
            .remove("changed_unix_nanos");
        fs::write(record, serde_json::to_vec(&json).unwrap()).unwrap();
        {
            let mut st = state.lock().unwrap();
            st.files.insert("/big.bin".to_string(), bytes[..r].to_vec());
            // The upload from zero is interrupted in its turn, further on.
            st.upload_cut_at = Some(r + 4096);
        }

        let cut = desktop_upload(&state, &store, &local, true, |_| async {}).await;
        {
            let st = state.lock().unwrap();
            assert!(st.resume_offsets.is_empty(), "resumed on an older record");
            assert_eq!(st.upload_calls, 1, "one upload from zero");
        }
        assert!(cut.is_err(), "setup: the mock cuts it: {cut:?}");
        let outcome = desktop_upload(&state, &store, &local, true, |_| async {}).await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert!(remote_bytes(&state, "/big.bin") == bytes, "content");
        let st = state.lock().unwrap();
        assert_eq!(st.resume_offsets, vec![r as u64 + 4096]);
        assert_eq!(st.upload_calls, 1, "from zero once only");
    }

    /// A disk that gave the file another number since (CIFS with
    /// `noserverino`, a remount) does not cost the resume: size and both times
    /// are those of the record.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn a_file_the_disk_renumbered_is_still_resumed() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(true);
        let r = 8 * 1024 * 1024;

        seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
        let record = &record_files(&store)[0];
        let data = fs::read(record).unwrap();
        let mut json: serde_json::Value = serde_json::from_slice(&data).unwrap();
        let mut recent: UploadResumeRecord = serde_json::from_slice(&data).unwrap();
        recent.source.change_settled = false;
        let mut later = recent.source.clone();
        later.file_id.as_mut().unwrap().1 ^= 1;
        later.change_settled = true;
        assert!(!same_source(&recent.source, &later));
        json["source"]["change_settled"] = true.into();
        let number = json["source"]["file_id"][1].as_u64();
        json["source"]["file_id"][1] = (number.expect("setup: a number") ^ 1).into();
        fs::write(record, serde_json::to_vec(&json).unwrap()).unwrap();
        state
            .lock()
            .unwrap()
            .files
            .insert("/big.bin".to_string(), bytes[..r].to_vec());

        let outcome = desktop_upload(&state, &store, &local, true, |_| async {}).await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert!(remote_bytes(&state, "/big.bin") == bytes, "content");
        assert_eq!(
            state.lock().unwrap().resume_offsets,
            vec![r as u64],
            "the file was sent again from zero"
        );
    }

    /// An upload of a group on the mock server, as the desktop's default path
    /// runs it, with its records in `store`.
    async fn group_upload(
        state: &Arc<Mutex<MockState>>,
        store: &UploadResumeStore,
        local: &str,
        resume: bool,
    ) -> crate::transfer_domain::TransferOutcome {
        use crate::provider_transfer_executor::{
            ProviderExecutorSessionModel, ProviderUploadExecutor,
        };
        use crate::transfer_domain::TransferEntry;
        use crate::transfer_orchestrator::TransferExecutor;
        let provider: Box<dyn StorageProvider> = Box::new(MockProvider {
            state: Arc::clone(state),
        });
        let executor = ProviderUploadExecutor::new(
            Arc::new(crate::transfer_event_sink::NoopTransferSink),
            Arc::new(tokio::sync::Mutex::new(Some(provider))),
            crate::transfer_settings::ResolvedTransferSettings {
                requested_max_concurrent: 1,
                max_concurrent: 1,
                retry_count: 0,
                timeout_seconds: 30,
                download_segments: crate::transfer_settings::ResolvedDownloadSegments::explicit(1),
                sftp_download_preset: None,
            },
            None,
            tokio_util::sync::CancellationToken::new(),
            ProviderExecutorSessionModel::locked(Some(ProviderType::Sftp)),
            crate::transfer_dag::TransferCapabilities::default(),
        )
        .with_resume_uploads(resume);
        let upload = executor.execute(TransferEntry {
            id: "group".to_string(),
            display_name: "big.bin".to_string(),
            remote_path: "/big.bin".to_string(),
            local_path: local.to_string(),
            size: fs::metadata(local).unwrap().len(),
            modified: None,
        });
        DEFAULT_STORE_DIR
            .scope(store.directory().to_path_buf(), upload)
            .await
    }

    /// The desktop uploads through the group path unless told otherwise, so an
    /// interruption there must leave what Resume needs, and a finished upload
    /// must leave nothing.
    #[tokio::test]
    async fn an_interrupted_group_upload_can_be_resumed() {
        use crate::transfer_domain::TransferOutcome;
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let (_, state) = MockProvider::new(true);
        let r = 8 * 1024 * 1024;

        state.lock().unwrap().upload_cut_at = Some(r);
        let cut = group_upload(&state, &store, &local, false).await;
        assert!(matches!(cut, TransferOutcome::Failed(_)), "setup: {cut:?}");
        assert_eq!(
            remote_bytes(&state, "/big.bin").len(),
            r,
            "setup: a partial is there"
        );
        let outcome = desktop_upload(&state, &store, &local, true, |_| async {}).await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert!(remote_bytes(&state, "/big.bin") == bytes, "content");
        assert_eq!(
            state.lock().unwrap().resume_offsets,
            vec![r as u64],
            "Resume sent the whole file again"
        );
        assert!(record_files(&store).is_empty(), "record left");

        let whole = group_upload(&state, &store, &local, false).await;
        assert!(matches!(whole, TransferOutcome::Success), "{whole:?}");
        assert!(record_files(&store).is_empty(), "record left");
    }

    /// A group upload asked to resume sends only the tail of its own partial,
    /// and the whole file over one that is not.
    #[tokio::test]
    async fn a_group_upload_asked_to_resume_sends_the_tail() {
        use crate::transfer_domain::TransferOutcome;
        let local_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let r = 8 * 1024 * 1024;
        for (case, partial, resumed) in [
            ("ours", bytes[..r].to_vec(), true),
            ("unrelated", content(r, 77), false),
        ] {
            let store_dir = tempfile::tempdir().unwrap();
            let store = UploadResumeStore::new(store_dir.path());
            let (mut provider, state) = MockProvider::new(true);
            seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
            state
                .lock()
                .unwrap()
                .files
                .insert("/big.bin".to_string(), partial);

            let outcome = group_upload(&state, &store, &local, true).await;
            assert!(
                matches!(outcome, TransferOutcome::Success),
                "{case}: {outcome:?}"
            );
            assert!(remote_bytes(&state, "/big.bin") == bytes, "{case}: content");
            let st = state.lock().unwrap();
            let (offsets, whole) = if resumed {
                (vec![r as u64], 0)
            } else {
                (Vec::new(), 1)
            };
            assert_eq!(st.resume_offsets, offsets, "{case}: resumed from");
            assert_eq!(st.upload_calls, whole, "{case}: whole uploads");
            assert!(record_files(&store).is_empty(), "{case}: record left");
        }
    }

    /// The group upload of another file replaces the record of the earlier
    /// one: its partial is about to be cut.
    #[tokio::test]
    async fn a_group_upload_of_another_file_ends_the_earlier_resume() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let first = local_file(local_dir.path(), "first.bin", &content(18 * 1024 * 1024, 3));
        let second = local_file(
            local_dir.path(),
            "second.bin",
            &content(18 * 1024 * 1024, 9),
        );
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(true);
        seed_interrupted(&store, &mut provider, &first, "/big.bin").await;
        state.lock().unwrap().upload_cut_at = Some(8 * 1024 * 1024);
        let record = || fs::read_to_string(&record_files(&store)[0]).unwrap();
        assert!(record().contains("first.bin"), "setup: {}", record());
        group_upload(&state, &store, &second, false).await;
        assert!(record().contains("second.bin"), "{}", record());
        assert!(!record().contains("first.bin"), "{}", record());
    }

    /// A server that stores files but refuses to append to them gets the whole
    /// file: a resume is never an error where a plain upload works.
    #[tokio::test]
    async fn a_refused_append_sends_the_whole_file() {
        let local_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let r = 8 * 1024 * 1024;
        let refusals: [fn() -> ProviderError; 4] = [
            || ProviderError::PermissionDenied("mock: no append".to_string()),
            || ProviderError::NotSupported("mock: no append".to_string()),
            // What the FTP provider makes of a 550 to APPE.
            || ProviderError::InvalidPath("mock: 550".to_string()),
            || ProviderError::FtpRefused {
                code: 502,
                during: "APPE".to_string(),
            },
        ];
        for refusal in refusals {
            let case = refusal().to_string();
            let store_dir = tempfile::tempdir().unwrap();
            let store = UploadResumeStore::new(store_dir.path());
            let (mut provider, state) = MockProvider::new(true);
            seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
            {
                let mut st = state.lock().unwrap();
                st.files.insert("/big.bin".to_string(), bytes[..r].to_vec());
                st.append_refused = Some(refusal);
            }
            let outcome = desktop_upload(&state, &store, &local, true, |_| async {}).await;
            assert!(outcome.is_ok(), "{case}: {outcome:?}");
            assert!(remote_bytes(&state, "/big.bin") == bytes, "{case}: content");
            assert!(record_files(&store).is_empty(), "{case}: record left");
            assert_eq!(state.lock().unwrap().upload_calls, 1, "{case}");
        }
    }

    /// The whole upload overwrites what is there, so a partial that changed
    /// before the refusal is an error and stays as it is. So does ours when
    /// the refusal says nothing about appending: a full disk or a lost session
    /// would end the whole upload too, with the partial cut.
    #[tokio::test]
    async fn a_refused_append_overwrites_only_our_partial() {
        let local_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let r = 8 * 1024 * 1024;
        type Refusal = fn() -> ProviderError;
        let denied: Refusal = || ProviderError::PermissionDenied("mock: no append".to_string());
        let cases: [(&str, Refusal, Option<Vec<u8>>); 8] = [
            (
                "login",
                || ProviderError::FtpRefused {
                    code: 530,
                    during: "APPE".into(),
                },
                None,
            ),
            ("grow during read", denied, None),
            ("replace source", denied, None),
            ("another length", denied, Some(content(r + 1, 3))),
            ("other bytes", denied, Some(content(r, 77))),
            (
                "quota",
                || ProviderError::QuotaExceeded("mock".to_string()),
                None,
            ),
            (
                "session",
                || ProviderError::ConnectionLost("mock".to_string()),
                None,
            ),
            (
                "busy for now",
                || ProviderError::FtpRefused {
                    code: 450,
                    during: "APPE".to_string(),
                },
                None,
            ),
        ];
        for (case, refusal, replaced) in cases {
            let store_dir = tempfile::tempdir().unwrap();
            let store = UploadResumeStore::new(store_dir.path());
            let (mut provider, state) = MockProvider::new(true);
            seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
            let ours = bytes[..r].to_vec();
            let mut expected = replaced.clone().unwrap_or_else(|| ours.clone());
            if case == "grow during read" {
                expected.push(42);
                state.lock().unwrap().after_refusal = Some(Box::new(|files| {
                    files.get_mut("/big.bin").unwrap().push(42)
                }));
            }
            if case == "replace source" {
                let name = local.clone();
                state.lock().unwrap().after_refusal = Some(Box::new(move |_| {
                    fs::rename(&name, format!("{name}.old")).unwrap();
                    fs::write(name, b"replacement").unwrap();
                }));
            }
            {
                let mut st = state.lock().unwrap();
                st.files.insert("/big.bin".to_string(), ours);
                st.append_refused = Some(refusal);
                st.during_resume = replaced.map(|other| -> RemoteEdit {
                    Box::new(move |files: &mut RemoteFiles| {
                        files.insert("/big.bin".to_string(), other);
                    })
                });
            }
            let outcome = desktop_upload(&state, &store, &local, true, |_| async {}).await;
            assert!(outcome.is_err(), "{case}: {outcome:?}");
            if case == "replace source" {
                fs::remove_file(&local).unwrap();
                fs::rename(format!("{local}.old"), &local).unwrap();
            }
            assert!(remote_bytes(&state, "/big.bin") == expected, "{case}");
            assert_eq!(state.lock().unwrap().upload_calls, 0, "{case}");
        }
    }

    /// The limit the guide states: only the head and tail windows are
    /// compared, so a byte changed between them is not seen.
    #[tokio::test]
    async fn a_byte_changed_outside_the_windows_is_not_seen() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(true);
        let r = 8 * 1024 * 1024;

        seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
        for (changed_at, resumes) in [
            (HEAD_WINDOW as usize - 1, false),
            (1024 * 1024, true),
            (r - TAIL_WINDOW as usize, false),
        ] {
            let mut partial = bytes[..r].to_vec();
            partial[changed_at] ^= 0xff;
            state
                .lock()
                .unwrap()
                .files
                .insert("/big.bin".to_string(), partial);
            let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", true)
                .await
                .expect("plan");
            assert_eq!(
                matches!(plan.action, UploadAction::Resume { .. }),
                resumes,
                "byte {changed_at}"
            );
            // A whole plan rewrites the record over the partial it saw.
            drop(plan);
            state.lock().unwrap().files.clear();
            seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
        }
    }

    /// A file put in the partial's place after the check gets the tail and the
    /// right length: the read after the append reports it.
    #[tokio::test]
    async fn a_partial_replaced_after_the_check_is_reported() {
        let local_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let (mut provider, state) = MockProvider::new(true);
        let r = 8 * 1024 * 1024;
        let proof = ResumeProof {
            source: source_identity(&File::open(&local).unwrap(), &local).unwrap(),
            remote_modified: None,
        };
        for (partial, accepted) in [(bytes[..r].to_vec(), true), (content(r, 77), false)] {
            state
                .lock()
                .unwrap()
                .files
                .insert("/big.bin".to_string(), partial);
            let outcome =
                append_and_check(&mut provider, &local, "/big.bin", r as u64, &proof, None).await;
            assert_eq!(remote_bytes(&state, "/big.bin").len(), bytes.len());
            assert_eq!(outcome.is_ok(), accepted, "{outcome:?}");
        }
    }

    /// The remote partial, or the local file, that changed after the check is
    /// not the one that was proved: nothing is appended, whatever the bytes of
    /// the windows and the length say. The last chance to take the place of
    /// the local file is while the server answers for the remote one.
    #[tokio::test]
    async fn a_file_changed_between_the_check_and_the_append_gets_nothing() {
        for change in ["remote", "local", "local while the remote is asked"] {
            let local_dir = tempfile::tempdir().unwrap();
            let store_dir = tempfile::tempdir().unwrap();
            let bytes = content(18 * 1024 * 1024, 3);
            let local = local_file(local_dir.path(), "big.bin", &bytes);
            let store = UploadResumeStore::new(store_dir.path());
            let (mut provider, state) = MockProvider::new(true);
            let r = 8 * 1024 * 1024;
            seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
            {
                let mut st = state.lock().unwrap();
                st.files.insert("/big.bin".to_string(), bytes[..r].to_vec());
                st.modified = Some("2026-12-23 08:00:00".to_string());
            }
            let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", true)
                .await
                .expect("plan");
            let UploadAction::Resume { offset, proof } = plan.action else {
                panic!("its own partial resumes");
            };
            match change {
                "remote" => {
                    state.lock().unwrap().modified = Some("2026-12-23 08:00:01".to_string())
                }
                "local" => replace_keeping_size_and_time(&local),
                _ => {
                    let replaced = local.clone();
                    state.lock().unwrap().during_stat =
                        Some(Box::new(move || replace_keeping_size_and_time(&replaced)));
                }
            }
            let outcome =
                append_and_check(&mut provider, &local, "/big.bin", offset, &proof, None).await;
            assert!(
                matches!(&outcome, Err(ProviderError::TransferFailed(m)) if m.contains("was changed")),
                "{change}: {outcome:?}"
            );
            assert!(state.lock().unwrap().resume_offsets.is_empty(), "{change}");
        }
    }

    /// A version put at the local path while the tail is being sent is not
    /// what was uploaded, and an edit in place may have supplied some of the
    /// tail, which no window shows: neither is a success.
    #[tokio::test]
    async fn a_source_replaced_during_the_append_is_reported() {
        let local_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let (mut provider, state) = MockProvider::new(true);
        let r = 8 * 1024 * 1024;
        let proof = ResumeProof {
            source: source_identity(&File::open(&local).unwrap(), &local).unwrap(),
            remote_modified: None,
        };
        let replaced = local.clone();
        {
            let mut st = state.lock().unwrap();
            st.files.insert("/big.bin".to_string(), bytes[..r].to_vec());
            st.during_resume = Some(Box::new(move |_| replace_keeping_size_and_time(&replaced)));
        }
        let outcome =
            append_and_check(&mut provider, &local, "/big.bin", r as u64, &proof, None).await;
        assert!(
            matches!(&outcome, Err(ProviderError::TransferFailed(m)) if m.contains("was changed")),
            "{outcome:?}"
        );
    }

    /// The remote partial changed while the tail is being stored: the windows,
    /// read again afterwards, show it, and only them. A change between the two
    /// is not detected, as the guide says.
    #[tokio::test]
    async fn a_partial_changed_during_the_append_is_reported_by_the_windows() {
        let local_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let (mut provider, state) = MockProvider::new(true);
        let r = 8 * 1024 * 1024;
        let proof = ResumeProof {
            source: source_identity(&File::open(&local).unwrap(), &local).unwrap(),
            remote_modified: None,
        };
        for (changed_at, reported) in [(0, true), (r - 1, true), (1024 * 1024, false)] {
            {
                let mut st = state.lock().unwrap();
                st.files.insert("/big.bin".to_string(), bytes[..r].to_vec());
                st.during_resume = Some(Box::new(move |files| {
                    files.get_mut("/big.bin").unwrap()[changed_at] ^= 0xff;
                }));
            }
            let outcome =
                append_and_check(&mut provider, &local, "/big.bin", r as u64, &proof, None).await;
            assert_eq!(
                matches!(&outcome, Err(ProviderError::TransferFailed(m)) if m.contains("was changed")),
                reported,
                "byte {changed_at}: {outcome:?}"
            );
        }
    }

    /// A relative name is another file in another folder: the record of the
    /// first proves nothing there, even when the partial it finds matches in
    /// both windows. In its own folder, by either name, it resumes.
    #[tokio::test]
    async fn a_relative_name_is_bound_to_the_folder_of_the_session() {
        use crate::providers::directory::DirectoryProvider;
        let dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(dir.path(), "report.bin", &bytes);
        let root = dir.path().join("remote");
        for folder in ["one", "two"] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        let store = UploadResumeStore::new(store_dir.path());
        let mut provider =
            DirectoryProvider::local(root.clone()).with_volume_of(|_| Some("fixture".into()));
        provider.connect().await.unwrap();

        provider.cd("/one").await.unwrap();
        seed_interrupted(&store, &mut provider, &local, "report.bin").await;
        let mut partial = bytes[..8 * 1024 * 1024].to_vec();
        fs::write(root.join("one/report.bin"), &partial).unwrap();
        partial[1024 * 1024] ^= 0xff;
        fs::write(root.join("two/report.bin"), &partial).unwrap();

        for (folder, name, resumes) in [
            ("/one", "report.bin", true),
            ("/two", "/one/report.bin", true),
            ("/two", "report.bin", false),
        ] {
            provider.cd(folder).await.unwrap();
            let plan = plan_upload(&mut provider, Some(&store), &local, name, true)
                .await
                .expect("plan");
            assert_eq!(
                matches!(plan.action, UploadAction::Resume { .. }),
                resumes,
                "{name} in {folder}: {plan:?}"
            );
        }
    }

    /// A folder the session cannot tell is no proof: a relative name goes
    /// whole and leaves no record, whatever record there was. An absolute name
    /// does not depend on the folder and still resumes.
    #[tokio::test]
    async fn a_relative_name_in_an_unknown_folder_never_resumes() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(true);
        // The session's folder is `/`: both names are the same destination.
        seed_interrupted(&store, &mut provider, &local, "big.bin").await;
        {
            let mut st = state.lock().unwrap();
            for name in ["big.bin", "/big.bin"] {
                st.files
                    .insert(name.to_string(), bytes[..8 * 1024 * 1024].to_vec());
            }
        }
        for (name, folder_unknown, resumes) in [
            ("big.bin", false, true),
            ("/big.bin", true, true),
            ("big.bin", true, false),
        ] {
            state.lock().unwrap().folder_unknown = folder_unknown;
            let plan = plan_upload(&mut provider, Some(&store), &local, name, true)
                .await
                .expect("plan");
            assert_eq!(
                matches!(plan.action, UploadAction::Resume { .. }),
                resumes,
                "{name}, folder unknown: {folder_unknown}: {plan:?}"
            );
            assert_eq!(plan.ticket.is_some(), resumes);
        }
    }

    /// Two times before 1970 are two times: an edit in place that keeps the
    /// size, outside the windows, is seen by its time alone.
    #[tokio::test]
    async fn an_edit_of_a_source_dated_before_1970_uploads_whole() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let mut bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "old.bin", &bytes);
        let dated = |secs| set_mtime(Path::new(&local), UNIX_EPOCH - Duration::from_secs(secs));
        dated(200);
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(true);
        let r = 8 * 1024 * 1024;
        seed_interrupted(&store, &mut provider, &local, "/old.bin").await;
        let partial = bytes[..r].to_vec();
        state
            .lock()
            .unwrap()
            .files
            .insert("/old.bin".to_string(), partial);
        // Untouched, it still resumes.
        let plan = plan_upload(&mut provider, Some(&store), &local, "/old.bin", true)
            .await
            .expect("plan");
        assert!(matches!(plan.action, UploadAction::Resume { .. }));
        drop(plan);

        bytes[1024 * 1024] ^= 0xff;
        std::fs::write(&local, &bytes).unwrap();
        dated(100);
        let plan = plan_upload(&mut provider, Some(&store), &local, "/old.bin", true)
            .await
            .expect("plan");
        assert!(matches!(plan.action, UploadAction::Whole), "{plan:?}");
    }

    /// An upload given up after its reservation leaves the record of the one
    /// it waited for, whose partial can still be resumed, and no file of its
    /// own where there was none.
    #[tokio::test]
    async fn a_released_reservation_keeps_the_record_of_the_upload_before_it() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(true);

        let first = reserve_upload(&mut provider, Some(&store), &local, "/big.bin")
            .await
            .expect("reserve");
        assert!(first.may_have_waited());
        first.release();
        assert!(record_files(&store).is_empty());

        seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
        let r = 8 * 1024 * 1024;
        state
            .lock()
            .unwrap()
            .files
            .insert("/big.bin".to_string(), bytes[..r].to_vec());
        reserve_upload(&mut provider, Some(&store), &local, "/big.bin")
            .await
            .expect("reserve")
            .release();
        let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", true)
            .await
            .expect("plan");
        assert!(matches!(plan.action, UploadAction::Resume { offset, .. } if offset == r as u64));
    }

    /// Another port, or an account that differs only in case, is another
    /// place: the record of the first proves nothing there.
    #[tokio::test]
    async fn a_record_does_not_prove_another_target() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(true);
        seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
        state
            .lock()
            .unwrap()
            .files
            .insert("/big.bin".to_string(), bytes[..1024 * 1024].to_vec());
        for (host, account, resumes) in [
            ("mock.host:2121", "mock.account", false),
            ("mock.host", "Mock.Account", false),
            ("mock.host", "mock.account", true),
        ] {
            {
                let mut st = state.lock().unwrap();
                st.host = host.to_string();
                st.account = account.to_string();
            }
            let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", true)
                .await
                .expect("plan");
            assert_eq!(
                matches!(plan.action, UploadAction::Resume { .. }),
                resumes,
                "{account}@{host}"
            );
        }
    }

    /// The same for two local folders, by their real root: a name that differs
    /// only in case is another folder where the filesystem says so.
    #[tokio::test]
    async fn the_local_folder_target_is_its_real_root() {
        let base = tempfile::tempdir().unwrap();
        let mut targets = Vec::new();
        for name in ["one", "two"] {
            let root = base.path().join(name);
            std::fs::create_dir(&root).expect("create root");
            let mut provider = crate::providers::directory::DirectoryProvider::local(root.clone())
                .with_volume_of(|_| Some("fixture".into()));
            assert!(
                provider.resume_target("/big.bin").is_none(),
                "not connected yet"
            );
            provider.connect().await.expect("connect");
            let target = provider
                .resume_target("/big.bin")
                .expect("a connected folder");
            let real = root.canonicalize().expect("real root");
            assert_eq!(target.host, format!("{real:?}"));
            targets.push(target);
        }
        assert_ne!(targets[0], targets[1]);
    }

    #[tokio::test]
    async fn unknown_volume_serializes_whole_uploads_without_a_resume_record() {
        let dir = tempfile::tempdir().unwrap();
        let store = UploadResumeStore::new(dir.path().join("store"));
        let local = local_file(dir.path(), "source", &content(17 * 1024 * 1024, 1));
        let mut provider =
            crate::providers::directory::DirectoryProvider::local(dir.path().to_owned())
                .with_volume_of(|_| None);
        provider.connect().await.unwrap();
        let first = plan_upload(&mut provider, Some(&store), &local, "/dest", true)
            .await
            .unwrap();
        assert!(matches!(first.action, UploadAction::Whole));
        let ticket = first.ticket.unwrap();
        assert_eq!(fs::metadata(&ticket.record_path).unwrap().len(), 0);
        let other = plan_upload(&mut provider, Some(&store), &local, "dest", true);
        tokio::pin!(other);
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut other)
            .await
            .is_err());
        drop(ticket);
        assert!(matches!(other.await.unwrap().action, UploadAction::Whole));
    }

    /// Two drives take turns at one path, and the second one holds the same
    /// beginning: a copy of the first. The record of one never resumes on the
    /// other, wherever it is mounted, nor where no volume can be told.
    #[tokio::test]
    async fn a_drive_mounted_in_the_place_of_another_gets_the_whole_file() {
        type VolumeOf = fn(&Path) -> Option<String>;
        let one: VolumeOf = |_| Some("one".to_string());
        let two: VolumeOf = |_| Some("two".to_string());
        // The root stays, and only the folder below it is another volume.
        let two_below: VolumeOf = |path| {
            let below = path.components().any(|part| part.as_os_str() == "usb");
            Some(if below { "two" } else { "one" }.to_string())
        };
        let unknown: VolumeOf = |_| None;
        for (volume_of, resumes, case) in [
            (one, true, "the same drive"),
            (two, false, "another drive at the root"),
            (two_below, false, "another drive below the root"),
            (unknown, false, "no identity"),
        ] {
            let local_dir = tempfile::tempdir().unwrap();
            let remote_dir = tempfile::tempdir().unwrap();
            let store_dir = tempfile::tempdir().unwrap();
            let bytes = content(17 * 1024 * 1024, 21);
            let local = local_file(local_dir.path(), "big.bin", &bytes);
            let store = UploadResumeStore::new(store_dir.path());
            let folder = remote_dir.path().join("usb");
            std::fs::create_dir(&folder).expect("setup: the mount folder");
            let on = |volume_of| {
                crate::providers::directory::DirectoryProvider::local(
                    remote_dir.path().to_path_buf(),
                )
                .with_volume_of(volume_of)
            };
            // The folders of the upload do not exist yet when it is recorded.
            let remote = "/usb/new/big.bin";
            let mut provider = on(one);
            provider.connect().await.expect("setup: connect");
            seed_interrupted(&store, &mut provider, &local, remote).await;
            std::fs::create_dir(folder.join("new")).expect("setup: the folder");
            std::fs::write(folder.join("new/big.bin"), &bytes[..8 * 1024 * 1024])
                .expect("setup: the partial");

            let mut provider = on(volume_of);
            provider.connect().await.expect("setup: connect again");
            let plan = plan_upload(&mut provider, Some(&store), &local, remote, true)
                .await
                .expect("setup: a plan");
            assert_eq!(
                matches!(plan.action, UploadAction::Resume { .. }),
                resumes,
                "{case}: {:?}",
                plan.action
            );
        }
    }

    /// A missing file whose name reads like a transport failure is a missing
    /// file, and the upload goes whole.
    #[tokio::test]
    async fn a_file_named_like_a_lost_session_is_only_missing() {
        let local_dir = tempfile::tempdir().unwrap();
        let remote_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(17 * 1024 * 1024, 21);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let mut provider =
            crate::providers::directory::DirectoryProvider::local(remote_dir.path().to_path_buf())
                .with_volume_of(|_| Some("fixture".into()));
        provider.connect().await.expect("connect");
        let remote = "/connection reset.bin";
        assert!(is_session_closed_error_message(remote));

        seed_interrupted(&store, &mut provider, &local, remote).await;
        let plan = plan_upload(&mut provider, Some(&store), &local, remote, true)
            .await
            .expect("a missing file is not a lost session");
        assert!(matches!(plan.action, UploadAction::Whole));
        assert!(session_lost(&ProviderError::Other(
            "connection reset by peer".to_string()
        )));
    }

    #[tokio::test]
    async fn corrupt_record_uploads_whole_and_is_rewritten() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(true);
        let r = 1024 * 1024;

        seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
        let record = record_files(&store).pop().expect("one record");
        std::fs::write(&record, b"not json at all").expect("corrupt the record");
        state
            .lock()
            .unwrap()
            .files
            .insert("/big.bin".to_string(), bytes[..r].to_vec());

        let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", true)
            .await
            .expect("plan");
        assert!(matches!(plan.action, UploadAction::Whole));
        // Dropped before the read: on Windows the lock refuses other handles.
        drop(plan.ticket.expect("the whole path rewrites the record"));
        let parsed: UploadResumeRecord =
            serde_json::from_slice(&std::fs::read(&record).expect("read record"))
                .expect("the fresh record parses");
        assert_eq!(parsed.schema_version, UPLOAD_RESUME_SCHEMA_VERSION);
    }

    /// The reservation of an upload of `source` that holds `lock` on `path`.
    fn reservation(path: &Path, lock: File, source: &str) -> UploadReservation {
        let file = File::open(source).unwrap();
        UploadReservation {
            held: Some(HeldRecord {
                lock_only: false,
                record_path: path.to_path_buf(),
                lock,
                local_path: source.to_string(),
                remote_path: "/f".to_string(),
                source: source_identity(&file, source).unwrap(),
                local_file: file,
                destination: CheckpointDestinationIdentity {
                    provider: String::new(),
                    protocol: String::new(),
                    host: String::new(),
                    account: String::new(),
                    remote_path: "/f".to_string(),
                },
            }),
            waited: false,
        }
    }

    /// How an upload of a source gives back the record at a path, whose lock it
    /// holds.
    type End = fn(&Path, File, &str);

    /// The two ways it does.
    const ENDS: [(&str, End); 2] = [
        ("finished", |path, lock, _| {
            UploadTicket {
                record_path: path.to_path_buf(),
                _lock: lock,
            }
            .completed()
        }),
        ("given up", |path, lock, source| {
            reservation(path, lock, source).release()
        }),
    ];

    /// CodeRabbit 5051091377 on #1789: an upload that had opened the record of
    /// one that was ending got the lock of a file already removed, next to a
    /// third upload that made a new record. The second one is stopped here
    /// between its two steps, which are under the guard, while the first ends.
    #[test]
    fn an_upload_that_ends_while_another_opens_its_record_leaves_one_holder() {
        for (case, end) in ENDS {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a".repeat(64));
            let source = local_file(dir.path(), "source", b"");
            let first = open_record_lock(&path).unwrap().expect("free");
            let guard = lock_guard(&path, Duration::ZERO).unwrap().expect("free");
            let second = OpenOptions::new().write(true).open(&path).unwrap();
            std::thread::scope(|scope| {
                let ending = scope.spawn(|| end(&path, first, &source));
                // It waits for the guard. The time only lets a wrong one end.
                let asked = std::time::Instant::now();
                while !ending.is_finished() && asked.elapsed() < Duration::from_millis(300) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                let second_has_it = second.try_lock().is_ok();
                drop(guard);
                ending.join().unwrap();
                let third = open_record_lock(&path).unwrap();
                assert!(
                    !(second_has_it && third.is_some()),
                    "{case}: two uploads to one place"
                );
            });
        }
    }

    /// While another process has the guard no record is opened, and an upload
    /// that ends leaves its record there, one that proves nothing.
    #[test]
    fn without_the_guard_no_record_is_opened_or_removed() {
        for (case, end) in ENDS {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a".repeat(64));
            let free = dir.path().join("b".repeat(64));
            let source = local_file(dir.path(), "source", b"");
            let mut lock = open_record_lock(&path).unwrap().expect("free");
            if case == "finished" {
                lock.write_all(b"{}").unwrap();
            }
            let guard = lock_guard(&path, Duration::ZERO).unwrap().expect("free");
            assert!(open_record_lock(&free).unwrap().is_none(), "opened");
            assert!(!free.exists(), "made");
            end(&path, lock, &source);
            drop(guard);
            let left = std::fs::metadata(&path).map(|meta| meta.len());
            assert_eq!(left.ok(), Some(0), "{case}: what is left");
        }
    }

    /// The architecture finding of the review of 6113944d4 on #1789: a guard
    /// that cannot be opened read as "no other upload", next to one that held
    /// the record. A record nobody holds is still not taken.
    #[test]
    fn a_guard_that_cannot_be_opened_does_not_hide_a_running_upload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a".repeat(64));
        let free = dir.path().join("b".repeat(64));
        let running = open_record_lock(&path).unwrap().expect("free");
        std::fs::remove_file(dir.path().join(GUARD)).unwrap();
        std::fs::create_dir(dir.path().join(GUARD)).unwrap();
        assert!(open_record_lock(&path).unwrap().is_none(), "it is running");
        assert!(open_record_lock(&free).is_err());
        assert!(!free.exists(), "made");
        drop(running);
        assert!(open_record_lock(&path).is_err(), "nobody has it");
    }

    #[test]
    fn prune_removes_expired_records_and_keeps_locked_ones() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("a".repeat(64));
        let locked = dir.path().join("b".repeat(64));
        let fresh = dir.path().join("c".repeat(64));
        for path in [&old, &locked, &fresh] {
            std::fs::write(path, b"{}").expect("write record");
        }
        let eight_days_ago = SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60);
        set_mtime(&old, eight_days_ago);
        set_mtime(&locked, eight_days_ago);
        let held = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&locked)
            .expect("open record");
        held.try_lock().expect("lock the old record");

        let store = UploadResumeStore::new(dir.path());
        store.ensure_open().expect("open prunes");

        assert!(!old.exists(), "an expired unlocked record is pruned");
        assert!(locked.exists(), "a locked record is never pruned");
        assert!(fresh.exists(), "a fresh record is kept");
    }

    #[test]
    fn prune_caps_the_store_at_the_record_limit() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        // The higher the number, the older the record.
        for i in 0..300u32 {
            let path = dir.path().join(format!("{i:064x}"));
            std::fs::write(&path, b"{}").expect("write record");
            set_mtime(&path, now - Duration::from_secs(u64::from(i) * 60));
        }
        let store = UploadResumeStore::new(dir.path());
        store.ensure_open().expect("open prunes");
        assert_eq!(record_files(&store).len(), MAX_RECORDS);
        for i in 0..300u32 {
            assert_eq!(
                dir.path().join(format!("{i:064x}")).exists(),
                (i as usize) < MAX_RECORDS,
                "record {i}: the newest stay"
            );
        }
    }

    #[tokio::test]
    async fn unprovable_endpoint_uploads_whole_without_a_ticket() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(17 * 1024 * 1024, 5);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(true);
        {
            let mut st = state.lock().unwrap();
            st.host.clear();
            st.account.clear();
        }
        state
            .lock()
            .unwrap()
            .files
            .insert("/big.bin".to_string(), content(1024 * 1024, 9));

        let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", true)
            .await
            .expect("plan");
        assert!(matches!(plan.action, UploadAction::Whole));
        assert!(plan.ticket.is_none());
        assert_eq!(state.lock().unwrap().size_calls, 0);
        assert!(record_files(&store).is_empty());
    }

    #[tokio::test]
    async fn unusable_store_uploads_whole_without_a_ticket() {
        let blocker = tempfile::tempdir().unwrap();
        let file_as_dir = blocker.path().join("not-a-dir");
        std::fs::write(&file_as_dir, b"x").expect("write blocker");
        let store = UploadResumeStore::new(&file_as_dir);
        let local_dir = tempfile::tempdir().unwrap();
        let bytes = content(17 * 1024 * 1024, 5);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let (mut provider, _state) = MockProvider::new(true);

        let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", false)
            .await
            .expect("a store failure never fails the upload");
        assert!(matches!(plan.action, UploadAction::Whole));
        assert!(plan.ticket.is_none());
    }

    /// A record that can never be opened, a folder in its place here, is not a
    /// reason to refuse the upload.
    #[tokio::test]
    async fn an_unusable_record_uploads_whole_without_a_ticket() {
        let dir = tempfile::tempdir().unwrap();
        let local = local_file(dir.path(), "big.bin", &content(17 * 1024 * 1024, 5));
        for name in ["the record", GUARD] {
            let store_dir = tempfile::tempdir().unwrap();
            let store = UploadResumeStore::new(store_dir.path());
            let (mut provider, _state) = MockProvider::new(true);
            seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
            let path = match name {
                GUARD => store_dir.path().join(GUARD),
                _ => record_files(&store).pop().expect("one record"),
            };
            std::fs::remove_file(&path).unwrap();
            std::fs::create_dir(&path).unwrap();
            let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", false)
                .await
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(matches!(plan.action, UploadAction::Whole), "{name}");
            assert!(plan.ticket.is_none(), "{name}");
        }
    }

    /// CodeRabbit 5052569117 on #1789: with too few descriptors left to open
    /// the guard and the record, a second upload to a place in use went ahead
    /// without a ticket. In a process of its own, whose descriptors no other
    /// test takes or gives back.
    #[cfg(unix)]
    #[test]
    fn without_descriptors_an_upload_to_a_place_in_use_is_refused() {
        const CHILD: &str = "AEROFTP_UPLOAD_RESUME_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "upload_resume::tests::without_descriptors_an_upload_to_a_place_in_use_is_refused",
                    "--exact",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        let limit = rustix::process::Rlimit {
            current: Some(128),
            maximum: rustix::process::getrlimit(rustix::process::Resource::Nofile).maximum,
        };
        rustix::process::setrlimit(rustix::process::Resource::Nofile, limit).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let local = local_file(dir.path(), "big.bin", &content(17 * 1024 * 1024, 5));
            let store = UploadResumeStore::new(dir.path().join("store"));
            let (mut provider, _state) = MockProvider::new(true);
            let first = reserve_upload(&mut provider, Some(&store), &local, "/big.bin")
                .await
                .unwrap();
            assert!(first.held.is_some(), "setup: the place is in use");
            // The source, the guard and the record need one each.
            for free in (0..=3).rev() {
                let mut taken = Vec::new();
                while let Ok(file) = File::open("/dev/null") {
                    taken.push(file);
                }
                taken.truncate(taken.len() - free);
                let second = reserve_upload(&mut provider, Some(&store), &local, "/big.bin").await;
                drop(taken);
                let refused = second.err().map(|e| e.to_string()).unwrap_or_default();
                assert!(
                    refused.contains("another upload to /big.bin"),
                    "{free} descriptors left: not refused: {refused:?}"
                );
            }
        });
    }

    /// A caller that runs the upload again gets the loss as an error. The one
    /// that does not checks again: only a server that still answers after a
    /// second loss gets the whole file. The record of the partial stays, and
    /// is held as long as the plan is.
    #[tokio::test]
    async fn a_session_lost_during_the_checks() {
        let local_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let r = 1024 * 1024;

        for lost_as in NO_ANSWER {
            let error = lost_as.to_provider_error().to_string();
            let store_dir = tempfile::tempdir().unwrap();
            let store = UploadResumeStore::new(store_dir.path());
            let (mut provider, state) = MockProvider::new(true);
            seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
            {
                let mut st = state.lock().unwrap();
                st.files.insert("/big.bin".to_string(), bytes[..r].to_vec());
                st.lost_as = Some(lost_as);
                st.lost_sessions = 1;
            }
            let record = fs::read(&record_files(&store)[0]).unwrap();

            let err = reserve_upload(&mut provider, Some(&store), &local, "/big.bin")
                .await
                .expect("reserve")
                .plan(&mut provider, true)
                .await
                .expect_err("a lost session is reported, not swallowed");
            assert_eq!(err.to_string(), error);
            assert_eq!(fs::read(&record_files(&store)[0]).unwrap(), record);

            for (lost, reads_lose_session, resumes) in [
                (1, false, Some(true)),
                (2, false, Some(true)),
                (0, true, Some(false)),
                (3, false, None),
                (0, false, Some(true)),
            ] {
                {
                    let mut st = state.lock().unwrap();
                    st.lost_sessions = lost;
                    st.reads_lose_session = reads_lose_session;
                }
                let case = format!("{error}: {lost} times, by the reads: {reads_lose_session}");
                let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", true).await;
                let path = &record_files(&store)[0];
                match (plan, resumes) {
                    (Ok(plan), Some(resumes)) => {
                        let offset = match plan.action {
                            UploadAction::Resume { offset, .. } => Some(offset),
                            UploadAction::Whole => None,
                        };
                        assert_eq!(offset, resumes.then_some(r as u64), "{case}");
                        assert!(open_record_lock(path).unwrap().is_none(), "{case}: free");
                    }
                    (Err(e), None) => assert_eq!(e.to_string(), error, "{case}"),
                    (plan, _) => panic!("{case}: {plan:?}"),
                }
                assert_eq!(fs::read(path).unwrap(), record, "{case}");
            }
        }
    }

    /// An upload that asks for no resume starts whatever the server says, but
    /// one that got no answer knows nothing about the partial: the record of
    /// the same source stays, and a later resume goes on from it.
    #[tokio::test]
    async fn a_plain_upload_without_an_answer_keeps_the_record() {
        let local_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let r = 1024 * 1024;
        for lost_as in NO_ANSWER {
            let store_dir = tempfile::tempdir().unwrap();
            let store = UploadResumeStore::new(store_dir.path());
            let (mut provider, state) = MockProvider::new(true);
            seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
            {
                let mut st = state.lock().unwrap();
                st.files.insert("/big.bin".to_string(), bytes[..r].to_vec());
                st.lost_as = Some(lost_as);
                st.lost_sessions = usize::MAX;
            }
            let record = fs::read(&record_files(&store)[0]).unwrap();
            seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
            assert_eq!(fs::read(&record_files(&store)[0]).unwrap(), record);

            state.lock().unwrap().lost_sessions = 0;
            let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", true)
                .await
                .expect("plan");
            assert!(
                matches!(plan.action, UploadAction::Resume { offset, .. } if offset == r as u64)
            );
        }

        // Another source has nothing to keep: its record proves nothing yet.
        let store_dir = tempfile::tempdir().unwrap();
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(true);
        seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
        local_file(local_dir.path(), "big.bin", &content(17 * 1024 * 1024, 9));
        state.lock().unwrap().lost_sessions = usize::MAX;
        seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
        let record = fs::read(&record_files(&store)[0]).unwrap();
        let record: UploadResumeRecord = serde_json::from_slice(&record).unwrap();
        assert_eq!(record.source.size, 17 * 1024 * 1024);
        assert_eq!(record.remote_before, RemoteBefore::Unknown);
    }

    /// How the scripted FTP server ends a session instead of answering a
    /// `SIZE`: for good, refusing the next connection or its login, or once,
    /// without a word or with a 421.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum FtpEnd {
        Unreachable,
        LoginRefused,
        Silent,
        Goodbye,
    }

    /// What that server holds under every name (empty: no file), and whether
    /// its next `SIZE` ends the session.
    #[derive(Default)]
    struct FtpHeld {
        partial: Vec<u8>,
        ending: bool,
    }

    async fn scripted_ftp_server(
        listener: tokio::net::TcpListener,
        held: Arc<Mutex<FtpHeld>>,
        end: FtpEnd,
    ) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        while let Ok((stream, _)) = listener.accept().await {
            let (read, mut write) = stream.into_split();
            let mut lines = tokio::io::BufReader::new(read).lines();
            let mut data: Option<tokio::net::TcpListener> = None;
            let mut answer = "220 ready\r\n".to_string();
            loop {
                if write.write_all(answer.as_bytes()).await.is_err() {
                    break;
                }
                let Ok(Some(line)) = lines.next_line().await else {
                    break;
                };
                let (partial, ending) = {
                    let held = held.lock().unwrap();
                    (held.partial.clone(), held.ending)
                };
                answer = match line.split(' ').next().unwrap_or_default() {
                    "SIZE" if ending => match end {
                        FtpEnd::Unreachable => {
                            // Before the session, so the redial finds nobody.
                            drop(listener);
                            return;
                        }
                        FtpEnd::LoginRefused => break,
                        FtpEnd::Silent | FtpEnd::Goodbye => {
                            held.lock().unwrap().ending = false;
                            if end == FtpEnd::Goodbye {
                                let _ = write.write_all(b"421 closing\r\n").await;
                            }
                            break;
                        }
                    },
                    "SIZE" if partial.is_empty() => "550 No such file or directory\r\n".into(),
                    "SIZE" => format!("213 {}\r\n", partial.len()),
                    "USER" => "331 password\r\n".into(),
                    "PASS" if ending => "530 no\r\n".into(),
                    "PASS" => "230 in\r\n".into(),
                    "TYPE" => "200 ok\r\n".into(),
                    "PWD" => "257 \"/\"\r\n".into(),
                    "REST" => "350 go on\r\n".into(),
                    "PASV" => {
                        let bound = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                        let port = bound.local_addr().unwrap().port();
                        data = Some(bound);
                        format!("227 Passive (127,0,0,1,{},{})\r\n", port / 256, port % 256)
                    }
                    "RETR" => {
                        let (mut out, _) = data.take().unwrap().accept().await.unwrap();
                        let _ = write.write_all(b"150 opening\r\n").await;
                        let _ = out.write_all(&partial).await;
                        "226 done\r\n".into()
                    }
                    _ => "502 no\r\n".into(),
                };
            }
        }
    }

    /// The real FTP provider when the server ends the session at the first
    /// question of the checks. One that does not come back says nothing about
    /// the partial: an error, and the record as it was. One that does come
    /// back has the partial resumed, not replaced.
    #[tokio::test]
    async fn an_ftp_server_that_ends_the_session_keeps_the_partial() {
        use crate::providers::types::{FtpConfig, FtpTlsMode};
        let local_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let r = 1024 * 1024;
        let mut failures = Vec::new();
        for end in [
            FtpEnd::Unreachable,
            FtpEnd::LoginRefused,
            FtpEnd::Silent,
            FtpEnd::Goodbye,
        ] {
            let store_dir = tempfile::tempdir().unwrap();
            let store = UploadResumeStore::new(store_dir.path());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let held = Arc::new(Mutex::new(FtpHeld::default()));
            tokio::spawn(scripted_ftp_server(listener, Arc::clone(&held), end));
            let mut provider = crate::providers::FtpProvider::new(FtpConfig {
                host: "127.0.0.1".to_string(),
                port,
                username: "user".to_string(),
                password: secrecy::SecretString::from("pass".to_string()),
                tls_mode: FtpTlsMode::None,
                verify_cert: false,
                initial_path: Some("/".to_string()),
                trust_pasv_address: false,
            });
            provider.connect().await.expect("connect");
            seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
            let record = fs::read(&record_files(&store)[0]).unwrap();
            let parsed: UploadResumeRecord = serde_json::from_slice(&record).unwrap();
            assert_eq!(parsed.remote_before, RemoteBefore::Absent);

            *held.lock().unwrap() = FtpHeld {
                partial: bytes[..r].to_vec(),
                ending: true,
            };
            let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", true).await;
            let expected = match (&plan, end) {
                (Err(ProviderError::ConnectionFailed(_)), FtpEnd::Unreachable)
                | (Err(ProviderError::AuthenticationFailed(_)), FtpEnd::LoginRefused) => true,
                (Ok(plan), FtpEnd::Silent | FtpEnd::Goodbye) => {
                    matches!(plan.action, UploadAction::Resume { offset, .. } if offset == r as u64)
                }
                _ => false,
            };
            if !expected {
                failures.push(format!("{end:?}: {plan:?}"));
            }
            // Dropped before the read: on Windows the lock refuses other handles.
            drop(plan);
            assert_eq!(
                fs::read(&record_files(&store)[0]).unwrap(),
                record,
                "{end:?}"
            );
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// Where the system gives no file id, another file with the same size and
    /// time cannot be told apart, so nothing is resumed.
    #[test]
    fn a_source_without_a_file_id_proves_nothing() {
        let local_dir = tempfile::tempdir().unwrap();
        let local = local_file(local_dir.path(), "big.bin", b"x");
        let known = source_identity(&File::open(&local).unwrap(), &local).unwrap();
        let unknown = CheckpointSourceIdentity {
            file_id: None,
            ..known.clone()
        };
        assert!(same_source(&known, &known));
        assert!(!same_source(&unknown, &known));
        assert!(!same_source(&known, &unknown));
        assert!(!same_source(&unknown, &unknown));
    }

    /// The desktop upload command on the mock server, with its records in
    /// `store`; `meanwhile` runs next to it with the state it uses.
    async fn desktop_upload<F>(
        state: &Arc<Mutex<MockState>>,
        store: &UploadResumeStore,
        local: &str,
        resume: bool,
        meanwhile: impl FnOnce(tauri::AppHandle<tauri::test::MockRuntime>) -> F,
    ) -> Result<String, String>
    where
        F: std::future::Future<Output = ()>,
    {
        use crate::provider_commands::{provider_upload_file, ProviderState};
        use tauri::Manager;
        let app = tauri::test::mock_app();
        let provider_state = ProviderState::new();
        *provider_state.provider.lock().await = Some(Box::new(MockProvider {
            state: Arc::clone(state),
        }));
        app.manage(provider_state);
        let upload = provider_upload_file(
            app.handle().clone(),
            app.state::<ProviderState>(),
            local.to_string(),
            "/big.bin".to_string(),
            None,
            Some(false),
            Some(resume),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        let upload = DEFAULT_STORE_DIR.scope(store.directory().to_path_buf(), upload);
        tokio::join!(upload, meanwhile(app.handle().clone())).0
    }

    /// Desktop Resume: a proved partial gets its tail, also when the checks
    /// lose the session once; an unrelated shorter file, with or without a
    /// record, and a partial the server cannot serve are replaced whole.
    /// Each one ends identical and leaves no record.
    #[tokio::test]
    async fn desktop_resume_appends_only_to_a_proved_partial() {
        let local_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let r = 8 * 1024 * 1024;
        let ours = bytes[..r].to_vec();
        for (case, record, partial, lost, appends) in [
            ("ours", true, ours.clone(), 0, true),
            ("ours, session lost once", true, ours.clone(), 1, true),
            ("ours, session lost twice", true, ours.clone(), 2, true),
            ("ours, not readable", true, ours.clone(), 0, false),
            ("ours, no record", false, ours, 0, false),
            ("unrelated", true, content(r, 77), 0, false),
            ("unrelated, no record", false, content(r, 77), 0, false),
        ] {
            let store_dir = tempfile::tempdir().unwrap();
            let store = UploadResumeStore::new(store_dir.path());
            let (mut provider, state) = MockProvider::new(true);
            if record {
                seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
            }
            {
                let mut st = state.lock().unwrap();
                st.files.insert("/big.bin".to_string(), partial);
                st.lost_sessions = lost;
                st.reads_lose_session = case == "ours, not readable";
            }
            let outcome = desktop_upload(&state, &store, &local, true, |_| async {}).await;
            assert!(outcome.is_ok(), "{case}: {outcome:?}");
            assert!(remote_bytes(&state, "/big.bin") == bytes, "{case}: content");
            assert!(record_files(&store).is_empty(), "{case}: record left");
            let st = state.lock().unwrap();
            let appended = if appends { vec![r as u64] } else { Vec::new() };
            assert_eq!(st.resume_offsets, appended, "{case}");
            assert_eq!(st.upload_calls, usize::from(!appends), "{case}");
        }
    }

    /// A connection that does not come back is the command's error. Nothing is
    /// sent, so the partial and its record are there for the next Resume.
    #[tokio::test]
    async fn desktop_resume_without_a_connection_keeps_the_partial() {
        let local_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let r = 8 * 1024 * 1024;
        for lost_as in NO_ANSWER {
            let store_dir = tempfile::tempdir().unwrap();
            let store = UploadResumeStore::new(store_dir.path());
            let (mut provider, state) = MockProvider::new(true);
            seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
            let record = fs::read(&record_files(&store)[0]).unwrap();
            {
                let mut st = state.lock().unwrap();
                st.files.insert("/big.bin".to_string(), bytes[..r].to_vec());
                st.lost_as = Some(lost_as);
                st.lost_sessions = usize::MAX;
            }
            let outcome = desktop_upload(&state, &store, &local, true, |_| async {}).await;
            assert!(outcome.is_err(), "{outcome:?}");
            assert_eq!(state.lock().unwrap().upload_calls, 0);
            assert!(remote_bytes(&state, "/big.bin") == bytes[..r]);
            assert_eq!(fs::read(&record_files(&store)[0]).unwrap(), record);

            state.lock().unwrap().lost_sessions = 0;
            let outcome = desktop_upload(&state, &store, &local, true, |_| async {}).await;
            assert!(outcome.is_ok(), "{outcome:?}");
            assert!(remote_bytes(&state, "/big.bin") == bytes);
            assert_eq!(state.lock().unwrap().resume_offsets, [r as u64]);
        }
    }

    /// A Stop while the server is still answering a check, the first one or
    /// the one repeated after a lost session, ends the command as cancelled,
    /// sends nothing and keeps the record: the next Resume goes on from the
    /// same partial.
    #[tokio::test]
    async fn desktop_stop_during_the_checks_keeps_the_partial() {
        use crate::provider_commands::{ipc_result, ProviderState};
        use tauri::Manager;
        let local_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let r = 8 * 1024 * 1024;
        for lost in [0, 1] {
            let store_dir = tempfile::tempdir().unwrap();
            let store = UploadResumeStore::new(store_dir.path());
            let (mut provider, state) = MockProvider::new(true);
            seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
            let reading = Arc::new(tokio::sync::Notify::new());
            {
                let mut st = state.lock().unwrap();
                st.files.insert("/big.bin".to_string(), bytes[..r].to_vec());
                st.lost_sessions = lost;
                st.unanswered_read = Some(Arc::clone(&reading));
            }
            let stopped = tokio::time::timeout(
                Duration::from_secs(60),
                desktop_upload(&state, &store, &local, true, |app| async move {
                    reading.notified().await;
                    app.state::<ProviderState>().request_cancel().await;
                }),
            )
            .await
            .expect("a Stop ends the checks");
            let cancelled: Result<String, String> =
                ipc_result("provider_upload_file", Err(ProviderError::Cancelled));
            assert_eq!(stopped, cancelled, "lost {lost}");
            assert_eq!(remote_bytes(&state, "/big.bin").len(), r);
            assert_eq!(record_files(&store).len(), 1);
            {
                let mut st = state.lock().unwrap();
                assert!(st.resume_offsets.is_empty() && st.upload_calls == 0);
                st.unanswered_read = None;
            }

            let outcome = desktop_upload(&state, &store, &local, true, |_| async {}).await;
            assert!(outcome.is_ok(), "{outcome:?}");
            assert!(remote_bytes(&state, "/big.bin") == bytes);
            assert_eq!(state.lock().unwrap().resume_offsets, [r as u64]);
        }
    }

    #[tokio::test]
    async fn other_check_errors_fall_back_to_whole() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(18 * 1024 * 1024, 3);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, state) = MockProvider::new(true);
        let r = 1024 * 1024;

        seed_interrupted(&store, &mut provider, &local, "/big.bin").await;
        state
            .lock()
            .unwrap()
            .files
            .insert("/big.bin".to_string(), bytes[..r].to_vec());
        state.lock().unwrap().size_error = Some(SizeError::Permission);

        let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", true)
            .await
            .expect("a check error other than a lost session is not an error");
        assert!(matches!(plan.action, UploadAction::Whole));
        assert!(state.lock().unwrap().resume_offsets.is_empty());
    }

    #[tokio::test]
    async fn whole_plan_writes_the_record_before_the_upload() {
        let local_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(17 * 1024 * 1024, 5);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let (mut provider, _state) = MockProvider::new(true);

        // Without a resume request the record is still written, so a plain
        // upload killed halfway can be resumed by a later run that asks.
        let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", false)
            .await
            .expect("plan");
        assert!(matches!(plan.action, UploadAction::Whole));
        // Dropping the ticket keeps the record: an interrupted upload. It is
        // dropped before the read because on Windows the lock refuses others.
        drop(plan.ticket.expect("ticket"));
        let record = record_files(&store).pop().expect("one record");
        let parsed: UploadResumeRecord =
            serde_json::from_slice(&std::fs::read(&record).expect("read record"))
                .expect("record parses");
        assert_eq!(parsed.remote_before, RemoteBefore::Absent);
        assert_eq!(parsed.source.size, bytes.len() as u64);

        // A completed upload removes it.
        let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", false)
            .await
            .expect("plan");
        plan.ticket.expect("ticket").completed();
        assert!(record_files(&store).is_empty());
    }

    #[tokio::test]
    async fn local_folder_provider_whole_over_a_different_remote() {
        let local_dir = tempfile::tempdir().unwrap();
        let remote_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(17 * 1024 * 1024 + 777, 21);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let mut provider =
            crate::providers::directory::DirectoryProvider::local(remote_dir.path().to_path_buf())
                .with_volume_of(|_| Some("fixture".into()));
        provider.connect().await.expect("connect");
        std::fs::write(remote_dir.path().join("big.bin"), content(1024 * 1024, 77))
            .expect("seed remote");

        let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", true)
            .await
            .expect("plan");
        assert!(matches!(plan.action, UploadAction::Whole));
        let ticket = plan.ticket.expect("the whole path writes a record");
        provider
            .upload(&local, "/big.bin", None)
            .await
            .expect("upload");
        ticket.completed();

        assert_eq!(
            std::fs::read(remote_dir.path().join("big.bin")).expect("read remote"),
            bytes,
            "a shorter different remote is replaced whole, not appended to"
        );
    }

    #[tokio::test]
    async fn local_folder_provider_resumes_its_own_partial() {
        let local_dir = tempfile::tempdir().unwrap();
        let remote_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let bytes = content(17 * 1024 * 1024 + 777, 21);
        let local = local_file(local_dir.path(), "big.bin", &bytes);
        let store = UploadResumeStore::new(store_dir.path());
        let mut provider =
            crate::providers::directory::DirectoryProvider::local(remote_dir.path().to_path_buf())
                .with_volume_of(|_| Some("fixture".into()));
        provider.connect().await.expect("connect");

        // A first upload over an absent remote is interrupted: the record
        // stays, the remote holds the first r bytes.
        let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", false)
            .await
            .expect("plan");
        drop(plan.ticket.expect("ticket"));
        let r = 1024 * 1024 + 12345;
        std::fs::write(remote_dir.path().join("big.bin"), &bytes[..r]).expect("seed partial");

        let plan = plan_upload(&mut provider, Some(&store), &local, "/big.bin", true)
            .await
            .expect("plan");
        let offset = match plan.action {
            UploadAction::Resume { offset, .. } => offset,
            UploadAction::Whole => panic!("own partial with matching windows must resume"),
        };
        assert_eq!(offset, r as u64);
        let ticket = plan.ticket.expect("ticket");
        provider
            .resume_upload(&local, "/big.bin", offset, None)
            .await
            .expect("resume");
        ticket.completed();

        assert_eq!(
            std::fs::read(remote_dir.path().join("big.bin")).expect("read remote"),
            bytes,
            "the resumed upload lands the exact content"
        );
        assert!(record_files(&store).is_empty());
    }
}
