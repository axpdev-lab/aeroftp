// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { isSshProtocol } from '../types';
import { isWithinCryptScope, normCryptScope } from './cryptScope';
import { profileStartAndScope, providerRootsAtInitialPath } from './legacyStartFolder';

/**
 * Whether `error` says that the folder asked for does not open and may be
 * gone: it is not there, or an FTP server refused it without saying why, as
 * vsftpd does for a missing folder. A folder that is denied, a lost network, a
 * refused login or a server fault is not: a tab must not leave its folder for
 * those. Only the beginning is read, because a path can contain error text.
 */
export const isFolderGone = (error: unknown): boolean =>
    /^(?:(?:failed to (?:list files|change directory|reconnect)(?: after reconnect)?|connection failed): )*(?:path not found: |invalid path: (?!FTP status 550: access to the folder is denied))/i.test(String((error as { message?: unknown })?.message ?? error ?? ''));

/** The start folder a tab goes back to: the saved profile's as it is now, else the one the tab was opened with. */
export const tabStartFolder = (
    profile: Parameters<typeof profileStartAndScope>[0] | undefined,
    openedWith: string | undefined,
): string | null => (profile ? profileStartAndScope(profile).start : openedWith) || null;

/**
 * The folder a reconnect of a tab opens. Inside an encrypted overlay the
 * tab's path is a decrypted one the server does not have, so the connection
 * opens the overlay's own folder and the overlay enters the tab's folder once
 * it is applied. A provider that roots its paths at the folder it opens
 * (WebDAV) opens the start folder there, as the first connect did.
 */
export const tabConnectFolder = (
    tab: { remotePath: string; cryptOverlay?: { remoteScope?: string } | null },
    protocol: string | undefined,
    start: string | null,
): string | null => {
    const scope = tab.cryptOverlay?.remoteScope ?? '';
    if (!tab.cryptOverlay || !isWithinCryptScope(scope, tab.remotePath || scope || '/')) return tab.remotePath || null;
    return providerRootsAtInitialPath(protocol) ? start : normCryptScope(scope) || null;
};

/** `start` as a change of folder on a session already open, which may stand in the folder that is gone. */
export const startFolderToEnter = (start: string | null, protocol: string | undefined, login?: string): string => {
    if ((protocol === 'ftp' || protocol === 'ftps') && !start?.startsWith('/')) {
        // A server that does not tell its login folder, or tells it as a Windows path.
        if (!login?.startsWith('/')) {
            if (start) throw new Error('FTP login folder unavailable');
            return '/';
        }
        const rest = (start || '').replace(/^~(?:\/|$)/, '');
        return rest ? `${login.replace(/\/+$/, '')}/${rest}` : login;
    }
    if (isSshProtocol(protocol)) {
        if (!start) return '~';
        return /^[/~]/.test(start) ? start : `~/${start}`;
    }
    return !start ? '/' : start.startsWith('/') ? start : `/${start}`;
};
