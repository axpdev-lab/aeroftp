//! The application's `DeltaTransport` and `DeltaBatch` implementations
//! for the aerorsync module.
//!
//! The trait methods are the only place that has to produce an
//! `RsyncError` or an `RsyncStats`, which is why they live on this side
//! of the fence: the module cannot name those types, and it cannot
//! import this adapter either. Each method calls the module's
//! crate-owned entry point and renders the outcome through
//! [`crate::aerorsync_adapter::errors`].
//!
//! The implementations stay on the module's own types, so every caller
//! that constructs an `AerorsyncDeltaTransport` and uses it as a
//! `dyn DeltaTransport` keeps compiling unchanged: an implementation is
//! resolved crate-wide, not by the module it is written in.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use std::path::Path;

use async_trait::async_trait;

use crate::aerorsync::delta_transport_impl::{
    AerorsyncBatch, AerorsyncDeltaTransport, FallbackMetadata, AERORSYNC_TRANSPORT_NAME,
};
use crate::aerorsync_adapter::errors::{
    probe_error_to_rsync, probe_to_capability, report_to_rsync_stats, to_rsync_error,
    upload_error_to_rsync,
};
use crate::delta_transport::{
    BatchStats, ClassicFallbackMetadata, DeltaBatch, DeltaTransport, ObservedDownload,
};
use crate::rsync_over_ssh::{RsyncCapability, RsyncError, RsyncStats};

#[async_trait]
impl DeltaTransport for AerorsyncDeltaTransport {
    fn name(&self) -> &'static str {
        AERORSYNC_TRANSPORT_NAME
    }

    async fn probe_remote(&self) -> Result<RsyncCapability, RsyncError> {
        // U-04: a non-zero exit or a transport failure becomes
        // `RsyncError::RemoteNotAvailable` so the probe cache
        // (`PROBE_CACHE`, 5-minute TTL) memoises a typed "unavailable"
        // verdict: without this, every file in a multi-file sync would
        // enter the native path, pay a fresh SSH setup, fail at
        // `open_raw_stream`, and only then fall back to classic.
        match self.probe().await {
            Ok(probe) => Ok(probe_to_capability(probe)),
            Err(failure) => {
                let rsync_error = probe_error_to_rsync(failure.error);
                // An SSH leg that never came up is returned without a
                // warning of its own, as it was before the module owned
                // the probe: the connect failure is already reported
                // where the connection was asked for.
                if failure.at_connect || matches!(rsync_error, RsyncError::HardRejection(_)) {
                    return Err(rsync_error);
                }
                let (host, port) = self.endpoint();
                tracing::warn!(
                    "native rsync probe failed for {}:{}: {}: marking remote unavailable",
                    host,
                    port,
                    rsync_error
                );
                Err(rsync_error)
            }
        }
    }

    async fn probe_local(&self) -> Result<(), RsyncError> {
        Ok(())
    }

    async fn download(
        &self,
        remote_path: &str,
        local_path: &Path,
    ) -> Result<RsyncStats, RsyncError> {
        self.download_inner(remote_path, local_path, None)
            .await
            .map(report_to_rsync_stats)
            .map_err(to_rsync_error)
    }

    async fn download_with_progress(
        &self,
        remote_path: &str,
        local_path: &Path,
        progress: Option<crate::aerorsync::progress::ProgressSink>,
    ) -> Result<RsyncStats, RsyncError> {
        self.download_inner(remote_path, local_path, progress)
            .await
            .map(report_to_rsync_stats)
            .map_err(to_rsync_error)
    }

    async fn download_observed(
        &self,
        remote_path: &str,
        local_path: &Path,
        progress: Option<crate::aerorsync::progress::ProgressSink>,
    ) -> ObservedDownload {
        let (result, owed) = self
            .download_reporting_fallback(remote_path, local_path, progress)
            .await;
        (
            result.map(report_to_rsync_stats).map_err(to_rsync_error),
            owed.map(owed_metadata),
        )
    }

    fn download_metadata_policy(&self) -> Option<std::sync::Arc<dyn ClassicFallbackMetadata>> {
        self.unknown_fallback_metadata().map(owed_metadata)
    }

    fn download_binding_policy(&self) -> Option<std::sync::Arc<dyn ClassicFallbackMetadata>> {
        self.binding_fallback_metadata().map(owed_metadata)
    }

    async fn upload(&self, local_path: &Path, remote_path: &str) -> Result<RsyncStats, RsyncError> {
        self.upload_inner(local_path, remote_path, None)
            .await
            .map(report_to_rsync_stats)
            .map_err(upload_error_to_rsync)
    }

    async fn upload_with_progress(
        &self,
        local_path: &Path,
        remote_path: &str,
        progress: Option<crate::aerorsync::progress::ProgressSink>,
    ) -> Result<RsyncStats, RsyncError> {
        self.upload_inner(local_path, remote_path, progress)
            .await
            .map(report_to_rsync_stats)
            .map_err(upload_error_to_rsync)
    }

    /// Open a session-reuse batch. A failed handshake degrades to
    /// [`crate::delta_transport::NoopBatch`] so the sync loop falls back
    /// to the single-shot per-file path without losing the file, except a
    /// login refusal ([`AerorsyncErrorKind::refuses_the_login`], the rule
    /// the probe mapping reads too): that one is returned as the hard
    /// rejection it is, so the run stops before anything is written
    /// (CodeRabbit 4575991598).
    ///
    /// [`AerorsyncErrorKind::refuses_the_login`]: crate::aerorsync::types::AerorsyncErrorKind::refuses_the_login
    async fn begin_batch(&self) -> Result<Box<dyn DeltaBatch>, RsyncError> {
        match self.open_batch().await {
            Ok(batch) => Ok(Box::new(batch)),
            Err(e) => batch_login_failed(e),
        }
    }
}

/// What a batch whose login failed with `e` becomes: the hard rejection of
/// a login refusal, or a [`crate::delta_transport::NoopBatch`].
fn batch_login_failed(
    e: crate::aerorsync::types::AerorsyncError,
) -> Result<Box<dyn DeltaBatch>, RsyncError> {
    if e.kind.refuses_the_login() {
        return Err(probe_error_to_rsync(e));
    }
    tracing::warn!(
        "AerorsyncDeltaTransport::begin_batch: russh connect failed ({}); \
         falling back to NoopBatch: sync loop will use single-shot per-file path",
        e
    );
    Ok(Box::new(crate::delta_transport::NoopBatch::new()))
}

#[async_trait]
impl DeltaBatch for AerorsyncBatch {
    async fn upload(
        &mut self,
        local_path: &Path,
        remote_path: &str,
    ) -> Result<RsyncStats, RsyncError> {
        self.upload_file(local_path, remote_path)
            .await
            .map(report_to_rsync_stats)
            .map_err(upload_error_to_rsync)
    }

    async fn download(
        &mut self,
        remote_path: &str,
        local_path: &Path,
    ) -> Result<RsyncStats, RsyncError> {
        self.download_file(remote_path, local_path)
            .await
            .map(report_to_rsync_stats)
            .map_err(to_rsync_error)
    }

    async fn download_observed(
        &mut self,
        remote_path: &str,
        local_path: &Path,
    ) -> ObservedDownload {
        let (result, owed) = self
            .download_file_reporting_fallback(remote_path, local_path)
            .await;
        (
            result.map(report_to_rsync_stats).map_err(to_rsync_error),
            owed.map(owed_metadata),
        )
    }

    fn cancel(&self) {
        self.cancel_batch();
    }

    async fn finalize(self: Box<Self>) -> Result<BatchStats, RsyncError> {
        let totals = self.batch_totals().await;
        Ok(BatchStats {
            files_transferred: totals.files_transferred,
            bytes_on_wire: totals.bytes_on_wire,
            session_count: totals.session_count,
            partial: totals.partial,
        })
    }
}

/// The module's [`FallbackMetadata`] as the application's
/// [`ClassicFallbackMetadata`].
fn owed_metadata(owed: FallbackMetadata) -> std::sync::Arc<dyn ClassicFallbackMetadata> {
    std::sync::Arc::new(owed)
}

#[async_trait]
impl ClassicFallbackMetadata for FallbackMetadata {
    fn kept(&self) -> &'static str {
        FallbackMetadata::kept(self)
    }

    fn can_bind(&self) -> bool {
        FallbackMetadata::can_bind(self)
    }

    fn fail_on_metadata_loss(&self) -> bool {
        FallbackMetadata::fail_on_metadata_loss(self)
    }

    async fn bind(
        &self,
        remote_path: &str,
        staged: &Path,
    ) -> Result<crate::delta_transport::BoundMetadata, RsyncError> {
        match FallbackMetadata::bind(self, remote_path, staged).await {
            Some(Ok(report)) => Ok(crate::delta_transport::BoundMetadata {
                carried: report.session.literal_bytes,
                warnings: report.warnings,
            }),
            Some(Err(e)) => Err(to_rsync_error(e)),
            None => Err(RsyncError::ProbeFailed(
                crate::delta_transport::NO_BINDING_SESSION.into(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aerorsync::types::{AerorsyncError, AerorsyncErrorKind};

    /// CodeRabbit 4575991598: a batch login that ends with a login refusal
    /// is the hard rejection the probe would give, naming its kind; every
    /// other kind degrades to the single-shot path. The four refusals are
    /// named here, not read back from `refuses_the_login`.
    #[test]
    fn a_refused_batch_login_is_a_hard_rejection_and_nothing_else_is() {
        const REFUSALS: [AerorsyncErrorKind; 4] = [
            AerorsyncErrorKind::HostKeyRejected,
            AerorsyncErrorKind::PinnedKeyMismatch,
            AerorsyncErrorKind::PinnedPasswordMismatch,
            AerorsyncErrorKind::PinnedLoginRefused,
        ];
        for kind in AerorsyncErrorKind::ALL {
            let outcome = batch_login_failed(AerorsyncError::new(kind, "login detail"));
            match outcome {
                Err(RsyncError::HardRejection(msg)) if REFUSALS.contains(&kind) => {
                    assert!(msg.contains(&format!("({kind:?})")), "{kind:?}: {msg}");
                }
                Ok(batch) if !REFUSALS.contains(&kind) => {
                    assert!(batch.is_noop(), "{kind:?}");
                }
                Err(other) => panic!("{kind:?} gave {other:?}"),
                Ok(_) => panic!("{kind:?} gave a batch"),
            }
        }
    }

    /// A batch whose SSH handshake really fails degrades to the marker
    /// batch instead of failing the sync, end to end through
    /// `begin_batch`: the loop then moves every file on the single-shot
    /// path. The peer accepts the TCP connection and closes it before any
    /// SSH byte, so the failure is the handshake itself (a transport
    /// failure, not a login refusal), with no race on a freed port.
    #[tokio::test]
    async fn begin_batch_degrades_to_noop_when_the_handshake_fails() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback port");
        let port = listener.local_addr().expect("local addr").port();
        let peer = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                drop(socket);
            }
        });

        let mut config = crate::aerorsync::ssh_transport::SshTransportConfig::localhost_test(
            "/dev/null".into(),
            1 << 20,
        );
        config.port = port;
        let transport = AerorsyncDeltaTransport::new(config, 1);

        let err = match transport.open_batch().await {
            Err(e) => e,
            Ok(_) => panic!("a peer that closes before any SSH byte must fail the handshake"),
        };
        assert_eq!(err.kind, AerorsyncErrorKind::TransportFailure, "{err}");

        let batch = transport
            .begin_batch()
            .await
            .expect("a failed handshake must not fail begin_batch");
        assert!(
            batch.is_noop(),
            "a failed handshake must hand back the NoopBatch marker"
        );
        peer.abort();
    }
}
