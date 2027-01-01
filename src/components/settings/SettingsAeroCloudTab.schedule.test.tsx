// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
import React from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { SettingsAeroCloudTab } from './SettingsAeroCloudTab';

const mocks = vi.hoisted(() => ({ invoke: vi.fn(), cloud: { enabled: true, paused: false } }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: mocks.invoke }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock('../../i18n', () => ({ useTranslation: () => (key: string) => key }));
vi.mock('../WatcherStatus', () => ({ WatcherStatus: () => null }));

let root: Root;
let host: HTMLDivElement;
beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    mocks.invoke.mockImplementation(async (command: string) => {
        if (command === 'get_cloud_config') return {
            ...mocks.cloud, cloud_name: 'c', local_folder: '/local', remote_folder: '/r', server_profile: 'nas',
            sync_interval_secs: 300, sync_on_change: true, sync_on_startup: false, exclude_patterns: [],
            conflict_strategy: 'ask_user', public_url_base: null, protocol_type: 'sftp', last_sync: null,
        };
        if (command === 'get_cloud_status') return { type: 'idle' };
        if (command === 'get_sync_schedule_cmd') return {
            enabled: true, interval_secs: 3600, time_window: null, paused: false, last_sync: null,
        };
        return command === 'get_cloud_open_items' ? [] : null;
    });
    host = document.createElement('div'); document.body.append(host); root = createRoot(host);
});
afterEach(async () => {
    await React.act(async () => root.unmount());
    host.remove(); mocks.invoke.mockReset();
});

// A saved schedule outlives AeroCloud being turned off, and the next setup starts with it.
it.each([
    ['on', { enabled: true, paused: false }],
    ['paused', { enabled: true, paused: true }],
    ['off', { enabled: false, paused: false }],
])('the saved schedule can be changed with AeroCloud %s', async (_name, cloud) => {
    mocks.cloud = cloud;
    await React.act(async () => root.render(
        <SettingsAeroCloudTab stopping={false} storePackage={false} onClose={vi.fn()} />,
    ));
    const interval = Array.from(host.querySelectorAll('select')).find(s => s.value === '3600')!;
    expect(interval.disabled).toBe(false);
    await React.act(async () => {
        interval.value = '86400';
        interval.dispatchEvent(new Event('change', { bubbles: true }));
    });
    expect(mocks.invoke).toHaveBeenCalledWith('save_sync_schedule_cmd', {
        schedule: expect.objectContaining({ interval_secs: 86400 }),
    });
});
