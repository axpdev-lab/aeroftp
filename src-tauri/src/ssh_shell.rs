//! SSH Remote Shell module
//!
//! Opens interactive shell sessions over SSH to remote servers.
//! Logs in through the SFTP provider's own login, so a profile that connects
//! over SFTP opens its terminal with the same host-key check and credentials.
//! Each shell session has its own SSH connection.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::providers::sftp::{ssh_login_over, SshHandler};
use crate::providers::types::SftpConfig;
use crate::providers::ProviderError;
use russh::client::{self, Config, Handle, Handler, Msg};
use russh::{Channel, ChannelMsg, ChannelReadHalf, ChannelWriteHalf};
use secrecy::ExposeSecret;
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

/// An SSH shell session: its connection, and the half of its channel that
/// takes input and window sizes
struct SshShellSession {
    handle: Handle<SshHandler>,
    input: ChannelWriteHalf<Msg>,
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
    /// With what [`connect`] needs to see it dropped.
    fn new() -> (Self, oneshot::Receiver<()>) {
        let (opening, dropped) = oneshot::channel();
        (Self(opening), dropped)
    }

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

/// [`client::connect`], for a session whose [`Opening`] can be given up on.
async fn connect<H: Handler<Error = russh::Error> + Send + 'static>(
    config: Arc<Config>,
    addr: impl ToSocketAddrs,
    handler: H,
    dropped: oneshot::Receiver<()>,
) -> Result<Handle<H>, russh::Error> {
    let socket = TcpStream::connect(addr).await?;
    if config.nodelay {
        if let Err(e) = socket.set_nodelay(true) {
            tracing::warn!("SSH: set_nodelay failed: {e}");
        }
    }
    let stream = OpeningStream {
        socket,
        opening: OpeningState::Pending(dropped),
    };
    client::connect_stream(config, stream, handler).await
}

/// [`client::connect`], closing the socket and ending russh's session task
/// promptly if the future is dropped during the handshake (for example by a
/// timeout or caller cancellation).
pub(crate) async fn connect_guarded<H: Handler<Error = russh::Error> + Send + 'static>(
    config: Arc<Config>,
    addr: impl ToSocketAddrs,
    handler: H,
) -> Result<Handle<H>, russh::Error> {
    let (opening, dropped) = Opening::new();
    let handle = connect(config, addr, handler, dropped).await?;
    opening.done();
    Ok(handle)
}

/// Open an SSH shell session to a remote server.
///
/// `opening_id` is the caller's own: [`ssh_shell_close`] with it ends the
/// opening before there is a session id. With `use_saved_credential` the
/// password of the saved profile `profile_id` is read here: the page has none.
/// `profile_target` is where that profile pointed when the session connected.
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
    profile_id: Option<String>,
    use_saved_credential: Option<bool>,
    profile_target: Option<serde_json::Value>,
) -> Result<String, String> {
    let open = async move {
        let profile = profile_id.as_deref();
        let (username, password, unread) = crate::credential_store::off_async_worker(|| {
            saved_login(username, password, use_saved_credential, profile, |key| {
                let target = profile_target.as_ref();
                read_for_account(key, profile.unwrap_or_default(), target)
            })
        })?;
        let config = login_config(
            host,
            port,
            username,
            password,
            private_key_path,
            key_passphrase,
        );
        connect_shell(&config, unread.as_deref()).await
    };
    let ((handle, channel, answered), place) =
        open_in_place(state.inner(), &opening_id, OPEN_LIMIT, open).await?;

    let (output, input) = channel.split();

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
        read_channel(output, answered, on_ready, READY_LIMIT, |text| {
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
            input,
            ready: Some(ready),
            _place: place,
            _reader: reader,
        },
    );
    drop(mgr);

    Ok(format!("SSH shell opened [session:{}]", session_id))
}

/// A saved secret of the account in use, which must still be in use after it is
/// read: another account can have a profile of the same id.
fn read_for_account(
    key: &str,
    profile_id: &str,
    target: Option<&serde_json::Value>,
) -> Result<Option<String>, String> {
    let owner = crate::sync_owner::GuiOwnerContext::capture()?;
    let secret =
        crate::profile_loader::saved_secret_for_target(owner.user(), key, profile_id, target)?;
    owner.validate()?;
    Ok(secret)
}

/// The user and the password of a login, and why a saved one is missing.
type TerminalLogin = (String, Option<String>, Option<String>);

/// The user and password a terminal logs in with: those it is given, or the
/// saved ones of its profile, as `provider_connect` takes them. The third value
/// is why a saved password could not be read. A profile that now points to
/// another server is an error.
fn saved_login(
    username: String,
    password: Option<String>,
    use_saved_credential: Option<bool>,
    profile_id: Option<&str>,
    read: impl FnOnce(&str) -> Result<Option<String>, String>,
) -> Result<TerminalLogin, String> {
    let Some(profile_id) = crate::profile_loader::saved_credential_profile(
        password.as_deref().unwrap_or_default(),
        None,
        use_saved_credential,
        profile_id,
    ) else {
        return Ok((username, password, None));
    };
    let login = crate::profile_loader::saved_ssh_credential(profile_id, &username, read)?;
    Ok(match login {
        (Some((username, secret)), _) => (username, Some(secret), None),
        (None, unread) => (username, None, unread),
    })
}

/// The login of a terminal: the profile's own, as SFTP uses it. A host key
/// that is not known yet is refused here: the frontend asks about it first
/// (`sftp_check_host_key`, `sftp_accept_host_key`).
fn login_config(
    host: String,
    port: u16,
    username: String,
    password: Option<String>,
    private_key_path: Option<String>,
    key_passphrase: Option<String>,
) -> SftpConfig {
    SftpConfig {
        host,
        port,
        username,
        password: password.map(Into::into),
        private_key_path,
        key_passphrase: key_passphrase.map(Into::into),
        initial_path: None,
        timeout_secs: 60,
        trust_unknown_hosts: false,
    }
}

/// Connect and log in as SFTP does.
async fn log_in_once(config: &SftpConfig) -> Result<(Handle<SshHandler>, Opening), ProviderError> {
    let addr = format!("{}:{}", config.host, config.port);
    let (opening, dropped) = Opening::new();
    let handle = ssh_login_over(
        config,
        false,
        Default::default(),
        Default::default(),
        Default::default(),
        |ssh_config, handler| connect(ssh_config, addr, handler, dropped),
    )
    .await?;
    Ok((handle, opening))
}

/// [`log_in_once`], and once more with the profile's password alone when the
/// key did not log in: it could not be read, or the server refused it or hung
/// up on it. The second connection checks the host key again. A refused host
/// key, and a server that cannot be reached, are other errors and end here.
async fn log_in(config: &SftpConfig) -> Result<(Handle<SshHandler>, Opening), ProviderError> {
    match log_in_once(config).await {
        Err(ProviderError::AuthenticationFailed(why))
            if config.private_key_path.is_some() && config.password.is_some() =>
        {
            tracing::info!("SSH terminal: the key did not log in ({why}), trying the password");
            let mut with_password = config.clone();
            with_password.private_key_path = None;
            log_in_once(&with_password).await
        }
        done => done,
    }
}

/// Connect, log in and get a shell from the server. `unread` is why the saved
/// password is not in `config`, told when the login is refused.
async fn connect_shell(config: &SftpConfig, unread: Option<&str>) -> Result<OpenedShell, String> {
    let (handle, opening) = log_in(config).await.map_err(|e| {
        let refused = matches!(e, ProviderError::AuthenticationFailed(_));
        crate::profile_loader::with_unread_password(e.to_string(), unread.filter(|_| refused))
    })?;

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
    let sent: Vec<String> = config
        .password
        .iter()
        .chain(&config.key_passphrase)
        .map(|secret| secret.expose_secret().to_string())
        .collect();
    let answered = await_shell(&mut channel, SHELL_REPLY_LIMIT, &sent).await?;
    opening.done();

    Ok((handle, channel, answered))
}

/// The connection, its shell channel, and what [`await_shell`] gave.
type OpenedShell = (
    Handle<SshHandler>,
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

/// [`SHELL_REFUSED`] with what the server wrote before it, which is often the
/// reason ("This service allows sftp connections only."), on one line, without
/// control characters and cut to a length an error message can hold. A server
/// can repeat the login: a value of `sent` in it is cut out, before anything
/// is shortened, or the whole text is left out when it is too short to cut.
fn refusal_with_reason(early: &[ChannelMsg], sent: &[String]) -> String {
    const LIMIT: usize = 300;
    fn one_line(text: &str) -> String {
        text.split(|c: char| c.is_whitespace() || c.is_control())
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }
    let mut said = Vec::new();
    // All of it: `await_shell` bounds it at `EARLY_OUTPUT_LIMIT`, and a cut
    // here could leave the first half of a password.
    for msg in early {
        if let ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } = msg {
            said.extend_from_slice(data);
        }
    }
    // Looked for as sent, then as one line joins it (`pass\0word` or a line
    // break inside it would else hide it from the first pass).
    let joined: Vec<String> = sent.iter().map(|value| one_line(value)).collect();
    let said: String = crate::providers::without_sent_values(&String::from_utf8_lossy(&said), sent)
        .and_then(|text| crate::providers::without_sent_values(&one_line(&text), &joined))
        .unwrap_or_default()
        .chars()
        .take(LIMIT)
        .collect();
    match said.as_str() {
        "" => SHELL_REFUSED.to_string(),
        said => format!("{SHELL_REFUSED}: {said}"),
    }
}

/// Wait for the server's answers to the PTY and the shell request, and
/// return what it sent before them, for the reader to show, with the answers
/// not given within `limit`, for the reader to watch for. More output than
/// [`EARLY_OUTPUT_LIMIT`] before the answers is an error. `sent` holds the
/// secrets of the login, which a refusal must not repeat.
async fn await_shell(
    channel: &mut Channel<Msg>,
    limit: Duration,
    sent: &[String],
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
            Some(msg) if owed.refuses_shell(&msg) => return Err(refusal_with_reason(&early, sent)),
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
    mut channel: ChannelReadHalf,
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
        .data(session.input.id(), data.into_bytes())
        .await
        .map_err(|_| "SSH write error".to_string())?;

    Ok(())
}

/// Tell the remote shell the terminal's size
#[tauri::command]
pub async fn ssh_shell_resize(
    state: State<'_, SshShellManager>,
    session_id: String,
    cols: u32,
    rows: u32,
) -> Result<(), String> {
    let mgr = state.lock().await;
    let session = mgr
        .sessions
        .get(&session_id)
        .ok_or("SSH shell session not found")?;
    resize_terminal(&session.input, cols, rows).await
}

/// Send a window size to the remote terminal, whose output another half of
/// the channel is being read from.
async fn resize_terminal(
    input: &ChannelWriteHalf<Msg>,
    cols: u32,
    rows: u32,
) -> Result<(), String> {
    input
        .window_change(cols, rows, 0, 0)
        .await
        .map_err(|e| format!("SSH resize error: {e}"))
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
    use russh::client::AuthResult;
    use russh::keys::{self, PublicKeyOrCertificate};
    use russh::ChannelId;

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
        accepts: Accepts,
        /// The key of [`Accepts::KeyThenPassword`] or
        /// [`Accepts::KeyThenPrompt`] was given on this connection: each one
        /// has its own copy of the answers.
        key_given: bool,
    }

    /// Who may log in; with a credential, only the user `u` or the one named.
    #[derive(Clone, Copy)]
    enum Accepts {
        Anyone,
        Password(&'static str),
        /// This user, with this password.
        Login(&'static str, &'static str),
        /// The public half of an Ed25519 key.
        Key([u8; 32]),
        /// That key, and then this password on the same connection.
        KeyThenPassword([u8; 32], &'static str),
        /// The same, but the password only as the answer to a prompt
        /// (keyboard-interactive).
        KeyThenPrompt([u8; 32], &'static str),
    }

    fn allow(yes: bool) -> russh::server::Auth {
        if yes {
            russh::server::Auth::Accept
        } else {
            russh::server::Auth::reject()
        }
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
                accepts: Accepts::Anyone,
                key_given: false,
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
            Ok(allow(matches!(self.accepts, Accepts::Anyone)))
        }

        async fn auth_password(
            &mut self,
            user: &str,
            password: &str,
        ) -> Result<russh::server::Auth, Self::Error> {
            Ok(allow(match self.accepts {
                Accepts::Password(right) => user == "u" && right == password,
                Accepts::Login(name, right) => user == name && right == password,
                Accepts::KeyThenPassword(_, right) => {
                    user == "u" && self.key_given && right == password
                }
                _ => false,
            }))
        }

        async fn auth_publickey(
            &mut self,
            user: &str,
            key: russh::server::VerifiedPublicKey<'_>,
        ) -> Result<russh::server::Auth, Self::Error> {
            let offered = key.public_key.key_data().ed25519().map(|key| key.0);
            if let Accepts::KeyThenPassword(right, _) | Accepts::KeyThenPrompt(right, _) =
                self.accepts
            {
                self.key_given = user == "u" && Some(right) == offered;
                return Ok(russh::server::Auth::Reject {
                    proceed_with_methods: None,
                    partial_success: self.key_given,
                });
            }
            Ok(allow(
                user == "u"
                    && matches!(self.accepts, Accepts::Key(right) if Some(right) == offered),
            ))
        }

        async fn auth_keyboard_interactive<'a>(
            &'a mut self,
            user: &str,
            _submethods: &str,
            response: Option<russh::server::Response<'a>>,
        ) -> Result<russh::server::Auth, Self::Error> {
            let Accepts::KeyThenPrompt(_, right) = self.accepts else {
                return Ok(russh::server::Auth::reject());
            };
            let Some(mut answers) = response else {
                return Ok(russh::server::Auth::Partial {
                    name: "".into(),
                    instructions: "".into(),
                    prompts: std::borrow::Cow::Owned(vec![("Password: ".into(), false)]),
                });
            };
            let given = answers.next();
            Ok(allow(
                user == "u" && self.key_given && given.as_deref() == Some(right.as_bytes()),
            ))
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

        async fn window_change_request(
            &mut self,
            channel: ChannelId,
            col_width: u32,
            row_height: u32,
            _pix_width: u32,
            _pix_height: u32,
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            session.data(channel, format!("{row_height} {col_width}").into_bytes())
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

    fn random_key() -> keys::PrivateKey {
        keys::PrivateKey::random(&mut rand_010::rng(), keys::Algorithm::Ed25519).unwrap()
    }

    async fn start_server(answers: Answers) -> std::net::SocketAddr {
        start_server_with_key(random_key(), answers).await
    }

    async fn start_server_with_key(
        host_key: keys::PrivateKey,
        answers: Answers,
    ) -> std::net::SocketAddr {
        let config = Arc::new({
            let mut config = russh::server::Config::default();
            config.keys = vec![host_key];
            // A refused credential is answered at once.
            config.auth_rejection_time = Duration::ZERO;
            config
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            // A terminal whose key fails connects again with its password.
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let config = config.clone();
                tokio::spawn(async move {
                    if let Ok(running) = russh::server::run_stream(config, stream, answers).await {
                        let _ = running.await;
                    }
                });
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
            let error = await_shell(&mut channel, PLENTY, &[]).await.err();
            // The test server writes "motd" before it answers.
            assert_eq!(error, Some(format!("{SHELL_REFUSED}: motd")));
        }
    }

    #[test]
    fn a_refusal_carries_a_short_clean_reason() {
        let data = |text: &str| ChannelMsg::Data {
            data: text.as_bytes().to_vec().into(),
        };
        assert_eq!(refusal_with_reason(&[], &[]), SHELL_REFUSED);
        assert_eq!(
            refusal_with_reason(
                &[data("This service\x07 allows\r\n"), data("sftp only.\n")],
                &[]
            ),
            format!("{SHELL_REFUSED}: This service allows sftp only.")
        );
        let long = refusal_with_reason(&[data(&"x".repeat(9000)), data("y")], &[]);
        assert_eq!(long.len(), SHELL_REFUSED.len() + 2 + 300);
    }

    /// A server that repeats the login password in its refusal: the reason is
    /// shown without it, split over two messages or at the cut included, and
    /// a password too short to cut out hides the reason.
    #[test]
    fn a_refusal_never_repeats_the_login_secrets() {
        let data = |text: &str| ChannelMsg::Data {
            data: text.as_bytes().to_vec().into(),
        };
        let sent = ["correct horse".to_string(), "key-passphrase".to_string()];
        let error = refusal_with_reason(
            &[data("denied for correct ho"), data("rse / key-passphrase")],
            &sent,
        );
        assert_eq!(
            error,
            format!("{SHELL_REFUSED}: denied for [REDACTED] / [REDACTED]")
        );
        let at_the_cut = format!("{}correct horse", "x ".repeat(147));
        let error = refusal_with_reason(&[data(&at_the_cut)], &sent);
        assert!(!error.contains("corr"), "{error}");
        let error = refusal_with_reason(&[data("no shell for pw")], &["pw".to_string()]);
        assert_eq!(error, SHELL_REFUSED);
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
            let (_, owed) = await_shell(&mut channel, limit, &[]).await.unwrap();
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
        let error = tokio::time::timeout(PLENTY, await_shell(&mut channel, PLENTY * 2, &[]))
            .await
            .expect("must not wait for the answer")
            .err()
            .expect("too much output is an error");
        assert!(error.contains("too much output"), "{error}");

        let (_client, mut channel) = requested(flooded(EARLY_OUTPUT_LIMIT / 2, Some(false))).await;
        let error = await_shell(&mut channel, PLENTY, &[]).await.err().unwrap();
        assert!(error.starts_with(SHELL_REFUSED), "{error}");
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
                    await_shell(&mut channel, PLENTY, &[]).await.map(|_| ())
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
        let error = open("one", Some(false)).await.unwrap_err();
        assert!(error.starts_with(SHELL_REFUSED), "{error}");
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
        let config = Arc::new({
            let mut config = russh::server::Config::default();
            config.keys = vec![host_key];
            config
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
                let (_opening, dropped) = Opening::new();
                connect(Arc::new(Config::default()), address, AnyHost, dropped)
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
        let (opening, dropped) = Opening::new();
        let mut client = connect(Arc::new(Config::default()), address, AnyHost, dropped)
            .await
            .unwrap();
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
        let answered = await_shell(&mut channel, PLENTY, &[]).await.unwrap();
        let (ready, on_ready) = oneshot::channel();
        let (shown_tx, mut shown) = tokio::sync::mpsc::unbounded_channel();
        let (output, _input) = channel.split();
        let reader = tokio::spawn(read_channel(
            output,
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
        let answered = await_shell(&mut channel, SHORT, &[]).await.unwrap();
        let (_ready, on_ready) = oneshot::channel();
        let mut all = String::new();
        let (output, _input) = channel.split();
        tokio::time::timeout(
            PLENTY,
            read_channel(output, answered, on_ready, SHORT, |text| {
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
            let answered = await_shell(&mut channel, SHORT, &[]).await.unwrap();
            let (shown_tx, mut shown) = tokio::sync::mpsc::unbounded_channel();
            let (ready, on_ready) = oneshot::channel();
            ready.send(()).unwrap();
            let (output, _input) = channel.split();
            let reader = crate::util::AbortOnDrop::spawn(read_channel(
                output,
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
            let answered = await_shell(&mut channel, SHORT, &[]).await.unwrap();
            assert_eq!(answered.1.left, 2, "both answers are late");
            let (shown_tx, mut shown) = tokio::sync::mpsc::unbounded_channel();
            let (ready, on_ready) = oneshot::channel();
            ready.send(()).unwrap();
            let (output, _input) = channel.split();
            let reader = crate::util::AbortOnDrop::spawn(read_channel(
                output,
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

    /// The half kept for the session resizes the remote terminal while the
    /// reader holds the other one.
    #[tokio::test]
    async fn the_remote_terminal_is_resized_while_it_is_read() {
        let (_client, mut channel) = requested(Answers::new(Some(true), Some(true))).await;
        let answered = await_shell(&mut channel, PLENTY, &[]).await.unwrap();
        let (output, input) = channel.split();
        let (ready, on_ready) = oneshot::channel();
        ready.send(()).unwrap();
        let (shown_tx, mut shown) = tokio::sync::mpsc::unbounded_channel();
        let _reader = crate::util::AbortOnDrop::spawn(read_channel(
            output,
            answered,
            on_ready,
            PLENTY,
            move |text| {
                let _ = shown_tx.send(text);
            },
        ));
        resize_terminal(&input, 132, 40).await.unwrap();
        let mut all = String::new();
        while !all.contains("132") {
            let text = tokio::time::timeout(PLENTY, shown.recv()).await;
            all.push_str(&text.expect("the server answers the resize").unwrap());
        }
        // The server answers with the rows, then the columns, it was given.
        assert_eq!(all, "motd$ 40 132");
    }

    /// The key a server is saved with in known_hosts before the login.
    #[derive(Clone, Copy)]
    enum Saved {
        ItsOwn,
        Another,
        None,
    }

    /// Open a terminal through [`connect_shell`], as the command does, on a
    /// server that lets `accepts` in. The login reads a known_hosts of its
    /// own, never the user's.
    async fn open_terminal(
        accepts: Accepts,
        saved: Saved,
        password: Option<&str>,
        key: Option<(&std::path::Path, Option<&str>)>,
    ) -> Result<(), String> {
        open_terminal_as("u", accepts, saved, password, key, None).await
    }

    /// [`open_terminal`] when the saved password could not be read, and why.
    async fn open_terminal_without(
        accepts: Accepts,
        saved: Saved,
        password: Option<&str>,
        key: Option<(&std::path::Path, Option<&str>)>,
        unread: Option<&str>,
    ) -> Result<(), String> {
        open_terminal_as("u", accepts, saved, password, key, unread).await
    }

    /// [`open_terminal_without`] for `user`.
    async fn open_terminal_as(
        user: &str,
        accepts: Accepts,
        saved: Saved,
        password: Option<&str>,
        key: Option<(&std::path::Path, Option<&str>)>,
        unread: Option<&str>,
    ) -> Result<(), String> {
        use crate::providers::sftp::TEST_KNOWN_HOSTS;
        let host_key = random_key();
        let address = start_server_with_key(
            host_key.clone(),
            Answers {
                accepts,
                ..Answers::new(Some(true), Some(true))
            },
        )
        .await;
        let home = tempfile::tempdir().unwrap();
        let known_hosts = home.path().join("known_hosts");
        let entry = match saved {
            Saved::ItsOwn => Some(host_key),
            Saved::Another => Some(random_key()),
            Saved::None => None,
        };
        if let Some(entry) = entry {
            keys::known_hosts::learn_known_hosts_path(
                "127.0.0.1",
                address.port(),
                entry.public_key(),
                &known_hosts,
            )
            .unwrap();
        }
        TEST_KNOWN_HOSTS.set(Some(known_hosts));
        let config = login_config(
            "127.0.0.1".into(),
            address.port(),
            user.into(),
            password.map(String::from),
            key.map(|(path, _)| path.to_str().unwrap().to_string()),
            key.and_then(|(_, phrase)| phrase).map(String::from),
        );
        let opened = tokio::time::timeout(PLENTY, connect_shell(&config, unread)).await;
        TEST_KNOWN_HOSTS.set(None);
        opened.expect("the login ends").map(|_| ())
    }

    #[tokio::test]
    async fn the_terminal_opens_with_the_right_password_only() {
        let accepts = Accepts::Password("right");
        let opened = open_terminal(accepts, Saved::ItsOwn, Some("right"), None).await;
        assert_eq!(opened, Ok(()));
        let refused = open_terminal(accepts, Saved::ItsOwn, Some("wrong"), None).await;
        let message = refused.unwrap_err();
        assert!(
            message.contains("Authentication rejected by server"),
            "{message}"
        );
    }

    /// A terminal of a saved profile is given no password: it is read here, with
    /// the user saved beside it. A typed one wins, and nothing is read for it.
    #[tokio::test]
    async fn the_terminal_logs_in_with_the_saved_password_of_its_profile() {
        let read = |key: &str| {
            assert_eq!(key, "server_srv_1");
            Ok(Some(r#"{"username":"bob","password":"right"}"#.to_string()))
        };
        let (user, password, unread) =
            saved_login("u".into(), None, Some(true), Some("srv_1"), read).unwrap();
        assert_eq!(unread, None);
        let accepts = Accepts::Login("bob", "right");
        let secret = password.as_deref();
        let opened = open_terminal_as(&user, accepts, Saved::ItsOwn, secret, None, None).await;
        assert_eq!(opened, Ok(()));

        let none = |_: &str| -> Result<Option<String>, String> { panic!("nothing to read") };
        let typed = Some("typed".to_string());
        let login = saved_login("u".into(), typed.clone(), Some(true), Some("srv_1"), none);
        assert_eq!(login, Ok(("u".into(), typed, None)));
        let login = saved_login("u".into(), None, Some(false), Some("srv_1"), none);
        assert_eq!(login, Ok(("u".into(), None, None)));
    }

    /// The session's profile was moved to another server, or deleted, since it
    /// connected: the terminal does not open, not even with a key. A profile
    /// with no password saved has none to send and goes on.
    #[test]
    fn the_terminal_refuses_the_password_of_a_profile_that_was_moved() {
        use crate::profile_loader::{secret_for_target, PROFILE_MOVED};
        let profile = |host: &str| {
            serde_json::json!({
                "id": "srv_1", "protocol": "sftp", "host": host, "port": 22, "username": "u",
            })
        };
        let sent = profile("a.example");
        let login = |saved: Option<&str>, profiles: Vec<serde_json::Value>| {
            let read = |_: &str| {
                let secret = saved.map(String::from);
                secret_for_target("srv_1", Some(&sent), || Ok(secret), || Ok(profiles))
            };
            saved_login("u".into(), None, Some(true), Some("srv_1"), read)
        };
        let given = Ok(("u".into(), Some("right".into()), None));
        assert_eq!(login(Some("right"), vec![profile("a.example")]), given);
        let moved = || Err(PROFILE_MOVED.to_string());
        assert_eq!(login(Some("right"), vec![profile("b.example")]), moved());
        assert_eq!(login(Some("right"), vec![]), moved());
        let without = Ok(("u".into(), None, None));
        assert_eq!(login(None, vec![profile("b.example")]), without);
    }

    /// With the vault locked a key still opens the terminal; only a server that
    /// refuses the login makes the unread password worth telling.
    #[tokio::test]
    async fn the_terminal_goes_on_without_a_saved_password_it_cannot_read() {
        let locked = |_: &str| Err("the vault is locked".to_string());
        let (_, password, unread) =
            saved_login("u".into(), None, Some(true), Some("srv_1"), locked).unwrap();
        assert_eq!(password, None);
        let unread = unread.as_deref();
        assert_eq!(unread, Some("the vault is locked"));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        let key = random_key();
        let text = key.to_openssh(keys::ssh_key::LineEnding::LF).unwrap();
        std::fs::write(&path, text.as_bytes()).unwrap();
        let file = Some((path.as_path(), None));
        let accepts = Accepts::Key(key.public_key().key_data().ed25519().unwrap().0);
        let opened = open_terminal_without(accepts, Saved::ItsOwn, None, file, unread).await;
        assert_eq!(opened, Ok(()));

        let accepts = Accepts::Password("right");
        for (saved, file, told) in [
            (Saved::ItsOwn, None, true),
            (Saved::ItsOwn, file, true),
            (Saved::Another, None, false),
        ] {
            let refused = open_terminal_without(accepts, saved, None, file, unread).await;
            let message = refused.expect_err("the server wants the password");
            assert_eq!(message.contains("the vault is locked"), told, "{message}");
        }
    }

    /// A key opens the terminal, in the clear or behind its passphrase;
    /// another key, a wrong passphrase and a missing one do not.
    #[tokio::test]
    async fn the_terminal_opens_with_the_right_key_and_passphrase_only() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, key: &keys::PrivateKey| {
            let path = dir.path().join(name);
            let text = key.to_openssh(keys::ssh_key::LineEnding::LF).unwrap();
            std::fs::write(&path, text.as_bytes()).unwrap();
            path
        };
        let key = random_key();
        let accepts = Accepts::Key(key.public_key().key_data().ed25519().unwrap().0);
        let clear = write("clear", &key);
        let other = write("other", &random_key());
        let locked = write(
            "locked",
            &key.encrypt(&mut rand_010::rng(), "phrase").unwrap(),
        );
        for (path, phrase, refusal) in [
            (&clear, None, None),
            (&locked, Some("phrase"), None),
            (&other, None, Some("Authentication rejected by server")),
            (&locked, Some("wrong"), Some("Failed to load key")),
            (&locked, None, Some("Failed to load key")),
        ] {
            let case = format!("{}, passphrase {phrase:?}", path.display());
            let opened = open_terminal(accepts, Saved::ItsOwn, None, Some((path, phrase))).await;
            match refusal {
                None => assert_eq!(opened, Ok(()), "{case}"),
                Some(refusal) => {
                    let message = opened.expect_err(&case);
                    assert!(message.contains(refusal), "{case}: {message}");
                }
            }
        }
    }

    /// A key the server refuses, one that cannot be read and one that is not
    /// there give way to the profile's password, which must be right.
    #[tokio::test]
    async fn the_terminal_falls_back_to_the_password_when_the_key_fails() {
        let dir = tempfile::tempdir().unwrap();
        let refused = dir.path().join("refused");
        let text = random_key().to_openssh(keys::ssh_key::LineEnding::LF);
        std::fs::write(&refused, text.unwrap().as_bytes()).unwrap();
        let unreadable = dir.path().join("unreadable");
        std::fs::write(&unreadable, "not a key").unwrap();
        let missing = dir.path().join("missing");
        let accepts = Accepts::Password("right");
        for path in [&refused, &unreadable, &missing] {
            let key = Some((path.as_path(), None));
            let opened = open_terminal(accepts, Saved::ItsOwn, Some("right"), key).await;
            assert_eq!(opened, Ok(()), "{}", path.display());
            let wrong = open_terminal(accepts, Saved::ItsOwn, Some("wrong"), key).await;
            let message = wrong.expect_err("the password is wrong");
            assert!(message.contains("Authentication rejected"), "{message}");
            // The server's key is checked before either.
            let elsewhere = open_terminal(accepts, Saved::Another, Some("right"), key).await;
            let message = elsewhere.expect_err("another host key");
            assert!(message.contains("a different key"), "{message}");
        }
    }

    /// A server that wants the key and then the password on one connection:
    /// both open the terminal, and neither does alone. A new connection for
    /// the password would start from the key again.
    #[tokio::test]
    async fn the_terminal_gives_the_password_after_the_key_on_one_connection() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, key: &keys::PrivateKey| {
            let path = dir.path().join(name);
            let text = key.to_openssh(keys::ssh_key::LineEnding::LF).unwrap();
            std::fs::write(&path, text.as_bytes()).unwrap();
            path
        };
        let key = random_key();
        let public = key.public_key().key_data().ed25519().unwrap().0;
        let accepts = Accepts::KeyThenPassword(public, "right");
        let (right_key, other_key) = (write("right", &key), write("other", &random_key()));
        for (path, password, refusal) in [
            (Some(&right_key), Some("right"), None),
            (Some(&right_key), Some("wrong"), Some("rejected by server")),
            (Some(&right_key), None, Some("also asks for a password")),
            (Some(&other_key), Some("right"), Some("rejected by server")),
            (None, Some("right"), Some("rejected by server")),
        ] {
            let case = format!("{path:?}, {password:?}");
            let key = path.map(|path| (path.as_path(), None));
            let opened = open_terminal(accepts, Saved::ItsOwn, password, key).await;
            match refusal {
                None => assert_eq!(opened, Ok(()), "{case}"),
                Some(refusal) => {
                    let message = opened.expect_err(&case);
                    assert!(message.contains(refusal), "{case}: {message}");
                }
            }
        }
    }

    /// CodeRabbit on #1771: after the key, a server can take the password as
    /// such or only as the answer to a prompt. The session keeps which, so
    /// a new connection gets in the same way or is a changed target, as with
    /// the password alone.
    #[tokio::test]
    async fn a_redial_after_the_key_keeps_how_the_password_was_given() {
        use crate::providers::sftp::{ssh_login_pinned, SshAuthMethod, TEST_KNOWN_HOSTS};
        let dir = tempfile::tempdir().unwrap();
        let key = random_key();
        let path = dir.path().join("key");
        let text = key.to_openssh(keys::ssh_key::LineEnding::LF).unwrap();
        std::fs::write(&path, text.as_bytes()).unwrap();
        let public = key.public_key().key_data().ed25519().unwrap().0;
        let password = Accepts::KeyThenPassword(public, "right");
        let prompt = Accepts::KeyThenPrompt(public, "right");
        for (first, method, other) in [
            (password, SshAuthMethod::PrivateKeyAndPassword, prompt),
            (
                prompt,
                SshAuthMethod::PrivateKeyAndKeyboardInteractive,
                password,
            ),
        ] {
            let host_key = random_key();
            let known_hosts = dir.path().join(format!("known_hosts {method:?}"));
            TEST_KNOWN_HOSTS.set(Some(known_hosts.clone()));
            let (host_print, pinned_key, pinned_method) = (
                Arc::new(std::sync::OnceLock::new()),
                Arc::new(std::sync::OnceLock::new()),
                Arc::new(std::sync::OnceLock::new()),
            );
            for (dial, accepts, same) in [(1, first, true), (2, first, true), (3, other, false)] {
                let answers = Answers {
                    accepts,
                    ..Answers::new(Some(true), Some(true))
                };
                let address = start_server_with_key(host_key.clone(), answers).await;
                keys::known_hosts::learn_known_hosts_path(
                    "127.0.0.1",
                    address.port(),
                    host_key.public_key(),
                    &known_hosts,
                )
                .unwrap();
                let config = login_config(
                    "127.0.0.1".into(),
                    address.port(),
                    "u".into(),
                    Some("right".into()),
                    Some(path.to_str().unwrap().into()),
                    None,
                );
                let login = tokio::time::timeout(
                    PLENTY,
                    ssh_login_pinned(
                        &config,
                        false,
                        Arc::clone(&host_print),
                        Arc::clone(&pinned_key),
                        Arc::clone(&pinned_method),
                    ),
                )
                .await
                .expect("the login ends");
                match login {
                    Ok(_) => assert!(same, "{method:?}, login {dial}"),
                    Err(ProviderError::TargetChanged) => {
                        assert!(!same, "{method:?}, login {dial}")
                    }
                    Err(e) => panic!("{method:?}, login {dial}: {e}"),
                }
                assert_eq!(pinned_method.get(), Some(&method), "login {dial}");
            }
            TEST_KNOWN_HOSTS.set(None);
        }
    }

    /// The right password does not open a terminal on a server whose key is
    /// not the one saved, nor on one never seen.
    #[tokio::test]
    async fn the_terminal_refuses_a_server_whose_key_changed_or_is_not_saved() {
        for (saved, refusal) in [
            (Saved::Another, "presented a different key"),
            (Saved::None, "has no key saved"),
        ] {
            let opened =
                open_terminal(Accepts::Password("right"), saved, Some("right"), None).await;
            let message = opened.expect_err(refusal);
            assert!(message.contains(refusal), "{message}");
        }
    }

    /// The terminal logs in as SFTP does, key path and all, and never trusts
    /// a host key by itself.
    #[test]
    fn the_login_is_the_profiles_and_trusts_no_new_host() {
        use secrecy::ExposeSecret;
        let config = login_config(
            "h".into(),
            2222,
            "u".into(),
            Some("pw".into()),
            Some("~/.ssh/id_ed25519".into()),
            Some("phrase".into()),
        );
        assert_eq!(
            (config.host.as_str(), config.port, config.username.as_str()),
            ("h", 2222, "u")
        );
        assert_eq!(
            config.private_key_path.as_deref(),
            Some("~/.ssh/id_ed25519")
        );
        assert_eq!(config.password.unwrap().expose_secret(), "pw");
        assert_eq!(config.key_passphrase.unwrap().expose_secret(), "phrase");
        assert!(!config.trust_unknown_hosts);
    }
}
