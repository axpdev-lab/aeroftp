// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! The one place the app puts text on the system clipboard.
//!
//! On Linux the running app copies through GTK. arboard 3.7.0 announces the
//! text as `text/plain;charset=utf-8` and then refuses that very format, which
//! is the one a Wayland browser asks for: Chrome, Brave and Firefox pasted
//! nothing while a text editor pasted the link (1Password/arboard#260). GTK
//! serves every format it announces. The CLI has no GTK main loop and keeps
//! arboard, as do Windows and macOS.
//!
//! GTK writes only for the active window. A Wayland compositor drops, without
//! an error, a write from an app the user has left, and that is where the user
//! is when a copied password is cleared after 30 seconds. arboard goes through
//! XWayland, which takes the write at any time, so it clears the clipboard and
//! writes for a window in the background.

/// Serializes application clipboard writes (including GTK writes) with
/// delayed secret-clear ownership checks and clears, so a pending timer can
/// never interleave with a new copy and erase newer clipboard content, and
/// each write assigns its generation token atomically with the write itself.
static CLIPBOARD_OP_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Put `text` on the clipboard, done when this returns.
///
/// One write: a second one from a thread of its own could put a copied secret
/// back after the user had replaced it. It blocks, so call it from the
/// blocking pool and never from the main thread, which does the GTK write.
pub fn write_text(text: String) -> Result<(), String> {
    write_text_returning_generation(text).map(|_| ())
}

fn write_text_returning_generation(text: String) -> Result<u64, String> {
    serialized_write_with_generation(
        &CLIPBOARD_OP_LOCK,
        &SECRET_CLEAR_GENERATION,
        || write_text_raw(text),
        |_| {
            // Any non-secret write (or an explicit empty clear) supersedes a
            // pending secret, updated inside the same CLIPBOARD_OP_LOCK
            // critical section as the generation bump.
            *PENDING_SECRET
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        },
    )
}

fn write_text_raw(text: String) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    let text = if goes_through_gtk(&text) && gtk::is_initialized() {
        match write_with_gtk(text)? {
            None => return Ok(()),
            Some(not_written) => not_written,
        }
    } else {
        text
    };
    write_with_arboard(text)
}

/// Not an empty text, which clears the clipboard, and not one holding a NUL,
/// on which a debug build of glib panics inside the main loop.
#[cfg(target_os = "linux")]
fn goes_through_gtk(text: &str) -> bool {
    !text.is_empty() && !text.contains('\0')
}

/// Copy through GTK if a window of the app is active, else give the text back.
#[cfg(target_os = "linux")]
fn write_with_gtk(text: String) -> Result<Option<String>, String> {
    use gtk::prelude::GtkWindowExt;
    use std::sync::{mpsc, Arc, Mutex};

    // The text waits here, so a write that was given up on is taken back and
    // cannot happen later, over something the user copied meanwhile.
    let pending = Arc::new(Mutex::new(Some(text)));
    let for_main = Arc::clone(&pending);
    let (done, answer) = mpsc::channel();
    // `idle_add_once` always runs on the main loop. `MainContext::invoke` may
    // run on this thread between two iterations, where GTK panics.
    gtk::glib::idle_add_once(move || {
        let mut waiting = for_main
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(text) = waiting.take() else { return };
        let active = gtk::Window::list_toplevels().into_iter().any(|widget| {
            gtk::glib::Cast::downcast::<gtk::Window>(widget).is_ok_and(|window| window.is_active())
        });
        let not_written = if active {
            gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD).set_text(&text);
            None
        } else {
            Some(text)
        };
        let _ = done.send(not_written);
    });
    if let Ok(not_written) = answer.recv_timeout(std::time::Duration::from_secs(5)) {
        return Ok(not_written);
    }
    let given_up = pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
        .is_some();
    if given_up {
        return Err("Clipboard write failed: the window did not answer".to_string());
    }
    // The main loop took the text while the wait was ending.
    answer
        .recv()
        .map_err(|e| format!("Clipboard write failed: {e}"))
}

/// Whether a partial GTK probe already contains enough for a definitive
/// `classify_gtk_probe` result: valid text string, or known non-text targets.
#[cfg(any(target_os = "linux", test))]
fn gtk_probe_decided(text: &Option<Option<String>>, targets: &Option<Option<bool>>) -> bool {
    matches!(text, Some(Some(_))) || matches!(targets, Some(Some(false)))
}

/// Pure classification of the two GTK async clipboard replies (`text` and
/// `TARGETS` probe). Keeping this separate lets tests pin non-text preservation
/// and failed-read fallback without a display server.
///
/// `text`: `None` = callback never arrived (timeout), `Some(None)` = callback
/// returned no text, `Some(Some(s))` = text `s`.
/// `targets`: `None` = targets callback never arrived, `Some(None)` = targets
/// query failed or returned non-atom data, `Some(Some(has_text))` = targets
/// known and `has_text` says whether a text format is offered.
#[cfg(any(target_os = "linux", test))]
fn classify_gtk_probe(
    text: Option<Option<String>>,
    targets: Option<Option<bool>>,
) -> ClipboardRead {
    if let Some(Some(value)) = text {
        return ClipboardRead::Text(value);
    }
    match targets {
        Some(Some(false)) => ClipboardRead::NotText,
        Some(Some(true)) => ClipboardRead::Unavailable(
            "Clipboard offers a text target but its text could not be read".to_string(),
        ),
        Some(None) | None => ClipboardRead::Unavailable(
            "Clipboard targets or text read did not complete".to_string(),
        ),
    }
}

#[cfg(target_os = "linux")]
enum GtkClipboardProbeMsg {
    Text(Option<String>),
    Targets(Option<bool>),
}

/// Read the clipboard through GTK's async APIs from a worker thread. Unlike
/// arboard on X11, this works on native Wayland without XWayland, initializes
/// nothing in `CLIPBOARD`, and distinguishes non-text targets from a failed
/// text transfer. Runs nothing blocking on the GTK main thread and waits at
/// most 4 seconds in total.
#[cfg(target_os = "linux")]
fn read_with_gtk_probe() -> ClipboardRead {
    use std::sync::mpsc;
    let (tx, rx) = mpsc::channel::<GtkClipboardProbeMsg>();
    let tx_for_setup = tx.clone();
    gtk::glib::idle_add_once(move || {
        let clipboard = gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
        let tx_text = tx_for_setup.clone();
        clipboard.request_text(move |_, text| {
            let _ = tx_text.send(GtkClipboardProbeMsg::Text(text.map(str::to_owned)));
        });
        let tx_targets = tx_for_setup;
        clipboard.request_contents(&gtk::gdk::Atom::intern("TARGETS"), move |_, data| {
            let has_text = if data.targets().is_some() {
                Some(data.targets_include_text())
            } else {
                None
            };
            let _ = tx_targets.send(GtkClipboardProbeMsg::Targets(has_text));
        });
    });
    drop(tx);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    let mut text = None;
    let mut targets = None;
    while !(text.is_some() && targets.is_some()) {
        if gtk_probe_decided(&text, &targets) {
            break;
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match rx.recv_timeout(remaining) {
            Ok(GtkClipboardProbeMsg::Text(t)) => text = Some(t),
            Ok(GtkClipboardProbeMsg::Targets(t)) => targets = Some(t),
            Err(_) => break,
        }
    }
    // Classify whatever arrived: a timeout or disconnect on the second query
    // must not discard a valid text or non-text-target reply already received.
    classify_gtk_probe(text.clone(), targets)
}

/// GTK fallback clear when `arboard` cannot write (for example pure Wayland
/// without XWayland, where `arboard` has no X11 display). Must be called from a
/// worker thread, never the GTK main thread.
#[cfg(target_os = "linux")]
fn clear_with_gtk() -> Result<(), String> {
    use std::sync::mpsc;
    if !gtk::is_initialized() {
        return Err("GTK is not initialized".to_string());
    }
    let (done, answer) = mpsc::channel();
    gtk::glib::idle_add_once(move || {
        gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD).clear();
        let _ = done.send(());
    });
    answer
        .recv_timeout(std::time::Duration::from_secs(5))
        .map_err(|e| format!("GTK clipboard clear failed: {e}"))
}

fn write_with_arboard(text: String) -> Result<(), String> {
    with_kept_arboard(|clipboard| {
        clipboard
            .set_text(text)
            .map_err(|e| format!("Clipboard write failed: {}", e))
    })
}

// Kept for the life of the process: on X11 the text is served by the
// process that copied it and is lost with its last `Clipboard`.
static CLIPBOARD: std::sync::Mutex<Option<arboard::Clipboard>> = std::sync::Mutex::new(None);

fn with_kept_arboard<T>(
    action: impl FnOnce(&mut arboard::Clipboard) -> Result<T, String>,
) -> Result<T, String> {
    let mut kept = CLIPBOARD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let clipboard = match kept.as_mut() {
        Some(clipboard) => clipboard,
        None => kept.insert(
            arboard::Clipboard::new().map_err(|e| format!("Clipboard init failed: {}", e))?,
        ),
    };
    let written = action(clipboard);
    if written.is_err() {
        // The next copy starts from a new connection.
        *kept = None;
    }
    written
}

/// Result of reading the clipboard back before a delayed secret clear.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ClipboardRead {
    /// Clipboard currently holds UTF-8 text.
    Text(String),
    /// Clipboard is empty or holds non-text data (for example an image or file)
    /// that definitely cannot be the copied text secret.
    NotText,
    /// Clipboard could not be read (for example a background Wayland window
    /// whose compositor refuses reads).
    Unavailable(String),
}

/// Map an `arboard` text read to `ClipboardRead` using the outer `Result` to
/// tell `with_kept_arboard` whether the connection itself should be dropped:
/// `NotText` and `Text` keep it; a real error drops it so the next read starts
/// from a fresh connection. `ContentNotAvailable` is non-text/empty (exact on
/// Windows and macOS), while other errors are failed reads (`Unavailable`).
fn classify_arboard_read(result: Result<String, arboard::Error>) -> Result<ClipboardRead, String> {
    match result {
        Ok(text) => Ok(ClipboardRead::Text(text)),
        Err(arboard::Error::ContentNotAvailable) => Ok(ClipboardRead::NotText),
        Err(err) => Err(format!("Clipboard read failed: {err}")),
    }
}

fn read_with_arboard() -> ClipboardRead {
    match with_kept_arboard(|clipboard| classify_arboard_read(clipboard.get_text())) {
        Ok(read) => read,
        Err(msg) => ClipboardRead::Unavailable(msg),
    }
}

fn read_clipboard_for_clear() -> ClipboardRead {
    #[cfg(target_os = "linux")]
    if gtk::is_initialized() {
        return read_with_gtk_probe();
    }
    read_with_arboard()
}

/// Clear through arboard (proven to clear Wayland from a background window via
/// XWayland), falling back to GTK's native clear when arboard fails, such as on
/// pure Wayland without XWayland or after a transient X11 error.
fn clear_secret_clipboard_now() -> Result<(), String> {
    match write_with_arboard(String::new()) {
        Ok(()) => Ok(()),
        Err(arboard_err) => {
            #[cfg(target_os = "linux")]
            {
                clear_with_gtk().map_err(|gtk_err| format!("{arboard_err}; {gtk_err}"))
            }
            #[cfg(not(target_os = "linux"))]
            Err(arboard_err)
        }
    }
}

const DEFAULT_SECRET_CLEAR_SECS: u64 = 30;
const MIN_SECRET_CLEAR_SECS: u64 = 1;
const MAX_SECRET_CLEAR_SECS: u64 = 300;

/// Monotonic generation of the last clipboard write. Any pending timer whose
/// generation is no longer current is a no-op, so an older timer can never
/// clear a newer secret or a non-secret copy made in the meantime.
static SECRET_CLEAR_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn normalize_secret_clear_secs(clear_after_secs: Option<u64>) -> u64 {
    clear_after_secs
        .unwrap_or(DEFAULT_SECRET_CLEAR_SECS)
        .clamp(MIN_SECRET_CLEAR_SECS, MAX_SECRET_CLEAR_SECS)
}

/// After the Linux GTK exit clear + display sync, arboard clears only when it
/// reads back `Text` equal to the copied secret. Never clear on `NotText`
/// (image/non-text or already-empty clipboard) or `Unavailable` (background
/// Wayland read refusal / pure Wayland without X11): no blind overwrites and no
/// spurious clear-failure warnings at shutdown.
#[cfg(any(target_os = "linux", test))]
fn should_clear_after_gtk_exit_release(secret: &str, read: &ClipboardRead) -> bool {
    if secret.is_empty() {
        return false;
    }
    matches!(read, ClipboardRead::Text(current) if current == secret)
}

/// Whether the clipboard should be cleared given what reading it returned.
///
/// On `Text(current)` we clear only when it still equals the copied secret.
/// On `NotText` (image/file/empty) the clipboard no longer holds our secret,
/// so we do not erase the user's non-text item. On `Unavailable` (for example
/// a Wayland compositor refusing background reads) we clear anyway as a
/// deliberate fallback so a copied secret cannot sit on the clipboard forever.
fn should_clear_from_read(secret: &str, read: &ClipboardRead) -> bool {
    if secret.is_empty() {
        return false;
    }
    match read {
        ClipboardRead::Text(current) => current == secret,
        ClipboardRead::NotText => false,
        ClipboardRead::Unavailable(_) => true,
    }
}

fn run_secret_clear_check<R, C>(
    expected_generation: u64,
    secret: &str,
    current_generation: impl Fn() -> u64,
    read_current: R,
    clear_clipboard: C,
) -> Result<bool, String>
where
    R: FnOnce() -> ClipboardRead,
    C: FnOnce() -> Result<(), String>,
{
    if secret.is_empty() || expected_generation != current_generation() {
        return Ok(false);
    }
    let read = read_current();
    // Re-check after the (potentially slow) read: a new copy may have landed
    // if called outside the serialized lock.
    if expected_generation != current_generation() {
        return Ok(false);
    }
    if !should_clear_from_read(secret, &read) {
        return Ok(false);
    }
    clear_clipboard()?;
    Ok(true)
}

/// Serialized write transaction used by `write_text` and `write_secret_with_clear`:
/// holds `op_lock` across the write, generation assignment, and `update_tracked`
/// (`PENDING_SECRET` update) so concurrent copies never receive out-of-order
/// generations paired with a newer/older tracked slot.
fn serialized_write_with_generation<W, U>(
    op_lock: &std::sync::Mutex<()>,
    generation_counter: &std::sync::atomic::AtomicU64,
    write: W,
    update_tracked: U,
) -> Result<u64, String>
where
    W: FnOnce() -> Result<(), String>,
    U: FnOnce(u64),
{
    let _guard = op_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    write()?;
    let generation = generation_counter
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        .wrapping_add(1);
    update_tracked(generation);
    Ok(generation)
}

/// Serialized clear check used by the timer and tests: holds `op_lock` across
/// the ownership check and clear so no application write can interleave
/// between them.
fn serialized_secret_clear_check<R, C>(
    op_lock: &std::sync::Mutex<()>,
    expected_generation: u64,
    secret: &str,
    generation_counter: &std::sync::atomic::AtomicU64,
    read_current: R,
    clear_clipboard: C,
) -> Result<bool, String>
where
    R: FnOnce() -> ClipboardRead,
    C: FnOnce() -> Result<(), String>,
{
    let _guard = op_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    run_secret_clear_check(
        expected_generation,
        secret,
        || generation_counter.load(std::sync::atomic::Ordering::SeqCst),
        read_current,
        clear_clipboard,
    )
}

/// Supersede any pending native secret-clear timer without touching clipboard
/// content. Used when a browser fallback copy succeeds after a native write
/// failure so an older native timer cannot later clear that newer copy.
pub fn cancel_pending_secret_clear() -> Result<(), String> {
    let _guard = CLIPBOARD_OP_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    SECRET_CLEAR_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    *PENDING_SECRET
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    Ok(())
}

const SECRET_CLEAR_MAX_ATTEMPTS: u32 = 3;
const SECRET_CLEAR_RETRY_BACKOFF_MS: u64 = 1_000;
const CLEAR_FAILURE_EVENT: &str = "clipboard-secret-clear-failed";
const CLEAR_FAILURE_NOTICE: &str =
    "A copied secret could not be removed from the clipboard automatically. Clear your clipboard manually.";

static APP_HANDLE: std::sync::OnceLock<tauri::AppHandle> = std::sync::OnceLock::new();

pub fn note_app_handle(app: &tauri::AppHandle) {
    let _ = APP_HANDLE.set(app.clone());
}

fn notify_secret_clear_failed(err: &str) {
    tracing::warn!("Secret clipboard auto-clear failed after retries: {err}");
    if let Some(app) = APP_HANDLE.get() {
        use tauri::Emitter as _;
        use tauri_plugin_notification::NotificationExt as _;
        let _ = app.emit(CLEAR_FAILURE_EVENT, ());
        if let Err(e) = app
            .notification()
            .builder()
            .title("AeroFTP")
            .body(CLEAR_FAILURE_NOTICE)
            .show()
        {
            tracing::warn!("Could not show clipboard clear failure notification: {e}");
        }
    }
}

/// Retry a delayed clear only when a clear write failed (`Err`). `Ok(false)`
/// (superseded generation, newer text, or non-text item) is a deliberate stop
/// and is never retried. Backoff runs between attempts via `sleep_backoff`
/// outside any clipboard lock, and each retry re-reads and re-checks.
fn run_secret_clear_with_retries<A, S, N>(
    max_attempts: u32,
    mut attempt: A,
    mut sleep_backoff: S,
    notify_failure: N,
) -> Result<bool, String>
where
    A: FnMut() -> Result<bool, String>,
    S: FnMut(u32),
    N: FnOnce(&str),
{
    let attempts = max_attempts.max(1);
    let mut last_err = String::new();
    for attempt_no in 1..=attempts {
        match attempt() {
            Ok(done) => return Ok(done),
            Err(err) => {
                last_err = err;
                if attempt_no < attempts {
                    sleep_backoff(attempt_no);
                }
            }
        }
    }
    notify_failure(&last_err);
    Err(last_err)
}

struct PendingSecret {
    generation: u64,
    secret: zeroize::Zeroizing<String>,
}

static PENDING_SECRET: std::sync::Mutex<Option<PendingSecret>> = std::sync::Mutex::new(None);

fn clear_tracked_secret(generation: u64) {
    let mut slot = PENDING_SECRET
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if slot
        .as_ref()
        .is_some_and(|pending| pending.generation == generation)
    {
        *slot = None;
    }
}

fn run_exit_secret_clear<C>(
    slot: &std::sync::Mutex<Option<PendingSecret>>,
    current_generation: u64,
    clear_if_ours: C,
) -> Result<bool, String>
where
    C: FnOnce(&str) -> Result<bool, String>,
{
    let entry = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    let Some(entry) = entry else {
        return Ok(false);
    };
    if entry.generation != current_generation || entry.secret.is_empty() {
        return Ok(false);
    }
    clear_if_ours(entry.secret.as_str())
}

/// Best-effort exit-time clear of a still-pending copied secret, for quits that
/// happen before the 30s timer fires (on Windows/macOS clipboard text survives
/// process exit). Never touches `CLIPBOARD_OP_LOCK` and never blocks on GTK
/// main-loop callbacks. Idempotent: the first call takes the pending entry.
///
/// Linux on the GTK main thread: in GTK3 `gtk_clipboard_set_text` uses
/// `set_with_data`, so `clipboard.owner()` stays `None` even for our own write
/// and must never be used to decide whether to clear. Instead:
/// 1. `clipboard.clear()` unconditional: GTK3 `gtk_clipboard_clear` releases
///    the selection ONLY when GTK itself owns it, never another app's.
///    Follow with `display.sync()` so `XSetSelectionOwner(None)` is flushed to
///    X11 before arboard touches X11 (arboard then never self-deadlocks against
///    a selection owned by this GTK main thread).
/// 2. `read_with_arboard()`: after step 1 we no longer own the selection, so
///    arboard reads another owner (or finds it empty) without a self-request.
///    Call `write_with_arboard("")` ONLY when the read is `Text` equal to our
///    secret (clears arboard-owned or clipboard-manager-held copies), never on
///    `NotText` or `Unavailable`.
pub fn clear_pending_secret_on_exit() {
    let current_generation = SECRET_CLEAR_GENERATION.load(std::sync::atomic::Ordering::SeqCst);

    #[cfg(target_os = "linux")]
    if gtk::is_initialized() {
        let result = run_exit_secret_clear(&PENDING_SECRET, current_generation, |secret| {
            let clipboard = gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
            clipboard.clear();
            if let Some(display) = clipboard.display() {
                display.sync();
            }
            let read = read_with_arboard();
            if should_clear_after_gtk_exit_release(secret, &read) {
                write_with_arboard(String::new())?;
                return Ok(true);
            }
            Ok(false)
        });
        if let Err(err) = result {
            tracing::warn!("Exit-time GTK secret clipboard clear failed: {err}");
        }
        return;
    }

    let result = run_exit_secret_clear(&PENDING_SECRET, current_generation, |secret| {
        let read = read_with_arboard();
        if !should_clear_from_read(secret, &read) {
            return Ok(false);
        }
        write_with_arboard(String::new())?;
        Ok(true)
    });
    if let Err(err) = result {
        tracing::warn!("Exit-time secret clipboard clear failed: {err}");
    }
}

/// Write `text` on the clipboard and clear it after `clear_after_secs` unless
/// it has been replaced or superseded by another copy.
///
/// The initial write uses `serialized_write_with_generation` (serialized with
/// `CLIPBOARD_OP_LOCK`, using GTK for an active window on Linux so Wayland
/// browsers can paste it). The delayed clear also acquires `CLIPBOARD_OP_LOCK`
/// and writes via `clear_secret_clipboard_now` (arboard primary, GTK clear
/// fallback when arboard fails on pure Wayland without XWayland), because by
/// then the user is usually in another app and Wayland drops GTK writes from
/// background windows.
///
/// The timer runs on the app async runtime and therefore outlives the window,
/// modal, or tab that started it. It is detached (not tied to any component)
/// and holds the secret only in `Zeroizing` memory, wiped when the task ends.
/// A transient clear write failure is retried up to 3 attempts 1s apart; if it
/// still fails it is logged and reported to the user via a native notification
/// and the `clipboard-secret-clear-failed` event. On process exit
/// `clear_pending_secret_on_exit` performs one exit clear pass so quitting
/// before the timer does not leave the secret on the clipboard.
pub fn write_secret_with_clear(text: String, clear_after_secs: Option<u64>) -> Result<(), String> {
    if text.is_empty() {
        return write_text(text);
    }
    let secret = zeroize::Zeroizing::new(text.clone());
    let slot_secret = zeroize::Zeroizing::new(text.clone());
    let generation = serialized_write_with_generation(
        &CLIPBOARD_OP_LOCK,
        &SECRET_CLEAR_GENERATION,
        || write_text_raw(text),
        move |generation| {
            // Updated under CLIPBOARD_OP_LOCK together with the generation
            // assignment: a concurrent copy cannot interleave its slot update
            // out of order with this one.
            *PENDING_SECRET
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(PendingSecret {
                generation,
                secret: slot_secret,
            });
        },
    )?;
    let delay = std::time::Duration::from_secs(normalize_secret_clear_secs(clear_after_secs));
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(delay).await;
        let task_result = tauri::async_runtime::spawn_blocking(move || {
            let outcome = run_secret_clear_with_retries(
                SECRET_CLEAR_MAX_ATTEMPTS,
                || {
                    serialized_secret_clear_check(
                        &CLIPBOARD_OP_LOCK,
                        generation,
                        secret.as_str(),
                        &SECRET_CLEAR_GENERATION,
                        read_clipboard_for_clear,
                        clear_secret_clipboard_now,
                    )
                },
                |_| {
                    // This runs on a spawn_blocking thread, where Handle::block_on
                    // is allowed, and CLIPBOARD_OP_LOCK is not held during backoff.
                    tokio::runtime::Handle::current().block_on(tokio::time::sleep(
                        std::time::Duration::from_millis(SECRET_CLEAR_RETRY_BACKOFF_MS),
                    ));
                },
                notify_secret_clear_failed,
            );
            clear_tracked_secret(generation);
            outcome
        })
        .await;
        clear_tracked_secret(generation);
        if let Err(join_err) = task_result {
            tracing::warn!("Secret clipboard clear task failed: {join_err}");
            notify_secret_clear_failed(&join_err.to_string());
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use super::goes_through_gtk;
    use super::{
        classify_arboard_read, classify_gtk_probe, gtk_probe_decided, normalize_secret_clear_secs,
        run_exit_secret_clear, run_secret_clear_check, run_secret_clear_with_retries,
        serialized_secret_clear_check, serialized_write_with_generation,
        should_clear_after_gtk_exit_release, should_clear_from_read, ClipboardRead, PendingSecret,
        DEFAULT_SECRET_CLEAR_SECS, SECRET_CLEAR_GENERATION,
    };
    use std::cell::{Cell, RefCell};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    #[cfg(target_os = "linux")]
    #[test]
    fn gtk_never_gets_the_clear_or_a_nul() {
        assert!(goes_through_gtk("https://example.org/s/1"));
        // The clear of a copied password: the user is in another app by then.
        assert!(!goes_through_gtk(""));
        assert!(!goes_through_gtk("a\0b"));
    }

    #[test]
    fn clear_delay_defaults_to_30_and_clamps() {
        assert_eq!(DEFAULT_SECRET_CLEAR_SECS, 30);
        assert_eq!(normalize_secret_clear_secs(None), 30);
        assert_eq!(normalize_secret_clear_secs(Some(0)), 1);
        assert_eq!(normalize_secret_clear_secs(Some(1)), 1);
        assert_eq!(normalize_secret_clear_secs(Some(30)), 30);
        assert_eq!(normalize_secret_clear_secs(Some(300)), 300);
        assert_eq!(normalize_secret_clear_secs(Some(10_000)), 300);
        assert_eq!(normalize_secret_clear_secs(Some(u64::MAX)), 300);
    }

    #[test]
    fn should_clear_only_for_matching_or_unavailable_clipboard() {
        assert!(should_clear_from_read(
            "pw",
            &ClipboardRead::Text("pw".to_string())
        ));
        assert!(!should_clear_from_read(
            "pw",
            &ClipboardRead::Text("other".to_string())
        ));
        assert!(!should_clear_from_read(
            "pw",
            &ClipboardRead::Text(String::new())
        ));
        assert!(!should_clear_from_read(
            "pw",
            &ClipboardRead::Text("PW".to_string())
        ));
        // Non-text item (image/file) copied after the secret must not be erased.
        assert!(!should_clear_from_read("pw", &ClipboardRead::NotText));
        // Wayland background read refused: fall back to clearing anyway.
        assert!(should_clear_from_read(
            "pw",
            &ClipboardRead::Unavailable("clipboard read refused".to_string())
        ));
        assert!(!should_clear_from_read(
            "",
            &ClipboardRead::Text(String::new())
        ));
        assert!(!should_clear_from_read(
            "",
            &ClipboardRead::Unavailable("refused".to_string())
        ));
    }

    #[test]
    fn superseded_generation_never_reads_or_clears() {
        let cleared = Cell::new(false);
        let outcome = run_secret_clear_check(
            7,
            "old-secret",
            || 8,
            || -> ClipboardRead { panic!("read must not run for superseded timer") },
            || {
                cleared.set(true);
                Ok(())
            },
        );
        assert_eq!(outcome, Ok(false));
        assert!(!cleared.get());
    }

    #[test]
    fn unchanged_secret_is_cleared_even_if_window_is_gone() {
        let cleared = Cell::new(false);
        let outcome = run_secret_clear_check(
            3,
            "copied-password",
            || 3,
            || ClipboardRead::Text("copied-password".to_string()),
            || {
                cleared.set(true);
                Ok(())
            },
        );
        assert_eq!(outcome, Ok(true));
        assert!(cleared.get());
    }

    #[test]
    fn user_copied_text_in_the_meantime_is_preserved() {
        let cleared = Cell::new(false);
        let outcome = run_secret_clear_check(
            3,
            "copied-password",
            || 3,
            || ClipboardRead::Text("https://example.org/link".to_string()),
            || {
                cleared.set(true);
                Ok(())
            },
        );
        assert_eq!(outcome, Ok(false));
        assert!(!cleared.get());
    }

    #[test]
    fn non_text_item_copied_after_secret_is_preserved() {
        let cleared = Cell::new(false);
        let outcome = run_secret_clear_check(
            4,
            "copied-password",
            || 4,
            || ClipboardRead::NotText,
            || {
                cleared.set(true);
                Ok(())
            },
        );
        assert_eq!(outcome, Ok(false));
        assert!(!cleared.get());
    }

    #[test]
    fn unreadable_clipboard_still_clears_as_fallback() {
        let cleared = Cell::new(false);
        let outcome = run_secret_clear_check(
            4,
            "copied-password",
            || 4,
            || ClipboardRead::Unavailable("Wayland background read refused".to_string()),
            || {
                cleared.set(true);
                Ok(())
            },
        );
        assert_eq!(outcome, Ok(true));
        assert!(cleared.get());
    }

    #[test]
    fn generation_change_during_read_cancels_clear() {
        let calls = Cell::new(0);
        let cleared = Cell::new(false);
        let outcome = run_secret_clear_check(
            5,
            "first-secret",
            || {
                let n = calls.get();
                calls.set(n + 1);
                if n == 0 {
                    5
                } else {
                    6
                }
            },
            || ClipboardRead::Text("first-secret".to_string()),
            || {
                cleared.set(true);
                Ok(())
            },
        );
        assert_eq!(outcome, Ok(false));
        assert!(!cleared.get());
    }

    #[test]
    fn serialized_write_assigns_generation_in_write_order_and_blocks_stale_clear() {
        let lock = Mutex::new(());
        let counter = AtomicU64::new(0);
        let clipboard = Mutex::new(String::new());

        let gen_a = serialized_write_with_generation(
            &lock,
            &counter,
            || {
                *clipboard.lock().unwrap() = "secret-a".to_string();
                Ok(())
            },
            |_| {},
        )
        .unwrap();
        let gen_b = serialized_write_with_generation(
            &lock,
            &counter,
            || {
                *clipboard.lock().unwrap() = "secret-b".to_string();
                Ok(())
            },
            |_| {},
        )
        .unwrap();
        assert!(gen_b > gen_a);
        assert_eq!(counter.load(Ordering::SeqCst), gen_b);

        let cleared_a = serialized_secret_clear_check(
            &lock,
            gen_a,
            "secret-a",
            &counter,
            || ClipboardRead::Text(clipboard.lock().unwrap().clone()),
            || {
                clipboard.lock().unwrap().clear();
                Ok(())
            },
        )
        .unwrap();
        assert!(!cleared_a);
        assert_eq!(*clipboard.lock().unwrap(), "secret-b");

        let gen_link = serialized_write_with_generation(
            &lock,
            &counter,
            || {
                *clipboard.lock().unwrap() = "https://example.org/share".to_string();
                Ok(())
            },
            |_| {},
        )
        .unwrap();
        assert!(gen_link > gen_b);

        let cleared_b = serialized_secret_clear_check(
            &lock,
            gen_b,
            "secret-b",
            &counter,
            || ClipboardRead::Unavailable("Wayland background read refused".to_string()),
            || {
                clipboard.lock().unwrap().clear();
                Ok(())
            },
        )
        .unwrap();
        assert!(!cleared_b);
        assert_eq!(*clipboard.lock().unwrap(), "https://example.org/share");
    }

    #[test]
    fn empty_secret_never_clears_on_timer() {
        let cleared = Cell::new(false);
        let outcome = run_secret_clear_check(
            1,
            "",
            || 1,
            || ClipboardRead::Text(String::new()),
            || {
                cleared.set(true);
                Ok(())
            },
        );
        assert_eq!(outcome, Ok(false));
        assert!(!cleared.get());
    }

    #[test]
    fn clear_write_error_is_returned_without_panic() {
        let outcome = run_secret_clear_check(
            2,
            "secret",
            || 2,
            || ClipboardRead::Text("secret".to_string()),
            || Err("clipboard write failed".to_string()),
        );
        assert_eq!(outcome, Err("clipboard write failed".to_string()));
    }

    #[test]
    fn static_generation_tokens_are_monotonic() {
        let first = SECRET_CLEAR_GENERATION
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);
        let second = SECRET_CLEAR_GENERATION
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);
        assert!(second > first);
        assert_ne!(first, SECRET_CLEAR_GENERATION.load(Ordering::SeqCst));
        assert_eq!(SECRET_CLEAR_GENERATION.load(Ordering::SeqCst), second);
    }

    #[test]
    fn gtk_probe_separates_non_text_from_failed_read() {
        // Text read and matches: clear. Different newer text: preserve.
        assert_eq!(
            classify_gtk_probe(Some(Some("pw".into())), Some(Some(true))),
            ClipboardRead::Text("pw".into())
        );
        // Image / non-text targets: NotText even when the text callback gave None
        // or never arrived, so images and files are preserved.
        for text in [Some(None), None] {
            let read = classify_gtk_probe(text, Some(Some(false)));
            assert_eq!(read, ClipboardRead::NotText);
            assert!(!should_clear_from_read("pw", &read));
        }
        // A text target IS advertised but text transfer failed or timed out:
        // that is a failed read, not NotText, and falls back to clearing.
        for text in [Some(None), None] {
            let read = classify_gtk_probe(text, Some(Some(true)));
            assert!(matches!(read, ClipboardRead::Unavailable(_)));
            assert!(should_clear_from_read("pw", &read));
        }
        // Targets query failed or timed out: failed read, clear fallback.
        for text in [None, Some(None)] {
            for targets in [Some(None), None] {
                let read = classify_gtk_probe(text.clone(), targets);
                assert!(matches!(read, ClipboardRead::Unavailable(_)));
                assert!(should_clear_from_read("pw", &read));
            }
        }
    }

    #[test]
    fn arboard_read_maps_content_unavailable_to_not_text_and_other_errors_to_unavailable() {
        assert_eq!(
            classify_arboard_read(Ok("secret".to_string())),
            Ok(ClipboardRead::Text("secret".to_string()))
        );
        assert_eq!(
            classify_arboard_read(Err(arboard::Error::ContentNotAvailable)),
            Ok(ClipboardRead::NotText)
        );
        assert!(classify_arboard_read(Err(arboard::Error::ClipboardOccupied)).is_err());
        assert!(classify_arboard_read(Err(arboard::Error::Unknown {
            description: "read failure".to_string()
        }))
        .is_err());
    }

    #[test]
    fn starting_without_cached_arboard_connection_preserves_newer_copy() {
        // Simulate a GTK secret copy that never opened an arboard connection,
        // then another app putting newer text (or an image) on the clipboard.
        // The lazy reader initializes its connection on demand, just as
        // read_with_arboard delegates to with_kept_arboard.
        let connection_open = RefCell::new(false);
        let os_clipboard_text = RefCell::new("gtk-copied-secret".to_string());
        let counter = AtomicU64::new(0);
        let lock = Mutex::new(());

        let gen_secret = serialized_write_with_generation(
            &lock,
            &counter,
            || {
                // GTK write path: updates the OS clipboard without opening arboard.
                assert!(!*connection_open.borrow());
                *os_clipboard_text.borrow_mut() = "gtk-copied-secret".to_string();
                Ok(())
            },
            |_| {},
        )
        .unwrap();

        // User copies a link in another app before the timer fires.
        *os_clipboard_text.borrow_mut() = "https://example.org/newer".to_string();
        let cleared = Cell::new(false);
        let outcome = serialized_secret_clear_check(
            &lock,
            gen_secret,
            "gtk-copied-secret",
            &counter,
            || {
                *connection_open.borrow_mut() = true;
                ClipboardRead::Text(os_clipboard_text.borrow().clone())
            },
            || {
                cleared.set(true);
                *os_clipboard_text.borrow_mut() = String::new();
                Ok(())
            },
        )
        .unwrap();
        assert!(
            *connection_open.borrow(),
            "reader must open the missing connection"
        );
        assert!(!outcome);
        assert!(!cleared.get());
        assert_eq!(
            os_clipboard_text.borrow().as_str(),
            "https://example.org/newer"
        );
    }

    #[test]
    fn retry_recovers_transient_clear_failures_without_notifying_user() {
        let calls = Cell::new(0);
        let backoffs = RefCell::new(Vec::new());
        let notified = Cell::new(false);
        let outcome = run_secret_clear_with_retries(
            3,
            || {
                let n = calls.get() + 1;
                calls.set(n);
                if n < 3 {
                    Err(format!("transient error {n}"))
                } else {
                    Ok(true)
                }
            },
            |attempt| backoffs.borrow_mut().push(attempt),
            |_| notified.set(true),
        );
        assert_eq!(outcome, Ok(true));
        assert_eq!(calls.get(), 3);
        assert_eq!(backoffs.borrow().as_slice(), &[1, 2]);
        assert!(!notified.get());
    }

    #[test]
    fn retry_stops_immediately_when_clear_is_intentionally_skipped() {
        let calls = Cell::new(0);
        let notified = Cell::new(false);
        let outcome = run_secret_clear_with_retries(
            3,
            || {
                calls.set(calls.get() + 1);
                Ok(false)
            },
            |_| panic!("no backoff when clear was skipped"),
            |_| notified.set(true),
        );
        assert_eq!(outcome, Ok(false));
        assert_eq!(calls.get(), 1);
        assert!(!notified.get());
    }

    #[test]
    fn persistent_clear_failure_retries_then_notifies_user_once() {
        let calls = Cell::new(0);
        let backoffs = RefCell::new(Vec::new());
        let reported = RefCell::new(Vec::new());
        let outcome = run_secret_clear_with_retries(
            3,
            || {
                let n = calls.get() + 1;
                calls.set(n);
                Err(format!("clear failed {n}"))
            },
            |attempt| backoffs.borrow_mut().push(attempt),
            |err| reported.borrow_mut().push(err.to_string()),
        );
        assert_eq!(outcome, Err("clear failed 3".to_string()));
        assert_eq!(calls.get(), 3);
        assert_eq!(backoffs.borrow().as_slice(), &[1, 2]);
        assert_eq!(
            reported.borrow().as_slice(),
            &["clear failed 3".to_string()]
        );
    }

    #[test]
    fn zero_max_attempts_still_makes_one_attempt_and_reports() {
        let reported = Cell::new(false);
        let outcome = run_secret_clear_with_retries(
            0,
            || Err("only failure".to_string()),
            |_| panic!("no backoff on single attempt"),
            |_| reported.set(true),
        );
        assert_eq!(outcome, Err("only failure".to_string()));
        assert!(reported.get());
    }

    #[test]
    fn exit_clear_clears_only_pending_current_unchanged_secret_once() {
        let secret = "exit-pending-pw";
        let slot = Mutex::new(Some(PendingSecret {
            generation: 9,
            secret: zeroize::Zeroizing::new(secret.to_string()),
        }));
        let clipboard = Mutex::new(secret.to_string());
        let first = run_exit_secret_clear(&slot, 9, |value| {
            let read = ClipboardRead::Text(clipboard.lock().unwrap().clone());
            if !should_clear_from_read(value, &read) {
                return Ok(false);
            }
            clipboard.lock().unwrap().clear();
            Ok(true)
        })
        .unwrap();
        assert!(first);
        assert!(clipboard.lock().unwrap().is_empty());
        assert!(slot.lock().unwrap().is_none());

        // Second exit hook or second call finds nothing to clear.
        let second = run_exit_secret_clear(&slot, 9, |_| -> Result<bool, String> {
            panic!("clear closure must not run when nothing pending")
        })
        .unwrap();
        assert!(!second);
    }

    #[test]
    fn exit_clear_preserves_newer_text_and_images() {
        for read in [
            ClipboardRead::Text("newer-user-copy".to_string()),
            ClipboardRead::NotText,
        ] {
            let slot = Mutex::new(Some(PendingSecret {
                generation: 9,
                secret: zeroize::Zeroizing::new("exit-pw".to_string()),
            }));
            let cleared = Cell::new(false);
            let outcome = run_exit_secret_clear(&slot, 9, |secret| {
                if should_clear_from_read(secret, &read) {
                    cleared.set(true);
                    Ok(true)
                } else {
                    Ok(false)
                }
            });
            assert_eq!(outcome, Ok(false));
            assert!(!cleared.get());
            assert!(slot.lock().unwrap().is_none());
        }
    }

    #[test]
    fn exit_clear_skips_stale_generation_without_running_clear_closure() {
        let slot = Mutex::new(Some(PendingSecret {
            generation: 8,
            secret: zeroize::Zeroizing::new("exit-pw".to_string()),
        }));
        let outcome = run_exit_secret_clear(&slot, 9, |_| -> Result<bool, String> {
            panic!("stale generation must not clear")
        });
        assert_eq!(outcome, Ok(false));
        assert!(slot.lock().unwrap().is_none());
    }

    #[test]
    fn exit_clear_reports_clear_write_error_without_panic() {
        let slot = Mutex::new(Some(PendingSecret {
            generation: 2,
            secret: zeroize::Zeroizing::new("exit-pw".to_string()),
        }));
        let outcome = run_exit_secret_clear(&slot, 2, |_| Err("os refused clear".to_string()));
        assert_eq!(outcome, Err("os refused clear".to_string()));
    }

    #[test]
    fn gtk_exit_after_release_clears_only_on_matching_text_read() {
        assert!(should_clear_after_gtk_exit_release(
            "pw",
            &ClipboardRead::Text("pw".to_string())
        ));
        assert!(!should_clear_after_gtk_exit_release(
            "pw",
            &ClipboardRead::Text("other".to_string())
        ));
        assert!(!should_clear_after_gtk_exit_release(
            "pw",
            &ClipboardRead::NotText
        ));
        assert!(!should_clear_after_gtk_exit_release(
            "pw",
            &ClipboardRead::Unavailable("background Wayland read refused".to_string())
        ));
        assert!(!should_clear_after_gtk_exit_release(
            "",
            &ClipboardRead::Text(String::new())
        ));
    }

    #[test]
    fn gtk_exit_sequence_is_clear_sync_read_then_conditional_arboard_clear() {
        // Sequence pin for the Linux GTK exit closure: mock clipboard where
        // GTK clear + display sync release our GTK ownership first.
        for (read_after_release, expected_cleared) in [
            (ClipboardRead::Text("exit-secret".to_string()), true),
            (ClipboardRead::Text("newer-other-app".to_string()), false),
            (ClipboardRead::NotText, false),
            (
                ClipboardRead::Unavailable("pure Wayland arboard unavailable".to_string()),
                false,
            ),
        ] {
            let slot = Mutex::new(Some(PendingSecret {
                generation: 5,
                secret: zeroize::Zeroizing::new("exit-secret".to_string()),
            }));
            let steps: RefCell<Vec<&'static str>> = RefCell::new(Vec::new());
            let outcome = run_exit_secret_clear(&slot, 5, |secret| {
                steps.borrow_mut().push("gtk_clear");
                steps.borrow_mut().push("display_sync");
                steps.borrow_mut().push("arboard_read");
                if should_clear_after_gtk_exit_release(secret, &read_after_release) {
                    steps.borrow_mut().push("arboard_clear");
                    return Ok(true);
                }
                Ok(false)
            })
            .unwrap();
            assert_eq!(outcome, expected_cleared);
            if expected_cleared {
                assert_eq!(
                    steps.borrow().as_slice(),
                    &["gtk_clear", "display_sync", "arboard_read", "arboard_clear"]
                );
            } else {
                assert_eq!(
                    steps.borrow().as_slice(),
                    &["gtk_clear", "display_sync", "arboard_read"]
                );
            }
            assert!(slot.lock().unwrap().is_none());
        }
    }

    #[test]
    fn gtk_probe_partial_results_survive_timeout_or_disconnect() {
        // Valid text already arrived, but targets never arrived before timeout.
        let partial_text = classify_gtk_probe(Some(Some("partial-pw".to_string())), None);
        assert_eq!(partial_text, ClipboardRead::Text("partial-pw".to_string()));
        assert!(should_clear_from_read("partial-pw", &partial_text));

        // Non-text targets already arrived, but text callback never arrived.
        let partial_targets = classify_gtk_probe(None, Some(Some(false)));
        assert_eq!(partial_targets, ClipboardRead::NotText);
        assert!(!should_clear_from_read("partial-pw", &partial_targets));

        // Early-stop predicate: true only once a decisive reply is in hand.
        assert!(gtk_probe_decided(&Some(Some("x".to_string())), &None));
        assert!(gtk_probe_decided(&None, &Some(Some(false))));
        assert!(!gtk_probe_decided(&Some(None), &Some(Some(true))));
        assert!(!gtk_probe_decided(&None, &None));
    }

    #[test]
    fn pending_secret_slot_updates_inside_same_op_lock_as_generation() {
        let lock = Mutex::new(());
        let counter = AtomicU64::new(0);
        let slot: Mutex<Option<u64>> = Mutex::new(None);

        // Secret write: both the write and slot update hold op_lock.
        let gen1 = serialized_write_with_generation(
            &lock,
            &counter,
            || {
                assert!(lock.try_lock().is_err(), "write runs under op_lock");
                Ok(())
            },
            |gen| {
                assert!(
                    lock.try_lock().is_err(),
                    "slot update must run under op_lock"
                );
                *slot.lock().unwrap() = Some(gen);
            },
        )
        .unwrap();
        assert_eq!(*slot.lock().unwrap(), Some(gen1));
        assert_eq!(counter.load(Ordering::SeqCst), gen1);

        // Non-secret write clears tracked slot inside the same critical section.
        let gen2 = serialized_write_with_generation(
            &lock,
            &counter,
            || Ok(()),
            |_| {
                *slot.lock().unwrap() = None;
            },
        )
        .unwrap();
        assert!(gen2 > gen1);
        assert_eq!(*slot.lock().unwrap(), None);

        // Next secret write pairs the newest generation with the slot atomically.
        let gen3 = serialized_write_with_generation(
            &lock,
            &counter,
            || Ok(()),
            |gen| {
                assert!(
                    lock.try_lock().is_err(),
                    "slot update must run under op_lock"
                );
                *slot.lock().unwrap() = Some(gen);
            },
        )
        .unwrap();
        assert_eq!(slot.lock().unwrap().as_ref(), Some(&gen3));
        assert_eq!(gen3, counter.load(Ordering::SeqCst));
    }
}
