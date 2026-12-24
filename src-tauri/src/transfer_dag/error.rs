// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Typed transfer errors for the DAG executor and AIMD controller.
//!
//! DAG-P0-03 replaces `NodeOutcome::Failed(String)` with
//! [`TransferError`] so retryability, congestion class, cancel, and
//! `Retry-After` are machine-safe fields rather than substrings of a
//! presentation message. Substring classification lives only at the
//! adapter boundary ([`TransferError::from_provider`] /
//! [`TransferError::from_message`]); the controller matches on
//! [`TransferErrorKind`] alone.

use std::fmt;
use std::time::Duration;

use super::adaptive::parse_embedded_retry_after;
use crate::providers::ProviderError;

/// Machine-safe class of a transfer-node failure.
///
/// The AIMD controller maps only the congestion subset of these kinds to
/// [`super::adaptive::CongestionEvent`]; auth/not-found/cancel never shrink
/// concurrency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransferErrorKind {
    /// HTTP 429 / explicit rate limit.
    RateLimited,
    /// HTTP 503 / service unavailable under load.
    ServiceUnavailable,
    /// Request or operation timed out (includes gateway timeout).
    Timeout,
    /// Server refused for too many connections (e.g. FTP 421).
    MaxConnections,
    /// Connection reset / dropped mid-flight.
    ConnectionReset,
    /// Other network / transport failure (not congestion by itself).
    Network,
    /// Authentication / credential failure.
    Auth,
    /// The session owner changed; stop the job without retry or fallback.
    TargetChanged,
    /// Path or object not found.
    NotFound,
    /// Permission / ACL denial.
    PermissionDenied,
    /// Quota or hard storage limit.
    QuotaExceeded,
    /// This file exceeds the destination's per-file size limit (HTTP 413, a
    /// plan cap). Never retried, never congestion, and not about the account.
    FileTooLarge,
    /// User or graph cancel.
    Cancelled,
    /// Local disk / IO failure.
    LocalIo,
    /// Remote / server failure that is not a congestion signal.
    RemoteIo,
    /// Provider session not connected.
    NotConnected,
    /// Resource lease could not be acquired.
    ResourceAcquire,
    /// Unclassified failure.
    Unknown,
    /// Finish was sent and the answer does not say whether the file is
    /// stored. Never retried and never cancelled: either could write or
    /// remove the file a second time.
    SessionUnconfirmed,
}

/// Scope at which the failure is meaningful for policy (retry, abort, AIMD).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FailureScope {
    /// One multipart / range part.
    Part,
    /// One file transfer.
    File,
    /// Endpoint / session.
    Endpoint,
    /// Whole graph / job.
    #[default]
    Job,
}

/// How (or whether) a caller should retry after this error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RetryDirective {
    /// Deterministic failure; never retry the same work.
    Never,
    /// Safe to retry immediately (idempotent, transient blip).
    Immediate,
    /// Use the engine default backoff.
    #[default]
    BackoffDefault,
    /// Wait until [`TransferError::retry_after`] (or default if absent).
    AfterHint,
}

/// Typed failure carried by [`super::executor::NodeOutcome::Failed`].
///
/// `message` is presentation-only (logs, GUI, CLI). Controllers must not
/// parse it: use `kind`, `retry`, `retry_after`, and `idempotent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferError {
    pub kind: TransferErrorKind,
    pub scope: FailureScope,
    pub retry: RetryDirective,
    pub retry_after: Option<Duration>,
    pub idempotent: bool,
    pub provider_code: Option<String>,
    pub message: String,
}

impl TransferError {
    /// Build an error with the given kind and presentation message.
    pub fn new(kind: TransferErrorKind, message: impl Into<String>) -> Self {
        let retry = default_retry_for(kind);
        Self {
            kind,
            scope: FailureScope::Job,
            retry,
            retry_after: None,
            idempotent: default_idempotent_for(kind),
            provider_code: None,
            message: message.into(),
        }
    }

    /// User/graph cancel with the stable presentation string used by the
    /// single-file and range paths.
    pub fn cancelled() -> Self {
        Self::new(TransferErrorKind::Cancelled, "Transfer cancelled by user")
    }

    /// Per-node (or graph) deadline exceeded. Distinct from
    /// [`Self::cancelled`]: external cancel never surfaces as Timeout.
    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(TransferErrorKind::Timeout, message)
    }

    /// Resource-manager acquire failure (node never entered its action).
    pub fn resource_acquire(message: impl Into<String>) -> Self {
        Self::new(TransferErrorKind::ResourceAcquire, message)
    }

    /// Attach a failure scope when the node context makes it certain
    /// (e.g. multipart part or single-file transfer core).
    pub fn with_scope(mut self, scope: FailureScope) -> Self {
        self.scope = scope;
        self
    }

    /// Synthetic / structural failure with only a presentation string.
    ///
    /// Classifies congestion keywords once at this boundary so the controller
    /// can stay substring-free. Never a cancellation (U12): its callers pass
    /// text that can hold a provider's words or a remote name (`Failed to
    /// change directory to /cancelled: ...`), and a cancellation is the typed
    /// one ([`Self::cancelled`], `ProviderError::Cancelled`) or the run's own
    /// token, which every caller checks first. Prefer [`Self::from_provider`]
    /// when a [`ProviderError`] is available.
    pub fn from_message(message: impl Into<String>) -> Self {
        let message = message.into();
        let retry_after = parse_embedded_retry_after(&message);
        let kind = classify_raw_message(&message);
        let mut err = Self::new(kind, message);
        err.retry_after = retry_after;
        if retry_after.is_some() && matches!(kind, TransferErrorKind::RateLimited) {
            err.retry = RetryDirective::AfterHint;
        }
        err
    }

    /// [`Self::from_message`] for text that may hold a server's: the same
    /// classes and Retry-After, but never `TargetChanged` (the owner-change
    /// marker in such text proves nothing).
    pub fn from_untrusted_text(message: impl Into<String>) -> Self {
        let message = message.into();
        let retry_after = parse_embedded_retry_after(&message);
        let kind = classify_provider_text(&message);
        let mut err = Self::new(kind, message);
        err.retry_after = retry_after;
        if retry_after.is_some() && matches!(kind, TransferErrorKind::RateLimited) {
            err.retry = RetryDirective::AfterHint;
        }
        err
    }

    /// Adapter: map a provider error into a typed transfer error.
    ///
    /// Known [`ProviderError`] variants map by discriminant. String-bearing
    /// variants (e.g. `TransferFailed`, `ServerError`) are classified once
    /// here, including extraction of an embedded `Retry-After` marker, so the
    /// executor/AIMD path never re-parses text. Their text never classifies
    /// as `TargetChanged`: only the typed variant does.
    pub fn from_provider(err: &ProviderError) -> Self {
        let message = err.to_string();
        let retry_after = parse_embedded_retry_after(&message);

        let kind = match err {
            ProviderError::TargetChanged => TransferErrorKind::TargetChanged,
            // The status alone is classified (`during` names our path). A 421
            // is the FTP connection limit: the envelope's `421:` is not the
            // `421 ` the text classifier looks for, so it is mapped here.
            ProviderError::FtpRefused { code: 421, .. } => TransferErrorKind::MaxConnections,
            ProviderError::FtpRefused { code, .. } => {
                classify_text_body(&format!("FTP status {code}: command rejected"))
            }
            ProviderError::Timeout => TransferErrorKind::Timeout,
            ProviderError::Cancelled => TransferErrorKind::Cancelled,
            ProviderError::NotConnected => TransferErrorKind::NotConnected,
            // A changed authorization (an SFTP pin) is never retried on this
            // session: like a refused login, it waits for a reconnect. A
            // poisoned GitHub session is the typed `TargetChanged` above,
            // never retried either (`default_retry_for`).
            ProviderError::AuthenticationFailed(_) | ProviderError::HostKeyRejected(_) => {
                TransferErrorKind::Auth
            }
            ProviderError::NotFound(_) => TransferErrorKind::NotFound,
            ProviderError::PermissionDenied(_) => TransferErrorKind::PermissionDenied,
            ProviderError::FileTooLarge(_) => TransferErrorKind::FileTooLarge,
            ProviderError::QuotaExceeded(_) => TransferErrorKind::QuotaExceeded,
            ProviderError::RestrictedChar { .. } => TransferErrorKind::PermissionDenied,
            ProviderError::ReadOnly(_) => TransferErrorKind::PermissionDenied,
            ProviderError::InvalidPath(_) | ProviderError::InvalidConfig(_) => {
                TransferErrorKind::NotFound
            }
            ProviderError::AlreadyExists(_) | ProviderError::DirectoryNotEmpty(_) => {
                TransferErrorKind::RemoteIo
            }
            ProviderError::NotSupported(_) => TransferErrorKind::RemoteIo,
            ProviderError::ParseError(_) => TransferErrorKind::RemoteIo,
            // The destination already changed: never retried, whatever its
            // text says (it names the cause of the object that failed).
            ProviderError::PartialCopy(_) => TransferErrorKind::RemoteIo,
            // Its text quotes the server too, and never makes it retryable.
            ProviderError::CopyRefused(_) => TransferErrorKind::RemoteIo,
            ProviderError::IoError(_) => TransferErrorKind::LocalIo,
            ProviderError::ConnectionLost(_) => TransferErrorKind::ConnectionReset,
            ProviderError::NetworkError(s) => classify_network_message(s),
            // The text of these variants can be a server's answer. Only the
            // typed `ProviderError::TargetChanged` above names an owner
            // change: the marker inside a string never does.
            ProviderError::TransferFailed(s)
                if s.starts_with(crate::providers::APPLIED_UNCONFIRMED) =>
            {
                TransferErrorKind::SessionUnconfirmed
            }
            ProviderError::ConnectionFailed(s)
            | ProviderError::ServerError(s)
            | ProviderError::TransferFailed(s)
            | ProviderError::ParallelRefused(s)
            | ProviderError::PinRefused(s)
            | ProviderError::Other(s)
            | ProviderError::Unknown(s) => classify_provider_text(s),
        };

        let mut te = Self::new(kind, message);
        te.retry_after = retry_after;
        if retry_after.is_some()
            && matches!(
                kind,
                TransferErrorKind::RateLimited | TransferErrorKind::ServiceUnavailable
            )
        {
            te.retry = RetryDirective::AfterHint;
        }
        // A partial copy already changed the destination: running it again
        // is never safe, whatever a retry hint in its text says.
        if matches!(err, ProviderError::PartialCopy(_)) {
            te.retry = RetryDirective::Never;
            te.idempotent = false;
        }
        // Nothing was written, but the server refuses the same request again.
        if matches!(err, ProviderError::CopyRefused(_)) {
            te.retry = RetryDirective::Never;
        }
        te
    }

    /// Whether this failure is in the AIMD congestion trigger set (D2).
    pub fn is_congestion(&self) -> bool {
        matches!(
            self.kind,
            TransferErrorKind::RateLimited
                | TransferErrorKind::ServiceUnavailable
                | TransferErrorKind::Timeout
                | TransferErrorKind::MaxConnections
                | TransferErrorKind::ConnectionReset
        )
    }
}

impl fmt::Display for TransferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TransferError {}

impl From<ProviderError> for TransferError {
    fn from(err: ProviderError) -> Self {
        Self::from_provider(&err)
    }
}

fn default_retry_for(kind: TransferErrorKind) -> RetryDirective {
    match kind {
        TransferErrorKind::Cancelled
        | TransferErrorKind::Auth
        | TransferErrorKind::TargetChanged
        | TransferErrorKind::NotFound
        | TransferErrorKind::PermissionDenied
        | TransferErrorKind::QuotaExceeded
        | TransferErrorKind::FileTooLarge
        | TransferErrorKind::ResourceAcquire
        | TransferErrorKind::SessionUnconfirmed => RetryDirective::Never,
        TransferErrorKind::RateLimited | TransferErrorKind::ServiceUnavailable => {
            RetryDirective::AfterHint
        }
        TransferErrorKind::Timeout
        | TransferErrorKind::MaxConnections
        | TransferErrorKind::ConnectionReset
        | TransferErrorKind::Network
        | TransferErrorKind::LocalIo
        | TransferErrorKind::RemoteIo
        | TransferErrorKind::NotConnected
        | TransferErrorKind::Unknown => RetryDirective::BackoffDefault,
    }
}

fn default_idempotent_for(kind: TransferErrorKind) -> bool {
    !matches!(
        kind,
        TransferErrorKind::Auth
            | TransferErrorKind::TargetChanged
            | TransferErrorKind::PermissionDenied
            | TransferErrorKind::QuotaExceeded
            | TransferErrorKind::FileTooLarge
            | TransferErrorKind::NotFound
            | TransferErrorKind::Cancelled
            | TransferErrorKind::SessionUnconfirmed
    )
}

/// Does this message say the operation was cancelled?
///
/// No production path asks it any more (U12): a message can hold a remote
/// name or a provider's words, so a cancellation is the typed one or the
/// run's token. The tests keep it to check what a stopped command prints.
///
/// Five readers asked this with THREE different needles, and the answer to the
/// same message depended on which layer was asking. `transfer_multipart` used
/// bare `cancel`; the FTP and provider executors used `cancelled`, except for
/// one site four lines from its twin that used `cancelled by user`; this file
/// and `provider_commands` used `cancelled by user`. A provider error phrased
/// "request cancelled" was therefore a cancellation to two layers and an
/// ordinary failure to the other two, and cleanup and event emission followed
/// different answers to one question.
///
/// `cancelled` is the level both extremes were wrong about, and consolidating
/// moves two sites in each direction rather than widening everything to the
/// loosest. Bare `cancel` also matched "failed to cancel" and "cancellation
/// refused", which are the opposite of a cancellation; `cancelled by user`
/// missed every cancellation the user did not personally cause, which includes
/// a parent task cancelling its children.
///
/// The American spelling is here because none of the five had it, and nothing
/// guarantees that every library and provider in the dependency tree spells it
/// the way this codebase does.
pub fn message_names_a_cancellation(message: &str) -> bool {
    let lowered = message.to_ascii_lowercase();
    // A NEGATED cancellation is not a cancellation, and substring matching says
    // it is. "could not be cancelled" and "the request was not canceled" both
    // contain the word, and reading them as a cancellation suppresses the
    // retries and reports an ordinary failure as something the user asked for.
    //
    // The earlier reasoning stopped one form short. Choosing `cancelled` over a
    // bare `cancel` was done precisely to exclude "failed to cancel", and it
    // does; what it does not exclude is the PASSIVE negation, where the word
    // keeps its participle form and the negation sits in front of it.
    //
    // CONTRACTIONS ARE EXPANDED FIRST, and that is the fix rather than a tidy-up.
    // The list below was written by enumerating phrases, and enumeration is what
    // it exists to correct: "couldn't be canceled" and "wasn't cancelled" are the
    // same negations with an apostrophe, and a list of spellings will always be
    // one spelling short. The same mistake was avoided two functions away, where
    // underscores are normalised rather than spelled out, and made again here.
    //
    // BOTH apostrophes are handled. A message composed in a user interface
    // carries U+2019, the typographic one, and a message from an operating
    // system or a protocol carries U+0027; the two are different characters and
    // matching one of them is the same defect one layer down.
    let lowered = lowered
        .replace('\u{2019}', "'")
        .replace("couldn't", "could not")
        .replace("wasn't", "was not")
        .replace("weren't", "were not")
        .replace("isn't", "is not")
        .replace("didn't", "did not")
        .replace("won't", "will not")
        .replace("can't", "cannot");
    const NEGATIONS: &[&str] = &[
        "not cancelled",
        "not canceled",
        "never cancelled",
        "never canceled",
        "cannot be cancelled",
        "cannot be canceled",
        "could not be cancelled",
        "could not be canceled",
        "unable to cancel",
        "failed to cancel",
        "will not cancel",
        "did not cancel",
        "is not cancelled",
        "is not canceled",
        "was not cancelled",
        "was not canceled",
    ];
    if NEGATIONS.iter().any(|n| lowered.contains(n)) {
        return false;
    }
    lowered.contains("cancelled") || lowered.contains("canceled")
}

/// Classify a free-form error string once at the adapter boundary.
///
/// This is the only place that may inspect message text for transfer-DAG
/// scheduling decisions. The controller must use [`TransferErrorKind`].
///
/// The claim above is about SCHEDULING and it holds; it was never a claim that
/// no other file reads message text, and four of them read it for cancellation
/// alone. They now ask [`message_names_a_cancellation`], which lives here so
/// that the sentence is true of the vocabulary as well as of the scheduling.
fn classify_raw_message(raw: &str) -> TransferErrorKind {
    // The same cut as `classification_text`. These earlier needles run before
    // that function, so a name parked after the marker must already be gone
    // here: `503` or `cancelled` in a file name is not that failure.
    let raw = crate::providers::types::without_unclassified_items(raw);

    if raw.trim_start().starts_with("CONNECTION_CHANGED: ") {
        return TransferErrorKind::TargetChanged;
    }
    // Text decides nothing about a cancellation (U12).
    classify_text_body(raw)
}

/// Classify the text carried by a string-bearing [`ProviderError`]. Unlike
/// [`classify_raw_message`] it never answers `TargetChanged`: the text may
/// repeat what a server sent, and the owner-change marker in it proves nothing.
///
/// Nor `Cancelled`: a cancellation is the typed `ProviderError::Cancelled` or
/// the run's own token, never a server's sentence that says "cancelled".
fn classify_provider_text(raw: &str) -> TransferErrorKind {
    // Text decides nothing about a cancellation (only the typed one does),
    // and does not hide the rest either: `HTTP 403: Transfer cancelled` is a
    // refusal, classified as one (T12).
    classify_text_body(crate::providers::types::without_unclassified_items(raw))
}

/// The taxonomy shared by both entry points, on text already cut at the
/// unclassified-item marker: everything but a cancellation.
fn classify_text_body(raw: &str) -> TransferErrorKind {
    let lower = raw.to_lowercase();

    if lower.contains("503") || lower.contains("service unavailable") {
        return TransferErrorKind::ServiceUnavailable;
    }
    if lower.contains("too many connections")
        || lower.contains("max connections")
        || lower.contains("maximum number of connections")
        || lower.contains("421 ")
    {
        return TransferErrorKind::MaxConnections;
    }

    // Reuse the shared sync classifier for the bulk of the taxonomy, then
    // refine the Network bucket into connection-reset when applicable.
    let info = crate::sync::classify_sync_error(raw, None);
    match info.kind {
        crate::sync::SyncErrorKind::RateLimit => TransferErrorKind::RateLimited,
        crate::sync::SyncErrorKind::Timeout => TransferErrorKind::Timeout,
        crate::sync::SyncErrorKind::Auth => TransferErrorKind::Auth,
        crate::sync::SyncErrorKind::PathNotFound => TransferErrorKind::NotFound,
        crate::sync::SyncErrorKind::PermissionDenied => TransferErrorKind::PermissionDenied,
        crate::sync::SyncErrorKind::QuotaExceeded => TransferErrorKind::QuotaExceeded,
        crate::sync::SyncErrorKind::FileTooLarge => TransferErrorKind::FileTooLarge,
        crate::sync::SyncErrorKind::FileLocked => TransferErrorKind::RemoteIo,
        crate::sync::SyncErrorKind::DiskError => TransferErrorKind::LocalIo,
        crate::sync::SyncErrorKind::Network => classify_network_message(raw),
        crate::sync::SyncErrorKind::Unknown => TransferErrorKind::Unknown,
    }
}

fn classify_network_message(raw: &str) -> TransferErrorKind {
    let lower = raw.to_lowercase();
    if lower.contains("reset") {
        TransferErrorKind::ConnectionReset
    } else {
        TransferErrorKind::Network
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn owner_change_marker_in_a_filename_never_overrides_a_typed_error() {
        use super::*;
        for error in [
            ProviderError::NotFound("/remote/CONNECTION_CHANGED.txt".into()),
            ProviderError::ServerError("remote note CONNECTION_CHANGED.txt".into()),
            ProviderError::ServerError("CONNECTION_CHANGED: server supplied text".into()),
            ProviderError::Other("CONNECTION_CHANGED: server supplied text".into()),
            ProviderError::Unknown("  CONNECTION_CHANGED: server supplied text".into()),
            ProviderError::TransferFailed("CONNECTION_CHANGED: server supplied text".into()),
            ProviderError::ConnectionFailed("CONNECTION_CHANGED: server supplied text".into()),
            ProviderError::ParallelRefused("CONNECTION_CHANGED: server supplied text".into()),
            ProviderError::PinRefused("CONNECTION_CHANGED: server supplied text".into()),
            ProviderError::NetworkError("CONNECTION_CHANGED: server supplied text".into()),
        ] {
            assert_ne!(
                TransferError::from_provider(&error).kind,
                TransferErrorKind::TargetChanged
            );
        }
        assert_eq!(
            TransferError::from_provider(&ProviderError::TargetChanged).kind,
            TransferErrorKind::TargetChanged
        );
        assert_eq!(
            TransferError::from_message(ProviderError::TargetChanged.to_string()).kind,
            TransferErrorKind::TargetChanged
        );
        assert_ne!(
            TransferError::from_message("/remote/CONNECTION_CHANGED.txt").kind,
            TransferErrorKind::TargetChanged
        );
    }

    /// A negated cancellation is not a cancellation.
    ///
    /// Substring matching says it is: "could not be cancelled" contains the
    /// word. Read as a cancellation it suppresses the retries and reports an
    /// ordinary failure as something the user asked for, which is a wrong
    /// answer in the direction that also hides itself, because a transfer the
    /// user believes they stopped is not investigated.
    ///
    /// The earlier reasoning stopped one form short. Choosing `cancelled` over
    /// bare `cancel` excluded "failed to cancel" and does; it did not exclude
    /// the passive negation, where the participle survives and the negation
    /// sits in front of it.
    #[test]
    fn a_negated_cancellation_is_not_a_cancellation() {
        for message in [
            "the transfer could not be cancelled",
            "the request was not canceled",
            "cannot be cancelled once committed",
            "unable to cancel the running job",
            "failed to cancel: server refused",
            // The CONTRACTED forms. The list of negations was written by
            // enumerating phrases, so it was one apostrophe short of complete,
            // which is what enumeration always is.
            "the request couldn't be canceled",
            "the request wasn't cancelled",
            "it can't be cancelled at this stage",
            "the job didn't cancel",
            // And with the TYPOGRAPHIC apostrophe, which is what a message
            // composed in a user interface actually carries.
            "the request couldn\u{2019}t be canceled",
            "the request wasn\u{2019}t cancelled",
        ] {
            assert!(
                !super::message_names_a_cancellation(message),
                "{message:?} was read as a cancellation because it contains the word"
            );
        }

        // The real thing still reads as the real thing, in both spellings.
        for message in [
            "Transfer cancelled by user",
            "request cancelled",
            "operation canceled",
        ] {
            assert!(super::message_names_a_cancellation(message), "{message:?}");
        }
    }
    use super::*;
    use crate::transfer_dag::adaptive::embed_retry_after_marker;

    /// CodeRabbit on #1752: a partial copy is never retried nor replayed,
    /// even when its text carries a retry hint; ordinary remote errors keep
    /// their defaults.
    #[test]
    fn a_partial_copy_is_never_retried_nor_idempotent() {
        let text = format!(
            "503 Service Unavailable, try again later {}",
            embed_retry_after_marker(5)
        );
        let partial = TransferError::from_provider(&ProviderError::PartialCopy(text.clone()));
        assert_eq!(partial.kind, TransferErrorKind::RemoteIo);
        assert_eq!(partial.retry, RetryDirective::Never);
        assert!(!partial.idempotent);
        let refused = TransferError::from_provider(&ProviderError::CopyRefused(text.clone()));
        assert_eq!(refused.kind, TransferErrorKind::RemoteIo);
        assert_eq!(refused.retry, RetryDirective::Never);
        let ordinary = TransferError::from_provider(&ProviderError::ParseError("bad xml".into()));
        assert_eq!(ordinary.kind, TransferErrorKind::RemoteIo);
        assert_eq!(ordinary.retry, RetryDirective::BackoffDefault);
        assert!(ordinary.idempotent);
    }

    #[test]
    fn from_provider_maps_variants_without_substring() {
        assert_eq!(
            TransferError::from_provider(&ProviderError::Timeout).kind,
            TransferErrorKind::Timeout
        );
        assert_eq!(
            TransferError::from_provider(&ProviderError::Cancelled).kind,
            TransferErrorKind::Cancelled
        );
        assert_eq!(
            TransferError::from_provider(&ProviderError::AuthenticationFailed("x".into())).kind,
            TransferErrorKind::Auth
        );
        assert_eq!(
            TransferError::from_provider(&ProviderError::NotFound("/a".into())).kind,
            TransferErrorKind::NotFound
        );
        assert_eq!(
            TransferError::from_provider(&ProviderError::NotConnected).kind,
            TransferErrorKind::NotConnected
        );
    }

    #[test]
    fn a_typed_ftp_421_is_the_connection_limit_whatever_it_was_doing() {
        // `during` is our own words and here it names other classes: the
        // status alone decides.
        let pe = ProviderError::FtpRefused {
            code: 421,
            during: " (while uploading /503 service unavailable/429/timed out)".into(),
        };
        assert_eq!(
            TransferError::from_provider(&pe).kind,
            TransferErrorKind::MaxConnections
        );
        // Every other status keeps the text classification.
        let pe = ProviderError::FtpRefused {
            code: 530,
            during: " (while uploading /421 too many connections)".into(),
        };
        assert_eq!(
            TransferError::from_provider(&pe).kind,
            TransferErrorKind::Auth
        );
    }

    #[test]
    fn from_provider_extracts_retry_after_marker() {
        let marker = embed_retry_after_marker(45);
        let pe = ProviderError::TransferFailed(format!("HTTP 429 Too Many Requests{marker}"));
        let te = TransferError::from_provider(&pe);
        assert_eq!(te.kind, TransferErrorKind::RateLimited);
        assert_eq!(te.retry_after, Some(Duration::from_secs(45)));
        assert_eq!(te.retry, RetryDirective::AfterHint);
    }

    #[test]
    fn from_message_classifies_congestion_set() {
        assert_eq!(
            TransferError::from_message("HTTP 429 Too Many Requests").kind,
            TransferErrorKind::RateLimited
        );
        assert_eq!(
            TransferError::from_message("503 Service Unavailable").kind,
            TransferErrorKind::ServiceUnavailable
        );
        assert_eq!(
            TransferError::from_message("operation timed out after 30s").kind,
            TransferErrorKind::Timeout
        );
        assert_eq!(
            TransferError::from_message("421 too many connections from your IP").kind,
            TransferErrorKind::MaxConnections
        );
        assert_eq!(
            TransferError::from_message("connection reset by peer").kind,
            TransferErrorKind::ConnectionReset
        );
        assert_eq!(
            TransferError::from_message("504 Gateway Timeout").kind,
            TransferErrorKind::Timeout
        );
        assert_eq!(
            TransferError::from_message("500 Internal Server Error").kind,
            TransferErrorKind::Unknown
        );
        assert_eq!(
            TransferError::from_message("404 not found").kind,
            TransferErrorKind::NotFound
        );
        // U12: a cancellation is never read from text, not even our own.
        assert_eq!(
            TransferError::from_message("Transfer cancelled by user").kind,
            TransferErrorKind::Unknown
        );
    }

    /// U12: every text entry point to the transfer taxonomy, not one of them
    /// reading a cancellation: a remote name that says `cancelled` stays the
    /// failure it is (here a 550, not found), retried or not as that failure.
    #[test]
    fn no_text_entry_point_reads_a_cancellation() {
        let named = "Failed to change directory to /cancelled: FTP status 550: command rejected";
        for kind in [
            TransferError::from_message(named).kind,
            TransferError::from_untrusted_text(named).kind,
        ] {
            assert_ne!(kind, TransferErrorKind::Cancelled, "{named}");
        }
        use crate::transfer_domain::{TransferFailure, TransferFailureKind};
        for failure in [
            TransferFailure::from_raw_message(named),
            crate::transfer_multipart::transfer_failure_from_message(named, None),
            TransferFailure::from_raw_message("Transfer cancelled by user"),
        ] {
            assert_ne!(failure.kind, TransferFailureKind::Cancelled, "{failure:?}");
        }
        // The typed cancellation is.
        assert_eq!(
            TransferError::cancelled().kind,
            TransferErrorKind::Cancelled
        );
        assert_eq!(
            TransferError::from_provider(&ProviderError::Cancelled).kind,
            TransferErrorKind::Cancelled
        );
    }

    /// T12: a provider's text that mentions a cancellation is classified by
    /// the rest of it: the refusal stays a refusal, not retried; a text that
    /// only says "cancelled" is Unknown, never a cancellation.
    #[test]
    fn a_cancellation_word_in_provider_text_hides_nothing() {
        let refused = TransferError::from_provider(&ProviderError::ServerError(
            "HTTP 403: Transfer cancelled".into(),
        ));
        assert_eq!(refused.kind, TransferErrorKind::PermissionDenied);
        assert_eq!(refused.retry, RetryDirective::Never);
        let busy = TransferError::from_provider(&ProviderError::ServerError(
            "503 Service Unavailable: upload cancelled".into(),
        ));
        assert_eq!(busy.kind, TransferErrorKind::ServiceUnavailable);
        assert_ne!(busy.retry, RetryDirective::Never);
        let only = TransferError::from_untrusted_text("Transfer cancelled by user");
        assert_eq!(only.kind, TransferErrorKind::Unknown);
    }

    #[test]
    fn cancelled_helper_is_stable() {
        let e = TransferError::cancelled();
        assert_eq!(e.kind, TransferErrorKind::Cancelled);
        assert_eq!(e.message, "Transfer cancelled by user");
        assert_eq!(e.retry, RetryDirective::Never);
        assert!(!e.is_congestion());
    }

    #[test]
    fn timeout_helper_is_distinct_from_cancel() {
        let e = TransferError::timeout("node exceeded deadline");
        assert_eq!(e.kind, TransferErrorKind::Timeout);
        assert_ne!(e.kind, TransferErrorKind::Cancelled);
        assert!(e.is_congestion());
        assert_eq!(e.with_scope(FailureScope::Part).scope, FailureScope::Part);
    }
}
