// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { bindUndoKeys } from './undoShortcut';

const LINUX = 'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15';
const run = vi.fn((_command: string) => true);
let unbind = () => {};

beforeEach(() => {
    run.mockClear();
    // jsdom has no execCommand.
    Object.defineProperty(document, 'execCommand', { value: run, configurable: true });
    unbind = bindUndoKeys(LINUX);
});
afterEach(() => {
    unbind();
    document.body.innerHTML = '';
});

const press = (html: string, init: KeyboardEventInit) => {
    document.body.innerHTML = html;
    const event = new KeyboardEvent('keydown', { ctrlKey: true, bubbles: true, cancelable: true, ...init });
    document.querySelector('[data-at]')!.dispatchEvent(event);
    return event.defaultPrevented;
};
const FIELD = '<input data-at>';

it.each([
    ['undo', { key: 'z', code: 'KeyZ' }],
    ['undo', { key: 'Z', code: 'KeyZ' }],
    ['undo', { key: 'я', code: 'KeyZ' }],
    // A German keyboard has the Z where others have the Y.
    ['undo', { key: 'z', code: 'KeyY' }],
    ['redo', { key: 'Z', code: 'KeyZ', shiftKey: true }],
    ['redo', { key: 'y', code: 'KeyY' }],
])('runs %s in a text field for %o', (command, init) => {
    expect(press(FIELD, init)).toBe(true);
    expect(run.mock.calls).toEqual([[command]]);
});

it('works in a password field and in a text area', () => {
    press('<input type="password" data-at>', { key: 'z' });
    press('<textarea data-at></textarea>', { key: 'z' });
    expect(run).toHaveBeenCalledTimes(2);
});

it.each([
    ['the terminal', '<div class="xterm"><textarea data-at></textarea></div>', { key: 'z' }],
    ['a file list', '<div tabindex="0" data-at></div>', { key: 'z' }],
    ['a checkbox', '<input type="checkbox" data-at>', { key: 'z' }],
    ['a paste', FIELD, { key: 'v' }],
    ['a plain letter', FIELD, { key: 'z', ctrlKey: false }],
    ['AltGr', FIELD, { key: 'z', altKey: true }],
])('leaves %s alone', (_what, html, init) => {
    expect(press(html, init)).toBe(false);
    expect(run).not.toHaveBeenCalled();
});

it('leaves an editor that answered the key itself alone', () => {
    const editor = (e: Event) => e.preventDefault();
    document.body.addEventListener('keydown', editor);
    press(FIELD, { key: 'z' });
    document.body.removeEventListener('keydown', editor);
    expect(run).not.toHaveBeenCalled();
});

it.each(['Windows NT 10.0; Win64; x64', 'Macintosh; Intel Mac OS X 10_15_7'])('is not needed on %s', (system) => {
    unbind();
    unbind = bindUndoKeys(`Mozilla/5.0 (${system})`);
    expect(press(FIELD, { key: 'z' })).toBe(false);
    expect(run).not.toHaveBeenCalled();
});
