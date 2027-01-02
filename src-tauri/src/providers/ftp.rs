//! FTP Storage Provider
//!
//! Implementation of the StorageProvider trait for FTP and FTPS protocols.
//! Uses the suppaftp crate for FTP operations.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use async_trait::async_trait;
use globset::GlobBuilder;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use suppaftp::tokio::{
    AsyncDataStream, AsyncRustlsConnector, AsyncRustlsStream, AsyncTlsConnector,
    ImplAsyncFtpStream, TokioTlsStream, TransferStream,
};
use suppaftp::types::FileType;
use suppaftp::{FtpError, Status};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

/// The data connection of one transfer. It finishes itself: `finish()` closes
/// it (TLS `close_notify`, then FIN) and reads the completion reply on the
/// control channel.
type FtpTransfer = TransferStream<FtpsStream>;

/// The control connection, plain or over TLS.
type FtpControl = ImplAsyncFtpStream<FtpsStream>;

/// Choose from the connected peer, including when a hostname resolves to
/// both families. PASV cannot describe an IPv6 endpoint.
pub(crate) async fn configure_passive<T: TokioTlsStream + Send>(
    stream: &mut ImplAsyncFtpStream<T>,
    trust_pasv_address: bool,
) {
    stream.set_passive_nat_workaround(!trust_pasv_address);
    let peer = stream.get_ref().await.peer_addr();
    if matches!(peer, Ok(std::net::SocketAddr::V6(a)) if a.ip().to_ipv4_mapped().is_none()) {
        stream.set_mode(suppaftp::Mode::ExtendedPassive);
    }
}

/// suppaftp's rustls stream, except that a TLS close that fails is kept
/// aside instead of returned.
///
/// suppaftp's `finish` closes the data connection, reads the server's reply,
/// and for an upload returns a failed close ahead of the reply. A server that
/// refuses the file once it has the data (`552`) and resets the data
/// connection makes our close_notify fail with a reset or a broken pipe: that
/// failure came back instead of the `552`, and the stale-session check reads
/// those words as a session to redial, so `upload` sent the refused file a
/// second time. With the failure kept here, `finish` returns the reply, and
/// [`DataChannel::close_upload`] reports the kept failure only when the reply
/// confirmed the file, which is what `finish` did on its own. A download
/// never reported a failed close, and still does not.
#[derive(Debug)]
struct FtpsStream {
    inner: AsyncRustlsStream,
    close_failure: Arc<std::sync::Mutex<Option<std::io::Error>>>,
}

impl FtpsStream {
    /// The slot where the data connection of `transfer` keeps a failed TLS
    /// close; `None` for a plain connection, whose close `finish` reports as
    /// before (a close after a reset is Ok there, and the reply is read).
    fn close_failure_of(
        transfer: &FtpTransfer,
    ) -> Option<Arc<std::sync::Mutex<Option<std::io::Error>>>> {
        match transfer.get_ref() {
            AsyncDataStream::Ssl(tls) => Some(Arc::clone(&tls.close_failure)),
            AsyncDataStream::Tcp(_) => None,
        }
    }
}

impl tokio::io::AsyncRead for FtpsStream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for FtpsStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        match std::pin::Pin::new(&mut this.inner).poll_shutdown(cx) {
            std::task::Poll::Ready(Err(failure)) => {
                *this
                    .close_failure
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(failure);
                std::task::Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

impl TokioTlsStream for FtpsStream {
    type InnerStream = <AsyncRustlsStream as TokioTlsStream>::InnerStream;

    fn tcp_stream(self) -> suppaftp::FtpResult<tokio::net::TcpStream> {
        self.inner.tcp_stream()
    }

    fn get_ref(&self) -> &tokio::net::TcpStream {
        self.inner.get_ref()
    }

    fn mut_ref(&mut self) -> &mut Self::InnerStream {
        self.inner.mut_ref()
    }
}

/// The rustls connector, handing out [`FtpsStream`]s.
#[derive(Debug)]
struct FtpsConnector(AsyncRustlsConnector);

#[async_trait]
impl AsyncTlsConnector for FtpsConnector {
    type Stream = FtpsStream;

    async fn connect(
        &self,
        domain: &str,
        stream: tokio::net::TcpStream,
    ) -> suppaftp::FtpResult<FtpsStream> {
        let inner = self.0.connect(domain, stream).await?;
        Ok(FtpsStream {
            inner,
            close_failure: Arc::default(),
        })
    }
}

use super::checksum_matrix;
use super::ftp_listing::ListingUse;
use super::ftp_site;
use super::multi_thread::{
    parallel_refused, range_source_changed_through, read_range_source_through,
    report_download_fallback, run_concurrent_range_download, settle_range_attempt, source_changed,
    ConcurrentRangeConfig, ConcurrentRangeOutcome, RangeMark, SegmentedRun, SegmentedTemp,
};
use super::{
    ChecksumCapability, FtpConfig, FtpTlsMode, ProviderError, ProviderTransferExecutorKind,
    ProviderType, RemoteEntry, StorageProvider,
};

/// Hard cap on intra-file FTP range streams (PD-FTP-1), mirroring the SFTP
/// `MULTI_THREAD_MAX_STREAMS`. Each stream is a full independent FTP
/// control+data connection re-dialled from the retained connection spec, so
/// the cap stays conservative; the live benchmark says where it pays.
const FTP_MULTI_THREAD_MAX_STREAMS: usize = 16;

/// Default intra-file cutoff: below this a single FTP stream beats paying N
/// control-connection handshakes. Matches the SFTP/S3 default (250 MiB) so
/// `--multi-thread-cutoff` behaves identically across backends.
const FTP_MULTI_THREAD_CUTOFF_DEFAULT: u64 = 250 * 1024 * 1024;
/// Lower bound `set_multi_thread_download` enforces on the cutoff, also
/// exposed through `multi_thread_cutoff_floor` so the batch executor
/// applies the same bound as the single-file path.
const FTP_MULTI_THREAD_CUTOFF_FLOOR: u64 = 1024 * 1024;

/// Per-range streaming read buffer. The generic `read_range` allocates the
/// whole window; the intra-file path streams in fixed chunks so a multi-MiB
/// window never buffers itself in RAM per worker.
const FTP_RANGE_READ_CHUNK: usize = 256 * 1024;

/// Default single-stream transfer buffer. The previous 8 KiB default made
/// TLS record churn dominate the FTPS 1-channel path; the 2026-07-23 buffer
/// A/B (docs/dev/benchmarks/2026-07-23_ftp-presets-matrix, 3 interleaved
/// reps per size on the lab FTPS profile) measured 64 KiB at a 89.7 s median
/// vs 130.8 s for 8 KiB and 112.4 s for 256 KiB on the same 1 GiB object,
/// with the tightest spread. `--buffer-size` still overrides this.
const FTP_DOWNLOAD_BUFFER_DEFAULT: usize = 64 * 1024;

/// FTP/FTPS Storage Provider
pub struct FtpProvider {
    config: FtpConfig,
    /// What this session and its transfer workers listed, in the record of the
    /// rows a listing could not read.
    listing_session: super::ftp_listing::ListingSession,
    stream: Option<FtpControl>,
    current_path: String,
    /// Whether server supports MLSD/MLST (RFC 3659)
    mlsd_supported: bool,
    // Whether the server specifically advertises the control-only MLST verb.
    // Some compatible servers advertise MLSD alone; probing those with MLST
    // must not turn a working listing into a hard failure.
    mlst_supported: bool,
    /// Once MLSD proves unreliable, keep using LIST for the lifetime of this provider.
    mlsd_broken: bool,
    /// Whether server supports MFMT (RFC 3659) for setting remote file mtime
    mfmt_supported: bool,
    /// Remote digest commands the server advertised in FEAT, and the
    /// algorithm `HASH` has selected on this session.
    hash: FtpHashSupport,
    /// Set to true if ExplicitIfAvailable mode fell back to plaintext
    pub tls_downgraded: bool,
    /// Buffer size for download/upload (default: 8 KB)
    buffer_size: usize,
    /// Connection spec retained after `connect()` so the shared transfer
    /// engine can re-dial N independent FTP connections for intra-file
    /// parallelism (PD-FTP-1, the FTP mirror of PD-SFTP-1/2). `FtpConfig`
    /// already holds the password as `SecretString` for the provider's
    /// lifetime: this is the security posture the FTP session pool already
    /// ships. `Some` once captured at a successful `connect()`, or carried
    /// by a `clone_for_transfer()` worker that has not dialled yet.
    connection_spec: Option<FtpConfig>,
    /// Intra-file parallel streams (PD-FTP-1). `1` (default) keeps the
    /// single-stream path the only behaviour; `>= 2` splits files at/above
    /// `multi_thread_cutoff` into N concurrent REST+RETR ranges over N
    /// independent connections. Set via `set_multi_thread_download`
    /// (CLI `--multi-thread-streams`).
    multi_thread_streams: usize,
    /// What the last `download` read, see `DownloadTime`.
    download_time: super::multi_thread::DownloadTime,
    /// The caller saw a refusal: the next `download` reads a moved object.
    expects_moved_source: bool,
    /// File size at/above which intra-file parallelism engages.
    multi_thread_cutoff: u64,
    /// Whether this provider ever had a session. A redial by
    /// `ensure_connected` puts a session that was dropped back in its
    /// directory; a pool worker that never dialled has none to go back to.
    has_dialled: bool,
    /// A redial could not enter this session's folder again (it was removed
    /// or renamed meanwhile): the session is closed and `current_path` still
    /// names that folder. No transfer redials into it again; a `cd` to an
    /// absolute folder or a `cd_up` opens a session in its own target, and a
    /// new `connect` starts over. Set only by
    /// [`Self::restore_working_directory`].
    folder_lost: bool,
    /// The folder a redial owes the caller: set before the redial's
    /// `connect` overwrites `current_path` with the login folder, cleared once
    /// the session stands in that folder again or is closed as
    /// [`Self::folder_lost`]. A redial cancelled in between (a dropped
    /// future during its `CWD` or `PWD`) leaves it set; the cancel also marks
    /// the session [`Self::abandoned_command`], so the next command redials,
    /// and that redial restores this folder, whatever `current_path` says,
    /// instead of the login folder. An explicit `disconnect` forgets it.
    owed_folder: Option<String>,
    /// The server answered `REST` with 502 or 504: it cannot restart a
    /// transfer at all. Learnt once and kept for the session, because
    /// suppaftp 13.1.0 sends `REST` only after PASV, so every further attempt
    /// at an offset would open a passive connection just to be refused again.
    /// With it set, a resume starts again from byte 0, a download takes one
    /// stream, and a range past byte 0 is `NotSupported` without a command.
    restart_unsupported: bool,
    /// A command that owes a reply on the control channel was given up before
    /// the reply came: `list`, `pwd`, `cd` or `cd_up` started and its future
    /// was dropped, which is what a Cancel of the foreground listing does
    /// (`run_cancellable_listing`), and what any timeout around one of them
    /// does. The [`AbandonGuard`] of a dropped command sets it. FTP replies
    /// carry no command identifier: on a channel left like this, the reply to
    /// the next command, `QUIT` included, can be the abandoned command's own.
    /// So the next command redials ([`Self::redial_if_a_reply_is_pending`])
    /// and `disconnect` closes without QUIT; a new control connection clears it.
    ///
    /// Two commands that return set it too, for the same redial: `restore_cwd`
    /// when it could not go back to the session's folder, and `read_range`
    /// when it closed the session it ran on. An explicit `disconnect` clears
    /// it, so a session the user closed stays closed.
    abandoned_command: Arc<AtomicBool>,
    /// The last listing held rows that could not be read.
    listing_has_gaps: bool,
    /// The directory the server put the session in right after login, read
    /// with `PWD` before `initial_path` moves it. FTP has no reliable `~`, so
    /// this is the only certain login folder: a relative `initial_path` and a
    /// `~/...` scope both anchor under it. `None` when that `PWD` failed (the
    /// connect does not fail for it) or before the first connect.
    login_folder: Option<String>,
}

/// The error for a server that did not accept the explicit TLS upgrade, the
/// same in every mode that asks for it. The upgrade runs before `login`, so the
/// connection stops before the user name and password are sent (CodeRabbit on
/// #1524).
/// A `PWD` reply as the session keeps it. A path that starts with `/` is a
/// POSIX one and is kept as the server spells it: there a `\` is a
/// character of a folder name, and read as a separator it named another
/// folder (`/home/a\b` as `/home/a/b`). Any other reply is a Windows-style
/// path, whose backslashes are separators.
fn server_path(reply: String) -> String {
    if reply.starts_with('/') {
        reply
    } else {
        reply.replace('\\', "/")
    }
}

/// Whether `path` names the same folder from whatever folder the session
/// stands in: a POSIX absolute path, or a drive-qualified one (`C:/x`, as
/// [`server_path`] writes a Windows reply). Only such a folder can be
/// entered again with a `CWD`: a relative one (`home/u`, from a server whose
/// `PWD` answers relative paths) is resolved from where the server stands
/// now, and names another folder.
pub(crate) fn names_one_folder(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.starts_with('/')
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\'))
}

/// The folder a `CWD` or `CDUP` entered: the server's `PWD`, read as
/// [`server_path`] reads it. When the server does not answer, a request that
/// names one folder ([`names_one_folder`]) names the folder entered; a
/// relative one or a parent step (`None`) does not, and the change fails
/// rather than record a folder the session may not be in.
fn folder_entered(
    reported: Result<String, impl std::fmt::Display>,
    requested: Option<&str>,
) -> Result<String, ProviderError> {
    match (reported, requested) {
        (Ok(reply), _) => Ok(server_path(reply)),
        (Err(_), Some(path)) if names_one_folder(path) => Ok(path.to_string()),
        (Err(e), _) => Err(ProviderError::ServerError(format!(
            "changed directory, but the server did not report the folder entered: {e}"
        ))),
    }
}

fn tls_upgrade_refused(error: impl std::fmt::Display) -> ProviderError {
    ProviderError::ConnectionFailed(format!(
        "TLS upgrade failed: {error}. The server did not accept explicit TLS, so the \
         connection stopped before login and no credentials were sent. To connect \
         without encryption on purpose, set the profile's encryption to None in the \
         connection form, or pass --tls none to the CLI."
    ))
}

impl FtpProvider {
    /// Create a new FTP provider with the given configuration
    pub fn new(config: FtpConfig) -> Self {
        Self {
            config,
            listing_session: Default::default(),
            stream: None,
            current_path: "/".to_string(),
            mlsd_supported: false,
            mlst_supported: false,
            mlsd_broken: false,
            mfmt_supported: false,
            hash: FtpHashSupport::default(),
            tls_downgraded: false,
            buffer_size: FTP_DOWNLOAD_BUFFER_DEFAULT,
            connection_spec: None,
            download_time: Default::default(),
            expects_moved_source: false,
            multi_thread_streams: 1,
            multi_thread_cutoff: FTP_MULTI_THREAD_CUTOFF_DEFAULT,
            has_dialled: false,
            folder_lost: false,
            owed_folder: None,
            restart_unsupported: false,
            abandoned_command: Arc::default(),
            listing_has_gaps: false,
            login_folder: None,
        }
    }

    /// Get mutable reference to the FTP stream, returning error if not connected
    fn stream_mut(&mut self) -> Result<&mut FtpControl, ProviderError> {
        self.stream.as_mut().ok_or(ProviderError::NotConnected)
    }

    /// The `initial_path` as a `CWD` argument, `None` when the session already
    /// stands there. `~` and `~/...` name folders under the login folder, the
    /// only `~` FTP has: `CWD ~` is not portable (many servers have no such
    /// folder), so the path is placed against the `PWD` read right after
    /// login, the same rule `resolve_start_dir` applies for SFTP. Without that
    /// `PWD` (refused, or a Windows `C:\Users\u` one no absolute path can
    /// extend) the rest is sent relative: the session has not moved since the
    /// login, so the server resolves it under the login folder, as it always
    /// did for a relative start path. A relative path stays relative.
    fn place_initial_path(&self, path: &str) -> Option<String> {
        let Some(rest) = crate::util::path_location::login_relative_rest(path) else {
            return Some(path.to_string());
        };
        let Some(home) = self.login_folder.as_deref() else {
            return (!rest.is_empty()).then(|| rest.to_string());
        };
        let home = home.trim_end_matches('/');
        Some(if rest.is_empty() {
            if home.is_empty() {
                "/".to_string()
            } else {
                home.to_string()
            }
        } else {
            format!("{home}/{rest}")
        })
    }

    /// A relative start folder whose `\` isolates `..`. A known POSIX login
    /// folder (an absolute `PWD`) keeps `\` as a name character. An unknown
    /// or Windows login folder stays fail-closed.
    fn relative_backslash_parent_is_refused(&self, target: &str) -> bool {
        self.login_folder.is_none()
            && !target.starts_with('/')
            && crate::util::path_location::backslash_parent_step(target)
    }

    /// Connection spec captured at `connect()` (`None` until connected, or
    /// until set by `clone_for_transfer()` on a pool worker). Mirrors
    /// `SftpProvider::connection_spec()`.
    pub fn connection_spec(&self) -> Option<FtpConfig> {
        self.connection_spec.clone()
    }

    /// Ensure this provider has its own independent FTP connection
    /// (PD-FTP-1). A `clone_for_transfer()` worker starts unconnected and
    /// carries only the spec; the first transfer dials a **separate**
    /// control+data connection so N transfers run truly in parallel,
    /// exactly like the SFTP pool. A no-op when already connected, so the
    /// CLI single-stream path (provider already connected) is unchanged.
    async fn ensure_connected(&mut self) -> Result<(), ProviderError> {
        if self.stream.is_some() {
            return Ok(());
        }
        // A redial would try the folder that could not be entered again and
        // fail the same way, once per transfer. Until a `cd` enters a folder
        // (or a new `connect`), every transfer, absolute or relative, finds
        // the session not connected.
        if self.folder_lost {
            return Err(ProviderError::NotConnected);
        }
        let spec = self
            .connection_spec
            .clone()
            .ok_or(ProviderError::NotConnected)?;
        // A session dropped by a refusal (a `553`, a refused data open, an
        // ABOR after a local read error) is dialled again here, and `connect`
        // lands in the login directory: a relative path would then name a
        // file in another directory while `current_path` said otherwise. Put
        // it back where the session was, as `redial_if_a_reply_is_pending`
        // does.
        let previous_path = self.has_dialled.then(|| self.folder_to_restore());
        self.owed_folder = previous_path.clone();
        self.config = spec;
        self.connect().await?;
        match previous_path {
            Some(previous) => self.restore_working_directory(&previous).await,
            None => Ok(()),
        }
    }

    /// The path that the primary session and a freshly dialled worker both
    /// resolve to the same file.
    ///
    /// A worker reconnects from the connection spec and starts at the login
    /// directory, while this session may have changed directory since. A
    /// relative path would then name two different files, and the readings
    /// would describe one object while the windows assembled another.
    fn absolute_remote_path(&self, remote_path: &str) -> String {
        if remote_path.starts_with('/') {
            remote_path.to_string()
        } else {
            format!(
                "{}/{}",
                self.current_path.trim_end_matches('/'),
                remote_path.trim_start_matches("./")
            )
        }
    }

    /// `path` as the record of unread rows names it. The current folder and a
    /// drive-qualified path (`C:/x`) are whole already.
    fn rows_path(&self, path: &str) -> String {
        if path == self.current_path || names_one_folder(path) {
            server_path(path.to_string())
        } else {
            self.absolute_remote_path(path)
        }
    }

    /// The account the record of unread rows is kept under.
    fn rows_account(&self) -> String {
        format!(
            "{}@{}:{}",
            self.config.username,
            self.config.host.to_lowercase(),
            self.config.port
        )
    }

    /// Keep the rows a scan or a panel could not read, for
    /// [`Self::refuse_an_unread_name`]. A lookup of one name answers for
    /// itself, and a listing for a delete refuses as a whole.
    fn note_unread_rows(
        &self,
        purpose: ListingUse<'_>,
        folder: &str,
        listing: &super::ftp_listing::Listing,
    ) {
        if matches!(purpose, ListingUse::Display) {
            super::ftp_listing::note_unread_rows(
                &self.rows_account(),
                &self.listing_session,
                &self.rows_path(folder),
                listing,
            );
        }
    }

    /// The session stands in `folder` now, entered as `asked`: a link or an
    /// alias on the server gives one folder two names.
    fn stand_in(&mut self, asked: &str, folder: String) {
        super::ftp_listing::note_folder_name(&self.rows_account(), &self.rows_path(asked), &folder);
        self.current_path = folder;
    }

    /// Refuse to upload over a file the listing may have hidden. The caller
    /// saw no such file (its row could not be read), so neither a comparison
    /// nor a question came before this upload, and `STOR` would replace it.
    fn refuse_an_unread_name(&self, remote_path: &str) -> Result<(), ProviderError> {
        if super::ftp_listing::may_be_in_an_unread_row(
            &self.rows_account(),
            &self.listing_session,
            &self.rows_path(remote_path),
        ) {
            return Err(ProviderError::AlreadyExists(format!(
                "{remote_path}: not uploaded, because the server's listing has a row that cannot \
                 be read and may be this file or its folder. Nothing was replaced. If the file is no \
                 longer there, list the folder again and retry."
            )));
        }
        Ok(())
    }

    /// Run the parallel download and publish it only if the object did not
    /// move while the windows were reading it.
    ///
    /// `Ok(true)` it is published, `Ok(false)` it was refused and the caller
    /// takes its single-stream path, `Err` a real failure. Both readings of
    /// the object go through this session, which is open and idle while the
    /// windows run on their own connections. Opening a session for them would
    /// cost a full control connection and login twice on every segmented
    /// download, and that cost is fixed: it weighs most exactly where the
    /// transfer is fastest.
    async fn parallel_download_if_unchanged(
        &mut self,
        remote_path: &str,
        local_path: &str,
        total_size: u64,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<bool, ProviderError> {
        // One resolved path for the readings and for the windows: see
        // `absolute_remote_path`.
        let resolved = self.absolute_remote_path(remote_path);
        let before = match read_range_source_through(self, &resolved).await {
            Ok(reading) => match reading.matches_planned_size(total_size) {
                Ok(()) => reading,
                Err(why) => {
                    tracing::warn!("{}", parallel_refused("FTP intra-file", &resolved, &why));
                    report_download_fallback(
                        "FTP: the source size no longer matches the parallel plan",
                    );
                    return Ok(false);
                }
            },
            Err(why) => {
                tracing::warn!("{}", parallel_refused("FTP intra-file", &resolved, &why));
                report_download_fallback(
                    "FTP: source metadata could not be read before the parallel transfer",
                );
                return Ok(false);
            }
        };

        let temp = self
            .download_intra_file_pooled(&resolved, local_path, total_size, on_progress)
            .await?;

        // The temporary stays claimed through this reading and the rename.
        if let Some(what) = range_source_changed_through(self, &resolved, &before).await {
            temp.discard();
            tracing::warn!("{}", source_changed("FTP intra-file", &resolved, &what));
            report_download_fallback(
                "FTP: the source changed or could not be verified after the parallel transfer",
            );
            return Ok(false);
        }
        if let Err(differs) = temp.check_content(Path::new(local_path)).await {
            temp.discard();
            tracing::warn!("FTP intra-file {}: {}", remote_path, differs);
            report_download_fallback(super::content_check::ASSEMBLED_DIFFERS);
            return Ok(false);
        }
        match temp.publish(Path::new(local_path)).await {
            Ok(()) => {
                tracing::info!("FTP: intra-file download complete: {}", remote_path);
                Ok(true)
            }
            Err(e) => Err(ProviderError::IoError(e)),
        }
    }
    /// PD-FTP-1: split one large file into N gap-free windows, each
    /// downloaded over its **own** independent FTP connection (REST+RETR,
    /// the exact connection model of the FTP session pool and PD-SFTP-2),
    /// assembled into a pre-allocated `.aerosegtmp`, which the caller publishes
    /// once it has read the object again.
    /// Reuses the shared [`run_concurrent_range_download`] orchestrator so
    /// HTTP, SFTP and FTP share one engine, not a fourth implementation.
    ///
    /// Strict gate (the FTP equivalent of HTTP `206` + `Content-Range`):
    /// every window must yield exactly `end - start + 1` bytes; a premature
    /// EOF is a hard error, never a silent short read. FTP REST+RETR has no
    /// `ServerIgnoredRange` analogue (it cannot answer `200 OK` ignoring the
    /// offset), so that orchestrator arm is unreachable here and fails loud
    /// if hit, never a silent re-download that would double the bytes.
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
        let remote_path_owned = remote_path.to_string();

        let cfg = ConcurrentRangeConfig {
            final_path: PathBuf::from(local_path),
            provider_type: ProviderType::Ftp,
            endpoint_identity: self.endpoint_identity(),
            total_size,
            streams,
            max_streams: FTP_MULTI_THREAD_MAX_STREAMS,
            max_parallel: streams,
        };

        tracing::info!(
            "FTP: intra-file download {} ({} bytes) over {} independent connections",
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
            async move {
                ftp_download_one_range(
                    spec,
                    remote_path,
                    FTP_RANGE_READ_CHUNK,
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
                // Unreachable for FTP: REST+RETR cannot "ignore" a range.
                // Never silently re-download (it would double the bytes). The
                // engine already removed its temporary; one found at that name
                // now belongs to another download.
                Err(ProviderError::TransferFailed(
                    "FTP intra-file: unexpected ServerIgnoredRange (REST/RETR has no HTTP-200 analogue)"
                        .to_string(),
                ))
            }
            Err(e) => Err(e),
        }
    }

    /// Create a TLS connector with rustls for TLS session reuse support (RFC 4217 §10.2).
    ///
    /// Capped to TLS 1.2: TLS 1.3 tickets are single-use (`take_tls13_ticket`
    /// consumes them), so the second data connection would resume a *different*
    /// session than the control channel.  TLS 1.2 session-ID resumption is
    /// non-destructive and satisfies the RFC 4217 requirement that every data
    /// connection resumes the *same* session as the control connection.
    ///
    /// This used to add "matches the behaviour of FileZilla, WinSCP, and
    /// CyberDuck". The Cyberduck half is withdrawn: measured on 2026-09-19
    /// against a stock vsftpd (`require_ssl_reuse` left at its default), the
    /// `duck` 9.5.4 native CLI connects, authenticates and lists over explicit
    /// FTPS and then cannot transfer, leaving a zero-byte file on the server.
    /// The symptom is consistent with the reuse requirement above but was not
    /// proven for it, since that build exposes no TLS-version knob to flip;
    /// for rclone the same run proved it, because `--ftp-disable-tls13` turns
    /// a `426 Failure reading network stream` into a completed transfer. What
    /// stands is the reason for the cap, not the list of clients that share
    /// it.
    ///
    /// Uploads depend on the cap too. An upload never reads its data
    /// connection, and under TLS 1.3 a server sends a NewSessionTicket on
    /// every one: closing a socket with unread bytes makes the kernel send a
    /// reset instead of a FIN, and the tail of the file is lost (a `426`, or a
    /// truncated file confirmed with `226`). `finish()` shuts down and closes
    /// without reading, so raising the cap needs a drain before the close.
    /// `the_ftps_connector_negotiates_tls_1_2` fails if the cap is raised.
    fn make_tls_connector(&self) -> Result<AsyncRustlsConnector, ProviderError> {
        // Name the crypto backend explicitly rather than relying on rustls'
        // process-level default. Both `aws-lc-rs` and `ring` are in the
        // dependency tree, so the implicit lookup cannot disambiguate and
        // panics unless some earlier code installed a default. A panic here
        // leaves the `provider_connect` IPC call unanswered (endless spinner,
        // dead Cancel), so this must not depend on process-wide state.
        let versions = || {
            rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_protocol_versions(&[&rustls::version::TLS12])
            .map_err(|e| ProviderError::ConnectionFailed(format!("TLS setup failed: {e}")))
        };

        let config = if !self.config.verify_cert {
            // M6: Log a warning when TLS certificate verification is disabled.
            tracing::warn!(
                "[FTP] TLS certificate verification DISABLED for {}:{}: connection is vulnerable to MITM attacks",
                self.config.host, self.config.port
            );
            versions()?
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(danger::NoVerifier))
                .with_no_client_auth()
        } else {
            let mut root_store =
                rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            // Load native OS certificate store (Windows/macOS/Linux) so that
            // system-trusted CAs (e.g. Let's Encrypt via Windows cert store,
            // enterprise CAs, custom roots) are accepted alongside the
            // bundled Mozilla roots.  Errors are non-fatal: if the native
            // store can't be read we still have webpki-roots as fallback.
            let native = rustls_native_certs::load_native_certs();
            if !native.errors.is_empty() {
                tracing::warn!(
                    "[FTP] Errors loading native certificates: {:?}",
                    native.errors
                );
            }
            let count = native.certs.len();
            let mut added = 0u32;
            for cert in native.certs {
                if root_store.add(cert).is_ok() {
                    added += 1;
                }
            }
            if count > 0 {
                tracing::debug!("[FTP] Loaded {added}/{count} native root certificates");
            }
            versions()?
                .with_root_certificates(root_store)
                .with_no_client_auth()
        };

        Ok(AsyncRustlsConnector::from(
            tokio_rustls::TlsConnector::from(Arc::new(config)),
        ))
    }

    // `parse_listing` is reached through `ftp_listing::read_listing` now, which
    // also reports the rows it could not read. MLSD still comes through here.
    fn parse_mlsd_entry(&self, line: &str, base_path: &str) -> Option<RemoteEntry> {
        super::ftp_listing::parse_mlsd_entry(line, base_path)
    }

    /// The error of the reply that ends a transfer, read after the data. A
    /// refusal there (`4xx`, `5xx`: `451`, `452`, `552`) is the server's
    /// verdict on this transfer, not a session out of step, and it is phrased
    /// without the "invalid response" that `is_stale_data_connection_error`
    /// reads as one: the callers that reconnect and try again on a stale
    /// session sent the whole file a second time for a refusal.
    ///
    /// The reply keeps its status typed and never its text (U6): a final
    /// `451 upstream said HTTP 403` is a transient 451 to the IPC classifier,
    /// not a refusal read out of the server's words.
    fn transfer_verdict_error(err: FtpError) -> ProviderError {
        match err {
            FtpError::UnexpectedResponse(response) => ProviderError::FtpRefused {
                code: response.status.code() as u16,
                during: AT_THE_END_OF_THE_TRANSFER.to_string(),
            },
            other => ProviderError::TransferFailed(format!("{other}{AT_THE_END_OF_THE_TRANSFER}")),
        }
    }

    /// Whether a failed operation may be redialed and run once more.
    ///
    /// Never on the `SITE` path ([`Self::site_command`]): `"invalid response"`
    /// is how suppaftp prints every refused reply, so routing a SITE command
    /// through here would send each refused administrative command twice.
    fn is_stale_data_connection_error(err: &ProviderError) -> bool {
        // 125 (a data connection already open) and 425 (none could be
        // opened), as the typed status the reply left (T8). A positive reply
        // (below 400) where an error was raised was not the reply the command
        // waited for: the session is out of step, as suppaftp's "invalid
        // response" text used to say (U6).
        if let ProviderError::FtpRefused { code, .. } = err {
            return matches!(code, 125 | 425) || *code < 400;
        }
        let message = match err {
            ProviderError::ServerError(msg)
            | ProviderError::TransferFailed(msg)
            | ProviderError::ConnectionFailed(msg)
            | ProviderError::Other(msg) => msg,
            _ => return false,
        };
        let lower = message.to_lowercase();
        lower.contains("data connection is already open")
            || (lower.contains("425") && lower.contains("data connection"))
            // Control-connection desync on a reused session: a prior operation
            // left the control stream misaligned, so suppaftp fails to parse the
            // next reply ("Response contains an invalid syntax"). This is the
            // failure the interactive TUI hits on the first transfer after
            // navigating; reconnecting a clean control session recovers it. A
            // server's own "501 Syntax error" is "syntax error", not "invalid
            // syntax", so this stays narrowly the parser-desync signature.
            || lower.contains("invalid syntax")
            || lower.contains("invalid response")
            // A dropped/idle control connection: reconnect and retry.
            || lower.contains("connection reset")
            || lower.contains("broken pipe")
    }

    /// Whether a failed READ may redial and run once more: a stale session
    /// ([`Self::is_stale_data_connection_error`]), or a dropped connection
    /// the OS words in the user's language, known by its code (#1506 row
    /// 164). Reads only: the code is kept out of the predicate above, which
    /// must stay as narrow as it is (a Windows abort, os error 10053, would
    /// otherwise widen it), and the upload resends only after a desync that
    /// came before the transfer ([`Self::is_desync_before_transfer_error`]).
    fn read_may_redial(err: &ProviderError) -> bool {
        if Self::is_stale_data_connection_error(err) {
            return true;
        }
        let message = match err {
            ProviderError::ServerError(msg)
            | ProviderError::TransferFailed(msg)
            | ProviderError::ConnectionFailed(msg)
            | ProviderError::Other(msg) => msg,
            _ => return false,
        };
        crate::providers::types::os_error_kind(message)
            .is_some_and(crate::providers::types::os_error_kind_closes_the_session)
    }

    /// Whether the server ended the session instead of answering the question
    /// that failed with `err`: a 421, or a control connection at its end. The
    /// socket is asked, not the text of the error, which over TLS is another
    /// one. A refusal about the file is an answer, whatever came after it.
    async fn session_ended(&self, err: &ProviderError) -> bool {
        self.stream.is_some()
            && match err {
                ProviderError::FtpRefused { code, .. } => *code == 421,
                ProviderError::ServerError(message)
                | ProviderError::TransferFailed(message)
                | ProviderError::ConnectionFailed(message)
                | ProviderError::Other(message) => {
                    crate::providers::types::os_error_kind(message)
                        .is_some_and(crate::providers::types::os_error_kind_closes_the_session)
                        || self.control_at_eof().await
                }
                _ => false,
            }
    }

    /// The error of a question that got no answer, with the session let go if
    /// the server ended it. The next command, often the upload the question
    /// was asked for, then dials again instead of running on a closed session.
    async fn let_go_if_ended(&mut self, err: ProviderError) -> ProviderError {
        if !self.session_ended(&err).await {
            return err;
        }
        self.stream = None;
        ProviderError::ConnectionLost(format!("the server ended the session: {err}"))
    }

    /// The part of [`Self::is_stale_data_connection_error`] that says the
    /// session was out of step before anything was sent: a data connection
    /// still open from an earlier operation (425 / "already open") or a
    /// control stream suppaftp could not parse. Safe to redial and send
    /// again. A dropped connection is not in it: it may come after the
    /// transfer landed. Neither is a reply that ends the transfer
    /// ([`Self::transfer_verdict_error`]), a positive one included: it comes
    /// after the bytes, which the server may have stored.
    fn is_desync_before_transfer_error(err: &ProviderError) -> bool {
        if let ProviderError::FtpRefused { code, during } = err {
            return during != AT_THE_END_OF_THE_TRANSFER
                && (matches!(code, 125 | 425) || *code < 400);
        }
        let message = match err {
            ProviderError::ServerError(msg)
            | ProviderError::TransferFailed(msg)
            | ProviderError::ConnectionFailed(msg)
            | ProviderError::Other(msg) => msg,
            _ => return false,
        };
        if message.ends_with(AT_THE_END_OF_THE_TRANSFER) {
            return false;
        }
        let lower = message.to_lowercase();
        lower.contains("data connection is already open")
            || (lower.contains("425") && lower.contains("data connection"))
            || lower.contains("invalid syntax")
            || lower.contains("invalid response")
    }

    /// Only a dead control connection permits retrying navigation. Ordinary
    /// server refusals (including 550) must not pass the broader data predicate.
    async fn closed_control_failure(&self, err: &FtpError) -> bool {
        match err {
            FtpError::ConnectionError(io) => matches!(
                io.kind(),
                std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::NotConnected
                    | std::io::ErrorKind::UnexpectedEof
            ),
            FtpError::UnexpectedResponse(reply) => reply.status == Status::NotAvailable,
            FtpError::BadResponse => self.control_at_eof().await,
            _ => false,
        }
    }

    /// LIST is a read and may retry a transport error whose control socket is
    /// now closed. Keep this separate from the predicate also used by writes.
    fn closed_listing_failure(err: &ProviderError, control: AfterSiteReply) -> bool {
        matches!(control, AfterSiteReply::Closed)
            && matches!(err, ProviderError::ConnectionFailed(_))
    }

    async fn reconnect_after_data_error(
        &mut self,
        operation: &str,
        path: &str,
        err: &ProviderError,
    ) -> Result<(), ProviderError> {
        tracing::warn!(
            "[FTP] {} hit stale data connection on {}: {}. Reconnecting control session.",
            operation,
            path,
            err
        );
        let previous_path = self.folder_to_restore();
        let _ = self.disconnect().await;
        self.owed_folder = Some(previous_path.clone());
        self.connect().await?;
        self.restore_working_directory(&previous_path).await
    }

    /// List a directory, optionally including hidden (dotfile) entries.
    ///
    /// `include_hidden` is opt-in and currently used only by recursive delete.
    /// Some servers (notably vsftpd, which does not advertise MLSD) hide
    /// dotfiles on a bare `LIST`, so `rmdir_recursive` would leave an invisible
    /// `.aeroftp-crypt.json` / `.env` behind and the final `RMD` would then fail
    /// with `550` on a "non-empty" directory. When the server speaks MLSD the
    /// normal path already enumerates dotfiles (it filters only `.`/`..`), so it
    /// serves both cases; for the `LIST` fallback we `CWD` into the target and
    /// issue a bare `LIST -a` (no path argument, the portable form across Unix
    /// FTP servers), then restore the working directory. Public `list()`
    /// semantics are unchanged (callers pass `include_hidden = false`).
    async fn list_inner_opts(
        &mut self,
        path: &str,
        include_hidden: bool,
        purpose: ListingUse<'_>,
    ) -> Result<Vec<RemoteEntry>, ProviderError> {
        let list_path = if path.is_empty() || path == "." {
            None
        } else {
            Some(path.to_string())
        };

        let base_path = list_path
            .as_deref()
            .unwrap_or(&self.current_path)
            .to_string();

        if self.mlsd_supported {
            // Anti-hang probe: an MLSD issued against a directory that does not
            // exist makes some servers (Plesk / ProFTPD on shared hosting) open a
            // PASV data connection they then never service, wedging the listing
            // forever behind an unresolved "Listing ..." spinner. A control-only
            // MLST answers 550 for a missing path instantly (no data channel), so
            // we fail fast with a clear NotFound instead of hanging. Only probe an
            // explicit target; a current-directory listing is known to exist.
            //
            // That sentence describes what this was FOR, and until now the code
            // did not do it: every 550 came back as `InvalidPath`, including
            // the ones whose text said "No such file or directory". The comment
            // was right and unimplemented, which is a shape worth naming: a
            // stated intent is not a checked one.
            //
            // It survived because this branch cannot run without a server that
            // advertises MLST, and until a pyftpdlib fixture existed there was
            // none in the lab. The identical defect in `cwd_into` was found and
            // fixed two branches ago, two hundred lines away, because THAT path
            // runs against every server.
            if self.mlst_supported {
                if let Some(ref target) = list_path {
                    let probe = {
                        let stream = self.stream_mut()?;
                        stream.mlst(Some(target.as_str())).await
                    };
                    match probe {
                        Ok(_) => {}
                        Err(FtpError::UnexpectedResponse(response))
                            if response.status == Status::FileUnavailable =>
                        {
                            // The same classifier a refused CWD goes through,
                            // rather than a second copy of the same rule. FTP
                            // spends 550 on both "it is not there" and "you may
                            // not", the split is by text, and the text has to
                            // be read with the path taken out of it: all of
                            // that is already decided, already tested, and must
                            // not be decided twice. Sharing it also puts this
                            // arm inside the table that covers the other one.
                            return Err(Self::classify_cwd_failure(
                                "listing",
                                target,
                                &FtpError::UnexpectedResponse(response),
                            ));
                        }
                        // MLST is only an anti-hang preflight. A transient failure
                        // (or a server that falsely advertises it) must not replace
                        // MLSD's existing error/fallback/reconnect behaviour.
                        Err(error) => tracing::debug!(
                            "[FTP] MLST preflight failed for {}: {}; trying MLSD",
                            target,
                            error
                        ),
                    }
                }
            }
            let mlsd_result = {
                let stream = self.stream_mut()?;
                Self::list_with_cap(stream.mlsd(list_path.as_deref())).await
            };

            let mlsd_result = match mlsd_result {
                Ok(Some(lines)) => Ok(lines),
                Ok(None) => {
                    // The session goes, but this flag is PROVIDER state and
                    // outlives it: `connect` re-reads it as
                    // `mlsd_supported = server_supports_mlsd && !mlsd_broken`,
                    // so it is what stops the next attempt from paying the whole
                    // budget again. A server that advertises MLSD and then never
                    // answers it is exactly the server this flag exists for, and
                    // the ordinary failure path below sets it for the same
                    // reason. Returning early without it would leave the
                    // provider permanently SLOW instead of permanently STUCK,
                    // which is better and is not the point.
                    // Said, and said DIFFERENTLY from the failure path below,
                    // which logs the same flag being set. Two identical lines
                    // would give a log that cannot tell a server which REFUSES
                    // from one which goes SILENT, and separating those two is
                    // most of what this work has been about. Without any line at
                    // all, the log would show "disabling MLSD" when MLSD errors
                    // and show nothing when it expires, while the effect on the
                    // provider is the same.
                    tracing::debug!(
                        "[FTP] MLSD produced nothing for {} within {}s. Disabling MLSD for this \
                         provider: it answered the command and then went silent.",
                        base_path,
                        LIST_BUDGET.as_secs()
                    );
                    self.mlsd_broken = true;
                    self.mlsd_supported = false;
                    return Err(self.listing_timed_out(&base_path));
                }
                Err(err) => Err(err),
            };
            match mlsd_result {
                Ok(lines) => {
                    let listing = super::ftp_listing::read_mlsd_listing(
                        lines.iter().map(String::as_str),
                        &base_path,
                    );
                    self.listing_has_gaps = listing.unreadable > 0;
                    self.note_unread_rows(purpose, &base_path, &listing);
                    return listing
                        .entries_for(purpose, "MLSD")
                        .map_err(ProviderError::ParseError);
                }
                Err(err) => {
                    let provider_err = ftp_failure(&err);
                    tracing::debug!(
                        "[FTP] MLSD failed for {}: {}. Disabling MLSD for this provider: the \
                         flag outlives the session and is re-read on reconnect.",
                        base_path,
                        provider_err
                    );

                    self.mlsd_broken = true;
                    self.mlsd_supported = false;

                    if Self::read_may_redial(&provider_err) {
                        self.reconnect_after_data_error("MLSD", &base_path, &provider_err)
                            .await?;
                    }
                }
            }
        }

        let lines = if include_hidden {
            // vsftpd & friends hide dotfiles on a bare `LIST`. CWD into the
            // directory and issue a bare `LIST -a`; the combined `LIST -a <path>`
            // form is server-specific and unreliable, so we avoid it. The `.`/`..`
            // entries that `-a` adds are dropped by the listing parsers.
            let saved_cwd = self.cwd_into(&base_path).await?;
            let stream = self.stream_mut()?;
            let listed = Self::list_with_cap(stream.list(Some("-a"))).await;
            // Restoring the directory on a session whose listing timed out is
            // the exact defect this guards: the late reply would answer the
            // `CWD` instead. So the expiry is handled before anything else
            // touches the stream.
            if matches!(listed, Ok(None)) {
                return Err(self.listing_timed_out(&base_path));
            }
            let restored = self.restore_cwd(&saved_cwd).await;
            // Both are reported when both fail. Propagating the listing error
            // first would swallow the restore failure exactly when it matters
            // most: the two fail together whenever the data connection drops,
            // and of the pair it is the unrestored directory that outlives the
            // call and misdirects everything after it.
            match (listed, restored) {
                (Ok(Some(lines)), Ok(())) => lines,
                // Unreachable: the expiry returned above.
                (Ok(None), _) => return Err(self.listing_timed_out(&base_path)),
                (Err(list_err), Ok(())) => {
                    return Err(
                        Self::classify_missing_path("listing", &base_path, &list_err)
                            .unwrap_or_else(|| ftp_failure(&list_err)),
                    )
                }
                (Ok(Some(_)), Err(restore_err)) => return Err(restore_err),
                // The listing's failure, typed; the unrestored directory is
                // the next command's to find (its redial checks the session).
                (Err(list_err), Err(_restore_err)) => return Err(ftp_failure(&list_err)),
            }
        } else {
            let stream = self.stream_mut()?;
            match Self::list_with_cap(stream.list(list_path.as_deref())).await {
                Ok(Some(lines)) => lines,
                Ok(None) => return Err(self.listing_timed_out(&base_path)),
                Err(e) => {
                    return Err(Self::classify_missing_path("listing", &base_path, &e)
                        .unwrap_or_else(|| match e {
                            // Preserve the transport type for LIST's closed-socket
                            // retry, instead of confusing a 421 verdict with I/O.
                            FtpError::ConnectionError(_) => {
                                ProviderError::ConnectionFailed(e.to_string())
                            }
                            _ => ftp_failure(&e),
                        }));
                }
            }
        };

        let listing =
            super::ftp_listing::read_listing(lines.iter().map(String::as_str), &base_path);
        // Any omitted row can turn a local file into a false orphan:
        // `list_with_gaps` tells it to the scans that delete.
        self.listing_has_gaps = listing.unreadable > 0;

        // FTP answers a LIST against a directory that does not exist with a
        // successful, empty listing, so "missing" and "empty" arrive identical.
        // WebDAV says "not found" and S3 is entitled to answer empty (a prefix
        // with no keys IS an empty prefix), but an FTP directory either exists
        // or does not, and the server knows which: the information is on the
        // wire and we were discarding it.
        //
        // It is not a listing quirk. A sync with delete reads the empty listing
        // as "the source is gone", and the guard that would refuse to mirror
        // that into a delete is not called on every path, so the planner can
        // delete a local tree against a directory that was merely misspelled.
        //
        // The confirmation costs nothing on the normal path, because it runs
        // only when the listing came back empty, which is the sole ambiguous
        // case. CWD is used rather than a stat because it needs no FEAT support
        // and so behaves the same on servers that advertise MLST, those that
        // advertise MLSD alone, and those that advertise neither.
        //
        // Confirmed before the record takes the answer for a complete listing.
        // With an unread row it is no empty answer, and fails below.
        if listing.entries.is_empty()
            && listing.unreadable == 0
            && list_path.is_some()
            && base_path != "/"
        {
            self.confirm_directory_exists(&base_path).await?;
        }
        self.note_unread_rows(purpose, &base_path, &listing);
        listing
            .entries_for(purpose, "LIST")
            .map_err(ProviderError::ParseError)
    }

    /// Whether the server is known to hold an item at `to` other than
    /// `from`. When the listing cannot be read (a write-only folder whose
    /// LIST is refused, a dropped data connection) SIZE asks for `to` alone
    /// and needs no listing: a server that answers it holds a file there,
    /// the one item a Unix server's RNTO would overwrite. SIZE is asked when
    /// the listing says NotFound too: that answer is the parent listing's,
    /// which matches the exact name, and on a case-insensitive server that
    /// lists with LIST alone `/README.txt` is not in a listing holding
    /// `readme.txt`, the file RNTO would replace. A look that still
    /// cannot be made answers no: it is unknown, not occupied, and the rename
    /// goes out as it did before the look existed. Narrowed, not closed: a
    /// server that refuses both LIST and SIZE there overwrites a file the
    /// look could not see. Refusing instead would make every rename in such
    /// a folder fail.
    ///
    /// A rename that only changes the letter case needs its own look: on a
    /// case-insensitive server a stat of the new spelling finds the source
    /// itself. There the parent listing decides, since it names each entry
    /// as stored: only an entry spelled exactly like `to` is another item.
    async fn holds_another_item_at(&mut self, from: &str, to: &str) -> Result<bool, ProviderError> {
        if from.to_lowercase() != to.to_lowercase() {
            return match self.stat(to).await {
                Ok(_) => Ok(true),
                Err(e @ ProviderError::ParseError(_)) => Err(e),
                Err(_) => Ok(self.size(to).await.is_ok()),
            };
        }
        let (parent, name) = match to.rsplit_once('/') {
            Some(("", name)) => ("/", name),
            Some((parent, name)) => (parent, name),
            None => ("", to),
        };
        match self.list_command(parent, ListingUse::Lookup(name)).await {
            Ok(entries) => Ok(entries.iter().any(|entry| entry.name == name)),
            Err(e @ ProviderError::ParseError(_)) => Err(e),
            Err(_) => Ok(false),
        }
    }

    /// RNFR `from`, RNTO `to`.
    async fn rename_on_server(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        self.redial_if_a_reply_is_pending().await?;
        let stream = self.stream_mut()?;
        stream
            .rename(from, to)
            .await
            .map_err(|e| Self::rename_refusal(to, e))?;
        super::ftp_listing::note_renamed(
            &self.rows_account(),
            &self.rows_path(from),
            &self.rows_path(to),
        );
        Ok(())
    }

    /// A refused RNFR/RNTO. A server that will not rename onto a taken name
    /// says so in its reply (IIS: `550 Cannot create a file when that file
    /// already exists.`): that is AlreadyExists, what the look before RNFR
    /// answers when it can see the destination. It could not where LIST and
    /// SIZE are both refused, and the reply came back as ServerError (exit
    /// 10, retried). Any other refusal keeps ServerError.
    fn rename_refusal(to: &str, err: FtpError) -> ProviderError {
        if let FtpError::UnexpectedResponse(ref response) = err {
            if matches!(
                response.status,
                Status::FileUnavailable | Status::BadFilename
            ) && Self::reply_says_the_name_is_taken(&response.to_string())
            {
                return ProviderError::AlreadyExists(to.to_string());
            }
        }
        ftp_failure(&err)
    }

    /// Whether a refusal says the name is taken: "exists", and none of the
    /// phrasings that say the opposite (an RNFR of a missing source).
    fn reply_says_the_name_is_taken(reply: &str) -> bool {
        let lower = reply.to_lowercase();
        lower.contains("exists")
            && !["not exist", "n't exist", "no such", "nonexist", "non-exist"]
                .iter()
                .any(|negation| lower.contains(negation))
    }

    /// CWD into `target`, returning where the SERVER says we were.
    ///
    /// The saved directory comes from PWD, not from `self.current_path`. That
    /// field is our mirror of the server's state, and restoring to what we
    /// believe rather than to where we actually were is how a listing leaves
    /// the connection pointing somewhere else.
    ///
    /// The folder it leaves stays owed ([`Self::owed_folder`]) until
    /// [`Self::restore_cwd`] stands in it again: a command cancelled in
    /// between, or a restore refused, has the next command redial to that
    /// folder instead of to `target`, which a relative path would then name.
    async fn cwd_into(&mut self, target: &str) -> Result<String, ProviderError> {
        let saved = self
            .stream_mut()?
            .pwd()
            .await
            .map_err(|e| ftp_failure(&e))?;
        // A folder a cancelled redial owes already is the caller's: it stays.
        let owes = self.owed_folder.is_none();
        if owes {
            self.owed_folder = Some(saved.clone());
        }
        if let Err(e) = self.stream_mut()?.cwd(target).await {
            if owes {
                self.owed_folder = None;
            }
            return Err(Self::classify_cwd_failure("entering", target, &e));
        }
        // The mirror follows the server immediately, so it is never a lie even
        // if the restore below fails.
        self.current_path = target.to_string();
        Ok(saved)
    }

    /// Say what we were doing and to what, then quote the server verbatim.
    ///
    /// Two axes, and only one of them is ever in doubt. The OPERATION and the
    /// PATH are ours: we always know which call we made and what we made it
    /// against, so leaving them out is a defect and not caution. The CAUSE is
    /// the server's, and often it will not say: `550 Failed to change
    /// directory.` does not distinguish a missing directory from one we may
    /// not enter. Naming a cause the reply does not support sends the user to
    /// fix the wrong thing, which is worse than not naming it.
    ///
    /// So the shape is: precise about what we know, verbatim about what we do
    /// not. "listing /srv/data: 550 Failed to change directory." is more useful
    /// than "server error" and more honest than "not found".
    ///
    /// It is one function rather than a `format!` at each site so the shape
    /// cannot drift apart per call, which is how half these messages lost the
    /// path in the first place.
    /// The server's reply comes FIRST, and what we were doing follows it.
    ///
    /// The obvious order, "listing /srv/data: 550 ...", puts our words between
    /// the `ProviderError` label and the reply, and something downstream
    /// depends on those two touching: `sync::mentions_ftp_status` decides that
    /// a bare "553" is a status code rather than a byte count by checking that
    /// one of our own Display labels is immediately followed by it. With the
    /// operation wedged in between, "Transfer failed: uploading /x: 553 ..."
    /// stopped matching, and the 553 rule this branch exists to add was
    /// silently switched off by this branch's own message change: no failure,
    /// no warning, the errors simply went back to being retried forever.
    ///
    /// Putting the reply first keeps that adjacency intact and needs no
    /// loosening of the anchor, which is the part that makes it safe. Both
    /// facts are still there, which is what was actually asked for.
    ///
    /// So the order is load-bearing: do not move the reply out of first
    /// position to make the sentence read better. The test that catches it
    /// says THAT it broke and not WHY, and the suite stayed green through the
    /// whole time this was broken once already.
    fn doing(operation: &str, path: &str, reply: impl std::fmt::Display) -> String {
        format!("{reply} (while {operation} {path})")
    }

    /// Decide what a refused CWD means, without claiming more than the reply says.
    ///
    /// The reply carries two independent facts and they must not be collapsed:
    /// the status code says whether the refusal is permanent, and the text says
    /// whether it is about a path that is not there. Reading only one of them
    /// is how this function was wrong twice in the same place, in opposite
    /// directions, and neither error was caught by the person writing it.
    ///
    /// The first version answered `ServerError` for every refusal. That maps to
    /// exit 10, which `is_retryable_exit` treats as retryable, so a directory
    /// that will never be enterable was attempted three times: a permanent
    /// failure dressed as a temporary one.
    ///
    /// The correction overshot. It answered `InvalidPath`, exit 5 and permanent
    /// on both retry paths, for every status rather than for 550, so a `421
    /// Service not available, closing control connection` or a `450 Requested
    /// file action not taken` became permanent. Those are the replies a server
    /// sends when it is overloaded or closing an idle session, which is exactly
    /// the moment a client should retry, and RFC 959 section 4.2 says so in the
    /// code itself: 4yz is "Transient Negative Completion", the action "may be
    /// requested again", while 5yz is permanent and the user "is discouraged
    /// from repeating the exact request". The class digit is the server's own
    /// statement about retrying, so overruling it is not a judgement call.
    ///
    /// Only 550 is read as a statement about the path, and the split inside it
    /// is by text because FTP spends 550 on both "it is not there" and "you may
    /// not enter". Every other status keeps `ServerError` and the server's own
    /// words. That is deliberately unambitious: a 530 is permanent too, but it
    /// is about the session and not the path, and answering `InvalidPath` there
    /// would trade a wrong retry for a false statement, which is the worse of
    /// the two. Turning the 4yz/5yz contract into retry behaviour belongs where
    /// retrying is decided, once, for every FTP call site, not here for one of
    /// them; doing it here would fix this caller and leave the rest, which is
    /// the "patch the case, not the predicate" mistake this branch removed
    /// elsewhere. It is on the register.
    fn classify_cwd_failure(operation: &str, target: &str, err: &FtpError) -> ProviderError {
        let FtpError::UnexpectedResponse(ref response) = err else {
            return ProviderError::ServerError(Self::doing(operation, target, err));
        };
        let text = response.to_string();
        if response.status != Status::FileUnavailable {
            return ftp_failure_during(err, format!(" (while {operation} {target})"));
        }
        // A 550 on CWD is not only "it is not there": it is also what a server
        // sends for a directory you may not enter. Reading every one as
        // NotFound turns an inaccessible directory into a nonexistent one,
        // which is the mistake this change already made once on mkdir and had
        // corrected by a live server.
        // Decided on the reply, reported without it (T8).
        if super::types::message_names_a_missing_path_for(&text, target) {
            ProviderError::NotFound(Self::doing(
                operation,
                target,
                "FTP status 550: no such folder",
            ))
        } else {
            let reason = if Self::denies_access(target, err) {
                "FTP status 550: access to the folder is denied"
            } else {
                "FTP status 550: the server refused the folder"
            };
            ProviderError::InvalidPath(Self::doing(operation, target, reason))
        }
    }

    /// Whether the reply says that the folder is there and may not be entered.
    /// Many servers, vsftpd among them, answer a missing folder and a denied
    /// one with the same words: those say neither.
    fn denies_access(target: &str, err: &FtpError) -> bool {
        let FtpError::UnexpectedResponse(response) = err else {
            return false;
        };
        let reason = super::types::reason_without_the_echoed_path(&response.to_string(), target)
            .to_lowercase();
        ["permission denied", "access denied", "access is denied"]
            .iter()
            .any(|words| reason.contains(words))
    }

    /// Why a connect did not open its start folder. Only a 550 is about the
    /// folder: a dropped connection and any other status keep their own kind,
    /// so neither is told as a missing folder. Nor is a folder that is there
    /// and is denied: a tab must not leave it for another one.
    fn start_folder_refusal(target: &str, err: &FtpError) -> ProviderError {
        let refusal = Self::classify_cwd_failure("opening", target, err);
        if Self::denies_access(target, err) {
            return refusal;
        }
        super::start_folder_error(target, refusal)
    }

    /// Put the working directory back, and report it if that fails.
    ///
    /// The failure used to be discarded with `let _`. A discarded restore is
    /// the worst shape this can take: the listing succeeds, the connection is
    /// left in another directory, and the damage appears later in an unrelated
    /// operation with nothing to connect it back to here.
    ///
    /// When it fails, the session still stands in the folder
    /// [`Self::cwd_into`] entered: it is marked
    /// [`Self::abandoned_command`], so the next command redials to the folder
    /// still owed instead of running a relative path there.
    async fn restore_cwd(&mut self, saved: &str) -> Result<(), ProviderError> {
        if !names_one_folder(saved) {
            self.abandoned_command.store(true, Ordering::Relaxed);
            // No folder in the message, as in `restore_working_directory`:
            // it is the server's own report, not a path the caller gave, and
            // the error crosses IPC and the logs.
            return Err(ProviderError::InvalidPath(
                "the session's folder was reported as a relative path, which cannot be \
                 entered again: change to an absolute folder to go on"
                    .to_string(),
            ));
        }
        let stream = self.stream_mut()?;
        let back = stream.cwd(saved).await;
        if back.is_err() {
            self.abandoned_command.store(true, Ordering::Relaxed);
        }
        match back {
            Ok(()) => {
                self.current_path = saved.to_string();
                if self.owed_folder.as_deref() == Some(saved) {
                    self.owed_folder = None;
                }
                Ok(())
            }
            // The same command as `cwd_into`, so the same classification. It
            // used to compose a sentence of its own, which put our words ahead
            // of the reply (the order `doing` exists to avoid) and made every
            // failure a retryable `ServerError`, including a 550 that will
            // never succeed. Sharing the classifier also brings this site
            // inside the test table, which a private string never was.
            Err(e) => Err(Self::classify_cwd_failure(
                "restoring the working directory to",
                saved,
                &e,
            )),
        }
    }

    /// Recognise a reply that says the path is not there.
    ///
    /// FTP spends 550 on both "you may not" and "it is not there", and spells
    /// the difference only in the text, so the text is what has to be read.
    /// Everything that is not clearly about a missing path is left alone: a
    /// permission error must not be reported as a missing file, and a command
    /// the server simply refuses must not become one either.
    fn classify_missing_path(operation: &str, path: &str, err: &FtpError) -> Option<ProviderError> {
        let FtpError::UnexpectedResponse(ref response) = err else {
            return None;
        };
        if !matches!(
            response.status,
            Status::FileUnavailable | Status::BadFilename
        ) {
            return None;
        }
        let text = response.to_string();
        // Decided on the reply, reported without it (T8).
        let code = response.status.code();
        super::types::message_names_a_missing_path_for(&text, path).then(|| {
            ProviderError::NotFound(Self::doing(
                operation,
                path,
                format!("FTP status {code}: no such file or folder"),
            ))
        })
    }

    /// Classify a STOR failure instead of calling everything a transfer error.
    ///
    /// A missing parent directory comes back as 550 or as "553 Can't open that
    /// file: No such file or directory", which said nothing about which segment
    /// was missing and, worse, was retried: the retry budget is spent on exit
    /// codes, and a generic transfer failure is a retryable one. So a permanent
    /// 5xx about a path that does not exist was tried three times before
    /// failing, every time.
    ///
    /// The CLI compensated with a preflight `stat` of the parent on FTP only,
    /// which made the message good and the retries stop on that surface alone.
    /// Classifying it here does both for every caller, and the preflight goes
    /// away in the same change.
    fn map_store_error(path: &str, err: FtpError) -> ProviderError {
        Self::classify_data_failure("uploading", path, err)
    }

    /// What a refused data command means: the same two axes as a refused CWD.
    ///
    /// STOR and RETR both answered `TransferFailed` for every failure, which is
    /// exit 4 and retryable, so a permanent refusal was attempted three times.
    /// Measured against vsftpd 3.0.5: a `put` into a directory that does not
    /// exist is refused with `553 Could not create file.` and a `get` of a file
    /// that is not there with `550 Failed to open file.`, both instantly, and
    /// both were then retried twice more for nothing.
    ///
    /// The STATUS decides permanence, not the text. RFC 959 section 4.2 makes
    /// 5yz permanent and 4yz transient, which is the rule already applied to
    /// CWD on this branch; applying it here rather than naming the two new
    /// replies is the difference between fixing the predicate and patching the
    /// case. And the two replies are exactly why: NEITHER names a missing path.
    /// "Could not create file" and "Failed to open file" say the operation did
    /// not happen, and a server sends them both for a path that is absent and
    /// for one it will not let you touch. Adding them to the missing-path
    /// vocabulary would state something the server did not, which is the defect
    /// removed from the 550 on CWD two commits ago.
    ///
    /// So a permanent refusal becomes `InvalidPath`: non-retryable on both
    /// paths, and saying only that the path did not work. `NotFound` stays for
    /// the replies that do name a missing path, and 4yz keeps `TransferFailed`
    /// and its retry, because there the server has asked to be tried again.
    fn classify_data_failure(operation: &str, path: &str, err: FtpError) -> ProviderError {
        if let Some(missing) = Self::classify_missing_path(operation, path, &err) {
            return missing;
        }
        // A command line the library refused to write, because the path carries
        // CR or LF. Decided on the io KIND and not on the words: suppaftp
        // reports it as `ConnectionError`, so passing its sentence through made
        // the user read "Connection error" for something that is a property of
        // the NAME, and made `sync::classify_sync_error` match "connection" and
        // mark a permanent refusal retryable. Both follow from the type, so the
        // type is where it is fixed; teaching the substring matcher another
        // exception would leave the wrong noun in the sentence and would have to
        // be taught again for the next caller that phrases it differently.
        if let FtpError::ConnectionError(ref io) = err {
            if io.kind() == std::io::ErrorKind::InvalidInput {
                return ProviderError::InvalidPath(Self::doing(operation, path, io));
            }
        }
        if let FtpError::UnexpectedResponse(ref response) = err {
            // Only the replies that are ABOUT the path. The condition used to be
            // any 5xx, which reads every permanent refusal as a bad path: "502
            // Command not implemented" and "530 Not logged in" both came back to
            // the user as an invalid path, and a login problem presented as a
            // naming problem sends them to look in the wrong place.
            //
            // 550 and 553 are the two the server uses to talk about the name
            // itself. `classify_missing_path` above has already taken the subset
            // of those whose text names a missing path; what is left here is the
            // same family for another reason, such as a name the server refuses.
            // Everything else keeps the typing it had.
            if matches!(
                response.status,
                Status::FileUnavailable | Status::BadFilename
            ) {
                let code = response.status.code();
                return ProviderError::InvalidPath(Self::doing(
                    operation,
                    path,
                    format!("FTP status {code}: the server refused the name"),
                ));
            }
            // Any other refusal: its status, typed, with what we were doing,
            // never the server's text (T8).
            return ProviderError::FtpRefused {
                code: response.status.code() as u16,
                during: format!(" (while {operation} {path})"),
            };
        }
        ProviderError::TransferFailed(Self::doing(operation, path, err))
    }

    /// The CR/LF refusal on the command paths that never open a data
    /// connection (delete, rmdir). Same rule as `classify_data_failure`: the
    /// library reports the unwritable command line as `ConnectionError` with
    /// kind `InvalidInput`, and that is a property of the NAME, not of the
    /// session. Everything else keeps the generic server-error typing these
    /// paths always had.
    fn classify_command_refusal(operation: &str, path: &str, err: FtpError) -> ProviderError {
        if let FtpError::ConnectionError(ref io) = err {
            if io.kind() == std::io::ErrorKind::InvalidInput {
                return ProviderError::InvalidPath(Self::doing(operation, path, io));
            }
        }
        ftp_failure_during(&err, format!(" (while {operation} {path})"))
    }

    /// A remote path carrying CR or LF, refused before any command is sent.
    ///
    /// The library refuses to write such a command line as well, but only at
    /// the moment it writes it, and suppaftp 13.1.0 negotiates PASV and
    /// connects the data socket before it builds `STOR`, `RETR` or `LIST`. The
    /// refusal was the same `InvalidPath`, and it cost a round trip, a passive
    /// connection left open on the server and the session. Every operation
    /// that opens a data connection checks the name here first; the library's
    /// own check and `classify_data_failure` stay behind it.
    fn refuse_line_breaks(operation: &str, path: &str) -> Result<(), ProviderError> {
        if path.contains(['\r', '\n']) {
            return Err(ProviderError::InvalidPath(Self::doing(
                operation,
                &format!("{path:?}"),
                "a remote path cannot contain CR or LF",
            )));
        }
        Ok(())
    }

    /// Turn a permanent upload refusal into one the user can act on.
    ///
    /// The CLI used to check the parent BEFORE every upload and say "Parent
    /// directory '...' does not exist on the remote. Create it first with:
    /// aeroftp-cli mkdir -p '...'". That check was removed with four others
    /// when the provider started classifying these failures itself, and for
    /// four of them the reasoning held. For this one it did not: a classifier
    /// reads a reply, and what was lost was not a classification but a
    /// SENTENCE THE USER COULD ACT ON. `553 Could not create file.` is
    /// accurate and tells nobody what to do next.
    ///
    /// It is asked AFTER the failure, not before it, and that is the whole
    /// difference from the check that was removed. A preflight pays on every
    /// upload, including the overwhelming majority that succeed; this pays only
    /// when one has already failed permanently, so the fast path is untouched.
    /// It also lands in the provider rather than in the CLI, so the GUI and the
    /// MCP server get the same sentence, which the removed check never gave
    /// them.
    ///
    /// The probe is `confirm_directory_exists`, the same CWD pair `mkdir` uses,
    /// so there is one way in this file to ask whether a directory is there. If
    /// the parent turns out to exist, the refusal was about something else and
    /// the original error is returned untouched: we do not trade a true vague
    /// answer for a false specific one. The same if the probe itself fails,
    /// because then we know nothing new.
    async fn name_the_missing_parent(
        &mut self,
        remote_path: &str,
        err: ProviderError,
    ) -> ProviderError {
        // Only a permanent refusal is worth a round trip, and only when there
        // is a parent to ask about.
        if !matches!(err, ProviderError::InvalidPath(_)) {
            return err;
        }
        let parent = match remote_path.rsplit_once('/') {
            Some((p, _)) if !p.is_empty() && p != "/" => p.to_string(),
            _ => return err,
        };
        match self.confirm_directory_exists(&parent).await {
            Err(ProviderError::NotFound(_)) => ProviderError::NotFound(format!(
                "parent directory {parent} does not exist on the remote; create it first with: \
                 aeroftp-cli mkdir -p '{parent}' (the server refused the upload with: {err})"
            )),
            _ => err,
        }
    }

    /// Tell a directory that is empty from one that is not there.
    ///
    /// Answers `Ok` when it exists and `NotFound` when it does not, and leaves
    /// the working directory where it found it.
    async fn confirm_directory_exists(&mut self, target: &str) -> Result<(), ProviderError> {
        let saved = self.cwd_into(target).await?;
        self.restore_cwd(&saved).await
    }

    /// Enumerate a directory for recursive deletion, including hidden dotfiles.
    /// Mirrors the stale-connection retry of the public `list()`.
    async fn list_for_delete(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        match self.list_inner_opts(path, true, ListingUse::Complete).await {
            Ok(entries) => Ok(entries),
            Err(err) if Self::read_may_redial(&err) => {
                self.reconnect_after_data_error("LIST", path, &err).await?;
                self.list_inner_opts(path, true, ListingUse::Complete).await
            }
            Err(err) => Err(err),
        }
    }

    async fn stat_inner(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        if self.mlsd_supported {
            let stream = self.stream_mut()?;
            if let Ok(mlst_line) = stream.mlst(Some(path)).await {
                let parent = std::path::Path::new(path)
                    .parent()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|| "/".to_string());
                if let Some(mut entry) = self.parse_mlsd_entry(mlst_line.trim(), &parent) {
                    super::ftp_listing::name_as_asked(&mut entry, path);
                    // Facts without a size, which RFC 3659 allows: ask SIZE,
                    // as below for a LIST row.
                    if !entry.is_dir && super::ftp_listing::size_is_unreadable(&entry) {
                        self.read_size_into(path, &mut entry).await;
                    }
                    return Ok(entry);
                }
            }
        }

        let parent = std::path::Path::new(path)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| "/".to_string());

        let name = std::path::Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .ok_or_else(|| ProviderError::InvalidPath(path.to_string()))?;

        let entries = match self
            .list_inner_opts(&parent, false, ListingUse::Lookup(&name))
            .await
        {
            Ok(entries) => entries,
            Err(ProviderError::NotFound(_)) => {
                return Err(ProviderError::NotFound(path.to_string()))
            }
            // vsftpd refuses a CWD into a missing folder and into a forbidden
            // one with the same `550 Failed to change directory.`, so the
            // listing error cannot say which. The parent's own stat can: when
            // it is not there, neither is the path. Anything else keeps the
            // listing error, which says nothing about the path.
            Err(error @ ProviderError::ParseError(_)) => return Err(error),
            Err(error) if parent != "/" => {
                return match Box::pin(self.stat_inner(&parent)).await {
                    Err(ProviderError::NotFound(_)) => {
                        Err(ProviderError::NotFound(path.to_string()))
                    }
                    _ => Err(error),
                };
            }
            Err(error) => return Err(error),
        };

        // A server that reads `-a` as a pathname lists the folder named `-a`
        // instead, where a same-named file would pass for this one: with such
        // an entry here a dot name not shown by the bare listing is unknown,
        // never missing and never found.
        let ambiguous = entries.iter().any(|e| e.name == "-a");
        let found = match entries.into_iter().find(|e| e.name == name) {
            Some(entry) => Some(entry),
            None if name.starts_with('.') && ambiguous => {
                return Err(ProviderError::Other("LIST -a is ambiguous here: the folder holds an entry named -a, so a dot-prefixed name cannot be looked up".into()))
            }
            // A bare LIST hides dotfiles on vsftpd and its kin, and a server
            // with MLST never reaches this listing, so a dotfile that is
            // there read as missing: a non-recursive delete then listed the
            // path itself, got the file's own row, and refused a plain file
            // as a directory holding one entry. `LIST -a` shows it. When
            // `LIST -a` fails, the bare listing above cannot say the dotfile
            // is missing, since it never shows dotfiles: the error is passed
            // on. Read as NotFound, it let `crypt init` write a new config
            // over an `.aerocrypt.tsv` that was there.
            None if name.starts_with('.') => self
                .list_inner_opts(&parent, true, ListingUse::Lookup(&name))
                .await?
                .into_iter()
                .find(|e| e.name == name),
            None => None,
        };
        let mut entry = found.ok_or_else(|| ProviderError::NotFound(path.to_string()))?;

        // A LIST row can report 0 for a file that is not empty: the column may
        // be missing, unparseable, or simply absent in the server's dialect.
        // SIZE asks the server directly, so ask it rather than pass on a zero
        // that cannot be told from an empty file.
        //
        // The CLI has been doing exactly this since the defect was first hit,
        // in a helper it applies after its own stat calls. That made `stat`
        // correct on one surface out of three: the same call through the GUI or
        // through MCP returned the unhydrated zero. Moving it here is not a new
        // fix, it is the proven one put where all three surfaces reach it, and
        // the CLI helper goes away in the same change.
        if !entry.is_dir && entry.size == 0 {
            self.read_size_into(path, &mut entry).await;
        }
        Ok(entry)
    }

    /// Ask SIZE for `entry`'s size. What it answers is the file's size, so a
    /// marker saying the listing could not read one no longer applies; when
    /// SIZE fails, the entry is left as it was.
    async fn read_size_into(&mut self, path: &str, entry: &mut RemoteEntry) {
        if let Ok(size) = self.size_inner(path).await {
            entry.size = size;
            entry.metadata.remove(super::ftp_listing::SIZE_UNREADABLE);
        }
    }

    async fn size_inner(&mut self, path: &str) -> Result<u64, ProviderError> {
        let stream = self.stream_mut()?;
        let Ok(answer) = tokio::time::timeout(SIZE_BUDGET, stream.size(path)).await else {
            // The reply is still owed: the next command must not read it.
            self.stream = None;
            return Err(ProviderError::ConnectionLost(format!(
                "the server did not answer SIZE within {}s",
                SIZE_BUDGET.as_secs()
            )));
        };
        let size = answer.map_err(|e| {
            Self::classify_missing_path("reading size of", path, &e)
                .unwrap_or_else(|| ftp_failure(&e))
        })?;
        Ok(size as u64)
    }
}

/// An FTP failure at the provider boundary (T8): a refused reply keeps only
/// its status, typed ([`ProviderError::FtpRefused`]), never the server's text,
/// which can hold anything (`425 ... HTTP 403`); any other failure keeps the
/// client library's own description.
/// What an [`FtpError`] may say in an error: a reply by its status only
/// ("FTP status 530: command rejected"), never its text, which a server can
/// fill with anything (an echoed credential, a word the classifier reads, U6).
/// The other kinds are our own or the transport's words.
fn ftp_error_text(err: &FtpError) -> String {
    match err {
        FtpError::UnexpectedResponse(reply) => {
            format!("FTP status {}: command rejected", reply.status.code())
        }
        other => other.to_string(),
    }
}

fn ftp_failure(err: &FtpError) -> ProviderError {
    ftp_failure_during(err, String::new())
}

/// The phase of a reply read after a transfer's data
/// ([`FtpProvider::transfer_verdict_error`]).
const AT_THE_END_OF_THE_TRANSFER: &str = " (at the end of the transfer)";

/// [`ftp_failure`] saying what we were doing (`" (while deleting /a)"`).
fn ftp_failure_during(err: &FtpError, during: String) -> ProviderError {
    match err {
        FtpError::UnexpectedResponse(reply) => ProviderError::FtpRefused {
            code: reply.status.code() as u16,
            during,
        },
        other => ProviderError::ServerError(other.to_string()),
    }
}

/// Marks [`FtpProvider::abandoned_command`] when the command that armed it
/// is dropped before it returns. A command that returns disarms it, so a
/// nested command finishing inside another one never marks anything.
struct AbandonGuard(Option<Arc<AtomicBool>>);

impl AbandonGuard {
    /// Arm the guard on a session's flag, before the command's first request.
    fn arm(flag: &Arc<AtomicBool>) -> Self {
        Self(Some(Arc::clone(flag)))
    }

    /// The command came back: dropping the guard now marks nothing.
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for AbandonGuard {
    fn drop(&mut self) {
        if let Some(flag) = self.0.take() {
            flag.store(true, Ordering::Relaxed);
        }
    }
}

/// The bodies of the commands that track `abandoned_command`: the trait
/// methods of the same name wrap them in an [`AbandonGuard`].
impl FtpProvider {
    /// The body of `list`: the listing, redialed once on a stale data connection.
    async fn list_command(
        &mut self,
        path: &str,
        purpose: ListingUse<'_>,
    ) -> Result<Vec<RemoteEntry>, ProviderError> {
        Self::refuse_line_breaks("listing", path)?;
        self.redial_if_a_reply_is_pending().await?;
        match self.list_inner_opts(path, false, purpose).await {
            Ok(entries) => Ok(entries),
            Err(err)
                if Self::read_may_redial(&err)
                    || Self::closed_listing_failure(
                        &err,
                        self.after_final_reply(std::time::Duration::ZERO).await,
                    ) =>
            {
                self.reconnect_after_data_error("LIST", path, &err).await?;
                self.list_inner_opts(path, false, purpose).await
            }
            Err(err) => Err(err),
        }
    }

    /// The body of `pwd`: the working directory, redialed once on a closed control connection.
    async fn pwd_command(&mut self) -> Result<String, ProviderError> {
        self.redial_if_a_reply_is_pending().await?;
        let mut outcome = self.stream_mut()?.pwd().await;
        if let Err(err) = &outcome {
            if self.closed_control_failure(err).await {
                let failure = ftp_failure(err);
                let saved = self.current_path.clone();
                self.reconnect_after_data_error("PWD", &saved, &failure)
                    .await?;
                outcome = self.stream_mut()?.pwd().await;
            }
        }
        let path = server_path(outcome.map_err(|e| ftp_failure(&e))?);
        self.current_path = path.clone();
        Ok(path)
    }

    /// The body of `cd`: change directory, then record the server's own path.
    async fn cd_command(&mut self, path: &str) -> Result<(), ProviderError> {
        if self.folder_lost && self.stream.is_none() {
            if !path.starts_with('/') {
                // No folder in the text: a path may carry a password or a
                // token.
                return Err(ProviderError::InvalidPath(
                    "the session's folder could not be entered again, so a relative folder names nothing; enter an absolute folder"
                        .to_string(),
                ));
            }
            return self.enter_from_a_lost_folder(path).await;
        }
        self.redial_if_a_reply_is_pending().await?;
        let mut outcome = self.stream_mut()?.cwd(path).await;
        if let Err(err) = &outcome {
            if self.closed_control_failure(err).await {
                let failure = ProviderError::InvalidPath(ftp_error_text(err));
                self.reconnect_after_data_error("CWD", path, &failure)
                    .await?;
                outcome = self.stream_mut()?.cwd(path).await;
            }
        }
        outcome.map_err(|e| match &e {
            FtpError::UnexpectedResponse(reply) if reply.status == Status::FileUnavailable => {
                Self::classify_cwd_failure("opening", path, &e)
            }
            _ => ProviderError::InvalidPath(ftp_error_text(&e)),
        })?;
        let reported = self
            .stream_mut()?
            .pwd()
            .await
            .map_err(|e| ftp_error_text(&e));
        match folder_entered(reported, Some(path)) {
            Ok(folder) => {
                // The caller's folder now: nothing a cancelled redial owed
                // is restored over it.
                self.owed_folder = None;
                self.stand_in(path, folder);
                Ok(())
            }
            Err(failure) => Err(self.return_to_the_recorded_folder(failure).await),
        }
    }

    /// The body of `cd_up`: the parent directory, then record the server's own path.
    async fn cd_up_command(&mut self) -> Result<(), ProviderError> {
        if self.folder_lost && self.stream.is_none() {
            let lost = self.current_path.trim_end_matches('/');
            // A relative folder (`docs`) does not say what its parent is:
            // `/` is a guess, not the folder above it.
            if !names_one_folder(lost) {
                return Err(ProviderError::InvalidPath(
                    "the session's folder is unknown: change to an absolute folder to go on"
                        .to_string(),
                ));
            }
            let parent = match lost.rfind('/') {
                Some(0) | None => "/".to_string(),
                Some(at) => lost[..at].to_string(),
            };
            return self.enter_from_a_lost_folder(&parent).await;
        }
        self.redial_if_a_reply_is_pending().await?;
        let stream = self.stream_mut()?;
        stream.cdup().await.map_err(|e| ftp_failure(&e))?;

        let reported = stream.pwd().await.map_err(|e| ftp_error_text(&e));
        match folder_entered(reported, None) {
            Ok(folder) => {
                self.owed_folder = None;
                self.current_path = folder;
                Ok(())
            }
            Err(failure) => Err(self.return_to_the_recorded_folder(failure).await),
        }
    }

    /// The way out of [`Self::folder_lost`]: a new session that enters
    /// `target`, an absolute folder that does not depend on the one lost, and
    /// records where the server says it landed. If it cannot, the session is
    /// closed again and the lost folder stays recorded, so nothing runs in
    /// the login folder that a relative path would then name.
    async fn enter_from_a_lost_folder(&mut self, target: &str) -> Result<(), ProviderError> {
        // The parent of a lost relative folder is relative too, and would be
        // entered from the login folder.
        if !names_one_folder(target) {
            return Err(ProviderError::InvalidPath(
                "the session's folder is unknown: change to an absolute folder to go on"
                    .to_string(),
            ));
        }
        let lost = self.current_path.clone();
        let spec = self
            .connection_spec
            .clone()
            .ok_or(ProviderError::NotConnected)?;
        self.config = spec;
        // Owed until the target is entered: cancelled after `connect`, the
        // next command redials to the lost folder and is closed back into
        // this state, instead of running in the login folder.
        self.owed_folder = Some(lost.clone());
        self.connect().await?;
        let stream = self.stream_mut()?;
        let entered = match stream.cwd(target).await {
            Ok(()) => folder_entered(
                stream.pwd().await.map_err(|e| ftp_error_text(&e)),
                Some(target),
            ),
            Err(e) => Err(ProviderError::InvalidPath(ftp_error_text(&e))),
        };
        self.owed_folder = None;
        match entered {
            Ok(folder) => {
                self.stand_in(target, folder);
                Ok(())
            }
            Err(err) => {
                self.stream = None;
                self.current_path = lost;
                self.folder_lost = true;
                Err(err)
            }
        }
    }

    /// A `CWD` or `CDUP` succeeded and the `PWD` after it did not: the server
    /// stands in a folder nobody recorded, and a listing of `.` or a relative
    /// name would run there. The session goes back to the recorded folder,
    /// which is absolute, so the server and `current_path` name the same
    /// folder again. If it cannot, no folder of this session is known, so the
    /// session is dropped and marked [`Self::folder_lost`], as after a
    /// restore that fails: the next operation finds it not connected, and a
    /// `cd` to an absolute folder (or `cd_up`) opens a new one there.
    async fn return_to_the_recorded_folder(&mut self, failure: ProviderError) -> ProviderError {
        let recorded = self.current_path.clone();
        // A recorded folder that does not name one folder from anywhere is
        // not entered again: from where the server stands now it would name
        // another folder, which the session would then take for its own.
        let back = if !names_one_folder(&recorded) {
            Err("it is a relative folder".to_string())
        } else {
            match self.stream_mut() {
                Ok(stream) => stream.cwd(&recorded).await.map_err(|e| ftp_error_text(&e)),
                Err(e) => Err(e.to_string()),
            }
        };
        match back {
            Ok(()) => failure,
            Err(e) => {
                self.stream = None;
                self.folder_lost = true;
                ProviderError::ServerError(format!(
                    "{failure}; returning to the recorded folder failed too ({e}): the session's folder is unknown, so it was closed"
                ))
            }
        }
    }
}

/// How long `disconnect` waits for the reply to its QUIT.
const GOODBYE_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

#[async_trait]
impl StorageProvider for FtpProvider {
    /// `RMD` is refused by the server for a directory that is not empty, and
    /// FTP keeps no trash.
    fn rmdir_is_final_and_empty_only(&self) -> bool {
        true
    }

    fn sync_owner_identity(&self) -> Result<Option<zeroize::Zeroizing<String>>, ProviderError> {
        use secrecy::ExposeSecret;
        serde_json::to_string(&(
            "ftp",
            &self.config.host,
            self.config.port,
            &self.config.username,
            self.config.password.expose_secret(),
            format!("{:?}", self.config.tls_mode),
            self.tls_downgraded,
            &self.config.initial_path,
        ))
        .map(|value| Some(zeroize::Zeroizing::new(value)))
        .map_err(|_| ProviderError::TargetChanged)
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn provider_type(&self) -> ProviderType {
        if self.config.tls_mode != FtpTlsMode::None {
            ProviderType::Ftps
        } else {
            ProviderType::Ftp
        }
    }

    fn display_name(&self) -> String {
        format!("{}@{}", self.config.username, self.config.host)
    }

    fn endpoint_identity(&self) -> crate::transfer_dag::EndpointIdentity {
        crate::transfer_dag::EndpointIdentity::new(
            self.provider_type().to_string(),
            &self.config.host,
            &self.config.username,
        )
    }

    async fn connect(&mut self) -> Result<(), ProviderError> {
        let addr = format!("{}:{}", self.config.host, self.config.port);
        let domain = self.config.host.clone();

        // Connect and optionally upgrade to TLS based on tls_mode
        let mut stream = match self.config.tls_mode {
            FtpTlsMode::None => {
                // Plain FTP - no TLS
                FtpControl::connect(&addr)
                    .await
                    .map_err(|e| ProviderError::ConnectionFailed(ftp_error_text(&e)))?
            }
            FtpTlsMode::Explicit => {
                // Explicit TLS (AUTH TLS) - connect plain, then upgrade
                let stream = FtpControl::connect(&addr)
                    .await
                    .map_err(|e| ProviderError::ConnectionFailed(ftp_error_text(&e)))?;
                let connector = FtpsConnector(self.make_tls_connector()?);
                // Never a silent fall back to plaintext: say how to choose
                // plain FTP on purpose (#1506 Requested 198, a saved profile
                // with no TLS mode now requires TLS everywhere).
                stream
                    .into_secure(connector, &domain)
                    .await
                    .map_err(|e| tls_upgrade_refused(ftp_error_text(&e)))?
            }
            FtpTlsMode::Implicit => {
                // Implicit TLS - TLS from the start, no AUTH TLS (port 990)
                let connector = FtpsConnector(self.make_tls_connector()?);
                #[allow(deprecated)]
                FtpControl::connect_secure_implicit(&addr, connector, &domain)
                    .await
                    .map_err(|e| {
                        ProviderError::ConnectionFailed(format!(
                            "Implicit TLS failed: {}",
                            ftp_error_text(&e)
                        ))
                    })?
            }
            FtpTlsMode::ExplicitIfAvailable => {
                // A3-02: Try explicit TLS, but NEVER fall back to plaintext silently.
                // Sending credentials over an unencrypted connection without user consent
                // is a security risk. If TLS fails, return an error instead.
                let stream = FtpControl::connect(&addr)
                    .await
                    .map_err(|e| ProviderError::ConnectionFailed(ftp_error_text(&e)))?;
                let connector = FtpsConnector(self.make_tls_connector()?);
                match stream.into_secure(connector, &domain).await {
                    Ok(secure) => {
                        self.tls_downgraded = false;
                        secure
                    }
                    Err(e) => {
                        tracing::warn!(
                            "SECURITY: TLS upgrade failed for {}:{} ({}). \
                             Refusing to send credentials over plaintext.",
                            self.config.host,
                            self.config.port,
                            e
                        );
                        return Err(tls_upgrade_refused(ftp_error_text(&e)));
                    }
                }
            }
        };

        // The data connection of a PASV transfer goes to the control
        // connection's peer, never to the address the 227 reply names, unless
        // the profile says this server serves data elsewhere (#1506 Requested
        // 188). EPSV always uses the peer.
        configure_passive(&mut stream, self.config.trust_pasv_address).await;

        // Login
        use secrecy::ExposeSecret;
        let pwd = self.config.password.expose_secret();
        stream
            .login(self.config.username.as_str(), pwd)
            .await
            .map_err(|e| ProviderError::AuthenticationFailed(ftp_error_text(&e)))?;

        // Implicit FTPS encrypts the session from the first byte, but a server
        // keeps the data connections in the clear until the client asks for
        // them to be protected, as in explicit FTPS (RFC 4217: `PBSZ 0`, then
        // `PROT P`). suppaftp's implicit connect wraps every data connection
        // in TLS without sending either, so against a server that honours the
        // default (vsftpd) every transfer died in the data handshake.
        if matches!(self.config.tls_mode, FtpTlsMode::Implicit) {
            for command in ["PBSZ 0", "PROT P"] {
                stream
                    .custom_command(command, &[Status::CommandOk])
                    .await
                    .map_err(|e| {
                        ProviderError::ConnectionFailed(format!(
                            "{command} refused: {}",
                            ftp_error_text(&e)
                        ))
                    })?;
            }
        }

        // Set binary transfer mode
        stream
            .transfer_type(FileType::Binary)
            .await
            .map_err(|e| ftp_failure(&e))?;

        // The login folder is the only `~` this protocol has: many servers do
        // not expand `CWD ~`, so it is read here, before `initial_path` moves
        // the session, and kept for `login_folder_hint`. A server that does
        // not answer this PWD leaves the field empty; the connect goes on.
        // Read as [`server_path`] reads every PWD. A login folder that is not
        // absolute then (a Windows `C:\Users\u` PWD, read `C:/Users/u`) is
        // not a folder the `~/...` placement can name: kept, it would read as
        // relative and place `~/docs` under nothing.
        self.login_folder = stream
            .pwd()
            .await
            .ok()
            .map(server_path)
            .filter(|dir| dir.starts_with('/'));

        // Navigate to initial path if specified.
        //
        // Skip CWD on bare "/" so we don't override the server-provided
        // post-login working directory. For non-chroot FTP servers
        // (vsftpd, ProFTPD with default config) PWD post-login returns
        // the user's home (e.g. /home/user), which is where rclone, lftp,
        // FileZilla, ftp(1) and curl all default to. Issuing CWD / would
        // jump to the filesystem root, which is typically not writable
        // by the authenticated user and breaks `put`/`mkdir` of relative
        // paths. Profiles that genuinely need a non-home base set a
        // non-"/" `initial_path` explicitly.
        let mut start_folder = None;
        if let Some(ref initial_path) = self.config.initial_path {
            if !initial_path.is_empty() && initial_path != "/" {
                let placed = self.place_initial_path(initial_path);
                // A forward-slash `..` is a profile root: the server resolves
                // it (`docs/../shared`) and the session records that folder.
                // A `..` isolated by `\` is a parent step only in a relative
                // `CWD`. That is the argument sent when the login folder is
                // not an absolute `/` path, and there `\` is a separator. A
                // path that already starts with `/` keeps `\` as a name.
                // A known POSIX login folder does too, including a relative
                // name. Only an unknown or Windows login folder refuses it.
                if placed
                    .as_deref()
                    .is_some_and(|target| self.relative_backslash_parent_is_refused(target))
                {
                    return Err(ProviderError::InvalidPath(
                        "the start folder contains a '..' step (a backslash counts as a separator)"
                            .to_string(),
                    ));
                }
                if let Some(target) = placed {
                    stream
                        .cwd(&target)
                        .await
                        .map_err(|e| Self::start_folder_refusal(&target, &e))?;
                    start_folder = Some(target);
                }
            }
        }

        // Check FEAT for MLSD and MFMT support (RFC 3659)
        match stream.feat().await {
            Ok(features) => {
                let server_supports_mlsd =
                    features.contains_key("MLST") || features.contains_key("MLSD");
                self.mlsd_supported = server_supports_mlsd && !self.mlsd_broken;
                self.mlst_supported = features.contains_key("MLST");
                self.mfmt_supported = features.contains_key("MFMT");
                self.hash = FtpHashSupport::from_features(&features);
                tracing::debug!(
                    "FTP FEAT: MLSD={}, MFMT={}, digests={:?}",
                    self.mlsd_supported,
                    self.mfmt_supported,
                    self.hash
                );
            }
            Err(_) => {
                self.mlsd_supported = false;
                self.mlst_supported = false;
                self.mfmt_supported = false;
                self.hash = FtpHashSupport::default();
            }
        };

        // Get current directory (normalize Windows backslashes from FTP servers)
        let folder = server_path(stream.pwd().await.map_err(|e| ftp_failure(&e))?);
        // A relative start folder was entered from the login folder.
        self.current_path = self.login_folder.clone().unwrap_or_default();
        match start_folder {
            Some(asked) if names_one_folder(&asked) || self.login_folder.is_some() => {
                self.stand_in(&asked, folder)
            }
            _ => self.current_path = folder,
        }

        self.stream = Some(stream);
        self.abandoned_command.store(false, Ordering::Relaxed);
        self.has_dialled = true;
        self.folder_lost = false;

        // PD-FTP-1: capture the connection spec now so the shared transfer
        // engine can re-dial N independent FTP connections for intra-file
        // parallelism. `FtpProvider` owns `self.config` (password as
        // `SecretString`) for its whole life: the same posture as the FTP
        // session pool already in production.
        self.connection_spec = Some(self.config.clone());
        Ok(())
    }

    /// Close the session without waiting for a goodbye that may never come.
    ///
    /// `quit()` sends QUIT and then READS the reply, with no deadline, and this
    /// is called through `reconnect_after_data_error` from seven places, all of
    /// them after something has already gone wrong on the wire. On a server
    /// that has stopped answering, the remedy meant to throw a poisoned
    /// connection away hung on the goodbye instead: the cure was the disease.
    ///
    /// The `let _ =` that used to stand here reads as a defence and is not one.
    /// It discards the RESULT, not the WAIT: if the reply never arrives the
    /// await never returns and the discard is never reached. A line that looks
    /// careful in exactly the case where it is not is worse than an obviously
    /// bare one, because a reader scanning for risk skips it.
    ///
    /// The stream is taken out of the struct first, so the QUIT frees nothing
    /// on this side: it is a courtesy to the server, and a courtesy is not
    /// worth an unbounded wait. Under the budget it is attempted; past it the
    /// connection is simply dropped. The same shape, and the same five seconds,
    /// as `FtpManager::disconnect`, which has bounded this since long before
    /// tonight.
    ///
    /// After an abandoned command (see `abandoned_command`) there is no QUIT
    /// at all: the channel is out of step, so a reply to it could be the one
    /// the abandoned command was waiting for, and a server stuck on that
    /// command would not read it anyway. The connection is closed at once,
    /// where the QUIT used to cost the user the whole budget after a Cancel.
    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.owed_folder = None;
        let abandoned = self.abandoned_command.swap(false, Ordering::Relaxed);
        if let Some(mut stream) = self.stream.take() {
            if abandoned {
                tracing::debug!(
                    "[FTP] a command was abandoned before its reply; closing without QUIT"
                );
            } else if tokio::time::timeout(GOODBYE_BUDGET, stream.quit())
                .await
                .is_err()
            {
                tracing::debug!("[FTP] QUIT went unanswered; dropping the connection");
            }
        }
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.stream.is_some()
    }

    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome = self.list_command(path, ListingUse::Display).await;
        guard.disarm();
        outcome
    }

    async fn list_with_gaps(
        &mut self,
        path: &str,
    ) -> Result<(Vec<RemoteEntry>, bool), ProviderError> {
        let entries = self.list(path).await?;
        Ok((entries, self.listing_has_gaps))
    }

    async fn pwd(&mut self) -> Result<String, ProviderError> {
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome = self.pwd_command().await;
        guard.disarm();
        outcome
    }

    fn login_folder_hint(&self) -> Option<String> {
        self.login_folder.clone()
    }

    async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome = self.cd_command(path).await;
        guard.disarm();
        outcome
    }

    async fn cd_up(&mut self) -> Result<(), ProviderError> {
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome = self.cd_up_command().await;
        guard.disarm();
        outcome
    }

    /// Stand again in the folder a folder transfer left, or close the session
    /// as lost there ([`Self::lose_folder`]), as a redial does
    /// ([`Self::restore_working_directory`]): never stay usable in the
    /// scanned folder while the caller believes it is back.
    ///
    /// - A relative folder is entered from the folder the session stands in
    ///   now, so it would name another one: it is not sent.
    /// - The folder is owed ([`Self::owed_folder`]) before the server is
    ///   asked, so a return dropped during its `CWD` or `PWD` has the next
    ///   command redial to it, not to the scanned one.
    /// - A refused return (the folder is gone, a 550) leaves the session lost
    ///   in it, so a later relative command sends nothing.
    async fn return_to_folder(&mut self, folder: &str) -> Result<(), ProviderError> {
        if !names_one_folder(folder) {
            self.lose_folder(folder);
            return Err(ProviderError::InvalidPath(
                "the folder the session left was reported as a relative path, which cannot be \
                 entered again: change to an absolute folder to go on"
                    .to_string(),
            ));
        }
        self.owed_folder = Some(folder.to_string());
        match self.cd(folder).await {
            Ok(()) => {
                self.owed_folder = None;
                Ok(())
            }
            Err(err) => {
                self.lose_folder(folder);
                Err(err)
            }
        }
    }

    fn download_was_refused(&self) -> bool {
        self.download_time.is_refused()
    }

    fn take_download_time(&mut self, source_refused: bool) -> Option<String> {
        self.download_time.take(source_refused)
    }

    fn expect_moved_source(&mut self) {
        self.expects_moved_source = true;
    }

    async fn download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        // Marks the session when this command is dropped before it
        // returns: the next command redials instead of reading this
        // one's late reply as its own (M3).
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome: Result<(), ProviderError> = async {
            self.download_time.begin();
            // Used up here: an early return must not leave it for the next file.
            let mut source_refused = std::mem::take(&mut self.expects_moved_source);
            Self::refuse_line_breaks("downloading", remote_path)?;
            self.redial_if_a_reply_is_pending().await?;
            // No-op when the provider is already connected (CLI path); connects
            // a `clone_for_transfer()` worker on its first transfer (generic
            // clone-pool path), mirroring SFTP.
            self.ensure_connected().await?;

            // Get file size for progress + intra-file gating.
            //
            // A failure here used to become 0 and the download carried on. That
            // discarded the one thing the server had just told us, and it did it
            // three ways at once: a progress bar with a fabricated total, the
            // intra-file parallelism silently disabled because 0 is below every
            // cutoff, and, when the file simply was not there, a RETR issued
            // anyway for a path the server had already refused.
            //
            // Only a reply that names a missing path is turned into an answer.
            // Servers legitimately refuse SIZE for other reasons (notably in ASCII
            // mode), and those keep the previous behaviour exactly: fall back to 0
            // and let the transfer decide. Refusing a download because SIZE was
            // unavailable would break working setups, which is the trade this
            // whole change exists to avoid.
            let total_size = {
                let stream = self.stream_mut()?;
                match stream.size(remote_path).await {
                    Ok(size) => size as u64,
                    Err(err) => match Self::classify_missing_path("downloading", remote_path, &err)
                    {
                        Some(missing) => return Err(missing),
                        None => {
                            if self.multi_thread_streams >= 2 {
                                report_download_fallback("FTP: SIZE was unavailable");
                            }
                            0
                        }
                    },
                }
            };

            // PD-FTP-1: intra-file parallelism. Engaged only when the user
            // opted in (`set_multi_thread_download(streams >= 2, ...)`), the
            // file is at/above the cutoff, and a real connection spec exists so
            // we can re-dial N independent FTP connections. Without all three
            // this is a no-op and the single-stream path below is unchanged:
            // honest non-regression, no protocol overclaim.
            let mut on_progress = on_progress;
            // R21: the provider gate method (shared planner: explicit cutoff +
            // provider floor via the setter, 16 clamp, 1 MiB minimum window), so
            // the single-file path agrees with batch and pget.
            let planned_mt = self.planned_download_segments(total_size);
            if planned_mt >= 2
                && !source_refused
                && self.connection_spec.is_some()
                && !self.restart_unsupported
            {
                let (attempt_progress, fallback_progress) =
                    super::multi_thread::share_progress(on_progress.take());
                on_progress = fallback_progress;
                match self
                    .parallel_download_if_unchanged(
                        remote_path,
                        local_path,
                        total_size,
                        attempt_progress,
                    )
                    .await
                {
                    Ok(true) => return Ok(()),
                    // Refused, not failed: one stream reads one consistent view of
                    // the object, which is what the parallel path could not
                    // promise here, and it reports through the half of the
                    // progress callback that stayed here.
                    Ok(false) => source_refused = true,
                    // Every window past byte 0 opens with REST, and a server
                    // without restart support refuses all of them; one stream
                    // from byte 0 needs no REST at all. Not a failure of the
                    // file, so the download goes on rather than ending here.
                    Err(ProviderError::NotSupported(why)) => {
                        self.restart_unsupported = true;
                        tracing::warn!("FTP intra-file download refused: {why}");
                        report_download_fallback(
                            "FTP: the server does not support restarting a transfer",
                        );
                    }
                    Err(e) => return Err(e),
                }
            }

            if source_refused {
                self.download_after_refusal(remote_path, local_path, total_size, on_progress)
                    .await
            } else {
                self.download_single_reconnecting(remote_path, local_path, total_size, on_progress)
                    .await
            }
        }
        .await;
        guard.disarm();
        outcome
    }

    async fn download_to_bytes(&mut self, remote_path: &str) -> Result<Vec<u8>, ProviderError> {
        // Marks the session when this command is dropped before it
        // returns: the next command redials instead of reading this
        // one's late reply as its own (M3).
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome: Result<Vec<u8>, ProviderError> = async {
            Self::refuse_line_breaks("downloading", remote_path)?;
            self.redial_if_a_reply_is_pending().await?;
            let limit = super::MAX_DOWNLOAD_TO_BYTES;

            // PD-FTP-1: dial the connection so an in-memory read works on a
            // `clone_for_transfer()` pool worker too, symmetric with the
            // streaming `download()`. A no-op when already connected.
            self.ensure_connected().await?;

            let stream = self.stream_mut()?;

            // Check file size first if server supports SIZE command
            if let Ok(size) = stream.size(remote_path).await {
                if size as u64 > limit {
                    return Err(ProviderError::TransferFailed(format!(
                        "File too large for in-memory download ({:.1} MB). Use streaming download for files over {:.0} MB.",
                        size as f64 / 1_048_576.0,
                        limit as f64 / 1_048_576.0,
                    )));
                }
            }

            // No TYPE I here: connect() already put the session in binary mode
            // (the same invariant upload_single relies on).

            // Download using retr_as_stream
            let opened = match Self::open_with_cap(stream.retr_as_stream(remote_path)).await {
                Ok(opened) => opened,
                Err(err) => return Err(self.refused_data_open("reading", remote_path, err)),
            };
            let data_stream = match opened {
                Some(data_stream) => data_stream,
                None => return Err(self.after_timed_out_open("reading", remote_path).await),
            };

            // H2: Read with size cap to prevent OOM
            let mut data = Vec::new();
            let limit_usize = (limit + 1) as usize;
            let mut channel = DataChannel::new(self, data_stream, "reading", remote_path);
            loop {
                let mut buf = [0u8; 8192];
                let n = channel.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                data.extend_from_slice(&buf[..n]);
                if data.len() > limit_usize {
                    break;
                }
            }
            let bytes_read = data.len();

            // Finalize the stream
            channel
                .close()
                .await?
                .map_err(Self::transfer_verdict_error)?;

            if bytes_read as u64 > limit {
                return Err(ProviderError::TransferFailed(format!(
                    "Download exceeded {:.0} MB size limit. Use streaming download for large files.",
                    limit as f64 / 1_048_576.0,
                )));
            }

            Ok(data)

        }
        .await;
        guard.disarm();
        outcome
    }

    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        // Marks the session when this command is dropped before it
        // returns: the next command redials instead of reading this
        // one's late reply as its own (M3).
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome: Result<(), ProviderError> = async {
            Self::refuse_line_breaks("uploading", remote_path)?;
            self.redial_if_a_reply_is_pending().await?;
            // PD-FTP-1: a `clone_for_transfer()` pool worker starts unconnected
            // and carries only the spec; it must dial its own control+data
            // connection on the first transfer. `download()` and `read_range()`
            // already do this; `upload()` omitted it, so every clone-pool upload
            // (folder upload, multi-file batch via the executor) failed with
            // `NotConnected`. A no-op when the provider is already connected.
            self.ensure_connected().await?;
            // Only now is a relative name read in the folder `STOR` will use.
            self.refuse_an_unread_name(remote_path)?;

            // One reconnect-and-retry on a desynced control connection (same
            // reused-session recovery as download); a fresh CLI connection never
            // hits it, so this is a no-op for the single-shot path. Progress is
            // dropped on the rare retry (the transfer still completes).
            match self
                .upload_single(local_path, remote_path, on_progress)
                .await
            {
                Ok(()) => Ok(()),
                // Only a session that was out of step before the transfer is
                // dialled again and sent once more. A dropped connection (reset,
                // broken pipe, in any language) can come after the server stored
                // the bytes, and a second STOR then replaced the file and could
                // overwrite a concurrent change (CodeRabbit, #1520): that outcome
                // is returned as it is.
                Err(err) if Self::is_desync_before_transfer_error(&err) => {
                    self.reconnect_after_data_error("STOR", remote_path, &err)
                        .await?;
                    self.upload_single(local_path, remote_path, None).await
                }
                Err(err) => Err(self.name_the_missing_parent(remote_path, err).await),
            }
        }
        .await;
        guard.disarm();
        outcome
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        // Marks the session when this command is dropped before it
        // returns: the next command redials instead of reading this
        // one's late reply as its own (M3).
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome: Result<(), ProviderError> = async {
            self.redial_if_a_reply_is_pending().await?;
            let attempt = {
                let stream = self.stream_mut()?;
                stream.mkdir(path).await
            };
            match attempt {
                Ok(()) => Ok(()),
                // Every MKD failure used to become one generic ServerError, so
                // "it is already there" and "you may not" arrived indistinguishable
                // and callers that wanted to be idempotent had to guess.
                //
                // Unlike the other defects in this change, the answer is NOT always
                // on the wire. Measured against the repo's vsftpd fixture, a
                // duplicate mkdir replies "550 Create directory operation failed."
                // with no mention of existence at all: the same text it uses for a
                // refusal. Some servers do say "File exists"; vsftpd does not.
                //
                // So the directory is asked about rather than guessed at, always.
                // An earlier version took a shortcut when the reply did say
                // something like "File exists", to spare those servers a round
                // trip. That shortcut skipped the check below, and a server saying
                // "550 File exists" because a FILE holds the name would have been
                // answered "the directory is already there": an idempotent caller
                // carries on and the first upload into it fails somewhere else.
                // The saving was one round trip on a failure; the cost was that the
                // guarantee held on one branch and not the other, and depended on
                // how a server chooses to word a sentence. This whole change exists
                // because a fix that rested on the wording of a reply turned out to
                // rest on nothing.
                //
                // The question is asked with CWD rather than with a stat, and that
                // choice carries the whole cost of this branch. A stat here would
                // be free only on servers that advertise MLST; on the rest it falls
                // back to listing the PARENT directory and searching it, so every
                // duplicate mkdir would cost a listing proportional to the parent's
                // size, and a recursive upload walks a mkdir ladder over every
                // ancestor, paying that once per level of an existing tree. CWD is
                // two commands regardless of the server and regardless of how large
                // the directory is.
                //
                // It also answers a better question. A stat says "something is
                // here" and the directory-ness has to be read off it; CWD cannot
                // succeed on a file at all, so "it is there AND it is a directory"
                // is the only thing a success can mean. The guarantee stops being
                // derived and becomes intrinsic.
                //
                // A 550 that is neither stays the generic error it always was:
                // claiming "permission denied" for a reply that does not say so
                // would trade a vague answer for a wrong one.
                Err(FtpError::UnexpectedResponse(response))
                    if response.status == Status::FileUnavailable =>
                {
                    match self.confirm_directory_exists(path).await {
                        Ok(()) => Err(ProviderError::AlreadyExists(path.to_string())),
                        // The directory is not there, so the mkdir failed for its
                        // own reason and that is what the caller gets.
                        // Its status, never the server's text (U6).
                        Err(ProviderError::NotFound(_)) => {
                            Err(ProviderError::ServerError(Self::doing(
                                "creating",
                                path,
                                format_args!(
                                    "FTP status {}: command rejected",
                                    response.status.code()
                                ),
                            )))
                        }
                        // Anything else is about the probe, not about the mkdir,
                        // and one of those is the probe having entered the
                        // directory and failed to come back out. Collapsing that
                        // into the generic mkdir error would be the discarded
                        // restore this change exists to remove, returning in the
                        // one place a restore can fail during a probe.
                        Err(probe_failure) => Err(probe_failure),
                    }
                }
                Err(e) => Err(ftp_failure(&e)),
            }
        }
        .await;
        guard.disarm();
        outcome
    }

    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        // Marks the session when this command is dropped before it
        // returns: the next command redials instead of reading this
        // one's late reply as its own (M3).
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome: Result<(), ProviderError> = async {
            self.redial_if_a_reply_is_pending().await?;
            let stream = self.stream_mut()?;
            stream
                .rm(path)
                .await
                .map_err(|e| Self::classify_command_refusal("delete", path, e))?;
            Ok(())
        }
        .await;
        guard.disarm();
        outcome
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        // Marks the session when this command is dropped before it
        // returns: the next command redials instead of reading this
        // one's late reply as its own (M3).
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome: Result<(), ProviderError> = async {
            self.redial_if_a_reply_is_pending().await?;
            // `RMD` refuses a directory that is not empty on the server. A reply
            // that says so (ProFTPD, Pure-FTPd, IIS: "Directory not empty") is
            // `DirectoryNotEmpty`. vsftpd's bare "Remove directory operation
            // failed." says no more than that, so the directory is looked into
            // (dotfiles included): one that still holds entries is
            // `DirectoryNotEmpty` too, and only a refusal of an empty or
            // unreadable directory stays a server error (permissions, a lock).
            let refused = self.stream_mut()?.rmdir(path).await;
            let Err(error) = refused else {
                super::ftp_listing::forget_folder(&self.rows_account(), &self.rows_path(path));
                return Ok(());
            };
            // Read on the reply before it becomes a typed status (T8).
            let says_not_empty = matches!(&error, FtpError::UnexpectedResponse(reply)
                if reply_names_not_empty(&reply.to_string()));
            match Self::classify_command_refusal("rmdir", path, error) {
                ProviderError::ServerError(_) | ProviderError::FtpRefused { .. }
                    if says_not_empty =>
                {
                    Err(ProviderError::DirectoryNotEmpty(format!(
                        "{path} is not empty"
                    )))
                }
                refusal @ (ProviderError::ServerError(_) | ProviderError::FtpRefused { .. }) => {
                    match self.list_for_delete(path).await {
                        Ok(entries) if !entries.is_empty() => {
                            Err(ProviderError::DirectoryNotEmpty(format!(
                                "{path} holds {} entries",
                                entries.len()
                            )))
                        }
                        _ => Err(refusal),
                    }
                }
                other => Err(other),
            }
        }
        .await;
        guard.disarm();
        outcome
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        // Marks the session when this command is dropped before it
        // returns: the next command redials instead of reading this
        // one's late reply as its own (M3).
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome: Result<(), ProviderError> = async {
            self.redial_if_a_reply_is_pending().await?;
            // Include hidden dotfiles so the final RMD does not fail with 550 on a
            // directory that still holds an invisible `.aeroftp-crypt.json` / `.env`
            // etc. (see list_inner_opts). SFTP/WebDAV already return dotfiles; FTP is
            // the outlier that relies on the server to hide them on a bare LIST.
            //
            // A LIST row whose name is absolute is taken as the path itself, and
            // a name with `..` resolves above the folder: every entry must be
            // inside the folder before any of them is deleted.
            //
            // The whole tree is listed before the first delete: a subfolder
            // with a row that cannot be read refuses the delete while nothing
            // is gone yet.
            // A folder is followed once: names that lead back to one already
            // listed would never end.
            let mut scope = crate::sync_core::WalkScope::new(path);
            let mut folders = vec![path.to_string()];
            let mut files = Vec::new();
            let mut listed = 0;
            while let Some(folder) = folders.get(listed).cloned() {
                listed += 1;
                let entries = self.list_for_delete(&folder).await?;
                for entry in crate::sync_core::listing_to_remove(&folder, entries)? {
                    if entry.is_walkable_dir() {
                        match scope.admit(&folder, &entry.path) {
                            crate::sync_core::WalkStep::Follow => folders.push(entry.path),
                            crate::sync_core::WalkStep::AlreadyListed => {}
                            step => {
                                return Err(crate::sync_core::refused_removal(
                                    path,
                                    &entry.path,
                                    step,
                                ))
                            }
                        }
                    } else {
                        files.push(entry.path);
                    }
                }
            }
            for file in &files {
                self.delete(file).await?;
            }
            // A folder is always after its parent, so the last ones go first.
            for folder in folders.iter().rev() {
                self.rmdir(folder).await?;
            }
            Ok(())
        }
        .await;
        guard.disarm();
        outcome
    }

    /// RNFR/RNTO, after refusing an occupied destination. The trait promises
    /// no overwrite, and RNTO onto an existing file replaces it on most Unix
    /// servers (vsftpd, ProFTPD and Pure-FTPd rename over it) while others
    /// refuse. FTP has no conditional rename, so the destination is looked up
    /// first; a file written there between the look and the RNTO is still
    /// overwritten on the servers that overwrite.
    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        // Marks the session when this command is dropped before it
        // returns: the next command redials instead of reading this
        // one's late reply as its own (M3).
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome: Result<(), ProviderError> = async {
            let (from, to) = (from.trim_end_matches('/'), to.trim_end_matches('/'));
            if from == to {
                return Ok(());
            }
            if self.holds_another_item_at(from, to).await? {
                return Err(ProviderError::AlreadyExists(to.to_string()));
            }
            self.rename_on_server(from, to).await
        }
        .await;
        guard.disarm();
        outcome
    }

    /// RNFR/RNTO without the look: where the server renames over an existing
    /// file it does so in one step (the POSIX rename it maps to is atomic);
    /// where it refuses, so does this.
    async fn replace(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        // Marks the session when this command is dropped before it
        // returns: the next command redials instead of reading this
        // one's late reply as its own (M3).
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome: Result<(), ProviderError> = async {
            if from.trim_end_matches('/') == to.trim_end_matches('/') {
                return Ok(());
            }
            self.rename_on_server(from, to).await
        }
        .await;
        guard.disarm();
        outcome
    }

    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        // Marks the session when this command is dropped before it
        // returns: the next command redials instead of reading this
        // one's late reply as its own (M3).
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome: Result<RemoteEntry, ProviderError> = async {
            self.redial_if_a_reply_is_pending().await?;
            // The read before it can have ended the session with its bytes
            // already in hand (`read_range`): dialled again, as it does.
            self.ensure_connected().await?;
            match self.stat_inner(path).await {
                Ok(entry) => Ok(entry),
                Err(err) if Self::read_may_redial(&err) => {
                    self.reconnect_after_data_error("STAT", path, &err).await?;
                    self.stat_inner(path).await
                }
                Err(err) => Err(err),
            }
        }
        .await;
        let outcome = match outcome {
            Err(err) => Err(self.let_go_if_ended(err).await),
            entry => entry,
        };
        guard.disarm();
        outcome
    }

    async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
        // Marks the session when this command is dropped before it
        // returns: the next command redials instead of reading this
        // one's late reply as its own (M3).
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome: Result<u64, ProviderError> = async {
            self.redial_if_a_reply_is_pending().await?;
            // As in `stat`.
            self.ensure_connected().await?;
            match self.size_inner(path).await {
                Ok(size) => Ok(size),
                // The question moves no data, so asking again repeats nothing.
                Err(err) if Self::read_may_redial(&err) || self.session_ended(&err).await => {
                    self.reconnect_after_data_error("SIZE", path, &err).await?;
                    self.size_inner(path).await
                }
                Err(err) => Err(err),
            }
        }
        .await;
        let outcome = match outcome {
            Err(err) => Err(self.let_go_if_ended(err).await),
            size => size,
        };
        guard.disarm();
        outcome
    }

    async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
        // Marks the session when this command is dropped before it
        // returns: the next command redials instead of reading this
        // one's late reply as its own (M3).
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome: Result<bool, ProviderError> = async {
            match self.stat(path).await {
                Ok(_) => Ok(true),
                Err(ProviderError::NotFound(_)) => Ok(false),
                Err(e) => Err(e),
            }
        }
        .await;
        guard.disarm();
        outcome
    }

    async fn keep_alive(&mut self) -> Result<(), ProviderError> {
        // Marks the session when this command is dropped before it
        // returns: the next command redials instead of reading this
        // one's late reply as its own (M3).
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome: Result<(), ProviderError> = async {
            self.redial_if_a_reply_is_pending().await?;
            let stream = self.stream_mut()?;
            stream.noop().await.map_err(|e| ftp_failure(&e))?;
            Ok(())
        }
        .await;
        guard.disarm();
        outcome
    }

    async fn server_info(&mut self) -> Result<String, ProviderError> {
        // Marks the session when this command is dropped before it
        // returns: the next command redials instead of reading this
        // one's late reply as its own (M3).
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome: Result<String, ProviderError> = async {
            self.redial_if_a_reply_is_pending().await?;
            // FTP doesn't have a standard server info command
            // Return basic connection info
            Ok(format!(
                "FTP Server: {}:{}",
                self.config.host, self.config.port
            ))
        }
        .await;
        guard.disarm();
        outcome
    }

    fn supports_find(&self) -> bool {
        true
    }

    async fn find(&mut self, path: &str, pattern: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        // Marks the session when this command is dropped before it
        // returns: the next command redials instead of reading this
        // one's late reply as its own (M3).
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome: Result<Vec<RemoteEntry>, ProviderError> = async {
            let matcher = GlobBuilder::new(pattern)
                .case_insensitive(true)
                .literal_separator(true)
                .build()
                .map_err(|e| {
                    ProviderError::InvalidConfig(format!(
                        "Invalid find pattern '{}': {}",
                        pattern, e
                    ))
                })?
                .compile_matcher();
            let mut results = Vec::new();
            let search_path = if path.is_empty() || path == "." {
                self.current_path.clone()
            } else {
                path.to_string()
            };
            let mut walk = crate::sync_core::FindWalk::new(&search_path);
            let root = search_path.clone();
            let mut dirs_to_scan = vec![search_path];

            while let Some(dir) = dirs_to_scan.pop() {
                // `current_path` stays the session's folder: a redial inside the
                // listing goes back to it, and relative commands act there.
                let saved = self.current_path.clone();
                let entries = match self.list(&dir).await {
                    Ok(e) => e,
                    // A folder searched that cannot be read is not an empty result,
                    // and a failure that is not about one folder fails the search.
                    Err(e) if dir == root || !super::listing_failure_is_the_folders(&e) => {
                        // The server may stand in the failed folder: relative commands
                        // after this would act there. A lost connection has none to move.
                        // Restore this stream within the existing bound. Public cd now
                        // retries navigation and must not redial during error cleanup.
                        match tokio::time::timeout(
                            std::time::Duration::from_secs(5),
                            self.restore_cwd(&saved),
                        )
                        .await
                        {
                            Ok(Ok(())) => {}
                            Ok(Err(_)) => self.current_path = saved,
                            Err(_) => {
                                // CWD may still owe a reply: never reuse this stream.
                                self.stream = None;
                                self.current_path = saved;
                            }
                        }
                        return Err(e);
                    }
                    Err(_) => {
                        self.current_path = saved;
                        continue;
                    }
                };

                // A row whose name points outside the folder searched, or back
                // onto it, is neither followed nor reported: skipped with a
                // warning, as a folder that cannot be listed is skipped.
                let sorted = walk.sort(&dir, entries);
                for (path, step) in &sorted.refused {
                    tracing::warn!(
                        "[FTP] find: skipping {path:?}, named in {dir}: {}",
                        step.reason()
                    );
                }
                dirs_to_scan.extend(sorted.follow);
                for entry in sorted.entries {
                    if matcher.is_match(&entry.name) {
                        results.push(entry);
                        if results.len() >= 500 {
                            return Ok(results);
                        }
                    }
                }
            }

            Ok(results)
        }
        .await;
        guard.disarm();
        outcome
    }

    fn supports_resume(&self) -> bool {
        true
    }

    /// FTP appends with APPE, which [`Self::resume_upload`] below uses, so
    /// the wire can do it. The resume itself still runs only on the proof
    /// `upload_resume::plan_upload` checks; this answers only whether an
    /// append path exists.
    fn supports_resume_upload_append(&self) -> bool {
        true
    }

    fn resume_target(&self, _remote_path: &str) -> Option<crate::transfer_dag::EndpointIdentity> {
        Some(crate::transfer_dag::EndpointIdentity {
            protocol: self.provider_type().to_string(),
            host: format!(
                "{}:{}",
                self.config.host.trim().to_ascii_lowercase(),
                self.config.port
            ),
            account: self.config.username.clone(),
        })
    }

    async fn resume_download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        offset: u64,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        // Marks the session when this command is dropped before it
        // returns: the next command redials instead of reading this
        // one's late reply as its own (M3).
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome: Result<(), ProviderError> = async {
            self.download_time.begin();
            // Out of place this provider keeps no part: its downloads write
            // through `AtomicFile`, which removes its temporary when it fails. An
            // offset handed in out of place was measured on someone else's part
            // (a crash leftover, another server's download), and writing the
            // tail at it into the destination joined two files, or left a run of
            // zeros where the destination was missing. In place the destination
            // is the part, gone on from at `offset` as before.
            // In place, a server that cannot restart gets the whole file again
            // from byte 0: `download` writes the destination from the start.
            if !super::atomic_write::inplace_active() || self.restart_unsupported {
                return self.download(remote_path, local_path, on_progress).await;
            }
            Self::refuse_line_breaks("resuming", remote_path)?;
            self.redial_if_a_reply_is_pending().await?;
            use tokio::io::{AsyncSeekExt, AsyncWriteExt as _};

            // PD-FTP-1: the transfer executor calls `resume_download()` instead of
            // `download()` whenever a retry carries a partial offset, so a resumed
            // download on a `clone_for_transfer()` pool worker hit `NotConnected`.
            // Dial the connection first, symmetric with `download()`/`upload()`/
            // `read_range()`. A no-op when already connected.
            self.ensure_connected().await?;

            let stream = self.stream_mut()?;

            // Get total file size. Same reading as `download`, and the case is more
            // likely here rather than less: between the interrupted attempt and the
            // resume there is time for the remote file to go away, and a resume of
            // something that is no longer there is exactly the condition this is
            // for. Any other SIZE failure keeps the previous fallback.
            let total_size = match stream.size(remote_path).await {
                Ok(size) => size as u64,
                Err(err) => match Self::classify_missing_path("resuming", remote_path, &err) {
                    Some(missing) => return Err(missing),
                    None => 0,
                },
            };

            // No TYPE I here: connect() already put the session in binary mode
            // (the same invariant upload_single relies on).

            // Queue the offset; suppaftp sends REST immediately before RETR, after PASV.
            stream.resume_transfer(offset as usize).await.map_err(|e| {
                ProviderError::TransferFailed(format!(
                    "Failed to prepare FTP restart offset: {}",
                    ftp_error_text(&e)
                ))
            })?;

            // Retrieve from offset
            let opened = match Self::open_with_cap(stream.retr_as_stream(remote_path)).await {
                Ok(opened) => opened,
                Err(err) => {
                    let refused = self.refused_restart_open("resuming", remote_path, offset, err);
                    if !matches!(refused, ProviderError::NotSupported(_)) {
                        return Err(refused);
                    }
                    // No restart at all on this server: start again from byte 0
                    // instead of failing every attempt at the same offset.
                    self.restart_unsupported = true;
                    tracing::warn!("{refused}; downloading {remote_path} again from byte 0");
                    return self.download(remote_path, local_path, on_progress).await;
                }
            };
            let data_stream = match opened {
                Some(data_stream) => data_stream,
                None => return Err(self.after_timed_out_open("resuming", remote_path).await),
            };

            // H3: Stream directly to file instead of buffering entire file in memory
            let mut file = tokio::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(local_path)
                .await
                .map_err(ProviderError::IoError)?;

            // Seek to the resume offset (no set_len: preserve existing bytes before offset)
            file.seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(ProviderError::IoError)?;

            // Stream chunks from FTP data stream directly to disk
            let mut transferred = offset;
            let mut buf = vec![0u8; 64 * 1024]; // 64 KB chunks
            let mut channel = DataChannel::new(self, data_stream, "resuming", remote_path);
            loop {
                let n = channel.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                crate::transfer_dag::throttle::charge(
                    crate::transfer_dag::governor::TransferDirection::Download,
                    n as u64,
                )
                .await;
                file.write_all(&buf[..n])
                    .await
                    .map_err(ProviderError::IoError)?;
                transferred += n as u64;

                if let Some(ref progress) = on_progress {
                    progress(transferred, total_size);
                }
            }

            // The channel is released AFTER the local flush, not before: its `Drop`
            // is the only thing that poisons the session, and a flush that fails
            // between the two would otherwise drop an unfinished stream while
            // leaving the session alive. suppaftp 12 drains that `226` before the
            // next command, so it is no longer read as that command's answer, but
            // the transfer's own verdict would be lost with it.
            file.flush().await.map_err(ProviderError::IoError)?;
            channel
                .close()
                .await?
                .map_err(Self::transfer_verdict_error)?;

            Ok(())
        }
        .await;
        guard.disarm();
        outcome
    }

    async fn append_tail(
        &mut self,
        source: std::fs::File,
        remote_path: &str,
        offset: u64,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        // Marks the session when this command is dropped before it
        // returns: the next command redials instead of reading this
        // one's late reply as its own (M3).
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome: Result<(), ProviderError> = async {
            Self::refuse_line_breaks("uploading", remote_path)?;
            self.redial_if_a_reply_is_pending().await?;
            use tokio::io::{AsyncReadExt, AsyncSeekExt};

            let mut file = tokio::fs::File::from_std(source);
            let local_meta = file.metadata().await.map_err(ProviderError::IoError)?;
            let total_size = local_meta.len();
            // As in `upload_single`: the time of the bytes sent, read from the
            // open file as the resume starts.
            let local_modified = local_meta.modified().ok();

            if offset >= total_size {
                return Ok(()); // Nothing to upload
            }

            file.seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(ProviderError::IoError)?;

            // APPE writes at whatever the end of the file is when it runs. A
            // server still storing the last bytes of the interrupted upload
            // makes the file longer than the caller measured, and the tail
            // would land after bytes it repeats. Refused before any byte is
            // sent: a rerun measures again. The reads that proved the partial
            // can have ended the session with their bytes already in hand, so
            // it is dialled again first, as `upload` and `read_range` do.
            self.ensure_connected().await?;
            let held = self.size_inner(remote_path).await?;
            if held != offset {
                return Err(ProviderError::TransferFailed(format!(
                    "cannot resume at byte {offset}: {remote_path} holds {held} bytes now"
                )));
            }

            let stream = self.stream_mut()?;

            // No TYPE I here: connect() already put the session in binary mode
            // (the same invariant upload_single relies on).

            // Open the data channel under the cap every other open on this provider
            // already had. `append_file` did the open AND the whole transfer in one
            // call, so there was nowhere for the cap to sit, and an `APPE` the
            // server takes without answering waited for as long as the process
            // lived: the one transfer entry point still unbounded. Same shape as
            // `upload_single`, one verb apart.
            let opened = match Self::open_with_cap(stream.append_with_stream(remote_path)).await {
                Ok(opened) => opened,
                Err(err) => return Err(self.refused_store(remote_path, err)),
            };
            let data_stream = match opened {
                Some(data_stream) => data_stream,
                None => {
                    return Err(self
                        .after_timed_out_open("resuming the upload of", remote_path)
                        .await)
                }
            };
            // From here the server considers the data channel open, and every exit
            // below has to leave the session in a state the next command can trust.
            // The guard owns the channel: an error propagated with `?` drops it, and
            // `Drop` takes the session rather than handing on one whose data channel
            // was never closed. That covers the exit this type never sees as well,
            // the failure reading the LOCAL file below, which is not a channel
            // operation and still leaves the channel open behind it.
            let mut channel =
                DataChannel::new(self, data_stream, "resuming the upload of", remote_path);

            let mut chunk = [0u8; 65536];
            let mut sent = offset;
            loop {
                let n = file
                    .read(&mut chunk)
                    .await
                    .map_err(ProviderError::IoError)?;
                if n == 0 {
                    break;
                }
                crate::transfer_dag::throttle::charge(
                    crate::transfer_dag::governor::TransferDirection::Upload,
                    n as u64,
                )
                .await;
                channel.write_all(&chunk[..n]).await?;
                sent += n as u64;
                if let Some(ref progress) = on_progress {
                    progress(sent, total_size);
                }
            }

            channel.flush().await?;
            // The end of data as `upload_single` signals it: `close` sends our
            // close_notify and FIN after the last byte, then reads the 226.
            if let Err(e) = channel.close_upload().await? {
                // The finalise is the last word on the transfer. A failure here
                // leaves the control channel mid-sentence, and the guard is already
                // settled, so nothing else would discard it: do it here.
                self.stream = None;
                return Err(Self::transfer_verdict_error(e));
            }

            // The file can still have grown between that check and the APPE,
            // and the 226 does not say where the tail landed: only the length
            // does. One question that failed is asked again on a new session,
            // since a server that is closing this one (421) answers nothing
            // more on it; without an answer the resume is not a success.
            let stored = match self.size_inner(remote_path).await {
                Ok(stored) => stored,
                Err(_) => {
                    self.stream = None;
                    self.ensure_connected().await?;
                    self.size_inner(remote_path).await.map_err(|e| {
                        ProviderError::TransferFailed(format!(
                            "the length of {remote_path} after the resume could not be \
                             confirmed ({e}): upload it again whole"
                        ))
                    })?
                }
            };
            if stored != total_size {
                return Err(ProviderError::TransferFailed(format!(
                    "{remote_path} holds {stored} bytes after the resume instead of \
                     {total_size}: upload it again whole"
                )));
            }
            self.preserve_remote_mtime(remote_path, local_modified)
                .await;

            if let Some(progress) = on_progress {
                progress(total_size, total_size);
            }

            Ok(())
        }
        .await;
        guard.disarm();
        outcome
    }

    fn supports_chmod(&self) -> bool {
        true
    }

    /// `SITE CHMOD` through [`Self::site_command`], so it has a deadline and
    /// takes any 2xx as done (vsftpd and others do not all answer `200`).
    async fn chmod(&mut self, path: &str, mode: u32) -> Result<(), ProviderError> {
        // Marks the session when this command is dropped before it
        // returns: the next command redials instead of reading this
        // one's late reply as its own (M3).
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome: Result<(), ProviderError> = async {
            use ftp_site::{NotSentReason, SiteOutcome, UnknownCause};

            let args =
                ftp_site::SiteArgs::verbatim(format!("CHMOD {mode:o} {path}")).map_err(|_| {
                    ProviderError::InvalidPath(format!("cannot send SITE CHMOD for {path:?}"))
                })?;
            // A standard verb with a one-line reply: no settle window, so a
            // recursive chmod does not wait after every file.
            let opts = ftp_site::SiteOptions::default().with_settle(std::time::Duration::ZERO);
            match self.site_command(&args, &opts).await {
                SiteOutcome::Replied { reply, .. } if (200..300).contains(&reply.code) => Ok(()),
                // The status alone, never the reply's text (T8).
                SiteOutcome::Replied { reply, .. } => Err(ProviderError::FtpRefused {
                    code: reply.code,
                    during: format!(" (while changing the mode of {path})"),
                }),
                SiteOutcome::NotSent(NotSentReason::NotConnected) => {
                    Err(ProviderError::NotConnected)
                }
                SiteOutcome::NotSent(reason) => Err(ProviderError::ConnectionFailed(format!(
                    "SITE CHMOD on {path} was not sent: {reason:?}"
                ))),
                SiteOutcome::Unknown {
                    cause: UnknownCause::Timeout,
                    ..
                } => Err(ProviderError::Timeout),
                SiteOutcome::Unknown { cause, .. } => Err(ProviderError::ConnectionLost(format!(
                    "no complete reply to SITE CHMOD on {path} ({cause:?})"
                ))),
            }
        }
        .await;
        guard.disarm();
        outcome
    }

    fn supports_checksum(&self) -> bool {
        self.hash.any()
    }

    /// MLSD dates are UTC to the second (RFC 3659). A session that lists with
    /// `LIST` (no MLSD, or MLSD that broke, which never comes back) reads the
    /// server's local time with no zone, so its dates are not comparable.
    fn mtime_precision(&self) -> Option<std::time::Duration> {
        self.mlsd_supported
            .then_some(std::time::Duration::from_secs(1))
    }

    /// Narrowed to what THIS server advertised in FEAT, which is the whole
    /// point on FTP: the matrix lists the algorithms the protocol can carry,
    /// but a server whose `HASH` line lists SHA-1 and SHA-256, or which
    /// offers only `XCRC`, can produce those and nothing else, and the user
    /// should read that instead of clicking to find out. A `HASH` line that
    /// lists no algorithm says nothing about them, so the matrix stands.
    fn checksum_capability(&self, _path: &str) -> ChecksumCapability {
        if !self.hash.any() {
            return ChecksumCapability::default();
        }
        let base = checksum_matrix::capability(self.provider_type());
        match self.hash.offered() {
            Some(algorithms) => ChecksumCapability { algorithms, ..base },
            None => base,
        }
    }

    /// With no algorithm asked for, SHA-256 when the server offers it, since
    /// that is the one the sync engine compares; otherwise whatever the
    /// server has selected for `HASH`, or its first legacy verb.
    async fn checksum(
        &mut self,
        path: &str,
    ) -> Result<std::collections::HashMap<String, String>, ProviderError> {
        // Marks the session when this command is dropped before it
        // returns: the next command redials instead of reading this
        // one's late reply as its own (M3).
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome: Result<std::collections::HashMap<String, String>, ProviderError> = async {
            self.redial_if_a_reply_is_pending().await?;
            self.remote_checksum(path, None).await
        }
        .await;
        guard.disarm();
        outcome
    }

    async fn checksum_for(
        &mut self,
        path: &str,
        algorithm: &str,
    ) -> Result<std::collections::HashMap<String, String>, ProviderError> {
        // Marks the session when this command is dropped before it
        // returns: the next command redials instead of reading this
        // one's late reply as its own (M3).
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let outcome: Result<std::collections::HashMap<String, String>, ProviderError> = async {
            self.redial_if_a_reply_is_pending().await?;
            self.remote_checksum(path, Some(algorithm)).await
        }
        .await;
        guard.disarm();
        outcome
    }

    fn transfer_optimization_hints(&self) -> super::TransferOptimizationHints {
        // Shaped-graph multipart trait (S3-T09): intentionally NotSupported
        // by design on FTP and FTPS.
        //
        // The FTP protocol (RFC 959 + RFC 3659 + RFC 4217) has no native
        // notion of independent "parts" that can be uploaded out of order
        // and stitched together at commit time: STOR is monolithic, REST
        // only rewinds the byte offset on a single transfer stream, and
        // APPE concatenates without ordering guarantees across multiple
        // sessions. Real file-level parallelism on FTP comes from
        // re-dialling N independent control connections via the dedicated
        // `FtpSessionPool`/`FtpDownloadExecutor` (see
        // `transfer_executor_kind` below: `FtpConnectionPool` once a
        // connection spec exists). Wiring a fake-multipart shim that
        // sliced one upload into REST/STOR pairs across one connection
        // would not improve resumability and would defeat the executor
        // pool, so we leave `supports_multipart=false` and let the runner
        // pick the legacy single-stream path with REST-based resume.
        super::TransferOptimizationHints {
            supports_resume_download: true,
            supports_resume_upload: true,
            supports_range_download: true,
            ..Default::default()
        }
    }

    /// PD-FTP-1: advertise real file-level parallelism only once a
    /// connection spec exists to re-dial independent FTP connections from.
    /// Without it (never connected) FTP stays a single locked lease:
    /// honest non-regression, no overclaim. The legacy GUI FTP transfer
    /// path uses its own dedicated `FtpSessionPool`/`FtpDownloadExecutor`
    /// and never consults this, so it is unaffected (no double pool).
    fn transfer_executor_kind(&self) -> ProviderTransferExecutorKind {
        if self.connection_spec.is_some() {
            ProviderTransferExecutorKind::FtpConnectionPool
        } else {
            ProviderTransferExecutorKind::LockedSingle
        }
    }

    /// File-level clone-pool cap for the shared provider executor
    /// (CLI multi-file batch, PD-FTP-1). Aligned with the FTP/FTPS speed
    /// button's Maximum (5x) tier so a Max-preset multi-file run actually
    /// dials up to 5 independent FTP connections instead of silently
    /// clamping to 4. Each lease is a full independent FTP connection; the
    /// legacy GUI FTP transfer path uses its own dedicated `FtpSessionPool`
    /// and never consults this, so it is unaffected. Raise further only
    /// after a live benchmark on the target server says it pays.
    fn transfer_executor_max_sessions(&self) -> u16 {
        5
    }

    /// Produce an independent transfer worker. It is **not connected**: it
    /// carries only the connection spec and dials its own separate FTP
    /// connection lazily on the first transfer (`ensure_connected`). No
    /// control/data connection is shared, so N workers are N independent
    /// connections, exactly like the SFTP pool.
    fn clone_for_transfer(&self) -> Result<Box<dyn StorageProvider>, ProviderError> {
        let spec = self.connection_spec.clone().ok_or_else(|| {
            ProviderError::NotSupported(
                "FTP clone_for_transfer requires a captured connection spec".to_string(),
            )
        })?;
        let mut worker = FtpProvider::new(spec.clone());
        worker.listing_session = Arc::clone(&self.listing_session);
        worker.buffer_size = self.buffer_size;
        worker.connection_spec = Some(spec);
        worker.multi_thread_streams = self.multi_thread_streams;
        worker.multi_thread_cutoff = self.multi_thread_cutoff;
        // Same server, same answer: a worker need not pay one refused REST
        // to learn what this session already knows.
        worker.restart_unsupported = self.restart_unsupported;
        Ok(Box::new(worker))
    }

    /// PD-FTP-2: opt into warm-connection reuse. An FTP worker keeps its
    /// control connection open across files (`download`/`upload` short-circuit
    /// `ensure_connected` when already connected and transfer by absolute path),
    /// so the shared executor can recycle it instead of re-dialling per file,
    /// which is exactly the per-file handshake cost that left multi-file FTP
    /// behind rclone. Only warm workers from SUCCESSFUL transfers are recycled.
    fn supports_transfer_worker_reuse(&self) -> bool {
        true
    }

    fn set_chunk_sizes(&mut self, upload: Option<u64>, download: Option<u64>) {
        // Cap at 16 MB. BUFFER-01: FTP uses a single transfer buffer for both
        // directions; apply the larger of --chunk-size/--buffer-size deterministically
        // (the previous `.or()` silently dropped --buffer-size whenever --chunk-size
        // was also set).
        let cap = 16 * 1024 * 1024;
        if let Some(size) = upload.into_iter().chain(download).max() {
            self.buffer_size = (size as usize).clamp(4096, cap);
        }
    }

    /// PD-FTP-1: opt into intra-file parallelism. `streams <= 1` keeps the
    /// single-stream path (honest default). `cutoff` floors at 1 MiB so a
    /// degenerate value can never split a tiny file into N handshakes. The
    /// intra-file path additionally requires a real connection spec
    /// (`FtpConnectionPool`) at `download()` time, so a not-connected
    /// provider never overclaims.
    fn set_multi_thread_download(&mut self, streams: usize, cutoff_bytes: u64) {
        self.multi_thread_streams = streams.clamp(1, FTP_MULTI_THREAD_MAX_STREAMS);
        self.multi_thread_cutoff = cutoff_bytes.max(FTP_MULTI_THREAD_CUTOFF_FLOOR);
    }

    fn multi_thread_cutoff_floor(&self) -> u64 {
        FTP_MULTI_THREAD_CUTOFF_FLOOR
    }

    fn planned_download_segments(&self, file_size: u64) -> usize {
        crate::provider_transfer_executor::plan_segment_count(
            file_size,
            self.multi_thread_streams,
            FTP_MULTI_THREAD_MAX_STREAMS,
            crate::provider_transfer_executor::SegmentCutoff::Explicit(self.multi_thread_cutoff),
            FTP_MULTI_THREAD_CUTOFF_FLOOR,
        )
    }

    async fn read_range(
        &mut self,
        path: &str,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, ProviderError> {
        // Marks the session when this command is dropped before it
        // returns: the next command redials instead of reading this
        // one's late reply as its own (M3).
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let mut had_session = false;
        let outcome: Result<Vec<u8>, ProviderError> = async {
            Self::refuse_line_breaks("reading a range of", path)?;
            self.redial_if_a_reply_is_pending().await?;
            const MAX_READ_RANGE: u64 = 100 * 1024 * 1024; // 100 MB
            if len > MAX_READ_RANGE {
                return Err(ProviderError::Other(format!(
                    "Read range size {} exceeds maximum {} bytes",
                    len, MAX_READ_RANGE
                )));
            }

            // PD-FTP-1 mirror of the SFTP path: clone-for-transfer workers
            // start unconnected and self-dial on first transfer. The GUI
            // segmented engine calls `read_range` directly on the pool
            // worker, so without this self-dial every segmented download
            // against a clone pool fails with `Not connected`.
            self.ensure_connected().await?;
            had_session = true;
            // Already refused once on this server: the same REST would cost a
            // passive connection and be refused again. Byte 0 needs no REST.
            if offset > 0 && self.restart_unsupported {
                return Err(ProviderError::NotSupported(Self::doing(
                    "reading a range of",
                    &format!("{path} from byte {offset}"),
                    "the server does not support restarting a transfer",
                )));
            }
            // No TYPE I here: connect() already put the session in binary mode
            // (the same invariant upload_single relies on).
            let stream = self.stream_mut()?;

            // Queue the offset; REST is sent by the next RETR, after PASV.
            stream.resume_transfer(offset as usize).await.map_err(|e| {
                ProviderError::TransferFailed(format!(
                "Failed to prepare FTP restart offset: {}",
                ftp_error_text(&e)
            ))
            })?;

            let opened = match Self::open_with_cap(stream.retr_as_stream(path)).await {
                Ok(opened) => opened,
                Err(err) => {
                    let refused = self.refused_restart_open("reading a range of", path, offset, err);
                    if matches!(refused, ProviderError::NotSupported(_)) {
                        self.restart_unsupported = true;
                    }
                    return Err(refused);
                }
            };
            let data_stream = match opened {
                Some(data_stream) => data_stream,
                None => return Err(self.after_timed_out_open("reading a range of", path).await),
            };

            // Read exactly `len` bytes (or until EOF if file is shorter).
            //
            // The destination IS the read buffer here, a moving slice of it, which
            // is why the channel takes the slice per read instead of owning one.
            let mut buf = vec![0u8; len as usize];
            let mut total_read = 0usize;
            let mut channel = DataChannel::new(self, data_stream, "reading a range of", path);
            while total_read < len as usize {
                let n = channel.read(&mut buf[total_read..]).await?;
                if n == 0 {
                    break;
                }
                total_read += n;
            }
            let read_whole = total_read == len as usize;
            buf.truncate(total_read);

            if read_whole {
                // Bounded FTP reads intentionally stop before EOF. The bytes asked
                // for arrived whole, over TCP or TLS, and what the server says about
                // the early close concerns only the part it did not send; servers
                // say different things (`426` on vsftpd and ProFTPD, a `150 ...
                // seconds (measured here)` rate line on Pure-FTPd, which reuses the
                // code of its last reply). Any reply is accepted, and a session
                // that did not end on `226` or `250` is closed rather than trusted. A server
                // that never answers is not waited for past the budget: the
                // dropped close takes the session.
                match tokio::time::timeout(EARLY_STOP_BUDGET, channel.close()).await {
                    Ok(Ok(Ok(()))) => {}
                    Ok(Ok(Err(err))) => {
                        tracing::debug!(
                            "reading a range of {path}: {err} after the range was read whole"
                        );
                        let _ = self.disconnect().await;
                    }
                    Ok(Err(_)) | Err(_) => {}
                }
                return Ok(buf);
            }

            // A read that ended SHORT of the range is another matter: a file that
            // ends inside the range is confirmed with `226`, and an error after a
            // short read is the server cutting the transfer, so those bytes are not
            // the range.
            if let Err(err) = channel.close().await? {
                let _ = self.disconnect().await;
                return Err(ProviderError::TransferFailed(format!(
                    "reading a range of {path}: the server ended the transfer after {total_read} of {len} bytes: {}",
                    ftp_error_text(&err)
                )));
            }

            Ok(buf)

        }
        .await;
        guard.disarm();
        // Several ways out of a range read close the session: the server's word
        // on an early close, its silence, a refused or a cut transfer. The
        // caller did not ask for that, and `list` or `mkdir` do not dial by
        // themselves: after a resumed upload, whose check reads two ranges, the
        // file panel answered "Not connected". The next command opens the
        // session again, in its folder.
        if had_session && self.stream.is_none() {
            self.abandoned_command.store(true, Ordering::Relaxed);
        }
        outcome
    }
}

// =============================================================================
// FTP Hash/Checksum Commands (B3)
// =============================================================================

/// Map an FTP server's hash-algorithm label (the leading token of a
/// RFC-draft `HASH` reply, or the implied algo of `XMD5`/`XCRC`/`XSHA1`)
/// to the canonical lowercase key shared by every
/// `StorageProvider::checksum()` impl and the `hashsum` / `lsjson --hash`
/// consumers. Separators and case vary across servers (`SHA-256`,
/// `sha256`, `SHA256`), so the label is normalised before matching; an
/// unrecognised label degrades to its lowercased, separator-stripped form
/// rather than being dropped (still server-side, just an exotic algo).
fn canonical_hash_key(server_algo: &str) -> String {
    let norm: String = server_algo
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_uppercase();
    match norm.as_str() {
        "SHA256" => "sha256",
        "SHA512" => "sha512",
        "SHA384" => "sha384",
        "SHA1" => "sha1",
        "MD5" => "md5",
        "CRC32" => "crc32",
        "ADLER32" => "adler32",
        _ => return norm.to_ascii_lowercase(),
    }
    .to_string()
}

/// The legacy digest verbs, each bound to one algorithm, in the order a
/// caller with no preference is served by them.
const LEGACY_HASH_VERBS: &[(&str, &str)] = &[("XMD5", "md5"), ("XCRC", "crc32"), ("XSHA1", "sha1")];

/// The algorithms the digest tab can show, in the order it lists them.
/// Anything else a server advertises is left out of the capability.
const FTP_OFFERED_ORDER: &[&str] = &["md5", "sha1", "sha256", "sha512", "crc32"];

/// How draft-bryan-ftp-hash spells an algorithm, for a `HASH` line that
/// lists none and so gives no spelling of its own.
fn draft_hash_label(key: &str) -> Option<&'static str> {
    match key {
        "md5" => Some("MD5"),
        "sha1" => Some("SHA-1"),
        "sha256" => Some("SHA-256"),
        "sha512" => Some("SHA-512"),
        "crc32" => Some("CRC32"),
        _ => None,
    }
}

/// What a server offers for remote digests, read from FEAT.
///
/// `HASH` (draft-bryan-ftp-hash) computes with the algorithm the CLIENT has
/// selected with `OPTS HASH`, from the list the FEAT line gives, with the
/// current one marked `*`: `HASH SHA-1;SHA-256*;SHA-512;MD5`. A client that
/// never selects gets the server's current algorithm for every request,
/// whatever it wanted. The legacy verbs (`XMD5`, `XSHA1`, `XCRC`) take no
/// selection: each computes its own algorithm.
#[derive(Debug, Clone, Default)]
struct FtpHashSupport {
    /// `HASH` is advertised.
    hash: bool,
    /// The algorithms its FEAT line lists, in the server's own spelling,
    /// which is what `OPTS HASH` has to send back. Empty when the line lists
    /// none.
    hash_algorithms: Vec<String>,
    /// The algorithm `HASH` uses right now on this session: the one FEAT
    /// marks `*`, then the last one `OPTS HASH` selected. `None` when not
    /// known, and then the algorithm is always selected before hashing.
    /// Reset with the rest of this struct at every `connect()`, which reads
    /// FEAT again on the new session.
    hash_selected: Option<String>,
    /// The legacy verbs advertised, from [`LEGACY_HASH_VERBS`].
    legacy: Vec<&'static str>,
}

/// How one digest request goes on the wire.
#[derive(Debug, PartialEq)]
enum HashRoute {
    /// `HASH`, after `OPTS HASH <select>` when `select` is set.
    Hash { select: Option<String> },
    /// A legacy verb and the canonical key of the algorithm it computes.
    Legacy(&'static str, &'static str),
}

impl FtpHashSupport {
    fn from_features(features: &suppaftp::types::Features) -> Self {
        let (hash_algorithms, hash_selected) = features
            .get("HASH")
            .and_then(|value| value.as_deref())
            .map(parse_hash_feat)
            .unwrap_or_default();
        Self {
            hash: features.contains_key("HASH"),
            hash_algorithms,
            hash_selected,
            legacy: LEGACY_HASH_VERBS
                .iter()
                .map(|(verb, _)| *verb)
                .filter(|verb| features.contains_key(*verb))
                .collect(),
        }
    }

    fn any(&self) -> bool {
        self.hash || !self.legacy.is_empty()
    }

    /// The canonical keys this server can produce, in the digest tab's
    /// order, or `None` when a `HASH` line without a list leaves that
    /// unknown.
    fn offered(&self) -> Option<Vec<String>> {
        if self.hash && self.hash_algorithms.is_empty() {
            return None;
        }
        let mut keys: Vec<String> = self
            .hash_algorithms
            .iter()
            .map(|label| canonical_hash_key(label))
            .collect();
        keys.extend(
            LEGACY_HASH_VERBS
                .iter()
                .filter(|(verb, _)| self.legacy.contains(verb))
                .map(|(_, key)| key.to_string()),
        );
        Some(
            FTP_OFFERED_ORDER
                .iter()
                .filter(|key| keys.iter().any(|k| k == *key))
                .map(|key| key.to_string())
                .collect(),
        )
    }

    /// How to compute the algorithm with canonical key `key`: `HASH` when its
    /// FEAT line lists it, the legacy verb bound to it otherwise, and `HASH`
    /// in the draft's spelling when the line lists nothing, letting the
    /// server refuse. `None` when the server has no way to compute it.
    fn route(&self, key: &str) -> Option<HashRoute> {
        let listed = if self.hash {
            self.hash_algorithms
                .iter()
                .find(|label| canonical_hash_key(label) == key)
                .cloned()
        } else {
            None
        };
        let label = match listed {
            Some(label) => label,
            None => {
                if let Some(&(verb, key)) = LEGACY_HASH_VERBS
                    .iter()
                    .find(|(verb, k)| *k == key && self.legacy.contains(verb))
                {
                    return Some(HashRoute::Legacy(verb, key));
                }
                if !(self.hash && self.hash_algorithms.is_empty()) {
                    return None;
                }
                draft_hash_label(key)?.to_string()
            }
        };
        let already_selected = self
            .hash_selected
            .as_deref()
            .is_some_and(|selected| selected.eq_ignore_ascii_case(&label));
        Some(HashRoute::Hash {
            select: (!already_selected).then_some(label),
        })
    }

    /// The route for a caller with no preference: SHA-256 when the server
    /// lists it or has it selected, because that is the digest the sync
    /// engine compares; otherwise `HASH` with whatever the server has
    /// selected, or the first legacy verb.
    fn default_route(&self) -> Option<HashRoute> {
        let sha256_known = self
            .hash_algorithms
            .iter()
            .chain(self.hash_selected.iter())
            .any(|label| canonical_hash_key(label) == "sha256");
        if self.hash && sha256_known {
            return self.route("sha256");
        }
        if self.hash {
            return Some(HashRoute::Hash { select: None });
        }
        LEGACY_HASH_VERBS
            .iter()
            .find(|(verb, _)| self.legacy.contains(verb))
            .map(|&(verb, key)| HashRoute::Legacy(verb, key))
    }
}

/// The algorithms a FEAT `HASH` line lists, in the server's spelling, and the
/// one it marks `*` as currently selected.
fn parse_hash_feat(value: &str) -> (Vec<String>, Option<String>) {
    let mut algorithms = Vec::new();
    let mut selected = None;
    for entry in value.split(';') {
        let entry = entry.trim();
        let (label, is_selected) = match entry.strip_suffix('*') {
            Some(label) => (label.trim(), true),
            None => (entry, false),
        };
        if label.is_empty() {
            continue;
        }
        if is_selected {
            selected = Some(label.to_string());
        }
        algorithms.push(label.to_string());
    }
    (algorithms, selected)
}

/// What follows a SITE command's final reply on the control connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AfterSiteReply {
    /// Nothing within the settle window: the session stays as it is.
    Clean,
    /// Another reply: the next command would read it as its own.
    Surplus,
    /// The server closed the connection (end of file or a socket error).
    Closed,
}

/// The lines of an FTP reply without their status code, last line first.
/// suppaftp hands a custom command's reply back whole, `213 ` and line
/// endings included, and a multi-line reply puts its answer on the final
/// line: ProFTPD's mod_digest opens with `213-Computing SHA-1 digest`.
fn reply_lines(body: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(body)
        .lines()
        .map(|line| {
            let line = line.trim();
            let bytes = line.as_bytes();
            let coded = bytes.len() >= 4
                && bytes[..3].iter().all(u8::is_ascii_digit)
                && matches!(bytes[3], b' ' | b'-');
            if coded {
                line[4..].trim().to_string()
            } else {
                line.to_string()
            }
        })
        .filter(|line| !line.is_empty())
        .rev()
        .collect()
}

fn is_hex_digest(token: &str) -> bool {
    !token.is_empty() && token.chars().all(|c| c.is_ascii_hexdigit())
}

/// A `HASH` reply, `<algo> <start>-<end> <hex> <path>`, as the canonical key
/// of the algorithm it names and the lowercase digest. `None` for anything
/// else, rather than a field taken from the wrong position.
fn parse_hash_reply(body: &[u8]) -> Option<(String, String)> {
    reply_lines(body).iter().find_map(|line| {
        let fields: Vec<&str> = line.splitn(4, ' ').collect();
        let (algo, hex) = match fields.as_slice() {
            [algo, _range, hex, ..] => (*algo, *hex),
            _ => return None,
        };
        is_hex_digest(hex).then(|| (canonical_hash_key(algo), hex.to_ascii_lowercase()))
    })
}

/// A legacy verb's reply, `<code> <HEX>`, some servers appending the path.
fn parse_legacy_reply(body: &[u8]) -> Option<String> {
    reply_lines(body).iter().find_map(|line| {
        let token = line.split_whitespace().next()?;
        let token = token
            .strip_prefix("0x")
            .or_else(|| token.strip_prefix("0X"))
            .unwrap_or(token);
        is_hex_digest(token).then(|| token.to_ascii_lowercase())
    })
}

/// How long a data transfer may go without a single byte arriving.
///
/// INACTIVITY, not total duration. A cap on the whole transfer would kill a
/// legitimate multi-gigabyte download on a slow line, which is a worse defect
/// than the one being removed and one we would hear about from a user rather
/// than find ourselves.
///
/// The value and the shape both follow what this codebase already does:
/// `providers::filen` and `providers::mega_native` build their HTTP clients
/// with `read_timeout(1800)`, which is reqwest's between-reads limit. FTP was
/// the only transfer path in the tree with no deadline of any kind, so this is
/// not a new mechanism, it is the existing one reaching the provider that
/// lacked it.
/// How long OPENING a data channel may take before we stop waiting.
///
/// Total, not inactivity: an open has no bytes to be idle about, and its whole
/// job is bounded work. Thirty seconds sits far from both edges of what has been
/// measured. A healthy open against the lab completes in 0.116s, three orders of
/// magnitude below this; the hang was still unresolved at 120s, which was the
/// probe's own cap rather than a limit of the wait. A cap near the first would
/// turn a slow-but-working handshake into a failure; one near the second would
/// take minutes to say what it can say in seconds. Written here rather than
/// inlined because the next person to change it needs the two numbers it sits
/// between.
const OPEN_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);

/// How long a `SIZE` may go unanswered. It is one line on the control channel,
/// asked before and after a resumed upload: without a cap a server that stops
/// answering there would hold an upload it already confirmed. Shorter in the
/// unit tests, which wait it out.
const SIZE_BUDGET: std::time::Duration =
    std::time::Duration::from_secs(if cfg!(test) { 3 } else { 30 });

/// Total cap on a whole listing, and total is the point.
///
/// A transfer wants an INACTIVITY bound, because a large file legitimately takes
/// hours and a total cap would kill it. A listing is the opposite: it has an
/// intrinsic size, so an inactivity bound would never fire against a server that
/// dribbles a row at a time, and a total one is the only kind that can.
///
/// Five minutes is a LIVENESS limit, not a performance one: anything under it is
/// allowed, and the number exists so that a listing which will never finish stops
/// instead of waiting forever. It is deliberately far above the twin's
/// `list_timeout` of 30s in `src/ftp.rs`, which is a total cap too and may well be
/// truncating legitimate listings of large directories on slow links. That is an
/// open question with its own measurement, and copying the number would have
/// inherited the answer without asking it.
const LIST_BUDGET: std::time::Duration = std::time::Duration::from_secs(300);

const DATA_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1800);

/// How long the data may stay silent AFTER the server has spoken on control.
///
/// Reading the first byte of a reply only works in the clear. Under FTPS the
/// control channel carries TLS records, and a record opens with a ContentType
/// in 0x14..0x18 while ASCII `4` and `5` are 0x34 and 0x35: the sets do not
/// intersect, so no server can put a reply's digits there. That is the
/// protocol, not an observation, and it means the classification below cannot
/// work on an encrypted control channel. Without this, an FTPS user got the
/// full 1800 seconds, which is what the connection did before any of this.
///
/// What survives encryption is the READINESS. The server spoke, even if what it
/// said is unreadable from this side of the TLS layer, and during a healthy
/// transfer it has no reason to: the preliminary reply was consumed when the
/// data channel opened, and the completion reply comes after the data are done.
///
/// So a reply arriving mid-transfer SHORTENS the deadline instead of ending the
/// wait, and the deadline is inactivity rather than a grace period. That is
/// what makes it safe. A transfer finishing normally keeps delivering the bytes
/// already in flight, each one resets the timer, and this never fires; it fires
/// only when the server has spoken AND the data have stopped, which are never
/// both true in a healthy transfer. Arming on readiness alone would cut short a
/// transfer that was ending well.
///
/// The asymmetry of the number is the thing to hold on to: too long only delays
/// an error, too short truncates a transfer that was succeeding. In doubt, up.
const DATA_IDLE_AFTER_CONTROL_SPOKE: std::time::Duration = std::time::Duration::from_secs(30);

/// The state a session was left in by `abandon_transfer`.
///
/// The way out has two levels and they end in opposite places, and a caller
/// that carries on afterwards has to know which. That caller is not
/// hypothetical: `list_inner_opts` disables MLSD when it fails and then
/// CONTINUES, in the same call, to the LIST branch, which opens a second data
/// channel. On that path "give up" does not mean "the operation is over", it
/// means "try the other way", and a session quietly discarded would turn a
/// server that advertises MLSD without honouring it from "falls back to LIST
/// and works" into `NotConnected`.
///
/// So the outcome of the CLEANUP is reported, which is not the same as the
/// reason for the exit. The reason is deliberately not distinguished: the state
/// to repair is identical whatever caused it, and a caller that cares about the
/// cause knows it before calling. Where the session ended up is the one thing
/// only this function knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionAfterAbandon {
    /// The server took the abort. The control session is clean and the next
    /// command can use it.
    Reusable,
    /// The server refused the abort or did not answer in time, and the
    /// connection was dropped. Anything that carries on must dial again first.
    Discarded,
}

/// What is known about the control channel while a transfer is running.
enum ControlWatch {
    /// Nothing heard: race the readiness against the data read.
    Quiet,
    /// The server has spoken and what it said could not be read, either because
    /// the channel is encrypted or because the reply was not a refusal. The
    /// socket stays readable, so racing it again would spin the loop; the
    /// deadline shortens instead and the data get the last word.
    Spoke,
}

/// What one turn of a data-reading loop produced.
#[derive(Debug)]
enum DataStep {
    /// Bytes from the data channel; `0` is end of stream.
    Read(usize),
    /// The server sent a negative reply on the CONTROL channel while we were
    /// waiting for data. The reply is still in the socket, unread.
    ControlRefused,
}

impl FtpProvider {
    /// The one way out of a data transfer that has failed.
    ///
    /// Leaving a data loop early drops the transfer without `finish()`. Under
    /// suppaftp 10 that left the completion reply unread, and the next CONTROL
    /// command read the stale `226 Transfer complete` as its own reply and
    /// failed saying the previous operation succeeded. suppaftp 12 flags the
    /// reply of a dropped transfer as pending and drains it before the next
    /// command, so that message is gone, but the drain has no deadline, it
    /// only logs a failed verdict, and a download keeps the server sending
    /// until it notices the closed socket. ABOR stops the server and reads the
    /// verdict, under a budget.
    ///
    /// Those exits were rare before this change and are not any more: a
    /// deadline and a refusal were added to five loops. A defect made common by
    /// a change belongs to that change.
    ///
    /// TWO LEVELS, and the second is not belt and braces. `abort()` is the
    /// crate's own way out: ABOR, then drop the stream in that order, then the
    /// flag cleared and 426 or 226 consumed. But it reads those replies with
    /// `read_response_in`, WHICH HAS NO TIMEOUT, and every exit handled here
    /// happens exactly when the server may have stopped answering. Called bare,
    /// the cure hangs for the reason the disease does. So it gets a budget, and
    /// a server that will not even answer ABOR has a session that cannot be
    /// trusted: it is dropped rather than reused, and the next command dials a
    /// fresh one.
    ///
    /// WHAT THIS DOES NOT COVER, said here because a function that looks
    /// complete is read as complete. It runs on exits that RETURN. A future
    /// dropped from outside never reaches it: dropping an async fn runs the
    /// destructors of its locals and none of the code that follows. The
    /// transfer executor wraps a download in `tokio::time::timeout` and lets
    /// the future fall on expiry, so on that path the transfer is dropped
    /// without ABOR: suppaftp drains its reply before the next command on the
    /// same connection, with no deadline of its own, and the retry that follows
    /// reuses that connection. Moving that deadline inside the data loop would
    /// turn it into an ordinary error return and bring it back through here,
    /// which is where the shared data-loop primitive will put it anyway.
    ///
    /// One function rather than five copies, because `DataStream` implements
    /// both `AsyncRead` and `AsyncWrite`, so the same way out serves RETR and
    /// STOR, and because a shared data-loop primitive is being built on top of
    /// these call sites: five copies would have to be unified and re-reviewed
    /// one by one.
    async fn abandon_transfer(&mut self, data_stream: FtpTransfer) -> SessionAfterAbandon {
        // Five seconds, and the asymmetry here points the OPPOSITE way to the
        // one on the transfer deadlines above, which is worth saying because
        // the two constants sit near each other and a reader who assumes they
        // share a rule will think one of them is wrong.
        //
        // On a transfer deadline, too short truncates something that was
        // succeeding, so in doubt it goes up. Here, too short discards a session
        // that would have cleaned itself and costs one reconnect; too long makes
        // somebody wait who has already been waiting. So in doubt it goes down.
        const ABORT_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);
        let Some(stream) = self.stream.as_mut() else {
            return SessionAfterAbandon::Discarded;
        };
        let outcome = tokio::time::timeout(ABORT_BUDGET, stream.abort(data_stream)).await;
        let verdict = Self::session_after_abort(outcome.as_ref().ok());
        if matches!(verdict, SessionAfterAbandon::Discarded) {
            self.stream = None;
        }
        verdict
    }
}

/// One data channel, driven a read at a time, that cannot be left behind.
///
/// The loop stays with the caller, because the four sites that already do this
/// work do not agree on what a chunk is: three of them read into a buffer of
/// their own and copy it somewhere, while `read_range` reads straight into
/// `&mut buf[total_read..]`, a moving slice of its own destination. A primitive
/// that owned the buffer would fit three of them and break the fourth, so the
/// caller passes the slice it wants and keeps its own body.
///
/// What moves in here is everything that decides: the deadline, the control
/// watch, what an expiry means, and the exit. It owns the data stream because
/// `abandon_transfer` consumes one, and a borrow could not give it away.
///
/// **What happens when the caller does NOT close.** Handing the loop back opens
/// a door that a closure would have kept shut: the caller's body is full of `?`,
/// and an early return there drops this value without running any cleanup,
/// because dropping a future does not execute what follows the await. That is
/// the same shape as the executor dropping a download mid-RETR, which under
/// suppaftp 10 left a session answering the next question with the previous
/// answer; suppaftp 12 drains that reply first, but the transfer's verdict is
/// lost and the session's state is nobody's.
/// `Drop` cannot abort: aborting has to speak on the wire and `Drop` is not
/// async. So it does the one thing it can do synchronously, and takes the
/// session away. The next operation dials again instead of inheriting a channel
/// whose state nobody knows. A session that is thrown away costs a reconnect; a
/// session in an unknown state costs a wrong answer delivered as a right one.
struct DataChannel<'p> {
    provider: &'p mut FtpProvider,
    /// `None` once the stream has been closed or given away.
    data: Option<FtpTransfer>,
    watch: ControlWatch,
    /// Named in the error, so a failure says which operation was in flight.
    operation: &'static str,
    path: String,
    /// Set by every exit this type controls. If it is still false at `Drop`,
    /// the caller left by a path this type never saw.
    settled: bool,
}

impl<'p> DataChannel<'p> {
    fn new(
        provider: &'p mut FtpProvider,
        data: FtpTransfer,
        operation: &'static str,
        path: &str,
    ) -> Self {
        Self {
            provider,
            data: Some(data),
            watch: ControlWatch::Quiet,
            operation,
            path: path.to_string(),
            settled: false,
        }
    }

    /// One read into the caller's slice. `Ok(0)` is end of stream.
    ///
    /// Every failure closes the channel before returning, so a caller that
    /// propagates with `?` has already had its session dealt with.
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, ProviderError> {
        let step = {
            let Self {
                provider,
                data,
                watch,
                ..
            } = self;
            let stream = provider
                .stream
                .as_ref()
                .ok_or(ProviderError::NotConnected)?;
            // The control channel, locked for this one read: the data reads
            // never take that lock, and `finish` / `abort`, which do, run only
            // after the guard is dropped at the end of this block.
            let control = stream.get_ref().await;
            // Replies the control reader has already pulled off the socket
            // and not yet consumed. A peek on the bare socket is blind to
            // them, and they are exactly where a fast refusal hides.
            let buffered = control.buffered_reply_bytes();
            let data = data.as_mut().ok_or(ProviderError::NotConnected)?;
            FtpProvider::read_watching_control(data, &control, buffered, buf, watch).await
        };
        match step {
            Ok(DataStep::Read(n)) => Ok(n),
            // The server refused while we waited for bytes that were never
            // coming. Its reply is still unread, and reading it is bounded.
            Ok(DataStep::ControlRefused) => {
                let refusal = self.provider.read_queued_refusal().await?;
                let (operation, path) = (self.operation, self.path.clone());
                self.abandon().await;
                Err(FtpProvider::classify_data_failure(
                    operation, &path, refusal,
                ))
            }
            Err(err) => {
                self.abandon().await;
                Err(err)
            }
        }
    }

    /// Give the channel away and let the session survive if the server agrees.
    async fn abandon(&mut self) {
        if let Some(data) = self.data.take() {
            let _ = self.provider.abandon_transfer(data).await;
        }
        // Set LAST, and that ordering is the whole point. Marking the channel
        // settled before the await would disarm `Drop` while the abort is still
        // in flight, so a caller dropped mid-abort would leave a session whose
        // control channel is halfway through an ABOR, with nothing to poison it
        // and the next command reading the leftover reply as its own. The guard
        // against being dropped must not be switched off by being dropped.
        self.settled = true;
    }

    /// The transfer ended on its own terms: close the data stream and read
    /// the server's verdict on it, and give that verdict to the caller, who
    /// decides what it means for this transfer.
    ///
    /// The verdict is read under the guard. A caller dropped while it waits
    /// (a cancelled transfer) leaves a reply owed on the control channel,
    /// which suppaftp 12 would wait for before the next command, with no
    /// deadline: until the verdict is in, `Drop` takes the session.
    async fn close(mut self) -> Result<suppaftp::FtpResult<()>, ProviderError> {
        let data = self.data.take().ok_or(ProviderError::NotConnected)?;
        let verdict = data.finish().await;
        self.settled = true;
        Ok(verdict)
    }

    /// [`Self::close`] for an upload: the server's reply decides. Over TLS
    /// our close can fail because the server refused the file and reset the
    /// data connection; [`FtpsStream`] keeps that failure aside, so the
    /// refusal is what the caller reads, and the kept failure is reported
    /// only when the reply confirmed the file.
    async fn close_upload(mut self) -> Result<suppaftp::FtpResult<()>, ProviderError> {
        let data = self.data.take().ok_or(ProviderError::NotConnected)?;
        let close_failure = FtpsStream::close_failure_of(&data);
        let verdict = data.finish().await;
        self.settled = true;
        Ok(verdict.and_then(|()| {
            let kept = close_failure.and_then(|slot| {
                slot.lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
            });
            match kept {
                Some(failure) => Err(FtpError::ConnectionError(failure)),
                None => Ok(()),
            }
        }))
    }
}

/// The write half of the same channel, for the one transfer that sends instead
/// of receiving.
///
/// `read` above closes the channel on every failure, so a caller that
/// propagates with `?` has already had its session dealt with. These do the
/// same for the upload path, which until now had five exits that returned
/// while the server still considered the data channel open.
///
impl DataChannel<'_> {
    async fn write_all(&mut self, buf: &[u8]) -> Result<(), ProviderError> {
        let outcome = match self.data.as_mut() {
            Some(data) => data.write_all(buf).await,
            None => return Err(ProviderError::NotConnected),
        };
        self.settle_write(outcome, "Data write error").await
    }

    async fn flush(&mut self) -> Result<(), ProviderError> {
        let outcome = match self.data.as_mut() {
            Some(data) => data.flush().await,
            None => return Err(ProviderError::NotConnected),
        };
        self.settle_write(outcome, "Flush error").await
    }

    /// One place decides what a write failure does, so the two above cannot
    /// drift apart: give the channel away, then report.
    async fn settle_write(
        &mut self,
        outcome: std::io::Result<()>,
        what: &'static str,
    ) -> Result<(), ProviderError> {
        match outcome {
            Ok(()) => Ok(()),
            Err(e) => {
                self.abandon().await;
                Err(ProviderError::TransferFailed(format!("{}: {}", what, e)))
            }
        }
    }
}

impl Drop for DataChannel<'_> {
    fn drop(&mut self) {
        if !self.settled {
            // Nothing here can await, so the session cannot be closed politely.
            // It is taken instead: the next operation re-dials rather than
            // reusing a channel whose state nobody established.
            self.provider.stream = None;
        }
    }
}

impl FtpProvider {
    /// A total cap on a listing, whose expiry every caller must handle.
    ///
    /// The expiry is `Ok(None)` and NOT an error, and that is the whole shape.
    /// An earlier version returned it as an `FtpError`, which made it
    /// indistinguishable from a reply the server had actually sent: the three
    /// listing sites treated it as one more server failure and carried on using
    /// a session whose listing reply was still owed. `MLSD` fell through to
    /// `LIST` on it, the `-a` path called `restore_cwd` on it, and the late
    /// reply answered the wrong command.
    ///
    /// As `Ok(None)` the compiler forces each of the three to say what it does,
    /// and all three take the session. Nothing here is matched on the text of a
    /// message, which is what the existing reconnect guard does and why it never
    /// fired for this.
    async fn list_with_cap(
        fut: impl std::future::Future<Output = suppaftp::FtpResult<Vec<String>>>,
    ) -> suppaftp::FtpResult<Option<Vec<String>>> {
        match tokio::time::timeout(LIST_BUDGET, fut).await {
            Ok(result) => result.map(Some),
            Err(_) => Ok(None),
        }
    }

    /// The session cannot survive a listing that timed out, and returning the
    /// expiry as an ordinary error was not enough to say so.
    ///
    /// The dropped future was inside `read_response_in`, which is not
    /// cancellation-safe, and the reply to `MLSD` or `LIST` is still owed. Every
    /// caller here goes on to use the same session: `MLSD` falls through to
    /// `LIST` by design, and the `-a` path calls `restore_cwd` on that stream,
    /// so the late listing reply would be read as the answer to the `CWD`.
    ///
    /// The reconnect that looks like it would cover this does not fire.
    /// `is_stale_data_connection_error` matches on SUBSTRINGS of the message,
    /// and none of its six covers a timeout phrased here, so widening that list
    /// would silence the symptom and keep the mechanism that produced the hole.
    /// The session is taken instead, which costs a re-dial on a path that has
    /// already spent the whole budget.
    fn listing_timed_out(&mut self, path: &str) -> ProviderError {
        self.stream = None;
        ProviderError::TransferFailed(format!(
            "Listing {} produced nothing within {}s",
            path,
            LIST_BUDGET.as_secs()
        ))
    }

    /// A cap on OPENING a data channel, which is where the wait actually lives.
    ///
    /// Measured on `main`: a `RETR` against a server that refuses hangs before
    /// the read loop is ever entered, inside the data connection's TLS
    /// handshake. `read_watching_control` guards the loop, and the loop is not
    /// reached. Two awaits in `data_command` are unbounded, and BOTH need this:
    /// the passive connect, which is the only one of the two on a plaintext
    /// session, and the TLS upgrade, which is the one that was measured.
    ///
    /// Returns `Ok(None)` when the budget expires, so the caller can realign
    /// with the borrow of the control stream already released. Realignment is
    /// deliberately NOT done here: the future being dropped is the crate's, and
    /// the drop has to happen before anything else touches the session.
    ///
    /// Bounds, and does nothing else. The failure is handed back RAW so each
    /// caller keeps the mapping it already had: `STOR` classifies with
    /// `map_store_error` and the others with `classify_data_failure`, and a
    /// helper that classified on their behalf would quietly change one of them.
    async fn open_with_cap<T>(
        fut: impl std::future::Future<Output = suppaftp::FtpResult<T>>,
    ) -> Result<Option<T>, FtpError> {
        match tokio::time::timeout(OPEN_BUDGET, fut).await {
            Ok(Ok(opened)) => Ok(Some(opened)),
            Ok(Err(err)) => Err(err),
            Err(_) => Ok(None),
        }
    }

    /// What to do after an opening that never finished.
    ///
    /// The command is already on the wire and its reply unread: `pasv()` reads
    /// its own `227`, but `perform(cmd)` reads nothing, so the control channel
    /// is one reply behind. The likely case is that the reply is a REFUSAL that
    /// arrived long ago, which is why the server never serviced the data port;
    /// on the lab that reply was sitting in the socket while the handshake hung.
    /// So this looks before it concludes, and returns the server's own reason
    /// when there is one instead of a timeout that says nothing.
    ///
    /// When nothing is queued, the session is taken: the reply is still owed,
    /// and a session one answer behind hands the next question somebody else's
    /// answer.
    async fn after_timed_out_open(&mut self, operation: &'static str, path: &str) -> ProviderError {
        let queued = match self.stream.as_ref() {
            Some(stream) => {
                let control = stream.get_ref().await;
                let mut probe = [0u8; 1];
                let mut got = tokio::io::ReadBuf::new(&mut probe);
                std::future::poll_fn(|cx| {
                    std::task::Poll::Ready(match control.poll_peek(cx, &mut got) {
                        std::task::Poll::Ready(Ok(bytes)) => bytes,
                        _ => 0,
                    })
                })
                .await
            }
            None => 0,
        };
        if queued > 0 {
            match self.read_queued_refusal().await {
                // A reply was parsed AND it is FINAL. Parsed alone is not
                // enough, and that distinction is the whole of this arm: a
                // `1xx` is preliminary and another reply follows it, so
                // consuming it and keeping the session leaves the completion in
                // the pipe for the next command to read as its own. That is the
                // phantom-files class, entering through the branch that exists
                // to prevent it. A `3xx` is intermediate for the same reason,
                // and an unexpected `2xx` in this position is strange enough
                // that guessing is worse than dialling again.
                // `4xx` and `5xx` are the only replies that are both final and
                // legitimately here: after one of those, nothing more is owed
                // for that command, so the control channel really is aligned.
                //
                // `421` is excluded and it is the fourth narrowing of this arm.
                // It is a `4xx`, final, and legitimately here, so every earlier
                // version of this condition kept the session; but it says
                // "service not available, CLOSING CONTROL CONNECTION". The
                // server is announcing that the channel is going away, and the
                // next command would take a session already closed. It is the
                // only status in this range that carries that meaning: `426`
                // closes the DATA connection and `221` is a `2xx`, outside it.
                //
                // ON WHICH PROPERTY IS THIS ONE STILL SILENT? Each version of
                // this condition was right about the property it was chosen for
                // and said nothing about the next: any error at all was mute on
                // whether a whole reply arrived, the VARIANT was mute on
                // finality, the STATUS CLASS was mute on the connection
                // surviving. This one is mute on WHOSE reply it is. FTP carries
                // no request identifier, so a reply queued here could in
                // principle belong to an earlier command whose answer came late,
                // and consuming it as ours would leave our own reply still
                // owed. FTP carries no identifier, so nothing distinguishes
                // them.
                //
                // AND ON A SECOND ONE, now answered: whether ANOTHER reply
                // follows the one just read. `read_response_in` consumes exactly
                // one, and a server that refuses and then hangs up sends `550`
                // and then `421`, in that order, because the refusal answers the
                // command and the goodbye comes after. Read the `550` and this
                // arm used to keep the session with the `421` still queued,
                // which the next command then took as ITS OWN reply: measured, a
                // `PWD` after a refused `RETR` came back "421 Service not
                // available". That is the phantom-files class entering through
                // the branch that exists to prevent it.
                // A second peek cannot see it: `get_ref()` is the bare socket
                // UNDER the `BufReader`, so when both replies arrive in one
                // segment the `421` is already in the buffer and the socket
                // shows nothing. The reader's own buffer is what can, and
                // `buffered_reply_bytes` reports it, so the session is given up
                // below whenever a reply is ALREADY queued. Measured on the
                // fake server: written together with the refusal, the goodbye
                // is 55 bytes in the reader and nothing on the socket; written
                // after it, both are empty when the check runs and it lands
                // some 50 ms later. So the segmentation this covers is the one
                // that queues the reply in time, and the other one is a named
                // limit stated on the helper below. It has no test of its own:
                // the one that drove it went through the refusal path, and that
                // path now discards without asking.
                //
                // The first property is still only named: a condition that looks
                // total has been wrong four times, and each time it was total
                // with respect to one property.
                Ok(FtpError::UnexpectedResponse(reply))
                    if (400..600).contains(&reply.status.code())
                        && reply.status != Status::NotAvailable =>
                {
                    let classified = Self::classify_data_failure(
                        operation,
                        path,
                        FtpError::UnexpectedResponse(reply),
                    );
                    // Discarded unconditionally, like the two refusal
                    // helpers. Asking "is another reply queued" has an answer
                    // that depends on how the server split its writes: the
                    // goodbye written after the refusal is not there yet when
                    // the check runs, and the guard at the next command is one
                    // non-blocking peek, so a `421` in flight can still land
                    // between that peek and the reply the next command reads.
                    // Keeping the session buys one saved reconnect on a path
                    // that has already spent the whole open budget; it costs a
                    // reply attributed to the wrong command.
                    self.stream = None;
                    return classified;
                }
                // EVERYTHING else, and the catch-all is the point rather than a
                // shorthand. It now holds two kinds of case. Some say nothing
                // about alignment: `BadResponse` means the collection produced
                // nothing readable, a connection error means something else
                // again, and a variant added by a later crate version means
                // something nobody here has considered. Others say the wrong
                // thing: a parsed but non-final reply proves the channel is
                // mid-exchange rather than aligned. Neither group establishes
                // that the session can be handed on, and `read_response_in` is
                // not cancellation-safe, so it may also have been dropped
                // mid-line. The default discards because the safe side is the
                // one that makes the smaller claim. The error is still the best
                // thing to report; the session is not.
                Ok(other) => {
                    self.stream = None;
                    return Self::classify_data_failure(operation, path, other);
                }
                Err(err) => {
                    self.stream = None;
                    return err;
                }
            }
        }
        self.stream = None;
        ProviderError::TransferFailed(format!(
            "Opening the data channel for {} {} got no answer within {}s",
            operation,
            path,
            OPEN_BUDGET.as_secs()
        ))
    }

    /// G54: never start a command on a session that still holds a reply
    /// nobody has read.
    ///
    /// Between two commands nothing may be owed: suppaftp reads each
    /// command's reply before returning, so a reply pending at the start of
    /// the next one is always a leftover. The case that produces one is a
    /// server that refuses and then hangs up (`550` then `421`): when the
    /// two arrive in separate writes, the failure-path checks run while the
    /// goodbye is still on its way, and keep the session. By the time the
    /// next command starts the goodbye has landed - in the reader's buffer
    /// or on the socket - and without this guard it is read as the new
    /// command's own answer (measured: a `PWD` after a refused `RETR` came
    /// back "421 Service not available").
    ///
    /// The check runs at the entry of every public command method, so the
    /// leftover is caught by whoever comes next rather than by the path that
    /// happened to produce it. What it finds, it cannot repair: FTP replies
    /// carry no command identifier, so the session is dropped and redialed
    /// from the stored spec, which costs one reconnect exactly when the
    /// alternative is an answer attributed to the wrong command. A clean
    /// session pays one buffer check and one non-blocking peek, no round
    /// trip.
    async fn redial_if_a_reply_is_pending(&mut self) -> Result<(), ProviderError> {
        if self.abandoned_command.load(Ordering::Relaxed) {
            // The reply of an abandoned command may still arrive at any time:
            // nothing on the wire yet does not make the session safe. A range
            // read that closed its session leaves no reply, only the redial.
            tracing::warn!(
                "FTP session follows a command that was abandoned or that closed it; redialing before the next one"
            );
        } else if !self.reply_pending().await {
            return Ok(());
        } else {
            tracing::warn!(
                "FTP session held an unread reply at the start of a new command; redialing instead of misattributing it"
            );
        }
        let previous_path = self.folder_to_restore();
        self.owed_folder = Some(previous_path.clone());
        self.stream = None;
        let spec = self
            .connection_spec
            .clone()
            .ok_or(ProviderError::NotConnected)?;
        self.config = spec;
        self.connect().await?;
        self.restore_working_directory(&previous_path).await
    }

    /// The folder a redial returns to: the one a cancelled redial still
    /// owes, else the recorded one.
    fn folder_to_restore(&self) -> String {
        self.owed_folder
            .clone()
            .unwrap_or_else(|| self.current_path.clone())
    }

    /// Whether the control connection is encrypted: a TLS mode was asked for
    /// and the session did not fall back to clear text (an
    /// explicit-if-available server that refused `AUTH TLS`).
    pub fn session_encrypted(&self) -> bool {
        self.config.tls_mode != FtpTlsMode::None && !self.tls_downgraded
    }

    /// Whether the session holds reply bytes no command has read: in the
    /// reader's buffer, or on the socket (one non-blocking peek, the same probe
    /// `after_timed_out_open` uses). `false` without a session. No round trip,
    /// so bytes still in flight are not seen; the next command's
    /// [`Self::redial_if_a_reply_is_pending`] catches them once they land.
    async fn reply_pending(&self) -> bool {
        let Some(stream) = self.stream.as_ref() else {
            return false;
        };
        let control = stream.get_ref().await;
        if !control.buffered_reply_bytes().is_empty() {
            return true;
        }
        let mut probe = [0u8; 1];
        let mut got = tokio::io::ReadBuf::new(&mut probe);
        std::future::poll_fn(|cx| {
            std::task::Poll::Ready(match control.poll_peek(cx, &mut got) {
                std::task::Poll::Ready(Ok(bytes)) => bytes,
                _ => 0,
            })
        })
        .await
            > 0
    }

    /// What the control connection shows after a SITE command's final
    /// reply, waiting at most `window` (zero: one non-blocking look). Bytes
    /// buffered or arriving are a surplus reply; end of file or a socket error
    /// mean the server closed the connection, which is a different reason to
    /// stop using it. Bounded, and no proof that nothing comes later.
    async fn after_final_reply(&self, window: std::time::Duration) -> AfterSiteReply {
        let Some(stream) = self.stream.as_ref() else {
            return AfterSiteReply::Closed;
        };
        let control = stream.get_ref().await;
        if !control.buffered_reply_bytes().is_empty() {
            return AfterSiteReply::Surplus;
        }
        let mut probe = [0u8; 1];
        let mut got = tokio::io::ReadBuf::new(&mut probe);
        let look = std::future::poll_fn(|cx| match control.poll_peek(cx, &mut got) {
            std::task::Poll::Ready(Ok(0)) | std::task::Poll::Ready(Err(_)) => {
                std::task::Poll::Ready(AfterSiteReply::Closed)
            }
            std::task::Poll::Ready(Ok(_)) => std::task::Poll::Ready(AfterSiteReply::Surplus),
            std::task::Poll::Pending if window.is_zero() => {
                std::task::Poll::Ready(AfterSiteReply::Clean)
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        });
        tokio::time::timeout(window, look)
            .await
            .unwrap_or(AfterSiteReply::Clean)
    }

    /// Send `SITE <args>` once on this session and read the server's whole
    /// reply, whatever its code.
    ///
    /// The command is written at most once. Recovering the session before it
    /// is written is free, so a leftover reply or a dropped session is redialed
    /// first. After it is written, a timeout, a lost connection or a reply that
    /// cannot be read leaves the outcome unknown: the session is rebuilt so the
    /// caller can go on, and the command is not sent again, because an account
    /// command applied twice (or a `DELUSER` the server applied before the
    /// connection died) is not something a retry can take back. This path
    /// stays clear of `is_stale_data_connection_error`, which matches the
    /// words suppaftp uses for every refused reply.
    ///
    /// `custom_command` with an empty list of expected codes, not `site()`:
    /// `site()` accepts only `200`, so `SITE HELP`'s `214` would arrive as an
    /// error. Every final reply then comes back whole, either as `Ok` or
    /// inside `UnexpectedResponse`. Never `Status::System` in that list: it
    /// makes the reader stop at the first line of a multi-line reply.
    pub async fn site_command(
        &mut self,
        args: &ftp_site::SiteArgs,
        opts: &ftp_site::SiteOptions,
    ) -> ftp_site::SiteOutcome {
        use ftp_site::{NotSentReason, SiteInputError, SiteOutcome, SiteReply, UnknownCause};

        let started = std::time::Instant::now();
        if self.redial_if_a_reply_is_pending().await.is_err() {
            return SiteOutcome::NotSent(NotSentReason::ReconnectFailed);
        }
        if self.stream.is_none() {
            if self.connection_spec.is_none() {
                return SiteOutcome::NotSent(NotSentReason::NotConnected);
            }
            if self.ensure_connected().await.is_err() {
                return SiteOutcome::NotSent(NotSentReason::ReconnectFailed);
            }
        }
        let Some(stream) = self.stream.as_mut() else {
            return SiteOutcome::NotSent(NotSentReason::NotConnected);
        };

        let deadline = tokio::time::Instant::now() + opts.reply_timeout;
        let first =
            tokio::time::timeout_at(deadline, stream.custom_command(args.wire_line(), &[])).await;
        let mut body = match first {
            Ok(Ok(response)) | Ok(Err(FtpError::UnexpectedResponse(response))) => response.body,
            // suppaftp refuses a CR/LF line before writing it; the line was
            // validated already, so this is a guard, and nothing was sent.
            Ok(Err(FtpError::ConnectionError(io)))
                if io.kind() == std::io::ErrorKind::InvalidInput =>
            {
                return SiteOutcome::NotSent(NotSentReason::Input(
                    SiteInputError::ControlCharacter,
                ));
            }
            Ok(Err(err)) => {
                let cause = self.site_failure_cause(&err).await;
                return self.abandon_site_session(cause, started).await;
            }
            Err(_) => {
                return self
                    .abandon_site_session(UnknownCause::Timeout, started)
                    .await
            }
        };

        // A 1xx is preliminary (RFC 959 4.2): the final reply of the same
        // exchange follows, within the same deadline and the same size cap
        // for the whole exchange. Both are checked on every turn: a server
        // that keeps the socket full makes each read ready on its first poll,
        // and tokio's timeout polls the read before its delay, so the deadline
        // alone would never fire. Only the reply just read is decoded for its
        // code, so the loop stays linear in what the server sends.
        let mut last_code = ftp_site::final_reply_code_of(&body);
        while last_code.is_some_and(|code| (100..200).contains(&code)) {
            if body.len() > ftp_site::MAX_SITE_REPLY_BYTES {
                return self
                    .abandon_site_session(UnknownCause::ReplyTooLarge, started)
                    .await;
            }
            if tokio::time::Instant::now() >= deadline {
                return self
                    .abandon_site_session(UnknownCause::Timeout, started)
                    .await;
            }
            let Some(stream) = self.stream.as_mut() else {
                break;
            };
            let next = tokio::time::timeout_at(deadline, stream.read_response_in(&[])).await;
            match next {
                Ok(Ok(response)) | Ok(Err(FtpError::UnexpectedResponse(response))) => {
                    last_code = ftp_site::final_reply_code_of(&response.body);
                    body.extend_from_slice(&response.body);
                }
                Ok(Err(err)) => {
                    let cause = self.site_failure_cause(&err).await;
                    return self.abandon_site_session(cause, started).await;
                }
                Err(_) => {
                    return self
                        .abandon_site_session(UnknownCause::Timeout, started)
                        .await
                }
            }
        }
        if body.len() > ftp_site::MAX_SITE_REPLY_BYTES {
            return self
                .abandon_site_session(UnknownCause::ReplyTooLarge, started)
                .await;
        }

        let Some(reply) = SiteReply::from_body(&body) else {
            return self
                .abandon_site_session(UnknownCause::MalformedReply, started)
                .await;
        };
        // suppaftp ends a multi-line reply at the first `NNN ` line whatever
        // its code (glFTPd needs that), so a listing row such as `123 files`
        // can cut the reply short and leave the rest buffered.
        let after = self.after_final_reply(opts.settle).await;
        let session_reset = after == AfterSiteReply::Surplus;
        match after {
            AfterSiteReply::Clean => {}
            AfterSiteReply::Surplus => tracing::warn!(
                "FTP session held more than one reply after a SITE command; redialing so the next command reads its own reply"
            ),
            // Nothing to misattribute, but a closed session would turn the
            // next command into an unknown outcome instead of a redial.
            AfterSiteReply::Closed => tracing::debug!(
                "FTP server closed the control connection after a SITE reply; redialing"
            ),
        }
        if after != AfterSiteReply::Clean {
            self.stream = None;
            if let Err(err) = self.ensure_connected().await {
                tracing::warn!("FTP redial after a SITE reply failed: {err}");
            }
        }
        let elapsed = started.elapsed();
        tracing::debug!(
            code = reply.code,
            lines = reply.lines.len(),
            elapsed_ms = elapsed.as_millis() as u64,
            session_reset,
            "SITE command replied"
        );
        SiteOutcome::Replied {
            reply,
            elapsed,
            session_reset,
        }
    }

    /// What a failure after a `SITE` command was written says about the
    /// reply: suppaftp's 256 KiB cap, a reply that broke RFC 959, or a
    /// connection that died. suppaftp 12.1.0 reports a connection closed before
    /// the first byte of a reply as `BadResponse` (12.1.1 makes it an end of
    /// file), so a `BadResponse` on a socket already at its end is a lost
    /// connection. Every cause leaves the outcome unknown either way.
    async fn site_failure_cause(&self, err: &FtpError) -> ftp_site::UnknownCause {
        match err {
            FtpError::ConnectionError(io)
                if io
                    .get_ref()
                    .is_some_and(|inner| inner.is::<suppaftp::ReplyTooLarge>()) =>
            {
                ftp_site::UnknownCause::ReplyTooLarge
            }
            FtpError::BadResponse if !self.control_at_eof().await => {
                ftp_site::UnknownCause::MalformedReply
            }
            _ => ftp_site::UnknownCause::ConnectionLost,
        }
    }

    /// Whether the control socket has reached its end: nothing buffered and a
    /// non-blocking peek that reads end of file. `true` without a session.
    async fn control_at_eof(&self) -> bool {
        let Some(stream) = self.stream.as_ref() else {
            return true;
        };
        let control = stream.get_ref().await;
        if !control.buffered_reply_bytes().is_empty() {
            return false;
        }
        let mut probe = [0u8; 1];
        let mut got = tokio::io::ReadBuf::new(&mut probe);
        std::future::poll_fn(|cx| {
            std::task::Poll::Ready(matches!(
                control.poll_peek(cx, &mut got),
                std::task::Poll::Ready(Ok(0))
            ))
        })
        .await
    }

    /// A `SITE` command was written and no complete reply was read. The
    /// session is dropped, since whatever the server sends later would be read
    /// as the next command's answer, and rebuilt from the stored spec in the
    /// directory it was in. The command is not sent again.
    async fn abandon_site_session(
        &mut self,
        cause: ftp_site::UnknownCause,
        started: std::time::Instant,
    ) -> ftp_site::SiteOutcome {
        tracing::warn!(
            "SITE command got no complete reply ({cause:?}); redialing without sending it again"
        );
        self.stream = None;
        let session_reconnected = match self.ensure_connected().await {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!("FTP redial after an unanswered SITE command failed: {err}");
                false
            }
        };
        ftp_site::SiteOutcome::Unknown {
            cause,
            elapsed: started.elapsed(),
            session_reconnected,
        }
    }

    /// Close the session as lost in `folder`, the folder the caller believes
    /// it stands in and the session could not enter again. No command runs
    /// until a `cd` to an absolute folder (or `cd_up`) opens a session again.
    fn lose_folder(&mut self, folder: &str) {
        self.owed_folder = None;
        self.stream = None;
        self.current_path = folder.to_string();
        self.folder_lost = true;
    }

    /// Put the redialed session back in the directory the caller left it in.
    ///
    /// `connect()` lands where login (and `initial_path`) puts it, and it
    /// overwrites `current_path` with that directory. Every relative path used
    /// afterwards - `upload("x")`, `delete("x")`, `mkdir("x")` - is resolved by
    /// the SERVER against its own working directory, so a reconnect between two
    /// commands moves all of them without saying so: a caller that did
    /// `cd("/project")` would write into the login directory instead. A
    /// reconnect is meant to be invisible to the caller, and the working
    /// directory is part of what has to survive it.
    ///
    /// A `CWD` that fails is reported rather than swallowed: the alternative is
    /// a session whose directory is not the one the caller believes, which is
    /// the class this exists to close. Reporting it is not enough on its own:
    /// the fresh session would stay connected in the login directory, and the
    /// next relative command (a second `upload("x")` finds it connected and
    /// does not redial) would run there. So a restore that fails drops the
    /// session, keeps `current_path` on the folder the caller left and marks
    /// it [`Self::folder_lost`]: no command runs in another folder, and a
    /// `cd` to an absolute folder (or `cd_up`) is the way out.
    ///
    /// It runs inside the recovery of any command, upload included, so a
    /// recovery dropped during its `CWD` or `PWD` marks the fresh session as
    /// [`Self::abandoned_command`] like a dropped listing.
    async fn restore_working_directory(&mut self, previous: &str) -> Result<(), ProviderError> {
        if previous == self.current_path {
            self.owed_folder = None;
            return Ok(());
        }
        // A relative folder is resolved from the login folder the new
        // session stands in, and names another folder than the one left:
        // the session is closed as lost instead.
        if !names_one_folder(previous) {
            self.lose_folder(previous);
            return Err(ProviderError::InvalidPath(
                "reconnected, but the session's folder was reported as a relative path, which \
                 cannot be entered again: change to an absolute folder to go on"
                    .to_string(),
            ));
        }
        let guard = AbandonGuard::arm(&self.abandoned_command);
        let Ok(stream) = self.stream_mut() else {
            guard.disarm();
            return Err(ProviderError::NotConnected);
        };
        let entered = match stream.cwd(previous).await {
            Ok(()) => folder_entered(
                stream.pwd().await.map_err(|e| ftp_error_text(&e)),
                Some(previous),
            ),
            Err(e) => Err(ProviderError::InvalidPath(ftp_error_text(&e))),
        };
        guard.disarm();
        self.owed_folder = None;
        match entered {
            Ok(folder) => {
                self.current_path = folder;
                Ok(())
            }
            Err(err) => {
                self.lose_folder(previous);
                Err(err)
            }
        }
    }

    /// A refused data open, classified, with the session given up.
    ///
    /// Unconditionally, and that is the fix rather than an excess. A server can
    /// send the refusal and a goodbye in two writes, and at the moment the
    /// refusal is classified the second one may not have been sent at all: a
    /// check for a queued reply is then looking for something that arrives
    /// later, and the NEXT command reads it as its own answer. Discarding costs
    /// one reconnect; keeping costs an answer attributed to the wrong command.
    fn refused_data_open(
        &mut self,
        operation: &'static str,
        path: &str,
        err: FtpError,
    ) -> ProviderError {
        let classified = Self::classify_data_failure(operation, path, err);
        self.stream = None;
        classified
    }

    /// The same for an opening that carried a restart offset.
    fn refused_restart_open(
        &mut self,
        operation: &'static str,
        path: &str,
        offset: u64,
        err: FtpError,
    ) -> ProviderError {
        let classified = Self::classify_restart_failure(operation, path, offset, err);
        self.stream = None;
        classified
    }

    /// What a refused opening means when `REST` went out inside it.
    ///
    /// suppaftp 12.2 sends the queued offset as `REST` right before `RETR`, so
    /// a refused offset and a refused file come back through the same error.
    /// The status code tells them apart. RFC 959 lets `REST` answer 500, 501,
    /// 502, 421 or 530, never 550 or 553: those are `RETR` talking about the
    /// file, and keep the data-command classification. 502 and 504 say the
    /// server has no restart at all, which no retry fixes, so they are
    /// `NotSupported`: a caller with a whole-file fallback (the CLI hash of a
    /// file read by ranges) takes it instead of failing. What remains is a
    /// transfer failure that names the offset, because without it a refused
    /// restart reads exactly like a refused download.
    fn classify_restart_failure(
        operation: &str,
        path: &str,
        offset: u64,
        err: FtpError,
    ) -> ProviderError {
        let at_offset = format!("{path} from byte {offset}");
        if let FtpError::UnexpectedResponse(ref response) = err {
            if matches!(
                response.status,
                Status::NotImplemented | Status::NotImplementedParameter
            ) {
                return ProviderError::NotSupported(Self::doing(
                    operation,
                    &at_offset,
                    format_args!(
                        "FTP status {}: the server does not support restarting a transfer",
                        response.status.code()
                    ),
                ));
            }
        }
        let reply = ftp_error_text(&err);
        match Self::classify_data_failure(operation, path, err) {
            ProviderError::TransferFailed(_) => {
                ProviderError::TransferFailed(Self::doing(operation, &at_offset, reply))
            }
            // A refused offset: retryable, said as a refused restart, and its
            // status, never the server's text (T8).
            ProviderError::FtpRefused { code, .. } => ProviderError::TransferFailed(Self::doing(
                operation,
                &at_offset,
                format!("FTP status {code}: restart refused"),
            )),
            classified => classified,
        }
    }

    /// The same for a refused `STOR` or `APPE`, which keeps its own mapping.
    fn refused_store(&mut self, path: &str, err: FtpError) -> ProviderError {
        let classified = Self::map_store_error(path, err);
        self.stream = None;
        classified
    }

    /// Read the refusal the server has queued, without waiting for one that
    /// may not be there.
    ///
    /// Reached only after a peek has seen bytes on the control channel, so a
    /// reply is expected. Expected is not guaranteed: a partial line, or a TLS
    /// record carrying something other than a complete reply, leaves
    /// `read_response_in` waiting, and it has no deadline of its own. Every
    /// wait on this path is bounded now, including the one that reports why the
    /// other ones ended.
    ///
    /// One function rather than four copies at the sites that need it.
    async fn read_queued_refusal(&mut self) -> Result<FtpError, ProviderError> {
        const REFUSAL_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);
        let stream = self.stream.as_mut().ok_or(ProviderError::NotConnected)?;
        let read = stream.read_response_in(&[Status::ClosingDataConnection]);
        Ok(match tokio::time::timeout(REFUSAL_BUDGET, read).await {
            // A refusal, which is what this path exists to report.
            Ok(Err(err)) => err,
            // A positive reply, or nothing at all in time: neither is a
            // refusal, and neither is worth waiting past its budget for.
            _ => FtpError::BadResponse,
        })
    }

    /// Decide whether a session survives, from what `abort` said about it.
    ///
    /// `None` means the abort never finished inside its budget.
    ///
    /// Split out from the caller because it is the only part that decides
    /// anything, and inside the caller it could not be reached without a live
    /// socket, a pooled provider and two operations in a row. A branch that
    /// changes behaviour and cannot be reached by a test is where a regression
    /// hides; "not testable" and "not testable without extracting four lines"
    /// are different claims, and only the first is a limit.
    fn session_after_abort(abort: Option<&Result<(), FtpError>>) -> SessionAfterAbandon {
        match abort {
            Some(Ok(())) => SessionAfterAbandon::Reusable,
            // 225, "no transfer to abort": there was nothing to stop, because
            // the refusal that ended the transfer has already been read.
            // `abort` calls that an error only because 225 is not one of the
            // two codes it waits for, and by the time it looks at the code it
            // has already done the work that matters. Its order is ABOR, drop
            // the stream, CLEAR the connection flag, and only then read the
            // reply; and the reader consumes the line before deciding whether
            // to accept it. So the flag is down, the line is gone, and the
            // control channel is aligned: the session is clean.
            //
            // Throwing it away would cost a reconnect, with a fresh TLS
            // handshake, for every missing file on the pooled providers behind
            // the GUI, the MCP server and the TUI. Both servers in the lab
            // answer 225 to a bare ABOR, measured: "225 No transfer to abort."
            // and "225 No transfer to ABOR."
            Some(Err(FtpError::UnexpectedResponse(reply)))
                if reply.status == Status::DataConnectionOpen =>
            {
                SessionAfterAbandon::Reusable
            }
            // Refused for another reason, or never answered. Either way the
            // server's idea of this connection no longer matches ours.
            _ => SessionAfterAbandon::Discarded,
        }
    }

    /// Read from the data channel while watching the control channel.
    ///
    /// A transfer that can never succeed used to wait for ever. Measured: a
    /// `get` of a missing file over a real network left the control socket with
    /// 55 unread bytes in `Recv-Q` and the data socket open with nothing ever
    /// arriving, and neither socket had a timer armed, so no kernel event could
    /// ever end it. The server had already said 550. The answer was inside our
    /// own process, in our own socket buffer, and nobody was looking at it,
    /// because reading the data channel means not reading the control channel.
    ///
    /// On loopback the same code returns in two seconds, because there the data
    /// socket closes at once and the wait ends by itself. Same server, same
    /// version, opposite outcome, decided by who closes first: a fixture cannot
    /// exercise this, which is worth knowing before trusting a green test here.
    ///
    /// ONLY THE READINESS IS RACED, and that is a constraint rather than a
    /// detail. `readable()` and `peek()` take `&self` and consume nothing:
    /// `peek` is MSG_PEEK, so losing the race costs exactly nothing and the
    /// bytes stay where they were. `read_response_in` is NOT cancellation-safe
    /// (it reads lines from a `BufReader`, and dropping it mid-line leaves the
    /// control channel misaligned), so it must never appear inside the select.
    /// Moving it in here would look like a simplification and would replace a
    /// control channel we ignore with a control channel we corrupt.
    ///
    /// A reply is only acted on when it is a refusal. 4yz and 5yz end the wait;
    /// 2yz is the ordinary completion reply, which arrives on this channel too
    /// and must be left alone for `finish` to consume, or the
    /// tail of a perfectly good transfer would be thrown away.
    ///
    /// TWO PLACES are watched, because a reply can wait in either. `control`
    /// is the bare socket under the control reader, and its peek sees what
    /// has arrived but not yet been read. `buffered` is the reader's own
    /// unconsumed bytes: a server that sends `150` and the final reply in ONE
    /// segment has both pulled into the reader by the read that collected the
    /// `150`, and the socket then shows nothing at all. Looking only at the
    /// socket reported "no reply" in exactly that case, measured as a thirty
    /// minute wait for an answer already inside the process. The buffered
    /// bytes are plaintext even under FTPS, so the status class stays
    /// decidable there when the wire bytes would not be.
    async fn read_watching_control<S>(
        data: &mut S,
        control: &tokio::net::TcpStream,
        buffered: &[u8],
        buf: &mut [u8],
        watch: &mut ControlWatch,
    ) -> Result<DataStep, ProviderError>
    where
        S: tokio::io::AsyncRead + Unpin,
    {
        if matches!(watch, ControlWatch::Spoke) {
            // The server is believed to have spoken and the data are the only
            // thing left to wait for, so the short deadline applies.
            let step = Self::read_with_deadline(data, buf, DATA_IDLE_AFTER_CONTROL_SPOKE).await;
            let Err(ProviderError::TransferFailed(_)) = step else {
                return step;
            };
            // The deadline expired. Whether that is a refusal waiting to be
            // read or an ordinary timeout is decided by LOOKING, not assumed.
            //
            // Treating every expiry here as a refusal was a way back into the
            // defect this function exists to remove: `readable()` can wake
            // spuriously, `poll_peek` then returns nothing, and this state is
            // entered with no reply queued at all. The caller would go on to
            // read a reply that was never sent, on a channel with no deadline,
            // and wait for ever. A remedy for an unbounded wait must not open
            // one where it claims to close them.
            //
            // The check looks at both places a reply can wait: another peek,
            // so it consumes nothing and works on an encrypted channel too,
            // and the reader's buffer, which the peek cannot see.
            let mut probe = [0u8; 1];
            let mut got = tokio::io::ReadBuf::new(&mut probe);
            let queued = match Self::peek_once(control, &mut got).await {
                std::task::Poll::Ready(Ok(bytes)) => bytes,
                _ => 0,
            };
            return if queued > 0 || !buffered.is_empty() {
                Ok(DataStep::ControlRefused)
            } else {
                step
            };
        }
        // A reply the reader is already holding needs no waiting on anything:
        // classify it from its first byte, exactly as the socket peek does.
        if let Some(first) = buffered.first() {
            return match first {
                b'4' | b'5' => Ok(DataStep::ControlRefused),
                // A completion reply, or anything else: leave the bytes for
                // the finalizer and let the shortened deadline take over, the
                // same treatment the socket arm gives a non-refusal.
                _ => {
                    *watch = ControlWatch::Spoke;
                    Self::read_with_deadline(data, buf, DATA_IDLE_AFTER_CONTROL_SPOKE).await
                }
            };
        }
        // A wake whose peek finds nothing is looked at once more before it is
        // taken for the server having spoken. On Windows tokio clears read
        // readiness after a short read only on epoll and kqueue, so the
        // readiness the read of the `150` left is still set at the first data
        // read of every transfer: that wake is empty, and taking it for a
        // reply ran the whole transfer on the short deadline. The peek that
        // found nothing cleared the readiness, so the second `readable()`
        // waits for real bytes; a second empty wake goes to the deadline, and
        // the loop cannot spin.
        let mut looked_again = false;
        loop {
            tokio::select! {
                biased;
                _ = control.readable() => {
                    // Non-blocking on purpose: `readable()` can wake spuriously,
                    // and an awaiting `peek` would then stall the data loop it
                    // was meant to protect.
                    let mut probe = [0u8; 1];
                    let mut got = tokio::io::ReadBuf::new(&mut probe);
                    let peeked = Self::peek_once(control, &mut got).await;
                    match peeked {
                        std::task::Poll::Pending if !looked_again => {
                            looked_again = true;
                            continue;
                        }
                        std::task::Poll::Ready(Ok(bytes))
                            if bytes > 0 && matches!(got.filled().first(), Some(b'4' | b'5')) =>
                        {
                            return Ok(DataStep::ControlRefused);
                        }
                        // Anything else: a completion reply, a TLS record whose
                        // content cannot be read, or a spurious wake. The server
                        // spoke or may have; either way the classification is
                        // not available and the deadline takes over.
                        _ => {
                            *watch = ControlWatch::Spoke;
                            return Self::read_with_deadline(
                                data,
                                buf,
                                DATA_IDLE_AFTER_CONTROL_SPOKE,
                            )
                            .await;
                        }
                    }
                }
                step = Self::read_with_deadline(data, buf, DATA_IDLE_TIMEOUT) => return step,
            }
        }
    }

    /// Peek the control socket once: "is there something now", never "wait
    /// until there is" (an awaited peek could wait on a channel with nothing
    /// to say). Outside the task's cooperative budget, which the control lock
    /// in `DataChannel::read` also draws on: with the budget spent the peek
    /// would answer `Pending` whatever is queued, and a refusal already in the
    /// socket would be read up to the short deadline late.
    async fn peek_once(
        control: &tokio::net::TcpStream,
        got: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<usize>> {
        tokio::task::unconstrained(std::future::poll_fn(|cx| {
            std::task::Poll::Ready(control.poll_peek(cx, got))
        }))
        .await
    }

    /// One data read that cannot wait for ever.
    async fn read_with_deadline<S>(
        data: &mut S,
        buf: &mut [u8],
        idle: std::time::Duration,
    ) -> Result<DataStep, ProviderError>
    where
        S: tokio::io::AsyncRead + Unpin,
    {
        use tokio::io::AsyncReadExt;
        match tokio::time::timeout(idle, data.read(buf)).await {
            Ok(Ok(n)) => Ok(DataStep::Read(n)),
            Ok(Err(e)) => Err(ProviderError::TransferFailed(e.to_string())),
            Err(_) => Err(ProviderError::TransferFailed(format!(
                "no data arrived for {}s",
                idle.as_secs()
            ))),
        }
    }

    /// One stream after the parallel path was refused. RETR carries no time, so
    /// two readings around the transfer stand in for it: if they agree, that is
    /// the object it read. If not the listing's time stands, which only makes the
    /// next sync download again.
    async fn download_after_refusal(
        &mut self,
        remote_path: &str,
        local_path: &str,
        total_size: u64,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        // First: a stream that fails leaves it for the retry of this entry.
        self.download_time.refused();
        let time_before = self.time_reading(remote_path).await;
        // A reading that ran out gave up the session.
        self.ensure_connected().await?;
        self.download_single_reconnecting(remote_path, local_path, total_size, on_progress)
            .await?;
        if time_before.is_some() {
            let time_after = self.time_reading(remote_path).await;
            if time_after == time_before {
                self.download_time.read(time_after);
            }
        }
        Ok(())
    }

    /// One reading for [`Self::download_after_refusal`]. Only MLST states an
    /// instant, a `LIST` date is dropped anyway, so nothing else is asked. Bounded:
    /// the second reading runs on a file already published, which a server that
    /// stopped answering must not turn into a failed transfer. The session goes
    /// with a reading that ran out: its reply is still owed, and the next command
    /// would read it as its own answer.
    async fn time_reading(&mut self, path: &str) -> Option<String> {
        if !self.mlsd_supported || !self.mlst_supported {
            return None;
        }
        match tokio::time::timeout(std::time::Duration::from_secs(30), self.stat(path)).await {
            Ok(reading) => reading.ok()?.modified,
            Err(_) => {
                self.stream = None;
                None
            }
        }
    }

    /// Single-stream download with one reconnect-and-retry on a desynced
    /// control connection. A reused FTP session (the interactive TUI after
    /// navigation) can leave the control stream misaligned so the TYPE/RETR
    /// reply fails to parse; reconnecting a clean session recovers it. A fresh
    /// single-shot CLI connection never hits this, so the retry is a no-op there.
    async fn download_single_reconnecting(
        &mut self,
        remote_path: &str,
        local_path: &str,
        total_size: u64,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        match self
            .download_single(remote_path, local_path, total_size, on_progress)
            .await
        {
            Ok(()) => Ok(()),
            Err(err) if Self::read_may_redial(&err) => {
                self.reconnect_after_data_error("RETR", remote_path, &err)
                    .await?;
                let total_size = {
                    let stream = self.stream_mut()?;
                    stream
                        .size(remote_path)
                        .await
                        .unwrap_or(total_size as usize) as u64
                };
                // Progress is dropped on the first attempt; the rare retry runs
                // without it (the transfer still completes).
                self.download_single(remote_path, local_path, total_size, None)
                    .await
            }
            Err(err) => Err(err),
        }
    }

    /// One single-stream RETR attempt. Factored out of the trait `download` so
    /// it can be retried once after reconnecting a clean control session
    /// (reused-session recovery). `on_progress` is owned; the retry passes
    /// `None`.
    async fn download_single(
        &mut self,
        remote_path: &str,
        local_path: &str,
        total_size: u64,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        // No TYPE I here: connect() already put the session in binary mode
        // (the same invariant upload_single relies on).
        let stream = self.stream_mut()?;

        // Download using retr_as_stream: stream directly to disk (no full-file RAM buffer)
        let opened = match Self::open_with_cap(stream.retr_as_stream(remote_path)).await {
            Ok(opened) => opened,
            Err(err) => return Err(self.refused_data_open("downloading", remote_path, err)),
        };
        let data_stream = match opened {
            Some(data_stream) => data_stream,
            None => return Err(self.after_timed_out_open("downloading", remote_path).await),
        };

        let mut atomic = super::atomic_write::AtomicFile::new(local_path)
            .await
            .map_err(ProviderError::IoError)?;

        let mut chunk = vec![0u8; self.buffer_size];
        let mut transferred: u64 = 0;
        let mut channel = DataChannel::new(self, data_stream, "downloading", remote_path);

        loop {
            let n = channel.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            crate::transfer_dag::throttle::charge(
                crate::transfer_dag::governor::TransferDirection::Download,
                n as u64,
            )
            .await;
            atomic
                .write_all(&chunk[..n])
                .await
                .map_err(ProviderError::IoError)?;
            transferred += n as u64;

            if let Some(ref progress) = on_progress {
                progress(transferred, total_size);
            }
        }

        // Released after the commit, for the reason given in `resume_download`:
        // `commit` renames and fsyncs, so it fails on a full disk or across
        // devices, and until the channel is given up its `Drop` is what takes
        // the session when that failure drops an unfinished transfer.
        atomic.commit().await.map_err(ProviderError::IoError)?;
        channel
            .close()
            .await?
            .map_err(Self::transfer_verdict_error)?;

        Ok(())
    }

    /// One STOR attempt. Factored out of the trait `upload` so it can be retried
    /// once after reconnecting a clean control session. `on_progress` is owned;
    /// the retry passes `None`.
    async fn upload_single(
        &mut self,
        local_path: &str,
        remote_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        use tokio::io::AsyncReadExt;

        let stream = self.stream_mut()?;

        // No TYPE I here: connect() already put the session in binary mode
        // (the only type this provider ever sets, at every one of its eight
        // transfer_type sites, and again on every reconnect), so a per-upload
        // TYPE was one dead round trip per file: 47 ms on the lab link, which
        // the DAG engine review's 1 MiB upload row pays against a 12 ms
        // transfer, and a folder upload pays once per file.

        let mut file = tokio::fs::File::open(local_path)
            .await
            .map_err(ProviderError::IoError)?;
        let local_meta = file.metadata().await.map_err(ProviderError::IoError)?;
        let total_size = local_meta.len();
        // The time MFMT stamps on the remote at the end, read from the open
        // file as the upload starts. Read from the path once it is over, it was
        // the time of a save made meanwhile, lent to bytes that are not that
        // save's: a sync then read the pair as identical.
        let local_modified = local_meta.modified().ok();

        // Open streaming upload channel (PASV + STOR), under the same cap as the
        // reads: the two unbounded awaits live in `data_command`, which every
        // verb goes through.
        let opened = match Self::open_with_cap(stream.put_with_stream(remote_path)).await {
            Ok(opened) => opened,
            Err(err) => return Err(self.refused_store(remote_path, err)),
        };
        let data_stream = match opened {
            Some(data_stream) => data_stream,
            None => return Err(self.after_timed_out_open("uploading", remote_path).await),
        };

        // Every way out before the end aborts the transfer and fails the
        // upload. Dropping the data connection instead closes it cleanly, and
        // the server reads that as the end of the file: it stores the part it
        // received as the whole file and confirms it with `226`. ABOR asks it
        // to abort, and its verdict is read under a budget; a server blocked in
        // the read (vsftpd by default) may still store and confirm the part,
        // then answer the ABOR, so the guarantee is the client's error, not the
        // server's file. The channel aborts for a failed write; the local read
        // is not a channel operation, so its failure aborts here. A caller that
        // drops this upload (a cancelled transfer) cannot abort, since that has
        // to speak on the wire: the channel's `Drop` takes the session instead,
        // so no later command waits, with no deadline, for this transfer's
        // reply.
        let mut channel = DataChannel::new(self, data_stream, "uploading", remote_path);

        // Write in 64KB chunks for optimal throughput
        let mut chunk = [0u8; 65536];
        let mut total_written: u64 = 0;
        loop {
            let n = match file.read(&mut chunk).await {
                Ok(n) => n,
                Err(e) => {
                    channel.abandon().await;
                    drop(channel);
                    // The ABOR can draw two replies (vsftpd: `226` for the part
                    // it stored, then `225 No transfer to ABOR`), and the
                    // second one may land after the next command has started,
                    // to be read as its answer: the session is not handed on.
                    self.stream = None;
                    return Err(ProviderError::IoError(e));
                }
            };
            if n == 0 {
                break;
            }
            crate::transfer_dag::throttle::charge(
                crate::transfer_dag::governor::TransferDirection::Upload,
                n as u64,
            )
            .await;
            channel.write_all(&chunk[..n]).await?;
            total_written += n as u64;
            if let Some(ref progress) = on_progress {
                progress(total_written, total_size);
            }
        }
        // Flush all (TLS) buffers to the wire
        channel.flush().await?;

        // End of data. `close` sends our close_notify and FIN after the last
        // byte, closes the socket and reads the 226: the server writes the
        // file once it reads that EOF, and it has nothing to send on a STOR
        // data connection before it (the TLS 1.2 cap in `make_tls_connector`
        // keeps TLS 1.3 post-handshake tickets off it), so closing does not
        // race unread bytes into a reset. It replaces our own shutdown, drain to the
        // server's EOF and second shutdown kept harmless by a wrapper: under
        // suppaftp 12 a second shutdown of a socket closed on both sides
        // fails with "not connected", and `finish` reports that failure for
        // an upload even after a 226. A shutdown error is still reported
        // after a 226, as before. Over TLS it hid the server's refusal: a
        // server that rejects the file at the end (`552`) and resets the data
        // connection makes our close_notify fail with a broken pipe, which is
        // what `finish` returned, and the stale-session check then sent the
        // file again against a permanent refusal. `close_upload` reads the
        // reply first (see `FtpsStream`). Plain TCP was not affected: a
        // shutdown after a reset is Ok, and the `552` is read.
        channel
            .close_upload()
            .await?
            .map_err(Self::transfer_verdict_error)?;

        self.preserve_remote_mtime(remote_path, local_modified)
            .await;
        Ok(())
    }

    /// Give the remote file the local one's mtime via MFMT (draft-somers-ftp-mfxx).
    /// MFMT is a standalone FTP command, NOT a SITE sub-command.
    /// Best practice: FileZilla, WinSCP, lftp all do this after upload. A
    /// refusal fails nothing: the bytes are there.
    async fn preserve_remote_mtime(
        &mut self,
        remote_path: &str,
        local_modified: Option<std::time::SystemTime>,
    ) {
        if self.mfmt_supported {
            let mfmt_time = local_modified
                .and_then(|mtime| mtime.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|duration| chrono::DateTime::from_timestamp(duration.as_secs() as i64, 0))
                .map(|dt| dt.format("%Y%m%d%H%M%S").to_string());
            if let (Some(mfmt_time), Some(stream)) = (mfmt_time, self.stream.as_mut()) {
                // MFMT <time-val> <pathname>: expects 213 response
                let cmd = format!("MFMT {} {}", mfmt_time, remote_path);
                match tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    stream.custom_command(&cmd, &[suppaftp::Status::File]),
                )
                .await
                {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => {
                        tracing::debug!("FTP MFMT failed (non-fatal): {}", ftp_error_text(&e))
                    }
                    Err(_) => {
                        // The next command, whichever it is, redials to the
                        // folder this session was in.
                        self.stream = None;
                        self.abandoned_command.store(true, Ordering::Relaxed);
                        tracing::debug!("FTP MFMT timed out (non-fatal)");
                    }
                }
            }
        }
    }

    /// Compute a remote file checksum on the server, never by downloading.
    ///
    /// `wanted` is a canonical key (`md5`, `sha256`, ...). It is served by
    /// `HASH` when the server lists it, after selecting it with `OPTS HASH`
    /// unless the session already has it selected, or else by the legacy
    /// verb bound to it. An algorithm the server does not offer yields an
    /// empty map, without sending anything: hashing with another one would
    /// cost the server a full read of the file for an answer nobody asked
    /// for. With no `wanted`, see [`FtpHashSupport::default_route`].
    ///
    /// The digest is keyed by the algorithm the reply names, not by the one
    /// asked for, so a server that ignores the selection cannot pass one
    /// digest off as another.
    pub async fn remote_checksum(
        &mut self,
        path: &str,
        wanted: Option<&str>,
    ) -> Result<std::collections::HashMap<String, String>, ProviderError> {
        // Public, so it can be called without `checksum`: it needs the G54
        // entry check of its own (a leftover or an abandoned reply).
        self.redial_if_a_reply_is_pending().await?;
        if !self.hash.any() {
            return Err(ProviderError::Other(
                "Server does not support hash commands".to_string(),
            ));
        }
        let route = match wanted {
            Some(key) => self.hash.route(key),
            None => self.hash.default_route(),
        };
        let mut result = std::collections::HashMap::new();
        let Some(route) = route else {
            return Ok(result);
        };

        match route {
            HashRoute::Hash { select } => {
                if let Some(label) = select {
                    self.stream_mut()?
                        .custom_command(format!("OPTS HASH {label}"), &[Status::CommandOk])
                        .await
                        .map_err(|e| ftp_failure(&e))?;
                    self.hash.hash_selected = Some(label);
                }
                let response = self
                    .stream_mut()?
                    .custom_command(format!("HASH {path}"), &[Status::File, Status::CommandOk])
                    .await
                    .map_err(|e| Self::classify_data_failure("hashing", path, e))?;
                let (key, hex) = parse_hash_reply(&response.body).ok_or_else(|| {
                    ProviderError::ServerError("Unrecognised HASH reply".to_string())
                })?;
                result.insert(key, hex);
            }
            HashRoute::Legacy(verb, key) => {
                let response = self
                    .stream_mut()?
                    .custom_command(
                        format!("{verb} {path}"),
                        &[
                            Status::File,
                            Status::CommandOk,
                            Status::RequestedFileActionOk,
                        ],
                    )
                    .await
                    .map_err(|e| Self::classify_data_failure("hashing", path, e))?;
                let hex = parse_legacy_reply(&response.body).ok_or_else(|| {
                    ProviderError::ServerError(format!("Unrecognised {verb} reply"))
                })?;
                result.insert(key.to_string(), hex);
            }
        }

        Ok(result)
    }
}

/// How long a transfer the client stopped before its end waits for the
/// server's word on that early close. The bytes asked for are already in, so
/// the wait decides nothing about them: a server that never answers (no
/// `426`, no rate line) must not hold the read until its idle timeout.
const EARLY_STOP_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

/// PD-FTP-1 per-range writer. Dials a fresh independent FTP connection from
/// `spec`, REST+RETR from `start`, and streams **exactly** `end - start + 1`
/// bytes into `temp_path` at absolute offset `start`. One call == one fresh
/// control+data connection, so N ranges of one file = N independent
/// connections, the same model as the FTP session pool and PD-SFTP-2.
///
/// Strict gate: a `read() == 0` before `expected` bytes is a hard
/// [`ProviderError`], never a silent short read, never `ServerIgnoredRange`
/// (FTP REST+RETR has no HTTP-200 analogue). Writes are clamped to the
/// window so a remote file that grew mid-transfer cannot corrupt the
/// neighbouring range.
#[allow(clippy::too_many_arguments)]
async fn ftp_download_one_range(
    spec: FtpConfig,
    remote_path: String,
    chunk_size: usize,
    start: u64,
    end: u64,
    temp_path: PathBuf,
    aggregate: Arc<AtomicU64>,
    cancel: CancellationToken,
    mark: RangeMark,
) -> Result<ConcurrentRangeOutcome, ProviderError> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt as _};

    let expected = end - start + 1;

    // Independent worker: its own control + data connection.
    let mut worker = FtpProvider::new(spec);
    // connect() puts the session in binary mode; no per-range TYPE I (the
    // same invariant upload_single relies on).
    worker.connect().await?;

    {
        let stream = worker.stream_mut()?;
        // Queue the offset; REST is sent by the next RETR, after PASV.
        stream.resume_transfer(start as usize).await.map_err(|e| {
            ProviderError::TransferFailed(format!(
                "Failed to prepare FTP restart offset: {}",
                ftp_error_text(&e)
            ))
        })?;
    }

    let opened = {
        let stream = worker.stream_mut()?;
        FtpProvider::open_with_cap(stream.retr_as_stream(&remote_path)).await
    };
    let opened = match opened {
        Ok(opened) => opened,
        Err(err) => {
            return Err(worker.refused_restart_open(
                "downloading a range of",
                &remote_path,
                start,
                err,
            ))
        }
    };
    let mut data_stream = match opened {
        Some(data_stream) => data_stream,
        None => {
            return Err(worker
                .after_timed_out_open("downloading a range of", &remote_path)
                .await)
        }
    };

    let mut out = tokio::fs::OpenOptions::new()
        .write(true)
        .open(&temp_path)
        .await
        .map_err(ProviderError::IoError)?;
    out.seek(std::io::SeekFrom::Start(start))
        .await
        .map_err(ProviderError::IoError)?;

    let mut buf = vec![0u8; chunk_size];
    let mut written: u64 = 0;

    // A connection that drops, or data that stops for longer than a
    // single-stream download waits, fails the window as recoverable: the
    // engine resumes it from its mark on a connection of its own.
    let copied: Result<(), ProviderError> = async {
        while written < expected {
            tokio::select! {
                _ = cancel.cancelled() => {
                    return Err(ProviderError::TransferFailed(
                        "Transfer cancelled by user".to_string(),
                    ));
                }
                read = tokio::time::timeout(DATA_IDLE_TIMEOUT, data_stream.read(&mut buf)) => {
                    let n = match read {
                        Ok(Ok(n)) => n,
                        Ok(Err(e)) => return Err(ftp_range_read_error(e)),
                        Err(_) => return Err(ProviderError::Timeout),
                    };
                    if n == 0 {
                        // Strict gate: premature EOF, no silent short read.
                        return Err(ProviderError::TransferFailed(format!(
                            "FTP range short read: expected {} bytes at offset {}, got {}",
                            expected, start, written
                        )));
                    }
                    let take = std::cmp::min(n as u64, expected - written) as usize;
                    crate::transfer_dag::throttle::charge(crate::transfer_dag::governor::TransferDirection::Download, take as u64).await;
                    out.write_all(&buf[..take])
                        .await
                        .map_err(ProviderError::IoError)?;
                    aggregate.fetch_add(take as u64, Ordering::Relaxed);
                    written += take as u64;
                    mark.advance(start + written);
                }
            }
        }
        Ok(())
    }
    .await;
    settle_range_attempt(&mut out, copied).await?;

    out.flush().await.map_err(ProviderError::IoError)?;
    out.sync_all().await.map_err(ProviderError::IoError)?;

    // The bounded RETR intentionally stopped before EOF, and the window's
    // bytes are all in (the strict gate above): what the server says about
    // the early close concerns the part it did not send, and servers say
    // different things (`426`, or Pure-FTPd's `150 ... (measured here)` rate
    // line), so any reply is accepted, and none is waited for past the
    // budget. The connection is disposable (one per range), so disconnect
    // regardless: the same posture as `read_range`.
    let finished = tokio::time::timeout(EARLY_STOP_BUDGET, data_stream.finish()).await;
    let _ = worker.disconnect().await;
    if let Ok(Err(err)) = finished {
        tracing::debug!("FTP range at offset {start}: {err} after the window was read whole");
    }

    Ok(ConcurrentRangeOutcome::Completed)
}

/// A failed read of a window's data connection. A connection that dropped
/// is recoverable, so the engine resumes the window from its mark on a
/// connection of its own; anything else fails the window.
fn ftp_range_read_error(e: std::io::Error) -> ProviderError {
    if e.kind() == std::io::ErrorKind::TimedOut {
        ProviderError::Timeout
    } else if super::types::is_session_closed_error_message(&e.to_string()) {
        ProviderError::ConnectionLost(format!("Range read error: {e}"))
    } else {
        ProviderError::TransferFailed(format!("Range read error: {e}"))
    }
}

#[cfg(test)]
mod pasv_address_tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    /// A server whose 227 reply names another host (203.0.113.9, a
    /// documentation address nothing answers on) while its data listener is
    /// on the control connection's address. A client that follows the reply
    /// is steered away; one that uses the control peer gets the bytes.
    async fn steering_server() -> (u16, tokio::task::JoinHandle<()>) {
        steering_server_with("127.0.0.1", "203,0,113,9").await
    }

    /// The control connection on 127.0.0.1; the data listener bound on
    /// `data_bind`; the 227 reply naming `named` (a PASV host tuple).
    async fn steering_server_with(
        data_bind: &'static str,
        named: &'static str,
    ) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(15), async move {
                let (socket, _) = listener.accept().await.unwrap();
                let (read, mut write) = socket.into_split();
                let mut lines = BufReader::new(read).lines();
                let mut data_listener: Option<TcpListener> = None;
                write.write_all(b"220 ready\r\n").await.unwrap();
                while let Ok(Some(line)) = lines.next_line().await {
                    let verb = line.split(' ').next().unwrap_or("").to_string();
                    let reply = match verb.as_str() {
                        "USER" => "331 password please\r\n".to_string(),
                        "PASS" => "230 logged in\r\n".to_string(),
                        "PWD" => "257 \"/\" is current\r\n".to_string(),
                        "FEAT" => "211-Features\r\n211 End\r\n".to_string(),
                        "SIZE" => "213 4\r\n".to_string(),
                        "PASV" => {
                            let data = TcpListener::bind((data_bind, 0)).await.unwrap();
                            let p = data.local_addr().unwrap().port();
                            data_listener = Some(data);
                            format!(
                                "227 Entering Passive Mode ({named},{},{})\r\n",
                                p / 256,
                                p % 256
                            )
                        }
                        "EPSV" => "500 not here\r\n".to_string(),
                        "RETR" => {
                            let data = data_listener.take().expect("RETR without PASV");
                            let (mut data, _) = data.accept().await.unwrap();
                            write.write_all(b"150 opening\r\n").await.unwrap();
                            let _ = data.write_all(b"DATA").await;
                            drop(data);
                            "226 done\r\n".to_string()
                        }
                        "QUIT" => "221 goodbye\r\n".to_string(),
                        _ => "200 ok\r\n".to_string(),
                    };
                    if write.write_all(reply.as_bytes()).await.is_err() || verb == "QUIT" {
                        break;
                    }
                }
            })
            .await;
        });
        (port, server)
    }

    fn config(port: u16, trust_pasv_address: bool) -> FtpConfig {
        FtpConfig {
            host: "127.0.0.1".to_string(),
            port,
            username: "u".to_string(),
            password: "p".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: false,
            initial_path: None,
            trust_pasv_address,
        }
    }

    /// #1506 Requested 188: by default the data connection goes to the
    /// control peer, so a 227 reply naming another host cannot steer it.
    #[tokio::test]
    async fn a_pasv_reply_cannot_steer_the_data_connection() {
        let (port, server) = steering_server().await;
        let mut provider = FtpProvider::new(config(port, false));
        provider.connect().await.expect("connect");
        let bytes = tokio::time::timeout(
            Duration::from_secs(10),
            provider.download_to_bytes("/f.bin"),
        )
        .await
        .expect("the data connection must not wait on 203.0.113.9")
        .expect("download");
        assert_eq!(bytes, b"DATA");
        server.abort();
    }

    /// The opt-in over the wire (CodeRabbit on #1524): with the option set,
    /// the data connection goes to the address the 227 reply names, here
    /// 127.0.0.2, where the only data listener is. Linux routes all of
    /// 127/8 to loopback; other systems need an alias, so the test is Linux's.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_pasv_opt_in_connects_where_the_reply_says() {
        let (port, server) = steering_server_with("127.0.0.2", "127,0,0,2").await;
        let mut provider = FtpProvider::new(config(port, true));
        provider.connect().await.expect("connect");
        let bytes = tokio::time::timeout(
            Duration::from_secs(10),
            provider.download_to_bytes("/f.bin"),
        )
        .await
        .expect("the data connection must reach 127.0.0.2")
        .expect("download");
        assert_eq!(bytes, b"DATA");
        server.abort();
    }

    /// The profile option is read from the saved profile's extra map, off by
    /// default.
    #[test]
    fn trust_pasv_address_is_an_explicit_opt_in() {
        let mut extra = std::collections::HashMap::new();
        let profile =
            |extra: std::collections::HashMap<String, String>| crate::providers::ProviderConfig {
                name: "t".to_string(),
                provider_type: ProviderType::Ftp,
                host: "ftp.example.com".to_string(),
                port: Some(21),
                username: Some("u".to_string()),
                password: Some("p".to_string()),
                initial_path: None,
                extra,
            };
        assert!(
            !FtpConfig::from_provider_config(&profile(extra.clone()))
                .unwrap()
                .trust_pasv_address
        );
        extra.insert("trust_pasv_address".to_string(), "true".to_string());
        assert!(
            FtpConfig::from_provider_config(&profile(extra))
                .unwrap()
                .trust_pasv_address
        );
    }
}

#[cfg(test)]
mod restart_contract_tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    const CONTENT: &[u8] = b"0123456789abcdef";
    type CommandLog = Arc<Mutex<Vec<String>>>;

    /// How the strict server answers `REST`.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Restart {
        Accept,
        /// 501: this offset refused, a retry may do better.
        Refuse,
        /// 502: no restart support at all.
        Unsupported,
    }

    /// Like strict REST servers, forget the offset on any command other than
    /// the RETR immediately following it. Distinct bytes expose a lost offset.
    /// Serves `sessions` control connections one after the other, each with
    /// its own passive listener: a data connection the client opened for a
    /// refused `REST` must not be taken for the next session's `RETR`.
    async fn strict_server(
        restart: Restart,
        sessions: usize,
    ) -> (FtpConfig, CommandLog, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let log: CommandLog = Arc::new(Mutex::new(Vec::new()));
        let commands = Arc::clone(&log);
        let server = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(15), async move {
                for _ in 0..sessions {
                    let (socket, _) = listener.accept().await.unwrap();
                    let (read, mut write) = socket.into_split();
                    let mut lines = BufReader::new(read).lines();
                    let mut restart_at: Option<usize> = None;
                    let mut data_listener: Option<TcpListener> = None;
                    write.write_all(b"220 ready\r\n").await.unwrap();
                    while let Ok(Some(line)) = lines.next_line().await {
                        commands.lock().unwrap().push(line.clone());
                        let offset = restart_at.take().unwrap_or(0);
                        let (verb, argument) = line.split_once(' ').unwrap_or((&line, ""));
                        let reply = match verb {
                            "USER" => "331 password please\r\n".to_string(),
                            "PASS" => "230 logged in\r\n".to_string(),
                            "PWD" => "257 \"/\" is current\r\n".to_string(),
                            "FEAT" => "211-Features\r\n211 End\r\n".to_string(),
                            "SIZE" => format!("213 {}\r\n", CONTENT.len()),
                            "PASV" | "EPSV" => {
                                let data = TcpListener::bind("127.0.0.1:0").await.unwrap();
                                let data_port = data.local_addr().unwrap().port();
                                data_listener = Some(data);
                                if verb == "PASV" {
                                    format!(
                                        "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                                        data_port / 256,
                                        data_port % 256
                                    )
                                } else {
                                    format!(
                                        "229 Entering Extended Passive Mode (|||{data_port}|)\r\n"
                                    )
                                }
                            }
                            "REST" => match restart {
                                Restart::Refuse => "501 restart refused\r\n".to_string(),
                                Restart::Unsupported => "502 REST not implemented\r\n".to_string(),
                                Restart::Accept => {
                                    restart_at = Some(argument.parse().unwrap());
                                    "350 restarting\r\n".to_string()
                                }
                            },
                            "RETR" => {
                                let data = data_listener.take().expect("RETR without PASV");
                                let (mut data, _) = data.accept().await.unwrap();
                                write.write_all(b"150 opening\r\n").await.unwrap();
                                let _ = data.write_all(&CONTENT[offset..]).await;
                                drop(data);
                                "226 done\r\n".to_string()
                            }
                            "QUIT" => "221 goodbye\r\n".to_string(),
                            _ => "200 ok\r\n".to_string(),
                        };
                        if write.write_all(reply.as_bytes()).await.is_err() || verb == "QUIT" {
                            break;
                        }
                    }
                }
            })
            .await
            .expect("the strict restart server must end");
        });
        let config = FtpConfig {
            host: "127.0.0.1".to_string(),
            port,
            username: "u".to_string(),
            password: "p".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: false,
            initial_path: None,
            trust_pasv_address: false,
        };
        (config, log, server)
    }

    /// A refused offset stays retryable and says that a restart was refused,
    /// rather than reading like a refused download of the file.
    fn assert_refused_restart(err: ProviderError) {
        let message = err.to_string();
        assert!(matches!(err, ProviderError::TransferFailed(_)), "{err:?}");
        assert!(message.contains("restart refused"), "{message}");
        assert!(message.contains("/f.bin from byte 4"), "{message}");
    }

    fn reply(status: Status, body: &str) -> FtpError {
        FtpError::UnexpectedResponse(suppaftp::types::Response::new(
            status,
            body.as_bytes().to_vec(),
        ))
    }

    /// One row per reply an opening with a queued offset can end with. REST
    /// never answers 550 or 553 (RFC 959), so those stay about the file;
    /// 502 and 504 mean no restart support, which no retry fixes.
    #[test]
    fn a_refused_restart_is_classified_by_who_refused_it() {
        let classify = |err| FtpProvider::classify_restart_failure("resuming", "/f.bin", 4, err);

        for status in [Status::NotImplemented, Status::NotImplementedParameter] {
            let err = classify(reply(status, "REST not implemented"));
            let message = err.to_string();
            assert!(matches!(err, ProviderError::NotSupported(_)), "{err:?}");
            assert!(message.contains("does not support restarting"), "{message}");
            assert!(message.contains("/f.bin from byte 4"), "{message}");
        }

        assert_refused_restart(classify(reply(Status::BadArguments, "restart refused")));

        let err = classify(reply(
            Status::FileUnavailable,
            "/f.bin: No such file or directory",
        ));
        assert!(matches!(err, ProviderError::NotFound(_)), "{err:?}");

        let err = classify(reply(Status::FileUnavailable, "Permission denied"));
        assert!(matches!(err, ProviderError::InvalidPath(_)), "{err:?}");
    }

    fn assert_restart_commands(log: &CommandLog, rejected: bool) {
        let commands = log.lock().unwrap();
        let rest = commands.iter().position(|line| line == "REST 4").unwrap();
        assert_eq!(
            commands
                .iter()
                .filter(|line| line.starts_with("REST "))
                .count(),
            1
        );
        assert!(
            matches!(commands[rest - 1].as_str(), "PASV" | "EPSV"),
            "{commands:?}"
        );
        if rejected {
            assert!(
                !commands.iter().any(|line| line.starts_with("RETR ")),
                "{commands:?}"
            );
        } else {
            assert_eq!(commands[rest + 1], "RETR /f.bin", "{commands:?}");
        }
    }

    /// Both range routes must read from the requested byte, preserve other
    /// windows, and surface a refused REST from transfer open without RETR.
    #[tokio::test]
    async fn ftp_ranges_obey_the_deferred_restart_contract() {
        for parallel_window in [false, true] {
            for rejected in [false, true] {
                let restart = if rejected {
                    Restart::Refuse
                } else {
                    Restart::Accept
                };
                let (config, log, server) = strict_server(restart, 1).await;
                let directory = tempfile::tempdir().unwrap();
                let path = directory.path().join("f.bin.aerotmp");
                let original = vec![b'_'; CONTENT.len()];
                std::fs::write(&path, &original).unwrap();
                let aggregate = Arc::new(AtomicU64::new(0));
                let mark = RangeMark::new(4);
                let result = tokio::time::timeout(Duration::from_secs(10), async {
                    if parallel_window {
                        ftp_download_one_range(
                            config,
                            "/f.bin".to_string(),
                            64 * 1024,
                            4,
                            9,
                            path.clone(),
                            Arc::clone(&aggregate),
                            CancellationToken::new(),
                            mark.clone(),
                        )
                        .await
                        .map(|_| Vec::new())
                    } else {
                        let mut provider = FtpProvider::new(config);
                        provider.connect().await.unwrap();
                        let result = provider.read_range("/f.bin", 4, 6).await;
                        let _ = provider.disconnect().await;
                        result
                    }
                })
                .await
                .expect("the range attempt must end");
                server.await.unwrap();
                assert_restart_commands(&log, rejected);
                if rejected {
                    assert_refused_restart(result.unwrap_err());
                    assert_eq!(std::fs::read(&path).unwrap(), original);
                    assert_eq!(aggregate.load(Ordering::Relaxed), 0);
                    assert_eq!(mark.reached(), 4);
                } else if parallel_window {
                    result.unwrap();
                    let mut expected = original;
                    expected[4..10].copy_from_slice(&CONTENT[4..10]);
                    assert_eq!(std::fs::read(&path).unwrap(), expected);
                    assert_eq!(aggregate.load(Ordering::Relaxed), 6);
                    assert_eq!(mark.reached(), 10);
                } else {
                    assert_eq!(result.unwrap(), CONTENT[4..10]);
                }
            }
        }
    }

    /// Inplace is process-global: isolate this test so concurrent tests keep
    /// their normal atomic-download mode. The child proves it ran by writing a
    /// marker after its last assertion, so the parent depends neither on the
    /// harness's summary line (libtest and cargo-nextest print different
    /// ones) nor on a module path spelled out by hand: a filter that matches
    /// nothing exits 0 with no marker and fails here.
    #[test]
    fn ftp_inplace_resume_obeys_the_deferred_restart_contract() {
        const CHILD: &str = "AEROFTP_TEST_FTP_INPLACE_RESTART_CHILD";
        let Some(marker) = std::env::var_os(CHILD) else {
            let directory = tempfile::tempdir().unwrap();
            let marker = directory.path().join("child-finished");
            let name = concat!(
                module_path!(),
                "::ftp_inplace_resume_obeys_the_deferred_restart_contract"
            );
            // The harness names a test without the crate: `module_path!()`
            // starts with it.
            let name = name.split_once("::").map_or(name, |(_, rest)| rest);
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--test-threads=1"])
                .env(CHILD, &marker)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                marker.exists(),
                "the child ran no test for {name:?}: {}",
                String::from_utf8_lossy(&output.stdout)
            );
            return;
        };
        super::super::atomic_write::set_inplace_mode(true);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                for restart in [Restart::Accept, Restart::Refuse, Restart::Unsupported] {
                    let sessions = if restart == Restart::Unsupported {
                        2
                    } else {
                        1
                    };
                    let (config, log, server) = strict_server(restart, sessions).await;
                    let mut provider = FtpProvider::new(config);
                    provider.connect().await.unwrap();
                    let directory = tempfile::tempdir().unwrap();
                    let path = directory.path().join("f.bin");
                    std::fs::write(&path, &CONTENT[..4]).unwrap();
                    let result = tokio::time::timeout(
                        Duration::from_secs(10),
                        provider.resume_download("/f.bin", path.to_str().unwrap(), 4, None),
                    )
                    .await
                    .expect("the resume attempt must end");
                    if restart == Restart::Unsupported {
                        // No restart on this server: the part is downloaded
                        // again from byte 0 on a fresh session, and a second
                        // resume does not offer REST again.
                        result.unwrap();
                        assert_eq!(std::fs::read(&path).unwrap(), CONTENT);
                        std::fs::write(&path, &CONTENT[..4]).unwrap();
                        tokio::time::timeout(
                            Duration::from_secs(10),
                            provider.resume_download("/f.bin", path.to_str().unwrap(), 4, None),
                        )
                        .await
                        .expect("the second resume must end")
                        .unwrap();
                        assert_eq!(std::fs::read(&path).unwrap(), CONTENT);
                        let _ = provider.disconnect().await;
                        server.await.unwrap();
                        let commands = log.lock().unwrap();
                        let rest: Vec<_> = commands
                            .iter()
                            .filter(|line| line.starts_with("REST "))
                            .collect();
                        assert_eq!(rest, ["REST 4"], "{commands:?}");
                        assert_eq!(
                            commands
                                .iter()
                                .filter(|line| *line == "RETR /f.bin")
                                .count(),
                            2,
                            "{commands:?}"
                        );
                        continue;
                    }
                    let _ = provider.disconnect().await;
                    server.await.unwrap();
                    let rejected = restart == Restart::Refuse;
                    assert_restart_commands(&log, rejected);
                    if rejected {
                        assert_refused_restart(result.unwrap_err());
                        assert_eq!(std::fs::read(&path).unwrap(), CONTENT[..4]);
                    } else {
                        result.unwrap();
                        assert_eq!(std::fs::read(&path).unwrap(), CONTENT);
                    }
                }
            });
        std::fs::write(marker, b"").unwrap();
    }

    /// A server that refuses `REST` with 502 to every connection, serving
    /// each control connection on its own task (the windows of a parallel
    /// download each open one) with its own passive listener per PASV. The
    /// log prefixes every line with the connection's number, counted from 1.
    async fn no_restart_server(
        content: Arc<Vec<u8>>,
    ) -> (FtpConfig, CommandLog, tokio::task::JoinHandle<()>) {
        no_restart_server_with(content, false).await
    }

    /// [`no_restart_server`] whose object, with `time_moves`, is another one at
    /// every MLST.
    async fn no_restart_server_with(
        content: Arc<Vec<u8>>,
        time_moves: bool,
    ) -> (FtpConfig, CommandLog, tokio::task::JoinHandle<()>) {
        let mlst_readings = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let log: CommandLog = Arc::new(Mutex::new(Vec::new()));
        let commands = Arc::clone(&log);
        let server = tokio::spawn(async move {
            let mut connection = 0usize;
            while let Ok((socket, _)) = listener.accept().await {
                connection += 1;
                let commands = Arc::clone(&commands);
                let content = Arc::clone(&content);
                let mlst_readings = Arc::clone(&mlst_readings);
                tokio::spawn(async move {
                    let (read, mut write) = socket.into_split();
                    let mut lines = BufReader::new(read).lines();
                    let mut data_listener: Option<TcpListener> = None;
                    if write.write_all(b"220 ready\r\n").await.is_err() {
                        return;
                    }
                    while let Ok(Some(line)) = lines.next_line().await {
                        commands
                            .lock()
                            .unwrap()
                            .push(format!("{connection} {line}"));
                        let (verb, _) = line.split_once(' ').unwrap_or((&line, ""));
                        let reply = match verb {
                            "USER" => "331 password please\r\n".to_string(),
                            "PASS" => "230 logged in\r\n".to_string(),
                            "PWD" => "257 \"/\" is current\r\n".to_string(),
                            "FEAT" => "211-Features\r\n MLST size*;modify*;type*;\r\n211 End\r\n"
                                .to_string(),
                            "SIZE" => format!("213 {}\r\n", content.len()),
                            "MLST" => {
                                let reading =
                                    mlst_readings.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                let second = if time_moves { reading } else { 0 };
                                format!(
                                    "250-Listing /f.bin\r\n type=file;size={};modify=202601010000{second:02}; /f.bin\r\n250 End\r\n",
                                    content.len()
                                )
                            }
                            "PASV" | "EPSV" => {
                                let data = TcpListener::bind("127.0.0.1:0").await.unwrap();
                                let data_port = data.local_addr().unwrap().port();
                                data_listener = Some(data);
                                if verb == "PASV" {
                                    format!(
                                        "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                                        data_port / 256,
                                        data_port % 256
                                    )
                                } else {
                                    format!(
                                        "229 Entering Extended Passive Mode (|||{data_port}|)\r\n"
                                    )
                                }
                            }
                            "REST" => "502 REST not implemented\r\n".to_string(),
                            "RETR" => {
                                let Some(data) = data_listener.take() else {
                                    return;
                                };
                                let Ok((mut data, _)) = data.accept().await else {
                                    return;
                                };
                                if write.write_all(b"150 opening\r\n").await.is_err() {
                                    return;
                                }
                                let sent = data.write_all(&content).await;
                                drop(data);
                                if sent.is_ok() {
                                    "226 done\r\n".to_string()
                                } else {
                                    "426 connection closed\r\n".to_string()
                                }
                            }
                            "QUIT" => "221 goodbye\r\n".to_string(),
                            _ => "200 ok\r\n".to_string(),
                        };
                        if write.write_all(reply.as_bytes()).await.is_err() || verb == "QUIT" {
                            return;
                        }
                    }
                });
            }
        });
        let config = FtpConfig {
            host: "127.0.0.1".to_string(),
            port,
            username: "u".to_string(),
            password: "p".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: false,
            initial_path: None,
            trust_pasv_address: false,
        };
        (config, log, server)
    }

    /// The executor asks after a failed attempt, to tell the retry of this entry.
    #[tokio::test]
    async fn a_refusal_stands_when_the_stream_after_it_fails() {
        let (config, _log, server) = no_restart_server(Arc::new(vec![7u8; 64])).await;
        let mut provider = FtpProvider::new(config);
        let directory = tempfile::tempdir().unwrap();
        let out = directory.path().join("f.bin");
        assert!(provider
            .download_after_refusal("/f.bin", out.to_str().unwrap(), 64, None)
            .await
            .is_err());
        assert!(provider.download_was_refused());
        server.abort();
    }

    /// RETR carries no time: after a refusal two readings around the transfer
    /// stand in for it, handed over once.
    #[tokio::test]
    async fn a_download_after_a_refusal_keeps_the_time_both_readings_agree_on() {
        let (config, log, server) = no_restart_server(Arc::new(vec![7u8; 64])).await;
        let mut provider = FtpProvider::new(config);
        provider.connect().await.unwrap();
        let directory = tempfile::tempdir().unwrap();
        let out = directory.path().join("f.bin");
        provider
            .download_after_refusal("/f.bin", out.to_str().unwrap(), 64, None)
            .await
            .unwrap();
        let time = provider.take_download_time(false).expect("the MLST time");
        assert!(crate::parse_remote_mtime(&time).is_some(), "{time}");
        assert_eq!(provider.take_download_time(true), None, "taken once");
        let readings = log
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.contains("MLST"))
            .count();
        assert_eq!(readings, 2, "one reading on each side of the transfer");
        let _ = provider.disconnect().await;
        server.abort();

        let (config, _, server) = no_restart_server_with(Arc::new(vec![7u8; 64]), true).await;
        let mut provider = FtpProvider::new(config);
        provider.connect().await.unwrap();
        provider
            .download_after_refusal("/f.bin", out.to_str().unwrap(), 64, None)
            .await
            .unwrap();
        assert_eq!(
            provider.take_download_time(false),
            None,
            "two readings that differ say nothing about what RETR read"
        );
        let _ = provider.disconnect().await;
        server.abort();
    }

    /// A reading that ran out leaves no session behind to read its late reply.
    #[tokio::test]
    async fn a_time_reading_that_runs_out_gives_up_the_session() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (read, mut write) = socket.into_split();
            let mut lines = BufReader::new(read).lines();
            write.write_all(b"220 ready\r\n").await.unwrap();
            while let Ok(Some(line)) = lines.next_line().await {
                let verb = line.split_whitespace().next().unwrap_or("").to_string();
                let reply = match verb.as_str() {
                    "USER" => "331 password please\r\n",
                    "PASS" => "230 logged in\r\n",
                    "PWD" => "257 \"/\" is current\r\n",
                    "FEAT" => "211-Features\r\n MLST size*;modify*;type*;\r\n211 End\r\n",
                    "MLST" => continue,
                    _ => "200 ok\r\n",
                };
                if write.write_all(reply.as_bytes()).await.is_err() {
                    return;
                }
            }
        });
        let config = FtpConfig {
            host: "127.0.0.1".to_string(),
            port,
            ..no_restart_server(Arc::new(vec![])).await.0
        };
        let mut provider = FtpProvider::new(config);
        provider.connect().await.unwrap();
        assert!(provider.mlst_supported);

        tokio::time::pause();
        assert_eq!(provider.time_reading("/f.bin").await, None);
        assert!(provider.stream.is_none());
    }

    /// A refusal the caller saw reaches the plain `download`, once.
    #[tokio::test]
    async fn a_download_after_the_callers_refusal_reads_the_time_around_it() {
        let (config, log, server) = no_restart_server(Arc::new(vec![7u8; 64])).await;
        let mut provider = FtpProvider::new(config);
        provider.connect().await.unwrap();
        let directory = tempfile::tempdir().unwrap();
        let out = directory.path().join("f.bin");
        let readings = |log: &CommandLog| {
            log.lock()
                .unwrap()
                .iter()
                .filter(|line| line.contains("MLST"))
                .count()
        };

        let plain = readings(&log);
        provider
            .download("/f.bin", out.to_str().unwrap(), None)
            .await
            .unwrap();
        let plain = readings(&log) - plain;
        assert_eq!(
            provider.take_download_time(true),
            None,
            "no reading was asked"
        );

        provider.expect_moved_source();
        let refused = readings(&log);
        provider
            .download("/f.bin", out.to_str().unwrap(), None)
            .await
            .unwrap();
        assert_eq!(readings(&log) - refused, plain + 2, "one on each side");
        assert!(provider.take_download_time(true).is_some());

        let again = readings(&log);
        provider
            .download("/f.bin", out.to_str().unwrap(), None)
            .await
            .unwrap();
        assert_eq!(readings(&log) - again, plain, "the expectation is used up");
        let _ = provider.disconnect().await;
        server.abort();
    }

    /// A parallel download against a server without restart support: the
    /// window past byte 0 is refused with 502, and the file still arrives
    /// whole and identical over one stream. The answer is kept, so the next
    /// download takes one stream straight away: no window connection and no
    /// `REST` at all.
    #[tokio::test]
    async fn a_parallel_download_falls_back_to_one_stream_without_restart() {
        let content: Arc<Vec<u8>> = Arc::new(
            (0..2 * 1024 * 1024 + 1234)
                .map(|i| (i % 251) as u8)
                .collect(),
        );
        let (config, log, server) = no_restart_server(Arc::clone(&content)).await;
        let mut provider = FtpProvider::new(config);
        provider.connect().await.unwrap();
        provider.set_multi_thread_download(2, FTP_MULTI_THREAD_CUTOFF_FLOOR);
        assert_eq!(provider.planned_download_segments(content.len() as u64), 2);
        let directory = tempfile::tempdir().unwrap();

        let first = directory.path().join("first.bin");
        tokio::time::timeout(
            Duration::from_secs(20),
            provider.download("/f.bin", first.to_str().unwrap(), None),
        )
        .await
        .expect("the first download must end")
        .unwrap();
        assert!(
            std::fs::read(&first).unwrap() == *content,
            "first download differs"
        );
        let (connections, refused) = {
            let commands = log.lock().unwrap();
            let connections: std::collections::BTreeSet<_> = commands
                .iter()
                .filter_map(|line| line.split_once(' ').map(|(n, _)| n.to_string()))
                .collect();
            let refused = commands
                .iter()
                .filter(|line| line.contains(" REST "))
                .count();
            (connections.len(), refused)
        };
        assert!(
            connections >= 2,
            "no window connection was opened: {connections}"
        );
        assert!(refused >= 1, "no window asked for a restart");

        let mark = log.lock().unwrap().len();
        let second = directory.path().join("second.bin");
        tokio::time::timeout(
            Duration::from_secs(20),
            provider.download("/f.bin", second.to_str().unwrap(), None),
        )
        .await
        .expect("the second download must end")
        .unwrap();
        assert!(
            std::fs::read(&second).unwrap() == *content,
            "second download differs"
        );
        let _ = provider.disconnect().await;
        server.abort();
        let commands = log.lock().unwrap();
        let later = &commands[mark..];
        assert!(
            later.iter().all(|line| line.starts_with("1 ")),
            "the second download opened another connection: {later:?}"
        );
        assert!(
            !later.iter().any(|line| line.contains(" REST ")),
            "the second download asked for a restart again: {later:?}"
        );
    }

    /// A server without restart support answers `REST` with 502. The range is
    /// `NotSupported`, and the session keeps that answer: the next range past
    /// byte 0 is refused without another PASV, while byte 0, which needs no
    /// REST, still reads.
    #[tokio::test]
    async fn a_server_without_restart_is_asked_once() {
        let (config, log, server) = strict_server(Restart::Unsupported, 2).await;
        let passive = |log: &CommandLog| {
            log.lock()
                .unwrap()
                .iter()
                .filter(|line| matches!(line.as_str(), "PASV" | "EPSV"))
                .count()
        };
        let mut provider = FtpProvider::new(config);
        provider.connect().await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            let first = provider.read_range("/f.bin", 4, 6).await;
            assert!(
                matches!(first, Err(ProviderError::NotSupported(_))),
                "{first:?}"
            );
            let asked = passive(&log);
            let again = provider.read_range("/f.bin", 4, 6).await;
            assert!(
                matches!(again, Err(ProviderError::NotSupported(_))),
                "{again:?}"
            );
            assert_eq!(
                passive(&log),
                asked,
                "the refused offset was asked for again"
            );
            provider.read_range("/f.bin", 0, CONTENT.len() as u64).await
        })
        .await
        .expect("the range attempts must end");
        assert_eq!(result.unwrap(), CONTENT);
        let _ = provider.disconnect().await;
        server.await.unwrap();
        let commands = log.lock().unwrap();
        assert_eq!(
            commands
                .iter()
                .filter(|line| line.starts_with("REST "))
                .count(),
            1,
            "{commands:?}"
        );
    }
}

/// Whether a server's refusal of `RMD` names a directory that is not empty.
/// The words differ by server ("Directory not empty", "directory not
/// empty."); the bare "Remove directory operation failed." of vsftpd, and a
/// permission refusal, do not qualify.
pub(crate) fn reply_names_not_empty(reply: &str) -> bool {
    let lower = reply.to_ascii_lowercase();
    // Kept as text (#1506 row 164): FTP has no reply code finer than the 550 already checked; an empty-listing probe follows.
    lower.contains("not empty") || lower.contains("notempty")
}

#[cfg(test)]
mod tests {
    /// What each path names in a tab opened in a folder, which is what a sync
    /// history of this provider relies on.
    #[test]
    fn an_absolute_path_is_read_from_the_same_place_in_every_opened_folder() {
        let mut provider = FtpProvider::new(FtpConfig {
            host: "example.invalid".to_string(),
            port: 21,
            username: "u".to_string(),
            password: secrecy::SecretString::from("p".to_string()),
            tls_mode: FtpTlsMode::None,
            verify_cert: true,
            initial_path: None,
            trust_pasv_address: false,
        });
        provider.current_path = "/opened".to_string();
        crate::providers::path_resolution_guard::assert_opened_folder(
            crate::providers::ProviderType::Ftp,
            "/opened",
            |path| provider.absolute_remote_path(path),
        );
        crate::providers::path_resolution_guard::assert_opened_folder(
            crate::providers::ProviderType::Ftps,
            "/opened",
            |path| provider.absolute_remote_path(path),
        );
    }

    /// T8: an FTP refusal crosses the provider boundary as its status,
    /// typed, never as the server's text. A 425 whose text holds `HTTP 403`
    /// (an upload's data connection) stays a 425 at the IPC boundary:
    /// retryable, not a permission refusal; and the text is gone.
    #[test]
    fn an_ftp_refusal_crosses_the_boundary_as_its_status_not_its_text() {
        let reply = |status, body: &str| {
            FtpError::UnexpectedResponse(suppaftp::types::Response::new(
                status,
                body.as_bytes().to_vec(),
            ))
        };
        let refused = FtpProvider::map_store_error(
            "/up.bin",
            reply(
                Status::CannotOpenDataConnection,
                "425 Cannot open data connection: upstream said HTTP 403 Forbidden",
            ),
        );
        assert!(
            matches!(refused, ProviderError::FtpRefused { code: 425, .. }),
            "{refused:?}"
        );
        assert!(!refused.to_string().contains("403"), "{refused}");
        let rendered =
            crate::sync::ipc_error_render("upload_file", &crate::sync::IpcError::from(refused));
        assert!(rendered.contains("(FTP 425)"), "{rendered}");
        assert!(!rendered.contains("permission_denied"), "{rendered}");
        assert!(rendered.ends_with(":true]"), "retryable: {rendered}");
        // A command refusal too, and the stale-session check still knows 425.
        let command = FtpProvider::classify_command_refusal(
            "delete",
            "/a",
            reply(Status::CannotOpenDataConnection, "425 HTTP 403"),
        );
        assert!(matches!(
            command,
            ProviderError::FtpRefused { code: 425, .. }
        ));
        assert!(FtpProvider::is_stale_data_connection_error(&command));
    }

    /// U6: the reply that ends a transfer (upload, resumed upload, download:
    /// all read it through `transfer_verdict_error`) keeps its status typed.
    /// A `451` whose text says `HTTP 403` is a transient 451 at the IPC
    /// boundary, retryable and not a permission refusal, and the text is
    /// gone. It is no stale session either, so it is not sent again; an
    /// unexpected POSITIVE reply is (the session is out of step).
    #[test]
    fn a_final_transfer_reply_crosses_the_boundary_as_its_status_not_its_text() {
        let reply = |status, body: &str| {
            FtpError::UnexpectedResponse(suppaftp::types::Response::new(
                status,
                body.as_bytes().to_vec(),
            ))
        };
        let verdict = FtpProvider::transfer_verdict_error(reply(
            Status::from(451),
            "451 upstream said HTTP 403 Forbidden",
        ));
        assert!(
            matches!(verdict, ProviderError::FtpRefused { code: 451, .. }),
            "{verdict:?}"
        );
        assert!(!verdict.to_string().contains("403"), "{verdict}");
        assert!(!verdict.to_string().contains("upstream"), "{verdict}");
        let rendered =
            crate::sync::ipc_error_render("upload_file", &crate::sync::IpcError::from(verdict));
        assert!(rendered.contains("(FTP 451)"), "{rendered}");
        assert!(!rendered.contains("permission_denied"), "{rendered}");
        assert!(rendered.ends_with(":true]"), "retryable: {rendered}");
        let refused =
            FtpProvider::transfer_verdict_error(reply(Status::FileUnavailable, "550 HTTP 403"));
        assert!(!FtpProvider::is_stale_data_connection_error(&refused));
        assert!(!FtpProvider::is_desync_before_transfer_error(&refused));
        // A 226 read where a refusal was raised: out of step, so a read is
        // redialed; but it came after the bytes, so an upload is not sent
        // again.
        let out_of_step = FtpProvider::transfer_verdict_error(reply(
            Status::ClosingDataConnection,
            "226 Transfer complete",
        ));
        assert!(FtpProvider::is_stale_data_connection_error(&out_of_step));
        assert!(!FtpProvider::is_desync_before_transfer_error(&out_of_step));
    }

    /// U6, both FTP implementations: no reply text is formatted into an
    /// error. A reply's words are read only to decide (the decision lines
    /// below); an error says the status (`ftp_error_text`, `ftp_failure`,
    /// `FtpManager::safe_ftp_error`). Every other place that turns an error
    /// value into text is listed with the reason it holds no reply, so a new
    /// one fails here until it is shown not to.
    #[test]
    fn no_ftp_reply_text_is_formatted_into_an_error() {
        let mfmt = include_str!("ftp.rs")
            .split_once("async fn preserve_remote_mtime(")
            .unwrap()
            .1
            .split_once("pub async fn remote_checksum")
            .unwrap()
            .0;
        assert!(mfmt.contains("ftp_error_text(&e)"));
        // The source without its `#[cfg(test)] mod … { … }` blocks (rustfmt
        // closes a top-level module with a `}` alone on its line).
        fn production(source: &str) -> Vec<&str> {
            let mut kept = Vec::new();
            let mut lines = source.lines().peekable();
            while let Some(line) = lines.next() {
                if line == "#[cfg(test)]"
                    && lines
                        .peek()
                        .is_some_and(|next| next.contains("mod ") && next.ends_with('{'))
                {
                    for skipped in lines.by_ref() {
                        if skipped == "}" {
                            break;
                        }
                    }
                    continue;
                }
                kept.push(line);
            }
            kept
        }
        let to_text = regex::Regex::new(
            r"\b(e|err|error|other|response|reply)\.to_string\(\)|\{(e|err|error|other|response|reply)(:\?)?\}|,\s*(e|err|error|other|response|reply)\s*$|doing\([^)]*,\s*(e|err|error|other|response|reply)\)|format!\(.*,\s*(e|err|error|other|response|reply)\)",
        )
        .unwrap();
        let log = regex::Regex::new(r"tracing::|\b(warn|debug|info|error|trace)!\(").unwrap();
        let allowed: &[(&str, &str)] = &[
            // providers/ftp.rs
            (
                r#"ProviderError::ConnectionLost(format!("the server ended the session: {err}"))"#,
                "let_go_if_ended: err is a ProviderError, already made without the reply",
            ),
            (
                r#""changed directory, but the server did not report the folder entered: {e}""#,
                "folder_entered: callers pass ftp_error_text",
            ),
            (
                "Err(e) => Err(e.to_string()),",
                "return_to_the_recorded_folder: stream_mut's own ProviderError",
            ),
            (
                r#""{failure}; returning to the recorded folder failed too ({e}): the session's folder is unknown, so it was closed""#,
                "return_to_the_recorded_folder: e is ftp_error_text or our own words",
            ),
            (
                r#""TLS upgrade failed: {error}. The server did not accept explicit TLS, so the \"#,
                "callers pass ftp_error_text",
            ),
            (
                r#".map_err(|e| ProviderError::ConnectionFailed(format!("TLS setup failed: {e}")))"#,
                "a local rustls configuration error",
            ),
            (
                r#"other => ProviderError::TransferFailed(format!("{other}{AT_THE_END_OF_THE_TRANSFER}")),"#,
                "transfer_verdict_error: not a reply (that arm is above)",
            ),
            (
                "ProviderError::ConnectionFailed(e.to_string())",
                "the ConnectionError arm: a transport error",
            ),
            (
                ") && Self::reply_says_the_name_is_taken(&response.to_string())",
                "decision only",
            ),
            (
                r#"format!("{reply} (while {operation} {path})")"#,
                "doing: its callers are checked here",
            ),
            (
                "return ProviderError::ServerError(Self::doing(operation, target, err));",
                "classify_cwd_failure: let-else, not a reply",
            ),
            (
                "let reason = super::types::reason_without_the_echoed_path(&response.to_string(), target)",
                "denies_access: decision only",
            ),
            ("let text = response.to_string();", "decision only"),
            (
                "ProviderError::TransferFailed(Self::doing(operation, path, err))",
                "classify_data_failure: replies returned above",
            ),
            (
                "ProviderError::TransferFailed(Self::doing(operation, &at_offset, reply))",
                "reply is ftp_error_text",
            ),
            (
                r#"aeroftp-cli mkdir -p '{parent}' (the server refused the upload with: {err})""#,
                "a ProviderError already classified",
            ),
            (
                r#"confirmed ({e}): upload it again whole""#,
                "a ProviderError already classified by size_inner",
            ),
            (
                "other => other.to_string(),",
                "ftp_error_text: not a reply (that arm is above)",
            ),
            (
                "other => ProviderError::ServerError(other.to_string()),",
                "ftp_failure_during: not a reply (that arm is above)",
            ),
            (
                "if reply_names_not_empty(&reply.to_string()));",
                "decision only",
            ),
            ("pattern, e", "a glob pattern error"),
            (
                r#""reading a range of {path}: {err} after the range was read whole""#,
                "a log line",
            ),
            (
                r#"Err(ProviderError::TransferFailed(format!("{}: {}", what, e)))"#,
                "an io::Error of a write",
            ),
            (
                "Ok(Err(e)) => Err(ProviderError::TransferFailed(e.to_string())),",
                "an io::Error of a read",
            ),
            (
                "} else if super::types::is_session_closed_error_message(&e.to_string()) {",
                "an io::Error, decision only",
            ),
            (
                r#"ProviderError::ConnectionLost(format!("Range read error: {e}"))"#,
                "an io::Error",
            ),
            (
                r#"ProviderError::TransferFailed(format!("Range read error: {e}"))"#,
                "an io::Error",
            ),
            // ftp.rs
            (
                ".map_err(|e| FtpManagerError::OperationFailed(e.to_string()))?;",
                "an io::Error of a read",
            ),
            (
                r#".map_err(|e| FtpManagerError::OperationFailed(format!("Write error: {}", e)))?;"#,
                "an io::Error of a write",
            ),
        ];
        let mut seen = std::collections::HashSet::new();
        let mut unexplained = Vec::new();
        for (file, source) in [
            ("providers/ftp.rs", include_str!("ftp.rs")),
            ("ftp.rs", include_str!("../ftp.rs")),
        ] {
            for line in production(source) {
                let line = line.trim();
                if line.starts_with("//") || !to_text.is_match(line) || log.is_match(line) {
                    continue;
                }
                match allowed.iter().find(|(text, _)| *text == line) {
                    Some((text, _)) => {
                        seen.insert(*text);
                    }
                    None => unexplained.push(format!("{file}: {line}")),
                }
            }
        }
        assert!(unexplained.is_empty(), "{unexplained:#?}");
        let stale: Vec<_> = allowed
            .iter()
            .filter(|(text, _)| !seen.contains(text))
            .collect();
        assert!(
            stale.is_empty(),
            "allowed lines no longer present: {stale:#?}"
        );
    }

    use super::*;

    /// A relative `CWD` the server honours, then a `PWD` it refuses: the
    /// session goes back to the folder it recorded, so the server's folder
    /// and the recorded one are the same, and a listing of `.` afterwards
    /// lists the recorded folder. The same for a `CDUP`. When the way back
    /// is refused too, no folder is known and the session is closed: the
    /// next operation, a transfer included, finds it not connected, the
    /// reconnect that follows replays only a request that names its own
    /// folder, and a `cd` to an absolute folder opens a new session there.
    #[tokio::test]
    async fn a_change_the_server_did_not_report_returns_to_the_recorded_folder() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let server_log = log.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let server_log = server_log.clone();
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut lines = BufReader::new(read).lines();
                    write.write_all(b"220 ready\r\n").await.unwrap();
                    let mut cwd = "/home/u".to_string();
                    let mut refuse_next_pwd = false;
                    let mut refuse_the_way_back = false;
                    while let Ok(Some(line)) = lines.next_line().await {
                        let mut parts = line.splitn(2, ' ');
                        let cmd = parts.next().unwrap_or("").to_uppercase();
                        let arg = parts.next().unwrap_or("").to_string();
                        server_log.lock().unwrap().push(line.clone());
                        let reply = match cmd.as_str() {
                            "USER" => "331 password please\r\n".to_string(),
                            "PASS" => "230 logged in\r\n".to_string(),
                            "CWD"
                                if arg.starts_with('/')
                                    && std::mem::take(&mut refuse_the_way_back) =>
                            {
                                "550 folder not available\r\n".to_string()
                            }
                            "CWD" => {
                                cwd = if arg.starts_with('/') {
                                    arg
                                } else {
                                    refuse_next_pwd = true;
                                    refuse_the_way_back = arg == "gone";
                                    format!("{cwd}/{arg}")
                                };
                                "250 directory changed\r\n".to_string()
                            }
                            "CDUP" => {
                                refuse_next_pwd = true;
                                cwd = "/home".to_string();
                                "250 directory changed\r\n".to_string()
                            }
                            "PWD" if std::mem::take(&mut refuse_next_pwd) => {
                                "550 PWD not available\r\n".to_string()
                            }
                            "PWD" => format!("257 \"{cwd}\" is current\r\n"),
                            _ => "200 ok\r\n".to_string(),
                        };
                        if write.write_all(reply.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        let mut provider = FtpProvider::new(FtpConfig {
            host: "127.0.0.1".to_string(),
            port,
            username: "u".to_string(),
            password: "p".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: false,
            initial_path: None,
            trust_pasv_address: false,
        });
        provider.connect().await.unwrap();
        assert_eq!(provider.pwd().await.unwrap(), "/home/u");

        let refused = provider.cd("docs").await.unwrap_err();
        assert!(refused.to_string().contains("did not report"), "{refused}");
        assert!(
            log.lock().unwrap().iter().any(|l| l == "CWD /home/u"),
            "{:?}",
            log.lock().unwrap()
        );
        assert_eq!(provider.current_path, "/home/u", "the recorded folder");
        assert_eq!(
            provider.pwd().await.unwrap(),
            "/home/u",
            "the server's folder"
        );

        let refused = provider.cd_up().await.unwrap_err();
        assert!(refused.to_string().contains("did not report"), "{refused}");
        assert_eq!(provider.current_path, "/home/u", "the recorded folder");
        assert_eq!(
            provider.pwd().await.unwrap(),
            "/home/u",
            "the server's folder"
        );

        let lost = provider.cd("gone").await.unwrap_err();
        assert!(lost.to_string().contains("folder is unknown"), "{lost}");
        assert!(!provider.is_connected(), "the session was kept");
        let commands = log.lock().unwrap().len();
        assert!(
            matches!(provider.list(".").await, Err(ProviderError::NotConnected)),
            "a listing ran on the session"
        );
        assert!(
            matches!(
                provider.download_to_bytes("/home/u/a.txt").await,
                Err(ProviderError::NotConnected)
            ),
            "a transfer dialled the folder that could not be entered"
        );
        // `try_silent_reconnect` reads the folder to return to with `pwd`,
        // and closes a session that reports none.
        let restored = provider.pwd().await.is_ok();
        assert!(!restored, "a folder was reported for the closed session");
        assert_eq!(
            log.lock().unwrap().len(),
            commands,
            "a command reached the server after the session was closed"
        );
        provider.cd("/home").await.expect("the way out");
        assert!(provider.is_connected());
        assert_eq!(provider.current_path, "/home");
    }

    /// After a `CWD` or `CDUP` the session records the folder the server
    /// reports; with no report, only an absolute request names it.
    #[test]
    fn a_folder_change_records_only_a_folder_it_knows() {
        let silent = || Err::<String, _>("PWD refused");
        assert_eq!(
            folder_entered(Ok::<_, &str>("/home/a\\b".into()), Some("b")).unwrap(),
            "/home/a\\b"
        );
        assert_eq!(
            folder_entered(silent(), Some("/home/u/docs")).unwrap(),
            "/home/u/docs"
        );
        assert!(folder_entered(silent(), Some("docs")).is_err());
        assert!(folder_entered(silent(), None).is_err());
    }

    /// A POSIX PWD keeps its `\` as a name character; a Windows-style one
    /// reads its backslashes as separators.
    #[test]
    fn a_pwd_reply_is_kept_as_the_server_spells_a_posix_path() {
        assert_eq!(server_path("/home/a\\b".into()), "/home/a\\b");
        assert_eq!(server_path("/".into()), "/");
        assert_eq!(server_path("C:\\Users\\u".into()), "C:/Users/u");
        assert_eq!(server_path("\\dir\\sub".into()), "/dir/sub");
    }

    /// One refusal text for both modes that ask for explicit TLS (CodeRabbit
    /// on #1524): it names what the code guarantees and how to choose plain FTP.
    #[test]
    fn a_refused_tls_upgrade_reads_the_same_in_every_mode() {
        let ProviderError::ConnectionFailed(message) = tls_upgrade_refused("handshake") else {
            panic!("not a connection failure");
        };
        assert!(message.contains("stopped before login"), "{message}");
        assert!(message.contains("--tls none"), "{message}");
    }

    /// A window worker dials its own connection and starts where the login
    /// leaves it, not where this session has since moved. A relative path
    /// would name one file for the readings that decide, and another for the
    /// windows that download, and both could have the planned size.
    #[test]
    fn a_relative_path_is_resolved_against_this_session_before_the_windows_run() {
        let mut provider = FtpProvider::new(FtpConfig {
            host: "example.invalid".to_string(),
            port: 21,
            username: "u".to_string(),
            password: secrecy::SecretString::from("p".to_string()),
            tls_mode: FtpTlsMode::None,
            verify_cert: true,
            initial_path: None,
            trust_pasv_address: false,
        });
        provider.current_path = "/srv/backups".to_string();
        assert_eq!(
            provider.absolute_remote_path("dump.tar"),
            "/srv/backups/dump.tar"
        );
        assert_eq!(
            provider.absolute_remote_path("./dump.tar"),
            "/srv/backups/dump.tar"
        );
        assert_eq!(
            provider.absolute_remote_path("/elsewhere/dump.tar"),
            "/elsewhere/dump.tar",
            "an absolute path is already unambiguous"
        );
        provider.current_path = "/".to_string();
        assert_eq!(provider.absolute_remote_path("dump.tar"), "/dump.tar");
    }

    /// A permanent refusal that is not about the path must not be reported as
    /// one. The condition used to be any 5xx, so "530 Not logged in" reached the
    /// user as an invalid path and sent them to check a name when the problem
    /// was the session.
    ///
    /// 530 rather than the 502 that a review example named, and the difference
    /// was measured rather than assumed: 502 arrives from a command the server
    /// does not implement, and every caller of `checksum` discards its error, so
    /// a test built on that case would never defend anything. 530 arrives on the
    /// reading and writing paths, whose errors do reach the user.
    #[test]
    fn a_non_path_5xx_is_not_reported_as_a_bad_path() {
        for (code, body) in [
            (530u32, "Not logged in"),
            (502, "Command not implemented"),
            (552, "Exceeded storage allocation"),
        ] {
            let err = FtpProvider::classify_data_failure(
                "reading",
                "/srv/data/report.csv",
                cwd_reply(code, body),
            );
            // Asserted as "must still be this" rather than "must not be that".
            // A negative assertion is weak in proportion to how many variants
            // exist and gets weaker each time someone adds one, silently and
            // without touching the test; it is also blind to the case a reviewer
            // would most want flagged, a change that reclassifies the failure
            // into a third thing nobody considered.
            // T8: the refusal keeps its status, typed, and what we were
            // doing; the server's text is gone.
            assert!(
                matches!(err, ProviderError::FtpRefused { code: c, .. } if u32::from(c) == code),
                "{code} {body} must be its typed status: {err:?}"
            );
            let rendered = err.to_string();
            assert!(
                rendered.contains("/srv/data/report.csv") && !rendered.contains(body),
                "{rendered}"
            );
        }

        // The two that ARE about the name keep their classification.
        for (code, body) in [
            (550u32, "Permission denied"),
            (553, "File name not allowed"),
        ] {
            let err = FtpProvider::classify_data_failure(
                "reading",
                "/srv/data/report.csv",
                cwd_reply(code, body),
            );
            assert!(
                matches!(err, ProviderError::InvalidPath(_)),
                "{code} {body} is about the name: {err:?}"
            );
        }
    }

    fn cwd_reply(code: u32, body: &str) -> FtpError {
        FtpError::UnexpectedResponse(suppaftp::types::Response::new(
            suppaftp::Status::from(code),
            body.as_bytes().to_vec(),
        ))
    }

    /// DEFECT: a connection dropped while the start folder was being opened was
    /// told as "Invalid path", so the app said the folder does not exist.
    /// PATH: the connect's `CWD` to `initial_path`, through its own error map.
    /// RED WITHOUT THE FIX: both "not about the folder" rows are `InvalidPath`.
    /// ENVIRONMENT: none, no socket.
    #[test]
    fn a_denied_start_folder_is_not_told_as_missing() {
        let refused = |err: &FtpError| FtpProvider::start_folder_refusal("/gone", err);
        for body in [
            "No such file or directory",
            "Failed to change directory.",
            "Permission denied",
        ] {
            let err = refused(&cwd_reply(550, body));
            assert!(
                matches!(&err, ProviderError::InvalidPath(m)
                    if m.contains("the start folder '/gone' could not be opened") == (body != "Permission denied")),
                "550 {body}: {err:?}"
            );
        }
        let dropped = refused(&FtpError::ConnectionError(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "connection reset by peer",
        )));
        assert!(
            !matches!(
                dropped,
                ProviderError::InvalidPath(_) | ProviderError::NotFound(_)
            ),
            "dropped: {dropped:?}"
        );
        let closing = refused(&cwd_reply(421, "Service not available"));
        assert!(
            !matches!(
                closing,
                ProviderError::InvalidPath(_) | ProviderError::NotFound(_)
            ),
            "421: {closing:?}"
        );
    }

    /// The retry contract of a refused CWD, one row per status.
    ///
    /// This table exists because the same line was wrong twice in opposite
    /// directions and nothing failed either time: the classification lived
    /// inside an `async fn` that needs a live socket, so no unit test could
    /// reach it and the live tests only ever exercised 550. A rule no test can
    /// see is a rule that gets rewritten by whoever touches it next.
    ///
    /// The two 4yz rows are the ones that were being answered `InvalidPath`,
    /// exit 5, permanent: a server closing an idle control connection (421) or
    /// briefly refusing an action (450) would have been reported as a path that
    /// does not work, and never retried.
    #[test]
    fn a_refused_cwd_is_only_permanent_when_the_status_says_so() {
        let cases: &[(u32, &str, &str)] = &[
            // 550, and the text names a missing path: the one case that is
            // genuinely about a path that is not there.
            (550, "550 /nope: No such file or directory", "NotFound"),
            // 550 without that vocabulary: permanent, but we do not get to say
            // it is missing. A directory you may not enter reaches here.
            (550, "550 Permission denied", "InvalidPath"),
            (550, "550 Failed to change directory.", "InvalidPath"),
            // Transient. The server is telling us to come back, and a
            // permanent answer here silences the retry that would succeed.
            (
                421,
                "421 Service not available, closing control connection",
                "FtpRefused",
            ),
            (450, "450 Requested file action not taken", "FtpRefused"),
            // Permanent, but about the session and not the path. Its typed
            // status (T8), never a statement about the path.
            (530, "530 Not logged in", "FtpRefused"),
            (500, "500 Unknown command", "FtpRefused"),
        ];
        for (code, body, expected) in cases {
            let got =
                FtpProvider::classify_cwd_failure("entering", "/target", &cwd_reply(*code, body));
            let actual = match got {
                ProviderError::NotFound(_) => "NotFound",
                ProviderError::InvalidPath(_) => "InvalidPath",
                ProviderError::FtpRefused { .. } => "FtpRefused",
                ref other => panic!("{code}: unexpected variant {other:?}"),
            };
            assert_eq!(
                actual, *expected,
                "CWD {code} ({body:?}) classified as {actual}, expected {expected}"
            );
            // Whatever the verdict, the status and the target survive it, and
            // the server's text does not (T8): it can hold anything, and the
            // classifier must never read a status out of it.
            let rendered = got.to_string();
            assert!(
                rendered.contains(&code.to_string()) && rendered.contains("/target"),
                "CWD {code}: the status or the target was dropped from {rendered:?}"
            );
            let words = body.split_once(' ').map_or(*body, |(_, words)| words);
            assert!(
                !rendered.contains(words),
                "CWD {code}: the reply's text is in {rendered:?}"
            );
        }
    }

    /// A failure that is not a reply at all keeps the transport error.
    /// The path the server quotes back must not be read as the reason.
    ///
    /// End to end through the real classifier, with the path that triggers it:
    /// a permission refusal on `/public_html/404.html` is permanent and is NOT
    /// a missing file. Reporting it as missing sends the user to recreate a
    /// file that is already there instead of to fix the permissions, which is
    /// the whole thesis of this branch stated backwards.
    #[test]
    fn a_path_quoted_back_by_the_server_is_not_the_reason() {
        let target = "/public_html/404.html";
        let got = FtpProvider::classify_cwd_failure(
            "entering",
            target,
            &cwd_reply(550, "550 /public_html/404.html: Permission denied"),
        );
        assert!(
            matches!(got, ProviderError::InvalidPath(_)),
            "the digits in the path made a refusal into a missing file: {got:?}"
        );
        // And the reply still reaches the reader whole, path included.
        assert!(got.to_string().contains("/public_html/404.html"));

        // The case the token boundary CANNOT reach, and the only reason the
        // path removal exists as a separate defence: the needle words are
        // ordinary directory names. `/var/www/not found/report.pdf` carries
        // "not found" as a whole phrase, and no boundary rule can tell that
        // occurrence from the server saying it. Only knowing which path we
        // sent does.
        let worded = FtpProvider::classify_cwd_failure(
            "entering",
            "/var/www/not found/report.pdf",
            &cwd_reply(550, "550 /var/www/not found/report.pdf: Permission denied"),
        );
        assert!(
            matches!(worded, ProviderError::InvalidPath(_)),
            "a folder called \"not found\" made a refusal into a missing file: {worded:?}"
        );

        // A file named exactly after the code, where the boundary rule is what
        // fails: the token IS "404".
        let named = FtpProvider::classify_cwd_failure(
            "entering",
            "404",
            &cwd_reply(550, "550 404: Permission denied"),
        );
        assert!(
            matches!(named, ProviderError::InvalidPath(_)),
            "a file named 404 made a refusal into a missing file: {named:?}"
        );

        // The same shape when the reply really is about a missing path.
        let missing = FtpProvider::classify_cwd_failure(
            "entering",
            target,
            &cwd_reply(550, "550 /public_html/404.html: No such file or directory"),
        );
        assert!(
            matches!(missing, ProviderError::NotFound(_)),
            "the removal took the reason with it: {missing:?}"
        );
    }

    #[test]
    fn a_cwd_that_never_got_a_reply_is_not_a_path_verdict() {
        let err = FtpError::ConnectionError(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "timed out",
        ));
        let got = FtpProvider::classify_cwd_failure("entering", "/target", &err);
        assert!(
            matches!(got, ProviderError::ServerError(_)),
            "a transport failure became {got:?}, which claims something about the path"
        );
    }

    /// The TLS connector must build without a process-level rustls
    /// `CryptoProvider` installed. `aws-lc-rs` and `ring` are both in the
    /// dependency tree, so the implicit `builder_with_protocol_versions()`
    /// panics here, which strands every FTPS connect: the `provider_connect`
    /// IPC call never answers, the spinner never stops, and Cancel is dead
    /// because the panic already de-registered the connect token.
    #[test]
    fn tls_connector_builds_without_a_process_default_crypto_provider() {
        for verify_cert in [true, false] {
            let provider = FtpProvider::new(FtpConfig {
                host: "example.invalid".to_string(),
                port: 21,
                username: "user".to_string(),
                password: "pass".to_string().into(),
                tls_mode: FtpTlsMode::Explicit,
                verify_cert,
                initial_path: None,
                trust_pasv_address: false,
            });
            assert!(
                provider.make_tls_connector().is_ok(),
                "make_tls_connector must not panic or fail (verify_cert={verify_cert})"
            );
        }
    }

    #[test]
    fn stale_control_connection_error_is_detected_for_reconnect() {
        // The reused-session desync (suppaftp parse failure) and dropped
        // control connections must trigger the reconnect-and-retry path.
        let stale = [
            "Response contains an invalid syntax",
            "Invalid response: bad",
            "an invalid response",
            "connection reset by peer",
            "broken pipe",
            "425 Can't open data connection",
            "data connection is already open",
        ];
        for msg in stale {
            assert!(
                FtpProvider::is_stale_data_connection_error(&ProviderError::ServerError(
                    msg.to_string()
                )),
                "expected '{}' to be recoverable",
                msg
            );
        }
        // A server's own 5xx (not a parser desync) must NOT trigger a reconnect.
        for msg in [
            "550 No such file or directory",
            "501 Syntax error in parameters",
        ] {
            assert!(
                !FtpProvider::is_stale_data_connection_error(&ProviderError::ServerError(
                    msg.to_string()
                )),
                "expected '{}' to be non-recoverable",
                msg
            );
        }
    }

    /// A STOR into a directory that is not there is permanent, and used to be
    /// reported as a generic transfer failure: a retryable one. It was tried
    /// three times, every time, and the message said nothing about which
    /// segment was missing.
    #[test]
    fn a_store_into_a_missing_directory_is_not_found_not_a_transfer_failure() {
        use suppaftp::types::Response;
        let missing = FtpProvider::map_store_error(
            "/srv/out/report.txt",
            FtpError::UnexpectedResponse(Response::new(
                Status::BadFilename,
                b"Can't open that file: No such file or directory".to_vec(),
            )),
        );
        assert!(
            matches!(missing, ProviderError::NotFound(_)),
            "553 with 'no such file' is a missing path: {missing:?}"
        );

        let denied = FtpProvider::map_store_error(
            "/srv/out/report.txt",
            FtpError::UnexpectedResponse(Response::new(
                Status::FileUnavailable,
                b"Permission denied".to_vec(),
            )),
        );
        // The property this row exists for, unchanged: a refusal that says
        // nothing about a missing path must not be reported as one.
        assert!(
            !matches!(denied, ProviderError::NotFound(_)),
            "a refusal that is not about a missing path must not become NotFound: {denied:?}"
        );
        // The variant DID change, from `TransferFailed` to `InvalidPath`, and
        // this row is updated deliberately rather than relaxed. It used to pin
        // the variant while its own message named the property, which is a
        // narrower claim than intended: a 550 is permanent under RFC 959, so
        // `TransferFailed` (exit 4, retryable) had it tried three times for
        // nothing. Asserting the exit-code family rather than the variant is
        // what the row was always about.
        assert!(
            matches!(denied, ProviderError::InvalidPath(_)),
            "a permanent 5yz refusal must be non-retryable, not a retryable transfer failure: {denied:?}"
        );

        // A transport failure is not a classification question at all: no
        // status code, so nothing to call permanent, and it stays retryable.
        let broken = FtpProvider::map_store_error("/srv/out/report.txt", FtpError::BadResponse);
        assert!(matches!(broken, ProviderError::TransferFailed(_)));

        // Whatever the verdict, the message says what we were doing and to
        // what. All three of these used to render as the server's reply alone,
        // so the user was told a STOR had failed without being told which file.
        for e in [&missing, &denied, &broken] {
            let rendered = e.to_string();
            assert!(
                rendered.contains("uploading") && rendered.contains("/srv/out/report.txt"),
                "the operation or the path is missing from {rendered:?}"
            );
        }
    }

    /// Every classified FTP failure names the operation and the path.
    ///
    /// The two axes are not equally knowable and the distinction is the whole
    /// rule. The operation and the path are OURS: we always know which call we
    /// made and against what, so omitting them is our defect. The cause is the
    /// server's, and it often will not say: `550 Failed to change directory.`
    /// does not tell a missing directory from one we may not enter, and
    /// inventing the difference sends the user to fix the wrong thing.
    ///
    /// So this asserts the half we always owe, and deliberately asserts nothing
    /// about the cause. It is a table over the classifiers rather than an
    /// assertion inside each test because the shape has to hold for all of
    /// them: it was already true in some messages and quietly absent in others.
    #[test]
    fn a_classified_failure_says_what_we_were_doing_and_to_what() {
        let path = "/srv/data/quarterly";
        let cases: Vec<(&str, ProviderError)> = vec![
            (
                "entering",
                FtpProvider::classify_cwd_failure(
                    "entering",
                    path,
                    &cwd_reply(550, "550 Permission denied"),
                ),
            ),
            (
                "entering",
                FtpProvider::classify_cwd_failure(
                    "entering",
                    path,
                    &cwd_reply(421, "421 Service not available"),
                ),
            ),
            (
                "entering",
                FtpProvider::classify_cwd_failure(
                    "entering",
                    path,
                    &cwd_reply(550, "550 /x: No such file or directory"),
                ),
            ),
            // Reachable only since `restore_cwd` started sharing the
            // classifier. As its own private string it named the operation and
            // the path correctly and no test could confirm it, which is how it
            // kept the wrong word order for as long as it did.
            (
                "restoring the working directory to",
                FtpProvider::classify_cwd_failure(
                    "restoring the working directory to",
                    path,
                    &cwd_reply(550, "550 Failed to change directory."),
                ),
            ),
            (
                "uploading",
                FtpProvider::map_store_error(path, FtpError::BadResponse),
            ),
            (
                "uploading",
                FtpProvider::map_store_error(
                    path,
                    cwd_reply(553, "553 Can't open that file: No such file or directory"),
                ),
            ),
        ];
        for (operation, error) in cases {
            let rendered = error.to_string();
            assert!(
                rendered.contains(operation),
                "no operation in {rendered:?}: the user is told a call failed, not which one"
            );
            assert!(
                rendered.contains(path),
                "no path in {rendered:?}: the user is told what failed, not what it was about"
            );
        }
    }

    // ── Characterisation battery for the listing parser ────────────────────
    //
    // These exist to prove that moving the parser into a shared module changes
    // NOTHING. They pin today's behaviour, defects included: where the parser
    // is wrong the baseline records the wrong answer, marked DEFECT. Changing
    // an expectation here to make it look right would destroy the only
    // evidence that the move preserved behaviour. Fixes belong to a later
    // change, which will edit this baseline deliberately and say why.

    /// MLSD dates are UTC to the second; a session that lists with LIST
    /// (no MLSD, or MLSD that broke) reads server-local dates with no zone.
    /// The sync reads the answer per session: compared within 2 s, or by
    /// size only with the FTP reason stated.
    #[test]
    fn mtime_precision_follows_the_listing_the_session_reads() {
        use crate::sync_core::mtime::{ModifyWindow, SizeOnlyReason};
        let mut provider = charac_provider();
        provider.mlsd_supported = false;
        assert_eq!(provider.mtime_precision(), None);
        assert_eq!(
            ModifyWindow::against_provider(None, &provider),
            ModifyWindow::SizeOnly {
                reason: SizeOnlyReason::FtpListDates
            }
        );
        provider.mlsd_supported = true;
        assert_eq!(
            provider.mtime_precision(),
            Some(std::time::Duration::from_secs(1))
        );
        assert_eq!(
            ModifyWindow::against_provider(None, &provider),
            ModifyWindow::Seconds { secs: 2 }
        );
    }

    fn charac_provider() -> FtpProvider {
        FtpProvider::new(FtpConfig {
            host: "test".to_string(),
            port: 21,
            username: "user".to_string(),
            password: "pass".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: true,
            initial_path: None,
            trust_pasv_address: false,
        })
    }

    const CHARAC_LIST_ROWS: &[(&str, &str)] = &[
        (
            "drwxr-xr-x    2 user     group        4096 Jan 20 10:00 projects",
            "/",
        ),
        (
            "-rw-r--r--    1 user     group         123 Jan 20 10:00 notes.txt",
            "/",
        ),
        (
            "-rw-r--r--    1 user     group         123 Jan 20 10:00 my report.txt",
            "/",
        ),
        // Runs of spaces inside a name, Unix and DOS.
        (
            "-rw-r--r--    1 user     group         123 Jan 20 10:00 a  b.txt",
            "/",
        ),
        ("01-23-24  10:30AM  12345  my  file.txt", "/"),
        ("01-23-24  10:30AM  ????  odd.txt", "/"),
        (
            "lrwxrwxrwx    1 user     group           7 Jan 20 10:00 link -> target",
            "/",
        ),
        (
            "lrwxrwxrwx    1 user     group           7 Jan 20 10:00 dangling",
            "/",
        ),
        // DEFECT: an unparseable size becomes 0, indistinguishable from empty.
        (
            "-rw-r--r--    1 user     group        ???? Jan 20 10:00 odd.txt",
            "/",
        ),
        // DEFECT: fewer than nine tokens is dropped in silence.
        ("-rw-r--r-- 1 user group 123 Jan 20 10:00", "/"),
        (
            "drwxr-xr-x    2 user     group        4096 Jan 20 10:00 .",
            "/",
        ),
        (
            "drwxr-xr-x    2 user     group        4096 Jan 20 10:00 ..",
            "/",
        ),
        (
            "-rw-r--r--    1 user     group         123 Jan 20 10:00 f.txt",
            "/scope",
        ),
        (
            "-rw-r--r--    1 user     group         123 Jan 20 10:00 f.txt",
            "/scope/",
        ),
        ("", "/"),
        ("total 12", "/"),
        ("01-23-24  10:30AM       <DIR>          folder", "/"),
        ("01-23-24  10:30AM           12345      file.txt", "/"),
        ("01-23-2024  10:30AM         12345      file.txt", "/"),
        ("01-23-24  10:30AM           12345      my file.txt", "/"),
        // DEFECT: a DOS row with a long enough name reaches nine tokens and is
        // taken by the Unix parser first, because the dispatch tries Unix and
        // only falls back when it fails.
        ("01-23-24 10:30AM 12345 a b c d e f", "/"),
        ("not-a-date 10:30AM <DIR> folder", "/"),
        // The DOS parser's guard: a Unix row with numeric owner/group must not
        // be resurrected as a DOS file.
        ("drwxr-xr-x 2 1001 1001 4096 Jul 21 09:41 .", "/"),
    ];

    const CHARAC_MLSD_ROWS: &[(&str, &str)] = &[
        ("type=dir;modify=20260120100000; projects", "/home"),
        (
            "type=file;size=123;modify=20260120100000; notes.txt",
            "/home",
        ),
        (
            "type=file;size=123;modify=20260120100000; my report.txt",
            "/home",
        ),
        (
            "type=file;size=????;modify=20260120100000; odd.txt",
            "/home",
        ),
        ("type=cdir;modify=20260101000000; .", "/"),
        ("type=pdir;modify=20260101000000; ..", "/"),
        ("type=file;size=1; /absolute/path/name.txt", "/"),
        ("no-facts-here", "/"),
    ];

    fn charac_table() -> String {
        let p = charac_provider();
        // The present a year-less Unix date is read against, fixed so the
        // baseline does not age.
        let charac_now =
            chrono::NaiveDateTime::parse_from_str("2026-09-25 12:00", "%Y-%m-%d %H:%M").unwrap();
        let mut out = String::new();
        for (line, base) in CHARAC_LIST_ROWS {
            let rendered = match super::super::ftp_listing::parse_listing_at(line, base, charac_now) {
                None => "<none>".to_string(),
                Some(e) => format!(
                    "name={:?} path={:?} dir={} size={} sym={} link={:?} perms={:?} owner={:?} group={:?} mod={:?}",
                    e.name, e.path, e.is_dir, e.size, e.is_symlink, e.link_target,
                    e.permissions, e.owner, e.group, e.modified
                ),
            };
            out.push_str(&format!("LIST {line:?} @ {base:?}\n  {rendered}\n"));
        }
        for (line, base) in CHARAC_MLSD_ROWS {
            let rendered = match p.parse_mlsd_entry(line, base) {
                None => "<none>".to_string(),
                Some(e) => format!(
                    "name={:?} path={:?} dir={} size={} mod={:?}",
                    e.name, e.path, e.is_dir, e.size, e.modified
                ),
            };
            out.push_str(&format!("MLSD {line:?} @ {base:?}\n  {rendered}\n"));
        }
        out
    }

    #[test]
    fn charac_listing_parser_behaviour_is_unchanged() {
        let actual = charac_table();
        assert_eq!(
            actual.trim(),
            CHARAC_BASELINE.trim(),
            "\nthe listing parser changed behaviour\n--- ACTUAL ---\n{actual}\n--- EXPECTED ---\n{}\n",
            CHARAC_BASELINE
        );
    }

    const CHARAC_BASELINE: &str = r#"LIST "drwxr-xr-x    2 user     group        4096 Jan 20 10:00 projects" @ "/"
  name="projects" path="/projects" dir=true size=4096 sym=false link=None perms=Some("drwxr-xr-x") owner=Some("user") group=Some("group") mod=Some("2026-01-20 10:00")
LIST "-rw-r--r--    1 user     group         123 Jan 20 10:00 notes.txt" @ "/"
  name="notes.txt" path="/notes.txt" dir=false size=123 sym=false link=None perms=Some("-rw-r--r--") owner=Some("user") group=Some("group") mod=Some("2026-01-20 10:00")
LIST "-rw-r--r--    1 user     group         123 Jan 20 10:00 my report.txt" @ "/"
  name="my report.txt" path="/my report.txt" dir=false size=123 sym=false link=None perms=Some("-rw-r--r--") owner=Some("user") group=Some("group") mod=Some("2026-01-20 10:00")
LIST "-rw-r--r--    1 user     group         123 Jan 20 10:00 a  b.txt" @ "/"
  name="a  b.txt" path="/a  b.txt" dir=false size=123 sym=false link=None perms=Some("-rw-r--r--") owner=Some("user") group=Some("group") mod=Some("2026-01-20 10:00")
LIST "01-23-24  10:30AM  12345  my  file.txt" @ "/"
  name="my  file.txt" path="/my  file.txt" dir=false size=12345 sym=false link=None perms=None owner=None group=None mod=Some("2024-01-23 10:30")
LIST "01-23-24  10:30AM  ????  odd.txt" @ "/"
  name="odd.txt" path="/odd.txt" dir=false size=0 sym=false link=None perms=None owner=None group=None mod=Some("2024-01-23 10:30")
LIST "lrwxrwxrwx    1 user     group           7 Jan 20 10:00 link -> target" @ "/"
  name="link" path="/link" dir=false size=7 sym=true link=Some("target") perms=Some("lrwxrwxrwx") owner=Some("user") group=Some("group") mod=Some("2026-01-20 10:00")
LIST "lrwxrwxrwx    1 user     group           7 Jan 20 10:00 dangling" @ "/"
  name="dangling" path="/dangling" dir=false size=7 sym=true link=None perms=Some("lrwxrwxrwx") owner=Some("user") group=Some("group") mod=Some("2026-01-20 10:00")
LIST "-rw-r--r--    1 user     group        ???? Jan 20 10:00 odd.txt" @ "/"
  name="odd.txt" path="/odd.txt" dir=false size=0 sym=false link=None perms=Some("-rw-r--r--") owner=Some("user") group=Some("group") mod=Some("2026-01-20 10:00")
LIST "-rw-r--r-- 1 user group 123 Jan 20 10:00" @ "/"
  <none>
LIST "drwxr-xr-x    2 user     group        4096 Jan 20 10:00 ." @ "/"
  <none>
LIST "drwxr-xr-x    2 user     group        4096 Jan 20 10:00 .." @ "/"
  <none>
LIST "-rw-r--r--    1 user     group         123 Jan 20 10:00 f.txt" @ "/scope"
  name="f.txt" path="/scope/f.txt" dir=false size=123 sym=false link=None perms=Some("-rw-r--r--") owner=Some("user") group=Some("group") mod=Some("2026-01-20 10:00")
LIST "-rw-r--r--    1 user     group         123 Jan 20 10:00 f.txt" @ "/scope/"
  name="f.txt" path="/scope/f.txt" dir=false size=123 sym=false link=None perms=Some("-rw-r--r--") owner=Some("user") group=Some("group") mod=Some("2026-01-20 10:00")
LIST "" @ "/"
  <none>
LIST "total 12" @ "/"
  <none>
LIST "01-23-24  10:30AM       <DIR>          folder" @ "/"
  name="folder" path="/folder" dir=true size=0 sym=false link=None perms=None owner=None group=None mod=Some("2024-01-23 10:30")
LIST "01-23-24  10:30AM           12345      file.txt" @ "/"
  name="file.txt" path="/file.txt" dir=false size=12345 sym=false link=None perms=None owner=None group=None mod=Some("2024-01-23 10:30")
LIST "01-23-2024  10:30AM         12345      file.txt" @ "/"
  name="file.txt" path="/file.txt" dir=false size=12345 sym=false link=None perms=None owner=None group=None mod=Some("2024-01-23 10:30")
LIST "01-23-24  10:30AM           12345      my file.txt" @ "/"
  name="my file.txt" path="/my file.txt" dir=false size=12345 sym=false link=None perms=None owner=None group=None mod=Some("2024-01-23 10:30")
LIST "01-23-24 10:30AM 12345 a b c d e f" @ "/"
  name="a b c d e f" path="/a b c d e f" dir=false size=12345 sym=false link=None perms=None owner=None group=None mod=Some("2024-01-23 10:30")
LIST "not-a-date 10:30AM <DIR> folder" @ "/"
  <none>
LIST "drwxr-xr-x 2 1001 1001 4096 Jul 21 09:41 ." @ "/"
  <none>
MLSD "type=dir;modify=20260120100000; projects" @ "/home"
  name="projects" path="/home/projects" dir=true size=0 mod=Some("2026-01-20 10:00:00Z")
MLSD "type=file;size=123;modify=20260120100000; notes.txt" @ "/home"
  name="notes.txt" path="/home/notes.txt" dir=false size=123 mod=Some("2026-01-20 10:00:00Z")
MLSD "type=file;size=123;modify=20260120100000; my report.txt" @ "/home"
  name="my report.txt" path="/home/my report.txt" dir=false size=123 mod=Some("2026-01-20 10:00:00Z")
MLSD "type=file;size=????;modify=20260120100000; odd.txt" @ "/home"
  name="odd.txt" path="/home/odd.txt" dir=false size=0 mod=Some("2026-01-20 10:00:00Z")
MLSD "type=cdir;modify=20260101000000; ." @ "/"
  <none>
MLSD "type=pdir;modify=20260101000000; .." @ "/"
  <none>
MLSD "type=file;size=1; /absolute/path/name.txt" @ "/"
  name="name.txt" path="/absolute/path/name.txt" dir=false size=1 mod=None
MLSD "no-facts-here" @ "/"
  <none>"#;

    #[test]
    fn test_parse_unix_listing() {
        let line = "drwxr-xr-x    2 user     group        4096 Jan 20 10:00 projects";
        let entry = super::super::ftp_listing::parse_unix_listing(
            line,
            "/",
            chrono::Utc::now().naive_utc(),
        )
        .unwrap();

        assert_eq!(entry.name, "projects");
        assert!(entry.is_dir);
        assert_eq!(entry.size, 4096);
    }

    #[test]
    fn list_a_output_keeps_dotfiles_and_drops_dot_dirs() {
        // `LIST -a` (the include_hidden path used by recursive delete) returns
        // the `.` and `..` directory entries alongside dotfiles. The parser must
        // KEEP the dotfile (so rmdir_recursive removes it and the final RMD
        // succeeds) and DROP `.`/`..` (so it never issues `DELE .`, the regression
        // that 550'd ordinary populated directories in the earlier attempt).
        let listing = [
            "drwx------    2 ftp      ftp          4096 Jun 13 15:17 .",
            "drwxr-xr-x    3 ftp      ftp          4096 Jun 13 15:17 ..",
            "-rw-------    1 ftp      ftp             6 Jun 13 15:17 .aeroftp-crypt.json",
            "-rw-------    1 ftp      ftp             2 Jun 13 15:17 visible.txt",
        ];
        let names: Vec<String> = listing
            .iter()
            .filter_map(|line| super::super::ftp_listing::parse_listing(line, "/scope"))
            .map(|entry| entry.name)
            .collect();

        assert_eq!(names, vec![".aeroftp-crypt.json", "visible.txt"]);
    }

    #[test]
    fn list_a_output_with_numeric_ids_still_drops_dot_dirs() {
        // vsftpd's default `text_userdb_names=NO` renders owner/group as
        // numeric ids. The `.`/`..` rows then carry a numeric third token,
        // which passed the old "parts[2] is numeric" DOS guard and was
        // resurrected as a bogus file ("1001 4096 Jul 21 09:41 .") that
        // recursive delete tried to DELE: the server answered
        // `550 Delete operation failed` and the whole delete aborted.
        let listing = [
            "drwxr-xr-x    2 1001     1001         4096 Jul 21 09:41 .",
            "drwxr-xr-x    3 1001     1001         4096 Jul 21 09:41 ..",
            "-rw-r--r--    1 1001     1001            6 Jul 21 09:41 a.txt",
        ];
        let names: Vec<String> = listing
            .iter()
            .filter_map(|line| super::super::ftp_listing::parse_listing(line, "/scope"))
            .map(|entry| entry.name)
            .collect();

        assert_eq!(names, vec!["a.txt"]);
    }

    #[test]
    fn test_parse_mlsd_entry() {
        let provider = FtpProvider::new(FtpConfig {
            host: "test".to_string(),
            port: 21,
            username: "user".to_string(),
            password: "pass".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: true,
            initial_path: None,
            trust_pasv_address: false,
        });

        let line = "type=file;size=12345;modify=20260131120000;unix.mode=0644; readme.txt";
        let entry = provider.parse_mlsd_entry(line, "/home").unwrap();

        assert_eq!(entry.name, "readme.txt");
        assert!(!entry.is_dir);
        assert_eq!(entry.size, 12345);
        assert_eq!(entry.modified.as_deref(), Some("2026-01-31 12:00:00Z"));
        assert_eq!(entry.permissions.as_deref(), Some("0644"));
        assert_eq!(entry.path, "/home/readme.txt");
    }

    #[test]
    fn test_parse_mlsd_directory() {
        let provider = FtpProvider::new(FtpConfig {
            host: "test".to_string(),
            port: 21,
            username: "user".to_string(),
            password: "pass".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: true,
            initial_path: None,
            trust_pasv_address: false,
        });

        let line = "type=dir;modify=20260115080000; projects";
        let entry = provider.parse_mlsd_entry(line, "/").unwrap();

        assert_eq!(entry.name, "projects");
        assert!(entry.is_dir);
        assert_eq!(entry.path, "/projects");
    }

    #[test]
    fn test_detects_stale_data_connection_error() {
        let err = ProviderError::ServerError("425 Data connection is already open".to_string());
        assert!(FtpProvider::is_stale_data_connection_error(&err));
    }

    /// CodeRabbit (#1520): an upload is sent again only after a desync that
    /// came before the transfer, never after a dropped connection.
    #[cfg(unix)]
    #[test]
    fn an_upload_is_not_sent_again_after_a_dropped_connection() {
        for dropped in [
            ProviderError::TransferFailed("Connection reset by peer".into()),
            ProviderError::TransferFailed("Broken pipe".into()),
            ProviderError::TransferFailed(format!(
                "Connessione azzerata dal corrispondente (os error {})",
                libc::ECONNRESET
            )),
        ] {
            assert!(FtpProvider::read_may_redial(&dropped), "{dropped}");
            assert!(
                !FtpProvider::is_desync_before_transfer_error(&dropped),
                "{dropped}"
            );
        }
        let desync = ProviderError::ServerError("425 Data connection is already open".into());
        assert!(FtpProvider::is_desync_before_transfer_error(&desync));
    }

    /// #1506 row 164: a dropped connection in the OS's language is known by
    /// its code; a refusal with another code is not a dropped connection.
    #[cfg(unix)]
    #[test]
    fn a_dropped_connection_in_any_language_is_known_by_its_os_code() {
        let reset = ProviderError::TransferFailed(format!(
            "Connessione azzerata dal corrispondente (os error {})",
            libc::ECONNRESET
        ));
        assert!(FtpProvider::read_may_redial(&reset));
        let pipe =
            ProviderError::ConnectionFailed(format!("Pipe interrotta (os error {})", libc::EPIPE));
        assert!(FtpProvider::read_may_redial(&pipe));
        let denied =
            ProviderError::TransferFailed(format!("Permesso negato (os error {})", libc::EACCES));
        assert!(!FtpProvider::read_may_redial(&denied));
    }

    #[test]
    fn test_ignores_non_stale_ftp_errors() {
        let err = ProviderError::ServerError("550 Permission denied".to_string());
        assert!(!FtpProvider::is_stale_data_connection_error(&err));
    }

    #[test]
    fn test_parse_mlsd_skips_cdir_pdir() {
        let provider = FtpProvider::new(FtpConfig {
            host: "test".to_string(),
            port: 21,
            username: "user".to_string(),
            password: "pass".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: true,
            initial_path: None,
            trust_pasv_address: false,
        });

        assert!(provider
            .parse_mlsd_entry("type=cdir;modify=20260101000000; .", "/")
            .is_none());
        assert!(provider
            .parse_mlsd_entry("type=pdir;modify=20260101000000; ..", "/")
            .is_none());
    }

    #[test]
    fn test_parse_dos_listing() {
        let line = "01-20-26  10:00AM       <DIR>          Projects";
        let entry = super::super::ftp_listing::parse_dos_listing(line, "/").unwrap();

        assert_eq!(entry.name, "Projects");
        assert!(entry.is_dir);
    }

    #[test]
    fn ftp_hash_keys_canonicalised() {
        // RFC-draft HASH labels and the X* family map to the same
        // lowercase keys every checksum() consumer expects.
        assert_eq!(canonical_hash_key("SHA-256"), "sha256");
        assert_eq!(canonical_hash_key("sha256"), "sha256");
        assert_eq!(canonical_hash_key("SHA-512"), "sha512");
        assert_eq!(canonical_hash_key("SHA-1"), "sha1");
        assert_eq!(canonical_hash_key("MD5"), "md5");
        assert_eq!(canonical_hash_key("CRC32"), "crc32");
        // Unknown algo degrades, never dropped.
        assert_eq!(canonical_hash_key("Whirlpool"), "whirlpool");
    }

    #[test]
    fn hash_feat_line_gives_the_list_and_the_selected_algorithm() {
        let (algorithms, selected) = parse_hash_feat("SHA-1;SHA-256*;SHA-512;MD5");
        assert_eq!(algorithms, vec!["SHA-1", "SHA-256", "SHA-512", "MD5"]);
        assert_eq!(selected.as_deref(), Some("SHA-256"));

        // Spacing and a trailing separator are tolerated; no `*` means the
        // selection is unknown, not the first entry.
        let (algorithms, selected) = parse_hash_feat(" SHA-1 ; MD5 ;");
        assert_eq!(algorithms, vec!["SHA-1", "MD5"]);
        assert_eq!(selected, None);
    }

    #[test]
    fn hash_reply_is_parsed_past_its_code_and_by_position() {
        assert_eq!(
            parse_hash_reply(b"213 SHA-256 0-49 169CD22282DA7F147CB491E559E9DD a file.txt\r\n"),
            Some((
                "sha256".to_string(),
                "169cd22282da7f147cb491e559e9dd".to_string()
            ))
        );
        // The shape that used to come back as {"213": "0-49"}: the range is
        // not a digest, so a reply missing its digest is refused, not read.
        assert_eq!(parse_hash_reply(b"213 SHA-256 0-49\r\n"), None);
        assert_eq!(parse_hash_reply(b"213 SHA-256 0-49 not-hex file\r\n"), None);
    }

    /// The replies of ProFTPD 1.3.8 with mod_digest, verbatim: both digest
    /// replies are multi-line, and the answer is on the last line.
    #[test]
    fn proftpd_mod_digest_replies_are_read_from_their_final_line() {
        assert_eq!(
            parse_hash_reply(
                b"213-Computing SHA-1 digest\r\n213 SHA-1 0-11 2aae6c35c94fcfb415dbe95f408b9ce91ee846ed hello.txt\r\n"
            ),
            Some(("sha1".to_string(), "2aae6c35c94fcfb415dbe95f408b9ce91ee846ed".to_string()))
        );
        assert_eq!(
            parse_legacy_reply(b"250-Computing CRC32 digest\r\n250 0D4A1185\r\n").as_deref(),
            Some("0d4a1185")
        );
        let (algorithms, selected) = parse_hash_feat("CRC32;MD5;SHA-1*;SHA-256;SHA-512;");
        assert_eq!(
            algorithms,
            vec!["CRC32", "MD5", "SHA-1", "SHA-256", "SHA-512"]
        );
        assert_eq!(selected.as_deref(), Some("SHA-1"));
    }

    #[test]
    fn legacy_reply_is_the_bare_digest() {
        assert_eq!(
            parse_legacy_reply(b"250 5EB63BBBE01EEED093CB22BB8F5ACDC3\r\n").as_deref(),
            Some("5eb63bbbe01eeed093cb22bb8f5acdc3")
        );
        assert_eq!(
            parse_legacy_reply(b"213 0x0D4A1185 /hello.txt\r\n").as_deref(),
            Some("0d4a1185")
        );
        assert_eq!(parse_legacy_reply(b"250 File not found\r\n"), None);
    }

    fn hash_support(feat: &[(&str, Option<&str>)]) -> FtpHashSupport {
        let features: suppaftp::types::Features = feat
            .iter()
            .map(|(name, value)| (name.to_string(), value.map(str::to_string)))
            .collect();
        FtpHashSupport::from_features(&features)
    }

    #[test]
    fn a_listed_algorithm_is_selected_in_the_servers_spelling_unless_already_selected() {
        let support = hash_support(&[("HASH", Some("sha-1;sha-256*;md5"))]);
        assert_eq!(
            support.route("sha1"),
            Some(HashRoute::Hash {
                select: Some("sha-1".to_string())
            })
        );
        assert_eq!(
            support.route("sha256"),
            Some(HashRoute::Hash { select: None })
        );
        assert_eq!(support.route("sha512"), None);
        assert_eq!(
            support.default_route(),
            Some(HashRoute::Hash { select: None })
        );
    }

    #[test]
    fn an_unlisted_hash_line_asks_in_the_drafts_spelling_after_the_legacy_verbs() {
        let support = hash_support(&[("HASH", None), ("XMD5", None)]);
        assert_eq!(support.route("md5"), Some(HashRoute::Legacy("XMD5", "md5")));
        assert_eq!(
            support.route("sha512"),
            Some(HashRoute::Hash {
                select: Some("SHA-512".to_string())
            })
        );
        assert_eq!(support.route("blake3"), None);
        // No list and nothing selected: the server's own choice, unselected.
        assert_eq!(
            support.default_route(),
            Some(HashRoute::Hash { select: None })
        );
        assert_eq!(support.offered(), None);
    }

    #[test]
    fn without_hash_the_default_is_the_first_legacy_verb() {
        let support = hash_support(&[("XSHA1", None), ("XCRC", None)]);
        assert_eq!(
            support.default_route(),
            Some(HashRoute::Legacy("XCRC", "crc32"))
        );
        assert!(!hash_support(&[("MLSD", None)]).any());
    }

    #[test]
    fn captured_connection_spec_unlocks_pool_kind_and_strict_range_capability() {
        // Speed-button audit contract (PD-FTP-1): before connect() the
        // provider must NOT overclaim intra-file parallelism (LockedSingle,
        // capability derived off the pool branch); once the connection spec
        // is captured it advertises FtpConnectionPool plus strict concurrent
        // range download, which is what lets the GUI single-file segmented
        // path dial N independent FTP connections for one large file.
        let config = FtpConfig {
            host: "example.invalid".to_string(),
            port: 21,
            username: "user".to_string(),
            password: "pass".to_string().into(),
            tls_mode: FtpTlsMode::Explicit,
            verify_cert: true,
            initial_path: None,
            trust_pasv_address: false,
        };
        let mut provider = FtpProvider::new(config.clone());
        assert!(matches!(
            provider.transfer_executor_kind(),
            ProviderTransferExecutorKind::LockedSingle
        ));
        provider.connection_spec = Some(config);
        assert!(matches!(
            provider.transfer_executor_kind(),
            ProviderTransferExecutorKind::FtpConnectionPool
        ));
        assert!(matches!(
            provider
                .transfer_capabilities()
                .strict_concurrent_range_download,
            crate::transfer_dag::Capability::Supported
        ));
    }

    #[test]
    fn transfer_executor_max_sessions_matches_maximum_5x_speed_tier() {
        // PD-FTP-1 (Task 2): the file-level clone-pool cap must equal the
        // FTP/FTPS speed button's Maximum (5x) tier, so a Max-preset
        // multi-file batch dials up to 5 independent FTP connections and is
        // not silently clamped to 4 (which would lose one channel versus a
        // fair `rclone --transfers 5`).
        let provider = FtpProvider::new(FtpConfig {
            host: "example.invalid".to_string(),
            port: 21,
            username: "user".to_string(),
            password: "pass".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: true,
            initial_path: None,
            trust_pasv_address: false,
        });
        assert_eq!(provider.transfer_executor_max_sessions(), 5);
    }

    #[test]
    fn set_multi_thread_download_clamps_streams_and_floors_cutoff() {
        // The CLI `--multi-thread-streams` path and any future GUI wiring
        // share these bounds: streams clamp to [1, FTP_MULTI_THREAD_MAX_STREAMS]
        // and the cutoff never drops below 1 MiB.
        let mut provider = FtpProvider::new(FtpConfig {
            host: "example.invalid".to_string(),
            port: 21,
            username: "user".to_string(),
            password: "pass".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: true,
            initial_path: None,
            trust_pasv_address: false,
        });
        assert_eq!(provider.multi_thread_streams, 1);
        provider.set_multi_thread_download(999, 0);
        assert_eq!(provider.multi_thread_streams, FTP_MULTI_THREAD_MAX_STREAMS);
        assert_eq!(provider.multi_thread_cutoff, 1024 * 1024);
        // The trait floor is the same bound the setter applies, so the batch
        // executor can mirror the single-file path.
        assert_eq!(
            provider.multi_thread_cutoff_floor(),
            FTP_MULTI_THREAD_CUTOFF_FLOOR
        );
        assert_eq!(
            provider.multi_thread_cutoff,
            provider.multi_thread_cutoff_floor()
        );
        provider.set_multi_thread_download(0, 50 * 1024 * 1024);
        assert_eq!(provider.multi_thread_streams, 1);
        assert_eq!(provider.multi_thread_cutoff, 50 * 1024 * 1024);
        provider.set_multi_thread_download(4, 250 * 1024 * 1024);
        assert_eq!(provider.multi_thread_streams, 4);
    }

    #[test]
    fn download_buffer_default_is_64k_and_cli_override_still_wins() {
        // Buffer A/B contract (2026-07-23, lab FTPS single-stream): the
        // provider default is the measured 64 KiB winner, and an explicit
        // `--buffer-size` (set_chunk_sizes) keeps overriding it within the
        // documented [4 KiB, 16 MiB] clamp.
        let mut provider = FtpProvider::new(FtpConfig {
            host: "example.invalid".to_string(),
            port: 21,
            username: "user".to_string(),
            password: "pass".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: true,
            initial_path: None,
            trust_pasv_address: false,
        });
        assert_eq!(provider.buffer_size, FTP_DOWNLOAD_BUFFER_DEFAULT);
        provider.set_chunk_sizes(None, Some(256 * 1024));
        assert_eq!(provider.buffer_size, 256 * 1024);
        provider.set_chunk_sizes(None, Some(1024));
        assert_eq!(provider.buffer_size, 4096);
        provider.set_chunk_sizes(None, Some(64 * 1024 * 1024));
        assert_eq!(provider.buffer_size, 16 * 1024 * 1024);
        // A no-op call (no overrides) must leave the tuned default untouched.
        let mut fresh = FtpProvider::new(FtpConfig {
            host: "example.invalid".to_string(),
            port: 21,
            username: "user".to_string(),
            password: "pass".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: true,
            initial_path: None,
            trust_pasv_address: false,
        });
        fresh.set_chunk_sizes(None, None);
        assert_eq!(fresh.buffer_size, FTP_DOWNLOAD_BUFFER_DEFAULT);
    }
}

/// Dangerous TLS certificate verifier that accepts all certificates.
/// Used only when the user explicitly enables "Accept invalid or self-signed certificates".
mod danger {
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use rustls::{DigitallySignedStruct, Error, SignatureScheme};

    #[derive(Debug)]
    pub struct NoVerifier;

    impl ServerCertVerifier for NoVerifier {
        fn verify_server_cert(
            &self,
            _end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _server_name: &ServerName<'_>,
            _ocsp_response: &[u8],
            _now: UnixTime,
        ) -> Result<ServerCertVerified, Error> {
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            vec![
                SignatureScheme::RSA_PKCS1_SHA256,
                SignatureScheme::RSA_PKCS1_SHA384,
                SignatureScheme::RSA_PKCS1_SHA512,
                SignatureScheme::ECDSA_NISTP256_SHA256,
                SignatureScheme::ECDSA_NISTP384_SHA384,
                SignatureScheme::ECDSA_NISTP521_SHA512,
                SignatureScheme::RSA_PSS_SHA256,
                SignatureScheme::RSA_PSS_SHA384,
                SignatureScheme::RSA_PSS_SHA512,
                SignatureScheme::ED25519,
                SignatureScheme::ED448,
            ]
        }
    }
}

#[cfg(test)]
mod data_channel_watch_tests {
    use super::*;
    use tokio::io::AsyncWriteExt;
    use tokio::net::{TcpListener, TcpStream};

    /// A data channel that is open and will never deliver a byte, which is the
    /// shape measured on the wire: 388 bytes sent, nothing ever received, the
    /// socket left open by both ends.
    async fn silent_pair() -> (TcpStream, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let client = TcpStream::connect(addr).await.unwrap();
        let (server, _) = l.accept().await.unwrap();
        (client, server)
    }

    /// Verification of the last round of #950: tokio clears read readiness
    /// after a short read only on epoll and kqueue, so on Windows the
    /// readiness the read of the `150` leaves is still set at the first data
    /// read of every transfer. Its peek finds nothing, and that empty wake was
    /// taken for the server having spoken: the whole transfer ran on the 30 s
    /// deadline, and a slow server quiet for longer failed. Linux keeps the
    /// readiness the same way after a `try_read` that took everything, which
    /// is how this test leaves it. Before the peek was polled once, the same
    /// setup waited on the silent control channel for ever.
    ///
    /// The clock is virtual, so the 31 s the data take pass at once.
    #[tokio::test(start_paused = true)]
    async fn readiness_left_by_the_150_does_not_shorten_the_data_deadline() {
        let (mut data, mut data_peer) = silent_pair().await;
        let (control, mut control_peer) = silent_pair().await;
        control_peer.write_all(b"150 opening\r\n").await.unwrap();
        control.readable().await.unwrap();
        let mut reply = [0u8; 64];
        let n = control.try_read(&mut reply).unwrap();
        assert_eq!(&reply[..n], b"150 opening\r\n");
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(31)).await;
            data_peer.write_all(b"late").await.unwrap();
            // Kept open: an end of file would be an answer too.
            std::future::pending::<()>().await;
        });

        let mut buf = [0u8; 64];
        let mut watch = ControlWatch::Quiet;
        let step = tokio::time::timeout(
            std::time::Duration::from_secs(120),
            FtpProvider::read_watching_control(&mut data, &control, &[], &mut buf, &mut watch),
        )
        .await
        .expect("the read waited on a control channel with nothing to say");
        assert!(matches!(step, Ok(DataStep::Read(4))), "{step:?}");
        drop(control_peer);
    }

    /// A wait that simply ended is not a refusal, and must not be reported as
    /// one.
    ///
    /// `readable()` is allowed to wake without anything to read. The peek then
    /// returns nothing, and the watch moves to `Spoke` believing the server has
    /// spoken when it has not. If the shortened deadline that follows is read
    /// as a refusal, the caller goes to collect a reply that was never sent.
    ///
    /// That is the defect this whole change exists to remove, reintroduced by
    /// the remedy: an unbounded wait, opened at the point that claims to close
    /// them. So the expiry is decided by looking at the control channel again,
    /// not by assuming what put the watch into `Spoke`.
    ///
    /// The clock is virtual, so the thirty seconds pass at once.
    #[tokio::test(start_paused = true)]
    async fn a_deadline_that_simply_expired_is_not_a_refusal() {
        let (mut data, _data_peer_kept_open) = silent_pair().await;
        let (control, _control_peer_says_nothing) = silent_pair().await;

        let mut buf = [0u8; 64];
        // Entered as though a spurious wake had already happened: nothing was
        // ever sent on the control channel.
        let mut watch = ControlWatch::Spoke;

        let step =
            FtpProvider::read_watching_control(&mut data, &control, &[], &mut buf, &mut watch)
                .await;

        match step {
            Err(ProviderError::TransferFailed(msg)) => {
                assert!(
                    msg.contains("no data arrived"),
                    "the timeout should be reported as itself: {msg:?}"
                );
            }
            Ok(DataStep::ControlRefused) => panic!(
                "an expired deadline with an empty control channel was called a refusal; the \
                 caller would then wait for a reply that was never sent"
            ),
            other => panic!("unexpected outcome: {other:?}"),
        }
    }

    /// The same expiry IS a refusal when the server really did speak.
    ///
    /// The other side of the boundary: without this row, the fix above could be
    /// "never report a refusal" and still pass.
    #[tokio::test(start_paused = true)]
    async fn a_deadline_that_expired_on_a_queued_reply_is_a_refusal() {
        let (mut data, _data_peer_kept_open) = silent_pair().await;
        let (control, mut control_peer) = silent_pair().await;

        control_peer
            .write_all(b"550 Failed to open file.\r\n")
            .await
            .unwrap();
        control_peer.flush().await.unwrap();
        // Real time, so the bytes actually arrive before the virtual clock runs.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let mut buf = [0u8; 64];
        let mut watch = ControlWatch::Spoke;

        let step =
            FtpProvider::read_watching_control(&mut data, &control, &[], &mut buf, &mut watch)
                .await;

        assert!(
            matches!(step, Ok(DataStep::ControlRefused)),
            "a reply waiting unread on the control channel is a refusal to be collected"
        );
    }

    /// A session is only thrown away when the server's idea of it has actually
    /// diverged from ours.
    ///
    /// The row that matters is 225. After a refusal has been read there is no
    /// transfer left to abort and servers say so with that code, measured as
    /// "225 No transfer to abort." on pyftpdlib and "225 No transfer to ABOR."
    /// on vsftpd. `abort` reports it as an error, because it waits for 226 or
    /// 426, and reading that as a broken session would discard a connection
    /// that is perfectly usable: by then `abort` has already cleared the
    /// connection flag and its reader has already consumed the line, so the
    /// control channel is aligned. The cost of getting this wrong is a
    /// reconnect, with a fresh TLS handshake, for every missing file on a
    /// pooled provider, which is the commonest case this branch touches.
    ///
    /// The rows below it are what must NOT be swept along: another refusal is
    /// still a refusal, a malformed reply is still one, and an abort that never
    /// finished says nothing at all. Widening the first row to "any error means
    /// the session is fine" would keep connections whose state is unknown.
    #[test]
    fn only_a_server_that_disagrees_costs_the_session() {
        use suppaftp::types::Response;
        let verdict =
            |r: Option<&Result<(), FtpError>>| format!("{:?}", FtpProvider::session_after_abort(r));

        assert_eq!(verdict(Some(&Ok(()))), "Reusable", "a clean abort keeps it");

        let nothing_to_abort = Err(FtpError::UnexpectedResponse(Response::new(
            Status::DataConnectionOpen,
            b"225 No transfer to abort.".to_vec(),
        )));
        assert_eq!(
            verdict(Some(&nothing_to_abort)),
            "Reusable",
            "225 means there was nothing to stop, not that the session is broken"
        );

        // ---- and the rows that must still cost the session ----
        let refused = Err(FtpError::UnexpectedResponse(Response::new(
            Status::NotImplemented,
            b"502 Command not implemented.".to_vec(),
        )));
        assert_eq!(
            verdict(Some(&refused)),
            "Discarded",
            "a refusal that is not 225 leaves the connection in an unknown state"
        );

        let malformed = Err(FtpError::BadResponse);
        assert_eq!(verdict(Some(&malformed)), "Discarded");

        assert_eq!(
            verdict(None),
            "Discarded",
            "an abort that never finished tells us nothing, so the session goes"
        );
    }

    /// The reply the server already sent ends the wait, instead of the wait
    /// outliving the process.
    ///
    /// This cannot be reproduced against the docker fixture: on loopback the
    /// data socket closes at once, the read returns, and the control reply is
    /// found two seconds later by the ordinary path. The defect needs a data
    /// channel that stays open and silent, so the test builds one rather than
    /// pretending a passing fixture proves anything.
    #[tokio::test]
    async fn a_refusal_already_in_the_socket_ends_the_wait() {
        let (mut data_client, _data_server_kept_open) = silent_pair().await;
        let (control_client, mut control_server) = silent_pair().await;

        // The 550 arrives while nobody is reading the control channel: exactly
        // the 55 unread bytes seen in Recv-Q on the real failure.
        control_server
            .write_all(b"550 Failed to open file.\r\n")
            .await
            .unwrap();
        control_server.flush().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let mut buf = [0u8; 64];
        let mut watch = ControlWatch::Quiet;
        let step = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            FtpProvider::read_watching_control(
                &mut data_client,
                &control_client,
                &[],
                &mut buf,
                &mut watch,
            ),
        )
        .await
        .expect("the wait did not end: the control reply was not noticed")
        .expect("watching the control channel must not fail");

        assert!(
            matches!(step, DataStep::ControlRefused),
            "a 550 sitting unread in the control socket has to stop the wait"
        );
        assert!(
            matches!(watch, ControlWatch::Quiet),
            "a refusal must not move the watch on: the caller still has to read the reply"
        );
    }

    /// The refusal the BufReader already swallowed ends the wait, instead of
    /// the wait outliving the transfer.
    ///
    /// The one case a peek on the bare socket cannot see. The server answers
    /// `RETR` with `150` and the final `550` in ONE segment; suppaftp's
    /// BufReader, reading the `150`, pulls the whole segment and the refusal
    /// is now in the reader's buffer, not in the socket. `readable()` never
    /// fires again and the watch would wait out DATA_IDLE_TIMEOUT, thirty
    /// minutes, for a reply that arrived together with the first one.
    ///
    /// The BufReader is modelled by hand: one read with a buffer large enough
    /// for both replies is exactly what the reader did when it collected the
    /// `150`. The assertion on the captured bytes is part of the test, not a
    /// nicety: if the `550` were still sitting on the socket the peek would
    /// see it, and the test would pass without ever having exercised the
    /// defect.
    ///
    /// The data socket stays open and silent on purpose: on loopback a server
    /// that closes it at once would end the wait by another road, which is
    /// the shortcut measured at the head of `read_watching_control`, and the
    /// stall would never show.
    #[tokio::test]
    async fn a_refusal_absorbed_by_the_reader_ends_the_wait() {
        use tokio::io::AsyncReadExt;

        let (mut data_client, _data_server_kept_open) = silent_pair().await;
        let (mut control_client, mut control_server) = silent_pair().await;

        // One write, one segment: the precondition of the whole finding. A
        // server flushing between the two replies would leave the refusal on
        // the socket, and that is the case the peek already covers.
        control_server
            .write_all(b"150 Opening data connection.\r\n550 Failed to open file.\r\n")
            .await
            .unwrap();
        control_server.flush().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // suppaftp's BufReader, answering the command, pulls the segment: it
        // asked for the `150` and the `550` came along into its buffer. What
        // the watch is handed is what the reader still holds after consuming
        // the preliminary reply: everything past the first line.
        let mut reader_buffer = [0u8; 4096];
        let swallowed = control_client.read(&mut reader_buffer).await.unwrap();
        let first_line_end = reader_buffer[..swallowed]
            .windows(2)
            .position(|w| w == b"\r\n")
            .map(|p| p + 2)
            .expect("the preliminary reply is a full line");
        let buffered = &reader_buffer[first_line_end..swallowed];
        assert!(
            buffered.starts_with(b"550"),
            "the reader did not absorb the refusal: the test would be proving nothing"
        );
        assert_eq!(
            control_client.try_read(&mut [0u8; 1]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "the socket must be empty now: the refusal lives only inside the reader"
        );

        let mut buf = [0u8; 64];
        let mut watch = ControlWatch::Quiet;
        let step = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            FtpProvider::read_watching_control(
                &mut data_client,
                &control_client,
                buffered,
                &mut buf,
                &mut watch,
            ),
        )
        .await
        .expect(
            "the wait did not end: a refusal already inside the reader is invisible to a peek \
             on the bare socket, and the transfer hangs until DATA_IDLE_TIMEOUT",
        )
        .expect("watching the control channel must not fail");

        assert!(
            matches!(step, DataStep::ControlRefused),
            "a refusal the reader already holds has to stop the wait"
        );
    }

    /// A completion reply must NOT abort the transfer.
    ///
    /// 226 arrives on the same channel, and treating it like a refusal would
    /// throw away the tail of a transfer that was working. The watch switches
    /// itself off instead, so the loop cannot spin on a socket that stays
    /// readable, and the reply is left in place for `finish`.
    #[tokio::test]
    async fn a_completion_reply_is_left_alone_and_the_data_keeps_flowing() {
        let (mut data_client, mut data_server) = silent_pair().await;
        let (control_client, mut control_server) = silent_pair().await;

        control_server
            .write_all(b"226 Transfer complete.\r\n")
            .await
            .unwrap();
        control_server.flush().await.unwrap();
        data_server.write_all(b"tail-of-the-file").await.unwrap();
        data_server.flush().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let mut buf = [0u8; 64];
        let mut watch = ControlWatch::Quiet;
        let step = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            FtpProvider::read_watching_control(
                &mut data_client,
                &control_client,
                &[],
                &mut buf,
                &mut watch,
            ),
        )
        .await
        .expect("a completion reply must not stall the read")
        .expect("watching the control channel must not fail");

        match step {
            DataStep::Read(n) => assert_eq!(&buf[..n], b"tail-of-the-file"),
            DataStep::ControlRefused => {
                panic!("226 was treated as a refusal: the tail of a good transfer would be lost")
            }
        }
        assert!(
            matches!(watch, ControlWatch::Spoke),
            "after a non-refusal the watch must record that the server spoke: the socket stays \
             readable, so racing it again would spin, and the shortened deadline takes over"
        );

        // And the reply is still there for the finalizer: peek did not eat it.
        let mut left = [0u8; 3];
        let seen = control_client.peek(&mut left).await.unwrap();
        assert_eq!(&left[..seen], b"226", "the completion reply was consumed");
    }
}

/// Live regression for the one thing a timed-out listing must not do: hand the
/// session on.
///
/// **Why this cannot be a unit test.** The defect is a relation between two
/// commands on one control channel, so it needs a server that accepts `MLSD`
/// and then says nothing. `slowftp.py --feat mlsd-hang` is that server.
///
/// **What it asserts, and what it deliberately does not.** Not the duration: a
/// released client re-dials, so the elapsed time is multiplied by the retry
/// count and says nothing. Not that the listing failed: it fails either way.
/// It asserts ATTRIBUTION, which is the only thing that separates the two
/// worlds. Without the fix the session survives with the listing's reply still
/// owed, and the next command collects it: measured, a `PWD` receives
/// "425 Cannot open data connection." and the `257` it was owed arrives one
/// place later. With the fix the session is gone, so the same `PWD` can only
/// report `NotConnected`.
///
/// The probe is a `PWD` and not a `LIST` on purpose: an empty listing and a
/// misattributed one look alike, so the assertion could not tell them apart,
/// while `PWD` has one known right answer and anything else is unambiguous.
///
/// **It takes five minutes, and that is declared rather than discovered.**
/// `LIST_BUDGET` is 300s and is not injectable, so the wait is real. The fixture
/// hangs for 420s by default, chosen to outlast it: at the earlier default of
/// 90s the fixture gave up first, and a test that believed it was measuring the
/// cap was measuring the fixture, and passed. If this is ever wanted faster the
/// way is to make the budget injectable, never to shorten it, because a
/// production constant lowered for the convenience of a test turns the measured
/// thing into one that resembles it.
///
/// ```bash
/// cd src-tauri/tests/fixtures/ftp
/// ./slowftp.py --port 2140 --feat mlsd-hang --hang 420 &
/// cd ../../.. && cargo test --lib providers::ftp::live_listing_timeout -- --ignored --nocapture
/// ```
#[cfg(test)]
mod live_listing_timeout {
    use super::*;

    fn fixture_port() -> u16 {
        std::env::var("AEROFTP_MLSD_HANG_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(2140)
    }

    #[tokio::test]
    #[ignore = "live: needs slowftp.py --feat mlsd-hang, and waits out LIST_BUDGET"]
    async fn a_listing_that_timed_out_does_not_hand_the_session_on() {
        let mut provider = FtpProvider::new(FtpConfig {
            host: "127.0.0.1".to_string(),
            port: fixture_port(),
            username: "u".to_string(),
            password: "p".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: false,
            initial_path: None,
            trust_pasv_address: false,
        });
        provider
            .connect()
            .await
            .expect("the mlsd-hang fixture must be up");

        let started = std::time::Instant::now();
        let listing = provider.list("/").await;
        eprintln!(
            "MEASURED listing after {:?}: {listing:?}",
            started.elapsed()
        );
        assert!(
            listing.is_err(),
            "a server that accepts MLSD and never answers must not produce a listing"
        );

        // The whole test is this line. The listing failed in both worlds; only
        // here do they differ.
        match provider.pwd().await {
            Err(ProviderError::NotConnected) => {}
            other => panic!(
                "after a timed-out listing the session must not be reusable, so this PWD should \
                 have found no session at all. Got {other:?}. If that mentions 425 or a data \
                 connection, the session was kept and the PWD collected the listing's reply \
                 instead of its own, which is the defect this guards."
            ),
        }
    }
}

#[cfg(test)]
mod late_reply_guard_tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    /// One scripted control connection. Answers the login handshake and any
    /// command generically, except PWD, which gets a real 257. When
    /// `late_goodbye` is set, 150 ms after answering the first PWD the server
    /// writes a `421` in a segment of its own: the shape of G54, where every
    /// failure-path check ran while this reply was still on its way and the
    /// session was kept.
    async fn serve_connection(stream: TcpStream, late_goodbye: bool) {
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        if write.write_all(b"220 ready\r\n").await.is_err() {
            return;
        }
        let mut pwd_seen = 0u32;
        // The server keeps a working directory, so a test can tell a session
        // that was put back where it was from one that answers from the login
        // directory.
        let mut cwd = "/".to_string();
        loop {
            let line = match lines.next_line().await {
                Ok(Some(line)) => line,
                _ => return,
            };
            let mut parts = line.split_whitespace();
            let cmd = parts.next().unwrap_or("").to_uppercase();
            let argument = parts.next().unwrap_or("").to_string();
            let reply = match cmd.as_str() {
                "USER" => "331 password please\r\n".to_string(),
                "PASS" => "230 logged in\r\n".to_string(),
                "CWD" => {
                    cwd = argument;
                    "250 directory changed\r\n".to_string()
                }
                "PWD" => format!("257 \"{cwd}\" is current\r\n"),
                _ => "200 ok\r\n".to_string(),
            };
            if write.write_all(reply.as_bytes()).await.is_err() {
                return;
            }
            if cmd == "PWD" {
                pwd_seen += 1;
                // connect() itself issues two PWDs since the login folder is
                // captured right after login: the first for that folder, the
                // last for the current path. The caller's first command is
                // therefore the third. The goodbye leaves in its own write
                // after THAT answer, when every check the failure paths own
                // has already run.
                if late_goodbye && pwd_seen == 3 {
                    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                    if write
                        .write_all(b"421 Service not available, closing\r\n")
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        }
    }

    /// End to end on the real crate: the server answers `RETR` with `150` and
    /// the final `550` in ONE write and keeps the data connection open and
    /// silent. suppaftp's reader pulls both replies while it collects the
    /// `150`, so the refusal lives only in the reader's buffer and the socket
    /// underneath is empty. The download must end on the refusal at once, not
    /// wait out the thirty-minute data idle timeout. This is the path the
    /// fork's `ControlSocket::buffered_reply_bytes` exists for: the watch reads
    /// the buffer through it, and a peek on the socket sees nothing.
    #[tokio::test]
    async fn a_refusal_sent_with_the_150_ends_a_real_download_at_once() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let data_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let data_port = data_listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            write.write_all(b"220 ready\r\n").await.unwrap();
            // Kept open and silent: a closed data socket would end the wait by
            // another road and the stall would never show.
            let mut held_data = Vec::new();
            while let Ok(Some(line)) = lines.next_line().await {
                let cmd = line.split_whitespace().next().unwrap_or("").to_uppercase();
                let reply = match cmd.as_str() {
                    "USER" => "331 password please\r\n".to_string(),
                    "PASS" => "230 logged in\r\n".to_string(),
                    "PWD" => "257 \"/\" is current\r\n".to_string(),
                    "PASV" => format!(
                        "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                        data_port / 256,
                        data_port % 256
                    ),
                    "RETR" => {
                        let (data, _) = data_listener.accept().await.unwrap();
                        held_data.push(data);
                        "150 Opening data connection.\r\n550 Failed to open file.\r\n".to_string()
                    }
                    _ => "200 ok\r\n".to_string(),
                };
                if write.write_all(reply.as_bytes()).await.is_err() {
                    return;
                }
            }
        });

        let mut provider = FtpProvider::new(FtpConfig {
            host: "127.0.0.1".to_string(),
            port: addr.port(),
            username: "u".to_string(),
            password: "p".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: false,
            initial_path: None,
            trust_pasv_address: false,
        });
        provider.connect().await.expect("the dial must succeed");
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            provider.download_to_bytes("/missing.bin"),
        )
        .await
        .expect("the refusal in the reader's buffer must end the download, not the idle timeout");
        let err = outcome.expect_err("a refused RETR is an error");
        assert!(
            err.to_string().contains("550") || err.to_string().contains("Failed to open"),
            "the error must carry the server's refusal, got {err}"
        );
        server.abort();
    }

    /// A reply that arrives AFTER the failure-path checks used to be read as
    /// the next command's own answer. The guard at the start of the next
    /// command must see it, drop the session and redial, so the second PWD
    /// gets the answer to PWD and not the late goodbye.
    #[tokio::test]
    async fn a_late_reply_is_caught_by_the_next_command_not_attributed_to_it() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            if let Ok((first, _)) = listener.accept().await {
                serve_connection(first, true).await;
            }
            if let Ok((second, _)) = listener.accept().await {
                serve_connection(second, false).await;
            }
        });

        let mut provider = FtpProvider::new(FtpConfig {
            host: "127.0.0.1".to_string(),
            port: addr.port(),
            username: "u".to_string(),
            password: "p".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: false,
            initial_path: None,
            trust_pasv_address: false,
        });
        provider
            .connect()
            .await
            .expect("the first dial must succeed");
        let first = provider
            .pwd()
            .await
            .expect("the first PWD answers on the fresh session");
        assert_eq!(first, "/");

        // Let the late 421 land: in the reader's buffer or on the socket,
        // the guard accepts either.
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;

        let second = provider.pwd().await;
        assert_eq!(
            second.as_deref().ok(),
            Some("/"),
            "the second PWD must get its own answer, not the late 421: {second:?}"
        );

        // The guard redialed, so the second scripted connection was used. The
        // wait is bounded: a guard that never fires must fail the test, not
        // hang the lane. Disconnect first: the scripted server answers a
        // connection until the client hangs up, and the provider staying in
        // scope would hold it open.
        let _ = provider.disconnect().await;
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .expect("the second connection must be dialed: a hanging wait here means the guard kept the old session")
            .unwrap();
    }

    /// The redial must be invisible to the caller, and the working directory
    /// is part of that: relative paths are resolved by the SERVER against its
    /// own directory, so a session that comes back in the login directory
    /// would upload, delete and mkdir somewhere else than the caller asked.
    #[tokio::test]
    async fn a_redial_puts_the_session_back_in_the_directory_the_caller_left() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            if let Ok((first, _)) = listener.accept().await {
                serve_connection(first, true).await;
            }
            if let Ok((second, _)) = listener.accept().await {
                serve_connection(second, false).await;
            }
        });

        let mut provider = FtpProvider::new(FtpConfig {
            host: "127.0.0.1".to_string(),
            port: addr.port(),
            username: "u".to_string(),
            password: "p".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: false,
            initial_path: None,
            trust_pasv_address: false,
        });
        provider
            .connect()
            .await
            .expect("the first dial must succeed");
        // The CWD's own PWD is the second one on this connection, which is
        // what arms the late goodbye in the scripted server.
        provider
            .cd("/project")
            .await
            .expect("the session starts in the directory the caller chose");

        tokio::time::sleep(std::time::Duration::from_millis(400)).await;

        let after_redial = provider.pwd().await;
        assert_eq!(
            after_redial.as_deref().ok(),
            Some("/project"),
            "the redialed session must be back in /project, not in the login directory: {after_redial:?}"
        );

        let _ = provider.disconnect().await;
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .expect("the second connection must be dialed")
            .unwrap();
    }
}

#[cfg(test)]
mod passive_peer_tests {
    use super::configure_passive;
    use suppaftp::tokio::AsyncFtpStream;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn list_and_retr_use_epsv_only_on_ipv6() {
        for bind in ["127.0.0.1:0", "[::1]:0"] {
            let control = match TcpListener::bind(bind).await {
                Ok(l) => l,
                Err(e)
                    if bind.starts_with('[')
                        && e.kind() == std::io::ErrorKind::AddrNotAvailable =>
                {
                    eprintln!("no IPv6 loopback: {e}");
                    continue;
                }
                Err(e) => panic!("bind {bind}: {e}"),
            };
            let addr = control.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = control.accept().await.unwrap();
                let (read, mut write) = socket.split();
                let mut lines = BufReader::new(read).lines();
                write.write_all(b"220 Ready\r\n").await.unwrap();
                for (command, bytes) in [("LIST", &b"file\r\n"[..]), ("RETR file", &b"abc"[..])] {
                    let mode = lines.next_line().await.unwrap().unwrap();
                    let listener = TcpListener::bind(bind).await.unwrap();
                    let port = listener.local_addr().unwrap().port();
                    let reply = match (addr.is_ipv6(), mode.as_str()) {
                        (true, "EPSV") => {
                            format!("229 Entering Extended Passive Mode (|||{port}|)\r\n")
                        }
                        (false, "PASV") => format!(
                            "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                            port / 256,
                            port % 256
                        ),
                        _ => {
                            write
                                .write_all(b"522 Wrong address family\r\n")
                                .await
                                .unwrap();
                            panic!("unexpected {mode} for {addr}");
                        }
                    };
                    write.write_all(reply.as_bytes()).await.unwrap();
                    assert_eq!(lines.next_line().await.unwrap().unwrap(), command);
                    write.write_all(b"150 Opening\r\n").await.unwrap();
                    let (mut data, _) = listener.accept().await.unwrap();
                    data.write_all(bytes).await.unwrap();
                    data.shutdown().await.unwrap();
                    write.write_all(b"226 Complete\r\n").await.unwrap();
                }
            });
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                let mut client = AsyncFtpStream::connect(addr).await.unwrap();
                configure_passive(&mut client, false).await;
                assert_eq!(client.list(None).await.unwrap(), ["file"]);
                let mut data = client.retr_as_stream("file").await.unwrap();
                let mut bytes = Vec::new();
                data.read_to_end(&mut bytes).await.unwrap();
                data.finish().await.unwrap();
                assert_eq!(bytes, b"abc");
                server.await.unwrap();
            })
            .await
            .unwrap();
        }
    }
}

#[cfg(test)]
mod rename_contract_tests {
    #[tokio::test]
    async fn probe_contract_ftp_list_distinguishes_absence_from_denial() {
        let (mut missing, _) = provider_on_server_with(
            &["/a.txt"],
            Quirks {
                list_only: true,
                ..Quirks::default()
            },
        )
        .await;
        let outcome = missing.list("/missing").await;
        assert!(
            matches!(outcome, Err(ProviderError::NotFound(_))),
            "{outcome:?}"
        );
        let (mut denied, _) = provider_on_server_with(
            &["/a.txt"],
            Quirks {
                listing_denied: true,
                ..Quirks::default()
            },
        )
        .await;
        // A denial is the typed refusal (T8), never a missing path.
        assert!(matches!(
            denied.list("/private").await,
            Err(ProviderError::FtpRefused { .. })
        ));
    }

    #[tokio::test]
    async fn probe_contract_ftp_size_proves_a_missing_path() {
        let (mut p, _) = provider_on_scripted_server().await;
        assert_eq!(p.size("/a.txt").await.unwrap(), 3);
        let outcome = p.size("/missing").await;
        assert!(
            matches!(outcome, Err(ProviderError::NotFound(_))),
            "{outcome:?}"
        );
        let quirks = Quirks {
            size_refused: true,
            listing_denied: true,
            ..Quirks::default()
        };
        let (mut p, _) = provider_on_server_with(&["/a.txt"], quirks).await;
        let outcome = p.size("/a.txt").await;
        assert!(
            matches!(outcome, Err(ref e) if !matches!(e, ProviderError::NotFound(_))),
            "{outcome:?}"
        );
    }

    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    /// How a scripted server differs from the default one.
    #[derive(Clone, Copy, Default)]
    struct Quirks {
        /// Names match whatever their letter case (MLST of `/A.TXT` finds
        /// `/a.txt`), as on Windows servers.
        case_insensitive: bool,
        /// A write-only drop folder: no MLST/MLSD, and LIST is refused.
        listing_denied: bool,
        /// MLST answers without a `size` fact.
        mlst_without_size: bool,
        /// SIZE is refused.
        size_refused: bool,
        /// No MLST/MLSD: listings go through LIST over a PASV data
        /// connection, one Unix row per file.
        list_only: bool,
        /// A successful data transfer with one unreadable row.
        partial_listing: bool,
        /// A bare LIST hides dotfiles, as vsftpd does; `LIST -a` shows them.
        hides_dotfiles: bool,
        /// RNTO onto an existing file is refused with the reply IIS gives,
        /// instead of renaming over it.
        rnto_refuses_taken: bool,
        /// `LIST -a` is refused; a bare LIST still answers.
        list_all_refused: bool,
        /// `LIST -a` is read as a pathname: it lists the folder named `-a`.
        dash_a_as_path: bool,
        /// A bare LIST also shows the subfolders, as directory rows.
        list_dirs: bool,
        /// The directory the session opens in after login, as a chrooted or
        /// jailed account reports it; `/` by default.
        login_dir: Option<&'static str>,
        /// The first `PWD` after login fails, as on a server that does not
        /// answer it; the connect must go on without a login-folder hint.
        fail_login_pwd: bool,
        /// Every command is appended to the shared log, for tests that check
        /// what went on the wire.
        log_commands: bool,
        /// `PWD` answers the folder without its leading `/` (`home/u`), as a
        /// server that reports relative paths does.
        relative_pwd: bool,
        /// STOR stores the bytes and ends with `200`, a positive reply that
        /// is not the `226` the transfer waits for.
        stor_ends_with_200: bool,
        /// STOR stores the bytes and ends with a malformed status line that
        /// suppaftp rejects as `BadResponse` ("Response contains an invalid syntax").
        stor_ends_with_malformed_reply: bool,
        /// How a `RETR` ends; without it the server does not serve one.
        retr_end: Option<RetrEnd>,
    }

    /// The ways a `RETR` ends that make the client close the session.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum RetrEnd {
        /// The client closes the data connection early, and the server answers
        /// `426`, as vsftpd does.
        EarlyCloseAnswered,
        /// The client closes early, and the server never answers.
        EarlyCloseSilent,
        /// The server sends 4 bytes, then fails the transfer with `451`.
        CutShort,
        /// The server refuses the file with `550`.
        Refused,
    }

    /// One scripted control connection of a server that holds the files
    /// `files` in `/`, advertises MLST and MLSD, answers MLST on the control
    /// channel and MLSD over a PASV data connection, and renames on
    /// RNFR/RNTO over an existing file, as vsftpd does, unless `quirks` says
    /// otherwise. Every RNFR and RNTO is logged.
    async fn serve_connection(
        stream: TcpStream,
        files: Arc<Mutex<Vec<String>>>,
        log: Arc<Mutex<Vec<String>>>,
        quirks: Quirks,
    ) {
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        if write.write_all(b"220 ready\r\n").await.is_err() {
            return;
        }
        let mut data: Option<TcpListener> = None;
        let mut rename_from = String::new();
        let mut cwd = quirks.login_dir.unwrap_or("/").to_string();
        let mut pwd_calls = 0u32;
        while let Ok(Some(line)) = lines.next_line().await {
            let (cmd, argument) = line.split_once(' ').unwrap_or((line.as_str(), ""));
            let cmd = cmd.to_uppercase();
            let argument = argument.trim().to_string();
            if quirks.log_commands {
                log.lock().unwrap().push(format!("{cmd} {argument}"));
            }
            let present =
                |path: &str| {
                    files.lock().unwrap().iter().any(|f| {
                        f == path || (quirks.case_insensitive && f.eq_ignore_ascii_case(path))
                    })
                };
            let reply = match cmd.as_str() {
                "USER" if {
                    // `!stall USER` in the files: this login is never
                    // answered, once.
                    let mut held = files.lock().unwrap();
                    let before = held.len();
                    held.retain(|f| f != "!stall USER");
                    held.len() != before
                } =>
                {
                    continue;
                }
                "USER" => "331 password please\r\n".to_string(),
                "PASS" => "230 logged in\r\n".to_string(),
                "FEAT" if quirks.listing_denied || quirks.list_only => {
                    "211-Features:\r\n UTF8\r\n211 End\r\n".to_string()
                }
                "MLST" | "MLSD" if quirks.list_only => "500 Unknown command\r\n".to_string(),
                "FEAT" => "211-Features:\r\n MLST type*;size*;modify*;\r\n MLSD\r\n211 End\r\n"
                    .to_string(),
                "LIST" | "NLST" | "MLSD" | "MLST" if quirks.listing_denied => {
                    "550 Permission denied\r\n".to_string()
                }
                "PWD" => {
                    pwd_calls += 1;
                    // `!refuse PWD in <folder>` in the files: a `PWD` asked
                    // there is refused, once.
                    let refuse = format!("!refuse PWD in {cwd}");
                    let refused = {
                        let mut held = files.lock().unwrap();
                        let before = held.len();
                        held.retain(|f| f != &refuse);
                        held.len() != before
                    };
                    if refused || (quirks.fail_login_pwd && pwd_calls == 1) {
                        "500 PWD refused\r\n".to_string()
                    } else if quirks.relative_pwd {
                        format!("257 \"{}\" is current\r\n", cwd.trim_start_matches('/'))
                    } else {
                        format!("257 \"{cwd}\" is current\r\n")
                    }
                }
                "CWD" => {
                    let target = if argument.starts_with('/') {
                        argument.clone()
                    } else {
                        format!("{}/{argument}", cwd.trim_end_matches('/'))
                    };
                    // A test that holds `!stall CWD <folder>` in the files
                    // gets that CWD unanswered, once, as from a server that
                    // stopped answering.
                    let stall = format!("!stall CWD {target}");
                    let stalled = {
                        let mut held = files.lock().unwrap();
                        let before = held.len();
                        held.retain(|f| f != &stall);
                        held.len() != before
                    };
                    if stalled {
                        continue;
                    }
                    // `!refuse CWD <folder>`: that CWD refused, once.
                    let refuse = format!("!refuse CWD {target}");
                    let refused = {
                        let mut held = files.lock().unwrap();
                        let before = held.len();
                        held.retain(|f| f != &refuse);
                        held.len() != before
                    };
                    if target == "/absent-for-tab" {
                        "550 No such file or directory\r\n".to_string()
                    } else if refused {
                        "550 Failed to change directory.\r\n".to_string()
                    } else {
                    let is_dir = target == "/"
                        || files
                            .lock()
                            .unwrap()
                            .iter()
                            .any(|f| f.starts_with(&format!("{target}/")));
                    if is_dir {
                        cwd = target;
                        "250 Directory changed\r\n".to_string()
                    } else {
                        "550 Failed to change directory.\r\n".to_string()
                    }
                    }
                }
                "RMD" => {
                    log.lock().unwrap().push(format!("RMD {argument}"));
                    let prefix = format!("{}/", argument.trim_end_matches('/'));
                    if files.lock().unwrap().iter().any(|f| f.starts_with(&prefix)) {
                        // vsftpd's reply: it does not say why.
                        "550 Remove directory operation failed.\r\n".to_string()
                    } else {
                        "250 Remove directory operation successful.\r\n".to_string()
                    }
                }
                "DELE" => {
                    log.lock().unwrap().push(format!("DELE {argument}"));
                    // A relative name is deleted in the folder the session
                    // stands in, as a server resolves it.
                    let target = if argument.starts_with('/') {
                        argument.clone()
                    } else {
                        format!("{}/{argument}", cwd.trim_end_matches('/'))
                    };
                    files.lock().unwrap().retain(|f| f != &target);
                    "250 Deleted\r\n".to_string()
                }
                "STOR" => {
                    // Stored in the folder the session stands in, as a
                    // server resolves a relative name.
                    let target = if argument.starts_with('/') {
                        argument.clone()
                    } else {
                        format!("{}/{argument}", cwd.trim_end_matches('/'))
                    };
                    if write.write_all(b"150 send it\r\n").await.is_err() {
                        return;
                    }
                    if let Some(listener) = data.take() {
                        if let Ok((mut socket, _)) = listener.accept().await {
                            let _ = socket.read_to_end(&mut Vec::new()).await;
                        }
                    }
                    files.lock().unwrap().push(target);
                    if quirks.stor_ends_with_200 {
                        "200 Command okay\r\n".to_string()
                    } else if quirks.stor_ends_with_malformed_reply {
                        "malformed completion line\r\n".to_string()
                    } else {
                        "226 Transfer complete\r\n".to_string()
                    }
                }
                "RETR" if quirks.retr_end == Some(RetrEnd::Refused) => {
                    "550 Failed to open file.\r\n".to_string()
                }
                "RETR" if quirks.retr_end.is_some() => {
                    if write.write_all(b"150 Opening data connection\r\n").await.is_err() {
                        return;
                    }
                    if let Some(listener) = data.take() {
                        if let Ok((mut socket, _)) = listener.accept().await {
                            if quirks.retr_end == Some(RetrEnd::CutShort) {
                                let _ = socket.write_all(b"xxxx").await;
                                let _ = socket.shutdown().await;
                            } else {
                                // A file with no end: only the client's early
                                // close stops it, whatever the buffers hold.
                                let block = vec![b'x'; 64 * 1024];
                                while socket.write_all(&block).await.is_ok() {}
                            }
                        }
                    }
                    match quirks.retr_end {
                        Some(RetrEnd::EarlyCloseSilent) => continue,
                        Some(RetrEnd::CutShort) => "451 Local error in processing\r\n".to_string(),
                        _ => "426 Failure writing network stream.\r\n".to_string(),
                    }
                }
                "MKD" => {
                    // Created in the folder the session stands in; the log
                    // records which one that is.
                    let target = if argument.starts_with('/') {
                        argument.clone()
                    } else {
                        format!("{}/{argument}", cwd.trim_end_matches('/'))
                    };
                    log.lock().unwrap().push(format!("created {target}"));
                    format!("257 \"{target}\" created\r\n")
                }
                "LIST" if quirks.list_only && argument == "/missing" => {
                    "550 No such file or directory\r\n".to_string()
                }
                "LIST" if quirks.list_all_refused && argument.starts_with("-a") => {
                    "550 Permission denied\r\n".to_string()
                }
                // `!stall LIST -a` in the files: that listing unanswered, once.
                "LIST"
                    if argument.starts_with("-a") && {
                        let mut held = files.lock().unwrap();
                        let before = held.len();
                        held.retain(|f| f != "!stall LIST -a");
                        held.len() != before
                    } =>
                {
                    continue;
                }
                "LIST" => {
                    let (all, target) = match argument.strip_prefix("-a") {
                        Some(_) if quirks.dash_a_as_path => {
                            (true, format!("{}/-a", cwd.trim_end_matches('/')))
                        }
                        Some(_) => (true, cwd.clone()),
                        None if argument.is_empty() => (false, cwd.clone()),
                        None => (false, argument.clone()),
                    };
                    let row = |name: &str| format!("-rw-r--r-- 1 u g 3 Jan 01 2024 {name}\r\n");
                    let held = files.lock().unwrap().clone();
                    let listing: String = if held.contains(&target) {
                        // LIST of a file: its own row, dotfile or not.
                        row(target.rsplit('/').next().unwrap_or(&target))
                    } else {
                        let dir = target.trim_end_matches('/');
                        let mut rows: String = held
                            .iter()
                            .filter_map(|f| {
                                let (parent, name) = f.rsplit_once('/')?;
                                (parent == dir
                                    && (all || !quirks.hides_dotfiles || !name.starts_with('.')))
                                .then(|| row(name))
                            })
                            .collect();
                        if quirks.list_dirs {
                            let mut subdirs: Vec<&str> = held
                                .iter()
                                .filter_map(|f| f.strip_prefix(&format!("{dir}/")))
                                .filter_map(|rest| rest.split_once('/').map(|(sub, _)| sub))
                                .collect();
                            subdirs.sort_unstable();
                            subdirs.dedup();
                            for sub in subdirs {
                                rows.push_str(&format!("drwxr-xr-x 1 u g 0 Jan 01 2024 {sub}\r\n"));
                            }
                        }
                        rows
                    };
                    if write.write_all(b"150 Here comes the listing\r\n").await.is_err() {
                        return;
                    }
                    if let Some(listener) = data.take() {
                        if let Ok((mut socket, _)) = listener.accept().await {
                            let _ = socket.write_all(listing.as_bytes()).await;
                            if quirks.partial_listing {
                                let _ = socket.write_all(b"unreadable row\r\n").await;
                            }
                            let _ = socket.shutdown().await;
                        }
                    }
                    "226 Transfer complete\r\n".to_string()
                }
                "MLST" if argument == "/" || argument.is_empty() => {
                    "250-Listing /\r\n type=dir; /\r\n250 End\r\n".to_string()
                }
                "MLST" if present(&argument) && quirks.mlst_without_size => format!(
                    "250-Listing {argument}\r\n type=file;modify=20240101000000; {argument}\r\n250 End\r\n"
                ),
                "MLST" if present(&argument) => format!(
                    "250-Listing {argument}\r\n type=file;size=3;modify=20240101000000; {argument}\r\n250 End\r\n"
                ),
                "MLST" => "550 No such file or directory\r\n".to_string(),
                "SIZE" if quirks.size_refused => "550 SIZE not allowed\r\n".to_string(),
                "SIZE" if present(&argument) => "213 3\r\n".to_string(),
                "SIZE" => "550 No such file\r\n".to_string(),
                "PASV" => {
                    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let port = listener.local_addr().unwrap().port();
                    data = Some(listener);
                    format!(
                        "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                        port / 256,
                        port % 256
                    )
                }
                "MLSD" => {
                    if write.write_all(b"150 Opening data connection\r\n").await.is_err() {
                        return;
                    }
                    if let Some(listener) = data.take() {
                        if let Ok((mut socket, _)) = listener.accept().await {
                            let listing: String = files
                                .lock()
                                .unwrap()
                                .iter()
                                .map(|f| {
                                    format!(
                                        "type=file;size=3;modify=20240101000000; {}\r\n",
                                        f.trim_start_matches('/')
                                    )
                                })
                                .collect();
                            let _ = socket.write_all(listing.as_bytes()).await;
                            if quirks.partial_listing {
                                let _ = socket.write_all(b"unreadable row\r\n").await;
                            }
                            let _ = socket.shutdown().await;
                        }
                    }
                    "226 Transfer complete\r\n".to_string()
                }
                "RNFR" => {
                    log.lock().unwrap().push(format!("RNFR {argument}"));
                    rename_from = argument;
                    "350 Ready for RNTO\r\n".to_string()
                }
                "RNTO" if quirks.rnto_refuses_taken && present(&argument) => {
                    log.lock().unwrap().push(format!("RNTO {argument}"));
                    "550 Cannot create a file when that file already exists.\r\n".to_string()
                }
                "RNTO" => {
                    log.lock().unwrap().push(format!("RNTO {argument}"));
                    let mut files = files.lock().unwrap();
                    files.retain(|f| {
                        !(f == &argument
                            || f == &rename_from
                            || (quirks.case_insensitive && f.eq_ignore_ascii_case(&rename_from)))
                    });
                    files.push(argument);
                    "250 Renamed\r\n".to_string()
                }
                "QUIT" => {
                    let _ = write.write_all(b"221 bye\r\n").await;
                    return;
                }
                _ => "200 ok\r\n".to_string(),
            };
            if write.write_all(reply.as_bytes()).await.is_err() {
                return;
            }
        }
    }

    /// A connected provider on a scripted server holding `/a.txt` and
    /// `/b.txt`. Returns it and the RNFR/RNTO log.
    async fn provider_on_scripted_server() -> (FtpProvider, Arc<Mutex<Vec<String>>>) {
        provider_on_server_with(&["/a.txt", "/b.txt"], Quirks::default()).await
    }

    /// A connected provider on a scripted server holding `files`, with
    /// `quirks`. Returns it and the RNFR/RNTO log.
    async fn provider_on_server_with(
        files: &[&str],
        quirks: Quirks,
    ) -> (FtpProvider, Arc<Mutex<Vec<String>>>) {
        provider_on_server_full(files, quirks, None).await
    }

    /// `provider_on_server_with` with an `initial_path` for the connect.
    async fn provider_on_server_full(
        files: &[&str],
        quirks: Quirks,
        initial_path: Option<&str>,
    ) -> (FtpProvider, Arc<Mutex<Vec<String>>>) {
        let (provider, log, _) = provider_on_server_holding(files, quirks, initial_path).await;
        (provider, log)
    }

    /// `provider_on_server_full`, with the server's files as well, for a test
    /// that changes them while the session runs.
    async fn provider_on_server_holding(
        files: &[&str],
        quirks: Quirks,
        initial_path: Option<&str>,
    ) -> (
        FtpProvider,
        Arc<Mutex<Vec<String>>>,
        Arc<Mutex<Vec<String>>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let files = Arc::new(Mutex::new(
            files.iter().map(|f| f.to_string()).collect::<Vec<_>>(),
        ));
        let log: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&log);
        let held = Arc::clone(&files);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve_connection(
                    stream,
                    Arc::clone(&files),
                    Arc::clone(&seen),
                    quirks,
                ));
            }
        });
        let mut provider = FtpProvider::new(FtpConfig {
            host: "127.0.0.1".to_string(),
            port: addr.port(),
            username: "u".to_string(),
            password: "p".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: false,
            initial_path: initial_path.map(str::to_string),
            trust_pasv_address: false,
        });
        provider
            .connect()
            .await
            .expect("connect to the scripted server");
        (provider, log, held)
    }

    #[tokio::test]
    async fn partial_ftp_listings_allow_browsing_but_block_orphan_deletes() {
        use crate::sync_core::{scan_remote_tree_checked, ScanOptions, SyncDirection};
        // The warnings of every call stay in this test.
        let every_call = crate::providers::CallWarnings::default();
        every_call
            .scope(async {
                for list_only in [true, false] {
                    let (mut p, log) = provider_on_server_with(
                        &["/visible"],
                        Quirks {
                            list_only,
                            partial_listing: true,
                            log_commands: true,
                            ..Default::default()
                        },
                    )
                    .await;
                    assert!(p.list_with_gaps("/").await.unwrap().1);
                    let warnings = crate::providers::CallWarnings::default();
                    let shown = warnings.scope(p.list("/")).await.unwrap();
                    assert_eq!(shown.len(), 1);
                    assert_eq!(shown[0].name, "visible");
                    let messages = warnings.take();
                    assert_eq!(messages.len(), 1);
                    assert!(messages[0].contains(if list_only {
                        "FTP LIST:"
                    } else {
                        "FTP MLSD:"
                    }));
                    assert!(messages[0].contains("incomplete"));
                    assert_eq!(p.stat("/visible").await.unwrap().size, 3);
                    // A name the unread row holds may be there; another one is not.
                    assert!(matches!(
                        p.stat("/row").await,
                        Err(ProviderError::ParseError(_))
                    ));
                    assert!(matches!(
                        p.stat("/missing").await,
                        Err(ProviderError::NotFound(_))
                    ));
                    assert!(p.list_for_delete("/").await.is_err());
                    assert!(p.rename("/visible", "/row").await.is_err());
                    assert!(!log
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|cmd| cmd.starts_with("RNFR ")));

                    let mut provider: Box<dyn StorageProvider> = Box::new(p);
                    let (_, health, _) =
                        scan_remote_tree_checked(&mut provider, "/", &ScanOptions::default()).await;
                    assert!(health.list_errors > 0);
                    let config = crate::cloud_config::CloudConfig {
                        remote_folder: "/".into(),
                        ..Default::default()
                    };
                    let scan = crate::cloud_service::CloudService::new()
                        .scan_remote_folder_with_provider(&mut *provider, &config)
                        .await
                        .unwrap();
                    assert!(!scan.complete && scan.files.contains_key("visible"));
                    // Even with a readable sibling elsewhere the source is incomplete.
                    assert!(crate::sync::orphan_delete_guard_over(
                        SyncDirection::Download,
                        false,
                        false,
                        &Default::default(),
                        &health
                    )
                    .is_err());
                }
            })
            .await;
    }

    /// The post-login `PWD` is the login folder: a relative `initial_path`
    /// goes out as a relative `CWD` the server resolves under it, and
    /// `login_folder_hint` answers it for the overlay scope resolution.
    #[tokio::test]
    async fn connect_records_the_login_folder_and_opens_a_relative_start() {
        let (mut provider, _) = provider_on_server_full(
            &["/home/u/docs/a.txt"],
            Quirks {
                login_dir: Some("/home/u"),
                ..Default::default()
            },
            Some("docs"),
        )
        .await;
        assert_eq!(provider.login_folder_hint().as_deref(), Some("/home/u"));
        assert_eq!(provider.pwd().await.unwrap(), "/home/u/docs");
    }

    #[tokio::test]
    async fn live_cd_distinguishes_absence_from_refusal() {
        let (mut provider, _, _) = provider_on_server_holding(&[], Quirks::default(), None).await;
        assert!(matches!(
            provider.cd("/absent-for-tab").await,
            Err(ProviderError::NotFound(_))
        ));
        assert!(matches!(
            provider.cd("/refused").await,
            Err(ProviderError::InvalidPath(_))
        ));
    }

    /// A `~/...` start folder is placed against the recorded login folder
    /// and sent absolute, never as `CWD ~`, which many servers do not expand.
    #[tokio::test]
    async fn connect_places_a_login_relative_start_under_the_login_folder() {
        let (mut provider, _) = provider_on_server_full(
            &["/home/u/docs/a.txt"],
            Quirks {
                login_dir: Some("/home/u"),
                ..Default::default()
            },
            Some("~/docs"),
        )
        .await;
        assert_eq!(provider.login_folder_hint().as_deref(), Some("/home/u"));
        assert_eq!(provider.pwd().await.unwrap(), "/home/u/docs");
    }

    /// A server that does not answer the post-login `PWD` leaves no hint;
    /// the connect still succeeds and the session opens where it always did.
    #[tokio::test]
    async fn connect_survives_a_failed_login_pwd() {
        let (mut provider, _) = provider_on_server_with(
            &["/a.txt"],
            Quirks {
                fail_login_pwd: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(provider.login_folder_hint(), None);
        assert_eq!(provider.pwd().await.unwrap(), "/");
    }

    /// `resolve_home_scope` on a live FTP session answers from the recorded
    /// login folder: no `CWD ~` goes on the wire (this server would fail it
    /// or open a literal `~`), and the session stays where it was.
    #[tokio::test]
    async fn overlay_scope_resolution_uses_the_ftp_login_folder() {
        let (mut provider, _) = provider_on_server_with(
            &["/home/u/docs/a.txt"],
            Quirks {
                login_dir: Some("/home/u"),
                ..Default::default()
            },
        )
        .await;
        let resolved = crate::crypt_overlay_provider::resolve_home_scope(&mut provider, "~/docs")
            .await
            .unwrap();
        assert_eq!(resolved.as_deref(), Some("/home/u/docs"));
        assert_eq!(provider.pwd().await.unwrap(), "/home/u");
    }

    /// With no login `PWD` on an FTP session the login folder is unknown:
    /// `resolve_home_scope` fails closed instead of sending `CWD ~`, the
    /// command the ACK excluded.
    #[tokio::test]
    async fn overlay_scope_resolution_fails_closed_without_a_login_pwd() {
        let (mut provider, log) = provider_on_server_with(
            &["/a.txt"],
            Quirks {
                fail_login_pwd: true,
                log_commands: true,
                ..Default::default()
            },
        )
        .await;
        let err = crate::crypt_overlay_provider::resolve_home_scope(&mut provider, "~/docs")
            .await
            .unwrap_err();
        assert!(err.contains("did not report its login folder"), "{err}");
        assert!(
            !log.lock().unwrap().iter().any(|command| command == "CWD ~"),
            "{:?}",
            log.lock().unwrap()
        );
    }

    /// A Windows `PWD` answer (`C:\Users\u`, read `C:/Users/u`) names no
    /// absolute folder the `~/...` placement can use: the hint stays empty,
    /// the connect goes on, and `resolve_home_scope` fails closed without a
    /// `CWD ~` on the wire.
    #[tokio::test]
    async fn a_non_absolute_login_pwd_leaves_no_hint_and_fails_closed() {
        let (mut provider, log) = provider_on_server_with(
            &["/a.txt"],
            Quirks {
                login_dir: Some("C:\\Users\\u"),
                log_commands: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(provider.login_folder_hint(), None);
        let err = crate::crypt_overlay_provider::resolve_home_scope(&mut provider, "~/docs")
            .await
            .unwrap_err();
        assert!(err.contains("did not report its login folder"), "{err}");
        assert!(
            !log.lock().unwrap().iter().any(|command| command == "CWD ~"),
            "{:?}",
            log.lock().unwrap()
        );
    }

    /// A relative start folder (`docs`, which the profile reads as `~/docs`)
    /// still opens on a server whose login `PWD` is a Windows path: the rest
    /// is sent relative from the login folder, never as `CWD ~`.
    #[tokio::test]
    async fn a_login_relative_start_opens_without_an_absolute_login_folder() {
        let (mut provider, log) = provider_on_server_full(
            &["C:\\Users\\u/docs/a.txt"],
            Quirks {
                login_dir: Some("C:\\Users\\u"),
                log_commands: true,
                ..Default::default()
            },
            Some("~/docs"),
        )
        .await;
        assert_eq!(provider.login_folder_hint(), None);
        assert_eq!(provider.pwd().await.unwrap(), "C:/Users/u/docs");
        let log = log.lock().unwrap();
        assert!(log.iter().any(|command| command == "CWD docs"), "{log:?}");
        assert!(
            !log.iter().any(|command| command.starts_with("CWD ~")),
            "{log:?}"
        );
    }

    /// On a chrooted account whose login folder is `/`, `~/docs` is `/docs`.
    #[tokio::test]
    async fn overlay_scope_resolution_places_under_a_root_login_folder() {
        let (mut provider, _) = provider_on_server_with(&["/docs/a.txt"], Quirks::default()).await;
        let resolved = crate::crypt_overlay_provider::resolve_home_scope(&mut provider, "~/docs")
            .await
            .unwrap();
        assert_eq!(resolved.as_deref(), Some("/docs"));
    }

    /// `place_initial_path`: a relative path stays relative (the server
    /// resolves it under the login directory), `~` forms are placed against
    /// the recorded login folder, and without one the rest goes relative from
    /// where the login left the session, never as `CWD ~`.
    #[test]
    fn place_initial_path_keeps_relative_and_places_login_relative() {
        let config = || FtpConfig {
            host: "127.0.0.1".to_string(),
            port: 21,
            username: "u".to_string(),
            password: "p".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: false,
            initial_path: None,
            trust_pasv_address: false,
        };
        let mut provider = FtpProvider::new(config());
        provider.login_folder = Some("/home/u".to_string());
        let placed = |provider: &FtpProvider, path: &str| provider.place_initial_path(path);
        assert_eq!(placed(&provider, "docs").as_deref(), Some("docs"));
        assert_eq!(placed(&provider, "docs/sub").as_deref(), Some("docs/sub"));
        assert_eq!(placed(&provider, "~/docs").as_deref(), Some("/home/u/docs"));
        assert_eq!(placed(&provider, "~").as_deref(), Some("/home/u"));
        assert_eq!(placed(&provider, "/abs").as_deref(), Some("/abs"));
        // `~docs` is not the login folder notation: it stays a literal name.
        assert_eq!(placed(&provider, "~docs").as_deref(), Some("~docs"));
        provider.login_folder = None;
        assert_eq!(placed(&provider, "~/docs").as_deref(), Some("docs"));
        assert_eq!(placed(&provider, "~").as_deref(), None);
        assert_eq!(placed(&provider, "docs").as_deref(), Some("docs"));
    }

    /// A known POSIX login folder keeps `foo\..\outside` as a relative name.
    /// Without that folder the same name is a parent step and is refused.
    #[test]
    fn a_known_posix_login_folder_keeps_a_literal_backslash_name() {
        let mut provider = FtpProvider::new(FtpConfig {
            host: "127.0.0.1".to_string(),
            port: 21,
            username: "u".to_string(),
            password: "p".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: false,
            initial_path: None,
            trust_pasv_address: false,
        });
        provider.login_folder = Some("/home/u".to_string());
        assert!(!provider.relative_backslash_parent_is_refused(r"foo\..\outside"));
        assert_eq!(
            provider.place_initial_path(r"foo\..\outside").as_deref(),
            Some(r"foo\..\outside")
        );
        provider.login_folder = None;
        assert!(provider.relative_backslash_parent_is_refused(r"foo\..\outside"));
        assert!(!provider.relative_backslash_parent_is_refused(r"/foo\..\outside"));
        assert!(!provider.relative_backslash_parent_is_refused("docs/../shared"));
    }

    #[tokio::test]
    async fn a_refused_ftp_parallel_plan_reports_a_safe_terminal_notice() {
        // The process-wide warning queue is one for every test of the run.
        let _warning_queue = crate::providers::WARNING_QUEUE_TEST_LOCK.lock().await;
        let (mut provider, _) = provider_on_scripted_server().await;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("private-target");
        let _ = super::super::take_warnings();
        assert!(!provider
            .parallel_download_if_unchanged("/a.txt", out.to_str().unwrap(), 4, None,)
            .await
            .unwrap());
        assert_eq!(super::super::take_warnings(), vec![
            "parallel download unavailable: FTP: the source size no longer matches the parallel plan; using a single stream"
        ]);
        assert!(!out.exists());
        provider.disconnect().await.unwrap();
    }

    /// `stat` on a server whose MLST sends no `size` fact asks SIZE, as it
    /// does for a LIST row, and the size it reads there is exact: the entry
    /// carries no marker. It returned the 0 of the missing fact, which the
    /// CLI's `--immutable` compared as a size. When SIZE is refused too, the
    /// 0 stays, marked as a size that could not be read.
    #[tokio::test]
    async fn stat_reads_the_size_mlst_did_not_send() {
        use crate::providers::ftp_listing::SIZE_UNREADABLE;
        let quirks = Quirks {
            mlst_without_size: true,
            ..Quirks::default()
        };
        let (mut provider, _) = provider_on_server_with(&["/a.txt"], quirks).await;
        let entry = provider.stat("/a.txt").await.expect("stat");
        assert_eq!(entry.size, 3, "{entry:?}");
        assert!(!entry.metadata.contains_key(SIZE_UNREADABLE), "{entry:?}");

        let quirks = Quirks {
            mlst_without_size: true,
            size_refused: true,
            ..Quirks::default()
        };
        let (mut provider, _) = provider_on_server_with(&["/a.txt"], quirks).await;
        let entry = provider.stat("/a.txt").await.expect("stat");
        assert_eq!(entry.size, 0, "{entry:?}");
        assert!(entry.metadata.contains_key(SIZE_UNREADABLE), "{entry:?}");
    }

    /// The C4 guard of `crypt init` on a real FTP session. Its probe was
    /// SIZE, whose `550 No such file` for the missing config came back as a
    /// ServerError: every new vault on FTP or FTPS was refused as
    /// unverified. A config that is there is still refused, and a server
    /// that refuses the listing still says nothing about it.
    #[tokio::test]
    async fn the_overlay_config_probe_reads_a_missing_config_as_absent() {
        use crate::aerocrypt_provider::{probe_overlay_config, OverlayConfigProbe};
        let config = "/vault/.aerocrypt.tsv";

        let (mut provider, _) =
            provider_on_server_with(&["/vault/data.bin"], Quirks::default()).await;
        let probe = probe_overlay_config(&mut provider, config).await;
        assert!(matches!(probe, OverlayConfigProbe::Absent), "{probe:?}");

        let quirks = Quirks {
            list_only: true,
            ..Quirks::default()
        };
        let (mut provider, _) = provider_on_server_with(&["/vault/data.bin"], quirks).await;
        let probe = probe_overlay_config(&mut provider, config).await;
        assert!(matches!(probe, OverlayConfigProbe::Absent), "{probe:?}");

        let (mut provider, _) = provider_on_server_with(&[config], Quirks::default()).await;
        let probe = probe_overlay_config(&mut provider, config).await;
        assert!(matches!(probe, OverlayConfigProbe::Present), "{probe:?}");

        let quirks = Quirks {
            listing_denied: true,
            ..Quirks::default()
        };
        let (mut provider, _) = provider_on_server_with(&[config], quirks).await;
        let probe = probe_overlay_config(&mut provider, config).await;
        assert!(
            matches!(probe, OverlayConfigProbe::Unverified(_)),
            "{probe:?}"
        );

        // No MLST, a bare LIST that hides dotfiles, and `LIST -a` refused:
        // the config is there and no listing can show it. Read as Absent, a
        // new config went out over it.
        let quirks = Quirks {
            list_only: true,
            hides_dotfiles: true,
            list_all_refused: true,
            ..Quirks::default()
        };
        let (mut provider, _) = provider_on_server_with(&[config], quirks).await;
        let probe = probe_overlay_config(&mut provider, config).await;
        assert!(
            matches!(probe, OverlayConfigProbe::Unverified(_)),
            "{probe:?}"
        );
        let refused = crate::aerocrypt_provider::write_new_overlay_config(
            &mut provider,
            "/vault",
            "{}",
            false,
        )
        .await
        .expect_err("the init must not write over a config it cannot see");
        assert!(refused.contains("cannot verify"), "{refused}");
    }

    /// A path under a folder that is not there is missing, also on a server
    /// without MLST that refuses the CWD into the missing folder with the
    /// reply vsftpd gives for a forbidden one. The listing error was passed
    /// on, so every write behind an existence check refused a path in a new
    /// folder as unverified.
    #[tokio::test]
    async fn stat_under_a_missing_folder_is_not_found() {
        let quirks = Quirks {
            list_only: true,
            ..Quirks::default()
        };
        let (mut provider, _) = provider_on_server_with(&["/vault/data.bin"], quirks).await;
        let outcome = provider.stat("/new/sub/file.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::NotFound(_))),
            "{outcome:?}"
        );
        assert!(!provider.exists("/new/sub/file.txt").await.expect("exists"));

        let quirks = Quirks {
            listing_denied: true,
            ..Quirks::default()
        };
        let (mut provider, _) = provider_on_server_with(&["/vault/data.bin"], quirks).await;
        let outcome = provider.stat("/vault/other.bin").await;
        assert!(
            !matches!(outcome, Err(ProviderError::NotFound(_))),
            "a refused listing of a folder that is there says nothing: {outcome:?}"
        );
    }

    /// RNTO onto an existing file replaces it on vsftpd, ProFTPD and
    /// Pure-FTPd: a rename onto `/b.txt` destroyed it and answered Ok.
    #[tokio::test]
    async fn rename_refuses_an_existing_destination_before_rnfr() {
        let (mut provider, log) = provider_on_scripted_server().await;
        let outcome = provider.rename("/a.txt", "/b.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        let seen = log.lock().unwrap().clone();
        assert!(seen.is_empty(), "{seen:?}");
    }

    #[tokio::test]
    async fn rename_onto_a_free_name_sends_rnfr_and_rnto() {
        let (mut provider, log) = provider_on_scripted_server().await;
        provider.rename("/a.txt", "/c.txt").await.expect("rename");
        assert_eq!(*log.lock().unwrap(), ["RNFR /a.txt", "RNTO /c.txt"]);
    }

    /// `replace` keeps what rename did before the look: RNFR/RNTO, which
    /// the server performs over the existing file.
    #[tokio::test]
    async fn replace_renames_over_an_existing_destination() {
        let (mut provider, log) = provider_on_scripted_server().await;
        provider.replace("/a.txt", "/b.txt").await.expect("replace");
        assert_eq!(*log.lock().unwrap(), ["RNFR /a.txt", "RNTO /b.txt"]);
    }

    /// On a case-insensitive server MLST of `/Readme.TXT` finds the source
    /// `/readme.txt` itself, so a rename that only changes the letter case
    /// was refused as AlreadyExists.
    #[tokio::test]
    async fn a_case_only_rename_on_a_case_insensitive_server_goes_through() {
        let quirks = Quirks {
            case_insensitive: true,
            ..Quirks::default()
        };
        let (mut provider, log) = provider_on_server_with(&["/readme.txt"], quirks).await;
        provider
            .rename("/readme.txt", "/Readme.TXT")
            .await
            .expect("a case-only rename");
        assert_eq!(
            *log.lock().unwrap(),
            ["RNFR /readme.txt", "RNTO /Readme.TXT"]
        );
    }

    /// On a case-sensitive server the two spellings are two files, and the
    /// other one is not overwritten.
    #[tokio::test]
    async fn a_case_only_rename_onto_a_distinct_file_is_refused() {
        let (mut provider, log) =
            provider_on_server_with(&["/readme.txt", "/Readme.TXT"], Quirks::default()).await;
        let outcome = provider.rename("/readme.txt", "/Readme.TXT").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        let seen = log.lock().unwrap().clone();
        assert!(seen.is_empty(), "{seen:?}");
    }

    /// In a write-only drop folder the listing is refused, so the look for an
    /// occupied destination can never answer "free": every rename failed. A
    /// look that cannot be made is unknown, not occupied, and the rename goes
    /// out as it did before the look existed.
    #[tokio::test]
    async fn a_refused_listing_does_not_block_the_rename() {
        let quirks = Quirks {
            listing_denied: true,
            ..Quirks::default()
        };
        let (mut provider, log) = provider_on_server_with(&["/a.txt"], quirks).await;
        provider
            .rename("/a.txt", "/c.txt")
            .await
            .expect("the rename goes out");
        assert_eq!(*log.lock().unwrap(), ["RNFR /a.txt", "RNTO /c.txt"]);
    }

    /// On a case-insensitive server that lists with LIST alone, the look
    /// for `/README.txt` reads the parent listing, finds only `readme.txt`,
    /// and answered "free": RNFR/RNTO then replaced `readme.txt`. SIZE asks
    /// the server itself, which finds it under any case.
    #[tokio::test]
    async fn a_list_only_case_insensitive_server_refuses_a_taken_name_of_another_case() {
        let quirks = Quirks {
            case_insensitive: true,
            list_only: true,
            ..Quirks::default()
        };
        let (mut provider, log) = provider_on_server_with(&["/readme.txt", "/a.txt"], quirks).await;
        let outcome = provider.rename("/a.txt", "/README.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        let seen = log.lock().unwrap().clone();
        assert!(seen.is_empty(), "{seen:?}");
    }

    /// Where neither LIST nor SIZE can see the destination, a server that
    /// refuses RNTO onto a taken name says so in its reply; that refusal was
    /// a ServerError (exit 10, retried) instead of AlreadyExists (exit 9).
    #[tokio::test]
    async fn a_taken_name_the_server_reports_on_rnto_is_already_exists() {
        let quirks = Quirks {
            listing_denied: true,
            size_refused: true,
            rnto_refuses_taken: true,
            ..Quirks::default()
        };
        let (mut provider, log) = provider_on_server_with(&["/a.txt", "/b.txt"], quirks).await;
        let outcome = provider.rename("/a.txt", "/b.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        assert_eq!(*log.lock().unwrap(), ["RNFR /a.txt", "RNTO /b.txt"]);
    }

    /// Only a refusal that says the name is taken is AlreadyExists: a reply
    /// saying the source is missing, or a bare "Rename failed", is not.
    #[test]
    fn only_a_reply_saying_the_name_is_taken_reads_as_taken() {
        for taken in [
            "550 Cannot create a file when that file already exists.",
            "553 Rename failed: File exists",
            "550 Destination exists",
        ] {
            assert!(FtpProvider::reply_says_the_name_is_taken(taken), "{taken}");
        }
        for other in [
            "550 Rename failed.",
            "550 No such file or directory",
            "550 File does not exist",
            "550 file not exists",
            "553 Permission denied",
        ] {
            assert!(!FtpProvider::reply_says_the_name_is_taken(other), "{other}");
        }
    }

    /// A dotfile a bare LIST hides, on a server without MLST: `stat` did not
    /// find it in the parent listing, `LIST /d/.env` then answered with the
    /// file's own row, and a non-recursive delete read that as a directory
    /// holding one entry (exit 9) for a plain file. It is found with
    /// `LIST -a` and deleted.
    #[tokio::test]
    async fn a_dotfile_a_bare_list_hides_is_deleted_as_a_file() {
        let quirks = Quirks {
            list_only: true,
            hides_dotfiles: true,
            ..Quirks::default()
        };
        let (mut provider, log) = provider_on_server_with(&["/d/.env", "/d/b.txt"], quirks).await;
        crate::providers::delete_non_recursive(&mut provider, "/d/.env")
            .await
            .expect("a plain file is deleted");
        assert_eq!(*log.lock().unwrap(), ["DELE /d/.env"]);
    }

    /// A server that reads `-a` as a pathname lists the folder named `-a`, and
    /// a same-named dotfile there would pass for the one asked about. With an
    /// entry named `-a` in the bare listing a dot name it does not show is
    /// neither found nor missing; without one, `LIST -a` finds it as before.
    #[tokio::test]
    async fn a_dotfile_lookup_refuses_a_folder_named_dash_a() {
        let quirks = Quirks {
            list_only: true,
            hides_dotfiles: true,
            dash_a_as_path: true,
            ..Quirks::default()
        };
        let (mut provider, _) = provider_on_server_with(&["/d/-a", "/d/-a/.env"], quirks).await;
        let refused = provider.stat("/d/.env").await;
        assert!(
            matches!(&refused, Err(ProviderError::Other(message)) if message.contains("ambiguous")),
            "{refused:?}"
        );
        let quirks = Quirks {
            list_only: true,
            hides_dotfiles: true,
            ..Quirks::default()
        };
        let (mut provider, _) = provider_on_server_with(&["/d/.env", "/d/b.txt"], quirks).await;
        let found = provider
            .stat("/d/.env")
            .await
            .expect("an unambiguous dotfile is found");
        assert_eq!(found.name, ".env");
    }

    /// The same through a backup receipt check, with `-a` a real folder of the
    /// bare listing: an ambiguous receipt is not a file, an unambiguous one is.
    #[tokio::test]
    async fn a_receipt_beside_a_folder_named_dash_a_is_not_accepted() {
        let quirks = Quirks {
            list_only: true,
            hides_dotfiles: true,
            dash_a_as_path: true,
            list_dirs: true,
            ..Quirks::default()
        };
        let (mut provider, _) = provider_on_server_with(&["/d/-a/.env"], quirks).await;
        let refused = crate::sync_backup::provider_receipt_is_file(&mut provider, "/d/.env").await;
        assert!(refused.is_err(), "unknown, not a file: {refused:?}");
        let quirks = Quirks {
            list_only: true,
            hides_dotfiles: true,
            list_dirs: true,
            ..Quirks::default()
        };
        let (mut provider, _) = provider_on_server_with(&["/d/.env", "/d/sub/x.txt"], quirks).await;
        assert!(
            crate::sync_backup::provider_receipt_is_file(&mut provider, "/d/.env")
                .await
                .unwrap()
        );
    }

    /// vsftpd refuses `RMD` of a directory that is not empty with a bare 550
    /// that does not say why, and a bare LIST hides the dotfile that keeps
    /// it: the refusal read as a server error (exit 10). The directory is
    /// looked into with `LIST -a`, and one that holds entries is
    /// `DirectoryNotEmpty` (exit 9), as on the servers that say so.
    #[tokio::test]
    async fn a_bare_rmd_refusal_of_a_directory_holding_a_dotfile_is_not_empty() {
        let quirks = Quirks {
            list_only: true,
            hides_dotfiles: true,
            ..Quirks::default()
        };
        let (mut provider, _) = provider_on_server_with(&["/d/.env", "/e/b.txt"], quirks).await;
        for dir in ["/d", "/e"] {
            let refused = provider.rmdir(dir).await;
            assert!(
                matches!(refused, Err(ProviderError::DirectoryNotEmpty(_))),
                "{dir}: {refused:?}"
            );
        }
    }

    /// A refusal that drops the session (a `553`, a refused data open)
    /// leaves the next transfer to redial, and the redial landed in the login
    /// directory while `current_path` said otherwise: a relative path then
    /// named a file in another directory. The redial goes back to where the
    /// session was.
    #[tokio::test]
    async fn a_redial_after_a_dropped_session_restores_the_directory() {
        let quirks = Quirks {
            list_only: true,
            ..Quirks::default()
        };
        let (mut provider, _) = provider_on_server_with(&["/d/b.txt"], quirks).await;
        provider.cd("/d").await.expect("cd");
        provider.stream = None;
        provider.ensure_connected().await.expect("the redial");
        assert_eq!(provider.current_path, "/d");
        let names: Vec<String> = provider
            .list("")
            .await
            .expect("list")
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, ["b.txt"], "a relative listing reads /d");
    }

    /// When the redial cannot go back to the session's folder, the fresh
    /// session stood connected in the login directory: the first relative
    /// upload reported the failed restore, and the second found the session
    /// connected and sent its `STOR` to the login directory. A failed restore
    /// drops the session and keeps the folder the caller left, whichever of
    /// the three redials ran it: no transfer runs and no redial tries that
    /// folder again, a relative `cd` names nothing, and a `cd` to an absolute
    /// folder or a `cd_up` opens a session there, after which a relative
    /// upload is stored in that folder.
    #[tokio::test]
    async fn a_redial_that_cannot_restore_the_folder_stores_nothing_elsewhere() {
        let directory = tempfile::tempdir().unwrap();
        let local = directory.path().join("x.txt");
        std::fs::write(&local, b"abc").unwrap();
        let local = local.to_str().unwrap();
        let quirks = Quirks {
            list_only: true,
            log_commands: true,
            ..Quirks::default()
        };
        for route in [
            "ensure_connected",
            "redial_if_a_reply_is_pending",
            "reconnect_after_data_error",
        ] {
            let (mut provider, log) =
                provider_on_server_with(&["/d/b.txt", "/e/c.txt"], quirks).await;
            provider.cd("/d").await.expect("cd");
            // The folder goes away, so the redial's `CWD /d` is refused.
            provider.delete("/d/b.txt").await.expect("delete");
            let failed = match route {
                "ensure_connected" => {
                    provider.stream = None;
                    provider.upload(local, "x.txt", None).await
                }
                "redial_if_a_reply_is_pending" => {
                    provider.abandoned_command.store(true, Ordering::Relaxed);
                    provider.list("/e").await.map(|_| ())
                }
                _ => {
                    let lost = ProviderError::ConnectionFailed("reset".to_string());
                    provider
                        .reconnect_after_data_error("LIST", "/e", &lost)
                        .await
                }
            };
            assert!(failed.is_err(), "{route}: {failed:?}");
            assert!(!provider.is_connected(), "{route}: the session was kept");
            assert_eq!(provider.current_path, "/d", "{route}");
            log.lock().unwrap().clear();
            for target in ["x.txt", "/x.txt"] {
                let outcome = tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    provider.upload(local, target, None),
                )
                .await
                .expect("the upload answers");
                assert!(
                    matches!(outcome, Err(ProviderError::NotConnected)),
                    "{route}, {target}: {outcome:?}"
                );
            }
            assert!(provider.cd("e").await.is_err(), "{route}: a relative cd");
            assert!(
                log.lock().unwrap().is_empty(),
                "{route}: nothing reaches the server before a cd: {:?}",
                log.lock().unwrap()
            );
            // The way out: an absolute folder, or the parent of the lost one.
            if route == "reconnect_after_data_error" {
                provider.cd_up().await.expect("cd_up");
            } else {
                provider.cd("/").await.expect("cd /");
            }
            assert_eq!(provider.current_path, "/", "{route}");
            assert!(provider.is_connected(), "{route}");
            provider
                .upload(local, "x.txt", None)
                .await
                .expect("a relative upload after the cd");
            let sent = log.lock().unwrap().clone();
            assert!(
                sent.contains(&"STOR x.txt".to_string()),
                "{route}: {sent:?}"
            );
            assert!(!sent.contains(&"CWD /d".to_string()), "{route}: {sent:?}");
        }
    }

    /// A provider standing in `/d`, whose range read of `b.txt` ended as
    /// `retr_end` says and closed the session.
    async fn session_closed_by_a_range_read(
        retr_end: RetrEnd,
    ) -> (FtpProvider, Arc<Mutex<Vec<String>>>) {
        let quirks = Quirks {
            list_only: true,
            log_commands: true,
            retr_end: Some(retr_end),
            ..Quirks::default()
        };
        let (mut provider, log) = provider_on_server_with(&["/a.txt", "/d/b.txt"], quirks).await;
        provider.cd("/d").await.expect("cd");
        let read = tokio::time::timeout(
            EARLY_STOP_BUDGET + std::time::Duration::from_secs(5),
            provider.read_range("b.txt", 0, 8),
        )
        .await
        .expect("the read must end");
        match retr_end {
            RetrEnd::EarlyCloseAnswered | RetrEnd::EarlyCloseSilent => {
                assert_eq!(read.expect("the range is whole"), vec![b'x'; 8]);
            }
            RetrEnd::CutShort | RetrEnd::Refused => {
                assert!(read.is_err(), "{retr_end:?}: {read:?}");
            }
        }
        assert!(
            !provider.is_connected(),
            "{retr_end:?}: the session was kept, and the test shows nothing"
        );
        log.lock().unwrap().clear();
        (provider, log)
    }

    /// The check of a resumed upload reads a range at the start of the file
    /// and one near its end, and each closes the session when the server
    /// answers the early close with `426`. `list` and `mkdir` do not dial by
    /// themselves, so the file panel stayed on its old rows with "Not
    /// connected to server". They run on a new session, in the same folder,
    /// however the read closed the old one.
    #[tokio::test]
    async fn a_range_read_that_closed_the_session_leaves_the_folder_usable() {
        for retr_end in [
            RetrEnd::EarlyCloseAnswered,
            RetrEnd::EarlyCloseSilent,
            RetrEnd::CutShort,
            RetrEnd::Refused,
        ] {
            let (mut listing, _) = session_closed_by_a_range_read(retr_end).await;
            let entries = listing
                .list(".")
                .await
                .unwrap_or_else(|err| panic!("{retr_end:?}: the listing failed: {err}"));
            let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
            assert_eq!(names, ["b.txt"], "{retr_end:?}");
            assert_eq!(listing.current_path, "/d", "{retr_end:?}");

            let (mut creating, log) = session_closed_by_a_range_read(retr_end).await;
            creating
                .mkdir("new")
                .await
                .unwrap_or_else(|err| panic!("{retr_end:?}: the mkdir failed: {err}"));
            let log = log.lock().unwrap();
            assert!(
                log.contains(&"created /d/new".to_string()),
                "{retr_end:?}: {log:?}"
            );
        }
    }

    /// A session the user closes after such a read stays closed: no later
    /// command opens it again.
    #[tokio::test]
    async fn a_disconnect_after_a_range_read_closed_the_session_is_final() {
        let (mut provider, log) = session_closed_by_a_range_read(RetrEnd::EarlyCloseAnswered).await;
        provider.disconnect().await.expect("disconnect");
        let listed = provider.list(".").await;
        assert!(
            matches!(listed, Err(ProviderError::NotConnected)),
            "{listed:?}"
        );
        let created = provider.mkdir("new").await;
        assert!(
            matches!(created, Err(ProviderError::NotConnected)),
            "{created:?}"
        );
        let log = log.lock().unwrap();
        assert!(
            !log.iter().any(|line| line.starts_with("USER")),
            "the closed session was opened again: {log:?}"
        );
    }

    /// A redial cancelled while it returned to the session's folder (the
    /// caller dropped the transfer during that `CWD`) had already let
    /// `connect` record the login folder: the next relative upload redialled
    /// "back" to the login folder and stored there. The folder stays owed
    /// until the session stands in it, so the next upload returns to `/d`
    /// first and stores there.
    #[tokio::test]
    async fn a_redial_cancelled_on_its_way_back_still_owes_the_folder() {
        let directory = tempfile::tempdir().unwrap();
        let local = directory.path().join("x.txt");
        std::fs::write(&local, b"abc").unwrap();
        let local = local.to_str().unwrap();
        let quirks = Quirks {
            list_only: true,
            log_commands: true,
            ..Quirks::default()
        };
        let (mut provider, log, files) =
            provider_on_server_holding(&["/d/b.txt"], quirks, None).await;
        provider.cd("/d").await.expect("cd");
        provider.stream = None;
        files.lock().unwrap().push("!stall CWD /d".to_string());
        log.lock().unwrap().clear();
        let cancelled = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            provider.upload(local, "x.txt", None),
        )
        .await;
        assert!(
            cancelled.is_err(),
            "the way back was answered: {cancelled:?}"
        );
        assert!(
            log.lock().unwrap().contains(&"CWD /d".to_string()),
            "the cancel did not land on the way back: {:?}",
            log.lock().unwrap()
        );
        provider
            .upload(local, "x.txt", None)
            .await
            .expect("the upload after the cancel");
        let sent = log.lock().unwrap().clone();
        let stored = sent.iter().position(|c| c == "STOR x.txt").expect("a STOR");
        assert_eq!(
            sent[..stored].iter().rev().find(|c| c.starts_with("CWD")),
            Some(&"CWD /d".to_string()),
            "{sent:?}"
        );
        let held = files.lock().unwrap().clone();
        assert!(held.contains(&"/d/x.txt".to_string()), "{held:?}");
        assert!(!held.contains(&"/x.txt".to_string()), "{held:?}");
        assert_eq!(provider.current_path, "/d");

        // Once the session stands in its folder nothing is owed: a later
        // redial returns to the folder recorded since.
        provider.cd("/").await.expect("cd /");
        provider.stream = None;
        provider
            .upload(local, "y.txt", None)
            .await
            .expect("an upload after a later drop");
        assert!(files.lock().unwrap().contains(&"/y.txt".to_string()));

        // An explicit disconnect forgets what a cancelled redial owed: the
        // session that connects next records its own folder.
        provider.cd("/d").await.expect("cd /d");
        provider.stream = None;
        files.lock().unwrap().push("!stall CWD /d".to_string());
        let cancelled = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            provider.upload(local, "z.txt", None),
        )
        .await;
        assert!(
            cancelled.is_err(),
            "the way back was answered: {cancelled:?}"
        );
        provider.disconnect().await.expect("disconnect");
        provider.connect().await.expect("connect");
        provider.stream = None;
        provider
            .upload(local, "z.txt", None)
            .await
            .expect("an upload after the reconnect");
        let held = files.lock().unwrap().clone();
        assert!(held.contains(&"/z.txt".to_string()), "{held:?}");
        assert!(!held.contains(&"/d/z.txt".to_string()), "{held:?}");
    }

    /// The other cancels of a redial. During its `connect` (the login never
    /// answered): the folder is still recorded and still owed, and the next
    /// upload stores there. Two in a row on the way back: the second redial
    /// restores the folder the first owed, not the login folder the first
    /// left recorded. And a `cd` that succeeds is the caller's folder: a
    /// folder owed before it is not restored over it.
    #[tokio::test]
    async fn every_cancelled_redial_still_returns_to_the_folder_the_caller_chose() {
        let directory = tempfile::tempdir().unwrap();
        let local = directory.path().join("x.txt");
        std::fs::write(&local, b"abc").unwrap();
        let local = local.to_str().unwrap();
        let quirks = Quirks {
            list_only: true,
            log_commands: true,
            ..Quirks::default()
        };
        let (mut provider, _log, files) =
            provider_on_server_holding(&["/d/b.txt", "/e/c.txt"], quirks, None).await;
        async fn cancel(provider: &mut FtpProvider, local: &str) -> bool {
            let upload = provider.upload(local, "a.txt", None);
            tokio::time::timeout(std::time::Duration::from_millis(500), upload)
                .await
                .is_err()
        }
        provider.cd("/d").await.expect("cd");

        // During the redial's connect.
        provider.stream = None;
        files.lock().unwrap().push("!stall USER".to_string());
        assert!(cancel(&mut provider, local).await, "the login was answered");
        assert_eq!(provider.current_path, "/d");
        provider
            .upload(local, "x1.txt", None)
            .await
            .expect("an upload after a cancelled connect");
        assert!(files.lock().unwrap().contains(&"/d/x1.txt".to_string()));

        // Two in a row on the way back.
        provider.stream = None;
        for _ in 0..2 {
            files.lock().unwrap().push("!stall CWD /d".to_string());
            assert!(
                cancel(&mut provider, local).await,
                "the way back was answered"
            );
        }
        provider
            .upload(local, "x2.txt", None)
            .await
            .expect("an upload after two cancels");
        let held = files.lock().unwrap().clone();
        assert!(held.contains(&"/d/x2.txt".to_string()), "{held:?}");
        assert!(!held.contains(&"/x2.txt".to_string()), "{held:?}");

        // A cd that succeeds while a folder is owed.
        provider.owed_folder = Some("/d".to_string());
        provider.cd("/e").await.expect("cd /e");
        provider.stream = None;
        provider
            .upload(local, "x3.txt", None)
            .await
            .expect("an upload after the cd");
        let held = files.lock().unwrap().clone();
        assert!(held.contains(&"/e/x3.txt".to_string()), "{held:?}");
        assert!(!held.contains(&"/d/x3.txt".to_string()), "{held:?}");
    }

    /// A stat of a dotfile enters its folder for a hidden listing. Cancelled
    /// during that `LIST -a`, or with both the listing and the way back
    /// refused, it used to leave the next redial returning to that folder (or
    /// no redial at all), so a relative delete from `/home/u` removed
    /// `/d/x.txt`. The folder it left stays owed until the session stands in
    /// it again: the delete removes `/home/u/x.txt`.
    #[tokio::test]
    async fn a_hidden_listing_cancelled_or_unrestored_never_leaves_the_session_in_its_folder() {
        // Every case runs, so a failure names each one that went wrong.
        let mut wrong = Vec::new();
        for refused in [false, true] {
            let quirks = Quirks {
                list_only: true,
                hides_dotfiles: true,
                list_all_refused: refused,
                login_dir: Some("/home/u"),
                ..Quirks::default()
            };
            let (mut provider, _log, files) =
                provider_on_server_holding(&["/home/u/x.txt", "/d/x.txt", "/d/.env"], quirks, None)
                    .await;
            assert_eq!(provider.current_path, "/home/u");
            if refused {
                files
                    .lock()
                    .unwrap()
                    .push("!refuse CWD /home/u".to_string());
                assert!(provider.stat("/d/.env").await.is_err(), "both refused");
            } else {
                files.lock().unwrap().push("!stall LIST -a".to_string());
                let cancelled = tokio::time::timeout(
                    std::time::Duration::from_millis(500),
                    provider.stat("/d/.env"),
                )
                .await;
                assert!(cancelled.is_err(), "the hidden listing was answered");
            }
            provider
                .delete("x.txt")
                .await
                .expect("a relative delete after the stat");
            let held = files.lock().unwrap().clone();
            if !held.contains(&"/d/x.txt".to_string())
                || held.contains(&"/home/u/x.txt".to_string())
            {
                let case = if refused { "unrestored" } else { "cancelled" };
                wrong.push(format!("{case}: {held:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A server that stores the upload and ends it with an unexpected `200`
    /// has the bytes already: the upload is not sent a second time, which
    /// could replace a change made after the first one landed.
    #[tokio::test]
    async fn an_upload_ended_by_an_unexpected_positive_reply_is_sent_once() {
        let directory = tempfile::tempdir().unwrap();
        let local = directory.path().join("x.txt");
        std::fs::write(&local, b"abc").unwrap();
        let quirks = Quirks {
            list_only: true,
            log_commands: true,
            stor_ends_with_200: true,
            ..Quirks::default()
        };
        let (mut provider, log, files) = provider_on_server_holding(&[], quirks, None).await;
        let outcome = provider
            .upload(local.to_str().unwrap(), "/up.txt", None)
            .await;
        assert!(outcome.is_err(), "{outcome:?}");
        let stors = log
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.starts_with("STOR"))
            .count();
        assert_eq!(stors, 1, "{:?}", log.lock().unwrap());
        assert!(files.lock().unwrap().contains(&"/up.txt".to_string()));
    }

    /// CodeRabbit 4580537998: a server that stores the upload and sends a
    /// malformed completion line makes suppaftp return `BadResponse` ("Response
    /// contains an invalid syntax"). `transfer_verdict_error` preserves the
    /// post-data phase for every finalization failure, so `upload` sends
    /// `STOR` once instead of reconnecting and overwriting the file.
    #[tokio::test]
    async fn an_upload_ended_by_a_malformed_completion_reply_is_sent_once() {
        let directory = tempfile::tempdir().unwrap();
        let local = directory.path().join("x.txt");
        std::fs::write(&local, b"abc").unwrap();
        let quirks = Quirks {
            list_only: true,
            log_commands: true,
            stor_ends_with_malformed_reply: true,
            ..Quirks::default()
        };
        let (mut provider, log, files) = provider_on_server_holding(&[], quirks, None).await;
        let outcome = provider
            .upload(local.to_str().unwrap(), "/up.txt", None)
            .await;
        assert!(outcome.is_err(), "{outcome:?}");
        let stors = log
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.starts_with("STOR"))
            .count();
        assert_eq!(stors, 1, "{:?}", log.lock().unwrap());
        assert!(files.lock().unwrap().contains(&"/up.txt".to_string()));
    }

    /// The same upload through the transfer executor the queue runs: the
    /// typed error loses the phase there (`TransferError::from_provider`), so
    /// the executor must not replay it either. It makes one attempt, and its
    /// failure is never retried, whatever class the final reply gets.
    #[tokio::test]
    async fn an_upload_ended_by_an_unexpected_positive_reply_is_sent_once_by_the_executor() {
        use crate::transfer_orchestrator::TransferExecutor;
        let directory = tempfile::tempdir().unwrap();
        let local = directory.path().join("x.txt");
        std::fs::write(&local, b"abc").unwrap();
        let quirks = Quirks {
            list_only: true,
            log_commands: true,
            stor_ends_with_200: true,
            ..Quirks::default()
        };
        let (provider, log, _files) = provider_on_server_holding(&[], quirks, None).await;
        let executor = crate::provider_transfer_executor::ProviderUploadExecutor::new(
            Arc::new(crate::transfer_event_sink::NoopTransferSink),
            Arc::new(tokio::sync::Mutex::new(Some(
                Box::new(provider) as Box<dyn StorageProvider>
            ))),
            crate::transfer_settings::ResolvedTransferSettings {
                requested_max_concurrent: 1,
                max_concurrent: 1,
                retry_count: 3,
                timeout_seconds: 30,
                download_segments: crate::transfer_settings::ResolvedDownloadSegments::explicit(1),
                sftp_download_preset: None,
            },
            None,
            tokio_util::sync::CancellationToken::new(),
            crate::provider_transfer_executor::ProviderExecutorSessionModel::LockedSingle {
                provider_type: Some(ProviderType::Ftp),
            },
            crate::transfer_dag::TransferCapabilities::default(),
        );
        let outcome = executor
            .execute(crate::transfer_domain::TransferEntry {
                id: "up".to_string(),
                display_name: "up.txt".to_string(),
                remote_path: "/up.txt".to_string(),
                local_path: local.to_string_lossy().into_owned(),
                size: 3,
                modified: None,
            })
            .await;
        let crate::transfer_domain::TransferOutcome::Failed(failure) = outcome else {
            panic!("a final 200 after the data is not a success: {outcome:?}");
        };
        let stors = log
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.starts_with("STOR"))
            .count();
        assert_eq!(stors, 1, "{:?}", log.lock().unwrap());
        assert!(!failure.retryable, "{failure:?}");
        assert_eq!(
            failure.to_transfer_error().retry,
            crate::transfer_dag::RetryDirective::Never
        );
        assert_eq!(executor.take_transfer_attempts("up"), Some(1));
    }

    /// The way out of a lost folder, cancelled after its `connect` and
    /// before its `CWD` was answered, left a session in the login folder
    /// that no longer counted as lost: a relative upload stored there. The
    /// lost folder stays owed until the target is entered, so that upload
    /// is closed back into the lost state and stores nothing, and the next
    /// `cd` to an absolute folder still gets out.
    #[tokio::test]
    async fn a_way_out_cancelled_before_its_folder_leaves_the_folder_lost() {
        let directory = tempfile::tempdir().unwrap();
        let local = directory.path().join("x.txt");
        std::fs::write(&local, b"abc").unwrap();
        let local = local.to_str().unwrap();
        let quirks = Quirks {
            list_only: true,
            log_commands: true,
            ..Quirks::default()
        };
        let (mut provider, log, files) =
            provider_on_server_holding(&["/d/b.txt", "/e/c.txt"], quirks, None).await;
        provider.cd("/d").await.expect("cd");
        provider.delete("/d/b.txt").await.expect("delete");
        provider.stream = None;
        assert!(provider.upload(local, "x.txt", None).await.is_err());
        assert!(!provider.is_connected(), "the restore left a session");
        files.lock().unwrap().push("!stall CWD /e".to_string());
        let cancelled =
            tokio::time::timeout(std::time::Duration::from_millis(500), provider.cd("/e")).await;
        assert!(
            cancelled.is_err(),
            "the way out was answered: {cancelled:?}"
        );
        log.lock().unwrap().clear();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            provider.upload(local, "x.txt", None),
        )
        .await
        .expect("the upload answers");
        assert!(outcome.is_err(), "{outcome:?}");
        let sent = log.lock().unwrap().clone();
        assert!(!sent.iter().any(|c| c.starts_with("STOR")), "{sent:?}");
        assert!(!files.lock().unwrap().contains(&"/x.txt".to_string()));
        assert!(!provider.is_connected(), "the session was kept");
        assert_eq!(provider.current_path, "/d");
        provider.cd("/e").await.expect("the way out");
        assert_eq!(provider.current_path, "/e");
    }

    /// A server that reports relative folders (`home/u`): a `cd docs` whose
    /// `PWD` fails is not undone with `CWD home/u`, which from
    /// `/home/u/docs` enters `/home/u/docs/home/u`; the session is closed as
    /// lost, and a relative upload stores nothing anywhere.
    #[tokio::test]
    async fn a_relative_recorded_folder_is_never_entered_again() {
        let directory = tempfile::tempdir().unwrap();
        let local = directory.path().join("x.txt");
        std::fs::write(&local, b"abc").unwrap();
        let local = local.to_str().unwrap();
        let quirks = Quirks {
            login_dir: Some("/home/u"),
            relative_pwd: true,
            log_commands: true,
            ..Quirks::default()
        };
        let (mut provider, log, files) = provider_on_server_holding(
            &["/home/u/docs/home/u/a.txt", "!refuse PWD in /home/u/docs"],
            quirks,
            None,
        )
        .await;
        assert_eq!(provider.current_path, "home/u");
        assert!(provider.cd("docs").await.is_err());
        let sent = log.lock().unwrap().clone();
        assert!(
            !sent.iter().any(|c| c == "CWD home/u"),
            "the relative folder was entered again: {sent:?}"
        );
        assert!(!provider.is_connected(), "the session was kept");
        let outcome = provider.upload(local, "x.txt", None).await;
        assert!(outcome.is_err(), "{outcome:?}");
        assert!(
            !files.lock().unwrap().iter().any(|f| f.ends_with("/x.txt")),
            "{:?}",
            files.lock().unwrap()
        );
        log.lock().unwrap().clear();
        assert!(
            provider.cd_up().await.is_err(),
            "a relative parent was entered"
        );
        assert!(
            log.lock().unwrap().is_empty(),
            "a session was opened for a relative parent: {:?}",
            log.lock().unwrap()
        );
        provider.cd("/home/u").await.expect("the way out");
        assert_eq!(provider.current_path, "home/u");
    }

    /// A single-step relative folder (`docs`) has no known parent: Up from
    /// it when it is lost opens no session at the server root, and the
    /// refusal names no folder.
    #[tokio::test]
    async fn up_from_a_lost_single_step_relative_folder_enters_nothing() {
        let quirks = Quirks {
            login_dir: Some("/docs"),
            relative_pwd: true,
            log_commands: true,
            ..Quirks::default()
        };
        let (mut provider, log, _files) =
            provider_on_server_holding(&["/docs/a/b.txt", "!refuse PWD in /docs/a"], quirks, None)
                .await;
        assert_eq!(provider.current_path, "docs");
        let refused = provider.cd("a").await.unwrap_err().to_string();
        assert!(!provider.is_connected(), "the session was kept");
        assert!(!refused.contains("docs"), "{refused}");
        log.lock().unwrap().clear();
        let up = provider.cd_up().await.unwrap_err().to_string();
        assert!(!up.contains("docs"), "{up}");
        assert!(
            log.lock().unwrap().is_empty(),
            "a session was opened for a guessed parent: {:?}",
            log.lock().unwrap()
        );
        let relative = provider.cd("x").await.unwrap_err().to_string();
        assert!(!relative.contains("docs"), "{relative}");
        assert_eq!(provider.current_path, "docs");
    }

    /// A folder transfer walks its tree with `cd` and then returns to the
    /// folder `pwd` reported before. Reported relative (`docs`), that folder
    /// names `/docs/a/docs` from the scanned `/docs/a`: the session is closed
    /// as lost there instead, no command runs until an absolute `cd`, and the
    /// refusal names no folder.
    #[tokio::test]
    async fn returning_to_a_relative_folder_after_a_scan_enters_no_folder_of_that_name() {
        let quirks = Quirks {
            login_dir: Some("/docs"),
            relative_pwd: true,
            log_commands: true,
            ..Quirks::default()
        };
        let (mut provider, log, _files) =
            provider_on_server_holding(&["/docs/a/docs/trap.txt", "/docs/b.txt"], quirks, None)
                .await;
        let before = provider.pwd().await.unwrap();
        assert_eq!(before, "docs");
        provider.cd("/docs/a").await.unwrap();

        let refused = provider
            .return_to_folder(&before)
            .await
            .unwrap_err()
            .to_string();
        assert!(!refused.contains("docs"), "{refused}");
        assert!(
            !provider.is_connected(),
            "the session was kept in the scanned folder"
        );
        assert_eq!(provider.current_path, "docs");

        log.lock().unwrap().clear();
        let relative = provider.cd("x").await.unwrap_err().to_string();
        assert!(!relative.contains("docs"), "{relative}");
        assert!(
            log.lock().unwrap().is_empty(),
            "a command ran while the folder was lost: {:?}",
            log.lock().unwrap()
        );
        provider.cd("/docs").await.unwrap();
        assert!(provider.is_connected());
        let names: Vec<String> = provider
            .list(".")
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert!(names.contains(&"b.txt".to_string()), "{names:?}");
    }

    /// A return dropped during its `CWD` still owes the folder: the next
    /// relative upload redials to `/shown` and stores there, not in the
    /// scanned `/tree` the session stood in.
    #[tokio::test]
    async fn a_return_dropped_during_its_cwd_still_owes_the_folder() {
        let directory = tempfile::tempdir().unwrap();
        let local = directory.path().join("c.txt");
        std::fs::write(&local, b"abc").unwrap();
        let local = local.to_str().unwrap();
        let (mut provider, _log, files) = provider_on_server_holding(
            &["/shown/a.txt", "/tree/b.txt"],
            Quirks {
                login_dir: Some("/shown"),
                log_commands: true,
                ..Quirks::default()
            },
            None,
        )
        .await;
        let before = provider.pwd().await.unwrap();
        provider.cd("/tree").await.unwrap();
        files.lock().unwrap().push("!stall CWD /shown".to_string());
        let dropped = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            provider.return_to_folder(&before),
        )
        .await;
        assert!(dropped.is_err(), "the return was answered: {dropped:?}");
        provider
            .upload(local, "c.txt", None)
            .await
            .expect("the upload after the dropped return");
        let held = files.lock().unwrap().clone();
        assert!(held.contains(&"/shown/c.txt".to_string()), "{held:?}");
        assert!(!held.contains(&"/tree/c.txt".to_string()), "{held:?}");
    }

    /// A refused return (the folder went away during the scan) leaves the
    /// session lost in `/shown`, not usable in the scanned `/tree`: two
    /// relative uploads store nothing.
    #[tokio::test]
    async fn a_refused_return_leaves_no_session_in_the_scanned_folder() {
        let directory = tempfile::tempdir().unwrap();
        let local = directory.path().join("c.txt");
        std::fs::write(&local, b"abc").unwrap();
        let local = local.to_str().unwrap();
        let (mut provider, log, files) = provider_on_server_holding(
            &["/shown/a.txt", "/tree/b.txt"],
            Quirks {
                login_dir: Some("/shown"),
                log_commands: true,
                ..Quirks::default()
            },
            None,
        )
        .await;
        let before = provider.pwd().await.unwrap();
        provider.cd("/tree").await.unwrap();
        files.lock().unwrap().push("!refuse CWD /shown".to_string());
        assert!(provider.return_to_folder(&before).await.is_err());
        assert!(!provider.is_connected(), "the session was kept in /tree");
        assert_eq!(provider.current_path, "/shown");
        for _ in 0..2 {
            assert!(provider.upload(local, "c.txt", None).await.is_err());
        }
        let sent = log.lock().unwrap().clone();
        assert!(!sent.iter().any(|c| c.starts_with("STOR")), "{sent:?}");
        let held = files.lock().unwrap().clone();
        assert!(!held.contains(&"/tree/c.txt".to_string()), "{held:?}");
    }

    /// An absolute folder is entered again as `cd` enters it.
    #[tokio::test]
    async fn returning_to_an_absolute_folder_after_a_scan_enters_it() {
        let (mut provider, _log, _files) = provider_on_server_holding(
            &["/docs/a/x.txt", "/docs/b.txt"],
            Quirks {
                login_dir: Some("/docs"),
                ..Quirks::default()
            },
            None,
        )
        .await;
        let before = provider.pwd().await.unwrap();
        assert_eq!(before, "/docs");
        provider.cd("/docs/a").await.unwrap();
        provider.return_to_folder(&before).await.unwrap();
        assert!(provider.is_connected());
        assert_eq!(provider.pwd().await.unwrap(), "/docs");
    }

    /// Every redial returns to the folder it left only when that folder
    /// names one folder: a relative one (`home/u/docs`) is not entered from
    /// the login folder, where it names `/home/u/home/u/docs`.
    #[tokio::test]
    async fn a_redial_never_enters_a_relative_folder() {
        let directory = tempfile::tempdir().unwrap();
        let local = directory.path().join("x.txt");
        std::fs::write(&local, b"abc").unwrap();
        let local = local.to_str().unwrap();
        let quirks = Quirks {
            login_dir: Some("/home/u"),
            relative_pwd: true,
            log_commands: true,
            ..Quirks::default()
        };
        let (mut provider, log, files) = provider_on_server_holding(
            &["/home/u/docs/a.txt", "/home/u/home/u/docs/b.txt"],
            quirks,
            None,
        )
        .await;
        provider.cd("/home/u/docs").await.expect("cd");
        assert_eq!(provider.current_path, "home/u/docs");
        provider.stream = None;
        log.lock().unwrap().clear();
        let outcome = provider.upload(local, "x.txt", None).await;
        assert!(outcome.is_err(), "{outcome:?}");
        let sent = log.lock().unwrap().clone();
        assert!(
            !sent
                .iter()
                .any(|c| c.starts_with("CWD") || c.starts_with("STOR")),
            "{sent:?}"
        );
        assert!(
            !files.lock().unwrap().iter().any(|f| f.ends_with("/x.txt")),
            "{:?}",
            files.lock().unwrap()
        );
        assert!(!provider.is_connected(), "the session was kept");
        provider.cd("/home/u/docs").await.expect("the way out");
        provider.upload(local, "x.txt", None).await.expect("upload");
        assert!(files
            .lock()
            .unwrap()
            .contains(&"/home/u/docs/x.txt".to_string()));
    }

    #[tokio::test]
    async fn a_refused_listing_still_refuses_a_file_that_size_finds() {
        let quirks = Quirks {
            listing_denied: true,
            ..Quirks::default()
        };
        let (mut provider, log) = provider_on_server_with(&["/a.txt", "/b.txt"], quirks).await;
        let outcome = provider.rename("/a.txt", "/b.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        let seen = log.lock().unwrap().clone();
        assert!(seen.is_empty(), "{seen:?}");
    }
}

#[cfg(test)]
mod hash_negotiation_tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    /// Digests of `hello world`, one per algorithm, so a digest computed with
    /// the wrong algorithm cannot pass for the one that was asked for.
    const DIGESTS: &[(&str, &str)] = &[
        ("MD5", "5eb63bbbe01eeed093cb22bb8f5acdc3"),
        ("SHA-1", "2aae6c35c94fcfb415dbe95f408b9ce91ee846ed"),
        (
            "SHA-256",
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9",
        ),
        (
            "SHA-512",
            "309ecc489c12d6eb4cc40f50c902f2b4d0ed77ee511a7c7a9bcd3ca86d4cd86f989dd35bc5ff499670da34255b45b0cfd830e81f605dcf7dc5542e93ae9cd76f",
        ),
        ("CRC32", "0d4a1185"),
    ];

    /// Every command line the scripted server received, in order.
    type CommandLog = Arc<Mutex<Vec<String>>>;

    fn digest(label: &str) -> &'static str {
        DIGESTS
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(label))
            .map(|(_, hex)| *hex)
            .expect("a digest for every algorithm the script offers")
    }

    /// What the scripted server advertises and how it answers.
    #[derive(Clone, Copy)]
    struct Script {
        /// FEAT lines, verbatim.
        feat: &'static [&'static str],
        /// What `OPTS HASH` accepts.
        hash_algos: &'static [&'static str],
        /// What `HASH` uses before any `OPTS HASH`.
        selected: &'static str,
        /// The code the legacy verbs answer with: `250` for ProFTPD's
        /// mod_digest and Serv-U, `213` for others.
        legacy_code: &'static str,
    }

    const HASH_SERVER: Script = Script {
        feat: &["HASH SHA-1;SHA-256*;MD5"],
        hash_algos: &["SHA-1", "SHA-256", "MD5"],
        selected: "SHA-256",
        legacy_code: "250",
    };

    /// One scripted control connection speaking draft-bryan-ftp-hash.
    /// `OPTS HASH <algo>` selects one of the script's algorithms and answers
    /// `501` for anything else; `HASH <path>` answers in the draft's shape,
    /// `213 <algo> <range> <hex> <path>`, with whichever algorithm is
    /// selected. The legacy verbs answer `<code> <HEX>`. Every command line
    /// is logged, so a test can read the conversation.
    async fn serve(stream: TcpStream, script: Script, log: CommandLog) {
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        if write.write_all(b"220 ready\r\n").await.is_err() {
            return;
        }
        let mut selected = script.selected;
        loop {
            let line = match lines.next_line().await {
                Ok(Some(line)) => line,
                _ => return,
            };
            log.lock().unwrap().push(line.clone());
            let (cmd, argument) = line.split_once(' ').unwrap_or((line.as_str(), ""));
            let legacy = |label: &str| {
                format!(
                    "{} {}\r\n",
                    script.legacy_code,
                    digest(label).to_ascii_uppercase()
                )
            };
            let reply = match cmd.to_ascii_uppercase().as_str() {
                "USER" => "331 password please\r\n".to_string(),
                "PASS" => "230 logged in\r\n".to_string(),
                "PWD" => "257 \"/\" is current\r\n".to_string(),
                "FEAT" => {
                    let mut reply = "211-Features:\r\n".to_string();
                    for line in script.feat {
                        reply.push_str(&format!(" {line}\r\n"));
                    }
                    reply.push_str("211 End\r\n");
                    reply
                }
                "OPTS" => match argument.split_once(' ') {
                    Some((option, algo)) if option.eq_ignore_ascii_case("HASH") => match script
                        .hash_algos
                        .iter()
                        .find(|a| a.eq_ignore_ascii_case(algo))
                    {
                        Some(found) => {
                            selected = found;
                            format!("200 {found}\r\n")
                        }
                        None => "501 Unknown algorithm\r\n".to_string(),
                    },
                    _ => "200 ok\r\n".to_string(),
                },
                "HASH" => format!("213 {selected} 0-10 {} {argument}\r\n", digest(selected)),
                "XMD5" => legacy("MD5"),
                "XSHA1" => legacy("SHA-1"),
                "XCRC" => legacy("CRC32"),
                "QUIT" => {
                    let _ = write.write_all(b"221 bye\r\n").await;
                    return;
                }
                _ => "200 ok\r\n".to_string(),
            };
            if write.write_all(reply.as_bytes()).await.is_err() {
                return;
            }
        }
    }

    /// Connect a provider to a fresh scripted server. The log is returned
    /// cleared of the login exchange, so it holds only what the test caused.
    async fn connected(script: Script) -> (FtpProvider, CommandLog, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let server_log = Arc::clone(&log);
        let server = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                serve(stream, script, server_log).await;
            }
        });
        let mut provider = FtpProvider::new(FtpConfig {
            host: "127.0.0.1".to_string(),
            port: addr.port(),
            username: "u".to_string(),
            password: "p".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: false,
            initial_path: None,
            trust_pasv_address: false,
        });
        provider
            .connect()
            .await
            .expect("the scripted server accepts the login");
        log.lock().unwrap().clear();
        (provider, log, server)
    }

    async fn finish(mut provider: FtpProvider, server: tokio::task::JoinHandle<()>) {
        let _ = provider.disconnect().await;
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .expect("the scripted server ends when the client hangs up")
            .unwrap();
    }

    fn digest_commands(log: &CommandLog) -> Vec<String> {
        log.lock()
            .unwrap()
            .iter()
            .filter(|line| {
                let upper = line.to_ascii_uppercase();
                upper.starts_with("OPTS HASH")
                    || upper.starts_with("HASH ")
                    || upper.starts_with('X')
            })
            .cloned()
            .collect()
    }

    /// The reply to `HASH` starts with its status code. Read as the first
    /// field it became the algorithm, and the range became the digest, so a
    /// server answering in the draft's own shape produced `{"213": "0-10"}`
    /// and no algorithm at all, not even the one the server had selected.
    #[tokio::test]
    async fn the_hash_reply_is_read_past_its_status_code() {
        let (mut provider, _log, server) = connected(HASH_SERVER).await;

        let map = provider.checksum("/hello.txt").await.expect("HASH answers");

        assert_eq!(
            map.get("sha256").map(String::as_str),
            Some(digest("SHA-256")),
            "the selected algorithm's digest, under its own key: {map:?}"
        );
        assert!(
            !map.contains_key("213"),
            "the status code is not an algorithm: {map:?}"
        );
        finish(provider, server).await;
    }

    /// What the reporting user saw: every algorithm failed because AeroFTP
    /// never selected one. Each request must select its algorithm with
    /// `OPTS HASH` before `HASH`, in the server's own spelling, and skip the
    /// selection when the session already has that algorithm selected.
    #[tokio::test]
    async fn each_algorithm_is_selected_with_opts_hash_before_hash() {
        let (mut provider, log, server) = connected(HASH_SERVER).await;

        for (key, label) in [("md5", "MD5"), ("sha1", "SHA-1"), ("sha256", "SHA-256")] {
            let map = provider
                .checksum_for("/hello.txt", key)
                .await
                .expect("HASH answers");
            assert_eq!(
                map.get(key).map(String::as_str),
                Some(digest(label)),
                "{key} must come back as the {label} digest: {map:?}"
            );
        }
        // SHA-256 is selected now: asking again must not select it again.
        provider
            .checksum_for("/hello.txt", "sha256")
            .await
            .expect("HASH answers");

        assert_eq!(
            digest_commands(&log),
            vec![
                "OPTS HASH MD5",
                "HASH /hello.txt",
                "OPTS HASH SHA-1",
                "HASH /hello.txt",
                "OPTS HASH SHA-256",
                "HASH /hello.txt",
                "HASH /hello.txt",
            ]
        );
        finish(provider, server).await;
    }

    /// The legacy verbs answer `<code> <HEX>`. With `213` the whole reply
    /// line used to come back as the digest, `213 5eb6...`, which the
    /// Properties dialog displayed as the file's MD5: a wrong value presented
    /// as a correct one. With `250`, the code ProFTPD's mod_digest and Serv-U
    /// use, the reply was refused outright. Each verb must also serve its own
    /// algorithm, not the one the server happened to be probed for first.
    #[tokio::test]
    async fn legacy_verbs_return_the_bare_digest_of_the_algorithm_asked_for() {
        // Every shape is tried before anything is asserted, so a failure
        // reports all of them rather than the first.
        let mut wrong = Vec::new();
        for legacy_code in ["250", "213"] {
            let (mut provider, log, server) = connected(Script {
                feat: &["XMD5", "XSHA1", "XCRC"],
                hash_algos: &[],
                selected: "MD5",
                legacy_code,
            })
            .await;

            for (key, label, verb) in [
                ("md5", "MD5", "XMD5"),
                ("sha1", "SHA-1", "XSHA1"),
                ("crc32", "CRC32", "XCRC"),
            ] {
                match provider.checksum_for("/hello.txt", key).await {
                    Ok(map) if map.get(key).map(String::as_str) == Some(digest(label)) => {}
                    other => wrong.push(format!(
                        "{verb} answering {legacy_code} must yield the bare {label} digest, got {other:?}"
                    )),
                }
            }
            let sent = digest_commands(&log);
            if sent != ["XMD5 /hello.txt", "XSHA1 /hello.txt", "XCRC /hello.txt"] {
                wrong.push(format!("answering {legacy_code}, the client sent {sent:?}"));
            }
            finish(provider, server).await;
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// An algorithm the server does not offer is not requested at all:
    /// hashing with another one costs the server a full read of the file for
    /// an answer nobody asked for. A legacy verb covering it is used instead
    /// when the server advertises one.
    #[tokio::test]
    async fn an_algorithm_the_server_does_not_offer_is_never_requested() {
        let without_md5 = Script {
            feat: &["HASH SHA-1;SHA-256*"],
            hash_algos: &["SHA-1", "SHA-256"],
            ..HASH_SERVER
        };
        let (mut provider, log, server) = connected(without_md5).await;
        let map = provider
            .checksum_for("/hello.txt", "md5")
            .await
            .expect("an unoffered algorithm is an empty answer, not an error");
        assert!(
            map.is_empty(),
            "nothing computed for an unoffered algorithm: {map:?}"
        );
        assert!(
            digest_commands(&log).is_empty(),
            "nothing sent: {:?}",
            digest_commands(&log)
        );
        finish(provider, server).await;

        let (mut provider, log, server) = connected(Script {
            feat: &["HASH SHA-1;SHA-256*", "XMD5"],
            ..without_md5
        })
        .await;
        let map = provider
            .checksum_for("/hello.txt", "md5")
            .await
            .expect("XMD5 answers");
        assert_eq!(map.get("md5").map(String::as_str), Some(digest("MD5")));
        assert_eq!(digest_commands(&log), vec!["XMD5 /hello.txt"]);
        finish(provider, server).await;
    }

    /// The Checksum tab offers what FEAT advertised, not what the protocol
    /// could carry: a server listing SHA-1, SHA-256 and SHA-512 has no MD5
    /// row to click, and a server offering only legacy verbs has exactly
    /// their algorithms.
    #[tokio::test]
    async fn the_capability_is_what_feat_advertised() {
        let (provider, _log, server) = connected(Script {
            feat: &["HASH SHA-1;SHA-256*;SHA-512"],
            hash_algos: &["SHA-1", "SHA-256", "SHA-512"],
            ..HASH_SERVER
        })
        .await;
        assert_eq!(
            provider.checksum_capability("/hello.txt").algorithms,
            vec!["sha1", "sha256", "sha512"]
        );
        finish(provider, server).await;

        let (provider, _log, server) = connected(Script {
            feat: &["XCRC", "XMD5"],
            hash_algos: &[],
            ..HASH_SERVER
        })
        .await;
        assert_eq!(
            provider.checksum_capability("/hello.txt").algorithms,
            vec!["md5", "crc32"]
        );
        finish(provider, server).await;
    }

    /// The same contract against a real `HASH` implementation: ProFTPD with
    /// mod_digest, whose replies are multi-line and whose legacy verbs answer
    /// `250`. A lab that reproduces it: `debian:bookworm-slim` with
    /// `proftpd-core`, `LoadModule mod_digest.c`, `DigestEngine on`,
    /// `DigestAlgorithms all`, and a user whose home holds `hello.txt`
    /// containing `hello world` without a newline. Run with
    /// `AEROFTP_FTP_HASH_LIVE_HOST`, `_USER` and `_PASS` set.
    #[tokio::test]
    #[ignore = "live FTP HASH test against a ProFTPD mod_digest lab; run explicitly"]
    async fn live_proftpd_mod_digest_serves_each_algorithm_asked_for() {
        let env = |name: &str| {
            std::env::var(name).unwrap_or_else(|_| panic!("{name} must be set for the live test"))
        };
        let mut provider = FtpProvider::new(FtpConfig {
            host: env("AEROFTP_FTP_HASH_LIVE_HOST"),
            port: 21,
            username: env("AEROFTP_FTP_HASH_LIVE_USER"),
            password: env("AEROFTP_FTP_HASH_LIVE_PASS").into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: false,
            initial_path: None,
            trust_pasv_address: false,
        });
        provider.connect().await.expect("the lab accepts the login");

        assert_eq!(
            provider.checksum_capability("hello.txt").algorithms,
            vec!["md5", "sha1", "sha256", "sha512", "crc32"]
        );
        for (key, label) in [
            ("md5", "MD5"),
            ("sha256", "SHA-256"),
            ("sha512", "SHA-512"),
            ("crc32", "CRC32"),
            ("sha1", "SHA-1"),
        ] {
            let map = provider
                .checksum_for("hello.txt", key)
                .await
                .unwrap_or_else(|e| panic!("{key}: {e}"));
            assert_eq!(
                map.get(key).map(String::as_str),
                Some(digest(label)),
                "{key}: {map:?}"
            );
        }
        let map = provider.checksum("hello.txt").await.expect("HASH answers");
        assert_eq!(
            map.get("sha256").map(String::as_str),
            Some(digest("SHA-256"))
        );
        let _ = provider.disconnect().await;
    }
}

/// The verdict of a transfer, end to end on the real crate: what the server
/// says after the data, and what the session can still do afterwards.
#[cfg(test)]
mod transfer_verdict_tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    /// How the scripted server ends each transfer.
    #[derive(Clone)]
    struct Script {
        /// RETR: the bytes sent on the data connection before it closes.
        retr_payload: Vec<u8>,
        /// RETR: the reply(ies) once the whole payload was written.
        retr_reply: &'static str,
        /// RETR: the reply(ies) when the client closed the data connection
        /// before the payload was written, as a real server answers an early
        /// close (it cannot complain before the client has closed).
        retr_reply_after_early_close: &'static str,
        /// STOR: the reply once the data connection ends, unless the client
        /// sent ABOR first. Empty: the server never answers.
        stor_reply: &'static str,
        /// STOR: the server takes the data connection and never reads it, so
        /// the client's writes stall once the socket buffers are full.
        stor_stalls: bool,
        /// STOR: an ABOR is answered as vsftpd blocked in the read answers
        /// it: `226` for the part it stored, then `225` about 100 ms later.
        stor_abor_late: bool,
    }

    /// What the scripted server records in its log when the client closed the
    /// data connection before the payload was written.
    const EARLY_CLOSE_SEEN: &str = "(the client closed the data connection early)";

    /// A server that answers every control connection it is given with
    /// `script`, recording each command line in `log`, and each early close.
    async fn scripted_server(script: Script) -> (u16, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let data_listener = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
        let port = listener.local_addr().unwrap().port();
        let log = Arc::new(Mutex::new(Vec::new()));
        let server_log = Arc::clone(&log);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(
                    stream,
                    Arc::clone(&data_listener),
                    script.clone(),
                    Arc::clone(&server_log),
                ));
            }
        });
        (port, log)
    }

    /// What SIZE answers for `/held-N.bin` (N bytes) and for
    /// `/held-N-then-M.bin` (N the first time, M later, and so on), so a test
    /// states in the name what the server holds. A size of `silence` is never
    /// answered; `gone` is a 421, after which the server closes the session
    /// (see `serve`), and `hangup` closes it without a word. Any other path
    /// gets no size.
    fn held_size_reply(line: &str, log: &[String]) -> String {
        let sizes = line
            .split_once("/held-")
            .and_then(|(_, rest)| rest.strip_suffix(".bin"));
        let Some(sizes) = sizes else {
            return "200 ok\r\n".to_string();
        };
        let asked = log.iter().filter(|seen| *seen == line).count();
        let sizes: Vec<&str> = sizes.split("-then-").collect();
        let size = sizes[asked.clamp(1, sizes.len()) - 1];
        if size == "silence" {
            return String::new();
        }
        if size == "gone" {
            return "421 closing\r\n".to_string();
        }
        format!("213 {size}\r\n")
    }

    async fn serve(
        stream: TcpStream,
        data_listener: Arc<TcpListener>,
        script: Script,
        log: Arc<Mutex<Vec<String>>>,
    ) {
        let data_port = data_listener.local_addr().unwrap().port();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        if write.write_all(b"220 ready\r\n").await.is_err() {
            return;
        }
        while let Ok(Some(line)) = lines.next_line().await {
            log.lock().unwrap().push(line.clone());
            let cmd = line.split_whitespace().next().unwrap_or("").to_uppercase();
            let reply = match cmd.as_str() {
                "USER" => "331 password please\r\n".to_string(),
                "PASS" => "230 logged in\r\n".to_string(),
                "PWD" => "257 \"/\" is current\r\n".to_string(),
                "REST" => "350 restarting\r\n".to_string(),
                "SIZE" => match held_size_reply(&line, &log.lock().unwrap()) {
                    hangup if hangup.contains("hangup") => return,
                    reply => reply,
                },
                "PASV" => format!(
                    "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                    data_port / 256,
                    data_port % 256
                ),
                "RETR" => {
                    let (mut data, _) = data_listener.accept().await.unwrap();
                    if write.write_all(b"150 opening\r\n").await.is_err() {
                        return;
                    }
                    // The client may close early: a failed write is its choice,
                    // and the server's answer to it.
                    let complete = data.write_all(&script.retr_payload).await.is_ok();
                    drop(data);
                    if !complete {
                        log.lock().unwrap().push(EARLY_CLOSE_SEEN.to_string());
                    }
                    if complete {
                        script.retr_reply.to_string()
                    } else {
                        script.retr_reply_after_early_close.to_string()
                    }
                }
                "STOR" | "APPE" => {
                    let (mut data, _) = data_listener.accept().await.unwrap();
                    if write.write_all(b"150 send it\r\n").await.is_err() {
                        return;
                    }
                    if script.stor_stalls {
                        // Held, never read, until the client goes away.
                        let _ = lines.next_line().await;
                        drop(data);
                        return;
                    }
                    let _ = data.read_to_end(&mut Vec::new()).await;
                    // A client that gives up sends ABOR before it closes the
                    // data connection, so the ABOR is already on its way.
                    match tokio::time::timeout(Duration::from_millis(200), lines.next_line()).await
                    {
                        Ok(Ok(Some(next))) => {
                            log.lock().unwrap().push(next.clone());
                            if !next.to_uppercase().starts_with("ABOR") {
                                return;
                            }
                            if script.stor_abor_late {
                                if write
                                    .write_all(b"226 Transfer complete.\r\n")
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                                tokio::time::sleep(Duration::from_millis(100)).await;
                                "225 No transfer to ABOR.\r\n".to_string()
                            } else {
                                "426 transfer aborted\r\n226 ABOR successful\r\n".to_string()
                            }
                        }
                        _ => script.stor_reply.to_string(),
                    }
                }
                _ => "200 ok\r\n".to_string(),
            };
            if write.write_all(reply.as_bytes()).await.is_err() || reply.starts_with("421") {
                return;
            }
        }
    }

    async fn connected(port: u16) -> FtpProvider {
        let mut provider = FtpProvider::new(FtpConfig {
            host: "127.0.0.1".to_string(),
            port,
            username: "u".to_string(),
            password: "p".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: false,
            initial_path: None,
            trust_pasv_address: false,
        });
        provider.connect().await.expect("the dial must succeed");
        provider
    }

    /// A server that fails a download after sending its data: the reply after
    /// the stream is the verdict, and the download is an error. Dropping the
    /// stream instead of finishing it would read the transfer as done.
    #[tokio::test]
    async fn a_download_the_server_fails_after_the_data_is_an_error() {
        for reply in [
            "426 Connection closed; transfer aborted.\r\n",
            "451 Requested action aborted: local error.\r\n",
        ] {
            let (port, _) = scripted_server(Script {
                retr_payload: b"0123456789".to_vec(),
                retr_reply: reply,
                retr_reply_after_early_close: reply,
                stor_reply: "226 done\r\n",
                stor_stalls: false,
                stor_abor_late: false,
            })
            .await;
            let mut provider = connected(port).await;
            let dir = tempfile::tempdir().unwrap();
            let local = dir.path().join("f.bin");
            let outcome = tokio::time::timeout(
                Duration::from_secs(10),
                provider.download("/f.bin", local.to_str().unwrap(), None),
            )
            .await
            .expect("the download must end");
            assert!(outcome.is_err(), "{reply:?} was read as success");
        }
    }

    /// Requested 16 of #1202: FTP keeps no part out of place, so an offset
    /// handed to its resume was measured on someone else's `.aerotmp` (a
    /// crash leftover, another server's download). The tail was written at
    /// that offset into the destination: behind a run of zeros when the
    /// destination was missing, over the old file when it was there. It is
    /// downloaded whole instead.
    #[tokio::test]
    async fn an_ftp_resume_out_of_place_downloads_the_whole_file() {
        let (port, log) = scripted_server(Script {
            retr_payload: b"0123456789".to_vec(),
            retr_reply: "226 done\r\n",
            retr_reply_after_early_close: "426 Connection closed; transfer aborted.\r\n",
            stor_reply: "226 done\r\n",
            stor_stalls: false,
            stor_abor_late: false,
        })
        .await;
        let mut provider = connected(port).await;
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("f.bin");
        tokio::time::timeout(
            Duration::from_secs(10),
            provider.resume_download("/f.bin", local.to_str().unwrap(), 4, None),
        )
        .await
        .expect("the download must end")
        .unwrap();
        assert_eq!(std::fs::read(&local).unwrap(), b"0123456789");
        assert!(
            !log.lock()
                .unwrap()
                .iter()
                .any(|line| line.starts_with("REST")),
            "the download went on from an offset that is not its own"
        );
    }

    /// The same for an upload: `451`, `452` and `552` after the data refuse
    /// the file, and the upload is an error. Sent once (verification of the
    /// last round of #950): the refusal read as "invalid response" was taken
    /// for a stale session, and the whole file went up a second time.
    #[tokio::test]
    async fn an_upload_the_server_refuses_after_the_data_is_an_error() {
        for reply in [
            "451 Requested action aborted: local error.\r\n",
            "452 Insufficient storage space.\r\n",
            "552 Exceeded storage allocation.\r\n",
        ] {
            let (port, log) = scripted_server(Script {
                retr_payload: Vec::new(),
                retr_reply: "226 done\r\n",
                retr_reply_after_early_close: "426 Connection closed; transfer aborted.\r\n",
                stor_reply: reply,
                stor_stalls: false,
                stor_abor_late: false,
            })
            .await;
            let mut provider = connected(port).await;
            let dir = tempfile::tempdir().unwrap();
            let local = dir.path().join("f.bin");
            std::fs::write(&local, b"payload").unwrap();
            let outcome = tokio::time::timeout(
                Duration::from_secs(10),
                provider.upload(local.to_str().unwrap(), "/f.bin", None),
            )
            .await
            .expect("the upload must end");
            assert!(outcome.is_err(), "{reply:?} was read as success");
            let stors = log
                .lock()
                .unwrap()
                .iter()
                .filter(|line| line.starts_with("STOR"))
                .count();
            assert_eq!(stors, 1, "{reply:?}: the file was sent again");
        }
    }

    /// Verification of the fifth and sixth rounds of #949: MFMT stamped the
    /// remote with the time read from the path once the upload was over,
    /// which is the time of a save made meanwhile, lent to bytes that are not
    /// that save's: a sync then read the pair as identical. It stamps the time
    /// read from the open file as the upload starts. Here the path is given
    /// another file, with another time, while the server waits after the data
    /// for a possible ABOR.
    #[cfg(unix)]
    #[tokio::test]
    async fn mfmt_stamps_the_time_the_upload_started_from() {
        let (port, log) = scripted_server(Script {
            retr_payload: Vec::new(),
            retr_reply: "226 done\r\n",
            retr_reply_after_early_close: "426 Connection closed; transfer aborted.\r\n",
            stor_reply: "226 done\r\n",
            stor_stalls: false,
            stor_abor_late: false,
        })
        .await;
        let mut provider = connected(port).await;
        provider.mfmt_supported = true;
        let dir = tempfile::tempdir().unwrap();
        let stamp = |path: &std::path::Path, secs: u64| {
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap();
        };
        let local = dir.path().join("f.bin");
        std::fs::write(&local, b"payload").unwrap();
        stamp(&local, 1_700_000_000);
        let saved = dir.path().join("saved");
        std::fs::write(&saved, b"a later save").unwrap();
        stamp(&saved, 1_800_000_000);
        let saver = {
            let (log, local, saved) = (Arc::clone(&log), local.clone(), saved.clone());
            tokio::spawn(async move {
                while !log
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|line| line.starts_with("STOR"))
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                std::fs::rename(&saved, &local).unwrap();
            })
        };
        tokio::time::timeout(
            Duration::from_secs(10),
            provider.upload(local.to_str().unwrap(), "/f.bin", None),
        )
        .await
        .expect("the upload must end")
        .expect("the upload succeeds");
        saver.await.unwrap();
        let mfmt = log
            .lock()
            .unwrap()
            .iter()
            .find(|line| line.starts_with("MFMT"))
            .cloned();
        assert_eq!(
            mfmt.as_deref(),
            Some("MFMT 20231114221320 /f.bin"),
            "the time of the file that was sent (2023-11-14 22:13:20), not of the later save"
        );
    }

    /// A range the server cuts short and then fails (`451`) is an error, not
    /// a shorter read: only a file that really ends inside the range (`226`)
    /// may return fewer bytes than asked.
    #[tokio::test]
    async fn a_range_the_server_cuts_short_is_an_error() {
        let (port, _) = scripted_server(Script {
            retr_payload: vec![b'x'; 40],
            retr_reply: "451 Requested action aborted: local error.\r\n",
            retr_reply_after_early_close: "426 Connection closed; transfer aborted.\r\n",
            stor_reply: "226 done\r\n",
            stor_stalls: false,
            stor_abor_late: false,
        })
        .await;
        let mut provider = connected(port).await;
        let cut = provider.read_range("/f.bin", 0, 100).await;
        assert!(cut.is_err(), "a truncated range was returned as Ok");

        let (port, _) = scripted_server(Script {
            retr_payload: vec![b'x'; 40],
            retr_reply: "226 done\r\n",
            retr_reply_after_early_close: "426 Connection closed; transfer aborted.\r\n",
            stor_reply: "226 done\r\n",
            stor_stalls: false,
            stor_abor_late: false,
        })
        .await;
        let mut provider = connected(port).await;
        let short = provider.read_range("/f.bin", 0, 100).await.unwrap();
        assert_eq!(
            short.len(),
            40,
            "a file shorter than the range is read whole"
        );
    }

    /// A range that stops before the end of the file gets the server's
    /// complaint about the early close (here `426` and a `226` after it): the
    /// session is dropped, and the next operation dials a fresh one instead of
    /// reading the leftover `226` as its own reply.
    #[tokio::test]
    async fn a_range_that_stops_before_the_end_leaves_the_provider_usable() {
        // Far more than the socket buffers hold, so the server is still
        // writing when the client closes, and answers the early close.
        let (port, _) = scripted_server(Script {
            retr_payload: vec![b'x'; 64 * 1024 * 1024],
            retr_reply: "226 done\r\n",
            retr_reply_after_early_close:
                "426 Connection closed; transfer aborted.\r\n226 closing\r\n",
            stor_reply: "226 done\r\n",
            stor_stalls: false,
            stor_abor_late: false,
        })
        .await;
        let mut provider = connected(port).await;
        let first = provider.read_range("/f.bin", 0, 10).await.unwrap();
        assert_eq!(first, vec![b'x'; 10]);
        let second = tokio::time::timeout(
            Duration::from_secs(10),
            provider.read_range("/f.bin", 10, 10),
        )
        .await
        .expect("the next read must end");
        assert_eq!(second.unwrap(), vec![b'x'; 10]);
    }

    /// What servers say after the client stopped a transfer early: vsftpd and
    /// ProFTPD `426`; Pure-FTPd a rate line that reuses the code of its last
    /// reply, the `150`; and any error a server may choose.
    const WORDS_ON_AN_EARLY_CLOSE: [&str; 4] = [
        "426 Connection closed; transfer aborted.\r\n",
        "150 0.012 seconds (measured here), 1.00 Mbytes per second\r\n",
        "451 Requested action aborted: local error.\r\n",
        "550 Permission denied.\r\n",
    ];

    /// Verification of the fix rounds of #950: only a `426` was accepted after
    /// a range read whole, and Pure-FTPd answers an early close with a rate
    /// line on the `150` it sent before the data, so every range that stopped
    /// before the end of a large file failed there. The bytes asked for are in
    /// once the range is read whole; whatever the server says then concerns
    /// the part it did not send.
    #[tokio::test]
    async fn a_range_read_whole_accepts_any_word_on_the_early_close() {
        for word in WORDS_ON_AN_EARLY_CLOSE {
            // The word goes where the server sees the early close. Where it
            // does not (Windows, whose send buffer takes the whole payload),
            // a refusal written right after the data can reach the control
            // watch before the data is read, and a `226` is the only reply
            // valid there: the test then passes without the word.
            let (port, log) = scripted_server(Script {
                retr_payload: vec![b'x'; 64 * 1024 * 1024],
                retr_reply: "226 done\r\n",
                retr_reply_after_early_close: word,
                stor_reply: "226 done\r\n",
                stor_stalls: false,
                stor_abor_late: false,
            })
            .await;
            let mut provider = connected(port).await;
            let read = tokio::time::timeout(
                Duration::from_secs(10),
                provider.read_range("/f.bin", 0, 10),
            )
            .await
            .expect("the read must end");
            assert_eq!(read.ok(), Some(vec![b'x'; 10]), "{word:?}");
            // None of the words is `226` or `250`: where the server saw the
            // early close and answered it, the session is not handed on.
            let saw_early_close = log
                .lock()
                .unwrap()
                .iter()
                .any(|line| line == EARLY_CLOSE_SEEN);
            // Everywhere but Windows the payload outgrows the send buffer and
            // the server sees the close, so the check below never goes quiet.
            #[cfg(not(windows))]
            assert!(
                saw_early_close,
                "{word:?}: the server never saw the early close"
            );
            if saw_early_close {
                assert!(provider.stream.is_none(), "{word:?}");
            }
        }
    }

    /// A server that says nothing at all after the early close is not waited
    /// for past the budget: the bytes are in.
    #[tokio::test]
    async fn an_early_close_the_server_never_answers_is_not_waited_for() {
        let (port, _) = scripted_server(Script {
            retr_payload: vec![b'x'; 64 * 1024 * 1024],
            retr_reply: "",
            retr_reply_after_early_close: "",
            stor_reply: "226 done\r\n",
            stor_stalls: false,
            stor_abor_late: false,
        })
        .await;
        let mut provider = connected(port).await;
        let read = tokio::time::timeout(
            EARLY_STOP_BUDGET + Duration::from_secs(5),
            provider.read_range("/f.bin", 0, 10),
        )
        .await
        .expect("the read waited for a reply that never comes");
        assert_eq!(read.ok(), Some(vec![b'x'; 10]));
    }

    /// One window of the parallel download, against a server that ends it
    /// with `early_close_reply` after the window stopped reading.
    async fn one_window_answered_with(
        early_close_reply: &'static str,
    ) -> Result<(), ProviderError> {
        // The reply goes where the server sees the early close. Where it does
        // not (Windows, whose send buffer takes the whole payload), the
        // complete branch answers `226`, the only reply valid there.
        let (port, _) = scripted_server(Script {
            retr_payload: vec![b'x'; 64 * 1024 * 1024],
            retr_reply: "226 done\r\n",
            retr_reply_after_early_close: early_close_reply,
            stor_reply: "226 done\r\n",
            stor_stalls: false,
            stor_abor_late: false,
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("f.bin.aerotmp");
        std::fs::write(&temp, b"").unwrap();
        let spec = FtpConfig {
            host: "127.0.0.1".to_string(),
            port,
            username: "u".to_string(),
            password: "p".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: false,
            initial_path: None,
            trust_pasv_address: false,
        };
        tokio::time::timeout(
            Duration::from_secs(20),
            ftp_download_one_range(
                spec,
                "/f.bin".to_string(),
                64 * 1024,
                0,
                10 * 1024 * 1024 - 1,
                temp,
                Arc::new(AtomicU64::new(0)),
                CancellationToken::new(),
                RangeMark::new(0),
            ),
        )
        .await
        .expect("the window must end")
        .map(|_| ())
    }

    /// A window of the parallel download read whole accepts whatever the
    /// server says about its early close, Pure-FTPd's rate line included:
    /// only a `426` was accepted, and every window but the last failed there
    /// with no fallback.
    #[tokio::test]
    async fn a_parallel_window_read_whole_accepts_any_word_on_the_early_close() {
        for word in WORDS_ON_AN_EARLY_CLOSE {
            assert!(one_window_answered_with(word).await.is_ok(), "{word:?}");
        }
    }

    /// A window read whole is not held by a server that says nothing about
    /// its early close: the reply is not waited for past the budget.
    #[tokio::test]
    async fn a_parallel_window_the_server_never_answers_is_not_waited_for() {
        assert!(one_window_answered_with("").await.is_ok());
    }

    /// A local read error in the middle of an upload used to drop the data
    /// connection: the server saw a clean end of file, stored what it had
    /// received as the whole file and confirmed it with `226`, which the next
    /// command then consumed unseen. The transfer is aborted instead, and the
    /// upload fails. m1 (verification of the fix rounds of #950): the ABOR
    /// can draw two replies, vsftpd's `226` for the part it stored and then
    /// `225`, the second after the next command has started, which read it as
    /// its own answer; the session is not handed on, both with that order and
    /// with `426` then `226`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_local_read_error_mid_upload_aborts_the_transfer() {
        for stor_abor_late in [false, true] {
            let (port, log) = scripted_server(Script {
                retr_payload: Vec::new(),
                retr_reply: "226 done\r\n",
                retr_reply_after_early_close: "426 Connection closed; transfer aborted.\r\n",
                stor_reply: "226 done\r\n",
                stor_stalls: false,
                stor_abor_late,
            })
            .await;
            let mut provider = connected(port).await;
            // Opening a directory succeeds on Unix and reading it fails: the
            // failure comes after STOR has opened the data connection.
            let dir = tempfile::tempdir().unwrap();
            let outcome = tokio::time::timeout(
                Duration::from_secs(10),
                provider.upload(dir.path().to_str().unwrap(), "/f.bin", None),
            )
            .await
            .expect("the upload must end");
            assert!(outcome.is_err());
            {
                let log_lines = log.lock().unwrap().clone();
                assert!(
                    log_lines.iter().any(|line| line.starts_with("ABOR")),
                    "the server was never told: {:?}",
                    log_lines
                );
            }
            assert!(
                provider.stream.is_none(),
                "the session was handed on with an ABOR reply still owed (late: {stor_abor_late})"
            );
            // A fresh session answers the next command.
            provider.connect().await.expect("the redial must succeed");
            let pwd = tokio::time::timeout(Duration::from_secs(10), provider.pwd())
                .await
                .expect("the next command must end");
            assert_eq!(pwd.unwrap(), "/");
        }
    }

    /// A TLS acceptor for a loopback server with a fresh self-signed
    /// certificate, offering every version rustls supports.
    fn loopback_tls_acceptor() -> tokio_rustls::TlsAcceptor {
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let key = rustls_pki_types::PrivateKeyDer::Pkcs8(
            rustls_pki_types::PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der()),
        );
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certified.cert.der().clone()], key)
        .unwrap();
        tokio_rustls::TlsAcceptor::from(Arc::new(config))
    }

    /// Implicit FTPS negotiates the data channel's protection like explicit
    /// FTPS does. The session is encrypted from the first byte, but a server
    /// keeps its data connections in the clear until `PBSZ 0` and `PROT P`
    /// (RFC 4217), while the client wraps them in TLS: every transfer then
    /// died in the data handshake (`tls handshake eof` against vsftpd).
    #[tokio::test]
    async fn implicit_ftps_asks_for_protected_data_connections() {
        let acceptor = loopback_tls_acceptor();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let server_log = Arc::clone(&log);
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let tls = acceptor.accept(tcp).await.unwrap();
            let (read, mut write) = tokio::io::split(tls);
            let mut lines = BufReader::new(read).lines();
            write.write_all(b"220 ready\r\n").await.unwrap();
            while let Ok(Some(line)) = lines.next_line().await {
                server_log.lock().unwrap().push(line.clone());
                let cmd = line.split_whitespace().next().unwrap_or("").to_uppercase();
                let reply = match cmd.as_str() {
                    "USER" => "331 password please\r\n",
                    "PASS" => "230 logged in\r\n",
                    "PWD" => "257 \"/\" is current\r\n",
                    "QUIT" => "221 bye\r\n",
                    _ => "200 ok\r\n",
                };
                if write.write_all(reply.as_bytes()).await.is_err() {
                    return;
                }
                let _ = write.flush().await;
            }
        });

        let mut provider = FtpProvider::new(FtpConfig {
            host: "localhost".to_string(),
            port,
            username: "u".to_string(),
            password: "p".to_string().into(),
            tls_mode: FtpTlsMode::Implicit,
            verify_cert: false,
            initial_path: None,
            trust_pasv_address: false,
        });
        tokio::time::timeout(Duration::from_secs(10), provider.connect())
            .await
            .expect("the dial must end")
            .expect("the dial must succeed");
        let sent = log.lock().unwrap().clone();
        assert!(
            sent.iter().any(|line| line == "PBSZ 0"),
            "no PBSZ: {sent:?}"
        );
        assert!(
            sent.iter().any(|line| line == "PROT P"),
            "no PROT P: {sent:?}"
        );
    }

    trait Wire: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin {}
    impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin> Wire for T {}

    /// A server that takes uploads but ends the session, with a 421 or without
    /// a word, each time it is asked `ends_at`. The log has the commands, and
    /// the length of each file it stored.
    async fn server_that_ends_at(
        ends_at: &'static str,
        goodbye: bool,
        tls: bool,
    ) -> (u16, Arc<Mutex<Vec<String>>>) {
        async fn wire(
            tcp: TcpStream,
            acceptor: &Option<tokio_rustls::TlsAcceptor>,
        ) -> Box<dyn Wire> {
            match acceptor {
                Some(acceptor) => Box::new(acceptor.accept(tcp).await.unwrap()),
                None => Box::new(tcp),
            }
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let log = Arc::new(Mutex::new(Vec::new()));
        let server_log = Arc::clone(&log);
        let acceptor = tls.then(loopback_tls_acceptor);
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let (acceptor, log) = (acceptor.clone(), Arc::clone(&server_log));
                tokio::spawn(async move {
                    let (read, mut write) = tokio::io::split(wire(tcp, &acceptor).await);
                    let mut lines = BufReader::new(read).lines();
                    let mut data: Option<TcpListener> = None;
                    let mut reply = "220 ready\r\n".to_string();
                    loop {
                        if write.write_all(reply.as_bytes()).await.is_err()
                            || write.flush().await.is_err()
                        {
                            return;
                        }
                        let Ok(Some(line)) = lines.next_line().await else {
                            return;
                        };
                        log.lock().unwrap().push(line.clone());
                        let cmd = line.split(' ').next().unwrap_or_default();
                        if cmd == ends_at {
                            if goodbye {
                                let _ = write.write_all(b"421 closing\r\n").await;
                                let _ = write.flush().await;
                            }
                            // Over TLS too the socket just closes.
                            return;
                        }
                        reply = match cmd {
                            "USER" => "331 password please\r\n".into(),
                            "PASS" => "230 logged in\r\n".into(),
                            "PWD" => "257 \"/\" is current\r\n".into(),
                            "SIZE" => "550 Could not get file size.\r\n".into(),
                            "PASV" => {
                                let bound = TcpListener::bind("127.0.0.1:0").await.unwrap();
                                let port = bound.local_addr().unwrap().port();
                                data = Some(bound);
                                format!(
                                    "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                                    port / 256,
                                    port % 256
                                )
                            }
                            "STOR" => {
                                let (tcp, _) = data.take().unwrap().accept().await.unwrap();
                                let _ = write.write_all(b"150 send it\r\n").await;
                                let _ = write.flush().await;
                                let mut stored = Vec::new();
                                let mut data = wire(tcp, &acceptor).await;
                                let _ = data.read_to_end(&mut stored).await;
                                log.lock().unwrap().push(format!("stored {}", stored.len()));
                                "226 done\r\n".into()
                            }
                            _ => "200 ok\r\n".into(),
                        };
                    }
                });
            }
        });
        (port, log)
    }

    /// Before a large upload the server is asked what it holds, for the resume
    /// record. One that ends every session at that question, but takes files,
    /// must still get the file, also when a resume is asked for: the upload
    /// dials again instead of starting on the session that is gone.
    #[tokio::test]
    async fn an_upload_does_not_start_on_the_session_its_questions_ended() {
        use crate::upload_resume::{plan_upload, UploadAction, UploadResumeStore};
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("big.bin");
        let length = 17 * 1024 * 1024;
        std::fs::write(&local, vec![7u8; length]).unwrap();
        let local = local.to_str().unwrap();
        let mut failures = Vec::new();
        for (ends_at, goodbye, tls) in ["SIZE", "LIST"].into_iter().flat_map(|command| {
            [(false, false), (true, false), (false, true), (true, true)]
                .map(|(goodbye, tls)| (command, goodbye, tls))
        }) {
            let case = format!("{ends_at}, 421: {goodbye}, TLS: {tls}");
            let (port, log) = server_that_ends_at(ends_at, goodbye, tls).await;
            let store = UploadResumeStore::new(dir.path().join(port.to_string()));
            let mut provider = FtpProvider::new(FtpConfig {
                host: "localhost".to_string(),
                port,
                username: "u".to_string(),
                password: "p".to_string().into(),
                tls_mode: if tls {
                    FtpTlsMode::Implicit
                } else {
                    FtpTlsMode::None
                },
                verify_cert: false,
                initial_path: None,
                trust_pasv_address: false,
            });
            provider.connect().await.expect("the dial must succeed");
            let sent = tokio::time::timeout(Duration::from_secs(60), async {
                let plan = plan_upload(&mut provider, Some(&store), local, "/x.bin", false).await?;
                assert!(matches!(plan.action, UploadAction::Whole), "{case}");
                provider.upload(local, "/x.bin", None).await
            })
            .await
            .expect("the upload must end");
            let log = log.lock().unwrap().clone();
            let asked = log.iter().filter(|line| line.starts_with(ends_at)).count();
            let stored = log.contains(&format!("stored {length}"));
            if sent.is_err() || !stored || (ends_at == "SIZE" && asked < 2) {
                failures.push(format!("{case}: {sent:?}, asked {asked}, stored: {stored}"));
            }
            // Its record, left as by a cut upload, knows nothing about the
            // remote, so a resume goes whole too and does not end in an error.
            let resumed = plan_upload(&mut provider, Some(&store), local, "/x.bin", true).await;
            if !matches!(&resumed, Ok(plan) if matches!(plan.action, UploadAction::Whole)) {
                failures.push(format!("{case}, then a resume: {resumed:?}"));
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// FTPS stays on TLS 1.2, and not only for session reuse: an upload never
    /// reads its data connection, and the TLS 1.3 tickets a server sends on
    /// it would turn the close into a reset that loses the end of the file.
    /// A server offering TLS 1.3 gets a TLS 1.2 handshake.
    #[tokio::test]
    async fn the_ftps_connector_negotiates_tls_1_2() {
        use suppaftp::tokio::AsyncTlsConnector;

        let acceptor = loopback_tls_acceptor();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let tls = acceptor.accept(tcp).await.unwrap();
            tls.get_ref().1.protocol_version()
        });

        let provider = FtpProvider::new(FtpConfig {
            host: "localhost".to_string(),
            port: addr.port(),
            username: "u".to_string(),
            password: "p".to_string().into(),
            tls_mode: FtpTlsMode::Explicit,
            verify_cert: false,
            initial_path: None,
            trust_pasv_address: false,
        });
        let connector = provider.make_tls_connector().unwrap();
        let tcp = TcpStream::connect(addr).await.unwrap();
        let _client = connector
            .connect("localhost", tcp)
            .await
            .expect("the handshake");
        assert_eq!(
            server.await.unwrap(),
            Some(rustls::ProtocolVersion::TLSv1_2)
        );
    }

    /// An implicit-FTPS server that takes each STOR's data over TLS, reads
    /// the `expected` bytes, resets the data connection and refuses the file
    /// with `552`, as a server over its quota does once it has the data.
    /// Every command line is logged.
    async fn ftps_server_refusing_after_the_data(
        expected: usize,
    ) -> (u16, Arc<Mutex<Vec<String>>>) {
        let acceptor = loopback_tls_acceptor();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let server_log = Arc::clone(&log);
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                let log = Arc::clone(&server_log);
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let data_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let data_port = data_listener.local_addr().unwrap().port();
                    let (read, mut write) = tokio::io::split(tls);
                    let mut lines = BufReader::new(read).lines();
                    if write.write_all(b"220 ready\r\n").await.is_err() {
                        return;
                    }
                    while let Ok(Some(line)) = lines.next_line().await {
                        log.lock().unwrap().push(line.clone());
                        let cmd = line.split_whitespace().next().unwrap_or("").to_uppercase();
                        let reply = match cmd.as_str() {
                            "USER" => "331 password please\r\n".to_string(),
                            "PASS" => "230 logged in\r\n".to_string(),
                            "PWD" => "257 \"/\" is current\r\n".to_string(),
                            "PASV" => format!(
                                "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                                data_port / 256,
                                data_port % 256
                            ),
                            "STOR" => {
                                let (tcp, _) = data_listener.accept().await.unwrap();
                                if write.write_all(b"150 send it\r\n").await.is_err() {
                                    return;
                                }
                                let mut data = acceptor.accept(tcp).await.unwrap();
                                let mut received = vec![0u8; expected];
                                let _ = data.read_exact(&mut received).await;
                                let (tcp, _) = data.into_inner();
                                tcp.set_zero_linger().unwrap();
                                drop(tcp);
                                "552 Quota exceeded.\r\n".to_string()
                            }
                            "QUIT" => {
                                let _ = write.write_all(b"221 bye\r\n").await;
                                return;
                            }
                            _ => "200 ok\r\n".to_string(),
                        };
                        if write.write_all(reply.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (port, log)
    }

    /// FTPS, a file the server refuses once it has the data (`552`) and
    /// resets the data connection: our TLS close then fails, and `finish`
    /// reported that failure instead of the `552`. "Connection reset" /
    /// "broken pipe" read as a stale session, so the upload redialled and
    /// sent the whole file a second time. The refusal is the answer now,
    /// and the file goes out once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_ftps_upload_refused_after_the_data_is_sent_once() {
        const SIZE: usize = 1000;
        let (port, log) = ftps_server_refusing_after_the_data(SIZE).await;
        let mut provider = FtpProvider::new(FtpConfig {
            host: "localhost".to_string(),
            port,
            username: "u".to_string(),
            password: "p".to_string().into(),
            tls_mode: FtpTlsMode::Implicit,
            verify_cert: false,
            initial_path: None,
            trust_pasv_address: false,
        });
        provider.connect().await.expect("the dial must succeed");
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("f.bin");
        std::fs::write(&local, vec![7u8; SIZE]).unwrap();
        // Hold the upload after its last byte, so the server's reset is in
        // before our close_notify goes out: the order a server that checks
        // its quota at the end produces on a real network.
        let hold: Box<dyn Fn(u64, u64) + Send> = Box::new(|sent, total| {
            if sent == total {
                std::thread::sleep(Duration::from_millis(300));
            }
        });
        let outcome = tokio::time::timeout(
            Duration::from_secs(20),
            provider.upload(local.to_str().unwrap(), "/f.bin", Some(hold)),
        )
        .await
        .expect("the upload must end");
        let stors = log
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.starts_with("STOR"))
            .count();
        assert_eq!(stors, 1, "the refused file was sent again: {outcome:?}");
        // U6: the verdict keeps its status typed, never the reply's text.
        assert!(
            matches!(outcome, Err(ProviderError::FtpRefused { code: 552, .. })),
            "{outcome:?}"
        );
    }

    /// CodeRabbit on #950: an upload dropped mid-write (a cancelled transfer)
    /// left the session in place, its data channel open and its reply owed,
    /// and the next command would have waited for that reply with no
    /// deadline. The session is taken: the next operation dials again.
    #[tokio::test]
    async fn an_upload_dropped_mid_write_takes_the_session() {
        let (port, _) = scripted_server(Script {
            retr_payload: Vec::new(),
            retr_reply: "226 done\r\n",
            retr_reply_after_early_close: "426 Connection closed; transfer aborted.\r\n",
            stor_reply: "226 done\r\n",
            stor_stalls: true,
            stor_abor_late: false,
        })
        .await;
        let mut provider = connected(port).await;
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("f.bin");
        // More than the socket buffers hold, so the writes stall.
        std::fs::write(&local, vec![0u8; 64 * 1024 * 1024]).unwrap();
        let dropped = tokio::time::timeout(
            Duration::from_millis(500),
            provider.upload(local.to_str().unwrap(), "/f.bin", None),
        )
        .await
        .is_err();
        assert!(
            dropped,
            "the upload was meant to stall until it was dropped"
        );
        assert!(
            provider.stream.is_none(),
            "the session outlived an upload dropped mid-write"
        );
    }

    /// APPE appends at the end the file has when it runs, not at the offset
    /// the caller measured: a server still storing the interrupted upload's
    /// last bytes would get part of the tail twice, at exit 0.
    #[tokio::test]
    async fn an_ftp_upload_resumes_only_at_the_byte_the_server_holds() {
        let (port, log) = scripted_server(Script {
            retr_payload: Vec::new(),
            retr_reply: "226 done\r\n",
            retr_reply_after_early_close: "426 Connection closed; transfer aborted.\r\n",
            stor_reply: "226 done\r\n",
            stor_stalls: false,
            stor_abor_late: false,
        })
        .await;
        let mut provider = connected(port).await;
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("f.bin");
        std::fs::write(&local, b"0123456789").unwrap();
        let local = local.to_str().unwrap();
        let sent = |log: &Arc<Mutex<Vec<String>>>| {
            let log = log.lock().unwrap();
            log.iter().filter(|line| line.starts_with("APPE")).count()
        };

        // Grown past the measured offset: nothing is sent.
        let grown = provider.resume_upload(local, "/held-6.bin", 4, None).await;
        assert!(
            matches!(&grown, Err(ProviderError::TransferFailed(m)) if m.contains("holds 6 bytes")),
            "{grown:?}"
        );
        assert_eq!(sent(&log), 0, "bytes were appended at the wrong place");

        // Grown between the check and the APPE: reported, never a success.
        let late = provider
            .resume_upload(local, "/held-4-then-12.bin", 4, None)
            .await;
        assert!(
            matches!(&late, Err(ProviderError::TransferFailed(m)) if m.contains("holds 12 bytes")),
            "{late:?}"
        );
        assert_eq!(sent(&log), 1);

        provider
            .resume_upload(local, "/held-4-then-10.bin", 4, None)
            .await
            .expect("the tail lands where the file ends");
        assert_eq!(sent(&log), 2);
    }

    /// The read that proves the partial can hand back its bytes and still lose
    /// the session, when the server never closes the transfer. The resume then
    /// dials again instead of failing with a proof already in hand.
    #[tokio::test]
    async fn a_resume_dials_again_when_the_proof_read_ended_the_session() {
        let (port, log) = scripted_server(Script {
            retr_payload: b"0123".to_vec(),
            // The verdict of the read never comes.
            retr_reply: "",
            retr_reply_after_early_close: "",
            stor_reply: "226 done\r\n",
            stor_stalls: false,
            stor_abor_late: false,
        })
        .await;
        let mut provider = connected(port).await;
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("f.bin");
        std::fs::write(&local, b"0123456789").unwrap();

        let proof = provider
            .read_range("/held-4-then-10.bin", 0, 4)
            .await
            .expect("the bytes are all here");
        assert_eq!(proof, b"0123");
        assert!(provider.stream.is_none(), "the read kept the session");

        provider
            .resume_upload(local.to_str().unwrap(), "/held-4-then-10.bin", 4, None)
            .await
            .expect("the resume dials again");
        let log = log.lock().unwrap();
        assert_eq!(log.iter().filter(|l| l.starts_with("APPE")).count(), 1);
    }

    /// So does the question that comes before the append: the resume asks the
    /// modification time, and a plan the size, right after that same read.
    #[tokio::test]
    async fn stat_and_size_dial_again_when_the_read_before_ended_the_session() {
        for ask in ["stat", "size"] {
            // One server each: a listing it never serves leaves its data
            // connection waiting, and the next read would be answered on it.
            let (port, _) = scripted_server(Script {
                retr_payload: b"0123".to_vec(),
                retr_reply: "",
                retr_reply_after_early_close: "",
                stor_reply: "226 done\r\n",
                stor_stalls: false,
                stor_abor_late: false,
            })
            .await;
            let mut provider = connected(port).await;
            provider.read_range("/held-4.bin", 0, 4).await.unwrap();
            assert!(provider.stream.is_none(), "the read kept the session");
            if ask == "size" {
                assert_eq!(provider.size("/held-4.bin").await.unwrap(), 4);
            } else {
                // This server lists nothing: what counts is that it was asked.
                let asked = provider.stat("/held-4.bin").await;
                assert!(
                    !matches!(asked, Err(ProviderError::NotConnected)),
                    "{asked:?}"
                );
            }
            assert!(provider.stream.is_some(), "{ask}: no session was dialled");
        }
    }

    /// A session the server ends instead of answering a SIZE, with a 421 or
    /// without a word, is dialled again and the question asked once more. A
    /// server that ends that one too has given no size.
    #[tokio::test]
    async fn a_size_is_asked_again_when_the_server_ends_the_session() {
        let (port, _) = scripted_server(Script {
            retr_payload: Vec::new(),
            retr_reply: "",
            retr_reply_after_early_close: "",
            stor_reply: "226 done\r\n",
            stor_stalls: false,
            stor_abor_late: false,
        })
        .await;
        for end in ["gone", "hangup"] {
            let mut provider = connected(port).await;
            let back = provider.size(&format!("/held-{end}-then-10.bin")).await;
            assert_eq!(back.expect(end), 10);
            let ended_again = format!("/held-{end}-then-{end}-then-10.bin");
            let lost = provider.size(&ended_again).await;
            assert!(lost.is_err(), "{end}: {lost:?}");
        }
    }

    /// A SIZE the server never answers ends by itself and takes the session,
    /// whose reply is still owed. Before the append nothing is sent. After it
    /// the length is asked once more on a new session: it can show a tail that
    /// landed after bytes it repeats, and a length nobody confirms is not a
    /// success, whatever the 226 said.
    #[tokio::test]
    async fn a_resume_does_not_wait_forever_for_a_size() {
        let (port, log) = scripted_server(Script {
            retr_payload: Vec::new(),
            retr_reply: "226 done\r\n",
            retr_reply_after_early_close: "426 Connection closed; transfer aborted.\r\n",
            stor_reply: "226 done\r\n",
            stor_stalls: false,
            stor_abor_late: false,
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("f.bin");
        std::fs::write(&local, b"0123456789").unwrap();
        let local = local.to_str().unwrap();
        for (remote, appends, error) in [
            ("/held-silence.bin", 0, Some("did not answer SIZE")),
            (
                "/held-4-then-silence.bin",
                1,
                Some("could not be confirmed"),
            ),
            (
                "/held-4-then-silence-then-12.bin",
                1,
                Some("holds 12 bytes"),
            ),
            ("/held-4-then-silence-then-10.bin", 1, None),
            // A session that answers with its own end: asked on another one.
            ("/held-4-then-gone-then-10.bin", 1, None),
        ] {
            let mut provider = connected(port).await;
            let outcome = tokio::time::timeout(
                SIZE_BUDGET * 5,
                provider.resume_upload(local, remote, 4, None),
            )
            .await
            .unwrap_or_else(|_| panic!("{remote}: still waiting for the SIZE"));
            match error {
                Some(text) => assert!(
                    matches!(&outcome, Err(e) if e.to_string().contains(text)),
                    "{remote}: {outcome:?}"
                ),
                None => assert!(outcome.is_ok(), "{remote}: {outcome:?}"),
            }
            let sent = log
                .lock()
                .unwrap()
                .iter()
                .filter(|line| **line == format!("APPE {remote}"))
                .count();
            assert_eq!(sent, appends, "{remote}");
        }
    }

    /// Two servers on one host, and two accounts that differ only in case,
    /// are different places: a record of one must not prove the other.
    #[test]
    fn the_resume_target_keeps_the_port_and_the_case_of_the_account() {
        let target = |port: u16, username: &str| {
            FtpProvider::new(FtpConfig {
                host: "Files.Example".to_string(),
                port,
                username: username.to_string(),
                password: secrecy::SecretString::from("x".to_string()),
                tls_mode: FtpTlsMode::None,
                verify_cert: false,
                initial_path: None,
                trust_pasv_address: false,
            })
            .resume_target("/file.bin")
            .expect("FTP can append")
        };
        assert_eq!(target(2021, "ann").host, "files.example:2021");
        assert_ne!(target(2021, "ann"), target(2121, "ann"));
        assert_ne!(target(2021, "ann"), target(2021, "Ann"));
    }

    /// The same once the data is sent and the server's verdict is awaited,
    /// on every transfer that reads one through the channel: dropped there,
    /// each left a reply owed on a session it handed on.
    #[tokio::test]
    async fn a_transfer_dropped_while_its_verdict_is_owed_takes_the_session() {
        let (port, _) = scripted_server(Script {
            retr_payload: b"0123456789".to_vec(),
            // The verdict never comes.
            retr_reply: "",
            retr_reply_after_early_close: "",
            stor_reply: "",
            stor_stalls: false,
            stor_abor_late: false,
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("f.bin").to_str().unwrap().to_string();
        let wait = Duration::from_millis(500);
        for op in [
            "download",
            "download_to_bytes",
            "read_range",
            "resume_download",
            "upload",
            "resume_upload",
        ] {
            std::fs::write(&local, b"012").unwrap();
            let mut provider = connected(port).await;
            let dropped = match op {
                "download" => tokio::time::timeout(wait, provider.download("/f.bin", &local, None))
                    .await
                    .is_err(),
                "download_to_bytes" => {
                    tokio::time::timeout(wait, provider.download_to_bytes("/f.bin"))
                        .await
                        .is_err()
                }
                "read_range" => tokio::time::timeout(wait, provider.read_range("/f.bin", 0, 100))
                    .await
                    .is_err(),
                "resume_download" => {
                    tokio::time::timeout(wait, provider.resume_download("/f.bin", &local, 3, None))
                        .await
                        .is_err()
                }
                "upload" => tokio::time::timeout(wait, provider.upload(&local, "/f.bin", None))
                    .await
                    .is_err(),
                "resume_upload" => tokio::time::timeout(
                    wait,
                    provider.resume_upload(&local, "/held-1.bin", 1, None),
                )
                .await
                .is_err(),
                _ => unreachable!(),
            };
            assert!(dropped, "{op}: meant to be waiting for the verdict");
            assert!(
                provider.stream.is_none(),
                "{op}: the session outlived a transfer dropped with its verdict owed"
            );
        }
    }
}

#[cfg(test)]
pub(crate) mod walk_scope_tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    pub(crate) type Listings = &'static [(&'static str, &'static [&'static str])];

    #[derive(Clone, Copy)]
    enum FindFailureMode {
        Reply421,
        StallRestore,
        CloseAfter421,
        /// `/shown` opens once; every later CWD into it is refused with 550.
        RefuseReturnToShown,
        /// `PWD` reports the current folder without its leading `/`.
        RelativePwd,
    }

    /// One control connection of a server without MLSD that holds
    /// `listings`: each folder with the names its LIST rows carry (a name
    /// ending in `/` is a folder, the slash dropped). Paths are resolved
    /// against the working directory with `.` and `..` read as a server reads
    /// them; every DELE, RMD and STOR is logged with the path it reached.
    /// A LIST of `/busy` gets a `425`. `/www` is a link to `/public_html`.
    async fn serve_tree(
        stream: TcpStream,
        listings: Listings,
        log: Arc<Mutex<Vec<String>>>,
        mode: FindFailureMode,
    ) {
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        if write.write_all(b"220 ready\r\n").await.is_err() {
            return;
        }
        let mut data: Option<TcpListener> = None;
        let mut cwd = "/".to_string();
        let mut find_failed = false;
        let mut shown_opened = false;
        let held = |path: &str| listings.iter().any(|(folder, _)| *folder == path);
        while let Ok(Some(line)) = lines.next_line().await {
            let (cmd, argument) = line.split_once(' ').unwrap_or((line.as_str(), ""));
            let cmd = cmd.to_uppercase();
            let argument = argument.trim().to_string();
            let resolve = |cwd: &str, argument: &str| {
                let path = if argument.starts_with('/') {
                    crate::sync_core::walk_path_key(argument)
                } else {
                    crate::sync_core::walk_path_key(&format!("{cwd}/{argument}"))
                };
                match path.strip_prefix("/www") {
                    Some(rest) => format!("/public_html{rest}"),
                    None => path,
                }
            };
            let reply = match cmd.as_str() {
                "USER" => "331 password please\r\n".to_string(),
                "PASS" => "230 logged in\r\n".to_string(),
                "FEAT" => "211-Features:\r\n UTF8\r\n211 End\r\n".to_string(),
                "MLST" | "MLSD" => "500 Unknown command\r\n".to_string(),
                "PWD" => {
                    let reported = if matches!(mode, FindFailureMode::RelativePwd) && cwd != "/" {
                        cwd.trim_start_matches('/')
                    } else {
                        cwd.as_str()
                    };
                    format!("257 \"{reported}\" is current\r\n")
                }
                "CWD" => {
                    let target = resolve(&cwd, &argument);
                    if matches!(mode, FindFailureMode::StallRestore) && find_failed && target == "/"
                    {
                        // Leave CWD unanswered until the client drops the session.
                        while let Ok(Some(_)) = lines.next_line().await {}
                        return;
                    }
                    if matches!(mode, FindFailureMode::RefuseReturnToShown)
                        && target == "/shown"
                        && std::mem::replace(&mut shown_opened, true)
                    {
                        "550 Failed to change directory.\r\n".to_string()
                    } else if target.ends_with("/down") {
                        find_failed = true;
                        if matches!(mode, FindFailureMode::CloseAfter421) {
                            let _ = write.write_all(b"421 Service not available.\r\n").await;
                            let _ = write.shutdown().await;
                            return;
                        }
                        "421 Service not available.\r\n".to_string()
                    } else if held(&target) {
                        cwd = target;
                        "250 Directory changed\r\n".to_string()
                    } else {
                        "550 Failed to change directory.\r\n".to_string()
                    }
                }
                "DELE" | "RMD" => {
                    log.lock()
                        .unwrap()
                        .push(format!("{cmd} {}", resolve(&cwd, &argument)));
                    "250 Done\r\n".to_string()
                }
                "RNFR" => "350 Ready for RNTO\r\n".to_string(),
                "RNTO" => "250 Renamed\r\n".to_string(),
                "PASV" => {
                    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let port = listener.local_addr().unwrap().port();
                    data = Some(listener);
                    format!(
                        "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                        port / 256,
                        port % 256
                    )
                }
                "LIST" => {
                    let target = match argument.as_str() {
                        "" | "-a" => cwd.clone(),
                        other => resolve(&cwd, other),
                    };
                    if target == "/busy" {
                        let reply = b"425 Can't open data connection.\r\n";
                        if write.write_all(reply).await.is_err() {
                            return;
                        }
                        continue;
                    }
                    let names = listings
                        .iter()
                        .find(|(folder, _)| *folder == target)
                        .map_or(&[][..], |(_, names)| *names);
                    let listing: String = names
                        .iter()
                        .map(|name| match name.strip_suffix('/') {
                            Some(folder) => {
                                format!("drwxr-xr-x 1 u g 0 Jan 01 2024 {folder}\r\n")
                            }
                            None => format!("-rw-r--r-- 1 u g 3 Jan 01 2024 {name}\r\n"),
                        })
                        .collect();
                    if write
                        .write_all(b"150 Here comes the listing\r\n")
                        .await
                        .is_err()
                    {
                        return;
                    }
                    if let Some(listener) = data.take() {
                        if let Ok((mut socket, _)) = listener.accept().await {
                            let _ = socket.write_all(listing.as_bytes()).await;
                            let _ = socket.shutdown().await;
                        }
                    }
                    "226 Transfer complete\r\n".to_string()
                }
                "STOR" => {
                    log.lock()
                        .unwrap()
                        .push(format!("STOR {}", resolve(&cwd, &argument)));
                    if write.write_all(b"150 Send it\r\n").await.is_err() {
                        return;
                    }
                    if let Some(listener) = data.take() {
                        if let Ok((mut socket, _)) = listener.accept().await {
                            let _ = tokio::io::copy(&mut socket, &mut tokio::io::sink()).await;
                        }
                    }
                    "226 Transfer complete\r\n".to_string()
                }
                "QUIT" => {
                    let _ = write.write_all(b"221 bye\r\n").await;
                    return;
                }
                _ => "200 ok\r\n".to_string(),
            };
            if write.write_all(reply.as_bytes()).await.is_err() {
                return;
            }
        }
    }

    /// A [`serve_tree`] server on a local port, and its DELE/RMD log. The
    /// legacy FTP session's walks (`crate::ftp::FtpManager`) are tested on it
    /// too.
    pub(crate) async fn tree_server(listings: Listings) -> (u16, Arc<Mutex<Vec<String>>>) {
        tree_server_with_restore_mode(listings, FindFailureMode::Reply421).await
    }

    /// A [`tree_server`] that lets a session into `/shown` once and refuses
    /// every later CWD into it: a session that leaves `/shown` cannot go back.
    pub(crate) async fn tree_server_refusing_return_to_shown(
        listings: Listings,
    ) -> (u16, Arc<Mutex<Vec<String>>>) {
        tree_server_with_restore_mode(listings, FindFailureMode::RefuseReturnToShown).await
    }

    /// A [`tree_server`] whose `PWD` reports relative paths (`shown` for `/shown`).
    pub(crate) async fn tree_server_with_relative_pwd(
        listings: Listings,
    ) -> (u16, Arc<Mutex<Vec<String>>>) {
        tree_server_with_restore_mode(listings, FindFailureMode::RelativePwd).await
    }

    async fn tree_server_with_restore_mode(
        listings: Listings,
        mode: FindFailureMode,
    ) -> (u16, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let log: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&log);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                if matches!(mode, FindFailureMode::CloseAfter421) {
                    seen.lock().unwrap().push("ACCEPT_CONTROL".to_string());
                }
                tokio::spawn(serve_tree(stream, listings, Arc::clone(&seen), mode));
            }
        });
        (port, log)
    }

    /// A connected provider on a [`serve_tree`] server, and its DELE/RMD log.
    pub(crate) async fn provider_on_tree(
        listings: Listings,
    ) -> (FtpProvider, Arc<Mutex<Vec<String>>>) {
        provider_on_tree_with_restore_mode(listings, FindFailureMode::Reply421).await
    }

    async fn provider_on_tree_with_restore_mode(
        listings: Listings,
        mode: FindFailureMode,
    ) -> (FtpProvider, Arc<Mutex<Vec<String>>>) {
        let (port, log) = tree_server_with_restore_mode(listings, mode).await;
        let mut provider = FtpProvider::new(FtpConfig {
            host: "127.0.0.1".to_string(),
            port,
            username: "u".to_string(),
            password: "p".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: false,
            initial_path: None,
            trust_pasv_address: false,
        });
        provider
            .connect()
            .await
            .expect("connect to the tree server");
        (provider, log)
    }

    /// `/x` holds `a.txt` and the folder `d`; the root holds `keep.txt` and
    /// `/y` holds `y.txt`. Each case adds a LIST row whose name points the
    /// walk elsewhere: an absolute name, which the listing takes as the path
    /// itself (`/`, the folder listed, `/y`), or a relative one with `..`.
    const STRAY_ROWS: [Listings; 4] = [
        &[
            ("/", &["keep.txt", "x/", "y/"]),
            ("/x", &["a.txt", "d/", "//"]),
            ("/x/d", &["b.txt"]),
            ("/y", &["y.txt"]),
        ],
        &[
            ("/", &["keep.txt", "x/", "y/"]),
            ("/x", &["a.txt", "d/"]),
            ("/x/d", &["b.txt", "/x/d/"]),
            ("/y", &["y.txt"]),
        ],
        &[
            ("/", &["keep.txt", "x/", "y/"]),
            ("/x", &["a.txt", "d/", "/y/"]),
            ("/x/d", &["b.txt"]),
            ("/y", &["y.txt"]),
        ],
        &[
            ("/", &["keep.txt", "x/", "y/"]),
            ("/x", &["a.txt", "d/", "up/../../"]),
            ("/x/d", &["b.txt"]),
            ("/y", &["y.txt"]),
        ],
    ];

    /// A recursive delete never deletes outside its folder, whatever the
    /// LIST rows name, ends, and fails rather than report a partial delete.
    #[tokio::test]
    async fn a_recursive_delete_never_leaves_its_folder() {
        for listings in STRAY_ROWS {
            let (mut provider, log) = provider_on_tree(listings).await;
            let outcome = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                provider.rmdir_recursive("/x"),
            )
            .await
            .expect("the delete ends");
            let log = log.lock().unwrap().clone();
            assert!(outcome.is_err(), "{listings:?}: {log:?}");
            assert!(
                log.iter().all(|call| call
                    .split_once(' ')
                    .is_some_and(|(_, path)| path.starts_with("/x/"))),
                "{listings:?}: {log:?}"
            );
        }
    }

    /// A row that cannot be read may be the file about to be uploaded: the
    /// scan saw no such file, and `STOR` would replace it. Only the names such
    /// a row may hold are refused, whichever session of the account uploads.
    #[tokio::test]
    async fn an_upload_does_not_replace_a_file_the_listing_could_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("f");
        std::fs::write(&local, b"new").unwrap();
        let local = local.to_str().unwrap();
        let (mut provider, log) = provider_on_tree(&[
            ("/", &["a.txt\r\nd broken a.txt lost.txt", "ok/"]),
            ("/ok", &["b.txt"]),
        ])
        .await;
        // Nothing was listed yet: uploaded as before.
        provider.upload(local, "/lost.txt", None).await.unwrap();
        let (rows, gaps) = provider.list_with_gaps("/").await.unwrap();
        assert!(gaps && !rows.iter().any(|row| row.name == "lost.txt"));
        assert!(!provider.list_with_gaps("/ok").await.unwrap().1);
        log.lock().unwrap().clear();

        let mut worker = provider.clone_for_transfer().unwrap();
        for held in ["/lost.txt", "/Lost.txt", "/broken/new.txt"] {
            for session in [&mut provider as &mut dyn StorageProvider, worker.as_mut()] {
                let refused = session.upload(local, held, None).await;
                assert!(
                    matches!(refused, Err(ProviderError::AlreadyExists(_))),
                    "{held}: {refused:?}"
                );
            }
        }
        assert!(log.lock().unwrap().is_empty(), "nothing was sent");
        // `a.txt` stands in the unread row too, but was read on its own.
        for free in ["/a.txt", "/new.txt", "/ok/lost.txt"] {
            worker.upload(local, free, None).await.unwrap();
        }
        assert_eq!(
            *log.lock().unwrap(),
            ["STOR /a.txt", "STOR /new.txt", "STOR /ok/lost.txt"]
        );
    }

    /// An empty LIST of a folder that cannot be entered proves nothing: the row
    /// of its parent that may hide the folder still counts.
    #[tokio::test]
    async fn an_empty_listing_of_a_refused_folder_does_not_free_its_names() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("f");
        std::fs::write(&local, b"new").unwrap();
        let (mut provider, log) = provider_on_tree(&[("/", &["a.txt\r\nd broken x"])]).await;
        assert!(provider.list_with_gaps("/").await.unwrap().1);
        assert!(provider.list("/x").await.is_err());
        let refused = provider
            .upload(local.to_str().unwrap(), "/x/lost.txt", None)
            .await;
        assert!(
            matches!(refused, Err(ProviderError::AlreadyExists(_))),
            "{refused:?}"
        );
        assert!(log.lock().unwrap().is_empty(), "nothing was sent");
    }

    /// A renamed folder keeps the files its listing could not show.
    #[tokio::test]
    async fn an_unread_row_follows_a_renamed_folder() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("f");
        std::fs::write(&local, b"new").unwrap();
        let local = local.to_str().unwrap();
        let (mut provider, log) =
            provider_on_tree(&[("/", &["old/"]), ("/old", &["a.txt\r\nd broken lost.txt"])]).await;
        assert!(provider.list_with_gaps("/old").await.unwrap().1);
        provider.rename("/old", "/new").await.unwrap();
        let refused = provider.upload(local, "/new/lost.txt", None).await;
        assert!(
            matches!(refused, Err(ProviderError::AlreadyExists(_))),
            "{refused:?}"
        );
        provider.upload(local, "/new/free.txt", None).await.unwrap();
        assert_eq!(*log.lock().unwrap(), ["STOR /new/free.txt"]);
    }

    /// A folder removed and made again holds none of the rows read before.
    #[tokio::test]
    async fn a_removed_folder_takes_its_unread_rows_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("f");
        std::fs::write(&local, b"new").unwrap();
        let local = local.to_str().unwrap();
        let (mut provider, _log) =
            provider_on_tree(&[("/", &["x/"]), ("/x", &["a.txt\r\nd broken lost.txt"])]).await;
        assert!(provider.list_with_gaps("/x").await.unwrap().1);
        assert!(provider.upload(local, "/x/lost.txt", None).await.is_err());
        provider.rmdir("/x").await.unwrap();
        provider.upload(local, "/x/lost.txt", None).await.unwrap();
    }

    /// AeroCloud enters its folder and lists `.`, then uploads by the path it
    /// was configured with, which can be a link: `/www` for `/public_html`.
    #[tokio::test]
    async fn an_unread_row_is_found_under_the_other_name_of_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("f");
        std::fs::write(&local, b"new").unwrap();
        let local = local.to_str().unwrap();
        let tree: Listings = &[
            ("/", &["public_html/"]),
            ("/public_html", &["a.txt\r\nd broken lost.txt"]),
        ];
        for start in [None, Some("/www".to_string())] {
            let (mut provider, log) = provider_on_tree(tree).await;
            if start.is_some() {
                provider.disconnect().await.unwrap();
                provider.config.initial_path = start;
                provider.connect().await.unwrap();
            } else {
                provider.cd("/www").await.unwrap();
            }
            assert_eq!(provider.pwd().await.unwrap(), "/public_html");
            assert!(provider.list_with_gaps(".").await.unwrap().1);
            let mut worker = provider.clone_for_transfer().unwrap();
            for held in ["/www/lost.txt", "/public_html/lost.txt"] {
                let refused = worker.upload(local, held, None).await;
                assert!(
                    matches!(refused, Err(ProviderError::AlreadyExists(_))),
                    "{held}: {refused:?}"
                );
            }
            assert!(log.lock().unwrap().is_empty(), "nothing was sent");
            worker.upload(local, "/www/new.txt", None).await.unwrap();
        }
    }

    /// A server that answers `PWD` with a drive (`C:/Users/u`): the listing of
    /// the current folder and an upload into it name the same folder.
    #[tokio::test]
    async fn an_unread_row_is_found_again_under_a_drive_path() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("f");
        std::fs::write(&local, b"new").unwrap();
        let local = local.to_str().unwrap();
        let (mut provider, log) = provider_on_tree(&[("/", &["a.txt\r\nd broken lost.txt"])]).await;
        provider.current_path = "C:/Users/u".to_string();
        assert!(provider.list_with_gaps(".").await.unwrap().1);
        for held in ["lost.txt", "C:/Users/u/lost.txt", "C:\\Users\\u\\lost.txt"] {
            let refused = provider.upload(local, held, None).await;
            assert!(
                matches!(refused, Err(ProviderError::AlreadyExists(_))),
                "{held}: {refused:?}"
            );
        }
        assert!(log.lock().unwrap().is_empty(), "nothing was sent");
    }

    /// A worker dials on its first transfer and lands in the profile's start
    /// folder: a relative name is looked up there, not in the root.
    #[tokio::test]
    async fn a_worker_looks_up_a_relative_upload_in_its_start_folder() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("f");
        std::fs::write(&local, b"new").unwrap();
        let local = local.to_str().unwrap();
        let (mut provider, log) = provider_on_tree(&[
            ("/", &["a.txt\r\nd broken free.txt", "ok/"]),
            ("/ok", &["b.txt\r\nd broken lost.txt"]),
        ])
        .await;
        for folder in ["/", "/ok"] {
            assert!(provider.list_with_gaps(folder).await.unwrap().1);
        }
        provider.connection_spec.as_mut().unwrap().initial_path = Some("/ok".to_string());

        let mut worker = provider.clone_for_transfer().unwrap();
        let refused = worker.upload(local, "lost.txt", None).await;
        assert!(
            matches!(refused, Err(ProviderError::AlreadyExists(_))),
            "{refused:?}"
        );
        assert!(log.lock().unwrap().is_empty(), "nothing was sent");

        let mut worker = provider.clone_for_transfer().unwrap();
        worker.upload(local, "free.txt", None).await.unwrap();
        assert_eq!(*log.lock().unwrap(), ["STOR /ok/free.txt"]);
    }

    /// A row that cannot be read deep in the tree refuses the delete while
    /// every file is still there; the same tree without it goes, children first.
    #[tokio::test]
    async fn an_unread_row_in_a_subfolder_refuses_the_delete_before_the_first_file() {
        const UNREAD: Listings = &[
            ("/", &["x/"]),
            ("/x", &["a.txt", "d/"]),
            ("/x/d", &["b.txt\r\nbroken"]),
        ];
        const READ: Listings = &[
            ("/", &["x/"]),
            ("/x", &["a.txt", "d/"]),
            ("/x/d", &["b.txt"]),
        ];
        let (mut provider, log) = provider_on_tree(UNREAD).await;
        let warnings = crate::providers::CallWarnings::default();
        let outcome = warnings.scope(provider.rmdir_recursive("/x")).await;
        assert!(
            matches!(outcome, Err(ProviderError::ParseError(_))),
            "{outcome:?}"
        );
        assert!(log.lock().unwrap().is_empty(), "{log:?}");

        let (mut provider, log) = provider_on_tree(READ).await;
        provider.rmdir_recursive("/x").await.unwrap();
        assert_eq!(
            *log.lock().unwrap(),
            ["DELE /x/a.txt", "DELE /x/d/b.txt", "RMD /x/d", "RMD /x"]
        );
    }

    /// A subfolder that is gone leaves the rest of the search. A server that
    /// stops answering fails it: the folders after it could not be read either.
    #[tokio::test]
    async fn a_find_skips_a_gone_folder_and_fails_on_a_server_failure() {
        const GONE: Listings = &[("/x", &["a.txt", "gone/"])];
        let (mut provider, _) = provider_on_tree(GONE).await;
        let found = provider.find("/x", "*.txt").await.unwrap();
        assert_eq!(found.len(), 1, "{found:?}");

        const DOWN: Listings = &[("/x", &["a.txt", "down/"])];
        let (mut provider, _) = provider_on_tree(DOWN).await;
        let outcome = provider.find("/x", "*.txt").await;
        assert!(outcome.is_err(), "{outcome:?}");
        assert_eq!(provider.current_path, "/", "the folder is restored");
    }

    #[tokio::test]
    async fn a_failed_find_drops_a_session_whose_cwd_restore_never_answers() {
        let (mut provider, _) = provider_on_tree_with_restore_mode(
            &[("/", &["keep.txt", "x/"]), ("/x", &["down/"])],
            FindFailureMode::StallRestore,
        )
        .await;
        let outcome =
            tokio::time::timeout(std::time::Duration::from_secs(8), provider.find("/x", "*"))
                .await
                .expect("the five-second restore bound ends the search");
        assert!(outcome.is_err());
        assert!(
            provider.stream.is_none(),
            "a late CWD reply must not reach another command"
        );
        assert_eq!(provider.current_path, "/");
        // A listing does not dial a missing stream implicitly. The caller gets
        // NotConnected until an explicit connect establishes a fresh session.
        assert!(matches!(
            provider.list("/").await,
            Err(ProviderError::NotConnected)
        ));
        provider
            .connect()
            .await
            .expect("explicitly reconnect after the dropped session");
        let entries = provider
            .list("/")
            .await
            .expect("list on the fresh control stream");
        assert!(entries.iter().any(|entry| entry.name == "keep.txt"));
    }

    /// After a closed 421 socket, the existing LIST retry must use a newly
    /// accepted control connection, not report success on the dead session.
    #[tokio::test]
    async fn a_failed_find_observes_a_control_connection_closed_after_421() {
        let (mut provider, log) = provider_on_tree_with_restore_mode(
            &[("/", &["keep.txt", "x/"]), ("/x", &["down/"])],
            FindFailureMode::CloseAfter421,
        )
        .await;
        let accepted_connections = || {
            log.lock()
                .unwrap()
                .iter()
                .filter(|event| event.as_str() == "ACCEPT_CONTROL")
                .count()
        };
        assert_eq!(accepted_connections(), 1);
        let outcome =
            tokio::time::timeout(std::time::Duration::from_secs(8), provider.find("/x", "*"))
                .await
                .expect("the closed control stream cannot stall restore");
        assert!(outcome.is_err());
        assert!(
            provider.stream.is_some(),
            "a synchronous restore failure retains the handle"
        );
        assert_eq!(provider.current_path, "/");
        let before_listing = accepted_connections();
        let entries = provider
            .list("/")
            .await
            .expect("LIST retries the closed connection");
        assert!(
            accepted_connections() > before_listing,
            "LIST must reconnect, not reuse a dead socket"
        );
        assert!(provider.is_connected());
        assert_eq!(provider.current_path, "/");
        let mut names: Vec<_> = entries.iter().map(|entry| entry.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["keep.txt", "x"]);
    }

    #[tokio::test]
    async fn cd_reconnects_once_after_a_failed_find_and_keeps_its_relative_base() {
        let (mut provider, log) = provider_on_tree_with_restore_mode(
            &[
                ("/", &["home/", "x/"]),
                ("/home", &["sub/"]),
                ("/home/sub", &[]),
                ("/x", &["down/"]),
            ],
            FindFailureMode::CloseAfter421,
        )
        .await;
        provider.cd("/home").await.unwrap();
        assert!(provider.find("/x", "*").await.is_err());
        assert!(provider.stream.is_some());
        assert_eq!(provider.current_path, "/home");
        let before = log.lock().unwrap().len();
        provider
            .cd("sub")
            .await
            .expect("retry relative CWD on a fresh connection");
        assert_eq!(log.lock().unwrap().len(), before + 1, "one redial only");
        assert_eq!(provider.current_path, "/home/sub");
        assert_eq!(provider.pwd().await.unwrap(), "/home/sub");
    }

    #[tokio::test]
    async fn pwd_reconnects_once_after_a_failed_find_and_restores_the_saved_directory() {
        let (mut provider, log) = provider_on_tree_with_restore_mode(
            &[("/", &["home/", "x/"]), ("/home", &[]), ("/x", &["down/"])],
            FindFailureMode::CloseAfter421,
        )
        .await;
        provider.cd("/home").await.unwrap();
        assert!(provider.find("/x", "*").await.is_err());
        assert!(provider.stream.is_some());
        assert_eq!(provider.current_path, "/home");
        let before = log.lock().unwrap().len();
        assert_eq!(
            provider.pwd().await.expect("retry PWD after reconnect"),
            "/home"
        );
        assert_eq!(provider.current_path, "/home");
        assert_eq!(log.lock().unwrap().len(), before + 1, "one redial only");
    }

    /// Windows CI, #1520: an OS-coded abort (os error 10053) lets a read
    /// redial, but neither widens the stale predicate nor resends an upload.
    #[cfg(windows)]
    #[test]
    fn a_windows_abort_redials_a_read_but_never_resends_an_upload() {
        let abort = ProviderError::ConnectionFailed("Connection error: Connessione interrotta dal software del computer host. (os error 10053)".into());
        assert!(FtpProvider::read_may_redial(&abort));
        assert!(!FtpProvider::is_stale_data_connection_error(&abort));
        assert!(!FtpProvider::is_desync_before_transfer_error(&abort));
        let reset = ProviderError::TransferFailed(
            "Connessione in corso interrotta forzatamente dall'host remoto. (os error 10054)"
                .into(),
        );
        assert!(FtpProvider::read_may_redial(&reset));
        assert!(!FtpProvider::is_desync_before_transfer_error(&reset));
    }

    #[test]
    fn closed_listing_retry_handles_windows_abort_without_widening_data_replay() {
        let abort = ProviderError::ConnectionFailed("Connection error: An established connection was aborted by the software in your host machine. (os error 10053)".into());
        assert!(FtpProvider::closed_listing_failure(
            &abort,
            AfterSiteReply::Closed
        ));
        assert!(!FtpProvider::closed_listing_failure(
            &abort,
            AfterSiteReply::Clean
        ));
        assert!(
            !FtpProvider::is_stale_data_connection_error(&abort),
            "do not widen the predicate used by writes"
        );
        for err in [
            ProviderError::NotConnected,
            ProviderError::ServerError("421 closing control connection".into()),
            ProviderError::InvalidPath("550 refused".into()),
            ProviderError::NotFound("absent".into()),
        ] {
            assert!(!FtpProvider::closed_listing_failure(
                &err,
                AfterSiteReply::Closed
            ));
        }
    }

    #[tokio::test]
    async fn navigation_does_not_redial_for_a_normal_refusal_or_a_live_malformed_reply() {
        let (mut provider, log) =
            provider_on_tree_with_restore_mode(&[("/", &[])], FindFailureMode::CloseAfter421).await;
        let before = log.lock().unwrap().len();
        assert!(matches!(
            provider.cd("/missing").await,
            Err(ProviderError::InvalidPath(_))
        ));
        assert_eq!(log.lock().unwrap().len(), before);
        assert!(
            !provider
                .closed_control_failure(&FtpError::BadResponse)
                .await
        );
        assert!(
            !provider
                .closed_control_failure(&FtpError::UnexpectedResponse(suppaftp::types::Response {
                    status: Status::FileUnavailable,
                    body: b"550 Permission denied".to_vec(),
                }))
                .await
        );
        assert!(
            !provider
                .closed_control_failure(&FtpError::ConnectionError(std::io::Error::from(
                    std::io::ErrorKind::TimedOut
                )))
                .await
        );
    }

    #[tokio::test]
    async fn a_find_fails_when_its_root_cannot_be_listed() {
        let (mut provider, _) = provider_on_tree(&[("/", &[])]).await;
        assert!(provider.find("/missing-root", "*").await.is_err());
        assert_eq!(provider.current_path, "/");
    }

    /// A search follows only folders inside the one searched, once each.
    #[tokio::test]
    async fn a_find_never_leaves_its_folder() {
        for listings in STRAY_ROWS {
            let (mut provider, _) = provider_on_tree(listings).await;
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
}

/// A command abandoned before its reply (a cancelled foreground listing) leaves
/// the control channel out of step: the disconnect that follows sends no QUIT
/// and does not wait for one.
#[cfg(test)]
mod abandoned_command_tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    /// How the scripted server treats a passive-mode request (`PASV`/`EPSV`).
    #[derive(Clone, Copy, PartialEq)]
    enum Passive {
        /// Answered at once, like every other command.
        Answered,
        /// Never answered, as a server stuck on it does.
        Silent,
        /// Answered late: once the test releases it, after the client has
        /// given up on it.
        Late,
        /// Passive mode answered at once; a `DELE` answered late, once the
        /// test releases it.
        LateDele,
    }

    /// What the server logs when a control connection ends, after every
    /// line it read from it.
    const CLOSED: &str = "<CONNECTION CLOSED>";

    /// What the server logs once a late reply has been written to the
    /// connection that asked for it.
    const LATE_REPLY_WRITTEN: &str = "<LATE REPLY WRITTEN>";

    /// Every line the server logged, with the control connection it came
    /// on: 1 for the first the client opened, 2 for the next, and so on.
    type Log = Mutex<Vec<(usize, String)>>;

    /// A server that logs every command line and answers each one, the
    /// passive-mode request as `passive` says. It keeps reading, so a QUIT
    /// sent afterwards would still reach the log, and logs [`CLOSED`] when the
    /// client closes. A late reply waits for the returned `release`.
    async fn server(passive: Passive) -> (u16, Arc<Log>, Arc<tokio::sync::Notify>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let log = Arc::new(Mutex::new(Vec::new()));
        let release = Arc::new(tokio::sync::Notify::new());
        let server_log = Arc::clone(&log);
        let server_release = Arc::clone(&release);
        tokio::spawn(async move {
            let mut connections = 0;
            while let Ok((stream, _)) = listener.accept().await {
                connections += 1;
                let connection = connections;
                let log = Arc::clone(&server_log);
                let release = Arc::clone(&server_release);
                tokio::spawn(async move {
                    serve(stream, passive, connection, &log, &release).await;
                    log.lock().unwrap().push((connection, CLOSED.to_string()));
                });
            }
        });
        (port, log, release)
    }

    async fn serve(
        stream: tokio::net::TcpStream,
        passive: Passive,
        connection: usize,
        log: &Log,
        release: &tokio::sync::Notify,
    ) {
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        if write.write_all(b"220 ready\r\n").await.is_err() {
            return;
        }
        while let Ok(Some(line)) = lines.next_line().await {
            log.lock().unwrap().push((connection, line.clone()));
            let cmd = line.split_whitespace().next().unwrap_or("").to_uppercase();
            let late = matches!(
                (cmd.as_str(), passive),
                ("PASV" | "EPSV", Passive::Late) | ("DELE", Passive::LateDele)
            );
            let reply = match cmd.as_str() {
                "PASV" | "EPSV" if passive == Passive::Silent => continue,
                "PASV" | "EPSV" if passive == Passive::Late => {
                    release.notified().await;
                    "227 Entering Passive Mode (127,0,0,1,0,1)\r\n"
                }
                "DELE" if passive == Passive::LateDele => {
                    release.notified().await;
                    "250 deleted\r\n"
                }
                "USER" => "331 password please\r\n",
                "PASS" => "230 logged in\r\n",
                "PWD" => "257 \"/\" is current\r\n",
                "CWD" => "250 ok\r\n",
                "QUIT" => "221 bye\r\n",
                _ => "200 ok\r\n",
            };
            if write.write_all(reply.as_bytes()).await.is_err() {
                return;
            }
            if late {
                log.lock()
                    .unwrap()
                    .push((connection, LATE_REPLY_WRITTEN.to_string()));
            }
        }
    }

    async fn connected(port: u16) -> FtpProvider {
        let mut provider = FtpProvider::new(FtpConfig {
            host: "127.0.0.1".to_string(),
            port,
            username: "u".to_string(),
            password: "p".to_string().into(),
            tls_mode: FtpTlsMode::None,
            verify_cert: false,
            initial_path: None,
            trust_pasv_address: false,
        });
        provider.connect().await.expect("the dial must succeed");
        provider
    }

    fn sent(log: &Log, command: &str) -> bool {
        sent_any(log, &[command])
    }

    fn sent_any(log: &Log, commands: &[&str]) -> bool {
        log.lock().unwrap().iter().any(|(_, line)| {
            let line = line.to_uppercase();
            commands
                .iter()
                .any(|command| line.starts_with(&command.to_uppercase()))
        })
    }

    /// The lines of one control connection that start with `command`.
    fn on(log: &Log, connection: usize, command: &str) -> Vec<String> {
        log.lock()
            .unwrap()
            .iter()
            .filter(|(on, line)| {
                *on == connection && line.to_uppercase().starts_with(&command.to_uppercase())
            })
            .map(|(_, line)| line.clone())
            .collect()
    }

    /// Waits until every control connection the client opened has closed.
    async fn until_all_closed(log: &Log) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (opened, closed) = {
                let log = log.lock().unwrap();
                let opened = log.iter().map(|(on, _)| *on).max().unwrap_or(0);
                let closed = log.iter().filter(|(_, line)| line == CLOSED).count();
                (opened, closed)
            };
            if opened > 0 && closed == opened {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "a control connection stayed open: {:?}",
                log.lock().unwrap()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Waits until the server has read `command` (or logged [`CLOSED`] or
    /// [`LATE_REPLY_WRITTEN`]): a fixed wait is too short on a busy runner,
    /// or lets a late line pass.
    async fn until_sent(log: &Log, command: &str) {
        until_any_sent(log, &[command]).await;
    }

    /// [`until_sent`] for the first of `commands` the server reads, under
    /// one deadline: a waiter per command would let one fail while another
    /// command is already in the log.
    async fn until_any_sent(log: &Log, commands: &[&str]) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !sent_any(log, commands) {
            assert!(
                Instant::now() < deadline,
                "the server never read any of {commands:?}: {:?}",
                log.lock().unwrap()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// A listing dropped while the server sits on PASV disconnects at once, with no QUIT.
    #[tokio::test]
    async fn a_cancelled_listing_is_closed_at_once_without_quit() {
        let (port, log, _release) = server(Passive::Silent).await;
        let mut provider = connected(port).await;
        // What a Cancel of the foreground listing does: the listing future is
        // dropped while it waits for the passive-mode reply.
        let passive = until_any_sent(&log, &["PASV", "EPSV"]);
        tokio::select! {
            biased;
            _ = provider.list("/") => panic!("the server never answers the passive-mode request"),
            _ = passive => {}
        }

        let started = Instant::now();
        provider.disconnect().await.unwrap();
        let took = started.elapsed();
        // A QUIT waiting for its reply would take the whole budget.
        assert!(took < GOODBYE_BUDGET / 2, "the disconnect took {took:?}");
        assert!(!provider.is_connected());
        until_sent(&log, CLOSED).await;
        assert!(!sent(&log, "QUIT"), "{:?}", log.lock().unwrap());
    }

    /// Commands that came back leave nothing marked: the disconnect still sends QUIT.
    #[tokio::test]
    async fn a_disconnect_after_finished_commands_still_says_goodbye() {
        let (port, log, _release) = server(Passive::Answered).await;
        let mut provider = connected(port).await;
        provider.cd("/").await.unwrap();
        provider.pwd().await.unwrap();
        provider.disconnect().await.unwrap();
        until_sent(&log, CLOSED).await;
        assert!(sent(&log, "QUIT"), "{:?}", log.lock().unwrap());
    }

    /// When the late reply of an abandoned command reaches the first
    /// connection, relative to the next command: already written and
    /// waiting there (the unread-reply check catches it), or still held by
    /// the server while the next command runs (only the abandoned-command
    /// mark can tell).
    #[derive(Clone, Copy, Debug)]
    enum LateReply {
        Queued,
        Outstanding,
    }

    /// Lets the late reply go before the next command when it is
    /// [`LateReply::Queued`], and waits until the client can read it: the
    /// server having written it is not enough, the bytes must have reached
    /// the client's side of the first connection, where the same
    /// non-consuming peek the next command makes ([`FtpProvider::reply_pending`])
    /// sees them. Otherwise the next command could redial for the
    /// abandoned-command mark alone and leave the queued case untested.
    async fn before_next_command(
        order: LateReply,
        provider: &FtpProvider,
        log: &Log,
        release: &tokio::sync::Notify,
    ) {
        if let LateReply::Queued = order {
            release.notify_one();
            until_sent(log, LATE_REPLY_WRITTEN).await;
            let deadline = Instant::now() + Duration::from_secs(10);
            while !provider.reply_pending().await {
                assert!(
                    Instant::now() < deadline,
                    "the late reply never reached the client: {:?}",
                    log.lock().unwrap()
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }

    /// Checks the next command ran on a fresh session, then, when the late
    /// reply was still held, lets it go and waits until the first connection
    /// is closed: the server's next late reply then belongs to the second.
    async fn after_next_command(order: LateReply, log: &Log, release: &tokio::sync::Notify) {
        let logins = log
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, line)| line.to_uppercase().starts_with("USER"))
            .count();
        assert_eq!(logins, 2, "{order:?}: {:?}", log.lock().unwrap());
        // The next command went to the fresh session, not to the first: the
        // first has no PWD after the abandoned command, and the last PWD is
        // the second session's (`connect` sends its own while logging in).
        let full = log.lock().unwrap().clone();
        let abandoned = full
            .iter()
            .position(|(on, line)| {
                *on == 1 && ["DELE", "PASV", "EPSV"].iter().any(|c| line.starts_with(c))
            })
            .expect("the abandoned command is in the log");
        assert!(
            !full[abandoned..]
                .iter()
                .any(|(on, line)| *on == 1 && line == "PWD"),
            "{order:?}: {full:?}"
        );
        assert_eq!(
            full.iter()
                .rev()
                .find(|(_, line)| line == "PWD")
                .map(|(on, _)| *on),
            Some(2),
            "{order:?}: {full:?}"
        );
        if let LateReply::Outstanding = order {
            assert!(
                !sent(log, LATE_REPLY_WRITTEN),
                "{order:?}: the late reply went out before the next command ended"
            );
            release.notify_one();
            until_sent(log, CLOSED).await;
        }
    }

    /// M3: a delete dropped after its `DELE` was sent (a Cancel) leaves its
    /// reply to come. The next command redials instead of reading that
    /// `250` as its own answer, whether it is already there or still to
    /// come, and a later delete works on the new session.
    #[tokio::test]
    async fn a_cancelled_delete_leaves_no_late_reply_for_the_next_command() {
        for order in [LateReply::Queued, LateReply::Outstanding] {
            let (port, log, release) = server(Passive::LateDele).await;
            let mut provider = connected(port).await;
            tokio::select! {
                biased;
                _ = provider.delete("/a.txt") => panic!("the DELE reply comes after the client gave up"),
                _ = until_sent(&log, "DELE") => {}
            }
            before_next_command(order, &provider, &log, &release).await;
            let path = tokio::time::timeout(Duration::from_secs(5), provider.pwd())
                .await
                .unwrap_or_else(|_| panic!("{order:?}: the command must end"))
                .unwrap_or_else(|e| {
                    panic!("{order:?}: the command must succeed on a fresh session: {e:?}")
                });
            assert_eq!(path, "/");
            after_next_command(order, &log, &release).await;
            {
                // The fixture holds every DELE reply. This one stays held
                // until the server has read the command, and the delete must
                // still be waiting then: a delete that returned without
                // reading its own reply would end here.
                let second = provider.delete("/b.txt");
                tokio::pin!(second);
                // `biased`: the delete is polled first on every wake, so a
                // delete already done cannot lose the race to the log check.
                tokio::select! {
                    biased;
                    ended = &mut second => {
                        panic!("{order:?}: the delete ended before its reply came: {ended:?}")
                    }
                    _ = until_sent(&log, "DELE /b.txt") => {}
                }
                // And once more right before the release: a zero timeout
                // polls the delete first.
                if let Ok(ended) = tokio::time::timeout(Duration::ZERO, &mut second).await {
                    panic!("{order:?}: the delete ended before its reply came: {ended:?}");
                }
                release.notify_one();
                tokio::time::timeout(Duration::from_secs(5), second)
                    .await
                    .unwrap_or_else(|_| panic!("{order:?}: the delete must end"))
                    .unwrap_or_else(|e| {
                        panic!("{order:?}: the delete must read its own reply: {e:?}")
                    });
            }
            provider.disconnect().await.unwrap();
            until_all_closed(&log).await;
            // Each delete on its own session: the abandoned one on the first,
            // the next one on the fresh session the redial opened, and no third.
            let full = log.lock().unwrap().clone();
            assert_eq!(on(&log, 1, "DELE"), ["DELE /a.txt"], "{order:?}: {full:?}");
            assert_eq!(on(&log, 2, "DELE"), ["DELE /b.txt"], "{order:?}: {full:?}");
            assert!(on(&log, 3, "USER").is_empty(), "{order:?}: {full:?}");
        }
    }

    /// After an abandoned listing whose reply comes late, the next command
    /// redials instead of reading it, whether it is already there or still
    /// to come. Read there, it would be taken as that command's reply.
    #[tokio::test]
    async fn the_next_command_after_an_abandoned_one_redials_instead_of_reading_its_late_reply() {
        for order in [LateReply::Queued, LateReply::Outstanding] {
            let (port, log, release) = server(Passive::Late).await;
            let mut provider = connected(port).await;
            let passive = until_any_sent(&log, &["PASV", "EPSV"]);
            tokio::select! {
                biased;
                _ = provider.list("/") => panic!("the passive-mode reply comes after the client gave up"),
                _ = passive => {}
            }
            before_next_command(order, &provider, &log, &release).await;
            let path = tokio::time::timeout(Duration::from_secs(5), provider.pwd())
                .await
                .unwrap_or_else(|_| panic!("{order:?}: the command must end"))
                .unwrap_or_else(|e| {
                    panic!("{order:?}: the command must succeed on a fresh session: {e:?}")
                });
            assert_eq!(path, "/");
            after_next_command(order, &log, &release).await;
            provider.disconnect().await.unwrap();
        }
    }
}
