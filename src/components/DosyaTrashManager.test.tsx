// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const tauri = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: tauri.invoke }));
vi.mock('../i18n', () => ({
    useTranslation: () => (key: string, params?: Record<string, string | number>) =>
        params ? `${key}:${JSON.stringify(params)}` : key,
}));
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
        act(() => root.render(<DosyaTrashManager generation={7} onClose={() => {}} />));
        await flush();
        expect(rows()).toHaveLength(2);
        click(rows()[1]);
    };

    it('purges only the selected one of two trashed items sharing a path', async () => {
        await selectSecondRow();
        click(button('contextMenu.permanentDelete'));
        await flush();
        expect(sent('dosya_empty_trash')).toEqual([]);
        // The confirmation's own button, the last one, sends.
        const confirm = [...host.querySelectorAll('[role="dialog"] button')].pop()!;
        click(confirm);
        await flush();
        expect(sent('dosya_empty_trash')).toEqual([{ items: [{ id: 'file_2', isFolder: false, name: 'report.pdf' }], generation: 7 }]);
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
        expect(sent('dosya_empty_trash')).toEqual([]);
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
        act(() => root.render(<DosyaTrashManager generation={7} onClose={() => {}} />));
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
        act(() => root.render(<DosyaTrashManager generation={7} onClose={() => {}} />));
        await flush();
        click(rows()[0]);
        for (const row of rows().slice(1)) {
            act(() => { row.dispatchEvent(new MouseEvent('click', { bubbles: true, ctrlKey: true })); });
        }
        click(button('contextMenu.permanentDelete'));
        await flush();
        click([...host.querySelectorAll('[role="dialog"] button')].pop()!);
        await flush();
        // One command for all: the backend goes on past an item its folder took.
        expect(sent('dosya_empty_trash').map(args => args.items.map((i: { id: string }) => i.id)))
            .toEqual([['file_1', 'fld_inner', 'fld_outer']]);
    });

    // The purge of a folder also takes what was trashed from inside it before,
    // selected or not: the question says so when a folder is among the items,
    // and the button does not say that only the selected ones go.
    it('says before a delete that a folder takes what was trashed from inside it', async () => {
        const folder = { ...entry('fld_1'), name: 'docs', path: '/docs', is_dir: true, metadata: { id: 'fld_1', kind: 'folder' } };
        tauri.invoke.mockImplementation((cmd: string) =>
            Promise.resolve(cmd === 'dosya_list_trash' ? [entry('file_1'), folder] : undefined));
        act(() => root.render(<DosyaTrashManager generation={7} onClose={() => {}} />));
        await flush();
        const row = (key: string) => rows().find(r => r.getAttribute('data-file-name') === key)!;
        const asked = async () => {
            click(button('contextMenu.permanentDelete'));
            await flush();
            // What a screen reader says for the dialog, not only what it shows.
            const dialog = [...host.querySelectorAll('[role="dialog"]')].pop()!;
            const question = document.getElementById(dialog.getAttribute('aria-describedby')!)?.textContent;
            click(button('common.cancel'));
            await flush();
            return question;
        };
        const hint = () => button('contextMenu.permanentDelete').title;
        click(row('file:file_1'));
        expect(hint()).toBe('contextMenu.permanentDeleteHint');
        const ofFile = await asked();
        expect(ofFile).toContain('contextMenu.permanentDeleteConfirm:{"count":1}');
        expect(ofFile).not.toContain('contextMenu.trashFolderTakesEarlier');
        act(() => { row('folder:fld_1').dispatchEvent(new MouseEvent('click', { bubbles: true, ctrlKey: true })); });
        expect(hint()).toBe('contextMenu.trashFolderTakesEarlier');
        const ofBoth = await asked();
        expect(ofBoth).toContain('contextMenu.permanentDeleteConfirm:{"count":2}');
        expect(ofBoth).toContain('contextMenu.trashFolderTakesEarlier');
        expect(sent('dosya_empty_trash')).toEqual([]);
    });

    it('restores only the selected one of two trashed items sharing a path', async () => {
        await selectSecondRow();
        expect(button('contextMenu.restoreFromTrash').textContent).toContain('(1)');
        click(button('contextMenu.restoreFromTrash'));
        await flush();
        expect(sent('dosya_restore_from_trash')).toEqual([{ id: 'file_2', isFolder: false, generation: 7 }]);
    });

    // Two rows selected, the first purged and the second refused: the list is
    // read again, so the row that is gone leaves it.
    it('says why a delete failed and shows what is still in the trash', async () => {
        let left = TRASH;
        tauri.invoke.mockImplementation((cmd: string) => {
            if (cmd === 'dosya_list_trash') return Promise.resolve(left);
            if (cmd !== 'dosya_empty_trash') return Promise.resolve(undefined);
            left = left.filter(item => item.metadata.id === 'file_2');
            return Promise.reject('refused by the server');
        });
        await selectSecondRow();
        act(() => { rows()[0].dispatchEvent(new MouseEvent('click', { bubbles: true, ctrlKey: true })); });
        click(button('contextMenu.permanentDelete'));
        await flush();
        click([...host.querySelectorAll('[role="dialog"] button')].pop()!);
        await flush();
        await flush();
        expect(sent('dosya_empty_trash').map(args => args.items.map((i: { id: string }) => i.id))).toEqual([['file_1', 'file_2']]);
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
        act(() => root.render(<DosyaTrashManager generation={7} onClose={onClose} />));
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
        act(() => root.render(<DosyaTrashManager generation={7} onClose={() => {}} />));
        await flush();
        click(button('contextMenu.emptyTrash'));
        await flush();
        click([...host.querySelectorAll('[role="dialog"] button')].pop()!);
        await flush();
        expect(sent('dosya_empty_trash')).toEqual([{
            items: [
                { id: 'file_1', isFolder: false, name: 'report.pdf' },
                { id: 'file_2', isFolder: false, name: 'report.pdf' },
            ],
            generation: 7,
        }]);
    });

    // Every command carries the connection generation the manager was
    // opened on, and a CONNECTION_CHANGED refusal is rendered in words.
    it('passes the connection generation on every command and translates target-changed refusals', async () => {
        act(() => root.render(<DosyaTrashManager generation={7} onClose={() => {}} />));
        await flush();
        expect(sent('dosya_list_trash')).toEqual([{ generation: 7 }]);

        click(rows()[0]);
        click(button('contextMenu.restoreFromTrash'));
        await flush();
        expect(sent('dosya_restore_from_trash')).toEqual([{ id: 'file_1', isFolder: false, generation: 7 }]);

        click(rows()[0]);
        click(button('contextMenu.permanentDelete'));
        await flush();
        click([...host.querySelectorAll('[role="dialog"] button')].pop()!);
        await flush();
        expect(sent('dosya_empty_trash')).toEqual([{ items: [{ id: 'file_1', isFolder: false, name: 'report.pdf' }], generation: 7 }]);

        tauri.invoke.mockClear();
        click(button('contextMenu.emptyTrash'));
        await flush();
        click([...host.querySelectorAll('[role="dialog"] button')].pop()!);
        await flush();
        expect(sent('dosya_empty_trash')).toEqual([{
            items: [
                { id: 'file_1', isFolder: false, name: 'report.pdf' },
                { id: 'file_2', isFolder: false, name: 'report.pdf' },
            ],
            generation: 7,
        }]);

        // Refused once another connection holds the slot: rendered as toast.remoteTargetChanged.
        tauri.invoke.mockImplementation((cmd: string) =>
            cmd === 'dosya_restore_from_trash'
                ? Promise.reject('CONNECTION_CHANGED: the connection changed since the trash was opened; nothing was changed')
                : Promise.resolve(cmd === 'dosya_list_trash' ? TRASH : undefined));
        click(rows()[0]);
        click(button('contextMenu.restoreFromTrash'));
        await flush();
        expect(host.textContent).toContain('toast.remoteTargetChanged');
        expect(host.textContent).not.toContain('CONNECTION_CHANGED');
    });

    // Empty Trash is disabled during loading, closes when a slow
    // refresh brings new items, and never purges unseen files.
    it('disables Empty Trash while loading and closes its confirmation when a slow refresh brings a new file', async () => {
        let resolveRefresh: ((items: typeof TRASH) => void) | null = null;
        let listCalls = 0;
        tauri.invoke.mockImplementation((cmd: string) => {
            if (cmd !== 'dosya_list_trash') return Promise.resolve(undefined);
            listCalls += 1;
            if (listCalls === 1) return Promise.resolve([entry('file_1')]);
            return new Promise(resolve => { resolveRefresh = resolve; });
        });

        act(() => root.render(<DosyaTrashManager generation={7} onClose={() => {}} />));
        await flush();
        expect(rows()).toHaveLength(1);

        // Open Empty Trash confirmation while only file_1 is shown.
        click(button('contextMenu.emptyTrash'));
        await flush();
        expect(host.querySelector('[aria-label="contextMenu.emptyTrash"]')).not.toBeNull();

        // Trigger a slow refresh while the confirmation is open.
        const refreshBtn = host.querySelector('button[title="common.refresh"]') as HTMLButtonElement;
        click(refreshBtn);
        expect(button('contextMenu.emptyTrash').disabled).toBe(true);

        // Refresh finishes with a newly trashed file_2: confirmation must close and send nothing.
        await act(async () => { resolveRefresh?.([entry('file_1'), entry('file_2')]); });
        await flush();
        expect(host.querySelector('[aria-label="contextMenu.emptyTrash"]')).toBeNull();
        expect(sent('dosya_empty_trash')).toEqual([]);
    });

    // The confirmation of the selected rows closes when a slow refresh replaces
    // the listing, and Permanent Delete is disabled while loading.
    it('closes the permanent-delete confirmation when a slow refresh updates the list', async () => {
        let resolveRefresh: ((items: typeof TRASH) => void) | null = null;
        let listCalls = 0;
        tauri.invoke.mockImplementation((cmd: string) => {
            if (cmd !== 'dosya_list_trash') return Promise.resolve(undefined);
            listCalls += 1;
            if (listCalls === 1) return Promise.resolve(TRASH);
            return new Promise(resolve => { resolveRefresh = resolve; });
        });

        act(() => root.render(<DosyaTrashManager generation={7} onClose={() => {}} />));
        await flush();
        click(rows()[0]);
        click(button('contextMenu.permanentDelete'));
        await flush();
        expect(host.querySelector('[aria-label="contextMenu.permanentDelete"]')).not.toBeNull();

        const refreshBtn = host.querySelector('button[title="common.refresh"]') as HTMLButtonElement;
        click(refreshBtn);
        expect(button('contextMenu.permanentDelete').disabled).toBe(true);

        await act(async () => { resolveRefresh?.([entry('file_1'), entry('file_2'), entry('file_3')]); });
        await flush();
        expect(host.querySelector('[aria-label="contextMenu.permanentDelete"]')).toBeNull();
        expect(sent('dosya_empty_trash')).toEqual([]);
    });

    // Multi-item restore puts shallower folders first, folders before
    // files, and falls back to most-recently-trashed first when paths are flat.
    it('restores shallower folders before deeper folders and files, and breaks flat ties by deleted_at descending', async () => {
        const trash = [
            { ...entry('file_doc'), name: 'doc.pdf', path: '/Archive/Backup/doc.pdf', is_dir: false, metadata: { id: 'file_doc', kind: 'file', deleted_at: '2026-12-21T19:16:10Z' } },
            { ...entry('fld_backup'), name: 'Backup', path: '/Archive/Backup', is_dir: true, metadata: { id: 'fld_backup', kind: 'folder', deleted_at: '2026-12-21T19:15:59Z' } },
            { ...entry('fld_archive'), name: 'Archive', path: '/Archive', is_dir: true, metadata: { id: 'fld_archive', kind: 'folder', deleted_at: '2026-12-21T19:16:04Z' } },
        ];
        tauri.invoke.mockImplementation((cmd: string) =>
            Promise.resolve(cmd === 'dosya_list_trash' ? trash : undefined));

        act(() => root.render(<DosyaTrashManager generation={7} onClose={() => {}} />));
        await flush();
        click(button('contextMenu.trashSelectAll'));
        click(button('contextMenu.restoreFromTrash'));
        await flush();
        expect(sent('dosya_restore_from_trash').map(args => args.id)).toEqual([
            'fld_archive',
            'fld_backup',
            'file_doc',
        ]);

        // Flat /<name> paths (as Dosya currently emits): folders before files,
        // outer folder (trashed later) before inner folder (trashed earlier).
        tauri.invoke.mockClear();
        const flatTrash = [
            { ...entry('file_note'), name: 'note.txt', path: '/note.txt', is_dir: false, metadata: { id: 'file_note', kind: 'file', deleted_at: '2026-12-21T19:16:20Z' } },
            { ...entry('fld_inner'), name: 'Alpha', path: '/Alpha', is_dir: true, metadata: { id: 'fld_inner', kind: 'folder', deleted_at: '2026-12-21T19:15:59Z' } },
            { ...entry('fld_outer'), name: 'Zebra', path: '/Zebra', is_dir: true, metadata: { id: 'fld_outer', kind: 'folder', deleted_at: '2026-12-21T19:16:04Z' } },
        ];
        tauri.invoke.mockImplementation((cmd: string) =>
            Promise.resolve(cmd === 'dosya_list_trash' ? flatTrash : undefined));
        act(() => root.render(null));
        act(() => root.render(<DosyaTrashManager generation={7} onClose={() => {}} />));
        await flush();
        click(button('contextMenu.trashSelectAll'));
        click(button('contextMenu.restoreFromTrash'));
        await flush();
        expect(sent('dosya_restore_from_trash').map(args => args.id)).toEqual([
            'fld_outer',
            'fld_inner',
            'file_note',
        ]);
    });

    // If restoring a parent folder fails, its descendants are skipped
    // (never restored to root) and counted among the failed items.
    it('skips descendants of a failed parent folder and counts them among failed items', async () => {
        const trash = [
            { ...entry('fld_backup'), name: 'Backup', path: '/Archive/Backup', is_dir: true, metadata: { id: 'fld_backup', kind: 'folder' } },
            { ...entry('file_doc'), name: 'doc.pdf', path: '/Archive/Backup/doc.pdf', is_dir: false, metadata: { id: 'file_doc', kind: 'file' } },
            { ...entry('fld_archive'), name: 'Archive', path: '/Archive', is_dir: true, metadata: { id: 'fld_archive', kind: 'folder' } },
            { ...entry('fld_other'), name: 'Other', path: '/Other', is_dir: true, metadata: { id: 'fld_other', kind: 'folder' } },
        ];
        tauri.invoke.mockImplementation((cmd: string, args?: { id: string }) => {
            if (cmd === 'dosya_list_trash') return Promise.resolve(trash);
            if (cmd === 'dosya_restore_from_trash' && args?.id === 'fld_archive') {
                return Promise.reject('folder name already exists');
            }
            return Promise.resolve(undefined);
        });

        act(() => root.render(<DosyaTrashManager generation={7} onClose={() => {}} />));
        await flush();
        click(button('contextMenu.trashSelectAll'));
        click(button('contextMenu.restoreFromTrash'));
        await flush();
        await flush();

        // Only Archive (failed) and Other (independent) are sent, once each; Backup and doc.pdf are skipped.
        expect(sent('dosya_restore_from_trash').map(args => args.id)).toEqual(['fld_archive', 'fld_other']);
        expect(host.textContent).toContain('aerofile.failedCount:{"count":3}');
        expect(host.textContent).toContain('folder name already exists');
    });

    // Trashed at the same moment, on flat paths, nothing says which folder held
    // which: Dosya refuses the inner ones until the outer one is back.
    it('restores folders trashed at the same moment, whichever comes first', async () => {
        const folder = (id: string, parent_id?: string) =>
            ({ ...entry(id), name: id, path: `/${id}`, is_dir: true, metadata: { id, kind: 'folder', deleted_at: '2026-12-21T19:16:04Z' }, parent_id });
        const file = { ...folder('file_in', 'fld_inner'), is_dir: false, metadata: { id: 'file_in', kind: 'file', deleted_at: '2026-12-21T19:16:04Z' } };
        const trash = [file, folder('fld_deep', 'fld_inner'), folder('fld_inner', 'fld_outer'), folder('fld_outer')];
        const back = new Set<string>();
        tauri.invoke.mockImplementation((cmd: string, args?: { id: string }) => {
            const left = trash.filter(f => !back.has(f.metadata.id));
            if (cmd === 'dosya_list_trash') return Promise.resolve(left);
            if (cmd !== 'dosya_restore_from_trash') return Promise.resolve(undefined);
            const parent = trash.find(f => f.metadata.id === args?.id)?.parent_id;
            if (parent && !back.has(parent)) return Promise.reject('PARENT_IN_TRASH: restore that folder first');
            back.add(args!.id);
            return Promise.resolve(undefined);
        });
        act(() => root.render(<DosyaTrashManager generation={7} onClose={() => {}} />));
        await flush();
        click(button('contextMenu.trashSelectAll'));
        click(button('contextMenu.restoreFromTrash'));
        for (let i = 0; i < 6; i++) await flush();
        expect([...back]).toEqual(['fld_outer', 'fld_inner', 'fld_deep', 'file_in']);
        // The file waits for the folders: it is sent once, when its own is back.
        expect(sent('dosya_restore_from_trash').filter(args => args.id === 'file_in')).toHaveLength(1);
        expect(host.textContent).not.toContain('restore that folder first');
        expect(rows()).toHaveLength(0);
    });

    // A 503 or a lost answer may follow a restore that went through: it is
    // never sent again, however many others succeed.
    it.each([
        'Server error: Dosya answered HTTP 503',
        'Transfer failed: Applied, not confirmed: the restore of \'fld_a\' was sent, but no answer came',
    ])('sends a restore that may have gone through once: %s', async (lost) => {
        const folder = (id: string) => ({ ...entry(id), name: id, path: `/${id}`, is_dir: true, metadata: { id, kind: 'folder' } });
        tauri.invoke.mockImplementation((cmd: string, args?: { id: string }) => {
            if (cmd === 'dosya_list_trash') return Promise.resolve([folder('fld_a'), folder('fld_b'), entry('file_1')]);
            return args?.id === 'fld_a' ? Promise.reject(lost) : Promise.resolve(undefined);
        });
        act(() => root.render(<DosyaTrashManager generation={7} onClose={() => {}} />));
        await flush();
        click(button('contextMenu.trashSelectAll'));
        click(button('contextMenu.restoreFromTrash'));
        for (let i = 0; i < 6; i++) await flush();
        expect(sent('dosya_restore_from_trash').map(args => args.id)).toEqual(['fld_a', 'fld_b', 'file_1']);
        expect(host.textContent).toContain(lost);
    });

    // A folder whose own folder is not among those restored stays refused: the
    // reason is shown without its marker.
    it('shows why a folder still waits for its own, without the marker', async () => {
        const inner = { ...entry('fld_in'), name: 'in', path: '/in', is_dir: true, metadata: { id: 'fld_in', kind: 'folder' } };
        tauri.invoke.mockImplementation((cmd: string) => cmd === 'dosya_list_trash'
            ? Promise.resolve([inner]) : Promise.reject('PARENT_IN_TRASH: restore that folder first'));
        act(() => root.render(<DosyaTrashManager generation={7} onClose={() => {}} />));
        await flush();
        click(button('contextMenu.trashSelectAll'));
        click(button('contextMenu.restoreFromTrash'));
        for (let i = 0; i < 4; i++) await flush();
        expect(sent('dosya_restore_from_trash')).toHaveLength(1);
        expect(host.textContent).toContain('restore that folder first');
        expect(host.textContent).not.toContain('PARENT_IN_TRASH');
    });

    // A refusal because the connection changed ends the restore: no second
    // round is sent to the connection that took over.
    it('does not try again once another connection holds the slot', async () => {
        tauri.invoke.mockImplementation((cmd: string, args?: { id: string }) => {
            if (cmd === 'dosya_list_trash') return Promise.resolve(TRASH);
            return args?.id === 'file_2' ? Promise.reject('CONNECTION_CHANGED: nothing was changed') : Promise.resolve(undefined);
        });
        act(() => root.render(<DosyaTrashManager generation={7} onClose={() => {}} />));
        await flush();
        click(button('contextMenu.trashSelectAll'));
        click(button('contextMenu.restoreFromTrash'));
        for (let i = 0; i < 4; i++) await flush();
        expect(sent('dosya_restore_from_trash').map(args => args.id)).toEqual(['file_1', 'file_2']);
        expect(host.textContent).toContain('toast.remoteTargetChanged');
    });

    // Focus enters the modal, wraps with Tab/Shift+Tab, stays inside
    // confirmations while open, and returns to the opener on close.
    it('traps keyboard focus inside the modal and restores it on close', async () => {
        const opener = document.createElement('button');
        opener.textContent = 'Open Trash';
        document.body.appendChild(opener);
        opener.focus();
        expect(document.activeElement).toBe(opener);

        act(() => root.render(<DosyaTrashManager generation={7} onClose={() => {}} />));
        await flush();

        const dialog = host.querySelector('[role="dialog"][aria-label="contextMenu.dosyaTrashTitle"]') as HTMLElement;
        expect(dialog).not.toBeNull();
        expect(dialog.contains(document.activeElement)).toBe(true);
        expect(document.activeElement).not.toBe(opener);

        const focusables = [...dialog.querySelectorAll<HTMLElement>('button:not([disabled])')];
        expect(focusables.length).toBeGreaterThanOrEqual(2);
        const first = focusables[0];
        const last = focusables[focusables.length - 1];

        last.focus();
        act(() => {
            document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', bubbles: true, cancelable: true }));
        });
        expect(document.activeElement).toBe(first);

        act(() => {
            document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', shiftKey: true, bubbles: true, cancelable: true }));
        });
        expect(document.activeElement).toBe(last);

        // Confirmation dialog keeps its own focus scope.
        click(button('contextMenu.emptyTrash'));
        await flush();
        const confirmDialog = host.querySelector('[role="dialog"][aria-label="contextMenu.emptyTrash"]') as HTMLElement;
        const [cancelBtn, confirmBtn] = [...confirmDialog.querySelectorAll<HTMLButtonElement>('button')];
        expect(document.activeElement).toBe(cancelBtn);
        act(() => {
            cancelBtn.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', bubbles: true, cancelable: true }));
        });
        expect(document.activeElement).toBe(confirmBtn);
        act(() => {
            confirmBtn.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', bubbles: true, cancelable: true }));
        });
        expect(document.activeElement).toBe(cancelBtn);

        click(cancelBtn);
        await flush();
        expect(dialog.contains(document.activeElement)).toBe(true);

        // Unmounting restores focus to the opener button.
        act(() => root.render(null));
        expect(document.activeElement).toBe(opener);
        opener.remove();
    });

    // Both confirmation dialogs expose an accessible name.
    it('gives both permanent-delete and empty-trash confirmations an accessible name', async () => {
        await selectSecondRow();
        click(button('contextMenu.permanentDelete'));
        await flush();
        const delDialog = host.querySelector('[role="dialog"][aria-label="contextMenu.permanentDelete"]');
        expect(delDialog).not.toBeNull();
        expect(delDialog?.getAttribute('aria-modal')).toBe('true');

        click([...delDialog!.querySelectorAll('button')][0]);
        await flush();

        click(button('contextMenu.emptyTrash'));
        await flush();
        const emptyDialog = host.querySelector('[role="dialog"][aria-label="contextMenu.emptyTrash"]');
        expect(emptyDialog).not.toBeNull();
        expect(emptyDialog?.getAttribute('aria-modal')).toBe('true');
    });
});
