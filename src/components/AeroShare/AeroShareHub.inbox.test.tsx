// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
// The Inbox opens over the AeroShare dialog. A keyboard user must land in it,
// stay in it while it is open, and get back to the button that opened it, and
// a screen reader must announce it by its title (CodeRabbit on #1698).
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock('../../i18n', () => ({ useTranslation: () => (key: string) => key }));

import { IncomingOfferModal, InboxModal, type InboxItem } from './AeroShareHub';

let host: HTMLDivElement;
let root: Root;
let opener: HTMLButtonElement;

beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    opener = document.createElement('button');
    opener.textContent = 'open inbox';
    document.body.append(opener);
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
    opener.focus();
});

afterEach(async () => {
    await act(async () => root.unmount());
    host.remove();
    opener.remove();
});

const items: InboxItem[] = [
    { name: 'a.txt', senderAfid: 'afid-1', senderAlias: 'peer', path: '/home/u/AeroShare Inbox/a.txt', atMs: 1 },
];
const dialog = () => document.querySelector<HTMLElement>('[role="dialog"][aria-labelledby]')!;
const tab = (shiftKey = false) => act(async () => {
    document.activeElement!.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', shiftKey, bubbles: true, cancelable: true }));
});

it('is named by its title', async () => {
    await act(async () => root.render(<InboxModal items={items} receiving={false} onClose={vi.fn()} />));
    const labelId = dialog().getAttribute('aria-labelledby');
    expect(labelId).toBeTruthy();
    expect(document.getElementById(labelId!)?.textContent).toBe('aeroShare.inbox.title');
});

it('takes focus on open, keeps Tab inside, and gives focus back on close', async () => {
    await act(async () => root.render(<InboxModal items={items} receiving={false} onClose={vi.fn()} />));
    expect(dialog().contains(document.activeElement)).toBe(true);

    const controls = [...dialog().querySelectorAll<HTMLElement>('button')];
    expect(controls.length).toBeGreaterThan(1);
    controls[controls.length - 1].focus();
    await tab();
    expect(document.activeElement).toBe(controls[0]);
    await tab(true);
    expect(document.activeElement).toBe(controls[controls.length - 1]);

    await act(async () => root.render(<></>));
    expect(document.activeElement).toBe(opener);
});

it('renders on <body>, one tier above the AeroShare dialog it opens over', async () => {
    // The dialog is portaled to <body>; inside the isolated app root no
    // z-index could lift the Inbox above it (CodeRabbit on #1698).
    await act(async () => root.render(<InboxModal items={items} receiving={false} onClose={vi.fn()} />));
    const overlay = dialog().parentElement!;
    expect(overlay.parentElement).toBe(document.body);
    expect(host.contains(overlay)).toBe(false);
    expect(overlay.className).toContain('z-[10000]');
});

it('lets the lock screen keep Tab while it holds focus', async () => {
    // Locking leaves the Inbox mounted under the lock screen: Tab on the lock
    // screen must stay there, not jump into the covered Inbox.
    await act(async () => root.render(<InboxModal items={items} receiving={false} onClose={vi.fn()} />));
    const lock = document.createElement('div');
    lock.setAttribute('role', 'dialog');
    lock.setAttribute('aria-modal', 'true');
    lock.setAttribute('data-focus-lock', 'true');
    const password = document.createElement('input');
    lock.append(password, document.createElement('button'));
    document.body.append(lock);
    try {
        password.focus();
        const event = new KeyboardEvent('keydown', { key: 'Tab', bubbles: true, cancelable: true });
        await act(async () => { password.dispatchEvent(event); });
        expect(event.defaultPrevented).toBe(false);
        expect(document.activeElement).toBe(password);
    } finally {
        lock.remove();
    }
});

it('closes on Escape', async () => {
    const onClose = vi.fn();
    await act(async () => root.render(<InboxModal items={items} receiving={false} onClose={onClose} />));
    await act(async () => {
        document.body.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
    });
    expect(onClose).toHaveBeenCalledTimes(1);
});

const escape = () => act(async () => {
    (document.activeElement ?? document.body).dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
});

it('an offer that arrives over the Inbox is drawn above it and is the only one Escape answers', async () => {
    // Before, the offer listened on the window on its own: one Escape closed
    // the Inbox and declined an offer the Inbox covered (CodeRabbit on #1698).
    const closeInbox = vi.fn();
    const decline = vi.fn();
    await act(async () => root.render(<InboxModal items={items} receiving={false} onClose={closeInbox} />));
    const prompt = { offer: { transfer_id: 't1', sender_afid: 'afid-2', name: 'b.bin', size: 5, at_ms: 2 } };
    await act(async () => root.render(
        <>
            <InboxModal items={items} receiving={false} onClose={closeInbox} />
            <IncomingOfferModal prompt={prompt} onAccept={vi.fn()} onDecline={decline} />
        </>,
    ));
    const overlays = [...document.body.children].filter(el => el.querySelector('[aria-modal="true"]'));
    expect(overlays).toHaveLength(2);
    expect(overlays[1].textContent).toContain('aeroShare.receive.offerTitle');
    expect(overlays[1].className).toContain('z-[10000]');

    await escape();
    expect(decline).toHaveBeenCalledTimes(1);
    expect(closeInbox).not.toHaveBeenCalled();
});

it('leaves focus on the lock screen when the Inbox closes underneath it', async () => {
    // Escape on the lock screen can still close the covered Inbox; giving
    // focus back to the Inbox opener would pull it off the unlock form.
    await act(async () => root.render(<InboxModal items={items} receiving={false} onClose={vi.fn()} />));
    const lock = document.createElement('div');
    lock.setAttribute('role', 'dialog');
    lock.setAttribute('aria-modal', 'true');
    lock.setAttribute('data-focus-lock', 'true');
    const password = document.createElement('input');
    lock.append(password);
    document.body.append(lock);
    try {
        password.focus();
        await act(async () => root.render(<></>));
        expect(document.activeElement).toBe(password);
    } finally {
        lock.remove();
    }
});

const offerPrompt = { offer: { transfer_id: 't1', sender_afid: 'afid-2', name: 'b.bin', size: 5, at_ms: 2 } };
const offerDialog = () => [...document.querySelectorAll<HTMLElement>('[role="dialog"][aria-modal="true"]')]
    .find(d => d.textContent?.includes('aeroShare.receive.offerTitle'))!;

it('an offer over the Inbox takes focus and keeps Tab on its own buttons', async () => {
    // Before, focus stayed in the covered Inbox and Tab wrapped there, so a
    // keyboard user could not reach Accept or Decline (Greptile on #1698).
    await act(async () => root.render(<InboxModal items={items} receiving={false} onClose={vi.fn()} />));
    await act(async () => root.render(
        <>
            <InboxModal items={items} receiving={false} onClose={vi.fn()} />
            <IncomingOfferModal prompt={offerPrompt} onAccept={vi.fn()} onDecline={vi.fn()} />
        </>,
    ));
    const offer = offerDialog();
    expect(offer.contains(document.activeElement)).toBe(true);
    const buttons = [...offer.querySelectorAll<HTMLElement>('button')];
    expect(buttons.length).toBe(2);
    buttons[1].focus();
    await tab();
    expect(document.activeElement).toBe(buttons[0]);
    await tab(true);
    expect(document.activeElement).toBe(buttons[1]);
});

it('an offer arriving under the lock screen takes neither focus nor Escape', async () => {
    const closeInbox = vi.fn();
    const decline = vi.fn();
    await act(async () => root.render(<InboxModal items={items} receiving={false} onClose={closeInbox} />));
    const lock = document.createElement('div');
    lock.setAttribute('role', 'dialog');
    lock.setAttribute('aria-modal', 'true');
    lock.setAttribute('data-focus-lock', 'true');
    const password = document.createElement('input');
    lock.append(password);
    document.body.append(lock);
    try {
        password.focus();
        await act(async () => root.render(
            <>
                <InboxModal items={items} receiving={false} onClose={closeInbox} />
                <IncomingOfferModal prompt={offerPrompt} onAccept={vi.fn()} onDecline={decline} />
            </>,
        ));
        expect(document.activeElement).toBe(password);
        await escape();
        expect(decline).not.toHaveBeenCalled();
        expect(closeInbox).not.toHaveBeenCalled();
        expect(document.activeElement).toBe(password);
    } finally {
        lock.remove();
    }
});

it('the real lock screen carries the focus-lock marker the modals below honour', () => {
    const lockScreen = readFileSync(resolve(__dirname, '../LockScreen.tsx'), 'utf8');
    expect(lockScreen).toMatch(/aria-modal="true"[^>]*data-focus-lock="true"/);
});
