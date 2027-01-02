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

/// Release AeroFTP's own GTK selection with `clipboard.clear()` plus
/// `display.sync()`. In GTK3 this only releases the selection if AeroFTP owns
/// it, never overwrites another app's clipboard. Must be called from a worker
/// thread, never the GTK main thread.
#[cfg(target_os = "linux")]
fn clear_with_gtk() -> Result<(), String> {
    use std::sync::mpsc;
    if !gtk::is_initialized() {
        return Err("GTK is not initialized".to_string());
    }
    let (done, answer) = mpsc::channel();
    gtk::glib::idle_add_once(move || {
        let clipboard = gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
        clipboard.clear();
        if let Some(display) = clipboard.display() {
            display.sync();
        }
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

const CLEAR_WRITE_FAILED_MSG: &str = "Clipboard secret clear write failed";
const CLEAR_UNVERIFIED_MSG: &str = "Clipboard secret clear could not be verified";

/// GTK release hook across platforms: on Linux runs `clear_with_gtk()`, on
/// other platforms fails cleanly (never used by the non-Linux branch).
fn release_gtk_if_supported() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        clear_with_gtk()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(CLEAR_WRITE_FAILED_MSG.to_string())
    }
}

/// Bounded post-GTK-release intervals (10 sleeps of 50 ms = ~500 ms max, up to
/// 11 reads) to catch GNOME mutter clipboard manager (`meta-clipboard-manager.c`
/// `owner_changed_cb`) re-claiming the selection after our `clipboard.clear()`.
const POST_GTK_RELEASE_POLL_INTERVALS: u32 = 10;
const POST_GTK_RELEASE_STEP_MS: u64 = 50;

/// Step sleep for timer worker threads (`spawn_blocking`, where `Handle::block_on`
/// is allowed and no GTK main loop is involved).
fn sleep_timer_poll_step() {
    tokio::runtime::Handle::current().block_on(tokio::time::sleep(
        std::time::Duration::from_millis(POST_GTK_RELEASE_STEP_MS),
    ));
}

/// Shared pure post-GTK-release poll helper for ALL post-release clear paths.
///
/// A GTK `clipboard.clear()` + `display.sync()` releases only AeroFTP's GTK
/// selection; it does NOT by itself guarantee the secret is gone: on GNOME,
/// mutter's clipboard manager saves clipboard contents and re-claims the
/// selection a moment later, so one immediate `NotText` read can be a transient
/// gap before mutter restores the secret.
///
/// Polls with at most `max_attempts` `sleep_step` pauses (`max_attempts + 1`
/// reads total; with `max_attempts = 10` that is 10 sleeps / 11 reads):
/// - `Text(current)` equal to `secret`: call `clear_arboard()` once right away.
///   `Ok(())` from clear -> `Ok(true)`; clear failure -> `Err(CLEAR_WRITE_FAILED_MSG)`.
/// - `Text(other)`: another app owns the clipboard now -> stop immediately with
///   `Ok(false)` (0 clears, 0 notices).
/// - `NotText` or `Unavailable`: NOT definitive while budget remains -> sleep
///   `sleep_step` and poll again (NEVER blind-clear). If the budget expires
///   with only `NotText`/`Unavailable`, return `Ok(false)` (0 clears, 0 notices).
///
/// Static error strings only: never puts `secret` in any error message.
fn poll_after_gtk_release_and_clear<R, S, C>(
    secret: &str,
    max_attempts: u32,
    mut sleep_step: S,
    mut read_clipboard: R,
    clear_arboard: C,
) -> Result<bool, String>
where
    R: FnMut() -> ClipboardRead,
    S: FnMut(),
    C: FnOnce() -> Result<(), String>,
{
    if secret.is_empty() {
        return Ok(false);
    }
    for poll in 0..=max_attempts {
        let current = read_clipboard();
        match current {
            ClipboardRead::Text(ref text) if is_copied_secret(secret, text) => {
                return clear_arboard()
                    .map(|_| true)
                    .map_err(|_| CLEAR_WRITE_FAILED_MSG.to_string());
            }
            ClipboardRead::Text(_) => return Ok(false),
            ClipboardRead::NotText | ClipboardRead::Unavailable(_) => {
                if poll == max_attempts {
                    return Ok(false);
                }
                sleep_step();
            }
        }
    }
    Ok(false)
}

/// Verified fallback clear used by `clear_secret_clipboard_now`:
/// tries `arboard_clear()` first; on Linux if that fails, runs `gtk_release()`
/// then the shared bounded `poll_after_gtk_release_and_clear`. Non-Linux arboard
/// failure returns `Err(CLEAR_WRITE_FAILED_MSG)`. `Ok` is terminal for the retry
/// loop (cleared or intentionally preserved); `Err` triggers retry + notice.
fn clear_with_gtk_fallback_and_verify<A, G, R, S>(
    secret: &str,
    mut arboard_clear: A,
    gtk_release: G,
    sleep_step: S,
    read_after: R,
) -> Result<(), String>
where
    A: FnMut() -> Result<(), String>,
    G: FnOnce() -> Result<(), String>,
    R: FnMut() -> ClipboardRead,
    S: FnMut(),
{
    if arboard_clear().is_ok() {
        return Ok(());
    }
    if cfg!(target_os = "linux") {
        if gtk_release().is_err() {
            return Err(CLEAR_WRITE_FAILED_MSG.to_string());
        }
        poll_after_gtk_release_and_clear(
            secret,
            POST_GTK_RELEASE_POLL_INTERVALS,
            sleep_step,
            read_after,
            arboard_clear,
        )
        .map(|_| ())
    } else {
        Err(CLEAR_WRITE_FAILED_MSG.to_string())
    }
}

/// Clear via arboard `""`, called ONLY after confirming clipboard text equals
/// the copied secret. Verified GTK fallback on arboard write failure; static
/// error strings only, never containing secret or OS error text.
fn clear_secret_clipboard_now(secret: &str) -> Result<(), String> {
    clear_with_gtk_fallback_and_verify(
        secret,
        || write_with_arboard(String::new()),
        release_gtk_if_supported,
        sleep_timer_poll_step,
        read_clipboard_for_clear,
    )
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

/// Whether `write_with_arboard("")` (arboard clear) is allowed for a readback.
///
/// Option A rule: ONLY when `ClipboardRead::Text(current)` equals `secret`.
/// `NotText` and `Text(other)` belong to the user or another app and are never
/// overwritten. `Unavailable` NEVER triggers a blind arboard clear on any
/// platform; it goes through GTK release verification or a user notice instead.
fn should_clear_from_read(secret: &str, read: &ClipboardRead) -> bool {
    if secret.is_empty() {
        return false;
    }
    matches!(read, ClipboardRead::Text(current) if is_copied_secret(secret, current))
}

/// Whether `current` is the copied `secret` as the clipboard hands it back.
/// Windows and GTK end a text at its first NUL, so a secret holding one (Crypto
/// Lab can decrypt such text) reads back as the part before it.
fn is_copied_secret(secret: &str, current: &str) -> bool {
    current == secret
        || secret
            .split_once('\0')
            .is_some_and(|(readable, _)| !readable.is_empty() && current == readable)
}

/// Handle an `Unavailable` read for the 30s timer without ever blind-writing
/// `""` with arboard.
///
/// With a GTK release available: release only AeroFTP's own GTK selection
/// (`clear_with_gtk`, which includes `display.sync()`), then run the shared
/// bounded post-release poll (`poll_after_gtk_release_and_clear`) to catch a
/// clipboard manager (mutter) re-claiming selection:
/// - `Text == secret` confirmed during poll -> calls `clear_arboard` once and
///   returns `Ok(true)` (`Err(CLEAR_WRITE_FAILED_MSG)` only if arboard write fails);
/// - `Text(other)` or budget exhausted with only `NotText`/`Unavailable` ->
///   `Ok(false)` (no blind wipe, 0 retries, 0 false-positive Wayland notices).
///
/// Without GTK release (non-Linux, or non-GTK context): never blind-wipe;
/// return static `Err` so retries run and the user is notified that the secret
/// could not be verified cleared. Never puts `secret` in any returned string.
fn clear_on_unreadable_clipboard<G, R, S, C>(
    secret: &str,
    release_gtk: Option<G>,
    sleep_step: S,
    read_after_release: R,
    clear_arboard: C,
) -> Result<bool, String>
where
    G: FnOnce() -> Result<(), String>,
    R: FnMut() -> ClipboardRead,
    S: FnMut(),
    C: FnOnce() -> Result<(), String>,
{
    if secret.is_empty() {
        return Ok(false);
    }
    let Some(release) = release_gtk else {
        return Err(CLEAR_UNVERIFIED_MSG.to_string());
    };
    release().map_err(|_| CLEAR_UNVERIFIED_MSG.to_string())?;
    poll_after_gtk_release_and_clear(
        secret,
        POST_GTK_RELEASE_POLL_INTERVALS,
        sleep_step,
        read_after_release,
        clear_arboard,
    )
}

fn clear_secret_when_unreadable(secret: &str) -> Result<bool, String> {
    #[cfg(target_os = "linux")]
    if gtk::is_initialized() {
        return clear_on_unreadable_clipboard(
            secret,
            Some(clear_with_gtk),
            sleep_timer_poll_step,
            read_with_arboard,
            || write_with_arboard(String::new()),
        );
    }
    clear_on_unreadable_clipboard(
        secret,
        None::<fn() -> Result<(), String>>,
        sleep_timer_poll_step,
        read_with_arboard,
        || write_with_arboard(String::new()),
    )
}

fn run_secret_clear_check<R, C, U>(
    expected_generation: u64,
    secret: &str,
    current_generation: impl Fn() -> u64,
    read_current: R,
    clear_clipboard: C,
    on_unavailable: U,
) -> Result<bool, String>
where
    R: FnOnce() -> ClipboardRead,
    C: FnOnce() -> Result<(), String>,
    U: FnOnce(&str) -> Result<bool, String>,
{
    if secret.is_empty() || expected_generation != current_generation() {
        return Ok(false);
    }
    let read = read_current();
    if expected_generation != current_generation() {
        return Ok(false);
    }
    if should_clear_from_read(secret, &read) {
        clear_clipboard().map_err(|_| CLEAR_WRITE_FAILED_MSG.to_string())?;
        return Ok(true);
    }
    if matches!(read, ClipboardRead::Unavailable(_)) {
        return on_unavailable(secret);
    }
    // NotText or different Text: newer or non-text content is preserved.
    Ok(false)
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
    // Every writer holds `op_lock`. The tracked slot changes before the
    // generation is published: exit may go on without the lock, and must find
    // this copy.
    let generation = generation_counter
        .load(std::sync::atomic::Ordering::SeqCst)
        .wrapping_add(1);
    update_tracked(generation);
    generation_counter.store(generation, std::sync::atomic::Ordering::SeqCst);
    Ok(generation)
}

/// Serialized clear check used by the timer and tests: holds `op_lock` across
/// the ownership check and clear so no application write can interleave
/// between them. `on_unavailable` handles `Unavailable` reads (never a blind
/// arboard clear).
fn serialized_secret_clear_check<R, C, U>(
    op_lock: &std::sync::Mutex<()>,
    expected_generation: u64,
    secret: &str,
    generation_counter: &std::sync::atomic::AtomicU64,
    read_current: R,
    clear_clipboard: C,
    on_unavailable: U,
) -> Result<bool, String>
where
    R: FnOnce() -> ClipboardRead,
    C: FnOnce() -> Result<(), String>,
    U: FnOnce(&str) -> Result<bool, String>,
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
        on_unavailable,
    )
}

/// Pure generation-guarded cancel helper used by `cancel_pending_secret_clear`
/// and unit tests. Returns true when it cancelled (and bumped generation).
/// When `expected_generation` is given, only cancels if the current generation
/// still equals it, so a late cancel from an older browser fallback can never
/// cancel a newer native secret timer written after the cancel was requested.
fn run_cancel_pending_secret_clear(
    op_lock: &std::sync::Mutex<()>,
    generation_counter: &std::sync::atomic::AtomicU64,
    pending_slot: &std::sync::Mutex<Option<PendingSecret>>,
    expected_generation: Option<u64>,
) -> bool {
    let _guard = op_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let current = generation_counter.load(std::sync::atomic::Ordering::SeqCst);
    if let Some(expected) = expected_generation {
        if current != expected {
            return false;
        }
    }
    generation_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    *pending_slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    true
}

/// Supersede a pending native secret-clear timer without touching clipboard
/// content. Guarded by `expected_generation` when the caller knows the last
/// native secret generation it observed. Pure in-memory work inside
/// `CLIPBOARD_OP_LOCK`, so it never blocks on GTK callbacks.
pub fn cancel_pending_secret_clear(expected_generation: Option<u64>) -> Result<(), String> {
    run_cancel_pending_secret_clear(
        &CLIPBOARD_OP_LOCK,
        &SECRET_CLEAR_GENERATION,
        &PENDING_SECRET,
        expected_generation,
    );
    Ok(())
}

const SECRET_CLEAR_MAX_ATTEMPTS: u32 = 3;
const SECRET_CLEAR_RETRY_BACKOFF_MS: u64 = 1_000;
const CLEAR_FAILURE_NOTICE: &str =
    "A copied secret could not be removed from the clipboard automatically. Clear your clipboard manually.";

static APP_HANDLE: std::sync::OnceLock<tauri::AppHandle> = std::sync::OnceLock::new();

pub fn note_app_handle(app: &tauri::AppHandle) {
    let _ = APP_HANDLE.set(app.clone());
}

fn notify_secret_clear_failed() {
    // Static log/notice strings only: never pass error text or secret content,
    // and never include any prefix or suffix of the secret.
    tracing::warn!("Secret clipboard auto-clear failed or could not be verified; secret may still be in clipboard");
    if let Some(app) = APP_HANDLE.get() {
        use tauri_plugin_notification::NotificationExt as _;
        if app
            .notification()
            .builder()
            .title("AeroFTP")
            .body(CLEAR_FAILURE_NOTICE)
            .show()
            .is_err()
        {
            tracing::warn!("Could not show clipboard clear failure notification");
        }
    }
}

/// Retry a delayed clear only when a clear attempt returned `Err` (clear write
/// failure or unverified secret). `Ok(...)` is terminal: both `Ok(true)`
/// (cleared) and `Ok(false)` (intentionally preserved, or GTK released our
/// selection cleanly) stop immediately with ZERO retries and ZERO user notices.
/// `notify_failure` takes no string, so it can never leak secret content.
fn run_secret_clear_with_retries<A, S, N>(
    max_attempts: u32,
    mut attempt: A,
    mut sleep_backoff: S,
    notify_failure: N,
) -> Result<bool, String>
where
    A: FnMut() -> Result<bool, String>,
    S: FnMut(u32),
    N: FnOnce(),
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
    notify_failure();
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

/// Wait on exit for a copy in progress, which is on the clipboard a moment
/// before its secret is in the slot. The lock comes back with it, so no copy
/// starts while exit clears. `None` when it did not end within `pauses`: exit
/// goes on anyway, because a GTK copy needs the main loop, which exit holds.
fn wait_for_copy_in_progress<S: FnMut()>(
    op_lock: &std::sync::Mutex<()>,
    pauses: u32,
    mut pause: S,
) -> Option<std::sync::MutexGuard<'_, ()>> {
    for left in (0..=pauses).rev() {
        match op_lock.try_lock() {
            Ok(guard) => return Some(guard),
            Err(std::sync::TryLockError::Poisoned(err)) => return Some(err.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) if left > 0 => pause(),
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
    }
    None
}

fn run_exit_secret_clear<G, C>(
    slot: &std::sync::Mutex<Option<PendingSecret>>,
    current_generation: G,
    mut clear_if_ours: C,
) -> Result<bool, String>
where
    G: Fn() -> u64,
    C: FnMut(&str) -> Result<bool, String>,
{
    // Take the pending entry FIRST, then read the generation AFTER the take.
    // A secret copy that lands between take and generation read has put its
    // newer entry in `slot` with a newer generation: loop once more to take
    // that newest secret entry and clear it. A newer ordinary copy (copyText
    // or cancel) empties `slot` and bumps generation: the re-take sees None
    // and nothing is cleared. The slot is read again after a check too, because
    // a newer copy can land while the older one is checked. Bounded to 3 passes
    // so exit never spins.
    let mut cleared = false;
    for _ in 0..3 {
        let entry = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(entry) = entry else {
            return Ok(cleared);
        };
        let generation_now = current_generation();
        // Newer than the published generation: a copy that is just completing.
        if entry.generation >= generation_now && !entry.secret.is_empty() {
            cleared |= clear_if_ours(entry.secret.as_str())?;
        }
    }
    Ok(cleared)
}

/// On non-GTK exit paths (Windows/macOS or Linux without GTK), `Unavailable`
/// means the secret could not be verified cleared and might still be present,
/// so the user is notified once without blind-writing `""`. `NotText` and
/// `Text(other)` never trigger a notice.
fn should_report_unverified_on_exit(read: &ClipboardRead) -> bool {
    matches!(read, ClipboardRead::Unavailable(_))
}

/// Single exit outcome handler: on any `Err` logs ONLY a static message and
/// runs `notify` (`notify_secret_clear_failed` in production). Never formats
/// `{err}` or passes the error string to logs, so no secret or dynamic driver
/// text can leak, and notifies whenever the secret may still be present.
fn finish_exit_clear_result(result: Result<bool, String>, notify: impl FnOnce()) {
    if result.is_err() {
        tracing::warn!("Exit-time secret clipboard clear failed or could not be verified");
        notify();
    }
}

/// Best-effort exit-time clear of a still-pending copied secret, for quits that
/// happen before the 30s timer fires (on Windows/macOS clipboard text survives
/// process exit). Waits at most 200 ms for a copy in progress and never blocks on
/// GTK main-loop callbacks. Idempotent: the first call takes the pending entry.
///
/// Linux on the GTK main thread:
/// 1. `clipboard.clear()` unconditional plus `display.sync()` releases ONLY
///    AeroFTP's GTK selection and flushes XSetSelectionOwner(None) to X11 (in
///    GTK3 `set_text` leaves `clipboard.owner()` None, so owner() is never used).
///    Releasing alone does not guarantee the secret is gone: GNOME mutter's
///    clipboard manager (`meta-clipboard-manager.c` `owner_changed_cb`) saves
///    the text and re-claims the selection a moment later.
/// 2. Runs the shared bounded post-release poll (`poll_after_gtk_release_and_clear`)
///    with a main-thread-safe glib sleep: clears via arboard ONLY on a confirmed
///    `Text == secret` read; preserves other app text and never blind-clears on
///    `NotText`/`Unavailable`. Errors go through `finish_exit_clear_result`
///    (static log + user notice), never `{err}` formatting.
pub fn clear_pending_secret_on_exit() {
    let generation_now = || SECRET_CLEAR_GENERATION.load(std::sync::atomic::Ordering::SeqCst);
    let _no_copy_meanwhile = wait_for_copy_in_progress(&CLIPBOARD_OP_LOCK, 10, || {
        std::thread::sleep(std::time::Duration::from_millis(20));
    });

    #[cfg(target_os = "linux")]
    if gtk::is_initialized() {
        let result = run_exit_secret_clear(&PENDING_SECRET, generation_now, |secret| {
            let clipboard = gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
            clipboard.clear();
            if let Some(display) = clipboard.display() {
                display.sync();
            }
            poll_after_gtk_release_and_clear(
                secret,
                POST_GTK_RELEASE_POLL_INTERVALS,
                || gtk::glib::usleep((POST_GTK_RELEASE_STEP_MS * 1_000) as _),
                read_with_arboard,
                || write_with_arboard(String::new()),
            )
        });
        finish_exit_clear_result(result, notify_secret_clear_failed);
        return;
    }

    let result = run_exit_secret_clear(&PENDING_SECRET, generation_now, |secret| {
        let read = read_with_arboard();
        if should_clear_from_read(secret, &read) {
            write_with_arboard(String::new())?;
            return Ok(true);
        }
        if should_report_unverified_on_exit(&read) {
            return Err(CLEAR_UNVERIFIED_MSG.to_string());
        }
        Ok(false)
    });
    finish_exit_clear_result(result, notify_secret_clear_failed);
}

/// Shared secret-clear timer body used by BOTH `write_secret_with_clear` and
/// `track_secret_clipboard`: sleeps `clear_after_secs` (normalized 1..=300),
/// runs serialized clear checks with retries + static notices, and cleans the
/// matching tracked pending entry. Never runs on the GTK main thread itself.
fn arm_secret_clear_timer(
    secret: zeroize::Zeroizing<String>,
    generation: u64,
    clear_after_secs: Option<u64>,
) {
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
                        || clear_secret_clipboard_now(secret.as_str()),
                        clear_secret_when_unreadable,
                    )
                },
                |_| {
                    // Runs on a spawn_blocking thread; CLIPBOARD_OP_LOCK is not held.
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
        if task_result.is_err() {
            tracing::warn!("Secret clipboard clear task failed");
            notify_secret_clear_failed();
        }
    });
}

/// Write `text` on the clipboard and arm the shared Rust secret-clear timer.
pub fn write_secret_with_clear(text: String, clear_after_secs: Option<u64>) -> Result<u64, String> {
    if text.is_empty() {
        return write_text_returning_generation(text);
    }
    let secret = zeroize::Zeroizing::new(text.clone());
    let slot_secret = zeroize::Zeroizing::new(text.clone());
    let generation = serialized_write_with_generation(
        &CLIPBOARD_OP_LOCK,
        &SECRET_CLEAR_GENERATION,
        || write_text_raw(text),
        move |generation| {
            *PENDING_SECRET
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(PendingSecret {
                generation,
                secret: slot_secret,
            });
        },
    )?;
    arm_secret_clear_timer(secret, generation, clear_after_secs);
    Ok(generation)
}

/// Register a tracked secret under `op_lock` with a fresh generation WITHOUT
/// writing anything to the clipboard. Replaces any older pending secret entry.
fn register_tracked_secret(
    op_lock: &std::sync::Mutex<()>,
    generation_counter: &std::sync::atomic::AtomicU64,
    pending_slot: &std::sync::Mutex<Option<PendingSecret>>,
    text: &str,
) -> u64 {
    let result = serialized_write_with_generation(
        op_lock,
        generation_counter,
        || Ok(()),
        |generation| {
            *pending_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(PendingSecret {
                generation,
                secret: zeroize::Zeroizing::new(text.to_string()),
            });
        },
    );
    match result {
        Ok(generation) => generation,
        Err(_) => unreachable!("no-op registration write cannot fail"),
    }
}

/// Arm a Rust-owned secret-clear timer for text that ALREADY sits on the
/// clipboard (for example after a browser `navigator.clipboard` fallback write
/// when the native write failed). Writes NOTHING to the clipboard, never logs
/// `text`, supersedes older timers via a fresh generation, and uses the exact
/// same timer body, retries, polling, and exit-clear path as
/// `write_secret_with_clear`. Returns the new generation token.
pub fn track_secret_clipboard(text: String, clear_after_secs: Option<u64>) -> Result<u64, String> {
    if text.is_empty() {
        let generation = serialized_write_with_generation(
            &CLIPBOARD_OP_LOCK,
            &SECRET_CLEAR_GENERATION,
            || Ok(()),
            |_| {
                *PENDING_SECRET
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            },
        )?;
        return Ok(generation);
    }
    let secret = zeroize::Zeroizing::new(text);
    let generation = register_tracked_secret(
        &CLIPBOARD_OP_LOCK,
        &SECRET_CLEAR_GENERATION,
        &PENDING_SECRET,
        secret.as_str(),
    );
    arm_secret_clear_timer(secret, generation, clear_after_secs);
    Ok(generation)
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use super::goes_through_gtk;
    use super::{
        classify_arboard_read, classify_gtk_probe, clear_on_unreadable_clipboard,
        clear_with_gtk_fallback_and_verify, finish_exit_clear_result, gtk_probe_decided,
        normalize_secret_clear_secs, poll_after_gtk_release_and_clear, register_tracked_secret,
        run_cancel_pending_secret_clear, run_exit_secret_clear, run_secret_clear_check,
        run_secret_clear_with_retries, serialized_secret_clear_check,
        serialized_write_with_generation, should_clear_from_read, should_report_unverified_on_exit,
        wait_for_copy_in_progress, ClipboardRead, PendingSecret, CLEAR_FAILURE_NOTICE,
        CLEAR_UNVERIFIED_MSG, CLEAR_WRITE_FAILED_MSG, DEFAULT_SECRET_CLEAR_SECS,
        POST_GTK_RELEASE_POLL_INTERVALS, SECRET_CLEAR_GENERATION,
    };
    use std::cell::{Cell, RefCell};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    #[cfg(target_os = "linux")]
    #[test]
    fn gtk_never_gets_the_clear_or_a_nul() {
        assert!(goes_through_gtk("https://example.org/s/1"));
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
    fn a_secret_read_back_up_to_its_first_nul_is_still_cleared() {
        // Windows and GTK hand back text only up to the first NUL.
        let read = ClipboardRead::Text("pw".to_string());
        assert!(should_clear_from_read("pw\0tail", &read));
        assert!(should_clear_from_read(
            "pw\0tail",
            &ClipboardRead::Text("pw\0tail".to_string())
        ));
        for other in ["p", "pw2", "tail", ""] {
            assert!(!should_clear_from_read(
                "pw\0tail",
                &ClipboardRead::Text(other.to_string())
            ));
        }
        // Nothing readable before the NUL: an empty text is not ours to claim.
        assert!(!should_clear_from_read(
            "\0tail",
            &ClipboardRead::Text(String::new())
        ));
        let clears = Cell::new(0);
        assert_eq!(
            poll_after_gtk_release_and_clear(
                "pw\0tail",
                0,
                || {},
                || read.clone(),
                || {
                    clears.set(clears.get() + 1);
                    Ok(())
                },
            ),
            Ok(true)
        );
        assert_eq!(clears.get(), 1);
    }

    #[test]
    fn exit_goes_on_to_a_copy_recorded_while_it_checks_the_older_one() {
        let pending = |generation, secret: &str| {
            Some(PendingSecret {
                generation,
                secret: zeroize::Zeroizing::new(secret.to_string()),
            })
        };
        let slot = Mutex::new(pending(7, "old"));
        let checked = RefCell::new(Vec::new());
        // The clipboard already holds the new copy, whose generation (8) is
        // recorded in the slot but not published: the counter still says 7.
        let outcome = run_exit_secret_clear(
            &slot,
            || {
                if checked.borrow().is_empty() {
                    *slot.lock().unwrap() = pending(8, "new");
                }
                7
            },
            |secret| {
                checked.borrow_mut().push(secret.to_string());
                Ok(secret == "new")
            },
        );
        assert_eq!(*checked.borrow(), ["old", "new"]);
        assert_eq!(outcome, Ok(true));
        assert!(slot.lock().unwrap().is_none());
    }

    #[test]
    fn exit_waits_a_moment_for_a_copy_in_progress() {
        let op_lock = Mutex::new(());
        let slot: Mutex<Option<PendingSecret>> = Mutex::new(None);
        // The copy is on the clipboard and its secret is not in the slot yet.
        let mut copying = Some(op_lock.lock().unwrap());
        let waited = wait_for_copy_in_progress(&op_lock, 3, || {
            *slot.lock().unwrap() = Some(PendingSecret {
                generation: 8,
                secret: zeroize::Zeroizing::new("new".to_string()),
            });
            copying = None;
        });
        assert!(waited.is_some());
        let cleared = run_exit_secret_clear(&slot, || 8, |secret| Ok(secret == "new"));
        assert_eq!(cleared, Ok(true));
        drop(waited);

        // A copy that never ends does not hold the exit.
        let _copying = op_lock.lock().unwrap();
        let mut pauses = 0;
        assert!(wait_for_copy_in_progress(&op_lock, 3, || pauses += 1).is_none());
        assert_eq!(pauses, 3);
    }

    #[test]
    fn exit_clears_a_copy_whose_generation_is_not_published_yet() {
        let op_lock = Mutex::new(());
        let generation = AtomicU64::new(7);
        let slot: Mutex<Option<PendingSecret>> = Mutex::new(None);
        let cleared = RefCell::new(Vec::new());
        serialized_write_with_generation(
            &op_lock,
            &generation,
            || Ok(()),
            |new_generation| {
                *slot.lock().unwrap() = Some(PendingSecret {
                    generation: new_generation,
                    secret: zeroize::Zeroizing::new("new".to_string()),
                });
                // The app exits right here, between the two steps of the copy.
                let outcome = run_exit_secret_clear(
                    &slot,
                    || generation.load(Ordering::SeqCst),
                    |secret| {
                        cleared.borrow_mut().push(secret.to_string());
                        Ok(true)
                    },
                );
                assert_eq!(outcome, Ok(true));
                assert_eq!(generation.load(Ordering::SeqCst), 7);
            },
        )
        .unwrap();
        assert_eq!(*cleared.borrow(), ["new"]);
        assert_eq!(generation.load(Ordering::SeqCst), 8);
    }

    #[test]
    fn should_clear_from_read_clears_only_matching_text_never_unavailable() {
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
        assert!(!should_clear_from_read("pw", &ClipboardRead::NotText));
        // Option A: Unavailable NEVER authorizes a blind arboard clear on any platform.
        assert!(!should_clear_from_read(
            "pw",
            &ClipboardRead::Unavailable("refused".to_string())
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
    fn superseded_generation_never_reads_clears_or_calls_unavailable_handler() {
        let outcome = run_secret_clear_check(
            7,
            "old-secret",
            || 8,
            || -> ClipboardRead { panic!("read must not run for superseded timer") },
            || -> Result<(), String> { panic!("clear must not run for superseded timer") },
            |_| -> Result<bool, String> { panic!("unavailable handler must not run") },
        );
        assert_eq!(outcome, Ok(false));
    }

    #[test]
    fn unchanged_secret_is_cleared_via_arboard_even_if_window_is_gone() {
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
            |_| -> Result<bool, String> { panic!("not unavailable") },
        );
        assert_eq!(outcome, Ok(true));
        assert!(cleared.get());
    }

    #[test]
    fn user_copied_text_and_non_text_items_are_preserved_without_unavailable_or_notice() {
        for read in [
            ClipboardRead::Text("https://example.org/link".to_string()),
            ClipboardRead::NotText,
        ] {
            let cleared = Cell::new(false);
            let outcome = run_secret_clear_check(
                3,
                "copied-password",
                || 3,
                || read.clone(),
                || {
                    cleared.set(true);
                    Ok(())
                },
                |_| -> Result<bool, String> { panic!("must not handle as Unavailable") },
            );
            assert_eq!(outcome, Ok(false));
            assert!(!cleared.get());
        }
    }

    #[test]
    fn generation_change_during_read_cancels_clear() {
        let calls = Cell::new(0);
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
            || -> Result<(), String> { panic!("must not clear after gen change") },
            |_| -> Result<bool, String> { panic!("must not handle unavailable") },
        );
        assert_eq!(outcome, Ok(false));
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
            |_| -> Result<bool, String> { panic!("superseded") },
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
            || -> Result<(), String> { panic!("blind clear forbidden on Unavailable") },
            |_| -> Result<bool, String> { panic!("stale gen never reaches unavailable handler") },
        )
        .unwrap();
        assert!(!cleared_b);
        assert_eq!(*clipboard.lock().unwrap(), "https://example.org/share");
    }

    #[test]
    fn empty_secret_never_clears_on_timer() {
        let outcome = run_secret_clear_check(
            1,
            "",
            || 1,
            || ClipboardRead::Text(String::new()),
            || -> Result<(), String> { panic!("no clear for empty secret") },
            |_| -> Result<bool, String> { panic!("no unavailable handler for empty secret") },
        );
        assert_eq!(outcome, Ok(false));
    }

    #[test]
    fn clear_write_error_returns_static_message_without_secret_leak() {
        let secret = "LeakySecretValue-98765";
        let outcome = run_secret_clear_check(
            2,
            secret,
            || 2,
            || ClipboardRead::Text(secret.to_string()),
            || Err(format!("driver failed while writing {secret}")),
            |_| -> Result<bool, String> { panic!("not unavailable") },
        );
        assert_eq!(outcome, Err(CLEAR_WRITE_FAILED_MSG.to_string()));
        let err = outcome.unwrap_err();
        assert!(!err.contains(secret));
        assert!(!err.contains("LeakySecretValue"));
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
        assert_eq!(
            classify_gtk_probe(Some(Some("pw".into())), Some(Some(true))),
            ClipboardRead::Text("pw".into())
        );
        for text in [Some(None), None] {
            let read = classify_gtk_probe(text, Some(Some(false)));
            assert_eq!(read, ClipboardRead::NotText);
            assert!(!should_clear_from_read("pw", &read));
        }
        // Failed reads classify as Unavailable (never authorizing arboard clear).
        for text in [Some(None), None] {
            let read = classify_gtk_probe(text, Some(Some(true)));
            assert!(matches!(read, ClipboardRead::Unavailable(_)));
            assert!(!should_clear_from_read("pw", &read));
        }
        for text in [None, Some(None)] {
            for targets in [Some(None), None] {
                let read = classify_gtk_probe(text.clone(), targets);
                assert!(matches!(read, ClipboardRead::Unavailable(_)));
                assert!(!should_clear_from_read("pw", &read));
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
        let connection_open = RefCell::new(false);
        let os_clipboard_text = RefCell::new("gtk-copied-secret".to_string());
        let counter = AtomicU64::new(0);
        let lock = Mutex::new(());

        let gen_secret = serialized_write_with_generation(
            &lock,
            &counter,
            || {
                assert!(!*connection_open.borrow());
                *os_clipboard_text.borrow_mut() = "gtk-copied-secret".to_string();
                Ok(())
            },
            |_| {},
        )
        .unwrap();

        *os_clipboard_text.borrow_mut() = "https://example.org/newer".to_string();
        let outcome = serialized_secret_clear_check(
            &lock,
            gen_secret,
            "gtk-copied-secret",
            &counter,
            || {
                *connection_open.borrow_mut() = true;
                ClipboardRead::Text(os_clipboard_text.borrow().clone())
            },
            || -> Result<(), String> {
                *os_clipboard_text.borrow_mut() = String::new();
                Ok(())
            },
            |_| -> Result<bool, String> {
                panic!("unavailable handler not expected for readable link")
            },
        )
        .unwrap();
        assert!(
            *connection_open.borrow(),
            "reader must open the missing connection"
        );
        assert!(!outcome);
        assert_eq!(
            os_clipboard_text.borrow().as_str(),
            "https://example.org/newer"
        );
    }

    #[test]
    fn non_linux_unavailable_never_blind_clears_arboard_and_notifies_user_after_retries() {
        let attempts = Cell::new(0);
        let notices = Cell::new(0);
        let arboard_blind_writes = Cell::new(0);

        let outcome = run_secret_clear_with_retries(
            3,
            || {
                attempts.set(attempts.get() + 1);
                run_secret_clear_check(
                    4,
                    "wayland-pw",
                    || 4,
                    || ClipboardRead::Unavailable("Wayland background read refused".to_string()),
                    || {
                        arboard_blind_writes.set(arboard_blind_writes.get() + 1);
                        Ok(())
                    },
                    |secret| {
                        clear_on_unreadable_clipboard(
                            secret,
                            None::<fn() -> Result<(), String>>,
                            || {},
                            || ClipboardRead::NotText,
                            || {
                                arboard_blind_writes.set(arboard_blind_writes.get() + 1);
                                Ok(())
                            },
                        )
                    },
                )
            },
            |_| {},
            || notices.set(notices.get() + 1),
        );
        assert!(outcome.is_err());
        assert_eq!(attempts.get(), 3);
        assert_eq!(
            arboard_blind_writes.get(),
            0,
            "never blind-writes arboard when no GTK release"
        );
        assert_eq!(notices.get(), 1, "user notified once after retries exhaust");
    }

    #[test]
    fn post_release_poll_seq1_nontext_nontext_then_matching_text_clears_once() {
        // Required sequence 1: [NotText, NotText, Text(secret)] -> exactly 1 arboard clear,
        // Ok(true), 0 notices (wrap in retry loop to assert 0 notices too).
        let reads = RefCell::new(
            vec![
                ClipboardRead::NotText,
                ClipboardRead::NotText,
                ClipboardRead::Text("seq-secret".to_string()),
            ]
            .into_iter(),
        );
        let sleeps = Cell::new(0);
        let clears = Cell::new(0);
        let notices = Cell::new(0);

        let outcome = run_secret_clear_with_retries(
            3,
            || {
                poll_after_gtk_release_and_clear(
                    "seq-secret",
                    10,
                    || sleeps.set(sleeps.get() + 1),
                    || reads.borrow_mut().next().unwrap_or(ClipboardRead::NotText),
                    || {
                        clears.set(clears.get() + 1);
                        Ok(())
                    },
                )
            },
            |_| panic!("no retry expected when clear succeeds"),
            || notices.set(notices.get() + 1),
        );
        assert_eq!(outcome, Ok(true));
        assert_eq!(clears.get(), 1, "exactly 1 arboard clear");
        assert_eq!(sleeps.get(), 2, "two sleeps between the three reads");
        assert_eq!(notices.get(), 0);
    }

    #[test]
    fn post_release_poll_seq2_nontext_then_other_text_stops_immediately() {
        // Required sequence 2: [NotText, Text(other)] -> stops on Text(other), 0 clears, Ok(false), 0 notices.
        let reads = RefCell::new(
            vec![
                ClipboardRead::NotText,
                ClipboardRead::Text("other-app-text".to_string()),
                ClipboardRead::Text("seq-secret".to_string()),
            ]
            .into_iter(),
        );
        let read_count = Cell::new(0);
        let sleeps = Cell::new(0);
        let clears = Cell::new(0);

        let outcome = poll_after_gtk_release_and_clear(
            "seq-secret",
            10,
            || sleeps.set(sleeps.get() + 1),
            || {
                read_count.set(read_count.get() + 1);
                reads.borrow_mut().next().unwrap_or(ClipboardRead::NotText)
            },
            || {
                clears.set(clears.get() + 1);
                Ok(())
            },
        );
        assert_eq!(outcome, Ok(false));
        assert_eq!(clears.get(), 0);
        assert_eq!(read_count.get(), 2, "stopped immediately on Text(other)");
        assert_eq!(sleeps.get(), 1);
    }

    #[test]
    fn post_release_poll_seq3_only_nontext_or_unavailable_until_limit_expires() {
        // Required sequence 3: only NotText/Unavailable until poll limit -> 0 clears, Ok(false), 0 notices.
        let reads_seen = Cell::new(0);
        let sleeps = Cell::new(0);
        let clears = Cell::new(0);
        let notices = Cell::new(0);

        let outcome = run_secret_clear_with_retries(
            3,
            || {
                poll_after_gtk_release_and_clear(
                    "seq-secret",
                    10, // 10 sleeps -> 11 reads total
                    || sleeps.set(sleeps.get() + 1),
                    || {
                        let n = reads_seen.get();
                        reads_seen.set(n + 1);
                        if n % 2 == 0 {
                            ClipboardRead::NotText
                        } else {
                            ClipboardRead::Unavailable("refused".to_string())
                        }
                    },
                    || {
                        clears.set(clears.get() + 1);
                        Ok(())
                    },
                )
            },
            |_| panic!("no retry on Ok(false)"),
            || notices.set(notices.get() + 1),
        );
        assert_eq!(outcome, Ok(false));
        assert_eq!(reads_seen.get(), 11, "10 intervals -> 11 reads total");
        assert_eq!(sleeps.get(), 10);
        assert_eq!(clears.get(), 0);
        assert_eq!(notices.get(), 0);

        // Also max_attempts = 0 -> 1 read, 0 sleeps, Ok(false).
        let zero_reads = Cell::new(0);
        assert_eq!(
            poll_after_gtk_release_and_clear(
                "s",
                0,
                || panic!("no sleep when budget is 0"),
                || {
                    zero_reads.set(zero_reads.get() + 1);
                    ClipboardRead::NotText
                },
                || -> Result<(), String> { panic!("no clear") },
            ),
            Ok(false)
        );
        assert_eq!(zero_reads.get(), 1);
    }

    #[test]
    fn clear_on_unreadable_after_gtk_release_matching_text_clears_arboard_once_or_errs_on_write_fail(
    ) {
        // Required sequence 4: Text == secret after GTK release -> 1 arboard clear, Ok(true).
        let seq: RefCell<Vec<ClipboardRead>> = RefCell::new(vec![
            ClipboardRead::NotText,
            ClipboardRead::Text("unreadable-secret".to_string()),
        ]);
        let clears = Cell::new(0);
        let ok_res = clear_on_unreadable_clipboard(
            "unreadable-secret",
            Some(|| Ok(())),
            || {},
            || {
                if seq.borrow().is_empty() {
                    ClipboardRead::Text("unreadable-secret".to_string())
                } else {
                    seq.borrow_mut().remove(0)
                }
            },
            || {
                clears.set(clears.get() + 1);
                Ok(())
            },
        );
        assert_eq!(ok_res, Ok(true));
        assert_eq!(clears.get(), 1);

        // Err ONLY when the arboard clear write itself fails (static CLEAR_WRITE_FAILED_MSG) -> retry + notice.
        let attempts = Cell::new(0);
        let notices = Cell::new(0);
        let fail_outcome = run_secret_clear_with_retries(
            3,
            || {
                attempts.set(attempts.get() + 1);
                clear_on_unreadable_clipboard(
                    "unreadable-secret",
                    Some(|| Ok(())),
                    || {},
                    || ClipboardRead::Text("unreadable-secret".to_string()),
                    || Err("arboard write failed".to_string()),
                )
            },
            |_| {},
            || notices.set(notices.get() + 1),
        );
        assert_eq!(fail_outcome, Err(CLEAR_WRITE_FAILED_MSG.to_string()));
        assert_eq!(attempts.get(), 3);
        assert_eq!(notices.get(), 1);

        // Non-matching reads after release via full helper: 0 retries, 0 notices, 0 clears.
        for read_ok in [ClipboardRead::Text("other".into()), ClipboardRead::NotText] {
            let helper_clears = Cell::new(0);
            let helper_notices = Cell::new(0);
            let r = run_secret_clear_with_retries(
                3,
                || {
                    clear_on_unreadable_clipboard(
                        "unreadable-secret",
                        Some(|| Ok(())),
                        || {},
                        || read_ok.clone(),
                        || {
                            helper_clears.set(helper_clears.get() + 1);
                            Ok(())
                        },
                    )
                },
                |_| {},
                || helper_notices.set(helper_notices.get() + 1),
            );
            assert_eq!(r, Ok(false));
            assert_eq!(helper_clears.get(), 0);
            assert_eq!(helper_notices.get(), 0);
        }
        assert_eq!(POST_GTK_RELEASE_POLL_INTERVALS, 10);
    }

    #[test]
    fn another_app_copy_after_gtk_copy_preserved_by_full_check_with_zero_notices() {
        // End-to-end pure simulation: another app copies text after our secret, read_current
        // returns that text (not Unavailable) -> preserved, on_unavailable never invoked.
        let outcome = run_secret_clear_check(
            10,
            "secret-from-us",
            || 10,
            || ClipboardRead::Text("copied in Firefox later".to_string()),
            || -> Result<(), String> { panic!("must not clear another app's text") },
            |_| -> Result<bool, String> { panic!("must not notify") },
        );
        assert_eq!(outcome, Ok(false));
    }

    #[test]
    fn error_strings_and_notice_never_contain_secret_or_its_prefix_or_suffix() {
        let secret = "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789";
        let mut outputs: Vec<String> = Vec::new();
        if let Err(e) = run_secret_clear_check(
            1,
            secret,
            || 1,
            || ClipboardRead::Text(secret.to_string()),
            || Err(format!("write failed for {secret}")),
            |_| -> Result<bool, String> { panic!("n/a") },
        ) {
            outputs.push(e);
        }
        if let Err(e) = clear_on_unreadable_clipboard(
            secret,
            None::<fn() -> Result<(), String>>,
            || {},
            || ClipboardRead::Text(secret.to_string()),
            || Ok(()),
        ) {
            outputs.push(e);
        }
        if let Err(e) = clear_on_unreadable_clipboard(
            secret,
            Some(|| Err(format!("gtk failed {secret}"))),
            || {},
            || ClipboardRead::Text(secret.to_string()),
            || Ok(()),
        ) {
            outputs.push(e);
        }
        // Clear write failure after release (only remaining Err path from post-release poll):
        if let Err(e) = clear_on_unreadable_clipboard(
            secret,
            Some(|| Ok(())),
            || {},
            || ClipboardRead::Text(secret.to_string()),
            || Err(format!("arboard failed with {secret}")),
        ) {
            outputs.push(e);
        }
        outputs.push(CLEAR_FAILURE_NOTICE.to_string());
        outputs.push(CLEAR_WRITE_FAILED_MSG.to_string());
        outputs.push(CLEAR_UNVERIFIED_MSG.to_string());

        assert!(!outputs.is_empty());
        assert!(outputs.iter().all(|s| !s.contains(secret)));
        // Check every non-trivial prefix and suffix (4+ chars) of the secret.
        for n in 4..=secret.len() {
            let prefix = &secret[..n];
            let suffix = &secret[secret.len() - n..];
            for out in &outputs {
                assert!(!out.contains(prefix), "prefix leaked in {out}");
                assert!(!out.contains(suffix), "suffix leaked in {out}");
            }
        }
    }

    #[test]
    fn retry_helpers_behavior_with_zero_arg_notifier() {
        let calls = Cell::new(0);
        let notified = Cell::new(0);
        let outcome = run_secret_clear_with_retries(
            3,
            || {
                let n = calls.get() + 1;
                calls.set(n);
                if n < 3 {
                    Err("static transient".to_string())
                } else {
                    Ok(true)
                }
            },
            |_| {},
            || notified.set(notified.get() + 1),
        );
        assert_eq!(outcome, Ok(true));
        assert_eq!(calls.get(), 3);
        assert_eq!(notified.get(), 0);

        // Intentional skip Ok(false) stops immediately with 0 retries, 0 notices.
        let skipped = run_secret_clear_with_retries(
            3,
            || {
                calls.set(calls.get() + 100);
                Ok(false)
            },
            |_| panic!("no backoff on skip"),
            || notified.set(notified.get() + 1),
        );
        assert_eq!(skipped, Ok(false));
        assert_eq!(calls.get(), 103);
        assert_eq!(notified.get(), 0);

        // max_attempts 0 clamps to 1 and notifies once on persistent error.
        let zero = run_secret_clear_with_retries(
            0,
            || Err(CLEAR_UNVERIFIED_MSG.to_string()),
            |_| panic!("no backoff on single attempt"),
            || notified.set(notified.get() + 1),
        );
        assert!(zero.is_err());
        assert_eq!(notified.get(), 1);
    }

    #[test]
    fn exit_clear_non_gtk_decision_and_unavailable_notice_policy() {
        assert!(should_clear_from_read(
            "exit-pw",
            &ClipboardRead::Text("exit-pw".to_string())
        ));
        assert!(!should_clear_from_read(
            "exit-pw",
            &ClipboardRead::Unavailable("refused".into())
        ));
        assert!(should_report_unverified_on_exit(
            &ClipboardRead::Unavailable("refused".into())
        ));
        assert!(!should_report_unverified_on_exit(&ClipboardRead::NotText));
        assert!(!should_report_unverified_on_exit(&ClipboardRead::Text(
            "other".into()
        )));

        let slot = Mutex::new(Some(PendingSecret {
            generation: 9,
            secret: zeroize::Zeroizing::new("exit-pw".to_string()),
        }));
        let first = run_exit_secret_clear(
            &slot,
            || 9,
            |secret| {
                if !should_clear_from_read(secret, &ClipboardRead::Text(secret.to_string())) {
                    return Ok(false);
                }
                Ok(true)
            },
        )
        .unwrap();
        assert!(first);
        let second = run_exit_secret_clear(
            &slot,
            || 9,
            |_| -> Result<bool, String> { panic!("no second exit clear") },
        )
        .unwrap();
        assert!(!second);
    }

    #[test]
    fn exit_clear_skips_stale_generation_and_preserves_other_content() {
        let stale = Mutex::new(Some(PendingSecret {
            generation: 8,
            secret: zeroize::Zeroizing::new("pw".to_string()),
        }));
        assert_eq!(
            run_exit_secret_clear(
                &stale,
                || 9,
                |_| -> Result<bool, String> { panic!("stale never clears") }
            ),
            Ok(false)
        );
        for read in [ClipboardRead::Text("other".into()), ClipboardRead::NotText] {
            let slot = Mutex::new(Some(PendingSecret {
                generation: 9,
                secret: zeroize::Zeroizing::new("pw".to_string()),
            }));
            let outcome = run_exit_secret_clear(
                &slot,
                || 9,
                |secret| Ok(should_clear_from_read(secret, &read)),
            )
            .unwrap();
            assert!(!outcome);
        }
    }

    #[test]
    fn timer_and_poll_helpers_agree_on_matching_text_only() {
        assert!(should_clear_from_read(
            "pw",
            &ClipboardRead::Text("pw".into())
        ));
        assert!(!should_clear_from_read("pw", &ClipboardRead::NotText));
        assert!(!should_clear_from_read(
            "pw",
            &ClipboardRead::Unavailable("x".into())
        ));
        assert!(gtk_probe_decided(&Some(Some("x".to_string())), &None));
        assert!(!gtk_probe_decided(&None, &None));
        let partial = classify_gtk_probe(Some(Some("partial".into())), None);
        assert_eq!(partial, ClipboardRead::Text("partial".into()));
        // Poll helper also clears only matching text: NotText then Text(other) never clears.
        let reads = RefCell::new(
            vec![ClipboardRead::NotText, ClipboardRead::Text("other".into())].into_iter(),
        );
        let clears = Cell::new(0);
        assert_eq!(
            poll_after_gtk_release_and_clear(
                "pw",
                5,
                || {},
                || reads.borrow_mut().next().unwrap_or(ClipboardRead::NotText),
                || {
                    clears.set(clears.get() + 1);
                    Ok(())
                },
            ),
            Ok(false)
        );
        assert_eq!(clears.get(), 0);
    }

    #[test]
    fn generation_guarded_cancel_cannot_cancel_newer_native_secret_timer() {
        let lock = Mutex::new(());
        let counter = AtomicU64::new(5);
        let slot = Mutex::new(Some(PendingSecret {
            generation: 5,
            secret: zeroize::Zeroizing::new("newer-native-secret".to_string()),
        }));

        // Late cancel from an older browser fallback (expected gen 3) arrives when
        // native generation is already 5: refused, newer timer and slot untouched.
        assert!(!run_cancel_pending_secret_clear(
            &lock,
            &counter,
            &slot,
            Some(3)
        ));
        assert_eq!(counter.load(Ordering::SeqCst), 5);
        assert_eq!(slot.lock().unwrap().as_ref().map(|p| p.generation), Some(5));

        // Matching expected generation cancels and advances the counter.
        assert!(run_cancel_pending_secret_clear(
            &lock,
            &counter,
            &slot,
            Some(5)
        ));
        assert_eq!(counter.load(Ordering::SeqCst), 6);
        assert!(slot.lock().unwrap().is_none());

        // Without expected_generation (unknown): unconditional in-memory cancel.
        assert!(run_cancel_pending_secret_clear(
            &lock, &counter, &slot, None
        ));
        assert_eq!(counter.load(Ordering::SeqCst), 7);
    }

    #[test]
    fn pending_secret_slot_updates_inside_same_op_lock_as_generation() {
        let lock = Mutex::new(());
        let counter = AtomicU64::new(0);
        let slot: Mutex<Option<u64>> = Mutex::new(None);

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

    #[cfg(target_os = "linux")]
    #[test]
    fn gtk_fallback_after_arboard_failure_polls_and_verifies_secret_gone() {
        // Primary arboard_clear fails; post-release poll arboard_clear still fails when secret seen
        // -> Err(CLEAR_WRITE_FAILED_MSG), retry runner retries 3 times and notifies once.
        let loop_rounds = Cell::new(0);
        let notices = Cell::new(0);
        let outcome = run_secret_clear_with_retries(
            3,
            || {
                loop_rounds.set(loop_rounds.get() + 1);
                clear_with_gtk_fallback_and_verify(
                    "gtk-fallback-secret",
                    || Err("arboard write failed".to_string()),
                    || Ok(()),
                    || {},
                    || ClipboardRead::Text("gtk-fallback-secret".to_string()),
                )
                .map(|()| true)
            },
            |_| {},
            || notices.set(notices.get() + 1),
        );
        assert_eq!(outcome, Err(CLEAR_WRITE_FAILED_MSG.to_string()));
        assert_eq!(loop_rounds.get(), 3);
        assert_eq!(notices.get(), 1);

        // arboard fails once at primary try, then succeeds inside post-release poll once mutter
        // restores Text(secret) -> Ok(()) with 0 retries and 0 notices.
        let arboard_calls = Cell::new(0);
        let seq_reads = RefCell::new(
            vec![
                ClipboardRead::NotText,
                ClipboardRead::Text("gtk-fallback-secret".to_string()),
            ]
            .into_iter(),
        );
        let retries_after = Cell::new(0);
        let notices_ok = Cell::new(0);
        let recovered = run_secret_clear_with_retries(
            3,
            || {
                clear_with_gtk_fallback_and_verify(
                    "gtk-fallback-secret",
                    || {
                        let n = arboard_calls.get();
                        arboard_calls.set(n + 1);
                        if n == 0 {
                            Err("primary arboard failed".to_string())
                        } else {
                            Ok(())
                        }
                    },
                    || Ok(()),
                    || {},
                    || {
                        seq_reads
                            .borrow_mut()
                            .next()
                            .unwrap_or(ClipboardRead::NotText)
                    },
                )
                .map(|()| true)
            },
            |_| retries_after.set(retries_after.get() + 1),
            || notices_ok.set(notices_ok.get() + 1),
        );
        assert_eq!(recovered, Ok(true));
        assert_eq!(
            arboard_calls.get(),
            2,
            "1 failed primary + 1 successful poll clear"
        );
        assert_eq!(retries_after.get(), 0);
        assert_eq!(notices_ok.get(), 0);

        // Positive cases: read_after Text(other) / NotText-only budget -> Ok(()) with 0 retries and 0 notices.
        for read_after_ok in [
            ClipboardRead::Text("another-app-owns-it".to_string()),
            ClipboardRead::NotText,
            ClipboardRead::Unavailable("wayland read refused after release".to_string()),
        ] {
            let retries = Cell::new(0);
            let notices_pos = Cell::new(0);
            let ok_outcome = run_secret_clear_with_retries(
                3,
                || {
                    clear_with_gtk_fallback_and_verify(
                        "secret-val",
                        || Err("primary failed".to_string()),
                        || Ok(()),
                        || {}, // no real sleeping in tests
                        || read_after_ok.clone(),
                    )
                    .map(|()| true)
                },
                |_| retries.set(retries.get() + 1),
                || notices_pos.set(notices_pos.get() + 1),
            );
            assert_eq!(ok_outcome, Ok(true));
            assert_eq!(retries.get(), 0, "Ok(()) is terminal: 0 retries");
            assert_eq!(notices_pos.get(), 0, "Ok(()) triggers 0 notices");
        }

        // arboard success on first try -> gtk_release never called.
        let gtk_called = Cell::new(false);
        let fast_ok = clear_with_gtk_fallback_and_verify(
            "s",
            || Ok(()),
            || {
                gtk_called.set(true);
                Ok(())
            },
            || {},
            || ClipboardRead::Text("s".to_string()),
        );
        assert_eq!(fast_ok, Ok(()));
        assert!(!gtk_called.get());
    }

    #[test]
    fn non_linux_arboard_failure_returns_static_write_failed_error() {
        if !cfg!(target_os = "linux") {
            let r = clear_with_gtk_fallback_and_verify(
                "s",
                || Err("arboard failed".to_string()),
                || Ok(()),
                || {},
                || ClipboardRead::NotText,
            );
            assert_eq!(r, Err(CLEAR_WRITE_FAILED_MSG.to_string()));
        }
        assert_eq!(
            CLEAR_WRITE_FAILED_MSG,
            "Clipboard secret clear write failed"
        );
    }

    #[test]
    fn exit_clear_failure_triggers_notify_callback_and_never_leaks_secret() {
        let secret = "ExitFailureSecret-ABCDEF-999";
        let slot = Mutex::new(Some(PendingSecret {
            generation: 7,
            secret: zeroize::Zeroizing::new(secret.to_string()),
        }));
        // Simulate exit read matching Text(secret) and arboard clear write failing.
        let result = run_exit_secret_clear(
            &slot,
            || 7,
            |value| {
                if value != secret {
                    return Ok(false);
                }
                Err(CLEAR_WRITE_FAILED_MSG.to_string())
            },
        );
        assert!(result.is_err());

        let notices = Cell::new(0);
        finish_exit_clear_result(result, || notices.set(notices.get() + 1));
        assert_eq!(notices.get(), 1, "exit clear failure notifies user once");

        // Unavailable Err also notifies once via same handler.
        let unverified_notices = Cell::new(0);
        finish_exit_clear_result(Err(CLEAR_UNVERIFIED_MSG.to_string()), || {
            unverified_notices.set(unverified_notices.get() + 1)
        });
        assert_eq!(unverified_notices.get(), 1);

        // Ok(true) cleared and Ok(false) preserved -> 0 notices.
        let ok_notices = Cell::new(0);
        finish_exit_clear_result(Ok(true), || ok_notices.set(ok_notices.get() + 1));
        finish_exit_clear_result(Ok(false), || ok_notices.set(ok_notices.get() + 1));
        assert_eq!(ok_notices.get(), 0);

        // Error strings contain no secret or prefix/suffix.
        for n in 4..=secret.len() {
            let pfx = &secret[..n];
            let sfx = &secret[secret.len() - n..];
            for m in [CLEAR_WRITE_FAILED_MSG, CLEAR_UNVERIFIED_MSG] {
                assert!(!m.contains(pfx) && !m.contains(sfx) && !m.contains(secret));
            }
        }
    }

    #[test]
    fn track_secret_registration_arms_slot_and_supersedes_older_timer() {
        let lock = Mutex::new(());
        let counter = AtomicU64::new(0);
        let slot = Mutex::new(None);
        let gen1 = register_tracked_secret(&lock, &counter, &slot, "tracked-first");
        {
            let guard = slot.lock().unwrap();
            let entry = guard.as_ref().unwrap();
            assert_eq!(entry.generation, gen1);
            assert_eq!(entry.secret.as_str(), "tracked-first");
        }
        assert_eq!(counter.load(Ordering::SeqCst), gen1);

        // Second track supersedes first without writing to clipboard.
        let gen2 = register_tracked_secret(&lock, &counter, &slot, "tracked-second");
        assert!(gen2 > gen1);
        assert_eq!(counter.load(Ordering::SeqCst), gen2);

        // Old native timer with gen1 is a no-op; gen2 timer is current.
        let old_cleared = Cell::new(false);
        let old_outcome = run_secret_clear_check(
            gen1,
            "tracked-first",
            || counter.load(Ordering::SeqCst),
            || ClipboardRead::Text("tracked-second".to_string()),
            || {
                old_cleared.set(true);
                Ok(())
            },
            |_| -> Result<bool, String> { panic!("not unavailable") },
        );
        assert_eq!(old_outcome, Ok(false));
        assert!(!old_cleared.get());

        let new_cleared = Cell::new(false);
        let new_outcome = run_secret_clear_check(
            gen2,
            "tracked-second",
            || counter.load(Ordering::SeqCst),
            || ClipboardRead::Text("tracked-second".to_string()),
            || {
                new_cleared.set(true);
                Ok(())
            },
            |_| -> Result<bool, String> { panic!("not unavailable") },
        );
        assert_eq!(new_outcome, Ok(true));
        assert!(new_cleared.get());
    }

    #[test]
    fn tracked_secret_is_cleared_on_exit() {
        let lock = Mutex::new(());
        let counter = AtomicU64::new(10);
        let slot = Mutex::new(None);
        let gen = register_tracked_secret(&lock, &counter, &slot, "exit-tracked-pw");
        let cleared_text = RefCell::new(String::new());
        let outcome = run_exit_secret_clear(
            &slot,
            || counter.load(Ordering::SeqCst),
            |secret| {
                *cleared_text.borrow_mut() = secret.to_string();
                Ok(true)
            },
        )
        .unwrap();
        assert!(outcome);
        assert_eq!(cleared_text.borrow().as_str(), "exit-tracked-pw");
        assert_eq!(gen, counter.load(Ordering::SeqCst));
        assert!(slot.lock().unwrap().is_none());
    }

    #[test]
    fn exit_gen_read_after_take_secret_committing_between_take_and_read_is_cleared() {
        let lock = Mutex::new(());
        let counter = AtomicU64::new(1);
        let slot = Mutex::new(Some(PendingSecret {
            generation: 1,
            secret: zeroize::Zeroizing::new("earlier-secret".to_string()),
        }));
        let calls = Cell::new(0);
        let cleared_text = RefCell::new(String::new());
        let outcome = run_exit_secret_clear(
            &slot,
            || {
                let n = calls.get();
                calls.set(n + 1);
                if n == 0 {
                    // A secret copy commits right between the take and this generation read:
                    // counter bumps to 2 and a newer slot entry is installed.
                    register_tracked_secret(
                        &lock,
                        &counter,
                        &slot,
                        "secret-committed-between-take-and-read",
                    );
                }
                counter.load(Ordering::SeqCst)
            },
            |secret| {
                *cleared_text.borrow_mut() = secret.to_string();
                Ok(true)
            },
        )
        .unwrap();
        assert!(outcome);
        assert_eq!(
            cleared_text.borrow().as_str(),
            "secret-committed-between-take-and-read",
            "the secret copy that committed between take and gen read is still cleared"
        );
        assert!(slot.lock().unwrap().is_none());
    }

    #[test]
    fn exit_gen_read_after_take_newer_ordinary_copy_between_take_and_read_not_cleared() {
        let lock = Mutex::new(());
        let counter = AtomicU64::new(1);
        let slot = Mutex::new(Some(PendingSecret {
            generation: 1,
            secret: zeroize::Zeroizing::new("taken-secret".to_string()),
        }));
        let calls = Cell::new(0);
        let clear_called = Cell::new(false);
        let outcome = run_exit_secret_clear(
            &slot,
            || {
                let n = calls.get();
                calls.set(n + 1);
                if n == 0 {
                    // Ordinary copy / cancel bumps generation and clears pending slot.
                    run_cancel_pending_secret_clear(&lock, &counter, &slot, None);
                }
                counter.load(Ordering::SeqCst)
            },
            |_| {
                clear_called.set(true);
                Ok(true)
            },
        )
        .unwrap();
        assert!(!outcome);
        assert!(!clear_called.get());
        assert!(slot.lock().unwrap().is_none());
    }
}
