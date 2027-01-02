//! Live SSH transport for the Strada C prototype.
//!
//! This transport is dev-only and intentionally separate from the production
//! russh-based path. It establishes its own SSH connection using `ssh2`, opens
//! a remote exec channel, and exchanges length-prefixed RSNP frames over stdio.
//!
//! Sinergia 7 hardening:
//! - deadline-aware worker loop (observes cancel even with no command in
//!   flight, honours per-op I/O timeout set on the underlying TCP socket)
//! - forced termination: `cancel()` shuts the TCP stream down, which
//!   unblocks any read stuck inside libssh2
//! - host key policy: `AcceptAny` (dev-only) or `PinnedFingerprintSha256`
//!   (tool-friendly, computed from the raw host key bytes, never a fallback)
//! - structured cancel: `CancelHandle` is shared between transport + stream,
//!   early-checked before I/O round-trips so cancellation surfaces as a
//!   typed `Cancelled` error instead of a transport failure.

// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use async_trait::async_trait;
use secrecy::SecretString;
use sha2::{Digest, Sha256};
use ssh2::{MethodType, Session};
use std::io::Read;
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

use std::io::Write;

use crate::aerorsync::frame_io::{read_length_prefixed_frame, write_length_prefixed_frame};
use crate::aerorsync::transport::{
    BidirectionalByteStream, CancelHandle, CommandOutcome, RawByteStream, RawRemoteShellTransport,
    RemoteCommandOutput, RemoteExecRequest, RemoteShellTransport, TransportProbe,
};
use crate::aerorsync::types::{AerorsyncError, AerorsyncErrorKind, ProtocolVersion};

/// SSH host key verification policy.
///
/// `AcceptAny` is the old dev-only behaviour and is still available for
/// harness bootstrapping where the fingerprint has not been captured yet.
/// `PinnedFingerprintSha256` refuses to open the session when the remote's
/// SHA-256 host key fingerprint (hex, lowercase, colon-free) does not match.
/// There is deliberately no TOFU-on-disk variant in this first cut: known
/// hosts handling has too many edge cases (hashed hostnames, multiple
/// algorithms, revocation) to ship in the same Sinergia as the cancel/timeout
/// work. We add it later, once we actually have a concrete non-fixture
/// target to pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SshHostKeyPolicy {
    AcceptAny,
    PinnedFingerprintSha256 { sha256_hex: String },
}

/// Canonical host-key algorithm preference list, shared between the libssh2
/// leg (`ssh_transport.rs`) and the russh leg (`russh_session_transport.rs`).
///
/// Why this exists (Z.1.4 host-key asymmetry fix, 2026-05-12): pinning the
/// SHA-256 fingerprint of *the host key the server selected at handshake*
/// only works if both SSH libraries negotiate the same algorithm. ssh2 (the
/// classic SFTP leg) and russh (the native probe leg) had different default
/// preferences, so a server exposing both `ssh-ed25519` and `rsa-sha2-512`
/// would yield two different fingerprints depending on which library opened
/// the channel - fingerprint pinning rejected the second one. Enforcing the
/// same priority order on both legs makes the selection deterministic and
/// the fingerprint pinnable across reconnects.
///
/// Order rationale: Ed25519 first (smallest, fastest, modern), then ECDSA
/// (widely supported), then RSA SHA-2 variants. Legacy `ssh-rsa` with SHA-1
/// is deliberately omitted.
pub const AERORSYNC_HOST_KEY_ALGS: &str =
    "ssh-ed25519,ecdsa-sha2-nistp256,ecdsa-sha2-nistp384,ecdsa-sha2-nistp521,rsa-sha2-512,rsa-sha2-256";

impl SshHostKeyPolicy {
    pub fn pinned_hex(hex: impl Into<String>) -> Self {
        Self::PinnedFingerprintSha256 {
            sha256_hex: hex.into().to_ascii_lowercase(),
        }
    }
}

/// A private key held in memory, set when the caller already authenticated a
/// session with it and wants this transport to sign with that same object,
/// together with the SHA-256 fingerprint of the public key that login used.
/// The key is never written to disk. `Debug` prints the login fingerprint
/// and nothing else.
#[derive(Clone)]
pub struct PinnedPrivateKey {
    key: Arc<russh::keys::PrivateKey>,
    login_sha256: String,
}

impl PinnedPrivateKey {
    /// `login_sha256` is the fingerprint the session recorded when it logged
    /// in, in OpenSSH's `SHA256:` form. An empty one never matches.
    pub fn new(key: Arc<russh::keys::PrivateKey>, login_sha256: String) -> Self {
        Self { key, login_sha256 }
    }

    /// SHA-256 fingerprint of a key's public half, in OpenSSH's `SHA256:` form.
    pub fn fingerprint_of(key: &russh::keys::PrivateKey) -> String {
        key.public_key()
            .fingerprint(russh::keys::HashAlg::Sha256)
            .to_string()
    }

    /// SHA-256 fingerprint of the held key's public half.
    pub fn public_fingerprint(&self) -> String {
        Self::fingerprint_of(&self.key)
    }

    /// The fingerprint recorded at login.
    pub fn login_fingerprint(&self) -> &str {
        &self.login_sha256
    }

    /// The held key object, without the login check. For assertions only;
    /// signing goes through [`PinnedPrivateKey::verified_key`].
    pub fn key(&self) -> &Arc<russh::keys::PrivateKey> {
        &self.key
    }

    /// The key to offer, once its public fingerprint is the one recorded at
    /// login. Otherwise a typed `PinnedKeyMismatch`, before anything is sent.
    pub fn verified_key(&self) -> Result<Arc<russh::keys::PrivateKey>, AerorsyncError> {
        let held = self.public_fingerprint();
        if self.login_sha256.is_empty() || held != self.login_sha256 {
            return Err(AerorsyncError::pinned_key_mismatch(format!(
                "the session key in memory ({held}) is not the key the session logged in with ({})",
                if self.login_sha256.is_empty() {
                    "none recorded"
                } else {
                    self.login_sha256.as_str()
                }
            )));
        }
        Ok(self.key.clone())
    }
}

impl std::fmt::Debug for PinnedPrivateKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PinnedPrivateKey({})", self.login_sha256)
    }
}

#[derive(Debug, Clone)]
pub struct SshTransportConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub private_key_path: PathBuf,
    /// Maximum time in milliseconds allowed to establish the SSH connection
    /// (TCP connect plus SSH handshake/key exchange on the russh leg; TCP
    /// connect and libssh2 session timeout on the libssh2 leg). `0` disables
    /// the explicit connect timeout on both legs, falling back to the OS TCP
    /// timeout and (on russh) `inactivity_timeout`.
    pub connect_timeout_ms: u64,
    pub io_timeout_ms: u64,
    /// How often the blocking worker thread wakes up to observe a pending
    /// cancel when no command is in flight. Keeping this short is cheap and
    /// keeps `cancel()` responsive even when the caller is idle.
    pub worker_idle_poll_ms: u64,
    pub max_frame_size: usize,
    pub host_key_policy: SshHostKeyPolicy,
    pub probe_request: RemoteExecRequest,
    /// Z.4.5 R1 password transport: optional SSH password used by the
    /// russh leg (`RusshSessionTransport`) when `private_key_path` is not
    /// usable for the target host. The libssh2 leg
    /// (`SshRemoteShellTransport`) ignores this field; it is always
    /// pubkey-only by design.
    ///
    /// Wrapped in [`SecretString`] so:
    /// 1. drop zeroizes the in-memory bytes;
    /// 2. the `Debug` derive on this struct prints `[REDACTED ...]`
    ///    instead of the raw password (verified by
    ///    `russh_session_transport::tests::password_does_not_leak_in_debug`).
    ///
    /// `None` means "no password material configured": `RusshSessionTransport`
    /// then falls back to the pubkey path. An empty `SecretString` is treated
    /// the same as `None` by the connect path so callers cannot accidentally
    /// auth as the empty user.
    pub auth_password: Option<SecretString>,
    /// When true, the russh leg delegates authentication to a running SSH
    /// agent (`SSH_AUTH_SOCK`) instead of loading `private_key_path`. The
    /// libssh2 single-shot leg ignores this field (pubkey-file-only by
    /// design); an agent profile is therefore always routed through the
    /// russh leg via [`SshTransportConfig::prefers_russh_leg`]. Password
    /// auth still takes precedence when both are configured.
    pub auth_agent: bool,
    /// When set, the russh leg authenticates with this key and nothing else:
    /// it does not open `private_key_path`, and it sends neither `none`, a
    /// password nor an agent identity. The libssh2 leg hands a path to
    /// libssh2 and cannot sign with an in-memory key, so it refuses such a
    /// config, and [`SshTransportConfig::prefers_russh_leg`] routes it away.
    pub pinned_private_key: Option<PinnedPrivateKey>,
    /// The session logged in with a password: the russh leg authenticates
    /// with `auth_password` and nothing else, `none` included, on every
    /// login (probe, transfer, reconnect). Without a usable password it
    /// refuses with a typed `PinnedPasswordMismatch` before the socket
    /// opens. The libssh2 leg is key-file only and refuses such a config.
    pub pinned_password: bool,
}

impl SshTransportConfig {
    /// A login with a private key file, on port 22. `host_key_policy` has no
    /// default: the caller says which server key it trusts. Every other
    /// field can be changed on the result.
    pub fn new(
        host: impl Into<String>,
        username: impl Into<String>,
        private_key_path: impl Into<PathBuf>,
        host_key_policy: SshHostKeyPolicy,
    ) -> Self {
        Self {
            host: host.into(),
            port: 22,
            username: username.into(),
            private_key_path: private_key_path.into(),
            connect_timeout_ms: 15_000,
            io_timeout_ms: 30_000,
            worker_idle_poll_ms: 250,
            max_frame_size: 1 << 20,
            host_key_policy,
            // B.1/B.4: the probe points at stock `rsync --version`; tests
            // that rely on the dev helper (`live_tests.rs`) override it.
            probe_request: RemoteExecRequest {
                program: "rsync".to_string(),
                args: vec!["--version".to_string()],
                environment: Vec::new(),
            },
            auth_password: None,
            auth_agent: false,
            pinned_private_key: None,
            pinned_password: false,
        }
    }

    pub fn localhost_test(key_path: PathBuf, max_frame_size: usize) -> Self {
        Self {
            port: 2222,
            connect_timeout_ms: 5_000,
            io_timeout_ms: 10_000,
            max_frame_size,
            ..Self::new(
                "127.0.0.1",
                "testuser",
                key_path,
                SshHostKeyPolicy::AcceptAny,
            )
        }
    }

    /// Z.4.5 R1: presence/non-empty check for the optional password
    /// transport. Returns `Some(&SecretString)` only when the password
    /// is actually usable; an empty `SecretString` is treated as no
    /// password at all so the russh leg never sends a zero-length
    /// authentication payload.
    pub fn usable_password(&self) -> Option<&SecretString> {
        use secrecy::ExposeSecret;
        match &self.auth_password {
            Some(secret) if !secret.expose_secret().is_empty() => Some(secret),
            _ => None,
        }
    }

    /// Whether this profile must be driven through the russh leg rather
    /// than the libssh2 single-shot leg. True for password auth (libssh2
    /// leg is pubkey-only) and for agent auth (libssh2 leg cannot reach
    /// `SSH_AUTH_SOCK` in this codebase) and for a pinned in-memory key
    /// (libssh2 reads a key path itself). Pubkey-file profiles return
    /// false and keep using the historical libssh2 single-shot path for
    /// non-batch transfers. Probe and single-shot upload/download share
    /// this predicate so leg selection is consistent across the call
    /// sites in `delta_transport_impl.rs`.
    ///
    /// On the libssh2 leg a command that ended with status 0 cannot be told
    /// from one whose status never came. An upload is then a success only when
    /// the server confirms the file: on a server that refuses to be asked for
    /// confirmations every single upload ends as
    /// [`TransferError::Unconfirmed`](crate::aerorsync::types::TransferError::Unconfirmed),
    /// also when the file arrived. Use the batch, which always runs on russh,
    /// or any login other than a key file, for such a server.
    pub fn prefers_russh_leg(&self) -> bool {
        self.usable_password().is_some()
            || self.auth_agent
            || self.pinned_private_key.is_some()
            || self.pinned_password
    }
}

/// Shared registry of active raw-stream TCP sockets so `cancel()` can shut
/// them down and unblock reads stuck inside libssh2.
type RawTcpRegistry = Arc<Mutex<Vec<(u64, Arc<TcpStream>)>>>;

pub struct SshRemoteShellTransport {
    config: SshTransportConfig,
    active: Arc<Mutex<Option<ActiveSession>>>,
    raw_tcps: RawTcpRegistry,
    next_raw_id: Arc<AtomicU64>,
    cancel_flag: Arc<AtomicBool>,
}

/// Removes a raw worker's TCP handle from `raw_tcps` when its worker thread exits.
struct RawTcpCleanupGuard {
    id: u64,
    raw_tcps: RawTcpRegistry,
}

impl Drop for RawTcpCleanupGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.raw_tcps.lock() {
            guard.retain(|(entry_id, _)| *entry_id != self.id);
        }
    }
}

/// Shared runtime state for an in-flight SSH session. Holding a clone of the
/// TCP socket lets `cancel()` shut the underlying fd down and unblock a
/// libssh2 read that would otherwise be stuck for `io_timeout_ms`.
struct ActiveSession {
    sender: mpsc::Sender<WorkerCommand>,
    tcp: Arc<TcpStream>,
}

/// Cloned control handles of the active session (worker command sender +
/// shared TCP stream for the forced fd shutdown), or `None` when no
/// session is in flight.
type ActiveSessionSnapshot = Option<(mpsc::Sender<WorkerCommand>, Arc<TcpStream>)>;

impl SshRemoteShellTransport {
    pub fn new(config: SshTransportConfig) -> Self {
        Self {
            config,
            active: Arc::new(Mutex::new(None)),
            raw_tcps: Arc::new(Mutex::new(Vec::new())),
            next_raw_id: Arc::new(AtomicU64::new(1)),
            cancel_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    fn build_cancel_handle(&self) -> CancelHandle {
        let flag = self.cancel_flag.clone();
        let active = self.active.clone();
        let raw_tcps = self.raw_tcps.clone();
        let waker: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Ok(guard) = active.lock() {
                if let Some(session) = guard.as_ref() {
                    let _ = session.sender.send(WorkerCommand::Terminate);
                    let _ = session.tcp.shutdown(Shutdown::Both);
                }
            }
            if let Ok(guard) = raw_tcps.lock() {
                for (_, tcp) in guard.iter() {
                    let _ = tcp.shutdown(Shutdown::Both);
                }
            }
        });
        CancelHandle::new(flag, Some(waker))
    }

    fn clear_active(&self) {
        if let Ok(mut guard) = self.active.lock() {
            *guard = None;
        }
    }

    /// Store the freshly opened session in the `active` slot.
    ///
    /// Y-RSC.2: a poisoned mutex means another thread panicked while
    /// holding this lock. Propagate a typed transport error instead of
    /// panicking in the caller's async context.
    fn store_active(&self, session: ActiveSession) -> Result<(), AerorsyncError> {
        let mut guard = self.active.lock().map_err(|_| {
            AerorsyncError::transport(
                "ssh transport session mutex poisoned while storing the active session",
            )
        })?;
        *guard = Some(session);
        Ok(())
    }

    /// Snapshot the worker sender + TCP handle of the active session, if
    /// any, without holding the lock across the subsequent I/O.
    ///
    /// Y-RSC.2: mutex poison surfaces as a typed transport error. The
    /// caller (`cancel`) has already stored the cancel flag by then, so
    /// cooperative cancellation still engages even when the forced fd
    /// shutdown cannot be reached.
    fn snapshot_active(&self) -> Result<ActiveSessionSnapshot, AerorsyncError> {
        let guard = self.active.lock().map_err(|_| {
            AerorsyncError::transport(
                "ssh transport session mutex poisoned while snapshotting the active session",
            )
        })?;
        Ok(guard.as_ref().map(|s| (s.sender.clone(), s.tcp.clone())))
    }
}

pub struct SshProtoStream {
    sender: mpsc::Sender<WorkerCommand>,
    cancel_flag: Arc<AtomicBool>,
}

impl SshProtoStream {
    fn check_cancel(&self, op: &'static str) -> Result<(), AerorsyncError> {
        if self.cancel_flag.load(Ordering::SeqCst) {
            Err(AerorsyncError::cancelled(format!(
                "ssh stream cancelled before {op}"
            )))
        } else {
            Ok(())
        }
    }

    fn map_worker_error(&self, err: String) -> AerorsyncError {
        if self.cancel_flag.load(Ordering::SeqCst) {
            AerorsyncError::cancelled(err)
        } else {
            AerorsyncError::transport(err)
        }
    }
}

enum WorkerCommand {
    Write(Vec<u8>, oneshot::Sender<Result<(), String>>),
    Read(oneshot::Sender<Result<Vec<u8>, String>>),
    Shutdown(oneshot::Sender<Result<(), String>>),
    Terminate,
}

#[async_trait]
impl BidirectionalByteStream for SshProtoStream {
    async fn write_frame(&mut self, frame: &[u8]) -> Result<(), AerorsyncError> {
        self.check_cancel("write_frame")?;
        let (tx, rx) = oneshot::channel();
        self.sender
            .send(WorkerCommand::Write(frame.to_vec(), tx))
            .map_err(|_| AerorsyncError::transport("ssh worker channel closed before write"))?;
        let outcome = rx
            .await
            .map_err(|_| AerorsyncError::transport("ssh worker dropped write reply"))?;
        outcome.map_err(|e| self.map_worker_error(e))
    }

    async fn read_frame(&mut self) -> Result<Vec<u8>, AerorsyncError> {
        self.check_cancel("read_frame")?;
        let (tx, rx) = oneshot::channel();
        self.sender
            .send(WorkerCommand::Read(tx))
            .map_err(|_| AerorsyncError::transport("ssh worker channel closed before read"))?;
        let outcome = rx
            .await
            .map_err(|_| AerorsyncError::transport("ssh worker dropped read reply"))?;
        outcome.map_err(|e| self.map_worker_error(e))
    }

    async fn shutdown(&mut self) -> Result<(), AerorsyncError> {
        let (tx, rx) = oneshot::channel();
        self.sender
            .send(WorkerCommand::Shutdown(tx))
            .map_err(|_| AerorsyncError::transport("ssh worker channel closed before shutdown"))?;
        let outcome = rx
            .await
            .map_err(|_| AerorsyncError::transport("ssh worker dropped shutdown reply"))?;
        outcome.map_err(|e| self.map_worker_error(e))
    }
}

#[async_trait]
impl RemoteShellTransport for SshRemoteShellTransport {
    type Stream = SshProtoStream;

    async fn probe(&self) -> Result<TransportProbe, AerorsyncError> {
        let output = self.exec(self.config.probe_request.clone()).await?;
        if output.exit_code != 0 {
            return Err(AerorsyncError::transport(format!(
                "probe exited with code {}: {}",
                output.exit_code,
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        let banner = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let protocol = parse_probe_protocol(&banner)?;
        Ok(TransportProbe {
            remote_banner: banner,
            protocol,
            supports_remote_shell: true,
        })
    }

    async fn exec(
        &self,
        request: RemoteExecRequest,
    ) -> Result<RemoteCommandOutput, AerorsyncError> {
        let config = self.config.clone();
        tokio::task::spawn_blocking(move || exec_once(&config, request))
            .await
            .map_err(|e| AerorsyncError::transport(format!("spawn_blocking join: {e}")))?
    }

    async fn open_stream(
        &self,
        request: RemoteExecRequest,
    ) -> Result<Self::Stream, AerorsyncError> {
        if self.cancel_flag.load(Ordering::SeqCst) {
            return Err(AerorsyncError::new(
                AerorsyncErrorKind::Cancelled,
                "ssh transport was cancelled before open_stream",
            ));
        }

        let config = self.config.clone();
        let cancel_flag = self.cancel_flag.clone();
        let (sender, receiver) = mpsc::channel::<WorkerCommand>();
        let stream_sender = sender.clone();
        let tcp = tokio::task::spawn_blocking(move || {
            spawn_worker(config, request, receiver, cancel_flag)
        })
        .await
        .map_err(|e| AerorsyncError::transport(format!("spawn worker join: {e}")))??;

        self.store_active(ActiveSession { sender, tcp })?;

        Ok(SshProtoStream {
            sender: stream_sender,
            cancel_flag: self.cancel_flag.clone(),
        })
    }

    async fn cancel(&self) -> Result<(), AerorsyncError> {
        // Flag first: even if the session snapshot below fails on a
        // poisoned mutex, every in-flight and future operation observes
        // the cooperative cancel.
        self.cancel_flag.store(true, Ordering::SeqCst);
        let raw_handles: Vec<Arc<TcpStream>> = self
            .raw_tcps
            .lock()
            .map(|guard| guard.iter().map(|(_, tcp)| tcp.clone()).collect())
            .unwrap_or_default();
        for tcp in raw_handles {
            let _ = tcp.shutdown(Shutdown::Both);
        }
        let snapshot = self.snapshot_active()?;
        if let Some((sender, tcp)) = snapshot {
            let _ = sender.send(WorkerCommand::Terminate);
            // Close the underlying fd so any libssh2 read blocked inside the
            // worker thread returns with an I/O error instead of waiting out
            // the full `io_timeout_ms`. The cloned `TcpStream` shares the
            // same fd as the one consumed by `Session::set_tcp_stream`, so a
            // shutdown here unblocks both ends.
            let _ = tcp.shutdown(Shutdown::Both);
        }
        self.clear_active();
        Ok(())
    }

    fn cancel_handle(&self) -> CancelHandle {
        self.build_cancel_handle()
    }
}

fn exec_once(
    config: &SshTransportConfig,
    request: RemoteExecRequest,
) -> Result<RemoteCommandOutput, AerorsyncError> {
    let (session, _tcp) = connect_and_auth(config)?;
    let mut channel = session
        .channel_session()
        .map_err(|e| AerorsyncError::transport(format!("channel_session: {e}")))?;
    channel.exec(&request.full_command_line()).map_err(|e| {
        AerorsyncError::transport(format!("exec {}: {e}", request.full_command_line()))
    })?;

    let mut stdout = Vec::new();
    channel
        .read_to_end(&mut stdout)
        .map_err(|e| AerorsyncError::transport(format!("read stdout: {e}")))?;
    let mut stderr = Vec::new();
    channel
        .stderr()
        .read_to_end(&mut stderr)
        .map_err(|e| AerorsyncError::transport(format!("read stderr: {e}")))?;
    channel
        .wait_close()
        .map_err(|e| AerorsyncError::transport(format!("wait_close: {e}")))?;
    let exit_code = channel
        .exit_status()
        .map_err(|e| AerorsyncError::transport(format!("exit_status: {e}")))?;

    Ok(RemoteCommandOutput {
        exit_code,
        stdout,
        stderr,
    })
}

fn spawn_worker(
    config: SshTransportConfig,
    request: RemoteExecRequest,
    receiver: mpsc::Receiver<WorkerCommand>,
    cancel_flag: Arc<AtomicBool>,
) -> Result<Arc<TcpStream>, AerorsyncError> {
    let (session, tcp) = connect_and_auth(&config)?;
    let mut channel = session
        .channel_session()
        .map_err(|e| AerorsyncError::transport(format!("channel_session: {e}")))?;
    channel.exec(&request.full_command_line()).map_err(|e| {
        AerorsyncError::transport(format!("exec {}: {e}", request.full_command_line()))
    })?;

    let max_frame_size = config.max_frame_size;
    let idle_poll = Duration::from_millis(config.worker_idle_poll_ms.max(50));
    let tcp_for_worker = tcp.clone();

    thread::spawn(move || {
        let mut channel = channel;
        // `tcp_for_worker` keeps the shared fd alive for the duration of the
        // worker so that `cancel()` can safely call `shutdown()` on it from
        // any thread. Dropping it here at the end is cheap.
        let _tcp_guard = tcp_for_worker;
        loop {
            if cancel_flag.load(Ordering::SeqCst) {
                let _ = channel.close();
                let _ = channel.wait_close();
                break;
            }
            match receiver.recv_timeout(idle_poll) {
                Ok(WorkerCommand::Write(frame, reply)) => {
                    let result = write_length_prefixed_frame(&mut channel, &frame)
                        .map_err(|e| format!("write frame: {e}"));
                    let _ = reply.send(result);
                }
                Ok(WorkerCommand::Read(reply)) => {
                    let result = read_length_prefixed_frame(&mut channel, max_frame_size)
                        .map_err(|e| format!("read frame: {e}"));
                    let _ = reply.send(result);
                }
                Ok(WorkerCommand::Shutdown(reply)) => {
                    let result = channel
                        .send_eof()
                        .map_err(|e| format!("send_eof: {e}"))
                        .and_then(|_| channel.wait_eof().map_err(|e| format!("wait_eof: {e}")))
                        .and_then(|_| channel.close().map_err(|e| format!("close: {e}")))
                        .and_then(|_| channel.wait_close().map_err(|e| format!("wait_close: {e}")));
                    let _ = reply.send(result.map(|_| ()));
                    break;
                }
                Ok(WorkerCommand::Terminate) => {
                    let _ = channel.close();
                    let _ = channel.wait_close();
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // tick: loop again and re-check the cancel flag
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    // Sender side dropped without Terminate: treat as shutdown.
                    let _ = channel.close();
                    let _ = channel.wait_close();
                    break;
                }
            }
        }
    });
    Ok(tcp)
}

/// Resolve `(host, port)` and attempt `TcpStream::connect_timeout` across all
/// resolved addresses within a single overall `timeout` budget, dividing the
/// remaining time across untried addresses so one stalling address cannot
/// starve the rest.
fn connect_tcp_with_timeout(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<TcpStream, AerorsyncError> {
    // Taken before the lookup: resolving the name spends the same budget.
    let deadline = Instant::now() + timeout;
    let addrs: Vec<_> = (host, port)
        .to_socket_addrs()
        .map_err(|e| AerorsyncError::transport(format!("resolve {host}:{port}: {e}")))?
        .collect();
    if addrs.is_empty() {
        return Err(AerorsyncError::transport(format!(
            "resolve {host}:{port}: no addresses returned"
        )));
    }
    let label = format!("{host}:{port}");
    connect_addrs_with_timeout(&label, &addrs, deadline, timeout, |addr, slice| {
        TcpStream::connect_timeout(&addr, slice)
    })
}

/// Try each address in `addrs` until the shared `deadline` (`timeout` is the
/// whole budget, only named in the error), giving
/// each attempt an equal slice of the time remaining across the untried
/// addresses so a stalling first address (e.g. unreachable IPv6) cannot
/// prevent trying a working fallback address (e.g. IPv4).
fn connect_addrs_with_timeout<F>(
    label: &str,
    addrs: &[std::net::SocketAddr],
    deadline: Instant,
    timeout: Duration,
    mut attempt: F,
) -> Result<TcpStream, AerorsyncError>
where
    F: FnMut(std::net::SocketAddr, Duration) -> std::io::Result<TcpStream>,
{
    let total = addrs.len();
    let mut last_err = None;
    for (idx, addr) in addrs.iter().copied().enumerate() {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(AerorsyncError::transport(format!(
                "tcp connect {label}: timed out after {} ms",
                timeout.as_millis()
            )));
        };
        if remaining.is_zero() {
            return Err(AerorsyncError::transport(format!(
                "tcp connect {label}: timed out after {} ms",
                timeout.as_millis()
            )));
        }
        let left = (total - idx) as u32;
        let per_addr = (remaining / left)
            .max(Duration::from_millis(1))
            .min(remaining);
        match attempt(addr, per_addr) {
            Ok(stream) => return Ok(stream),
            Err(e) => last_err = Some(e),
        }
    }
    let err = last_err
        .map(|e| e.to_string())
        .unwrap_or_else(|| "no reachable address".to_string());
    Err(AerorsyncError::transport(format!(
        "tcp connect {label}: {err}"
    )))
}

fn connect_tcp_for_config(config: &SshTransportConfig) -> Result<TcpStream, AerorsyncError> {
    if config.connect_timeout_ms > 0 {
        connect_tcp_with_timeout(
            config.host.as_str(),
            config.port,
            Duration::from_millis(config.connect_timeout_ms),
        )
    } else {
        TcpStream::connect((config.host.as_str(), config.port)).map_err(|e| {
            AerorsyncError::transport(format!("tcp connect {}:{}: {e}", config.host, config.port))
        })
    }
}

fn connect_and_auth(
    config: &SshTransportConfig,
) -> Result<(Session, Arc<TcpStream>), AerorsyncError> {
    if config.pinned_private_key.is_some() {
        // `userauth_pubkey_file` below makes libssh2 read the key path
        // itself, so the key it would sign with is whatever is in that file
        // now. Refuse before any socket is opened.
        return Err(AerorsyncError::new(
            AerorsyncErrorKind::Internal,
            "the session key is pinned in memory; the libssh2 leg reads a key path and must not be used",
        ));
    }
    if config.pinned_password {
        // This leg logs in with a key file only: not the session's method.
        return Err(AerorsyncError::pinned_password_mismatch(
            "the session logged in with a password; the libssh2 leg cannot repeat it",
        ));
    }
    let tcp = connect_tcp_for_config(config)?;
    tcp.set_read_timeout(Some(Duration::from_millis(config.io_timeout_ms)))
        .map_err(|e| AerorsyncError::transport(format!("set read timeout: {e}")))?;
    tcp.set_write_timeout(Some(Duration::from_millis(config.io_timeout_ms)))
        .map_err(|e| AerorsyncError::transport(format!("set write timeout: {e}")))?;

    // Keep a clone of the socket so that `cancel()` can shut the fd down
    // from a different thread. Both handles share the same kernel fd, so a
    // shutdown on one unblocks the other.
    let tcp_for_cancel = tcp
        .try_clone()
        .map_err(|e| AerorsyncError::transport(format!("tcp try_clone: {e}")))?;
    let tcp_arc = Arc::new(tcp_for_cancel);

    let mut session = Session::new()
        .map_err(|e| AerorsyncError::transport(format!("create ssh session: {e}")))?;
    session.set_tcp_stream(tcp);
    session.set_timeout(config.connect_timeout_ms as u32);

    // Z.1.4: align host-key algorithm preference with the russh leg so both
    // SSH libraries select the same host key on servers exposing multiple
    // algorithms. Without this, pinned-fingerprint policy would reject the
    // second library to reconnect.
    session
        .method_pref(MethodType::HostKey, AERORSYNC_HOST_KEY_ALGS)
        .map_err(|e| {
            AerorsyncError::transport(format!(
                "ssh method_pref HostKey '{AERORSYNC_HOST_KEY_ALGS}': {e}"
            ))
        })?;

    session
        .handshake()
        .map_err(|e| AerorsyncError::transport(format!("ssh handshake: {e}")))?;

    enforce_host_key_policy(&session, &config.host_key_policy)?;

    session
        .userauth_pubkey_file(&config.username, None, &config.private_key_path, None)
        .map_err(|e| {
            AerorsyncError::transport(format!(
                "pubkey auth {} with {}: {e}",
                config.username,
                config.private_key_path.display()
            ))
        })?;
    if !session.authenticated() {
        return Err(AerorsyncError::transport(
            "ssh authentication did not complete",
        ));
    }
    Ok((session, tcp_arc))
}

/// The host-key decision itself, taking the key as bytes instead of a
/// live [`Session`].
///
/// Split out on 2026-07-29 for one reason: until then the decision could
/// only run against a real server, so nothing tested it. What was tested
/// was that a rejection, once produced, is a hard error that never falls
/// back to the classic wrapper. Nothing tested that a wrong fingerprint
/// produced one, which is the half that stops a man in the middle. This
/// signature is what makes that testable, and
/// [`enforce_host_key_policy`] stays a thin wrapper so the production
/// path is unchanged.
fn decide_host_key(
    policy: &SshHostKeyPolicy,
    host_key: Option<&[u8]>,
) -> Result<(), AerorsyncError> {
    match policy {
        SshHostKeyPolicy::AcceptAny => Ok(()),
        SshHostKeyPolicy::PinnedFingerprintSha256 { sha256_hex } => {
            let Some(host_key) = host_key else {
                return Err(AerorsyncError::host_key_rejected(
                    "remote did not expose a host key (unsupported cipher suite?)",
                ));
            };
            let actual = sha256_hex_of(host_key);
            let expected = sha256_hex.to_ascii_lowercase();
            if actual != expected {
                return Err(AerorsyncError::host_key_rejected(format!(
                    "host key fingerprint mismatch: expected {expected}, got {actual}"
                )));
            }
            Ok(())
        }
    }
}

fn enforce_host_key_policy(
    session: &Session,
    policy: &SshHostKeyPolicy,
) -> Result<(), AerorsyncError> {
    match policy {
        // Kept as its own arm rather than falling through to
        // `decide_host_key`, so `session.host_key()` is still not called
        // when no pin is configured. Behaviour-preserving by construction
        // instead of by assuming the getter is free.
        SshHostKeyPolicy::AcceptAny => Ok(()),
        pinned => decide_host_key(pinned, session.host_key().map(|(key, _kind)| key)),
    }
}

fn sha256_hex_of(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

// =============================================================================
// S8i / A2.1: Raw byte-stream SSH transport (for the native rsync driver).
//
// The legacy `SshProtoStream` above uses u32-BE length-prefixed frames
// (RSNP). The real-wire rsync driver needs raw bytes without any framing
//: the framing is done by `MuxHeader` inside the stream. We add a second
// stream type `SshRawStream` that shares the connect+auth code path via
// `connect_and_auth` but spawns its own worker with raw read/write.
// =============================================================================

/// Raw-stream worker command. Parallel to `WorkerCommand` but without the
/// length-prefix on the wire.
enum RawWorkerCommand {
    Write(Vec<u8>, oneshot::Sender<Result<(), RawWorkerError>>),
    Read(usize, oneshot::Sender<Result<Vec<u8>, RawWorkerError>>),
    Shutdown(oneshot::Sender<Result<(), RawWorkerError>>),
    /// Wait this long for the command to end.
    End(Duration, oneshot::Sender<CommandOutcome>),
    /// See [`RawByteStream::set_stderr_aside`].
    SetStderrAside(oneshot::Sender<()>),
    #[allow(dead_code)] // reserved hard-stop path for worker teardown
    Terminate,
}

/// Error payload the raw worker thread sends back over its reply
/// channels.
///
/// Y-RSC.2: the worker knows structurally whether an EOF was a clean
/// remote close (exit status 0), so it stamps that classification here
/// instead of encoding it in the message text. The async side maps it to
/// [`AerorsyncError::transport_clean_eof`] without ever inspecting the
/// wording.
enum RawWorkerError {
    /// The remote closed the channel cleanly (exit status 0) while a
    /// read was pending.
    CleanEof(String),
    /// Any other worker-side failure.
    Other(String),
}

pub struct SshRawStream {
    sender: mpsc::Sender<RawWorkerCommand>,
    cancel_flag: Arc<AtomicBool>,
}

impl SshRawStream {
    fn check_cancel(&self, op: &'static str) -> Result<(), AerorsyncError> {
        if self.cancel_flag.load(Ordering::SeqCst) {
            Err(AerorsyncError::cancelled(format!(
                "ssh raw stream cancelled before {op}"
            )))
        } else {
            Ok(())
        }
    }

    fn map_worker_error(&self, err: RawWorkerError) -> AerorsyncError {
        let (clean_eof, detail) = match err {
            RawWorkerError::CleanEof(detail) => (true, detail),
            RawWorkerError::Other(detail) => (false, detail),
        };
        // Cancel takes precedence: a worker failure observed after the
        // cancel flag flipped is reported as the cancellation the caller
        // asked for, exactly as before Y-RSC.2.
        if self.cancel_flag.load(Ordering::SeqCst) {
            AerorsyncError::cancelled(detail)
        } else if clean_eof {
            AerorsyncError::transport_clean_eof(detail)
        } else {
            AerorsyncError::transport(detail)
        }
    }
}

/// Classify a zero-byte read on the raw channel from what the channel
/// reported at close: the `wait_close` failure if any, the exit signal
/// if any, and the exit status.
///
/// Y-RSC.2: the close is clean only when `wait_close` succeeded, no
/// exit signal was reported and the exit status is 0. The classification
/// is structural, so the driver never parses the message text. libssh2
/// also reports status 0 when no exit-status message arrived, so a
/// failed `wait_close` or an exit signal (a remote process killed by a
/// signal sends no status) is never clean, whatever the status says.
fn classify_remote_close(
    close_error: Option<&str>,
    signal: Option<&str>,
    status: i32,
    stderr: &str,
) -> RawWorkerError {
    let message = match (close_error, signal) {
        (Some(e), _) => format!("read_bytes: remote closed, wait_close failed ({e}): {stderr}"),
        (None, Some(sig)) => format!("read_bytes: remote closed by signal {sig}: {stderr}"),
        (None, None) => format!("read_bytes: remote closed (exit {status}): {stderr}"),
    };
    if close_error.is_none() && signal.is_none() && status == 0 {
        RawWorkerError::CleanEof(message)
    } else {
        RawWorkerError::Other(message)
    }
}

/// Append exact native-rsync channel bytes when the wire-dump diagnostic is
/// enabled. Called by the blocking worker at the point bytes have actually
/// crossed the libssh2 channel, so the transcript also localises a stalled
/// read/write phase.
fn wire_dump_raw_append(file: &str, bytes: &[u8]) {
    let dir = match std::env::var("AEROFTP_WIRE_DUMP_DIR") {
        Ok(dir) if !dir.is_empty() => dir,
        _ => return,
    };
    use std::io::Write as _;
    let path = std::path::Path::new(&dir).join(file);
    if let Ok(mut output) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = output.write_all(bytes);
    }
}

#[async_trait]
impl RawByteStream for SshRawStream {
    async fn read_bytes(&mut self, max: usize) -> Result<Vec<u8>, AerorsyncError> {
        self.check_cancel("read_bytes")?;
        let (tx, rx) = oneshot::channel();
        self.sender
            .send(RawWorkerCommand::Read(max, tx))
            .map_err(|_| AerorsyncError::transport("ssh raw worker channel closed before read"))?;
        let outcome = rx
            .await
            .map_err(|_| AerorsyncError::transport("ssh raw worker dropped read reply"))?;
        outcome.map_err(|e| self.map_worker_error(e))
    }

    async fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), AerorsyncError> {
        self.check_cancel("write_bytes")?;
        let (tx, rx) = oneshot::channel();
        self.sender
            .send(RawWorkerCommand::Write(bytes.to_vec(), tx))
            .map_err(|_| AerorsyncError::transport("ssh raw worker channel closed before write"))?;
        let outcome = rx
            .await
            .map_err(|_| AerorsyncError::transport("ssh raw worker dropped write reply"))?;
        outcome.map_err(|e| self.map_worker_error(e))
    }

    async fn shutdown(&mut self) -> Result<(), AerorsyncError> {
        let (tx, rx) = oneshot::channel();
        self.sender
            .send(RawWorkerCommand::Shutdown(tx))
            .map_err(|_| {
                AerorsyncError::transport("ssh raw worker channel closed before shutdown")
            })?;
        let outcome = rx
            .await
            .map_err(|_| AerorsyncError::transport("ssh raw worker dropped shutdown reply"))?;
        outcome.map_err(|e| self.map_worker_error(e))
    }
    async fn wait_end(&mut self, limit: Duration) -> Result<CommandOutcome, AerorsyncError> {
        let (tx, rx) = oneshot::channel();
        // A worker that is gone has nothing more to say about the command.
        let outcome = match self.sender.send(RawWorkerCommand::End(limit, tx)) {
            Ok(()) => rx.await.unwrap_or_default(),
            Err(_) => CommandOutcome::default(),
        };
        self.check_cancel("wait_end")?;
        Ok(outcome)
    }

    async fn set_stderr_aside(&mut self) {
        let (tx, rx) = oneshot::channel();
        // A worker that is gone has nothing to keep.
        if self
            .sender
            .send(RawWorkerCommand::SetStderrAside(tx))
            .is_ok()
        {
            let _ = rx.await;
        }
    }
}

#[async_trait]
impl RawRemoteShellTransport for SshRemoteShellTransport {
    type RawStream = SshRawStream;

    fn endpoint(&self) -> Option<(String, u16, String)> {
        Some((
            self.config.host.clone(),
            self.config.port,
            self.config.username.clone(),
        ))
    }

    async fn open_raw_stream(
        &self,
        request: RemoteExecRequest,
    ) -> Result<Self::RawStream, AerorsyncError> {
        if self.cancel_flag.load(Ordering::SeqCst) {
            return Err(AerorsyncError::new(
                AerorsyncErrorKind::Cancelled,
                "ssh transport was cancelled before open_raw_stream",
            ));
        }

        let config = self.config.clone();
        let cancel_flag = self.cancel_flag.clone();
        let raw_tcps = self.raw_tcps.clone();
        let raw_id = self.next_raw_id.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = mpsc::channel::<RawWorkerCommand>();
        let stream_sender = sender.clone();
        tokio::task::spawn_blocking(move || {
            spawn_raw_worker(config, request, receiver, cancel_flag, raw_id, raw_tcps)
        })
        .await
        .map_err(|e| AerorsyncError::transport(format!("spawn raw worker join: {e}")))??;

        Ok(SshRawStream {
            sender: stream_sender,
            cancel_flag: self.cancel_flag.clone(),
        })
    }
}

fn map_setup_error(cancel_flag: &AtomicBool, detail: String) -> AerorsyncError {
    if cancel_flag.load(Ordering::SeqCst) {
        AerorsyncError::cancelled(detail)
    } else {
        AerorsyncError::transport(detail)
    }
}

fn spawn_raw_worker(
    config: SshTransportConfig,
    request: RemoteExecRequest,
    receiver: mpsc::Receiver<RawWorkerCommand>,
    cancel_flag: Arc<AtomicBool>,
    raw_id: u64,
    raw_tcps: RawTcpRegistry,
) -> Result<(), AerorsyncError> {
    let (session, tcp) = connect_and_auth(&config)?;
    {
        let mut guard = raw_tcps.lock().map_err(|_| {
            AerorsyncError::transport(
                "ssh transport raw-session mutex poisoned while registering socket",
            )
        })?;
        guard.push((raw_id, tcp.clone()));
    }
    let cleanup_guard = RawTcpCleanupGuard {
        id: raw_id,
        raw_tcps,
    };
    if cancel_flag.load(Ordering::SeqCst) {
        let _ = tcp.shutdown(Shutdown::Both);
        drop(cleanup_guard);
        return Err(AerorsyncError::cancelled(
            "ssh transport was cancelled while opening raw stream",
        ));
    }

    let mut channel = session
        .channel_session()
        .map_err(|e| map_setup_error(&cancel_flag, format!("channel_session: {e}")))?;
    let command = request.full_command_line();
    channel
        .exec(&command)
        .map_err(|e| map_setup_error(&cancel_flag, format!("exec {command}: {e}")))?;
    wire_dump_raw_append("remote_command.txt", format!("{command}\n").as_bytes());

    let idle_poll = Duration::from_millis(config.worker_idle_poll_ms.max(50));
    let tcp_for_worker = tcp.clone();

    thread::spawn(move || {
        let mut channel = channel;
        let _tcp_guard = tcp_for_worker;
        let _raw_cleanup = cleanup_guard;
        // How the command ended, once a read has seen it.
        let mut ended: Option<CommandOutcome> = None;
        // What is known of the command before that.
        let mut so_far = CommandOutcome::default();
        loop {
            if cancel_flag.load(Ordering::SeqCst) {
                let _ = channel.close();
                let _ = channel.wait_close();
                break;
            }
            match receiver.recv_timeout(idle_poll) {
                Ok(RawWorkerCommand::End(limit, reply)) => {
                    let outcome = ended
                        .get_or_insert_with(|| {
                            wait_command_end(
                                &session,
                                &mut channel,
                                so_far.clone(),
                                limit,
                                &cancel_flag,
                            )
                        })
                        .clone();
                    let _ = reply.send(outcome);
                }
                Ok(RawWorkerCommand::SetStderrAside(reply)) => {
                    // libssh2 queues it until somebody reads it.
                    let mut buf = [0u8; 16 * 1024];
                    session.set_blocking(false);
                    for _ in 0..READS_WITHOUT_WAITING {
                        match channel.stderr().read(&mut buf) {
                            Ok(n) if n > 0 => so_far.add_stderr(&buf[..n]),
                            _ => break,
                        }
                    }
                    session.set_blocking(true);
                    so_far.set_stderr_aside();
                    let _ = reply.send(());
                }
                Ok(RawWorkerCommand::Write(bytes, reply)) => {
                    // Do NOT call `channel.flush()` after write.
                    //
                    // `ssh2::Channel::flush` maps to `libssh2_channel_flush_ex`,
                    // which flushes the *read* buffer: it discards unread
                    // CHANNEL_DATA already queued for this stream (see
                    // libssh2 docs: "Flush the read buffer for a given
                    // channel instance"). It does not push the send queue
                    // to TCP.
                    //
                    // Race (known issue #3 / InvalidProtocolVersion
                    // 2015297409): stock rsync often replies with its
                    // 4-byte protocol version as soon as it has read ours.
                    // That reply can land in the libssh2 packet queue
                    // during `write_all`. A following `flush()` then
                    // drops those 4 bytes, so the next `read` starts at
                    // offset +4 of the server preamble (`81 ff 1e 78` =
                    // compat_flags varint + algo-list length + first 'x'
                    // of "xxh128..."), which decodes as version
                    // 2015297409. Intermittent on contended CI; green
                    // when the server response arrives after flush.
                    //
                    // Blocking `write_all` is enough: libssh2 ships the
                    // CHANNEL_DATA packet before returning.
                    let result = channel
                        .write_all(&bytes)
                        .map_err(|e| RawWorkerError::Other(format!("write_bytes: {e}")));
                    if result.is_ok() {
                        wire_dump_raw_append("raw_client_to_server.bin", &bytes);
                    }
                    let _ = reply.send(result);
                }
                Ok(RawWorkerCommand::Read(max, reply)) => {
                    let mut buf = vec![0u8; max];
                    let result = match channel.read(&mut buf) {
                        Ok(n) => {
                            buf.truncate(n);
                            if n == 0 {
                                // Read to its end, and only its end is kept.
                                let mut last = CommandOutcome::default();
                                let mut piece = [0u8; 16 * 1024];
                                let mut outcome = so_far.clone();
                                while let Ok(n @ 1..) = channel.stderr().read(&mut piece) {
                                    last.add_stderr(&piece[..n]);
                                    outcome.add_stderr(&piece[..n]);
                                }
                                let close_error = channel.wait_close().err().map(|e| e.to_string());
                                let status = channel.exit_status().unwrap_or(-1);
                                let signal = channel.exit_signal().ok().and_then(|s| s.exit_signal);
                                if close_error.is_none() && signal.is_none() {
                                    outcome.status = told_status(&channel);
                                }
                                outcome.signal = signal.clone();
                                ended = Some(outcome);
                                Err(classify_remote_close(
                                    close_error.as_deref(),
                                    signal.as_deref(),
                                    status,
                                    &last.stderr_text(),
                                ))
                            } else {
                                wire_dump_raw_append("raw_server_to_client.bin", &buf);
                                Ok(buf)
                            }
                        }
                        Err(e) => Err(RawWorkerError::Other(format!("read_bytes: {e}"))),
                    };
                    let _ = reply.send(result);
                }
                Ok(RawWorkerCommand::Shutdown(reply)) => {
                    let result = channel
                        .send_eof()
                        .map_err(|e| format!("send_eof: {e}"))
                        .and_then(|_| channel.wait_eof().map_err(|e| format!("wait_eof: {e}")))
                        .and_then(|_| channel.close().map_err(|e| format!("close: {e}")))
                        .and_then(|_| channel.wait_close().map_err(|e| format!("wait_close: {e}")))
                        .map_err(RawWorkerError::Other);
                    let _ = reply.send(result.map(|_| ()));
                    break;
                }
                Ok(RawWorkerCommand::Terminate) => {
                    let _ = channel.close();
                    let _ = channel.wait_close();
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = channel.close();
                    let _ = channel.wait_close();
                    break;
                }
            }
        }
    });
    Ok(())
}

/// The status the server sent for a command that has closed, as far as it can be
/// known: libssh2 also answers 0 when none came, and `ssh2` does not say which
/// it was.
fn told_status(channel: &ssh2::Channel) -> Option<u32> {
    let status = channel.exit_status().ok()?;
    (status != 0).then_some(status as u32)
}

/// How often what has already come is read before the clock is looked at. The
/// count is for a command that never stops writing.
const READS_WITHOUT_WAITING: usize = 256;

/// Discard what the command still writes, keep the end of its stderr, and wait
/// until it has ended or `limit` is over. What has come by now is read also
/// when there is no time to wait.
fn wait_command_end(
    session: &ssh2::Session,
    channel: &mut ssh2::Channel,
    mut outcome: CommandOutcome,
    limit: Duration,
    cancel_flag: &AtomicBool,
) -> CommandOutcome {
    const PAUSE: Duration = Duration::from_millis(2);
    let until = Instant::now() + limit;
    let mut buf = [0u8; 16 * 1024];
    let mut closing = false;
    let mut reads = 0;
    session.set_blocking(false);
    while !cancel_flag.load(Ordering::SeqCst) {
        let mut moved = false;
        if let Ok(n) = channel.stderr().read(&mut buf) {
            outcome.add_stderr(&buf[..n]);
            moved |= n > 0;
        }
        moved |= matches!(channel.read(&mut buf), Ok(n) if n > 0);
        reads += 1;
        if moved && (reads < READS_WITHOUT_WAITING || Instant::now() < until) {
            continue;
        }
        if channel.eof() {
            // The server sends the status before its close.
            closing = closing || channel.close().is_ok();
            if closing && channel.wait_close().is_ok() {
                outcome.signal = channel.exit_signal().ok().and_then(|s| s.exit_signal);
                if outcome.signal.is_none() {
                    outcome.status = told_status(channel);
                }
                break;
            }
        }
        if Instant::now() >= until {
            break;
        }
        thread::sleep(PAUSE);
    }
    session.set_blocking(true);
    outcome
}

/// Parse the protocol version from `rsync --version` output.
///
/// The canonical first line is:
///   `rsync  version 3.2.7  protocol version 31`
///
/// We search for the `protocol version ` marker on any line (robust to
/// banner formatting variations across rsync 3.1/3.2/3.3) and take the
/// next whitespace-delimited token as the numeric version. Anything else
/// is a transport-level parse error that the caller maps to
/// `RemoteNotAvailable` (soft classic fallback).
pub(crate) fn parse_probe_protocol(stdout: &str) -> Result<ProtocolVersion, AerorsyncError> {
    const MARKER: &str = "protocol version ";
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Err(AerorsyncError::transport("probe output was empty"));
    }
    for line in trimmed.lines() {
        if let Some(rest) = line.split_once(MARKER).map(|(_, tail)| tail) {
            let token = rest.split_whitespace().next().ok_or_else(|| {
                AerorsyncError::transport("probe output: no token after 'protocol version '")
            })?;
            let version = token.parse::<u32>().map_err(|e| {
                AerorsyncError::transport(format!("parse probe protocol from '{token}': {e}"))
            })?;
            return Ok(ProtocolVersion(version));
        }
    }
    Err(AerorsyncError::transport(format!(
        "probe output missing 'protocol version N'; first line: '{}'",
        trimmed.lines().next().unwrap_or("<empty>")
    )))
}

#[cfg(test)]
mod tests {
    use super::{
        classify_remote_close, parse_probe_protocol, sha256_hex_of, RawWorkerError,
        SshHostKeyPolicy, SshTransportConfig,
    };
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use std::thread;

    /// The defaults a crate user gets, field by field.
    #[test]
    fn a_new_config_is_a_plain_key_login_on_port_22() {
        let pinned = SshHostKeyPolicy::PinnedFingerprintSha256 {
            sha256_hex: "ab".repeat(32),
        };
        let config = SshTransportConfig::new("host.example", "user", "/keys/id", pinned);
        assert_eq!((config.host.as_str(), config.port), ("host.example", 22));
        assert_eq!(config.username, "user");
        assert_eq!(config.private_key_path, std::path::Path::new("/keys/id"));
        assert!(matches!(
            &config.host_key_policy,
            SshHostKeyPolicy::PinnedFingerprintSha256 { sha256_hex } if *sha256_hex == "ab".repeat(32)
        ));
        assert_eq!(
            (config.connect_timeout_ms, config.io_timeout_ms),
            (15_000, 30_000)
        );
        assert_eq!(
            (config.worker_idle_poll_ms, config.max_frame_size),
            (250, 1 << 20)
        );
        assert_eq!(config.probe_request.program, "rsync");
        assert_eq!(config.probe_request.args, ["--version"]);
        assert!(config.probe_request.environment.is_empty());
        assert!(config.auth_password.is_none() && config.pinned_private_key.is_none());
        assert!(!config.auth_agent && !config.pinned_password);
    }

    /// The worker's own decision at a zero-byte read, not a result it
    /// was handed: only a successful close with no signal and status 0
    /// is a clean EOF.
    #[test]
    fn remote_close_is_clean_only_with_ok_close_no_signal_and_status_zero() {
        match classify_remote_close(None, None, 0, "") {
            RawWorkerError::CleanEof(message) => {
                assert!(message.contains("exit 0"), "{message}")
            }
            RawWorkerError::Other(message) => panic!("clean close read as failure: {message}"),
        }
    }

    #[test]
    fn remote_close_is_not_clean_when_wait_close_failed_even_with_status_zero() {
        match classify_remote_close(Some("channel gone"), None, 0, "") {
            RawWorkerError::Other(message) => {
                assert!(
                    message.contains("wait_close failed (channel gone)"),
                    "{message}"
                )
            }
            RawWorkerError::CleanEof(message) => panic!("failed close read as clean: {message}"),
        }
    }

    #[test]
    fn remote_close_is_not_clean_on_an_exit_signal_even_with_status_zero() {
        match classify_remote_close(None, Some("KILL"), 0, "") {
            RawWorkerError::Other(message) => {
                assert!(message.contains("signal KILL"), "{message}")
            }
            RawWorkerError::CleanEof(message) => panic!("signal read as clean: {message}"),
        }
    }

    #[test]
    fn remote_close_is_not_clean_on_a_nonzero_exit_status() {
        for status in [1, 23, -1] {
            match classify_remote_close(None, None, status, "rsync error") {
                RawWorkerError::Other(message) => {
                    assert!(message.contains(&format!("exit {status}")), "{message}");
                    assert!(message.contains("rsync error"), "{message}");
                }
                RawWorkerError::CleanEof(message) => {
                    panic!("status {status} read as clean: {message}")
                }
            }
        }
    }

    #[test]
    fn endpoint_keys_the_dialect_by_host_port_and_user() {
        use crate::aerorsync::transport::RawRemoteShellTransport;
        let mut config = crate::aerorsync::russh_session_transport::test_dummy_config();
        config.port = 2222;
        config.username = "alice".into();
        let transport = super::SshRemoteShellTransport::new(config);
        assert_eq!(
            transport.endpoint(),
            Some(("127.0.0.1".to_string(), 2222, "alice".to_string()))
        );
    }

    /// The libssh2 leg asks for its host-key algorithms with `method_pref`, and
    /// libssh2 silently drops the names its crypto backend cannot negotiate. A
    /// backend missing one of them therefore fails nowhere at configuration: it
    /// negotiates a different host key than the one the russh leg pinned, and the
    /// delta is rejected at handshake as a fingerprint mismatch.
    ///
    /// That is what happens on Windows when libssh2-sys builds WinCNG, which has
    /// no Ed25519: the pin is Ed25519, libssh2 takes the server's RSA key, and
    /// every key-authenticated delta falls back to a full transfer that still
    /// exits 0. Asking the compiled backend directly needs no network and no
    /// server.
    ///
    /// CI runs Rust tests on Linux only, where libssh2 always uses OpenSSL, so
    /// there this passes with or without the Windows fix. It proves something
    /// only when run on Windows.
    #[test]
    fn libssh2_backend_negotiates_every_preferred_host_key_alg() {
        let session = ssh2::Session::new().expect("libssh2 session");
        let supported = session
            .supported_algs(ssh2::MethodType::HostKey)
            .expect("libssh2 lists its host-key algorithms");
        let missing: Vec<&str> = super::AERORSYNC_HOST_KEY_ALGS
            .split(',')
            .filter(|alg| !supported.contains(alg))
            .collect();
        assert!(
            missing.is_empty(),
            "the compiled libssh2 backend cannot negotiate {missing:?} from \
             AERORSYNC_HOST_KEY_ALGS; method_pref drops them silently, so the \
             libssh2 leg would negotiate a different host key than the one pinned \
             (backend offers {supported:?})"
        );
    }

    #[test]
    fn parses_probe_banner_single_line() {
        let protocol = parse_probe_protocol("rsync  version 3.2.7  protocol version 31").unwrap();
        assert_eq!(protocol.as_u32(), 31);
    }

    #[test]
    fn parses_probe_banner_multi_line() {
        // Canonical `rsync --version` output (trimmed for the test).
        let banner = "rsync  version 3.2.7  protocol version 31\n\
            Copyright (C) 1996-2022 by Andrew Tridgell, Wayne Davison, and others.\n\
            Web site: https://rsync.samba.org/\n\
            Capabilities:\n    \
            64-bit files, 64-bit inums, 64-bit timestamps, 64-bit long ints,\n    \
            socketpairs, hardlinks, symlinks, IPv6, atimes, batchfiles\n";
        let protocol = parse_probe_protocol(banner).unwrap();
        assert_eq!(protocol.as_u32(), 31);
    }

    #[test]
    fn parses_probe_banner_protocol_30() {
        // rsync 3.1.x emits protocol version 30.
        let banner = "rsync  version 3.1.3  protocol version 30";
        let protocol = parse_probe_protocol(banner).unwrap();
        assert_eq!(protocol.as_u32(), 30);
    }

    #[test]
    fn rejects_empty_probe_output() {
        let err = parse_probe_protocol("").unwrap_err();
        assert!(err.to_string().contains("empty"));
    }

    #[test]
    fn rejects_missing_protocol_marker() {
        // Example: a BusyBox `rsync --version` that drops the marker line.
        let err = parse_probe_protocol("bash: rsync: command not found\n").unwrap_err();
        assert!(err.to_string().contains("protocol version"));
    }

    #[test]
    fn rejects_non_numeric_protocol_token() {
        let err = parse_probe_protocol("rsync version X.Y protocol version beta").unwrap_err();
        assert!(err.to_string().contains("parse probe protocol"));
    }

    #[test]
    fn sha256_hex_matches_known_vector() {
        // echo -n "" | sha256sum
        let empty = sha256_hex_of(b"");
        assert_eq!(
            empty,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        // echo -n "abc" | sha256sum
        let abc = sha256_hex_of(b"abc");
        assert_eq!(
            abc,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    /// A config that carries the session key in memory never reaches
    /// libssh2, which would read the key path itself: the leg selection
    /// routes it to russh, and the libssh2 connect refuses it before it
    /// opens a socket (port 1 would otherwise fail as a TCP connect).
    #[test]
    fn pinned_key_routes_to_russh_and_the_libssh2_leg_refuses_it() {
        use super::{connect_and_auth, PinnedPrivateKey, SshTransportConfig};
        use std::path::PathBuf;

        let key =
            russh::keys::PrivateKey::random(&mut rand_010::rng(), russh::keys::Algorithm::Ed25519)
                .expect("ed25519 key");
        let login = PinnedPrivateKey::fingerprint_of(&key);
        let pinned = PinnedPrivateKey::new(std::sync::Arc::new(key), login);
        let cfg = SshTransportConfig {
            port: 1,
            pinned_private_key: Some(pinned.clone()),
            ..SshTransportConfig::localhost_test(PathBuf::from("/dev/null"), 1 << 20)
        };
        assert!(cfg.prefers_russh_leg());
        let err = connect_and_auth(&cfg).err().expect("libssh2 leg refuses");
        assert_eq!(
            err.kind,
            crate::aerorsync::types::AerorsyncErrorKind::Internal
        );
        assert!(err.to_string().contains("pinned in memory"), "{err}");

        // Debug shows the public fingerprint, not key material.
        let shown = format!("{cfg:?}");
        assert!(shown.contains(&pinned.public_fingerprint()), "{shown}");
        assert!(!shown.contains("PRIVATE"), "{shown}");
    }

    #[test]
    fn prefers_russh_leg_true_for_agent_and_password_false_for_pubkey() {
        use super::SshTransportConfig;
        use secrecy::SecretString;
        use std::path::PathBuf;

        let base = SshTransportConfig::localhost_test(PathBuf::from("/dev/null"), 1 << 20);

        // Pure pubkey-file profile: stays on the libssh2 single-shot leg.
        assert!(!base.prefers_russh_leg());

        // Agent profile: must route through russh (libssh2 leg cannot
        // reach SSH_AUTH_SOCK in this codebase).
        let agent = SshTransportConfig {
            auth_agent: true,
            ..SshTransportConfig::localhost_test(PathBuf::from("/dev/null"), 1 << 20)
        };
        assert!(agent.prefers_russh_leg());

        // Password profile: russh leg (unchanged behaviour).
        let pw = SshTransportConfig {
            auth_password: Some(SecretString::from("pw".to_string())),
            ..SshTransportConfig::localhost_test(PathBuf::from("/dev/null"), 1 << 20)
        };
        assert!(pw.prefers_russh_leg());

        // Empty password is treated as no password; with no agent flag
        // the profile stays on the pubkey leg.
        let empty_pw = SshTransportConfig {
            auth_password: Some(SecretString::from(String::new())),
            ..SshTransportConfig::localhost_test(PathBuf::from("/dev/null"), 1 << 20)
        };
        assert!(!empty_pw.prefers_russh_leg());
    }

    #[test]
    fn host_key_policy_pinned_hex_is_lowercased() {
        let policy = SshHostKeyPolicy::pinned_hex("AABBCCdd");
        match policy {
            SshHostKeyPolicy::PinnedFingerprintSha256 { sha256_hex } => {
                assert_eq!(sha256_hex, "aabbccdd");
            }
            _ => panic!("expected pinned variant"),
        }
    }

    /// Verifies the core forced-termination fast path used by `cancel()` on Unix:
    /// a cloned `TcpStream` shares the same fd as the owned one, and
    /// `shutdown(Shutdown::Both)` from any thread immediately unblocks a blocking
    /// read on the other handle, so `cancel()` breaks a libssh2 read stuck inside
    /// the worker without waiting for a timeout.
    ///
    /// Unix-only: Winsock `shutdown()` does not reliably wake a concurrent blocking
    /// `recv()` on another thread, so this instant-unblock property does not hold on
    /// Windows. There, cancellation still works but is bounded by the worker's socket
    /// read timeout (`set_read_timeout(io_timeout_ms)`): the blocked read returns on
    /// timeout and the loop then observes the cancel flag. A prompt Windows unblock
    /// would need `CancelIoEx` / closing the socket; that is a responsiveness
    /// enhancement, not a correctness gap, so this fast-path test is gated to Unix.
    #[cfg(unix)]
    #[test]
    fn tcp_shutdown_from_other_thread_unblocks_read() {
        // Imported here and not at the top of the module: this is the only
        // reader of the four, and it is unix-only.
        use std::io::Read;
        use std::net::Shutdown;
        use std::time::{Duration, Instant};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        // Server side: accept, hold the socket, never write. The client's
        // read will block forever unless we tear the fd down.
        let _server = thread::spawn(move || {
            let (_socket, _peer) = listener.accept().unwrap();
            thread::sleep(Duration::from_secs(3));
        });

        let client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let cancel_handle = Arc::new(client.try_clone().unwrap());

        let started = Instant::now();
        let reader = thread::spawn(move || {
            let mut buf = [0u8; 32];
            let mut client = client;
            client.read(&mut buf)
        });

        // Brief pause to make sure the reader is parked inside read().
        thread::sleep(Duration::from_millis(50));
        cancel_handle.shutdown(Shutdown::Both).unwrap();

        let result = reader.join().unwrap();
        let elapsed = started.elapsed();
        // Either EOF (Ok(0)) or an I/O error: both prove the read was
        // unblocked by the shutdown. What must NOT happen is waiting out
        // the full 5s read timeout.
        if let Ok(n) = result {
            assert_eq!(n, 0, "unexpected bytes after shutdown");
        }
        assert!(
            elapsed < Duration::from_secs(2),
            "shutdown did not unblock the read in time: {elapsed:?}"
        );
    }

    // ---- Y-RSC.2: structured clean-EOF classification --------------------

    fn raw_stream_with_flag(cancelled: bool) -> super::SshRawStream {
        use std::sync::atomic::AtomicBool;
        let (sender, _receiver) = std::sync::mpsc::channel::<super::RawWorkerCommand>();
        // The receiver is dropped: these tests only exercise the error
        // mapping, never a live worker round-trip.
        super::SshRawStream {
            sender,
            cancel_flag: Arc::new(AtomicBool::new(cancelled)),
        }
    }

    #[test]
    fn raw_worker_clean_eof_maps_to_structured_clean_transport_eof() {
        let stream = raw_stream_with_flag(false);
        let err = stream.map_worker_error(super::RawWorkerError::CleanEof(
            "read_bytes: remote closed (exit 0): ".to_string(),
        ));
        assert!(err.is_clean_transport_eof());
        assert_eq!(
            err.kind,
            crate::aerorsync::types::AerorsyncErrorKind::TransportFailure
        );
        assert_eq!(err.detail, "read_bytes: remote closed (exit 0): ");
    }

    #[test]
    fn raw_worker_other_error_is_plain_transport_failure() {
        let stream = raw_stream_with_flag(false);
        let err = stream.map_worker_error(super::RawWorkerError::Other(
            "read_bytes: remote closed (exit 12): boom".to_string(),
        ));
        assert!(!err.is_clean_transport_eof());
        assert_eq!(
            err.kind,
            crate::aerorsync::types::AerorsyncErrorKind::TransportFailure
        );
    }

    #[test]
    fn raw_worker_error_after_cancel_maps_to_cancelled_even_for_clean_eof() {
        // Cancel precedence is pre-Y-RSC.2 behaviour: preserve it.
        let stream = raw_stream_with_flag(true);
        let err = stream.map_worker_error(super::RawWorkerError::CleanEof(
            "read_bytes: remote closed (exit 0): ".to_string(),
        ));
        assert_eq!(
            err.kind,
            crate::aerorsync::types::AerorsyncErrorKind::Cancelled
        );
        assert!(!err.is_clean_transport_eof());
    }

    // ---- Y-RSC.2: typed mutex-poison propagation -------------------------

    fn poisoned_transport() -> super::SshRemoteShellTransport {
        use super::SshTransportConfig;
        use std::path::PathBuf;
        let transport = super::SshRemoteShellTransport::new(SshTransportConfig::localhost_test(
            PathBuf::from("/dev/null"),
            1 << 20,
        ));
        let active = transport.active.clone();
        let _ = thread::spawn(move || {
            let _guard = active.lock().unwrap();
            panic!("poison the active-session mutex on purpose");
        })
        .join();
        assert!(transport.active.lock().is_err(), "mutex must be poisoned");
        transport
    }

    #[tokio::test]
    async fn cancel_on_poisoned_mutex_returns_typed_error_and_still_flags() {
        use super::RemoteShellTransport;
        use std::sync::atomic::Ordering;

        let transport = poisoned_transport();
        let err = transport
            .cancel()
            .await
            .expect_err("poisoned mutex must surface as a typed error, not a panic");
        assert_eq!(
            err.kind,
            crate::aerorsync::types::AerorsyncErrorKind::TransportFailure
        );
        assert!(err.detail.contains("poisoned"), "detail: {}", err.detail);
        // The cooperative cancel must have engaged before the failure.
        assert!(transport.cancel_flag.load(Ordering::SeqCst));
    }

    #[test]
    fn store_and_snapshot_active_return_typed_error_on_poisoned_mutex() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let tcp = TcpStream::connect(addr).unwrap();

        let transport = poisoned_transport();
        let (sender, _receiver) = std::sync::mpsc::channel();
        let store_err = transport
            .store_active(super::ActiveSession {
                sender,
                tcp: Arc::new(tcp),
            })
            .expect_err("store_active must not panic on poison");
        assert_eq!(
            store_err.kind,
            crate::aerorsync::types::AerorsyncErrorKind::TransportFailure
        );
        assert!(store_err.detail.contains("poisoned"));

        let snapshot_err = transport
            .snapshot_active()
            .expect_err("snapshot_active must not panic on poison");
        assert_eq!(
            snapshot_err.kind,
            crate::aerorsync::types::AerorsyncErrorKind::TransportFailure
        );
        assert!(snapshot_err.detail.contains("poisoned"));
    }

    #[test]
    fn snapshot_active_on_healthy_transport_is_none() {
        use super::SshTransportConfig;
        use std::path::PathBuf;
        let transport = super::SshRemoteShellTransport::new(SshTransportConfig::localhost_test(
            PathBuf::from("/dev/null"),
            1 << 20,
        ));
        let snapshot = transport
            .snapshot_active()
            .expect("healthy mutex snapshots fine");
        assert!(snapshot.is_none(), "no session was ever stored");
    }
}

#[cfg(test)]
mod host_key_decision_tests {
    use super::{decide_host_key, sha256_hex_of, SshHostKeyPolicy};
    use crate::aerorsync::types::AerorsyncErrorKind;

    const PINNED: &[u8] = b"ssh-ed25519 AAAA the key we trust";
    const IMPOSTOR: &[u8] = b"ssh-ed25519 AAAA somebody else entirely";

    fn pinned_to(key: &[u8]) -> SshHostKeyPolicy {
        SshHostKeyPolicy::PinnedFingerprintSha256 {
            sha256_hex: sha256_hex_of(key),
        }
    }

    /// The libssh2 twin of
    /// `pinned_host_key_rejects_a_different_server_key` on the russh leg.
    /// Both legs can serve the same profile, so a gap on either one is a
    /// gap in the claim, and this leg had no test at all because the
    /// decision used to be reachable only through a live `Session`.
    #[test]
    fn pinned_policy_rejects_a_host_key_we_did_not_pin() {
        assert!(
            decide_host_key(&pinned_to(PINNED), Some(PINNED)).is_ok(),
            "the pinned key must be accepted"
        );

        let err = decide_host_key(&pinned_to(PINNED), Some(IMPOSTOR))
            .expect_err("a server key we did not pin MUST be rejected");
        assert_eq!(
            err.kind,
            AerorsyncErrorKind::HostKeyRejected,
            "the rejection must carry the kind the fallback policy treats as a hard error, \
             otherwise a mismatch could be retried or silently downgraded"
        );
    }

    /// A peer that exposes no host key at all must be refused rather than
    /// waved through: "we could not check" is not "it checked out".
    #[test]
    fn pinned_policy_refuses_a_peer_that_exposes_no_host_key() {
        let err = decide_host_key(&pinned_to(PINNED), None)
            .expect_err("no host key with a pin configured must fail closed");
        assert_eq!(err.kind, AerorsyncErrorKind::HostKeyRejected);
    }

    /// Hex has two spellings, and a pin copied from a tool that emits
    /// uppercase must not lock the user out of their own server.
    #[test]
    fn pinned_policy_ignores_hex_case() {
        let policy = SshHostKeyPolicy::PinnedFingerprintSha256 {
            sha256_hex: sha256_hex_of(PINNED).to_ascii_uppercase(),
        };
        assert!(decide_host_key(&policy, Some(PINNED)).is_ok());
    }

    /// `AcceptAny` is the bootstrap hatch used before a fingerprint has
    /// been captured. Pinned so that staying permissive is a decision
    /// somebody has to edit this test to change.
    #[test]
    fn accept_any_passes_even_with_no_host_key() {
        assert!(decide_host_key(&SshHostKeyPolicy::AcceptAny, None).is_ok());
        assert!(decide_host_key(&SshHostKeyPolicy::AcceptAny, Some(IMPOSTOR)).is_ok());
    }

    #[test]
    fn raw_tcp_handle_is_shut_down_on_cancel_and_removed_on_drop() {
        use super::{RawTcpCleanupGuard, SshRemoteShellTransport, SshTransportConfig};
        use std::io::Read;
        use std::net::TcpStream;
        use std::path::PathBuf;
        use std::sync::atomic::Ordering;
        use std::sync::Arc;
        use std::thread;
        use std::time::Duration;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        #[cfg(unix)]
        let mut reader = client.try_clone().unwrap();

        let transport = SshRemoteShellTransport::new(SshTransportConfig::localhost_test(
            PathBuf::from("/dev/null"),
            1 << 20,
        ));
        let cancel_handle = transport.build_cancel_handle();
        let id = transport.next_raw_id.fetch_add(1, Ordering::SeqCst);
        transport
            .raw_tcps
            .lock()
            .unwrap()
            .push((id, Arc::new(client)));
        let guard = RawTcpCleanupGuard {
            id,
            raw_tcps: transport.raw_tcps.clone(),
        };

        let started = std::time::Instant::now();
        // On every OS (Windows included), shutting down the client socket sends
        // TCP FIN so the peer observes EOF immediately instead of timing out.
        let peer_thread = thread::spawn(move || {
            let mut buf = [0u8; 16];
            server.read(&mut buf)
        });
        // On Unix, `shutdown(Shutdown::Both)` also wakes a local thread blocked
        // in `read()` on a cloned fd immediately. On Windows, Winsock `shutdown`
        // does not wake a concurrent local blocking `recv()` (see the comment on
        // the Unix-gated shutdown test above), so the local-unblock check is
        // Unix-only while the peer-EOF and cleanup assertions run everywhere.
        #[cfg(unix)]
        let reader_thread = thread::spawn(move || {
            let mut buf = [0u8; 16];
            reader.read(&mut buf)
        });

        thread::sleep(Duration::from_millis(30));
        cancel_handle.cancel();

        let peer_res = peer_thread.join().expect("peer thread must not panic");
        let peer_elapsed = started.elapsed();
        assert!(
            peer_elapsed < Duration::from_secs(2),
            "shutdown must deliver FIN to peer before 5s timeout, elapsed={peer_elapsed:?}"
        );
        assert!(
            matches!(peer_res, Ok(0)),
            "peer must observe EOF after client shutdown, got {peer_res:?}"
        );

        #[cfg(unix)]
        {
            let res = reader_thread.join().expect("reader thread must not panic");
            let elapsed = started.elapsed();
            assert!(
                elapsed < Duration::from_secs(2),
                "shutdown must unblock read well before the 5s socket timeout, elapsed={elapsed:?}"
            );
            match res {
                Ok(0) => {}
                Err(e)
                    if !matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) => {}
                other => panic!("expected EOF or non-timeout shutdown error, got {other:?}"),
            }
        }
        drop(guard);
        assert!(
            transport.raw_tcps.lock().unwrap().is_empty(),
            "RawTcpCleanupGuard must remove the finished raw socket entry"
        );
    }

    #[test]
    fn connect_tcp_with_timeout_bounds_zero_budget() {
        use super::connect_tcp_with_timeout;
        use std::time::Duration;

        let err = connect_tcp_with_timeout("127.0.0.1", 1, Duration::ZERO)
            .expect_err("zero budget must time out immediately");
        assert_eq!(err.kind, AerorsyncErrorKind::TransportFailure);
        assert!(err.detail.contains("timed out"), "{err}");
    }

    #[test]
    fn connect_addrs_with_timeout_splits_budget_and_reaches_second_address() {
        use super::connect_addrs_with_timeout;
        use std::net::{SocketAddr, TcpListener, TcpStream};
        use std::time::{Duration, Instant};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let good_addr = listener.local_addr().unwrap();
        let stalled_addr: SocketAddr = "127.0.0.1:1".parse().unwrap();

        let total = Duration::from_secs(2);
        let mut seen = Vec::new();
        let started = Instant::now();
        let stream = connect_addrs_with_timeout(
            "dual-stack.test:22",
            &[stalled_addr, good_addr],
            started + total,
            total,
            |addr, slice| {
                seen.push((addr, slice));
                if addr == stalled_addr {
                    std::thread::sleep(slice);
                    Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "simulated stalled first address",
                    ))
                } else {
                    TcpStream::connect_timeout(&addr, slice)
                }
            },
        )
        .expect("second address must succeed within the shared budget");
        drop(stream);

        assert_eq!(seen.len(), 2, "both addresses must be tried: {seen:?}");
        assert_eq!(seen[0].0, stalled_addr);
        assert_eq!(seen[1].0, good_addr);
        assert!(
            seen[0].1 <= Duration::from_millis(1_100),
            "first address must receive half the budget, not the full 2s: {:?}",
            seen[0].1
        );
        assert!(
            seen[1].1 > Duration::ZERO && seen[1].1 < total,
            "second address must receive remaining share of the same deadline: {:?}",
            seen[1].1
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "shared deadline must stay bounded"
        );
    }

    #[test]
    fn connect_addrs_with_timeout_tries_nothing_past_the_deadline() {
        use super::connect_addrs_with_timeout;
        use std::time::{Duration, Instant};

        let mut tried = 0;
        let err = connect_addrs_with_timeout(
            "slow-lookup.test:22",
            &["127.0.0.1:1".parse().unwrap()],
            Instant::now(),
            Duration::from_secs(30),
            |_, _| {
                tried += 1;
                Err(std::io::Error::other("must not be tried"))
            },
        )
        .expect_err("a lookup that spent the budget leaves none to connect");
        assert!(err.detail.contains("timed out after 30000 ms"), "{err}");
        assert_eq!(tried, 0);
    }

    #[test]
    fn connect_tcp_for_config_supports_positive_and_zero_timeout() {
        use super::{connect_tcp_for_config, connect_tcp_with_timeout, SshTransportConfig};
        use std::net::TcpListener;
        use std::path::PathBuf;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_handle = std::thread::spawn(move || {
            for _ in 0..3 {
                let _ = listener.accept();
            }
        });

        let s1 = connect_tcp_with_timeout("127.0.0.1", port, Duration::from_secs(2))
            .expect("positive timeout must connect to local listener");
        drop(s1);

        let mut cfg = SshTransportConfig::localhost_test(PathBuf::from("/dev/null"), 1 << 20);
        cfg.port = port;
        cfg.connect_timeout_ms = 2_000;
        let s2 = connect_tcp_for_config(&cfg)
            .expect("connect_timeout_ms > 0 must connect via bounded helper");
        drop(s2);

        cfg.connect_timeout_ms = 0;
        let s3 = connect_tcp_for_config(&cfg)
            .expect("connect_timeout_ms == 0 must connect without explicit timeout");
        drop(s3);
        let _ = accept_handle.join();
    }

    /// A server that answers every command with `ok`, writes `words` on stderr
    /// and `done` on stdout when it is sent something, and keeps the channel open.
    /// With `mute` it never answers, and says there that it was sent something.
    /// With `ends` the command is over after its answer, with that status or
    /// without any.
    #[derive(Default)]
    struct AnswersAndStays {
        mute: Option<std::sync::Arc<tokio::sync::Notify>>,
        ends: Option<Option<u32>>,
    }

    impl russh::server::Handler for AnswersAndStays {
        type Error = russh::Error;

        async fn auth_publickey_offered(
            &mut self,
            _user: &str,
            _key: russh::server::PublicKeyOffer<'_>,
        ) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Accept)
        }

        async fn auth_publickey(
            &mut self,
            _user: &str,
            _key: russh::server::VerifiedPublicKey<'_>,
        ) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            _channel: russh::Channel<russh::server::Msg>,
            reply: russh::server::ChannelOpenHandle,
            _session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }

        async fn exec_request(
            &mut self,
            channel: russh::ChannelId,
            _command: &[u8],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            session.channel_success(channel)?;
            if self.mute.is_some() {
                return Ok(());
            }
            session.extended_data(channel, 1, b"noise\n".to_vec())?;
            session.data(channel, b"ok".to_vec())?;
            if let Some(status) = self.ends {
                if let Some(status) = status {
                    session.exit_status_request(channel, status)?;
                }
                session.eof(channel)?;
                session.close(channel)?;
            }
            Ok(())
        }

        async fn data(
            &mut self,
            channel: russh::ChannelId,
            _data: &[u8],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            if let Some(sent) = &self.mute {
                sent.notify_one();
                return Ok(());
            }
            session.extended_data(channel, 1, b"words\n".to_vec())?;
            session.data(channel, b"done".to_vec())
        }
    }

    /// A login with a key file on [`AnswersAndStays`], and what ends when its
    /// connection does.
    async fn answers_and_stays(
        dir: &std::path::Path,
        server: AnswersAndStays,
    ) -> (super::SshTransportConfig, tokio::task::JoinHandle<()>) {
        use super::SshTransportConfig;
        use russh::keys::{Algorithm, PrivateKey};
        use std::sync::Arc;
        let key = || PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519).unwrap();
        let key_path = dir.join("id_ed25519");
        let pem = key().to_openssh(russh::keys::ssh_key::LineEnding::LF);
        std::fs::write(&key_path, pem.unwrap().as_bytes()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let mut config = russh::server::Config::default();
        config.keys = vec![key()];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let connection = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let session = russh::server::run_stream(Arc::new(config), stream, server);
            let _ = session.await.expect("ssh session").await;
        });
        let mut login = SshTransportConfig::localhost_test(key_path, 1 << 20);
        login.port = port;
        assert!(!login.prefers_russh_leg(), "setup: this is for libssh2");
        (login, connection)
    }

    /// A confirmed upload does not wait for the command to end, and asks what it
    /// said so far: with no time to wait, libssh2 never looked at what had come.
    #[tokio::test]
    async fn what_has_come_is_read_without_waiting() {
        use crate::aerorsync::transport::{
            RawByteStream, RawRemoteShellTransport, RemoteShellTransport,
        };
        let dir = tempfile::tempdir().unwrap();
        let (login, _connection) = answers_and_stays(dir.path(), AnswersAndStays::default()).await;
        let transport = super::SshRemoteShellTransport::new(login);
        let request = crate::aerorsync::transport::RemoteExecRequest {
            program: "rsync".into(),
            args: Vec::new(),
            environment: Vec::new(),
        };
        let mut stream = transport.open_raw_stream(request).await.expect("a stream");
        assert_eq!(stream.read_bytes(16).await.unwrap(), b"ok");
        stream.set_stderr_aside().await;
        stream.write_bytes(b"go on").await.unwrap();
        assert_eq!(stream.read_bytes(16).await.unwrap(), b"done");
        let asked = std::time::Instant::now();
        let end = stream.wait_end(std::time::Duration::ZERO).await.unwrap();
        assert!(asked.elapsed() < std::time::Duration::from_secs(5));
        assert!(!end.is_known(), "{end:?}");
        assert_eq!(end.stderr_text(), "words");
        transport.cancel_handle().cancel();
    }

    /// A command that is over says how it ended only where libssh2 knows it, no
    /// matter whether a read came to its end first or the end was waited for. A
    /// status 0 may as well be one that never came.
    #[tokio::test]
    async fn an_end_without_a_status_is_not_known() {
        use crate::aerorsync::transport::{
            RawByteStream, RawRemoteShellTransport, RemoteExecRequest,
        };
        for (sent, known) in [(None, None), (Some(0), None), (Some(23), Some(23))] {
            for reads_first in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let server = AnswersAndStays {
                    ends: Some(sent),
                    ..Default::default()
                };
                let (login, _connection) = answers_and_stays(dir.path(), server).await;
                let transport = super::SshRemoteShellTransport::new(login);
                let request = RemoteExecRequest {
                    program: "rsync".into(),
                    args: Vec::new(),
                    environment: Vec::new(),
                };
                let mut stream = transport.open_raw_stream(request).await.expect("a stream");
                assert_eq!(stream.read_bytes(16).await.unwrap(), b"ok");
                if reads_first {
                    assert!(stream.read_bytes(16).await.is_err(), "{sent:?}");
                }
                let limit = std::time::Duration::from_secs(10);
                let end = stream.wait_end(limit).await.unwrap();
                assert_eq!(end.status, known, "{sent:?} {reads_first}");
                assert_eq!(end.is_known(), known.is_some(), "{sent:?} {reads_first}");
                assert_eq!(end.stderr_text(), "noise", "{sent:?} {reads_first}");
            }
        }
    }

    /// The greeting was sent, and the client has had the time to start reading.
    async fn waits_for_an_answer(sent: &tokio::sync::Notify) {
        sent.notified().await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }

    /// A file of a batch that is dropped in mid transfer leaves a session nobody
    /// can go on with: the batch is closed, also when its owner keeps it.
    #[tokio::test]
    async fn a_dropped_batch_file_closes_the_batch() {
        use crate::aerorsync::delta_transport_impl::AerorsyncDeltaTransport;
        use crate::aerorsync::types::TransferError;
        for upload in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let sent = std::sync::Arc::new(tokio::sync::Notify::new());
            let server = AnswersAndStays {
                mute: Some(sent.clone()),
                ..Default::default()
            };
            let (login, connection) = answers_and_stays(dir.path(), server).await;
            let local = dir.path().join("f.bin");
            std::fs::write(&local, vec![7u8; 4096]).unwrap();
            let batch = AerorsyncDeltaTransport::new(login, 1).open_batch().await;
            let batch = batch.expect("a batch");
            let transfer = || async {
                if upload {
                    batch.upload_file(&local, "/f.bin").await
                } else {
                    batch.download_file("/f.bin", &local).await
                }
            };
            tokio::select! {
                ended = transfer() => panic!("upload {upload}: {ended:?}"),
                () = waits_for_an_answer(&sent) => {}
            }
            tokio::time::timeout(std::time::Duration::from_secs(10), connection)
                .await
                .unwrap_or_else(|_| panic!("upload {upload}: the connection stayed"))
                .unwrap();
            let next = transfer().await;
            assert!(
                matches!(&next, Err(TransferError::Native { error, .. })
                    if error.kind == AerorsyncErrorKind::Cancelled),
                "upload {upload}: {next:?}"
            );
        }
    }

    /// A single transfer that is dropped while its worker waits for the server
    /// ends the connection, and the command on the server with it.
    #[tokio::test]
    async fn a_dropped_single_transfer_ends_its_connection() {
        use crate::aerorsync::delta_transport_impl::AerorsyncDeltaTransport;
        for upload in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let sent = std::sync::Arc::new(tokio::sync::Notify::new());
            let server = AnswersAndStays {
                mute: Some(sent.clone()),
                ..Default::default()
            };
            let (mut login, connection) = answers_and_stays(dir.path(), server).await;
            // libssh2 gives up on a read after the first of these.
            login.connect_timeout_ms = 60_000;
            login.io_timeout_ms = 60_000;
            let local = dir.path().join("f.bin");
            std::fs::write(&local, vec![7u8; 4096]).unwrap();
            let transport = AerorsyncDeltaTransport::new(login, 1);
            let transfer = async {
                if upload {
                    transport.upload_inner(&local, "/f.bin", None).await
                } else {
                    transport.download_inner("/f.bin", &local, None).await
                }
            };
            tokio::select! {
                ended = transfer => panic!("upload {upload}: {ended:?}"),
                () = waits_for_an_answer(&sent) => {}
            }
            assert!(!connection.is_finished(), "upload {upload}: setup");
            tokio::time::timeout(std::time::Duration::from_secs(10), connection)
                .await
                .unwrap_or_else(|_| panic!("upload {upload}: the connection stayed"))
                .unwrap();
        }
    }

    struct StallsChannelOpen {
        opened: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl russh::server::Handler for StallsChannelOpen {
        type Error = russh::Error;

        async fn auth_publickey_offered(
            &mut self,
            _user: &str,
            _key: russh::server::PublicKeyOffer<'_>,
        ) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Accept)
        }

        async fn auth_publickey(
            &mut self,
            _user: &str,
            _key: russh::server::VerifiedPublicKey<'_>,
        ) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            _channel: russh::Channel<russh::server::Msg>,
            _reply: russh::server::ChannelOpenHandle,
            _session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            if let Some(tx) = self.opened.take() {
                let _ = tx.send(());
            }
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            Ok(())
        }
    }

    #[tokio::test]
    async fn cancel_during_raw_channel_setup_returns_cancelled() {
        use super::{map_setup_error, SshRemoteShellTransport, SshTransportConfig};
        use crate::aerorsync::transport::{RawRemoteShellTransport, RemoteExecRequest};
        use russh::keys::{Algorithm, PrivateKey};
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        use std::time::Duration;

        // Direct unit coverage for exec() error mapping as well.
        let flag = AtomicBool::new(false);
        assert_eq!(
            map_setup_error(&flag, "exec rsync: eof".into()).kind,
            AerorsyncErrorKind::TransportFailure
        );
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            map_setup_error(&flag, "exec rsync: eof".into()).kind,
            AerorsyncErrorKind::Cancelled
        );

        let dir = tempfile::tempdir().unwrap();
        let client_key = PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519).unwrap();
        let key_path = dir.path().join("id_ed25519");
        let pem = client_key
            .to_openssh(russh::keys::ssh_key::LineEnding::LF)
            .unwrap();
        std::fs::write(&key_path, pem.as_bytes()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let host_key = PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519).unwrap();
        let config = Arc::new({
            let mut c = russh::server::Config::default();
            c.keys = vec![host_key];
            c
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (opened_tx, opened_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let session = russh::server::run_stream(
                config,
                stream,
                StallsChannelOpen {
                    opened: Some(opened_tx),
                },
            )
            .await;
            let _ = session.expect("ssh session").await;
        });

        let mut cfg = SshTransportConfig::localhost_test(key_path, 1 << 20);
        cfg.port = port;
        // Short libssh2 session timeout guarantees prompt unblock even on
        // Windows where Winsock shutdown() does not wake local blocking recv().
        cfg.connect_timeout_ms = 500;
        cfg.io_timeout_ms = 500;
        let transport = SshRemoteShellTransport::new(cfg);
        let cancel_handle = transport.build_cancel_handle();
        let open_task = tokio::spawn(async move {
            transport
                .open_raw_stream(RemoteExecRequest {
                    program: "rsync".into(),
                    args: vec!["--version".into()],
                    environment: Vec::new(),
                })
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), opened_rx)
            .await
            .expect("server must receive channel_open_session")
            .unwrap();
        cancel_handle.cancel();
        let err = match tokio::time::timeout(Duration::from_secs(5), open_task)
            .await
            .expect("open_raw_stream must unblock on cancel")
            .unwrap()
        {
            Ok(_) => panic!("cancelled channel setup must fail"),
            Err(e) => e,
        };
        assert_eq!(
            err.kind,
            AerorsyncErrorKind::Cancelled,
            "expected Cancelled, got {err}"
        );
    }
}
