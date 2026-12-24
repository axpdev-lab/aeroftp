// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { transformWithOxc } from 'vite';
import { beforeAll, describe, expect, it } from 'vitest';
import APP from './App.tsx?raw';

/**
 * A tab switch shows the target tab at once and keeps the workspace connected,
 * while the backend still holds the tab being left. The capabilities read in
 * that window are the old provider's: from Google Drive to a cached Fastly tab
 * they said "keeps versions", and the S3 trash button showed for a moment.
 *
 * These tests run the statements of App.tsx itself (the effect, the reader and
 * the parts of switchSession that move the tab) over a small state holder.
 */

/** The source from `start` up to `end`; `end` itself is included on request. */
function between(source: string, start: string, end: string, withEnd = false): string {
    const from = source.indexOf(start);
    expect(from, start).toBeGreaterThan(-1);
    const to = source.indexOf(end, from + start.length);
    expect(to, end).toBeGreaterThan(from);
    return source.slice(from, withEnd ? to + end.length : to);
}

const SWITCH = between(APP, '  const switchSession = async', '\n  const activateSavedSession');
const EFFECT_DEPS = '}, [isConnected, liveConnectionParams.protocol]);';
const LEAVE = 'const leaveNothingActive = () => {';

const parts = {
    reader: between(APP, 'const refreshProviderCaps = useLatestCallback(', '\n  useEffect(() => {'),
    effect: between(APP, 'useEffect(() => {\n    if (isConnected) {\n', EFFECT_DEPS, true),
    begin: between(SWITCH, 'setActiveSessionId(sessionId);', 'const reconnectLogId'),
    connected: between(SWITCH, "setSessions(prev => prev.map(s => s.id === sessionId ? { ...s, status: 'connected' } : s));", 'setIsConnected(true);', true),
    lastRead: between(SWITCH, 'void refreshProviderCaps(protocol);', '\n'),
    leave: between(SWITCH, LEAVE, '\n    };', true),
};
// Every way a switch ends without its target: cancelled scope, cancelled
// listing, cancelled reconnect, failed reconnect.
const endings = [...SWITCH.matchAll(/if \(ownsWorkspace\) \{[\s\S]*?leaveNothingActive\(\);\s*\}/g)].map(m => m[0]);

const js: Record<string, string> = {};
beforeAll(async () => {
    for (const [name, source] of [...Object.entries(parts), ...endings.map((s, i) => [`ending${i}`, s])]) {
        js[name] = (await transformWithOxc(source, `${name}.ts`)).code;
    }
});

type Caps = { versions: boolean };
type Tab = { id: string; status: string; connectionParams: { protocol: string } };
type Backend = 'drive' | 'aws' | 'fastly' | null;

const tab = (id: string, protocol: string, status: string): Tab => ({ id, status, connectionParams: { protocol } });
const settle = () => new Promise<void>(resolve => { setTimeout(resolve, 0); });

function workspace(tabs: Tab[], active: string | null, isConnected: boolean, backend: Backend) {
    const state = { tabs, active, isConnected, backend, caps: { versions: false } as Caps };
    const reads: Backend[] = [];
    let trashShown = false;
    let deps: unknown[] | null = null;
    const providerCapsVersionRef = { current: 0 };
    const activeProtocol = () => state.tabs.find(t => t.id === state.active)?.connectionParams.protocol;
    const look = () => {
        if (state.isConnected && activeProtocol() === 's3' && state.caps.versions) trashShown = true;
    };
    const invoke = async (command: string) => {
        if (command !== 'provider_supports_versions') return false;
        reads.push(state.backend);
        if (!state.backend) throw new Error('Not connected to any provider');
        return state.backend !== 'fastly';
    };
    const noop = () => {};
    const run = (code: string, extra: Record<string, unknown> = {}) => {
        const scope: Record<string, unknown> = {
            sessions: state.tabs,
            activeSessionId: state.active,
            isConnected: state.isConnected,
            liveConnectionParams: { protocol: activeProtocol() },
            providerCapsVersionRef,
            setSessions: (next: (prev: Tab[]) => Tab[]) => { state.tabs = next(state.tabs); },
            setActiveSessionId: (id: string | null) => { state.active = id; },
            setIsConnected: (value: boolean) => { state.isConnected = value; },
            setProviderCaps: (caps: Caps) => { state.caps = caps; look(); },
            useLatestCallback: (fn: unknown) => fn,
            isSshProtocol: (p: string) => p === 'sftp' || p === 'scp',
            isOAuthProvider: (p: string) => p === 'googledrive',
            isFourSharedProvider: () => false,
            usesProviderApi: () => true,
            invoke,
            quotaVersionRef: { current: 0 },
            quotaConnectionRef: { current: 0 },
            ...Object.fromEntries([
                'releaseRemoteNavigation', 'setShowRemotePanel', 'dropQuotaRefresh', 'setStorageQuota', 'setLockedFiles',
                'setRemoteFiles', 'setLocalFiles', 'setCurrentRemotePath', 'setCurrentLocalPath', 'setConnectionParams',
                'setSelectedRemoteFiles', 'setSelectedLocalFiles', 'setRemoteSearchResults', 'setIsSyncNavigation',
                'setSyncBasePaths', 'setAeroVaultOverlaySession', 'confirmBackendConnection',
            ].map(name => [name, noop])),
            ...extra,
        };
        return new Function(...Object.keys(scope), code)(...Object.values(scope));
    };
    const reader = () => run(`${js.reader}\nreturn refreshProviderCaps;`) as (protocol?: string) => Promise<void>;
    /** One commit: the effect runs when what it depends on changed. */
    const render = async () => {
        run(js.effect, {
            refreshProviderCaps: reader(),
            useEffect: (effect: () => void, next: unknown[]) => {
                const changed = !deps || next.some((value, i) => !Object.is(value, deps![i]));
                deps = next;
                if (changed) effect();
            },
        });
        await settle();
        look();
    };
    const target = (id: string) => ({ sessionId: id, targetSession: state.tabs.find(t => t.id === id) });
    return {
        state, reads, render,
        trashWasShown: () => trashShown,
        begin: async (id: string) => { run(js.begin, target(id)); await render(); },
        finish: async (id: string) => {
            run(js.connected, target(id));
            run(js.lastRead, { refreshProviderCaps: reader(), protocol: activeProtocol() });
            await render();
        },
        endWithout: async (id: string, ending: number) => {
            run(`${js.leave}\n${js[`ending${ending}`]}`, { ...target(id), ownsWorkspace: true });
            await render();
        },
    };
}

describe('provider capabilities while a tab switch reconnects', () => {
    it('never shows the trash of the tab being left, from Google Drive to a cached Fastly tab', async () => {
        const w = workspace([tab('drive', 'googledrive', 'connected'), tab('fastly', 's3', 'cached')], 'drive', true, 'drive');
        await w.render();
        expect(w.state.caps.versions).toBe(true);
        w.reads.length = 0;

        // The backend is still Google Drive: nothing may be read from it.
        await w.begin('fastly');
        expect(w.state).toMatchObject({ active: 'fastly', isConnected: true });
        expect(w.trashWasShown()).toBe(false);
        expect(w.state.caps.versions).toBe(false);
        expect(w.reads).toEqual([]);

        w.state.backend = 'fastly';
        await w.finish('fastly');
        expect(w.trashWasShown()).toBe(false);
        expect(w.reads).toEqual(['fastly']);
    });

    it('reads the capabilities of the new backend once the switch is over', async () => {
        for (const [from, protocol, backend] of [['drive', 'googledrive', 'drive'], ['fastly', 's3', 'fastly']] as const) {
            const w = workspace([tab(from, protocol, 'connected'), tab('aws', 's3', 'cached')], from, true, backend);
            await w.render();
            await w.begin('aws');
            expect(w.state.caps.versions, from).toBe(false);
            w.state.backend = 'aws';
            await w.finish('aws');
            expect(w.state.caps.versions, from).toBe(true);
            expect(w.trashWasShown(), from).toBe(true);
        }
    });

    it('reads them on a new connection and on a parked tab that reconnects', async () => {
        const fresh = workspace([], null, false, null);
        await fresh.render();
        expect(fresh.reads).toEqual([]);
        fresh.state.backend = 'aws';
        fresh.state.tabs = [tab('aws', 's3', 'connected')];
        fresh.state.active = 'aws';
        fresh.state.isConnected = true;
        await fresh.render();
        expect(fresh.state.caps.versions).toBe(true);

        const parked = workspace([tab('aws', 's3', 'cached')], null, false, null);
        await parked.render();
        await parked.begin('aws');
        expect(parked.reads).toEqual([]);
        parked.state.backend = 'aws';
        await parked.finish('aws');
        expect(parked.state.caps.versions).toBe(true);
    });

    it('keeps the trash hidden when the switch fails or is cancelled', async () => {
        expect(endings).toHaveLength(4);
        for (let ending = 0; ending < endings.length; ending++) {
            // The old backend may still answer, or be gone already.
            for (const left of ['drive', null] as const) {
                const w = workspace([tab('drive', 'googledrive', 'connected'), tab('fastly', 's3', 'cached')], 'drive', true, 'drive');
                await w.render();
                await w.begin('fastly');
                w.state.backend = left;
                await w.endWithout('fastly', ending);
                expect(w.state).toMatchObject({ active: null, isConnected: false });
                expect(w.state.tabs.find(t => t.id === 'fastly')?.status).toBe('cached');
                expect(w.state.caps.versions).toBe(false);
                expect(w.trashWasShown()).toBe(false);
            }
        }
    });
});
