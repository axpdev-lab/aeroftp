// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { isWindowsLocalPath } from './localPath';

/**
 * A saved local folder as this computer can open it, or `null` when it cannot
 * be a folder here. Profiles and settings travel between computers (backup,
 * import), and `/home/me` is no absolute path on Windows: `get_local_files`
 * answers "Path must be absolute", which tells the user nothing. The home
 * folder says which system this is. A bare `D:` is the folder a program last
 * used on that drive, so the drive's root is meant.
 */
export function localFolderHere(path: string, home: string): string | null {
    if (!isWindowsLocalPath(home)) return path.startsWith('/') ? path : null;
    if (/^[A-Za-z]:$/.test(path)) return `${path}/`;
    return /^(?:[A-Za-z]:[\\/]|[\\/]{2}[^\\/])/.test(path) ? path : null;
}

/** The root to show when not even the home folder can be listed. A home on a
 *  server (`\\server\homes\me`) has the share as its root. */
export function localRootOf(home: string): string {
    const drive = /^[A-Za-z]:/.exec(home);
    if (drive) return `${drive[0]}/`;
    if (!isWindowsLocalPath(home)) return '/';
    return /^[\\/]{2}[^\\/]+[\\/][^\\/]+/.exec(home)?.[0] ?? home;
}

/** The folder that stands for the home folder when the system names none: `/`
 *  is no absolute path on Windows. */
export const systemRoot = (platform: string = navigator.platform): string =>
    platform.startsWith('Win') ? 'C:/' : '/';
