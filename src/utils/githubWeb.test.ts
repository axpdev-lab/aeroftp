// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import app from '../App.tsx?raw';
import { githubLinks } from './githubWeb';

describe('the GitHub links of a file', () => {
    const file = { path: '/vault/secret.txt', metadata: { html_url: 'https://github.com/o/r/blob/feat/x/vault/Zx9%20q' } };

    it('are made from the path the page shows outside an encrypted folder', () => {
        expect(githubLinks('o/r', file, false)?.('main')).toEqual({
            view: 'https://github.com/o/r/blob/main/vault/secret.txt',
            raw: 'https://raw.githubusercontent.com/o/r/main/vault/secret.txt',
            history: 'https://github.com/o/r/commits/main/vault/secret.txt',
        });
    });

    it('are made from the name on the server in the open encrypted folder', () => {
        const target = 'feat/x/vault/Zx9%20q';
        const links = {
            view: `https://github.com/o/r/blob/${target}`,
            raw: `https://raw.githubusercontent.com/o/r/${target}`,
            history: `https://github.com/o/r/commits/${target}`,
        };
        expect(githubLinks('o/r', file, true)?.('main')).toEqual(links);
        const folder = { path: '/vault/dir', metadata: { html_url: `https://github.com/o/r/tree/${target}` } };
        expect(githubLinks('o/r', folder, true)?.('main')).toEqual(links);
    });

    it('are not offered there without one', () => {
        expect(githubLinks('o/r', { path: '/vault/secret.txt' }, true)).toBeNull();
    });

    it('are the ones the menu opens', () => {
        const from = app.indexOf("if (currentProtocol === 'github' && currentServer) {");
        const menu = app.slice(from, app.indexOf('\n    }\n', from));
        expect(menu).toContain('githubLinks(`${ghOwner}/${ghRepo}`, file, inOpenCryptFolder(file.path))');
        expect(menu.match(/https:\/\/|file\.path/g)).toEqual(['file.path']);
    });
});
