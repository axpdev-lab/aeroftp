// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
// Escape cancels a connection in progress, and never while a lock screen is
// shown: there the key belongs to the unlock form.
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { useEscapeCancelsConnect } from './useEscapeCancelsConnect';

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

function Connect({ connecting, cancel }: { connecting: boolean; cancel: () => void }) {
    useEscapeCancelsConnect(() => connecting, cancel);
    return null;
}

const escape = () => act(async () => {
    document.body.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
});

it('Escape cancels a connection in progress, and only then', async () => {
    const cancel = vi.fn();
    await act(async () => root.render(<Connect connecting={false} cancel={cancel} />));
    await escape();
    expect(cancel).not.toHaveBeenCalled();
    await act(async () => root.render(<Connect connecting cancel={cancel} />));
    await escape();
    expect(cancel).toHaveBeenCalledTimes(1);
});

it('Escape on a lock screen does not cancel the connection behind it', async () => {
    const cancel = vi.fn();
    const lock = document.createElement('div');
    lock.setAttribute('data-focus-lock', 'true');
    document.body.append(lock);
    await act(async () => root.render(<Connect connecting cancel={cancel} />));
    await escape();
    expect(cancel).not.toHaveBeenCalled();
    lock.remove();
    await escape();
    expect(cancel).toHaveBeenCalledTimes(1);
});
