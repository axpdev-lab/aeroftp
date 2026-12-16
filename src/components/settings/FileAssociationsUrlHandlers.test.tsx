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
            // Mirrors url_handlers::apply_inner: a default needs the scheme
            // enabled, and making one scheme default touches only that one.
            if (args!.makeDefault && !args!.enabled) {
                throw new Error('Enable this scheme before making AeroFTP its default handler');
            }
            const row = handlers.find(h => h.scheme === args!.scheme)!;
            row.enabled = args!.enabled as boolean;
            if (args!.makeDefault) {
                row.isDefault = true;
                row.currentHandler = 'AeroFTP';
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
/** Accessible name as assistive technology computes it for these controls:
 *  aria-labelledby (each referenced node's text, a self reference counting
 *  as the element's own text), else aria-label, else the text content. */
const accessibleName = (el: Element): string => {
    const ids = el.getAttribute('aria-labelledby');
    if (ids) {
        return ids.split(/\s+/).map(id => document.getElementById(id)?.textContent?.trim() ?? '').join(' ').trim();
    }
    return (el.getAttribute('aria-label') ?? el.textContent ?? '').trim();
};
const roleOf = (el: Element) =>
    el instanceof HTMLInputElement && el.type === 'checkbox' ? 'checkbox' : el.tagName === 'BUTTON' ? 'button' : '';
const byRole = (role: 'checkbox' | 'button', name: string) =>
    Array.from(host.querySelectorAll('input, button')).filter(el => roleOf(el) === role && accessibleName(el) === name);
const deferred = <T,>() => {
    let resolve!: (value: T) => void;
    const promise = new Promise<T>(r => { resolve = r; });
    return { promise, resolve };
};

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

    it('Make default is a separate action applying {scheme, enabled: true, makeDefault: true}, scoped to its scheme', async () => {
        await render();
        // SFTP does not accept links yet: enable it first.
        await act(async () => { toggles()[1].click(); });
        await act(async () => { buttonIn(rowOf('sftp'), 'urlHandlers.makeDefault')!.click(); });
        expect(invoke).toHaveBeenCalledWith('url_handlers_apply', { scheme: 'sftp', enabled: true, makeDefault: true });
        expect(host.textContent).not.toContain('Enable this scheme');
        // sftp is now default, and ftp keeps its own default badge.
        expect(rowOf('sftp').textContent).toContain('settings.fileAssociationDefault');
        expect(rowOf('ftp').textContent).toContain('settings.fileAssociationDefault');
        expect(buttonIn(rowOf('sftp'), 'urlHandlers.makeDefault')).toBeUndefined();
    });

    it('Make default is disabled while Accept links is off, says why, sends nothing, and becomes available once enabled', async () => {
        await render();
        const button = buttonIn(rowOf('sftp'), 'urlHandlers.makeDefault')!;
        expect(button.disabled).toBe(true);
        expect(rowOf('sftp').textContent).toContain('urlHandlers.enableFirst');
        const hint = document.getElementById(button.getAttribute('aria-describedby')!);
        expect(hint?.textContent).toBe('urlHandlers.enableFirst');
        expect(button.title).toBe('urlHandlers.enableFirst');
        await act(async () => { button.click(); });
        expect(invoke.mock.calls.filter(([command]) => command === 'url_handlers_apply')).toHaveLength(0);

        await act(async () => { toggles()[1].click(); });
        const enabledButton = buttonIn(rowOf('sftp'), 'urlHandlers.makeDefault')!;
        expect(enabledButton.disabled).toBe(false);
        expect(enabledButton.hasAttribute('aria-describedby')).toBe(false);
        expect(rowOf('sftp').textContent).not.toContain('urlHandlers.enableFirst');
    });

    it('Make default is disabled while any apply is pending', async () => {
        handlers[1].enabled = true;
        const pending = deferred<UrlHandlerStatus[]>();
        const normal = invoke.getMockImplementation()!;
        invoke.mockImplementation((command: string, args?: Record<string, unknown>) =>
            command === 'url_handlers_apply' ? pending.promise : normal(command, args));
        await render();
        expect(buttonIn(rowOf('sftp'), 'urlHandlers.makeDefault')!.disabled).toBe(false);
        await act(async () => { toggles()[2].click(); });
        expect(buttonIn(rowOf('sftp'), 'urlHandlers.makeDefault')!.disabled).toBe(true);
        await act(async () => { pending.resolve(structuredClone(handlers)); });
        expect(buttonIn(rowOf('sftp'), 'urlHandlers.makeDefault')!.disabled).toBe(false);
    });

    it('names every control with its row scheme, so FTP and SFTP controls are distinct by role and name', async () => {
        await render();
        const ftpToggle = byRole('checkbox', 'urlHandlers.enabled ftp://');
        const sftpToggle = byRole('checkbox', 'urlHandlers.enabled sftp://');
        expect(ftpToggle).toHaveLength(1);
        expect(sftpToggle).toHaveLength(1);
        expect(ftpToggle[0]).toBe(rowOf('ftp').querySelector('input[type=checkbox]'));
        expect(sftpToggle[0]).toBe(rowOf('sftp').querySelector('input[type=checkbox]'));
        expect(byRole('button', 'urlHandlers.makeDefault sftp://')).toHaveLength(1);
        expect(byRole('button', 'urlHandlers.makeDefault ftp://')).toHaveLength(0);
        // The visible labels are unchanged.
        expect(rowOf('ftp').querySelector('label')!.textContent).toBe('urlHandlers.enabled');
        expect(buttonIn(rowOf('sftp'), 'urlHandlers.makeDefault')).toBeTruthy();
        // The named toggle still drives its own row.
        await act(async () => { (sftpToggle[0] as HTMLInputElement).click(); });
        expect(invoke).toHaveBeenCalledWith('url_handlers_apply', { scheme: 'sftp', enabled: true, makeDefault: false });
    });

    it('keeps the applied state when an older status refresh finishes after the apply', async () => {
        await render();
        const stale = deferred<UrlHandlerStatus[]>();
        const staleSnapshot = structuredClone(handlers);
        const normal = invoke.getMockImplementation()!;
        invoke.mockImplementation((command: string, args?: Record<string, unknown>) =>
            command === 'url_handlers_status' ? stale.promise : normal(command, args));
        // A refresh starts and its status read stays pending...
        await act(async () => { (host.querySelector('button[aria-label="settings.fileAssociationRefresh"]') as HTMLButtonElement).click(); });
        // ...then an apply starts and resolves first.
        await act(async () => { toggles()[1].click(); });
        expect(toggles().map(t => t.checked)).toEqual([true, true, false]);
        // The older read lands with the pre-apply snapshot and is ignored.
        await act(async () => { stale.resolve(staleSnapshot); });
        expect(toggles().map(t => t.checked)).toEqual([true, true, false]);
    });

    it('ignores an older status refresh that fails after the apply', async () => {
        await render();
        let rejectStale!: (error: Error) => void;
        const stale = new Promise<UrlHandlerStatus[]>((_, reject) => { rejectStale = reject; });
        const normal = invoke.getMockImplementation()!;
        invoke.mockImplementation((command: string, args?: Record<string, unknown>) =>
            command === 'url_handlers_status' ? stale : normal(command, args));
        await act(async () => { (host.querySelector('button[aria-label="settings.fileAssociationRefresh"]') as HTMLButtonElement).click(); });
        await act(async () => { toggles()[1].click(); });
        await act(async () => { rejectStale(new Error('stale status failed')); });
        expect(host.textContent).not.toContain('stale status failed');
        expect(toggles().map(t => t.checked)).toEqual([true, true, false]);
    });

    const clickRefresh = async () => {
        await act(async () => { (host.querySelector('button[aria-label="settings.fileAssociationRefresh"]') as HTMLButtonElement).click(); });
    };
    /** url_handlers_status answers from a queue of deferred reads, in call order. */
    const queueStatusReads = () => {
        const reads: Array<{ resolve: (v: UrlHandlerStatus[]) => void; reject: (e: Error) => void }> = [];
        const normal = invoke.getMockImplementation()!;
        invoke.mockImplementation((command: string, args?: Record<string, unknown>) => {
            if (command !== 'url_handlers_status') return normal(command, args);
            return new Promise<UrlHandlerStatus[]>((resolve, reject) => { reads.push({ resolve, reject }); });
        });
        return reads;
    };
    const applyError = () => host.querySelector('[data-url-handlers-error="apply"]')?.textContent ?? null;
    const statusError = () => host.querySelector('[data-url-handlers-error="status"]')?.textContent ?? null;

    it('an older Refresh that fails after a newer one succeeded cannot replace its result', async () => {
        await render();
        const reads = queueStatusReads();
        await clickRefresh();
        await clickRefresh();
        expect(reads).toHaveLength(2);
        const newer = structuredClone(handlers);
        newer[1].enabled = true;
        // Settled in reverse order: the newer read first, then the older fails.
        await act(async () => { reads[1].resolve(newer); });
        expect(toggles().map(t => t.checked)).toEqual([true, true, false]);
        await act(async () => { reads[0].reject(new Error('older status read failed')); });
        expect(host.textContent).not.toContain('older status read failed');
        expect(statusError()).toBeNull();
        expect(toggles().map(t => t.checked)).toEqual([true, true, false]);
    });

    it('an older Refresh that succeeds after a newer one failed cannot clear the newer error', async () => {
        await render();
        const reads = queueStatusReads();
        await clickRefresh();
        await clickRefresh();
        await act(async () => { reads[1].reject(new Error('newer status read failed')); });
        expect(statusError()).toBe('newer status read failed');
        await act(async () => { reads[0].resolve(structuredClone(handlers)); });
        expect(statusError()).toBe('newer status read failed');
    });

    it('a Refresh started during the failed-apply recovery leaves the apply error visible when it lands after it', async () => {
        await render();
        const reads = queueStatusReads();
        const normal = invoke.getMockImplementation()!;
        invoke.mockImplementation((command: string, args?: Record<string, unknown>) =>
            command === 'url_handlers_apply' ? Promise.reject(new Error('xdg-mime failed')) : normal(command, args));
        // The apply fails and its recovery read stays pending...
        await act(async () => { toggles()[1].click(); });
        expect(reads).toHaveLength(1);
        // ...a Refresh starts during the recovery...
        await clickRefresh();
        expect(reads).toHaveLength(2);
        // ...the recovery read settles and the apply error is reported...
        await act(async () => { reads[0].resolve(structuredClone(handlers)); });
        expect(applyError()).toBe('xdg-mime failed');
        // ...while the rows shown are not yet the OS state: the Refresh that
        // superseded the recovery read is still running, so nothing is actionable.
        expect(toggles().every(t => t.disabled)).toBe(true);
        expect(buttonIn(rowOf('sftp'), 'urlHandlers.makeDefault')!.disabled).toBe(true);
        // ...and the Refresh succeeding afterwards, with a changed catalog,
        // keeps the error and makes the rows it shows actionable again.
        const changed = catalog().map(h => h.scheme === 'sftp' ? { ...h, enabled: true, currentHandler: 'Changed SSH app' } : h);
        await act(async () => { reads[1].resolve(structuredClone(changed)); });
        expect(applyError()).toBe('xdg-mime failed');
        expect(statusError()).toBeNull();
        expect(rows()).toHaveLength(3);
        expect(rowOf('sftp').textContent).toContain('Changed SSH app');
        expect(toggles().map(t => t.disabled)).toEqual([false, false, false]);
        expect(buttonIn(rowOf('sftp'), 'urlHandlers.makeDefault')!.disabled).toBe(false);

        // An explicit Refresh started after the recovery ended clears it.
        await clickRefresh();
        expect(applyError()).toBeNull();
        await act(async () => { reads[2].resolve(structuredClone(handlers)); });
        expect(applyError()).toBeNull();
    });

    it('the next apply clears a previous apply error', async () => {
        await render();
        const normal = invoke.getMockImplementation()!;
        let fail = true;
        invoke.mockImplementation((command: string, args?: Record<string, unknown>) =>
            command === 'url_handlers_apply' && fail ? Promise.reject(new Error('xdg-mime failed')) : normal(command, args));
        await act(async () => { toggles()[1].click(); });
        expect(applyError()).toBe('xdg-mime failed');
        fail = false;
        await act(async () => { toggles()[1].click(); });
        expect(applyError()).toBeNull();
        expect(toggles().map(t => t.checked)).toEqual([true, true, false]);
    });

    it('reports an apply failure and shows the reloaded real state', async () => {
        const normal = invoke.getMockImplementation()!;
        invoke.mockImplementation((command: string, args?: Record<string, unknown>) => {
            if (command === 'url_handlers_apply') {
                // The OS state moved meanwhile: the reload returns a
                // different snapshot from the one on screen.
                handlers[2].enabled = true;
                handlers[0].currentHandler = 'Reloaded FTP app';
                return Promise.reject(new Error('xdg-mime failed'));
            }
            return normal(command, args);
        });
        await render();
        expect(toggles().map(t => t.checked)).toEqual([true, false, false]);
        const statusCalls = () => invoke.mock.calls.filter(([command]) => command === 'url_handlers_status').length;
        const before = statusCalls();
        await act(async () => { toggles()[1].click(); });
        expect(statusCalls()).toBe(before + 1);
        expect(host.textContent).toContain('xdg-mime failed');
        expect(toggles().map(t => t.checked)).toEqual([true, false, true]);
        expect(rowOf('ftp').textContent).toContain('Reloaded FTP app');
    });
});
