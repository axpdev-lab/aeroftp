// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { act, createElement, StrictMode } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ConnectUrlModal } from './ConnectUrlModal';
import { useKeyboardShortcuts } from '../hooks/useKeyboardShortcuts';

const invoke = vi.hoisted(() => vi.fn());
const saveLaunchUrlProfile = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke }));
vi.mock('../i18n', () => ({
    useTranslation: () => (key: string) => key,
}));
vi.mock('../utils/connectUrlSave', () => ({ saveLaunchUrlProfile }));
vi.mock('../utils/serverProfileStore', () => ({ PROFILES_CHANGED_EVENT: 'aeroftp-profiles-changed' }));

let root: Root;
let host: HTMLDivElement;

beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    invoke.mockReset();
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
});
afterEach(async () => {
    await act(async () => root.unmount());
    host.remove();
});

const render = async (onClose: () => void) => {
    await act(async () => root.render(createElement(ConnectUrlModal, { onClose })));
};
const input = () => {
    const el = host.querySelector('input');
    if (!el) throw new Error('no input');
    return el;
};
const typeInto = (el: HTMLInputElement, value: string) => act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(el, value);
    el.dispatchEvent(new Event('input', { bubbles: true }));
});
// Typing over the current selection, the way the browser replaces it.
const typeOver = (el: HTMLInputElement, text: string) => act(async () => {
    const start = el.selectionStart ?? el.value.length;
    const end = el.selectionEnd ?? el.value.length;
    const next = el.value.slice(0, start) + text + el.value.slice(end);
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(el, next);
    el.dispatchEvent(new Event('input', { bubbles: true }));
    el.setSelectionRange(start + text.length, start + text.length);
});
const key = (el: Element, k: string, opts: { shiftKey?: boolean } = {}) => {
    let event: KeyboardEvent | null = null;
    act(() => {
        event = new KeyboardEvent('keydown', { key: k, bubbles: true, cancelable: true, shiftKey: !!opts.shiftKey });
        el.dispatchEvent(event);
    });
    return event!;
};
// requestAnimationFrame in jsdom runs on a timer; flush it.
const flush = () => act(async () => { await new Promise((resolve) => setTimeout(resolve, 20)); });

describe('ConnectUrlModal', () => {
    it('Tab completes the typed fragment into a template and selects the first placeholder with its braces', async () => {
        await render(() => {});
        const el = input();
        await typeInto(el, 'sft');
        await key(el, 'Tab');
        await flush();
        expect(el.value).toBe('sftp://{user}@{host}/{path}');
        expect(el.selectionStart).toBe(7);
        expect(el.selectionEnd).toBe(13);
        expect(el.value.slice(el.selectionStart ?? 0, el.selectionEnd ?? 0)).toBe('{user}');
    });

    it('Tab jumps through the placeholders {user} -> {host} -> {path}', async () => {
        await render(() => {});
        const el = input();
        await typeInto(el, 'sft');
        await key(el, 'Tab');
        await flush();
        await key(el, 'Tab');
        expect(el.value.slice(el.selectionStart ?? 0, el.selectionEnd ?? 0)).toBe('{host}');
        await key(el, 'Tab');
        expect(el.value.slice(el.selectionStart ?? 0, el.selectionEnd ?? 0)).toBe('{path}');
        // Past the last placeholder the caret moves to the end once...
        const tabEnd = key(el, 'Tab');
        expect(tabEnd.defaultPrevented).toBe(true);
        expect(el.selectionStart).toBe(el.value.length);
        // ...and the next Tab leaves the field instead of trapping focus.
        const tabOut = key(el, 'Tab');
        expect(tabOut.defaultPrevented).toBe(false);
    });

    it('typing over a selected placeholder replaces the braces too', async () => {
        await render(() => {});
        const el = input();
        await typeInto(el, 'sft');
        await key(el, 'Tab');
        await flush();
        await typeOver(el, 'bob');
        expect(el.value).toBe('sftp://bob@{host}/{path}');
        expect(el.value).not.toContain('{user}');
        await key(el, 'Tab');
        expect(el.value.slice(el.selectionStart ?? 0, el.selectionEnd ?? 0)).toBe('{host}');
    });

    it('Enter submits the URL to open_launch_url and closes on success', async () => {
        const onClose = vi.fn();
        invoke.mockResolvedValue(undefined);
        await render(onClose);
        const el = input();
        await typeInto(el, 'sftp://bob@example.com/reports');
        await key(el, 'Enter');
        await flush();
        expect(invoke).toHaveBeenCalledWith('open_launch_url', { url: 'sftp://bob@example.com/reports', password: null });
        expect(onClose).toHaveBeenCalled();
    });

    it('shows the backend parse error and stays open when the URL is rejected', async () => {
        const onClose = vi.fn();
        invoke.mockRejectedValue('Unsupported URL scheme. Supported: ftp, ftps, sftp');
        await render(onClose);
        const el = input();
        await typeInto(el, 'gopher://host');
        await key(el, 'Enter');
        await flush();
        expect(onClose).not.toHaveBeenCalled();
        expect(host.textContent).toContain('Unsupported URL scheme');
    });

    it('Tab on a complete URL is not captured, so focus can move on; Shift+Tab never is', async () => {
        await render(() => {});
        const el = input();
        await typeInto(el, 'sftp://bob@example.com/reports');
        const tab = key(el, 'Tab');
        expect(tab.defaultPrevented).toBe(false);
        const shiftTab = key(el, 'Tab', { shiftKey: true });
        expect(shiftTab.defaultPrevented).toBe(false);
        // But on a template with placeholders Tab still jumps.
        await typeInto(el, 'sft');
        key(el, 'Tab');
        await flush();
        const tab2 = key(el, 'Tab');
        expect(tab2.defaultPrevented).toBe(true);
        expect(el.value.slice(el.selectionStart ?? 0, el.selectionEnd ?? 0)).toBe('{host}');
    });

    it('Escape closes the modal', async () => {
        const onClose = vi.fn();
        await render(onClose);
        await key(input(), 'Escape');
        expect(onClose).toHaveBeenCalled();
    });

    it('shows the sign-in hint for an account scheme and disables Save to My Servers', async () => {
        await render(() => {});
        const el = input();
        await typeInto(el, 'gdrive://');
        await flush();
        expect(host.textContent).toContain('connectUrl.signInHint');
        const checkbox = host.querySelector('#connect-url-save') as HTMLInputElement;
        expect(checkbox.disabled).toBe(true);
        expect(host.querySelector('input[type="password"]')).toBeNull();
    });

    it('warns when the URL carries an inline password', async () => {
        await render(() => {});
        const el = input();
        await typeInto(el, 'sftp://bob:secret@example.com/');
        await flush();
        expect(host.textContent).toContain('connectUrl.inlinePasswordWarning');
    });

    it('forwards the masked password and clears all state on successful submit', async () => {
        const onClose = vi.fn();
        invoke.mockResolvedValue(undefined);
        await render(onClose);
        const el = input();
        await typeInto(el, 'sftp://bob@example.com/reports');
        const pw = host.querySelector('input[type="password"]') as HTMLInputElement;
        expect(pw).not.toBeNull();
        await typeInto(pw, 'hunter2');
        await key(el, 'Enter');
        await flush();
        expect(invoke).toHaveBeenCalledWith('open_launch_url', { url: 'sftp://bob@example.com/reports', password: 'hunter2' });
        expect(onClose).toHaveBeenCalled();
    });

    it('saves to My Servers via the vault path before connecting, with the smart default name', async () => {
        const onClose = vi.fn();
        invoke.mockImplementation(async (cmd: string) => cmd === 'parse_launch_url'
            ? { kind: 'remoteUrl', protocol: 'sftp', server: 'example.com', username: 'bob', port: 22 }
            : undefined);
        saveLaunchUrlProfile.mockResolvedValue({ id: 'srv_1' });
        await render(onClose);
        const el = input();
        await typeInto(el, 'sftp://bob@example.com/reports');
        const checkbox = host.querySelector('#connect-url-save') as HTMLInputElement;
        await act(async () => { checkbox.click(); });
        const nameInput = [...host.querySelectorAll('input[type="text"]')].find((i) => (i as HTMLInputElement).placeholder === 'connectUrl.profileName') as HTMLInputElement;
        expect(nameInput.value).toBe('bob@example.com');
        await key(el, 'Enter');
        await flush();
        expect(invoke).toHaveBeenCalledWith('parse_launch_url', { url: 'sftp://bob@example.com/reports', password: null });
        expect(saveLaunchUrlProfile).toHaveBeenCalledWith(
            expect.objectContaining({ server: 'example.com' }), 'bob@example.com', undefined,
        );
        expect(invoke).toHaveBeenCalledWith('open_launch_url', { url: 'sftp://bob@example.com/reports', password: null });
        expect(onClose).toHaveBeenCalled();
    });

    it('fails closed when the vault save refuses: no connect, modal stays open', async () => {
        const onClose = vi.fn();
        invoke.mockImplementation(async (cmd: string) => cmd === 'parse_launch_url'
            ? { kind: 'remoteUrl', protocol: 'sftp', server: 'example.com' }
            : undefined);
        saveLaunchUrlProfile.mockRejectedValue('STORE_NOT_READY: vault locked');
        await render(onClose);
        const el = input();
        await typeInto(el, 'sftp://bob@example.com/');
        const checkbox = host.querySelector('#connect-url-save') as HTMLInputElement;
        await act(async () => { checkbox.click(); });
        await key(el, 'Enter');
        await flush();
        expect(saveLaunchUrlProfile).toHaveBeenCalled();
        expect(invoke).not.toHaveBeenCalledWith('open_launch_url', expect.anything());
        expect(onClose).not.toHaveBeenCalled();
        expect(host.textContent).toContain('STORE_NOT_READY');
    });

    it('switching from a direct scheme with a password to a sign-in scheme drops the password', async () => {
        const onClose = vi.fn();
        invoke.mockResolvedValue(undefined);
        await render(onClose);
        const el = input();
        await typeInto(el, 'sftp://bob@example.com/reports');
        const pw = host.querySelector('input[type="password"]') as HTMLInputElement;
        await typeInto(pw, 'hunter2');
        // Changing the URL to an OAuth scheme hides the field and clears it.
        await typeInto(el, 'gdrive://work');
        await flush();
        expect(host.querySelector('input[type="password"]')).toBeNull();
        await key(el, 'Enter');
        await flush();
        expect(invoke).toHaveBeenCalledWith('open_launch_url', { url: 'gdrive://work', password: null });
        expect(onClose).toHaveBeenCalled();
    });

    it('saves an ftpes:// alias URL through the parsed request protocol', async () => {
        const onClose = vi.fn();
        invoke.mockImplementation(async (cmd: string) => cmd === 'parse_launch_url'
            ? { kind: 'remoteUrl', protocol: 'ftp', server: 'nas.lan', username: 'bob', port: 21, options: { tlsMode: 'explicit' } }
            : undefined);
        saveLaunchUrlProfile.mockResolvedValue({ id: 'srv_1' });
        await render(onClose);
        const el = input();
        await typeInto(el, 'ftpes://bob@nas.lan/pub');
        const checkbox = host.querySelector('#connect-url-save') as HTMLInputElement;
        expect(checkbox.disabled).toBe(false);
        await act(async () => { checkbox.click(); });
        await key(el, 'Enter');
        await flush();
        expect(invoke).toHaveBeenCalledWith('parse_launch_url', { url: 'ftpes://bob@nas.lan/pub', password: null });
        expect(saveLaunchUrlProfile).toHaveBeenCalledWith(
            expect.objectContaining({ protocol: 'ftp', server: 'nas.lan' }), 'bob@nas.lan', undefined,
        );
        expect(invoke).toHaveBeenCalledWith('open_launch_url', { url: 'ftpes://bob@nas.lan/pub', password: null });
        expect(onClose).toHaveBeenCalled();
    });

    it('Enter on the Profile Name field submits too', async () => {
        const onClose = vi.fn();
        invoke.mockImplementation(async (cmd: string) => cmd === 'parse_launch_url'
            ? { kind: 'remoteUrl', protocol: 'sftp', server: 'example.com', username: 'bob', port: 22 }
            : undefined);
        saveLaunchUrlProfile.mockResolvedValue({ id: 'srv_1' });
        await render(onClose);
        const el = input();
        await typeInto(el, 'sftp://bob@example.com/reports');
        const checkbox = host.querySelector('#connect-url-save') as HTMLInputElement;
        await act(async () => { checkbox.click(); });
        const nameInput = [...host.querySelectorAll('input[type="text"]')].find((i) => (i as HTMLInputElement).placeholder === 'connectUrl.profileName') as HTMLInputElement;
        expect(nameInput.value).toBe('bob@example.com');
        await key(nameInput, 'Enter');
        await flush();
        expect(invoke).toHaveBeenCalledWith('open_launch_url', { url: 'sftp://bob@example.com/reports', password: null });
        expect(onClose).toHaveBeenCalled();
    });

    it('suggests a profile name without the inline password', async () => {
        await render(() => {});
        const el = input();
        await typeInto(el, 'sftp://bob:SuperSecret@example.com/reports');
        const checkbox = host.querySelector('#connect-url-save') as HTMLInputElement;
        await act(async () => { checkbox.click(); });
        const nameInput = [...host.querySelectorAll('input[type="text"]')].find((i) => (i as HTMLInputElement).placeholder === 'connectUrl.profileName') as HTMLInputElement;
        expect(nameInput.value).toBe('bob@example.com');
        expect(nameInput.value).not.toContain('SuperSecret');
    });

    it('Tab on ftpes keeps the ftpes:// scheme (explicit TLS is not ftps)', async () => {
        await render(() => {});
        const el = input();
        await typeInto(el, 'ftpes');
        await key(el, 'Tab');
        await flush();
        expect(el.value).toBe('ftpes://{user}@{host}/{path}');
    });

    it('a submission cancelled by dismissal does not connect after parse resolves', async () => {
        const onClose = vi.fn();
        let resolveParse: (value: unknown) => void = () => {};
        invoke.mockImplementation(async (cmd: string) => {
            if (cmd === 'parse_launch_url') return new Promise((resolve) => { resolveParse = resolve; });
            return undefined;
        });
        saveLaunchUrlProfile.mockResolvedValue({ id: 'srv_1' });
        await render(onClose);
        const el = input();
        await typeInto(el, 'sftp://bob@example.com/reports');
        const checkbox = host.querySelector('#connect-url-save') as HTMLInputElement;
        await act(async () => { checkbox.click(); });
        await key(el, 'Enter');
        await flush();
        expect(invoke).toHaveBeenCalledWith('parse_launch_url', expect.anything());
        // The user cancels while parsing is pending, then parsing resolves.
        await key(el, 'Escape');
        expect(onClose).toHaveBeenCalled();
        resolveParse({ kind: 'remoteUrl', protocol: 'sftp', server: 'example.com', username: 'bob', port: 22 });
        await flush();
        expect(saveLaunchUrlProfile).not.toHaveBeenCalled();
        expect(invoke).not.toHaveBeenCalledWith('open_launch_url', expect.anything());
    });

    it('ignores the IME composition Enter but submits on an ordinary Enter', async () => {
        const onClose = vi.fn();
        invoke.mockResolvedValue(undefined);
        await render(onClose);
        const el = input();
        await typeInto(el, 'sftp://bob@example.com/reports');
        // An IME confirmation Enter carries isComposing on the native event.
        await act(async () => {
            const ev = new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true });
            Object.defineProperty(ev, 'isComposing', { value: true });
            el.dispatchEvent(ev);
        });
        await flush();
        expect(invoke).not.toHaveBeenCalled();
        await key(el, 'Enter');
        await flush();
        expect(invoke).toHaveBeenCalledWith('open_launch_url', { url: 'sftp://bob@example.com/reports', password: null });
        expect(onClose).toHaveBeenCalled();
    });

    it('the dialog root is a keyboard island and App closes the dialog on lock or account change', () => {
        // The rendered dialog carries the island marker (covered by the hook
        // test: keys on its buttons stay local), and App discards the dialog's
        // URL/password state when the account locks or changes.
        const app = readFileSync(resolve(__dirname, '../App.tsx'), 'utf8');
        expect(app).toContain("if (accountLockState === 'needed' || isAppLocked) setShowConnectUrlModal(false);");
        expect(app).toContain('detail?.accountChanged');
        expect(app).toContain("case 'connect_url':");
        const modal = readFileSync(resolve(__dirname, './ConnectUrlModal.tsx'), 'utf8');
        expect(modal).toContain('data-keyboard-island');
    });

    it('clears the submission error when the password changes', async () => {
        invoke.mockRejectedValue('STORE_NOT_READY: vault locked');
        await render(() => {});
        const el = input();
        await typeInto(el, 'sftp://bob@example.com/');
        await key(el, 'Enter');
        await flush();
        expect(host.textContent).toContain('STORE_NOT_READY');
        const pw = host.querySelector('input[type="password"]') as HTMLInputElement;
        await typeInto(pw, 'hunter2');
        await flush();
        expect(host.textContent).not.toContain('STORE_NOT_READY');
    });

    it('StrictMode: an uninterrupted submission still saves, connects and closes once', async () => {
        const onClose = vi.fn();
        invoke.mockImplementation(async (cmd: string) => {
            if (cmd === 'parse_launch_url') {
                return { kind: 'remoteUrl', protocol: 'sftp', server: 'example.com', port: 22, username: 'bob' };
            }
            return undefined;
        });
        saveLaunchUrlProfile.mockResolvedValue({ id: 'srv_1' });
        await act(async () => {
            root.render(createElement(StrictMode, null, createElement(ConnectUrlModal, { onClose })));
        });
        const el = input();
        await typeInto(el, 'sftp://bob@example.com/reports');
        const checkbox = host.querySelector('#connect-url-save') as HTMLInputElement;
        await act(async () => { checkbox.click(); });
        await key(el, 'Enter');
        await flush();
        // The StrictMode effect replay must not leave the cancellation flag
        // set on the live dialog: the submit runs to the end exactly once.
        expect(saveLaunchUrlProfile).toHaveBeenCalledTimes(1);
        expect(invoke).toHaveBeenCalledWith('open_launch_url', { url: 'sftp://bob@example.com/reports', password: null });
        expect(onClose).toHaveBeenCalledTimes(1);
    });

    it('clears the URL and password and closes when the account changes while the dialog is open', async () => {
        const onClose = vi.fn();
        invoke.mockResolvedValue(undefined);
        await render(onClose);
        const el = input();
        await typeInto(el, 'sftp://bob:secret@example.com/reports');
        const pw = host.querySelector('input[type="password"]') as HTMLInputElement;
        await typeInto(pw, 'hunter2');
        expect(el.value).toContain('secret');
        expect(pw.value).toBe('hunter2');
        await act(async () => {
            window.dispatchEvent(new CustomEvent('aeroftp-profiles-changed', { detail: { accountChanged: true } }));
        });
        await flush();
        expect(el.value).toBe('');
        // The masked field is cleared too (with an empty URL the password
        // field itself is no longer rendered).
        expect((host.querySelector('input[type="password"]') as HTMLInputElement | null)?.value ?? '').toBe('');
        expect(onClose).toHaveBeenCalledTimes(1);
    });

    it('Delete on a button inside the dialog does not reach the global file shortcut', async () => {
        const onDelete = vi.fn();
        const Harness = () => {
            useKeyboardShortcuts({ Delete: onDelete });
            return createElement(ConnectUrlModal, { onClose: () => {} });
        };
        await act(async () => { root.render(createElement(Harness)); });
        // A button of the real dialog (the close X) holds the focus.
        const button = host.querySelector('button[aria-label="common.close"]') as HTMLButtonElement;
        expect(button).toBeTruthy();
        await act(async () => { button.focus(); });
        await act(async () => {
            button.dispatchEvent(new KeyboardEvent('keydown', { key: 'Delete', bubbles: true, cancelable: true }));
        });
        expect(onDelete).not.toHaveBeenCalled();
        // The same key outside the dialog still deletes (focus left the island).
        await act(async () => { (document.activeElement as HTMLElement | null)?.blur(); });
        await act(async () => {
            document.body.dispatchEvent(new KeyboardEvent('keydown', { key: 'Delete', bubbles: true, cancelable: true }));
        });
        expect(onDelete).toHaveBeenCalledTimes(1);
    });

    it('the Finnish saveToServers label is the reviewed wording', () => {
        const fi = JSON.parse(readFileSync(resolve(__dirname, '../i18n/locales/fi.json'), 'utf8'));
        expect(fi.translations.connectUrl.saveToServers).toBe('Tallenna Omiin palvelimiin');
    });

    it('keeps suggestions closed on empty input, opens while typing or on demand, and hides once a scheme is complete', async () => {
        await render(() => {});
        const el = input();
        // Closed on mount and on focus while empty.
        expect(host.querySelector('ul')).toBeNull();
        await act(async () => { el.focus(); });
        expect(host.querySelector('ul')).toBeNull();

        // Typing a fragment opens filtered suggestions.
        await typeInto(el, 'sf');
        expect(host.querySelector('ul')).not.toBeNull();
        expect(host.querySelectorAll('ul li').length).toBeGreaterThan(0);

        // Once a full scheme:// is present, suggestions and chevron disappear.
        await typeInto(el, 'sftp://bob@example.com');
        expect(host.querySelector('ul')).toBeNull();
        expect(host.querySelector('button[aria-expanded]')).toBeNull();

        // Clearing back to empty keeps the list closed until explicitly opened.
        await typeInto(el, '');
        expect(host.querySelector('ul')).toBeNull();
        await key(el, 'ArrowDown');
        expect(host.querySelectorAll('ul li').length).toBeGreaterThan(20);

        // Clicking the chevron toggles the list closed and open again.
        const toggle = host.querySelector('button[aria-expanded]') as HTMLButtonElement;
        expect(toggle.getAttribute('aria-expanded')).toBe('true');
        await act(async () => {
            toggle.dispatchEvent(new MouseEvent('mousedown', { bubbles: true, cancelable: true }));
        });
        expect(host.querySelector('ul')).toBeNull();
    });

    it('Escape closes an open suggestion list before dismissing the modal', async () => {
        const onClose = vi.fn();
        await render(onClose);
        const el = input();
        await typeInto(el, 'sf');
        expect(host.querySelector('ul')).not.toBeNull();

        await key(el, 'Escape');
        expect(host.querySelector('ul')).toBeNull();
        expect(onClose).not.toHaveBeenCalled();

        await key(el, 'Escape');
        expect(onClose).toHaveBeenCalledTimes(1);
    });

    it('Escape closes the suggestion list when focus is on a suggestion button (r4934156328)', async () => {
        const onClose = vi.fn();
        await render(onClose);
        const el = input();
        await typeInto(el, '{user}');
        const suggestionBtn = host.querySelector('ul li button') as HTMLButtonElement;
        expect(suggestionBtn).not.toBeNull();

        await act(async () => { suggestionBtn.focus(); });
        expect(host.querySelector('ul')).not.toBeNull();

        await key(suggestionBtn, 'Escape');
        expect(host.querySelector('ul')).toBeNull();
        expect(onClose).not.toHaveBeenCalled();

        await key(el, 'Escape');
        expect(onClose).toHaveBeenCalledTimes(1);
    });

    it('clicking the chevron after moving focus away from a typed prefix still opens suggestions (r4934156353)', async () => {
        await render(() => {});
        const el = input();
        await typeInto(el, 'sf');
        expect(host.querySelector('ul')).not.toBeNull();

        const checkbox = host.querySelector('#connect-url-save') as HTMLInputElement;
        await act(async () => { checkbox.focus(); });
        expect(host.querySelector('ul')).toBeNull();

        const toggle = host.querySelector('button[aria-expanded]') as HTMLButtonElement;
        await act(async () => {
            toggle.dispatchEvent(new MouseEvent('mousedown', { bubbles: true, cancelable: true }));
        });
        expect(host.querySelector('ul')).not.toBeNull();
        expect(toggle.getAttribute('aria-expanded')).toBe('true');
    });

    it('supports keyboard activation on a focused suggestion button and pointer click once (8ef46f3d)', async () => {
        await render(() => {});
        const el = input();
        await typeInto(el, 'sf');
        const suggestionBtn = host.querySelector('ul li button') as HTMLButtonElement;
        expect(suggestionBtn).not.toBeNull();

        // Keyboard activation on a focused button triggers click.
        await act(async () => { suggestionBtn.focus(); });
        await act(async () => { suggestionBtn.click(); });
        await flush();
        expect(el.value).toBe('sftp://{user}@{host}/{path}');
        expect(host.querySelector('ul')).toBeNull();
        expect(el.value.slice(el.selectionStart ?? 0, el.selectionEnd ?? 0)).toBe('{user}');

        // Pointer activation (mousedown + click) also applies cleanly without losing focus.
        await typeInto(el, 'ftpe');
        const ftpesBtn = host.querySelector('ul li button') as HTMLButtonElement;
        expect(ftpesBtn).not.toBeNull();
        await act(async () => {
            const md = new MouseEvent('mousedown', { bubbles: true, cancelable: true });
            ftpesBtn.dispatchEvent(md);
            expect(md.defaultPrevented).toBe(true);
            ftpesBtn.click();
        });
        await flush();
        expect(el.value).toBe('ftpes://{user}@{host}/{path}');
        expect(host.querySelector('ul')).toBeNull();
    });

    it('does not close or reset when clicking the backdrop, and keeps the panel draggable without clipping the dropdown', async () => {
        const onClose = vi.fn();
        await render(onClose);
        const el = input();
        await typeInto(el, 'sftp://bob@example.com');

        const backdrop = host.querySelector('[role="dialog"]') as HTMLDivElement;
        await act(async () => { backdrop.click(); });
        expect(onClose).not.toHaveBeenCalled();
        expect(el.value).toBe('sftp://bob@example.com');

        const panel = host.querySelector('[data-draggable-modal-panel]') as HTMLDivElement;
        expect(panel).not.toBeNull();
        expect(panel.className).not.toContain('overflow-hidden');
    });

    it('wires the My Servers toolbar Connect to URL button to ConnectUrlModal', () => {
        const toolbar = readFileSync(resolve(__dirname, './IntroHub/MyServersToolbar.tsx'), 'utf8');
        const panel = readFileSync(resolve(__dirname, './IntroHub/MyServersPanel.tsx'), 'utf8');
        const hub = readFileSync(resolve(__dirname, './IntroHub/IntroHub.tsx'), 'utf8');
        const app = readFileSync(resolve(__dirname, '../App.tsx'), 'utf8');
        expect(toolbar).toContain('onConnectToUrl');
        expect(toolbar).toContain('<Link2 size={15} />');
        expect(toolbar).toContain("t('connectUrl.title')");
        expect(panel).toContain('onConnectToUrl={onConnectToUrl}');
        expect(hub).toContain('onConnectToUrl={onConnectToUrl}');
        expect(app).toContain('onConnectToUrl={() => setShowConnectUrlModal(true)}');
    });
});
