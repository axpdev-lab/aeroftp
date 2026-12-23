// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { act, createElement as h } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const copy = vi.hoisted(() => vi.fn());
vi.mock('../../i18n', () => ({ useTranslation: () => (key: string) => key }));
vi.mock('../../hooks/useClipboardCopy', () => ({ useClipboardCopy: () => ({ copied: false, copy }) }));
vi.mock('../../utils/openUrl', () => ({ openUrl: vi.fn() }));
import { SettingsOAuthApps, type OAuthAppId, type OAuthAppKeys } from './SettingsOAuthApps';

const IDS: OAuthAppId[] = ['googledrive', 'dropbox', 'onedrive', 'box', 'pcloud', 'fourshared', 'zohoworkdrive', 'yandexdisk'];
const apps = Object.fromEntries(IDS.map(id => [id, { clientId: `id-${id}`, clientSecret: `secret-${id}` }])) as OAuthAppKeys;
const onChange = vi.fn();

let root: Root;
let host: HTMLDivElement;
const render = (keys: OAuthAppKeys | null = apps) => act(async () => {
    root.render(keys && h(SettingsOAuthApps, { apps: keys, onChange }));
});
const field = (value: string) => [...host.querySelectorAll('input')].find(input => input.value === value)!;
const buttons = (value: string) => [...field(value).parentElement!.querySelectorAll('button')];
const eye = (value: string) => buttons(value).find(b => b.title.endsWith('Secrets'))!;
const copyButton = (value: string) => buttons(value).find(b => b.title === 'common.copy');

beforeEach(async () => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
    copy.mockReset();
    onChange.mockReset();
    await render();
});
afterEach(async () => {
    await act(async () => { root.unmount(); });
    host.remove();
});

describe('Settings > OAuth Providers', () => {
    it('opens with every secret hidden and no way to copy one', () => {
        for (const id of IDS) {
            expect(field(`secret-${id}`).type).toBe('password');
            expect(copyButton(`secret-${id}`)).toBeUndefined();
            expect(field(`id-${id}`).type).toBe('text');
            expect(copyButton(`id-${id}`)).toBeDefined();
        }
    });

    it('shows one secret at a time, which can then be copied', async () => {
        await act(async () => { eye('secret-dropbox').click(); });
        expect(IDS.filter(id => field(`secret-${id}`).type === 'text')).toEqual(['dropbox']);
        await act(async () => { copyButton('secret-dropbox')!.click(); });
        expect(copy).toHaveBeenCalledWith('secret-dropbox');
        await act(async () => { eye('secret-dropbox').click(); });
        expect(field('secret-dropbox').type).toBe('password');
    });

    it('hides a shown secret again after the tab was left', async () => {
        await act(async () => { eye('secret-box').click(); });
        await render(null);
        await render();
        expect(field('secret-box').type).toBe('password');
    });

    it('offers no copy for an empty key and keeps every control from agents', async () => {
        await render({ ...apps, box: { clientId: '', clientSecret: '' } });
        expect(host.querySelectorAll('button[title="common.copy"]')).toHaveLength(IDS.length - 1);
        for (const button of host.querySelectorAll('button[title="common.copy"], button[title^="settings.showSecrets"]')) {
            expect(button.getAttribute('data-agent')).toBe('deny');
        }
    });

    it('is taken off the page while the app is locked', () => {
        const read = (path: string) => readFileSync(resolve(process.cwd(), path), 'utf8');
        expect(read('src/components/SettingsPanel.tsx')).toMatch(/activeTab === 'cloudproviders' && !isAppLocked && <SettingsOAuthApps/);
        expect(read('src/App.tsx')).toMatch(/<SettingsPanel\s+isOpen=\{showSettingsPanel\}\s+isAppLocked=\{isAppLocked \|\| accountLockState === 'needed'\}/);
    });
});
