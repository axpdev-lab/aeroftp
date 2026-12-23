// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
import { act, createElement as h } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const invoke = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke }));
vi.mock('../i18n', () => ({ useTranslation: () => (key: string) => key }));
import { CheckpointEndpoints } from './CheckpointEndpoints';

const HOST = '5b50f5ad'.padEnd(64, 'a');
const ACCOUNT = 'fb09061f'.padEnd(64, 'b');
const s3 = { provider: 'S3', protocol: 's3', host: HOST, account: ACCOUNT, records: 34, updatedUnixSecs: 1, hashed: true, profileNames: ['Photos', 'Backups'] };

let root: Root;
let host: HTMLDivElement;
const show = async (...rows: object[]) => {
    invoke.mockImplementation(async (command: string) => (command === 'checkpoint_endpoints' ? rows : 1));
    await act(async () => { root.render(h(CheckpointEndpoints)); });
    return [...host.querySelectorAll('tbody tr')].map(tr => [...tr.querySelectorAll('td:first-child > div')].map(div => div.textContent));
};

beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
});
afterEach(async () => {
    await act(async () => { root.unmount(); });
    host.remove();
    invoke.mockReset();
});

describe('the resume records list', () => {
    it('names an S3 destination by the profiles that connect to it, never by its hashes', async () => {
        expect(await show(s3)).toEqual([['Photos, Backups', 'S3']]);
        expect(host.innerHTML).not.toContain(HOST);
        expect(host.innerHTML).not.toContain(ACCOUNT);
    });

    it('says when no saved profile uses the server, with a short code to tell rows apart', async () => {
        expect(await show({ ...s3, profileNames: [] })).toEqual([['settings.resumeUnknownS3', 'S3 · 5b50f5ad-fb09']]);
    });

    it('does not claim that no profile uses it when the profiles could not be read', async () => {
        expect(await show({ ...s3, profileNames: null })).toEqual([['S3', '5b50f5ad-fb09']]);
    });

    it('writes the protocol once and no separator for a missing account', async () => {
        const row = { records: 1, updatedUnixSecs: 1, hashed: false, profileNames: null };
        expect(await show(
            { ...row, provider: 'S3', protocol: 's3', host: 's3://bucket (custom)', account: '' },
            { ...row, provider: 'GoogleDrive', protocol: 'google drive', host: 'google drive', account: 'me@example.com' },
            { ...row, provider: 'DrimeCloud', protocol: 'drime', host: 'drime', account: '' },
            { ...row, provider: 'WebDav', protocol: 'webdavs', host: 'nas.example.com', account: 'me' },
        )).toEqual([
            ['s3://bucket (custom)', 'S3'],
            ['google drive', 'GoogleDrive · me@example.com'],
            ['drime', 'DrimeCloud'],
            ['nas.example.com', 'WebDav · webdavs · me'],
        ]);
    });

    it('still forgets a named row by its exact stored identity', async () => {
        await show(s3);
        const button = (match: (b: HTMLButtonElement) => boolean) => [...host.querySelectorAll('button')].find(match)!;
        await act(async () => { button(b => b.title === 'settings.resumeForget').click(); });
        await act(async () => { button(b => b.textContent === 'settings.resumeForgetConfirm').click(); });
        expect(invoke).toHaveBeenCalledWith('checkpoint_forget_endpoint', { provider: 'S3', protocol: 's3', host: HOST, account: ACCOUNT });
    });
});
