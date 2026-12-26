// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { transformWithOxc } from 'vite';
import { noteUnlock, unlockCount, unlocksSettled } from './unlockCount';
import { describe, expect, it, vi } from 'vitest';
import { isDeletionCancelled } from './localTrash';
import { splitForFileBatch } from './fileBatchRouting';
import { redactCredentialParams } from './transferErrorClassifier';
import { createUnifiedTransferPlan } from './unifiedTransferPlanner';
import { createLocalEndpoint } from './panelEndpoints';
import { asLocalFileEntry, localRowNameClashes, selectedLocalTrees } from './localSelection';
import APP from '../App.tsx?raw';
import CODE_BLOCK from '../components/DevTools/CodeBlockActions.tsx?raw';
import CODE_EDITOR from '../components/DevTools/CodeEditor.tsx?raw';
import DEVTOOLS from '../components/DevTools/DevToolsV2.tsx?raw';
import AI_CHAT from '../components/DevTools/AIChat.tsx?raw';
import MESSAGE_ROW from '../components/DevTools/ChatMessageRow.tsx?raw';
import MARKDOWN from '../components/DevTools/MarkdownRenderer.tsx?raw';
import PREVIEW from '../hooks/usePreview.ts?raw';
import DRAG from '../hooks/useDragAndDrop.ts?raw';
import { INBOX, LOCAL, REMOTE, SUB, fixture, local, remote } from '../components/appTransfers.testkit';
import { QueuedTargetChangedError } from './queuedTarget';
import { oauthLoginKey } from './oauthLogins';
import { noteSavedAccountStamp, savedAccountStamp } from './savedAccountStamps';
import { isTargetChangedRefusal } from './targetChanged';
import { connectionNumberOf, isSameConnection, savedProfileIdOf } from './liveConnection';
import { isFourSharedProvider, isOAuthProvider } from '../types';

/**
 * Requested 184: an action landed on the wrong target. "Apply" on a code block
 * wrote a remote file's path through the local filesystem (deep scan item 9),
 * and a queued upload started or retried after a tab switch went to the server
 * of the new tab (item 6).
 */

// A pin reads the code alone: a comment may name a call, say "await" or
// mention what a check looks for. Code run by a test keeps its comments.
// App's own list of the account-key options, read from its source.
// Interactive OAuth logins, as App's counter sees them; a test can add one.
const oauthLogins = new Map<string, number>();
const loginOn = (key: string) => oauthLogins.set(key, (oauthLogins.get(key) ?? 0) + 1);
const ACCOUNT_KEY_OPTIONS = new Function(`return ${APP.match(/const ACCOUNT_KEY_OPTIONS = (\[[^\]]*\])/)![1]};`)() as string[];

const codeOnly = (source: string) => source.split('\n').filter(line => !/^\s*(\/\/|\/\*|\*)/.test(line)).join('\n');
const APP_CODE = codeOnly(APP);

const between = (source: string, start: string, end: string) => {
    const a = source.indexOf(start);
    const b = source.indexOf(end, a + start.length);
    if (a < 0 || b < 0) throw new Error(`Missing block: ${start}`);
    return source.slice(a, b);
};

describe('Apply on a remote file', () => {
    it('goes into the editor buffer, never through the local filesystem', () => {
        const apply = between(codeOnly(CODE_BLOCK), 'const handleApplyToFile = useCallback(', '}, [code, language');
        const remote = between(apply, 'if (editorFilePath && editorFileIsRemote) {', '} else if (editorFilePath) {');
        expect(remote).toContain('applyToEditorBuffer({ path: editorFilePath, isRemote: true }, code)');
        expect(remote).not.toContain('writeTextFile');
        // Without the editor showing the file the action says so (CodeBlockActions.test.tsx).
        expect(remote).toContain("showUnreachable('apply')");
        const diff = between(codeOnly(CODE_BLOCK), 'const handleDiff = useCallback(', '}, [editorFilePath, editorFileIsRemote, showDiff, showUnreachable]);');
        const remoteDiff = between(diff, 'if (editorFileIsRemote) {', 'try {');
        expect(remoteDiff).toContain('readEditorBuffer({ path: editorFilePath, isRemote: true })');
        expect(remoteDiff).not.toContain('readTextFile');
    });

    it('knows the open file is remote, from DevTools down to the code block', () => {
        expect(DEVTOOLS).toContain('editorFileIsRemote={!!editorFile?.isRemote}');
        expect(AI_CHAT).toContain('editorFileIsRemote={editorFileIsRemote}');
        expect(MESSAGE_ROW).toContain('editorFileIsRemote={editorFileIsRemote}');
        expect(MESSAGE_ROW).toContain('prev.editorFileIsRemote === next.editorFileIsRemote');
        expect(MARKDOWN).toContain('editorFileIsRemote={editorFileIsRemote}');
        expect(MARKDOWN).toContain('prev.editorFileIsRemote === next.editorFileIsRemote');
        expect(CODE_EDITOR).toContain('window.addEventListener(EDITOR_APPLY_EVENT, handleApply);');
        expect(CODE_EDITOR).toContain('window.addEventListener(EDITOR_READ_EVENT, handleRead);');
        // An Apply is one undoable edit, so it never discards unsaved work.
        const apply = between(codeOnly(CODE_EDITOR), 'const handleApply = (e: Event) => {', 'detail.accept();');
        expect(apply).toContain("editor.executeEdits('aeroagent-apply'");
        expect(apply).toContain('editor.pushUndoStop();');
        expect(apply).not.toContain('setValue(');
    });
});

describe('a queued transfer', () => {
    it('is bound to its server on every Start and Retry the user queues', () => {
        const registrations = APP_CODE.split('registerTransferCallback(id, ').slice(1).map(rest => rest.slice(0, 120));
        // The restored-journal retry has its own profile ownership check.
        const restored = registrations.filter(r => r.startsWith('() => retryRestoredEntry('));
        const bound = registrations.filter(r => r.startsWith('boundToQueuedServer(queuedTarget, id, '));
        expect(restored).toHaveLength(1);
        expect(bound).toHaveLength(5);
        expect(registrations).toHaveLength(restored.length + bound.length);
    });

    // The listing and the overwrite questions before the registrations give
    // the user time to switch tabs: the target is taken before any of them.
    it.each(['const runFileBatch = useLatestCallback(', 'const uploadMultipleFiles = withBatchLatch(', 'const downloadMultipleFiles = withBatchLatch('])(
        'takes its target before the first await in %s',
        (head) => {
            const body = APP_CODE.slice(APP_CODE.indexOf(head));
            const snapshot = body.search(/const queuedTarget = (options\.queuedTarget \?\? )?snapshotQueuedTarget\(\);/);
            expect(snapshot).toBeGreaterThan(0);
            expect(snapshot).toBeLessThan(body.indexOf('await '));
        },
    );

    // A Retry runs App's own target check (the testkit runs the same
    // closures), with the real comparison of connections.
    const queued = { server: 'a.example', protocol: 'sftp' as const, port: 22, username: 'u', password: 'key-1', savedServerId: 'profile-1', options: { bucket: 'b1' } };
    // A vault id is the overlay's kind and owner: two vaults of one kind share it.
    type Overlay = { vaultId: string; kind: 'aerocrypt' | 'rclone-crypt'; remoteScope?: string } | null;
    const vault: Overlay = { vaultId: 'aerocrypt:owner', kind: 'aerocrypt', remoteScope: '/Vault' };
    it.each([
        ['runs on its server, account and overlay', {}, vault, 'run'],
        ['runs on the same vault unlocked again', {}, { ...vault! }, 'run'],
        ['fails on another host', { server: 'b.example' }, vault, 'transfer.queuedForAnotherServer'],
        ['fails on the same host with another port', { port: 2222 }, vault, 'transfer.queuedForAnotherServer'],
        ['fails on the same host with another bucket', { options: { bucket: 'b2' } }, vault, 'transfer.queuedForAnotherServer'],
        ['fails on the same fields with another API key (FileLu)', { password: 'key-2' }, vault, 'transfer.queuedForAnotherServer'],
        ['fails on the same fields with another profile (OAuth)', { savedServerId: 'profile-2' }, vault, 'transfer.queuedForAnotherServer'],
        ['fails when its overlay was locked', {}, null, 'transfer.queuedOverlayChanged'],
        ['fails under another vault of the same kind', {}, { ...vault!, remoteScope: '/Other' }, 'transfer.queuedOverlayChanged'],
    ] as const)('%s', async (_name, change, liveOverlay, outcome) => {
        const source = between(APP, '  const liveOverlay = useLatestCallback(', '\n  const queuedTargetGuard =');
        const run = vi.fn();
        const session = { id: 'A', connectionParams: { ...queued }, cryptOverlay: vault as Overlay };
        const ctx = {
            useLatestCallback: (fn: unknown) => fn, syncCancelPendingRef: { current: null }, syncRunnerPendingRef: { current: null }, stopCountRef: { current: 0 },
            unlockCount, unlocksSettled,
            isConnected: true,
            remoteConnectPhaseRef: { current: false }, backendTeardownsRef: { current: 0 }, backendUncertainRef: { current: false }, backendConfirmationsRef: { current: 0 },
            sessions: [session],
            activeSessionId: 'A', aeroVaultOverlaySession: null, aeroVaultSessionRef: { current: null },
            liveConnectionParams: session.connectionParams,
            isSameConnection,
            savedProfileIdOf,
            isOAuthProvider,
            isFourSharedProvider,
            connectionNumberOf,
            ACCOUNT_KEY_OPTIONS,
            oauthLoginCount: (key: string) => oauthLogins.get(key) ?? 0, oauthLoginKey, savedAccountStamp,
            transferQueue: { getItemNow: () => ({ status: 'pending' }), failTransfer: vi.fn() },
            t: (key: string) => key,
        };
        const { code } = await transformWithOxc(source, 'bound.ts');
        const fns = new Function(...Object.keys(ctx), `${code}; return { snapshotQueuedTarget, boundToQueuedServer };`)(...Object.values(ctx));
        const queuedFor = fns.snapshotQueuedTarget();
        // The switch: the same session object as App's state would hold after it.
        Object.assign(session.connectionParams, change);
        session.cryptOverlay = liveOverlay;
        await fns.boundToQueuedServer(queuedFor, 'item-1', run)();
        if (outcome === 'run') {
            expect(run).toHaveBeenCalledTimes(1);
            expect(ctx.transferQueue.failTransfer).not.toHaveBeenCalled();
        } else {
            expect(run).not.toHaveBeenCalled();
            expect(ctx.transferQueue.failTransfer).toHaveBeenCalledWith('item-1', outcome);
        }
    });

    // switchSession activates the new tab, then reconnects the backend: in
    // between, the live tab names the new server while the backend is still
    // on the old one. Nothing bound to the new tab runs until it has.
    it('fails while a tab switch or a connect is still reconnecting the backend', async () => {
        const source = between(APP, '  const liveOverlay = useLatestCallback(', '\n  const queuedTargetGuard =');
        const session = { id: 'A', connectionParams: { ...queued }, cryptOverlay: null };
        const ctx = {
            useLatestCallback: (fn: unknown) => fn, syncCancelPendingRef: { current: null }, syncRunnerPendingRef: { current: null }, stopCountRef: { current: 0 }, isConnected: true, remoteConnectPhaseRef: { current: false as false | 'switch' }, backendTeardownsRef: { current: 0 }, backendUncertainRef: { current: false }, backendConfirmationsRef: { current: 0 },
            sessions: [session], activeSessionId: 'A', aeroVaultOverlaySession: null, aeroVaultSessionRef: { current: null }, liveConnectionParams: session.connectionParams,
            isSameConnection, savedProfileIdOf, isOAuthProvider, isFourSharedProvider, connectionNumberOf, ACCOUNT_KEY_OPTIONS, oauthLoginCount: (key: string) => oauthLogins.get(key) ?? 0, oauthLoginKey, savedAccountStamp, transferQueue: { getItemNow: () => ({ status: 'pending' }), failTransfer: vi.fn() }, t: (key: string) => key,
        };
        const { code } = await transformWithOxc(source, 'bound.ts');
        const fns = new Function(...Object.keys(ctx), `${code}; return { snapshotQueuedTarget, queuedTargetProblem };`)(...Object.values(ctx));
        // The new tab's target, taken while the backend is still the old one's.
        ctx.remoteConnectPhaseRef.current = 'switch';
        const target = fns.snapshotQueuedTarget();
        expect(fns.queuedTargetProblem(target)).toBe('transfer.queuedForAnotherServer');
        ctx.remoteConnectPhaseRef.current = false;
        expect(fns.queuedTargetProblem(target)).toBeNull();
    });

    // App's own target closures over one session the test changes in place.
    const targetChecks = async (params: Record<string, unknown>, extra: Record<string, unknown> = {}) => {
        const source = between(APP, '  const liveOverlay = useLatestCallback(', '\n  const queuedTargetGuard =')
            + (extra.withAbort ? between(APP, '  const boundedTeardown = async (', '\n  const lockAndDropBackendConnection =')
                + between(APP, '  const abortSwitchAfterCancel = async (', '\n  // #401') : '');
        const session = { id: 'A', connectionParams: { ...params }, cryptOverlay: null };
        const ctx = {
            useLatestCallback: (fn: unknown) => fn, syncCancelPendingRef: { current: null }, syncRunnerPendingRef: { current: null }, stopCountRef: { current: 0 }, isConnected: true,
            remoteConnectPhaseRef: { current: false as false | 'switch' }, backendTeardownsRef: { current: 0 }, backendUncertainRef: { current: false }, backendConfirmationsRef: { current: 0 },
            sessions: [session], activeSessionId: 'A', aeroVaultOverlaySession: null, aeroVaultSessionRef: { current: null }, liveConnectionParams: session.connectionParams,
            isSameConnection, savedProfileIdOf, isOAuthProvider, isFourSharedProvider, connectionNumberOf, ACCOUNT_KEY_OPTIONS, oauthLoginCount: (key: string) => oauthLogins.get(key) ?? 0, oauthLoginKey, savedAccountStamp, transferQueue: { getItemNow: () => ({ status: 'pending' }), failTransfer: vi.fn() }, t: (key: string) => key,
            BACKEND_TEARDOWN_BOUND_MS: 30000, clearCryptOverlayState: vi.fn(),
            lockAndDropBackendConnection: (extra.lockAndDrop as (() => Promise<boolean>) | undefined) ?? vi.fn(() => new Promise<boolean>(() => {})),
        };
        const { code } = await transformWithOxc(source, 'targets.ts');
        const names = ['snapshotQueuedTarget', 'queuedTargetProblem', ...(extra.withAbort ? ['abortSwitchAfterCancel'] : [])];
        const fns = new Function(...Object.keys(ctx), `${code}; return { ${names.join(', ')} };`)(...Object.values(ctx));
        return { fns, ctx, session };
    };

    // A Quick Connect is queued under no profile, and a reconnect can link the
    // session to a saved one: the same fields and key are the same account.
    it.each([
        ['runs once the session is linked to a saved profile', { savedServerId: 'profile-9' }, null],
        ['fails on another key after the link (FileLu)', { savedServerId: 'profile-9', password: 'key-2' }, 'transfer.queuedForAnotherServer'],
        ['fails on another host after the link', { savedServerId: 'profile-9', server: 'b.example' }, 'transfer.queuedForAnotherServer'],
    ] as const)('a Quick Connect retry %s', async (_name, change, outcome) => {
        const { savedServerId: _unlinked, ...quick } = queued;
        const { fns, session } = await targetChecks(quick);
        const target = fns.snapshotQueuedTarget();
        expect(target.profileId).toBeNull();
        Object.assign(session.connectionParams, change);
        expect(fns.queuedTargetProblem(target)).toBe(outcome);
    });

    // An OAuth account is in a token the params do not carry: two accounts of
    // one provider share every field, and only the profile tells them apart.
    it('an OAuth Quick Connect queued under no profile refuses a profile linked later', async () => {
        const oauth = { server: '', protocol: 'googledrive', port: 443, username: '', password: '' };
        const { fns, session } = await targetChecks(oauth);
        const target = fns.snapshotQueuedTarget();
        expect(target.profileId).toBeNull();
        expect(fns.queuedTargetProblem(target)).toBeNull();
        Object.assign(session.connectionParams, { savedServerId: 'profile-other-account' });
        expect(fns.queuedTargetProblem(target)).toBe('transfer.queuedForAnotherServer');
    });

    // Two OAuth Quick Connects of one provider with no saved profile share
    // every field: only the connection a batch was queued on is its account.
    it('an unlinked OAuth target refuses another unlinked OAuth connection of the same provider', async () => {
        const oauth = { server: '', protocol: 'googledrive', port: 443, username: '', password: '' };
        const { fns } = await targetChecks(oauth);
        const target = fns.snapshotQueuedTarget();
        expect(fns.queuedTargetProblem(target)).toBeNull();
        // Another login with the same fields: a connection of its own.
        const anotherLogin = await targetChecks(oauth);
        expect(anotherLogin.fns.queuedTargetProblem(target)).toBe('transfer.queuedForAnotherServer');
        // A batch queued in another tab, now looked at from this one.
        expect(fns.queuedTargetProblem({ ...target, sessionId: 'B' })).toBe('transfer.queuedForAnotherServer');
        // The same connection, untouched: still its own.
        expect(fns.queuedTargetProblem(target)).toBeNull();
    });

    // Switching back to an OAuth tab whose token expired logs in again on the
    // same tab and the same params object, and the user can pick another
    // account there: an OAuth target taken before a login is refused.
    it.each([
        ['with a saved profile', { savedServerId: 'gdrive-1' }],
        ['without one', {}],
    ])('an OAuth target %s refuses a Retry after a login on the same tab', async (_name, linked) => {
        const oauth = { server: '', protocol: 'googledrive', port: 443, username: '', password: '', ...linked };
        const { fns } = await targetChecks(oauth);
        const target = fns.snapshotQueuedTarget();
        expect(fns.queuedTargetProblem(target)).toBeNull();
        // A login on another profile's token leaves this target alone.
        loginOn(oauthLoginKey('googledrive', 'gdrive-unrelated'));
        expect(fns.queuedTargetProblem(target)).toBeNull();
        loginOn(oauthLoginKey('googledrive', (linked as { savedServerId?: string }).savedServerId));
        expect(fns.queuedTargetProblem(target)).toBe('transfer.queuedForAnotherServer');
        // A target taken after the login is the account chosen there.
        expect(fns.queuedTargetProblem(fns.snapshotQueuedTarget())).toBeNull();
    });

    // CodeRabbit on #1526: a Quick Connect login names Zoho `zoho_workdrive`,
    // its connection `zohoworkdrive`; the two must be the same token owner.
    it('an unlinked Zoho target refuses a Retry after a login spelled the OAuth way', async () => {
        const zoho = { server: '', protocol: 'zohoworkdrive', port: 443, username: '', password: '' };
        const { fns } = await targetChecks(zoho);
        const target = fns.snapshotQueuedTarget();
        expect(fns.queuedTargetProblem(target)).toBeNull();
        loginOn(oauthLoginKey('zoho_workdrive', undefined));
        expect(fns.queuedTargetProblem(target)).toBe('transfer.queuedForAnotherServer');
    });

    it('a target whose account is in the params is not refused by an OAuth login elsewhere', async () => {
        const { fns } = await targetChecks(queued);
        const target = fns.snapshotQueuedTarget();
        loginOn(oauthLoginKey('googledrive', null));
        expect(fns.queuedTargetProblem(target)).toBeNull();
    });

    // A saved profile whose password stays in Rust holds none in the page, so
    // both sides of the password comparison are empty: the account stamp
    // `provider_connect` answered is what tells a re-login under a changed
    // saved password (another account) from the same one.
    it('a saved-credential target refuses a Retry after the profile logged in with another password', async () => {
        const saved = { ...queued, password: '', useSavedCredential: true };
        const { fns } = await targetChecks(saved);
        noteSavedAccountStamp({ use_saved_credential: true, profile_id: 'profile-1' }, { account_stamp: 'stamp-a' });
        const target = fns.snapshotQueuedTarget();
        expect(target.accountStamp).toBe('stamp-a');
        expect(fns.queuedTargetProblem(target)).toBeNull();
        // The saved password changed and the profile logged in again: same
        // profile id, another account.
        noteSavedAccountStamp({ use_saved_credential: true, profile_id: 'profile-1' }, { account_stamp: 'stamp-b' });
        expect(fns.queuedTargetProblem(target)).toBe('transfer.queuedForAnotherServer');
        // A target taken after that login is the account chosen there.
        expect(fns.queuedTargetProblem(fns.snapshotQueuedTarget())).toBeNull();
    });

    // A typed-password connection of a saved profile holds its password in
    // the page, so a saved login of that profile in between records a stamp
    // the typed connection never had: the transfer queued on the typed
    // login still runs on the same typed login after it.
    it('a typed-password target is not refused by a saved login of the same profile in between', async () => {
        const { fns } = await targetChecks(queued);
        const target = fns.snapshotQueuedTarget();
        expect(target.accountStamp).toBe('');
        expect(fns.queuedTargetProblem(target)).toBeNull();
        // Saved login of the same profile (same password A in the vault):
        // it records a stamp the typed connection does not carry.
        noteSavedAccountStamp({ use_saved_credential: true, profile_id: 'profile-1' }, { account_stamp: 'stamp-a' });
        expect(fns.queuedTargetProblem(target)).toBeNull();
        // Another saved login, another stamp: still not this target's account.
        noteSavedAccountStamp({ use_saved_credential: true, profile_id: 'profile-1' }, { account_stamp: 'stamp-b' });
        expect(fns.queuedTargetProblem(target)).toBeNull();
    });

    // Filen logs in with an API key the target comparison leaves out as a
    // credential: another key is another account.
    it.each(['filen_api_key', 'accessKey', 'apiKey', 'clientSecret', 'sasToken'])('refuses another %s, which picks the account', async (key) => {
        const params = { ...queued, options: { bucket: 'b1', [key]: 'key-a' } };
        const { fns, session } = await targetChecks(params);
        const target = fns.snapshotQueuedTarget();
        expect(fns.queuedTargetProblem(target)).toBeNull();
        session.connectionParams.options = { bucket: 'b1', [key]: 'key-b' };
        expect(fns.queuedTargetProblem(target)).toBe('transfer.queuedForAnotherServer');
    });

    // End to end: an actual Retry and an actual editor read, through App's own
    // check, while a tab switch is still reconnecting the backend.
    it('a Retry clicked while a switch reconnects the backend uploads nothing', async () => {
        const f = fixture({ folders: { [LOCAL]: [local('up.txt')] }, fail: (command, call) => (command === 'provider_upload_file' && call === 1 ? 'Connection reset' : undefined) });
        await f.drop([local('up.txt')], false, REMOTE, 'local');
        f.connectPhase.current = 'switch';
        await f.retryAllFailedItems();
        expect(f.invoke.mock.calls.filter(([command]) => command === 'provider_upload_file')).toHaveLength(1);
        expect(f.row('q0')).toMatchObject({ status: 'error', error: 'transfer.queuedForAnotherServer' });
        f.connectPhase.current = false;
        await f.retryAllFailedItems();
        expect(f.row('q0')).toMatchObject({ status: 'completed' });
    });

    it('a Retry clicked while a cancelled switch still tears the backend down uploads nothing', async () => {
        const f = fixture({ folders: { [LOCAL]: [local('up.txt')] }, fail: (command, call) => (command === 'provider_upload_file' && call === 1 ? 'Connection reset' : undefined) });
        await f.drop([local('up.txt')], false, REMOTE, 'local');
        // The switch's phase is over; its teardown is still running.
        f.teardowns.current = 1;
        await f.retryAllFailedItems();
        expect(f.invoke.mock.calls.filter(([command]) => command === 'provider_upload_file')).toHaveLength(1);
        expect(f.row('q0')).toMatchObject({ status: 'error', error: 'transfer.queuedForAnotherServer' });
        f.teardowns.current = 0;
        await f.retryAllFailedItems();
        expect(f.row('q0')).toMatchObject({ status: 'completed' });
    });

    it('an editor opened while a switch reconnects the backend reads nothing', async () => {
        const { fns, ctx } = await targetChecks(queued);
        const source = between(PREVIEW, '  const readForEditor = useLatestCallback(', '\n  });\n') + '\n  });';
        const invoke = vi.fn(async (command: string) => (command === 'provider_connection_generation' ? 7 : 'old server'));
        const remoteTarget = {
            snapshot: () => fns.snapshotQueuedTarget(),
            changedSince: (target: unknown) => fns.queuedTargetProblem(target) !== null,
            changedMessage: () => 'toast.openedOnAnotherServer',
        };
        const { code } = await transformWithOxc(source, 'read-for-editor.ts');
        const readForEditor = new Function('isTargetChangedRefusal', 'useLatestCallback', 'invoke', 'remoteTarget', `${code}; return readForEditor;`)(
            isTargetChangedRefusal, 
            (fn: unknown) => fn, invoke, remoteTarget);
        ctx.remoteConnectPhaseRef.current = 'switch';
        await expect(readForEditor('/srv/a.txt', true)).rejects.toThrow('toast.openedOnAnotherServer');
        expect(invoke).not.toHaveBeenCalledWith('preview_remote_file', expect.anything());
        ctx.remoteConnectPhaseRef.current = false;
        await expect(readForEditor('/srv/a.txt', true)).resolves.toMatchObject({ content: 'old server' });
    });

    it('still refuses a profile changed from the one a batch was queued under', async () => {
        const { fns, session } = await targetChecks(queued);
        const target = fns.snapshotQueuedTarget();
        Object.assign(session.connectionParams, { savedServerId: 'profile-2' });
        expect(fns.queuedTargetProblem(target)).toBe('transfer.queuedForAnotherServer');
    });

    // A teardown that hangs is abandoned after its bound: the backend is then
    // uncertain, so nothing runs on the live tab until a new connect or switch
    // replaces the connection, instead of until a restart.
    it('marks the backend uncertain when a cancelled switch\'s teardown hangs, until the next connect', async () => {
        vi.useFakeTimers();
        try {
            const { fns, ctx } = await targetChecks(queued, { withAbort: true });
            const target = fns.snapshotQueuedTarget();
            ctx.remoteConnectPhaseRef.current = 'switch';
            const aborting = fns.abortSwitchAfterCancel(() => true);
            expect(fns.queuedTargetProblem(target)).toBe('transfer.queuedForAnotherServer');
            await vi.advanceTimersByTimeAsync(30000);
            await aborting;
            expect(ctx.backendTeardownsRef.current).toBe(0);
            expect(ctx.backendUncertainRef.current).toBe(true);
            expect(fns.queuedTargetProblem(target)).toBe('transfer.queuedForAnotherServer');
            expect(ctx.clearCryptOverlayState).not.toHaveBeenCalled();
        } finally {
            vi.useRealTimers();
        }
        // A connect or switch that only starts does not clear it (one that fails
        // early, on a missing field or a refused host key, replaced nothing):
        // the points where a tab is confirmed connected do, and only they.
        expect(APP_CODE).not.toMatch(/remoteConnectPhaseRef\.current = '(connect|switch)';\n\s+confirmBackendConnection\(\);/);
        // The flag is cleared in one helper, which the confirmations call.
        expect(APP_CODE.match(/backendUncertainRef\.current = false;/g)).toHaveLength(1);
        expect(APP_CODE).toMatch(/const confirmBackendConnection = \(\) => \{\n\s+backendUncertainRef\.current = false;\n\s+backendConfirmationsRef\.current \+= 1;/);
        expect(APP_CODE.match(/confirmBackendConnection\(\);/g)).toHaveLength(7);
        for (const confirmed of [
            /confirmBackendConnection\(\);\n\s+const newSession: FtpSession = \{\n\s+id: `session_mtp_/,
            // createSession confirms only when no replacement ended since its
            // caller's own connect (`replacedAt`).
            /\} else \{\n\s+confirmBackendConnection\(\);\n\s+\}\n\s+const newSession: FtpSession = \{\n\s+id: `session_\$\{/,
            // The AeroCloud open (both arms) and a GitHub branch switch, right
            // after their connect, while no newer connect owns the workspace.
            /await runConnect\('provider_connect', providerParams\);\n(\s+\/\/[^\n]*\n)*\s+if \(!ownsPhase\(\)\) throw new Error\(AEROCLOUD_OPEN_SUPERSEDED\);\n\s+confirmBackendConnection\(\);\n\s+\} else \{/,
            /await runConnect\('connect_ftp', ftpParams\);\n\s+if \(!ownsPhase\(\)\) throw new Error\(AEROCLOUD_OPEN_SUPERSEDED\);\n\s+confirmBackendConnection\(\);/,
            /await runConnect\('provider_connect', providerParams\);\n(\s+\/\/[^\n]*\n)*\s+if \(phaseVersion === remoteConnectPhaseVersionRef\.current\) confirmBackendConnection\(\);\n\s+const response = await withRemoteListSpinner/,
            /s\.id === reusable\.id \? \{ \.\.\.s, status: 'connected' \} : s\)\);\n\s+confirmBackendConnection\(\);/,
            /s\.id === sessionId \? \{ \.\.\.s, status: 'connected' \} : s\)\);\n\s+confirmBackendConnection\(\);/,
        ]) expect(APP_CODE).toMatch(confirmed);
    });

    it('lets a teardown that timed out after a newer connection was confirmed leave it alone', async () => {
        vi.useFakeTimers();
        try {
            const { fns, ctx } = await targetChecks(queued, { withAbort: true });
            const target = fns.snapshotQueuedTarget();
            let owner = true;
            const aborting = fns.abortSwitchAfterCancel(() => owner);
            // A newer connect takes the backend over and connects a tab
            // before the bound ends.
            owner = false;
            ctx.backendConfirmationsRef.current += 1;
            await vi.advanceTimersByTimeAsync(30000);
            await aborting;
            expect(ctx.backendUncertainRef.current).toBe(false);
            expect(ctx.backendTeardownsRef.current).toBe(0);
            expect(fns.queuedTargetProblem(target)).toBeNull();
        } finally {
            vi.useRealTimers();
        }
    });

    // CodeRabbit on #1526: a newer connect took the backend over (so the old
    // teardown no longer owned it) and then stopped before connecting, on a
    // missing field or a refused host key. The old timeout left the backend
    // marked known, and a queued Retry ran on whatever it was.
    it('marks the backend uncertain when the newer connect that took over stopped before connecting', async () => {
        vi.useFakeTimers();
        try {
            const { fns, ctx } = await targetChecks(queued, { withAbort: true });
            const target = fns.snapshotQueuedTarget();
            let owner = true;
            const aborting = fns.abortSwitchAfterCancel(() => owner);
            // The newer connect takes over, then fails without confirming.
            owner = false;
            await vi.advanceTimersByTimeAsync(30000);
            await aborting;
            expect(ctx.backendUncertainRef.current).toBe(true);
            expect(ctx.backendTeardownsRef.current).toBe(0);
            expect(fns.queuedTargetProblem(target)).toBe('transfer.queuedForAnotherServer');
        } finally {
            vi.useRealTimers();
        }
    });

    // A cancelled switch ends its phase, then drops the half-open backend:
    // reads and retries stay blocked until that teardown is over.
    it('stays blocked while a cancelled switch is still tearing the backend down', async () => {
        let teardownDone!: (dropped: boolean) => void;
        const lockAndDrop = vi.fn(() => new Promise<boolean>(done => { teardownDone = done; }));
        const { fns, ctx } = await targetChecks(queued, { withAbort: true, lockAndDrop });
        const target = fns.snapshotQueuedTarget();
        ctx.remoteConnectPhaseRef.current = 'switch';
        const aborting = fns.abortSwitchAfterCancel(() => true);
        // The phase is over, the teardown is not.
        expect(ctx.remoteConnectPhaseRef.current).toBe(false);
        expect(fns.queuedTargetProblem(target)).toBe('transfer.queuedForAnotherServer');
        // End to end: the hook's own editor read, through App's own check,
        // reads nothing while the teardown is paused.
        const source = between(PREVIEW, '  const readForEditor = useLatestCallback(', '\n  });\n') + '\n  });';
        const invoke = vi.fn(async (command: string) => (command === 'provider_connection_generation' ? 7 : 'old server'));
        const remoteTarget = {
            snapshot: () => fns.snapshotQueuedTarget(),
            changedSince: (queuedFor: unknown) => fns.queuedTargetProblem(queuedFor) !== null,
            changedMessage: () => 'toast.openedOnAnotherServer',
        };
        const { code } = await transformWithOxc(source, 'read-for-editor.ts');
        const readForEditor = new Function('isTargetChangedRefusal', 'useLatestCallback', 'invoke', 'remoteTarget', `${code}; return readForEditor;`)(
            isTargetChangedRefusal, 
            (fn: unknown) => fn, invoke, remoteTarget);
        await expect(readForEditor('/srv/a.txt', true)).rejects.toThrow('toast.openedOnAnotherServer');
        expect(invoke).not.toHaveBeenCalledWith('preview_remote_file', expect.anything());
        teardownDone(true);
        await aborting;
        expect(fns.queuedTargetProblem(target)).toBeNull();
        expect(ctx.backendTeardownsRef.current).toBe(0);
        expect(ctx.backendUncertainRef.current).toBe(false);
        // A cancelled connect tears down through the same bounded, counted step.
        const connect = between(APP_CODE, '  const abortConnectAfterCancel = async (', 'clearCryptOverlayState();');
        expect(connect).toContain('if (!await boundedTeardown(owns) || !owns()) return;');
        expect(connect).not.toContain('lockAndDropBackendConnection(');
    });

    it.each([
        ['another port', { port: 2222 }],
        ['another bucket', { options: { bucket: 'other' } }],
        ['another API key', { password: 'key-2' }],
        ['another profile', { savedServerId: 'profile-2' }],
    ] as const)('fails its Retry without uploading after a switch to the same host with %s', async (_name, change) => {
        const f = fixture({ folders: { [LOCAL]: [local('up.txt')] }, fail: (command, call) => (command === 'provider_upload_file' && call === 1 ? 'Connection reset' : undefined) });
        await f.drop([local('up.txt')], false, REMOTE, 'local');
        expect(f.row('q0')).toMatchObject({ status: 'error' });
        f.switchServer(change);
        // Retry All Failed: the queue reopens the row, then runs its callback.
        await f.retryAllFailedItems();
        expect(f.invoke.mock.calls.filter(([command]) => command === 'provider_upload_file')).toHaveLength(1);
        expect(f.row('q0')).toMatchObject({ status: 'error', error: 'transfer.queuedForAnotherServer' });
    });

    it('runs its Retry when the server it was queued for is live', async () => {
        const f = fixture({ folders: { [LOCAL]: [local('up.txt')] }, fail: (command, call) => (command === 'provider_upload_file' && call === 1 ? 'Connection reset' : undefined) });
        await f.drop([local('up.txt')], false, REMOTE, 'local');
        // Retry All Failed: the queue reopens the row, then runs its callback.
        await f.retryAllFailedItems();
        expect(f.written()).toEqual([`${REMOTE}/up.txt`, `${REMOTE}/up.txt`]);
        expect(f.row('q0')).toMatchObject({ status: 'completed' });
    });

    it('refuses the actual Retry when its overwrite prompt switches the target', async () => {
        const f = fixture({ folders: { [LOCAL]: [local('up.txt')], [REMOTE]: [remote('up.txt')] },
            policy: 'ask', fail: (command, call) => command === 'provider_upload_file' && call === 1 ? 'Connection reset' : undefined });
        f.checkOverwrite.mockResolvedValue({ action: 'overwrite', destinationExists: true });
        await f.drop([local('up.txt')], false, REMOTE, 'local');
        expect(f.row('q0')).toMatchObject({ status: 'error' });
        f.checkOverwrite.mockImplementation(async () => {
            f.switchServer();
            return { action: 'overwrite', destinationExists: true };
        });
        await f.retryAllFailedItems();
        expect(f.invoke.mock.calls.filter(([command]) => command === 'provider_upload_file')).toHaveLength(1);
        expect(f.invoke.mock.calls.filter(([command]) => command === 'reconnect_ftp')).toHaveLength(0);
        expect(f.row('q0')).toMatchObject({ status: 'error', error: 'transfer.queuedForAnotherServer' });
    });
});

/**
 * The check at the start of a transfer is not enough: the overwrite question
 * stays open as long as the user wants, and a tab switch meanwhile made the
 * write that followed land on the other server. Every write checks the target
 * again, after the last await before it.
 */
describe('a switch to another server while the overwrite question is open', () => {
    const answerAfterSwitch = (f: ReturnType<typeof fixture>) => f.checkOverwrite.mockImplementation(async () => {
        f.switchServer();
        return { action: 'overwrite', destinationExists: true };
    });

    // The file being asked about fails with the reason, and the files after it
    // fail with it too, without a question of their own.
    const expectNothingWritten = (f: ReturnType<typeof fixture>, files: number) => {
        expect(f.checkOverwrite).toHaveBeenCalledTimes(1);
        expect(f.written()).toEqual([]);
        // One file runs on the single-file path, which has queued its row; a
        // batch stops before it queues any, as a failed preflight does.
        const errors = f.transferQueue.failTransfer.mock.calls.map(([, error]) => error);
        if (files === 1) expect(errors).toEqual(['transfer.queuedForAnotherServer']);
        else {
            expect(errors).toEqual([]);
            expect(f.notify.error.mock.calls.map(([, reason]) => reason)).toEqual(['transfer.queuedForAnotherServer']);
        }
    };

    describe.each([['one file', ['up.txt']], ['three files', ['up.txt', 'b.txt', 'c.txt']]] as const)('%s', (_label, names) => {
        it('uploads nothing to the server switched to', async () => {
            const f = fixture({ folders: { [LOCAL]: names.map(n => local(n)), [REMOTE]: names.map(n => remote(n)) }, policy: 'ask' });
            answerAfterSwitch(f);
            await f.drop(names.map(n => local(n)), false, REMOTE, 'local');
            expectNothingWritten(f, names.length);
        });

        it('downloads nothing from the server switched to', async () => {
            const f = fixture({ folders: { [REMOTE]: names.map(n => remote(n)), [SUB]: names.map(n => local(n, SUB)) }, policy: 'ask' });
            answerAfterSwitch(f);
            await f.drop(names.map(n => remote(n)), true, SUB);
            expectNothingWritten(f, names.length);
        });
    });

    it('commits nothing to a GitHub repository switched to, and asks nothing more', async () => {
        const names = ['up.txt', 'b.txt', 'c.txt'];
        const f = fixture({ folders: { [LOCAL]: names.map(n => local(n)), [REMOTE]: names.map(n => remote(n)) }, policy: 'ask', protocol: 'github' });
        answerAfterSwitch(f);
        await f.drop(names.map(n => local(n)), false, REMOTE, 'local');
        expect(f.checkOverwrite).toHaveBeenCalledTimes(1);
        expect(f.commits()).toEqual([]);
        expect(f.written()).toEqual([]);
        const errors = f.transferQueue.failTransfer.mock.calls.map(([, error]) => error);
        expect(errors).toHaveLength(names.length);
        expect(new Set(errors)).toEqual(new Set(['transfer.queuedForAnotherServer']));
    });

    it('passes the check to every write of the three batch functions', () => {
        for (const head of [
            'const runFileBatch = useLatestCallback(',
            'const uploadMultipleFiles = withBatchLatch(',
            'const downloadMultipleFiles = withBatchLatch(',
        ]) {
            // Up to the next closure declared at App's own level.
            const body = between(APP_CODE, head, '\n  const ');
            expect(body).toContain('queuedTargetGuard(queuedTarget);');
            const writes = body.split(/await (?:uploadFile|downloadFile)\(/).slice(1).map(call => call.slice(0, call.indexOf(';')));
            // M5: the guard they get checks the batch's Stop too, after the
            // target, right before each native dispatch. A row's Start or
            // Retry is the user's own gesture: its guard takes the Stop count
            // when it starts (dispatchGuardForGesture), after the same target.
            // The row's dispatch carries the epoch its native cancel reset was
            // made on (rearmNativeCancelForRow). An upload's answer to the
            // overwrite question (Resume or not) comes after both.
            for (const call of writes) expect(call).toMatch(/'throw', undefined, (?:onQueuedDispatch(?:, expectedGuiTarget(?:, resume|, overwriteResult\.action === 'resume')?)?|onRowDispatch, rowEpoch)\)$/);
            if (writes.length > 0) expect(body).toMatch(/const onQueuedDispatch = \(\) => \{\n\s+onQueuedTarget\(\);\n\s+if \(stopCountRef\.current !== stops\) throw/);
            for (const row of body.split('const onRowDispatch = ').slice(1)) {
                expect(row.slice(0, row.indexOf(';'))).toBe('dispatchGuardForGesture(onQueuedTarget, stopCountRef)');
            }
            // Each row callback clears a hard Stop's native cancel first.
            expect(body.split('const rowEpoch = await rearmNativeCancelForRow(onRowDispatch);').length).toBe(body.split('const onRowDispatch = ').length);
        }
        const batch = between(APP_CODE, 'const runFileBatch = useLatestCallback(', '\n  const uploadMultipleFiles =');
        expect(batch).toMatch(/onQueuedTarget\(\);\n\s+if \(isProvider\) \{\n\s+const outcome = await invoke/);
        expect(batch).toMatch(/onQueuedTarget\(\);\n\s+if \(isDownload\) \{\n\s+await invoke\('provider_download_file'/);
        // The private step checks the target too, and names what it leaves.
        expect(batch).toContain('if (queuedTargetProblem(queuedTarget)) {');
        // uploadFile and downloadFile run it inside their ownership check,
        // which every one of their writes calls first.
        for (const name of ['downloadFile', 'uploadFile']) {
            const fn = between(APP_CODE, `const ${name} = useLatestCallback(`, 'const ');
            expect(fn).toContain('onTarget?: () => void');
        }
        // Without one, they bind to the server live at the call.
        expect(APP_CODE.match(/const checkTarget = onTarget \?\? queuedTargetGuard\(snapshotQueuedTarget\(\)\);/g)).toHaveLength(2);
        expect(APP_CODE.match(/const assertOwnership = \(\) => \{\n\s+checkTarget\(\);/g)).toHaveLength(2);
    });
});

/**
 * Remote files cut or copied are their server's: the clipboard named no
 * server, so a cut on A pasted after a switch to B downloaded B's files at the
 * same paths and then deleted them from B, or moved them there.
 */
/**
 * CodeRabbit on #1561: a lone local file pasted into a remote folder went to
 * the folder the panel stood in at the upload (the latest `currentRemotePath`),
 * not to the folder the Paste named, which the panel can leave while the
 * target is prepared, or which is a folder row other than the panel's own.
 * A Cut then removed the local source after an upload into the wrong folder.
 */
/**
 * CodeRabbit on #1561: the transfer plan took a fresh target for each entry,
 * so after a switch during the first entry's overwrite question (which
 * refuses that entry, quietly in notify mode) the next entry took the new
 * server and wrote there. The plan now takes one target before it starts and
 * stops at the first entry that target refuses.
 */
/** A plan staged through App's own `stageUnifiedTransferPlan`, on the
 *  fixture's live connection: bound to the target and epoch live now. */
async function stagedPlan(f: ReturnType<typeof fixture>, staged: Record<string, unknown>) {
    const source = between(APP, '  const stageUnifiedTransferPlan = useLatestCallback(', '\n  // AeroSync dialog:');
    const { code } = await transformWithOxc(source, 'stage.ts');
    let pending: Record<string, unknown> | null = null;
    const context: Record<string, unknown> = {
        useLatestCallback: <T,>(fn: T) => fn, ...f.targetChecks,
        captureGuiTarget: async (check: () => void) => { check(); const epoch = await f.invoke('provider_gui_target_epoch'); check(); return epoch; },
        setPendingUnifiedTransferPlan: (value: Record<string, unknown>) => { pending = value; },
    };
    const stage = new Function(...Object.keys(context), `${code}; return stageUnifiedTransferPlan;`)(...Object.values(context)) as (staged: Record<string, unknown>) => void;
    stage(staged);
    return pending!;
}

// CodeRabbit on #1561, the local-local sibling of the sync roots (review
// 5913269115): a planned cross-panel copy or move read the panels' folders and
// selection at Execute, so with a panel moved since the files went into
// another folder than the plan showed.
describe('a planned local-local copy or move whose panels moved before Execute', () => {
    const runPlanned = async (mode: 'copy' | 'move', onListing: (stopCount: { current: number }) => void = () => undefined) => {
        const rowA = { name: 'a.txt', path: '/a/a.txt', is_dir: false, size: 1, modified: null } as never;
        const rowX = { name: 'x.txt', path: '/c/x.txt', is_dir: false, size: 1, modified: null } as never;
        // Staged with App's own planner and staging, on /a -> /b with a.txt.
        let pending: Record<string, unknown> | null = null;
        const stageSource = between(APP, '  const stageUnifiedTransferPlan = useLatestCallback(', '\n  // AeroSync dialog:')
            + '\n' + between(APP, '  const planLocalSelectionAcrossPanels = useCallback(', '\n  React.useEffect(() => {');
        const { code: stageCode } = await transformWithOxc(stageSource, 'stage-local.ts');
        const staging = {
            useLatestCallback: <T,>(fn: T) => fn, useCallback: <T,>(fn: T) => fn,
            withTransferGeneration: <T,>(fn: T) => fn,
            snapshotQueuedTarget: () => ({}), queuedTargetGuard: () => () => undefined, prepareGuiTarget: () => Promise.resolve({ epoch: 1 }),
            setPendingUnifiedTransferPlan: (value: Record<string, unknown>) => { pending = value; },
            activeLocalPanelId: 'local',
            localUnifiedPanel: { endpoint: createLocalEndpoint('local', '/a') }, local2UnifiedPanel: { endpoint: createLocalEndpoint('local2', '/b') },
            localFiles: [rowA], localFiles2: [], sortedLocalFiles: [rowA], sortedLocalFiles2: [],
            selectedLocalFiles: new Set(['a.txt']), selectedLocalFiles2: new Set(),
            selectedLocalTrees, localRowNameClashes, asLocalFileEntry, createUnifiedTransferPlan,
            notify: { error: vi.fn(), info: vi.fn(), success: vi.fn(), warning: vi.fn() }, t: (key: string) => key,
        };
        const plan = new Function(...Object.keys(staging), `${stageCode}; return planLocalSelectionAcrossPanels;`)(...Object.values(staging)) as (mode: string, panel: string) => void;
        plan(mode, 'local');
        expect(pending).not.toBeNull();

        // Both panels moved, to /c (x.txt selected) and /d; then Execute.
        const stopCountRef = { current: 0 };
        const invoke = vi.fn(async (command: string, args?: Record<string, unknown>) => {
            if (command === 'get_local_files') { onListing(stopCountRef); return args!.path === '/b' ? [] : [rowX]; }
            return undefined;
        });
        const runSource = between(APP, '  const transferLocalSelectionAcrossPanels = useCallback(', '\n  // Keep the F5/F6 forward ref')
            + '\n' + between(APP, '  const executeUnifiedTransferPlan = useLatestCallback(', '\n  // AeroFile Sync: unified opener');
        const { code: runCode } = await transformWithOxc(runSource, 'run-local.ts');
        const running = {
            useLatestCallback: <T,>(fn: T) => fn, useCallback: <T,>(fn: T) => fn,
            withTransferGeneration: <T,>(fn: T) => fn,
            stopCountRef, queuedTargetGuard: () => () => undefined, queuedTargetProblem: () => null,
            pendingUnifiedTransferPlan: pending, setUnifiedTransferExecuting: vi.fn(), setPendingUnifiedTransferPlan: vi.fn(),
            activeLocalPanelId: 'local', currentLocalPath: '/c', currentLocalPath2: '/d',
            // Where the panels are when the files have gone.
            currentLocalPathRef: { current: '/e' }, currentLocalPath2Ref: { current: '/f' },
            localFiles: [rowX], localFiles2: [], sortedLocalFiles: [rowX], sortedLocalFiles2: [],
            selectedLocalFiles: new Set(['x.txt']), selectedLocalFiles2: new Set(),
            selectedLocalTrees, localRowNameClashes, asLocalFileEntry, setConfirmDialog: vi.fn(),
            loadLocalFiles: vi.fn(), loadLocalFiles2: vi.fn(), invoke,
            notify: { error: vi.fn(), info: vi.fn(), success: vi.fn(), warning: vi.fn() }, t: (key: string) => key,
        };
        const execute = new Function(...Object.keys(running), `${runCode}; return executeUnifiedTransferPlan;`)(...Object.values(running)) as () => Promise<void>;
        await execute();
        return { invoke, reloads: [running.loadLocalFiles.mock.calls, running.loadLocalFiles2.mock.calls] };
    };

    it.each(['copy', 'move'] as const)('acts on the plan\'s folders and files (%s)', async mode => {
        const { invoke, reloads } = await runPlanned(mode);
        // A panel is not taken back to the folder it showed at the start.
        expect(reloads).toEqual([[['/e']], [['/f']]]);
        const writes = invoke.mock.calls.filter(([command]) => command === 'copy_local_file' || command === 'rename_local_file');
        expect(writes).toEqual([[mode === 'copy' ? 'copy_local_file' : 'rename_local_file', { from: '/a/a.txt', to: '/b/a.txt', overwrite: false }]]);
        // The overwrite check read the plan's target folder, not the panel's.
        expect(invoke.mock.calls.filter(([command]) => command === 'get_local_files').map(([, args]) => args!.path)).toEqual(['/b']);
    });

    // CodeRabbit CLI on this delta: a Stop while the plan lists its target
    // folder still let the files go after the listing.
    it.each(['copy', 'move'] as const)('starts no %s when Stop lands during the target listing', async mode => {
        const { invoke } = await runPlanned(mode, stopCount => { stopCount.current += 1; });
        expect(invoke.mock.calls.filter(([command]) => command === 'copy_local_file' || command === 'rename_local_file')).toEqual([]);
    });
});

describe('a transfer plan whose server changes after it was made', () => {
    // CodeRabbit 4579437713 and the CLI on the round: the plan took its target
    // and epoch when Execute ran, so a server switched to while its dialog was
    // open received every entry.
    it.each(['per-entry', 'batch'] as const)('sends no entry to the server switched to before Execute (%s)', async route => {
        const names = ['a.txt', 'b.txt'];
        const f = fixture({ folders: { [LOCAL]: names.map(n => local(n)), [REMOTE]: [] } });
        const pending = await stagedPlan(f, {
            sourceLocalPanelId: 'local',
            plan: { pairKind: 'local-remote', mode: 'copy', source: { kind: 'local', path: LOCAL }, destination: { kind: 'remote', path: REMOTE } },
            transferEntries: names.map(n => ({ path: `${LOCAL}/${n}`, name: n, is_dir: false, size: 1 })),
        });
        // The dialog is open; the user switches to another server, then Execute.
        f.switchServer();
        const source = between(APP, '  const executeUnifiedTransferPlan = useLatestCallback(', '\n  // AeroFile Sync: unified opener');
        const { code } = await transformWithOxc(source, 'plan.ts');
        const context: Record<string, unknown> = {
            useLatestCallback: <T,>(fn: T) => fn, stopCountRef: f.stopCountRef, batchCancelledRef: f.batchCancelledRef,
            ...f.targetChecks,
            pendingUnifiedTransferPlan: pending,
            setUnifiedTransferExecuting: vi.fn(), setPendingUnifiedTransferPlan: vi.fn(),
            splitForFileBatch: route === 'batch' ? splitForFileBatch : (items: unknown[]) => ({ batch: [], sequential: [...items] }),
            currentRemotePath: REMOTE, uploadFile: f.uploadFile, downloadFile: f.downloadFile,
            notify: f.notify, t: (key: string) => key, redactCredentialParams, loadRemoteFiles: f.loadRemoteFiles,
        };
        const execute = new Function(...Object.keys(context), `${code}; return executeUnifiedTransferPlan;`)(...Object.values(context)) as () => Promise<void>;
        await execute();
        expect(f.invoke.mock.calls.filter(([command]) => /upload/.test(command))).toEqual([]);
        expect(f.written()).toEqual([]);
        expect(f.notify.error).toHaveBeenCalled();
    });

    // A switch to another server and back passes the target check: the epoch
    // read when the plan was made is what the backend then refuses.
    it('sends its entries with the epoch read when it was made', async () => {
        const names = ['a.txt', 'b.txt'];
        const f = fixture({ folders: { [LOCAL]: names.map(n => local(n)), [REMOTE]: [] } });
        const pending = await stagedPlan(f, {
            sourceLocalPanelId: 'local',
            plan: { pairKind: 'local-remote', mode: 'copy', source: { kind: 'local', path: LOCAL }, destination: { kind: 'remote', path: REMOTE } },
            transferEntries: names.map(n => ({ path: `${LOCAL}/${n}`, name: n, is_dir: false, size: 1 })),
        });
        const answer = f.invoke.getMockImplementation()!;
        f.invoke.mockImplementation(async (command: string, args?: Record<string, any>) =>
            command === 'provider_gui_target_epoch' ? 8 : answer(command, args));
        const source = between(APP, '  const executeUnifiedTransferPlan = useLatestCallback(', '\n  // AeroFile Sync: unified opener');
        const { code } = await transformWithOxc(source, 'plan.ts');
        const context: Record<string, unknown> = {
            useLatestCallback: <T,>(fn: T) => fn, stopCountRef: f.stopCountRef, batchCancelledRef: f.batchCancelledRef,
            ...f.targetChecks,
            captureGuiTarget: async (check: () => void) => { check(); const epoch = await f.invoke('provider_gui_target_epoch'); check(); return epoch; },
            pendingUnifiedTransferPlan: pending,
            setUnifiedTransferExecuting: vi.fn(), setPendingUnifiedTransferPlan: vi.fn(),
            splitForFileBatch: (items: unknown[]) => ({ batch: [], sequential: [...items] }),
            currentRemotePath: REMOTE, uploadFile: f.uploadFile, downloadFile: f.downloadFile,
            notify: f.notify, t: (key: string) => key, redactCredentialParams, loadRemoteFiles: f.loadRemoteFiles,
        };
        const execute = new Function(...Object.keys(context), `${code}; return executeUnifiedTransferPlan;`)(...Object.values(context)) as () => Promise<void>;
        await execute();
        const uploads = f.invoke.mock.calls.filter(([command]) => command === 'provider_upload_file');
        expect(uploads).toHaveLength(2);
        for (const [, args] of uploads) expect(args!.expectedGuiTarget).toBe(7);
    });

    it('stages every plan through the binding', () => {
        const staged = APP_CODE.match(/stageUnifiedTransferPlan\(\{/g) ?? [];
        const direct = APP_CODE.match(/setPendingUnifiedTransferPlan\(\{/g) ?? [];
        expect(staged.length).toBe(3);
        expect(direct.length).toBe(1);
    });
});

describe('a local file uploaded into another folder of a vault overlay', () => {
    // CodeRabbit CLI on the round: the vault upload command took no folder and
    // wrote into the vault session's current one, whatever folder the upload
    // named (an upload that skips the overwrite listing, say).
    it('names its own folder to the vault upload', async () => {
        const f = fixture({ folders: { [LOCAL]: [local('up.txt')] }, vaultOverlay: true });
        // The panel stands in REMOTE; the upload names its Inbox folder.
        await f.uploadFile(`${LOCAL}/up.txt`, 'up.txt', false, 1, true, undefined, INBOX, 'throw');
        const adds = f.invoke.mock.calls.filter(([command]) => command === 'aerovault_overlay_add_file');
        expect(adds).toHaveLength(1);
        expect(adds[0][1]).toMatchObject({ remoteDir: INBOX, remotePlainName: 'up.txt' });
    });

    // CodeRabbit CLI on the combined range of #1561: a file staged in vault A
    // went to vault B, opened since on the same connection: the queued target
    // did not record the vault session, and the server and epoch are the same.
    it('a file staged in one vault sends nothing to another vault opened since', async () => {
        const f = fixture({ folders: { [LOCAL]: [local('up.txt')], [REMOTE]: [] }, vaultOverlay: true, autoStart: false });
        await f.drop([local('up.txt')], false, REMOTE, 'local');
        expect(f.row('q0')).toMatchObject({ status: 'staged' });
        f.switchVault();
        const [start] = [...f.retryCallbacksRef.current.values()];
        f.transferQueue.startStaged('q0');
        await start();
        expect(f.invoke.mock.calls.filter(([command]) => command === 'aerovault_overlay_add_file')).toEqual([]);
        expect(f.row('q0')).toMatchObject({ status: 'error', error: 'transfer.queuedOverlayChanged' });
    });

    // CodeRabbit CLI on the last delta of #1561: round 3 left the save checks
    // on the full target, so a provider file opened before a vault was opened
    // could no longer be saved.
    it('saves a remote file opened before a vault was opened, on the provider', async () => {
        const f = fixture({ folders: { [REMOTE]: [remote('a.txt')] } });
        const file = { name: 'a.txt', path: `${REMOTE}/a.txt`, isRemote: true, target: f.snapshotQueuedTarget() };
        f.switchVault('vault-opened-since');
        await f.saveDevToolsFile('edited', file as never);
        expect(f.invoke.mock.calls.filter(([command]) => command === 'save_remote_file')).toHaveLength(1);
        expect(f.notify.error).not.toHaveBeenCalled();
    });

    // CodeRabbit CLI on the last delta of #1561: a vault opened while a
    // plaintext upload waited for its target. The upload's continuation can
    // run before React commits the new session, so the check read the session
    // from state and let the upload through. It now reads App's ref, which
    // the set updates at once.
    it('refuses a plaintext upload when a vault opens before React commits it', async () => {
        const f = fixture({ folders: { [LOCAL]: [local('up.txt')], [REMOTE]: [] } });
        let release!: () => void;
        const held = new Promise<void>(resolve => { release = resolve; });
        const answer = f.invoke.getMockImplementation()!;
        f.invoke.mockImplementation(async (command: string, args?: Record<string, any>) => {
            if (command === 'provider_gui_target_epoch') await held;
            return answer(command, args);
        });
        // App's own setter and change handler, with React's commit left out:
        // the state setter records the value and renders nothing.
        const source = between(APP, '  const aeroVaultSessionRef = useRef', '\n  const ')
            + '\n' + between(APP, '  const setAeroVaultOverlaySession = useCallback(', '\n  const [showCryptomatorBrowser')
            + '\n' + between(APP, '  const handleAeroVaultOverlaySessionChange = useCallback(', '\n  const clearAeroVaultOverlaySession');
        const { code } = await transformWithOxc(source, 'vault-set.ts');
        const ctx = { useRef: () => f.aeroVaultSessionRef, useCallback: <T,>(fn: T) => fn, setAeroVaultOverlaySessionState: vi.fn(), activeSessionId: 'A', setSessions: vi.fn() };
        const change = new Function(...Object.keys(ctx), `${code}; return handleAeroVaultOverlaySessionChange;`)(...Object.values(ctx)) as (session: { sessionId: string } | null) => void;
        const dropping = f.drop([local('up.txt')], false, REMOTE, 'local');
        await new Promise(resolve => setTimeout(resolve, 0));
        change({ sessionId: 'vault-opened-meanwhile' });
        expect(ctx.setAeroVaultOverlaySessionState).toHaveBeenCalledWith({ sessionId: 'vault-opened-meanwhile' });
        release();
        await dropping;
        expect(f.invoke.mock.calls.filter(([command]) => /upload|aerovault_overlay_add_file/.test(command))).toEqual([]);
    });

    // CodeRabbit CLI on the integrated delta of #1561: the Paste routed each
    // file by the ref, but chose the batch by the session from state. A vault
    // opened before React committed it left the batch eligible, and two local
    // files went to the provider batch, outside the vault.
    it('a Paste of two files into a vault opened before React commits it writes both into that vault', async () => {
        const f = fixture({ folders: { [LOCAL]: [local('a.txt'), local('b.txt')], [REMOTE]: [] } });
        f.switchVault('vault-opened-meanwhile');
        f.clipboardCopy([
            { name: 'a.txt', path: `${LOCAL}/a.txt`, is_dir: false },
            { name: 'b.txt', path: `${LOCAL}/b.txt`, is_dir: false },
        ], false, LOCAL);
        await f.clipboardPaste(true, REMOTE);
        const sent = f.invoke.mock.calls.map(([command]) => command);
        expect(sent.filter(command => /^provider_upload|^upload_files_batch|^upload_file$/.test(command))).toEqual([]);
        const adds = f.invoke.mock.calls.filter(([command]) => command === 'aerovault_overlay_add_file');
        expect(adds.map(([, args]) => [args!.sessionId, args!.remotePlainName])).toEqual([
            ['vault-opened-meanwhile', 'a.txt'],
            ['vault-opened-meanwhile', 'b.txt'],
        ]);
    });

    // The editor reads and saves through the provider, never a vault session:
    // its target leaves the vault out, so a vault opened meanwhile refuses
    // no save of a provider file.
    it('the editor\'s remote target leaves the vault session out, in its read and both save checks', () => {
        expect(APP_CODE).toContain('const editorTargetProblem = (target: QueuedTarget) =>\n    queuedTargetProblem({ ...target, aeroVault: aeroVaultSessionRef.current?.sessionId ?? null });');
        expect(APP_CODE).toContain('changedSince: (target: QueuedTarget) => editorTargetProblem(target) !== null,');
        const save = between(APP_CODE, 'const saveDevToolsFile = useLatestCallback(', "await invoke('save_remote_file'");
        expect(save.match(/editorTargetProblem\(file\.target\)/g)).toHaveLength(2);
        expect(save).not.toContain('queuedTargetProblem(');
    });

    // A Paste reaches the vault upload in the folder its listing can read,
    // the session's current one, and names it; into another vault folder its
    // overwrite listing refuses it (overwriteDestination.ts), and nothing is
    // written, into the current folder least of all.
    it('a Paste names its folder to the vault upload, and one into another vault folder writes nothing', async () => {
        const here = fixture({ folders: { [LOCAL]: [local('up.txt')], [REMOTE]: [] }, vaultOverlay: true });
        here.clipboardCopy([{ name: 'up.txt', path: `${LOCAL}/up.txt`, is_dir: false }], false, LOCAL);
        await here.clipboardPaste(true, REMOTE);
        const adds = here.invoke.mock.calls.filter(([command]) => command === 'aerovault_overlay_add_file');
        expect(adds).toHaveLength(1);
        expect(adds[0][1]).toMatchObject({ remoteDir: REMOTE, remotePlainName: 'up.txt' });

        const other = fixture({ folders: { [LOCAL]: [local('up.txt')], [INBOX]: [] }, vaultOverlay: true });
        other.clipboardCopy([{ name: 'up.txt', path: `${LOCAL}/up.txt`, is_dir: false }], false, LOCAL);
        await other.clipboardPaste(true, INBOX);
        expect(other.invoke.mock.calls.filter(([command]) => command === 'aerovault_overlay_add_file')).toEqual([]);
        // uploadFile's catch already wrote the single failure line (the
        // listing refused before any write), so the paste catch toasts only:
        // a notify.error here would add a second Activity Log entry.
        expect(other.errorLogEntries()).toHaveLength(1);
        expect(other.notify.error).not.toHaveBeenCalled();
        expect(other.notify.errorToastOnly).toHaveBeenCalled();
    });
});

describe('a transfer plan whose server changes during its first entry', () => {
    it('writes no later entry to the server switched to', async () => {
        const names = ['a.txt', 'b.txt'];
        const f = fixture({
            folders: { [LOCAL]: names.map(n => local(n)), [REMOTE]: names.map(n => remote(n)) }, policy: 'ask',
        });
        f.checkOverwrite.mockImplementation(async () => {
            f.switchServer();
            return { action: 'overwrite', destinationExists: true };
        });
        const source = between(APP, '  const executeUnifiedTransferPlan = useLatestCallback(', '\n  // AeroFile Sync: unified opener');
        const { code } = await transformWithOxc(source, 'plan.ts');
        const context: Record<string, unknown> = {
            useLatestCallback: <T,>(fn: T) => fn, stopCountRef: f.stopCountRef, batchCancelledRef: f.batchCancelledRef,
            ...f.targetChecks,
            pendingUnifiedTransferPlan: await stagedPlan(f, {
                sourceLocalPanelId: 'local',
                plan: { pairKind: 'local-remote', mode: 'copy', source: { kind: 'local', path: LOCAL }, destination: { kind: 'remote', path: REMOTE } },
                transferEntries: names.map(n => ({ path: `${LOCAL}/${n}`, name: n, is_dir: false, size: 1 })),
            }),
            setUnifiedTransferExecuting: vi.fn(), setPendingUnifiedTransferPlan: vi.fn(),
            // The per-entry path, where each entry asks its own overwrite question.
            splitForFileBatch: (items: unknown[]) => ({ batch: [], sequential: [...items] }),
            currentRemotePath: REMOTE, uploadFile: f.uploadFile, downloadFile: f.downloadFile,
            notify: f.notify, t: (key: string) => key, redactCredentialParams, loadRemoteFiles: f.loadRemoteFiles,
        };
        const execute = new Function(...Object.keys(context), `${code}; return executeUnifiedTransferPlan;`)(...Object.values(context)) as () => Promise<void>;
        await execute();
        expect(f.checkOverwrite).toHaveBeenCalledTimes(1);
        expect(f.written()).toEqual([]);
    });

    // CodeRabbit 4579437713 on #1561 (its reply of 11-16): the backend can
    // refuse the plan's epoch while the panel still shows the plan's server
    // (a reconnect to the same server). 'notify' turned that refusal into a
    // false return, and the loop went on to the next entry. The refusal now
    // reaches the loop, which stops at that entry.
    it.each(['upload', 'download'] as const)('starts no later entry once the backend refuses the plan\'s epoch while the target still matches (%s)', async direction => {
        const names = ['a.txt', 'b.txt', 'c.txt'];
        const single = direction === 'upload' ? 'provider_upload_file' : 'provider_download_file';
        const f = fixture({
            // Only the source lists the files: none is skipped as already there.
            folders: direction === 'upload' ? { [LOCAL]: names.map(n => local(n)) } : { [REMOTE]: names.map(n => remote(n)) },
            fail: (command, call) => command === single && call === 1 ? 'CONNECTION_CHANGED: the connection changed since this transfer was started' : undefined,
        });
        const source = between(APP, '  const executeUnifiedTransferPlan = useLatestCallback(', '\n  // AeroFile Sync: unified opener');
        const { code } = await transformWithOxc(source, 'plan.ts');
        const plan = direction === 'upload'
            ? { pairKind: 'local-remote', mode: 'copy', source: { kind: 'local', path: LOCAL }, destination: { kind: 'remote', path: REMOTE } }
            : { pairKind: 'remote-local', mode: 'copy', source: { kind: 'remote', path: REMOTE }, destination: { kind: 'local', path: LOCAL, panelId: 'local' } };
        const from = direction === 'upload' ? LOCAL : REMOTE;
        const staged = await stagedPlan(f, {
            sourceLocalPanelId: 'local', plan,
            transferEntries: names.map(n => ({ path: `${from}/${n}`, name: n, is_dir: false, size: 1 })),
        });
        const context: Record<string, unknown> = {
            useLatestCallback: <T,>(fn: T) => fn, stopCountRef: f.stopCountRef, batchCancelledRef: f.batchCancelledRef,
            ...f.targetChecks,
            pendingUnifiedTransferPlan: staged,
            setUnifiedTransferExecuting: vi.fn(), setPendingUnifiedTransferPlan: vi.fn(),
            splitForFileBatch: (items: unknown[]) => ({ batch: [], sequential: [...items] }),
            currentRemotePath: REMOTE, uploadFile: f.uploadFile, downloadFile: f.downloadFile, remoteFiles: [],
            notify: f.notify, t: (key: string) => key, redactCredentialParams, loadRemoteFiles: f.loadRemoteFiles, loadLocalFiles: vi.fn(), loadLocalFiles2: vi.fn(),
        };
        const execute = new Function(...Object.keys(context), `${code}; return executeUnifiedTransferPlan;`)(...Object.values(context)) as () => Promise<void>;
        // The frontend target is the plan's own throughout: only the backend refuses.
        const queuedTargetProblem = f.targetChecks.queuedTargetProblem as (target: unknown) => string | null;
        expect(queuedTargetProblem(staged.queuedTarget)).toBeNull();
        await execute();
        expect(queuedTargetProblem(staged.queuedTarget)).toBeNull();
        expect(f.invoke.mock.calls.filter(([command]) => command === single)).toHaveLength(1);
        // The backend refused the first entry's epoch: uploadFile/downloadFile
        // already wrote that entry's single failure line before rethrowing, so
        // the plan's per-entry catch toasts only, never a second log line.
        expect(f.errorLogEntries()).toHaveLength(1);
        expect(f.notify.error).not.toHaveBeenCalled();
        expect(f.notify.errorToastOnly).toHaveBeenCalledTimes(1);
    });

    // CodeRabbit CLI on the round: the plan's uploads went to the folder the
    // panel stood in when they ran, which can differ from the plan's own
    // destination (the panel moved after the plan was made, or during its
    // epoch read). Both routes write into the plan's destination now.
    it.each(['per-entry', 'batch'] as const)('uploads into the plan\'s destination, wherever the panel is (%s)', async route => {
        const names = ['a.txt', 'b.txt'];
        const f = fixture({ folders: { [LOCAL]: names.map(n => local(n)) } });
        const source = between(APP, '  const executeUnifiedTransferPlan = useLatestCallback(', '\n  // AeroFile Sync: unified opener');
        const { code } = await transformWithOxc(source, 'plan.ts');
        const context: Record<string, unknown> = {
            useLatestCallback: <T,>(fn: T) => fn, stopCountRef: f.stopCountRef, batchCancelledRef: f.batchCancelledRef,
            ...f.targetChecks,
            pendingUnifiedTransferPlan: await stagedPlan(f, {
                sourceLocalPanelId: 'local',
                plan: { pairKind: 'local-remote', mode: 'copy', source: { kind: 'local', path: LOCAL }, destination: { kind: 'remote', path: INBOX } },
                transferEntries: names.map(n => ({ path: `${LOCAL}/${n}`, name: n, is_dir: false, size: 1 })),
            }),
            setUnifiedTransferExecuting: vi.fn(), setPendingUnifiedTransferPlan: vi.fn(),
            splitForFileBatch: route === 'batch' ? splitForFileBatch : (items: unknown[]) => ({ batch: [], sequential: [...items] }),
            // The panel stands in REMOTE; the plan was made for its Inbox.
            currentRemotePath: REMOTE, uploadFile: f.uploadFile, downloadFile: f.downloadFile,
            notify: f.notify, t: (key: string) => key, redactCredentialParams, loadRemoteFiles: f.loadRemoteFiles,
        };
        const execute = new Function(...Object.keys(context), `${code}; return executeUnifiedTransferPlan;`)(...Object.values(context)) as () => Promise<void>;
        await execute();
        expect(f.written().sort()).toEqual(names.map(n => `${INBOX}/${n}`));
    });

    // CodeRabbit CLI on the round: a Stop while the plan reads its epoch ended
    // only the per-entry loop; the batch path took a fresh Stop count.
    it('starts no transfer when Stop lands while the plan reads its epoch', async () => {
        const names = ['a.txt', 'b.txt'];
        const f = fixture({ folders: { [LOCAL]: names.map(n => local(n)) } });
        const source = between(APP, '  const executeUnifiedTransferPlan = useLatestCallback(', '\n  // AeroFile Sync: unified opener');
        const { code } = await transformWithOxc(source, 'plan.ts');
        const context: Record<string, unknown> = {
            useLatestCallback: <T,>(fn: T) => fn, stopCountRef: f.stopCountRef, batchCancelledRef: f.batchCancelledRef,
            ...f.targetChecks,
            // The epoch answers after the user pressed Stop.
            resolveGuiTarget: async (prepared: Promise<{ epoch: number } | { error: unknown }>, check: () => void) => {
                const captured = await prepared;
                f.stopCountRef.current += 1;
                f.batchCancelledRef.current = true;
                if ('error' in captured) throw captured.error;
                check();
                return captured.epoch;
            },
            pendingUnifiedTransferPlan: await stagedPlan(f, {
                sourceLocalPanelId: 'local',
                plan: { pairKind: 'local-remote', mode: 'copy', source: { kind: 'local', path: LOCAL }, destination: { kind: 'remote', path: REMOTE } },
                transferEntries: names.map(n => ({ path: `${LOCAL}/${n}`, name: n, is_dir: false, size: 1 })),
            }),
            setUnifiedTransferExecuting: vi.fn(), setPendingUnifiedTransferPlan: vi.fn(),
            // The batch path: two plain files go out as one batch.
            splitForFileBatch, currentRemotePath: REMOTE, uploadFile: f.uploadFile, downloadFile: f.downloadFile,
            notify: f.notify, t: (key: string) => key, redactCredentialParams, loadRemoteFiles: f.loadRemoteFiles,
        };
        const execute = new Function(...Object.keys(context), `${code}; return executeUnifiedTransferPlan;`)(...Object.values(context)) as () => Promise<void>;
        await execute();
        expect(f.invoke.mock.calls.filter(([command]) => /upload/.test(command))).toEqual([]);
        expect(f.written()).toEqual([]);
    });
});

describe('a local file pasted into a remote folder', () => {
    it.each(['copy', 'cut'] as const)('lands in the folder the Paste named (%s)', async operation => {
        const f = fixture({ folders: { [LOCAL]: [local('up.txt')] } });
        const files = [{ name: 'up.txt', path: `${LOCAL}/up.txt`, is_dir: false }];
        if (operation === 'cut') f.clipboardCut(files, false, LOCAL);
        else f.clipboardCopy(files, false, LOCAL);
        // The panel stands in REMOTE; the Paste names its Inbox folder.
        await f.clipboardPaste(true, INBOX);
        expect(f.written()).toEqual([`${INBOX}/up.txt`]);
        if (operation === 'cut') expect(f.fileClipboardRef.current).toBeNull();
    });

    // CodeRabbit 4579437716: the Paste began in the Inbox; the panel is in
    // another folder while the target preparation is still pending (App reads
    // the panel's folder when the upload runs, here REMOTE). The upload stays
    // in the captured folder, and a Cut removes its source only after the
    // upload landed.
    // Holds every epoch read until the release: the Paste's target
    // preparation (a local source's Cut prepares none; the Paste reads it).
    const deferredEpoch = (f: ReturnType<typeof fixture>) => {
        let release!: () => void;
        const held = new Promise<void>(resolve => { release = resolve; });
        const answer = f.invoke.getMockImplementation()!;
        f.invoke.mockImplementation(async (command: string, args?: Record<string, any>) => {
            if (command === 'provider_gui_target_epoch') await held;
            return answer(command, args);
        });
        return release;
    };
    // A macrotask: every microtask the Paste can run without the epoch has run.
    const settle = () => new Promise(resolve => setTimeout(resolve, 0));
    const sourceDeletes = (f: ReturnType<typeof fixture>) => f.invoke.mock.calls
        .map(([command, args], index) => ({ command, args, index })).filter(({ command }) => command === 'delete_local_file');
    const uploads = (f: ReturnType<typeof fixture>) => f.invoke.mock.calls
        .map(([command], index) => ({ command, index })).filter(({ command }) => command === 'provider_upload_file');

    it('with its preparation deferred, uploads into the captured folder and cleans up the Cut after it', async () => {
        const f = fixture({ folders: { [LOCAL]: [local('up.txt')] } });
        const release = deferredEpoch(f);
        f.clipboardCut([{ name: 'up.txt', path: `${LOCAL}/up.txt`, is_dir: false }], false, LOCAL);
        const paste = f.clipboardPaste(true, INBOX);
        await settle();
        expect(f.invoke.mock.calls.filter(([command]) => command === 'provider_gui_target_epoch')).toHaveLength(1);
        expect(uploads(f)).toEqual([]);
        expect(sourceDeletes(f)).toEqual([]);
        release();
        await paste;
        expect(f.written()).toEqual([`${INBOX}/up.txt`]);
        expect(uploads(f)).toHaveLength(1);
        expect(sourceDeletes(f)).toHaveLength(1);
        expect(sourceDeletes(f)[0].args).toMatchObject({ path: `${LOCAL}/up.txt` });
        expect(sourceDeletes(f)[0].index).toBeGreaterThan(uploads(f)[0].index);
        expect(f.fileClipboardRef.current).toBeNull();
    });

    it('with its preparation deferred, keeps the Cut\'s source when the upload fails', async () => {
        const f = fixture({ folders: { [LOCAL]: [local('up.txt')] }, fail: command => (command === 'provider_upload_file' ? 'permission denied' : undefined) });
        const release = deferredEpoch(f);
        f.clipboardCut([{ name: 'up.txt', path: `${LOCAL}/up.txt`, is_dir: false }], false, LOCAL);
        const paste = f.clipboardPaste(true, INBOX);
        await settle();
        expect(f.invoke.mock.calls.filter(([command]) => command === 'provider_gui_target_epoch')).toHaveLength(1);
        expect(uploads(f)).toEqual([]);
        expect(sourceDeletes(f)).toEqual([]);
        release();
        await paste;
        expect(f.written()).toEqual([`${INBOX}/up.txt`]);
        expect(sourceDeletes(f)).toEqual([]);
    });
});

describe('remote files cut on one server and pasted after a switch to another', () => {
    const names = ['a.txt', 'b.txt'];
    const cutOnA = (f: ReturnType<typeof fixture>) => f.clipboardCut(names.map(n => ({ name: n, path: `${REMOTE}/${n}`, is_dir: false })), true, REMOTE);
    const touched = (f: ReturnType<typeof fixture>) => f.invoke.mock.calls
        .filter(([command]) => /^provider_(download|delete|rename|server_copy)|^(delete|rename)_remote_file$/.test(command));

    it.each([
        ['into a local folder', false, SUB],
        ['into another folder of the server', true, INBOX],
    ] as const)('touches none of B\'s files %s, and keeps the clipboard', async (_label, targetIsRemote, targetDir) => {
        const f = fixture({ folders: { [REMOTE]: names.map(n => remote(n)) } });
        cutOnA(f);
        f.switchServer();
        await f.clipboardPaste(targetIsRemote, targetDir);
        expect(touched(f)).toEqual([]);
        expect(f.written()).toEqual([]);
        expect(f.fileClipboardRef.current).toMatchObject({ operation: 'cut', isRemote: true });
        expect(f.notify.error).toHaveBeenCalledWith('contextMenu.paste', 'transfer.pasteFromAnotherServer');
    });

    it('requires a fresh cut after the captured target was interrupted', async () => {
        const f = fixture({ folders: { [REMOTE]: names.map(n => remote(n)) } });
        cutOnA(f);
        f.switchServer();
        await f.clipboardPaste(false, SUB);
        f.switchServer({ server: 'a.example' });
        await f.clipboardPaste(false, SUB);
        expect(f.written()).toEqual([]);
        expect(f.fileClipboardRef.current).toMatchObject({ operation: 'cut', isRemote: true });
        cutOnA(f);
        await f.clipboardPaste(false, SUB);
        expect(f.written()).toEqual(names.map(n => `${SUB}/${n}`));
        expect(f.invoke.mock.calls.filter(([command]) => command === 'provider_delete_file').map(([, args]) => args!.path))
            .toEqual(names.map(n => `${REMOTE}/${n}`));
        expect(f.fileClipboardRef.current).toBeNull();
    });

    // Greptile on #1526: a switch that stops a move midway left the files it
    // had not moved on A, and cleared the clipboard, so Paste could not finish.
    it('keeps the files a switch stopped it from moving, and moves them once their server is back', async () => {
        const f = fixture({ folders: { [REMOTE]: names.map(n => remote(n)) } });
        cutOnA(f);
        const run = f.invoke.getMockImplementation()!;
        let renames = 0;
        f.invoke.mockImplementation(async (command: string, args?: Record<string, any>) => {
            if (command === 'provider_rename') {
                renames += 1;
                // The user switches tabs while the first move is under way.
                if (renames === 1) f.switchServer();
                return undefined;
            }
            return run(command, args);
        });
        await f.clipboardPaste(true, INBOX);
        expect(renames).toBe(1);
        expect(f.fileClipboardRef.current).toMatchObject({ operation: 'cut', isRemote: true, files: [{ name: 'b.txt' }] });
        f.switchServer({ server: 'a.example' });
        await f.clipboardPaste(true, INBOX);
        expect(renames).toBe(2);
        expect(f.fileClipboardRef.current).toBeNull();
    });

    it('deletes nothing on B when the switch comes while the paste asks about overwriting', async () => {
        const f = fixture({ folders: { [REMOTE]: names.map(n => remote(n)), [SUB]: names.map(n => local(n, SUB)) }, policy: 'ask' });
        cutOnA(f);
        f.checkOverwrite.mockImplementation(async () => {
            f.switchServer();
            return { action: 'overwrite', destinationExists: true };
        });
        await f.clipboardPaste(false, SUB);
        expect(touched(f)).toEqual([]);
        expect(f.notify.warning).toHaveBeenCalledWith('toast.cutPartial');
    });
});

/**
 * The editor keeps a remote file open across a tab switch, and its save sent
 * the content to the live server: the file at the same path on another server
 * received it. The file keeps the server it was read from.
 */
describe('the editor\'s save of a remote file', () => {
    const opened = (f: ReturnType<typeof fixture>, target = f.snapshotQueuedTarget()) =>
        ({ name: 'a.txt', path: `${REMOTE}/a.txt`, content: 'old', mimeType: 'text/plain', size: 3, isRemote: true, target });
    const saves = (f: ReturnType<typeof fixture>) => f.invoke.mock.calls.filter(([command]) => command === 'save_remote_file');

    it('refuses another server, and saves once its own is live again', async () => {
        const f = fixture();
        const file = opened(f);
        f.switchServer();
        // A refusal rejects, so the editor keeps the buffer marked modified.
        await expect(f.saveDevToolsFile('new', file)).rejects.toBeInstanceOf(QueuedTargetChangedError);
        expect(saves(f)).toEqual([]);
        expect(f.notify.error).toHaveBeenCalledWith('toast.saveFailed', 'toast.saveOnAnotherServer');
        f.switchServer({ server: 'a.example' });
        // The GUI target epoch answers a value of its own, so a save that sent
        // the generation in its place (or the other way round) is told apart.
        const answer = f.invoke.getMockImplementation()!;
        f.invoke.mockImplementation(async (command: string, args?: Record<string, any>) =>
            command === 'provider_gui_target_epoch' ? 9 : answer(command, args));
        await f.saveDevToolsFile('new', file);
        // Bound to the connection and GUI target read just before the write,
        // held by the backend through it (Greptile on #1526, CodeRabbit 4580538013).
        expect(saves(f)).toEqual([['save_remote_file', { path: `${REMOTE}/a.txt`, content: 'new', expectedGeneration: 7, expectedGuiTarget: 9 }]]);
    });

    // Bam on #1774: a Save clicked before a lock, still reading its target.
    it.each(['provider_connection_generation', 'provider_gui_target_epoch'])('does not save after an unlock during %s, and says why once', async waiting => {
        const f = fixture();
        const answer = f.invoke.getMockImplementation()!;
        let unlocked = false;
        f.invoke.mockImplementation(async (command: string, args?: Record<string, any>) => {
            if (command === waiting && !unlocked) { unlocked = true; noteUnlock(); }
            return answer(command, args);
        });
        await expect(f.saveDevToolsFile('new', opened(f))).rejects.toBeInstanceOf(QueuedTargetChangedError);
        expect(saves(f)).toEqual([]);
        expect(f.notify.error.mock.calls).toEqual([['toast.saveFailed', 'toast.remoteTargetChanged']]);
        // A Save clicked after the unlock is written.
        await f.saveDevToolsFile('new', opened(f));
        expect(saves(f)).toHaveLength(1);
    });

    it('rejects a save the backend refused or failed, saying why once', async () => {
        const changed = fixture({ fail: (command) => (command === 'save_remote_file' ? 'CONNECTION_CHANGED: the server changed while the file was open; nothing was done' : undefined) });
        await expect(changed.saveDevToolsFile('new', opened(changed))).rejects.toBeInstanceOf(QueuedTargetChangedError);
        expect(changed.notify.error).toHaveBeenCalledTimes(1);
        expect(changed.notify.error).toHaveBeenCalledWith('toast.saveFailed', 'toast.saveOnAnotherServer');
        const failed = fixture({ fail: (command) => (command === 'save_remote_file' ? 'Permission denied' : undefined) });
        await expect(failed.saveDevToolsFile('new', opened(failed))).rejects.toBe('Permission denied');
        expect(failed.notify.error).toHaveBeenCalledWith('toast.saveFailed', 'Permission denied');
    });

    it('refuses another account on the same server', async () => {
        const f = fixture();
        const file = opened(f);
        f.switchServer({ password: 'key-2' });
        await expect(f.saveDevToolsFile('new', file)).rejects.toBeInstanceOf(QueuedTargetChangedError);
        expect(saves(f)).toEqual([]);
    });

    it('refuses a remote file that does not say which server it came from', async () => {
        const f = fixture();
        await expect(f.saveDevToolsFile('new', { ...opened(f), target: undefined })).rejects.toBeInstanceOf(QueuedTargetChangedError);
        expect(saves(f)).toEqual([]);
    });

    it('saves a local file whichever server is live', async () => {
        const f = fixture();
        f.switchServer();
        await f.saveDevToolsFile('new', { ...opened(f), path: `${LOCAL}/a.txt`, isRemote: false, target: null });
        expect(f.invoke.mock.calls.filter(([command]) => command === 'save_local_file')).toHaveLength(1);
    });

    // The editor's read, bound to the connection it starts on (the hook's own
    // `readForEditor`, with the IPC mocked).
    const reader = async (read: (path: string) => string, generation: () => number, changed: () => boolean) => {
        const source = between(PREVIEW, '  const readForEditor = useLatestCallback(', '\n  });\n') + '\n  });';
        const invoke = vi.fn(async (command: string, args?: { path: string; expectedGeneration?: number }) => {
            if (command === 'provider_connection_generation') return generation();
            if (command === 'preview_remote_file') return read(args!.path);
            throw new Error(`Unexpected IPC: ${command}`);
        });
        const target = { params: { server: 'a.example' }, profileId: 'p1', overlay: null };
        const remoteTarget = { snapshot: () => target, changedSince: changed, changedMessage: () => 'toast.openedOnAnotherServer' };
        const { code } = await transformWithOxc(source, 'read-for-editor.ts');
        const readForEditor = new Function('isTargetChangedRefusal', 'useLatestCallback', 'invoke', 'remoteTarget', `${code}; return readForEditor;`)(
            isTargetChangedRefusal, 
            (fn: unknown) => fn, invoke, remoteTarget);
        return { readForEditor, invoke, target };
    };

    it('reads a remote file on the connection it was opened on, and keeps its server', async () => {
        const r = await reader(path => `content of ${path}`, () => 7, () => false);
        expect(await r.readForEditor('/srv/a.txt', true)).toEqual({ content: 'content of /srv/a.txt', target: r.target });
        expect(r.invoke).toHaveBeenCalledWith('preview_remote_file', { path: '/srv/a.txt', expectedGeneration: 7 });
    });

    it('refuses the content when the backend saw another connection', async () => {
        const r = await reader(() => { throw 'CONNECTION_CHANGED: the server changed while the file was opened; nothing was read'; }, () => 7, () => false);
        await expect(r.readForEditor('/srv/a.txt', true)).rejects.toThrow('toast.openedOnAnotherServer');
    });

    it('reads nothing when the editor opens while a switch is reconnecting the backend', async () => {
        const r = await reader(() => 'old server', () => 7, () => true);
        await expect(r.readForEditor('/srv/a.txt', true)).rejects.toThrow('toast.openedOnAnotherServer');
        expect(r.invoke).not.toHaveBeenCalledWith('preview_remote_file', expect.anything());
        expect(r.invoke).not.toHaveBeenCalledWith('provider_connection_generation');
    });

    it('reads nothing when a switch starts while the generation is taken', async () => {
        let asked = false;
        const r = await reader(() => 'old server', () => { asked = true; return 7; }, () => asked);
        await expect(r.readForEditor('/srv/a.txt', true)).rejects.toThrow('toast.openedOnAnotherServer');
        expect(r.invoke).not.toHaveBeenCalledWith('preview_remote_file', expect.anything());
    });

    it('refuses the content when the tab changed while it was read', async () => {
        let switched = false;
        const r = await reader(() => { switched = true; return 'other server'; }, () => 7, () => switched);
        await expect(r.readForEditor('/srv/a.txt', true)).rejects.toThrow('toast.openedOnAnotherServer');
    });

    it('opens both editor entry points through the bound read', () => {
        for (const opener of ['const openDevToolsPreview = useCallback(', 'const openDevToolsFromData = useCallback(']) {
            const body = between(codeOnly(PREVIEW), opener, '}, [notify]);');
            expect(body).toContain('await readForEditor(');
            expect(body).not.toContain("invoke<string>('preview_remote_file'");
            expect(body).toContain('        target,\n');
        }
        expect(APP).toContain('snapshot: () => snapshotQueuedTarget(),');
        expect(APP).toContain('onSaveFile={saveDevToolsFile}');
    });
});

/**
 * A direct remote action (a delete, a rename, a new folder, a move by drag)
 * acts on the server it was started on. Its dialog or confirmation stays open
 * as long as the user wants, and a tab switch, a reconnect or a cancelled
 * connect's teardown meanwhile moved the write to another server. Each action
 * takes its target when it starts and checks it right before every write.
 */
describe('a direct remote action', () => {
    // The GitHub and GitLab batch delete names its command through a variable.
    const WRITE = /invoke(<[^>]*>)?\('(provider_delete_file|provider_delete_dir|delete_remote_file|provider_rename|rename_remote_file|provider_mkdir|create_remote_folder|aerovault_overlay_delete_entries|aerovault_overlay_rename_entry|aerovault_overlay_create_directory)'|invoke\(deleteCommand,/;
    const body = (name: string) => {
        const start = APP_CODE.indexOf(`\n  const ${name} = `);
        expect(start, name).toBeGreaterThan(0);
        const rest = APP_CODE.slice(start + 1);
        const end = rest.slice(10).search(/\n {2}const [A-Za-z_]+ = |\n {2}\/\/ ===|\n {2}\/\*\*/);
        return rest.slice(0, end + 10);
    };

    it.each([
        ['deleteMultipleRemoteFiles', 'remoteActionGuard()'],
        // Or the target it was started for, when it runs again after the commit dialog.
        ['deleteRemoteFile', 'startedFor ?? remoteActionGuard()'],
        ['renameFile', 'remoteActionGuard()'],
        ['commitInlineRename', 'remoteActionGuard(inlineRename.target)'],
        ['handleBatchRename', 'remoteActionGuard(batchRenameDialog?.target)'],
        ['createFolder', 'remoteActionGuard()'],
        ['handleSyncNavCreateFolder', 'remoteActionGuard(syncNavDialog?.target)'],
    ])('%s checks the server it started on right before each remote write', (name, guard) => {
        const fn = body(name);
        const taken = fn.indexOf(`const onTarget = ${guard};`);
        expect(taken, `${name} takes its target`).toBeGreaterThan(0);
        expect(taken).toBeLessThan(fn.search(/await |setInputDialog\(|setConfirmDialog\(/));
        const lines = fn.split('\n');
        const writes = lines.map((line, i) => [line, i] as const).filter(([line]) => WRITE.test(line));
        expect(writes.length, `${name} writes`).toBeGreaterThan(0);
        for (const [line, i] of writes) expect(lines[i - 1].trim(), `${name}: ${line.trim()}`).toBe('onTarget();');
    });

    it('takes the target when the dialog it is answered from opens', () => {
        expect(between(APP_CODE, 'const startInlineRename =', 'const commitInlineRename =')).toContain('prepareGuiTarget(remoteActionGuard(target))');
        expect(APP_CODE).toContain('setBatchRenameDialog({ files: selectedFiles, isRemote: true, siblings, target, preparedTarget: prepareGuiTarget(remoteActionGuard(target)) });');
        expect(APP.match(/setSyncNavDialog\(\{ [^}]*isRemote: true[^}]*preparedTarget: prepareGuiTarget\(remoteActionGuard\(target\)\) \}\)/g)).toHaveLength(2);
    });

    it('moves a dropped remote file only on the server it was dropped on', () => {
        const move = between(codeOnly(DRAG), '        if (dropsIntoItself(targetPath, sourcePaths)) return;', "humanLog.logError('MOVE'");
        expect(move).toContain('const onTarget = remoteOwner?.check;');
        expect(move).toMatch(/onTarget\?\.\(\);\n\s+if \(useProviderCmd\) \{\n\s+await invoke\('provider_rename'/);
        expect(move).toContain('const expectedGuiTarget = remoteOwner?.epoch;');
        expect(DRAG).toContain('remoteOwner = await resolveRemoteDragTarget(dragData)');
        expect(APP).toContain('remoteActionGuard: () => remoteActionGuard(),');
    });

    it('refuses once the server changed, a switch reconnects or a teardown runs', async () => {
        const source = between(APP, '  const liveOverlay = useLatestCallback(', '\n  const failQueuedRestIfRetargeted =');
        const session = { id: 'A', connectionParams: { server: 'a.example', protocol: 'sftp', username: 'u', password: 'k' }, cryptOverlay: null };
        const ctx = {
            useLatestCallback: (fn: unknown) => fn, syncCancelPendingRef: { current: null }, syncRunnerPendingRef: { current: null }, stopCountRef: { current: 0 }, isConnected: true,
            remoteConnectPhaseRef: { current: false as false | 'switch' }, backendTeardownsRef: { current: 0 }, backendUncertainRef: { current: false }, backendConfirmationsRef: { current: 0 },
            sessions: [session], activeSessionId: 'A', aeroVaultOverlaySession: null, aeroVaultSessionRef: { current: null }, liveConnectionParams: session.connectionParams,
            isSameConnection, savedProfileIdOf, isOAuthProvider, isFourSharedProvider, connectionNumberOf, ACCOUNT_KEY_OPTIONS, oauthLoginCount: (key: string) => oauthLogins.get(key) ?? 0, oauthLoginKey, savedAccountStamp, transferQueue: { getItemNow: () => ({ status: 'pending' }), failTransfer: vi.fn() }, t: (key: string) => key,
            QueuedTargetChangedError: class extends Error {},
        };
        const { code } = await transformWithOxc(source, 'action-guard.ts');
        const { remoteActionGuard } = new Function(...Object.keys(ctx), `${code}; return { remoteActionGuard };`)(...Object.values(ctx));
        const onTarget = remoteActionGuard();
        expect(() => onTarget()).not.toThrow();
        for (const [ref, value] of [[ctx.remoteConnectPhaseRef, 'switch'], [ctx.backendTeardownsRef, 1], [ctx.backendUncertainRef, true]] as const) {
            const previous = ref.current;
            (ref as { current: unknown }).current = value;
            expect(() => onTarget()).toThrow('toast.remoteTargetChanged');
            (ref as { current: unknown }).current = previous;
        }
        session.connectionParams.server = 'b.example';
        expect(() => onTarget()).toThrow('toast.remoteTargetChanged');
    });
});

/**
 * Greptile on #1526: OpenDrive and 4shared make a new upload public unless
 * told otherwise, and the batch sets the landed files private on the server
 * it was queued for. After a tab switch that step is not run on the other
 * server, and it used to be dropped in silence: the files left as the
 * provider made them are now named.
 */
describe('the private step after a batch upload', () => {
    it.each(['opendrive', 'fourshared'] as const)('names the %s files it could not set private after a switch', async (protocol) => {
        const f = fixture({ protocol, folders: { [LOCAL]: [local('one.txt'), local('two.txt')] } });
        const run = f.invoke.getMockImplementation()!;
        f.invoke.mockImplementation(async (command: string, args?: Record<string, any>) => {
            const answer = await run(command, args);
            // The files land, then the user switches tabs before the private step.
            if (command === 'provider_upload_files_batch') f.switchServer();
            return answer;
        });
        const items = ['one.txt', 'two.txt'].map(name => ({ name, sourcePath: `${LOCAL}/${name}`, size: 1, modified: null }));
        const runFileBatch = f.targetChecks.runFileBatch as (direction: string, entries: typeof items, dir: string) => Promise<unknown>;
        await runFileBatch('upload', items, REMOTE);
        expect(f.invoke.mock.calls.filter(([command]) => /set_path_privacy$/.test(command))).toEqual([]);
        expect(f.notify.error).toHaveBeenCalledWith('activity.set_private_error', 'one.txt, two.txt');
    });
});

/**
 * CodeRabbit on #1526: a GitHub or GitLab delete without a commit message
 * opens the commit dialog, and its Commit runs the delete again. That second
 * run took a fresh target, the server live after the dialog, so a switch
 * while the dialog was open deleted the file at the same path there. It keeps
 * the target the delete was started for. App's own `deleteRemoteFile` runs
 * here, with the IPC and the dialogs mocked.
 */
describe('a delete that asks for a commit message', () => {
    const run = async () => {
        const source = between(APP, '  const captureGuiTarget =', '\n  const getOverwriteDestination =')
            + between(APP, '  const deleteRemoteFile = (', '\n  const renameFile = (');
        const { code } = await transformWithOxc(source, 'delete.ts');
        const live = { server: 'a.example' };
        // The guard of a direct action: bound to the server live when it is taken.
        const remoteActionGuard = () => {
            const at = live.server;
            return () => { if (live.server !== at) throw new QueuedTargetChangedError('toast.remoteTargetChanged'); };
        };
        const invoke = vi.fn(async (command: string) => command === 'provider_gui_target_epoch' ? 7 : undefined);
        const dialog: { onCommit?: (message: string) => void } = {};
        const notify = { success: vi.fn(), error: vi.fn() };
        const context: Record<string, unknown> = {
            unlockCount, unlocksSettled, remoteActionGuard, invoke, notify, t: (key: string) => key,
            liveConnectionParams: { protocol: 'github' },
            gitHubRepoInfo: { branch: 'main', writeModeKind: 'direct', workingBranch: null },
            setGitHubCommitDialog: (value: { onCommit: (message: string) => void } | null) => { if (value) dialog.onCommit = value.onCommit; },
            humanLog: { logStart: () => 'log', logSuccess: vi.fn(), logError: vi.fn() },
            usesProviderApi: () => true, aeroVaultOverlaySession: null, aeroVaultSessionRef: { current: null }, confirmBeforeDelete: false,
            setConfirmDialog: vi.fn(), loadRemoteFiles: vi.fn(async () => undefined),
            deleteGesturesRef: { current: [] }, isDeletionCancelled,
        };
        const deleteRemoteFile = new Function(...Object.keys(context), `${code}; return deleteRemoteFile;`)(...Object.values(context));
        return { deleteRemoteFile, live, invoke, dialog, notify };
    };
    const flush = () => new Promise(resolve => setTimeout(resolve, 0));

    it('deletes nothing on the server switched to while the dialog was open', async () => {
        const r = await run();
        r.deleteRemoteFile('/repo/a.txt', false);
        expect(r.dialog.onCommit).toBeDefined();
        r.live.server = 'b.example';
        r.dialog.onCommit!('sentinel message');
        await flush();
        expect(r.invoke.mock.calls.filter(([name]) => name === 'provider_delete_file')).toHaveLength(0);
        expect(r.notify.error).toHaveBeenCalled();
    });

    it('deletes on the server it was started for when no switch came', async () => {
        const r = await run();
        r.deleteRemoteFile('/repo/a.txt', false);
        r.dialog.onCommit!('sentinel message');
        await flush();
        expect(r.invoke).toHaveBeenCalledWith('provider_delete_file', { path: '/repo/a.txt', commitMessage: 'sentinel message', expectedGuiTarget: 7, operationId: expect.any(String) });
    });
});

/**
 * E3: each local copy or delete is a native command with a cancel state of
 * its own, so a Stop raised during the first one does not reach the next:
 * the paste itself starts no further item once a Stop came.
 */
describe('a Stop during a paste ends the paste, not only the command in flight', () => {
    const names = ['a.txt', 'b.txt', 'c.txt'];
    const stopOnFirst = (f: ReturnType<typeof fixture>, command: string, answer: () => unknown) => {
        const original = f.invoke.getMockImplementation()!;
        f.invoke.mockImplementation((async (cmd: string, args?: Record<string, any>) => {
            if (cmd !== command) return original(cmd, args);
            if (f.invoke.mock.calls.filter(([c]) => c === command).length === 1) {
                f.stopCountRef.current += 1;
                return answer();
            }
            return undefined;
        }) as typeof original);
    };
    const sent = (f: ReturnType<typeof fixture>, command: string) => f.invoke.mock.calls.filter(([c]) => c === command);

    // #1633: each server copy carries its own transfer id (its progress card
    // and Stop flag), and a Stop that ends it is reported as a stop, with the
    // backend's count of what was copied, not as a failed copy.
    it('gives each server copy its own id and reports a stopped one as stopped', async () => {
        const f = fixture({ folders: { [REMOTE]: names.map(n => remote(n)) } });
        stopOnFirst(f, 'provider_server_copy', () => { throw new Error('Copy of a.txt stopped after 2 of 5 objects'); });
        f.clipboardCopy(names.map(n => ({ name: n, path: `${REMOTE}/${n}`, is_dir: false })), true, REMOTE);
        await f.clipboardPaste(true, INBOX);
        const copies = sent(f, 'provider_server_copy');
        expect(copies).toHaveLength(1);
        expect(copies[0][1]!.transferId).toMatch(/^server-copy-[0-9a-f-]{36}$/);
        expect(f.notify.warningToastOnly).toHaveBeenCalledWith('toast.copyStopped', expect.stringContaining('stopped after 2 of 5 objects'));
        expect(f.notify.errorToastOnly).not.toHaveBeenCalledWith('toast.copyFailed', expect.anything());
        expect(f.notify.infoToastOnly).not.toHaveBeenCalledWith('toast.copyCompleted', expect.anything());
    });

    // Quick F7: a Stop pressed while a copy fails for its own reason leaves
    // that failure a failure: the error decides, not the Stop.
    it('reports a copy that failed for its own reason as failed, even after a Stop', async () => {
        const f = fixture({ folders: { [REMOTE]: names.map(n => remote(n)) } });
        stopOnFirst(f, 'provider_server_copy', () => { throw new Error('Failed to copy: permission denied'); });
        f.clipboardCopy(names.map(n => ({ name: n, path: `${REMOTE}/${n}`, is_dir: false })), true, REMOTE);
        await f.clipboardPaste(true, INBOX);
        expect(f.notify.errorToastOnly).toHaveBeenCalledWith('toast.copyFailed', expect.stringContaining('permission denied'));
        expect(f.notify.warningToastOnly).not.toHaveBeenCalledWith('toast.copyStopped', expect.anything());
    });

    // Review of #1752: a provider's error can carry its signed URL.
    it.each([
        ['copyFailed', 'error', 'Failed to copy: error sending request for url'],
        ['copyStopped', 'warning', 'Copy of a.txt stopped after 1 of 2 objects'],
    ] as const)('shows no signature in the %s toast of a server copy', async (title, level, text) => {
        const f = fixture({ folders: { [REMOTE]: names.map(n => remote(n)) } });
        stopOnFirst(f, 'provider_server_copy', () => { throw new Error(`${text} (https://a.blob.test/c/b.txt?sv=1&sig=c2VjcmV0U2ln)`); });
        f.clipboardCopy(names.map(n => ({ name: n, path: `${REMOTE}/${n}`, is_dir: false })), true, REMOTE);
        await f.clipboardPaste(true, INBOX);
        expect(f.notify[`${level}ToastOnly` as const]).toHaveBeenCalledWith(`toast.${title}`, expect.stringContaining(text));
        expect(f.notify[`${level}ToastOnly` as const]).not.toHaveBeenCalledWith(`toast.${title}`, expect.stringContaining('c2VjcmV0U2ln'));
        const logged = f.activityLogEntries.map(entry => entry.message).join('\n');
        expect(logged).toContain(`toast.${title}`);
        expect(logged).not.toContain('c2VjcmV0U2ln');
    });

    it('gives every server copy of a paste a distinct id', async () => {
        const f = fixture({ folders: { [REMOTE]: names.map(n => remote(n)) } });
        f.clipboardCopy(names.map(n => ({ name: n, path: `${REMOTE}/${n}`, is_dir: false })), true, REMOTE);
        await f.clipboardPaste(true, INBOX);
        const ids = sent(f, 'provider_server_copy').map(([, args]) => args!.transferId);
        expect(ids).toHaveLength(names.length);
        expect(new Set(ids).size).toBe(names.length);
    });

    it('copies no further local file after a Stop (K4)', async () => {
        const f = fixture({ folders: { [LOCAL]: names.map(n => local(n)), [SUB]: [] } });
        // The Stop comes while the first copy runs; that copy completes.
        stopOnFirst(f, 'copy_local_file', () => undefined);
        f.clipboardCopy(names.map(n => ({ name: n, path: `${LOCAL}/${n}`, is_dir: false })), false, LOCAL);
        await f.clipboardPaste(false, SUB);
        expect(sent(f, 'copy_local_file')).toHaveLength(1);
    });

    it('lets a new paste run after an earlier gesture was stopped (K3)', async () => {
        const f = fixture({ folders: { [LOCAL]: [local('a.txt')], [REMOTE]: [] } });
        // An earlier gesture's Stop, which no batch has reset since.
        f.stopCountRef.current += 1;
        f.batchCancelledRef.current = true;
        f.clipboardCut([{ name: 'a.txt', path: `${LOCAL}/a.txt`, is_dir: false }], false, LOCAL);
        await f.clipboardPaste(true, REMOTE);
        expect(f.invoke.mock.calls.filter(([c]) => /upload/.test(c)).length).toBeGreaterThan(0);
        expect(sent(f, 'delete_local_file')).toHaveLength(1);
    });

    it('deletes no further source of a cut after a Stop, even one answered as a cancelled delete', async () => {
        const f = fixture({ folders: { [LOCAL]: names.map(n => local(n)), [REMOTE]: [] } });
        stopOnFirst(f, 'delete_local_file', () => 'Deletion cancelled: 0 of 1 files deleted');
        f.clipboardCut(names.map(n => ({ name: n, path: `${LOCAL}/${n}`, is_dir: false })), false, LOCAL);
        await f.clipboardPaste(true, REMOTE);
        expect(sent(f, 'delete_local_file')).toHaveLength(1);
        // H4: the cut keeps on the clipboard every source it did not finish
        // moving, the one whose delete was cancelled included.
        expect(f.fileClipboardRef.current).toMatchObject({ operation: 'cut', files: names.map(n => ({ name: n })) });
    });

    it('the toast Cancel during the cleanup of a cut stops its delete and no other source goes (L2)', async () => {
        for (const sourceIsRemote of [false, true]) {
            const f = fixture({ folders: sourceIsRemote
                ? { [REMOTE]: names.map(n => remote(n)), [SUB]: [] }
                : { [LOCAL]: names.map(n => local(n)), [REMOTE]: [] } });
            const command = sourceIsRemote ? 'provider_delete_file' : 'delete_local_file';
            const cancelled: Array<string | null> = [];
            const original = f.invoke.getMockImplementation()!;
            f.invoke.mockImplementation((async (cmd: string, args?: Record<string, any>) => {
                if (cmd !== command) return original(cmd, args);
                // The toast's Cancel while the first source delete runs: what
                // `ScanningToast.onCancel` does, then the native answer.
                f.stopCountRef.current += 1;
                cancelled.push(f.deleteGesturesRef.current[f.deleteGesturesRef.current.length - 1] ?? null);
                if (sourceIsRemote) throw new Error('Transfer cancelled by user');
                return 'Deletion cancelled: 0 of 1 files deleted';
            }) as typeof original);
            const dir = sourceIsRemote ? REMOTE : LOCAL;
            f.clipboardCut(names.map(n => ({ name: n, path: `${dir}/${n}`, is_dir: false })), sourceIsRemote, dir);
            await f.clipboardPaste(!sourceIsRemote, sourceIsRemote ? SUB : REMOTE);
            const deletes = sent(f, command);
            expect(deletes).toHaveLength(1);
            // The Cancel reached the paste's own scope, the one its delete carries.
            expect(cancelled[0]).toEqual(expect.any(String));
            expect(deletes[0][1]).toMatchObject({ operationId: cancelled[0] });
            expect(f.fileClipboardRef.current).toMatchObject({ operation: 'cut', files: names.map(n => ({ name: n })) });
        }
    });

    it('the toast Cancel reaches the delete of an earlier paste a later one overlaps (M4)', async () => {
        const f = fixture({ folders: { [LOCAL]: names.map(n => local(n)), [REMOTE]: [] } });
        const held: Array<() => void> = [];
        const deleting: Array<string> = [];
        const original = f.invoke.getMockImplementation()!;
        f.invoke.mockImplementation((async (cmd: string, args?: Record<string, any>) => {
            if (cmd !== 'delete_local_file') return original(cmd, args);
            deleting.push(String(args?.operationId));
            // Each source delete waits, as a folder delete runs.
            await new Promise<void>(resolve => held.push(resolve));
            return 'Deletion cancelled: 0 of 1 files deleted';
        }) as typeof original);
        f.clipboardCut([{ name: names[0], path: `${LOCAL}/${names[0]}`, is_dir: false }], false, LOCAL);
        const first = f.clipboardPaste(true, REMOTE);
        await vi.waitFor(() => expect(deleting).toHaveLength(1));
        f.clipboardCut([{ name: names[1], path: `${LOCAL}/${names[1]}`, is_dir: false }], false, LOCAL);
        const second = f.clipboardPaste(true, REMOTE);
        await vi.waitFor(() => expect(deleting).toHaveLength(2));
        // What the toast's Cancel sends: one cancel per gesture it knows.
        const cancelled = [...f.deleteGesturesRef.current];
        expect(deleting[0]).not.toBe(deleting[1]);
        expect(cancelled).toEqual(expect.arrayContaining(deleting));
        for (const release of held) release();
        await Promise.all([first, second]);
    });

    it('a paste stopped while a transfer is prepared (overwrite question) sends no transfer (M5)', async () => {
        const dispatched = (f: ReturnType<typeof fixture>) =>
            f.invoke.mock.calls.some(([c]) => /^(provider_)?(upload|download)_file$/.test(c));
        for (const fromRemote of [false, true]) {
            for (const stopped of [false, true]) {
                const f = fixture({ folders: { [LOCAL]: [local(names[0])], [REMOTE]: [remote(names[0])] } });
                f.checkOverwrite.mockImplementation(async () => {
                    // The Stop lands while the user is asked about the existing file.
                    if (stopped) f.stopCountRef.current += 1;
                    return { action: 'overwrite', destinationExists: true };
                });
                const dir = fromRemote ? REMOTE : LOCAL;
                f.clipboardCopy([{ name: names[0], path: `${dir}/${names[0]}`, is_dir: false }], fromRemote, dir);
                await f.clipboardPaste(!fromRemote, fromRemote ? LOCAL : REMOTE);
                expect(f.checkOverwrite).toHaveBeenCalled();
                expect(dispatched(f), `fromRemote=${fromRemote} stopped=${stopped}`).toBe(!stopped);
            }
        }
    });

    it('a drop stopped while it prepared its target starts no transfer (M6)', async () => {
        // A batch starts with `reset_cancel_flag`; its transfers leave the queue after it.
        const started = (f: ReturnType<typeof fixture>) =>
            f.invoke.mock.calls.some(([c]) => c === 'reset_cancel_flag' || /upload|download/.test(c));
        for (const fromRemote of [false, true]) {
            for (const stoppedSince of [false, true]) {
                const f = fixture({ folders: { [LOCAL]: names.map(n => local(n)), [REMOTE]: names.map(n => remote(n)) } });
                // The drop took its count (4) before its first await.
                f.stopCountRef.current = stoppedSince ? 5 : 4;
                const rows = fromRemote ? [remote(names[0])] : [local(names[0])];
                await f.drop(rows, fromRemote, fromRemote ? LOCAL : REMOTE, fromRemote ? 'remote' : 'local', undefined, 4);
                expect(started(f), `fromRemote=${fromRemote} stopped=${stoppedSince}`).toBe(!stoppedSince);
            }
        }
    });

    it('starts no transfer when a Stop came while the target was prepared (H7)', async () => {
        const f = fixture({ folders: { [LOCAL]: names.map(n => local(n)), [REMOTE]: [] } });
        stopOnFirst(f, 'provider_gui_target_epoch', () => 7);
        f.clipboardCut(names.map(n => ({ name: n, path: `${LOCAL}/${n}`, is_dir: false })), false, LOCAL);
        await f.clipboardPaste(true, REMOTE);
        const transfers = f.invoke.mock.calls.filter(([c]) => /upload|download|delete/.test(c));
        expect(transfers).toEqual([]);
        expect(f.fileClipboardRef.current).toMatchObject({ operation: 'cut', files: names.map(n => ({ name: n })) });
    });

    it('starts no vault copy when a Stop came while the busy hold was acquired', async () => {
        // CodeRabbit on #1698: the Stop check ran before the hold was awaited,
        // so a Stop landing during the acquire still sent the copy.
        const f = fixture({ folders: { [REMOTE]: names.map(n => remote(n)) }, vaultOverlay: true });
        stopOnFirst(f, 'aerovault_overlay_busy_acquire', () => 1);
        f.clipboardCopy(names.map(n => ({ name: n, path: `${REMOTE}/${n}`, is_dir: false })), true, REMOTE);
        // A copy inside the vault: the server-side branch, one call per file.
        await f.clipboardPaste(true, REMOTE);
        expect(sent(f, 'aerovault_overlay_copy_entry')).toEqual([]);
        expect(sent(f, 'aerovault_overlay_busy_release')).toHaveLength(1);
    });

    it('extracts no vault file when a Stop came while the busy hold was acquired', async () => {
        const f = fixture({ folders: { [REMOTE]: names.map(n => remote(n)), [SUB]: [] }, vaultOverlay: true });
        stopOnFirst(f, 'aerovault_overlay_busy_acquire', () => 1);
        f.clipboardCopy(names.map(n => ({ name: n, path: `${REMOTE}/${n}`, is_dir: false })), true, REMOTE);
        await f.clipboardPaste(false, SUB);
        expect(sent(f, 'aerovault_overlay_extract_entry')).toEqual([]);
        expect(sent(f, 'aerovault_overlay_busy_release')).toHaveLength(1);
    });

    it('adds no vault file when a Stop came while the busy hold was acquired', async () => {
        const f = fixture({ folders: { [LOCAL]: names.map(n => local(n)), [REMOTE]: [] }, vaultOverlay: true });
        stopOnFirst(f, 'aerovault_overlay_busy_acquire', () => 1);
        f.clipboardCopy(names.map(n => ({ name: n, path: `${LOCAL}/${n}`, is_dir: false })), false, LOCAL);
        await f.clipboardPaste(true, REMOTE);
        expect(sent(f, 'aerovault_overlay_add_file')).toEqual([]);
        expect(sent(f, 'aerovault_overlay_busy_release')).toHaveLength(1);
    });

    it('deletes no vault source of a cut after a Stop during its download (H5)', async () => {
        const f = fixture({ folders: { [REMOTE]: names.map(n => remote(n)), [SUB]: [] }, vaultOverlay: true });
        const original = f.invoke.getMockImplementation()!;
        f.invoke.mockImplementation((async (cmd: string, args?: Record<string, any>) => {
            const answer = await original(cmd, args);
            // The Stop lands while the first file comes out of the vault.
            if (cmd === 'aerovault_overlay_extract_entry') f.stopCountRef.current += 1;
            return answer;
        }) as typeof original);
        f.clipboardCut(names.map(n => ({ name: n, path: `${REMOTE}/${n}`, is_dir: false })), true, REMOTE);
        await f.clipboardPaste(false, SUB);
        expect(sent(f, 'aerovault_overlay_extract_entry')).toHaveLength(1);
        expect(sent(f, 'aerovault_overlay_delete_entries')).toEqual([]);
        expect(f.fileClipboardRef.current).toMatchObject({ operation: 'cut' });
    });
});

/**
 * E3 and H8 for the panel delete, the gesture that has a Cancel (its scanning
 * toast): one id per gesture, made before anything is awaited, carried by
 * every native delete of it; the toast's Cancel stops the delete in flight
 * through that id, and touches no other transfer.
 */
describe('a panel delete is one gesture its toast can cancel', () => {
    it('carries one id from its start and cancels it from the toast', () => {
        for (const head of ['const deleteMultipleRemoteFiles = withBatchLatch(', 'const deleteMultipleLocalFiles = withBatchLatch(']) {
            const body = between(APP_CODE, head, '\n  const ');
            expect(body).toMatch(/const performDelete = async \(\) => \{\n\s+const operationId = crypto\.randomUUID\(\);\n\s+deleteGesturesRef\.current = \[\.\.\.deleteGesturesRef\.current\.slice\(-15\), operationId\];/);
        }
        const remote = between(APP_CODE, 'const deleteMultipleRemoteFiles = withBatchLatch(', '\n  const ');
        expect(remote).toContain("await invoke('delete_remote_file', { path: file.path, isDir: file.is_dir, expectedGuiTarget, operationId });");
        expect(remote).toMatch(/if \(stopCountRef\.current !== stops\) return;/);
        // K6: the provider deletes carry the gesture too.
        expect(remote.match(/invoke\('provider_delete_dir', \{[^}]*operationId \}\)/g)).toHaveLength(2);
        expect(remote).toMatch(/invoke\('provider_delete_file', \{[^}]*operationId \}\)/);
        const local = between(APP_CODE, 'const deleteMultipleLocalFiles = withBatchLatch(', '\n  const ');
        expect(local).toContain('{ ...localTrashDeps(() => batchCancelledRef.current), operationId }');
        // L2: every native delete of the page belongs to a gesture scope, and
        // every scope is made before its first await and named to the toast.
        const deletes = APP_CODE.match(/invoke(<[^>]*>)?\('(delete_remote_file|delete_local_file|provider_delete_file|provider_delete_dir)', \{[^}]*\}/g) ?? [];
        expect(deletes.length).toBeGreaterThanOrEqual(10);
        for (const call of deletes) expect(call).toContain('operationId');
        const scopes = APP_CODE.match(/deleteGesturesRef\.current = \[\.\.\.deleteGesturesRef\.current\.slice\(-15\), operationId\];/g) ?? [];
        expect(scopes).toHaveLength(5);
        // One reader of a cancelled delete, in both shapes: no call site
        // reads the text itself, and every delete gesture asks it.
        const pageSources = Object.entries(import.meta.glob(['../**/*.{ts,tsx}', '!../**/*.test.*', '!../**/*.testkit.*'], { query: '?raw', import: 'default', eager: true }) as Record<string, string>);
        for (const [file, source] of pageSources) {
            if (file.endsWith('/localTrash.ts')) continue;
            expect(source, file).not.toMatch(/Deletion cancelled|Transfer cancelled by user/);
        }
        expect(APP_CODE.match(/isDeletionCancelled\(/g)?.length ?? 0).toBeGreaterThanOrEqual(7);
        // M5: inside a loop, every single transfer gets a guard that checks the
        // gesture's Stop right before its native dispatch, after its awaits.
        for (const [guard, count] of [['onPasteDispatch', 2], ['onQueuedDispatch', 4], ['onRowDispatch', 3], ['planDispatch', 2]] as const) {
            expect(APP_CODE.match(new RegExp(`(?:uploadFile|downloadFile)\\([^;]*?${guard}`, 'g'))?.length, guard).toBe(count);
        }
        const toast = between(APP_CODE, '<ScanningToast state={scanningState}', '/>');
        expect(toast).toContain("invoke('operation_scope_cancel', { operationId })");
        // M4: the Cancel reaches every delete gesture started, not only the
        // last one: an earlier one still running is stopped too.
        expect(toast).toContain('for (const operationId of deleteGesturesRef.current)');
        expect(toast).toContain('stopCountRef.current += 1; batchCancelledRef.current = true;');
    });
});

