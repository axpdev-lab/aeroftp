// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
// While a lock screen is shown, the AeroShare modals under it take neither
// Escape nor Tab nor focus, wherever focus happens to be; and every AeroShare
// modal answers Escape through the shared stack, one modal per key (Giove
// review of #1698, reproductions F1 to F5 and A6).
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn(async () => []) }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock('../../i18n', () => ({ useTranslation: () => (key: string) => key }));

import { ConfirmOverlay } from '../common/ConfirmOverlay';
import { IncomingOfferModal, InboxModal, KnockPrompt, SendFileDialog, type InboxItem } from './AeroShareHub';
import { useKeyboardShortcuts } from '../../hooks/useKeyboardShortcuts';

let host: HTMLDivElement;
let root: Root;
let opener: HTMLButtonElement;

beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    opener = document.createElement('button');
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
    document.querySelectorAll('[data-test-lock]').forEach(e => e.remove());
});

const items: InboxItem[] = [{ name: 'a.txt', senderAfid: 'afid-1', senderAlias: 'peer', path: '/x/a.txt', atMs: 1 }];
const prompt = { offer: { transfer_id: 't1', sender_afid: 'afid-2', name: 'b.bin', size: 5, at_ms: 2 } };
const key = (k: string, shiftKey = false) => act(async () => {
    (document.activeElement ?? document.body).dispatchEvent(new KeyboardEvent('keydown', { key: k, shiftKey, bubbles: true, cancelable: true }));
});
/** The lock screen as LockScreen and AccountLockScreen render it. */
const showLock = () => {
    const lock = document.createElement('div');
    lock.setAttribute('role', 'dialog');
    lock.setAttribute('aria-modal', 'true');
    lock.setAttribute('data-focus-lock', 'true');
    lock.setAttribute('data-test-lock', '');
    const password = document.createElement('input');
    lock.append(password);
    document.body.append(lock);
    password.focus();
    return { lock, password };
};

it('Escape on the unlock form leaves the Inbox open and focus on the password', async () => {
    // Open the Inbox from the keyboard, lock, press Escape on the password
    // input: the covered Inbox must not close and hand focus back to its
    // opener behind the lock screen (CodeRabbit on #1698). Then the Inbox
    // unmounting under the lock must not move focus either.
    const opener = document.createElement('button');
    document.body.append(opener);
    opener.focus();
    const closeInbox = vi.fn();
    await act(async () => root.render(<InboxModal items={items} receiving={false} onClose={closeInbox} />));
    const { password } = showLock();
    password.focus();
    await key('Escape');
    expect(closeInbox).not.toHaveBeenCalled();
    expect(document.activeElement).toBe(password);
    await act(async () => root.render(<></>));
    expect(document.activeElement).toBe(password);
    opener.remove();
});

it('a click on the lock backdrop (focus on body) does not let Escape or Tab reach the Inbox', async () => {
    const closeInbox = vi.fn();
    await act(async () => root.render(<InboxModal items={items} receiving={false} onClose={closeInbox} />));
    const { password } = showLock();
    password.blur();
    expect(document.activeElement).toBe(document.body);
    await key('Escape');
    expect(closeInbox).not.toHaveBeenCalled();
    await key('Tab');
    const inbox = document.querySelector('[aria-labelledby="aeroshare-inbox-title"]')!;
    expect(inbox.contains(document.activeElement)).toBe(false);
});

it('both lock screens carry the marker and are announced as modal dialogs', () => {
    for (const file of ['../LockScreen.tsx', '../AccountLockScreen.tsx']) {
        const source = readFileSync(resolve(__dirname, file), 'utf8');
        expect(source, file).toMatch(/role="dialog"\s+aria-modal="true"\s+aria-label=\{t\('[^']+'\)\}\s+data-focus-lock="true"/);
    }
});

it('the knock prompt answers Escape alone over the Inbox, and not under the lock', async () => {
    const closeInbox = vi.fn();
    const closeKnock = vi.fn();
    await act(async () => root.render(<InboxModal items={items} receiving={false} onClose={closeInbox} />));
    await act(async () => root.render(<>
        <InboxModal items={items} receiving={false} onClose={closeInbox} />
        <KnockPrompt senderLabel="p" code="hello" replies={[]} onReply={vi.fn()} onMute={vi.fn()} onClose={closeKnock} />
    </>));
    await key('Escape');
    expect(closeKnock).toHaveBeenCalledTimes(1);
    expect(closeInbox).not.toHaveBeenCalled();

    closeKnock.mockClear();
    showLock();
    await key('Escape');
    expect(closeKnock).not.toHaveBeenCalled();
    expect(closeInbox).not.toHaveBeenCalled();
});

it('an offer over the Send dialog takes Escape alone', async () => {
    const closeSend = vi.fn();
    const decline = vi.fn();
    await act(async () => root.render(<SendFileDialog filePath="/x/f.bin" onSent={vi.fn()} onError={vi.fn()} onClose={closeSend} />));
    await act(async () => root.render(<>
        <SendFileDialog filePath="/x/f.bin" onSent={vi.fn()} onError={vi.fn()} onClose={closeSend} />
        <IncomingOfferModal prompt={prompt} onAccept={vi.fn()} onDecline={decline} />
    </>));
    await key('Escape');
    expect(decline).toHaveBeenCalledTimes(1);
    expect(closeSend).not.toHaveBeenCalled();
});

it('an offer mounted under the lock takes focus once the lock is gone', async () => {
    const { lock, password } = showLock();
    await act(async () => root.render(<IncomingOfferModal prompt={prompt} onAccept={vi.fn()} onDecline={vi.fn()} />));
    expect(document.activeElement).toBe(password);
    await act(async () => { lock.remove(); await Promise.resolve(); });
    const offer = document.querySelector('[role="dialog"][aria-modal="true"]');
    expect(document.activeElement).toBe(offer);
});

it('an offer over an open confirm takes Escape and keeps Tab', async () => {
    const cancelConfirm = vi.fn();
    const decline = vi.fn();
    const confirm = <ConfirmOverlay message="sure?" onConfirm={vi.fn()} onCancel={cancelConfirm} zClass="z-50" />;
    await act(async () => root.render(confirm));
    await act(async () => root.render(<>
        {confirm}
        <IncomingOfferModal prompt={prompt} onAccept={vi.fn()} onDecline={decline} />
    </>));
    const offer = [...document.querySelectorAll<HTMLElement>('[role="dialog"][aria-modal="true"]')]
        .find(d => d.textContent?.includes('aeroShare.receive.offerTitle'))!;
    expect(offer.contains(document.activeElement)).toBe(true);
    await key('Tab');
    expect(offer.contains(document.activeElement)).toBe(true);
    await key('Escape');
    expect(decline).toHaveBeenCalledTimes(1);
    expect(cancelConfirm).not.toHaveBeenCalled();
});

it('a knock arriving over the Inbox is drawn above it, takes focus and answers Escape alone', async () => {
    // Before, the knock rendered inside the isolated app root, under the
    // portaled Inbox, while it held the top of the Escape stack (Greptile on
    // #1698): Escape dismissed the hidden knock instead of the visible Inbox.
    const closeInbox = vi.fn();
    const closeKnock = vi.fn();
    await act(async () => root.render(<InboxModal items={items} receiving={false} onClose={closeInbox} />));
    await act(async () => root.render(<>
        <InboxModal items={items} receiving={false} onClose={closeInbox} />
        <KnockPrompt senderLabel="p" code="hello" replies={[]} onReply={vi.fn()} onMute={vi.fn()} onClose={closeKnock} />
    </>));
    const dialogs = [...document.querySelectorAll<HTMLElement>('[role="dialog"][aria-modal="true"]')];
    const knock = dialogs.find(d => d.textContent?.includes('aeroShare.knock.dismiss'))!;
    const inbox = dialogs.find(d => d.getAttribute('aria-labelledby') === 'aeroshare-inbox-title')!;
    const knockOverlay = knock.parentElement!;
    // On <body>, after the Inbox overlay at the same tier: drawn above it.
    expect(knockOverlay.parentElement).toBe(document.body);
    expect(knockOverlay.className).toContain('z-[10000]');
    expect(inbox.parentElement!.compareDocumentPosition(knockOverlay) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(knock.contains(document.activeElement)).toBe(true);
    await key('Tab');
    expect(knock.contains(document.activeElement)).toBe(true);
    await key('Escape');
    expect(closeKnock).toHaveBeenCalledTimes(1);
    expect(closeInbox).not.toHaveBeenCalled();
});

it('an offer or a knock arriving unasked takes focus on the prompt, not on an action button', async () => {
    // Both arrive while the user may be typing. Focus used to land on their
    // first button (Decline; for a knock, Mute, which drops every later knock
    // from that sender), so an Enter or Space already under the finger acted
    // on a prompt nobody had read. Focus now goes to the named dialog itself,
    // and Tab / Shift+Tab reach its first / last button.
    const typing = document.createElement('input');
    document.body.append(typing);
    const prompts: Array<[string, () => JSX.Element]> = [
        ['offer', () => <IncomingOfferModal prompt={prompt} onAccept={vi.fn()} onDecline={vi.fn()} />],
        ['knock', () => <KnockPrompt senderLabel="p" code="hello" replies={[]} onReply={vi.fn()} onMute={vi.fn()} onClose={vi.fn()} />],
    ];
    for (const [name, render] of prompts) {
        typing.focus();
        await act(async () => root.render(render()));
        const dialog = document.querySelector<HTMLElement>('[role="dialog"][aria-modal="true"]')!;
        expect(document.activeElement, name).toBe(dialog);
        const title = document.getElementById(dialog.getAttribute('aria-labelledby') ?? '');
        expect(title?.tagName, name).toBe('H2');
        const buttons = [...dialog.querySelectorAll<HTMLElement>('button')];
        await key('Tab');
        expect(document.activeElement, name).toBe(buttons[0]);
        dialog.focus();
        await key('Tab', true);
        expect(document.activeElement, name).toBe(buttons[buttons.length - 1]);
        await act(async () => root.render(<></>));
    }
    typing.remove();
});

it('Enter and Space on an unasked prompt do not reach the file-manager shortcuts behind it', async () => {
    // Focus on the prompt panel is on no control, and the window shortcuts
    // skip only focused buttons: Enter opened the folder selected behind the
    // prompt and Space a preview (Greptile on #1698).
    const enter = vi.fn();
    const space = vi.fn();
    const FileManager = () => {
        useKeyboardShortcuts({ Enter: enter, Space: space });
        return null;
    };
    const prompts: Array<[string, () => JSX.Element]> = [
        ['offer', () => <IncomingOfferModal prompt={prompt} onAccept={vi.fn()} onDecline={vi.fn()} />],
        ['knock', () => <KnockPrompt senderLabel="p" code="hello" replies={[]} onReply={vi.fn()} onMute={vi.fn()} onClose={vi.fn()} />],
    ];
    for (const [name, render] of prompts) {
        await act(async () => root.render(<><FileManager />{render()}</>));
        const dialog = document.querySelector<HTMLElement>('[role="dialog"][aria-modal="true"]')!;
        expect(document.activeElement, name).toBe(dialog);
        await key('Enter');
        await key(' ');
        expect(enter, name).not.toHaveBeenCalled();
        expect(space, name).not.toHaveBeenCalled();
        await act(async () => root.render(<></>));
    }
    // The same keys still reach the shortcuts with no prompt open.
    await act(async () => root.render(<FileManager />));
    (document.activeElement as HTMLElement | null)?.blur();
    await key('Enter');
    expect(enter).toHaveBeenCalledTimes(1);
});
