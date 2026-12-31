// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import React, { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { CopySecretButton } from './CopySecretButton';

const mocks = vi.hoisted(() => ({ copyText: vi.fn(), copySecret: vi.fn() }));
vi.mock('../../utils/clipboard', () => ({ copyText: mocks.copyText, copySecret: mocks.copySecret }));
vi.mock('../../i18n', () => ({ useTranslation: () => (key: string) => key }));

let container: HTMLDivElement;
let root: Root;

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

describe('CopySecretButton wiring to the clipboard helpers', () => {
    it('copies through copySecret by default when secret prop is omitted', async () => {
        await act(async () => root.render(<CopySecretButton value="crypt-password-123" />));
        const button = container.querySelector('button')!;
        await act(async () => button.click());
        expect(mocks.copySecret).toHaveBeenCalledWith('crypt-password-123');
        expect(mocks.copyText).not.toHaveBeenCalled();
    });

    it('copies through copyText only when secret={false}', async () => {
        await act(async () => root.render(<CopySecretButton value="public-client-id" secret={false} />));
        const button = container.querySelector('button')!;
        await act(async () => button.click());
        expect(mocks.copyText).toHaveBeenCalledWith('public-client-id');
        expect(mocks.copySecret).not.toHaveBeenCalled();
    });
});
