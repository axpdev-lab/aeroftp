// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import type { ConnectionParams, FtpSession, ServerProfile } from '../types';
import { resolveUsernameTemplate } from './cryptScope';
import { connectEndpoint, liveProfileScanRoot, sameEndpoint, type ScanCapture } from './legacyStartFolder';
import { usedScanRoot } from './protonPaths';
import { serverHost } from './serverHost';

/**
 * The tab a storage quota read or a used-storage scan is about. The connect,
 * reuse or switch that made the tab live fixes it and hands it over: the
 * render that runs that code still holds the outgoing tab's session and
 * folder, so nothing of the tab is read from there (review on #1712). A scan
 * asked from the status bar takes it from the render that shows the tab.
 */
export interface QuotaTab {
    /** The tab's connection. */
    params: ConnectionParams;
    /** The saved profile id the tab carries, `null` when it carries none. */
    savedServerId: string | null;
    /** The folder the tab stands in. */
    currentPath: string | null;
    /** The folder the tab's own connect opened, and its endpoint. */
    capture: ScanCapture | null;
}

/** The [`QuotaTab`] of a session tab, standing in `currentPath`. */
export const quotaTabOf = (
    tab: Pick<FtpSession, 'savedServerId' | 'connectionParams' | 'remotePath'> & { scanCapture?: ScanCapture | null },
    currentPath: string | null = tab.remotePath,
    params: ConnectionParams = tab.connectionParams,
): QuotaTab => ({
    params,
    savedServerId: tab.savedServerId || tab.connectionParams?.savedServerId || null,
    currentPath,
    capture: tab.scanCapture ?? null,
});

const isWebdav = (protocol: string | null | undefined): boolean =>
    (protocol ?? '').trim().toLowerCase() === 'webdav';

/** The host a server field names, without its scheme, path or port: every
 *  `https://` URL read as the host `https:` before (review on #1712). */
const hostOf = (server: string): string =>
    serverHost(server.replace(/^[a-z][a-z0-9+.-]*:\/\//i, '').split(/[/?#]/)[0]);

/** Whether a WebDAV profile and a WebDAV connection open one URL (scheme,
 *  host, effective port, base path) as one user in one authentication mode. */
const sameWebdavEndpoint = (profile: ServerProfile, live: ConnectionParams): boolean =>
    isWebdav(profile.protocol) && isWebdav(live.protocol)
    && sameEndpoint(connectEndpoint(profile), connectEndpoint(live));

/**
 * Whether `profile` is found by the attributes of the connection `live`
 * alone (no id): same protocol and user, and for WebDAV the same endpoint,
 * else the same host. A candidate, not a binding: the tab does not carry
 * the profile's id.
 */
export const profileMatchesConnection = (profile: ServerProfile, live: ConnectionParams): boolean => {
    if ((profile.protocol || 'ftp') !== (live.protocol || 'ftp') || profile.username !== live.username) return false;
    if (isWebdav(live.protocol)) return sameWebdavEndpoint(profile, live);
    const raw = live.server || '';
    return profile.host === raw || hostOf(profile.host || '') === hostOf(raw);
};

/**
 * Whether a figure read over the connection `live` describes the account of
 * `profile`: a WebDAV one only over the endpoint it names, any other over
 * its own protocol and, when both name one, its own user. Checked on the
 * profile the tab carries and again on the stored profile when the figure
 * is saved, which an edit may have moved meanwhile.
 */
export const profileOwnsConnection = (profile: ServerProfile, live: ConnectionParams): boolean => {
    if (isWebdav(profile.protocol) || isWebdav(live.protocol)) return sameWebdavEndpoint(profile, live);
    if ((profile.protocol || 'ftp') !== (live.protocol || 'ftp')) return false;
    return !profile.username || !live.username || profile.username === live.username;
};

/** The profile a tab's quota is about: the one whose id the tab carries
 *  (`bound`), else the only one its connection matches. `owns` says whether
 *  a figure of the connection may be saved on it. */
export interface QuotaOwner {
    profile?: ServerProfile;
    bound: boolean;
    owns: boolean;
}

export const resolveQuotaOwner = (all: ServerProfile[], tab: QuotaTab): QuotaOwner => {
    const own = tab.savedServerId ? all.find(p => p.id === tab.savedServerId) : undefined;
    if (own) return { profile: own, bound: true, owns: profileOwnsConnection(own, tab.params) };
    const matches = all.filter(p => profileMatchesConnection(p, tab.params));
    if (matches.length !== 1) return { bound: false, owns: false };
    return { profile: matches[0], bound: false, owns: profileOwnsConnection(matches[0], tab.params) };
};

/** The start folder of `profile` as a connect over `live` opens it. */
const profileStartFolder = (profile: ServerProfile, live: ConnectionParams): string => {
    const written = profile.initialPath || '';
    return liveProfileScanRoot(resolveUsernameTemplate(written, live.username) ?? written, profile, live);
};

/** The tab's own capture, when it is about this connection's endpoint. */
const ownCapture = (tab: QuotaTab): ScanCapture | null =>
    tab.capture && sameEndpoint(tab.capture.endpoint, connectEndpoint(tab.params)) ? tab.capture : null;

/**
 * The folder a used-storage scan of `tab` reads. A tab bound to a profile
 * with a start folder scans the folder its own connect opened (its capture),
 * else that start folder; any other tab scans the folder it stands in. A
 * profile found by attributes alone never lends its folders: the tab did not
 * open them.
 */
export const quotaScanRoot = (owner: QuotaOwner, tab: QuotaTab, automatic: boolean): string => {
    const live = tab.params;
    const base = { currentRemotePath: tab.currentPath, automatic, protocol: live.protocol, options: live.options };
    const profile = owner.profile;
    if (!profile || !owner.bound || !profile.initialPath) return usedScanRoot(base);
    return usedScanRoot({ ...base, profileRoot: ownCapture(tab)?.root ?? profileStartFolder(profile, live) });
};

/** Protocols whose connect, given no folder, lands in the login folder the
 *  server picks rather than at `/`. */
const LANDS_IN_LOGIN_FOLDER = new Set(['ftp', 'ftps', 'sftp', 'scp']);

const atSlash = (path: string): string => path.replace(/\/+$/, '') || '/';

/**
 * Whether a recursive scan of `scanRoot` over `tab` measured the used space
 * of `profile`: the profile owns the connection and the scan read the
 * profile's own start folder, resolved as its connect resolves it (the
 * folder a scan of a fresh connect of it would read). A profile with no
 * start folder starts where its connect lands: the login folder the tab's
 * own connect recorded, else `/` on a provider whose namespace starts there.
 * A subfolder's total, or a folder that cannot be shown to be the start, is
 * shown live and never saved as the profile's (review on #1712).
 */
export const scanMeasuresProfileStart = (
    profile: ServerProfile,
    tab: QuotaTab,
    scanRoot: string,
    automatic: boolean,
): boolean => {
    const live = tab.params;
    if (!profileOwnsConnection(profile, live)) return false;
    let start: string | null;
    if (profile.initialPath) {
        start = profileStartFolder(profile, live);
    } else {
        const landed = tab.savedServerId === profile.id ? ownCapture(tab)?.start : undefined;
        start = landed ?? (LANDS_IN_LOGIN_FOLDER.has((live.protocol || 'ftp').toLowerCase()) ? null : '/');
    }
    if (!start) return false;
    const expected = usedScanRoot({ currentRemotePath: start, automatic, protocol: live.protocol, options: live.options, profileRoot: start });
    return atSlash(expected) === atSlash(scanRoot);
};
