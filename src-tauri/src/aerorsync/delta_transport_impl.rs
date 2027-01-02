//! `AerorsyncDeltaTransport`: the transport the native rsync driver
//! drives, with a crate-owned surface.
//!
//! Everything here speaks the module's own types. The entry points take
//! paths and an optional progress sink and return a `TransferReport` or a
//! `TransferError`; nothing in this file names an application type, and
//! the test that measures it is
//! `tests::aerorsync_module_imports_nothing_from_the_app`. What the
//! application does with the outcome, including which of its own error
//! variants a failure becomes, lives in the adapter. It owns:
//!
//! - Construction of the SSH transport, driver and engine adapter for
//!   each individual transfer (no cross-transfer session caching: the
//!   trait methods are `&self`, so we avoid locking altogether).
//! - Reporting a failure as a `types::TransferError`, which carries the
//!   typed `AerorsyncError` and the commit flag observed at the failure
//!   site. Turning that into an application error, through the
//!   `fallback_policy::classify_fallback` matrix, belongs to the
//!   application adapter: the module cannot import it, by construction.
//! - Atomic disk write of the download result via the temp-file + rename
//!   helper with kill-9 invariant pin (`write_atomic_chunked`, owned by
//!   `streaming_writer` since the A1 crate tranche; `WriteAtomicError`
//!   becomes a `TransferError` here).
//!
//! # Q5 PreCommit / PostCommit semantics (recap)
//!
//! The driver flips `committed = true` when it writes the first outbound
//! delta byte. The download path additionally tracks a `local_committed`
//! boolean through `write_atomic_chunked`: once the temp file is open,
//! subsequent failures must NOT silently fall back to classic (the disk
//! has been touched). `WriteAtomicError::PostOpen` surfaces as a
//! `HardRejection`; `WriteAtomicError::PreOpen` surfaces as `Io` (which
//! the wrapper still treats as fallback).
//!
//! # In-memory limitations (tracked risks)
//!
//! - ~~R2: upload reads the source file into RAM~~. Resolved in
//!   P3-T01 W1.3: `upload_inner` opens the source as `tokio::fs::File`
//!   and streams it through `drive_upload_through_delta_streaming`. The
//!   upload-side `AERORSYNC_MAX_IN_MEMORY_BYTES` guard was removed.
//! - ~~R3: download decodes into a `Vec<u8>` that A4 buffers before the
//!   temp-file write~~. Resolved in P3-T01 W2.5: `download_inner` opens a
//!   `FileBaseline` for `CopyBlock` dispatch and streams reconstructed
//!   bytes through a `StreamingAtomicWriter` (`<target>.aerodelta.aerotmp` →
//!   atomic rename on `finalize`). The download-side
//!   `AERORSYNC_MAX_IN_MEMORY_BYTES` guard was removed.
//!
//!   Y-RSC.5: the signature phase also streams from `FileBaseline` via
//!   `send_signature_phase_from_baseline` (single `read_block` pass for
//!   rolling + wire strong). There is no bulk `tokio::fs::read` of the
//!   baseline on the production download path. Peak RSS is
//!   `O(block_size + writer_buffer + n_blocks)`: the baseline bytes are
//!   read one block at a time, but the signature table (one sum block per
//!   baseline block, sent as one MSG_DATA payload and kept in
//!   `sent_signatures`) grows with the baseline's block count.

// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

#![cfg(feature = "aerorsync")]

use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll};
use std::time::Instant;

use tokio::fs::{self, OpenOptions};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use xxhash_rust::xxh3::Xxh3Default;

use crate::aerorsync::engine_adapter::{
    BaselineSource, CurrentDeltaSyncBridge, FileBaseline, MemoryBaseline,
};
use crate::aerorsync::events::WarningCollector;
use crate::aerorsync::native_driver::{
    xxh128_wire_bytes, AerorsyncDriver, PreambleProfile, MD4_ALGO_NAME, MD5_ALGO_NAME,
    MIN_PEER_PROTOCOL, SHA1_ALGO_NAME, XXH128_ALGO_NAME, XXH3_ALGO_NAME, XXH64_ALGO_NAME,
};
use crate::aerorsync::real_wire::{is_symlink_mode, FileListEntry};
use crate::aerorsync::remote_command::{EffectiveMetadataFlags, RemoteCommandSpec};
use crate::aerorsync::russh_session_transport::RusshSessionTransport;
use crate::aerorsync::ssh_transport::{SshRemoteShellTransport, SshTransportConfig};
use crate::aerorsync::streaming_writer::{StreamingAtomicWriter, WriteAtomicError};
// Every reader of these here, in the library and in the tests, sits behind
// `cfg(unix)`: the symlink commit, which clears a stale `<local>.aerotmp` and
// makes its link under a name of its own.
#[cfg(unix)]
use crate::aerorsync::streaming_writer::{
    publish_through_gate, remove_temp_unless_live, temp_path_for, temp_path_for_streaming,
    temp_sibling, TEMP_SUFFIX,
};
use crate::aerorsync::transport::{
    CancelHandle, RawRemoteShellTransport, RemoteShellTransport, TransportProbe,
};
use crate::aerorsync::types::{
    AerorsyncError, AerorsyncErrorKind, TransferError, TransferReport, TransportErrorClass,
};

/// Display name surfaced by `DeltaTransport::name()`.
pub(crate) const AERORSYNC_TRANSPORT_NAME: &str = "aerorsync-proto-31";

/// Chunk size used by `write_atomic_chunked` in production. 64 KiB
/// matches the AeroVault v2 body chunk + keeps syscall count reasonable.
#[allow(dead_code)] // retained for production atomic-write path callers
const ATOMIC_WRITE_CHUNK_SIZE: usize = 64 * 1024;

/// `DeltaTransport` impl driven by the prototype native rsync driver.
///
/// One instance is cheap to construct and safe to share across many
/// transfers; each `upload` / `download` call builds its own SSH session
/// and driver so the trait methods can remain `&self`. A clone is the same
/// policy over the same endpoint: a [`FallbackMetadata`] keeps one to bind
/// the metadata of a classic download later.
#[derive(Clone)]
pub struct AerorsyncDeltaTransport {
    ssh_config: SshTransportConfig,
    min_file_size: u64,
    /// When true, negotiate `-X` and carry `user.*` xattrs (B3).
    /// Default off so frozen wire oracles and non-xattr paths stay
    /// byte-identical until a caller opts in via [`Self::with_xattrs`].
    preserve_xattrs: bool,
    /// When true, negotiate `-A` and carry POSIX access ACLs (B2).
    /// Default off; Linux production opts in at the provider boundary rather
    /// than mapping this into the cross-platform `RsyncConfig`.
    preserve_acls: bool,
    /// X.5: turn ENOTSUP / metadata-loss warnings into hard errors.
    fail_on_metadata_loss: bool,
}

/// What a classic download owes the file it writes after a native download
/// gave up before commit (Codex L2 3528, 3532, 3536): the transport's
/// metadata policy and, when a fresh native session may be tried for the
/// file, the transport to run it.
///
/// The native download lands the remote `user.*` extended attributes and
/// POSIX access ACL on its temporary file before the rename. A classic SFTP
/// download that takes over writes a fresh file without them.
///
/// The record carries no metadata values. Values read by the failed session
/// describe the remote file as it was then, and the classic download reads
/// that file again later. A change to an ACL or an xattr leaves the size,
/// the modification time and the bytes as they were, so no comparison of
/// the two reads can tell that the values went stale: a revoked ACL entry
/// would come back on the copy. Instead [`Self::bind`] runs a fresh native
/// download of the remote file onto the file the classic download staged,
/// with that file as the basis. The bytes cost only their block signatures
/// on the wire, and the content, the xattrs and the ACL all come from that
/// one session, whose whole-file checksum verifies the bytes; the native
/// commit sets the metadata on its temporary before the rename, as rsync
/// keeps them. One session is not a snapshot: stock rsync reads the
/// metadata into the file list and opens the data afterwards, so a remote
/// file replaced between the two reads can pair the old metadata with the
/// new bytes, and nothing on the wire lets the receiver tell. This narrows
/// the window to one session; it does not close it. When no session can
/// bind them, the metadata is lost: a warning, or under
/// `fail_on_metadata_loss` a refusal.
#[derive(Clone)]
pub struct FallbackMetadata {
    preserve_xattrs: bool,
    preserve_acls: bool,
    fail_on_metadata_loss: bool,
    /// The transport a fresh native session can bind the metadata with:
    /// the one whose session ran for the file, or the one a caller keeps
    /// off the delta path on purpose. `None` when the delta path could not
    /// start (a failed probe, a batch that could not open), so nothing can
    /// bind the metadata.
    binder: Option<AerorsyncDeltaTransport>,
}

impl std::fmt::Debug for FallbackMetadata {
    // The transport holds the SSH configuration: only whether it is there
    // is printed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FallbackMetadata")
            .field("preserve_xattrs", &self.preserve_xattrs)
            .field("preserve_acls", &self.preserve_acls)
            .field("fail_on_metadata_loss", &self.fail_on_metadata_loss)
            .field("can_bind", &self.binder.is_some())
            .finish()
    }
}

impl FallbackMetadata {
    /// What a classic download owes under this policy. `binder` is the
    /// transport whose native session ran for the file, if one did. `None`
    /// when the policy asks for no metadata, so a classic download owes
    /// nothing.
    pub(crate) fn for_policy(
        preserve_xattrs: bool,
        preserve_acls: bool,
        fail_on_metadata_loss: bool,
        binder: Option<AerorsyncDeltaTransport>,
    ) -> Option<Self> {
        if !preserve_xattrs && !preserve_acls {
            return None;
        }
        Some(Self {
            preserve_xattrs,
            preserve_acls,
            fail_on_metadata_loss,
            binder,
        })
    }

    /// Whether [`Self::bind`] may attempt a fresh native session for the
    /// file. It says nothing about whether that session will connect: a
    /// record whose first session was refused can still try one.
    pub fn can_bind(&self) -> bool {
        self.binder.is_some()
    }

    /// Whether a loss must fail the transfer instead of warning.
    pub fn fail_on_metadata_loss(&self) -> bool {
        self.fail_on_metadata_loss
    }

    /// The metadata the policy keeps, as a message names it.
    pub fn kept(&self) -> &'static str {
        match (self.preserve_xattrs, self.preserve_acls) {
            (true, true) => "extended attributes and access ACL",
            (true, false) => "extended attributes",
            _ => "access ACL",
        }
    }

    /// Bind the remote metadata to `staged`, the file a classic download
    /// produced and has **not** published yet: a native download of
    /// `remote_path` onto `staged`, which it uses as the basis and replaces
    /// atomically with the content, extended attributes and access ACL of
    /// one session. `None` when no native session ran for the file. On
    /// `Err` the native commit did not happen and `staged` is as the
    /// classic download left it.
    pub async fn bind(
        &self,
        remote_path: &str,
        staged: &Path,
    ) -> Option<Result<TransferReport, TransferError>> {
        let binder = self.binder.as_ref()?;
        Some(binder.download_inner(remote_path, staged, None).await)
    }
}

/// What a batch moved, reported when it closes.
///
/// Four numbers with names rather than a tuple: the two `u64` counters
/// are next to each other and a swap between them would be silent, and
/// the caller reads them one field at a time.
pub(crate) struct BatchTotals {
    pub(crate) files_transferred: u64,
    pub(crate) bytes_on_wire: u64,
    pub(crate) session_count: u32,
    pub(crate) partial: bool,
}

/// A failed probe, plus the stage it failed at.
///
/// The two stages produce the same application error, but not the same
/// log line: a probe that answered badly is worth a warning, while an SSH
/// leg that never came up is already visible to whoever asked for the
/// connection. Keeping the distinction here is what lets the adapter log
/// exactly what it logged before the module owned the probe.
pub(crate) struct ProbeFailure {
    pub(crate) error: AerorsyncError,
    pub(crate) at_connect: bool,
}

impl ProbeFailure {
    fn during_connect(error: AerorsyncError) -> Self {
        Self {
            error,
            at_connect: true,
        }
    }

    fn during_probe(error: AerorsyncError) -> Self {
        Self {
            error,
            at_connect: false,
        }
    }
}

impl AerorsyncDeltaTransport {
    /// Primary constructor: takes a fully-populated SSH config and the
    /// size threshold below which delta is declined.
    pub fn new(ssh_config: SshTransportConfig, min_file_size: u64) -> Self {
        Self {
            ssh_config,
            min_file_size,
            preserve_xattrs: false,
            preserve_acls: false,
            fail_on_metadata_loss: false,
        }
    }

    /// Opt this transport into extended attributes (`-X` + local
    /// read/apply of `user.*`). Off by default: see field docs.
    pub fn with_xattrs(mut self, preserve_xattrs: bool) -> Self {
        self.preserve_xattrs = preserve_xattrs;
        self
    }

    /// Opt this transport into POSIX access ACLs (`-A` + fd-bound read/apply).
    /// Off by default and enabled by production only on Linux.
    pub fn with_acls(mut self, preserve_acls: bool) -> Self {
        self.preserve_acls = preserve_acls;
        self
    }

    /// X.5: when the destination cannot store xattrs, fail the transfer
    /// instead of continuing with a typed warning.
    pub fn with_fail_on_metadata_loss(mut self, fail: bool) -> Self {
        self.fail_on_metadata_loss = fail;
        self
    }

    /// Metadata flags a batch must inherit as one value.
    ///
    /// R3/B2: the batch path calls `do_upload` / `do_download` itself, so
    /// it needs these flags explicitly. Reading them through a single
    /// accessor keeps `begin_batch` from drifting away from the
    /// single-file path.
    pub(crate) fn metadata_policy(&self) -> (bool, bool, bool) {
        (
            self.preserve_xattrs,
            self.preserve_acls,
            self.fail_on_metadata_loss,
        )
    }
}

// --- upload flow ---------------------------------------------------------

impl AerorsyncDeltaTransport {
    /// Read-only view of the SSH configuration this transport was built
    /// with. The application adapter reads it to check what a profile
    /// turned into; nothing outside can mutate it.
    pub fn ssh_config(&self) -> &SshTransportConfig {
        &self.ssh_config
    }

    /// Endpoint of the configured SSH leg, for the adapter's log lines.
    pub(crate) fn endpoint(&self) -> (&str, u16) {
        (&self.ssh_config.host, self.ssh_config.port)
    }

    /// U-04: real exec probe. Opens a one-shot SSH exec channel and runs
    /// `aerorsync_serve --probe`, returning the crate-owned probe record.
    /// A non-zero exit or a transport failure comes back as a typed
    /// [`AerorsyncError`]; deciding that this means "remote unavailable",
    /// and caching that verdict, is the application's rule and lives in
    /// the adapter.
    pub(crate) async fn probe(&self) -> Result<TransportProbe, ProbeFailure> {
        let probe = if self.ssh_config.prefers_russh_leg() {
            let transport = RusshSessionTransport::connect(self.ssh_config.clone())
                .await
                .map_err(ProbeFailure::during_connect)?;
            transport
                .probe()
                .await
                .map_err(ProbeFailure::during_probe)?
        } else {
            let transport = SshRemoteShellTransport::new(self.ssh_config.clone());
            transport
                .probe()
                .await
                .map_err(ProbeFailure::during_probe)?
        };
        // A protocol-30 peer (rsync 3.0.x) is refused by the driver before
        // any data moves; saying so here lets the application cache the
        // verdict instead of paying one refused session per file.
        if probe.protocol.0 < MIN_PEER_PROTOCOL {
            return Err(ProbeFailure::during_probe(
                AerorsyncError::unsupported_version(format!(
                    "rsync peer speaks protocol {} ({}); the native path needs protocol {} \
                     (rsync 3.1.0 or later)",
                    probe.protocol.0, probe.remote_banner, MIN_PEER_PROTOCOL
                )),
            ));
        }
        Ok(probe)
    }

    /// P3-T01 W3.2(b2): open a session-reuse batch backed by russh.
    ///
    /// Performs one SSH handshake here ([`RusshSessionTransport::connect`])
    /// and returns an [`AerorsyncBatch`] that opens a fresh channel-exec
    /// per file over that single SSH session: the per-file cost drops
    /// from full handshake to channel allocation. What to do when the
    /// handshake fails is the caller's call; the adapter degrades to the
    /// application's no-op batch so the sync loop falls back to the
    /// single-shot path without losing the file.
    pub(crate) async fn open_batch(&self) -> Result<AerorsyncBatch, AerorsyncError> {
        let transport = RusshSessionTransport::connect(self.ssh_config.clone()).await?;
        Ok(self.batch_over(transport))
    }

    /// The batch this transport runs over `transport`: its metadata policy,
    /// and itself to bind the metadata of a download that falls back.
    fn batch_over(&self, transport: RusshSessionTransport) -> AerorsyncBatch {
        let (preserve_xattrs, preserve_acls, fail_on_metadata_loss) = self.metadata_policy();
        AerorsyncBatch::new(
            transport,
            self.min_file_size,
            preserve_xattrs,
            preserve_acls,
            fail_on_metadata_loss,
        )
        .with_binder(self.clone())
    }

    /// Single-shot upload. Constructs a fresh `SshRemoteShellTransport`
    /// and an inert `CancelHandle` (the `&self` trait method has no
    /// cancel hook available) and delegates to [`do_upload`]. The same
    /// helper is reused by `AerorsyncBatch::upload` (W3.2b) with a
    /// long-lived transport that keeps an SSH session alive across N
    /// files and with a real `CancelHandle` shared across the batch.
    pub(crate) async fn upload_inner(
        &self,
        local_path: &Path,
        remote_path: &str,
        progress: Option<crate::aerorsync::progress::ProgressSink>,
    ) -> Result<TransferReport, TransferError> {
        let preamble_profile = PreambleProfile::for_host(&self.ssh_config.host);
        if self.ssh_config.prefers_russh_leg() {
            let transport = RusshSessionTransport::connect(self.ssh_config.clone())
                .await
                .map_err(|e| TransferError::Native {
                    error: e,
                    committed: false,
                })?;
            do_upload(
                transport,
                CancelHandle::inert(),
                local_path,
                remote_path,
                self.min_file_size,
                preamble_profile,
                progress,
                self.preserve_xattrs,
                self.preserve_acls,
            )
            .await
        } else {
            // Its worker blocks in reads and writes, and sees a dropped transfer
            // only between two of them.
            let transport = SshRemoteShellTransport::new(self.ssh_config.clone());
            let cancel = transport.cancel_handle();
            let stop = cancel.clone();
            let dropped = EndIfDropped::new(move || stop.cancel());
            let result = do_upload(
                transport,
                cancel,
                local_path,
                remote_path,
                self.min_file_size,
                preamble_profile,
                progress,
                self.preserve_xattrs,
                self.preserve_acls,
            )
            .await;
            dropped.ended();
            result
        }
    }
}

/// Runs `end` when it is dropped before [`Self::ended`]. A transfer whose future
/// is dropped runs no other code of its own.
struct EndIfDropped<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> EndIfDropped<F> {
    fn new(end: F) -> Self {
        Self(Some(end))
    }

    fn ended(mut self) {
        self.0 = None;
    }
}

impl<F: FnOnce()> Drop for EndIfDropped<F> {
    fn drop(&mut self) {
        if let Some(end) = self.0.take() {
            end();
        }
    }
}

/// Module-private upload core extracted from `upload_inner` in P3-T01 W3.2(a).
///
/// The function takes the remote-shell transport and cancel handle as
/// parameters so the same logic serves both the trait single-shot path
/// (`AerorsyncDeltaTransport::upload`, fresh transport per call) and the
/// session-reuse batch (`AerorsyncBatch::upload` in W3.2b, transport
/// preallocated once per batch). All other behavior: metadata probe,
/// `min_file_size` gate, streaming xxh128, source entry build, driver
/// drive + finish_session, stats build: is byte-identical to the
/// pre-W3.2 single-shot path.
///
/// Pinned by `cargo test --features aerorsync --lib aerorsync::` 453/453;
/// any semantic change must surface as a test diff.
#[allow(clippy::too_many_arguments)]
async fn do_upload<T>(
    transport: T,
    cancel: CancelHandle,
    local_path: &Path,
    remote_path: &str,
    min_file_size: u64,
    preamble_profile: PreambleProfile,
    progress: Option<crate::aerorsync::progress::ProgressSink>,
    preserve_xattrs: bool,
    preserve_acls: bool,
) -> Result<TransferReport, TransferError>
where
    T: RawRemoteShellTransport + 'static,
{
    let start = Instant::now();
    // B2 review: platform support is a property of the requested transport
    // policy, not of the source file type. Check it before the symlink branch
    // so a non-Linux caller cannot silently turn `.with_acls(true)` into an
    // ACL-less symlink session.
    if preserve_acls {
        crate::aerorsync::acl_fs::ensure_linux_acl_support().map_err(|e| TransferError::Hard {
            detail: e.to_string(),
        })?;
    }
    // Y-RSC.4: lstat semantics. `fs::metadata` follows symlinks, which
    // silently uploaded the link TARGET's content as a regular file;
    // stock rsync with `-l` (already in the pinned server flag string)
    // preserves the link itself. For non-symlink paths the two calls
    // return identical metadata.
    let path_metadata = fs::symlink_metadata(local_path)
        .await
        .map_err(TransferError::Io)?;
    if path_metadata.file_type().is_symlink() {
        // Symlinks bypass the `min_file_size` gate on purpose: the gate
        // exists to skip delta overhead on small FILE payloads, but a
        // symlink has no data phase at all, and a `TooSmall` refusal
        // would reroute it to the classic SFTP path, which materialises
        // the target's content instead of the link.
        return do_upload_symlink(
            transport,
            cancel,
            local_path,
            remote_path,
            &path_metadata,
            preamble_profile,
            progress,
            start,
            preserve_xattrs,
        )
        .await;
    }
    if !path_metadata.is_file() {
        return Err(TransferError::Hard {
            detail: format!(
                "native upload only accepts regular files: {} is not regular",
                local_path.display()
            ),
        });
    }
    // P3-T01 W1.3: upload-side cap removed. Sources of any size now
    // flow through `drive_upload_through_delta_streaming` (W1.2).
    // The driver reads `STREAMING_READ_CHUNK_BYTES`-bounded slabs
    // from the file handle and emits engine literals incrementally,
    // so the upload no longer requests a `Vec<u8>` of `file_size`
    // bytes. #658 completes the path through codec, token framing and mux
    // emission: each slab is written before the next read, so RSS is bounded
    // by the read slab + codec state + one mux payload, not `file_size`.
    //
    // U-07: preserve the source mtime on the wire. Classic rsync
    // preserves mtime by default and `RsyncConfig::preserve_times`
    // is already on for the SFTP path; hardcoding `mtime: 0` was a
    // silent regression for mtime-aware sync consumers.
    //
    // The driver fills the file-list checksum only after the preamble
    // identifies the negotiated algorithm. The placeholder stays empty
    // here so upload cannot accidentally advertise xxh128 bytes to an
    // xxh64/xxh3/md5 receiver.
    let mut open_opts = OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        // O_NOFOLLOW closes the regular-to-symlink race. O_NONBLOCK keeps a
        // regular-to-FIFO/device replacement from hanging this async task;
        // it has no effect on regular-file reads.
        open_opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let source_file = open_opts
        .open(local_path)
        .await
        .map_err(TransferError::Io)?;
    // The fd, not the earlier lstat result, is authoritative for every field
    // paired with the streamed bytes and ACL. This closes a regular-to-regular
    // path swap that could otherwise send file B with file A's mode/size/mtime.
    let metadata = source_file.metadata().await.map_err(TransferError::Io)?;
    if !metadata.is_file() {
        return Err(TransferError::Hard {
            detail: format!(
                "native upload source changed to a non-regular file while opening: {}",
                local_path.display()
            ),
        });
    }
    let file_size = metadata.len();
    if file_size < min_file_size {
        return Err(TransferError::TooSmall {
            size: file_size,
            threshold: min_file_size,
        });
    }

    let acls = if preserve_acls {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            Some(
                crate::aerorsync::acl_fs::read_access_acl_fd(
                    source_file.as_raw_fd(),
                    file_mode_from_metadata(&metadata),
                )
                .map_err(|e| TransferError::Hard {
                    detail: e.to_string(),
                })?,
            )
        }
        #[cfg(not(unix))]
        {
            return Err(TransferError::Hard {
                detail: crate::aerorsync::acl_fs::AclFsError::Unsupported.to_string(),
            });
        }
    } else {
        None
    };

    let source_entry = build_source_entry(
        local_path,
        file_size,
        &metadata,
        Vec::new(),
        None,
        acls,
        EffectiveMetadataFlags::product(preserve_acls, preserve_xattrs),
    );
    check_source_xattrs(local_path, &source_entry)?;

    let mut driver = AerorsyncDriver::new(transport, cancel)
        .with_preamble_profile(preamble_profile)
        .with_progress_sink(progress);
    let adapter = CurrentDeltaSyncBridge::new();
    let warnings = new_warnings_sink();
    let mut collector = build_warning_collector(warnings.clone());

    // B.1: production dispatch talks to stock `rsync --server`
    // (WrapperParity flavor) with the product flag profile (`-ltp...`).
    // Historical `-logDtp...` capture literals stay on the explicit
    // test-only constructor.
    // B3/B2: `-X`/`-A` ride on the same switches as local metadata I/O.
    let spec = RemoteCommandSpec::upload(remote_path)
        .with_xattrs(preserve_xattrs)
        .with_acls(preserve_acls)
        .with_install_confirmation(true);
    let drive_res = driver
        .drive_upload_through_delta_streaming(
            spec,
            source_entry,
            source_file,
            file_size,
            &adapter,
            &mut collector,
        )
        .await;
    if let Err(e) = drive_res {
        driver.close_stream().await;
        return Err(TransferError::Native {
            error: e,
            committed: driver.committed(),
        });
    }
    let finished = driver.finish_session(&mut collector).await;
    if finished.is_err() {
        driver.close_stream().await;
    }
    let (upload_proof, remark) = driver.upload_result();
    let mut report = TransferReport {
        session: driver.session_stats().clone(),
        total_size: file_size,
        duration_ms: start.elapsed().as_millis() as u64,
        warnings: drain_warnings(warnings),
        upload_proof,
    };
    let remark = remark.map(|remark| format!("the file arrived, but {remark}"));
    report.warnings.extend(remark);
    finish_upload(finished, report, driver.committed())
}

/// Y-RSC.4: upload a local symlink as a symlink (never its target's
/// content). The link travels entirely inside the file-list entry
/// (`S_IFLNK` mode + target string): the driver's
/// [`AerorsyncDriver::drive_upload_symlink`] skips the signature /
/// delta / data phases and the stock remote generator creates the link
/// from the flist.
///
/// Unix-only by construction: on non-Unix targets the function fails
/// closed with [`RsyncError::HardRejection`]. A soft error here would
/// re-route the transfer to the classic SFTP path, which follows the
/// link and silently materialises the target's content as a regular
/// file: the exact corruption this guard exists to prevent (mirror of
/// the module's `S_IFREG` non-Unix lesson, Z.4.3.f6).
#[allow(clippy::too_many_arguments)]
async fn do_upload_symlink<T>(
    transport: T,
    cancel: CancelHandle,
    local_path: &Path,
    remote_path: &str,
    metadata: &std::fs::Metadata,
    preamble_profile: PreambleProfile,
    progress: Option<crate::aerorsync::progress::ProgressSink>,
    start: Instant,
    preserve_xattrs: bool,
) -> Result<TransferReport, TransferError>
where
    T: RawRemoteShellTransport + 'static,
{
    #[cfg(not(unix))]
    {
        let _ = (
            transport,
            cancel,
            remote_path,
            metadata,
            preamble_profile,
            progress,
            start,
            preserve_xattrs,
        );
        // The tail expression of the function, not a `return`: with `unix`
        // off the block below is elided and this one is what the function
        // evaluates to.
        Err(TransferError::Hard {
            detail: format!(
                "symlink upload is not supported on this platform: {} is a symbolic link and \
             uploading it as a regular file would silently materialise its target's content",
                local_path.display()
            ),
        })
    }
    #[cfg(unix)]
    {
        let target_os = fs::read_link(local_path).await.map_err(TransferError::Io)?;
        let Some(target) = target_os.to_str().map(str::to_owned) else {
            // The file-list codec carries a target as raw bytes, but
            // AeroFTP uploads and creates links from UTF-8 targets only
            // (the download side refuses the same names, see
            // `create_symlink_atomic`). The refusal is a product policy,
            // and it stays hard: degrading to the classic path would
            // materialise the target's content instead of the link.
            return Err(TransferError::Hard {
                detail: format!(
                    "symlink target of {} is not valid UTF-8; AeroFTP uploads symlinks with UTF-8 targets only",
                    local_path.display()
                ),
            });
        };
        // rsync F_LENGTH convention for links: st_size == strlen(target).
        let target_len = target.len() as u64;
        let source_entry = build_source_entry(
            local_path,
            target_len,
            metadata,
            Vec::new(),
            Some(target),
            None,
            EffectiveMetadataFlags::product(false, preserve_xattrs),
        );
        check_source_xattrs(local_path, &source_entry)?;

        let mut driver = AerorsyncDriver::new(transport, cancel)
            .with_preamble_profile(preamble_profile)
            .with_progress_sink(progress);
        let warnings = new_warnings_sink();
        let mut collector = build_warning_collector(warnings.clone());

        let spec = RemoteCommandSpec::upload(remote_path)
            .with_xattrs(preserve_xattrs)
            .with_install_confirmation(true);
        // Symlink entries carry no ACL model even when the transport
        // opted into -A; the command flag stays off here because this
        // file is a link-only transfer.
        if let Err(e) = driver
            .drive_upload_symlink(spec, source_entry, &mut collector)
            .await
        {
            driver.close_stream().await;
            return Err(if driver.any_session_opened() {
                TransferError::Link { error: e }
            } else {
                TransferError::Native {
                    error: e,
                    committed: false,
                }
            });
        }
        let finished = driver.finish_session(&mut collector).await;
        if finished.is_err() {
            driver.close_stream().await;
        }
        let (upload_proof, remark) = driver.upload_result();
        let mut report = TransferReport {
            session: driver.session_stats().clone(),
            total_size: target_len,
            duration_ms: start.elapsed().as_millis() as u64,
            warnings: drain_warnings(warnings),
            upload_proof,
        };
        let remark = remark.map(|remark| format!("the file arrived, but {remark}"));
        report.warnings.extend(remark);
        finished
            .map(|()| report)
            .map_err(|error| TransferError::Link { error })
    }
}

// --- download flow -------------------------------------------------------

impl AerorsyncDeltaTransport {
    /// Single-shot download. Constructs a fresh `SshRemoteShellTransport`
    /// and an inert `CancelHandle` and delegates to [`do_download`]. The
    /// same helper is reused by `AerorsyncBatch::download` (W3.2b) with
    /// a long-lived transport that keeps an SSH session alive across N
    /// files and with a real shared cancel handle.
    pub(crate) async fn download_inner(
        &self,
        remote_path: &str,
        local_path: &Path,
        progress: Option<crate::aerorsync::progress::ProgressSink>,
    ) -> Result<TransferReport, TransferError> {
        let preamble_profile = PreambleProfile::for_host(&self.ssh_config.host);
        if self.ssh_config.prefers_russh_leg() {
            let transport = RusshSessionTransport::connect(self.ssh_config.clone())
                .await
                .map_err(|e| TransferError::Native {
                    error: e,
                    committed: false,
                })?;
            do_download(
                transport,
                CancelHandle::inert(),
                remote_path,
                local_path,
                preamble_profile,
                progress,
                self.preserve_xattrs,
                self.preserve_acls,
                self.fail_on_metadata_loss,
            )
            .await
        } else {
            // Its worker blocks in reads and writes, and sees a dropped transfer
            // only between two of them.
            let transport = SshRemoteShellTransport::new(self.ssh_config.clone());
            let cancel = transport.cancel_handle();
            let stop = cancel.clone();
            let dropped = EndIfDropped::new(move || stop.cancel());
            let result = do_download(
                transport,
                cancel,
                remote_path,
                local_path,
                preamble_profile,
                progress,
                self.preserve_xattrs,
                self.preserve_acls,
                self.fail_on_metadata_loss,
            )
            .await;
            dropped.ended();
            result
        }
    }

    /// What a classic download owes when this transport keeps remote
    /// metadata but no native session ran for the file: the policy alone,
    /// with nothing to bind the metadata. `None` when the transport keeps
    /// none.
    pub(crate) fn unknown_fallback_metadata(&self) -> Option<FallbackMetadata> {
        FallbackMetadata::for_policy(
            self.preserve_xattrs,
            self.preserve_acls,
            self.fail_on_metadata_loss,
            None,
        )
    }

    /// What a classic download owes when the delta path is not used for it
    /// by choice (error correction keeps a sync's downloads classic), with
    /// this transport to bind the metadata in a fresh native session. `None`
    /// when the transport keeps none.
    pub(crate) fn binding_fallback_metadata(&self) -> Option<FallbackMetadata> {
        FallbackMetadata::for_policy(
            self.preserve_xattrs,
            self.preserve_acls,
            self.fail_on_metadata_loss,
            Some(self.clone()),
        )
    }

    /// [`Self::download_inner`], plus on failure what a classic download
    /// that takes over owes the file ([`FallbackMetadata`]), with this
    /// transport to bind the metadata.
    pub(crate) async fn download_reporting_fallback(
        &self,
        remote_path: &str,
        local_path: &Path,
        progress: Option<crate::aerorsync::progress::ProgressSink>,
    ) -> (
        Result<TransferReport, TransferError>,
        Option<FallbackMetadata>,
    ) {
        let result = self.download_inner(remote_path, local_path, progress).await;
        let fallback = match &result {
            Ok(_) => None,
            Err(_) => FallbackMetadata::for_policy(
                self.preserve_xattrs,
                self.preserve_acls,
                self.fail_on_metadata_loss,
                Some(self.clone()),
            ),
        };
        (result, fallback)
    }
}

/// Discard the temporary of a streaming writer before bailing out of
/// [`do_download`] down a fallback-eligible path. The original target file is
/// never touched here. The writer removes the file itself, while it still
/// holds its claim.
pub(crate) async fn discard_streaming_temp(writer: StreamingAtomicWriter) {
    writer.discard().await;
}

/// What an upload whose session came to an end reports.
fn finish_upload(
    finished: Result<(), AerorsyncError>,
    report: TransferReport,
    committed: bool,
) -> Result<TransferReport, TransferError> {
    match finished {
        Ok(()) => Ok(report),
        Err(error) if error.kind == AerorsyncErrorKind::RemoteCommandFailed => {
            Err(TransferError::Unconfirmed { error })
        }
        Err(error) => Err(TransferError::Native { error, committed }),
    }
}

/// The error of a download that did not reach its end. A link the server was
/// sending never goes to the classic download: that one follows it, and would
/// save the content of its target as a regular file.
fn download_broke_off(
    error: AerorsyncError,
    committed: bool,
    entry: Option<&FileListEntry>,
) -> TransferError {
    if error.kind != AerorsyncErrorKind::Cancelled
        && entry.is_some_and(|entry| is_symlink_mode(entry.mode))
    {
        return TransferError::Hard {
            detail: format!("the symbolic link was not downloaded: {}", error.detail),
        };
    }
    TransferError::Native { error, committed }
}

/// Audit S1: is a peer-supplied symlink target safe to materialise on a
/// download? Safe means it stays within the link's own directory: an
/// absolute target, or a relative target whose lexical resolution rises
/// above the directory the link is created in, is refused. This is the
/// `--safe-links` policy applied by default, resolved lexically without
/// touching the filesystem (no TOCTOU, no following the link).
#[cfg(unix)]
fn symlink_target_is_safe(target: &str) -> bool {
    // The single-file link sits at the download root, so its directory is
    // the root itself: identical verdicts to the pre-tree behaviour.
    symlink_target_is_safe_in_root(std::path::Path::new(""), target)
}

/// Audit S1, tree form: is `target` safe for a symlink at relative path
/// `link_rel` inside the download root? The target is resolved lexically
/// against the link's own directory and must not rise above the download
/// ROOT (not just the link's directory): `a/b/l -> ../x` stays inside the
/// root and is allowed, while `l -> ../x` at the root is refused. Resolved
/// without touching the filesystem (no TOCTOU).
#[cfg(unix)]
pub(crate) fn symlink_target_is_safe_in_root(link_rel: &std::path::Path, target: &str) -> bool {
    use std::path::{Component, Path};
    let path = Path::new(target);
    if path.is_absolute() {
        return false;
    }
    let link_dir = link_rel.parent().unwrap_or_else(|| Path::new(""));
    let joined = link_dir.join(path);
    let mut depth: i64 = 0;
    for component in joined.components() {
        match component {
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    // Rose above the download root.
                    return false;
                }
            }
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            // Absolute markers are already rejected above; treat any
            // residual root/prefix as unsafe rather than guessing.
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

/// The whole-file checksum decision, pure, shared by the product layer and
/// the tree driver (B3.2). `algo` is the negotiated algorithm, `expected`
/// the trailer the peer sent, `actual` the digest recomputed in-tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WholeFileChecksumDecision {
    /// Digests agree.
    Match,
    /// Peer sent a checksum and the recomputed digest differs.
    Mismatch,
    /// The peer sent no whole-file checksum: nothing to verify.
    Absent,
    /// A checksum arrived but no digest could be recomputed (no resolved
    /// algorithm): never commit unverified.
    Unverifiable,
}

/// Decide the whole-file checksum outcome from its three inputs. Pure: no
/// I/O, no seed (rsync's file checksum is unseeded for every negotiable
/// algorithm, see the SEED note at the verify site).
pub(crate) fn decide_whole_file_checksum(
    algo: Option<&str>,
    expected: Option<&[u8]>,
    actual: Option<&[u8]>,
) -> WholeFileChecksumDecision {
    let Some(expected) = expected else {
        return WholeFileChecksumDecision::Absent;
    };
    if algo.is_none() {
        return WholeFileChecksumDecision::Unverifiable;
    }
    match actual {
        Some(actual) if actual == expected => WholeFileChecksumDecision::Match,
        Some(_) => WholeFileChecksumDecision::Mismatch,
        None => WholeFileChecksumDecision::Unverifiable,
    }
}

/// Y-RSC.4: materialise a downloaded symlink entry at `local_path` with
/// the create-at-temp-name + atomic-rename discipline of the regular
/// download path (a temp name → rename; the rename is the commit, so a
/// kill-9 mid-create leaves the original path untouched).
///
/// Every failure maps to [`RsyncError::HardRejection`] on purpose: a
/// soft error would send `transfer_with_delta` down the classic SFTP
/// fallback, which follows the remote link and silently materialises
/// the TARGET's content as a regular file: exactly the corruption this
/// path must never produce (the module's non-Unix `S_IFREG` lesson,
/// Z.4.3.f6). That is also why the non-Unix arm fails closed instead of
/// writing anything.
///
/// The symlink's own mtime is restored best-effort via `utimensat(...,
/// AT_SYMLINK_NOFOLLOW)`: mirror of rsync's `CAN_SET_SYMLINK_TIMES`
/// behaviour, where a failed time-set on a link is a warning, never a
/// transfer failure.
async fn create_symlink_atomic(
    entry: &FileListEntry,
    local_path: &Path,
    remote_path: &str,
) -> Result<(), TransferError> {
    create_symlink_atomic_with(entry, local_path, remote_path, || async {}).await
}

/// [`create_symlink_atomic`] with a step run between the link's creation
/// and its rename, so a test can act in between.
async fn create_symlink_atomic_with<Between>(
    entry: &FileListEntry,
    local_path: &Path,
    remote_path: &str,
    between: impl FnOnce() -> Between,
) -> Result<(), TransferError>
where
    Between: std::future::Future<Output = ()>,
{
    let Some(target) = entry.symlink_target.as_deref().filter(|t| !t.is_empty()) else {
        return Err(TransferError::Hard {
            detail: format!(
                "symlink entry for {} carries no target string; refusing to guess",
                remote_path
            ),
        });
    };
    // The wire carries the target as bytes. The product creates links from
    // UTF-8 targets only, the same policy as the upload side
    // (`do_upload_rejects_non_utf8_symlink_target_hard`); the driver
    // already refuses such a name before commit, so this is the second
    // line, not the first.
    let Ok(target) = std::str::from_utf8(target) else {
        return Err(TransferError::Hard {
            detail: format!(
                "symlink entry for {} has a target that is not UTF-8 ({}); refusing",
                remote_path,
                String::from_utf8_lossy(target)
            ),
        });
    };
    #[cfg(unix)]
    {
        // Audit S1: the target is peer-controlled. A hostile server can
        // otherwise make a download materialise a link to an absolute
        // path (/etc/passwd) or a parent traversal; creating the link
        // does not follow it, but a later write-through would. Refuse an
        // unsafe target fail-closed (mirror of rsync `--safe-links`), the
        // secure default for a client pulling from an untrusted peer.
        if !symlink_target_is_safe(target) {
            return Err(TransferError::Hard {
                detail: format!(
                    "symlink entry for {} has an unsafe target {} (absolute, or escaping the \
                 download directory); refusing (safe-links)",
                    remote_path, target
                ),
            });
        }
        // The download's own temporary was discarded just above. One found
        // now, of a delta or of another AeroFTP download, is another's:
        // removed when stale, and the commit is refused while a live one
        // holds it. Removed by name, it went from under that download, which
        // then failed at its rename.
        let others = [
            temp_path_for_streaming(local_path),
            temp_sibling(local_path, TEMP_SUFFIX),
        ];
        let removed = move || {
            others
                .iter()
                .try_for_each(|temp| remove_temp_unless_live(temp))
        };
        tokio::task::spawn_blocking(removed)
            .await
            .map_err(std::io::Error::other)
            .and_then(|removed| removed)
            .map_err(|e| TransferError::Hard {
                detail: format!(
                    "cannot commit symlink {} -> {}: {}",
                    local_path.display(),
                    target,
                    e
                ),
            })?;
        // The link is made under a name of its own, never at
        // a download's name: a writer that finds a link there removes it as
        // a leftover, and with this one removed between its creation and
        // its rename, the rename would publish that writer's temporary at
        // `local_path` in place of the link.
        let temp_path = temp_path_for(local_path);
        fs::symlink(target, &temp_path)
            .await
            .map_err(|e| TransferError::Hard {
                detail: format!(
                    "cannot create symlink temp {} -> {}: {}",
                    temp_path.display(),
                    target,
                    e
                ),
            })?;
        // Best-effort exactly as before: rsync treats a link whose
        // times cannot be set as a warning, never a transfer failure,
        // so a non-applied outcome is recorded and the transfer
        // continues. The outcome is consumed here only to keep it
        // observable instead of silent.
        let times_outcome =
            set_symlink_times_best_effort(&temp_path, entry.mtime, entry.mtime_nsec.unwrap_or(0));
        if !times_outcome.applied() {
            tracing::debug!(
                "create_symlink_atomic: link mtime not applied to {}: {:?}",
                local_path.display(),
                times_outcome
            );
        }
        between().await;
        let (from, to) = (temp_path.clone(), local_path.to_path_buf());
        let published =
            publish_through_gate(&temp_path, local_path, || std::fs::rename(from, to)).await;
        if let Err(e) = published {
            let _ = fs::remove_file(&temp_path).await;
            return Err(TransferError::Hard {
                detail: format!(
                    "cannot commit symlink {} -> {}: {}",
                    local_path.display(),
                    target,
                    e
                ),
            });
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (local_path, between);
        Err(TransferError::Hard {
            detail: format!(
                "remote {} is a symbolic link (target {}); symlink creation is not supported on \
             this platform and downloading the target's content in its place would be silent \
             corruption",
                remote_path, target
            ),
        })
    }
}

/// What [`set_symlink_times_best_effort`] actually did, so that "I
/// applied the time" is distinguishable from "I gave up and carried
/// on".
///
/// The production caller stays best-effort and ignores the difference
/// (see the call site in [`create_symlink_atomic`]); returning the
/// outcome changes nothing at runtime, it only makes a previously
/// silent path OBSERVABLE. That is what lets a test pin the behaviour
/// without either asserting blind (flaky on a filesystem that cannot
/// date a link) or hiding the check behind a platform `cfg`/skip, which
/// would remove the verification rather than perform it. Same reasoning
/// as `RSNP_TEST_REAL_REQUIRED=1` and the xattr probe elsewhere in this
/// module.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SymlinkTimesOutcome {
    /// `utimensat` returned 0: the link itself now carries the mtime.
    Applied,
    /// The kernel or the filesystem cannot date a link at all (`ENOSYS`
    /// on a kernel without `utimensat`, `EOPNOTSUPP` on a filesystem
    /// that ignores `AT_SYMLINK_NOFOLLOW`). Kept apart from a genuine
    /// failure: nothing was wrong with what we asked for.
    Unsupported(i32),
    /// `utimensat` failed for any other reason; carries the errno.
    Failed(i32),
    /// The path held an interior NUL, so no syscall was ever attempted.
    InvalidPath,
}

#[cfg(unix)]
impl SymlinkTimesOutcome {
    /// True only when the link itself now carries the requested mtime.
    pub(super) fn applied(self) -> bool {
        matches!(self, Self::Applied)
    }

    /// The errno explaining a non-applied outcome, when the syscall
    /// actually ran.
    fn errno(self) -> Option<i32> {
        match self {
            Self::Applied | Self::InvalidPath => None,
            Self::Unsupported(errno) | Self::Failed(errno) => Some(errno),
        }
    }
}

/// Best-effort `lutimes` equivalent: set the mtime of the link ITSELF
/// (never the target) via `utimensat(AT_FDCWD, path, times,
/// AT_SYMLINK_NOFOLLOW)`. Failure is logged at debug level and never
/// propagated, mirroring rsync's warning-only handling when symlink
/// times cannot be set; the outcome is RETURNED rather than swallowed
/// so callers and tests can tell the two apart (see
/// [`SymlinkTimesOutcome`]).
#[cfg(unix)]
fn set_symlink_times_best_effort(
    path: &Path,
    mtime_secs: i64,
    mtime_nsec: i32,
) -> SymlinkTimesOutcome {
    symlink_times_at(libc::AT_FDCWD, path, mtime_secs, mtime_nsec)
}

/// [`set_symlink_times_best_effort`] on the link `name` of the directory
/// `dir`, reached through its handle.
#[cfg(unix)]
pub(super) fn set_symlink_times_at(
    dir: &impl std::os::fd::AsRawFd,
    name: &Path,
    mtime_secs: i64,
    mtime_nsec: i32,
) -> SymlinkTimesOutcome {
    symlink_times_at(dir.as_raw_fd(), name, mtime_secs, mtime_nsec)
}

#[cfg(unix)]
fn symlink_times_at(
    dir: std::os::fd::RawFd,
    path: &Path,
    mtime_secs: i64,
    mtime_nsec: i32,
) -> SymlinkTimesOutcome {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return SymlinkTimesOutcome::InvalidPath;
    };
    let times = [
        // atime: leave untouched.
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
        libc::timespec {
            tv_sec: mtime_secs as libc::time_t,
            // The peer's number: out of range is zero, never one of the
            // special values that mean "now" or "leave it".
            tv_nsec: if (0..1_000_000_000).contains(&mtime_nsec) {
                mtime_nsec as _
            } else {
                0
            },
        },
    ];
    // SAFETY: `c_path` is a valid NUL-terminated path and `times` is a
    // valid 2-element timespec array for the whole call.
    let rc = unsafe {
        libc::utimensat(
            dir,
            c_path.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        return SymlinkTimesOutcome::Applied;
    }
    let errno = std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or_default();
    let outcome = match errno {
        libc::ENOSYS | libc::EOPNOTSUPP => SymlinkTimesOutcome::Unsupported(errno),
        _ => SymlinkTimesOutcome::Failed(errno),
    };
    if let Some(errno) = outcome.errno() {
        tracing::debug!(
            "set_symlink_times_best_effort: utimensat({}) failed: {}",
            path.display(),
            std::io::Error::from_raw_os_error(errno)
        );
    }
    outcome
}

/// CLAUDE-AV-B3-12: `AsyncWrite` shim that xxh3-128s every byte on its
/// way to the inner writer, so [`do_download`] can check the
/// reconstruction against the sender's whole-file trailer without a
/// second read pass over the temp file.
///
/// Wrapping the sink (rather than threading a hasher down through
/// `apply_delta_streaming`) keeps the driver and the engine adapter
/// untouched: the reconstruction is exactly the byte sequence the writer
/// accepts, in order, so hashing here is equivalent by construction and
/// stays O(1) in memory.
struct HashingWriter<'a, W> {
    inner: &'a mut W,
    hasher: Xxh3Default,
}

impl<'a, W> HashingWriter<'a, W> {
    fn new(inner: &'a mut W) -> Self {
        Self {
            inner,
            hasher: Xxh3Default::new(),
        }
    }

    fn digest128(&self) -> u128 {
        self.hasher.digest128()
    }
}

impl<W> AsyncWrite for HashingWriter<'_, W>
where
    W: AsyncWrite + Unpin + Send,
{
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let me = self.get_mut();
        let result = Pin::new(&mut *me.inner).poll_write(cx, buf);
        // Hash exactly the prefix the inner writer accepted. A short
        // write that hashed the whole `buf` would silently desynchronise
        // the digest from the bytes actually on disk, turning the guard
        // into a source of false corruption reports.
        if let Poll::Ready(Ok(n)) = &result {
            me.hasher.update(&buf[..*n]);
        }
        result
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let me = self.get_mut();
        Pin::new(&mut *me.inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let me = self.get_mut();
        Pin::new(&mut *me.inner).poll_shutdown(cx)
    }
}

/// Render a wire checksum for an operator-facing error string.
fn hex_checksum(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// Module-private download core extracted from `download_inner` in P3-T01
/// W3.2(a). Behavior byte-identical to the pre-W3.2 single-shot path:
/// baseline read + FileBaseline/MemoryBaseline pick + StreamingAtomicWriter
/// open + driver drive + finish_session + writer.finalize + stats build.
///
/// Like [`do_upload`], the function accepts the remote-shell transport and
/// cancel handle as parameters so the session-reuse batch (W3.2b) can pass
/// a long-lived transport instead of allocating a fresh SSH session per
/// file. Pinned by `cargo test --features aerorsync --lib aerorsync::`
/// 453/453.
#[allow(clippy::too_many_arguments)]
async fn do_download<T>(
    transport: T,
    cancel: CancelHandle,
    remote_path: &str,
    local_path: &Path,
    preamble_profile: PreambleProfile,
    progress: Option<crate::aerorsync::progress::ProgressSink>,
    preserve_xattrs: bool,
    preserve_acls: bool,
    fail_on_metadata_loss: bool,
) -> Result<TransferReport, TransferError>
where
    T: RawRemoteShellTransport + 'static,
{
    let start = Instant::now();
    if preserve_acls {
        crate::aerorsync::acl_fs::ensure_linux_acl_support().map_err(|e| TransferError::Hard {
            detail: e.to_string(),
        })?;
    }
    // Y-RSC.5: open a streaming baseline only (no bulk `fs::read`).
    // Signatures and CopyBlock reconstruction both use
    // `BaselineSource::read_block`, so peak RAM is O(block_size) plus
    // the writer buffer. Reconstruction streams into a
    // `StreamingAtomicWriter` opened below.
    //
    // U-03: distinguish `NotFound` (legitimate empty baseline) from
    // every other `io::Error`. Before the fix, `unwrap_or_default()`
    // silently masked `PermissionDenied`, `EIO`, symlink loops, etc.
    // into "empty baseline", degrading the delta path to a full
    // download while hiding the underlying error from the user.
    //
    // U-09: capture the pre-existing mode so we can restore it on
    // the temp file before the atomic rename, preserving
    // perms / setuid / readonly across the in-place update.
    let baseline_mode = existing_mode_if_any(local_path).await;
    let mut baseline: Box<dyn BaselineSource + Send> = match fs::metadata(local_path).await {
        Ok(meta) if meta.is_file() => match FileBaseline::open(local_path).await {
            Ok(fb) => Box::new(fb),
            Err(error) => {
                return Err(TransferError::Soft {
                    detail: format!(
                        "native fallback: cannot open streaming baseline {}: {}",
                        local_path.display(),
                        error
                    ),
                });
            }
        },
        Ok(_) => {
            // Directory / special file: same class as a non-NotFound
            // read failure under the old bulk path (fs::read would have
            // rejected these). Surface rather than silently full-download.
            return Err(TransferError::Soft {
                detail: format!(
                    "native fallback: local baseline {} is not a regular file",
                    local_path.display()
                ),
            });
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Legitimate empty baseline: target file does not exist
            // yet. Classic full-download semantics via the native
            // delta pipeline. Empty MemoryBaseline: no CopyBlocks
            // against an empty signature set, but the trait object is
            // still required by the streaming entry-point signature.
            Box::new(MemoryBaseline::new(Vec::new()))
        }
        Err(error) => {
            // Any other metadata failure must surface, not silently
            // degrade to full-size delta. Pre-commit classification
            // routes this through classic fallback with a visible
            // reason in the stderr string.
            return Err(TransferError::Soft {
                detail: format!(
                    "native fallback: cannot inspect local baseline {}: {}",
                    local_path.display(),
                    error
                ),
            });
        }
    };

    // Open the `<target>.aerodelta.aerotmp` sink before the SSH session so a
    // failure here surfaces as a pre-commit error (no wire bytes
    // exchanged, no `local_committed=true` invariant tripped).
    let mut writer =
        StreamingAtomicWriter::new(local_path)
            .await
            .map_err(|e| TransferError::Soft {
                detail: format!(
                    "native fallback: cannot open streaming temp file for {}: {}",
                    local_path.display(),
                    e
                ),
            })?;

    let mut driver = AerorsyncDriver::new(transport, cancel)
        .with_preamble_profile(preamble_profile)
        .with_progress_sink(progress);
    let adapter = CurrentDeltaSyncBridge::new();
    let warnings = new_warnings_sink();
    let mut collector = build_warning_collector(warnings.clone());

    // B.1: production dispatch talks to stock `rsync --server --sender`
    // with the product flag profile (`-ltp...`).
    // B3/B2: `-X`/`-A` ride on the same switches as local metadata apply.
    let spec = RemoteCommandSpec::download(remote_path)
        .with_xattrs(preserve_xattrs)
        .with_acls(preserve_acls);
    // CLAUDE-AV-B3-12: hash the reconstruction as it streams to disk so
    // the whole-file trailer can be checked below. The shim borrows
    // `writer` only for the drive; the digest outlives the scope so
    // `writer` is free again for the guards and the commit.
    let (drive_res, reconstructed_digest) = {
        let mut hashing_writer = HashingWriter::new(&mut writer);
        let res = driver
            .drive_download_through_delta_streaming(
                spec,
                &mut *baseline,
                &mut hashing_writer,
                &adapter,
                &mut collector,
            )
            .await;
        (res, hashing_writer.digest128())
    };
    if let Err(e) = drive_res {
        // Abandon path. A delta failure here (transient transport error,
        // early channel close, etc.) maps to `DeltaSyncResult::fallback`
        // and the caller re-runs the classic SFTP download. The original
        // `local_path` is untouched (no rename).
        let mapped = download_broke_off(e, driver.committed(), driver.downloaded_entry());
        driver.close_stream().await;
        discard_streaming_temp(writer).await;
        return Err(mapped);
    }
    // The server's exit status is judged after the checks below: rsync gives
    // the same one for a file it could not read and for an attribute alone.
    let mut remote_end = None;
    let mut remote_warning = None;
    if let Err(e) = driver.finish_session(&mut collector).await {
        if e.kind == AerorsyncErrorKind::RemoteCommandFailed {
            remote_end = Some(e);
        } else {
            // Same abandon-path reasoning as the `drive_res` arm above: clear
            // the orphan temp before the classic fallback re-opens it.
            let mapped = download_broke_off(e, driver.committed(), driver.downloaded_entry());
            driver.close_stream().await;
            discard_streaming_temp(writer).await;
            return Err(mapped);
        }
    }

    let file_size = writer.bytes_written();

    let remote_entry = driver.downloaded_entry().cloned();
    // Y-RSC.4: a symlink entry has no signature/delta/data phases: the
    // driver returned right after the flist and nothing reached the
    // streaming writer. Discard the (empty) temp and materialise the
    // link itself; every guard below (size, checksum, finalize) is
    // file-content machinery that does not apply to links.
    if let Some(ref entry) = remote_entry {
        if is_symlink_mode(entry.mode) {
            let stats_snapshot = driver.session_stats().clone();
            discard_streaming_temp(writer).await;
            // No checksum vouches for a link, so a status other than 0 refuses
            // it. An end without a status does not: libssh2 cannot tell one from
            // status 0, and there every link would be refused.
            if let Some(e) = remote_end {
                if e.transport_class != Some(TransportErrorClass::NoExitStatus) {
                    return Err(download_broke_off(e, driver.committed(), Some(entry)));
                }
            }
            create_symlink_atomic(entry, local_path, remote_path).await?;
            let duration_ms = start.elapsed().as_millis() as u64;
            let warnings = drain_warnings(warnings);
            return Ok(TransferReport {
                session: stats_snapshot,
                total_size: entry.size.max(0) as u64,
                duration_ms,
                warnings,
                upload_proof: None,
            });
        }
    }
    let preserve_mode = remote_entry
        .as_ref()
        .map(|entry| entry.mode)
        .or(baseline_mode);
    // `StreamingAtomicWriter::finalize` takes `(i64, u32)` for
    // (mtime_secs, mtime_nsecs); rsync wire entries carry the
    // sub-second part as `Option<i32>` (None = NSEC absent / 0).
    // Cast through `u32` matching the bulk path (`write_atomic_chunked`
    // does the same internally via `mtime_nsec.unwrap_or(0)`).
    let preserve_mtime = remote_entry
        .as_ref()
        .map(|entry| (entry.mtime, entry.mtime_nsec.unwrap_or(0).max(0) as u32));
    if remote_entry.is_none() {
        tracing::warn!(
            "native rsync download completed without remote file metadata; preserving local baseline mode only"
        );
    }

    // Completeness guard. The remote file list carries the authoritative
    // size. Some embedded rsync servers (e.g. WD MyCloud's custom firmware,
    // proto 31) close the SSH channel BEFORE the trailing NDX_DONE marker;
    // `read_trailing_ndx_done` then accepts that early close as a clean EOF
    // and we would otherwise commit a silently truncated reconstruction as a
    // successful delta download. Refuse to commit a short file: discard the
    // temp and return a transfer error so `transfer_with_delta` folds it into
    // `DeltaSyncResult::fallback` and the caller re-runs the classic SFTP
    // download (proven correct on these servers). The original
    // target file is never touched (no rename happened).
    if let Some(ref entry) = remote_entry {
        // `file_size` is u64 (bytes written); rsync `entry.size` is i64.
        if entry.size < 0 || file_size != entry.size as u64 {
            let stderr = format!(
                "delta reconstruction incomplete: {} of {} bytes for {} \
                 (remote closed before completion); falling back to classic download",
                file_size, entry.size, remote_path
            );
            discard_streaming_temp(writer).await;
            return Err(TransferError::Soft { detail: stderr });
        }
    }

    // Whole-file checksum guard (CLAUDE-AV-B3-12 / CLAUDE-AV-B3-14). The
    // size guard above only catches truncation; it cannot see corruption.
    // rsync closes the delta stream with the sender's strong checksum over
    // the WHOLE reconstructed file (`match.c::match_sums` →
    // `sum_init(xfer_sum_nni, checksum_seed)` … `sum_end(sender_file_sum)`
    // → `write_buf(f, sender_file_sum, xfer_sum_len)`). We already
    // received and stored that trailer and then never looked at it, so a
    // weak-hash false match in `engine_adapter::find_match` reconstructed
    // wrong bytes and reported success. Verifying it also catches the
    // sender's deliberate bad-checksum signal: on a source read error
    // `match.c` intentionally transmits an all-zero sum so the receiver
    // refuses the file.
    //
    // INTEROP: run ONLY for algorithms we can recompute in-tree (xxh128
    // via the streaming `HashingWriter`; xxh3/xxh64/md5/md4/sha1 via a
    // page-cache re-read of the temp). Named unsupported winners
    // (sha256, sha512, none, ...) are rejected at preamble time, so this
    // match never has to invent a digest. A peer that negotiates nothing
    // (rsync 3.1.x) reads as md5 through `effective_checksum_algo`: before
    // 2026-09-24 it read as `None` here and its trailer went unverified.
    // No resolved algorithm refuses the commit: the preamble already turns
    // such a session away, so that arm is a second lock, not a path.
    //
    // HASHER DESIGN (CLAUDE-AV-B3-14): `HashingWriter` is constructed
    // BEFORE the drive, but the negotiated algo is only known AFTER it
    // (the preamble is exchanged inside the drive). We keep the streaming
    // xxh3 shim always-on for the xxh128 fast path (zero extra I/O), and
    // only when md5 wins do we re-hash the just-written temp from disk.
    // That second read is a page-cache hit on typical workloads (see
    // `compute_xxh128_file_streaming`); dual-hashing every download would
    // throttle the xxh128 path at md5 disk speed for no gain.
    //
    // SEED: rsync's FILE checksum is UNSEEDED for every negotiable
    // algorithm, md4 and sha1 included. `checksum.c::sum_init` calls
    // `XXH3_128bits_reset` / `md5_begin` / `mdfour_begin` (or
    // `EVP_DigestInit_ex(..., NULL)` under OpenSSL) and ignores its
    // `seed` argument; the only seeded trailers are the legacy
    // `CSUM_MD4_OLD/BUSTED/ARCHAIC` variants, which name negotiation can
    // never select (the negotiated "md4" is the modern `CSUM_MD4`). The
    // per-BLOCK checksum does seed via `get_checksum2`. Our sender
    // mirrors that asymmetry already, so `checksum_seed` must NOT enter
    // here: feeding it in would break against real rsync AND against our
    // own server.
    match driver.effective_checksum_algo() {
        Some(XXH128_ALGO_NAME) => {
            if let Some(expected) = driver.received_file_checksum() {
                let actual = xxh128_wire_bytes(reconstructed_digest);
                if decide_whole_file_checksum(
                    driver.effective_checksum_algo(),
                    Some(expected),
                    Some(&actual),
                ) == WholeFileChecksumDecision::Mismatch
                {
                    let stderr = format!(
                        "delta reconstruction checksum mismatch for {}: sender sent xxh128 {}, \
                         reconstruction hashes to {} ({} bytes); falling back to classic download",
                        remote_path,
                        hex_checksum(expected),
                        hex_checksum(&actual),
                        file_size
                    );
                    discard_streaming_temp(writer).await;
                    return Err(TransferError::Soft { detail: stderr });
                }
            }
        }
        // Non-xxh128 peers. Re-read the temp (flushed) rather than
        // dual-hash during the drive; see HASHER DESIGN above.
        Some(
            algo @ (MD5_ALGO_NAME | XXH3_ALGO_NAME | XXH64_ALGO_NAME | MD4_ALGO_NAME
            | SHA1_ALGO_NAME),
        ) => {
            if let Some(expected) = driver.received_file_checksum() {
                if let Err(e) = writer.flush().await {
                    let stderr = format!(
                        "delta reconstruction checksum flush failed for {}: {}; \
                         falling back to classic download",
                        remote_path, e
                    );
                    discard_streaming_temp(writer).await;
                    return Err(TransferError::Soft { detail: stderr });
                }
                let actual = match algo {
                    MD5_ALGO_NAME => compute_md5_file_streaming(writer.temp_path()).await,
                    XXH3_ALGO_NAME => compute_xxh3_file_streaming(writer.temp_path()).await,
                    XXH64_ALGO_NAME => compute_xxh64_file_streaming(writer.temp_path()).await,
                    MD4_ALGO_NAME => compute_md4_file_streaming(writer.temp_path()).await,
                    SHA1_ALGO_NAME => compute_sha1_file_streaming(writer.temp_path()).await,
                    _ => unreachable!("match arm restricts the negotiated checksum algorithm"),
                };
                let actual = match actual {
                    Ok(v) => v,
                    Err(e) => {
                        let stderr = format!(
                            "delta reconstruction checksum re-read failed for {}: {}; \
                             falling back to classic download",
                            remote_path, e
                        );
                        discard_streaming_temp(writer).await;
                        return Err(TransferError::Soft { detail: stderr });
                    }
                };
                if decide_whole_file_checksum(
                    driver.effective_checksum_algo(),
                    Some(expected),
                    Some(&actual),
                ) == WholeFileChecksumDecision::Mismatch
                {
                    let stderr = format!(
                        "delta reconstruction checksum mismatch for {}: sender sent {} {}, \
                         reconstruction hashes to {} ({} bytes); falling back to classic download",
                        remote_path,
                        algo,
                        hex_checksum(expected),
                        hex_checksum(&actual),
                        file_size
                    );
                    discard_streaming_temp(writer).await;
                    return Err(TransferError::Soft { detail: stderr });
                }
            }
        }
        other => {
            // Not reachable after a successful preamble: a session without a
            // resolved algorithm is refused there (`resolved_file_checksum_kind`),
            // and a named unsupported winner too. Should that ever change, the
            // reconstruction is not committed unverified.
            let stderr = format!(
                "delta reconstruction of {} has no resolved checksum algorithm ({:?}); \
                 refusing to commit it unverified, falling back to classic download",
                remote_path, other
            );
            discard_streaming_temp(writer).await;
            return Err(TransferError::Soft { detail: stderr });
        }
    }

    if let Some(error) = remote_end {
        let no_status = error.transport_class == Some(TransportErrorClass::NoExitStatus);
        // Every mismatch has returned above: a checksum that came did match.
        if !no_status && driver.received_file_checksum().is_none() {
            let committed = driver.committed();
            discard_streaming_temp(writer).await;
            return Err(TransferError::Native { error, committed });
        }
        // Some servers close without a status, and the content is verified.
        if !no_status {
            remote_warning = Some(format!("the file arrived, but {}", error.detail));
        }
    }

    // B3 / X.4: xattrs must land on the temp file before rename so a
    // kill-9 never leaves a visible target without its metadata.
    let apply_xattrs = match remote_entry.as_ref().and_then(|e| e.xattrs.as_ref()) {
        Some(crate::aerorsync::real_wire::XattrWireEntry::Literal(pairs)) if preserve_xattrs => {
            Some(pairs.clone())
        }
        // A back-reference is refused by the driver at decode time with
        // the same XattrAbbrevUnsupported as before this change, so it
        // cannot reach the commit path; keep that verdict if one ever does.
        Some(crate::aerorsync::real_wire::XattrWireEntry::Reference(i)) => {
            return Err(TransferError::Hard {
                detail: format!(
                    "xattr back-reference {} reached the commit path",
                    *i as i64 + 1
                ),
            });
        }
        _ => None,
    };
    let apply_acls = if preserve_acls {
        let entry = remote_entry.as_ref().ok_or_else(|| TransferError::Hard {
            detail: "session negotiated -A but the download finished without a file-list entry"
                .into(),
        })?;
        let acls = entry.acls.as_ref().ok_or_else(|| TransferError::Hard {
            detail: "session negotiated -A but the file-list entry carries no access ACL".into(),
        })?;
        crate::aerorsync::acl_fs::access_literal(acls).map_err(|e| TransferError::Hard {
            detail: e.to_string(),
        })?;
        Some(acls.clone())
    } else {
        None
    };

    // Atomic commit: flush + sync_all + fchmod + ACL + set_mtime +
    // xattrs + rename. ACL failures are HardRejection (not classic
    // fallback) so a committed protocol cannot lose metadata silently.
    let xattr_warnings = writer
        .finalize(
            preserve_mode,
            preserve_mtime,
            apply_xattrs,
            apply_acls,
            fail_on_metadata_loss,
        )
        .await
        .map_err(map_write_atomic_error)?;

    let duration_ms = start.elapsed().as_millis() as u64;
    let mut warnings = drain_warnings(warnings);
    warnings.extend(xattr_warnings);
    warnings.extend(remote_warning);
    Ok(TransferReport {
        session: driver.session_stats().clone(),
        total_size: file_size,
        duration_ms,
        warnings,
        upload_proof: None,
    })
}

// --- batch (W3.2(b2)) -----------------------------------------------------

/// P3-T01 W3.2(b2): concrete [`DeltaBatch`] impl backed by russh.
///
/// Holds a single [`RusshSessionTransport`] for the lifetime of the
/// batch. `share_session()` per file gives the driver a transport view
/// that points at the same SSH session, so N files cost 1 handshake +
/// N channel-exec opens (vs. N full handshakes on the single-shot
/// path). [`do_upload`] / [`do_download`] are reused unchanged: the
/// batch is the same wire semantics, fewer handshakes.
pub struct AerorsyncBatch {
    transport: RusshSessionTransport,
    /// Cooperative cancel handle exposed via [`DeltaBatch::cancel`].
    /// Cloned per-file into the driver so a cancel mid-file unwinds
    /// via the existing `CancelHandle` paths.
    cancel: CancelHandle,
    min_file_size: u64,
    files_transferred: AtomicU64,
    bytes_on_wire: AtomicU64,
    /// Mirrors the `cancel` flag so [`finalize`] can populate
    /// `BatchStats.partial`.
    ///
    /// [`finalize`]: DeltaBatch::finalize
    cancel_observed: Arc<AtomicBool>,
    /// R3: the xattr negotiation of the transport that opened this batch.
    /// Held here because the batch path calls `do_upload`/`do_download`
    /// directly and would otherwise hard-code the flags off, dropping the
    /// attributes of a caller that asked for them without a warning.
    preserve_xattrs: bool,
    preserve_acls: bool,
    /// Companion of `preserve_xattrs` (X.5): turns an ENOTSUP warning into
    /// a hard error. Carried for the same reason.
    fail_on_metadata_loss: bool,
    /// The transport that opened this batch, handed to the record of a
    /// download that fails so the classic download that takes over can bind
    /// the metadata ([`FallbackMetadata::bind`]). `None` for a batch built
    /// without one (tests): the record then carries the policy alone.
    binder: Option<AerorsyncDeltaTransport>,
}

impl AerorsyncBatch {
    pub(crate) fn new(
        transport: RusshSessionTransport,
        min_file_size: u64,
        preserve_xattrs: bool,
        preserve_acls: bool,
        fail_on_metadata_loss: bool,
    ) -> Self {
        let flag = Arc::new(AtomicBool::new(false));
        Self {
            transport,
            cancel: CancelHandle::new(flag.clone(), None),
            min_file_size,
            files_transferred: AtomicU64::new(0),
            bytes_on_wire: AtomicU64::new(0),
            cancel_observed: flag,
            preserve_xattrs,
            preserve_acls,
            fail_on_metadata_loss,
            binder: None,
        }
    }

    /// Hand `transport` to the record of each download that fails
    /// ([`Self::download_file_reporting_fallback`]).
    pub(crate) fn with_binder(mut self, transport: AerorsyncDeltaTransport) -> Self {
        self.binder = Some(transport);
        self
    }

    /// Reconnect the shared SSH session, retrying with exponential
    /// backoff so the call survives a brief outage (typically the
    /// 1-10s window an SSH daemon needs to come back after a network
    /// blip, a firewall rule pulse, or a sshd restart).
    ///
    /// The schedule is `0ms, 200ms, 500ms, 1s, 2s, 4s` (cumulative
    /// ~7.7s, 6 attempts). The first attempt fires immediately, which
    /// is the right call when the outage is already over by the time
    /// the classifier sees the channel drop. Each subsequent attempt
    /// waits a bit longer, so the worst case is bounded but the
    /// happy-path latency is unchanged.
    ///
    /// Z.1.2 lane 2026-05-14: the bare single-attempt `reconnect()`
    /// landed inside a 4s iptables REJECT pulse and tripped 63/63
    /// retries with `Connection refused`. With the staircase schedule
    /// every retry attempt completes within the outage window of a
    /// typical pulse, so the batch can finish its file list with a
    /// single SSH session re-handshake.
    ///
    /// Cancellation: each sleep is awaited as a cooperative point,
    /// and after each failed attempt we re-check the cancel flag so a
    /// `Ctrl+C` during a long backoff returns promptly with the most
    /// recent transport error.
    async fn reconnect_with_backoff(&self) -> Result<(), AerorsyncError> {
        const DELAYS_MS: &[u64] = &[0, 200, 500, 1000, 2000, 4000];
        let mut last_err: Option<AerorsyncError> = None;
        for (i, delay_ms) in DELAYS_MS.iter().enumerate() {
            if self.cancel_observed.load(Ordering::SeqCst) {
                return Err(last_err.unwrap_or_else(|| {
                    AerorsyncError::cancelled(
                        "reconnect_with_backoff: cancelled before any attempt",
                    )
                }));
            }
            if *delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(*delay_ms)).await;
            }
            match self.transport.reconnect().await {
                Ok(()) => {
                    if i > 0 {
                        tracing::info!(
                            "AerorsyncBatch reconnect succeeded on attempt {}/{}",
                            i + 1,
                            DELAYS_MS.len()
                        );
                    }
                    return Ok(());
                }
                Err(e) => {
                    tracing::debug!(
                        "AerorsyncBatch reconnect attempt {}/{} failed: {}",
                        i + 1,
                        DELAYS_MS.len(),
                        e
                    );
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            AerorsyncError::transport("reconnect_with_backoff: no attempts made (empty schedule)")
        }))
    }
}

impl AerorsyncBatch {
    /// Batch upload of one file, crate-owned outcome. The retry
    /// decision is the crate's own
    /// [`TransferError::is_transient_channel_drop`]; the application
    /// adapter renders the result. A file that is dropped in mid transfer
    /// closes the batch: its session is not used again.
    pub(crate) async fn upload_file(
        &self,
        local_path: &Path,
        remote_path: &str,
    ) -> Result<TransferReport, TransferError> {
        let dropped = EndIfDropped::new(|| self.cancel_batch());
        let result = self.upload_with_retry(local_path, remote_path).await;
        dropped.ended();
        result
    }

    async fn upload_with_retry(
        &self,
        local_path: &Path,
        remote_path: &str,
    ) -> Result<TransferReport, TransferError> {
        // Z.1.2 - single retry budget on transient SSH channel drops.
        // The first attempt uses the existing shared session; if it
        // fails with a transient I/O error or a `TransferFailed` whose
        // stderr matches the channel-drop allowlist, we re-authenticate
        // via `RusshSessionTransport::reconnect()` and retry the file
        // exactly once. Hard rejections (host-key mismatch, auth
        // refused, cancel) always propagate without retry.
        tracing::debug!(
            "AerorsyncBatch::upload entered for {} (sessions_so_far={})",
            remote_path,
            self.transport.handshake_count()
        );
        let preamble_profile = PreambleProfile::for_host(self.transport.endpoint_host());
        let first = do_upload(
            self.transport.share_session(),
            self.cancel.clone(),
            local_path,
            remote_path,
            self.min_file_size,
            preamble_profile.clone(),
            None,
            self.preserve_xattrs,
            self.preserve_acls,
        )
        .await;
        if let Err(ref e) = first {
            tracing::debug!(
                "AerorsyncBatch::upload: first attempt errored on {} → variant={} transient={}",
                remote_path,
                e.variant_name(),
                e.is_transient_channel_drop()
            );
        }
        let report = match first {
            Ok(report) => report,
            Err(err) if err.is_transient_channel_drop() => {
                tracing::warn!(
                    "AerorsyncBatch::upload: transient drop on {} ({}); attempting reconnect",
                    remote_path,
                    err
                );
                if let Err(reconnect_err) = self.reconnect_with_backoff().await {
                    tracing::error!(
                        "AerorsyncBatch::upload: reconnect failed for {} after backoff: {}",
                        remote_path,
                        reconnect_err
                    );
                    // Propagate the ORIGINAL transfer error rather than
                    // the reconnect error so journals and callers
                    // diagnose the right symptom.
                    return Err(err);
                }
                do_upload(
                    self.transport.share_session(),
                    self.cancel.clone(),
                    local_path,
                    remote_path,
                    self.min_file_size,
                    preamble_profile,
                    None,
                    self.preserve_xattrs,
                    self.preserve_acls,
                )
                .await
                .map_err(|second| second.after_first_attempt(err))?
            }
            Err(err) => return Err(err),
        };
        self.files_transferred.fetch_add(1, Ordering::SeqCst);
        let on_wire = report
            .session
            .bytes_sent
            .saturating_add(report.session.bytes_received);
        self.bytes_on_wire.fetch_add(on_wire, Ordering::SeqCst);
        Ok(report)
    }

    /// [`Self::download_file`], plus on failure what a classic download that
    /// takes over owes the file ([`FallbackMetadata`]), with the transport
    /// that opened the batch to bind the metadata.
    pub(crate) async fn download_file_reporting_fallback(
        &self,
        remote_path: &str,
        local_path: &Path,
    ) -> (
        Result<TransferReport, TransferError>,
        Option<FallbackMetadata>,
    ) {
        let result = self.download_file(remote_path, local_path).await;
        let fallback = match &result {
            Ok(_) => None,
            Err(_) => FallbackMetadata::for_policy(
                self.preserve_xattrs,
                self.preserve_acls,
                self.fail_on_metadata_loss,
                self.binder.clone(),
            ),
        };
        (result, fallback)
    }

    /// Batch download of one file, crate-owned outcome. Mirror of
    /// [`AerorsyncBatch::upload_file`].
    pub(crate) async fn download_file(
        &self,
        remote_path: &str,
        local_path: &Path,
    ) -> Result<TransferReport, TransferError> {
        let dropped = EndIfDropped::new(|| self.cancel_batch());
        let result = self.download_with_retry(remote_path, local_path).await;
        dropped.ended();
        result
    }

    async fn download_with_retry(
        &self,
        remote_path: &str,
        local_path: &Path,
    ) -> Result<TransferReport, TransferError> {
        // Z.1.2 - symmetric retry budget on the download leg. Reconnect
        // semantics match the upload branch above; see the matching
        // comment for the classification rules.
        tracing::debug!(
            "AerorsyncBatch::download entered for {} (sessions_so_far={})",
            remote_path,
            self.transport.handshake_count()
        );
        let preamble_profile = PreambleProfile::for_host(self.transport.endpoint_host());
        let first = do_download(
            self.transport.share_session(),
            self.cancel.clone(),
            remote_path,
            local_path,
            preamble_profile.clone(),
            None,
            self.preserve_xattrs,
            self.preserve_acls,
            self.fail_on_metadata_loss,
        )
        .await;
        if let Err(ref e) = first {
            tracing::debug!(
                "AerorsyncBatch::download: first attempt errored on {} → variant={} transient={}",
                remote_path,
                e.variant_name(),
                e.is_transient_channel_drop()
            );
        }
        let report = match first {
            Ok(report) => report,
            Err(err) if err.is_transient_channel_drop() => {
                tracing::warn!(
                    "AerorsyncBatch::download: transient drop on {} ({}); attempting reconnect",
                    remote_path,
                    err
                );
                if let Err(reconnect_err) = self.reconnect_with_backoff().await {
                    tracing::error!(
                        "AerorsyncBatch::download: reconnect failed for {} after backoff: {}",
                        remote_path,
                        reconnect_err
                    );
                    return Err(err);
                }
                do_download(
                    self.transport.share_session(),
                    self.cancel.clone(),
                    remote_path,
                    local_path,
                    preamble_profile,
                    None,
                    self.preserve_xattrs,
                    self.preserve_acls,
                    self.fail_on_metadata_loss,
                )
                .await?
            }
            Err(err) => return Err(err),
        };
        self.files_transferred.fetch_add(1, Ordering::SeqCst);
        let on_wire = report
            .session
            .bytes_sent
            .saturating_add(report.session.bytes_received);
        self.bytes_on_wire.fetch_add(on_wire, Ordering::SeqCst);
        Ok(report)
    }

    pub(crate) fn cancel_batch(&self) {
        self.cancel_observed.store(true, Ordering::SeqCst);
        self.cancel.cancel();
        // Best-effort async teardown of the russh handle. The DeltaBatch
        // contract is sync; we spawn so the cancel returns immediately.
        // The cancel_flag inside the shared transport ensures any
        // in-flight read/write surfaces a typed Cancelled error.
        let transport = self.transport.share_session();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                transport.cancel().await;
            });
        }
    }

    /// Close the shared session and report what the batch moved. The
    /// adapter shapes it into the application type.
    pub(crate) async fn batch_totals(self: Box<Self>) -> BatchTotals {
        let session_count = self.transport.handshake_count();
        let _ = self.transport.close().await;
        BatchTotals {
            files_transferred: self.files_transferred.load(Ordering::SeqCst),
            bytes_on_wire: self.bytes_on_wire.load(Ordering::SeqCst),
            session_count,
            partial: self.cancel_observed.load(Ordering::SeqCst),
        }
    }
}

// --- helpers -------------------------------------------------------------

/// Refuse, before the session opens, an upload whose `user.*` xattrs
/// exceed what the file-list codec carries (see
/// `xattr_fs::check_xattrs_for_send`). A hard error like an ACL over its
/// limits: the classic path would drop the attributes the user asked to
/// keep.
fn check_source_xattrs(local_path: &Path, entry: &FileListEntry) -> Result<(), TransferError> {
    // A back reference points at a set already sent, so only a literal
    // list carries pairs to check.
    if let Some(crate::aerorsync::real_wire::XattrWireEntry::Literal(pairs)) = &entry.xattrs {
        crate::aerorsync::xattr_fs::check_xattrs_for_send(pairs).map_err(|e| {
            TransferError::Hard {
                detail: format!(
                    "{}: {e}; AeroFTP preserves at most {} user xattrs of {} bytes in all",
                    local_path.display(),
                    crate::aerorsync::xattr_fs::MAX_XATTR_PAIRS,
                    crate::aerorsync::xattr_fs::MAX_XATTR_TOTAL_BYTES
                ),
            }
        })?;
    }
    Ok(())
}

/// Build the single-file `FileListEntry` for the upload path. The flag
/// shape mirrors the frozen oracle's first MSG_DATA (oracle bytes
/// [59..126], decoded in
/// `docs/dev/roadmap/APPENDIX-C-Y-D/APPENDIX-Y/2026-04-25_File_List_Wire_Annotation.md`):
/// the first entry of a list never SAMEs with anything (no previous
/// entry to compare against). The integrated product profile does not
/// request `-o -g -D`, so uid/gid stay off the wire. The historical
/// capture profile still emits `XMIT_USER_NAME_FOLLOWS |
/// XMIT_GROUP_NAME_FOLLOWS | XMIT_MOD_NSEC`. `inc_recurse=1` is
/// negotiated via CF_INC_RECURSE in the server compat byte.
/// `symlink_target` is `Some` only on the Y-RSC.4 symlink-upload path:
/// the caller resolved it with `read_link` after an lstat-style
/// `symlink_metadata` probe, and `metadata` then carries `S_IFLNK` mode
/// bits plus `st_size == strlen(target)`. Regular uploads pass `None`
/// and are byte-identical to before the parameter existed. The entry is
/// still a FIRST-list-entry shape either way: explicit mtime/mode, no
/// `XMIT_SAME_*` compression (audit 2026-07-21 §4.1: SAME flags are
/// legal only from the second entry on).
fn build_source_entry(
    local_path: &Path,
    size: u64,
    metadata: &std::fs::Metadata,
    file_checksum: Vec<u8>,
    symlink_target: Option<String>,
    acls: Option<crate::aerorsync::real_wire::FileListAcls>,
    metadata_flags: EffectiveMetadataFlags,
) -> FileListEntry {
    // 0x2000 = MOD_NSEC (1<<13). Capture adds USER_NAME_FOLLOWS (1<<10)
    // and GROUP_NAME_FOLLOWS (1<<11) only when owner/group are requested.
    const MOD_NSEC: u32 = 1 << 13;
    const USER_NAME_FOLLOWS: u32 = 1 << 10;
    const GROUP_NAME_FOLLOWS: u32 = 1 << 11;
    let mut flags = MOD_NSEC;
    if metadata_flags.preserve_owner {
        flags |= USER_NAME_FOLLOWS;
    }
    if metadata_flags.preserve_group {
        flags |= GROUP_NAME_FOLLOWS;
    }
    let name = local_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("source.bin")
        .to_string();
    let (mtime_secs, mtime_nsec_opt) = file_mtime_components(metadata);
    let (uid, uid_name, gid, gid_name) =
        if metadata_flags.preserve_owner || metadata_flags.preserve_group {
            let (uid_value, gid_value) = file_owner_components(metadata);
            (
                metadata_flags.preserve_owner.then_some(uid_value as i64),
                metadata_flags
                    .preserve_owner
                    .then(|| lookup_user_name(uid_value)),
                metadata_flags.preserve_group.then_some(gid_value as i64),
                metadata_flags
                    .preserve_group
                    .then(|| lookup_group_name(gid_value)),
            )
        } else {
            (None, None, None, None)
        };
    // B3 / X.3: when the session negotiates `-X`, read `user.*` xattrs
    // via libc. `None` when xattrs are off keeps the encoder emitting
    // zero xattr bytes (frozen oracles stay byte-identical). `Some(vec)`
    // - empty or not - when on matches the codec contract for negotiated
    // sessions.
    let xattrs = if metadata_flags.preserve_xattrs {
        Some(crate::aerorsync::xattr_fs::read_user_xattrs(local_path).unwrap_or_default())
    } else {
        None
    };
    // P3-T01 W1.3: caller computes xxh128 via streaming pass over the
    // file (`compute_xxh128_file_streaming`) so we no longer require a
    // fully-buffered `source_data: &[u8]` argument here. xxh128 over
    // the file bytes mirrors `rsync -c` always-checksum. Server reads
    // 16 bytes (= csum_len_for_type(CSUM_XXH3_128)) regardless of
    // value; using the real digest keeps semantics aligned with
    // classic rsync so the receiver may short-circuit equal files.
    FileListEntry {
        flags,
        path: name.into_bytes(),
        size: size as i64,
        mtime: mtime_secs,
        // MOD_NSEC requires a value on the wire even if subsec is zero;
        // emit Some(0) in that case to keep the encoder + decoder paths
        // consistent.
        mtime_nsec: Some(mtime_nsec_opt.unwrap_or(0)),
        mode: file_mode_from_metadata(metadata),
        uid,
        uid_name,
        gid,
        gid_name,
        checksum: file_checksum,
        symlink_target: symlink_target.map(String::into_bytes),
        rdev: None,
        xattrs: xattrs.map(crate::aerorsync::real_wire::XattrWireEntry::Literal),
        acls,
    }
}

/// Extract `(uid, gid)` from filesystem metadata. Falls back to (0, 0)
/// on non-Unix platforms (the native path is `#[cfg(unix)]` at the
/// callsite today, so this branch is unreachable in production).
fn file_owner_components(metadata: &std::fs::Metadata) -> (u32, u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (metadata.uid(), metadata.gid())
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        (0, 0)
    }
}

/// Look up the user name for `uid` via `getpwuid_r`. On lookup failure
/// or non-Unix, returns the numeric uid as a string so the wire byte
/// `user_name length` is non-zero (avoids a 0-len name that some
/// receivers might mishandle when XMIT_USER_NAME_FOLLOWS is set).
fn lookup_user_name(uid: u32) -> String {
    #[cfg(unix)]
    // SAFETY: libc::passwd is plain C data, so zeroed() is valid before getpwuid_r fills it; buf outlives the call and pw_name is read only when rc is 0 and non-null.
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut buf = [0 as libc::c_char; 1024];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = libc::getpwuid_r(
            uid as libc::uid_t,
            &mut pwd,
            buf.as_mut_ptr(),
            buf.len(),
            &mut result,
        );
        if rc == 0 && !result.is_null() && !pwd.pw_name.is_null() {
            if let Ok(s) = std::ffi::CStr::from_ptr(pwd.pw_name).to_str() {
                if !s.is_empty() && s.len() <= u8::MAX as usize {
                    return s.to_string();
                }
            }
        }
    }
    uid.to_string()
}

/// Look up the group name for `gid` via `getgrgid_r`. Same fallback
/// strategy as `lookup_user_name`.
fn lookup_group_name(gid: u32) -> String {
    #[cfg(unix)]
    // SAFETY: libc::group is plain C data, so zeroed() is valid before getgrgid_r fills it; buf outlives the call and gr_name is read only when rc is 0 and non-null.
    unsafe {
        let mut grp: libc::group = std::mem::zeroed();
        let mut buf = [0 as libc::c_char; 1024];
        let mut result: *mut libc::group = std::ptr::null_mut();
        let rc = libc::getgrgid_r(
            gid as libc::gid_t,
            &mut grp,
            buf.as_mut_ptr(),
            buf.len(),
            &mut result,
        );
        if rc == 0 && !result.is_null() && !grp.gr_name.is_null() {
            if let Ok(s) = std::ffi::CStr::from_ptr(grp.gr_name).to_str() {
                if !s.is_empty() && s.len() <= u8::MAX as usize {
                    return s.to_string();
                }
            }
        }
    }
    gid.to_string()
}

/// Compute the 16-byte xxh128 digest of `data` and return it as the
/// little-endian byte sequence rsync expects on the wire (rsync stores
/// the digest as raw bytes in the order returned by `XXH128_digest`).
#[allow(dead_code)] // helper retained for checksum parity paths
fn xxh128_digest_bytes(data: &[u8]) -> Vec<u8> {
    use xxhash_rust::xxh3::xxh3_128;
    let digest = xxh3_128(data);
    digest.to_le_bytes().to_vec()
}

/// CLAUDE-AV-B3-14: streaming md5 over a file path. Twin of
/// the xxhash readers: same slab size and page-cache argument, used by
/// the download-side whole-file verify when the peer
/// negotiated md5. Output is the raw 16-byte digest rsync puts on the
/// wire (`sum_end` for `CSUM_MD5`); the trailer is unseeded, so
/// `checksum_seed` must NOT enter here.
async fn compute_md5_file_streaming(path: &Path) -> std::io::Result<Vec<u8>> {
    use md5::{Digest, Md5};
    use tokio::io::AsyncReadExt;
    /// Same 4 MiB stride as the xxh128 twin so the page-cache fill
    /// matches the just-written reconstruction.
    const MD5_STREAM_BUF_BYTES: usize = 4 * 1024 * 1024;

    let mut file = fs::File::open(path).await?;
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; MD5_STREAM_BUF_BYTES];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_vec())
}

/// Y-RSC.3: streaming md4 over a file path, twin of
/// [`compute_md5_file_streaming`] for peers that negotiated the legacy
/// md4. Output is the raw 16-byte digest rsync puts on the wire
/// (`sum_end` for the modern `CSUM_MD4`); the trailer is UNSEEDED (only
/// the pre-negotiation `CSUM_MD4_OLD/BUSTED/ARCHAIC` variants seed
/// `sum_init`, and name negotiation can never select those), so
/// `checksum_seed` must NOT enter here.
async fn compute_md4_file_streaming(path: &Path) -> std::io::Result<Vec<u8>> {
    use md4::{Digest, Md4};
    use tokio::io::AsyncReadExt;
    const STREAM_BUF_BYTES: usize = 4 * 1024 * 1024;

    let mut file = fs::File::open(path).await?;
    let mut hasher = Md4::new();
    let mut buf = vec![0u8; STREAM_BUF_BYTES];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_vec())
}

/// Y-RSC.3: streaming sha1 over a file path for peers that negotiated
/// sha1 (reachable via the `AEROFTP_RSYNC_CSUM_ALGOS` override). Output
/// is the raw 20-byte digest; rsync's sha1 whole-file sum runs through
/// `EVP_DigestInit_ex(..., NULL)` and is unseeded like every other
/// negotiable trailer.
async fn compute_sha1_file_streaming(path: &Path) -> std::io::Result<Vec<u8>> {
    use sha1::{Digest, Sha1};
    use tokio::io::AsyncReadExt;
    const STREAM_BUF_BYTES: usize = 4 * 1024 * 1024;

    let mut file = fs::File::open(path).await?;
    let mut hasher = Sha1::new();
    let mut buf = vec![0u8; STREAM_BUF_BYTES];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_vec())
}

async fn compute_xxh3_file_streaming(path: &Path) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    use xxhash_rust::xxh3::Xxh3Default;
    const STREAM_BUF_BYTES: usize = 4 * 1024 * 1024;

    let mut file = fs::File::open(path).await?;
    let mut hasher = Xxh3Default::new();
    let mut buf = vec![0u8; STREAM_BUF_BYTES];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.digest().to_le_bytes().to_vec())
}

async fn compute_xxh64_file_streaming(path: &Path) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    use xxhash_rust::xxh64::Xxh64;
    const STREAM_BUF_BYTES: usize = 4 * 1024 * 1024;

    let mut file = fs::File::open(path).await?;
    let mut hasher = Xxh64::new(0);
    let mut buf = vec![0u8; STREAM_BUF_BYTES];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.digest().to_le_bytes().to_vec())
}

/// Extract `(mtime_seconds_since_epoch, optional_nanoseconds)` from a
/// filesystem metadata entry. Falls back to `(0, None)` when `modified`
/// is not exposed (network filesystems, esoteric platforms). The wire
/// format uses an `i64` for seconds, matching the rsync 3.x file list
/// entry layout.
fn file_mtime_components(metadata: &std::fs::Metadata) -> (i64, Option<i32>) {
    match metadata.modified() {
        Ok(system_time) => match system_time.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => (d.as_secs() as i64, Some(d.subsec_nanos() as i32)),
            Err(before) => (-(before.duration().as_secs() as i64), None),
        },
        Err(_) => (0, None),
    }
}

/// Pull the mode bits (`st_mode` on Unix, synthesised cross-platform
/// equivalent on Windows) out of metadata. `FileListEntry::mode` is a
/// `u32` that mirrors POSIX `st_mode`: high bits encode the file type
/// (`S_IFREG` / `S_IFDIR` / `S_IFLNK`), low bits encode the permission
/// triplet (owner/group/other rwx).
///
/// Z.4.3.f6 (Windows leg): the previous non-unix branch returned a bare
/// `0o644`, missing the `S_IFREG = 0o100000` file-type flag. Stock
/// `rsync --server` checks `S_ISREG(mode)` early in
/// `flist.c::recv_file_entry` and aborts with exit code 22
/// (`RERR_MALLOC`) when the entry advertises an unknown file type,
/// because the next branch tries to size-allocate based on a
/// file-type-specific path. The fix here mirrors what `stat(2)` would
/// have produced on Unix for the same file: file-type bits derived
/// from `FileType` (cross-platform), permission bits synthesised from
/// `readonly` to give either `0o644` (writable) or `0o444`
/// (read-only). Empty `mode == 0` would also fail the receiver's
/// validation, so the synthesis always emits a sensible default.
fn file_mode_from_metadata(metadata: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode()
    }
    #[cfg(not(unix))]
    {
        // POSIX `S_IF*` constants. Inlined to avoid a libc dependency
        // on the non-unix branch; values are stable on Linux/BSD.
        const S_IFREG: u32 = 0o100000;
        const S_IFDIR: u32 = 0o040000;
        const S_IFLNK: u32 = 0o120000;

        let file_type = metadata.file_type();
        let type_bits = if file_type.is_symlink() {
            S_IFLNK
        } else if file_type.is_dir() {
            S_IFDIR
        } else {
            // Default to regular file. Devices/sockets/fifos do not
            // exist as `FileType` on Windows, so anything else is
            // safely funnelled into the `S_IFREG` bucket here.
            S_IFREG
        };
        let perm_bits = if metadata.permissions().readonly() {
            0o444
        } else {
            0o644
        };
        type_bits | perm_bits
    }
}

/// Read the existing target file's Unix mode if the file is present and
/// readable. Used on download to restore mode + readonly semantics on
/// the temp file *before* the atomic rename, so in-place updates do not
/// silently drop perms (U-09).
async fn existing_mode_if_any(local_path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        match fs::metadata(local_path).await {
            Ok(meta) => Some(meta.permissions().mode()),
            Err(_) => None,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = local_path;
        None
    }
}

fn new_warnings_sink() -> Arc<StdMutex<Vec<String>>> {
    Arc::new(StdMutex::new(Vec::new()))
}

/// Construct the `EventSink` that funnels the warning notices of the
/// session into the shared `Vec<String>` the adapter hands to the
/// application statistics.
/// Which events become a warning, and with which text, is decided by
/// `AerorsyncEvent::notice()`; errors are not warnings and are discarded
/// here (the production UI wiring for them is Zona B4 scope).
fn build_warning_collector(warnings: Arc<StdMutex<Vec<String>>>) -> WarningCollector {
    WarningCollector::new(warnings)
}

fn drain_warnings(handle: Arc<StdMutex<Vec<String>>>) -> Vec<String> {
    match Arc::try_unwrap(handle) {
        Ok(mutex) => mutex.into_inner().unwrap_or_default(),
        Err(shared) => shared.lock().map(|guard| guard.clone()).unwrap_or_default(),
    }
}

pub(crate) fn map_write_atomic_error(err: WriteAtomicError) -> TransferError {
    match err {
        // Pre-open: nothing touched on disk yet → treat as Io, the
        // wrapper degrades to classic fallback for free.
        WriteAtomicError::PreOpen(io) => TransferError::Io(io),
        // U-13 post-open split:
        //   * write / flush / sync_all / chmod → `local_path` is
        //     guaranteed untouched (rename has not happened yet) and the
        //     classic SFTP path writes to `local_path` directly without
        //     touching `.aerotmp`. Safe to degrade via the classic
        //     fallback envelope.
        //   * rename → the observable commit point; if this fails the
        //     user may see the old contents AND a leftover `.aerotmp`.
        //     Keep as `HardRejection` so classic does not silently
        //     attempt the same overwrite without acknowledgement.
        WriteAtomicError::PostOpen {
            stage: "acl",
            source,
        } => TransferError::Hard {
            detail: format!("atomic write failed at acl (target untouched): {source}"),
        },
        WriteAtomicError::PostOpen { stage, source } if stage != "rename" => TransferError::Soft {
            detail: format!(
                "native fallback: atomic write failed at {} (target untouched): {}",
                stage, source
            ),
        },
        WriteAtomicError::PostOpen { stage, source } => TransferError::Hard {
            detail: format!("atomic write failed at {}: {}", stage, source),
        },
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aerorsync::real_wire::{encode_ndx, MuxHeader, MuxTag, NdxState};
    use crate::aerorsync::streaming_writer::{write_atomic_chunked, write_atomic_chunked_sparse};
    use crate::aerorsync::transport::CommandOutcome;
    use std::io::Write;
    use std::path::PathBuf;
    use std::time::Duration;
    use tempfile::TempDir;
    use tokio::time::timeout;

    fn fresh_tempdir() -> TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    // -- CLAUDE-AV-B3-12: whole-file checksum verify on native delta -------

    /// Script a complete single-file download session for the mock
    /// transport: server preamble (advertising `peer_algos`) + file list
    /// entry + terminator + the sender's signature-phase echo + a delta
    /// stream that is one whole-file Literal + the closing summary frame.
    ///
    /// One Literal and an absent local baseline keep the real
    /// `CurrentDeltaSyncBridge` out of the picture: with no baseline
    /// there are no signatures, so the sender cannot emit a CopyBlock and
    /// the reconstruction is exactly `content`. That isolates the
    /// trailer check, which is what these tests are about.
    fn download_session_inbound(
        content: &[u8],
        peer_algos: &str,
        trailer: Vec<u8>,
        basis_len: u64,
    ) -> Vec<u8> {
        download_session_inbound_shaped(content, Some(peer_algos), trailer, basis_len)
    }

    /// The sum_head a stock sender echoes back on a download, with the
    /// block count and block length the driver signed for a local basis of
    /// `basis_len` bytes through the same engine (`CurrentDeltaSyncBridge`):
    /// the engine's block length and one block per started block of the
    /// basis (none, at the minimum block length, without a basis). The
    /// other two fields are placeholders: the driver checks only these two,
    /// and refuses an echo that differs in either.
    fn sender_echo_head(basis_len: u64) -> crate::aerorsync::real_wire::SumHead {
        let block_length = crate::aerorsync::delta_engine::compute_block_size(basis_len);
        crate::aerorsync::real_wire::SumHead {
            count: i32::try_from(basis_len.div_ceil(block_length as u64)).expect("fixture size"),
            block_length: i32::try_from(block_length).expect("fixture block length"),
            checksum_length: 2,
            remainder_length: 0,
        }
    }

    /// `peer_algos: None` scripts a server that negotiates nothing (rsync
    /// 3.1.x): compat 0x3f without CF_VARINT_FLIST_FLAGS, no lists,
    /// classic file-list flags, and zlibx literals, because the driver
    /// reopens such a session with `--new-compress`.
    fn download_session_inbound_shaped(
        content: &[u8],
        peer_algos: Option<&str>,
        trailer: Vec<u8>,
        basis_len: u64,
    ) -> Vec<u8> {
        use crate::aerorsync::real_wire::{
            compress_deflate_literal_stream, compress_zstd_literal_stream, encode_delta_stream,
            DeltaOp, DeltaStreamReport,
        };

        let legacy = peer_algos.is_none();
        let checksum_len = trailer.len();
        let compressed = if legacy {
            compress_deflate_literal_stream(&[content]).expect("zlibx compress fixture literal")
        } else {
            compress_zstd_literal_stream(&[content]).expect("zstd compress fixture literal")
        };
        let delta_bytes = encode_delta_stream(&DeltaStreamReport {
            ops: vec![DeltaOp::Literal {
                compressed_payload: compressed[0].clone(),
            }],
            file_checksum: trailer,
        });
        download_session_inbound_with_delta(
            content.len() as i64,
            peer_algos,
            checksum_len,
            delta_bytes,
            basis_len,
        )
    }

    /// Same session shape as [`download_session_inbound_shaped`] but
    /// with caller-supplied delta-stream bytes, so tests can inject a
    /// malformed token mid-stream (MRSYNC01 condition 7).
    fn download_session_inbound_with_delta(
        size: i64,
        peer_algos: Option<&str>,
        checksum_len: usize,
        delta_bytes: Vec<u8>,
        basis_len: u64,
    ) -> Vec<u8> {
        use crate::aerorsync::real_wire::{
            encode_file_list_entry, encode_file_list_terminator, encode_item_flags, encode_ndx,
            encode_server_preamble, encode_sum_head, encode_summary_frame, FileListCodecState,
            FileListDecodeOptions, FileListEntry, MuxHeader, MuxTag, NdxState, ServerPreamble,
            SummaryFrame,
        };

        fn mux(payload: &[u8]) -> Vec<u8> {
            let header = MuxHeader {
                tag: MuxTag::Data,
                length: payload.len() as u32,
            };
            let mut out = header.encode().to_vec();
            out.extend_from_slice(payload);
            out
        }

        // Mirrors `native_driver::tests::sample_file_list_entry`, but the
        // size must be the real content length or the pre-existing
        // completeness guard rejects the file before ours ever runs.
        // XMIT_SAME_MODE is deliberately NOT set: the mode has to travel
        // so `finalize` chmods the temp to something it can still stamp
        // an mtime onto (a transmitted mode of 0 means chmod 0o000, and
        // the commit then fails with EPERM at the mtime step).
        const XMIT_SAME_UID: u32 = 0x0008;
        const XMIT_SAME_GID: u32 = 0x0010;
        const XMIT_LONG_NAME: u32 = 0x0040;
        const XMIT_SAME_TIME: u32 = 0x0080;
        // CLAUDE-AV-B3-18: the delta trailer uses the negotiated checksum
        // width. Product sessions deliberately omit the optional file-list
        // checksum (`-I`, not `-c`), so no digest belongs in this entry.
        let entry = FileListEntry {
            flags: XMIT_LONG_NAME | XMIT_SAME_UID | XMIT_SAME_GID | XMIT_SAME_TIME,
            path: b"target.bin".to_vec(),
            size,
            mtime: 0,
            mtime_nsec: None,
            mode: 0o100_644,
            uid: None,
            uid_name: None,
            gid: None,
            gid_name: None,
            checksum: Vec::new(),
            symlink_target: None,
            rdev: None,
            xattrs: None,
            acls: None,
        };
        let legacy = peer_algos.is_none();
        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: !legacy,
            always_checksum: false,
            csum_len: checksum_len,
            preserve_uid: false,
            preserve_gid: false,
            preserve_acls: false,
            preserve_xattrs: false,
            preserve_links: true,
            preserve_devices: false,
            preserve_specials: false,
            safe_file_list: true,
            require_utf8_names: false,
        };

        // Sender's signature-phase echo: ndx + iflags + the sum_head the
        // driver signed for the local basis (`sender_echo_head`).
        let mut ndx_state = NdxState::default();
        let mut prefix = encode_ndx(1, &mut ndx_state);
        prefix.extend_from_slice(&encode_item_flags(0x8002));
        prefix.extend_from_slice(&encode_sum_head(&sender_echo_head(basis_len)));

        // The real download tail: `PRE_SUMMARY_NDX_DONE_COUNT_DOWNLOAD`
        // (3) NDX_DONE markers ahead of the summary, which is what
        // `drain_leading_ndx_done_download` expects from rsync.
        let mut summary = vec![0x00; 3];
        summary.extend_from_slice(&encode_summary_frame(
            &SummaryFrame {
                total_read: 12_345,
                total_written: size,
                total_size: size,
                flist_buildtime: Some(1),
                flist_xfertime: Some(0),
            },
            31,
        ));

        let mut inbound = encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags: if legacy { 0x3f } else { 0x87 },
            checksum_algos: peer_algos.unwrap_or("").to_string(),
            compression_algos: if legacy { "" } else { "none zstd" }.to_string(),
            checksum_seed: 0xDEAD_BEEF,
            consumed: 0,
        });
        inbound.extend_from_slice(&mux(&encode_file_list_entry(
            &entry,
            &opts,
            &mut FileListCodecState::new(),
        )));
        inbound.extend_from_slice(&mux(&encode_file_list_terminator(&opts)));
        inbound.extend_from_slice(&mux(&prefix));
        inbound.extend_from_slice(&mux(&delta_bytes));
        inbound.extend_from_slice(&mux(&summary));
        inbound
    }

    async fn run_download_fixture(
        dir: &TempDir,
        content: &[u8],
        peer_algos: &str,
        trailer: Vec<u8>,
    ) -> (Result<TransferReport, TransferError>, PathBuf) {
        run_download_fixture_with_profile(
            dir,
            content,
            PreambleProfile::default(),
            peer_algos,
            trailer,
        )
        .await
    }

    /// Y-RSC.3: like [`run_download_fixture`] but with an explicit client
    /// advertisement. Needed for winners outside the byte-pinned default
    /// list (sha1, and named unsupported names such as sha256 used to
    /// pin rejection), which in production become reachable only through
    /// the `AEROFTP_RSYNC_CSUM_ALGOS` override; the custom profile
    /// mirrors that override without touching process env (unit tests
    /// run in parallel).
    async fn run_download_fixture_with_profile(
        dir: &TempDir,
        content: &[u8],
        profile: PreambleProfile,
        peer_algos: &str,
        trailer: Vec<u8>,
    ) -> (Result<TransferReport, TransferError>, PathBuf) {
        use crate::aerorsync::mock::{MockRemoteShellTransport, MockTransportConfig};

        let local_path = dir.path().join("target.bin");
        let basis_len = std::fs::metadata(&local_path).map_or(0, |md| md.len());
        let transport =
            MockRemoteShellTransport::new(MockTransportConfig::healthy_upload().with_raw_inbound(
                download_session_inbound(content, peer_algos, trailer, basis_len),
            ));
        let shutdown = transport.last_raw_shutdown.clone();
        let result = do_download(
            transport,
            CancelHandle::inert(),
            "/remote/target.bin",
            &local_path,
            profile,
            None,
            false,
            false,
            false,
        )
        .await;
        // However the download went, its channel was ended: russh sends
        // nothing for one that is only dropped, and the remote rsync would
        // wait on it for as long as the connection lives.
        if let Some(flag) = shutdown.lock().unwrap().as_ref() {
            assert!(*flag.lock().unwrap(), "stream left open: {result:?}");
        }
        (result, local_path)
    }

    /// A failed upload ends its channel too, of a file and of a symlink,
    /// whether the peer goes away while the file is sent or at the closing
    /// exchange (`finish_session`).
    #[tokio::test]
    async fn a_failed_upload_ends_its_channel() {
        use crate::aerorsync::mock::{MockRemoteShellTransport, MockTransportConfig};

        let dir = fresh_tempdir();
        let file = dir.path().join("source.bin");
        std::fs::write(&file, b"some bytes").unwrap();
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut sources = vec![file];
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink("source.bin", &link).unwrap();
            sources.push(link);
        }
        for source in sources {
            for at_the_end in [false, true] {
                let inbound = if at_the_end {
                    // One marker answers the file list; the rest never come.
                    noop_upload_session_inbound(1)
                } else {
                    Vec::new()
                };
                let transport = MockRemoteShellTransport::new(
                    MockTransportConfig::healthy_upload().with_raw_inbound(inbound),
                );
                let shutdown = transport.last_raw_shutdown.clone();
                let result = do_upload(
                    transport,
                    CancelHandle::inert(),
                    &source,
                    "/remote/target.bin",
                    0,
                    PreambleProfile::default(),
                    None,
                    false,
                    false,
                )
                .await;
                let case = format!("{}, at the end: {at_the_end}", source.display());
                let as_a_link = match &result {
                    Err(TransferError::Native { .. }) => false,
                    Err(TransferError::Link { .. }) => true,
                    _ => panic!("{case}: {result:?}"),
                };
                assert_eq!(as_a_link, source.is_symlink(), "{case}: {result:?}");
                let shutdown = shutdown.lock().unwrap();
                let flag = shutdown.as_ref().expect("the stream was opened");
                assert!(*flag.lock().unwrap(), "left open: {case}");
            }
        }
    }

    /// The ends of a remote command that are not a success: what the server
    /// did, and what the error has to say about it.
    fn bad_ends() -> Vec<(CommandOutcome, &'static str)> {
        let mut denied = CommandOutcome::exited(23);
        denied.add_stderr(b"rsync: mkstemp failed:\x1b[31m Permission denied (13)\n");
        let mut killed = CommandOutcome::default();
        killed.signal = Some("KILL".to_string());
        vec![
            (
                denied,
                "remote rsync exited with code 23: rsync: mkstemp failed:[31m Permission denied (13)",
            ),
            (killed, "remote rsync was ended by signal KILL"),
            (
                CommandOutcome::default(),
                "remote rsync ended without an exit status",
            ),
        ]
    }

    /// rsync closes the protocol in good order also when it could not write
    /// the file. Only its exit status tells, for a file and for a link.
    #[tokio::test]
    async fn an_upload_the_server_did_not_finish_well_is_not_a_success() {
        use crate::aerorsync::mock::{MockRemoteShellTransport, MockTransportConfig};

        let dir = fresh_tempdir();
        let file = dir.path().join("source.bin");
        std::fs::write(&file, b"some bytes").unwrap();
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut sources = vec![file];
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink("source.bin", &link).unwrap();
            sources.push(link);
        }
        for source in sources {
            for (outcome, words) in bad_ends() {
                let known = outcome.is_known();
                let transport = MockRemoteShellTransport::new(
                    MockTransportConfig::healthy_upload()
                        .with_raw_end(noop_upload_session_inbound(5), outcome),
                );
                let result = do_upload(
                    transport,
                    CancelHandle::inert(),
                    &source,
                    "/remote/target.bin",
                    0,
                    PreambleProfile::default(),
                    None,
                    false,
                    false,
                )
                .await;
                let error = match result {
                    Err(TransferError::Unconfirmed { error }) if !source.is_symlink() => error,
                    Err(TransferError::Link { error }) if source.is_symlink() => error,
                    _ => panic!("{}, {words}: {result:?}", source.display()),
                };
                assert_eq!(error.kind, AerorsyncErrorKind::RemoteCommandFailed);
                assert_eq!(error.detail, words);
                assert_eq!(
                    error.transport_class,
                    (!known).then_some(TransportErrorClass::NoExitStatus)
                );
            }
        }
    }

    /// The server side of an upload of one file, or link, with index `ndx`:
    /// what it asks for, `frames`, and `markers` of the five that close the
    /// protocol.
    fn upload_session_inbound(
        ndx: i32,
        is_link: bool,
        frames: &[(MuxTag, Vec<u8>)],
        markers: usize,
    ) -> Vec<u8> {
        let mut all = vec![(MuxTag::Data, asked_of_upload(ndx, is_link))];
        all.extend_from_slice(frames);
        all.push((MuxTag::Data, vec![0; markers]));
        framed_upload_session(&all)
    }

    /// The request of the server for the file, or its item for the link.
    fn asked_of_upload(ndx: i32, is_link: bool) -> Vec<u8> {
        let mut asked = encode_ndx(ndx, &mut NdxState::new());
        // Transferred, or a new item that the list already describes.
        let iflags: u16 = if is_link { 0x2000 } else { 0xA000 };
        asked.extend_from_slice(&iflags.to_le_bytes());
        if !is_link {
            asked.extend_from_slice(&[0; 16]);
        }
        asked
    }

    /// A server greeting, then `frames`.
    fn framed_upload_session(frames: &[(MuxTag, Vec<u8>)]) -> Vec<u8> {
        let mut inbound = upload_greeting();
        for (tag, payload) in frames {
            let length = payload.len() as u32;
            inbound.extend_from_slice(&MuxHeader { tag: *tag, length }.encode());
            inbound.extend_from_slice(payload);
        }
        inbound
    }

    /// Run [`do_upload`] of `source` against `transport`.
    async fn upload_to(
        transport: crate::aerorsync::mock::MockRemoteShellTransport,
        source: &Path,
    ) -> Result<TransferReport, TransferError> {
        let (cancel, profile) = (CancelHandle::inert(), PreambleProfile::default());
        do_upload(
            transport,
            cancel,
            source,
            "/remote/t",
            0,
            profile,
            None,
            false,
            false,
        )
        .await
    }

    /// A file and, where there are links, a link to it.
    fn upload_sources(dir: &tempfile::TempDir) -> Vec<(std::path::PathBuf, bool)> {
        let file = dir.path().join("source.bin");
        std::fs::write(&file, b"some bytes").unwrap();
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut sources = vec![(file, false)];
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink("source.bin", &link).unwrap();
            sources.push((link, true));
        }
        sources
    }

    /// The message of the receiver about the one file is the proof, if it is
    /// exactly that; without it the command must end well. What the proof was
    /// is in the report, and the local source is never touched.
    #[tokio::test]
    async fn an_upload_rests_on_the_confirmation_or_on_a_clean_end() {
        use crate::aerorsync::mock::{MockRemoteShellTransport, MockTransportConfig};
        use crate::aerorsync::types::UploadProof::{self, Confirmed, ExitStatus};

        const NDX: i32 = 1;
        let message = |payload: &[u8]| (MuxTag::Success, payload.to_vec());
        let yes = || message(&NDX.to_le_bytes());
        let ended = |status: Option<u32>, words: &str| {
            let mut end = status.map_or_else(CommandOutcome::default, CommandOutcome::exited);
            end.add_stderr(words.as_bytes());
            end
        };
        const WORDS: &str = "rsync: lsetxattr failed";
        // label, messages, markers, end, proof, whether something is said
        type Case = (
            &'static str,
            Vec<(MuxTag, Vec<u8>)>,
            usize,
            CommandOutcome,
            Option<UploadProof>,
            bool,
        );
        let mut cases: Vec<Case> = vec![
            (
                "confirmed",
                vec![yes()],
                5,
                ended(Some(0), ""),
                Some(Confirmed),
                false,
            ),
            (
                "attribute refused",
                vec![yes()],
                5,
                ended(Some(23), WORDS),
                Some(Confirmed),
                true,
            ),
            (
                "confirmed, no status",
                vec![yes()],
                5,
                ended(None, ""),
                Some(Confirmed),
                false,
            ),
            (
                "confirmed, then lost",
                vec![yes()],
                2,
                ended(None, ""),
                Some(Confirmed),
                true,
            ),
            (
                "not confirmed",
                vec![],
                5,
                ended(Some(0), ""),
                Some(ExitStatus),
                false,
            ),
            (
                "not confirmed, words",
                vec![],
                5,
                ended(Some(0), WORDS),
                None,
                true,
            ),
            ("refused", vec![], 5, ended(Some(23), WORDS), None, true),
            ("no status", vec![], 5, ended(None, ""), None, true),
            ("lost", vec![], 2, ended(None, ""), None, true),
        ];
        let not_ours = [
            ("empty", vec![message(&[])]),
            ("short", vec![message(&[1, 0, 0])]),
            ("long", vec![message(&[1, 0, 0, 0, 0])]),
            ("another file", vec![message(&2i32.to_le_bytes())]),
            ("twice", vec![yes(), yes()]),
            ("ours and another", vec![yes(), message(&[2, 0, 0, 0])]),
        ];
        for (label, messages) in not_ours {
            let refused = ended(Some(23), WORDS);
            cases.push((label, messages.clone(), 5, refused, None, true));
            cases.push((
                label,
                messages,
                5,
                ended(Some(0), ""),
                Some(ExitStatus),
                false,
            ));
        }

        let dir = fresh_tempdir();
        for (source, is_link) in upload_sources(&dir) {
            for (label, messages, markers, end, proof, said) in &cases {
                let inbound = upload_session_inbound(NDX, is_link, messages, *markers);
                let transport = MockRemoteShellTransport::new(
                    MockTransportConfig::healthy_upload().with_raw_end(inbound, end.clone()),
                );
                let result = upload_to(transport, &source).await;
                let label = format!("{label}, link {is_link}, {end:?}");
                match (&result, proof) {
                    (Ok(report), Some(_)) => {
                        assert_eq!(report.upload_proof, *proof, "{label}");
                        assert_eq!(!report.warnings.is_empty(), *said, "{label}: {report:?}");
                        let moved = (report.session.bytes_sent, report.session.bytes_received);
                        assert!(moved.0 > 0 && moved.1 > 0, "{label}: {moved:?}");
                    }
                    (Err(_), None) => {}
                    _ => panic!("{label}: {result:?}"),
                }
                assert_eq!(std::fs::read(&source).unwrap(), b"some bytes", "{label}");
                let kind = std::fs::symlink_metadata(&source).unwrap().file_type();
                assert_eq!(kind.is_symlink(), is_link, "{label}");
            }
        }

        // A link that was there already is confirmed without being named.
        #[cfg(unix)]
        for (index, proof) in [(1i32, Confirmed), (0, ExitStatus)] {
            let inbound = framed_upload_session(&[
                (MuxTag::Data, vec![0; 4]),
                message(&index.to_le_bytes()),
                (MuxTag::Data, vec![0]),
            ]);
            let transport = MockRemoteShellTransport::new(
                MockTransportConfig::healthy_upload().with_raw_end(inbound, ended(Some(0), "")),
            );
            let report = upload_to(transport, &dir.path().join("link"))
                .await
                .unwrap();
            assert_eq!(report.upload_proof, Some(proof), "index {index}");
        }

        // Before the file was sent, the message cannot be about it.
        let early = framed_upload_session(&[
            yes(),
            (MuxTag::Data, asked_of_upload(NDX, false)),
            (MuxTag::Data, vec![0; 5]),
        ]);
        let transport = MockRemoteShellTransport::new(
            MockTransportConfig::healthy_upload().with_raw_end(early, ended(Some(23), WORDS)),
        );
        let result = upload_to(transport, &dir.path().join("source.bin")).await;
        assert!(
            matches!(result, Err(TransferError::Unconfirmed { .. })),
            "{result:?}"
        );
    }

    /// The last 8 KiB of stderr are kept in all: what was set aside makes room for
    /// what comes later.
    #[test]
    fn early_and_later_stderr_share_one_limit() {
        let mut end = CommandOutcome::exited(23);
        end.add_stderr(&[b'e'; 9000]);
        end.set_stderr_aside();
        assert_eq!(end.kept_stderr(), (8192, 0));
        end.add_stderr(&[b'l'; 1000]);
        assert_eq!(end.kept_stderr(), (7192, 1000));
        end.add_stderr(&[b'l'; 9000]);
        assert_eq!(end.kept_stderr(), (0, 8192));
    }

    /// What a login shell prints on stderr on the way to rsync is no word about
    /// the transfer once rsync has answered. A complaint that comes later is.
    /// Where the command fails without one, the early words are told as such.
    #[tokio::test]
    async fn what_the_login_shell_printed_is_not_about_the_upload() {
        use crate::aerorsync::mock::{MockRemoteShellTransport, MockTransportConfig};
        use crate::aerorsync::types::UploadProof::{Confirmed, ExitStatus};

        const NOISE: &str = "stty: standard input: Inappropriate ioctl for device";
        const WORDS: &str = "rsync: lsetxattr failed";
        let ended = |status: Option<u32>, words: &str| {
            let mut end = status.map_or_else(CommandOutcome::default, CommandOutcome::exited);
            end.add_stderr(words.as_bytes());
            end
        };
        let wrote = format!("the file arrived, but the server wrote: {WORDS}");
        let failed = format!("the file arrived, but remote rsync exited with code 23: {WORDS}");
        let early = format!("(the server wrote before rsync answered: {NOISE})");
        let mute = format!("the file arrived, but remote rsync exited with code 23 {early}");
        let dir = fresh_tempdir();
        for (source, is_link) in upload_sources(&dir) {
            let yes = [(MuxTag::Success, 1i32.to_le_bytes().to_vec())];
            let confirmed = upload_session_inbound(1, is_link, &yes, 5);
            let silent = upload_session_inbound(1, is_link, &[], 5);
            for (inbound, end, proof, warnings) in [
                (&confirmed, ended(None, ""), Confirmed, vec![]),
                (&confirmed, ended(Some(0), ""), Confirmed, vec![]),
                (&confirmed, ended(None, WORDS), Confirmed, vec![&wrote]),
                (&confirmed, ended(Some(0), WORDS), Confirmed, vec![&wrote]),
                (&confirmed, ended(Some(23), WORDS), Confirmed, vec![&failed]),
                (&confirmed, ended(Some(23), ""), Confirmed, vec![&mute]),
                (&silent, ended(Some(0), ""), ExitStatus, vec![]),
            ] {
                let label = format!("link {is_link}, {end:?}");
                let transport = MockRemoteShellTransport::new(
                    MockTransportConfig::healthy_upload()
                        .with_raw_end(inbound.clone(), end)
                        .with_raw_noise(format!("{NOISE}\n").as_bytes()),
                );
                let report = upload_to(transport, &source).await.expect(&label);
                assert_eq!(report.upload_proof, Some(proof), "{label}");
                assert_eq!(
                    report.warnings.iter().collect::<Vec<_>>(),
                    warnings,
                    "{label}"
                );
            }

            // Refused later on: the reason alone, or else the early words.
            // Never started: the words are the reason.
            let words = format!("exited with code 23: {WORDS}");
            let no_words = format!("exited with code 23 {early}");
            let no_status = format!("ended without an exit status {early}");
            let no_rsync = format!("exited with code 127: {NOISE}");
            let no_lists = format!("exited with code 1: {NOISE}");
            for (inbound, end, told) in [
                (silent.clone(), ended(Some(23), WORDS), words),
                (silent.clone(), ended(Some(23), ""), no_words),
                (silent.clone(), ended(None, ""), no_status),
                (Vec::new(), ended(Some(127), ""), no_rsync),
                (
                    upload_greeting()[..4].to_vec(),
                    ended(Some(1), ""),
                    no_lists,
                ),
            ] {
                let transport = MockRemoteShellTransport::new(
                    MockTransportConfig::healthy_upload()
                        .with_raw_end(inbound, end)
                        .with_raw_noise(format!("{NOISE}\n").as_bytes()),
                );
                let error = match upload_to(transport, &source).await {
                    Err(
                        TransferError::Native { error, .. }
                        | TransferError::Unconfirmed { error }
                        | TransferError::Link { error },
                    ) => error,
                    other => panic!("link {is_link}, {told}: {other:?}"),
                };
                assert_eq!(
                    error.detail,
                    format!("remote rsync {told}"),
                    "link {is_link}"
                );
            }
        }
    }

    /// Both SSH stacks tell what came on stderr before the command answered
    /// from what came after.
    #[cfg(all(ci_lane3, unix))]
    #[tokio::test]
    async fn stderr_from_before_the_answer_live_lane_3_is_kept_apart() {
        use crate::aerorsync::ssh_transport::SshRemoteShellTransport;
        use crate::aerorsync::transport::{RawByteStream, RawRemoteShellTransport};

        if tokio::net::TcpStream::connect("127.0.0.1:2224")
            .await
            .is_err()
        {
            crate::aerorsync::lane3_skip(format_args!(
                "[lane3-stderr] harness not reachable on 127.0.0.1:2224: skipping"
            ));
            return;
        }
        let Some(key_path) = lane3_key_path() else {
            return;
        };
        async fn end_of(mut stream: impl RawByteStream, aside: bool) -> String {
            assert_eq!(stream.read_bytes(16).await.expect("an answer"), b"ok");
            if aside {
                stream.set_stderr_aside().await;
            }
            stream.write_bytes(b"go on\n").await.expect("still there");
            let end = stream.wait_end(std::time::Duration::from_secs(10)).await;
            let end = end.expect("nobody cancelled");
            assert_eq!(end.status, Some(23), "{end:?}");
            end.describe()
        }
        let request = |words: &str| crate::aerorsync::transport::RemoteExecRequest {
            program: "sh".into(),
            args: vec![
                "-c".into(),
                format!("echo noise >&2; sleep 0.2; printf ok; read line; {words} exit 23"),
            ],
            environment: Vec::new(),
        };
        let config = || lane3_ssh_config(key_path.clone());
        let early = " (the server wrote before rsync answered: noise)";
        for (aside, words, told) in [
            (false, "echo words >&2;", ": noise; words"),
            (true, "echo words >&2;", ": words"),
            (true, "", early),
        ] {
            let told = format!("remote rsync exited with code 23{told}");
            let single = SshRemoteShellTransport::new(config());
            let stream = single.open_raw_stream(request(words)).await;
            assert_eq!(end_of(stream.expect("libssh2"), aside).await, told);
            let batch = RusshSessionTransport::connect(config()).await;
            let stream = batch.expect("russh").open_raw_stream(request(words)).await;
            assert_eq!(end_of(stream.expect("a channel"), aside).await, told);
        }
    }

    /// A server that does not take the option ends before it greets: the
    /// upload starts once more without it, and the next ones do not ask. Any
    /// other end is no reason for a second command.
    #[tokio::test]
    async fn a_server_that_refuses_to_confirm_is_asked_once() {
        use crate::aerorsync::mock::{
            MockRemoteShellTransport, MockTransportConfig, OpenRawStreamBehavior::Ends,
        };
        use crate::aerorsync::types::UploadProof;

        let dir = fresh_tempdir();
        for (source, is_link) in upload_sources(&dir) {
            let good = || Ends {
                inbound: upload_session_inbound(1, is_link, &[], 5),
                outcome: CommandOutcome::exited(0),
            };
            let text = b"this account runs only its own rsync\n".to_vec();
            let greeted = upload_greeting();
            let only_version = greeted[..4].to_vec();
            // label, what comes, how it ends, whether it is tried again
            let first = [
                ("unknown option", vec![], CommandOutcome::exited(1), true),
                ("forced command", text, CommandOutcome::exited(255), true),
                ("no rsync", vec![], CommandOutcome::exited(127), false),
                ("no status", vec![], CommandOutcome::default(), false),
                ("status 0", vec![], CommandOutcome::exited(0), false),
                (
                    "its version",
                    only_version,
                    CommandOutcome::exited(1),
                    false,
                ),
                (
                    "after the greeting",
                    greeted,
                    CommandOutcome::exited(1),
                    false,
                ),
            ];
            for (n, (label, inbound, outcome, again)) in first.into_iter().enumerate() {
                let user = format!("refuses-{is_link}-{n}");
                let run = |script| {
                    MockRemoteShellTransport::new(
                        MockTransportConfig::healthy_upload()
                            .with_raw_open_script(script)
                            .with_endpoint("confirm.test", 22, &user),
                    )
                };
                let asks = |history: &Arc<std::sync::Mutex<Vec<_>>>| {
                    let history: Vec<crate::aerorsync::transport::RemoteExecRequest> =
                        history.lock().unwrap().clone();
                    let asks = |arg: &String| arg == "--remove-source-files";
                    let asked = history.iter().map(|request| request.args.iter().any(asks));
                    asked.collect::<Vec<_>>()
                };
                let transport = run(vec![Ends { inbound, outcome }, good()]);
                let history = transport.raw_exec_history.clone();
                let result = upload_to(transport, &source).await;
                if !again {
                    assert!(result.is_err(), "{label}: {result:?}");
                    assert_eq!(asks(&history), [true], "{label}");
                    continue;
                }
                let report = result.unwrap_or_else(|e| panic!("{label}: {e:?}"));
                assert_eq!(report.upload_proof, Some(UploadProof::ExitStatus));
                assert_eq!(asks(&history), [true, false], "{label}");

                let transport = run(vec![good()]);
                let history = transport.raw_exec_history.clone();
                upload_to(transport, &source).await.unwrap();
                assert_eq!(asks(&history), [false], "{label}: the next upload");
            }
        }
    }

    /// The status decides only when nothing else does: content that matches
    /// its checksum arrived, whatever went wrong after it.
    #[tokio::test]
    async fn a_verified_download_survives_a_bad_exit_status() {
        use crate::aerorsync::mock::{MockRemoteShellTransport, MockTransportConfig};
        use md5::{Digest, Md5};

        let content = b"content that arrives whole";
        for (outcome, words) in bad_ends() {
            let known = outcome.is_known();
            let dir = fresh_tempdir();
            let local = dir.path().join("target.bin");
            let inbound =
                download_session_inbound(content, "md5", Md5::digest(content).to_vec(), 0);
            let report = do_download(
                MockRemoteShellTransport::new(
                    MockTransportConfig::healthy_upload().with_raw_end(inbound, outcome),
                ),
                CancelHandle::inert(),
                "/remote/target.bin",
                &local,
                PreambleProfile::default(),
                None,
                false,
                false,
                false,
            )
            .await
            .unwrap_or_else(|e| panic!("{words}: {e:?}"));
            assert_eq!(std::fs::read(&local).unwrap(), content);
            let expected = known.then(|| format!("the file arrived, but {words}"));
            assert_eq!(report.warnings, Vec::from_iter(expected), "{words}");
        }
    }

    /// A download the server broke off tells why in the server's words, and
    /// leaves the local file as it was.
    #[tokio::test]
    async fn a_download_that_breaks_off_reports_what_the_server_said() {
        use crate::aerorsync::mock::{MockRemoteShellTransport, MockTransportConfig};

        let dir = fresh_tempdir();
        let local = dir.path().join("target.bin");
        std::fs::write(&local, b"the old content").unwrap();
        let mut outcome = CommandOutcome::exited(23);
        outcome.add_stderr(b"rsync: change_dir failed: No such file or directory (2)\n");
        let mut inbound = noop_upload_session_inbound(1);
        inbound.truncate(inbound.len() - 5);
        let result = do_download(
            MockRemoteShellTransport::new(
                MockTransportConfig::healthy_upload().with_raw_end(inbound, outcome),
            ),
            CancelHandle::inert(),
            "/remote/target.bin",
            &local,
            PreambleProfile::default(),
            None,
            false,
            false,
            false,
        )
        .await;
        let Err(TransferError::Native { error, .. }) = result else {
            panic!("{result:?}");
        };
        assert_eq!(error.kind, AerorsyncErrorKind::RemoteCommandFailed);
        assert!(error.detail.contains("No such file"), "{}", error.detail);
        assert_eq!(std::fs::read(&local).unwrap(), b"the old content");
        assert_eq!(temporaries_of(&local), Vec::<std::ffi::OsString>::new());
    }

    /// No checksum vouches for a link, and the classic download would follow
    /// it: an error that stays one, and nothing changes here. Whether the
    /// server fails at the end or breaks off after it has named the link.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_the_server_did_not_finish_well_is_a_hard_error() {
        use crate::aerorsync::mock::{MockRemoteShellTransport, MockTransportConfig};

        let whole = symlink_download_session_inbound("down.lnk", "tgt.bin");
        let cut = whole[..whole.len() - 5].to_vec();
        for (inbound, outcome) in [
            (whole, CommandOutcome::exited(23)),
            (cut.clone(), CommandOutcome::exited(23)),
            (cut[..cut.len() - 8].to_vec(), CommandOutcome::default()),
        ] {
            let dir = fresh_tempdir();
            let local = dir.path().join("down.lnk");
            std::fs::write(&local, b"the old content").unwrap();
            let result = do_download(
                MockRemoteShellTransport::new(
                    MockTransportConfig::healthy_upload().with_raw_end(inbound, outcome.clone()),
                ),
                CancelHandle::inert(),
                "/remote/down.lnk",
                &local,
                PreambleProfile::default(),
                None,
                false,
                false,
                false,
            )
            .await;
            assert!(
                matches!(result, Err(TransferError::Hard { .. })),
                "{outcome:?}: {result:?}"
            );
            assert_eq!(std::fs::read(&local).unwrap(), b"the old content");
            assert_eq!(temporaries_of(&local), Vec::<std::ffi::OsString>::new());
        }
    }

    /// The nanoseconds come from the peer. Two values outside the range tell
    /// `utimensat` "now" and "leave it": neither may reach it.
    #[cfg(unix)]
    #[test]
    fn a_link_time_from_the_peer_is_never_a_special_value() {
        let dir = fresh_tempdir();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("nowhere", &link).unwrap();
        let handle = std::fs::File::open(dir.path()).unwrap();
        for nsec in [
            0,
            libc::UTIME_NOW as i32,
            libc::UTIME_OMIT as i32,
            1_000_000_000,
            -1,
        ] {
            // Another time first, so "leave it" would show.
            let before = filetime::FileTime::from_unix_time(1_000_000_000, 0);
            if let Err(e) = filetime::set_symlink_file_times(&link, before, before) {
                eprintln!("skipped: this file system cannot date a symlink: {e}");
                return;
            }
            let outcome = set_symlink_times_at(&handle, Path::new("link"), 1_700_000_000, nsec);
            assert!(outcome.applied(), "{nsec}: {outcome:?}");
            let md = std::fs::symlink_metadata(&link).unwrap();
            let time = filetime::FileTime::from_last_modification_time(&md);
            assert_eq!(
                (time.unix_seconds(), time.nanoseconds()),
                (1_700_000_000, 0),
                "{nsec}"
            );
        }
    }

    /// The guard's reason for existing: a delta whose reconstruction does
    /// not match the sender's whole-file checksum (the observable symptom
    /// of a weak-hash false match in `find_match`) must be refused before
    /// the atomic rename, not committed and reported as success.
    #[tokio::test]
    async fn download_refuses_reconstruction_that_fails_the_whole_file_checksum() {
        let dir = fresh_tempdir();
        let content = b"the bytes that actually arrive on the wire".to_vec();
        let (result, local_path) = run_download_fixture(
            &dir,
            &content,
            "xxh128 xxh3 xxh64 md5 md4",
            vec![0xCC; 16], // sender's trailer for some OTHER content
        )
        .await;

        match result {
            // MRSYNC01 cond. 4: the driver now verifies the trailer
            // itself and reports a typed RemoteError; pre-commit it
            // classifies as AttemptClassicSftpFallback, the same
            // outcome the transport-layer Soft produced.
            Err(TransferError::Native { error, committed }) => {
                assert!(!committed, "the refusal happens before any commit");
                assert_eq!(
                    error.kind,
                    crate::aerorsync::types::AerorsyncErrorKind::RemoteError,
                    "checksum mismatch must stay fallback-eligible: {error:?}"
                );
                assert!(
                    error.detail.contains("checksum mismatch")
                        && error.detail.contains("target.bin"),
                    "detail must name the failure and the file: {}",
                    error.detail
                );
            }
            other => {
                panic!("expected a fallback-eligible error on checksum mismatch, got {other:?}")
            }
        }
        assert!(
            !local_path.exists(),
            "target must be untouched: the temp is never renamed onto it"
        );
        // StreamingAtomicWriter uses one name for a target (no salt); the
        // salted `temp_path_for` helper is for the bulk write path only.
        let streaming_temp = {
            let mut os = local_path.as_os_str().to_os_string();
            os.push(".aerodelta.aerotmp");
            PathBuf::from(os)
        };
        assert!(!streaming_temp.exists(), "temp must be discarded");
    }

    /// MRSYNC01 condition 7: a malformed delta token arriving mid-stream
    /// must fail the transfer immediately (the decoder reports
    /// `DeltaTokenMalformed`, not `Truncated`, so no more frames are
    /// pulled) and the partially reconstructed file must never be
    /// committed at the target path. The frame after the malformed one
    /// is a sentinel `MSG_ERROR`: reading it would turn the failure into
    /// a remote error, so the pin also proves no further frame was read.
    #[tokio::test]
    async fn download_fails_mid_stream_on_malformed_delta_token_without_committing() {
        use crate::aerorsync::mock::{MockRemoteShellTransport, MockTransportConfig};
        use crate::aerorsync::real_wire::{compress_zstd_literal_stream, MuxHeader, MuxTag};

        let dir = fresh_tempdir();
        let content = b"payload written before the malformed token".to_vec();
        let compressed =
            compress_zstd_literal_stream(&[content.as_slice()]).expect("zstd fixture literal");
        let payload = &compressed[0];
        assert!(payload.len() < 256, "fixture assumes a one-byte length");

        // One valid DEFLATED_DATA literal record, then an unknown tag
        // byte (0x01 belongs to no token class).
        let mut delta_bytes = vec![0x40u8, payload.len() as u8];
        delta_bytes.extend_from_slice(payload);
        delta_bytes.push(0x01);

        let frame = |tag: MuxTag, body: &[u8]| {
            let mut out = MuxHeader {
                tag,
                length: body.len() as u32,
            }
            .encode()
            .to_vec();
            out.extend_from_slice(body);
            out
        };
        let delta_frame = frame(MuxTag::Data, &delta_bytes);
        let mut inbound = download_session_inbound_with_delta(
            content.len() as i64,
            Some("md5"),
            16,
            delta_bytes,
            0,
        );
        // Everything after the delta frame (the summary) is replaced by
        // the sentinel.
        let delta_end = inbound
            .windows(delta_frame.len())
            .position(|w| w == delta_frame.as_slice())
            .expect("delta frame in the scripted inbound")
            + delta_frame.len();
        inbound.truncate(delta_end);
        inbound.extend_from_slice(&frame(
            MuxTag::Error,
            b"SENTINEL: the driver read past the malformed token",
        ));
        let local_path = dir.path().join("target.bin");
        let transport = MockRemoteShellTransport::new(
            MockTransportConfig::healthy_upload().with_raw_inbound(inbound),
        );
        let result = do_download(
            transport,
            CancelHandle::inert(),
            "/remote/target.bin",
            &local_path,
            PreambleProfile::default(),
            None,
            false,
            false,
            false,
        )
        .await;

        match &result {
            // Before D-DL-QUAD the token read as "truncated" and the
            // transfer only failed once the transport ran dry, with an
            // unrelated error; the typed malformed error is the pin.
            Err(TransferError::Native { error, committed }) => {
                assert!(!committed, "the refusal happens before any commit");
                assert_eq!(
                    error.kind,
                    crate::aerorsync::types::AerorsyncErrorKind::InvalidFrame,
                    "a malformed token is a protocol violation, not a remote refusal"
                );
                // A broken token stream is not something the classic
                // path should paper over: the error reaches the user.
                assert_eq!(
                    crate::aerorsync::fallback_policy::classify_fallback(error, *committed),
                    crate::aerorsync::fallback_policy::FallbackVerdict::HardError
                );
                assert!(
                    error.detail.contains("malformed") && !error.detail.contains("SENTINEL"),
                    "the error must name the malformed token, before the next frame: {}",
                    error.detail
                );
            }
            other => panic!("malformed mid-stream token must fail natively, got {other:?}"),
        }
        assert!(
            !local_path.exists(),
            "partial reconstruction must never reach the target path"
        );
        let streaming_temp = {
            let mut os = local_path.as_os_str().to_os_string();
            os.push(".aerodelta.aerotmp");
            PathBuf::from(os)
        };
        assert!(
            !streaming_temp.exists(),
            "temp must be discarded on the mid-stream error path"
        );
    }

    /// CodeRabbit on #1667, end to end: the file list announces fewer
    /// bytes than the sender then delivers (a source that grew, or a
    /// wrong sender). The pump refuses the write that would cross the
    /// announced size, so the temp never grows past it; the refusal is
    /// pre-commit and falls back to classic SFTP, as the size guard did
    /// for this case before, after the whole stream had been written.
    #[tokio::test]
    async fn download_refuses_output_past_the_announced_size_and_falls_back() {
        use crate::aerorsync::mock::{MockRemoteShellTransport, MockTransportConfig};
        use crate::aerorsync::real_wire::{
            compress_zstd_literal_stream, encode_delta_stream, DeltaOp, DeltaStreamReport,
        };
        use md5::{Digest, Md5};

        let dir = fresh_tempdir();
        let content = b"the source grew after the file list was sent".to_vec();
        let announced = 8i64;
        let compressed =
            compress_zstd_literal_stream(&[content.as_slice()]).expect("zstd fixture literal");
        let delta_bytes = encode_delta_stream(&DeltaStreamReport {
            ops: vec![DeltaOp::Literal {
                compressed_payload: compressed[0].clone(),
            }],
            file_checksum: Md5::digest(&content).to_vec(),
        });
        let inbound =
            download_session_inbound_with_delta(announced, Some("md5"), 16, delta_bytes, 0);
        let local_path = dir.path().join("target.bin");
        let transport = MockRemoteShellTransport::new(
            MockTransportConfig::healthy_upload().with_raw_inbound(inbound),
        );
        let result = do_download(
            transport,
            CancelHandle::inert(),
            "/remote/target.bin",
            &local_path,
            PreambleProfile::default(),
            None,
            false,
            false,
            false,
        )
        .await;

        match &result {
            Err(TransferError::Native { error, committed }) => {
                assert!(!committed, "the refusal happens before any commit");
                assert_eq!(
                    error.kind,
                    crate::aerorsync::types::AerorsyncErrorKind::RemoteError,
                    "{}",
                    error.detail
                );
                assert_eq!(
                    crate::aerorsync::fallback_policy::classify_fallback(error, *committed),
                    crate::aerorsync::fallback_policy::FallbackVerdict::AttemptClassicSftpFallback
                );
                assert!(
                    error.detail.contains("exceeds the 8 bytes"),
                    "the error must name the announced size: {}",
                    error.detail
                );
            }
            other => panic!("oversized output must fail natively, got {other:?}"),
        }
        assert!(!local_path.exists(), "nothing may reach the target path");
        let streaming_temp = {
            let mut os = local_path.as_os_str().to_os_string();
            os.push(".aerodelta.aerotmp");
            PathBuf::from(os)
        };
        assert!(!streaming_temp.exists(), "temp must be discarded");
    }

    /// Codex L2 reviews 3524 and 3526, finding 2, end to end: the remote
    /// file has the same length as the stale local copy, so the size
    /// guard passes, and no trailer arrives to compare. The channel
    /// closes cleanly after the complete file header, inside its mux
    /// frame, inside its mux header, or before any byte of the file
    /// (owner decision 2026-11-30: no longer the identical-baseline
    /// no-op). Each case must fail without touching the existing target
    /// or leaving a temporary file. Before the fix every case committed
    /// the old bytes as the update.
    #[tokio::test]
    async fn download_clean_eof_after_the_file_announce_keeps_the_old_target() {
        use crate::aerorsync::mock::{MockRemoteShellTransport, MockTransportConfig};
        use crate::aerorsync::real_wire::{
            encode_item_flags, encode_ndx, encode_sum_head, MuxHeader, MuxTag, NdxState,
        };

        let old = b"OLD1OLD2".to_vec();
        let full = download_session_inbound_with_delta(
            old.len() as i64,
            Some("md5"),
            16,
            Vec::new(),
            old.len() as u64,
        );
        // The sender's file header, framed exactly as the helper frames it.
        let mut ndx_state = NdxState::default();
        let mut prefix = encode_ndx(1, &mut ndx_state);
        prefix.extend_from_slice(&encode_item_flags(0x8002));
        prefix.extend_from_slice(&encode_sum_head(&sender_echo_head(old.len() as u64)));
        let mut prefix_frame = MuxHeader {
            tag: MuxTag::Data,
            length: prefix.len() as u32,
        }
        .encode()
        .to_vec();
        prefix_frame.extend_from_slice(&prefix);
        let at = full
            .windows(prefix_frame.len())
            .position(|w| w == prefix_frame.as_slice())
            .expect("file header frame in the scripted inbound");

        // Every cut is checked and every violation collected, so one run
        // shows each case that fails (Codex L2 3528).
        let mut violations = Vec::new();
        for cut in [prefix_frame.len(), 5, 2, 0] {
            let dir = fresh_tempdir();
            let local_path = dir.path().join("target.bin");
            std::fs::write(&local_path, &old).expect("seed the stale local copy");
            let transport = MockRemoteShellTransport::new(
                MockTransportConfig::healthy_upload().with_raw_inbound(full[..at + cut].to_vec()),
            );
            let result = do_download(
                transport,
                CancelHandle::inert(),
                "/remote/target.bin",
                &local_path,
                PreambleProfile::default(),
                None,
                false,
                false,
                false,
            )
            .await;
            // Err alone would also accept a hard error: the close must
            // reach the caller as a pre-commit native failure that falls
            // back to classic SFTP.
            match result {
                Err(TransferError::Native { error, committed }) => {
                    if committed {
                        violations.push(format!("cut {cut}: committed before the close: {error:?}"));
                    }
                    let verdict =
                        crate::aerorsync::fallback_policy::classify_fallback(&error, committed);
                    if verdict
                        != crate::aerorsync::fallback_policy::FallbackVerdict::AttemptClassicSftpFallback
                    {
                        violations.push(format!(
                            "cut {cut}: expected the classic SFTP fallback, got {verdict:?}: {error:?}"
                        ));
                    }
                }
                other => violations.push(format!(
                    "cut {cut}: a truncated download must fail pre-commit and fall back, got {other:?}"
                )),
            }
            if std::fs::read(&local_path).expect("target still readable") != old {
                violations.push(format!(
                    "cut {cut}: the existing target must survive untouched"
                ));
            }
            let streaming_temp = {
                let mut os = local_path.as_os_str().to_os_string();
                os.push(".aerodelta.aerotmp");
                PathBuf::from(os)
            };
            if streaming_temp.exists() {
                violations.push(format!("cut {cut}: no temporary file may be left behind"));
            }
        }
        assert!(violations.is_empty(), "{violations:#?}");
    }

    /// Codex L2 3536: the record of a classic fallback is the metadata
    /// policy and, at most, the transport that can bind the metadata in a
    /// fresh session. It carries no value the failed session read, so no
    /// revoked ACL entry or removed xattr can come back from it, and without
    /// a transport it binds nothing and leaves the stage as it is.
    #[tokio::test]
    async fn fallback_metadata_is_the_policy_and_a_binder() {
        use crate::aerorsync::russh_session_transport::test_dummy_config;

        assert!(FallbackMetadata::for_policy(false, false, true, None).is_none());
        let dir = fresh_tempdir();
        let staged = dir.path().join("staged.bin");
        std::fs::write(&staged, b"classic").expect("stage");
        for ((xattrs, acls), kept) in [
            ((true, false), "extended attributes"),
            ((false, true), "access ACL"),
            ((true, true), "extended attributes and access ACL"),
        ] {
            let owed = FallbackMetadata::for_policy(xattrs, acls, true, None).expect("asked");
            assert_eq!(owed.kept(), kept);
            assert!(owed.fail_on_metadata_loss());
            assert!(!owed.can_bind());
            assert!(
                owed.bind("/remote/target.bin", &staged).await.is_none(),
                "no native session ran, so none binds"
            );
        }
        assert_eq!(std::fs::read(&staged).expect("stage"), b"classic");

        let transport = AerorsyncDeltaTransport::new(test_dummy_config(), 0).with_acls(true);
        let owed =
            FallbackMetadata::for_policy(false, true, false, Some(transport)).expect("asked");
        assert!(owed.can_bind());
        assert!(!owed.fail_on_metadata_loss());
        let debug = format!("{owed:?}");
        assert!(
            debug.contains("can_bind: true") && !debug.contains("127.0.0.1"),
            "the record names its binder without printing the SSH config: {debug}"
        );
    }

    /// A single download that fails hands its own transport to the record;
    /// the policy-only record ([`AerorsyncDeltaTransport::unknown_fallback_metadata`])
    /// has none. The endpoint refuses the connection, so the failure comes
    /// before any byte.
    #[tokio::test]
    async fn a_failed_download_hands_its_transport_to_the_record() {
        use crate::aerorsync::russh_session_transport::test_dummy_config;

        let refused = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a free port");
        let port = refused.local_addr().expect("local addr").port();
        drop(refused);
        let mut config = test_dummy_config();
        config.port = port;
        config.connect_timeout_ms = 2_000;
        let transport = AerorsyncDeltaTransport::new(config, 0)
            .with_xattrs(true)
            .with_fail_on_metadata_loss(true);
        let dir = fresh_tempdir();
        let local = dir.path().join("target.bin");
        let (result, owed) = transport
            .download_reporting_fallback("/remote/target.bin", &local, None)
            .await;
        assert!(result.is_err(), "nothing listens on {port}: {result:?}");
        let owed = owed.expect("xattrs asked for");
        assert!(owed.can_bind() && owed.fail_on_metadata_loss());
        assert!(!local.exists());

        let policy_only = transport.unknown_fallback_metadata().expect("asked");
        assert!(!policy_only.can_bind());
        assert!(AerorsyncDeltaTransport::new(test_dummy_config(), 0)
            .unknown_fallback_metadata()
            .is_none());
    }

    /// CodeRabbit CLI on #1666: a sync with error correction keeps its
    /// downloads off the delta path, and they still owe the transport's
    /// metadata. The record they get can bind it in a fresh native session;
    /// the policy-only record of a failed probe cannot.
    #[test]
    fn a_download_kept_classic_on_purpose_can_still_bind() {
        use crate::aerorsync::russh_session_transport::test_dummy_config;
        let transport = AerorsyncDeltaTransport::new(test_dummy_config(), 0)
            .with_xattrs(true)
            .with_fail_on_metadata_loss(true);
        assert!(!transport
            .unknown_fallback_metadata()
            .expect("asked")
            .can_bind());
        let binding = transport.binding_fallback_metadata().expect("asked");
        assert!(binding.can_bind() && binding.fail_on_metadata_loss());
        assert!(AerorsyncDeltaTransport::new(test_dummy_config(), 0)
            .binding_fallback_metadata()
            .is_none());
    }

    /// A batch download that fails hands the record the transport that
    /// opened the batch ([`AerorsyncDeltaTransport::open_batch`] goes through
    /// `batch_over`); a batch built without one hands the policy alone.
    #[tokio::test]
    async fn a_failed_batch_download_hands_the_opening_transport_to_the_record() {
        use crate::aerorsync::russh_session_transport::test_dummy_config;

        let dir = fresh_tempdir();
        let local = dir.path().join("target.bin");
        let opener = AerorsyncDeltaTransport::new(test_dummy_config(), 1)
            .with_xattrs(true)
            .with_fail_on_metadata_loss(true);
        let opened = opener.batch_over(RusshSessionTransport::test_with_empty_handle(
            test_dummy_config(),
            1,
        ));
        let (result, owed) = opened
            .download_file_reporting_fallback("/remote/target.bin", &local)
            .await;
        assert!(result.is_err(), "the test session has no live handle");
        let owed = owed.expect("xattrs asked for");
        assert!(owed.can_bind() && owed.fail_on_metadata_loss());

        let bare = AerorsyncBatch::new(
            RusshSessionTransport::test_with_empty_handle(test_dummy_config(), 1),
            1,
            true,
            false,
            true,
        );
        let (result, owed) = bare
            .download_file_reporting_fallback("/remote/target.bin", &local)
            .await;
        assert!(result.is_err());
        assert!(!owed.expect("xattrs asked for").can_bind());
    }

    /// Named unsupported checksum winners are rejected at preamble time.
    /// The previous "skip verify and commit" path for sha256 was a
    /// width/implementation mismatch, not an honest no-op.
    #[tokio::test]
    async fn download_rejects_unimplemented_checksum_winner_before_commit() {
        let dir = fresh_tempdir();
        let content = b"the bytes that actually arrive on the wire".to_vec();
        let (result, local_path) = run_download_fixture_with_profile(
            &dir,
            &content,
            PreambleProfile {
                checksum_algos: "sha256".to_string(),
                compression_algos: "zstd".to_string(),
            },
            "sha256",
            vec![0xCC; 32],
        )
        .await;

        // The module reports the typed cause and the commit flag; the
        // rendering into the `-1` fallback envelope belongs to the
        // adapter and is pinned there by
        // `map_pre_commit_environmental_errors_land_in_transfer_failed_minus_one`.
        // What has to be true here is that the refusal is pre-commit and
        // carries the kind and the winner that caused it.
        match result {
            Err(TransferError::Native { error, committed }) => {
                assert!(!committed, "the refusal happens before any commit");
                assert_eq!(
                    error.kind,
                    crate::aerorsync::types::AerorsyncErrorKind::NegotiationFailed,
                    "unsupported checksum must stay fallback-eligible: {error:?}"
                );
                assert!(
                    error.detail.contains("sha256"),
                    "the cause must name the unsupported winner: {}",
                    error.detail
                );
            }
            other => panic!("unsupported checksum must stay fallback-eligible, got {other:?}"),
        }
        assert!(
            !local_path.exists(),
            "a pre-commit checksum rejection must not publish the local target"
        );
    }

    /// The happy path: a trailer that matches commits normally. Without
    /// this, a guard that rejected everything would still pass the test
    /// above.
    #[tokio::test]
    async fn download_commits_when_the_whole_file_checksum_matches() {
        let dir = fresh_tempdir();
        let content = b"the bytes that actually arrive on the wire".to_vec();
        // Unseeded, matching rsync's `sum_init` for CSUM_XXH3_128 (it
        // ignores checksum_seed; only the legacy MD4 variants mix it in)
        // even though this fixture's preamble carries a nonzero seed.
        let trailer = xxh128_wire_bytes(xxhash_rust::xxh3::xxh3_128(&content));
        let (result, local_path) =
            run_download_fixture(&dir, &content, "xxh128 xxh3 xxh64 md5 md4", trailer).await;

        assert!(
            result.is_ok(),
            "a matching trailer must commit, got {result:?}"
        );
        assert_eq!(
            tokio::fs::read(&local_path).await.expect("target written"),
            content
        );
    }

    /// A peer that negotiates nothing (rsync 3.1.x) uses MD5 for the
    /// whole-file trailer. Until 2026-09-24 the guard asked for the
    /// negotiated winner, got `None` for such a peer, and committed the
    /// reconstruction without verifying it. Both halves are pinned: a
    /// wrong MD5 trailer is refused, a right one commits.
    #[tokio::test]
    async fn legacy_peer_download_verifies_the_md5_trailer() {
        use crate::aerorsync::mock::{MockRemoteShellTransport, MockTransportConfig};
        use md5::{Digest, Md5};
        let content = b"the bytes that actually arrive on the wire".to_vec();
        let right = Md5::digest(&content).to_vec();
        for (trailer, must_commit) in [(vec![0xCC; 16], false), (right, true)] {
            let dir = fresh_tempdir();
            let local_path = dir.path().join("target.bin");
            let transport = MockRemoteShellTransport::new(
                MockTransportConfig::healthy_upload()
                    .with_raw_inbound(download_session_inbound_shaped(&content, None, trailer, 0)),
            );
            let result = do_download(
                transport,
                CancelHandle::inert(),
                "/remote/target.bin",
                &local_path,
                PreambleProfile::default(),
                None,
                false,
                false,
                false,
            )
            .await;
            if must_commit {
                assert!(
                    result.is_ok(),
                    "a matching MD5 trailer must commit: {result:?}"
                );
                assert_eq!(tokio::fs::read(&local_path).await.unwrap(), content);
            } else {
                match result {
                    // MRSYNC01 cond. 4: driver-verified trailer now
                    // surfaces as Native(RemoteError), still
                    // fallback-eligible pre-commit.
                    Err(TransferError::Native { error, committed }) => {
                        assert!(!committed);
                        assert_eq!(
                            error.kind,
                            crate::aerorsync::types::AerorsyncErrorKind::RemoteError,
                            "{error:?}"
                        );
                        assert!(
                            error.detail.contains("checksum mismatch")
                                && error.detail.contains("md5"),
                            "{}",
                            error.detail
                        );
                    }
                    other => panic!("a wrong MD5 trailer must be refused, got {other:?}"),
                }
                assert!(!local_path.exists());
            }
        }
    }

    /// A negotiating peer that sends an empty checksum list leaves no
    /// algorithm to verify the trailer with. The download must stop before
    /// any commit instead of accepting the reconstruction unverified.
    #[tokio::test]
    async fn download_with_an_empty_negotiated_checksum_list_is_not_committed() {
        let dir = fresh_tempdir();
        let content = b"the bytes that actually arrive on the wire".to_vec();
        let (result, local_path) = run_download_fixture(&dir, &content, "", vec![0xCC; 16]).await;
        match result {
            Err(TransferError::Native { error, committed }) => {
                assert!(!committed);
                assert_eq!(
                    error.kind,
                    crate::aerorsync::types::AerorsyncErrorKind::NegotiationFailed,
                    "{error:?}"
                );
            }
            other => panic!("an empty checksum list must refuse the session, got {other:?}"),
        }
        assert!(!local_path.exists(), "nothing may be published");
    }

    /// CLAUDE-AV-B3-14: md5 peer + wrong trailer must fail the same way
    /// as the xxh128 mismatch case. Pass peer_algos `"md5"` alone so
    /// md5 wins (our list is `xxh128 xxh3 xxh64 md5 md4`; the fixture
    /// preamble's default `"md5 xxh64"` would negotiate xxh64 and disarm
    /// the verify).
    #[tokio::test]
    async fn download_refuses_md5_reconstruction_that_fails_the_whole_file_checksum() {
        let dir = fresh_tempdir();
        let content = b"the bytes that actually arrive on the wire".to_vec();
        let (result, local_path) =
            run_download_fixture(&dir, &content, "md5", vec![0xCC; 16]).await;

        match result {
            // MRSYNC01 cond. 4: driver-verified trailer surfaces as
            // Native(RemoteError), still fallback-eligible pre-commit.
            Err(TransferError::Native { error, committed }) => {
                assert!(!committed);
                assert_eq!(
                    error.kind,
                    crate::aerorsync::types::AerorsyncErrorKind::RemoteError,
                    "{error:?}"
                );
                assert!(
                    error.detail.contains("checksum mismatch")
                        && error.detail.contains("md5")
                        && error.detail.contains("target.bin"),
                    "detail must name the failure, the algo, and the file: {}",
                    error.detail
                );
            }
            other => {
                panic!("expected fallback-eligible error on md5 checksum mismatch, got {other:?}")
            }
        }
        assert!(
            !local_path.exists(),
            "target must be untouched: the temp is never renamed onto it"
        );
        let streaming_temp = {
            let mut os = local_path.as_os_str().to_os_string();
            os.push(".aerodelta.aerotmp");
            PathBuf::from(os)
        };
        assert!(!streaming_temp.exists(), "temp must be discarded");
    }

    /// CLAUDE-AV-B3-14: md5 peer + correct unseeded trailer commits.
    /// Pins both the happy path and the seed decision (fixture preamble
    /// carries a nonzero `checksum_seed`; the matching digest is plain
    /// md5 over the file bytes, no seed mixed in).
    #[tokio::test]
    async fn download_commits_when_the_md5_whole_file_checksum_matches() {
        use md5::{Digest, Md5};
        let dir = fresh_tempdir();
        let content = b"the bytes that actually arrive on the wire".to_vec();
        let trailer = Md5::digest(&content).to_vec();
        let (result, local_path) = run_download_fixture(&dir, &content, "md5", trailer).await;

        assert!(
            result.is_ok(),
            "a matching md5 trailer must commit, got {result:?}"
        );
        assert_eq!(
            tokio::fs::read(&local_path).await.expect("target written"),
            content
        );
    }

    /// Y-RSC.3: an md4 peer with a wrong trailer must be refused, the
    /// same way as the md5 mismatch case. Before Y-RSC.3 this exact
    /// fixture committed (the verify was a deliberate no-op for md4);
    /// this test is the proof the no-op branch is gone for md4.
    #[tokio::test]
    async fn download_refuses_md4_reconstruction_that_fails_the_whole_file_checksum() {
        let dir = fresh_tempdir();
        let content = b"the bytes that actually arrive on the wire".to_vec();
        let (result, local_path) =
            run_download_fixture(&dir, &content, "md4", vec![0xCC; 16]).await;

        match result {
            // MRSYNC01 cond. 4: driver-verified trailer surfaces as
            // Native(RemoteError), still fallback-eligible pre-commit.
            Err(TransferError::Native { error, committed }) => {
                assert!(!committed);
                assert_eq!(
                    error.kind,
                    crate::aerorsync::types::AerorsyncErrorKind::RemoteError,
                    "{error:?}"
                );
                assert!(
                    error.detail.contains("checksum mismatch")
                        && error.detail.contains("md4")
                        && error.detail.contains("target.bin"),
                    "detail must name the failure, the algo, and the file: {}",
                    error.detail
                );
            }
            other => {
                panic!("expected fallback-eligible error on md4 checksum mismatch, got {other:?}")
            }
        }
        assert!(
            !local_path.exists(),
            "target must be untouched: the temp is never renamed onto it"
        );
    }

    /// Y-RSC.3: md4 peer + correct unseeded trailer commits. The
    /// fixture preamble carries a nonzero `checksum_seed` (0xDEAD_BEEF)
    /// while the matching digest is plain MD4 over the file bytes: the
    /// pin that the negotiated `CSUM_MD4` trailer never mixes the seed
    /// (only the pre-negotiation MD4_OLD/BUSTED/ARCHAIC variants do).
    /// Expected bytes from the independent python RFC 1320 oracle.
    #[tokio::test]
    async fn download_commits_when_the_md4_whole_file_checksum_matches() {
        let dir = fresh_tempdir();
        let content = b"the bytes that actually arrive on the wire".to_vec();
        let trailer = vec![
            0x7f, 0x58, 0x69, 0x36, 0x72, 0xf4, 0x02, 0xea, 0xcc, 0xcf, 0xec, 0xf4, 0xe2, 0x9d,
            0x50, 0x9a,
        ];
        let (result, local_path) = run_download_fixture(&dir, &content, "md4", trailer).await;

        assert!(
            result.is_ok(),
            "a matching md4 trailer must commit, got {result:?}"
        );
        assert_eq!(
            tokio::fs::read(&local_path).await.expect("target written"),
            content
        );
    }

    /// Y-RSC.3: sha1 peer + wrong 20-byte trailer must be refused. sha1
    /// is outside the byte-pinned default advertisement, so the fixture
    /// mirrors the `AEROFTP_RSYNC_CSUM_ALGOS=sha1` override with a
    /// custom profile; the peer list is the stock rsync 3.2.7 full
    /// advertisement, which includes sha1 on OpenSSL builds.
    #[tokio::test]
    async fn download_refuses_sha1_reconstruction_that_fails_the_whole_file_checksum() {
        let dir = fresh_tempdir();
        let content = b"the bytes that actually arrive on the wire".to_vec();
        let (result, local_path) = run_download_fixture_with_profile(
            &dir,
            &content,
            PreambleProfile {
                checksum_algos: "sha1".to_string(),
                compression_algos: "zstd".to_string(),
            },
            "xxh128 xxh3 xxh64 md5 md4 sha1 none",
            vec![0xCC; 20],
        )
        .await;

        match result {
            // MRSYNC01 cond. 4: driver-verified trailer surfaces as
            // Native(RemoteError), still fallback-eligible pre-commit.
            Err(TransferError::Native { error, committed }) => {
                assert!(!committed);
                assert_eq!(
                    error.kind,
                    crate::aerorsync::types::AerorsyncErrorKind::RemoteError,
                    "{error:?}"
                );
                assert!(
                    error.detail.contains("checksum mismatch")
                        && error.detail.contains("sha1")
                        && error.detail.contains("target.bin"),
                    "detail must name the failure, the algo, and the file: {}",
                    error.detail
                );
            }
            other => {
                panic!("expected fallback-eligible error on sha1 checksum mismatch, got {other:?}")
            }
        }
        assert!(
            !local_path.exists(),
            "target must be untouched: the temp is never renamed onto it"
        );
    }

    /// Y-RSC.3: sha1 peer + correct unseeded 20-byte trailer commits.
    /// Nonzero fixture seed + plain SHA1(content) trailer pins the
    /// unseeded whole-file decision for sha1 too. Expected bytes from
    /// python3 hashlib.
    #[tokio::test]
    async fn download_commits_when_the_sha1_whole_file_checksum_matches() {
        let dir = fresh_tempdir();
        let content = b"the bytes that actually arrive on the wire".to_vec();
        let trailer = vec![
            0x18, 0x39, 0x5a, 0xd3, 0x7c, 0x06, 0xe3, 0xab, 0xd7, 0xe9, 0x0a, 0x89, 0x83, 0x11,
            0x8b, 0x4c, 0xdf, 0x56, 0x0e, 0xe8,
        ];
        let (result, local_path) = run_download_fixture_with_profile(
            &dir,
            &content,
            PreambleProfile {
                checksum_algos: "sha1".to_string(),
                compression_algos: "zstd".to_string(),
            },
            "xxh128 xxh3 xxh64 md5 md4 sha1 none",
            trailer,
        )
        .await;

        assert!(
            result.is_ok(),
            "a matching sha1 trailer must commit, got {result:?}"
        );
        assert_eq!(
            tokio::fs::read(&local_path).await.expect("target written"),
            content
        );
    }

    #[tokio::test]
    async fn download_refuses_xxh64_and_xxh3_checksum_mismatches_and_preserves_target() {
        for algorithm in [XXH64_ALGO_NAME, XXH3_ALGO_NAME] {
            let dir = fresh_tempdir();
            let content = b"the bytes that actually arrive on the wire".to_vec();
            let original = b"the existing target must survive".to_vec();
            let target = dir.path().join("target.bin");
            tokio::fs::write(&target, &original)
                .await
                .expect("seed existing target");

            let (result, local_path) =
                run_download_fixture(&dir, &content, algorithm, vec![0xCC; 8]).await;
            match result {
                // MRSYNC01 cond. 4: driver-verified trailer surfaces
                // as Native(RemoteError), still fallback-eligible.
                Err(TransferError::Native { error, committed }) => {
                    assert!(!committed);
                    assert_eq!(
                        error.kind,
                        crate::aerorsync::types::AerorsyncErrorKind::RemoteError,
                        "{error:?}"
                    );
                    assert!(
                        error.detail.contains("checksum mismatch")
                            && error.detail.contains(algorithm)
                            && error.detail.contains("target.bin"),
                        "detail must identify the algorithm and target: {}",
                        error.detail
                    );
                }
                other => {
                    panic!("expected {algorithm} checksum mismatch fallback, got {other:?}")
                }
            }
            assert_eq!(
                tokio::fs::read(&local_path)
                    .await
                    .expect("original target remains"),
                original,
                "{algorithm} mismatch must leave the target untouched"
            );
            let mut temp_name = local_path.as_os_str().to_os_string();
            temp_name.push(".aerodelta.aerotmp");
            assert!(
                !PathBuf::from(temp_name).exists(),
                "{algorithm} mismatch must discard the streaming temp"
            );
        }
    }

    #[tokio::test]
    async fn download_commits_when_xxh64_and_xxh3_whole_file_checksums_match() {
        let content = b"the bytes that actually arrive on the wire".to_vec();
        let cases = [
            (
                XXH64_ALGO_NAME,
                xxhash_rust::xxh64::xxh64(&content, 0)
                    .to_le_bytes()
                    .to_vec(),
            ),
            (
                XXH3_ALGO_NAME,
                xxhash_rust::xxh3::xxh3_64(&content).to_le_bytes().to_vec(),
            ),
        ];
        for (algorithm, trailer) in cases {
            let dir = fresh_tempdir();
            let (result, local_path) =
                run_download_fixture(&dir, &content, algorithm, trailer).await;
            assert!(
                result.is_ok(),
                "a matching {algorithm} trailer must commit, got {result:?}"
            );
            assert_eq!(
                tokio::fs::read(&local_path).await.expect("target written"),
                content
            );
        }
    }

    // -- build_source_entry -------------------------------------------------

    /// Helper: produce a real `std::fs::Metadata` by briefly writing an
    /// empty file. Keeps the tests close to production shape (they used
    /// to pass no metadata at all, which masked the mtime regression).
    fn metadata_for(path: &Path) -> std::fs::Metadata {
        if !path.exists() {
            std::fs::File::create(path).expect("create test file");
        }
        std::fs::metadata(path).expect("metadata on freshly created file")
    }

    /// An upload whose xattrs exceed the codec's ceilings is a hard error
    /// that names the file and the limit, raised before the session opens
    /// (both upload paths call this right after `build_source_entry`); an
    /// entry within them, or with xattrs off, passes.
    #[test]
    fn upload_xattrs_over_the_codec_ceilings_are_a_hard_error() {
        use crate::aerorsync::real_wire::{XattrPair, MAX_XATTR_PAIRS};
        let dir = fresh_tempdir();
        let path = dir.path().join("many.bin");
        let meta = metadata_for(&path);
        let base = build_source_entry(
            &path,
            1,
            &meta,
            xxh128_digest_bytes(&[]),
            None,
            None,
            EffectiveMetadataFlags::capture(false, false),
        );
        assert_eq!(base.xattrs, None);
        assert!(check_source_xattrs(&path, &base).is_ok());
        let entry = |n: usize| FileListEntry {
            xattrs: Some(crate::aerorsync::real_wire::XattrWireEntry::Literal(
                (0..n)
                    .map(|i| XattrPair::inline(format!("user.{i}"), vec![1u8]))
                    .collect(),
            )),
            ..base.clone()
        };
        assert!(check_source_xattrs(&path, &entry(MAX_XATTR_PAIRS)).is_ok());
        match check_source_xattrs(&path, &entry(MAX_XATTR_PAIRS + 1)) {
            Err(TransferError::Hard { detail }) => {
                assert!(detail.contains("many.bin"), "{detail}");
                assert!(detail.contains("pair count 257 exceeds 256"), "{detail}");
            }
            other => panic!("expected a hard error, got {other:?}"),
        }
    }

    #[test]
    fn build_source_entry_extracts_basename_and_sets_size() {
        let dir = fresh_tempdir();
        let path = dir.path().join("payload.bin");
        let meta = metadata_for(&path);
        let entry = build_source_entry(
            &path,
            1_234_567,
            &meta,
            xxh128_digest_bytes(&[]),
            None,
            None,
            EffectiveMetadataFlags::capture(false, false),
        );
        assert_eq!(entry.path, b"payload.bin");
        assert_eq!(entry.size, 1_234_567);
        // U-07 regression pin: mtime MUST be populated from metadata;
        // hardcoding zero was the original bug.
        assert!(
            entry.mtime > 0,
            "mtime must reflect the source file (got {})",
            entry.mtime
        );
        // Historical capture first-entry shape:
        // USER_NAME_FOLLOWS | GROUP_NAME_FOLLOWS | MOD_NSEC = 0x2c00.
        // uid/gid + names follow inline; xxh128 16-byte checksum trails.
        assert_eq!(entry.flags, (1 << 10) | (1 << 11) | (1 << 13));
        assert!(entry.uid.is_some(), "uid must be populated (preserve_uid)");
        assert!(entry.gid.is_some(), "gid must be populated (preserve_gid)");
        assert!(
            entry.uid_name.as_deref().is_some_and(|s| !s.is_empty()),
            "uid_name must be populated (XMIT_USER_NAME_FOLLOWS)"
        );
        assert!(
            entry.gid_name.as_deref().is_some_and(|s| !s.is_empty()),
            "gid_name must be populated (XMIT_GROUP_NAME_FOLLOWS)"
        );
        assert_eq!(
            entry.checksum.len(),
            16,
            "always_checksum on → 16-byte xxh128 digest required"
        );
        assert!(
            entry.mtime_nsec.is_some(),
            "MOD_NSEC requires mtime_nsec on the wire"
        );
    }

    #[test]
    fn product_source_entries_omit_uid_gid_and_name_flags() {
        let dir = fresh_tempdir();
        let path = dir.path().join("payload.bin");
        let meta = metadata_for(&path);
        let entry = build_source_entry(
            &path,
            12,
            &meta,
            xxh128_digest_bytes(&[]),
            None,
            None,
            EffectiveMetadataFlags::product(false, false),
        );
        assert_eq!(entry.flags, 1 << 13, "product first-entry is MOD_NSEC only");
        assert!(entry.uid.is_none());
        assert!(entry.gid.is_none());
        assert!(entry.uid_name.is_none());
        assert!(entry.gid_name.is_none());
    }

    #[test]
    fn build_source_entry_fallback_name_when_no_file_name() {
        // `/` has no file_name component; use any directory metadata as
        // a source (a directory is fine for the fallback check).
        let dir = fresh_tempdir();
        let meta = std::fs::metadata(dir.path()).unwrap();
        let entry = build_source_entry(
            Path::new("/"),
            0,
            &meta,
            xxh128_digest_bytes(&[]),
            None,
            None,
            EffectiveMetadataFlags::product(false, false),
        );
        assert_eq!(entry.path, b"source.bin");
    }

    #[test]
    fn build_source_entry_preserves_unix_mode() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = fresh_tempdir();
            let path = dir.path().join("perm.bin");
            std::fs::File::create(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
            let meta = std::fs::metadata(&path).unwrap();
            let entry = build_source_entry(
                &path,
                0,
                &meta,
                xxh128_digest_bytes(&[]),
                None,
                None,
                EffectiveMetadataFlags::product(false, false),
            );
            // `mode` is the raw `st_mode` value; the low 12 bits carry
            // the permission bits we just set.
            assert_eq!((entry.mode as u32) & 0o7777, 0o640);
        }
    }

    // -- Y-RSC.4: symlink source entry + atomic link creation ---------------

    #[cfg(unix)]
    #[test]
    fn build_source_entry_symlink_carries_iflnk_mode_target_and_no_checksum() {
        let dir = fresh_tempdir();
        let target = "payload-target.bin";
        std::fs::write(dir.path().join(target), b"tgt").unwrap();
        let link = dir.path().join("entry.lnk");
        std::os::unix::fs::symlink(target, &link).unwrap();

        // lstat semantics: `symlink_metadata` describes the LINK, not
        // its target (mode carries S_IFLNK, len is strlen(target)).
        let meta = std::fs::symlink_metadata(&link).unwrap();
        assert!(meta.file_type().is_symlink());
        let entry = build_source_entry(
            &link,
            target.len() as u64,
            &meta,
            Vec::new(),
            Some(target.to_string()),
            None,
            EffectiveMetadataFlags::product(false, false),
        );

        assert_eq!(entry.mode & 0o170000, 0o120000, "S_IFLNK mode bits");
        assert_eq!(entry.symlink_target.as_deref(), Some(target.as_bytes()));
        assert_eq!(entry.size, target.len() as i64, "rsync F_LENGTH for links");
        assert!(
            entry.checksum.is_empty(),
            "symlink entries carry no flist checksum (proto >= 28)"
        );
        // First-entry shape (audit 2026-07-21 §4.1): explicit mtime and
        // mode, never XMIT_SAME_* compression. Product omits owner/group.
        assert_eq!(entry.flags, 1 << 13);
        assert!(entry.uid.is_none() && entry.gid.is_none());
        assert!(entry.mtime > 0, "explicit mtime required on first entry");
        assert!(entry.mtime_nsec.is_some(), "MOD_NSEC requires a value");
    }

    #[tokio::test]
    async fn create_symlink_atomic_rejects_entry_without_target() {
        let dir = fresh_tempdir();
        let dest = dir.path().join("no-target.lnk");
        let mut entry = crate::aerorsync::real_wire::FileListEntry {
            flags: 1 << 13,
            path: b"no-target.lnk".to_vec(),
            size: 0,
            mtime: 0,
            mtime_nsec: Some(0),
            mode: 0o120_777,
            uid: None,
            uid_name: None,
            gid: None,
            gid_name: None,
            checksum: vec![],
            symlink_target: None,
            rdev: None,
            xattrs: None,
            acls: None,
        };
        let err = create_symlink_atomic(&entry, &dest, "/remote/no-target.lnk")
            .await
            .unwrap_err();
        assert!(matches!(err, TransferError::Hard { .. }));
        // Empty target string is equally refused: readlink can never
        // produce it, so it only appears from a malformed peer.
        entry.symlink_target = Some(Vec::new());
        let err = create_symlink_atomic(&entry, &dest, "/remote/no-target.lnk")
            .await
            .unwrap_err();
        assert!(matches!(err, TransferError::Hard { .. }));
        assert!(!dest.exists(), "nothing may be materialised on refusal");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_target_is_safe_rejects_absolute_and_traversal() {
        // Safe: the target stays within the link's own directory.
        assert!(symlink_target_is_safe("sibling.bin"));
        assert!(symlink_target_is_safe("sub/dir/file.bin"));
        assert!(symlink_target_is_safe("sub/../also-here.bin"));
        assert!(symlink_target_is_safe("./here.bin"));
        // Unsafe: absolute target.
        assert!(!symlink_target_is_safe("/etc/passwd"));
        // Unsafe: rises above the link's own directory.
        assert!(!symlink_target_is_safe("../secret"));
        assert!(!symlink_target_is_safe("sub/../../escape"));
        assert!(!symlink_target_is_safe(
            "../../../../home/user/.ssh/authorized_keys"
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn create_symlink_atomic_refuses_unsafe_target_fail_closed() {
        let dir = fresh_tempdir();
        let dest = dir.path().join("evil.lnk");
        let entry = crate::aerorsync::real_wire::FileListEntry {
            flags: 1 << 13,
            path: b"evil.lnk".to_vec(),
            size: 0,
            mtime: 0,
            mtime_nsec: Some(0),
            mode: 0o120_777,
            uid: None,
            uid_name: None,
            gid: None,
            gid_name: None,
            checksum: vec![],
            symlink_target: Some(b"../../../../etc/passwd".to_vec()),
            rdev: None,
            xattrs: None,
            acls: None,
        };
        let err = create_symlink_atomic(&entry, &dest, "/remote/evil.lnk")
            .await
            .unwrap_err();
        assert!(matches!(err, TransferError::Hard { .. }));
        assert!(!dest.exists(), "unsafe symlink must not be materialised");
        assert_eq!(
            temporaries_of(&dest),
            Vec::<std::ffi::OsString>::new(),
            "no temp may be left behind on refusal"
        );
    }

    /// CodeRabbit on #1645 (8d80d4001): the driver refuses a non-UTF-8 target
    /// before commit, so its tests never reach this branch. Fed directly, a
    /// nonempty non-UTF-8 target is refused with the UTF-8 error, and an
    /// existing destination is left as it was with no temporary beside it.
    #[cfg(unix)]
    #[tokio::test]
    async fn create_symlink_atomic_refuses_a_non_utf8_target_and_keeps_the_destination() {
        let dir = fresh_tempdir();
        let dest = dir.path().join("keep-me.lnk");
        std::fs::write(&dest, b"existing content").unwrap();
        let entry = crate::aerorsync::real_wire::FileListEntry {
            flags: 1 << 13,
            path: b"keep-me.lnk".to_vec(),
            size: 6,
            mtime: 0,
            mtime_nsec: Some(0),
            mode: 0o120_777,
            uid: None,
            uid_name: None,
            gid: None,
            gid_name: None,
            checksum: vec![],
            symlink_target: Some(b"\xff\xfe-tgt".to_vec()),
            rdev: None,
            xattrs: None,
            acls: None,
        };
        let err = create_symlink_atomic(&entry, &dest, "/remote/keep-me.lnk")
            .await
            .unwrap_err();
        let TransferError::Hard { detail } = &err else {
            panic!("a non-UTF-8 target must be a hard refusal, got {err:?}");
        };
        assert!(detail.contains("not UTF-8"), "{detail}");
        let meta = std::fs::symlink_metadata(&dest).unwrap();
        assert!(meta.file_type().is_file(), "destination replaced");
        assert_eq!(std::fs::read(&dest).unwrap(), b"existing content");
        assert_eq!(
            temporaries_of(&dest),
            Vec::<std::ffi::OsString>::new(),
            "no temp may be left behind on refusal"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn create_symlink_atomic_replaces_existing_file_and_leaves_no_temp() {
        let dir = fresh_tempdir();
        let dest = dir.path().join("replace-me.lnk");
        std::fs::write(&dest, b"old regular content").unwrap();
        let entry = crate::aerorsync::real_wire::FileListEntry {
            flags: 1 << 13,
            path: b"replace-me.lnk".to_vec(),
            size: 11,
            mtime: 1_700_000_000,
            mtime_nsec: Some(0),
            mode: 0o120_777,
            uid: None,
            uid_name: None,
            gid: None,
            gid_name: None,
            checksum: vec![],
            symlink_target: Some(b"rel/tgt.bin".to_vec()),
            rdev: None,
            xattrs: None,
            acls: None,
        };
        create_symlink_atomic(&entry, &dest, "/remote/replace-me.lnk")
            .await
            .expect("atomic symlink replace");

        let meta = std::fs::symlink_metadata(&dest).unwrap();
        assert!(meta.file_type().is_symlink(), "dest must now be a symlink");
        assert_eq!(
            std::fs::read_link(&dest).unwrap(),
            PathBuf::from("rel/tgt.bin")
        );
        assert_eq!(
            temporaries_of(&dest),
            Vec::<std::ffi::OsString>::new(),
            "temp must be renamed away, never leaked"
        );
    }

    /// Pin for the symlink's OWN mtime: `create_symlink_atomic` must
    /// date the LINK, and must never write through it to the target.
    ///
    /// Two traps shape this test.
    ///
    /// 1. `std::fs::metadata()` FOLLOWS a link, so reading the result
    ///    through it would report the TARGET's mtime and the assertion
    ///    would pass even if the link had never been dated at all.
    ///    Everything here reads with `symlink_metadata()` (lstat
    ///    semantics), and the target is deliberately stamped with a
    ///    DIFFERENT mtime, so an accidental follow surfaces as a
    ///    mismatch instead of a silent pass.
    /// 2. Dating a link is a filesystem capability, so a bare on-disk
    ///    assertion would be flaky where the capability is missing. We
    ///    do not answer that with a `cfg` or a skip (both remove the
    ///    verification rather than perform it): we probe the capability
    ///    through the outcome the helper now returns, and assert in
    ///    BOTH branches. Applied -> the link carries the exact seconds
    ///    and nanoseconds. Not applied -> we DETECTED it, with an
    ///    errno, rather than declaring success in silence.
    ///
    /// 3. `utimensat` SUCCEEDS while silently truncating to the
    ///    filesystem's resolution (`s_time_gran`), returning 0 rather
    ///    than an error. So an `Applied` outcome does not promise the
    ///    nanoseconds survived, and asserting the requested value would
    ///    fail on a coarse but perfectly correct filesystem. Every
    ///    timestamp assertion here therefore compares against what this
    ///    filesystem actually STORED (the probe for the link, a
    ///    post-stamp read for the target), never against the value we
    ///    asked for.
    ///
    /// The probe runs on a throwaway link so the real link stays pinned
    /// by the production call inside `create_symlink_atomic`: comment
    /// that call out and this test goes red.
    #[cfg(unix)]
    #[tokio::test]
    async fn create_symlink_atomic_dates_the_link_not_the_target() {
        const LINK_MTIME: i64 = 1_700_000_000;
        const LINK_MTIME_NSEC: i32 = 123_456_000;
        // Deliberately different from the link's: if anything wrote
        // through the link, or if a read followed it, the two values
        // collide and the assertions below catch it.
        const TARGET_MTIME: i64 = 1_600_000_000;
        const TARGET_MTIME_NSEC: u32 = 987_654_000;

        let dir = fresh_tempdir();

        // Real target, relative and inside the download directory so
        // `symlink_target_is_safe` accepts it (safe-links).
        let target = dir.path().join("tgt.bin");
        std::fs::write(&target, b"target payload").unwrap();
        filetime::set_file_mtime(
            &target,
            filetime::FileTime::from_unix_time(TARGET_MTIME, TARGET_MTIME_NSEC),
        )
        .expect("stamp the target with its own distinct mtime");
        // Read back what the filesystem actually STORED, do not assume it
        // kept the nanoseconds: `utimensat` succeeds while silently
        // truncating to the filesystem's resolution (`s_time_gran`), so a
        // coarse but perfectly correct filesystem would fail an assertion
        // written against the requested value. The stored value is the
        // honest baseline for "untouched".
        let target_baseline = filetime::FileTime::from_last_modification_time(
            &std::fs::symlink_metadata(&target).unwrap(),
        );

        // Capability probe, on a link nobody else touches. It answers two
        // questions at once: whether this filesystem can date a link at
        // all, and what it stores when asked for LINK_MTIME.
        let probe = dir.path().join("probe.lnk");
        std::os::unix::fs::symlink("tgt.bin", &probe).unwrap();
        let probe_outcome = set_symlink_times_best_effort(&probe, LINK_MTIME, LINK_MTIME_NSEC);
        let probe_time = filetime::FileTime::from_last_modification_time(
            &std::fs::symlink_metadata(&probe).unwrap(),
        );

        let dest = dir.path().join("dated.lnk");
        let entry = crate::aerorsync::real_wire::FileListEntry {
            flags: 1 << 13,
            path: b"dated.lnk".to_vec(),
            size: 14,
            mtime: LINK_MTIME,
            mtime_nsec: Some(LINK_MTIME_NSEC),
            mode: 0o120_777,
            uid: None,
            uid_name: None,
            gid: None,
            gid_name: None,
            checksum: vec![],
            symlink_target: Some(b"tgt.bin".to_vec()),
            rdev: None,
            xattrs: None,
            acls: None,
        };
        create_symlink_atomic(&entry, &dest, "/remote/dated.lnk")
            .await
            .expect("atomic symlink create");

        // lstat: this describes the LINK. `metadata()` here would
        // follow it and measure the wrong inode.
        let link_meta = std::fs::symlink_metadata(&dest).unwrap();
        assert!(
            link_meta.file_type().is_symlink(),
            "dest must be a symlink, otherwise everything below measures the wrong inode"
        );

        if probe_outcome.applied() {
            // First, close the tautology: an `Applied` outcome must mean
            // the requested time really landed, not that the call
            // returned 0 while leaving the link at creation time. Two
            // seconds of slack covers the coarsest mtime granularity in
            // practice (FAT stores mtime in 2-second units); the gap this
            // catches is ~85 million seconds wide, so the slack costs
            // nothing.
            assert!(
                (probe_time.unix_seconds() - LINK_MTIME).abs() <= 2,
                "an Applied outcome must have really written the requested time to the \
                 link: probe reads {} against the requested {}, which is creation time, \
                 not our value",
                probe_time.unix_seconds(),
                LINK_MTIME
            );
            // Then the real assertion. The probe is the filesystem's own
            // answer to "what do you store for LINK_MTIME", so comparing
            // against it asserts the exact stored value, seconds AND
            // nanoseconds, without assuming a resolution the filesystem
            // never promised. It stays a pin: with the production call
            // gone the link carries creation time, which is nowhere near
            // the probe.
            let link_time = filetime::FileTime::from_last_modification_time(&link_meta);
            assert_eq!(
                link_time, probe_time,
                "the LINK's own mtime must be exactly what this filesystem stores for the \
                 entry's timestamp; reading the target's {} instead would mean we measured \
                 the wrong inode",
                TARGET_MTIME
            );
        } else {
            assert!(
                probe_outcome.errno().is_some(),
                "a non-applied outcome must carry the errno that explains it, never a \
                 silent success: this path is a temp file we built ourselves, so \
                 InvalidPath would be our own bug (got {:?})",
                probe_outcome
            );
        }

        // Holds on every filesystem, capability or not: dating the link
        // must never write through it. This is the assertion that
        // separates "dated the link" from "followed the link and dated
        // the target", which is the real defect introducible here.
        let target_meta = std::fs::symlink_metadata(&target).unwrap();
        let target_time = filetime::FileTime::from_last_modification_time(&target_meta);
        assert_eq!(
            target_time, target_baseline,
            "the target's mtime must survive bit-for-bit: writing through the link is \
             exactly what AT_SYMLINK_NOFOLLOW is there to prevent"
        );
    }

    #[cfg(not(unix))]
    #[tokio::test]
    async fn create_symlink_atomic_fails_closed_on_non_unix() {
        // Compile-surface + behaviour guard for the Windows lane: a
        // symlink entry must surface a typed HardRejection, never a
        // silently materialised regular file (module S_IFREG lesson).
        let dir = fresh_tempdir();
        let dest = dir.path().join("refused.lnk");
        let entry = crate::aerorsync::real_wire::FileListEntry {
            flags: 1 << 13,
            path: b"refused.lnk".to_vec(),
            size: 7,
            mtime: 0,
            mtime_nsec: Some(0),
            mode: 0o120_777,
            uid: None,
            uid_name: None,
            gid: None,
            gid_name: None,
            checksum: vec![],
            symlink_target: Some(b"tgt.bin".to_vec()),
            rdev: None,
            xattrs: None,
            acls: None,
        };
        let err = create_symlink_atomic(&entry, &dest, "/remote/refused.lnk")
            .await
            .unwrap_err();
        assert!(matches!(err, TransferError::Hard { .. }));
        assert!(!dest.exists(), "fail closed: nothing on disk");
    }

    /// Scripted no-op upload session: server preamble + the 5 NDX_DONE
    /// markers the generator emits when nothing needs transferring: the
    /// exact inbound shape of a symlink upload (flist-only, no
    /// signature/delta phases; see
    /// `native_driver::tests::driver_upload_symlink_emits_flist_only_and_finishes_noop`).
    #[cfg(unix)]
    fn symlink_upload_session_inbound() -> Vec<u8> {
        noop_upload_session_inbound(5)
    }

    /// The same session cut after the first `markers` of them.
    fn noop_upload_session_inbound(markers: usize) -> Vec<u8> {
        framed_upload_session(&[(MuxTag::Data, vec![0; markers])])
    }

    fn upload_greeting() -> Vec<u8> {
        use crate::aerorsync::real_wire::{encode_server_preamble, ServerPreamble};
        encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags: 0x87,
            checksum_algos: "md5".to_string(),
            compression_algos: "none zstd".to_string(),
            checksum_seed: 0xDEAD_BEEF,
            consumed: 0,
        })
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn do_upload_detects_symlink_and_bypasses_min_file_size() {
        use crate::aerorsync::mock::{MockRemoteShellTransport, MockTransportConfig};

        let dir = fresh_tempdir();
        std::fs::write(dir.path().join("payload.bin"), b"content").unwrap();
        let link = dir.path().join("up.lnk");
        std::os::unix::fs::symlink("payload.bin", &link).unwrap();

        let transport = MockRemoteShellTransport::new(
            MockTransportConfig::healthy_upload()
                .with_raw_inbound(symlink_upload_session_inbound()),
        );
        // A prohibitive threshold proves the symlink path bypasses the
        // TooSmall gate: rerouting a link to the classic SFTP path would
        // materialise the TARGET content instead of the link.
        let result = do_upload(
            transport,
            CancelHandle::inert(),
            &link,
            "/remote/up.lnk",
            10_000_000,
            PreambleProfile::default(),
            None,
            false,
            false,
        )
        .await
        .expect("symlink upload must succeed despite the min_file_size gate");
        assert_eq!(
            result.total_size,
            "payload.bin".len() as u64,
            "stats total is the target string length (rsync F_LENGTH)"
        );
    }

    /// A link whose session was opened fails as a link, wherever the
    /// connection ends and also when a second session could not be opened. With
    /// no session it is the failure it was.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_that_fails_after_its_session_opened_says_it_is_a_link() {
        use crate::aerorsync::mock::{
            MockRemoteShellTransport, MockTransportConfig, OpenRawStreamBehavior,
        };
        use crate::aerorsync::transport::CommandOutcome;

        let dir = fresh_tempdir();
        let link = dir.path().join("up.lnk");
        std::os::unix::fs::symlink("payload.bin", &link).unwrap();
        let healthy = MockTransportConfig::healthy_upload;
        let whole = symlink_upload_session_inbound();
        let no_open = OpenRawStreamBehavior::Fail("connection reset".into());
        let refused = OpenRawStreamBehavior::Ends {
            inbound: Vec::new(),
            outcome: CommandOutcome::exited(1),
        };
        for (label, config, is_link, transient) in [
            (
                "no byte came",
                healthy().with_raw_inbound(Vec::new()),
                true,
                true,
            ),
            (
                "after the greeting",
                healthy().with_raw_inbound(upload_greeting()),
                true,
                true,
            ),
            (
                "in the last markers",
                healthy().with_raw_inbound(noop_upload_session_inbound(2)),
                true,
                true,
            ),
            (
                "refused after it was sent",
                healthy().with_raw_end(whole, CommandOutcome::exited(23)),
                true,
                false,
            ),
            (
                "the second session did not open",
                healthy().with_raw_open_script(vec![refused, no_open.clone()]),
                true,
                true,
            ),
            (
                "no session opened",
                healthy().with_raw_open_script(vec![no_open.clone(), no_open]),
                false,
                true,
            ),
        ] {
            let error = do_upload(
                MockRemoteShellTransport::new(config),
                CancelHandle::inert(),
                &link,
                "/remote/up.lnk",
                0,
                PreambleProfile::default(),
                None,
                false,
                false,
            )
            .await
            .expect_err(label);
            assert_eq!(
                matches!(error, TransferError::Link { .. }),
                is_link,
                "{label}: {error:?}"
            );
            assert_eq!(
                error.is_transient_channel_drop(),
                transient,
                "{label}: {error:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn do_upload_rejects_non_utf8_symlink_target_hard() {
        use crate::aerorsync::mock::{MockRemoteShellTransport, MockTransportConfig};
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let dir = fresh_tempdir();
        let link = dir.path().join("bad.lnk");
        std::os::unix::fs::symlink(OsStr::from_bytes(b"\xff\xfe-tgt"), &link).unwrap();

        let transport = MockRemoteShellTransport::new(MockTransportConfig::healthy_upload());
        let err = do_upload(
            transport,
            CancelHandle::inert(),
            &link,
            "/remote/bad.lnk",
            0,
            PreambleProfile::default(),
            None,
            false,
            false,
        )
        .await
        .unwrap_err();
        let TransferError::Hard { detail } = &err else {
            panic!("non-UTF-8 target must fail closed, got {err:?}");
        };
        assert!(
            detail.contains("AeroFTP uploads symlinks with UTF-8 targets only"),
            "the refusal names the product policy, not the wire: {detail}"
        );
    }

    /// The two SSH stacks an upload can go over, as the product opens them:
    /// one file on libssh2, a batch on russh.
    #[cfg(all(ci_lane3, unix))]
    async fn lane3_upload_both_ways(
        key_path: &Path,
        local: &Path,
        remote: &str,
    ) -> [Result<TransferReport, TransferError>; 2] {
        use crate::aerorsync::ssh_transport::SshRemoteShellTransport;

        let single = do_upload(
            SshRemoteShellTransport::new(lane3_ssh_config(key_path.to_path_buf())),
            CancelHandle::inert(),
            local,
            remote,
            0,
            PreambleProfile::default(),
            None,
            true,
            false,
        )
        .await;
        let transport = AerorsyncDeltaTransport::new(lane3_ssh_config(key_path.to_path_buf()), 0)
            .with_xattrs(true);
        let batch = transport.open_batch().await.expect("russh connects");
        [single, batch.upload_file(local, remote).await]
    }

    /// Stock rsync closes the protocol in good order when it cannot write the
    /// file and when it refuses an attribute, and exits with 23 both times.
    /// Each is an unconfirmed upload with the server's words, on both stacks,
    /// and the destination shows the difference. In a batch only the refused
    /// file fails.
    #[cfg(all(ci_lane3, unix))]
    #[tokio::test]
    async fn refused_uploads_live_lane_3_are_not_a_success() {
        use crate::aerorsync::types::UploadProof;

        if tokio::net::TcpStream::connect("127.0.0.1:2224")
            .await
            .is_err()
        {
            crate::aerorsync::lane3_skip(format_args!(
                "[lane3-refused] harness not reachable on 127.0.0.1:2224: skipping"
            ));
            return;
        }
        let Some(key_path) = lane3_key_path() else {
            return;
        };
        let server = |command: String| lane3_ssh_testuser(&key_path, &command);
        let refused = |result: Result<TransferReport, TransferError>, words: &str| match result {
            Err(TransferError::Unconfirmed { error } | TransferError::Link { error }) => {
                assert!(error.detail.contains("exited with code 23"), "{error}");
                assert!(error.detail.contains(words), "{error}");
            }
            other => panic!("{other:?}"),
        };

        let dir = fresh_tempdir();
        let local = dir.path().join("new.bin");
        let content = vec![0x5A; 300_000];
        std::fs::write(&local, &content).unwrap();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = format!("/workspace/lane3-refused-{nanos}");
        server(format!(
            "mkdir -p {root}/closed {root}/open && echo old > {root}/closed/old && chmod 555 {root}/closed"
        ));

        for name in ["new", "old"] {
            let remote = format!("{root}/closed/{name}");
            for result in lane3_upload_both_ways(&key_path, &local, &remote).await {
                refused(result, "Permission denied");
            }
        }
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("new.bin", &link).unwrap();
        let remote = format!("{root}/closed/link");
        for result in lane3_upload_both_ways(&key_path, &link, &remote).await {
            refused(result, "Permission denied");
        }
        assert_eq!(server(format!("ls {root}/closed")), "old");
        assert_eq!(server(format!("cat {root}/closed/old")), "old");

        // New, in the place of another, and into a folder that is not there.
        server(format!("echo old > {root}/open/old"));
        for name in ["new", "old"] {
            let remote = format!("{root}/open/{name}");
            for result in lane3_upload_both_ways(&key_path, &local, &remote).await {
                let report = result.expect("nothing is in the way");
                assert_eq!(report.upload_proof, Some(UploadProof::Confirmed), "{name}");
                assert_eq!(report.warnings, Vec::<String>::new(), "{name}");
            }
            let remote = format!("{root}/open/{name}-link");
            for result in lane3_upload_both_ways(&key_path, &link, &remote).await {
                let report = result.expect("nothing is in the way");
                assert_eq!(report.upload_proof, Some(UploadProof::Confirmed), "{name}");
            }
            assert_eq!(server(format!("readlink {remote}")), "new.bin");
        }
        assert_eq!(std::fs::read(&local).unwrap(), content);
        assert_eq!(std::fs::read_link(&link).unwrap(), Path::new("new.bin"));
        let remote = format!("{root}/gone/new");
        for result in lane3_upload_both_ways(&key_path, &local, &remote).await {
            let error = result.expect_err("rsync makes no parent folder");
            let soft =
                crate::aerorsync::fallback_policy::FallbackVerdict::AttemptClassicSftpFallback;
            assert_eq!(error.verdict(), Some(soft), "{error:?}");
            assert!(
                !matches!(error, TransferError::Unconfirmed { .. }),
                "{error:?}"
            );
        }
        server(format!("rm {root}/open/*"));

        // tmpfs takes an attribute that the disk of the server does not. The
        // workspace can be a tmpfs of this machine too, the home cannot.
        let roomy = tempfile::tempdir_in("/dev/shm").unwrap();
        let marked = roomy.path().join("marked.bin");
        std::fs::write(&marked, &content).unwrap();
        lane3_local_set_user_xattr(&marked, "user.aerorsync.big", &[b'x'; 20_000]);
        let remote = format!("/home/testuser/marked-{nanos}");
        let mut attribute_told = 0;
        for result in lane3_upload_both_ways(&key_path, &marked, &remote).await {
            // The content is in its place: the server confirms it and exits
            // with 23 for the attribute.
            let report = result.expect("the file arrives");
            assert_eq!(report.upload_proof, Some(UploadProof::Confirmed));
            attribute_told += usize::from(report.warnings.iter().any(|w| w.contains("xattr")));
        }
        assert!(
            attribute_told > 0,
            "the server's words were never there in time"
        );
        let arrived = server(format!("sha256sum < {remote}; rm {remote}"));
        let sent = lane3_local_sha256(&marked);
        assert!(arrived.starts_with(&sent), "{arrived}");

        let transport = AerorsyncDeltaTransport::new(lane3_ssh_config(key_path.clone()), 0);
        let batch = transport.open_batch().await.expect("russh connects");
        for (name, arrives) in [("open/1", true), ("closed/2", false), ("open/3", true)] {
            let result = batch.upload_file(&local, &format!("{root}/{name}")).await;
            assert_eq!(result.is_ok(), arrives, "{name}: {result:?}");
        }
        assert_eq!(server(format!("ls {root}/open")), "1\n3");
        let stats = Box::new(batch).batch_totals().await;
        assert_eq!((stats.session_count, stats.files_transferred), (1, 2));
        server(format!("chmod 755 {root}/closed && rm -r {root}"));
    }

    /// A download of something the server cannot read fails with the server's
    /// words, and the file that was here stays as it was.
    #[cfg(all(ci_lane3, unix))]
    #[tokio::test]
    async fn refused_downloads_live_lane_3_keep_the_local_file() {
        use crate::aerorsync::ssh_transport::SshRemoteShellTransport;

        if tokio::net::TcpStream::connect("127.0.0.1:2224")
            .await
            .is_err()
        {
            crate::aerorsync::lane3_skip(format_args!(
                "[lane3-refused] harness not reachable on 127.0.0.1:2224: skipping"
            ));
            return;
        }
        let Some(key_path) = lane3_key_path() else {
            return;
        };
        let dir = fresh_tempdir();
        let local = dir.path().join("here.bin");
        std::fs::write(&local, b"the old content").unwrap();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = format!("/workspace/lane3-unread-{nanos}");
        lane3_ssh_testuser(
            &key_path,
            &format!("mkdir {root} && echo secret > {root}/closed && chmod 000 {root}/closed"),
        );
        for (name, words) in [("missing", "No such file"), ("closed", "Permission denied")] {
            let remote = format!("{root}/{name}");
            let single = do_download(
                SshRemoteShellTransport::new(lane3_ssh_config(key_path.clone())),
                CancelHandle::inert(),
                &remote,
                &local,
                PreambleProfile::default(),
                None,
                false,
                false,
                false,
            )
            .await;
            let transport = AerorsyncDeltaTransport::new(lane3_ssh_config(key_path.clone()), 0);
            let batch = transport.open_batch().await.expect("russh connects");
            let batched = batch.download_file(&remote, &local).await;
            for result in [single, batched] {
                match result {
                    Err(TransferError::Native { error, .. }) => {
                        assert!(error.detail.contains(words), "{name}: {error}");
                    }
                    other => panic!("{name}: {other:?}"),
                }
                assert_eq!(std::fs::read(&local).unwrap(), b"the old content");
                assert_eq!(temporaries_of(&local), Vec::<std::ffi::OsString>::new());
            }
        }
        lane3_ssh_testuser(
            &key_path,
            &format!("chmod 644 {root}/closed && rm -r {root}"),
        );
    }

    /// Scripted symlink download session: preamble + flist carrying one
    /// S_IFLNK entry (target string, no flist checksum) + terminator,
    /// then directly the sender finish tail (3 NDX_DONE + SummaryFrame +
    /// trailing marker). No signature echo and no delta stream: the
    /// generator never requests symlinks.
    #[cfg(unix)]
    fn symlink_download_session_inbound(link_name: &str, target: &str) -> Vec<u8> {
        use crate::aerorsync::real_wire::{
            encode_file_list_entry, encode_file_list_terminator, encode_server_preamble,
            encode_summary_frame, FileListCodecState, FileListDecodeOptions, FileListEntry,
            MuxHeader, MuxTag, ServerPreamble, SummaryFrame,
        };

        fn mux(payload: &[u8]) -> Vec<u8> {
            let header = MuxHeader {
                tag: MuxTag::Data,
                length: payload.len() as u32,
            };
            let mut out = header.encode().to_vec();
            out.extend_from_slice(payload);
            out
        }

        let entry = FileListEntry {
            flags: 1 << 13, // XMIT_MOD_NSEC: explicit first-entry shape
            path: link_name.as_bytes().to_vec(),
            size: target.len() as i64,
            mtime: 1_750_000_000,
            mtime_nsec: Some(0),
            mode: 0o120_777,
            // The session preserves neither owner nor group, so no id
            // travels and the encoder refuses one.
            uid: None,
            uid_name: None,
            gid: None,
            gid_name: None,
            checksum: vec![],
            symlink_target: Some(target.as_bytes().to_vec()),
            rdev: None,
            xattrs: None,
            acls: None,
        };
        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: true,
            always_checksum: true,
            csum_len: 16,
            preserve_uid: false,
            preserve_gid: false,
            preserve_acls: false,
            preserve_xattrs: false,
            preserve_links: true,
            preserve_devices: false,
            preserve_specials: false,
            safe_file_list: true,
            require_utf8_names: false,
        };
        let mut finish_tail = vec![0x00; 3];
        finish_tail.extend_from_slice(&encode_summary_frame(
            &SummaryFrame {
                total_read: 100,
                total_written: target.len() as i64,
                total_size: target.len() as i64,
                flist_buildtime: Some(1),
                flist_xfertime: Some(0),
            },
            31,
        ));

        let mut inbound = encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags: 0x87,
            checksum_algos: "md5".to_string(),
            compression_algos: "none zstd".to_string(),
            checksum_seed: 0xDEAD_BEEF,
            consumed: 0,
        });
        inbound.extend_from_slice(&mux(&encode_file_list_entry(
            &entry,
            &opts,
            &mut FileListCodecState::new(),
        )));
        inbound.extend_from_slice(&mux(&encode_file_list_terminator(&opts)));
        inbound.extend_from_slice(&mux(&finish_tail));
        inbound.extend_from_slice(&mux(&[0x00]));
        inbound
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn do_download_creates_symlink_end_to_end() {
        use crate::aerorsync::mock::{MockRemoteShellTransport, MockTransportConfig};

        let dir = fresh_tempdir();
        let local = dir.path().join("down.lnk");
        // Safe-links (audit S1): a representative in-directory target. An
        // escaping target (`../...`) is covered by
        // `create_symlink_atomic_refuses_unsafe_target_fail_closed`.
        let target = "rel/tgt.bin";
        let transport = MockRemoteShellTransport::new(
            MockTransportConfig::healthy_upload()
                .with_raw_inbound(symlink_download_session_inbound("down.lnk", target)),
        );
        let report = do_download(
            transport,
            CancelHandle::inert(),
            "/remote/down.lnk",
            &local,
            PreambleProfile::default(),
            None,
            false,
            false,
            false,
        )
        .await
        .expect("symlink download must create the link");
        assert_eq!(report.total_size, target.len() as u64);

        let meta = std::fs::symlink_metadata(&local).unwrap();
        assert!(meta.file_type().is_symlink(), "local must be a symlink");
        assert_eq!(std::fs::read_link(&local).unwrap(), PathBuf::from(target));
        assert_eq!(
            temporaries_of(&local),
            Vec::<std::ffi::OsString>::new(),
            "streaming + symlink temps must be gone"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn do_download_symlink_replaces_existing_regular_file() {
        use crate::aerorsync::mock::{MockRemoteShellTransport, MockTransportConfig};

        let dir = fresh_tempdir();
        let local = dir.path().join("was-file.lnk");
        std::fs::write(&local, b"stale regular baseline").unwrap();
        let target = "tgt-after.bin";
        let transport = MockRemoteShellTransport::new(
            MockTransportConfig::healthy_upload()
                .with_raw_inbound(symlink_download_session_inbound("was-file.lnk", target)),
        );
        do_download(
            transport,
            CancelHandle::inert(),
            "/remote/was-file.lnk",
            &local,
            PreambleProfile::default(),
            None,
            false,
            false,
            false,
        )
        .await
        .expect("symlink download over an existing regular file");

        let meta = std::fs::symlink_metadata(&local).unwrap();
        assert!(
            meta.file_type().is_symlink(),
            "regular file must be atomically replaced by the link"
        );
        assert_eq!(std::fs::read_link(&local).unwrap(), PathBuf::from(target));
    }

    // -- Y-RSC.4 live lane 3 (stock rsync 3.2.7 over SSH, port 2224) --------
    //
    // Gated like the native_driver live tests: compiled only under
    // `RUSTFLAGS='--cfg ci_lane3'`, skip-graceful when the Docker
    // harness is not reachable. Server-side setup/verification runs over
    // SSH as root with the same capture key (readlink / ln -s).

    #[cfg(all(ci_lane3, unix))]
    fn lane3_key_path() -> Option<PathBuf> {
        let key_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/aerorsync/capture/keys/id_ed25519");
        if key_path.exists() {
            Some(key_path)
        } else {
            crate::aerorsync::lane3_skip(format_args!(
                "[lane3-symlink] ssh key not found at {key_path:?}: skipping"
            ));
            None
        }
    }

    #[cfg(all(ci_lane3, unix))]
    fn lane3_ssh_config(key_path: PathBuf) -> crate::aerorsync::ssh_transport::SshTransportConfig {
        use crate::aerorsync::ssh_transport::SshHostKeyPolicy;
        use crate::aerorsync::transport::RemoteExecRequest;
        crate::aerorsync::ssh_transport::SshTransportConfig {
            host: "127.0.0.1".into(),
            port: 2224,
            username: "testuser".into(),
            private_key_path: key_path,
            connect_timeout_ms: 10_000,
            io_timeout_ms: 30_000,
            worker_idle_poll_ms: 250,
            max_frame_size: 1 << 20,
            host_key_policy: SshHostKeyPolicy::AcceptAny,
            probe_request: RemoteExecRequest {
                program: "rsync".into(),
                args: vec!["--version".into()],
                environment: Vec::new(),
            },
            auth_password: None,
            auth_agent: false,
            pinned_private_key: None,
            pinned_password: false,
        }
    }

    /// Run a shell command on the harness as root over SSH and return
    /// trimmed stdout. Panics on a non-zero exit so a broken harness
    /// surfaces loudly instead of producing vacuous assertions.
    #[cfg(all(ci_lane3, unix))]
    fn lane3_ssh_testuser(key_path: &Path, command: &str) -> String {
        let out = std::process::Command::new("ssh")
            .args([
                "-p",
                "2224",
                "-i",
                key_path.to_str().expect("key path is UTF-8"),
                "-o",
                "StrictHostKeyChecking=no",
                "-o",
                "UserKnownHostsFile=/dev/null",
                "-o",
                "BatchMode=yes",
                "testuser@127.0.0.1",
                command,
            ])
            .output()
            .expect("spawn ssh for harness verification");
        assert!(
            out.status.success(),
            "harness ssh command failed ({}): {}",
            command,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// (a) Upload a local symlink with a relative target through the
    /// production `do_upload` path (symlink_metadata detection included)
    /// and verify server-side over SSH that `readlink` returns the
    /// identical target and the file type is a symlink.
    #[cfg(all(ci_lane3, unix))]
    #[tokio::test]
    async fn delta_upload_symlink_live_lane_3_readlink_identical() {
        use crate::aerorsync::ssh_transport::SshRemoteShellTransport;

        if tokio::net::TcpStream::connect("127.0.0.1:2224")
            .await
            .is_err()
        {
            crate::aerorsync::lane3_skip(format_args!(
                "[lane3-symlink] harness not reachable on 127.0.0.1:2224: skipping"
            ));
            return;
        }
        let Some(key_path) = lane3_key_path() else {
            return;
        };

        let dir = fresh_tempdir();
        let relative_target = "lane3-up-target.bin";
        std::fs::write(dir.path().join(relative_target), b"lane3 payload").unwrap();
        let link = dir.path().join("lane3-up.lnk");
        std::os::unix::fs::symlink(relative_target, &link).unwrap();

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let remote_path = format!("/workspace/lane3-symlink-up-{nanos}.lnk");

        let transport = SshRemoteShellTransport::new(lane3_ssh_config(key_path.clone()));
        let report = do_upload(
            transport,
            CancelHandle::inert(),
            &link,
            &remote_path,
            1_000_000, // prohibitive threshold: symlinks must bypass TooSmall
            PreambleProfile::for_host("127.0.0.1"),
            None,
            false,
            false,
        )
        .await
        .expect("live symlink upload against stock rsync");
        assert_eq!(report.total_size, relative_target.len() as u64);

        let observed = lane3_ssh_testuser(&key_path, &format!("readlink '{remote_path}'"));
        eprintln!("[lane3-symlink] server readlink: {observed}");
        assert_eq!(
            observed, relative_target,
            "server-side readlink must be identical to the uploaded target"
        );
        let ftype = lane3_ssh_testuser(
            &key_path,
            &format!("test -L '{remote_path}' && echo symlink || echo other"),
        );
        assert_eq!(ftype, "symlink", "server-side file type must be a symlink");
    }

    /// (b) Create a symlink server-side over SSH, download it through
    /// the production `do_download` path, and verify the local link is
    /// readlink-identical.
    #[cfg(all(ci_lane3, unix))]
    #[tokio::test]
    async fn delta_download_symlink_live_lane_3_readlink_identical() {
        use crate::aerorsync::ssh_transport::SshRemoteShellTransport;

        if tokio::net::TcpStream::connect("127.0.0.1:2224")
            .await
            .is_err()
        {
            crate::aerorsync::lane3_skip(format_args!(
                "[lane3-symlink] harness not reachable on 127.0.0.1:2224: skipping"
            ));
            return;
        }
        let Some(key_path) = lane3_key_path() else {
            return;
        };

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let relative_target = format!("lane3-dl-target-{nanos}.bin");
        let remote_link = format!("/workspace/lane3-symlink-dl-{nanos}.lnk");
        lane3_ssh_testuser(
            &key_path,
            &format!("ln -sfn '{relative_target}' '{remote_link}' && readlink '{remote_link}'"),
        );

        let dir = fresh_tempdir();
        let local = dir.path().join("lane3-dl.lnk");
        let transport = SshRemoteShellTransport::new(lane3_ssh_config(key_path.clone()));
        let report = do_download(
            transport,
            CancelHandle::inert(),
            &remote_link,
            &local,
            PreambleProfile::for_host("127.0.0.1"),
            None,
            false,
            false,
            false,
        )
        .await
        .expect("live symlink download against stock rsync");
        assert_eq!(report.total_size, relative_target.len() as u64);

        let meta = std::fs::symlink_metadata(&local).expect("local link created");
        assert!(meta.file_type().is_symlink(), "local must be a symlink");
        let observed = std::fs::read_link(&local).expect("read_link");
        eprintln!(
            "[lane3-symlink] local readlink: {}",
            observed.to_string_lossy()
        );
        assert_eq!(observed, PathBuf::from(&relative_target));
        assert_eq!(
            temporaries_of(&local),
            Vec::<std::ffi::OsString>::new(),
            "no temp leftovers after live download"
        );
    }

    /// A real peer that negotiates a compressor we cannot drive must fail
    /// before commit through the typed fallback envelope, not as a malformed
    /// frame and not after publishing a partial destination.
    ///
    /// The default advertisement cannot reach this branch by construction
    /// (`zstd zlibx none`). This lane deliberately models the documented
    /// `AEROFTP_RSYNC_COMPRESS_ALGOS="zlib none"` escape hatch without
    /// mutating process-global environment state while the other lane-3 tests
    /// run in parallel.
    #[cfg(all(ci_lane3, unix))]
    #[tokio::test]
    async fn delta_upload_unsupported_compressor_live_lane_3_routes_to_fallback() {
        use crate::aerorsync::ssh_transport::SshRemoteShellTransport;

        if tokio::net::TcpStream::connect("127.0.0.1:2224")
            .await
            .is_err()
        {
            crate::aerorsync::lane3_skip(format_args!(
                "[lane3-unsupported-compressor] harness not reachable on 127.0.0.1:2224: skipping"
            ));
            return;
        }
        let Some(key_path) = lane3_key_path() else {
            return;
        };

        let dir = fresh_tempdir();
        let local = dir.path().join("unsupported-compressor.bin");
        let payload = vec![0xA5; 256 * 1024];
        std::fs::write(&local, &payload).expect("write local payload");

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let remote_path = format!("/workspace/lane3-unsupported-compressor-{nanos}.bin");
        let transport = SshRemoteShellTransport::new(lane3_ssh_config(key_path.clone()));
        let profile = PreambleProfile {
            checksum_algos: PreambleProfile::default().checksum_algos,
            compression_algos: "zlib none".to_string(),
        };

        let error = do_upload(
            transport,
            CancelHandle::inert(),
            &local,
            &remote_path,
            0,
            profile,
            None,
            false,
            false,
        )
        .await
        .expect_err("stock rsync must negotiate zlib and enter the typed fallback path");

        // The module reports the typed cause; the rendering into the
        // `-1` fallback envelope belongs to the application adapter and
        // is pinned there. What has to be true here is that the refusal
        // is pre-commit and names what caused it.
        match error {
            TransferError::Native {
                error: cause,
                committed,
            } => {
                assert!(!committed, "the refusal happens before any commit");
                assert_eq!(
                    cause.kind,
                    crate::aerorsync::types::AerorsyncErrorKind::NegotiationFailed,
                    "fallback must retain the typed cause: {cause:?}"
                );
                assert!(
                    cause.detail.contains("zlib"),
                    "fallback must name the unsupported negotiated codec: {}",
                    cause.detail
                );
            }
            other => panic!("unsupported compressor must stay fallback-eligible, got {other:?}"),
        }

        let publication = lane3_ssh_testuser(
            &key_path,
            &format!("test ! -e '{remote_path}' && echo absent || echo published"),
        );
        assert_eq!(
            publication, "absent",
            "a pre-commit fallback must not publish the remote target"
        );
    }

    /// A real peer that negotiates a checksum we cannot drive must fail
    /// before commit through the typed fallback envelope, not as a
    /// malformed frame and not after publishing a partial destination.
    ///
    /// The default advertisement cannot reach this branch by construction
    /// (`xxh128 xxh3 xxh64 md5 md4`). This lane deliberately models the
    /// documented `AEROFTP_RSYNC_CSUM_ALGOS="none"` escape hatch without
    /// mutating process-global environment state while the other lane-3
    /// tests run in parallel.
    #[cfg(all(ci_lane3, unix))]
    #[tokio::test]
    async fn delta_upload_unsupported_checksum_live_lane_3_routes_to_fallback() {
        use crate::aerorsync::ssh_transport::SshRemoteShellTransport;

        if tokio::net::TcpStream::connect("127.0.0.1:2224")
            .await
            .is_err()
        {
            crate::aerorsync::lane3_skip(format_args!(
                "[lane3-unsupported-checksum] harness not reachable on 127.0.0.1:2224: skipping"
            ));
            return;
        }
        let Some(key_path) = lane3_key_path() else {
            return;
        };

        let dir = fresh_tempdir();
        let local = dir.path().join("unsupported-checksum.bin");
        let payload = vec![0xA5; 256 * 1024];
        std::fs::write(&local, &payload).expect("write local payload");

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let remote_path = format!("/workspace/lane3-unsupported-checksum-{nanos}.bin");
        let transport = SshRemoteShellTransport::new(lane3_ssh_config(key_path.clone()));
        let profile = PreambleProfile {
            checksum_algos: "none".to_string(),
            compression_algos: PreambleProfile::default().compression_algos,
        };

        let error = do_upload(
            transport,
            CancelHandle::inert(),
            &local,
            &remote_path,
            0,
            profile,
            None,
            false,
            false,
        )
        .await
        .expect_err("stock rsync must negotiate none and enter the typed fallback path");

        // The module reports the typed cause; the rendering into the
        // `-1` fallback envelope belongs to the application adapter and
        // is pinned there. What has to be true here is that the refusal
        // is pre-commit and names what caused it.
        match error {
            TransferError::Native {
                error: cause,
                committed,
            } => {
                assert!(!committed, "the refusal happens before any commit");
                assert_eq!(
                    cause.kind,
                    crate::aerorsync::types::AerorsyncErrorKind::NegotiationFailed,
                    "fallback must retain the typed cause: {cause:?}"
                );
                assert!(
                    cause.detail.contains("none"),
                    "fallback must name the unsupported negotiated checksum: {}",
                    cause.detail
                );
            }
            other => panic!("unsupported checksum must stay fallback-eligible, got {other:?}"),
        }

        let publication = lane3_ssh_testuser(
            &key_path,
            &format!("test ! -e '{remote_path}' && echo absent || echo published"),
        );
        assert_eq!(
            publication, "absent",
            "a pre-commit fallback must not publish the remote target"
        );
    }

    // -- B4 / X.6 live lane 3 xattr acceptance (stock rsync 3.2.7, -X) ------
    //
    // Production still defaults preserve_xattrs=false; these tests opt in
    // via AerorsyncDeltaTransport::with_xattrs(true) only. Remote verify
    // uses python3+ctypes (attr-utils CLI is absent on host and container).

    /// Apply a single `user.*` xattr on a local path via the public apply
    /// path (same libc setxattr the production download uses).
    #[cfg(all(ci_lane3, unix))]
    fn lane3_local_set_user_xattr(path: &Path, name: &str, value: &[u8]) {
        use crate::aerorsync::real_wire::XattrPair;
        use crate::aerorsync::xattr_fs::{apply_xattrs, XattrApplyOutcome};
        match apply_xattrs(path, &[XattrPair::inline(name, value.to_vec())], true) {
            XattrApplyOutcome::Applied { count } => {
                assert!(count >= 1, "setxattr wrote zero pairs for {name}");
            }
            other => panic!("local setxattr for {name} failed: {other:?}"),
        }
    }

    /// Read one remote xattr as raw bytes (None if missing / ENODATA).
    /// Paths and names are under test control (no shell metacharacters).
    #[cfg(all(ci_lane3, unix))]
    fn lane3_remote_get_xattr(key_path: &Path, remote_path: &str, name: &str) -> Option<Vec<u8>> {
        lane3_remote_get_xattr_maybe_nofollow(key_path, remote_path, name, false)
    }

    /// Same probe, but reading the **link itself** (`lgetxattr`) instead of
    /// its target. R2 needs this: asking `getxattr` about an uploaded symlink
    /// resolves the target, and when that target does not exist remotely the
    /// call returns ENOENT - which would make "the link carries no attribute"
    /// pass for the wrong reason. See
    /// `delta_upload_symlink_xattr_not_inherited_live_lane_3`, which asserts
    /// both probes to keep that distinction observable.
    #[cfg(all(ci_lane3, unix))]
    fn lane3_remote_lget_xattr(key_path: &Path, remote_path: &str, name: &str) -> Option<Vec<u8>> {
        lane3_remote_get_xattr_maybe_nofollow(key_path, remote_path, name, true)
    }

    #[cfg(all(ci_lane3, unix))]
    fn lane3_remote_get_xattr_maybe_nofollow(
        key_path: &Path,
        remote_path: &str,
        name: &str,
        nofollow: bool,
    ) -> Option<Vec<u8>> {
        let func = if nofollow { "lgetxattr" } else { "getxattr" };
        let cmd = format!(
            r#"python3 - <<'PY'
import ctypes, base64, errno, sys
L = ctypes.CDLL(None, use_errno=True)
F = L.{func}
F.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_void_p, ctypes.c_size_t]
F.restype = ctypes.c_ssize_t
p = b"{remote_path}"
n = b"{name}"
ctypes.set_errno(0)
s = F(p, n, None, 0)
if s < 0:
    e = ctypes.get_errno()
    if e == errno.ENODATA:
        print("MISSING")
        sys.exit(0)
    sys.stderr.write("probe failed: errno " + str(e) + " " + errno.errorcode.get(e, "?") + "\n")
    sys.exit(1)
b = ctypes.create_string_buffer(s)
ctypes.set_errno(0)
g = F(p, n, b, s)
if g < 0:
    e = ctypes.get_errno()
    sys.stderr.write("read failed: errno " + str(e) + " " + errno.errorcode.get(e, "?") + "\n")
    sys.exit(1)
print("OK " + base64.b64encode(b.raw[:g]).decode())
PY"#
        );
        let out = lane3_ssh_testuser(key_path, &cmd);
        // "Absent" must mean ENODATA and nothing else. The first version of
        // this probe printed MISSING on *any* first-call failure and mapped an
        // empty stdout to `None`, so a wrong path, a permission error or an
        // unreadable namespace all read as "the attribute is not there" - and
        // every `expect_absent` assertion in this file would have passed
        // without the probe ever having worked. Reported by CodeRabbit on #487.
        //
        // The value is prefixed rather than printed bare for the same reason:
        // an attribute whose value is legitimately empty is otherwise
        // indistinguishable from a probe that produced no output at all.
        // `lane3_ssh_testuser` already panics on a non-zero exit and quotes
        // stderr, so the errno lands in the failure message.
        if out == "MISSING" {
            return None;
        }
        if out == "OK" {
            // Trailing whitespace is trimmed by the ssh helper, so an empty
            // value arrives as the bare marker.
            return Some(Vec::new());
        }
        let Some(b64) = out.strip_prefix("OK ") else {
            panic!("remote xattr probe for {name} on {remote_path} returned {out:?}");
        };
        use base64::Engine as _;
        Some(
            base64::engine::general_purpose::STANDARD
                .decode(b64)
                .expect("remote getxattr base64"),
        )
    }

    /// Seed a remote regular file with a `user.*` xattr (value as base64).
    #[cfg(all(ci_lane3, unix))]
    fn lane3_remote_set_xattr(key_path: &Path, remote_path: &str, name: &str, value: &[u8]) {
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD.encode(value);
        let cmd = format!(
            r#"python3 - <<'PY'
import ctypes, base64, sys
L = ctypes.CDLL(None, use_errno=True)
L.setxattr.argtypes = [
    ctypes.c_char_p, ctypes.c_char_p, ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int
]
L.setxattr.restype = ctypes.c_int
p = b"{remote_path}"
n = b"{name}"
v = base64.b64decode("{b64}")
rc = L.setxattr(p, n, v, len(v), 0)
if rc != 0:
    raise SystemExit("setxattr failed rc=%s errno=%s" % (rc, ctypes.get_errno()))
print("ok")
PY"#
        );
        let out = lane3_ssh_testuser(key_path, &cmd);
        assert_eq!(out, "ok", "remote setxattr for {name}");
    }

    #[cfg(all(ci_lane3, unix))]
    fn lane3_remote_sha256(key_path: &Path, remote_path: &str) -> String {
        lane3_ssh_testuser(
            key_path,
            &format!("sha256sum '{remote_path}' | awk '{{print $1}}'"),
        )
    }

    #[cfg(all(ci_lane3, unix))]
    fn lane3_local_sha256(path: &Path) -> String {
        use sha2::{Digest, Sha256};
        use std::io::Read;
        let mut f = std::fs::File::open(path).expect("open local for sha256");
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = f.read(&mut buf).expect("read");
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        format!("{:x}", hasher.finalize())
    }

    /// Shared cold-upload path: local file (+ optional xattrs) through
    /// `AerorsyncDeltaTransport::with_xattrs(true)` against stock rsync.
    #[cfg(all(ci_lane3, unix))]
    async fn lane3_xattr_upload_and_verify(
        label: &str,
        payload: &[u8],
        attrs: &[(&str, &[u8])],
        expect_absent: &[&str],
    ) {
        if tokio::net::TcpStream::connect("127.0.0.1:2224")
            .await
            .is_err()
        {
            crate::aerorsync::lane3_skip(format_args!(
                "[lane3-xattr] harness not reachable on 127.0.0.1:2224: skipping"
            ));
            return;
        }
        let Some(key_path) = lane3_key_path() else {
            return;
        };

        let dir = fresh_tempdir();
        let local = dir.path().join(format!("{label}.bin"));
        std::fs::write(&local, payload).expect("write local payload");
        for (name, value) in attrs {
            lane3_local_set_user_xattr(&local, name, value);
        }

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let remote_path = format!("/workspace/lane3-xattr-{label}-{nanos}.bin");

        let transport =
            AerorsyncDeltaTransport::new(lane3_ssh_config(key_path.clone()), 0).with_xattrs(true);
        let report = transport
            .upload_inner(&local, &remote_path, None)
            .await
            .unwrap_or_else(|e| panic!("[{label}] live xattr upload failed: {e:?}"));
        assert_eq!(
            report.total_size,
            payload.len() as u64,
            "[{label}] transferred size"
        );

        let local_hash = lane3_local_sha256(&local);
        let remote_hash = lane3_remote_sha256(&key_path, &remote_path);
        assert_eq!(
            remote_hash, local_hash,
            "[{label}] content sha256 must match after xattr session"
        );

        for (name, value) in attrs {
            let got = lane3_remote_get_xattr(&key_path, &remote_path, name);
            assert_eq!(
                got.as_deref(),
                Some(*value),
                "[{label}] remote xattr {name} must match local value"
            );
            eprintln!(
                "[lane3-xattr] {label}: remote {name} ok ({} bytes)",
                value.len()
            );
        }
        for name in expect_absent {
            let got = lane3_remote_get_xattr(&key_path, &remote_path, name);
            assert!(
                got.is_none(),
                "[{label}] remote must not invent xattr {name}: got {got:?}"
            );
        }

        // Clean remote artifact so reruns do not fill /workspace.
        let _ = lane3_ssh_testuser(&key_path, &format!("rm -f '{remote_path}'"));
    }

    /// (1) Inline: value ≤ MAX_FULL_DATUM (32 B) rides in the file-list blob.
    #[cfg(all(ci_lane3, unix))]
    #[tokio::test]
    async fn delta_upload_xattr_inline_live_lane_3() {
        let value = b"hello-inline-xattr"; // 18 B ≤ 32
        assert!(value.len() <= crate::aerorsync::real_wire::MAX_FULL_DATUM);
        lane3_xattr_upload_and_verify(
            "inline",
            b"lane3-xattr-inline-payload-v1",
            &[("user.aeroftp.test", value.as_slice())],
            &[],
        )
        .await;
    }

    /// (2) OOB: value > MAX_FULL_DATUM travels as digest + out-of-band section.
    #[cfg(all(ci_lane3, unix))]
    #[tokio::test]
    async fn delta_upload_xattr_oob_live_lane_3() {
        let value = vec![b'O'; crate::aerorsync::real_wire::MAX_FULL_DATUM + 64];
        assert!(value.len() > crate::aerorsync::real_wire::MAX_FULL_DATUM);
        // Small payload (same class as inline). Larger bodies are covered
        // by content-parity lane3 tests; here we pin the OOB xattr path.
        let payload = b"lane3-xattr-oob-payload-small";
        lane3_xattr_upload_and_verify(
            "oob",
            payload,
            &[("user.aeroftp.oob", value.as_slice())],
            &[],
        )
        .await;
    }

    /// (3) Binary value with an interior NUL (must not truncate at C string).
    #[cfg(all(ci_lane3, unix))]
    #[tokio::test]
    async fn delta_upload_xattr_binary_nul_live_lane_3() {
        let value: &[u8] = b"pre\x00mid\xffpost";
        lane3_xattr_upload_and_verify(
            "binul",
            b"lane3-xattr-binary-nul-payload",
            &[("user.aeroftp.binul", value)],
            &[],
        )
        .await;
    }

    /// (4) Session negotiates `-X` but the file carries no user xattrs:
    /// content stays identical and the peer must not desync.
    #[cfg(all(ci_lane3, unix))]
    #[tokio::test]
    async fn delta_upload_xattr_none_with_x_flag_live_lane_3() {
        lane3_xattr_upload_and_verify(
            "noxattr",
            b"lane3-xattr-session-on-but-empty-attrs",
            &[],
            &[
                "user.aeroftp.test",
                "user.aeroftp.oob",
                "user.aeroftp.binul",
            ],
        )
        .await;
    }

    /// (5) Download twin: seed remote xattr over SSH, pull with
    /// `.with_xattrs(true)`, assert local `read_user_xattrs` matches.
    #[cfg(all(ci_lane3, unix))]
    #[tokio::test]
    async fn delta_download_xattr_live_lane_3() {
        use crate::aerorsync::xattr_fs::read_user_xattrs;

        if tokio::net::TcpStream::connect("127.0.0.1:2224")
            .await
            .is_err()
        {
            crate::aerorsync::lane3_skip(format_args!(
                "[lane3-xattr] harness not reachable on 127.0.0.1:2224: skipping"
            ));
            return;
        }
        let Some(key_path) = lane3_key_path() else {
            return;
        };

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let remote_path = format!("/workspace/lane3-xattr-dl-{nanos}.bin");
        let payload = b"lane3-xattr-download-payload-v1";
        let attr_name = "user.aeroftp.dl";
        let attr_value: &[u8] = b"from-remote\x00ok";

        // Seed remote file + xattr (content via python, xattr via ctypes).
        use base64::Engine as _;
        let payload_b64 = base64::engine::general_purpose::STANDARD.encode(payload);
        lane3_ssh_testuser(
            &key_path,
            &format!(
                r#"python3 - <<'PY'
import base64
open("{remote_path}", "wb").write(base64.b64decode("{payload_b64}"))
print("seeded")
PY"#
            ),
        );
        lane3_remote_set_xattr(&key_path, &remote_path, attr_name, attr_value);

        let dir = fresh_tempdir();
        let local = dir.path().join("lane3-xattr-dl.bin");
        let transport =
            AerorsyncDeltaTransport::new(lane3_ssh_config(key_path.clone()), 0).with_xattrs(true);
        let report = transport
            .download_inner(&remote_path, &local, None)
            .await
            .expect("live xattr download against stock rsync");
        assert_eq!(report.total_size, payload.len() as u64);

        let got_bytes = std::fs::read(&local).expect("read downloaded file");
        assert_eq!(got_bytes.as_slice(), payload, "download content must match");

        let pairs = read_user_xattrs(&local).expect("read local xattrs after download");
        let found = pairs.iter().find(|p| p.name == attr_name);
        assert!(
            found.is_some(),
            "expected {attr_name} after download, got {pairs:?}"
        );
        assert_eq!(
            found.and_then(|p| p.datum.bytes()),
            Some(attr_value),
            "downloaded xattr value must match remote seed"
        );
        eprintln!(
            "[lane3-xattr] download: local {attr_name} ok ({} bytes)",
            attr_value.len()
        );

        let _ = lane3_ssh_testuser(&key_path, &format!("rm -f '{remote_path}'"));
    }

    /// (5b) Download of values longer than `MAX_FULL_DATUM`. The file list
    /// carries only a digest for those, and stock rsync sends the value
    /// itself only when the generator asks for it: `ITEM_REPORT_XATTR` in
    /// the iflags plus the request section (`generator.c::itemize`,
    /// `sender.c::send_files`). Without the request every such file failed
    /// the native commit as "unresolved". Names sort as long, short, long,
    /// so the request walks with a relative skip of 2 as well as 1. Two
    /// runs: a fresh target, then a delta against a basis whose bytes, long
    /// value and attribute set all differ from the remote.
    #[cfg(all(ci_lane3, any(target_os = "linux", target_os = "macos")))]
    #[tokio::test]
    async fn delta_download_xattr_oob_live_lane_3() {
        use crate::aerorsync::real_wire::MAX_FULL_DATUM;
        use crate::aerorsync::xattr_fs::read_user_xattrs;

        if tokio::net::TcpStream::connect("127.0.0.1:2224")
            .await
            .is_err()
        {
            crate::aerorsync::lane3_skip(format_args!(
                "[lane3-xattr-oob] harness not reachable on 127.0.0.1:2224: skipping"
            ));
            return;
        }
        let Some(key_path) = lane3_key_path() else {
            return;
        };

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let remote_path = format!("/workspace/lane3-xattr-dl-oob-{nanos}.bin");
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let payload: Vec<u8> = (0..24 * 1024)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect();
        let long_a: Vec<u8> = (0..100u32).map(|i| (i * 37 % 251) as u8).collect();
        let short_b: &[u8] = b"small";
        let long_c: Vec<u8> = (0..1000u32).map(|i| (i % 7) as u8 + b'a').collect();
        assert!(long_a.len() > MAX_FULL_DATUM && long_a.contains(&0));
        assert!(short_b.len() <= MAX_FULL_DATUM);
        assert!(long_c.len() > MAX_FULL_DATUM);
        let expected = [
            ("user.aeroftp.a-long", long_a.as_slice()),
            ("user.aeroftp.b-short", short_b),
            ("user.aeroftp.c-long", long_c.as_slice()),
        ];

        use base64::Engine as _;
        let payload_b64 = base64::engine::general_purpose::STANDARD.encode(&payload);
        lane3_ssh_testuser(
            &key_path,
            &format!(
                r#"python3 - <<'PY'
import base64
open("{remote_path}", "wb").write(base64.b64decode("{payload_b64}"))
print("seeded")
PY"#
            ),
        );
        for (name, value) in expected {
            lane3_remote_set_xattr(&key_path, &remote_path, name, value);
        }

        let assert_local = |local: &Path, run: &str| {
            assert_eq!(
                std::fs::read(local).expect("read downloaded file"),
                payload,
                "{run}: content must match the remote"
            );
            let mut pairs = read_user_xattrs(local).unwrap_or_default();
            pairs.sort_by(|a, b| a.name.cmp(&b.name));
            let got: Vec<(&str, Option<&[u8]>)> = pairs
                .iter()
                .map(|p| (p.name.as_str(), p.datum.bytes()))
                .collect();
            let want: Vec<(&str, Option<&[u8]>)> =
                expected.iter().map(|(n, v)| (*n, Some(*v))).collect();
            assert_eq!(
                got, want,
                "{run}: local attribute set must equal the remote"
            );
        };

        let dir = fresh_tempdir();
        let local = dir.path().join("lane3-xattr-dl-oob.bin");
        let transport =
            AerorsyncDeltaTransport::new(lane3_ssh_config(key_path.clone()), 0).with_xattrs(true);

        let report = transport
            .download_inner(&remote_path, &local, None)
            .await
            .expect("fresh download of out-of-band xattrs against stock rsync");
        assert_eq!(report.total_size, payload.len() as u64);
        assert_local(&local, "fresh");

        let mut basis = payload.clone();
        for byte in &mut basis[8 * 1024..9 * 1024] {
            *byte ^= 0x5A;
        }
        std::fs::write(&local, &basis).expect("reseed the basis");
        lane3_local_set_user_xattr(&local, "user.aeroftp.a-long", &[b'z'; 100]);
        lane3_local_set_user_xattr(&local, "user.aeroftp.local-only", b"stale");
        xattr_remove_for_test(&local, "user.aeroftp.c-long").expect("drop c-long from the basis");

        let report = transport
            .download_inner(&remote_path, &local, None)
            .await
            .expect("delta download of out-of-band xattrs against stock rsync");
        assert!(
            report.session.copy_blocks > 0,
            "the second run must reuse basis blocks, got copy_blocks={}",
            report.session.copy_blocks
        );
        assert_local(&local, "delta");
        eprintln!(
            "[lane3-xattr-oob] fresh and delta downloads kept {} attributes ({} and {} bytes out of band)",
            expected.len(),
            long_a.len(),
            long_c.len()
        );

        let _ = lane3_ssh_testuser(&key_path, &format!("rm -f '{remote_path}'"));
    }

    /// `removexattr` for the lane-3 fixtures; `Err` when the name is absent.
    /// Linux and macOS only: the two have different signatures, and the
    /// other unix targets have no `removexattr`.
    #[cfg(all(ci_lane3, any(target_os = "linux", target_os = "macos")))]
    fn xattr_remove_for_test(path: &Path, name: &str) -> std::io::Result<()> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let p = CString::new(path.as_os_str().as_bytes()).expect("path has no NUL");
        let n = CString::new(name).expect("name has no NUL");
        // SAFETY: `p` and `n` are CStrings, so both pointers are valid and
        // NUL-terminated, and both outlive the call; removexattr only reads
        // them and keeps neither.
        #[cfg(target_os = "linux")]
        let rc = unsafe { libc::removexattr(p.as_ptr(), n.as_ptr()) };
        // macOS takes an options word as well; 0 follows a final symlink,
        // as the Linux call does.
        // SAFETY: `p` and `n` are CStrings, so both pointers are valid and
        // NUL-terminated, and both outlive the call; removexattr only reads
        // them and keeps neither, and 0 is a valid options word.
        #[cfg(target_os = "macos")]
        let rc = unsafe { libc::removexattr(p.as_ptr(), n.as_ptr(), 0) };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    // ACL B3 covers regular-file access ACLs only. Directory default ACL is
    // out of B3: the single-file driver has no recursive entries, so the
    // default slot stays wire-only from B1. Apply-failure atomicity remains
    // pinned by `acl_hard_failure_leaves_existing_target_and_removes_temp`
    // and `acl_apply_without_mode_fails_closed_and_leaves_target`.

    #[cfg(all(ci_lane3, unix))]
    fn lane3_local_set_named_acl(path: &Path) {
        use std::os::unix::fs::PermissionsExt;

        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644))
            .expect("chmod local ACL fixture");
        let out = std::process::Command::new("setfacl")
            .args(["-m", "u:65534:r--"])
            .arg(path)
            .output()
            .expect("spawn setfacl");
        assert!(
            out.status.success(),
            "setfacl failed for {}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[cfg(all(ci_lane3, unix))]
    fn lane3_local_acl_text(path: &Path) -> String {
        let out = std::process::Command::new("getfacl")
            .args(["-n", "-p"])
            .arg(path)
            .output()
            .expect("spawn getfacl");
        assert!(
            out.status.success(),
            "getfacl failed for {}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    #[cfg(all(ci_lane3, unix))]
    fn lane3_assert_named_acl(text: &str, side: &str) {
        assert!(
            text.lines()
                .any(|line| line == "user:65534:r--" || line == "user:nobody:r--"),
            "{side} ACL is missing named user 65534/nobody r--:\n{text}"
        );
        assert!(
            text.lines().any(|line| line == "mask::r--"),
            "{side} ACL is missing the expected mask::r--:\n{text}"
        );
    }

    /// The lane-3 image intentionally has no `setfacl`/`getfacl` binaries,
    /// but stock rsync links the same libacl ABI. Seed a fixture as its owner
    /// (`testuser`) without mutating the image or requiring host root.
    #[cfg(all(ci_lane3, unix))]
    fn lane3_remote_set_named_acl(key_path: &Path, remote_path: &str) {
        lane3_remote_set_acl_text(
            key_path,
            remote_path,
            r"user::rw-\nuser:65534:r--\ngroup::r--\nmask::r--\nother::r--\n",
        );
    }

    /// Set the access ACL of a remote file from its text form, written with
    /// `\n` escapes as a Python bytes literal reads them.
    #[cfg(all(ci_lane3, unix))]
    fn lane3_remote_set_acl_text(key_path: &Path, remote_path: &str, acl_text: &str) {
        let command = format!(
            r#"python3 - <<'PY'
import ctypes
lib = ctypes.CDLL("libacl.so.1", use_errno=True)
lib.acl_from_text.argtypes = [ctypes.c_char_p]
lib.acl_from_text.restype = ctypes.c_void_p
lib.acl_set_file.argtypes = [ctypes.c_char_p, ctypes.c_uint, ctypes.c_void_p]
lib.acl_set_file.restype = ctypes.c_int
lib.acl_free.argtypes = [ctypes.c_void_p]
lib.acl_free.restype = ctypes.c_int
text = b"{acl_text}"
acl = lib.acl_from_text(text)
if not acl:
    raise SystemExit("acl_from_text failed errno=%s" % ctypes.get_errno())
try:
    if lib.acl_set_file(b"{remote_path}", 0x8000, acl) != 0:
        raise SystemExit("acl_set_file failed errno=%s" % ctypes.get_errno())
finally:
    lib.acl_free(acl)
print("ok")
PY"#
        );
        assert_eq!(lane3_ssh_testuser(key_path, &command), "ok");
    }

    #[cfg(all(ci_lane3, unix))]
    fn lane3_remote_acl_text(key_path: &Path, remote_path: &str) -> String {
        let command = format!(
            r#"python3 - <<'PY'
import ctypes
lib = ctypes.CDLL("libacl.so.1", use_errno=True)
lib.acl_get_file.argtypes = [ctypes.c_char_p, ctypes.c_uint]
lib.acl_get_file.restype = ctypes.c_void_p
lib.acl_to_text.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_ssize_t)]
lib.acl_to_text.restype = ctypes.c_void_p
lib.acl_free.argtypes = [ctypes.c_void_p]
lib.acl_free.restype = ctypes.c_int
acl = lib.acl_get_file(b"{remote_path}", 0x8000)
if not acl:
    raise SystemExit("acl_get_file failed errno=%s" % ctypes.get_errno())
length = ctypes.c_ssize_t()
text = lib.acl_to_text(acl, ctypes.byref(length))
if not text:
    lib.acl_free(acl)
    raise SystemExit("acl_to_text failed errno=%s" % ctypes.get_errno())
try:
    print(ctypes.string_at(text, length.value).decode())
finally:
    lib.acl_free(text)
    lib.acl_free(acl)
PY"#
        );
        lane3_ssh_testuser(key_path, &command)
    }

    /// ACL B3 upload: source access ACL crosses AeroRsync `-A` and is
    /// observable on the stock-rsync destination with matching content.
    #[cfg(all(ci_lane3, unix))]
    #[tokio::test]
    async fn delta_upload_acl_named_user_live_lane_3() {
        if tokio::net::TcpStream::connect("127.0.0.1:2224")
            .await
            .is_err()
        {
            crate::aerorsync::lane3_skip(format_args!(
                "[lane3-acl] harness not reachable on 127.0.0.1:2224: skipping"
            ));
            return;
        }
        let Some(key_path) = lane3_key_path() else {
            return;
        };

        let dir = fresh_tempdir();
        let local = dir.path().join("lane3-acl-upload.bin");
        let payload = b"lane3-acl-upload-payload-v1";
        std::fs::write(&local, payload).expect("write local ACL payload");
        lane3_local_set_named_acl(&local);
        lane3_assert_named_acl(&lane3_local_acl_text(&local), "upload source");

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let remote_path = format!("/workspace/lane3-acl-up-{nanos}.bin");
        let transport =
            AerorsyncDeltaTransport::new(lane3_ssh_config(key_path.clone()), 0).with_acls(true);
        let report = transport
            .upload_inner(&local, &remote_path, None)
            .await
            .expect("live ACL upload against stock rsync");
        assert_eq!(report.total_size, payload.len() as u64);
        assert_eq!(
            lane3_remote_sha256(&key_path, &remote_path),
            lane3_local_sha256(&local),
            "upload content sha256 must match"
        );
        let remote_acl = lane3_remote_acl_text(&key_path, &remote_path);
        lane3_assert_named_acl(&remote_acl, "upload destination");
        eprintln!("[lane3-acl] upload destination ACL:\n{remote_acl}");

        let _ = lane3_ssh_testuser(&key_path, &format!("rm -f '{remote_path}'"));
    }

    /// ACL B3 download: stock-rsync source access ACL is decoded and applied
    /// to the local temp before the atomic rename.
    #[cfg(all(ci_lane3, unix))]
    #[tokio::test]
    async fn delta_download_acl_named_user_live_lane_3() {
        if tokio::net::TcpStream::connect("127.0.0.1:2224")
            .await
            .is_err()
        {
            crate::aerorsync::lane3_skip(format_args!(
                "[lane3-acl] harness not reachable on 127.0.0.1:2224: skipping"
            ));
            return;
        }
        let Some(key_path) = lane3_key_path() else {
            return;
        };

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let remote_path = format!("/workspace/lane3-acl-dl-{nanos}.bin");
        let payload = b"lane3-acl-download-payload-v1";
        use base64::Engine as _;
        let payload_b64 = base64::engine::general_purpose::STANDARD.encode(payload);
        lane3_ssh_testuser(
            &key_path,
            &format!(
                r#"python3 - <<'PY'
import base64
open("{remote_path}", "wb").write(base64.b64decode("{payload_b64}"))
print("seeded")
PY"#
            ),
        );
        lane3_remote_set_named_acl(&key_path, &remote_path);
        let seeded_acl = lane3_remote_acl_text(&key_path, &remote_path);
        lane3_assert_named_acl(&seeded_acl, "download source");

        let dir = fresh_tempdir();
        let local = dir.path().join("lane3-acl-download.bin");
        let transport =
            AerorsyncDeltaTransport::new(lane3_ssh_config(key_path.clone()), 0).with_acls(true);
        let report = transport
            .download_inner(&remote_path, &local, None)
            .await
            .expect("live ACL download against stock rsync");
        assert_eq!(report.total_size, payload.len() as u64);
        assert_eq!(
            std::fs::read(&local).expect("read downloaded ACL payload"),
            payload
        );
        let local_acl = lane3_local_acl_text(&local);
        lane3_assert_named_acl(&local_acl, "download destination");
        eprintln!("[lane3-acl] download destination ACL:\n{local_acl}");

        let _ = lane3_ssh_testuser(&key_path, &format!("rm -f '{remote_path}'"));
    }

    /// Size and nanosecond mtime of a remote file, as `os.stat` reports them.
    #[cfg(all(ci_lane3, unix))]
    fn lane3_remote_size_mtime(key_path: &Path, remote_path: &str) -> String {
        lane3_ssh_testuser(
            key_path,
            &format!(
                r#"python3 -c "import os; s = os.stat('{remote_path}'); print(s.st_size, s.st_mtime_ns)""#
            ),
        )
    }

    /// Seed a remote file with `payload`, streamed over the SSH channel's
    /// stdin: a single command argument is capped at 128 KiB
    /// (`MAX_ARG_STRLEN`), so a payload cannot travel inside the command.
    #[cfg(all(ci_lane3, unix))]
    fn lane3_remote_seed(key_path: &Path, remote_path: &str, payload: &[u8]) {
        use std::io::Write as _;
        let mut child = std::process::Command::new("ssh")
            .args([
                "-p",
                "2224",
                "-i",
                key_path.to_str().expect("key path is UTF-8"),
                "-o",
                "StrictHostKeyChecking=no",
                "-o",
                "UserKnownHostsFile=/dev/null",
                "-o",
                "BatchMode=yes",
                "testuser@127.0.0.1",
                &format!("cat > '{remote_path}' && echo seeded"),
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn ssh to seed the remote file");
        // Dropping the handle after the write closes stdin: `cat` sees EOF.
        child
            .stdin
            .take()
            .expect("ssh stdin")
            .write_all(payload)
            .expect("stream the payload");
        let out = child.wait_with_output().expect("ssh seed finished");
        assert!(
            out.status.success(),
            "seed {remote_path}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "seeded");
    }

    #[cfg(all(ci_lane3, unix))]
    fn lane3_has_named_entry(acl_text: &str) -> bool {
        acl_text
            .lines()
            .any(|line| line.starts_with("user:65534:") || line.starts_with("user:nobody:"))
    }

    /// Codex L2 3536, the blocker: revoking an ACL entry on the remote file
    /// leaves its size, mtime and bytes as they were, so nothing the failed
    /// native session saw can tell a classic fallback that the entry is gone.
    /// The bind reads the ACL again in a fresh session against stock rsync:
    /// first it lands the granted entry on what a classic download staged
    /// (bytes, no ACL), with every block matched against the stage, then,
    /// after the revocation, it drops the entry from a stage that still
    /// carries it, the worst case for a replayed record.
    #[cfg(all(ci_lane3, unix))]
    #[tokio::test]
    async fn fallback_bind_drops_a_revoked_acl_live_lane_3() {
        if tokio::net::TcpStream::connect("127.0.0.1:2224")
            .await
            .is_err()
        {
            crate::aerorsync::lane3_skip(format_args!(
                "[lane3-bind] harness not reachable on 127.0.0.1:2224: skipping"
            ));
            return;
        }
        let Some(key_path) = lane3_key_path() else {
            return;
        };

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let remote_path = format!("/workspace/lane3-bind-acl-{nanos}.bin");
        let payload: Vec<u8> = (0..96 * 1024u32).map(|i| (i * 31 % 253) as u8).collect();
        lane3_remote_seed(&key_path, &remote_path, &payload);
        lane3_remote_set_named_acl(&key_path, &remote_path);
        lane3_assert_named_acl(
            &lane3_remote_acl_text(&key_path, &remote_path),
            "bind source",
        );

        let dir = fresh_tempdir();
        let staged = dir.path().join("lane3-bind-acl.bin");
        std::fs::write(&staged, &payload).expect("what the classic download staged");
        assert!(!lane3_has_named_entry(&lane3_local_acl_text(&staged)));
        let transport = AerorsyncDeltaTransport::new(lane3_ssh_config(key_path.clone()), 0)
            .with_acls(true)
            .with_fail_on_metadata_loss(true);
        let owed = FallbackMetadata::for_policy(false, true, true, Some(transport)).expect("asked");

        let report = owed
            .bind(&remote_path, &staged)
            .await
            .expect("a native session ran")
            .expect("bind against stock rsync");
        assert_eq!(std::fs::read(&staged).expect("bound stage"), payload);
        lane3_assert_named_acl(&lane3_local_acl_text(&staged), "bound stage");
        assert_eq!(
            (report.session.literal_bytes, report.session.matched_bytes),
            (0, payload.len() as u64),
            "the bytes cost only their signatures"
        );

        let before = lane3_remote_size_mtime(&key_path, &remote_path);
        lane3_remote_set_acl_text(
            &key_path,
            &remote_path,
            r"user::rw-\ngroup::r--\nother::r--\n",
        );
        let revoked = lane3_remote_acl_text(&key_path, &remote_path);
        assert!(!lane3_has_named_entry(&revoked), "revocation:\n{revoked}");
        assert_eq!(
            lane3_remote_size_mtime(&key_path, &remote_path),
            before,
            "the revocation leaves size and mtime as they were"
        );

        owed.bind(&remote_path, &staged)
            .await
            .expect("a native session ran")
            .expect("second bind against stock rsync");
        assert_eq!(std::fs::read(&staged).expect("bound stage"), payload);
        let local = lane3_local_acl_text(&staged);
        assert!(
            !lane3_has_named_entry(&local),
            "the revoked entry came back on the bound stage:\n{local}"
        );
        eprintln!("[lane3-bind] stage ACL after the revocation:\n{local}");

        let _ = lane3_ssh_testuser(&key_path, &format!("rm -f '{remote_path}'"));
    }

    /// The bind takes the remote bytes too, not only the metadata: a remote
    /// file replaced by other bytes of the same size with the same mtime
    /// (what a quick check would call unchanged) overwrites what the classic
    /// download staged, and the xattrs, one of them out of band, come from
    /// the same session. In a download the quick check belongs to the
    /// generator (`generator.c:1809` calls `quick_check_ok`, `:617`), which
    /// is this side, and the aerorsync generator has none: it always asks
    /// for the file with `ITEM_TRANSFER` and the basis signatures
    /// (`native_driver.rs`, `A2_2_DOWNLOAD_IFLAGS`).
    #[cfg(all(ci_lane3, unix))]
    #[tokio::test]
    async fn fallback_bind_takes_same_size_bytes_with_the_same_mtime_live_lane_3() {
        use crate::aerorsync::real_wire::MAX_FULL_DATUM;
        use crate::aerorsync::xattr_fs::read_user_xattrs;

        if tokio::net::TcpStream::connect("127.0.0.1:2224")
            .await
            .is_err()
        {
            crate::aerorsync::lane3_skip(format_args!(
                "[lane3-bind] harness not reachable on 127.0.0.1:2224: skipping"
            ));
            return;
        }
        let Some(key_path) = lane3_key_path() else {
            return;
        };

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let remote_path = format!("/workspace/lane3-bind-bytes-{nanos}.bin");
        let remote_bytes: Vec<u8> = (0..32 * 1024u32).map(|i| (i % 211) as u8).collect();
        let staged_bytes: Vec<u8> = remote_bytes.iter().map(|b| b ^ 0xA5).collect();
        lane3_remote_seed(&key_path, &remote_path, &remote_bytes);
        let long_value: Vec<u8> = (0..200u32).map(|i| (i % 26) as u8 + b'a').collect();
        assert!(long_value.len() > MAX_FULL_DATUM);
        lane3_remote_set_xattr(
            &key_path,
            &remote_path,
            "user.aeroftp.bind-long",
            &long_value,
        );
        lane3_remote_set_xattr(&key_path, &remote_path, "user.aeroftp.bind-short", b"v2");
        let mtime_s = 1_700_000_000i64;
        let out = lane3_ssh_testuser(
            &key_path,
            &format!(
                r#"python3 -c "import os; os.utime('{remote_path}', ({mtime_s}, {mtime_s})); print('ok')""#
            ),
        );
        assert_eq!(out, "ok");

        let dir = fresh_tempdir();
        let staged = dir.path().join("lane3-bind-bytes.bin");
        std::fs::write(&staged, &staged_bytes).expect("an older classic copy");
        lane3_local_set_user_xattr(&staged, "user.aeroftp.bind-short", b"v1");
        lane3_local_set_user_xattr(&staged, "user.aeroftp.stale", b"gone on the remote");
        filetime::set_file_mtime(&staged, filetime::FileTime::from_unix_time(mtime_s, 0))
            .expect("same mtime as the remote");
        assert_eq!(
            lane3_remote_size_mtime(&key_path, &remote_path),
            format!("{} {}", staged_bytes.len(), mtime_s as i128 * 1_000_000_000),
            "size and mtime agree with the stage"
        );

        let transport = AerorsyncDeltaTransport::new(lane3_ssh_config(key_path.clone()), 0)
            .with_xattrs(true)
            .with_fail_on_metadata_loss(true);
        let owed = FallbackMetadata::for_policy(true, false, true, Some(transport)).expect("asked");
        let report = owed
            .bind(&remote_path, &staged)
            .await
            .expect("a native session ran")
            .expect("bind against stock rsync");
        assert_eq!(
            std::fs::read(&staged).expect("bound stage"),
            remote_bytes,
            "the bind takes the remote bytes"
        );
        assert_eq!(
            (report.session.literal_bytes, report.session.matched_bytes),
            (remote_bytes.len() as u64, 0),
            "no block of the stage matches the remote bytes"
        );
        let mut pairs = read_user_xattrs(&staged).unwrap_or_default();
        pairs.sort_by(|a, b| a.name.cmp(&b.name));
        let got: Vec<(&str, Option<&[u8]>)> = pairs
            .iter()
            .map(|p| (p.name.as_str(), p.datum.bytes()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("user.aeroftp.bind-long", Some(long_value.as_slice())),
                ("user.aeroftp.bind-short", Some(b"v2".as_slice())),
            ],
            "the stage carries exactly the remote attributes"
        );

        let _ = lane3_ssh_testuser(&key_path, &format!("rm -f '{remote_path}'"));
    }

    /// (6) R3 acceptance: the **batch** path preserves xattrs against a real
    /// rsync, observed rather than argued.
    ///
    /// #484 pinned that `begin_batch` inherits the transport's flags, but its
    /// test stops at the flag: the four call sites want a live peer and
    /// `AerorsyncBatch` holds a concrete `RusshSessionTransport`, so no mock
    /// reaches them. Until this test existed, "the batch preserves xattrs" was
    /// true by construction only.
    ///
    /// Two files on one session, because reuse is the whole point of a batch:
    /// `session_count == 1` is asserted, so a silent degradation to
    /// one-handshake-per-file would fail here instead of passing quietly. The
    /// first file carries an inline value and the second an out-of-band one,
    /// so both xattr encodings cross the batch leg.
    ///
    /// Note this is also the first live exercise of the russh leg on lane 3:
    /// the single-file tests above run on libssh2 (`prefers_russh_leg()` is
    /// false for a pubkey-file profile) while `begin_batch` always connects
    /// through russh.
    #[cfg(all(ci_lane3, unix))]
    #[tokio::test]
    async fn delta_upload_xattr_batch_two_files_live_lane_3() {
        if tokio::net::TcpStream::connect("127.0.0.1:2224")
            .await
            .is_err()
        {
            crate::aerorsync::lane3_skip(format_args!(
                "[lane3-xattr-batch] harness not reachable on 127.0.0.1:2224: skipping"
            ));
            return;
        }
        let Some(key_path) = lane3_key_path() else {
            return;
        };

        let inline_value: &[u8] = b"batch-inline-xattr"; // 18 B ≤ MAX_FULL_DATUM
        assert!(inline_value.len() <= crate::aerorsync::real_wire::MAX_FULL_DATUM);
        let oob_value = vec![b'B'; crate::aerorsync::real_wire::MAX_FULL_DATUM + 64];
        assert!(oob_value.len() > crate::aerorsync::real_wire::MAX_FULL_DATUM);
        const INLINE_NAME: &str = "user.aeroftp.batch_inline";
        const OOB_NAME: &str = "user.aeroftp.batch_oob";
        const NEVER_SET: &str = "user.aeroftp.batch_never_set";

        let dir = fresh_tempdir();
        let local_a = dir.path().join("batch-a.bin");
        let local_b = dir.path().join("batch-b.bin");
        std::fs::write(&local_a, b"lane3-batch-payload-a-v1").expect("write payload a");
        std::fs::write(&local_b, b"lane3-batch-payload-b-v1-longer").expect("write payload b");
        lane3_local_set_user_xattr(&local_a, INLINE_NAME, inline_value);
        lane3_local_set_user_xattr(&local_b, OOB_NAME, &oob_value);

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let remote_a = format!("/workspace/lane3-xattr-batch-a-{nanos}.bin");
        let remote_b = format!("/workspace/lane3-xattr-batch-b-{nanos}.bin");

        let transport =
            AerorsyncDeltaTransport::new(lane3_ssh_config(key_path.clone()), 0).with_xattrs(true);
        // `open_batch` reports a failed handshake instead of degrading: the
        // degradation to the application's no-op batch is the adapter's
        // decision, so here a connect failure names itself.
        let batch = transport.open_batch().await.unwrap_or_else(|e| {
            panic!(
                "russh could not connect to the lane 3 harness, so the batch xattr \
                 path was never exercised: {e}"
            )
        });

        let report_a = batch
            .upload_file(&local_a, &remote_a)
            .await
            .expect("batch upload of file a");
        assert_eq!(
            report_a.total_size,
            std::fs::metadata(&local_a).unwrap().len(),
            "[batch-a] transferred size"
        );
        let report_b = batch
            .upload_file(&local_b, &remote_b)
            .await
            .expect("batch upload of file b");
        assert_eq!(
            report_b.total_size,
            std::fs::metadata(&local_b).unwrap().len(),
            "[batch-b] transferred size"
        );

        let batch_stats = Box::new(batch).batch_totals().await;
        assert_eq!(
            batch_stats.files_transferred, 2,
            "both files must be counted by the batch"
        );
        assert_eq!(
            batch_stats.session_count, 1,
            "two files must ride one SSH handshake: that is what a batch is for"
        );
        assert!(
            !batch_stats.partial,
            "no cancel was issued, the batch must not report partial"
        );

        for (label, local, remote, name, value) in [
            ("batch-a", &local_a, &remote_a, INLINE_NAME, inline_value),
            (
                "batch-b",
                &local_b,
                &remote_b,
                OOB_NAME,
                oob_value.as_slice(),
            ),
        ] {
            let local_hash = lane3_local_sha256(local);
            let remote_hash = lane3_remote_sha256(&key_path, remote);
            assert_eq!(
                remote_hash, local_hash,
                "[{label}] content sha256 must match after a batch xattr session"
            );
            let got = lane3_remote_get_xattr(&key_path, remote, name);
            assert_eq!(
                got.as_deref(),
                Some(value),
                "[{label}] remote xattr {name} must match the local value"
            );
            let absent = lane3_remote_get_xattr(&key_path, remote, NEVER_SET);
            assert!(
                absent.is_none(),
                "[{label}] remote must not invent {NEVER_SET}: got {absent:?}"
            );
            eprintln!(
                "[lane3-xattr-batch] {label}: remote {name} ok ({} bytes), sha256 parity ok",
                value.len()
            );
        }

        // Cross-check: the batch must not smear one file's attribute onto the
        // other. A single shared session is exactly where that could happen.
        assert!(
            lane3_remote_get_xattr(&key_path, &remote_a, OOB_NAME).is_none(),
            "file a must not carry file b's attribute"
        );
        assert!(
            lane3_remote_get_xattr(&key_path, &remote_b, INLINE_NAME).is_none(),
            "file b must not carry file a's attribute"
        );

        let _ = lane3_ssh_testuser(&key_path, &format!("rm -f '{remote_a}' '{remote_b}'"));
    }

    /// (7) R2 acceptance: uploading a symlink must not ship the **target's**
    /// attributes labelled as the link's, against a real rsync.
    ///
    /// #482 fixed the read side (`llistxattr`/`lgetxattr`) and pinned it with a
    /// unit test on the local wrappers. What was never observed is the wire
    /// consequence: that stock rsync ends up with a bare link. On Linux the
    /// kernel forbids `user.*` on a symlink, so the pre-fix behaviour could
    /// also make the receiver answer EPERM - this test therefore asserts the
    /// upload *succeeds* as well as what it leaves behind.
    ///
    /// Two remote probes, deliberately: `lgetxattr` on the link must find
    /// nothing (the pin), and `getxattr` through the link must find the
    /// target's attribute (the control). Without the control, a dangling
    /// remote link would make the pin pass for the wrong reason.
    #[cfg(all(ci_lane3, unix))]
    #[tokio::test]
    async fn delta_upload_symlink_xattr_not_inherited_live_lane_3() {
        use crate::aerorsync::xattr_fs::read_user_xattrs;

        if tokio::net::TcpStream::connect("127.0.0.1:2224")
            .await
            .is_err()
        {
            crate::aerorsync::lane3_skip(format_args!(
                "[lane3-xattr-symlink] harness not reachable on 127.0.0.1:2224: skipping"
            ));
            return;
        }
        let Some(key_path) = lane3_key_path() else {
            return;
        };

        const ATTR_NAME: &str = "user.aeroftp.symlink_target_attr";
        // Out-of-band, deliberately: above `MAX_FULL_DATUM` the value travels
        // in its own per-file section, and that is what makes this a pin rather
        // than decoration. With an inline value the test cannot fail on Linux
        // whatever the code does, because the kernel forbids `user.*` on a
        // symlink, so the remote link is bare either way. Above the ceiling the
        // pre-R2 read emits a section for an entry the peer is not expecting and
        // the stream desynchronises: measured against the reverted wrappers,
        // this test fails with `expected NDX_DONE (0x00), got 0x01`.
        let local_attr: &[u8] = &[b'L'; crate::aerorsync::real_wire::MAX_FULL_DATUM + 64];
        let remote_attr: &[u8] = b"REMOTE_TARGET_ATTR";

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let relative_target = format!("lane3-xattr-lnk-target-{nanos}.bin");
        let remote_link = format!("/workspace/lane3-xattr-lnk-{nanos}.lnk");
        let remote_target = format!("/workspace/{relative_target}");

        let dir = fresh_tempdir();
        let target = dir.path().join(&relative_target);
        std::fs::write(&target, b"lane3 symlink target payload").expect("write target");
        lane3_local_set_user_xattr(&target, ATTR_NAME, local_attr);
        let link = dir.path().join("lane3-xattr-up.lnk");
        std::os::unix::fs::symlink(&relative_target, &link).expect("create symlink");

        // Control on the source side: if this setxattr had silently been lost,
        // "the link carries nothing" would be true for a reason that has
        // nothing to do with R2.
        let target_pairs = read_user_xattrs(&target).expect("read target xattrs");
        assert!(
            target_pairs
                .iter()
                .any(|p| p.name == ATTR_NAME && p.datum.bytes() == Some(local_attr)),
            "local target must actually carry {ATTR_NAME}, got {target_pairs:?}"
        );

        let transport = AerorsyncDeltaTransport::new(
            lane3_ssh_config(key_path.clone()),
            1_000_000, // prohibitive threshold: a symlink must bypass TooSmall
        )
        .with_xattrs(true);
        let report = transport
            .upload_inner(&link, &remote_link, None)
            .await
            .expect("live symlink upload with -X negotiated must not fail (pre-R2 risk: EPERM)");
        assert_eq!(report.total_size, relative_target.len() as u64);

        let ftype = lane3_ssh_testuser(
            &key_path,
            &format!("test -L '{remote_link}' && echo symlink || echo other"),
        );
        assert_eq!(ftype, "symlink", "server-side file type must be a symlink");
        let observed = lane3_ssh_testuser(&key_path, &format!("readlink '{remote_link}'"));
        assert_eq!(
            observed, relative_target,
            "server-side readlink must be identical to the uploaded target"
        );

        // The pin: the link itself carries no user attribute.
        let on_link = lane3_remote_lget_xattr(&key_path, &remote_link, ATTR_NAME);
        assert!(
            on_link.is_none(),
            "remote link must not carry the target's attribute: got {on_link:?}"
        );

        // The control: materialise the target remotely with a distinguishable
        // value, then read *through* the link. Finding it proves the probe
        // works and that the assertion above measured the link, not ENOENT.
        lane3_ssh_testuser(&key_path, &format!("printf 'x' > '{remote_target}'"));
        lane3_remote_set_xattr(&key_path, &remote_target, ATTR_NAME, remote_attr);
        let through_link = lane3_remote_get_xattr(&key_path, &remote_link, ATTR_NAME);
        assert_eq!(
            through_link.as_deref(),
            Some(remote_attr),
            "control probe: reading through the link must reach the remote target"
        );
        let still_absent = lane3_remote_lget_xattr(&key_path, &remote_link, ATTR_NAME);
        assert!(
            still_absent.is_none(),
            "the link must still carry nothing of its own: got {still_absent:?}"
        );
        eprintln!("[lane3-xattr-symlink] link bare, target reachable through it: R2 holds on wire");

        let _ = lane3_ssh_testuser(
            &key_path,
            &format!("rm -f '{remote_link}' '{remote_target}'"),
        );
    }

    // -- crate error to application error -------------------------------------

    // -- transient retry predicate -------------------------------------------

    // -- write_atomic_chunked happy path -----------------------------------

    #[tokio::test]
    async fn write_atomic_commits_new_contents_on_success() {
        let dir = fresh_tempdir();
        let target = dir.path().join("result.bin");
        // Pre-populate with OLD so the test proves a real overwrite.
        std::fs::File::create(&target)
            .unwrap()
            .write_all(b"OLD")
            .unwrap();

        write_atomic_chunked(&target, b"NEW_CONTENTS", 4096, None, None, None)
            .await
            .expect("atomic write must succeed");

        let actual = fs::read(&target).await.unwrap();
        assert_eq!(actual, b"NEW_CONTENTS");
    }

    /// A hostile sender controls `preserve_mode` (it is read off the peer's
    /// file list), so the setuid/setgid/sticky bits must never survive onto
    /// the file we land. Before the mask was tightened from 0o7777 to 0o0777
    /// this test failed with mode 0o4755 instead of 0o0755.
    #[cfg(unix)]
    #[tokio::test]
    async fn write_atomic_strips_peer_supplied_setuid_setgid_sticky() {
        use std::os::unix::fs::PermissionsExt;

        let dir = fresh_tempdir();

        for (peer_mode, expected) in [
            (0o4755_u32, 0o0755_u32), // setuid
            (0o2755, 0o0755),         // setgid
            (0o1755, 0o0755),         // sticky
            (0o7777, 0o0777),         // all three at once
            (0o0644, 0o0644),         // ordinary bits pass through untouched
        ] {
            let target = dir.path().join(format!("mode-{peer_mode:o}.bin"));
            write_atomic_chunked(&target, b"payload", 4096, None, Some(peer_mode), None)
                .await
                .expect("atomic write must succeed");

            let actual = std::fs::metadata(&target).unwrap().permissions().mode() & 0o7777;
            assert_eq!(
                actual, expected,
                "peer-supplied mode {peer_mode:o} must land as {expected:o}, got {actual:o}"
            );
        }
    }

    #[tokio::test]
    async fn write_atomic_creates_missing_target_file() {
        let dir = fresh_tempdir();
        let target = dir.path().join("fresh.bin");
        assert!(!target.exists());
        write_atomic_chunked(&target, b"NEW", 4096, None, None, None)
            .await
            .unwrap();
        assert_eq!(fs::read(&target).await.unwrap(), b"NEW");
    }

    #[tokio::test]
    async fn write_atomic_rejects_zero_chunk_size_pre_open() {
        let dir = fresh_tempdir();
        let target = dir.path().join("x.bin");
        let err = write_atomic_chunked(&target, b"DATA", 0, None, None, None)
            .await
            .expect_err("zero chunk must be rejected");
        assert!(matches!(err, WriteAtomicError::PreOpen(_)));
        // Pre-open rejection must not leave arbitrary temps lying around
        // for this target: with the U-14 unique suffix we cannot assert
        // on a deterministic tmp path (it is per-invocation), but we can
        // assert that no files with the `.aerotmp.` prefix appear in the
        // tempdir: because zero chunk fails before any open attempt.
        let entries = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".aerotmp."))
            .count();
        assert_eq!(entries, 0, "zero-chunk rejection must not open a temp");
    }

    #[tokio::test]
    async fn write_atomic_sparse_roundtrip_is_byte_identical() {
        // head non-zero, large middle hole, tail non-zero, then a fully
        // trailing hole. The file read back MUST equal the input bytes:
        // holes read as zeros. chunk_size 4096 so the middle and trailing
        // zero regions span whole chunks and are punched.
        let dir = fresh_tempdir();
        let target = dir.path().join("sparse.bin");
        let mut data = Vec::new();
        data.extend_from_slice(&[0xAB; 4096]); // dense head
        data.extend_from_slice(&[0u8; 4096 * 8]); // interior hole
        data.extend_from_slice(&[0xCD; 4096]); // dense tail
        data.extend_from_slice(&[0u8; 4096 * 4]); // trailing hole (exercises set_len)

        write_atomic_chunked_sparse(&target, &data, 4096, None, None, None)
            .await
            .expect("sparse write");

        let back = std::fs::read(&target).unwrap();
        assert_eq!(
            back.len(),
            data.len(),
            "size must match (set_len fixed trailing hole)"
        );
        assert_eq!(
            back, data,
            "sparse output must be byte-identical (holes read as zeros)"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_atomic_sparse_allocates_fewer_blocks_than_dense() {
        use std::os::unix::fs::MetadataExt;

        // 2 MiB of zeros bracketed by small dense markers. Sparse must
        // allocate strictly fewer 512-byte blocks than the dense write
        // for the same logical content on a hole-capable filesystem.
        let dir = fresh_tempdir();
        let dense = dir.path().join("dense.bin");
        let sparse = dir.path().join("sparse.bin");
        let mut data = vec![0u8; 2 * 1024 * 1024];
        data[..16].fill(0x11);
        let n = data.len();
        data[n - 16..].fill(0x22);

        write_atomic_chunked(&dense, &data, 64 * 1024, None, None, None)
            .await
            .expect("dense write");
        write_atomic_chunked_sparse(&sparse, &data, 64 * 1024, None, None, None)
            .await
            .expect("sparse write");

        // Logical content identical.
        assert_eq!(
            std::fs::read(&dense).unwrap(),
            std::fs::read(&sparse).unwrap()
        );

        let dense_blocks = std::fs::metadata(&dense).unwrap().blocks();
        let sparse_blocks = std::fs::metadata(&sparse).unwrap().blocks();
        // Probe whether this filesystem allocates fewer blocks for a raw
        // seek+write hole (Linux ext4/tmpfs do; macOS APFS virtualized runners
        // can allocate all blocks even for a raw seek). Keep the assertion
        // strict whenever the filesystem supports seek-based holes.
        let probe = dir.path().join("seek_probe.bin");
        let raw_supports_holes = {
            use std::io::{Seek, SeekFrom, Write};
            let mut f = std::fs::File::create(&probe).unwrap();
            f.write_all(&[0x11u8; 16]).unwrap();
            f.seek(SeekFrom::Start((data.len() - 16) as u64)).unwrap();
            f.write_all(&[0x22u8; 16]).unwrap();
            f.sync_all().unwrap();
            std::fs::metadata(&probe).unwrap().blocks() < dense_blocks
        };
        if raw_supports_holes {
            assert!(
                sparse_blocks < dense_blocks,
                "sparse must allocate fewer blocks: sparse={sparse_blocks} dense={dense_blocks}"
            );
        } else {
            eprintln!(
                "skipping sparse block-count assertion: filesystem allocated all blocks for raw seek+write (sparse={sparse_blocks} dense={dense_blocks})"
            );
        }
    }

    #[tokio::test]
    async fn write_atomic_sparse_all_zero_file_keeps_correct_length() {
        // A file that is entirely a hole: every chunk is seeked, nothing
        // is written, and set_len must still produce the exact length.
        let dir = fresh_tempdir();
        let target = dir.path().join("allzero.bin");
        let data = vec![0u8; 4096 * 5];
        write_atomic_chunked_sparse(&target, &data, 4096, None, None, None)
            .await
            .expect("all-zero sparse write");
        let back = std::fs::read(&target).unwrap();
        assert_eq!(back.len(), data.len());
        assert!(back.iter().all(|&b| b == 0));
    }

    #[tokio::test]
    async fn write_atomic_happy_path_cleans_its_own_temp() {
        // Complement to the stale-temp scenario now that the suffix is
        // per-invocation: on success the rename consumes the temp.
        let dir = fresh_tempdir();
        let target = dir.path().join("fresh.bin");
        write_atomic_chunked(&target, b"DATA", 4096, None, None, None)
            .await
            .unwrap();
        let leftovers = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".aerotmp."))
            .count();
        assert_eq!(leftovers, 0, "atomic rename must not leave any .aerotmp.*");
    }

    #[tokio::test]
    async fn write_atomic_preserves_mode_when_requested() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = fresh_tempdir();
            let target = dir.path().join("mode.bin");
            std::fs::File::create(&target).unwrap();
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
            let original_mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o7777;
            assert_eq!(original_mode, 0o640);

            write_atomic_chunked(&target, b"NEW", 4096, None, Some(0o100640), None)
                .await
                .unwrap();

            let after_mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o7777;
            assert_eq!(
                after_mode, 0o640,
                "U-09: mode must be preserved across rename"
            );
        }
    }

    #[tokio::test]
    async fn write_atomic_preserves_mtime_when_requested() {
        let dir = fresh_tempdir();
        let target = dir.path().join("mtime.bin");
        // 100ns-aligned nanoseconds: NTFS stores time as 100ns FILETIME ticks, so a value
        // that is not a multiple of 100 (e.g. 987_654_321) is floored on Windows and the
        // exact round-trip assertion below would be platform-dependent. A 100ns-aligned
        // value round-trips exactly on NTFS (100ns) and ext4 (1ns) alike, so this still
        // verifies mtime preservation without asserting unportable sub-100ns precision.
        let remote_mtime = (1_700_000_123_i64, Some(987_654_300_i32));

        write_atomic_chunked(&target, b"NEW", 4096, None, None, Some(remote_mtime))
            .await
            .unwrap();

        let meta = std::fs::metadata(&target).unwrap();
        let modified = filetime::FileTime::from_last_modification_time(&meta);
        assert_eq!(modified.unix_seconds(), remote_mtime.0);
        assert_eq!(modified.nanoseconds(), remote_mtime.1.unwrap() as u32);
    }

    // -- write_atomic_chunked mid-write drop invariant pin ----------------

    #[tokio::test]
    async fn write_atomic_preserves_old_on_future_drop_mid_write() {
        // U-12 renamed: this is a `timeout + drop` simulation, not a
        // real SIGKILL. The invariant tested is the rename-last atomicity
        // contract: after a mid-write future drop, `local_path` holds
        // either the OLD contents OR the NEW contents complete: never
        // a torn mix. Real SIGKILL preserves the same invariant because
        // the temp file is always a separate inode until rename.
        let dir = fresh_tempdir();
        let target = dir.path().join("large.bin");
        let old = {
            let mut v = Vec::with_capacity(1024);
            for i in 0..1024u32 {
                v.extend_from_slice(&i.to_le_bytes());
            }
            v
        };
        std::fs::File::create(&target)
            .unwrap()
            .write_all(&old)
            .unwrap();

        let new_data = vec![0xFFu8; 1024 * 1024];

        for interrupt_ms in [5u64, 12, 20, 35, 50] {
            std::fs::File::create(&target)
                .unwrap()
                .write_all(&old)
                .unwrap();

            let res = timeout(
                Duration::from_millis(interrupt_ms),
                write_atomic_chunked(
                    &target,
                    &new_data,
                    128,
                    Some(Duration::from_millis(1)),
                    None,
                    None,
                ),
            )
            .await;

            assert!(
                res.is_err(),
                "iteration {interrupt_ms}ms: write completed before timeout: chunking tuning off"
            );

            let after = fs::read(&target).await.unwrap();
            assert_eq!(
                after, old,
                "iteration {interrupt_ms}ms: target MUST hold OLD contents intact after mid-write drop"
            );
        }
    }

    #[tokio::test]
    async fn write_atomic_post_open_pre_rename_is_classic_fallback() {
        // U-13 regression pin: a PostOpen failure at the `write` /
        // `flush` / `sync_all` / `chmod` stage must map to
        // `RsyncError::TransferFailed` (classic-fallback envelope),
        // because the target file is still untouched. Only a
        // `rename`-stage failure may escalate to HardRejection.
        let ioe = std::io::Error::other("simulated");
        let tf = map_write_atomic_error(WriteAtomicError::PostOpen {
            stage: "write",
            source: ioe,
        });
        match tf {
            TransferError::Soft { detail } => {
                assert!(detail.contains("write"));
                assert!(detail.contains("target untouched"));
            }
            other => panic!("expected a soft error, got {other:?}"),
        }
        let ioe2 = std::io::Error::other("rename EXDEV");
        let hr = map_write_atomic_error(WriteAtomicError::PostOpen {
            stage: "rename",
            source: ioe2,
        });
        assert!(matches!(hr, TransferError::Hard { .. }));
    }

    // -- W3.2(b3) batch session-reuse tests ---------------------------------

    fn write_test_file(dir: &TempDir, name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = dir.path().join(name);
        std::fs::File::create(&path)
            .expect("create test file")
            .write_all(bytes)
            .expect("write test file");
        path
    }

    /// R3: a batch must carry the transport's xattr negotiation. Before this
    /// the four `do_upload` / `do_download` call sites inside
    /// `impl DeltaBatch for AerorsyncBatch` passed `false` literals, so a
    /// caller that built the transport with `.with_xattrs(true)` and then
    /// used the **batch** path lost the attributes with no warning, which is
    /// exactly the silent metadata loss `fail_on_metadata_loss` exists to
    /// make audible.
    ///
    /// This pins the inheritance, which is all a unit test can reach here:
    /// the call sites themselves need a live peer. They now read `self`
    /// with no boolean literal left between the transport and the wire.
    #[test]
    fn batch_inherits_the_transport_xattr_policy() {
        let cfg = crate::aerorsync::russh_session_transport::test_dummy_config();
        let base = AerorsyncDeltaTransport::new(cfg.clone(), 1);
        assert_eq!(
            base.metadata_policy(),
            (false, false, false),
            "default must stay off: frozen wire oracles depend on it"
        );

        let opted_in = AerorsyncDeltaTransport::new(cfg.clone(), 1).with_xattrs(true);
        assert_eq!(opted_in.metadata_policy(), (true, false, false));

        let hard = AerorsyncDeltaTransport::new(cfg, 1)
            .with_xattrs(true)
            .with_fail_on_metadata_loss(true);
        assert_eq!(hard.metadata_policy(), (true, false, true));

        let (preserve_xattrs, _, fail_on_metadata_loss) = hard.metadata_policy();
        let transport = RusshSessionTransport::test_with_empty_handle(
            crate::aerorsync::russh_session_transport::test_dummy_config(),
            1,
        );
        let batch =
            AerorsyncBatch::new(transport, 1, preserve_xattrs, false, fail_on_metadata_loss);
        assert!(batch.preserve_xattrs, "batch dropped -X on the floor");
        assert!(
            !batch.preserve_acls,
            "xattr-only opt-in must not turn -A on"
        );
        assert!(
            batch.fail_on_metadata_loss,
            "batch dropped fail_on_metadata_loss on the floor"
        );
    }

    #[test]
    fn batch_inherits_the_transport_acl_policy() {
        let cfg = crate::aerorsync::russh_session_transport::test_dummy_config();
        let base = AerorsyncDeltaTransport::new(cfg.clone(), 1);
        assert_eq!(base.metadata_policy(), (false, false, false));

        let opted_in = AerorsyncDeltaTransport::new(cfg.clone(), 1).with_acls(true);
        assert_eq!(opted_in.metadata_policy(), (false, true, false));

        let (preserve_xattrs, preserve_acls, fail_on_metadata_loss) = opted_in.metadata_policy();
        let transport = RusshSessionTransport::test_with_empty_handle(
            crate::aerorsync::russh_session_transport::test_dummy_config(),
            1,
        );
        let batch = AerorsyncBatch::new(
            transport,
            1,
            preserve_xattrs,
            preserve_acls,
            fail_on_metadata_loss,
        );
        assert!(batch.preserve_acls, "batch dropped -A on the floor");
        assert!(!batch.preserve_xattrs);
    }

    #[tokio::test]
    async fn aerorsync_batch_reuses_ssh_session() {
        let cfg = crate::aerorsync::russh_session_transport::test_dummy_config();
        let transport = RusshSessionTransport::test_with_empty_handle(cfg, 1);
        let batch = AerorsyncBatch::new(transport, 1, false, false, false);
        let dir = fresh_tempdir();
        let local = write_test_file(&dir, "batch_reuse.bin", b"1234567890");

        // All operations fail because the test transport has no live handle,
        // but they still exercise the per-file open_raw_stream attempt path.
        for _ in 0..3 {
            let _ = batch.upload_file(&local, "/remote/reuse.bin").await;
        }

        assert_eq!(batch.transport.handshake_count(), 1);
    }

    #[tokio::test]
    async fn aerorsync_batch_per_file_open_raw_stream_count_equals_file_count() {
        let cfg = crate::aerorsync::russh_session_transport::test_dummy_config();
        let transport = RusshSessionTransport::test_with_empty_handle(cfg, 1);
        let batch = AerorsyncBatch::new(transport, 1, false, false, false);
        let dir = fresh_tempdir();
        let a = write_test_file(&dir, "a.bin", b"AAAA");
        let b = write_test_file(&dir, "b.bin", b"BBBB");

        let _ = batch.upload_file(&a, "/remote/a.bin").await;
        let _ = batch.upload_file(&b, "/remote/b.bin").await;
        let _ = batch
            .download_file("/remote/c.bin", &dir.path().join("c.bin"))
            .await;

        assert_eq!(batch.transport.raw_open_count(), 3);
    }

    #[tokio::test]
    async fn aerorsync_batch_finalize_returns_session_count_one_on_perfect_reuse() {
        let cfg = crate::aerorsync::russh_session_transport::test_dummy_config();
        let transport = RusshSessionTransport::test_with_empty_handle(cfg, 1);
        let batch = AerorsyncBatch::new(transport, 1, false, false, false);

        let totals = Box::new(batch).batch_totals().await;

        assert_eq!(totals.session_count, 1);
    }

    #[tokio::test]
    async fn aerorsync_batch_session_count_increments_on_transient_reconnect() {
        // Reconnect orchestration is wired in a later step; this test pins the
        // reporting contract by simulating a transient reconnect on the shared
        // transport state before finalize.
        let cfg = crate::aerorsync::russh_session_transport::test_dummy_config();
        let transport = RusshSessionTransport::test_with_empty_handle(cfg, 1);
        let batch = AerorsyncBatch::new(transport, 1, false, false, false);
        batch.transport.test_set_handshake_count(2);

        let totals = Box::new(batch).batch_totals().await;

        assert_eq!(totals.session_count, 2);
    }

    /// A delta download that gives up leaves the name of the classic one free,
    /// with the part that one may go on from, and the target as it was.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_delta_that_gives_up_leaves_the_part_of_a_classic_download() {
        let dir = fresh_tempdir();
        let target = dir.path().join("payload.md");
        std::fs::write(&target, b"original-content").unwrap();
        let part = temp_sibling(&target, TEMP_SUFFIX);
        std::fs::write(&part, b"first part").unwrap();

        let mut writer = StreamingAtomicWriter::new(&target).await.unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut writer, b"delta")
            .await
            .unwrap();
        let temp = writer.temp_path().to_path_buf();
        assert!(temp.exists());
        discard_streaming_temp(writer).await;

        assert!(!temp.exists());
        assert_eq!(std::fs::read(&part).unwrap(), b"first part");
        assert_eq!(std::fs::read(&target).unwrap(), b"original-content");
    }

    /// The names next to `local` that begin as its temporaries do: the
    /// writer's `<name>.aerotmp`, and the symlink commit's link, which has a
    /// name of its own after that. Links are listed too: `exists()` follows
    /// a link, and one to nothing reads as absent.
    fn temporaries_of(local: &Path) -> Vec<std::ffi::OsString> {
        let mut begins = local.file_name().unwrap().to_os_string();
        begins.push(crate::aerorsync::streaming_writer::TEMP_SUFFIX);
        let begins = begins.to_string_lossy().into_owned();
        std::fs::read_dir(local.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().starts_with(&begins))
            .collect()
    }

    /// A symlink entry named `name`, pointing at `target`.
    #[cfg(unix)]
    fn link_entry(name: &str, target: &str) -> crate::aerorsync::real_wire::FileListEntry {
        crate::aerorsync::real_wire::FileListEntry {
            flags: 1 << 13,
            path: name.as_bytes().to_vec(),
            size: target.len() as i64,
            mtime: 1_700_000_000,
            mtime_nsec: Some(0),
            mode: 0o120_777,
            uid: None,
            uid_name: None,
            gid: None,
            gid_name: None,
            checksum: vec![],
            symlink_target: Some(target.as_bytes().to_vec()),
            rdev: None,
            xattrs: None,
            acls: None,
        }
    }

    /// The symlink commit removed `<local>.aerotmp` by name before making its
    /// link, whoever held it: another download of the same file writing its
    /// temporary there lost it, and failed at its rename.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_symlink_commit_is_refused_while_another_download_writes_the_file() {
        use tokio::io::AsyncWriteExt;
        let dir = fresh_tempdir();
        let local = dir.path().join("f.lnk");
        let mut live = StreamingAtomicWriter::new(&local).await.unwrap();
        live.write_all(b"the other download").await.unwrap();
        live.flush().await.unwrap();

        let refused =
            create_symlink_atomic(&link_entry("f.lnk", "t.bin"), &local, "/remote/f.lnk").await;
        assert_eq!(
            std::fs::read(live.temp_path()).map_err(|e| e.kind()),
            Ok(b"the other download".to_vec()),
            "the other download's temporary was removed"
        );
        assert!(
            std::fs::symlink_metadata(&local).is_err(),
            "a link was committed"
        );
        assert!(
            matches!(refused, Err(TransferError::Hard { .. })),
            "{refused:?}"
        );
        live.finalize(None, None, None, None, false)
            .await
            .expect("the other download lost its temporary");
        assert_eq!(std::fs::read(&local).unwrap(), b"the other download");
    }

    /// The symlink commit made its link at `<local>.aerotmp`, the name every
    /// download writer of the file uses, and a writer starting there between
    /// the link's creation and its rename removes a link it finds as a
    /// leftover (before, it opened through it): the rename would then publish
    /// that writer's temporary at the local path in place of the link, and
    /// the writer would fail at its own rename.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_writer_starting_during_a_symlink_commit_leaves_the_link_alone() {
        use tokio::io::AsyncWriteExt;
        let dir = fresh_tempdir();
        let local = dir.path().join("f.lnk");
        let mut started = None;
        let slot = &mut started;
        let at = &local;
        create_symlink_atomic_with(
            &link_entry("f.lnk", "t.bin"),
            &local,
            "/remote/f.lnk",
            move || async move {
                *slot = Some(StreamingAtomicWriter::new(at).await.expect("writer"));
            },
        )
        .await
        .expect("commit");

        assert!(std::fs::symlink_metadata(&local)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_link(&local).unwrap(), PathBuf::from("t.bin"));
        let mut writer = started.expect("the writer started during the commit");
        writer.write_all(b"the later download").await.unwrap();
        writer
            .finalize(None, None, None, None, false)
            .await
            .expect("the writer lost its temporary");
        assert_eq!(std::fs::read(&local).unwrap(), b"the later download");
    }
}
