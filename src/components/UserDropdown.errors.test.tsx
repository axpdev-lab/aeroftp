// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
/**
 * What the account menu shows when an account does not open: a sentence of the
 * app's language, never the code the backend answers with.
 */
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import en from '../i18n/locales/en.json';
import { UserDropdown } from './UserDropdown';

const { users, translate, unlockUser } = vi.hoisted(() => ({
    translate: (key: string) => key,
    unlockUser: vi.fn(),
    users: [
        { id: 1, name: 'alice', hasPassphrase: false, sortOrder: 0, createdAt: 0, updatedAt: 0, isActive: true, isAdmin: true, isDefault: true },
        { id: 2, name: 'bob', hasPassphrase: true, sortOrder: 1, createdAt: 0, updatedAt: 0, isActive: false, isAdmin: false, isDefault: false },
        { id: 3, name: 'carol', hasPassphrase: false, sortOrder: 2, createdAt: 0, updatedAt: 0, isActive: false, isAdmin: false, isDefault: false },
    ],
}));
vi.mock('../utils/userPartitions', () => ({
    getUnlockStatus: vi.fn(async () => ({ isUnlocked: true, unlockedUserId: 1, activeUserId: 1 })),
    initUserPartitions: vi.fn(async () => ({})),
    listUsers: vi.fn(async () => users),
    unlockUser,
}));
vi.mock('../utils/serverProfileStore', () => ({ PROFILES_CHANGED_EVENT: 'profiles-changed' }));
vi.mock('./UsersManagePanel', () => ({ UsersManagePanel: () => null }));
vi.mock('../i18n', () => ({ useTranslation: () => translate }));

const OVERTAKEN = 'SELECTION_OVERTAKEN: the accounts were restored or another one was selected meanwhile; try again';

let root: Root;
let host: HTMLDivElement;
const flush = () => act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });
const button = (text: string) => [...host.querySelectorAll<HTMLButtonElement>('button')]
    .find((candidate) => candidate.textContent?.includes(text))!;
const openMenu = async () => {
    await act(async () => root.render(<UserDropdown onLockAccount={vi.fn(async () => true)} lockBusy={false} />));
    await flush();
    await act(async () => host.querySelector<HTMLButtonElement>('button[title="manageUsers.dropdown.users"]')!.click());
};

beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    unlockUser.mockReset();
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
});
afterEach(async () => {
    await act(async () => root.unmount());
    host.remove();
});

it('says in the app language that the accounts changed while one was being opened', async () => {
    unlockUser.mockRejectedValue(OVERTAKEN);
    await openMenu();
    await act(async () => button('carol').click());
    await flush();
    expect(unlockUser).toHaveBeenCalledWith(3, null);
    expect(host.textContent).toContain('lockScreen.lockContextChanged');
    expect(host.textContent).not.toContain('SELECTION_OVERTAKEN');
    expect(en.translations.lockScreen.lockContextChanged).toBeTruthy();
});

it.each([
    [OVERTAKEN, 'lockScreen.lockContextChanged'],
    ['WRONG_PASSPHRASE', 'accountLock.wrongPassphrase'],
    ['LOCKED_OUT:1798200000000', 'accountLock.lockedOut'],
])('translates %s in the password form', async (code, key) => {
    unlockUser.mockRejectedValue(code);
    await openMenu();
    await act(async () => button('bob').click());
    const input = host.querySelector<HTMLInputElement>('input[type="password"]')!;
    await act(async () => {
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, 'secret');
        input.dispatchEvent(new Event('input', { bubbles: true }));
    });
    await act(async () => { host.querySelector('form')!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true })); });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 400)); });
    expect(unlockUser).toHaveBeenCalledWith(2, 'secret');
    expect(host.textContent).toContain(key);
    expect(host.textContent).not.toContain(code);
});

it('shows an error it does not know as it came', async () => {
    unlockUser.mockRejectedValue('Open user partitions DB: disk I/O error');
    await openMenu();
    await act(async () => button('carol').click());
    await flush();
    expect(host.textContent).toContain('Open user partitions DB: disk I/O error');
});
