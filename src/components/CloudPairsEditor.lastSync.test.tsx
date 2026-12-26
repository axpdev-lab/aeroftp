// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
import React from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, expect, it, vi } from 'vitest';
import { CloudPairsEditor } from './CloudPairsEditor';

const mocks = vi.hoisted(() => ({ invoke: vi.fn(), ended: [] as (() => unknown)[] }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: mocks.invoke }));
vi.mock('@tauri-apps/api/event', () => ({
    listen: async (event: string, handler: () => unknown) => { if (event === 'cloud_sync_complete') mocks.ended.push(handler); return () => { mocks.ended = mocks.ended.filter(h => h !== handler); }; },
}));
vi.mock('../i18n', () => ({ useTranslation: () => (key: string) => key }));
vi.mock('../utils/serverProfileStore', () => ({ loadSavedServerProfiles: async () => [] }));

let root: Root | undefined;
let host: HTMLDivElement;
afterEach(async () => { if (root) await React.act(async () => root!.unmount()); host?.remove(); root = undefined; mocks.invoke.mockReset(); });

it('shows the date of a sync that ends while it is open, and keeps what is typed', async () => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    const pair = (id: string) => ({ id, name: id, local_path: `/${id}`, remote_path: `/r/${id}`, enabled: true, server_profile: 'nas', protocol_type: 'ftp', connection_params: {}, last_sync: null as string | null });
    let stored = [pair('a'), pair('b')];
    mocks.invoke.mockImplementation(async (command: string, args?: { config?: unknown }) => {
        if (command === 'get_cloud_pairs_config') return { pairs: stored, parallel_pairs: false };
        if (command === 'save_cloud_pairs_config_cmd') return args!.config;
        return undefined;
    });
    host = document.createElement('div'); document.body.append(host); root = createRoot(host);
    await React.act(async () => root!.render(<CloudPairsEditor isOpen onClose={vi.fn()} />));
    const never = () => host.textContent!.split('cloud.neverSynced').length - 1;
    expect(never()).toBe(2);

    const name = host.querySelector<HTMLInputElement>('input[placeholder="cloud.pairNamePlaceholder"]')!;
    await React.act(async () => {
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(name, 'typed');
        name.dispatchEvent(new Event('input', { bubbles: true }));
    });
    stored = [{ ...pair('a'), last_sync: '2026-12-25T12:00:00Z', name: 'from the file' }, pair('b')];
    await React.act(async () => { for (const ended of mocks.ended) await ended(); });

    expect(never()).toBe(1);
    expect(host.textContent).toContain(new Date('2026-12-25T12:00:00Z').toLocaleString());
    expect(name.value).toBe('typed');
    // Saved, the date is no edit of the user: it is in the list as read too.
    const save = [...host.querySelectorAll('button')].find(button => button.textContent === 'common.save')!;
    await React.act(async () => save.click());
    const sent = mocks.invoke.mock.calls.find(([command]) => command === 'save_cloud_pairs_config_cmd')![1] as { readAs: { pairs: { name: string; last_sync: string | null }[] } };
    expect(sent.readAs.pairs[0]).toMatchObject({ name: 'a', last_sync: '2026-12-25T12:00:00Z' });
});

it('takes no late reply with an older sync date for an edit', async () => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    const pair = { id: 'a', name: 'a', local_path: '/a', remote_path: '/r', enabled: true, server_profile: 'nas', protocol_type: 'ftp', connection_params: {}, last_sync: null as string | null };
    let stored = pair;
    let reply!: (saved: unknown) => void;
    let sent: unknown;
    mocks.invoke.mockImplementation(async (command: string, args?: { config?: unknown }) => {
        if (command === 'get_cloud_pairs_config') return { pairs: [stored], parallel_pairs: false };
        if (command === 'save_cloud_pairs_config_cmd') { sent = args!.config; return new Promise(resolve => { reply = resolve; }); }
        return undefined;
    });
    const onClose = vi.fn();
    host = document.createElement('div'); document.body.append(host); root = createRoot(host);
    await React.act(async () => root!.render(<CloudPairsEditor isOpen onClose={onClose} />));
    await React.act(async () => host.querySelector<HTMLElement>('button[title="cloud.disable"]')!.click());
    // The sync writes its date after the save of the toggle read the file.
    stored = { ...pair, enabled: false, last_sync: '2026-12-25T12:00:00Z' };
    await React.act(async () => { for (const ended of mocks.ended) await ended(); });
    await React.act(async () => reply(sent));
    await React.act(async () => { window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' })); });
    expect(onClose, 'nothing was typed: it closes without asking').toHaveBeenCalled();
});
