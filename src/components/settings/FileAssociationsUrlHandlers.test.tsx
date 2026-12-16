// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { FileAssociationsPanel } from './FileAssociationsPanel';

const invoke = vi.hoisted(() => vi.fn());
const translate = (key: string) => key;
vi.mock('@tauri-apps/api/core', () => ({ invoke }));
vi.mock('../../i18n', () => ({ useTranslation: () => translate }));

interface UrlHandlerStatus {
    scheme: string;
    enabled: boolean;
    currentHandler: string | null;
    isDefault: boolean;
    managedBy: string;
    canMakeDefault: boolean;
}

let host: HTMLDivElement;
let root: Root;
let handlers: UrlHandlerStatus[];

const catalog = (): UrlHandlerStatus[] => [
    { scheme: 'ftp', enabled: true, currentHandler: 'AeroFTP', isDefault: true, managedBy: 'aeroftp', canMakeDefault: true },
    { scheme: 'sftp', enabled: false, currentHandler: 'Other SSH app', isDefault: false, managedBy: 'other', canMakeDefault: true },
    { scheme: 's3', enabled: false, currentHandler: null, isDefault: false, managedBy: 'none', canMakeDefault: false },
];

beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    host = document.createElement('div'); document.body.append(host); root = createRoot(host);
    handlers = catalog();
    invoke.mockReset().mockImplementation(async (command: string, args?: Record<string, unknown>) => {
        if (command === 'file_associations_status') {
            return { platform: 'macos', canApplyDirectly: false, requiresOsConfirmation: false, items: [] };
        }
        if (command === 'url_handlers_status') return structuredClone(handlers);
        if (command === 'url_handlers_apply') {
            const row = handlers.find(h => h.scheme === args!.scheme)!;
            row.enabled = args!.enabled as boolean;
            if (args!.makeDefault) {
                for (const other of handlers) other.isDefault = other.scheme === row.scheme;
                row.isDefault = true;
            }
            return structuredClone(handlers);
        }
        return undefined;
    });
});
afterEach(async () => { await act(async () => root.unmount()); host.remove(); });

const render = async () => { await act(async () => root.render(createElement(FileAssociationsPanel))); };
const rows = () => Array.from(host.querySelectorAll('[data-url-handler-row]')) as HTMLElement[];
const rowOf = (scheme: string) => rows().find(r => r.textContent?.includes(`${scheme}://`))!;
const toggles = () => Array.from(host.querySelectorAll<HTMLInputElement>('input[type=checkbox]'));
const buttonIn = (row: HTMLElement, text: string) =>
    Array.from(row.querySelectorAll('button')).find(b => b.textContent === text);

describe('FileAssociationsPanel protocol links (URL handlers)', () => {
    it('loads the catalog with url_handlers_status and no args, on macOS too', async () => {
        await render();
        expect(invoke).toHaveBeenCalledWith('url_handlers_status');
        expect(host.textContent).toContain('urlHandlers.title');
        expect(rows().map(r => r.textContent)).toHaveLength(3);
        expect(rowOf('ftp').textContent).toContain('ftp://');
        expect(rowOf('sftp').textContent).toContain('Other SSH app');
    });

    it('shows one Accept-links toggle per scheme and a Default badge, no Make-default on the default row', async () => {
        await render();
        expect(toggles().map(t => t.checked)).toEqual([true, false, false]);
        expect(host.textContent).toContain('urlHandlers.enabled');
        expect(rowOf('ftp').textContent).toContain('settings.fileAssociationDefault');
        expect(buttonIn(rowOf('ftp'), 'urlHandlers.makeDefault')).toBeUndefined();
        expect(buttonIn(rowOf('sftp'), 'urlHandlers.makeDefault')).toBeTruthy();
        // canMakeDefault false: no Make-default button for s3.
        expect(buttonIn(rowOf('s3'), 'urlHandlers.makeDefault')).toBeUndefined();
    });

    it('the Accept-links toggle applies {scheme, enabled, makeDefault: false} and re-renders the returned catalog', async () => {
        await render();
        const sftpToggle = toggles()[1];
        await act(async () => { sftpToggle.click(); });
        expect(invoke).toHaveBeenCalledWith('url_handlers_apply', { scheme: 'sftp', enabled: true, makeDefault: false });
        expect(toggles().map(t => t.checked)).toEqual([true, true, false]);
    });

    it('Make default is a separate action applying {scheme, enabled, makeDefault: true}', async () => {
        await render();
        await act(async () => { buttonIn(rowOf('sftp'), 'urlHandlers.makeDefault')!.click(); });
        expect(invoke).toHaveBeenCalledWith('url_handlers_apply', { scheme: 'sftp', enabled: false, makeDefault: true });
        // The returned array moved the default badge to sftp.
        expect(rowOf('sftp').textContent).toContain('settings.fileAssociationDefault');
        expect(rowOf('ftp').textContent).not.toContain('settings.fileAssociationDefault');
        expect(buttonIn(rowOf('sftp'), 'urlHandlers.makeDefault')).toBeUndefined();
    });

    it('reports an apply failure and reloads the real state', async () => {
        const normal = invoke.getMockImplementation()!;
        invoke.mockImplementation((command: string, args?: Record<string, unknown>) =>
            command === 'url_handlers_apply' ? Promise.reject(new Error('xdg-mime failed')) : normal(command, args));
        await render();
        await act(async () => { toggles()[1].click(); });
        expect(host.textContent).toContain('xdg-mime failed');
        // The reload put the untouched catalog back.
        expect(toggles().map(t => t.checked)).toEqual([true, false, false]);
    });
});
