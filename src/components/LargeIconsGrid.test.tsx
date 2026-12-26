// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, type ReactNode } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { I18nProvider } from '../i18n';
import type { LocalFile } from '../types';
import { LargeIconsGrid } from './LargeIconsGrid';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn().mockResolvedValue(null) }));
// jsdom has no layout, so the real grid would render one card.
vi.mock('react-virtuoso', () => ({
    VirtuosoGrid: ({ totalCount, itemContent }: { totalCount: number; itemContent: (index: number) => ReactNode }) =>
        <div data-virtual>{Array.from({ length: totalCount }, (_, index) => itemContent(index))}</div>,
}));

let root: Root;
let host: HTMLDivElement;
beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
});
afterEach(async () => {
    await act(async () => root.unmount());
    host.remove();
});

/** Folders, files with a long name, and images when asked for. */
const listing = (count: number, images: boolean): LocalFile[] => Array.from({ length: count }, (_, i) => {
    const isDir = i % 4 === 0;
    const stem = i % 3 === 0 ? `a name long enough to take two lines ${i}` : `n${i}`;
    const name = isDir ? stem : `${stem}.${images && i % 2 ? 'png' : 'txt'}`;
    return { name, path: `/x/${name}`, size: isDir ? null : 10, is_dir: isDir, modified: null };
});

const heights = async (files: LocalFile[], extra: { sameNameLeakOf?: (file: LocalFile) => boolean } = {}) => {
    await act(async () => root.render(
        <I18nProvider initialLanguage="en">
            <LargeIconsGrid
                files={files} selectedFiles={new Set()} currentPath="/x" panelKey="local" isAtRoot={false}
                onFileClick={vi.fn()} onFileDoubleClick={vi.fn()} onNavigateUp={vi.fn()} onContextMenu={vi.fn()}
                getFileIcon={() => ({ icon: null, color: '' })} dragOverTarget={null} inlineRename={null}
                onInlineRenameChange={vi.fn()} onInlineRenameCommit={vi.fn()} onInlineRenameCancel={vi.fn()}
                formatBytes={String} {...extra}
            />
        </I18nProvider>));
    const cards = [...host.querySelectorAll<HTMLElement>('[data-file-card]')];
    expect(cards).toHaveLength(files.length);
    return new Set(cards.map(card => card.style.height));
};

// VirtuosoGrid takes every row to be as tall as the first card it renders: with
// two heights in one folder the view shook without end (issue 1801).
describe('card height of a large folder', () => {
    it('is the same for folders, files, images and long names', async () => {
        const mixed = await heights(listing(101, true));
        expect(host.querySelector('[data-virtual]')).not.toBeNull();
        expect([...mixed]).toEqual(['calc(16px + 10.1875rem)']);
    });

    it('leaves out the room for a thumbnail when the folder has no image', async () => {
        expect([...await heights(listing(101, false))]).toEqual(['calc(16px + 8.1875rem)']);
    });

    it('has room for the same-name badge on every card, shown or not', async () => {
        const all = await heights(listing(101, true), { sameNameLeakOf: file => file.name === 'n1.png' });
        expect([...all]).toEqual(['calc(28px + 10.3125rem)']);
    });

    it('is left to the content in a small folder, which is not virtualized', async () => {
        expect([...await heights(listing(100, true))]).toEqual(['']);
        expect(host.querySelector('[data-virtual]')).toBeNull();
    });
});
