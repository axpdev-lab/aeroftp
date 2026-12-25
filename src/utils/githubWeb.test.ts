// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { transformWithOxc } from 'vite';
import { describe, expect, it, vi } from 'vitest';
import app from '../App.tsx?raw';
import { githubLinks } from './githubWeb';

describe('the GitHub links of a file', () => {
    const file = { path: '/vault/secret.txt', is_dir: false, metadata: { html_url: 'https://github.com/o/r/blob/feat/x/vault/Zx9%20q' } };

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
    });

    // `blob/` is the page of a file: a folder has its own under `tree/`.
    it('lead to the page of a folder for a folder', () => {
        const folder = { path: '/vault/dir', is_dir: true, metadata: { html_url: 'https://github.com/o/r/tree/feat/x/vault/Zx9%20q' } };
        expect(githubLinks('o/r', folder, true)?.('main').view).toBe(folder.metadata.html_url);
        expect(githubLinks('o/r', folder, false)?.('main').view).toBe('https://github.com/o/r/tree/main/vault/dir');
    });

    it('are not offered there without one', () => {
        expect(githubLinks('o/r', { path: '/vault/secret.txt', is_dir: false }, true)).toBeNull();
    });

    it('are the ones the menu opens', () => {
        const from = app.indexOf("if (currentProtocol === 'github' && currentServer) {");
        const menu = app.slice(from, app.indexOf('\n    }\n', from));
        expect(menu).toContain('githubLinks(`${ghOwner}/${ghRepo}`, file, inOpenCryptFolder(file.path))');
        expect(menu.match(/https:\/\/|file\.path/g)).toEqual(['file.path']);
    });

    /** The entries the menu of App.tsx makes for an item, and what each opens or copies. */
    async function entries(is_dir: boolean) {
        const from = app.indexOf("if (currentProtocol === 'github' && currentServer) {");
        const { code } = await transformWithOxc(app.slice(from, app.indexOf('\n    }\n', from) + 6), 'menu.tsx', { jsx: { runtime: 'classic' } });
        const items: { label: string; action: () => Promise<void> }[] = [];
        const used: string[] = [];
        const scope = {
            currentProtocol: 'github', currentServer: 'o/r', items, githubLinks: () => () => ({ view: 'VIEW', raw: 'RAW', history: 'HISTORY' }),
            file: { path: '/x', is_dir }, inOpenCryptFolder: () => false, t: (key: string) => key, invoke: async () => ({ branch: 'main', workingBranch: null }),
            openUrl: async (url: string) => { used.push(`open ${url}`); }, copyText: async (url: string) => { used.push(`copy ${url}`); },
            notify: { success: vi.fn(), error: vi.fn() }, React: { createElement: () => null }, ExternalLink: null, Link2: null, History: null,
        };
        new Function(...Object.keys(scope), code)(...Object.values(scope));
        for (const item of items) await item.action();
        return items.map((item, n) => [item.label, used[n]]);
    }

    it('are each opened by the entry that names it, and a folder has no raw one', async () => {
        const view = ['github.viewOnGithub', 'open VIEW'];
        const history = ['github.fileHistory', 'open HISTORY'];
        expect(await entries(false)).toEqual([view, ['github.copyRawUrl', 'copy RAW'], history]);
        expect(await entries(true)).toEqual([view, history]);
    });
});
