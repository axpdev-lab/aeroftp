// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { expect, it } from 'vitest';
import { deleteNotice, versionsOffered } from './deleteNotice';
import appSource from '../App.tsx?raw';

it('says why a delete is permanent, and only when it is known to be', () => {
    const key = (...args: Parameters<typeof deleteNotice>) => deleteNotice(...args)?.key ?? null;
    expect(key('s3', 'scaleway', 'notEnabled')).toBe('dialog.deletePermanentNoVersioning');
    expect(key('s3', 'altare-u3', 'notSupported')).toBe('dialog.deletePermanentNoVersions');
    expect(key('s3', 'scaleway', 'yes')).toBeNull();
    expect(key('s3', 'scaleway', 'unknown')).toBeNull();
    expect(key('s3', 'azure', 'notSupported')).toBeNull();
    expect(deleteNotice('sftp', undefined, 'unknown')).toEqual({ key: 'dialog.deletePermanentNoTrash', params: { protocol: 'SFTP' }, permanent: true });
    for (const other of ['webdav', 'dropbox', 'googledrive', 'dosya', undefined]) {
        expect(key(other, undefined, 'notSupported'), String(other)).toBeNull();
    }
});

it('never calls a delete permanent where the service may keep the item', () => {
    expect(deleteNotice('s3', 'dosya-s3', 'notSupported')).toEqual({ key: 'dialog.deleteToDosyaTrash', permanent: false });
    expect(deleteNotice('sftp', 'dosya-sftp', 'unknown')?.permanent).toBe(false);
    expect(deleteNotice('s3', 'filen-desktop-s3', 'notSupported')).toBeNull();
    expect(deleteNotice('s3', 'google-cloud-storage', 'notEnabled')).toBeNull();
    expect(deleteNotice('ftps', 'filelu-ftps', 'unknown')).toBeNull();
});

it('knows the service by its host when the profile names no preset', () => {
    const toDosya = { key: 'dialog.deleteToDosyaTrash', permanent: false };
    expect(deleteNotice('s3', 'custom-s3', 'notSupported', 'https://api.dosya.dev/s3')).toEqual(toDosya);
    expect(deleteNotice('sftp', undefined, 'unknown', 'sftp.dosya.dev')).toEqual(toDosya);
    expect(deleteNotice('scp', undefined, 'unknown', 'SFTP.dosya.dev:2222')).toEqual(toDosya);
    expect(deleteNotice('s3', undefined, 'notSupported', 's5lu.com')).toBeNull();
    expect(deleteNotice('ftps', undefined, 'unknown', 'ftp.filelu.com')).toBeNull();
    // A lookalike is another server.
    for (const other of ['notdosya.dev', 'sftp.dosya.dev.example.com', 'files.example.com', '']) {
        expect(deleteNotice('sftp', undefined, 'unknown', other)?.permanent, other).toBe(true);
    }
    expect(deleteNotice('s3', undefined, 'notSupported', 'https://api.dosya.dev.example.com')?.permanent).toBe(true);
});

it('hides versions only where they are known to be missing', () => {
    expect((['yes', 'unknown', 'notEnabled', 'notSupported'] as const).map(versionsOffered)).toEqual([true, true, false, false]);
});

it('is in both remote delete confirmations', () => {
    expect(appSource.match(/\.\.\.remoteDeleteDialog\(/g)?.length).toBe(2);
    expect(appSource).toMatch(/deleteNotice\(\s*liveConnectionParams\.protocol,[\s\S]{0,200}options\?\.endpoint\) \|\| liveConnectionParams\.server/);
});
