// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
// The Inbox opens over the AeroShare dialog. A keyboard user must land in it,
// stay in it while it is open, and get back to the button that opened it, and
// a screen reader must announce it by its title (CodeRabbit on #1698).
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock('../../i18n', () => ({ useTranslation: () => (key: string) => key }));

import { InboxModal, type InboxItem } from './AeroShareHub';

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
const dialog = () => host.querySelector<HTMLElement>('[role="dialog"]')!;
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

it('closes on Escape', async () => {
    const onClose = vi.fn();
    await act(async () => root.render(<InboxModal items={items} receiving={false} onClose={onClose} />));
    await act(async () => {
        document.body.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
    });
    expect(onClose).toHaveBeenCalledTimes(1);
});
