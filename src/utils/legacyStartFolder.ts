import type { ServerProfile } from '../types';
import { CONNECT_CANCELLED_MARKER, isConnectCancelledError } from './connectCancel';
import { loadedOptionOn, loadedWebdavScheme } from './profileSecurity';
import { expandUsernameInPath } from './usernameTemplate';

/** The value without its trailing slashes, by a backward scan (a regex anchored at the end rescans a long slash run from each start position on some engines). */
const trimTrailingSlashes = (value: string): string => {
    let end = value.length;
    while (end > 0 && value[end - 1] === '/') end--;
    return value.slice(0, end);
};

/** Hosted Nextcloud presets whose WebDAV root profiles saved as start folder. */
const NEXTCLOUD_ROOT_PRESETS: ReadonlySet<string> = new Set([
    'tabdigital',
    'tabdigital-webdav',
    'felicloud',
    'felicloud-webdav',
    'murena',
    'nextcloud',
]);

/**
 * Whether `path` repeats the Nextcloud WebDAV root of a hosted Nextcloud
 * preset (`/remote.php/dav/files/<user>`), which is the root: profiles saved
 * while the Felicloud, TAB.DIGITAL (and briefly Murena) presets still carried
 * a `basePath` kept it both in the host URL and in the start folder, and the
 * provider joined them into a doubled URL.
 */
const isLegacyNextcloudRoot = (
    path: string,
    providerId: string | null | undefined,
    username: string | null | undefined,
): boolean => {
    if (!NEXTCLOUD_ROOT_PRESETS.has(providerId || '')) return false;
    // Blank is read trimmed; the path is compared with the username as stored.
    const user = username || '';
    return !!user.trim() && trimTrailingSlashes(path) === `/remote.php/dav/files/${user}`;
};

/** The path of a server URL (`https://dav.jianguoyun.com/dav` gives `/dav`), '' when it has none. */
const serverUrlPath = (host: string | null | undefined): string => {
    const raw = (host || '').trim();
    const scheme = raw.indexOf('://');
    const afterScheme = scheme !== -1 && !/[/?#]/.test(raw.slice(0, scheme)) ? raw.slice(scheme + 3) : raw;
    const start = afterScheme.indexOf('/');
    const path = start === -1 ? '' : afterScheme.slice(start);
    const end = path.search(/[?#]/);
    return end === -1 ? path : path.slice(0, end);
};

/**
 * A Jianguoyun start folder `/dav` under a server URL that already ends in
 * `/dav`: the old preset carried `/dav/` both as the server path and as the
 * start folder, so such a profile asks for `/dav/dav/`, a folder the account
 * does not have. It is the root. A profile that keeps its written start
 * folder (`keepWritten`: an encrypted folder is bound, or the server said
 * the account has a real `dav` folder) keeps it as written, so it goes on
 * writing where it wrote before; `/dav/projects`, or `/dav` under a server
 * URL without that path, is a folder of its own. Mirrors
 * `is_legacy_jianguoyun_dav` in profile_loader.rs.
 */
const isLegacyJianguoyunDav = (
    path: string,
    providerId: string | null | undefined,
    host: string | null | undefined,
    keepWritten: boolean,
): boolean => !keepWritten
    && providerId === 'jianguoyun'
    && trimTrailingSlashes(path) === '/dav'
    && trimTrailingSlashes(serverUrlPath(host)).endsWith('/dav');

/** Where a saved profile opens and where its crypt overlay is bound. */
export interface StartAndScope {
    /**
     * The folder the connection opens. `null` when the start folder is a
     * legacy root read as the root, so the WebDAV auto-detect drives as it
     * does for a freshly saved profile; an unset start folder comes back as
     * it came.
     */
    start: string | null;
    /** The folder the crypt overlay is bound to: '' when the profile names neither. */
    scope: string;
}

/**
 * The start folder of a profile and the folder its crypt overlay is bound to,
 * from one rule, so the two never name one folder in two spellings. Both
 * folders come with `{username}` already filled. The hosted Nextcloud WebDAV
 * root is read as the root whichever field names it: the profile form pins
 * the overlay folder to the start folder when it saves (#369), so the same
 * root also arrives as `remoteScope`. The scope is `remoteScope` when the
 * binding names one, else the start folder.
 *
 * Mirrors `start_and_scope` in `src-tauri/src/profile_loader.rs`, which the
 * CLI, MCP and AeroCloud use; both run `src/shared/start-and-scope-cases.json`.
 * A Jianguoyun `/dav` that the server URL already names is the root too,
 * unless the profile keeps its written start folder (`keepWritten`,
 * isLegacyJianguoyunDav); any other folder is kept as written. `host` is the
 * profile's server URL.
 */
export const startAndScope = (
    initialPath: string | null | undefined,
    remoteScope: string | null | undefined,
    providerId: string | null | undefined,
    username: string | null | undefined,
    host: string | null | undefined,
    keepWritten: boolean,
): StartAndScope => {
    const isRoot = (path: string) => isLegacyNextcloudRoot(path, providerId, username)
        || isLegacyJianguoyunDav(path, providerId, host, keepWritten);
    const startIsRoot = !!initialPath && isRoot(initialPath);
    const start = startIsRoot ? null : initialPath ?? null;
    const scope = remoteScope
        ? (isRoot(remoteScope) ? '/' : remoteScope)
        : (startIsRoot ? '/' : initialPath || '');
    return { start, scope };
};

/**
 * Whether a saved profile keeps its written start folder: an encrypted
 * folder is bound, or the server said the account has a real `dav` folder
 * (`jianguoyunDavFolder === 'present'`). Mirrors
 * `jianguoyun_dav_folder::keeps_written_start`.
 */
export const profileKeepsWrittenStart = (
    profile: Pick<ServerProfile, 'aeroCryptOverlay'> & Partial<Pick<ServerProfile, 'jianguoyunDavFolder'>>,
): boolean => !!profile.aeroCryptOverlay?.enabled || profile.jianguoyunDavFolder === 'present';

/**
 * The keep-written answer a connect uses for a saved profile: an enabled
 * binding always keeps the folder; a certain probe answer wins over the
 * stored `jianguoyunDavFolder` field, so a connect whose record failed still
 * opens where the server said; with no answer (`null`) the stored field
 * decides, as before.
 */
export const keepWrittenForConnect = (
    answer: boolean | null,
    profile: Pick<ServerProfile, 'aeroCryptOverlay'> & Partial<Pick<ServerProfile, 'jianguoyunDavFolder'>>,
): boolean => !!profile.aeroCryptOverlay?.enabled
    || (answer ?? profile.jianguoyunDavFolder === 'present');

export interface SavedKeepWrittenDeps {
    /**
     * The one-time Jianguoyun `dav` probe for the saved profile: resolves the
     * certain answer (`true`/`false`) or `null` when there is none. A rejected
     * promise that is not a connect cancellation also reads as `null`.
     */
    settle: (savedServerId: string) => Promise<boolean | null>;
    /** The saved profile list, or a rejection when it cannot be read. */
    loadProfiles: () => Promise<readonly ServerProfile[]>;
    /**
     * The endpoint this connect opens ([`connectEndpoint`]). The answer
     * stored in the profile is read only when the profile names this same
     * endpoint: a Quick Connect form edited to another server path or port
     * gets no stored answer about another endpoint, as the probe gives it
     * none (`SettleEndpoint` in Rust).
     */
    endpoint: ConnectEndpoint;
    /** How long to wait for `settle` before reading it as unknown
     *  (default [`SETTLE_WAIT_LIMIT_MS`]). */
    settleWaitMs?: number;
    /**
     * The account the connect belongs to: `before` is
     * `accountChangeGeneration()` taken when the connect started, `now`
     * reads it again. The settle and the profile list are the active
     * account's, so a switch or lock since the connect started (or still
     * running when it started, an odd generation) would pair the other
     * account's profile, answer and encrypted-folder binding with this
     * connect's own parameters: the connect is cancelled instead.
     */
    account: { before: number; now: () => number };
}

/**
 * The longest a saved connect waits for the `dav` settle command, a backstop
 * twice the backend's own limit (`user_partitions::SETTLE_WAIT`, 15 s): only
 * a command that never answers reaches it.
 */
export const SETTLE_WAIT_LIMIT_MS = 30_000;

/**
 * The endpoint a Jianguoyun `dav` answer is about, as a connect's parameters
 * or a saved profile give it: server URL, port, the WebDAV scheme the connect
 * uses (`webdavScheme` under every spelling the loader reads) and user name.
 * The GUI sends it to the settle command as `expectedEndpoint`, where Rust
 * compares it ([`endpointUrl`]'s twin `jianguoyun_dav_folder::endpoint_url`).
 */
export interface ConnectEndpoint {
    host: string | null;
    port: number | null;
    scheme: string | null;
    username: string | null;
    /** Whether the connect skips authentication (the WebDAV `anonymous`
     *  option): an anonymous session can see another tree than the account's,
     *  so an answer recorded in the other mode is not about it (review on
     *  #1712, M08). Sent to Rust as `SettleEndpoint::anonymous`. */
    anonymous?: boolean;
}

/** The [`ConnectEndpoint`] of a connect's parameters or of a saved profile. */
export const connectEndpoint = (
    source: {
        server?: string | null;
        host?: string | null;
        port?: number | null;
        username?: string | null;
        options?: object | null;
    },
): ConnectEndpoint => ({
    host: source.server ?? source.host ?? null,
    port: source.port ?? null,
    scheme: loadedWebdavScheme(source.options) ?? null,
    username: source.username ?? null,
    // As the loader and the provider read the option: `true` or `"true"`,
    // under every spelling (review on #1712, D4).
    anonymous: loadedOptionOn(source.options, 'anonymous'),
});

/**
 * The authority without its port when the port is the scheme's default
 * (`:443` on `https`, `:80` on `http`), as `without_default_port` in Rust:
 * the connection opens the same URL with or without it, so the canonical
 * form drops it. Any other port, and every port of another scheme, stays.
 */
const withoutDefaultPort = (authority: string, scheme: string): string => {
    const dflt = scheme === 'http' ? 80 : scheme === 'https' ? 443 : null;
    if (dflt === null) return authority;
    const at = authority.lastIndexOf('@') + 1;
    const prefix = authority.slice(0, at);
    const hostport = authority.slice(at);
    let colon = -1;
    if (hostport.startsWith('[')) {
        const close = hostport.indexOf(']');
        if (close >= 0 && hostport[close + 1] === ':') colon = close + 1;
    } else {
        colon = hostport.lastIndexOf(':');
    }
    if (colon < 0) return authority;
    const port = hostport.slice(colon + 1);
    if (/^\d+$/.test(port) && Number(port) === dflt) {
        return prefix + hostport.slice(0, colon);
    }
    return authority;
};

/**
 * The URL a WebDAV connection to `endpoint` opens, in one canonical
 * spelling; mirrors `jianguoyun_dav_folder::endpoint_url` in Rust. A server
 * URL with a scheme names its own scheme (`webdav`/`dav` read as `http`,
 * `webdavs`/`davs` as `https`) and port, and the separate fields are
 * ignored; one without takes the scheme field (`http` or `https`, else the
 * scheme the WebDAV provider resolves: `https` for 443, `http` for 80, and
 * for any other port `http` on a local or Filen host, `https` otherwise,
 * [`isLocalOrFilenHost`]) and the port field, missing or zero being 443. The scheme and the
 * host name are folded to lower case; a user name, path or query around them
 * stays as written. A port equal to the resolved scheme's default is not
 * spelled out, so `https://host/dav`, `https://host:443/dav` and a bare
 * `host/dav` on port 443 with `https` are one endpoint; `:8443` stays
 * distinct.
 */
/** Whether the private IPv4 or loopback address `ip` (dotted, as WHATWG `URL` prints it) is local: loopback, RFC 1918 or link-local, as Rust `Ipv4Addr` reads it. */
const isPrivateIpv4 = (ip: string): boolean => {
    const parts = ip.split('.').map(Number);
    if (parts.length !== 4 || parts.some((part) => !Number.isInteger(part) || part < 0 || part > 255)) return false;
    const [a, b] = parts;
    return a === 127 || a === 10 || (a === 172 && b >= 16 && b <= 31) || (a === 192 && b === 168) || (a === 169 && b === 254);
};

/**
 * The WebDAV provider's choice of plain HTTP for a schemeless host on a
 * non-default port (`WebDavConfig::is_local_or_filen_host` with
 * `util::endpoint::endpoint_host` and `host_is_private_ip` in Rust): the
 * host the request reaches, parsed by the WHATWG URL parser as the `url`
 * crate does, is `localhost`, under `.localhost` or `.local`, a Filen local
 * bridge, a loopback, private or link-local IPv4 address, or the IPv6
 * loopback. A host that only looks local in its text (`10.example.com`,
 * `evil.com?.local`) is not.
 */
export const isLocalOrFilenHost = (host: string): boolean => {
    const trimmed = host.trim();
    if (!trimmed) return false;
    let name: string;
    try {
        name = new URL(trimmed.includes('://') ? trimmed : `http://${trimmed}`).hostname.toLowerCase();
    } catch {
        return false;
    }
    if (name === '[::1]') return true;
    return name === 'localhost'
        || name.endsWith('.localhost')
        || name.endsWith('.local')
        || name === 'local.webdav.filen.io'
        || name === 'local.s3.filen.io'
        || isPrivateIpv4(name);
};

/** The port written inside an authority (`[user@]host:port`), split off as
 *  `split_authority_port` does in Rust: only an all-digit port after the last
 *  colon of a name or after a bracketed IPv6 literal. */
const splitAuthorityPort = (authority: string): [string, number | null] => {
    const at = authority.lastIndexOf('@') + 1;
    const prefix = authority.slice(0, at);
    const hostport = authority.slice(at);
    let colon = -1;
    if (hostport.startsWith('[')) {
        const close = hostport.indexOf(']');
        if (close >= 0 && hostport[close + 1] === ':') colon = close + 1;
    } else {
        colon = hostport.lastIndexOf(':');
    }
    if (colon < 0) return [authority, null];
    const portText = hostport.slice(colon + 1);
    const bare = hostport.slice(0, colon);
    if (!/^[0-9]+$/.test(portText) || (bare.includes(':') && !bare.startsWith('['))) return [authority, null];
    return [prefix + bare, Number(portText)];
};

export const endpointUrl = (endpoint: ConnectEndpoint): string | null => {
    if (endpoint.host === null) return null;
    const host = endpoint.host.trim();
    // The path loses its trailing slashes, as the WebDAV builder trims them
    // (`/dav` and `/dav/` open one collection); a query or fragment stays.
    const split = (rest: string): [string, string] => {
        const found = rest.search(/[/?#]/);
        const end = found < 0 ? rest.length : found;
        const authority = rest.slice(0, end);
        const nameStart = authority.lastIndexOf('@') + 1;
        const path = rest.slice(end);
        const tailAt = path.search(/[?#]/);
        const tail = tailAt < 0 ? path.length : tailAt;
        // A backward scan, not an end-anchored regex: a long slash run in an
        // imported host is a single pass here, and an interior run is kept.
        const trimmed = trimTrailingSlashes(path.slice(0, tail)) + path.slice(tail);
        return [authority.slice(0, nameStart) + authority.slice(nameStart).toLowerCase(), trimmed];
    };
    const schemeAt = host.indexOf('://');
    if (schemeAt >= 0) {
        const written = host.slice(0, schemeAt).toLowerCase();
        const scheme = ['http', 'webdav', 'dav'].includes(written)
            ? 'http'
            : ['https', 'webdavs', 'davs'].includes(written)
                ? 'https'
                : written;
        const [authority, path] = split(host.slice(schemeAt + 3));
        return `${scheme}://${withoutDefaultPort(authority, scheme)}${path}`;
    }
    // A port written inside the authority wins over the port field, as the
    // connection reads the pair (`parse_server_field` in Rust): the field is
    // only embedded when the host carries no port of its own, so
    // `host:8443/dav` with the field 8443 is one port, not two.
    const [writtenAuthority, writtenPath] = split(host);
    const [authority, embeddedPort] = splitAuthorityPort(writtenAuthority);
    const port = embeddedPort ?? (endpoint.port || 443);
    const chosen = endpoint.scheme?.toLowerCase();
    const scheme = chosen === 'http' || chosen === 'https'
        ? chosen
        : port === 443 ? 'https' : port === 80 ? 'http' : isLocalOrFilenHost(host) ? 'http' : 'https';
    const portSuffix = (scheme === 'https' && port === 443) || (scheme === 'http' && port === 80)
        ? ''
        : `:${port}`;
    return `${scheme}://${authority}${portSuffix}${writtenPath}`;
};

/** Whether two endpoints open the same URL as the same user, in the same
 *  authentication mode. */
export const sameEndpoint = (a: ConnectEndpoint, b: ConnectEndpoint): boolean =>
    endpointUrl(a) === endpointUrl(b) && a.username === b.username && !!a.anonymous === !!b.anonymous;

/**
 * The keep-written answer for a saved-profile connect: the server is asked
 * once first (its certain answer is recorded and also returned, so it is used
 * even when the record failed), then the profile list is read and
 * [`keepWrittenForConnect`] combines the fresh answer with the stored one. A
 * list that cannot be read keeps the folder as the profile wrote it, whatever
 * the answer: a binding enabled after the probe read its profile cannot be
 * ruled out without the list. A profile no longer in the list follows a
 * certain answer (it came from a profile the probe rule matched) and keeps
 * nothing without one. A cancelled settle propagates: the connect must not go
 * on.
 */
export const resolveSavedKeepWritten = async (
    savedServerId: string | undefined,
    deps: SavedKeepWrittenDeps,
): Promise<boolean> => {
    if (!savedServerId) return false;
    // The backend ends its own wait well before this limit (`SETTLE_WAIT`);
    // past it the command never answered (a stranded IPC call), so the
    // answer is unknown and the connect goes on instead of hanging.
    let timer: ReturnType<typeof setTimeout> | undefined;
    const limit = new Promise<null>((resolve) => {
        timer = setTimeout(() => resolve(null), deps.settleWaitMs ?? SETTLE_WAIT_LIMIT_MS);
    });
    const answer = await Promise.race([deps.settle(savedServerId), limit])
        .catch((error: unknown) => {
            if (isConnectCancelledError(error)) throw error;
            return null;
        })
        .finally(() => clearTimeout(timer));
    const profiles = await deps.loadProfiles().catch(() => null);
    if (deps.account.before % 2 !== 0 || deps.account.now() !== deps.account.before) {
        throw new Error(CONNECT_CANCELLED_MARKER);
    }
    const profile = profiles?.find((p) => p.id === savedServerId);
    if (profile) {
        const stored = sameEndpoint(connectEndpoint(profile), deps.endpoint);
        return keepWrittenForConnect(answer, stored ? profile : { aeroCryptOverlay: profile.aeroCryptOverlay });
    }
    // Unreadable list: the folder as written, as an enabled binding cannot
    // be ruled out. A profile gone from a readable list: the certain answer.
    if (!profiles) return true;
    return answer ?? false;
};

/**
 * [`startAndScope`] of a saved profile: its `initialPath` and its binding's
 * `remoteScope`, each with the `{username}` template filled with the user
 * name as stored (left as written when the name cannot fill it).
 */
export const profileStartAndScope = (
    profile: Pick<ServerProfile, 'aeroCryptOverlay' | 'initialPath' | 'username' | 'providerId'> & Partial<Pick<ServerProfile, 'host' | 'jianguoyunDavFolder'>>,
): StartAndScope => {
    // As `resolveUsernameTemplate` fills it (imported from there, this
    // module would import cryptScope.ts, which imports this one).
    const filled = (path: string | null | undefined) => (path ? expandUsernameInPath(path, profile.username) : path);
    return startAndScope(
        filled(profile.initialPath),
        filled(profile.aeroCryptOverlay?.remoteScope),
        profile.providerId,
        profile.username,
        profile.host,
        profileKeepsWrittenStart(profile),
    );
};

/**
 * [`profileKeepsWrittenStart`] of a saved profile for a connection to
 * `endpoint`: its stored `jianguoyunDavFolder` answer is read only when the
 * profile names that endpoint ([`sameEndpoint`]), as the connect reads it
 * ([`resolveSavedKeepWritten`]); an enabled binding keeps the folder
 * whatever the endpoint.
 */
export const profileKeepsWrittenStartAt = (
    profile: Pick<ServerProfile, 'aeroCryptOverlay'> & Partial<Pick<ServerProfile, 'jianguoyunDavFolder' | 'host' | 'port' | 'username' | 'options'>>,
    endpoint: ConnectEndpoint,
): boolean => profileKeepsWrittenStart(
    sameEndpoint(connectEndpoint(profile), endpoint) ? profile : { aeroCryptOverlay: profile.aeroCryptOverlay },
);

/**
 * The folder a used-storage scan of a saved profile starts at: the start
 * folder the connection opens, `/` when that is the root.
 */
export const profileScanRoot = (
    resolvedInitialPath: string,
    providerId: string | null | undefined,
    username: string | null | undefined,
    host: string | null | undefined,
    keepWritten: boolean,
): string => startAndScope(resolvedInitialPath, null, providerId, username, host, keepWritten).start || '/';

/**
 * The folder a used-storage scan of `profile` starts at over the live
 * connection `live`: the stored `dav` answer counts only when the profile
 * names the endpoint that connection opened ([`profileKeepsWrittenStartAt`]),
 * so a connection to another port, scheme or user scans what it opened.
 */
export const liveProfileScanRoot = (
    resolvedInitialPath: string,
    profile: Parameters<typeof profileKeepsWrittenStartAt>[0] & Partial<Pick<ServerProfile, 'providerId'>>,
    live: Parameters<typeof connectEndpoint>[0],
): string => profileScanRoot(
    resolvedInitialPath,
    profile.providerId,
    live.username,
    profile.host,
    profileKeepsWrittenStartAt(profile, connectEndpoint(live)),
);

/** The start folder a saved-profile connection opened and its endpoint. */
export interface ScanCapture {
    endpoint: ConnectEndpoint;
    root: string;
    /** The folder the connect landed in when it was given no folder to open
     *  (the login folder the server picks): the start of a profile that names
     *  none. Absent when the connect opened a folder of its own. */
    start?: string | null;
}

/**
 * Activating a tab puts its own capture back as the live one for its profile
 * (none when it kept none): two tabs of one profile can open different
 * folders, and the used-storage scan must read the active tab's.
 */
export const restoreTabScanCapture = (
    live: Map<string, ScanCapture>,
    tab: { savedServerId?: string | null; scanCapture?: ScanCapture | null },
): void => {
    if (!tab.savedServerId) return;
    if (tab.scanCapture) live.set(tab.savedServerId, tab.scanCapture);
    else live.delete(tab.savedServerId);
};

/**
 * Whether the provider a connect opens roots its namespace at the initial
 * path it is given, so a path outside it is resolved under it: the WebDAV
 * provider (its `server_root` in Rust) does; SFTP, FTP and the rest treat
 * the initial path as a working directory, where an absolute path keeps its
 * meaning (review on #1712).
 */
export const providerRootsAtInitialPath = (protocol: string | null | undefined): boolean =>
    (protocol ?? '').trim().toLowerCase() === 'webdav';

/**
 * The scan capture of a tab a switch reconnected: on a real provider-api
 * reconnect the provider opened at `openedRoot` (the folder the tab stood
 * in, passed as its initial path), so the capture names that folder and the
 * scan request uses it instead of resolving the old root under the new one.
 * A live slot reuse opened nothing new, and a reconnect branch that opened
 * no provider root passes `null`: both keep the tab's own capture.
 */
export const scanCaptureAfterReconnect = (
    tab: { scanCapture?: ScanCapture | null },
    openedRoot: string | null | undefined,
    reusedLiveSlot: boolean,
): ScanCapture | null => {
    if (reusedLiveSlot || !openedRoot || !tab.scanCapture) return tab.scanCapture ?? null;
    return { ...tab.scanCapture, root: openedRoot };
};

/**
 * A closing tab takes its capture with it only when it is still the live one
 * for its profile: another tab of the same profile that connected since owns
 * the entry, and keeps it (review on #1712, M12).
 */
export const releaseTabScanCapture = (
    live: Map<string, ScanCapture>,
    tab: { savedServerId?: string | null; scanCapture?: ScanCapture | null },
): void => {
    if (!tab.savedServerId) return;
    if (live.get(tab.savedServerId) === tab.scanCapture) live.delete(tab.savedServerId);
};
