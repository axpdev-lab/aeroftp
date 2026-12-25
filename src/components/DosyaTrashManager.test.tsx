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

import { isEscapeClaimed } from '../hooks/useGuardedClose';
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

    // Gral G7: a yes acts on the rows the confirmation was opened on. A
    // selection that changes under it closes it, and nothing is sent.
    it('closes the delete confirmation when the selection changes under it', async () => {
        await selectSecondRow();
        click(button('contextMenu.permanentDelete'));
        await flush();
        // The manager is a dialog too: the confirmation is the one above it.
        expect([...host.querySelectorAll('[role="dialog"] button')].some(b => b.textContent === 'common.cancel')).toBe(true);
        click(rows()[0]);
        await flush();
        expect([...host.querySelectorAll('[role="dialog"] button')].some(b => b.textContent === 'common.cancel')).toBe(false);
        expect(sent('dosya_permanently_delete_trash')).toEqual([]);
    });

    // Two copies of one file trashed at different times share their own date:
    // the column shows when each was trashed.
    it('shows when an item was trashed, not when the file was modified', async () => {
        const copy = (id: string, day: string) => ({
            ...entry(id), modified: '2026-07-07T20:38:35Z', metadata: { id, kind: 'file', deleted_at: `2026-12-${day}T12:00:00Z` },
        });
        const trash = [copy('file_1', '21'), copy('file_2', '22')];
        tauri.invoke.mockImplementation((cmd: string) =>
            Promise.resolve(cmd === 'dosya_list_trash' ? trash : undefined));
        act(() => root.render(<DosyaTrashManager onClose={() => {}} />));
        await flush();
        const [first, second] = rows().map(row => row.textContent ?? '');
        expect(first).toContain('21');
        expect(second).toContain('22');
        expect(first + second).not.toMatch(/Jul|07/);
    });

    // Purging a folder takes what was trashed from inside it before, so those
    // items go first: a file, then the folder trashed earlier.
    it('purges what a folder held before the folder', async () => {
        const folder = (id: string, deleted_at: string) =>
            ({ ...entry(id), name: id, path: `/${id}`, is_dir: true, metadata: { id, kind: 'folder', deleted_at } });
        const trash = [
            folder('fld_outer', '2026-12-21T19:16:04Z'),
            folder('fld_inner', '2026-12-21T19:15:59Z'),
            entry('file_1'),
        ];
        tauri.invoke.mockImplementation((cmd: string) =>
            Promise.resolve(cmd === 'dosya_list_trash' ? trash : undefined));
        act(() => root.render(<DosyaTrashManager onClose={() => {}} />));
        await flush();
        click(rows()[0]);
        for (const row of rows().slice(1)) {
            act(() => { row.dispatchEvent(new MouseEvent('click', { bubbles: true, ctrlKey: true })); });
        }
        click(button('contextMenu.permanentDelete'));
        await flush();
        click([...host.querySelectorAll('[role="dialog"] button')].pop()!);
        await flush();
        expect(sent('dosya_permanently_delete_trash').map(args => args.id)).toEqual(['file_1', 'fld_inner', 'fld_outer']);
    });

    it('restores only the selected one of two trashed items sharing a path', async () => {
        await selectSecondRow();
        expect(button('contextMenu.restoreFromTrash').textContent).toContain('(1)');
        click(button('contextMenu.restoreFromTrash'));
        await flush();
        expect(sent('dosya_restore_from_trash')).toEqual([{ id: 'file_2', isFolder: false }]);
    });

    // Two rows selected, the first purged and the second refused: the list is
    // read again, so the row that is gone leaves it.
    it('says why a delete failed and shows what is still in the trash', async () => {
        let left = TRASH;
        tauri.invoke.mockImplementation((cmd: string, args?: { id: string }) => {
            if (cmd === 'dosya_list_trash') return Promise.resolve(left);
            if (cmd !== 'dosya_permanently_delete_trash') return Promise.resolve(undefined);
            if (args?.id === 'file_2') return Promise.reject('refused by the server');
            left = left.filter(item => item.metadata.id !== args?.id);
            return Promise.resolve(undefined);
        });
        await selectSecondRow();
        act(() => { rows()[0].dispatchEvent(new MouseEvent('click', { bubbles: true, ctrlKey: true })); });
        click(button('contextMenu.permanentDelete'));
        await flush();
        click([...host.querySelectorAll('[role="dialog"] button')].pop()!);
        await flush();
        await flush();
        expect(sent('dosya_permanently_delete_trash').map(args => args.id)).toEqual(['file_1', 'file_2']);
        expect(host.textContent).toContain('refused by the server');
        expect(rows().map(row => row.getAttribute('data-file-name'))).toEqual(['file:file_2']);
    });

    // The app-wide shortcut yields while a modal claims Escape; unclaimed, the
    // same press also cleared the file selection behind this window.
    it('claims Escape while open and closes the confirmation before itself', async () => {
        const onClose = vi.fn();
        const escape = () => {
            const press = new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true });
            act(() => { window.dispatchEvent(press); });
            return press.defaultPrevented;
        };
        const confirmation = () => host.querySelector('[aria-label="contextMenu.emptyTrash"]');
        expect(isEscapeClaimed()).toBe(false);
        act(() => root.render(<DosyaTrashManager onClose={onClose} />));
        await flush();
        expect(isEscapeClaimed()).toBe(true);
        click(button('contextMenu.emptyTrash'));
        // Named after its action for a screen reader.
        expect(confirmation()?.getAttribute('role')).toBe('dialog');
        expect(isEscapeClaimed()).toBe(true);
        expect(escape()).toBe(true);
        expect(confirmation()).toBeNull();
        expect(onClose).not.toHaveBeenCalled();
        expect(escape()).toBe(true);
        expect(onClose).toHaveBeenCalledTimes(1);
        act(() => root.render(null));
        expect(isEscapeClaimed()).toBe(false);
    });

    it('empties the trash of the items it shows, by id', async () => {
        act(() => root.render(<DosyaTrashManager onClose={() => {}} />));
        await flush();
        click(button('contextMenu.emptyTrash'));
        await flush();
        click([...host.querySelectorAll('[role="dialog"] button')].pop()!);
        await flush();
        expect(sent('dosya_empty_trash')).toEqual([{ items: [
            { id: 'file_1', isFolder: false, name: 'report.pdf' },
            { id: 'file_2', isFolder: false, name: 'report.pdf' },
        ] }]);
    });
});
