//! SSH Remote Shell module
//!
//! Opens interactive shell sessions over SSH to remote servers.
//! Logs in through the SFTP provider's own login, so a profile that connects
//! over SFTP opens its terminal with the same host-key check and credentials.
//! Each shell session has its own SSH connection.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::providers::sftp::{ssh_login_pinned, SshHandler};
use crate::providers::types::SftpConfig;
use russh::client::{Handle, Msg};
use russh::{Channel, ChannelMsg, ChannelReadHalf, ChannelWriteHalf};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter, State};
use tokio::sync::{oneshot, Mutex};

/// An SSH shell session: its connection, and the half of its channel that
/// takes input and window sizes
struct SshShellSession {
    handle: Handle<SshHandler>,
    input: ChannelWriteHalf<Msg>,
    /// Lets the reader start; taken by [`ssh_shell_ready`].
    ready: Option<oneshot::Sender<()>>,
    /// Reader task that pumps `ChannelMsg` into the `ssh-shell-data-*` event
    /// stream. Wrapping in `AbortOnDrop` guarantees the task is cancelled
    /// when the session is removed from the map: previously the JoinHandle
    /// was discarded and the reader kept decoding bytes into emits for dead
    /// sessions until the remote SSH side finally sent EOF.
    _reader: crate::util::AbortOnDrop<()>,
}

/// Maximum concurrent SSH shell sessions (matches PTY limit)
const MAX_SSH_SESSIONS: usize = 20;

/// Global state for SSH shell sessions
pub struct SshShellState {
    sessions: HashMap<String, SshShellSession>,
    next_id: u64,
}

impl SshShellState {
    /// Err when no further session may be opened.
    fn check_room(&self) -> Result<(), String> {
        if self.sessions.len() >= MAX_SSH_SESSIONS {
            return Err(format!(
                "SSH session limit reached ({} max). Close existing sessions first.",
                MAX_SSH_SESSIONS
            ));
        }
        Ok(())
    }
}

impl Default for SshShellState {
    fn default() -> Self {
        Self {
            sessions: HashMap::new(),
            next_id: 1,
        }
    }
}

pub type SshShellManager = Arc<Mutex<SshShellState>>;

pub fn create_ssh_shell_state() -> SshShellManager {
    Arc::new(Mutex::new(SshShellState::default()))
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

/// Open an SSH shell session to a remote server
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn ssh_shell_open(
    app: AppHandle,
    state: State<'_, SshShellManager>,
    host: String,
    port: u16,
    username: String,
    password: Option<String>,
    private_key_path: Option<String>,
    key_passphrase: Option<String>,
) -> Result<String, String> {
    let config = login_config(
        host,
        port,
        username,
        password,
        private_key_path,
        key_passphrase,
    );
    let handle = ssh_login_pinned(
        &config,
        false,
        Default::default(),
        Default::default(),
        Default::default(),
    )
    .await
    .map_err(|e| e.to_string())?;

    // Enforce session limit
    {
        state.lock().await.check_room()?;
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

    let (output, input) = channel.split();

    // Held until the session is in the map: a reader that ends at once must
    // find the entry it removes.
    let mut mgr = state.lock().await;
    // Again: other shells may have opened while the server was answering.
    mgr.check_room()?;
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
            _reader: reader,
        },
    );
    drop(mgr);

    Ok(format!("SSH shell opened [session:{}]", session_id))
}

/// How long the server may take to answer the PTY and shell requests before
/// the terminal opens without the answer.
const SHELL_REPLY_LIMIT: Duration = Duration::from_secs(10);

/// How long the reader waits for [`ssh_shell_ready`] before it starts anyway.
const READY_LIMIT: Duration = Duration::from_secs(5);

const SHELL_REFUSED: &str = "The server refused to open a shell";

/// The answers the server still owes to the PTY and the shell request.
///
/// Both requests want a reply and SSH answers a channel's requests in order
/// (RFC 4254 section 5.4), so the first is the PTY's and the second the
/// shell's. A shell can run without a PTY; without a shell nothing will ever
/// arrive, and an SFTP-only server may keep the channel open in silence.
struct OwedAnswers(u8);

impl OwedAnswers {
    /// Whether `msg` is the server refusing the shell.
    fn refuses_shell(&mut self, msg: &ChannelMsg) -> bool {
        if !matches!(msg, ChannelMsg::Success | ChannelMsg::Failure) {
            return false;
        }
        let is_shell_answer = self.0 == 1;
        self.0 = self.0.saturating_sub(1);
        is_shell_answer && matches!(msg, ChannelMsg::Failure)
    }
}

/// [`SHELL_REFUSED`] with what the server wrote before it, which is often the
/// reason ("This service allows sftp connections only."), on one line, without
/// control characters and cut to a length an error message can hold.
fn refusal_with_reason(early: &[ChannelMsg]) -> String {
    const LIMIT: usize = 300;
    let mut said = Vec::new();
    for msg in early {
        if let ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } = msg {
            said.extend(data.iter().take(4 * LIMIT - said.len().min(4 * LIMIT)));
        }
    }
    let said: String = String::from_utf8_lossy(&said)
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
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
/// not given within `limit`, for the reader to watch for.
async fn await_shell(
    channel: &mut Channel<Msg>,
    limit: Duration,
) -> Result<(Vec<ChannelMsg>, OwedAnswers), String> {
    let mut early = Vec::new();
    let mut owed = OwedAnswers(2);
    let deadline = tokio::time::Instant::now() + limit;
    while owed.0 > 0 {
        let Ok(msg) = tokio::time::timeout_at(deadline, channel.wait()).await else {
            break;
        };
        match msg {
            Some(ChannelMsg::Eof | ChannelMsg::Close) | None => {
                return Err("The server closed the channel without opening a shell".to_string())
            }
            Some(msg) if owed.refuses_shell(&msg) => return Err(refusal_with_reason(&early)),
            Some(msg) => early.push(msg),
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
    let mut early = early.into_iter();
    loop {
        // What came early was already checked for answers.
        let (msg, refused) = match early.next() {
            Some(msg) => (Some(msg), false),
            None => {
                let msg = channel.wait().await;
                let refused = msg.as_ref().is_some_and(|m| owed.refuses_shell(m));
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
    session
        .input
        .window_change(cols, rows, 0, 0)
        .await
        .map_err(|e| format!("SSH resize error: {e}"))
}

/// Close an SSH shell session
#[tauri::command]
pub async fn ssh_shell_close(
    state: State<'_, SshShellManager>,
    session_id: String,
) -> Result<(), String> {
    let mut mgr = state.lock().await;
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
    use russh::client::{self, AuthResult, Config, Handler};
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
    /// the shell after `delay`. An accepted shell prints a prompt and, with
    /// `ends`, is over at once; otherwise the channel stays open.
    #[derive(Clone, Copy)]
    struct Answers {
        pty: Option<bool>,
        shell: Option<bool>,
        delay: Duration,
        ends: bool,
    }

    impl Answers {
        fn new(pty: Option<bool>, shell: Option<bool>) -> Self {
            Self {
                pty,
                shell,
                delay: Duration::ZERO,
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

    const PLENTY: Duration = Duration::from_secs(20);
    const SHORT: Duration = Duration::from_millis(300);

    #[tokio::test]
    async fn a_refused_shell_is_an_error_with_or_without_a_pty() {
        for pty in [true, false] {
            let (_client, mut channel) = requested(Answers::new(Some(pty), Some(false))).await;
            let error = await_shell(&mut channel, PLENTY).await.err();
            // The test server writes "motd" before it answers.
            assert_eq!(error, Some(format!("{SHELL_REFUSED}: motd")));
        }
    }

    #[test]
    fn a_refusal_carries_a_short_clean_reason() {
        let data = |text: &str| ChannelMsg::Data {
            data: text.as_bytes().to_vec().into(),
        };
        assert_eq!(refusal_with_reason(&[]), SHELL_REFUSED);
        assert_eq!(
            refusal_with_reason(&[data("This service\x07 allows\r\n"), data("sftp only.\n")]),
            format!("{SHELL_REFUSED}: This service allows sftp only.")
        );
        let long = refusal_with_reason(&[data(&"x".repeat(9000)), data("y")]);
        assert_eq!(long.len(), SHELL_REFUSED.len() + 2 + 300);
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
            assert_eq!(owed.0, still_owed, "{pty:?} {shell:?}");
        }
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
        let answered = await_shell(&mut channel, SHORT).await.unwrap();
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

    /// The half kept for the session resizes the remote terminal while the
    /// reader holds the other one.
    #[tokio::test]
    async fn the_remote_terminal_is_resized_while_it_is_read() {
        let (_client, mut channel) = requested(Answers::new(Some(true), Some(true))).await;
        let answered = await_shell(&mut channel, PLENTY).await.unwrap();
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
        input.window_change(132, 40, 0, 0).await.unwrap();
        let mut all = String::new();
        while !all.contains("40 132") {
            let text = tokio::time::timeout(PLENTY, shown.recv()).await;
            all.push_str(&text.expect("the new size arrives").unwrap());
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
