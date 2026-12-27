// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { GlobalTooltip } from './GlobalTooltip';

describe('GlobalTooltip', () => {
    let root: Root;
    let row: HTMLElement;
    let icon: HTMLElement;
    let glyph: HTMLElement;
    const tip = () => document.querySelector<HTMLElement>('.aero-tooltip.visible')?.textContent ?? null;
    /** The pointer goes from one element to another, as the browser tells it. */
    const move = (from: Element | null, to: Element | null) => {
        from?.dispatchEvent(new MouseEvent('mouseout', { bubbles: true, relatedTarget: to }));
        to?.dispatchEvent(new MouseEvent('mouseover', { bubbles: true, relatedTarget: from }));
    };

    beforeEach(async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        vi.useFakeTimers();
        document.body.innerHTML = '<div id="app"></div><div id="row" title="Row"><span id="icon" title="Icon"><b id="glyph"></b></span></div>';
        [row, icon, glyph] = ['row', 'icon', 'glyph'].map(id => document.getElementById(id)!);
        root = createRoot(document.getElementById('app')!);
        await act(async () => root.render(<GlobalTooltip />));
    });
    afterEach(async () => {
        await act(async () => root.unmount());
        vi.useRealTimers();
        document.body.innerHTML = '';
    });

    it('leaves no native tooltip of the element around the one it describes', () => {
        move(null, row);
        move(row, icon);
        vi.advanceTimersByTime(500);
        expect(tip()).toBe('Icon');
        // The browser shows the nearest title there is.
        expect(icon.closest('[title]')).toBeNull();
        move(icon, glyph);
        vi.advanceTimersByTime(500);
        expect(tip()).toBe('Icon');
        expect(glyph.closest('[title]')).toBeNull();
    });

    it('describes the element around once the pointer is back on it, and gives every title back', () => {
        move(null, icon);
        vi.advanceTimersByTime(500);
        move(icon, row);
        expect(tip(), 'the text of the icon goes at once').toBeNull();
        vi.advanceTimersByTime(500);
        expect(tip()).toBe('Row');
        move(row, null);
        vi.advanceTimersByTime(500);
        expect(tip()).toBeNull();
        expect([row.title, icon.title]).toEqual(['Row', 'Icon']);
    });

    it('shows the new title once the pointer moves inside the element', () => {
        move(null, icon);
        vi.advanceTimersByTime(500);
        icon.title = 'Copied';
        move(icon, glyph);
        vi.advanceTimersByTime(500);
        expect(tip()).toBe('Copied');
    });

    it('keeps a title that changed while its tooltip was up', () => {
        move(null, icon);
        row.title = 'Newer row';
        move(icon, null);
        vi.advanceTimersByTime(500);
        expect([row.title, icon.title]).toEqual(['Newer row', 'Icon']);
    });
});
