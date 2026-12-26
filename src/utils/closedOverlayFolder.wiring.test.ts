// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { transformWithOxc } from 'vite';
import { describe, expect, it, vi } from 'vitest';
import app from '../App.tsx?raw';
import { LOCAL, REMOTE, fixture, local } from '../components/appTransfers.testkit';
import aeroDialog from '../components/AeroCryptUnlock.tsx?raw';
import rcloneDialog from '../components/RcloneCryptUnlock.tsx?raw';
import type { TransferItem } from '../components/TransferQueue';
import { ConnectScope } from '../gui/connectScope';
import { isInterruptibleTransfer } from '../components/transferQueueActions';
import { hasActiveTransfers } from './quitApp';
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

const APP_LOCK = part('  const cryptLockInFlightRef = ', '  // Right-click the crypt overlay badge');
const TOGGLE = part('  const toggleActiveCryptOverlay = () => {', '    // LT2b: auto-unlock already failed');

describe('a lock of the open overlay', () => {
    const dialogs = [0, 1].map((n) => {
        const first = app.indexOf('            onLocked={');
        const at = n ? app.indexOf('            onLocked={', first + 1) : first;
        return `const press = ${part('onLocked={', '}\n', at).slice('onLocked={'.length)};`;
    });
    const wipes = [
        ['the badge menu', part('action: () => void hardLock', ',\n').replace('action:', 'const press =')],
        ['the rclone crypt dialog', dialogs[0]],
        ['the AeroCrypt dialog', dialogs[1]],
    ];
    const all = [...wipes, ['the overlay toggle', `${TOGGLE} };\nconst press = toggleActiveCryptOverlay;`]];

    type Row = Pick<TransferItem, 'status' | 'restored'>;
    /** What the queue of the page answers with these rows. */
    const queue = (items: Row[]) => ({
        items,
        hasActiveTransfers: items.some((row) => row.status === 'transferring' || row.status === 'pending'),
        hasActiveTransfersNow: () => items.some(isInterruptibleTransfer),
    });
    const interrupted: Row = { status: 'pending', restored: true };

    /** The page with the overlay of tab `a` open, and a lock whose answer the test gives. */
    function page(answer: () => Promise<unknown> = async () => 5) {
        const { state, invoke: known } = backend();
        const live = { tab: 'a', locks: [] as unknown[][] };
        const invoke = vi.fn(async (command: string, args?: { lockedScope?: string }) => {
            if (command === 'provider_gui_target_epoch') return 4;
            live.locks.push([command, args]);
            await answer();
            return known(command, args);
        });
        const shown = { setAeroCryptVaultId: vi.fn(), setRcloneCryptVaultId: vi.fn(), setCryptOverlayOwner: vi.fn(), loadRemoteFiles: vi.fn(async () => undefined) };
        const lockSessionCryptOverlay = vi.fn();
        const logRaw = vi.fn();
        const notify = { error: vi.fn(), info: vi.fn() };
        // What runs on this connection, as the refs of App.tsx hold it.
        const running = {
            activeTransferRef: { current: null as unknown }, batchOperationPendingRef: { current: null as unknown }, transfersInFlightRef: { current: 0 },
            syncRunnerPendingRef: { current: null as unknown }, aeroSyncBusyRef: { current: false },
            transferQueue: queue([]),
            hasActiveTransfer: false, aeroSyncBusy: false,
        };
        const scope = {
            invoke, notify, ...shown, ...running, hasActiveTransfers, isInterruptibleTransfer, lockSessionCryptOverlay, humanLog: { logRaw }, t: (key: string) => key, setTimeout,
            activeBoundRemoteScope: '/B', activeSessionId: 'a', latestActiveSessionId: () => live.tab, sessions: [{ id: 'a', cryptOverlayKind: 'aerocrypt' }],
            aeroCryptVaultId: 'v', quotaConnectionRef: { current: 1 }, useRef: <T,>(current: T) => ({ current }), overlayBadgeDecrypting: false,
            captureGuiTarget: async (check: () => void) => { check(); return invoke('provider_gui_target_epoch'); }, QueuedTargetChangedError: Error,
        };
        const says = () => [shown.setAeroCryptVaultId, shown.setRcloneCryptVaultId, shown.setCryptOverlayOwner, lockSessionCryptOverlay, logRaw].map((fn) => fn.mock.calls.length);
        return { state, scope, live, running, shown, says, notify, lockSessionCryptOverlay };
    }
    const press = (source: string, on: ReturnType<typeof page>, then = SETTLE) => run(`${APP_LOCK}\n${source}`, `const answer = press(); ${then}\nreturn answer;`, on.scope);

    it.each(wipes)('from %s leaves the folder closed and the others writable, in one step', async (_, source) => {
        const on = page();
        await press(source, on);
        expect(shut.map(on.state.refuses)).toEqual([true, true, false]);
        expect(on.live.locks).toEqual([['provider_clear_crypt_overlay', { full: true, lockedScope: '/B', expectedGuiTarget: 4 }]]);
    });
    // The dialog drops its keys and its recovery kit on the answer.
    it.each(wipes)('from %s answers without waiting for the listing', async (_, source) => {
        const on = page();
        on.shown.loadRemoteFiles.mockReturnValue(new Promise(() => {}));
        const slow = new Promise((done) => setTimeout(() => done('still waiting'), 200));
        expect(await Promise.race([run(`${APP_LOCK}\n${source.replace('() => void hard', '() => hard')}`, 'return press();', on.scope), slow])).toBe(true);
        expect(on.shown.loadRemoteFiles).toHaveBeenCalledOnce();
    });
    it('from the toggle keeps the keys', async () => {
        const on = page();
        await press(all[3][1], on);
        expect(on.live.locks).toEqual([['provider_lock_crypt_overlay', { expectedGuiTarget: 4 }]]);
    });
    it.each(all)('from %s says it is locked once the backend has done it', async (_, source) => {
        let done = () => {};
        const on = page(() => new Promise<void>((resolve) => { done = resolve; }));
        const pressed = press(source, on, '');
        await vi.waitFor(() => expect(on.live.locks).toHaveLength(1));
        expect(on.says()).toEqual([0, 0, 0, 0, 0]);
        done();
        await pressed;
        await vi.waitFor(() => expect(on.shown.loadRemoteFiles).toHaveBeenCalledOnce());
        expect(on.says()).toEqual([1, 1, 1, 1, 1]);
        expect(on.notify.error).not.toHaveBeenCalled();
    });
    it.each(all)('from %s that the backend gives up on leaves it open, and shows why', async (_, source) => {
        const on = page(async () => { throw 'still in progress'; });
        await press(source, on);
        expect(on.says()).toEqual([0, 0, 0, 0, 0]);
        expect(on.notify.error).toHaveBeenCalledExactlyOnceWith('common.error', 'still in progress');
    });
    // Each button is disabled too (CryptOverlayBadge, ContextMenu and the two
    // dialogs have their tests): this is a transfer that started after the
    // page was drawn.
    it.each(all.flatMap(([from, source]) => ([
        ['a transfer', (on) => { on.running.activeTransferRef.current = {}; }, (on) => { on.running.activeTransferRef.current = null; }],
        ['a batch', (on) => { on.running.batchOperationPendingRef.current = {}; }, (on) => { on.running.batchOperationPendingRef.current = null; }],
        ['a single file', (on) => { on.running.transfersInFlightRef.current = 1; }, (on) => { on.running.transfersInFlightRef.current = 0; }],
        ['the queue', (on) => { on.running.transferQueue.hasActiveTransfersNow = () => true; }, (on) => { on.running.transferQueue.hasActiveTransfersNow = () => false; }],
        ['a sync', (on) => { on.running.aeroSyncBusyRef.current = true; }, (on) => { on.running.aeroSyncBusyRef.current = false; }],
    ] as [string, (on: ReturnType<typeof page>) => void, (on: ReturnType<typeof page>) => void][]).map(([what, starts, ends]) => [from, what, source, starts, ends] as const)))('from %s does nothing while %s runs, and locks once it ended', async (_from, _what, source, starts, ends) => {
        const on = page();
        starts(on);
        await press(source, on);
        expect(on.live.locks).toEqual([]);
        expect(on.says()).toEqual([0, 0, 0, 0, 0]);
        expect(on.notify.info).toHaveBeenCalledExactlyOnceWith('transfer.crossProfile.transferInProgress');
        ends(on);
        await press(source, on);
        expect(on.live.locks).toHaveLength(1);
    });
    it.each([
        ['hasActiveTransfer', { hasActiveTransfer: true }],
        ['a running row of the queue', { transferQueue: queue([{ status: 'transferring' }]) }],
        ['a waiting row of the queue', { transferQueue: queue([{ status: 'pending' }]) }],
        ['a row that runs next to an interrupted one', { transferQueue: queue([interrupted, { status: 'transferring' }]) }],
        ['an interrupted row resumed', { transferQueue: queue([{ status: 'pending', restored: false }]) }],
        ['a sync', { aeroSyncBusy: true }],
    ])('is shown as not possible during %s, everywhere it can be pressed', async (_, during) => {
        const on = page();
        const shown = (scope: object) => run(part('  const overlayLockBlocked = ', '  const cryptLockInFlightRef = '), 'return overlayLockBlocked;', scope as Record<string, unknown>);
        expect(await shown(on.scope)).toBeUndefined();
        expect(await shown({ ...on.scope, ...during })).toBe('transfer.crossProfile.transferInProgress');
        expect(app.split('lockBlocked={overlayLockBlocked}')).toHaveLength(4);
        expect(app.split('<ContextMenu ')[1].split('/>')[0]).toContain('transferRunning={overlayLockBlocked}');
        const menu = part('  const showCryptBadgeMenu = ', "      if (kind === 'aerocrypt') {");
        expect(menu).toMatch(/action: \(\) => toggleActiveCryptOverlay\(\),\s+offDuringTransfer: lit,/);
        expect(menu).toMatch(/action: \(\) => void hardLockActiveCryptOverlay\(\),\s+offDuringTransfer: true,/);
    });
    // Seen live before 4.3.0: a transfer interrupted by closing the app is back
    // in the queue, still, and the lock was off until Resume or Discard.
    it('is possible, and shown so, with only transfers interrupted in an earlier session', async () => {
        const on = page();
        Object.assign(on.scope, { transferQueue: queue([interrupted, { status: 'staged' }, { status: 'completed' }, { status: 'error' }]) });
        expect(await run(part('  const overlayLockBlocked = ', '  const cryptLockInFlightRef = '), 'return overlayLockBlocked;', on.scope)).toBeUndefined();
        await press(all[3][1], on);
        expect(on.live.locks).toEqual([['provider_lock_crypt_overlay', { expectedGuiTarget: 4 }]]);
    });
    it('pressed twice asks once', async () => {
        const on = page();
        await press('const press = () => { void hardLockActiveCryptOverlay(); return hardLockActiveCryptOverlay(); };', on);
        expect(on.live.locks).toHaveLength(1);
    });
    it('that ends on another tab locks its own, and leaves what is shown', async () => {
        const on = page(async () => { on.live.tab = 'b'; });
        await press(wipes[0][1], on);
        expect(on.lockSessionCryptOverlay).toHaveBeenCalledExactlyOnceWith({ sessionId: 'a' });
        expect(on.says()).toEqual([0, 0, 0, 1, 1]);
        expect(on.shown.loadRemoteFiles).not.toHaveBeenCalled();
    });

    it.each([['rclone crypt', rcloneDialog], ['AeroCrypt', aeroDialog]])('keeps the %s dialog as it is until the overlay is locked', async (_, source) => {
        const from = source.indexOf('    const handleLock = async () => {');
        const handleLock = source.slice(from, source.indexOf('\n    };\n', from));
        for (const locked of [false, true]) {
            const clearSensitiveState = vi.fn();
            const releaseToolVault = vi.fn();
            const onLocked = vi.fn(async () => { expect(clearSensitiveState).not.toHaveBeenCalled(); return locked; });
            await run(`${handleLock}\n};`, 'await handleLock();', { vaultInfo: {}, loading: false, onLocked, clearSensitiveState, releaseToolVault, setLoading: vi.fn() });
            expect(onLocked).toHaveBeenCalledOnce();
            expect(clearSensitiveState).toHaveBeenCalledTimes(locked ? 1 : 0);
            if (!locked) expect(releaseToolVault).not.toHaveBeenCalled();
        }
    });
});

describe('many files at once on GitHub or GitLab with the overlay open', () => {
    // Their one commit writes on the server past the overlay: in its folder
    // the files go one at a time, through it.
    const files = [local('a.txt'), local('b.txt')];
    it.each([
        ['github', REMOTE, ['provider_upload_file', 'provider_upload_file']],
        ['gitlab', REMOTE, ['provider_upload_file', 'provider_upload_file']],
        ['github', '/elsewhere', ['github_batch_upload']],
        ['gitlab', '/elsewhere', ['gitlab_batch_upload']],
        ['github', undefined, ['github_batch_upload']],
    ] as const)('%s, encrypted folder %s: the upload', async (protocol, openCryptFolder, sent) => {
        const f = fixture({ protocol, openCryptFolder, folders: { [LOCAL]: files } });
        await f.drop(files, false, REMOTE, 'local');
        expect(f.invoke.mock.calls.map(([command]) => command).filter((command) => command.includes('upload'))).toEqual(sent);
        expect(f.written()).toEqual([`${REMOTE}/a.txt`, `${REMOTE}/b.txt`]);
        expect(f.notify.error).not.toHaveBeenCalled();
    });

    const DELETE = part('  const deleteMultipleRemoteFiles = withBatchLatch(', '\n  // Moving local items to the trash');
    const IN_FOLDER = part('  const inOpenCryptFolder = ', '\n\n');
    it.each([
        ['github', '/B', ['provider_delete_file', 'provider_delete_dir']],
        ['gitlab', '/B', ['provider_delete_file', 'provider_delete_dir']],
        ['github', '/elsewhere', ['github_batch_delete', 'provider_delete_dir']],
        ['gitlab', '/elsewhere', ['gitlab_batch_delete', 'provider_delete_dir']],
        ['github', null, ['github_batch_delete', 'provider_delete_dir']],
    ])('%s, encrypted folder %s: the delete', async (protocol, open, sent) => {
        const invoke = vi.fn(async (_command: string, _args?: unknown): Promise<unknown> => undefined);
        const remoteFiles = [{ name: 'a.txt', path: '/B/a.txt', is_dir: false }, { name: 'sub', path: '/B/sub', is_dir: true }];
        await run(`${IN_FOLDER}\n${DELETE}`, 'await deleteMultipleRemoteFiles();', {
            invoke, remoteFiles, confirmBeforeDelete: false, currentRemotePath: '/B', selectedRemoteFiles: new Set(['a.txt', 'sub']), liveConnectionParams: { protocol },
            isWithinCryptScope, activeBoundRemoteScope: open, rawActiveCryptOverlay: () => (open === null ? null : { vaultId: 'v' }),
            withBatchLatch: <T,>(fn: T) => fn, remoteActionGuard: () => () => undefined, usesProviderApi: () => true, requestGitHubBatchCommitMessage: async () => 'm', resolveGuiTarget: async () => 4,
            stopCountRef: { current: 0 }, batchCancelledRef: { current: false }, cancelLevelRef: { current: 0 }, deleteGesturesRef: { current: [] },
            aeroVaultOverlaySession: null, humanLog: { logStart: () => 'log', updateEntry: vi.fn() }, notify: { error: vi.fn(), success: vi.fn() }, QueuedTargetChangedError: Error,
        });
        expect(invoke.mock.calls.map(([command]) => command).filter((command) => command.includes('delete'))).toEqual(sent);
    });
});

describe('the commit dialog of GitHub and GitLab', () => {
    const ENCRYPTED = `return ${part('            encrypted={', '}\n').slice('            encrypted={'.length)};`;
    const IN_FOLDER = part('  const inOpenCryptFolder = ', '\n\n');
    it.each([
        ['one file of the open encrypted folder', 'vault', ['/B/secret.txt'], true],
        ['one of them in it', 'vault', ['/plain/x', '/B/secret.txt'], true],
        ['a file outside it', 'vault', ['/plain/x'], false],
        ['no overlay open', null, ['/B/secret.txt'], false],
    ])('is told of %s', async (_, vault, remotes, encrypted) => {
        expect(await run(IN_FOLDER, ENCRYPTED, {
            isWithinCryptScope, rawActiveCryptOverlay: () => vault, activeBoundRemoteScope: '/B',
            gitHubCommitDialog: { files: remotes.map(remote => ({ local: '', remote })) },
        })).toBe(encrypted);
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
    const connect = async (block: string, opensOutside: boolean, closing: (phase: { current: number }) => Promise<void> = async () => {}) => {
        const { state, invoke: known } = backend();
        const phase = { current: 3 };
        const invoke = vi.fn(async (command: string, args?: { lockedScope?: string }) => {
            if (command === 'provider_arm_crypt_capability') await closing(phase);
            return known(command, args);
        });
        const goesOn = vi.fn();
        const dropUnguardedConnection = vi.fn(async () => {});
        const notify = { error: vi.fn() };
        const connectScope = new ConnectScope(() => { if (phase.current !== 3) throw new Error('CONNECT_CANCELLED'); });
        const hint = { kind: 'aerocrypt', anchor: '/B', opensOutside, loginFolder: null };
        const failed = await run(`${CLOSE}\n${block}`, `goesOn(); ${SETTLE}`, {
            goesOn, dropUnguardedConnection, notify, t: (key: string) => key, connectEpoch: 1, connectAbortEpochRef: { current: 1 }, invoke, knownCryptScope, overlayHint: hint, savedOverlayHint: hint, overlaySavedId: 'p', savedOverlaySavedId: 'p', overlayReloadedVaultRef: {}, overlaySuppressedRef: {}, setTimeout,
            connectPhase: 3, remoteConnectPhaseVersionRef: phase, connectScope,
        }).then(() => null, (error: unknown) => String(error));
        return { state, invoke, goesOn, dropUnguardedConnection, says: failed ?? notify.error.mock.calls.flat().join(' ') };
    };
    it.each(connects)('goes on once that folder is closed (%s)', async (_, block) => {
        let closed = () => {};
        const closing = vi.fn(() => new Promise<void>((resolve) => { closed = resolve; }));
        const over = vi.fn();
        const connecting = connect(block, true, closing).then(over);
        await vi.waitFor(() => expect(closing).toHaveBeenCalledOnce());
        await new Promise((done) => setTimeout(done, 5));
        expect(over).not.toHaveBeenCalled();
        closed();
        await connecting;
        expect(over.mock.calls[0][0].goesOn).toHaveBeenCalledOnce();
    });
    it.each(connects)('stops there when another connection took its place meanwhile (%s)', async (_, block) => {
        const { goesOn, dropUnguardedConnection } = await connect(block, true, async (phase) => { phase.current++; });
        expect(goesOn).not.toHaveBeenCalled();
        expect(dropUnguardedConnection).not.toHaveBeenCalled();
    });
    it.each(connects)('drops the connection and stops when that folder cannot be closed (%s)', async (_, block) => {
        const { state, goesOn, dropUnguardedConnection, says } = await connect(block, true, async () => { throw new Error('The connection is busy'); });
        expect(state.closed).toBeNull();
        expect(goesOn).not.toHaveBeenCalled();
        expect(dropUnguardedConnection).toHaveBeenCalledOnce();
        expect(says).toContain('The connection is busy');
    });
    it.each([true, false])('leaves no page on a dropped connection, whether or not the backend answers (%s)', async (answers) => {
        const notify = { error: vi.fn() };
        const page = { notify, t: (key: string) => key, useLatestCallback: <F,>(fn: F) => fn, setIsConnected: vi.fn(), boundedTeardown: vi.fn(async () => answers), leaveConnect: vi.fn(), remoteConnectPhaseVersionRef: { current: 3 } };
        const DROP = part('  const dropUnguardedConnection = ', '  /** Unwinds a cancelled connect');
        const drop = await run<(owns: () => boolean, why?: unknown) => Promise<void>>(DROP, 'return dropUnguardedConnection;', page);
        await drop(() => false);
        expect(page.boundedTeardown).not.toHaveBeenCalled();
        await drop(() => true, 'busy');
        expect(notify.error).toHaveBeenCalledExactlyOnceWith('connection.connectionFailed', 'busy');
        expect(page.setIsConnected).toHaveBeenCalledExactlyOnceWith(false);
        expect(page.boundedTeardown).toHaveBeenCalledOnce();
        expect(page.leaveConnect).toHaveBeenCalledExactlyOnceWith(3);
    });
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
        const dropUnguardedConnection = vi.fn(async () => {});
        const close = await run<(scope: string, isCurrent: () => boolean) => Promise<void>>(CLOSE, 'return closeOverlayFolder;', { invoke, knownCryptScope, dropUnguardedConnection });
        await close('/B', () => false);
        expect(state.closed).toBeNull();
        invoke.mockRejectedValue('CONNECTION_CHANGED');
        await close('/B', () => false);
        expect(dropUnguardedConnection).not.toHaveBeenCalled();
        await expect(close('/B', () => true)).rejects.toBe('CONNECTION_CHANGED');
        expect(dropUnguardedConnection).toHaveBeenCalledOnce();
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
