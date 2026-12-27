// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
import React from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { SettingsAeroCloudTab } from './SettingsAeroCloudTab';
import settingsPanelSource from '../SettingsPanel.tsx?raw';
import { isMsixInstall } from '../../utils/storeAutostart';

const mocks = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: mocks.invoke }));
vi.mock('../../i18n', () => ({ useTranslation: () => (key: string) => key }));
vi.mock('../SyncScheduler', () => ({ SyncScheduler: () => null }));
vi.mock('../WatcherStatus', () => ({ WatcherStatus: () => null }));

let root: Root;
let host: HTMLDivElement;
beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    mocks.invoke.mockImplementation(async (command: string) => {
        if (command === 'get_cloud_config') return {
            enabled: true, cloud_name: 'c', local_folder: '/local', remote_folder: '/r', server_profile: 'nas',
            sync_interval_secs: 300, sync_on_change: true, sync_on_startup: false, exclude_patterns: [],
            conflict_strategy: 'ask_user', public_url_base: null, protocol_type: 'sftp', last_sync: null,
        };
        if (command === 'get_cloud_status') return { type: 'idle' };
        return command === 'get_cloud_open_items' ? [] : null;
    });
    host = document.createElement('div'); document.body.append(host); root = createRoot(host);
});
afterEach(async () => {
    await React.act(async () => root.unmount());
    host.remove(); vi.restoreAllMocks(); mocks.invoke.mockReset();
});

describe('the file manager icons in the AeroCloud settings', () => {
    // On Windows only the Store package gives the files an icon.
    it.each([
        ['the Store package on Windows', 'Win32', 'msix', 'settings.windowsBadgeDesc'],
        ['a normal install on Windows', 'Win32', 'msi', null],
        ['Windows, install format not read yet', 'Win32', null, null],
        ['Linux', 'Linux x86_64', 'deb', 'settings.linuxBadgeDesc'],
        ['Linux, install format not read yet', 'Linux x86_64', null, 'settings.linuxBadgeDesc'],
    ])('%s', async (_name, platform, installFormat, description) => {
        vi.spyOn(window.navigator, 'platform', 'get').mockReturnValue(platform);
        await React.act(async () => root.render(
            <SettingsAeroCloudTab stopping={false} storePackage={isMsixInstall(installFormat)} onClose={vi.fn()} />,
        ));
        const text = host.textContent ?? '';
        expect(text, 'the tab is loaded').toContain('common.save');
        const shown = ['settings.windowsBadgeDesc', 'settings.linuxBadgeDesc'].filter(key => text.includes(key));
        expect(shown).toEqual(description ? [description] : []);
        expect(text.includes('settings.fileManagerIntegration')).toBe(description !== null);
        expect(text.includes('settings.installBadges')).toBe(platform.startsWith('Linux'));
    });

    it('the settings window says which install this is', () => {
        const tab = /<SettingsAeroCloudTab [^>]*>/.exec(settingsPanelSource)?.[0];
        expect(tab).toContain('storePackage={isMsixInstall(installFormat)}');
    });
});
