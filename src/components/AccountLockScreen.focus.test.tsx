// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
/**
 * Keyboard focus on the account lock screen (CodeRabbit on #1698): the
 * picker is a modal over the whole app, so focus moves into it, Tab stays in
 * it, and the account manager opened from it owns Tab while it is open.
 */
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { AccountLockScreen } from './AccountLockScreen';

const { users, translate } = vi.hoisted(() => ({
    // One function for every render: a new one each time re-runs every
    // effect that depends on it.
    translate: (key: string) => key,
    users: [
        { id: 1, name: 'alice', hasPassphrase: false, sortOrder: 0, createdAt: 0, updatedAt: 0, isActive: true, isAdmin: true, isDefault: true },
        { id: 2, name: 'bob', hasPassphrase: true, sortOrder: 1, createdAt: 0, updatedAt: 0, isActive: false, isAdmin: false, isDefault: false },
    ],
}));
vi.mock('../utils/userPartitions', () => ({
    addUser: vi.fn(), adminResetUserPassphrase: vi.fn(async () => ({})), changeUserPassphrase: vi.fn(), copyUser: vi.fn(), deleteUser: vi.fn(),
    defaultUserIdFromList: vi.fn(() => 1),
    // Shown to switch accounts while alice (an admin) is unlocked: the manager
    // then offers the avatar editor and the password reset.
    getUnlockStatus: vi.fn(async () => ({ isUnlocked: true, unlockedUserId: 1, activeUserId: 1 })),
    getUserStorageStats: vi.fn(async () => []),
    initUserPartitions: vi.fn(async () => ({})),
    legacyDefaultToMigrate: vi.fn(() => false),
    listUsers: vi.fn(async () => users),
    readDefaultAccountId: vi.fn(() => null),
    readUsersListCache: vi.fn(() => null),
    renameUser: vi.fn(), reorderUsers: vi.fn(), setDefaultUser: vi.fn(), setUserAdmin: vi.fn(),
    setUserAvatar: vi.fn(), unlockUser: vi.fn(),
    writeDefaultAccountId: vi.fn(), writeUsersListCache: vi.fn(),
}));
vi.mock('../utils/serverProfileStore', () => ({ PROFILES_CHANGED_EVENT: 'profiles-changed' }));
vi.mock('../i18n', () => ({ useTranslation: () => translate }));
vi.mock('../hooks/useDraggableModal', () => ({
    useDraggableModal: () => ({ panelProps: {}, dragHandleProps: {} }),
}));
vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn(async () => null) }));
vi.mock('@tauri-apps/api/app', () => ({ getVersion: vi.fn(async () => '0.0.0') }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => undefined) }));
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

it('takes focus from the app behind it, on the first account, and keeps Tab inside', async () => {
    const behind = document.createElement('button');
    document.body.append(behind);
    behind.focus();
    await act(async () => root.render(<AccountLockScreen onContinue={vi.fn()} />));
    await flush();
    const lock = screen();
    expect(document.activeElement?.getAttribute('aria-label')).toBe('alice');
    const items = focusables(lock);
    items[items.length - 1].focus();
    await tab();
    expect(document.activeElement).toBe(items[0]);
    await tab(true);
    expect(document.activeElement).toBe(items[items.length - 1]);
    expect(lock.contains(document.activeElement)).toBe(true);
});

it('gives Tab to the account manager while it is open, and focus back when it closes', async () => {
    await act(async () => root.render(<AccountLockScreen onContinue={vi.fn()} />));
    await flush();
    const open = [...screen().querySelectorAll<HTMLButtonElement>('button')]
        .find(b => b.getAttribute('aria-label') === 'accountLock.newUser')!;
    open.focus();
    await act(async () => open.click());
    await flush();
    const manager = document.querySelector<HTMLElement>('[aria-labelledby="users-manage-title"]')!;
    expect(manager.getAttribute('aria-modal')).toBe('true');
    expect(document.activeElement).toBe(manager);
    const items = focusables(manager);
    await tab();
    expect(document.activeElement).toBe(items[0]);
    items[items.length - 1].focus();
    await tab();
    expect(document.activeElement).toBe(items[0]);
    await tab(true);
    expect(document.activeElement).toBe(items[items.length - 1]);
    const close = [...manager.querySelectorAll<HTMLButtonElement>('button')]
        .find(b => b.getAttribute('aria-label') === 'manageUsers.close')!;
    await act(async () => close.click());
    await flush();
    expect(document.activeElement).toBe(open);
});

it('gives Tab to each dialog the account manager opens over itself: avatar editor, icon picker, reset', async () => {
    await act(async () => root.render(<AccountLockScreen onContinue={vi.fn()} />));
    await flush();
    const open = [...screen().querySelectorAll<HTMLButtonElement>('button')]
        .find(b => b.getAttribute('aria-label') === 'accountLock.newUser')!;
    await act(async () => open.click());
    await flush();
    const manager = document.querySelector<HTMLElement>('[aria-labelledby="users-manage-title"]')!;
    const expectTabStaysIn = async (dialog: HTMLElement, name: string) => {
        expect(dialog.getAttribute('aria-modal'), name).toBe('true');
        expect(document.activeElement, name).toBe(dialog);
        const items = focusables(dialog);
        expect(items.length, name).toBeGreaterThan(0);
        await tab();
        expect(document.activeElement, name).toBe(items[0]);
        items[items.length - 1].focus();
        await tab();
        expect(document.activeElement, name).toBe(items[0]);
        await tab(true);
        expect(document.activeElement, name).toBe(items[items.length - 1]);
    };

    const avatarTrigger = [...manager.querySelectorAll<HTMLButtonElement>('button')]
        .find(b => b.getAttribute('aria-label') === 'manageUsers.editAvatar')!;
    avatarTrigger.focus();
    await act(async () => avatarTrigger.click());
    await flush();
    const avatar = document.querySelector<HTMLElement>('[aria-labelledby="users-avatar-editor-title"]')!;
    await expectTabStaysIn(avatar, 'avatar editor');
    // Focus left on a control the editor covers (a click on the manager
    // behind it) still Tabs into the editor, the topmost dialog.
    avatarTrigger.focus();
    await tab();
    expect(document.activeElement).toBe(focusables(avatar)[0]);

    const pickerTrigger = [...avatar.querySelectorAll<HTMLButtonElement>('button')]
        .find(b => b.textContent?.includes('manageUsers.iconLibrary'))!;
    pickerTrigger.focus();
    await act(async () => pickerTrigger.click());
    await flush();
    const picker = document.querySelector<HTMLElement>('[aria-label="iconPicker.title"]')!;
    await expectTabStaysIn(picker, 'icon picker');
    await act(async () => { picker.dispatchEvent(new MouseEvent('click', { bubbles: true })); });
    await flush();
    expect(document.activeElement).toBe(pickerTrigger);
    const closeAvatar = [...avatar.querySelectorAll<HTMLButtonElement>('button')]
        .find(b => b.getAttribute('aria-label') === 'manageUsers.close')!;
    await act(async () => closeAvatar.click());
    await flush();
    expect(document.activeElement).toBe(avatarTrigger);

    const resetTrigger = [...manager.querySelectorAll<HTMLButtonElement>('button')]
        .find(b => b.getAttribute('title') === 'manageUsers.resetPassword')!;
    await act(async () => resetTrigger.click());
    await flush();
    const reset = document.querySelector<HTMLElement>('[aria-labelledby="destructive-reset-title"]')!;
    await expectTabStaysIn(reset, 'reset dialog');
});

it('Escape on the password form goes back to the account list and never reaches the app behind', async () => {
    const behind = vi.fn();
    const onBehind = (e: KeyboardEvent) => { if (e.key === 'Escape') behind(); };
    window.addEventListener('keydown', onBehind);
    try {
        await act(async () => root.render(<AccountLockScreen onContinue={vi.fn()} />));
        await flush();
        const bob = screen().querySelector<HTMLElement>('[aria-label="bob"]')!;
        await act(async () => bob.click());
        await flush();
        const password = screen().querySelector<HTMLInputElement>('input[type="password"]');
        expect(password).not.toBeNull();
        password!.focus();
        await act(async () => {
            password!.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
        });
        await flush();
        expect(screen().querySelector('input[type="password"]')).toBeNull();
        expect(behind).not.toHaveBeenCalled();
    } finally {
        window.removeEventListener('keydown', onBehind);
    }
});

const openManagerAndReset = async () => {
    await act(async () => root.render(<AccountLockScreen onContinue={vi.fn()} />));
    await flush();
    const open = [...screen().querySelectorAll<HTMLButtonElement>('button')]
        .find(b => b.getAttribute('aria-label') === 'accountLock.newUser')!;
    await act(async () => open.click());
    await flush();
    const manager = document.querySelector<HTMLElement>('[aria-labelledby="users-manage-title"]')!;
    const resetTrigger = [...manager.querySelectorAll<HTMLButtonElement>('button')]
        .find(b => b.getAttribute('title') === 'manageUsers.resetPassword')!;
    await act(async () => resetTrigger.click());
    await flush();
    return document.querySelector<HTMLElement>('[aria-labelledby="destructive-reset-title"]')!;
};

const escapeKey = () => act(async () => {
    (document.activeElement ?? document.body).dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
});

it('Escape on the reset dialog closes the dialog, not the account manager', async () => {
    const reset = await openManagerAndReset();
    expect(reset).not.toBeNull();
    await escapeKey();
    await flush();
    expect(document.querySelector('[aria-labelledby="destructive-reset-title"]')).toBeNull();
    expect(document.querySelector('[aria-labelledby="users-manage-title"]')).not.toBeNull();
});

it('Escape closes neither the reset dialog nor the manager while a reset is submitting', async () => {
    const { adminResetUserPassphrase } = await import('../utils/userPartitions');
    vi.mocked(adminResetUserPassphrase).mockImplementation(() => new Promise(() => {}));
    const reset = await openManagerAndReset();
    const inputs = [...reset.querySelectorAll('input')] as HTMLInputElement[];
    const setValue = async (el: HTMLInputElement, value: string) => {
        await act(async () => {
            Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value')!.set!.call(el, value);
            el.dispatchEvent(new Event('input', { bubbles: true }));
        });
    };
    await setValue(inputs[0], 'RESET');
    await setValue(inputs[1], 'new-passphrase');
    await setValue(inputs[2], 'new-passphrase');
    await act(async () => {
        reset.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));
    });
    await flush();
    await escapeKey();
    await flush();
    expect(document.querySelector('[aria-labelledby="destructive-reset-title"]')).not.toBeNull();
    expect(document.querySelector('[aria-labelledby="users-manage-title"]')).not.toBeNull();
});
