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
const waiting = { count: 120, bytes: 2048, as_of: '2026-12-31T10:00:00Z' };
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
const answer = (replies: Record<string, unknown>) => vi.mocked(invoke).mockImplementation(async command => replies[command]);

beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    vi.mocked(invoke).mockReset();
    host = document.createElement('div'); document.body.append(host); root = createRoot(host);
});
afterEach(async () => { await act(async () => root.unmount()); host.remove(); });

it('says how many versions, how large and by which rule, and deletes only after a yes', async () => {
    answer({ get_versions_cleanup: [state()], confirm_versions_cleanup: { deleted: deleted({ deleted_count: 120, freed_bytes: 2048 }), state: state({ automatic: true, waiting: null }) } });
    const onDeleted = vi.fn();
    await show(createElement(VersionsCleanupQuestion, { onDeleted }));
    expect(host.textContent).toContain('Versions older than 30 days in /docs: 120, 2.0 KB.');
    expect(host.textContent).toContain(texts.versionsCleanupAsk);
    expect(calls('confirm_versions_cleanup')).toEqual([]);

    await press(texts.versionsCleanupDelete);
    expect(calls('confirm_versions_cleanup')).toEqual([{ scope: 'one', shown: waiting }]);
    expect(onDeleted).toHaveBeenCalledTimes(1);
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

it('shows the new count when the versions changed meanwhile, and says nothing was deleted', async () => {
    answer({ get_versions_cleanup: [state()], confirm_versions_cleanup: { deleted: null, state: state({ waiting: { ...waiting, count: 121 } }) } });
    const onDeleted = vi.fn();
    await show(createElement(VersionsCleanupQuestion, { onDeleted }));
    await press(texts.versionsCleanupDelete);
    expect(host.textContent).toContain('in /docs: 121,');
    expect(host.querySelector('[role="alert"]')?.textContent).toBe(texts.versionsCleanupChanged);
    expect(onDeleted).not.toHaveBeenCalled();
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
    const alerts = () => [...host.querySelectorAll('[role="alert"]')].map(alert => alert.textContent);
    answer({ get_versions_cleanup: [state()], confirm_versions_cleanup: { deleted: some, state: state({ automatic: true, waiting: null }) } });
    await show(createElement(VersionsCleanupQuestion, {}));
    await press(texts.versionsCleanupDelete);
    expect(alerts()).toEqual([text]);

    answer({ get_versions_cleanup: [], list_all_file_versions: [], versions_disk_usage: 0, cleanup_versions: some });
    await show(createElement(VersionBrowser, {}));
    await press(texts.cleanupVersions);
    expect(alerts()).toEqual([text]);
    answer({ get_versions_cleanup: [], list_all_file_versions: [], versions_disk_usage: 0, cleanup_versions: deleted() });
    await press(texts.cleanupVersions);
    expect(alerts()).toEqual([]);
});

it('"Not now" hides the question from the panel, and the versions window goes on asking', async () => {
    const later = state({ not_now: true });
    answer({ get_versions_cleanup: [state()], postpone_versions_cleanup: later });
    await show(createElement(VersionsCleanupQuestion, { onShowVersions: vi.fn() }));
    await press(texts.versionsCleanupNotNow);
    expect(calls('postpone_versions_cleanup')).toEqual([{ scope: 'one' }]);
    expect(host.textContent).toBe('');

    answer({ get_versions_cleanup: [later], list_all_file_versions: [], versions_disk_usage: 0 });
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
