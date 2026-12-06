// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
import { readFileSync } from 'node:fs';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { parseMasterThrottle, throttleNowMs, throttleSecondsLeft } from './masterUnlockThrottle';

describe('master unlock throttle', () => {
    afterEach(() => {
        vi.useRealTimers();
    });

    it('reads the wait from the throttle error', () => {
        expect(parseMasterThrottle('THROTTLED:30')).toBe(30);
        expect(parseMasterThrottle({ toString: () => 'THROTTLED:60' })).toBe(60);
    });

    it('does not take other errors for a wait', () => {
        expect(parseMasterThrottle('Invalid master password')).toBeNull();
        expect(parseMasterThrottle('2FA_REQUIRED')).toBeNull();
        expect(parseMasterThrottle('THROTTLED:0')).toBeNull();
        expect(parseMasterThrottle('THROTTLED:')).toBeNull();
        expect(parseMasterThrottle('see THROTTLED:30 in the log')).toBeNull();
        expect(parseMasterThrottle(new Error('THROTTLED:900'))).toBeNull();
    });

    it('counts the seconds left, rounding up and stopping at zero', () => {
        expect(throttleSecondsLeft(10_000, 0)).toBe(10);
        expect(throttleSecondsLeft(10_000, 9_001)).toBe(1);
        expect(throttleSecondsLeft(10_000, 10_000)).toBe(0);
        expect(throttleSecondsLeft(10_000, 12_000)).toBe(0);
    });

    it('ends the countdown after the elapsed wait even when the wall clock moves backward', () => {
        vi.useFakeTimers({ toFake: ['Date', 'performance', 'setInterval', 'clearInterval'] });
        vi.setSystemTime(new Date('2026-12-06T12:00:00Z'));
        const until = throttleNowMs() + 30 * 1000;
        expect(throttleSecondsLeft(until, throttleNowMs())).toBe(30);

        // A clock correction of one hour backward, then the backend's 30 s pass.
        vi.setSystemTime(new Date('2026-12-06T11:00:00Z'));
        vi.advanceTimersByTime(29_000);
        expect(throttleSecondsLeft(until, throttleNowMs())).toBe(1);
        vi.advanceTimersByTime(1_000);
        expect(throttleSecondsLeft(until, throttleNowMs())).toBe(0);
    });

    it('keeps the lock screen countdown on the monotonic throttle clock', () => {
        const source = readFileSync(new URL('../components/LockScreen.tsx', import.meta.url), 'utf8');
        expect(source).not.toMatch(/Date\.now\(/);
        expect(source.match(/throttleNowMs\(\)/g)?.length ?? 0).toBeGreaterThanOrEqual(3);
    });
});
