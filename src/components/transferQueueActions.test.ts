// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import type { TransferItem, TransferStatus, TransferType } from './TransferQueue';
import {
    addItem,
    applyItemProgress,
    clearRestoredFlags,
    isInterruptibleTransfer,
    computeFooterPercentage,
    createFileBatchDispatcher,
    rearmedOnUserAction,
    listRestoredPendingIds,
    removeItem,
    removeRestoredPending,
    reorder,
    retryAllFailed,
    rowForFileStart,
    stagedCount,
    startAll,
    startStaged,
    statusCounts,
    updateTransferStatus,
    queueDisplayCounts,
} from './transferQueueActions';

const makeItem = (
    id: string,
    status: TransferStatus,
    extra?: Partial<TransferItem>,
): TransferItem => ({
    id,
    filename: extra?.filename ?? `${id}.txt`,
    path: extra?.path ?? `/${id}.txt`,
    size: extra?.size ?? 1024,
    type: (extra?.type ?? 'upload') as TransferType,
    status,
    startTime: extra?.startTime,
    restored: extra?.restored,
    isFolder: extra?.isFolder,
    isPlannedSync: extra?.isPlannedSync,
    error: extra?.error,
    cancelled: extra?.cancelled,
});

describe('addItem', () => {
    it('defaults new entries to pending (legacy auto-start behaviour)', () => {
        const next = addItem([], 't1', 'a.txt', '/a.txt', 100, 'upload');
        expect(next).toHaveLength(1);
        expect(next[0].status).toBe('pending');
    });
    it('parks new entries in staged when options.staged=true', () => {
        const next = addItem([], 't1', 'a.txt', '/a.txt', 100, 'upload', { staged: true });
        expect(next[0].status).toBe('staged');
    });
    it('appends without mutating the input array', () => {
        const input = [makeItem('t0', 'completed')];
        const next = addItem(input, 't1', 'a.txt', '/a.txt', 100, 'download');
        expect(next).not.toBe(input);
        expect(input).toHaveLength(1);
        expect(next).toHaveLength(2);
    });
});

describe('queueDisplayCounts', () => {
    const snapshot = { batch_id: 'sync-1', completed: 26, skipped: 0, failed: 0, active: 1, total: 27, bytes_transferred: 26, bytes_total: 50 };

    it('keeps the whole AeroSync plan as the denominator instead of one bulk group', () => {
        const items = Array.from({ length: 50 }, (_, index) => makeItem(
            `sync-${index}`,
            index < 26 ? 'completed' : index === 26 ? 'transferring' : 'pending',
            { isPlannedSync: true },
        ));
        expect(queueDisplayCounts(items, snapshot, 1)).toEqual({ completed: 26, total: 50 });
    });

    it('keeps the existing fixed snapshot total for an ordinary folder batch', () => {
        const items = [makeItem('one', 'completed'), makeItem('two', 'transferring')];
        expect(queueDisplayCounts(items, snapshot, 1)).toEqual({ completed: 26, total: 27 });
    });
});

describe('completion guard', () => {
    it('does not turn an errored same-name item into a completed transfer', () => {
        const input = [
            makeItem('failed', 'error', {
                filename: 'report.csv',
                path: '/first/report.csv',
                error: 'Permission denied',
            }),
            makeItem('active', 'transferring', {
                filename: 'report.csv',
                path: '/second/report.csv',
            }),
        ];

        const next = updateTransferStatus(input, 'failed', 'completed', 100);
        expect(next.find(item => item.id === 'failed')?.status).toBe('error');
        expect(next.find(item => item.id === 'active')?.status).toBe('transferring');
    });

    it('completes the tracked active item without changing an errored namesake', () => {
        const input = [
            makeItem('failed', 'error', {
                filename: 'report.csv',
                error: 'Permission denied',
            }),
            makeItem('active', 'transferring', {
                filename: 'report.csv',
            }),
        ];

        const next = updateTransferStatus(input, 'active', 'completed', 100);
        expect(next.find(item => item.id === 'failed')?.status).toBe('error');
        expect(next.find(item => item.id === 'active')?.status).toBe('completed');
    });
});

describe('startAll', () => {
    it('promotes every staged entry to pending', () => {
        const input = [
            makeItem('a', 'staged'),
            makeItem('b', 'staged'),
            makeItem('c', 'completed'),
        ];
        const next = startAll(input);
        expect(next.find(i => i.id === 'a')!.status).toBe('pending');
        expect(next.find(i => i.id === 'b')!.status).toBe('pending');
        expect(next.find(i => i.id === 'c')!.status).toBe('completed');
    });
    it('is a no-op when no staged entries exist', () => {
        const input = [makeItem('a', 'completed'), makeItem('b', 'pending')];
        const next = startAll(input);
        expect(next).toBe(input);
    });
    it('preserves order of all entries', () => {
        const input = [
            makeItem('a', 'staged'),
            makeItem('b', 'completed'),
            makeItem('c', 'staged'),
        ];
        const next = startAll(input);
        expect(next.map(i => i.id)).toEqual(['a', 'b', 'c']);
    });
});

describe('startStaged', () => {
    it('promotes the matching staged entry to pending', () => {
        const input = [makeItem('a', 'staged'), makeItem('b', 'staged')];
        const next = startStaged(input, 'a');
        expect(next.find(i => i.id === 'a')!.status).toBe('pending');
        expect(next.find(i => i.id === 'b')!.status).toBe('staged');
    });
    it('ignores entries that are not staged (no accidental retry)', () => {
        const input = [makeItem('a', 'completed'), makeItem('b', 'error')];
        const next = startStaged(input, 'a');
        expect(next.find(i => i.id === 'a')!.status).toBe('completed');
    });
    it('returns the same shape when id is unknown', () => {
        const input = [makeItem('a', 'staged')];
        const next = startStaged(input, 'zzz');
        expect(next.map(i => i.status)).toEqual(['staged']);
    });
});

describe('removeItem', () => {
    it('drops the matching id regardless of status', () => {
        const input = [
            makeItem('a', 'staged'),
            makeItem('b', 'transferring'),
            makeItem('c', 'completed'),
        ];
        expect(removeItem(input, 'a').map(i => i.id)).toEqual(['b', 'c']);
        expect(removeItem(input, 'b').map(i => i.id)).toEqual(['a', 'c']);
        expect(removeItem(input, 'c').map(i => i.id)).toEqual(['a', 'b']);
    });
    it('returns a fresh array when id is unknown', () => {
        const input = [makeItem('a', 'staged')];
        const next = removeItem(input, 'zzz');
        expect(next).not.toBe(input);
        expect(next).toEqual(input);
    });
});

describe('reorder', () => {
    it('moves a staged entry to the requested index', () => {
        const input = [
            makeItem('a', 'staged'),
            makeItem('b', 'staged'),
            makeItem('c', 'staged'),
        ];
        // Move c to position 0
        const next = reorder(input, 'c', 0);
        expect(next.map(i => i.id)).toEqual(['c', 'a', 'b']);
    });
    it('refuses to reorder a non-staged entry (pinned by the executor)', () => {
        const input = [
            makeItem('a', 'transferring'),
            makeItem('b', 'staged'),
        ];
        const next = reorder(input, 'a', 1);
        expect(next).toBe(input);
    });
    it('clamps the destination index to array bounds', () => {
        const input = [
            makeItem('a', 'staged'),
            makeItem('b', 'staged'),
            makeItem('c', 'staged'),
        ];
        const next = reorder(input, 'a', 99);
        expect(next.map(i => i.id)).toEqual(['b', 'c', 'a']);
    });
    it('is a no-op when target index equals current index', () => {
        const input = [makeItem('a', 'staged'), makeItem('b', 'staged')];
        const next = reorder(input, 'a', 0);
        expect(next).toBe(input);
    });
    it('returns the input when fromId is unknown', () => {
        const input = [makeItem('a', 'staged')];
        const next = reorder(input, 'zzz', 0);
        expect(next).toBe(input);
    });
});

describe('staged lifecycle scenario (TQ-6)', () => {
    // End-to-end check via the pure helpers: stage 5, prune 2, start all.
    // Mirrors ironhussar's reported flow on #180.
    it('stage 5 -> prune 2 -> startAll -> 3 pending in original order', () => {
        let items: TransferItem[] = [];
        items = addItem(items, 't1', 'a.bin', '/a.bin', 100, 'upload', { staged: true });
        items = addItem(items, 't2', 'b.bin', '/b.bin', 200, 'upload', { staged: true });
        items = addItem(items, 't3', 'c.bin', '/c.bin', 300, 'upload', { staged: true });
        items = addItem(items, 't4', 'd.bin', '/d.bin', 400, 'upload', { staged: true });
        items = addItem(items, 't5', 'e.bin', '/e.bin', 500, 'upload', { staged: true });

        // User prunes t2 and t4 from the panel.
        items = removeItem(items, 't2');
        items = removeItem(items, 't4');
        expect(stagedCount(items)).toBe(3);

        // User clicks Start all.
        items = startAll(items);
        const finalIds = items.map(i => i.id);
        expect(finalIds).toEqual(['t1', 't3', 't5']);
        expect(items.every(i => i.status === 'pending')).toBe(true);
    });
});

describe('counters', () => {
    it('stagedCount only counts staged entries', () => {
        const input = [
            makeItem('a', 'staged'),
            makeItem('b', 'pending'),
            makeItem('c', 'staged'),
            makeItem('d', 'completed'),
        ];
        expect(stagedCount(input)).toBe(2);
    });
    it('statusCounts gives a per-status snapshot', () => {
        const input = [
            makeItem('a', 'staged'),
            makeItem('b', 'pending'),
            makeItem('c', 'transferring'),
            makeItem('d', 'completed'),
            makeItem('e', 'error'),
            makeItem('f', 'staged'),
        ];
        expect(statusCounts(input)).toEqual({
            staged: 2,
            pending: 1,
            transferring: 1,
            completed: 1,
            error: 1,
        });
    });
});

describe('computeFooterPercentage (#364 folder-batch aggregate bar)', () => {
    const snap = (bytes_transferred: number, bytes_total: number, completed = 0, total = 0) => ({
        bytes_transferred,
        bytes_total,
        completed,
        total,
    });

    it('drives the bar from real bytes when a batch snapshot is live and items transfer', () => {
        // The bug: a folder upload enqueues items lazily on file_start, so early
        // on only 2 of ~100 files exist in the queue. The item-count wave would
        // read (waveDone / waveTotal) ~= 100% while barely any bytes have moved.
        // With the real snapshot (300MB of 1GB done) the bar must read ~30%.
        const wave = computeFooterPercentage(
            /* waveTotal */ 2,
            /* waveDone  */ 2, // item-count wave alone => 100% (the pegged bug)
            /* transferringCount */ 1,
            snap(300_000_000, 1_000_000_000),
        );
        expect(wave).toBeCloseTo(30, 5);
    });

    it('reaches 100 only when the real bytes are fully transferred', () => {
        expect(computeFooterPercentage(2, 2, 1, snap(1_000_000_000, 1_000_000_000))).toBe(100);
    });

    it('starts near 0 at the top of a fresh batch (not pegged high)', () => {
        const pct = computeFooterPercentage(1, 1, 1, snap(0, 1_000_000_000));
        expect(pct).toBe(0);
    });

    it('falls back to the item-count wave when no snapshot is present', () => {
        // Single-file / non-batch transfers keep the historical wave behaviour.
        expect(computeFooterPercentage(4, 1, 1, null)).toBeCloseTo(25, 5);
        expect(computeFooterPercentage(4, 1, 1, undefined)).toBeCloseTo(25, 5);
    });

    it('ignores the snapshot once nothing is transferring (wave holds the finished state)', () => {
        // transferringCount === 0 => a finished/idle wave keeps its own value
        // rather than resurrecting a stale snapshot.
        expect(computeFooterPercentage(3, 3, 0, snap(100, 1_000_000_000))).toBe(100);
    });

    it('falls back to file counts when the backend reports no byte totals', () => {
        // A count-only batch (bytes_total === 0) uses completed/total files.
        expect(computeFooterPercentage(2, 2, 1, snap(0, 0, 3, 12))).toBeCloseTo(25, 5);
    });

    it('clamps a real percentage into 0..100', () => {
        // Defensive: a late completed-file snapshot could momentarily overshoot.
        expect(computeFooterPercentage(1, 1, 1, snap(1_200_000_000, 1_000_000_000))).toBe(100);
    });

    it('returns 0 when there is nothing to show', () => {
        expect(computeFooterPercentage(0, 0, 0, null)).toBe(0);
    });
});

describe('TQ-7c restored resume helpers', () => {
    it('listRestoredPendingIds returns only restored+pending', () => {
        const items = [
            makeItem('a', 'pending', { restored: true }),
            makeItem('b', 'pending'),
            makeItem('c', 'error', { restored: true }),
            makeItem('d', 'transferring', { restored: true }),
            makeItem('e', 'pending', { restored: true }),
        ];
        expect(listRestoredPendingIds(items)).toEqual(['a', 'e']);
    });

    it('clearRestoredFlags clears all or a subset without mutating others', () => {
        const items = [
            makeItem('a', 'pending', { restored: true }),
            makeItem('b', 'pending', { restored: true }),
            makeItem('c', 'pending'),
        ];
        const subset = clearRestoredFlags(items, ['a']);
        expect(subset[0].restored).toBe(false);
        expect(subset[1].restored).toBe(true);
        expect(subset[2].restored).toBeFalsy();

        const all = clearRestoredFlags(items);
        expect(all.every((i) => !i.restored)).toBe(true);

        // No-op when nothing restored
        const plain = [makeItem('x', 'pending')];
        expect(clearRestoredFlags(plain)).toBe(plain);
    });

    it('removeRestoredPending drops restored pending and reports ids', () => {
        const items = [
            makeItem('a', 'pending', { restored: true }),
            makeItem('b', 'completed', { restored: true }),
            makeItem('c', 'pending'),
            makeItem('d', 'error', { restored: true }),
        ];
        const { next, removedIds } = removeRestoredPending(items);
        expect(removedIds).toEqual(['a']);
        expect(next.map((i) => i.id)).toEqual(['b', 'c', 'd']);
        // b stays: restored but not pending (edge; should not happen in practice)
        expect(next[0].restored).toBe(true);
    });

    it('removeRestoredPending is a no-op when none match', () => {
        const items = [makeItem('a', 'pending'), makeItem('b', 'error')];
        const { next, removedIds } = removeRestoredPending(items);
        expect(removedIds).toEqual([]);
        expect(next).toBe(items);
    });
});

describe('createFileBatchDispatcher (#591)', () => {
    const ids = ['q1', 'q2', 'q3', 'q4'];
    const entries = ['e1', 'e2', 'e3', 'e4'];
    const flush = () => new Promise(resolve => setTimeout(resolve, 0));

    function harness(firstStartRunsAll: boolean, landed: (ids: string[]) => string[] = ids => ids) {
        const runs: string[][] = [];
        // Row statuses move only when a test says so, in the order the real
        // queue events arrive.
        const status = new Map(ids.map(id => [id, 'pending']));
        let release: () => void = () => {};
        const gate = new Promise<void>(resolve => { release = resolve; });
        const dispatcher = createFileBatchDispatcher({
            ids,
            entries,
            run: async (batch: string[], runIds: string[]) => {
                runs.push(batch);
                await gate;
                return new Set(landed(runIds));
            },
            statusOf: id => status.get(id),
            firstStartRunsAll,
        });
        return { dispatcher, runs, status, release };
    }

    it('Start on staged rows: N callbacks in the same tick send ONE batch and no single file', async () => {
        const { dispatcher, runs, release } = harness(true);
        // The App effect calls every row's callback in the same tick.
        for (const id of ids) dispatcher.callbackFor(id)();
        release();
        await flush();
        await flush();
        expect(runs).toEqual([entries]);
    });

    it('a second Start while the batch runs does not send its file again', async () => {
        const { dispatcher, runs, release } = harness(true);
        dispatcher.callbackFor('q1')();
        dispatcher.callbackFor('q2')();
        release();
        await flush();
        await flush();
        expect(runs).toEqual([entries]);
    });

    it('rows removed from the queue before Start are left out', async () => {
        const { dispatcher, runs, status, release } = harness(true);
        status.delete('q3');
        dispatcher.callbackFor('q1')();
        release();
        await flush();
        expect(runs).toEqual([['e1', 'e2', 'e4']]);
    });

    it('auto-start ON sends every row even before the queue snapshot lists them', async () => {
        const { dispatcher, runs, status, release } = harness(false);
        status.clear(); // the rows were added in this same tick
        const done = dispatcher.launchAll();
        release();
        await done;
        expect(runs).toEqual([entries]);
    });

    it('Retry after the batch re-sends just that file', async () => {
        const { dispatcher, runs, status, release } = harness(false, runIds => runIds.filter(id => id !== 'q2'));
        const done = dispatcher.launchAll();
        release();
        await done;
        status.set('q2', 'error'); // its file_error event
        status.set('q2', 'pending'); // retryItem resets the row, then calls the callback
        dispatcher.callbackFor('q2')();
        await flush();
        expect(runs).toEqual([entries, ['e2']]);
    });

    it('Retry pressed while the batch still runs is honoured once the batch ends', async () => {
        const { dispatcher, runs, status, release } = harness(false, runIds =>
            runIds.length > 1 ? runIds.filter(id => id !== 'q2') : runIds);
        const done = dispatcher.launchAll();
        // q2 already failed on screen; the user retries before the batch ends.
        status.set('q2', 'error');
        status.set('q2', 'pending');
        dispatcher.callbackFor('q2')();
        release();
        await done;
        await flush();
        expect(runs).toEqual([entries, ['e2']]);
    });

    // #1774 CodeRabbit: the click waits for the file being sent, and an unlock
    // in between ends it; the row says so and a new Retry sends it.
    it.each([true, false])('Retry pressed while the batch runs is sent only if the click still counts (%s)', async counts => {
        const runs: string[][] = [];
        const expired: string[] = [];
        let release: () => void = () => {};
        const gate = new Promise<void>(resolve => { release = resolve; });
        let still = true;
        const dispatcher = createFileBatchDispatcher({
            ids, entries, firstStartRunsAll: false, statusOf: () => 'pending',
            run: async (batch: string[], runIds: string[]) => { runs.push(batch); await gate; return new Set(runIds.length > 1 ? runIds.filter(id => id !== 'q2') : runIds); },
            gesture: () => () => still,
            expired: id => { expired.push(id); },
        });
        const done = dispatcher.launchAll();
        dispatcher.callbackFor('q2')();
        still = counts;
        release();
        await done;
        await flush();
        expect(runs).toEqual(counts ? [entries, ['e2']] : [entries]);
        expect(expired).toEqual(counts ? [] : ['q2']);
        if (!counts) {
            dispatcher.callbackFor('q2')();
            await flush();
            expect(runs).toEqual([entries, ['e2']]);
        }
    });

    it('a file that landed is never sent twice, even if its row reads pending late', async () => {
        const { dispatcher, runs, status, release } = harness(true);
        for (const id of ids) dispatcher.callbackFor(id)();
        release();
        await flush();
        // Event lag: the queue has not caught up with q4's completion yet.
        status.set('q4', 'pending');
        await flush();
        expect(runs).toEqual([entries]);
    });
});

describe('a settled row stays settled (#591)', () => {
    // Late events used to reopen finished rows: a progress sample or a second
    // start after the row completed left a finished batch showing as still
    // transferring, and a late error overwrote the first, specific message.
    it('a completed row is not reopened by a late start', () => {
        const input = [makeItem('a', 'completed')];
        expect(updateTransferStatus(input, 'a', 'transferring', 0)[0].status).toBe('completed');
    });

    it('a completed row does not flip to error', () => {
        const input = [makeItem('a', 'completed')];
        expect(updateTransferStatus(input, 'a', 'error', undefined, 'late')[0].status).toBe('completed');
    });

    it('an errored row keeps its first message', () => {
        const input = [makeItem('a', 'error', { error: 'Permission denied' })];
        const next = updateTransferStatus(input, 'a', 'error', undefined, 'Transfer failed');
        expect(next[0].error).toBe('Permission denied');
    });

    it('an open row still moves to any state', () => {
        const input = [makeItem('a', 'pending'), makeItem('b', 'transferring')];
        expect(updateTransferStatus(input, 'a', 'transferring', 0)[0].status).toBe('transferring');
        expect(updateTransferStatus(input, 'b', 'error', undefined, 'x')[1].status).toBe('error');
        expect(updateTransferStatus(input, 'b', 'completed', 100)[1].status).toBe('completed');
    });

    it('a late progress sample does not reopen a finished row', () => {
        const input = [makeItem('a', 'completed'), makeItem('b', 'error', { error: 'x' })];
        expect(applyItemProgress(input, 'a', 40, 1000)[0].status).toBe('completed');
        expect(applyItemProgress(input, 'b', 40, 1000)[1].status).toBe('error');
    });

    it('progress moves an open row to transferring', () => {
        const next = applyItemProgress([makeItem('a', 'pending')], 'a', 40, 1000);
        expect(next[0]).toMatchObject({ status: 'transferring', progress: 40, speedBps: 1000 });
    });

    it('progress leaves a staged row staged (nothing runs before Start)', () => {
        expect(applyItemProgress([makeItem('a', 'staged')], 'a', 40)[0].status).toBe('staged');
    });
});

describe('rowForFileStart (#591)', () => {
    const file = { filename: 'f.bin', path: '/d/f.bin', type: 'download' as TransferType };

    it('a registered row wins over a same-named pending row', () => {
        const items = [makeItem('other', 'pending', { filename: 'f.bin', path: '/d/f.bin' })];
        expect(rowForFileStart('mine', items, file)).toBe('mine');
    });

    it('a registered row is used even before the queue lists it', () => {
        expect(rowForFileStart('mine', [], file)).toBe('mine');
    });

    it('without a registration it matches the pending row of the same file', () => {
        const items = [
            makeItem('done', 'completed', { filename: 'f.bin', path: '/d/f.bin', type: 'download' }),
            makeItem('up', 'pending', { filename: 'f.bin', path: '/d/f.bin', type: 'upload' }),
            makeItem('wait', 'pending', { filename: 'f.bin', path: '/d/f.bin', type: 'download' }),
        ];
        expect(rowForFileStart(undefined, items, file)).toBe('wait');
    });

    it('without a registration or a pending match it asks for a new row', () => {
        const items = [makeItem('x', 'pending', { filename: 'f.bin', path: '/other/f.bin' })];
        expect(rowForFileStart(undefined, items, file)).toBeNull();
    });
});

describe('rearmedOnUserAction (#591, cancel state across Stop, Start and Retry)', () => {
    const flush = () => new Promise(resolve => setTimeout(resolve, 0));
    // A runner that honours the frontend flag the way runSingles does: a row
    // reached while the flag is up is cancelled, never started.
    function setup() {
        const cancel = { batchCancelled: { current: false }, cancelLevel: { current: 0 } };
        const started: string[] = [];
        const cancelled: string[] = [];
        let stopAfter: string | null = null;
        const dispatcher = createFileBatchDispatcher({
            ids: ['a', 'b', 'c'],
            entries: ['A', 'B', 'C'],
            firstStartRunsAll: true,
            statusOf: () => 'pending',
            run: async (_entries: string[], runIds: string[]) => {
                const landed = new Set<string>();
                for (const id of runIds) {
                    await Promise.resolve();
                    if (cancel.batchCancelled.current) { cancelled.push(id); continue; }
                    started.push(id);
                    landed.add(id);
                    if (id === stopAfter) cancel.batchCancelled.current = true;
                }
                return landed;
            },
        });
        return { cancel, started, cancelled, dispatcher, stopAt: (id: string) => { stopAfter = id; } };
    }

    it('a Start after an earlier Stop runs the staged rows', async () => {
        const { cancel, started, cancelled, dispatcher } = setup();
        cancel.batchCancelled.current = true; // left up by a Stop on an earlier transfer
        cancel.cancelLevel.current = 1;
        rearmedOnUserAction(cancel, dispatcher.callbackFor('a'))();
        await flush();
        expect(started).toEqual(['a', 'b', 'c']);
        expect(cancelled).toEqual([]);
        expect(cancel.cancelLevel.current).toBe(0);
    });

    it('the flag left up by a Stop cancels the rows when nothing re-arms it (the defect)', async () => {
        const { cancel, started, cancelled, dispatcher } = setup();
        cancel.batchCancelled.current = true;
        dispatcher.callbackFor('a')();
        await flush();
        expect(started).toEqual([]);
        expect(cancelled).toEqual(['a', 'b', 'c']);
    });

    it('a Stop during the run still keeps the later rows from starting', async () => {
        const { cancel, started, cancelled, dispatcher, stopAt } = setup();
        stopAt('a');
        rearmedOnUserAction(cancel, dispatcher.callbackFor('a'))();
        await flush();
        expect(started).toEqual(['a']);
        expect(cancelled).toEqual(['b', 'c']);
    });
});

describe('retryAllFailed helper (#139)', () => {
    it('returns ids of failed items with errors and transitions them to pending', () => {
        const input = [
            makeItem('f1', 'error', { error: 'Connection lost' }),
            makeItem('c1', 'completed'),
            makeItem('f2', 'error', { error: 'Timeout' }),
        ];
        const { next, ids } = retryAllFailed(input, () => true);
        expect(ids).toEqual(['f1', 'f2']);
        expect(next.find(i => i.id === 'f1')?.status).toBe('pending');
        expect(next.find(i => i.id === 'f1')?.error).toBeUndefined();
        expect(next.find(i => i.id === 'f2')?.status).toBe('pending');
        expect(next.find(i => i.id === 'f2')?.error).toBeUndefined();
        expect(next.find(i => i.id === 'c1')?.status).toBe('completed');
    });

    it('excludes items cancelled by the user', () => {
        const input = [
            makeItem('stopped', 'error', { error: 'Stopped by user', cancelled: true }),
            makeItem('failed', 'error', { error: 'Connection reset' }),
        ];
        const { next, ids } = retryAllFailed(input, () => true);
        expect(ids).toEqual(['failed']);
        expect(next.find(i => i.id === 'stopped')?.status).toBe('error');
        expect(next.find(i => i.id === 'stopped')?.cancelled).toBe(true);
        expect(next.find(i => i.id === 'failed')?.status).toBe('pending');
    });

    it('excludes staged, transferring, and pending items', () => {
        const input = [
            makeItem('s1', 'staged'),
            makeItem('t1', 'transferring'),
            makeItem('p1', 'pending'),
            makeItem('f1', 'error', { error: 'Disk full' }),
        ];
        const { next, ids } = retryAllFailed(input, () => true);
        expect(ids).toEqual(['f1']);
        expect(next.find(i => i.id === 's1')?.status).toBe('staged');
        expect(next.find(i => i.id === 't1')?.status).toBe('transferring');
        expect(next.find(i => i.id === 'p1')?.status).toBe('pending');
    });

    it('returns empty ids and unchanged items when no failed rows exist', () => {
        const input = [
            makeItem('c1', 'completed'),
            makeItem('p1', 'pending'),
        ];
        const { next, ids } = retryAllFailed(input, () => true);
        expect(ids).toEqual([]);
        expect(next).toEqual(input);
    });

    // CodeRabbit #1685 (7AOOvB): a failed row restored from the journal must
    // be requeued by bulk retry: its id is returned, `restored` is cleared,
    // and the row counts as active for the quit guard before callbacks run.
    it('requeues a failed restored row and counts it as interruptible', () => {
        const input = [
            makeItem('r1', 'error', { error: 'Connection lost', restored: true }),
            makeItem('c1', 'completed'),
        ];
        expect(isInterruptibleTransfer(input[0])).toBe(false);
        const { next, ids } = retryAllFailed(input, () => true);
        expect(ids).toEqual(['r1']);
        const row = next.find(i => i.id === 'r1');
        expect(row?.status).toBe('pending');
        expect(row?.restored).toBe(false);
        expect(isInterruptibleTransfer(row!)).toBe(true);
    });
});

