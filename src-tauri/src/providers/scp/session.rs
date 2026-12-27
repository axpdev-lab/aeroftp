//! SCP mode on one authenticated SSH connection.
//!
//! Everything runs as exec channels on the connection the caller already
//! authenticated, never on a second one: the libssh2 SCP leg removed in #73
//! dialled again and tripped "host key changed" on servers with several
//! keys. Transfers are the legacy SCP protocol (`scp -t` to write, `scp -f`
//! to read, see [`super::codec`]); every other operation is one POSIX shell
//! command with each path single-quoted ([`shell_quote`]), run under
//! `LC_ALL=C`, its exit status the verdict and its stderr the message.
//!
//! [`ScpSession::open`] probes the server once (one exec) for the tools the
//! operations need, so a missing tool is reported by name instead of as a
//! shell error halfway through an operation.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use russh::client::{Handle, Handler};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, Mutex as TokioMutex, Semaphore};

use super::codec::{self, Control, Reply};
use super::listing::{self, Entry};
use crate::providers::sftp::SFTP_WRITE_ACK_BOUND;
use crate::providers::shell_quote::{shell_quote, shell_quote_bytes};
use crate::providers::types::is_session_closed_error_message;
use crate::providers::ProviderError;
use crate::ssh_exec::{ssh_exec, ExecSession};

/// Cap on what one command may print (a listing of about 500 000 entries).
const MAX_OUTPUT: usize = 64 * 1024 * 1024;

/// Chunk size for the data of an upload.
const UPLOAD_CHUNK: usize = 32 * 1024;

/// Commands one connection runs at once, whatever number of workers share
/// it. OpenSSH allows 10 sessions per connection by default (`MaxSessions`),
/// and a closed channel can take a moment to leave the server's count.
pub const CHANNELS_PER_CONNECTION: usize = 8;

/// What the probe found on the server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Probe {
    /// `uname -s` (`Linux` on OpenWrt).
    pub system: String,
    /// The login directory, from `pwd` before any `cd`.
    pub home: String,
    /// Tools found by `command -v`, plus `ls-full-time` when `ls` takes
    /// `--full-time`.
    pub tools: Vec<String>,
}

impl Probe {
    pub fn has(&self, tool: &str) -> bool {
        self.tools.iter().any(|t| t == tool)
    }
}

/// The tools the probe asks about. `scp`, `ls-full-time` and `find` are what
/// SCP mode cannot work without; the rest each enable one operation.
const PROBED_TOOLS: &[&str] = &[
    "scp",
    "find",
    "mkdir",
    "rm",
    "rmdir",
    "mv",
    "chmod",
    "touch",
    "sha256sum",
    "md5sum",
    "df",
    "dd",
    "head",
    "cat",
    "readlink",
];

/// The output of one command.
#[derive(Debug, Default)]
pub struct Output {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub status: u32,
}

impl Output {
    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).trim().to_string()
    }
}

/// SCP mode over an authenticated SSH handle.
pub struct ScpSession<H: Handler> {
    handle: Arc<TokioMutex<Handle<H>>>,
    /// Places for commands running at once on the connection, shared by
    /// every [`Self::worker`] of it.
    channels: Arc<Semaphore>,
    probe: Probe,
    /// The longest wait for the next bytes from the server.
    io_timeout: Duration,
    /// The longest wait for the server to take more bytes, or to confirm the
    /// ones it took: SFTP's, as a slow disk holds up either protocol the same.
    write_limit: Duration,
    /// Transfer rates in bytes per second, 0 for no limit.
    upload_limit_bps: Arc<AtomicU64>,
    download_limit_bps: Arc<AtomicU64>,
}

/// How many bytes a command may say during a send before the rest waits.
const SAID_LIMIT: usize = 64 * 1024;

/// How long a send may still take once the command has ended.
const LAST_SEND_LIMIT: Duration = Duration::from_millis(250);

/// Bytes from a channel's stdout, read a byte, a line or a length at a time.
struct Incoming {
    rx: mpsc::Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
    io_timeout: Duration,
}

impl Incoming {
    async fn fill(&mut self) -> Result<(), ProviderError> {
        while self.pos == self.buf.len() {
            let chunk = tokio::time::timeout(self.io_timeout, self.rx.recv())
                .await
                .map_err(|_| ProviderError::Timeout)?
                .ok_or_else(|| {
                    ProviderError::TransferFailed("the server closed the SCP channel".to_string())
                })?;
            self.buf = chunk;
            self.pos = 0;
        }
        Ok(())
    }

    async fn byte(&mut self) -> Result<u8, ProviderError> {
        self.fill().await?;
        let b = self.buf[self.pos];
        self.pos += 1;
        Ok(b)
    }

    /// The bytes up to the next newline, which is consumed and not returned.
    async fn line(&mut self) -> Result<Vec<u8>, ProviderError> {
        let mut line = Vec::new();
        loop {
            let b = self.byte().await?;
            if b == b'\n' {
                return Ok(line);
            }
            if line.len() == codec::MAX_LINE {
                return Err(ProviderError::ParseError(
                    "SCP protocol: line too long".to_string(),
                ));
            }
            line.push(b);
        }
    }

    /// Send all of `bytes` as [`send_all`] does, and stop as soon as the
    /// command ends: no room comes after that. What it says meanwhile is kept
    /// for the replies, and a refusal in it is the error of a send that fails.
    async fn send<W: AsyncWrite + Unpin>(
        &mut self,
        stdin: &mut W,
        bytes: &[u8],
        limit: Duration,
        path: &str,
    ) -> Result<(), ProviderError> {
        let sent = {
            let send = send_all(stdin, bytes, limit, path);
            tokio::pin!(send);
            loop {
                tokio::select! {
                    biased;
                    sent = &mut send => break sent,
                    chunk = self.rx.recv(), if self.buf.len() - self.pos < SAID_LIMIT => {
                        if let Some(chunk) = chunk {
                            self.keep(&chunk);
                            continue;
                        }
                        // The last bytes of a transfer that went well may
                        // still be on their way.
                        break tokio::time::timeout(LAST_SEND_LIMIT, send)
                            .await
                            .unwrap_or_else(|_| {
                                Err(ProviderError::TransferFailed(format!(
                                    "{path}: the command ended before it read its input"
                                )))
                            });
                    }
                }
            }
        };
        if sent.is_err() {
            while self.buf.len() - self.pos < SAID_LIMIT {
                let Ok(chunk) = self.rx.try_recv() else { break };
                self.keep(&chunk);
            }
            let said = &self.buf[self.pos..];
            if matches!(said.first(), Some(1 | 2)) && said.contains(&b'\n') {
                reply_ok(self.reply().await?, path)?;
            }
        }
        sent
    }

    /// Put `chunk` behind the bytes not read yet.
    fn keep(&mut self, chunk: &[u8]) {
        self.buf.drain(..self.pos);
        self.pos = 0;
        self.buf.extend_from_slice(chunk);
    }

    /// Exactly `n` bytes into `sink`, calling `progress` with the bytes so far
    /// and `n`, at no more than `limit_bps` (0 for no limit).
    async fn copy_to<W: AsyncWrite + Unpin>(
        &mut self,
        n: u64,
        sink: &mut W,
        progress: &mut (dyn FnMut(u64, u64) + Send),
        limit_bps: &AtomicU64,
    ) -> Result<(), ProviderError> {
        let mut done = 0u64;
        let start = Instant::now();
        while done < n {
            self.fill().await?;
            let avail = (self.buf.len() - self.pos) as u64;
            let take = avail.min(n - done) as usize;
            crate::transfer_dag::governor::global()
                .charge(
                    crate::transfer_dag::governor::TransferDirection::Download,
                    take as u64,
                )
                .await;
            sink.write_all(&self.buf[self.pos..self.pos + take])
                .await
                .map_err(|e| ProviderError::TransferFailed(format!("writing the download: {e}")))?;
            self.pos += take;
            done += take as u64;
            progress(done, n);
            crate::throttle_transfer(done, start.elapsed(), limit_bps.load(Ordering::Relaxed))
                .await;
        }
        Ok(())
    }

    /// The exit status, reading on past any stdout the server still sends:
    /// stdout is a bounded queue, and a full one would hold the status back.
    async fn exit_status(
        &mut self,
        exit_rx: &mut oneshot::Receiver<u32>,
    ) -> Result<u32, ProviderError> {
        let mut open = true;
        tokio::time::timeout(self.io_timeout, async {
            loop {
                tokio::select! {
                    status = &mut *exit_rx => {
                        return status.unwrap_or(crate::ssh_exec::EXIT_ABNORMAL);
                    }
                    chunk = self.rx.recv(), if open => open = chunk.is_some(),
                }
            }
        })
        .await
        .map_err(|_| ProviderError::Timeout)
    }

    /// One SCP status reply: `\0`, or `\1`/`\2` and a message line.
    async fn reply(&mut self) -> Result<Reply, ProviderError> {
        let status = self.byte().await?;
        if status == 0 {
            return Ok(Reply::Ok);
        }
        let message = self.line().await?;
        codec::reply(status, &message)
    }
}

/// The last component of `path`, which SCP carries on its `C` line.
fn basename(path: &str) -> Result<&str, ProviderError> {
    let name = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    codec::validate_name(name)?;
    Ok(name)
}

/// A failed command as the error the caller can act on.
// Kept as text (#1506 row 164): POSIX tools exit 1 for every refusal; the remote runs under LC_ALL=C, which pins the wording.
fn command_error(what: &str, path: &str, out: &Output) -> ProviderError {
    let msg = out.stderr_text();
    // `Permission denied` first: an unreadable operand can print both, and
    // the denial is the one the user can act on.
    if msg.contains("Permission denied") {
        ProviderError::PermissionDenied(format!("{what} {path}: {msg}"))
    } else if msg.contains("No such file or directory") {
        ProviderError::NotFound(path.to_string())
    } else if msg.contains("File exists") {
        ProviderError::AlreadyExists(path.to_string())
    } else if msg.contains("Directory not empty") {
        ProviderError::DirectoryNotEmpty(path.to_string())
    } else {
        ProviderError::ServerError(format!("{what} {path}: {msg} (exit status {})", out.status))
    }
}

/// Send all of `bytes`. A command that stopped reading must not hold the
/// transfer, so `limit` bounds each wait for the server to make room. It starts
/// again whenever the server does: a slow transfer that moves never runs out.
async fn send_all<W: AsyncWrite + Unpin>(
    stdin: &mut W,
    mut bytes: &[u8],
    limit: Duration,
    path: &str,
) -> Result<(), ProviderError> {
    while !bytes.is_empty() {
        let n = tokio::time::timeout(limit, stdin.write(bytes))
            .await
            .map_err(|_| ProviderError::Timeout)?
            .map_err(|e| ProviderError::TransferFailed(format!("{path}: {e}")))?;
        if n == 0 {
            return Err(ProviderError::TransferFailed(format!(
                "{path}: the server takes no more input"
            )));
        }
        bytes = &bytes[n..];
    }
    Ok(())
}

/// The error an SCP `\1` or `\2` message stands for.
fn refusal(message: &str, path: &str) -> ProviderError {
    if message.contains("Permission denied") {
        ProviderError::PermissionDenied(format!("{path}: {message}"))
    } else if message.contains("No such file or directory") {
        ProviderError::NotFound(path.to_string())
    } else if message.contains("Is a directory") {
        ProviderError::InvalidPath(format!("{path} is a directory"))
    } else {
        ProviderError::TransferFailed(format!("{path}: {message}"))
    }
}

/// Turns an SCP reply into the result of the step that asked for it.
fn reply_ok(reply: Reply, path: &str) -> Result<(), ProviderError> {
    match reply {
        Reply::Ok => Ok(()),
        Reply::Warning(m) | Reply::Fatal(m) => Err(refusal(&m, path)),
    }
}

impl<H> ScpSession<H>
where
    H: Handler<Error = russh::Error> + Send + Sync + 'static,
{
    /// Probe the server on `handle` and refuse it, naming what is missing,
    /// when it lacks what SCP mode needs.
    pub async fn open(
        handle: Arc<TokioMutex<Handle<H>>>,
        io_timeout: Duration,
    ) -> Result<Self, ProviderError> {
        let mut session = Self {
            handle,
            channels: Arc::new(Semaphore::new(CHANNELS_PER_CONNECTION)),
            probe: Probe::default(),
            io_timeout,
            write_limit: SFTP_WRITE_ACK_BOUND,
            upload_limit_bps: Arc::new(AtomicU64::new(0)),
            download_limit_bps: Arc::new(AtomicU64::new(0)),
        };
        let mut script = String::from(
            "printf 'system=%s\\0' \"$(uname -s)\"; printf 'home=%s\\0' \"$(pwd)\"; for t in",
        );
        for tool in PROBED_TOOLS {
            script.push(' ');
            script.push_str(tool);
        }
        script.push_str(
            "; do command -v \"$t\" >/dev/null 2>&1 && printf 'has=%s\\0' \"$t\"; done; \
             ls -land --full-time -- / >/dev/null 2>&1 && printf 'has=ls-full-time\\0'; \
             find / -mindepth 0 -maxdepth 0 -print0 >/dev/null 2>&1 && printf 'has=find-print0\\0'",
        );
        let out = session.run(script.as_bytes()).await?;
        for record in out.stdout.split(|&b| b == 0) {
            let record = String::from_utf8_lossy(record);
            if let Some(v) = record.strip_prefix("system=") {
                session.probe.system = v.to_string();
            } else if let Some(v) = record.strip_prefix("home=") {
                session.probe.home = v.to_string();
            } else if let Some(v) = record.strip_prefix("has=") {
                session.probe.tools.push(v.to_string());
            }
        }
        // A restricted account (`ForceCommand`, rssh, scponly, a menu shell)
        // runs nothing of the probe: say so, with the server's own words.
        if session.probe.system.is_empty() && session.probe.tools.is_empty() {
            let said = out.stderr_text();
            let said = said.lines().next().unwrap_or("").chars().take(200);
            let said: String = said.collect();
            return Err(ProviderError::NotSupported(if said.is_empty() {
                "the server ran no shell command for this account (a restricted shell or a \
                 forced command), so SCP mode cannot work"
                    .to_string()
            } else {
                format!(
                    "the server ran no shell command for this account (a restricted shell or \
                     a forced command), so SCP mode cannot work; it said: {said}"
                )
            }));
        }
        // `find` alone is not enough: the listing needs its `-mindepth`,
        // `-maxdepth` and `-print0`, which a minimal BusyBox may leave out.
        let missing: Vec<&str> = ["scp", "ls-full-time", "find-print0"]
            .into_iter()
            .filter(|t| !session.probe.has(t))
            .collect();
        if !missing.is_empty() {
            return Err(ProviderError::NotSupported(format!(
                "SCP mode needs {} on the server, which it lacks",
                missing.join(", ")
            )));
        }
        Ok(session)
    }

    pub fn probe(&self) -> &Probe {
        &self.probe
    }

    /// Start `command` on its own channel. The channel holds its place among
    /// the connection's [`CHANNELS_PER_CONNECTION`] until the session is
    /// dropped and the channel's close has been sent, so a command abandoned
    /// part way gives its place back only once the server lets go of it too.
    /// A session never starts a command while it holds another, so waiting
    /// for a place cannot deadlock.
    async fn exec(&self, command: &[u8]) -> Result<ExecSession, ProviderError> {
        let place = self
            .channels
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ProviderError::NotConnected)?;
        self.exec_in(place, command).await
    }

    /// [`exec`](Self::exec) in a place already taken.
    async fn exec_in(
        &self,
        place: tokio::sync::OwnedSemaphorePermit,
        command: &[u8],
    ) -> Result<ExecSession, ProviderError> {
        let mut exec = match ssh_exec(self.handle.clone(), command).await {
            Ok(exec) => exec,
            // A connection the server ended (an idle timeout, a restart) is
            // lost, so a caller may dial again; a channel refused on a live
            // connection is not.
            Err(e)
                if self.handle.lock().await.is_closed() || is_session_closed_error_message(&e) =>
            {
                return Err(ProviderError::ConnectionLost(e))
            }
            Err(e) => return Err(ProviderError::ConnectionFailed(e)),
        };
        exec.hold_until_closed(place);
        Ok(exec)
    }

    /// Whether the connection still answers, with a `:` on a channel of its
    /// own. When all [`CHANNELS_PER_CONNECTION`] are taken the connection is
    /// carrying commands, which is its traffic: the tick is skipped rather
    /// than queued behind them, so a keepalive never waits for a transfer.
    pub async fn keep_alive(&self) -> Result<(), ProviderError> {
        if self.handle.lock().await.is_closed() {
            return Err(ProviderError::ConnectionLost(
                "the SSH connection has ended".to_string(),
            ));
        }
        let Ok(place) = self.channels.clone().try_acquire_owned() else {
            return Ok(());
        };
        let exec = self.exec_in(place, b":").await?;
        let out = self.collect(exec, self.io_timeout).await?;
        if out.status != 0 {
            return Err(ProviderError::ConnectionLost(format!(
                "exit status {}",
                out.status
            )));
        }
        Ok(())
    }

    /// Run `command` under `LC_ALL=C` and collect its output. A command that
    /// prints more than [`MAX_OUTPUT`] is an error, never a silently cut
    /// result.
    pub async fn run(&self, command: &[u8]) -> Result<Output, ProviderError> {
        let mut full = b"LC_ALL=C; export LC_ALL; ".to_vec();
        full.extend_from_slice(command);
        let exec = self.exec(&full).await?;
        self.collect(exec, self.io_timeout).await
    }

    /// What a started command prints, and its exit status, waiting at most
    /// `limit` for each next part of it.
    async fn collect(
        &self,
        mut exec: ExecSession,
        limit: Duration,
    ) -> Result<Output, ProviderError> {
        let mut out = Output::default();
        let mut stderr_open = true;
        loop {
            let next = tokio::time::timeout(limit, async {
                tokio::select! {
                    chunk = exec.stdout_rx.recv() => (true, chunk),
                    chunk = exec.stderr_rx.recv(), if stderr_open => (false, chunk),
                }
            })
            .await
            .map_err(|_| ProviderError::Timeout)?;
            match next {
                (true, Some(chunk)) => {
                    if out.stdout.len() + chunk.len() > MAX_OUTPUT {
                        return Err(ProviderError::ServerError(format!(
                            "the command printed more than {} MiB",
                            MAX_OUTPUT / (1024 * 1024)
                        )));
                    }
                    out.stdout.extend_from_slice(&chunk);
                }
                (true, None) => break,
                (false, Some(chunk)) => {
                    if out.stderr.len() < codec::MAX_LINE {
                        out.stderr.extend_from_slice(&chunk);
                    }
                }
                (false, None) => stderr_open = false,
            }
        }
        while let Ok(chunk) = exec.stderr_rx.try_recv() {
            if out.stderr.len() < codec::MAX_LINE {
                out.stderr.extend_from_slice(&chunk);
            }
        }
        out.status = tokio::time::timeout(limit, &mut exec.exit_rx)
            .await
            .map_err(|_| ProviderError::Timeout)?
            .unwrap_or(crate::ssh_exec::EXIT_ABNORMAL);
        Ok(out)
    }

    /// `run` for a command that must succeed; its failure names `what` and
    /// `path`.
    async fn run_ok(
        &self,
        what: &str,
        path: &str,
        command: &[u8],
    ) -> Result<Output, ProviderError> {
        let out = self.run(command).await?;
        if out.status != 0 {
            return Err(command_error(what, path, &out));
        }
        Ok(out)
    }

    /// The entries of the folder `dir`, from `ls` and `find` in one exec plus
    /// one more for the names `ls` cannot carry ([`listing`]).
    pub async fn list(&self, dir: &str) -> Result<Vec<Entry>, ProviderError> {
        // `/.` lists the folder a symlink points to, not the link.
        let target = format!("{}/.", dir.trim_end_matches('/'));
        let q = shell_quote(&target)?;
        let script = format!(
            "ls -lan --full-time -- {q} || exit; printf '\\0'; \
             find {q} -mindepth 1 -maxdepth 1 -print0"
        );
        let out = self.run_ok("list", dir, script.as_bytes()).await?;
        // `ls` never prints a NUL, so the first one ends its part.
        let split = out.stdout.iter().position(|&b| b == 0).ok_or_else(|| {
            ProviderError::ParseError(format!("list {dir}: the listing has no separator"))
        })?;
        let (ls_out, find_out) = (&out.stdout[..split], &out.stdout[split + 1..]);
        let mut merged = listing::merge(find_out, ls_out);
        if !merged.unresolved.is_empty() {
            let resolved = self
                .resolve("list", dir, target.as_bytes(), &merged.unresolved, false)
                .await?;
            merged.entries.extend(resolved);
        }
        Ok(merged.entries)
    }

    /// The metadata of each of `names` in `dir`, symlinks followed with
    /// `follow`, from [`listing::resolve_script`] in batches of
    /// [`listing::resolve_batches`]. A name not there is left out; one the
    /// server could not read fails the whole call, except with `follow`,
    /// where a target that cannot be read is left out too.
    pub async fn resolve(
        &self,
        what: &str,
        shown: &str,
        dir: &[u8],
        names: &[Vec<u8>],
        follow: bool,
    ) -> Result<Vec<Entry>, ProviderError> {
        let mut entries = Vec::with_capacity(names.len());
        for run in listing::resolve_batches(dir, names, listing::RESOLVE_BUDGET)? {
            let batch = &names[run];
            let script = listing::resolve_script(dir, batch, follow)?;
            let out = self.run_ok(what, shown, &script).await?;
            entries.extend(listing::parse_resolved(batch, &out.stdout));
        }
        Ok(entries)
    }

    /// The metadata of `path` itself (a symlink is not followed).
    pub async fn stat(&self, path: &str) -> Result<listing::Meta, ProviderError> {
        let name = path.as_bytes().to_vec();
        let mut script = b"ls -land --full-time -- ".to_vec();
        script.extend_from_slice(&shell_quote_bytes(&name)?);
        let out = self.run_ok("stat", path, &script).await?;
        let mut chunk = out.stdout;
        chunk.push(0);
        listing::parse_resolved(&[name], &chunk)
            .pop()
            .map(|e| e.meta)
            .ok_or_else(|| ProviderError::ParseError(format!("stat {path}: unreadable ls line")))
    }

    /// The destination stored in a symlink, without following it. Remove
    /// only readlink's terminating newline, preserving newlines in the name.
    pub async fn read_link(&self, path: &str) -> Result<String, ProviderError> {
        let command = format!("readlink -- {}", shell_quote(path)?);
        let mut bytes = self
            .run_ok("readlink", path, command.as_bytes())
            .await?
            .stdout;
        if bytes.last() == Some(&b'\n') {
            bytes.pop();
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub async fn mkdir(&self, path: &str) -> Result<(), ProviderError> {
        let cmd = format!("mkdir -- {}", shell_quote(path)?);
        self.run_ok("mkdir", path, cmd.as_bytes()).await.map(drop)
    }

    pub async fn remove_file(&self, path: &str) -> Result<(), ProviderError> {
        // `-f` would hide a missing file; a directory is refused by `rm`.
        let cmd = format!("rm -- {}", shell_quote(path)?);
        self.run_ok("delete", path, cmd.as_bytes()).await.map(drop)
    }

    pub async fn remove_dir(&self, path: &str) -> Result<(), ProviderError> {
        let cmd = format!("rmdir -- {}", shell_quote(path)?);
        self.run_ok("rmdir", path, cmd.as_bytes()).await.map(drop)
    }

    pub async fn remove_dir_recursive(&self, path: &str) -> Result<(), ProviderError> {
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
            return Err(ProviderError::InvalidPath(format!(
                "refusing to remove {path:?} recursively"
            )));
        }
        let cmd = format!("rm -r -- {}", shell_quote(path)?);
        self.run_ok("rmdir -r", path, cmd.as_bytes())
            .await
            .map(drop)
    }

    /// Rename `from` to `to`, refusing a `to` that exists, as SFTP's rename
    /// does. `mv` alone would replace a file, and would move `from` inside
    /// `to` when that is a folder, both without a word: the check refuses
    /// both. A file that appears at `to` after the check is not replaced
    /// either: `mv -n` leaves `from` where it is, and `from` and `to` both
    /// being there, with no diagnostic but a `not replacing`, is the
    /// refusal. A skipped `mv -n` says nothing and exits 1 on GNU 9.4, 0 on
    /// GNU 9.7 and BusyBox (measured), so its status alone decides nothing;
    /// any other diagnostic is passed on with its status. What
    /// stays open is a folder created at `to` in that instant, which takes
    /// `from` inside it: the same window OpenSSH's `sftp-server` has when it
    /// renames a folder (it stats, then renames).
    pub async fn rename(&self, from: &str, to: &str) -> Result<(), ProviderError> {
        let (f, t) = (shell_quote(from)?, shell_quote(to)?);
        let cmd = format!(
            "if [ -e {t} ] || [ -L {t} ]; then echo 'mv: target: File exists' >&2; exit 1; fi; \
             err=$(mv -n -- {f} {t} 2>&1); rc=$?; \
             if [ -e {f} ] || [ -L {f} ]; then \
               if {{ [ -e {t} ] || [ -L {t} ]; }} && \
                  {{ [ -z \"$err\" ] || [ \"${{err#*not replacing}}\" != \"$err\" ]; }}; then \
                 echo 'mv: target: File exists' >&2; exit 1; \
               fi; \
               [ -n \"$err\" ] || err='mv: the source is still in place'; \
               [ \"$rc\" -ne 0 ] || rc=1; \
             fi; \
             [ -z \"$err\" ] || printf '%s\\n' \"$err\" >&2; exit \"$rc\""
        );
        self.run_ok("rename", to, cmd.as_bytes()).await.map(drop)
    }

    pub async fn chmod(&self, path: &str, mode: u32) -> Result<(), ProviderError> {
        let cmd = format!("chmod {:o} -- {}", mode & 0o7777, shell_quote(path)?);
        self.run_ok("chmod", path, cmd.as_bytes()).await.map(drop)
    }

    /// Write `size` bytes from `src` to the file `path` with `scp -t`,
    /// stamping `mtime` (seconds) when given. `progress` gets the bytes sent
    /// so far and `size`.
    pub async fn upload<R: AsyncRead + Unpin>(
        &self,
        path: &str,
        src: &mut R,
        size: u64,
        mode: u32,
        mtime: Option<u64>,
        progress: &mut (dyn FnMut(u64, u64) + Send),
    ) -> Result<(), ProviderError> {
        let name = basename(path)?;
        let flags = if mtime.is_some() { "-p -t" } else { "-t" };
        // A sink given a folder writes into it under the `C` line's name, so
        // an upload to `/x/dir` would land in `/x/dir/dir` and succeed. The
        // check runs in the same exec and refuses in the sink's own words.
        let p = shell_quote(path)?;
        let cmd = format!(
            "if [ -d {p} ]; then printf '\\001scp: Is a directory\\n'; exit 1; fi; \
             LC_ALL=C scp {flags} -- {p}"
        );
        let mut exec = self.exec(cmd.as_bytes()).await?;
        let mut incoming = Incoming {
            rx: std::mem::replace(&mut exec.stdout_rx, mpsc::channel(1).1),
            buf: Vec::new(),
            pos: 0,
            io_timeout: self.io_timeout,
        };
        let io = |e: std::io::Error| ProviderError::TransferFailed(format!("{path}: {e}"));
        // The sink speaks first: one status byte once it is ready.
        reply_ok(incoming.reply().await?, path)?;
        if let Some(mtime) = mtime {
            let line = codec::times_line(mtime, mtime);
            incoming
                .send(&mut exec.stdin, line.as_ref(), self.write_limit, path)
                .await?;
            reply_ok(incoming.reply().await?, path)?;
        }
        let line = codec::file_line(mode, size, name)?;
        incoming
            .send(&mut exec.stdin, line.as_ref(), self.write_limit, path)
            .await?;
        reply_ok(incoming.reply().await?, path)?;
        let mut buf = vec![0u8; UPLOAD_CHUNK];
        let mut sent = 0u64;
        let start = Instant::now();
        while sent < size {
            let want = (size - sent).min(UPLOAD_CHUNK as u64) as usize;
            let n = src.read(&mut buf[..want]).await.map_err(io)?;
            if n == 0 {
                // Closing the channel without the final status byte makes the
                // sink drop the partial file's success; nothing claims it.
                return Err(ProviderError::TransferFailed(format!(
                    "{path}: the source ended after {sent} of {size} bytes"
                )));
            }
            crate::transfer_dag::governor::global()
                .charge(
                    crate::transfer_dag::governor::TransferDirection::Upload,
                    n as u64,
                )
                .await;
            incoming
                .send(&mut exec.stdin, &buf[..n], self.write_limit, path)
                .await?;
            sent += n as u64;
            progress(sent, size);
            crate::throttle_transfer(
                sent,
                start.elapsed(),
                self.upload_limit_bps.load(Ordering::Relaxed),
            )
            .await;
        }
        incoming
            .send(&mut exec.stdin, &[0], self.write_limit, path)
            .await?;
        // The sink answers once it has written all that was still on its way.
        incoming.io_timeout = self.write_limit;
        reply_ok(incoming.reply().await?, path)?;
        exec.stdin.shutdown().await.map_err(io)?;
        let status = incoming.exit_status(&mut exec.exit_rx).await?;
        if status != 0 {
            return Err(ProviderError::TransferFailed(format!(
                "{path}: scp exited with status {status}"
            )));
        }
        Ok(())
    }

    /// Read the file `path` into `sink` with `scp -f`. Returns its size and
    /// the mtime the server sent; `progress` gets the bytes received and the
    /// size. The server's `C` line must name the file that was asked for
    /// (CVE-2019-6111).
    pub async fn download<W: AsyncWrite + Unpin>(
        &self,
        path: &str,
        sink: &mut W,
        progress: &mut (dyn FnMut(u64, u64) + Send),
    ) -> Result<(u64, Option<u64>), ProviderError> {
        let name = basename(path)?;
        let cmd = format!("LC_ALL=C scp -p -f -- {}", shell_quote(path)?);
        let mut exec = self.exec(cmd.as_bytes()).await?;
        let mut incoming = Incoming {
            rx: std::mem::replace(&mut exec.stdout_rx, mpsc::channel(1).1),
            buf: Vec::new(),
            pos: 0,
            io_timeout: self.io_timeout,
        };
        let io = |e: std::io::Error| ProviderError::TransferFailed(format!("{path}: {e}"));
        incoming
            .send(&mut exec.stdin, &[0], self.write_limit, path)
            .await?;
        let mut mtime = None;
        let size = loop {
            let first = incoming.byte().await?;
            if first == 1 || first == 2 {
                let message = incoming.line().await?;
                return Err(refusal(&String::from_utf8_lossy(&message), path));
            }
            let mut line = vec![first];
            line.extend_from_slice(&incoming.line().await?);
            match codec::parse_control(&line)? {
                Control::Times { mtime: m, .. } => mtime = Some(m),
                Control::File {
                    size, name: got, ..
                } => {
                    if got != name {
                        return Err(ProviderError::TransferFailed(format!(
                            "{path}: the server sent {got:?}, not the file asked for"
                        )));
                    }
                    break size;
                }
                Control::Dir { .. } | Control::EndDir => {
                    return Err(ProviderError::InvalidPath(format!("{path} is a directory")));
                }
            }
            incoming
                .send(&mut exec.stdin, &[0], self.write_limit, path)
                .await?;
        };
        incoming
            .send(&mut exec.stdin, &[0], self.write_limit, path)
            .await?;
        incoming
            .copy_to(size, sink, progress, &self.download_limit_bps)
            .await?;
        reply_ok(incoming.reply().await?, path)?;
        incoming
            .send(&mut exec.stdin, &[0], self.write_limit, path)
            .await?;
        sink.flush().await.map_err(io)?;
        exec.stdin.shutdown().await.map_err(io)?;
        let status = incoming.exit_status(&mut exec.exit_rx).await?;
        if status != 0 {
            return Err(ProviderError::TransferFailed(format!(
                "{path}: scp exited with status {status}"
            )));
        }
        Ok((size, mtime))
    }

    /// Pace the transfers that follow to these rates, in bytes per second
    /// (0 for no limit).
    pub fn set_speed_limits(&self, upload_bps: u64, download_bps: u64) {
        self.upload_limit_bps.store(upload_bps, Ordering::Relaxed);
        self.download_limit_bps
            .store(download_bps, Ordering::Relaxed);
    }

    /// A second session on the same connection, for a parallel transfer:
    /// every command opens its own exec channel, so sessions that share a
    /// handle run side by side. It keeps this session's probe and shares live rates.
    pub fn worker(&self) -> Self {
        Self {
            handle: self.handle.clone(),
            channels: self.channels.clone(),
            probe: self.probe.clone(),
            io_timeout: self.io_timeout,
            write_limit: self.write_limit,
            upload_limit_bps: Arc::clone(&self.upload_limit_bps),
            download_limit_bps: Arc::clone(&self.download_limit_bps),
        }
    }

    /// The metadata of what `path` names, a symlink followed.
    pub async fn stat_followed(&self, path: &str) -> Result<listing::Meta, ProviderError> {
        let name = path.as_bytes().to_vec();
        let mut script = b"ls -lanLd --full-time -- ".to_vec();
        script.extend_from_slice(&shell_quote_bytes(&name)?);
        let out = self.run_ok("stat", path, &script).await?;
        let mut chunk = out.stdout;
        chunk.push(0);
        listing::parse_resolved(&[name], &chunk)
            .pop()
            .map(|e| e.meta)
            .ok_or_else(|| ProviderError::ParseError(format!("stat {path}: unreadable ls line")))
    }

    /// The metadata of each of the absolute `paths` (symlinks not
    /// followed), in the batches of [`listing::resolve_batches`]. A path
    /// gone in the meantime is left out; one the server could not read is
    /// an error, so a search never comes back short without saying so.
    pub async fn stat_many(&self, paths: &[Vec<u8>]) -> Result<Vec<Entry>, ProviderError> {
        // `resolve_script` joins a folder and a name: the root and each
        // absolute path without its first `/`.
        let relative: Vec<Vec<u8>> = paths
            .iter()
            .map(|p| p.strip_prefix(b"/").unwrap_or(p).to_vec())
            .collect();
        let mut entries = Vec::with_capacity(paths.len());
        for run in listing::resolve_batches(b"/", &relative, listing::RESOLVE_BUDGET)? {
            let script = listing::resolve_script(b"/", &relative[run.clone()], false)?;
            let batch = &paths[run];
            let shown = String::from_utf8_lossy(&batch[0]).into_owned();
            let out = self.run_ok("stat", &shown, &script).await?;
            entries.extend(listing::parse_resolved(batch, &out.stdout));
        }
        Ok(entries)
    }

    /// Put `from` in place of `to`. For a file that is `mv -f`, one
    /// `rename(2)` when the two are in one file system (callers stage the
    /// file in the target's own folder): there is no moment without a file
    /// at `to`. A folder replaces only an empty folder, as `rename(2)` does,
    /// and a file only a file or a symlink ([`refuse_replace_across_types`]).
    /// A symlink at `to` is replaced itself, never followed.
    ///
    /// Nothing at `to` is removed beforehand: a replace that fails (a source
    /// gone, a folder moved into itself, a full folder) leaves `to` as it
    /// was. Where `to` is a folder, or a link to one, plain `mv` would move
    /// `from` inside it, so `mv -T` treats `to` as the name itself. GNU then
    /// replaces a link to a folder; BusyBox refuses it with "is a directory"
    /// and leaves the link (both measured).
    ///
    /// [`refuse_replace_across_types`]: crate::providers::refuse_replace_across_types
    pub async fn replace(&self, from: &str, to: &str) -> Result<(), ProviderError> {
        let (f, t) = (shell_quote(from)?, shell_quote(to)?);
        let cmd = format!(
            "if [ -d {f} ] && [ ! -L {f} ]; then fd=1; else fd=0; fi; \
             if [ -e {t} ] || [ -L {t} ]; then \
               if [ -d {t} ] && [ ! -L {t} ]; then td=1; else td=0; fi; \
               if [ \"$fd\" != \"$td\" ]; then printf '{ACROSS} %s %s\\n' \"$fd\" \"$td\" >&2; exit 3; fi; \
             fi; \
             if [ -d {t} ]; then mv -fT -- {f} {t}; else mv -f -- {f} {t}; fi"
        );
        let out = self.run(cmd.as_bytes()).await?;
        if out.status == 0 {
            return Ok(());
        }
        let said = out.stderr_text();
        if let Some(kinds) = said.strip_prefix(ACROSS) {
            let mut kinds = kinds.split_whitespace();
            let source_is_dir = kinds.next() == Some("1");
            let occupant_is_dir = kinds.next() == Some("1");
            crate::providers::refuse_replace_across_types(to, source_is_dir, occupant_is_dir)?;
        }
        Err(command_error("replace", from, &out))
    }

    /// The space of the file system holding `path`: total, used and
    /// available bytes, from `df -Pk` (POSIX format: one line per file
    /// system, 1024-byte blocks).
    pub async fn disk_space(&self, path: &str) -> Result<(u64, u64, u64), ProviderError> {
        let cmd = format!("df -Pk -- {}", shell_quote(path)?);
        let out = self.run_ok("df", path, cmd.as_bytes()).await?;
        parse_df(&out.stdout)
            .ok_or_else(|| ProviderError::ParseError(format!("df {path}: unreadable output")))
    }

    /// The bytes of the file `path` from `offset` into `sink`: `len` of
    /// them, or all to its end when `len` is `None`. Returns how many came.
    /// `dd` with `count=0` only moves the descriptor the group shares, by
    /// `lseek` on a regular file, and `head` or `cat` reads on from there, so
    /// no byte before `offset` is read (measured on BusyBox 1.36.1 and GNU).
    /// `progress` gets the bytes so far.
    pub async fn read_at<W: AsyncWrite + Unpin>(
        &self,
        path: &str,
        offset: u64,
        len: Option<u64>,
        sink: &mut W,
        progress: &mut (dyn FnMut(u64) + Send),
    ) -> Result<u64, ProviderError> {
        let rest = match len {
            Some(n) => format!("head -c {n}"),
            None => "cat".to_string(),
        };
        let cmd = format!(
            "LC_ALL=C; export LC_ALL; {{ dd bs=1 skip={offset} count=0 2>/dev/null || exit 1; {rest}; }} < {}",
            shell_quote(path)?
        );
        let mut exec = self.exec(cmd.as_bytes()).await?;
        let io = |e: std::io::Error| ProviderError::TransferFailed(format!("{path}: {e}"));
        let start = Instant::now();
        let mut done = 0u64;
        let mut stderr = Vec::new();
        let mut stderr_open = true;
        loop {
            let next = tokio::time::timeout(self.io_timeout, async {
                tokio::select! {
                    chunk = exec.stdout_rx.recv() => (true, chunk),
                    chunk = exec.stderr_rx.recv(), if stderr_open => (false, chunk),
                }
            })
            .await
            .map_err(|_| ProviderError::Timeout)?;
            match next {
                (true, Some(chunk)) => {
                    let next = done.checked_add(chunk.len() as u64).ok_or_else(|| {
                        ProviderError::TransferFailed(format!("{path}: range size overflow"))
                    })?;
                    if len.is_some_and(|len| next > len) {
                        return Err(ProviderError::TransferFailed(format!(
                            "{path}: the server exceeded the requested range"
                        )));
                    }
                    // Bounded reads are charged by the segmented engine; only
                    // an unbounded resume is a sequential download here.
                    if len.is_none() {
                        crate::transfer_dag::governor::global()
                            .charge(
                                crate::transfer_dag::governor::TransferDirection::Download,
                                chunk.len() as u64,
                            )
                            .await;
                    }
                    sink.write_all(&chunk).await.map_err(io)?;
                    done = next;
                    progress(done);
                    crate::throttle_transfer(
                        done,
                        start.elapsed(),
                        self.download_limit_bps.load(Ordering::Relaxed),
                    )
                    .await;
                }
                (true, None) => break,
                (false, Some(chunk)) => {
                    if stderr.len() < codec::MAX_LINE {
                        stderr.extend_from_slice(&chunk);
                    }
                }
                (false, None) => stderr_open = false,
            }
        }
        sink.flush().await.map_err(io)?;
        while let Ok(chunk) = exec.stderr_rx.try_recv() {
            if stderr.len() < codec::MAX_LINE {
                stderr.extend_from_slice(&chunk);
            }
        }
        let status = tokio::time::timeout(self.io_timeout, &mut exec.exit_rx)
            .await
            .map_err(|_| ProviderError::Timeout)?
            .unwrap_or(crate::ssh_exec::EXIT_ABNORMAL);
        if status != 0 {
            let out = Output {
                stdout: Vec::new(),
                stderr,
                status,
            };
            return Err(command_error("read", path, &out));
        }
        if len.is_some_and(|len| done != len) {
            return Err(ProviderError::TransferFailed(format!(
                "{path}: short range: received {done} bytes, expected {}",
                len.unwrap()
            )));
        }
        Ok(done)
    }

    /// Append `len` bytes from `src` to the existing file `path` with
    /// `cat >>`; `progress` gets the bytes sent so far and `len`.
    pub async fn append<R: AsyncRead + Unpin>(
        &self,
        path: &str,
        src: &mut R,
        len: u64,
        progress: &mut (dyn FnMut(u64, u64) + Send),
    ) -> Result<(), ProviderError> {
        let p = shell_quote(path)?;
        let cmd = format!(
            "LC_ALL=C; export LC_ALL; \
             [ -f {p} ] || {{ echo 'append: No such file or directory' >&2; exit 1; }}; \
             cat >> {p}"
        );
        let mut exec = self.exec(cmd.as_bytes()).await?;
        let io = |e: std::io::Error| ProviderError::TransferFailed(format!("{path}: {e}"));
        let start = Instant::now();
        let mut buf = vec![0u8; UPLOAD_CHUNK];
        let mut sent = 0u64;
        while sent < len {
            let want = (len - sent).min(UPLOAD_CHUNK as u64) as usize;
            let n = src.read(&mut buf[..want]).await.map_err(io)?;
            if n == 0 {
                return Err(ProviderError::TransferFailed(format!(
                    "{path}: the source ended after {sent} of {len} bytes"
                )));
            }
            crate::transfer_dag::governor::global()
                .charge(
                    crate::transfer_dag::governor::TransferDirection::Upload,
                    n as u64,
                )
                .await;
            // A `cat` that has already exited (the file was missing), or that
            // the server refused to run, makes no more room for its input. It
            // prints nothing, so the end of its output tells; its own message,
            // below, says why.
            let taken = {
                let send = send_all(&mut exec.stdin, &buf[..n], self.write_limit, path);
                tokio::pin!(send);
                loop {
                    tokio::select! {
                        biased;
                        sent = &mut send => break sent,
                        chunk = exec.stdout_rx.recv() => if chunk.is_none() {
                            break Err(ProviderError::TransferFailed(format!(
                                "{path}: the command ended"
                            )));
                        },
                    }
                }
            };
            match taken {
                Ok(()) => {}
                Err(ProviderError::Timeout) => return Err(ProviderError::Timeout),
                Err(_) => break,
            }
            sent += n as u64;
            progress(sent, len);
            crate::throttle_transfer(
                sent,
                start.elapsed(),
                self.upload_limit_bps.load(Ordering::Relaxed),
            )
            .await;
        }
        let _ = exec.stdin.shutdown().await;
        // `cat` ends once it has written all that was still on its way.
        let out = self.collect(exec, self.write_limit).await?;
        if out.status != 0 {
            return Err(command_error("append", path, &out));
        }
        if sent < len {
            return Err(ProviderError::TransferFailed(format!(
                "{path}: the server stopped reading after {sent} of {len} bytes"
            )));
        }
        Ok(())
    }

    /// The paths below the folder `root` whose last component `keep`
    /// accepts, in `find` order, at most `limit` of them. `find -H` follows
    /// the root itself if it is a symlink, never links below it, so a link
    /// back up the tree is never walked; a folder
    /// it cannot read is skipped, as SFTP's search skips one. Reading stops
    /// at `limit`, and dropping the channel ends `find`.
    ///
    /// `root` itself fails as [`Self::list`] of it fails, as over SFTP: a
    /// folder that is not there or cannot be read is an error, not a search
    /// with no matches.
    pub async fn find_paths(
        &self,
        root: &str,
        keep: &mut (dyn FnMut(&[u8]) -> bool + Send),
        limit: usize,
    ) -> Result<Vec<Vec<u8>>, ProviderError> {
        let folder = shell_quote(&format!("{}/.", root.trim_end_matches('/')))?;
        self.run_ok(
            "list",
            root,
            format!("ls -lan -- {folder} >/dev/null").as_bytes(),
        )
        .await?;
        let cmd = find_command(root)?;
        let mut exec = self.exec(cmd.as_bytes()).await?;
        let mut found = Vec::new();
        let mut pending: Vec<u8> = Vec::new();
        while let Some(chunk) = tokio::time::timeout(self.io_timeout, exec.stdout_rx.recv())
            .await
            .map_err(|_| ProviderError::Timeout)?
        {
            pending.extend_from_slice(&chunk);
            let mut consumed = 0;
            while let Some(at) = pending[consumed..].iter().position(|&b| b == 0) {
                let path = &pending[consumed..consumed + at];
                let name = path.rsplit(|&b| b == b'/').next().unwrap_or(path);
                if keep(name) {
                    found.push(path.to_vec());
                    if found.len() >= limit {
                        return Ok(found);
                    }
                }
                consumed += at + 1;
            }
            pending.drain(..consumed);
            if pending.len() > MAX_PATH_BYTES {
                return Err(ProviderError::ParseError(format!(
                    "find {root}: a path longer than {MAX_PATH_BYTES} bytes"
                )));
            }
        }
        // Not 0: the server refused the command, or `find` did not run to its
        // end.
        let status = tokio::time::timeout(self.io_timeout, &mut exec.exit_rx)
            .await
            .map_err(|_| ProviderError::Timeout)?
            .unwrap_or(crate::ssh_exec::EXIT_ABNORMAL);
        if status != 0 {
            return Err(ProviderError::ServerError(format!(
                "search {root}: the server did not run it to the end (exit status {status})"
            )));
        }
        Ok(found)
    }
}

/// The command of [`ScpSession::find_paths`]. `find` exits with 1 when it had
/// to skip something, a folder it cannot read, and the search goes on without
/// it. Any other failure (no such tool, killed part way) is the command's own.
fn find_command(root: &str) -> Result<String, ProviderError> {
    Ok(format!(
        "LC_ALL=C; export LC_ALL; find -H {} -mindepth 1 -print0 2>/dev/null; \
         s=$?; [ $s -le 1 ] || exit $s",
        shell_quote(root)?
    ))
}

/// The marker the replace script prints when `from` and `to` are of two
/// kinds, followed by `1` or `0` for "is a folder" of each.
const ACROSS: &str = "aeroftp-replace-across";

/// Longer than any path a Linux kernel accepts (PATH_MAX is 4096).
const MAX_PATH_BYTES: usize = 64 * 1024;

/// Total, used and available bytes from `df -Pk` output. The numbers are
/// the three fields before the first one ending in `%`, which keeps a file
/// system or a mount point with a space in its name readable.
///
/// Used is the total less what the user can still write, as SFTP's statvfs
/// gives it: `df`'s own Used leaves out the blocks reserved for root (5% of
/// an ext4 volume), which would otherwise read as free.
fn parse_df(stdout: &[u8]) -> Option<(u64, u64, u64)> {
    let text = String::from_utf8_lossy(stdout);
    let line = text.lines().rev().find(|l| !l.trim().is_empty())?;
    let fields: Vec<&str> = line.split_whitespace().collect();
    let at = fields
        .iter()
        .enumerate()
        .skip(3)
        .find(|(_, f)| f.ends_with('%'))
        .map(|(i, _)| i)?;
    let num = |i: usize| {
        fields[i]
            .parse::<u64>()
            .ok()
            .map(|k| k.saturating_mul(1024))
    };
    let (total, available) = (num(at - 3)?, num(at - 1)?);
    // Used is still read, so a line that is not df's is refused.
    num(at - 2)?;
    Some((total, total.saturating_sub(available), available))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct AnyHost;

    impl Handler for AnyHost {
        type Error = russh::Error;
        async fn check_server_key(
            &mut self,
            _key: &russh::keys::PublicKeyOrCertificate,
        ) -> Result<bool, Self::Error> {
            Ok(true)
        }
    }

    /// Runs the check of the folder; answers `find` with two paths and an
    /// exit status, or, with `None`, refuses it.
    #[derive(Clone, Copy)]
    struct Finds(Option<u32>);

    impl russh::server::Handler for Finds {
        type Error = russh::Error;

        async fn auth_none(&mut self, _user: &str) -> Result<russh::server::Auth, Self::Error> {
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
            data: &[u8],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            let is_find = String::from_utf8_lossy(data).contains("find -H");
            let status = match (is_find, self.0) {
                (false, _) => 0,
                (true, Some(status)) => status,
                (true, None) => return session.channel_failure(channel),
            };
            session.channel_success(channel)?;
            if is_find {
                session.data(channel, b"/d/a.txt\0/d/b.txt\0".to_vec())?;
            }
            session.exit_status_request(channel, status)?;
            session.eof(channel)?;
            session.close(channel)
        }
    }

    /// A session with `server`, which first makes `window_size` bytes of room
    /// for a command's input.
    async fn session_with<S>(
        server: S,
        window_size: u32,
        io_timeout: Duration,
        write_limit: Duration,
    ) -> ScpSession<AnyHost>
    where
        S: russh::server::Handler<Error = russh::Error> + Send + 'static,
    {
        let host_key =
            russh::keys::PrivateKey::random(&mut rand_010::rng(), russh::keys::Algorithm::Ed25519)
                .unwrap();
        let config = Arc::new({
            let mut config = russh::server::Config::default();
            config.keys = vec![host_key];
            config.window_size = window_size;
            config
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            if let Ok(running) = russh::server::run_stream(config, stream, server).await {
                let _ = running.await;
            }
        });
        let mut client =
            russh::client::connect(Arc::new(russh::client::Config::default()), address, AnyHost)
                .await
                .unwrap();
        client.authenticate_none("any").await.unwrap();
        ScpSession {
            handle: Arc::new(TokioMutex::new(client)),
            channels: Arc::new(Semaphore::new(CHANNELS_PER_CONNECTION)),
            probe: Probe::default(),
            io_timeout,
            write_limit,
            upload_limit_bps: Arc::new(AtomicU64::new(0)),
            download_limit_bps: Arc::new(AtomicU64::new(0)),
        }
    }

    /// The search of `/d` on such a server, at most `limit` paths.
    async fn search(server: Finds, limit: usize) -> Result<Vec<Vec<u8>>, ProviderError> {
        let session = session_with(
            server,
            2_097_152,
            Duration::from_secs(20),
            Duration::from_secs(20),
        )
        .await;
        session.find_paths("/d", &mut |_| true, limit).await
    }

    /// A server that runs the check of the folder and then refuses `find`,
    /// or ends it early, is an error and never a search with no matches.
    #[tokio::test]
    async fn a_search_the_server_does_not_run_is_an_error() {
        for server in [Finds(None), Finds(Some(137))] {
            let error = search(server, 500).await.unwrap_err();
            assert!(matches!(error, ProviderError::ServerError(_)), "{error}");
        }
    }

    /// The command itself, in a real shell: a folder `find` cannot read is
    /// skipped, a `find` that is missing or killed is a failure.
    #[cfg(unix)]
    #[test]
    fn the_search_command_reports_a_find_that_did_not_finish() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("it's.txt"), b"").unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let command = find_command(dir.path().to_str().unwrap()).unwrap();
        let run = |before: &str| {
            std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(format!("{before}{command}"))
                .output()
                .unwrap()
        };
        let real = run("");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(real.status.code(), Some(0));
        assert_eq!(real.stdout.split(|&b| b == 0).count(), 3, "two paths");
        for (find, status) in [
            ("find() { return 1; }; ", 0),
            ("find() { return 137; }; ", 137),
            ("PATH=/nonexistent; ", 127),
        ] {
            assert_eq!(run(find).status.code(), Some(status), "{find}");
        }
    }

    /// The status counts only for a search read to its end.
    #[tokio::test]
    async fn a_search_returns_its_paths_and_stops_at_the_limit() {
        assert_eq!(
            search(Finds(Some(0)), 500).await.unwrap(),
            [b"/d/a.txt".to_vec(), b"/d/b.txt".to_vec()]
        );
        assert_eq!(
            search(Finds(Some(137)), 1).await.unwrap(),
            [b"/d/a.txt".to_vec()]
        );
    }

    #[test]
    fn free_space_leaves_out_the_blocks_reserved_for_root() {
        // A 1 000 000 KiB ext4 volume, 50 000 KiB reserved: df's Used and
        // Available add up to 950 000.
        let out = b"Filesystem     1024-blocks   Used Available Capacity Mounted on\n\
                    /dev/sda1          1000000 800000    150000      85% /srv/my files\n";
        let (total, used, free) = parse_df(out).unwrap();
        assert_eq!((total, free), (1_000_000 * 1024, 150_000 * 1024));
        assert_eq!(used, total - free, "the reserve is not free to this user");
        assert!(parse_df(b"Filesystem 1024-blocks Used\n").is_none());
    }

    /// Refuses the command, or runs it and reads none of its input.
    #[derive(Clone, Copy, Default)]
    struct ReadsNothing {
        refuses: bool,
        /// What the command says before it ends, if it does.
        last_words: Option<&'static str>,
    }

    impl russh::server::Handler for ReadsNothing {
        type Error = russh::Error;

        async fn auth_none(&mut self, _user: &str) -> Result<russh::server::Auth, Self::Error> {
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
            if self.refuses {
                return session.channel_failure(channel);
            }
            session.channel_success(channel)?;
            // The sink's "ready".
            session.data(channel, vec![0])?;
            if let Some(words) = self.last_words {
                session.data(channel, words.as_bytes().to_vec())?;
                session.exit_status_request(channel, 1)?;
                session.eof(channel)?;
                session.close(channel)?;
            }
            Ok(())
        }
    }

    /// No transfer outlasts the write limit on a server that stops making room
    /// for its input.
    #[tokio::test]
    async fn a_transfer_the_server_makes_no_room_for_ends_at_the_write_limit() {
        let session = session_with(
            ReadsNothing::default(),
            0,
            Duration::from_secs(60),
            Duration::from_millis(300),
        )
        .await;
        let bytes = [7u8; 100];
        for transfer in ["upload", "append", "download"] {
            let result = tokio::time::timeout(Duration::from_secs(20), async {
                match transfer {
                    "upload" => {
                        let mut src = &bytes[..];
                        session
                            .upload("/d/f", &mut src, 100, 0o644, None, &mut |_, _| {})
                            .await
                    }
                    "append" => {
                        let mut src = &bytes[..];
                        session.append("/d/f", &mut src, 100, &mut |_, _| {}).await
                    }
                    _ => session
                        .download("/d/f", &mut Vec::new(), &mut |_, _| {})
                        .await
                        .map(drop),
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{transfer} hangs"));
            assert!(
                matches!(result, Err(ProviderError::Timeout)),
                "{transfer}: {result:?}"
            );
        }
    }

    /// A refused append is reported at once, not after the write limit.
    #[tokio::test]
    async fn a_refused_append_does_not_wait_for_room() {
        let session = session_with(
            ReadsNothing {
                refuses: true,
                ..Default::default()
            },
            0,
            Duration::from_secs(60),
            Duration::from_secs(60),
        )
        .await;
        let bytes = [7u8; 100];
        let mut src = &bytes[..];
        let error = tokio::time::timeout(
            Duration::from_secs(20),
            session.append("/d/f", &mut src, 100, &mut |_, _| {}),
        )
        .await
        .expect("the refusal ends the write")
        .unwrap_err();
        assert!(matches!(error, ProviderError::ServerError(_)), "{error}");
    }

    /// An `scp` that ends before it read its input is reported at once, with
    /// the reason it gave.
    #[tokio::test]
    async fn a_transfer_whose_scp_ends_does_not_wait_for_room() {
        let full = "\u{1}scp: /d/f: No space left on device\n";
        for (transfer, last_words, expected) in [
            ("upload", full, "No space left on device"),
            ("upload", "", "the command ended"),
            ("download", "", "the command ended"),
        ] {
            let session = session_with(
                ReadsNothing {
                    last_words: Some(last_words),
                    ..Default::default()
                },
                0,
                Duration::from_secs(60),
                Duration::from_secs(60),
            )
            .await;
            let error = tokio::time::timeout(Duration::from_secs(20), async {
                if transfer == "download" {
                    return session
                        .download("/d/f", &mut Vec::new(), &mut |_, _| {})
                        .await
                        .map(drop);
                }
                let mut src = &[7u8; 100][..];
                session
                    .upload("/d/f", &mut src, 100, 0o644, None, &mut |_, _| {})
                    .await
            })
            .await
            .unwrap_or_else(|_| panic!("{transfer} hangs: {expected}"))
            .unwrap_err();
            assert!(error.to_string().contains(expected), "{transfer}: {error}");
        }
    }

    /// Reads its input as a slow disk takes it, and ends with it.
    struct ReadsSlowly;

    const SLOW_READ: Duration = Duration::from_millis(150);

    impl russh::server::Handler for ReadsSlowly {
        type Error = russh::Error;

        async fn auth_none(&mut self, _user: &str) -> Result<russh::server::Auth, Self::Error> {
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
            session.channel_success(channel)
        }

        async fn data(
            &mut self,
            _channel: russh::ChannelId,
            _data: &[u8],
            _session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            tokio::time::sleep(SLOW_READ).await;
            Ok(())
        }

        async fn channel_eof(
            &mut self,
            channel: russh::ChannelId,
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            session.exit_status_request(channel, 0)?;
            session.eof(channel)?;
            session.close(channel)
        }
    }

    /// The write limit counts from the last progress, not from the start, and
    /// the shorter I/O timeout does not apply to a server busy writing.
    #[tokio::test]
    async fn a_slow_upload_that_moves_never_times_out() {
        let write_limit = SLOW_READ * 10;
        let session = session_with(ReadsSlowly, 1_000, SLOW_READ / 3, write_limit).await;
        let bytes = [7u8; 16_000];
        let mut src = &bytes[..];
        let started = Instant::now();
        session
            .append("/d/f", &mut src, 16_000, &mut |_, _| {})
            .await
            .expect("slow, but moving");
        assert!(started.elapsed() > write_limit, "{:?}", started.elapsed());
    }
}
