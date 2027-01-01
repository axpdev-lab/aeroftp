// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { invoke } from '@tauri-apps/api/core';

interface PendingFallbackClear {
    secret: string;
    expiresAtMs: number;
    timer: ReturnType<typeof setTimeout> | null;
}

/**
 * ONE single FIFO queue for every clipboard operation issued by this module:
 * `copyText`, `copySecret`, and web-fallback clear jobs all enqueue here and
 * run strictly one at a time, in enqueue order.
 *
 * Consequences that eliminate whole classes of races by construction:
 * - An older slow/late-failing native `invoke` cannot finish its browser
 *   fallback AFTER a newer copy already ran: newer copies only start once the
 *   older job (including its web fallback write and timer setup) has finished.
 * - A fallback clear job never runs concurrently with a write job, so it can
 *   never clear a value that committed while a native `invoke` was pending,
 *   nor interleave `readText` with a newer write.
 * - A failed job never poisons the queue: `queueTail` always resolves.
 */
let queueTail: Promise<unknown> = Promise.resolve();

function enqueueClipboardTask<T>(task: () => Promise<T>): Promise<T> {
    const next = queueTail.then(task, task);
    queueTail = next.then(() => undefined, () => undefined);
    return next;
}

let fallbackPending: PendingFallbackClear | null = null;
let fallbackGeneration = 0;
// Last generation returned by a successful native copy_secret_to_clipboard,
// used to guard cancel_secret_clipboard_clear in Rust.
let lastNativeSecretGeneration: number | undefined;

function clearFallbackTimer(pending: PendingFallbackClear): void {
    if (pending.timer !== null) {
        clearTimeout(pending.timer);
        pending.timer = null;
    }
}

/** Must be called inside a FIFO job. */
function cancelFallbackSecretClear(): void {
    fallbackGeneration += 1;
    if (fallbackPending) {
        clearFallbackTimer(fallbackPending);
        fallbackPending = null;
    }
}

/**
 * Runs inside a FIFO job. `fallbackPending` stays set (truthy) for the whole
 * duration of async `readText` and `writeText('')`, and is only retired in the
 * `finally` block once the clear reaches a terminal outcome. Never blind-wipes
 * on a failed or unavailable `readText`.
 */
async function runFallbackClear(pending: PendingFallbackClear, expectedGeneration: number): Promise<void> {
    try {
        if (fallbackPending !== pending || expectedGeneration !== fallbackGeneration) return;
        const clip = typeof navigator !== 'undefined' ? navigator.clipboard : undefined;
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
    } finally {
        if (fallbackPending === pending) {
            clearFallbackTimer(pending);
            fallbackPending = null;
        }
    }
}

function armFallbackTimer(pending: PendingFallbackClear, delayMs: number): void {
    clearFallbackTimer(pending);
    const expectedGeneration = fallbackGeneration;
    pending.timer = setTimeout(() => {
        pending.timer = null;
        if (fallbackPending !== pending || expectedGeneration !== fallbackGeneration) return;
        void enqueueClipboardTask(() => runFallbackClear(pending, expectedGeneration)).catch(err => {
            console.warn('Clipboard secret fallback clear failed', err);
        });
    }, Math.max(0, delayMs));
}

/** Must be called inside a FIFO job. */
function scheduleFallbackSecretClear(secret: string, clearAfterSecs: number): void {
    cancelFallbackSecretClear();
    if (!secret) return;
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
 * Pause the pending timer while this write job runs inside the queue. The
 * record is kept so a double failure (neither native nor web committed) can
 * resume the remaining clear; success replaces or cancels it.
 */
function pausePendingFallbackTimer(): void {
    fallbackGeneration += 1;
    if (fallbackPending) clearFallbackTimer(fallbackPending);
}

function resumePausedFallbackTimerIfNeeded(): void {
    if (fallbackPending && fallbackPending.timer === null) {
        armFallbackTimer(fallbackPending, Math.max(0, fallbackPending.expiresAtMs - Date.now()));
    }
}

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
 * Put text on the system clipboard. The one way non-secret text is copied.
 *
 * Serialized through the single FIFO queue with `copySecret` and fallback
 * clears. Goes through `copy_to_clipboard` first and falls back to
 * `navigator.clipboard` only when native fails (also cancelling any web
 * fallback clear and superseding pending native secret timers).
 */
export async function copyText(text: string): Promise<void> {
    return enqueueClipboardTask(async () => {
        pausePendingFallbackTimer();
        let nativeOk = false;
        let nativeError: unknown;
        try {
            await invoke('copy_to_clipboard', { text });
            nativeOk = true;
        } catch (err) {
            nativeError = err;
        }
        if (nativeOk) {
            cancelFallbackSecretClear();
            return;
        }
        if (typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
            try {
                await navigator.clipboard.writeText(text);
            } catch (webError) {
                resumePausedFallbackTimerIfNeeded();
                throw webError;
            }
            cancelFallbackSecretClear();
            await cancelNativeSecretTimer();
            return;
        }
        resumePausedFallbackTimerIfNeeded();
        throw nativeError;
    });
}

/**
 * Copy a secret with a 30-second auto-clear timer (Rust-owned on native
 * success, module-level FIFO fallback timer on web fallback).
 *
 * On web fallback, the active clear timer is armed IMMEDIATELY after
 * `navigator.clipboard.writeText` resolves, BEFORE awaiting anything else,
 * inside a FIFO job that newer copies cannot overtake.
 */
export async function copySecret(text: string, clearAfterSecs = 30): Promise<void> {
    return enqueueClipboardTask(async () => {
        pausePendingFallbackTimer();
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
            cancelFallbackSecretClear();
            return;
        }
        if (typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
            try {
                await navigator.clipboard.writeText(text);
            } catch (webError) {
                resumePausedFallbackTimerIfNeeded();
                throw webError;
            }
            scheduleFallbackSecretClear(text, clearAfterSecs);
            await cancelNativeSecretTimer();
            return;
        }
        resumePausedFallbackTimerIfNeeded();
        throw nativeError;
    });
}
