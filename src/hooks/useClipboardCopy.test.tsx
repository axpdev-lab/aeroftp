// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import React, { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { useClipboardCopy } from './useClipboardCopy';

const mocks = vi.hoisted(() => ({ copyText: vi.fn(), copySecret: vi.fn() }));
vi.mock('../utils/clipboard', () => ({ copyText: mocks.copyText, copySecret: mocks.copySecret }));

let container: HTMLDivElement;
let root: Root;
let latest: ReturnType<typeof useClipboardCopy>;

function Probe(props: { secret?: boolean }) {
    latest = useClipboardCopy(1000, props.secret === undefined ? undefined : { secret: props.secret });
    return null;
}

beforeEach(() => {
    vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
    mocks.copyText.mockReset().mockResolvedValue(undefined);
    mocks.copySecret.mockReset().mockResolvedValue(undefined);
    container = document.createElement('div');
    document.body.append(container);
    root = createRoot(container);
});

afterEach(async () => {
    await act(async () => root.unmount());
    container.remove();
    vi.unstubAllGlobals();
});

describe('useClipboardCopy secret option', () => {
    it('uses copyText by default and for explicit per-call non-secret copies', async () => {
        await act(async () => root.render(<Probe />));
        await act(async () => { expect(await latest.copy('link')).toBe(true); });
        expect(mocks.copyText).toHaveBeenCalledWith('link');
        expect(mocks.copySecret).not.toHaveBeenCalled();
    });

    it('uses copySecret for hook-level secret mode and per-call overrides', async () => {
        await act(async () => root.render(<Probe secret />));
        await act(async () => { await latest.copy('password'); });
        expect(mocks.copySecret).toHaveBeenCalledWith('password');

        await act(async () => { await latest.copy('field-value', { secret: true }); });
        expect(mocks.copySecret).toHaveBeenCalledWith('field-value');

        await act(async () => { await latest.copy('public-id', { secret: false }); });
        expect(mocks.copyText).toHaveBeenCalledWith('public-id');
        expect(latest.copied).toBe(true);
    });
});
