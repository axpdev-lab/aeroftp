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
    // Kept for the life of the process: on X11 the text is served by the
    // process that copied it and is lost with its last `Clipboard`.
    static CLIPBOARD: std::sync::Mutex<Option<arboard::Clipboard>> = std::sync::Mutex::new(None);
    let mut kept = CLIPBOARD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let clipboard = match kept.as_mut() {
        Some(clipboard) => clipboard,
        None => kept.insert(
            arboard::Clipboard::new().map_err(|e| format!("Clipboard init failed: {}", e))?,
        ),
    };
    let written = clipboard
        .set_text(text)
        .map_err(|e| format!("Clipboard write failed: {}", e));
    if written.is_err() {
        // The next copy starts from a new connection.
        *kept = None;
    }
    written
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::goes_through_gtk;

    #[test]
    fn gtk_never_gets_the_clear_or_a_nul() {
        assert!(goes_through_gtk("https://example.org/s/1"));
        // The clear of a copied password: the user is in another app by then.
        assert!(!goes_through_gtk(""));
        assert!(!goes_through_gtk("a\0b"));
    }
}
