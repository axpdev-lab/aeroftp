// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import React, { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const tauri = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: tauri.invoke }));
vi.mock('../i18n', () => ({ useTranslation: () => (key: string) => key }));
const humanLog = vi.hoisted(() => ({ logRaw: vi.fn((..._args: unknown[]) => 'log-1'), updateEntry: vi.fn() }));
vi.mock('../hooks/useHumanizedLog', () => ({
    useHumanizedLog: () => humanLog,
}));

import { AzureTrashManager } from './AzureTrashManager';
import { BoxTrashManager } from './BoxTrashManager';
import { DosyaTrashManager } from './DosyaTrashManager';
import { DropboxTrashManager } from './DropboxTrashManager';
import { FileLuTrashManager } from './FileLuTrashManager';
import { GoogleDriveTrashManager } from './GoogleDriveTrashManager';
import { JottacloudTrashManager } from './JottacloudTrashManager';
import { KDriveTrashManager } from './KDriveTrashManager';
import { KoofrTrashManager } from './KoofrTrashManager';
import { MegaTrashManager } from './MegaTrashManager';
import { NextcloudTrashManager } from './NextcloudTrashManager';
import { OneDriveTrashManager } from './OneDriveTrashManager';
import { OpenDriveTrashManager } from './OpenDriveTrashManager';
import { PCloudTrashManager } from './PCloudTrashManager';
import { S3TrashManager } from './S3TrashManager';
import { YandexTrashManager } from './YandexTrashManager';
import { ZohoTrashManager } from './ZohoTrashManager';
import { B2HiddenManager } from './B2HiddenManager';

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

// One artificial entry carrying the fields of every manager's listing shape.
const ENTRY = {
    id: 'sentinel-id',
    name: 'sentinel-a.txt',
    path: '/sentinel/sentinel-a.txt',
    original_path: '/sentinel/sentinel-a.txt',
    is_dir: false,
    size: 1,
    modified: null,
    deleted: null,
    deleted_at: 0,
    deleted_ago_sec: null,
    content_type: 'text/plain',
    mount_id: 'sentinel-mount',
    file_code: 'sentinel01',
    key: 'sentinel/sentinel-a.txt',
    display_key: 'sentinel/sentinel-a.txt',
    version_id: 'sentinel-v1',
    is_delete_marker: true,
    is_latest: true,
    last_modified: null,
    metadata: { id: 'sentinel-id', file_id: '1', fileid: '1', rev: 'r1', trash_kind: 'file', item_type: 'file' },
};

type Props = { onClose: () => void; onRefreshFiles?: () => void };
interface Case {
    name: string;
    Component: React.ComponentType<Props>;
    /** The command a restore sends; held in flight by the test. */
    restore: string;
    /** Button that selects the rows before a bulk restore, if any. */
    selectAll?: string;
    /** Button that starts the restore. */
    restoreButton: string;
    /** FileLu's backdrop and ESC never closed it: only its X does. */
    xOnly?: boolean;
}

const withPath = <P,>(C: React.ComponentType<P & Props>, extra: P) => (props: Props) => <C {...extra} {...props} />;
const bulk = { selectAll: 'contextMenu.trashSelectAll', restoreButton: 'contextMenu.restoreFromTrash' };

// InternxtTrashManager is read-only (no restore or delete call), so it has
// nothing in flight to guard and is not listed here.
const CASES: Case[] = [
    { name: 'Azure', Component: AzureTrashManager, restore: 'azure_undelete_blob', ...bulk },
    { name: 'Box', Component: BoxTrashManager, restore: 'box_restore_from_trash', ...bulk },
    { name: 'Dosya', Component: DosyaTrashManager, restore: 'dosya_restore_from_trash', ...bulk },
    { name: 'Dropbox', Component: withPath(DropboxTrashManager, { currentPath: '/' }), restore: 'dropbox_restore_from_trash', ...bulk },
    { name: 'FileLu', Component: FileLuTrashManager, restore: 'filelu_restore_file', selectAll: 'common.selectAll', restoreButton: 'filelu.restoreSelected', xOnly: true },
    { name: 'Google Drive', Component: GoogleDriveTrashManager, restore: 'google_drive_restore_from_trash', ...bulk },
    { name: 'Jottacloud', Component: JottacloudTrashManager, restore: 'jottacloud_restore_from_trash', ...bulk },
    { name: 'kDrive', Component: KDriveTrashManager, restore: 'kdrive_restore_from_trash', ...bulk },
    { name: 'Koofr', Component: KoofrTrashManager, restore: 'koofr_restore_trash', ...bulk },
    { name: 'MEGA', Component: MegaTrashManager, restore: 'mega_restore_from_trash', ...bulk },
    { name: 'Nextcloud', Component: withPath(NextcloudTrashManager, { generation: 7 }), restore: 'webdav_restore_trash', ...bulk },
    { name: 'OneDrive', Component: OneDriveTrashManager, restore: 'onedrive_restore_from_trash', ...bulk },
    { name: 'OpenDrive', Component: OpenDriveTrashManager, restore: 'opendrive_restore_from_trash', ...bulk },
    { name: 'pCloud', Component: PCloudTrashManager, restore: 'pcloud_restore_from_trash', ...bulk },
    { name: 'S3', Component: S3TrashManager, restore: 's3_restore_from_trash', restoreButton: 'contextMenu.s3TrashUndelete' },
    { name: 'Yandex', Component: YandexTrashManager, restore: 'yandex_restore_from_trash', ...bulk },
    { name: 'Zoho', Component: ZohoTrashManager, restore: 'zoho_restore_from_trash', ...bulk },
    { name: 'B2 hidden files', Component: withPath(B2HiddenManager, { currentPath: '/' }), restore: 'b2_restore_hidden', ...bulk },
];

/**
 * Discussion #1527, class A: a stray click on a trash manager's backdrop
 * closed it while a restore or a delete was running. The request goes on at
 * the provider either way, so the backdrop is now inert while it runs, and
 * the X (or ESC) asks first, saying the operation keeps running.
 */
describe.each(CASES)('the $name trash manager', ({ Component, restore, selectAll, restoreButton, xOnly }) => {
    let host: HTMLDivElement;
    let root: Root;
    let release: (() => void) | null;
    beforeEach(() => {
        host = document.createElement('div');
        document.body.appendChild(host);
        root = createRoot(host);
        release = null;
        tauri.invoke.mockImplementation((cmd: string) => {
            if (cmd === restore) {
                return new Promise(resolve => {
                    release = () => resolve({ files_restored: 1, files_already_present: 0, dirs_restored: 0, failed: [] });
                });
            }
            if (cmd === 'dropbox_account_type') return Promise.resolve('basic');
            return Promise.resolve(cmd.includes('list') ? [ENTRY] : undefined);
        });
    });
    afterEach(async () => {
        await act(async () => { release?.(); });
        act(() => root.unmount());
        host.remove();
        vi.clearAllMocks();
    });

    const flush = () => act(async () => { await Promise.resolve(); await Promise.resolve(); });
    const mount = async (onClose: () => void) => {
        act(() => root.render(<Component onClose={onClose} />));
        await flush();
    };
    const backdrop = () => host.firstElementChild as HTMLElement;
    const closeX = () => {
        const header = backdrop().firstElementChild!.firstElementChild as HTMLElement;
        const buttons = header.querySelectorAll('button');
        return buttons[buttons.length - 1] as HTMLButtonElement;
    };
    const button = (label: string) => [...document.querySelectorAll('button')].find(b => b.textContent?.includes(label)) as HTMLButtonElement | undefined;
    const click = (el: HTMLElement) => act(() => { el.dispatchEvent(new MouseEvent('click', { bubbles: true })); });
    const escape = () => act(() => { window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })); });
    const startRestore = async () => {
        if (selectAll) click(button(selectAll)!);
        click(button(restoreButton)!);
        await flush();
        expect(tauri.invoke).toHaveBeenCalledWith(restore, expect.anything());
    };

    it('ignores a backdrop click while a restore runs, and the X asks before closing', async () => {
        const onClose = vi.fn();
        await mount(onClose);
        await startRestore();
        const callsBefore = tauri.invoke.mock.calls.length;

        click(backdrop());
        expect(onClose).not.toHaveBeenCalled();
        expect(button('modalGuard.closeAnyway')).toBeUndefined();
        expect(tauri.invoke.mock.calls.length).toBe(callsBefore);

        // ESC asks like the X, and a second ESC answers the confirm "wait".
        escape();
        expect(onClose).not.toHaveBeenCalled();
        expect(button('modalGuard.closeAnyway') !== undefined).toBe(!xOnly);
        escape();
        expect(button('modalGuard.closeAnyway')).toBeUndefined();
        expect(onClose).not.toHaveBeenCalled();

        click(closeX());
        expect(onClose).not.toHaveBeenCalled();
        expect(document.body.textContent).toContain('modalGuard.busyBodyKeepsRunning');
        click(button('modalGuard.closeAnyway')!);
        expect(onClose).toHaveBeenCalledTimes(1);
        expect(tauri.invoke.mock.calls.length).toBe(callsBefore);
    });

    // The items restored before the failure are back in the folder behind.
    it('reads the files behind it again when a restore fails part way', async () => {
        const onRefreshFiles = vi.fn();
        act(() => root.render(<Component onClose={vi.fn()} onRefreshFiles={onRefreshFiles} />));
        await flush();
        const answer = tauri.invoke.getMockImplementation()!;
        tauri.invoke.mockImplementation((cmd: string) =>
            cmd === restore ? Promise.reject('refused by the service') : answer(cmd));
        await startRestore();
        await flush();
        expect(onRefreshFiles).toHaveBeenCalledTimes(1);
        expect(host.querySelector('[role="alert"]')?.textContent).toContain('refused by the service');
        expect(host.textContent).toContain(ENTRY.name);
    });

    it('closes at once from the X, ESC and the backdrop (where they always did) when idle', async () => {
        const onClose = vi.fn();
        await mount(onClose);
        click(backdrop());
        expect(onClose).toHaveBeenCalledTimes(xOnly ? 0 : 1);
        onClose.mockClear();
        escape();
        expect(onClose).toHaveBeenCalledTimes(xOnly ? 0 : 1);
        onClose.mockClear();
        click(closeX());
        expect(onClose).toHaveBeenCalledTimes(1);
        expect(button('modalGuard.closeAnyway')).toBeUndefined();
    });
});

interface ConfirmCase {
    name: string;
    Component: React.ComponentType<Props>;
    /** Button that selects the rows first, when the confirm needs a selection. */
    selectAll?: string;
    /** Button (by its text) that opens the manager's own confirmation. */
    opens: string;
    /** FileLu's ESC never closed the manager itself: only its X does. */
    xOnly?: boolean;
}
const del = { selectAll: 'contextMenu.trashSelectAll', opens: 'contextMenu.permanentDelete' };
const empty = { opens: 'contextMenu.emptyTrash' };
// Every action a trash manager offers that cannot be undone: deleting the
// selection permanently, and emptying the whole trash.
const CONFIRM_CASES: ConfirmCase[] = [
    { name: 'Box (delete)', Component: BoxTrashManager, ...del },
    { name: 'Dosya (delete)', Component: DosyaTrashManager, ...del },
    { name: 'Dosya (empty)', Component: DosyaTrashManager, ...empty },
    { name: 'Dropbox (delete)', Component: withPath(DropboxTrashManager, { currentPath: '/' }), ...del },
    { name: 'Dropbox (empty)', Component: withPath(DropboxTrashManager, { currentPath: '/' }), ...empty },
    { name: 'FileLu (delete)', Component: FileLuTrashManager, selectAll: 'common.selectAll', opens: 'filelu.permanentDelete', xOnly: true },
    { name: 'Google Drive (delete)', Component: GoogleDriveTrashManager, ...del },
    { name: 'Jottacloud (delete)', Component: JottacloudTrashManager, ...del },
    { name: 'Jottacloud (empty)', Component: JottacloudTrashManager, ...empty },
    { name: 'kDrive (delete)', Component: KDriveTrashManager, ...del },
    { name: 'kDrive (empty)', Component: KDriveTrashManager, ...empty },
    { name: 'Koofr (empty)', Component: KoofrTrashManager, ...empty },
    { name: 'MEGA (delete)', Component: MegaTrashManager, ...del },
    { name: 'Nextcloud (delete)', Component: withPath(NextcloudTrashManager, { generation: 7 }), ...del },
    { name: 'Nextcloud (empty)', Component: withPath(NextcloudTrashManager, { generation: 7 }), ...empty },
    { name: 'OneDrive (delete)', Component: OneDriveTrashManager, ...del },
    { name: 'OpenDrive (delete)', Component: OpenDriveTrashManager, ...del },
    { name: 'OpenDrive (empty)', Component: OpenDriveTrashManager, ...empty },
    { name: 'pCloud (delete)', Component: PCloudTrashManager, ...del },
    { name: 'pCloud (empty)', Component: PCloudTrashManager, ...empty },
    { name: 'S3 (purge)', Component: S3TrashManager, opens: 'contextMenu.s3TrashPurge' },
    { name: 'Yandex (delete)', Component: YandexTrashManager, ...del },
    { name: 'Yandex (empty)', Component: YandexTrashManager, ...empty },
    { name: 'Zoho (delete)', Component: ZohoTrashManager, ...del },
    { name: 'B2 hidden files (delete)', Component: withPath(B2HiddenManager, { currentPath: '/' }), ...del },
];

describe.each(CONFIRM_CASES)('the $name confirmation', ({ Component, selectAll, opens, xOnly }) => {
    let host: HTMLDivElement;
    let root: Root;
    beforeEach(() => {
        host = document.createElement('div');
        document.body.appendChild(host);
        root = createRoot(host);
        tauri.invoke.mockImplementation((cmd: string) => {
            // Dropbox offers a permanent delete only on a business account.
            if (cmd === 'dropbox_account_type') return Promise.resolve('business');
            return Promise.resolve(cmd.includes('list') ? [ENTRY] : undefined);
        });
    });
    afterEach(() => {
        act(() => root.unmount());
        host.remove();
        vi.clearAllMocks();
    });

    const flush = () => act(async () => { await Promise.resolve(); await Promise.resolve(); });
    const button = (label: string) => [...host.querySelectorAll('button')].find(b =>
        !b.disabled && [...b.childNodes].some(n => n.nodeType === Node.TEXT_NODE && n.textContent?.trim() === label)) as HTMLButtonElement | undefined;
    const dialogs = () => host.querySelectorAll('[role="dialog"], [role="alertdialog"]');
    const escape = () => act(() => { window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })); });
    // Commands that change the trash: everything but the listing reads.
    const changesSince = (from: number) => tauri.invoke.mock.calls.slice(from)
        .map(([cmd]) => String(cmd)).filter(cmd => !cmd.includes('list') && cmd !== 'dropbox_account_type');

    it('sends nothing before the confirmation is accepted, and the action after it', async () => {
        act(() => root.render(<Component onClose={vi.fn()} />));
        await flush();
        if (selectAll) act(() => { button(selectAll)!.click(); });
        const from = tauri.invoke.mock.calls.length;
        act(() => { button(opens)!.click(); });
        await flush();
        expect(changesSince(from)).toEqual([]);
        const open = dialogs();
        const confirm = [...open[open.length - 1].querySelectorAll('button')].pop()!;
        await act(async () => { confirm.click(); });
        await flush();
        expect(changesSince(from).length).toBeGreaterThan(0);
    });

    /**
     * Gral G7: aria-modal alone left the keyboard on the manager behind the
     * confirmation, where Space on a row or on Select all changed what the
     * yes acted on. Focus starts on Cancel, Tab stays inside, and focus goes
     * back to the opener when the confirmation closes.
     */
    it('holds the keyboard while open and gives it back after', async () => {
        act(() => root.render(<Component onClose={vi.fn()} />));
        await flush();
        if (selectAll) act(() => { button(selectAll)!.click(); });
        const opener = button(opens)!;
        opener.focus();
        act(() => { opener.click(); });
        await flush();
        const open = dialogs();
        const confirmation = open[open.length - 1];
        expect(document.activeElement?.textContent?.trim()).toBe('common.cancel');
        const buttons = [...confirmation.querySelectorAll('button')];
        const tab = (shiftKey: boolean) => {
            const event = new KeyboardEvent('keydown', { key: 'Tab', shiftKey, bubbles: true, cancelable: true });
            act(() => { document.activeElement!.dispatchEvent(event); });
            // A synthetic Tab moves nothing by itself: the dialog moves the
            // focus and keeps the browser from doing it.
            expect(event.defaultPrevented).toBe(true);
            return buttons.indexOf(document.activeElement as HTMLButtonElement);
        };
        expect([false, false, false, true, true].map(tab)).toEqual([1, 0, 1, 0, 1]);
        escape();
        expect(document.activeElement).toBe(opener);
    });

    /**
     * Discussion #1527: with a delete or empty confirmation open over a trash
     * manager, one ESC closed the whole manager. ESC now dismisses the
     * innermost surface: the confirmation first, the manager on the next press.
     */
    it('closes on ESC before the manager does', async () => {
        const onClose = vi.fn();
        act(() => root.render(<Component onClose={onClose} />));
        await flush();
        const before = dialogs().length;
        if (selectAll) act(() => { button(selectAll)!.click(); });
        act(() => { button(opens)!.click(); });
        await flush();
        expect(dialogs().length).toBe(before + 1);
        escape();
        expect(dialogs().length).toBe(before);
        expect(onClose).not.toHaveBeenCalled();
        escape();
        expect(onClose).toHaveBeenCalledTimes(xOnly ? 0 : 1);
    });
});

// FileLu also deletes one row from its own button: that path asks first too.
describe('the FileLu per-row delete', () => {
    it('asks before it sends, and sends only that row', async () => {
        const host = document.createElement('div');
        document.body.appendChild(host);
        const root = createRoot(host);
        tauri.invoke.mockImplementation((cmd: string) => Promise.resolve(cmd.includes('list') ? [ENTRY] : undefined));
        const flush = () => act(async () => { await Promise.resolve(); await Promise.resolve(); });
        act(() => root.render(<FileLuTrashManager onClose={() => undefined} />));
        await flush();
        const rowDelete = host.querySelector('button[title="filelu.permanentDeleteOne"]') as HTMLButtonElement;
        act(() => { rowDelete.click(); });
        await flush();
        expect(tauri.invoke.mock.calls.some(([cmd]) => cmd === 'filelu_permanent_delete')).toBe(false);
        const open = host.querySelectorAll('[role="dialog"]');
        const confirm = [...open[open.length - 1].querySelectorAll('button')].pop()!;
        await act(async () => { confirm.click(); });
        await flush();
        const sent = tauri.invoke.mock.calls.filter(([cmd]) => cmd === 'filelu_permanent_delete');
        expect(sent).toEqual([['filelu_permanent_delete', { fileCode: ENTRY.file_code }]]);
        act(() => root.unmount());
        host.remove();
        vi.clearAllMocks();
    });
});

/**
 * The Nextcloud trash acts on the active provider: every command carries the
 * connection generation the manager was opened on, which the backend checks
 * under its provider lock, so its rows never reach another connection.
 */
describe('the Nextcloud trash manager commands', () => {
    it('carry the generation it was opened on', async () => {
        const host = document.createElement('div');
        document.body.appendChild(host);
        const root = createRoot(host);
        tauri.invoke.mockImplementation((cmd: string) => Promise.resolve(cmd.includes('list') ? [ENTRY] : undefined));
        const flush = () => act(async () => { await Promise.resolve(); await Promise.resolve(); });
        const button = (label: string) => [...document.querySelectorAll('button')].find(b => b.textContent?.includes(label)) as HTMLButtonElement;
        const click = (el: HTMLElement) => act(() => { el.dispatchEvent(new MouseEvent('click', { bubbles: true })); });
        act(() => root.render(<NextcloudTrashManager generation={7} onClose={() => undefined} />));
        await flush();
        click(button('contextMenu.trashSelectAll'));
        click(button('contextMenu.restoreFromTrash'));
        await flush();
        const calls = tauri.invoke.mock.calls.filter(([cmd]) => String(cmd).startsWith('webdav_'));
        expect(calls.map(([cmd]) => cmd)).toEqual(['webdav_list_trash', 'webdav_restore_trash', 'webdav_list_trash']);
        for (const [, args] of calls) expect(args).toMatchObject({ generation: 7 });
        // Refused once another connection holds the slot: said in words.
        tauri.invoke.mockImplementation((cmd: string) => (cmd === 'webdav_restore_trash'
            ? Promise.reject('CONNECTION_CHANGED: the connection changed since the trash was opened; nothing was changed')
            : Promise.resolve(cmd.includes('list') ? [ENTRY] : undefined)));
        click(button('contextMenu.trashSelectAll'));
        click(button('contextMenu.restoreFromTrash'));
        await flush();
        expect(host.textContent).toContain('toast.remoteTargetChanged');
        expect(host.textContent).not.toContain('CONNECTION_CHANGED');
        act(() => root.unmount());
        host.remove();
        vi.clearAllMocks();
    });

    it('carry it on the destructive commands too', async () => {
        const host = document.createElement('div');
        document.body.appendChild(host);
        const root = createRoot(host);
        tauri.invoke.mockImplementation((cmd: string) => Promise.resolve(cmd.includes('list') ? [ENTRY] : undefined));
        const flush = () => act(async () => { await Promise.resolve(); await Promise.resolve(); });
        const button = (label: string) => [...document.querySelectorAll('button')].find(b => b.textContent?.includes(label)) as HTMLButtonElement;
        const click = (el: HTMLElement) => act(() => { el.dispatchEvent(new MouseEvent('click', { bubbles: true })); });
        act(() => root.render(<NextcloudTrashManager generation={9} onClose={() => undefined} />));
        await flush();
        click(button('contextMenu.trashSelectAll'));
        click(button('contextMenu.permanentDelete'));
        await flush();
        // Delete asks first too: the dialog's own button, the second one, sends.
        expect(tauri.invoke.mock.calls.some(([cmd]) => cmd === 'webdav_delete_trash')).toBe(false);
        click([...document.querySelectorAll('button')].filter(b => b.textContent?.includes('contextMenu.permanentDelete'))[1] as HTMLButtonElement);
        await flush();
        click(button('contextMenu.emptyTrash'));
        await flush();
        // The toolbar button only opens the confirmation: its own button,
        // rendered after the toolbar, sends.
        const emptyButtons = [...document.querySelectorAll('button')]
            .filter(b => b.textContent?.includes('contextMenu.emptyTrash'));
        expect(emptyButtons).toHaveLength(2);
        expect(tauri.invoke.mock.calls.some(([cmd]) => cmd === 'webdav_empty_trash')).toBe(false);
        const confirm = emptyButtons[1] as HTMLButtonElement;
        click(confirm);
        await flush();
        const calls = tauri.invoke.mock.calls.filter(([cmd]) => String(cmd).startsWith('webdav_'));
        expect(calls.map(([cmd]) => cmd)).toEqual([
            'webdav_list_trash', 'webdav_delete_trash', 'webdav_list_trash', 'webdav_empty_trash', 'webdav_list_trash',
        ]);
        expect(calls.find(([cmd]) => cmd === 'webdav_delete_trash')?.[1]).toEqual({ ids: [ENTRY.id], generation: 9 });
        expect(calls.find(([cmd]) => cmd === 'webdav_empty_trash')?.[1]).toEqual({ generation: 9 });
        for (const [, args] of calls) expect(args).toMatchObject({ generation: 9 });
        act(() => root.unmount());
        host.remove();
        vi.clearAllMocks();
    });
});

// The Activity Log names the preset the trash belongs to, as the dialog title
// does: a Murena trash is not logged as "Nextcloud".
describe('the Nextcloud trash manager log', () => {
    it('names the preset on restore, delete and empty', async () => {
        // Only this test's log calls are read below.
        vi.clearAllMocks();
        const host = document.createElement('div');
        document.body.appendChild(host);
        const root = createRoot(host);
        tauri.invoke.mockImplementation((cmd: string) => Promise.resolve(cmd.includes('list') ? [ENTRY] : undefined));
        const flush = () => act(async () => { await Promise.resolve(); await Promise.resolve(); });
        const button = (label: string) => [...document.querySelectorAll('button')].filter(b => b.textContent?.includes(label));
        const click = (el: HTMLElement) => act(() => { el.dispatchEvent(new MouseEvent('click', { bubbles: true })); });
        act(() => root.render(<NextcloudTrashManager generation={3} providerName="Murena Workspace" onClose={() => undefined} />));
        await flush();
        click(button('contextMenu.trashSelectAll')[0]);
        click(button('contextMenu.restoreFromTrash')[0]);
        await flush();
        click(button('contextMenu.trashSelectAll')[0]);
        click(button('contextMenu.permanentDelete')[0]);
        await flush();
        click(button('contextMenu.permanentDelete')[1]);
        await flush();
        click(button('contextMenu.emptyTrash')[0]);
        await flush();
        click(button('contextMenu.emptyTrash')[1]);
        await flush();
        const started = humanLog.logRaw.mock.calls.map(([key, , params]) => [key, (params as { provider?: string })?.provider]);
        expect(started).toEqual([
            ['activity.trash_restore_start', 'Murena Workspace'],
            ['activity.trash_delete_start', 'Murena Workspace'],
            ['activity.trash_empty_start', 'Murena Workspace'],
        ]);
        act(() => root.unmount());
        host.remove();
        vi.clearAllMocks();
    });
});

/**
 * Gral R2: the S3 empty-trash confirmation shows a dry-run summary, and the
 * sweep it confirms runs with the scope that summary counted. The scope
 * cannot change while the dry-run runs, and a change after it drops the
 * summary, so a yes never deletes the noncurrent versions it did not count.
 */
describe('the S3 empty-trash confirmation', () => {
    let host: HTMLDivElement;
    let root: Root;
    afterEach(() => {
        act(() => root.unmount());
        host.remove();
        vi.clearAllMocks();
    });

    it('runs with the scope its dry-run counted', async () => {
        host = document.createElement('div');
        document.body.appendChild(host);
        root = createRoot(host);
        let release: (summary: unknown) => void = () => {};
        tauri.invoke.mockImplementation((cmd: string, args?: { dryRun?: boolean }) => {
            if (cmd === 's3_list_trash') return Promise.resolve([ENTRY]);
            if (cmd === 's3_empty_trash' && args?.dryRun) return new Promise(resolve => { release = resolve; });
            return Promise.resolve({ count: 1, bytes: 1 });
        });
        const flush = () => act(async () => { await Promise.resolve(); await Promise.resolve(); });
        const button = (label: string) => [...host.querySelectorAll('button')].find(b =>
            !b.disabled && b.textContent?.trim() === label) as HTMLButtonElement | undefined;
        const scope = () => host.querySelector('input[type="checkbox"]') as HTMLInputElement;
        const sweeps = () => tauri.invoke.mock.calls.filter(([cmd, args]) => cmd === 's3_empty_trash' && !args?.dryRun);
        // The manager is a dialog too: the confirmation is the one above it.
        const confirmation = () => {
            const open = host.querySelectorAll('[role="dialog"]');
            if (open.length < 2) return undefined;
            return [...open[open.length - 1].querySelectorAll('button')].find(b => b.textContent === 'contextMenu.emptyTrash') as HTMLButtonElement | undefined;
        };

        act(() => root.render(<S3TrashManager onClose={vi.fn()} />));
        await flush();
        act(() => { button('contextMenu.emptyTrash')!.click(); });
        await flush();
        expect(scope().disabled).toBe(true);
        await act(async () => { release({ count: 1, bytes: 1 }); });
        await flush();
        expect(confirmation()).toBeDefined();
        act(() => { scope().click(); });
        await flush();
        expect(confirmation()).toBeUndefined();
        expect(sweeps()).toEqual([]);

        act(() => { button('contextMenu.emptyTrash')!.click(); });
        await flush();
        await act(async () => { release({ count: 2, bytes: 2 }); });
        await flush();
        act(() => { confirmation()!.click(); });
        await flush();
        expect(sweeps().map(([, args]) => args)).toEqual([{ prefix: '', includeNoncurrent: true, dryRun: false }]);
    });
});
