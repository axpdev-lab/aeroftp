//! Transport abstraction for the Strada C native rsync prototype.
//!
//! The first native subset targets remote-shell mode: a single SSH exec call
//! that opens a bidirectional byte stream. Real SSH is deliberately not wired
//! here yet. The traits live here; one mock implementation lives in `mock.rs`.

// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use async_trait::async_trait;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::aerorsync::shell_escape::shell_escape_posix;
use crate::aerorsync::types::{AerorsyncError, ProtocolVersion};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportProbe {
    pub remote_banner: String,
    pub protocol: ProtocolVersion,
    pub supports_remote_shell: bool,
}

/// Describes the remote invocation to spawn over SSH exec.
///
/// In real rsync remote-shell mode this becomes, for upload:
/// `rsync --server -logDtprze.iLsfxCIvu --stats . /workspace/upload/target.bin`
/// and for download:
/// `rsync --server --sender -logDtprze.iLsfxCIvu . /workspace/download/target.bin`
///
/// See `fixtures::UPLOAD_REMOTE_COMMAND` / `DOWNLOAD_REMOTE_COMMAND`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteExecRequest {
    pub program: String,
    pub args: Vec<String>,
    pub environment: Vec<(String, String)>,
}

impl RemoteExecRequest {
    pub fn full_command_line(&self) -> String {
        let mut parts = Vec::with_capacity(1 + self.args.len());
        parts.push(shell_escape_posix(&self.program));
        parts.extend(self.args.iter().map(|arg| shell_escape_posix(arg)));
        parts.join(" ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteCommandOutput {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Bidirectional framed byte stream returned by the transport layer.
///
/// Implementations are responsible for whatever low-level SSH channel handling
/// is needed. The prototype mock is single-threaded and in-process.
#[async_trait]
pub trait BidirectionalByteStream: Send {
    async fn write_frame(&mut self, frame: &[u8]) -> Result<(), AerorsyncError>;
    async fn read_frame(&mut self) -> Result<Vec<u8>, AerorsyncError>;
    async fn shutdown(&mut self) -> Result<(), AerorsyncError>;
}

#[async_trait]
pub trait RemoteShellTransport: Send + Sync {
    type Stream: BidirectionalByteStream + Send;

    async fn probe(&self) -> Result<TransportProbe, AerorsyncError>;

    async fn exec(&self, request: RemoteExecRequest)
        -> Result<RemoteCommandOutput, AerorsyncError>;

    async fn open_stream(&self, request: RemoteExecRequest)
        -> Result<Self::Stream, AerorsyncError>;

    async fn cancel(&self) -> Result<(), AerorsyncError>;

    /// Returns a lightweight cancel handle that callers can drive from an
    /// async `select!` without having to hold the whole transport.
    ///
    /// Default implementation returns an inert handle: a mock or a transport
    /// that has no meaningful cancellation semantics (yet) still satisfies
    /// the contract without opening a race window. Real transports override
    /// this to share their internal `AtomicBool` + wake-up mechanism.
    fn cancel_handle(&self) -> CancelHandle {
        CancelHandle::inert()
    }
}

/// A clonable cancel handle that can be awaited or polled independently of
/// the transport's owned state. It is deliberately small: one flag plus an
/// optional type-erased "wake" closure.
///
/// `requested()` is the single source of truth; the wake closure only exists
/// to unblock a sync worker stuck in a blocking read. If the closure is
/// absent, the handle behaves as a pure best-effort flag: good for mocks.
#[derive(Clone)]
pub struct CancelHandle {
    flag: Arc<AtomicBool>,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl CancelHandle {
    pub fn inert() -> Self {
        Self {
            flag: Arc::new(AtomicBool::new(false)),
            waker: None,
        }
    }

    pub fn new(flag: Arc<AtomicBool>, waker: Option<Arc<dyn Fn() + Send + Sync>>) -> Self {
        Self { flag, waker }
    }

    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        if let Some(waker) = self.waker.as_ref() {
            waker();
        }
    }

    pub fn requested(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

impl std::fmt::Debug for CancelHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelHandle")
            .field("requested", &self.requested())
            .field("has_waker", &self.waker.is_some())
            .finish()
    }
}

// =============================================================================
// S8i / A2.1: Raw byte-stream transport layer.
//
// `BidirectionalByteStream` above is length-prefixed (RSNP envelope). The
// native real-wire rsync driver needs raw bytes: framing is done by the
// `MuxHeader` layer inside the stream, not by the transport. We add a new
// trait `RawByteStream` for byte-level I/O, and a sub-trait
// `RawRemoteShellTransport: RemoteShellTransport` with an associated raw
// stream type + `open_raw_stream()`. This keeps the legacy RSNP path
// untouched; a transport may implement both traits to serve both drivers.
// =============================================================================

/// Raw, unframed bidirectional byte stream. `read_bytes(max)` returns up
/// to `max` bytes (short reads are valid and expected: SSH does not
/// guarantee a single read matches a message boundary). `write_bytes`
/// writes the whole slice. `shutdown` tears the remote end down.
#[async_trait]
pub trait RawByteStream: Send {
    async fn read_bytes(&mut self, max: usize) -> Result<Vec<u8>, AerorsyncError>;
    async fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), AerorsyncError>;
    async fn shutdown(&mut self) -> Result<(), AerorsyncError>;

    /// Wait for the remote command to end, and say how it did. Whatever it
    /// still writes is discarded, but for the end of its stderr. Returns as
    /// soon as the channel closes, and after `limit` if it stays open. The
    /// command is not told to stop: call this once it has nothing left to
    /// wait for, and before [`Self::shutdown`]. Fails only when cancelled.
    async fn wait_end(&mut self, limit: Duration) -> Result<CommandOutcome, AerorsyncError>;

    /// Keep what came on stderr so far apart from what comes later. For the
    /// moment rsync has answered: most often it is what the login shell
    /// printed on the way, which is not about the transfer. It explains an end
    /// only when nothing later does.
    async fn set_stderr_aside(&mut self);
}

/// How much of a command's stderr is kept: its end, where the reason is. What
/// was set aside makes room for what comes later.
const STDERR_KEPT_BYTES: usize = 8 * 1024;

/// How a remote command ended, as far as the server said.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandOutcome {
    /// Exit status, `None` if the server sent none.
    pub status: Option<u32>,
    /// Name of the signal that ended it.
    pub signal: Option<String>,
    stderr: Vec<u8>,
    /// What was on stderr at [`RawByteStream::set_stderr_aside`].
    early_stderr: Vec<u8>,
}

impl CommandOutcome {
    /// A command that ended with `status`.
    pub fn exited(status: u32) -> Self {
        Self {
            status: Some(status),
            ..Self::default()
        }
    }

    /// Add what the command wrote to stderr. Only the last 8 KiB are kept.
    pub fn add_stderr(&mut self, bytes: &[u8]) {
        let bytes = &bytes[bytes.len().saturating_sub(STDERR_KEPT_BYTES)..];
        let surplus = (self.stderr.len() + bytes.len()).saturating_sub(STDERR_KEPT_BYTES);
        self.stderr.drain(..surplus);
        self.stderr.extend_from_slice(bytes);
        let room = STDERR_KEPT_BYTES - self.stderr.len();
        let surplus = self.early_stderr.len().saturating_sub(room);
        self.early_stderr.drain(..surplus);
    }

    /// See [`RawByteStream::set_stderr_aside`].
    pub(crate) fn set_stderr_aside(&mut self) {
        self.early_stderr = std::mem::take(&mut self.stderr);
    }

    /// How many bytes are kept of what was set aside and of what came later.
    #[cfg(test)]
    pub(crate) fn kept_stderr(&self) -> (usize, usize) {
        (self.early_stderr.len(), self.stderr.len())
    }

    /// Whether the server said how the command ended.
    pub fn is_known(&self) -> bool {
        self.status.is_some() || self.signal.is_some()
    }

    /// Whether the server said that the command failed.
    pub fn failed(&self) -> bool {
        self.signal.is_some() || self.status.is_some_and(|status| status != 0)
    }

    /// The end of stderr on one line, without what was set aside. The server
    /// chose this text: control characters are left out.
    pub fn stderr_text(&self) -> String {
        printable(&String::from_utf8_lossy(&self.stderr))
    }

    /// How the command ended, in words, with what it wrote to stderr. What was
    /// set aside is told only when nothing came after it.
    pub fn describe(&self) -> String {
        let end = match (&self.signal, self.status) {
            (Some(signal), _) => format!("was ended by signal {}", printable(signal)),
            (None, Some(status)) => format!("exited with code {status}"),
            (None, None) => "ended without an exit status".to_string(),
        };
        let early = printable(&String::from_utf8_lossy(&self.early_stderr));
        match self.stderr_text() {
            text if !text.is_empty() => format!("remote rsync {end}: {text}"),
            _ if early.is_empty() => format!("remote rsync {end}"),
            _ => format!("remote rsync {end} (the server wrote before rsync answered: {early})"),
        }
    }
}

fn printable(text: &str) -> String {
    text.lines()
        .map(|line| line.chars().filter(|c| !c.is_control()).collect::<String>())
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>()
        .join("; ")
}

/// Transport that can open a raw byte-stream session in addition to the
/// RSNP-framed one. Implemented by `MockRemoteShellTransport` (A2.1) and
/// `SshRemoteShellTransport` (A2.1 step 7). The legacy `driver.rs` path
/// only needs `RemoteShellTransport`: it never calls `open_raw_stream`.
#[async_trait]
pub trait RawRemoteShellTransport: RemoteShellTransport {
    type RawStream: RawByteStream + Send;

    async fn open_raw_stream(
        &self,
        request: RemoteExecRequest,
    ) -> Result<Self::RawStream, AerorsyncError>;

    /// `(host, port, user)` of the peer, the key under which the driver
    /// remembers which rsync dialect an endpoint speaks. The user is part
    /// of the key because two accounts on one host can reach different
    /// rsync binaries (a `ForceCommand`, a per-user `PATH`). `None` for a
    /// transport without a network peer (the local transport), which then
    /// opens every session with the default argv.
    fn endpoint(&self) -> Option<(String, u16, String)> {
        None
    }
}
