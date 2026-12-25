// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import React, { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ContextMenu } from './ContextMenu';
import { CryptOverlayBadge } from './CryptOverlayBadge';

vi.mock('../i18n', () => ({ useTranslation: () => (key: string) => key }));

let root: Root;
let host: HTMLDivElement;
beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    host = document.createElement('div'); document.body.append(host); root = createRoot(host);
});
afterEach(async () => { await act(async () => root.unmount()); host.remove(); });
const render = (node: React.ReactNode) => act(async () => root.render(node));
const WHY = 'Transfer in progress';

describe('the badge of the encrypted folder', () => {
    const badge = () => host.querySelector('button')!;
    const press = (type: 'click' | 'contextmenu') => act(async () => { badge().dispatchEvent(new MouseEvent(type, { bubbles: true })); });

    it.each(['active', 'outside'] as const)('does not lock the open folder (%s) while a transfer runs, and locks it after', async (state) => {
        const onToggle = vi.fn();
        const onMenu = vi.fn();
        const show = (lockBlocked?: string) => render(<CryptOverlayBadge kind="aerocrypt" state={state} lockBlocked={lockBlocked} onToggle={onToggle} onMenu={onMenu} />);
        await show(WHY);
        await press('click');
        expect(onToggle).not.toHaveBeenCalled();
        expect(badge().getAttribute('aria-disabled')).toBe('true');
        expect(badge().title).toBe(`AEROCRYPT · ${WHY}`);
        // The menu holds more than the lock, and a browser gives no right click
        // to a button that is `disabled`.
        expect(badge().disabled).toBe(false);
        await press('contextmenu');
        expect(onMenu).toHaveBeenCalledOnce();
        await show();
        await press('click');
        expect(onToggle).toHaveBeenCalledOnce();
        expect(badge().getAttribute('aria-disabled')).toBeNull();
    });

    it('opens its menu in place of the one of the browser', async () => {
        const onMenu = vi.fn();
        await render(<CryptOverlayBadge kind="aerocrypt" state="active" onToggle={vi.fn()} onMenu={onMenu} />);
        const rightClick = new MouseEvent('contextmenu', { bubbles: true, cancelable: true });
        await act(async () => { badge().dispatchEvent(rightClick); });
        expect(onMenu).toHaveBeenCalledOnce();
        expect(rightClick.defaultPrevented).toBe(true);
    });

    it('opens the locked folder while a transfer runs', async () => {
        const onToggle = vi.fn();
        await render(<CryptOverlayBadge kind="rclone-crypt" state="locked" lockBlocked={WHY} onToggle={onToggle} onMenu={vi.fn()} />);
        await press('click');
        expect(onToggle).toHaveBeenCalledOnce();
        expect(badge().title).toBe('RCLONE CRYPT · aerocrypt.unlock');
    });
});

describe('a menu entry that waits for the transfers', () => {
    it('is disabled for as long as one runs, also in a menu that is open', async () => {
        const action = vi.fn();
        const items = [{ label: 'Lock', icon: null, action, offDuringTransfer: true }, { label: 'Other', icon: null, action: vi.fn() }];
        const show = (transferRunning?: string) => render(<ContextMenu x={0} y={0} items={items} transferRunning={transferRunning} onClose={vi.fn()} />);
        const entry = (label = 'Lock') => Array.from(document.body.querySelectorAll('button')).find((button) => button.textContent === label)!;
        await show(WHY);
        expect([entry('Other').disabled, entry('Other').title]).toEqual([false, '']);
        expect([entry().disabled, entry().title]).toEqual([true, WHY]);
        await act(async () => entry().click());
        expect(action).not.toHaveBeenCalled();
        await show();
        expect([entry().disabled, entry().title]).toEqual([false, '']);
        await act(async () => entry().click());
        expect(action).toHaveBeenCalledOnce();
    });
});
