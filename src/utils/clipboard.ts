// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { invoke } from '@tauri-apps/api/core';

/**
 * ONE single FIFO queue for clipboard operations issued by this module
 * (`copyText` and `copySecret`). Jobs run strictly one at a time in enqueue
 * order and a rejected job never poisons `clipboardOpQueue`.
 *
 * Rust owns EVERY secret-clear timer (never a JS timer here), including after
 * a browser `navigator.clipboard` fallback write, which registers with Rust
 * via `track_secret_clipboard`.
 */
let clipboardOpQueue: Promise<unknown> = Promise.resolve();

function enqueueClipboardTask<T>(task: () => Promise<T>): Promise<T> {
    const next = clipboardOpQueue.then(task, task);
    clipboardOpQueue = next.then(() => undefined, () => undefined);
    return next;
}

// Last generation returned by a successful native copy_secret_to_clipboard,
// used to guard cancel_secret_clipboard_clear in Rust from `copyText`.
let lastNativeSecretGeneration: number | undefined;

/** Best-effort, generation-guarded supersede of a pending Rust secret timer. */
async function cancelNativeSecretTimer(): Promise<void> {
    try {
        if (lastNativeSecretGeneration === undefined) {
            await invoke('cancel_secret_clipboard_clear');
        } else {
            await invoke('cancel_secret_clipboard_clear', { expectedGeneration: lastNativeSecretGeneration });
        }
    } catch {
        // Native IPC unavailable: Rust generation/readback checks still guard newer content.
    }
}

/**
 * Put non-secret text (links, paths, filenames, logs, hashes) on the system
 * clipboard, serialized on the FIFO queue. Goes through `copy_to_clipboard`
 * first and falls back to `navigator.clipboard` only when native fails, in
 * which case it also cancels any pending native secret timer via Rust.
 */
export async function copyText(text: string): Promise<void> {
    return enqueueClipboardTask(async () => {
        let nativeOk = false;
        let nativeError: unknown;
        try {
            await invoke('copy_to_clipboard', { text });
            nativeOk = true;
        } catch (err) {
            nativeError = err;
        }
        if (nativeOk) {
            // Native copy_to_clipboard already bumped the Rust generation and
            // cleared the pending secret registration inside the same lock.
            return;
        }
        if (typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
            await navigator.clipboard.writeText(text);
            await cancelNativeSecretTimer();
            return;
        }
        throw nativeError;
    });
}

/**
 * Copy a secret with a 30-second Rust-owned auto-clear timer, serialized on
 * the FIFO queue. NO JavaScript timer is ever started here.
 *
 * 1. Try native `copy_secret_to_clipboard` (Rust writes and arms its timer).
 * 2. If native write fails, fall back to `navigator.clipboard.writeText(text)`.
 *    - On browser write success, register with Rust via `track_secret_clipboard`
 *      (writes nothing itself; takes a new generation, so it automatically
 *      supersedes any older native timer; no `cancel_secret_clipboard_clear`).
 *    - If `track_secret_clipboard` fails after the browser write succeeded,
 *      try best-effort `navigator.clipboard.writeText('')` so the secret is not
 *      left on the clipboard, swallow secondary clear errors, and rethrow so
 *      the caller shows the copy as failed.
 *    - If BOTH native and browser writes fail: nothing changed on the
 *      clipboard, so any older native timer goes on untouched (no cancel call).
 */
export async function copySecret(text: string, clearAfterSecs = 30): Promise<void> {
    return enqueueClipboardTask(async () => {
        let nativeOk = false;
        let nativeError: unknown;
        try {
            const gen = await invoke<unknown>('copy_secret_to_clipboard', { text, clearAfterSecs });
            if (typeof gen === 'number' && Number.isFinite(gen)) {
                lastNativeSecretGeneration = gen;
            }
            nativeOk = true;
        } catch (err) {
            nativeError = err;
        }
        if (nativeOk) {
            return;
        }
        if (typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
            await navigator.clipboard.writeText(text);
            try {
                const trackedGen = await invoke<number | undefined>('track_secret_clipboard', { text, clearAfterSecs });
                if (typeof trackedGen === 'number') {
                    lastNativeSecretGeneration = trackedGen;
                }
            } catch (trackError) {
                try {
                    await navigator.clipboard.writeText('');
                } catch {
                    // Best-effort cleanup failed: swallow secondary error and
                    // still reject with the original tracking failure.
                }
                throw trackError;
            }
            return;
        }
        throw nativeError;
    });
}
