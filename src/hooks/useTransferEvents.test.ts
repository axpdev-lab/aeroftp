// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { useTransferEvents } from './useTransferEvents';
import { updateTransferStatus } from '../components/transferQueueActions';
import type { TransferItem } from '../components/TransferQueue';
import { fixture } from '../utils/testFixtures/appTransferWiring';

const listeners = vi.hoisted(() => new Map<string, (event: { payload: unknown }) => void>());
vi.mock('@tauri-apps/api/event', () => ({
    listen: (name: string, handler: (event: { payload: unknown }) => void) => {
        listeners.set(name, handler);
        return Promise.resolve(() => undefined);
    },
}));
// The toast states the hook dispatches, for the lane checks.
const toastStates = vi.hoisted(() => [] as Array<{ lanes?: Array<{ id: string; state: string }> } | null>);
vi.mock('../components/Transfer/TransferToastContainer', () => ({
    dispatchTransferToast: (state: { lanes?: Array<{ id: string; state: string }> } | null) => { toastStates.push(state); },
}));

type Options = Parameters<typeof useTransferEvents>[0];

const queueWith = (row: { id: string; filename: string; status: string }) => ({
    items: [{ path: '', size: 0, type: 'upload', ...row }],
    markAsFolder: vi.fn(),
    startTransfer: vi.fn(),
    setProgress: vi.fn(),
});

let root: Root;
let host: HTMLDivElement;

const mount = async (transferQueue: ReturnType<typeof queueWith>, overrides: Partial<Options> = {}) => {
    const options = {
        t: (key: string) => key,
        activityLog: { updateEntry: vi.fn() },
        humanLog: { logStart: () => 'log', logRaw: () => 'log' },
        transferQueue,
        notify: { success: () => null, error: () => null, errorToastOnly: () => null, info: () => null, warning: () => null },
        setActiveTransfer: () => undefined,
        loadRemoteFiles: () => undefined,
        loadLocalFiles: () => undefined,
        currentLocalPath: '/home/u/work',
        currentRemotePath: '/srv/data',
        ...overrides,
    } as unknown as Options;
    let controls!: ReturnType<typeof useTransferEvents>;
    const Probe = () => {
        controls = useTransferEvents(options);
        return null;
    };
    await act(async () => root.render(createElement(Probe)));
    return { ...options, controls };
};

const emit = async (payload: Record<string, unknown>) => {
    await act(async () => listeners.get('transfer_event')!({ payload }));
};

beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    listeners.clear();
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
});
afterEach(async () => {
    await act(async () => root.unmount());
    host.remove();
});

describe('useTransferEvents start event', () => {
    it('attaches a single-file start to its row and keeps it a file row', async () => {
        // An upload, a download or an AeroSync file creates its row first,
        // then the backend start finds it by name (#364).
        const queue = queueWith({ id: 'q1', filename: 'b.txt', status: 'transferring' });
        await mount(queue);
        await emit({ event_type: 'start', transfer_id: 'pul-1', filename: 'b.txt', direction: 'upload' });
        await emit({
            event_type: 'progress',
            transfer_id: 'pul-1',
            filename: 'b.txt',
            direction: 'upload',
            progress: { transfer_id: 'pul-1', filename: 'b.txt', transferred: 400, total: 1000, percentage: 40, speed_bps: 1000, eta_seconds: 1, direction: 'upload' },
        });
        expect(queue.setProgress).toHaveBeenCalledWith('q1', 40, 1000);
        expect(queue.markAsFolder).not.toHaveBeenCalled();
    });

    it('still turns the row of a folder transfer into a folder row', async () => {
        const queue = queueWith({ id: 'q1', filename: 'docs', status: 'transferring' });
        await mount(queue);
        await emit({ event_type: 'start', transfer_id: 'ul-folder-1', filename: 'docs', direction: 'upload' });
        expect(queue.markAsFolder).toHaveBeenCalledWith('q1');
    });
});

describe('cross-profile terminal events', () => {
    it.each([
        ['error', 'error'],
        ['cancelled', 'error'],
        ['complete', 'success'],
    ])('closes the activity on %s and forgets the transfer mapping', async (eventType, status) => {
        const queue = queueWith({ id: 'q1', filename: 'docs', status: 'pending' });
        const options = await mount(queue);
        const transfer = { transfer_id: 'cross-1', filename: '2 files', direction: 'cross-profile' };
        await emit({ ...transfer, event_type: 'start', message: 'source -> destination' });
        expect(options.activityLog.updateEntry).not.toHaveBeenCalled();

        await emit({
            ...transfer, event_type: eventType, message: 'terminal outcome',
            progress: {
                ...transfer, filename: '', transferred: 2, total: 2,
                percentage: 100, speed_bps: 0, eta_seconds: 0, total_files: 2,
            },
        });
        expect(options.activityLog.updateEntry).toHaveBeenCalledExactlyOnceWith('log', {
            status, message: 'terminal outcome',
        });
        // A late duplicate must not update an activity belonging to a later run.
        await emit({ ...transfer, event_type: 'complete' });
        expect(options.activityLog.updateEntry).toHaveBeenCalledTimes(1);
        expect(queue.startTransfer).not.toHaveBeenCalled();
    });

    it.each([0, 1])('marks a completed batch with %i of 2 successful/skipped files as failed', async (transferred) => {
        const queue = queueWith({ id: 'q1', filename: 'docs', status: 'pending' });
        const options = await mount(queue);
        const transfer = { transfer_id: 'cross-partial', filename: '2 files', direction: 'cross-profile' };
        await emit({ ...transfer, event_type: 'start', message: 'source -> destination' });
        await emit({ ...transfer, event_type: 'file_error', message: 'file failed after retries' });
        expect(options.activityLog.updateEntry).not.toHaveBeenCalled();
        await emit({
            ...transfer, event_type: 'complete', filename: `${transferred} transferred, 0 skipped, ${2 - transferred} failed`,
            progress: {
                ...transfer, filename: '', transferred, total: 2,
                percentage: 100, speed_bps: 0, eta_seconds: 0, total_files: 2,
            },
        });
        expect(options.activityLog.updateEntry).toHaveBeenCalledExactlyOnceWith('log', { status: 'error', message: '' });
        await emit({ ...transfer, event_type: 'complete' });
        expect(options.activityLog.updateEntry).toHaveBeenCalledTimes(1);
    });
});

// #1633: a server-side copy shows the floating card. The backend counts
// objects when the provider walks them (S3 folders) and sends nothing between
// start and end otherwise; a progress of total 0 withdraws the count.
describe('server-copy events', () => {
    type CardSummary = { transfer_id: string; transferred: number; total: number; total_files?: number; direction: string; path?: string };
    const summaries = () => toastStates
        .map((state) => (state as { summary?: CardSummary } | null)?.summary ?? null);
    const lastSummary = () => summaries()[summaries().length - 1];
    const copy = { transfer_id: 'server-copy-1', filename: 'docs', direction: 'server-copy', path: '/bucket/docs' };
    const progress = (transferred: number, total: number) => ({
        ...copy, event_type: 'progress',
        progress: {
            transfer_id: copy.transfer_id, filename: 'docs', transferred, total,
            percentage: total ? Math.round((transferred * 100) / total) : 0,
            speed_bps: 0, eta_seconds: 0, direction: 'server-copy', total_files: total, path: '/bucket/docs',
        },
    });

    beforeEach(() => { toastStates.length = 0; });

    it('opens an indeterminate card on start and logs the copy', async () => {
        const logRaw = vi.fn(() => 'copy-log');
        const options = await mount(queueWith({ id: 'q1', filename: 'x', status: 'pending' }));
        (options.humanLog as unknown as { logRaw: typeof logRaw }).logRaw = logRaw;
        await emit({ ...copy, event_type: 'start', message: '/bucket/docs -> /bucket/backup/docs' });
        expect(logRaw).toHaveBeenCalledWith('activity.servercopy_start', 'INFO',
            { source: '/bucket/docs', dest: '/bucket/backup/docs' }, 'running');
        expect(lastSummary()).toMatchObject({ direction: 'server-copy', total: 0, transferred: 0 });
        expect(lastSummary()?.total_files).toBeUndefined();
        expect(options.transferQueue.startTransfer).not.toHaveBeenCalled();
    });

    it('counts objects, then withdraws the count when it falls to 0', async () => {
        await mount(queueWith({ id: 'q1', filename: 'x', status: 'pending' }));
        await emit({ ...copy, event_type: 'start', message: 'a -> b' });
        await emit(progress(3, 10));
        expect(lastSummary()).toMatchObject({ transferred: 3, total: 10, total_files: 10, path: '/bucket/docs' });
        await emit(progress(0, 0));
        expect(lastSummary()).toMatchObject({ transferred: 0, total: 0 });
        expect(lastSummary()?.total_files).toBeUndefined();
    });

    it.each([
        ['complete', 'success', '/bucket/docs -> b: '],
        ['cancelled', 'cancelled', ''],
        ['error', 'error', '/bucket/docs -> b: '],
    ])('closes the card and the activity on %s, saying which copy ended', async (eventType, status, named) => {
        const options = await mount(queueWith({ id: 'q1', filename: 'x', status: 'pending' }));
        await emit({ ...copy, event_type: 'start', message: '/bucket/docs -> b' });
        await emit(progress(2, 10));
        await emit({ ...copy, event_type: eventType, message: 'Copy of a stopped after 2 of 10 objects' });
        expect(toastStates[toastStates.length - 1]).toBeNull();
        // The count of the progress updated the running entry; the terminal
        // event closes it once.
        const closing = () => vi.mocked(options.activityLog.updateEntry).mock.calls.filter(([, update]) => 'status' in update);
        expect(closing()).toEqual([['log', { status, message: `${named}Copy of a stopped after 2 of 10 objects` }, 'INFO']]);
        // A late duplicate updates nothing.
        const calls = vi.mocked(options.activityLog.updateEntry).mock.calls.length;
        await emit({ ...copy, event_type: 'complete' });
        expect(options.activityLog.updateEntry).toHaveBeenCalledTimes(calls);
    });

    // CodeRabbit on #1752: the start message is `<from> -> <to>`, and either
    // name can hold " -> " itself: the destination is what follows the exact
    // source the event names in `path`, never a split on the delimiter.
    it('keeps a " -> " inside the source and the destination names', async () => {
        const logRaw = vi.fn(() => 'copy-log');
        const options = await mount(queueWith({ id: 'q1', filename: 'x', status: 'pending' }));
        (options.humanLog as unknown as { logRaw: typeof logRaw }).logRaw = logRaw;
        await emit({ ...copy, path: '/bucket/a -> b', event_type: 'start', message: '/bucket/a -> b -> /backup/a -> b' });
        expect(logRaw).toHaveBeenCalledWith('activity.servercopy_start', 'INFO',
            { source: '/bucket/a -> b', dest: '/backup/a -> b' }, 'running');
    });

    // CodeRabbit on #1752: an ordinary transfer shared the card's owner, so
    // its start took the card and its completion cleared it while the copy
    // still ran. The copy keeps the card until its own terminal event.
    it('keeps the card on the copy while a download starts, runs and ends', async () => {
        const active = vi.fn();
        await mount(queueWith({ id: 'q1', filename: 'x', status: 'pending' }), { setActiveTransfer: active } as Partial<Options>);
        await emit({ ...copy, event_type: 'start', message: '/bucket/docs -> /backup/docs' });
        await emit(progress(3, 10));
        const download = { transfer_id: 'dl-1', filename: 'big.iso', direction: 'download', path: '/home/u/work/big.iso' };
        await emit({ ...download, event_type: 'start' });
        await emit({
            ...download, event_type: 'progress',
            progress: { transfer_id: 'dl-1', filename: 'big.iso', transferred: 10, total: 100, percentage: 10, speed_bps: 5, eta_seconds: 18, direction: 'download' },
        });
        expect(lastSummary()).toMatchObject({ transfer_id: copy.transfer_id, transferred: 3, total: 10 });
        vi.useFakeTimers();
        try {
            await emit({ ...download, event_type: 'complete', message: 'Downloaded big.iso' });
            // The download's delayed card cleanup runs while the copy runs.
            await act(async () => { vi.advanceTimersByTime(600); });
        } finally {
            vi.useRealTimers();
        }
        expect(toastStates[toastStates.length - 1]).not.toBeNull();
        expect(active).not.toHaveBeenLastCalledWith(null);
        await emit(progress(4, 10));
        expect(lastSummary()).toMatchObject({ transfer_id: copy.transfer_id, transferred: 4, total: 10 });
        expect(active).toHaveBeenLastCalledWith(expect.objectContaining({ transfer_id: copy.transfer_id, transferred: 4 }));
        await emit({ ...copy, event_type: 'complete', message: 'Copied 10 of 10 objects server-side' });
        expect(toastStates[toastStates.length - 1]).toBeNull();
        expect(active).toHaveBeenLastCalledWith(null);
    });

    it('gives the card back to a download still running when the copy ends', async () => {
        await mount(queueWith({ id: 'q1', filename: 'x', status: 'pending' }));
        await emit({ ...copy, event_type: 'start', message: '/bucket/docs -> /backup/docs' });
        const download = { transfer_id: 'dl-2', filename: 'big.iso', direction: 'download', path: '/home/u/work/big.iso' };
        await emit({ ...download, event_type: 'start' });
        expect(lastSummary()).toMatchObject({ transfer_id: copy.transfer_id });
        await emit({ ...copy, event_type: 'complete', message: 'Copied server-side' });
        expect(lastSummary()).toMatchObject({ transfer_id: 'dl-2', direction: 'download' });
    });

    // CodeRabbit on #1752: the object count reached the card only, and the
    // Activity Log kept its first line until the end. The running entry
    // follows the count, and loses it when the count is withdrawn.
    it('updates the running Activity Log entry with the count, then drops it', async () => {
        const t = (key: string, params?: Record<string, string | number>) => (params ? `${key} ${JSON.stringify(params)}` : key);
        const options = await mount(queueWith({ id: 'q1', filename: 'x', status: 'pending' }), { t } as Partial<Options>);
        await emit({ ...copy, event_type: 'start', message: '/bucket/docs -> /backup/docs' });
        const updates = () => vi.mocked(options.activityLog.updateEntry).mock.calls;
        await emit(progress(3, 10));
        expect(updates()).toEqual([['log', {
            message: t('activity.servercopy_progress', { source: '/bucket/docs', dest: '/backup/docs', done: 3, total: 10 }),
        }]]);
        // The same count again changes nothing.
        await emit(progress(3, 10));
        expect(updates()).toHaveLength(1);
        await emit(progress(4, 10));
        expect(updates()[1]).toEqual(['log', {
            message: t('activity.servercopy_progress', { source: '/bucket/docs', dest: '/backup/docs', done: 4, total: 10 }),
        }]);
        await emit(progress(0, 0));
        expect(updates()[2]).toEqual(['log', {
            message: t('activity.servercopy_start', { source: '/bucket/docs', dest: '/backup/docs' }),
        }]);
        expect(updates()).toHaveLength(3);
    });

    // CodeRabbit on #1752: a copy the server cannot run goes on through this
    // computer, so its running entry must not say it runs on the server.
    it('words the running entry without claiming the copy runs on the server', async () => {
        const en = (await import('../i18n/locales/en.json')).default.translations as unknown as Record<string, Record<string, string>>;
        const t = (key: string, params: Record<string, string | number> = {}) => {
            const [group, name] = key.split('.');
            return en[group][name].replace(/\{(\w+)\}/g, (_, token: string) => String(params[token]));
        };
        const entries: string[] = [];
        const options = await mount(queueWith({ id: 'q1', filename: 'x', status: 'pending' }), {
            t,
            humanLog: { logStart: () => 'log', logRaw: (key: string, _type: string, params: Record<string, string>) => { entries.push(t(key, params)); return 'log'; } },
        } as unknown as Partial<Options>);
        await emit({ ...copy, event_type: 'start', message: '/bucket/docs -> /backup/docs' });
        await emit(progress(3, 10));
        // The count is withdrawn: the copy went on through this computer.
        await emit(progress(0, 0));
        const running = [...entries, ...vi.mocked(options.activityLog.updateEntry).mock.calls.map(([, update]) => update.message!)];
        expect(running).toEqual([
            '[Remote copy] Copying /bucket/docs to /backup/docs',
            '[Remote copy] Copying /bucket/docs to /backup/docs (objects: 3/10)',
            '[Remote copy] Copying /bucket/docs to /backup/docs',
        ]);
        for (const line of running) expect(line).not.toMatch(/server/i);
    });

    // CodeRabbit on #1752: two pastes can run at once, and a later start takes
    // the card. The copy that lost the card still updates its own running
    // entry, and a progress after its terminal event changes nothing.
    it('updates each running copy\'s own entry whichever copy owns the card', async () => {
        const t = (key: string, params?: Record<string, string | number>) => (params ? `${key} ${JSON.stringify(params)}` : key);
        const options = await mount(queueWith({ id: 'q1', filename: 'x', status: 'pending' }), {
            t,
            humanLog: { logStart: () => 'log', logRaw: (_key: string, _type: string, params: Record<string, string>) => `log ${params.source}` },
        } as unknown as Partial<Options>);
        const copyB = { transfer_id: 'server-copy-2', filename: 'pics', direction: 'server-copy', path: '/bucket/pics' };
        await emit({ ...copy, event_type: 'start', message: '/bucket/docs -> /backup/docs' });
        await emit({ ...copyB, event_type: 'start', message: '/bucket/pics -> /backup/pics' });
        expect(lastSummary()).toMatchObject({ transfer_id: copyB.transfer_id });
        const updates = () => vi.mocked(options.activityLog.updateEntry).mock.calls;
        await emit(progress(3, 10));
        expect(updates()).toEqual([['log /bucket/docs', {
            message: t('activity.servercopy_progress', { source: '/bucket/docs', dest: '/backup/docs', done: 3, total: 10 }),
        }]]);
        // The card stays on the copy that owns it.
        expect(lastSummary()).toMatchObject({ transfer_id: copyB.transfer_id, transferred: 0, total: 0 });
        await emit({ ...copy, event_type: 'complete', message: 'Copied 10 of 10 objects' });
        expect(updates()[1]).toEqual(['log /bucket/docs', { status: 'success', message: '/bucket/docs -> /backup/docs: Copied 10 of 10 objects' }, 'INFO']);
        // A progress of A after its terminal event leaves its closed entry.
        await emit(progress(7, 10));
        expect(updates()).toHaveLength(2);
        expect(updates().every(([id]) => id === 'log /bucket/docs')).toBe(true);
        expect(lastSummary()).toMatchObject({ transfer_id: copyB.transfer_id, transferred: 0, total: 0 });
    });

    // Greptile on #1752: a second copy took the card, and its end cleared the
    // card (and its Stop) while the first copy still ran.
    it('gives the card back to a copy still running when a later one ends', async () => {
        const active = vi.fn();
        await mount(queueWith({ id: 'q1', filename: 'x', status: 'pending' }), { setActiveTransfer: active } as Partial<Options>);
        const copyB = { transfer_id: 'server-copy-2', filename: 'pics', direction: 'server-copy', path: '/bucket/pics' };
        await emit({ ...copy, event_type: 'start', message: '/bucket/docs -> /backup/docs' });
        await emit({ ...copyB, event_type: 'start', message: '/bucket/pics -> /backup/pics' });
        // The count of the copy without the card is not lost.
        await emit(progress(3, 10));
        await emit({ ...copyB, event_type: 'complete', message: 'Copied server-side' });
        expect(lastSummary()).toMatchObject({ transfer_id: copy.transfer_id, transferred: 3, total: 10, path: '/bucket/docs' });
        expect(active).toHaveBeenLastCalledWith(expect.objectContaining({ transfer_id: copy.transfer_id }));
        await emit(progress(4, 10));
        expect(lastSummary()).toMatchObject({ transfer_id: copy.transfer_id, transferred: 4 });
        await emit({ ...copy, event_type: 'complete', message: 'Copied 10 of 10 objects server-side' });
        expect(toastStates[toastStates.length - 1]).toBeNull();
        expect(active).toHaveBeenLastCalledWith(null);
    });

    // Greptile on #1752: names and messages reached the Activity Log raw.
    it('redacts credential parameters in every line of the Activity Log', async () => {
        const logRaw = vi.fn((_key: string, _type: string, _params: Record<string, string>) => 'copy-log');
        const t = (key: string, params?: Record<string, string | number>) => (params ? `${key} ${JSON.stringify(params)}` : key);
        const options = await mount(queueWith({ id: 'q1', filename: 'x', status: 'pending' }), { t } as Partial<Options>);
        (options.humanLog as unknown as { logRaw: typeof logRaw }).logRaw = logRaw;
        const from = '/bucket/a?sig=FROMSECRET';
        await emit({ ...copy, path: from, event_type: 'start', message: `${from} -> /backup/a?sig=TOSECRET` });
        await emit(progress(1, 2));
        await emit({ ...copy, path: from, event_type: 'error', message: 'Failed to copy: https://h/x?token=MSGSECRET' });
        expect(logRaw.mock.calls[0][2]).toEqual({ source: '/bucket/a?sig=[redacted]', dest: '/backup/a?sig=[redacted]' });
        const lines = JSON.stringify([...logRaw.mock.calls, ...vi.mocked(options.activityLog.updateEntry).mock.calls]);
        expect(lines).toContain('token=[redacted]');
        expect(lines).not.toMatch(/SECRET/);
    });

    it('ignores the progress of a copy whose card is no longer shown', async () => {
        await mount(queueWith({ id: 'q1', filename: 'x', status: 'pending' }));
        await emit({ ...copy, event_type: 'start', message: 'a -> b' });
        await emit({ ...copy, event_type: 'complete' });
        const shown = toastStates.length;
        await emit(progress(5, 10));
        expect(toastStates.length).toBe(shown);
    });
});

// CodeRabbit on #1561: a folder child's own id (`<folder>-<n>`) holds
// `-folder-`, so its skip after its own file_start was read as the folder's:
// the row settled by its path key, but its bare mapping and its toast lane
// stayed active. A started folder's child is one file's skip.
it('ends a started folder child\'s mapping and lane when its file is skipped', async () => {
    let items = [
        { id: 'folder', filename: 'docs', path: '/docs', size: 0, type: 'upload', status: 'pending' },
        { id: 'child', filename: 'a.txt', path: '/docs/a.txt', size: 1, type: 'upload', status: 'pending' },
    ] as TransferItem[];
    const queue = Object.assign(queueWith({ id: 'folder', filename: 'docs', status: 'pending' }), {
        completeTransfer: (id: string) => { items = updateTransferStatus(items, id, 'completed'); },
        updateFolderProgress: vi.fn(), setProgress: vi.fn(),
    });
    Object.defineProperty(queue, 'items', { get: () => items });
    const { controls } = await mount(queue);
    const folderProgress = { transfer_id: 'ul-folder-9', filename: 'docs', total: 1, transferred: 0, percentage: 0, speed_bps: 0, eta_seconds: 0, total_files: 1 };
    await emit({ event_type: 'start', transfer_id: 'ul-folder-9', filename: 'docs', path: '/docs', direction: 'upload', progress: folderProgress });
    const child = { transfer_id: 'ul-folder-9-0', filename: 'a.txt', path: '/docs/a.txt', direction: 'upload' };
    await emit({ ...child, event_type: 'file_start' });
    await emit({ ...child, event_type: 'file_skip', message: 'Destination already exists' });
    expect(items.find(item => item.id === 'child')?.status).toBe('completed');
    expect(items.find(item => item.id === 'folder')?.status).not.toBe('completed');
    // Its lane ends with it.
    const withLanes = toastStates.filter(state => state?.lanes);
    const lane = withLanes[withLanes.length - 1]?.lanes?.find((entry: { id: string }) => entry.id === 'ul-folder-9-0');
    expect(lane?.state).toBe('completed');
    // Its mapping went with it: a late progress of that id reaches no row.
    await emit({ ...child, event_type: 'progress', progress: { transfer_id: 'ul-folder-9-0', filename: 'a.txt', total: 1, transferred: 1, percentage: 100, speed_bps: 1, eta_seconds: 0 } });
    expect(queue.setProgress).not.toHaveBeenCalledWith('child', expect.anything(), expect.anything());
    expect(controls.singleFileTransferIds.current.has('ul-folder-9-0')).toBe(false);
    // Nor does it make the skipped file's lane active again.
    const after = toastStates.filter(state => state?.lanes);
    expect(after[after.length - 1]?.lanes?.find((entry: { id: string }) => entry.id === 'ul-folder-9-0')?.state).toBe('completed');
});

// CodeRabbit CLI on the round: every skipped child is terminal now, so the
// terminal set must stay bounded across skip-heavy batches.
it('keeps the terminal ids bounded across skip-heavy batches', async () => {
    let rows = 0;
    const queue = Object.assign(queueWith({ id: 'q', filename: 'x', status: 'pending' }), {
        setProgress: vi.fn(), completeTransfer: vi.fn(), addItem: vi.fn(() => `row-${++rows}`),
    });
    const { controls } = await mount(queue);
    for (const run of [1, 2, 3]) {
        const folder = `ul-folder-b${run}`;
        await emit({ event_type: 'start', transfer_id: folder, filename: 'docs', path: '/docs', direction: 'upload' });
        for (let index = 0; index < 300; index++) {
            const child = { transfer_id: `${folder}-${index}`, filename: `f${index}`, path: `/docs/f${index}`, direction: 'upload' };
            await emit({ ...child, event_type: 'file_start' });
            await emit({ ...child, event_type: 'file_skip', message: 'Destination already exists' });
        }
        await emit({ event_type: 'complete', transfer_id: folder, filename: 'docs', path: '/docs', direction: 'upload' });
    }
    expect(controls.completedTransferIds.current.size).toBeLessThanOrEqual(500);
    // The latest skipped file is still terminal for a late progress.
    expect(controls.completedTransferIds.current.has('ul-folder-b3-299')).toBe(true);
});

// CodeRabbit CLI on the round: past the bound, an early skipped child of a
// folder still running leaves the terminal set; its late progress must still
// not show it transferring again.
it('keeps an evicted skipped child terminal while its folder runs', async () => {
    let rows = 0;
    const queue = Object.assign(queueWith({ id: 'q', filename: 'x', status: 'pending' }), {
        setProgress: vi.fn(), completeTransfer: vi.fn(), addItem: vi.fn(() => `row-${++rows}`),
    });
    const { controls } = await mount(queue);
    const folder = 'ul-folder-big';
    const folderProgress = { transfer_id: folder, filename: 'docs', total: 600, transferred: 0, percentage: 0, speed_bps: 0, eta_seconds: 0, total_files: 600 };
    await emit({ event_type: 'start', transfer_id: folder, filename: 'docs', path: '/docs', direction: 'upload', progress: folderProgress });
    for (let index = 0; index < 600; index++) {
        const child = { transfer_id: `${folder}-${index}`, filename: `f${index}`, path: `/docs/f${index}`, direction: 'upload' };
        await emit({ ...child, event_type: 'file_start' });
        await emit({ ...child, event_type: 'file_skip', message: 'Destination already exists' });
    }
    expect(controls.completedTransferIds.current.has(`${folder}-0`)).toBe(false);
    await emit({ event_type: 'progress', transfer_id: `${folder}-0`, filename: 'f0', path: '/docs/f0', direction: 'upload', progress: { transfer_id: `${folder}-0`, filename: 'f0', total: 1, transferred: 1, percentage: 100, speed_bps: 1, eta_seconds: 0 } });
    const withLanes = toastStates.filter(state => state?.lanes);
    const lane = withLanes[withLanes.length - 1]?.lanes?.find((entry: { id: string }) => entry.id === `${folder}-0`);
    expect(lane?.state ?? 'gone').not.toBe('active');
    expect(queue.setProgress).not.toHaveBeenCalled();
    // CodeRabbit CLI on the combined range: the folder's complete retired its
    // started id, and the evicted child's late progress then made an active
    // toast again. Complete, let the toast clear, then that progress.
    vi.useFakeTimers();
    try {
        await emit({ event_type: 'complete', transfer_id: folder, filename: 'docs', path: '/docs', direction: 'upload' });
        await act(async () => { vi.advanceTimersByTime(600); });
        expect(toastStates[toastStates.length - 1]).toBeNull();
        const before = toastStates.length;
        await emit({ event_type: 'progress', transfer_id: `${folder}-0`, filename: 'f0', path: '/docs/f0', direction: 'upload', progress: { transfer_id: `${folder}-0`, filename: 'f0', total: 1, transferred: 1, percentage: 100, speed_bps: 1, eta_seconds: 0 } });
        await act(async () => { vi.advanceTimersByTime(600); });
        const active = toastStates.slice(before).flatMap(state => state?.lanes ?? []).filter(entry => entry.state === 'active');
        expect(active).toEqual([]);
        expect(toastStates[toastStates.length - 1]).toBeNull();
        expect(queue.setProgress).not.toHaveBeenCalled();
    } finally { vi.useRealTimers(); }
});

// CodeRabbit CLI on the combined range of #1561: a late progress of an ended
// child cancelled the timer that clears the completed toast before the
// terminal check refused it, so the toast stayed on screen.
it('clears the completed toast when a skipped child\'s progress comes after its folder completed', async () => {
    let rows = 0;
    const queue = Object.assign(queueWith({ id: 'q', filename: 'x', status: 'pending' }), {
        setProgress: vi.fn(), completeTransfer: vi.fn(), addItem: vi.fn(() => `row-${++rows}`),
    });
    await mount(queue);
    vi.useFakeTimers();
    try {
        const folder = 'ul-folder-late';
        const child = { transfer_id: `${folder}-0`, filename: 'a.txt', path: '/docs/a.txt', direction: 'upload' };
        await emit({ event_type: 'start', transfer_id: folder, filename: 'docs', path: '/docs', direction: 'upload', progress: { transfer_id: folder, filename: 'docs', total: 1, transferred: 0, percentage: 0, speed_bps: 0, eta_seconds: 0, total_files: 1 } });
        await emit({ ...child, event_type: 'file_start' });
        await emit({ ...child, event_type: 'file_skip', message: 'Destination already exists' });
        await emit({ event_type: 'complete', transfer_id: folder, filename: 'docs', path: '/docs', direction: 'upload' });
        await emit({ ...child, event_type: 'progress', progress: { ...child, total: 1, transferred: 1, percentage: 100, speed_bps: 1, eta_seconds: 0 } });
        await act(async () => { vi.advanceTimersByTime(600); });
        expect(toastStates[toastStates.length - 1]).toBeNull();
        expect(queue.setProgress).not.toHaveBeenCalled();
    } finally { vi.useRealTimers(); }
});

// CodeRabbit on #1561: every registered batch child stayed classified as a
// single file for the App's lifetime, started or not.
it('keeps no single-file classification of settled batches, started or not', async () => {
    let items = [
        { id: 'q1', filename: 'a.txt', path: '/a.txt', size: 1, type: 'upload', status: 'pending' },
        { id: 'q2', filename: 'b.txt', path: '/b.txt', size: 1, type: 'upload', status: 'pending' },
    ] as TransferItem[];
    const queue = Object.assign(queueWith({ id: 'q1', filename: 'a.txt', status: 'pending' }), {
        completeTransfer: (id: string) => { items = updateTransferStatus(items, id, 'completed'); },
    });
    Object.defineProperty(queue, 'items', { get: () => items });
    const { controls } = await mount(queue);
    for (const run of [1, 2, 3]) {
        const batchId = `ul-files-${run}`;
        controls.registerFileBatchRows(batchId, ['q1', 'q2']);
        await emit({ event_type: 'file_start', transfer_id: `${batchId}-0`, filename: 'a.txt', path: '/a.txt', direction: 'upload' });
        await emit({ event_type: 'file_complete', transfer_id: `${batchId}-0`, filename: 'a.txt', path: '/a.txt', direction: 'upload' });
        // `${batchId}-1` never starts; the batch's end retires it too.
        await emit({ event_type: 'complete', transfer_id: batchId, filename: 'batch', direction: 'upload' });
    }
    expect(controls.singleFileTransferIds.current.size).toBe(0);
});

it('keeps no queue mapping of a batch child that never started once its batch ends', async () => {
    let items = [
        { id: 'q1', filename: 'a.txt', path: '/a.txt', size: 1, type: 'upload', status: 'pending' },
        { id: 'q2', filename: 'b.txt', path: '/b.txt', size: 1, type: 'upload', status: 'pending' },
    ] as TransferItem[];
    const queue = Object.assign(queueWith({ id: 'q1', filename: 'a.txt', status: 'pending' }), {
        completeTransfer: (id: string) => { items = updateTransferStatus(items, id, 'completed'); },
        failTransfer: (id: string, error: string) => { items = updateTransferStatus(items, id, 'error', undefined, error); },
    });
    Object.defineProperty(queue, 'items', { get: () => items });
    const { controls } = await mount(queue);
    const ends = ['complete', 'error', 'cancelled'] as const;
    for (const [run, end] of ends.entries()) {
        const batchId = `ul-files-${run}`;
        controls.registerFileBatchRows(batchId, ['q1', 'q2']);
        await emit({ event_type: 'file_start', transfer_id: `${batchId}-0`, filename: 'a.txt', path: '/a.txt', direction: 'upload' });
        await emit({ event_type: 'file_complete', transfer_id: `${batchId}-0`, filename: 'a.txt', path: '/a.txt', direction: 'upload' });
        // `${batchId}-1` never starts: its bare mapping ends with the batch.
        await emit({ event_type: end, transfer_id: batchId, filename: 'batch', direction: 'upload', message: 'batch ended' });
    }
    expect([...controls.transferIdToQueueId.current.keys()]).toEqual([]);
    // Its row is left to the batch's command result: the batch's end does not settle it.
    expect(items.find(item => item.id === 'q2')?.status).toBe('pending');
});

it('settles a started batch child whose completion comes after its batch ended', async () => {
    let items = [
        { id: 'q1', filename: 'a.txt', path: '/a.txt', size: 1, type: 'upload', status: 'pending' },
    ] as TransferItem[];
    const queue = Object.assign(queueWith({ id: 'q1', filename: 'a.txt', status: 'pending' }), {
        startTransfer: (id: string) => { items = updateTransferStatus(items, id, 'transferring'); },
        completeTransfer: (id: string) => { items = updateTransferStatus(items, id, 'completed'); },
    });
    Object.defineProperty(queue, 'items', { get: () => items });
    const { controls } = await mount(queue);
    controls.registerFileBatchRows('ul-files-9', ['q1']);
    await emit({ event_type: 'file_start', transfer_id: 'ul-files-9-0', filename: 'a.txt', path: '/a.txt', direction: 'upload' });
    await emit({ event_type: 'complete', transfer_id: 'ul-files-9', filename: 'batch', direction: 'upload' });
    // The batch's end drops the bare `ul-files-9-0`; the started file keeps
    // `ul-files-9-0:/a.txt`, by which its own completion finds its row.
    expect([...controls.transferIdToQueueId.current.keys()]).toEqual(['ul-files-9-0:/a.txt']);
    await emit({ event_type: 'file_complete', transfer_id: 'ul-files-9-0', filename: 'a.txt', path: '/a.txt', direction: 'upload' });
    expect(items[0].status).toBe('completed');
    expect([...controls.transferIdToQueueId.current.keys()]).toEqual([]);
});

it('settles the active row and activity when the server skips an occupied upload', async () => {
    const queue = Object.assign(queueWith({ id: 'q1', filename: 'a.txt', status: 'pending' }), {
        addItem: vi.fn(() => 'duplicate'), completeTransfer: vi.fn(),
    });
    queue.items[0].path = '/target/a.txt';
    const options = await mount(queue);
    const transfer = { transfer_id: 'ul-folder-7-0', filename: 'a.txt', path: '/target/a.txt', direction: 'upload' };
    await emit({ ...transfer, event_type: 'file_start' });
    expect(queue.startTransfer).toHaveBeenCalledWith('q1');
    await emit({ ...transfer, event_type: 'file_skip', message: 'Destination already exists' });
    expect(queue.completeTransfer).toHaveBeenCalledExactlyOnceWith('q1');
    expect(queue.addItem).not.toHaveBeenCalled();
    expect(options.activityLog.updateEntry).toHaveBeenCalledWith('log', expect.objectContaining({ status: 'success' }));
});


describe('privacy completion ownership', () => {
    it('keeps file_complete unsettled so a rejected privacy write can fail the real queue row', async () => {
        let items = [{id:'q1',filename:'b.txt',path:'/b.txt',size:1,type:'upload',status:'transferring'}] as TransferItem[];
        const queue = Object.assign(queueWith({id:'q1',filename:'b.txt',status:'transferring'}), {
            completeTransfer: (id:string) => { items=updateTransferStatus(items,id,'completed'); },
            failTransfer: (id:string,error:string) => { items=updateTransferStatus(items,id,'error',undefined,error); },
        });
        Object.defineProperty(queue,'items',{get:()=>items});
        const {controls} = await mount(queue);
        controls.registerFileBatchRows('batch',['q1']);
        const release=controls.holdFileCompletions(['q1']);
        let rejectPrivacy!:(e:Error)=>void;
        const privacy=new Promise<void>((_,reject)=>{rejectPrivacy=reject;});
        const final=privacy.catch(error=>queue.failTransfer('q1',String(error)));
        await emit({event_type:'file_start',transfer_id:'batch-0',filename:'b.txt',path:'/b.txt',direction:'upload'});
        await emit({event_type:'file_complete',transfer_id:'batch-0',filename:'b.txt',path:'/b.txt',direction:'upload'});
        expect(items[0].status).toBe('transferring');
        rejectPrivacy(new Error('privacy refused'));
        await final;
        release();
        expect(items[0].status).toBe('error');
        expect(items[0].error).toContain('privacy refused');
        await emit({event_type:'file_complete',transfer_id:'batch-0',filename:'b.txt',path:'/b.txt',direction:'upload'});
        expect(items[0].status).toBe('error');
    });

    // A single-file upload: `start` registers the row under the bare transfer
    // id, then the server skips the file. That row is settled; no second row.
    it('settles a single-file upload skipped after its start, without a duplicate row', async () => {
        let items = [{ id: 'q1', filename: 'c.txt', path: '/c.txt', size: 1, type: 'upload', status: 'transferring' }] as TransferItem[];
        const queue = Object.assign(queueWith({ id: 'q1', filename: 'c.txt', status: 'transferring' }), {
            completeTransfer: (id: string) => { items = updateTransferStatus(items, id, 'completed'); },
            addItem: vi.fn((filename: string, path: string, size: number, type: string) => {
                items = [...items, { id: `added-${items.length}`, filename, path, size, type, status: 'pending' } as TransferItem];
                return `added-${items.length - 1}`;
            }),
        });
        Object.defineProperty(queue, 'items', { get: () => items });
        await mount(queue);
        await emit({ event_type: 'start', transfer_id: 'ul-single-1', filename: 'c.txt', path: '/c.txt', direction: 'upload' });
        await emit({ event_type: 'file_skip', transfer_id: 'ul-single-1', filename: 'c.txt', path: '/c.txt', direction: 'upload', message: 'Destination already exists' });
        // No completed duplicate was added for the skip, and every row is settled.
        expect(items.filter(item => item.filename === 'c.txt' && item.status === 'transferring')).toHaveLength(0);
        expect(queue.addItem.mock.calls.filter(call => call[2] === 0)).toHaveLength(0);
    });

    // A file batch registers its child rows before it starts; a preflight
    // can skip one before any file_start. The registered row completes, and
    // no duplicate row is added.
    it('settles a registered batch row skipped before its file_start', async () => {
        let items = [
            { id: 'q1', filename: 'a.txt', path: '/a.txt', size: 1, type: 'upload', status: 'pending' },
            { id: 'q2', filename: 'b.txt', path: '/b.txt', size: 1, type: 'upload', status: 'pending' },
        ] as TransferItem[];
        const queue = Object.assign(queueWith({ id: 'q1', filename: 'a.txt', status: 'pending' }), {
            completeTransfer: (id: string) => { items = updateTransferStatus(items, id, 'completed'); },
            addItem: vi.fn(() => 'duplicate'),
        });
        Object.defineProperty(queue, 'items', { get: () => items });
        const { controls } = await mount(queue);
        controls.registerFileBatchRows('batch-7', ['q1', 'q2']);
        await emit({ event_type: 'file_skip', transfer_id: 'batch-7-1', filename: 'b.txt', path: '/b.txt', direction: 'upload', message: 'Destination already exists' });
        expect(items.find(item => item.id === 'q2')?.status).toBe('completed');
        expect(items.find(item => item.id === 'q1')?.status).toBe('pending');
        expect(queue.addItem).not.toHaveBeenCalled();
    });

    // U8(b): the same with the id App.tsx makes (`ul-files-<time>-<rand>`),
    // whose `-files-` once sent the child's skip to the aggregate lookup.
    it('settles a production-id batch row skipped before its file_start', async () => {
        let items = [
            { id: 'q1', filename: 'a.txt', path: '/a.txt', size: 1, type: 'upload', status: 'pending' },
            { id: 'q2', filename: 'b.txt', path: '/b.txt', size: 1, type: 'upload', status: 'pending' },
        ] as TransferItem[];
        const queue = Object.assign(queueWith({ id: 'q1', filename: 'a.txt', status: 'pending' }), {
            completeTransfer: (id: string) => { items = updateTransferStatus(items, id, 'completed'); },
            addItem: vi.fn(() => 'duplicate'),
        });
        Object.defineProperty(queue, 'items', { get: () => items });
        const { controls } = await mount(queue);
        const batchId = 'ul-files-1731542400000-k3x9qa';
        controls.registerFileBatchRows(batchId, ['q1', 'q2']);
        await emit({ event_type: 'file_skip', transfer_id: `${batchId}-1`, filename: 'b.txt', path: '/b.txt', direction: 'upload', message: 'Destination already exists' });
        expect(items.find(item => item.id === 'q2')?.status).toBe('completed');
        expect(items.find(item => item.id === 'q1')?.status).toBe('pending');
        expect(queue.addItem).not.toHaveBeenCalled();
        // The other child still starts and completes on its own row.
        await emit({ event_type: 'file_start', transfer_id: `${batchId}-0`, filename: 'a.txt', path: '/a.txt', direction: 'upload' });
        await emit({ event_type: 'file_complete', transfer_id: `${batchId}-0`, filename: 'a.txt', path: '/a.txt', direction: 'upload' });
        expect(items.find(item => item.id === 'q1')?.status).toBe('completed');
        expect(queue.addItem).not.toHaveBeenCalled();
    });

    // A folder's start registers the folder row under the bare id. A child
    // skipped before any file_start must not complete that row: the bare id
    // is found only for a single-file transfer.
    it('keeps a folder row running when its first child is skipped before any file starts', async () => {
        let items = [{ id: 'folder', filename: 'docs', path: '/docs', size: 0, type: 'upload', status: 'transferring' }] as TransferItem[];
        const queue = Object.assign(queueWith({ id: 'folder', filename: 'docs', status: 'transferring' }), {
            completeTransfer: (id: string) => { items = updateTransferStatus(items, id, 'completed'); },
            updateFolderProgress: vi.fn(),
            addItem: vi.fn((filename: string, path: string, size: number, type: string) => {
                items = [...items, { id: `added-${items.length}`, filename, path, size, type, status: 'pending' } as TransferItem];
                return `added-${items.length - 1}`;
            }),
        });
        Object.defineProperty(queue, 'items', { get: () => items });
        await mount(queue);
        await emit({ event_type: 'start', transfer_id: 'ul-folder-7', filename: 'docs', path: '/docs', direction: 'upload' });
        await emit({ event_type: 'file_skip', transfer_id: 'ul-folder-7', filename: 'a.txt', path: '/docs/a.txt', direction: 'upload', message: 'Destination already exists' });
        expect(items.find(item => item.id === 'folder')?.status).toBe('transferring');
        // The next child transfers and the folder row still follows it.
        await emit({ event_type: 'file_start', transfer_id: 'ul-folder-7', filename: 'b.txt', path: '/docs/b.txt', direction: 'upload' });
        expect(items.find(item => item.id === 'folder')?.status).toBe('transferring');
        // T10: a symlink skipped inside the folder carries the folder's id;
        // its progress and its end still reach the folder row.
        await emit({ event_type: 'file_skip', transfer_id: 'ul-folder-7', filename: 'link', path: '/docs/link', direction: 'upload', message: 'Symlink skipped' });
        await emit({ event_type: 'progress', transfer_id: 'ul-folder-7', filename: 'docs', path: '/docs', direction: 'upload', progress: { transfer_id: 'ul-folder-7', filename: 'docs', total: 3, transferred: 2, percentage: 66, speed_bps: 0, eta_seconds: 0, total_files: 3 } });
        // U8(a): the progress reaches the folder row itself.
        expect(queue.updateFolderProgress).toHaveBeenLastCalledWith('folder', 3, 2);
        expect(items.find(item => item.id === 'folder')?.status).toBe('transferring');
        await emit({ event_type: 'complete', transfer_id: 'ul-folder-7', filename: 'docs', path: '/docs', direction: 'upload' });
        expect(items.find(item => item.id === 'folder')?.status).toBe('completed');
    });

    // A file the server skipped wrote nothing, so no privacy update is owed:
    // its row completes even while completions are held.
    it('completes a skipped row while completions are held', async () => {
        let items = [{ id: 'q1', filename: 'b.txt', path: '/b.txt', size: 1, type: 'upload', status: 'transferring' }] as TransferItem[];
        const queue = Object.assign(queueWith({ id: 'q1', filename: 'b.txt', status: 'transferring' }), {
            completeTransfer: (id: string) => { items = updateTransferStatus(items, id, 'completed'); },
            failTransfer: (id: string, error: string) => { items = updateTransferStatus(items, id, 'error', undefined, error); },
        });
        Object.defineProperty(queue, 'items', { get: () => items });
        const { controls } = await mount(queue);
        controls.registerFileBatchRows('batch', ['q1']);
        const release = controls.holdFileCompletions(['q1']);
        await emit({ event_type: 'file_start', transfer_id: 'batch-0', filename: 'b.txt', path: '/b.txt', direction: 'upload' });
        await emit({ event_type: 'file_skip', transfer_id: 'batch-0', filename: 'b.txt', path: '/b.txt', direction: 'upload', message: 'Destination already exists' });
        expect(items[0].status).toBe('completed');
        release();
    });

    it.each(['opendrive', 'fourshared'] as const)('lets the App %s upload batch settle its own rows through the mounted hook', async protocol => {
        // The real App batch closure, the real hook and the real row guard:
        // the backend reports both files complete before privacy is known.
        let items: TransferItem[] = [];
        const queue = Object.assign(queueWith({ id: 'unused', filename: 'unused', status: 'completed' }), {
            startTransfer: (id: string) => { items = updateTransferStatus(items, id, 'transferring'); },
            completeTransfer: (id: string) => { items = updateTransferStatus(items, id, 'completed'); },
            failTransfer: (id: string, error: string) => { items = updateTransferStatus(items, id, 'error', undefined, error); },
            // A file_start the hook cannot match to a live row adds its own.
            addItem: (filename: string, path: string, size: number, type: string) => {
                const id = `late-${items.length}`;
                items = [...items, { id, filename, path, size, type, status: 'pending' } as TransferItem];
                return id;
            },
        });
        Object.defineProperty(queue, 'items', { get: () => items });
        const { controls } = await mount(queue);
        const f = fixture({ direction: 'upload', protocol, destination: [], policy: 'overwrite', hold: controls,
            queue: { startTransfer: queue.startTransfer, completeTransfer: queue.completeTransfer, failTransfer: queue.failTransfer } });
        const addRow = f.transferQueue.addItem.getMockImplementation()! as (...args: unknown[]) => string;
        f.transferQueue.addItem.mockImplementation(((...args: unknown[]) => {
            const id = addRow(...args);
            items = [...items, { id, filename: args[0], path: args[1], size: args[2], type: 'upload', status: 'pending' } as TransferItem];
            return id;
        }) as never);
        const backend = f.invoke.getMockImplementation()!;
        const beforePrivacy: string[][] = [];
        let batchId = '';
        f.invoke.mockImplementation(async (command, args) => {
            if (command === 'provider_upload_files_batch') {
                const { batch_id, entries } = args!.params as { batch_id: string; entries: { display_name: string; remote_path: string }[] };
                batchId = batch_id;
                for (const [index, entry] of entries.entries()) {
                    const event = { transfer_id: `${batch_id}-${index}`, filename: entry.display_name, path: entry.remote_path, direction: 'upload' };
                    await emit({ ...event, event_type: 'file_start' });
                    await emit({ ...event, event_type: 'file_complete' });
                }
                return backend(command, args);
            }
            if (!command.endsWith('_set_path_privacy')) return backend(command, args);
            beforePrivacy.push(items.map(item => item.status));
            if (String(args?.path).endsWith('/b.bin')) throw new Error('privacy refused');
            return undefined;
        });
        const sources = ['a.bin', 'b.bin'].map(name => ({ name, sourcePath: `/source/${name}`, size: 100, modified: null }));
        await f.runtime.runFileBatch('upload', sources, '/actual');
        // file_complete arrived for both rows, and neither was settled by it.
        expect(beforePrivacy).toEqual([['transferring', 'transferring'], ['transferring', 'transferring']]);
        expect(items.map(item => [item.filename, item.status, item.error])).toEqual([
            ['a.bin', 'completed', undefined],
            ['b.bin', 'error', 'activity.set_private_error'],
        ]);
        // The hold is released. A late completion of the SAME file of the
        // batch, its id registered again by a file_start: the settled (failed)
        // row is not a live row, so the late events cannot touch it, and the
        // failure stays a failure.
        const late = { transfer_id: `${batchId}-1`, filename: 'b.bin', path: '/actual/b.bin', direction: 'upload' };
        expect(batchId).not.toBe('');
        await emit({ ...late, event_type: 'file_complete' });
        expect(items[1].status).toBe('error');
        await emit({ ...late, event_type: 'file_start' });
        await emit({ ...late, event_type: 'file_complete' });
        expect(items[1].status).toBe('error');
        expect(items[1].error).toBe('activity.set_private_error');
        expect(items[0].status).toBe('completed');
    });
});
