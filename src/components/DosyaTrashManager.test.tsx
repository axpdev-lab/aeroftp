// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const tauri = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: tauri.invoke }));
vi.mock('../i18n', () => ({ useTranslation: () => (key: string) => key }));
vi.mock('../hooks/useHumanizedLog', () => ({
    useHumanizedLog: () => ({ logRaw: vi.fn(() => 'log-1'), updateEntry: vi.fn() }),
}));

import { DosyaTrashManager } from './DosyaTrashManager';

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

// Two trashed files of one name, from two folders: the trash lists every
// root at `/<name>`, so their paths are the same and only the ids differ.
const entry = (id: string) => ({
    name: 'report.pdf',
    path: '/report.pdf',
    is_dir: false,
    size: 10,
    modified: null,
    metadata: { id, kind: 'file' },
});
const TRASH = [entry('file_1'), entry('file_2')];

describe('the Dosya trash manager', () => {
    let host: HTMLDivElement;
    let root: Root;
    beforeEach(() => {
        host = document.createElement('div');
        document.body.appendChild(host);
        root = createRoot(host);
        tauri.invoke.mockImplementation((cmd: string) =>
            Promise.resolve(cmd === 'dosya_list_trash' ? TRASH : undefined));
    });
    afterEach(() => {
        act(() => root.unmount());
        host.remove();
        vi.clearAllMocks();
    });

    const flush = () => act(async () => { await Promise.resolve(); await Promise.resolve(); });
    const click = (el: Element) => act(() => { el.dispatchEvent(new MouseEvent('click', { bubbles: true })); });
    const button = (label: string) =>
        [...document.querySelectorAll('button')].find(b => b.textContent?.includes(label)) as HTMLButtonElement;
    const rows = () => [...host.querySelectorAll('tr[data-file-row]')];
    const sent = (cmd: string) => tauri.invoke.mock.calls.filter(([c]) => c === cmd).map(([, args]) => args);

    const selectSecondRow = async () => {
        act(() => root.render(<DosyaTrashManager onClose={() => {}} />));
        await flush();
        expect(rows()).toHaveLength(2);
        click(rows()[1]);
    };

    it('purges only the selected one of two trashed items sharing a path', async () => {
        await selectSecondRow();
        click(button('contextMenu.permanentDelete'));
        await flush();
        expect(sent('dosya_permanently_delete_trash')).toEqual([]);
        // The confirmation's own button, the last one, sends.
        const confirm = [...host.querySelectorAll('[role="dialog"] button')].pop()!;
        click(confirm);
        await flush();
        expect(sent('dosya_permanently_delete_trash')).toEqual([{ id: 'file_2', isFolder: false }]);
    });

    it('restores only the selected one of two trashed items sharing a path', async () => {
        await selectSecondRow();
        expect(button('contextMenu.restoreFromTrash').textContent).toContain('(1)');
        click(button('contextMenu.restoreFromTrash'));
        await flush();
        expect(sent('dosya_restore_from_trash')).toEqual([{ id: 'file_2', isFolder: false }]);
    });
});
