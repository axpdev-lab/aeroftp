// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
// Escape closes the dialog on top: from its element while it holds focus, from
// the window otherwise, and never a dialog a lock screen covers.
import { act, useRef, type ReactNode } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { useEscapeClose } from './useEscapeClose';

let root: Root;
let host: HTMLDivElement;
beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
});
afterEach(async () => {
    await act(async () => root.unmount());
    document.body.replaceChildren();
});

function Dialog({ id, onEscape, children }: { id: string; onEscape: () => void; children?: ReactNode }) {
    const ref = useRef<HTMLDivElement>(null);
    const onKeyDown = useEscapeClose(ref, onEscape);
    return (
        <div ref={ref} id={id} role="dialog" aria-modal="true" onKeyDown={onKeyDown}>
            <button id={`${id}-button`}>ok</button>
            {children}
        </div>
    );
}

const escape = (target: EventTarget) => act(async () => {
    target.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
});

it('with focus outside every dialog, Escape closes the one opened last', async () => {
    const under = vi.fn();
    const over = vi.fn();
    await act(async () => root.render(<><Dialog id="under" onEscape={under} /><Dialog id="over" onEscape={over} /></>));
    await escape(document.body);
    expect(over).toHaveBeenCalledTimes(1);
    expect(under).not.toHaveBeenCalled();
});

it('with focus in a dialog, Escape closes that dialog and stops there', async () => {
    const under = vi.fn();
    const over = vi.fn();
    const behind = vi.fn();
    const onBehind = (e: KeyboardEvent) => { if (e.key === 'Escape') behind(); };
    window.addEventListener('keydown', onBehind);
    try {
        await act(async () => root.render(
            <Dialog id="under" onEscape={under}><Dialog id="over" onEscape={over} /></Dialog>,
        ));
        const button = document.getElementById('over-button')!;
        button.focus();
        await escape(button);
        expect(over).toHaveBeenCalledTimes(1);
        expect(under).not.toHaveBeenCalled();
        expect(behind).not.toHaveBeenCalled();
    } finally {
        window.removeEventListener('keydown', onBehind);
    }
});

it('a dialog a lock screen covers ignores Escape, one inside the lock still takes it', async () => {
    const covered = vi.fn();
    const inside = vi.fn();
    const lock = document.createElement('div');
    lock.setAttribute('data-focus-lock', 'true');
    document.body.append(lock);
    await act(async () => root.render(<Dialog id="covered" onEscape={covered} />));
    await escape(document.body);
    expect(covered).not.toHaveBeenCalled();
    const lockHost = document.createElement('div');
    lock.append(lockHost);
    const lockRoot = createRoot(lockHost);
    await act(async () => lockRoot.render(<Dialog id="inside" onEscape={inside} />));
    await escape(document.body);
    expect(inside).toHaveBeenCalledTimes(1);
    expect(covered).not.toHaveBeenCalled();
    await act(async () => lockRoot.unmount());
});
