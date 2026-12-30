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

/// Put `text` on the clipboard, done when this returns.
///
/// One write: a second one from a thread of its own could put a copied secret
/// back after the user had replaced it. It blocks, so call it from the
/// blocking pool and never from the main thread, which does the GTK write.
pub fn write_text(text: String) -> Result<(), String> {
    write_text_raw(text)?;
    // Any new clipboard write from AeroFTP supersedes an earlier pending
    // secret-clear timer, so a non-secret link copied seconds later cannot be
    // wiped by the Wayland background-read fallback.
    SECRET_CLEAR_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    Ok(())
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

fn read_with_arboard() -> Result<String, String> {
    with_kept_arboard(|clipboard| {
        clipboard
            .get_text()
            .map_err(|e| format!("Clipboard read failed: {}", e))
    })
}

const DEFAULT_SECRET_CLEAR_SECS: u64 = 30;
const MIN_SECRET_CLEAR_SECS: u64 = 1;
const MAX_SECRET_CLEAR_SECS: u64 = 300;

/// Monotonic generation of the last secret copy. Any pending timer whose
/// generation is no longer current is a no-op, so an older timer can never
/// clear a newer secret or restart a newer countdown.
static SECRET_CLEAR_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn normalize_secret_clear_secs(clear_after_secs: Option<u64>) -> u64 {
    clear_after_secs
        .unwrap_or(DEFAULT_SECRET_CLEAR_SECS)
        .clamp(MIN_SECRET_CLEAR_SECS, MAX_SECRET_CLEAR_SECS)
}

/// Whether the clipboard should be cleared given what reading it returned.
///
/// On a successful read we clear only when the text still equals the copied
/// secret, so anything the user copied meanwhile is preserved. On a failed
/// read (for example a background window on Wayland where clipboard read is
/// refused, or an empty/non-text selection) we clear anyway as a deliberate
/// fallback: otherwise a copied secret could sit on the clipboard forever on
/// the exact compositors where background reads fail.
fn should_clear_from_read(secret: &str, read: &Result<String, String>) -> bool {
    if secret.is_empty() {
        return false;
    }
    match read {
        Ok(current) => current == secret,
        Err(_) => true,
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
    R: FnOnce() -> Result<String, String>,
    C: FnOnce() -> Result<(), String>,
{
    if secret.is_empty() || expected_generation != current_generation() {
        return Ok(false);
    }
    let read = read_current();
    // Re-check after the (potentially slow) read: a new copy may have landed
    // on another thread while we were reading the clipboard.
    if expected_generation != current_generation() {
        return Ok(false);
    }
    if !should_clear_from_read(secret, &read) {
        return Ok(false);
    }
    clear_clipboard()?;
    Ok(true)
}

/// Write `text` on the clipboard and clear it after `clear_after_secs` unless
/// it has been replaced or superseded by another secret copy.
///
/// The initial write uses `write_text` (GTK for an active window on Linux so
/// Wayland browsers can paste it). The delayed clear goes through
/// `write_with_arboard("")` directly, never GTK, because by then the user is
/// usually in another app and Wayland drops GTK writes from background windows.
///
/// The timer runs on the app async runtime and therefore outlives the window,
/// modal, or tab that started it. It is detached (not tied to any component)
/// and holds the secret only in `Zeroizing` memory, wiped when the task ends.
/// On process exit pending timer tasks end with the runtime; no extra exit-time
/// write is attempted, to avoid blocking shutdown on clipboard IPC.
pub fn write_secret_with_clear(text: String, clear_after_secs: Option<u64>) -> Result<(), String> {
    if text.is_empty() {
        SECRET_CLEAR_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        return write_text(text);
    }
    write_text(text.clone())?;
    let generation = SECRET_CLEAR_GENERATION
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        .wrapping_add(1);
    let delay = std::time::Duration::from_secs(normalize_secret_clear_secs(clear_after_secs));
    let secret = zeroize::Zeroizing::new(text);
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(delay).await;
        let _ = tauri::async_runtime::spawn_blocking(move || {
            let _ = run_secret_clear_check(
                generation,
                secret.as_str(),
                || SECRET_CLEAR_GENERATION.load(std::sync::atomic::Ordering::SeqCst),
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
        normalize_secret_clear_secs, run_secret_clear_check, should_clear_from_read,
        DEFAULT_SECRET_CLEAR_SECS, SECRET_CLEAR_GENERATION,
    };
    use std::cell::Cell;
    use std::sync::atomic::Ordering;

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
    fn should_clear_only_for_matching_or_unreadable_clipboard() {
        assert!(should_clear_from_read("pw", &Ok("pw".to_string())));
        assert!(!should_clear_from_read("pw", &Ok("other".to_string())));
        assert!(!should_clear_from_read("pw", &Ok(String::new())));
        assert!(!should_clear_from_read("pw", &Ok("PW".to_string())));
        // Wayland background read refused: fall back to clearing anyway.
        assert!(should_clear_from_read(
            "pw",
            &Err("clipboard read refused".to_string())
        ));
        assert!(!should_clear_from_read("", &Ok(String::new())));
        assert!(!should_clear_from_read("", &Err("refused".to_string())));
    }

    #[test]
    fn superseded_generation_never_reads_or_clears() {
        let cleared = Cell::new(false);
        let outcome = run_secret_clear_check(
            7,
            "old-secret",
            || 8,
            || -> Result<String, String> { panic!("read must not run for superseded timer") },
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
            || Ok("copied-password".to_string()),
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
            || Ok("https://example.org/link".to_string()),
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
            || Err("Wayland background read refused".to_string()),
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
            || Ok("first-secret".to_string()),
            || {
                cleared.set(true);
                Ok(())
            },
        );
        assert_eq!(outcome, Ok(false));
        assert!(!cleared.get());
    }

    #[test]
    fn empty_secret_never_clears_on_timer() {
        let cleared = Cell::new(false);
        let outcome = run_secret_clear_check(
            1,
            "",
            || 1,
            || Ok(String::new()),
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
            || Ok("secret".to_string()),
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
