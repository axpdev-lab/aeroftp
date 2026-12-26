// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { expect, it, vi } from 'vitest';
import { transformWithOxc } from 'vite';
import app from '../App.tsx?raw';
import { telnyxProfileLabel, type ConnectionParams } from '../types';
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

it.each([
    ['https://anna:pw@dav.example/public.php/dav/files/SHARE?token=t', 443, 'webdav://dav.example:443'],
    ['https://anna:p@w@dav.example:8443/dav', 8443, 'webdav://dav.example:8443'],
    ['dav.example/files/me@mail.example/', 443, 'webdav://dav.example:443'],
    ['http://[::1]:8080/dav', 8080, 'webdav://[::1]:8080'],
])('shows of %s neither a secret nor the path that can hold one', async (server, port, label) => {
    const kept = await quickConnectServer(target({ protocol: 'webdav', server, port }));
    expect(kept?.label).toBe(label);
    expect(kept?.target).toMatch(/^[0-9a-f]{64}$/);
});

const reached = async (params: Partial<ConnectionParams>) => (await quickConnectServer(target(params)))?.target;

it('knows the server again after the password in its address changed, and nothing else', async () => {
    const dav = (server: string, over: Partial<ConnectionParams> = {}) => reached({ protocol: 'webdav', server, port: 443, ...over });
    const own = await dav('https://anna:old@dav.example/files');
    expect(await dav('https://anna:new@dav.example/files')).toBe(own);
    for (const other of [
        dav('https://bruno:old@dav.example/files'), dav('https://anna:old@two.example/files'), dav('https://anna:old@dav.example/other'),
        dav('http://anna:old@dav.example/files'), dav('https://anna:old@dav.example/files', { port: 444 }),
        dav('https://anna:old@dav.example/files', { username: 'bruno' }),
    ]) expect(await other).not.toBe(own);
});

it.each(['/files:443', '/files?share=team:443'])('does not drop a trailing port number from the WebDAV target %s', async path => {
    const dav = (root: string) => target({ protocol: 'webdav', server: `https://dav.example${root}`, port: 443 });
    const queued = dav(path);
    const wrong = await restarted(queued, dav(path.slice(0, -4)));
    expect(await wrong.resume()).toEqual(['transfer.resumeOpenServer webdav://dav.example:443']);
    expect(await wrong.retry()).toEqual(['Error: transfer.resumeOpenServer webdav://dav.example:443']);
    expect(wrong.uploadFile).not.toHaveBeenCalled();
    const same = await restarted(queued, dav(path));
    expect(await same.resume()).toEqual([]);
    expect(same.uploadFile).toHaveBeenCalledOnce();
});

it('names no Swift server: the next connect can open another container', async () => {
    expect(await reached({ protocol: 'swift', server: 'https://auth.example/v2.0', port: 443 })).toBeUndefined();
});

it('names a Telnyx server only when the user name says whose key signs', async () => {
    const telnyx = (username: string, password: string) =>
        reached({ protocol: 's3', server: 'https://us-central-1.telnyxcloudstorage.com', port: 443, username, password, options: { bucket: 'b' } });
    // The key is the password: the same name would stand for two accounts.
    expect(await telnyx('anna', 'KEY1')).toBeUndefined();
    const own = await telnyx(await telnyxProfileLabel('KEY1'), 'KEY1');
    expect(own).toMatch(/^[0-9a-f]{64}$/);
    expect(await telnyx(await telnyxProfileLabel('KEY2'), 'KEY2')).not.toBe(own);
    expect(await telnyx(await telnyxProfileLabel('KEY1'), 'KEY2'), 'a label left from another key').toBeUndefined();
    expect(await telnyx('KEY1', 'x')).toBeDefined();
    expect(await reached({ protocol: 's3', server: 'https://s3.example', port: 443, username: 'anna' })).toBeDefined();
});
