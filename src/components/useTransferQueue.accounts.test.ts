// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement, useEffect, useRef, useState } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { transformWithOxc } from 'vite';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import app from '../App.tsx?raw';
import { useLatestCallback } from '../hooks/useLatestCallback';
import { useLockNow } from '../hooks/useLockNow';
import { pushPendingFileEntry, useTransferEvents } from '../hooks/useTransferEvents';
import type { LockScope } from '../utils/lockNow';
import { buildJournalEntries, entriesNotShown, type JournalDescriptorFields, type TransferQueueJournalEntryDto } from '../utils/transferQueueJournal';
import { GuardedCloseConfirm } from './GuardedCloseConfirm';
import { useTransferQueue } from './TransferQueue';
import { LEAVE_ACCOUNT_EVENT, UserDropdown } from './UserDropdown';

const listeners = vi.hoisted(() => new Map<string, (event: { payload: unknown }) => void>());
vi.mock('@tauri-apps/api/event', () => ({
    listen: (name: string, handler: (event: { payload: unknown }) => void) => {
        listeners.set(name, handler);
        return Promise.resolve(() => undefined);
    },
}));

/** What the window was told: log lines, cards and refreshes. */
const told = vi.hoisted(() => [] as string[]);
vi.mock('./Transfer/TransferToastContainer', async original => ({
    ...await original<object>(),
    dispatchTransferToast: (state: { summary: { filename: string } } | null) => { told.push(state ? `toast ${state.summary.filename}` : 'no toast'); },
}));

const bridge = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/core', async original => ({ ...await original<object>(), invoke: bridge.invoke }));
vi.mock('../i18n', async original => ({ ...await original<object>(), useTranslation: () => (key: string) => key }));

type Queue = ReturnType<typeof useTransferQueue>;
const ANNA = 1;
const BRUNO = 2;

let root: Root;
let queue: Queue;

beforeEach(async () => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    root = createRoot(document.createElement('div'));
    const Probe = () => { queue = useTransferQueue(); return null; };
    await act(async () => root.render(createElement(Probe)));
});

afterEach(async () => { await act(async () => root.unmount()); });

const change = (run: () => void) => act(async () => run());
const shown = () => queue.visibleItems.map(item => item.filename);
const status = (id: string) => queue.getItemNow(id)?.status;

/** Anna's queue: a staged row, a failed one, a restored one, a running one and
 *  a finished one. Then Bruno's account in the window. */
async function brunoAfterAnna() {
    const ids = { staged: '', failed: '', restored: '', running: '', done: '' };
    await change(() => queue.setAccount(ANNA));
    await change(() => {
        ids.staged = queue.addItem('staged', '/staged', 1, 'upload', { staged: true });
        ids.failed = queue.addItem('failed', '/failed', 1, 'upload');
        queue.failTransfer(ids.failed, 'offline');
        ids.restored = queue.addItem('restored', '/restored', 1, 'upload', { restored: true });
        ids.running = queue.addItem('running', '/running', 1, 'upload');
        queue.startTransfer(ids.running);
        ids.done = queue.addItem('done', '/done', 1, 'upload');
        queue.completeTransfer(ids.done);
    });
    expect(shown(), 'setup: Anna sees her rows').toHaveLength(5);
    await change(() => queue.setAccount(undefined));
    expect(shown(), 'nobody sees them while the account is not known').toEqual([]);
    await change(() => queue.setAccount(BRUNO));
    return ids;
}

describe('the queue of an account', () => {
    it('shows another account nothing, and its buttons change nothing', async () => {
        const ids = await brunoAfterAnna();
        const before = queue.items;
        expect(shown()).toEqual([]);
        expect(queue.stagedTransferCount).toBe(0);
        await change(() => {
            queue.startAll();
            expect(queue.retryAllFailed(() => true)).toEqual([]);
            expect(queue.getRestoredPendingIds()).toEqual([]);
            expect(queue.discardRestored()).toEqual([]);
            queue.clearRestoredFlags();
            queue.clearCompleted();
            queue.clear();
        });
        expect(queue.items).toEqual(before);
        for (const id of Object.values(ids)) expect(queue.isMineNow(id)).toBe(false);
    });

    it('is whole when its account comes back, with what ended meanwhile', async () => {
        const ids = await brunoAfterAnna();
        await change(() => {
            queue.addItem('of Bruno', '/b', 1, 'upload');
            queue.completeTransfer(ids.running);
        });
        expect(shown()).toEqual(['of Bruno']);
        await change(() => queue.setAccount(ANNA));
        expect(shown()).toEqual(['staged', 'failed', 'restored', 'running', 'done']);
        expect(status(ids.running)).toBe('completed');
        await change(() => { expect(queue.retryAllFailed(() => true)).toEqual([ids.failed]); });
        expect(status(ids.failed)).toBe('pending');
    });

    it('gives new work to the account that comes, and to the previous one what it adds', async () => {
        await change(() => queue.setAccount(ANNA));
        await change(() => queue.setAccount(undefined));
        let fresh = '';
        await change(() => {
            queue.addItem('next of the batch', '/n', 1, 'upload', { account: ANNA });
            fresh = queue.addItem('new', '/new', 1, 'upload', { account: queue.rowAccount });
        });
        expect(shown(), 'the queue goes on while the account is not known').toEqual(['new']);
        expect(queue.isMineNow(fresh)).toBe(true);
        await change(() => queue.setAccount(BRUNO));
        expect(shown()).toEqual(['new']);
        await change(() => queue.setAccount(ANNA));
        expect(shown()).toEqual(['next of the batch']);
    });

    it('passes to the first account what was queued without one, late rows too', async () => {
        await change(() => queue.setAccount(null));
        await change(() => { queue.addItem('before', '/b', 1, 'upload'); });
        await change(() => { queue.adoptLocalRows(ANNA); queue.setAccount(ANNA); });
        await change(() => { queue.addItem('late', '/l', 1, 'upload', { account: null }); });
        expect(shown()).toEqual(['before', 'late']);
    });

    // CodeRabbit on #1796: the row went to whoever was in the window.
    it('gives the first account a late row also when another one has come in', async () => {
        await change(() => queue.setAccount(null));
        await change(() => { queue.adoptLocalRows(ANNA); queue.setAccount(ANNA); });
        await change(() => queue.setAccount(BRUNO));
        const late = () => {
            queue.addItem('late', '/l', 1, 'upload', { account: null });
            queue.addItems([{ filename: 'later', path: '/m', size: 1, type: 'upload', options: { account: null } }]);
        };
        await change(late);
        expect(shown()).toEqual([]);
        await change(() => queue.setAccount(ANNA));
        expect(shown()).toEqual(['late', 'later']);
        // Without accounts again: nobody's rows are no longer hers.
        await change(() => queue.setAccount(null));
        await change(late);
        expect(shown()).toEqual(['late', 'later']);
        await change(() => queue.setAccount(ANNA));
        expect(shown()).toEqual(['late', 'later']);
    });

    it('gives it to her also when her journal was read only at a second try, and to nobody once she is gone', async () => {
        await change(() => queue.setAccount(null));
        await change(() => queue.setAccount(ANNA));
        await change(() => queue.adoptLocalRows(ANNA));
        await change(() => queue.setAccount(BRUNO));
        await change(() => { queue.addItem('late', '/l', 1, 'upload', { account: null }); });
        expect(shown()).toEqual([]);
        await change(() => queue.setAccount(ANNA));
        expect(shown()).toEqual(['late']);
        // An import put another account in the place of hers, with the same id.
        await change(() => queue.retireRows(ANNA));
        await change(() => { queue.addItem('later', '/m', 1, 'upload', { account: null }); });
        expect(shown()).toEqual([]);
    });

    it('takes the rows queued before the first account was known', async () => {
        await change(() => { queue.addItems([{ filename: 'early', path: '/e', size: 1, type: 'upload' }]); });
        expect(shown()).toEqual(['early']);
        await change(() => queue.setAccount(ANNA));
        expect(shown()).toEqual(['early']);
        await change(() => queue.setAccount(BRUNO));
        expect(shown()).toEqual([]);
    });
});

describe('the panel of the queue', () => {
    /** Closed by itself, five seconds after the last transfer ended. */
    async function hidden(account: number | null) {
        vi.useFakeTimers();
        try {
            await change(() => queue.setAccount(account));
            await change(() => queue.completeTransfer(queue.addItem('done', '/done', 1, 'upload')));
            await act(async () => { vi.advanceTimersByTime(5000); });
        } finally {
            vi.useRealTimers();
        }
        expect(queue.isVisible, 'setup: it closed').toBe(false);
    }
    const row = (account?: number) => ({ filename: 'new', path: '/n', size: 1, type: 'upload' as const, options: { account } });

    it('stays closed for the rows of an account that is not in the window', async () => {
        await hidden(BRUNO);
        await change(() => { queue.addItem('of Anna', '/a', 1, 'upload', { account: ANNA }); queue.addItems([row(ANNA)]); queue.addItems([]); });
        expect(queue.isVisible).toBe(false);
        await change(() => { queue.addItems([row(ANNA), row(BRUNO)]); });
        expect(queue.isVisible).toBe(true);
        await change(() => queue.toggle());
        await change(() => { queue.addItem('of Bruno', '/b', 1, 'upload'); });
        expect(queue.isVisible, 'closed by the user').toBe(false);
    });

    it('opens for the rows restored for the account that comes in, and for no other', async () => {
        await hidden(ANNA);
        await change(() => queue.setAccount(undefined));
        await change(() => { queue.addItem('restored', '/r', 1, 'upload', { restored: true, account: BRUNO }); });
        expect(queue.isVisible, 'nobody is in the window yet').toBe(false);
        await change(() => queue.setAccount(ANNA));
        expect(queue.isVisible).toBe(false);
        await change(() => queue.setAccount(BRUNO));
        expect(queue.isVisible, 'its rows came while it was away').toBe(true);
        await hidden(ANNA);
        await change(() => queue.setAccount(BRUNO));
        expect(queue.isVisible, 'its rows are not new any more').toBe(false);

        await change(() => queue.setAccount(undefined));
        await change(() => { queue.addItem('restored', '/r', 1, 'upload', { restored: true, account: ANNA }); });
        await change(() => queue.setAccount(ANNA));
        expect(queue.isVisible).toBe(true);
    });
});

describe('a folder still running when another account comes in', () => {
    const emit = (event_type: string, transfer_id: string, filename: string, path?: string, more: object = {}) => act(async () => {
        listeners.get('transfer_event')!({ payload: { event_type, transfer_id, filename, path, direction: 'download', ...more } });
    });
    const batchStarted = (batch_id: string) => act(async () => {
        listeners.get('transfer_batch_started')!({ payload: { batch_id, display_name: '2 files', direction: 'download', total: 2 } });
    });
    let hook: ReturnType<typeof useTransferEvents>;
    let listedAt = 0;
    const counted: string[] = [];
    let connection = 1;

    beforeEach(async () => {
        const quiet = { success: () => null, error: () => null, errorToastOnly: () => null, info: () => null, warning: () => null };
        const Window = () => {
            queue = useTransferQueue();
            hook = useTransferEvents({
                t: (key: string) => key, activityLog: { updateEntry: () => told.push('log') }, humanLog: { logStart: () => told.push('log'), logRaw: () => told.push('log') },
                transferQueue: queue, notify: quiet, setActiveTransfer: () => told.push('card'), loadRemoteFiles: () => { listedAt = Date.now(); told.push('refresh'); },
                remoteRefreshStartedAt: () => listedAt,
                loadLocalFiles: () => told.push('refresh'), currentLocalPath: '/home/a', currentRemotePath: '/a',
                storageConnection: () => connection, onTransferStart: () => told.push('open'), onTransferComplete: ({ direction, bytes }: { direction: string; bytes: number }) => counted.push(`${direction} ${bytes}`),
            } as unknown as Parameters<typeof useTransferEvents>[0]);
            return null;
        };
        told.length = 0;
        counted.length = 0;
        listedAt = 0;
        await act(async () => root.render(createElement(Window)));
        await change(() => queue.setAccount(ANNA));
    });

    /** Files `from` to `to` of the folder, as the backend reaches them. */
    const reach = async (transfer: string, from: number, to: number) => {
        for (let n = from; n <= to; n += 1) await emit('file_start', `${transfer}-${n}`, `f${n}`, `/a/photos/f${n}`);
    };

    it('tells the window of the next account nothing, and its row still ends', async () => {
        let folder = '';
        await change(() => { folder = queue.addItem('photos', '/a/photos', 0, 'download'); });
        await emit('start', 'dl-folder-1', 'photos', '/a/photos');
        await reach('dl-folder-1', 1, 2);
        expect(told, 'setup: its own account is told').toContain('log');

        await change(() => queue.setAccount(BRUNO));
        told.length = 0;
        await reach('dl-folder-1', 3, 4);
        await emit('file_error', 'dl-folder-1-4', 'f4', '/a/photos/f4');
        await emit('complete', 'dl-folder-1', 'photos', '/a/photos');
        expect(told).toEqual([]);
        expect(status(folder)).toBe('completed');

        await emit('start', 'dl-folder-2', 'photos', '/b/photos');
        expect(told).toContain('log');
    });

    it('goes on being told to the first account, created while it runs', async () => {
        await change(() => queue.setAccount(null));
        let folder = '';
        await change(() => { folder = queue.addItem('photos', '/a/photos', 0, 'download'); });
        await emit('start', 'dl-folder-1', 'photos', '/a/photos');
        await reach('dl-folder-1', 1, 1);
        await change(() => queue.setAccount(undefined));
        await change(() => { queue.adoptLocalRows(ANNA); queue.setAccount(ANNA); });
        told.length = 0;
        await reach('dl-folder-1', 2, 2);
        expect(shown()).toEqual(['photos', 'f1', 'f2']);
        expect(told).toContain('log');
        await emit('complete', 'dl-folder-1', 'photos', '/a/photos');
        expect(status(folder)).toBe('completed');

        // It is hers from then on, not of whoever is in the window.
        await emit('start', 'dl-folder-2', 'photos', '/a/photos');
        await change(() => queue.setAccount(BRUNO));
        told.length = 0;
        await reach('dl-folder-1', 3, 3);
        await reach('dl-folder-2', 1, 1);
        expect([told, shown()]).toEqual([[], []]);
    });

    it('keeps the late files of an account that is gone out of the queue of the one that has its id', async () => {
        await change(() => { queue.addItem('photos', '/a/photos', 0, 'download'); });
        await emit('start', 'dl-folder-1', 'photos', '/a/photos');
        await reach('dl-folder-1', 1, 1);
        await change(() => queue.setAccount(undefined));
        await change(() => { queue.retireRows(ANNA); hook.retireTransfers(ANNA); queue.setAccount(ANNA); });
        told.length = 0;
        await reach('dl-folder-1', 2, 3);
        await emit('complete', 'dl-folder-1', 'photos', '/a/photos');
        expect([shown(), told]).toEqual([[], []]);
        await emit('start', 'dl-folder-2', 'photos', '/a/photos');
        await reach('dl-folder-2', 1, 1);
        expect(shown(), 'its own shows').toEqual(['f1']);
    });

    it('writes its outcome in the log line it has when it ends while the account is read again', async () => {
        await change(() => { queue.addItem('photos', '/a/photos', 0, 'download'); });
        await emit('start', 'dl-folder-1', 'photos', '/a/photos');
        await change(() => queue.setAccount(undefined));
        told.length = 0;
        await emit('complete', 'dl-folder-1', 'photos', '/a/photos');
        expect(new Set(told), 'no card, notice or refresh').toEqual(new Set(['log']));
    });

    it('keeps every file it reaches for the account that started it, also on a retry', async () => {
        let folder = '';
        await change(() => { folder = queue.addItem('photos', '/a/photos', 0, 'download'); });
        await emit('start', 'dl-folder-1', 'photos', '/a/photos');
        await reach('dl-folder-1', 1, 3);
        expect(shown(), 'setup: the folder and its first files').toEqual(['photos', 'f1', 'f2', 'f3']);

        await change(() => queue.setAccount(undefined));
        await reach('dl-folder-1', 4, 5);
        await change(() => queue.setAccount(BRUNO));
        await reach('dl-folder-1', 6, 40);
        await emit('file_skip', 'dl-folder-1-41', 'f41', '/a/photos/f41');
        expect(shown()).toEqual([]);

        // Bruno's own folder has the same name and the same files.
        await change(() => { queue.addItem('photos', '/a/photos', 0, 'download'); });
        await emit('start', 'dl-folder-2', 'photos', '/a/photos');
        await reach('dl-folder-2', 1, 2);
        await reach('dl-folder-1', 42, 43);
        expect(shown()).toEqual(['photos', 'f1', 'f2']);

        await change(() => queue.setAccount(ANNA));
        expect(shown()).toEqual(['photos', ...Array.from({ length: 43 }, (_, n) => `f${n + 1}`)]);

        await change(() => { queue.failTransfer(folder, 'offline'); });
        await change(() => { expect(queue.retryAllFailed(() => true)).toEqual([folder]); });
        await emit('start', 'dl-folder-3', 'photos', '/a/photos');
        await change(() => queue.setAccount(BRUNO));
        await reach('dl-folder-3', 90, 91);
        expect(shown()).toEqual(['photos', 'f1', 'f2']);
    });

    /** Anna sends a file, and Bruno comes in before its `start` arrives. */
    const sentBeforeTheSwitch = async (filename: string) => {
        let row = '';
        await change(() => { row = queue.addItem(filename, `/a/${filename}`, 1, 'download'); queue.startTransfer(row); });
        await change(() => queue.setAccount(BRUNO));
        told.length = 0;
        return row;
    };

    it('gives a start that arrives after the switch to the row that asked for it', async () => {
        const ofAnna = await sentBeforeTheSwitch('report');
        let ofBruno = '';
        await change(() => { ofBruno = queue.addItem('report', '/a/report', 1, 'download'); });
        await emit('start', 'dl-1', 'report');
        expect(told).toEqual([]);
        await emit('complete', 'dl-1', 'report');
        expect(told).toEqual([]);
        expect(status(ofAnna)).toBe('completed');
        expect(status(ofBruno), 'the row with the same name waits').toBe('pending');

        await change(() => queue.startTransfer(ofBruno));
        await emit('start', 'dl-2', 'report');
        expect(told).toContain('log');
        await emit('complete', 'dl-2', 'report');
        expect(status(ofBruno)).toBe('completed');
    });

    it('gives a start with no row, sent before the switch, to the account that sent it', async () => {
        pushPendingFileEntry(hook.pendingFileLogIds.current, 'notes', 'log of Anna');
        await change(() => queue.setAccount(BRUNO));
        let ofBruno = '';
        await change(() => { ofBruno = queue.addItem('notes', '/b/notes', 1, 'download'); });
        told.length = 0;
        await emit('start', 'dl-1', 'notes');
        await emit('complete', 'dl-1', 'notes');
        expect(told).toEqual([]);
        expect(status(ofBruno)).toBe('pending');
    });

    it('leaves the row of another account that is still being sent to that account', async () => {
        const ofAnna = await sentBeforeTheSwitch('same');
        pushPendingFileEntry(hook.pendingFileLogIds.current, 'same', 'log of Bruno');
        await emit('start', 'dl-1', 'same');
        expect(told).toContain('open');
        await emit('complete', 'dl-1', 'same');
        expect(status(ofAnna)).toBe('transferring');
    });

    it('tells the window of the next account nothing about a batch that starts late', async () => {
        let rows: string[] = [];
        await change(() => { rows = queue.addItems(['f0', 'f1'].map(filename => ({ filename, path: `/a/${filename}`, size: 1, type: 'download' as const }))); });
        hook.registerFileBatchRows('dl-files-1', rows);
        await change(() => queue.setAccount(BRUNO));
        told.length = 0;
        await batchStarted('dl-files-1');
        await emit('start', 'dl-files-1', '2 files');
        await emit('file_start', 'dl-files-1-0', 'f0', '/a/f0');
        await emit('file_complete', 'dl-files-1-0', 'f0', '/a/f0');
        expect(told).toEqual([]);
        expect(status(rows[0])).toBe('completed');

        hook.registerFileBatchRows('dl-files-2', []);
        await batchStarted('dl-files-2');
        expect(told, 'its own batch is shown').toContain('toast 2 files');
    });

    it('does not settle a row of another account, nor a restored one, for a transfer with no row', async () => {
        const ids = { waiting: '', restored: '' };
        await change(() => { ids.waiting = queue.addItem('same', '/a/same', 1, 'download'); });
        await change(() => queue.setAccount(BRUNO));
        await change(() => { ids.restored = queue.addItem('same', '/b/same', 1, 'download', { restored: true }); });
        await emit('start', 'dl-1', 'same');
        expect(told).toContain('log');
        await emit('complete', 'dl-1', 'same');
        expect(status(ids.waiting)).toBe('pending');
        expect(status(ids.restored)).toBe('pending');
        await change(() => queue.setAccount(ANNA));
        expect(status(ids.waiting)).toBe('pending');
    });

    it('leaves a restored download pending when another server sends the same path in a folder', async () => {
        let restored = '';
        await change(() => {
            restored = queue.addItem('f1', '/a/photos/f1', 1, 'download', { restored: true });
            queue.addItem('photos', '/a/photos', 0, 'download');
        });
        await emit('start', 'dl-folder-1', 'photos', '/a/photos');
        await reach('dl-folder-1', 1, 1);
        await emit('file_complete', 'dl-folder-1-1', 'f1', '/a/photos/f1');
        await emit('complete', 'dl-folder-1', 'photos', '/a/photos');
        expect(status(restored)).toBe('pending');
        expect(queue.getRestoredPendingIds()).toEqual([restored]);
        expect(queue.visibleItems.map(item => item.status)).toEqual(['pending', 'completed', 'completed']);
    });

    it('knows whose folder it is after hundreds of other transfers, running or ended', async () => {
        await change(() => { queue.startTransfer(queue.addItem('photos', '/a/photos', 0, 'download')); });
        await emit('start', 'dl-folder-1', 'photos', '/a/photos');
        await act(async () => {
            for (let n = 0; n < 300; n += 1) {
                const payload = { transfer_id: `dl-${n}`, filename: `x${n}`, direction: 'download' };
                listeners.get('transfer_event')!({ payload: { ...payload, event_type: 'start' } });
                if (n % 2) listeners.get('transfer_event')!({ payload: { ...payload, event_type: 'complete' } });
            }
        });
        await change(() => queue.setAccount(BRUNO));
        told.length = 0;
        await reach('dl-folder-1', 1, 1);
        await emit('file_skip', 'dl-folder-1', 'f2', '/a/photos/f2');
        expect(shown()).toEqual([]);
        expect(told).toEqual([]);
        await change(() => queue.setAccount(ANNA));
        expect(shown()).toEqual(['photos', 'f1', 'f2']);
    });

    describe('what is shown or done later', () => {
        beforeEach(() => { vi.useFakeTimers(); });
        afterEach(() => { vi.useRealTimers(); });
        const later = () => act(async () => { await vi.advanceTimersByTimeAsync(5000); });
        const progress = (filename: string, transferred: number, total_files?: number) => ({
            progress: { transfer_id: 'x', filename, transferred, total: 9, percentage: 0, speed_bps: 1, eta_seconds: 0, direction: 'download', total_files },
        });
        const folderOfAnna = async () => {
            await change(() => { queue.startTransfer(queue.addItem('photos', '/a/photos', 0, 'download')); });
            await emit('start', 'dl-folder-1', 'photos', '/a/photos');
            await emit('progress', 'dl-folder-1', 'photos', '/a/photos', progress('photos', 1, 9));
            await reach('dl-folder-1', 1, 2);
        };

        it('is not for the next account when it was due before the switch', async () => {
            await folderOfAnna();
            await emit('file_complete', 'dl-folder-1-1', 'f1', '/a/photos/f1');
            await emit('start', 'ul-1', 'up', undefined, { direction: 'upload' });
            await emit('complete', 'ul-1', 'up', undefined, { direction: 'upload' });
            await change(() => queue.setAccount(BRUNO));
            told.length = 0;
            await later();
            expect(told).toEqual([]);
        });

        const upload = async (...events: string[]) => {
            for (const event of events) await emit(event, 'ul-1', 'up', undefined, { direction: 'upload' });
        };
        const refreshes = async (account: number | null) => {
            told.length = 0;
            await change(() => queue.setAccount(account));
            await later();
            return told.filter(what => what === 'refresh').length;
        };

        it('refreshes the lists once when the same account comes back from a lock', async () => {
            await upload('start');
            for (const id of ['dl-1', 'dl-2']) await emit('start', id, id);
            await change(() => queue.setAccount(undefined));
            await upload('complete');
            for (const id of ['dl-1', 'dl-2']) await emit('complete', id, id);
            expect(await refreshes(ANNA), 'one local, one remote').toBe(2);
            await change(() => queue.setAccount(undefined));
            expect(await refreshes(ANNA), 'nothing ended in this one').toBe(0);

            await emit('start', 'dl-3', 'last');
            await change(() => queue.setAccount(undefined));
            await emit('complete', 'dl-3', 'last');
            expect(await refreshes(BRUNO), 'of another account').toBe(0);
            await emit('start', 'dl-4', 'of Bruno');
            await change(() => queue.setAccount(ANNA));
            await change(() => queue.setAccount(undefined));
            await emit('complete', 'dl-4', 'of Bruno');
            expect(await refreshes(ANNA), 'what Bruno left running ended').toBe(0);
        });

        it('still does after a lock the refresh that was due before it, and only then', async () => {
            await upload('start', 'complete');
            await change(() => queue.setAccount(undefined));
            await later();
            expect(await refreshes(ANNA)).toBe(1);
            await change(() => queue.setAccount(undefined));
            expect(await refreshes(ANNA), 'it was done').toBe(0);

            await upload('start', 'complete');
            await change(() => queue.setAccount(undefined));
            expect(await refreshes(BRUNO)).toBe(0);
            await change(() => queue.setAccount(undefined));
            expect(await refreshes(BRUNO), 'nor later').toBe(0);
        });

        it('counts in the used space what the same account sent during a lock', async () => {
            for (const back of [ANNA, BRUNO]) {
                await change(() => queue.setAccount(ANNA));
                counted.length = 0;
                await emit('start', `up-${back}`, 'up', undefined, { direction: 'upload' });
                await change(() => queue.setAccount(undefined));
                await emit('complete', `up-${back}`, 'up', undefined, { direction: 'upload', progress: { total: 7 } });
                expect(counted, 'nobody is there yet').toEqual([]);
                await change(() => queue.setAccount(back));
                expect(counted).toEqual(back === ANNA ? ['upload 7'] : []);
            }
        });

        it('counts nothing on a server opened while the account was read again', async () => {
            await emit('start', 'up-1', 'up', undefined, { direction: 'upload' });
            await change(() => queue.setAccount(undefined));
            await emit('complete', 'up-1', 'up', undefined, { direction: 'upload', progress: { total: 7 } });
            connection += 1;
            await change(() => queue.setAccount(ANNA));
            expect(counted).toEqual([]);
        });

        it('reads the storage connection from the counter every connect moves on', () => {
            expect(app).toContain('storageConnection: () => quotaConnectionRef.current,');
        });

        it('refreshes for the first account what ended while it was being created', async () => {
            await change(() => queue.setAccount(null));
            await emit('start', 'dl-1', 'of nobody');
            await change(() => queue.setAccount(undefined));
            await emit('complete', 'dl-1', 'of nobody');
            expect(await refreshes(ANNA)).toBe(1);
        });

        it('is not for the next account when a transfer of the one before ends', async () => {
            await folderOfAnna();
            await change(() => { queue.startTransfer(queue.addItem('up', '/a/up', 1, 'upload')); });
            await change(() => queue.setAccount(BRUNO));
            told.length = 0;
            await emit('file_complete', 'dl-folder-1-2', 'f2', '/a/photos/f2');
            await emit('start', 'ul-1', 'up', undefined, { direction: 'upload' });
            await emit('complete', 'ul-1', 'up', undefined, { direction: 'upload' });
            await emit('complete', 'dl-folder-1', 'photos', '/a/photos');
            await later();
            expect(told).toEqual([]);
        });

        it('leaves the card of the window alone, and gives a folder its card back', async () => {
            await emit('start', 'dl-7', 'other of Anna');
            await folderOfAnna();
            await change(() => queue.setAccount(BRUNO));
            await emit('start', 'dl-folder-9', 'of Bruno', '/b');
            await emit('progress', 'dl-folder-9', 'of Bruno', '/b', progress('of Bruno', 1, 9));
            await emit('error', 'dl-7', 'other of Anna');
            await emit('progress', 'dl-folder-1', 'photos', '/a/photos', progress('photos', 2, 9));
            told.length = 0;
            await emit('file_start', 'dl-folder-9-1', 'b1', '/b/b1');
            expect(told, 'the card goes on after an error of the other account').toContain('toast of Bruno');
            await emit('complete', 'dl-folder-9', 'of Bruno', '/b');
            await emit('progress', 'dl-folder-1', 'photos', '/a/photos', progress('photos', 3, 9));
            await later();
            expect(told, 'and still goes away').toContain('no toast');
            expect(told).not.toContain('toast photos');

            await change(() => queue.setAccount(ANNA));
            await emit('progress', 'dl-folder-1', 'photos', '/a/photos', progress('photos', 4, 9));
            told.length = 0;
            await emit('progress', 'dl-folder-1-2', 'f2', '/a/photos/f2', progress('f2', 5));
            expect(told).toContain('toast photos');
            expect(told).not.toContain('toast f2');
        });
    });

    it('does not let a server copy of another account hold the card', async () => {
        const copy = { direction: 'server-copy' };
        await emit('start', 'cp-1', 'big', '/a/big', copy);
        expect(told, 'setup: the copy has the card').toContain('toast big');
        await change(() => queue.setAccount(BRUNO));
        told.length = 0;
        await emit('progress', 'cp-1', 'big', '/a/big', { ...copy, progress: { transferred: 1, total: 2, percentage: 50 } });
        expect(told).toEqual([]);
        await emit('start', 'dl-1', 'of Bruno');
        expect(told).toContain('toast of Bruno');
        await emit('complete', 'cp-1', 'big', '/a/big', copy);
        expect(told).not.toContain('toast big');
    });

    it('keeps the rows a batch adds late for the account it started for', async () => {
        const started = await compile(block('  const snapshotQueuedTarget = useLatestCallback(', '  /** A queued transfer'), 'snapshotQueuedTarget()', {
            useLatestCallback: (run: unknown) => run, liveConnectionParams: {}, liveProfileId: () => null, activeSessionId: null,
            connectionNumberOf: () => 1, oauthLoginCount: () => 0, oauthLoginKey: () => '', savedAccountStamp: () => '', liveOverlay: () => null,
            aeroVaultSessionRef: { current: null }, transferQueue: queue,
        });
        await change(() => queue.setAccount(BRUNO));
        await change(() => {
            queue.addItem('late', '/late', 1, 'upload', { account: started.account });
            queue.addItems([{ filename: 'later', path: '/later', size: 1, type: 'upload', options: { account: started.account } }]);
        });
        expect(shown()).toEqual([]);
        await change(() => queue.setAccount(ANNA));
        expect(shown()).toEqual(['late', 'later']);
        // Every batch passes it: the four places that queue what the user chose.
        expect(app.match(/transferQueue\.addItem\([^;]*account: queuedTarget\.account \}\)/g)).toHaveLength(4);
        expect(app.match(/transferQueue\.addItem\(/g), 'the fifth is the journal').toHaveLength(5);
    });
});

function block(start: string, end: string) {
    const a = app.indexOf(start);
    const b = app.indexOf(end, a);
    if (a < 0 || b < 0) throw new Error(`Missing block: ${start}`);
    return app.slice(a, b);
}
const build = async (source: string, result: string, names: string[]) =>
    new Function(...names, `${(await transformWithOxc(source, 'queue-account.ts')).code}; return ${result};`);
const compile = async (source: string, result: string, context: Record<string, unknown>) =>
    (await build(source, result, Object.keys(context)))(...Object.values(context));

describe('App', () => {
    it('starts a row for the account that queued it alone', async () => {
        const ids = await brunoAfterAnna();
        const callbacks = new Map<string, () => Promise<void>>();
        const register = await compile(block('  const registerTransferCallback =', '  useEffect(() => {\n    batchOpInFlightRef'), 'registerTransferCallback', {
            transferQueue: new Proxy({}, { get: (_none, key: keyof Queue) => queue[key] }),
            retryCallbacksRef: { current: callbacks }, withTransferGeneration: (run: unknown) => run, t: (key: string) => key,
        });
        const send = vi.fn();
        register(ids.staged, send);
        await act(async () => { await callbacks.get(ids.staged)!(); });
        expect(send).not.toHaveBeenCalled();
        expect(queue.getItemNow(ids.staged)).toMatchObject({ status: 'error', error: 'transfer.queuedForAnotherServer' });
        await change(() => queue.setAccount(ANNA));
        await act(async () => { await callbacks.get(ids.staged)!(); });
        expect(send).toHaveBeenCalledOnce();
    });

    /** `showAccountQueue` of App over a backend that answers when told to. */
    async function loader() {
        const answers: { resolve: (queue: unknown) => void; reject: (error: string) => void }[] = [];
        const later: { run: () => void; wait: number }[] = [];
        const restored: [string[], number | null][] = [];
        const notify = { error: vi.fn() };
        const hydrated = new Map<number | null, number | null>();
        const descriptors = new Map<string, JournalDescriptorFields>();
        const retireTransfers = vi.fn();
        const closeForAccountChange = vi.fn(async () => undefined);
        const tabsAccountRef = { current: ANNA };
        const stopCountRef = { current: 0 };
        const show = await compile(block('  const queueLoadRef =', '  React.useEffect(() => {\n    if (vaultBootComplete && !isAppLocked'), 'showAccountQueue', {
            React: { useRef: (current: unknown) => ({ current }) }, useLatestCallback: (run: unknown) => run,
            transferQueue: new Proxy({}, { get: (_none, key: keyof Queue) => queue[key] }), retireTransfers, closeForAccountChange, tabsAccountRef, stopCountRef,
            invoke: () => new Promise((resolve, reject) => answers.push({ resolve, reject })), journalHydratedRef: { current: hydrated },
            journalDescriptorsRef: { current: descriptors }, entriesNotShown,
            restoreJournalEntries: (entries: string[], account: number | null) => restored.push([entries, account]),
            notify, logger: { warn: vi.fn() }, windowLocked: false, setTimeout: (run: () => void, wait: number) => later.push({ run, wait }),
            t: (key: string, params?: { count: string }) => params ? `${key} ${params.count}` : key,
        });
        const answer = (account: number | null, entries: string[] = [], over = {}) =>
            ({ account, created: account && account * 100, entries, local: 0, refused: 0, problem: null, ...over });
        const load = async (queueOf: unknown) => act(async () => { const done = show(); answers.pop()!.resolve(queueOf); await done; });
        return { show, answers, later, restored, notify, hydrated, descriptors, answer, load, retireTransfers, closeForAccountChange, tabsAccountRef, stopCountRef };
    }

    it('restores each account once, and shows no answer that came after another switch', async () => {
        const { show, answers, restored, notify, hydrated, answer, load } = await loader();
        await load(answer(ANNA, ['anna'], { refused: 2 }));
        expect(queue.account).toBe(ANNA);
        expect(notify.error.mock.calls).toEqual([['transfer.restoredQueueTitle', 'transfer.restoredRowsRefused 2']]);
        await load(answer(BRUNO, ['bruno']));
        await load(answer(ANNA, ['anna']));
        expect(restored).toEqual([[['anna'], ANNA], [['bruno'], BRUNO]]);
        expect([...hydrated]).toEqual([[ANNA, 100], [BRUNO, 200]]);

        await act(async () => {
            const late = show();
            const next = show();
            answers[1].resolve(answer(BRUNO));
            answers[0].resolve(answer(ANNA));
            await Promise.all([late, next]);
        });
        expect(queue.account).toBe(BRUNO);
    });

    it('restores the account that an import put in the place of another with its id', async () => {
        const { show, answers, restored, hydrated, answer, load, retireTransfers, closeForAccountChange, stopCountRef } = await loader();
        await load(answer(ANNA, ['before']));
        await load(answer(ANNA, ['before']));
        expect(closeForAccountChange, 'a lock and an unlock keep the tabs').not.toHaveBeenCalled();
        expect(stopCountRef.current, 'a lock and an unlock stop nothing').toBe(0);
        await change(() => { queue.addItem('of who is gone', '/g', 1, 'upload', { id: 'gone' }); queue.startTransfer('gone'); });
        await change(() => { queue.addItem('left waiting', '/w', 1, 'upload', { restored: true }); queue.addItem('staged', '/s', 1, 'upload', { staged: true }); });
        // Not read yet: nothing of the other one shows, nor is it saved for it.
        await load(answer(ANNA, [], { created: 101, problem: 'busy' }));
        expect([shown(), [...hydrated]]).toEqual([[], []]);
        await load(answer(ANNA, ['after'], { created: 101 }));
        expect(restored).toEqual([[['before'], ANNA], [['after'], ANNA]]);
        expect([...hydrated], 'the next save names the new one').toEqual([[ANNA, 101]]);
        expect(shown()).toEqual([]);
        expect(status('gone'), 'it goes on unseen').toBe('transferring');
        expect(retireTransfers.mock.calls).toEqual([[ANNA]]);
        expect(closeForAccountChange, 'its tabs, connection and log go').toHaveBeenCalledOnce();
        expect(stopCountRef.current, 'a folder still being read adds no rows').toBe(1);
        // Nobody could discard the rows that wait, and they would hold the tabs.
        expect(queue.items.map(item => item.id)).toEqual(['gone']);
        expect([queue.hasActiveTransfers, queue.canStop('transferring')], 'it can be stopped').toEqual([true, true]);
        await change(() => queue.stopAll());
        expect([queue.hasActiveTransfers, status('gone')]).toEqual([false, 'error']);
        await load(answer(ANNA, ['after'], { created: 101 }));
        expect(restored, 'once').toHaveLength(2);

        // An answer from before the import, after one from after it.
        await act(async () => {
            const both = [show(), show()];
            const [before, after] = answers.slice(-2);
            after.resolve(answer(ANNA, [], { created: 101 }));
            before.resolve(answer(ANNA, ['before']));
            await Promise.all(both);
        });
        expect([...hydrated]).toEqual([[ANNA, 101]]);
        expect(restored).toHaveLength(2);
    });

    it('retires work queued while the previous account journal was unreadable', async () => {
        const { load, answer, hydrated, closeForAccountChange, retireTransfers } = await loader();
        await load(answer(ANNA, [], { problem: 'busy' }));
        await change(() => { queue.addItem('private', '/private', 1, 'upload', { staged: true }); });
        await load(answer(ANNA, [], { problem: 'busy' }));
        expect(shown(), 'a retry on the same account keeps its work').toEqual(['private']);
        expect(hydrated.size).toBe(0);
        await load(answer(ANNA, [], { created: 101 }));
        expect(shown()).toEqual([]);
        expect([...hydrated]).toEqual([[ANNA, 101]]);
        expect(retireTransfers.mock.calls).toEqual([[ANNA]]);
        expect(closeForAccountChange).toHaveBeenCalledOnce();
    });

    it('ignores a stale journal even when the replacement account could not read its own', async () => {
        const { load, answer, show, answers, restored, hydrated } = await loader();
        await load(answer(ANNA));
        await act(async () => {
            const both = [show(), show()];
            answers[1].resolve(answer(ANNA, [], { created: 101, problem: 'busy' }));
            answers[0].resolve(answer(ANNA, ['private']));
            await Promise.all(both);
        });
        expect(restored).toEqual([[[], ANNA]]);
        expect(hydrated.size).toBe(0);
        await load(answer(ANNA, ['current'], { created: 101 }));
        expect(restored).toEqual([[[], ANNA], [['current'], ANNA]]);
    });

    it('does not close the tabs again when the account an import replaced comes back from another one', async () => {
        const { answers, later, show, answer, load, retireTransfers, closeForAccountChange, tabsAccountRef } = await loader();
        await load(answer(ANNA));
        await load(answer(BRUNO));
        tabsAccountRef.current = BRUNO;
        await act(async () => { const done = show(); answers.pop()!.reject('database is locked'); await done; });
        // The switch has closed them meanwhile, and the new account opened its own.
        tabsAccountRef.current = ANNA;
        await act(async () => { later.shift()!.run(); answers.pop()!.resolve(answer(ANNA, [], { created: 101 })); await Promise.resolve(); });
        expect(retireTransfers, 'setup: it was replaced').toHaveBeenCalledOnce();
        expect(closeForAccountChange).not.toHaveBeenCalled();
    });

    it('goes on for new work when the journal cannot be read, and never writes it', async () => {
        const { show, answers, restored, notify, hydrated, answer, load } = await loader();
        await change(() => queue.setAccount(ANNA));
        await load(answer(BRUNO, [], { problem: 'Cannot parse queue-2-200.json' }));
        expect(notify.error.mock.calls).toEqual([['transfer.restoredQueueTitle', 'Cannot parse queue-2-200.json']]);
        await change(() => { queue.addItem('of Bruno', '/b', 1, 'upload', { account: queue.rowAccount }); });
        expect(shown()).toEqual(['of Bruno']);
        expect([hydrated.size, restored.length]).toEqual([0, 0]);

        // Not even the account is known: a locked one says so by itself.
        for (const error of ['USER_LOCKED', 'Open user partitions DB: disk']) {
            await act(async () => { const done = show(); answers.pop()!.reject(error); await done; });
        }
        expect(notify.error.mock.calls.slice(1)).toEqual([['transfer.restoredQueueTitle', 'Open user partitions DB: disk']]);
        await change(() => { queue.addItem('new', '/new', 1, 'upload', { account: queue.rowAccount }); });
        expect(shown()).toEqual(['new']);

        await load(answer(BRUNO, ['bruno']));
        expect(restored, 'read at last').toEqual([[['bruno'], BRUNO]]);
        expect(shown()).toEqual(['of Bruno', 'new']);
    });

    it('reads a journal that failed again by itself, and stops at a lock or after a minute', async () => {
        const { show, answers, later, restored, notify, answer } = await loader();
        const settle = async (how: (last: (typeof answers)[number]) => void) => act(async () => { how(answers.pop()!); await Promise.resolve(); });
        void show();
        await settle(last => last.reject('database is locked'));
        later.shift()!.run();
        await settle(last => last.resolve(answer(ANNA, [], { problem: 'STORE_NOT_READY' })));
        expect(queue.account).toBe(ANNA);
        later.shift()!.run();
        await settle(last => last.resolve(answer(ANNA, ['anna'])));
        expect(restored).toEqual([[['anna'], ANNA]]);
        expect(notify.error, 'told once').toHaveBeenCalledOnce();
        expect(later).toEqual([]);

        void show();
        await settle(last => last.reject('USER_LOCKED'));
        expect(later, 'its unlock asks').toEqual([]);

        void show();
        const waits: number[] = [];
        await settle(last => last.reject('disk'));
        while (later.length > 0) {
            const { run, wait } = later.shift()!;
            waits.push(wait);
            run();
            await settle(last => last.reject('disk'));
        }
        expect(waits).toEqual([1000, 2000, 4000, 8000, 16000, 32000]);

        void show();
        await settle(last => last.reject('disk'));
        void show();
        later.shift()!.run();
        expect(answers, 'another load took over').toHaveLength(1);
    });

    it('takes the queue of a window without accounts into the first one, once', async () => {
        const { show, answers, restored, hydrated, answer, load } = await loader();
        await load(answer(null, ['early']));
        await change(() => { queue.addItem('early', '/e', 1, 'upload'); });
        // Two events in a row, as at the start of an update: only the first
        // answer says that the rows passed, and the second overtakes it.
        await act(async () => {
            const both = [show(), show()];
            answers[0].resolve(answer(ANNA, ['early'], { local: 1 }));
            answers[1].resolve(answer(ANNA, ['early']));
            await Promise.all(both);
        });
        expect(shown()).toEqual(['early']);
        expect(restored).toEqual([[['early'], null], [[], ANNA]]);
        expect([...hydrated]).toEqual([[ANNA, 100]]);
        await load(answer(null, ['early']));
        expect([...hydrated.keys()], 'an answer from before the account').toEqual([ANNA]);
    });

    // CodeRabbit on #1796: the answer that says nothing of them came first, and
    // the rows were added once more.
    it('does not add again the rows of the window when the later answer comes first', async () => {
        const { show, answers, restored, hydrated, descriptors, answer, load } = await loader();
        const entry = (id: string, name: string) => ({
            id, direction: 'upload', local_path: `/l/${name}`, remote_path: `/r/${name}`, profile_id: null,
            filename: name, size: 1, is_folder: false, status: 'pending', attempts: 0,
        }) as TransferQueueJournalEntryDto;
        const early = entry('of an earlier start', 'early');
        const twice = entry('transfer-7', 'twice');
        const hers = [entry('transfer-1', 'hers'), entry('transfer-2', 'twice')];
        await load(answer(null));
        // Same paths on two servers of a quick connect are two transfers.
        early.server = { label: 'a', target: 'of a' };
        hers.push({ ...early, id: 'transfer-3', server: { label: 'b', target: 'of b' } });
        await change(() => {
            for (const row of [early, twice]) descriptors.set(queue.addItem(row.filename, row.local_path, 1, 'upload'), row);
        });
        const entries = [...hers, early, twice] as unknown as string[];
        await act(async () => {
            const both = [show(), show()];
            answers[1].resolve(answer(ANNA, entries));
            await both[1];
            answers[0].resolve(answer(ANNA, entries, { local: 2 }));
            await both[0];
        });
        expect(shown()).toEqual(['early', 'twice']);
        expect(restored[1]).toEqual([hers, ANNA]);
        expect(restored).toHaveLength(2);
        expect([...hydrated]).toEqual([[ANNA, 100]]);
    });

    it('keeps an entry of the account when the window has a new row of the same transfer', async () => {
        const row = { direction: 'upload', local_path: '/l/a', remote_path: '/r/a', profile_id: 'p1' } as TransferQueueJournalEntryDto;
        const local = { ...row, local_path: '/l/b' };
        // The answer says which entries the window has: the new row is not among them yet.
        expect(entriesNotShown([row, local], 1, [local, row])).toEqual([row]);
    });

    it('writes each row to the journal of its own account', async () => {
        const ids = await brunoAfterAnna();
        await change(() => { queue.addItem('of Bruno', '/b', 1, 'upload', { id: 'bruno' }); });
        const fields = (filename: string): JournalDescriptorFields => ({ direction: 'upload', local_path: '/l', remote_path: '/r', profile_id: 'p', filename, size: 1, is_folder: false });
        const invoke = vi.fn(async (_command: string, _args: { account: number; created: number; entries?: { id: string }[] }) => undefined);
        let write!: () => void;
        const source = block('    journalPersistTimerRef.current = setTimeout(() => {', '    return () => {\n      if (journalPersistTimerRef');
        await compile(source, 'null', {
            setTimeout: (run: () => void) => { write = run; }, invoke, buildJournalEntries, queueItemsRef: { current: queue.items },
            journalPersistTimerRef: { current: null }, journalHydratedRef: { current: new Map([[ANNA, 100], [BRUNO, 200], [3, 300]]) },
            journalDescriptorsRef: { current: new Map([[ids.staged, fields('staged')], [ids.failed, fields('failed')], ['bruno', fields('of Bruno')]]) },
        });
        write();
        expect(invoke.mock.calls.map(([command, args]) => [command, args.account, args.created, args.entries?.map(entry => entry.id)])).toEqual([
            ['save_transfer_queue_journal_cmd', ANNA, 100, [ids.staged, ids.failed]],
            ['save_transfer_queue_journal_cmd', BRUNO, 200, ['bruno']],
            ['clear_transfer_queue_journal_cmd', 3, 300, undefined],
        ]);
    });

    /** App's Stop, over the queue of the two accounts. */
    async function stop(activeTransfer: object | null = null, paused: ((answer: string) => void) | null = null) {
        const calls: string[] = [];
        const ref = <T,>(current: T) => ({ current });
        const flags = { batchCancelledRef: ref(false), cancelLevelRef: ref(0), stopCountRef: ref(0) };
        const press = await compile(block('  const cancelTransfer = async () =>', '  // Circuit breaker: attempt reconnection'), 'cancelTransfer', {
            ...flags, stopAllCountRef: ref(0), syncPreflightPendingRef: ref(null), syncRefreshAbortRef: ref(null), loadLocalWaitersRef: ref(new Set()),
            remoteSyncRunningRef: ref(false), batchOperationPendingRef: ref(null), activeTransferRef: ref(activeTransfer), batchResumeResolverRef: ref(paused),
            syncCancelPendingRef: ref(null), setSyncPreflightPending: vi.fn(), setDeltaEligibilityPrompt: vi.fn(), setIsBatchPaused: vi.fn(),
            setBatchPauseReason: vi.fn(), setSyncCancelling: vi.fn(), setActiveTransfer: vi.fn(), dispatchTransferToast: vi.fn(),
            transferQueue: new Proxy({}, { get: (_none, key: keyof Queue) => queue[key] }),
            invoke: async (command: string) => { calls.push(command); },
        });
        return { calls, flags, press: () => act(async () => { await press(); }) };
    }

    it('stops the transfers of the account in the window, never one another account left running', async () => {
        const ids = await brunoAfterAnna();
        let waiting = '';
        await change(() => {
            waiting = queue.addItem('of Bruno', '/b', 1, 'upload');
        });
        const { calls, flags, press } = await stop();
        await press();
        await press();
        expect(calls).toEqual([]);
        expect(flags.batchCancelledRef.current).toBe(false);
        expect(flags.stopCountRef.current).toBe(2);
        expect(queue.getItemNow(waiting)).toMatchObject({ status: 'error', cancelled: true });
        expect(status(ids.running)).toBe('transferring');
        expect(status(ids.restored)).toBe('pending');
        const fields = (filename: string): JournalDescriptorFields => ({ direction: 'upload', local_path: '/l', remote_path: '/r', profile_id: 'p', filename, size: 1, is_folder: false });
        const journal = () => buildJournalEntries(queue.items.filter(item => item.account === ANNA),
            new Map([[ids.running, fields('running')], [ids.restored, fields('restored')]])).map(entry => entry.id);
        expect(journal(), 'both are still there to resume').toEqual([ids.restored, ids.running]);

        // Back on Anna, the same button stops hers.
        await change(() => queue.setAccount(ANNA));
        const hers = await stop();
        await hers.press();
        expect(hers.calls).toEqual(['stop_starting_transfers']);
        expect(status(ids.restored)).toBe('error');
        expect(status(ids.running)).toBe('transferring');
        await hers.press();
        expect(hers.calls).toEqual(['stop_starting_transfers', 'cancel_transfer']);
        expect(status(ids.running)).toBe('error');
    });

    it('stops what the account left running also while it is read again, as after an unlock', async () => {
        const ids = await brunoAfterAnna();
        await change(() => queue.setAccount(undefined));
        expect(queue.canStop('transferring'), 'Bruno has none, Anna one').toBe(false);
        const { calls, flags, press } = await stop();
        await press();
        expect(calls).toEqual([]);
        expect(status(ids.restored)).toBe('pending');

        await change(() => queue.setAccount(ANNA));
        await change(() => queue.setAccount(undefined));
        expect(queue.canStop('transferring')).toBe(true);
        await press();
        expect(calls).toEqual(['stop_starting_transfers']);
        expect(flags.batchCancelledRef.current).toBe(true);
        expect(status(ids.restored)).toBe('error');
        await press();
        expect(calls).toEqual(['stop_starting_transfers', 'cancel_transfer']);
        expect(status(ids.running)).toBe('error');
        expect(queue.canStop('transferring', 'pending')).toBe(false);
    });

    it('leaves the transfer of another account running also beside one of an account that is gone', async () => {
        const CARLA = 3;
        const start = (name: string) => { const id = queue.addItem(name, `/${name}`, 1, 'upload'); queue.startTransfer(id); return id; };
        await change(() => queue.setAccount(ANNA));
        let gone = '', ofCarla = '', waiting = '';
        await change(() => { gone = start('gone'); });
        await change(() => { queue.retireRows(ANNA); queue.setAccount(CARLA); });
        await change(() => { ofCarla = start('of Carla'); });
        await change(() => queue.setAccount(BRUNO));
        await change(() => { waiting = queue.addItem('of Bruno', '/b', 1, 'upload'); });
        const { calls, press } = await stop();
        await press();
        await press();
        expect(calls).toEqual([]);
        expect([status(gone), status(ofCarla), status(waiting)]).toEqual(['transferring', 'transferring', 'error']);

        await change(() => queue.completeTransfer(ofCarla));
        await press();
        await press();
        expect(calls).toEqual(['stop_starting_transfers', 'cancel_transfer']);
        expect(status(gone)).toBe('error');
    });

    it('stops what ran before the first account while that one is read', async () => {
        await change(() => queue.setAccount(null));
        let early = '';
        await change(() => { early = queue.addItem('early', '/e', 1, 'upload'); queue.startTransfer(early); });
        await change(() => queue.setAccount(undefined));
        expect(queue.canStop('transferring')).toBe(true);
        await change(() => queue.adoptLocalRows(ANNA));
        expect(queue.canStop('transferring'), 'taken over by the first').toBe(true);
    });

    it('ends the paused batch of the window also while a transfer of another account runs', async () => {
        await brunoAfterAnna();
        const paused = vi.fn();
        const { calls, press } = await stop(null, paused);
        await press();
        expect(paused.mock.calls).toEqual([['cancel']]);
        expect(calls).toEqual([]);
    });

    it('stops a transfer of the window that has no row', async () => {
        await brunoAfterAnna();
        const { calls, press } = await stop({ filename: 'no row' });
        await press();
        expect(calls).toEqual(['stop_starting_transfers']);
    });

    it('offers Stop and Force stop for the rows of the window alone', () => {
        expect(app).toContain("cancelLevelRef.current === 1 && transferQueue.canStop('transferring');");
        const button = block('onClick={cancelTransfer}', 'onClick={toggleSyncNavigation}');
        expect(button.match(/\bhas\w*QueueActivity\b/g)).toEqual(['hasOwnQueueActivity', 'hasOwnQueueActivity']);
        expect(app).toContain("const hasOwnQueueActivity = transferQueue.canStop('transferring', 'pending');");
    });

    it('asks whose queue it is at every account change, and shows only that account', () => {
        const wiring = block('  }, [vaultBootComplete, isAppLocked, accountLockState, showAccountQueue]);', '  // TQ-7c smart resume');
        expect(wiring).toContain('?.accountChanged) void showAccountQueue()');
        expect(app).toContain('items={transferQueue.visibleItems}');
    });

    /** The tab list of App, with its close and its account check, over a backend
     *  that has one account active. */
    async function tabs(closes = true, more: Record<string, unknown> = {}) {
        const backend = { account: ANNA, calls: [] as string[], refusals: 0, unread: 0, fail: {} as Record<string, () => Promise<never>> };
        let all: { id: string; account?: number }[] = [];
        let account: number | undefined;
        const context: Record<string, unknown> = {
            useLatestCallback: (run: unknown) => run, useCallback: (run: unknown) => run, useRef: (current: unknown) => ({ current }),
            React: { useRef: (current: unknown) => ({ current }) },
            useMemo: (run: () => unknown) => run(),
            useState: (first: unknown) => Array.isArray(first)
                ? [all, (next: unknown) => { all = typeof next === 'function' ? next(all) : next as typeof all; }]
                : [account, (next: number) => { account = next; }],
            getUnlockStatus: async () => {
                if (backend.unread-- > 0) throw new Error('database is locked');
                return { activeUserId: backend.account };
            },
            invoke: vi.fn(async (command: string, args?: { expectedGeneration?: number }) => {
                if (command.endsWith('_generation')) return command.startsWith('provider') ? 7 : 3;
                backend.calls.push(`${command} ${args?.expectedGeneration ?? ''} tabs:${all.length}`);
                if (command === 'provider_disconnect' && backend.refusals-- > 0) throw new Error('Transfer still in progress; connection or overlay was not changed');
                await backend.fail[command]?.();
            }),
            backendReplacementSeqRef: { current: 4 }, remoteConnectPhaseVersionRef: { current: 1 }, remoteConnectPhaseRef: { current: 'connect' },
            providerCapsVersionRef: { current: 0 }, fileClipboardRef: { current: {} }, overlayReloadedVaultRef: { current: 'v' },
            closeUniversalPreview: vi.fn(), contextMenu: { hide: vi.fn() }, leaveQuestion: null, overwriteDialog: { resolve: vi.fn() },
            overlayUnlockInFlightRef: { current: true }, devToolsDirtyRef: { current: true }, closeSettings: vi.fn(), INITIAL_SCANNING_STATE: {},
            supersedeOlderConnects: vi.fn(), takeOverActiveSession: vi.fn(), forgetSiteSession: vi.fn(), closeAeroSyncForTornDownSession: vi.fn(),
            dispatchTransferToast: vi.fn(), activityLog: { clear: vi.fn() }, logger: { warn: vi.fn() }, aeroVaultOverlaySession: null,
            confirmDialog: { onCancel: vi.fn() }, deltaEligibilityPrompt: null, gitHubSyncWarning: null, hostKeyDialog: { resolve: vi.fn() }, folderOverwriteDialog: {},
            gitHubCommitDialog: null, batchResumeResolverRef: { current: null }, ...more,
        };
        const list = block('  const [tabsAccount, setTabsAccount]', '  const [activeSessionId, setActiveSessionId]');
        const close = block('  const closeForAccountChange = useLatestCallback', '  // Asks which account is in the window');
        const follow = block('  const accountAskRef =', '  React.useEffect(() => {\n    if (vaultBootComplete && !isAppLocked && accountLockState === \'ready\') void followAccount');
        const setters = new Set(close.match(/\bset[A-Z]\w+/g));
        for (const name of setters) if (!['setAllSessions', 'setTabsAccount'].includes(name)) context[name] = vi.fn();
        const page = await compile(`${list}\n${closes ? close : 'const closeForAccountChange = async () => undefined;'}\n${follow}`, '{ setSessions, followAccount }', context);
        const shownTabs = async () => (await compile(list, 'sessions', context) as { id: string }[]).map(tab => tab.id);
        const open = (id: string, connectedAt: number) => page.setSessions((prev: object[]) => [...prev, { id, connectedAt }]);
        return { backend, context, page, open, shownTabs, held: () => all.map(tab => tab.id) };
    }

    it('closes the tabs of an account, then its connection, when another one comes in', async () => {
        const { backend, context, page, open, held } = await tabs();
        await page.followAccount();
        open('of Anna', 4);
        await page.followAccount();
        expect(held(), 'a lock and an unlock of the same account keep its tabs').toEqual(['of Anna']);
        expect(backend.calls).toEqual([]);

        backend.account = BRUNO;
        backend.refusals = 1;
        await page.followAccount();
        expect(held()).toEqual([]);
        expect(context.setConnectionParams).toHaveBeenCalledWith({ server: '', username: '', password: '' });
        expect((context.activityLog as { clear: () => void }).clear).toHaveBeenCalledOnce();
        expect(context.setWindowMount).toHaveBeenCalledOnce();
        expect(context.closeUniversalPreview, 'a file of Anna open in the preview').toHaveBeenCalledOnce();
        expect((context.overwriteDialog as { resolve: () => void }).resolve).toHaveBeenCalledWith({ action: 'cancel', applyToAll: false });
        // The page went first, and only the connection of then is ended, asked
        // again when a running transfer held it.
        expect([...backend.calls].sort()).toEqual(['disconnect_ftp 3 tabs:0', 'provider_disconnect 7 tabs:0', 'provider_disconnect 7 tabs:0']);

        open('late, of Anna', 4);
        open('of Bruno', 5);
        expect(held()).toEqual(['of Bruno']);
    });

    it('closes nothing while the account cannot be read, and asks until it knows', async () => {
        vi.useFakeTimers();
        try {
            const { backend, context, page, open, held } = await tabs();
            await page.followAccount();
            open('of Anna', 4);
            const ask = async (unread: number) => {
                backend.unread = unread;
                const asked = page.followAccount();
                await vi.advanceTimersByTimeAsync(0);
                expect(held()).toEqual(['of Anna']);
                expect(context.setWindowMount, 'the editors with their unsaved edits').not.toHaveBeenCalled();
                expect(backend.calls).toEqual([]);
                await vi.advanceTimersByTimeAsync(60_000);
                await asked;
            };
            await ask(3);
            expect(held(), 'it was the same account').toEqual(['of Anna']);
            backend.account = BRUNO;
            await ask(3);
            expect(held(), 'it was another one').toEqual([]);
            expect(backend.calls).toHaveLength(2);
        } finally {
            vi.useRealTimers();
        }
    });

    it.each([
        ['waits for a running transfer', () => new Promise<never>(() => undefined)],
        ['fails', () => Promise.reject(new Error('backend failure'))],
    ])('closes everything else when one closing %s', async (_how, fail) => {
        const commands = ['provider_disconnect', 'disconnect_ftp', 'aerovault_overlay_lock'];
        for (const stuck of commands) {
            const { backend, page } = await tabs(true, { aeroVaultOverlaySession: { sessionId: 'vault' } });
            await page.followAccount();
            backend.fail[stuck] = fail;
            backend.account = BRUNO;
            void page.followAccount();
            await vi.waitFor(() => expect(backend.calls.map(call => call.split(' ')[0]).sort(), `${stuck} stuck`).toEqual([...commands].sort()));
        }
    });

    it('asks again for the FTP connection a running transfer holds', async () => {
        const { backend, page } = await tabs();
        await page.followAccount();
        let held = 2;
        backend.fail.disconnect_ftp = async () => { if (held-- > 0) throw new Error('Transfer still in progress'); return undefined as never; };
        backend.account = BRUNO;
        await page.followAccount();
        expect(backend.calls.filter(call => call.startsWith('disconnect_ftp'))).toHaveLength(3);
    });

    it('answers the commit message question of the account that left, so the next batch runs', async () => {
        let dialog: { onCancel: () => void } | null = null;
        const ask = await compile(block('  const requestGitHubBatchCommitMessage = ', '  useEffect(() => {\n    const protocol = getActiveProviderProtocol'), 'requestGitHubBatchCommitMessage', {
            useCallback: (run: unknown) => run, gitHubRepoInfo: { writeModeKind: 'direct', branch: 'main' },
            setGitHubCommitDialog: (next: typeof dialog) => { dialog = next; },
        });
        const latch = await compile(block('  const withBatchLatch = ', '  // Issue #591: every GUI entry point'), 'withBatchLatch', {
            batchOpInFlightRef: { current: false }, batchOperationPendingRef: { current: null }, batchGenerationRef: { current: 0 },
            withTransferRun: async (run: () => unknown) => run(),
        });
        const upload = latch(async () => (await ask([], 'upload')) ?? 'no message');
        const next = latch(async () => 'ran');
        const first = upload();
        await vi.waitFor(() => expect(dialog, 'setup: the question is open').not.toBeNull());
        expect(await next(), 'setup: it holds the next batch').toBeUndefined();

        const { backend, page } = await tabs(true, { gitHubCommitDialog: dialog });
        await page.followAccount();
        backend.account = BRUNO;
        await page.followAccount();
        expect(await first).toBe('no message');
        expect(await next()).toBe('ran');
    });

    it('ends the pause of a batch with its account, which keeps the files left', async () => {
        const ids: string[] = [];
        await change(() => queue.setAccount(ANNA));
        await change(() => { for (const name of ['sent', 'second', 'third']) ids.push(queue.addItem(name, `/${name}`, 1, 'upload')); });
        await change(() => queue.completeTransfer(ids[0]));
        const resolver: { current: ((answer: string) => void) | null } = { current: null };
        const context = {
            React: { useRef: (current: unknown) => ({ current }) }, batchResumeResolverRef: resolver, tabsAccountRef: { current: ANNA },
            transferQueue: new Proxy({}, { get: (_none, key: keyof Queue) => queue[key] }), t: (key: string) => key,
            notify: { error: vi.fn(), warning: vi.fn() }, setIsBatchPaused: vi.fn(), setBatchPauseReason: vi.fn(),
            liveConnectionParams: { protocol: 'ftp' }, usesProviderApi: () => false, circuitBreaker: { reset: vi.fn() }, invoke: vi.fn(async () => undefined),
        };
        const pause = await compile(block('  const batchResumeAttemptsRef =', '  // Retry all failed items in queue'), '{ waitForBatchResume, endPausedBatch, resumeBatch }', context);
        const rows = ids.map(id => ({ id }));

        const resumed = pause.waitForBatchResume(1, { account: ANNA });
        await pause.resumeBatch();
        expect(pause.endPausedBatch(await resumed, rows, 1), 'setup: Resume goes on').toBe(false);

        const paused = pause.waitForBatchResume(1, { account: ANNA });
        const { backend, page } = await tabs(true, { batchResumeResolverRef: resolver });
        await page.followAccount();
        // Pressed just before the account changed: the connection is still checked.
        context.circuitBreaker.reset.mockClear();
        let checked = () => undefined as void;
        context.invoke.mockImplementationOnce(() => new Promise(resolve => { checked = () => resolve(undefined); }));
        const pressed = pause.resumeBatch();
        backend.account = BRUNO;
        await change(() => queue.setAccount(BRUNO));
        await page.followAccount();
        checked();
        await pressed;
        expect(context.circuitBreaker.reset).not.toHaveBeenCalled();
        expect(resolver.current, 'no pause left to resume').toBeNull();
        expect(context.setIsBatchPaused).toHaveBeenLastCalledWith(false);
        const answer = await paused;
        await change(() => { expect(pause.endPausedBatch(answer, rows, 1)).toBe(true); });

        // The batch reaches its pause only now, with Bruno in the window.
        context.tabsAccountRef.current = BRUNO;
        context.setIsBatchPaused.mockClear();
        expect(await pause.waitForBatchResume(2, { account: ANNA })).toBe('leave');
        expect(context.setIsBatchPaused).not.toHaveBeenCalled();

        await change(() => queue.setAccount(ANNA));
        expect(status(ids[0])).toBe('completed');
        await change(() => { expect(queue.retryAllFailed(() => true), 'not cancelled').toEqual(ids.slice(1)); });

        await change(() => { pause.endPausedBatch('cancel', rows, 1); });
        await change(() => { expect(queue.retryAllFailed(() => true), 'the Cancel of the user').toEqual([]); });
        expect(app.match(/if \(endPausedBatch\(await waitForBatchResume\(i, queuedTarget\), queueItems, i\)\) break;/g)).toHaveLength(6);
        expect(app.match(/waitForBatchResume\(/g)).toHaveLength(6);
    });

    it('does not reopen a tab of another account that was left open', async () => {
        const { backend, context, page, open, held } = await tabs(false);
        await page.followAccount();
        open('of Anna', 4);
        backend.account = BRUNO;
        await page.followAccount();
        open('of Bruno', 4);
        expect(held(), 'setup: nothing closed the tab').toEqual(['of Anna', 'of Bruno']);
        const list = block('  const [tabsAccount, setTabsAccount]', '  const [activeSessionId, setActiveSessionId]');
        const switchTo = await compile(`${list}\n${block('  const switchSession = async (', '    // Once the switch has started replacing the backend')}\n return true; };`, 'switchSession', {
            ...context, activeSessionId: null, showRemotePanel: true, ConnectScope: class { assert() { return undefined; } },
        });
        expect(await switchTo('of Bruno')).toBe(true);
        expect(await switchTo('of Anna')).toBe(false);
    });

    it('asks before a switch or a menu lock that would lose unsaved edits, and never delays the lock shortcut', async () => {
        const asked = (command: string) => bridge.invoke.mock.calls.filter(([name]) => name === command).length;
        bridge.invoke.mockReset().mockImplementation(async (command: string) => {
            if (command === 'user_partitions_list_users') return [{ id: ANNA, name: 'Anna', isActive: true, sortOrder: 0 }, { id: BRUNO, name: 'Bruno', sortOrder: 1 }];
            if (command.startsWith('user_partitions_unlock')) return { activeUserId: ANNA, isUnlocked: true };
        });
        const unsaved = { current: true };
        const context: Record<string, unknown> = {
            useState, useEffect, useRef, useLatestCallback, useLockNow, LEAVE_ACCOUNT_EVENT,
            previewDirtyRef: { current: false }, devToolsDirtyRef: unsaved, formsDirtyRef: { current: () => false },
            isAppLocked: false, vaultBootComplete: true, accountLockState: 'ready', masterPasswordSet: false, setIsAppLocked: vi.fn(),
        };
        const use = await build(block('  const [leaveQuestion, setLeaveQuestion]', '  // === Core hooks (must be'), '{ leaveQuestion, lockFromWindow }', Object.keys(context));
        const App = () => {
            const { leaveQuestion, lockFromWindow } = use(...Object.values(context));
            return createElement('div', null,
                createElement(UserDropdown, { lockBusy: false, onLockAccount: () => lockFromWindow('account' satisfies LockScope) }),
                leaveQuestion && createElement(GuardedCloseConfirm, { kind: 'dirty', onKeep: () => leaveQuestion.answer(false), onConfirm: () => leaveQuestion.answer(true) }));
        };
        const host = document.body.appendChild(document.createElement('div'));
        const window_ = createRoot(host);
        const press = (text: string) => act(async () => {
            const button = [...host.querySelectorAll('button')].find(one => one.textContent?.includes(text));
            if (!button) throw new Error(`setup: no button ${text}`);
            button.click();
        });
        const shortcut = () => act(async () => {
            window.dispatchEvent(new KeyboardEvent('keydown', { code: 'KeyK', key: 'K', ctrlKey: true, altKey: true, shiftKey: true, cancelable: true }));
        });
        try {
            await act(async () => window_.render(createElement(App)));
            await press('Anna');
            await press('manageUsers.dropdown.lock');
            expect(asked('user_partitions_lock_session'), 'the menu asks first').toBe(0);
            await press('modalGuard.keepEditing');
            expect(asked('user_partitions_lock_session'), 'Keep editing locks nothing').toBe(0);
            await press('Bruno');
            expect(asked('user_partitions_unlock_user'), 'a switch asks first').toBe(0);
            await press('modalGuard.keepEditing');
            expect(asked('user_partitions_lock_session') + asked('user_partitions_unlock_user')).toBe(0);

            await press('Bruno');
            await press('modalGuard.discardAndClose');
            expect(asked('user_partitions_unlock_user')).toBe(1);
            await press('Anna');
            await press('Bruno');
            expect(host.textContent, 'setup: the question is open').toContain('modalGuard.dirtyBody');
            await shortcut();
            expect(asked('user_partitions_lock_session'), 'the shortcut locks at once').toBe(1);
            context.accountLockState = 'needed';
            await act(async () => window_.render(createElement(App)));
            context.accountLockState = 'ready';
            await act(async () => window_.render(createElement(App)));
            expect(host.textContent, 'not asked again after the unlock').not.toContain('modalGuard.dirtyBody');

            unsaved.current = false;
            await press('Bruno');
            expect(host.textContent).not.toContain('modalGuard.dirtyBody');
            expect(asked('user_partitions_unlock_user'), 'nothing to lose, nothing to ask').toBe(2);
        } finally {
            await act(async () => window_.unmount());
            host.remove();
        }
        expect(app).toContain("onLockApp={() => { void lockFromWindow('vault'); }}");
        expect(app).toContain("onLockAccount={() => lockFromWindow('account')}");
    });

    it('mounts anew for the next account the terminals, with their sessions, and the servers screen, with the passwords of its drafts', () => {
        expect(app).toMatch(/<DevToolsV2\s+key=\{windowMount\}/);
        expect(app).toMatch(/<IntroHub\s+visible=\{showConnectionScreen\}\s+key=\{windowMount\}/);
    });
});
