// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
/**
 * Keyboard focus on the master-password lock screen: the overlay is a modal
 * over the whole app, so focus moves into it, lands on the password (or TOTP)
 * field, and Tab / Shift+Tab wrap at its ends instead of reaching the
 * controls of the app behind it.
 */
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { LockScreen } from './LockScreen';

const { translate } = vi.hoisted(() => ({
    // One function for every render: a new one each time re-runs every
    // effect that depends on it.
    translate: (key: string) => key,
}));
vi.mock('../i18n', () => ({ useTranslation: () => translate }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn(async () => null) }));
vi.mock('@tauri-apps/api/app', () => ({ getVersion: vi.fn(async () => '0.0.0') }));
vi.mock('@tauri-apps/api/window', () => ({
    getCurrentWindow: () => ({
        minimize: vi.fn(), toggleMaximize: vi.fn(), close: vi.fn(),
        isMaximized: vi.fn(async () => false), onResized: vi.fn(async () => () => undefined),
    }),
}));

let root: Root;
let host: HTMLDivElement;
const flush = () => act(async () => { for (let i = 0; i < 6; i += 1) await Promise.resolve(); });
const tab = (shiftKey = false) => act(async () => {
    (document.activeElement ?? document.body).dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', shiftKey, bubbles: true, cancelable: true }));
});
const screen = () => document.querySelector<HTMLElement>('[data-focus-lock="true"]')!;
const focusables = (scope: Element) => [...scope.querySelectorAll<HTMLElement>('a[href]:not([tabindex="-1"]), button:not([disabled]):not([tabindex="-1"]), input:not([disabled]):not([tabindex="-1"]), select:not([disabled]):not([tabindex="-1"]), textarea:not([disabled]):not([tabindex="-1"]), [tabindex]:not([tabindex="-1"])')];

beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
});
afterEach(async () => {
    await act(async () => root.unmount());
    host.remove();
    document.body.replaceChildren();
});

it('moves focus to the password field and keeps Tab inside the lock', async () => {
    const behind = document.createElement('button');
    document.body.append(behind);
    behind.focus();
    await act(async () => root.render(<LockScreen onUnlock={vi.fn()} />));
    await flush();
    const lock = screen();
    expect(document.activeElement?.id).toBe('lock-password-input');
    // Empty password: the submit button is disabled and the eye button has
    // tabIndex={-1}, so native Tab would skip both and leave the lock; the
    // trap must wrap from the password field itself.
    const items = focusables(lock);
    expect(items[items.length - 1].id).toBe('lock-password-input');
    const password = document.getElementById('lock-password-input')!;
    password.focus();
    await tab();
    expect(document.activeElement).toBe(items[0]);
    await tab(true);
    expect(document.activeElement).toBe(items[items.length - 1]);
    expect(lock.contains(document.activeElement)).toBe(true);
    expect(document.activeElement).not.toBe(behind);
    // A click on the eye button can leave focus on it in a webview; native
    // order places it after the last boundary control, so Tab from it must
    // still wrap to the first control instead of leaving the lock.
    const eye = lock.querySelector<HTMLButtonElement>('button[tabindex="-1"]')!;
    eye.focus();
    await tab();
    expect(document.activeElement).toBe(items[0]);
    expect(lock.contains(document.activeElement)).toBe(true);
    expect(document.activeElement).not.toBe(behind);
});

it('starts on the TOTP field in TOTP-only mode and keeps Tab inside', async () => {
    const behind = document.createElement('button');
    document.body.append(behind);
    behind.focus();
    await act(async () => root.render(<LockScreen onUnlock={vi.fn()} mode="totp" />));
    await flush();
    const lock = screen();
    expect(document.activeElement?.id).toBe('lock-totp-input');
    const items = focusables(lock);
    expect(items[items.length - 1].id).toBe('lock-totp-input');
    const totp = document.getElementById('lock-totp-input')!;
    totp.focus();
    await tab();
    expect(document.activeElement).toBe(items[0]);
    await tab(true);
    expect(document.activeElement).toBe(items[items.length - 1]);
    expect(lock.contains(document.activeElement)).toBe(true);
    expect(document.activeElement).not.toBe(behind);
});
