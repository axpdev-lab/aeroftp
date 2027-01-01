//! Maps from the module's crate-owned carriers onto the application
//! error, statistics and capability types.
//!
//! Only this file knows the envelope format `delta_sync_rsync` re-reads,
//! and only this file decides which `RsyncError` variant a driver
//! failure becomes. The module hands over a typed carrier and the
//! commit flag it observed; the fallback policy that turns the two into
//! a verdict stays in the module, where the protocol knowledge is.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::aerorsync::fallback_policy::{classify_fallback, FallbackVerdict};
use crate::aerorsync::transport::TransportProbe;
use crate::aerorsync::types::{
    AerorsyncError, AerorsyncErrorKind, TransferError, TransferReport, UploadProof,
};
use crate::rsync_over_ssh::{RsyncCapability, RsyncError, RsyncStats};

/// Render a crate-owned [`TransferReport`] into the application
/// statistics type. The speedup is rsync's: the total size over the bytes
/// that crossed the wire, both ways, and 1.0 when none did (never a
/// division by zero).
pub fn report_to_rsync_stats(report: TransferReport) -> RsyncStats {
    let on_wire = report
        .session
        .bytes_sent
        .saturating_add(report.session.bytes_received);
    let speedup = if on_wire > 0 {
        report.total_size as f64 / on_wire as f64
    } else {
        1.0
    };
    RsyncStats {
        bytes_sent: report.session.bytes_sent,
        bytes_received: report.session.bytes_received,
        total_size: report.total_size,
        speedup,
        duration_ms: report.duration_ms,
        copy_blocks: report.session.copy_blocks,
        upload_proof: report.upload_proof.map(|proof| match proof {
            UploadProof::Confirmed => "confirmed",
            UploadProof::ExitStatus => "exit-status",
        }),
        warnings: report.warnings,
    }
}

/// Render a crate-owned [`TransferError`] into the application error
/// type. Every string is the one the module produced, verbatim; only
/// the `Native` arm adds anything, and it adds the same envelope
/// `map_native_error_to_rsync` has always added.
pub fn to_rsync_error(err: TransferError) -> RsyncError {
    match err {
        TransferError::Soft { detail } => RsyncError::TransferFailed {
            exit: -1,
            stderr: detail,
        },
        TransferError::Hard { detail } => RsyncError::HardRejection(detail),
        TransferError::Io(io) => RsyncError::Io(io),
        TransferError::TooSmall { size, threshold } => RsyncError::TooSmall { size, threshold },
        TransferError::Native { error, committed } => map_native_error_to_rsync(error, committed),
        TransferError::Unconfirmed { error } => RsyncError::RemoteEnded {
            message: error.detail,
            sent: true,
        },
    }
}

/// Translate a typed `AerorsyncError` into the production `RsyncError`
/// by consulting the fallback policy matrix. The resulting variant drives
/// downstream semantics through `delta_sync_rsync::transfer_with_delta`:
///
/// - `FallbackVerdict::Cancel` → `RsyncError::Cancelled` →
///   `DeltaSyncResult::fallback` (`transfer_with_delta` folds it into
///   the generic-fallback catch-all; the sync loop surfaces it as a
///   cancelled transfer).
/// - `FallbackVerdict::AttemptClassicSftpFallback` →
///   `RsyncError::TransferFailed { exit: -1, stderr: ... }` →
///   `DeltaSyncResult::fallback` → classic SFTP transparently.
/// - `FallbackVerdict::HardError` → `RsyncError::HardRejection(...)` →
///   `DeltaSyncResult::hard_error` → surfaced to the user, classic
///   fallback suppressed. This is the R4 solution.
///
/// A remote command that broke the session off is outside the matrix: it
/// keeps its own words, and the caller decides with them.
fn map_native_error_to_rsync(err: AerorsyncError, committed: bool) -> RsyncError {
    if err.kind == AerorsyncErrorKind::RemoteCommandFailed {
        return RsyncError::RemoteEnded {
            message: err.detail,
            sent: committed,
        };
    }
    match classify_fallback(&err, committed) {
        FallbackVerdict::Cancel => RsyncError::Cancelled,
        FallbackVerdict::AttemptClassicSftpFallback => RsyncError::TransferFailed {
            exit: -1,
            stderr: format!("native fallback ({:?}): {}", err.kind, err.detail),
        },
        FallbackVerdict::HardError => RsyncError::HardRejection(format!(
            "native hard rejection ({:?}): {}",
            err.kind, err.detail
        )),
    }
}

/// Render a failed probe as the application error.
///
/// The rule is the application's, not the module's: a login refusal
/// ([`AerorsyncErrorKind::refuses_the_login`]: a host key rejection, a
/// pinned session key that is not the key the session logged in with, a
/// password pin the delta login cannot repeat, or the server's refusal of
/// the pinned credential itself, X1) is surfaced as a hard rejection so the
/// user sees why the native path refused, and everything else collapses
/// into "remote not available", which is the verdict the probe cache in
/// `delta_sync_rsync` memoises. The batch login reads the same rule
/// (`begin_batch`).
pub fn probe_error_to_rsync(err: AerorsyncError) -> RsyncError {
    if err.kind.refuses_the_login() {
        return map_native_error_to_rsync(err, false);
    }
    RsyncError::RemoteNotAvailable
}

/// Render the module's probe result as the application capability
/// record. The banner and the negotiated protocol number are what the
/// probe cache in `delta_sync_rsync` memoises.
pub fn probe_to_capability(probe: TransportProbe) -> RsyncCapability {
    RsyncCapability {
        version: probe.remote_banner,
        protocol: probe.protocol.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aerorsync::types::{AerorsyncErrorKind, SessionStats};

    #[test]
    fn map_cancel_maps_to_rsync_cancelled_regardless_of_committed() {
        for committed in [false, true] {
            let err = AerorsyncError::cancelled("user abort");
            let rs = map_native_error_to_rsync(err, committed);
            assert!(
                matches!(rs, RsyncError::Cancelled),
                "committed={committed} → expected RsyncError::Cancelled, got {rs:?}"
            );
        }
    }

    #[test]
    fn map_pre_commit_environmental_errors_land_in_transfer_failed_minus_one() {
        let kinds = [
            AerorsyncErrorKind::UnsupportedVersion,
            AerorsyncErrorKind::NegotiationFailed,
            AerorsyncErrorKind::TransportFailure,
            AerorsyncErrorKind::RemoteError,
        ];
        for kind in kinds {
            let err = AerorsyncError::new(kind, "env");
            let rs = map_native_error_to_rsync(err, false);
            match rs {
                RsyncError::TransferFailed { exit, stderr } => {
                    assert_eq!(exit, -1, "pre-commit {kind:?} must use sentinel -1");
                    assert!(stderr.contains("native fallback"));
                    assert!(stderr.contains(&format!("{kind:?}")));
                }
                other => panic!("pre-commit {kind:?} → expected TransferFailed, got {other:?}"),
            }
        }
    }

    #[test]
    fn map_pre_commit_host_key_rejected_is_hard_rejection() {
        // R4 pin: HostKeyRejected MUST produce HardRejection even pre-commit,
        // so `transfer_with_delta` routes it to `hard_error` and the user
        // sees the failure: no silent classic fallback.
        let err = AerorsyncError::host_key_rejected("fingerprint mismatch");
        let rs = map_native_error_to_rsync(err, false);
        match rs {
            RsyncError::HardRejection(msg) => {
                assert!(msg.contains("HostKeyRejected"));
                assert!(msg.contains("fingerprint mismatch"));
            }
            other => panic!("expected HardRejection, got {other:?}"),
        }
    }

    #[test]
    fn map_probe_host_key_rejected_is_hard_rejection() {
        let err = AerorsyncError::host_key_rejected("probe fingerprint mismatch");
        let rs = probe_error_to_rsync(err);
        match rs {
            RsyncError::HardRejection(msg) => {
                assert!(msg.contains("HostKeyRejected"));
                assert!(msg.contains("probe fingerprint mismatch"));
            }
            other => panic!("probe HostKeyRejected must be hard, got {other:?}"),
        }
    }

    /// CodeRabbit 4575991582: every kind through the probe mapping. The
    /// four login refusals, named here and not read back from
    /// `refuses_the_login`, are hard rejections that carry their kind and
    /// detail; every other kind is "remote not available". Taking any of
    /// the four out of `refuses_the_login`, or the mapping's call to it,
    /// turns its row red.
    #[test]
    fn every_login_refusal_kind_is_hard_through_the_probe_mapping() {
        const REFUSALS: [AerorsyncErrorKind; 4] = [
            AerorsyncErrorKind::HostKeyRejected,
            AerorsyncErrorKind::PinnedKeyMismatch,
            AerorsyncErrorKind::PinnedPasswordMismatch,
            AerorsyncErrorKind::PinnedLoginRefused,
        ];
        for kind in AerorsyncErrorKind::ALL {
            let refused = REFUSALS.contains(&kind);
            assert_eq!(kind.refuses_the_login(), refused, "{kind:?}");
            match probe_error_to_rsync(AerorsyncError::new(kind, "probe detail")) {
                RsyncError::HardRejection(msg) if refused => {
                    assert!(msg.contains(&format!("({kind:?})")), "{kind:?}: {msg}");
                    assert!(msg.contains("probe detail"), "{kind:?}: {msg}");
                }
                RsyncError::RemoteNotAvailable if !refused => {}
                other => panic!("probe {kind:?} (refusal: {refused}) gave {other:?}"),
            }
        }
    }

    #[test]
    fn map_probe_environmental_error_is_remote_not_available() {
        let err = AerorsyncError::transport("rsync missing");
        let rs = probe_error_to_rsync(err);
        assert!(matches!(rs, RsyncError::RemoteNotAvailable));
    }

    #[test]
    fn map_post_commit_non_cancel_is_always_hard_rejection() {
        let kinds = [
            AerorsyncErrorKind::UnsupportedVersion,
            AerorsyncErrorKind::InvalidFrame,
            AerorsyncErrorKind::TransportFailure,
            AerorsyncErrorKind::NegotiationFailed,
            AerorsyncErrorKind::PlannerRejected,
            AerorsyncErrorKind::IllegalStateTransition,
            AerorsyncErrorKind::RemoteError,
            AerorsyncErrorKind::UnexpectedMessage,
            AerorsyncErrorKind::HostKeyRejected,
            AerorsyncErrorKind::PinnedKeyMismatch,
            AerorsyncErrorKind::PinnedPasswordMismatch,
            AerorsyncErrorKind::PinnedLoginRefused,
            AerorsyncErrorKind::Internal,
        ];
        for kind in kinds {
            let err = AerorsyncError::new(kind, "post-commit");
            let rs = map_native_error_to_rsync(err, true);
            match rs {
                RsyncError::HardRejection(msg) => {
                    assert!(
                        msg.contains(&format!("{kind:?}")),
                        "post-commit {kind:?} message missing kind tag: {msg}"
                    );
                }
                other => panic!("post-commit {kind:?} → expected HardRejection, got {other:?}"),
            }
        }
    }

    #[test]
    fn map_pre_commit_protocol_bugs_are_hard_rejection() {
        let kinds = [
            AerorsyncErrorKind::InvalidFrame,
            AerorsyncErrorKind::IllegalStateTransition,
            AerorsyncErrorKind::PlannerRejected,
            AerorsyncErrorKind::UnexpectedMessage,
            AerorsyncErrorKind::Internal,
        ];
        for kind in kinds {
            let err = AerorsyncError::new(kind, "proto-bug");
            let rs = map_native_error_to_rsync(err, false);
            match rs {
                RsyncError::HardRejection(_) => {}
                other => panic!("pre-commit {kind:?} → expected HardRejection, got {other:?}"),
            }
        }
    }

    #[test]
    fn build_stats_handles_zero_bytes_sent_without_div_by_zero() {
        let ss = SessionStats::default();
        let stats = report_to_rsync_stats(TransferReport {
            session: ss,
            total_size: 100,
            duration_ms: 50,
            warnings: vec!["w1".into()],
            upload_proof: None,
        });
        assert_eq!(stats.bytes_sent, 0);
        assert_eq!(stats.total_size, 100);
        assert_eq!(stats.speedup, 1.0);
        assert_eq!(stats.duration_ms, 50);
        assert_eq!(stats.warnings, vec!["w1".to_string()]);
    }

    #[test]
    fn build_stats_speedup_is_total_over_the_bytes_on_the_wire() {
        let ss = SessionStats {
            bytes_sent: 5,
            bytes_received: 20,
            ..SessionStats::default()
        };
        let stats = report_to_rsync_stats(TransferReport {
            session: ss,
            total_size: 100,
            duration_ms: 200,
            warnings: Vec::new(),
            upload_proof: None,
        });
        assert!((stats.speedup - 4.0).abs() < 1e-9);
        assert_eq!(stats.bytes_sent, 5);
        assert_eq!(stats.bytes_received, 20);
    }

    /// The end of the remote command keeps its own words, and whether data had
    /// been sent goes with it: always, once the session came to its end.
    #[test]
    fn a_remote_command_that_failed_says_whether_data_was_sent() {
        use crate::aerorsync::transport::CommandOutcome;

        let mut refused = CommandOutcome::exited(23);
        refused.add_stderr(b"Permission denied (13)\n");
        let error = || AerorsyncError::remote_command_failed(&refused);
        let broke_off = |committed| TransferError::Native {
            error: error(),
            committed,
        };
        for (err, was_sent) in [
            (broke_off(false), false),
            (broke_off(true), true),
            (TransferError::Unconfirmed { error: error() }, true),
        ] {
            assert!(!err.is_transient_channel_drop());
            match to_rsync_error(err) {
                RsyncError::RemoteEnded { message, sent } => {
                    assert_eq!(
                        message,
                        "remote rsync exited with code 23: Permission denied (13)"
                    );
                    assert_eq!(sent, was_sent);
                }
                other => panic!("{other:?}"),
            }
        }
    }

    /// Every string the module hands the application, pinned whole.
    ///
    /// The module now speaks [`TransferError`] and the boundary renders
    /// it. This is the only place the rendering is described, so the
    /// assertions are on entire strings, never on substrings, and the
    /// match is exhaustive by construction: a new variant stops
    /// compiling here first.
    #[test]
    fn to_rsync_error_is_exhaustive_and_keeps_every_string() {
        match to_rsync_error(TransferError::Soft {
            detail: "soft text".into(),
        }) {
            RsyncError::TransferFailed { exit, stderr } => {
                assert_eq!(exit, -1, "the soft envelope keeps the -1 sentinel");
                assert_eq!(stderr, "soft text");
            }
            other => panic!("expected TransferFailed, got {other:?}"),
        }
        match to_rsync_error(TransferError::Hard {
            detail: "hard text".into(),
        }) {
            RsyncError::HardRejection(msg) => assert_eq!(msg, "hard text"),
            other => panic!("expected HardRejection, got {other:?}"),
        }
        match to_rsync_error(TransferError::Io(std::io::Error::from(
            std::io::ErrorKind::BrokenPipe,
        ))) {
            RsyncError::Io(io) => assert_eq!(io.kind(), std::io::ErrorKind::BrokenPipe),
            other => panic!("expected Io, got {other:?}"),
        }
        match to_rsync_error(TransferError::TooSmall {
            size: 7,
            threshold: 9,
        }) {
            RsyncError::TooSmall { size, threshold } => {
                assert_eq!((size, threshold), (7, 9));
            }
            other => panic!("expected TooSmall, got {other:?}"),
        }
        // Native, pre-commit: the fallback envelope, whole.
        match to_rsync_error(TransferError::Native {
            error: AerorsyncError::new(AerorsyncErrorKind::TransportFailure, "channel closed"),
            committed: false,
        }) {
            RsyncError::TransferFailed { exit, stderr } => {
                assert_eq!(exit, -1);
                assert_eq!(stderr, "native fallback (TransportFailure): channel closed");
            }
            other => panic!("expected TransferFailed, got {other:?}"),
        }
        // Native, post-commit: the hard rejection envelope, whole.
        match to_rsync_error(TransferError::Native {
            error: AerorsyncError::new(AerorsyncErrorKind::TransportFailure, "channel closed"),
            committed: true,
        }) {
            RsyncError::HardRejection(msg) => {
                assert_eq!(
                    msg,
                    "native hard rejection (TransportFailure): channel closed"
                );
            }
            other => panic!("expected HardRejection, got {other:?}"),
        }
        // Native, cancelled: no envelope at all.
        assert!(matches!(
            to_rsync_error(TransferError::Native {
                error: AerorsyncError::new(AerorsyncErrorKind::Cancelled, "user asked to stop"),
                committed: false,
            }),
            RsyncError::Cancelled
        ));
        // The three atomic-write branches, whole strings.
        let soft = to_rsync_error(
            crate::aerorsync::delta_transport_impl::map_write_atomic_error(
                crate::aerorsync::streaming_writer::WriteAtomicError::PostOpen {
                    stage: "write",
                    source: std::io::Error::other("disk full"),
                },
            ),
        );
        match soft {
            RsyncError::TransferFailed { exit, stderr } => {
                assert_eq!(exit, -1);
                assert_eq!(
                    stderr,
                    "native fallback: atomic write failed at write (target untouched): disk full"
                );
            }
            other => panic!("expected TransferFailed, got {other:?}"),
        }
        match to_rsync_error(
            crate::aerorsync::delta_transport_impl::map_write_atomic_error(
                crate::aerorsync::streaming_writer::WriteAtomicError::PostOpen {
                    stage: "acl",
                    source: std::io::Error::other("no acl"),
                },
            ),
        ) {
            RsyncError::HardRejection(msg) => {
                assert_eq!(msg, "atomic write failed at acl (target untouched): no acl");
            }
            other => panic!("expected HardRejection, got {other:?}"),
        }
        match to_rsync_error(
            crate::aerorsync::delta_transport_impl::map_write_atomic_error(
                crate::aerorsync::streaming_writer::WriteAtomicError::PostOpen {
                    stage: "rename",
                    source: std::io::Error::other("EXDEV"),
                },
            ),
        ) {
            RsyncError::HardRejection(msg) => {
                assert_eq!(msg, "atomic write failed at rename: EXDEV");
            }
            other => panic!("expected HardRejection, got {other:?}"),
        }
    }
}
