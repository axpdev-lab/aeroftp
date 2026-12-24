//! SSH Remote Shell module
//!
//! Opens interactive shell sessions over SSH to remote servers.
//! Reuses the same russh library and authentication flow as the SFTP provider.
//! Each shell session has its own SSH connection.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use russh::client::AuthResult;
use russh::client::{self, Config, Handle, Handler, Msg};
use russh::keys::{self, known_hosts, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::{Channel, ChannelId, ChannelMsg};
use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tauri::{AppHandle, Emitter, State};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpStream, ToSocketAddrs};
use tokio::sync::{oneshot, Mutex, OwnedSemaphorePermit, Semaphore};

/// SSH handler for shell connections (key verification reuses known_hosts)
struct ShellSshHandler {
    host: String,
    port: u16,
}

impl ShellSshHandler {
    fn new(host: &str, port: u16) -> Self {
        Self {
            host: host.to_string(),
            port,
        }
    }
}

impl Handler for ShellSshHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        // See the sibling handlers for the full reasoning and the two edits
        // that would make this arm live: `providers/sftp.rs`,
        // `host_key_check.rs`, `aerorsync/russh_session_transport.rs`. In
        // short: the certificate arm is unreachable while
        // `Preferred::host_key_certificates` stays empty, and refusing keeps
        // today's behaviour exactly. Whoever enables host certificates must
        // come back to all FOUR of these first.
        let server_public_key = match server_public_key {
            PublicKeyOrCertificate::PublicKey { key, .. } => key,
            PublicKeyOrCertificate::Certificate(_) => {
                tracing::warn!(
                    "SSH Shell: refusing a host certificate; certificate algorithms are not \
                     offered by this client, so this should be unreachable"
                );
                return Ok(false);
            }
        };
        match known_hosts::check_known_hosts(&self.host, self.port, server_public_key) {
            Ok(true) => Ok(true),
            Ok(false) => {
                // SEC-P1-06: Host not in known_hosts: reject here.
                // Frontend must call sftp_check_host_key + sftp_accept_host_key first.
                tracing::warn!(
                    "SSH Shell: Host key for {} not pre-approved via TOFU dialog: rejecting",
                    self.host
                );
                Ok(false)
            }
            Err(keys::Error::KeyChanged { line }) => {
                tracing::error!(
                    "SSH Shell: REJECTING {} - host key changed at line {} (possible MITM)",
                    self.host,
                    line
                );
                Ok(false)
            }
            Err(e) => {
                // SEC: Reject on unknown errors: do not silently accept.
                tracing::error!(
                    "SSH Shell: REJECTING {} - known_hosts verification error: {}",
                    self.host,
                    e
                );
                Ok(false)
            }
        }
    }
}

/// An SSH shell session with handle for writing and channel ID
struct SshShellSession {
    handle: Handle<ShellSshHandler>,
    channel_id: ChannelId,
    /// Lets the reader start; taken by [`ssh_shell_ready`].
    ready: Option<oneshot::Sender<()>>,
    /// Its place among the [`MAX_SSH_SESSIONS`], given back with it.
    _place: OwnedSemaphorePermit,
    /// Reader task that pumps `ChannelMsg` into the `ssh-shell-data-*` event
    /// stream. Wrapping in `AbortOnDrop` guarantees the task is cancelled
    /// when the session is removed from the map: previously the JoinHandle
    /// was discarded and the reader kept decoding bytes into emits for dead
    /// sessions until the remote SSH side finally sent EOF.
    _reader: crate::util::AbortOnDrop<()>,
}

/// Maximum concurrent SSH shell sessions, those still opening included
/// (matches PTY limit)
const MAX_SSH_SESSIONS: usize = 20;

/// Global state for SSH shell sessions
pub struct SshShellState {
    sessions: HashMap<String, SshShellSession>,
    next_id: u64,
    places: Arc<Semaphore>,
    /// The sessions still opening, by the id their caller chose. Dropping the
    /// sender ends the opening.
    openings: HashMap<String, oneshot::Sender<()>>,
}

impl SshShellState {
    /// A place for one more session, taken before it opens and held until it
    /// ends, so shells opening at the same time cannot pass the limit
    /// together. Err when all are taken.
    fn take_place(&self) -> Result<OwnedSemaphorePermit, String> {
        self.places.clone().try_acquire_owned().map_err(|_| {
            format!(
                "SSH session limit reached ({} max). Close existing sessions first.",
                MAX_SSH_SESSIONS
            )
        })
    }
}

impl Default for SshShellState {
    fn default() -> Self {
        Self {
            sessions: HashMap::new(),
            next_id: 1,
            places: Arc::new(Semaphore::new(MAX_SSH_SESSIONS)),
            openings: HashMap::new(),
        }
    }
}

pub type SshShellManager = Arc<Mutex<SshShellState>>;

pub fn create_ssh_shell_state() -> SshShellManager {
    Arc::new(Mutex::new(SshShellState::default()))
}

/// Take a place for one more session and run `open` in it, for as long as
/// `limit` and until `opening_id` is closed. The place is given back at once
/// when it does not open.
async fn open_in_place<T>(
    state: &SshShellManager,
    opening_id: &str,
    limit: Duration,
    open: impl std::future::Future<Output = Result<T, String>>,
) -> Result<(T, OwnedSemaphorePermit), String> {
    let (place, closed) = {
        let mut mgr = state.lock().await;
        let place = mgr.take_place()?;
        let (closer, closed) = oneshot::channel::<()>();
        mgr.openings.insert(opening_id.to_string(), closer);
        (place, closed)
    };
    let opened = tokio::select! {
        biased;
        _ = closed => Err("The terminal was closed while it was opening".to_string()),
        opened = tokio::time::timeout(limit, open) => opened.unwrap_or_else(|_| {
            Err(format!(
                "The server did not open a session within {} s",
                limit.as_secs()
            ))
        }),
    };
    state.lock().await.openings.remove(opening_id);
    Ok((opened?, place))
}

/// The socket of a session that is opening. russh reads and writes it in a
/// task of its own, which goes on when the opening is dropped: during the key
/// exchange nothing else ends it, and the server would see the connection stay
/// for as long as the inactivity limit. So the socket itself fails once the
/// [`Opening`] it belongs to is gone, and that ends the task.
struct OpeningStream {
    socket: TcpStream,
    opening: OpeningState,
}

enum OpeningState {
    Pending(oneshot::Receiver<()>),
    /// The session opened: a plain socket from here on.
    Done,
    Dropped,
}

/// Held while a session opens. Dropping it closes the connection.
struct Opening(oneshot::Sender<()>);

impl Opening {
    /// The session is open, and its handle ends it from now on.
    fn done(self) {
        let _ = self.0.send(());
    }
}

impl OpeningStream {
    /// Err once the opening was dropped. Polled with every read and write, so
    /// that the task waiting for either is woken by it.
    fn check(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        if let OpeningState::Pending(opening) = &mut self.opening {
            match Pin::new(opening).poll(cx) {
                Poll::Ready(Ok(())) => self.opening = OpeningState::Done,
                Poll::Ready(Err(_)) => self.opening = OpeningState::Dropped,
                Poll::Pending => {}
            }
        }
        match self.opening {
            OpeningState::Dropped => Err(io::ErrorKind::ConnectionAborted.into()),
            _ => Ok(()),
        }
    }
}

impl AsyncRead for OpeningStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.check(cx)?;
        Pin::new(&mut self.socket).poll_read(cx, buf)
    }
}

impl AsyncWrite for OpeningStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.check(cx)?;
        Pin::new(&mut self.socket).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.check(cx)?;
        Pin::new(&mut self.socket).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}

/// [`client::connect`], for a session whose opening can be given up on.
async fn connect<H: Handler<Error = russh::Error> + Send + 'static>(
    config: Config,
    addr: impl ToSocketAddrs,
    handler: H,
) -> Result<(Handle<H>, Opening), russh::Error> {
    let socket = TcpStream::connect(addr).await?;
    let (opening, dropped) = oneshot::channel();
    let stream = OpeningStream {
        socket,
        opening: OpeningState::Pending(dropped),
    };
    let handle = client::connect_stream(Arc::new(config), stream, handler).await?;
    Ok((handle, Opening(opening)))
}

/// Open an SSH shell session to a remote server.
///
/// `opening_id` is the caller's own: [`ssh_shell_close`] with it ends the
/// opening before there is a session id.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn ssh_shell_open(
    app: AppHandle,
    state: State<'_, SshShellManager>,
    opening_id: String,
    host: String,
    port: u16,
    username: String,
    password: Option<String>,
    private_key_path: Option<String>,
    key_passphrase: Option<String>,
) -> Result<String, String> {
    let open = connect_shell(
        &host,
        port,
        &username,
        password.as_deref(),
        private_key_path.as_deref(),
        key_passphrase.as_deref(),
    );
    let ((handle, channel, answered), place) =
        open_in_place(state.inner(), &opening_id, OPEN_LIMIT, open).await?;

    let channel_id = channel.id();

    // Held until the session is in the map: a reader that ends at once must
    // find the entry it removes.
    let mut mgr = state.lock().await;
    let session_id = format!("ssh-shell-{}", mgr.next_id);
    mgr.next_id += 1;

    let event_name = format!("pty-output-{}", session_id);
    let close_event = format!("ssh-shell-closed-{}", session_id);

    // Spawn read task FIRST, then store the session with the AbortOnDrop
    // reader wrapped inside. When the session is removed from the map (either
    // by explicit close or because the remote side closed), the reader task
    // is cancelled deterministically.
    let app_clone = app.clone();
    let session_id_clone = session_id.clone();
    let state_clone = state.inner().clone();
    let (ready, on_ready) = oneshot::channel();
    let reader = crate::util::AbortOnDrop::spawn(async move {
        read_channel(channel, answered, on_ready, READY_LIMIT, |text| {
            let _ = app_clone.emit(&event_name, text);
        })
        .await;
        let _ = app_clone.emit(&close_event, "closed");
        let mut mgr = state_clone.lock().await;
        mgr.sessions.remove(&session_id_clone);
    });

    mgr.sessions.insert(
        session_id.clone(),
        SshShellSession {
            handle,
            channel_id,
            ready: Some(ready),
            _place: place,
            _reader: reader,
        },
    );
    drop(mgr);

    Ok(format!("SSH shell opened [session:{}]", session_id))
}

/// Connect, log in and get a shell from the server.
async fn connect_shell(
    host: &str,
    port: u16,
    username: &str,
    password: Option<&str>,
    private_key_path: Option<&str>,
    key_passphrase: Option<&str>,
) -> Result<OpenedShell, String> {
    let config = Config {
        inactivity_timeout: Some(std::time::Duration::from_secs(120)),
        keepalive_interval: Some(std::time::Duration::from_secs(15)),
        keepalive_max: 3,
        preferred: crate::ssh_client_config::preferred(),
        ..Default::default()
    };

    let addr = format!("{}:{}", host, port);
    let (mut handle, opening) = connect(config, &addr, ShellSshHandler::new(host, port))
        .await
        .map_err(|e| format!("SSH connect failed: {}", e))?;

    // Authenticate. `none` first, as the SFTP provider does: an account the
    // server lets in with no credential (OpenWrt's root with no password
    // set) is reachable only through it.
    let mut authenticated = matches!(
        handle.authenticate_none(username).await,
        Ok(AuthResult::Success)
    );

    // Then the key
    if !authenticated {
        if let Some(key_path) = private_key_path {
            let path = std::path::Path::new(key_path);
            if path.exists() {
                if let Ok(key_data) = std::fs::read_to_string(path) {
                    if let Ok(key) = keys::decode_secret_key(&key_data, key_passphrase) {
                        let key_pair = PrivateKeyWithHashAlg::new(Arc::new(key), None);
                        if let Ok(AuthResult::Success) =
                            handle.authenticate_publickey(username, key_pair).await
                        {
                            authenticated = true;
                        }
                    }
                }
            }
        }
    }

    // Try password auth
    if !authenticated {
        if let Some(pw) = password {
            if let Ok(AuthResult::Success) = handle.authenticate_password(username, pw).await {
                authenticated = true;
            }
        }
    }

    if !authenticated {
        return Err("SSH authentication failed".to_string());
    }

    // Open shell channel with PTY
    let mut channel = handle
        .channel_open_session()
        .await
        .map_err(|e| format!("Open session: {}", e))?;

    channel
        .request_pty(true, "xterm-256color", 80, 24, 0, 0, &[])
        .await
        .map_err(|e| format!("Request PTY: {}", e))?;

    channel
        .request_shell(true)
        .await
        .map_err(|e| format!("Request shell: {}", e))?;

    // A refusal is this command's error, not an event of a session that never
    // came to be.
    let answered = await_shell(&mut channel, SHELL_REPLY_LIMIT).await?;
    opening.done();

    Ok((handle, channel, answered))
}

/// The connection, its shell channel, and what [`await_shell`] gave.
type OpenedShell = (
    Handle<ShellSshHandler>,
    Channel<Msg>,
    (Vec<ChannelMsg>, OwedAnswers),
);

/// How long a session may take to open, from the connection to the shell.
/// russh waits for the server's greeting without a limit of its own. Long
/// enough for a login the user confirms on another device.
const OPEN_LIMIT: Duration = Duration::from_secs(120);

/// How long the server may take to answer the PTY and shell requests before
/// the terminal opens without the answer.
const SHELL_REPLY_LIMIT: Duration = Duration::from_secs(10);

/// How long the reader waits for [`ssh_shell_ready`] before it starts anyway.
const READY_LIMIT: Duration = Duration::from_secs(5);

/// How long after a refusal that came late the answer to the other request may
/// take, before the user is told that the shell is in doubt.
const OTHER_ANSWER_LIMIT: Duration = Duration::from_secs(1);

/// What the server may send before it answers the shell request: it is kept in
/// memory until the terminal listens. Far above any greeting.
const EARLY_OUTPUT_LIMIT: usize = 1024 * 1024;

const SHELL_REFUSED: &str = "The server refused to open a shell";

/// Shown when the server refused one request and left the other unanswered.
const SHELL_UNCONFIRMED: &str =
    "The server refused a request and did not confirm the shell: it may not allow one";

/// The answers the server still owes to the PTY and the shell request.
///
/// Both requests want a reply and SSH answers a channel's requests in order
/// (RFC 4254 section 5.4), so the first is the PTY's and the second the
/// shell's. A shell can run without a PTY; without a shell nothing will ever
/// arrive, and an SFTP-only server may keep the channel open in silence.
struct OwedAnswers {
    left: u8,
    /// Whether one of the answers given is a refusal.
    refused: bool,
}

impl OwedAnswers {
    /// Whether `msg` is the server refusing the shell.
    fn refuses_shell(&mut self, msg: &ChannelMsg) -> bool {
        if !matches!(msg, ChannelMsg::Success | ChannelMsg::Failure) {
            return false;
        }
        let is_shell_answer = self.left == 1;
        self.left = self.left.saturating_sub(1);
        let refusal = matches!(msg, ChannelMsg::Failure);
        self.refused |= refusal;
        is_shell_answer && refusal
    }

    /// Whether the only answer in time was a refusal. A server that skips an
    /// answer, against the RFC, makes "no PTY, and nothing about the shell"
    /// and "nothing about the PTY, and no shell" the same bytes: the shell may
    /// work, so it is kept, and the user is told that it may not.
    fn leaves_shell_in_doubt(&self) -> bool {
        self.left > 0 && self.refused
    }
}

/// Wait for the server's answers to the PTY and the shell request, and
/// return what it sent before them, for the reader to show, with the answers
/// not given within `limit`, for the reader to watch for. More output than
/// [`EARLY_OUTPUT_LIMIT`] before the answers is an error.
async fn await_shell(
    channel: &mut Channel<Msg>,
    limit: Duration,
) -> Result<(Vec<ChannelMsg>, OwedAnswers), String> {
    let mut early = Vec::new();
    let mut early_size = 0;
    let mut owed = OwedAnswers {
        left: 2,
        refused: false,
    };
    let deadline = tokio::time::Instant::now() + limit;
    while owed.left > 0 {
        let Ok(msg) = tokio::time::timeout_at(deadline, channel.wait()).await else {
            break;
        };
        match msg {
            Some(ChannelMsg::Eof | ChannelMsg::Close) | None => {
                return Err("The server closed the channel without opening a shell".to_string())
            }
            Some(msg) if owed.refuses_shell(&msg) => return Err(SHELL_REFUSED.to_string()),
            Some(msg) => {
                if let ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } = &msg {
                    // With the message itself, so that a flood of tiny ones
                    // counts for what it holds.
                    early_size += data.len() + std::mem::size_of::<ChannelMsg>();
                    if early_size > EARLY_OUTPUT_LIMIT {
                        return Err(
                            "The server sent too much output without opening a shell".to_string()
                        );
                    }
                    early.push(msg);
                }
            }
        }
    }
    Ok((early, owed))
}

/// Read loop for an SSH shell channel: hands every piece of output to
/// `show`, in order, until the channel ends. Nothing is shown before `ready`
/// (or `ready_limit`), as events sent while nobody listens are lost; until
/// then the output waits in the channel.
async fn read_channel(
    mut channel: Channel<Msg>,
    (early, mut owed): (Vec<ChannelMsg>, OwedAnswers),
    ready: oneshot::Receiver<()>,
    ready_limit: Duration,
    mut show: impl FnMut(String),
) {
    let _ = tokio::time::timeout(ready_limit, ready).await;
    let mut told = owed.leaves_shell_in_doubt();
    if told {
        show(format!("{SHELL_UNCONFIRMED}\r\n"));
    }
    // When to say it of a refusal that comes only now. The other answer
    // usually follows at once and settles it.
    let mut tell_at = None;
    let mut early = early.into_iter();
    loop {
        // What came early was already checked for answers.
        let (msg, refused) = match early.next() {
            Some(msg) => (Some(msg), false),
            None => {
                let msg = match tell_at {
                    None => channel.wait().await,
                    Some(at) => match tokio::time::timeout_at(at, channel.wait()).await {
                        Ok(msg) => msg,
                        Err(_) => {
                            show(format!("{SHELL_UNCONFIRMED}\r\n"));
                            told = true;
                            tell_at = None;
                            continue;
                        }
                    },
                };
                let refused = msg.as_ref().is_some_and(|m| owed.refuses_shell(m));
                if !owed.leaves_shell_in_doubt() {
                    tell_at = None;
                } else if !told && tell_at.is_none() {
                    tell_at = Some(tokio::time::Instant::now() + OTHER_ANSWER_LIMIT);
                }
                (msg, refused)
            }
        };
        if refused {
            show(format!("{SHELL_REFUSED}\r\n"));
            break;
        }
        match msg {
            Some(ChannelMsg::Data { data }) | Some(ChannelMsg::ExtendedData { data, .. }) => {
                show(String::from_utf8_lossy(&data).to_string());
            }
            Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => {
                break;
            }
            _ => {}
        }
    }
}

/// The frontend listens for the session's events: let its output through.
#[tauri::command]
pub async fn ssh_shell_ready(
    state: State<'_, SshShellManager>,
    session_id: String,
) -> Result<(), String> {
    let mut mgr = state.lock().await;
    let session = mgr
        .sessions
        .get_mut(&session_id)
        .ok_or("SSH shell session not found")?;
    if let Some(ready) = session.ready.take() {
        let _ = ready.send(());
    }
    Ok(())
}

/// Write data to an SSH shell session
#[tauri::command]
pub async fn ssh_shell_write(
    state: State<'_, SshShellManager>,
    session_id: String,
    data: String,
) -> Result<(), String> {
    let mgr = state.lock().await;
    let session = mgr
        .sessions
        .get(&session_id)
        .ok_or("SSH shell session not found")?;

    session
        .handle
        .data(session.channel_id, data.into_bytes())
        .await
        .map_err(|_| "SSH write error".to_string())?;

    Ok(())
}

/// Resize an SSH shell session PTY
///
/// Note: russh Handle doesn't expose window_change directly.
/// Resize is handled by opening a new PTY request or is a no-op
/// if the server doesn't support it through the current API.
#[tauri::command]
pub async fn ssh_shell_resize(
    _state: State<'_, SshShellManager>,
    _session_id: String,
    _cols: u32,
    _rows: u32,
) -> Result<(), String> {
    // window_change is only available on Channel/ChannelWriteHalf which is consumed by the read task.
    // This is a known limitation: the terminal will use the initial 80x24 size.
    // A future refactor could use Channel::split() if russh exposes ChannelWriteHalf publicly.
    Ok(())
}

/// Close an SSH shell session, or end one still opening by the id its caller
/// gave to [`ssh_shell_open`]
#[tauri::command]
pub async fn ssh_shell_close(
    state: State<'_, SshShellManager>,
    session_id: String,
) -> Result<(), String> {
    let mut mgr = state.lock().await;
    mgr.openings.remove(&session_id);
    if let Some(session) = mgr.sessions.remove(&session_id) {
        let _ = session
            .handle
            .disconnect(russh::Disconnect::ByApplication, "", "en")
            .await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct AnyHost;

    impl Handler for AnyHost {
        type Error = russh::Error;
        async fn check_server_key(
            &mut self,
            _key: &PublicKeyOrCertificate,
        ) -> Result<bool, Self::Error> {
            Ok(true)
        }
    }

    /// Answers the PTY and the shell request as told (`None`: not at all),
    /// the PTY after `pty_delay` and the shell after `delay`, with `flood`
    /// more bytes of output before the answer. An accepted shell prints a prompt and, with
    /// `ends`, is over at once; otherwise the channel stays open.
    #[derive(Clone, Copy)]
    struct Answers {
        pty: Option<bool>,
        shell: Option<bool>,
        pty_delay: Duration,
        delay: Duration,
        flood: usize,
        ends: bool,
    }

    impl Answers {
        fn new(pty: Option<bool>, shell: Option<bool>) -> Self {
            Self {
                pty,
                shell,
                pty_delay: Duration::ZERO,
                delay: Duration::ZERO,
                flood: 0,
                ends: false,
            }
        }
    }

    fn answer(
        yes: Option<bool>,
        channel: ChannelId,
        session: &mut russh::server::Session,
    ) -> Result<(), russh::Error> {
        match yes {
            Some(true) => session.channel_success(channel),
            Some(false) => session.channel_failure(channel),
            None => Ok(()),
        }
    }

    impl russh::server::Handler for Answers {
        type Error = russh::Error;

        async fn auth_none(&mut self, _user: &str) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            _channel: Channel<russh::server::Msg>,
            reply: russh::server::ChannelOpenHandle,
            _session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }

        #[allow(clippy::too_many_arguments)]
        async fn pty_request(
            &mut self,
            channel: ChannelId,
            _term: &str,
            _col_width: u32,
            _row_height: u32,
            _pix_width: u32,
            _pix_height: u32,
            _modes: &[(russh::Pty, u32)],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            tokio::time::sleep(self.pty_delay).await;
            answer(self.pty, channel, session)
        }

        async fn shell_request(
            &mut self,
            channel: ChannelId,
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            tokio::time::sleep(self.delay).await;
            session.data(channel, b"motd".to_vec())?;
            if self.flood > 0 {
                session.data(channel, vec![b'x'; self.flood])?;
            }
            answer(self.shell, channel, session)?;
            if self.shell == Some(true) {
                session.data(channel, b"$ ".to_vec())?;
            }
            if self.ends {
                session.close(channel)?;
            }
            Ok(())
        }
    }

    /// A channel with the PTY and the shell requested of such a server, and
    /// the connection that keeps it alive.
    async fn requested(answers: Answers) -> (Handle<AnyHost>, Channel<Msg>) {
        let address = start_server(answers).await;
        let mut client = client::connect(Arc::new(Config::default()), address, AnyHost)
            .await
            .unwrap();
        assert!(matches!(
            client.authenticate_none("any").await.unwrap(),
            AuthResult::Success
        ));
        let channel = client.channel_open_session().await.unwrap();
        channel
            .request_pty(true, "xterm", 80, 24, 0, 0, &[])
            .await
            .unwrap();
        channel.request_shell(true).await.unwrap();
        (client, channel)
    }

    async fn start_server(answers: Answers) -> std::net::SocketAddr {
        let host_key =
            keys::PrivateKey::random(&mut rand_010::rng(), keys::Algorithm::Ed25519).unwrap();
        let config = Arc::new(russh::server::Config {
            keys: vec![host_key],
            ..Default::default()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            if let Ok(running) = russh::server::run_stream(config, stream, answers).await {
                let _ = running.await;
            }
        });
        address
    }

    const PLENTY: Duration = Duration::from_secs(20);
    const SHORT: Duration = Duration::from_millis(300);

    #[tokio::test]
    async fn a_refused_shell_is_an_error_with_or_without_a_pty() {
        for pty in [true, false] {
            let (_client, mut channel) = requested(Answers::new(Some(pty), Some(false))).await;
            let error = await_shell(&mut channel, PLENTY).await.err();
            assert_eq!(error.as_deref(), Some(SHELL_REFUSED));
        }
    }

    /// A shell without a PTY is usable, and a server that leaves a request
    /// unanswered is not refused.
    #[tokio::test]
    async fn a_shell_opens_without_a_pty_or_without_an_answer() {
        for (pty, shell, limit, still_owed) in [
            (Some(true), Some(true), PLENTY, 0),
            (Some(false), Some(true), PLENTY, 0),
            (Some(true), None, SHORT, 1),
        ] {
            let (_client, mut channel) = requested(Answers::new(pty, shell)).await;
            let (_, owed) = await_shell(&mut channel, limit).await.unwrap();
            assert_eq!(owed.left, still_owed, "{pty:?} {shell:?}");
            assert!(!owed.leaves_shell_in_doubt(), "{pty:?} {shell:?}");
        }
    }

    /// Output before the answer is kept up to a limit: past it the opening
    /// fails without waiting for an answer that may never come, below it a
    /// refusal is still a refusal.
    #[tokio::test]
    async fn output_before_the_answer_is_bounded() {
        let flooded = |flood, shell| Answers {
            flood,
            ..Answers::new(Some(true), shell)
        };
        let (_client, mut channel) = requested(flooded(EARLY_OUTPUT_LIMIT + 1, None)).await;
        let error = tokio::time::timeout(PLENTY, await_shell(&mut channel, PLENTY * 2))
            .await
            .expect("must not wait for the answer")
            .err()
            .expect("too much output is an error");
        assert!(error.contains("too much output"), "{error}");

        let (_client, mut channel) = requested(flooded(EARLY_OUTPUT_LIMIT / 2, Some(false))).await;
        let error = await_shell(&mut channel, PLENTY).await.err();
        assert_eq!(error.as_deref(), Some(SHELL_REFUSED));
    }

    /// With one place left, two shells opening at the same time are one
    /// shell and one limit error, whichever the server answers first, and a
    /// place comes back when its shell ends or fails to open.
    #[tokio::test]
    async fn shells_opening_together_do_not_pass_the_limit() {
        let state = create_ssh_shell_state();
        let open = |id: &'static str, shell: Option<bool>| {
            let state = state.clone();
            async move {
                let open = async {
                    let (_client, mut channel) = requested(Answers {
                        delay: SHORT,
                        ..Answers::new(Some(true), shell)
                    })
                    .await;
                    await_shell(&mut channel, PLENTY).await.map(|_| ())
                };
                let ((), place) = open_in_place(&state, id, PLENTY, open).await?;
                Ok::<_, String>(place)
            }
        };
        let mut stored = Vec::new();
        for _ in 1..MAX_SSH_SESSIONS {
            stored.push(state.lock().await.take_place().unwrap());
        }
        let (one, other) = tokio::join!(open("one", Some(true)), open("other", Some(true)));
        let (opened, refused): (Vec<_>, Vec<_>) =
            [one, other].into_iter().partition(|result| result.is_ok());
        assert_eq!((opened.len(), refused.len()), (1, 1));
        let error = refused.into_iter().next().unwrap().unwrap_err();
        assert!(error.contains("limit reached"), "{error}");

        stored.pop();
        assert_eq!(open("one", Some(false)).await.unwrap_err(), SHELL_REFUSED);
        let reopened = open("one", Some(true)).await;
        assert!(reopened.is_ok(), "{reopened:?}");
        assert!(open("one", Some(true)).await.is_err(), "full again");
    }

    /// Accepts connections and never answers a login, or never even greets.
    async fn start_silent_server(greets: bool) -> std::net::SocketAddr {
        struct NeverLogsIn;
        impl russh::server::Handler for NeverLogsIn {
            type Error = russh::Error;
            async fn auth_none(
                &mut self,
                _user: &str,
            ) -> Result<russh::server::Auth, russh::Error> {
                std::future::pending().await
            }
        }
        let host_key =
            keys::PrivateKey::random(&mut rand_010::rng(), keys::Algorithm::Ed25519).unwrap();
        let config = Arc::new(russh::server::Config {
            keys: vec![host_key],
            ..Default::default()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            if !greets {
                std::future::pending::<()>().await;
            }
            if let Ok(running) = russh::server::run_stream(config, stream, NeverLogsIn).await {
                let _ = running.await;
            }
        });
        address
    }

    /// An opening the server leaves hanging, at the greeting or at the login,
    /// ends when its tab is closed or its time is up, and its place is free
    /// again at once.
    #[tokio::test]
    async fn a_pending_opening_gives_its_place_back_when_closed_or_late() {
        for greets in [true, false] {
            for closed in [true, false] {
                let address = start_silent_server(greets).await;
                let state = create_ssh_shell_state();
                let (logging_in, reached) = oneshot::channel();
                let open = async {
                    if greets {
                        let mut client =
                            client::connect(Arc::new(Config::default()), address, AnyHost)
                                .await
                                .unwrap();
                        let _ = logging_in.send(());
                        let _ = client.authenticate_none("any").await;
                    } else {
                        let _ = logging_in.send(());
                        let _ =
                            client::connect(Arc::new(Config::default()), address, AnyHost).await;
                    }
                    Ok(())
                };
                let limit = if closed { PLENTY * 2 } else { SHORT * 5 };
                let opening = open_in_place(&state, "tab", limit, open);
                let close = async {
                    reached.await.unwrap();
                    tokio::time::sleep(SHORT).await;
                    let mut mgr = state.lock().await;
                    assert_eq!(mgr.places.available_permits(), MAX_SSH_SESSIONS - 1);
                    if closed {
                        assert!(mgr.openings.remove("tab").is_some());
                    }
                };
                let (opened, ()) =
                    tokio::time::timeout(PLENTY, async { tokio::join!(opening, close) })
                        .await
                        .expect("the opening must end");
                let error = opened.unwrap_err();
                let expected = if closed { "was closed" } else { "did not open" };
                assert!(error.contains(expected), "{error}");
                let mgr = state.lock().await;
                assert_eq!(mgr.places.available_permits(), MAX_SSH_SESSIONS);
                assert!(mgr.openings.is_empty());
            }
        }
    }

    /// A server that stalls the key exchange sees the connection end when the
    /// opening does, closed or late: russh's own task would keep it.
    #[tokio::test]
    async fn a_dropped_opening_closes_its_socket() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for closed in [true, false] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let (exchanging, reached) = oneshot::channel();
            let server = async move {
                let (mut peer, _) = listener.accept().await.unwrap();
                peer.write_all(b"SSH-2.0-stalls\r\n").await.unwrap();
                let mut received = Vec::new();
                // Its greeting and, after the line, its key exchange.
                while !received
                    .iter()
                    .position(|byte| *byte == b'\n')
                    .is_some_and(|end| received.len() > end + 1)
                {
                    assert!(peer.read_buf(&mut received).await.unwrap() > 0);
                }
                let _ = exchanging.send(());
                while matches!(peer.read_buf(&mut received).await, Ok(1..)) {}
            };
            let state = create_ssh_shell_state();
            let open = async {
                connect(Config::default(), address, AnyHost)
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            };
            let limit = if closed { PLENTY * 2 } else { SHORT * 5 };
            let opening = open_in_place(&state, "tab", limit, open);
            let close = async {
                reached.await.unwrap();
                if closed {
                    assert!(state.lock().await.openings.remove("tab").is_some());
                }
            };
            let (opened, (), ()) =
                tokio::time::timeout(PLENTY, async { tokio::join!(opening, close, server) })
                    .await
                    .expect("the server must see the connection end");
            assert!(opened.is_err());
        }
    }

    /// A session that opened keeps its connection when the opening is over.
    #[tokio::test]
    async fn an_opened_session_outlives_its_opening() {
        let address = start_server(Answers::new(Some(true), Some(true))).await;
        let (mut client, opening) = connect(Config::default(), address, AnyHost).await.unwrap();
        opening.done();
        tokio::time::sleep(SHORT).await;
        assert!(matches!(
            client.authenticate_none("any").await.unwrap(),
            AuthResult::Success
        ));
    }

    /// Nothing is shown while nobody listens; then all of it, in order, from
    /// before the answer to the end, even of a shell that ended at once.
    #[tokio::test]
    async fn output_waits_for_the_frontend_and_then_comes_in_order() {
        let (_client, mut channel) = requested(Answers {
            ends: true,
            ..Answers::new(Some(true), Some(true))
        })
        .await;
        let answered = await_shell(&mut channel, PLENTY).await.unwrap();
        let (ready, on_ready) = oneshot::channel();
        let (shown_tx, mut shown) = tokio::sync::mpsc::unbounded_channel();
        let reader = tokio::spawn(read_channel(
            channel,
            answered,
            on_ready,
            PLENTY,
            move |text| shown_tx.send(text).unwrap(),
        ));
        tokio::time::sleep(SHORT).await;
        assert!(shown.try_recv().is_err(), "shown before anyone listens");
        assert!(!reader.is_finished(), "ended before anyone listens");
        ready.send(()).unwrap();
        tokio::time::timeout(PLENTY, reader).await.unwrap().unwrap();
        let mut all = String::new();
        while let Ok(text) = shown.try_recv() {
            all.push_str(&text);
        }
        assert_eq!(all, "motd$ ");
    }

    /// A refusal that comes after the terminal opened is shown and ends it,
    /// and a frontend that never reports ready does not hold the output back.
    #[tokio::test]
    async fn a_late_refusal_ends_the_shell_even_without_a_ready_signal() {
        let (_client, mut channel) = requested(Answers {
            delay: SHORT * 4,
            ..Answers::new(Some(true), Some(false))
        })
        .await;
        let answered = await_shell(&mut channel, SHORT).await.unwrap();
        let (_ready, on_ready) = oneshot::channel();
        let mut all = String::new();
        tokio::time::timeout(
            PLENTY,
            read_channel(channel, answered, on_ready, SHORT, |text| {
                all.push_str(&text)
            }),
        )
        .await
        .expect("the refusal ends the reader");
        assert_eq!(all, format!("motd{SHELL_REFUSED}\r\n"));
    }

    /// A server that skips one answer and refuses the other: which one it
    /// refused cannot be known, so the terminal stays open and says so first.
    #[tokio::test]
    async fn a_refusal_with_the_other_answer_missing_is_reported() {
        for (pty, shell) in [(None, Some(false)), (Some(false), None)] {
            let (_client, mut channel) = requested(Answers::new(pty, shell)).await;
            let answered = await_shell(&mut channel, SHORT).await.unwrap();
            let (shown_tx, mut shown) = tokio::sync::mpsc::unbounded_channel();
            let (ready, on_ready) = oneshot::channel();
            ready.send(()).unwrap();
            let reader = crate::util::AbortOnDrop::spawn(read_channel(
                channel,
                answered,
                on_ready,
                PLENTY,
                move |text| shown_tx.send(text).unwrap(),
            ));
            let first = tokio::time::timeout(PLENTY, shown.recv()).await.unwrap();
            assert_eq!(
                first.as_deref(),
                Some(format!("{SHELL_UNCONFIRMED}\r\n").as_str()),
                "{pty:?} {shell:?}"
            );
            drop(reader);
        }
    }

    /// The same doubt when the refusal comes after the terminal opened, and
    /// none when the other answer follows it.
    #[tokio::test]
    async fn a_late_refusal_leaves_the_shell_in_doubt_only_without_the_other_answer() {
        for (shell, expected) in [
            (None, format!("motd{SHELL_UNCONFIRMED}\r\n")),
            (Some(true), "motd$ ".to_string()),
        ] {
            let (_client, mut channel) = requested(Answers {
                pty_delay: SHORT * 3,
                ..Answers::new(Some(false), shell)
            })
            .await;
            let answered = await_shell(&mut channel, SHORT).await.unwrap();
            assert_eq!(answered.1.left, 2, "both answers are late");
            let (shown_tx, mut shown) = tokio::sync::mpsc::unbounded_channel();
            let (ready, on_ready) = oneshot::channel();
            ready.send(()).unwrap();
            let reader = crate::util::AbortOnDrop::spawn(read_channel(
                channel,
                answered,
                on_ready,
                PLENTY,
                move |text| shown_tx.send(text).unwrap(),
            ));
            let mut all = String::new();
            let quiet = SHORT * 3 + OTHER_ANSWER_LIMIT * 2;
            while let Ok(Some(text)) = tokio::time::timeout(quiet, shown.recv()).await {
                all.push_str(&text);
            }
            assert_eq!(all, expected, "{shell:?}");
            drop(reader);
        }
    }
}
