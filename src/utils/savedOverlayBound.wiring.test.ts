// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import app from '../App.tsx?raw';
import { describe, expect, it, vi } from 'vitest';
import type { ServerProfile } from '../types';
import { connectEndpoint, resolveSavedKeepWritten } from './legacyStartFolder';

// Both saved-profile connects resolve the keep-written answer through
// `resolveSavedKeepWritten` (legacyStartFolder.ts): the one-time Jianguoyun
// `dav` probe first, then the profile list, combined by `keepWrittenForConnect`.
// Each holds the connect attempt's token from before the probe until
// `runConnect` takes it over (`holdConnectAttempt` / `releaseHeldAttempt`), so
// Escape reaches the probe and everything after it; the behavior is pinned by
// connectAttemptHold.wiring.test.ts.
describe('App Jianguoyun dav probe wiring', () => {
    const CONNECTS = [
        { params: 'effectiveParams', bound: 'qcBound' },
        { params: 'normalizedParams', bound: 'savedBound' },
    ];

    it.each(CONNECTS)('resolves $bound through resolveSavedKeepWritten under a held attempt', ({ params, bound }) => {
        const call = `resolveSavedKeepWritten(${params}.savedServerId,`;
        const at = app.indexOf(call);
        expect(at, call).toBeGreaterThan(0);
        // The probe invoke carries the armed attempt's token, so a cancel
        // reaches the backend probe, and the endpoint this connect opens, so
        // an answer for another endpoint is not applied to it.
        const block = app.slice(at, at + 800);
        // One endpoint object, built from this path's own parameters, goes
        // to the probe and to the stored-answer fallback.
        const endpoint = bound === 'qcBound' ? 'qcEndpoint' : 'savedEndpoint';
        expect(app.slice(Math.max(0, at - 400), at)).toContain(`const ${endpoint} = connectEndpoint(${params});`);
        expect(block).toContain(`invoke<boolean | null>('settle_saved_jianguoyun_dav_folder', { savedServerId, expectedEndpoint: ${endpoint}, connectToken: probeToken })`);
        expect(block).toContain(`endpoint: ${endpoint},`);
        // The profile read is bound to the account the connect began in: the
        // saved path's scope took it at the click, the Quick Connect path at
        // its own start, and the helper reads the generation again after the
        // list (a switch since cancels the connect).
        const began = bound === 'qcBound' ? 'accountAtStart' : 'connectScope.accountAt';
        expect(block).toContain(`account: { before: ${began}, now: accountChangeGeneration },`);
        expect(app.slice(Math.max(0, at - 120), at)).toContain(`${bound} = await`);
        // The attempt is held before the helper and released only on its
        // failure (a connect takes it over otherwise), on both paths.
        const armed = app.lastIndexOf('const probeToken = holdConnectAttempt();', at);
        const ended = app.indexOf('releaseHeldAttempt(probeToken);', at);
        expect(armed, 'arm before resolve').toBeGreaterThan(0);
        expect(armed).toBeLessThan(at);
        expect(ended, 'end after resolve').toBeGreaterThan(at);
    });

    it('holds exactly the two saved-connect probes', () => {
        expect([...app.matchAll(/const probeToken = holdConnectAttempt\(\);/g)]).toHaveLength(2);
        expect([...app.matchAll(/resolveSavedKeepWritten\(/g)]).toHaveLength(2);
    });
});

// The sequence both connects run, exercised for real: the profile read is
// blocked until the settle promise resolves, and a certain "present" answer
// keeps the written `/dav` start folder even before the record lands.
it('the Quick Connect path takes the account generation when it begins', () => {
    const start = app.indexOf('  const connectToFtpImpl = async (');
    const head = app.slice(start, app.indexOf('resolveSavedKeepWritten(', start));
    expect(head).toContain('const accountAtStart = accountChangeGeneration();');
    expect(head.indexOf('const accountAtStart')).toBeLessThan(head.indexOf('await '));
});

describe('resolveSavedKeepWritten as the connects use it', () => {
    const davProfile = {
        id: 'srv_dav', name: 'Dav', host: 'https://dav.jianguoyun.com/dav', port: 443,
        protocol: 'webdav', providerId: 'jianguoyun', username: 'a@b.c', initialPath: '/dav/',
    } as ServerProfile;

    it('reads the profiles only after the settle answer lands; "present" keeps /dav', async () => {
        let release!: (answer: boolean | null) => void;
        const settle = vi.fn(() => new Promise<boolean | null>((resolve) => { release = resolve; }));
        const loadProfiles = vi.fn(async () => [davProfile]);
        const pending = resolveSavedKeepWritten('srv_dav', { settle, loadProfiles, endpoint: connectEndpoint(davProfile), account: { before: 2, now: () => 2 } });
        await Promise.resolve();
        expect(loadProfiles).not.toHaveBeenCalled();
        release(true);
        await expect(pending).resolves.toBe(true);
        expect(loadProfiles).toHaveBeenCalledTimes(1);
    });
});
