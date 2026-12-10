// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// One cancellation lifetime for a saved connect (tracker Requested 241,
// review 4604 F4/T10): the Jianguoyun `dav` probe, the profile read and the
// preparation before the connect command run under one held attempt that
// `cancellableConnect` takes over. Escape anywhere in that stretch stops the
// connect: `provider_connect` is never sent. The App's own connect-attempt
// machinery and each saved-connect path's probe block run here as written;
// only the IPC and the profile list are scripted.

import { transformWithOxc } from 'vite';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import app from '../App.tsx?raw';
import { ConnectScope } from '../gui/connectScope';
import {
    CONNECT_CANCELLED_MARKER, CONNECT_HARD_TIMEOUT_MARKER, CONNECT_SUPERSEDED_MARKER, ConnectEarlierNotStoppedError,
    isConnectCancelledError, isConnectEarlierNotStoppedError, isConnectHardTimeoutError, isConnectSupersededError,
} from './connectCancel';
import { resolveSavedKeepWritten } from './legacyStartFolder';

const slice = (start: string, end: string): string => {
    const from = app.indexOf(start);
    const to = app.indexOf(end, from);
    if (from < 0 || to < 0) throw new Error(`Missing App block: ${start}`);
    return app.slice(from, to);
};
// The connect-attempt machinery, from the cancel to the cancellable wrapper.
const MACHINERY = slice(
    '  const cancelActiveConnect = useCallback(async () => {',
    '  // Whether the live connection is an SFTP profile that went on over SCP',
);
const PATHS = [
    { name: 'connectToFtp', block: slice('        let qcBound = false;', '        const resolvedRemoteDir = startAndScope(') },
    { name: 'saved-server connect', block: slice('                    let savedBound = false;', '                    const resolvedSavedInitialPath = startAndScope(') },
];

const deferred = <T,>() => {
    let resolve!: (value: T) => void;
    let reject!: (error: Error) => void;
    const promise = new Promise<T>((ok, fail) => { resolve = ok; reject = fail; });
    return { promise, resolve, reject };
};

interface Script {
    settle: (token: string) => Promise<boolean | null>;
    loadProfiles: () => Promise<unknown[]>;
    prepare: () => Promise<void>;
}

const invoke = vi.fn();
const notify = { info: vi.fn(), error: vi.fn() };
let calls: { command: string; token?: string }[];

async function build(block: string, script: Script) {
    const body = `${MACHINERY}
const flow = async () => {
  let heldProbeToken = null;
  let savedHeldProbeToken = null;
  try {
${block}
    await script.prepare();
    return await cancellableConnect((token) => invoke('provider_connect', { params: { connectToken: token } }));
  } catch (error) {
    if (isConnectCancelledError(error)) return 'cancelled';
    throw error;
  } finally {
    if (heldProbeToken) releaseHeldAttempt(heldProbeToken);
    if (savedHeldProbeToken) releaseHeldAttempt(savedHeldProbeToken);
  }
};
return { flow, cancelActiveConnect, activeConnectTokenRef };`;
    const { code } = await transformWithOxc(body, 'connect-attempt-hold.ts');
    let n = 0;
    const context: Record<string, unknown> = {
        useCallback: <F,>(f: F) => f,
        useRef: <V,>(current: V) => ({ current }),
        useLatestCallback: <F,>(f: F) => f,
        activeConnectTokenRef: { current: null },
        connectCancelledRef: { current: false },
        stillConnectingTimerRef: { current: null },
        extendHardTimeoutRef: { current: null },
        remoteConnectPhaseVersionRef: { current: 0 },
        setStillConnecting: vi.fn(),
        makeConnectToken: () => `token-${++n}`,
        STILL_CONNECTING_DELAY_MS: 8000,
        CONNECT_HARD_TIMEOUT_MS: 120000,
        replacingBackend: () => () => undefined,
        logger: { debug: vi.fn() },
        invoke, notify, t: (key: string) => key,
        CONNECT_CANCELLED_MARKER, CONNECT_HARD_TIMEOUT_MARKER, CONNECT_SUPERSEDED_MARKER, ConnectEarlierNotStoppedError,
        isConnectCancelledError, isConnectEarlierNotStoppedError, isConnectHardTimeoutError, isConnectSupersededError,
        resolveSavedKeepWritten,
        loadSavedServerProfiles: () => script.loadProfiles(),
        effectiveParams: { savedServerId: 'srv_dav' },
        normalizedParams: { savedServerId: 'srv_dav' },
        connectScope: new ConnectScope(),
        script,
    };
    return new Function(...Object.keys(context), code)(...Object.values(context)) as {
        flow: () => Promise<unknown>;
        cancelActiveConnect: () => Promise<void>;
        activeConnectTokenRef: { current: string | null };
    };
}

const PROFILES = [{ id: 'srv_dav', host: 'https://dav.jianguoyun.com/dav', providerId: 'jianguoyun', initialPath: '/dav/' }];
const tick = () => new Promise((r) => setTimeout(r, 0));

describe.each(PATHS)('$name: one cancellation lifetime from the dav probe to the connect', ({ block }) => {
    let pendingSettle: ReturnType<typeof deferred<boolean | null>> | null;
    beforeEach(() => {
        calls = [];
        pendingSettle = null;
        notify.info.mockReset();
        invoke.mockReset();
        invoke.mockImplementation(async (command: string, args: { token?: string; connectToken?: string; params?: { connectToken: string } }) => {
            const token = args?.token ?? args?.connectToken ?? args?.params?.connectToken;
            calls.push({ command, token });
            if (command === 'cancel_connection') {
                // The backend aborts a probe still registered under the token.
                pendingSettle?.reject(new Error(CONNECT_CANCELLED_MARKER));
                return undefined;
            }
            if (command === 'settle_saved_jianguoyun_dav_folder') return script.settle(token!);
            if (command === 'provider_connect') return { message: 'ok', warnings: [] };
            throw new Error(`unexpected ${command}`);
        });
    });
    let script: Script;
    const sent = (command: string) => calls.filter((c) => c.command === command);

    it('Escape while the probe is still running stops the connect', async () => {
        pendingSettle = deferred<boolean | null>();
        script = { settle: () => pendingSettle!.promise, loadProfiles: async () => PROFILES, prepare: async () => {} };
        const { flow, cancelActiveConnect, activeConnectTokenRef } = await build(block, script);
        const done = flow();
        await tick();
        await cancelActiveConnect();
        expect(await done).toBe('cancelled');
        expect(sent('provider_connect')).toHaveLength(0);
        expect(notify.info).toHaveBeenCalledTimes(1);
        expect(activeConnectTokenRef.current).toBeNull();
    });

    it('Escape after the probe answered, during the profile read, stops the connect', async () => {
        const read = deferred<unknown[]>();
        script = { settle: async () => true, loadProfiles: () => read.promise, prepare: async () => {} };
        const { flow, cancelActiveConnect, activeConnectTokenRef } = await build(block, script);
        const done = flow();
        await tick();
        expect(activeConnectTokenRef.current, 'the probe attempt is still armed').not.toBeNull();
        await cancelActiveConnect();
        read.resolve(PROFILES);
        expect(await done).toBe('cancelled');
        expect(sent('provider_connect')).toHaveLength(0);
        expect(notify.info).toHaveBeenCalledTimes(1);
        expect(activeConnectTokenRef.current).toBeNull();
    });

    it('Escape during the preparation before the connect command stops the connect', async () => {
        const prep = deferred<void>();
        script = { settle: async () => true, loadProfiles: async () => PROFILES, prepare: () => prep.promise };
        const { flow, cancelActiveConnect, activeConnectTokenRef } = await build(block, script);
        const done = flow();
        await tick();
        expect(activeConnectTokenRef.current, 'no gap with nothing armed').not.toBeNull();
        await cancelActiveConnect();
        prep.resolve();
        expect(await done).toBe('cancelled');
        expect(sent('provider_connect')).toHaveLength(0);
        expect(notify.info).toHaveBeenCalledTimes(1);
        expect(activeConnectTokenRef.current).toBeNull();
    });

    it('without Escape the connect runs under the probe attempt it took over', async () => {
        script = { settle: async () => true, loadProfiles: async () => PROFILES, prepare: async () => {} };
        const { flow, activeConnectTokenRef } = await build(block, script);
        expect(await flow()).toEqual({ message: 'ok', warnings: [] });
        const probe = sent('settle_saved_jianguoyun_dav_folder');
        const connect = sent('provider_connect');
        expect(connect).toHaveLength(1);
        expect(connect[0].token).toBe(probe[0].token);
        expect(notify.info).not.toHaveBeenCalled();
        expect(activeConnectTokenRef.current).toBeNull();
    });
});
