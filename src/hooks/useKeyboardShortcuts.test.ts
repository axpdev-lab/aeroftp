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

it('keys pressed in a modal, on the dialog itself or on a control, never reach the file-manager shortcuts', async () => {
    // A dialog that takes focus on its own panel is on no control, and the
    // Enter/Space rule only skips buttons: Enter opened the folder selected
    // behind the dialog and Space a preview (Greptile on #1698). Every modal
    // keeps its keys the way a keyboard island does; F-keys and Escape pass.
    const onKey = vi.fn();
    const keys = ['Enter', 'Space', 'Delete', 'Backspace', 'Ctrl+A', 'Ctrl+C', 'Tab', 'F1', 'F2', 'F4', 'F5', 'F6', 'F7', 'Ctrl+L', 'Shift+F'];
    function ModalHarness() {
        useKeyboardShortcuts(Object.fromEntries(keys.map(k => [k, () => onKey(k)])));
        return h('div', {},
            h('div', { id: 'modal', role: 'dialog', 'aria-modal': 'true', tabIndex: -1 },
                h('button', { id: 'modal-button' }, 'OK'),
                h('input', { id: 'modal-input', type: 'text' })),
            h('div', { id: 'outside', tabIndex: 0 }),
            h('input', { id: 'plain-outside', type: 'text' }));
    }
    await act(async () => root.render(h(ModalHarness)));
    const events: KeyboardEventInit[] = [
        { key: 'Enter' }, { key: ' ' }, { key: 'Delete' }, { key: 'Backspace' },
        { key: 'a', ctrlKey: true }, { key: 'c', ctrlKey: true }, { key: 'Tab' },
        { key: 'F2' }, { key: 'F4' }, { key: 'F5' }, { key: 'F6' }, { key: 'F7' },
    ];
    for (const id of ['#modal', '#modal-button']) {
        const el = host.querySelector(id) as HTMLElement;
        el.focus();
        for (const init of events) press(el, init);
    }
    expect(onKey).not.toHaveBeenCalled();
    // F1 (the shortcuts help) still opens from a modal.
    press(host.querySelector('#modal') as HTMLElement, { key: 'F1' });
    expect(onKey).toHaveBeenCalledWith('F1');
    // Ctrl+L still runs from an ordinary field inside a modal.
    const input = host.querySelector('#modal-input') as HTMLInputElement;
    input.focus();
    press(input, { key: 'l', ctrlKey: true });
    expect(onKey).toHaveBeenCalledWith('Ctrl+L');
    // Outside any modal the same keys still reach the shortcuts.
    onKey.mockReset();
    const outside = host.querySelector('#outside') as HTMLElement;
    outside.focus();
    press(outside, { key: 'Enter' });
    press(outside, { key: 'Delete' });
    expect(onKey.mock.calls.map(c => c[0])).toEqual(['Enter', 'Delete']);
    // F2 from a text field outside any modal still renames; Shift+F typed
    // there is a letter, not a function key.
    onKey.mockReset();
    const plain = host.querySelector('#plain-outside') as HTMLInputElement;
    plain.focus();
    press(plain, { key: 'F2' });
    press(plain, { key: 'F', shiftKey: true });
    expect(onKey.mock.calls.map(c => c[0])).toEqual(['F2']);
});

it('runs no shortcut while a lock screen is shown, also from its password field', async () => {
    await mount();
    const lock = document.createElement('div');
    lock.setAttribute('data-focus-lock', 'true');
    const password = document.createElement('input');
    password.type = 'password';
    lock.append(password);
    document.body.append(lock);
    try {
        password.focus();
        press(password, { key: 'l', ctrlKey: true });
        press(document.body, { key: 'l', ctrlKey: true });
        press(document.body, { key: 'k', ctrlKey: true });
        expect(connectUrl).not.toHaveBeenCalled();
        expect(otherCtrl).not.toHaveBeenCalled();
    } finally {
        lock.remove();
    }
    const plain = host.querySelector('#plain') as HTMLInputElement;
    plain.focus();
    press(plain, { key: 'l', ctrlKey: true });
    expect(connectUrl).toHaveBeenCalledTimes(1);
});
