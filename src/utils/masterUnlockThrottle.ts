// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * Seconds to wait before the next master-password check, when the unlock
 * error is the vault's wrong-password throttle (`THROTTLED:<seconds>`), else
 * null. Any other error, including a wrong password, is not a wait.
 */
export const parseMasterThrottle = (err: unknown): number | null => {
    const message = typeof err === 'string' ? err : String(err);
    const match = /^THROTTLED:(\d+)$/.exec(message.trim());
    if (!match) return null;
    const seconds = Number.parseInt(match[1], 10);
    return Number.isFinite(seconds) && seconds > 0 ? seconds : null;
};

/** Whole seconds left until `untilMs`, never below zero. */
export const throttleSecondsLeft = (untilMs: number, nowMs: number): number =>
    Math.max(0, Math.ceil((untilMs - nowMs) / 1000));
