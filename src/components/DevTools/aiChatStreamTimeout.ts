// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import type { AIProviderType } from '../../types/ai';

export const DEFAULT_STREAM_TIMEOUT_SECS = 120;
/** A model on the CPU reads the whole request before its first word, and that alone can take minutes. */
export const OLLAMA_STREAM_TIMEOUT_SECS = 600;

/** How long a stream may stay silent. What the user chose holds for every provider. */
export function streamTimeoutSecs(chosen: number | undefined, provider: AIProviderType): number {
    return chosen ?? (provider === 'ollama' ? OLLAMA_STREAM_TIMEOUT_SECS : DEFAULT_STREAM_TIMEOUT_SECS);
}

/** Rejects `silence` when `heard` is not called for `secs` seconds, so a long reply that keeps coming is never cut. */
export function watchSilence(secs: number): { silence: Promise<never>; heard: () => void; stop: () => void } {
    let handle: ReturnType<typeof setTimeout> | undefined;
    let fail: (error: Error) => void = () => {};
    const silence = new Promise<never>((_, reject) => { fail = reject; });
    const stop = () => clearTimeout(handle);
    const heard = () => {
        stop();
        handle = setTimeout(() => fail(new Error(`Stream timeout after ${Math.round(secs)}s`)), secs * 1000);
    };
    heard();
    return { silence, heard, stop };
}
