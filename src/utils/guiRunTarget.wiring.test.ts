// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { transformWithOxc } from 'vite';
import { describe, expect, it, vi } from 'vitest';
import app from '../App.tsx?raw';
import { GuiError } from '../gui/errors';
import { QueuedTargetChangedError } from './queuedTarget';
import { isTargetChangedRefusal } from './targetChanged';
import { isOverlayOfProfile } from './profileOverlayUnlock';
import { refusalFor } from './overlayRefusal';
import { joinedMirrorPath } from './syncNavigationPath';

// The production functions behind AeroAgent's gui_run, on a backend that
// checks a target only when the command names one, as the Rust side does.

/** Everything the function names and the test does not is a silent stand-in. */
async function load<T>(name: string, scope: Record<string, unknown>): Promise<T> {
    const plain = app.search(new RegExp(`  const ${name} = (async|\\()`));
    const start = plain < 0 ? app.indexOf(`  const ${name} = useLatestCallback(async`) : plain;
    const stop = app.indexOf(plain < 0 ? '\n  });\n' : '\n  };\n', start);
    if (start < 0 || stop < 0) throw new Error(`App.tsx has no ${name}`);
    return evaluate(app.slice(start, stop + (plain < 0 ? 7 : 6)), `return ${name};`, scope);
}
async function evaluate<T>(source: string, result: string, scope: Record<string, unknown>): Promise<T> {
    const { code } = await transformWithOxc(source, 'app.ts');
    const names = new Proxy(scope, {
        has: (target, key) => typeof key === 'string' && (key in target || !(key in globalThis)),
        get: (target, key) => (typeof key === 'symbol' ? undefined : key in target ? target[key as string] : () => undefined),
    });
    return new Function('names', `with (names) { ${code}\n${result} }`)(names);
}
/** One handler of the GUI controller, as the window installs it. */
async function handler<T>(name: string, scope: Record<string, unknown>): Promise<T> {
    const start = app.indexOf(`    ${name}: async `, app.indexOf('    aeroSyncCompare: async target => {'));
    const line = app.slice(start, app.indexOf('\n', start));
    const text = line.endsWith('},') ? line : app.slice(start, app.indexOf('\n    },\n', start) + 6);
    if (start < 0) throw new Error(`App.tsx has no handler ${name}`);
    return evaluate(`const run = ${text.trim().replace(`${name}: `, '').replace(/,$/, '')};`, 'return run;', { GuiError, TURN_CONNECTION_GONE: 'gone', ...scope });
}

function backend() {
    const open = { epoch: 4, generation: 1, owner: '1:1', holds: true };
    const done: string[] = [];
    const invoke = vi.fn(async (command: string, args: { path?: string; expectedGuiTarget?: number; expectedGeneration?: number } = {}): Promise<unknown> => {
        if (command === 'provider_gui_target_epoch') return open.epoch;
        if (command === 'provider_connection_generation' || command === 'ftp_connection_generation') return open.generation;
        if (command === 'provider_gui_owner') return { target: open.epoch, owner: open.owner, holds: open.holds };
        // It answers without doing anything when another FTP session is open.
        if (command === 'disconnect_ftp' && args.expectedGeneration !== open.generation) return undefined;
        if ((args.expectedGuiTarget !== undefined && args.expectedGuiTarget !== open.epoch) ||
            (args.expectedGeneration !== undefined && args.expectedGeneration !== open.generation)) {
            throw 'CONNECTION_CHANGED: the remote target changed; nothing was done';
        }
        done.push(command);
        if (command === 'provider_clear_crypt_overlay') return ++open.epoch;
        return { files: [], current_path: args.path };
    });
    /** The user, or another account, opens another connection. */
    const replaced = () => { open.epoch += 1; open.generation += 1; };
    return { open, done, invoke, replaced };
}

function scope(server: ReturnType<typeof backend>, more: Record<string, unknown> = {}) {
    return {
        invoke: server.invoke, QueuedTargetChangedError, isTargetChangedRefusal, t: (key: string) => key,
        captureGuiTarget: () => server.invoke('provider_gui_target_epoch'),
        remoteNavInFlightRef: { current: 0 }, remoteNavCounter: { current: 0 }, overlayLogIdRef: { current: null },
        sessions: [], activeSessionId: null, isSyncNavigation: false, syncBasePaths: null, aeroVaultOverlaySession: null,
        liveConnectionParams: { protocol: 'webdav', server: 's' }, currentRemotePath: '/', currentRemoteDisplayPath: '/',
        usesProviderApi: (protocol: string) => protocol === 'webdav', rawActiveCryptOverlay: () => null,
        resolveTargetDisplayPath: (_: string, path: string) => path,
        notify: { error: vi.fn() }, toast: { info: vi.fn() },
        humanLog: { logStart: vi.fn(), logError: vi.fn(), logSuccess: vi.fn(), logNavigate: vi.fn(), updateEntry: vi.fn() },
        quotaVersionRef: { current: 0 }, quotaConnectionRef: { current: 0 }, overlayReloadedVaultRef: { current: null },
        overlayUnlockInFlightRef: { current: false }, showToastNotifications: false, ...more,
    };
}
type Navigate = (path: string, protocol?: string, plain?: boolean, target?: number, moved?: (target: number) => void) => Promise<string | null>;
type Disconnect = (reason?: string, target?: number) => Promise<boolean>;

/** The navigation, with the production function that puts a tab's overlay back. */
async function navigation(names: Record<string, unknown>): Promise<Navigate> {
    const all = { getEnabledProfileOverlay: async () => ({ kind: 'aerocrypt', anchor: '/enc' }), isOverlayOfProfile, refusalFor, overlayRefusalRef: { current: null }, ...names };
    const showTabOverlayLocked = await load('showTabOverlayLocked', all);
    return load<Navigate>('changeRemoteDirectory', { ...all, reopenTabOverlay: await load('reopenTabOverlay', { ...all, showTabOverlayLocked }) });
}

/** The server has no such folder; everything else answers. */
const missing = (server: ReturnType<typeof backend>, gone: string) => async (command: string, args?: { path?: string }) => {
    if (command === 'provider_change_dir' && args?.path === gone) throw 'Failed to change directory: 404';
    return server.invoke(command, args);
};

describe('a Compare of the turn', () => {
    /** The production handler, on these panels. */
    const compare = async (more: Record<string, unknown>, open: object = {}, connectionOwner: string | undefined = '1:1', ...turn: [target?: number]) => {
        const server = backend();
        Object.assign(server.open, open);
        const openAeroSync = vi.fn();
        const run = await handler<(target?: number) => Promise<void>>('aeroSyncCompare', { showDualLocalPanel: true, isConnected: false, showRemotePanel: false,
            openAeroSync, turnHoldsConnection: await load('turnHoldsConnection', scope(server, { connectionOwner })), ...more });
        const error = await run(turn.length ? turn[0] : 4).then(() => undefined, (refused: GuiError) => refused.code);
        return error ?? openAeroSync.mock.calls.map(call => call[4]);
    };
    it('of two local folders runs after the turn closed its connection', async () => {
        expect(await compare({}, { epoch: 5 })).toEqual([undefined]);
    });
    it('with a remote side runs on the connection of the turn alone, while its account holds', async () => {
        const remote = { isConnected: true, showRemotePanel: true };
        expect(await compare(remote)).toEqual([4]);
        expect(await compare(remote, { epoch: 5 })).toBe('connection_changed');
        expect(await compare(remote, { holds: false })).toBe('connection_changed');
    });
    it('of a turn with no connection runs on two local folders and on no server', async () => {
        const remote = { isConnected: true, showRemotePanel: true };
        expect(await compare({}, {}, '1:1', undefined)).toEqual([undefined]);
        expect(await compare(remote, {}, '1:1', undefined)).toBe('connection_changed');
    });
    it('does not run on a panel that still shows the connection of another account', async () => {
        const remote = { isConnected: true, showRemotePanel: true };
        expect(await compare(remote, { owner: '2:2' })).toBe('connection_changed');
        expect(await compare(remote, {}, '')).toBe('connection_changed');
    });

    /** The scan the window starts, up to what it puts on screen. */
    const scan = async (protocol: string, invoke: (command: string, args: Record<string, unknown>) => Promise<unknown>) => {
        const start = app.indexOf('        let resolved: CompareResult;', app.indexOf('const compareCryptVaultId = '));
        const stop = app.indexOf('        // Discard if the dialog was closed', start);
        if (start < 0 || stop < 0) throw new Error('App.tsx has no remote compare');
        const compareEntries = vi.fn(() => 'rows');
        const shown = await evaluate<() => Promise<{ refused?: string }>>(`const run = async () => { ${app.slice(start, stop)} return { refused }; };`, 'return run;', {
            isProviderConn: protocol !== 'ftp', cryptCompareActive: false, leftLocal: true, guiTarget: 4, invoke, isTargetChangedRefusal, compareEntries,
            localFiles: ['mine'], remoteFiles: ['theirs'], toCompareEntry: (entry: string) => entry,
            t: (key: string) => key, notify: { error: vi.fn(), warning: vi.fn() } });
        return { shown: await shown(), compared: compareEntries.mock.calls };
    };
    it.each([['webdav', 'provider_compare_directories'], ['ftp', 'compare_directories']])('names its connection to the scan (%s), which offers no rows on another one', async (protocol, command) => {
        const sent = vi.fn(async (_: string, _args: Record<string, unknown>): Promise<unknown> => { throw 'CONNECTION_CHANGED: the remote target changed; nothing was done'; });
        const { shown, compared } = await scan(protocol, sent);
        expect(sent).toHaveBeenCalledExactlyOnceWith(command, expect.objectContaining({ expectedGuiTarget: 4 }));
        expect(shown.refused).toBe('toast.remoteTargetChanged');
        expect(compared).toEqual([[[], []]]);
    });
    it('still offers the two listings when the scan fails for another reason', async () => {
        const { shown, compared } = await scan('webdav', async () => { throw 'the server timed out'; });
        expect(shown.refused).toBeUndefined();
        expect(compared).toEqual([[['mine'], ['theirs']]]);
    });
});

describe('the account of a tab', () => {
    type Create = (name: string, params: object, remote: string, local: string, files: object[], locals: object[], initial?: undefined, mark?: object) => Promise<string>;
    const opened = async (invoke: () => Promise<unknown>, replaced = false) => {
        const tabs: { owner?: string }[] = [];
        const create = await load<Create>('createSession', {
            invoke, loadSavedServerProfiles: async () => [], t: (key: string) => key, notify: { error: vi.fn() },
            backendReplacementSeqRef: { current: replaced ? 1 : 0 }, backendConfirmationsRef: { current: 0 },
            liveConnectionOwner: await load('liveConnectionOwner', { invoke }),
            setSessions: (update: (tabs: object[]) => { owner?: string }[]) => { tabs.push(...update([])); },
        });
        await create('n', {}, '/', '/', [], [], undefined, { replacements: 0, confirmations: 0 });
        return tabs.map(tab => tab.owner);
    };
    it('is the one that opened the connection, as the backend names it', async () => {
        expect(await opened(async () => ({ target: 4, owner: '1:1', holds: true }))).toEqual(['1:1']);
    });
    it('is nobody when it cannot be read, or another connection took its place', async () => {
        expect(await opened(async () => { throw new Error('STORE_NOT_READY'); })).toEqual([undefined]);
        expect(await opened(async () => ({ target: 5, owner: '2:2', holds: true }), true)).toEqual([undefined]);
    });
    it('is written when the tab opens and nowhere else', () => {
        expect(app.match(/\{ owner \}/g)).toHaveLength(2);
        expect(app).not.toMatch(/\.\.\.s,[^}]*\bowner\b/);
    });
});

describe('a gui_run of AeroAgent on a connection that is no longer the one of its turn', () => {
    it.each(['webdav', 'ftp'])('opens no folder there (%s), and opens one on its own', async (protocol) => {
        const server = backend();
        const navigate = await load<Navigate>('changeRemoteDirectory', scope(server, { liveConnectionParams: { protocol } }));
        expect(await navigate('/a', undefined, false, 4)).toBe('/a');
        server.done.length = 0;
        server.replaced();
        expect(await navigate('/b', undefined, false, 4)).toBeNull();
        expect(server.done).toEqual([]);
        // The user's own click names no turn.
        expect(await navigate('/b')).toBe('/b');
    });

    it('disconnects nothing, and says so', async () => {
        const server = backend();
        const setIsConnected = vi.fn();
        const disconnect = await load<Disconnect>('disconnectFromFtp', scope(server, { setIsConnected }));
        server.replaced();
        expect(await disconnect('button', 4)).toBe(false);
        expect(server.done).toEqual([]);
        expect(setIsConnected).not.toHaveBeenCalled();
        expect(await disconnect('button', 5)).toBe(true);
        expect(server.done).toEqual(['provider_disconnect', 'disconnect_ftp']);
    });

    describe('leaving an encrypted folder', () => {
        const leaving = { rawActiveCryptOverlay: () => ({ prefix: 'aerocrypt_provider' }), activeBoundRemoteScope: '/enc',
            currentRemoteDisplayPath: '/enc', isWithinCryptScope: (bound: string, path: string) => path.startsWith(bound) };

        it('follows the target its own step moved', async () => {
            const server = backend();
            const navigate = await navigation(scope(server, leaving));
            const moved = vi.fn();
            expect(await navigate('/a', undefined, false, 4, moved)).toBe('/a');
            expect(moved).toHaveBeenCalledExactlyOnceWith(5);
            expect(server.done).toEqual(['provider_clear_crypt_overlay', 'provider_change_dir']);
        });

        it('puts the overlay back when the folder does not exist, and stays on its connection', async () => {
            const server = backend();
            const unlock = vi.fn(async (_id: string, _current: () => boolean, generation?: number) => { server.open.epoch += 2; return { vaultId: 'v', prefix: 'aerocrypt_provider', generation, guiTarget: server.open.epoch }; });
            const navigate = await navigation(scope(server, {
                ...leaving, sessions: [{ id: 's', savedServerId: 'p' }], activeSessionId: 's', invoke: missing(server, '/gone'), maybeAutoUnlockProfileOverlay: unlock }));
            const moved = vi.fn();
            expect(await navigate('/gone', undefined, false, 4, moved)).toBeNull();
            expect(unlock).toHaveBeenCalledExactlyOnceWith('p', expect.any(Function), 1, expect.any(Function));
            expect(server.done).toEqual(['provider_clear_crypt_overlay', 'provider_change_dir']);
            expect(moved).toHaveBeenCalledExactlyOnceWith(7);
            expect(server.open.epoch).toBe(7);
        });

        it('does not go on with an overlay somebody put there right after its own step', async () => {
            const server = backend();
            const navigate = await navigation(scope(server, {
                ...leaving, invoke: async (command: string, args?: object) => {
                    const answer = await server.invoke(command, args);
                    // The same connection, another overlay on it.
                    if (command === 'provider_clear_crypt_overlay') server.open.epoch += 1;
                    return answer;
                },
            }));
            expect(await navigate('/a', undefined, false, 4)).toBeNull();
            expect(server.done).toEqual(['provider_clear_crypt_overlay']);
        });

        it('stays on the target it left when the overlay does not come back', async () => {
            const server = backend();
            const navigate = await navigation(scope(server, { ...leaving, sessions: [{ id: 's', savedServerId: 'p' }], activeSessionId: 's',
                invoke: missing(server, '/gone'), maybeAutoUnlockProfileOverlay: async () => null }));
            const moved = vi.fn();
            expect(await navigate('/gone', undefined, false, 4, moved)).toBeNull();
            expect(moved).toHaveBeenCalledExactlyOnceWith(5);
            expect(server.done).toEqual(['provider_clear_crypt_overlay', 'provider_change_dir']);
        });

        it('follows the target of an overlay that came back and could not be placed', async () => {
            const server = backend();
            const unlock = async (_id: string, _current: () => boolean, _generation?: number, targetLeft?: (left: number) => void) => { server.open.epoch += 2; targetLeft?.(server.open.epoch); return null; };
            const navigate = await navigation(scope(server, { ...leaving, sessions: [{ id: 's', savedServerId: 'p' }], activeSessionId: 's',
                invoke: missing(server, '/gone'), maybeAutoUnlockProfileOverlay: unlock }));
            const moved = vi.fn();
            expect(await navigate('/gone', undefined, false, 4, moved)).toBeNull();
            expect(moved).toHaveBeenLastCalledWith(7);
            expect(server.open.epoch).toBe(7);
            expect(server.done).toEqual(['provider_clear_crypt_overlay', 'provider_change_dir']);
        });

        describe('when the overlay does not come back', () => {
            /** A tab on `/enc`, asked for a folder that does not exist, with what the page shows afterwards. */
            async function afterFailure(tab: { savedServerId?: string }, bound: object | null, unlock: () => Promise<object | null>, reason?: object) {
                const server = backend();
                const page = {
                    aeroCrypt: 'open' as string | null, rclone: null as string | null, owner: {} as object | null, decrypting: false, pending: 'p' as string | null, locked: null as object | null,
                    session: { id: 's', cryptOverlayKind: 'aerocrypt', ...tab },
                };
                const lockSessionCryptOverlay = vi.fn();
                const maybeAutoUnlockProfileOverlay = vi.fn(async () => { page.decrypting = true; return unlock(); });
                const navigate = await navigation(scope(server, {
                    ...leaving, sessions: [page.session], activeSessionId: 's', invoke: missing(server, '/gone'), maybeAutoUnlockProfileOverlay, lockSessionCryptOverlay,
                    getEnabledProfileOverlay: async () => bound, overlayRefusalRef: { current: reason ?? null },
                    setAeroCryptVaultId: (id: string | null) => { page.aeroCrypt = id; }, setRcloneCryptVaultId: (id: string | null) => { page.rclone = id; },
                    setCryptOverlayOwner: (owner: object | null) => { page.owner = owner; }, setOverlayDecrypting: (on: boolean) => { page.decrypting = on; },
                    setPendingOverlayUnlock: (id: string | null) => { page.pending = id; }, setLockedOverlayProfile: (locked: object | null) => { page.locked = locked; },
                }));
                expect(await navigate('/gone')).toBeNull();
                return { page, lockSessionCryptOverlay, maybeAutoUnlockProfileOverlay };
            }
            const shut = { aeroCrypt: null, rclone: null, owner: null, decrypting: false, pending: null };

            it('shows it locked, with the banner, and not as open', async () => {
                const { page, lockSessionCryptOverlay, maybeAutoUnlockProfileOverlay } = await afterFailure({ savedServerId: 'p' }, { kind: 'aerocrypt', anchor: '/enc' }, async () => null);
                expect(maybeAutoUnlockProfileOverlay).toHaveBeenCalledOnce();
                expect(page).toMatchObject({ ...shut, locked: { savedServerId: 'p', kind: 'aerocrypt' } });
                expect(lockSessionCryptOverlay).toHaveBeenCalledExactlyOnceWith({ sessionId: 's' });
            });

            it.each([
                ['in another folder', { kind: 'aerocrypt', anchor: '/other' }], ['of another kind', { kind: 'rclone-crypt', anchor: '/enc' }], ['no longer there', null],
            ])('does not open the one of the profile in its place (%s)', async (_, bound) => {
                const { page, maybeAutoUnlockProfileOverlay } = await afterFailure({ savedServerId: 'p' }, bound, async () => ({ vaultId: 'v', prefix: 'aerocrypt_provider' }));
                expect(maybeAutoUnlockProfileOverlay).not.toHaveBeenCalled();
                expect(page).toMatchObject({ ...shut, locked: { kind: 'aerocrypt', adHocScope: '/enc' } });
            });

            it('says the same on a tab with no saved profile', async () => {
                const { page } = await afterFailure({}, null, async () => null);
                expect(page).toMatchObject({ ...shut, locked: { kind: 'aerocrypt', adHocScope: '/enc' } });
            });

            it('stops saying it is decrypting once it is back', async () => {
                const { page } = await afterFailure({ savedServerId: 'p' }, { kind: 'aerocrypt', anchor: '/enc/' }, async () => ({ vaultId: 'v', prefix: 'aerocrypt_provider' }));
                expect(page).toMatchObject({ aeroCrypt: 'open', decrypting: false, locked: null });
            });
        });

        it('takes no overlay off another connection', async () => {
            const server = backend();
            const navigate = await navigation(scope(server, leaving));
            server.replaced();
            expect(await navigate('/a', undefined, false, 4)).toBeNull();
            expect(server.done).toEqual([]);
        });

        // The user's own navigation, which names no target.
        it.each([
            ['the path is placed', 'placeRemotePath', []],
            ['the target is read', 'captureGuiTarget', []],
            ['the overlay is taken off', 'provider_clear_crypt_overlay', ['provider_clear_crypt_overlay']],
        ])('enters no folder once cancelled while %s', async (_, step, done) => {
            const server = backend();
            const names = scope(server, leaving);
            const cancel = () => { names.remoteNavCounter.current += 1; names.remoteNavInFlightRef.current = 0; };
            const navigate = await navigation({
                ...names,
                placeRemotePath: async (path: string) => { if (step === 'placeRemotePath') cancel(); return path; },
                captureGuiTarget: async (check: () => void) => { if (step === 'captureGuiTarget') cancel(); check(); return server.open.epoch; },
                invoke: async (command: string, args?: object) => { const answer = await server.invoke(command, args); if (command === step) cancel(); return answer; },
            });
            expect(await navigate('/a')).toBeNull();
            expect(server.done).toEqual(done);
            // Inside the folder, where the overlay stays on.
            if (step === 'placeRemotePath') {
                expect(await navigate('/enc/sub')).toBeNull();
                expect(server.done).toEqual([]);
            }
            expect(names.notify.error).not.toHaveBeenCalled();
        });

        it('takes no overlay off a tab opened while it waits for the transfers', async () => {
            const server = backend();
            const navigate = await navigation(scope(server, {
                ...leaving, invoke: async (command: string, args?: object) => {
                    if (command === 'provider_clear_crypt_overlay') server.replaced();
                    return server.invoke(command, args);
                },
            }));
            expect(await navigate('/a')).toBeNull();
            expect(server.done).toEqual([]);
        });

        it('stops when the connection is replaced right after its own step', async () => {
            const server = backend();
            const navigate = await navigation(scope(server, {
                ...leaving, invoke: async (command: string, args?: object) => {
                    const answer = await server.invoke(command, args);
                    if (command === 'provider_clear_crypt_overlay') server.replaced();
                    return answer;
                },
            }));
            const moved = vi.fn();
            expect(await navigate('/a', undefined, false, 4, moved)).toBeNull();
            expect(server.done).toEqual(['provider_clear_crypt_overlay']);
            expect(moved).not.toHaveBeenCalled();
        });
    });

    describe('coming back into an encrypted folder', () => {
        const entering = { rawActiveCryptOverlay: () => ({ prefix: 'aerocrypt_provider' }), activeBoundRemoteScope: '/enc', sessions: [{ id: 's', savedServerId: 'p' }], activeSessionId: 's',
            isWithinCryptScope: (bound: string, path: string) => path.startsWith(bound), logger: { debug: vi.fn(), warn: vi.fn() } };

        it('puts the overlay on the connection of the turn, and follows the target that moved', async () => {
            const server = backend();
            const unlock = vi.fn(async (_id: string, _current: () => boolean, generation?: number) => { server.open.epoch += 2; return { vaultId: 'v', prefix: 'aerocrypt_provider', generation, guiTarget: server.open.epoch }; });
            const navigate = await navigation(scope(server, { ...entering, maybeAutoUnlockProfileOverlay: unlock }));
            const moved = vi.fn();
            expect(await navigate('/enc', undefined, false, 4, moved)).toBe('/enc');
            expect(unlock).toHaveBeenCalledExactlyOnceWith('p', expect.any(Function), 1, expect.any(Function));
            expect(moved).toHaveBeenCalledExactlyOnceWith(6);
        });

        it('does not open the overlay of the profile over another one of the tab', async () => {
            const server = backend();
            const unlock = vi.fn();
            const setLockedOverlayProfile = vi.fn();
            const navigate = await navigation(scope(server, { ...entering, maybeAutoUnlockProfileOverlay: unlock, setLockedOverlayProfile, getEnabledProfileOverlay: async () => ({ kind: 'aerocrypt', anchor: '/other' }) }));
            expect(await navigate('/enc')).toBeNull();
            expect(unlock).not.toHaveBeenCalled();
            expect(server.done).toEqual([]);
            expect(setLockedOverlayProfile).toHaveBeenCalledExactlyOnceWith({ savedServerId: 'p', kind: 'aerocrypt', adHocScope: '/enc' });
        });

        it('takes the overlay off again when the folder cannot be entered, and stays on its connection', async () => {
            const server = backend();
            const unlock = async (_id: string, _current: () => boolean, generation?: number) => { server.open.epoch += 2; return { vaultId: 'v', prefix: 'aerocrypt_provider', generation, guiTarget: server.open.epoch }; };
            const navigate = await navigation(scope(server, { ...entering, invoke: missing(server, '/enc/gone'), maybeAutoUnlockProfileOverlay: unlock }));
            const moved = vi.fn();
            expect(await navigate('/enc/gone', undefined, false, 4, moved)).toBeNull();
            expect(server.done).toEqual(['provider_clear_crypt_overlay', 'provider_change_dir']);
            expect(moved).toHaveBeenCalledExactlyOnceWith(7);
            expect(server.open.epoch).toBe(7);
        });

        it('does not go on with an overlay somebody put there right after its own step', async () => {
            const server = backend();
            const unlock = async (_id: string, _current: () => boolean, generation?: number) => { const guiTarget = ++server.open.epoch; server.open.epoch += 1; return { vaultId: 'v', prefix: 'aerocrypt_provider', generation, guiTarget }; };
            const navigate = await navigation(scope(server, { ...entering, maybeAutoUnlockProfileOverlay: unlock }));
            expect(await navigate('/enc', undefined, false, 4)).toBeNull();
            expect(server.done).toEqual([]);
        });

        it('says the overlay is off again, and where the turn is, also when the old folder cannot be listed', async () => {
            const server = backend();
            const unlock = async (_id: string, _current: () => boolean, generation?: number) => { server.open.epoch += 2; return { vaultId: 'v', prefix: 'aerocrypt_provider', generation, guiTarget: server.open.epoch }; };
            const page = { setAeroCryptVaultId: vi.fn(), setRcloneCryptVaultId: vi.fn(), setCryptOverlayOwner: vi.fn(), setSessions: vi.fn(), aeroCryptVaultId: null, rcloneCryptVaultId: null, cryptOverlayOwner: null };
            const navigate = await navigation(scope(server, { ...entering, ...page, maybeAutoUnlockProfileOverlay: unlock,
                invoke: async (command: string, args?: object) => { if (command === 'provider_change_dir') throw 'the server timed out'; return server.invoke(command, args); } }));
            const moved = vi.fn();
            expect(await navigate('/enc/gone', undefined, false, 4, moved)).toBeNull();
            expect(moved).toHaveBeenCalledExactlyOnceWith(7);
            expect(server.open.epoch).toBe(7);
            for (const set of [page.setAeroCryptVaultId, page.setRcloneCryptVaultId, page.setCryptOverlayOwner]) expect(set).toHaveBeenLastCalledWith(null);
            const [plain] = page.setSessions.mock.lastCall![0]([{ id: 's', savedServerId: 'p', cryptOverlay: { vaultId: 'v' }, cryptOverlayKind: 'aerocrypt' }]);
            expect(plain.cryptOverlay).toBeUndefined();
        });

        it('stays on its connection when the overlay was applied and could not be placed', async () => {
            const server = backend();
            const unlock = async (_id: string, _current: () => boolean, _generation?: number, targetLeft?: (left: number) => void) => { server.open.epoch += 2; targetLeft?.(server.open.epoch); return null; };
            const names = scope(server, { ...entering, connectionOwner: '1:1', isConnected: true, GuiError, TURN_CONNECTION_GONE: 'gone', maybeAutoUnlockProfileOverlay: unlock });
            const moved = vi.fn();
            const navigate = await navigation(names);
            const turnHoldsConnection = await load('turnHoldsConnection', names);
            const run = await handler<(...args: unknown[]) => Promise<unknown>>('navigate', { ...names, changeRemoteDirectory: navigate, turnHoldsConnection, turnFailure: await load('turnFailure', { ...names, turnHoldsConnection }) });
            expect(await run('remote', '/enc', 4, moved).then(() => 'done', (error: GuiError) => error.code)).toBe('action_failed');
            expect(moved).toHaveBeenCalledExactlyOnceWith(6);
            expect(server.done).toEqual([]);
        });

        it('opens nothing on a connection that came in during it', async () => {
            const server = backend();
            const unlock = async (_id: string, _current: () => boolean, generation?: number) => { const guiTarget = ++server.open.epoch; server.replaced(); return { vaultId: 'v', prefix: 'aerocrypt_provider', generation, guiTarget }; };
            const navigate = await navigation(scope(server, { ...entering, maybeAutoUnlockProfileOverlay: unlock }));
            expect(await navigate('/enc', undefined, false, 4)).toBeNull();
            expect(server.done).toEqual([]);
        });
    });
});

describe('what a gui_run answers when it did nothing', () => {
    const page = async (server: ReturnType<typeof backend>, more: Record<string, unknown> = {}) => {
        const names = scope(server, { connectionOwner: '1:1', isConnected: true, GuiError, TURN_CONNECTION_GONE: 'gone', ...more });
        const turnHoldsConnection = await load('turnHoldsConnection', names);
        return { ...names, turnHoldsConnection, turnFailure: await load('turnFailure', { ...names, turnHoldsConnection }) };
    };
    const code = (run: Promise<unknown>) => run.then(() => 'done', (error: GuiError) => error.code);

    it.each<[string, unknown[], string]>([
        ['navigate', ['remote', '/a', 4], 'changeRemoteDirectory'], ['refresh', ['remote', 4], 'loadRemoteFiles'], ['disconnect', [4], 'disconnectFromFtp'],
    ])('%s: the connection of the turn is gone, or the server refused', async (name, args, does) => {
        const server = backend();
        const run = await handler<(...args: unknown[]) => Promise<unknown>>(name, await page(server, { [does]: async () => (does === 'disconnectFromFtp' ? false : null) }));
        expect(await code(run(...args))).toBe('action_failed');
        server.replaced();
        expect(await code(run(...args))).toBe('connection_changed');
        Object.assign(server.open, { epoch: 4, holds: false });
        expect(await code(run(...args))).toBe('connection_changed');
    });

    it('navigate goes on from the target its own step moved', async () => {
        const server = backend();
        const run = await handler<(...args: unknown[]) => Promise<unknown>>('navigate', await page(server, {
            changeRemoteDirectory: async (...args: unknown[]) => { server.open.epoch = 7; (args[4] as (target: number) => void)(7); return null; } }));
        const moved = vi.fn();
        expect(await code(run('remote', '/a', 4, moved))).toBe('action_failed');
        expect(moved).toHaveBeenCalledExactlyOnceWith(7);
    });

    it('select touches only the panel of the connection of the turn', async () => {
        const server = backend();
        const setPanelSelection = vi.fn(() => true);
        const select = async (connectionOwner?: string) => code((await handler<(...args: unknown[]) => Promise<unknown>>('select', await page(server, { setPanelSelection, connectionOwner })))('remote', [], 'all', 4));
        expect(await select('1:1')).toBe('done');
        expect(setPanelSelection).toHaveBeenCalledTimes(1);
        // The panel still shows the account before.
        expect(await select('2:2')).toBe('connection_changed');
        expect(await select()).toBe('connection_changed');
        server.replaced();
        expect(await select('1:1')).toBe('connection_changed');
        expect(setPanelSelection).toHaveBeenCalledTimes(1);
    });
});

describe('a local folder AeroAgent opens while Navigation Sync is on', () => {
    type Local = (path: string, opts?: { turn?: { target?: number } }) => Promise<string | null>;
    const setSyncNavDialog = vi.fn();
    const synced = async (server: ReturnType<typeof backend>, protocol: string, invoke: unknown = server.invoke) => {
        const currentLocalPathRef = { current: '/l' };
        const names = scope(server, { invoke, connectionOwner: '1:1', isConnected: true, isSyncNavigation: true, syncBasePaths: { local: '/l', remote: '/r' },
            liveConnectionParams: { protocol }, useLatestCallback: (run: unknown) => run, localNavGate: { enter: () => true, leave: () => {} },
            currentLocalPathRef, loadLocalFiles: async (path: string) => { currentLocalPathRef.current = path; return true; },
            planProviderSyncMirror: async () => ({ kind: 'legacy' }), setSyncNavDialog, joinedMirrorPath, rememberLastFolder: false, isTrashView: false });
        return load<Local>('changeLocalDirectory', { ...names, turnHoldsConnection: await load('turnHoldsConnection', names) });
    };

    it.each([['webdav', 'provider_change_dir'], ['ftp', 'change_directory']])('moves the remote panel on the connection of the turn alone (%s)', async (protocol, command) => {
        const server = backend();
        const open = await synced(server, protocol);
        expect(await open('/l/a', { turn: { target: 4 } })).toBe('/l/a');
        expect(server.invoke).toHaveBeenLastCalledWith(command, { path: '/r/a', expectedGuiTarget: 4 });
        server.done.length = 0;
        server.replaced();
        expect(await open('/l/b', { turn: { target: 4 } })).toBe('/l/b');
        // A turn that started with nothing open.
        expect(await open('/l/b', { turn: {} })).toBe('/l/b');
        expect(server.done).toEqual([]);
        // The user's own click names no turn.
        expect(await open('/l/b')).toBe('/l/b');
        expect(server.done).toEqual([command]);
    });

    it('asks nothing about a missing folder on a connection that came in during it', async () => {
        const server = backend();
        const open = await synced(server, 'webdav', async (command: string, args?: object) => {
            if (command === 'provider_change_dir') server.replaced();
            return server.invoke(command, args);
        });
        expect(await open('/l/a', { turn: { target: 4 } })).toBe('/l/a');
        expect(server.done).toEqual([]);
        expect(setSyncNavDialog).not.toHaveBeenCalled();
    });
});
