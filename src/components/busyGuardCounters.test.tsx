// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)
import { act, createElement } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import english from '../i18n/locales/en.json';
import { PluginBrowser } from './AISettings/PluginBrowser';
import { GitHubActionsBrowser } from './GitHubActionsBrowser';
import { FileVersionsDialog } from './FileVersionsDialog';
import { pickSave } from '../utils/pickPath';
import { VersionBrowser } from './Sync/VersionBrowser';
import { FileCommentsDialog } from './FileCommentsDialog';
import { BoxCollaboratorsDialog } from './BoxCollaboratorsDialog';
import { SharePermissionsDialog } from './SharePermissionsDialog';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => undefined) }));
vi.mock('../i18n', () => ({
    useTranslation: () => (key: string, params: Record<string, string | number> = {}) => Object.entries(params).reduce(
        (text, [name, value]) => text?.replace(`{${name}}`, String(value)),
        key.split('.').reduce<unknown>(
            (value, part) => (value as Record<string, unknown>)?.[part], english.translations,
        ) as string,
    ),
}));
vi.mock('../hooks/useDraggableModal', () => ({
    useDraggableModal: () => ({ panelProps: {}, dragHandleProps: {} }),
}));
vi.mock('../../hooks/useDraggableModal', () => ({
    useDraggableModal: () => ({ panelProps: {}, dragHandleProps: {} }),
}));
vi.mock('../hooks/useHumanizedLog', () => ({
    useHumanizedLog: () => ({ logRaw: () => 'log', updateEntry: () => undefined }),
}));
vi.mock('../../hooks/useHumanizedLog', () => ({
    useHumanizedLog: () => ({ logRaw: () => 'log', updateEntry: () => undefined }),
}));
vi.mock('../utils/pickPath', () => ({ pickFile: vi.fn(async () => null), pickSave: vi.fn(async () => null) }));
vi.mock('../../utils/pickPath', () => ({ pickFile: vi.fn(async () => null), pickSave: vi.fn(async () => null) }));

let root: Root;
let host: HTMLDivElement;

const deferred = <T,>() => {
    let resolve!: (v: T) => void;
    let reject!: (e?: unknown) => void;
    const promise = new Promise<T>((res, rej) => { resolve = res; reject = rej; });
    return { promise, resolve, reject };
};

const render = async (el: React.ReactElement) => {
    await act(async () => root.render(el));
};
const click = async (el: Element) => {
    await act(async () => { (el as HTMLElement).click(); });
};
const flush = async () => {
    await act(async () => { await Promise.resolve(); await Promise.resolve(); });
};
const xButton = () => [...host.querySelectorAll<HTMLButtonElement>('button')]
    .find(b => b.innerHTML.includes('lucide-x'));
const closeButton = () => host.querySelector<HTMLButtonElement>('button[aria-label="Close"], button[title="Close"]') ?? xButton();
const alertOpen = () => host.querySelector('[role=alertdialog]') !== null;

beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    vi.mocked(invoke).mockReset();
    host = document.createElement('div'); document.body.append(host); root = createRoot(host);
});
afterEach(async () => { await act(async () => root.unmount()); host.remove(); });

it('PluginBrowser: the guard stays busy until every install finishes', async () => {
    const entry = { id: 'p1', name: 'P1', version: '1.0', author: 'a', description: 'd',
        category: 'ai-tools', downloads: 0, stars: 0, repo_url: '', manifest_url: '', files: [] };
    const installs: ReturnType<typeof deferred>[] = [];
    vi.mocked(invoke).mockImplementation(async cmd => {
        if (cmd === 'fetch_plugin_registry') return [entry, { ...entry, id: 'p2', name: 'P2' }];
        if (cmd === 'install_plugin_from_registry') { const d = deferred<unknown>(); installs.push(d); return d.promise; }
        return [];
    });
    const onClose = vi.fn();
    await render(createElement(PluginBrowser, { isOpen: true, onClose, installedPluginIds: new Set<string>(), onInstalled: vi.fn() }));
    await flush();
    const installButtons = [...host.querySelectorAll('button')].filter(b => b.textContent?.trim() === 'Install');
    expect(installButtons.length).toBeGreaterThanOrEqual(2);
    await click(installButtons[0]);
    await click(installButtons[1]);
    // Each row stays disabled until its own request settles: a single
    // in-progress value re-enabled the first row when the second started.
    expect(installButtons[0].disabled).toBe(true);
    expect(installButtons[1].disabled).toBe(true);
    // First install settles while the second is still pending.
    await act(async () => { installs[0].resolve({}); });
    await click(closeButton()!);
    expect(alertOpen()).toBe(true);
    expect(onClose).not.toHaveBeenCalled();
    await act(async () => { installs[1].resolve({}); });
    await flush();
    await click(closeButton()!);
    expect(onClose).toHaveBeenCalledTimes(1);
});

it('GitHubActionsBrowser: the guard stays busy until every workflow action finishes', async () => {
    const run = (id: number, status: string, conclusion: string) => ({ id, name: `run${id}`, branch: 'main', sha: 'x',
        status, conclusion, event: 'push', run_number: id, display_title: `t${id}`, created_at: '', updated_at: '',
        duration_seconds: 1, html_url: '', actor_login: '', actor_avatar: '' });
    const actions: ReturnType<typeof deferred>[] = [];
    vi.mocked(invoke).mockImplementation(async (cmd) => {
        if (cmd === 'github_list_actions_runs') return [run(1, 'in_progress', ''), run(2, 'completed', 'failure')];
        const d = deferred<unknown>(); actions.push(d); return d.promise;
    });
    const onClose = vi.fn();
    await render(createElement(GitHubActionsBrowser, { isOpen: true, onClose }));
    await flush();
    const byTitle = (frag: string) => [...host.querySelectorAll<HTMLButtonElement>(`button[title*="${frag}"]`)];
    await click(byTitle('Cancel')[0]);
    await click(byTitle('Re-run failed')[0]);
    // Each row stays disabled until its own request settles: a single
    // in-progress value re-enabled the first row when the second started.
    expect(byTitle('Cancel')[0].disabled).toBe(true);
    expect(byTitle('Re-run failed')[0].disabled).toBe(true);
    await act(async () => { actions[0].resolve({}); });
    await flush();
    await click(closeButton()!);
    expect(alertOpen()).toBe(true);
    expect(onClose).not.toHaveBeenCalled();
    await act(async () => { actions[1].resolve({}); });
    await flush();
    await click(closeButton()!);
    expect(onClose).toHaveBeenCalledTimes(1);
});

it('FileVersionsDialog: the guard stays busy until every version operation finishes', async () => {
    const pending = new Map<string, ReturnType<typeof deferred>>();
    vi.mocked(invoke).mockImplementation(async (cmd, args) => {
        if (cmd === 'provider_list_versions') return [
            { id: 'v1', modified: null, size: 1, modified_by: null },
            { id: 'v2', modified: null, size: 1, modified_by: null },
            { id: 'v3', modified: null, size: 1, modified_by: null },
        ];
        const d = deferred<unknown>(); pending.set(`${cmd}:${(args as { versionId?: string }).versionId}`, d);
        return d.promise;
    });
    const onClose = vi.fn();
    await render(createElement(FileVersionsDialog, { generation: 7, guiTarget: 3, canRestore: true, filePath: '/f.txt', fileName: 'f.txt', onClose }));
    await flush();
    const restores = [...host.querySelectorAll<HTMLButtonElement>('button[title*="Restore"], button[title*="restore"]')];
    expect(restores.length).toBe(2);
    await click(restores[0]);
    await click(restores[1]);
    // Each row stays disabled until its own request settles: a single
    // in-progress value re-enabled the first row when the second started.
    expect(restores[0].disabled).toBe(true);
    expect(restores[1].disabled).toBe(true);
    await act(async () => { pending.get('provider_restore_version:v2')!.resolve({}); });
    await flush();
    await click(closeButton()!);
    expect(alertOpen()).toBe(true);
    expect(onClose).not.toHaveBeenCalled();
    await act(async () => { pending.get('provider_restore_version:v3')!.resolve({}); });
    await flush();
    await click(closeButton()!);
    expect(onClose).toHaveBeenCalledTimes(1);
});

it('FileVersionsDialog: every command carries the generation and the remote target it was opened on, a refused action is shown, and a refused restore or purge lists again', async () => {
    const calls: Array<[string, Record<string, unknown>]> = [];
    vi.mocked(pickSave).mockResolvedValueOnce('/tmp/f_v1.txt');
    vi.mocked(invoke).mockImplementation(async (cmd, args) => {
        calls.push([cmd, args as Record<string, unknown>]);
        if (cmd === 'provider_list_versions') return [
            { id: 'v1', modified: null, size: 1, modified_by: null },
            { id: 'v2', modified: null, size: 1, modified_by: null },
        ];
        throw `refused ${cmd}`;
    });
    await render(createElement(FileVersionsDialog, { generation: 7, guiTarget: 3, canPurge: true, canRestore: true, filePath: '/f.txt', fileName: 'f.txt', onClose: vi.fn() }));
    await flush();
    const alert = () => host.querySelector('[role="alert"]')?.textContent ?? null;
    const rows = () => host.querySelectorAll('tbody tr').length;
    await click(host.querySelector<HTMLButtonElement>('button[title*="Download"]')!);
    await flush();
    expect(alert()).toBe('refused provider_download_version');
    expect(rows()).toBe(2);
    await click(host.querySelector<HTMLButtonElement>('button[title*="Restore"]')!);
    await flush();
    expect(alert()).toBe('refused provider_restore_version');
    expect(rows()).toBe(2);
    await click(host.querySelector<HTMLButtonElement>('button[title*="Permanently"]')!);
    const confirm = [...host.querySelectorAll<HTMLButtonElement>('[role="dialog"] button')].pop()!;
    await click(confirm);
    await flush();
    expect(alert()).toBe('refused provider_delete_version');
    expect(rows()).toBe(2);
    const sent = calls.map(([cmd]) => cmd);
    expect(sent).toEqual(['provider_list_versions', 'provider_download_version', 'provider_restore_version', 'provider_list_versions', 'provider_delete_version', 'provider_list_versions']);
    for (const [cmd, args] of calls) expect([cmd, args.generation, args.expectedGuiTarget]).toEqual([cmd, 7, 3]);
});

it('FileVersionsDialog: a provider that does not restore versions (MEGA) offers no Restore, only Download', async () => {
    vi.mocked(invoke).mockImplementation(async (cmd) => {
        if (cmd === 'provider_list_versions') return [
            { id: 'H:a', modified: null, size: 1, modified_by: null },
            { id: 'H:b', modified: null, size: 1, modified_by: null },
        ];
        throw `unexpected ${cmd}`;
    });
    await render(createElement(FileVersionsDialog, { generation: 7, guiTarget: 3, filePath: '/f.txt', fileName: 'f.txt', onClose: vi.fn() }));
    await flush();
    expect(host.querySelectorAll('tbody tr').length).toBe(2);
    expect(host.querySelector('button[title*="Restore"]')).toBeNull();
    expect(host.querySelectorAll('button[title*="Download"]').length).toBe(2);
});

it('FileVersionsDialog: a restore sent and not confirmed is shown in the user language, not as a raw failure, and the versions are listed again', async () => {
    const sent: string[] = [];
    vi.mocked(invoke).mockImplementation(async (cmd) => {
        sent.push(cmd);
        if (cmd === 'provider_list_versions') return [
            { id: 'v1', modified: null, size: 1, modified_by: null },
            { id: 'v2', modified: null, size: 1, modified_by: null },
        ];
        throw 'Restore version failed: Applied, not confirmed: the restore of /f.txt was sent';
    });
    const onRestore = vi.fn();
    const onFilesChanged = vi.fn();
    const onClose = vi.fn();
    await render(createElement(FileVersionsDialog, { generation: 7, guiTarget: 3, canRestore: true, filePath: '/f.txt', fileName: 'f.txt', onClose, onRestore, onFilesChanged }));
    await flush();
    await click(host.querySelector<HTMLButtonElement>('button[title*="Restore"]')!);
    await flush();
    expect(host.querySelector('[role="alert"]')?.textContent).toBe(english.translations.versions.restoreUnconfirmed);
    expect(onRestore).not.toHaveBeenCalled();
    expect(onClose).not.toHaveBeenCalled();
    // The pane is listed again as well: the file may hold the restored contents.
    expect(onFilesChanged).toHaveBeenCalledTimes(1);
    expect(sent).toEqual(['provider_list_versions', 'provider_restore_version', 'provider_list_versions']);
});

it('FileVersionsDialog: a restore the server refused leaves the pane alone', async () => {
    vi.mocked(invoke).mockImplementation(async (cmd) => {
        if (cmd === 'provider_list_versions') return [
            { id: 'v1', modified: null, size: 1, modified_by: null },
            { id: 'v2', modified: null, size: 1, modified_by: null },
        ];
        throw 'Restore version failed: 403';
    });
    const onFilesChanged = vi.fn();
    await render(createElement(FileVersionsDialog, { generation: 7, guiTarget: 3, canRestore: true, filePath: '/f.txt', fileName: 'f.txt', onClose: vi.fn(), onRestore: vi.fn(), onFilesChanged }));
    await flush();
    await click(host.querySelector<HTMLButtonElement>('button[title*="Restore"]')!);
    await flush();
    expect(host.querySelector('[role="alert"]')?.textContent).toBe('Restore version failed: 403');
    expect(onFilesChanged).not.toHaveBeenCalled();
});

it('VersionBrowser: the guard stays busy until every restore finishes', async () => {
    const pending = new Map<string, ReturnType<typeof deferred>>();
    vi.mocked(invoke).mockImplementation(async (cmd, args) => {
        if (cmd === 'list_file_versions') return [
            { archive_path: '/a1', original_relative: '/f.txt', archived_at: '', size: 1 },
            { archive_path: '/a2', original_relative: '/f.txt', archived_at: '', size: 1 },
        ];
        if (cmd === 'list_versions_folders') return [{ id: null, scope: 'one', folder: '/docs', remote: '/docs' }];
        if (cmd === 'get_versions_cleanup') return [];
        if (cmd === 'versions_disk_usage') return 0;
        const d = deferred<unknown>(); pending.set((args as { archivePath?: string }).archivePath ?? cmd, d);
        return d.promise;
    });
    const onClose = vi.fn();
    await render(createElement(VersionBrowser, { filePath: '/f.txt', onClose }));
    await flush();
    const candidates = [...host.querySelectorAll<HTMLButtonElement>('button')].filter(b => /restore/i.test(b.title) || /restore/i.test(b.textContent ?? ''));
    expect(candidates.length).toBeGreaterThanOrEqual(2);
    await click(candidates[0]);
    await click(candidates[1]);
    await act(async () => { pending.get('/a1')!.resolve({}); });
    await flush();
    await click(closeButton()!);
    expect(alertOpen()).toBe(true);
    expect(onClose).not.toHaveBeenCalled();
    await act(async () => { pending.get('/a2')!.resolve({}); });
    await flush();
    await click(closeButton()!);
    expect(onClose).toHaveBeenCalledTimes(1);
});

it('VersionBrowser: a restore and a cleanup overlapping keep the guard busy until both settle', async () => {
    const pending = new Map<string, ReturnType<typeof deferred>>();
    vi.mocked(invoke).mockImplementation(async (cmd, args) => {
        if (cmd === 'list_file_versions') return [
            { archive_path: '/a1', original_relative: '/f.txt', archived_at: '', size: 1 },
        ];
        if (cmd === 'list_versions_folders') return [{ id: null, scope: 'one', folder: '/docs', remote: '/docs' }];
        if (cmd === 'get_versions_cleanup') return [];
        if (cmd === 'versions_disk_usage') return 0;
        const d = deferred<unknown>(); pending.set(cmd === 'cleanup_versions' ? 'cleanup' : (args as { archivePath?: string }).archivePath ?? cmd, d);
        return d.promise;
    });
    const onClose = vi.fn();
    await render(createElement(VersionBrowser, { filePath: '/f.txt', onClose }));
    await flush();
    const restore = [...host.querySelectorAll<HTMLButtonElement>('button')].find(b => /restore/i.test(b.title) || /restore/i.test(b.textContent ?? ''))!;
    const cleanup = [...host.querySelectorAll<HTMLButtonElement>('button')].find(b => /clean up/i.test(b.textContent ?? ''))!;
    const backdrop = () => host.querySelector<HTMLElement>('div.absolute.inset-0')!;
    await click(restore);
    await click(cleanup);
    // Restore settles while the cleanup still runs: neither the backdrop nor
    // a plain close may dismiss the browser, and the X asks instead.
    await act(async () => { pending.get('/a1')!.resolve({}); });
    await flush();
    await click(backdrop());
    expect(onClose).not.toHaveBeenCalled();
    await click(closeButton()!);
    expect(alertOpen()).toBe(true);
    expect(onClose).not.toHaveBeenCalled();
    await act(async () => { [...host.querySelectorAll<HTMLButtonElement>('button')].find(b => /keep/i.test(b.textContent ?? ''))!.click(); });
    await act(async () => { pending.get('cleanup')!.resolve({ deleted_count: 0, freed_bytes: 0 }); });
    await flush();
    await click(backdrop());
    expect(onClose).toHaveBeenCalledTimes(1);
});

it('VersionBrowser: a rejected restore does not leave the guard stuck busy', async () => {
    const pending = new Map<string, ReturnType<typeof deferred>>();
    vi.mocked(invoke).mockImplementation(async (cmd, args) => {
        if (cmd === 'list_file_versions') return [
            { archive_path: '/a1', original_relative: '/f.txt', archived_at: '', size: 1 },
            { archive_path: '/a2', original_relative: '/f.txt', archived_at: '', size: 1 },
        ];
        if (cmd === 'list_versions_folders') return [{ id: null, scope: 'one', folder: '/docs', remote: '/docs' }];
        if (cmd === 'get_versions_cleanup') return [];
        if (cmd === 'versions_disk_usage') return 0;
        const d = deferred<unknown>(); pending.set((args as { archivePath?: string }).archivePath ?? cmd, d);
        return d.promise;
    });
    const onClose = vi.fn();
    await render(createElement(VersionBrowser, { filePath: '/f.txt', onClose }));
    await flush();
    const restores = [...host.querySelectorAll<HTMLButtonElement>('button')].filter(b => /restore/i.test(b.title) || /restore/i.test(b.textContent ?? ''));
    expect(restores.length).toBe(2);
    const backdrop = () => host.querySelector<HTMLElement>('div.absolute.inset-0')!;
    await click(restores[0]);
    await click(restores[1]);
    // The first restore fails while the second still runs: the guard must
    // stay busy for the survivor.
    await act(async () => { pending.get('/a1')!.reject(new Error('restore failed')); });
    await flush();
    await click(backdrop());
    expect(onClose).not.toHaveBeenCalled();
    // Once the second settles the close is free again.
    await act(async () => { pending.get('/a2')!.resolve({}); });
    await flush();
    await click(backdrop());
    expect(onClose).toHaveBeenCalledTimes(1);
});

it('VersionBrowser: a restore that fails says so, and the next one that works clears it', async () => {
    let refuse = true;
    vi.mocked(invoke).mockImplementation(async (cmd) => {
        if (cmd === 'list_all_file_versions') return [
            { archive_path: '/a1', original_relative: 'docs/f.txt', archived_at: '', size: 1 },
        ];
        if (cmd === 'list_versions_folders') return [{ id: null, scope: 'one', folder: '/docs', remote: '/docs' }];
        if (cmd === 'get_versions_cleanup') return [];
        if (cmd === 'versions_disk_usage') return 0;
        if (cmd !== 'restore_file_version') throw new Error(`unexpected command: ${cmd}`);
        if (refuse) throw 'The current file was kept: disk full';
        return null;
    });
    await render(createElement(VersionBrowser, {}));
    await flush();
    const restore = () => host.querySelector<HTMLButtonElement>('button[title*="estore"]')!;
    await click(restore());
    await flush();
    expect(invoke).toHaveBeenLastCalledWith('restore_file_version', { scope: 'one', archivePath: '/a1', originalRelative: 'docs/f.txt' });
    const text = english.translations.syncPanel.rollbackRestoreFailed
        .replace('{error}', 'docs/f.txt: The current file was kept: disk full');
    expect(host.querySelector('[role="alert"]')?.textContent).toBe(text);
    refuse = false;
    await click(restore());
    await flush();
    expect(host.querySelector('[role="alert"]')).toBeNull();
});

it('VersionBrowser: a restore that works clears the failure of an earlier one of the same file, not of another', async () => {
    for (const [other, cleared] of [['docs/f.txt', true], ['docs/g.txt', false]] as const) {
        const pending = new Map<string, ReturnType<typeof deferred>>();
        vi.mocked(invoke).mockImplementation(async (cmd, args) => {
            if (cmd === 'list_all_file_versions') return [
                { archive_path: '/a1', original_relative: 'docs/f.txt', archived_at: '', size: 1 },
                { archive_path: '/a2', original_relative: other, archived_at: '', size: 1 },
            ];
            if (cmd === 'list_versions_folders') return [{ id: null, scope: 'one', folder: '/docs', remote: '/docs' }];
            if (cmd === 'get_versions_cleanup') return [];
            if (cmd === 'versions_disk_usage') return 0;
            if (cmd !== 'restore_file_version') throw new Error(`unexpected command: ${cmd}`);
            const d = deferred<unknown>(); pending.set((args as { archivePath: string }).archivePath, d);
            return d.promise;
        });
        await render(createElement(VersionBrowser, { key: other }));
        await flush();
        const restores = [...host.querySelectorAll<HTMLButtonElement>('button[title*="estore"]')];
        expect(restores.length).toBe(2);
        await click(restores[0]);
        await click(restores[1]);
        // The first one fails while the second still runs.
        await act(async () => { pending.get('/a1')!.reject(new Error('disk full')); });
        await flush();
        expect(host.querySelector('[role="alert"]')?.textContent).toContain('docs/f.txt: disk full');
        await act(async () => { pending.get('/a2')!.resolve(null); });
        await flush();
        expect(host.querySelector('[role="alert"]') === null, other).toBe(cleared);
    }
});

it('VersionBrowser: a restore of another file leaves the failure in view', async () => {
    const pending = new Map<string, ReturnType<typeof deferred>>();
    vi.mocked(invoke).mockImplementation(async (cmd, args) => {
        if (cmd === 'list_all_file_versions') return [
            { archive_path: '/a1', original_relative: 'docs/f.txt', archived_at: '', size: 1 },
            { archive_path: '/a2', original_relative: 'docs/g.txt', archived_at: '', size: 1 },
        ];
        if (cmd === 'list_versions_folders') return [{ id: null, scope: 'one', folder: '/docs', remote: '/docs' }];
        if (cmd === 'get_versions_cleanup') return [];
        if (cmd === 'versions_disk_usage') return 0;
        if (cmd !== 'restore_file_version') throw new Error(`unexpected command: ${cmd}`);
        const d = deferred<unknown>(); pending.set((args as { archivePath: string }).archivePath, d);
        return d.promise;
    });
    await render(createElement(VersionBrowser));
    await flush();
    const alert = () => host.querySelector('[role="alert"]')?.textContent ?? '';
    const restores = [...host.querySelectorAll<HTMLButtonElement>('button[title*="estore"]')];
    await click(restores[0]);
    await act(async () => { pending.get('/a1')!.reject(new Error('disk full')); });
    await flush();
    expect(alert()).toContain('docs/f.txt: disk full');
    // The other file is restored after the failure.
    await click(restores[1]);
    expect(alert(), 'while it runs').toContain('docs/f.txt: disk full');
    await act(async () => { pending.get('/a2')!.resolve(null); });
    await flush();
    expect(alert(), 'when it is done').toContain('docs/f.txt: disk full');
    // The same file again: its failure goes as soon as the new try begins.
    await click([...host.querySelectorAll<HTMLButtonElement>('button[title*="estore"]')][0]);
    expect(alert()).toBe('');
});

it('VersionBrowser: every file whose restore failed stays in view until its own is restored', async () => {
    const failing = new Set(['docs/f.txt', 'docs/g.txt']);
    vi.mocked(invoke).mockImplementation(async (cmd, args) => {
        if (cmd === 'list_all_file_versions') return [
            { archive_path: '/a1', original_relative: 'docs/f.txt', archived_at: '', size: 1 },
            { archive_path: '/a2', original_relative: 'docs/g.txt', archived_at: '', size: 1 },
        ];
        if (cmd === 'list_versions_folders') return [{ id: null, scope: 'one', folder: '/docs', remote: '/docs' }];
        if (cmd === 'get_versions_cleanup') return [];
        if (cmd === 'versions_disk_usage') return 0;
        if (cmd !== 'restore_file_version') throw new Error(`unexpected command: ${cmd}`);
        const file = (args as { originalRelative: string }).originalRelative;
        if (failing.has(file)) throw new Error('disk full');
        return null;
    });
    await render(createElement(VersionBrowser));
    await flush();
    const restore = async (row: number) => {
        await click([...host.querySelectorAll<HTMLButtonElement>('button[title*="estore"]')][row]);
        await flush();
    };
    const shown = () => ['docs/f.txt', 'docs/g.txt']
        .filter(file => host.querySelector('[role="alert"]')?.textContent?.includes(`${file}: disk full`));
    await restore(0);
    await restore(1);
    expect(shown(), 'both failed').toEqual(['docs/f.txt', 'docs/g.txt']);
    failing.delete('docs/g.txt');
    await restore(1);
    expect(shown(), 'one restored').toEqual(['docs/f.txt']);
    failing.delete('docs/f.txt');
    await restore(0);
    expect(host.querySelector('[role="alert"]'), 'both restored').toBeNull();
});

it('FileCommentsDialog: the guard stays busy until every delete finishes', async () => {
    const pending = new Map<string, ReturnType<typeof deferred>>();
    vi.mocked(invoke).mockImplementation(async (cmd, args) => {
        if (cmd === 'box_list_comments') return [
            { id: 'c1', message: 'one', created_at: '', created_by: { name: 'A' } },
            { id: 'c2', message: 'two', created_at: '', created_by: { name: 'B' } },
        ];
        const d = deferred<unknown>(); pending.set(`${cmd}:${(args as { commentId?: string }).commentId}`, d);
        return d.promise;
    });
    const onClose = vi.fn();
    await render(createElement(FileCommentsDialog, { provider: 'box', filePath: '/f.txt', fileName: 'f.txt', onClose }));
    await flush();
    const deletes = [...host.querySelectorAll<HTMLButtonElement>('button[aria-label="Delete"], button[title*="Delete"], button[title*="delete"]')];
    expect(deletes.length).toBe(2);
    await click(deletes[0]);
    await click(deletes[1]);
    // Each row stays disabled until its own request settles: a single
    // in-progress value re-enabled the first row when the second started.
    expect(deletes[0].disabled).toBe(true);
    expect(deletes[1].disabled).toBe(true);
    await act(async () => { pending.get('box_delete_comment:c1')!.resolve({}); });
    await flush();
    await click(closeButton()!);
    expect(alertOpen()).toBe(true);
    expect(onClose).not.toHaveBeenCalled();
    await act(async () => { pending.get('box_delete_comment:c2')!.resolve({}); });
    await flush();
    await click(closeButton()!);
    expect(onClose).toHaveBeenCalledTimes(1);
});

it('BoxCollaboratorsDialog: the guard stays busy until every remove finishes', async () => {
    const pending = new Map<string, ReturnType<typeof deferred>>();
    vi.mocked(invoke).mockImplementation(async (cmd, args) => {
        if (cmd === 'box_list_collaborations') return [
            { id: 'k1', role: 'viewer', accessible_by: { name: 'A' } },
            { id: 'k2', role: 'editor', accessible_by: { name: 'B' } },
        ];
        const d = deferred<unknown>(); pending.set(`${cmd}:${(args as { collabId?: string }).collabId}`, d);
        return d.promise;
    });
    const onClose = vi.fn();
    await render(createElement(BoxCollaboratorsDialog, { path: '/p', name: 'n', onClose }));
    await flush();
    const removes = [...host.querySelectorAll<HTMLButtonElement>('button[aria-label="Remove"], button[title*="Remove"], button[title*="remove"]')];
    expect(removes.length).toBe(2);
    await click(removes[0]);
    await click(removes[1]);
    // Each row stays disabled until its own request settles: a single
    // in-progress value re-enabled the first row when the second started.
    expect(removes[0].disabled).toBe(true);
    expect(removes[1].disabled).toBe(true);
    await act(async () => { pending.get('box_remove_collaboration:k1')!.resolve({}); });
    await flush();
    await click(closeButton()!);
    expect(alertOpen()).toBe(true);
    expect(onClose).not.toHaveBeenCalled();
    await act(async () => { pending.get('box_remove_collaboration:k2')!.resolve({}); });
    await flush();
    await click(closeButton()!);
    expect(onClose).toHaveBeenCalledTimes(1);
});

it('SharePermissionsDialog: the guard stays busy until every add finishes', async () => {
    const pending = new Map<number, ReturnType<typeof deferred>>();
    let addCalls = 0;
    vi.mocked(invoke).mockImplementation(async (cmd) => {
        if (cmd === 'provider_list_permissions') return [];
        if (cmd === 'provider_add_permission') { const d = deferred<unknown>(); pending.set(++addCalls, d); return d.promise; }
        return null;
    });
    const onClose = vi.fn();
    await render(createElement(SharePermissionsDialog, { filePath: '/f.txt', fileName: 'f.txt', onClose }));
    await flush();
    const email = host.querySelector<HTMLInputElement>('input[type="email"]')!;
    await act(async () => {
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(email, 'friend@example.com');
        email.dispatchEvent(new Event('input', { bubbles: true }));
    });
    // Two Enter presses before the first add settles: the adds overlap.
    for (let i = 0; i < 2; i++) {
        await act(async () => { email.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true })); });
    }
    await flush();
    expect(pending.size).toBe(2);
    // The first add settles while the second is still pending.
    await act(async () => { pending.get(1)!.resolve({}); });
    await flush();
    await click(closeButton()!);
    expect(alertOpen()).toBe(true);
    expect(onClose).not.toHaveBeenCalled();
    await act(async () => { pending.get(2)!.resolve({}); });
    await flush();
    await click(closeButton()!);
    expect(onClose).toHaveBeenCalledTimes(1);
});

it('SharePermissionsDialog: the guard stays busy until every remove finishes', async () => {
    const pending = new Map<string, ReturnType<typeof deferred>>();
    vi.mocked(invoke).mockImplementation(async (cmd, args) => {
        if (cmd === 'provider_list_permissions') return [
            { role: 'reader', target_type: 'user', target: 'u1' },
            { role: 'writer', target_type: 'user', target: 'u2' },
        ];
        const d = deferred<unknown>(); pending.set(`${cmd}:${(args as { target?: string }).target}`, d);
        return d.promise;
    });
    const onClose = vi.fn();
    await render(createElement(SharePermissionsDialog, { filePath: '/f.txt', fileName: 'f.txt', onClose }));
    await flush();
    const removes = [...host.querySelectorAll<HTMLButtonElement>('button[title*="Remove"], button[title*="remove"]')];
    expect(removes.length).toBe(2);
    await click(removes[0]);
    await click(removes[1]);
    // Each row stays disabled until its own request settles: a single
    // in-progress value re-enabled the first row when the second started.
    expect(removes[0].disabled).toBe(true);
    expect(removes[1].disabled).toBe(true);
    await act(async () => { pending.get('provider_remove_permission:u1')!.resolve({}); });
    await flush();
    await click(closeButton()!);
    expect(alertOpen()).toBe(true);
    expect(onClose).not.toHaveBeenCalled();
    await act(async () => { pending.get('provider_remove_permission:u2')!.resolve({}); });
    await flush();
    await click(closeButton()!);
    expect(onClose).toHaveBeenCalledTimes(1);
});

it('FileVersionsDialog: Purge is offered only where the provider deletes a version, and never on the file row', async () => {
    vi.mocked(invoke).mockImplementation(async (cmd) => {
        if (cmd === 'provider_list_versions') return [
            { id: '7:current', modified: null, size: 3, modified_by: null },
            { id: '7:2', modified: null, size: 2, modified_by: null },
        ];
        return {};
    });
    const purges = () => [...host.querySelectorAll('tbody tr')]
        .map(row => row.querySelectorAll('button[title*="Permanently"]').length);
    await render(createElement(FileVersionsDialog, { generation: 7, guiTarget: 3, filePath: '/f.txt', fileName: 'f.txt', onClose: vi.fn() }));
    await flush();
    expect(purges()).toEqual([0, 0]);
    await render(createElement(FileVersionsDialog, { generation: 8, guiTarget: 3, canPurge: true, filePath: '/f.txt', fileName: 'f.txt', onClose: vi.fn() }));
    await flush();
    expect(purges()).toEqual([0, 1]);
});

it('FileVersionsDialog: the live version on top is never offered for purge under a native id, a delete marker on top is', async () => {
    let top: Record<string, unknown> = { id: 'v3', modified: null, size: 3, modified_by: null };
    vi.mocked(invoke).mockImplementation(async (cmd) => {
        if (cmd === 'provider_list_versions') return [top, { id: 'v2', modified: null, size: 2, modified_by: null }];
        return {};
    });
    const purges = () => [...host.querySelectorAll('tbody tr')]
        .map(row => row.querySelectorAll('button[title*="Permanently"]').length);
    await render(createElement(FileVersionsDialog, { generation: 7, guiTarget: 3, canPurge: true, filePath: '/f.txt', fileName: 'f.txt', onClose: vi.fn() }));
    await flush();
    expect(purges()).toEqual([0, 1]);
    top = { id: 'marker-4', modified: null, size: 0, modified_by: null, deleted: true };
    await render(createElement(FileVersionsDialog, { generation: 8, guiTarget: 3, canPurge: true, filePath: '/f.txt', fileName: 'f.txt', onClose: vi.fn() }));
    await flush();
    expect(purges()).toEqual([1, 1]);
});

it('FileVersionsDialog: a deleted marker on top is Deleted, with no download and no restore', async () => {
    vi.mocked(invoke).mockImplementation(async (cmd) => {
        if (cmd === 'provider_list_versions') return [
            { id: 'hide-3', modified: null, size: 0, modified_by: null, deleted: true },
            { id: 'v2', modified: null, size: 16, modified_by: null },
            { id: 'v1', modified: null, size: 8, modified_by: null },
        ];
        return {};
    });
    await render(createElement(FileVersionsDialog, { generation: 7, guiTarget: 3, canRestore: true, filePath: '/f.txt', fileName: 'f.txt', onClose: vi.fn() }));
    await flush();
    const rows = [...host.querySelectorAll('tbody tr')];
    expect(rows).toHaveLength(3);
    expect(rows[0].textContent).toContain(english.translations.contextMenu.s3TrashDeleteMarker);
    expect(rows[0].textContent).not.toContain(english.translations.versions.current);
    const titled = (row: Element, word: string) =>
        row.querySelectorAll(`button[title*="${word}"], button[title*="${word.toLowerCase()}"]`).length;
    expect(titled(rows[0], 'Download')).toBe(0);
    expect(titled(rows[0], 'Restore')).toBe(0);
    expect(titled(rows[1], 'Download')).toBe(1);
    expect(titled(rows[1], 'Restore')).toBe(1);
});
