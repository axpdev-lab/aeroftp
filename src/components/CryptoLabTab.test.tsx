// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import React, { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { CryptoLabTab } from './CryptoLabTab';

const mocks = vi.hoisted(() => ({ invoke: vi.fn(), copyText: vi.fn(), copySecret: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: mocks.invoke }));
vi.mock('../utils/clipboard', () => ({ copyText: mocks.copyText, copySecret: mocks.copySecret }));
vi.mock('../i18n', () => ({ useTranslation: () => (key: string) => key }));

function deferred<T>() {
    let resolve!: (value: T) => void;
    let reject!: (reason: unknown) => void;
    const promise = new Promise<T>((res, rej) => { resolve = res; reject = rej; });
    return { promise, resolve, reject };
}

let container: HTMLDivElement;
let root: Root;

beforeEach(() => {
    vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
    mocks.invoke.mockReset();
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

const buttonWithText = (text: string) =>
    [...container.querySelectorAll('button')].find(b => b.textContent === text)!;
const modeButton = (mode: 'encrypt' | 'decrypt') => buttonWithText(`cyberTools.crypto${mode === 'encrypt' ? 'Encrypt' : 'Decrypt'}`);
const executeButton = () => container.querySelector<HTMLButtonElement>('button.w-full')!;
const copyButton = () => [...container.querySelectorAll('button')]
    .find(b => b.textContent?.includes('cyberTools.cryptoCopy'))!;

async function renderReady(mode: 'encrypt' | 'decrypt' = 'encrypt') {
    await act(async () => root.render(<CryptoLabTab />));
    if (mode === 'decrypt') await act(async () => modeButton('decrypt').click());
    const textarea = container.querySelector('textarea')!;
    await act(async () => {
        const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!;
        setter.call(textarea, mode === 'encrypt' ? 'plain-body' : 'encoded-body');
        textarea.dispatchEvent(new Event('input', { bubbles: true }));
    });
    const password = container.querySelector<HTMLInputElement>('input[type="password"]')!;
    await act(async () => {
        const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!;
        setter.call(password, 'passphrase-123');
        password.dispatchEvent(new Event('input', { bubbles: true }));
    });
}

describe('CryptoLabTab request invalidation and output classification', () => {
    it('ignores a stale encrypt result after switching to decrypt mode', async () => {
        const first = deferred<string>();
        mocks.invoke.mockReturnValueOnce(first.promise);
        await renderReady('encrypt');
        await act(async () => executeButton().click());
        expect(executeButton().disabled).toBe(true);

        await act(async () => modeButton('decrypt').click());
        expect(executeButton().disabled).toBe(false);

        await act(async () => first.resolve('stale-ciphertext'));
        expect(container.querySelector('code')).toBeNull();
        expect(container.textContent).not.toContain('stale-ciphertext');
        expect(container.textContent).not.toContain('Error');
        expect(executeButton().disabled).toBe(false);
        expect(executeButton().textContent).toBe('cyberTools.cryptoDecrypt');
    });

    it('ignores a stale decrypt rejection after switching back to encrypt mode', async () => {
        const first = deferred<string>();
        mocks.invoke.mockReturnValueOnce(first.promise);
        await renderReady('decrypt');
        await act(async () => executeButton().click());
        await act(async () => modeButton('encrypt').click());
        await act(async () => first.reject('stale-decrypt-failure'));

        expect(container.textContent).not.toContain('stale-decrypt-failure');
        expect(container.querySelector('code')).toBeNull();
        expect(executeButton().disabled).toBe(false);
        expect(executeButton().textContent).toBe('cyberTools.cryptoEncrypt');
    });

    it('keeps a newer result when an older superseded request resolves later', async () => {
        const first = deferred<string>();
        const second = deferred<string>();
        mocks.invoke.mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise);
        await renderReady('encrypt');
        await act(async () => executeButton().click());
        await act(async () => modeButton('decrypt').click());

        const textarea = container.querySelector('textarea')!;
        await act(async () => {
            Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!.call(textarea, 'cipher-in');
            textarea.dispatchEvent(new Event('input', { bubbles: true }));
        });
        const password = container.querySelector<HTMLInputElement>('input[type="password"]')!;
        await act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(password, 'pw2');
            password.dispatchEvent(new Event('input', { bubbles: true }));
        });
        await act(async () => executeButton().click());

        await act(async () => second.resolve('fresh-plaintext'));
        expect(container.querySelector('code')?.textContent).toBe('fresh-plaintext');
        await act(async () => first.resolve('stale-cipher'));
        expect(container.querySelector('code')?.textContent).toBe('fresh-plaintext');
        expect(executeButton().disabled).toBe(false);
        await act(async () => copyButton().click());
        expect(mocks.copySecret).toHaveBeenCalledWith('fresh-plaintext');
        expect(mocks.copyText).not.toHaveBeenCalled();
    });

    it('routes decrypted output to copySecret and encrypted output to copyText', async () => {
        await renderReady('encrypt');
        mocks.invoke.mockResolvedValueOnce('ENC:ciphertext-blob');
        await act(async () => executeButton().click());
        await act(async () => copyButton().click());
        expect(mocks.copyText).toHaveBeenCalledWith('ENC:ciphertext-blob');
        expect(mocks.copySecret).not.toHaveBeenCalled();

        await act(async () => modeButton('decrypt').click());
        await renderReadyInputOnly();
        mocks.invoke.mockResolvedValueOnce('decrypted secret message');
        await act(async () => executeButton().click());
        await act(async () => copyButton().click());
        expect(mocks.copySecret).toHaveBeenCalledWith('decrypted secret message');
        expect(mocks.copyText).toHaveBeenCalledTimes(1);
    });
});

async function renderReadyInputOnly() {
    const textarea = container.querySelector('textarea')!;
    await act(async () => {
        Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!.call(textarea, 'encoded-input');
        textarea.dispatchEvent(new Event('input', { bubbles: true }));
    });
    const password = container.querySelector<HTMLInputElement>('input[type="password"]')!;
    await act(async () => {
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(password, 'passphrase-456');
        password.dispatchEvent(new Event('input', { bubbles: true }));
    });
}
