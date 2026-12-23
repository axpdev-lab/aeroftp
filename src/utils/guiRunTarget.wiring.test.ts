// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { transformWithOxc } from 'vite';
import { describe, expect, it, vi } from 'vitest';
import app from '../App.tsx?raw';
import { QueuedTargetChangedError } from './queuedTarget';
import { isTargetChangedRefusal } from './targetChanged';

// The production functions behind AeroAgent's gui_run, on a backend that
// checks a target only when the command names one, as the Rust side does.

/** Everything the function names and the test does not is a silent stand-in. */
async function load<T>(name: string, scope: Record<string, unknown>): Promise<T> {
    const start = app.indexOf(`  const ${name} = async`);
    const stop = app.indexOf('\n  };\n', start);
    if (start < 0 || stop < 0) throw new Error(`App.tsx has no ${name}`);
    const { code } = await transformWithOxc(app.slice(start, stop + 6), `${name}.ts`);
    const names = new Proxy(scope, {
        has: (target, key) => typeof key === 'string' && (key in target || !(key in globalThis)),
        get: (target, key) => (typeof key === 'symbol' ? undefined : key in target ? target[key as string] : () => undefined),
    });
    return new Function('names', `with (names) { ${code}\nreturn ${name}; }`)(names);
}

function backend() {
    const open = { epoch: 4, generation: 1 };
    const done: string[] = [];
    const invoke = vi.fn(async (command: string, args: { path?: string; expectedGuiTarget?: number; expectedGeneration?: number } = {}) => {
        if (command === 'provider_gui_target_epoch') return open.epoch;
        if (command === 'provider_connection_generation') return open.generation;
        if ((args.expectedGuiTarget !== undefined && args.expectedGuiTarget !== open.epoch) ||
            (args.expectedGeneration !== undefined && args.expectedGeneration !== open.generation)) {
            throw 'CONNECTION_CHANGED: the remote target changed; nothing was done';
        }
        done.push(command);
        if (command === 'provider_clear_crypt_overlay') open.epoch += 1;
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
            const navigate = await load<Navigate>('changeRemoteDirectory', scope(server, leaving));
            const moved = vi.fn();
            expect(await navigate('/a', undefined, false, 4, moved)).toBe('/a');
            expect(moved).toHaveBeenCalledExactlyOnceWith(5);
            expect(server.done).toEqual(['provider_clear_crypt_overlay', 'provider_change_dir']);
        });

        it('takes no overlay off another connection', async () => {
            const server = backend();
            const navigate = await load<Navigate>('changeRemoteDirectory', scope(server, leaving));
            server.replaced();
            expect(await navigate('/a', undefined, false, 4)).toBeNull();
            expect(server.done).toEqual([]);
        });

        it('stops when the connection is replaced right after its own step', async () => {
            const server = backend();
            const navigate = await load<Navigate>('changeRemoteDirectory', scope(server, {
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
            const unlock = vi.fn(async (_id: string, _current: () => boolean, generation?: number) => { server.open.epoch += 2; return { vaultId: 'v', prefix: 'aerocrypt_provider', generation }; });
            const navigate = await load<Navigate>('changeRemoteDirectory', scope(server, { ...entering, maybeAutoUnlockProfileOverlay: unlock }));
            const moved = vi.fn();
            expect(await navigate('/enc', undefined, false, 4, moved)).toBe('/enc');
            expect(unlock).toHaveBeenCalledExactlyOnceWith('p', expect.any(Function), 1);
            expect(moved).toHaveBeenCalledExactlyOnceWith(6);
        });

        it('opens nothing on a connection that came in during it', async () => {
            const server = backend();
            const unlock = async (_id: string, _current: () => boolean, generation?: number) => { server.replaced(); return { vaultId: 'v', prefix: 'aerocrypt_provider', generation }; };
            const navigate = await load<Navigate>('changeRemoteDirectory', scope(server, { ...entering, maybeAutoUnlockProfileOverlay: unlock }));
            expect(await navigate('/enc', undefined, false, 4)).toBeNull();
            expect(server.done).toEqual([]);
        });
    });
});

it('every gui_run handler on the remote panel passes the target of the turn', () => {
    const handlers = app.slice(app.indexOf('    aeroSyncCompare: async target =>'), app.indexOf('    ...createSettingsHandlers({'));
    expect(handlers).toContain('!!(rcloneCryptVaultId || aeroCryptVaultId), guiTarget, moved)');
    expect(handlers).toContain('{ epoch: target, check: () => {} }');
    expect(handlers).toContain("disconnectFromFtp('button', target)");
    expect(handlers).toContain('captureGuiTarget(() => {}) !== target');
});
