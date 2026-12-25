// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement, useEffect, useLayoutEffect } from 'react';
import { noteUnlock, unlockCount, unlocksSettled } from '../utils/unlockCount';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { TransferQueue, useTransferQueue, type TransferItem } from './TransferQueue';
import { I18nProvider } from '../i18n';

let root: Root | null = null;
let host: HTMLDivElement | null = null;

beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
});

afterEach(async () => {
    await act(async () => root?.unmount());
    host?.remove();
    root = null;
    host = null;
});

describe('useTransferQueue retryAllFailed (#139)', () => {
    it.each(['single', 'all'] as const)('runs the actual queued executor on %s Retry before React commits', async mode => {
        const { transformWithOxc } = await import('vite'); const { default: app } = await import('../App.tsx?raw');
        const start = app.indexOf('  const boundToQueuedServer =');
        const end = app.indexOf('\n  /** Whether two connections', start);
        const { code } = await transformWithOxc(app.slice(start, end), 'synchronous-retry-executor.ts');
        let queue!: ReturnType<typeof useTransferQueue>;
        const Probe = () => { queue = useTransferQueue(); return null; };
        await act(async () => { root!.render(createElement(Probe)); });
        let id = '';
        await act(async () => { id = queue.addItem('file.txt', '/file.txt', 100, 'upload'); queue.failTransfer(id, 'Timeout'); });
        const beforeRetry = queue;
        const context = { useLatestCallback: (fn: unknown) => fn, unlockCount, unlocksSettled, syncCancelPendingRef: { current: null },
            syncRunnerPendingRef: { current: null }, stopCountRef: { current: 0 }, queuedTargetProblem: () => null,
            transferQueue: beforeRetry, t: (key: string) => key };
        const bind = new Function(...Object.keys(context), `${code};return boundToQueuedServer;`)(...Object.values(context));
        const executor = vi.fn();
        await act(async () => {
            if (mode === 'single') beforeRetry.retryItem(id); else expect(beforeRetry.retryAllFailed(() => true)).toEqual([id]);
            expect(beforeRetry.items.find(item => item.id === id)?.status).toBe('error');
            expect(beforeRetry.getItemNow(id)?.status).toBe('pending');
            const executing = bind({}, id, executor)();
            expect(executor).toHaveBeenCalledOnce();
            await executing;
        });
    });

    // A staged Start waits for a sync run to end; a Stop during that wait
    // settles the row as cancelled instead of leaving it pending.
    it('cancels a staged row stopped while it waited for a sync run', async () => {
        const { transformWithOxc } = await import('vite'); const { default: app } = await import('../App.tsx?raw');
        const start = app.indexOf('  const boundToQueuedServer =');
        const end = app.indexOf('\n  /** Whether two connections', start);
        const { code } = await transformWithOxc(app.slice(start, end), 'stopped-while-waiting.ts');
        let queue!: ReturnType<typeof useTransferQueue>;
        const Probe = () => { queue = useTransferQueue(); return null; };
        await act(async () => { root!.render(createElement(Probe)); });
        let id = '';
        await act(async () => { id = queue.addItem('file.txt', '/file.txt', 100, 'upload', { staged: true }); });
        let endRun!: () => void;
        const syncRun = new Promise<void>(resolve => { endRun = resolve; });
        const stopCountRef = { current: 0 };
        const context = { useLatestCallback: (fn: unknown) => fn, unlockCount, unlocksSettled, syncCancelPendingRef: { current: null },
            syncRunnerPendingRef: { current: syncRun as Promise<void> | null }, stopCountRef, queuedTargetProblem: () => null,
            transferQueue: queue, t: (key: string) => key };
        const bind = new Function(...Object.keys(context), `${code};return boundToQueuedServer;`)(...Object.values(context));
        const executor = vi.fn();
        await act(async () => {
            queue.startStaged(id);
            const waiting = bind({}, id, executor)();
            stopCountRef.current++;
            context.syncRunnerPendingRef.current = null;
            endRun();
            await waiting;
        });
        expect(executor).not.toHaveBeenCalled();
        const row = queue.getItemNow(id);
        expect(row?.status).not.toBe('pending');
        expect(row?.cancelled).toBeTruthy();
    });

    // #1774 CodeRabbit: the unlock renews the target the executor reads, so a
    // Start clicked before the lock wrote without a click made after it.
    it.each([true, false])('sends a staged row that waited for a sync run only if nothing was unlocked meanwhile (unlocked %s)', async unlocked => {
        const { transformWithOxc } = await import('vite'); const { default: app } = await import('../App.tsx?raw');
        const start = app.indexOf('  const boundToQueuedServer =');
        const end = app.indexOf('\n  /** Whether two connections', start);
        const { code } = await transformWithOxc(app.slice(start, end), 'unlocked-while-waiting.ts');
        let queue!: ReturnType<typeof useTransferQueue>;
        const Probe = () => { queue = useTransferQueue(); return null; };
        await act(async () => { root!.render(createElement(Probe)); });
        let id = '';
        await act(async () => { id = queue.addItem('file.txt', '/file.txt', 100, 'upload', { staged: true }); });
        let endRun!: () => void;
        const context = { useLatestCallback: (fn: unknown) => fn, unlockCount, unlocksSettled, syncCancelPendingRef: { current: null },
            syncRunnerPendingRef: { current: new Promise<void>(resolve => { endRun = resolve; }) as Promise<void> | null }, stopCountRef: { current: 0 }, queuedTargetProblem: () => null,
            transferQueue: queue, t: (key: string) => key };
        const bind = new Function(...Object.keys(context), `${code};return boundToQueuedServer;`)(...Object.values(context));
        const executor = vi.fn();
        await act(async () => {
            queue.startStaged(id);
            const waiting = bind({}, id, executor)();
            if (unlocked) noteUnlock();
            context.syncRunnerPendingRef.current = null;
            endRun();
            await waiting;
        });
        expect(executor).toHaveBeenCalledTimes(unlocked ? 0 : 1);
        expect(queue.getItemNow(id)).toMatchObject(unlocked ? { status: 'error', error: 'toast.remoteTargetChanged' } : { status: 'pending' });
        // The click after the unlock runs.
        await act(async () => { queue.retryItem(id); await bind({}, id, executor)(); });
        expect(executor).toHaveBeenCalledTimes(unlocked ? 1 : 2);
    });

    it.each([['single', true], ['single', false], ['all', true], ['all', false]] as const)('%s Retry waiting for a sync run (unlocked meanwhile: %s)', async (mode, unlocked) => {
        const { transformWithOxc } = await import('vite'); const { default: app } = await import('../App.tsx?raw');
        const from = app.indexOf(mode === 'single' ? 'onRetryItem={async (id: string) => {' : '  const retryAllFailedItems = async () => {');
        const to = mode === 'single' ? app.indexOf('\n          onStartItem=', from) : app.indexOf('\n  };', from) + 5;
        const source = mode === 'single' ? `const retry = ${app.slice(from, to).trim().slice('onRetryItem={'.length, -1)};` : `${app.slice(from, to)}; const retry = retryAllFailedItems;`;
        const { code } = await transformWithOxc(source, 'retry-unlocked-while-waiting.ts');
        let endRun!: () => void;
        const callback = vi.fn();
        const transferQueue = { getItemNow: () => ({ status: 'error' }), retryItem: vi.fn(), retryAllFailed: vi.fn(() => ['a']) };
        const context = { unlockCount, unlocksSettled, syncCancelPendingRef: { current: null }, stopCountRef: { current: 0 }, batchCancelledRef: { current: false },
            syncRunnerPendingRef: { current: new Promise<void>(resolve => { endRun = resolve; }) as Promise<void> | null },
            transferQueue, retryCallbacksRef: { current: new Map([['a', callback]]) }, notify: { error: vi.fn() }, t: (key: string) => key };
        const retry = new Function(...Object.keys(context), `${code};return retry;`)(...Object.values(context));
        const waiting = retry('a');
        if (unlocked) noteUnlock();
        context.syncRunnerPendingRef.current = null;
        endRun();
        await waiting;
        expect(context.notify.error.mock.calls).toEqual(unlocked ? [['toast.remoteTargetChanged']] : []);
        // Left as it was: still failed, with its own message, for a new Retry.
        expect(transferQueue.retryItem.mock.calls.length + transferQueue.retryAllFailed.mock.calls.length).toBe(unlocked ? 0 : 1);
        if (mode === 'all') expect(callback).toHaveBeenCalledTimes(unlocked ? 0 : 1);
    });

    // Resume All of a restored row while a sync run holds the session, then
    // Stop: the restored retry settles its row as cancelled too.
    it('cancels a restored row whose resume was stopped while a sync run held it', async () => {
        const { transformWithOxc } = await import('vite'); const { default: app } = await import('../App.tsx?raw');
        const start = app.indexOf('  const retryRestoredEntry = useLatestCallback(');
        const end = app.indexOf('\n\n  // Queues the restorable entries of an account\'s journal.', start);
        const { code } = await transformWithOxc(app.slice(start, end), 'restored-stopped-while-waiting.ts');
        let queue!: ReturnType<typeof useTransferQueue>;
        const Probe = () => { queue = useTransferQueue(); return null; };
        await act(async () => { root!.render(createElement(Probe)); });
        let id = '';
        await act(async () => { id = queue.addItem('file.txt', '/file.txt', 100, 'download'); });
        let endRun!: () => void;
        const syncRun = new Promise<void>(resolve => { endRun = resolve; });
        const stopCountRef = { current: 0 };
        const downloadFile = vi.fn();
        const context = { useLatestCallback: (fn: unknown) => fn, unlockCount, unlocksSettled, syncCancelPendingRef: { current: null },
            syncRunnerPendingRef: { current: syncRun as Promise<void> | null }, stopCountRef,
            transferQueue: queue, t: (key: string) => key, downloadFile, uploadFile: vi.fn() };
        const retry = new Function(...Object.keys(context), `${code};return retryRestoredEntry;`)(...Object.values(context));
        await act(async () => {
            const waiting = retry(id, { direction: 'download', remote_path: '/file.txt', local_path: '/tmp/file.txt' });
            stopCountRef.current++;
            context.syncRunnerPendingRef.current = null;
            endRun();
            await waiting;
        });
        expect(downloadFile).not.toHaveBeenCalled();
        const row = queue.getItemNow(id);
        expect(row?.status).not.toBe('pending');
        expect(row?.cancelled).toBeTruthy();
    });

    it('forgets a removed staged Start synchronously even through an older hook result', async () => {
        let queue!: ReturnType<typeof useTransferQueue>;
        const Probe = () => { queue = useTransferQueue(); return null; };
        await act(async () => { root!.render(createElement(Probe)); });
        let id = '';
        await act(async () => { id = queue.addItem('file.txt', '/file.txt', 100, 'upload', { staged: true }); });
        const staged = queue;
        await act(async () => {
            staged.startStaged(id);
            expect(staged.getItemNow(id)?.status).toBe('pending');
            staged.removeItem(id);
            expect(staged.getItemNow(id)).toBeUndefined();
        });
    });

    it('exposes Retry activity synchronously before React publishes the next render', async () => {
        let queue!: ReturnType<typeof useTransferQueue>;
        const Probe = () => { queue = useTransferQueue(); return null; };
        await act(async () => { root!.render(createElement(Probe)); });
        let id = '';
        await act(async () => { id = queue.addItem('file.txt', '/file.txt', 100, 'upload'); queue.failTransfer(id, 'Timeout'); });
        const beforeRetry = queue;
        expect(beforeRetry.hasActiveTransfers).toBe(false);
        await act(async () => {
            beforeRetry.retryItem(id);
            expect(beforeRetry.hasActiveTransfers).toBe(false);
            expect(beforeRetry.hasActiveTransfersNow()).toBe(true);
            beforeRetry.stopAll();
            expect(beforeRetry.hasActiveTransfersNow()).toBe(false);
        });
    });

    it('returns failed IDs synchronously and transitions rows to pending', async () => {
        let queue!: ReturnType<typeof useTransferQueue>;
        const Probe = () => {
            queue = useTransferQueue();
            return null;
        };

        await act(async () => {
            root!.render(createElement(Probe));
        });

        let id1 = '';
        let id2 = '';
        let id3 = '';

        await act(async () => {
            id1 = queue.addItem('file1.txt', '/file1.txt', 100, 'upload');
            id2 = queue.addItem('file2.txt', '/file2.txt', 200, 'upload');
            id3 = queue.addItem('file3.txt', '/file3.txt', 300, 'upload');
        });

        await act(async () => {
            queue.failTransfer(id1, 'Network timeout');
            queue.completeTransfer(id2);
            queue.failTransfer(id3, 'Server 500');
        });

        expect(queue.items.find(i => i.id === id1)?.status).toBe('error');
        expect(queue.items.find(i => i.id === id2)?.status).toBe('completed');
        expect(queue.items.find(i => i.id === id3)?.status).toBe('error');

        let returnedIds: string[] = [];
        await act(async () => {
            // Snapshot immediately at call time to verify synchronous return and prevent
            // a mutated reference from passing by being populated later inside an updater.
            returnedIds = [...queue.retryAllFailed(() => true)];
        });

        // Must return synchronous IDs matching the failed non-cancelled rows
        expect(returnedIds).toEqual([id1, id3]);

        // State update must transition those rows to pending with error cleared
        expect(queue.items.find(i => i.id === id1)?.status).toBe('pending');
        expect(queue.items.find(i => i.id === id1)?.error).toBeUndefined();
        expect(queue.items.find(i => i.id === id2)?.status).toBe('completed');
        expect(queue.items.find(i => i.id === id3)?.status).toBe('pending');
        expect(queue.items.find(i => i.id === id3)?.error).toBeUndefined();
    });

    it('returns empty array synchronously when no rows failed', async () => {
        let queue!: ReturnType<typeof useTransferQueue>;
        const Probe = () => {
            queue = useTransferQueue();
            return null;
        };

        await act(async () => {
            root!.render(createElement(Probe));
        });

        await act(async () => {
            const id = queue.addItem('file.txt', '/file.txt', 100, 'upload');
            queue.completeTransfer(id);
        });

        let returnedIds: string[] = ['sentinel'];
        await act(async () => {
            returnedIds = [...queue.retryAllFailed(() => true)];
        });

        expect(returnedIds).toEqual([]);
    });

    it('excludes cancelled items from retryAllFailed', async () => {
        let queue!: ReturnType<typeof useTransferQueue>;
        const Probe = () => {
            queue = useTransferQueue();
            return null;
        };

        await act(async () => {
            root!.render(createElement(Probe));
        });

        let id1 = '';
        let id2 = '';

        await act(async () => {
            id1 = queue.addItem('stopped.txt', '/stopped.txt', 100, 'upload');
            id2 = queue.addItem('failed.txt', '/failed.txt', 200, 'upload');
        });

        await act(async () => {
            queue.cancelTransfer(id1, 'Stopped by user');
            queue.failTransfer(id2, 'Connection reset');
        });

        let returnedIds: string[] = [];
        await act(async () => {
            // Snapshot immediately at call time to verify synchronous return and prevent
            // a mutated reference from passing by being populated later inside an updater.
            returnedIds = [...queue.retryAllFailed(() => true)];
        });

        expect(returnedIds).toEqual([id2]);
        expect(queue.items.find(i => i.id === id1)?.status).toBe('error');
        expect(queue.items.find(i => i.id === id1)?.cancelled).toBe(true);
        expect(queue.items.find(i => i.id === id2)?.status).toBe('pending');
    });

    it('returns failed IDs when failTransfer and retryAllFailed are called in the same batch', async () => {
        let queue!: ReturnType<typeof useTransferQueue>;
        const Probe = () => {
            queue = useTransferQueue();
            return null;
        };

        await act(async () => {
            root!.render(createElement(Probe));
        });

        let id1 = '';
        await act(async () => {
            id1 = queue.addItem('file1.txt', '/file1.txt', 100, 'upload');
        });

        let returnedIds: string[] = [];
        await act(async () => {
            // failTransfer and retryAllFailed executed in the same synchronous act tick
            queue.failTransfer(id1, 'Network dropped');
            returnedIds = [...queue.retryAllFailed(() => true)];
        });

        expect(returnedIds).toEqual([id1]);
        expect(queue.items.find(i => i.id === id1)?.status).toBe('pending');
    });

    it('excludes removed items when removeItem and retryAllFailed are called in the same batch', async () => {
        let queue!: ReturnType<typeof useTransferQueue>;
        const Probe = () => {
            queue = useTransferQueue();
            return null;
        };

        await act(async () => {
            root!.render(createElement(Probe));
        });

        let id1 = '';
        let id2 = '';
        await act(async () => {
            id1 = queue.addItem('file1.txt', '/file1.txt', 100, 'upload');
            id2 = queue.addItem('file2.txt', '/file2.txt', 200, 'upload');
        });

        await act(async () => {
            queue.failTransfer(id1, 'Error 1');
            queue.failTransfer(id2, 'Error 2');
        });

        let returnedIds: string[] = [];
        await act(async () => {
            // removeItem and retryAllFailed in the same synchronous act tick
            queue.removeItem(id1);
            returnedIds = [...queue.retryAllFailed(() => true)];
        });

        expect(returnedIds).toEqual([id2]);
        expect(queue.items.find(i => i.id === id1)).toBeUndefined();
        expect(queue.items.find(i => i.id === id2)?.status).toBe('pending');
    });

    it('preserves updates occurring between commit and passive effects without lost updates', async () => {
        let queue!: ReturnType<typeof useTransferQueue>;
        let armed = false;
        let m1 = false;
        let m2 = false;
        let idA = '';
        let idB = '';

        const Probe = () => {
            queue = useTransferQueue();
            const aTransferring = queue.items.find(i => i.id === idA)?.status === 'transferring';

            useLayoutEffect(() => {
                if (armed && aTransferring && !m1) {
                    m1 = true;
                    queue.failTransfer(idB, 'M1');
                }
            });

            useEffect(() => {
                if (armed && m1 && !m2) {
                    m2 = true;
                    queue.failTransfer(idA, 'M2');
                }
            });

            return null;
        };

        await act(async () => {
            root!.render(createElement(Probe));
        });

        await act(async () => {
            idA = queue.addItem('fileA.txt', '/fileA.txt', 100, 'upload');
            idB = queue.addItem('fileB.txt', '/fileB.txt', 200, 'upload');
        });

        await act(async () => {
            armed = true;
            queue.startTransfer(idA);
        });

        await act(async () => {});

        expect(queue.items.find(i => i.id === idB)?.status).toBe('error');
        expect(queue.items.find(i => i.id === idB)?.error).toBe('M1');
        expect(queue.items.find(i => i.id === idA)?.status).toBe('error');
        expect(queue.items.find(i => i.id === idA)?.error).toBe('M2');
    });

    // An AeroSync row, and one a folder transfer added file by file, register
    // no action: back to pending, nothing would ever start them.
    it('leaves a failed row with no action to repeat as it failed', async () => {
        let queue!: ReturnType<typeof useTransferQueue>;
        const Probe = () => { queue = useTransferQueue(); return null; };
        await act(async () => { root!.render(createElement(Probe)); });
        let repeatable = '', synced = '';
        await act(async () => {
            repeatable = queue.addItem('a.txt', '/a.txt', 1, 'upload'); synced = queue.addItem('b.txt', '/b.txt', 1, 'download', { plannedSync: true });
            queue.failTransfer(repeatable, 'Timeout'); queue.failTransfer(synced, 'Refused');
        });
        await act(async () => { expect(queue.retryAllFailed(id => id === repeatable)).toEqual([repeatable]); });
        expect(queue.getItemNow(repeatable)?.status).toBe('pending');
        expect(queue.getItemNow(synced)).toMatchObject({ status: 'error', error: 'Refused' });
        await act(async () => { expect(queue.retryAllFailed(() => false)).toEqual([]); });
    });

    it('offers Retry, on the row and in both menus, only where there is an action to repeat', async () => {
        const row = (id: string, more: Partial<TransferItem> = {}): TransferItem =>
            ({ id, filename: `${id}.txt`, path: `/${id}.txt`, size: 1, status: 'error', type: 'download', error: 'Refused', ...more });
        const show = (items: TransferItem[], actions: string[]) => act(async () => {
            root!.render(createElement(I18nProvider, null, createElement(TransferQueue, {
                key: items.map(item => item.id).join(), items, isVisible: true, onToggle: () => {}, onRetryItem: () => {}, onRetryAllFailed: () => {},
                canRetryItem: (id: string) => actions.includes(id),
            })));
        });
        const shown = (id: string) => host!.querySelector(`[data-transfer-id="${id}"]`)!;
        const onRow = (id: string) => !!shown(id).querySelector('button[title="Retry"]');
        const inMenu = async (id: string) => {
            await act(async () => { shown(id).dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, cancelable: true })); });
            return [...document.querySelectorAll('.fixed.z-\\[200\\] button')].some(button => button.textContent === 'Retry');
        };
        const retryAll = async () => {
            const has = () => [...document.querySelectorAll<HTMLButtonElement>('button')].find(button => button.textContent === 'Retry All Failed');
            for (const button of host!.querySelectorAll<HTMLButtonElement>('button')) { if (has()) break; if (!button.title.match(/minimize|copy/i)) await act(async () => button.click()); }
            return has()!;
        };
        await show([row('sent'), row('synced', { isPlannedSync: true }), row('restored', { status: 'pending', error: undefined, restored: true })], ['sent', 'restored']);
        expect(['sent', 'synced', 'restored'].map(onRow)).toEqual([true, false, true]);
        expect(await inMenu('sent')).toBe(true);
        expect(await inMenu('synced')).toBe(false);
        expect(await inMenu('restored')).toBe(true);
        await show([row('sent'), row('synced')], ['sent']);
        expect((await retryAll()).disabled).toBe(false);
        await show([row('synced')], []);
        expect((await retryAll()).disabled).toBe(true);
    });

    it.each(['single', 'all'] as const)('App: %s Retry asks which rows have an action, and leaves the others', async mode => {
        const { transformWithOxc } = await import('vite'); const { default: app } = await import('../App.tsx?raw');
        const from = app.indexOf(mode === 'single' ? 'onRetryItem={async (id: string) => {' : '  const retryAllFailedItems = async () => {');
        const to = mode === 'single' ? app.indexOf('\n          onStartItem=', from) : app.indexOf('\n  };', from) + 5;
        const canProp = app.match(/\n {10}canRetryItem=\{(.+)\}\n/)![1];
        const source = mode === 'single'
            ? `const retry = ${app.slice(from, to).trim().slice('onRetryItem={'.length, -1)}; const can = ${canProp};`
            : `${app.slice(from, to)}; const retry = retryAllFailedItems; const can = ${canProp};`;
        const { code } = await transformWithOxc(source, 'retry-without-an-action.ts');
        const callback = vi.fn();
        const transferQueue = { getItemNow: () => ({ status: 'error' }), retryItem: vi.fn(), retryAllFailed: vi.fn((can: (id: string) => boolean) => ['a', 'b'].filter(can)) };
        const context = { unlockCount, syncCancelPendingRef: { current: null }, stopCountRef: { current: 0 }, syncRunnerPendingRef: { current: null },
            transferQueue, retryCallbacksRef: { current: new Map([['a', callback]]) }, notify: { error: vi.fn() }, t: (key: string) => key };
        const { retry, can } = new Function(...Object.keys(context), `${code};return { retry, can };`)(...Object.values(context));
        expect(['a', 'b'].map(can)).toEqual([true, false]);
        if (mode === 'single') {
            await retry('b');
            expect(transferQueue.retryItem).not.toHaveBeenCalled();
            await retry('a');
            expect(transferQueue.retryItem.mock.calls).toEqual([['a']]);
        } else {
            await retry();
            expect(transferQueue.retryAllFailed.mock.results[0].value).toEqual(['a']);
        }
        expect(callback).toHaveBeenCalledOnce();
    });
});
