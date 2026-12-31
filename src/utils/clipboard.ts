// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { invoke } from '@tauri-apps/api/core';

interface PendingFallbackClear {
    secret: string;
    expiresAtMs: number;
    timer: ReturnType<typeof setTimeout> | null;
}

let fallbackPending: PendingFallbackClear | null = null;
// Generation of the browser timer/readText callbacks only. Never compared
// against per-write tokens.
let fallbackGeneration = 0;
// Monotonic per-write tokens, independent of timer generation bumps.
let writeTokenCounter = 0;
// Highest write token known to have committed a write to the clipboard.
let lastCommittedToken = 0;
let inFlightWrites = 0;

function clearFallbackTimer(pending: PendingFallbackClear): void {
    if (pending.timer !== null) {
        clearTimeout(pending.timer);
        pending.timer = null;
    }
}

function cancelFallbackSecretClear(): void {
    fallbackGeneration += 1;
    if (fallbackPending) {
        clearFallbackTimer(fallbackPending);
        fallbackPending = null;
    }
}

async function runFallbackClear(pending: PendingFallbackClear, expectedGeneration: number): Promise<void> {
    if (fallbackPending !== pending || expectedGeneration !== fallbackGeneration) return;
    // One-shot timer: retire the entry now so a late resolution cannot re-arm
    // it, while keeping `fallbackGeneration` unchanged until a newer copy so
    // this clear can still proceed if it is still current after `readText`.
    fallbackPending = null;

    const clip = typeof navigator !== 'undefined' ? navigator.clipboard : undefined;
    // Never clear blindly when web read is unavailable or refused: in a
    // background window readText often rejects even when newer user content
    // sits on the clipboard. Preserving unknown content beats wiping it.
    if (!clip?.writeText || typeof clip.readText !== 'function') return;

    let current: string;
    try {
        current = await clip.readText();
    } catch {
        return;
    }
    if (expectedGeneration !== fallbackGeneration || current !== pending.secret) return;
    try {
        await clip.writeText('');
    } catch (err) {
        // Never leave an unhandled rejection on a timer callback.
        console.warn('Clipboard secret fallback clear failed', err);
    }
}

function armFallbackTimer(pending: PendingFallbackClear, delayMs: number): void {
    clearFallbackTimer(pending);
    const expectedGeneration = fallbackGeneration;
    pending.timer = setTimeout(() => {
        pending.timer = null;
        if (fallbackPending !== pending || expectedGeneration !== fallbackGeneration) return;
        void runFallbackClear(pending, expectedGeneration).catch(err => {
            console.warn('Clipboard secret fallback clear failed', err);
        });
    }, Math.max(0, delayMs));
}

function scheduleFallbackSecretClear(secret: string, clearAfterSecs: number): void {
    if (!secret) {
        cancelFallbackSecretClear();
        return;
    }
    fallbackGeneration += 1;
    if (fallbackPending) clearFallbackTimer(fallbackPending);
    const delayMs = Math.min(300, Math.max(1, Math.floor(clearAfterSecs || 30))) * 1000;
    const pending: PendingFallbackClear = {
        secret,
        expiresAtMs: Date.now() + delayMs,
        timer: null,
    };
    fallbackPending = pending;
    armFallbackTimer(pending, delayMs);
}

/**
 * Pause the pending browser fallback timer and bump the generation BEFORE a
 * native write starts. The native write commits in Rust before the invoke
 * promise resolves, so a timer left running could otherwise fire in that gap
 * and clear the freshly committed write. The pending record is kept so that if
 * BOTH native and browser writes fail we can resume it in `endClipboardWrite`.
 */
function beginClipboardWrite(): number {
    const token = ++writeTokenCounter;
    inFlightWrites += 1;
    fallbackGeneration += 1;
    if (fallbackPending) clearFallbackTimer(fallbackPending);
    return token;
}

type WriteOutcome = 'native' | 'web-nonsecret' | 'web-secret' | 'failed';

/**
 * Finalize a clipboard write attempt. Failed attempts committed nothing, so
 * they never cancel a newer timer, never touch `lastCommittedToken`, and only
 * resume an older paused timer once no write is still in flight. Committed
 * outcomes apply only if this is the latest committed write, so an older slow
 * copyText cannot cancel or clear a newer web-secret timer.
 */
async function endClipboardWrite(
    token: number,
    outcome: WriteOutcome,
    text: string,
    clearAfterSecs: number,
): Promise<void> {
    inFlightWrites = Math.max(0, inFlightWrites - 1);
    if (outcome === 'failed') {
        if (inFlightWrites === 0 && fallbackPending && fallbackPending.timer === null) {
            const remainingMs = Math.max(0, fallbackPending.expiresAtMs - Date.now());
            armFallbackTimer(fallbackPending, remainingMs);
        }
        return;
    }

    if (token < lastCommittedToken) return;
    lastCommittedToken = token;

    if (outcome === 'web-secret') {
        scheduleFallbackSecretClear(text, clearAfterSecs);
        await cancelNativeSecretTimer();
    } else {
        cancelFallbackSecretClear();
        if (outcome === 'web-nonsecret') await cancelNativeSecretTimer();
    }
}

/** Best-effort supersede of a pending Rust secret timer after a browser copy. */
async function cancelNativeSecretTimer(): Promise<void> {
    try {
        await invoke('cancel_secret_clipboard_clear');
    } catch {
        // Native IPC is unavailable: readback comparison in Rust still guards
        // newer text on a readable clipboard.
    }
}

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
    const token = beginClipboardWrite();
    let nativeOk = false;
    let nativeError: unknown;
    try {
        await invoke('copy_to_clipboard', { text });
        nativeOk = true;
    } catch (err) {
        nativeError = err;
    }
    if (nativeOk) {
        await endClipboardWrite(token, 'native', text, 0);
        return;
    }
    if (typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
        try {
            await navigator.clipboard.writeText(text);
        } catch (webError) {
            await endClipboardWrite(token, 'failed', text, 0);
            throw webError;
        }
        await endClipboardWrite(token, 'web-nonsecret', text, 0);
        return;
    }
    await endClipboardWrite(token, 'failed', text, 0);
    throw nativeError;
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
 * `copyText`. When the native command fails and `navigator.clipboard` succeeds,
 * a module-level fallback timer schedules the equivalent delayed clear and any
 * older native timer is cancelled.
 */
export async function copySecret(text: string, clearAfterSecs = 30): Promise<void> {
    const token = beginClipboardWrite();
    let nativeOk = false;
    let nativeError: unknown;
    try {
        await invoke('copy_secret_to_clipboard', { text, clearAfterSecs });
        nativeOk = true;
    } catch (err) {
        nativeError = err;
    }
    if (nativeOk) {
        await endClipboardWrite(token, 'native', text, clearAfterSecs);
        return;
    }
    if (typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
        try {
            await navigator.clipboard.writeText(text);
        } catch (webError) {
            await endClipboardWrite(token, 'failed', text, clearAfterSecs);
            throw webError;
        }
        await endClipboardWrite(token, 'web-secret', text, clearAfterSecs);
        return;
    }
    await endClipboardWrite(token, 'failed', text, clearAfterSecs);
    throw nativeError;
}
