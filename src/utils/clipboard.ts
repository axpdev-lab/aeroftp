// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { invoke } from '@tauri-apps/api/core';

/**
 * Put text on the system clipboard. The one way the app copies.
 *
 * It goes through the Rust `copy_to_clipboard` command first: under WebKitGTK
 * the web clipboard API needs a secure context and rejects often enough, with
 * no error the user can see, that a copy button using it looked like it worked
 * and copied nothing. `navigator.clipboard` is only the fallback when the
 * native command itself fails.
 *
 * Rejects when neither worked, so a caller that shows "copied" can show it
 * only after this resolves.
 */
export async function copyText(text: string): Promise<void> {
    try {
        await invoke('copy_to_clipboard', { text });
    } catch (nativeError) {
        if (typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
            await navigator.clipboard.writeText(text);
            return;
        }
        throw nativeError;
    }
}

/**
 * Copy a secret (password, token, TOTP secret/code, recovery code) to the
 * system clipboard with a Rust-owned 30-second auto-clear timer.
 *
 * The Rust timer outlives the window, modal, or tab that copied it, cancels
 * any earlier pending secret timer, and clears only if the clipboard still
 * holds that secret (falling back to clearing anyway when a background window
 * cannot read the clipboard on Wayland).
 *
 * Non-secret copies (links, paths, filenames, logs, hashes) must keep using
 * `copyText`. `navigator.clipboard` is only the fallback when the native
 * command itself fails; the web fallback cannot schedule the native timer.
 */
export async function copySecret(text: string, clearAfterSecs = 30): Promise<void> {
    try {
        await invoke('copy_secret_to_clipboard', { text, clearAfterSecs });
    } catch (nativeError) {
        if (typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
            await navigator.clipboard.writeText(text);
            return;
        }
        throw nativeError;
    }
}
