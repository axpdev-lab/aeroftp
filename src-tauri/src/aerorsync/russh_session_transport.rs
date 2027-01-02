//! P3-T01 W3.2(b1): russh-based SSH session transport for the native rsync
//! batch path.
//!
//! See [`RusshSessionTransport`] for the entry point.
//!
//! Spec: `docs/dev/roadmap/APPENDIX-C-Y-D/APPENDIX-Y/tasks/2026-05-01_P3-T01_W3_2b1_Spec_Session_Caching.md`.

// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

#![cfg(feature = "aerorsync")]

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use russh::client::{self, AuthResult, Config, Handle, Handler, Msg};
use russh::keys::{
    self, Algorithm, HashAlg, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate,
};
use russh::Preferred;
use russh::{Channel, ChannelId, ChannelMsg, ChannelReadHalf, ChannelWriteHalf};
use secrecy::ExposeSecret;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use tokio::sync::{watch, Mutex as AsyncMutex};

use crate::aerorsync::ssh_transport::{parse_probe_protocol, SshHostKeyPolicy, SshTransportConfig};
use crate::aerorsync::transport::{
    CancelHandle, CommandOutcome, RawByteStream, RawRemoteShellTransport, RemoteCommandOutput,
    RemoteExecRequest, RemoteShellTransport, TransportProbe,
};
use crate::aerorsync::types::{AerorsyncError, COMMANDS_UNAVAILABLE};

pub struct RusshSessionTransport {
    handle: Arc<HandleSlot>,
    cancel_flag: Arc<AtomicBool>,
    handshake_count: Arc<AtomicU32>,
    raw_open_count: Arc<AtomicU32>,
    config: SshTransportConfig,
}

struct HandleSlot {
    inner: AsyncMutex<Option<Login>>,
    /// Counts the connections `inner` has held; changes with it, under its
    /// lock.
    connection: AtomicU32,
    silence: std::sync::Mutex<Silence>,
}

/// Exec requests the server left unanswered. That can pass, so nothing here
/// outlives the connection it was seen on. A refusal is not kept at all: a
/// server may refuse one command and run another, and a login that runs none
/// is found out by the application's probe before any file.
#[derive(Default)]
struct Silence {
    /// The connection the last unanswered request was on, until the server
    /// answers one.
    last: Option<u32>,
    /// A connection given up on, the one before it having been as silent.
    given_up: Option<(u32, AerorsyncError)>,
}

/// One authenticated connection.
struct Login {
    handle: Handle<RusshHandler>,
    ended: Ended,
    channel_closes: ChannelCloses,
}

/// Resolves when the connection it was taken from ends. The sender is a field
/// of the [`RusshHandler`], which russh drops with the session.
type Ended = watch::Receiver<()>;

/// Per-channel close notifications for one SSH connection.
///
/// Each [`RusshRawStream`] registers its [`ChannelId`] before `exec` and holds
/// a [`ChannelClosed`] guard whose drop removes its map entry. When the peer
/// sends `SSH_MSG_CHANNEL_CLOSE`, [`RusshHandler::channel_close`] marks that
/// channel closed and removes its entry even if earlier `Data` messages sit
/// unread in russh's channel queue.
///
/// Relies on russh 0.67+ coalescing consecutive `Data` / `ExtendedData`
/// packets into a single channel-queue entry (`channels/queue.rs`), paired
/// with [`DELTA_SSH_CHANNEL_BUFFER_SIZE`] (65536 slots) in
/// [`delta_ssh_client_config`] so interleaved `WindowAdjusted` and `Data`
/// packets do not fill the default 100-slot queue before russh reaches
/// `SSH_MSG_CHANNEL_CLOSE` and calls `Handler::channel_close`. An older russh
/// that allocates one queue slot per packet could still block before `Close`.
#[derive(Clone, Default)]
struct ChannelCloses {
    channels: Arc<std::sync::Mutex<HashMap<ChannelId, watch::Sender<bool>>>>,
}

impl ChannelCloses {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<ChannelId, watch::Sender<bool>>> {
        self.channels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn register(&self, id: ChannelId) -> ChannelClosed {
        let (tx, rx) = watch::channel(false);
        self.lock().insert(id, tx);
        ChannelClosed {
            id,
            closes: self.clone(),
            rx: Some(rx),
        }
    }

    fn notify_closed(&self, id: ChannelId) {
        let tx = self.lock().remove(&id);
        if let Some(tx) = tx {
            let _ = tx.send(true);
        }
    }

    fn unregister_if_closed(&self, id: ChannelId) {
        let mut map = self.lock();
        if map.get(&id).is_some_and(watch::Sender::is_closed) {
            map.remove(&id);
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().len()
    }
}

struct ChannelClosed {
    id: ChannelId,
    closes: ChannelCloses,
    rx: Option<watch::Receiver<bool>>,
}

impl ChannelClosed {
    async fn wait(&mut self) {
        let Some(rx) = self.rx.as_mut() else {
            std::future::pending::<()>().await;
            return;
        };
        if rx.wait_for(|&closed| closed).await.is_err() {
            // The connection's `Ended` watch handles session teardown; never
            // report a false channel close if the sender was dropped unnotified.
            std::future::pending::<()>().await;
        }
    }
}

impl Drop for ChannelClosed {
    fn drop(&mut self) {
        // Drop our receiver first so `is_closed()` identifies this entry
        // without removing a hypothetical newer channel with the same id.
        drop(self.rx.take());
        self.closes.unregister_if_closed(self.id);
    }
}

/// How often a wait on the server looks at the cancel flag, which is set from
/// outside the runtime and wakes nobody.
const CANCEL_POLL: Duration = Duration::from_millis(100);

/// Wait for `op`, or until `cancel_flag` is set. russh ends none of its waits
/// on its own while the server keeps the connection alive.
async fn unless_cancelled<T>(
    cancel_flag: &AtomicBool,
    what: &str,
    op: impl std::future::Future<Output = T>,
) -> Result<T, AerorsyncError> {
    tokio::pin!(op);
    loop {
        tokio::select! {
            biased;
            out = &mut op => return Ok(out),
            _ = tokio::time::sleep(CANCEL_POLL) => {
                if cancel_flag.load(Ordering::SeqCst) {
                    return Err(AerorsyncError::cancelled(format!(
                        "RusshSessionTransport cancelled during {what}"
                    )));
                }
            }
        }
    }
}

impl HandleSlot {
    fn new(login: Option<Login>) -> Self {
        Self {
            inner: AsyncMutex::new(login),
            connection: AtomicU32::new(0),
            silence: std::sync::Mutex::default(),
        }
    }

    /// Err once the present connection has been given up on.
    fn check_commands(&self) -> Result<(), AerorsyncError> {
        match &self.silence().given_up {
            Some((connection, error)) if *connection == self.connection.load(Ordering::SeqCst) => {
                Err(error.clone())
            }
            _ => Ok(()),
        }
    }

    /// The server answered an exec request on `connection`, whatever it said.
    /// That ends the silence seen until then, but says nothing of a newer
    /// connection.
    fn answered(&self, connection: u32) {
        let mut silence = self.silence();
        silence.last = silence.last.filter(|last| *last > connection);
        silence.given_up = silence.given_up.take().filter(|(at, _)| *at > connection);
    }

    /// The request on `channel`, opened on `connection`, got no answer within
    /// `limit`. That alone may be a server that stalled, so nothing is
    /// remembered of it and a batch reconnects and asks again. When the next
    /// connection is as silent, with no answer in between, that connection is
    /// given up on, or every file of a batch would wait out the limit twice.
    async fn unanswered(
        &self,
        channel: &ChannelWriteHalf<Msg>,
        connection: u32,
        limit: Duration,
    ) -> AerorsyncError {
        let _ = channel.close().await;
        let mut silence = self.silence();
        let earlier = silence.last;
        // The latest one: a request of an older connection may end last.
        silence.last = earlier.max(Some(connection));
        if earlier.is_some_and(|earlier| earlier < connection) {
            let error = commands_unanswered(limit);
            silence.given_up = Some((connection, error.clone()));
            return error;
        }
        reply_timeout(limit)
    }

    fn silence(&self) -> std::sync::MutexGuard<'_, Silence> {
        self.silence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// russh `Handler` enforcing [`SshHostKeyPolicy`] semantics. Mirrors
/// `enforce_host_key_policy` in `ssh_transport.rs` (the libssh2 leg).
pub struct RusshHandler {
    policy: SshHostKeyPolicy,
    /// Never written to: dropping it is the signal, see [`Ended`].
    ended: watch::Sender<()>,
    channel_closes: ChannelCloses,
}

impl RusshHandler {
    fn new(policy: SshHostKeyPolicy) -> Self {
        Self {
            policy,
            ended: watch::Sender::new(()),
            channel_closes: ChannelCloses::default(),
        }
    }

    fn fingerprint_sha256_hex(key: &PublicKey) -> Option<String> {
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

impl Handler for RusshHandler {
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
        // `ssh_client_config.rs`. AeroRsync's `key` list is the shared one
        // without `ssh-rsa` (`aerorsync_preferred`), every entry a plain-key
        // algorithm. The arm goes live if the shared policy fills that list,
        // or if a `key` list gains a `*-cert-v01@openssh.com` algorithm.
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
        match &self.policy {
            SshHostKeyPolicy::AcceptAny => Ok(true),
            SshHostKeyPolicy::PinnedFingerprintSha256 { sha256_hex } => {
                let actual = match Self::fingerprint_sha256_hex(server_public_key) {
                    Some(hex) => hex,
                    None => {
                        tracing::error!(
                            "russh: rejecting host key: failed to compute SHA-256 fingerprint"
                        );
                        return Ok(false);
                    }
                };
                let expected = sha256_hex.to_ascii_lowercase();
                if actual == expected {
                    Ok(true)
                } else {
                    tracing::error!(
                        "russh: REJECTING host key: fingerprint mismatch (expected {expected}, got {actual})"
                    );
                    Ok(false)
                }
            }
        }
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        self.channel_closes.notify_closed(channel);
        Ok(())
    }
}

/// Send `userauth none` over the russh handle, as OpenSSH does before any
/// credential (RFC 4252 section 5.2). `Ok(true)` when the server lets the
/// account in with no credential, which is the only way into OpenWrt's
/// Dropbear for a root with no password set; `Ok(false)` everywhere else,
/// and the caller goes on with the profile's credential.
async fn authenticate_none(
    handle: &mut Handle<RusshHandler>,
    username: &str,
) -> Result<bool, AerorsyncError> {
    match handle.authenticate_none(username).await {
        Ok(AuthResult::Success) => Ok(true),
        Ok(AuthResult::Failure { .. }) => Ok(false),
        Err(e) => Err(AerorsyncError::transport(format!(
            "russh none auth {username} transport error: {e}"
        ))),
    }
}

/// Z.4.5 R1: send `userauth password` over the russh handle.
///
/// The password is taken from the [`SshTransportConfig::auth_password`]
/// field, never from argv or environment, and is wrapped in
/// [`secrecy::SecretString`] so it never appears in `Debug` output or
/// log lines. This function does NOT log the password under any
/// `tracing` level: callers that want to confirm the path was taken
/// should rely on `handshake_count` or test fixtures.
///
/// Errors are mapped to a typed [`AerorsyncError::transport`] envelope
/// that does NOT include the password value. The username is included
/// because it is part of the public auth identity (the same string the
/// remote logs in its own auth log).
///
/// `pinned`: the session logged in with this password, so the server's
/// refusal of it is a [`AerorsyncError::pinned_login_refused`] (X1, see
/// [`RusshSessionTransport::connect`]); an unpinned refusal only says the
/// delta login cannot log in.
async fn authenticate_password(
    handle: &mut Handle<RusshHandler>,
    username: &str,
    password: &secrecy::SecretString,
    pinned: bool,
) -> Result<(), AerorsyncError> {
    match handle
        .authenticate_password(username, password.expose_secret())
        .await
    {
        Ok(AuthResult::Success) => Ok(()),
        Ok(AuthResult::Failure { .. }) if pinned => Err(AerorsyncError::pinned_login_refused(
            format!("the server refused the password {username} logged in with"),
        )),
        Ok(AuthResult::Failure { .. }) => Err(AerorsyncError::transport(format!(
            "russh password auth {username} rejected by server"
        ))),
        Err(e) => Err(AerorsyncError::transport(format!(
            "russh password auth {username} transport error: {e}"
        ))),
    }
}

/// Original publickey path, lifted out of [`RusshSessionTransport::connect`]
/// so the new password branch above stays small and the publickey
/// behaviour (RSA SHA-2 fallback chain) is preserved verbatim.
///
/// The key is the config's pinned in-memory key when there is one, and only
/// otherwise the file at `private_key_path`: with a pinned key the path is
/// not opened, so what is in that file now cannot change who signs.
async fn authenticate_publickey_with_rsa_fallbacks(
    handle: &mut Handle<RusshHandler>,
    config: &SshTransportConfig,
) -> Result<(), AerorsyncError> {
    let key_pair = match &config.pinned_private_key {
        // Checked against the login fingerprint before anything is offered.
        Some(pinned) => pinned.verified_key()?,
        None => Arc::new(
            keys::load_secret_key(&config.private_key_path, None).map_err(|e| {
                AerorsyncError::transport(format!(
                    "load private key {}: {e}",
                    config.private_key_path.display()
                ))
            })?,
        ),
    };

    let is_rsa = matches!(key_pair.algorithm(), Algorithm::Rsa { .. });
    let attempts: Vec<Option<HashAlg>> = if is_rsa {
        vec![Some(HashAlg::Sha512), Some(HashAlg::Sha256), None]
    } else {
        vec![None]
    };

    let mut last_error: Option<String> = None;
    // Whether the server answered a refusal to any form of the key: its
    // authentication result, not the text of a transport error, decides.
    let mut refused = false;
    for hash in attempts {
        let key_with_hash = PrivateKeyWithHashAlg::new(key_pair.clone(), hash);
        match handle
            .authenticate_publickey(&config.username, key_with_hash)
            .await
        {
            Ok(AuthResult::Success) => return Ok(()),
            Ok(AuthResult::Failure { .. }) => {
                refused = true;
                continue;
            }
            Err(e) => {
                last_error = Some(e.to_string());
                continue;
            }
        }
    }

    // X1: the session logged in with this key, and the server refuses it
    // now (see `RusshSessionTransport::connect`).
    if refused && config.pinned_private_key.is_some() {
        return Err(AerorsyncError::pinned_login_refused(format!(
            "the server refused the key {} logged in with",
            config.username
        )));
    }
    let detail = last_error.unwrap_or_else(|| "auth rejected by server".to_string());
    Err(AerorsyncError::transport(format!(
        "russh pubkey auth {} failed after RSA SHA-512/256/1 negotiation attempts: {detail}",
        config.username
    )))
}

/// Delegate authentication to a running SSH agent (`SSH_AUTH_SOCK`).
///
/// The agent holds the private keys; AeroFTP never sees key material.
/// We enumerate the agent's identities and try each public key in turn,
/// applying the same RSA SHA-2 hash fallback chain as the key-file path
/// so an `rsa-sha2-512`-only server still authenticates against an RSA
/// agent key. Certificate identities are skipped (only plain public
/// keys are attempted in this first cut).
///
/// Unix only: `connect_env()` resolves a `UnixStream` from
/// `SSH_AUTH_SOCK`. On other platforms this returns a typed transport
/// error (soft, so the auto policy can still fall back) rather than
/// failing the build. Windows agent transports (Pageant / OpenSSH
/// named pipe) are a separate follow-up.
#[cfg(unix)]
async fn authenticate_agent(
    handle: &mut Handle<RusshHandler>,
    username: &str,
) -> Result<(), AerorsyncError> {
    use russh::keys::agent::client::AgentClient;
    use russh::keys::agent::AgentIdentity;

    let mut agent = AgentClient::connect_env().await.map_err(|e| {
        AerorsyncError::transport(format!(
            "ssh-agent connect (SSH_AUTH_SOCK): {e}; is an agent running and SSH_AUTH_SOCK set?"
        ))
    })?;
    let identities = agent
        .request_identities()
        .await
        .map_err(|e| AerorsyncError::transport(format!("ssh-agent request_identities: {e}")))?;
    if identities.is_empty() {
        return Err(AerorsyncError::transport(
            "ssh-agent has no identities loaded (run `ssh-add` first)",
        ));
    }

    let mut last_error: Option<String> = None;
    for identity in &identities {
        let public_key = match identity {
            AgentIdentity::PublicKey { key, .. } => key.clone(),
            // Certificate auth via agent is out of scope for this first
            // cut: skip and let a plain-key identity (if any) succeed.
            AgentIdentity::Certificate { .. } => continue,
        };
        let is_rsa = matches!(public_key.algorithm(), Algorithm::Rsa { .. });
        let attempts: Vec<Option<HashAlg>> = if is_rsa {
            vec![Some(HashAlg::Sha512), Some(HashAlg::Sha256), None]
        } else {
            vec![None]
        };
        for hash in attempts {
            match handle
                .authenticate_publickey_with(username, public_key.clone(), hash, &mut agent)
                .await
            {
                Ok(AuthResult::Success) => return Ok(()),
                Ok(AuthResult::Failure { .. }) => continue,
                Err(e) => {
                    last_error = Some(e.to_string());
                    continue;
                }
            }
        }
    }

    let detail =
        last_error.unwrap_or_else(|| "all agent identities rejected by server".to_string());
    Err(AerorsyncError::transport(format!(
        "ssh-agent auth {username} failed against all {} agent identities: {detail}",
        identities.len()
    )))
}

#[cfg(not(unix))]
async fn authenticate_agent(
    _handle: &mut Handle<RusshHandler>,
    _username: &str,
) -> Result<(), AerorsyncError> {
    Err(AerorsyncError::transport(
        "SSH agent auth is not available on this platform yet \
         (Unix SSH_AUTH_SOCK only; Windows Pageant/named-pipe is a follow-up)",
    ))
}

impl RusshSessionTransport {
    /// Dial `config.host:config.port`, check the host key against
    /// `config.host_key_policy` and authenticate: `none` first, then exactly
    /// one configured credential (password, else agent, else key file).
    /// Returns a transport whose `handshake_count` is 1.
    ///
    /// X1, every way this second login can be refused after the session's
    /// first one logged in, and the verdict (hard: the sync stops before
    /// any write, at the gate or at the transfer; unavailable: the sync goes
    /// on over the first connection, which is still logged in as the user
    /// approved):
    /// - the host key is not the pinned one (`russh::Error::UnknownKey` at
    ///   connect): hard, `HostKeyRejected`;
    /// - the pinned key is not the login key (local fingerprint check,
    ///   nothing offered): hard, `PinnedKeyMismatch`;
    /// - a password pin this login cannot repeat: hard,
    ///   `PinnedPasswordMismatch`;
    /// - the server answers `Failure` to the pinned key (every RSA hash
    ///   form) or the pinned password: hard, `PinnedLoginRefused`. SSH gives
    ///   the same answer for a revoked key, a changed password, a disabled
    ///   or locked account and a server that now wants another factor
    ///   (`partial_success`): each is that refusal;
    /// - too many authentication failures: the server disconnects; after a
    ///   `Failure` it answered, that is the refusal above (hard); a
    ///   disconnect, a timeout or a dropped connection with no refusal
    ///   answered is unavailable (`TransportFailure`): an unanswered
    ///   credential says nothing about it;
    /// - an unpinned login refused (no recorded method: the CLI, a profile
    ///   without one): unavailable, there is no pin it breaks;
    /// - an ssh-agent login: never pinned (no agent identity is recorded at
    ///   login, and the GUI's SFTP session has no agent method, so no delta
    ///   login of a GUI session goes through the agent); a refused agent
    ///   identity, or no agent at all, is unavailable;
    /// - a keyboard-interactive or `none` session makes no second login at
    ///   all (`SftpProvider::rsync_config_for_delta` gives it none): it
    ///   stays on the pinned SFTP path.
    pub async fn connect(config: SshTransportConfig) -> Result<Self, AerorsyncError> {
        // A pinned key that is not the login key is refused before the
        // socket opens, so the server sees no connection from it at all.
        if let Some(pinned) = &config.pinned_private_key {
            pinned.verified_key()?;
        }
        // The same before the socket opens for a session that logged in
        // with a password: this login repeats that method or none at all.
        if config.pinned_password
            && (config.usable_password().is_none()
                || config.pinned_private_key.is_some()
                || config.auth_agent)
        {
            return Err(AerorsyncError::pinned_password_mismatch(
                "the session logged in with a password and this login has no password to repeat it",
            ));
        }
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let handshake_count = Arc::new(AtomicU32::new(0));
        let raw_open_count = Arc::new(AtomicU32::new(0));

        let preferred = aerorsync_preferred();

        let russh_config = Arc::new(delta_ssh_client_config(config.io_timeout_ms, preferred));

        let handler = RusshHandler::new(config.host_key_policy.clone());
        let ended = handler.ended.subscribe();
        let channel_closes = handler.channel_closes.clone();
        let addr = format!("{}:{}", config.host, config.port);
        let mut handle = if config.connect_timeout_ms > 0 {
            let connect_timeout = Duration::from_millis(config.connect_timeout_ms);
            tokio::time::timeout(connect_timeout, connect_russh(russh_config, &addr, handler))
                .await
                .map_err(|_| {
                    AerorsyncError::transport(format!(
                        "russh connect {addr} timed out after {} ms",
                        config.connect_timeout_ms
                    ))
                })?
                .map_err(|e| connect_error(&addr, e))?
        } else {
            connect_russh(russh_config, &addr, handler)
                .await
                .map_err(|e| connect_error(&addr, e))?
        };

        // Auth precedence: password > agent > key-file. The paths are
        // exclusive on purpose: a profile that ships several credentials
        // should not silently retry one after the other (it would mask
        // which credential the server actually accepted, complicating
        // audit). The caller picks one via the profile's auth method.
        // `none` goes before all three: it sends no credential, so it
        // blurs nothing, and an account the server lets in with no
        // credential is reachable only through it.
        //
        // A pinned key overrides all of that: the caller's session logged
        // in with that key, so this one offers that key and nothing else,
        // `none` included.
        //
        // A password pin does the same for a password session: `none`
        // would let a server that accepts it later put this login in an
        // account or root the session is not in.
        if config.pinned_private_key.is_some() {
            authenticate_publickey_with_rsa_fallbacks(&mut handle, &config).await?;
        } else if config.pinned_password {
            let password = config.usable_password().ok_or_else(|| {
                AerorsyncError::pinned_password_mismatch("the password pin has no password")
            })?;
            authenticate_password(&mut handle, &config.username, password, true).await?;
        } else if authenticate_none(&mut handle, &config.username).await? {
            tracing::info!("aerorsync: server accepted the account with no credential");
        } else if let Some(password) = config.usable_password() {
            authenticate_password(&mut handle, &config.username, password, false).await?;
        } else if config.auth_agent {
            authenticate_agent(&mut handle, &config.username).await?;
        } else {
            authenticate_publickey_with_rsa_fallbacks(&mut handle, &config).await?;
        }

        handshake_count.store(1, Ordering::SeqCst);

        Ok(Self {
            handle: Arc::new(HandleSlot::new(Some(Login {
                handle,
                ended,
                channel_closes,
            }))),
            cancel_flag,
            handshake_count,
            raw_open_count,
            config,
        })
    }

    pub fn handshake_count(&self) -> u32 {
        self.handshake_count.load(Ordering::SeqCst)
    }

    /// Endpoint host of the underlying SSH session config. Used by the
    /// batch path to pick a per-endpoint [`PreambleProfile`] without
    /// threading the host through every call site.
    pub fn endpoint_host(&self) -> &str {
        &self.config.host
    }

    /// Z.1.2 - reconnect orchestration.
    ///
    /// Tear the current SSH handle down and re-run `connect()` using the
    /// saved [`SshTransportConfig`]. The new handle is swapped into the
    /// shared [`HandleSlot`] so every clone produced via
    /// [`share_session`](Self::share_session) immediately uses it on the
    /// next [`open_raw_channel`](Self::open_raw_channel) call. The
    /// `handshake_count` is incremented so observers (i.e. `BatchStats`)
    /// can detect that a reconnect happened.
    ///
    /// The function returns `Err` when the underlying re-connect fails:
    /// in that case the handle is left empty and the next
    /// `open_raw_channel` will surface "handle is closed". Callers must
    /// classify the original transfer error before invoking this method
    /// (see [`TransferError::is_transient_channel_drop`](crate::aerorsync::types::TransferError::is_transient_channel_drop));
    /// reconnecting on a hard rejection (host-key mismatch, auth refused)
    /// would silently mask a security-relevant fault.
    pub async fn reconnect(&self) -> Result<(), AerorsyncError> {
        if self.cancel_flag.load(Ordering::SeqCst) {
            return Err(AerorsyncError::cancelled(
                "RusshSessionTransport cancelled before reconnect",
            ));
        }

        // Best-effort tear-down of the old handle so the server side does
        // not see a stale connection holding the channel for a while.
        // We hold the inner lock only long enough to swap the option:
        // dropping the lock before the `connect()` call below avoids
        // blocking concurrent reads of `handshake_count` and lets a
        // racing cancel observe the empty slot.
        let old = {
            let mut guard = self.handle.inner.lock().await;
            guard.take()
        };
        if let Some(Login { handle, .. }) = old {
            // Best-effort disconnect: ignore the result, we are about to
            // open a new session anyway. russh's `disconnect` is a tiny
            // protocol message + EOF, so this is bounded latency.
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "reconnect", "en-US")
                .await;
        }

        // Run a fresh connect using the saved config. This re-uses the
        // existing `connect()` so all the host-key, algorithm pref, RSA
        // hash retry logic remains the single source of truth. Wrap the wait
        // so cancellation aborts reconnect promptly.
        let fresh = unless_cancelled(
            &self.cancel_flag,
            "reconnect",
            Self::connect(self.config.clone()),
        )
        .await??;
        // Pull the new handle out of `fresh` so we can plant it on `self`.
        // `fresh` is then dropped: its `Arc`s decrement to zero without
        // surfacing in observers because none of them ever saw it.
        let new_handle = {
            let mut guard = fresh.handle.inner.lock().await;
            guard.take()
        };
        if new_handle.is_none() {
            return Err(AerorsyncError::transport(
                "reconnect: fresh connect() returned without an authenticated handle",
            ));
        }

        // Swap the new handle into the shared slot after re-checking
        // cancellation under the installation lock. If cancellation won while
        // `Self::connect` was in flight, dispose of the fresh connection
        // instead of retaining it.
        let mut guard = self.handle.inner.lock().await;
        if self.cancel_flag.load(Ordering::SeqCst) {
            drop(guard);
            if let Some(Login { handle, .. }) = new_handle {
                let _ = handle
                    .disconnect(russh::Disconnect::ByApplication, "cancelled", "en-US")
                    .await;
            }
            return Err(AerorsyncError::cancelled(
                "RusshSessionTransport cancelled during reconnect",
            ));
        }
        *guard = new_handle;
        self.handle.connection.fetch_add(1, Ordering::SeqCst);
        drop(guard);
        self.handshake_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    pub fn raw_open_count(&self) -> u32 {
        self.raw_open_count.load(Ordering::SeqCst)
    }

    pub fn share_session(&self) -> Self {
        Self {
            handle: self.handle.clone(),
            cancel_flag: self.cancel_flag.clone(),
            handshake_count: self.handshake_count.clone(),
            raw_open_count: self.raw_open_count.clone(),
            config: self.config.clone(),
        }
    }

    #[cfg(test)]
    pub(crate) fn test_with_empty_handle(config: SshTransportConfig, handshake_count: u32) -> Self {
        Self {
            handle: Arc::new(HandleSlot::new(None)),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            handshake_count: Arc::new(AtomicU32::new(handshake_count)),
            raw_open_count: Arc::new(AtomicU32::new(0)),
            config,
        }
    }

    #[cfg(test)]
    pub(crate) fn test_set_handshake_count(&self, value: u32) {
        self.handshake_count.store(value, Ordering::SeqCst);
    }

    /// Open a new channel over the existing SSH session and exec the
    /// remote command. Returns a [`RusshRawStream`] that the driver can
    /// drive as a [`RawByteStream`].
    pub async fn open_raw_channel(
        &self,
        request: RemoteExecRequest,
    ) -> Result<RusshRawStream, AerorsyncError> {
        self.raw_open_count.fetch_add(1, Ordering::SeqCst);
        if self.cancel_flag.load(Ordering::SeqCst) {
            return Err(AerorsyncError::cancelled(
                "RusshSessionTransport cancelled before open_raw_channel",
            ));
        }
        self.handle.check_commands()?;
        let guard = self.handle.inner.lock().await;
        // Again: the lock may have been held by a request left unanswered.
        self.handle.check_commands()?;
        let login = guard.as_ref().ok_or_else(|| {
            AerorsyncError::transport(
                "RusshSessionTransport handle is closed; call connect() first",
            )
        })?;
        let connection = self.handle.connection.load(Ordering::SeqCst);
        let ended = login.ended.clone();
        let channel_closes = login.channel_closes.clone();
        let open = login.handle.channel_open_session();
        let channel = unless_cancelled(&self.cancel_flag, "channel_open_session", open)
            .await?
            .map_err(|e| AerorsyncError::transport(format!("russh channel_open_session: {e}")))?;
        // Register before `exec` so an immediate peer `Close` is not missed;
        // dropping `closed` on an exec error removes the entry automatically.
        let closed = channel_closes.register(channel.id());
        let cmd = request.full_command_line();
        // Diagnostic: record the exact remote command line the server's
        // ForceCommand wrapper will see. Env-gated, best-effort, no
        // behaviour change when unset.
        if let Ok(dir) = std::env::var("AEROFTP_WIRE_DUMP_DIR") {
            if !dir.is_empty() {
                use std::io::Write as _;
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(std::path::Path::new(&dir).join("remote_command.txt"))
                {
                    let _ = writeln!(f, "{cmd}");
                }
            }
        }
        channel
            .exec(true, cmd.as_str())
            .await
            .map_err(|e| AerorsyncError::transport(format!("russh channel.exec({cmd}): {e}")))?;
        Ok(RusshRawStream::new(
            self.cancel_flag.clone(),
            ended,
            closed,
            channel,
            self.handle.clone(),
            connection,
            self.reply_limit(),
        ))
    }

    /// How long the server may take to answer an exec request.
    fn reply_limit(&self) -> Duration {
        Duration::from_millis(self.config.io_timeout_ms)
    }

    /// Drain a channel-exec result fully. Returns stdout + stderr + exit
    /// code, mirroring the libssh2 `exec_once` semantics.
    async fn drain_exec_channel(
        &self,
        channel: Channel<Msg>,
        connection: u32,
    ) -> Result<RemoteCommandOutput, AerorsyncError> {
        // As in `ssh_exec`: a late `ExitStatus` may follow `Eof`, but a
        // server that never sends `Close` must not hold the caller.
        const EOF_GRACE: Duration = Duration::from_secs(5);
        let (mut incoming, channel) = channel.split();
        let mut answered = false;
        let reply_by = tokio::time::Instant::now() + self.reply_limit();
        let mut draining = false;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut exit_code: Option<i32> = None;

        loop {
            if self.cancel_flag.load(Ordering::SeqCst) {
                return Err(AerorsyncError::cancelled(
                    "RusshSessionTransport cancelled mid drain_exec_channel",
                ));
            }
            let wait = unless_cancelled(&self.cancel_flag, "exec", incoming.wait());
            let message = if draining {
                tokio::time::timeout(EOF_GRACE, wait)
                    .await
                    .unwrap_or(Ok(None))?
            } else if answered {
                wait.await?
            } else {
                match tokio::time::timeout_at(reply_by, wait).await {
                    Ok(message) => message?,
                    Err(_) => {
                        let limit = self.reply_limit();
                        return Err(self.handle.unanswered(&channel, connection, limit).await);
                    }
                }
            };
            if !answered && is_answer(&message) {
                answered = true;
                self.handle.answered(connection);
            }
            match message {
                Some(ChannelMsg::Data { data }) => {
                    stdout.extend_from_slice(&data);
                }
                Some(ChannelMsg::ExtendedData { data, ext }) => {
                    if ext == 1 {
                        stderr.extend_from_slice(&data);
                    } else {
                        // Unknown extended data channel: append to stderr
                        // for visibility instead of dropping.
                        stderr.extend_from_slice(&data);
                    }
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => {
                    exit_code = Some(exit_status as i32);
                }
                Some(ChannelMsg::Eof) => {
                    // Server signalled end of stdout/stderr. Continue
                    // waiting for ExitStatus + Close if not yet seen.
                    draining = true;
                }
                Some(ChannelMsg::Close) | None => {
                    break;
                }
                Some(ChannelMsg::Failure) => {
                    return Err(refused(&channel).await);
                }
                Some(_) => {
                    // ExitSignal, Success, WindowAdjusted, etc.
                    continue;
                }
            }
        }

        let _ = channel.close().await;
        Ok(RemoteCommandOutput {
            exit_code: exit_code.unwrap_or(-1),
            stdout,
            stderr,
        })
    }

    pub async fn cancel(&self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        let mut guard = self.handle.inner.lock().await;
        if let Some(handle) = guard.take() {
            drop(handle);
        }
    }

    pub async fn close(&self) -> Result<(), AerorsyncError> {
        let mut guard = self.handle.inner.lock().await;
        if let Some(handle) = guard.take() {
            drop(handle);
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn test_dummy_config() -> SshTransportConfig {
    use std::path::PathBuf;
    SshTransportConfig {
        host: "127.0.0.1".into(),
        port: 22,
        username: "test".into(),
        private_key_path: PathBuf::from("/dev/null"),
        connect_timeout_ms: 5_000,
        io_timeout_ms: 30_000,
        worker_idle_poll_ms: 250,
        max_frame_size: 1 << 20,
        host_key_policy: SshHostKeyPolicy::AcceptAny,
        probe_request: RemoteExecRequest {
            program: "rsync".into(),
            args: vec!["--version".into()],
            environment: Vec::new(),
        },
        auth_password: None,
        auth_agent: false,
        pinned_private_key: None,
        pinned_password: false,
    }
}

/// How much of a write is handed to russh at a time. The packets cut from one
/// piece share its buffer until the last of them is sent, so this bounds what
/// a slow connection keeps alive beyond the packets still queued. A multiple of
/// the usual 32 KiB packet, so a piece ends on a full one.
const WRITE_PIECE_BYTES: usize = 256 * 1024;

/// Channel-backed [`RawByteStream`] returned by
/// [`RusshSessionTransport::open_raw_channel`]. Drives a single
/// `russh::Channel<Msg>` for the lifetime of one rsync exec on the
/// remote.
pub struct RusshRawStream {
    cancel_flag: Arc<AtomicBool>,
    /// The connection the channel is on.
    ended: Ended,
    /// Surplus bytes from a prior `ChannelMsg::Data` that exceeded the
    /// caller's `read_bytes(max)` allocation. Drained ahead of any new
    /// `wait()` call. A deque, as russh joins unread packets into messages as
    /// long as the receive window: taking the front of a `Vec` would move the
    /// rest every time.
    pending: VecDeque<u8>,
    /// What the server sent while a write waited for room, still to be read.
    early: VecDeque<ChannelMsg>,
    /// Accounted byte footprint of `early` (payload plus per-entry overhead).
    early_bytes: usize,
    /// Cap on `early_bytes` before `write_piece` stops polling `incoming` and
    /// lets russh apply SSH receive-window backpressure. Defaults to
    /// [`EARLY_BYTES`]; overridden in tests to exercise the cap cheaply.
    early_limit: usize,
    /// True once a `ChannelMsg::Eof` has been buffered in `early`; repeated
    /// EOF packets from a misbehaving peer are ignored so they cannot grow
    /// `early` past the byte bound.
    early_eof: bool,
    /// How the command ended, as far as the server has said so far.
    outcome: CommandOutcome,
    /// True after `ChannelMsg::Eof` / `Close` / `None`. Subsequent
    /// `read_bytes` returns `Ok(vec![])` per [`RawByteStream`] contract.
    eof: bool,
    /// `None` after `shutdown` or after the channel naturally ends.
    channel: Option<(ChannelReadHalf, ChannelWriteHalf<Msg>, ChannelClosed)>,
    /// The session, to remember a request left unanswered.
    session: Arc<HandleSlot>,
    /// Which connection of `session` the channel is on.
    connection: u32,
    /// True once the server has sent anything but a window update. Until then
    /// a read waits no longer than `reply_by`.
    answered: bool,
    reply_by: tokio::time::Instant,
    reply_limit: Duration,
}

impl RusshRawStream {
    fn new(
        cancel_flag: Arc<AtomicBool>,
        ended: Ended,
        closed: ChannelClosed,
        channel: Channel<Msg>,
        session: Arc<HandleSlot>,
        connection: u32,
        reply_limit: Duration,
    ) -> Self {
        let (incoming, outgoing) = channel.split();
        Self {
            cancel_flag,
            ended,
            pending: VecDeque::new(),
            early: VecDeque::new(),
            early_bytes: 0,
            early_limit: EARLY_BYTES,
            early_eof: false,
            outcome: CommandOutcome::default(),
            eof: false,
            channel: Some((incoming, outgoing, closed)),
            session,
            connection,
            answered: false,
            reply_by: tokio::time::Instant::now() + reply_limit,
            reply_limit,
        }
    }
}

/// How a wait for room ended, or what came in the meantime.
enum Room {
    Sent(Result<(), russh::Error>),
    ConnectionEnded,
    ChannelClosed,
    Received(Option<ChannelMsg>),
    Unanswered,
}

impl RusshRawStream {
    /// Send one piece. russh waits for the server to make room, and only that
    /// wakes it: not a cancel, not the end of the connection, and not the
    /// server refusing the command or ending it, which means no room will
    /// come. So all of them are watched here. A command that runs and is slow
    /// to read has no limit, as in `read_bytes`: hashing a large file sends
    /// nothing for minutes.
    async fn write_piece(&mut self, piece: &[u8]) -> Result<(), AerorsyncError> {
        let Some((incoming, channel, closed)) = self.channel.as_mut() else {
            return Err(AerorsyncError::transport(
                "RusshRawStream channel already closed",
            ));
        };
        let error = {
            let send = channel.data_bytes(piece.to_vec());
            tokio::pin!(send);
            loop {
                // Each message starts the wait below anew, and with it the
                // time until it looks at the flag.
                if self.cancel_flag.load(Ordering::SeqCst) {
                    return Err(AerorsyncError::cancelled(
                        "RusshRawStream cancelled mid write_bytes",
                    ));
                }
                let step = async {
                    tokio::select! {
                        biased;
                        sent = &mut send => Room::Sent(sent),
                        _ = self.ended.changed() => Room::ConnectionEnded,
                        message = incoming.wait(), if self.early_bytes < self.early_limit => {
                            Room::Received(message)
                        }
                        _ = closed.wait(), if self.early_bytes >= self.early_limit => {
                            Room::ChannelClosed
                        }
                        _ = tokio::time::sleep_until(self.reply_by), if !self.answered => {
                            Room::Unanswered
                        }
                    }
                };
                let message = match unless_cancelled(&self.cancel_flag, "write_bytes", step).await?
                {
                    Room::Sent(sent) => {
                        return sent.map_err(|e| {
                            AerorsyncError::transport(format!("russh channel.data: {e}"))
                        });
                    }
                    Room::ConnectionEnded => {
                        return Err(AerorsyncError::transport(
                            "russh channel.data: the connection ended",
                        ));
                    }
                    Room::ChannelClosed => {
                        if sent_at_the_end(send.as_mut()).await {
                            return Ok(());
                        }
                        break AerorsyncError::transport(
                            "russh channel.data: the command ended before it read its input",
                        );
                    }
                    Room::Unanswered => {
                        break self
                            .session
                            .unanswered(channel, self.connection, self.reply_limit)
                            .await;
                    }
                    Room::Received(message) => message,
                };
                if !self.answered && is_answer(&message) {
                    self.answered = true;
                    self.session.answered(self.connection);
                }
                match message {
                    Some(ChannelMsg::Failure) => break refused(channel).await,
                    None | Some(ChannelMsg::Close) => {
                        if sent_at_the_end(send.as_mut()).await {
                            return Ok(());
                        }
                        break AerorsyncError::transport(
                            "russh channel.data: the command ended before it read its input",
                        );
                    }
                    Some(message @ ChannelMsg::Data { .. }) => {
                        self.early_bytes =
                            self.early_bytes.saturating_add(early_entry_bytes(&message));
                        self.early.push_back(message);
                    }
                    Some(ChannelMsg::Eof) => {
                        // Buffer at most one EOF marker; repeated SSH_MSG_CHANNEL_EOF
                        // packets carry no new state and must not grow `early` without
                        // bound while `early_entry_bytes` keeps EOF at cost 0.
                        if !self.early_eof {
                            self.early_eof = true;
                            self.early.push_back(ChannelMsg::Eof);
                        }
                    }
                    Some(message) => note_end(&mut self.outcome, &message),
                }
            }
        };
        // What the server said last is still in the queue when the close was
        // seen before it. A closed channel never makes this wait.
        note_queued(&mut self.outcome, incoming).await;
        self.eof = true;
        self.channel = None;
        Err(error)
    }
}

/// Long enough to take a message that is already there.
const QUEUED: Duration = Duration::from_millis(1);

/// For all of them: a server that goes on writing holds nobody.
const QUEUE_LIMIT: Duration = Duration::from_secs(1);

/// How long the command's output may stay open after its exit status: another
/// process of the server can hold it.
const OUTPUT_GRACE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });

/// Where the messages of a channel come from: russh, or a test.
trait Incoming {
    fn next(&mut self) -> impl std::future::Future<Output = Option<ChannelMsg>> + Send;
}

impl Incoming for ChannelReadHalf {
    fn next(&mut self) -> impl std::future::Future<Output = Option<ChannelMsg>> + Send {
        self.wait()
    }
}

/// Note what the messages already in `incoming` say about the end.
async fn note_queued(outcome: &mut CommandOutcome, incoming: &mut impl Incoming) {
    let until = tokio::time::Instant::now() + QUEUE_LIMIT;
    while tokio::time::Instant::now() < until {
        let Ok(Some(message)) = tokio::time::timeout(QUEUED, incoming.next()).await else {
            return;
        };
        note_end(outcome, &message);
    }
}

/// Keep what `message` says about the end of the command.
fn note_end(outcome: &mut CommandOutcome, message: &ChannelMsg) {
    match message {
        ChannelMsg::ExtendedData { data, ext: 1 } => outcome.add_stderr(data),
        ChannelMsg::ExitStatus { exit_status } => outcome.status = Some(*exit_status),
        ChannelMsg::ExitSignal { signal_name, .. } => {
            outcome.signal = Some(format!("{signal_name:?}"));
        }
        _ => {}
    }
}

/// How much output (payload plus per-message entry overhead) is kept for the
/// reader while a write waits for room. Twice [`DELTA_SSH_CHANNEL_WINDOW`], so
/// a server that writes a burst of small messages (signatures during an upload,
/// or an error followed by `Close`) is drained without tripping an arbitrary
/// message-count cap. Past this bound `write_piece` stops polling `incoming`
/// so russh applies SSH receive-window backpressure while unread output stays
/// in russh's channel queue (to be drained in order by `read_bytes` once the
/// write finishes), and watches [`ChannelClosed`] from
/// [`RusshHandler::channel_close`] so a peer `Close` is still observed
/// promptly without blocking on unread messages.
const EARLY_BYTES: usize = 2 * DELTA_SSH_CHANNEL_WINDOW as usize;

/// Accounted byte footprint of one `early` entry. `Data` counts its payload
/// plus the `ChannelMsg` slot so many tiny packets cannot grow the deque
/// without bound; `Eof` costs 0 because `write_piece` deduplicates repeated
/// EOF packets via `early_eof`, so at most one marker enters `early` and it
/// never prevents polling the `Close` that follows it.
fn early_entry_bytes(message: &ChannelMsg) -> usize {
    match message {
        ChannelMsg::Data { data } => data.len().saturating_add(std::mem::size_of::<ChannelMsg>()),
        _ => 0,
    }
}

/// How long a send may still take once the command has ended.
const LAST_SEND_LIMIT: Duration = Duration::from_millis(250);

/// Whether the send goes through although the command has ended. A server may
/// close right after the last bytes of a session that went well, while the send
/// waits for something other than room, such as russh's queue.
async fn sent_at_the_end(
    send: impl std::future::Future<Output = Result<(), russh::Error>>,
) -> bool {
    matches!(
        tokio::time::timeout(LAST_SEND_LIMIT, send).await,
        Ok(Ok(()))
    )
}

/// Append raw channel bytes when the existing wire-dump diagnostic is
/// enabled. Unlike the annotated preamble dumps this preserves exact
/// post-preamble framing for byte-level comparison with a stock peer.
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
impl RawByteStream for RusshRawStream {
    async fn read_bytes(&mut self, max: usize) -> Result<Vec<u8>, AerorsyncError> {
        if self.cancel_flag.load(Ordering::SeqCst) {
            return Err(AerorsyncError::cancelled(
                "RusshRawStream cancelled before read_bytes",
            ));
        }
        // Drain any surplus from a previous Data event before issuing a
        // fresh wait().
        if !self.pending.is_empty() {
            let take = self.pending.len().min(max);
            let result: Vec<u8> = self.pending.drain(..take).collect();
            return Ok(result);
        }
        if self.eof {
            return Ok(Vec::new());
        }
        let (incoming, channel, _) = match self.channel.as_mut() {
            Some((incoming, channel, closed)) => (incoming, channel, closed),
            None => {
                self.eof = true;
                return Ok(Vec::new());
            }
        };

        loop {
            if self.cancel_flag.load(Ordering::SeqCst) {
                return Err(AerorsyncError::cancelled(
                    "RusshRawStream cancelled mid read_bytes",
                ));
            }
            let message = if let Some(early) = self.early.pop_front() {
                self.early_bytes = self.early_bytes.saturating_sub(early_entry_bytes(&early));
                Some(early)
            } else {
                let wait = unless_cancelled(&self.cancel_flag, "read_bytes", incoming.wait());
                if self.answered {
                    wait.await?
                } else {
                    match tokio::time::timeout_at(self.reply_by, wait).await {
                        Ok(message) => message?,
                        Err(_) => {
                            let error = self
                                .session
                                .unanswered(channel, self.connection, self.reply_limit)
                                .await;
                            self.eof = true;
                            self.channel = None;
                            return Err(error);
                        }
                    }
                }
            };
            if !self.answered && is_answer(&message) {
                self.answered = true;
                self.session.answered(self.connection);
            }
            match message {
                Some(ChannelMsg::Data { data }) => {
                    let bytes = data.to_vec();
                    // Record the channel event once, before splitting any
                    // surplus into `pending`; draining `pending` must not
                    // duplicate bytes in the diagnostic transcript.
                    wire_dump_raw_append("raw_server_to_client.bin", &bytes);
                    if bytes.len() > max {
                        let surplus = bytes[max..].to_vec();
                        self.pending = surplus.into();
                        return Ok(bytes[..max].to_vec());
                    }
                    return Ok(bytes);
                }
                Some(ChannelMsg::Eof) => {
                    self.eof = true;
                    return Ok(Vec::new());
                }
                Some(ChannelMsg::Close) | None => {
                    self.eof = true;
                    self.channel = None;
                    return Ok(Vec::new());
                }
                Some(ChannelMsg::Failure) => {
                    let error = refused(channel).await;
                    self.eof = true;
                    self.channel = None;
                    return Err(error);
                }
                Some(message) => note_end(&mut self.outcome, &message),
            }
        }
    }

    async fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), AerorsyncError> {
        if self.cancel_flag.load(Ordering::SeqCst) {
            return Err(AerorsyncError::cancelled(
                "RusshRawStream cancelled before write_bytes",
            ));
        }
        // `data_bytes` and not `data`: the latter copies through an 8 KiB
        // buffer and sends one packet per buffer, whatever size the server
        // accepts.
        for piece in bytes.chunks(WRITE_PIECE_BYTES) {
            self.write_piece(piece).await?;
        }
        wire_dump_raw_append("raw_client_to_server.bin", bytes);
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<(), AerorsyncError> {
        self.eof = true;
        if let Some(channel) = self.channel.as_mut() {
            channel
                .1
                .eof()
                .await
                .map_err(|e| AerorsyncError::transport(format!("russh channel.eof: {e}")))?;
        }
        // Drop the channel after eof so further read_bytes/write_bytes
        // surface the typed "channel closed" error.
        self.channel = None;
        Ok(())
    }

    async fn wait_end(&mut self, limit: Duration) -> Result<CommandOutcome, AerorsyncError> {
        let mut until = tokio::time::Instant::now() + limit;
        if self.outcome.is_known() {
            until = until.min(tokio::time::Instant::now() + OUTPUT_GRACE);
        }
        // Stderr ends with the output, so the end of the output and a status
        // are all there is to know. Without both, the close says it.
        let mut output_ended = self.eof;
        let mut early = std::mem::take(&mut self.early);
        self.early_bytes = 0;
        while let Some((incoming, _, _)) = self.channel.as_mut() {
            if output_ended && self.outcome.is_known() {
                break;
            }
            let message = match early.pop_front() {
                Some(message) => Some(message),
                None => {
                    let wait = unless_cancelled(&self.cancel_flag, "wait_end", incoming.wait());
                    match tokio::time::timeout_at(until, wait).await {
                        Ok(message) => message?,
                        Err(_) => break,
                    }
                }
            };
            match message {
                Some(ChannelMsg::Eof) => output_ended = true,
                Some(ChannelMsg::Close) | None => self.channel = None,
                Some(message) => {
                    let was_known = self.outcome.is_known();
                    note_end(&mut self.outcome, &message);
                    if !was_known && self.outcome.is_known() {
                        until = until.min(tokio::time::Instant::now() + OUTPUT_GRACE);
                    }
                }
            }
        }
        self.eof = true;
        Ok(self.outcome.clone())
    }

    /// The messages of a channel come in order, and each one is noted when it
    /// is read: all that came before the last byte read is here.
    async fn set_stderr_aside(&mut self) {
        self.outcome.set_stderr_aside();
    }
}

#[async_trait]
impl RemoteShellTransport for RusshSessionTransport {
    type Stream = RusshUnusedStream;

    async fn probe(&self) -> Result<TransportProbe, AerorsyncError> {
        let output = self.exec(self.config.probe_request.clone()).await?;
        if output.exit_code != 0 {
            return Err(AerorsyncError::transport(format!(
                "russh probe exited with code {}: {}",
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
        if self.cancel_flag.load(Ordering::SeqCst) {
            return Err(AerorsyncError::cancelled(
                "RusshSessionTransport cancelled before exec",
            ));
        }
        self.handle.check_commands()?;
        let guard = self.handle.inner.lock().await;
        // Again: the lock may have been held by a request left unanswered.
        self.handle.check_commands()?;
        let login = guard.as_ref().ok_or_else(|| {
            AerorsyncError::transport(
                "RusshSessionTransport handle is closed; call connect() first",
            )
        })?;
        let connection = self.handle.connection.load(Ordering::SeqCst);
        let open = login.handle.channel_open_session();
        let channel = unless_cancelled(&self.cancel_flag, "channel_open_session", open)
            .await?
            .map_err(|e| AerorsyncError::transport(format!("russh channel_open_session: {e}")))?;
        let cmd = request.full_command_line();
        channel
            .exec(true, cmd.as_str())
            .await
            .map_err(|e| AerorsyncError::transport(format!("russh channel.exec({cmd}): {e}")))?;
        self.drain_exec_channel(channel, connection).await
    }

    async fn open_stream(
        &self,
        _request: RemoteExecRequest,
    ) -> Result<Self::Stream, AerorsyncError> {
        Err(AerorsyncError::transport(
            "RusshSessionTransport does not support the legacy RSNP framed stream",
        ))
    }

    async fn cancel(&self) -> Result<(), AerorsyncError> {
        Self::cancel(self).await;
        Ok(())
    }

    fn cancel_handle(&self) -> CancelHandle {
        CancelHandle::new(self.cancel_flag.clone(), None)
    }
}

#[async_trait]
impl RawRemoteShellTransport for RusshSessionTransport {
    type RawStream = RusshRawStream;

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
        self.open_raw_channel(request).await
    }
}

pub struct RusshUnusedStream;

#[async_trait]
impl crate::aerorsync::transport::BidirectionalByteStream for RusshUnusedStream {
    async fn write_frame(&mut self, _frame: &[u8]) -> Result<(), AerorsyncError> {
        Err(AerorsyncError::transport(
            "RusshUnusedStream cannot be driven: RusshSessionTransport \
             only supports the raw byte path",
        ))
    }

    async fn read_frame(&mut self) -> Result<Vec<u8>, AerorsyncError> {
        Err(AerorsyncError::transport(
            "RusshUnusedStream cannot be driven: RusshSessionTransport \
             only supports the raw byte path",
        ))
    }

    async fn shutdown(&mut self) -> Result<(), AerorsyncError> {
        Ok(())
    }
}

/// The server refused the request on `channel`. The channel is given back:
/// russh sends no close when a `Channel` is dropped.
async fn refused(channel: &ChannelWriteHalf<Msg>) -> AerorsyncError {
    let _ = channel.close().await;
    commands_refused()
}

/// The error of an exec request the server refuses. The exec is the only
/// request these channels send with a reply wanted, so a channel failure can
/// only be that refusal. A server that runs no commands may then keep the
/// channel open in silence, so waiting on for a `Close` could last forever.
fn commands_refused() -> AerorsyncError {
    AerorsyncError::transport(format!(
        "{COMMANDS_UNAVAILABLE}: the server refused the exec request"
    ))
}

/// Whether `message` shows that the server took up the exec request. A window
/// update says nothing about it, and neither does the end of the channel.
fn is_answer(message: &Option<ChannelMsg>) -> bool {
    !matches!(
        message,
        None | Some(ChannelMsg::WindowAdjusted { .. } | ChannelMsg::Eof | ChannelMsg::Close)
    )
}

/// The error of one exec request that got no answer in time.
fn reply_timeout(limit: Duration) -> AerorsyncError {
    AerorsyncError::transport(format!(
        "no answer to the exec request within {} s",
        limit.as_secs()
    ))
}

/// The error of a server that leaves exec requests unanswered on one
/// connection after the other.
fn commands_unanswered(limit: Duration) -> AerorsyncError {
    AerorsyncError::transport(format!(
        "{COMMANDS_UNAVAILABLE}: no answer to the exec request within {} s",
        limit.as_secs()
    ))
}

/// The SSH settings of a delta login. Nagle's algorithm is off, as on the SFTP
/// session (russh leaves it on): it holds back each small packet of the
/// negotiation until the previous one is acknowledged.
///
/// The channel window is [`DELTA_SSH_CHANNEL_WINDOW`], not russh's 2 MiB.
fn delta_ssh_client_config(io_timeout_ms: u64, preferred: Preferred) -> Config {
    {
        let mut config = Config::default();
        config.inactivity_timeout = Some(Duration::from_millis(io_timeout_ms.max(30_000) * 2));
        config.keepalive_interval = Some(Duration::from_secs(15));
        config.keepalive_max = 3;
        config.preferred = preferred;
        config.nodelay = true;
        config.window_size = DELTA_SSH_CHANNEL_WINDOW;
        config.channel_buffer_size = DELTA_SSH_CHANNEL_BUFFER_SIZE;
        config
    }
}

/// What the server may send before it waits for a WINDOW_ADJUST, the same as
/// the application's SFTP sessions. russh grants 2 MiB and tops it up when
/// half is used, so a download had about 1 MiB in flight per round trip and
/// the server sat idle for the rest of it.
const DELTA_SSH_CHANNEL_WINDOW: u32 = 8 * 1024 * 1024;

/// Slot cap for russh's per-channel queue (`Config::channel_buffer_size`,
/// default 100). russh 0.67 coalesces consecutive `Data` / `ExtendedData`
/// packets into one entry, but each `SSH_MSG_CHANNEL_WINDOW_ADJUST` enqueues a
/// `WindowAdjusted` entry between them, so alternating adjusts and data fill
/// 100 slots in about 50 rounds and stall the session loop once `write_piece`
/// stops polling `incoming` past `EARLY_BYTES`. Setting 65536 raises this
/// headroom substantially (a much higher bound, not an absolute guarantee);
/// `russh::channels::queue` starts with an empty `VecDeque::new()` and grows
/// only on demand, while buffered payload stays bounded by
/// [`DELTA_SSH_CHANNEL_WINDOW`].
const DELTA_SSH_CHANNEL_BUFFER_SIZE: usize = 65_536;

/// The socket of a delta SSH connection that is still opening (banner + KEX).
/// `russh::client::connect_stream` spawns `session.run` after reading the SSH
/// banner; while KEX is active, `russh` does not poll its outbound command
/// receiver, so dropping the connect future on timeout or cancelled reconnect
/// would otherwise leave the task and TCP socket open until
/// `inactivity_timeout`. Dropping [`Opening`] before [`Opening::done`] fails
/// the next poll on the stream with `ConnectionAborted`, ending `session.run`
/// and closing the socket promptly on Unix and Windows alike (same pattern as
/// `src-tauri/src/ssh_shell.rs`, kept local because this module may not import
/// from the application).
struct OpeningStream {
    socket: tokio::net::TcpStream,
    opening: OpeningState,
}

enum OpeningState {
    Pending(tokio::sync::oneshot::Receiver<()>),
    /// Handshake completed: plain socket from here on.
    Done,
    Dropped,
}

struct Opening(tokio::sync::oneshot::Sender<()>);

impl Opening {
    fn new() -> (Self, tokio::sync::oneshot::Receiver<()>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        (Self(tx), rx)
    }

    fn done(self) {
        let _ = self.0.send(());
    }
}

impl OpeningStream {
    fn check(&mut self, cx: &mut std::task::Context<'_>) -> std::io::Result<()> {
        use std::future::Future as _;
        if let OpeningState::Pending(opening) = &mut self.opening {
            match std::pin::Pin::new(opening).poll(cx) {
                std::task::Poll::Ready(Ok(())) => self.opening = OpeningState::Done,
                std::task::Poll::Ready(Err(_)) => self.opening = OpeningState::Dropped,
                std::task::Poll::Pending => {}
            }
        }
        match self.opening {
            OpeningState::Dropped => Err(std::io::ErrorKind::ConnectionAborted.into()),
            _ => Ok(()),
        }
    }
}

impl tokio::io::AsyncRead for OpeningStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        self.check(cx)?;
        std::pin::Pin::new(&mut self.socket).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for OpeningStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        self.check(cx)?;
        std::pin::Pin::new(&mut self.socket).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        self.check(cx)?;
        std::pin::Pin::new(&mut self.socket).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}

async fn connect_russh(
    config: Arc<Config>,
    addr: &str,
    handler: RusshHandler,
) -> Result<Handle<RusshHandler>, russh::Error> {
    let socket = tokio::net::TcpStream::connect(addr).await?;
    if config.nodelay {
        if let Err(e) = socket.set_nodelay(true) {
            tracing::warn!("aerorsync: set_nodelay failed: {e}");
        }
    }
    let (opening, dropped) = Opening::new();
    let stream = OpeningStream {
        socket,
        opening: OpeningState::Pending(dropped),
    };
    let handle = client::connect_stream(config, stream, handler).await?;
    opening.done();
    Ok(handle)
}

/// The error of a refused or failed `client::connect`. A host key the
/// handler refused (`check_server_key` answered false, which russh reports
/// as `UnknownKey`) is a host key rejection, by the variant and never by the
/// message: the caller stops on it, where any other connect failure only
/// means the remote is not reachable for delta.
fn connect_error(addr: &str, error: russh::Error) -> AerorsyncError {
    match error {
        russh::Error::UnknownKey => AerorsyncError::host_key_rejected(format!(
            "russh connect {addr}: the server's host key is not the pinned one"
        )),
        other => AerorsyncError::transport(format!("russh connect {addr}: {other}")),
    }
}

/// Algorithm preference of the AeroRsync russh leg: the shared client policy
/// without the legacy `ssh-rsa` host-key algorithm.
///
/// The delta login pins the host key the SFTP session accepted, and the SFTP
/// session negotiates with `ssh_client_config::preferred()`, where `ssh-rsa`
/// is last. Dropping only that last entry leaves this list a prefix of the
/// SFTP one: on any server this leg picks the same host-key algorithm as the
/// session did, so the pin matches, or, when the session fell back to
/// `ssh-rsa`, finds no common algorithm and the sync takes the classic path.
/// It can never negotiate a different key and fail the pin. The classical
/// part keeps the libssh2 leg's order (`AERORSYNC_HOST_KEY_ALGS`, Z.1.4); the
/// post-quantum ML-DSA hybrids follow, which the libssh2 leg cannot offer.
fn aerorsync_preferred() -> Preferred {
    let shared = crate::ssh_client_config::preferred();
    let key: Vec<Algorithm> = shared
        .key
        .iter()
        .filter(|algorithm| **algorithm != crate::ssh_client_config::LEGACY_SSH_RSA)
        .cloned()
        .collect();
    Preferred {
        key: Cow::Owned(key),
        ..shared
    }
}

#[cfg(test)]
mod tests {

    /// The delta leg's host-key list is the shared SFTP list minus its last
    /// entry, `ssh-rsa`, so it is a prefix of it; its classical part is the
    /// libssh2 leg's list in the same order, then the ML-DSA hybrids.
    #[test]
    fn aerorsync_host_keys_are_the_shared_list_without_its_trailing_ssh_rsa() {
        let preferred = super::aerorsync_preferred();
        let keys: Vec<&str> = preferred.key.iter().map(|a| a.as_str()).collect();
        let shared = crate::ssh_client_config::preferred();
        let shared_keys: Vec<&str> = shared.key.iter().map(|a| a.as_str()).collect();
        assert_eq!(shared_keys.last(), Some(&"ssh-rsa"), "{shared_keys:?}");
        assert_eq!(keys.as_slice(), &shared_keys[..shared_keys.len() - 1]);
        let libssh2: Vec<&str> = crate::aerorsync::ssh_transport::AERORSYNC_HOST_KEY_ALGS
            .split(',')
            .collect();
        assert_eq!(&keys[..libssh2.len()], libssh2.as_slice(), "{keys:?}");
        assert_eq!(
            &keys[libssh2.len()..],
            ["ssh-mldsa44-ed25519", "ssh-mldsa87-p384"],
            "{keys:?}"
        );
        assert_eq!(preferred.kex, shared.kex);
    }
    use super::*;
    use crate::aerorsync::types::AerorsyncErrorKind;

    /// russh 0.63 hands the handler a key OR a certificate. These tests are
    /// about the key policy, so they present a key; the certificate arm is
    /// unreachable while no certificate algorithm is offered, and it has its
    /// own refusal in the handler.
    fn presented(key: &PublicKey) -> PublicKeyOrCertificate {
        PublicKeyOrCertificate::PublicKey {
            key: key.clone(),
            hash_alg: None,
        }
    }
    use secrecy::SecretString;

    fn dummy_config() -> SshTransportConfig {
        test_dummy_config()
    }

    #[test]
    fn russh_transport_satisfies_remote_shell_traits() {
        fn assert_traits<T: RemoteShellTransport + RawRemoteShellTransport>() {}
        assert_traits::<RusshSessionTransport>();
    }

    #[test]
    fn russh_transport_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<RusshSessionTransport>();
        assert_send_sync::<RusshRawStream>();
    }

    #[tokio::test]
    async fn connect_with_unreachable_host_returns_typed_transport_error() {
        let cfg = SshTransportConfig {
            port: 1,
            ..dummy_config()
        };
        match RusshSessionTransport::connect(cfg).await {
            Err(_) => {}
            Ok(_) => panic!(
                "connect to port 1 should not succeed in CI: fixture must have an SSH \
                 server bound there which would be a security red flag"
            ),
        }
    }

    /// Z.4.5 R1: when the config carries an `auth_password`, the
    /// connect path still propagates the typed transport error on an
    /// unreachable host. The branch must NOT panic, leak the password
    /// in the error string, or silently fall back to the pubkey path.
    #[tokio::test]
    async fn connect_with_password_on_unreachable_host_returns_typed_transport_error() {
        let cfg = SshTransportConfig {
            port: 1,
            auth_password: Some(SecretString::from(
                "should-never-appear-in-error".to_string(),
            )),
            ..dummy_config()
        };
        match RusshSessionTransport::connect(cfg).await {
            Err(err) => {
                let msg = format!("{err:?}");
                assert!(
                    !msg.contains("should-never-appear-in-error"),
                    "password leaked into error message: {msg}"
                );
            }
            Ok(_) => panic!("connect to port 1 should not succeed"),
        }
    }

    /// SSH agent: when `auth_agent` is set and the host is unreachable,
    /// connect must surface a typed transport error (no panic). The
    /// agent branch is selected only after the TCP/SSH transport is up,
    /// so on an unreachable host the failure is the connect error, not
    /// an agent error: either way the contract is "typed Err, no panic".
    #[tokio::test]
    async fn connect_with_agent_on_unreachable_host_returns_typed_transport_error() {
        let cfg = SshTransportConfig {
            port: 1,
            auth_agent: true,
            ..dummy_config()
        };
        match RusshSessionTransport::connect(cfg).await {
            Err(_) => {}
            Ok(_) => panic!("connect to port 1 should not succeed"),
        }
    }

    /// Z.4.5 R1: empty `SecretString` MUST be treated as "no password
    /// configured". The connect path then falls back to the pubkey
    /// branch instead of sending a zero-length password to the server.
    /// Pinned by checking `usable_password()` semantics directly so the
    /// invariant can be regression-tested without a live SSH endpoint.
    #[test]
    fn usable_password_treats_empty_secret_as_none() {
        let cfg_none = SshTransportConfig {
            auth_password: None,
            ..dummy_config()
        };
        assert!(cfg_none.usable_password().is_none());

        let cfg_empty = SshTransportConfig {
            auth_password: Some(SecretString::from(String::new())),
            ..dummy_config()
        };
        assert!(
            cfg_empty.usable_password().is_none(),
            "empty SecretString must be rejected by usable_password()"
        );

        let cfg_real = SshTransportConfig {
            auth_password: Some(SecretString::from("real".to_string())),
            ..dummy_config()
        };
        assert!(cfg_real.usable_password().is_some());
    }

    /// Z.4.5 R1: the `Debug` derive on [`SshTransportConfig`] must
    /// redact the password. `secrecy::SecretString` provides this for
    /// free, but pin the behaviour explicitly so a future refactor that
    /// swaps the wrapper type cannot regress the contract.
    #[test]
    fn password_does_not_leak_in_debug() {
        let cfg = SshTransportConfig {
            auth_password: Some(SecretString::from(
                "super-secret-ssh-test-password".to_string(),
            )),
            ..dummy_config()
        };
        let debug = format!("{cfg:?}");
        assert!(
            !debug.contains("super-secret-ssh-test-password"),
            "password leaked into Debug output: {debug}"
        );
        // Sanity: the field name must still be present so operators
        // can see at a glance that auth material is configured.
        assert!(debug.contains("auth_password"));
    }

    /// Z.4.5 R1: when the auth path errors out before the actual
    /// network round-trip (e.g. because the connection is rejected),
    /// callers still get a typed `transport` error, not a panic. This
    /// is the precondition for the Z.1.2 reconnect classifier to keep
    /// behaving sensibly when an `auth_password`-bearing profile drops
    /// mid-session.
    #[test]
    fn dummy_config_default_keeps_pubkey_branch() {
        // Regression: `dummy_config()` (and by extension every test
        // that uses `..dummy_config()`) must keep `auth_password = None`
        // so the historical pubkey-only behaviour is preserved.
        let cfg = dummy_config();
        assert!(cfg.auth_password.is_none());
        assert!(cfg.usable_password().is_none());
    }

    #[tokio::test]
    async fn share_session_clones_arc_state() {
        let original = RusshSessionTransport {
            handle: Arc::new(HandleSlot::new(None)),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            handshake_count: Arc::new(AtomicU32::new(0)),
            raw_open_count: Arc::new(AtomicU32::new(0)),
            config: dummy_config(),
        };
        let clone = original.share_session();
        original.handshake_count.fetch_add(1, Ordering::SeqCst);
        assert_eq!(clone.handshake_count(), 1);
        assert_eq!(original.handshake_count(), 1);
        clone.cancel_flag.store(true, Ordering::SeqCst);
        assert!(original.cancel_flag.load(Ordering::SeqCst));
    }

    #[test]
    fn endpoint_keys_the_dialect_by_host_port_and_user() {
        let mut config = dummy_config();
        config.port = 2222;
        config.username = "alice".into();
        let transport = RusshSessionTransport {
            handle: Arc::new(HandleSlot::new(None)),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            handshake_count: Arc::new(AtomicU32::new(0)),
            raw_open_count: Arc::new(AtomicU32::new(0)),
            config,
        };
        assert_eq!(
            transport.endpoint(),
            Some(("127.0.0.1".to_string(), 2222, "alice".to_string()))
        );
    }

    #[tokio::test]
    async fn close_is_idempotent_and_succeeds_on_empty_handle() {
        let transport = RusshSessionTransport {
            handle: Arc::new(HandleSlot::new(None)),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            handshake_count: Arc::new(AtomicU32::new(0)),
            raw_open_count: Arc::new(AtomicU32::new(0)),
            config: dummy_config(),
        };
        transport.close().await.expect("first close ok");
        transport.close().await.expect("second close ok");
    }

    #[tokio::test]
    async fn cancel_flips_flag_and_drops_handle() {
        let transport = RusshSessionTransport {
            handle: Arc::new(HandleSlot::new(None)),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            handshake_count: Arc::new(AtomicU32::new(0)),
            raw_open_count: Arc::new(AtomicU32::new(0)),
            config: dummy_config(),
        };
        assert!(!transport.cancel_flag.load(Ordering::SeqCst));
        transport.cancel().await;
        assert!(transport.cancel_flag.load(Ordering::SeqCst));
        transport.cancel().await;
    }

    /// Z.1.2 - reconnect refuses to fire when the cancel flag has
    /// already been raised. This keeps cancel + reconnect race-free:
    /// the user's cancel always wins, even if a transient drop fires
    /// concurrently with `cancel()`.
    #[tokio::test]
    async fn reconnect_refuses_when_cancelled() {
        let transport = RusshSessionTransport {
            handle: Arc::new(HandleSlot::new(None)),
            cancel_flag: Arc::new(AtomicBool::new(true)),
            handshake_count: Arc::new(AtomicU32::new(0)),
            raw_open_count: Arc::new(AtomicU32::new(0)),
            config: dummy_config(),
        };
        match transport.reconnect().await {
            Err(err) => {
                assert_eq!(
                    err.kind,
                    AerorsyncErrorKind::Cancelled,
                    "expected Cancelled, got {err:?}"
                );
            }
            Ok(_) => panic!("reconnect should not succeed when cancel flag is set"),
        }
        // Handshake counter must NOT have advanced: cancel short-circuit
        // happens before any network-touching step.
        assert_eq!(transport.handshake_count(), 0);
    }

    /// Z.1.2 - when reconnect cannot reach the server (port 1 is the
    /// canary used elsewhere), the inner handle is left empty and the
    /// handshake counter is NOT incremented. Callers can then surface
    /// the original transfer error rather than a misleading
    /// "reconnected ok" state.
    #[tokio::test]
    async fn reconnect_does_not_bump_counter_on_failure() {
        let transport = RusshSessionTransport {
            // Seed with a non-None placeholder so we can verify it gets
            // cleared even when the fresh connect() below fails. We
            // cannot construct a real russh `Handle` in unit tests, so
            // we leave it None; the assertions below verify that the
            // observable counter state (handshake_count) is what callers
            // rely on for the BatchStats path.
            handle: Arc::new(HandleSlot::new(None)),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            handshake_count: Arc::new(AtomicU32::new(7)),
            raw_open_count: Arc::new(AtomicU32::new(0)),
            config: dummy_config(),
        };
        let before = transport.handshake_count();
        match transport.reconnect().await {
            Err(_) => {}
            Ok(_) => {
                panic!("reconnect to port 1 should not succeed in CI: see connect_refuses_port_1")
            }
        }
        assert_eq!(
            transport.handshake_count(),
            before,
            "handshake_count must NOT advance when reconnect fails"
        );
    }

    /// Two distinct host keys, generated fresh so neither is a constant
    /// anyone could have tuned the code to.
    fn two_distinct_host_keys() -> (PublicKey, PublicKey) {
        let a = keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519)
            .expect("generate host key A");
        let b = keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519)
            .expect("generate host key B");
        let (a, b) = (a.public_key().clone(), b.public_key().clone());
        assert_ne!(
            RusshHandler::fingerprint_sha256_hex(&a),
            RusshHandler::fingerprint_sha256_hex(&b),
            "two freshly generated keys must not share a fingerprint"
        );
        (a, b)
    }

    /// The one that matters: a server presenting a key we did not pin is
    /// rejected. This is the module's strongest security claim, mandatory
    /// host-key pinning in the flow rather than delegated to `known_hosts`,
    /// and until 2026-07-29 nothing exercised it. What existed proved that
    /// a rejection, once it happens, is a hard error that never falls back
    /// to the classic wrapper. Nothing proved a wrong key produced one.
    ///
    /// Note what this asserts and what it deliberately does not: the
    /// property is that the comparison SEPARATES two keys, which holds
    /// regardless of whether `fingerprint_sha256_hex` computes the digest
    /// the way OpenSSH would. Pinning the expected value through the same
    /// helper would make a wrong digest self-consistent and invisible; the
    /// digest itself is pinned separately by `sha256_hex_of` in the libssh2
    /// leg, against known SHA-256 vectors.
    #[tokio::test]
    async fn pinned_host_key_rejects_a_different_server_key() {
        let (pinned, impostor) = two_distinct_host_keys();
        let expected = RusshHandler::fingerprint_sha256_hex(&pinned).expect("fingerprint");

        let mut h = RusshHandler::new(SshHostKeyPolicy::PinnedFingerprintSha256 {
            sha256_hex: expected,
        });

        assert!(
            h.check_server_key(&presented(&pinned))
                .await
                .expect("no transport error"),
            "the pinned key must be accepted"
        );
        assert!(
            !h.check_server_key(&presented(&impostor))
                .await
                .expect("a mismatch is a rejection, not a transport error"),
            "a server key we did not pin MUST be rejected: this is the man-in-the-middle case"
        );
    }

    /// Fingerprints are hex, and hex has two spellings. A pin captured from
    /// a tool that emits uppercase must not lock the user out of their own
    /// server, which is a self-inflicted outage rather than a security win.
    #[tokio::test]
    async fn pinned_host_key_comparison_ignores_hex_case() {
        let (pinned, _) = two_distinct_host_keys();
        let expected = RusshHandler::fingerprint_sha256_hex(&pinned).expect("fingerprint");

        let mut h = RusshHandler::new(SshHostKeyPolicy::PinnedFingerprintSha256 {
            sha256_hex: expected.to_ascii_uppercase(),
        });

        assert!(
            h.check_server_key(&presented(&pinned))
                .await
                .expect("no transport error"),
            "an uppercase pin must match the same key"
        );
    }

    /// `AcceptAny` is the documented bootstrap escape hatch, used when the
    /// fingerprint has not been captured yet. Pinned here so that what it
    /// does stays a deliberate decision: it accepts a key nobody vouched
    /// for, and a change that quietly made it stricter or looser should
    /// have to edit this test and say why.
    #[tokio::test]
    async fn accept_any_takes_a_key_nobody_pinned() {
        let (_, unknown) = two_distinct_host_keys();
        let mut h = RusshHandler::new(SshHostKeyPolicy::AcceptAny);
        assert!(
            h.check_server_key(&presented(&unknown))
                .await
                .expect("no transport error"),
            "AcceptAny is the bootstrap hatch and accepts an unvouched key by design"
        );
    }

    /// open_raw_channel without a connected handle returns the typed
    /// "handle closed" error. Pin: callers can detect missing
    /// connect() up front instead of crashing on libssh2 internals.
    #[tokio::test]
    async fn open_raw_channel_without_handle_returns_typed_error() {
        let transport = RusshSessionTransport {
            handle: Arc::new(HandleSlot::new(None)),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            handshake_count: Arc::new(AtomicU32::new(0)),
            raw_open_count: Arc::new(AtomicU32::new(0)),
            config: dummy_config(),
        };
        match transport
            .open_raw_channel(dummy_config().probe_request)
            .await
        {
            Err(_) => {}
            Ok(_) => panic!("open_raw_channel should fail when handle is None"),
        }
    }

    /// Same for exec.
    #[tokio::test]
    async fn exec_without_handle_returns_typed_error() {
        let transport = RusshSessionTransport {
            handle: Arc::new(HandleSlot::new(None)),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            handshake_count: Arc::new(AtomicU32::new(0)),
            raw_open_count: Arc::new(AtomicU32::new(0)),
            config: dummy_config(),
        };
        match transport.exec(dummy_config().probe_request).await {
            Err(_) => {}
            Ok(_) => panic!("exec should fail when handle is None"),
        }
    }

    /// Lets the account in through `none` or refuses it, as OpenWrt's
    /// Dropbear does for a root with no password set or with one, accepts
    /// `password` when one is set, and counts the attempts of both methods.
    /// Every other method is refused.
    struct NoneServer {
        accept_none: bool,
        password: Option<&'static str>,
        nones: Arc<AtomicU32>,
        passwords: Arc<AtomicU32>,
    }

    impl russh::server::Handler for NoneServer {
        type Error = russh::Error;

        async fn auth_none(&mut self, _user: &str) -> Result<russh::server::Auth, Self::Error> {
            self.nones.fetch_add(1, Ordering::SeqCst);
            Ok(if self.accept_none {
                russh::server::Auth::Accept
            } else {
                russh::server::Auth::reject()
            })
        }

        async fn auth_password(
            &mut self,
            _user: &str,
            password: &str,
        ) -> Result<russh::server::Auth, Self::Error> {
            self.passwords.fetch_add(1, Ordering::SeqCst);
            Ok(if self.password == Some(password) {
                russh::server::Auth::Accept
            } else {
                russh::server::Auth::reject()
            })
        }
    }

    /// Start a [`NoneServer`] on loopback; returns its port and the `none`
    /// and password attempt counters.
    async fn start_none_server(
        accept_none: bool,
        password: Option<&'static str>,
    ) -> (u16, Arc<AtomicU32>, Arc<AtomicU32>) {
        start_none_server_with_host_key(accept_none, password, russh::keys::Algorithm::Ed25519)
            .await
    }

    /// [`start_none_server`] with a host key of the given algorithm, the only
    /// one the server holds.
    async fn start_none_server_with_host_key(
        accept_none: bool,
        password: Option<&'static str>,
        host_key: russh::keys::Algorithm,
    ) -> (u16, Arc<AtomicU32>, Arc<AtomicU32>) {
        let key = russh::keys::PrivateKey::random(&mut rand_010::rng(), host_key.clone())
            .expect("host key");
        start_none_server_with_keys(accept_none, password, vec![key], vec![host_key]).await
    }

    /// [`start_none_server`] holding `keys` and offering exactly the host-key
    /// algorithms `offered`, in that order.
    async fn start_none_server_with_keys(
        accept_none: bool,
        password: Option<&'static str>,
        keys: Vec<russh::keys::PrivateKey>,
        offered: Vec<russh::keys::Algorithm>,
    ) -> (u16, Arc<AtomicU32>, Arc<AtomicU32>) {
        let nones = Arc::new(AtomicU32::new(0));
        let passwords = Arc::new(AtomicU32::new(0));
        let config = Arc::new({
            let mut config = russh::server::Config::default();
            config.auth_rejection_time_initial = Some(Duration::ZERO);
            config.keys = keys;
            config.preferred = Preferred {
                key: Cow::Owned(offered),
                ..Preferred::default()
            };
            config
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (none_counter, password_counter) = (nones.clone(), passwords.clone());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let handler = NoneServer {
                    accept_none,
                    password,
                    nones: none_counter.clone(),
                    passwords: password_counter.clone(),
                };
                let cfg = config.clone();
                tokio::spawn(async move {
                    let _ = russh::server::run_stream(cfg, stream, handler).await;
                });
            }
        });
        (port, nones, passwords)
    }

    /// What a [`RecordingServer`] received on its channel: the bytes in order
    /// and the size of every data packet that carried them.
    #[derive(Default)]
    struct ReceivedData {
        bytes: Vec<u8>,
        packets: Vec<usize>,
        eof: bool,
    }

    /// Accepts any login and any command, and records the data it is sent.
    struct RecordingServer(Arc<std::sync::Mutex<ReceivedData>>);

    impl russh::server::Handler for RecordingServer {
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

        async fn exec_request(
            &mut self,
            channel: russh::ChannelId,
            _command: &[u8],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            session.channel_success(channel)
        }

        async fn data(
            &mut self,
            _channel: russh::ChannelId,
            data: &[u8],
            _session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            let mut received = self.0.lock().unwrap();
            received.bytes.extend_from_slice(data);
            received.packets.push(data.len());
            Ok(())
        }

        async fn channel_eof(
            &mut self,
            _channel: russh::ChannelId,
            _session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            self.0.lock().unwrap().eof = true;
            Ok(())
        }
    }

    /// Write `writes` one after the other to a server that announces this
    /// window and packet size, and return what it received.
    async fn write_to_recording_server(
        window_size: u32,
        maximum_packet_size: u32,
        writes: &[&[u8]],
    ) -> ReceivedData {
        let received = Arc::new(std::sync::Mutex::new(ReceivedData::default()));
        let key =
            russh::keys::PrivateKey::random(&mut rand_010::rng(), russh::keys::Algorithm::Ed25519)
                .expect("host key");
        let config = Arc::new({
            let mut config = russh::server::Config::default();
            config.auth_rejection_time_initial = Some(Duration::ZERO);
            config.keys = vec![key];
            config.window_size = window_size;
            config.maximum_packet_size = maximum_packet_size;
            config
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handler = RecordingServer(received.clone());
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let session = russh::server::run_stream(config, stream, handler).await;
            let _ = session.expect("ssh session").await;
        });

        let transport = RusshSessionTransport::connect(SshTransportConfig {
            port,
            ..dummy_config()
        })
        .await
        .expect("login");
        let mut stream = transport
            .open_raw_stream(dummy_config().probe_request)
            .await
            .expect("open the raw stream");
        for bytes in writes {
            stream.write_bytes(bytes).await.expect("write");
        }
        stream.shutdown().await.expect("shutdown");
        tokio::time::timeout(Duration::from_secs(20), async {
            while !received.lock().unwrap().eof {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the server sees the end of the stream");
        let mut received = received.lock().unwrap();
        std::mem::take(&mut *received)
    }

    /// An upload fills the packets the server agreed to receive. Sent in 8 KiB
    /// packets, the same bytes cost four times the messages, and OpenSSH was
    /// seen returning window credit late enough to stall the sender: a first
    /// upload of 50 MiB took 770 ms against 421 (2026-12-22, loopback).
    #[tokio::test]
    async fn an_upload_fills_the_packets_the_server_accepts() {
        let bytes: Vec<u8> = (0..1_000_003u32).map(|i| (i * 31 % 251) as u8).collect();
        let received = write_to_recording_server(2_097_152, 32_768, &[&bytes]).await;
        assert_eq!(received.bytes, bytes);
        assert_eq!(received.packets.iter().max(), Some(&32_768));
        assert!(
            received.packets.len() <= bytes.len().div_ceil(32_768) + 4,
            "{} packets for {} bytes",
            received.packets.len(),
            bytes.len()
        );
    }

    /// Bytes arrive whole and in order when the window is smaller than one
    /// write and has to be refilled many times, when the server takes small
    /// packets, and when a write is empty or a few bytes long.
    #[tokio::test]
    async fn an_upload_survives_a_small_window_and_small_packets() {
        let bytes: Vec<u8> = (0..700_001u32).map(|i| (i * 17 % 253) as u8).collect();
        let writes: [&[u8]; 4] = [&bytes[..5], &[], &bytes[5..600_000], &bytes[600_000..]];
        for (window, packet) in [(20_000, 32_768), (2_097_152, 1_000), (50_000, 7_001)] {
            let received = write_to_recording_server(window, packet, &writes).await;
            assert_eq!(received.bytes, bytes, "window {window}, packet {packet}");
            assert!(received.packets.iter().all(|n| *n <= packet as usize));
        }
    }

    /// How a [`StuckServer`] leaves its client waiting.
    #[derive(Clone, Copy, PartialEq)]
    enum Stuck {
        /// Never answers the request for a channel.
        AtOpen,
        /// Never answers the request for a command.
        AtExec,
        /// Takes the first data and never grants more room.
        AtData,
        /// Ends the connection on the first data, with the client waiting for
        /// more room.
        Gone,
    }

    /// Accepts any login and any command, then stops where [`Stuck`] says.
    struct StuckServer(Stuck);

    impl russh::server::Handler for StuckServer {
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
            if self.0 == Stuck::AtOpen {
                std::future::pending::<()>().await;
            }
            reply.accept().await;
            Ok(())
        }

        async fn exec_request(
            &mut self,
            channel: russh::ChannelId,
            _command: &[u8],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            if self.0 == Stuck::AtExec {
                return Ok(());
            }
            session.channel_success(channel)
        }

        async fn data(
            &mut self,
            _channel: russh::ChannelId,
            _data: &[u8],
            _session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            if self.0 == Stuck::Gone {
                return Err(russh::Error::Disconnect);
            }
            std::future::pending().await
        }
    }

    async fn connect_to_stuck_server(stuck: Stuck) -> RusshSessionTransport {
        let key =
            russh::keys::PrivateKey::random(&mut rand_010::rng(), russh::keys::Algorithm::Ed25519)
                .expect("host key");
        let config = Arc::new({
            let mut config = russh::server::Config::default();
            config.auth_rejection_time_initial = Some(Duration::ZERO);
            config.keys = vec![key];
            config.window_size = 20_000;
            config
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let session = russh::server::run_stream(config, stream, StuckServer(stuck)).await;
            let _ = session.expect("ssh session").await;
        });
        RusshSessionTransport::connect(SshTransportConfig {
            port,
            ..dummy_config()
        })
        .await
        .expect("login")
    }

    /// Run `op` against a server that never lets it finish, cancel through
    /// the handle a driver holds, and return the error it ends with.
    async fn cancel_while_waiting<T>(
        cancel: CancelHandle,
        op: impl std::future::Future<Output = Result<T, AerorsyncError>>,
    ) -> AerorsyncError {
        tokio::pin!(op);
        tokio::select! {
            _ = &mut op => panic!("the server lets nothing finish"),
            _ = tokio::time::sleep(Duration::from_millis(300)) => {}
        }
        cancel.cancel();
        match tokio::time::timeout(Duration::from_secs(5), op).await {
            Ok(Err(e)) => e,
            Ok(Ok(_)) => panic!("the cancelled wait reported success"),
            Err(_) => panic!("the cancel did not end the wait"),
        }
    }

    /// The four waits a cancel has to end. Each used to look at the flag only
    /// before it started to wait.
    #[tokio::test]
    async fn a_cancel_ends_a_write_that_waits_for_room() {
        let transport = connect_to_stuck_server(Stuck::AtData).await;
        let request = dummy_config().probe_request;
        let mut stream = transport.open_raw_stream(request).await.expect("open");
        let bytes = vec![7u8; 100_000];
        let e = cancel_while_waiting(transport.cancel_handle(), stream.write_bytes(&bytes)).await;
        assert_eq!(e.kind, AerorsyncErrorKind::Cancelled, "{e}");
    }

    #[tokio::test]
    async fn a_cancel_ends_a_read_that_waits_for_data() {
        let transport = connect_to_stuck_server(Stuck::AtData).await;
        let request = dummy_config().probe_request;
        let mut stream = transport.open_raw_stream(request).await.expect("open");
        let e = cancel_while_waiting(transport.cancel_handle(), stream.read_bytes(100)).await;
        assert_eq!(e.kind, AerorsyncErrorKind::Cancelled, "{e}");
    }

    #[tokio::test]
    async fn a_cancel_ends_a_command_that_never_answers() {
        let transport = connect_to_stuck_server(Stuck::AtData).await;
        let command = transport.exec(dummy_config().probe_request);
        let e = cancel_while_waiting(transport.cancel_handle(), command).await;
        assert_eq!(e.kind, AerorsyncErrorKind::Cancelled, "{e}");
    }

    #[tokio::test]
    async fn a_cancel_ends_an_open_that_never_answers() {
        let transport = connect_to_stuck_server(Stuck::AtOpen).await;
        let open = transport.open_raw_stream(dummy_config().probe_request);
        let e = cancel_while_waiting(transport.cancel_handle(), open).await;
        assert_eq!(e.kind, AerorsyncErrorKind::Cancelled, "{e}");
    }

    /// The wait for the answer to an exec request has a limit of its own. A
    /// cancel ends it before that, in both readers, and is not a silence of
    /// the server.
    #[tokio::test]
    async fn a_cancel_ends_the_wait_for_the_exec_answer() {
        let transport = connect_to_stuck_server(Stuck::AtExec).await;
        let command = transport.exec(dummy_config().probe_request);
        let e = cancel_while_waiting(transport.cancel_handle(), command).await;
        assert_eq!(e.kind, AerorsyncErrorKind::Cancelled, "{e}");
        assert_eq!(transport.handle.silence().last, None);

        let transport = connect_to_stuck_server(Stuck::AtExec).await;
        let request = dummy_config().probe_request;
        let mut stream = transport.open_raw_stream(request).await.expect("open");
        let e = cancel_while_waiting(transport.cancel_handle(), stream.read_bytes(100)).await;
        assert_eq!(e.kind, AerorsyncErrorKind::Cancelled, "{e}");
        assert_eq!(transport.handle.silence().last, None);
    }

    /// A connection that ends while a write waits for room ends the write:
    /// russh wakes that wait only when the server grants room.
    #[tokio::test]
    async fn a_lost_connection_ends_a_write_that_waits_for_room() {
        let transport = connect_to_stuck_server(Stuck::Gone).await;
        let mut stream = transport
            .open_raw_stream(dummy_config().probe_request)
            .await
            .expect("open");
        let bytes = vec![7u8; 100_000];
        let e = tokio::time::timeout(Duration::from_secs(5), stream.write_bytes(&bytes))
            .await
            .expect("the write ends with the connection")
            .expect_err("the bytes did not arrive");
        assert_eq!(e.kind, AerorsyncErrorKind::TransportFailure, "{e}");
    }

    /// The delta login sends small packets at once, as the SFTP session does:
    /// negotiation is a run of short exchanges, and Nagle's algorithm holds
    /// each one back until the previous packet is acknowledged.
    #[test]
    fn the_delta_login_turns_nagle_off_and_widens_the_window() {
        let config = delta_ssh_client_config(1_000, aerorsync_preferred());
        assert!(config.nodelay);
        assert_eq!(config.window_size, DELTA_SSH_CHANNEL_WINDOW);
        assert_eq!(config.inactivity_timeout, Some(Duration::from_secs(60)));
    }

    /// A server whose only host key is a post-quantum hybrid (russh 0.66)
    /// is reached by the delta leg too: the SFTP session accepts it through
    /// the shared policy, so the delta login must not fail on host-key
    /// negotiation.
    #[tokio::test]
    async fn a_server_with_only_an_ml_dsa_hybrid_host_key_is_reached() {
        for algorithm in [
            russh::keys::Algorithm::MlDsa44Ed25519,
            russh::keys::Algorithm::MlDsa87P384,
        ] {
            let (port, _, passwords) =
                start_none_server_with_host_key(false, Some("testpass"), algorithm.clone()).await;
            RusshSessionTransport::connect(SshTransportConfig {
                port,
                auth_password: Some(SecretString::from("testpass".to_string())),
                ..dummy_config()
            })
            .await
            .unwrap_or_else(|e| panic!("{} host key: {e}", algorithm.as_str()));
            assert_eq!(
                passwords.load(Ordering::SeqCst),
                1,
                "{}",
                algorithm.as_str()
            );
        }
    }

    /// Records the fingerprint of the host key a server presents, the way the
    /// SFTP session records the key the delta login will pin.
    struct SessionPinRecorder(Arc<std::sync::Mutex<Option<String>>>);

    impl Handler for SessionPinRecorder {
        type Error = russh::Error;

        async fn check_server_key(
            &mut self,
            server_public_key: &PublicKeyOrCertificate,
        ) -> Result<bool, Self::Error> {
            if let PublicKeyOrCertificate::PublicKey { key, .. } = server_public_key {
                *self.0.lock().unwrap() = RusshHandler::fingerprint_sha256_hex(key);
            }
            Ok(true)
        }
    }

    /// The host key fingerprint a login with the shared SFTP policy accepts
    /// on this server: what the SFTP session pins for the delta login.
    async fn session_pin(port: u16) -> String {
        let slot = Arc::new(std::sync::Mutex::new(None));
        let config = Arc::new({
            let mut config = Config::default();
            config.preferred = crate::ssh_client_config::preferred();
            config
        });
        let handle = client::connect(
            config,
            format!("127.0.0.1:{port}"),
            SessionPinRecorder(slot.clone()),
        )
        .await
        .expect("the shared policy reaches the server");
        drop(handle);
        let pin = slot.lock().unwrap().clone();
        pin.expect("host key fingerprint recorded")
    }

    /// A server offering legacy `ssh-rsa` and an ML-DSA hybrid host key: the
    /// SFTP session and the delta login pick the same key, so the delta login
    /// passes the pin instead of failing it (a host-key rejection is a hard
    /// error with no classic fallback). With `ssh-rsa` ahead of the hybrids
    /// in the shared policy, the session pinned the RSA key and the delta
    /// login, which never offers `ssh-rsa`, negotiated ML-DSA and was refused.
    #[tokio::test]
    async fn the_delta_login_negotiates_the_host_key_the_session_pinned() {
        use russh::keys::{Algorithm as A, PrivateKey};
        let rng = &mut rand_010::rng();
        let rsa = PrivateKey::random(rng, A::Rsa { hash: None }).expect("rsa key");
        let mldsa = PrivateKey::random(rng, A::MlDsa44Ed25519).expect("ml-dsa key");
        let mldsa_fingerprint =
            RusshHandler::fingerprint_sha256_hex(mldsa.public_key()).expect("fingerprint");
        let (port, _, passwords) = start_none_server_with_keys(
            false,
            Some("testpass"),
            vec![rsa, mldsa],
            vec![A::Rsa { hash: None }, A::MlDsa44Ed25519],
        )
        .await;
        let pin = session_pin(port).await;
        assert_eq!(
            pin, mldsa_fingerprint,
            "the session takes the hybrid, not ssh-rsa"
        );
        RusshSessionTransport::connect(SshTransportConfig {
            port,
            host_key_policy: SshHostKeyPolicy::PinnedFingerprintSha256 { sha256_hex: pin },
            auth_password: Some(SecretString::from("testpass".to_string())),
            ..dummy_config()
        })
        .await
        .expect("the delta login passes the session's pin");
        assert_eq!(passwords.load(Ordering::SeqCst), 1);
    }

    /// A server whose only host-key algorithm is legacy `ssh-rsa`: the
    /// session pins its RSA key, the delta login offers no common algorithm,
    /// and that is a transport failure (the sync takes the classic path), not
    /// a host-key rejection (which would fail the file).
    #[tokio::test]
    async fn an_ssh_rsa_only_server_leaves_the_delta_login_a_transport_failure() {
        use crate::aerorsync::types::AerorsyncErrorKind as K;
        use russh::keys::{Algorithm as A, PrivateKey};
        let rsa = PrivateKey::random(&mut rand_010::rng(), A::Rsa { hash: None }).expect("rsa key");
        let (port, nones, passwords) = start_none_server_with_keys(
            true,
            Some("testpass"),
            vec![rsa],
            vec![A::Rsa { hash: None }],
        )
        .await;
        let pin = session_pin(port).await;
        let error = match RusshSessionTransport::connect(SshTransportConfig {
            port,
            host_key_policy: SshHostKeyPolicy::PinnedFingerprintSha256 { sha256_hex: pin },
            auth_password: Some(SecretString::from("testpass".to_string())),
            ..dummy_config()
        })
        .await
        {
            Ok(_) => panic!("the delta leg offered ssh-rsa"),
            Err(error) => error,
        };
        assert_eq!(error.kind, K::TransportFailure, "{error}");
        assert_eq!(nones.load(Ordering::SeqCst), 0);
        assert_eq!(passwords.load(Ordering::SeqCst), 0);
    }

    /// A real handshake against a server whose host key is not the pinned
    /// one: the connect is a host key rejection by kind, which the probe
    /// renders as a hard refusal (the sync stops; see
    /// `probe_error_to_rsync`), not as "delta not available" (the sync
    /// would go on over the first connection). No credential is sent to
    /// that server.
    #[tokio::test]
    async fn a_host_key_other_than_the_pinned_one_is_a_host_key_rejection() {
        use crate::aerorsync::types::AerorsyncErrorKind as K;
        let (port, nones, passwords) = start_none_server(true, Some("testpass")).await;
        let pinned = SshHostKeyPolicy::PinnedFingerprintSha256 {
            sha256_hex: "00".repeat(32),
        };
        let error = match RusshSessionTransport::connect(SshTransportConfig {
            port,
            host_key_policy: pinned,
            auth_password: Some(SecretString::from("testpass".to_string())),
            ..dummy_config()
        })
        .await
        {
            Ok(_) => panic!("a server with another host key was accepted"),
            Err(error) => error,
        };
        assert_eq!(error.kind, K::HostKeyRejected, "{error}");
        assert_eq!(nones.load(Ordering::SeqCst), 0, "no login was attempted");
        assert_eq!(passwords.load(Ordering::SeqCst), 0, "no password was sent");
        // Control: the same server with no pin is reached.
        RusshSessionTransport::connect(SshTransportConfig {
            port,
            ..dummy_config()
        })
        .await
        .expect("the unpinned control connects");
    }

    /// Any other connect failure stays a transport error: the remote is
    /// only unavailable for delta.
    #[test]
    fn a_connect_failure_that_is_not_a_host_key_refusal_stays_a_transport_error() {
        use crate::aerorsync::types::AerorsyncErrorKind as K;
        let error = connect_error("h:22", russh::Error::Disconnect);
        assert_eq!(error.kind, K::TransportFailure, "{error}");
    }

    #[tokio::test]
    async fn connect_gets_in_through_none_with_no_credential() {
        // `dummy_config()` has no password and a key path that cannot load
        // (`/dev/null`): without `none` this connect failed at the key.
        let (port, nones, passwords) = start_none_server(true, None).await;
        let transport = RusshSessionTransport::connect(SshTransportConfig {
            port,
            ..dummy_config()
        })
        .await
        .expect("in through none");
        assert_eq!(transport.handshake_count(), 1);
        assert_eq!(nones.load(Ordering::SeqCst), 1);
        assert_eq!(passwords.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn connect_sends_the_password_when_none_is_refused() {
        let (port, nones, passwords) = start_none_server(false, Some("testpass")).await;
        let transport = RusshSessionTransport::connect(SshTransportConfig {
            port,
            auth_password: Some(SecretString::from("testpass".to_string())),
            ..dummy_config()
        })
        .await
        .expect("in through the password after a refused none");
        assert_eq!(transport.handshake_count(), 1);
        assert_eq!(nones.load(Ordering::SeqCst), 1);
        // The way in was the password, not some path that skipped it.
        assert_eq!(passwords.load(Ordering::SeqCst), 1);
    }

    /// A password session's delta login on a server that now accepts
    /// `none`: it never sends `none`, and gets in with the password.
    #[tokio::test]
    async fn a_password_pin_never_sends_none_even_where_none_would_get_in() {
        let (port, nones, passwords) = start_none_server(true, Some("testpass")).await;
        let pinned = SshTransportConfig {
            port,
            auth_password: Some(SecretString::from("testpass".to_string())),
            pinned_password: true,
            ..dummy_config()
        };
        for _login in 0..2 {
            // The same config serves every later login (probe, transfer,
            // reconnect): each one repeats the password.
            RusshSessionTransport::connect(pinned.clone())
                .await
                .expect("in through the password");
        }
        assert_eq!(nones.load(Ordering::SeqCst), 0);
        assert_eq!(passwords.load(Ordering::SeqCst), 2);
    }

    /// A password pin with nothing to repeat it, or with another credential
    /// beside it: a typed hard rejection before the socket opens, never a
    /// login by another method.
    #[tokio::test]
    async fn a_password_pin_without_its_password_is_refused_before_any_attempt() {
        let (port, nones, passwords) = start_none_server(true, Some("testpass")).await;
        for config in [
            SshTransportConfig {
                port,
                pinned_password: true,
                ..dummy_config()
            },
            SshTransportConfig {
                port,
                auth_password: Some(SecretString::from(String::new())),
                pinned_password: true,
                ..dummy_config()
            },
            SshTransportConfig {
                port,
                auth_password: Some(SecretString::from("testpass".to_string())),
                auth_agent: true,
                pinned_password: true,
                ..dummy_config()
            },
        ] {
            let err = RusshSessionTransport::connect(config)
                .await
                .err()
                .expect("refused");
            assert_eq!(
                err.kind,
                crate::aerorsync::types::AerorsyncErrorKind::PinnedPasswordMismatch
            );
            assert_eq!(
                crate::aerorsync::fallback_policy::classify_fallback(&err, false),
                crate::aerorsync::fallback_policy::FallbackVerdict::HardError
            );
        }
        assert_eq!(nones.load(Ordering::SeqCst), 0);
        assert_eq!(passwords.load(Ordering::SeqCst), 0);
        // The key-file leg refuses it too, and the pin routes away from it.
        let libssh2 = SshTransportConfig {
            pinned_password: true,
            ..dummy_config()
        };
        assert!(libssh2.prefers_russh_leg());
    }

    #[tokio::test]
    async fn connect_goes_on_to_the_key_when_none_is_refused_and_no_password_is_set() {
        let (port, nones, passwords) = start_none_server(false, None).await;
        let err = RusshSessionTransport::connect(SshTransportConfig {
            port,
            ..dummy_config()
        })
        .await
        .err()
        .expect("a refused none and a key that cannot load leave no way in");
        assert!(err.to_string().contains("load private key"), "{err}");
        assert_eq!(nones.load(Ordering::SeqCst), 1);
        assert_eq!(passwords.load(Ordering::SeqCst), 0);
    }

    /// What reached a [`KeyServer`]: how many `none` and password requests,
    /// and the SHA-256 fingerprint of every public key offered, whether or
    /// not a signature followed.
    #[derive(Default)]
    struct KeyServerLog {
        nones: AtomicU32,
        passwords: AtomicU32,
        offered: std::sync::Mutex<Vec<String>>,
    }

    /// Accepts `none` (so a client that sent it would get in and be seen)
    /// and exactly one public key.
    struct KeyServer {
        accepted: keys::PublicKey,
        log: Arc<KeyServerLog>,
    }

    impl russh::server::Handler for KeyServer {
        type Error = russh::Error;

        async fn auth_none(&mut self, _user: &str) -> Result<russh::server::Auth, Self::Error> {
            self.log.nones.fetch_add(1, Ordering::SeqCst);
            Ok(russh::server::Auth::Accept)
        }

        async fn auth_password(
            &mut self,
            _user: &str,
            _password: &str,
        ) -> Result<russh::server::Auth, Self::Error> {
            self.log.passwords.fetch_add(1, Ordering::SeqCst);
            Ok(russh::server::Auth::reject())
        }

        async fn auth_publickey_offered(
            &mut self,
            _user: &str,
            offer: russh::server::PublicKeyOffer<'_>,
        ) -> Result<russh::server::Auth, Self::Error> {
            self.log
                .offered
                .lock()
                .unwrap()
                .push(offer.public_key.fingerprint(HashAlg::Sha256).to_string());
            Ok(if offer.public_key.key_data() == self.accepted.key_data() {
                russh::server::Auth::Accept
            } else {
                russh::server::Auth::reject()
            })
        }

        async fn auth_publickey(
            &mut self,
            _user: &str,
            key: russh::server::VerifiedPublicKey<'_>,
        ) -> Result<russh::server::Auth, Self::Error> {
            Ok(if key.public_key.key_data() == self.accepted.key_data() {
                russh::server::Auth::Accept
            } else {
                russh::server::Auth::reject()
            })
        }
    }

    async fn start_key_server(accepted: keys::PublicKey) -> (u16, Arc<KeyServerLog>) {
        let log = Arc::new(KeyServerLog::default());
        let host_key = keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519)
            .expect("ed25519 key");
        let config = Arc::new({
            let mut config = russh::server::Config::default();
            config.auth_rejection_time_initial = Some(Duration::ZERO);
            config.auth_rejection_time = Duration::ZERO;
            config.keys = vec![host_key];
            config
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_log = log.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let handler = KeyServer {
                    accepted: accepted.clone(),
                    log: server_log.clone(),
                };
                let cfg = config.clone();
                tokio::spawn(async move {
                    let _ = russh::server::run_stream(cfg, stream, handler).await;
                });
            }
        });
        (port, log)
    }

    fn write_key_file(path: &std::path::Path, key: &keys::PrivateKey) {
        std::fs::write(
            path,
            key.to_openssh(keys::ssh_key::LineEnding::LF)
                .expect("openssh key")
                .as_bytes(),
        )
        .unwrap();
    }

    /// The session logged in with one key; afterwards the file at the
    /// configured path is replaced by another valid key that the server
    /// would also refuse. A transport built with the session key pinned
    /// offers the session key only: the replacement never reaches the
    /// server, and neither does `none` or a password.
    #[tokio::test]
    async fn pinned_key_is_the_only_identity_offered_after_the_key_file_is_replaced() {
        let session_key = keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519)
            .expect("ed25519 key");
        let replacement = keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519)
            .expect("ed25519 key");
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("id_ed25519");
        write_key_file(&key_path, &session_key);

        let (port, log) = start_key_server(session_key.public_key().clone()).await;
        let pinned = crate::aerorsync::ssh_transport::PinnedPrivateKey::new(
            Arc::new(session_key.clone()),
            crate::aerorsync::ssh_transport::PinnedPrivateKey::fingerprint_of(&session_key),
        );
        let session_fingerprint = pinned.public_fingerprint();
        let replacement_fingerprint = replacement
            .public_key()
            .fingerprint(HashAlg::Sha256)
            .to_string();
        assert_ne!(session_fingerprint, replacement_fingerprint);

        write_key_file(&key_path, &replacement);

        let transport = RusshSessionTransport::connect(SshTransportConfig {
            port,
            private_key_path: key_path.clone(),
            pinned_private_key: Some(pinned),
            ..dummy_config()
        })
        .await
        .expect("in with the session key");
        assert_eq!(transport.handshake_count(), 1);
        let offered = log.offered.lock().unwrap().clone();
        assert!(!offered.is_empty());
        assert!(
            offered.iter().all(|f| *f == session_fingerprint),
            "only the session key may be offered, got {offered:?}"
        );
        assert_eq!(log.nones.load(Ordering::SeqCst), 0);
        assert_eq!(log.passwords.load(Ordering::SeqCst), 0);

        // Control: the same server and config without the pin sends `none`,
        // which this server accepts. The pinned connect above did not.
        let unpinned = RusshSessionTransport::connect(SshTransportConfig {
            port,
            private_key_path: key_path,
            ..dummy_config()
        })
        .await
        .expect("the unpinned transport takes the server's none");
        assert_eq!(unpinned.handshake_count(), 1);
        assert_eq!(log.nones.load(Ordering::SeqCst), 1);
    }

    /// A pinned key the server does not accept is a refusal. The transport
    /// does not go on to `none`, a password, or the key file, although the
    /// file holds the key the server would accept.
    #[tokio::test]
    async fn pinned_key_refused_by_the_server_tries_nothing_else() {
        let session_key = keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519)
            .expect("ed25519 key");
        let on_disk = keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519)
            .expect("ed25519 key");
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("id_ed25519");
        write_key_file(&key_path, &on_disk);

        let (port, log) = start_key_server(on_disk.public_key().clone()).await;
        let login = crate::aerorsync::ssh_transport::PinnedPrivateKey::fingerprint_of(&session_key);
        let pinned =
            crate::aerorsync::ssh_transport::PinnedPrivateKey::new(Arc::new(session_key), login);
        let session_fingerprint = pinned.public_fingerprint();
        let err = RusshSessionTransport::connect(SshTransportConfig {
            port,
            private_key_path: key_path,
            auth_password: Some(SecretString::from("unused".to_string())),
            pinned_private_key: Some(pinned),
            ..dummy_config()
        })
        .await
        .err()
        .expect("the server refuses the pinned key");
        // X1: by the server's answer, a refusal of the session's own login,
        // which stops the sync (never a fallback to classic SFTP).
        assert_eq!(
            err.kind,
            crate::aerorsync::types::AerorsyncErrorKind::PinnedLoginRefused,
            "{err}"
        );
        assert_eq!(
            crate::aerorsync::fallback_policy::classify_fallback(&err, false),
            crate::aerorsync::fallback_policy::FallbackVerdict::HardError
        );
        let offered = log.offered.lock().unwrap().clone();
        assert_eq!(offered, vec![session_fingerprint]);
        assert_eq!(log.nones.load(Ordering::SeqCst), 0);
        assert_eq!(log.passwords.load(Ordering::SeqCst), 0);
    }

    /// The key handed over is not the one the session logged in with: its
    /// fingerprint differs from the one recorded at login. The transport
    /// refuses with a typed `PinnedKeyMismatch` before it offers anything,
    /// although the server would accept the handed-over key.
    #[tokio::test]
    async fn pinned_key_that_is_not_the_login_key_is_refused_before_any_offer() {
        let login_key = keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519)
            .expect("ed25519 key");
        let other = keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519)
            .expect("ed25519 key");
        let (port, log) = start_key_server(other.public_key().clone()).await;
        let login = crate::aerorsync::ssh_transport::PinnedPrivateKey::fingerprint_of(&login_key);
        let pinned = crate::aerorsync::ssh_transport::PinnedPrivateKey::new(Arc::new(other), login);
        let err = RusshSessionTransport::connect(SshTransportConfig {
            port,
            auth_password: Some(SecretString::from("unused".to_string())),
            pinned_private_key: Some(pinned),
            ..dummy_config()
        })
        .await
        .err()
        .expect("a key that is not the login key is refused");
        assert_eq!(
            err.kind,
            crate::aerorsync::types::AerorsyncErrorKind::PinnedKeyMismatch
        );
        assert!(log.offered.lock().unwrap().is_empty());
        assert_eq!(log.nones.load(Ordering::SeqCst), 0);
        assert_eq!(log.passwords.load(Ordering::SeqCst), 0);
        assert_eq!(
            crate::aerorsync::fallback_policy::classify_fallback(&err, false),
            crate::aerorsync::fallback_policy::FallbackVerdict::HardError
        );
    }

    /// A server that lets the login in and runs no command: it refuses every
    /// exec request and then says nothing more, the channel left open. What an
    /// SFTP-only service does. The first `mute` requests get no answer at all,
    /// and with `recovers` the ones after them run and print `ok`.
    #[derive(Clone, Default)]
    struct RunsNoCommand {
        mute: u32,
        recovers: bool,
        /// With `recovers`: refuses the commands that contain this.
        refuses: Option<&'static str>,
        /// Never makes room for input, as a server does until a command runs.
        no_room: bool,
        /// How many lines a command that runs writes to stderr.
        complaints: usize,
        /// What it writes to stderr after its output.
        last_words: &'static str,
        /// How many small chunks a command that runs writes to stdout.
        stdout_burst: usize,
        /// A command that runs writes to stderr all the time, and never ends.
        mutters: bool,
        /// How a command that runs ends.
        ends: Ends,
        execs: Arc<AtomicU32>,
        closed: Arc<AtomicU32>,
    }

    impl russh::server::Handler for RunsNoCommand {
        type Error = russh::Error;

        async fn auth_password(
            &mut self,
            _user: &str,
            _password: &str,
        ) -> Result<russh::server::Auth, Self::Error> {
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

        async fn exec_request(
            &mut self,
            channel: russh::ChannelId,
            data: &[u8],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            if self.execs.fetch_add(1, Ordering::SeqCst) < self.mute {
                return Ok(());
            }
            let command = String::from_utf8_lossy(data);
            if !self.recovers || self.refuses.is_some_and(|part| command.contains(part)) {
                return session.channel_failure(channel);
            }
            session.channel_success(channel)?;
            if self.mutters {
                let handle = session.handle();
                tokio::spawn(async move {
                    while handle
                        .extended_data(channel, 1, "still here\n")
                        .await
                        .is_ok()
                    {
                        tokio::time::sleep(CANCEL_POLL / 5).await;
                    }
                });
                return Ok(());
            }
            for _ in 0..self.complaints {
                session.extended_data(channel, 1, b"no space left\n".to_vec())?;
            }
            if self.stdout_burst > 0 {
                // Interleave 1-byte stderr between stdout chunks so russh 0.67's
                // channel queue cannot coalesce consecutive Data packets into one
                // stretch; each iteration delivers a distinct ChannelMsg::Data.
                for _ in 0..self.stdout_burst {
                    session.data(channel, b"x".to_vec())?;
                    session.extended_data(channel, 1, b"e".to_vec())?;
                }
            } else {
                session.data(channel, b"ok".to_vec())?;
            }
            if !self.last_words.is_empty() {
                session.extended_data(channel, 1, self.last_words.as_bytes().to_vec())?;
            }
            match self.ends {
                Ends::Well => session.exit_status_request(channel, 0)?,
                Ends::With(status) => session.exit_status_request(channel, status)?,
                Ends::Killed => {
                    session.exit_signal_request(channel, russh::Sig::KILL, false, "", "")?;
                }
                Ends::Silently => {}
                Ends::Held(status) => {
                    session.exit_status_request(channel, status)?;
                    return Ok(());
                }
                Ends::Never => return Ok(()),
            }
            session.eof(channel)?;
            session.close(channel)
        }

        async fn channel_close(
            &mut self,
            _channel: russh::ChannelId,
            _session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            self.closed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[derive(Clone, Copy, Default)]
    enum Ends {
        #[default]
        Well,
        With(u32),
        Killed,
        /// Closes the channel and never says how the command ended.
        Silently,
        /// Says how the command ended and leaves its output open.
        Held(u32),
        /// Leaves the channel open.
        Never,
    }

    /// What `wait_end` says about a command that ends like `ends`, after
    /// `read` bytes were read from it, and how long it took.
    async fn end_of(
        ends: Ends,
        complaints: usize,
        read: bool,
        limit: Duration,
    ) -> (Result<CommandOutcome, AerorsyncError>, Duration) {
        let server = RunsNoCommand {
            recovers: true,
            complaints,
            ends,
            ..Default::default()
        };
        let transport = server.connect().await;
        let mut stream = transport
            .open_raw_channel(dummy_config().probe_request)
            .await
            .expect("the channel opens");
        if read {
            while !stream.read_bytes(1024).await.expect("output").is_empty() {}
        }
        let started = std::time::Instant::now();
        let outcome = stream.wait_end(limit).await;
        let took = started.elapsed();
        stream.shutdown().await.expect("shutdown after the end");
        (outcome, took)
    }

    /// The status, the signal or the lack of both reach the caller, whether
    /// the output was read before or not, and a closed channel costs no wait.
    #[tokio::test]
    async fn the_end_of_the_command_is_told_without_waiting_for_the_limit() {
        for read in [false, true] {
            for (ends, status, signal) in [
                (Ends::Well, Some(0), None),
                (Ends::With(23), Some(23), None),
                (Ends::Killed, None, Some("KILL")),
                (Ends::Silently, None, None),
            ] {
                let (outcome, took) = end_of(ends, 1, read, REFUSAL_LIMIT).await;
                let outcome = outcome.expect("nobody cancelled");
                assert_eq!(
                    (outcome.status, outcome.signal.as_deref()),
                    (status, signal),
                    "read: {read}"
                );
                assert_eq!(outcome.stderr_text(), "no space left");
                assert!(took < REFUSAL_LIMIT / 4, "{took:?}");
            }
        }
    }

    /// What came on stderr before the caller said so is kept apart from what
    /// comes after it, and no more of it is kept.
    #[tokio::test]
    async fn stderr_from_before_the_answer_is_kept_apart() {
        for (aside, text) in [(false, "no space left; still here"), (true, "still here")] {
            let server = RunsNoCommand {
                recovers: true,
                complaints: 1,
                last_words: "still here\n",
                ends: Ends::With(23),
                ..Default::default()
            };
            let transport = server.connect().await;
            let mut stream = transport
                .open_raw_channel(dummy_config().probe_request)
                .await
                .expect("the channel opens");
            assert_eq!(stream.read_bytes(1024).await.expect("output"), b"ok");
            if aside {
                stream.set_stderr_aside().await;
            }
            let outcome = stream.wait_end(REFUSAL_LIMIT).await.expect("an end");
            assert_eq!(outcome.status, Some(23));
            assert_eq!(outcome.stderr_text(), text);
        }

        let server = RunsNoCommand {
            recovers: true,
            complaints: 80_000,
            ends: Ends::With(23),
            ..Default::default()
        };
        let transport = server.connect().await;
        let mut stream = transport
            .open_raw_channel(dummy_config().probe_request)
            .await
            .expect("the channel opens");
        assert_eq!(stream.read_bytes(1024).await.expect("output"), b"ok");
        stream.set_stderr_aside().await;
        let outcome = stream.wait_end(REFUSAL_LIMIT).await.expect("an end");
        assert_eq!(outcome.stderr_text(), "");
        let told = outcome.describe();
        assert!(told.ends_with("; no space left)"), "{told}");
        assert!((4096..10_240).contains(&told.len()), "{}", told.len());
    }

    /// A megabyte of stderr neither stops the command nor is kept whole.
    #[tokio::test]
    async fn a_long_stderr_is_drained_and_its_end_kept() {
        for read in [false, true] {
            let (outcome, _) = end_of(Ends::With(11), 80_000, read, REFUSAL_LIMIT).await;
            let outcome = outcome.expect("nobody cancelled");
            assert_eq!(outcome.status, Some(11), "read: {read}");
            let text = outcome.stderr_text();
            assert!(text.ends_with("; no space left"), "{text}");
            assert!((4096..10_240).contains(&text.len()), "{}", text.len());
        }
    }

    /// A channel that stays open holds the caller for the limit, no longer.
    #[tokio::test]
    async fn a_channel_that_stays_open_is_left_at_the_limit() {
        let limit = Duration::from_millis(300);
        let (outcome, took) = end_of(Ends::Never, 1, false, limit).await;
        assert!(!outcome.expect("nobody cancelled").is_known());
        assert!(took >= limit && took < REFUSAL_LIMIT / 4, "{took:?}");
    }

    /// Another process of the server can hold the output of a command that has
    /// ended: that is not waited for to the limit, also when the status came
    /// before the wait began.
    #[tokio::test]
    async fn an_output_held_open_after_the_status_is_left_soon() {
        for status_first in [false, true] {
            let server = RunsNoCommand {
                recovers: true,
                ends: Ends::Held(23),
                ..Default::default()
            };
            let transport = server.connect().await;
            let mut stream = transport
                .open_raw_channel(dummy_config().probe_request)
                .await
                .expect("the channel opens");
            if status_first {
                assert_eq!(stream.read_bytes(1024).await.expect("output"), b"ok");
                let more = tokio::time::timeout(CANCEL_POLL * 3, stream.read_bytes(1024)).await;
                more.expect_err("the output stays open");
            }
            let started = std::time::Instant::now();
            let outcome = stream.wait_end(REFUSAL_LIMIT).await.expect("an end");
            let took = started.elapsed();
            assert_eq!(outcome.status, Some(23), "{status_first}");
            assert!(took < REFUSAL_LIMIT / 4, "{status_first}: {took:?}");
        }
    }

    /// What is in the queue is noted, and a server that never stops writing is
    /// left all the same.
    #[tokio::test]
    async fn what_is_queued_is_noted_and_a_flood_is_left() {
        struct Writes(std::collections::VecDeque<ChannelMsg>, std::time::Instant);
        impl Incoming for Writes {
            async fn next(&mut self) -> Option<ChannelMsg> {
                tokio::task::yield_now().await;
                let goes_on = || (std::time::Instant::now() < self.1).then_some(ChannelMsg::Eof);
                self.0.pop_front().or_else(goes_on)
            }
        }
        let now = std::time::Instant::now();
        for flood in [Duration::ZERO, QUEUE_LIMIT * 4] {
            let status = ChannelMsg::ExitStatus { exit_status: 11 };
            let mut incoming = Writes([ChannelMsg::Eof, status].into(), now + flood);
            let mut outcome = CommandOutcome::default();
            note_queued(&mut outcome, &mut incoming).await;
            assert_eq!(outcome.status, Some(11));
        }
        assert!(now.elapsed() < QUEUE_LIMIT * 3, "{:?}", now.elapsed());
    }

    #[tokio::test]
    async fn a_cancel_ends_the_wait_for_the_command() {
        let server = RunsNoCommand {
            recovers: true,
            ends: Ends::Never,
            ..Default::default()
        };
        let transport = server.connect().await;
        let mut stream = transport
            .open_raw_channel(dummy_config().probe_request)
            .await
            .expect("the channel opens");
        let flag = transport.cancel_flag.clone();
        tokio::spawn(async move {
            tokio::time::sleep(CANCEL_POLL).await;
            flag.store(true, Ordering::SeqCst);
        });
        let error = tokio::time::timeout(REFUSAL_LIMIT / 4, stream.wait_end(REFUSAL_LIMIT))
            .await
            .expect("the cancel ends the wait")
            .expect_err("cancelled");
        assert_eq!(error.kind, AerorsyncErrorKind::Cancelled);
    }

    /// A server that fails while it is still being written to (a full disk):
    /// the write reports the closed channel, and the reason is not lost.
    #[tokio::test]
    async fn a_write_the_command_did_not_wait_for_keeps_its_exit_status() {
        let server = RunsNoCommand {
            recovers: true,
            no_room: true,
            complaints: 1,
            ends: Ends::With(11),
            ..Default::default()
        };
        let transport = server.connect().await;
        let mut stream = transport
            .open_raw_channel(dummy_config().probe_request)
            .await
            .expect("the channel opens");
        tokio::time::timeout(REFUSAL_LIMIT, stream.write_bytes(&[0u8; 4096]))
            .await
            .expect("the write ends with the command")
            .expect_err("nobody took the bytes");
        let outcome = stream.wait_end(REFUSAL_LIMIT).await.expect("not cancelled");
        assert_eq!(outcome.status, Some(11));
        assert_eq!(outcome.stderr_text(), "no space left");
    }

    impl RunsNoCommand {
        /// A transport logged in to this server, which takes any number of
        /// connections, so that a needless reconnect would succeed and show.
        async fn connect(&self) -> RusshSessionTransport {
            let host_key =
                russh::keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519).unwrap();
            let defaults = russh::server::Config::default();
            let config = Arc::new({
                let mut config = defaults;
                config.keys = vec![host_key];
                config.window_size = if self.no_room { 0 } else { config.window_size };
                config
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let handler = self.clone();
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let (config, handler) = (config.clone(), handler.clone());
                    tokio::spawn(async move {
                        if let Ok(running) =
                            russh::server::run_stream(config, stream, handler).await
                        {
                            let _ = running.await;
                        }
                    });
                }
            });
            RusshSessionTransport::connect(SshTransportConfig {
                port,
                auth_password: Some(SecretString::from("any".to_string())),
                io_timeout_ms: if self.mute > 0 { 300 } else { 30_000 },
                ..dummy_config()
            })
            .await
            .expect("the login is accepted")
        }

        /// The client's `CHANNEL_CLOSE` reaches the server on its own time.
        async fn assert_closed(&self, channels: u32) {
            for _ in 0..200 {
                if self.closed.load(Ordering::SeqCst) == channels {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            panic!(
                "the server saw {} of {channels} channels closed",
                self.closed.load(Ordering::SeqCst)
            );
        }
    }

    const REFUSAL_LIMIT: Duration = Duration::from_secs(20);

    /// A refused command is an error at once, never a wait for a `Close` the
    /// server does not send; its channel is given back.
    #[tokio::test]
    async fn a_refused_exec_is_an_error_not_a_hang() {
        let server = RunsNoCommand::default();
        let transport = server.connect().await;
        let err = tokio::time::timeout(REFUSAL_LIMIT, transport.exec(dummy_config().probe_request))
            .await
            .expect("exec must not wait on after the refusal")
            .expect_err("a refused command has no output");
        assert_eq!(err.detail, commands_refused().detail);
        server.assert_closed(1).await;
    }

    /// The same refusal on the raw byte stream the delta driver reads.
    #[tokio::test]
    async fn a_refused_exec_ends_the_raw_stream_with_an_error() {
        let server = RunsNoCommand::default();
        let transport = server.connect().await;
        let mut stream = transport
            .open_raw_channel(dummy_config().probe_request)
            .await
            .expect("the channel itself opens");
        let err = tokio::time::timeout(REFUSAL_LIMIT, stream.read_bytes(1024))
            .await
            .expect("read_bytes must not wait on after the refusal")
            .expect_err("a refused command sends no bytes");
        assert_eq!(err.detail, commands_refused().detail);
        server.assert_closed(1).await;
    }

    /// A server that never answers the exec request at all is given up on
    /// after the configured I/O timeout, on both readers.
    #[tokio::test]
    async fn an_unanswered_exec_ends_at_the_io_timeout() {
        let server = RunsNoCommand {
            mute: u32::MAX,
            ..Default::default()
        };
        let err = tokio::time::timeout(
            REFUSAL_LIMIT,
            server.connect().await.exec(dummy_config().probe_request),
        )
        .await
        .expect("exec must give up on a mute server")
        .expect_err("no answer, no output");
        assert!(err.detail.starts_with("no answer to the exec"), "{err}");

        let mut stream = server
            .connect()
            .await
            .open_raw_channel(dummy_config().probe_request)
            .await
            .expect("the channel itself opens");
        let err = tokio::time::timeout(REFUSAL_LIMIT, stream.read_bytes(1024))
            .await
            .expect("read_bytes must give up on a mute server")
            .expect_err("no answer, no bytes");
        assert!(err.detail.starts_with("no answer to the exec"), "{err}");
        server.assert_closed(2).await;
    }

    /// One unanswered request is a stall, not a refusal: the next one, on the
    /// same connection and on either reader, is sent and runs.
    #[tokio::test]
    async fn a_request_after_an_unanswered_one_succeeds() {
        for raw_first in [false, true] {
            let server = RunsNoCommand {
                mute: 1,
                recovers: true,
                ..Default::default()
            };
            let transport = server.connect().await;
            let raw = || async {
                let mut stream = transport
                    .open_raw_channel(dummy_config().probe_request)
                    .await?;
                stream.read_bytes(1024).await
            };
            let exec = || async {
                let output = transport.exec(dummy_config().probe_request).await?;
                Ok::<_, AerorsyncError>(output.stdout)
            };
            let (first, second) = tokio::time::timeout(REFUSAL_LIMIT, async {
                if raw_first {
                    (raw().await, exec().await)
                } else {
                    (exec().await, raw().await)
                }
            })
            .await
            .expect("neither may hang");
            let err = first.expect_err("the first is not answered");
            assert!(!err.detail.contains(COMMANDS_UNAVAILABLE), "{err}");
            assert_eq!(second.expect("the server has recovered"), b"ok");
            assert_eq!(transport.handshake_count(), 1);
        }
    }

    /// A request of an older connection that ends last does not count as a new
    /// silence, nor hide the one seen since.
    #[tokio::test]
    async fn a_late_timeout_of_an_older_connection_changes_nothing() {
        let server = RunsNoCommand {
            mute: u32::MAX,
            ..Default::default()
        };
        let transport = server.connect().await;
        let guard = transport.handle.inner.lock().await;
        let channel = guard
            .as_ref()
            .unwrap()
            .handle
            .channel_open_session()
            .await
            .unwrap()
            .split()
            .1;
        let limit = Duration::from_millis(300);
        for (connection, gives_up) in [(1, false), (0, false), (1, false), (2, true)] {
            let err = transport
                .handle
                .unanswered(&channel, connection, limit)
                .await;
            assert_eq!(
                err.detail.starts_with(COMMANDS_UNAVAILABLE),
                gives_up,
                "{err}"
            );
        }
    }

    /// An answer on an older connection does not clear what was seen on a newer
    /// one, and an answer on that one or a later one does.
    #[test]
    fn an_answer_counts_only_up_to_its_own_connection() {
        for (answered_on, kept) in [(1, true), (2, false), (3, false)] {
            let slot = HandleSlot::new(None);
            slot.connection.store(2, Ordering::SeqCst);
            {
                let mut silence = slot.silence();
                silence.last = Some(2);
                silence.given_up = Some((2, commands_unanswered(REFUSAL_LIMIT)));
            }
            slot.answered(answered_on);
            assert_eq!(slot.silence().last.is_some(), kept, "{answered_on}");
            assert_eq!(slot.check_commands().is_err(), kept, "{answered_on}");
        }
    }

    /// A server may refuse one command and run another: the refusal is that
    /// request's own, whichever reader gets it.
    #[tokio::test]
    async fn a_refused_command_does_not_decide_for_another() {
        for raw_first in [false, true] {
            let server = RunsNoCommand {
                refuses: Some("--version"),
                recovers: true,
                ..Default::default()
            };
            let transport = server.connect().await;
            let raw = |request| async {
                let mut stream = transport.open_raw_channel(request).await?;
                stream.read_bytes(1024).await
            };
            let exec = |request| async {
                let output = transport.exec(request).await?;
                Ok::<_, AerorsyncError>(output.stdout)
            };
            let request = |arg: &str| RemoteExecRequest {
                args: vec![arg.to_string()],
                ..dummy_config().probe_request
            };
            let (refused, run) = tokio::time::timeout(REFUSAL_LIMIT, async {
                if raw_first {
                    let refused = raw(request("--version")).await;
                    (refused, exec(request("--server")).await)
                } else {
                    let refused = exec(request("--version")).await;
                    (refused, raw(request("--server")).await)
                }
            })
            .await
            .expect("neither may hang");
            assert_eq!(refused.unwrap_err().detail, commands_refused().detail);
            assert_eq!(run.expect("this one runs"), b"ok");
            assert_eq!(server.execs.load(Ordering::SeqCst), 2);
            assert_eq!(transport.handshake_count(), 1);
        }
    }

    /// Requests queued behind one that makes the connection given up on are
    /// not sent.
    #[tokio::test]
    async fn a_queued_exec_is_not_sent_on_a_connection_given_up_on() {
        let server = RunsNoCommand {
            mute: u32::MAX,
            ..Default::default()
        };
        let transport = server.connect().await;
        let request = || transport.exec(dummy_config().probe_request);
        request().await.expect_err("no answer");
        transport.reconnect().await.unwrap();
        let results = tokio::time::timeout(REFUSAL_LIMIT, async {
            tokio::join!(request(), request(), request())
        })
        .await
        .expect("none may hang");
        assert!(results.0.is_err() && results.1.is_err() && results.2.is_err());
        assert_eq!(server.execs.load(Ordering::SeqCst), 2);
    }

    /// A batch asks a silent server again on a new connection, and gives that
    /// one up when it is as silent: the files after it do not wait. A later
    /// connection starts afresh.
    #[tokio::test]
    async fn a_batch_gives_a_silent_server_one_more_connection() {
        use crate::aerorsync::delta_transport_impl::AerorsyncBatch;
        let server = RunsNoCommand {
            mute: 2,
            recovers: true,
            ..Default::default()
        };
        let transport = server.connect().await;
        let watched = transport.share_session();
        let batch = AerorsyncBatch::new(transport, 1, false, false, false);
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("file.bin");
        std::fs::write(&local, vec![7u8; 4096]).unwrap();
        for _ in 0..3 {
            let err =
                tokio::time::timeout(REFUSAL_LIMIT, batch.upload_file(&local, "/remote/file.bin"))
                    .await
                    .expect("no file may hang")
                    .expect_err("no command, no delta");
            assert!(!err.is_transient_channel_drop(), "{err}");
        }
        assert_eq!(watched.handshake_count(), 2, "one reconnect");
        assert_eq!(server.execs.load(Ordering::SeqCst), 2, "asked twice");

        watched.reconnect().await.unwrap();
        let output = watched.exec(dummy_config().probe_request).await.unwrap();
        assert_eq!(output.stdout, b"ok");
    }

    /// Every file of a batch asks for its own command and fails softly, for
    /// the classic transfer to take over, on the one login and with no channel
    /// left open.
    #[tokio::test]
    async fn a_batch_does_not_log_in_again_for_a_refused_command() {
        use crate::aerorsync::delta_transport_impl::AerorsyncBatch;
        let server = RunsNoCommand::default();
        let transport = server.connect().await;
        let watched = transport.share_session();
        let batch = AerorsyncBatch::new(transport, 1, false, false, false);
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("file.bin");
        std::fs::write(&local, vec![7u8; 4096]).unwrap();
        for upload in [true, true, false] {
            let outcome = tokio::time::timeout(REFUSAL_LIMIT, async {
                if upload {
                    batch.upload_file(&local, "/remote/file.bin").await
                } else {
                    batch.download_file("/remote/file.bin", &local).await
                }
            })
            .await
            .expect("no file may hang");
            let err = outcome.expect_err("no command, no delta");
            assert!(!err.is_transient_channel_drop(), "{err}");
            assert_eq!(
                err.verdict(),
                Some(
                    crate::aerorsync::fallback_policy::FallbackVerdict::AttemptClassicSftpFallback
                ),
                "{err}"
            );
        }
        assert_eq!(watched.handshake_count(), 1, "no reconnect");
        assert_eq!(server.execs.load(Ordering::SeqCst), 3, "one per file");
        server.assert_closed(3).await;
    }

    /// A server makes room for input once the command runs. One that refuses
    /// it, leaves it unanswered or ends it makes none, and the write that
    /// waits for room ends with that, not with the connection.
    #[tokio::test]
    async fn a_write_that_waits_for_room_ends_with_the_command() {
        for (mute, recovers, expected) in [
            (0, false, COMMANDS_UNAVAILABLE),
            (u32::MAX, false, "no answer to the exec"),
            (0, true, "the command ended"),
        ] {
            let server = RunsNoCommand {
                mute,
                recovers,
                no_room: true,
                ..Default::default()
            };
            let mut stream = server
                .connect()
                .await
                .open_raw_channel(dummy_config().probe_request)
                .await
                .expect("the channel itself opens");
            let err = tokio::time::timeout(REFUSAL_LIMIT, stream.write_bytes(&[7; 4096]))
                .await
                .unwrap_or_else(|_| panic!("the write hangs: {expected}"))
                .expect_err("nothing takes the bytes");
            assert!(err.detail.contains(expected), "{err}");
        }
    }

    /// What the reader has no use for must not hide the end of the command.
    #[tokio::test]
    async fn a_write_sees_the_end_of_a_command_with_much_to_say() {
        let server = RunsNoCommand {
            recovers: true,
            no_room: true,
            complaints: 128,
            ..Default::default()
        };
        let mut stream = server
            .connect()
            .await
            .open_raw_channel(dummy_config().probe_request)
            .await
            .unwrap();
        let err = tokio::time::timeout(REFUSAL_LIMIT, stream.write_bytes(&[7; 1000]))
            .await
            .expect("the write may not hang")
            .expect_err("nothing takes the bytes");
        assert!(err.detail.contains("the command ended"), "{err}");
    }

    /// A command that keeps writing to stderr must not hold off a cancel.
    #[tokio::test]
    async fn a_cancel_ends_a_write_to_a_command_that_keeps_talking() {
        let server = RunsNoCommand {
            recovers: true,
            no_room: true,
            mutters: true,
            ..Default::default()
        };
        let transport = server.connect().await;
        let mut stream = transport
            .open_raw_channel(dummy_config().probe_request)
            .await
            .unwrap();
        let e =
            cancel_while_waiting(transport.cancel_handle(), stream.write_bytes(&[7; 2000])).await;
        assert_eq!(e.kind, AerorsyncErrorKind::Cancelled, "{e}");
    }

    /// A session that went well may be closed while its last bytes are being
    /// sent. Bytes the server made no room for still count as not sent.
    #[tokio::test]
    async fn a_send_that_completes_as_the_command_ends_is_sent() {
        assert!(
            sent_at_the_end(async {
                tokio::time::sleep(LAST_SEND_LIMIT / 10).await;
                Ok(())
            })
            .await
        );
        assert!(!sent_at_the_end(async { Err(russh::Error::SendError) }).await);
        assert!(!sent_at_the_end(std::future::pending()).await);
    }

    /// Sends a line as the command starts, before it reads anything.
    struct SpeaksFirst;

    impl russh::server::Handler for SpeaksFirst {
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

        async fn exec_request(
            &mut self,
            channel: russh::ChannelId,
            _command: &[u8],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            session.channel_success(channel)?;
            session.data(channel, b"hello ".to_vec())?;
            session.data(channel, b"there".to_vec())?;
            session.eof(channel)
        }

        async fn data(
            &mut self,
            _channel: russh::ChannelId,
            _data: &[u8],
            _session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            tokio::time::sleep(Duration::from_millis(10)).await;
            Ok(())
        }
    }

    /// What arrives while a write waits for room is read afterwards, in order,
    /// and a write that goes on for longer than the I/O timeout is not ended.
    #[tokio::test]
    async fn output_that_arrives_during_a_write_is_kept() {
        let host_key =
            russh::keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519).unwrap();
        let config = Arc::new({
            let mut config = russh::server::Config::default();
            config.keys = vec![host_key];
            config.window_size = 1_000;
            config
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let session = russh::server::run_stream(config, stream, SpeaksFirst).await;
            let _ = session.expect("ssh session").await;
        });
        let transport = RusshSessionTransport::connect(SshTransportConfig {
            port,
            io_timeout_ms: 300,
            ..dummy_config()
        })
        .await
        .expect("login");
        let mut stream = transport
            .open_raw_channel(dummy_config().probe_request)
            .await
            .unwrap();
        let output = tokio::time::timeout(REFUSAL_LIMIT, async {
            let started = std::time::Instant::now();
            stream.write_bytes(&[7; 100_000]).await.unwrap();
            assert!(started.elapsed() > Duration::from_millis(300));
            let mut output = Vec::new();
            loop {
                let bytes = stream.read_bytes(4).await.unwrap();
                if bytes.is_empty() {
                    return output;
                }
                output.extend_from_slice(&bytes);
            }
        })
        .await
        .expect("neither may hang");
        assert_eq!(output, b"hello there");
    }

    #[tokio::test]
    async fn connect_honours_connect_timeout_ms_on_silent_peer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let _accept = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
        });

        let started = std::time::Instant::now();
        let err = match RusshSessionTransport::connect(SshTransportConfig {
            port,
            connect_timeout_ms: 150,
            io_timeout_ms: 5_000,
            ..dummy_config()
        })
        .await
        {
            Ok(_) => panic!("silent TCP peer must trigger connect_timeout_ms"),
            Err(e) => e,
        };
        assert_eq!(err.kind, AerorsyncErrorKind::TransportFailure, "{err}");
        assert!(err.detail.contains("timed out"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "connect took too long: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn cancel_aborts_pending_reconnect_without_installing_handle() {
        let server = RunsNoCommand {
            recovers: true,
            ..Default::default()
        };
        let mut transport = server.connect().await;

        // Point reconnect at a silent TCP listener so Self::connect stays pending
        // until cancel_handle() fires.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_port = listener.local_addr().unwrap().port();
        let _accept = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
        });
        transport.config.port = silent_port;
        transport.config.connect_timeout_ms = 10_000;

        let handle = transport.cancel_handle();
        let err = cancel_while_waiting(handle, transport.reconnect()).await;
        assert_eq!(err.kind, AerorsyncErrorKind::Cancelled, "{err}");
        assert!(
            transport.handle.inner.lock().await.is_none(),
            "cancelled reconnect must leave the handle slot empty"
        );
    }

    #[tokio::test]
    async fn connect_timeout_zero_disables_explicit_connect_timeout() {
        let host_key =
            russh::keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519).unwrap();
        let config = Arc::new({
            let mut config = russh::server::Config::default();
            config.keys = vec![host_key];
            config
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            // Delay longer than 1 ms so clamping 0 -> 1 ms would fail here.
            tokio::time::sleep(Duration::from_millis(60)).await;
            let session = russh::server::run_stream(
                config,
                stream,
                RunsNoCommand {
                    recovers: true,
                    ..Default::default()
                },
            )
            .await;
            let _ = session.expect("ssh session").await;
        });

        let transport = tokio::time::timeout(
            Duration::from_secs(5),
            RusshSessionTransport::connect(SshTransportConfig {
                port,
                auth_password: Some(SecretString::from("any".to_string())),
                connect_timeout_ms: 0,
                io_timeout_ms: 5_000,
                ..dummy_config()
            }),
        )
        .await
        .expect("connect_timeout_ms=0 must complete on delayed local peer")
        .expect("connect_timeout_ms=0 must not clamp to 1 ms");
        assert_eq!(transport.handshake_count(), 1);
    }

    /// Peer that emits `burst` distinct stdout pieces while not yet reading
    /// the rest of the client's write, then reads all `expected_bytes` and
    /// closes cleanly.
    struct BurstThenReadsPeer {
        burst: usize,
        expected_bytes: usize,
        received: usize,
        done: bool,
    }

    impl russh::server::Handler for BurstThenReadsPeer {
        type Error = russh::Error;

        async fn auth_password(
            &mut self,
            _user: &str,
            _password: &str,
        ) -> Result<russh::server::Auth, Self::Error> {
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

        async fn exec_request(
            &mut self,
            channel: russh::ChannelId,
            _data: &[u8],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            session.channel_success(channel)
        }

        async fn data(
            &mut self,
            channel: russh::ChannelId,
            data: &[u8],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            self.received += data.len();
            if !self.done {
                self.done = true;
                for _ in 0..self.burst {
                    session.data(channel, b"x".to_vec())?;
                    session.extended_data(channel, 1, b"e".to_vec())?;
                }
            } else {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if self.received >= self.expected_bytes {
                session.eof(channel)?;
                session.close(channel)?;
            }
            Ok(())
        }
    }

    async fn run_speaks_much_then_reads(burst: usize, early_limit_override: Option<usize>) {
        const WRITE_LEN: usize = 8_000;
        let host_key =
            russh::keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519).unwrap();
        let config = Arc::new({
            let mut config = russh::server::Config::default();
            config.keys = vec![host_key];
            config.window_size = 1_000;
            config
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let session = russh::server::run_stream(
                config,
                stream,
                BurstThenReadsPeer {
                    burst,
                    expected_bytes: WRITE_LEN,
                    received: 0,
                    done: false,
                },
            )
            .await;
            let _ = session.expect("ssh session").await;
        });

        let transport = RusshSessionTransport::connect(SshTransportConfig {
            port,
            auth_password: Some(SecretString::from("any".to_string())),
            io_timeout_ms: 30_000,
            ..dummy_config()
        })
        .await
        .expect("login");
        let mut stream = transport
            .open_raw_channel(dummy_config().probe_request)
            .await
            .unwrap();
        if let Some(limit) = early_limit_override {
            stream.early_limit = limit;
        }
        tokio::time::timeout(Duration::from_secs(20), stream.write_bytes(&[7; WRITE_LEN]))
            .await
            .expect("write must not hang")
            .expect("peer burst followed by reads must succeed");
        if let Some(limit) = early_limit_override {
            assert!(
                stream.early_bytes >= limit,
                "expected early_bytes ({}) to reach the cap ({limit})",
                stream.early_bytes
            );
        }
        let mut output = Vec::new();
        loop {
            let chunk = tokio::time::timeout(REFUSAL_LIMIT, stream.read_bytes(64))
                .await
                .expect("read must not hang")
                .unwrap();
            if chunk.is_empty() {
                break;
            }
            output.extend_from_slice(&chunk);
        }
        assert_eq!(output, vec![b'x'; burst]);
        assert_eq!(stream.early_bytes, 0);
    }

    #[tokio::test]
    async fn write_does_not_hang_when_stdout_fills_early_buffer_then_closes() {
        // 63+ distinct stdout chunks plus Eof before `Close` previously filled
        // the old 64-message `early` cap and hid `Close` forever. Under the
        // byte bound (`EARLY_BYTES`), `incoming.wait()` stays active and
        // observes `Close` promptly.
        let server_close = RunsNoCommand {
            recovers: true,
            no_room: true,
            stdout_burst: 63,
            ..Default::default()
        };
        let transport_close = server_close.connect().await;
        let mut stream_close = transport_close
            .open_raw_channel(dummy_config().probe_request)
            .await
            .unwrap();
        let err = tokio::time::timeout(REFUSAL_LIMIT, stream_close.write_bytes(&[7; 1000]))
            .await
            .expect("write must not hang when peer writes many small chunks then closes")
            .expect_err("write must fail on closed channel");
        assert_eq!(err.kind, AerorsyncErrorKind::TransportFailure, "{err}");
        assert!(err.detail.contains("the command ended"), "{err}");
    }

    #[tokio::test]
    async fn write_tolerates_more_than_64_small_messages_and_backpressures_past_byte_cap() {
        // Regression proof for A1: a peer that sends 30, 65, or 80 small pieces
        // while blocking writes and then reads on must succeed without error
        // and deliver every byte intact.
        run_speaks_much_then_reads(30, None).await;
        run_speaks_much_then_reads(65, None).await;
        run_speaks_much_then_reads(80, None).await;

        // Past `early_limit`, `write_piece` stops polling `incoming` and waits
        // for write room instead of erroring; unread pieces stay in russh's
        // channel queue and are drained in order by `read_bytes`.
        run_speaks_much_then_reads(80, Some(128)).await;
    }

    struct FloodsEofThenCloses {
        eofs: usize,
    }

    impl russh::server::Handler for FloodsEofThenCloses {
        type Error = russh::Error;

        async fn auth_password(
            &mut self,
            _user: &str,
            _password: &str,
        ) -> Result<russh::server::Auth, Self::Error> {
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

        async fn exec_request(
            &mut self,
            channel: russh::ChannelId,
            _data: &[u8],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            session.channel_success(channel)?;
            for _ in 0..self.eofs {
                session.eof(channel)?;
            }
            session.close(channel)
        }
    }

    #[tokio::test]
    async fn repeated_eofs_while_write_is_blocked_buffer_at_most_one_and_still_observe_close() {
        let host_key =
            russh::keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519).unwrap();
        let config = Arc::new({
            let mut config = russh::server::Config::default();
            config.keys = vec![host_key];
            config.window_size = 0;
            config
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let session =
                russh::server::run_stream(config, stream, FloodsEofThenCloses { eofs: 200 }).await;
            let _ = session.expect("ssh session").await;
        });

        let transport = RusshSessionTransport::connect(SshTransportConfig {
            port,
            auth_password: Some(SecretString::from("any".to_string())),
            io_timeout_ms: 30_000,
            ..dummy_config()
        })
        .await
        .expect("login");
        let mut stream = transport
            .open_raw_channel(dummy_config().probe_request)
            .await
            .unwrap();
        let err = tokio::time::timeout(REFUSAL_LIMIT, stream.write_bytes(&[7; 1000]))
            .await
            .expect("write must observe Close after repeated EOFs")
            .expect_err("write must fail on closed channel");
        assert_eq!(err.kind, AerorsyncErrorKind::TransportFailure, "{err}");
        assert!(err.detail.contains("the command ended"), "{err}");
        let eof_count = stream
            .early
            .iter()
            .filter(|m| matches!(m, ChannelMsg::Eof))
            .count();
        assert_eq!(
            eof_count, 1,
            "repeated EOFs must be deduplicated to at most one entry in early"
        );
    }

    async fn wait_for_peer_close(mut stream: tokio::net::TcpStream) -> bool {
        use tokio::io::AsyncReadExt;
        let mut buf = [0u8; 256];
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            match tokio::time::timeout_at(deadline, stream.read(&mut buf)).await {
                Ok(Ok(0)) | Ok(Err(_)) => return true,
                Ok(Ok(_)) => continue,
                Err(_) => return false,
            }
        }
    }

    #[tokio::test]
    async fn connect_timeout_during_kex_closes_socket_and_task() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let peer_closed = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(b"SSH-2.0-OpenSSH_8.9\r\n").await.unwrap();
            stream.flush().await.unwrap();
            wait_for_peer_close(stream).await
        });

        let err = match RusshSessionTransport::connect(SshTransportConfig {
            port,
            connect_timeout_ms: 150,
            io_timeout_ms: 30_000,
            ..dummy_config()
        })
        .await
        {
            Ok(_) => panic!("mid-KEX stalled peer must time out"),
            Err(e) => e,
        };
        assert_eq!(err.kind, AerorsyncErrorKind::TransportFailure, "{err}");
        assert!(err.detail.contains("timed out"), "{err}");
        assert!(
            peer_closed.await.unwrap(),
            "peer socket must close promptly after connect timeout during KEX"
        );
    }

    #[tokio::test]
    async fn cancelled_reconnect_during_kex_closes_socket_and_task() {
        use tokio::io::AsyncWriteExt;
        let server = RunsNoCommand {
            recovers: true,
            ..Default::default()
        };
        let mut transport = server.connect().await;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (banner_tx, banner_rx) = tokio::sync::oneshot::channel();
        let peer_closed = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(b"SSH-2.0-OpenSSH_8.9\r\n").await.unwrap();
            stream.flush().await.unwrap();
            let _ = banner_tx.send(());
            wait_for_peer_close(stream).await
        });

        transport.config.port = port;
        transport.config.connect_timeout_ms = 10_000;
        transport.config.io_timeout_ms = 30_000;
        let handle = transport.cancel_handle();
        let cancel_task = tokio::spawn(async move {
            banner_rx.await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            handle.cancel();
        });
        let err = transport
            .reconnect()
            .await
            .expect_err("cancelled reconnect must fail");
        cancel_task.await.unwrap();
        assert_eq!(err.kind, AerorsyncErrorKind::Cancelled, "{err}");
        assert!(
            peer_closed.await.unwrap(),
            "peer socket must close promptly after cancelled reconnect during KEX"
        );
    }

    struct SendsPastLimitThenCloses {
        chunks: usize,
        chunk_len: usize,
    }

    impl russh::server::Handler for SendsPastLimitThenCloses {
        type Error = russh::Error;

        async fn auth_password(
            &mut self,
            _user: &str,
            _password: &str,
        ) -> Result<russh::server::Auth, Self::Error> {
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

        async fn exec_request(
            &mut self,
            channel: russh::ChannelId,
            _data: &[u8],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            session.channel_success(channel)?;
            let handle = session.handle();
            let chunks = self.chunks;
            let chunk_len = self.chunk_len;
            tokio::spawn(async move {
                for _ in 0..chunks {
                    let _ = handle.data(channel, vec![b'a'; chunk_len]).await;
                    let _ = handle.extended_data(channel, 1, b"e".to_vec()).await;
                }
                let _ = handle.eof(channel).await;
                let _ = handle.close(channel).await;
            });
            Ok(())
        }
    }

    #[tokio::test]
    async fn write_observes_channel_close_past_early_limit() {
        let host_key =
            russh::keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519).unwrap();
        let config = Arc::new({
            let mut config = russh::server::Config::default();
            config.keys = vec![host_key];
            config.window_size = 0;
            config
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let session = russh::server::run_stream(
                config,
                stream,
                SendsPastLimitThenCloses {
                    chunks: 4,
                    chunk_len: 128,
                },
            )
            .await;
            let _ = session.expect("ssh session").await;
        });

        let transport = RusshSessionTransport::connect(SshTransportConfig {
            port,
            auth_password: Some(SecretString::from("any".to_string())),
            io_timeout_ms: 30_000,
            ..dummy_config()
        })
        .await
        .expect("login");
        let mut stream = transport
            .open_raw_channel(dummy_config().probe_request)
            .await
            .unwrap();
        stream.early_limit = 128;
        let err = tokio::time::timeout(REFUSAL_LIMIT, stream.write_bytes(&[7; 1000]))
            .await
            .expect("write must observe channel close even when early_bytes >= early_limit")
            .expect_err("write must fail when peer closes without granting write room");
        assert_eq!(err.kind, AerorsyncErrorKind::TransportFailure, "{err}");
        assert!(err.detail.contains("the command ended"), "{err}");
        assert!(
            stream.early_bytes >= 128,
            "test must exercise the early_bytes >= early_limit path, got {}",
            stream.early_bytes
        );
    }

    struct GatedBurstPeer {
        chunks: usize,
        chunk_len: usize,
        expected_bytes: usize,
        channels: HashMap<ChannelId, Channel<russh::server::Msg>>,
        burst_sent: Arc<tokio::sync::Notify>,
        allow_room: Arc<tokio::sync::Notify>,
    }

    impl russh::server::Handler for GatedBurstPeer {
        type Error = russh::Error;

        async fn auth_password(
            &mut self,
            _user: &str,
            _password: &str,
        ) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            channel: Channel<russh::server::Msg>,
            reply: russh::server::ChannelOpenHandle,
            _session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            // Keep the server-side `Channel` alive so russh holds back
            // `WINDOW_ADJUST` until our per-channel task calls `channel.wait()`,
            // without ever blocking the session loop for other channels.
            self.channels.insert(channel.id(), channel);
            reply.accept().await;
            Ok(())
        }

        async fn exec_request(
            &mut self,
            channel: russh::ChannelId,
            data: &[u8],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            session.channel_success(channel)?;
            let mut srv_channel = self.channels.remove(&channel).expect("opened channel");
            if data == b"close-fast" {
                session.eof(channel)?;
                session.close(channel)?;
                return Ok(());
            }
            let handle = session.handle();
            let chunks = self.chunks;
            let chunk_len = self.chunk_len;
            let expected_bytes = self.expected_bytes;
            let burst_sent = Arc::clone(&self.burst_sent);
            let allow_room = Arc::clone(&self.allow_room);
            tokio::spawn(async move {
                for _ in 0..chunks {
                    let _ = handle.data(channel, vec![b'a'; chunk_len]).await;
                    let _ = handle.extended_data(channel, 1, b"e".to_vec()).await;
                }
                burst_sent.notify_one();
                allow_room.notified().await;
                let mut total = 0usize;
                while let Some(msg) = srv_channel.wait().await {
                    if let ChannelMsg::Data { data } = msg {
                        total += data.len();
                        if total >= expected_bytes {
                            let _ = srv_channel.eof().await;
                            let _ = srv_channel.close().await;
                            break;
                        }
                    }
                }
            });
            Ok(())
        }
    }

    #[tokio::test]
    async fn write_still_waits_past_early_limit_without_close_and_succeeds_when_room_comes() {
        const WRITE_LEN: usize = 8_000;
        let host_key =
            russh::keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519).unwrap();
        let config = Arc::new({
            let mut config = russh::server::Config::default();
            config.keys = vec![host_key];
            config.window_size = 1_000;
            config
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let burst_sent = Arc::new(tokio::sync::Notify::new());
        let allow_room = Arc::new(tokio::sync::Notify::new());
        let burst_sent_srv = Arc::clone(&burst_sent);
        let allow_room_srv = Arc::clone(&allow_room);
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let session = russh::server::run_stream(
                config,
                stream,
                GatedBurstPeer {
                    chunks: 4,
                    chunk_len: 128,
                    expected_bytes: WRITE_LEN,
                    channels: HashMap::new(),
                    burst_sent: burst_sent_srv,
                    allow_room: allow_room_srv,
                },
            )
            .await;
            let _ = session.expect("ssh session").await;
        });

        let transport = RusshSessionTransport::connect(SshTransportConfig {
            port,
            auth_password: Some(SecretString::from("any".to_string())),
            io_timeout_ms: 30_000,
            ..dummy_config()
        })
        .await
        .expect("login");
        let mut stream = transport
            .open_raw_channel(dummy_config().probe_request)
            .await
            .unwrap();
        stream.early_limit = 128;

        let mut write_fut = Box::pin(stream.write_bytes(&[7; WRITE_LEN]));
        tokio::select! {
            res = &mut write_fut => panic!("write must wait while room is closed: {res:?}"),
            _ = burst_sent.notified() => {}
        }
        // Without `Close`, the write stays pending past `early_limit` until room comes.
        tokio::select! {
            res = &mut write_fut => panic!("write must still wait without Close: {res:?}"),
            _ = tokio::time::sleep(Duration::from_millis(150)) => {}
        }
        allow_room.notify_one();
        tokio::time::timeout(Duration::from_secs(10), write_fut)
            .await
            .expect("write must finish once room comes")
            .expect("write must succeed");
        assert!(stream.early_bytes >= 128, "expected early_bytes >= 128");

        let mut output = Vec::new();
        loop {
            let chunk = tokio::time::timeout(REFUSAL_LIMIT, stream.read_bytes(64))
                .await
                .expect("read must not hang")
                .unwrap();
            if chunk.is_empty() {
                break;
            }
            output.extend_from_slice(&chunk);
        }
        assert_eq!(output, vec![b'a'; 512]);
        assert_eq!(stream.early_bytes, 0);
    }

    /// The command ends while the last send waits for russh's own queue and not
    /// for room: the close is seen first, and the send still goes through. One
    /// thread, so the session cannot empty the queue before the test awaits.
    #[tokio::test(flavor = "current_thread")]
    async fn write_succeeds_when_close_arrives_at_early_limit_and_last_send_completes() {
        let host_key =
            russh::keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519).unwrap();
        let config = Arc::new({
            let mut config = russh::server::Config::default();
            config.keys = vec![host_key];
            // Room for every byte below: only the queue makes the send wait.
            config.window_size = 4_096;
            config
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let session = russh::server::run_stream(
                config,
                stream,
                SendsPastLimitThenCloses {
                    chunks: 4,
                    chunk_len: 128,
                },
            )
            .await;
            let _ = session.expect("ssh session").await;
        });

        let transport = RusshSessionTransport::connect(SshTransportConfig {
            port,
            auth_password: Some(SecretString::from("any".to_string())),
            io_timeout_ms: 30_000,
            ..dummy_config()
        })
        .await
        .expect("login");
        let mut stream = transport
            .open_raw_channel(dummy_config().probe_request)
            .await
            .unwrap();
        stream.early_limit = 128;
        // Wait until the peer's burst + Close have arrived on our client handler.
        tokio::time::timeout(REFUSAL_LIMIT, stream.channel.as_mut().unwrap().2.wait())
            .await
            .expect("peer close must arrive");
        // Fill the queue to the session, which russh 0.67 makes ten messages
        // long. Nothing here yields, so it is still full at the first poll of
        // the send in `write_piece`, which finds the close ready instead.
        let outgoing = &stream.channel.as_ref().unwrap().1;
        let mut queued = 0;
        while queued < 100 {
            tokio::select! {
                biased;
                sent = outgoing.data_bytes(vec![0]) => sent.expect("the session is there"),
                _ = std::future::ready(()) => break,
            }
            queued += 1;
        }
        assert!(queued < 100, "the queue never filled");
        stream.early_bytes = stream.early_limit;
        tokio::time::timeout(REFUSAL_LIMIT, stream.write_bytes(&[7; 1_000]))
            .await
            .expect("write must not hang")
            .expect("last send that completes alongside Close at the limit must succeed");
    }

    #[tokio::test]
    async fn closing_another_channel_on_same_session_does_not_abort_write_at_early_limit() {
        const WRITE_LEN: usize = 8_000;
        let host_key =
            russh::keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519).unwrap();
        let config = Arc::new({
            let mut config = russh::server::Config::default();
            config.keys = vec![host_key];
            config.window_size = 1_000;
            config
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let burst_sent = Arc::new(tokio::sync::Notify::new());
        let allow_room = Arc::new(tokio::sync::Notify::new());
        let burst_sent_srv = Arc::clone(&burst_sent);
        let allow_room_srv = Arc::clone(&allow_room);
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let session = russh::server::run_stream(
                config,
                stream,
                GatedBurstPeer {
                    chunks: 4,
                    chunk_len: 128,
                    expected_bytes: WRITE_LEN,
                    channels: HashMap::new(),
                    burst_sent: burst_sent_srv,
                    allow_room: allow_room_srv,
                },
            )
            .await;
            let _ = session.expect("ssh session").await;
        });

        let transport = RusshSessionTransport::connect(SshTransportConfig {
            port,
            auth_password: Some(SecretString::from("any".to_string())),
            io_timeout_ms: 30_000,
            ..dummy_config()
        })
        .await
        .expect("login");
        let mut stream_a = transport
            .open_raw_channel(dummy_config().probe_request)
            .await
            .unwrap();
        stream_a.early_limit = 128;

        let mut write_fut = Box::pin(stream_a.write_bytes(&[7; WRITE_LEN]));
        tokio::select! {
            res = &mut write_fut => panic!("stream_a write must wait while room is closed: {res:?}"),
            _ = burst_sent.notified() => {}
        }

        // Open a second channel on the SAME session whose command closes at once.
        let mut stream_b = transport
            .open_raw_channel(RemoteExecRequest {
                program: "close-fast".into(),
                args: Vec::new(),
                environment: Vec::new(),
            })
            .await
            .unwrap();
        tokio::time::timeout(REFUSAL_LIMIT, stream_b.channel.as_mut().unwrap().2.wait())
            .await
            .expect("stream_b close must arrive");
        drop(stream_b);

        // stream_b's close must NOT disturb stream_a waiting past its early_limit.
        tokio::select! {
            res = &mut write_fut => panic!("closing another channel must not abort stream_a: {res:?}"),
            _ = tokio::time::sleep(Duration::from_millis(150)) => {}
        }

        allow_room.notify_one();
        tokio::time::timeout(Duration::from_secs(10), write_fut)
            .await
            .expect("stream_a write must finish once room comes")
            .expect("stream_a write must succeed");
        drop(stream_a);

        // No per-channel entry may remain in the session map after channels end.
        let guard = transport.handle.inner.lock().await;
        let login = guard.as_ref().expect("session still open");
        assert_eq!(
            login.channel_closes.len(),
            0,
            "channel_closes map must not grow with closed channels"
        );
    }

    struct AlternatesAdjustAndDataPeer {
        initial_burst: usize,
        alternations: usize,
        window_size: usize,
        expected_bytes: usize,
        close_without_room: bool,
        channel: Option<Channel<russh::server::Msg>>,
    }

    impl russh::server::Handler for AlternatesAdjustAndDataPeer {
        type Error = russh::Error;

        async fn auth_password(
            &mut self,
            _user: &str,
            _password: &str,
        ) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            channel: Channel<russh::server::Msg>,
            reply: russh::server::ChannelOpenHandle,
            _session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            self.channel = Some(channel);
            reply.accept().await;
            Ok(())
        }

        async fn exec_request(
            &mut self,
            channel: russh::ChannelId,
            _data: &[u8],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            session.channel_success(channel)?;
            let mut srv_channel = self.channel.take().expect("opened channel");
            let handle = session.handle();
            let initial_burst = self.initial_burst;
            let alternations = self.alternations;
            let window_size = self.window_size;
            let expected_bytes = self.expected_bytes;
            let close_without_room = self.close_without_room;
            tokio::spawn(async move {
                // Push the client past `early_limit` before releasing any
                // write room so `write_piece` stops polling `incoming.wait()`.
                let _ = handle.data(channel, vec![b'a'; initial_burst]).await;
                let mut total = 0usize;
                for idx in 0..alternations {
                    let target = (idx + 1) * window_size;
                    while total < target {
                        match srv_channel.wait().await {
                            Some(ChannelMsg::Data { data }) => total += data.len(),
                            Some(_) => continue,
                            None => return,
                        }
                    }
                    // Yield briefly so russh emits the WINDOW_ADJUST before
                    // the 1-byte Data packet, making them alternate in the
                    // client's channel queue (each pair takes two slots).
                    tokio::time::sleep(Duration::from_millis(2)).await;
                    if handle.data(channel, vec![b'b']).await.is_err() {
                        return;
                    }
                }
                if close_without_room {
                    let _ = handle.eof(channel).await;
                    let _ = handle.close(channel).await;
                    drop(srv_channel);
                } else {
                    while total < expected_bytes {
                        match srv_channel.wait().await {
                            Some(ChannelMsg::Data { data }) => total += data.len(),
                            Some(_) => continue,
                            None => return,
                        }
                    }
                    let _ = srv_channel.eof().await;
                    let _ = srv_channel.close().await;
                }
            });
            Ok(())
        }
    }

    #[tokio::test]
    async fn write_observes_close_after_alternating_window_adjusts_and_data_past_early_limit() {
        const WINDOW: usize = 512;
        const ALTERNATIONS: usize = 64;
        const WRITE_LEN: usize = (ALTERNATIONS + 8) * WINDOW;

        let host_key =
            russh::keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519).unwrap();
        let config = Arc::new({
            let mut config = russh::server::Config::default();
            config.keys = vec![host_key];
            config.window_size = WINDOW as u32;
            config
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let session = russh::server::run_stream(
                config,
                stream,
                AlternatesAdjustAndDataPeer {
                    initial_burst: 256,
                    alternations: ALTERNATIONS,
                    window_size: WINDOW,
                    expected_bytes: WRITE_LEN,
                    close_without_room: true,
                    channel: None,
                },
            )
            .await;
            let _ = session.expect("ssh session").await;
        });

        let transport = RusshSessionTransport::connect(SshTransportConfig {
            port,
            auth_password: Some(SecretString::from("any".to_string())),
            io_timeout_ms: 30_000,
            ..dummy_config()
        })
        .await
        .expect("login");
        let mut stream = transport
            .open_raw_channel(dummy_config().probe_request)
            .await
            .unwrap();
        stream.early_limit = 128;

        let err = tokio::time::timeout(Duration::from_secs(5), stream.write_bytes(&[7; WRITE_LEN]))
            .await
            .expect("write must not hang when adjusts and data alternate past 100 slots then Close")
            .expect_err("write must fail when peer closes without granting remaining room");
        assert_eq!(err.kind, AerorsyncErrorKind::TransportFailure, "{err}");
        assert!(err.detail.contains("the command ended"), "{err}");
    }

    #[tokio::test]
    async fn write_succeeds_after_alternating_window_adjusts_and_data_past_early_limit() {
        const WINDOW: usize = 512;
        const ALTERNATIONS: usize = 64;
        const WRITE_LEN: usize = (ALTERNATIONS + 8) * WINDOW;

        let host_key =
            russh::keys::PrivateKey::random(&mut rand_010::rng(), Algorithm::Ed25519).unwrap();
        let config = Arc::new({
            let mut config = russh::server::Config::default();
            config.keys = vec![host_key];
            config.window_size = WINDOW as u32;
            config
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let session = russh::server::run_stream(
                config,
                stream,
                AlternatesAdjustAndDataPeer {
                    initial_burst: 256,
                    alternations: ALTERNATIONS,
                    window_size: WINDOW,
                    expected_bytes: WRITE_LEN,
                    close_without_room: false,
                    channel: None,
                },
            )
            .await;
            let _ = session.expect("ssh session").await;
        });

        let transport = RusshSessionTransport::connect(SshTransportConfig {
            port,
            auth_password: Some(SecretString::from("any".to_string())),
            io_timeout_ms: 30_000,
            ..dummy_config()
        })
        .await
        .expect("login");
        let mut stream = transport
            .open_raw_channel(dummy_config().probe_request)
            .await
            .unwrap();
        stream.early_limit = 128;

        tokio::time::timeout(Duration::from_secs(5), stream.write_bytes(&[7; WRITE_LEN]))
            .await
            .expect("write must not hang when adjusts and data alternate past 100 slots")
            .expect("write must finish once remaining room is granted");
        assert!(stream.early_bytes >= 128, "expected early_bytes >= 128");

        let mut output = Vec::new();
        loop {
            let chunk = tokio::time::timeout(REFUSAL_LIMIT, stream.read_bytes(64))
                .await
                .expect("read must not hang")
                .unwrap();
            if chunk.is_empty() {
                break;
            }
            output.extend_from_slice(&chunk);
        }
        let mut expected = vec![b'a'; 256];
        expected.extend(std::iter::repeat_n(b'b', ALTERNATIONS));
        assert_eq!(output, expected);
        assert_eq!(stream.early_bytes, 0);
    }
}
