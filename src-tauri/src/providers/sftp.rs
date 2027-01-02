//! SFTP Provider Implementation
//!
//! This module provides SFTP (SSH File Transfer Protocol) support using the russh crate.
//! Supports both password and SSH key-based authentication.
//!
//! Status: v1.3.0

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use super::checksum_matrix;
use super::scp::provider::ScpProvider;
use super::types::is_session_closed_error_message;
use super::{
    ChecksumCapability, ProviderConfig, ProviderError, ProviderTransferExecutorKind, ProviderType,
    RemoteEntry, SftpConfig, StorageProvider,
};
use crate::host_key_check::{known_hosts_name, saved_key_matches};
use crate::ssh_exec::ssh_exec_collect;
use async_trait::async_trait;
use russh::client::AuthResult;
use russh::client::{self, Config, Handle, Handler};
use russh::keys::{
    self, known_hosts, Algorithm, HashAlg, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate,
};
use russh::{compression, Preferred};
use russh_sftp::client::{RawSftpSession, SftpSession};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex as TokioMutex;
use tokio_util::sync::CancellationToken;

use super::multi_thread::{
    aerotmp_path_for, parallel_refused, report_download_fallback, run_concurrent_range_download,
    settle_range_attempt, share_progress, source_changed, ConcurrentRangeConfig,
    ConcurrentRangeOutcome, RangeMark, RangeSourceFingerprint, SegmentedRun, SegmentedTemp,
    AFTER_TRANSFER_READ_RETRY, FAILED_RANGE_DISCONNECT,
};

/// Apply the native transport's production metadata policy in one testable
/// choke point. Xattrs are a Unix capability; POSIX access ACL preservation
/// is intentionally Linux-only because the ACL backend hard-rejects other
/// platforms. Directory default ACL awaits recursive entries.
#[cfg(feature = "aerorsync")]
fn configure_aerorsync_metadata(
    transport: crate::aerorsync::delta_transport_impl::AerorsyncDeltaTransport,
) -> crate::aerorsync::delta_transport_impl::AerorsyncDeltaTransport {
    #[cfg(unix)]
    let transport = transport.with_xattrs(true);
    #[cfg(target_os = "linux")]
    let transport = transport.with_acls(true);
    transport
}

/// Hard cap on intra-file SFTP range streams (PD-SFTP-2), mirroring the S3
/// `MULTI_THREAD_MAX_STREAMS`. Each stream is a full independent SSH
/// connection from the pool, so the cap stays conservative; the live
/// benchmark in master 9.6.2 says where it pays.
const SFTP_MULTI_THREAD_MAX_STREAMS: usize = 16;
/// Independent SSH connections a multi-file job may hold (see
/// `transfer_executor_max_sessions`).
const SFTP_POOL_MAX_SESSIONS: u16 = 16;

/// Job-wide guardrails for read-ahead. The byte budget includes one chunk per
/// reader, one channel window, and the writer's current chunk. The handle cap
/// additionally bounds server-side state when small chunks would otherwise
/// permit a very large numeric window.
const SFTP_READAHEAD_JOB_BUFFER_BUDGET: u64 = 128 * 1024 * 1024;
const SFTP_READAHEAD_JOB_MAX_HANDLES: usize = 256;
/// What the SFTP read-ahead of the whole process may hold at once, in bytes:
/// every chunk it has asked for and not yet written out, over every download
/// and every connection. The window is sized per download, and a download
/// that writes slower than it reads holds about twice its window: the chunks
/// queued for the writer, and one more per reader waiting to queue its own
/// (16 MiB at the default window). Downloads in parallel each did that on
/// their own, so the budget above held for one file at a time: eight 64 MiB
/// files at once to a destination writing 100 MB/s peaked at 299 to 318 MB
/// of RSS, against 111 to 115 MB one at a time. A READ now takes its bytes
/// from this budget before it is sent and gives them back once its chunk is
/// written: the same eight files peaked at 203 to 218 MB, in the same 10.9 s
/// (Docker OpenSSH, three rounds, 2026-10-16).
///
/// 64 MiB is what eight downloads, the most the GUI runs at once, keep in
/// flight at the default window (8 x 32 x 256 KiB), so a download that
/// writes as fast as it reads is not held back by it: with 50 ms of delay
/// added, one file, eight files and the GUI's fast preset (eight streams of
/// 16) took the same time as without the budget. 128 MiB changed nothing
/// measurable: eight lagging downloads hold about that much.
const SFTP_READAHEAD_PROCESS_BUDGET: u32 = 64 * 1024 * 1024;

/// The bytes every SFTP read-ahead of the process shares (see
/// [`SFTP_READAHEAD_PROCESS_BUDGET`]), or a budget of its own in a test.
#[derive(Clone)]
struct ReadaheadBudget {
    permits: Arc<tokio::sync::Semaphore>,
    bytes: u32,
    /// The most bytes ever held at once.
    #[cfg(test)]
    peak: Arc<std::sync::atomic::AtomicU32>,
}

impl ReadaheadBudget {
    fn new(bytes: u32) -> Self {
        Self {
            permits: Arc::new(tokio::sync::Semaphore::new(bytes as usize)),
            bytes,
            #[cfg(test)]
            peak: Arc::new(std::sync::atomic::AtomicU32::new(0)),
        }
    }

    /// The budget of the process.
    fn process() -> &'static ReadaheadBudget {
        static BUDGET: std::sync::OnceLock<ReadaheadBudget> = std::sync::OnceLock::new();
        BUDGET.get_or_init(|| ReadaheadBudget::new(SFTP_READAHEAD_PROCESS_BUDGET))
    }

    /// Take `bytes` of the budget for one READ, waiting while other reads
    /// hold it; they come back when the permit drops, after the chunk is
    /// written. Never more than the whole budget, so a chunk larger than it
    /// is still read, alone.
    async fn take(
        &self,
        bytes: usize,
        cancel: &CancellationToken,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, ProviderError> {
        let wanted = u32::try_from(bytes)
            .unwrap_or(u32::MAX)
            .clamp(1, self.bytes);
        let permit = tokio::select! {
            _ = cancel.cancelled() => {
                return Err(ProviderError::TransferFailed(
                    SFTP_TRANSFER_CANCELLED.to_string(),
                ));
            }
            permit = Arc::clone(&self.permits).acquire_many_owned(wanted) => permit
                .map_err(|_| ProviderError::TransferFailed(
                    "SFTP read-ahead budget closed".to_string(),
                ))?,
        };
        #[cfg(test)]
        self.peak.fetch_max(
            self.bytes - self.permits.available_permits() as u32,
            Ordering::SeqCst,
        );
        Ok(permit)
    }
}
/// Read-ahead window used when nothing else asks for one. Measured on the
/// Hetzner lab SFTP over a 53 ms link with a 300 MiB file (2026-09-07):
/// serial reads 118 to 129 s, window 16: 38.8 s, window 32: 34.5 s, window
/// 64: 35.6 s, rclone 30 s. 32 is where the curve flattens; a bandwidth cap
/// still takes the serial loop, which owns the precise throttle.
const SFTP_READAHEAD_DEFAULT_WINDOW: usize = 32;
const SFTP_READAHEAD_MAX_WINDOW: usize = 1024;
/// The measured default window of one connection in bytes: 32 READs of the
/// 256 KiB default chunk.
const SFTP_READAHEAD_DEFAULT_BYTES: u64 = SFTP_READAHEAD_DEFAULT_WINDOW as u64 * 256 * 1024;
/// What the connections of one download share when nothing was asked: twice
/// the one-connection default, so one or two connections keep that default
/// and more connections split it.
const SFTP_READAHEAD_SHARED_BUDGET: u64 = 2 * SFTP_READAHEAD_DEFAULT_BYTES;
/// The least one connection of a segmented download keeps in flight when the
/// connections share the default budget: four 256 KiB READs.
const SFTP_READAHEAD_MIN_SHARED_BYTES: u64 = 4 * 256 * 1024;
/// The smallest chunk a read-ahead takes from the length of a server's first
/// reply (never above the configured chunk).
const SFTP_READAHEAD_MIN_LEARNED_CHUNK: u64 = 32 * 1024;

/// The default window as a budget for one download instead of a value for
/// each of its connections, counted in chunks of `chunk` bytes. Every READ in
/// flight holds a chunk-sized buffer here until its reply has been written
/// out, so the window per connection is what a segmented download keeps in
/// memory, times its connections. Each connection used to take the whole
/// default: four connections held 128 READs of 256 KiB, and a 300 MiB download
/// peaked at 142 to 151 MB of RSS, against 117 to 120 MB with 16 READs per
/// connection, as fast or faster in two rounds of three, and 102 to 106 MB with
/// 8, which was slower in most rounds (lab, 47 ms link, 2026-10-04). The budget
/// is in bytes, so a smaller chunk gets more READs for the same depth; never
/// fewer than two, below which there is no read-ahead at all.
fn shared_default_readahead_window(connections: usize, chunk: usize) -> usize {
    let per_connection = (SFTP_READAHEAD_SHARED_BUDGET / connections.max(1) as u64).clamp(
        SFTP_READAHEAD_MIN_SHARED_BYTES,
        SFTP_READAHEAD_DEFAULT_BYTES,
    );
    usize::try_from(per_connection / chunk.max(4096) as u64)
        .unwrap_or(usize::MAX)
        .max(2)
}

/// Default intra-file cutoff: below this a single SFTP stream is faster
/// than paying N SSH handshakes. Matches the S3 default (250 MiB) so the
/// `--multi-thread-cutoff` CLI flag behaves identically across backends.
const SFTP_MULTI_THREAD_CUTOFF_DEFAULT: u64 = 250 * 1024 * 1024;
/// Lower bound `set_multi_thread_download` enforces on the cutoff, also
/// exposed through `multi_thread_cutoff_floor` so the batch executor
/// applies the same bound as the single-file path.
const SFTP_MULTI_THREAD_CUTOFF_FLOOR: u64 = 1024 * 1024;

/// The SSH channel window this client grants the server, in bytes: what the
/// server may send on a channel before it waits for a WINDOW_ADJUST. russh
/// grants 2 MiB and tops the window up only once half of it is used, so one
/// connection kept about 1.1 MB in flight whatever the read-ahead asked for,
/// and the server's socket sat idle with room in both TCP windows (app
/// limited). Over 50 ms of added delay one connection read 128 MiB in 7.9 s,
/// where rclone took 5.3 to 5.5 s; with 8 MiB, what the default read-ahead
/// keeps in flight (32 READs of 256 KiB), it took 4.1 s (4 MiB: 4.8 s, 16
/// MiB: 4.5 to 4.6 s). Without added delay nothing changed, and neither did
/// memory (Docker OpenSSH, three rounds, 2026-10-16): the window bounds what
/// the server may send, and an SFTP download receives only the replies to the
/// READs it asked for, which the read-ahead window bounds.
const SFTP_SSH_CHANNEL_WINDOW: u32 = 8 * 1024 * 1024;

/// The SSH client configuration of every SFTP connection: the provider's own
/// and each one a pool, range or transfer worker dials.
///
/// Nagle's algorithm is off (`nodelay`; russh leaves it on). During a download
/// everything this side sends is small: READ requests, and the WINDOW_ADJUST
/// that lets the server send more. With Nagle on, each of them waits until the
/// previous small segment is acknowledged, and when the server has just run
/// out of data to send, nothing carries that acknowledgement back but its
/// delayed-ACK timer: the credit that would let it send again waits on the
/// pause it should end. Over the lab's slower, lossier path it changed nothing
/// measurable; over a faster one, a probe that set the same option from outside
/// the process roughly halved one connection's time (2026-10-04, 300 MiB).
fn sftp_ssh_client_config(timeout_secs: u64, preferred: Preferred) -> Config {
    let mut config = Config::default();
    config.inactivity_timeout = Some(std::time::Duration::from_secs(timeout_secs * 2));
    config.keepalive_interval = Some(std::time::Duration::from_secs(15)); // Send keepalive every 15s
    config.keepalive_max = 3; // Allow 3 missed keepalives before disconnect
    config.preferred = preferred;
    config.nodelay = true;
    config.window_size = SFTP_SSH_CHANNEL_WINDOW;
    config
}

/// What russh-sftp 4 answers a request whose reply can no longer come: its
/// session task ended with the transport and dropped the reply sender. 2.x
/// left such a request waiting until the transport watch ended it.
const SFTP_REPLY_SENDER_DROPPED: &str = "sender dropped";

/// Whether an SFTP error is russh-sftp's own [`SFTP_REPLY_SENDER_DROPPED`]:
/// exactly that text, or that text inside russh-sftp's `I/O: ` wrapper, which
/// it adds when the error passed through a `File` (a whole-file read). A
/// server status that only contains the phrase (a path such as
/// `/x/sender dropped`) is the server's answer. Declared limit: a `File`'s
/// READ, WRITE and CLOSE pass a server status on as its message alone, with no
/// status code in front, so a server whose whole status text is exactly the
/// phrase would read as a lost connection.
fn is_reply_sender_dropped(message: &str) -> bool {
    let mut message = message.trim();
    while let Some(inner) = message.strip_prefix("I/O: ") {
        message = inner;
    }
    message == SFTP_REPLY_SENDER_DROPPED
}

/// WRITEs one upload keeps in flight ([`sftp_client_config`]).
const MAX_WRITES_IN_FLIGHT: usize = 8;

/// The longest WRITE: the packet length russh-sftp defaults to.
const MAX_WRITE_LEN: u32 = 256 * 1024;

/// The most bytes of an upload the server may still have to apply when the
/// session ends. A resumed upload re-reads at least this much of the partial.
pub(crate) const MAX_UPLOAD_BYTES_IN_FLIGHT: u64 =
    MAX_WRITES_IN_FLIGHT as u64 * MAX_WRITE_LEN as u64;

/// The client settings every SFTP session of this provider runs with.
///
/// russh-sftp 4 changed the defaults this provider is tuned on: 16 WRITEs in
/// flight instead of 8, WRITEs cut at 32 KiB, and `File` reading up to 16
/// READs ahead. Kept as 2.x had them: 8 WRITEs in flight (the bound
/// [`SFTP_WRITE_ACK_BOUND`] is reasoned on), WRITEs as long as the packet and
/// the server's stated write length allow, one READ at a time on a `File`.
fn sftp_client_config() -> russh_sftp::client::Config {
    let defaults = russh_sftp::client::Config::default();
    russh_sftp::client::Config {
        max_concurrent_writes: MAX_WRITES_IN_FLIGHT,
        max_concurrent_reads: 1,
        max_write_packet_len: defaults.max_packet_len.min(MAX_WRITE_LEN),
        request_timeout_secs: SFTP_REQUEST_TIMEOUT_SECS,
        ..defaults
    }
}

/// Map a russh / russh-sftp / io error onto a [`ProviderError`].
///
/// The russh family does not type-tag transport-level failures (broken
/// pipe, channel torn down, EOF after server idle reaper); they all
/// surface as opaque `Display` strings nested inside the operation
/// error. We string-match those patterns and route them into
/// [`ProviderError::ConnectionLost`] so the command layer can attempt
/// a silent reconnect+replay. Anything else falls through to the
/// caller-supplied fallback variant (NotFound / TransferFailed /
/// ServerError / ...) preserving the previous behavior.
fn classify_russh_err(
    e: impl std::fmt::Display,
    fallback: impl FnOnce(String) -> ProviderError,
) -> ProviderError {
    let s = e.to_string();
    if is_session_closed_error_message(&s) || is_reply_sender_dropped(&s) {
        ProviderError::ConnectionLost(s)
    } else if is_request_timeout(&s) {
        ProviderError::Timeout
    } else {
        fallback(s)
    }
}

/// Map an error of a request that creates, opens for writing, writes or
/// closes a remote file, or looks at one to resume it. A request timeout
/// there is not a limit reached with nothing failed (exit 8): the request may
/// have reached the server, and a 0-byte or partial file may be left at the
/// remote path, so the transfer failed (exit 4, still retried). The message
/// keeps the word "timeout", which the CLI's worker batches read as a lost
/// session. Every other error is classified as [`classify_russh_err`] does,
/// a transfer failure where nothing more specific applies.
fn classify_russh_write_err(e: impl std::fmt::Display, context: &str) -> ProviderError {
    let fallback = |s: String| ProviderError::TransferFailed(format!("{context}: {s}"));
    match classify_russh_err(e, fallback) {
        ProviderError::Timeout => fallback(
            "the server did not answer in time (timeout); the remote file may be incomplete"
                .to_string(),
        ),
        other => other,
    }
}

/// The provider's SFTP session, with the signal that its transport ended.
///
/// russh-sftp 2.4 does not wake a request that waits for its reply when the
/// transport goes away: its reader stops, but the senders the replies would
/// have gone through stay registered in a map the session still owns, so
/// nothing answers them. Most requests carry the session's 10 s timeout. The
/// acknowledgement of a pipelined WRITE carries none, and an upload waits on
/// the oldest one before it sends more, so an upload in flight when the
/// server died or restarted waited forever (live: `docker restart` of the
/// server during `put -r`, killed by the timeout). The transfer loops race
/// their waits against `ended` instead ([`until_sftp_ends`]).
struct SftpChannel {
    session: SftpSession,
    ended: CancellationToken,
}

impl SftpChannel {
    /// The SFTP session over `stream`, watched ([`WatchedSftpStream`]).
    ///
    /// A stream that ends before the server's VERSION is [`NoSftp::Ended`]
    /// at once: russh-sftp's INIT would wait out its 10 s request timeout
    /// and report "Timeout".
    async fn open<S>(stream: S) -> Result<Self, SftpOpenError>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let ended = CancellationToken::new();
        let stream = WatchedSftpStream {
            inner: stream,
            ended: ended.clone(),
        };
        tokio::select! {
            biased;
            session = SftpSession::new_with_config(stream, sftp_client_config()) => match session {
                Ok(session) => Ok(Self { session, ended }),
                // INIT could not be sent or its answer never came because
                // the channel closed: the same end, seen by the writer or
                // the reader before the stream's own watch saw it.
                Err(e) if ended.is_cancelled() || handshake_lost_its_channel(&e) => {
                    Err(SftpOpenError::NoSftp(NoSftp::Ended))
                }
                Err(e) => Err(SftpOpenError::Sftp(e)),
            },
            () = ended.cancelled() => Err(SftpOpenError::NoSftp(NoSftp::Ended)),
        }
    }
}

/// Whether russh-sftp failed its handshake because the channel under it
/// closed: its writer's queue (`SendError`) or the reply it waited on
/// (`RecvError`) went with the channel. Any other failure (a timeout, a
/// status, a malformed VERSION) came from a server that did answer.
fn handshake_lost_its_channel(e: &russh_sftp::client::error::Error) -> bool {
    matches!(
        e,
        russh_sftp::client::error::Error::UnexpectedBehavior(m)
            if m.starts_with("SendError: ") || m.starts_with("RecvError: ")
    )
}

/// Why the server gave this connection no SFTP session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoSftp {
    /// The server refused the `sftp` subsystem request.
    Refused,
    /// The server accepted the request and ended the channel before the
    /// SFTP handshake: there is no SFTP server program behind the subsystem.
    /// OpenWrt's Dropbear runs `/usr/libexec/sftp-server`, which the stock
    /// image lacks, and the channel ends with exit status 127.
    Ended,
}

/// Why [`SftpChannel::open`] gave no session.
#[derive(Debug)]
enum SftpOpenError {
    NoSftp(NoSftp),
    Sftp(russh_sftp::client::error::Error),
}

impl std::fmt::Display for SftpOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSftp(NoSftp::Refused) => f.write_str("the server refused the SFTP subsystem"),
            Self::NoSftp(NoSftp::Ended) => {
                f.write_str("the server ended the SFTP subsystem before answering")
            }
            Self::Sftp(e) => write!(f, "{e}"),
        }
    }
}

/// Ask for the `sftp` subsystem on `channel` and wait for the server's
/// answer. russh sends the request and returns without waiting, and the
/// stream made from the channel drops a refusal, so a refused subsystem
/// used to surface as russh-sftp's 10 s "Timeout". `Ok(Err(_))` is a server
/// with no SFTP for this connection. A server that does not answer within
/// `wait` is an error, never a server without SFTP: PuTTY, and so WinSCP,
/// wait for the same answer before they go on.
///
/// On anything but `Ok(Ok(()))` the channel is closed here. A channel that
/// never goes through `into_stream` sends no close when dropped, so it would
/// stay open on the server for the rest of the connection, and a server
/// with a session limit (`MaxSessions`, 10 by default on OpenSSH) would
/// refuse the SCP or second SFTP channels beside it.
async fn request_sftp_subsystem(
    channel: &mut russh::Channel<client::Msg>,
    wait: std::time::Duration,
) -> Result<Result<(), NoSftp>, ProviderError> {
    let answer = ask_for_sftp_subsystem(channel, wait).await;
    if !matches!(answer, Ok(Ok(()))) {
        let _ = channel.close().await;
    }
    answer
}

async fn ask_for_sftp_subsystem(
    channel: &mut russh::Channel<client::Msg>,
    wait: std::time::Duration,
) -> Result<Result<(), NoSftp>, ProviderError> {
    channel.request_subsystem(true, "sftp").await.map_err(|e| {
        classify_russh_err(e, |s| {
            ProviderError::ConnectionFailed(format!("Failed to request SFTP subsystem: {s}"))
        })
    })?;
    tokio::time::timeout(wait, async {
        loop {
            match channel.wait().await {
                Some(russh::ChannelMsg::Success) => return Ok(()),
                Some(russh::ChannelMsg::Failure) => return Err(NoSftp::Refused),
                Some(
                    russh::ChannelMsg::Eof
                    | russh::ChannelMsg::Close
                    | russh::ChannelMsg::ExitStatus { .. }
                    | russh::ChannelMsg::ExitSignal { .. },
                )
                | None => return Err(NoSftp::Ended),
                Some(_) => {}
            }
        }
    })
    .await
    .map_err(|_| {
        ProviderError::ConnectionFailed(format!(
            "the server did not answer the SFTP subsystem request within {} s",
            wait.as_secs()
        ))
    })
}

impl std::ops::Deref for SftpChannel {
    type Target = SftpSession;

    fn deref(&self) -> &SftpSession {
        &self.session
    }
}

impl std::ops::DerefMut for SftpChannel {
    fn deref_mut(&mut self) -> &mut SftpSession {
        &mut self.session
    }
}

/// The stream under an [`SftpChannel`]: the first read that finds it ended or
/// failed, and the first write or flush that fails, cancel `ended`.
struct WatchedSftpStream<S> {
    inner: S,
    ended: CancellationToken,
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for WatchedSftpStream<S> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let room = buf.remaining();
        let before = buf.filled().len();
        let poll = std::pin::Pin::new(&mut this.inner).poll_read(cx, buf);
        let ended = match &poll {
            std::task::Poll::Ready(Ok(())) => room > 0 && buf.filled().len() == before,
            std::task::Poll::Ready(Err(_)) => true,
            std::task::Poll::Pending => false,
        };
        if ended {
            this.ended.cancel();
        }
        poll
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for WatchedSftpStream<S> {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let poll = std::pin::Pin::new(&mut this.inner).poll_write(cx, buf);
        if matches!(poll, std::task::Poll::Ready(Err(_))) {
            this.ended.cancel();
        }
        poll
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let poll = std::pin::Pin::new(&mut this.inner).poll_flush(cx);
        if matches!(poll, std::task::Poll::Ready(Err(_))) {
            this.ended.cancel();
        }
        poll
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// What a transfer wait cut short by the end of the transport reports. The
/// wording is one of `SESSION_CLOSED_NEEDLES`, so the command layer reads it
/// as a lost connection it may retry.
const SFTP_TRANSPORT_ENDED: &str = "SFTP session closed: the connection to the server ended";

/// One wait on the SFTP session that russh-sftp would not end if the
/// transport went away (see [`SftpChannel`]), ended as soon as it does.
async fn until_sftp_ends<T, E: From<std::io::Error>>(
    ended: &CancellationToken,
    wait: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, E> {
    tokio::select! {
        biased;
        result = wait => result,
        () = ended.cancelled() => Err(E::from(std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            SFTP_TRANSPORT_ENDED,
        ))),
    }
}

/// Closes a read handle without waiting on a transport that ended. The
/// `ended` token fires in russh-sftp's reader task before its writer drops the
/// request channel, so a CLOSE sent in that window registers a reply nobody
/// will send and waits out the session's 10 s; racing it ends it at once.
async fn close_sftp_file(file: russh_sftp::client::fs::File, ended: &CancellationToken) {
    let _ = until_sftp_ends(ended, file.close()).await;
}

/// How long an upload waits for the server to acknowledge its writes before
/// it gives the session up. It covers the case the end of the transport does
/// not: an SSH connection that still answers its keepalives while the SFTP
/// server behind it stopped answering. It leans toward patience. Writes go
/// out one WRITE at a time ([`SftpWriteBuffer`]) and russh-sftp keeps at most
/// 8 in flight, so a write waits for at most one acknowledgement and the close
/// for the 8 still in flight, about 2 MiB with OpenSSH's writes of just under
/// 256 KiB: only a link that cannot move that in five minutes (about 7 KB/s)
/// trips it, whatever `--buffer-size` is.
pub(super) const SFTP_WRITE_ACK_BOUND: std::time::Duration = std::time::Duration::from_secs(300);

/// How long an upload's size check keeps asking a server that answers before
/// it reports a verification failure.
const UPLOAD_VERIFY_WINDOW: std::time::Duration = std::time::Duration::from_secs(3);

/// The buffer between an upload's local file and its remote handle.
///
/// russh-sftp cuts what it is handed into WRITEs of at most the server's
/// write length (OpenSSH announces 261120 bytes, 1 KiB under 256 KiB, through
/// `limits@openssh.com`) and keeps at most 8 in flight on a handle. Handed a
/// whole buffer at a time, it sent the end of each buffer as a short WRITE:
/// the 256 KiB default went out as 261120 bytes plus 1024, half of the 8
/// slots carried 1 KiB, and an upload kept about 0.8 MB on the wire where
/// 2 MB fit. A 300 MiB upload to the lab over a 47 ms link took 18 to 24 s,
/// and 10 to 11.5 s with a buffer of exactly one WRITE (2026-10-03). So the
/// buffer hands over one WRITE at a time, learns the session's write length
/// from the first WRITE that comes back short, and reads more before what is
/// left is less than a whole WRITE: only the last WRITE of a file is short,
/// whatever the server's limit and the buffer size.
struct SftpWriteBuffer {
    buf: Vec<u8>,
    start: usize,
    end: usize,
    eof: bool,
    /// The session's write length, once a WRITE carried less than it was
    /// offered.
    max_write: Option<usize>,
}

impl SftpWriteBuffer {
    fn new(size: usize) -> Self {
        Self {
            buf: vec![0u8; size.max(1)],
            start: 0,
            end: 0,
            eof: false,
            max_write: None,
        }
    }

    /// Reads from `local` until the buffer is full or the file ends, when
    /// what is left would not make a whole WRITE (while the write length is
    /// not known, when nothing is left). Returns the bytes read.
    async fn refill<R>(&mut self, local: &mut R) -> std::io::Result<usize>
    where
        R: tokio::io::AsyncRead + Unpin,
    {
        use tokio::io::AsyncReadExt;
        let whole_write = self.max_write.unwrap_or(self.buf.len());
        if self.eof || self.end - self.start >= whole_write {
            return Ok(0);
        }
        self.buf.copy_within(self.start..self.end, 0);
        self.end -= self.start;
        self.start = 0;
        let mut read = 0;
        while self.end < self.buf.len() {
            let n = local.read(&mut self.buf[self.end..]).await?;
            if n == 0 {
                self.eof = true;
                break;
            }
            self.end += n;
            read += n;
        }
        Ok(read)
    }

    /// Whether every byte of the file went into a WRITE.
    fn is_done(&self) -> bool {
        self.eof && self.start == self.end
    }

    /// Hands the next WRITE to `file`, under [`until_sftp_acks`], and returns
    /// the bytes it carried.
    async fn write_next<W>(
        &mut self,
        file: &mut W,
        ended: &CancellationToken,
    ) -> std::io::Result<usize>
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        use tokio::io::AsyncWriteExt;
        let offered = self.end - self.start;
        let n = until_sftp_acks(ended, file.write(&self.buf[self.start..self.end])).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "the SFTP session took no bytes of a WRITE",
            ));
        }
        if n < offered {
            self.max_write = Some(self.max_write.map_or(n, |m| m.max(n)));
        }
        self.start += n;
        Ok(n)
    }
}

/// russh-sftp's per-request timeout outside an upload's writes: its default.
const SFTP_REQUEST_TIMEOUT_SECS: u64 = 10;

/// The per-request timeout while an upload sends its WRITEs: the longest
/// russh-sftp keeps (`u32::MAX` seconds), in effect none, as in 2.x. 4.x
/// gives every request its session timeout, counted once the request is on
/// the channel, and acknowledgements of the WRITEs before it do not restart
/// it: a WRITE sent behind 8 others waits for all of their replies. 10 s
/// failed every upload over a link slower than about 200 KB/s, and any finite
/// timer fails an upload that is slow for longer than it and still moving.
/// Every wait on a WRITE's acknowledgement is bounded by
/// [`SFTP_WRITE_ACK_BOUND`] instead ([`until_sftp_acks`]), which ends a
/// stalled upload as a lost connection.
const SFTP_WRITE_REQUEST_TIMEOUT_SECS: u64 = u32::MAX as u64;

/// Holds the session's request timeout at [`SFTP_WRITE_REQUEST_TIMEOUT_SECS`] while
/// an upload's WRITEs are sent, and puts it back on drop, on every exit. russh-sftp reads the timeout when it sends a request, and the
/// provider sends nothing else on this session meanwhile (`&mut self`).
struct UploadRequestTimeout<'a> {
    session: &'a SftpSession,
}

impl<'a> UploadRequestTimeout<'a> {
    fn raise(session: &'a SftpSession) -> Self {
        session.set_timeout(SFTP_WRITE_REQUEST_TIMEOUT_SECS);
        Self { session }
    }
}

impl Drop for UploadRequestTimeout<'_> {
    fn drop(&mut self) {
        self.session.set_timeout(SFTP_REQUEST_TIMEOUT_SECS);
    }
}

/// A wait on write acknowledgements (a write that fills the pipeline, the
/// close that drains it): ended by the end of the transport or, failing
/// that, by [`SFTP_WRITE_ACK_BOUND`]. A session that ran into the bound
/// cannot be trusted any more, so it counts as ended.
async fn until_sftp_acks<T>(
    ended: &CancellationToken,
    wait: impl std::future::Future<Output = std::io::Result<T>>,
) -> std::io::Result<T> {
    match tokio::time::timeout(SFTP_WRITE_ACK_BOUND, until_sftp_ends(ended, wait)).await {
        Ok(result) => result,
        Err(_) => {
            ended.cancel();
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "SFTP server acknowledged no write in {} s: operation timed out",
                    SFTP_WRITE_ACK_BOUND.as_secs()
                ),
            ))
        }
    }
}

/// Whether an SFTP error is russh-sftp's own request timeout (its display is
/// exactly `Timeout`): a reply that did not come within 10 s. It is a timeout,
/// not a lost connection: a live but slow server (a large directory listing, a
/// stat on a network filesystem) answers late and the session is still good,
/// while a transport that really ended is seen by `is_connected` and redialled
/// on the next call. `list` and `stat` used to report it as not found (exit 2),
/// `mkdir` and `delete` as a server error; as a timeout it is exit 8, retried.
/// Only the exact text counts: a server message that contains the word (a path
/// such as `/x/timeout.log`) is not one.
fn is_request_timeout(message: &str) -> bool {
    message.trim() == "Timeout"
}

/// Map a failed whole-file read. `SSH_FX_NO_SUCH_FILE` is the server saying
/// the file is not there, so it is `NotFound`, the answer every other provider
/// gives for a missing file; a caller that has to know a file is absent (the
/// AeroCrypt marker probe before a default-salt rebuild) cannot read that out
/// of a `TransferFailed`, which also covers a file that exists and could not be
/// read. Everything else is classified as [`classify_russh_err`] does.
fn classify_sftp_read_err(e: russh_sftp::client::error::Error) -> ProviderError {
    if let russh_sftp::client::error::Error::Status(status) = &e {
        if status.status_code == russh_sftp::protocol::StatusCode::NoSuchFile {
            return ProviderError::NotFound(format!("Failed to read file: {e}"));
        }
    }
    classify_russh_err(e, |s| {
        ProviderError::TransferFailed(format!("Failed to read file: {}", s))
    })
}

/// What a failed directory listing says, as far as its status alone can tell.
enum SftpListFailure {
    /// The status settles it.
    Decided(ProviderError),
    /// A status a server uses for more than one cause (`SSH_FX_FAILURE`,
    /// `SSH_FX_BAD_MESSAGE`, `SSH_FX_OP_UNSUPPORTED`, ...): OpenSSH reports a
    /// missing path as `NO_SUCH_FILE`, but a server that answers it with
    /// `FAILURE` would otherwise turn every "folder not there yet" into an
    /// error. Only a stat of the path can tell the two apart.
    Ambiguous(String),
}

/// Map a failed listing. Only `SSH_FX_NO_SUCH_FILE` is `NotFound`: a caller
/// that reads `NotFound` as "the folder is not there" (`rm --force`, which
/// ignores it, a bootstrap that creates the folder, a serve answering 404)
/// must never get it for a folder that exists and could not be read. A
/// permission denial is `PermissionDenied`, a lost session is reported as
/// one, and a timeout or a transport failure is classified as
/// [`classify_russh_err`] does.
fn classify_sftp_list_err(e: russh_sftp::client::error::Error) -> SftpListFailure {
    if let russh_sftp::client::error::Error::Status(status) = &e {
        let error = match status.status_code {
            russh_sftp::protocol::StatusCode::NoSuchFile => {
                ProviderError::NotFound(format!("Failed to list directory: {e}"))
            }
            russh_sftp::protocol::StatusCode::PermissionDenied => {
                ProviderError::PermissionDenied(format!("Failed to list directory: {e}"))
            }
            russh_sftp::protocol::StatusCode::ConnectionLost => {
                ProviderError::ConnectionLost(status.error_message.clone())
            }
            russh_sftp::protocol::StatusCode::NoConnection => ProviderError::NotConnected,
            _ => return SftpListFailure::Ambiguous(format!("Failed to list directory: {e}")),
        };
        return SftpListFailure::Decided(error);
    }
    SftpListFailure::Decided(classify_russh_err(e, |s| {
        ProviderError::ServerError(format!("Failed to list directory: {s}"))
    }))
}

/// Settle an [`SftpListFailure::Ambiguous`] listing with the answer of
/// `exists()` on the same path: a path the server says is not there is
/// `NotFound`, one that exists failed to list (`ServerError`), and a failed
/// check is that check's own error.
fn resolve_ambiguous_list_failure(
    message: String,
    exists: Result<bool, ProviderError>,
) -> ProviderError {
    match exists {
        Ok(false) => ProviderError::NotFound(message),
        Ok(true) => ProviderError::ServerError(message),
        Err(error) => error,
    }
}

/// Map `SftpSession::try_exists` onto [`StorageProvider::exists`].
///
/// russh-sftp converts `SSH_FX_NO_SUCH_FILE` into `Ok(false)` and returns
/// every other failure as `Err`. Absence stays `Ok(false)`; permission,
/// session and I/O failures stay `Err`, so a root under an unreadable
/// parent is a gap rather than a missing source.
fn map_sftp_try_exists(
    result: Result<bool, russh_sftp::client::error::Error>,
) -> Result<bool, ProviderError> {
    match result {
        Ok(exists) => Ok(exists),
        Err(russh_sftp::client::error::Error::Status(status))
            if status.status_code == russh_sftp::protocol::StatusCode::NoSuchFile =>
        {
            Ok(false)
        }
        Err(e) => Err(classify_sftp_exists_err(e)),
    }
}

fn classify_sftp_exists_err(e: russh_sftp::client::error::Error) -> ProviderError {
    classify_sftp_status_err(e, "Failed to check existence")
}

/// Map a failed stat of a path (`stat`, `size`, `cd`). Only
/// `SSH_FX_NO_SUCH_FILE` is `NotFound`, with the message it always had; every
/// other failure says what it is, as [`classify_sftp_status_err`] does. A
/// caller that reads `NotFound` as "nothing there" (a no-clobber check before
/// an upload, a resume offset, a delete that treats a missing path as done)
/// must never get it for a path that exists: on OpenSSH a stat is denied when
/// a parent folder cannot be traversed, and the path behind it is still there.
fn classify_sftp_metadata_err(e: russh_sftp::client::error::Error, context: &str) -> ProviderError {
    if let russh_sftp::client::error::Error::Status(status) = &e {
        if status.status_code == russh_sftp::protocol::StatusCode::NoSuchFile {
            return ProviderError::NotFound(e.to_string());
        }
    }
    classify_sftp_status_err(e, context)
}

/// A status a server uses for more than one cause, so it does not say on its
/// own whether the path exists (`FAILURE`, `BAD_MESSAGE`, `OP_UNSUPPORTED`).
fn is_ambiguous_sftp_status(e: &russh_sftp::client::error::Error) -> bool {
    matches!(
        e,
        russh_sftp::client::error::Error::Status(status) if matches!(
            status.status_code,
            russh_sftp::protocol::StatusCode::Failure
                | russh_sftp::protocol::StatusCode::BadMessage
                | russh_sftp::protocol::StatusCode::OpUnsupported
        )
    )
}

/// The parent folder and the last name of an absolute SFTP path, `None` for
/// the root.
fn split_sftp_parent(full_path: &str) -> Option<(&str, &str)> {
    let trimmed = full_path.trim_end_matches('/');
    let (parent, name) = trimmed.rsplit_once('/')?;
    if name.is_empty() {
        return None;
    }
    Some((if parent.is_empty() { "/" } else { parent }, name))
}

/// Settle an ambiguous stat failure with the listing of the parent folder: a
/// name the folder does not list is `NotFound`, so a server that answers a
/// missing path with `FAILURE` keeps working; a listed name, or a parent that
/// does not list either, keeps `classified`, the failure as it was.
fn resolve_ambiguous_stat_failure(
    classified: ProviderError,
    missing: String,
    name: &str,
    parent_names: Option<Vec<String>>,
) -> ProviderError {
    match parent_names {
        Some(names) if !names.iter().any(|n| n == name) => ProviderError::NotFound(missing),
        _ => classified,
    }
}

/// A failed stat of `full_path`, classified by [`classify_sftp_metadata_err`]
/// and, for an ambiguous status, settled by listing the parent folder
/// ([`resolve_ambiguous_stat_failure`]). The extra request runs only on that
/// failure path.
async fn classify_sftp_stat_failure(
    sftp: &SftpChannel,
    full_path: &str,
    e: russh_sftp::client::error::Error,
    context: &str,
) -> ProviderError {
    let ambiguous = is_ambiguous_sftp_status(&e);
    let missing = e.to_string();
    let classified = classify_sftp_metadata_err(e, context);
    if !ambiguous {
        return classified;
    }
    let Some((parent, name)) = split_sftp_parent(full_path) else {
        return classified;
    };
    let parent_names = until_sftp_ends(&sftp.ended, sftp.read_dir(parent))
        .await
        .ok()
        .map(|entries| entries.map(|entry| entry.file_name()).collect());
    resolve_ambiguous_stat_failure(classified, missing, name, parent_names)
}

/// A failed request about a path, other than "no such file": a permission
/// denial, a lost or absent session, and anything else as a `ServerError`
/// prefixed with `context` (a timeout or a closed session still classified by
/// [`classify_russh_err`]).
fn classify_sftp_status_err(e: russh_sftp::client::error::Error, context: &str) -> ProviderError {
    if let russh_sftp::client::error::Error::Status(status) = &e {
        match status.status_code {
            russh_sftp::protocol::StatusCode::PermissionDenied => {
                let message = if status.error_message.is_empty() {
                    status.status_code.to_string()
                } else {
                    status.error_message.clone()
                };
                return ProviderError::PermissionDenied(message);
            }
            russh_sftp::protocol::StatusCode::ConnectionLost => {
                return ProviderError::ConnectionLost(status.error_message.clone());
            }
            russh_sftp::protocol::StatusCode::NoConnection => {
                return ProviderError::NotConnected;
            }
            _ => {}
        }
    }
    classify_russh_err(e, |s| ProviderError::ServerError(format!("{context}: {s}")))
}

/// Shared, lock-protected handle to the underlying russh SSH session.
/// Used by sibling modules (e.g. rsync-over-SSH) to open additional channels
/// (exec, direct-tcpip) without re-authenticating.
pub type SharedSshHandle = Arc<TokioMutex<Handle<SshHandler>>>;

/// SSH Client Handler for server key verification.
///
/// Exposed as `pub` because [`SharedSshHandle`] (a public type alias in the same
/// module) names it, and clippy's `exported_private_dependencies` lint requires the
/// visibility levels to match. Callers outside this module don't construct or
/// manipulate it: they only hold the handle and pass it back through APIs that
/// expect `SharedSshHandle`.
pub struct SshHandler {
    /// The host being connected to (for known_hosts lookup)
    host: String,
    /// The port being connected to
    port: u16,
    /// CLI mode: auto-accept unknown hosts and save to known_hosts
    trust_unknown_hosts: bool,
    /// Shared slot populated on successful verification with the
    /// SHA-256 hex fingerprint (lowercase, colon-free) of the server
    /// host key's SSH-wire-encoded bytes. The native rsync path
    /// (`providers::sftp::delta_transport`) consumes this to pin its
    /// second SSH connection: U-02 closes the MITM hole that
    /// `SshHostKeyPolicy::AcceptAny` left open on the native leg.
    host_key_sha256_hex: Arc<std::sync::OnceLock<String>>,
    /// Why the host key was refused, for `connect` to report. russh turns
    /// every refusal into the same `UnknownKey` error, which says nothing
    /// about a key that changed: the CLI printed "Unknown server key (check
    /// hostname/port and verify the service is running)" for a possible
    /// man-in-the-middle, and retried it twice.
    host_key_refusal: Arc<std::sync::OnceLock<HostKeyRefusal>>,
}

/// Why [`SshHandler`] refused a server's host key.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HostKeyRefusal {
    /// known_hosts holds a different key for the host, at this line.
    Changed { line: usize },
    /// known_hosts holds no key for the host, and unknown keys are not trusted.
    NotSaved,
    /// known_hosts could not be checked.
    Unchecked(String),
}

impl HostKeyRefusal {
    /// The error of a connect refused for this reason: what happened, and
    /// what to do about it.
    fn into_error(self, host: &str, port: u16) -> ProviderError {
        // How known_hosts writes the host, which is what `ssh-keygen -R` takes.
        let name = known_hosts_name(host);
        let remove = |name: &str| {
            if port == 22 {
                format!("`ssh-keygen -R '{name}'`")
            } else {
                format!("`ssh-keygen -R '[{name}]:{port}'`")
            }
        };
        // A key saved by an older version is under the bracketed name.
        let commands = if name == host {
            remove(name)
        } else {
            format!("{} and {}", remove(name), remove(host))
        };
        ProviderError::HostKeyRejected(match self {
            Self::Changed { line } => format!(
                "{host}:{port} presented a different key from the one saved for it in \
                 ~/.ssh/known_hosts (line {line}). The server may have been reinstalled or \
                 given a new key, or the connection may be intercepted: confirm the new key \
                 with whoever runs the server, then remove the old one with \
                 {commands} and connect again"
            ),
            Self::NotSaved => format!(
                "{host}:{port} has no key saved in ~/.ssh/known_hosts yet. Check its \
                 fingerprint, then accept it in the app's connection dialog, or connect \
                 with --trust-host-key from the command line"
            ),
            Self::Unchecked(why) => format!(
                "the key of {host}:{port} could not be checked against \
                 ~/.ssh/known_hosts: {why}"
            ),
        })
    }
}

impl SshHandler {
    fn with_trust_and_slot(
        host: &str,
        port: u16,
        trust: bool,
        slot: Arc<std::sync::OnceLock<String>>,
        refusal: Arc<std::sync::OnceLock<HostKeyRefusal>>,
    ) -> Self {
        Self {
            host: host.to_string(),
            port,
            trust_unknown_hosts: trust,
            host_key_sha256_hex: slot,
            host_key_refusal: refusal,
        }
    }

    /// Refuse the server's key, recording why.
    fn refuse(&self, why: HostKeyRefusal) -> Result<bool, russh::Error> {
        let _ = self.host_key_refusal.set(why);
        Ok(false)
    }

    /// Compute the SHA-256 hex digest of the SSH-wire-encoded public
    /// key bytes, matching the layout that libssh2's
    /// `session.host_key()` returns on the other side of the native
    /// rsync connection. Returns `None` if the russh key encoding fails
    ///: in that case the native path will refuse to enable because
    /// the slot stays empty (secure default).
    fn compute_host_key_fingerprint_hex(key: &PublicKey) -> Option<String> {
        use sha2::{Digest, Sha256};
        let wire = key.to_bytes().ok()?;
        let digest = Sha256::digest(&wire);
        let mut hex = String::with_capacity(digest.len() * 2);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
        }
        Some(hex)
    }
}

/// Check a server's key against the ones saved in `~/.ssh/known_hosts`.
fn check_saved_host_key(host: &str, port: u16, key: &PublicKey) -> Result<bool, keys::Error> {
    #[cfg(test)]
    if let Some(path) = TEST_KNOWN_HOSTS.with_borrow(Clone::clone) {
        return saved_key_matches(host, |host| {
            known_hosts::check_known_hosts_path(host, port, key, &path)
        });
    }
    saved_key_matches(host, |host| known_hosts::check_known_hosts(host, port, key))
}

/// Save the key of a server trusted on first use in `~/.ssh/known_hosts`.
fn save_host_key(host: &str, port: u16, key: &PublicKey) -> Result<(), keys::Error> {
    let host = known_hosts_name(host);
    #[cfg(test)]
    if let Some(path) = TEST_KNOWN_HOSTS.with_borrow(Clone::clone) {
        return known_hosts::learn_known_hosts_path(host, port, key, path);
    }
    known_hosts::learn_known_hosts(host, port, key)
}

#[cfg(test)]
thread_local! {
    /// The known_hosts file of the test running on this thread, so that
    /// it neither reads nor writes the user's own.
    pub(crate) static TEST_KNOWN_HOSTS: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

impl Handler for SshHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        // russh 0.63 presents either a bare key or a host CERTIFICATE here.
        // The certificate arm is unreachable as this client is configured:
        // `Preferred::host_key_certificates` defaults to an empty list, so no
        // certificate algorithm is ever offered and a server cannot present
        // one. It is refused rather than left to a wildcard so that the answer
        // is a decision instead of an accident.
        //
        // Every client takes `host_key_certificates` from the default through
        // `ssh_client_config.rs`. AeroRsync's delta leg (`aerorsync_preferred`)
        // offers a prefix of the shared SFTP host-key list (omitting trailing
        // `ssh-rsa`), every one a plain-key algorithm. The arm goes live if the
        // shared policy fills that list, or if a `key` list gains a
        // `*-cert-v01@openssh.com` algorithm.
        //
        // WHOEVER ENABLES HOST CERTIFICATES MUST COME BACK TO ALL FOUR
        // HANDLERS FIRST. Filling that list makes this arm live, and accepting
        // a certificate is a trust
        // policy nobody has discussed: it would mean trusting a CA to vouch for
        // hosts, which is a different model from the known-hosts and pinned
        // fingerprint checks below. Refusing keeps today's behaviour exactly,
        // because today the case cannot arise.
        let server_public_key = match server_public_key {
            PublicKeyOrCertificate::PublicKey { key, .. } => key,
            PublicKeyOrCertificate::Certificate(_) => {
                tracing::warn!(
                    "SSH: refusing a host certificate; certificate algorithms are not offered \
                     by this client, so this should be unreachable"
                );
                return Ok(false);
            }
        };
        // Use russh's built-in known_hosts verification
        match check_saved_host_key(&self.host, self.port, server_public_key) {
            Ok(true) => {
                tracing::info!("SFTP: Host key verified for {}", self.host);
                // U-02 slot populate: native rsync path pins against
                // this fingerprint.
                if let Some(hex) = Self::compute_host_key_fingerprint_hex(server_public_key) {
                    let _ = self.host_key_sha256_hex.set(hex);
                }
                Ok(true)
            }
            Ok(false) => {
                if self.trust_unknown_hosts {
                    // CLI --trust-host-key mode: accept and learn
                    tracing::info!(
                        "SFTP: Auto-accepting host key for {} (--trust-host-key)",
                        self.host
                    );
                    if let Err(e) = save_host_key(&self.host, self.port, server_public_key) {
                        tracing::warn!("SFTP: Failed to save host key to known_hosts: {}", e);
                    }
                    if let Some(hex) = Self::compute_host_key_fingerprint_hex(server_public_key) {
                        let _ = self.host_key_sha256_hex.set(hex);
                    }
                    Ok(true)
                } else {
                    // SEC-P1-06: Host not in known_hosts: reject here.
                    // Frontend must call sftp_check_host_key + sftp_accept_host_key first.
                    tracing::warn!(
                        "SFTP: Host key for {} not pre-approved via TOFU dialog: rejecting",
                        self.host
                    );
                    self.refuse(HostKeyRefusal::NotSaved)
                }
            }
            Err(keys::Error::KeyChanged { line }) => {
                tracing::error!(
                    "SFTP: REJECTING connection to {} - host key changed at known_hosts line {} (possible MITM attack)",
                    self.host,
                    line
                );
                self.refuse(HostKeyRefusal::Changed { line })
            }
            Err(e) => {
                // SEC: Reject on unknown errors: do not silently accept.
                // Only TOFU (Ok(false)) should auto-accept; other errors may indicate
                // corrupted known_hosts or key format issues.
                tracing::error!(
                    "SFTP: REJECTING connection to {} - known_hosts verification error: {}",
                    self.host,
                    e
                );
                self.refuse(HostKeyRefusal::Unchecked(e.to_string()))
            }
        }
    }
}

/// Secure connection spec retained after `connect()` so the shared
/// transfer engine can re-dial N **independent** SSH+SFTP connections for
/// file-level parallelism (PD-SFTP-1).
///
/// This mirrors `FtpConnectionSpec` / `FtpManager::connection_spec()`:
/// `provider_connect` zeroizes the outer config password after the first
/// connect, so the provider must retain its own `SecretString` copy.
/// Holding credentials for the provider's lifetime is the exact security
/// posture FTP already ships. Secrets are only exposed (`ExposeSecret`)
/// at dial time, never on IPC or in logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SshAuthMethod {
    NoCredential,
    PrivateKey,
    Password,
    /// The password, answered to a keyboard-interactive prompt after the
    /// `password` method was refused. A redial repeats the same two steps;
    /// the delta login can only repeat `password`, so such a session gets
    /// no delta transport (its transfers use SFTP).
    PasswordKeyboardInteractive,
    /// The key and then the password on the same connection, as a server that
    /// asks for both wants them. The delta login gives one credential, so
    /// such a session gets no delta transport either.
    PrivateKeyAndPassword,
    /// The same, with the password taken only as the answer to a
    /// keyboard-interactive prompt.
    PrivateKeyAndKeyboardInteractive,
}

/// The refusal of a server that wants a credential when the profile has
/// none. One text for every site that can report it, so they cannot drift.
const NO_CREDENTIAL_CONFIGURED: &str =
    "The server requires a password or a private key, and neither is set";

fn select_auth_method(
    config: &SftpConfig,
    pinned: Option<SshAuthMethod>,
    none_accepted: bool,
) -> Result<SshAuthMethod, ProviderError> {
    if let Some(method) = pinned {
        if method == SshAuthMethod::NoCredential && !none_accepted {
            return Err(ProviderError::TargetChanged);
        }
        return Ok(method);
    }
    if none_accepted {
        Ok(SshAuthMethod::NoCredential)
    } else if config.private_key_path.is_some() {
        Ok(SshAuthMethod::PrivateKey)
    } else if config.password.is_some() {
        Ok(SshAuthMethod::Password)
    } else {
        Err(ProviderError::AuthenticationFailed(
            NO_CREDENTIAL_CONFIGURED.to_string(),
        ))
    }
}

#[derive(Clone)]
pub struct SftpConnectionSpec {
    /// Parsed key used by the original login. Pool re-dials never reopen a
    /// mutable key path and silently authenticate as another principal.
    pinned_private_key: Option<Arc<keys::PrivateKey>>,
    /// SHA-256 fingerprint (`SHA256:` form) of that key's public half,
    /// recorded at the first login and kept across re-dials. A delta
    /// transport offers the pinned key only while it still matches this.
    pinned_key_sha256: Option<String>,
    pinned_auth_method: Option<SshAuthMethod>,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: Option<secrecy::SecretString>,
    pub private_key_path: Option<String>,
    pub key_passphrase: Option<secrecy::SecretString>,
    pub initial_path: Option<String>,
    pub timeout_secs: u64,
    /// SHA-256 hex of the host key accepted by the first connect. Pool
    /// re-dials verify the new connection's key against this (defense in
    /// depth on top of `known_hosts`), same posture as the U-02 rsync pin.
    pub pinned_host_key_sha256: Option<String>,
    /// The profile's SCP fallback choice: a worker whose server refuses the
    /// subsystem goes on over SCP only if the primary was allowed to.
    pub scp_fallback: bool,
}

impl SftpConnectionSpec {
    /// Rebuild an `SftpConfig` for an independent worker. `trust_unknown_hosts`
    /// is forced to `false`: a pooled re-dial must never TOFU, the host key
    /// is already in `known_hosts` from the first connect.
    fn to_config(&self) -> SftpConfig {
        SftpConfig {
            host: self.host.clone(),
            port: self.port,
            username: self.username.clone(),
            password: self.password.clone(),
            private_key_path: self.private_key_path.clone(),
            key_passphrase: self.key_passphrase.clone(),
            initial_path: self.initial_path.clone(),
            timeout_secs: self.timeout_secs,
            trust_unknown_hosts: false,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum SftpReadaheadSetting {
    #[default]
    LegacyEnvironment,
    Disabled,
    Window(usize),
}

impl SftpReadaheadSetting {
    fn from_explicit(window: Option<usize>) -> Self {
        match window.and_then(normalize_sftp_readahead_window) {
            Some(window) => Self::Window(window),
            None => Self::Disabled,
        }
    }

    fn requested_window_from(self, legacy_raw: Option<&str>) -> Option<usize> {
        match self {
            // Nothing asked: read ahead by default. An explicit value in the
            // environment still wins, including an explicit "off"; the
            // single-stream SFTP download was one 256 KiB read per round trip
            // without it (see `SFTP_READAHEAD_DEFAULT_WINDOW`).
            Self::LegacyEnvironment => match legacy_raw {
                None => Some(SFTP_READAHEAD_DEFAULT_WINDOW),
                Some(raw) => parse_sftp_readahead_window(Some(raw)),
            },
            Self::Disabled => None,
            Self::Window(window) => Some(window),
        }
    }

    fn requested_window(self) -> Option<usize> {
        match self {
            Self::LegacyEnvironment => {
                self.requested_window_from(std::env::var("AEROFTP_SFTP_READAHEAD").ok().as_deref())
            }
            Self::Disabled | Self::Window(_) => self.requested_window_from(None),
        }
    }

    /// The window, in chunks of `chunk` bytes, each of the `connections` of
    /// one segmented download asks for. Nothing asked: the measured default
    /// is a budget for the whole download, which its connections share (see
    /// [`shared_default_readahead_window`]). Anything asked (CLI, preset, GUI
    /// or the environment) is a per-connection value and stays as asked.
    fn requested_window_per_connection_from(
        self,
        legacy_raw: Option<&str>,
        connections: usize,
        chunk: usize,
    ) -> Option<usize> {
        match (self, legacy_raw) {
            (Self::LegacyEnvironment, None) => {
                Some(shared_default_readahead_window(connections, chunk))
            }
            _ => self.requested_window_from(legacy_raw),
        }
    }

    fn requested_window_per_connection(self, connections: usize, chunk: usize) -> Option<usize> {
        match self {
            Self::LegacyEnvironment => self.requested_window_per_connection_from(
                std::env::var("AEROFTP_SFTP_READAHEAD").ok().as_deref(),
                connections,
                chunk,
            ),
            Self::Disabled | Self::Window(_) => {
                self.requested_window_per_connection_from(None, connections, chunk)
            }
        }
    }

    /// Whether a download reads ahead with the shared default rather than a
    /// window that was asked for.
    fn uses_shared_default_from(self, legacy_raw: Option<&str>) -> bool {
        matches!((self, legacy_raw), (Self::LegacyEnvironment, None))
    }

    fn uses_shared_default(self) -> bool {
        match self {
            Self::LegacyEnvironment => self
                .uses_shared_default_from(std::env::var("AEROFTP_SFTP_READAHEAD").ok().as_deref()),
            Self::Disabled | Self::Window(_) => false,
        }
    }
}

/// SFTP Provider
///
/// Provides secure file transfer over SSH using the SFTP protocol.
/// The OpenSSH extension that gives SFTP the replace semantics POSIX has and
/// plain SFTP does not.
///
/// `SSH_FXP_RENAME` in SFTP protocol 3 is specified to FAIL when the
/// destination already exists, and a server answers it with a bare
/// `SSH_FX_FAILURE` that says nothing else. So every caller that publishes a
/// staged temporary over a live file failed, on every server: the CLI and MCP
/// `edit`, the AeroCrypt marker publish, the crypt configuration writes. G119.
/// The control that settled it: the same overwrite, on the same server in the
/// same minute, succeeds through OpenSSH's own `sftp` client, because that
/// client sends this extension.
const POSIX_RENAME_EXTENSION: &str = "posix-rename@openssh.com";

/// The `posix-rename@openssh.com` payload: two SSH strings, old then new.
///
/// Wire-identical to `hardlink@openssh.com`, whose `HardlinkExtension` in
/// russh-sftp would encode it just as well. A named struct is used instead so
/// the packet that goes out says what it is.
#[derive(serde::Serialize)]
struct PosixRenamePayload {
    oldpath: String,
    newpath: String,
}

/// What one connection knows about [`POSIX_RENAME_EXTENSION`].
///
/// `SftpSession` keeps both the advertised extension map and `extended()` to
/// itself, so the answer has to come from a `RawSftpSession` of our own, on a
/// second channel. It is opened lazily, on the first rename that finds its
/// destination occupied, so a connection that never replaces a file never
/// pays for it, and the answer is remembered so a server without the
/// extension does not cost a channel per attempt.
enum PosixRenameSupport {
    /// Not asked yet on this connection.
    Unasked,
    /// Advertised, and this session performs it.
    Available(Box<RawSftpSession>),
    /// Not advertised by this server.
    Absent,
}

/// A session of the read-ahead's own, on a second channel of the connection.
///
/// `SftpSession` reads a file only through `File`, which keeps one READ in
/// flight and copies the reply into a buffer the caller allocated before the
/// READ went out. The read-ahead therefore kept its depth with one handle per
/// READ in flight, each holding a chunk-sized buffer for the whole round trip:
/// at the default depth, four connections held 33 MB of buffers waiting for
/// bytes (heaptrack, lab, 2026-10-04). On this session the READs go out on one
/// handle and every reply lands in a buffer of its own, allocated when its
/// bytes arrive, so what the read-ahead holds is what came back and is not
/// written yet.
struct ReadaheadSession {
    raw: RawSftpSession,
    /// The longest READ to ask for: what `File` asks for on the main session
    /// (the server's stated read length, else the packet length less the READ
    /// reply's header).
    max_read_len: usize,
    /// Cancelled when this channel's stream ends ([`WatchedSftpStream`]).
    ended: CancellationToken,
}

impl ReadaheadSession {
    /// The session over `stream`, negotiated as `SftpSession::new` does: the
    /// limits extension, when the server states it, sets the READ length.
    async fn open<S>(stream: S) -> Result<Self, russh_sftp::client::error::Error>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let ended = CancellationToken::new();
        let mut raw = RawSftpSession::new_with_config(
            WatchedSftpStream {
                inner: stream,
                ended: ended.clone(),
            },
            sftp_client_config(),
        );
        let version = raw.init().await?;
        let mut packet_len = russh_sftp::client::Config::default().max_packet_len;
        let mut read_len = None;
        if version
            .extensions
            .get(russh_sftp::extensions::LIMITS)
            .is_some_and(|v| v == "1")
        {
            let limits = russh_sftp::client::rawsession::Limits::from(raw.limits().await?);
            raw.set_limits(limits);
            read_len = limits.read_len;
            if let Some(stated) = limits.packet_len {
                packet_len = u32::try_from(stated).unwrap_or(u32::MAX).min(packet_len);
            }
        }
        // As `File` does: 13 bytes of the packet go to the READ reply's frame
        // and header, and a stated read length never exceeds what is left.
        let packet_read_len = u64::from(packet_len.saturating_sub(SFTP_READ_REPLY_OVERHEAD));
        let max_read_len = read_len.unwrap_or(packet_read_len).min(packet_read_len);
        Ok(Self {
            raw,
            max_read_len: usize::try_from(max_read_len).unwrap_or(usize::MAX),
            ended,
        })
    }
}

/// What one connection knows about its [`ReadaheadSession`].
///
/// Opened on the first read-ahead and kept for the next ones, so a connection
/// pays for the channel once. A server may refuse a second channel (sshd's
/// `MaxSessions 1`, some appliances): the answer is remembered and the
/// read-ahead reads on handles of the main session, as before this session.
enum ReadaheadSupport {
    /// Not opened yet on this connection.
    Unasked,
    /// Open, and shared by the downloads of this connection.
    Available(Arc<ReadaheadSession>),
    /// This server refused it.
    Absent,
}

/// Test-only: opens a [`ReadaheadSession`] where there is no SSH connection to
/// open a channel on (the in-memory servers of the tests).
#[cfg(test)]
type ReadaheadOpener = Arc<
    dyn Fn() -> futures_util::future::BoxFuture<'static, Result<ReadaheadSession, ProviderError>>
        + Send
        + Sync,
>;

/// What an upload by delta may do with its destination
/// ([`SftpProvider::delta_upload_target`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeltaUploadTarget {
    /// Nothing is there, or a regular file.
    Delta,
    /// Only the ordinary upload does the right thing with what is there.
    Ordinary(&'static str),
    /// No upload may touch what is there.
    Refused(&'static str),
}

pub struct SftpProvider {
    config: SftpConfig,
    /// SSH connection handle (shared so rsync-over-SSH can open exec channels on the same session).
    ssh_handle: Option<SharedSshHandle>,
    /// This SSH session's key in the delta probe cache: made with
    /// `ssh_handle`, dropped with it, which removes the session's verdict
    /// (`delta_sync_rsync::DeltaSessionKey`).
    delta_session: Option<crate::delta_sync_rsync::DeltaSessionKey>,
    /// SFTP session for file operations
    sftp: Option<SftpChannel>,
    /// Current working directory
    current_dir: String,
    /// Home directory (resolved on connect)
    home_dir: String,
    /// Download speed limit in bytes/sec (0 = unlimited)
    download_limit_bps: u64,
    /// Upload speed limit in bytes/sec (0 = unlimited)
    upload_limit_bps: u64,
    /// SSH compression enabled (zlib@openssh.com)
    compression_enabled: bool,
    /// Buffer size for download/upload (default: 32 KB)
    buffer_size: usize,
    /// Shared slot populated by [`SshHandler`] during `check_server_key`
    /// with the SHA-256 hex fingerprint of the accepted host key. The
    /// native rsync transport reuses this fingerprint to pin its own
    /// SSH connection (U-02) so the fresh TCP socket it opens for
    /// `aerorsync_serve` does not skip host-key verification.
    host_key_sha256_hex: Arc<std::sync::OnceLock<String>>,
    /// Secure connection spec for re-dialling independent pool sessions.
    /// `Some` once captured: either at the end of a successful `connect()`
    /// (before `provider_connect` zeroizes the outer config) or when this
    /// provider was produced by `clone_for_transfer()` as a not-yet-
    /// connected pool worker.
    connection_spec: Option<SftpConnectionSpec>,
    /// Intra-file parallel streams (PD-SFTP-2). `1` (default) disables it:
    /// the single-stream path stays the only behaviour. `>= 2` enables a
    /// chunked range download over N independent SSH connections for files
    /// at/above `multi_thread_cutoff`. Set via `set_multi_thread_download`
    /// (CLI `--multi-thread-streams`).
    multi_thread_streams: usize,
    /// What the last `download` read, see `DownloadTime`.
    download_time: super::multi_thread::DownloadTime,
    /// Whether the host is still asked for a hash on this session.
    host_hash: HostHashMemory,
    /// File size at/above which intra-file parallelism engages.
    multi_thread_cutoff: u64,
    /// Per-provider read-ahead selection. The legacy environment is consulted
    /// only while this remains unspecified; GUI/CLI configuration replaces it
    /// with an isolated explicit value.
    sftp_readahead: SftpReadaheadSetting,
    /// What this connection knows about `posix-rename@openssh.com`; see
    /// [`PosixRenameSupport`]. Deliberately NOT carried over by
    /// `clone_for_transfer`: a pool worker dials its own connection, so it
    /// must ask its own server rather than inherit an answer about another.
    posix_rename: PosixRenameSupport,
    /// The read-ahead's own session on this connection, see
    /// [`ReadaheadSupport`]. Behind a lock because the range workers of a
    /// segmented download hold the provider shared. Like `posix_rename`, NOT
    /// carried over by `clone_for_transfer`: a pool worker dials its own
    /// connection.
    readahead_session: TokioMutex<ReadaheadSupport>,
    /// Test-only, see [`ReadaheadOpener`].
    #[cfg(test)]
    readahead_opener: Option<ReadaheadOpener>,
    /// Test-only hook. Production never cancels this token; read-ahead used
    /// to watch a local `CancellationToken::new()` that no caller cancelled.
    /// Each download replaces the token in the slot, so two concurrent
    /// downloads on the same instance leave the slot watching only the later
    /// one. Arc+Mutex so a test can cancel without holding `&mut self`.
    transfer_cancel: Arc<std::sync::Mutex<CancellationToken>>,
    /// Test-only hook. When true, the next read-ahead writer iteration fails
    /// after the remote opens, so a test can count CLOSE on that exit.
    /// Production never sets it. Per-instance so parallel tests do not share
    /// one process-wide flag.
    fail_readahead_write: Arc<AtomicBool>,
    /// Set by `resume_download` for the download it runs, and taken by that
    /// download as it starts, so it never outlives the call: in place, an
    /// explicit resume goes on from the destination, where a plain download
    /// starts from zero (see `ResumableFile::open`).
    resume_in_place: bool,
    /// Whether a server with no SFTP is reached over SCP on the same
    /// connection (WinSCP's default, "SFTP with SCP fallback"). On by
    /// default; a profile turns it off with `allow_scp_fallback=false`.
    scp_fallback: bool,
    /// Set while this connection runs in SCP mode: every operation goes to
    /// it, and every capability is its answer.
    scp: Option<Box<ScpProvider>>,
}

impl SftpProvider {
    pub fn new(config: SftpConfig) -> Self {
        Self {
            config,
            ssh_handle: None,
            delta_session: None,
            sftp: None,
            current_dir: "/".to_string(),
            home_dir: "/".to_string(),
            download_limit_bps: 0,
            upload_limit_bps: 0,
            compression_enabled: false,
            // 256 KiB is the sweet spot for SFTP throughput on modern links:
            // 32 KiB caps loopback at ~35 MB/s, 256 KiB reaches ~65 MB/s,
            // and 1 MiB only adds another ~5 MB/s while wasting RAM. OpenSSH
            // (>=8) and russh-sftp both negotiate packet sizes well above 32K
            // in practice. Override per-call with --chunk-size / --buffer-size.
            buffer_size: 256 * 1024,
            host_key_sha256_hex: Arc::new(std::sync::OnceLock::new()),
            connection_spec: None,
            download_time: Default::default(),
            host_hash: HostHashMemory::default(),
            multi_thread_streams: 1,
            multi_thread_cutoff: SFTP_MULTI_THREAD_CUTOFF_DEFAULT,
            sftp_readahead: SftpReadaheadSetting::LegacyEnvironment,
            posix_rename: PosixRenameSupport::Unasked,
            readahead_session: TokioMutex::new(ReadaheadSupport::Unasked),
            #[cfg(test)]
            readahead_opener: None,
            transfer_cancel: Arc::new(std::sync::Mutex::new(CancellationToken::new())),
            fail_readahead_write: Arc::new(AtomicBool::new(false)),
            resume_in_place: false,
            scp_fallback: true,
            scp: None,
        }
    }

    /// Whether a server with no SFTP may be reached over SCP instead.
    pub fn set_scp_fallback(&mut self, allowed: bool) {
        self.scp_fallback = allowed;
    }

    /// True while this connection runs in SCP mode because its server has no
    /// SFTP.
    pub fn in_scp_mode(&self) -> bool {
        self.scp.is_some()
    }

    /// Whether `provider` is an SFTP connection that went on over SCP,
    /// looking through an AeroCrypt overlay: the overlay answers
    /// `as_any_mut` for itself, so a direct downcast misses the SFTP below.
    pub fn went_on_over_scp(provider: &mut dyn StorageProvider) -> bool {
        crate::crypt_overlay_provider::concrete_provider_mut(provider)
            .as_any_mut()
            .downcast_mut::<SftpProvider>()
            .is_some_and(|sftp| sftp.in_scp_mode())
    }

    /// The server gave no SFTP after a verified host key and an accepted
    /// login: go on in SCP mode on the same connection, as WinSCP does by
    /// default, unless the profile turned the fallback off. A timeout, a
    /// transport error or a refused login never gets here.
    async fn continue_in_scp_mode(
        &mut self,
        handle: SharedSshHandle,
        no_sftp: NoSftp,
    ) -> Result<(), ProviderError> {
        let host = self.config.host.clone();
        let why = match no_sftp {
            NoSftp::Refused => "refused the SFTP subsystem",
            NoSftp::Ended => "has no SFTP server program (the SFTP subsystem ended at once)",
        };
        let close = |handle: SharedSshHandle| async move {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async move {
                let guard = handle.lock().await;
                let _ = guard
                    .disconnect(russh::Disconnect::ByApplication, "", "en")
                    .await;
            })
            .await;
        };
        if !self.scp_fallback {
            close(handle).await;
            // Not a connection failure: the server answered, it has no SFTP.
            return Err(ProviderError::NotSupported(format!(
                "{host} {why}. Install an SFTP server on it (on OpenWrt: \
                 openssh-sftp-server), or allow the SCP fallback in the connection settings"
            )));
        }
        // The SCP provider never dials: it gets the settings without secrets.
        let config = SftpConfig {
            password: None,
            private_key_path: None,
            key_passphrase: None,
            ..self.config.clone()
        };
        match ScpProvider::on_connection(config, handle.clone()).await {
            Ok(mut scp) => {
                tracing::warn!("SFTP: {host} {why}; connected with SCP on the same connection");
                self.home_dir = scp.home_dir().to_string();
                self.current_dir = scp.current_dir().to_string();
                // Limits and tuning set before connecting apply to SCP's
                // transfers too.
                scp.set_speed_limit(self.upload_limit_bps / 1024, self.download_limit_bps / 1024)
                    .await?;
                scp.set_multi_thread_download(self.multi_thread_streams, self.multi_thread_cutoff);
                self.ssh_handle = Some(handle);
                self.delta_session = Some(crate::delta_sync_rsync::DeltaSessionKey::new());
                self.scp = Some(Box::new(scp));
                Ok(())
            }
            Err(ProviderError::NotSupported(no_shell)) => {
                close(handle).await;
                Err(ProviderError::NotSupported(format!(
                    "{host} {why}, and SCP cannot work there either: {no_shell}"
                )))
            }
            Err(e) => {
                close(handle).await;
                Err(ProviderError::ConnectionFailed(format!(
                    "{host} {why}, and SCP cannot work there either: {e}"
                )))
            }
        }
    }

    /// Shared slot for the in-flight download token. Test-only hook; see
    /// `transfer_cancel`.
    #[doc(hidden)]
    pub fn transfer_cancel_slot(&self) -> Arc<std::sync::Mutex<CancellationToken>> {
        Arc::clone(&self.transfer_cancel)
    }

    /// Arm the next read-ahead writer iteration to fail. Test-only hook; see
    /// `fail_readahead_write`.
    #[doc(hidden)]
    pub fn set_fail_readahead_write(&self, fail: bool) {
        self.fail_readahead_write.store(fail, Ordering::SeqCst);
    }

    /// Return the SHA-256 hex fingerprint of the host key that
    /// [`SshHandler::check_server_key`] accepted during the current
    /// SFTP session, or `None` before a successful handshake.
    ///
    /// Used by [`SftpProvider::delta_transport`] (U-02) to pin the
    /// native rsync path's independent SSH connection against the same
    /// fingerprint the classic SFTP verification already cleared.
    pub fn accepted_host_key_sha256_hex(&self) -> Option<String> {
        self.host_key_sha256_hex.get().cloned()
    }

    /// Secure connection spec retained after a successful `connect()`.
    /// Mirrors `FtpManager::connection_spec()`. `None` until connected (or
    /// until set by `clone_for_transfer()` on a pool worker).
    pub fn connection_spec(&self) -> Option<SftpConnectionSpec> {
        self.connection_spec.clone()
    }

    /// Ensure this provider has its own independent, authenticated SSH+SFTP
    /// connection (PD-SFTP-1). A `clone_for_transfer()` worker starts
    /// unconnected and carries only the secure spec; the first transfer
    /// dials a **separate** SSH connection (separate TCP socket, separate
    /// auth) so N files run truly in parallel, exactly like the FTP pool.
    ///
    /// Host-key safety on the re-dial: `connect()` still goes through
    /// `SshHandler` -> `known_hosts` with `trust_unknown_hosts = false`
    /// (never TOFU on a pooled dial; the key is already known from the
    /// first connect, `KeyChanged` is rejected). Defense in depth: the
    /// freshly accepted fingerprint is compared against the pin captured
    /// at the first connect and a mismatch aborts the worker.
    /// Close the SSH connection this provider holds, without waiting on it for
    /// long. After a stalled session it may still be up (an SFTP server that
    /// stopped answering behind a live sshd, keepalives still answered), and
    /// replacing the handle alone would leave it open for the life of the
    /// process: the SFTP reader task keeps a clone of its sender.
    async fn retire_ssh_connection(&mut self) {
        // The session goes, and its delta verdict with it: the next
        // connection starts from none.
        self.delta_session = None;
        if let Some(handle) = self.ssh_handle.take() {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async move {
                let guard = handle.lock().await;
                let _ = guard
                    .disconnect(russh::Disconnect::ByApplication, "", "en")
                    .await;
            })
            .await;
        }
    }

    async fn ensure_connected(&mut self) -> Result<(), ProviderError> {
        if self.is_connected() {
            return Ok(());
        }
        if self.sftp.take().is_some() {
            // A session whose transport ended answers nothing: dial again, as
            // for a worker that never dialled.
            self.retire_ssh_connection().await;
        }
        let spec = self
            .connection_spec
            .clone()
            .ok_or(ProviderError::NotConnected)?;
        self.config = spec.to_config();
        // Fresh per-connection slot so the comparison reflects this dial.
        self.host_key_sha256_hex = Arc::new(std::sync::OnceLock::new());
        // A clone worker carries the primary's working directory so a relative
        // path resolves where the primary would resolve it; `connect` resets it
        // to the initial path or the home. Keep what the clone was given across
        // this first, lazy dial (scan and transfer workers never `cd` on their
        // own).
        let carried_current_dir = self.current_dir.clone();
        self.connect().await?;
        self.current_dir = carried_current_dir;
        if let Some(pinned) = spec.pinned_host_key_sha256.as_deref() {
            match self.accepted_host_key_sha256_hex().as_deref() {
                Some(seen) if seen == pinned => {}
                other => {
                    let _ = self.disconnect().await;
                    return Err(ProviderError::ConnectionFailed(format!(
                        "SFTP pool re-dial host key mismatch (expected {}, got {:?}): aborting worker",
                        pinned, other
                    )));
                }
            }
        }
        Ok(())
    }

    /// The object as this session sees it now, read on the connection that is
    /// already open.
    ///
    /// Going through the trait's `stat` would mean a session of its own, and
    /// on SFTP a session is a full handshake: about 1.3 seconds on the lab
    /// link, twice per segmented download, whether or not anything changed.
    async fn range_source_reading(
        sftp: &SftpChannel,
        full_path: &str,
    ) -> Result<RangeSourceFingerprint, String> {
        let metadata = until_sftp_ends(&sftp.ended, sftp.metadata(full_path))
            .await
            .map_err(|e| format!("it could not be read ({e})"))?;
        let entry = Self::metadata_to_entry(String::new(), full_path.to_string(), &metadata);
        Ok(RangeSourceFingerprint::of(&entry))
    }

    /// Run the parallel download and publish it only if the object did not
    /// move while the windows were reading it.
    ///
    /// `Ok(true)` it is published, `Ok(false)` it was refused and the caller
    /// takes its single-stream path, `Err` a real failure. Both readings of
    /// the object go through this session, which is open and idle while the
    /// windows run on their own connections. Opening a session for them would
    /// cost a full SFTP handshake twice on every segmented download, about
    /// 1.3 seconds each on the lab link, and that cost is fixed: it weighs
    /// most exactly where the transfer is fastest.
    async fn parallel_download_if_unchanged(
        &self,
        remote_path: &str,
        full_path: &str,
        local_path: &str,
        total_size: u64,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<bool, ProviderError> {
        let sftp = self.get_sftp()?;
        let before = match Self::range_source_reading(sftp, full_path).await {
            Ok(reading) => match reading.matches_planned_size(total_size) {
                Ok(()) => reading,
                Err(why) => {
                    tracing::warn!("{}", parallel_refused("SFTP intra-file", remote_path, &why));
                    report_download_fallback(
                        "SFTP: the source size no longer matches the parallel plan",
                    );
                    return Ok(false);
                }
            },
            Err(why) => {
                tracing::warn!("{}", parallel_refused("SFTP intra-file", remote_path, &why));
                report_download_fallback(
                    "SFTP: source metadata could not be read before the parallel transfer",
                );
                return Ok(false);
            }
        };

        let temp = self
            .download_intra_file_pooled(remote_path, local_path, total_size, on_progress)
            .await?;

        // One retry, the same tolerance the shared comparison gives the other
        // providers: this reading decides whether bytes already on disk are
        // kept, and a hiccup is not proof that the object moved.
        let changed = match Self::range_source_reading(sftp, full_path).await {
            Ok(after) => before.differs_from(&after),
            Err(first) => {
                tracing::warn!(
                    "SFTP intra-file: {} could not be read after the transfer ({}), reading once more",
                    full_path,
                    first
                );
                tokio::time::sleep(AFTER_TRANSFER_READ_RETRY).await;
                match Self::range_source_reading(sftp, full_path).await {
                    Ok(after) => before.differs_from(&after),
                    Err(why) => Some(format!(
                        "it could not be read again after the transfer: {why}"
                    )),
                }
            }
        };
        // The temporary stays claimed through the reading above and the rename.
        if let Some(what) = changed {
            temp.discard();
            tracing::warn!("{}", source_changed("SFTP intra-file", remote_path, &what));
            report_download_fallback(
                "SFTP: the source changed or could not be verified after the parallel transfer",
            );
            return Ok(false);
        }
        if let Err(differs) = temp.check_content(Path::new(local_path)).await {
            temp.discard();
            tracing::warn!("SFTP intra-file {}: {}", remote_path, differs);
            report_download_fallback(super::content_check::ASSEMBLED_DIFFERS);
            return Ok(false);
        }
        match temp.publish(Path::new(local_path)).await {
            Ok(()) => {
                tracing::info!("SFTP: intra-file download complete: {}", remote_path);
                Ok(true)
            }
            Err(e) => Err(ProviderError::IoError(e)),
        }
    }
    /// PD-SFTP-2 intra-file download: split a large file into N gap-free
    /// windows, each streamed over its **own independent SSH connection**
    /// (the exact connection model of the file-level pool: spec re-dial with
    /// host-key pin, no shared SSH handle/channel), assembled into a
    /// pre-allocated `.aerosegtmp`, which the caller publishes once it has read
    /// the object again. Reuses the shared
    /// [`run_concurrent_range_download`] orchestrator (plan / temp / RAII
    /// cleanup / bounded concurrency / progress / cancel) so HTTP and SFTP
    /// share one engine, not a fifth implementation.
    ///
    /// Strict gate (the SFTP equivalent of HTTP `206` + `Content-Range`):
    /// every window must yield exactly `end - start + 1` bytes; a premature
    /// EOF is a hard error, never a silent short read. SFTP has no
    /// `ServerIgnoredRange` analogue (`seek`+`read` cannot ignore a range),
    /// so that orchestrator arm is unreachable here and fails loud if hit.
    ///
    /// Single-session READ pipelining (rclone's `--sftp-concurrency`) is
    /// deliberately **not** implemented: per the rev-3 honesty rule it is an
    /// optional, separately-measured tier, never a closure promise. N
    /// independent connections is the mechanism, exactly like PD-SFTP-1.
    async fn download_intra_file_pooled(
        &self,
        remote_path: &str,
        local_path: &str,
        total_size: u64,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<SegmentedTemp, ProviderError> {
        let spec = self
            .connection_spec
            .clone()
            .ok_or(ProviderError::NotConnected)?;
        // R21: window count from the shared planner via the provider gate
        // method (the caller's gate already ran it and got >= 2); never below
        // 2 on this path.
        let streams = self.planned_download_segments(total_size).max(2);
        let buffer_size = self.buffer_size.max(4096);
        // Split any bandwidth cap across the N connections so the aggregate
        // stays near the user's limit (same intent as the single-stream
        // throttle; no new semantics vs the PD-SFTP-1 file-level pool, which
        // also runs N connections).
        let per_stream_limit_bps = if self.download_limit_bps > 0 {
            (self.download_limit_bps / streams as u64).max(1)
        } else {
            0
        };
        let remote_path_owned = remote_path.to_string();
        let current_dir = self.current_dir.clone();
        let home_dir = self.home_dir.clone();
        let compression_enabled = self.compression_enabled;
        let requested_readahead_window = self
            .sftp_readahead
            .requested_window_per_connection(streams, buffer_size);
        // On a server that sends less per READ than the chunk, the shared
        // default may grow back to the handles the release opened on each
        // connection, never past them; a window that was asked for stays as
        // asked (see `sftp_readahead_range_into`).
        let readahead_grow_to = self.sftp_readahead.uses_shared_default().then(|| {
            SFTP_READAHEAD_DEFAULT_WINDOW.min(
                SFTP_READAHEAD_JOB_MAX_HANDLES / streams.clamp(1, SFTP_MULTI_THREAD_MAX_STREAMS),
            )
        });

        let cfg = ConcurrentRangeConfig {
            final_path: PathBuf::from(local_path),
            provider_type: ProviderType::Sftp,
            endpoint_identity: self.endpoint_identity(),
            total_size,
            streams,
            max_streams: SFTP_MULTI_THREAD_MAX_STREAMS,
            max_parallel: streams,
        };

        tracing::info!(
            "SFTP: intra-file download {} ({} bytes) over {} independent connections",
            remote_path_owned,
            total_size,
            streams
        );

        let write_one_range = move |start: u64,
                                    end: u64,
                                    temp_path: PathBuf,
                                    aggregate: Arc<AtomicU64>,
                                    cancel: CancellationToken,
                                    mark: RangeMark| {
            let spec = spec.clone();
            let remote_path = remote_path_owned.clone();
            let current_dir = current_dir.clone();
            let home_dir = home_dir.clone();
            async move {
                sftp_download_one_range(
                    spec,
                    remote_path,
                    current_dir,
                    home_dir,
                    buffer_size,
                    per_stream_limit_bps,
                    compression_enabled,
                    streams,
                    requested_readahead_window,
                    readahead_grow_to,
                    start,
                    end,
                    temp_path,
                    aggregate,
                    cancel,
                    mark,
                )
                .await
            }
        };

        let outcome = run_concurrent_range_download(
            cfg,
            write_one_range,
            CancellationToken::new(),
            on_progress,
        )
        .await;

        match outcome {
            // The windows are in `<local>.aerosegtmp` and the file is not
            // published here: the caller reads the object again through the
            // session it already holds and publishes only if it did not move.
            Ok(SegmentedRun::Completed(temp)) => Ok(temp),
            Ok(SegmentedRun::ServerIgnoredRange) => {
                // Unreachable for SFTP: seek+read cannot "ignore" a range.
                // Never silently re-download (it would double the bytes). The
                // engine already removed its temporary; one found at that name
                // now belongs to another download.
                Err(ProviderError::TransferFailed(
                    "SFTP intra-file: unexpected range-ignored outcome".to_string(),
                ))
            }
            Err(e) => Err(e),
        }
    }

    /// Return a cloneable handle to the underlying SSH session, if connected.
    ///
    /// Exposed to let sibling modules (rsync-over-SSH, port forwarding, ...)
    /// open additional channels on the same authenticated session. The handle
    /// is protected by a Tokio [`Mutex`](TokioMutex): callers should hold the
    /// guard for the minimal time required to send a message, since concurrent
    /// SFTP operations go through the same inner mpsc sender.
    pub fn handle_shared(&self) -> Option<SharedSshHandle> {
        self.ssh_handle.clone()
    }

    /// This SSH session's key in the delta probe cache; `None` without one.
    pub fn delta_session_key(&self) -> Option<&str> {
        self.delta_session
            .as_ref()
            .map(crate::delta_sync_rsync::DeltaSessionKey::as_str)
    }

    /// Whether an upload may go by delta to `path`, from what LSTAT says is
    /// there. rsync puts a new file in the place of a link, a pipe, a socket
    /// or a device, and into a directory of that name, and reports success.
    /// An ordinary upload writes through a link, into the file it leads to. It
    /// cannot create a file over a directory, and would feed the reader of a
    /// pipe.
    pub(crate) async fn delta_upload_target(&mut self, path: &str) -> DeltaUploadTarget {
        use DeltaUploadTarget::{Delta, Ordinary, Refused};
        const UNKNOWN: DeltaUploadTarget =
            Ordinary("cannot tell whether the destination is a link");
        let Ok(sftp) = self.get_sftp() else {
            return UNKNOWN;
        };
        let full_path = self.normalize_path(path);
        match until_sftp_ends(&sftp.ended, sftp.symlink_metadata(&full_path)).await {
            Ok(meta) => match meta.permissions.map_or(0, |perms| perms & 0o170000) {
                0 => UNKNOWN,
                0o100000 => Delta,
                0o120000 => Ordinary("the destination is a link"),
                0o040000 => Refused("Failed to create remote file: the destination is a folder"),
                _ => Refused(
                    "Failed to create remote file: the destination is a pipe, a socket or a device",
                ),
            },
            Err(e) => {
                match classify_sftp_stat_failure(sftp, &full_path, e, "Failed to stat").await {
                    ProviderError::NotFound(_) => Delta,
                    _ => UNKNOWN,
                }
            }
        }
    }

    /// Build a [`DeltaTransport`](crate::delta_transport::DeltaTransport) ready to
    /// run against this provider's SSH session, or `None` if this provider is not
    /// currently eligible for delta sync.
    ///
    /// Eligibility conditions (all must hold):
    /// - Provider is connected (shared handle present)
    /// - SSH authentication has either a private key path on disk or a
    ///   non-empty password saved in the profile.
    /// - The session did not log in with the `none` method.
    ///
    /// A session that logged in with a private key gets the native transport
    /// only, carrying that key in memory; the `rsync` binary reads a key path
    /// itself and is never returned for it.
    ///
    /// This method is the single choke point where an `SftpProvider` becomes a
    /// `dyn DeltaTransport`. The adapter layer (`delta_sync_rsync`) never reaches
    /// into provider internals, preserving the forward compatibility promise for
    /// the strada C native transport.
    ///
    /// ## Cross-OS (PR-T11)
    ///
    /// - **Unix + any build**: returns `RsyncBinaryTransport` as the classic
    ///   fallback when the native feature is off or refuses.
    /// - **Unix + `aerorsync`**: attempts `AerorsyncDeltaTransport`
    ///   first (if the runtime toggle and host-key pinning allow), otherwise
    ///   falls back to `RsyncBinaryTransport`.
    /// - **Windows + `aerorsync`**: uses the native transport only.
    ///   Without the feature compiled in, this method returns `None` so the
    ///   consumer transparently drops to classic SFTP (same shape the adapter
    ///   already accepts for non-SFTP providers).
    pub fn delta_transport(&self) -> Option<Box<dyn crate::delta_transport::DeltaTransport>> {
        if self.scp.is_some() {
            return None;
        }
        let handle = self.ssh_handle.clone()?;
        let known_hosts_path = dirs::home_dir().map(|h| h.join(".ssh").join("known_hosts"));
        let rsync_config = self.rsync_config_for_delta(known_hosts_path)?;

        #[cfg(feature = "aerorsync")]
        {
            // Runtime toggle - read from settings. When on, attempt
            // AerorsyncDeltaTransport and fall through to classic
            // binary on any construction error.
            //
            // U-02 security gate: the native path opens its own SSH
            // connection (separate TCP socket, separate libssh2 session)
            // and must not weaken the host-key posture of the parent
            // SFTP session. We only enable the native leg when the
            // classic SFTP flow has already captured the accepted host
            // key's SHA-256 fingerprint. Without a fingerprint we refuse
            // to enable native: the fresh SSH connection would otherwise
            // ride `AcceptAny`, which is a MITM window on a second
            // independent socket.
            let native_mode = crate::settings::load_native_rsync_mode();
            if !matches!(native_mode, crate::settings::NativeRsyncMode::Classic) {
                use crate::aerorsync::ssh_transport::SshHostKeyPolicy;

                let host_key_policy = match self.accepted_host_key_sha256_hex() {
                    Some(hex) => SshHostKeyPolicy::pinned_hex(hex),
                    None => {
                        tracing::warn!(
                            "providers::sftp: native rsync disabled for this session: parent \
                             SFTP handshake did not capture a host key fingerprint (possible \
                             incomplete handshake or early error); falling back to classic"
                        );
                        if matches!(native_mode, crate::settings::NativeRsyncMode::Native) {
                            tracing::warn!(
                                "providers::sftp: native-only rsync mode selected; skipping classic binary fallback"
                            );
                            return None;
                        }
                        return classic_binary_fallback(rsync_config, handle);
                    }
                };

                match crate::aerorsync_adapter::config::transport_from_rsync_config(
                    &rsync_config,
                    host_key_policy,
                ) {
                    Ok(transport) => {
                        // B4 / ACL B4: production metadata opt-ins follow live
                        // stock-rsync acceptance. fail_on_metadata_loss remains
                        // off, so destination ENOTSUP stays soft by default.
                        let transport = configure_aerorsync_metadata(transport);
                        tracing::info!(
                            "providers::sftp: using native rsync delta transport (host key pinned)"
                        );
                        return Some(Box::new(transport));
                    }
                    Err(error) => {
                        tracing::warn!(
                            "providers::sftp: native rsync transport construction failed ({error}); falling back to classic"
                        );
                        if matches!(native_mode, crate::settings::NativeRsyncMode::Native) {
                            tracing::warn!(
                                "providers::sftp: native-only rsync mode selected; skipping classic binary fallback"
                            );
                            return None;
                        }
                    }
                }
            }
        }

        classic_binary_fallback(rsync_config, handle)
    }

    fn expand_home_path(path: &str) -> String {
        if let Some(stripped) = path.strip_prefix("~/") {
            if let Some(home) = dirs::home_dir() {
                return home.join(stripped).to_string_lossy().to_string();
            }
        }

        path.to_string()
    }

    fn rsync_config_for_delta(
        &self,
        known_hosts_path: Option<std::path::PathBuf>,
    ) -> Option<crate::rsync_over_ssh::RsyncConfig> {
        use crate::rsync_over_ssh::AuthMethod;
        use secrecy::ExposeSecret;

        let pinned = self
            .connection_spec
            .as_ref()
            .and_then(|spec| spec.pinned_auth_method);
        if matches!(
            pinned,
            Some(
                SshAuthMethod::NoCredential
                    | SshAuthMethod::PasswordKeyboardInteractive
                    | SshAuthMethod::PrivateKeyAndPassword
                    | SshAuthMethod::PrivateKeyAndKeyboardInteractive
            )
        ) {
            // Both delta adapters open a separate SSH login and neither is
            // given a way to repeat the session's `none` login here, or one
            // that takes two credentials. Use the pinned SFTP transfer path
            // for these sessions instead.
            return None;
        }
        let pinned_private_key = if pinned == Some(SshAuthMethod::PrivateKey) {
            // The delta login signs with the key object the session logged
            // in with, together with the fingerprint recorded at that login:
            // the native transport checks one against the other before it
            // offers the key. No key path is handed over, so the file at
            // that path is not opened again. A session with no captured key
            // gets no delta transport.
            let spec = self.connection_spec.as_ref()?;
            Some((
                spec.pinned_private_key.clone()?,
                spec.pinned_key_sha256.clone(),
            ))
        } else {
            None
        };
        let (pinned_private_key, pinned_key_sha256) = match pinned_private_key {
            Some((key, sha256)) => (Some(key), sha256),
            None => (None, None),
        };
        let (ssh_key_path, ssh_password, auth_method) = if pinned_private_key.is_some() {
            (None, None, AuthMethod::SshKey)
        } else if let Some(key_path_str) = self.config.private_key_path.as_ref().filter(|_| {
            !matches!(
                pinned,
                Some(SshAuthMethod::Password | SshAuthMethod::PasswordKeyboardInteractive)
            )
        }) {
            (
                Some(std::path::PathBuf::from(Self::expand_home_path(
                    key_path_str,
                ))),
                None,
                AuthMethod::SshKey,
            )
        } else {
            let password = self
                .config
                .password
                .as_ref()
                .filter(|secret| !secret.expose_secret().is_empty())?;
            (None, Some(password.clone()), AuthMethod::Password)
        };

        Some(crate::rsync_over_ssh::RsyncConfig {
            compress: true,
            preserve_times: true,
            progress: true,
            min_file_size: crate::rsync_over_ssh::DEFAULT_MIN_FILE_SIZE,
            ssh_key_path,
            ssh_password,
            auth_method,
            ssh_port: Some(self.config.port),
            ssh_user: self.config.username.clone(),
            ssh_host: self.config.host.clone(),
            // Classic SFTP flow already verified the host key via
            // `SshHandler::check_server_key`; rsync's SSH transport can
            // trust that verification for the same session.
            strict_host_key_check: "accept-new".to_string(),
            known_hosts_path,
            pinned_private_key,
            // The password branch is a password session's: its delta login
            // repeats the password and never sends `none` (see
            // `RusshSessionTransport::connect`).
            pinned_password: matches!(auth_method, AuthMethod::Password),
            pinned_key_sha256,
        })
    }
}

/// Whether the `rsync` binary may serve this session. It spawns `ssh -i
/// <path>`, which reads the key file itself, so a session whose key is pinned
/// in memory cannot be bound to it and is refused.
/// The `rsync` binary runs `ssh` itself: it can neither sign with a key held
/// in memory nor hold a password pin (OpenSSH sends `none` first). Such a
/// session gets no binary transport, and its transfers use plain SFTP.
fn classic_binary_allowed(rsync_config: &crate::rsync_over_ssh::RsyncConfig) -> bool {
    rsync_config.pinned_private_key.is_none() && !rsync_config.pinned_password
}

/// PR-T11 cross-OS helper. On Unix this constructs the classic
/// `RsyncBinaryTransport` that drives the system `rsync` binary; on Windows
/// the binary is not available, so we silently return `None` and let the
/// consumer fall through to standard SFTP (identical shape to the
/// "non-SFTP provider" branch already handled upstream).
fn classic_binary_fallback(
    rsync_config: crate::rsync_over_ssh::RsyncConfig,
    handle: SharedSshHandle,
) -> Option<Box<dyn crate::delta_transport::DeltaTransport>> {
    if !classic_binary_allowed(&rsync_config) {
        tracing::debug!(
            "providers::sftp: session key is pinned in memory; no rsync binary transport \
             (caller transparently drops to plain SFTP)"
        );
        return None;
    }
    #[cfg(unix)]
    {
        Some(Box::new(crate::delta_transport::RsyncBinaryTransport::new(
            rsync_config,
            Some(handle),
        )))
    }
    #[cfg(not(unix))]
    {
        let _ = (rsync_config, handle);
        tracing::debug!(
            "providers::sftp: no binary rsync on this platform; classic fallback returns None \
             (caller transparently drops to plain SFTP)"
        );
        None
    }
}

impl SftpProvider {
    /// Normalize path (ensure absolute)
    pub(crate) fn normalize_path(&self, path: &str) -> String {
        resolve_remote_path(&self.current_dir, &self.home_dir, path)
    }

    /// Get SFTP session or error if not connected
    /// Open, once per connection, the raw SFTP session used for
    /// `posix-rename@openssh.com`, and report whether this server offers it.
    ///
    /// `Ok(None)` means the server does not advertise the extension. That is a
    /// fact about the server and not a failure, so the caller turns it into a
    /// refusal the user can act on rather than into a retry.
    ///
    /// The channel is a second one on the same SSH connection, which is why
    /// the ordering holds: the client does not send the rename until the
    /// upload's `SSH_FXP_CLOSE` has been answered on the first channel, so the
    /// second `sftp-server` never sees a half-written temporary.
    async fn posix_rename_session(&mut self) -> Result<Option<&RawSftpSession>, ProviderError> {
        if matches!(self.posix_rename, PosixRenameSupport::Unasked) {
            let handle = self.ssh_handle.clone().ok_or(ProviderError::NotConnected)?;
            let channel = {
                let guard = handle.lock().await;
                guard.channel_open_session().await.map_err(|e| {
                    classify_russh_err(e, |s| {
                        ProviderError::ServerError(format!(
                            "Failed to open a channel to ask for {POSIX_RENAME_EXTENSION}: {s}"
                        ))
                    })
                })?
            };
            let mut channel = channel;
            let wait = std::time::Duration::from_secs(self.config.timeout_secs.max(1));
            if let Err(no_sftp) = request_sftp_subsystem(&mut channel, wait).await? {
                return Err(ProviderError::ServerError(format!(
                    "No second SFTP session for {POSIX_RENAME_EXTENSION}: {}",
                    SftpOpenError::NoSftp(no_sftp)
                )));
            }
            let session =
                RawSftpSession::new_with_config(channel.into_stream(), sftp_client_config());
            let version = session.init().await.map_err(|e| {
                classify_russh_err(e, |s| {
                    ProviderError::ServerError(format!(
                        "Failed to negotiate the SFTP session for {POSIX_RENAME_EXTENSION}: {s}"
                    ))
                })
            })?;
            self.posix_rename = if version.extensions.contains_key(POSIX_RENAME_EXTENSION) {
                PosixRenameSupport::Available(Box::new(session))
            } else {
                tracing::info!(
                    "SFTP: {} does not advertise {}; replacing a file in place is not available",
                    self.config.host,
                    POSIX_RENAME_EXTENSION
                );
                PosixRenameSupport::Absent
            };
        }
        Ok(match &self.posix_rename {
            PosixRenameSupport::Available(session) => Some(session),
            _ => None,
        })
    }

    /// The read-ahead's own session on this connection (see
    /// [`ReadaheadSupport`]), opened on first use. `None` when this server
    /// refused it: the read-ahead then reads on the main session's handles.
    async fn readahead_session(&self) -> Option<Arc<ReadaheadSession>> {
        let mut support = self.readahead_session.lock().await;
        match &*support {
            // A channel the server closed is opened again; the connection
            // itself is checked by whoever reads on it.
            ReadaheadSupport::Available(session) if !session.ended.is_cancelled() => {
                return Some(Arc::clone(session));
            }
            ReadaheadSupport::Absent => return None,
            ReadaheadSupport::Available(_) | ReadaheadSupport::Unasked => {}
        }
        match self.open_readahead_session().await {
            Ok(session) => {
                let session = Arc::new(session);
                *support = ReadaheadSupport::Available(Arc::clone(&session));
                Some(session)
            }
            Err(e) => {
                // A refusal is the server's answer for this connection and is
                // remembered. A timeout or a dropped connection is not an
                // answer: remembered, it would take the second channel away
                // from every later download on the connection, so the next
                // read-ahead asks again.
                let refused = !e.is_recoverable();
                tracing::info!(
                    "SFTP: no second channel on {} for the read-ahead ({}{}); reading on the main session",
                    self.config.host,
                    e,
                    if refused { "" } else { ", asked again next time" }
                );
                *support = if refused {
                    ReadaheadSupport::Absent
                } else {
                    ReadaheadSupport::Unasked
                };
                None
            }
        }
    }

    /// A channel of this connection with an SFTP session of the read-ahead's
    /// own, as [`Self::posix_rename_session`] opens one.
    async fn open_readahead_session(&self) -> Result<ReadaheadSession, ProviderError> {
        #[cfg(test)]
        if let Some(opener) = &self.readahead_opener {
            return opener().await;
        }
        let handle = self.ssh_handle.clone().ok_or(ProviderError::NotConnected)?;
        let channel = {
            let guard = handle.lock().await;
            guard.channel_open_session().await.map_err(|e| {
                classify_russh_err(e, |s| {
                    ProviderError::ServerError(format!(
                        "Failed to open a channel for the read-ahead: {s}"
                    ))
                })
            })?
        };
        let mut channel = channel;
        let wait = std::time::Duration::from_secs(self.config.timeout_secs.max(1));
        if let Err(no_sftp) = request_sftp_subsystem(&mut channel, wait).await? {
            return Err(ProviderError::ServerError(format!(
                "No second SFTP session for the read-ahead: {}",
                SftpOpenError::NoSftp(no_sftp)
            )));
        }
        ReadaheadSession::open(channel.into_stream())
            .await
            .map_err(|e| {
                classify_russh_err(e, |s| {
                    ProviderError::ServerError(format!(
                        "Failed to negotiate the SFTP session for the read-ahead: {s}"
                    ))
                })
            })
    }

    fn get_sftp(&self) -> Result<&SftpChannel, ProviderError> {
        self.sftp.as_ref().ok_or(ProviderError::NotConnected)
    }

    /// Get mutable SFTP session or error if not connected
    #[allow(dead_code)]
    fn get_sftp_mut(&mut self) -> Result<&mut SftpChannel, ProviderError> {
        self.sftp.as_mut().ok_or(ProviderError::NotConnected)
    }

    /// Convert russh-sftp metadata to RemoteEntry.
    ///
    /// Free of `&self` so `list` can call it from inside the concurrent
    /// per-entry futures without capturing the provider.
    pub(crate) fn metadata_to_entry(
        name: String,
        path: String,
        metadata: &russh_sftp::protocol::FileAttributes,
    ) -> RemoteEntry {
        // The file-type field (S_IFMT), not one bit of it: a socket
        // (0o140000) also has the directory bit set.
        let file_type = metadata.permissions.map(|p| p & 0o170000);
        let is_dir = file_type == Some(0o040000);

        let permissions = metadata.permissions.map(|p| format_permissions(p, is_dir));

        let modified = metadata.mtime.map(|t| {
            chrono::DateTime::from_timestamp(t as i64, 0)
                .map(|dt| dt.format("%Y-%m-%d %H:%M:%SZ").to_string())
                .unwrap_or_default()
        });

        let mut entry = RemoteEntry {
            name,
            path,
            is_dir,
            size: metadata.size.unwrap_or(0),
            modified,
            permissions,
            owner: metadata.uid.map(|u| u.to_string()),
            group: metadata.gid.map(|g| g.to_string()),
            is_symlink: false, // Will be set separately for symlinks
            link_target: None,
            mime_type: None,
            metadata: Default::default(),
        };
        // Positive evidence only: no file-type bits, or a FIFO, socket or
        // device, is not a regular file (`is_dir` and `is_symlink` false do
        // not say "file"). A symlink's own mode is marked too; the receipt
        // refuses a link on its own flag.
        if !matches!(file_type, Some(0o100000) | Some(0o040000)) {
            crate::providers::ftp_listing::mark_entry_type_unconfirmed(&mut entry);
        }
        entry
    }

    /// Refuse a local file over the server's upload ceiling
    /// ([`sftp_upload_ceiling`]) before a connection is dialled or a byte is
    /// sent. Only a capped host pays for the stat; a file that cannot be read
    /// is left to the upload's own open, which reports it.
    async fn check_upload_ceiling(
        &self,
        local_path: &str,
        remote_path: &str,
    ) -> Result<(), ProviderError> {
        if sftp_upload_ceiling(&self.config.host).is_none() {
            return Ok(());
        }
        match tokio::fs::metadata(local_path).await {
            Ok(meta) => refuse_over_upload_ceiling(&self.config.host, remote_path, meta.len()),
            Err(_) => Ok(()),
        }
    }

    async fn verify_remote_upload_size(
        &self,
        sftp: &SftpChannel,
        remote_path: &str,
        expected_size: u64,
    ) -> Result<(), ProviderError> {
        let deadline = tokio::time::Instant::now() + UPLOAD_VERIFY_WINDOW;
        let mut last_observation = format!("expected {} bytes, got no metadata yet", expected_size);

        loop {
            match until_sftp_ends(&sftp.ended, sftp.metadata(remote_path)).await {
                Ok(metadata) => {
                    let actual_size = metadata.size.unwrap_or(0);
                    if actual_size == expected_size {
                        return Ok(());
                    }
                    last_observation = format!(
                        "expected {} bytes, got {} bytes",
                        expected_size, actual_size
                    );
                }
                // No answer can come any more: a lost connection, not a
                // verification to keep trying for its 3 s.
                Err(error) if sftp.ended.is_cancelled() => {
                    return Err(classify_russh_write_err(
                        error,
                        &format!("Upload verification failed for {remote_path}"),
                    ));
                }
                Err(error) => {
                    last_observation = error.to_string();
                }
            }

            if tokio::time::Instant::now() >= deadline {
                return Err(ProviderError::TransferFailed(format!(
                    "Upload verification failed for {}: {}",
                    remote_path, last_observation,
                )));
            }

            tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
        }
    }

    /// Align the remote file's mtime/atime with the local source so repeated
    /// sync scans don't re-upload unchanged files just because the server
    /// stamped the upload time. Best-effort: failures are logged, not fatal.
    /// Shared by `upload` and `resume_upload`.
    ///
    /// `local_modified` is the source's time as the upload started. Read from
    /// the path once the upload is over, it was the time of a save made
    /// meanwhile, lent to bytes that are not that save's: a sync then read
    /// the pair as identical and the save never went up.
    async fn preserve_remote_mtime(
        &self,
        sftp: &SftpChannel,
        remote_path: &str,
        local_modified: Option<std::time::SystemTime>,
    ) {
        let Some(modified) = local_modified else {
            tracing::warn!(
                "SFTP: No local time to preserve on {}: the source's metadata could not be read",
                remote_path
            );
            return;
        };
        if let Ok(duration) = modified.duration_since(std::time::UNIX_EPOCH) {
            match u32::try_from(duration.as_secs()) {
                Ok(epoch_secs) => {
                    let mut attrs = russh_sftp::protocol::FileAttributes::empty();
                    // SFTP's ACMODTIME attribute serializes both fields together;
                    // reuse the source mtime for atime to avoid sending a zero atime.
                    attrs.atime = Some(epoch_secs);
                    attrs.mtime = Some(epoch_secs);
                    if let Err(error) =
                        until_sftp_ends(&sftp.ended, sftp.set_metadata(remote_path, attrs)).await
                    {
                        tracing::warn!(
                            "SFTP: Failed to preserve remote mtime for {}: {}",
                            remote_path,
                            error
                        );
                    }
                }
                Err(_) => tracing::warn!(
                    "SFTP: Skipping mtime preservation for {} because source mtime is out of range",
                    remote_path
                ),
            }
        }
    }
}

/// File-type mask and the symlink type of a POSIX mode word.
const S_IFMT: u32 = 0o170000;
const S_IFLNK: u32 = 0o120000;

/// Whether an SFTP profile lets a server with no SFTP be reached over SCP:
/// yes unless its `allow_scp_fallback` option is `false`.
pub fn scp_fallback_allowed(config: &ProviderConfig) -> bool {
    config
        .extra
        .get("allow_scp_fallback")
        .is_none_or(|v| v != "false")
}

/// The most bytes one Dosya SFTP upload can carry (352 MiB).
const DOSYA_SFTP_UPLOAD_CEILING: u64 = 352 * 1024 * 1024;

/// True for a server whose RMDIR deletes a folder together with its content
/// instead of refusing a non-empty one: `rmdir` lists first there. Today that
/// is Dosya's gateway, the same host as [`sftp_upload_ceiling`].
pub(crate) fn rmdir_takes_contents(host: &str) -> bool {
    sftp_upload_ceiling(host).is_some()
}

/// The largest file one upload can carry on an SFTP gateway that caps it.
///
/// Dosya's gateway (`sftp.dosya.dev`, port 2222) buffers an upload until its
/// CLOSE and refuses a write past 352 MiB ("write past the 352 MB per-file
/// limit") after every byte before it was sent, and it resumes no upload.
/// Its published host key, for the trust prompt: ED25519
/// `SHA256:on10rX3hp/rGeg5i9oZ6OUb5+mPgMKmvT/oH1U1k5Mw`. The host is matched
/// whole, in any case and without its root dot: a lookalike names no cap.
fn sftp_upload_ceiling(host: &str) -> Option<u64> {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    (host == "sftp.dosya.dev").then_some(DOSYA_SFTP_UPLOAD_CEILING)
}

/// `FileTooLarge` when `size` is over the host's upload ceiling
/// ([`sftp_upload_ceiling`]), naming the size and the cap.
fn refuse_over_upload_ceiling(
    host: &str,
    remote_path: &str,
    size: u64,
) -> Result<(), ProviderError> {
    match sftp_upload_ceiling(host) {
        Some(max) if size > max => Err(ProviderError::FileTooLarge(format!(
            "{remote_path} has {size} bytes, and this SFTP server takes at most {} MiB ({max} bytes) in one upload",
            max / (1024 * 1024)
        ))),
        _ => Ok(()),
    }
}

/// Dial `config.host`, verify its host key, and log in.
///
/// Every SSH connection of an SFTP or SCP profile is made here, so the two
/// protocols cannot drift apart on host-key trust or on the order of the
/// authentication methods: SCP mode runs on the connection this returns,
/// never on a second one (the SCP backend removed in #73 dialled again and
/// tripped "host key changed"). The accepted key's SHA-256 fingerprint is
/// left in `host_key_sha256_hex`.
pub(crate) async fn ssh_login_pinned(
    config: &SftpConfig,
    compression: bool,
    host_key_sha256_hex: Arc<std::sync::OnceLock<String>>,
    private_key: Arc<std::sync::OnceLock<Arc<keys::PrivateKey>>>,
    auth_method: Arc<std::sync::OnceLock<SshAuthMethod>>,
) -> Result<Handle<SshHandler>, ProviderError> {
    let addr = format!("{}:{}", config.host, config.port);
    ssh_login_over(
        config,
        compression,
        host_key_sha256_hex,
        private_key,
        auth_method,
        |ssh_config, handler| crate::ssh_shell::connect_guarded(ssh_config, addr, handler),
    )
    .await
}

/// [`ssh_login_pinned`] on the connection `dial` makes with the SSH settings
/// and the host-key check it is given, for a caller that must be able to end
/// the connection by itself (the SSH terminal).
pub(crate) async fn ssh_login_over<Dialing>(
    config: &SftpConfig,
    compression: bool,
    host_key_sha256_hex: Arc<std::sync::OnceLock<String>>,
    private_key: Arc<std::sync::OnceLock<Arc<keys::PrivateKey>>>,
    auth_method: Arc<std::sync::OnceLock<SshAuthMethod>>,
    dial: impl FnOnce(Arc<Config>, SshHandler) -> Dialing,
) -> Result<Handle<SshHandler>, ProviderError>
where
    Dialing: std::future::Future<Output = Result<Handle<SshHandler>, russh::Error>>,
{
    // Create SSH config with keepalive to prevent server from closing connection
    let preferred = if compression {
        tracing::info!("SSH: compression enabled (zlib@openssh.com)");
        Preferred {
            compression: std::borrow::Cow::Borrowed(&[
                compression::ZLIB_LEGACY,
                compression::ZLIB,
                compression::NONE,
            ]),
            ..crate::ssh_client_config::preferred()
        }
    } else {
        crate::ssh_client_config::preferred()
    };
    let ssh_config = sftp_ssh_client_config(config.timeout_secs, preferred);

    // Connect to SSH server
    let host_key_refusal = Arc::new(std::sync::OnceLock::new());
    let mut handle = dial(
        Arc::new(ssh_config),
        SshHandler::with_trust_and_slot(
            &config.host,
            config.port,
            config.trust_unknown_hosts,
            host_key_sha256_hex,
            host_key_refusal.clone(),
        ),
    )
    .await
    .map_err(|e| match host_key_refusal.get() {
        Some(refusal) => refusal.clone().into_error(&config.host, config.port),
        None => ProviderError::ConnectionFailed(format!("ssh: {e}")),
    })?;

    tracing::info!("SSH: connection established, authenticating...");

    // Authenticate. The `none` method goes first, as OpenSSH, PuTTY and
    // WinSCP send it (RFC 4252 section 5.2): a server that lets the
    // account in with no credential accepts it, every other server
    // refuses it and the configured credential follows. OpenWrt's
    // Dropbear is the case that needs it: for a root with no password
    // set it accepts only `none` and refuses the password method
    // outright, so without this the device cannot be reached at all.
    let pinned = auth_method.get().copied();
    let none_accepted = if pinned.is_none() || pinned == Some(SshAuthMethod::NoCredential) {
        matches!(
            handle
                .authenticate_none(&config.username)
                .await
                .map_err(|e| ProviderError::AuthenticationFailed(format!(
                    "SSH auth failed: {e}"
                )))?,
            AuthResult::Success
        )
    } else {
        false
    };
    let method = select_auth_method(config, pinned, none_accepted)?;
    let mut via_keyboard_interactive = false;
    let mut after_key = false;
    // The key this login offers: the session's pinned one, or the file's,
    // held here until the server accepts it (P1).
    let mut offered_key = None;
    let authenticated = if method == SshAuthMethod::NoCredential {
        true
    } else if matches!(
        method,
        SshAuthMethod::PrivateKey
            | SshAuthMethod::PrivateKeyAndPassword
            | SshAuthMethod::PrivateKeyAndKeyboardInteractive
    ) {
        // Try key-based authentication
        let key = captured_key(config, &private_key)?;
        offered_key = Some(key.clone());
        match authenticate_with_key(config, &mut handle, key).await? {
            KeyLogin::Accepted => true,
            KeyLogin::Refused => false,
            // The key is the first of two factors: the password goes on this
            // same connection, since a new one would start from the key again.
            KeyLogin::MoreNeeded => match &config.password {
                Some(password) => {
                    tracing::info!("SSH: key accepted, the server also asks for the password");
                    after_key = true;
                    let login = authenticate_with_password(config, &mut handle, password).await?;
                    via_keyboard_interactive =
                        matches!(login, Some(PasswordLogin::KeyboardInteractive));
                    login.is_some()
                }
                None => {
                    let refusal = PASSWORD_ALSO_WANTED.to_string();
                    return Err(ProviderError::AuthenticationFailed(refusal));
                }
            },
        }
    } else if let Some(password) = &config.password {
        let login = authenticate_with_password(config, &mut handle, password).await?;
        via_keyboard_interactive = matches!(login, Some(PasswordLogin::KeyboardInteractive));
        login.is_some()
    } else {
        return Err(ProviderError::AuthenticationFailed(
            NO_CREDENTIAL_CONFIGURED.to_string(),
        ));
    };

    if !authenticated {
        return Err(ProviderError::AuthenticationFailed(
            "Authentication rejected by server".to_string(),
        ));
    }

    // Record the method that really got in: a password the server took only
    // as a keyboard-interactive answer is not a `password` login, alone or
    // after the key.
    let succeeded = if matches!(
        method,
        SshAuthMethod::Password | SshAuthMethod::PasswordKeyboardInteractive
    ) {
        if via_keyboard_interactive {
            SshAuthMethod::PasswordKeyboardInteractive
        } else {
            SshAuthMethod::Password
        }
    } else if after_key {
        if via_keyboard_interactive {
            SshAuthMethod::PrivateKeyAndKeyboardInteractive
        } else {
            SshAuthMethod::PrivateKeyAndPassword
        }
    } else if method == SshAuthMethod::NoCredential {
        method
    } else {
        SshAuthMethod::PrivateKey
    };
    // A redial must get in the way the session did: another method (the
    // server now takes the password only as a keyboard-interactive answer,
    // or the other way round) may put it in another root, so it is a changed
    // target, never accepted under the method recorded first.
    if pinned.is_some_and(|pinned| pinned != succeeded) {
        return Err(ProviderError::TargetChanged);
    }
    let _ = auth_method.set(succeeded);
    // Pinned only now that it got in: a key the server refused is not the
    // session's, and a retry reads the file again (P1).
    if let Some(key) = offered_key {
        let _ = private_key.set(key);
    }
    Ok(handle)
}

/// SHA-256 fingerprint of a key's public half, in OpenSSH's `SHA256:` form:
/// the value recorded at login and compared again before a delta login.
fn public_key_sha256(key: &keys::PrivateKey) -> String {
    key.public_key()
        .fingerprint(keys::HashAlg::Sha256)
        .to_string()
}

/// The key a login offers: the one the session already got in with, else
/// the file's, parsed now. Read only: `ssh_login_pinned` pins it once the
/// server accepts it, so a file replacement after the connection was
/// authorized cannot change any lazy pool worker's authentication, and a key
/// that was refused is never kept (P1).
fn captured_key(
    config: &SftpConfig,
    captured: &std::sync::OnceLock<Arc<keys::PrivateKey>>,
) -> Result<Arc<keys::PrivateKey>, ProviderError> {
    if let Some(key) = captured.get() {
        return Ok(key.clone());
    }
    let key_path = config.private_key_path.as_ref().ok_or_else(|| {
        ProviderError::AuthenticationFailed("No private key path specified".to_string())
    })?;

    let expanded_path = SftpProvider::expand_home_path(key_path);

    tracing::info!("SSH: Loading private key from {}", expanded_path);

    // Load and parse the key using russh's built-in key loading
    use secrecy::ExposeSecret;
    let passphrase_str = config
        .key_passphrase
        .as_ref()
        .map(|s| s.expose_secret().to_string());
    let key_pair = keys::load_secret_key(&expanded_path, passphrase_str.as_deref())
        .map_err(|e| ProviderError::AuthenticationFailed(format!("Failed to load key: {}", e)))?;

    Ok(Arc::new(key_pair))
}

/// The refusal of a server that takes the key as the first of two factors
/// when the profile has no password.
const PASSWORD_ALSO_WANTED: &str =
    "The server accepted the key and also asks for a password, and none is set";

/// How a server took the password.
enum PasswordLogin {
    Password,
    /// Only as the answer to a keyboard-interactive prompt.
    KeyboardInteractive,
}

/// Log in with the password, then with keyboard-interactive as a fallback:
/// many servers, SourceForge among them, take it only there. `None` when the
/// server refuses both.
async fn authenticate_with_password(
    config: &SftpConfig,
    handle: &mut Handle<SshHandler>,
    password: &secrecy::SecretString,
) -> Result<Option<PasswordLogin>, ProviderError> {
    use russh::client::KeyboardInteractiveAuthResponse;
    use secrecy::ExposeSecret;
    let pw = password.expose_secret().to_string();
    let result = handle
        .authenticate_password(&config.username, &pw)
        .await
        .map_err(|e| ProviderError::AuthenticationFailed(format!("Password auth failed: {}", e)))?;
    if matches!(result, AuthResult::Success) {
        return Ok(Some(PasswordLogin::Password));
    }
    tracing::info!("SSH: Password auth not accepted, trying keyboard-interactive...");
    let ki_result = handle
        .authenticate_keyboard_interactive_start(&config.username, None::<String>)
        .await
        .map_err(|e| {
            ProviderError::AuthenticationFailed(format!("Keyboard-interactive auth failed: {}", e))
        })?;
    let accepted = match ki_result {
        KeyboardInteractiveAuthResponse::Success => true,
        KeyboardInteractiveAuthResponse::Failure { .. } => false,
        KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
            // Server asks for responses - send password for each prompt
            let responses: Vec<String> = prompts.iter().map(|_| pw.clone()).collect();
            let resp = handle
                .authenticate_keyboard_interactive_respond(responses)
                .await
                .map_err(|e| {
                    ProviderError::AuthenticationFailed(format!(
                        "Keyboard-interactive respond failed: {}",
                        e
                    ))
                })?;
            matches!(resp, KeyboardInteractiveAuthResponse::Success)
        }
    };
    Ok(accepted.then_some(PasswordLogin::KeyboardInteractive))
}

/// What the server said of the key.
enum KeyLogin {
    Accepted,
    /// Accepted as the first of two factors (`partial success`, RFC 4252
    /// section 5.1): the login goes on with another credential.
    MoreNeeded,
    Refused,
}

/// Authenticate using SSH private key
async fn authenticate_with_key(
    config: &SftpConfig,
    handle: &mut Handle<SshHandler>,
    key_pair: Arc<keys::PrivateKey>,
) -> Result<KeyLogin, ProviderError> {
    // A1 finding: RSA keys authenticated with `None` (= ssh-rsa /
    // SHA-1) are rejected by OpenSSH 8.8+ because RSA-SHA1 is
    // disabled by default. We have to negotiate rsa-sha2-512 or
    // rsa-sha2-256 depending on the key type. For non-RSA keys
    // (ed25519, ecdsa) the hash is baked into the algorithm name so
    // `None` is correct and required.
    //
    // Strategy: try SHA-512 first (RFC 8332 preference), fall back
    // to SHA-256 on auth failure, then fall back to no-hash (ssh-rsa
    // SHA-1) for ancient servers that still accept it. Non-RSA
    // keys take the `None` path directly.
    let is_rsa = matches!(key_pair.algorithm(), Algorithm::Rsa { .. });

    let attempts: Vec<Option<HashAlg>> = if is_rsa {
        vec![Some(HashAlg::Sha512), Some(HashAlg::Sha256), None]
    } else {
        vec![None]
    };

    let mut last_auth_error: Option<String> = None;
    for hash in attempts {
        let key_with_hash = PrivateKeyWithHashAlg::new(key_pair.clone(), hash);
        match handle
            .authenticate_publickey(&config.username, key_with_hash)
            .await
        {
            Ok(AuthResult::Success) => return Ok(KeyLogin::Accepted),
            Ok(AuthResult::Failure {
                partial_success: true,
                ..
            }) => return Ok(KeyLogin::MoreNeeded),
            Ok(AuthResult::Failure { .. }) => {
                // Next hash algorithm; OpenSSH returns this for
                // "publickey accepted but signature algo rejected".
                continue;
            }
            Err(e) => {
                last_auth_error = Some(e.to_string());
                continue;
            }
        }
    }

    if let Some(err) = last_auth_error {
        return Err(ProviderError::AuthenticationFailed(format!(
            "Key authentication failed after RSA SHA-512/256/1 negotiation attempts: {err}"
        )));
    }
    Ok(KeyLogin::Refused)
}

/// The folder a session opens in: the profile's start folder, resolved from
/// the login folder (`docs` is `~/docs`, as OpenSSH, WinSCP and rclone read
/// it), or the login folder when there is none. SFTP read `docs` from `/`
/// while its SCP fallback read it from the login folder, so one profile opened
/// two folders depending on the transport.
pub(crate) fn resolve_start_dir(home: &str, initial: Option<&str>) -> String {
    match initial.filter(|p| !p.is_empty()) {
        Some(initial) => resolve_remote_path(home, home, initial),
        None => home.to_string(),
    }
}

/// `path` as an absolute remote path: absolute as given, relative to
/// `current`, `~` and `~/...` under `home`, `.` and `..` from `current`.
/// SFTP and SCP resolve paths the same way.
pub(crate) fn resolve_remote_path(current: &str, home: &str, path: &str) -> String {
    if path.starts_with('/') {
        path.to_string()
    } else if path.is_empty() || path == "." {
        current.to_string()
    } else if path == ".." {
        let parent = Path::new(current)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| "/".to_string());
        if parent.is_empty() {
            "/".to_string()
        } else {
            parent
        }
    } else if path == "~" {
        home.to_string()
    } else if let Some(stripped) = path.strip_prefix("~/") {
        format!("{}/{}", home.trim_end_matches('/'), stripped)
    } else {
        format!("{}/{}", current.trim_end_matches('/'), path)
    }
}

/// Test `S_IFLNK` on a raw SFTP mode word.
///
/// `SSH_FXP_READDIR` replies carry each entry's own attributes with `lstat`
/// semantics, so the symlink bit is already in hand and the listing needs no
/// extra `SSH_FXP_LSTAT` per entry. This is the same assumption rclone's sftp
/// backend makes.
///
/// Returns `None` when the mode carries no file-type bits at all. Some
/// embedded firmware sends permission bits only, and an unknown type must be
/// probed rather than silently read as "not a symlink": `list` would then
/// hand a symlink-to-directory to callers as a real directory, and every
/// recursive walk would follow it (`GAP-A02`).
fn symlink_bit(mode: u32) -> Option<bool> {
    match mode & S_IFMT {
        0 => None,
        file_type => Some(file_type == S_IFLNK),
    }
}

/// Format Unix permissions as rwx string
pub(crate) fn format_permissions(mode: u32, is_dir: bool) -> String {
    let user = format!(
        "{}{}{}",
        if mode & 0o400 != 0 { 'r' } else { '-' },
        if mode & 0o200 != 0 { 'w' } else { '-' },
        if mode & 0o100 != 0 { 'x' } else { '-' }
    );
    let group = format!(
        "{}{}{}",
        if mode & 0o040 != 0 { 'r' } else { '-' },
        if mode & 0o020 != 0 { 'w' } else { '-' },
        if mode & 0o010 != 0 { 'x' } else { '-' }
    );
    let other = format!(
        "{}{}{}",
        if mode & 0o004 != 0 { 'r' } else { '-' },
        if mode & 0o002 != 0 { 'w' } else { '-' },
        if mode & 0o001 != 0 { 'x' } else { '-' }
    );
    format!(
        "{}{}{}{}",
        if is_dir { 'd' } else { '-' },
        user,
        group,
        other
    )
}

/// In SCP mode the connection's SCP provider answers: every operation goes to
/// it, and every capability is its answer, so nothing SFTP-only (ranges,
/// resume, read-ahead, delta sync, re-dialled pools) is offered.
macro_rules! in_scp_mode {
    ($self:ident.$method:ident($($arg:expr),*).await) => {
        if let Some(scp) = $self.scp.as_mut() {
            return scp.$method($($arg),*).await;
        }
    };
    ($self:ident.$method:ident($($arg:expr),*)) => {
        if let Some(scp) = $self.scp.as_ref() {
            return scp.$method($($arg),*);
        }
    };
}

#[async_trait]
impl StorageProvider for SftpProvider {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    /// `SSH_FXP_RMDIR` (and `rmdir` in SCP mode) is refused by the server for
    /// a directory that is not empty, and SFTP keeps no trash. Not on a server
    /// whose RMDIR takes the content along ([`rmdir_takes_contents`]).
    fn rmdir_is_final_and_empty_only(&self) -> bool {
        !rmdir_takes_contents(&self.config.host)
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::Sftp
    }

    fn display_name(&self) -> String {
        format!("{}@{}", self.config.username, self.config.host)
    }

    fn endpoint_identity(&self) -> crate::transfer_dag::EndpointIdentity {
        crate::transfer_dag::EndpointIdentity::new("sftp", &self.config.host, &self.config.username)
    }

    async fn connect(&mut self) -> Result<(), ProviderError> {
        tracing::info!(
            "SFTP: Connecting to {}:{}",
            self.config.host,
            self.config.port
        );
        // The posix-rename answer and its session belong to the connection
        // that was asked: after a dropped transport and a new dial it would be
        // a dead session, and every replace would fail on it. The same holds
        // for the read-ahead's session, and for what the host answered on a hash.
        self.posix_rename = PosixRenameSupport::Unasked;
        *self.readahead_session.get_mut() = ReadaheadSupport::Unasked;
        self.host_hash = HostHashMemory::default();
        // A reconnect over a connection still held (the GUI's silent
        // reconnect after a stalled session) closes it first instead of
        // overwriting the handle.
        self.sftp = None;
        self.scp = None;
        self.retire_ssh_connection().await;

        let auth_method = Arc::new(std::sync::OnceLock::new());
        if let Some(method) = self
            .connection_spec
            .as_ref()
            .and_then(|s| s.pinned_auth_method)
        {
            let _ = auth_method.set(method);
        }
        let private_key = Arc::new(std::sync::OnceLock::new());
        if let Some(key) = self
            .connection_spec
            .as_ref()
            .and_then(|s| s.pinned_private_key.clone())
        {
            let _ = private_key.set(key);
        }
        let handle = ssh_login_pinned(
            &self.config,
            self.compression_enabled,
            self.host_key_sha256_hex.clone(),
            private_key.clone(),
            auth_method.clone(),
        )
        .await?;

        tracing::info!("SFTP: Authenticated successfully, opening SFTP channel...");

        // Open SFTP subsystem channel
        let mut channel = handle.channel_open_session().await.map_err(|e| {
            ProviderError::ConnectionFailed(format!("Failed to open session channel: {}", e))
        })?;
        let wait = std::time::Duration::from_secs(self.config.timeout_secs.max(1));
        let opened = match request_sftp_subsystem(&mut channel, wait).await? {
            Ok(()) => SftpChannel::open(channel.into_stream()).await,
            // `request_sftp_subsystem` closed the channel, so a server with
            // one session per connection (`MaxSessions 1`) accepts the SCP
            // channel that follows.
            Err(no_sftp) => Err(SftpOpenError::NoSftp(no_sftp)),
        };
        // A channel that ended because the whole connection did, while SFTP
        // was asked for or before the server's VERSION, is a dropped
        // connection, not a server without SFTP.
        if matches!(opened, Err(SftpOpenError::NoSftp(NoSftp::Ended))) && handle.is_closed() {
            return Err(ProviderError::ConnectionLost(
                "the SSH connection ended while SFTP was being started".to_string(),
            ));
        }
        let handle = Arc::new(TokioMutex::new(handle));
        match opened {
            Ok(sftp) => {
                // Get home directory (canonicalize ".")
                let home = until_sftp_ends(&sftp.ended, sftp.canonicalize("."))
                    .await
                    .map_err(|e| {
                        ProviderError::ConnectionFailed(format!(
                            "Failed to get home directory: {}",
                            e
                        ))
                    })?;

                self.home_dir = home;

                // SFTP names are separated only by `/`. A backslash is a
                // filename character, including in a relative start folder.
                // Ordinary `.` and `..` navigation stays in `resolve_remote_path`.
                self.current_dir =
                    resolve_start_dir(&self.home_dir, self.config.initial_path.as_deref());

                self.ssh_handle = Some(handle);
                self.delta_session = Some(crate::delta_sync_rsync::DeltaSessionKey::new());
                self.sftp = Some(sftp);
            }
            Err(SftpOpenError::NoSftp(no_sftp)) => {
                self.continue_in_scp_mode(handle, no_sftp).await?;
            }
            Err(e) => {
                return Err(ProviderError::ConnectionFailed(format!(
                    "Failed to create SFTP session: {e}"
                )));
            }
        }

        // PD-SFTP-1: capture a secure connection spec now, while
        // `self.config` still holds the secrets (`provider_connect`
        // zeroizes the outer config only after this returns). The pinned
        // host-key fingerprint was populated by `SshHandler` during the
        // handshake; preserve an earlier pin if this dial reused one.
        let prior_pin = self
            .connection_spec
            .as_ref()
            .and_then(|s| s.pinned_host_key_sha256.clone());
        let prior_key_pin = self
            .connection_spec
            .as_ref()
            .and_then(|s| s.pinned_key_sha256.clone());
        self.connection_spec = Some(SftpConnectionSpec {
            pinned_key_sha256: prior_key_pin
                .or_else(|| private_key.get().map(|key| public_key_sha256(key))),
            pinned_private_key: private_key.get().cloned(),
            pinned_auth_method: auth_method.get().copied(),
            host: self.config.host.clone(),
            port: self.config.port,
            username: self.config.username.clone(),
            password: self.config.password.clone(),
            private_key_path: self.config.private_key_path.clone(),
            key_passphrase: self.config.key_passphrase.clone(),
            initial_path: self.config.initial_path.clone(),
            timeout_secs: self.config.timeout_secs,
            pinned_host_key_sha256: self.host_key_sha256_hex.get().cloned().or(prior_pin),
            scp_fallback: self.scp_fallback,
        });

        tracing::info!(
            "SFTP: Connected successfully to {} (home: {})",
            self.config.host,
            self.home_dir
        );
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        tracing::info!("SFTP: Disconnecting from {}", self.config.host);

        // Close SFTP session
        if let Some(sftp) = self.sftp.take() {
            let _ = sftp.close().await;
        }
        // SCP mode runs on this provider's connection, closed below.
        if let Some(mut scp) = self.scp.take() {
            let _ = scp.disconnect().await;
        }

        // The posix-rename answer belongs to the connection that was asked,
        // not to this struct: the next `connect()` may reach a different
        // server, and an inherited "Absent" would refuse a replace the new
        // server can do. The read-ahead's session goes with its connection.
        self.posix_rename = PosixRenameSupport::Unasked;
        *self.readahead_session.get_mut() = ReadaheadSupport::Unasked;

        // Close SSH handle. Arc<Mutex<_>> means other clones (e.g. rsync-over-SSH borrowers)
        // may still hold references; the disconnect message is sent through the shared sender,
        // which is exactly what we want: the session is tore down once for everyone.
        self.delta_session = None;
        if let Some(handle) = self.ssh_handle.take() {
            let guard = handle.lock().await;
            let _ = guard
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await;
        }

        self.current_dir = "/".to_string();
        self.home_dir = "/".to_string();

        tracing::info!("SFTP: Disconnected");
        Ok(())
    }

    fn is_connected(&self) -> bool {
        in_scp_mode!(self.is_connected());
        self.sftp
            .as_ref()
            .is_some_and(|sftp| !sftp.ended.is_cancelled())
    }

    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        in_scp_mode!(self.list(path).await);
        // A list clone starts without a channel, like a transfer clone. Dial
        // through the pinned connection spec before the first READDIR instead
        // of manufacturing a transport failure for the walker's retry path.
        self.ensure_connected().await?;
        let sftp = self.get_sftp()?;
        let full_path = self.normalize_path(path);

        tracing::debug!("SFTP: Listing directory: {}", full_path);

        let entries = match until_sftp_ends(&sftp.ended, sftp.read_dir(&full_path)).await {
            Ok(entries) => entries,
            Err(e) => {
                return Err(match classify_sftp_list_err(e) {
                    SftpListFailure::Decided(error) => error,
                    SftpListFailure::Ambiguous(message) => resolve_ambiguous_list_failure(
                        message,
                        map_sftp_try_exists(
                            until_sftp_ends(&sftp.ended, sftp.try_exists(&full_path)).await,
                        ),
                    ),
                })
            }
        };

        // Build the work list from the READDIR reply without any further I/O.
        // Every entry's own attributes are already in hand; a follow-up request
        // is needed only for the attr-less-server recovery and for real
        // symlinks. Collect them first, then resolve those follow-ups
        // concurrently over the one SFTP channel below instead of awaiting one
        // entry at a time (lever 2). `entry.metadata()` returns owned, Copy
        // attributes, so nothing borrows the directory reader past this loop.
        let mut pending = Vec::new();
        for entry in entries {
            let name = entry.file_name();

            // Skip . and ..
            if name == "." || name == ".." {
                continue;
            }

            // Tolerate malformed directory entries instead of letting one
            // bad name break the whole listing (FileZilla fzssh 1.2.1 class).
            // russh-sftp already decodes names with from_utf8_lossy, so a
            // non-UTF8 name survives as replacement chars; an empty name is
            // the only remaining unusable case and is skipped with a log.
            if name.is_empty() {
                tracing::warn!(
                    "SFTP: skipping directory entry with empty name in {}",
                    full_path
                );
                continue;
            }

            let entry_path = if full_path == "/" {
                format!("/{}", name)
            } else {
                format!("{}/{}", full_path.trim_end_matches('/'), name)
            };

            pending.push((name, entry_path, entry.metadata()));
        }

        // Max metadata follow-ups in flight over the single SFTP channel.
        // russh-sftp tags each request with an id from an atomic counter and
        // demultiplexes replies by id, and every SftpSession method takes
        // &self, so these pipeline on one connection with no extra sockets and
        // no trait change. 48 matches rclone's sftp backend default. After
        // lever 1 a well-behaved server issues no follow-up at all for a plain
        // file or directory, so this only bites for symlink-heavy trees and
        // for capability-poor servers, which is exactly where the serial walk
        // used to stall.
        const LIST_FOLLOWUP_CONCURRENCY: usize = 48;

        use futures_util::stream::StreamExt;
        let mut result: Vec<RemoteEntry> = futures_util::stream::iter(pending)
            .map(|(name, entry_path, readdir_attrs)| async move {
                let mut remote_entry =
                    Self::metadata_to_entry(name.clone(), entry_path.clone(), &readdir_attrs);

                // Minimal/embedded SFTP servers (some NAS firmware) omit file
                // attributes in READDIR replies. Without permission bits neither
                // our code nor russh-sftp's file_type() can tell a directory
                // from a file, so metadata_to_entry reports it as a file and the
                // directory becomes unenterable. Recover with an explicit STAT,
                // which these servers answer with full attributes (FileZilla
                // fzssh 1.2.1 / rclone sftp behaviour for capability-poor
                // servers). Bounded to the attr-less case so well-behaved
                // servers pay no extra round-trip.
                if remote_entry.permissions.is_none() {
                    if let Ok(stat) = until_sftp_ends(&sftp.ended, sftp.metadata(&entry_path)).await
                    {
                        remote_entry =
                            Self::metadata_to_entry(name.clone(), entry_path.clone(), &stat);
                    }
                }

                // Check if it's a symlink. The READDIR attributes already carry
                // the entry's own mode (lstat semantics), so a well-behaved
                // server answers this for free. Only when the server sent no
                // file-type bits do we spend an SSH_FXP_LSTAT: note that
                // `remote_entry` may by then hold the recovered STAT attributes,
                // which follow the link and so can never show S_IFLNK.
                let is_symlink = match readdir_attrs.permissions.and_then(symlink_bit) {
                    Some(flag) => flag,
                    None => until_sftp_ends(&sftp.ended, sftp.symlink_metadata(&entry_path))
                        .await
                        .ok()
                        .and_then(|link_meta| link_meta.permissions)
                        .and_then(symlink_bit)
                        .unwrap_or(false),
                };

                if is_symlink {
                    remote_entry.is_symlink = true;
                    if let Ok(target) =
                        until_sftp_ends(&sftp.ended, sftp.read_link(&entry_path)).await
                    {
                        remote_entry.link_target = Some(target);
                    }
                    // Type, size and date are the target's, read as `stat`
                    // reads them: metadata() follows the link. The link's own
                    // date here made a synced file look changed as soon as
                    // `stat` was asked. A target that cannot be read leaves
                    // what the link says of itself.
                    if let Ok(target_meta) =
                        until_sftp_ends(&sftp.ended, sftp.metadata(&entry_path)).await
                    {
                        let target =
                            Self::metadata_to_entry(name.clone(), entry_path.clone(), &target_meta);
                        remote_entry.is_dir = target.is_dir;
                        remote_entry.size = target.size;
                        remote_entry.modified = target.modified;
                    }
                }

                remote_entry
            })
            .buffer_unordered(LIST_FOLLOWUP_CONCURRENCY)
            .collect()
            .await;

        // The follow-ups drop their errors on purpose (a server that refuses
        // one STAT still lists), so one cut by the end of the transport left
        // its entry half read, as a file with no mode. That is a lost
        // connection, which the caller reconnects for, not a listing.
        if sftp.ended.is_cancelled() {
            return Err(ProviderError::ConnectionLost(
                SFTP_TRANSPORT_ENDED.to_string(),
            ));
        }

        // Sort: directories first, then by name. buffer_unordered yields in
        // completion order, so the tiebreak on the exact name (not only the
        // lowercased one) keeps the output fully deterministic no matter which
        // follow-up finished first.
        result.sort_by(|a, b| match (a.is_dir, b.is_dir) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => a
                .name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.name.cmp(&b.name)),
        });

        tracing::debug!("SFTP: Listed {} entries", result.len());
        Ok(result)
    }

    async fn pwd(&mut self) -> Result<String, ProviderError> {
        in_scp_mode!(self.pwd().await);
        Ok(self.current_dir.clone())
    }

    /// A relative name is joined to this session's working directory, as
    /// every SFTP read does, and its folder goes through the server's
    /// `realpath`; the last component is kept as named, so a link stays the
    /// link the user asked for.
    async fn server_absolute_path(&mut self, path: &str) -> Result<String, ProviderError> {
        if path.starts_with('/') {
            return Ok(path.to_string());
        }
        // The name must be a file's own: `.`, `..` or a trailing slash name a
        // folder, which the lexical join below would turn into its parent's
        // entry.
        if matches!(path.rsplit('/').next(), None | Some("" | "." | "..")) {
            return Err(ProviderError::InvalidPath(path.to_string()));
        }
        let lexical = self.normalize_path(path);
        let Some(sftp) = &self.sftp else {
            return Err(ProviderError::NotConnected);
        };
        let (folder, name) = match lexical.rsplit_once('/') {
            Some((folder, name)) if !name.is_empty() && name != "." && name != ".." => {
                (if folder.is_empty() { "/" } else { folder }, name)
            }
            _ => return Err(ProviderError::InvalidPath(lexical)),
        };
        let real_folder = until_sftp_ends(&sftp.ended, sftp.canonicalize(folder))
            .await
            .map_err(|e| ProviderError::InvalidPath(format!("realpath {folder}: {e}")))?;
        Ok(format!("{}/{}", real_folder.trim_end_matches('/'), name))
    }

    async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
        in_scp_mode!(self.cd(path).await);
        let sftp = self.get_sftp()?;
        let full_path = self.normalize_path(path);

        // Verify the directory exists. Transport-level failures (server
        // idle reaper, broken pipe) are routed to ConnectionLost so the
        // command layer can reconnect+replay instead of misclassifying
        // them as a missing path.
        let metadata = match until_sftp_ends(&sftp.ended, sftp.metadata(&full_path)).await {
            Ok(metadata) => metadata,
            Err(e) => {
                return Err(classify_sftp_stat_failure(
                    sftp,
                    &full_path,
                    e,
                    "Failed to change directory",
                )
                .await)
            }
        };

        if let Some(perms) = metadata.permissions {
            if (perms & 0o170000) != 0o040000 {
                return Err(ProviderError::InvalidPath(format!(
                    "{} is not a directory",
                    full_path
                )));
            }
        }

        self.current_dir = full_path;
        tracing::debug!("SFTP: Changed directory to {}", self.current_dir);
        Ok(())
    }

    async fn cd_up(&mut self) -> Result<(), ProviderError> {
        in_scp_mode!(self.cd_up().await);
        self.cd("..").await
    }

    fn download_was_refused(&self) -> bool {
        in_scp_mode!(self.download_was_refused());
        self.download_time.is_refused()
    }

    fn take_download_time(&mut self, source_refused: bool) -> Option<String> {
        if let Some(scp) = self.scp.as_mut() {
            return scp.take_download_time(source_refused);
        }
        self.download_time.take(source_refused)
    }

    fn expect_moved_source(&mut self) {
        if let Some(scp) = self.scp.as_mut() {
            return scp.expect_moved_source();
        }
        self.download_time.expect_moved();
    }

    async fn content_digest(
        &mut self,
        remote_path: &str,
        size_hint: Option<u64>,
    ) -> Option<super::content_check::ContentDigest> {
        use super::content_check::{reading_limit, worth_asking, ContentDigest};
        if !self.host_hash.worth_asking() || !worth_asking(ProviderType::Sftp) {
            return None;
        }
        // A transfer worker dials on its first file, and this comes before it.
        self.ensure_connected().await.ok()?;
        // The host reads the whole file, so its limit needs the size.
        let size = match size_hint {
            Some(size) => Some(size),
            None => self.size(remote_path).await.ok(),
        };
        let answer = tokio::time::timeout(reading_limit(size), self.checksum(remote_path)).await;
        let Ok(answer) = answer else {
            self.host_hash.stalled();
            return None;
        };
        let digest = answer
            .ok()
            .and_then(|digests| ContentDigest::strongest(&digests));
        self.host_hash.answered(digest.is_some());
        digest
    }

    async fn download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        in_scp_mode!(self.download(remote_path, local_path, on_progress).await);
        self.download_with_size_hint(remote_path, local_path, None, on_progress)
            .await
    }

    async fn download_with_size_hint(
        &mut self,
        remote_path: &str,
        local_path: &str,
        size_hint: Option<u64>,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        in_scp_mode!(
            self.download_with_size_hint(remote_path, local_path, size_hint, on_progress)
                .await
        );
        let resume_in_place = std::mem::take(&mut self.resume_in_place);
        self.ensure_connected().await?;
        self.download_time.begin();
        let sftp = self.get_sftp()?;
        let full_path = self.normalize_path(remote_path);

        tracing::info!("SFTP: Downloading {} to {}", full_path, local_path);

        // Speculate on the serial path for a hint of at most one buffer:
        // STAT and OPEN can share a round trip on the multiplexed session.
        // The hint selects only this optimization; the fresh STAT still drives
        // path selection, termination, throttling, resume and progress.
        // A stale hint or an explicit fast-path setting can select a different
        // downloader below, which closes the speculative handle first.
        let small_enough_for_serial =
            matches!(size_hint, Some(hint) if hint <= self.buffer_size as u64);
        let (metadata, preopened) = if small_enough_for_serial {
            let (metadata, opened) = tokio::join!(
                until_sftp_ends(&sftp.ended, sftp.metadata(&full_path)),
                until_sftp_ends(&sftp.ended, sftp.open(&full_path)),
            );
            (metadata, Some(opened))
        } else {
            (
                until_sftp_ends(&sftp.ended, sftp.metadata(&full_path)).await,
                None,
            )
        };
        let metadata = match metadata {
            Ok(metadata) => metadata,
            Err(error) => {
                // OPEN may have succeeded independently of STAT. Finish its
                // CLOSE before returning, including on servers that deny STAT.
                if let Some(Ok(file)) = preopened {
                    close_sftp_file(file, &sftp.ended).await;
                }
                return Err(
                    classify_sftp_stat_failure(sftp, &full_path, error, "Failed to stat").await,
                );
            }
        };
        // SFTP answers no time with the data: the reading of the open handle
        // below is the closest to it, and this one stands in when it has none.
        let mut read_time =
            Self::metadata_to_entry(String::new(), String::new(), &metadata).modified;
        let mut total_size = metadata.size.unwrap_or(0);
        // The version a part resumed below must have been started from.
        let mut source = RangeSourceFingerprint::of(&Self::metadata_to_entry(
            String::new(),
            full_path.clone(),
            &metadata,
        ));
        let source_provenance = super::atomic_write::ResumeSource::new(
            "sftp",
            &format!("{}:{}", self.config.host, self.config.port),
            &self.config.username,
            &full_path,
        );
        // The OPEN above is speculation, fired next to the STAT to overlap the
        // two round trips. Its failure is not the download's failure: the fresh
        // STAT can still select the pooled, read-ahead or pipelined path, and
        // each of those opens handles of its own. Aborting here would turn a
        // transient refusal, a warm worker hitting the server's handle limit
        // being the realistic one, into a failed download that used to work.
        //
        // Degrading to "no speculative handle" hides nothing: the serial path
        // opens again below and classifies the same error the same way, so a
        // genuine permission or missing-file failure still surfaces, once.
        let mut preopened = match preopened {
            Some(Ok(file)) => Some(file),
            Some(Err(e)) => {
                tracing::debug!(
                    "SFTP: speculative OPEN of {} failed ({}); continuing without it",
                    full_path,
                    e
                );
                None
            }
            None => None,
        };

        // A fast path engaging despite the hint (a stale one or an
        // explicit fast-path setting) cannot use the pre-opened handle: it runs its
        // own reads. Close it awaited, not dropped: a queued close_nowait is
        // the handle-leak shape the awaited close was added for.
        macro_rules! close_preopened {
            () => {
                if let Some(file) = preopened.take() {
                    close_sftp_file(file, &sftp.ended).await;
                }
            };
        }

        // PD-SFTP-2: intra-file parallelism. Engaged only when the user opted
        // in (`set_multi_thread_download(streams >= 2, ...)`), the file is
        // at/above the cutoff, and a real connection spec exists so we can
        // re-dial N independent SSH connections (the SftpConnectionPool kind).
        // Without all three this is a no-op and the single-stream path below
        // is unchanged: honest non-regression, no protocol overclaim.
        let mut on_progress = on_progress;
        // Set when the parallel path refused to publish: the object is moving,
        // so the fallback must read it on one handle. The read-ahead and
        // pipelined paths below open several handles to the same path, a few
        // milliseconds apart, and a replacement inside that burst would put
        // the fallback back in the hole the refusal just avoided.
        let mut source_is_moving = self.download_time.is_refused();
        if source_is_moving {
            // The handle must come after the size read below, or its bytes can
            // be of the old object and their bound of the new one.
            close_preopened!();
        }
        // R21: the provider gate method (shared planner: explicit cutoff +
        // provider floor via the setter, 16 clamp, 1 MiB minimum window), so
        // the single-file path agrees with batch and pget.
        let planned_mt = self.planned_download_segments(total_size);
        if planned_mt >= 2 && !source_is_moving && self.connection_spec.is_some() {
            close_preopened!();
            // Half of the callback goes with the attempt and half stays, so
            // the path a refusal falls back to keeps reporting.
            let (attempt_progress, fallback_progress) = share_progress(on_progress.take());
            on_progress = fallback_progress;
            match self
                .parallel_download_if_unchanged(
                    remote_path,
                    &full_path,
                    local_path,
                    total_size,
                    attempt_progress,
                )
                .await
            {
                Ok(true) => return Ok(()),
                // Refused, not failed: the object is not the one the windows
                // were planned for, or it could not be read again to prove it
                // stayed put. One stream reads one consistent view, which is
                // exactly what the parallel path could not promise, so take
                // the path below instead of failing a download that has a
                // correct way to finish.
                Ok(false) => {
                    source_is_moving = true;
                    self.download_time.refused();
                }
                Err(e) => return Err(e),
            }
        }

        // Sliding-window read-ahead downloader (our own, no crate fork). Takes
        // precedence over PD-PIPE-1 when provider state selects it. Same
        // guardrails: known size, no active
        // bandwidth cap (the serial loop owns precise throttling).
        if let Some(requested_window) = self.sftp_readahead.requested_window() {
            if !source_is_moving
                && total_size > 0
                && self.download_limit_bps == 0
                && crate::transfer_dag::governor::global()
                    .bandwidth()
                    .is_unlimited()
                && sftp_readahead_local_path_is_eligible(local_path)
            {
                if let Some(window) = effective_sftp_readahead_window(
                    requested_window,
                    self.buffer_size,
                    total_size,
                    1,
                ) {
                    close_preopened!();
                    let reads = self.readahead_session().await;
                    let sftp = self.get_sftp()?;
                    let cancel = {
                        let mut slot = self
                            .transfer_cancel
                            .lock()
                            .expect("transfer cancel mutex poisoned");
                        *slot = CancellationToken::new();
                        slot.clone()
                    };
                    let (attempt_progress, fallback_progress) = share_progress(on_progress.take());
                    on_progress = fallback_progress;
                    match sftp_readahead_download(
                        sftp,
                        reads.as_ref(),
                        &full_path,
                        total_size,
                        local_path,
                        self.buffer_size,
                        window,
                        attempt_progress,
                        &cancel,
                        Arc::clone(&self.fail_readahead_write),
                    )
                    .await
                    {
                        Ok(()) => {
                            self.download_time.read(read_time);
                            return Ok(());
                        }
                        Err(e @ ProviderError::ParallelRefused(_)) => {
                            // Read on several handles and the object moved
                            // between the opens, or it is not the object the
                            // transfer was planned for: the serial path below
                            // reads on one handle.
                            tracing::warn!("{}; downloading on a single handle", e);
                            report_download_fallback(
                                "SFTP: concurrent reads could not verify one source version",
                            );
                            source_is_moving = true;
                            self.download_time.refused();
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        }

        // PD-PIPE-1: opt-in pipelined single-stream read on the *one
        // existing* SFTP session (no new connection, no pool). Off by
        // default = the serial loop below, byte-identical. Skipped when the
        // size is unknown/zero or a bandwidth limit is active (the serial
        // loop owns the exact throttling, including the process-global cap);
        // the SHA-256 live gate guards it.
        if let Some(window) = sftp_read_pipeline_window() {
            if !source_is_moving
                && total_size > 0
                && self.download_limit_bps == 0
                && crate::transfer_dag::governor::global()
                    .bandwidth()
                    .is_unlimited()
            {
                close_preopened!();
                let sftp = self.get_sftp()?;
                let mut atomic = super::atomic_write::AtomicFile::new(local_path)
                    .await
                    .map_err(|e| {
                        ProviderError::TransferFailed(format!("Failed to create local file: {}", e))
                    })?;
                let (attempt_progress, fallback_progress) = share_progress(on_progress.take());
                on_progress = fallback_progress;
                match sftp_pipelined_download(
                    sftp,
                    &full_path,
                    total_size,
                    &mut atomic,
                    self.buffer_size,
                    window,
                    attempt_progress,
                )
                .await
                {
                    Ok(()) => {
                        atomic.commit().await.map_err(|e| {
                            ProviderError::TransferFailed(format!(
                                "Failed to finalize download: {}",
                                e
                            ))
                        })?;
                        tracing::info!(
                            "SFTP: Download complete (pipelined, window={}): {} bytes",
                            window,
                            total_size
                        );
                        self.download_time.read(read_time);
                        return Ok(());
                    }
                    // Read on several handles and the object moved under
                    // them: the staged file goes with `atomic`, and the
                    // serial path below reads on one handle.
                    Err(e @ ProviderError::ParallelRefused(_)) => {
                        tracing::warn!("{}; downloading on a single handle", e);
                        report_download_fallback(
                            "SFTP: concurrent reads could not verify one source version",
                        );
                        source_is_moving = true;
                        self.download_time.refused();
                    }
                    Err(e) => return Err(e),
                }
            }
        }

        if source_is_moving {
            // Everything below is bounded by `total_size`, which was read
            // before the object moved: keeping it would publish a file cut to
            // a length that is no longer the object's.
            if let Ok(sftp) = self.get_sftp() {
                if let Ok(fresh) = Self::range_source_reading(sftp, &full_path).await {
                    if fresh.size() != total_size {
                        tracing::warn!(
                            "SFTP: {} is {} bytes now and was {}, the single-handle download uses the new size",
                            full_path,
                            fresh.size(),
                            total_size
                        );
                        total_size = fresh.size();
                    }
                    source = fresh;
                }
            }
        }

        // Open remote file
        // The handle may already be open from the STAT/OPEN overlap above.
        let mut remote_file = match preopened.take() {
            Some(file) => file,
            None => until_sftp_ends(&sftp.ended, sftp.open(&full_path))
                .await
                .map_err(|e| {
                    classify_russh_err(e, |s| {
                        ProviderError::TransferFailed(format!("Failed to open remote file: {}", s))
                    })
                })?,
        };

        // The handle is the object the bytes come from, and the STAT above can
        // be of the one before it: read to the STAT's size, a replacement
        // between the two is published cut to a length that was never its own.
        // A server that does not answer leaves the STAT's values, except for the
        // time after a refusal: that reading is of the object that moved.
        match until_sftp_ends(&sftp.ended, remote_file.metadata()).await {
            Ok(attributes) => {
                let handle = Self::metadata_to_entry(String::new(), full_path.clone(), &attributes);
                // Another time and no size: another object, of a length not known.
                // Size 0 reads it to its end and no part of the old one is kept.
                let another_object = match attributes.size {
                    Some(size) => size != total_size,
                    None => handle.modified.is_some() && handle.modified != read_time,
                };
                if another_object {
                    tracing::warn!(
                        "SFTP: {} is {} bytes on its handle and was {}, the download uses the size of the handle",
                        full_path,
                        handle.size,
                        total_size
                    );
                    total_size = handle.size;
                }
                if another_object || (attributes.size.is_some() && handle.modified.is_some()) {
                    source = RangeSourceFingerprint::of(&handle);
                }
                if source_is_moving || handle.modified.is_some() {
                    read_time = handle.modified;
                }
            }
            Err(_) if source_is_moving => read_time = None,
            Err(_) => {}
        }

        // Everything that can fail once the handle is open runs inside this
        // block, so the handle is closed, awaited, on every exit and not only
        // on the one that reaches the end. Dropping it only queues a close
        // (`close_nowait`), and a worker that now lives across thousands of
        // files (warm reuse) outran the server's per-session handle limit that
        // way ("Limit exceeded: handle limit reached" on the 5000-file review
        // cell). The awaited close used to sit on the success path alone, so a
        // failed local create, seek, read or write, and the early return for a
        // partial that already holds the whole file, all left it to Drop.
        let ended = sftp.ended.clone();
        struct StreamedDownload {
            part: super::atomic_write::ResumableFile,
            copied: Result<(u64, bool), ProviderError>,
        }
        let streamed: Result<StreamedDownload, ProviderError> = {
            // Moved in, not borrowed: a borrowed `on_progress` would make this
            // future require `Sync` from a callback that is only `Send`. The
            // remote handle is lent for the duration and closed right after.
            let remote_file = &mut remote_file;
            let ended = &ended;
            let buffer_size = self.buffer_size;
            let download_limit_bps = self.download_limit_bps;
            let source = &source;
            let source_provenance = &source_provenance;
            async move {
                // Resumable local file: writes to `.aerotmp`, KEEPS the partial on
                // cancel/error (drop) so a later re-download resumes, renames on commit.
                // A part is gone on from only when it was started from the
                // version the STAT above found, by its record.
                let opened = super::atomic_write::ResumableFile::open_for_source(
                    local_path,
                    source,
                    source_provenance,
                    resume_in_place,
                )
                .await;
                let mut resumable = opened.map_err(|e| {
                    ProviderError::TransferFailed(format!("Failed to create local file: {}", e))
                })?;

                let mut resume_offset = resumable.offset();
                // A partial larger than the current remote file is stale (the remote
                // changed): discard it and start fresh rather than appending to bad data.
                // Out of place the record has already settled it; in place the
                // destination keeps no record, and its length is all there is.
                if total_size > 0 && resume_offset > total_size {
                    resumable.discard().await.ok();
                    resumable = super::atomic_write::ResumableFile::open_fresh(local_path)
                        .await
                        .map_err(|e| {
                            ProviderError::TransferFailed(format!(
                                "Failed to create local file: {}",
                                e
                            ))
                        })?;
                    resume_offset = 0;
                }

                // Keep ownership outside the fallible read loop. The remote
                // handle closes first; an error then settles the local writer
                // before it is dropped and the attempt is reported failed.
                let copied = {
                    let resumable = &mut resumable;
                    async move {
                        // The partial already holds the whole file: nothing to read.
                        if total_size > 0 && resume_offset == total_size {
                            if let Some(ref progress) = on_progress {
                                progress(total_size, total_size);
                            }
                            return Ok((total_size, true));
                        }

                        // Resume: seek the remote read to the partial's end so we append the
                        // correct bytes instead of re-fetching from zero.
                        if resume_offset > 0 {
                            use tokio::io::AsyncSeekExt;
                            remote_file
                                .seek(std::io::SeekFrom::Start(resume_offset))
                                .await
                                .map_err(|e| {
                                    ProviderError::TransferFailed(format!(
                                        "Failed to seek for resume: {}",
                                        e
                                    ))
                                })?;
                            tracing::info!("SFTP: Resuming download from offset {}", resume_offset);
                        }

                        let transferred = sftp_serial_read(
                            remote_file,
                            resumable,
                            ended,
                            &crate::transfer_dag::governor::global(),
                            buffer_size,
                            total_size,
                            resume_offset,
                            download_limit_bps,
                            &mut on_progress,
                        )
                        .await?;
                        Ok((transferred, false))
                    }
                }
                .await;
                Ok(StreamedDownload {
                    part: resumable,
                    copied,
                })
            }
        }
        .await;

        close_sftp_file(remote_file, &ended).await;
        let StreamedDownload { part, copied } = streamed?;
        let (transferred, from_partial) = match copied {
            Ok(copied) => copied,
            Err(error) => return super::keep_failed_download(part, error).await,
        };
        part.commit().await.map_err(ProviderError::IoError)?;
        self.download_time.read(read_time);

        if from_partial {
            tracing::info!(
                "SFTP: Download already complete from partial: {} bytes",
                transferred
            );
        } else {
            tracing::info!("SFTP: Download complete: {} bytes", transferred);
        }
        Ok(())
    }

    async fn download_to_bytes(&mut self, remote_path: &str) -> Result<Vec<u8>, ProviderError> {
        in_scp_mode!(self.download_to_bytes(remote_path).await);
        let sftp = self.get_sftp()?;
        let full_path = self.normalize_path(remote_path);
        let limit = super::MAX_DOWNLOAD_TO_BYTES;

        tracing::debug!("SFTP: Reading file to bytes: {}", full_path);

        // H2: Check file size before reading to prevent OOM
        if let Ok(metadata) = until_sftp_ends(&sftp.ended, sftp.metadata(&full_path)).await {
            if metadata.size.unwrap_or(0) > limit {
                return Err(ProviderError::TransferFailed(format!(
                    "File too large for in-memory download ({:.1} MB). Use streaming download for files over {:.0} MB.",
                    metadata.size.unwrap_or(0) as f64 / 1_048_576.0,
                    limit as f64 / 1_048_576.0,
                )));
            }
        }

        let data = until_sftp_ends(&sftp.ended, sftp.read(&full_path))
            .await
            .map_err(classify_sftp_read_err)?;

        if data.len() as u64 > limit {
            return Err(ProviderError::TransferFailed(format!(
                "Download exceeded {:.0} MB size limit. Use streaming download for large files.",
                limit as f64 / 1_048_576.0,
            )));
        }

        Ok(data)
    }

    async fn download_to_bytes_capped(
        &mut self,
        remote_path: &str,
        max_bytes: u64,
    ) -> Result<Vec<u8>, ProviderError> {
        in_scp_mode!(self.download_to_bytes_capped(remote_path, max_bytes).await);
        use tokio::io::AsyncReadExt;

        let sftp = self.get_sftp()?;
        let full_path = self.normalize_path(remote_path);

        tracing::debug!(
            "SFTP: Reading file to bytes (cap {} B): {}",
            max_bytes,
            full_path
        );

        // Honest servers get rejected up front. A server that under-reports
        // `size` here is NOT trusted: the streaming loop below refuses before
        // the buffer crosses `max_bytes`, so the lying body is never fully read.
        if let Ok(metadata) = until_sftp_ends(&sftp.ended, sftp.metadata(&full_path)).await {
            if metadata.size.unwrap_or(0) > max_bytes {
                return Err(ProviderError::TransferFailed(format!(
                    "File too large for in-memory download ({:.1} MB). Cap is {:.0} MB.",
                    metadata.size.unwrap_or(0) as f64 / 1_048_576.0,
                    max_bytes as f64 / 1_048_576.0,
                )));
            }
        }

        let mut remote_file = until_sftp_ends(&sftp.ended, sftp.open(&full_path))
            .await
            .map_err(|e| {
                classify_russh_err(e, |s| {
                    ProviderError::TransferFailed(format!("Failed to open remote file: {}", s))
                })
            })?;

        // Bound the accumulator to `max_bytes`: refuse a chunk that would push
        // it over the cap instead of `read`-ing the whole file into memory.
        let buffer_size = self.buffer_size;
        let ended = sftp.ended.clone();
        let streamed: Result<Vec<u8>, ProviderError> = {
            let remote_file = &mut remote_file;
            let ended = &ended;
            async move {
                let mut data: Vec<u8> = Vec::new();
                let mut buffer = vec![0u8; buffer_size.max(4096)];
                loop {
                    let bytes_read = until_sftp_ends(ended, remote_file.read(&mut buffer))
                        .await
                        .map_err(|e| {
                        classify_russh_err(e, |s| {
                            ProviderError::TransferFailed(format!("Read error: {}", s))
                        })
                    })?;
                    if bytes_read == 0 {
                        break;
                    }
                    if data.len() as u64 + bytes_read as u64 > max_bytes {
                        return Err(ProviderError::TransferFailed(format!(
                            "Download exceeded the {:.0} MB cap (server under-reported size). Use streaming download for larger files.",
                            max_bytes as f64 / 1_048_576.0,
                        )));
                    }
                    data.extend_from_slice(&buffer[..bytes_read]);
                }
                Ok(data)
            }
        }
        .await;
        close_sftp_file(remote_file, &ended).await;
        streamed
    }

    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        // Before the SCP hand-off too: the cap is the server's, whichever
        // channel would carry the bytes.
        self.check_upload_ceiling(local_path, remote_path).await?;
        in_scp_mode!(self.upload(local_path, remote_path, on_progress).await);
        self.ensure_connected().await?;
        let sftp = self.get_sftp()?;
        let full_path = self.normalize_path(remote_path);

        tracing::info!("SFTP: Uploading {} to {}", local_path, full_path);

        // Open local file
        let mut local_file = tokio::fs::File::open(local_path).await.map_err(|e| {
            ProviderError::TransferFailed(format!("Failed to open local file: {}", e))
        })?;

        // Its size for progress reporting, and its time as the upload starts,
        // which the remote is stamped with at the end, read from the open file.
        let local_meta = local_file.metadata().await.ok();
        let total_size = local_meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let local_modified = local_meta.and_then(|m| m.modified().ok());

        tracing::info!("SFTP: Upload local file size: {} bytes", total_size);

        // Create remote file via russh_sftp (uses existing SSH session, no second connection)
        let mut remote_file = until_sftp_ends(&sftp.ended, sftp.create(&full_path))
            .await
            .map_err(|e| classify_russh_write_err(e, "Failed to create remote file"))?;
        let write_timeout = UploadRequestTimeout::raise(&sftp.session);

        let buffer_size = self.buffer_size;
        let upload_limit_bps = self.upload_limit_bps;
        let ended = sftp.ended.clone();
        let streamed: Result<u64, ProviderError> = {
            let remote_file = &mut remote_file;
            let ended = &ended;
            async move {
                let mut buffer = SftpWriteBuffer::new(buffer_size);
                let mut transferred: u64 = 0;
                let start = std::time::Instant::now();
                let global_bw = crate::transfer_dag::governor::global();

                loop {
                    let bytes_read = buffer.refill(&mut local_file).await.map_err(|e| {
                        ProviderError::TransferFailed(format!("Local read error: {}", e))
                    })?;

                    if buffer.is_done() {
                        break;
                    }

                    if bytes_read > 0 {
                        global_bw
                            .charge(
                                crate::transfer_dag::governor::TransferDirection::Upload,
                                bytes_read as u64,
                            )
                            .await;
                    }
                    let written = buffer
                        .write_next(remote_file, ended)
                        .await
                        .map_err(|e| classify_russh_write_err(e, "Remote write error"))?;

                    transferred += written as u64;

                    if let Some(ref progress) = on_progress {
                        progress(transferred, total_size);
                    }

                    if upload_limit_bps > 0 {
                        let expected = std::time::Duration::from_secs_f64(
                            transferred as f64 / upload_limit_bps as f64,
                        );
                        let elapsed = start.elapsed();
                        if expected > elapsed {
                            tokio::time::sleep(expected - elapsed).await;
                        }
                    }
                }
                Ok(transferred)
            }
        }
        .await;
        // shutdown() is the awaited close for a write handle (russh-sftp
        // File::close is equivalent). Run it on every exit, then propagate
        // the copy error if any, then a flush failure on the success path.
        // The WRITEs still in flight keep the timeout they were sent with;
        // the CLOSE goes out with the session's own, as in russh-sftp 2.x.
        drop(write_timeout);
        let shutdown_res = shutdown_sftp_file(&mut remote_file, &ended).await;
        let transferred = streamed?;
        shutdown_res.map_err(|e| classify_russh_write_err(e, "Failed to flush remote file"))?;

        self.verify_remote_upload_size(sftp, &full_path, total_size)
            .await?;

        // Keep remote mtime aligned with the local source so repeated sync
        // scans don't re-upload unchanged files just because the server stamped
        // the file with upload time.
        self.preserve_remote_mtime(sftp, &full_path, local_modified)
            .await;

        tracing::info!(
            "SFTP: Upload complete via russh_sftp: {} bytes",
            transferred
        );
        Ok(())
    }

    /// SFTP resumes an interrupted upload by appending from a byte offset, so
    /// the answer here is yes. It was left at the trait default of `false`
    /// while [`Self::resume_upload`] below was implemented and
    /// [`Self::supports_resume_upload_append`] answered true, which made the
    /// capability real and unreachable: the GUI resumed an interrupted SFTP
    /// upload and the CLI's `--partial` did not, because it consults THIS
    /// method and this one alone.
    ///
    /// Deliberately NOT unified with the two neighbours. `supports_resume_upload_append`
    /// is kept separate from the DAG hints on purpose, and that intent is
    /// documented on it; the three answer related questions to different
    /// callers, and only this one was wrong.
    fn supports_resume(&self) -> bool {
        in_scp_mode!(self.supports_resume());
        true
    }

    /// Resume an interrupted download.
    ///
    /// `download` already does the whole job: it opens the `.aerotmp` through
    /// `ResumableFile`, reads the offset OFF THAT FILE, discards a partial
    /// larger than the current remote (a changed remote must not be appended
    /// to), finalizes without reading when the partial is already complete,
    /// and seeks the remote read to the partial's end. So this method
    /// delegates rather than reimplementing, and the `offset` argument is
    /// deliberately not used: the caller measured it by stat'ing the same
    /// `.aerotmp` that `ResumableFile` opens, so re-deriving it there keeps
    /// one source of truth instead of two that can disagree.
    ///
    /// It exists because [`Self::supports_resume`] is a SHARED gate. The CLI
    /// reads it for `--partial` on upload, and `provider_transfer_executor`
    /// reads it on a download RETRY, where a non-zero partial routes to this
    /// method. Answering true without this override would have sent that retry
    /// into the trait default, which returns `NotSupported`, so a retry that
    /// used to restart the download would have failed instead. Implementing
    /// the capability on one side and advertising it on both is the defect
    /// this pairing exists to prevent.
    async fn resume_download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        _offset: u64,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        in_scp_mode!(
            self.resume_download(remote_path, local_path, _offset, on_progress)
                .await
        );
        self.download_time.begin();
        self.resume_in_place = true;
        self.download(remote_path, local_path, on_progress).await
    }

    /// SFTP can append the tail of an interrupted upload from a byte offset
    /// (the GUI "Resume" action), so the remote partial is not re-sent.
    fn supports_resume_upload_append(&self) -> bool {
        in_scp_mode!(self.supports_resume_upload_append());
        // Dosya buffers an SFTP upload until close and refuses an append,
        // so an interrupted upload starts over instead of resuming.
        sftp_upload_ceiling(&self.config.host).is_none()
    }

    fn resume_target(&self, _remote_path: &str) -> Option<crate::transfer_dag::EndpointIdentity> {
        Some(crate::transfer_dag::EndpointIdentity {
            protocol: "sftp".to_string(),
            host: format!(
                "{}:{}",
                self.config.host.trim().to_ascii_lowercase(),
                self.config.port
            ),
            account: self.config.username.clone(),
        })
    }

    /// Resume an upload. In SCP mode there is no append, and the SCP provider
    /// answers.
    async fn resume_upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        offset: u64,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        // The whole file counts: an append would cross the same cap.
        self.check_upload_ceiling(local_path, remote_path).await?;
        in_scp_mode!(
            self.resume_upload(local_path, remote_path, offset, on_progress)
                .await
        );
        let source = std::fs::File::open(local_path).map_err(ProviderError::IoError)?;
        self.append_tail(source, remote_path, offset, on_progress)
            .await
    }

    /// Append the tail of `source` onto a remote partial of exactly `offset`
    /// bytes. The WRITEs carry their position, so a partial that is shorter,
    /// longer or gone by now is refused before the first one: starting at its
    /// end instead would replace bytes nobody compared.
    async fn append_tail(
        &mut self,
        source: std::fs::File,
        remote_path: &str,
        offset: u64,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        in_scp_mode!(
            self.append_tail(source, remote_path, offset, on_progress)
                .await
        );
        use russh_sftp::protocol::OpenFlags;
        use tokio::io::AsyncSeekExt;

        self.ensure_connected().await?;

        let mut local_file = tokio::fs::File::from_std(source);
        let source_meta = local_file
            .metadata()
            .await
            .map_err(ProviderError::IoError)?;
        // The source's time as the resume starts, stamped on the remote at the end.
        let local_modified = source_meta.modified().ok();
        let total_size = source_meta.len();

        // What the remote holds now. A failure to tell, a missing file
        // included, is reported: read as 0 it once turned a resume into a full
        // upload that truncated the remote.
        let sftp = self.get_sftp()?;
        let full_path = self.normalize_path(remote_path);
        let held = until_sftp_ends(&sftp.ended, sftp.metadata(&full_path))
            .await
            .map_err(|e| classify_russh_write_err(e, "Failed to stat remote for resume"))?
            .size
            .unwrap_or(0);
        if held != offset {
            return Err(ProviderError::TransferFailed(format!(
                "cannot resume at byte {offset}: {remote_path} holds {held} bytes now"
            )));
        }
        if offset >= total_size {
            return Ok(()); // Nothing to upload
        }

        tracing::info!(
            "SFTP: Resuming upload of {} from offset {} (local {} bytes)",
            full_path,
            offset,
            total_size
        );

        // Open WRITE, without CREATE or TRUNCATE: the partial must be there.
        // Then seek to its end.
        // We seek explicitly instead of using APPEND: some servers ignore
        // the seek when APPEND is set and always write at EOF.
        let mut remote_file = until_sftp_ends(
            &sftp.ended,
            sftp.open_with_flags(&full_path, OpenFlags::WRITE),
        )
        .await
        .map_err(|e| {
            use russh_sftp::protocol::StatusCode;
            if let russh_sftp::client::error::Error::Status(status) = &e {
                match status.status_code {
                    StatusCode::PermissionDenied => {
                        return ProviderError::PermissionDenied(full_path.clone())
                    }
                    StatusCode::OpUnsupported => {
                        return ProviderError::NotSupported("SFTP resume open".into())
                    }
                    _ => {}
                }
            }
            classify_russh_write_err(e, "Failed to open remote for resume")
        })?;
        let write_timeout = UploadRequestTimeout::raise(&sftp.session);
        let buffer_size = self.buffer_size;
        let upload_limit_bps = self.upload_limit_bps;
        let ended = sftp.ended.clone();
        let streamed: Result<u64, ProviderError> = {
            let remote_file = &mut remote_file;
            let ended = &ended;
            async move {
                remote_file
                    .seek(std::io::SeekFrom::Start(offset))
                    .await
                    .map_err(|e| {
                        ProviderError::TransferFailed(format!(
                            "Failed to seek remote for resume: {}",
                            e
                        ))
                    })?;

                local_file
                    .seek(std::io::SeekFrom::Start(offset))
                    .await
                    .map_err(|e| {
                        ProviderError::TransferFailed(format!(
                            "Failed to seek local for resume: {}",
                            e
                        ))
                    })?;

                let mut buffer = SftpWriteBuffer::new(buffer_size);
                let mut transferred: u64 = offset;
                if let Some(ref progress) = on_progress {
                    progress(transferred, total_size);
                }
                let start = std::time::Instant::now();
                let global_bw = crate::transfer_dag::governor::global();

                loop {
                    let bytes_read = buffer.refill(&mut local_file).await.map_err(|e| {
                        ProviderError::TransferFailed(format!("Local read error: {}", e))
                    })?;
                    if buffer.is_done() {
                        break;
                    }
                    if bytes_read > 0 {
                        global_bw
                            .charge(
                                crate::transfer_dag::governor::TransferDirection::Upload,
                                bytes_read as u64,
                            )
                            .await;
                    }
                    let written = buffer
                        .write_next(remote_file, ended)
                        .await
                        .map_err(|e| classify_russh_write_err(e, "Remote write error"))?;
                    transferred += written as u64;
                    if let Some(ref progress) = on_progress {
                        progress(transferred, total_size);
                    }
                    if upload_limit_bps > 0 {
                        let session_bytes = transferred - offset;
                        let expected = std::time::Duration::from_secs_f64(
                            session_bytes as f64 / upload_limit_bps as f64,
                        );
                        let elapsed = start.elapsed();
                        if expected > elapsed {
                            tokio::time::sleep(expected - elapsed).await;
                        }
                    }
                }
                Ok(transferred)
            }
        }
        .await;
        // The WRITEs still in flight keep the timeout they were sent with;
        // the CLOSE goes out with the session's own, as in russh-sftp 2.x.
        drop(write_timeout);
        let shutdown_res = shutdown_sftp_file(&mut remote_file, &ended).await;
        let transferred = streamed?;
        shutdown_res.map_err(|e| classify_russh_write_err(e, "Failed to flush remote file"))?;

        self.verify_remote_upload_size(sftp, &full_path, total_size)
            .await?;

        self.preserve_remote_mtime(sftp, &full_path, local_modified)
            .await;

        tracing::info!("SFTP: Resume upload complete: {} bytes total", transferred);
        Ok(())
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        in_scp_mode!(self.mkdir(path).await);
        let sftp = self.get_sftp()?;
        let full_path = self.normalize_path(path);

        tracing::info!("SFTP: Creating directory: {}", full_path);

        match until_sftp_ends(&sftp.ended, sftp.create_dir(&full_path)).await {
            Ok(()) => Ok(()),
            Err(error) => {
                // SFTP v3 servers commonly answer generic Failure for EEXIST.
                // Only a successful directory stat can turn that into success
                // for mkdir -p callers. A file or an inconclusive probe cannot.
                let generic_failure = matches!(
                    &error,
                    russh_sftp::client::error::Error::Status(status)
                        if status.status_code == russh_sftp::protocol::StatusCode::Failure
                );
                if generic_failure
                    && until_sftp_ends(&sftp.ended, sftp.metadata(&full_path))
                        .await
                        .is_ok_and(|metadata| metadata.is_dir())
                {
                    return Err(ProviderError::AlreadyExists(full_path));
                }
                Err(classify_sftp_status_err(
                    error,
                    "Failed to create directory",
                ))
            }
        }
    }

    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        in_scp_mode!(self.delete(path).await);
        let sftp = self.get_sftp()?;
        let full_path = self.normalize_path(path);

        tracing::info!("SFTP: Deleting file: {}", full_path);

        until_sftp_ends(&sftp.ended, sftp.remove_file(&full_path))
            .await
            .map_err(|e| {
                classify_russh_err(e, |s| {
                    ProviderError::ServerError(format!("Failed to delete file: {}", s))
                })
            })?;

        Ok(())
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        in_scp_mode!(self.rmdir(path).await);
        // Dosya's SFTP gateway removes a folder with its content on RMDIR
        // (vendor docs), so the refusal below never comes: look first.
        if rmdir_takes_contents(&self.config.host) {
            self.refuse_non_empty_dir(path).await?;
        }
        let sftp = self.get_sftp()?;
        let full_path = self.normalize_path(path);

        tracing::info!("SFTP: Removing directory: {}", full_path);

        // `SSH_FXP_RMDIR` refuses a directory that is not empty on the server.
        // A reply that says so (status SSH_FX_DIR_NOT_EMPTY on v6 servers) is
        // `DirectoryNotEmpty`. OpenSSH answers a bare "Failure" that says no
        // more, so the directory is looked into: one that still holds entries
        // is `DirectoryNotEmpty` too, and only a refusal of an empty or
        // unreadable directory stays a server error (permissions, a lock).
        let refused = until_sftp_ends(&sftp.ended, sftp.remove_dir(&full_path))
            .await
            .map_err(|e| {
                classify_russh_err(e, |s| {
                    if super::ftp::reply_names_not_empty(&s) {
                        ProviderError::DirectoryNotEmpty(format!(
                            "Failed to remove directory: {}",
                            s
                        ))
                    } else {
                        ProviderError::ServerError(format!("Failed to remove directory: {}", s))
                    }
                })
            });
        match refused {
            Ok(()) => Ok(()),
            Err(ProviderError::ServerError(text)) => match self.list(&full_path).await {
                Ok(entries) if !entries.is_empty() => Err(ProviderError::DirectoryNotEmpty(
                    format!("{text} ({full_path} holds {} entries)", entries.len()),
                )),
                _ => Err(ProviderError::ServerError(text)),
            },
            Err(other) => Err(other),
        }
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        in_scp_mode!(self.rmdir_recursive(path).await);
        let full_path = self.normalize_path(path);

        tracing::info!("SFTP: Recursively removing directory: {}", full_path);

        // List all entries. Each path is built from a name the server gave,
        // and a name such as `a/../..` resolves outside the folder: every
        // one must be inside it before any of them is deleted.
        let entries =
            crate::sync_core::listing_to_remove(&full_path, self.list(&full_path).await?)?;

        // Delete all entries recursively (GAP-A02: skip symlinks to prevent following into target dirs)
        for entry in entries {
            if entry.is_symlink {
                self.delete(&entry.path).await?;
            } else if entry.is_walkable_dir() {
                // Use Box::pin to avoid infinite recursion type issues
                Box::pin(self.rmdir_recursive(&entry.path)).await?;
            } else {
                self.delete(&entry.path).await?;
            }
        }

        // Now remove the empty directory
        self.rmdir(&full_path).await
    }

    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        in_scp_mode!(self.rename(from, to).await);
        let sftp = self.get_sftp()?;
        let from_path = self.normalize_path(from);
        let to_path = self.normalize_path(to);

        if from_path == to_path {
            // OpenSSH answers a rename onto itself with an error; everywhere
            // else it is a no-op.
            return Ok(());
        }

        tracing::info!("SFTP: Renaming {} to {}", from_path, to_path);

        let refusal = match until_sftp_ends(&sftp.ended, sftp.rename(&from_path, &to_path)).await {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        // SFTP v3 refuses a taken destination with the bare SSH_FX_FAILURE,
        // which says nothing more. The destination being there is what makes
        // it AlreadyExists (the CLI's exit 9); anything else stays the
        // server's refusal.
        let failure = matches!(
            &refusal,
            russh_sftp::client::error::Error::Status(status)
                if status.status_code == russh_sftp::protocol::StatusCode::Failure
        );
        let error = classify_russh_err(refusal, |s| {
            ProviderError::ServerError(format!("Failed to rename: {}", s))
        });
        // A rename that only changes the letter case needs its own look: a
        // case-insensitive server finds the source itself at `to`. There the
        // parent listing of `to` decides, since it names each entry as
        // stored: an entry spelled exactly like `to` is another item. When
        // only the name changes case in one folder (byte-identical parents),
        // one entry is the source whichever spelling it is stored under, so
        // the name is taken only when entries spelled like `to` and like
        // `from` are both there (a case-sensitive server holding both). A
        // listing that cannot be read leaves the server's refusal as it came.
        let taken = if !failure {
            false
        } else if from_path.to_lowercase() == to_path.to_lowercase() {
            let split = |path: &str| -> (String, String) {
                match path.rsplit_once('/') {
                    Some(("", name)) => ("/".to_string(), name.to_string()),
                    Some((parent, name)) => (parent.to_string(), name.to_string()),
                    None => (".".to_string(), path.to_string()),
                }
            };
            let (to_parent, to_name) = split(&to_path);
            let (from_parent, from_name) = split(&from_path);
            let one_folder_two_spellings = from_parent == to_parent && from_name != to_name;
            match until_sftp_ends(&sftp.ended, sftp.read_dir(&to_parent)).await {
                Ok(entries) => {
                    let names: Vec<String> =
                        entries.into_iter().map(|entry| entry.file_name()).collect();
                    names.contains(&to_name)
                        && (!one_folder_two_spellings || names.contains(&from_name))
                }
                Err(_) => false,
            }
        } else {
            map_sftp_try_exists(until_sftp_ends(&sftp.ended, sftp.try_exists(&to_path)).await)
                .unwrap_or(false)
        };
        if taken {
            return Err(ProviderError::AlreadyExists(to_path));
        }
        Err(error)
    }

    async fn supports_atomic_replace(&mut self) -> Result<bool, ProviderError> {
        in_scp_mode!(self.supports_atomic_replace().await);
        Ok(self.posix_rename_session().await?.is_some())
    }

    /// What this connection learned about `posix-rename@openssh.com`, read
    /// without asking: until a replace or [`supports_atomic_replace`] has
    /// asked the server, the answer is known only after asking.
    ///
    /// [`supports_atomic_replace`]: StorageProvider::supports_atomic_replace
    fn atomic_replace_capability(&self) -> crate::transfer_dag::Capability {
        in_scp_mode!(self.atomic_replace_capability());
        match self.posix_rename {
            PosixRenameSupport::Unasked => crate::transfer_dag::Capability::SupportedAfterProbe,
            PosixRenameSupport::Available(_) => crate::transfer_dag::Capability::Supported,
            PosixRenameSupport::Absent => crate::transfer_dag::Capability::Unsupported,
        }
    }

    async fn replace(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        in_scp_mode!(self.replace(from, to).await);
        use russh_sftp::protocol::{Packet, StatusCode};

        let from_path = self.normalize_path(from);
        let to_path = self.normalize_path(to);

        tracing::info!("SFTP: Replacing {} with {}", to_path, from_path);

        // Encoded before the session is borrowed, so the borrow lives only as
        // long as the request itself.
        let payload = russh_sftp::ser::to_bytes(&PosixRenamePayload {
            oldpath: from_path.clone(),
            newpath: to_path.clone(),
        })
        .map(|bytes| bytes.to_vec())
        .map_err(|e| {
            ProviderError::ServerError(format!("Failed to encode {POSIX_RENAME_EXTENSION}: {e}"))
        })?;

        // The rename goes over a second channel of the same SSH connection,
        // so the end of the main session's transport is its end too.
        let ended = self.get_sftp()?.ended.clone();
        let Some(session) = self.posix_rename_session().await? else {
            return Err(ProviderError::NotSupported(format!(
                "cannot replace `{to_path}` atomically: this SFTP server does not announce \
                 `{POSIX_RENAME_EXTENSION}`, and plain SFTP rename is specified to refuse a \
                 destination that already exists. `{to_path}` is unchanged. To overwrite it \
                 anyway, upload over it with `put`, which truncates and rewrites in place: \
                 that is not atomic either, but it is your choice and its bad moment is a \
                 partial file rather than no file."
            )));
        };

        match until_sftp_ends(&ended, session.extended(POSIX_RENAME_EXTENSION, payload)).await {
            Ok(Packet::Status(status)) if status.status_code == StatusCode::Ok => Ok(()),
            Ok(Packet::Status(status)) => Err(ProviderError::ServerError(format!(
                "Failed to replace: {} ({:?})",
                status.error_message, status.status_code
            ))),
            Ok(_) => Err(ProviderError::ServerError(format!(
                "Failed to replace: the server answered {POSIX_RENAME_EXTENSION} with a packet \
                 that is not a status"
            ))),
            Err(e) => Err(classify_russh_err(e, |s| {
                ProviderError::ServerError(format!("Failed to replace: {s}"))
            })),
        }
    }

    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        in_scp_mode!(self.stat(path).await);
        let sftp = self.get_sftp()?;
        let full_path = self.normalize_path(path);

        let metadata = match until_sftp_ends(&sftp.ended, sftp.metadata(&full_path)).await {
            Ok(metadata) => metadata,
            Err(e) => {
                return Err(classify_sftp_stat_failure(sftp, &full_path, e, "Failed to stat").await)
            }
        };

        let name = Path::new(&full_path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| full_path.clone());

        let mut entry = Self::metadata_to_entry(name, full_path.clone(), &metadata);

        // The entry's own type, which STAT does not give (it follows a link):
        // LSTAT. When LSTAT is refused or answers no type bits, nothing says
        // the name is not a link to the file STAT read, so the entry's type
        // is marked unconfirmed and a backup receipt refuses it (T2). So is a
        // LSTAT type that is not STAT's (a directory or a FIFO where STAT read
        // a regular file): the path changed between the two calls, or the
        // server contradicts itself, and neither answer can be kept. Not over
        // a transport that ended while it was asked (checked below).
        let stat_type = metadata.permissions.map(|p| p & 0o170000);
        let link_meta = until_sftp_ends(&sftp.ended, sftp.symlink_metadata(&full_path)).await;
        match link_meta.ok().and_then(|meta| meta.permissions) {
            Some(perms) if (perms & 0o170000) == 0o120000 => {
                entry.is_symlink = true;
                if let Ok(target) = until_sftp_ends(&sftp.ended, sftp.read_link(&full_path)).await {
                    entry.link_target = Some(target);
                }
            }
            Some(perms) if (perms & 0o170000) != 0 && Some(perms & 0o170000) == stat_type => {}
            _ => crate::providers::ftp_listing::mark_entry_type_unconfirmed(&mut entry),
        }
        if sftp.ended.is_cancelled() {
            return Err(ProviderError::ConnectionLost(
                SFTP_TRANSPORT_ENDED.to_string(),
            ));
        }

        Ok(entry)
    }

    async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
        in_scp_mode!(self.size(path).await);
        // A worker of a group has not dialled yet when it is asked what the
        // server holds before its upload. The question moves no data.
        if !self.is_connected() && self.connection_spec.is_some() {
            self.ensure_connected().await?;
            in_scp_mode!(self.size(path).await);
        }
        let sftp = self.get_sftp()?;
        let full_path = self.normalize_path(path);

        let metadata = match until_sftp_ends(&sftp.ended, sftp.metadata(&full_path)).await {
            Ok(metadata) => metadata,
            Err(e) => {
                return Err(
                    classify_sftp_stat_failure(sftp, &full_path, e, "Failed to read size").await,
                )
            }
        };

        Ok(metadata.size.unwrap_or(0))
    }

    async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
        in_scp_mode!(self.exists(path).await);
        let sftp = self.get_sftp()?;
        let full_path = self.normalize_path(path);
        // An ambiguous status is settled as `stat` settles it, by listing the
        // parent: a server that answers a missing path with FAILURE said
        // nothing here, and the existence checks that write only on a
        // confirmed absence refused every new marker on it.
        match until_sftp_ends(&sftp.ended, sftp.try_exists(&full_path)).await {
            Err(e) if is_ambiguous_sftp_status(&e) => {
                match classify_sftp_stat_failure(sftp, &full_path, e, "Failed to check existence")
                    .await
                {
                    ProviderError::NotFound(_) => Ok(false),
                    other => Err(other),
                }
            }
            result => map_sftp_try_exists(result),
        }
    }

    fn supports_checksum(&self) -> bool {
        in_scp_mode!(self.supports_checksum());
        // We can attempt a server-side hash whenever the SSH session is up.
        // `checksum()` degrades to an empty map (consumers then omit) if the
        // server has no `sha256sum`: honest, like rclone.
        self.ssh_handle.is_some()
    }

    /// Gated on the same live session as `supports_checksum`: without an SSH
    /// channel there is nobody to run `sha256sum`, so the surface should offer
    /// nothing rather than a button that cannot fire.
    fn checksum_capability(&self, _path: &str) -> ChecksumCapability {
        in_scp_mode!(self.checksum_capability(_path));
        if self.ssh_handle.is_some() {
            checksum_matrix::capability(self.provider_type())
        } else {
            ChecksumCapability::default()
        }
    }

    /// Server-side SHA-256 computed by the remote host via an SSH exec
    /// channel (`sha256sum`). The file is read and hashed entirely on the
    /// server: no file content crosses the wire to us, unlike a download.
    ///
    /// Returns an empty map (not an error) when the server lacks
    /// `sha256sum`, the command exits non-zero, or the output is
    /// unparseable: callers then omit the hash, matching rclone's
    /// behaviour of silently skipping hashes a backend cannot provide.
    async fn checksum(
        &mut self,
        path: &str,
    ) -> Result<std::collections::HashMap<String, String>, ProviderError> {
        in_scp_mode!(self.checksum(path).await);
        let handle = self.ssh_handle.clone().ok_or(ProviderError::NotConnected)?;
        let full_path = self.normalize_path(path);
        // `--` ends option parsing; the path is fully single-quoted so no
        // shell metacharacter (`$()`, backtick, `;`, space, newline) in a
        // listing-derived name can break out. See `shell_quote`.
        let cmd = format!(
            "sha256sum -- {}",
            crate::providers::shell_quote::shell_quote(&full_path)?
        );

        let (stdout, _stderr, _exit) = match ssh_exec_collect(handle, &cmd, 4096).await {
            Ok(v) => v,
            // A transport/channel failure is reported as "no server hash"
            // so consumers gracefully omit rather than failing the listing.
            Err(_) => return Ok(std::collections::HashMap::new()),
        };

        // `sha256sum` prints the `<64-hex>  name` line to stdout ONLY on
        // success; on any error it writes to stderr and emits no digest.
        // A well-formed digest is therefore itself proof of success, so we
        // do not gate on the exec exit status: some SSH servers deliver
        // `exit-status` after `eof`/`close`, and `ssh_exec_collect` then
        // reports the EXIT_ABNORMAL sentinel even though stdout is complete
        // and correct (observed on the OpenSSH lab box with an SFTP
        // subsystem channel concurrently open on the same handle).
        let mut out = std::collections::HashMap::new();
        if let Some(token) = String::from_utf8_lossy(&stdout).split_whitespace().next() {
            let digest = token.to_ascii_lowercase();
            if digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()) {
                out.insert("sha256".to_string(), digest);
            }
        }
        Ok(out)
    }

    async fn keep_alive(&mut self) -> Result<(), ProviderError> {
        in_scp_mode!(self.keep_alive().await);
        // SFTP over SSH is a persistent connection
        // Just check if we're still connected
        if self.sftp.is_none() {
            return Err(ProviderError::NotConnected);
        }

        // Optionally do a simple operation to verify connection.
        // canonicalize(".") is lightweight. A failure here means the
        // server idle reaper or NAT closed the channel: classify as
        // ConnectionLost so the caller can reconnect+replay rather than
        // treating it as a permanent disconnect.
        if let Some(sftp) = &self.sftp {
            until_sftp_ends(&sftp.ended, sftp.canonicalize("."))
                .await
                .map_err(|e| {
                    classify_russh_err(e, |s| {
                        ProviderError::ConnectionLost(format!("SFTP keepalive failed: {}", s))
                    })
                })?;
        }

        Ok(())
    }

    async fn server_info(&mut self) -> Result<String, ProviderError> {
        in_scp_mode!(self.server_info().await);
        Ok(format!(
            "SFTP Server: {}:{} (user: {}, home: {})",
            self.config.host, self.config.port, self.config.username, self.home_dir
        ))
    }

    fn supports_chmod(&self) -> bool {
        in_scp_mode!(self.supports_chmod());
        true // SFTP supports chmod
    }

    async fn chmod(&mut self, path: &str, mode: u32) -> Result<(), ProviderError> {
        in_scp_mode!(self.chmod(path, mode).await);
        let sftp = self.get_sftp()?;
        let full_path = self.normalize_path(path);

        tracing::info!("SFTP: chmod {} to {:o}", full_path, mode);

        let attrs = russh_sftp::protocol::FileAttributes {
            permissions: Some(mode),
            ..Default::default()
        };

        until_sftp_ends(&sftp.ended, sftp.set_metadata(&full_path, attrs))
            .await
            .map_err(|e| {
                classify_russh_err(e, |s| {
                    ProviderError::ServerError(format!("Failed to chmod: {}", s))
                })
            })?;

        Ok(())
    }

    fn supports_symlinks(&self) -> bool {
        in_scp_mode!(self.supports_symlinks());
        true // SFTP supports symlinks
    }

    fn supports_find(&self) -> bool {
        in_scp_mode!(self.supports_find());
        true
    }

    async fn find(&mut self, path: &str, pattern: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        in_scp_mode!(self.find(path, pattern).await);
        let sftp = self.get_sftp()?;
        let root = self.normalize_path(path);
        let mut results = Vec::new();
        let mut walk = crate::sync_core::FindWalk::new(&root);
        let mut dirs_to_scan = vec![root.clone()];

        while let Some(dir) = dirs_to_scan.pop() {
            let entries = match until_sftp_ends(&sftp.ended, sftp.read_dir(&dir)).await {
                Ok(e) => e,
                // A folder that cannot be read is skipped; a connection that
                // ended is not a folder, and the rest of the walk could not
                // be read either.
                Err(e) => match classify_sftp_list_err(e) {
                    SftpListFailure::Decided(
                        lost @ (ProviderError::ConnectionLost(_)
                        | ProviderError::NotConnected
                        | ProviderError::Timeout),
                    ) => return Err(lost),
                    // The folder searched itself is not an empty result, and
                    // it fails as `list` of that folder fails.
                    SftpListFailure::Decided(error) if dir == root => return Err(error),
                    SftpListFailure::Ambiguous(message) if dir == root => {
                        return Err(resolve_ambiguous_list_failure(
                            message,
                            map_sftp_try_exists(
                                until_sftp_ends(&sftp.ended, sftp.try_exists(&dir)).await,
                            ),
                        ))
                    }
                    _ => continue,
                },
            };

            let mut listed = Vec::new();
            for entry in entries {
                let name = entry.file_name();
                if name == "." || name == ".." {
                    continue;
                }

                let entry_path = if dir == "/" {
                    format!("/{}", name)
                } else {
                    format!("{}/{}", dir.trim_end_matches('/'), name)
                };

                listed.push(Self::metadata_to_entry(name, entry_path, &entry.metadata()));
            }

            // A name that resolves outside the folder searched, or back onto
            // it, is neither followed nor reported: skipped with a warning,
            // as a folder that cannot be read is skipped.
            let sorted = walk.sort(&dir, listed);
            for (path, step) in &sorted.refused {
                tracing::warn!(
                    "SFTP find: skipping {path:?}, named in {dir}: {}",
                    step.reason()
                );
            }
            dirs_to_scan.extend(sorted.follow);
            for remote_entry in sorted.entries {
                if super::matches_find_pattern(&remote_entry.name, pattern) {
                    results.push(remote_entry);
                    if results.len() >= 500 {
                        return Ok(results);
                    }
                }
            }
        }

        Ok(results)
    }

    async fn storage_info(&mut self) -> Result<super::StorageInfo, ProviderError> {
        in_scp_mode!(self.storage_info().await);
        let sftp = self.get_sftp()?;
        let path = self.normalize_path(".");

        let stat = until_sftp_ends(&sftp.ended, sftp.fs_info(path))
            .await
            .map_err(|e| {
                classify_russh_err(e, |s| {
                    ProviderError::ServerError(format!("statvfs failed: {}", s))
                })
            })?
            .ok_or_else(|| {
                ProviderError::NotSupported("Server does not support statvfs".to_string())
            })?;

        let total = stat.blocks * stat.fragment_size;
        let free = stat.blocks_avail * stat.fragment_size;
        let used = total.saturating_sub(free);

        Ok(super::StorageInfo {
            used,
            total,
            free,
            versioning_bytes: None,
        })
    }

    async fn set_speed_limit(
        &mut self,
        upload_kb: u64,
        download_kb: u64,
    ) -> Result<(), ProviderError> {
        self.upload_limit_bps = upload_kb * 1024;
        self.download_limit_bps = download_kb * 1024;
        // SCP mode transfers on its own session; it paces them the same way.
        if let Some(scp) = self.scp.as_mut() {
            scp.set_speed_limit(upload_kb, download_kb).await?;
        }
        tracing::info!(
            "SFTP: Speed limits set: download={}KB/s upload={}KB/s",
            download_kb,
            upload_kb
        );
        Ok(())
    }

    async fn get_speed_limit(&mut self) -> Result<(u64, u64), ProviderError> {
        Ok((self.upload_limit_bps / 1024, self.download_limit_bps / 1024))
    }

    fn transfer_optimization_hints(&self) -> super::TransferOptimizationHints {
        in_scp_mode!(self.transfer_optimization_hints());
        // Shaped-graph multipart trait (S3-T09): intentionally NotSupported
        // by design on SFTP.
        //
        // SFTP v3 (the version russh and the broader OpenSSH ecosystem
        // expose) writes to an open file handle with `SSH_FXP_WRITE` at
        // explicit offsets. In principle a single file could be written
        // by multiple concurrent `SSH_FXP_WRITE` packets at different
        // offsets over one channel, but in practice (a) most servers
        // serialise writes on the open file handle, and (b) `russh-sftp`
        // pipelines the WRITEs of one handle in order (8 in flight, which
        // already fill OpenSSH's 2 MiB channel window) and knows no parts;
        // `upload` above streams the file through one `sftp.create` handle. Real
        // file-level parallelism on SFTP comes from `SftpConnectionPool`
        // re-dialling independent SSH channels (see
        // `transfer_executor_kind` below).
        //
        // Wiring a per-part SFTP backend is tracked as T-DEBT-09
        // (`--sftp-concurrency` flag) for v4.x. The pool is not the
        // missing piece: it already hands out one lease per file, which
        // is the file-level concurrency described above. What is missing
        // is one level down, inside a single file: a per-part fan-out
        // and a writer that can address parts on the upload path. Until
        // then we leave `supports_multipart=false` and let the runner
        // pick the legacy single-stream path.
        super::TransferOptimizationHints {
            supports_resume_download: false,
            supports_resume_upload: false,
            supports_range_download: true,
            supports_compression: true,
            supports_delta_sync: true,
            ..Default::default()
        }
    }

    /// PD-SFTP-1: advertise real file-level parallelism only once a secure
    /// connection spec exists to re-dial independent SSH connections from.
    /// Without it (never connected, or credentials unavailable) SFTP stays
    /// a single locked lease: honest non-regression, no overclaim.
    /// Opt into warm-connection reuse across the files of one batch, like FTP.
    ///
    /// The batch executor mints a clone worker per file and, unless the
    /// provider opts in, drops it afterwards: on SFTP that was a full SSH
    /// handshake (key exchange plus authentication, several round trips) for
    /// every file. The review battery of 2026-09-05 measured it on 5000 small
    /// files over a 53 ms link: about 3 files per second with four leases.
    /// Reuse is safe here for the same reasons it is on FTP: `upload` and
    /// `download` short-circuit `ensure_connected` while the channel is open
    /// and address every path through `normalize_path`, so a recycled worker
    /// carries no per-file state; the executor parks a worker only after a
    /// SUCCESSFUL transfer, and a parked worker whose channel has since died
    /// fails its next file loudly rather than silently, exactly as a fresh
    /// dial that failed would.
    fn supports_transfer_worker_reuse(&self) -> bool {
        in_scp_mode!(self.supports_transfer_worker_reuse());
        true
    }

    /// Parallel directory scans on N independent SSH connections. The kind's
    /// name says HTTP because that is where the clone-pool scanner was born;
    /// the contract it encodes ("`clone_for_list` mints an independent
    /// worker") holds for a re-dialled SSH connection just the same. Without a
    /// connection spec there is nothing to re-dial from, so the scan stays on
    /// the single locked session.
    fn list_executor_kind(&self) -> super::ProviderListExecutorKind {
        in_scp_mode!(self.list_executor_kind());
        if self.connection_spec.is_some() {
            super::ProviderListExecutorKind::HttpClonePool
        } else {
            super::ProviderListExecutorKind::LockedSingle
        }
    }

    /// Same ceiling as the transfer pool: each lease is a full SSH connection.
    fn list_executor_max_sessions(&self) -> u16 {
        in_scp_mode!(self.list_executor_max_sessions());
        self.transfer_executor_max_sessions()
    }

    /// A scan worker is a transfer worker: an unconnected clone that dials its
    /// own connection on first use and, being reusable, is kept warm by the
    /// scanner across directories instead of re-dialled per directory.
    fn clone_for_list(&self) -> Result<Box<dyn StorageProvider>, ProviderError> {
        in_scp_mode!(self.clone_for_list());
        self.clone_for_transfer()
    }

    fn transfer_executor_kind(&self) -> ProviderTransferExecutorKind {
        in_scp_mode!(self.transfer_executor_kind());
        if self.connection_spec.is_some() {
            ProviderTransferExecutorKind::SftpConnectionPool
        } else {
            ProviderTransferExecutorKind::LockedSingle
        }
    }

    /// Ceiling of independent SSH connections one job may hold. Each lease is
    /// a full connection. The former cap of 4 asked for "a live benchmark on
    /// the target server" before being raised; the DAG engine review battery
    /// on the Hetzner lab (wired gigabit, 5000 x 4 KiB files, 2026-09-08) is
    /// that benchmark: at --parallel 16 rclone gained 1.9x on upload and 3.6x
    /// on download over 4, while AeroFTP moved 1% because the cap silently
    /// bound the flag. 16 matches rclone's range and the clamp already used by
    /// --sftp-concurrency; the effective count stays min(ceiling, --parallel),
    /// so the default of 4 connections is unchanged.
    fn transfer_executor_max_sessions(&self) -> u16 {
        in_scp_mode!(self.transfer_executor_max_sessions());
        SFTP_POOL_MAX_SESSIONS
    }

    /// Produce an independent transfer worker. It is **not connected**:
    /// it carries only the secure `SftpConnectionSpec` and dials its own
    /// separate SSH connection lazily on the first transfer
    /// (`ensure_connected`). No SSH handle or channel is shared, so N
    /// workers are N independent connections, exactly like the FTP pool.
    fn clone_for_transfer(&self) -> Result<Box<dyn StorageProvider>, ProviderError> {
        in_scp_mode!(self.clone_for_transfer());
        let spec = self.connection_spec.clone().ok_or_else(|| {
            ProviderError::NotSupported(
                "SFTP clone_for_transfer requires a captured connection spec".to_string(),
            )
        })?;
        let mut worker = SftpProvider::new(spec.to_config());
        worker.current_dir = self.current_dir.clone();
        worker.home_dir = self.home_dir.clone();
        worker.download_limit_bps = self.download_limit_bps;
        worker.upload_limit_bps = self.upload_limit_bps;
        worker.compression_enabled = self.compression_enabled;
        worker.buffer_size = self.buffer_size;
        worker.connection_spec = Some(spec);
        worker.multi_thread_streams = self.multi_thread_streams;
        worker.multi_thread_cutoff = self.multi_thread_cutoff;
        worker.sftp_readahead = self.sftp_readahead;
        worker.scp_fallback = self.scp_fallback;
        Ok(Box::new(worker))
    }

    fn set_chunk_sizes(&mut self, upload: Option<u64>, download: Option<u64>) {
        // Cap at 16 MB (larger buffers waste memory without improving throughput).
        // BUFFER-01: SFTP uses a single transfer buffer for both directions, so
        // when both --chunk-size and --buffer-size are given we apply the larger
        // value deterministically instead of silently letting the last writer win.
        let cap = 16 * 1024 * 1024;
        let requested = upload.into_iter().chain(download).max();
        if let Some(size) = requested {
            self.buffer_size = (size as usize).clamp(4096, cap);
        }
    }

    /// PD-SFTP-2: opt into intra-file parallelism. `streams <= 1` keeps the
    /// single-stream path (honest default). `cutoff` floors at 1 MiB so a
    /// degenerate value can never split a tiny file into N SSH handshakes.
    /// The intra-file path additionally requires a real connection spec
    /// (`SftpConnectionPool`) at `download()` time, so a not-connected /
    /// credential-less provider never overclaims.
    fn set_multi_thread_download(&mut self, streams: usize, cutoff_bytes: u64) {
        self.multi_thread_streams = streams.clamp(1, SFTP_MULTI_THREAD_MAX_STREAMS);
        self.multi_thread_cutoff = cutoff_bytes.max(SFTP_MULTI_THREAD_CUTOFF_FLOOR);
        if let Some(scp) = self.scp.as_mut() {
            scp.set_multi_thread_download(streams, cutoff_bytes);
        }
    }

    fn multi_thread_cutoff_floor(&self) -> u64 {
        in_scp_mode!(self.multi_thread_cutoff_floor());
        SFTP_MULTI_THREAD_CUTOFF_FLOOR
    }

    fn planned_download_segments(&self, file_size: u64) -> usize {
        in_scp_mode!(self.planned_download_segments(file_size));
        crate::provider_transfer_executor::plan_segment_count(
            file_size,
            self.multi_thread_streams,
            SFTP_MULTI_THREAD_MAX_STREAMS,
            crate::provider_transfer_executor::SegmentCutoff::Explicit(self.multi_thread_cutoff),
            SFTP_MULTI_THREAD_CUTOFF_FLOOR,
        )
    }

    fn set_sftp_readahead(&mut self, window: Option<usize>) {
        self.sftp_readahead = SftpReadaheadSetting::from_explicit(window);
    }

    fn supports_delta_sync(&self) -> bool {
        in_scp_mode!(self.supports_delta_sync());
        true
    }

    async fn read_range(
        &mut self,
        path: &str,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, ProviderError> {
        in_scp_mode!(self.read_range(path, offset, len).await);
        // PD-SFTP-1: clone-for-transfer workers start unconnected and
        // re-dial on first transfer. `download()` already does this; the
        // segmented engine (`run_provider_segmented_download`) calls
        // `read_range` directly on the pool worker, so the same self-dial
        // must happen here or every segmented download against a clone
        // pool fails with `Not connected`.
        self.ensure_connected().await?;
        let sftp = self
            .sftp
            .as_ref()
            .ok_or_else(|| ProviderError::NotConnected)?;
        let full_path = self.normalize_path(path);

        let mut file = until_sftp_ends(&sftp.ended, sftp.open(&full_path))
            .await
            .map_err(|e| {
                classify_russh_err(e, |s| {
                    ProviderError::ServerError(format!("Failed to open file for range read: {}", s))
                })
            })?;

        let ended = sftp.ended.clone();
        let streamed: Result<Vec<u8>, ProviderError> = {
            let file = &mut file;
            let ended = &ended;
            async move {
                use tokio::io::{AsyncReadExt, AsyncSeekExt};
                file.seek(std::io::SeekFrom::Start(offset))
                    .await
                    .map_err(|e| {
                        classify_russh_err(e, |s| {
                            ProviderError::ServerError(format!("Failed to seek: {}", s))
                        })
                    })?;

                // GAP-A03: Cap read_range allocation to prevent attacker-controlled OOM
                const MAX_READ_RANGE: u64 = 100 * 1024 * 1024; // 100 MB
                if len > MAX_READ_RANGE {
                    return Err(ProviderError::Other(format!(
                        "Read range size {} exceeds maximum {} bytes",
                        len, MAX_READ_RANGE
                    )));
                }

                let mut buf = vec![0u8; len as usize];
                let mut total_read = 0usize;
                while total_read < len as usize {
                    let n = until_sftp_ends(ended, file.read(&mut buf[total_read..]))
                        .await
                        .map_err(|e| {
                            classify_russh_err(e, |s| {
                                ProviderError::ServerError(format!("Failed to read range: {}", s))
                            })
                        })?;
                    if n == 0 {
                        break;
                    }
                    total_read += n;
                }
                buf.truncate(total_read);
                Ok(buf)
            }
        }
        .await;
        close_sftp_file(file, &ended).await;
        streamed
    }
}

/// PD-PIPE-1: parse `AEROFTP_SFTP_READ_PIPELINE` into a pipeline window.
///
/// The flag is **off by default**, so an unset/`0`/`1`/`false` value keeps
/// the exact serial `download()` loop (byte-identical, diff-0). A value
/// `>= 2` (or a truthy word) enables bounded read pipelining on the **single
/// existing** SFTP session and is the only thing that changes the read
/// scheduling. The window is capped so a hostile value cannot blow memory
/// (`window * buffer_size` is the worst-case in-flight footprint).
const SFTP_PIPELINE_MAX_WINDOW: usize = 64;
const SFTP_PIPELINE_DEFAULT_WINDOW: usize = 16;

/// Pure parser for the PD-PIPE-1 flag value (env read split out so it is
/// deterministically unit-testable without mutating process-global env).
fn parse_sftp_read_pipeline_window(raw: Option<&str>) -> Option<usize> {
    let v = raw?.trim().to_ascii_lowercase();
    match v.as_str() {
        "" | "0" | "1" | "false" | "off" | "no" => None,
        "true" | "on" | "yes" => Some(SFTP_PIPELINE_DEFAULT_WINDOW),
        _ => match v.parse::<usize>() {
            Ok(n) if n >= 2 => Some(n.min(SFTP_PIPELINE_MAX_WINDOW)),
            _ => None,
        },
    }
}

fn sftp_read_pipeline_window() -> Option<usize> {
    parse_sftp_read_pipeline_window(std::env::var("AEROFTP_SFTP_READ_PIPELINE").ok().as_deref())
}

/// EXPERIMENT (2026-07-22): sliding-window read-ahead flag. Unset / `0` / `1`
/// / falsey = off;
/// `on`/`yes`/`true` = the measured default window; numeric `>= 2` requests
/// that window. The effective value is further reduced by the job-wide byte
/// and handle budgets. Distinct env so it can be A/B'd against the batched
/// `sftp_pipelined_download`.
fn normalize_sftp_readahead_window(requested: usize) -> Option<usize> {
    (requested >= 2).then_some(requested.min(SFTP_READAHEAD_MAX_WINDOW))
}

fn parse_sftp_readahead_window(raw: Option<&str>) -> Option<usize> {
    let v = raw?.trim().to_ascii_lowercase();
    match v.as_str() {
        "" | "0" | "1" | "false" | "off" | "no" => None,
        "true" | "on" | "yes" => Some(SFTP_READAHEAD_DEFAULT_WINDOW),
        _ => v
            .parse::<usize>()
            .ok()
            .and_then(normalize_sftp_readahead_window),
    }
}

/// Apply a job-wide resource budget to a requested per-connection window.
/// Returns `None` when even a two-read window would exceed the budget, so the
/// caller can use its serial, rate-limited path instead.
fn effective_sftp_readahead_window(
    requested: usize,
    chunk: usize,
    expected: u64,
    parallel_connections: usize,
) -> Option<usize> {
    if expected == 0 {
        return None;
    }
    let chunk = chunk.max(4096) as u64;
    let n_chunks = usize::try_from(expected.div_ceil(chunk)).unwrap_or(usize::MAX);
    let connections = parallel_connections.clamp(1, SFTP_MULTI_THREAD_MAX_STREAMS);
    let per_connection_budget = SFTP_READAHEAD_JOB_BUFFER_BUDGET / connections as u64;
    let buffer_slots = per_connection_budget / chunk;
    let by_bytes = buffer_slots.saturating_sub(1) / 2;
    let by_handles = SFTP_READAHEAD_JOB_MAX_HANDLES / connections;
    let effective = requested
        .min(SFTP_READAHEAD_MAX_WINDOW)
        .min(n_chunks)
        .min(by_bytes as usize)
        .min(by_handles);
    (effective >= 2).then_some(effective)
}

/// Read-ahead writes out of order into a fresh temp, so it must not supersede
/// resumable or in-place semantics. A pre-existing `.aerotmp` is handled by the
/// serial path, which validates symlinks and resumes from its known offset.
fn sftp_readahead_local_path_is_eligible(local_path: &str) -> bool {
    let local_path = Path::new(local_path);
    !super::atomic_write::inplace_active()
        && !aerotmp_path_for(local_path).exists()
        && !super::atomic_write::readahead_temp_path_for(local_path).exists()
}

/// PD-PIPE-1: read exactly `want` bytes from `file` starting at the absolute
/// offset `abs_off`, looping on short protocol reads. A `read() == 0` before
/// `want` is **not** an error here: it means EOF (the remote file is shorter
/// than the metadata size); the caller treats a returned buffer shorter than
/// the requested window as the end of the transfer, exactly as the serial
/// loop stops on `read() == 0`.
async fn sftp_pipelined_read_window(
    file: &mut russh_sftp::client::fs::File,
    abs_off: u64,
    want: usize,
    ended: &CancellationToken,
) -> Result<Vec<u8>, ProviderError> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    file.seek(std::io::SeekFrom::Start(abs_off))
        .await
        .map_err(|e| {
            classify_russh_err(e, |s| {
                ProviderError::TransferFailed(format!("Seek error (pipeline): {}", s))
            })
        })?;

    let mut buf = vec![0u8; want];
    let mut filled = 0usize;
    while filled < want {
        let n = until_sftp_ends(ended, file.read(&mut buf[filled..]))
            .await
            .map_err(|e| {
                classify_russh_err(e, |s| {
                    ProviderError::TransferFailed(format!("Read error (pipeline): {}", s))
                })
            })?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);
    Ok(buf)
}

/// Opens `n` read handles on `full_path` at once. A server with a tighter
/// handle limit gets fewer: when an OPEN fails, the ones that did open are
/// closed, awaited (Drop would only queue `close_nowait`), and half as many
/// are asked for, down to one; failing that one is the error. Cancellation
/// covers the OPEN fan-out as well.
async fn open_readahead_handles(
    sftp: &SftpChannel,
    full_path: &str,
    n: usize,
    cancel: &CancellationToken,
) -> Result<Vec<russh_sftp::client::fs::File>, ProviderError> {
    let mut n = n.max(1);
    loop {
        let open_fut = futures_util::future::join_all(
            (0..n).map(|_| until_sftp_ends(&sftp.ended, sftp.open(full_path))),
        );
        tokio::pin!(open_fut);
        let mut cancelled = false;
        let opened = tokio::select! {
            _ = cancel.cancelled() => {
                cancelled = true;
                // Stay in this function: wait for in-flight OPENs so their
                // File values can be closed with await. Beyond 2s the
                // remaining opens are dropped (close_nowait).
                match tokio::time::timeout(std::time::Duration::from_secs(2), &mut open_fut)
                    .await
                {
                    Ok(r) => r,
                    Err(_) => {
                        return Err(ProviderError::TransferFailed(
                            SFTP_TRANSFER_CANCELLED.to_string(),
                        ));
                    }
                }
            }
            result = &mut open_fut => result,
        };
        let mut ok = Vec::new();
        let mut err = None;
        for r in opened {
            match r {
                Ok(file) => ok.push(file),
                Err(e) => err = Some(e),
            }
        }
        if cancelled {
            close_sftp_files(ok, &sftp.ended).await;
            return Err(ProviderError::TransferFailed(
                SFTP_TRANSFER_CANCELLED.to_string(),
            ));
        }
        match err {
            None => return Ok(ok),
            Some(e) if n > 1 => {
                close_sftp_files(ok, &sftp.ended).await;
                let reduced = (n / 2).max(1);
                tracing::warn!(
                    "SFTP read-ahead: opening {} handles failed ({}); retrying with {}",
                    n,
                    e,
                    reduced
                );
                n = reduced;
            }
            Some(e) => {
                close_sftp_files(ok, &sftp.ended).await;
                return Err(classify_russh_err(e, |s| {
                    ProviderError::TransferFailed(format!(
                        "Failed to open remote file (readahead): {}",
                        s
                    ))
                }));
            }
        }
    }
}

/// One READ of at most `want` bytes at `abs_off`: what the server sends back
/// for a single request, which russh-sftp asks for no larger than the
/// session's read length. Empty at end of file.
async fn sftp_read_once(
    file: &mut russh_sftp::client::fs::File,
    abs_off: u64,
    want: usize,
    ended: &CancellationToken,
) -> Result<Vec<u8>, ProviderError> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    file.seek(std::io::SeekFrom::Start(abs_off))
        .await
        .map_err(|e| {
            classify_russh_err(e, |s| {
                ProviderError::TransferFailed(format!("Seek error (readahead): {}", s))
            })
        })?;
    let mut buf = vec![0u8; want];
    let n = until_sftp_ends(ended, file.read(&mut buf))
        .await
        .map_err(|e| {
            classify_russh_err(e, |s| {
                ProviderError::TransferFailed(format!("Read error (readahead): {}", s))
            })
        })?;
    buf.truncate(n);
    Ok(buf)
}

/// Removes a partial read-ahead download temp on drop unless disarmed after a
/// successful commit, so a mid-transfer error or a dropped future never leaves
/// an orphan `.aeroardtmp` behind.
#[derive(Debug)]
struct ReadaheadTempGuard {
    path: PathBuf,
    armed: bool,
}
impl ReadaheadTempGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }
    fn disarm(&mut self) {
        self.armed = false;
    }
}

/// Create and pre-size the read-ahead temp while retaining the same exclusive
/// file handle through all writes. `create_new` rejects symlinks and concurrent
/// writers; arming the guard before `set_len` covers allocation failures too.
async fn create_sftp_readahead_temp(
    local_path: &str,
    total_size: u64,
) -> Result<(tokio::fs::File, ReadaheadTempGuard), ProviderError> {
    let final_path = Path::new(local_path);
    if let Some(parent) = final_path.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(ProviderError::IoError)?;
        }
    }

    let temp_path = super::atomic_write::readahead_temp_path_for(final_path);
    let file = tokio::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp_path)
        .await
        .map_err(|e| {
            ProviderError::TransferFailed(format!(
                "Failed to create exclusive local read-ahead temp {}: {}",
                temp_path.display(),
                super::atomic_write::temp_claim::name_too_long(e, &temp_path)
            ))
        })?;
    let guard = ReadaheadTempGuard::new(temp_path);
    if let Err(e) = file.set_len(total_size).await {
        // Windows cannot remove an open file. Close it before returning so the
        // subsequently-dropped guard can remove the failed allocation.
        drop(file);
        return Err(ProviderError::TransferFailed(format!(
            "Failed to size local temp: {}",
            e
        )));
    }
    Ok((file, guard))
}
impl Drop for ReadaheadTempGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Closes every handle of `files`, each one awaited (see [`close_sftp_file`]).
async fn close_sftp_files(files: Vec<russh_sftp::client::fs::File>, ended: &CancellationToken) {
    for file in files {
        close_sftp_file(file, ended).await;
    }
}

/// The most one READ of a `File` asks for: russh-sftp 4 sizes it itself, at
/// most the packet less the 13 bytes of the reply's frame and header (a
/// server's stated read or packet length can only lower it).
fn sftp_file_max_read_len() -> usize {
    sftp_client_config()
        .max_packet_len
        .saturating_sub(SFTP_READ_REPLY_OVERHEAD) as usize
}

/// The bytes of a READ reply's packet that are not data: length, type,
/// request id and data length.
const SFTP_READ_REPLY_OVERHEAD: u32 = 13;

/// What the next READ of a russh-sftp 4 `File` asks the server for, so a
/// bandwidth cap can pay for it before it goes out. russh-sftp sizes a
/// `File`'s READ itself (`ReadState::request`): the first after an open or a
/// seek asks for [`sftp_file_max_read_len`], the next ones for what the first
/// reply carried, one READ in flight ([`sftp_client_config`]). What the
/// caller's buffer does not take waits for its next read, so a buffer of
/// [`Self::buffer_len`] takes each reply whole and every read sends exactly
/// one READ.
struct SftpFileReadSize {
    max_read: u64,
    read_len: Option<u64>,
}

impl SftpFileReadSize {
    /// For a handle just opened, or just seeked.
    fn after_seek() -> Self {
        Self {
            max_read: sftp_file_max_read_len() as u64,
            read_len: None,
        }
    }

    /// A read buffer that holds a whole reply: `buffer_size`
    /// (`--buffer-size`) can make it larger, never a READ smaller.
    fn buffer_len(&self, buffer_size: usize) -> usize {
        buffer_size.max(self.max_read as usize)
    }

    /// What the next READ asks for.
    fn next_request(&self) -> u64 {
        self.read_len.unwrap_or(self.max_read)
    }

    /// A read returned `bytes`: the first reply sizes the READs after it.
    fn replied(&mut self, bytes: usize) {
        if bytes > 0 {
            self.read_len.get_or_insert(bytes as u64);
        }
    }
}

/// The serial download's copy from `remote` (an open handle, already at
/// `resume_offset`) into `local`, under the shared bandwidth cap `governor`
/// and the transfer's own `download_limit_bps`. Returns the offset reached.
///
/// The cap is paid before a READ goes out, for all the READ can bring back
/// ([`SftpFileReadSize`]), the last one included: the file can be larger than
/// `total_size` (it grew after STAT, or the server reports less), and the
/// server then sends a whole reply. At most one READ is paid past the end.
#[allow(clippy::too_many_arguments)]
async fn sftp_serial_read<R>(
    remote: &mut R,
    local: &mut super::atomic_write::ResumableFile,
    ended: &CancellationToken,
    governor: &crate::transfer_dag::governor::GlobalTransferGovernor,
    buffer_size: usize,
    total_size: u64,
    resume_offset: u64,
    download_limit_bps: u64,
    on_progress: &mut Option<Box<dyn Fn(u64, u64) + Send>>,
) -> Result<u64, ProviderError>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let mut read_size = SftpFileReadSize::after_seek();
    let mut buffer = vec![0u8; read_size.buffer_len(buffer_size)];
    let mut transferred: u64 = resume_offset;
    if let Some(progress) = on_progress.as_ref() {
        progress(transferred, total_size);
    }
    let start = std::time::Instant::now();
    loop {
        if total_size > 0 && transferred >= total_size {
            break;
        }
        governor
            .charge(
                crate::transfer_dag::governor::TransferDirection::Download,
                read_size.next_request(),
            )
            .await;
        let bytes_read = until_sftp_ends(ended, remote.read(&mut buffer))
            .await
            .map_err(|e| {
                classify_russh_err(e, |s| {
                    ProviderError::TransferFailed(format!("Read error: {}", s))
                })
            })?;
        if bytes_read == 0 {
            break;
        }
        read_size.replied(bytes_read);
        local
            .write_all(&buffer[..bytes_read])
            .await
            .map_err(|e| ProviderError::TransferFailed(format!("Write error: {}", e)))?;
        transferred += bytes_read as u64;
        if let Some(progress) = on_progress.as_ref() {
            progress(transferred, total_size);
        }
        // Throttle on the bytes moved THIS session, so a resume does not
        // over-sleep for already-downloaded data.
        if download_limit_bps > 0 {
            let session_bytes = transferred - resume_offset;
            let expected = std::time::Duration::from_secs_f64(
                session_bytes as f64 / download_limit_bps as f64,
            );
            let elapsed = start.elapsed();
            if expected > elapsed {
                tokio::time::sleep(expected - elapsed).await;
            }
        }
    }
    Ok(transferred)
}

/// Awaited close of a write handle. `File::shutdown` drains pending WRITE
/// acks first; a rejected write returns before CLOSE is sent, so Drop would
/// only queue `close_nowait`. A second shutdown, with the ack queue empty,
/// awaits the CLOSE.
async fn shutdown_sftp_file(
    file: &mut russh_sftp::client::fs::File,
    ended: &CancellationToken,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    // The close waits for every write still in flight: see `until_sftp_acks`.
    let first = until_sftp_acks(ended, file.shutdown()).await;
    if first.is_err() && !ended.is_cancelled() {
        let _ = until_sftp_acks(ended, file.shutdown()).await;
    }
    first
}

/// The read-ahead's handle on its own session ([`ReadaheadSession`]), shared
/// by every READ of one range. Closed on every exit: awaited by
/// [`Self::close`] on the paths that return, and queued from `Drop` when the
/// transfer's future is dropped, because the session outlives the transfer and
/// a handle left on it would stay open until the connection closes.
struct RawReadHandle {
    session: Arc<ReadaheadSession>,
    handle: Option<russh_sftp::protocol::SftpHandle>,
}

impl RawReadHandle {
    /// Open `full_path` for reading on `session`. A cancel during the OPEN
    /// still waits for its answer, briefly, so a handle it returns is closed.
    async fn open(
        session: &Arc<ReadaheadSession>,
        full_path: &str,
        cancel: &CancellationToken,
    ) -> Result<Self, ProviderError> {
        let open = until_sftp_ends(
            &session.ended,
            session.raw.open(
                full_path,
                russh_sftp::protocol::OpenFlags::READ,
                russh_sftp::protocol::FileAttributes::default(),
            ),
        );
        tokio::pin!(open);
        let opened = tokio::select! {
            _ = cancel.cancelled() => {
                if let Ok(Ok(opened)) =
                    tokio::time::timeout(std::time::Duration::from_secs(2), &mut open).await
                {
                    let _ = until_sftp_ends(&session.ended, session.raw.close(opened.handle)).await;
                }
                return Err(ProviderError::TransferFailed(
                    SFTP_TRANSFER_CANCELLED.to_string(),
                ));
            }
            opened = &mut open => opened,
        };
        let opened = opened.map_err(|e| {
            classify_russh_err(e, |s| {
                ProviderError::TransferFailed(format!(
                    "Failed to open remote file (readahead): {}",
                    s
                ))
            })
        })?;
        Ok(Self {
            session: Arc::clone(session),
            handle: Some(opened.handle),
        })
    }

    fn handle(&self) -> &[u8] {
        self.handle.as_ref().map_or(&[], |handle| handle.as_bytes())
    }

    /// One READ of at most `want` bytes at `abs_off`, in the reply's own
    /// buffer: what the server sends back for one request. Empty at end of
    /// file.
    async fn read_once(&self, abs_off: u64, want: usize) -> Result<Vec<u8>, ProviderError> {
        let len = u32::try_from(want.min(self.session.max_read_len)).unwrap_or(u32::MAX);
        match until_sftp_ends(
            &self.session.ended,
            self.session.raw.read(self.handle(), abs_off, len),
        )
        .await
        {
            Ok(data) if data.data.len() <= len as usize => Ok(data.data),
            Ok(_) => Err(ProviderError::TransferFailed(
                "Oversized SFTP read response: server returned more bytes than requested".into(),
            )),
            Err(russh_sftp::client::error::Error::Status(status))
                if status.status_code == russh_sftp::protocol::StatusCode::Eof =>
            {
                Ok(Vec::new())
            }
            Err(e) => Err(classify_russh_err(e, |s| {
                ProviderError::TransferFailed(format!("Read error (readahead): {}", s))
            })),
        }
    }

    /// `want` bytes at `abs_off`, shorter only at end of file. A whole reply
    /// is kept as it came, with no copy; a server that sends less per READ
    /// gets the rest asked for.
    async fn read_exact(&self, abs_off: u64, want: usize) -> Result<Vec<u8>, ProviderError> {
        let mut buf = self.read_once(abs_off, want).await?;
        while !buf.is_empty() && buf.len() < want {
            let more = self
                .read_once(abs_off + buf.len() as u64, want - buf.len())
                .await?;
            if more.is_empty() {
                break;
            }
            buf.extend_from_slice(&more);
        }
        Ok(buf)
    }

    async fn close(mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = until_sftp_ends(&self.session.ended, self.session.raw.close(handle)).await;
        }
    }
}

impl Drop for RawReadHandle {
    fn drop(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let session = Arc::clone(&self.session);
            runtime.spawn(async move {
                let _ = until_sftp_ends(&session.ended, session.raw.close(handle)).await;
            });
        }
    }
}

/// One reader of the read-ahead (see [`sftp_readahead_range_into`]).
enum ChunkReader<'a> {
    /// A handle of the main session: one READ in flight, into a buffer
    /// allocated before the READ goes out.
    File(Box<russh_sftp::client::fs::File>),
    /// The shared handle of the read-ahead's own session: each reply arrives
    /// in a buffer of its own.
    Raw(&'a RawReadHandle),
}

impl ChunkReader<'_> {
    /// One READ of at most `want` bytes at `abs_off`; empty at end of file.
    async fn read_once(
        &mut self,
        abs_off: u64,
        want: usize,
        ended: &CancellationToken,
    ) -> Result<Vec<u8>, ProviderError> {
        match self {
            Self::File(file) => sftp_read_once(file, abs_off, want, ended).await,
            Self::Raw(handle) => handle.read_once(abs_off, want).await,
        }
    }

    /// `want` bytes at `abs_off`, shorter only at end of file.
    async fn read_chunk(
        &mut self,
        abs_off: u64,
        want: usize,
        ended: &CancellationToken,
    ) -> Result<Vec<u8>, ProviderError> {
        match self {
            Self::File(file) => sftp_pipelined_read_window(file, abs_off, want, ended).await,
            Self::Raw(handle) => handle.read_exact(abs_off, want).await,
        }
    }

    /// Close a main-session handle, awaited; the shared handle is closed once,
    /// by its owner.
    async fn close(self, ended: &CancellationToken) {
        if let Self::File(file) = self {
            close_sftp_file(*file, ended).await;
        }
    }
}

/// Closes every reader of `readers` (see [`ChunkReader::close`]).
async fn close_readers(readers: Vec<ChunkReader<'_>>, ended: &CancellationToken) {
    for reader in readers {
        reader.close(ended).await;
    }
}

/// Sliding-window read-ahead for the byte range `[start, start + expected)` on
/// ONE SFTP session, written positioned into the already-open `out` at each
/// chunk's absolute offset.
///
/// Why this exists: russh-sftp's `File` reads serially (one `SSH_FXP_READ`
/// awaited per `poll_read`; upstream AspectUnk/russh-sftp#70), so a single SFTP
/// connection downloads far below the link while its writes pipeline
/// (`write_nowait`) and upload runs ~3x faster on the same session. So we keep
/// `window` `SSH_FXP_READ` continuously in flight, each free reader claiming
/// the next chunk. With `reads`, the read-ahead's own session on a second
/// channel ([`ReadaheadSession`]), the READs go out on ONE handle and each
/// reply lands in a buffer allocated on its arrival. Without it (a server that
/// refused the channel) the main session's `SftpSession` hides its raw
/// session, and the readers are `window` cheap file handles of it, each with
/// one READ in flight into a buffer allocated before the READ. Unlike the batched
/// `sftp_pipelined_download` there is no per-window barrier: the readers feed a
/// single writer over a bounded channel, and every chunk is one READ (the first
/// READ sizes them), so the pipe never drains between batches. Composes with the
/// PD-SFTP-2 independent-connection pool (N connections x this read-ahead).
///
/// Strict: every chunk must return its full `want` (a short read before the
/// range end is a truncation / mid-transfer change -> hard error, never a silent
/// short write; the SHA-256 gate backs it). Cancellation is honored before and
/// during each read. `aggregate` always accumulates bytes written (the PD-SFTP-2
/// pool observes progress through it). `on_progress`, when set, is additionally
/// called from the single writer with the running total against
/// `total_for_progress`; it is taken by value (an owned `Box<dyn Fn + Send>` is
/// `Send`, so holding it across the writer's awaits keeps this future `Send`,
/// with no spawned ticker to leak).
#[allow(clippy::too_many_arguments)]
async fn sftp_readahead_range_into(
    sftp: &SftpChannel,
    reads: Option<&Arc<ReadaheadSession>>,
    full_path: &str,
    start: u64,
    expected: u64,
    out: &mut tokio::fs::File,
    chunk: usize,
    window: usize,
    grow_to: Option<usize>,
    aggregate: &Arc<AtomicU64>,
    cancel: &CancellationToken,
    total_for_progress: u64,
    on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    fail_write: Arc<AtomicBool>,
    mark: Option<&RangeMark>,
    budget: &ReadaheadBudget,
) -> Result<(), ProviderError> {
    if expected == 0 {
        return Ok(());
    }
    let raw_handle = match reads {
        Some(session) => Some(RawReadHandle::open(session, full_path, cancel).await?),
        None => None,
    };
    let result = readahead_range_on(
        sftp,
        raw_handle.as_ref(),
        full_path,
        start,
        expected,
        out,
        chunk,
        window,
        grow_to,
        aggregate,
        cancel,
        total_for_progress,
        on_progress,
        fail_write,
        mark,
        budget,
    )
    .await;
    if let Some(handle) = raw_handle {
        handle.close().await;
    }
    result
}

/// The read-ahead of [`sftp_readahead_range_into`], on the shared handle of
/// the read-ahead's own session when there is one (`raw_handle`, closed by the
/// caller) and on handles of the main session otherwise.
#[allow(clippy::too_many_arguments)]
async fn readahead_range_on(
    sftp: &SftpChannel,
    raw_handle: Option<&RawReadHandle>,
    full_path: &str,
    start: u64,
    expected: u64,
    out: &mut tokio::fs::File,
    chunk: usize,
    window: usize,
    grow_to: Option<usize>,
    aggregate: &Arc<AtomicU64>,
    cancel: &CancellationToken,
    total_for_progress: u64,
    on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    fail_write: Arc<AtomicBool>,
    mark: Option<&RangeMark>,
    budget: &ReadaheadBudget,
) -> Result<(), ProviderError> {
    use tokio::io::{AsyncSeekExt, AsyncWriteExt};
    let chunk = (chunk.max(4096)) as u64;
    let n_chunks = expected.div_ceil(chunk).max(1);
    let eff_window = (window.clamp(1, SFTP_READAHEAD_MAX_WINDOW) as u64).min(n_chunks) as usize;
    let mut readers: Vec<ChunkReader<'_>> = match raw_handle {
        Some(handle) => std::iter::repeat_with(|| ChunkReader::Raw(handle))
            .take(eff_window)
            .collect(),
        None => open_readahead_handles(sftp, full_path, eff_window, cancel)
            .await?
            .into_iter()
            .map(|file| ChunkReader::File(Box::new(file)))
            .collect(),
    };

    // One chunk, one READ. russh-sftp cuts a READ at the session's read length,
    // and OpenSSH's (261120 bytes) is 1 KiB under the 256 KiB default chunk:
    // every chunk took a second READ for its last KiB, sent only once the
    // first reply was in, and the server queued it behind every reply already
    // asked for. So the handles went round in step, and each round ended with
    // the server sending the tails and then nothing for a round trip, until
    // the next round of READs arrived (lab, 47 ms link, 2026-10-04: the
    // server's send queue ran empty every ~1.2 s). The first READ comes back
    // with what the server sends for one request, and that sizes every chunk
    // after it.
    let first_want = chunk.min(expected) as usize;
    let Some(probe) = readers.first_mut() else {
        return Err(ProviderError::TransferFailed(
            "Failed to open remote file (readahead): no handle".to_string(),
        ));
    };
    let first_held = match budget.take(first_want, cancel).await {
        Ok(held) => held,
        Err(e) => {
            close_readers(readers, &sftp.ended).await;
            return Err(e);
        }
    };
    let first = tokio::select! {
        _ = cancel.cancelled() => Err(ProviderError::TransferFailed(
            SFTP_TRANSFER_CANCELLED.to_string(),
        )),
        r = probe.read_once(start, first_want, &sftp.ended) => r,
    };
    let first = match first {
        Ok(first) if first.len() > first_want => {
            close_readers(readers, &sftp.ended).await;
            return Err(ProviderError::TransferFailed(
                "Oversized SFTP read response: server returned more bytes than requested".into(),
            ));
        }
        Ok(first) if !first.is_empty() => first,
        Ok(_) => {
            close_readers(readers, &sftp.ended).await;
            return Err(ProviderError::TransferFailed(format!(
                "Short read at offset {} (0 of {} bytes): remote file changed or truncated",
                start, first_want
            )));
        }
        Err(e) => {
            close_readers(readers, &sftp.ended).await;
            return Err(e);
        }
    };
    // A first reply of only a few bytes does not size the rest below the floor:
    // the readers still loop on short replies, so the floor costs nothing in
    // correctness.
    let configured = chunk;
    let chunk = if first.len() < first_want {
        (first.len() as u64).max(SFTP_READAHEAD_MIN_LEARNED_CHUNK.min(configured))
    } else {
        configured
    };
    // What is left of the range after the first READ, in chunks of that size.
    let rest_start = start + first.len() as u64;
    let rest = expected - first.len() as u64;
    let n_chunks = rest.div_ceil(chunk);

    // Each reader keeps one READ in flight, so on a server that sends less
    // per READ than the configured chunk a window holds fewer bytes than it
    // was sized for. With `grow_to`, the window grows back toward those bytes,
    // but never past `grow_to` READs (the handles the release opened on a
    // connection): a server with a small read length gets no less depth than
    // before and no new load. Without it the window stays as asked. On the
    // read-ahead's own session the READs share one handle; on the main session
    // each takes one, and a server that will not open more leaves the
    // read-ahead with the ones it already has. The bytes already read are kept
    // either way.
    if let Some(grow_to) = grow_to.filter(|_| chunk < configured) {
        let target = usize::try_from(readers.len() as u64 * configured / chunk)
            .unwrap_or(usize::MAX)
            .min(grow_to)
            .min(SFTP_READAHEAD_MAX_WINDOW)
            .min(usize::try_from(n_chunks).unwrap_or(usize::MAX));
        if target > readers.len() {
            let missing = target - readers.len();
            match raw_handle {
                Some(handle) => readers
                    .extend(std::iter::repeat_with(|| ChunkReader::Raw(handle)).take(missing)),
                None => match open_readahead_handles(sftp, full_path, missing, cancel).await {
                    Ok(more) => readers.extend(
                        more.into_iter()
                            .map(|file| ChunkReader::File(Box::new(file))),
                    ),
                    Err(e) if is_transfer_cancellation(&e) => {
                        close_readers(readers, &sftp.ended).await;
                        return Err(e);
                    }
                    Err(e) => tracing::warn!(
                        "SFTP read-ahead: no more handles ({}); reading with {}",
                        e,
                        readers.len()
                    ),
                },
            }
        }
    }
    let eff_window = readers.len();

    // `eff_window` readers -> one writer. The writer owns `out` (no cursor race)
    // and is the sole caller of `on_progress`.
    // Each chunk travels with the budget it holds, which the writer gives
    // back once the chunk is written.
    let (tx, mut rx) =
        tokio::sync::mpsc::channel::<(u64, Vec<u8>, tokio::sync::OwnedSemaphorePermit)>(
            eff_window.max(2),
        );
    // Child token: an I/O error here must not cancel the caller's token.
    let work_cancel = cancel.child_token();

    let reading = {
        let work_cancel = work_cancel.clone();
        async move {
            let mut reader_tasks = Vec::with_capacity(eff_window);
            let next_chunk = Arc::new(AtomicU64::new(0));
            for mut reader in readers {
                let tx = tx.clone();
                let work_cancel = work_cancel.clone();
                let next_chunk = next_chunk.clone();
                let budget = budget.clone();
                reader_tasks.push(async move {
                    let result: Result<(), ProviderError> = async {
                        loop {
                            if work_cancel.is_cancelled() {
                                return Err(ProviderError::TransferFailed(
                                    SFTP_TRANSFER_CANCELLED.to_string(),
                                ));
                            }
                            let j = next_chunk.fetch_add(1, Ordering::Relaxed);
                            if j >= n_chunks {
                                break;
                            }
                            let rel_off = j * chunk;
                            let abs_off = rest_start + rel_off;
                            let want = std::cmp::min(chunk, rest - rel_off) as usize;
                            let held = budget.take(want, &work_cancel).await?;
                            let buf = tokio::select! {
                                _ = work_cancel.cancelled() => {
                                    return Err(ProviderError::TransferFailed(
                                        SFTP_TRANSFER_CANCELLED.to_string(),
                                    ));
                                }
                                r = reader.read_chunk(abs_off, want, &sftp.ended) => r?,
                            };
                            if buf.len() != want {
                                return Err(ProviderError::TransferFailed(format!(
                                    "Short read at offset {} ({} of {} bytes): remote file changed or truncated",
                                    abs_off,
                                    buf.len(),
                                    want
                                )));
                            }
                            tokio::select! {
                                _ = work_cancel.cancelled() => {
                                    return Err(ProviderError::TransferFailed(
                                        SFTP_TRANSFER_CANCELLED.to_string(),
                                    ));
                                }
                                sent = tx.send((abs_off, buf, held)) => {
                                    if sent.is_err() {
                                        // Writer went away; its error propagates.
                                        break;
                                    }
                                }
                            }
                        }
                        Ok(())
                    }
                    .await;
                    reader.close(&sftp.ended).await;
                    if result.is_err() {
                        work_cancel.cancel();
                    }
                    result
                });
            }
            // Drop the original sender so `rx` closes once every reader clone is
            // gone; otherwise the writer would wait forever.
            drop(tx);
            let results = futures_util::future::join_all(reader_tasks).await;
            first_reader_cause(results)
        }
    };

    // `async move` so `on_progress` is captured BY VALUE (owned `Box<dyn Fn +
    // Send>` is `Send`); capturing it by reference would need it to be `Sync`,
    // which a bare `dyn Fn + Send` is not, and would make this future `!Send`.
    let writer = {
        let work_cancel = work_cancel.clone();
        async move {
            // The first READ's bytes, then the readers' chunks. The chunks
            // arrive out of order within the window; `mark` follows the first
            // byte still missing, so a retry reads again only what is not in
            // the file (`pieces_ahead` holds what was written past a gap).
            let mut first = Some((start, first, first_held));
            let mut written_to = start;
            let mut pieces_ahead: std::collections::BTreeMap<u64, u64> =
                std::collections::BTreeMap::new();
            loop {
                // `_held` keeps the chunk's budget until the end of this
                // iteration, after the write.
                let (abs_off, buf, _held) = match first.take() {
                    Some(piece) => piece,
                    None => match rx.recv().await {
                        Some(piece) => piece,
                        None => break,
                    },
                };
                if work_cancel.is_cancelled() {
                    return Err(ProviderError::TransferFailed(
                        SFTP_TRANSFER_CANCELLED.to_string(),
                    ));
                }
                if fail_write.swap(false, Ordering::SeqCst) {
                    work_cancel.cancel();
                    return Err(ProviderError::IoError(std::io::Error::other(
                        "injected write fail",
                    )));
                }
                if let Err(e) = out.seek(std::io::SeekFrom::Start(abs_off)).await {
                    work_cancel.cancel();
                    return Err(ProviderError::IoError(e));
                }
                if let Err(e) = out.write_all(&buf).await {
                    work_cancel.cancel();
                    return Err(ProviderError::IoError(e));
                }
                let done =
                    aggregate.fetch_add(buf.len() as u64, Ordering::Relaxed) + buf.len() as u64;
                if let Some(ref cb) = on_progress {
                    cb(done, total_for_progress);
                }
                if let Some(mark) = mark {
                    pieces_ahead.insert(abs_off, abs_off + buf.len() as u64);
                    while let Some(end) = pieces_ahead.remove(&written_to) {
                        written_to = end;
                    }
                    mark.advance(written_to);
                }
            }
            Ok::<(), ProviderError>(())
        }
    };

    let (reader_res, writer_res) = tokio::join!(reading, writer);
    match (reader_res, writer_res) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(e)) | (Err(e), Ok(())) => Err(e),
        // The readers' error, unless it is a cancellation and the writer's
        // is not (the readers stopped because the writer failed).
        (Err(a), Err(b)) => first_reader_cause(vec![Err(a), Err(b)]),
    }
}

/// The error a group of read-ahead readers reports. When one reader fails
/// it cancels the others, and each of them then fails as cancelled; the first
/// error in reader order was often one of those, so a connection lost by one
/// reader surfaced as "Transfer cancelled by user", which nobody did and which
/// the command layer does not retry. The first error that is not such a
/// cancellation is the cause; a cancellation is reported only when every
/// failure was one (the caller's own cancel).
///
/// A cancellation is the error this module writes for one
/// ([`SFTP_TRANSFER_CANCELLED`]) or [`ProviderError::Cancelled`], nothing
/// else: a real error whose text merely contains the word (a path such as
/// `/data/cancelled/x.bin`) is a cause.
fn first_reader_cause(results: Vec<Result<(), ProviderError>>) -> Result<(), ProviderError> {
    let mut cancelled = None;
    for result in results {
        match result {
            Ok(()) => {}
            Err(e) if is_transfer_cancellation(&e) => {
                cancelled.get_or_insert(e);
            }
            Err(e) => return Err(e),
        }
    }
    cancelled.map_or(Ok(()), Err)
}

/// The error of a range worker whose connection did not get through.
///
/// The download's own connection did, to the same server with the same key,
/// so a refusal now is most likely the server's limit on connections being
/// set up at once: Dropbear lets five authenticate from one address and
/// closes the rest during the handshake, OpenSSH's `MaxStartups` starts
/// dropping at ten. Sixteen ranges dial together, and the download failed
/// whole (Dropbear: 5 runs in 5 at 16 connections, 2026-10-16). As a lost
/// connection the range is asked again from its mark once the others are in
/// (`write_range_resuming`, backoff 1, 2, 4 s); a refused key or host key is
/// left as it is.
fn range_worker_refused(error: ProviderError) -> ProviderError {
    match error {
        ProviderError::ConnectionFailed(why) => {
            ProviderError::ConnectionLost(format!("the server refused another connection ({why})"))
        }
        other => other,
    }
}

/// What a transfer of this module reports when it was cancelled, by the
/// caller or by a sibling reader that failed.
const SFTP_TRANSFER_CANCELLED: &str = "Transfer cancelled by user";

/// Whether `error` is a cancellation (see [`first_reader_cause`]).
fn is_transfer_cancellation(error: &ProviderError) -> bool {
    match error {
        ProviderError::Cancelled => true,
        ProviderError::TransferFailed(message) => message == SFTP_TRANSFER_CANCELLED,
        _ => false,
    }
}

/// Single-connection sliding-window read-ahead download of a whole file, over
/// the one existing SFTP session (no new connection, no crate fork). Selected
/// through provider state; see `sftp_readahead_range_into` for the mechanism
/// and the issue #70 rationale. Byte-identical to the serial loop for a static
/// file; SHA-256 gated.
#[allow(clippy::too_many_arguments)]
async fn sftp_readahead_download(
    sftp: &SftpChannel,
    reads: Option<&Arc<ReadaheadSession>>,
    full_path: &str,
    total_size: u64,
    local_path: &str,
    chunk: usize,
    window: usize,
    on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    cancel: &CancellationToken,
    fail_write: Arc<AtomicBool>,
) -> Result<(), ProviderError> {
    use tokio::io::AsyncWriteExt;

    // This path opens as many handles as the window, all at once, a few
    // milliseconds apart. A handle already open keeps reading the file it was
    // opened on, so the risk is not the transfer but that burst: an object
    // replaced inside it would be read as two versions. The window is far
    // narrower than a whole transfer, but the check costs one round trip on
    // the session that is already there.
    // The transfer is bounded by `total_size`, read by the caller earlier, so
    // a reading that does not match it means this download would publish a
    // file cut to a length the object no longer has. Refusing here costs
    // nothing: not a byte has been read.
    let before = match SftpProvider::range_source_reading(sftp, full_path).await {
        Ok(reading) => match reading.matches_planned_size(total_size) {
            Ok(()) => reading,
            Err(why) => {
                return Err(ProviderError::ParallelRefused(parallel_refused(
                    "SFTP readahead",
                    full_path,
                    &why,
                )))
            }
        },
        Err(why) => {
            return Err(ProviderError::ParallelRefused(parallel_refused(
                "SFTP readahead",
                full_path,
                &why,
            )))
        }
    };

    // Keep the exclusive handle returned by create_new through commit: no
    // symlink following and no create/reopen TOCTOU window.
    let (file, temp_guard) = create_sftp_readahead_temp(local_path, total_size).await?;
    // Keep `out` declared after `guard`: locals drop in reverse order, which
    // closes the file before the guard removes it on error or cancellation.
    let mut guard = temp_guard;
    let mut out = file;

    let aggregate = Arc::new(AtomicU64::new(0));

    // The writer owns `on_progress` and calls it directly (real, incremental);
    // an owned `Box<dyn Fn + Send>` stays `Send` across the writer's awaits, so
    // there is no spawned ticker to leak on a dropped/cancelled transfer.
    sftp_readahead_range_into(
        sftp,
        reads,
        full_path,
        0,
        total_size,
        &mut out,
        chunk,
        window,
        None,
        &aggregate,
        cancel,
        total_size,
        on_progress,
        fail_write,
        None,
        ReadaheadBudget::process(),
    )
    .await?;

    out.flush()
        .await
        .map_err(|e| ProviderError::TransferFailed(format!("Failed to flush download: {}", e)))?;
    out.sync_all()
        .await
        .map_err(|e| ProviderError::TransferFailed(format!("Failed to sync download: {}", e)))?;
    drop(out);

    {
        let changed = match SftpProvider::range_source_reading(sftp, full_path).await {
            Ok(after) => before.differs_from(&after),
            Err(first) => {
                tracing::warn!(
                    "SFTP readahead: {} could not be read after the transfer ({}), reading once more",
                    full_path,
                    first
                );
                tokio::time::sleep(AFTER_TRANSFER_READ_RETRY).await;
                match SftpProvider::range_source_reading(sftp, full_path).await {
                    Ok(after) => before.differs_from(&after),
                    Err(why) => Some(format!(
                        "it could not be read again after the transfer: {why}"
                    )),
                }
            }
        };
        if let Some(what) = changed {
            // The guard removes the staged file. The caller reads this as a
            // refusal and downloads on one handle instead.
            return Err(ProviderError::ParallelRefused(source_changed(
                "SFTP readahead",
                full_path,
                &what,
            )));
        }
    }

    // The guard removes the staged file, and the old file keeps its name.
    super::content_check::before_publish(&guard.path, Path::new(local_path))
        .await
        .map_err(|why| {
            ProviderError::TransferFailed(format!("the download was not kept: {why}"))
        })?;
    super::seen_local::publish_off_runtime(&guard.path, Path::new(local_path))
        .await
        .map_err(|e| {
            ProviderError::TransferFailed(format!("Failed to finalize download: {}", e))
        })?;
    guard.disarm();

    tracing::info!(
        "SFTP: Download complete (readahead, window={}): {} bytes",
        window,
        total_size
    );
    Ok(())
}

/// PD-PIPE-1: pipelined single-stream SFTP download over the **one existing**
/// SFTP session.
///
/// Root cause this addresses (PD-BENCH-1, master 9.6.4): the serial
/// `download()` loop issues a single outstanding `SSH_FXP_READ` and then
/// serially `write_all`s it, with no net/disk overlap, so one stream is far
/// below the link. russh-sftp's `SftpSession` multiplexes concurrent
/// requests by id over one channel (`RawSftpSession`, an internal `Arc`
/// shared by every `File` it opens), so opening `window` cheap file handles
/// to the same path and reading disjoint stripes concurrently keeps `window`
/// `SSH_FXP_READ` in flight on the same connection. **No new TCP connection,
/// no new pool, one SFTP session** (this is deliberately not the PD-SFTP-2
/// independent-connection pool).
///
/// Diff-0: the bytes written are `[0, min(total_size, EOF))` in strict
/// ascending order, identical to the serial loop for a static file (the
/// real, gated scenario). Chunks are produced in `window`-sized batches and
/// written in order; the first short read ends the transfer just like the
/// serial loop's `read() == 0`. Only the read scheduling differs. Trusting
/// the metadata size for windowing is the same accepted discipline as the
/// shipped PD-SFTP-2 range worker; every run is SHA-256 gated.
async fn sftp_pipelined_download(
    sftp: &SftpChannel,
    full_path: &str,
    total_size: u64,
    atomic: &mut super::atomic_write::AtomicFile,
    chunk: usize,
    window: usize,
    on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
) -> Result<(), ProviderError> {
    let chunk = chunk.max(4096) as u64;
    let window = window.clamp(2, 64);
    let chunks_needed = total_size.div_ceil(chunk).max(1) as usize;
    let eff_window = window.min(chunks_needed);

    // Several handles onto disjoint stripes of one path is the shape
    // `sftp_readahead_download` guards, and the guard is the same: the object
    // is read before the handles open and again once they are closed, and a
    // file that moved in between is refused rather than handed to the caller
    // to commit. Both readings cost one round trip on this session.
    let before = match SftpProvider::range_source_reading(sftp, full_path).await {
        Ok(reading) => match reading.matches_planned_size(total_size) {
            Ok(()) => reading,
            Err(why) => {
                return Err(ProviderError::ParallelRefused(parallel_refused(
                    "SFTP pipeline",
                    full_path,
                    &why,
                )))
            }
        },
        Err(why) => {
            return Err(ProviderError::ParallelRefused(parallel_refused(
                "SFTP pipeline",
                full_path,
                &why,
            )))
        }
    };

    // `eff_window` handles, all on the SAME session: one SSH channel, the
    // RawSftpSession multiplexes the concurrent reads by request id.
    let mut handles: Vec<russh_sftp::client::fs::File> = Vec::with_capacity(eff_window);
    for _ in 0..eff_window {
        match until_sftp_ends(&sftp.ended, sftp.open(full_path)).await {
            Ok(f) => handles.push(f),
            Err(e) => {
                close_sftp_files(handles, &sftp.ended).await;
                return Err(classify_russh_err(e, |s| {
                    ProviderError::TransferFailed(format!(
                        "Failed to open remote file (pipeline): {}",
                        s
                    ))
                }));
            }
        }
    }

    let streamed: Result<u64, ProviderError> = {
        let handles = &mut handles;
        async move {
            let mut transferred: u64 = 0;
            let mut offset: u64 = 0;
            'outer: while offset < total_size {
                // Plan up to `eff_window` consecutive chunks for this batch.
                let mut wants: Vec<usize> = Vec::with_capacity(eff_window);
                for _ in 0..eff_window {
                    if offset >= total_size {
                        break;
                    }
                    let want = std::cmp::min(chunk, total_size - offset) as usize;
                    wants.push(want);
                    offset += want as u64;
                }
                if wants.is_empty() {
                    break;
                }

                // Issue the batch concurrently: each future borrows one distinct
                // handle (disjoint &mut via split_at_mut), so `window` reads are in
                // flight on the single connection at once.
                let n = wants.len();
                let batch_base = offset - wants.iter().map(|w| *w as u64).sum::<u64>();
                let (used, _rest) = handles.split_at_mut(n);
                let mut futs = Vec::with_capacity(n);
                let mut abs = batch_base;
                for (f, &want) in used.iter_mut().zip(wants.iter()) {
                    futs.push(sftp_pipelined_read_window(f, abs, want, &sftp.ended));
                    abs += want as u64;
                }
                let results = futures_util::future::try_join_all(futs).await?;

                // Write in strict offset order; the first short read is EOF.
                for (buf, &want) in results.iter().zip(wants.iter()) {
                    atomic.write_all(buf).await.map_err(|e| {
                        ProviderError::TransferFailed(format!("Write error: {}", e))
                    })?;
                    transferred += buf.len() as u64;
                    if let Some(ref progress) = on_progress {
                        progress(transferred, total_size);
                    }
                    if buf.len() < want {
                        break 'outer;
                    }
                }
            }

            Ok(transferred)
        }
    }
    .await;
    close_sftp_files(handles, &sftp.ended).await;
    streamed?;

    let changed = match SftpProvider::range_source_reading(sftp, full_path).await {
        Ok(after) => before.differs_from(&after),
        Err(first) => {
            tracing::warn!(
                "SFTP pipeline: {} could not be read after the transfer ({}), reading once more",
                full_path,
                first
            );
            tokio::time::sleep(AFTER_TRANSFER_READ_RETRY).await;
            match SftpProvider::range_source_reading(sftp, full_path).await {
                Ok(after) => before.differs_from(&after),
                Err(why) => Some(format!(
                    "it could not be read again after the transfer: {why}"
                )),
            }
        }
    };
    if let Some(what) = changed {
        // The caller drops the staged file and downloads on one handle.
        return Err(ProviderError::ParallelRefused(source_changed(
            "SFTP pipeline",
            full_path,
            &what,
        )));
    }
    Ok(())
}

/// PD-PIPE-2 strict gate (pure, unit-tested): inside a range sub-window a
/// `read() == 0` before the requested length is a **hard error**, never a
/// silent short read. This is exactly the serial PD-SFTP-2 worker's `n == 0`
/// gate (same message shape: expected/at-offset/got), factored out so the
/// strict-short-read-before-length path is deterministically testable
/// without a live SFTP server.
fn sftp_strict_short_read_check(
    n: usize,
    filled: usize,
    want: usize,
    abs_off: u64,
) -> Result<(), ProviderError> {
    if n == 0 && filled < want {
        return Err(ProviderError::TransferFailed(format!(
            "SFTP range short read: expected {} bytes at offset {}, got {}",
            want, abs_off, filled
        )));
    }
    Ok(())
}

/// PD-PIPE-2: read **exactly** `want` bytes from `file` at the absolute
/// offset `abs_off`. Unlike the PD-PIPE-1 [`sftp_pipelined_read_window`]
/// (EOF-tolerant: a short read is the end of a single-stream `download()`),
/// this is the **strict** sub-window read for the PD-SFTP-2 range worker:
/// a `read() == 0` before `want` is a hard [`ProviderError::TransferFailed`]
/// via [`sftp_strict_short_read_check`], byte-for-byte the serial worker's
/// strict gate. Each window must yield its full length or fail loud.
async fn sftp_pipelined_range_read_strict(
    file: &mut russh_sftp::client::fs::File,
    abs_off: u64,
    want: usize,
    ended: &CancellationToken,
) -> Result<Vec<u8>, ProviderError> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    file.seek(std::io::SeekFrom::Start(abs_off))
        .await
        .map_err(|e| {
            classify_russh_err(e, |s| {
                ProviderError::ServerError(format!("Failed to seek to range start: {}", s))
            })
        })?;

    let mut buf = vec![0u8; want];
    let mut filled = 0usize;
    while filled < want {
        let n = until_sftp_ends(ended, file.read(&mut buf[filled..]))
            .await
            .map_err(|e| {
                classify_russh_err(e, |s| {
                    ProviderError::TransferFailed(format!("Range read error: {}", s))
                })
            })?;
        sftp_strict_short_read_check(n, filled, want, abs_off)?;
        filled += n;
    }
    Ok(buf)
}

/// PD-PIPE-2: pipeline the PD-SFTP-2 range worker's read of
/// `[start, start + expected)` on the worker's **own single** SFTP session.
///
/// Compounds with PD-SFTP-2: that slice gives N independent connections
/// (one per range window); this gives K pipelined reads per connection over
/// distinct `File` handles on **that connection's one `SftpSession`**
/// (russh-sftp multiplexes concurrent requests by id over one channel; the
/// internal `Arc<RawSftpSession>` is shared by every `File`). **No new TCP
/// connection, no new pool, no second channel** (the same vehicle PD-PIPE-1
/// proved, applied inside the worker). Byte-identical to the serial worker
/// loop: the same bytes written at the same absolute offsets, the same
/// strict short-read hard error and the same per-batch cancellation; only
/// the read scheduling differs.
#[allow(clippy::too_many_arguments)]
async fn sftp_pipelined_range_into(
    sftp: &SftpChannel,
    full_path: &str,
    start: u64,
    expected: u64,
    out: &mut tokio::fs::File,
    chunk: usize,
    window: usize,
    aggregate: &Arc<AtomicU64>,
    cancel: &CancellationToken,
    mark: Option<&RangeMark>,
) -> Result<(), ProviderError> {
    use tokio::io::{AsyncSeekExt, AsyncWriteExt};

    let chunk = chunk.max(4096) as u64;
    let window = window.clamp(2, SFTP_PIPELINE_MAX_WINDOW);
    let chunks_needed = expected.div_ceil(chunk).max(1) as usize;
    let eff_window = window.min(chunks_needed);

    // `eff_window` handles, all on the worker's ONE existing session: one
    // SSH channel, the RawSftpSession multiplexes the concurrent reads by id.
    let mut handles: Vec<russh_sftp::client::fs::File> = Vec::with_capacity(eff_window);
    for _ in 0..eff_window {
        match until_sftp_ends(&sftp.ended, sftp.open(full_path)).await {
            Ok(f) => handles.push(f),
            Err(e) => {
                close_sftp_files(handles, &sftp.ended).await;
                return Err(classify_russh_err(e, |s| {
                    ProviderError::TransferFailed(format!(
                        "Failed to open remote file for range (pipeline): {}",
                        s
                    ))
                }));
            }
        }
    }

    let streamed: Result<(), ProviderError> = async {
        let stop = start + expected;
        let mut offset: u64 = start;
        while offset < stop {
            // Plan up to `eff_window` consecutive strict sub-stripes.
            let batch_base = offset;
            let mut wants: Vec<usize> = Vec::with_capacity(eff_window);
            for _ in 0..eff_window {
                if offset >= stop {
                    break;
                }
                let want = std::cmp::min(chunk, stop - offset) as usize;
                wants.push(want);
                offset += want as u64;
            }
            if wants.is_empty() {
                break;
            }

            // Issue the batch concurrently: each future borrows one distinct
            // handle (disjoint &mut via split_at_mut), so `window` strict reads
            // are in flight on the single connection at once.
            let n = wants.len();
            let (used, _rest) = handles.split_at_mut(n);
            let mut futs = Vec::with_capacity(n);
            let mut abs = batch_base;
            for (f, &want) in used.iter_mut().zip(wants.iter()) {
                futs.push(sftp_pipelined_range_read_strict(f, abs, want, &sftp.ended));
                abs += want as u64;
            }

            // Cancellation stays responsive per batch and returns the EXACT
            // serial-worker "Transfer cancelled by user" error.
            let results = tokio::select! {
                _ = cancel.cancelled() => {
                    return Err(ProviderError::TransferFailed(
                        SFTP_TRANSFER_CANCELLED.to_string(),
                    ));
                }
                r = futures_util::future::try_join_all(futs) => r?,
            };

            // Write each strict sub-stripe in strict offset order at its
            // absolute file offset; aggregate per chunk (the shared progress
            // counter, same as the serial worker).
            let mut abs = batch_base;
            for buf in results.iter() {
                out.seek(std::io::SeekFrom::Start(abs))
                    .await
                    .map_err(ProviderError::IoError)?;
                out.write_all(buf).await.map_err(ProviderError::IoError)?;
                aggregate.fetch_add(buf.len() as u64, Ordering::Relaxed);
                abs += buf.len() as u64;
                if let Some(mark) = mark {
                    mark.advance(abs);
                }
            }
        }

        Ok(())
    }
    .await;
    close_sftp_files(handles, &sftp.ended).await;
    streamed
}

/// PD-SFTP-2 per-range worker: dial an **independent** SSH+SFTP connection
/// from `spec`, seek to `start`, and stream **exactly** `end - start + 1`
/// bytes into `temp_path` at absolute offset `start`. One call == one fresh
/// SSH connection (host-key pinned re-dial via `ensure_connected`), so N
/// ranges of one file = N independent connections, the same model as the
/// PD-SFTP-1 file-level pool and rclone's pooled SFTP.
///
/// Strict gate: a `read() == 0` before `expected` bytes is a hard
/// [`ProviderError`], never a silent short read. Writes are clamped to the
/// window so a remote file that grew mid-transfer cannot corrupt the
/// neighbouring range.
#[allow(clippy::too_many_arguments)]
async fn sftp_download_one_range(
    spec: SftpConnectionSpec,
    remote_path: String,
    current_dir: String,
    home_dir: String,
    buffer_size: usize,
    limit_bps: u64,
    compression_enabled: bool,
    parallel_connections: usize,
    requested_readahead_window: Option<usize>,
    readahead_grow_to: Option<usize>,
    start: u64,
    end: u64,
    temp_path: PathBuf,
    aggregate: Arc<AtomicU64>,
    cancel: CancellationToken,
    mark: RangeMark,
) -> Result<ConcurrentRangeOutcome, ProviderError> {
    let expected = end - start + 1;

    // Independent worker: own socket + own auth, host-key pinned re-dial.
    let mut worker = SftpProvider::new(spec.to_config());
    worker.current_dir = current_dir;
    worker.home_dir = home_dir;
    worker.buffer_size = buffer_size;
    worker.compression_enabled = compression_enabled;
    worker.scp_fallback = spec.scp_fallback;
    worker.connection_spec = Some(spec);
    worker
        .ensure_connected()
        .await
        .map_err(range_worker_refused)?;

    let read = sftp_read_one_range(
        &worker,
        &remote_path,
        buffer_size,
        limit_bps,
        parallel_connections,
        requested_readahead_window,
        readahead_grow_to,
        start,
        expected,
        &temp_path,
        &aggregate,
        &cancel,
        &mark,
    )
    .await;
    // The connection is this attempt's, whatever happened: a range that
    // failed is attempted again on a connection of its own
    // (`multi_thread::write_range_resuming`), and one left open would keep the
    // server serving a session nobody reads. After a failure the server may be
    // the one not answering, so the goodbye does not hold up the retry.
    if read.is_ok() {
        let _ = worker.disconnect().await;
    } else {
        let _ = tokio::time::timeout(FAILED_RANGE_DISCONNECT, worker.disconnect()).await;
    }
    read?;
    Ok(ConcurrentRangeOutcome::Completed)
}

/// The reading half of [`sftp_download_one_range`], on the worker's own
/// connection: `expected` bytes from `start` into `temp_path`, advancing
/// `mark` as they land without a gap.
#[allow(clippy::too_many_arguments)]
async fn sftp_read_one_range(
    worker: &SftpProvider,
    remote_path: &str,
    buffer_size: usize,
    limit_bps: u64,
    parallel_connections: usize,
    requested_readahead_window: Option<usize>,
    readahead_grow_to: Option<usize>,
    start: u64,
    expected: u64,
    temp_path: &Path,
    aggregate: &Arc<AtomicU64>,
    cancel: &CancellationToken,
    mark: &RangeMark,
) -> Result<(), ProviderError> {
    use tokio::io::{AsyncSeekExt, AsyncWriteExt};

    let full_path = worker.normalize_path(remote_path);
    let sftp = worker.get_sftp()?;
    let global_bw = crate::transfer_dag::governor::global();

    // READ-AHEAD (our own issue #70 workaround) takes precedence over PD-PIPE-2
    // when provider state requests it: keep `window` `SSH_FXP_READ` in flight on
    // THIS range worker's connection with no per-batch barrier. Composes with
    // PD-SFTP-2's N independent connections (N x this read-ahead). Same guardrail
    // as PD-PIPE-2: no active bandwidth cap (the serial loop owns throttling).
    if limit_bps == 0
        && crate::transfer_dag::throttle::is_unlimited(
            crate::transfer_dag::governor::TransferDirection::Download,
        )
    {
        if let Some(window) = requested_readahead_window.and_then(|requested| {
            effective_sftp_readahead_window(requested, buffer_size, expected, parallel_connections)
        }) {
            let mut out = tokio::fs::OpenOptions::new()
                .write(true)
                .open(temp_path)
                .await
                .map_err(ProviderError::IoError)?;
            let reads = worker.readahead_session().await;
            let read = sftp_readahead_range_into(
                sftp,
                reads.as_ref(),
                &full_path,
                start,
                expected,
                &mut out,
                buffer_size,
                window,
                readahead_grow_to,
                aggregate,
                cancel,
                expected,
                None,
                Arc::clone(&worker.fail_readahead_write),
                Some(mark),
                ReadaheadBudget::process(),
            )
            .await;
            settle_range_attempt(&mut out, read).await?;
            out.flush().await.map_err(ProviderError::IoError)?;
            out.sync_all().await.map_err(ProviderError::IoError)?;
            return Ok(());
        }
    }

    // PD-PIPE-2: when the opt-in flag yields a window and no bandwidth cap
    // is active, pipeline this range worker's read of
    // `[start, start + expected)` on its OWN single SFTP session. Compounds
    // with PD-SFTP-2's N independent connections; no new connection / pool /
    // channel. Default (flag unset) or an active cap falls through to the
    // exact serial loop below = diff-0 (the serial loop owns the precise
    // throttle, as in PD-PIPE-1).
    if limit_bps == 0
        && crate::transfer_dag::throttle::is_unlimited(
            crate::transfer_dag::governor::TransferDirection::Download,
        )
    {
        if let Some(window) = sftp_read_pipeline_window() {
            let mut out = tokio::fs::OpenOptions::new()
                .write(true)
                .open(temp_path)
                .await
                .map_err(ProviderError::IoError)?;
            let read = sftp_pipelined_range_into(
                sftp,
                &full_path,
                start,
                expected,
                &mut out,
                buffer_size,
                window,
                aggregate,
                cancel,
                Some(mark),
            )
            .await;
            settle_range_attempt(&mut out, read).await?;
            out.flush().await.map_err(ProviderError::IoError)?;
            out.sync_all().await.map_err(ProviderError::IoError)?;
            return Ok(());
        }
    }

    let mut remote_file = until_sftp_ends(&sftp.ended, sftp.open(&full_path))
        .await
        .map_err(|e| {
            classify_russh_err(e, |s| {
                ProviderError::TransferFailed(format!(
                    "Failed to open remote file for range: {}",
                    s
                ))
            })
        })?;
    // The local file outlives the copy so a failed one can settle its writes.
    let mut out_slot: Option<tokio::fs::File> = None;
    let streamed: Result<(), ProviderError> = async {
        remote_file
            .seek(std::io::SeekFrom::Start(start))
            .await
            .map_err(|e| {
                classify_russh_err(e, |s| {
                    ProviderError::ServerError(format!("Failed to seek to range start: {}", s))
                })
            })?;

        let out = out_slot.insert(
            tokio::fs::OpenOptions::new()
                .write(true)
                .open(temp_path)
                .await
                .map_err(ProviderError::IoError)?,
        );
        out.seek(std::io::SeekFrom::Start(start))
            .await
            .map_err(ProviderError::IoError)?;

        sftp_serial_range_read(
            &mut remote_file,
            out,
            &sftp.ended,
            &global_bw,
            buffer_size,
            limit_bps,
            start,
            expected,
            aggregate,
            cancel,
            mark,
        )
        .await?;
        out.flush().await.map_err(ProviderError::IoError)?;
        out.sync_all().await.map_err(ProviderError::IoError)?;
        Ok(())
    }
    .await;
    close_sftp_file(remote_file, &sftp.ended).await;
    match out_slot.as_mut() {
        Some(out) => settle_range_attempt(out, streamed).await,
        None => streamed,
    }
}

/// The serial copy of one range of [`sftp_read_one_range`]: `expected` bytes
/// from `remote` (already at `start`) into `out` (also at `start`), under the
/// shared bandwidth cap `governor` and the transfer's own `limit_bps`,
/// advancing `mark` as they land.
///
/// Each READ is paid in full before it goes out ([`SftpFileReadSize`]), the
/// last one of the range included: the file goes on past the range, so the
/// server sends the whole reply and only the part inside the range is kept.
/// A range that ends at the end of the file pays for one READ more than the
/// server sends at most.
#[allow(clippy::too_many_arguments)]
async fn sftp_serial_range_read<R>(
    remote: &mut R,
    out: &mut tokio::fs::File,
    ended: &CancellationToken,
    governor: &crate::transfer_dag::governor::GlobalTransferGovernor,
    buffer_size: usize,
    limit_bps: u64,
    start: u64,
    expected: u64,
    aggregate: &AtomicU64,
    cancel: &CancellationToken,
    mark: &RangeMark,
) -> Result<(), ProviderError>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncWriteExt;
    let mut read_size = SftpFileReadSize::after_seek();
    let mut buf = vec![0u8; read_size.buffer_len(buffer_size)];
    let mut written: u64 = 0;
    let started = std::time::Instant::now();
    while written < expected {
        let allowance = read_size.next_request();
        tokio::select! {
            _ = cancel.cancelled() => {
                return Err(ProviderError::TransferFailed(
                    SFTP_TRANSFER_CANCELLED.to_string(),
                ));
            }
            _ = governor.charge(crate::transfer_dag::governor::TransferDirection::Download, allowance) => {}
        }
        tokio::select! {
            _ = cancel.cancelled() => {
                return Err(ProviderError::TransferFailed(
                    SFTP_TRANSFER_CANCELLED.to_string(),
                ));
            }
            read = until_sftp_ends(ended, remote.read(&mut buf)) => {
                let n = read.map_err(|e| {
                    classify_russh_err(e, |s| {
                        ProviderError::TransferFailed(format!("Range read error: {}", s))
                    })
                })?;
                if n == 0 {
                    return Err(ProviderError::TransferFailed(format!(
                        "SFTP range short read: expected {} bytes at offset {}, got {}",
                        expected, start, written
                    )));
                }
                read_size.replied(n);
                let take = std::cmp::min(n as u64, expected - written) as usize;
                out.write_all(&buf[..take])
                    .await
                    .map_err(ProviderError::IoError)?;
                aggregate.fetch_add(take as u64, Ordering::Relaxed);
                written += take as u64;
                mark.advance(start + written);

                if limit_bps > 0 {
                    let expected_elapsed = std::time::Duration::from_secs_f64(
                        written as f64 / limit_bps as f64,
                    );
                    let elapsed = started.elapsed();
                    if expected_elapsed > elapsed {
                        tokio::time::sleep(expected_elapsed - elapsed).await;
                    }
                }
            }
        }
    }
    Ok(())
}

/// What this session learned about asking the host for a hash. `checksum` shows
/// a restricted shell, a missing `sha256sum`, one unreadable file and a failed
/// channel alike, as no digest: only several in a row say it is the host. A wait
/// that ran out stops the asking at once, so it is paid once and not per file.
#[derive(Debug, Default)]
struct HostHashMemory {
    misses_in_a_row: u8,
    stalled: bool,
}

impl HostHashMemory {
    const MISSES_THAT_MEAN_THE_HOST: u8 = 3;

    fn worth_asking(&self) -> bool {
        !self.stalled && self.misses_in_a_row < Self::MISSES_THAT_MEAN_THE_HOST
    }

    fn answered(&mut self, with_a_digest: bool) {
        self.misses_in_a_row = if with_a_digest {
            0
        } else {
            self.misses_in_a_row.saturating_add(1)
        };
    }

    fn stalled(&mut self) {
        self.stalled = true;
    }
}

#[cfg(test)]
mod tests {
    /// What each path names in a tab opened in a folder, which is what a sync
    /// history of this provider relies on.
    #[test]
    fn an_absolute_path_is_read_from_the_same_place_in_every_opened_folder() {
        let mut provider = SftpProvider::new(SftpConfig {
            host: "example.com".to_string(),
            port: 22,
            username: "u".to_string(),
            password: None,
            private_key_path: None,
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            trust_unknown_hosts: false,
        });
        provider.current_dir = "/opened".to_string();
        crate::providers::path_resolution_guard::assert_opened_folder(
            crate::providers::ProviderType::Sftp,
            "/opened",
            |path| provider.normalize_path(path),
        );
    }

    /// Two servers on one host, and two accounts that differ only in case,
    /// are different places: a record of one must not prove the other.
    #[test]
    fn the_resume_target_keeps_the_port_and_the_case_of_the_account() {
        let target = |port: u16, username: &str| {
            SftpProvider::new(SftpConfig {
                host: "Files.Example".to_string(),
                port,
                username: username.to_string(),
                password: None,
                private_key_path: None,
                key_passphrase: None,
                initial_path: None,
                timeout_secs: 30,
                trust_unknown_hosts: false,
            })
            .resume_target("/file.bin")
            .expect("SFTP can append")
        };
        assert_eq!(target(2021, "ann").host, "files.example:2021");
        assert_ne!(target(2021, "ann"), target(2121, "ann"));
        assert_ne!(target(2021, "ann"), target(2021, "Ann"));
    }

    #[test]
    fn original_none_auth_never_reloads_a_replaced_key_on_redial() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("key");
        std::fs::write(&key, "original").unwrap();
        let config = SftpConfig {
            host: "server".into(),
            port: 22,
            username: "u".into(),
            password: None,
            private_key_path: Some(key.to_string_lossy().into_owned()),
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 1,
            trust_unknown_hosts: false,
        };
        let selected = select_auth_method(&config, None, true).unwrap();
        assert_eq!(selected, SshAuthMethod::NoCredential);
        std::fs::write(&key, "replacement authorization").unwrap();
        assert!(matches!(
            select_auth_method(&config, Some(selected), false),
            Err(ProviderError::TargetChanged)
        ));
        assert_eq!(
            select_auth_method(&config, Some(selected), true).unwrap(),
            SshAuthMethod::NoCredential
        );
    }

    #[test]
    fn a_relative_start_folder_opens_under_the_login_folder() {
        // OpenSSH, WinSCP and rclone read `docs` from the login folder; SFTP
        // read it from `/` while the SCP fallback read it from the login one.
        let home = "/home/u";
        assert_eq!(super::resolve_start_dir(home, Some("docs")), "/home/u/docs");
        assert_eq!(
            super::resolve_start_dir(home, Some("~/docs")),
            "/home/u/docs"
        );
        assert_eq!(super::resolve_start_dir(home, Some("/docs")), "/docs");
        assert_eq!(super::resolve_start_dir(home, Some("/")), "/");
        assert_eq!(super::resolve_start_dir(home, Some("")), "/home/u");
        assert_eq!(super::resolve_start_dir(home, None), "/home/u");
        // A backslash is part of the name. Neither an absolute POSIX path
        // nor one under the login folder is a parent step.
        assert_eq!(
            super::resolve_start_dir(home, Some("/home/u/foo\\..\\outside")),
            "/home/u/foo\\..\\outside"
        );
        assert_eq!(
            super::resolve_start_dir(home, Some("~/foo\\..\\outside")),
            "/home/u/foo\\..\\outside"
        );
    }

    #[test]
    fn one_file_without_a_digest_does_not_end_the_check_for_the_session() {
        let mut memory = super::HostHashMemory::default();
        memory.answered(false);
        memory.answered(false);
        assert!(memory.worth_asking());
        memory.answered(true);
        memory.answered(false);
        memory.answered(false);
        assert!(memory.worth_asking(), "a digest starts the count over");
        memory.answered(false);
        assert!(!memory.worth_asking(), "three in a row: it is the host");
    }

    #[test]
    fn a_wait_that_ran_out_is_paid_once() {
        let mut memory = super::HostHashMemory::default();
        memory.stalled();
        assert!(!memory.worth_asking());
    }

    #[test]
    fn a_handshake_whose_channel_closed_is_a_server_without_sftp() {
        use russh_sftp::client::error::Error;
        for closed in [
            Error::UnexpectedBehavior("SendError: channel closed".into()),
            Error::UnexpectedBehavior("RecvError: channel closed".into()),
        ] {
            assert!(super::handshake_lost_its_channel(&closed), "{closed}");
        }
        for answered in [
            Error::Timeout,
            Error::UnexpectedPacket,
            Error::UnexpectedBehavior("Unsupported version 2".into()),
        ] {
            assert!(!super::handshake_lost_its_channel(&answered), "{answered}");
        }
    }

    use super::*;

    /// The advice removes the saved key under each name it can have.
    #[test]
    fn a_changed_host_key_names_every_entry_to_remove() {
        let advice = |host: &str, port: u16| {
            HostKeyRefusal::Changed { line: 3 }
                .into_error(host, port)
                .to_string()
        };
        assert!(advice("example.com", 22).contains("`ssh-keygen -R 'example.com'` and connect"));
        assert!(advice("[::1]", 2222)
            .contains("`ssh-keygen -R '[::1]:2222'` and `ssh-keygen -R '[[::1]]:2222'`"));
        assert!(advice("[::1]", 22).contains("`ssh-keygen -R '::1'` and `ssh-keygen -R '[::1]'`"));
    }
    use tokio::io::AsyncWriteExt;

    /// Characterisation: what makes the `find` walk safe today is not the
    /// contract, it is the shape of the data.
    ///
    /// `find` reads its entries from `read_dir`, whose attributes carry the
    /// entry's OWN mode (lstat semantics; the `list` path says so at the point
    /// where it spends an LSTAT only when the server omits the type bits). A
    /// symlink therefore arrives with `S_IFLNK`, `metadata_to_entry` derives
    /// `is_dir` from `S_IFDIR`, and the answer is false: the walk cannot
    /// descend into a link, and `is_walkable_dir()` there is exactly `is_dir`.
    ///
    /// This test passes today and proves nothing new. It exists for the day
    /// somebody makes `find` resolve the target the way `list` does: at that
    /// moment `is_dir` becomes true for a symlink to a directory, the guard
    /// stops being cosmetic and starts carrying weight, and this assertion
    /// goes red instead of leaving the change to be discovered by a user whose
    /// recursive search followed a link to an ancestor.
    #[test]
    fn a_symlink_from_readdir_is_not_a_directory() {
        use russh_sftp::protocol::FileAttributes;

        const S_IFLNK: u32 = 0o120000;
        const S_IFDIR: u32 = 0o040000;

        let link = FileAttributes {
            permissions: Some(S_IFLNK | 0o777),
            ..Default::default()
        };
        let entry = SftpProvider::metadata_to_entry("link".into(), "/link".into(), &link);
        assert!(
            !entry.is_dir,
            "readdir reports a symlink's own mode, so is_dir must be false"
        );
        assert!(
            !entry.is_walkable_dir(),
            "and the contract refuses the descent either way"
        );

        let dir = FileAttributes {
            permissions: Some(S_IFDIR | 0o755),
            ..Default::default()
        };
        let real = SftpProvider::metadata_to_entry("d".into(), "/d".into(), &dir);
        assert!(real.is_dir);
        assert!(
            real.is_walkable_dir(),
            "a real directory is still walked into"
        );
    }

    #[test]
    fn pd_pipe1_flag_is_off_by_default_and_capped() {
        // diff-0 default: unset / falsey / the degenerate "1" window all
        // mean "serial loop", i.e. None.
        assert_eq!(parse_sftp_read_pipeline_window(None), None);
        for off in ["", " ", "0", "1", "false", "off", "no", "FALSE", "Off"] {
            assert_eq!(parse_sftp_read_pipeline_window(Some(off)), None, "{off:?}");
        }
        // Truthy words enable the default window.
        for on in ["true", "on", "yes", "TRUE", " On "] {
            assert_eq!(
                parse_sftp_read_pipeline_window(Some(on)),
                Some(SFTP_PIPELINE_DEFAULT_WINDOW),
                "{on:?}"
            );
        }
        // Explicit numeric window, only >= 2 enables; capped at the max.
        assert_eq!(parse_sftp_read_pipeline_window(Some("2")), Some(2));
        assert_eq!(parse_sftp_read_pipeline_window(Some("16")), Some(16));
        assert_eq!(
            parse_sftp_read_pipeline_window(Some("9999")),
            Some(SFTP_PIPELINE_MAX_WINDOW)
        );
        // Junk is safe-off.
        for junk in ["abc", "-3", "2.5", "0x10"] {
            assert_eq!(
                parse_sftp_read_pipeline_window(Some(junk)),
                None,
                "{junk:?}"
            );
        }
    }

    #[test]
    fn readahead_flag_off_by_default_measured_default_and_generous_request_cap() {
        // Off by default and for the degenerate "1", mirroring the pipeline flag.
        assert_eq!(parse_sftp_readahead_window(None), None);
        for off in ["", " ", "0", "1", "false", "off", "no", "FALSE", "Off"] {
            assert_eq!(parse_sftp_readahead_window(Some(off)), None, "{off:?}");
        }
        // Truthy words enable the measured default window.
        for on in ["true", "on", "yes", "TRUE", " On "] {
            assert_eq!(
                parse_sftp_readahead_window(Some(on)),
                Some(SFTP_READAHEAD_DEFAULT_WINDOW),
                "{on:?}"
            );
        }
        // Explicit numeric window, only >= 2 enables; capped only by the
        // generous anti-footgun ceiling (no tight cap).
        assert_eq!(parse_sftp_readahead_window(Some("2")), Some(2));
        assert_eq!(parse_sftp_readahead_window(Some("64")), Some(64));
        assert_eq!(parse_sftp_readahead_window(Some("256")), Some(256));
        assert_eq!(
            parse_sftp_readahead_window(Some("100000")),
            Some(SFTP_READAHEAD_MAX_WINDOW)
        );
        for junk in ["abc", "-3", "2.5", "0x10"] {
            assert_eq!(parse_sftp_readahead_window(Some(junk)), None, "{junk:?}");
        }
    }

    #[test]
    fn readahead_provider_state_distinguishes_legacy_disabled_and_window() {
        let legacy = SftpReadaheadSetting::LegacyEnvironment;
        // Unset: the measured default window, not a serial read per round trip.
        assert_eq!(
            legacy.requested_window_from(None),
            Some(SFTP_READAHEAD_DEFAULT_WINDOW)
        );
        assert_eq!(legacy.requested_window_from(Some("on")), Some(32));
        assert_eq!(legacy.requested_window_from(Some("64")), Some(64));
        // An explicit "off" or "0" in the environment still disables it.
        assert_eq!(legacy.requested_window_from(Some("off")), None);
        assert_eq!(legacy.requested_window_from(Some("0")), None);

        let disabled = SftpReadaheadSetting::from_explicit(None);
        assert_eq!(disabled, SftpReadaheadSetting::Disabled);
        assert_eq!(disabled.requested_window_from(Some("64")), None);

        let explicit = SftpReadaheadSetting::from_explicit(Some(16));
        assert_eq!(explicit, SftpReadaheadSetting::Window(16));
        assert_eq!(explicit.requested_window_from(Some("off")), Some(16));
        assert_eq!(
            SftpReadaheadSetting::from_explicit(Some(100_000)),
            SftpReadaheadSetting::Window(SFTP_READAHEAD_MAX_WINDOW)
        );
        assert_eq!(
            SftpReadaheadSetting::from_explicit(Some(1)),
            SftpReadaheadSetting::Disabled
        );
    }

    /// The server sends a download's replies only as far as the channel window
    /// it was granted, so a window smaller than what the read-ahead keeps in
    /// flight caps one connection below its window: russh's 2 MiB held one
    /// connection to about 1.1 MB in flight at 50 ms of delay (see
    /// [`SFTP_SSH_CHANNEL_WINDOW`]). Every SFTP connection gets the larger
    /// window, keep-alive and `nodelay` from the one configuration.
    #[test]
    fn the_ssh_channel_window_is_not_smaller_than_the_default_readahead() {
        let config = sftp_ssh_client_config(30, Preferred::default());
        assert!(
            u64::from(config.window_size) >= SFTP_READAHEAD_DEFAULT_BYTES,
            "a {} byte channel window caps the {} bytes the read-ahead keeps in flight",
            config.window_size,
            SFTP_READAHEAD_DEFAULT_BYTES
        );
        assert!(config.nodelay);
    }

    #[test]
    fn the_default_readahead_window_is_shared_by_the_connections_of_one_download() {
        let legacy = SftpReadaheadSetting::LegacyEnvironment;
        let kib = 1024;
        // One connection keeps the measured default.
        assert_eq!(
            legacy.requested_window_per_connection_from(None, 1, 256 * kib),
            Some(SFTP_READAHEAD_DEFAULT_WINDOW)
        );
        // The CLI default splits a large file over four connections: each one
        // took the whole window, 128 READs of 256 KiB in flight for one file.
        assert_eq!(
            legacy.requested_window_per_connection_from(None, 4, 256 * kib),
            Some(16),
            "each of four connections must keep a quarter of the shared budget, not a whole window"
        );
        // The budget is bytes: a smaller chunk gets more READs, the same depth.
        assert_eq!(
            legacy.requested_window_per_connection_from(None, 4, 32 * kib),
            Some(128)
        );
        for chunk in [32 * kib, 64 * kib, 256 * kib, 1024 * kib] {
            for connections in 1..=SFTP_MULTI_THREAD_MAX_STREAMS {
                let each = legacy
                    .requested_window_per_connection_from(None, connections, chunk)
                    .unwrap();
                assert!(
                    each >= 2,
                    "{connections} connections of {chunk}-byte chunks: {each} READs is no read-ahead"
                );
                let bytes = (each * chunk * connections) as u64;
                let budget = SFTP_READAHEAD_SHARED_BUDGET
                    .max(SFTP_READAHEAD_MIN_SHARED_BYTES * connections as u64)
                    .max((2 * chunk * connections) as u64);
                assert!(
                    bytes <= budget,
                    "{connections} connections of {chunk}-byte chunks keep {bytes} bytes in flight for one download"
                );
            }
        }
        // Only the shared default may grow back on a server with a small read
        // length; whatever was asked stays as asked.
        assert!(legacy.uses_shared_default_from(None));
        assert!(!legacy.uses_shared_default_from(Some("64")));
        assert!(!SftpReadaheadSetting::from_explicit(Some(16)).uses_shared_default_from(None));
        assert!(!SftpReadaheadSetting::Disabled.uses_shared_default_from(None));
        // Whatever was asked stays a per-connection value.
        let explicit = SftpReadaheadSetting::from_explicit(Some(16));
        assert_eq!(
            explicit.requested_window_per_connection_from(None, 8, 256 * kib),
            Some(16)
        );
        assert_eq!(
            SftpReadaheadSetting::Disabled.requested_window_per_connection_from(None, 4, 256 * kib),
            None
        );
        assert_eq!(
            legacy.requested_window_per_connection_from(Some("64"), 4, 256 * kib),
            Some(64)
        );
        assert_eq!(
            legacy.requested_window_per_connection_from(Some("off"), 4, 256 * kib),
            None
        );
    }

    #[test]
    fn readahead_effective_window_preserves_tuned_case_and_caps_job_resources() {
        let gib = 1024 * 1024 * 1024;
        let requested = SftpReadaheadSetting::from_explicit(Some(16))
            .requested_window_from(Some("off"))
            .unwrap();
        assert_eq!(
            effective_sftp_readahead_window(requested, 256 * 1024, gib, 12),
            Some(16)
        );
        assert_eq!(
            effective_sftp_readahead_window(1024, 256 * 1024, gib, 16),
            Some(15)
        );
        assert_eq!(
            effective_sftp_readahead_window(1024, 16 * 1024 * 1024, gib, 16),
            None
        );
        assert_eq!(effective_sftp_readahead_window(16, 256 * 1024, 1, 1), None);
    }

    #[test]
    fn readahead_stale_sidecar_falls_back_without_deleting_it() {
        let dir = tempfile::tempdir().unwrap();
        let final_path = dir.path().join("file.bin");
        let temp = super::super::atomic_write::readahead_temp_path_for(&final_path);
        std::fs::write(&temp, b"possibly active").unwrap();

        assert!(!sftp_readahead_local_path_is_eligible(
            final_path.to_string_lossy().as_ref()
        ));
        assert_eq!(std::fs::read(&temp).unwrap(), b"possibly active");

        std::fs::remove_file(&temp).unwrap();
        assert!(sftp_readahead_local_path_is_eligible(
            final_path.to_string_lossy().as_ref()
        ));
    }

    #[tokio::test]
    async fn readahead_temp_creates_parent_and_cleans_up_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let final_path = dir.path().join("missing").join("file.bin");
        let final_str = final_path.to_string_lossy().into_owned();
        let (file, guard) = create_sftp_readahead_temp(&final_str, 4096).await.unwrap();
        let temp = super::super::atomic_write::readahead_temp_path_for(&final_path);
        assert_eq!(tokio::fs::metadata(&temp).await.unwrap().len(), 4096);
        drop(file);
        drop(guard);
        assert!(!temp.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn readahead_temp_refuses_preplanted_symlink_without_clobbering_target() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let final_path = dir.path().join("file.bin");
        let temp = super::super::atomic_write::readahead_temp_path_for(&final_path);
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, b"must survive").unwrap();
        symlink(&victim, &temp).unwrap();

        let err = create_sftp_readahead_temp(&final_path.to_string_lossy(), 4096)
            .await
            .expect_err("create_new must reject the symlink");
        assert!(err.to_string().contains("exclusive local read-ahead temp"));
        assert_eq!(std::fs::read(&victim).unwrap(), b"must survive");
    }

    #[test]
    fn pd_pipe2_strict_short_read_before_length_is_hard_error() {
        // The strict-short-read-before-length hard-error path of the
        // PD-PIPE-2 assembler (deterministic, no live server). A protocol
        // `read() == 0` with fewer than `want` bytes filled is the exact
        // serial PD-SFTP-2 worker error: never a silent short read.
        let err = sftp_strict_short_read_check(0, 100, 4096, 1_048_576)
            .expect_err("zero read before length must be a hard error");
        match err {
            ProviderError::TransferFailed(m) => {
                assert!(m.contains("short read"), "message shape: {m}");
                assert!(m.contains("4096"), "want in message: {m}");
                assert!(m.contains("1048576"), "abs offset in message: {m}");
                assert!(m.contains("100"), "filled-so-far in message: {m}");
            }
            other => panic!("expected TransferFailed, got {other:?}"),
        }
        // A non-zero read is always progress (loop continues).
        assert!(sftp_strict_short_read_check(1, 0, 4096, 0).is_ok());
        assert!(sftp_strict_short_read_check(4096, 0, 4096, 0).is_ok());
        // Zero read exactly AT the requested length is not an error (the
        // while-loop would already have stopped: filled == want).
        assert!(sftp_strict_short_read_check(0, 4096, 4096, 0).is_ok());
        // Zero read past the length (defensive) is likewise not an error.
        assert!(sftp_strict_short_read_check(0, 5000, 4096, 0).is_ok());
    }

    #[test]
    fn dosya_sftp_caps_one_upload_at_352_mib() {
        let max = 352 * 1024 * 1024;
        assert_eq!(super::DOSYA_SFTP_UPLOAD_CEILING, max);
        for host in [
            "sftp.dosya.dev",
            "SFTP.Dosya.DEV",
            "sftp.dosya.dev.",
            " sftp.dosya.dev ",
        ] {
            assert_eq!(super::sftp_upload_ceiling(host), Some(max), "{host}");
        }
        for host in [
            "sftp.dosya.dev.example",
            "notsftp.dosya.dev",
            "x.sftp.dosya.dev",
            "api.dosya.dev",
            "example.com",
            "",
        ] {
            assert_eq!(super::sftp_upload_ceiling(host), None, "{host}");
        }
        assert!(super::refuse_over_upload_ceiling("sftp.dosya.dev", "/ws/a", max).is_ok());
        assert!(super::refuse_over_upload_ceiling("example.com", "/a", max + 1).is_ok());
        match super::refuse_over_upload_ceiling("sftp.dosya.dev", "/ws/a.bin", max + 1) {
            Err(ProviderError::FileTooLarge(message)) => {
                assert!(message.contains(&(max + 1).to_string()), "{message}");
                assert!(message.contains("352 MiB"), "{message}");
                assert!(message.contains("/ws/a.bin"), "{message}");
            }
            other => panic!("expected FileTooLarge, got {other:?}"),
        }
    }

    #[test]
    fn only_the_dosya_gateway_is_listed_before_an_rmdir() {
        assert!(rmdir_takes_contents("sftp.dosya.dev"));
        assert!(rmdir_takes_contents("SFTP.Dosya.Dev."));
        assert!(!rmdir_takes_contents("sftp.dosya.dev.example"));
        assert!(!rmdir_takes_contents("sftp.example.com"));
    }

    #[test]
    fn a_dosya_host_does_not_offer_upload_append() {
        let make = |host: &str| {
            SftpProvider::new(SftpConfig {
                host: host.to_string(),
                port: 2222,
                username: "alice@example.com".to_string(),
                password: Some(secrecy::SecretString::from("dos_test".to_string())),
                private_key_path: None,
                key_passphrase: None,
                initial_path: None,
                timeout_secs: 30,
                trust_unknown_hosts: false,
            })
        };
        assert!(!make("sftp.dosya.dev").supports_resume_upload_append());
        assert!(make("sftp.example.com").supports_resume_upload_append());
    }

    /// The refusal comes before any dial: a provider that was never
    /// connected answers `FileTooLarge`, not `NotConnected`, for a file over
    /// the cap, on a plain upload and on a resume.
    #[tokio::test]
    async fn a_dosya_upload_over_the_cap_is_refused_before_any_connection() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.bin");
        let file = std::fs::File::create(&big).unwrap();
        // Sparse: no 352 MiB written to the test disk.
        file.set_len(super::DOSYA_SFTP_UPLOAD_CEILING + 1).unwrap();
        drop(file);
        let small = dir.path().join("small.bin");
        std::fs::write(&small, b"x").unwrap();
        let config = |host: &str| SftpConfig {
            host: host.to_string(),
            port: 2222,
            username: "alice@example.com".to_string(),
            password: Some(secrecy::SecretString::from("dos_test".to_string())),
            private_key_path: None,
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            trust_unknown_hosts: false,
        };
        let big = big.to_str().unwrap();
        let small = small.to_str().unwrap();
        let mut dosya = SftpProvider::new(config("sftp.dosya.dev"));
        assert!(matches!(
            dosya.upload(big, "/ws/big.bin", None).await,
            Err(ProviderError::FileTooLarge(_))
        ));
        assert!(matches!(
            dosya.resume_upload(big, "/ws/big.bin", 10, None).await,
            Err(ProviderError::FileTooLarge(_))
        ));
        // Under the cap, or on another host, the upload goes on to connect.
        assert!(matches!(
            dosya.upload(small, "/ws/small.bin", None).await,
            Err(ProviderError::NotConnected)
        ));
        let mut other = SftpProvider::new(config("example.com"));
        assert!(matches!(
            other.upload(big, "/big.bin", None).await,
            Err(ProviderError::NotConnected)
        ));
    }

    #[test]
    fn sftp_scans_in_parallel_only_once_a_connection_spec_exists() {
        let config = SftpConfig {
            host: "example.com".to_string(),
            port: 22,
            username: "testuser".to_string(),
            password: Some(secrecy::SecretString::from("testpass".to_string())),
            private_key_path: None,
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            trust_unknown_hosts: false,
        };
        let mut provider = SftpProvider::new(config);
        // Never connected: nothing to re-dial from, the scan stays locked.
        assert_eq!(
            provider.list_executor_kind(),
            crate::providers::ProviderListExecutorKind::LockedSingle
        );
        assert!(provider.clone_for_list().is_err());
        // With the spec a connect captures, the scanner may fan out on N
        // independent connections, each an unconnected clone that dials
        // lazily and opts into warm reuse across directories.
        provider.connection_spec = Some(SftpConnectionSpec {
            pinned_private_key: None,
            pinned_key_sha256: None,
            pinned_auth_method: None,
            host: "example.com".to_string(),
            port: 22,
            username: "testuser".to_string(),
            password: Some(secrecy::SecretString::from("testpass".to_string())),
            private_key_path: None,
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            pinned_host_key_sha256: None,
            scp_fallback: true,
        });
        assert_eq!(
            provider.list_executor_kind(),
            crate::providers::ProviderListExecutorKind::HttpClonePool
        );
        assert_eq!(
            provider.list_executor_max_sessions(),
            provider.transfer_executor_max_sessions()
        );
        let worker = provider.clone_for_list().expect("clone from spec");
        assert!(!worker.is_connected(), "a scan worker dials on first use");
        assert!(worker.supports_transfer_worker_reuse());
    }

    /// CodeRabbit 4575991598 (A2): the delta probe cache key is one SSH
    /// connection's, made with its handle and dropped with it. No other
    /// provider shares or copies a handle: a pool worker (clone_for_transfer,
    /// and a scan worker, which is one) dials a connection of its own, so it
    /// has no key until it connects and never reads or removes the session's
    /// verdict, and a run that asks for delta uses no workers at all
    /// (`transfer_dag_sync::prepare_normal_file_workers`). Retiring the
    /// connection to reconnect in place, disconnecting and dropping the
    /// provider each remove the session's verdict, so the next connection
    /// starts from none under a key of its own.
    #[tokio::test]
    async fn the_delta_cache_key_lives_and_dies_with_its_ssh_connection() {
        use crate::delta_sync_rsync::{
            has_verdict_for_test, store_refusal_for_test, DeltaSessionKey, PROBE_CACHE_TEST_GUARD,
        };
        const REFUSED: &str = "native hard rejection (PinnedLoginRefused): refused";
        let _cache_guard = PROBE_CACHE_TEST_GUARD.lock().await;
        let mut provider = SftpProvider::new(SftpConfig {
            host: "example.com".to_string(),
            port: 22,
            username: "testuser".to_string(),
            password: Some(secrecy::SecretString::from("testpass".to_string())),
            private_key_path: None,
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            trust_unknown_hosts: false,
        });
        assert_eq!(provider.delta_session_key(), None, "no connection, no key");
        provider.connection_spec = Some(SftpConnectionSpec {
            pinned_private_key: None,
            pinned_key_sha256: None,
            pinned_auth_method: None,
            host: "example.com".to_string(),
            port: 22,
            username: "testuser".to_string(),
            password: Some(secrecy::SecretString::from("testpass".to_string())),
            private_key_path: None,
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            pinned_host_key_sha256: None,
            scp_fallback: true,
        });
        // As connect leaves it: a key made with the handle, a refusal stored.
        let connect = |provider: &mut SftpProvider| {
            provider.delta_session = Some(DeltaSessionKey::new());
            let key = provider.delta_session_key().unwrap().to_string();
            store_refusal_for_test(&key, REFUSED);
            key
        };
        let key = connect(&mut provider);

        let mut worker = provider
            .clone_for_transfer()
            .expect("a worker from the spec");
        let worker_sftp = worker
            .as_any_mut()
            .downcast_mut::<SftpProvider>()
            .expect("an SFTP worker");
        assert_eq!(
            worker_sftp.delta_session_key(),
            None,
            "its own connection, not yet made"
        );
        drop(worker);
        assert!(
            has_verdict_for_test(&key),
            "a worker leaves the session's verdict"
        );

        // Reconnect in place.
        provider.retire_ssh_connection().await;
        assert_eq!(provider.delta_session_key(), None);
        assert!(!has_verdict_for_test(&key), "retired with its connection");
        let again = connect(&mut provider);
        assert_ne!(again, key, "the new connection's key is its own");

        provider.disconnect().await.unwrap();
        assert!(!has_verdict_for_test(&again), "disconnect removes it");

        let last = connect(&mut provider);
        drop(provider);
        assert!(
            !has_verdict_for_test(&last),
            "dropping the provider removes it"
        );
    }

    #[test]
    fn sftp_pool_private_key_snapshot_survives_path_replacement() {
        let key = keys::PrivateKey::new(
            keys::ssh_key::private::Ed25519Keypair::from_seed(&[7; 32]).into(),
            "fixture",
        )
        .unwrap();
        let original = key.public_key().clone();
        let captured = std::sync::OnceLock::new();
        captured.set(Arc::new(key)).unwrap();
        let config = SftpConfig {
            host: "fixture.invalid".into(),
            port: 22,
            username: "fixture".into(),
            password: None,
            private_key_path: Some("/path/replaced-or-removed".into()),
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 1,
            trust_unknown_hosts: false,
        };
        let reused = captured_key(&config, &captured).unwrap();
        assert_eq!(reused.public_key(), &original);
        let cloned = std::sync::OnceLock::new();
        cloned.set(reused).unwrap();
        assert_eq!(
            captured_key(&config, &cloned).unwrap().public_key(),
            &original
        );
    }

    #[test]
    fn sftp_pool_ceiling_matches_the_intra_file_stream_range() {
        // --parallel is documented up to 32 and clamped per provider; the SFTP
        // ceiling follows the same 16 as --sftp-concurrency, so a request of
        // 16 is honoured and a request of 4 still yields 4 connections.
        let config = SftpConfig {
            host: "example.com".to_string(),
            port: 22,
            username: "testuser".to_string(),
            password: Some(secrecy::SecretString::from("testpass".to_string())),
            private_key_path: None,
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            trust_unknown_hosts: false,
        };
        let provider = SftpProvider::new(config);
        assert_eq!(provider.transfer_executor_max_sessions(), 16);
        assert_eq!(
            provider.transfer_executor_max_sessions() as usize,
            SFTP_MULTI_THREAD_MAX_STREAMS
        );
    }

    /// The live snapshot carries what this connection knows about
    /// `posix-rename@openssh.com`: not asked yet, it is known after asking;
    /// not advertised by the server, unsupported. Building the snapshot never
    /// asks the server (it is synchronous and takes `&self`).
    #[test]
    fn transfer_capabilities_carry_the_posix_rename_answer() {
        let config = SftpConfig {
            host: "example.com".to_string(),
            port: 22,
            username: "testuser".to_string(),
            password: Some(secrecy::SecretString::from("testpass".to_string())),
            private_key_path: None,
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            trust_unknown_hosts: false,
        };
        let mut provider = SftpProvider::new(config);
        assert_eq!(
            provider.transfer_capabilities().atomic_rename,
            crate::transfer_dag::Capability::SupportedAfterProbe
        );
        provider.posix_rename = PosixRenameSupport::Absent;
        assert_eq!(
            provider.transfer_capabilities().atomic_rename,
            crate::transfer_dag::Capability::Unsupported
        );
    }

    #[test]
    fn sftp_multi_thread_cutoff_floor_matches_setter() {
        // R21: the trait floor is the same 1 MiB bound the setter applies,
        // so the batch executor mirrors the single-file path.
        let config = SftpConfig {
            host: "example.com".to_string(),
            port: 22,
            username: "testuser".to_string(),
            password: Some(secrecy::SecretString::from("testpass".to_string())),
            private_key_path: None,
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            trust_unknown_hosts: false,
        };
        let mut provider = SftpProvider::new(config);
        assert_eq!(
            provider.multi_thread_cutoff_floor(),
            SFTP_MULTI_THREAD_CUTOFF_FLOOR
        );
        provider.set_multi_thread_download(4, 0);
        assert_eq!(provider.multi_thread_cutoff, 1024 * 1024);
        assert_eq!(
            provider.multi_thread_cutoff,
            provider.multi_thread_cutoff_floor()
        );
    }

    #[test]
    fn sftp_workers_opt_into_warm_reuse_like_ftp() {
        // PD-FTP-2 pool semantics: a worker is recycled only when the provider
        // opts in. SFTP now does, so a batch pays one SSH handshake per lease,
        // not one per file. Pinned here so a future "honest default false"
        // cannot come back without a measured reason.
        let config = SftpConfig {
            host: "example.com".to_string(),
            port: 22,
            username: "testuser".to_string(),
            password: Some(secrecy::SecretString::from("testpass".to_string())),
            private_key_path: None,
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            trust_unknown_hosts: false,
        };
        let provider = SftpProvider::new(config);
        assert!(provider.supports_transfer_worker_reuse());
    }

    #[test]
    fn sftp_connections_send_small_packets_without_waiting_for_an_ack() {
        let config = sftp_ssh_client_config(30, Preferred::default());
        assert!(
            config.nodelay,
            "with Nagle on, every READ request and WINDOW_ADJUST waits for the previous small segment's ACK"
        );
        // The rest of the configuration is what `connect` used before.
        assert_eq!(
            config.inactivity_timeout,
            Some(std::time::Duration::from_secs(60))
        );
        assert_eq!(
            config.keepalive_interval,
            Some(std::time::Duration::from_secs(15))
        );
        assert_eq!(config.keepalive_max, 3);
    }

    #[test]
    fn test_sftp_provider_creation() {
        let config = SftpConfig {
            host: "example.com".to_string(),
            port: 22,
            username: "testuser".to_string(),
            password: Some(secrecy::SecretString::from("testpass".to_string())),
            private_key_path: None,
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            trust_unknown_hosts: false,
        };

        let provider = SftpProvider::new(config);
        assert_eq!(provider.provider_type(), ProviderType::Sftp);
        assert!(!provider.is_connected());
    }

    /// The native delta transport has two SSH stacks, and only russh says
    /// whether a command ended with status 0 or with none. Every way a session
    /// can have logged in gives a russh transport or no delta at all, with a key
    /// file and a password in the profile. Without a login there is no delta.
    #[cfg(feature = "aerorsync")]
    #[test]
    fn no_session_gets_the_libssh2_delta_transport() {
        use crate::aerorsync::ssh_transport::SshHostKeyPolicy;
        use SshAuthMethod::*;

        let key = keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519).unwrap();
        let mut with_delta = Vec::new();
        for method in [
            NoCredential,
            PrivateKey,
            Password,
            PasswordKeyboardInteractive,
            PrivateKeyAndPassword,
            PrivateKeyAndKeyboardInteractive,
        ] {
            // A new way to log in does not compile here until it is listed.
            match method {
                NoCredential
                | PrivateKey
                | Password
                | PasswordKeyboardInteractive
                | PrivateKeyAndPassword
                | PrivateKeyAndKeyboardInteractive => {}
            }
            for captured in [true, false] {
                let password = Some(secrecy::SecretString::from("testpass".to_string()));
                let key_path = Some("/some/key".to_string());
                let mut provider = SftpProvider::new(SftpConfig {
                    host: "example.com".into(),
                    port: 22,
                    username: "testuser".into(),
                    password: password.clone(),
                    private_key_path: key_path.clone(),
                    key_passphrase: None,
                    initial_path: None,
                    timeout_secs: 30,
                    trust_unknown_hosts: false,
                });
                assert!(provider.delta_transport().is_none(), "before the login");
                provider.connection_spec = Some(SftpConnectionSpec {
                    pinned_key_sha256: captured.then(|| public_key_sha256(&key)),
                    pinned_private_key: captured.then(|| Arc::new(key.clone())),
                    pinned_auth_method: Some(method),
                    host: "example.com".to_string(),
                    port: 22,
                    username: "testuser".to_string(),
                    password,
                    private_key_path: key_path,
                    key_passphrase: None,
                    initial_path: None,
                    timeout_secs: 30,
                    pinned_host_key_sha256: None,
                    scp_fallback: true,
                });
                let Some(config) = provider.rsync_config_for_delta(None) else {
                    continue;
                };
                let transport = crate::aerorsync_adapter::config::transport_from_rsync_config(
                    &config,
                    SshHostKeyPolicy::AcceptAny,
                )
                .unwrap();
                assert!(transport.ssh_config().prefers_russh_leg(), "{method:?}");
                with_delta.push((method, captured));
            }
        }
        let expected = [(PrivateKey, true), (Password, true), (Password, false)];
        assert_eq!(with_delta, expected);
    }

    #[test]
    fn delta_cannot_replace_none_auth_with_a_configured_key() {
        let mut provider = SftpProvider::new(SftpConfig {
            host: "example.com".into(),
            port: 22,
            username: "testuser".into(),
            password: Some(secrecy::SecretString::from("password".to_string())),
            private_key_path: Some("/changed/key".into()),
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            trust_unknown_hosts: false,
        });
        provider.connection_spec = Some(SftpConnectionSpec {
            pinned_private_key: None,
            pinned_key_sha256: None,
            pinned_auth_method: Some(SshAuthMethod::NoCredential),
            host: "example.com".to_string(),
            port: 22,
            username: "testuser".to_string(),
            password: Some(secrecy::SecretString::from("testpass".to_string())),
            private_key_path: None,
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            pinned_host_key_sha256: None,
            scp_fallback: true,
        });
        assert!(provider.rsync_config_for_delta(None).is_none());
        // A key login with no captured key has nothing to pin: no delta, and
        // the configured path is not a substitute.
        provider
            .connection_spec
            .as_mut()
            .unwrap()
            .pinned_auth_method = Some(SshAuthMethod::PrivateKey);
        assert!(provider.rsync_config_for_delta(None).is_none());
        // Neither does a server that wanted the key and the password, however
        // it took the password: the delta login gives one of them.
        for method in [
            SshAuthMethod::PrivateKeyAndPassword,
            SshAuthMethod::PrivateKeyAndKeyboardInteractive,
        ] {
            provider
                .connection_spec
                .as_mut()
                .unwrap()
                .pinned_auth_method = Some(method);
            assert!(
                provider.rsync_config_for_delta(None).is_none(),
                "{method:?}"
            );
        }
        provider
            .connection_spec
            .as_mut()
            .unwrap()
            .pinned_auth_method = Some(SshAuthMethod::Password);
        let delta = provider.rsync_config_for_delta(None).unwrap();
        assert!(delta.ssh_key_path.is_none());
        assert_eq!(
            delta.auth_method,
            crate::rsync_over_ssh::AuthMethod::Password
        );
    }

    /// A session that logged in with a key gets a delta config that carries
    /// that key object, the fingerprint recorded at login and no path,
    /// whatever `private_key_path` says now. The native transport built from
    /// it holds the same object, is on the russh leg and passes the login
    /// check; the rsync binary is refused for it.
    #[test]
    fn delta_for_a_key_session_carries_the_login_key_and_never_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("id_ed25519");
        let write = |key: &keys::PrivateKey| {
            std::fs::write(
                &key_path,
                key.to_openssh(keys::ssh_key::LineEnding::LF)
                    .unwrap()
                    .as_bytes(),
            )
            .unwrap();
        };
        let login_key = keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519).unwrap();
        write(&login_key);

        let config = SftpConfig {
            host: "example.com".into(),
            port: 22,
            username: "testuser".into(),
            password: Some(secrecy::SecretString::from("password".to_string())),
            private_key_path: Some(key_path.to_string_lossy().into_owned()),
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            trust_unknown_hosts: false,
        };
        // The production capture: the key is parsed at login and pinned once
        // the server accepts it.
        let captured = std::sync::OnceLock::new();
        let login = captured_key(&config, &captured).unwrap();
        captured.set(login.clone()).unwrap();
        let login_sha256 = public_key_sha256(&login_key);

        let mut provider = SftpProvider::new(config);
        provider.connection_spec = Some(SftpConnectionSpec {
            pinned_private_key: captured.get().cloned(),
            pinned_key_sha256: Some(login_sha256.clone()),
            pinned_auth_method: Some(SshAuthMethod::PrivateKey),
            host: "example.com".to_string(),
            port: 22,
            username: "testuser".to_string(),
            password: None,
            private_key_path: Some(key_path.to_string_lossy().into_owned()),
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            pinned_host_key_sha256: None,
            scp_fallback: true,
        });

        // Unchanged key: a delta config is produced, with the login key.
        let delta = provider.rsync_config_for_delta(None).unwrap();
        assert!(Arc::ptr_eq(
            delta.pinned_private_key.as_ref().unwrap(),
            &login
        ));
        assert_eq!(
            delta.pinned_key_sha256.as_deref(),
            Some(login_sha256.as_str())
        );

        // The file is replaced by another valid key after login: the config
        // still carries the login key, never the file.
        let replacement =
            keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519).unwrap();
        write(&replacement);

        let delta = provider.rsync_config_for_delta(None).unwrap();
        let carried = delta.pinned_private_key.as_ref().unwrap();
        assert!(Arc::ptr_eq(carried, &login));
        assert_eq!(
            carried.public_key().key_data(),
            login_key.public_key().key_data()
        );
        assert!(delta.ssh_key_path.is_none());
        assert!(delta.ssh_password.is_none());
        assert_eq!(delta.auth_method, crate::rsync_over_ssh::AuthMethod::SshKey);
        assert!(delta.validate_auth_material().is_ok());

        // No rsync binary for this session: it would run `ssh -i <path>`.
        assert!(!classic_binary_allowed(&delta));

        #[cfg(feature = "aerorsync")]
        {
            use crate::aerorsync::ssh_transport::SshHostKeyPolicy;
            let transport = crate::aerorsync_adapter::config::transport_from_rsync_config(
                &delta,
                SshHostKeyPolicy::AcceptAny,
            )
            .unwrap();
            let ssh = transport.ssh_config();
            let pinned = ssh.pinned_private_key.as_ref().unwrap();
            assert!(Arc::ptr_eq(pinned.key(), &login));
            assert!(Arc::ptr_eq(&pinned.verified_key().unwrap(), &login));
            assert_eq!(ssh.private_key_path, std::path::PathBuf::new());
            assert!(ssh.prefers_russh_leg());
        }
    }

    /// A re-dial that ends up holding another key object than the one the
    /// first login used (the recorded fingerprint is kept across re-dials)
    /// still gets a delta config, but the native transport refuses to offer
    /// that key, with a typed error and before any socket is opened. The
    /// rsync binary is not a way around it.
    #[test]
    fn delta_for_a_key_session_refuses_a_key_that_is_not_the_login_key() {
        let login_key = keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519).unwrap();
        let replacement =
            keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519).unwrap();
        let mut provider = SftpProvider::new(SftpConfig {
            host: "example.com".into(),
            port: 22,
            username: "testuser".into(),
            password: None,
            private_key_path: Some("/changed/key".into()),
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            trust_unknown_hosts: false,
        });
        provider.connection_spec = Some(SftpConnectionSpec {
            pinned_private_key: Some(Arc::new(replacement)),
            pinned_key_sha256: Some(public_key_sha256(&login_key)),
            pinned_auth_method: Some(SshAuthMethod::PrivateKey),
            host: "example.com".to_string(),
            port: 22,
            username: "testuser".to_string(),
            password: None,
            private_key_path: Some("/changed/key".into()),
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            pinned_host_key_sha256: None,
            scp_fallback: true,
        });
        let delta = provider.rsync_config_for_delta(None).unwrap();
        assert!(delta.ssh_key_path.is_none());
        assert!(!classic_binary_allowed(&delta));

        #[cfg(feature = "aerorsync")]
        {
            use crate::aerorsync::ssh_transport::SshHostKeyPolicy;
            use crate::aerorsync::types::AerorsyncErrorKind;
            let transport = crate::aerorsync_adapter::config::transport_from_rsync_config(
                &delta,
                SshHostKeyPolicy::AcceptAny,
            )
            .unwrap();
            let pinned = transport.ssh_config().pinned_private_key.as_ref().unwrap();
            let err = pinned.verified_key().unwrap_err();
            assert_eq!(err.kind, AerorsyncErrorKind::PinnedKeyMismatch);
            // The connect path runs the same check before it dials, so this
            // returns at once with the typed refusal and never reaches the
            // network (a dial would end in a transport error instead).
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let err = runtime
                .block_on(
                    crate::aerorsync::russh_session_transport::RusshSessionTransport::connect(
                        transport.ssh_config().clone(),
                    ),
                )
                .err()
                .expect("a key that is not the login key is refused");
            assert_eq!(err.kind, AerorsyncErrorKind::PinnedKeyMismatch);
        }
    }

    /// A session that logged in with `none` gets no delta transport at all,
    /// even with a key path and a password configured.
    #[test]
    fn delta_for_a_none_session_is_never_produced() {
        let mut provider = SftpProvider::new(SftpConfig {
            host: "example.com".into(),
            port: 22,
            username: "testuser".into(),
            password: Some(secrecy::SecretString::from("password".to_string())),
            private_key_path: Some("/some/key".into()),
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            trust_unknown_hosts: false,
        });
        let key = keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519).unwrap();
        provider.connection_spec = Some(SftpConnectionSpec {
            pinned_key_sha256: Some(public_key_sha256(&key)),
            pinned_private_key: Some(Arc::new(key)),
            pinned_auth_method: Some(SshAuthMethod::NoCredential),
            host: "example.com".to_string(),
            port: 22,
            username: "testuser".to_string(),
            password: Some(secrecy::SecretString::from("testpass".to_string())),
            private_key_path: Some("/some/key".into()),
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            pinned_host_key_sha256: None,
            scp_fallback: true,
        });
        assert!(provider.rsync_config_for_delta(None).is_none());
    }

    /// Sessions that did not log in with a key keep the rsync binary as a
    /// candidate; only a pinned session key rules it out.
    #[test]
    fn classic_binary_is_ruled_out_only_by_a_pinned_session_key() {
        let key = keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519).unwrap();
        let unpinned = crate::rsync_over_ssh::RsyncConfig {
            ssh_key_path: Some(std::path::PathBuf::from("/tmp/key")),
            ..Default::default()
        };
        assert!(classic_binary_allowed(&unpinned));
        let pinned = crate::rsync_over_ssh::RsyncConfig {
            pinned_private_key: Some(Arc::new(key)),
            ..unpinned
        };
        assert!(!classic_binary_allowed(&pinned));
    }

    #[test]
    fn delta_rsync_config_accepts_password_only_profile() {
        use crate::rsync_over_ssh::AuthMethod;
        use secrecy::ExposeSecret;

        let config = SftpConfig {
            host: "nas.local".to_string(),
            port: 2222,
            username: "alice".to_string(),
            password: Some(secrecy::SecretString::from("secret".to_string())),
            private_key_path: None,
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            trust_unknown_hosts: false,
        };

        let provider = SftpProvider::new(config);
        let cfg = provider
            .rsync_config_for_delta(Some(std::path::PathBuf::from("/tmp/known_hosts")))
            .expect("password-only profile should be delta-config eligible");

        assert_eq!(cfg.auth_method, AuthMethod::Password);
        assert!(cfg.ssh_key_path.is_none());
        assert_eq!(cfg.ssh_host, "nas.local");
        assert_eq!(cfg.ssh_port, Some(2222));
        assert_eq!(cfg.ssh_password.as_ref().unwrap().expose_secret(), "secret");
        assert!(cfg.validate_auth_material().is_ok());
    }

    #[test]
    fn delta_rsync_config_rejects_empty_password_without_key() {
        let config = SftpConfig {
            host: "nas.local".to_string(),
            port: 22,
            username: "alice".to_string(),
            password: Some(secrecy::SecretString::from(String::new())),
            private_key_path: None,
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            trust_unknown_hosts: false,
        };

        let provider = SftpProvider::new(config);
        assert!(provider.rsync_config_for_delta(None).is_none());
    }

    #[cfg(feature = "aerorsync")]
    #[test]
    fn aerorsync_native_metadata_policy_is_linux_acl_unix_xattr_and_soft_loss() {
        let transport = crate::aerorsync::delta_transport_impl::AerorsyncDeltaTransport::new(
            crate::aerorsync::russh_session_transport::test_dummy_config(),
            1,
        );
        let configured = configure_aerorsync_metadata(transport);

        #[cfg(target_os = "linux")]
        assert_eq!(configured.metadata_policy(), (true, true, false));
        #[cfg(all(unix, not(target_os = "linux")))]
        assert_eq!(configured.metadata_policy(), (true, false, false));
        #[cfg(not(unix))]
        assert_eq!(configured.metadata_policy(), (false, false, false));
    }

    #[test]
    fn test_normalize_path() {
        let config = SftpConfig {
            host: "example.com".to_string(),
            port: 22,
            username: "testuser".to_string(),
            password: None,
            private_key_path: None,
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            trust_unknown_hosts: false,
        };

        let mut provider = SftpProvider::new(config);
        provider.current_dir = "/home/user".to_string();
        provider.home_dir = "/home/user".to_string();

        assert_eq!(provider.normalize_path("/absolute"), "/absolute");
        assert_eq!(provider.normalize_path("relative"), "/home/user/relative");
        assert_eq!(provider.normalize_path(".."), "/home");
        assert_eq!(provider.normalize_path("."), "/home/user");
        assert_eq!(provider.normalize_path("~"), "/home/user");
        assert_eq!(
            provider.normalize_path("~/documents"),
            "/home/user/documents"
        );
    }

    #[test]
    fn test_format_permissions() {
        assert_eq!(format_permissions(0o755, true), "drwxr-xr-x");
        assert_eq!(format_permissions(0o644, false), "-rw-r--r--");
        assert_eq!(format_permissions(0o777, true), "drwxrwxrwx");
        assert_eq!(format_permissions(0o600, false), "-rw-------");
    }

    #[test]
    fn test_symlink_bit_reads_the_readdir_mode() {
        // A mode word carrying file-type bits answers on its own, which is
        // what lets `list` skip one SSH_FXP_LSTAT per directory entry.
        assert_eq!(symlink_bit(0o120777), Some(true)); // symlink
        assert_eq!(symlink_bit(0o100644), Some(false)); // regular file
        assert_eq!(symlink_bit(0o040755), Some(false)); // directory
        assert_eq!(symlink_bit(0o140755), Some(false)); // socket
        assert_eq!(symlink_bit(0o060660), Some(false)); // block device
    }

    #[test]
    fn test_symlink_bit_is_unknown_without_file_type_bits() {
        // Firmware that sends permission bits only must not be read as
        // "not a symlink": the caller has to fall back to an LSTAT probe,
        // otherwise a symlink-to-directory is walked into (GAP-A02).
        assert_eq!(symlink_bit(0o755), None);
        assert_eq!(symlink_bit(0o644), None);
        assert_eq!(symlink_bit(0), None);
    }

    fn sftp_status(
        code: russh_sftp::protocol::StatusCode,
        message: &str,
    ) -> russh_sftp::client::error::Error {
        russh_sftp::client::error::Error::Status(russh_sftp::protocol::Status {
            id: 1,
            status_code: code,
            error_message: message.to_string(),
            language_tag: "en".into(),
        })
    }

    #[test]
    fn a_read_of_a_missing_file_is_not_found_and_other_failures_are_not() {
        assert!(matches!(
            classify_sftp_read_err(sftp_status(
                russh_sftp::protocol::StatusCode::NoSuchFile,
                "No such file"
            )),
            ProviderError::NotFound(_)
        ));
        // A file that exists and could not be read is not an absent one.
        assert!(matches!(
            classify_sftp_read_err(sftp_status(
                russh_sftp::protocol::StatusCode::PermissionDenied,
                "Permission denied"
            )),
            ProviderError::TransferFailed(_)
        ));
    }

    fn decided(failure: SftpListFailure) -> ProviderError {
        match failure {
            SftpListFailure::Decided(error) => error,
            SftpListFailure::Ambiguous(message) => panic!("expected a decided failure: {message}"),
        }
    }

    #[test]
    fn a_listing_is_not_found_only_when_the_folder_is_missing() {
        assert!(matches!(
            decided(classify_sftp_list_err(sftp_status(
                russh_sftp::protocol::StatusCode::NoSuchFile,
                "No such file"
            ))),
            ProviderError::NotFound(_)
        ));
        // An existing folder the user may not read is not a missing one: read
        // as NotFound, `rm --force` reported it deleted and exited 0.
        match decided(classify_sftp_list_err(sftp_status(
            russh_sftp::protocol::StatusCode::PermissionDenied,
            "Permission denied",
        ))) {
            ProviderError::PermissionDenied(message) => {
                assert!(message.contains("Failed to list directory"), "{message}")
            }
            other => panic!("expected PermissionDenied, got {other:?}"),
        }
        assert!(matches!(
            decided(classify_sftp_list_err(sftp_status(
                russh_sftp::protocol::StatusCode::ConnectionLost,
                "Connection lost"
            ))),
            ProviderError::ConnectionLost(_)
        ));
        assert!(matches!(
            decided(classify_sftp_list_err(sftp_status(
                russh_sftp::protocol::StatusCode::NoConnection,
                "No connection"
            ))),
            ProviderError::NotConnected
        ));
        // A transport error is not a missing folder either.
        assert!(!matches!(
            decided(classify_sftp_list_err(
                russh_sftp::client::error::Error::IO("broken pipe".into())
            )),
            ProviderError::NotFound(_)
        ));
    }

    #[test]
    fn a_generic_listing_failure_is_settled_by_whether_the_folder_exists() {
        for code in [
            russh_sftp::protocol::StatusCode::Failure,
            russh_sftp::protocol::StatusCode::BadMessage,
            russh_sftp::protocol::StatusCode::OpUnsupported,
        ] {
            let message = match classify_sftp_list_err(sftp_status(code, "Failure")) {
                SftpListFailure::Ambiguous(message) => message,
                SftpListFailure::Decided(error) => panic!("{code:?} decided as {error:?}"),
            };
            // A server that answers a missing folder with FAILURE keeps the
            // NotFound its callers expect for "not there yet".
            assert!(matches!(
                resolve_ambiguous_list_failure(message.clone(), Ok(false)),
                ProviderError::NotFound(_)
            ));
            // An existing folder that failed to list is an error, never absent.
            assert!(matches!(
                resolve_ambiguous_list_failure(message.clone(), Ok(true)),
                ProviderError::ServerError(_)
            ));
            assert!(matches!(
                resolve_ambiguous_list_failure(
                    message,
                    Err(ProviderError::PermissionDenied("no".into()))
                ),
                ProviderError::PermissionDenied(_)
            ));
        }
    }

    #[test]
    fn a_stat_is_not_found_only_when_the_path_is_missing() {
        // The message of a real "no such file" is unchanged.
        match classify_sftp_metadata_err(
            sftp_status(russh_sftp::protocol::StatusCode::NoSuchFile, "No such file"),
            "Failed to stat",
        ) {
            ProviderError::NotFound(message) => assert_eq!(message, "No such file: No such file"),
            other => panic!("expected NotFound, got {other:?}"),
        }
        // A path behind a folder the user may not traverse exists: read as
        // NotFound, a no-clobber check passed and a delete reported it gone.
        assert!(matches!(
            classify_sftp_metadata_err(
                sftp_status(
                    russh_sftp::protocol::StatusCode::PermissionDenied,
                    "Permission denied"
                ),
                "Failed to stat"
            ),
            ProviderError::PermissionDenied(_)
        ));
        match classify_sftp_metadata_err(
            sftp_status(russh_sftp::protocol::StatusCode::Failure, "Failure"),
            "Failed to read size",
        ) {
            ProviderError::ServerError(message) => {
                assert!(message.starts_with("Failed to read size: "), "{message}")
            }
            other => panic!("expected ServerError, got {other:?}"),
        }
        assert!(matches!(
            classify_sftp_metadata_err(
                sftp_status(
                    russh_sftp::protocol::StatusCode::ConnectionLost,
                    "Connection lost"
                ),
                "Failed to change directory"
            ),
            ProviderError::ConnectionLost(_)
        ));
        assert!(!matches!(
            classify_sftp_metadata_err(
                russh_sftp::client::error::Error::IO("broken pipe".into()),
                "Failed to stat"
            ),
            ProviderError::NotFound(_)
        ));
    }

    #[test]
    fn an_ambiguous_stat_failure_is_settled_by_the_parent_listing() {
        assert!(is_ambiguous_sftp_status(&sftp_status(
            russh_sftp::protocol::StatusCode::Failure,
            "Failure"
        )));
        assert!(!is_ambiguous_sftp_status(&sftp_status(
            russh_sftp::protocol::StatusCode::PermissionDenied,
            "Permission denied"
        )));
        assert_eq!(split_sftp_parent("/a/b/c.txt"), Some(("/a/b", "c.txt")));
        assert_eq!(split_sftp_parent("/top"), Some(("/", "top")));
        assert_eq!(split_sftp_parent("/a/dir/"), Some(("/a", "dir")));
        assert_eq!(split_sftp_parent("/"), None);

        let classified = || ProviderError::ServerError("Failed to stat: Failure: x".into());
        // The parent does not list the name: the path is missing, whatever
        // FAILURE the server answered the stat with.
        assert!(matches!(
            resolve_ambiguous_stat_failure(
                classified(),
                "Failure: x".into(),
                "c.txt",
                Some(vec!["other".into()])
            ),
            ProviderError::NotFound(_)
        ));
        // It does list it: the path exists and the stat failed.
        assert!(matches!(
            resolve_ambiguous_stat_failure(
                classified(),
                "Failure: x".into(),
                "c.txt",
                Some(vec!["c.txt".into()])
            ),
            ProviderError::ServerError(_)
        ));
        // The parent does not list either: nothing proves absence.
        assert!(matches!(
            resolve_ambiguous_stat_failure(classified(), "Failure: x".into(), "c.txt", None),
            ProviderError::ServerError(_)
        ));
    }

    #[test]
    fn exists_maps_a_present_path_to_true() {
        assert!(map_sftp_try_exists(Ok(true)).unwrap());
    }

    #[test]
    fn exists_maps_a_missing_path_to_false() {
        // russh-sftp::try_exists converts SSH_FX_NO_SUCH_FILE into Ok(false).
        assert!(!map_sftp_try_exists(Ok(false)).unwrap());
        // Defensive: if a future russh-sftp leaves that status as Err, absence
        // must still be Ok(false) so a sync into a directory not yet created
        // keeps scanning it as an empty tree.
        let err = sftp_status(russh_sftp::protocol::StatusCode::NoSuchFile, "No such file");
        assert!(!map_sftp_try_exists(Err(err)).unwrap());
    }

    #[test]
    fn exists_maps_permission_denied_to_err_not_absent() {
        let err = sftp_status(
            russh_sftp::protocol::StatusCode::PermissionDenied,
            "Permission denied",
        );
        match map_sftp_try_exists(Err(err)) {
            Err(ProviderError::PermissionDenied(message)) => {
                assert!(
                    message.to_ascii_lowercase().contains("permission"),
                    "got {message:?}"
                );
            }
            other => panic!("permission denied must stay an error, got {other:?}"),
        }
    }

    #[test]
    fn exists_maps_an_io_failure_to_err_not_absent() {
        let err = russh_sftp::client::error::Error::IO("broken pipe".into());
        assert!(
            map_sftp_try_exists(Err(err)).is_err(),
            "an I/O failure must stay an error, not Ok(false)"
        );
    }

    /// Where [`GoingAwayServer`] stops: from the n-th WRITE or the n-th READ
    /// it receives it answers nothing, and a moment later the transport
    /// between it and the client is cut, as when the server process dies or
    /// restarts mid-transfer. The moment lets the client fill its pipeline:
    /// every request in flight is then waiting at the cut, and none goes out
    /// after it (one would fail at once on the closed session and prove
    /// nothing). `Stall` stops answering at the n-th WRITE and keeps the
    /// transport, as an SFTP server stuck behind an SSH connection that still
    /// answers.
    #[derive(Clone, Copy)]
    enum GoAwayAt {
        Write(usize),
        Read(usize),
        Stall(usize),
        /// Goes away at the n-th STAT, LSTAT or FSTAT.
        Stat(usize),
        /// Goes away at the first OPENDIR.
        OpenDir,
        /// Stays, and answers every WRITE after this long.
        SlowWrites(std::time::Duration),
        /// Stays, answers each of the first n WRITEs after this long and the
        /// rest at once: a link that is slow for a while, then recovers.
        SlowFirstWrites(usize, std::time::Duration),
        /// Stays, and refuses every STAT, LSTAT and FSTAT.
        StatRefused,
        /// Goes away at the first OPEN (a create is an OPEN too).
        Open,
        /// Goes away at the first SETSTAT.
        SetStat,
        /// Goes away at the first REALPATH.
        RealPath,
        /// Stays, and never answers an OPEN.
        OpenUnanswered,
        /// Stays, and never answers a CLOSE.
        CloseUnanswered,
        /// Lists entries without attributes, so that a listing asks for each
        /// one, and goes away at the first of those STATs.
        ListFollowUp,
        /// Goes away at the n-th OPENDIR, after listing a folder `sub` and
        /// a file `b.txt` in every folder it opened before.
        OpenDirAt(usize),
    }

    /// An SFTP server on an in-memory transport that goes away in the middle
    /// of a transfer. It serves `source` to reads and answers stat with its
    /// size, so an upload, a resumed upload and a download all get going.
    struct GoingAwayServer {
        at: GoAwayAt,
        writes: usize,
        reads: usize,
        stats: usize,
        opendirs: usize,
        /// Directory handles whose entries were sent: the next READDIR of
        /// each ends the listing.
        listed: std::collections::HashSet<String>,
        source: Arc<Vec<u8>>,
        cut: Arc<tokio::sync::Notify>,
    }

    impl GoingAwayServer {
        fn ok(id: u32) -> russh_sftp::protocol::Status {
            russh_sftp::protocol::Status {
                id,
                status_code: russh_sftp::protocol::StatusCode::Ok,
                error_message: "Ok".to_string(),
                language_tag: "en-US".to_string(),
            }
        }

        fn attrs(&self, id: u32) -> russh_sftp::protocol::Attrs {
            russh_sftp::protocol::Attrs {
                id,
                attrs: russh_sftp::protocol::FileAttributes {
                    size: Some(self.source.len() as u64),
                    permissions: Some(0o100644),
                    ..Default::default()
                },
            }
        }

        /// The answer to a STAT, LSTAT or FSTAT.
        async fn stat_reply(
            &mut self,
            id: u32,
        ) -> Result<russh_sftp::protocol::Attrs, russh_sftp::protocol::StatusCode> {
            self.stats += 1;
            if matches!(self.at, GoAwayAt::Stat(n) if n == self.stats)
                || matches!(self.at, GoAwayAt::ListFollowUp)
            {
                self.go_away().await;
            }
            if matches!(self.at, GoAwayAt::StatRefused) {
                return Err(russh_sftp::protocol::StatusCode::PermissionDenied);
            }
            Ok(self.attrs(id))
        }

        /// Answer nothing more, and cut the transport a moment later.
        async fn go_away(&self) -> ! {
            let cut = self.cut.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                cut.notify_one();
            });
            std::future::pending::<()>().await;
            unreachable!()
        }
    }

    impl russh_sftp::server::Handler for GoingAwayServer {
        type Error = russh_sftp::protocol::StatusCode;

        fn unimplemented(&self) -> Self::Error {
            russh_sftp::protocol::StatusCode::OpUnsupported
        }

        async fn open(
            &mut self,
            id: u32,
            filename: russh_sftp::protocol::SftpString,
            _pflags: russh_sftp::protocol::OpenFlags,
            _attrs: russh_sftp::protocol::FileAttributes,
        ) -> Result<russh_sftp::protocol::Handle, Self::Error> {
            if matches!(self.at, GoAwayAt::Open) {
                self.go_away().await;
            }
            if matches!(self.at, GoAwayAt::OpenUnanswered) {
                std::future::pending::<()>().await;
            }
            Ok(russh_sftp::protocol::Handle {
                id,
                handle: filename.into(),
            })
        }

        async fn close(
            &mut self,
            id: u32,
            _handle: russh_sftp::protocol::SftpHandle,
        ) -> Result<russh_sftp::protocol::Status, Self::Error> {
            if matches!(self.at, GoAwayAt::CloseUnanswered) {
                std::future::pending::<()>().await;
            }
            Ok(Self::ok(id))
        }

        async fn setstat(
            &mut self,
            id: u32,
            _path: russh_sftp::protocol::SftpString,
            _attrs: russh_sftp::protocol::FileAttributes,
        ) -> Result<russh_sftp::protocol::Status, Self::Error> {
            if matches!(self.at, GoAwayAt::SetStat) {
                self.go_away().await;
            }
            Ok(Self::ok(id))
        }

        async fn realpath(
            &mut self,
            id: u32,
            path: russh_sftp::protocol::SftpString,
        ) -> Result<russh_sftp::protocol::Name, Self::Error> {
            if matches!(self.at, GoAwayAt::RealPath) {
                self.go_away().await;
            }
            Ok(russh_sftp::protocol::Name {
                id,
                files: vec![russh_sftp::protocol::File::dummy(path)],
            })
        }

        async fn write(
            &mut self,
            id: u32,
            _handle: russh_sftp::protocol::SftpHandle,
            _offset: u64,
            _data: Vec<u8>,
        ) -> Result<russh_sftp::protocol::Status, Self::Error> {
            self.writes += 1;
            if matches!(self.at, GoAwayAt::Write(n) if n == self.writes) {
                self.go_away().await;
            }
            if matches!(self.at, GoAwayAt::Stall(n) if n == self.writes) {
                std::future::pending::<()>().await;
            }
            if let GoAwayAt::SlowWrites(delay) = self.at {
                tokio::time::sleep(delay).await;
            }
            if let GoAwayAt::SlowFirstWrites(n, delay) = self.at {
                if self.writes <= n {
                    tokio::time::sleep(delay).await;
                }
            }
            Ok(Self::ok(id))
        }

        async fn read(
            &mut self,
            id: u32,
            _handle: russh_sftp::protocol::SftpHandle,
            offset: u64,
            len: u32,
        ) -> Result<russh_sftp::protocol::Data, Self::Error> {
            self.reads += 1;
            if matches!(self.at, GoAwayAt::Read(n) if n == self.reads) {
                self.go_away().await;
            }
            let start = offset as usize;
            if start >= self.source.len() {
                return Err(russh_sftp::protocol::StatusCode::Eof);
            }
            let end = (start + len as usize).min(self.source.len());
            Ok(russh_sftp::protocol::Data {
                id,
                data: self.source[start..end].to_vec(),
            })
        }

        async fn stat(
            &mut self,
            id: u32,
            _path: russh_sftp::protocol::SftpString,
        ) -> Result<russh_sftp::protocol::Attrs, Self::Error> {
            self.stat_reply(id).await
        }

        async fn lstat(
            &mut self,
            id: u32,
            _path: russh_sftp::protocol::SftpString,
        ) -> Result<russh_sftp::protocol::Attrs, Self::Error> {
            self.stat_reply(id).await
        }

        async fn fstat(
            &mut self,
            id: u32,
            _handle: russh_sftp::protocol::SftpHandle,
        ) -> Result<russh_sftp::protocol::Attrs, Self::Error> {
            self.stat_reply(id).await
        }

        async fn opendir(
            &mut self,
            id: u32,
            path: russh_sftp::protocol::SftpString,
        ) -> Result<russh_sftp::protocol::Handle, Self::Error> {
            self.opendirs += 1;
            if matches!(self.at, GoAwayAt::OpenDir)
                || matches!(self.at, GoAwayAt::OpenDirAt(n) if n == self.opendirs)
            {
                self.go_away().await;
            }
            Ok(russh_sftp::protocol::Handle {
                id,
                handle: path.into(),
            })
        }

        async fn readdir(
            &mut self,
            id: u32,
            handle: russh_sftp::protocol::SftpHandle,
        ) -> Result<russh_sftp::protocol::Name, Self::Error> {
            if !self
                .listed
                .insert(String::from_utf8_lossy(handle.as_bytes()).into_owned())
            {
                return Err(russh_sftp::protocol::StatusCode::Eof);
            }
            let with_mode = |mode: Option<u32>| russh_sftp::protocol::FileAttributes {
                permissions: mode,
                ..Default::default()
            };
            let files = if matches!(self.at, GoAwayAt::ListFollowUp) {
                ["a.txt", "b.txt", "c.txt"]
                    .map(|name| russh_sftp::protocol::File::new(name, with_mode(None)))
                    .into()
            } else {
                vec![
                    russh_sftp::protocol::File::new("sub", with_mode(Some(0o40755))),
                    russh_sftp::protocol::File::new("b.txt", with_mode(Some(0o100644))),
                ]
            };
            Ok(russh_sftp::protocol::Name { id, files })
        }
    }

    /// How [`LinkStatServer`] answers LSTAT.
    #[derive(Clone, Copy, Debug)]
    enum LstatAnswer {
        Refused,
        Typeless,
        Regular,
        Symlink,
        /// A type that is not STAT's regular file: the path changed between
        /// the calls, or the server contradicts itself (U1).
        Directory,
        Fifo,
        /// Nothing at the path.
        Missing,
    }

    /// An SFTP server whose STAT finds a regular file (as it does through a
    /// link) and whose LSTAT answers as told.
    struct LinkStatServer(LstatAnswer);

    impl russh_sftp::server::Handler for LinkStatServer {
        type Error = russh_sftp::protocol::StatusCode;

        fn unimplemented(&self) -> Self::Error {
            russh_sftp::protocol::StatusCode::OpUnsupported
        }

        async fn stat(
            &mut self,
            id: u32,
            _path: russh_sftp::protocol::SftpString,
        ) -> Result<russh_sftp::protocol::Attrs, Self::Error> {
            Ok(russh_sftp::protocol::Attrs {
                id,
                attrs: russh_sftp::protocol::FileAttributes {
                    size: Some(3),
                    permissions: Some(0o100644),
                    ..Default::default()
                },
            })
        }

        async fn lstat(
            &mut self,
            id: u32,
            _path: russh_sftp::protocol::SftpString,
        ) -> Result<russh_sftp::protocol::Attrs, Self::Error> {
            let permissions = match self.0 {
                LstatAnswer::Refused => {
                    return Err(russh_sftp::protocol::StatusCode::PermissionDenied)
                }
                LstatAnswer::Missing => return Err(russh_sftp::protocol::StatusCode::NoSuchFile),
                LstatAnswer::Typeless => Some(0o644),
                LstatAnswer::Regular => Some(0o100644),
                LstatAnswer::Symlink => Some(0o120777),
                LstatAnswer::Directory => Some(0o040755),
                LstatAnswer::Fifo => Some(0o010644),
            };
            Ok(russh_sftp::protocol::Attrs {
                id,
                attrs: russh_sftp::protocol::FileAttributes {
                    size: Some(3),
                    permissions,
                    ..Default::default()
                },
            })
        }

        async fn readlink(
            &mut self,
            id: u32,
            _path: russh_sftp::protocol::SftpString,
        ) -> Result<russh_sftp::protocol::Name, Self::Error> {
            Ok(russh_sftp::protocol::Name {
                id,
                files: vec![russh_sftp::protocol::File::dummy("/elsewhere")],
            })
        }
    }

    /// An SFTP server whose root holds one link, `/link`, dated
    /// [`LINK_MTIME`]. STAT answers `target`, the file it leads to, or, with
    /// `None`, that there is none.
    struct DatedLinkServer {
        target: Option<russh_sftp::protocol::FileAttributes>,
        listed: bool,
    }

    const LINK_MTIME: u32 = 1_759_900_000;

    impl DatedLinkServer {
        fn link() -> russh_sftp::protocol::FileAttributes {
            russh_sftp::protocol::FileAttributes {
                size: Some(6),
                permissions: Some(0o120777),
                atime: Some(LINK_MTIME),
                mtime: Some(LINK_MTIME),
                ..Default::default()
            }
        }
    }

    impl russh_sftp::server::Handler for DatedLinkServer {
        type Error = russh_sftp::protocol::StatusCode;

        fn unimplemented(&self) -> Self::Error {
            russh_sftp::protocol::StatusCode::OpUnsupported
        }

        async fn opendir(
            &mut self,
            id: u32,
            path: russh_sftp::protocol::SftpString,
        ) -> Result<russh_sftp::protocol::Handle, Self::Error> {
            self.listed = false;
            Ok(russh_sftp::protocol::Handle {
                id,
                handle: path.into(),
            })
        }

        async fn readdir(
            &mut self,
            id: u32,
            _handle: russh_sftp::protocol::SftpHandle,
        ) -> Result<russh_sftp::protocol::Name, Self::Error> {
            if std::mem::replace(&mut self.listed, true) {
                return Err(russh_sftp::protocol::StatusCode::Eof);
            }
            Ok(russh_sftp::protocol::Name {
                id,
                files: vec![russh_sftp::protocol::File::new("link", Self::link())],
            })
        }

        async fn close(
            &mut self,
            id: u32,
            _handle: russh_sftp::protocol::SftpHandle,
        ) -> Result<russh_sftp::protocol::Status, Self::Error> {
            Ok(GoingAwayServer::ok(id))
        }

        async fn stat(
            &mut self,
            id: u32,
            _path: russh_sftp::protocol::SftpString,
        ) -> Result<russh_sftp::protocol::Attrs, Self::Error> {
            let attrs = self
                .target
                .clone()
                .ok_or(russh_sftp::protocol::StatusCode::NoSuchFile)?;
            Ok(russh_sftp::protocol::Attrs { id, attrs })
        }

        async fn lstat(
            &mut self,
            id: u32,
            _path: russh_sftp::protocol::SftpString,
        ) -> Result<russh_sftp::protocol::Attrs, Self::Error> {
            Ok(russh_sftp::protocol::Attrs {
                id,
                attrs: Self::link(),
            })
        }

        async fn readlink(
            &mut self,
            id: u32,
            _path: russh_sftp::protocol::SftpString,
        ) -> Result<russh_sftp::protocol::Name, Self::Error> {
            Ok(russh_sftp::protocol::Name {
                id,
                files: vec![russh_sftp::protocol::File::dummy("target")],
            })
        }
    }

    /// The same path has the same size and date in a listing and in `stat`,
    /// a link to a file included: AeroCloud records the listing's date and
    /// asks `stat` later, and with the link's own date in the first it sent
    /// files nobody had changed back to the server. A target the server gives
    /// no date for has none in either; only a link that leads nowhere lists
    /// with its own.
    #[tokio::test]
    async fn a_link_to_a_file_has_one_size_and_date_in_list_and_stat() {
        const TARGET_MTIME: u32 = 1_759_400_000;
        let file = |mtime: Option<u32>| russh_sftp::protocol::FileAttributes {
            size: Some(12_345),
            permissions: Some(0o100644),
            atime: mtime,
            mtime,
            ..Default::default()
        };
        let date = |mtime: u32| {
            SftpProvider::metadata_to_entry(String::new(), String::new(), &file(Some(mtime)))
                .modified
        };
        for (target, size, modified) in [
            (Some(file(Some(TARGET_MTIME))), 12_345, date(TARGET_MTIME)),
            (Some(file(None)), 12_345, None),
            (None, 6, date(LINK_MTIME)),
        ] {
            let leads_somewhere = target.is_some();
            let (client, server) = tokio::io::duplex(1 << 16);
            russh_sftp::server::run(
                server,
                DatedLinkServer {
                    target,
                    listed: false,
                },
            )
            .await;
            let mut provider = provider_without_a_session();
            provider.sftp = Some(SftpChannel::open(client).await.expect("sftp init"));
            let listed = provider.list("/").await.expect("list");
            assert_eq!(listed.len(), 1);
            assert!(listed[0].is_symlink && !listed[0].is_dir);
            assert_eq!(
                (listed[0].size, listed[0].modified.clone()),
                (size, modified)
            );
            if leads_somewhere {
                let read = provider.stat("/link").await.expect("stat");
                assert_eq!(
                    (listed[0].size, &listed[0].modified),
                    (read.size, &read.modified)
                );
            }
        }
    }

    /// T2: a backup receipt is a regular file only when LSTAT says so. A
    /// refused or type-less LSTAT leaves the entry's own type unknown (the
    /// name may be a link STAT followed), and the receipt is refused; a link
    /// is refused; a confirmed regular file is accepted. A LSTAT type that
    /// contradicts STAT's regular file (a directory, a FIFO) is refused too
    /// (U1). Through the production `stat` and `provider_receipt_is_file`.
    #[tokio::test]
    async fn a_receipt_needs_lstat_to_confirm_a_regular_file() {
        for (answer, accepted) in [
            (LstatAnswer::Refused, false),
            (LstatAnswer::Typeless, false),
            (LstatAnswer::Symlink, false),
            (LstatAnswer::Directory, false),
            (LstatAnswer::Fifo, false),
            (LstatAnswer::Regular, true),
        ] {
            let (client, server) = tokio::io::duplex(1 << 16);
            russh_sftp::server::run(server, LinkStatServer(answer)).await;
            let mut provider = provider_without_a_session();
            provider.sftp = Some(SftpChannel::open(client).await.expect("sftp init"));
            let receipt =
                crate::sync_backup::provider_receipt_is_file(&mut provider, "/backup/a.txt")
                    .await
                    .unwrap();
            assert_eq!(receipt, accepted, "{answer:?}");
        }
    }

    /// Rsync puts a new file in the place of a link, and into a folder of that
    /// name, so an upload goes by delta only where LSTAT says there is a regular
    /// file, or nothing yet. Over a folder or a pipe no upload goes at all. A
    /// file delta refuses for its size costs no LSTAT. What the server refuses
    /// after data was sent is an error.
    #[tokio::test]
    async fn what_is_at_the_destination_decides_how_an_upload_goes() {
        use crate::delta_sync_rsync::{try_delta_upload_with_batch, DeltaStop, DeltaSyncResult};
        use crate::rsync_over_ssh::{RsyncError, RsyncStats, DEFAULT_MIN_FILE_SIZE};

        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Verdict {
            Ordinary,
            Error,
        }
        use Verdict::*;
        let verdict_of = |result: &DeltaSyncResult, label: &str| {
            assert!(!result.used_delta && result.stats.is_none(), "{label}");
            match (&result.fallback_reason, &result.hard_error) {
                (Some(_), None) => Ordinary,
                (None, Some(_)) => Error,
                _ => panic!("{label}: {result:?}"),
            }
        };

        const DENIED: &str = "remote rsync exited with code 23: Permission denied (13)";
        struct Refuses {
            sent: Option<bool>,
            uploads: usize,
        }
        #[async_trait::async_trait]
        impl crate::delta_transport::DeltaBatch for Refuses {
            async fn upload(&mut self, _: &Path, _: &str) -> Result<RsyncStats, RsyncError> {
                self.uploads += 1;
                Err(match self.sent {
                    Some(sent) => RsyncError::RemoteEnded {
                        message: DENIED.to_string(),
                        sent,
                    },
                    None => RsyncError::RemoteNotAvailable,
                })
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
        async fn upload_over(
            answer: LstatAnswer,
            local: &Path,
            sent: Option<bool>,
        ) -> (usize, DeltaSyncResult) {
            let (client, server) = tokio::io::duplex(1 << 16);
            russh_sftp::server::run(server, LinkStatServer(answer)).await;
            let mut provider = provider_without_a_session();
            provider.sftp = Some(SftpChannel::open(client).await.expect("sftp init"));
            let mut batch = Refuses { sent, uploads: 0 };
            let result = try_delta_upload_with_batch(
                &mut provider,
                &mut batch,
                local,
                "/dest.bin",
                DeltaStop::OnDrop,
            )
            .await;
            (batch.uploads, result)
        }

        let dir = tempfile::tempdir().unwrap();
        let big = std::path::PathBuf::from(local_file(&dir, DEFAULT_MIN_FILE_SIZE as usize));
        let small = dir.path().join("small.bin");
        std::fs::write(&small, b"small").unwrap();
        for (answer, tried, verdict) in [
            (LstatAnswer::Symlink, 0, Ordinary),
            (LstatAnswer::Refused, 0, Ordinary),
            (LstatAnswer::Typeless, 0, Ordinary),
            (LstatAnswer::Directory, 0, Error),
            (LstatAnswer::Fifo, 0, Error),
            (LstatAnswer::Regular, 1, Ordinary),
            (LstatAnswer::Missing, 1, Ordinary),
        ] {
            let label = format!("{answer:?}");
            let (uploads, result) = upload_over(answer, &big, None).await;
            assert_eq!(
                (uploads, verdict_of(&result, &label)),
                (tried, verdict),
                "{label}"
            );
            let (uploads, result) = upload_over(answer, &small, None).await;
            assert_eq!(
                (uploads, verdict_of(&result, &label)),
                (1, Ordinary),
                "{label}, small"
            );
        }

        for (sent, verdict) in [(false, Ordinary), (true, Error)] {
            let label = format!("sent {sent}");
            let (uploads, result) = upload_over(LstatAnswer::Regular, &big, Some(sent)).await;
            assert_eq!(
                (uploads, verdict_of(&result, &label)),
                (1, verdict),
                "{label}"
            );
            let words = result.fallback_reason.or(result.hard_error).unwrap();
            assert!(words.contains(DENIED), "{label}: {words}");
            assert_eq!(result.delta_refused, verdict == Error, "{label}");
        }
    }

    /// The login folder of a native session need not be the folder of the SFTP
    /// session, so one absolute path goes to both: what LSTAT looks at is what
    /// rsync writes. Downloads read the file the ordinary download would.
    #[tokio::test]
    async fn delta_and_sftp_mean_the_same_file() {
        use crate::delta_sync_rsync::{
            delta_path, try_delta_download_with_batch, try_delta_upload_with_batch,
            ClassicFallbackStage, DeltaStop,
        };
        use crate::delta_transport::{BoundMetadata, ClassicFallbackMetadata};
        use crate::rsync_over_ssh::{RsyncError, RsyncStats, DEFAULT_MIN_FILE_SIZE};
        use russh_sftp::protocol::{Attrs, FileAttributes, SftpString, StatusCode};

        type Paths = Arc<std::sync::Mutex<Vec<String>>>;

        /// Holds one link, at `/home/u/link.bin`.
        struct OneLink(Paths);
        impl russh_sftp::server::Handler for OneLink {
            type Error = StatusCode;
            fn unimplemented(&self) -> Self::Error {
                StatusCode::OpUnsupported
            }
            async fn lstat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
                let path = path.to_string();
                let found = path == "/home/u/link.bin";
                self.0.lock().unwrap().push(path);
                if !found {
                    return Err(StatusCode::NoSuchFile);
                }
                let attrs = FileAttributes {
                    size: Some(3),
                    permissions: Some(0o120777),
                    ..Default::default()
                };
                Ok(Attrs { id, attrs })
            }
        }
        #[derive(Debug)]
        struct Binds(Paths);
        #[async_trait::async_trait]
        impl ClassicFallbackMetadata for Binds {
            fn kept(&self) -> &'static str {
                "attributes"
            }
            fn can_bind(&self) -> bool {
                true
            }
            fn fail_on_metadata_loss(&self) -> bool {
                true
            }
            async fn bind(&self, remote: &str, _: &Path) -> Result<BoundMetadata, RsyncError> {
                self.0.lock().unwrap().push(remote.to_string());
                Ok(BoundMetadata::default())
            }
        }
        struct Writes(Paths);
        #[async_trait::async_trait]
        impl crate::delta_transport::DeltaBatch for Writes {
            async fn upload(&mut self, _: &Path, remote: &str) -> Result<RsyncStats, RsyncError> {
                self.0.lock().unwrap().push(remote.to_string());
                Ok(RsyncStats::default())
            }
            async fn download(&mut self, remote: &str, _: &Path) -> Result<RsyncStats, RsyncError> {
                self.0.lock().unwrap().push(remote.to_string());
                Ok(RsyncStats::default())
            }
            fn cancel(&self) {}
            async fn finalize(
                self: Box<Self>,
            ) -> Result<crate::delta_transport::BatchStats, RsyncError> {
                Err(RsyncError::RemoteNotAvailable)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let local = std::path::PathBuf::from(local_file(&dir, DEFAULT_MIN_FILE_SIZE as usize));
        for (folder, name, full) in [
            ("/home/u", "link.bin", "/home/u/link.bin"),
            ("/", "~/link.bin", "/home/u/link.bin"),
            ("/", "link.bin", "/link.bin"),
            ("/srv", "new.bin", "/srv/new.bin"),
            ("/srv", "-x.bin", "/srv/-x.bin"),
            ("/srv", "/abs/new.bin", "/abs/new.bin"),
        ] {
            let label = format!("{name} in {folder}");
            let looked_at = Paths::default();
            let (client, server) = tokio::io::duplex(1 << 16);
            russh_sftp::server::run(server, OneLink(looked_at.clone())).await;
            let mut provider = provider_without_a_session();
            provider.sftp = Some(SftpChannel::open(client).await.expect("sftp init"));
            provider.current_dir = folder.to_string();
            provider.home_dir = "/home/u".to_string();
            assert_eq!(delta_path(&mut provider, name), full, "{label}");

            let mut batch = Writes(Paths::default());
            let stop = DeltaStop::OnDrop;
            let sent =
                try_delta_upload_with_batch(&mut provider, &mut batch, &local, name, stop).await;
            assert_eq!(*looked_at.lock().unwrap(), [full], "{label}");
            let written = std::mem::take(&mut *batch.0.lock().unwrap());
            if full == "/home/u/link.bin" {
                assert!(
                    !sent.used_delta && written.is_empty(),
                    "{label}: {written:?}"
                );
            } else {
                assert!(sent.used_delta, "{label}");
                assert_eq!(written, [full], "{label}");
            }

            let target = dir.path().join("down.bin");
            try_delta_download_with_batch(&mut provider, &mut batch, &target, name, stop).await;
            assert_eq!(*batch.0.lock().unwrap(), [full], "{label}, download");

            // What an ordinary download owes is read from the same file.
            let bound = Paths::default();
            let owed: Arc<dyn ClassicFallbackMetadata> = Arc::new(Binds(bound.clone()));
            let stage = ClassicFallbackStage::open_owed(&owed, &target)
                .await
                .expect("a stage");
            std::fs::write(stage.path(), b"read").unwrap();
            crate::sync::commit_sync_stage(&mut provider, stage, name)
                .await
                .expect("published");
            assert_eq!(*bound.lock().unwrap(), [full], "{label}, metadata");
        }
    }

    /// A provider whose SFTP session runs over the transport of a
    /// [`GoingAwayServer`].
    async fn provider_on_a_server_that_goes_away(at: GoAwayAt, source: Vec<u8>) -> SftpProvider {
        provider_on_a_timed_server_that_goes_away(at, source)
            .await
            .0
    }

    /// [`provider_on_a_server_that_goes_away`], and the moment its transport
    /// ended, once it has.
    async fn provider_on_a_timed_server_that_goes_away(
        at: GoAwayAt,
        source: Vec<u8>,
    ) -> (SftpProvider, Arc<std::sync::OnceLock<std::time::Instant>>) {
        let (client, proxy_client_side) = tokio::io::duplex(1 << 20);
        let (proxy_server_side, server) = tokio::io::duplex(1 << 20);
        let cut = Arc::new(tokio::sync::Notify::new());
        russh_sftp::server::run(
            server,
            GoingAwayServer {
                at,
                writes: 0,
                reads: 0,
                stats: 0,
                opendirs: 0,
                listed: Default::default(),
                source: Arc::new(source),
                cut: cut.clone(),
            },
        )
        .await;
        let ended_at = Arc::new(std::sync::OnceLock::new());
        let transport_ended_at = ended_at.clone();
        tokio::spawn(async move {
            let (mut a, mut b) = (proxy_client_side, proxy_server_side);
            tokio::select! {
                _ = tokio::io::copy_bidirectional(&mut a, &mut b) => {}
                _ = cut.notified() => {}
            }
            // Both ends drop here: the client reads end of stream.
            drop((a, b));
            let _ = transport_ended_at.set(std::time::Instant::now());
        });
        let mut provider = provider_without_a_session();
        provider.sftp = Some(SftpChannel::open(client).await.expect("sftp init"));
        (provider, ended_at)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_download_keeps_the_time_it_read_for_a_caller_that_saw_a_refusal() {
        let bytes = pattern(400);
        let mut server = ReadCappingServer::new(&bytes, 100, false);
        server.mtime = Some(1_700_000_000);
        let mut provider = server.serve().await;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("target");
        provider
            .download("/down.bin", out.to_str().unwrap(), None)
            .await
            .unwrap();
        assert_eq!(provider.take_download_time(false), None, "a plain download");
        assert_eq!(
            provider.take_download_time(true).as_deref(),
            Some("2023-11-14 22:13:20Z")
        );
    }

    /// After a refusal the path may name another object by now: the time is the
    /// open handle's, and that handle is opened after the size read, even when a
    /// small hint had already opened one.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_download_after_a_refusal_takes_the_time_of_its_handle() {
        let bytes = pattern(400);
        for size_hint in [None, Some(400)] {
            let mut server = ReadCappingServer::new(&bytes, 100, false);
            server.mtime = Some(1_600_000_000);
            server.handle_mtime = Some(1_700_000_000);
            let mut provider = server.serve().await;
            let dir = tempfile::tempdir().unwrap();
            let out = dir.path().join("target");
            provider.expect_moved_source();
            provider
                .download_with_size_hint("/down.bin", out.to_str().unwrap(), size_hint, None)
                .await
                .unwrap();
            assert_eq!(std::fs::read(&out).unwrap(), bytes);
            assert_eq!(
                provider.take_download_time(false).as_deref(),
                Some("2023-11-14 22:13:20Z")
            );
        }
    }

    #[tokio::test]
    async fn a_replacement_between_the_stat_and_the_open_is_read_at_its_own_size() {
        let bytes = pattern(400);
        // Longer than the STAT found: cut to the old length without the handle's
        // size. Shorter: read to its end, with the time of its handle.
        for (stat_size, size_hint) in [(100, None), (100, Some(100)), (900, None), (900, Some(900))]
        {
            let mut server = ReadCappingServer::new(&bytes, 100, false);
            server.stat_size = Some(stat_size);
            server.mtime = Some(1_600_000_000);
            server.handle_mtime = Some(1_700_000_000);
            let mut provider = server.serve().await;
            let dir = tempfile::tempdir().unwrap();
            let out = dir.path().join("target");
            provider
                .download_with_size_hint("/down.bin", out.to_str().unwrap(), size_hint, None)
                .await
                .unwrap();
            assert_eq!(std::fs::read(&out).unwrap(), bytes);
            assert_eq!(
                provider.take_download_time(true).as_deref(),
                Some("2023-11-14 22:13:20Z")
            );
        }
    }

    #[tokio::test]
    async fn a_handle_with_another_time_and_no_size_is_read_to_its_end() {
        let bytes = pattern(400);
        let mut server = ReadCappingServer::new(&bytes, 100, false);
        server.stat_size = Some(100);
        server.mtime = Some(1_600_000_000);
        server.handle_mtime = Some(1_700_000_000);
        server.handle_without_size = true;
        let mut provider = server.serve().await;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("target");
        provider
            .download("/down.bin", out.to_str().unwrap(), None)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), bytes);
    }

    #[tokio::test]
    async fn a_refused_sftp_parallel_plan_reports_a_safe_terminal_notice() {
        // The process-wide warning queue is one for every test of the run.
        let _warning_queue = crate::providers::WARNING_QUEUE_TEST_LOCK.lock().await;
        let provider =
            provider_on_a_server_that_goes_away(GoAwayAt::Write(usize::MAX), vec![7u8; 3]).await;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("private-target");
        let _ = super::super::take_warnings();
        assert!(!provider
            .parallel_download_if_unchanged(
                "/private-source",
                "/private-source",
                out.to_str().unwrap(),
                4,
                None,
            )
            .await
            .unwrap());
        assert_eq!(super::super::take_warnings(), vec![
            "parallel download unavailable: SFTP: the source size no longer matches the parallel plan; using a single stream"
        ]);
        assert!(!out.exists());
    }

    /// A provider for a test to give an SFTP session over an in-memory
    /// transport: it never dials.
    fn provider_without_a_session() -> SftpProvider {
        SftpProvider::new(SftpConfig {
            host: "example.com".to_string(),
            port: 22,
            username: "testuser".to_string(),
            password: None,
            private_key_path: None,
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            trust_unknown_hosts: false,
        })
    }

    /// Longer than any of these transfers takes against the in-memory server,
    /// so running into it means the transfer hung.
    const GONE_SERVER_BOUND: std::time::Duration = std::time::Duration::from_secs(15);

    fn local_file(dir: &tempfile::TempDir, len: usize) -> String {
        let path = dir.path().join("local.bin");
        std::fs::write(&path, vec![7u8; len]).expect("local file");
        path.to_string_lossy().into_owned()
    }

    /// An upload whose server goes away while writes are in flight must fail,
    /// not wait forever: russh-sftp 2.4 never completes the acknowledgement of
    /// a pipelined WRITE once the transport is gone, and the upload waits on
    /// the oldest one before it sends more (live: `docker restart` of the
    /// server during `put -r`, killed by the timeout).
    #[tokio::test]
    async fn an_upload_fails_when_the_server_goes_away_mid_transfer() {
        let mut provider =
            provider_on_a_server_that_goes_away(GoAwayAt::Write(3), Vec::new()).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let local = local_file(&dir, 8 * 1024 * 1024);
        let outcome =
            tokio::time::timeout(GONE_SERVER_BOUND, provider.upload(&local, "/big.bin", None))
                .await
                .expect("the upload hung after the server went away");
        let err = outcome.expect_err("an upload cut in the middle cannot succeed");
        assert!(err.is_connection_lost(), "{err:?}");
        assert!(!provider.is_connected(), "the session is gone, and says so");
    }

    /// The same when every WRITE of the file is already sent and the upload
    /// is waiting for them in the close that ends it.
    #[tokio::test]
    async fn an_upload_fails_when_the_server_goes_away_before_the_close() {
        let mut provider =
            provider_on_a_server_that_goes_away(GoAwayAt::Write(2), Vec::new()).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let local = local_file(&dir, 300 * 1024);
        let outcome = tokio::time::timeout(
            GONE_SERVER_BOUND,
            provider.upload(&local, "/small.bin", None),
        )
        .await
        .expect("the close hung after the server went away");
        let err = outcome.expect_err("an upload cut before its close cannot succeed");
        assert!(err.is_connection_lost(), "{err:?}");
    }

    /// A resumed upload writes through the same pipeline.
    #[tokio::test]
    async fn a_resumed_upload_fails_when_the_server_goes_away_mid_transfer() {
        let mut provider =
            provider_on_a_server_that_goes_away(GoAwayAt::Write(3), vec![7u8; 1024 * 1024]).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let local = local_file(&dir, 8 * 1024 * 1024);
        let outcome = tokio::time::timeout(
            GONE_SERVER_BOUND,
            provider.resume_upload(&local, "/big.bin", 1024 * 1024, None),
        )
        .await
        .expect("the resumed upload hung after the server went away");
        let err = outcome.expect_err("a resumed upload cut in the middle cannot succeed");
        assert!(err.is_connection_lost(), "{err:?}");
    }

    /// A range whose connection the server refused is asked again (see
    /// `range_worker_refused`); a refused key is not.
    #[test]
    fn a_refused_range_connection_is_retried_and_a_refused_key_is_not() {
        let refused = range_worker_refused(ProviderError::ConnectionFailed(
            "ssh: Disconnected".to_string(),
        ));
        assert!(refused.is_recoverable(), "{refused:?}");
        let key = range_worker_refused(ProviderError::AuthenticationFailed(
            "key rejected".to_string(),
        ));
        assert!(!key.is_recoverable(), "{key:?}");
    }

    /// Read-ahead readers report their cause, not the cancellation it caused
    /// in the others: a lost connection used to surface as "Transfer
    /// cancelled by user" whenever a cancelled reader came first.
    #[test]
    fn read_ahead_readers_report_the_cause_not_the_cancellations() {
        let cancelled = || {
            Err(ProviderError::TransferFailed(
                "Transfer cancelled by user".to_string(),
            ))
        };
        let lost = || Err(ProviderError::ConnectionLost("session closed".to_string()));
        let picked = first_reader_cause(vec![cancelled(), Ok(()), lost(), cancelled()]);
        assert!(
            matches!(picked, Err(ProviderError::ConnectionLost(_))),
            "{picked:?}"
        );
        let picked = first_reader_cause(vec![cancelled(), cancelled()]);
        assert!(
            picked
                .as_ref()
                .is_err_and(|e| e.to_string().contains("cancelled")),
            "a cancellation alone is still reported: {picked:?}"
        );
        assert!(first_reader_cause(vec![Ok(()), Ok(())]).is_ok());
    }

    /// A server whose SSH connection still answers while its SFTP server
    /// stopped acknowledging writes: the transport never ends, and the upload
    /// gives the session up after `SFTP_WRITE_ACK_BOUND` instead of waiting
    /// forever.
    #[tokio::test(start_paused = true)]
    async fn an_upload_gives_up_on_a_server_that_stops_acknowledging() {
        let mut provider =
            provider_on_a_server_that_goes_away(GoAwayAt::Stall(3), Vec::new()).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let local = local_file(&dir, 8 * 1024 * 1024);
        let started = tokio::time::Instant::now();
        let outcome = tokio::time::timeout(
            SFTP_WRITE_ACK_BOUND * 2,
            provider.upload(&local, "/big.bin", None),
        )
        .await
        .expect("the upload waited past its bound");
        let err = outcome.expect_err("a stalled upload cannot succeed");
        assert!(err.is_connection_lost(), "{err:?}");
        assert!(started.elapsed() >= SFTP_WRITE_ACK_BOUND);
        assert!(!provider.is_connected(), "a stalled session is not reused");
    }

    /// A download's reads time out on their own after russh-sftp's 10 s, but
    /// once the transport is gone there is nothing to wait for: it fails at
    /// once, as a lost connection the command layer can retry.
    #[tokio::test]
    async fn a_download_fails_at_once_when_the_server_goes_away_mid_transfer() {
        let mut provider =
            provider_on_a_server_that_goes_away(GoAwayAt::Read(3), vec![7u8; 8 * 1024 * 1024])
                .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("down.bin");
        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(
            GONE_SERVER_BOUND,
            provider.download("/big.bin", &local.to_string_lossy(), None),
        )
        .await
        .expect("the download hung after the server went away");
        let err = outcome.expect_err("a download cut in the middle cannot succeed");
        assert!(err.is_connection_lost(), "{err:?}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "took {:?}: it waited for replies that could no longer come",
            started.elapsed()
        );
    }

    /// The other reads of a session race the end of its transport too: the
    /// serial download (a file of one buffer), `download_to_bytes`,
    /// `download_to_bytes_capped` and `read_range` each fail at once as a lost
    /// connection, where they waited out russh-sftp's 10 s.
    #[tokio::test]
    async fn the_other_reads_fail_at_once_when_the_server_goes_away() {
        let source = vec![7u8; 200 * 1024];
        for path in ["download", "to_bytes", "capped", "range"] {
            let mut provider =
                provider_on_a_server_that_goes_away(GoAwayAt::Read(1), source.clone()).await;
            let dir = tempfile::tempdir().expect("tempdir");
            let local = dir.path().join("down.bin").to_string_lossy().into_owned();
            let started = std::time::Instant::now();
            let outcome = tokio::time::timeout(GONE_SERVER_BOUND, async {
                match path {
                    "download" => provider.download("/small.bin", &local, None).await,
                    "to_bytes" => provider.download_to_bytes("/small.bin").await.map(|_| ()),
                    "capped" => provider
                        .download_to_bytes_capped("/small.bin", 1 << 20)
                        .await
                        .map(|_| ()),
                    _ => provider
                        .read_range("/small.bin", 0, 100 * 1024)
                        .await
                        .map(|_| ()),
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{path}: hung after the server went away"));
            let err = outcome.expect_err(path);
            assert!(err.is_connection_lost(), "{path}: {err:?}");
            assert!(
                started.elapsed() < std::time::Duration::from_secs(5),
                "{path}: took {:?}",
                started.elapsed()
            );
        }
    }

    /// russh-sftp's own request timeout ("Timeout") is a timeout, not a lost
    /// connection: a slow but live server answers late and the session is
    /// still good. A server message that only contains the word (a path) keeps
    /// its own class, and a closed session stays a lost connection.
    #[test]
    fn only_russh_sftps_own_timeout_is_a_timeout() {
        assert!(matches!(
            classify_russh_err("Timeout", ProviderError::NotFound),
            ProviderError::Timeout
        ));
        assert!(matches!(
            classify_russh_err("No such file: open /x/timeout.log", ProviderError::NotFound),
            ProviderError::NotFound(_)
        ));
        assert!(
            classify_russh_err(SFTP_TRANSPORT_ENDED, ProviderError::NotFound).is_connection_lost()
        );
    }

    /// russh-sftp's own "sender dropped" (a request whose session ended) is a
    /// lost connection, also when it reaches us inside an `io::Error` from a
    /// file handle, or wrapped back into an SFTP error by a whole-file read
    /// (`I/O: sender dropped`). A server status whose text only contains the
    /// phrase (a path) is the server's answer and keeps its own class: a stat
    /// refusal on `/sender dropped` must not reconnect.
    #[test]
    fn only_russh_sftps_own_sender_drop_is_a_lost_connection() {
        use russh_sftp::client::error::Error as SftpError;
        let dropped = || SftpError::UnexpectedBehavior(SFTP_REPLY_SENDER_DROPPED.into());
        assert!(classify_russh_err(dropped(), ProviderError::NotFound).is_connection_lost());
        assert!(
            classify_russh_err(std::io::Error::from(dropped()), ProviderError::NotFound)
                .is_connection_lost()
        );
        let wrapped = SftpError::from(std::io::Error::from(dropped()));
        assert_eq!(wrapped.to_string(), "I/O: sender dropped");
        assert!(classify_russh_err(wrapped, ProviderError::NotFound).is_connection_lost());
        let refusal = SftpError::Status(russh_sftp::protocol::Status {
            id: 7,
            status_code: russh_sftp::protocol::StatusCode::Failure,
            error_message: "cannot stat /sender dropped".into(),
            language_tag: "en".into(),
        });
        assert!(matches!(
            classify_sftp_status_err(refusal, "Failed to stat"),
            ProviderError::ServerError(_)
        ));
        assert!(matches!(
            classify_russh_err(
                "No such file: open /x/sender dropped",
                ProviderError::NotFound
            ),
            ProviderError::NotFound(_)
        ));
    }

    /// A listing in flight when the server goes away ends as a lost
    /// connection as soon as the transport ends (the request is raced with
    /// it), which the command layer retries. It waited out russh-sftp's 10 s
    /// and was reported as "not found" (exit 2).
    #[tokio::test(start_paused = true)]
    async fn a_listing_cut_by_the_server_going_away_is_a_lost_connection() {
        let mut provider = provider_on_a_server_that_goes_away(GoAwayAt::OpenDir, Vec::new()).await;
        let err = tokio::time::timeout(GONE_SERVER_BOUND * 4, provider.list("/"))
            .await
            .expect("the listing hung")
            .expect_err("a listing cut in the middle cannot succeed");
        assert!(err.is_connection_lost(), "{err:?}");
    }

    /// An upload whose size check meets a server that has gone away is a lost
    /// connection at once, where it kept asking for its 3 s and then reported
    /// a verification failure.
    #[tokio::test]
    async fn an_upload_verified_against_a_gone_server_is_a_lost_connection() {
        let (mut provider, gone_at) =
            provider_on_a_timed_server_that_goes_away(GoAwayAt::Stat(1), Vec::new()).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let local = local_file(&dir, 100 * 1024);
        let outcome = tokio::time::timeout(
            GONE_SERVER_BOUND,
            provider.upload(&local, "/small.bin", None),
        )
        .await
        .expect("the verification hung");
        let err = outcome.expect_err("an upload that cannot be verified cannot succeed");
        assert!(err.is_connection_lost(), "{err:?}");
        // Timed from the moment the transport ended, while the size check
        // waits on its first question (the upload's only STAT), so the upload
        // before it does not count. Asking on would cost nearly the whole
        // window; half of it leaves a busy runner the other half.
        let answered_in = gone_at
            .get()
            .expect("the server went away at the size check")
            .elapsed();
        assert!(
            answered_in < UPLOAD_VERIFY_WINDOW / 2,
            "took {answered_in:?} after the server went away: it kept asking for the verify window"
        );
    }

    /// A resume whose look at the remote fails reports it. The failure was
    /// read as "nothing there", and the resume became a full upload that
    /// truncated the remote file.
    #[tokio::test]
    async fn a_resume_that_cannot_see_the_remote_is_not_run_as_a_full_upload() {
        let mut provider =
            provider_on_a_server_that_goes_away(GoAwayAt::StatRefused, Vec::new()).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let local = local_file(&dir, 64 * 1024);
        let outcome = tokio::time::timeout(
            GONE_SERVER_BOUND,
            provider.resume_upload(&local, "/big.bin", 1024, None),
        )
        .await
        .expect("the resume hung");
        let err = outcome.expect_err("a resume that cannot see the remote cannot go on");
        assert!(
            err.to_string().contains("stat remote for resume"),
            "reported, not uploaded over: {err:?}"
        );
    }

    /// The write bound holds per acknowledgement, not per buffer: an upload
    /// with the largest buffer `--buffer-size` allows (16 MiB) to a server
    /// that takes 6 s over each write goes through, each WRITE acknowledged in
    /// time. The 16 MiB handed to russh-sftp in one write would wait for about
    /// 56 acknowledgements and give up at 300 s.
    #[tokio::test(start_paused = true)]
    async fn a_large_buffer_to_a_slow_server_stays_inside_the_ack_bound() {
        let size = 16 * 1024 * 1024;
        let mut provider = provider_on_a_server_that_goes_away(
            GoAwayAt::SlowWrites(std::time::Duration::from_secs(6)),
            vec![0u8; size],
        )
        .await;
        provider.set_chunk_sizes(Some(size as u64), None);
        let dir = tempfile::tempdir().expect("tempdir");
        let local = local_file(&dir, size);
        let uploaded = tokio::time::timeout(
            SFTP_WRITE_ACK_BOUND * 10,
            provider.upload(&local, "/big.bin", None),
        )
        .await
        .expect("the upload hung");
        uploaded.expect("every WRITE was acknowledged in time");
    }

    /// A WRITE queued behind the others in flight is not given up while
    /// acknowledgements keep coming. The server takes 100 s over each of its
    /// first 12 WRITEs (each wait well inside the 300 s bound per
    /// acknowledgement), then recovers: the ninth WRITE goes out when the
    /// first is acknowledged and is answered 800 s later, behind 8 others.
    /// russh-sftp 4 times every request from when it is sent, and the 600 s
    /// an upload's WRITEs were given failed this upload; 2.x put no timer on a
    /// WRITE and it went through.
    #[tokio::test(start_paused = true)]
    async fn a_write_queued_behind_slow_acknowledgements_is_not_timed_out() {
        let size = 6 * 1024 * 1024;
        let mut provider = provider_on_a_server_that_goes_away(
            GoAwayAt::SlowFirstWrites(12, std::time::Duration::from_secs(100)),
            vec![0u8; size],
        )
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let local = local_file(&dir, size);
        let uploaded = tokio::time::timeout(
            SFTP_WRITE_ACK_BOUND * 20,
            provider.upload(&local, "/big.bin", None),
        )
        .await
        .expect("the upload hung");
        uploaded.expect("acknowledgements kept coming, so no WRITE was given up");
    }

    /// OpenSSH's write length, as its sftp-server announces it through
    /// `limits@openssh.com`: 1 KiB under its 256 KiB packet.
    const OPENSSH_MAX_WRITE: usize = 256 * 1024 - 1024;

    /// An SFTP server that announces OpenSSH's limits and keeps the offset
    /// and length of every WRITE. The remote file starts `remote_len` bytes
    /// long, for a resume to append to.
    struct OpenSshShapedServer {
        writes: Arc<std::sync::Mutex<Vec<(u64, usize)>>>,
        remote_len: u64,
    }

    impl russh_sftp::server::Handler for OpenSshShapedServer {
        type Error = russh_sftp::protocol::StatusCode;

        fn unimplemented(&self) -> Self::Error {
            russh_sftp::protocol::StatusCode::OpUnsupported
        }

        async fn init(
            &mut self,
            _version: u32,
            _extensions: std::collections::HashMap<String, String>,
        ) -> Result<russh_sftp::protocol::Version, Self::Error> {
            let mut version = russh_sftp::protocol::Version::new();
            version
                .extensions
                .insert(russh_sftp::extensions::LIMITS.to_string(), "1".to_string());
            Ok(version)
        }

        async fn extended(
            &mut self,
            id: u32,
            request: String,
            _data: Vec<u8>,
        ) -> Result<russh_sftp::protocol::Packet, Self::Error> {
            if request != russh_sftp::extensions::LIMITS {
                return Err(self.unimplemented());
            }
            let limits = russh_sftp::extensions::LimitsExtension {
                max_packet_len: 256 * 1024,
                max_read_len: OPENSSH_MAX_WRITE as u64,
                max_write_len: OPENSSH_MAX_WRITE as u64,
                max_open_handles: 0,
            };
            let data = russh_sftp::ser::to_bytes(&limits)
                .map_err(|_| russh_sftp::protocol::StatusCode::Failure)?
                .to_vec();
            Ok(russh_sftp::protocol::Packet::ExtendedReply(
                russh_sftp::protocol::ExtendedReply { id, data },
            ))
        }

        async fn open(
            &mut self,
            id: u32,
            filename: russh_sftp::protocol::SftpString,
            _pflags: russh_sftp::protocol::OpenFlags,
            _attrs: russh_sftp::protocol::FileAttributes,
        ) -> Result<russh_sftp::protocol::Handle, Self::Error> {
            Ok(russh_sftp::protocol::Handle {
                id,
                handle: filename.into(),
            })
        }

        async fn close(
            &mut self,
            id: u32,
            _handle: russh_sftp::protocol::SftpHandle,
        ) -> Result<russh_sftp::protocol::Status, Self::Error> {
            Ok(GoingAwayServer::ok(id))
        }

        async fn write(
            &mut self,
            id: u32,
            _handle: russh_sftp::protocol::SftpHandle,
            offset: u64,
            data: Vec<u8>,
        ) -> Result<russh_sftp::protocol::Status, Self::Error> {
            self.writes
                .lock()
                .expect("write log")
                .push((offset, data.len()));
            self.remote_len = self.remote_len.max(offset + data.len() as u64);
            Ok(GoingAwayServer::ok(id))
        }

        async fn stat(
            &mut self,
            id: u32,
            _path: russh_sftp::protocol::SftpString,
        ) -> Result<russh_sftp::protocol::Attrs, Self::Error> {
            Ok(russh_sftp::protocol::Attrs {
                id,
                attrs: russh_sftp::protocol::FileAttributes {
                    size: Some(self.remote_len),
                    permissions: Some(0o100644),
                    ..Default::default()
                },
            })
        }

        async fn setstat(
            &mut self,
            id: u32,
            _path: russh_sftp::protocol::SftpString,
            _attrs: russh_sftp::protocol::FileAttributes,
        ) -> Result<russh_sftp::protocol::Status, Self::Error> {
            Ok(GoingAwayServer::ok(id))
        }
    }

    /// A provider whose SFTP session runs over the transport of an
    /// [`OpenSshShapedServer`], with the server's WRITE log.
    async fn provider_on_an_openssh_shaped_server(
        remote_len: u64,
    ) -> (SftpProvider, Arc<std::sync::Mutex<Vec<(u64, usize)>>>) {
        let (client, server) = tokio::io::duplex(1 << 20);
        let writes = Arc::new(std::sync::Mutex::new(Vec::new()));
        russh_sftp::server::run(
            server,
            OpenSshShapedServer {
                writes: Arc::clone(&writes),
                remote_len,
            },
        )
        .await;
        let mut provider = provider_without_a_session();
        provider.sftp = Some(SftpChannel::open(client).await.expect("sftp init"));
        (provider, writes)
    }

    struct MkdirFailureServer {
        mkdir_error: russh_sftp::protocol::StatusCode,
        stat_error: Option<russh_sftp::protocol::StatusCode>,
        permissions: u32,
        probes: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl russh_sftp::server::Handler for MkdirFailureServer {
        type Error = russh_sftp::protocol::StatusCode;
        fn unimplemented(&self) -> Self::Error {
            russh_sftp::protocol::StatusCode::OpUnsupported
        }
        async fn init(
            &mut self,
            _version: u32,
            _extensions: std::collections::HashMap<String, String>,
        ) -> Result<russh_sftp::protocol::Version, Self::Error> {
            Ok(russh_sftp::protocol::Version::new())
        }
        async fn mkdir(
            &mut self,
            _id: u32,
            _path: russh_sftp::protocol::SftpString,
            _attrs: russh_sftp::protocol::FileAttributes,
        ) -> Result<russh_sftp::protocol::Status, Self::Error> {
            Err(self.mkdir_error)
        }
        async fn stat(
            &mut self,
            id: u32,
            _path: russh_sftp::protocol::SftpString,
        ) -> Result<russh_sftp::protocol::Attrs, Self::Error> {
            self.probes
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Some(error) = self.stat_error {
                return Err(error);
            }
            Ok(russh_sftp::protocol::Attrs {
                id,
                attrs: russh_sftp::protocol::FileAttributes {
                    permissions: Some(self.permissions),
                    ..Default::default()
                },
            })
        }
    }

    #[tokio::test]
    async fn generic_mkdir_failure_is_already_exists_only_for_a_proven_directory() {
        use russh_sftp::protocol::StatusCode;
        for (mkdir_error, stat_error, permissions, directory) in [
            (StatusCode::Failure, None, 0o040755, true),
            (StatusCode::Failure, None, 0o100644, false),
            (StatusCode::Failure, None, 0, false),
            (StatusCode::Failure, Some(StatusCode::NoSuchFile), 0, false),
            (
                StatusCode::Failure,
                Some(StatusCode::PermissionDenied),
                0,
                false,
            ),
            (StatusCode::PermissionDenied, None, 0o040755, false),
        ] {
            let (client, server) = tokio::io::duplex(1 << 20);
            let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            russh_sftp::server::run(
                server,
                MkdirFailureServer {
                    mkdir_error,
                    stat_error,
                    permissions,
                    probes: probes.clone(),
                },
            )
            .await;
            let mut provider = provider_without_a_session();
            provider.sftp = Some(SftpChannel::open(client).await.unwrap());
            let error = provider
                .mkdir("/existing")
                .await
                .expect_err("mkdir is refused on this server");
            assert_eq!(
                matches!(error, ProviderError::AlreadyExists(_)),
                directory,
                "{error:?}"
            );
            assert_eq!(
                probes.load(std::sync::atomic::Ordering::Relaxed),
                usize::from(mkdir_error == StatusCode::Failure)
            );
            if !directory {
                if mkdir_error == StatusCode::PermissionDenied {
                    assert!(matches!(error, ProviderError::PermissionDenied(_)));
                } else {
                    assert!(
                        matches!(error, ProviderError::ServerError(_)),
                        "keep the original mkdir failure, not the probe's error"
                    );
                }
            }
        }
    }

    /// An SFTP server that answers every STAT with FAILURE, as some servers
    /// answer a missing path instead of NO_SUCH_FILE, and lists each folder
    /// as holding `listed`.
    struct FailureOnStatServer {
        listed: Vec<String>,
        listing_sent: bool,
    }

    impl russh_sftp::server::Handler for FailureOnStatServer {
        type Error = russh_sftp::protocol::StatusCode;

        fn unimplemented(&self) -> Self::Error {
            russh_sftp::protocol::StatusCode::OpUnsupported
        }

        async fn init(
            &mut self,
            _version: u32,
            _extensions: std::collections::HashMap<String, String>,
        ) -> Result<russh_sftp::protocol::Version, Self::Error> {
            Ok(russh_sftp::protocol::Version::new())
        }

        async fn stat(
            &mut self,
            _id: u32,
            _path: russh_sftp::protocol::SftpString,
        ) -> Result<russh_sftp::protocol::Attrs, Self::Error> {
            Err(russh_sftp::protocol::StatusCode::Failure)
        }

        async fn opendir(
            &mut self,
            id: u32,
            path: russh_sftp::protocol::SftpString,
        ) -> Result<russh_sftp::protocol::Handle, Self::Error> {
            self.listing_sent = false;
            Ok(russh_sftp::protocol::Handle {
                id,
                handle: path.into(),
            })
        }

        async fn readdir(
            &mut self,
            id: u32,
            _handle: russh_sftp::protocol::SftpHandle,
        ) -> Result<russh_sftp::protocol::Name, Self::Error> {
            if std::mem::replace(&mut self.listing_sent, true) {
                return Err(russh_sftp::protocol::StatusCode::Eof);
            }
            Ok(russh_sftp::protocol::Name {
                id,
                files: self
                    .listed
                    .iter()
                    .map(|name| russh_sftp::protocol::File::new(name, Default::default()))
                    .collect(),
            })
        }

        async fn close(
            &mut self,
            id: u32,
            _handle: russh_sftp::protocol::SftpHandle,
        ) -> Result<russh_sftp::protocol::Status, Self::Error> {
            Ok(GoingAwayServer::ok(id))
        }
    }

    async fn provider_on_a_failure_on_stat_server(listed: &[&str]) -> SftpProvider {
        let (client, server) = tokio::io::duplex(1 << 20);
        russh_sftp::server::run(
            server,
            FailureOnStatServer {
                listed: listed.iter().map(|name| name.to_string()).collect(),
                listing_sent: false,
            },
        )
        .await;
        let mut provider = provider_without_a_session();
        provider.sftp = Some(SftpChannel::open(client).await.expect("sftp init"));
        provider
    }

    /// An SFTP server holding `listings`: each folder with the names it lists
    /// (a name ending in `/` is a folder, the slash dropped). It resolves `.`
    /// and `..` in the paths it is sent, as a real server does, and records
    /// every REMOVE and RMDIR as `rm path` and `rmdir path`, resolved.
    struct TreeServer {
        listings: &'static [(&'static str, &'static [&'static str])],
        sent: std::collections::HashSet<String>,
        removed: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl russh_sftp::server::Handler for TreeServer {
        type Error = russh_sftp::protocol::StatusCode;

        fn unimplemented(&self) -> Self::Error {
            russh_sftp::protocol::StatusCode::OpUnsupported
        }

        async fn init(
            &mut self,
            _version: u32,
            _extensions: std::collections::HashMap<String, String>,
        ) -> Result<russh_sftp::protocol::Version, Self::Error> {
            Ok(russh_sftp::protocol::Version::new())
        }

        async fn opendir(
            &mut self,
            id: u32,
            path: russh_sftp::protocol::SftpString,
        ) -> Result<russh_sftp::protocol::Handle, Self::Error> {
            let path = crate::sync_core::walk_path_key(&path);
            if !self.listings.iter().any(|(folder, _)| *folder == path) {
                return Err(russh_sftp::protocol::StatusCode::NoSuchFile);
            }
            self.sent.remove(&path);
            Ok(russh_sftp::protocol::Handle {
                id,
                handle: path.into(),
            })
        }

        async fn readdir(
            &mut self,
            id: u32,
            handle: russh_sftp::protocol::SftpHandle,
        ) -> Result<russh_sftp::protocol::Name, Self::Error> {
            let handle = String::from_utf8_lossy(handle.as_bytes()).into_owned();
            if !self.sent.insert(handle.clone()) {
                return Err(russh_sftp::protocol::StatusCode::Eof);
            }
            let names = self
                .listings
                .iter()
                .find(|(folder, _)| *folder == handle)
                .map_or(&[][..], |(_, names)| *names);
            let files = names
                .iter()
                .map(|name| {
                    let (name, permissions) = match name.strip_suffix('/') {
                        Some(folder) => (folder, 0o040755),
                        None => (*name, 0o100644),
                    };
                    let attrs = russh_sftp::protocol::FileAttributes {
                        size: Some(1),
                        permissions: Some(permissions),
                        ..Default::default()
                    };
                    russh_sftp::protocol::File::new(name, attrs)
                })
                .collect();
            Ok(russh_sftp::protocol::Name { id, files })
        }

        async fn close(
            &mut self,
            id: u32,
            _handle: russh_sftp::protocol::SftpHandle,
        ) -> Result<russh_sftp::protocol::Status, Self::Error> {
            Ok(GoingAwayServer::ok(id))
        }

        async fn remove(
            &mut self,
            id: u32,
            filename: russh_sftp::protocol::SftpString,
        ) -> Result<russh_sftp::protocol::Status, Self::Error> {
            let path = crate::sync_core::walk_path_key(&filename);
            self.removed.lock().unwrap().push(format!("rm {path}"));
            Ok(GoingAwayServer::ok(id))
        }

        async fn rmdir(
            &mut self,
            id: u32,
            path: russh_sftp::protocol::SftpString,
        ) -> Result<russh_sftp::protocol::Status, Self::Error> {
            let path = crate::sync_core::walk_path_key(&path);
            self.removed.lock().unwrap().push(format!("rmdir {path}"));
            Ok(GoingAwayServer::ok(id))
        }
    }

    async fn provider_on_a_tree_server(
        listings: &'static [(&'static str, &'static [&'static str])],
    ) -> (SftpProvider, Arc<std::sync::Mutex<Vec<String>>>) {
        let (client, server) = tokio::io::duplex(1 << 20);
        let removed = Arc::new(std::sync::Mutex::new(Vec::new()));
        russh_sftp::server::run(
            server,
            TreeServer {
                listings,
                sent: Default::default(),
                removed: Arc::clone(&removed),
            },
        )
        .await;
        let mut provider = provider_without_a_session();
        provider.sftp = Some(SftpChannel::open(client).await.expect("sftp init"));
        (provider, removed)
    }

    type Listings = &'static [(&'static str, &'static [&'static str])];

    /// `/x` holds `a.txt` and the folder `d`; the account root holds
    /// `keep.txt`, and `/y` holds `y.txt`. Each case adds a folder whose
    /// name points the walk elsewhere: back at the root, back at the folder
    /// listed, or at `/y`.
    const STRAY_NAMES: [Listings; 3] = [
        &[
            ("/", &["keep.txt", "x/", "y/"]),
            ("/x", &["a.txt", "d/", "up/../../"]),
            ("/x/d", &["b.txt"]),
            ("/y", &["y.txt"]),
        ],
        &[
            ("/", &["keep.txt", "x/", "y/"]),
            ("/x", &["a.txt", "d/"]),
            ("/x/d", &["b.txt", "../d/"]),
            ("/y", &["y.txt"]),
        ],
        &[
            ("/", &["keep.txt", "x/", "y/"]),
            ("/x", &["a.txt", "d/", "../y/"]),
            ("/x/d", &["b.txt"]),
            ("/y", &["y.txt"]),
        ],
    ];

    /// A recursive delete builds each child's path from its name; a name
    /// that resolves outside the folder (or back onto it) must not take the
    /// delete there. It fails instead of reporting a partial delete as done.
    #[tokio::test]
    async fn a_recursive_delete_never_leaves_its_folder() {
        for listings in STRAY_NAMES {
            let (mut provider, removed) = provider_on_a_tree_server(listings).await;
            let outcome = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                provider.rmdir_recursive("/x"),
            )
            .await
            .expect("the delete ends");
            let removed = removed.lock().unwrap().clone();
            assert!(outcome.is_err(), "{listings:?}: {removed:?}");
            assert!(
                removed.iter().all(|call| call
                    .split_once(' ')
                    .is_some_and(|(_, path)| path.starts_with("/x/"))),
                "{listings:?}: {removed:?}"
            );
        }
    }

    /// The gateway that removes a folder with its content is asked for an
    /// empty one only: the provider refuses the other before the RMDIR.
    #[tokio::test]
    async fn an_rmdir_on_the_dosya_gateway_never_reaches_a_folder_with_content() {
        const LISTINGS: Listings = &[("/x", &["a.txt"]), ("/empty", &[])];
        let (mut provider, removed) = provider_on_a_tree_server(LISTINGS).await;
        provider.config.host = "sftp.dosya.dev".to_string();
        let refused = provider.rmdir("/x").await;
        assert!(
            matches!(refused, Err(ProviderError::DirectoryNotEmpty(_))),
            "{refused:?}"
        );
        assert!(removed.lock().unwrap().is_empty(), "{removed:?}");
        provider
            .rmdir("/empty")
            .await
            .expect("an empty folder goes");
        assert_eq!(removed.lock().unwrap().len(), 1, "{removed:?}");
    }

    /// The folder searched fails as a listing of it fails. A folder under it
    /// that is gone leaves the rest of the search.
    #[tokio::test]
    async fn a_find_fails_as_a_listing_of_its_own_folder() {
        const LISTINGS: Listings = &[("/x", &["a.txt", "gone/"])];
        let (mut provider, _) = provider_on_a_tree_server(LISTINGS).await;
        let outcome = provider.find("/missing", "*.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::NotFound(_))),
            "{outcome:?}"
        );
        let found = provider.find("/x", "*.txt").await.unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
    }

    /// A search follows only folders inside the one searched, once each.
    #[tokio::test]
    async fn a_find_never_leaves_its_folder() {
        for listings in STRAY_NAMES {
            let (mut provider, _) = provider_on_a_tree_server(listings).await;
            let found = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                provider.find("/x", "*.txt"),
            )
            .await
            .expect("the search ends")
            .expect("a folder it does not follow is skipped, as an unreadable one is");
            let mut paths: Vec<String> = found
                .iter()
                .map(|entry| crate::sync_core::walk_path_key(&entry.path))
                .collect();
            paths.sort();
            assert_eq!(paths, ["/x/a.txt", "/x/d/b.txt"], "{listings:?}");
        }
    }

    /// `exists` settles FAILURE as `stat` does, by listing the parent. It
    /// passed FAILURE on as an error, so on a server that answers a missing
    /// path with it, every check that writes only on a confirmed absence
    /// (the AeroCrypt markers, the AeroCloud remote folder) refused.
    #[tokio::test]
    async fn exists_reads_failure_for_an_unlisted_name_as_absent() {
        let mut provider = provider_on_a_failure_on_stat_server(&["data.bin"]).await;
        assert!(!provider
            .exists("/vault/.aerocrypt.tsv")
            .await
            .expect("a name its folder does not list is absent"));

        let mut provider = provider_on_a_failure_on_stat_server(&[".aerocrypt.tsv"]).await;
        let outcome = provider.exists("/vault/.aerocrypt.tsv").await;
        assert!(
            outcome.is_err(),
            "a listed name whose stat fails is not absent: {outcome:?}"
        );
    }

    /// An append starts where the caller proved it may, or not at all. On a
    /// remote that got shorter it used to start at the new end, over bytes
    /// nobody compared, and on an empty one it sent the whole file.
    #[tokio::test]
    async fn an_append_writes_nothing_when_the_remote_holds_another_length() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = local_file(&dir, 2_000_000);
        for held in [0u64, 900_000, 1_100_000, 2_000_000] {
            let (mut provider, writes) = provider_on_an_openssh_shaped_server(held).await;
            let outcome = provider
                .resume_upload(&local, "/up.bin", 1_000_000, None)
                .await;
            assert!(
                matches!(&outcome, Err(ProviderError::TransferFailed(m))
                    if m.contains(&format!("holds {held} bytes"))),
                "{held}: {outcome:?}"
            );
            assert!(writes.lock().expect("write log").is_empty(), "{held}");
        }
    }

    /// Every WRITE of an upload but the last is a whole one at OpenSSH's
    /// write length, at the default buffer and on a resume, and the WRITEs
    /// follow each other with no gap. The 256 KiB default is 1 KiB over that
    /// length: handed to russh-sftp a buffer at a time, each buffer went out
    /// as 261120 bytes plus 1024, half of the 8 WRITEs in flight carried
    /// 1 KiB, and a 300 MiB upload to the lab took 18 to 24 s instead of 10
    /// to 11.5 s (2026-10-03).
    #[tokio::test]
    async fn an_upload_sends_whole_writes_at_opensshs_write_length() {
        let len = 3 * 1024 * 1024 + 12_345;
        let dir = tempfile::tempdir().expect("tempdir");
        let local = local_file(&dir, len);
        let mut wrong = Vec::new();
        for (case, partial) in [("upload", 0u64), ("resume", 1_000_000)] {
            let (mut provider, writes) = provider_on_an_openssh_shaped_server(partial).await;
            let outcome = if partial == 0 {
                provider.upload(&local, "/up.bin", None).await
            } else {
                provider
                    .resume_upload(&local, "/up.bin", partial, None)
                    .await
            };
            outcome.unwrap_or_else(|e| panic!("{case}: {e:?}"));
            let writes = writes.lock().expect("write log").clone();
            let mut next = partial;
            for (i, &(offset, n)) in writes.iter().enumerate() {
                if offset != next {
                    wrong.push(format!("{case}: WRITE {i} at {offset}, not {next}"));
                }
                if n != OPENSSH_MAX_WRITE && i + 1 < writes.len() {
                    wrong.push(format!("{case}: WRITE {i} of {n} bytes"));
                }
                next = offset + n as u64;
            }
            if next != len as u64 {
                wrong.push(format!(
                    "{case}: the WRITEs end at {next}, the file at {len}"
                ));
            }
        }
        assert!(
            wrong.is_empty(),
            "only the last WRITE may be short: {wrong:#?}"
        );
    }

    /// An SFTP server for downloads that answers each READ with at most `cap`
    /// bytes of `data` and keeps the offset and length every READ asked for.
    /// With `announce`, it states `cap` as its read length through
    /// `limits@openssh.com`, as OpenSSH does; without it, it states nothing and
    /// simply sends less than it was asked for, as other servers do. With
    /// `first_cap`, its very first reply is shorter still. With `open_limit`,
    /// it refuses an OPEN while that many handles are open, and it keeps the
    /// most handles that were ever open at once. A clone serves another
    /// channel of the same connection: the file, the read log and the handle
    /// counts are shared.
    #[derive(Clone)]
    struct ReadCappingServer {
        data: Arc<Vec<u8>>,
        cap: usize,
        announce: bool,
        /// The size STAT reports when it is of an object the handle is not.
        stat_size: Option<u64>,
        /// The modification time STAT reports, when it reports one.
        mtime: Option<u32>,
        /// The modification time FSTAT reports on an open handle.
        handle_mtime: Option<u32>,
        /// FSTAT reports no size.
        handle_without_size: bool,
        first_cap: Option<usize>,
        /// Malformed DATA replies, including the first READ or a later chunk.
        oversize_from: Option<u64>,
        /// One failed READ and a gate released by the awaited remote CLOSE.
        read_error_at: Option<u64>,
        release_on_close: Option<std::sync::mpsc::Sender<()>>,
        open_limit: Option<usize>,
        open_now: usize,
        max_open: Arc<std::sync::atomic::AtomicUsize>,
        /// Handles open right now, on every channel.
        live: Arc<std::sync::atomic::AtomicUsize>,
        reads: Arc<std::sync::Mutex<Vec<(u64, u32)>>>,
        /// Handles are bytes that are not UTF-8, and any other handle is
        /// refused: the server keeps the handle as an opaque token.
        binary_handles: bool,
        /// The handles this channel issued and has not closed, byte for byte.
        issued: Vec<Vec<u8>>,
        /// Handles issued so far on this channel: each one is unique.
        handles_issued: u32,
        /// A bandwidth cap whose paid bytes each READ's reply is logged
        /// against, in [`Self::paid_reads`].
        paid: Option<Arc<crate::transfer_dag::governor::GlobalTransferGovernor>>,
        /// Per READ: the bytes its reply puts on the wire, and the download
        /// bytes `paid` had granted when the READ came in.
        paid_reads: Arc<std::sync::Mutex<Vec<(u64, u64)>>>,
    }

    /// The prefix of [`ReadCappingServer::binary_handles`]: not UTF-8.
    const BINARY_HANDLE_PREFIX: &[u8] = b"\xff\xfe\x00";

    impl ReadCappingServer {
        fn new(data: &[u8], cap: usize, announce: bool) -> Self {
            Self {
                data: Arc::new(data.to_vec()),
                cap,
                announce,
                stat_size: None,
                mtime: None,
                handle_mtime: None,
                handle_without_size: false,
                first_cap: None,
                oversize_from: None,
                read_error_at: None,
                release_on_close: None,
                open_limit: None,
                open_now: 0,
                max_open: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                live: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                reads: Arc::new(std::sync::Mutex::new(Vec::new())),
                binary_handles: false,
                issued: Vec::new(),
                handles_issued: 0,
                paid: None,
                paid_reads: Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }

        /// Whether `handle` is, byte for byte, one this channel issued and
        /// has not closed.
        fn knows(&self, handle: &russh_sftp::protocol::SftpHandle) -> bool {
            !self.binary_handles || self.issued.iter().any(|h| h == handle.as_bytes())
        }

        /// A provider whose SFTP session runs over this server's transport.
        async fn serve(self) -> SftpProvider {
            let (client, server) = tokio::io::duplex(1 << 20);
            russh_sftp::server::run(server, self).await;
            let mut provider = provider_without_a_session();
            provider.sftp = Some(SftpChannel::open(client).await.expect("sftp init"));
            provider
        }

        /// [`Self::serve`], and the read-ahead's own session on a second
        /// channel served by a clone, as a connection that allows it gives.
        /// Counts the channels the provider opens.
        async fn serve_with_readahead_channel(self) -> (SftpProvider, Arc<AtomicU64>) {
            let template = self.clone();
            let opened = Arc::new(AtomicU64::new(0));
            let counted = Arc::clone(&opened);
            let mut provider = self.serve().await;
            provider.readahead_opener = Some(Arc::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                let server = template.clone();
                Box::pin(async move {
                    let (client, end) = tokio::io::duplex(1 << 20);
                    russh_sftp::server::run(end, server).await;
                    ReadaheadSession::open(client)
                        .await
                        .map_err(|e| ProviderError::ConnectionFailed(e.to_string()))
                })
            }));
            (provider, opened)
        }

        fn live_handles(&self) -> Arc<std::sync::atomic::AtomicUsize> {
            Arc::clone(&self.live)
        }
    }

    impl russh_sftp::server::Handler for ReadCappingServer {
        type Error = russh_sftp::protocol::StatusCode;

        fn unimplemented(&self) -> Self::Error {
            russh_sftp::protocol::StatusCode::OpUnsupported
        }

        async fn init(
            &mut self,
            _version: u32,
            _extensions: std::collections::HashMap<String, String>,
        ) -> Result<russh_sftp::protocol::Version, Self::Error> {
            let mut version = russh_sftp::protocol::Version::new();
            if self.announce {
                version
                    .extensions
                    .insert(russh_sftp::extensions::LIMITS.to_string(), "1".to_string());
            }
            Ok(version)
        }

        async fn extended(
            &mut self,
            id: u32,
            request: String,
            _data: Vec<u8>,
        ) -> Result<russh_sftp::protocol::Packet, Self::Error> {
            if request != russh_sftp::extensions::LIMITS {
                return Err(self.unimplemented());
            }
            let limits = russh_sftp::extensions::LimitsExtension {
                max_packet_len: 256 * 1024,
                max_read_len: self.cap as u64,
                max_write_len: self.cap as u64,
                max_open_handles: 0,
            };
            let data = russh_sftp::ser::to_bytes(&limits)
                .map_err(|_| russh_sftp::protocol::StatusCode::Failure)?
                .to_vec();
            Ok(russh_sftp::protocol::Packet::ExtendedReply(
                russh_sftp::protocol::ExtendedReply { id, data },
            ))
        }

        async fn open(
            &mut self,
            id: u32,
            filename: russh_sftp::protocol::SftpString,
            _pflags: russh_sftp::protocol::OpenFlags,
            _attrs: russh_sftp::protocol::FileAttributes,
        ) -> Result<russh_sftp::protocol::Handle, Self::Error> {
            if self.open_limit.is_some_and(|limit| self.open_now >= limit) {
                return Err(russh_sftp::protocol::StatusCode::Failure);
            }
            self.open_now += 1;
            self.max_open
                .fetch_max(self.open_now, std::sync::atomic::Ordering::SeqCst);
            self.live.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let handle = if self.binary_handles {
                self.handles_issued += 1;
                let token = [
                    BINARY_HANDLE_PREFIX,
                    &self.handles_issued.to_be_bytes(),
                    filename.as_bytes(),
                ]
                .concat();
                self.issued.push(token.clone());
                token.into()
            } else {
                filename.into()
            };
            Ok(russh_sftp::protocol::Handle { id, handle })
        }

        async fn close(
            &mut self,
            id: u32,
            handle: russh_sftp::protocol::SftpHandle,
        ) -> Result<russh_sftp::protocol::Status, Self::Error> {
            if !self.knows(&handle) {
                return Err(russh_sftp::protocol::StatusCode::Failure);
            }
            self.issued.retain(|h| h != handle.as_bytes());
            if let Some(release) = self.release_on_close.take() {
                let _ = release.send(());
            }
            self.open_now = self.open_now.saturating_sub(1);
            let _ = self.live.fetch_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |n| n.checked_sub(1),
            );
            Ok(GoingAwayServer::ok(id))
        }

        async fn stat(
            &mut self,
            id: u32,
            _path: russh_sftp::protocol::SftpString,
        ) -> Result<russh_sftp::protocol::Attrs, Self::Error> {
            Ok(russh_sftp::protocol::Attrs {
                id,
                attrs: russh_sftp::protocol::FileAttributes {
                    size: Some(self.stat_size.unwrap_or(self.data.len() as u64)),
                    permissions: Some(0o100644),
                    atime: self.mtime,
                    mtime: self.mtime,
                    ..Default::default()
                },
            })
        }

        async fn fstat(
            &mut self,
            id: u32,
            handle: russh_sftp::protocol::SftpHandle,
        ) -> Result<russh_sftp::protocol::Attrs, Self::Error> {
            if !self.knows(&handle) {
                return Err(russh_sftp::protocol::StatusCode::Failure);
            }
            Ok(russh_sftp::protocol::Attrs {
                id,
                attrs: russh_sftp::protocol::FileAttributes {
                    size: (!self.handle_without_size).then_some(self.data.len() as u64),
                    permissions: Some(0o100644),
                    atime: self.handle_mtime,
                    mtime: self.handle_mtime,
                    ..Default::default()
                },
            })
        }

        async fn read(
            &mut self,
            id: u32,
            handle: russh_sftp::protocol::SftpHandle,
            offset: u64,
            len: u32,
        ) -> Result<russh_sftp::protocol::Data, Self::Error> {
            if !self.knows(&handle) {
                return Err(russh_sftp::protocol::StatusCode::Failure);
            }
            self.reads.lock().expect("read log").push((offset, len));
            if self.read_error_at.is_some_and(|at| offset >= at) {
                self.read_error_at = None;
                return Err(russh_sftp::protocol::StatusCode::Failure);
            }
            let start = usize::try_from(offset).unwrap_or(usize::MAX);
            if start >= self.data.len() {
                return Err(russh_sftp::protocol::StatusCode::Eof);
            }
            if self.oversize_from.is_some_and(|from| offset >= from) {
                return Ok(russh_sftp::protocol::Data {
                    id,
                    data: vec![0xab; len as usize + 1],
                });
            }
            let cap = self.first_cap.take().unwrap_or(self.cap);
            let end = self.data.len().min(start + (len as usize).min(cap));
            if let Some(paid) = &self.paid {
                let granted = paid
                    .directional_bandwidth(
                        crate::transfer_dag::governor::TransferDirection::Download,
                    )
                    .granted_bytes();
                self.paid_reads
                    .lock()
                    .expect("paid read log")
                    .push(((end - start) as u64, granted));
            }
            Ok(russh_sftp::protocol::Data {
                id,
                data: self.data[start..end].to_vec(),
            })
        }
    }

    /// Requested 95: the first writer is dropped with its disk write queued.
    /// A retained descriptor models a concurrent child before exec. The remote
    /// CLOSE releases the worker, making the error/flush ordering deterministic.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_sftp_download_releases_its_settled_part_before_retry() {
        use std::os::fd::{BorrowedFd, OwnedFd};
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("target");
            let temp = dir.path().join("target.aerotmp");
            let bytes = pattern(4000);
            let mut server = ReadCappingServer::new(&bytes, 100, false);
            server.mtime = Some(1_700_000_000);
            server.read_error_at = Some(100);
            let (release, wait) = std::sync::mpsc::channel();
            server.release_on_close = Some(release);
            let live = server.live_handles();
            let mut provider = server.serve().await;
            let inherited: Arc<std::sync::Mutex<Option<OwnedFd>>> = Arc::default();
            let held = inherited.clone();
            let wait = std::sync::Mutex::new(Some(wait));
            let progress = Box::new(move |transferred, _total| {
                if transferred != 0 {
                    return;
                }
                // The provider owns this descriptor throughout this callback.
                // Clone that very open description, not a new open of its path.
                let fd: i32 = std::fs::read_dir("/proc/self/fd")
                    .unwrap()
                    .filter_map(Result::ok)
                    .find(|entry| std::fs::read_link(entry.path()).ok().as_ref() == Some(&temp))
                    .unwrap()
                    .file_name()
                    .to_str()
                    .unwrap()
                    .parse()
                    .unwrap();
                // SAFETY: the active download owns this fd and cannot close it
                // until its synchronous progress callback has returned.
                *held.lock().unwrap() = Some(
                    unsafe { BorrowedFd::borrow_raw(fd) }
                        .try_clone_to_owned()
                        .unwrap(),
                );
                let wait = wait.lock().unwrap().take().unwrap();
                let (ready, started) = std::sync::mpsc::channel();
                tokio::task::spawn_blocking(move || {
                    let _ = ready.send(());
                    let _ = wait.recv();
                });
                started.recv().unwrap();
            });
            let failed = provider
                .download("/down.bin", target.to_str().unwrap(), Some(progress))
                .await;
            let retried = provider
                .download("/down.bin", target.to_str().unwrap(), None)
                .await;
            drop(inherited);
            assert!(failed.is_err(), "the injected READ error must escape");
            retried.expect("the failed SFTP attempt left its claim held");
            assert_eq!(std::fs::read(target).unwrap(), bytes);
            assert_eq!(live.load(std::sync::atomic::Ordering::SeqCst), 0);
        });
    }

    /// A file's bytes, distinct at every offset that matters.
    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    /// A capped serial download pays for every byte before it can reach the
    /// wire, whatever buffer it reads into and whatever size STAT gave.
    /// russh-sftp 4 sizes a `File`'s READ itself (the most a reply can carry,
    /// about 256 KiB) and keeps what the caller's buffer did not take: with
    /// `--buffer-size 32K` the loop paid 32 KiB and the server sent 255 KiB,
    /// so the cap let through eight times what it admitted. 2.4 asked for the
    /// buffer exactly. And a file larger than its STAT said (it grew, or the
    /// server reports less) gets a whole reply for the READ that was paid
    /// only up to the size STAT gave.
    #[tokio::test(start_paused = true)]
    async fn a_capped_serial_download_pays_for_each_read_before_it_is_on_the_wire() {
        use crate::transfer_dag::governor::{GlobalTransferGovernor, GovernorConfig};
        let data = pattern(1024 * 1024 + 7);
        for (buffer_size, stat_size) in [(32 * 1024, data.len() as u64), (32 * 1024, 300_000u64)] {
            let governor = GlobalTransferGovernor::new(GovernorConfig {
                buffer_bytes: 0,
                bandwidth_bps: 0,
                endpoint_slots: 4,
                disk_device_slots: 4,
            });
            governor.set_transfer_limits(0, 512 * 1024);
            let mut server = ReadCappingServer::new(&data, OPENSSH_MAX_WRITE, true);
            server.paid = Some(Arc::clone(&governor));
            let paid_reads = Arc::clone(&server.paid_reads);
            let provider = server.serve().await;
            let sftp = provider.sftp.as_ref().expect("session");
            let mut remote = sftp.open("/down.bin").await.expect("open");
            let dir = tempfile::tempdir().expect("tempdir");
            let local_path = dir.path().join("down.bin");
            let mut local = super::super::atomic_write::ResumableFile::open_fresh(
                &local_path.to_string_lossy(),
            )
            .await
            .expect("local part");
            let reached = sftp_serial_read(
                &mut remote,
                &mut local,
                &sftp.ended,
                &governor,
                buffer_size,
                stat_size,
                0,
                0,
                &mut None,
            )
            .await
            .expect("capped download");
            assert!(
                reached >= stat_size,
                "STAT size {stat_size}: stopped at {reached}"
            );
            local.commit().await.expect("commit");
            assert!(
                std::fs::read(&local_path).expect("downloaded") == data[..reached as usize],
                "STAT size {stat_size}: the bytes differ"
            );

            let paid_reads = paid_reads.lock().expect("paid read log").clone();
            assert!(!paid_reads.is_empty(), "no READ reached the server");
            let mut sent = 0u64;
            for (reply, granted) in &paid_reads {
                sent += reply;
                assert!(
                    sent <= *granted,
                    "buffer {buffer_size}, STAT size {stat_size}: {sent} bytes on the wire \
                     with {granted} paid for: a READ ran ahead of the cap"
                );
            }
            let paid = governor
                .directional_bandwidth(crate::transfer_dag::governor::TransferDirection::Download)
                .granted_bytes();
            assert!(
                paid <= sent + sftp_file_max_read_len() as u64,
                "STAT size {stat_size}: {paid} bytes paid for {sent} sent: more than one READ over"
            );
        }
    }

    /// A range of a segmented download under a bandwidth cap pays for each
    /// READ before it goes out, the last one of the range included: the file
    /// goes on past the range, so the server sends the whole reply. With a
    /// 32 KiB buffer the copy paid 32 KiB per READ while the server sent
    /// 255 KiB; with the default buffer the last READ of a range sent 255 KiB
    /// past a payment cut at the range end. Both a range at the start and one
    /// after a seek.
    #[tokio::test(start_paused = true)]
    async fn a_capped_range_download_pays_for_each_read_before_it_is_on_the_wire() {
        use crate::transfer_dag::governor::{GlobalTransferGovernor, GovernorConfig};
        use tokio::io::AsyncSeekExt;
        let data = pattern(1024 * 1024 + 7);
        for (buffer_size, start, expected) in [
            (32 * 1024, 0u64, 600_000u64),
            (256 * 1024, 300_000, 600_000),
        ] {
            let governor = GlobalTransferGovernor::new(GovernorConfig {
                buffer_bytes: 0,
                bandwidth_bps: 0,
                endpoint_slots: 4,
                disk_device_slots: 4,
            });
            governor.set_transfer_limits(0, 512 * 1024);
            let mut server = ReadCappingServer::new(&data, OPENSSH_MAX_WRITE, true);
            server.paid = Some(Arc::clone(&governor));
            let paid_reads = Arc::clone(&server.paid_reads);
            let provider = server.serve().await;
            let sftp = provider.sftp.as_ref().expect("session");
            let mut remote = sftp.open("/down.bin").await.expect("open");
            remote
                .seek(std::io::SeekFrom::Start(start))
                .await
                .expect("seek");
            let dir = tempfile::tempdir().expect("tempdir");
            let temp = dir.path().join("range.part");
            std::fs::write(&temp, vec![0u8; (start + expected) as usize]).expect("temp");
            let mut out = tokio::fs::OpenOptions::new()
                .write(true)
                .open(&temp)
                .await
                .expect("open temp");
            out.seek(std::io::SeekFrom::Start(start))
                .await
                .expect("seek temp");
            let aggregate = AtomicU64::new(0);
            let mark = RangeMark::new(start);
            sftp_serial_range_read(
                &mut remote,
                &mut out,
                &sftp.ended,
                &governor,
                buffer_size,
                0,
                start,
                expected,
                &aggregate,
                &CancellationToken::new(),
                &mark,
            )
            .await
            .expect("capped range");
            out.flush().await.expect("flush range");
            drop(out);
            let written = std::fs::read(&temp).expect("range written");
            let range = start as usize..(start + expected) as usize;
            assert!(
                written[range.clone()] == data[range],
                "buffer {buffer_size}: the range bytes differ"
            );
            assert_eq!(aggregate.load(Ordering::Relaxed), expected);

            let paid_reads = paid_reads.lock().expect("paid read log").clone();
            assert!(!paid_reads.is_empty(), "no READ reached the server");
            let mut sent = 0u64;
            for (reply, granted) in &paid_reads {
                sent += reply;
                assert!(
                    sent <= *granted,
                    "buffer {buffer_size}, range {start}+{expected}: {sent} bytes on the wire \
                     with {granted} paid for: a READ ran ahead of the cap"
                );
            }
            let paid = governor
                .directional_bandwidth(crate::transfer_dag::governor::TransferDirection::Download)
                .granted_bytes();
            assert!(
                paid <= sent + sftp_file_max_read_len() as u64,
                "buffer {buffer_size}: {paid} bytes paid for {sent} sent: more than one READ over"
            );
        }
    }

    /// Downloads `/down.bin` through `provider` and returns its bytes.
    async fn download_bytes(provider: &mut SftpProvider) -> Result<Vec<u8>, ProviderError> {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("down.bin");
        provider
            .download("/down.bin", &local.to_string_lossy(), None)
            .await?;
        Ok(std::fs::read(&local).expect("downloaded file"))
    }

    /// Every read-ahead chunk is one READ, whatever the server sends back for
    /// one: no READ but the first and the last of the file is sent for the
    /// rest of a chunk, so the READs inside the file start one chunk apart and
    /// each asks for at least a chunk. On handles of the main session
    /// russh-sftp 4 sizes the READ itself (the most a reply can carry) and
    /// keeps what is past the chunk until the next seek, so the length asked
    /// can exceed the chunk; the read-ahead's own session asks for the chunk
    /// exactly. The 256 KiB default chunk is 1 KiB over
    /// OpenSSH's read length, and every chunk took a second READ for its last
    /// KiB, sent once the first reply was in and queued behind every reply
    /// already asked for: the handles went round in step and the server sat
    /// with nothing to send for a round trip every round. A 300 MiB download
    /// from the lab took 51 to 57 s on one connection and 38 or 32 s with
    /// chunks of one READ (2026-10-04). A first reply of a few bytes does not
    /// size the chunks below 32 KiB.
    #[tokio::test]
    async fn a_readahead_download_asks_for_each_chunk_in_one_read() {
        let data = pattern(3 * 1024 * 1024 + 12_345);
        let size = data.len() as u64;
        let mut wrong = Vec::new();
        for (case, cap, announce, first_cap, chunk) in [
            (
                "OpenSSH's read length",
                OPENSSH_MAX_WRITE,
                true,
                None,
                OPENSSH_MAX_WRITE,
            ),
            (
                "replies cut at 64 KiB, no limits stated",
                64 * 1024,
                false,
                None,
                64 * 1024,
            ),
            (
                "a first reply of 1000 bytes",
                OPENSSH_MAX_WRITE,
                true,
                Some(1000),
                32 * 1024,
            ),
        ] {
            let mut server = ReadCappingServer::new(&data, cap, announce);
            server.first_cap = first_cap;
            let reads = Arc::clone(&server.reads);
            let mut provider = server.serve().await;
            let got = download_bytes(&mut provider)
                .await
                .unwrap_or_else(|e| panic!("{case}: {e:?}"));
            if got != data {
                wrong.push(format!("{case}: the downloaded bytes differ"));
            }
            let mut inside: Vec<(u64, u32)> = reads
                .lock()
                .expect("read log")
                .iter()
                .copied()
                .filter(|&(offset, _)| offset > 0 && offset + (chunk as u64) < size)
                .collect();
            inside.sort_unstable();
            if inside.is_empty() {
                wrong.push(format!("{case}: no READ inside the file"));
            }
            for &(offset, len) in &inside {
                if (len as usize) < chunk {
                    wrong.push(format!(
                        "{case}: READ of {len} bytes at {offset}, chunks are {chunk} bytes"
                    ));
                }
            }
            for pair in inside.windows(2) {
                let ((before, _), (after, _)) = (pair[0], pair[1]);
                if after - before != chunk as u64 {
                    wrong.push(format!(
                        "{case}: READs at {before} and {after}, chunks are {chunk} bytes"
                    ));
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "a read-ahead chunk took more than one READ: {wrong:#?}"
        );
    }

    /// Runs the read-ahead over the whole of `size` bytes of `/down.bin` on the
    /// provider's session, with 256 KiB chunks, and returns what landed in the
    /// output.
    async fn readahead_into_file(
        provider: &SftpProvider,
        size: u64,
        window: usize,
        grow_to: Option<usize>,
    ) -> Result<Vec<u8>, ProviderError> {
        readahead_into_file_until(provider, size, window, grow_to, &CancellationToken::new()).await
    }

    /// [`readahead_into_file`] under `cancel`.
    async fn readahead_into_file_until(
        provider: &SftpProvider,
        size: u64,
        window: usize,
        grow_to: Option<usize>,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>, ProviderError> {
        readahead_into_file_on(
            provider,
            size,
            window,
            cancel,
            ReadaheadBudget::process(),
            Arc::new(AtomicBool::new(false)),
            grow_to,
        )
        .await
    }

    /// [`readahead_into_file_until`] holding `budget`, with a write that
    /// fails when `fail_write` is set.
    async fn readahead_into_file_on(
        provider: &SftpProvider,
        size: u64,
        window: usize,
        cancel: &CancellationToken,
        budget: &ReadaheadBudget,
        fail_write: Arc<AtomicBool>,
        grow_to: Option<usize>,
    ) -> Result<Vec<u8>, ProviderError> {
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("out.bin");
        let mut out = tokio::fs::File::create(&path).await.expect("output file");
        out.set_len(size).await.expect("output size");
        let reads = provider.readahead_session().await;
        // A budget that is never given back, or reads waiting on each other,
        // fails here instead of holding the test run.
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            sftp_readahead_range_into(
                provider.get_sftp().expect("session"),
                reads.as_ref(),
                "/down.bin",
                0,
                size,
                &mut out,
                256 * 1024,
                window,
                grow_to,
                &Arc::new(AtomicU64::new(0)),
                cancel,
                size,
                None,
                fail_write,
                None,
                budget,
            ),
        )
        .await
        .expect("the read-ahead never finished: a budget not given back, or reads waiting on each other")?;
        out.flush().await.expect("flush");
        drop(out);
        Ok(std::fs::read(&path).expect("read back"))
    }

    /// One READ is in flight per handle, so on a server that sends 32 KiB per
    /// READ the 16 handles a shared default gives each of four connections
    /// would hold a quarter of the bytes the release kept in flight. The shared
    /// window grows back to the release's 32 handles a connection, and never
    /// past them; a window that was asked for stays as asked.
    #[tokio::test]
    async fn a_shared_readahead_grows_back_to_the_release_handles_and_no_further() {
        let data = pattern(9 * 1024 * 1024 + 4_321);
        let size = data.len() as u64;
        let mut wrong = Vec::new();
        for (case, window, grow_to, handles) in [
            (
                "the shared default",
                16,
                Some(SFTP_READAHEAD_DEFAULT_WINDOW),
                SFTP_READAHEAD_DEFAULT_WINDOW,
            ),
            ("a window that was asked for", 8, None, 8),
        ] {
            let server = ReadCappingServer::new(&data, 32 * 1024, false);
            let max_open = Arc::clone(&server.max_open);
            let provider = server.serve().await;
            let got = readahead_into_file(&provider, size, window, grow_to)
                .await
                .unwrap_or_else(|e| panic!("{case}: {e:?}"));
            if got != data {
                wrong.push(format!("{case}: the bytes differ"));
            }
            let open = max_open.load(std::sync::atomic::Ordering::SeqCst);
            if open != handles {
                wrong.push(format!(
                    "{case}: {open} handles kept {} KiB in flight, expected {handles} handles",
                    open * 32
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The handles a smaller read length asks for are opened after the first
    /// READ, and a server that will not open them leaves the read-ahead with
    /// the handles it already has: the range finishes, and the bytes the first
    /// READ brought are kept.
    #[tokio::test]
    async fn a_readahead_goes_on_with_the_handles_it_has_when_the_server_refuses_more() {
        let data = pattern(9 * 1024 * 1024 + 4_321);
        let mut server = ReadCappingServer::new(&data, 32 * 1024, false);
        server.open_limit = Some(2);
        let max_open = Arc::clone(&server.max_open);
        let provider = server.serve().await;
        let got = readahead_into_file(
            &provider,
            data.len() as u64,
            16,
            Some(SFTP_READAHEAD_DEFAULT_WINDOW),
        )
        .await
        .unwrap_or_else(|e| {
            panic!("the download failed when the server refused more handles: {e:?}")
        });
        assert!(got == data, "the downloaded bytes differ");
        assert!(max_open.load(std::sync::atomic::Ordering::SeqCst) <= 2);
    }

    /// Requested 37 of #1202, part (a). On a channel of its own the
    /// read-ahead sends every READ on one handle and keeps each reply in the
    /// buffer it arrived in, instead of one handle per READ in flight with a
    /// chunk allocated before the READ went out. The chunks are sized by the
    /// first reply as on the main session, and the handle is closed.
    #[tokio::test]
    async fn a_readahead_on_its_own_channel_reads_every_chunk_on_one_handle() {
        let data = pattern(3 * 1024 * 1024 + 12_345);
        let size = data.len() as u64;
        let mut wrong = Vec::new();
        for (case, cap, announce, first_cap, chunk) in [
            (
                "OpenSSH's read length",
                OPENSSH_MAX_WRITE,
                true,
                None,
                OPENSSH_MAX_WRITE,
            ),
            (
                "replies cut at 64 KiB, no limits stated",
                64 * 1024,
                false,
                None,
                64 * 1024,
            ),
            (
                "a first reply of 1000 bytes",
                OPENSSH_MAX_WRITE,
                true,
                Some(1000),
                32 * 1024,
            ),
        ] {
            let mut server = ReadCappingServer::new(&data, cap, announce);
            server.first_cap = first_cap;
            let reads = Arc::clone(&server.reads);
            let max_open = Arc::clone(&server.max_open);
            let live = server.live_handles();
            let (mut provider, opened) = server.serve_with_readahead_channel().await;
            let got = download_bytes(&mut provider)
                .await
                .unwrap_or_else(|e| panic!("{case}: {e:?}"));
            if got != data {
                wrong.push(format!("{case}: the downloaded bytes differ"));
            }
            if opened.load(Ordering::SeqCst) != 1 {
                wrong.push(format!(
                    "{case}: the read-ahead did not use its own channel"
                ));
            }
            let at_once = max_open.load(Ordering::SeqCst);
            if at_once != 1 {
                wrong.push(format!("{case}: {at_once} handles open at once, not one"));
            }
            if live.load(Ordering::SeqCst) != 0 {
                wrong.push(format!("{case}: a handle was left open"));
            }
            for &(offset, len) in reads.lock().expect("read log").iter() {
                let inside = offset > 0 && offset + u64::from(len) < size;
                if inside && len as usize != chunk {
                    wrong.push(format!(
                        "{case}: READ of {len} bytes at {offset}, chunks are {chunk} bytes"
                    ));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The channel is the connection's, not the download's: opened by the
    /// first read-ahead and used by the next.
    #[tokio::test]
    async fn the_readahead_channel_is_opened_once_per_connection() {
        let data = pattern(2 * 1024 * 1024 + 7);
        let server = ReadCappingServer::new(&data, OPENSSH_MAX_WRITE, true);
        let (mut provider, opened) = server.serve_with_readahead_channel().await;
        for round in 1..=2 {
            let got = download_bytes(&mut provider)
                .await
                .unwrap_or_else(|e| panic!("download {round}: {e:?}"));
            assert!(got == data, "download {round}: the bytes differ");
        }
        assert_eq!(opened.load(Ordering::SeqCst), 1);
    }

    /// A handle is an opaque token: a server may issue bytes that are not
    /// UTF-8, and only those exact bytes name the open file. russh-sftp 2.x
    /// decoded handles as lossy UTF-8, so such a server refused every READ and
    /// CLOSE. The server here accepts only a handle it issued, byte for byte,
    /// and not yet closed. Both paths must send it back unchanged and close
    /// every one: the read-ahead's own channel, and the main session's file
    /// handles when the server refuses that channel.
    #[tokio::test]
    async fn a_binary_handle_is_sent_back_byte_for_byte() {
        let data = pattern(2 * 1024 * 1024 + 7);
        for own_channel in [true, false] {
            let case = if own_channel {
                "read-ahead channel"
            } else {
                "main session"
            };
            let mut server = ReadCappingServer::new(&data, OPENSSH_MAX_WRITE, true);
            server.binary_handles = true;
            let live = server.live_handles();
            let (mut provider, opened) = if own_channel {
                server.serve_with_readahead_channel().await
            } else {
                let mut provider = server.serve().await;
                let asked = Arc::new(AtomicU64::new(0));
                let counted = Arc::clone(&asked);
                provider.readahead_opener = Some(Arc::new(move || {
                    counted.fetch_add(1, Ordering::SeqCst);
                    Box::pin(async {
                        Err(ProviderError::ServerError(
                            "administratively prohibited".to_string(),
                        ))
                    })
                }));
                (provider, asked)
            };
            let got = download_bytes(&mut provider)
                .await
                .unwrap_or_else(|e| panic!("{case}: download over binary handles: {e:?}"));
            assert!(got == data, "{case}: the bytes differ");
            assert_eq!(opened.load(Ordering::SeqCst), 1, "{case}: channel asked");
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while live.load(Ordering::SeqCst) != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{case}: a binary handle was left open"));
        }
    }

    /// A server may refuse a second channel (sshd's `MaxSessions 1`). The
    /// read-ahead then reads on the main session's handles, as before its own
    /// channel, and the refusal is asked once per connection.
    #[tokio::test]
    async fn a_server_that_refuses_the_readahead_channel_is_read_on_the_main_session() {
        let data = pattern(2 * 1024 * 1024 + 7);
        let server = ReadCappingServer::new(&data, OPENSSH_MAX_WRITE, true);
        let max_open = Arc::clone(&server.max_open);
        let mut provider = server.serve().await;
        let asked = Arc::new(AtomicU64::new(0));
        let counted = Arc::clone(&asked);
        provider.readahead_opener = Some(Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Err(ProviderError::ServerError(
                    "administratively prohibited".to_string(),
                ))
            })
        }));
        for round in 1..=2 {
            let got = download_bytes(&mut provider)
                .await
                .unwrap_or_else(|e| panic!("download {round}: {e:?}"));
            assert!(got == data, "download {round}: the bytes differ");
        }
        assert_eq!(
            asked.load(Ordering::SeqCst),
            1,
            "the refusal was asked again"
        );
        assert!(
            max_open.load(Ordering::SeqCst) > 1,
            "the read-ahead did not read on the main session's handles"
        );
    }

    /// A channel that could not be opened in time is not a refusal: the next
    /// read-ahead asks again, and reads on its own channel once it opens.
    #[tokio::test]
    async fn a_transient_channel_failure_is_asked_again() {
        let data = pattern(2 * 1024 * 1024 + 7);
        let server = ReadCappingServer::new(&data, OPENSSH_MAX_WRITE, true);
        let template = server.clone();
        let max_open = Arc::clone(&server.max_open);
        let mut provider = server.serve().await;
        let asked = Arc::new(AtomicU64::new(0));
        let counted = Arc::clone(&asked);
        provider.readahead_opener = Some(Arc::new(move || {
            let round = counted.fetch_add(1, Ordering::SeqCst);
            let server = template.clone();
            Box::pin(async move {
                if round == 0 {
                    return Err(ProviderError::Timeout);
                }
                let (client, end) = tokio::io::duplex(1 << 20);
                russh_sftp::server::run(end, server).await;
                ReadaheadSession::open(client)
                    .await
                    .map_err(|e| ProviderError::ConnectionFailed(e.to_string()))
            })
        }));
        for round in 1..=2 {
            let got = download_bytes(&mut provider)
                .await
                .unwrap_or_else(|e| panic!("download {round}: {e:?}"));
            assert!(got == data, "download {round}: the bytes differ");
        }
        assert_eq!(
            asked.load(Ordering::SeqCst),
            2,
            "a timeout was remembered as a refusal"
        );
        assert!(
            max_open.load(Ordering::SeqCst) > 1,
            "the first download did not fall back"
        );
    }

    /// A file shorter than the range is refused, as on the main session, and
    /// the shared handle is closed before the error returns.
    #[tokio::test]
    async fn a_readahead_on_its_own_channel_refuses_a_short_file_and_closes_its_handle() {
        let data = pattern(2 * 1024 * 1024 + 7);
        let server = ReadCappingServer::new(&data, OPENSSH_MAX_WRITE, true);
        let live = server.live_handles();
        let (provider, _) = server.serve_with_readahead_channel().await;
        let refused = readahead_into_file(&provider, data.len() as u64 + 5_000, 8, None).await;
        match refused {
            Err(ProviderError::TransferFailed(message)) => {
                assert!(message.contains("Short read"), "{message}")
            }
            other => panic!("a short file was not refused: {other:?}"),
        }
        assert_eq!(live.load(Ordering::SeqCst), 0, "the handle was left open");
    }

    /// A write that fails mid-range ends the read-ahead with the handle closed.
    #[tokio::test]
    async fn a_failed_write_closes_the_readahead_channel_handle() {
        let data = pattern(2 * 1024 * 1024 + 7);
        let server = ReadCappingServer::new(&data, OPENSSH_MAX_WRITE, true);
        let live = server.live_handles();
        let (mut provider, _) = server.serve_with_readahead_channel().await;
        provider.fail_readahead_write.store(true, Ordering::SeqCst);
        assert!(download_bytes(&mut provider).await.is_err());
        assert_eq!(live.load(Ordering::SeqCst), 0, "the handle was left open");
    }

    /// A cancel that arrives while the shared handle is being opened waits for
    /// the OPEN's answer and closes what it opened: the channel outlives the
    /// transfer, so nothing else would.
    #[tokio::test]
    async fn a_cancel_during_the_open_closes_the_shared_handle() {
        let data = pattern(1024 * 1024);
        let server = ReadCappingServer::new(&data, OPENSSH_MAX_WRITE, true);
        let live = server.live_handles();
        let (provider, _) = server.serve_with_readahead_channel().await;
        let cancel = CancellationToken::new();
        cancel.cancel();
        let cancelled =
            readahead_into_file_until(&provider, data.len() as u64, 8, None, &cancel).await;
        assert!(
            matches!(&cancelled, Err(e) if is_transfer_cancellation(e)),
            "{cancelled:?}"
        );
        assert_eq!(live.load(Ordering::SeqCst), 0, "the handle was left open");
    }

    const BUDGET_CHUNK: u32 = 256 * 1024;

    #[tokio::test]
    async fn oversized_raw_sftp_data_is_refused_and_releases_the_range_budget() {
        for (size, from) in [(1, 0), (3 * BUDGET_CHUNK as usize + 17, 1)] {
            let data = pattern(size);
            let mut server = ReadCappingServer::new(&data, OPENSSH_MAX_WRITE, true);
            server.oversize_from = Some(from);
            let live = server.live_handles();
            let (provider, _) = server.serve_with_readahead_channel().await;
            let budget = ReadaheadBudget::new(4 * BUDGET_CHUNK);
            let result = readahead_into_file_on(
                &provider,
                size as u64,
                8,
                &CancellationToken::new(),
                &budget,
                Arc::new(AtomicBool::new(false)),
                None,
            )
            .await;
            assert!(
                matches!(&result, Err(ProviderError::TransferFailed(message)) if message.contains("Oversized SFTP read response")),
                "{result:?}"
            );
            assert_eq!(
                budget.permits.available_permits(),
                (4 * BUDGET_CHUNK) as usize
            );
            assert_eq!(
                live.load(Ordering::SeqCst),
                0,
                "the raw handle was not closed"
            );
        }
    }

    #[tokio::test]
    async fn oversized_raw_sftp_data_never_replaces_the_download_destination() {
        let data = pattern(3 * 1024 * 1024 + 17);
        for from in [0, 1] {
            let mut server = ReadCappingServer::new(&data, OPENSSH_MAX_WRITE, true);
            server.oversize_from = Some(from);
            let (mut provider, _) = server.serve_with_readahead_channel().await;
            let directory = tempfile::tempdir().unwrap();
            let destination = directory.path().join("existing.bin");
            std::fs::write(&destination, b"keep old destination").unwrap();
            let result = provider
                .download("/down.bin", destination.to_str().unwrap(), None)
                .await;
            assert!(result.is_err(), "an oversized DATA response was accepted");
            assert_eq!(
                std::fs::read(&destination).unwrap(),
                b"keep old destination"
            );
        }
    }

    /// Every read-ahead of the process holds one budget: a READ takes its
    /// chunk's bytes before it is sent and gives them back once the chunk is
    /// written. A window of 8 under a budget of three chunks reads every byte,
    /// holds the three (the first READ and two readers, before the writer has
    /// written anything) and never more, and gives them all back. A budget
    /// smaller than one chunk still reads, one chunk at a time.
    #[tokio::test]
    async fn the_readahead_holds_no_more_than_its_budget_and_gives_it_back() {
        let data = pattern(5 * 1024 * 1024 + 99);
        let mut wrong = Vec::new();
        for (case, bytes, held_at_least) in [
            ("three chunks", 3 * BUDGET_CHUNK, 2 * BUDGET_CHUNK),
            ("half a chunk", BUDGET_CHUNK / 2, BUDGET_CHUNK / 2),
        ] {
            let server = ReadCappingServer::new(&data, OPENSSH_MAX_WRITE, true);
            let (provider, _) = server.serve_with_readahead_channel().await;
            let budget = ReadaheadBudget::new(bytes);
            let got = readahead_into_file_on(
                &provider,
                data.len() as u64,
                8,
                &CancellationToken::new(),
                &budget,
                Arc::new(AtomicBool::new(false)),
                None,
            )
            .await;
            let peak = budget.peak.load(Ordering::SeqCst);
            let back = budget.permits.available_permits();
            if !matches!(&got, Ok(bytes) if *bytes == data) {
                wrong.push(format!(
                    "{case}: the bytes were not read back ({:?})",
                    got.err()
                ));
            }
            if peak > bytes || peak < held_at_least {
                wrong.push(format!(
                    "{case}: held at most {peak} bytes of {bytes}, expected at least {held_at_least}"
                ));
            }
            if back != bytes as usize {
                wrong.push(format!("{case}: {back} of {bytes} bytes given back"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A read-ahead that ends early, on a write that fails or on a cancel,
    /// gives back every byte it held: the budget is the process's, and what a
    /// failed download kept would be missing for every download after it.
    #[tokio::test]
    async fn a_readahead_that_fails_or_is_cancelled_gives_its_budget_back() {
        let data = pattern(3 * 1024 * 1024 + 5);
        let mut wrong = Vec::new();
        for (case, fail, cancelled) in [("failed write", true, false), ("cancel", false, true)] {
            let server = ReadCappingServer::new(&data, OPENSSH_MAX_WRITE, true);
            let (provider, _) = server.serve_with_readahead_channel().await;
            let budget = ReadaheadBudget::new(4 * BUDGET_CHUNK);
            let cancel = CancellationToken::new();
            if cancelled {
                cancel.cancel();
            }
            let ended = readahead_into_file_on(
                &provider,
                data.len() as u64,
                8,
                &cancel,
                &budget,
                Arc::new(AtomicBool::new(fail)),
                None,
            )
            .await;
            if ended.is_ok() {
                wrong.push(format!("{case}: the read-ahead did not fail"));
            }
            let back = budget.permits.available_permits();
            if back != (4 * BUDGET_CHUNK) as usize {
                wrong.push(format!(
                    "{case}: {back} of {} bytes given back",
                    4 * BUDGET_CHUNK
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Two downloads holding one budget both finish: a reader waits only for
    /// bytes a write will give back, and the writers never wait for the
    /// budget, so neither download waits on the other for good.
    #[tokio::test]
    async fn parallel_readaheads_share_one_budget_and_both_finish() {
        let first = pattern(4 * 1024 * 1024 + 3);
        let second: Vec<u8> = pattern(3 * 1024 * 1024 + 11).into_iter().rev().collect();
        let (one, _) = ReadCappingServer::new(&first, OPENSSH_MAX_WRITE, true)
            .serve_with_readahead_channel()
            .await;
        let (two, _) = ReadCappingServer::new(&second, OPENSSH_MAX_WRITE, true)
            .serve_with_readahead_channel()
            .await;
        let budget = ReadaheadBudget::new(3 * BUDGET_CHUNK);
        let never = CancellationToken::new();
        let both = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            tokio::join!(
                readahead_into_file_on(
                    &one,
                    first.len() as u64,
                    8,
                    &never,
                    &budget,
                    Arc::new(AtomicBool::new(false)),
                    None,
                ),
                readahead_into_file_on(
                    &two,
                    second.len() as u64,
                    8,
                    &never,
                    &budget,
                    Arc::new(AtomicBool::new(false)),
                    None,
                ),
            )
        })
        .await
        .expect("two read-aheads on one budget waited on each other");
        assert!(
            matches!(&both.0, Ok(bytes) if *bytes == first),
            "{:?}",
            both.0.as_ref().err()
        );
        assert!(
            matches!(&both.1, Ok(bytes) if *bytes == second),
            "{:?}",
            both.1.as_ref().err()
        );
        assert!(budget.peak.load(Ordering::SeqCst) <= 3 * BUDGET_CHUNK);
        assert_eq!(
            budget.permits.available_permits(),
            (3 * BUDGET_CHUNK) as usize
        );
    }

    /// A transfer whose future is dropped (a task aborted) never reaches the
    /// awaited close: dropping the shared handle queues its CLOSE.
    #[tokio::test]
    async fn a_dropped_shared_handle_is_closed() {
        let data = pattern(64 * 1024);
        let server = ReadCappingServer::new(&data, OPENSSH_MAX_WRITE, true);
        let live = server.live_handles();
        let (provider, _) = server.serve_with_readahead_channel().await;
        let session = provider
            .readahead_session()
            .await
            .expect("read-ahead channel");
        let handle = RawReadHandle::open(&session, "/down.bin", &CancellationToken::new())
            .await
            .expect("open");
        assert_eq!(live.load(Ordering::SeqCst), 1);
        drop(handle);
        for _ in 0..200 {
            if live.load(Ordering::SeqCst) == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(
            live.load(Ordering::SeqCst),
            0,
            "a dropped handle stayed open"
        );
    }

    /// Takes at most `cap` bytes per write, as russh-sftp's `File` takes at
    /// most the session's write length, and keeps what it took.
    struct CappedWriter {
        cap: usize,
        lens: Vec<usize>,
        data: Vec<u8>,
    }

    impl tokio::io::AsyncWrite for CappedWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let n = buf.len().min(self.cap);
            self.lens.push(n);
            self.data.extend_from_slice(&buf[..n]);
            std::task::Poll::Ready(Ok(n))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// Whatever the buffer and the session's write length, the upload buffer
    /// sends only whole WRITEs until the last one, and the bytes arrive whole
    /// and in order. An empty file sends none.
    #[tokio::test]
    async fn the_upload_buffer_sends_whole_writes_until_the_last() {
        let source: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        let ended = CancellationToken::new();
        let mut wrong = Vec::new();
        for (buffer, cap, len) in [
            // The default against OpenSSH.
            (256 * 1024, OPENSSH_MAX_WRITE, source.len()),
            // `--buffer-size 2M`, and the 16 MiB cap.
            (2 * 1024 * 1024, OPENSSH_MAX_WRITE, source.len()),
            (16 * 1024 * 1024, OPENSSH_MAX_WRITE, source.len()),
            // A buffer under the write length: every WRITE is the buffer.
            (64 * 1024, OPENSSH_MAX_WRITE, source.len()),
            // Neither a multiple of the other.
            (250_000, 100_000, source.len()),
            (256 * 1024, OPENSSH_MAX_WRITE, 0),
        ] {
            let mut local = &source[..len];
            let mut remote = CappedWriter {
                cap,
                lens: Vec::new(),
                data: Vec::new(),
            };
            let mut pending = SftpWriteBuffer::new(buffer);
            loop {
                pending.refill(&mut local).await.expect("read");
                if pending.is_done() {
                    break;
                }
                pending
                    .write_next(&mut remote, &ended)
                    .await
                    .expect("write");
            }
            let whole = buffer.min(cap);
            let before_last = remote.lens.split_last().map_or(&[][..], |(_, rest)| rest);
            let short: Vec<_> = before_last.iter().filter(|&&n| n != whole).collect();
            if !short.is_empty() {
                wrong.push(format!(
                    "buffer {buffer}, write length {cap}: {} short WRITEs before the last",
                    short.len()
                ));
            }
            if remote.data != source[..len] {
                wrong.push(format!(
                    "buffer {buffer}, write length {cap}: the bytes differ"
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A request timeout on the way into or out of the remote file fails the
    /// upload (exit 4) instead of reporting a limit with nothing failed (exit
    /// 8): the CREATE, the OPEN of a resume or the CLOSE may have reached the
    /// server and left a 0-byte or partial file. The server here stays and
    /// never answers the request, so russh-sftp's own 10 s is what ends it.
    #[tokio::test(start_paused = true)]
    async fn a_request_timeout_while_writing_a_remote_file_fails_the_transfer() {
        let mut wrong = Vec::new();
        for (case, at) in [
            ("upload create", GoAwayAt::OpenUnanswered),
            ("upload close", GoAwayAt::CloseUnanswered),
            ("resume open", GoAwayAt::OpenUnanswered),
            ("resume close", GoAwayAt::CloseUnanswered),
        ] {
            let mut provider =
                provider_on_a_server_that_goes_away(at, vec![7u8; 1024 * 1024]).await;
            let dir = tempfile::tempdir().expect("tempdir");
            let local = local_file(&dir, 2 * 1024 * 1024);
            let outcome = tokio::time::timeout(GONE_SERVER_BOUND * 4, async {
                if case.starts_with("resume") {
                    provider
                        .resume_upload(&local, "/f.bin", 1024 * 1024, None)
                        .await
                } else {
                    provider.upload(&local, "/f.bin", None).await
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{case}: hung"));
            match outcome {
                Err(ProviderError::TransferFailed(message))
                    if message.contains("timeout") && message.contains("may be incomplete") => {}
                other => wrong.push(format!("{case}: {other:?}")),
            }
        }
        assert!(
            wrong.is_empty(),
            "a timeout that fails an upload is a failed transfer: {wrong:#?}"
        );
    }

    /// The requests around a transfer race the end of the transport too. An
    /// OPEN (a capped download's, an upload's create, a resume's, the one a
    /// small download sends next to its STAT), a SETSTAT (chmod), a REALPATH
    /// (the keepalive) and the symlink check of a stat, each in flight when
    /// the server goes away, fail at once as a lost connection. They waited
    /// out russh-sftp's 10 s and ended as a timeout, and the stat reported
    /// the entry as if the check had answered.
    #[tokio::test(start_paused = true)]
    async fn requests_in_flight_fail_at_once_when_the_server_goes_away() {
        let mut wrong = Vec::new();
        for case in [
            "capped",
            "hinted",
            "upload",
            "resume",
            "chmod",
            "keepalive",
            "stat",
        ] {
            let at = match case {
                "chmod" => GoAwayAt::SetStat,
                "keepalive" => GoAwayAt::RealPath,
                "stat" => GoAwayAt::Stat(2),
                _ => GoAwayAt::Open,
            };
            let mut provider =
                provider_on_a_server_that_goes_away(at, vec![7u8; 1024 * 1024]).await;
            let dir = tempfile::tempdir().expect("tempdir");
            let local = local_file(&dir, 2 * 1024 * 1024);
            let down = dir.path().join("down.bin").to_string_lossy().into_owned();
            let started = tokio::time::Instant::now();
            let outcome = tokio::time::timeout(GONE_SERVER_BOUND * 4, async {
                match case {
                    "capped" => provider
                        .download_to_bytes_capped("/f.bin", 4 * 1024 * 1024)
                        .await
                        .map(|_| ()),
                    "hinted" => {
                        provider
                            .download_with_size_hint("/f.bin", &down, Some(1024), None)
                            .await
                    }
                    "upload" => provider.upload(&local, "/f.bin", None).await,
                    "resume" => {
                        provider
                            .resume_upload(&local, "/f.bin", 1024 * 1024, None)
                            .await
                    }
                    "chmod" => provider.chmod("/f.bin", 0o644).await,
                    "keepalive" => provider.keep_alive().await,
                    _ => provider.stat("/f.bin").await.map(|_| ()),
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{case}: hung"));
            let took = started.elapsed();
            let lost = matches!(&outcome, Err(err) if err.is_connection_lost());
            if !lost || took >= std::time::Duration::from_secs(5) {
                wrong.push(format!("{case}: {outcome:?} after {took:?}"));
            }
        }
        assert!(
            wrong.is_empty(),
            "a lost connection at once, not a timeout 10 s later: {wrong:#?}"
        );
    }

    /// CodeRabbit CLI on #1666: the native delta channel resolves a relative
    /// name against the login folder, this session against its working
    /// directory. The path handed to both is the one this session reads: the
    /// working directory, never the home, with the folder as the server's
    /// realpath names it.
    #[tokio::test]
    async fn a_relative_remote_path_resolves_against_the_session_folder() {
        let mut provider =
            provider_on_a_server_that_goes_away(GoAwayAt::OpenUnanswered, Vec::new()).await;
        provider.current_dir = "/work".to_string();
        provider.home_dir = "/home/u".to_string();
        assert_eq!(
            provider.server_absolute_path("report.bin").await.unwrap(),
            "/work/report.bin"
        );
        assert_eq!(
            provider
                .server_absolute_path("sub/report.bin")
                .await
                .unwrap(),
            "/work/sub/report.bin"
        );
        assert_eq!(
            provider
                .server_absolute_path("/abs/report.bin")
                .await
                .unwrap(),
            "/abs/report.bin"
        );
        assert!(provider.server_absolute_path(".").await.is_err());
    }

    /// Only a cancellation counts as one: a real error whose text merely
    /// contains the word (a path such as `/data/cancelled/x.bin`) is the
    /// cause, and it is reported over the cancellations it caused.
    #[test]
    fn a_reader_error_that_names_a_cancelled_path_is_the_cause() {
        let cancelled = || {
            Err(ProviderError::TransferFailed(
                "Transfer cancelled by user".to_string(),
            ))
        };
        let real = || {
            Err(ProviderError::TransferFailed(
                "Read error (pipeline): Failure: /data/cancelled/x.bin".to_string(),
            ))
        };
        let picked = first_reader_cause(vec![cancelled(), real()]);
        assert!(
            matches!(&picked, Err(ProviderError::TransferFailed(m)) if m.contains("/data/cancelled/")),
            "{picked:?}"
        );
        let picked = first_reader_cause(vec![Err(ProviderError::Cancelled), real()]);
        assert!(
            matches!(&picked, Err(ProviderError::TransferFailed(m)) if m.contains("/data/cancelled/")),
            "{picked:?}"
        );
    }

    /// A listing whose follow-ups (the STAT of entries sent without
    /// attributes, the symlink checks) are cut by the end of the transport is
    /// a lost connection, not a listing: the follow-ups' errors are dropped
    /// on purpose, and the entries they would have completed came back as
    /// plain files with no mode, as if the listing had worked.
    #[tokio::test(start_paused = true)]
    async fn a_listing_whose_follow_ups_are_cut_is_a_lost_connection() {
        let mut provider =
            provider_on_a_server_that_goes_away(GoAwayAt::ListFollowUp, Vec::new()).await;
        let outcome = tokio::time::timeout(GONE_SERVER_BOUND * 4, provider.list("/"))
            .await
            .expect("the listing hung");
        assert!(
            matches!(&outcome, Err(err) if err.is_connection_lost()),
            "{outcome:?}"
        );
    }

    /// `find` skips a folder it cannot read, but not a transport that ended
    /// in the middle of the walk: that is a lost connection, where it
    /// returned what it had found so far as the whole result.
    #[tokio::test(start_paused = true)]
    async fn a_find_cut_by_the_transport_is_a_lost_connection() {
        let mut provider =
            provider_on_a_server_that_goes_away(GoAwayAt::OpenDirAt(2), Vec::new()).await;
        let outcome = tokio::time::timeout(GONE_SERVER_BOUND * 4, provider.find("/", "*"))
            .await
            .expect("the find hung");
        assert!(
            matches!(&outcome, Err(err) if err.is_connection_lost()),
            "{outcome:?}"
        );
    }

    /// What the download's STAT reads of `data` modified at `mtime`: the
    /// version a part of it records.
    fn sftp_version(data: &[u8], mtime: u32) -> RangeSourceFingerprint {
        let attrs = russh_sftp::protocol::FileAttributes {
            size: Some(data.len() as u64),
            permissions: Some(0o100644),
            atime: Some(mtime),
            mtime: Some(mtime),
            ..Default::default()
        };
        RangeSourceFingerprint::of(&SftpProvider::metadata_to_entry(
            String::new(),
            "/down.bin".to_string(),
            &attrs,
        ))
    }

    /// Download `/down.bin` from a server holding `data` modified at
    /// `mtime`, over a part `part` of `recorded`, and tell what landed and
    /// the offsets read.
    async fn download_over_a_part(
        data: &[u8],
        mtime: u32,
        recorded: &RangeSourceFingerprint,
        part: &[u8],
    ) -> (Vec<u8>, Vec<u64>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("down.bin");
        let local = local.to_string_lossy().into_owned();
        let mut server = ReadCappingServer::new(data, 64 * 1024, false);
        server.mtime = Some(mtime);
        let reads = Arc::clone(&server.reads);
        let mut provider = server.serve().await;
        let provenance = super::super::atomic_write::ResumeSource::new(
            "sftp",
            &format!("{}:{}", provider.config.host, provider.config.port),
            &provider.config.username,
            "/down.bin",
        );
        let mut left = super::super::atomic_write::ResumableFile::open_for_source(
            &local,
            recorded,
            &provenance,
            false,
        )
        .await
        .expect("part");
        left.write_all(part).await.expect("part bytes");
        drop(left);
        provider
            .download("/down.bin", &local, None)
            .await
            .expect("download");
        let offsets = reads
            .lock()
            .expect("read log")
            .iter()
            .map(|r| r.0)
            .collect();
        (std::fs::read(&local).expect("downloaded file"), offsets)
    }

    /// Requested 16 of #1202. SFTP downloads keep their part and go on from
    /// it on the next download, GUI included. They did so against whatever
    /// the server held by then: a file replaced in the meantime came out as
    /// the old part joined to the new tail, and a part already as long as
    /// the new file was published without a byte read.
    #[tokio::test]
    async fn sftp_does_not_resume_another_sources_equal_version() {
        let original = pattern(4000);
        let mut current = original.clone();
        current[..300].iter_mut().for_each(|byte| *byte ^= 0x55);
        let mtime = 1_700_000_000;
        let version = sftp_version(&original, mtime);
        for changed in ["path", "account", "port"] {
            for kept in [1000, original.len()] {
                let dir = tempfile::tempdir().unwrap();
                let local = dir.path().join("target");
                let path = local.to_str().unwrap();
                let mut server = ReadCappingServer::new(&current, 64 * 1024, false);
                server.mtime = Some(mtime);
                let reads = Arc::clone(&server.reads);
                let mut provider = server.serve().await;
                let port = if changed == "port" {
                    0
                } else {
                    provider.config.port
                };
                let source = super::super::atomic_write::ResumeSource::new(
                    "sftp",
                    &format!("{}:{port}", provider.config.host),
                    if changed == "account" {
                        "another-account"
                    } else {
                        &provider.config.username
                    },
                    if changed == "path" {
                        "/another.bin"
                    } else {
                        "/down.bin"
                    },
                );
                let mut part = super::super::atomic_write::ResumableFile::open_for_source(
                    path, &version, &source, false,
                )
                .await
                .unwrap();
                part.write_all(&original[..kept]).await.unwrap();
                part.file_mut().flush().await.unwrap();
                drop(part);
                provider.download("/down.bin", path, None).await.unwrap();
                assert_eq!(
                    std::fs::read(path).unwrap(),
                    current,
                    "{changed}, kept={kept}"
                );
                assert!(
                    reads.lock().unwrap().iter().any(|read| read.0 == 0),
                    "{changed}, kept={kept}: no fresh read"
                );
            }
        }
    }

    #[tokio::test]
    async fn an_sftp_part_goes_on_only_against_its_own_version() {
        let v1 = pattern(4000);
        let mut v2 = v1.clone();
        v2[100..200].iter_mut().for_each(|b| *b ^= 0x55);
        let at_v1 = 1_700_000_000;
        let at_v2 = 1_700_000_100;
        let recorded = sftp_version(&v1, at_v1);

        let (landed, reads) = download_over_a_part(&v1, at_v1, &recorded, &v1[..1000]).await;
        assert!(landed == v1, "a wrong file landed");
        assert!(
            reads.iter().all(|&offset| offset >= 1000),
            "a part of the same version was read again: {reads:?}"
        );

        let (landed, reads) = download_over_a_part(&v1, at_v1, &recorded, &v1).await;
        assert!(landed == v1, "a wrong file landed");
        assert!(
            reads.is_empty(),
            "a whole part of the same version was read again"
        );

        let (landed, _) = download_over_a_part(&v2, at_v2, &recorded, &v1[..1000]).await;
        assert!(landed == v2, "two versions were joined");

        let (landed, _) = download_over_a_part(&v2, at_v2, &recorded, &v1).await;
        assert!(landed == v2, "the old version was published unread");
    }

    #[tokio::test]
    async fn ssh_login_dropped_during_kex_closes_socket_and_task() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (exchanging, reached) = tokio::sync::oneshot::channel();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let peer_closed = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(b"SSH-2.0-OpenSSH_8.9\r\n").await.unwrap();
            stream.flush().await.unwrap();
            // Its greeting and, after the line, its key exchange.
            let mut received = Vec::new();
            while !received
                .iter()
                .position(|byte| *byte == b'\n')
                .is_some_and(|end| received.len() > end + 1)
            {
                assert!(
                    stream.read_buf(&mut received).await.unwrap() > 0,
                    "the client left before the key exchange"
                );
            }
            let _ = exchanging.send(());
            let close = async { while matches!(stream.read_buf(&mut received).await, Ok(1..)) {} };
            tokio::time::timeout(std::time::Duration::from_secs(5), close)
                .await
                .is_ok()
        });

        let config = SftpConfig {
            host: "127.0.0.1".to_string(),
            port,
            username: "test".to_string(),
            password: Some(secrecy::SecretString::from("pw".to_string())),
            private_key_path: None,
            key_passphrase: None,
            timeout_secs: 30,
            initial_path: None,
            trust_unknown_hosts: true,
        };
        // The login is dropped once the peer has read its key exchange.
        tokio::select! {
            _ = ssh_login_pinned(
                &config,
                false,
                Arc::new(std::sync::OnceLock::new()),
                Arc::new(std::sync::OnceLock::new()),
                Arc::new(std::sync::OnceLock::new()),
            ) => panic!("a stalled key exchange must not end the login"),
            signal = reached => signal.unwrap(),
        }
        assert!(
            peer_closed.await.unwrap(),
            "peer socket must close promptly when ssh_login_pinned is dropped during KEX"
        );
    }
}
