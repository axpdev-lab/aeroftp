// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { streamTimeoutSecs, watchSilence } from './aiChatStreamTimeout';

describe('streamTimeoutSecs', () => {
    it('gives a local model more time, and keeps what the user chose', () => {
        expect(streamTimeoutSecs(undefined, 'openai')).toBe(120);
        expect(streamTimeoutSecs(undefined, 'ollama')).toBe(600);
        expect(streamTimeoutSecs(120, 'ollama')).toBe(120);
        expect(streamTimeoutSecs(300, 'openai')).toBe(300);
    });
});

describe('watchSilence', () => {
    beforeEach(() => { vi.useFakeTimers(); });
    afterEach(() => { vi.useRealTimers(); });
    const failed = (silence: Promise<never>) => {
        const seen = { error: '' };
        silence.catch((error: Error) => { seen.error = error.message; });
        return seen;
    };

    it('never cuts a reply that keeps coming, however long it is', async () => {
        const watch = watchSilence(120);
        const seen = failed(watch.silence);
        for (let i = 0; i < 10; i++) { await vi.advanceTimersByTimeAsync(119_000); watch.heard(); }
        expect(seen.error).toBe('');
        await vi.advanceTimersByTimeAsync(120_000);
        expect(seen.error).toBe('Stream timeout after 120s');
    });

    it('fails when nothing ever comes', async () => {
        const seen = failed(watchSilence(120).silence);
        await vi.advanceTimersByTimeAsync(119_999);
        expect(seen.error).toBe('');
        await vi.advanceTimersByTimeAsync(1);
        expect(seen.error).toBe('Stream timeout after 120s');
    });

    it('leaves no timer behind once stopped', () => {
        const watch = watchSilence(120);
        watch.heard();
        watch.stop();
        expect(vi.getTimerCount()).toBe(0);
    });
});
