//! Abstraction over the transport that performs delta sync.
//!
//! Today the only implementation ([`RsyncBinaryTransport`]) wraps the local
//! `rsync` binary over an SSH channel. A future Rust-native rsync protocol
//! implementation (the long-term "strada C" effort) will add a second
//! [`RsyncNativeTransport`] that drives the protocol entirely in-process.
//!
//! The sync loop and the [`crate::delta_sync_rsync`] adapter only see this
//! trait; they never name a concrete transport. When the native transport
//! lands, the factory that constructs a `Box<dyn DeltaTransport>` gains a
//! branch and the rest of the stack keeps compiling unchanged.
//!
//! ## Contract
//! Implementations are expected to be cheap to construct (they mostly hold
//! configuration + optional shared handles) and reusable across many file
//! transfers within a single sync session. Capability probing is idempotent
//! and safe to call repeatedly, though callers typically memoize.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// The trait and the abstract contract are cross-platform. Only the binary-rsync
// implementation is Unix-only, and is gated surgically below.
#![allow(dead_code)]

#[cfg(unix)]
use crate::providers::sftp::SharedSshHandle;
#[cfg(unix)]
use crate::rsync_over_ssh::{probe_local_rsync, probe_rsync, rsync_download, rsync_upload};
#[cfg_attr(not(unix), allow(unused_imports))]
use crate::rsync_over_ssh::{RsyncCapability, RsyncConfig, RsyncError, RsyncStats};
use async_trait::async_trait;
use std::path::Path;

/// Optional per-byte progress callback for an interactive (GUI) delta transfer.
///
/// Called with `(transferred_wire_bytes, total_hint)` as the transfer makes
/// network progress: for upload `total_hint` is the full delta payload size
/// (so the bar fills accurately); for download it is the remote file size hint
/// (wire bytes may be fewer than the file on a real delta hit, so the bar can
/// under-fill and complete at reconstruction). It is threaded ONLY from the GUI
/// command path; AeroSync and the CLI pass `None`, so the driver hot path is
/// unchanged for them (a single `is_none()` check per chunk). The aerorsync
/// driver paces the calls (`aerorsync::progress::ProgressThrottle`: every
/// 150 ms or one percent of movement, whichever comes first), so the boxed
/// closure (which emits the GUI `transfer_event`) never runs per chunk.
///
/// Must stay structurally identical to `aerorsync::progress::ProgressSink`;
/// pinned by `delta_transport::progress_sink_pin::aerorsync_delta_progress_sink_is_the_crate_progress_sink`.
pub type DeltaProgressSink = Box<dyn FnMut(u64, u64) + Send>;

/// Metadata a classic download owes the file it writes after a delta
/// download gave up before commit.
///
/// A native delta download lands the remote extended attributes and access
/// ACL on its temporary file before the rename; the classic download that
/// takes over writes a fresh file without them. The transport hands this
/// back with its failure ([`DeltaTransport::download_observed`]), or before
/// any session when the delta path could not start
/// ([`DeltaTransport::download_metadata_policy`]). The caller stages the
/// classic download privately, binds the metadata to the staged file
/// ([`Self::bind`]), and only then publishes it over the target
/// (`delta_sync_rsync::ClassicFallbackStage`), so a refusal keeps the old
/// target. When the metadata cannot be bound and the policy accepts the
/// loss, the staged file is published without it, with a warning: only
/// then does the result differ from what the native path would have left.
///
/// No metadata value the failed session read is applied: a change to an ACL
/// or an xattr leaves the size, the mtime and the bytes of the remote file
/// as they were, so nothing could tell such a value was stale by the time
/// the classic download finished.
#[async_trait]
pub trait ClassicFallbackMetadata: Send + Sync + std::fmt::Debug {
    /// The metadata the transport keeps, as a message names it.
    fn kept(&self) -> &'static str;

    /// Whether a native session ran for the file, so [`Self::bind`] can run
    /// a fresh one. Without it a classic download loses the metadata.
    fn can_bind(&self) -> bool;

    /// Whether losing metadata must fail the transfer instead of warning.
    fn fail_on_metadata_loss(&self) -> bool;

    /// Bind the remote metadata to `staged`, the file the classic download
    /// produced and has not published yet: a fresh native session reads the
    /// remote file at `remote_path` again and, with `staged` as the basis,
    /// replaces it atomically by the content, extended attributes and access
    /// ACL of that one session. `Ok` carries the session's warnings and the
    /// file bytes it carried ([`BoundMetadata`]). On
    /// `Err` (no session can bind, or the session failed) `staged` holds a
    /// complete file without the metadata.
    async fn bind(&self, remote_path: &str, staged: &Path) -> Result<BoundMetadata, RsyncError>;
}

/// What a successful [`ClassicFallbackMetadata::bind`] reports.
#[derive(Debug, Default)]
pub struct BoundMetadata {
    /// The session's warnings.
    pub warnings: Vec<String>,
    /// The file bytes the session carried as literal data: the transfer
    /// work of its second read, beyond the blocks the staged file already
    /// held (rsync's `literal_data`).
    pub carried: u64,
}

/// Why a [`ClassicFallbackMetadata`] that cannot bind loses the metadata.
pub const NO_BINDING_SESSION: &str = "no native session ran for the file";

/// What [`DeltaTransport::download_observed`] returns: the outcome, plus on
/// failure the metadata a classic download that takes over owes the file.
pub type ObservedDownload = (
    Result<RsyncStats, RsyncError>,
    Option<std::sync::Arc<dyn ClassicFallbackMetadata>>,
);

/// Transport abstraction over any delta-capable sync mechanism.
///
/// Implementations must be `Send + Sync` because a single instance is shared
/// by the sync loop across many files. All methods are `&self` so callers
/// don't need a lock; implementations either hold their own internal sync or
/// lean on types (like `Arc<TokioMutex<Handle>>`) that already provide it.
#[async_trait]
pub trait DeltaTransport: Send + Sync {
    /// Stable identifier for this transport, used in logs and UI ("rsync 3.2.7
    /// via ssh" vs. "native-rsync protocol 31"). Cheap to call.
    fn name(&self) -> &'static str;

    /// Probe the remote side for capability. Returns an opaque
    /// [`RsyncCapability`] regardless of implementation: subprocess rsync and
    /// native rsync both report the same shape.
    async fn probe_remote(&self) -> Result<RsyncCapability, RsyncError>;

    /// Probe the local side for capability. For the subprocess transport this
    /// checks that a `rsync` binary is on PATH (or bundled on Windows). For a
    /// native transport this is typically a no-op returning `Ok(())`.
    async fn probe_local(&self) -> Result<(), RsyncError>;

    /// Download `remote_path` into `local_path` with delta semantics.
    async fn download(
        &self,
        remote_path: &str,
        local_path: &Path,
    ) -> Result<RsyncStats, RsyncError>;

    /// Upload `local_path` to `remote_path` with delta semantics.
    async fn upload(&self, local_path: &Path, remote_path: &str) -> Result<RsyncStats, RsyncError>;

    /// Download with an optional per-byte progress sink. The default ignores
    /// the sink and delegates to [`download`](Self::download); only transports
    /// that can report progress (the native rsync driver) override it. The GUI
    /// command path calls this variant; AeroSync, the CLI, and every other
    /// caller keep using [`download`](Self::download) and are unaffected.
    async fn download_with_progress(
        &self,
        remote_path: &str,
        local_path: &Path,
        progress: Option<DeltaProgressSink>,
    ) -> Result<RsyncStats, RsyncError> {
        let _ = progress;
        self.download(remote_path, local_path).await
    }

    /// What a classic download owes when this transport was asked to keep
    /// remote metadata but no session learned it (a failed probe, a batch
    /// that could not open): the policy, with every value unknown. `None`
    /// when the transport keeps no metadata, which is the default.
    fn download_metadata_policy(&self) -> Option<std::sync::Arc<dyn ClassicFallbackMetadata>> {
        None
    }

    /// [`download_metadata_policy`](Self::download_metadata_policy) for a
    /// classic download the caller routes past the delta path on purpose:
    /// the same policy, able to bind the metadata in a fresh native session
    /// ([`ClassicFallbackMetadata::bind`]). `None` by default.
    fn download_binding_policy(&self) -> Option<std::sync::Arc<dyn ClassicFallbackMetadata>> {
        None
    }

    /// [`download_with_progress`](Self::download_with_progress), plus on
    /// failure the metadata a classic download that takes over owes the
    /// file ([`ClassicFallbackMetadata`]). The default owes nothing: only a
    /// transport that lands remote metadata itself overrides it.
    async fn download_observed(
        &self,
        remote_path: &str,
        local_path: &Path,
        progress: Option<DeltaProgressSink>,
    ) -> ObservedDownload {
        (
            self.download_with_progress(remote_path, local_path, progress)
                .await,
            None,
        )
    }

    /// Upload with an optional per-byte progress sink. See
    /// [`download_with_progress`](Self::download_with_progress).
    async fn upload_with_progress(
        &self,
        local_path: &Path,
        remote_path: &str,
        progress: Option<DeltaProgressSink>,
    ) -> Result<RsyncStats, RsyncError> {
        let _ = progress;
        self.upload(local_path, remote_path).await
    }

    /// Begin a session-reuse batch.
    ///
    /// Default impl returns a [`NoopBatch`], a marker that signals the
    /// transport does not support session reuse. Sync loops should detect
    /// this via [`DeltaBatch::is_noop`] and fall back to the per-file
    /// single-shot path ([`DeltaTransport::upload`] / [`download`]) without
    /// invoking the batch methods.
    ///
    /// Transports that DO support session reuse (the native rsync prototype
    /// in P3-T01 W3.2) override this to return a concrete `DeltaBatch` impl
    /// that keeps a single SSH session alive across N file transfers: the
    /// session_count in [`BatchStats`] reflects how many handshakes the
    /// batch actually paid for.
    ///
    /// [`NoopBatch`]: NoopBatch
    /// [`DeltaBatch::is_noop`]: DeltaBatch::is_noop
    /// [`download`]: Self::download
    /// [`BatchStats`]: BatchStats
    async fn begin_batch(&self) -> Result<Box<dyn DeltaBatch>, RsyncError> {
        Ok(Box::new(NoopBatch::new()))
    }
}

/// Stats accumulated by a [`DeltaBatch`] from creation to [`finalize`].
///
/// `session_count` is the headline metric for P3-T01 W3: when the batch reuses
/// a single SSH session perfectly across all files it reports `1`. Values > 1
/// mean the underlying SSH session was rebuilt mid-batch (e.g. a transient
/// TCP RST or idle timeout) and the batch transparently reconnected.
///
/// `bytes_on_wire` aggregates the wire byte count across all files; useful for
/// the post-sync UI line "Delta: 84 files in 1 session, 1.2 MB on wire".
///
/// `partial` is set when [`DeltaBatch::cancel`] was observed before all
/// queued files completed: N successful + 1 in-flight cancelled (with
/// `.aerotmp` rollback) + remaining never tried.
///
/// [`finalize`]: DeltaBatch::finalize
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BatchStats {
    pub files_transferred: u64,
    pub bytes_on_wire: u64,
    pub session_count: u32,
    pub partial: bool,
}

/// Session-reuse handle returned by [`DeltaTransport::begin_batch`].
///
/// A batch wraps a long-lived underlying transport session (typically a
/// single SSH exec channel for native rsync) and routes N file transfers
/// through it without paying handshake cost on each one. The contract:
///
/// - `upload`/`download` are sequential: no parallelism in P3-T01.
/// - `cancel` is cooperative and idempotent: it sets a flag; in-flight
///   transfers observe it on chunk boundaries and unwind via the
///   `StreamingAtomicWriter` Drop invariant (the `<target>.aerotmp` is
///   left orphan, the original target file is intact).
/// - `finalize` consumes the batch and surfaces the [`BatchStats`]. After
///   `finalize` the underlying session is closed.
///
/// Marker impls (see [`NoopBatch`]) override [`is_noop`] to `true` so the
/// caller can detect "this transport doesn't support session reuse" and
/// fall back to the single-shot path.
///
/// [`is_noop`]: DeltaBatch::is_noop
#[async_trait]
pub trait DeltaBatch: Send + Sync {
    /// True for marker batches that do not actually reuse a session.
    /// Default: false. Override in [`NoopBatch`].
    fn is_noop(&self) -> bool {
        false
    }

    /// Upload `local_path` to `remote_path` reusing the batch session.
    /// Returns per-file [`RsyncStats`]; aggregate stats live in [`BatchStats`].
    async fn upload(
        &mut self,
        local_path: &Path,
        remote_path: &str,
    ) -> Result<RsyncStats, RsyncError>;

    /// Download `remote_path` to `local_path` reusing the batch session.
    async fn download(
        &mut self,
        remote_path: &str,
        local_path: &Path,
    ) -> Result<RsyncStats, RsyncError>;

    /// [`download`](Self::download), plus on failure the metadata a classic
    /// download that takes over owes the file. See
    /// [`DeltaTransport::download_observed`].
    async fn download_observed(
        &mut self,
        remote_path: &str,
        local_path: &Path,
    ) -> ObservedDownload {
        (self.download(remote_path, local_path).await, None)
    }

    /// Cooperative cancel. Idempotent: subsequent calls are no-ops.
    /// Cancel after [`finalize`] is also a no-op.
    fn cancel(&self);

    /// Consume the batch and return aggregated stats. The underlying
    /// session is torn down here. After `finalize` the batch is gone.
    async fn finalize(self: Box<Self>) -> Result<BatchStats, RsyncError>;
}

/// Marker [`DeltaBatch`] returned by the default [`DeltaTransport::begin_batch`]
/// impl. Signals that the transport does not support session reuse: the
/// sync loop must use the single-shot [`DeltaTransport::upload`] /
/// [`DeltaTransport::download`] methods instead.
///
/// Calling `upload` or `download` on a `NoopBatch` returns
/// [`RsyncError::TransferFailed`] with a diagnostic message; callers should
/// branch on [`DeltaBatch::is_noop`] before reaching that path.
pub struct NoopBatch {
    stats: BatchStats,
}

impl NoopBatch {
    pub fn new() -> Self {
        Self {
            stats: BatchStats::default(),
        }
    }
}

impl Default for NoopBatch {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl DeltaBatch for NoopBatch {
    fn is_noop(&self) -> bool {
        true
    }

    async fn upload(
        &mut self,
        _local_path: &Path,
        _remote_path: &str,
    ) -> Result<RsyncStats, RsyncError> {
        Err(RsyncError::TransferFailed {
            exit: -1,
            stderr: "NoopBatch::upload called: transport does not support session reuse, \
                     use the single-shot DeltaTransport::upload instead"
                .into(),
        })
    }

    async fn download(
        &mut self,
        _remote_path: &str,
        _local_path: &Path,
    ) -> Result<RsyncStats, RsyncError> {
        Err(RsyncError::TransferFailed {
            exit: -1,
            stderr: "NoopBatch::download called: transport does not support session reuse, \
                     use the single-shot DeltaTransport::download instead"
                .into(),
        })
    }

    fn cancel(&self) {
        // No-op: NoopBatch never holds a session, never has files in flight.
    }

    async fn finalize(self: Box<Self>) -> Result<BatchStats, RsyncError> {
        Ok(self.stats)
    }
}

/// Delta transport backed by the local `rsync` binary driven via SSH.
///
/// Construction is zero-cost: the handle is an `Arc` clone, the config is a
/// small struct. Reuse one instance per sync session and pass it to the
/// adapter layer as `&dyn DeltaTransport`.
///
/// **Platform:** Unix-only. The implementation spawns the system `rsync`
/// binary, which is not available on Windows as a first-class dependency.
/// Windows delivers delta sync through the native prototype transport
/// (`AerorsyncDeltaTransport`) gated behind the `aerorsync`
/// cargo feature.
#[cfg(unix)]
pub struct RsyncBinaryTransport {
    config: RsyncConfig,
    /// Only required for `probe_remote` (runs a command on the existing SSH
    /// session). Downloads/uploads spawn their own rsync subprocess which
    /// opens its own SSH transport, so the handle is not held during transfer.
    handle: Option<SharedSshHandle>,
}

#[cfg(unix)]
impl RsyncBinaryTransport {
    pub fn new(config: RsyncConfig, handle: Option<SharedSshHandle>) -> Self {
        Self { config, handle }
    }

    /// A password session's pin cannot ride `ssh`, which sends `none` first:
    /// every operation is a hard rejection, never a soft "unavailable" that
    /// the adapter would turn into a fallback. `providers::sftp` never builds
    /// this transport for such a session (`classic_binary_allowed`).
    fn refuse_password_pin(&self) -> Result<(), RsyncError> {
        if self.config.pinned_password {
            return Err(RsyncError::HardRejection(
                "PinnedPasswordMismatch: the session logged in with a password; the rsync binary cannot repeat it".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(unix)]
#[async_trait]
impl DeltaTransport for RsyncBinaryTransport {
    fn name(&self) -> &'static str {
        "rsync-binary-over-ssh"
    }

    async fn probe_remote(&self) -> Result<RsyncCapability, RsyncError> {
        self.refuse_password_pin()?;
        let handle = self.handle.clone().ok_or(RsyncError::RemoteNotAvailable)?;
        probe_rsync(handle).await
    }

    async fn probe_local(&self) -> Result<(), RsyncError> {
        probe_local_rsync().await.map(|_| ())
    }

    async fn download(
        &self,
        remote_path: &str,
        local_path: &Path,
    ) -> Result<RsyncStats, RsyncError> {
        self.refuse_password_pin()?;
        rsync_download(remote_path, local_path, &self.config, None).await
    }

    async fn upload(&self, local_path: &Path, remote_path: &str) -> Result<RsyncStats, RsyncError> {
        self.refuse_password_pin()?;
        rsync_upload(local_path, remote_path, &self.config, None).await
    }

    async fn download_with_progress(
        &self,
        remote_path: &str,
        local_path: &Path,
        progress: Option<DeltaProgressSink>,
    ) -> Result<RsyncStats, RsyncError> {
        self.refuse_password_pin()?;
        rsync_download(remote_path, local_path, &self.config, progress).await
    }

    async fn upload_with_progress(
        &self,
        local_path: &Path,
        remote_path: &str,
        progress: Option<DeltaProgressSink>,
    ) -> Result<RsyncStats, RsyncError> {
        self.refuse_password_pin()?;
        rsync_upload(local_path, remote_path, &self.config, progress).await
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn test_config() -> RsyncConfig {
        RsyncConfig {
            ssh_user: "u".into(),
            ssh_host: "h".into(),
            ssh_key_path: Some(PathBuf::from("/dev/null")),
            ..Default::default()
        }
    }

    #[test]
    fn binary_transport_name_is_stable() {
        let t = RsyncBinaryTransport::new(test_config(), None);
        assert_eq!(t.name(), "rsync-binary-over-ssh");
    }

    #[tokio::test]
    async fn probe_remote_fails_cleanly_without_handle() {
        let t = RsyncBinaryTransport::new(test_config(), None);
        match t.probe_remote().await {
            Err(RsyncError::RemoteNotAvailable) => {}
            other => panic!("expected RemoteNotAvailable, got {:?}", other),
        }
    }

    #[test]
    fn trait_object_is_constructible() {
        // Compile-time guard: verify `RsyncBinaryTransport: DeltaTransport`
        // produces a valid trait object. If this breaks, a future impl added
        // something that isn't dyn-compatible.
        let t: Box<dyn DeltaTransport> = Box::new(RsyncBinaryTransport::new(test_config(), None));
        assert_eq!(t.name(), "rsync-binary-over-ssh");
    }

    // P3-T01 W3.1: DeltaBatch / NoopBatch / default begin_batch tests.
    // The first two pin the compat contract: any transport that does NOT
    // override `begin_batch` (today: every transport, including
    // `RsyncBinaryTransport`) inherits the `NoopBatch` marker, which the
    // sync loop will detect via `is_noop()` and bypass.

    #[tokio::test]
    async fn rsync_binary_transport_inherits_default_noop_batch() {
        let t = RsyncBinaryTransport::new(test_config(), None);
        let batch = t
            .begin_batch()
            .await
            .expect("default begin_batch never fails");
        assert!(
            batch.is_noop(),
            "RsyncBinaryTransport must inherit the NoopBatch default until W3.2 wires \
             a real session-reuse impl"
        );
    }

    #[tokio::test]
    async fn default_begin_batch_returns_noop_for_unimplemented_transports() {
        // Defines a minimal DeltaTransport that never overrides begin_batch.
        // Mirrors the "future transport that doesn't yet support session
        // reuse" case: it must compile and report is_noop()=true.
        struct UnimplementedTransport;

        #[async_trait]
        impl DeltaTransport for UnimplementedTransport {
            fn name(&self) -> &'static str {
                "unimplemented-test-transport"
            }
            async fn probe_remote(&self) -> Result<RsyncCapability, RsyncError> {
                Err(RsyncError::RemoteNotAvailable)
            }
            async fn probe_local(&self) -> Result<(), RsyncError> {
                Ok(())
            }
            async fn download(
                &self,
                _remote_path: &str,
                _local_path: &Path,
            ) -> Result<RsyncStats, RsyncError> {
                Err(RsyncError::RemoteNotAvailable)
            }
            async fn upload(
                &self,
                _local_path: &Path,
                _remote_path: &str,
            ) -> Result<RsyncStats, RsyncError> {
                Err(RsyncError::RemoteNotAvailable)
            }
        }

        let t = UnimplementedTransport;
        let batch = t
            .begin_batch()
            .await
            .expect("default begin_batch is infallible");
        assert!(batch.is_noop());
    }

    #[tokio::test]
    async fn noop_batch_finalize_returns_default_stats() {
        let batch: Box<dyn DeltaBatch> = Box::new(NoopBatch::new());
        let stats = batch
            .finalize()
            .await
            .expect("NoopBatch finalize is infallible");
        assert_eq!(stats, BatchStats::default());
        assert_eq!(stats.files_transferred, 0);
        assert_eq!(stats.bytes_on_wire, 0);
        assert_eq!(stats.session_count, 0);
        assert!(!stats.partial);
    }

    #[tokio::test]
    async fn noop_batch_upload_surfaces_helpful_error() {
        let mut batch = NoopBatch::new();
        let result = batch
            .upload(Path::new("/tmp/x"), "/remote/x")
            .await
            .expect_err("NoopBatch::upload must always fail");
        match result {
            RsyncError::TransferFailed { stderr, .. } => {
                assert!(
                    stderr.contains("session reuse"),
                    "error must mention session reuse so callers know to use single-shot path: {stderr}"
                );
            }
            other => panic!("expected TransferFailed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn noop_batch_cancel_is_idempotent() {
        let batch = NoopBatch::new();
        // Cancel before any operation: no panic, no state change.
        batch.cancel();
        batch.cancel();
        batch.cancel();
        // Finalize is still infallible afterwards.
        let stats = Box::new(batch).finalize().await.expect("infallible");
        assert_eq!(stats, BatchStats::default());
    }
}

#[cfg(all(test, feature = "aerorsync"))]
mod progress_sink_pin {
    /// The application keeps `crate::delta_transport::DeltaProgressSink` (this
    /// module compiles with the feature off) while the aerorsync module owns
    /// `aerorsync::progress::ProgressSink`. They must be the same type, so
    /// callers hand one to the other without conversion: if the two aliases
    /// ever diverge, `same` stops compiling. That is the pin.
    ///
    /// It lives here, and not in the module's own `tests.rs`, because the
    /// module's import budget forbids naming an application path inside
    /// `src/aerorsync/` (test code included). The `aerorsync_` prefix keeps it
    /// selected by the module's suite filter. It has its own module because
    /// `tests` above is unix-only and the alias is not: inside it, Windows never
    /// compiled the pin.
    #[test]
    fn aerorsync_delta_progress_sink_is_the_crate_progress_sink() {
        fn same(
            s: crate::delta_transport::DeltaProgressSink,
        ) -> crate::aerorsync::progress::ProgressSink {
            s
        }
        let calls = std::sync::Arc::new(std::sync::Mutex::new(0u32));
        let c = calls.clone();
        let mut sink = same(Box::new(move |_, _| *c.lock().unwrap() += 1));
        sink(1, 2);
        assert_eq!(*calls.lock().unwrap(), 1);
    }
}
