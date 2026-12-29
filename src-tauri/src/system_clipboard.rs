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

/// Put `text` on the clipboard, done when this returns.
///
/// One write: a second one from a thread of its own could put a copied secret
/// back after the user had replaced it. It blocks, so call it from the
/// blocking pool and never from the main thread, which does the GTK write.
pub fn write_text(text: String) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    if gtk::is_initialized() {
        return write_with_gtk(text);
    }
    write_with_arboard(text)
}

#[cfg(target_os = "linux")]
fn write_with_gtk(text: String) -> Result<(), String> {
    use std::sync::{mpsc, Arc, Mutex};

    // The text waits here, so a write that was given up on is taken back and
    // cannot happen later, over something the user copied meanwhile.
    let pending = Arc::new(Mutex::new(Some(text)));
    let for_main = Arc::clone(&pending);
    let (done, written) = mpsc::channel();
    // `idle_add_once` always runs on the main loop. `MainContext::invoke` may
    // run on this thread between two iterations, where GTK panics.
    gtk::glib::idle_add_once(move || {
        let mut waiting = for_main
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(text) = waiting.take() {
            gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD).set_text(&text);
            let _ = done.send(());
        }
    });
    if written
        .recv_timeout(std::time::Duration::from_secs(5))
        .is_ok()
    {
        return Ok(());
    }
    let given_up = pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
        .is_some();
    if given_up {
        Err("Clipboard write failed: the window did not answer".to_string())
    } else {
        // Written while the wait was ending.
        Ok(())
    }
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
