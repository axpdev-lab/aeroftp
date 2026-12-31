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
    serialized_write_with_generation(&CLIPBOARD_OP_LOCK, &SECRET_CLEAR_GENERATION, || {
        write_text_raw(text)
    })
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

fn read_with_arboard() -> ClipboardRead {
    let mut kept = CLIPBOARD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(clipboard) = kept.as_mut() else {
        return ClipboardRead::Unavailable("Clipboard connection not initialized".to_string());
    };
    match clipboard.get_text() {
        Ok(text) => ClipboardRead::Text(text),
        Err(arboard::Error::ContentNotAvailable) => ClipboardRead::NotText,
        Err(err) => ClipboardRead::Unavailable(format!("Clipboard read failed: {err}")),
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

/// Serialized write transaction used by `write_secret_with_clear` and tests:
/// holds `op_lock` across the write and generation assignment so concurrent
/// writes always receive generations in exact write order.
fn serialized_write_with_generation<W>(
    op_lock: &std::sync::Mutex<()>,
    generation_counter: &std::sync::atomic::AtomicU64,
    write: W,
) -> Result<u64, String>
where
    W: FnOnce() -> Result<(), String>,
{
    let _guard = op_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    write()?;
    Ok(generation_counter
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        .wrapping_add(1))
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

/// Write `text` on the clipboard and clear it after `clear_after_secs` unless
/// it has been replaced or superseded by another copy.
///
/// The initial write uses `write_text_returning_generation` (serialized with
/// `CLIPBOARD_OP_LOCK`, using GTK for an active window on Linux so Wayland
/// browsers can paste it). The delayed clear also acquires `CLIPBOARD_OP_LOCK`
/// and writes through `write_with_arboard("")` directly, never GTK, because by
/// then the user is usually in another app and Wayland drops GTK writes from
/// background windows.
///
/// The timer runs on the app async runtime and therefore outlives the window,
/// modal, or tab that started it. It is detached (not tied to any component)
/// and holds the secret only in `Zeroizing` memory, wiped when the task ends.
/// On process exit pending timer tasks end with the runtime; no extra exit-time
/// write is attempted, to avoid blocking shutdown on clipboard IPC.
pub fn write_secret_with_clear(text: String, clear_after_secs: Option<u64>) -> Result<(), String> {
    if text.is_empty() {
        return write_text(text);
    }
    let generation = write_text_returning_generation(text.clone())?;
    let delay = std::time::Duration::from_secs(normalize_secret_clear_secs(clear_after_secs));
    let secret = zeroize::Zeroizing::new(text);
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(delay).await;
        let _ = tauri::async_runtime::spawn_blocking(move || {
            let _ = serialized_secret_clear_check(
                &CLIPBOARD_OP_LOCK,
                generation,
                secret.as_str(),
                &SECRET_CLEAR_GENERATION,
                read_with_arboard,
                || write_with_arboard(String::new()),
            );
        })
        .await;
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use super::goes_through_gtk;
    use super::{
        normalize_secret_clear_secs, run_secret_clear_check, serialized_secret_clear_check,
        serialized_write_with_generation, should_clear_from_read, ClipboardRead,
        DEFAULT_SECRET_CLEAR_SECS, SECRET_CLEAR_GENERATION,
    };
    use std::cell::Cell;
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

        let gen_a = serialized_write_with_generation(&lock, &counter, || {
            *clipboard.lock().unwrap() = "secret-a".to_string();
            Ok(())
        })
        .unwrap();
        let gen_b = serialized_write_with_generation(&lock, &counter, || {
            *clipboard.lock().unwrap() = "secret-b".to_string();
            Ok(())
        })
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

        let gen_link = serialized_write_with_generation(&lock, &counter, || {
            *clipboard.lock().unwrap() = "https://example.org/share".to_string();
            Ok(())
        })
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
}
