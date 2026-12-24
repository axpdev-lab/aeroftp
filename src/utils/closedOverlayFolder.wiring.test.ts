// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { transformWithOxc } from 'vite';
import { describe, expect, it, vi } from 'vitest';
import app from '../App.tsx?raw';
import { isWithinCryptScope, knownCryptScope, resolveBoundCryptScope } from './cryptScope';

// The backend remembers where a closed encrypted folder is and refuses the
// writes in it. These are the places of the window that tell it, run as they
// are in App.tsx on a stand-in of that backend.

/** Everything the block names and the test does not is a silent stand-in. */
async function run<T>(source: string, result: string, scope: Record<string, unknown>): Promise<T> {
    const { code } = await transformWithOxc(`async function block() { ${source}\n${result} }`, 'app.ts');
    const names = new Proxy(scope, {
        has: (target, key) => typeof key === 'string' && (key in target || !(key in globalThis)),
        get: (target, key) => (typeof key === 'symbol' ? undefined : key in target ? target[key as string] : () => undefined),
    });
    return new Function('names', `with (names) { ${code}\nreturn block(); }`)(names);
}
function part(start: string, end: string, after = 0): string {
    const from = app.indexOf(start, after);
    const to = app.indexOf(end, from + 1);
    if (from < 0 || to < 0) throw new Error(`block not found in App.tsx: ${start}`);
    return app.slice(from, to);
}

/** The commands that change the overlay, as the Rust side answers them. */
function backend(closed: string | null = null) {
    const state = { closed, generation: 7, refuses: (path: string) => state.closed !== null && isWithinCryptScope(state.closed, path) };
    const invoke = vi.fn(async (command: string, args: { lockedScope?: string; path?: string } = {}): Promise<unknown> => {
        if (command === 'provider_connection_generation') return state.generation;
        if (command === 'provider_clear_crypt_overlay' || command === 'provider_arm_crypt_capability') {
            if (args.lockedScope !== undefined) state.closed = args.lockedScope;
            else if (command === 'provider_clear_crypt_overlay') state.closed = null;
            return 5;
        }
        return { files: [], current_path: args.path };
    });
    return { state, invoke };
}
/** Lets the work a block started, and did not wait for, end. */
const SETTLE = 'await new Promise((done) => setTimeout(done, 0));';
const shut = ['/B', '/B/docs/x', '/plain/x'];

describe('a lock that wipes the keys', () => {
    const LOCK = part('  const lockCryptOverlay = () => ', '  // Right-click the crypt overlay badge');
    const names = (invoke: unknown, notify: object = {}) => ({ invoke, notify, activeBoundRemoteScope: '/B', humanLog: { logRaw: vi.fn() }, t: (key: string) => key });
    const dialogs = [0, 1].map((n) => {
        const first = app.indexOf('            onLocked={() => {');
        const at = n ? app.indexOf('            onLocked={() => {', first + 1) : first;
        return `const press = ${part('onLocked={', '\n            }}\n', at).slice('onLocked={'.length)}\n};`;
    });
    it.each([
        ['the badge menu', 'const press = hardLockActiveCryptOverlay;'], ['the rclone crypt dialog', dialogs[0]], ['the AeroCrypt dialog', dialogs[1]],
    ])('from %s leaves the folder closed and the others writable, in one step', async (_, press) => {
        const { state, invoke } = backend();
        await run(`${LOCK}\n${press}`, `press(); ${SETTLE}`, { ...names(invoke), setTimeout });
        expect(shut.map(state.refuses)).toEqual([true, true, false]);
        expect(invoke.mock.calls).toEqual([['provider_clear_crypt_overlay', { full: true, lockedScope: '/B' }]]);
    });
    it('says it when the backend could not', async () => {
        const notify = { error: vi.fn() };
        await run(LOCK, 'await lockCryptOverlay();', names(async () => { throw 'still in progress'; }, notify));
        expect(notify.error).toHaveBeenCalledExactlyOnceWith('common.error', 'still in progress');
    });
});

describe('a connection that opens outside the encrypted folder of its profile', () => {
    const CLOSE = part('  const closeOverlayFolder = async (', '  const getEnabledProfileOverlay = async (');
    const VAULTS = "// A new connection must not inherit another session's vault mirrors.";
    const at = [0, 1, 2, 3].reduce<number[]>((found) => [...found, app.indexOf(VAULTS, (found[found.length - 1] ?? -1) + 1)], []);
    const connects = [
        ['a provider with a sign-in page', `${part(VAULTS, 'const listedPath = ', at[0])} }`],
        ['Quick Connect', `{ ${part(VAULTS, '// The folder the tab shows:', at[1])}`],
        ['a saved provider with a sign-in page', `${part(VAULTS, 'const listedPath = ', at[2])} }`],
        ['a saved server', `{ ${part(VAULTS, 'if (overlayHint && overlaySavedId && !overlayHint.opensOutside) {', at[3])}`],
    ];
    const connect = async (block: string, opensOutside: boolean) => {
        const { state, invoke } = backend();
        const hint = { kind: 'aerocrypt', anchor: '/B', opensOutside, loginFolder: null };
        await run(`${CLOSE}\n${block}`, SETTLE, {
            invoke, knownCryptScope, overlayHint: hint, savedOverlayHint: hint, overlaySavedId: 'p', savedOverlaySavedId: 'p', overlayReloadedVaultRef: {}, overlaySuppressedRef: {}, setTimeout,
            connectPhase: 3, remoteConnectPhaseVersionRef: { current: 3 }, connectScope: { step: (work: () => Promise<unknown>) => work() },
        });
        return { state, invoke };
    };
    it.each(connects)('closes that folder until it is entered (%s)', async (_, block) => {
        const { state, invoke } = await connect(block, true);
        expect(shut.map(state.refuses)).toEqual([true, true, false]);
        expect(invoke).toHaveBeenLastCalledWith('provider_arm_crypt_capability', { expectedGeneration: 7, lockedScope: '/B' });
    });
    it.each(connects)('leaves it to the unlock when it opens inside (%s)', async (_, block) => {
        expect((await connect(block, false)).invoke).not.toHaveBeenCalled();
    });
    it('closes nothing on the connection that took its place, and does not speak of it', async () => {
        const { state, invoke } = backend();
        const notify = { error: vi.fn() };
        const close = await run<(scope: string, isCurrent: () => boolean) => Promise<void>>(CLOSE, 'return closeOverlayFolder;', { invoke, knownCryptScope, notify, t: (key: string) => key });
        await close('/B', () => false);
        expect(state.closed).toBeNull();
        invoke.mockRejectedValue('CONNECTION_CHANGED');
        await close('/B', () => false);
        expect(notify.error).not.toHaveBeenCalled();
        await close('/B', () => true);
        expect(notify.error).toHaveBeenCalledOnce();
    });
});

describe('the dialog that unlocks the overlay of a profile', () => {
    it('closes its folder, and not the others, while the overlay is not open', async () => {
        const { state, invoke } = backend();
        const block = part("      if (savedServerId) {\n        await invoke('provider_arm_crypt_capability'", '      await activateProviderCryptOverlay(');
        await run(block, '', { invoke, knownCryptScope, savedServerId: 'p', params: { remoteScope: '~/B' }, placeOverlayScope: async () => '/B' });
        expect(shut.map(state.refuses)).toEqual([true, true, false]);
    });
});

describe('a navigation of a tab whose overlay is locked', () => {
    // Without a saved profile nothing can open it again on the way in: the
    // folder is entered as the server shows it, and stays closed.
    it('enters the folder of a tab with no saved profile without opening it to the writes', async () => {
        const { state, invoke } = backend('/B');
        const session = { id: 'tab', cryptOverlay: null, cryptOverlayKind: 'aerocrypt', cryptOverlayScope: '/B' };
        const open = await run<{ go: (path: string) => Promise<string | null> }>(part('  const changeRemoteDirectory = async (', '\n  };\n'), '};\nreturn { go: changeRemoteDirectory };', {
            invoke, sessions: [session], activeSessionId: 'tab', isSyncNavigation: false, syncBasePaths: null, aeroVaultOverlaySession: null, isWithinCryptScope, resolveBoundCryptScope,
            activeBoundRemoteScope: resolveBoundCryptScope(session), currentRemotePath: '/', currentRemoteDisplayPath: '/', liveConnectionParams: { protocol: 'webdav' }, usesProviderApi: () => true,
            rawActiveCryptOverlay: () => null, resolveTargetDisplayPath: (_: string, path: string) => path, remoteNavInFlightRef: { current: 0 }, remoteNavCounter: { current: 0 },
            overlayLogIdRef: { current: null }, notify: { error: vi.fn() }, humanLog: { logStart: vi.fn(), logError: vi.fn(), logSuccess: vi.fn(), logNavigate: vi.fn(), updateEntry: vi.fn() }, t: (key: string) => key,
        });
        expect(await open.go('/B')).toBe('/B');
        expect(await open.go('/plain')).toBe('/plain');
        expect(await open.go('/B')).toBe('/B');
        expect(invoke.mock.calls.map(([command]) => command).filter((command) => command.includes('crypt'))).toEqual([]);
        expect(shut.map(state.refuses)).toEqual([true, true, false]);
    });
});
