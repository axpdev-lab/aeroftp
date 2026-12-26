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
    { name: 'Dosya', Component: withPath(DosyaTrashManager, { generation: 7 }), restore: 'dosya_restore_from_trash', ...bulk },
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

/** `aria-modal` does not hold the keyboard: Tab from the last control used to
 *  walk into the file panel behind the window. */
describe('the FileLu trash manager and the keyboard', () => {
    it('takes focus, keeps Tab inside, and gives focus back on close', async () => {
        tauri.invoke.mockImplementation((cmd: string) => Promise.resolve(cmd.includes('list') ? [ENTRY] : undefined));
        const opener = document.body.appendChild(document.createElement('button'));
        const host = document.body.appendChild(document.createElement('div'));
        const root = createRoot(host);
        opener.focus();
        await act(async () => { root.render(<FileLuTrashManager onClose={() => {}} />); });
        const panel = host.querySelector('[role="dialog"]') as HTMLElement;
        const inPanel = panel.contains(document.activeElement);
        const controls = [...panel.querySelectorAll<HTMLElement>('button:not([disabled])')];
        const [first, last] = [controls[0], controls[controls.length - 1]];
        const tab = (shiftKey: boolean) => act(() => {
            document.activeElement!.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', shiftKey, bubbles: true, cancelable: true }));
        });
        last.focus();
        tab(false);
        const afterTab = document.activeElement;
        first.focus();
        tab(true);
        const afterShiftTab = document.activeElement;
        act(() => root.unmount());
        const afterClose = document.activeElement;
        host.remove();
        opener.remove();
        vi.clearAllMocks();
        expect(controls.length).toBeGreaterThan(1);
        expect(inPanel).toBe(true);
        expect(afterTab).toBe(first);
        expect(afterShiftTab).toBe(last);
        expect(afterClose).toBe(opener);
    });
});

interface ConfirmCase {
    name: string;
    Component: React.ComponentType<Props>;
    /** Button that selects the rows first, when the confirm needs a selection. */
    selectAll?: string;
    /** Button (by its text) that opens the manager's own confirmation. */
    opens: string;
}
const del = { selectAll: 'contextMenu.trashSelectAll', opens: 'contextMenu.permanentDelete' };
const empty = { opens: 'contextMenu.emptyTrash' };
const CONFIRM_CASES: ConfirmCase[] = [
    { name: 'Box', Component: BoxTrashManager, ...del },
    { name: 'Dosya (delete)', Component: withPath(DosyaTrashManager, { generation: 7 }), ...del },
    { name: 'Dosya (empty)', Component: withPath(DosyaTrashManager, { generation: 7 }), ...empty },
    { name: 'Dropbox', Component: withPath(DropboxTrashManager, { currentPath: '/' }), ...del },
    { name: 'Google Drive', Component: GoogleDriveTrashManager, ...del },
    { name: 'Jottacloud', Component: JottacloudTrashManager, ...del },
    { name: 'kDrive', Component: KDriveTrashManager, ...empty },
    { name: 'Koofr', Component: KoofrTrashManager, ...empty },
    { name: 'MEGA', Component: MegaTrashManager, ...del },
    { name: 'Nextcloud', Component: withPath(NextcloudTrashManager, { generation: 7 }), ...empty },
    { name: 'OneDrive', Component: OneDriveTrashManager, ...del },
    { name: 'OpenDrive', Component: OpenDriveTrashManager, ...empty },
    { name: 'pCloud', Component: PCloudTrashManager, ...empty },
    { name: 'S3', Component: S3TrashManager, opens: 'contextMenu.s3TrashPurge' },
    { name: 'Yandex', Component: YandexTrashManager, ...empty },
    { name: 'Zoho', Component: ZohoTrashManager, ...del },
    { name: 'B2 hidden files', Component: withPath(B2HiddenManager, { currentPath: '/' }), ...del },
];

/**
 * Discussion #1527: with a delete or empty confirmation open over a trash
 * manager, one ESC closed the whole manager. ESC now dismisses the
 * innermost surface: the confirmation first, the manager on the next press.
 */
describe.each(CONFIRM_CASES)('ESC in the $name trash manager', ({ Component, selectAll, opens }) => {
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
    const dialogs = () => host.querySelectorAll('[role="dialog"], [role="alertdialog"]').length;
    const escape = () => act(() => { window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })); });

    it('closes the open confirmation first, and the manager on the next press', async () => {
        const onClose = vi.fn();
        act(() => root.render(<Component onClose={onClose} />));
        await flush();
        const before = dialogs();
        if (selectAll) act(() => { button(selectAll)!.click(); });
        act(() => { button(opens)!.click(); });
        await flush();
        expect(dialogs()).toBe(before + 1);
        escape();
        expect(dialogs()).toBe(before);
        expect(onClose).not.toHaveBeenCalled();
        escape();
        expect(onClose).toHaveBeenCalledTimes(1);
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
