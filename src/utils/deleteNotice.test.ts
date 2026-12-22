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

it('hides versions only where they are known to be missing', () => {
    expect((['yes', 'unknown', 'notEnabled', 'notSupported'] as const).map(versionsOffered)).toEqual([true, true, false, false]);
});

it('is in both remote delete confirmations', () => {
    expect(appSource.match(/\.\.\.remoteDeleteDialog\(/g)?.length).toBe(2);
});
