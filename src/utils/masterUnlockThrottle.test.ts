// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
import { describe, expect, it } from 'vitest';
import { parseMasterThrottle, throttleSecondsLeft } from './masterUnlockThrottle';

describe('master unlock throttle', () => {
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
});
