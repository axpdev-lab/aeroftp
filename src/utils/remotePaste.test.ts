// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { transformWithOxc } from 'vite';
import { beforeAll, describe, expect, it } from 'vitest';
import APP from '../App.tsx?raw';
import * as remotePaste from './remotePaste';

/**
 * Copy and Paste of the remote right-click menus. Ctrl+C and Ctrl+V work on
 * every server, so the menu offers the same: a server that cannot copy by
 * itself is served through this computer. These tests run the menu entries of
 * App.tsx itself.
 */
function between(start: string, end: string, from = 0): string {
    const at = APP.indexOf(start, from);
    expect(at, start).toBeGreaterThan(-1);
    const to = APP.indexOf(end, at + start.length);
    expect(to, end).toBeGreaterThan(at);
    return APP.slice(at, to);
}

type Item = { label: string; disabled?: boolean; action: () => void };
type Clip = { isRemote: boolean; operation: 'copy' | 'cut' } | null;
type Session = { protocol: string; clip?: Clip; writeModeKind?: string; vault?: boolean };

const js = { file: '', empty: '', rule: '' };
beforeAll(async () => {
    const file = between("{\n        label: t('contextMenu.cut')", "{ label: t('contextMenu.copyPath')", APP.indexOf('const showRemoteContextMenu'));
    const empty = between("{\n        label: t('contextMenu.paste')", "actionId: 'mkdir'", APP.indexOf('const showRemoteEmptyContextMenu')).replace(/\{\s*$/, '');
    const rule = between('const canPasteRemote = ', '\n  });').concat('\n  });');
    js.rule = (await transformWithOxc(rule, 'rule.ts')).code;
    const classic = { jsx: { runtime: 'classic' } } as const;
    js.file = (await transformWithOxc(`const items = [${file}];`, 'file.tsx', classic)).code;
    js.empty = (await transformWithOxc(`const items = [${empty}];`, 'empty.tsx', classic)).code;
});

function menu(which: 'file' | 'empty', { protocol, clip = null, writeModeKind, vault }: Session) {
    const calls: string[] = [];
    const scope: Record<string, unknown> = {
        ...remotePaste,
        t: (key: string) => key,
        currentProtocol: protocol,
        liveConnectionParams: { protocol },
        currentRemotePath: '/',
        remoteFiles: [{ name: 'a.txt', path: '/a.txt', is_dir: false }],
        selection: new Set(['a.txt']),
        hasClipboard: clip !== null,
        fileClipboardRef: { current: clip },
        gitHubRepoInfo: writeModeKind ? { writeModeKind } : null,
        aeroVaultOverlaySession: vault ? { sessionId: 'v1' } : null,
        clipboardCut: () => calls.push('cut'),
        clipboardCopy: (files: { path: string }[]) => calls.push(`copy ${files.map(f => f.path)}`),
        clipboardPaste: (remote: boolean) => calls.push(`paste ${remote}`),
        React: { createElement: () => null }, Scissors: null, Copy: null, ClipboardPaste: null,
    };
    const items = new Function(...Object.keys(scope), `${js.rule}\n${js[which]}\nreturn items;`)(...Object.values(scope)) as Item[];
    const item = (name: string) => items.find(i => i.label === `contextMenu.${name}`);
    return { copy: item('copy'), paste: item('paste'), calls };
}

const copied: Clip = { isRemote: true, operation: 'copy' };
const local: Clip = { isRemote: false, operation: 'copy' };

describe('Copy and Paste in the remote right-click menus', () => {
    it.each(['s3', 'webdav', 'azure', 'sftp', 'ftp', 'jottacloud', 'mega', 'proton'])('are offered on %s, with or without a native copy', protocol => {
        const { copy, paste, calls } = menu('file', { protocol, clip: copied });
        expect(copy).toBeDefined();
        copy!.action();
        expect(calls).toEqual(['copy /a.txt']);
        expect(paste!.disabled).toBeFalsy();
        expect(menu('empty', { protocol, clip: copied }).paste!.disabled).toBeFalsy();
    });

    it.each([
        { protocol: 'peer' },
        { protocol: 'github', writeModeKind: 'readonly' },
        { protocol: 'gitlab', writeModeKind: 'readonly' },
    ])('keep Copy and disable Paste where nothing can be written: $protocol', session => {
        for (const clip of [copied, local]) {
            expect(menu('file', { ...session, clip }).paste!.disabled).toBe(true);
            expect(menu('empty', { ...session, clip }).paste!.disabled).toBe(true);
        }
        // Pasted in the local panel it is a download.
        expect(menu('file', session).copy).toBeDefined();
    });

    it.each(['immich', 'googlephotos'])('keep a photo library from being asked for a second copy of the same photo: %s', protocol => {
        for (const which of ['file', 'empty'] as const) {
            expect(menu(which, { protocol, clip: copied }).paste!.disabled).toBe(true);
            // A local photo is an upload.
            expect(menu(which, { protocol, clip: local }).paste!.disabled).toBeFalsy();
        }
        expect(menu('file', { protocol }).copy).toBeDefined();
    });

    it('disable Paste with an empty clipboard, and allow it in a vault and on a writable repository', () => {
        expect(menu('file', { protocol: 's3' }).paste!.disabled).toBe(true);
        expect(menu('empty', { protocol: 's3' }).paste!.disabled).toBe(true);
        expect(menu('file', { protocol: 'peer', clip: local, vault: true }).paste!.disabled).toBeFalsy();
        expect(menu('file', { protocol: 'github', writeModeKind: 'branch', clip: copied }).paste!.disabled).toBeFalsy();
    });
});
