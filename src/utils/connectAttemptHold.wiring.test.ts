// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// One cancellation lifetime for a saved connect (tracker Requested 241,
// reviews 4604 F4/T10 and 4612): the Jianguoyun `dav` probe, the profile read
// and the preparation before the connect command run under one held attempt
// that the same logical connect takes over. Escape anywhere in that stretch
// stops the connect: `provider_connect` is never sent. The held attempt has
// one owner: an older connect overtaken by a newer phase never consumes,
// cancels or ends the newer one's attempt. The App's own connect-attempt
// machinery (through `runConnect`) and each saved-connect path's block from
// the probe to its `runConnect` call run here as written, several flows on
// one machinery with their real phase receipts; only the IPC, the profile
// list and the preparation steps are scripted.

import { transformWithOxc } from 'vite';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import app from '../App.tsx?raw';
import { noteSavedAccountStamp, savedAccountStamp } from './savedAccountStamps';
import { ConnectScope } from '../gui/connectScope';
import {
    CONNECT_CANCELLED_MARKER, CONNECT_HARD_TIMEOUT_MARKER, CONNECT_SUPERSEDED_MARKER, ConnectEarlierNotStoppedError,
    isConnectCancelledError, isConnectEarlierNotStoppedError, isConnectHardTimeoutError, isConnectSupersededError,
} from './connectCancel';
import { connectEndpoint, resolveSavedKeepWritten, scanCaptureOf, startAndScope } from './legacyStartFolder';
import { connectLogHost } from './connectLogHost';

const slice = (start: string, end: string, include = false): string => {
    const from = app.indexOf(start);
    const to = app.indexOf(end, from);
    if (from < 0 || to < 0) throw new Error(`Missing App block: ${start}`);
    return app.slice(from, include ? to + end.length : to);
};
// The connect-attempt machinery, from the per-attempt cancel to `runConnect`.
const MACHINERY = slice(
    '  const cancelConnectAttempt = useCallback(',
    '  // Esc aborts an in-progress connection (see useEscapeCancelsConnect).',
);
// Each saved-connect path, from the probe to its `runConnect` call.
const PATHS = [
    {
        name: 'connectToFtp',
        block: slice('        let qcBound = false;', '// 2FA accepted: clear the saved-secret'),
    },
    {
        name: 'saved-server connect',
        block: slice('                    let savedBound = false;', 'const isFilenConnect ='),
    },
];

const deferred = <T,>() => {
    let resolve!: (value: T) => void;
    let reject!: (error: Error) => void;
    const promise = new Promise<T>((ok, fail) => { resolve = ok; reject = fail; });
    return { promise, resolve, reject };
};

/** One logical saved connect: what its probe, profile read and preparation do. */
interface Script {
    /** Awaited before the flow reaches the probe block (the host-key prompt,
     *  the disconnects). */
    before?: () => Promise<void>;
    settle: () => Promise<boolean | null>;
    loadProfiles: () => Promise<unknown[]>;
    /** The preparation (`buildProviderParams`), with the held token it got. */
    prepare: (heldToken: string | null) => Promise<void>;
    /** The start folder capture the connect made for its tab. */
    captured?: (capture: { root: string } | null) => void;
}

const invoke = vi.fn();
const notify = { info: vi.fn(), error: vi.fn(), warning: vi.fn() };
const humanLog = { updateEntry: vi.fn(), log: vi.fn() };
let calls: { command: string; token?: string; expectedEndpoint?: unknown }[];
let accountGeneration = 0;
let pendingSettles: Map<string, ReturnType<typeof deferred<boolean | null>>>;

const flowSource = (block: string) => `async (connectPhase, s) => {
  const outerInvoke = invoke;
  const invokeForFlow = (command, args) => outerInvoke(command, command === 'settle_saved_jianguoyun_dav_folder' ? { ...args, settle: s.settle } : args);
  let effectiveParams = { savedServerId: 'srv_dav', providerId: 'jianguoyun', server: 'https://dav.jianguoyun.com/dav', port: 443, username: 'a@b.c' };
  const normalizedParams = effectiveParams;
  const connectScope = new ConnectScope();
  const loadSavedServerProfiles = () => s.loadProfiles();
  const loadSavedServerProfilesStrict = () => s.loadProfiles();
  const buildProviderParams = async (params, _start, _scope, heldToken) => {
    await s.prepare(heldToken ?? null);
    return { effectiveParams: params, providerParams: { protocol: 'webdav', initial_path: _start, use_saved_credential: true, profile_id: params.savedServerId } };
  };
  let heldProbeToken = null;
  let savedHeldProbeToken = null;
  try {
    if (s.before) await s.before();
    {
      const invoke = invokeForFlow;
${block}
      // Each path names its tab's capture differently.
      s.captured?.(typeof providerScanCapture !== 'undefined' ? providerScanCapture : savedScanCapture);
    }
    return 'connected';
  } catch (error) {
    if (isConnectCancelledError(error)) return 'cancelled';
    throw error;
  } finally {
    if (heldProbeToken) releaseHeldAttempt(heldProbeToken);
    if (savedHeldProbeToken) releaseHeldAttempt(savedHeldProbeToken);
  }
}`;

type Flow = (connectPhase: number, script: Script) => Promise<unknown>;

async function build() {
    const body = `${MACHINERY}
const flows = [${PATHS.map((p) => flowSource(p.block)).join(',\n')}];
return { flows, cancellableConnect, cancelActiveConnect, activeConnectTokenRef, remoteConnectPhaseVersionRef };`;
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
        remoteConnectPhaseVersionRef: { current: 1 },
        setStillConnecting: vi.fn(),
        makeConnectToken: () => `token-${++n}`,
        STILL_CONNECTING_DELAY_MS: 8000,
        CONNECT_HARD_TIMEOUT_MS: 120000,
        replacingBackend: () => () => undefined,
        logger: { debug: vi.fn() },
        humanLog,
        logId: 'log-1',
        invoke, notify, noteSavedAccountStamp, t: (key: string) => key,
        CONNECT_CANCELLED_MARKER, CONNECT_HARD_TIMEOUT_MARKER, CONNECT_SUPERSEDED_MARKER, ConnectEarlierNotStoppedError,
        isConnectCancelledError, isConnectEarlierNotStoppedError, isConnectHardTimeoutError, isConnectSupersededError,
        resolveSavedKeepWritten,
        connectEndpoint, scanCaptureOf,
        ConnectScope,
        // The account generation: both paths took it when they began (the
        // saved path's scope at its creation, the Quick Connect path as
        // `accountAtStart`), here 0, as the real module starts.
        accountAtStart: 0,
        accountChangeGeneration: () => accountGeneration,
        startAndScope,
        qcTemplateResolved: '/dav/',
        templateResolved: '/dav/',
        // The saved connect's own argument: the profile's start folder as
        // its list showed it, sent as `profile_start` (review on #1712, D5).
        initialPath: '/dav/',
        setConnectionParams: vi.fn(),
        getProviderHostFallback: () => 'dav.jianguoyun.com',
        connectLogHost,
        protocol: 'webdav',
        logConnectionSteps: async () => ({ resolvedIp: null, connectingLogId: 'row-1' }),
        connectUnderRow: <T,>(_row: string, run: () => Promise<T>) => run(),
    };
    return new Function(...Object.keys(context), code)(...Object.values(context)) as {
        flows: Flow[];
        cancellableConnect: <T>(run: (token: string) => Promise<T>, receipt?: unknown, held?: { token: string; keep?: boolean }) => Promise<T>;
        cancelActiveConnect: () => Promise<void>;
        activeConnectTokenRef: { current: string | null };
        remoteConnectPhaseVersionRef: { current: number };
    };
}

const PROFILES = [{ id: 'srv_dav', host: 'https://dav.jianguoyun.com/dav', providerId: 'jianguoyun', initialPath: '/dav/' }];
const tick = () => new Promise((r) => setTimeout(r, 0));
const sent = (command: string) => calls.filter((c) => c.command === command);

beforeEach(() => {
    calls = [];
    noteSavedAccountStamp({ profile_id: 'srv_dav', use_saved_credential: true }, {});
    accountGeneration = 0;
    pendingSettles = new Map();
    notify.info.mockReset();
    humanLog.updateEntry.mockReset();
    invoke.mockReset();
    invoke.mockImplementation(async (command: string, args: { token?: string; connectToken?: string; params?: { connectToken: string; use_saved_credential?: boolean }; settle?: () => Promise<boolean | null>; expectedEndpoint?: unknown }) => {
        const token = args?.token ?? args?.connectToken ?? args?.params?.connectToken;
        calls.push({ command, token, expectedEndpoint: args?.expectedEndpoint });
        if (command === 'cancel_connection') {
            // The backend aborts a probe still registered under the token.
            pendingSettles.get(token!)?.reject(new Error(CONNECT_CANCELLED_MARKER));
            return undefined;
        }
        if (command === 'settle_saved_jianguoyun_dav_folder') {
            const gate = deferred<boolean | null>();
            pendingSettles.set(token!, gate);
            args.settle!().then(gate.resolve, gate.reject);
            try { return await gate.promise; } finally { pendingSettles.delete(token!); }
        }
        if (command === 'provider_connect') return { message: 'ok', warnings: [], ...(args?.params?.use_saved_credential ? { account_stamp: 'login-' + token } : {}) };
        throw new Error(`unexpected ${command}`);
    });
});

describe.each(PATHS.map((p, index) => ({ ...p, index })))('$name: one cancellation lifetime from the dav probe to the connect', ({ index }) => {
    it('waits for settlement before reading profiles and captures the folder on every connect', async () => {
        const { flows } = await build();
        const gate = deferred<boolean | null>();
        const loadProfiles = vi.fn(async () => [{ ...PROFILES[0], username: 'a@b.c', jianguoyunDavFolder: 'present' }]);
        const captures: ({ root: string } | null)[] = [];
        const captured = (capture: { root: string } | null) => { captures.push(capture); };
        const pending = flows[index](1, { settle: () => gate.promise, loadProfiles, prepare: async () => {}, captured });
        await tick();
        expect(sent('settle_saved_jianguoyun_dav_folder')).toHaveLength(1);
        expect(loadProfiles).not.toHaveBeenCalled();
        expect(sent('provider_connect')).toHaveLength(0);
        expect(captures).toEqual([]);
        gate.resolve(true);
        expect(await pending).toBe('connected');
        expect(loadProfiles).toHaveBeenCalledTimes(1);
        expect(invoke).toHaveBeenCalledWith('provider_connect', expect.objectContaining({
            params: expect.objectContaining({ initial_path: '/dav/', connectToken: sent('settle_saved_jianguoyun_dav_folder')[0].token }),
        }));
        expect(savedAccountStamp('srv_dav')).toBe('login-' + sent('provider_connect')[0].token);
        expect(captures.map(c => c?.root)).toEqual(['/dav/']);
        expect(await flows[index](1, { settle: async () => false, loadProfiles, prepare: async () => {}, captured })).toBe('connected');
        expect(captures.map(c => c?.root)).toEqual(['/dav/', '/']);
    });

    it('Escape while the probe is still running stops the connect', async () => {
        const probe = deferred<boolean | null>();
        const { flows, cancelActiveConnect, activeConnectTokenRef } = await build();
        const done = flows[index](1, { settle: () => probe.promise, loadProfiles: async () => PROFILES, prepare: async () => {} });
        await tick();
        await cancelActiveConnect();
        expect(await done).toBe('cancelled');
        expect(sent('provider_connect')).toHaveLength(0);
        expect(notify.info).toHaveBeenCalledTimes(1);
        expect(activeConnectTokenRef.current).toBeNull();
        // The CONNECT row is settled, not left running.
        expect(humanLog.updateEntry).toHaveBeenCalledWith('log-1', { status: 'cancelled' });
    });

    it('an account switch while the settle runs cancels the connect, and nothing is sent', async () => {
        // The settle and the profile list are the active account's: after a
        // switch they would be another account's, paired with this connect's
        // own parameters.
        const { flows, activeConnectTokenRef } = await build();
        const done = flows[index](1, {
            settle: async () => { accountGeneration += 2; return true; },
            loadProfiles: async () => PROFILES,
            prepare: async () => {},
        });
        expect(await done).toBe('cancelled');
        expect(sent('provider_connect')).toHaveLength(0);
        expect(activeConnectTokenRef.current).toBeNull();
        expect(humanLog.updateEntry).toHaveBeenCalledWith('log-1', { status: 'cancelled' });
    });

    it('asks the probe about the endpoint this connect opens', async () => {
        const { flows } = await build();
        await flows[index](1, { settle: async () => true, loadProfiles: async () => PROFILES, prepare: async () => {} });
        expect(sent('settle_saved_jianguoyun_dav_folder')[0].expectedEndpoint)
            // `defaultPort` is the Jianguoyun preset's port, which the GUI
            // reads for a port left 0 and Rust ignores.
            .toEqual({ host: 'https://dav.jianguoyun.com/dav', port: 443, scheme: null, username: 'a@b.c', anonymous: false, defaultPort: 443 });
    });

    it('Escape after the probe answered, during the profile read, stops the connect', async () => {
        const read = deferred<unknown[]>();
        const { flows, cancelActiveConnect, activeConnectTokenRef } = await build();
        const done = flows[index](1, { settle: async () => true, loadProfiles: () => read.promise, prepare: async () => {} });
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
        const { flows, cancelActiveConnect, activeConnectTokenRef } = await build();
        const done = flows[index](1, { settle: async () => true, loadProfiles: async () => PROFILES, prepare: () => prep.promise });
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
        const { flows, activeConnectTokenRef } = await build();
        expect(await flows[index](1, { settle: async () => true, loadProfiles: async () => PROFILES, prepare: async () => {} })).toBe('connected');
        const probe = sent('settle_saved_jianguoyun_dav_folder');
        const connect = sent('provider_connect');
        expect(connect).toHaveLength(1);
        expect(connect[0].token).toBe(probe[0].token);
        expect(notify.info).not.toHaveBeenCalled();
        expect(activeConnectTokenRef.current).toBeNull();
    });

    it('a preparation step that borrows the held attempt leaves it armed for the connect', async () => {
        // The MEGAcmd preflight in `buildProviderParams` runs under the held
        // attempt with `keep`; Escape after it still stops the connect.
        const after = deferred<void>();
        const built = await build();
        const done = built.flows[index](1, {
            settle: async () => true,
            loadProfiles: async () => PROFILES,
            prepare: async (heldToken) => {
                expect(heldToken, 'the path passes its held token to the preparation').not.toBeNull();
                await built.cancellableConnect(async () => 'url', undefined, { token: heldToken!, keep: true });
                await after.promise;
            },
        });
        await tick();
        expect(built.activeConnectTokenRef.current, 'still armed after the borrowed step').not.toBeNull();
        await built.cancelActiveConnect();
        after.resolve();
        expect(await done).toBe('cancelled');
        expect(sent('provider_connect')).toHaveLength(0);
        expect(built.activeConnectTokenRef.current).toBeNull();
    });
});

const PAIRS = PATHS.flatMap((a, ai) => PATHS.map((b, bi) => ({ older: a.name, newer: b.name, ai, bi })));

describe.each(PAIRS)('older $older, newer $newer: each held attempt has one owner', ({ ai, bi }) => {
    // Connect A (phase 1) and connect B (phase 2) both hold their attempt in
    // the preparation; A resumes first and is overtaken (review 4612).
    async function bothInPreparation() {
        const built = await build();
        const prepA = deferred<void>();
        const prepB = deferred<void>();
        const tokens: { a?: string | null; b?: string | null } = {};
        const doneA = built.flows[ai](1, {
            settle: async () => true, loadProfiles: async () => PROFILES,
            prepare: async (held) => { tokens.a = held; await prepA.promise; },
        });
        await tick();
        built.remoteConnectPhaseVersionRef.current = 2;
        const doneB = built.flows[bi](2, {
            settle: async () => true, loadProfiles: async () => PROFILES,
            prepare: async (held) => { tokens.b = held; await prepB.promise; },
        });
        await tick();
        expect(tokens.a, 'A holds its own attempt').toBeTruthy();
        expect(tokens.b, 'B holds its own attempt').toBeTruthy();
        expect(tokens.a).not.toBe(tokens.b);
        expect(built.activeConnectTokenRef.current, 'B is the live attempt').toBe(tokens.b);
        return { built, prepA, prepB, doneA, doneB, tokens };
    }

    it('Escape for B after A was overtaken cancels B, and nothing is sent', async () => {
        const { built, prepA, prepB, doneA, doneB, tokens } = await bothInPreparation();
        prepA.resolve();
        expect(await doneA, 'A is overtaken by the newer phase').toBe('cancelled');
        expect(built.activeConnectTokenRef.current, 'A did not end B\'s attempt').toBe(tokens.b);
        await built.cancelActiveConnect();
        expect(sent('cancel_connection').map((c) => c.token)).toContain(tokens.b);
        prepB.resolve();
        expect(await doneB).toBe('cancelled');
        expect(sent('provider_connect'), 'neither A nor the cancelled B may connect').toHaveLength(0);
        expect(notify.info, 'only B, which the user cancelled, toasts').toHaveBeenCalledTimes(1);
        expect(built.activeConnectTokenRef.current).toBeNull();
    });

    it('without Escape B connects under its own held attempt and A sends nothing', async () => {
        const { built, prepA, prepB, doneA, doneB, tokens } = await bothInPreparation();
        prepA.resolve();
        expect(await doneA).toBe('cancelled');
        prepB.resolve();
        expect(await doneB).toBe('connected');
        const connect = sent('provider_connect');
        expect(connect).toHaveLength(1);
        expect(connect[0].token).toBe(tokens.b);
        expect(notify.info).not.toHaveBeenCalled();
        expect(built.activeConnectTokenRef.current).toBeNull();
    });

    it('an older connect that reaches the probe after B held never re-arms the live attempt', async () => {
        const built = await build();
        const gateA = deferred<void>();
        const prepB = deferred<void>();
        let tokenB: string | null = null;
        const doneA = built.flows[ai](1, {
            before: () => gateA.promise,
            settle: async () => true, loadProfiles: async () => PROFILES, prepare: async () => {},
        });
        built.remoteConnectPhaseVersionRef.current = 2;
        const doneB = built.flows[bi](2, {
            settle: async () => true, loadProfiles: async () => PROFILES,
            prepare: async (held) => { tokenB = held; await prepB.promise; },
        });
        await tick();
        gateA.resolve();
        await doneA;
        expect(built.activeConnectTokenRef.current, 'B is still the live attempt').toBe(tokenB);
        expect(sent('settle_saved_jianguoyun_dav_folder'), 'A never probed').toHaveLength(1);
        await built.cancelActiveConnect();
        prepB.resolve();
        expect(await doneB).toBe('cancelled');
        expect(sent('provider_connect')).toHaveLength(0);
        expect(built.activeConnectTokenRef.current).toBeNull();
    });
});

// The MEGAcmd preflight of `buildProviderParams`, as written.
const MEGA_PREFLIGHT = slice(
    "    if (effectiveParams.providerId === 'megacmd-webdav') {",
    '    // GitHub OAuth mode:',
);

describe('the MEGAcmd preflight borrows the held attempt', () => {
    // A saved MEGAcmd connect: the held attempt, the preflight under it, then
    // the connect that takes it over, on the App's own machinery.
    const buildMega = async () => {
        const body = `${MACHINERY}
return {
  connect: async (connectScope, megaUrl) => {
    const heldToken = holdConnectAttempt();
    try {
      let effectiveParams = { providerId: 'megacmd-webdav', port: 4443, options: {} };
      {
        const invoke = (command, args) => command === 'mega_webdav_url' ? megaUrl() : outerInvoke(command, args);
${MEGA_PREFLIGHT}
      }
      return await runConnect('provider_connect', effectiveParams, connectScope, undefined, heldToken);
    } finally {
      releaseHeldAttempt(heldToken);
    }
  },
};`;
        const { code } = await transformWithOxc(body, 'mega-preflight.ts');
        const context: Record<string, unknown> = {
            useCallback: <F,>(f: F) => f,
            useRef: <V,>(current: V) => ({ current }),
            useLatestCallback: <F,>(f: F) => f,
            activeConnectTokenRef: { current: null },
            connectCancelledRef: { current: false },
            stillConnectingTimerRef: { current: null },
            extendHardTimeoutRef: { current: null },
            remoteConnectPhaseVersionRef: { current: 1 },
            setStillConnecting: vi.fn(),
            makeConnectToken: () => 'mega-token',
            STILL_CONNECTING_DELAY_MS: 8000,
            CONNECT_HARD_TIMEOUT_MS: 1000,
            replacingBackend: () => () => undefined,
            logger: { debug: vi.fn() },
            humanLog,
            outerInvoke: invoke, invoke, notify, noteSavedAccountStamp, t: (key: string) => key,
            CONNECT_CANCELLED_MARKER, CONNECT_HARD_TIMEOUT_MARKER, CONNECT_SUPERSEDED_MARKER, ConnectEarlierNotStoppedError,
            isConnectCancelledError, isConnectEarlierNotStoppedError, isConnectHardTimeoutError, isConnectSupersededError,
        };
        return new Function(...Object.keys(context), code)(...Object.values(context)) as {
            connect: (scope: ConnectScope, megaUrl: () => Promise<string>) => Promise<unknown>;
        };
    };

    it('a preflight that hits the hard timeout fails the connect as a timeout, never as a cancel', async () => {
        vi.useFakeTimers();
        try {
            const { connect } = await buildMega();
            const outcome = connect(new ConnectScope(), () => new Promise<string>(() => {}));
            const settled = outcome.then(() => 'connected', (error: unknown) => error);
            await vi.advanceTimersByTimeAsync(1000);
            expect(await settled).toBe('toast.connectTimedOut');
            expect(sent('provider_connect')).toHaveLength(0);
            expect(notify.info).not.toHaveBeenCalledWith('toast.connectionCancelled');
        } finally {
            vi.useRealTimers();
        }
    });

    it('a preflight that fails on its own falls back to the saved endpoint and connects', async () => {
        const { connect } = await buildMega();
        await expect(connect(new ConnectScope(), async () => { throw new Error('MEGAcmd not logged in'); }))
            .resolves.toEqual({ message: 'ok', warnings: [] });
        expect(sent('provider_connect')).toHaveLength(1);
    });

    it('passes the held token with keep, so the connect that follows takes over the same attempt', () => {
        const from = app.indexOf('const buildProviderParams = useLatestCallback(');
        const block = app.slice(from, app.indexOf("invoke<string>('mega_webdav_url'", from) + 200);
        expect(block).toContain('heldToken: string | null = null');
        expect(block).toContain('heldToken ? { token: heldToken, keep: true } : undefined');
    });
});

describe('a cancelled saved connect settles its CONNECT row', () => {
    it('both saved-connect paths mark the row cancelled when the connect was cancelled after the probe', () => {
        // The cancel `runConnect` reports reaches each path's outer catch; the
        // row the path opened must not stay running (CodeRabbit on #1712).
        expect(app).toContain(`        if (isConnectCancelledError(error)) {
          humanLog.updateEntry(logId, { status: 'cancelled' });
          return;
        }`);
        expect(app).toContain(`                    if (isConnectCancelledError(error)) {
                      humanLog.updateEntry(logId, { status: 'cancelled' });
                      return 'failed' as const;
                    }`);
    });
    // The GUI controller stops a saved connect through its scope: the catch
    // rethrows at its first assertion, before the cancel branch, so the row
    // must be settled there. The catch head runs here as App has it, with a
    // scope stopped during `logConnectionSteps`.
    it('a saved connect the controller stopped settles its row before the stop propagates', async () => {
        const start = '                  } catch (error) {\n                    // A connect the GUI controller stopped';
        const from = app.indexOf(start);
        const to = app.indexOf('                    // W3.1: user-cancelled connect', from);
        expect(from, 'saved-connect catch head').toBeGreaterThan(0);
        const head = app.slice(from + '                  } catch (error) {'.length, to);
        const body = `export async function run(connectScope, humanLog, logId, stop) {
            try {
                await connectScope.step(async () => {
                    if (stop) connectScope.cancel(new Error('stopped by the controller'));
                    else throw new Error('provider failed');
                });
            } catch (error) {${head} return 'reached the cancel branch'; }
        }`;
        const { code } = await transformWithOxc(body, 'saved-catch-head.ts');
        const run = new Function(code.replace('export async function run', 'return async function run'))() as
            (scope: ConnectScope, log: { updateEntry: (id: string, patch: unknown) => void }, id: string, stop: boolean) => Promise<string>;
        const updateEntry = vi.fn();
        await expect(run(new ConnectScope(), { updateEntry }, 'log-9', true)).rejects.toThrow('stopped by the controller');
        expect(updateEntry).toHaveBeenCalledWith('log-9', { status: 'cancelled' });
        // A scope that was not stopped goes on to the cancel branch.
        const quiet = vi.fn();
        await expect(run(new ConnectScope(), { updateEntry: quiet }, 'log-10', false)).resolves.toBe('reached the cancel branch');
        expect(quiet).not.toHaveBeenCalled();
    });
});
