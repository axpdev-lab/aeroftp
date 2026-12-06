// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
import { act, createElement as h } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { useKeyboardShortcuts } from './useKeyboardShortcuts';

let root: Root;
let host: HTMLDivElement;
const connectUrl = vi.fn();
const otherCtrl = vi.fn();

function Harness() {
    useKeyboardShortcuts({ 'Ctrl+L': connectUrl, 'Ctrl+K': otherCtrl });
    return h('div', {},
        h('input', { id: 'plain', type: 'text' }),
        h('div', { id: 'island', 'data-keyboard-island': '' },
            h('input', { id: 'island-input', type: 'text' })),
        h('div', { id: 'terminal', className: 'xterm' },
            h('div', { id: 'terminal-target', tabIndex: 0 })),
    );
}

beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    connectUrl.mockReset();
    otherCtrl.mockReset();
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
});
afterEach(async () => {
    await act(async () => root.unmount());
    host.remove();
});

const mount = async () => { await act(async () => root.render(h(Harness))); };
const press = (el: Element, init: KeyboardEventInit) => {
    const event = new KeyboardEvent('keydown', { bubbles: true, cancelable: true, ...init });
    act(() => { el.dispatchEvent(event); });
    return event;
};

it('runs Ctrl+L from an ordinary text field', async () => {
    await mount();
    const input = host.querySelector('#plain') as HTMLInputElement;
    input.focus();
    const event = press(input, { key: 'l', code: 'KeyL', ctrlKey: true });
    expect(event.defaultPrevented).toBe(true);
    expect(connectUrl).toHaveBeenCalledTimes(1);
});

it('keeps Ctrl+L inside keyboard islands and terminals', async () => {
    await mount();
    const islandInput = host.querySelector('#island-input') as HTMLInputElement;
    islandInput.focus();
    const onIsland = press(islandInput, { key: 'l', code: 'KeyL', ctrlKey: true });
    expect(onIsland.defaultPrevented).toBe(false);
    expect(connectUrl).not.toHaveBeenCalled();
    const terminalTarget = host.querySelector('#terminal-target') as HTMLElement;
    terminalTarget.focus();
    const inTerminal = press(terminalTarget, { key: 'l', code: 'KeyL', ctrlKey: true });
    expect(inTerminal.defaultPrevented).toBe(false);
    expect(connectUrl).not.toHaveBeenCalled();
});

it('still leaves other Ctrl-combos field-local in a plain text field', async () => {
    await mount();
    const input = host.querySelector('#plain') as HTMLInputElement;
    input.focus();
    const event = press(input, { key: 'k', code: 'KeyK', ctrlKey: true });
    expect(event.defaultPrevented).toBe(false);
    expect(otherCtrl).not.toHaveBeenCalled();
});

it('a Delete pressed on a button inside a keyboard island never reaches the global handler', async () => {
    const onDelete = vi.fn();
    function DeleteHarness() {
        useKeyboardShortcuts({ 'Delete': onDelete });
        return h('div', { 'data-keyboard-island': '', role: 'dialog' },
            h('button', { id: 'dialog-button' }, 'Connect'));
    }
    await act(async () => root.render(h(DeleteHarness)));
    const button = host.querySelector('#dialog-button') as HTMLButtonElement;
    button.focus();
    const event = press(button, { key: 'Delete', code: 'Delete' });
    expect(event.defaultPrevented).toBe(false);
    expect(onDelete).not.toHaveBeenCalled();
});
