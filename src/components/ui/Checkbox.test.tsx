// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
import { act, createElement } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { Checkbox } from './Checkbox';

let host: HTMLDivElement;
let root: Root;
const onChange = vi.fn();

beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    onChange.mockReset();
    host = document.createElement('div');
    document.body.appendChild(host);
    root = createRoot(host);
});

afterEach(async () => {
    await act(async () => root.unmount());
    host.remove();
});

const render = (props: { label?: string; disabled?: boolean }) =>
    act(async () => root.render(createElement(Checkbox, { checked: false, onChange, ...props })));
const click = (selector: string) => act(async () => {
    host.querySelector(selector)!.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true }));
});

describe('Checkbox', () => {
    // The box itself is what a click on its border or padding hits; the mark is
    // what a click on its centre hits.
    for (const label of [undefined, 'Tools']) {
        for (const target of ['[role="checkbox"]', 'svg', 'path', ...(label ? ['label'] : [])]) {
            it(`toggles once on a click on ${target} ${label ? 'with' : 'without'} a label`, async () => {
                await render({ label });
                await click(target);
                expect(onChange.mock.calls).toEqual([[true]]);
            });
        }
    }

    it('does not toggle while disabled', async () => {
        await render({ label: 'Tools', disabled: true });
        await click('[role="checkbox"]');
        await click('label');
        expect(onChange).not.toHaveBeenCalled();
    });
});
