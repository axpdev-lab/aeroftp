// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import React, { act, useState } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { CopyableFormFields } from './CopyableFormFields';

const mocks = vi.hoisted(() => ({ invoke: vi.fn(), t: (key: string) => key }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: mocks.invoke }));
vi.mock('../../i18n', () => ({ useTranslation: () => mocks.t }));

let container: HTMLDivElement;
let root: Root;
beforeEach(() => {
    vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
    mocks.invoke.mockReset().mockResolvedValue(undefined);
    container = document.createElement('div');
    document.body.append(container);
    root = createRoot(container);
});
afterEach(async () => {
    await act(async () => root.unmount());
    container.remove();
    vi.unstubAllGlobals();
});

async function render(type = 'text', value = 'account', enabled = true, disabled = false) {
    await act(async () => root.render(React.createElement(CopyableFormFields, {
        enabled, className: 'relative',
        children: React.createElement('input', { type, value, readOnly: true, disabled }),
    })));
    return container.querySelector('input')!;
}
const copyButton = () => container.querySelector<HTMLButtonElement>('button[aria-label="common.copy"]');
async function hover(input: HTMLInputElement) {
    await act(async () => input.dispatchEvent(new MouseEvent('pointerover', { bubbles: true })));
}

describe('copying QuickConnect fields', () => {
    it('appears on hover and copies the latest whole value through the native clipboard', async () => {
        const input = await render();
        expect(copyButton()).toBeNull();
        await hover(input);
        expect(copyButton()).not.toBeNull();
        await render('text', 'long-access-key-with-no-selection');
        await act(async () => copyButton()!.click());
        expect(mocks.invoke).toHaveBeenCalledWith('copy_to_clipboard', { text: 'long-access-key-with-no-selection' });
        expect(copyButton()!.title).toBe('common.copied');
        expect(copyButton()!.outerHTML).not.toContain('long-access-key');
    });

    it('only offers a password after reveal and copies it as a secret with auto-clear', async () => {
        const input = await render('password', 'secret-fixture');
        await hover(input);
        expect(copyButton()).toBeNull();
        await render('text', 'secret-fixture');
        await hover(input);
        expect(copyButton()).not.toBeNull();
        await act(async () => copyButton()!.click());
        expect(mocks.invoke).toHaveBeenCalledWith('copy_secret_to_clipboard', { text: 'secret-fixture', clearAfterSecs: 30 });
        await render('password', 'secret-fixture');
        expect(copyButton()).toBeNull();
    });

    it('routes copying a sibling password input revealed by an eye button to secret copy', async () => {
        const renderWithEye = (type: string) => act(async () => root.render(React.createElement(CopyableFormFields, {
            enabled: true, className: 'relative',
            children: React.createElement('div', null,
                React.createElement('input', { type, value: 'sibling-secret', readOnly: true }),
                React.createElement('button', { type: 'button', className: 'eye' }, 'eye'),
            ),
        })));
        await renderWithEye('password');
        const eye = container.querySelector('button.eye')!;
        await act(async () => eye.dispatchEvent(new MouseEvent('pointerover', { bubbles: true })));
        await renderWithEye('text');
        await hover(container.querySelector('input')!);
        await act(async () => copyButton()!.click());
        expect(mocks.invoke).toHaveBeenCalledWith('copy_secret_to_clipboard', { text: 'sibling-secret', clearAfterSecs: 30 });
    });

    it('treats explicitly marked data-clipboard-secret text inputs as secrets', async () => {
        await act(async () => root.render(React.createElement(CopyableFormFields, {
            enabled: true, className: 'relative',
            children: React.createElement('input', {
                type: 'text', readOnly: true, value: 'api-key-123', 'data-clipboard-secret': 'true',
            }),
        })));
        await hover(container.querySelector('input')!);
        await act(async () => copyButton()!.click());
        expect(mocks.invoke).toHaveBeenCalledWith('copy_secret_to_clipboard', { text: 'api-key-123', clearAfterSecs: 30 });
    });

    it.each(['password', 'number', 'checkbox', 'file'])('does not offer copying for %s inputs', async type => {
        const input = await render(type, type === 'file' ? '' : '1');
        await hover(input);
        expect(copyButton()).toBeNull();
    });

    it('removes the affordance on empty values or inactive tabs', async () => {
        const input = await render();
        await hover(input);
        await render('text', '');
        expect(copyButton()).toBeNull();
        await render();
        await hover(input);
        await render('text', 'account', false);
        expect(copyButton()).toBeNull();
        expect(mocks.invoke).not.toHaveBeenCalled();
    });

    it('offers the same action to keyboard users and dismisses it on leaving the field', async () => {
        const input = await render();
        await act(async () => input.focus());
        expect(copyButton()).not.toBeNull();
        await act(async () => input.blur());
        expect(copyButton()).toBeNull();
    });

    it('does not show copied feedback when clipboard access fails', async () => {
        mocks.invoke.mockRejectedValue(new Error('Clipboard unavailable'));
        const input = await render();
        await hover(input);
        await act(async () => copyButton()!.click());
        expect(copyButton()!.title).toBe('common.copy');
    });
});

describe('CopyableFormFields secret registration without hover history', () => {
    it('copies both fields of a shared reveal as secrets when neither was hovered before reveal', async () => {
        let setRevealed!: React.Dispatch<React.SetStateAction<boolean>>;
        function SharedRevealHarness() {
            const [revealed, setRev] = useState(false);
            setRevealed = setRev;
            const type = revealed ? 'text' : 'password';
            return React.createElement(CopyableFormFields, {
                enabled: true, className: 'relative',
                children: React.createElement('div', { className: 'grid' },
                    React.createElement('div', { className: 'wrap-a' },
                        React.createElement('input', { type, value: 'first-secret', readOnly: true }),
                    ),
                    React.createElement('div', { className: 'wrap-b' },
                        React.createElement('input', { type, value: 'second-secret', readOnly: true }),
                    ),
                ),
            });
        }
        await act(async () => root.render(React.createElement(SharedRevealHarness)));
        // Shared reveal driven directly by state: zero pointerover, focus, or click events.
        await act(async () => setRevealed(true));

        const inputs = container.querySelectorAll<HTMLInputElement>('input[type="text"]');
        expect(inputs).toHaveLength(2);

        await hover(inputs[0]);
        await act(async () => copyButton()!.click());

        await hover(inputs[1]);
        await act(async () => copyButton()!.click());

        expect(mocks.invoke).toHaveBeenCalledWith('copy_secret_to_clipboard', { text: 'first-secret', clearAfterSecs: 30 });
        expect(mocks.invoke).toHaveBeenCalledWith('copy_secret_to_clipboard', { text: 'second-secret', clearAfterSecs: 30 });
        expect(mocks.invoke).not.toHaveBeenCalledWith('copy_to_clipboard', expect.anything());
    });
});

describe('CopyableFormFields data-clipboard-secret across remount', () => {
    it('keeps revealed type=text overlay secrets classified as secrets after full unmount/remount', async () => {
        // Simulate collapse/reopen remount of a form where reveal state survived
        // (input mounts directly as type="text" with data-clipboard-secret) and
        // CopyableFormFields gets a brand-new WeakSet instance on remount.
        await act(async () => root.render(React.createElement(CopyableFormFields, {
            enabled: true, className: 'relative',
            children: React.createElement('div', null,
                React.createElement('input', {
                    type: 'text', readOnly: true, value: 'overlay-pw-remount', 'data-clipboard-secret': 'true',
                }),
            ),
        })));
        const input = container.querySelector('input')!;
        await hover(input);
        await act(async () => copyButton()!.click());
        expect(mocks.invoke).toHaveBeenCalledWith('copy_secret_to_clipboard', { text: 'overlay-pw-remount', clearAfterSecs: 30 });
    });

    it('survives a fresh root remount with zero prior hover or password-type observation', async () => {
        await act(async () => root.unmount());
        container.remove();
        container = document.createElement('div');
        document.body.append(container);
        root = createRoot(container);
        mocks.invoke.mockClear();

        await act(async () => root.render(React.createElement(CopyableFormFields, {
            enabled: true, className: 'relative',
            children: React.createElement('input', {
                type: 'text', readOnly: true, value: 'salt-after-remount', 'data-clipboard-secret': 'true',
            }),
        })));
        await hover(container.querySelector('input')!);
        await act(async () => copyButton()!.click());
        expect(mocks.invoke).toHaveBeenCalledTimes(1);
        expect(mocks.invoke).toHaveBeenCalledWith('copy_secret_to_clipboard', { text: 'salt-after-remount', clearAfterSecs: 30 });
    });
});
