// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { expect, it, vi } from 'vitest';
import { transformWithOxc } from 'vite';
import app from '../App.tsx?raw';
import type { ConnectionParams } from '../types';
import type { QueuedTarget } from './queuedTarget';
import { quickConnectServer } from './quickConnectServer';
import { groupIdsByProfileId, parentDir } from './transferQueueJournal';
import { unlockCount } from './unlockCount';

function block(start: string, end: string) {
    const a = app.indexOf(start);
    const b = app.indexOf(end, a);
    if (a < 0 || b < 0) throw new Error(`Missing block: ${start}`);
    return app.slice(a, b);
}

const code = (await transformWithOxc([
    block('  const isQuickConnectServer =', '  // Queues the restorable entries'),
    block('  const fireRetryCallbacks =', '  const { isLiveOnProfile, waitForLiveProfile } ='),
    block('  const resumeRestoredTransfers =', '  // Two-level cancel'),
].join('\n'), 'restored-quick-connect.ts')).code;

const target = (params: Partial<ConnectionParams>, over: Partial<QueuedTarget> = {}): QueuedTarget => ({
    params: { protocol: 'sftp', server: 'one.example', port: 22, username: 'anna', password: 'secret', ...params },
    profileId: null, sessionId: 'tab', connection: 1, oauthLogins: 0, accountStamp: '', overlay: null, aeroVault: null, ...over,
});

/** The queue after a restart, with one upload a quick connect to `queued` left
 *  in the journal, while the window is connected to `live`. */
async function restarted(queued: QueuedTarget, live: QueuedTarget, connected = true) {
    const server = await quickConnectServer(queued) ?? undefined;
    const entry = { id: 'old', direction: 'upload', local_path: '/home/a/plans.pdf', remote_path: '/a/plans.pdf',
        profile_id: null, filename: 'plans.pdf', size: 3, is_folder: false, status: 'failed', attempts: 0, server };
    const uploadFile = vi.fn(async (..._args: unknown[]) => true);
    const failTransfer = vi.fn();
    const notify = { error: vi.fn(), errorToastOnly: vi.fn() };
    const callbacks = new Map<string, () => unknown>();
    const context = {
        useLatestCallback: (fn: unknown) => fn, unlockCount, groupIdsByProfileId, parentDir, notify, quickConnectServer,
        QueuedTargetChangedError: Error, queuedTargetGuard: () => () => {}, snapshotQueuedTarget: () => live,
        syncCancelPendingRef: { current: null }, syncRunnerPendingRef: { current: null }, stopCountRef: { current: 0 },
        batchCancelledRef: { current: false }, retryCallbacksRef: { current: callbacks },
        journalDescriptorsRef: { current: new Map([['row', entry]]) },
        isConnected: connected, isLiveOnProfile: () => false, loadSavedServerProfiles: async () => [], logResume: vi.fn(),
        transferQueue: { getItemNow: () => ({ status: 'pending' }), startTransfer: vi.fn(), completeTransfer: vi.fn(), failTransfer, clearRestoredFlags: vi.fn() },
        uploadFile, downloadFile: vi.fn(), humanLog: { logRaw: vi.fn() },
        t: (key: string, params?: { server?: string }) => params?.server ? `${key} ${params.server}` : key,
        formatTransferErrorReason: String, displayPathForRestore: () => '', isCancelledTransferError: () => false,
    };
    const { retry, resume } = new Function(...Object.keys(context),
        `${code}; return { retry: retryRestoredEntry, resume: resumeRestoredTransfers };`)(...Object.values(context));
    callbacks.set('row', () => retry('row', entry));
    return {
        /** What Resume says, after it had the time to send the file. */
        resume: async () => {
            await resume(['row']);
            await new Promise(resolve => setTimeout(resolve, 5));
            return notify.error.mock.calls.map(([, text]) => text);
        },
        /** Why Retry, one row's or all failed ones', did not start it. */
        retry: async () => {
            await callbacks.get('row')!();
            return failTransfer.mock.calls.map(([, reason]) => reason);
        },
        uploadFile,
    };
}

const elsewhere = 'transfer.resumeOpenServer sftp://one.example:22';

it.each([
    ['another host', target({ server: 'two.example' })],
    ['another port of the same host', target({ port: 2222 })],
    ['another login on the same server', target({ username: 'bruno' })],
    ['the same server under an overlay', target({}, { overlay: 'vault' })],
])('never sends a quick connect row to %s', async (_what, live) => {
    const resumed = await restarted(target({}), live);
    const said = await resumed.resume();
    expect(resumed.uploadFile).not.toHaveBeenCalled();
    expect(said).toEqual([elsewhere]);

    const retried = await restarted(target({}), live);
    const reasons = await retried.retry();
    expect(retried.uploadFile).not.toHaveBeenCalled();
    expect(reasons).toEqual([`Error: ${elsewhere}`]);
});

it.each([
    ['typed again', target({}), target({ password: 'typed again' })],
    // Seen live: the handle of the password is new each time a link is opened.
    ['opened from the same link', target({ options: { launchSecret: 'one' } }), target({ options: { launchSecret: 'two' } })],
])('sends it once its own server is open again, %s', async (_how, queued, own) => {
    const resumed = await restarted(queued, own);
    expect(await resumed.resume()).toEqual([]);
    expect(resumed.uploadFile).toHaveBeenCalledOnce();
    // The folder it was queued for, whichever folder the server opens on now.
    expect(resumed.uploadFile.mock.calls[0][6]).toBe('/a');
    const retried = await restarted(queued, own);
    expect(await retried.retry()).toEqual([]);
    expect(retried.uploadFile).toHaveBeenCalledOnce();
});

it('refuses a row whose server was never known, on every server', async () => {
    const queued = target({ protocol: 'googledrive', username: '' });
    const resumed = await restarted(queued, queued);
    expect(await resumed.resume()).toEqual(['transfer.resumeServerUnknown']);
    expect(resumed.uploadFile).not.toHaveBeenCalled();
});

it('says which server to open when nothing is connected', async () => {
    const resumed = await restarted(target({}), target({}), false);
    expect(await resumed.resume()).toEqual([elsewhere]);
    expect(resumed.uploadFile).not.toHaveBeenCalled();
});

it('keeps no secret of the server it names', async () => {
    const server = await quickConnectServer(target({ protocol: 'webdav', server: 'https://anna:pw@dav.example/files?token=t', port: 443 }));
    expect(server?.label).toBe('webdav://dav.example/files:443');
    expect(server?.target).toMatch(/^[0-9a-f]{64}$/);
});
