//! Delta sync adapter for the AeroSync sync loop.
//!
//! This module is the bridge between the sync loop (`sync.rs`) and the
//! rsync-over-SSH orchestrator (`rsync_over_ssh.rs`). It encapsulates:
//!
//! - Capability probing (cached per SSH session so we don't re-probe every file)
//! - Policy decisions (when to attempt delta vs fallback to classic transfer)
//! - Typed result with fallback reason, so the caller can log/report accurately
//!
//! The sync loop doesn't know (and shouldn't know) anything about rsync, SSH exec,
//! or remote probing: it just calls [`transfer_with_delta`] and gets back either
//! a success with real stats or a `used_delta = false` with a reason to use the
//! classic download/upload path.
//!
//! # Cross-OS status (PR-T11)
//! The adapter itself is cross-platform. The only Unix-only reachability
//! condition is the provider returning `None` from `delta_transport()` on
//! Windows when the `aerorsync` feature is disabled: in that
//! case `try_delta_transfer` short-circuits to `None` silently and the
//! caller proceeds with classic SFTP, identical to the behavior on Unix
//! for non-SFTP providers.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// Cross-platform. Binary-rsync code paths live behind `RsyncBinaryTransport`
// which is itself `#[cfg(unix)]`; the downcast/probe logic here works
// identically for the native prototype transport on Windows.
#![allow(dead_code)]

use crate::delta_transport::DeltaTransport;
use crate::providers::seen_local::Recall;
use crate::providers::sftp::{DeltaUploadTarget, SftpProvider};
use crate::rsync_over_ssh::{RsyncCapability, RsyncError, RsyncStats, DEFAULT_MIN_FILE_SIZE};
use regex::Regex;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
#[cfg(test)]
use tokio::sync::Mutex as TokioMutex;
use tokio::time::timeout;

/// Master switch for the aerorsync native-delta transport on the INTERACTIVE
/// GUI transfer commands (provider download/upload, FTP-family single-file
/// upload, editor save).
///
/// Re-enabled 2026-06-19 after the delta redesign landed
/// (docs/dev/roadmap/APPENDIX-AERORSYNC-DELTA-REDESIGN): the native driver now
/// emits wire-byte progress on the interactive path (Fix A, so the flagship bar
/// fills with real speed/ETA) and chunks oversized MSG_DATA payloads instead of
/// hard-failing (Fix B, so uploads larger than ~16 MiB complete). It had been
/// turned OFF earlier the same day precisely because the driver showed no
/// progress and failed large uploads. AeroSync and the CLI use their own delta
/// path (`sync.rs`) and are NOT gated by this switch.
///
/// Implemented as a function (not a `const`) so the GUI call sites read as a
/// normal runtime gate and stay free of the const-folding `overly_complex_bool_expr`
/// clippy lint; flipping the body toggles every gated site at once (revert to
/// `false` to fall back to the classic streaming transfer).
#[inline]
pub fn gui_delta_enabled() -> bool {
    true
}

/// Max length of a fallback/hard-error message surfaced outside the adapter.
/// rsync stderr can be verbose (thousands of chars for repeated warnings);
/// a generous but bounded cap keeps the MCP `errors[]` array manageable.
const MAX_REASON_LEN: usize = 512;

/// Redacts obvious user-path segments (`/home/<user>`, `/Users/<user>`,
/// `C:\Users\<user>`) and SSH key path hints from rsync stderr before it
/// flows to `DeltaSyncResult.fallback_reason`, `.hard_error`, UI, logs, and
/// MCP responses. Not a substitute for not logging paths at all, but avoids
/// the most common PII leaks without changing operator debuggability.
static USER_PATH_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        // POSIX user home (`/home/alice/...` or `/Users/alice/...`)
        Regex::new(r"(?i)/(?:home|users|root)/[^/\s]+").unwrap(),
        // Windows user home (`C:\Users\alice\...`)
        Regex::new(r"(?i)[A-Z]:\\\\?Users\\\\?[^\\\s]+").unwrap(),
        // `known_hosts` file path hint (rsync sometimes prints absolute path)
        Regex::new(r"(?i)\S*\.ssh[/\\][^\s)]+").unwrap(),
    ]
});

/// Every message this module surfaces can carry what the peer printed (a
/// refused login, a server's words), so credentials are scrubbed first, then
/// user paths, then the length is capped. The scrub runs before the cut: a
/// token the cut shortened below what the scrub recognises would otherwise
/// leave its first characters behind.
///
/// [`DeltaSyncResult::fallback`] and [`DeltaSyncResult::hard_error`] apply it
/// themselves, so a reason is redacted however it was built; the log lines
/// that quote a peer's words apply it too. A second pass changes nothing.
/// The local file a stage error names stays named: it is the user's own
/// target, and the error is useless without it.
fn sanitize_rsync_message(raw: &str) -> String {
    let mut s = crate::ai::sanitize_error_message(raw);
    for re in USER_PATH_PATTERNS.iter() {
        s = re.replace_all(&s, "<redacted>").to_string();
    }
    if s.len() > MAX_REASON_LEN {
        // The limit counts bytes and a message can hold any text (a user
        // name, a server's words): cut at the last character boundary at or
        // before it, never inside a character, which `truncate` panics on.
        let mut cut = MAX_REASON_LEN;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
        s.push_str("…[truncated]");
    }
    s
}

/// The warnings of a transfer as they may be shown: redacted, bounded, and on
/// one line each, whatever the server wrote.
pub(crate) fn shown_warnings(stats: &RsyncStats) -> Vec<String> {
    let shown =
        |warning: &String| sanitize_rsync_message(warning).replace(|c: char| c.is_control(), " ");
    stats.warnings.iter().map(shown).collect()
}

/// Direction of the file operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncDirection {
    Upload,
    Download,
}

/// Outcome of one delta-sync attempt.
///
/// Three mutually exclusive shapes:
/// - `used_delta = true` + `stats = Some(_)` → rsync completed successfully;
///   the caller should record the measured stats and proceed.
/// - `used_delta = false` + `fallback_reason = Some(_)` → delta path declined
///   (small file, unavailable auth, remote unavailable, transient failure). The caller
///   must fall back to the classic download/upload transparently.
/// - `used_delta = false` + `hard_error = Some(_)` → delta path refused for a
///   reason that MUST NOT trigger silent classic fallback (SSH host-key
///   mismatch, protocol invariant violation). The caller MUST surface the
///   error to the UI without retrying via classic SFTP.
#[derive(Debug)]
pub struct DeltaSyncResult {
    pub used_delta: bool,
    pub stats: Option<RsyncStats>,
    pub fallback_reason: Option<String>,
    /// When populated, the caller MUST surface this error and MUST NOT
    /// transparently retry via the classic-SFTP path. Mutually exclusive with
    /// `fallback_reason`.
    pub hard_error: Option<String>,
    /// With `fallback_reason` on a download: the metadata the classic
    /// download that takes over owes the file it writes. The caller writes
    /// that download through a [`ClassicFallbackStage`], which restores the
    /// metadata before it publishes the file.
    pub fallback_metadata: Option<Arc<dyn crate::delta_transport::ClassicFallbackMetadata>>,
    /// With `hard_error` on an upload: the server refused what was sent to it
    /// by delta. An upload without delta may still go through.
    pub delta_refused: bool,
    /// The user stopped the transfer ([`DeltaStop`]) before it ended. It comes
    /// with a `hard_error`, so that a caller that does not look here cannot
    /// take the ordinary path instead.
    pub cancelled: bool,
}

/// What tells a delta transfer that the user pressed Stop. Every function that
/// runs one asks for it, so no caller can leave it out without saying so.
#[derive(Debug, Clone, Copy)]
pub enum DeltaStop<'a> {
    Token(&'a tokio_util::sync::CancellationToken),
    Flag(&'a std::sync::atomic::AtomicBool),
    /// The caller has no signal of its own. Dropping the call is what ends
    /// the transfer.
    OnDrop,
}

impl DeltaStop<'_> {
    async fn pressed(self) {
        match self {
            Self::Token(token) => token.cancelled().await,
            Self::Flag(flag) => {
                while !flag.load(std::sync::atomic::Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
            Self::OnDrop => std::future::pending().await,
        }
    }
}

/// Calls the download back when the call that runs it is itself dropped.
struct CallBackOnDrop(Recall);

impl Drop for CallBackOnDrop {
    fn drop(&mut self) {
        self.0.call_back();
    }
}

/// Run a delta transfer until it ends, or until the user stops it (`None`). A
/// transfer that has ended counts with its real result, also when Stop came in
/// the same moment, and so does a download that is taking the name of its file.
/// Any other is dropped here: its SSH session and its temporary end with it.
/// Callers box the transfer: its state would otherwise sit in every future above.
async fn until_stopped<T>(
    stop: DeltaStop<'_>,
    transfer: impl std::future::Future<Output = T>,
) -> Option<T> {
    let recall = Recall::default();
    let _dropped = CallBackOnDrop(recall.clone());
    let transfer = recall.scope(transfer);
    tokio::pin!(transfer);
    tokio::select! {
        biased;
        ended = &mut transfer => return Some(ended),
        () = stop.pressed() => {}
    }
    if recall.call_back() {
        return None;
    }
    Some(transfer.await)
}

/// Verdict returned by the preventive eligibility gate.
///
/// This is intentionally smaller than [`DeltaSyncResult`]: the UI gate only
/// needs to know whether the current SFTP session can use delta sync right now
/// and, when it cannot, the sanitized reason that should be surfaced to the
/// user before the classic transfer starts.
#[derive(Debug, Clone)]
pub struct DeltaEligibilityStatus {
    pub eligible: bool,
    pub reason: Option<String>,
    /// A refusal the run must not go past (a pinned session key that is not
    /// the login key, a rejected host key), kept apart from an ordinary
    /// "delta unavailable" so the gate stops before anything is written.
    pub hard_error: Option<String>,
}

impl DeltaSyncResult {
    fn used(stats: RsyncStats) -> Self {
        Self {
            used_delta: true,
            stats: Some(stats),
            fallback_reason: None,
            hard_error: None,
            fallback_metadata: None,
            delta_refused: false,
            cancelled: false,
        }
    }

    /// The reason goes through [`sanitize_rsync_message`] here, once, so no
    /// fallback can reach a caller with what the peer printed unredacted.
    fn fallback(reason: impl AsRef<str>) -> Self {
        Self {
            used_delta: false,
            stats: None,
            fallback_reason: Some(sanitize_rsync_message(reason.as_ref())),
            hard_error: None,
            fallback_metadata: None,
            delta_refused: false,
            cancelled: false,
        }
    }

    /// Redacted as a fallback is ([`Self::fallback`]).
    fn hard_error(reason: impl AsRef<str>) -> Self {
        Self {
            used_delta: false,
            stats: None,
            fallback_reason: None,
            hard_error: Some(sanitize_rsync_message(reason.as_ref())),
            fallback_metadata: None,
            delta_refused: false,
            cancelled: false,
        }
    }

    /// The user stopped the transfer.
    fn stopped() -> Self {
        Self {
            cancelled: true,
            ..Self::hard_error(RsyncError::Cancelled.to_string())
        }
    }

    /// What a transfer that succeeded has to tell the user all the same.
    pub fn warnings(&self) -> Vec<String> {
        self.stats.as_ref().map(shown_warnings).unwrap_or_default()
    }

    /// The remote rsync did not end well ([`RsyncError::RemoteEnded`]). The one
    /// place that decides what comes next. An upload is an error once data was
    /// sent: nothing says what the server did with it, and it opens with the
    /// marker that keeps every caller from sending the file again on its own
    /// ([`crate::providers::was_applied`]). The rest may go the ordinary way. A
    /// link never comes here: its failure is a hard rejection already, because
    /// the ordinary upload would follow it.
    fn remote_ended(direction: SyncDirection, message: &str, sent: bool) -> Self {
        tracing::warn!("delta {direction:?}: {}", sanitize_rsync_message(message));
        if direction == SyncDirection::Download || !sent {
            return Self::fallback(message);
        }
        Self {
            delta_refused: true,
            ..Self::hard_error(format!(
                "{} the file on the server may be the old one or the new one: {message}",
                crate::providers::APPLIED_UNCONFIRMED
            ))
        }
    }
}

/// Hand a classic fallback the metadata the failed delta download owes the
/// file it writes ([`crate::delta_transport::ClassicFallbackMetadata`]).
///
/// Only a fallback carries it: a used delta landed the metadata itself, and a
/// hard error runs no classic download. When no native session can bind the
/// metadata to the classic file and the session must not lose it
/// (`fail_on_metadata_loss`), the classic download could only lose it, so
/// the fallback becomes a hard error before anything is written.
fn attach_owed_metadata(
    result: DeltaSyncResult,
    owed: Option<Arc<dyn crate::delta_transport::ClassicFallbackMetadata>>,
) -> DeltaSyncResult {
    let Some(owed) = owed else {
        return result;
    };
    let Some(reason) = result.fallback_reason.as_deref() else {
        return result;
    };
    if !owed.can_bind() && owed.fail_on_metadata_loss() {
        // The refusal goes first and the reason after it: the length cap of
        // `hard_error` keeps the head, and a long reason (a probe's banner)
        // must not push out what the error is.
        return DeltaSyncResult::hard_error(format!(
            "no native session can bind the remote {} to a classic download, and the loss is refused: {reason}",
            owed.kept()
        ));
    }
    DeltaSyncResult {
        fallback_metadata: Some(owed),
        ..result
    }
}

/// A batch download result with the transport's metadata `policy` attached
/// when the fallback recorded none: a [`crate::delta_transport::NoopBatch`]
/// (a batch whose handshake failed) falls back without a record, yet the
/// classic download that takes over owes the file what the transport keeps.
/// The same decision as every other fallback applies: under
/// `fail_on_metadata_loss` a record that cannot bind turns the fallback into
/// a hard error before anything is written.
pub fn with_download_policy(
    result: DeltaSyncResult,
    policy: Option<&Arc<dyn crate::delta_transport::ClassicFallbackMetadata>>,
) -> DeltaSyncResult {
    if result.fallback_metadata.is_some() {
        return result;
    }
    attach_owed_metadata(result, policy.cloned())
}

/// What a classic download owes a file the delta path did not run for at
/// all (no batch could open): `policy` itself, which no session can bind.
/// `Err` when that loss is refused under `fail_on_metadata_loss`, in which
/// case the file must not be downloaded classically.
pub fn owed_without_delta(
    reason: &str,
    policy: Option<&Arc<dyn crate::delta_transport::ClassicFallbackMetadata>>,
) -> Result<Option<Arc<dyn crate::delta_transport::ClassicFallbackMetadata>>, String> {
    let result = attach_owed_metadata(DeltaSyncResult::fallback(reason), policy.cloned());
    match result.hard_error {
        Some(refusal) => Err(refusal),
        None => Ok(result.fallback_metadata),
    }
}

/// The metadata policy a delta download on `provider` would keep, with no
/// session to bind it: what a classic download owes when the delta path
/// does not run for it at all (a batch that could not open, a file the
/// batch skipped).
/// `None` when the provider has no delta transport or the transport keeps no
/// metadata.
pub fn download_metadata_policy(
    provider: &mut dyn crate::providers::StorageProvider,
) -> Option<Arc<dyn crate::delta_transport::ClassicFallbackMetadata>> {
    #[cfg(test)]
    if let Some((transport, _)) = BATCH_LOGIN_FOR_TEST.with(|login| login.borrow().clone()) {
        return transport.download_metadata_policy();
    }
    provider
        .as_any_mut()
        .downcast_mut::<crate::providers::sftp::SftpProvider>()?
        .delta_transport()?
        .download_metadata_policy()
}

/// [`download_metadata_policy`] for downloads the caller keeps off the delta
/// path on purpose (error correction): the same policy, able to bind the
/// metadata in a fresh native session, so each download goes through a
/// [`ClassicFallbackStage`] instead of publishing without it.
pub fn download_binding_policy(
    provider: &mut dyn crate::providers::StorageProvider,
) -> Option<Arc<dyn crate::delta_transport::ClassicFallbackMetadata>> {
    #[cfg(test)]
    if let Some((transport, _)) = BATCH_LOGIN_FOR_TEST.with(|login| login.borrow().clone()) {
        return transport.download_binding_policy();
    }
    provider
        .as_any_mut()
        .downcast_mut::<crate::providers::sftp::SftpProvider>()?
        .delta_transport()?
        .download_binding_policy()
}

/// `remote_path` as a native session must be given it: the absolute path that
/// every SFTP request of `provider` uses for the same name. A native session
/// starts in the login folder, which need not be the folder of the SFTP
/// session, so a relative name could mean another file there.
pub fn delta_path(
    provider: &mut dyn crate::providers::StorageProvider,
    remote_path: &str,
) -> String {
    match provider.as_any_mut().downcast_mut::<SftpProvider>() {
        Some(sftp) => sftp.normalize_path(remote_path),
        None => remote_path.to_string(),
    }
}

/// Where a classic download that owes remote metadata writes its file, so
/// the metadata is set before anything is published.
///
/// The native commit sets the extended attributes and the access ACL on its
/// temporary file and only then renames it over the target (as
/// `rsync.c::finish_transfer` does). A classic download that takes over does
/// the same through this stage: it writes into a private folder (mode 0700)
/// created next to the target, [`Self::commit`] binds the metadata to that
/// file in a fresh native session and renames it over the target. When the
/// metadata is lost under `fail_on_metadata_loss`, nothing is published: the
/// stage is removed and the old target stays as it was. Two downloads of the
/// same target each have their own stage, so neither can touch the other's
/// file. The folder name starts with [`Self::DIR_PREFIX`], which
/// scans and watchers skip
/// ([`crate::providers::atomic_write::is_download_staging_dir_name`]).
pub struct ClassicFallbackStage {
    owed: Arc<dyn crate::delta_transport::ClassicFallbackMetadata>,
    staged: std::path::PathBuf,
    target: std::path::PathBuf,
    // Removes the folder, and with it a file never published, once the part
    // its download left has been handed back (`Drop`).
    dir: Option<tempfile::TempDir>,
}

impl ClassicFallbackStage {
    /// The name prefix of a stage folder.
    pub const DIR_PREFIX: &'static str = ".aeroftp-fallback-dl-";

    /// A stage for a classic download into `target` that owes `owed`.
    /// `Ok(None)` when nothing is owed: the classic download writes the
    /// target directly, as before.
    pub async fn open(
        owed: Option<&Arc<dyn crate::delta_transport::ClassicFallbackMetadata>>,
        target: &Path,
    ) -> Result<Option<Self>, String> {
        match owed {
            Some(owed) => Self::open_owed(owed, target).await.map(Some),
            None => Ok(None),
        }
    }

    /// [`Self::open`] for a download that owes `owed`.
    pub async fn open_owed(
        owed: &Arc<dyn crate::delta_transport::ClassicFallbackMetadata>,
        target: &Path,
    ) -> Result<Self, String> {
        let name = target
            .file_name()
            .ok_or_else(|| format!("stage the download of {}: no file name", target.display()))?;
        let parent = match target.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("stage the download of {}: {e}", target.display()))?;
        let mut builder = tempfile::Builder::new();
        builder.prefix(Self::DIR_PREFIX);
        // Private from its creation (0700), not narrowed afterwards: no
        // moment exists in which another user could place a file in it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let dir = builder
            .tempdir_in(parent)
            .map_err(|e| format!("stage the download of {}: {e}", target.display()))?;
        // On macOS the ACL entries a folder inherits are evaluated before its
        // mode, so 0700 alone leaves another account whatever the parent
        // grants for inheritance. They are removed, and read back, while the
        // stage is still empty, as a private copy folder does
        // (`macos_acl::PrivateFolder`); a stage that cannot be emptied of
        // them is refused before anything is written in it.
        #[cfg(target_os = "macos")]
        std::fs::File::open(dir.path())
            .and_then(|folder| crate::macos_acl::clear(&folder))
            .map_err(|e| {
                format!(
                    "stage the download of {}: the stage could not be kept private: {e}",
                    target.display()
                )
            })?;
        // On Windows a new folder takes the access its parent hands down, so
        // an account granted inheritable write next to the target could
        // write in the stage and replace the staged file between the bind
        // and the rename (CodeRabbit review 6434452413 on #1666). While the
        // stage is still empty, before the classic writer starts, it gets a
        // protected access list for this user, SYSTEM and Administrators
        // only, set and read back on its handle, which what is made in it
        // inherits; a stage that cannot be restricted is refused. The file
        // gets the access of its destination before the rename
        // ([`Self::commit_until`]).
        #[cfg(windows)]
        crate::windows_acl::restrict_new_folder_to_owner(dir.path()).map_err(|e| {
            format!(
                "stage the download of {}: the stage could not be kept private: {e}",
                target.display()
            )
        })?;
        let staged = dir.path().join(name);
        // A part an earlier attempt left for the target goes on in the stage:
        // the stage's name is new at every attempt, so it would never be
        // found there otherwise. It goes back when the stage closes
        // unpublished (`Drop`).
        // The stage is built first and goes with the handover, which gives
        // it back: a caller dropped meanwhile, before or after the handover
        // gave it to the channel, drops the stage where it is, and its
        // `Drop` gives the part back to the target before the folder goes.
        let stage = Self {
            owed: Arc::clone(owed),
            staged: staged.clone(),
            target: target.to_path_buf(),
            dir: Some(dir),
        };
        let (handed, stage) =
            crate::providers::atomic_write::hand_over_resumable_part_into(target, &staged, stage)
                .await
                .map_err(|e| format!("stage the download of {}: {e}", target.display()))?;
        if let Err(e) = handed {
            tracing::warn!(
                "the partial download of {} could not be resumed in its stage: {e}",
                target.display()
            );
        }
        Ok(stage)
    }

    /// The path the classic download writes.
    pub fn path(&self) -> &Path {
        &self.staged
    }

    /// Bind the owed metadata to the staged file, then rename it over the
    /// target. The bind ([`crate::delta_transport::ClassicFallbackMetadata::bind`])
    /// is a fresh native session that reads `remote_path` ([`delta_path`])
    /// again and replaces
    /// the staged file by the content, extended attributes and ACL of that
    /// one session, so no value an earlier session read is applied. When no
    /// session can bind them, or the bind fails recoverably, the metadata is lost: under
    /// `fail_on_metadata_loss` that is an `Err`, nothing was published and
    /// the stage is gone, so the old target is untouched; otherwise the
    /// classic file is published and the loss is a warning. `Ok` carries the
    /// warnings. A security refusal or cancellation always leaves the target untouched.
    pub async fn commit(self, remote_path: &str) -> Result<Vec<String>, String> {
        self.commit_until(remote_path, || false).await
    }

    /// [`Self::commit`] for a transfer the user can stop: `stopped` says
    /// whether Stop was pressed. It is polled while the bind runs, and a
    /// Stop abandons the bind (its session is dropped with the future) and
    /// the stage, so the old target stays. It is asked once more right
    /// before the rename, so a Stop that came while the bind finished does
    /// not publish either. Either way the result is the `Err` of
    /// [`RsyncError::Cancelled`].
    pub async fn commit_until(
        self,
        remote_path: &str,
        stopped: impl Fn() -> bool,
    ) -> Result<Vec<String>, String> {
        self.commit_counted_until(remote_path, stopped)
            .await
            .map(|(warnings, _)| warnings)
    }

    /// [`Self::commit_until`] that also gives the file bytes the bind
    /// carried ([`crate::delta_transport::BoundMetadata::carried`]), 0 when
    /// no bind ran or it failed: the transfer work of the bind's second
    /// read, for a caller that counts what it transferred (CodeRabbit
    /// review 6434452413 on #1666).
    pub async fn commit_counted_until(
        self,
        remote_path: &str,
        stopped: impl Fn() -> bool,
    ) -> Result<(Vec<String>, u64), String> {
        let cancelled = || Err(RsyncError::Cancelled.to_string());
        if stopped() {
            return cancelled();
        }
        let bind = async {
            if self.owed.can_bind() {
                self.owed.bind(remote_path, &self.staged).await
            } else {
                Err(RsyncError::ProbeFailed(
                    crate::delta_transport::NO_BINDING_SESSION.into(),
                ))
            }
        };
        let stop = async {
            while !stopped() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        let bound = tokio::select! {
            biased;
            () = stop => return cancelled(),
            bound = bind => bound,
        };
        let (warnings, carried) = match bound {
            // A soft loss's warnings can quote what the peer printed: the
            // same redaction as the refusals below.
            Ok(bound) => (
                bound
                    .warnings
                    .iter()
                    .map(|warning| sanitize_rsync_message(warning))
                    .collect(),
                bound.carried,
            ),
            Err(RsyncError::HardRejection(msg))
                if !crate::rsync_over_ssh::is_transient_native_envelope(&msg) =>
            {
                return Err(sanitize_rsync_message(&msg));
            }
            Err(RsyncError::Cancelled) => return cancelled(),
            Err(e) => {
                // The error can carry what the peer printed: the same
                // redaction as every other message this module surfaces.
                let loss = format!(
                    "could not keep the remote {} of {}: {}",
                    self.owed.kept(),
                    self.target.display(),
                    sanitize_rsync_message(&e.to_string())
                );
                if self.owed.fail_on_metadata_loss() {
                    return Err(format!("{loss}; the loss is refused"));
                }
                (vec![loss], 0)
            }
        };
        if stopped() {
            return cancelled();
        }
        #[cfg(target_os = "macos")]
        self.inherit_target_access()?;
        // The staged file inherited the stage's owner-only list: it gets the
        // one a new file next to the target has, with its inherited entries
        // still marked inherited, read back before the rename.
        #[cfg(windows)]
        crate::windows_dacl::take_from_probe(&self.staged, false, false, &self.target).map_err(
            |e| {
                format!(
                    "publish {}: the access a new file there gets could not be set: {e}",
                    self.target.display()
                )
            },
        )?;
        crate::providers::seen_local::publish(&self.staged, &self.target)
            .map_err(|e| format!("publish {}: {e}", self.target.display()))?;
        Ok((warnings, carried))
    }

    /// Give the staged file the ACL entries a new file next to the target
    /// inherits, as a download written there would have: the stage was
    /// emptied of its own ([`Self::open_owed`]), so nothing came from it.
    /// A file the access cannot be given to is not published.
    #[cfg(target_os = "macos")]
    fn inherit_target_access(&self) -> Result<(), String> {
        let failed = |e: std::io::Error| {
            format!(
                "publish {}: the access a new file there inherits could not be set: {e}",
                self.target.display()
            )
        };
        let inherited = crate::macos_acl::inherited_by_a_new_file(&self.target).map_err(failed)?;
        let staged = std::fs::File::open(&self.staged).map_err(failed)?;
        crate::macos_acl::restore(&staged, inherited).map_err(failed)
    }
}

/// A stage that closes unpublished hands the part its download left back to
/// the target, where the next attempt's stage takes it again
/// ([`ClassicFallbackStage::open_owed`]); the folder, with anything else in
/// it, is removed after that. The download that wrote the part may have just
/// been abandoned and still be settling, so the hand-back waits for it; the
/// next download of the target waits for the hand-back.
impl Drop for ClassicFallbackStage {
    fn drop(&mut self) {
        crate::providers::atomic_write::hand_over_resumable_part_on_close(
            self.staged.clone(),
            self.target.clone(),
            self.dir.take(),
        );
    }
}

/// Translate a native `HardRejection` envelope into the delta result.
///
/// A wire-level transport drop (the remote closing the exec channel mid
/// stream, a kex blip) is NOT a security refusal: the destination is never
/// torn (every write goes through a temp file plus atomic rename), so the
/// classic SFTP path may take over, exactly as the Z.1.2 batch boundary
/// already reconnects on the same envelopes. Security and protocol faults
/// (host-key mismatch, invalid frame, internal) stay hard: those must
/// surface, never silently retry. Single source of truth for the split is
/// `rsync_over_ssh::is_transient_native_envelope`.
fn hard_rejection_result(msg: &str) -> DeltaSyncResult {
    if crate::rsync_over_ssh::is_transient_native_envelope(msg) {
        tracing::warn!(
            "delta transport drop: {}: falling back to the classic path",
            sanitize_rsync_message(msg)
        );
        DeltaSyncResult::fallback(format!("delta transport drop: {msg}"))
    } else {
        tracing::error!(
            "delta hard rejection: {}: classic fallback suppressed",
            sanitize_rsync_message(msg)
        );
        DeltaSyncResult::hard_error(msg)
    }
}

/// Per-session capability cache.
///
/// `session_key` → (capability, cached_at). Entries expire after [`CACHE_TTL`];
/// this avoids a probe roundtrip on every file while still letting the user reconnect
/// to a different server with the same key (unlikely, but a safeguard).
struct CacheEntry {
    capability: Result<RsyncCapability, RsyncError>,
    cached_at: Instant,
}

/// TTL for a POSITIVE capability (rsync present): re-probe occasionally so a
/// server that gains/loses rsync is eventually re-evaluated.
const CACHE_TTL_OK: Duration = Duration::from_secs(300); // 5 min
/// TTL for a NEGATIVE result (rsync absent / probe failed or timed out). Kept far
/// longer than a single probe can cost so a remote without rsync is not re-probed
/// on every transfer. #398: an SFTP-only server accepts the exec channel but never
/// returns, so the probe used to hang ~10 min per transfer; a bounded, long-cached
/// negative verdict makes it a one-time few-second cost per session.
const CACHE_TTL_ERR: Duration = Duration::from_secs(1800); // 30 min
/// Hard bound on a single remote capability probe. Without it the russh exec probe
/// (whose inactivity timeout is defeated by the keepalive) blocks until the remote
/// tears the connection, minutes later. On elapse we cache a negative result so the
/// transfer falls back to plain SFTP immediately and stays fast (#398).
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);

static PROBE_CACHE: LazyLock<std::sync::Mutex<HashMap<String, CacheEntry>>> =
    LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// The probe cache, locked. Never held across an await, so a plain mutex
/// serves, and [`DeltaSessionKey`]'s `Drop` can take it. A poisoned lock
/// still holds a map of verdicts, which is used as it is.
fn probe_cache() -> std::sync::MutexGuard<'static, HashMap<String, CacheEntry>> {
    PROBE_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// One SSH session's key in the probe cache: a serial, so no later session
/// is ever given it (an SSH handle's address can be reused once the handle
/// is freed, a serial is not), and dropping it removes the session's
/// verdict. `SftpProvider` holds it next to its SSH handle: made with the
/// handle at connect, dropped with it at disconnect or with the provider. A
/// new session therefore always starts from no verdict.
#[derive(Debug)]
pub struct DeltaSessionKey(String);

impl DeltaSessionKey {
    pub fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self(format!(
            "sftp#{}",
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for DeltaSessionKey {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for DeltaSessionKey {
    fn drop(&mut self) {
        probe_cache().remove(&self.0);
    }
}

/// The refusal an error is: a hard rejection that is not a transport drop
/// (`rsync_over_ssh::is_transient_native_envelope`, the split
/// `hard_rejection_result` makes).
fn refusal_in(error: &RsyncError) -> Option<&str> {
    match error {
        RsyncError::HardRejection(msg)
            if !crate::rsync_over_ssh::is_transient_native_envelope(msg) =>
        {
            Some(msg)
        }
        _ => None,
    }
}

/// Why a cached probe gave no capability. A hard rejection (a host key
/// rejected, a pinned session key that is not the login key) keeps its type
/// through the cache, fresh or cached, so the transfer surfaces it instead of
/// falling back to classic SFTP like an ordinary "no rsync here".
#[derive(Debug, Clone, PartialEq, Eq)]
enum ProbeFailure {
    Hard(String),
    Unavailable(String),
}

impl std::fmt::Display for ProbeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Hard(reason) | Self::Unavailable(reason) => f.write_str(reason),
        }
    }
}

fn probe_failure(error: &RsyncError) -> ProbeFailure {
    match error {
        RsyncError::HardRejection(reason) => ProbeFailure::Hard(reason.clone()),
        other => ProbeFailure::Unavailable(other.to_string()),
    }
}

/// Probe remote capability via the transport, with 5-minute per-session cache.
///
/// Returns the cached result if present and fresh; otherwise runs a live probe
/// and stores the outcome. Cache stores failures too: if rsync isn't on the
/// remote, we don't want to re-probe every file.
async fn probe_capability_cached(
    transport: &dyn DeltaTransport,
    session_key: &str,
) -> Result<RsyncCapability, ProbeFailure> {
    let now = Instant::now();

    let refused = {
        let cache = probe_cache();
        let entry = cache.get(session_key);
        if let Some(entry) = entry {
            let ttl = if entry.capability.is_ok() {
                CACHE_TTL_OK
            } else {
                CACHE_TTL_ERR
            };
            if now.duration_since(entry.cached_at) < ttl {
                return match &entry.capability {
                    Ok(cap) => Ok(cap.clone()),
                    Err(e) => Err(probe_failure(e)),
                };
            }
        }
        entry
            .and_then(|entry| entry.capability.as_ref().err())
            .and_then(refusal_in)
            .map(str::to_owned)
    };

    // Bound the probe so a non-responding remote (SFTP-only, no rsync) cannot stall
    // the transfer; a timeout is cached as a negative result (below) exactly like a
    // real "rsync not available", so the fallback is immediate on every later file.
    let fresh = match timeout(PROBE_TIMEOUT, transport.probe_remote()).await {
        Ok(res) => res,
        Err(_) => Err(RsyncError::ProbeFailed(format!(
            "rsync capability probe timed out after {}s (remote likely has no rsync)",
            PROBE_TIMEOUT.as_secs()
        ))),
    };
    // For one session, a soft verdict never replaces a refusal, whoever
    // stored it (a probe, or the batch login): past its TTL the refusal is
    // replaced by an answer (the capability, or another refusal), and a probe
    // that times out or finds delta unavailable leaves it standing,
    // refreshed. Otherwise a refused login would turn, 30 minutes later and
    // on one slow probe, into leave to write over classic SFTP.
    let fresh = match (fresh, refused) {
        (Err(soft), Some(refusal)) if refusal_in(&soft).is_none() => {
            Err(RsyncError::HardRejection(refusal))
        }
        (fresh, _) => fresh,
    };
    let report = match &fresh {
        Ok(cap) => Ok(cap.clone()),
        Err(e) => Err(probe_failure(e)),
    };

    let mut cache = probe_cache();
    cache.insert(
        session_key.to_string(),
        CacheEntry {
            capability: fresh,
            cached_at: now,
        },
    );

    report
}

/// The part an earlier ordinary download of `local_path` left is of no use once
/// a delta download has brought the whole file. Until then it stays as it is: a
/// delta that fails or is stopped has not touched it.
fn drop_older_part(direction: SyncDirection, local_path: &Path) {
    if direction == SyncDirection::Download {
        let part = crate::providers::multi_thread::aerotmp_path_for(local_path);
        if let Err(e) = crate::providers::atomic_write::remove_temp_unless_live(&part) {
            tracing::debug!("{} is left where it is: {e}", part.display());
        }
    }
}

/// The name a delta download writes `local_path` under until it is whole.
fn delta_temp_path_for(local_path: &Path) -> std::path::PathBuf {
    #[cfg(feature = "aerorsync")]
    return crate::aerorsync::streaming_writer::temp_path_for_streaming(local_path);
    #[cfg(not(feature = "aerorsync"))]
    crate::providers::multi_thread::aerotmp_path_for(local_path)
}

/// Reserve the temporary of a delta download of `local_path` until it ends.
/// Its writer cannot use the app's reservations: where its file takes no lock,
/// another delta download of the file would take it for a leftover. `None` where
/// the name cannot be reserved (its folder is not there yet).
fn reserve_download_temp(
    local_path: &Path,
) -> Result<Option<crate::providers::temp_reservation::Reservation>, RsyncError> {
    let temp = delta_temp_path_for(local_path);
    match crate::providers::atomic_write::temp_claim::reserve(&temp) {
        Ok(reserved) => Ok(Some(reserved)),
        Err(e)
            if e.kind() == std::io::ErrorKind::AlreadyExists
                || crate::credential_store::out_of_files(&e) =>
        {
            Err(RsyncError::Io(e))
        }
        Err(e) => {
            tracing::debug!("{} is not reserved: {e}", temp.display());
            Ok(None)
        }
    }
}

/// Attempt a delta-sync transfer. Returns a result regardless of success:
/// if delta cannot be used (any reason: no capability, missing key, small file,
/// transfer error), `used_delta = false` and `fallback_reason` is populated so
/// the caller can transparently run the classic download/upload.
///
/// This function never throws for expected fallback paths; it only returns `Err`
/// on truly unexpected errors (e.g. malformed context). Missing-key, too-small,
/// remote-not-available, and transfer failure all map to `Ok(fallback)`.
///
/// The transport argument is a `&dyn` trait object so the same adapter works
/// with today's subprocess-based transport and with the future native-rsync
/// transport (strada C) without any structural change.
pub async fn transfer_with_delta(
    transport: &dyn DeltaTransport,
    direction: SyncDirection,
    local_path: &Path,
    remote_path: &str,
    session_key: &str,
    progress: Option<crate::delta_transport::DeltaProgressSink>,
) -> Result<DeltaSyncResult, String> {
    // What a classic download owes when the delta path never runs: the
    // transport's metadata policy with every value unknown. Every download
    // exit to the classic path carries it, so a probe that fails does not
    // drop the policy the transport was asked to keep (Codex L2 3532).
    let policy = match direction {
        SyncDirection::Download => transport.download_metadata_policy(),
        SyncDirection::Upload => None,
    };

    // Step 1: probe remote capability (cached per session, typed error path).
    let capability = match probe_capability_cached(transport, session_key).await {
        Ok(cap) => cap,
        // The same split as a transfer's own hard rejection below.
        Err(ProbeFailure::Hard(reason)) => {
            return Ok(attach_owed_metadata(hard_rejection_result(&reason), policy))
        }
        Err(reason) => {
            return Ok(attach_owed_metadata(
                DeltaSyncResult::fallback(format!("remote delta unavailable: {}", reason)),
                policy,
            ));
        }
    };

    // Step 2: probe local availability (no-op for native transport, binary check for subprocess).
    if let Err(e) = transport.probe_local().await {
        return Ok(attach_owed_metadata(
            DeltaSyncResult::fallback(format!("local delta unavailable: {}", e)),
            policy,
        ));
    }

    let mut owed_metadata = None;
    // Step 3: run the transfer through the trait. The optional progress sink
    // is moved into whichever direction runs (mutually exclusive); transports
    // that cannot report progress ignore it via the trait default.
    let outcome = match direction {
        SyncDirection::Upload => {
            transport
                .upload_with_progress(local_path, remote_path, progress)
                .await
        }
        SyncDirection::Download => {
            let (outcome, owed) = match reserve_download_temp(local_path) {
                Ok(_reserved) => {
                    transport
                        .download_observed(remote_path, local_path, progress)
                        .await
                }
                Err(e) => (Err(e), None),
            };
            owed_metadata = owed.or(policy);
            outcome
        }
    };

    let result = match outcome {
        Ok(stats) => {
            tracing::info!(
                "delta sync {:?} ok: transport={}, remote_version={}, proof={}, sent={}B, received={}B, speedup={:.2}x, duration={}ms",
                direction,
                transport.name(),
                capability.version,
                stats.upload_proof.unwrap_or("none"),
                stats.bytes_sent,
                stats.bytes_received,
                stats.speedup,
                stats.duration_ms,
            );
            drop_older_part(direction, local_path);
            Ok(DeltaSyncResult::used(stats))
        }
        Err(RsyncError::TooSmall { size, threshold }) => Ok(DeltaSyncResult::fallback(format!(
            "file size {} bytes is below delta threshold {} bytes",
            size, threshold
        ))),
        Err(RsyncError::PasswordAuthUnsupported) => Ok(DeltaSyncResult::fallback(
            "password SSH auth (configure an SSH key to enable delta sync)",
        )),
        Err(RsyncError::MissingKey(s)) => Ok(DeltaSyncResult::fallback(format!("ssh key: {}", s))),
        Err(RsyncError::RemoteNotAvailable) => Ok(DeltaSyncResult::fallback(
            "remote rsync disappeared between probe and transfer",
        )),
        Err(RsyncError::LocalNotAvailable) => Ok(DeltaSyncResult::fallback(
            "local rsync disappeared between probe and transfer",
        )),
        Err(RsyncError::HardRejection(msg)) => {
            // Security/protocol refusals MUST NOT trigger silent classic
            // fallback (e.g. SSH host-key pinning mismatch); a wire-level
            // transport drop demotes to the classic path instead of failing
            // the transfer outright. The split lives in
            // `hard_rejection_result`.
            Ok(hard_rejection_result(&msg))
        }
        Err(RsyncError::Cancelled) => Ok(DeltaSyncResult::stopped()),
        Err(RsyncError::RemoteEnded { message, sent }) => {
            Ok(DeltaSyncResult::remote_ended(direction, &message, sent))
        }
        Err(e) => {
            // TransferFailed, SpawnFailed, Io, VersionTooOld, ProbeFailed →
            // all map to fallback with the error message. Caller decides whether to
            // retry the classic transfer or surface the error.
            let e = e.to_string();
            tracing::warn!(
                "delta sync {:?} failed: {}",
                direction,
                sanitize_rsync_message(&e)
            );
            Ok(DeltaSyncResult::fallback(format!("rsync failed: {e}")))
        }
    };
    result.map(|result| attach_owed_metadata(result, owed_metadata))
}

/// Post-downcast delta lifecycle, decoupled from [`try_delta_transfer`] so
/// integration tests can drive it with a synthetic [`DeltaTransport`].
/// Product code must keep going through [`try_delta_transfer`] to preserve
/// the SFTP handle downcast and session-key derivation. Result shape is
/// documented on [`DeltaSyncResult`].
#[doc(hidden)]
pub async fn try_delta_transfer_with_transport(
    transport: &dyn DeltaTransport,
    direction: SyncDirection,
    local_path: &Path,
    remote_path: &str,
    session_key: &str,
    progress: Option<crate::delta_transport::DeltaProgressSink>,
) -> Option<DeltaSyncResult> {
    let result = transfer_with_delta(
        transport,
        direction,
        local_path,
        remote_path,
        session_key,
        progress,
    )
    .await;

    match result {
        Ok(r) => Some(r),
        Err(reason) => {
            tracing::warn!(
                "delta transfer adapter error: {}",
                sanitize_rsync_message(&reason)
            );
            Some(DeltaSyncResult::fallback(format!(
                "adapter error: {reason}"
            )))
        }
    }
}

/// Check delta eligibility without transferring any file.
///
/// The very probe the transfers of this session read, bounded by its own
/// [`PROBE_TIMEOUT`] and cached either way, with no shorter timeout of its
/// own (P3). An outer timeout used to cancel it at 5 s without caching
/// anything: a refusal that took longer was reported as an ordinary "delta
/// unavailable", the run went on, and the transfers probed again and stopped
/// half way, after the run had already deleted or created folders. Now the
/// gate and every transfer share one verdict: a refusal stops the run before
/// any write, and a probe that does not finish in time is cached as
/// unavailable for the session, so no delta login is made and nothing stops
/// the run half way.
#[doc(hidden)]
pub async fn check_delta_eligibility_with_transport(
    transport: &dyn DeltaTransport,
    session_key: &str,
) -> DeltaEligibilityStatus {
    let remote_capability = probe_capability_cached(transport, session_key).await;

    let capability = match remote_capability {
        Ok(capability) => capability,
        // The same split as a transfer's: a refusal that must not fall back
        // stays a hard error, fresh or cached, so the sync-start gate stops
        // the run instead of offering to continue without delta.
        Err(ProbeFailure::Hard(reason)) => {
            let verdict = hard_rejection_result(&reason);
            if let Some(hard) = verdict.hard_error {
                return DeltaEligibilityStatus {
                    eligible: false,
                    reason: Some(hard.clone()),
                    hard_error: Some(hard),
                };
            }
            return DeltaEligibilityStatus {
                eligible: false,
                reason: verdict.fallback_reason,
                hard_error: None,
            };
        }
        Err(reason) => {
            return DeltaEligibilityStatus {
                eligible: false,
                reason: Some(sanitize_rsync_message(&format!(
                    "remote delta unavailable: {}",
                    reason
                ))),
                hard_error: None,
            };
        }
    };

    if let Err(error) = transport.probe_local().await {
        return DeltaEligibilityStatus {
            eligible: false,
            reason: Some(sanitize_rsync_message(&format!(
                "local delta unavailable: {}",
                error
            ))),
            hard_error: None,
        };
    }

    tracing::debug!(
        "delta eligibility ok: transport={}, remote_version={}",
        transport.name(),
        capability.version
    );

    DeltaEligibilityStatus {
        eligible: true,
        reason: None,
        hard_error: None,
    }
}

/// One-stop entry point for the sync loop: given a connected
/// [`StorageProvider`](crate::providers::StorageProvider), attempt a delta
/// transfer if (and only if) the provider offers a `DeltaTransport`, otherwise
/// return `None` so the caller proceeds with the classic path unchanged.
///
/// Returns:
/// - `None` → provider is not delta-eligible (not SFTP, disconnected, unusable
///   authentication, etc.). Caller falls through to classic download/upload.
/// - `Some(result)` → delta path was attempted. `result.used_delta` says whether
///   it actually saved bytes; `result.fallback_reason` is populated when false.
///
/// This helper is the intended integration surface for
/// `provider_transfer_executor` and any future call site that wants delta sync
/// as an optimization layer. It never panics, never blocks on I/O outside of
/// the transfer itself, and downcasts using the existing `as_any_mut()` entry
/// point on `StorageProvider`: no new trait methods are introduced.
///
/// The post-downcast lifecycle (probe + transfer + typed-result translation)
/// lives in [`try_delta_transfer_with_transport`] so integration tests can
/// exercise it with a mock transport. Product code keeps a single public
/// surface via this wrapper.
pub async fn try_delta_transfer(
    provider: &mut dyn crate::providers::StorageProvider,
    direction: SyncDirection,
    local_path: &Path,
    remote_path: &str,
    stop: DeltaStop<'_>,
) -> Option<DeltaSyncResult> {
    try_delta_transfer_with_progress(provider, direction, local_path, remote_path, None, stop).await
}

/// Like [`try_delta_transfer`], but threads an optional GUI progress sink down
/// to the native driver so the interactive command path can render a live bar.
/// AeroSync, the CLI, and cross-profile keep calling [`try_delta_transfer`]
/// (which passes `None`), so their behavior is unchanged.
pub async fn try_delta_transfer_with_progress(
    provider: &mut dyn crate::providers::StorageProvider,
    direction: SyncDirection,
    local_path: &Path,
    remote_path: &str,
    progress: Option<crate::delta_transport::DeltaProgressSink>,
    stop: DeltaStop<'_>,
) -> Option<DeltaSyncResult> {
    let attempt = attempt_delta_transfer(provider, direction, local_path, remote_path, progress);
    until_stopped(stop, Box::pin(attempt))
        .await
        .unwrap_or_else(|| Some(DeltaSyncResult::stopped()))
}

async fn attempt_delta_transfer(
    provider: &mut dyn crate::providers::StorageProvider,
    direction: SyncDirection,
    local_path: &Path,
    remote_path: &str,
    progress: Option<crate::delta_transport::DeltaProgressSink>,
) -> Option<DeltaSyncResult> {
    // An encrypted overlay cannot compare plaintext grid digests to its
    // ciphertext object. Do not unwrap it to reach an inner S3 provider.
    if provider
        .as_any_mut()
        .is::<crate::crypt_overlay_provider::CryptOverlayProvider>()
    {
        return Some(DeltaSyncResult::fallback("encrypted_overlay"));
    }
    if let Some(s3) = provider
        .as_any_mut()
        .downcast_mut::<crate::providers::s3::S3Provider>()
    {
        if direction != SyncDirection::Upload {
            return None;
        }
        let on_progress = progress.map(|sink| {
            let sink = std::sync::Mutex::new(sink);
            Box::new(move |sent, total| {
                (sink.lock().unwrap_or_else(|e| e.into_inner()))(sent, total);
            }) as Box<dyn Fn(u64, u64) + Send>
        });
        let outcome = s3
            .try_delta_upload(local_path, remote_path, on_progress)
            .await;
        return Some(s3_delta_result(outcome));
    }
    // The SFTP transport/probe lifecycle remains independent of S3.
    let sftp = provider
        .as_any_mut()
        .downcast_mut::<crate::providers::sftp::SftpProvider>()?;
    let remote_path = &sftp.normalize_path(remote_path);

    let transport = sftp.delta_transport()?;

    // Session key: the SSH session's own (`DeltaSessionKey`), made at
    // connect and dropped with the session, its verdict with it. A
    // transport without one cannot run, but its download still owes the
    // classic path its metadata policy.
    let Some(session_key) = sftp_session_key(sftp) else {
        let policy = match direction {
            SyncDirection::Download => transport.download_metadata_policy(),
            SyncDirection::Upload => None,
        };
        return Some(attach_owed_metadata(
            DeltaSyncResult::fallback("delta session key unavailable"),
            policy,
        ));
    };

    if direction == SyncDirection::Upload {
        if let Some(instead) = kept_off_delta(sftp, local_path, remote_path).await {
            return Some(instead);
        }
    }

    try_delta_transfer_with_transport(
        transport.as_ref(),
        direction,
        local_path,
        remote_path,
        &session_key,
        progress,
    )
    .await
}

/// What happens instead of an upload by delta when its destination does not
/// allow one ([`SftpProvider::delta_upload_target`]), `None` when it does:
/// every SFTP upload by delta asks here first. A file below the delta threshold
/// is not asked about, delta refuses it by itself without a request.
async fn kept_off_delta(
    sftp: &mut SftpProvider,
    local_path: &Path,
    remote_path: &str,
) -> Option<DeltaSyncResult> {
    let small = |meta: std::fs::Metadata| meta.is_file() && meta.len() < DEFAULT_MIN_FILE_SIZE;
    if tokio::fs::symlink_metadata(local_path)
        .await
        .is_ok_and(small)
    {
        return None;
    }
    let (reason, instead) = match sftp.delta_upload_target(remote_path).await {
        DeltaUploadTarget::Delta => return None,
        DeltaUploadTarget::Ordinary(reason) => (reason, DeltaSyncResult::fallback(reason)),
        DeltaUploadTarget::Refused(reason) => (reason, DeltaSyncResult::hard_error(reason)),
    };
    tracing::info!("no delta upload of '{remote_path}': {reason}");
    Some(instead)
}

/// Preserve the existing result surface without reusing the native envelope
/// classifier. A failed delta can retry as a plain upload except for explicit
/// credential/permission refusals.
fn s3_delta_result(
    outcome: Result<
        crate::providers::s3_delta::S3DeltaOutcome,
        crate::providers::s3_delta::S3DeltaError,
    >,
) -> DeltaSyncResult {
    use crate::providers::s3_delta::{
        classify_delta_failure, DeltaFailureDecision, S3DeltaOutcome,
    };
    match outcome {
        Ok(S3DeltaOutcome::Refused(reason)) => DeltaSyncResult::fallback(reason),
        Ok(S3DeltaOutcome::Uploaded {
            wire_bytes,
            total_size,
            copy_parts,
            duration_ms,
        }) => DeltaSyncResult::used(RsyncStats {
            bytes_sent: wire_bytes,
            bytes_received: 0,
            total_size,
            // All-copy is a real delta with zero payload. Saturate the ratio
            // at a one-byte denominator so JSON/UI never receive infinity.
            speedup: total_size as f64 / wire_bytes.max(1) as f64,
            // Executor plan + wire time; excludes HEAD and matcher read.
            duration_ms,
            copy_blocks: copy_parts,
            upload_proof: None,
            warnings: vec![],
        }),
        Err(error) => match classify_delta_failure(&error) {
            DeltaFailureDecision::Hard => {
                DeltaSyncResult::hard_error(error.into_provider_error().to_string())
            }
            DeltaFailureDecision::Fallback(reason) => DeltaSyncResult::fallback(reason),
        },
    }
}

/// Probe the current provider session and report whether delta sync is
/// currently available, without transferring any data.
///
/// Returns `None` when the connected provider is not an eligible SFTP session
/// (wrong provider type, no SSH handle, or no usable transport).
pub async fn check_delta_eligibility(
    provider: &mut dyn crate::providers::StorageProvider,
) -> Option<DeltaEligibilityStatus> {
    let sftp = provider
        .as_any_mut()
        .downcast_mut::<crate::providers::sftp::SftpProvider>()?;

    if sftp.handle_shared().is_none() {
        return Some(DeltaEligibilityStatus {
            eligible: false,
            reason: Some("Reconnect the SFTP session to evaluate delta sync.".to_string()),
            hard_error: None,
        });
    }

    if sftp.in_scp_mode() {
        return Some(DeltaEligibilityStatus {
            eligible: false,
            reason: Some(
                "This server has no SFTP, and the session runs in SCP mode, which has no delta sync."
                    .to_string(),
            ),
            hard_error: None,
        });
    }

    let transport = match sftp.delta_transport() {
        Some(transport) => transport,
        None => {
            return Some(DeltaEligibilityStatus {
                eligible: false,
                reason: Some(
                    "Delta sync is unavailable for this SFTP session; reconnect or verify its SSH authentication and host-key state."
                        .to_string(),
                ),
                hard_error: None,
            });
        }
    };

    let Some(session_key) = sftp_session_key(sftp) else {
        return Some(DeltaEligibilityStatus {
            eligible: false,
            reason: Some("Reconnect the SFTP session to evaluate delta sync.".to_string()),
            hard_error: None,
        });
    };

    Some(check_delta_eligibility_with_transport(transport.as_ref(), &session_key).await)
}

/// P3-T01 W4: open a delta-sync batch for the current provider session.
///
/// `Ok(None)` when:
/// - The provider is not delta-eligible (non-SFTP, disconnected, or its
///   authentication/host-key state cannot create a transport)
/// - The transport's `begin_batch()` returns a [`NoopBatch`] marker
///   (transport does not support session reuse: caller should fall
///   through to the per-file single-shot path).
/// - `begin_batch()` itself returns an error that is no refusal (logged at
///   warn).
///
/// `Err(reason)` when the batch login was refused (a host key, or the
/// credential the session is pinned to: CodeRabbit 4575991598). The run
/// must stop before it writes anything: every caller opens the batch
/// before its first write and returns on this. The refusal is also stored
/// as this session's probe verdict, over whatever the cache held, so a
/// per-file transfer of the same session surfaces it instead of taking an
/// earlier "unavailable" verdict as leave to write over classic SFTP.
///
/// The stored refusal expires like any failed probe ([`CACHE_TTL_ERR`],
/// 30 minutes). The first per-file transfer of the session after that
/// probes again: a probe that logs in is refused again and stores the
/// refusal anew, but a probe that times out stores "unavailable", and that
/// transfer and the later ones of the session then go over classic SFTP.
/// A probe's own hard verdict has always expired the same way. A sync run
/// is not exposed to it: each run opens its batch, so a refused login
/// stops it again.
///
/// The returned batch holds a single SSH handshake; the sync loop is
/// expected to call `batch.finalize()` at the end and surface
/// `BatchStats.session_count` + `bytes_on_wire` via [`SyncReport`].
///
/// [`NoopBatch`]: crate::delta_transport::NoopBatch
/// [`SyncReport`]: crate::sync::SyncReport
pub async fn open_delta_batch(
    provider: &mut dyn crate::providers::StorageProvider,
) -> Result<Option<Box<dyn crate::delta_transport::DeltaBatch>>, String> {
    #[cfg(test)]
    if let Some((transport, session_key)) =
        BATCH_LOGIN_FOR_TEST.with(|login| login.borrow().clone())
    {
        return open_delta_batch_with_transport(transport.as_ref(), &session_key).await;
    }
    let Some(sftp) = provider
        .as_any_mut()
        .downcast_mut::<crate::providers::sftp::SftpProvider>()
    else {
        return Ok(None);
    };
    // A session with no SSH handle has no transport either
    // (`SftpProvider::delta_transport`) and no probe cache key: nothing is
    // stored for it.
    let Some(session_key) = sftp_session_key(sftp) else {
        return Ok(None);
    };
    let Some(transport) = sftp.delta_transport() else {
        return Ok(None);
    };
    open_delta_batch_with_transport(transport.as_ref(), &session_key).await
}

// The probe cache is a process-global static; tests that clear it and assert
// on its contents must not interleave, or one test's `clear_probe_cache()`
// wipes another's mid-test entry. Every cache-touching test, in this module
// or another, acquires this guard first so they run serially with respect to
// the cache.
#[cfg(test)]
pub(crate) static PROBE_CACHE_TEST_GUARD: LazyLock<TokioMutex<()>> =
    LazyLock::new(|| TokioMutex::new(()));

/// Stores `refusal` as the verdict of the session `key`, for the tests of
/// another module.
#[cfg(test)]
pub(crate) fn store_refusal_for_test(key: &str, refusal: &str) {
    probe_cache().insert(
        key.to_string(),
        CacheEntry {
            capability: Err(RsyncError::HardRejection(refusal.to_string())),
            cached_at: Instant::now(),
        },
    );
}

/// Whether the session `key` has a verdict, for the tests of another module.
#[cfg(test)]
pub(crate) fn has_verdict_for_test(key: &str) -> bool {
    probe_cache().contains_key(key)
}

#[cfg(test)]
thread_local! {
    /// A sync core test's stand-in for an SFTP session (the cores take any
    /// provider, and only an SFTP one has a delta transport): while set,
    /// [`open_delta_batch`] logs in through this transport under this probe
    /// cache key, whatever the provider. Per thread, so a test sets it for
    /// its own runs only.
    static BATCH_LOGIN_FOR_TEST: std::cell::RefCell<
        Option<(std::sync::Arc<dyn DeltaTransport>, String)>,
    > = const { std::cell::RefCell::new(None) };
}

/// Sets (or, with `None`, clears) [`BATCH_LOGIN_FOR_TEST`].
#[cfg(test)]
pub(crate) fn log_batches_in_through_for_test(
    login: Option<(std::sync::Arc<dyn DeltaTransport>, String)>,
) {
    BATCH_LOGIN_FOR_TEST.with(|slot| *slot.borrow_mut() = login);
}

/// The probe cache's key for an SFTP session ([`DeltaSessionKey`]): `None`
/// without an SSH session.
fn sftp_session_key(sftp: &crate::providers::sftp::SftpProvider) -> Option<String> {
    sftp.delta_session_key().map(str::to_owned)
}

/// [`open_delta_batch`] after the downcast, for tests with a synthetic
/// transport.
#[doc(hidden)]
pub async fn open_delta_batch_with_transport(
    transport: &dyn DeltaTransport,
    session_key: &str,
) -> Result<Option<Box<dyn crate::delta_transport::DeltaBatch>>, String> {
    match transport.begin_batch().await {
        Ok(batch) if !batch.is_noop() => {
            tracing::info!(
                "delta batch opened: transport={}, session reuse active",
                transport.name()
            );
            Ok(Some(batch))
        }
        Ok(_) => {
            tracing::debug!(
                "delta batch open: transport={} returned NoopBatch: single-shot path",
                transport.name()
            );
            Ok(None)
        }
        Err(RsyncError::HardRejection(msg)) => {
            // The split every hard rejection goes through: a transport drop
            // stays an ordinary failure, a refusal stops the run.
            let Some(hard) = hard_rejection_result(&msg).hard_error else {
                return Ok(None);
            };
            probe_cache().insert(
                session_key.to_string(),
                CacheEntry {
                    capability: Err(RsyncError::HardRejection(msg)),
                    cached_at: Instant::now(),
                },
            );
            Err(hard)
        }
        Err(e) => {
            tracing::warn!(
                "delta batch open: begin_batch failed on transport={}: {}",
                transport.name(),
                sanitize_rsync_message(&e.to_string())
            );
            Ok(None)
        }
    }
}

/// P3-T01 W4.1: adapter that runs a single file transfer through an
/// already-open [`DeltaBatch`] handle. The batch keeps an SSH session
/// alive across N files, so the per-file cost drops from full handshake
/// to channel-exec open. Returns the same [`DeltaSyncResult`] shape as
/// [`transfer_with_delta`] so the call site can reuse the existing
/// fallback / hard-error / used-delta branches.
///
/// Pre-conditions:
/// - `batch` was returned by `transport.begin_batch()` and is_noop() is false.
/// - The caller decides per-file whether to route through this batch
///   path or the legacy [`try_delta_transfer`] single-shot path.
///
/// [`try_delta_download_with_batch`] and [`try_delta_upload_with_batch`] are
/// the ways in.
async fn transfer_with_batch(
    batch: &mut dyn crate::delta_transport::DeltaBatch,
    direction: SyncDirection,
    local_path: &Path,
    remote_path: &str,
) -> DeltaSyncResult {
    let (outcome, owed_metadata) = match direction {
        SyncDirection::Upload => (batch.upload(local_path, remote_path).await, None),
        SyncDirection::Download => match reserve_download_temp(local_path) {
            Ok(_reserved) => batch.download_observed(remote_path, local_path).await,
            Err(e) => (Err(e), None),
        },
    };

    let result = match outcome {
        Ok(stats) => {
            tracing::info!(
                "delta batch {:?} ok: proof={}, sent={}B, received={}B, speedup={:.2}x, duration={}ms",
                direction,
                stats.upload_proof.unwrap_or("none"),
                stats.bytes_sent,
                stats.bytes_received,
                stats.speedup,
                stats.duration_ms,
            );
            drop_older_part(direction, local_path);
            DeltaSyncResult::used(stats)
        }
        Err(RsyncError::TooSmall { size, threshold }) => DeltaSyncResult::fallback(format!(
            "file size {size} bytes is below delta threshold {threshold} bytes"
        )),
        Err(RsyncError::HardRejection(msg)) => hard_rejection_result(&msg),
        Err(RsyncError::Cancelled) => DeltaSyncResult::stopped(),
        Err(RsyncError::RemoteEnded { message, sent }) => {
            DeltaSyncResult::remote_ended(direction, &message, sent)
        }
        Err(e) => {
            let e = e.to_string();
            tracing::warn!(
                "delta batch {:?} failed: {}",
                direction,
                sanitize_rsync_message(&e)
            );
            DeltaSyncResult::fallback(format!("batch delta failed: {e}"))
        }
    };
    attach_owed_metadata(result, owed_metadata)
}

/// Download one file through a batch. A stopped transfer leaves the session in
/// the middle of a file, so it closes the batch for good.
pub async fn try_delta_download_with_batch(
    provider: &mut dyn crate::providers::StorageProvider,
    batch: &mut dyn crate::delta_transport::DeltaBatch,
    local_path: &Path,
    remote_path: &str,
    stop: DeltaStop<'_>,
) -> DeltaSyncResult {
    let direction = SyncDirection::Download;
    let remote_path = &delta_path(provider, remote_path);
    let transfer = transfer_with_batch(batch, direction, local_path, remote_path);
    match until_stopped(stop, Box::pin(transfer)).await {
        Some(ended) => ended,
        None => {
            batch.cancel();
            DeltaSyncResult::stopped()
        }
    }
}

/// Upload one file through a batch opened on `provider`, where the destination
/// allows it, as in [`try_delta_transfer`]. A stopped transfer closes the batch,
/// as in [`try_delta_download_with_batch`].
pub async fn try_delta_upload_with_batch(
    provider: &mut dyn crate::providers::StorageProvider,
    batch: &mut dyn crate::delta_transport::DeltaBatch,
    local_path: &Path,
    remote_path: &str,
    stop: DeltaStop<'_>,
) -> DeltaSyncResult {
    let direction = SyncDirection::Upload;
    let remote_path = &delta_path(provider, remote_path);
    let transfer = async {
        if let Some(sftp) = provider.as_any_mut().downcast_mut::<SftpProvider>() {
            if let Some(instead) = kept_off_delta(sftp, local_path, remote_path).await {
                return instead;
            }
        }
        transfer_with_batch(&mut *batch, direction, local_path, remote_path).await
    };
    match until_stopped(stop, Box::pin(transfer)).await {
        Some(ended) => ended,
        None => {
            batch.cancel();
            DeltaSyncResult::stopped()
        }
    }
}

/// Clear the probe cache. Called on disconnect or explicit user action.
/// Not strictly required (entries expire after 5 min) but keeps memory clean.
pub async fn clear_probe_cache() {
    probe_cache().clear();
}

/// Clear a single session's cached capability (e.g. after reconnect with new creds).
pub async fn invalidate_session_cache(session_key: &str) {
    probe_cache().remove(session_key);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Owed {
        /// A native session ran, so the commit binds.
        bindable: bool,
        strict: bool,
        /// Fail the bind with this message.
        refuse: Option<fn() -> RsyncError>,
        /// What a bind writes over the staged file: the remote bytes as the
        /// fresh session reads them.
        writes: Option<&'static [u8]>,
        /// The file whose bytes the bind records, to show what was published
        /// at that moment.
        watch: Option<std::path::PathBuf>,
        /// The warning a bind that succeeds reports (`bound` when unset).
        warns: Option<&'static str>,
        seen: std::sync::Mutex<Vec<BindCall>>,
    }

    /// What one bind saw: the remote path, the staged bytes, and the
    /// watched file's bytes at that moment.
    #[derive(Debug, Clone, PartialEq)]
    struct BindCall {
        remote_path: String,
        staged: Vec<u8>,
        watched: Option<Vec<u8>>,
    }

    #[async_trait::async_trait]
    impl crate::delta_transport::ClassicFallbackMetadata for Owed {
        fn kept(&self) -> &'static str {
            "extended attributes"
        }
        fn can_bind(&self) -> bool {
            self.bindable
        }
        fn fail_on_metadata_loss(&self) -> bool {
            self.strict
        }
        async fn bind(
            &self,
            remote_path: &str,
            staged: &Path,
        ) -> Result<crate::delta_transport::BoundMetadata, RsyncError> {
            self.seen.lock().unwrap().push(BindCall {
                remote_path: remote_path.to_string(),
                staged: std::fs::read(staged).unwrap_or_default(),
                watched: self.watch.as_ref().and_then(|p| std::fs::read(p).ok()),
            });
            if let Some(error) = self.refuse {
                return Err(error());
            }
            if let Some(bytes) = self.writes {
                std::fs::write(staged, bytes).map_err(RsyncError::Io)?;
            }
            Ok(crate::delta_transport::BoundMetadata {
                warnings: vec![self.warns.unwrap_or("bound").to_string()],
                carried: self.writes.map_or(0, |bytes| bytes.len() as u64),
            })
        }
    }

    fn owed_record(bindable: bool, strict: bool) -> Owed {
        Owed {
            bindable,
            strict,
            refuse: None,
            writes: None,
            watch: None,
            warns: None,
            seen: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// CodeRabbit on #1666 (review 6431368305): a bind that succeeds can
    /// still warn, and a warning can quote what the peer printed. It is
    /// redacted as the refusals are before it reaches a log: a bearer token
    /// the peer echoes is not returned.
    #[tokio::test]
    async fn the_warnings_of_a_bind_that_succeeds_are_redacted() {
        let token = "abcdefghijklmnopqrstuvwxyz0123456789";
        let warning: &'static str =
            Box::leak(format!("peer said: Authorization: Bearer {token}").into_boxed_str());
        let owed: Arc<dyn crate::delta_transport::ClassicFallbackMetadata> = Arc::new(Owed {
            warns: Some(warning),
            ..owed_record(true, false)
        });
        let (_dir, target, stage) = staged_over_old(&owed, b"new").await;
        let warnings = stage
            .commit("/remote/file.bin")
            .await
            .expect("a bind that succeeds publishes");
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(!warnings[0].contains(token), "{warnings:?}");
        assert!(warnings[0].contains("[REDACTED]"), "{warnings:?}");
    }

    fn owed(
        bindable: bool,
        strict: bool,
    ) -> Arc<dyn crate::delta_transport::ClassicFallbackMetadata> {
        Arc::new(owed_record(bindable, strict))
    }

    /// An old target, and a stage for it that the classic download filled
    /// with `classic`.
    async fn staged_over_old(
        owed: &Arc<dyn crate::delta_transport::ClassicFallbackMetadata>,
        classic: &[u8],
    ) -> (tempfile::TempDir, std::path::PathBuf, ClassicFallbackStage) {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("file.bin");
        std::fs::write(&target, b"old").expect("old target");
        let stage = ClassicFallbackStage::open_owed(owed, &target)
            .await
            .expect("a stage");
        std::fs::write(stage.path(), classic).expect("classic writes the stage");
        (dir, target, stage)
    }

    /// CodeRabbit CLI on #1666: on macOS a stage made with mode 0700 still
    /// held the ACL entries its parent grants for inheritance, which are
    /// evaluated before the mode. The stage now has none, and the published
    /// file gets what a new file next to the target inherits.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_macos_stage_holds_no_inherited_access_and_the_file_gets_it_back() {
        let owed = owed(false, false);
        let dir = tempfile::tempdir().expect("tempdir");
        let granted = std::process::Command::new("/bin/chmod")
            .args([
                "+a",
                "user:nobody allow read,list,file_inherit,directory_inherit",
            ])
            .arg(dir.path())
            .output()
            .expect("chmod runs");
        assert!(
            granted.status.success(),
            "chmod +a refused: {}",
            String::from_utf8_lossy(&granted.stderr)
        );
        let target = dir.path().join("file.bin");
        let stage = ClassicFallbackStage::open_owed(&owed, &target)
            .await
            .expect("a stage");
        let folder = stage.path().parent().unwrap().to_path_buf();
        assert!(
            crate::macos_acl::read(&std::fs::File::open(&folder).unwrap())
                .unwrap()
                .is_none(),
            "the stage holds no ACL entry"
        );
        std::fs::write(stage.path(), b"new").expect("classic writes the stage");
        assert!(
            crate::macos_acl::read(&std::fs::File::open(stage.path()).unwrap())
                .unwrap()
                .is_none(),
            "nothing inherited inside the stage"
        );
        stage.commit("/remote/file.bin").await.expect("published");
        let published = crate::macos_acl::read(&std::fs::File::open(&target).unwrap())
            .unwrap()
            .expect("the published file inherits the folder's entry");
        assert!(
            crate::macos_acl::text(&published)
                .unwrap()
                .contains("nobody"),
            "the inherited entry names the account"
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert!(!folder.exists(), "the stage is gone");
    }

    /// CodeRabbit review 6434452413 on #1666: on Windows a stage took the
    /// access its parent hands down, so an account granted inheritable
    /// write next to the target could write in it. The stage and the file
    /// in it now hold an owner-only list (here: no entry for Guests, whom
    /// the folder grants modify for inheritance), and the published file
    /// reads as one made in the folder.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_windows_stage_holds_no_inherited_access_and_the_file_gets_it_back() {
        // S-1-5-32-546, BUILTIN\Guests, as a SID's bytes.
        const GUESTS: [u8; 16] = [1, 2, 0, 0, 0, 0, 0, 5, 0x20, 0, 0, 0, 0x22, 0x02, 0, 0];
        let names_guests = |access: &(Option<Vec<u8>>, bool, bool)| {
            access
                .0
                .as_deref()
                .is_some_and(|list| list.windows(GUESTS.len()).any(|w| w == GUESTS))
        };
        let dacl = |path: &Path| crate::windows_dacl::of(path, false).unwrap();
        let owed = owed(false, false);
        let dir = tempfile::tempdir().expect("tempdir");
        let granted = std::process::Command::new("icacls")
            .arg(dir.path())
            .args(["/grant", "*S-1-5-32-546:(OI)(CI)(M)"])
            .output()
            .expect("icacls runs");
        assert!(
            granted.status.success(),
            "icacls refused: {}",
            String::from_utf8_lossy(&granted.stderr)
        );
        let reference = dir.path().join("reference.bin");
        std::fs::write(&reference, b"made here").unwrap();
        assert!(
            names_guests(&dacl(&reference)),
            "a file made there grants Guests"
        );
        let target = dir.path().join("file.bin");
        let stage = ClassicFallbackStage::open_owed(&owed, &target)
            .await
            .expect("a stage");
        let folder = stage.path().parent().unwrap().to_path_buf();
        assert!(
            !names_guests(&dacl(&folder)),
            "the stage grants Guests nothing"
        );
        std::fs::write(stage.path(), b"new").expect("classic writes the stage");
        assert!(!names_guests(&dacl(stage.path())), "nor the file in it");
        stage.commit("/remote/file.bin").await.expect("published");
        assert_eq!(
            dacl(&target),
            dacl(&reference),
            "the access of a file made there"
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert!(!folder.exists(), "the stage is gone");
    }

    /// CodeRabbit CLI on #1666: a stage's name is new at every attempt, so
    /// the part an interrupted classic download left in it was never found
    /// again and a retry started from zero. The part now follows the stage:
    /// taken in when it opens, handed back when it closes unpublished.
    #[tokio::test]
    async fn a_partial_download_survives_an_unpublished_stage() {
        let owed = owed(true, false);
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("file.bin");
        let part = dir.path().join("file.bin.aerotmp");
        let record = dir.path().join("file.bin.aerosrctmp");
        std::fs::write(&part, b"first half").unwrap();
        std::fs::write(&record, b"record").unwrap();
        let stage = ClassicFallbackStage::open_owed(&owed, &target)
            .await
            .expect("a stage");
        let staged_part = crate::util::temp_name::sibling(stage.path(), ".aerotmp");
        // Where the claims take no lock, nothing reserves the part's name:
        // it is not handed in, stays at the target, and the stage starts
        // from zero.
        if !crate::providers::atomic_write::claims_lock_in(dir.path()) {
            assert!(!staged_part.exists(), "nothing handed in");
            drop(stage);
            assert_eq!(std::fs::read(&part).unwrap(), b"first half");
            assert_eq!(std::fs::read(&record).unwrap(), b"record");
            return;
        }
        assert_eq!(std::fs::read(&staged_part).unwrap(), b"first half");
        assert!(!part.exists() && !record.exists());
        std::fs::write(&staged_part, b"first half, more").unwrap();
        let folder = stage.path().parent().unwrap().to_path_buf();
        drop(stage);
        assert!(!folder.exists(), "the stage is gone");
        assert_eq!(std::fs::read(&part).unwrap(), b"first half, more");
        assert_eq!(std::fs::read(&record).unwrap(), b"record");
        assert!(!target.exists(), "nothing was published");
    }

    /// Codex L2 3528, 3536: only a fallback carries the metadata a classic
    /// download owes; a record that can bind rides along, one that cannot
    /// under `fail_on_metadata_loss` refuses the classic download before it
    /// writes.
    #[tokio::test]
    async fn owed_metadata_rides_only_on_a_fallback() {
        let carried =
            attach_owed_metadata(DeltaSyncResult::fallback("drop"), Some(owed(true, true)));
        assert!(carried.fallback_metadata.is_some());
        assert_eq!(carried.fallback_reason.as_deref(), Some("drop"));
        let lenient =
            attach_owed_metadata(DeltaSyncResult::fallback("drop"), Some(owed(false, false)));
        assert!(lenient.fallback_metadata.is_some() && lenient.hard_error.is_none());
        let refused =
            attach_owed_metadata(DeltaSyncResult::fallback("drop"), Some(owed(false, true)));
        assert!(refused.fallback_reason.is_none() && refused.fallback_metadata.is_none());
        assert!(refused
            .hard_error
            .as_deref()
            .is_some_and(|e| e.starts_with("no native session can bind")
                && e.contains("extended attributes")
                && e.ends_with("the loss is refused: drop")));
        // Moon L1 on #1666: a reason at the length cap (a probe's long
        // banner) still leaves the refusal whole, ahead of the cut.
        let long = "b".repeat(600);
        let capped =
            attach_owed_metadata(DeltaSyncResult::fallback(&long), Some(owed(false, true)));
        let capped = capped.hard_error.expect("a refused loss");
        assert!(
            capped.starts_with("no native session can bind the remote extended attributes")
                && capped.contains("the loss is refused: b")
                && capped.ends_with("…[truncated]"),
            "{capped}"
        );
        let hard =
            attach_owed_metadata(DeltaSyncResult::hard_error("pin"), Some(owed(true, false)));
        assert!(hard.fallback_metadata.is_none());
        assert_eq!(hard.hard_error.as_deref(), Some("pin"));
        let untouched = attach_owed_metadata(DeltaSyncResult::fallback("drop"), None);
        assert!(untouched.fallback_metadata.is_none());

        let target = Path::new("/nowhere/file.bin");
        assert!(ClassicFallbackStage::open(None, target)
            .await
            .expect("nothing owed opens nothing")
            .is_none());
    }

    /// Codex L2 3532, 3536, publish order: the classic download writes a
    /// private stage, a fresh session binds the metadata there (and with it
    /// the remote bytes it read) while the old target is still in place, and
    /// only then is the file renamed over the target. The stage folder is
    /// one scans and watchers skip, and it is gone after.
    #[tokio::test]
    async fn classic_fallback_stage_binds_before_it_publishes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("file.bin");
        std::fs::write(&target, b"old").expect("old target");
        let record = Arc::new(Owed {
            watch: Some(target.clone()),
            writes: Some(b"bound"),
            ..owed_record(true, true)
        });
        let owed: Arc<dyn crate::delta_transport::ClassicFallbackMetadata> = record.clone();
        let stage = ClassicFallbackStage::open(Some(&owed), &target)
            .await
            .expect("open")
            .expect("owed opens a stage");
        let folder = stage.path().parent().expect("stage folder").to_path_buf();
        assert_eq!(folder.parent(), Some(dir.path()));
        let folder_name = folder.file_name().unwrap().to_string_lossy().into_owned();
        assert!(folder_name.starts_with(ClassicFallbackStage::DIR_PREFIX));
        assert!(crate::providers::atomic_write::is_download_staging_dir_name(&folder_name));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&folder).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "the stage folder is private");
        }

        std::fs::write(stage.path(), b"new").expect("classic writes the stage");
        assert_eq!(
            stage.commit("/remote/file.bin").await,
            Ok(vec!["bound".to_string()])
        );
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"bound",
            "what the bind read is published"
        );
        assert_eq!(
            record.seen.lock().unwrap().as_slice(),
            &[BindCall {
                remote_path: "/remote/file.bin".to_string(),
                staged: b"new".to_vec(),
                watched: Some(b"old".to_vec()),
            }],
            "the bind ran on the staged file while the old target was still published"
        );
        assert!(!folder.exists(), "the stage folder is removed");
    }

    /// Codex L2 3532, 3536, refusal: a bind that fails under
    /// `fail_on_metadata_loss` publishes nothing. The old target keeps its
    /// bytes and the stage is removed.
    #[tokio::test]
    async fn classic_fallback_stage_refusal_keeps_the_old_target() {
        let owed: Arc<dyn crate::delta_transport::ClassicFallbackMetadata> = Arc::new(Owed {
            refuse: Some(|| RsyncError::ProbeFailed("session dropped".into())),
            ..owed_record(true, true)
        });
        let (dir, target, stage) = staged_over_old(&owed, b"new").await;
        let folder = stage.path().parent().unwrap().to_path_buf();
        let err = stage
            .commit("/remote/file.bin")
            .await
            .expect_err("a strict loss publishes nothing");
        assert!(
            err.contains("extended attributes")
                && err.contains("session dropped")
                && err.ends_with("the loss is refused"),
            "{err}"
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert!(!folder.exists());
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            1,
            "only the old target is left in the folder"
        );
    }

    /// Codex L2 3536: a bind that fails under a permissive policy publishes
    /// the classic file, whole, and names the loss in a warning.
    #[tokio::test]
    async fn a_failed_bind_under_a_permissive_policy_publishes_with_a_warning() {
        let owed: Arc<dyn crate::delta_transport::ClassicFallbackMetadata> = Arc::new(Owed {
            refuse: Some(|| RsyncError::ProbeFailed("session dropped".into())),
            ..owed_record(true, false)
        });
        let (dir, target, stage) = staged_over_old(&owed, b"new").await;
        let warnings = stage
            .commit("/remote/file.bin")
            .await
            .expect("a permissive loss publishes");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("session dropped")
                && warnings[0].starts_with("could not keep the remote extended attributes"),
            "{warnings:?}"
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn a_permissive_bind_keeps_the_target_on_pin_refusal() {
        let owed: Arc<dyn crate::delta_transport::ClassicFallbackMetadata> = Arc::new(Owed {
            refuse: Some(|| {
                RsyncError::HardRejection(
                    "native hard rejection (PinnedKeyMismatch): pin changed".into(),
                )
            }),
            ..owed_record(true, false)
        });
        let (dir, target, stage) = staged_over_old(&owed, b"new").await;
        assert!(stage
            .commit("/remote/file.bin")
            .await
            .unwrap_err()
            .contains("PinnedKeyMismatch"));
        assert_eq!(std::fs::read(target).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// Codex L2 3536: a record no native session ran for binds nothing. A
    /// permissive one publishes the classic file with a warning and never
    /// calls the bind; a strict one (which the fallback refuses before any
    /// download, `attach_owed_metadata`) keeps the old target here too.
    #[tokio::test]
    async fn a_record_without_a_session_never_binds() {
        for strict in [false, true] {
            let record = Arc::new(owed_record(false, strict));
            let owed: Arc<dyn crate::delta_transport::ClassicFallbackMetadata> = record.clone();
            let (_dir, target, stage) = staged_over_old(&owed, b"new").await;
            let committed = stage.commit("/remote/file.bin").await;
            assert!(record.seen.lock().unwrap().is_empty(), "no bind ran");
            if strict {
                let err = committed.expect_err("strict");
                assert!(
                    err.contains(crate::delta_transport::NO_BINDING_SESSION),
                    "{err}"
                );
                assert_eq!(std::fs::read(&target).unwrap(), b"old");
            } else {
                let warnings = committed.expect("permissive");
                assert!(
                    warnings.len() == 1
                        && warnings[0].contains(crate::delta_transport::NO_BINDING_SESSION),
                    "{warnings:?}"
                );
                assert_eq!(std::fs::read(&target).unwrap(), b"new");
            }
        }
    }

    /// Codex L2 3532, two downloads of one target: each has its own stage,
    /// each bind sees only its own file, and the last commit wins whole.
    #[tokio::test]
    async fn classic_fallback_stages_of_one_target_stay_apart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("file.bin");
        let first_record = Arc::new(owed_record(true, false));
        let second_record = Arc::new(owed_record(true, false));
        let first_owed: Arc<dyn crate::delta_transport::ClassicFallbackMetadata> =
            first_record.clone();
        let second_owed: Arc<dyn crate::delta_transport::ClassicFallbackMetadata> =
            second_record.clone();
        let first = ClassicFallbackStage::open(Some(&first_owed), &target)
            .await
            .unwrap()
            .unwrap();
        let second = ClassicFallbackStage::open(Some(&second_owed), &target)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(first.path(), second.path());
        std::fs::write(first.path(), b"first").unwrap();
        std::fs::write(second.path(), b"second").unwrap();
        second
            .commit("/remote/file.bin")
            .await
            .expect("second publishes");
        first
            .commit("/remote/file.bin")
            .await
            .expect("first publishes");
        assert_eq!(std::fs::read(&target).unwrap(), b"first");
        assert_eq!(first_record.seen.lock().unwrap()[0].staged, b"first");
        assert_eq!(second_record.seen.lock().unwrap()[0].staged, b"second");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// Codex L2 3532: a batch fallback that recorded nothing (a
    /// `NoopBatch`), or a file no batch could take, still owes the
    /// transport's policy. Strict without a session to bind refuses the
    /// classic download; permissive hands it the policy; a record the batch
    /// already made is kept.
    #[test]
    fn a_batch_fallback_without_a_record_takes_the_transport_policy() {
        let strict = owed(false, true);
        let refused = with_download_policy(DeltaSyncResult::fallback("noop"), Some(&strict));
        assert!(refused.fallback_reason.is_none() && refused.fallback_metadata.is_none());
        assert!(refused.hard_error.as_deref().is_some_and(|e| {
            e.starts_with("no native session can bind") && e.ends_with("the loss is refused: noop")
        }));

        let lenient = owed(false, false);
        let carried = with_download_policy(DeltaSyncResult::fallback("noop"), Some(&lenient));
        assert!(carried
            .fallback_metadata
            .as_ref()
            .is_some_and(|m| Arc::ptr_eq(m, &lenient)));

        let recorded = owed(true, true);
        let kept = with_download_policy(
            DeltaSyncResult {
                fallback_metadata: Some(recorded.clone()),
                ..DeltaSyncResult::fallback("drop")
            },
            Some(&strict),
        );
        assert!(kept.hard_error.is_none());
        assert!(kept
            .fallback_metadata
            .as_ref()
            .is_some_and(|m| Arc::ptr_eq(m, &recorded)));

        let err = owed_without_delta("no delta batch", Some(&strict)).expect_err("refused");
        assert!(
            err.starts_with("no native session can bind")
                && err.ends_with("the loss is refused: no delta batch"),
            "{err}"
        );
        assert!(owed_without_delta("no delta batch", Some(&lenient))
            .expect("permissive")
            .is_some_and(|m| Arc::ptr_eq(&m, &lenient)));
        assert!(owed_without_delta("no delta batch", None)
            .expect("nothing owed")
            .is_none());
    }

    /// Codex L2 3532: a download whose delta path stops before the native
    /// session (a remote probe that fails, a local probe that fails) or
    /// whose session records nothing still owes the transport's policy. A
    /// strict policy that cannot bind is a hard error with nothing written;
    /// a permissive one rides on the fallback.
    #[tokio::test]
    async fn every_recoverable_download_exit_keeps_the_transport_policy() {
        use crate::delta_transport::DeltaTransport;
        use async_trait::async_trait;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct PolicyTransport {
            remote_ok: bool,
            local_ok: bool,
            strict: bool,
            downloads: AtomicUsize,
        }

        #[async_trait]
        impl DeltaTransport for PolicyTransport {
            fn name(&self) -> &'static str {
                "policy-test-transport"
            }
            async fn probe_remote(&self) -> Result<RsyncCapability, RsyncError> {
                if self.remote_ok {
                    Ok(RsyncCapability {
                        version: "test".into(),
                        protocol: 31,
                    })
                } else {
                    Err(RsyncError::RemoteNotAvailable)
                }
            }
            async fn probe_local(&self) -> Result<(), RsyncError> {
                if self.local_ok {
                    Ok(())
                } else {
                    Err(RsyncError::LocalNotAvailable)
                }
            }
            async fn download(
                &self,
                _remote: &str,
                _local: &Path,
            ) -> Result<RsyncStats, RsyncError> {
                self.downloads.fetch_add(1, Ordering::SeqCst);
                Err(RsyncError::TransferFailed {
                    exit: 12,
                    stderr: "dropped (test)".into(),
                })
            }
            async fn upload(&self, _local: &Path, _remote: &str) -> Result<RsyncStats, RsyncError> {
                unreachable!("downloads only")
            }
            fn download_metadata_policy(
                &self,
            ) -> Option<Arc<dyn crate::delta_transport::ClassicFallbackMetadata>> {
                Some(owed(false, self.strict))
            }
        }

        let _cache_guard = PROBE_CACHE_TEST_GUARD.lock().await;
        clear_probe_cache().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("file.bin");
        // (remote probe ok, local probe ok, a download attempt expected)
        for (case, (remote_ok, local_ok, attempted)) in [
            (false, true, false),
            (true, false, false),
            (true, true, true),
        ]
        .into_iter()
        .enumerate()
        {
            for strict in [true, false] {
                let transport = PolicyTransport {
                    remote_ok,
                    local_ok,
                    strict,
                    downloads: AtomicUsize::new(0),
                };
                let key = format!("test-policy-exit-{case}-{strict}");
                let result = transfer_with_delta(
                    &transport,
                    SyncDirection::Download,
                    &local,
                    "/remote/file.bin",
                    &key,
                    None,
                )
                .await
                .expect("a typed result");
                assert!(!result.used_delta);
                assert_eq!(
                    transport.downloads.load(Ordering::SeqCst),
                    usize::from(attempted),
                    "case {case}"
                );
                if strict {
                    assert!(
                        result.fallback_reason.is_none() && result.fallback_metadata.is_none(),
                        "case {case}: no classic download under a strict policy: {result:?}"
                    );
                    assert!(
                        result
                            .hard_error
                            .as_deref()
                            .is_some_and(|e| e.contains("the loss is refused")),
                        "case {case}: {result:?}"
                    );
                } else {
                    assert!(result.hard_error.is_none(), "case {case}: {result:?}");
                    assert!(
                        result.fallback_reason.is_some()
                            && result
                                .fallback_metadata
                                .as_ref()
                                .is_some_and(|m| !m.can_bind()),
                        "case {case}: the policy rides on the fallback: {result:?}"
                    );
                }
                assert!(!local.exists(), "case {case}: nothing was written");
            }
        }
        clear_probe_cache().await;
    }

    /// CodeRabbit CLI on #1666: `sync --delta` with error correction keeps
    /// its downloads off the delta batch. What the CLI asks for those
    /// downloads must be able to bind the metadata the transport keeps, so
    /// each one goes through a stage instead of publishing without it; the
    /// record of a failed probe stays policy-only.
    #[cfg(feature = "aerorsync")]
    #[test]
    fn a_download_kept_off_the_delta_path_owes_a_bindable_record() {
        use crate::aerorsync::delta_transport_impl::AerorsyncDeltaTransport;

        let transport = AerorsyncDeltaTransport::new(
            crate::aerorsync::russh_session_transport::test_dummy_config(),
            0,
        )
        .with_acls(true)
        .with_fail_on_metadata_loss(true);
        let mut provider = crate::sync_core::scan::tests::WalkTreeProvider::new(
            std::collections::HashMap::new(),
            false,
        );
        log_batches_in_through_for_test(Some((
            Arc::new(transport),
            "test-binding-policy".to_string(),
        )));
        let policy_only = download_metadata_policy(&mut provider);
        let binding = download_binding_policy(&mut provider);
        log_batches_in_through_for_test(None);
        assert!(policy_only.is_some_and(|owed| !owed.can_bind()));
        assert!(binding.is_some_and(|owed| owed.can_bind() && owed.fail_on_metadata_loss()));
        assert!(download_binding_policy(&mut provider).is_none());
    }

    /// Codex L2 3536, with the real record: a record whose native session
    /// cannot bind (nothing listens on the endpoint) loses the metadata. The
    /// adapter maps the session's failure into the commit: strict keeps the
    /// old target and removes the stage, permissive publishes the classic
    /// file with the failure in its warning. The policy-only record of the
    /// same transport never tries a session.
    #[cfg(feature = "aerorsync")]
    #[tokio::test]
    async fn a_real_record_that_cannot_bind_loses_the_metadata_as_the_policy_says() {
        use crate::aerorsync::delta_transport_impl::{AerorsyncDeltaTransport, FallbackMetadata};

        let refused = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a free port");
        let port = refused.local_addr().expect("local addr").port();
        drop(refused);
        let mut config = crate::aerorsync::russh_session_transport::test_dummy_config();
        config.port = port;
        config.connect_timeout_ms = 2_000;
        for strict in [true, false] {
            let transport = AerorsyncDeltaTransport::new(config.clone(), 0)
                .with_xattrs(true)
                .with_fail_on_metadata_loss(strict);
            let owed: Arc<dyn crate::delta_transport::ClassicFallbackMetadata> = Arc::new(
                FallbackMetadata::for_policy(true, false, strict, Some(transport))
                    .expect("xattrs asked for"),
            );
            assert!(owed.can_bind());
            let (dir, target, stage) = staged_over_old(&owed, b"new").await;
            let folder = stage.path().parent().unwrap().to_path_buf();
            let committed = stage.commit("/remote/file.bin").await;
            if strict {
                let err = committed.expect_err("a strict loss publishes nothing");
                assert!(
                    err.contains("could not keep the remote extended attributes of")
                        && err.ends_with("the loss is refused"),
                    "{err}"
                );
                assert_eq!(std::fs::read(&target).unwrap(), b"old");
            } else {
                let warnings = committed.expect("a permissive loss publishes");
                assert!(
                    warnings.len() == 1 && warnings[0].starts_with("could not keep"),
                    "{warnings:?}"
                );
                assert_eq!(std::fs::read(&target).unwrap(), b"new");
            }
            assert!(!folder.exists());
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        }

        let policy_only: Arc<dyn crate::delta_transport::ClassicFallbackMetadata> = Arc::new(
            FallbackMetadata::for_policy(true, false, false, None).expect("xattrs asked for"),
        );
        assert!(!policy_only.can_bind());
        assert!(matches!(
            policy_only
                .bind("/remote/file.bin", Path::new("/nowhere"))
                .await,
            Err(RsyncError::ProbeFailed(message)) if message == crate::delta_transport::NO_BINDING_SESSION
        ));
    }

    /// A batch login's outcome, and a probe's answer, as the test transports
    /// give them.
    type Login = fn() -> RsyncError;
    type Answer = fn() -> Result<RsyncCapability, RsyncError>;
    // Only the unix tests build an `RsyncConfig` (Windows CI denies unused imports).
    #[cfg(unix)]
    use crate::rsync_over_ssh::RsyncConfig;
    #[cfg(unix)]
    use std::path::PathBuf;

    // A transient drop exists only with the native path built in: without
    // the `aerorsync` feature no envelope is transient.
    #[cfg(feature = "aerorsync")]
    #[test]
    fn hard_rejection_transport_drop_demotes_to_classic_fallback() {
        // The live WD MyCloud case: the remote closed the exec channel during
        // the file list. Not a security refusal, so the single-shot lane must
        // hand the transfer to the classic SFTP path instead of failing it.
        let r = hard_rejection_result(
            "native hard rejection (TransportFailure): next_data_frame: remote closed mid file list",
        );
        assert!(r.hard_error.is_none(), "transport drop must not be hard");
        assert!(!r.used_delta);
        let reason = r.fallback_reason.expect("fallback reason expected");
        assert!(reason.contains("delta transport drop"), "got: {reason}");
    }

    #[test]
    fn hard_rejection_host_key_stays_hard() {
        // Security refusals must never silently fall back: that is exactly
        // the condition host-key pinning exists for. The deny markers win
        // even when a transient kind is also present in the envelope.
        let r = hard_rejection_result(
            "native hard rejection (TransportFailure): host key verification failed",
        );
        assert!(r.fallback_reason.is_none(), "host-key must not fall back");
        assert!(r.hard_error.is_some());
    }

    #[test]
    fn hard_rejection_protocol_fault_stays_hard() {
        let r =
            hard_rejection_result("native hard rejection (InvalidFrame): unexpected opcode 0x42");
        assert!(r.fallback_reason.is_none());
        assert!(r.hard_error.is_some());
    }

    #[test]
    fn delta_sync_result_used_shape() {
        let stats = RsyncStats {
            bytes_sent: 100,
            bytes_received: 50,
            total_size: 10_000,
            speedup: 66.6,
            duration_ms: 123,
            copy_blocks: 0,
            upload_proof: None,
            warnings: vec![],
        };
        let r = DeltaSyncResult::used(stats.clone());
        assert!(r.used_delta);
        assert!(r.fallback_reason.is_none());
        assert_eq!(r.stats.unwrap().bytes_sent, 100);
    }

    #[test]
    fn delta_sync_result_fallback_shape() {
        let r = DeltaSyncResult::fallback("no rsync");
        assert!(!r.used_delta);
        assert!(r.stats.is_none());
        assert_eq!(r.fallback_reason.as_deref(), Some("no rsync"));
        assert!(
            r.hard_error.is_none(),
            "fallback and hard_error must be mutually exclusive"
        );
    }

    #[test]
    fn delta_sync_result_hard_error_shape() {
        let r = DeltaSyncResult::hard_error("host key mismatch");
        assert!(!r.used_delta);
        assert!(r.stats.is_none());
        assert!(
            r.fallback_reason.is_none(),
            "hard_error and fallback_reason must be mutually exclusive"
        );
        assert_eq!(r.hard_error.as_deref(), Some("host key mismatch"));
    }

    /// The binary transport handed a password pin (which `providers::sftp`
    /// never does: `classic_binary_allowed`) ends in a hard error: the
    /// classic transfer does not run behind a refused pin.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_password_pin_on_the_binary_transport_is_a_hard_error_not_a_fallback() {
        let _cache_guard = PROBE_CACHE_TEST_GUARD.lock().await;
        clear_probe_cache().await;
        let transport = crate::delta_transport::RsyncBinaryTransport::new(
            RsyncConfig {
                auth_method: crate::rsync_over_ssh::AuthMethod::Password,
                ssh_password: Some(secrecy::SecretString::from("pw".to_string())),
                pinned_password: true,
                ssh_host: "127.0.0.1".into(),
                ssh_user: "u".into(),
                ..Default::default()
            },
            None,
        );
        let result = transfer_with_delta(
            &transport,
            SyncDirection::Upload,
            Path::new("/tmp/nope"),
            "/remote/nope",
            "test-password-pin-binary",
            None,
        )
        .await
        .unwrap();
        assert!(!result.used_delta);
        assert!(result.fallback_reason.is_none(), "{result:?}");
        assert!(
            result
                .hard_error
                .as_deref()
                .is_some_and(|e| e.contains("PinnedPasswordMismatch")),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn transfer_with_delta_maps_hard_rejection_to_hard_error() {
        // Pin: RsyncError::HardRejection from a DeltaTransport MUST land in
        // DeltaSyncResult.hard_error, never in fallback_reason. This is the
        // invariant that prevents silent classic fallback after a native
        // path refusal (e.g. SSH host-key pinning mismatch).
        use crate::delta_transport::DeltaTransport;
        use async_trait::async_trait;

        struct HardRejectingTransport;

        #[async_trait]
        impl DeltaTransport for HardRejectingTransport {
            fn name(&self) -> &'static str {
                "hard-rejecting-test-transport"
            }
            async fn probe_remote(&self) -> Result<RsyncCapability, RsyncError> {
                Ok(RsyncCapability {
                    version: "test".into(),
                    protocol: 31,
                })
            }
            async fn probe_local(&self) -> Result<(), RsyncError> {
                Ok(())
            }
            async fn download(
                &self,
                _remote: &str,
                _local: &Path,
            ) -> Result<RsyncStats, RsyncError> {
                Err(RsyncError::HardRejection("host key mismatch (test)".into()))
            }
            async fn upload(&self, _local: &Path, _remote: &str) -> Result<RsyncStats, RsyncError> {
                Err(RsyncError::HardRejection("host key mismatch (test)".into()))
            }
        }

        let _cache_guard = PROBE_CACHE_TEST_GUARD.lock().await;
        clear_probe_cache().await;
        let transport = HardRejectingTransport;
        let r = transfer_with_delta(
            &transport,
            SyncDirection::Upload,
            Path::new("/tmp/nope"),
            "/remote/nope",
            "test-hard-rejection",
            None,
        )
        .await
        .expect("must succeed: hard rejection is a typed result, not an Err");
        assert!(!r.used_delta);
        assert!(
            r.fallback_reason.is_none(),
            "hard rejection must NOT produce a fallback_reason"
        );
        assert!(
            r.hard_error
                .as_deref()
                .unwrap()
                .contains("host key mismatch"),
            "hard rejection must surface in hard_error with the original message"
        );
    }

    /// The delta writer takes a lock on its temporary only where that works:
    /// elsewhere another delta download of the file took it for a leftover. The
    /// name is reserved while it runs, and free after.
    #[tokio::test]
    async fn a_delta_download_has_its_temporary_reserved_while_it_runs() {
        use crate::delta_transport::DeltaTransport;
        use crate::providers::atomic_write::temp_claim::reserve;
        use async_trait::async_trait;

        use super::delta_temp_path_for as temp_of;

        struct Looks;

        #[async_trait]
        impl DeltaTransport for Looks {
            fn name(&self) -> &'static str {
                "looks-at-the-reservation"
            }
            async fn probe_remote(&self) -> Result<RsyncCapability, RsyncError> {
                Ok(RsyncCapability {
                    version: "test".into(),
                    protocol: 31,
                })
            }
            async fn probe_local(&self) -> Result<(), RsyncError> {
                Ok(())
            }
            async fn download(
                &self,
                _remote: &str,
                local: &Path,
            ) -> Result<RsyncStats, RsyncError> {
                let free = reserve(&temp_of(local)).is_ok();
                Err(RsyncError::ProbeFailed(format!("the name is free: {free}")))
            }
            async fn upload(&self, _local: &Path, _remote: &str) -> Result<RsyncStats, RsyncError> {
                unreachable!("a download")
            }
        }

        let _cache_guard = PROBE_CACHE_TEST_GUARD.lock().await;
        clear_probe_cache().await;
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("f.bin");
        let download = || async {
            let down = SyncDirection::Download;
            transfer_with_delta(&Looks, down, &local, "/f.bin", "test-reserved", None)
                .await
                .unwrap()
                .fallback_reason
                .expect("setup: this transport always fails")
        };
        let reason = download().await;
        assert!(reason.contains("the name is free: false"), "{reason}");
        let other = reserve(&temp_of(&local)).expect("still reserved after the attempt");
        let reason = download().await;
        assert!(reason.contains("another download of this file"), "{reason}");
        drop(other);
    }

    #[tokio::test]
    async fn probe_cache_isolates_sessions() {
        let _cache_guard = PROBE_CACHE_TEST_GUARD.lock().await;
        clear_probe_cache().await;
        // We can't run a real probe without an SSH handle; this test just verifies
        // the cache map enforces per-key isolation (invalidate one, other keeps state).
        invalidate_session_cache("missing-key").await; // no-op, no crash
        clear_probe_cache().await; // idempotent
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn transfer_returns_fallback_when_transport_has_no_remote() {
        // A binary transport with no handle cannot probe the remote; verify
        // the adapter reports this as a typed fallback instead of an Err.
        use crate::delta_transport::RsyncBinaryTransport;
        let cfg = RsyncConfig {
            ssh_user: "u".into(),
            ssh_host: "h".into(),
            ssh_key_path: Some(PathBuf::from("/tmp/irrelevant")),
            ..Default::default()
        };
        let transport = RsyncBinaryTransport::new(cfg, None);
        // Fresh cache for isolation (other tests may have touched it).
        let _cache_guard = PROBE_CACHE_TEST_GUARD.lock().await;
        clear_probe_cache().await;

        let r = transfer_with_delta(
            &transport,
            SyncDirection::Upload,
            Path::new("/tmp/nope"),
            "/remote/nope",
            "test-no-handle",
            None,
        )
        .await
        .expect("must succeed with fallback");
        assert!(!r.used_delta);
        assert!(r
            .fallback_reason
            .as_deref()
            .unwrap()
            .contains("remote delta unavailable"));
    }

    #[tokio::test]
    async fn eligibility_probe_reports_success_for_ready_transport() {
        use crate::delta_transport::DeltaTransport;
        use async_trait::async_trait;

        struct ReadyTransport;

        #[async_trait]
        impl DeltaTransport for ReadyTransport {
            fn name(&self) -> &'static str {
                "ready-test-transport"
            }
            async fn probe_remote(&self) -> Result<RsyncCapability, RsyncError> {
                Ok(RsyncCapability {
                    version: "3.4.1".into(),
                    protocol: 31,
                })
            }
            async fn probe_local(&self) -> Result<(), RsyncError> {
                Ok(())
            }
            async fn download(
                &self,
                _remote: &str,
                _local: &Path,
            ) -> Result<RsyncStats, RsyncError> {
                unreachable!("eligibility probe must not transfer data")
            }
            async fn upload(&self, _local: &Path, _remote: &str) -> Result<RsyncStats, RsyncError> {
                unreachable!("eligibility probe must not transfer data")
            }
        }

        let _cache_guard = PROBE_CACHE_TEST_GUARD.lock().await;
        clear_probe_cache().await;
        let status =
            check_delta_eligibility_with_transport(&ReadyTransport, "test-eligibility-ready").await;
        assert!(status.eligible);
        assert!(status.reason.is_none());
    }

    #[tokio::test]
    async fn eligibility_probe_sanitizes_remote_failure_reason() {
        use crate::delta_transport::DeltaTransport;
        use async_trait::async_trait;

        struct MissingRemoteTransport;

        #[async_trait]
        impl DeltaTransport for MissingRemoteTransport {
            fn name(&self) -> &'static str {
                "missing-remote-test-transport"
            }
            async fn probe_remote(&self) -> Result<RsyncCapability, RsyncError> {
                Err(RsyncError::ProbeFailed(
                    "rsync not found under /home/alice/.ssh/custom".into(),
                ))
            }
            async fn probe_local(&self) -> Result<(), RsyncError> {
                Ok(())
            }
            async fn download(
                &self,
                _remote: &str,
                _local: &Path,
            ) -> Result<RsyncStats, RsyncError> {
                unreachable!("eligibility probe must not transfer data")
            }
            async fn upload(&self, _local: &Path, _remote: &str) -> Result<RsyncStats, RsyncError> {
                unreachable!("eligibility probe must not transfer data")
            }
        }

        let _cache_guard = PROBE_CACHE_TEST_GUARD.lock().await;
        clear_probe_cache().await;
        let status = check_delta_eligibility_with_transport(
            &MissingRemoteTransport,
            "test-eligibility-missing-remote",
        )
        .await;
        assert!(!status.eligible);
        let reason = status.reason.expect("reason expected");
        assert!(reason.contains("remote delta unavailable"));
        assert!(!reason.contains("/home/alice"));
        assert!(reason.contains("<redacted>"));
    }

    // #398: a rsync-less remote must be probed at most once per session, not on
    // every transfer. The failed probe is cached (negative TTL), so a second
    // transfer through the same session key falls back immediately without a
    // second probe (which, on the real russh path, was the ~10-minute hang).
    #[tokio::test]
    async fn probe_failure_is_cached_and_not_reprobed() {
        use crate::delta_transport::DeltaTransport;
        use async_trait::async_trait;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingFailTransport {
            probes: AtomicUsize,
        }

        #[async_trait]
        impl DeltaTransport for CountingFailTransport {
            fn name(&self) -> &'static str {
                "counting-fail-transport"
            }
            async fn probe_remote(&self) -> Result<RsyncCapability, RsyncError> {
                self.probes.fetch_add(1, Ordering::SeqCst);
                Err(RsyncError::RemoteNotAvailable)
            }
            async fn probe_local(&self) -> Result<(), RsyncError> {
                Ok(())
            }
            async fn download(
                &self,
                _remote: &str,
                _local: &Path,
            ) -> Result<RsyncStats, RsyncError> {
                unreachable!("no transfer on a failed probe")
            }
            async fn upload(&self, _local: &Path, _remote: &str) -> Result<RsyncStats, RsyncError> {
                unreachable!("no transfer on a failed probe")
            }
        }

        let _cache_guard = PROBE_CACHE_TEST_GUARD.lock().await;
        clear_probe_cache().await;
        let transport = CountingFailTransport {
            probes: AtomicUsize::new(0),
        };
        let key = "test-negative-cache-reuse";

        for _ in 0..2 {
            let r = transfer_with_delta(
                &transport,
                SyncDirection::Upload,
                Path::new("/tmp/nope"),
                "/remote/nope",
                key,
                None,
            )
            .await
            .expect("must succeed with fallback");
            assert!(!r.used_delta);
        }

        assert_eq!(
            transport.probes.load(Ordering::SeqCst),
            1,
            "a failed remote probe must be cached, not re-run on the next transfer"
        );
    }

    /// CodeRabbit review 5906630728 (outside diff): a refusal message is cut
    /// at 512 bytes, and it can hold any text (a refused login names the
    /// user). A multibyte character across the limit is cut before it, at
    /// every offset it can straddle the limit by: the gate answers its hard
    /// error, fresh and cached, and so does a transfer, instead of panicking
    /// inside `String::truncate`.
    #[tokio::test]
    async fn a_refusal_cut_inside_a_character_is_cut_before_it() {
        use crate::delta_transport::DeltaTransport;
        use async_trait::async_trait;

        struct Refusing(String);

        #[async_trait]
        impl DeltaTransport for Refusing {
            fn name(&self) -> &'static str {
                "multibyte-refusal"
            }
            async fn probe_remote(&self) -> Result<RsyncCapability, RsyncError> {
                Err(RsyncError::HardRejection(self.0.clone()))
            }
            async fn probe_local(&self) -> Result<(), RsyncError> {
                Ok(())
            }
            async fn download(
                &self,
                _remote: &str,
                _local: &Path,
            ) -> Result<RsyncStats, RsyncError> {
                unreachable!("a refused probe transfers nothing")
            }
            async fn upload(&self, _local: &Path, _remote: &str) -> Result<RsyncStats, RsyncError> {
                unreachable!("a refused probe transfers nothing")
            }
        }

        let _cache_guard = PROBE_CACHE_TEST_GUARD.lock().await;
        clear_probe_cache().await;
        // Two, three and four byte characters, each at every offset that puts
        // the limit inside it, and one that ends exactly on the limit.
        for ch in ['\u{e9}', '\u{20ac}', '\u{1f600}'] {
            for inside in 0..ch.len_utf8() {
                let lead =
                    "native hard rejection (PinnedLoginRefused): the server refused the key ";
                let pad = MAX_REASON_LEN - lead.len() - inside;
                let message = format!("{lead}{}{}", "u".repeat(pad), ch.to_string().repeat(40));
                assert!(message.len() > MAX_REASON_LEN);
                assert_eq!(
                    message.is_char_boundary(MAX_REASON_LEN),
                    inside == 0,
                    "{ch:?} {inside}"
                );
                let transport = Refusing(message);
                let key = format!("test-multibyte-{}-{inside}", ch.len_utf8());
                for attempt in ["fresh", "cached"] {
                    let gate = check_delta_eligibility_with_transport(&transport, &key).await;
                    let hard = gate
                        .hard_error
                        .unwrap_or_else(|| panic!("{ch:?} {inside} {attempt}: {:?}", gate.reason));
                    assert!(hard.contains("PinnedLoginRefused"), "{hard}");
                    assert!(hard.ends_with("…[truncated]"), "{hard}");
                    let kept = hard.trim_end_matches("…[truncated]");
                    assert!(
                        kept.len() <= MAX_REASON_LEN && kept.len() > MAX_REASON_LEN - 4,
                        "{ch:?} {inside}: kept {} bytes",
                        kept.len()
                    );
                    let r = transfer_with_delta(
                        &transport,
                        SyncDirection::Upload,
                        Path::new("/tmp/multibyte-nope"),
                        "/remote/multibyte-nope",
                        &key,
                        None,
                    )
                    .await
                    .expect("a refusal is a typed result");
                    assert!(
                        r.hard_error.is_some_and(|e| e.ends_with("…[truncated]")),
                        "{ch:?} {inside} {attempt}"
                    );
                }
            }
        }
        // The helper on its own, at the same offsets and with no room at all.
        for text in [
            "\u{e9}".repeat(600),
            "\u{20ac}".repeat(400),
            "\u{1f600}".repeat(300),
        ] {
            for skew in 0..4 {
                let cut = sanitize_rsync_message(&format!("{}{text}", "a".repeat(skew)));
                assert!(cut.ends_with("…[truncated]"));
                assert!(cut.len() <= MAX_REASON_LEN + "…[truncated]".len());
            }
        }
    }

    /// The sync-start gate reads the same cached probe: a pinned key that is
    /// not the login key is a hard error there too, on the fresh probe and on
    /// the cached one, never an ordinary "delta unavailable" to continue past.
    #[tokio::test]
    async fn the_sync_start_gate_keeps_a_pinned_key_mismatch_hard_fresh_and_cached() {
        use crate::delta_transport::DeltaTransport;
        use async_trait::async_trait;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Mismatch(AtomicUsize);

        #[async_trait]
        impl DeltaTransport for Mismatch {
            fn name(&self) -> &'static str {
                "pinned-key-mismatch-gate"
            }
            async fn probe_remote(&self) -> Result<RsyncCapability, RsyncError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Err(RsyncError::HardRejection(
                    "native hard rejection (PinnedKeyMismatch): the pinned key is not the login key"
                        .into(),
                ))
            }
            async fn probe_local(&self) -> Result<(), RsyncError> {
                Ok(())
            }
            async fn download(
                &self,
                _remote: &str,
                _local: &Path,
            ) -> Result<RsyncStats, RsyncError> {
                unreachable!("the gate transfers nothing")
            }
            async fn upload(&self, _local: &Path, _remote: &str) -> Result<RsyncStats, RsyncError> {
                unreachable!("the gate transfers nothing")
            }
        }

        let _cache_guard = PROBE_CACHE_TEST_GUARD.lock().await;
        clear_probe_cache().await;
        let transport = Mismatch(AtomicUsize::new(0));
        for attempt in ["fresh", "cached"] {
            let status =
                check_delta_eligibility_with_transport(&transport, "test-gate-pinned-key").await;
            assert!(!status.eligible, "{attempt}");
            assert!(
                status
                    .hard_error
                    .as_deref()
                    .is_some_and(|e| e.contains("PinnedKeyMismatch")),
                "{attempt}: {status:?}"
            );
        }
        assert_eq!(
            transport.0.load(Ordering::SeqCst),
            1,
            "the second read is the cache"
        );
    }

    /// P3: a refusal slower than the gate's old 5 s timeout still stops the
    /// run at the gate (a hard error, not "delta unavailable"); a probe that
    /// outlasts the probe bound is the session's verdict too, so the
    /// transfers after the gate make no delta login, see no refusal half way
    /// and send nothing through the transport.
    #[tokio::test(start_paused = true)]
    async fn a_slow_refusal_stops_at_the_gate_and_a_timed_out_probe_stays_the_sessions_verdict() {
        use crate::delta_transport::DeltaTransport;
        use async_trait::async_trait;
        use std::sync::atomic::{AtomicUsize, Ordering};

        /// Refuses after `delay`; counts probes and transfers.
        struct Delayed {
            delay: Duration,
            probes: AtomicUsize,
            transfers: AtomicUsize,
        }

        #[async_trait]
        impl DeltaTransport for Delayed {
            fn name(&self) -> &'static str {
                "delayed-refusal"
            }
            async fn probe_remote(&self) -> Result<RsyncCapability, RsyncError> {
                self.probes.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(self.delay).await;
                Err(RsyncError::HardRejection(
                    "native hard rejection (HostKeyRejected): fingerprint mismatch".into(),
                ))
            }
            async fn probe_local(&self) -> Result<(), RsyncError> {
                Ok(())
            }
            async fn download(
                &self,
                _remote: &str,
                _local: &Path,
            ) -> Result<RsyncStats, RsyncError> {
                self.transfers.fetch_add(1, Ordering::SeqCst);
                Err(RsyncError::RemoteNotAvailable)
            }
            async fn upload(&self, _local: &Path, _remote: &str) -> Result<RsyncStats, RsyncError> {
                self.transfers.fetch_add(1, Ordering::SeqCst);
                Err(RsyncError::RemoteNotAvailable)
            }
        }

        let _cache_guard = PROBE_CACHE_TEST_GUARD.lock().await;
        clear_probe_cache().await;
        // Six seconds: past the old outer 5 s, inside the probe bound.
        let slow = Delayed {
            delay: Duration::from_secs(6),
            probes: AtomicUsize::new(0),
            transfers: AtomicUsize::new(0),
        };
        let status = check_delta_eligibility_with_transport(&slow, "test-gate-slow-refusal").await;
        assert!(!status.eligible);
        assert!(status.hard_error.is_some(), "{status:?}");

        // Past the probe bound: unavailable at the gate, and the same for
        // every transfer of the session, which neither probes again nor
        // reaches the transport.
        let stuck = Delayed {
            delay: PROBE_TIMEOUT + Duration::from_secs(60),
            probes: AtomicUsize::new(0),
            transfers: AtomicUsize::new(0),
        };
        let key = "test-gate-timed-out";
        let status = check_delta_eligibility_with_transport(&stuck, key).await;
        assert!(!status.eligible);
        assert!(status.hard_error.is_none(), "{status:?}");
        for _ in 0..3 {
            let result = transfer_with_delta(
                &stuck,
                SyncDirection::Upload,
                Path::new("/tmp/nope"),
                "/remote/nope",
                key,
                None,
            )
            .await
            .expect("a fallback");
            assert!(!result.used_delta);
            assert!(result.hard_error.is_none(), "{result:?}");
        }
        assert_eq!(
            stuck.probes.load(Ordering::SeqCst),
            1,
            "one verdict per session"
        );
        assert_eq!(stuck.transfers.load(Ordering::SeqCst), 0);
    }

    /// CodeRabbit 4575991598: a gate probe that timed out left the session's
    /// verdict at "unavailable", and the batch login is then refused. The
    /// refusal leaves `open_delta_batch` as an error the cores stop on, and
    /// it becomes the session's verdict, so a later per-file transfer is the
    /// same hard error, naming the refusal, with no classic write (no
    /// fallback) and no transfer through the transport. The same whatever
    /// the cache held (that timed-out verdict, an available one, none) and
    /// for each of the four refusals; another session's verdict is left as
    /// it was. Controls: a batch login that fails for any other reason, or
    /// drops on the wire, opens no batch and leaves the verdict alone.
    #[tokio::test]
    async fn a_refused_batch_login_stops_the_run_and_is_the_sessions_verdict() {
        use crate::delta_transport::{DeltaBatch, DeltaTransport};
        use async_trait::async_trait;
        use std::sync::atomic::{AtomicUsize, Ordering};

        /// Probes after `delay` (unavailable past the bound, available
        /// otherwise); its batch login ends with `login`.
        struct BatchLogin {
            delay: Duration,
            login: fn() -> RsyncError,
            probes: AtomicUsize,
            transfers: AtomicUsize,
        }
        #[async_trait]
        impl DeltaTransport for BatchLogin {
            fn name(&self) -> &'static str {
                "batch-login"
            }
            async fn probe_remote(&self) -> Result<RsyncCapability, RsyncError> {
                self.probes.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(self.delay).await;
                Ok(RsyncCapability {
                    version: "3.4.1".into(),
                    protocol: 31,
                })
            }
            async fn probe_local(&self) -> Result<(), RsyncError> {
                Ok(())
            }
            async fn download(
                &self,
                _remote: &str,
                _local: &Path,
            ) -> Result<RsyncStats, RsyncError> {
                self.transfers.fetch_add(1, Ordering::SeqCst);
                Err(RsyncError::RemoteNotAvailable)
            }
            async fn upload(&self, _local: &Path, _remote: &str) -> Result<RsyncStats, RsyncError> {
                self.transfers.fetch_add(1, Ordering::SeqCst);
                Err(RsyncError::RemoteNotAvailable)
            }
            async fn begin_batch(&self) -> Result<Box<dyn DeltaBatch>, RsyncError> {
                Err((self.login)())
            }
        }
        fn transport(delay: Duration, login: fn() -> RsyncError) -> BatchLogin {
            BatchLogin {
                delay,
                login,
                probes: AtomicUsize::new(0),
                transfers: AtomicUsize::new(0),
            }
        }
        // What the adapter's `begin_batch` returns for each refusal
        // (`aerorsync_adapter::delta_transport::batch_login_failed`).
        let refusals: [(&str, Login); 4] = [
            ("HostKeyRejected", || {
                RsyncError::HardRejection(
                    "native hard rejection (HostKeyRejected): fingerprint mismatch".into(),
                )
            }),
            ("PinnedKeyMismatch", || {
                RsyncError::HardRejection(
                    "native hard rejection (PinnedKeyMismatch): not the login key".into(),
                )
            }),
            ("PinnedPasswordMismatch", || {
                RsyncError::HardRejection(
                    "native hard rejection (PinnedPasswordMismatch): no password".into(),
                )
            }),
            ("PinnedLoginRefused", || {
                RsyncError::HardRejection(
                    "native hard rejection (PinnedLoginRefused): the server refused the key".into(),
                )
            }),
        ];
        let stuck = PROBE_TIMEOUT + Duration::from_secs(60);
        async fn upload(transport: &BatchLogin, key: String) -> DeltaSyncResult {
            transfer_with_delta(
                transport,
                SyncDirection::Upload,
                Path::new("/tmp/ua-nope"),
                "/remote/ua-nope",
                &key,
                None,
            )
            .await
            .expect("a typed result")
        }

        let _cache_guard = PROBE_CACHE_TEST_GUARD.lock().await;
        clear_probe_cache().await;
        let other = "test-ua-other-session";
        let ready = transport(Duration::ZERO, || RsyncError::RemoteNotAvailable);
        assert!(
            check_delta_eligibility_with_transport(&ready, other)
                .await
                .eligible
        );
        for (cached, delay) in [
            ("timed-out gate", stuck),
            ("available", Duration::ZERO),
            ("none", Duration::ZERO),
        ] {
            for (kind, login) in refusals {
                let key = format!("test-ua-{cached}-{kind}");
                let batch = transport(delay, login);
                if cached != "none" {
                    let gate = check_delta_eligibility_with_transport(&batch, &key).await;
                    assert_eq!(gate.eligible, cached == "available", "{cached} {kind}");
                    assert!(gate.hard_error.is_none(), "{cached} {kind}: {gate:?}");
                }
                let probes = batch.probes.load(Ordering::SeqCst);
                let refusal = match open_delta_batch_with_transport(&batch, &key).await {
                    Err(refusal) => refusal,
                    Ok(opened) => panic!("{cached} {kind}: opened={}", opened.is_some()),
                };
                assert!(refusal.contains(kind), "{cached} {kind}: {refusal}");
                for _ in 0..2 {
                    let r = upload(&batch, key.clone()).await;
                    assert!(!r.used_delta, "{cached} {kind}");
                    assert!(
                        r.fallback_reason.is_none(),
                        "{cached} {kind}: classic write"
                    );
                    assert!(
                        r.hard_error.as_deref().is_some_and(|e| e.contains(kind)),
                        "{cached} {kind}: {r:?}"
                    );
                }
                assert_eq!(
                    batch.probes.load(Ordering::SeqCst),
                    probes,
                    "{cached} {kind}"
                );
                assert_eq!(batch.transfers.load(Ordering::SeqCst), 0, "{cached} {kind}");
            }
        }
        assert!(
            check_delta_eligibility_with_transport(&ready, other)
                .await
                .eligible,
            "another session's verdict is its own"
        );
        assert_eq!(ready.probes.load(Ordering::SeqCst), 1);

        // Controls: no batch, and the timed-out verdict stays the session's.
        let failed: (&str, Login) = ("failed", || RsyncError::TransferFailed {
            exit: -1,
            stderr: "connect failed".into(),
        });
        // A transient drop exists only with the native path built in: without
        // the `aerorsync` feature no envelope is transient.
        #[cfg(feature = "aerorsync")]
        let soft: Vec<(&str, Login)> = vec![
            failed,
            ("dropped", || {
                RsyncError::HardRejection(
                    "native hard rejection (TransportFailure): remote closed".into(),
                )
            }),
        ];
        #[cfg(not(feature = "aerorsync"))]
        let soft: Vec<(&str, Login)> = vec![failed];
        for (case, login) in soft {
            let key = format!("test-ua-control-{case}");
            let batch = transport(stuck, login);
            assert!(
                !check_delta_eligibility_with_transport(&batch, &key)
                    .await
                    .eligible
            );
            assert!(
                matches!(
                    open_delta_batch_with_transport(&batch, &key).await,
                    Ok(None)
                ),
                "{case}"
            );
            let r = upload(&batch, key.clone()).await;
            assert!(r.hard_error.is_none(), "{case}: {r:?}");
            assert!(
                r.fallback_reason
                    .as_deref()
                    .is_some_and(|f| f.contains("remote delta unavailable")),
                "{case}: {r:?}"
            );
        }

        // What the user reads is the sanitised message: it names the refusal
        // and carries no home or key path, whatever the detail held.
        let leaky = transport(Duration::ZERO, || {
            RsyncError::HardRejection(
                "native hard rejection (PinnedKeyMismatch): /home/alice/.ssh/id_ed25519 is not \
                 the login key"
                    .into(),
            )
        });
        let refusal = open_delta_batch_with_transport(&leaky, "test-ua-redacted")
            .await
            .err()
            .expect("a refusal");
        assert!(refusal.contains("PinnedKeyMismatch"), "{refusal}");
        assert!(refusal.contains("<redacted>"), "{refusal}");
        assert!(!refusal.contains("alice"), "{refusal}");
        assert!(!refusal.contains("id_ed25519"), "{refusal}");
    }

    /// CodeRabbit 4577134047: a login refusal whose detail holds a transient
    /// kind is a refusal on every path that reads it (the gate, the batch
    /// open, a cached transfer, the past-TTL rule), and a transport drop
    /// whose detail names a refusal kind is a drop on each of them.
    #[tokio::test]
    async fn a_refusal_is_read_by_its_kind_not_by_its_detail() {
        use crate::delta_transport::{DeltaBatch, DeltaTransport};
        use async_trait::async_trait;

        const HOSTILE_REFUSAL: &str = "native hard rejection (PinnedLoginRefused): the server refused the key alice(TransportFailure) logged in with";
        #[cfg(feature = "aerorsync")]
        const HOSTILE_DROP: &str =
            "native fallback (TransportFailure): the banner says (PinnedLoginRefused): go away";
        struct Says(&'static str);
        #[async_trait]
        impl DeltaTransport for Says {
            fn name(&self) -> &'static str {
                "says"
            }
            async fn probe_remote(&self) -> Result<RsyncCapability, RsyncError> {
                Err(RsyncError::HardRejection(self.0.into()))
            }
            async fn probe_local(&self) -> Result<(), RsyncError> {
                Ok(())
            }
            async fn download(&self, _r: &str, _l: &Path) -> Result<RsyncStats, RsyncError> {
                Err(RsyncError::RemoteNotAvailable)
            }
            async fn upload(&self, _l: &Path, _r: &str) -> Result<RsyncStats, RsyncError> {
                Err(RsyncError::RemoteNotAvailable)
            }
            async fn begin_batch(&self) -> Result<Box<dyn DeltaBatch>, RsyncError> {
                Err(RsyncError::HardRejection(self.0.into()))
            }
        }
        async fn upload(transport: &Says, key: &str) -> DeltaSyncResult {
            transfer_with_delta(
                transport,
                SyncDirection::Upload,
                Path::new("/tmp/ug"),
                "/r/ug",
                key,
                None,
            )
            .await
            .expect("a typed result")
        }

        let _cache_guard = PROBE_CACHE_TEST_GUARD.lock().await;
        // The drop half needs the native path built in: without the
        // `aerorsync` feature no envelope is transient, so only the refusal
        // half is checked there.
        #[cfg(feature = "aerorsync")]
        let cases = vec![
            ("refusal", HOSTILE_REFUSAL, true),
            ("drop", HOSTILE_DROP, false),
        ];
        #[cfg(not(feature = "aerorsync"))]
        let cases = vec![("refusal", HOSTILE_REFUSAL, true)];
        for (case, message, refusal) in cases {
            let transport = Says(message);
            // The gate.
            let gate =
                check_delta_eligibility_with_transport(&transport, &format!("test-ug-gate-{case}"))
                    .await;
            assert_eq!(gate.hard_error.is_some(), refusal, "{case}: {gate:?}");
            // The batch open, then a transfer reading what it stored.
            let key = format!("test-ug-batch-{case}");
            let opened = open_delta_batch_with_transport(&transport, &key).await;
            assert_eq!(opened.is_err(), refusal, "{case}");
            if refusal {
                let r = upload(&transport, &key).await;
                assert!(r.fallback_reason.is_none(), "{case}: no fallback");
                assert!(
                    r.hard_error
                        .as_deref()
                        .is_some_and(|e| e.contains("PinnedLoginRefused")),
                    "{case}: {r:?}"
                );
            } else {
                assert!(matches!(opened, Ok(None)), "{case}");
            }
            // A fresh transfer of its own.
            let r = upload(&transport, &format!("test-ug-transfer-{case}")).await;
            assert_eq!(r.hard_error.is_some(), refusal, "{case}: {r:?}");
            assert_eq!(r.fallback_reason.is_some(), !refusal, "{case}: {r:?}");
            // The past-TTL rule: the stored verdict, expired, against a probe
            // that finds delta unavailable.
            let key = format!("test-ug-ttl-{case}");
            probe_cache().insert(
                key.clone(),
                CacheEntry {
                    capability: Err(RsyncError::HardRejection(message.into())),
                    cached_at: Instant::now()
                        .checked_sub(CACHE_TTL_ERR + Duration::from_secs(1))
                        .expect("an instant 30 minutes back"),
                },
            );
            struct Unavailable;
            #[async_trait]
            impl DeltaTransport for Unavailable {
                fn name(&self) -> &'static str {
                    "unavailable"
                }
                async fn probe_remote(&self) -> Result<RsyncCapability, RsyncError> {
                    Err(RsyncError::RemoteNotAvailable)
                }
                async fn probe_local(&self) -> Result<(), RsyncError> {
                    Ok(())
                }
                async fn download(&self, _r: &str, _l: &Path) -> Result<RsyncStats, RsyncError> {
                    Err(RsyncError::RemoteNotAvailable)
                }
                async fn upload(&self, _l: &Path, _r: &str) -> Result<RsyncStats, RsyncError> {
                    Err(RsyncError::RemoteNotAvailable)
                }
            }
            let r = transfer_with_delta(
                &Unavailable,
                SyncDirection::Upload,
                Path::new("/tmp/ug"),
                "/r/ug",
                &key,
                None,
            )
            .await
            .expect("a typed result");
            assert_eq!(
                r.hard_error.is_some(),
                refusal,
                "{case} past its TTL: {r:?}"
            );
        }
    }

    /// CodeRabbit 4575991598, the cache's half: for one session a soft
    /// verdict never replaces a refusal. A refusal past its TTL (as if stored
    /// 30 minutes ago) is probed again: a probe that times out or finds
    /// delta unavailable leaves it standing, refreshed, so the transfer is
    /// the same hard error with no classic write and nothing sent through
    /// the transport, and the next transfer does not probe again; a probe
    /// that answers another refusal replaces it; one that answers the
    /// capability replaces it and delta goes ahead.
    #[tokio::test]
    async fn a_refusal_past_its_ttl_gives_way_only_to_an_answer() {
        use crate::delta_transport::DeltaTransport;
        use async_trait::async_trait;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Reprobe {
            delay: Duration,
            answer: fn() -> Result<RsyncCapability, RsyncError>,
            probes: AtomicUsize,
            transfers: AtomicUsize,
        }
        #[async_trait]
        impl DeltaTransport for Reprobe {
            fn name(&self) -> &'static str {
                "reprobe"
            }
            async fn probe_remote(&self) -> Result<RsyncCapability, RsyncError> {
                self.probes.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(self.delay).await;
                (self.answer)()
            }
            async fn probe_local(&self) -> Result<(), RsyncError> {
                Ok(())
            }
            async fn download(
                &self,
                _remote: &str,
                _local: &Path,
            ) -> Result<RsyncStats, RsyncError> {
                unreachable!("uploads only")
            }
            async fn upload(&self, _local: &Path, _remote: &str) -> Result<RsyncStats, RsyncError> {
                self.transfers.fetch_add(1, Ordering::SeqCst);
                Ok(RsyncStats {
                    bytes_sent: 1,
                    bytes_received: 1,
                    total_size: 10,
                    speedup: 10.0,
                    duration_ms: 1,
                    copy_blocks: 0,
                    upload_proof: None,
                    warnings: vec![],
                })
            }
        }
        const REFUSED: &str =
            "native hard rejection (PinnedLoginRefused): the server refused the key alice logged in with";
        let cases: [(&str, Duration, Answer); 4] = [
            ("timed out", PROBE_TIMEOUT + Duration::from_secs(60), || {
                Err(RsyncError::RemoteNotAvailable)
            }),
            ("unavailable", Duration::ZERO, || {
                Err(RsyncError::RemoteNotAvailable)
            }),
            ("refused again", Duration::ZERO, || {
                Err(RsyncError::HardRejection(
                    "native hard rejection (HostKeyRejected): the server's host key is not the pinned one"
                        .into(),
                ))
            }),
            ("available", Duration::ZERO, || {
                Ok(RsyncCapability {
                    version: "3.4.1".into(),
                    protocol: 31,
                })
            }),
        ];

        let _cache_guard = PROBE_CACHE_TEST_GUARD.lock().await;
        for (case, delay, answer) in cases {
            let key = format!("test-a2-{case}");
            probe_cache().insert(
                key.clone(),
                CacheEntry {
                    capability: Err(RsyncError::HardRejection(REFUSED.into())),
                    cached_at: Instant::now()
                        .checked_sub(CACHE_TTL_ERR + Duration::from_secs(1))
                        .expect("an instant 30 minutes back"),
                },
            );
            let transport = Reprobe {
                delay,
                answer,
                probes: AtomicUsize::new(0),
                transfers: AtomicUsize::new(0),
            };
            for attempt in 0..2 {
                let r = transfer_with_delta(
                    &transport,
                    SyncDirection::Upload,
                    Path::new("/tmp/a2-nope"),
                    "/remote/a2-nope",
                    &key,
                    None,
                )
                .await
                .expect("a typed result");
                match case {
                    "available" => assert!(r.used_delta, "{case} {attempt}: {r:?}"),
                    _ => {
                        let named = if case == "refused again" {
                            "HostKeyRejected"
                        } else {
                            "PinnedLoginRefused"
                        };
                        assert!(
                            r.fallback_reason.is_none(),
                            "{case} {attempt}: classic write"
                        );
                        assert!(
                            r.hard_error.as_deref().is_some_and(|e| e.contains(named)),
                            "{case} {attempt}: {r:?}"
                        );
                    }
                }
            }
            assert_eq!(
                transport.probes.load(Ordering::SeqCst),
                1,
                "{case}: refreshed"
            );
            let sent = if case == "available" { 2 } else { 0 };
            assert_eq!(transport.transfers.load(Ordering::SeqCst), sent, "{case}");
        }
    }

    /// A session's key is its own and goes with it: two sessions never share
    /// one, and dropping it (the provider's disconnect, or the provider
    /// itself) removes its verdict.
    #[tokio::test]
    async fn a_session_key_is_never_reused_and_takes_its_verdict_with_it() {
        let _cache_guard = PROBE_CACHE_TEST_GUARD.lock().await;
        let (first, second) = (DeltaSessionKey::new(), DeltaSessionKey::new());
        assert_ne!(first.as_str(), second.as_str());
        for key in [&first, &second] {
            probe_cache().insert(
                key.as_str().to_string(),
                CacheEntry {
                    capability: Err(RsyncError::HardRejection(
                        "native hard rejection (PinnedLoginRefused): refused".into(),
                    )),
                    cached_at: Instant::now(),
                },
            );
        }
        let gone = first.as_str().to_string();
        drop(first);
        assert!(!probe_cache().contains_key(&gone));
        assert!(probe_cache().contains_key(second.as_str()));
        let gone = second.as_str().to_string();
        drop(second);
        assert!(!probe_cache().contains_key(&gone));
    }

    /// CodeRabbit 4574777425 (X1), end to end: the session logged in with a
    /// key (or a password) and the server refuses that credential on the
    /// delta login, through the real native transport and a real SSH
    /// server. The sync-start gate reports a hard error, and the transfer
    /// answers one too, with no classic fallback (which would write over the
    /// first connection), fresh and cached; nothing is opened on the server
    /// after the refusal. Control: the same refusal of an unpinned login is
    /// only "delta unavailable".
    #[cfg(feature = "aerorsync")]
    #[tokio::test]
    async fn a_server_refusal_of_the_pinned_login_stops_the_sync_before_any_write() {
        use crate::aerorsync::delta_transport_impl::AerorsyncDeltaTransport;
        use crate::aerorsync::ssh_transport::{PinnedPrivateKey, SshTransportConfig};
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Arc;

        /// Refuses every key and every password; counts what it was asked.
        #[derive(Clone, Default)]
        struct Refusing {
            offers: Arc<AtomicU32>,
            sessions: Arc<AtomicU32>,
        }
        impl russh::server::Handler for Refusing {
            type Error = russh::Error;
            async fn auth_publickey_offered(
                &mut self,
                _user: &str,
                _offer: russh::server::PublicKeyOffer<'_>,
            ) -> Result<russh::server::Auth, Self::Error> {
                self.offers.fetch_add(1, Ordering::SeqCst);
                Ok(russh::server::Auth::reject())
            }
            async fn auth_password(
                &mut self,
                _user: &str,
                _password: &str,
            ) -> Result<russh::server::Auth, Self::Error> {
                self.offers.fetch_add(1, Ordering::SeqCst);
                Ok(russh::server::Auth::reject())
            }
            async fn channel_open_session(
                &mut self,
                _channel: russh::Channel<russh::server::Msg>,
                _reply: russh::server::ChannelOpenHandle,
                _session: &mut russh::server::Session,
            ) -> Result<(), Self::Error> {
                // Counted, and refused: the reply dropped unanswered.
                self.sessions.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }
        let server = Refusing::default();
        let host_key =
            russh::keys::PrivateKey::random(&mut rand_010::rng(), russh::keys::Algorithm::Ed25519)
                .unwrap();
        let config = Arc::new({
            let mut config = russh::server::Config::default();
            config.auth_rejection_time_initial = Some(std::time::Duration::ZERO);
            config.auth_rejection_time = std::time::Duration::ZERO;
            config.keys = vec![host_key];
            config
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handler = server.clone();
        let accept = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (cfg, handler) = (config.clone(), handler.clone());
                tokio::spawn(async move {
                    let _ = russh::server::run_stream(cfg, stream, handler).await;
                });
            }
        });

        let session_key =
            russh::keys::PrivateKey::random(&mut rand_010::rng(), russh::keys::Algorithm::Ed25519)
                .unwrap();
        let login = PinnedPrivateKey::fingerprint_of(&session_key);
        let base = SshTransportConfig {
            port,
            ..crate::aerorsync::russh_session_transport::test_dummy_config()
        };
        let pinned_key = SshTransportConfig {
            pinned_private_key: Some(PinnedPrivateKey::new(Arc::new(session_key), login)),
            ..base.clone()
        };
        let pinned_password = SshTransportConfig {
            auth_password: Some(secrecy::SecretString::from("old".to_string())),
            pinned_password: true,
            ..base.clone()
        };
        let unpinned_password = SshTransportConfig {
            auth_password: Some(secrecy::SecretString::from("old".to_string())),
            ..base.clone()
        };
        // Never pinned: refused by this server, or no agent reachable at all,
        // it is "unavailable" either way.
        let agent = SshTransportConfig {
            auth_agent: true,
            ..base.clone()
        };

        let _cache_guard = PROBE_CACHE_TEST_GUARD.lock().await;
        clear_probe_cache().await;
        for (case, ssh, hard) in [
            ("pinned key", pinned_key, true),
            ("pinned password", pinned_password, true),
            ("unpinned password", unpinned_password, false),
            ("ssh-agent", agent, false),
        ] {
            let transport = AerorsyncDeltaTransport::new(ssh, 0);
            let key = format!("test-x1-{case}");
            let gate = check_delta_eligibility_with_transport(&transport, &key).await;
            assert!(!gate.eligible, "{case}");
            assert_eq!(
                gate.hard_error
                    .as_deref()
                    .is_some_and(|e| e.contains("PinnedLoginRefused")),
                hard,
                "{case}: {gate:?}"
            );
            // CodeRabbit 4575991598, through the real batch login: the
            // session's verdict is the one a timed-out gate leaves, and the
            // batch login is refused all the same. The run stops on it, and
            // the transfers that follow are the refusal, not a fallback.
            let batch_key = format!("test-ua-{case}");
            probe_cache().insert(
                batch_key.clone(),
                CacheEntry {
                    capability: Err(RsyncError::ProbeFailed("timed out".into())),
                    cached_at: Instant::now(),
                },
            );
            let opened = open_delta_batch_with_transport(&transport, &batch_key).await;
            if hard {
                assert!(
                    opened
                        .as_ref()
                        .err()
                        .is_some_and(|e| e.contains("PinnedLoginRefused")),
                    "{case}: opened={:?}",
                    opened.as_ref().map(Option::is_some)
                );
            } else {
                assert!(matches!(opened, Ok(None)), "{case}");
            }
            let r = transfer_with_delta(
                &transport,
                SyncDirection::Upload,
                Path::new("/tmp/x1-nope"),
                "/remote/x1-nope",
                &batch_key,
                None,
            )
            .await
            .expect("a typed result");
            assert_eq!(r.fallback_reason.is_none(), hard, "{case}: {r:?}");
            assert_eq!(
                r.hard_error
                    .as_deref()
                    .is_some_and(|e| e.contains("PinnedLoginRefused")),
                hard,
                "{case}: {r:?}"
            );
            for attempt in ["fresh", "cached"] {
                if attempt == "fresh" {
                    invalidate_session_cache(&key).await;
                }
                let r = transfer_with_delta(
                    &transport,
                    SyncDirection::Upload,
                    Path::new("/tmp/x1-nope"),
                    "/remote/x1-nope",
                    &key,
                    None,
                )
                .await
                .expect("a refusal is a typed result");
                assert!(!r.used_delta, "{case} {attempt}");
                if hard {
                    assert!(
                        r.fallback_reason.is_none(),
                        "{case} {attempt}: no classic write"
                    );
                    assert!(
                        r.hard_error
                            .as_deref()
                            .is_some_and(|e| e.contains("PinnedLoginRefused")),
                        "{case} {attempt}: {r:?}"
                    );
                } else {
                    assert!(r.hard_error.is_none(), "{case} {attempt}: {r:?}");
                    assert!(r.fallback_reason.is_some(), "{case} {attempt}");
                }
            }
        }
        // Each pinned login offered its one credential and nothing more,
        // and no session channel was opened on the server: nothing ran.
        assert_eq!(server.sessions.load(Ordering::SeqCst), 0);
        accept.abort();
    }

    /// A probe that refuses a pinned key that is not the login key must stop
    /// the transfer, on the first file (fresh probe) and on every later file
    /// (cached probe): neither may fall back to classic SFTP.
    #[tokio::test]
    async fn a_pinned_key_mismatch_from_the_probe_is_a_hard_error_fresh_and_cached() {
        use crate::delta_transport::DeltaTransport;
        use async_trait::async_trait;
        use std::sync::atomic::{AtomicUsize, Ordering};

        /// What the native probe answers for the mismatch, through the
        /// adapter's own mapping when the native transport is built in.
        fn pinned_key_mismatch() -> RsyncError {
            #[cfg(feature = "aerorsync")]
            {
                crate::aerorsync_adapter::errors::probe_error_to_rsync(
                    crate::aerorsync::types::AerorsyncError::pinned_key_mismatch(
                        "the pinned key is not the login key",
                    ),
                )
            }
            #[cfg(not(feature = "aerorsync"))]
            {
                RsyncError::HardRejection(
                    "native hard rejection (PinnedKeyMismatch): the pinned key is not the login key"
                        .into(),
                )
            }
        }

        struct MismatchTransport {
            probes: AtomicUsize,
        }

        #[async_trait]
        impl DeltaTransport for MismatchTransport {
            fn name(&self) -> &'static str {
                "pinned-key-mismatch-transport"
            }
            async fn probe_remote(&self) -> Result<RsyncCapability, RsyncError> {
                self.probes.fetch_add(1, Ordering::SeqCst);
                Err(pinned_key_mismatch())
            }
            async fn probe_local(&self) -> Result<(), RsyncError> {
                Ok(())
            }
            async fn download(
                &self,
                _remote: &str,
                _local: &Path,
            ) -> Result<RsyncStats, RsyncError> {
                unreachable!("no transfer after a refused probe")
            }
            async fn upload(&self, _local: &Path, _remote: &str) -> Result<RsyncStats, RsyncError> {
                unreachable!("no transfer after a refused probe")
            }
        }

        assert!(matches!(
            pinned_key_mismatch(),
            RsyncError::HardRejection(_)
        ));
        let _cache_guard = PROBE_CACHE_TEST_GUARD.lock().await;
        clear_probe_cache().await;
        let transport = MismatchTransport {
            probes: AtomicUsize::new(0),
        };
        for attempt in ["fresh", "cached"] {
            let r = transfer_with_delta(
                &transport,
                SyncDirection::Upload,
                Path::new("/tmp/nope"),
                "/remote/nope",
                "test-pinned-key-mismatch",
                None,
            )
            .await
            .expect("a hard rejection is a typed result, not an Err");
            assert!(!r.used_delta, "{attempt}");
            assert!(
                r.fallback_reason.is_none(),
                "{attempt}: a pinned key mismatch must not fall back to classic SFTP"
            );
            assert!(
                r.hard_error
                    .as_deref()
                    .is_some_and(|e| e.contains("PinnedKeyMismatch")),
                "{attempt}: {r:?}"
            );
        }
        assert_eq!(
            transport.probes.load(Ordering::SeqCst),
            1,
            "the second file reads the cached refusal"
        );
    }

    /// A bind that waits until the test lets it go, and can raise Stop as it
    /// returns: the second native session the user can still stop.
    #[derive(Debug)]
    struct GatedBind {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        /// Raised by the bind right before it returns, as a Stop that lands
        /// while the bind finishes.
        stop_on_return: Option<Arc<std::sync::atomic::AtomicBool>>,
    }

    #[async_trait::async_trait]
    impl crate::delta_transport::ClassicFallbackMetadata for GatedBind {
        fn kept(&self) -> &'static str {
            "extended attributes"
        }
        fn can_bind(&self) -> bool {
            true
        }
        fn fail_on_metadata_loss(&self) -> bool {
            true
        }
        async fn bind(
            &self,
            _remote_path: &str,
            staged: &Path,
        ) -> Result<crate::delta_transport::BoundMetadata, RsyncError> {
            self.entered.notify_one();
            self.release.notified().await;
            std::fs::write(staged, b"bound").map_err(RsyncError::Io)?;
            if let Some(stop) = &self.stop_on_return {
                stop.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(crate::delta_transport::BoundMetadata::default())
        }
    }

    /// CodeRabbit CLI on #1666: Stop pressed while the fallback bind runs
    /// abandons it. The old target stays, the private stage is gone, and the
    /// result is the cancellation, not a publish.
    #[tokio::test]
    async fn stop_during_the_fallback_bind_keeps_the_old_target() {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let owed: Arc<dyn crate::delta_transport::ClassicFallbackMetadata> = Arc::new(GatedBind {
            entered: entered.clone(),
            release: release.clone(),
            stop_on_return: None,
        });
        let (dir, target, stage) = staged_over_old(&owed, b"classic").await;
        let folder = stage.path().parent().expect("stage folder").to_path_buf();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = stop.clone();
        let commit = tokio::spawn(async move {
            stage
                .commit_until("/remote/file.bin", || {
                    flag.load(std::sync::atomic::Ordering::SeqCst)
                })
                .await
        });
        entered.notified().await;
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let result = tokio::time::timeout(Duration::from_secs(5), commit)
            .await
            .expect("Stop ends the commit while the bind still waits")
            .expect("commit task");
        release.notify_one();
        assert_eq!(result, Err(RsyncError::Cancelled.to_string()));
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert!(!folder.exists(), "the stage is removed");
        drop(dir);
    }

    /// The same Stop landing while the bind returns: nothing is renamed over
    /// the target.
    #[tokio::test]
    async fn stop_as_the_fallback_bind_returns_does_not_publish() {
        let release = Arc::new(tokio::sync::Notify::new());
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let owed: Arc<dyn crate::delta_transport::ClassicFallbackMetadata> = Arc::new(GatedBind {
            entered: Arc::new(tokio::sync::Notify::new()),
            release: release.clone(),
            stop_on_return: Some(stop.clone()),
        });
        let (_dir, target, stage) = staged_over_old(&owed, b"classic").await;
        let folder = stage.path().parent().expect("stage folder").to_path_buf();
        release.notify_one();
        let flag = stop.clone();
        let result = stage
            .commit_until("/remote/file.bin", || {
                flag.load(std::sync::atomic::Ordering::SeqCst)
            })
            .await;
        assert_eq!(result, Err(RsyncError::Cancelled.to_string()));
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert!(!folder.exists(), "the stage is removed");
    }

    /// CodeRabbit CLI on #1666: a recoverable bind failure reaches the
    /// warning sink, so what the peer printed goes through the same
    /// redaction as every other message of this module, credentials
    /// included.
    #[tokio::test]
    async fn a_soft_bind_loss_is_redacted_before_it_is_logged() {
        fn leaky() -> RsyncError {
            RsyncError::ProbeFailed(
                "peer said Authorization: Bearer abcdefghijklmnopqrstuvwxyz0123456789 \
                 reading /home/alice/secret.bin"
                    .into(),
            )
        }
        let owed: Arc<dyn crate::delta_transport::ClassicFallbackMetadata> = Arc::new(Owed {
            refuse: Some(leaky),
            ..owed_record(true, false)
        });
        let (_dir, target, stage) = staged_over_old(&owed, b"classic").await;
        let warnings = stage
            .commit("/remote/file.bin")
            .await
            .expect("a soft loss publishes");
        assert_eq!(std::fs::read(&target).unwrap(), b"classic");
        assert_eq!(warnings.len(), 1);
        let warning = &warnings[0];
        assert!(warning.contains("could not keep the remote extended attributes"));
        assert!(
            !warning.contains("abcdefghijklmnopqrstuvwxyz0123456789"),
            "{warning}"
        );
        assert!(!warning.contains("alice"), "{warning}");
    }

    /// CodeRabbit CLI on #1666, second pass: a hard rejection of the bind
    /// returns the peer's text as the commit's error, and that error reaches
    /// the transfer error event, so it is scrubbed of credentials as well as
    /// user paths.
    #[tokio::test]
    async fn a_hard_bind_rejection_is_redacted_before_it_is_returned() {
        fn refused() -> RsyncError {
            RsyncError::HardRejection(
                "login refused: Authorization: Bearer abcdefghijklmnopqrstuvwxyz0123456789 \
                 for /home/alice/secret.bin"
                    .into(),
            )
        }
        let owed: Arc<dyn crate::delta_transport::ClassicFallbackMetadata> = Arc::new(Owed {
            refuse: Some(refused),
            ..owed_record(true, false)
        });
        let (_dir, target, stage) = staged_over_old(&owed, b"classic").await;
        let error = stage
            .commit("/remote/file.bin")
            .await
            .expect_err("a hard rejection publishes nothing");
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert!(error.contains("login refused"), "{error}");
        assert!(
            !error.contains("abcdefghijklmnopqrstuvwxyz0123456789"),
            "{error}"
        );
        assert!(!error.contains("alice"), "{error}");
    }

    /// The credential scrub runs before the length cap: a token that
    /// straddles the cap is redacted whole, not cut to a prefix the scrub no
    /// longer recognises.
    #[test]
    fn a_token_across_the_length_cap_is_redacted_whole() {
        let token = "abcdefghijklmnopqrstuvwxyz0123456789";
        let prefix = "x".repeat(MAX_REASON_LEN - "Bearer ".len() - 8);
        let cut = sanitize_rsync_message(&format!("{prefix}Bearer {token} trailing"));
        assert!(!cut.contains(&token[..8]), "{cut}");
        assert!(cut.contains("[REDACTED]"), "{cut}");
    }

    /// Moon L1 on #1666: a probe that fails with what the peer printed (a
    /// version banner, a local probe's error) became a fallback reason
    /// unredacted, and under a strict record that cannot bind that reason
    /// became the hard error. Both probes, remote and local, now reach the
    /// caller without the token or the user's name.
    #[tokio::test]
    async fn a_probe_failure_is_redacted_before_it_becomes_the_hard_error() {
        use crate::delta_transport::DeltaTransport;
        use async_trait::async_trait;

        const TOKEN: &str = "abcdefghijklmnopqrstuvwxyz0123456789";
        fn leak() -> String {
            format!("unexpected version output: \"Bearer {TOKEN} /home/alice/.cache\"")
        }

        struct LeakingProbe {
            remote_fails: bool,
        }

        #[async_trait]
        impl DeltaTransport for LeakingProbe {
            fn name(&self) -> &'static str {
                "leaking-probe-test-transport"
            }
            async fn probe_remote(&self) -> Result<RsyncCapability, RsyncError> {
                if self.remote_fails {
                    Err(RsyncError::ProbeFailed(leak()))
                } else {
                    Ok(RsyncCapability {
                        version: "test".into(),
                        protocol: 31,
                    })
                }
            }
            async fn probe_local(&self) -> Result<(), RsyncError> {
                Err(RsyncError::ProbeFailed(leak()))
            }
            async fn download(
                &self,
                _remote: &str,
                _local: &Path,
            ) -> Result<RsyncStats, RsyncError> {
                unreachable!("a failed probe runs no transfer")
            }
            async fn upload(&self, _local: &Path, _remote: &str) -> Result<RsyncStats, RsyncError> {
                unreachable!("downloads only")
            }
            fn download_metadata_policy(
                &self,
            ) -> Option<Arc<dyn crate::delta_transport::ClassicFallbackMetadata>> {
                Some(owed(false, true))
            }
        }

        let _cache_guard = PROBE_CACHE_TEST_GUARD.lock().await;
        clear_probe_cache().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("file.bin");
        for remote_fails in [true, false] {
            let result = transfer_with_delta(
                &LeakingProbe { remote_fails },
                SyncDirection::Download,
                &local,
                "/remote/file.bin",
                &format!("test-leaking-probe-{remote_fails}"),
                None,
            )
            .await
            .expect("a result");
            let hard = result
                .hard_error
                .expect("a strict record that cannot bind refuses the loss");
            assert!(!hard.contains(&TOKEN[..8]), "remote {remote_fails}: {hard}");
            assert!(!hard.contains("alice"), "remote {remote_fails}: {hard}");
            assert!(hard.contains("[REDACTED]"), "remote {remote_fails}: {hard}");
        }
        clear_probe_cache().await;
    }

    /// A batch that is in the middle of a file when the user presses Stop.
    #[cfg(feature = "aerorsync")]
    struct MidFile<'a> {
        press: &'a (dyn Fn() + Sync),
        /// The file ends in the same moment, instead of never.
        ends: bool,
        closed: std::sync::atomic::AtomicUsize,
    }

    #[cfg(feature = "aerorsync")]
    impl MidFile<'_> {
        async fn run(&self, download_to: Option<&Path>) -> Result<RsyncStats, RsyncError> {
            use crate::aerorsync::streaming_writer::StreamingAtomicWriter;
            use tokio::io::AsyncWriteExt;
            let mut writer = None;
            if let Some(local) = download_to {
                let mut opened = StreamingAtomicWriter::new(local).await.unwrap();
                opened.write_all(b"delta").await.unwrap();
                opened.flush().await.unwrap();
                assert!(opened.temp_path().exists());
                writer = Some(opened);
            }
            if !self.ends {
                (self.press)();
                std::future::pending::<()>().await;
            }
            if let Some(writer) = writer {
                let ended = writer.finalize(None, None, None, None, false).await;
                ended.map_err(|e| RsyncError::TransferFailed {
                    exit: 0,
                    stderr: format!("{e:?}"),
                })?;
            }
            (self.press)();
            Ok(RsyncStats::default())
        }
    }

    #[cfg(feature = "aerorsync")]
    #[async_trait::async_trait]
    impl crate::delta_transport::DeltaBatch for MidFile<'_> {
        async fn upload(&mut self, _: &Path, _: &str) -> Result<RsyncStats, RsyncError> {
            self.run(None).await
        }
        async fn download(&mut self, _: &str, local: &Path) -> Result<RsyncStats, RsyncError> {
            self.run(Some(local)).await
        }
        fn cancel(&self) {
            self.closed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        async fn finalize(
            self: Box<Self>,
        ) -> Result<crate::delta_transport::BatchStats, RsyncError> {
            Err(RsyncError::Cancelled)
        }
    }

    /// The names in `dir`, sorted, each with its content.
    #[cfg(feature = "aerorsync")]
    fn files_in(dir: &Path) -> Vec<(String, String)> {
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let content = std::fs::read(entry.path()).unwrap();
                let name = entry.file_name().to_string_lossy().into_owned();
                (name, String::from_utf8(content).unwrap())
            })
            .collect();
        files.sort();
        files
    }

    /// Stop that comes in the moment a transfer ends does not turn what is
    /// already done into a cancelled transfer. One still at work is dropped.
    #[tokio::test]
    async fn a_transfer_that_has_ended_counts_also_when_stop_comes_with_it() {
        let token = tokio_util::sync::CancellationToken::new();
        token.cancel();
        let flag = std::sync::atomic::AtomicBool::new(true);
        for stop in [DeltaStop::Token(&token), DeltaStop::Flag(&flag)] {
            assert_eq!(until_stopped(stop, async { 7 }).await, Some(7), "{stop:?}");
            let at_work = std::future::pending::<i32>();
            assert_eq!(until_stopped(stop, at_work).await, None, "{stop:?}");
        }
    }

    /// Stop ends a transfer that would never end by itself: it is reported as
    /// cancelled, never as one to send again the ordinary way, and its session
    /// is closed. One that ended in the same moment keeps its real result. A
    /// stopped download leaves no temporary, and the part an ordinary one left
    /// before (`--partial`) with every byte. That part goes when the file has
    /// arrived whole.
    #[cfg(feature = "aerorsync")]
    #[tokio::test]
    async fn stop_ends_a_transfer_in_mid_file() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        for case in 0..16 {
            let [with_flag, ends, download, temp_was_there] =
                [1, 2, 4, 8].map(|bit| case & bit != 0);
            let label = format!(
                "flag {with_flag}, ends {ends}, download {download}, part before {temp_was_there}"
            );
            let dir = tempfile::tempdir().unwrap();
            let local = dir.path().join("f.bin");
            if temp_was_there {
                let part = crate::providers::multi_thread::aerotmp_path_for(&local);
                std::fs::write(&part, b"first part").unwrap();
            }
            let token = tokio_util::sync::CancellationToken::new();
            let flag = AtomicBool::new(false);
            let press = || {
                token.cancel();
                flag.store(true, Ordering::Relaxed);
            };
            let stop = if with_flag {
                DeltaStop::Flag(&flag)
            } else {
                DeltaStop::Token(&token)
            };
            let mut batch = MidFile {
                press: &press,
                ends,
                closed: AtomicUsize::new(0),
            };
            let mut provider = crate::sync_core::scan::tests::WalkTreeProvider::new(
                std::collections::HashMap::new(),
                false,
            );
            let result = tokio::time::timeout(Duration::from_secs(20), async {
                if download {
                    try_delta_download_with_batch(&mut provider, &mut batch, &local, "/f.bin", stop)
                        .await
                } else {
                    try_delta_upload_with_batch(&mut provider, &mut batch, &local, "/f.bin", stop)
                        .await
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{label}: still running after Stop"));
            assert_eq!(
                (result.cancelled, result.used_delta),
                (!ends, ends),
                "{label}"
            );
            assert_eq!(result.hard_error.is_some(), !ends, "{label}");
            assert!(result.fallback_reason.is_none(), "{label}");
            let closed = batch.closed.load(Ordering::SeqCst);
            assert_eq!(closed, usize::from(!ends), "{label}");
            let mut left = Vec::new();
            if ends && download {
                left.push(("f.bin".to_string(), "delta".to_string()));
            } else if temp_was_there {
                left.push(("f.bin.aerotmp".to_string(), "first part".to_string()));
            }
            assert_eq!(files_in(dir.path()), left, "{label}");
        }
    }

    /// The rename that ends a download runs on the blocking pool and cannot be
    /// called back by a drop: a Stop that comes before it means no rename, and one
    /// that comes after it has begun waits for it and reports the file as arrived.
    #[cfg(feature = "aerorsync")]
    #[tokio::test]
    async fn stop_during_the_rename_says_what_became_of_the_file() {
        use crate::providers::seen_local::{expect, published_hook, SeenLocal};
        use published_hook::At;
        for at in [At::Opening, At::Published] {
            let renamed = at == At::Published;
            let dir = tempfile::tempdir().unwrap();
            let local = dir.path().join("f.bin");
            std::fs::write(&local, b"old").unwrap();
            let _held = expect(&local, SeenLocal::now(&local));
            let token = tokio_util::sync::CancellationToken::new();
            let (go, wait) = std::sync::mpsc::channel::<()>();
            let hooked = if renamed {
                local.clone()
            } else {
                delta_temp_path_for(&local)
            };
            let pressed = token.clone();
            published_hook::set(at, &hooked, move || {
                pressed.cancel();
                let _ = wait.recv_timeout(Duration::from_secs(20));
            });
            let mut batch = MidFile {
                press: &|| {},
                ends: true,
                closed: Default::default(),
            };
            let mut provider = crate::sync_core::scan::tests::WalkTreeProvider::new(
                std::collections::HashMap::new(),
                false,
            );
            let stop = DeltaStop::Token(&token);
            let download =
                try_delta_download_with_batch(&mut provider, &mut batch, &local, "/f.bin", stop);
            tokio::pin!(download);
            let early = async {
                token.cancelled().await;
                tokio::time::sleep(Duration::from_millis(300)).await;
            };
            let result = tokio::select! {
                result = &mut download => {
                    assert!(!renamed, "reported while the rename was going on");
                    go.send(()).unwrap();
                    result
                }
                () = early => {
                    go.send(()).unwrap();
                    download.await
                }
            };
            assert_eq!(
                (result.cancelled, result.used_delta),
                (!renamed, renamed),
                "{at:?}"
            );
            let content = if renamed { "delta" } else { "old" };
            let left = [("f.bin".to_string(), content.to_string())];
            for _ in 0..500 {
                if files_in(dir.path()) == left {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(files_in(dir.path()), left, "{at:?}");
        }
    }

    /// A caller that is itself dropped (the MCP server on a cancelled call)
    /// leaves no temporary either, and the part that was there before.
    #[cfg(feature = "aerorsync")]
    #[tokio::test]
    async fn a_dropped_download_leaves_no_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("f.bin");
        let part = crate::providers::multi_thread::aerotmp_path_for(&local);
        std::fs::write(&part, b"first part").unwrap();
        let started = tokio::sync::Notify::new();
        let press = || started.notify_one();
        let mut batch = MidFile {
            press: &press,
            ends: false,
            closed: Default::default(),
        };
        let mut provider = crate::sync_core::scan::tests::WalkTreeProvider::new(
            std::collections::HashMap::new(),
            false,
        );
        tokio::select! {
            _ = try_delta_download_with_batch(&mut provider, &mut batch, &local, "/f.bin", DeltaStop::OnDrop) => {
                panic!("it never ends")
            }
            () = started.notified() => {}
        }
        let left = [("f.bin.aerotmp".to_string(), "first part".to_string())];
        assert_eq!(files_in(dir.path()), left);
    }

    /// Every caller passes its own Stop. The two without one are named here:
    /// the editor's save has no Stop, and the sync engine is dropped as a whole.
    #[test]
    fn every_caller_passes_its_stop() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut found = std::collections::BTreeMap::new();
        for entry in walkdir::WalkDir::new(&src) {
            let entry = entry.unwrap();
            let name = entry.path().strip_prefix(&src).unwrap();
            let name = name.to_string_lossy().replace('\\', "/");
            // This file defines them; the other two call them from tests only.
            let skipped = ["delta_sync_rsync.rs", "providers/sftp.rs"];
            if !name.ends_with(".rs")
                || name.ends_with("_tests.rs")
                || skipped.contains(&name.as_str())
            {
                continue;
            }
            let text = std::fs::read_to_string(entry.path()).unwrap();
            for call in [
                "try_delta_transfer(",
                "try_delta_transfer_with_progress(",
                "try_delta_upload_with_batch(",
                "try_delta_download_with_batch(",
            ] {
                for (at, _) in text.match_indices(call) {
                    let args = &text[at..];
                    let args = &args[..args.find(".await").expect("an awaited call")];
                    let stop = [
                        "STOP_BY_DROP",
                        "DeltaStop::Flag(&cancelled)",
                        "DeltaStop::Flag(&cancel_flag_upload)",
                        "DeltaStop::Token(&cancel_token)",
                        "DeltaStop::OnDrop",
                        "dest_path, stop)",
                    ]
                    .into_iter()
                    .find(|stop| args.contains(stop))
                    .unwrap_or_else(|| panic!("{name}: a call without its Stop: {args}"));
                    *found.entry((name.clone(), stop)).or_insert(0) += 1;
                }
            }
        }
        let found: Vec<_> = found
            .iter()
            .map(|((name, stop), calls)| (name.as_str(), *stop, *calls))
            .collect();
        assert_eq!(
            found,
            [
                // One of the five is the session a test of `put` brings.
                ("bin/aeroftp_cli.rs", "DeltaStop::Flag(&cancelled)", 5),
                ("cross_profile_transfer.rs", "dest_path, stop)", 1),
                ("lib.rs", "DeltaStop::Flag(&cancel_flag_upload)", 1),
                ("lib.rs", "DeltaStop::OnDrop", 1),
                ("provider_commands.rs", "DeltaStop::Token(&cancel_token)", 2),
                ("sync.rs", "STOP_BY_DROP", 4),
            ]
        );
    }

    /// Every caller that publishes an ordinary download which owes metadata
    /// gives the native session [`delta_path`], not the name as it was typed.
    #[test]
    fn every_bind_reads_the_file_that_was_downloaded() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for (name, call) in [
            ("sync.rs", "stage.commit("),
            ("provider_commands.rs", "stage.commit_until("),
            ("bin/aeroftp_cli.rs", ".commit_until("),
            ("bin/aeroftp_cli.rs", ".commit_counted_until("),
        ] {
            let text = std::fs::read_to_string(src.join(name)).unwrap();
            let calls: Vec<_> = text.match_indices(call).collect();
            assert_eq!(calls.len(), 1, "{name}: {call}");
            let (before, from) = text.split_at(calls[0].0);
            assert!(from[call.len()..].starts_with("&path"), "{name}: {call}");
            let path = before.rfind("let path =").expect("a path of its own");
            let path = &before[path..];
            assert!(
                path[..path.find(';').unwrap()].contains("delta_path("),
                "{name}: {path}"
            );
        }
    }

    /// What an upload that failed becomes, alone and in a batch. A connection
    /// lost before any data leaves the ordinary way open, one lost after is an
    /// error, and so is every failure of a link. Only for a file may an upload
    /// without delta be worth a try: it would send the content of a link's
    /// target. The type is the one the upload began with: here the path is gone.
    #[cfg(feature = "aerorsync")]
    #[tokio::test]
    async fn what_a_failed_upload_becomes() {
        use crate::aerorsync::types::{AerorsyncError, AerorsyncErrorKind, TransferError};
        use crate::aerorsync_adapter::errors::upload_error_to_rsync;

        struct Fails(fn() -> TransferError);
        #[async_trait::async_trait]
        impl crate::delta_transport::DeltaBatch for Fails {
            async fn upload(&mut self, _: &Path, _: &str) -> Result<RsyncStats, RsyncError> {
                Err(upload_error_to_rsync(self.0()))
            }
            async fn download(&mut self, _: &str, _: &Path) -> Result<RsyncStats, RsyncError> {
                Err(RsyncError::RemoteNotAvailable)
            }
            fn cancel(&self) {}
            async fn finalize(
                self: Box<Self>,
            ) -> Result<crate::delta_transport::BatchStats, RsyncError> {
                Err(RsyncError::RemoteNotAvailable)
            }
        }
        #[async_trait::async_trait]
        impl crate::delta_transport::DeltaTransport for Fails {
            fn name(&self) -> &'static str {
                "fails"
            }
            async fn probe_remote(&self) -> Result<RsyncCapability, RsyncError> {
                Ok(RsyncCapability {
                    version: "3.4.1".into(),
                    protocol: 31,
                })
            }
            async fn probe_local(&self) -> Result<(), RsyncError> {
                Ok(())
            }
            async fn download(&self, _: &str, _: &Path) -> Result<RsyncStats, RsyncError> {
                Err(RsyncError::RemoteNotAvailable)
            }
            async fn upload(&self, _: &Path, _: &str) -> Result<RsyncStats, RsyncError> {
                Err(upload_error_to_rsync(self.0()))
            }
        }
        fn error(kind: AerorsyncErrorKind) -> AerorsyncError {
            AerorsyncError::new(kind, "the connection was closed")
        }
        use AerorsyncErrorKind::{Cancelled, InvalidFrame, RemoteCommandFailed, TransportFailure};

        let _cache_guard = PROBE_CACHE_TEST_GUARD.lock().await;
        let gone = tempfile::tempdir().unwrap().path().join("gone");
        // (the failure, the ordinary upload follows, the user is told to try it)
        type Case = (&'static str, fn() -> TransferError, bool, bool);
        let cases: [Case; 7] = [
            (
                "file, lost before data",
                || TransferError::Native {
                    error: error(TransportFailure),
                    committed: false,
                },
                true,
                false,
            ),
            (
                "file, lost after data",
                || TransferError::Native {
                    error: error(TransportFailure),
                    committed: true,
                },
                false,
                true,
            ),
            (
                "file, not confirmed",
                || TransferError::Unconfirmed {
                    error: error(RemoteCommandFailed),
                },
                false,
                true,
            ),
            (
                "link, lost",
                || TransferError::Link {
                    error: error(TransportFailure),
                },
                false,
                false,
            ),
            (
                "link, refused",
                || TransferError::Link {
                    error: error(RemoteCommandFailed),
                },
                false,
                false,
            ),
            (
                "link, broken protocol",
                || TransferError::Link {
                    error: error(InvalidFrame),
                },
                false,
                false,
            ),
            (
                "link, cancelled",
                || TransferError::Link {
                    error: error(Cancelled),
                },
                false,
                false,
            ),
        ];
        for (label, fails, ordinary, hint) in cases {
            let up = SyncDirection::Upload;
            let mut batch = Fails(fails);
            let single = Fails(fails);
            let single = transfer_with_delta(&single, up, &gone, "/f", "test-failed-upload", None);
            for result in [
                single.await.expect("a typed result"),
                transfer_with_batch(&mut batch, up, &gone, "/f").await,
            ] {
                assert_eq!(
                    result.fallback_reason.is_some(),
                    ordinary,
                    "{label}: {result:?}"
                );
                assert_eq!(
                    result.hard_error.is_some(),
                    !ordinary,
                    "{label}: {result:?}"
                );
                assert_eq!(result.delta_refused, hint, "{label}: {result:?}");
                // The file may have taken its name before the connection was lost.
                let unsure = |error: &String| error.contains("may be the old one or the new one");
                assert_eq!(
                    result.hard_error.as_ref().is_some_and(unsure),
                    hint,
                    "{label}"
                );
                // No caller sends it again on its own, the app's retries included.
                let again = |error: &String| {
                    let told = format!("delta hard rejection: {error}");
                    crate::sync::classify_sync_error(&told, None).retryable
                };
                assert!(
                    !hint || !result.hard_error.as_ref().is_some_and(again),
                    "{label}"
                );
                assert_eq!(result.cancelled, label.ends_with("cancelled"), "{label}");
            }
        }
    }

    /// A transport that says "cancelled" by itself is no reason to send the
    /// file the ordinary way.
    #[tokio::test]
    async fn a_cancelled_transport_never_falls_back() {
        struct Cancels;
        #[async_trait::async_trait]
        impl crate::delta_transport::DeltaBatch for Cancels {
            async fn upload(&mut self, _: &Path, _: &str) -> Result<RsyncStats, RsyncError> {
                Err(RsyncError::Cancelled)
            }
            async fn download(&mut self, _: &str, _: &Path) -> Result<RsyncStats, RsyncError> {
                Err(RsyncError::Cancelled)
            }
            fn cancel(&self) {}
            async fn finalize(
                self: Box<Self>,
            ) -> Result<crate::delta_transport::BatchStats, RsyncError> {
                Err(RsyncError::Cancelled)
            }
        }
        #[async_trait::async_trait]
        impl crate::delta_transport::DeltaTransport for Cancels {
            fn name(&self) -> &'static str {
                "cancels"
            }
            async fn probe_remote(&self) -> Result<RsyncCapability, RsyncError> {
                Ok(RsyncCapability {
                    version: "3.4.1".into(),
                    protocol: 31,
                })
            }
            async fn probe_local(&self) -> Result<(), RsyncError> {
                Ok(())
            }
            async fn download(&self, _: &str, _: &Path) -> Result<RsyncStats, RsyncError> {
                Err(RsyncError::Cancelled)
            }
            async fn upload(&self, _: &Path, _: &str) -> Result<RsyncStats, RsyncError> {
                Err(RsyncError::Cancelled)
            }
        }
        let _cache_guard = PROBE_CACHE_TEST_GUARD.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("f.bin");
        for direction in [SyncDirection::Upload, SyncDirection::Download] {
            let key = "test-cancelled-transport";
            let single = transfer_with_delta(&Cancels, direction, &local, "/f.bin", key, None);
            let mut cancels = Cancels;
            let batch = transfer_with_batch(&mut cancels, direction, &local, "/f.bin");
            for result in [single.await.expect("a typed result"), batch.await] {
                assert!(
                    result.cancelled && result.hard_error.is_some(),
                    "{direction:?}: {result:?}"
                );
                assert!(
                    result.fallback_reason.is_none(),
                    "{direction:?}: {result:?}"
                );
            }
        }
    }
}
