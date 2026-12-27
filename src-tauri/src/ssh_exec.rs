//! SSH remote exec primitive.
//!
//! Opens a new SSH session channel on an existing, authenticated [`russh::client::Handle`]
//! and requests execution of an arbitrary command (RFC 4254 §6.5). Returns an [`ExecSession`]
//! exposing raw stdin / stdout / stderr streams plus a oneshot receiver for the remote exit
//! status.
//!
//! Unlike `ssh_shell.rs`, this module does **not** allocate a PTY. Streams are byte-pipes,
//! safe for binary protocols such as `rsync --server`.
//!
//! # Design
//! - `handle` is shared via `Arc<TokioMutex<Handle<H>>>` (see `providers::sftp::SharedSshHandle`)
//!   so that an active SFTP session can spin up additional exec channels without
//!   re-authenticating.
//! - The channel is split into read/write halves. A detached reader task drains
//!   `ChannelMsg::Data` into a bounded mpsc for stdout and `ChannelMsg::ExtendedData { ext: 1 }`
//!   into a bounded mpsc for stderr. Exit status is delivered over a oneshot. A full
//!   stdout queue stops the reader, and russh then gives the server no more window, so it
//!   waits for a slow consumer instead of the client buffering the stream; stderr past
//!   its queue is dropped, never waited on.
//! - stdin is a `'static` `AsyncWrite` obtained from the write half (russh clones the
//!   underlying mpsc sender, so detached use is safe).
//! - When [`ExecSession`] is dropped the reader task is aborted and the channel is closed
//!   (`CHANNEL_CLOSE`), so a command abandoned part way (an error, a cap, a cancel) does
//!   not keep its channel open on the server. A split channel has no close of its own on
//!   drop (russh installs one only in `into_stream`); a close for a channel the server
//!   already closed is a no-op in russh, and channel ids are not reused while one is open.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// Foundations module for Fase 1 delta sync. Public API is consumed by
// `rsync_over_ssh::probe_rsync` and future AI agent tools (server_exec).
// Items appear "never used" until T1.5 Part B wires the delta-sync branch
// in `sync.rs`: remove this allow when that integration lands.
#![allow(dead_code)]

use russh::client::{Handle, Handler};
use russh::ChannelMsg;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWrite;
use tokio::sync::{mpsc, oneshot, Mutex as TokioMutex};
use tokio::time::Instant;

/// Handle to a running remote command.
///
/// Drop to tear down: the inner reader task is aborted and the channel is closed, which
/// ends the remote command whether or not it read its input to the end.
pub struct ExecSession {
    pub stdin: Box<dyn AsyncWrite + Send + Unpin>,
    pub stdout_rx: mpsc::Receiver<Vec<u8>>,
    pub stderr_rx: mpsc::Receiver<Vec<u8>>,
    pub exit_rx: oneshot::Receiver<u32>,
    _reader: ReaderGuard,
    close: CloseOnDrop,
}

impl ExecSession {
    /// Keep `item` until the channel's close has been sent: a caller's place
    /// for the channel among a connection's limited channels goes back only
    /// once the server has been told the channel is gone.
    pub fn hold_until_closed<T: Send + 'static>(&mut self, item: T) {
        self.close.held.push(Box::new(item));
    }
}

/// Closes the channel on drop, then lets go of what was held until then.
struct CloseOnDrop {
    half: Option<russh::ChannelWriteHalf<russh::client::Msg>>,
    held: Vec<Box<dyn Send>>,
}

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        let Some(half) = self.half.take() else { return };
        let held = std::mem::take(&mut self.held);
        // Best effort, as russh's own close on drop: outside a runtime there
        // is no connection left to tell.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = half.close().await;
                drop(held);
            });
        }
    }
}

/// RAII guard that aborts the reader task when the session is dropped.
struct ReaderGuard(tokio::task::JoinHandle<()>);

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Sentinel value used when the remote exits without sending an ExitStatus message.
/// Chosen to match the de-facto convention used by OpenSSH clients when the channel
/// is torn down abnormally.
pub const EXIT_ABNORMAL: u32 = 255;

/// Loop-control decision derived from a channel message.
///
/// Factored out of the async reader so the `Eof` / `Close` /
/// late-`ExitStatus` ordering (the part that must never regress) is
/// deterministically unit-testable without a live SSH channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReaderControl {
    /// Keep reading with the normal unbounded wait.
    Continue,
    /// `Eof` observed: keep reading (a late `ExitStatus` may still arrive
    /// before `Close`) but bound subsequent waits.
    Drain,
    /// Channel definitively closed: stop the reader.
    Stop,
}

/// Tracks the authoritative remote exit across the reader's lifetime.
///
/// The first `ExitStatus` wins; `ExitSignal` maps to [`EXIT_ABNORMAL`]; if
/// the channel ends without either, [`resolve`](Self::resolve) yields
/// [`EXIT_ABNORMAL`] (the genuine-abnormal contract). This mirrors the
/// previous take-once `oneshot` semantics, decoupled from the I/O loop.
#[derive(Debug, Default)]
struct ExitTracker {
    code: Option<u32>,
}

impl ExitTracker {
    /// Fold one channel message; returns what the reader loop should do.
    /// Payload (stdout/stderr) forwarding stays in the async loop so this
    /// is pure and side-effect free.
    fn observe(&mut self, msg: &ChannelMsg) -> ReaderControl {
        match msg {
            ChannelMsg::ExitStatus { exit_status } => {
                self.code.get_or_insert(*exit_status);
                ReaderControl::Continue
            }
            ChannelMsg::ExitSignal { .. } => {
                self.code.get_or_insert(EXIT_ABNORMAL);
                ReaderControl::Continue
            }
            ChannelMsg::Eof => ReaderControl::Drain,
            ChannelMsg::Close => ReaderControl::Stop,
            // The exec request is the only one sent on this channel with a
            // reply wanted, so a failure is the server refusing to run the
            // command at all (a hosted SFTP-only service, a `ForceCommand`).
            // Nothing will follow: such a server keeps the channel open and
            // sends no `Eof` or `Close`, so waiting on would hang the caller
            // for good (seen on Dosya SFTP: `hashsum` never returned).
            ChannelMsg::Failure => ReaderControl::Stop,
            // Data / ExtendedData / window adjustments / etc. are inert for
            // exit accounting (their payloads are handled by the loop).
            _ => ReaderControl::Continue,
        }
    }

    /// Whether an authoritative status/signal has already been observed.
    fn is_resolved(&self) -> bool {
        self.code.is_some()
    }

    /// How long the reader may wait for the next message, if bounded at all:
    /// a running command may stay silent for as long as it works.
    /// `reply_by` is one deadline for the answer, not renewed by messages that
    /// are none.
    fn wait_until(answered: bool, draining: bool, reply_by: Instant) -> Option<Instant> {
        if draining {
            Some(Instant::now() + EOF_GRACE)
        } else if !answered {
            Some(reply_by)
        } else {
            None
        }
    }

    /// Exit code to deliver once the channel terminates definitively.
    fn resolve(&self) -> u32 {
        self.code.unwrap_or(EXIT_ABNORMAL)
    }
}

/// How long the server may take to answer the exec request. RFC 4254 owes a
/// reply to it, sent when the command starts, not when it ends; a server
/// that accepts the channel and never answers must not hold the caller.
const REPLY_LIMIT: Duration = Duration::from_secs(30);

/// How long a late `exit-status` and `Close` are waited for after `Eof`.
const EOF_GRACE: Duration = Duration::from_secs(5);

/// Stdout chunks held for a consumer that is behind: about 2 MiB at
/// [`OUTPUT_CHUNK`] each. The queue, not the size of the stream, bounds what a
/// download into a slow sink holds in memory.
const STDOUT_QUEUE: usize = 64;

/// The longest chunk put in either queue, the packet SSH servers send.
/// russh joins the packets a reader has not taken yet into one message, which
/// can be as long as the receive window, so a message is not a bound by itself.
const OUTPUT_CHUNK: usize = 32 * 1024;

/// Stderr chunks held before further stderr is dropped.
const STDERR_QUEUE: usize = 64;

/// Open a remote exec channel on `handle_shared` and run `command`.
///
/// `command` is bytes, not text: the remote shell takes any byte but NUL, and
/// a path read back from the server need not be UTF-8.
///
/// Returns once the exec request has been sent; caller pumps I/O
/// by reading `stdout_rx` / `stderr_rx` and writing to `stdin`. Remote exit status is
/// delivered on `exit_rx` (lossy if the process exits abnormally: `EXIT_ABNORMAL`).
/// A server that refuses the request, or leaves it unanswered for [`REPLY_LIMIT`], ends
/// the session the same way: stdout and stderr close empty and the exit is `EXIT_ABNORMAL`.
///
/// The handle mutex is held only for the duration of `channel_open_session()`
/// (typically microseconds); concurrent SFTP operations on the same handle are not
/// measurably impacted.
pub async fn ssh_exec<H>(
    handle_shared: Arc<TokioMutex<Handle<H>>>,
    command: impl AsRef<[u8]>,
) -> Result<ExecSession, String>
where
    H: Handler<Error = russh::Error> + Send + Sync + 'static,
{
    let channel = {
        let guard = handle_shared.lock().await;
        guard
            .channel_open_session()
            .await
            .map_err(|e| format!("ssh exec: open channel: {}", e))?
    };

    // Split first, so a failed exec request closes the channel too.
    let (mut read_half, write_half) = channel.split();
    let close = CloseOnDrop {
        half: Some(write_half),
        held: Vec::new(),
    };
    let write_half = close.half.as_ref().expect("just set");

    write_half
        .exec(true, command.as_ref())
        .await
        .map_err(|e| format!("ssh exec: request: {}", e))?;

    let stdin: Box<dyn AsyncWrite + Send + Unpin> = Box::new(write_half.make_writer());

    let (stdout_tx, stdout_rx) = mpsc::channel(STDOUT_QUEUE);
    let (stderr_tx, stderr_rx) = mpsc::channel(STDERR_QUEUE);
    let (exit_tx, exit_rx) = oneshot::channel::<u32>();

    let reader_task = tokio::spawn(async move {
        let mut tracker = ExitTracker::default();
        // After `Eof` a well-behaved server still owes us `exit-status`
        // and then `Close` (RFC 4254 §6.10 permits `exit-status` to follow
        // `Eof`). Breaking on `Eof` would drop a late `exit-status` and
        // wrongly synthesize `EXIT_ABNORMAL`. So we keep draining past
        // `Eof` until `Close`, but bound that post-`Eof` wait so a server
        // that never sends `Close` cannot wedge the reader task.
        let mut draining = false;
        let mut answered = false;
        let reply_by = Instant::now() + REPLY_LIMIT;
        'outer: loop {
            let msg = if let Some(limit) = ExitTracker::wait_until(answered, draining, reply_by) {
                match tokio::time::timeout_at(limit, read_half.wait()).await {
                    Ok(Some(m)) => m,
                    // Stream ended, the grace elapsed without `Close`, or
                    // the server never answered the exec request:
                    // stop (do not hang). `tracker.resolve()` preserves the
                    // genuine-abnormal sentinel when no status was seen.
                    Ok(None) | Err(_) => break 'outer,
                }
            } else {
                match read_half.wait().await {
                    Some(m) => m,
                    None => break 'outer,
                }
            };
            // A window update says nothing about the request.
            answered |= !matches!(msg, ChannelMsg::WindowAdjusted { .. });
            // Forward payload before interpreting control so the server's
            // stdout/stderr ordering is preserved. A closed consumer (send
            // error) tears the reader down.
            let forwarded = match &msg {
                // Waits while the consumer is behind: the backpressure.
                ChannelMsg::Data { data } => {
                    let mut open = true;
                    for chunk in data.chunks(OUTPUT_CHUNK) {
                        open = stdout_tx.send(chunk.to_vec()).await.is_ok();
                        if !open {
                            break;
                        }
                    }
                    open
                }
                // SSH_EXTENDED_DATA_STDERR = 1 per RFC 4254 §5.2. Never
                // waited on: a consumer reading only stdout must not stall
                // on diagnostics, so a full queue drops them. Other ext
                // streams are silently discarded.
                ChannelMsg::ExtendedData { data, ext: 1 } => {
                    // The first chunk that does not go in ends the message.
                    let refused = data
                        .chunks(OUTPUT_CHUNK)
                        .find_map(|chunk| stderr_tx.try_send(chunk.to_vec()).err());
                    !matches!(refused, Some(mpsc::error::TrySendError::Closed(_)))
                }
                _ => true,
            };
            if !forwarded {
                break 'outer;
            }
            match tracker.observe(&msg) {
                ReaderControl::Continue => {}
                ReaderControl::Drain => {
                    // Already have an authoritative status: nothing useful
                    // can still arrive, so stop now instead of paying the
                    // grace wait for a `Close` we no longer need.
                    if tracker.is_resolved() {
                        break 'outer;
                    }
                    draining = true;
                }
                ReaderControl::Stop => break 'outer,
            }
        }
        // Delivered once, at definitive channel termination.
        let _ = exit_tx.send(tracker.resolve());
    });

    Ok(ExecSession {
        stdin,
        stdout_rx,
        stderr_rx,
        exit_rx,
        _reader: ReaderGuard(reader_task),
        close,
    })
}

/// Convenience helper: execute `command`, collect stdout to end, discard stderr, return exit.
///
/// Useful for one-shot probes (e.g. `command -v rsync`, `rsync --version`) where streaming
/// is unnecessary. Returns `(stdout_bytes, exit_code)`. Stderr is captured separately.
pub async fn ssh_exec_collect<H>(
    handle_shared: Arc<TokioMutex<Handle<H>>>,
    command: impl AsRef<[u8]>,
    max_output_bytes: usize,
) -> Result<(Vec<u8>, Vec<u8>, u32), String>
where
    H: Handler<Error = russh::Error> + Send + Sync + 'static,
{
    let mut session = ssh_exec(handle_shared, command).await?;

    let mut stdout = Vec::<u8>::new();
    let mut stderr = Vec::<u8>::new();

    loop {
        tokio::select! {
            biased;
            msg = session.stdout_rx.recv() => match msg {
                Some(chunk) => {
                    if stdout.len() + chunk.len() > max_output_bytes {
                        let remaining = max_output_bytes.saturating_sub(stdout.len());
                        stdout.extend_from_slice(&chunk[..remaining]);
                    } else {
                        stdout.extend_from_slice(&chunk);
                    }
                }
                None => break,
            },
            msg = session.stderr_rx.recv() => {
                if let Some(chunk) = msg {
                    if stderr.len() + chunk.len() <= max_output_bytes {
                        stderr.extend_from_slice(&chunk);
                    }
                }
            },
        }
    }

    // Drain any remaining stderr.
    while let Ok(chunk) = session.stderr_rx.try_recv() {
        if stderr.len() + chunk.len() <= max_output_bytes {
            stderr.extend_from_slice(&chunk);
        }
    }

    let exit = session.exit_rx.await.unwrap_or(EXIT_ABNORMAL);
    Ok((stdout, stderr, exit))
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh::ChannelMsg;

    /// Faithful, synchronous re-enactment of the reader task's control
    /// flow (the only thing dropped is the async I/O and the post-`Eof`
    /// `tokio::time::timeout`; an exhausted message slice models exactly
    /// the two non-`Close` terminations: stream end and grace expiry).
    /// Production and this driver share `ExitTracker::observe` /
    /// `is_resolved` / `resolve`, so the regression is locked at its
    /// source: if `Eof` ever maps back to `Stop`, the late-`ExitStatus`
    /// cases below flip to 255 and fail.
    fn drive(msgs: Vec<ChannelMsg>) -> u32 {
        let mut tracker = ExitTracker::default();
        let mut draining = false;
        for msg in msgs {
            match tracker.observe(&msg) {
                ReaderControl::Continue => {}
                ReaderControl::Drain => {
                    if tracker.is_resolved() {
                        break;
                    }
                    draining = true;
                }
                ReaderControl::Stop => break,
            }
        }
        let _ = draining; // mirrors the loop's bounded-wait latch
        tracker.resolve()
    }

    fn exit_signal() -> ChannelMsg {
        ChannelMsg::ExitSignal {
            signal_name: russh::Sig::TERM,
            core_dumped: false,
            error_message: String::new(),
            lang_tag: String::new(),
        }
    }

    // `Data`/`ExtendedData` need a `bytes::Bytes` (not a direct dep); for
    // exit accounting they are inert and classify exactly like any other
    // payload-bearing message via the `_` arm. `Success` is a
    // construct-without-bytes stand-in for "a non-control message arrived
    // before EOF" and proves it does not perturb the late-exit capture.
    fn data_like() -> ChannelMsg {
        ChannelMsg::Success
    }

    #[test]
    fn late_exit_status_between_eof_and_close_is_captured() {
        // The headline regression: server sends data, EOF, THEN the real
        // exit-status, THEN Close. The old `break` on `Eof` dropped the
        // status and synthesized 255; we must report the true 0.
        let exit = drive(vec![
            data_like(),
            ChannelMsg::Eof,
            ChannelMsg::ExitStatus { exit_status: 0 },
            ChannelMsg::Close,
        ]);
        assert_eq!(exit, 0, "late exit-status after EOF must win, not 255");
    }

    #[test]
    fn late_nonzero_exit_status_after_eof_is_preserved() {
        let exit = drive(vec![
            data_like(),
            ChannelMsg::Eof,
            ChannelMsg::ExitStatus { exit_status: 3 },
            ChannelMsg::Close,
        ]);
        assert_eq!(exit, 3);
    }

    #[test]
    fn close_without_any_status_stays_abnormal() {
        let exit = drive(vec![data_like(), ChannelMsg::Eof, ChannelMsg::Close]);
        assert_eq!(exit, EXIT_ABNORMAL);
    }

    #[test]
    fn stream_end_after_eof_without_close_does_not_hang_and_is_abnormal() {
        // No `Close` ever: in production the post-EOF grace elapses; here
        // the slice simply ends. Both terminate (no hang) and, with no
        // status seen, report the genuine-abnormal sentinel.
        let exit = drive(vec![data_like(), ChannelMsg::Eof]);
        assert_eq!(exit, EXIT_ABNORMAL);
    }

    #[test]
    fn exit_signal_maps_to_abnormal() {
        let exit = drive(vec![exit_signal(), ChannelMsg::Close]);
        assert_eq!(exit, EXIT_ABNORMAL);
    }

    #[test]
    fn normal_order_exit_status_before_eof_is_zero() {
        // Common case: exit-status precedes EOF. The fast path stops at
        // EOF (already resolved) and reports the real code.
        let exit = drive(vec![
            ChannelMsg::ExitStatus { exit_status: 0 },
            ChannelMsg::Eof,
            ChannelMsg::Close,
        ]);
        assert_eq!(exit, 0);
    }

    #[test]
    fn first_status_wins_over_a_later_signal() {
        // Take-once semantics preserved from the previous oneshot design.
        let exit = drive(vec![
            ChannelMsg::ExitStatus { exit_status: 0 },
            exit_signal(),
            ChannelMsg::Close,
        ]);
        assert_eq!(exit, 0);
    }

    #[test]
    fn control_classification_is_stable() {
        let mut t = ExitTracker::default();
        assert_eq!(t.observe(&data_like()), ReaderControl::Continue);
        assert_eq!(t.observe(&ChannelMsg::Eof), ReaderControl::Drain);
        assert_eq!(
            t.observe(&ChannelMsg::ExitStatus { exit_status: 0 }),
            ReaderControl::Continue
        );
        assert!(t.is_resolved());
        assert_eq!(t.observe(&ChannelMsg::Close), ReaderControl::Stop);
        assert_eq!(exit_signal_control(), ReaderControl::Continue);
    }

    #[test]
    fn a_refused_exec_request_ends_the_session() {
        // Dosya SFTP answers the exec request with a channel failure and then
        // keeps the channel open in silence: the reader must stop on the
        // failure itself, with no status, instead of waiting for a `Close`.
        assert_eq!(
            ExitTracker::default().observe(&ChannelMsg::Failure),
            ReaderControl::Stop
        );
        assert_eq!(drive(vec![ChannelMsg::Failure]), EXIT_ABNORMAL);
        // Nothing the server might still send after the refusal is read.
        assert_eq!(
            drive(vec![
                ChannelMsg::Failure,
                ChannelMsg::ExitStatus { exit_status: 0 },
            ]),
            EXIT_ABNORMAL
        );
    }

    #[test]
    fn only_the_answer_and_the_end_are_waited_for_with_a_limit() {
        // Long past: the deadline stays where the request put it.
        let start = Instant::now();
        assert_eq!(ExitTracker::wait_until(false, false, start), Some(start));
        // A command at work may be silent for as long as it needs.
        assert_eq!(ExitTracker::wait_until(true, false, start), None);
        let grace = ExitTracker::wait_until(true, true, start).expect("bounded");
        assert!(grace >= start + EOF_GRACE && grace <= Instant::now() + EOF_GRACE);
    }

    fn exit_signal_control() -> ReaderControl {
        ExitTracker::default().observe(&exit_signal())
    }
}
