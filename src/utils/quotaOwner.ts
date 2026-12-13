// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { findActiveModeGroup } from '../components/providerModeGroups';
import type { ConnectionParams, FtpSession, ServerProfile } from '../types';
import { resolveUsernameTemplate } from './cryptScope';
import { captureIsOf, liveProfileScanRoot, sameDestination, trimTrailingSlashes, type ScanCapture } from './legacyStartFolder';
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

/** Protocols whose destination [`destinationKey`] names in full, so a
 *  candidate found by attributes is compared on it alone. */
const OWN_DESTINATION = new Set(['webdav', 'ftp', 'ftps', 'sftp', 'scp', 's3']);

/**
 * Whether `profile` is found by the attributes of the connection `live`
 * alone (no id): same protocol and user, and the same destination
 * ([`sameDestination`]: a WebDAV URL with its base path, an FTP or SSH host
 * with its effective port, an S3 bucket, endpoint and region), else the same
 * host. A candidate, not a binding: the tab does not carry the profile's id.
 */
export const profileMatchesConnection = (profile: ServerProfile, live: ConnectionParams): boolean => {
    if ((profile.protocol || 'ftp') !== (live.protocol || 'ftp') || profile.username !== live.username) return false;
    if (!sameDestination(profile, live)) return false;
    if (OWN_DESTINATION.has((live.protocol || 'ftp').trim().toLowerCase())) return true;
    const raw = live.server || '';
    return profile.host === raw || hostOf(profile.host || '') === hostOf(raw);
};

/**
 * Whether a figure read over the connection `live` describes the account of
 * `profile`: the same destination ([`sameDestination`]) and, when both name
 * one, the same user. Checked on the profile the tab carries and again on the
 * stored profile when the figure is saved, which an edit may have moved
 * meanwhile.
 */
export const profileOwnsConnection = (profile: ServerProfile, live: ConnectionParams): boolean => {
    if (isWebdav(profile.protocol) || isWebdav(live.protocol)) return sameDestination(profile, live);
    if (profile.username && live.username && profile.username !== live.username) return false;
    return sameDestination(profile, live);
};

/**
 * Whether an account-wide figure read over `live` (a provider's quota API,
 * MEGAcmd's df) is the account of `profile`: the profile owns the
 * connection, or it is another mode of a provider whose modes all address
 * one account (a `sharedCredentials` mode group: Koofr, OpenDrive) under the
 * same non-empty user name, the rule a Quick Connect adopts such a sibling by
 * (#385). Never used for a folder's used: the modes name folders their own way.
 */
export const profileHoldsAccount = (profile: ServerProfile, live: ConnectionParams): boolean => {
    if (profileOwnsConnection(profile, live)) return true;
    if ((profile.protocol || 'ftp') === (live.protocol || 'ftp')) return false;
    const group = findActiveModeGroup(live.providerId, live.protocol);
    return !!group?.sharedCredentials && !!live.username && profile.username === live.username
        && findActiveModeGroup(profile.providerId, profile.protocol)?.id === group.id;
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
    tab.capture && captureIsOf(tab.capture, tab.params) ? tab.capture : null;

/**
 * The folder a used-storage scan of `tab` reads. A tab bound to a profile
 * scans the folder its own connect opened (its capture) when that connect was
 * given a folder, whether or not the saved start still names it; failing
 * that, the profile's start folder, only while the profile owns the
 * connection; any other tab scans the folder it stands in. A profile found
 * by attributes alone never lends its folders: the tab did not open them.
 */
export const quotaScanRoot = (owner: QuotaOwner, tab: QuotaTab, automatic: boolean): string => {
    const live = tab.params;
    const base = { currentRemotePath: tab.currentPath, automatic, protocol: live.protocol, options: live.options };
    const profile = owner.profile;
    if (!profile || !owner.bound) return usedScanRoot(base);
    const capture = ownCapture(tab);
    // A capture without `start` is a connect that was given a folder to open;
    // one with `start` landed where the server put it and opened none.
    const opened = capture && capture.start === undefined ? capture.root : null;
    const root = profile.initialPath
        ? capture?.root ?? (owner.owns ? profileStartFolder(profile, live) : null)
        : opened;
    return usedScanRoot(root ? { ...base, profileRoot: root } : base);
};

/** Protocols whose connect, given no folder, lands in the login folder the
 *  server picks rather than at `/`. */
const LANDS_IN_LOGIN_FOLDER = new Set(['ftp', 'ftps', 'sftp', 'scp']);

const atSlash = (path: string): string => trimTrailingSlashes(path) || '/';

/**
 * Whether a recursive scan of `scanRoot` over `tab` measured the used space
 * of `profile`: the profile owns the connection and the scan read the
 * profile's own start folder, resolved as its connect resolves it (the
 * folder a scan of a fresh connect of it would read). A profile with no
 * start folder starts where its connect lands: the login folder the tab's
 * own connect recorded (a tab of the profile, or one with no id that
 * matches it), else `/` on a provider whose namespace starts there.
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
        // The login folder the tab's own connect landed in, on this endpoint
        // as this user: where a connect of the profile lands too, when the
        // tab is the profile's or, carrying no id, matches it.
        const landsLikeProfile = tab.savedServerId ? tab.savedServerId === profile.id : profileMatchesConnection(profile, live);
        const landed = landsLikeProfile ? ownCapture(tab)?.start : undefined;
        start = landed ?? (LANDS_IN_LOGIN_FOLDER.has((live.protocol || 'ftp').toLowerCase()) ? null : '/');
    }
    if (!start) return false;
    const expected = usedScanRoot({ currentRemotePath: start, automatic, protocol: live.protocol, options: live.options, profileRoot: start });
    return atSlash(expected) === atSlash(scanRoot);
};
