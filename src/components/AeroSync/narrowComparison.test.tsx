// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later

import * as React from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { PlanTabContent } from './PlanTabContent';
import { createTabStateStore, TabStateStoreContext } from './tabStateStore';
import { useAeroSyncContextActions, type AeroSyncState } from './useAeroSyncContextActions';
import { compareEntries } from '../../utils/compareEndpoints';

const mocks = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: mocks.invoke }));
vi.mock('../../i18n', () => ({ useTranslation: () => (key: string) => key }));

const result = compareEntries(
    [{ name: 'keep.txt', isDir: false, size: 10 }, { name: '.stfolder', isDir: true, size: 0 }],
    [],
);
const backup = '.aeroftp-versions';
const roots: Root[] = [];
let host: HTMLDivElement;
const render = async (node: React.ReactElement) => {
    const root = createRoot(host); roots.push(root);
    await React.act(async () => root.render(node));
};
const button = (key: string) => Array.from(host.querySelectorAll('button')).find(b => b.textContent?.includes(key));

beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    host = document.createElement('div'); document.body.append(host);
    mocks.invoke.mockReset();
    mocks.invoke.mockImplementation(async (cmd: string) => {
        if (cmd === 'load_sync_profiles_cmd') return [];
        if (cmd === 'sync_backup_validate') return { status: 'valid', dir: backup, ancestors: [] };
        throw new Error(`Unexpected IPC ${cmd}`);
    });
});
afterEach(async () => {
    await React.act(async () => roots.splice(0).forEach(root => root.unmount()));
    host.remove();
});

describe('the Plan notice for a compare made with other settings', () => {
    const plan = async (
        field: string, compareExcludes: string[], compareBackupDir: string | undefined,
        onNarrowComparison: (() => Promise<void>) | undefined = vi.fn(async () => undefined),
        narrowRefusal?: { userExcludes: string[]; backupDir: string; message: string },
    ) => {
        const store = createTabStateStore();
        store.set('sync.exclude', field);
        await render(React.createElement(TabStateStoreContext.Provider, { value: store },
            React.createElement(PlanTabContent, {
                result, pairKind: 'local-local', canExecute: true, onExecute: vi.fn(), onRescan: vi.fn(),
                compareExcludes, compareBackupDir, onNarrowComparison, narrowRefusal,
            })));
        return onNarrowComparison;
    };

    it('offers to filter when the settings only add an exclusion, with no scan', async () => {
        const narrow = await plan('.stfolder', [], backup);
        expect(host.textContent).toContain('aerosync.narrowAvailable');
        await React.act(async () => button('aerosync.narrowApply')!.click());
        expect(narrow).toHaveBeenCalledWith({ userExcludes: ['.stfolder'], backupDir: backup });
    });

    it('says the scan never read the files when an exclusion goes away', async () => {
        await plan('', ['*.tmp'], backup);
        expect(host.textContent).toContain('aerosync.rescanBringsBack');
        expect(button('aerosync.narrowApply')).toBeUndefined();
    });

    it('says a compare of the panel listings applied nothing', async () => {
        await plan('.stfolder', [], undefined);
        expect(host.textContent).toContain('aerosync.rescanFlat');
        expect(button('aerosync.narrowApply')).toBeUndefined();
    });

    it.each(['pending', 'rejected', 'invalid'] as const)(
        'blocks a flat comparison while backup validation is %s, with backup off',
        async validation => {
            mocks.invoke.mockImplementation(async (cmd: string) => {
                if (cmd === 'load_sync_profiles_cmd') return [];
                if (cmd === 'sync_backup_validate') {
                    if (validation === 'pending') return new Promise(() => {});
                    if (validation === 'rejected') throw new Error('validation unavailable');
                    return { status: 'invalid', code: 'name', message: 'invalid backup folder' };
                }
                throw new Error(`Unexpected IPC ${cmd}`);
            });
            const execute = vi.fn();
            const flat = compareEntries([{ name: '.env', isDir: false, size: 10 }], []);
            await render(React.createElement(PlanTabContent, {
                result: flat, pairKind: 'local-local', canExecute: true, onExecute: execute,
                compareExcludes: [], compareBackupDir: undefined,
            }));
            expect(host.textContent).toContain('aerosync.rescanFlat');
            const executeButton = button('aerosync.execute')!;
            expect(executeButton.disabled).toBe(true);
            await React.act(async () => executeButton.click());
            expect(execute).not.toHaveBeenCalled();
        },
    );

    it('keeps a full comparison with matching scan settings executable', async () => {
        const execute = vi.fn();
        await render(React.createElement(PlanTabContent, {
            result, pairKind: 'local-local', canExecute: true, onExecute: execute,
            compareExcludes: [], compareBackupDir: backup,
        }));
        const executeButton = button('aerosync.execute')!;
        expect(executeButton.disabled).toBe(false);
        await React.act(async () => executeButton.click());
        expect(execute).toHaveBeenCalledTimes(1);
    });

    it('shows a refusal for the settings it refused, and not for the next ones', async () => {
        const refusal = { userExcludes: ['['], backupDir: backup, message: 'invalid exclude pattern' };
        await plan('[', [], backup, undefined, refusal);
        expect(host.textContent).toContain('invalid exclude pattern');
        await React.act(async () => roots.splice(0).forEach(root => root.unmount()));
        await plan('.stfolder', [], backup, undefined, refusal);
        expect(host.textContent).not.toContain('invalid exclude pattern');
    });

    it('does not ask for a rescan it withholds while a restore runs', async () => {
        const store = createTabStateStore();
        store.set('sync.exclude', '.stfolder');
        await render(React.createElement(TabStateStoreContext.Provider, { value: store },
            React.createElement(PlanTabContent, {
                result, pairKind: 'local-local', canExecute: true, onExecute: vi.fn(),
                compareExcludes: [], compareBackupDir: backup,
            })));
        expect(host.textContent).toContain('aerosync.narrowAfterRestore');
        expect(host.textContent).not.toContain('aerosync.rescanBringsBack');
        expect(button('aerosync.narrowApply')).toBeUndefined();
    });
});

describe('narrowComparison', () => {
    const context = (): AeroSyncState => ({
        initialTab: 'plan',
        context: { pairKind: 'local-local', compareResult: result, compareLoading: false, leftLabel: 'l', rightLabel: 'r', compareExcludes: [], compareBackupDir: backup },
    });
    let state: AeroSyncState | null;
    let actions: ReturnType<typeof useAeroSyncContextActions>;
    const sequence = { current: 0 };
    const Harness = () => {
        const [current, setCurrent] = React.useState(state);
        state = current;
        actions = useAeroSyncContextActions(current, setCurrent, sequence);
        return null;
    };
    const leftOut = (answer: boolean[]) => mocks.invoke.mockImplementation(async () => answer);

    it('forgets a failed scan when the comparison is invalidated', async () => {
        state = context();
        state.context = { ...state.context, compareResult: null, compareFailed: true, compareRefused: 'unreadable' };
        await render(React.createElement(Harness));
        await React.act(async () => actions.invalidateComparison());
        expect(state!.context.compareFailed).toBeUndefined();
        expect(state!.context.compareRefused).toBeUndefined();
    });

    it('drops the rows and records what the compare now applies', async () => {
        state = context();
        await render(React.createElement(Harness));
        leftOut(result.entries.map((entry) => entry.name === '.stfolder'));
        await React.act(async () => actions.narrowComparison(['.stfolder'], backup));
        expect(mocks.invoke).toHaveBeenCalledWith('compare_paths_left_out', expect.objectContaining({
            paths: expect.arrayContaining([{ local_path: '.stfolder', remote_path: '.stfolder', is_dir: true }]),
        }));
        expect(state!.context.compareResult!.entries.map((entry) => entry.name)).toEqual(['keep.txt']);
        expect(state!.context.compareExcludes).toEqual(['.stfolder']);
        expect(state!.context.compareNarrowed).toBe(true);
    });

    it('keeps naming what the scan left out, except what the new settings exclude', async () => {
        state = context();
        const scanned = { ...result, leftOut: ['album/link', '.stfolder-link'] };
        state.context = { ...state.context, compareResult: scanned };
        await render(React.createElement(Harness));
        leftOut([...scanned.entries.map(() => false), false, true]);
        await React.act(async () => actions.narrowComparison(['.stfolder*'], backup));
        expect(mocks.invoke).toHaveBeenCalledWith('compare_paths_left_out', expect.objectContaining({
            paths: expect.arrayContaining([{ local_path: 'album/link', remote_path: 'album/link', is_dir: false }]),
        }));
        expect(state!.context.compareResult!.leftOut).toEqual(['album/link']);
        expect(state!.context.compareResult!.entries).toHaveLength(scanned.entries.length);
    });

    it('asks about the saved versions as what they are, and stops naming the ones now excluded', async () => {
        state = context();
        const scanned = { ...result, leftOut: ['album/link'], savedVersions: ['.aeroversions', 'cloud/.aeroversions'] };
        state.context = { ...state.context, compareResult: scanned };
        await render(React.createElement(Harness));
        leftOut([...scanned.entries.map(() => false), false, false, true]);
        await React.act(async () => actions.narrowComparison(['cloud'], backup));
        const asked = mocks.invoke.mock.calls.find(([cmd]) => cmd === 'compare_paths_left_out')![1] as { paths: unknown[] };
        expect(asked.paths.slice(scanned.entries.length)).toEqual([
            { local_path: 'album/link', remote_path: 'album/link', is_dir: false },
            { local_path: '.aeroversions', remote_path: '.aeroversions', is_dir: true, saved_versions: true },
            { local_path: 'cloud/.aeroversions', remote_path: 'cloud/.aeroversions', is_dir: true, saved_versions: true },
        ]);
        expect(state!.context.compareResult!.savedVersions).toEqual(['.aeroversions']);
        expect(state!.context.compareResult!.leftOut).toEqual(['album/link']);
    });

    it('lets a scan started meanwhile win', async () => {
        state = context();
        await render(React.createElement(Harness));
        mocks.invoke.mockImplementation(async () => {
            sequence.current += 1;
            return result.entries.map(() => true);
        });
        await React.act(async () => actions.narrowComparison(['.stfolder'], backup));
        expect(state!.context.compareResult).toBe(result);
        expect(state!.context.compareNarrowed).toBeUndefined();
    });

    it('records a refused pattern with its settings and leaves the compare alone', async () => {
        state = context();
        await render(React.createElement(Harness));
        mocks.invoke.mockImplementation(async () => { throw new Error('invalid exclude pattern'); });
        await React.act(async () => actions.narrowComparison(['['], backup));
        expect(state!.context.compareResult).toBe(result);
        expect(state!.context.compareNarrowRefusal).toEqual({
            userExcludes: ['['], backupDir: backup, message: 'Error: invalid exclude pattern',
        });
    });

    it('counts only the latest of two requests, whichever answers first', async () => {
        state = context();
        await render(React.createElement(Harness));
        const answers: Array<{ resolve: (value: boolean[]) => void; reject: (error: Error) => void }> = [];
        mocks.invoke.mockImplementation(() => new Promise((resolve, reject) => answers.push({ resolve, reject })));
        let first: Promise<void> = Promise.resolve();
        let second: Promise<void> = Promise.resolve();
        await React.act(async () => {
            first = actions.narrowComparison(['old'], backup);
            second = actions.narrowComparison(['.stfolder'], backup);
        });
        await React.act(async () => {
            answers[0].reject(new Error('late refusal'));
            await first;
        });
        expect(state!.context.compareNarrowRefusal).toBeUndefined();
        await React.act(async () => {
            answers[1].resolve(result.entries.map((entry) => entry.name === '.stfolder'));
            await second;
        });
        expect(state!.context.compareExcludes).toEqual(['.stfolder']);
    });
});
