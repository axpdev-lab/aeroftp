// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
// A dialog closing under a lock screen, or while another modal holds focus,
// must not pull focus back to its opener behind them (Greptile on #1698).
import { act, useRef } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it } from 'vitest';
import { useTakeFocus } from './useTakeFocus';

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

function Picker() {
    const ref = useRef<HTMLDivElement>(null);
    useTakeFocus(ref);
    return <div ref={ref} tabIndex={-1} role="dialog" aria-modal="true" id="picker"><button>icon</button></div>;
}

const opener = () => {
    const button = document.createElement('button');
    document.body.append(button);
    button.focus();
    return button;
};

it('takes focus on open and gives it back to the opener on close', async () => {
    const button = opener();
    await act(async () => root.render(<Picker />));
    expect(document.activeElement?.id).toBe('picker');
    await act(async () => root.render(<></>));
    expect(document.activeElement).toBe(button);
});

it('closing under a lock screen leaves focus on the lock password', async () => {
    opener();
    await act(async () => root.render(<Picker />));
    const lock = document.createElement('div');
    lock.setAttribute('data-focus-lock', 'true');
    const password = document.createElement('input');
    lock.append(password);
    document.body.append(lock);
    password.focus();
    await act(async () => root.render(<></>));
    expect(document.activeElement).toBe(password);
});

it('closing while another modal holds focus leaves focus there', async () => {
    opener();
    await act(async () => root.render(<Picker />));
    const other = document.createElement('div');
    other.setAttribute('aria-modal', 'true');
    const field = document.createElement('input');
    other.append(field);
    document.body.append(other);
    field.focus();
    await act(async () => root.render(<></>));
    expect(document.activeElement).toBe(field);
});
