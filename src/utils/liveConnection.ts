// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import type { ConnectionParams } from '../types';
import { sendsSessionToken } from './connectionSecurity';
import { locationRefusal, savedLocationProblem } from './syncNavigationPath';

/** The part of a session tab this resolution reads. */
export interface LiveConnectionSession {
    id: string;
    connectionParams?: ConnectionParams;
}

/**
 * The parameters of the connection on screen.
 *
 * App.tsx keeps two kinds of connection params. The global `connectionParams`
 * state is the connection FORM: a connect from a saved profile resets it to
 * empty for the next "Add New Server", the servers screen can be opened over a
 * live session (command palette, Edit) and fill it with another profile, and
 * it is never cleared on a tab switch back to the same session. Each session
 * tab keeps its own `connectionParams`, copied at connect, and those are the
 * facts of the live connection.
 *
 * So when a session is active, its params are the answer, as a whole: no
 * field falls back to the form, because a field the session lacks (an OAuth
 * server, a preset-less provider id) is a fact about that connection, while
 * the form's value for it belongs to some other connection. Only without an
 * active session (before the first connect, during a connect from the
 * servers screen, the AeroCloud tab, which has no session of its own) is the
 * form what the app is connected with or about to connect with.
 */
export function resolveLiveConnectionParams(
    sessions: ReadonlyArray<LiveConnectionSession>,
    activeSessionId: string | null | undefined,
    formParams: ConnectionParams,
): ConnectionParams {
    if (activeSessionId) {
        const active = sessions.find(session => session.id === activeSessionId);
        if (active?.connectionParams) return active.connectionParams;
    }
    return formParams;
}

/**
 * The saved profile the live connection was opened from, or null when it was
 * opened without one (a quick connect). A sync history records this id
 * (Requested 79), so nothing else may stand in for it: a host name or a
 * session id would name a profile that does not exist, which a later sync of
 * the same profile reads as another profile's history and a Proton Drive mode
 * switch never moves.
 */
export function savedProfileIdOf(
    live: ConnectionParams,
    session?: { savedServerId?: string | null } | null,
): string | null {
    return live.savedServerId || session?.savedServerId || null;
}

/**
 * Option keys that do not choose what a connection reaches: secrets and
 * one-shot codes (the account is named elsewhere), values the app records
 * after a connect (expiry, observed auth version, discovered node), and
 * preferences for uploads or display. Every other option is compared, so a
 * key added later counts as part of the target until it is listed here: the
 * cost of a wrong "different" is one reconnect, of a wrong "same" a sync on
 * another bucket.
 */
const OPTIONS_OUTSIDE_THE_TARGET: ReadonlySet<string> = new Set([
    'sessionToken', 'roleMfaTokenCode', 'roleMfaSerial', 'two_factor_code', 'key_passphrase',
    'clientSecret', 'accessKey', 'sasToken', 'apiKey', 'filen_api_key', 'totp_secret',
    'session_expires_at', 'githubTokenExpiresAt', 'filen_auth_version',
    'infinicloudNode', 'infinicloudCapacityGb', 'infinicloudIntroduceCode',
    'save_session', 'logout_on_disconnect', 'timeout', 'manualTotalBytes', 'autoScanUsedOnConnect',
    'storage_class', 'sse_mode', 'sse_kms_key_id', 'opendriveDefaultPrivacy',
    'roleSessionName', 'roleDurationSeconds', 'peerDriveName',
]);

const isAbsent = (value: unknown) => value === undefined || value === null || value === '';

/** `server` without a `:port` suffix that repeats `port`, so `host:2222` with port 2222 reads as `host`. */
function hostOf(params: ConnectionParams): string {
    const server = params.server || '';
    const suffix = params.port ? `:${params.port}` : null;
    return suffix && server.endsWith(suffix) ? server.slice(0, -suffix.length) : server;
}

/**
 * The target of a connection as one string: equal for two connections exactly
 * when {@link isSameConnection} holds, so a cache of what a server holds can
 * key on it (a folder's size, say) and never serve one bucket, branch, drive
 * or port the figure of another. Credentials and session settings are left
 * out, as there.
 */
export function connectionTargetKey(params: ConnectionParams): string {
    const options = (params.options ?? {}) as Record<string, unknown>;
    const target = Object.keys(options)
        .filter(key => !OPTIONS_OUTSIDE_THE_TARGET.has(key) && !isAbsent(options[key]))
        .sort()
        .map(key => [key, options[key]]);
    return JSON.stringify([params.protocol || '', hostOf(params), params.port ?? null, params.username || '', target]);
}

const connectionNumbers = new WeakMap<ConnectionParams, number>();
let lastConnectionNumber = 0;

/**
 * A number for one connection as opened, to key what that connection read (a
 * folder's size) where the target alone is not enough. Two accounts on one
 * server can differ only in a credential, which {@link connectionTargetKey}
 * leaves out: FileLu's API key is the password, and an OAuth token is not in
 * the params at all. A session tab keeps the params object copied at its
 * connect for as long as the tab lasts: updates of the tab spread it
 * unchanged, and switching back to the tab, which logs in again, restores the
 * same object. A connect copies a new one, as does a change of what the tab
 * reaches (a GitHub branch). So one number per object is one number per
 * tab's connection: a new connect, of the same profile too, starts afresh,
 * and a tab switched back to keeps what it read, as it keeps its listing.
 */
export function connectionNumberOf(params: ConnectionParams): number {
    let number = connectionNumbers.get(params);
    if (number === undefined) {
        number = ++lastConnectionNumber;
        connectionNumbers.set(params, number);
    }
    return number;
}

/**
 * Whether the live connection reaches what `target` describes: the same
 * protocol, host, port and account, and the same value for every option that
 * chooses the storage (bucket, region, endpoint, container, branch, ...).
 * Absent, null and empty values are the same absence. Which saved profile
 * opened either side does not matter: two profiles can name one target, and
 * one profile edited after its connect names another.
 */
export function isSameConnection(live: ConnectionParams, target: ConnectionParams): boolean {
    if ((live.protocol || '') !== (target.protocol || '')) return false;
    if (hostOf(live) !== hostOf(target)) return false;
    if ((live.port ?? null) !== (target.port ?? null)) return false;
    if ((live.username || '') !== (target.username || '')) return false;
    const liveOptions = (live.options ?? {}) as Record<string, unknown>;
    const targetOptions = (target.options ?? {}) as Record<string, unknown>;
    const keys = new Set([...Object.keys(liveOptions), ...Object.keys(targetOptions)]);
    for (const key of keys) {
        if (OPTIONS_OUTSIDE_THE_TARGET.has(key)) continue;
        const a = liveOptions[key];
        const b = targetOptions[key];
        if (isAbsent(a) && isAbsent(b)) continue;
        if (JSON.stringify(a) !== JSON.stringify(b)) return false;
    }
    return true;
}

/**
 * The saved profile the connection on screen was made with: the active
 * session's, else the form's (the AeroCloud tab has no session of its own).
 * A session that names none has none: the form's id can belong to an earlier
 * connect, as in `resolveLiveConnectionParams`.
 */
export function liveSavedServerId(
    sessions: ReadonlyArray<LiveConnectionSession & { savedServerId?: string }>,
    activeSessionId: string | null | undefined,
    formParams: ConnectionParams,
): string | null {
    if (activeSessionId) {
        const active = sessions.find(session => session.id === activeSessionId);
        return active?.savedServerId || active?.connectionParams?.savedServerId || null;
    }
    return formParams.savedServerId || null;
}

/**
 * Whether the connection on screen is the one AeroCloud syncs with: the same
 * saved profile, by id. A path or a display name says nothing about the
 * server, and an unknown id on either side is not a match.
 */
export const isAeroCloudConnection = (liveId: string | null | undefined, cloudProfileId: string | null | undefined): boolean =>
    !!liveId && !!cloudProfileId && liveId === cloudProfileId;

/**
 * The saved profile an AeroCloud config names, as the backend's
 * `select_aerocloud_profile` selects it: by its id when the config carries
 * one (an id that matches nothing selects nothing, never a homonym), else by
 * exact name, else by the name taken as an id.
 */
export function selectAeroCloudProfile<P extends { id: string; name: string }>(
    profiles: ReadonlyArray<P>,
    profileId: string | null | undefined,
    profileName: string,
): P | undefined {
    const id = profileId?.trim();
    if (id) return profiles.find(p => p.id === id);
    return profiles.find(p => p.name === profileName) ?? profiles.find(p => p.id === profileName);
}


/**
 * Open the AeroCloud remote folder and return it as the session lists it.
 * A `~/...` or relative folder saved before the first sync placed it is
 * placed under the login folder first (`place`), and the folder comes back
 * as the server reports it (a symlinked home lists `/usr/home/u/docs` for a
 * saved `/home/u/docs`): Navigation Sync, the sync badges and the share link
 * compare that form with the listing paths.
 *
 * When `place` cannot place it (null), a connect that opened the folder
 * (`connectOpenedIt`: a provider connect, which takes it as its starting
 * folder) lists the folder it stands in. Listed again as given, `docs` was
 * resolved from there and named `docs/docs`. A connect that opened no folder
 * (FTP's `connect_ftp`) lists it as given, from the login folder. A saved
 * folder with a `..` step or a NUL (`savedLocationProblem`) is refused before
 * anything is listed, named as written; a `.` or empty step is listed as
 * saved. An open that no longer owns the session (`ownsTheSession`: a tab
 * switch, another connect or a newer listing took the panel while the
 * placement or the listing was awaited) stops as a cancelled listing: it lists nothing on the new
 * connection and hands nothing back for the AeroCloud state.
 */
export async function openAeroCloudFolder(
    remoteFolder: string,
    connectOpenedIt: boolean,
    place: (folder: string) => Promise<string | null>,
    navigate: (folder: string) => Promise<string>,
    ownsTheSession: () => boolean = () => true,
): Promise<string> {
    const problem = savedLocationProblem(remoteFolder);
    if (problem) throw new Error(locationRefusal('AeroCloud remote folder', problem));
    const placed = await place(remoteFolder);
    if (!ownsTheSession()) throw new Error(AEROCLOUD_OPEN_SUPERSEDED);
    const listed = await navigate(placed ?? (connectOpenedIt ? '' : remoteFolder));
    if (!ownsTheSession()) throw new Error(AEROCLOUD_OPEN_SUPERSEDED);
    return listed;
}

/**
 * The parameters of the AeroCloud tab on the connection `live` that it keeps:
 * AeroCloud's own (`cloud`, its saved profile), with what the live login
 * alone knows. A typed login stays the credential, since the profile's empty
 * saved password would let a queued write bound to the saved account run on
 * the typed one; a login with the saved credential is the one `cloud` names.
 * The flag and the profile's target always come from the same side.
 * Whether a session token is sent is the live login's too, whatever the
 * profile keeps.
 */
export function reusedForAeroCloud(live: ConnectionParams, cloud: ConnectionParams): ConnectionParams {
    return {
        ...cloud,
        ...(live.useSavedCredential === true
            ? {}
            : { password: live.password || '', useSavedCredential: live.useSavedCredential, profileTarget: live.profileTarget }),
        sendsSessionToken: sendsSessionToken(live),
    };
}

/** A cancelled listing, as the app's `isListingCancelled` reads it. */
export const AEROCLOUD_OPEN_SUPERSEDED = 'LISTING_CANCELLED: the AeroCloud folder open no longer owns the session';

/**
 * Whether the AeroCloud tab may keep the connection on screen instead of
 * connecting again, past the same target (`isSameConnection`): made with the
 * saved profile AeroCloud is pinned to (two profiles with the same target
 * parameters are two accounts to the backend, and the share link follows
 * the connected one), and a saved folder that names its place on its own.
 * A relative or empty folder means "from where the connect starts", which a
 * session that has moved since no longer is: `docs` from `/home/u/other`
 * is another folder. Those connect again.
 */
export function mayReuseForAeroCloud(
    liveProfileId: string | null,
    cloudProfileId: string | null | undefined,
    remoteFolder: string,
): boolean {
    if (cloudProfileId && liveProfileId !== cloudProfileId) return false;
    return remoteFolder.startsWith('/');
}
