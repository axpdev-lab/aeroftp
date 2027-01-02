// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)
import { act, createElement } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import english from '../../i18n/locales/en.json';
import { VersionBrowser } from './VersionBrowser';
import { VersionsCleanupQuestion } from './VersionsCleanupQuestion';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
vi.mock('../../i18n', () => ({
    useTranslation: () => (key: string, params: Record<string, string | number> = {}) => Object.entries(params).reduce(
        (text, [name, value]) => text.replace(`{${name}}`, String(value)),
        key.split('.').reduce<unknown>((value, part) => (value as Record<string, unknown>)?.[part], english.translations) as string,
    ),
}));

const texts = english.translations.cloud;
const waiting = { count: 120, bytes: 2048, code: 'c0de', as_of: '2026-12-31T10:00:00Z' };
const state = (over = {}) => ({
    scope: 'one', folder: '/docs', rule: { type: 'trash_can', max_age_days: 30 }, automatic: false, not_now: false, waiting, ...over,
});
const deleted = (over = {}) => ({ deleted_count: 0, freed_bytes: 0, failed_count: 0, error: null, ...over });

let root: Root;
let host: HTMLDivElement;
const show = async (el: React.ReactElement) => {
    await act(async () => root.render(el));
    await act(async () => { await Promise.resolve(); });
};
const button = (text: string) => [...host.querySelectorAll('button')].find(b => b.textContent?.trim() === text);
const press = async (text: string) => { await act(async () => { button(text)!.click(); }); };
const calls = (command: string) => vi.mocked(invoke).mock.calls.filter(([name]) => name === command).map(([, args]) => args);
const pair = (folder: string, remote = folder, id = folder) => ({ id, scope: `${folder}>${remote}`, folder, remote });
const noVersions = { get_versions_cleanup: [], list_versions_folders: [pair('/docs')], list_all_file_versions: [], versions_disk_usage: 0 };
/** What each command replies. An `Error` is thrown, as its message. */
const answer = (replies: Record<string, unknown>) => vi.mocked(invoke).mockImplementation(async command => {
    const reply = replies[command];
    if (reply instanceof Error) throw reply.message;
    return reply;
});
const alerts = () => [...host.querySelectorAll('[role="alert"]')].map(alert => alert.textContent);

beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    vi.mocked(invoke).mockReset();
    host = document.createElement('div'); document.body.append(host); root = createRoot(host);
});
afterEach(async () => { await act(async () => root.unmount()); host.remove(); });

it('says how many versions, how large and by which rule, and deletes only after a yes', async () => {
    answer({ get_versions_cleanup: [state()], confirm_versions_cleanup: { deleted: deleted({ deleted_count: 120, freed_bytes: 2048 }), state: state({ automatic: true, waiting: null }) } });
    const onChanged = vi.fn();
    await show(createElement(VersionsCleanupQuestion, { onChanged }));
    expect(host.textContent).toContain('Versions older than 30 days in /docs: 120, 2.0 KB.');
    expect(host.textContent).toContain(texts.versionsCleanupAsk);
    expect(calls('confirm_versions_cleanup')).toEqual([]);

    await press(texts.versionsCleanupDelete);
    expect(calls('confirm_versions_cleanup')).toEqual([{ scope: 'one', shown: waiting }]);
    expect(onChanged).toHaveBeenCalledTimes(1);
    expect(host.textContent).toBe('');
});

it.each([
    [{ type: 'simple', max_copies: 5 }, 'Versions beyond the 5 newest of each file in /docs'],
    [{ type: 'staggered' }, 'Versions in /docs beyond one per hour for a day'],
])('names the rule %o', async (rule, text) => {
    answer({ get_versions_cleanup: [state({ rule })] });
    await show(createElement(VersionsCleanupQuestion, {}));
    expect(host.textContent).toContain(text);
});

it('asks nothing where nothing waits', async () => {
    answer({ get_versions_cleanup: [state({ waiting: null }), state({ scope: 'two', automatic: true, waiting: null })] });
    await show(createElement(VersionsCleanupQuestion, {}));
    expect(host.textContent).toBe('');
});

it('names a folder that could not be counted in the versions window, not in the panel', async () => {
    const away = state({ scope: 'two', folder: '/away', waiting: null, error: 'No such file or directory' });
    answer({ ...noVersions, get_versions_cleanup: [away, state()] });
    await show(createElement(VersionBrowser, {}));
    expect(host.textContent).toContain('The old versions in /away could not be counted: No such file or directory');
    expect(host.textContent).toContain('in /docs: 120,');
    await show(createElement(VersionsCleanupQuestion, { onShowVersions: vi.fn() }));
    expect(host.textContent).toContain('in /docs: 120,');
    expect(host.textContent).not.toContain('/away');
});

it('shows the new count when the versions changed meanwhile, and says nothing was deleted', async () => {
    answer({ get_versions_cleanup: [state()], confirm_versions_cleanup: { deleted: null, state: state({ waiting: { ...waiting, count: 121 } }) } });
    const onChanged = vi.fn();
    await show(createElement(VersionsCleanupQuestion, { onChanged }));
    await press(texts.versionsCleanupDelete);
    expect(host.textContent).toContain('in /docs: 121,');
    expect(host.querySelector('[role="alert"]')?.textContent).toBe(texts.versionsCleanupChanged);
    // The list beside it is out of date as well.
    expect(onChanged).toHaveBeenCalledTimes(1);
});

it('a count asked for before "Not now" does not bring the question back', async () => {
    const counts: ((states: unknown[]) => void)[] = [];
    vi.mocked(invoke).mockImplementation(command => command === 'get_versions_cleanup'
        ? new Promise(resolve => { counts.push(resolve); })
        : Promise.resolve(state({ not_now: true })));
    const onShowVersions = vi.fn();
    await show(createElement(VersionsCleanupQuestion, { onShowVersions, refreshKey: 1 }));
    await act(async () => counts[0]([state()]));
    await show(createElement(VersionsCleanupQuestion, { onShowVersions, refreshKey: 2 }));
    await press(texts.versionsCleanupNotNow);
    await act(async () => counts[1]([state()]));
    expect(host.textContent).toBe('');
    // It is asked for again: other folders can have changed.
    await act(async () => counts[2]([state({ not_now: true }), state({ scope: 'two', folder: '/other' })]));
    expect(host.textContent).toContain('in /other: 120,');
    expect(host.textContent).not.toContain('/docs');
});

it('says why a cleanup failed, and the question stays', async () => {
    vi.mocked(invoke).mockImplementation(async command => {
        if (command === 'get_versions_cleanup') return [state()];
        throw 'disk is read-only';
    });
    await show(createElement(VersionsCleanupQuestion, {}));
    await press(texts.versionsCleanupDelete);
    expect(host.querySelector('[role="alert"]')?.textContent).toContain('disk is read-only');
    expect(button(texts.versionsCleanupDelete)?.disabled).toBe(false);
});

it('says how many versions could not be deleted, after a yes and with the button', async () => {
    const some = deleted({ deleted_count: 1, freed_bytes: 1, failed_count: 2, error: 'Read-only file system' });
    const text = texts.versionsCleanupFailed.replace('{error}', '2 (Read-only file system)');
    const named = texts.versionsCleanupFailed.replace('{error}', '/docs: 2 (Read-only file system)');
    answer({ get_versions_cleanup: [state()], confirm_versions_cleanup: { deleted: some, state: state({ automatic: true, waiting: null }) } });
    await show(createElement(VersionsCleanupQuestion, {}));
    await press(texts.versionsCleanupDelete);
    expect(alerts()).toEqual([named]);

    answer({ ...noVersions, cleanup_versions: some });
    await show(createElement(VersionBrowser, {}));
    await press(texts.cleanupVersions);
    expect(alerts()).toEqual([text]);
    answer({ ...noVersions, cleanup_versions: deleted() });
    await press(texts.cleanupVersions);
    expect(alerts()).toEqual([]);
});

it('says once what a yes could not delete, when its folder is counted again', async () => {
    const why = '2 (Read-only file system)';
    const some = deleted({ failed_count: 2, error: 'Read-only file system' });
    const after = state({ automatic: true, waiting: null });
    answer({ ...noVersions, get_versions_cleanup: [state()], confirm_versions_cleanup: { deleted: some, state: after } });
    await show(createElement(VersionsCleanupQuestion, { refreshKey: 1 }));
    await press(texts.versionsCleanupDelete);
    const other = state({ scope: 'two', folder: '/other', automatic: true, waiting: null, failed: why });
    const text = (folder: string) => texts.versionsCleanupFailed.replace('{error}', `${folder}: ${why}`);
    answer({ ...noVersions, get_versions_cleanup: [{ ...after, failed: why }, other] });
    await show(createElement(VersionsCleanupQuestion, { refreshKey: 2 }));
    expect(alerts()).toEqual([text('/docs'), text('/other')]);
});

it('"Not now" hides the question from the panel, and the versions window goes on asking', async () => {
    const later = state({ not_now: true });
    answer({ get_versions_cleanup: [state()], postpone_versions_cleanup: later });
    await show(createElement(VersionsCleanupQuestion, { onShowVersions: vi.fn() }));
    await press(texts.versionsCleanupNotNow);
    expect(calls('postpone_versions_cleanup')).toEqual([{ scope: 'one' }]);
    expect(host.textContent).toBe('');

    answer({ ...noVersions, get_versions_cleanup: [later] });
    await show(createElement(VersionBrowser, {}));
    expect(button(texts.versionsCleanupDelete)).toBeDefined();
    expect(button(texts.versionsCleanupNotNow)).toBeUndefined();
});

it('the versions window does not close while a confirmed cleanup runs', async () => {
    let finish!: (value: unknown) => void;
    vi.mocked(invoke).mockImplementation(command => {
        if (command === 'confirm_versions_cleanup') return new Promise(resolve => { finish = resolve; });
        return Promise.resolve(command === 'get_versions_cleanup' ? [state()] : command === 'versions_disk_usage' ? 0 : []);
    });
    const onClose = vi.fn();
    await show(createElement(VersionBrowser, { onClose }));
    await press(texts.versionsCleanupDelete);
    const backdrop = () => act(async () => { host.querySelector<HTMLElement>('div.absolute.inset-0')!.click(); });
    await backdrop();
    expect(onClose).not.toHaveBeenCalled();
    await act(async () => finish({ deleted: deleted({ deleted_count: 1, freed_bytes: 1 }), state: state({ automatic: true, waiting: null }) }));
    await backdrop();
    expect(onClose).toHaveBeenCalledTimes(1);
});

it('asks for no check of a count that is not there any more', async () => {
    answer({ get_versions_cleanup: [state()], confirm_versions_cleanup: { deleted: null, state: state({ waiting: null }) } });
    await show(createElement(VersionsCleanupQuestion, {}));
    await press(texts.versionsCleanupDelete);
    expect(host.textContent).toBe('The versions changed meanwhile, so nothing was deleted.');
});

it('says what an automatic cleanup could not delete, in the panel too, until one works', async () => {
    const quiet = { automatic: true, waiting: null };
    for (const props of [{}, { onShowVersions: vi.fn() }]) {
        answer({ get_versions_cleanup: [state({ ...quiet, failed: '2 (Read-only file system)' })] });
        await show(createElement(VersionsCleanupQuestion, { ...props, refreshKey: 1 }));
        expect(alerts()).toEqual([texts.versionsCleanupFailed.replace('{error}', '/docs: 2 (Read-only file system)')]);
        answer({ get_versions_cleanup: [state(quiet)] });
        await show(createElement(VersionsCleanupQuestion, { ...props, refreshKey: 2 }));
        expect(host.textContent).toBe('');
    }
});

it('says that the old versions could not be counted at all, until they are', async () => {
    vi.spyOn(console, 'error').mockImplementation(() => {});
    answer({ get_versions_cleanup: new Error('task failed') });
    await show(createElement(VersionsCleanupQuestion, { refreshKey: 1 }));
    expect(alerts()).toEqual([`${texts.cleanupVersions}: task failed`]);
    answer({ get_versions_cleanup: [] });
    await show(createElement(VersionsCleanupQuestion, { refreshKey: 2 }));
    expect(host.textContent).toBe('');
});

const version = { archive_path: '/b/.aeroversions/f~1.txt', original_relative: 'f.txt', archived_at: '1', size: 1 };
const restore = () => act(async () => { host.querySelector<HTMLButtonElement>(`button[title="${texts.restoreVersion}"]`)!.click(); });
const choose = async (id: string) => {
    const select = host.querySelector('select')!;
    await act(async () => { select.value = id; select.dispatchEvent(new Event('change', { bubbles: true })); });
};

it('the versions window lists, restores and cleans up the folder it was opened on, and then the one chosen', async () => {
    const [a, b] = [pair('/a'), pair('/b')];
    answer({ ...noVersions, list_versions_folders: [a, b], list_all_file_versions: [version], cleanup_versions: deleted({ deleted_count: 7 }) });
    await show(createElement(VersionBrowser, { initialScope: b.scope }));
    await restore();
    await press(texts.cleanupVersions);
    expect(calls('restore_file_version')).toEqual([{ scope: b.scope, archivePath: version.archive_path, originalRelative: 'f.txt' }]);
    expect(host.textContent).toContain('7 files');
    for (const command of ['list_all_file_versions', 'versions_disk_usage', 'cleanup_versions']) {
        expect(new Set(calls(command).map(args => (args as { scope: string }).scope)), command).toEqual(new Set([b.scope]));
    }

    await choose(a.id);
    // What was done in the other folder is not said of this one.
    expect(host.textContent).not.toContain('7 files');
    await press(texts.cleanupVersions);
    expect(calls('cleanup_versions').pop()).toEqual({ scope: a.scope });
});

it('the versions window keeps its folder while something runs in it, and when a sync places its remote folder', async () => {
    let finish!: (value: unknown) => void;
    // Two pairs of one local folder, each with its rule.
    const [a, b, placed] = [pair('/x', '/a', 'a'), pair('/x', '~/b', 'b'), pair('/x', '/home/u/b', 'b')];
    answer({ ...noVersions, list_versions_folders: [a, b] });
    await show(createElement(VersionBrowser, { initialScope: b.scope, refreshKey: 1 }));
    const replies = vi.mocked(invoke).getMockImplementation()!;
    vi.mocked(invoke).mockImplementation((command, args) => command === 'cleanup_versions'
        ? new Promise(resolve => { finish = resolve; }) : replies(command, args));
    await press(texts.cleanupVersions);
    expect(host.querySelector('select')!.disabled).toBe(true);
    await act(async () => finish(deleted()));
    expect(host.querySelector('select')!.disabled).toBe(false);

    answer({ ...noVersions, list_versions_folders: [a, placed] });
    await show(createElement(VersionBrowser, { initialScope: b.scope, refreshKey: 2 }));
    expect(host.querySelector('select')!.value).toBe('b');
    expect(calls('list_all_file_versions').pop()).toEqual({ scope: placed.scope });
});

it('a pair moved to another folder shows none of the versions of the one before', async () => {
    const before = pair('/a', '/a', 'one');
    const after = pair('/b', '/a', 'one');
    const old = { archive_path: '/a/.aeroversions/kept~1.txt', original_relative: 'kept.txt', archived_at: 'then', size: 1 };
    answer({ ...noVersions, list_versions_folders: [before], list_all_file_versions: [old] });
    await show(createElement(VersionBrowser, { refreshKey: 1 }));
    expect(host.textContent).toContain('kept.txt');
    const replies = { ...noVersions, list_versions_folders: [after] } as Record<string, unknown>;
    // The new folder is still being read.
    vi.mocked(invoke).mockImplementation(command => command === 'list_all_file_versions' ? new Promise(() => {}) : Promise.resolve(replies[command]));
    await show(createElement(VersionBrowser, { refreshKey: 2 }));
    expect(host.textContent).toContain('/b');
    expect(host.textContent).not.toContain('kept.txt');
});

it('a restore that fails after a sync placed the remote folder still says so', async () => {
    let refuse!: (reason: string) => void;
    const [a, b, placed] = [pair('/x', '/a', 'a'), pair('/x', '~/b', 'b'), pair('/x', '/home/u/b', 'b')];
    answer({ ...noVersions, list_versions_folders: [a, b], list_all_file_versions: [version] });
    await show(createElement(VersionBrowser, { initialScope: b.scope, refreshKey: 1 }));
    const replies = vi.mocked(invoke).getMockImplementation()!;
    vi.mocked(invoke).mockImplementation((command, args) => command === 'restore_file_version'
        ? new Promise((_, reject) => { refuse = reject; })
        : command === 'list_versions_folders' ? Promise.resolve([a, placed]) : replies(command, args));
    await restore();
    await show(createElement(VersionBrowser, { initialScope: b.scope, refreshKey: 2 }));
    await act(async () => refuse('disk full'));
    expect(alerts().join()).toContain('f.txt: disk full');
});

it('the versions window moves to no other folder by itself once its own is gone', async () => {
    const [a, b] = [pair('/a'), pair('/b')];
    answer({ ...noVersions, list_versions_folders: [a, b] });
    await show(createElement(VersionBrowser, { initialScope: b.scope, refreshKey: 1 }));
    for (const refreshKey of [2, 3]) {
        answer({ ...noVersions, list_versions_folders: [a] });
        await show(createElement(VersionBrowser, { initialScope: b.scope, refreshKey }));
        expect(button(texts.cleanupVersions)).toBeUndefined();
        expect(host.querySelector('select')!.value).toBe('');
    }
    expect(calls('list_all_file_versions')).not.toContainEqual({ scope: a.scope });
    await choose(a.id);
    expect(calls('list_all_file_versions').pop()).toEqual({ scope: a.scope });
});

it('the versions window names its folder, and reads everything again after a cycle', async () => {
    answer(noVersions);
    await show(createElement(VersionBrowser, { refreshKey: 1 }));
    expect(host.textContent).toContain('/docs');
    expect(host.textContent).toContain(texts.noVersions);
    answer({ ...noVersions, get_versions_cleanup: [state()], list_all_file_versions: [version], versions_disk_usage: 2048 });
    await show(createElement(VersionBrowser, { refreshKey: 2 }));
    expect(host.textContent).toContain('in /docs: 120,');
    expect(host.textContent).toContain('f.txt');
    expect(host.textContent).toContain('2.0 KB');
});

it('a list that could not be read is not one without versions', async () => {
    answer({ ...noVersions, list_all_file_versions: new Error('Permission denied') });
    await show(createElement(VersionBrowser, {}));
    expect(alerts()).toEqual(['Permission denied']);
    expect(host.textContent).not.toContain(texts.noVersions);

    answer({ ...noVersions, list_versions_folders: new Error('task failed') });
    await show(createElement(VersionBrowser, { key: 'again' }));
    expect(alerts()).toEqual(['task failed']);
    expect(host.textContent).not.toContain(texts.noVersions);
});
