// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import app from '../App.tsx?raw';
import { describe, expect, it, vi } from 'vitest';
import type { ServerProfile } from '../types';
import { resolveSavedKeepWritten } from './legacyStartFolder';

// Both saved-profile connects resolve the keep-written answer through
// `resolveSavedKeepWritten` (legacyStartFolder.ts): the one-time Jianguoyun
// `dav` probe first, then the profile list, combined by `keepWrittenForConnect`.
// Each arms the connect attempt's token before the probe so Escape reaches it
// (`beginConnectAttempt` / `endConnectAttempt`), and a cancelled probe never
// reaches `runConnect`.
describe('App Jianguoyun dav probe wiring', () => {
    const CONNECTS = [
        { params: 'effectiveParams', bound: 'qcBound' },
        { params: 'normalizedParams', bound: 'savedBound' },
    ];

    it.each(CONNECTS)('resolves $bound through resolveSavedKeepWritten under an armed attempt', ({ params, bound }) => {
        const call = `resolveSavedKeepWritten(${params}.savedServerId,`;
        const at = app.indexOf(call);
        expect(at, call).toBeGreaterThan(0);
        // The probe invoke carries the armed attempt's token, so a cancel
        // reaches the backend probe.
        const block = app.slice(at, at + 700);
        expect(block).toContain(`invoke<boolean | null>('settle_saved_jianguoyun_dav_folder', { savedServerId, connectToken: probeToken })`);
        expect(app.slice(Math.max(0, at - 120), at)).toContain(`${bound} = await`);
        // The attempt is armed before the helper and ended after it, on both paths.
        const armed = app.lastIndexOf('const probeToken = beginConnectAttempt();', at);
        const ended = app.indexOf('endConnectAttempt(probeToken);', at);
        expect(armed, 'arm before resolve').toBeGreaterThan(0);
        expect(armed).toBeLessThan(at);
        expect(ended, 'end after resolve').toBeGreaterThan(at);
    });

    it('arms exactly the two saved-connect probes', () => {
        expect([...app.matchAll(/const probeToken = beginConnectAttempt\(\);/g)]).toHaveLength(2);
        expect([...app.matchAll(/resolveSavedKeepWritten\(/g)]).toHaveLength(2);
    });
});

// The sequence both connects run, exercised for real: the profile read is
// blocked until the settle promise resolves, and a certain "present" answer
// keeps the written `/dav` start folder even before the record lands.
describe('resolveSavedKeepWritten as the connects use it', () => {
    const davProfile = {
        id: 'srv_dav', name: 'Dav', host: 'https://dav.jianguoyun.com/dav', port: 443,
        protocol: 'webdav', providerId: 'jianguoyun', username: 'a@b.c', initialPath: '/dav/',
    } as ServerProfile;

    it('reads the profiles only after the settle answer lands; "present" keeps /dav', async () => {
        let release!: (answer: boolean | null) => void;
        const settle = vi.fn(() => new Promise<boolean | null>((resolve) => { release = resolve; }));
        const loadProfiles = vi.fn(async () => [davProfile]);
        const pending = resolveSavedKeepWritten('srv_dav', { settle, loadProfiles });
        await Promise.resolve();
        expect(loadProfiles).not.toHaveBeenCalled();
        release(true);
        await expect(pending).resolves.toBe(true);
        expect(loadProfiles).toHaveBeenCalledTimes(1);
    });
});
