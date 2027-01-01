import { connectionProfileDefaults, getConnectionPreset } from '../providers/connectionManifest';
import { resolveProfileS3Location } from '../providers/registry';
import { isFourSharedProvider, isOAuthProvider, type ProviderType, type ServerProfile } from '../types';
import { CONNECT_CANCELLED_MARKER, isConnectCancelledError } from './connectCancel';
import { loadedOptionOn, loadedWebdavScheme, webdavConnectBasePath } from './profileSecurity';
import { rustTrim } from './rustText';
import { serverHost } from './serverHost';
import { expandUsernameInPath, expandUsernameInUrl } from './usernameTemplate';

/** The value without its trailing slashes, by a backward scan (a regex anchored at the end rescans a long slash run from each start position on some engines). */
export const trimTrailingSlashes = (value: string): string => {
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
    /** The port the connect's WebDAV preset opens when no port is written
     *  (Filen Desktop's 1900), as `ProviderConfig::default_port` in Rust;
     *  absent when the connect names no WebDAV preset port (the default is
     *  then 443). Local to the GUI: Rust ignores it. */
    defaultPort?: number;
}

/** The port a WebDAV preset opens when none is written, or null. */
const webdavPresetPort = (providerId: string | null | undefined): number | null => {
    const preset = providerId ? getConnectionPreset(providerId) : undefined;
    const port = preset?.protocol === 'webdav' ? preset.defaults.port : undefined;
    return typeof port === 'number' && port > 0 ? port : null;
};

/** The [`ConnectEndpoint`] of a connect's parameters or of a saved profile. */
export const connectEndpoint = (
    source: {
        server?: string | null;
        host?: string | null;
        port?: number | null;
        username?: string | null;
        providerId?: string | null;
        options?: object | null;
    },
): ConnectEndpoint => {
    const defaultPort = webdavPresetPort(source.providerId);
    return {
        host: source.server ?? source.host ?? null,
        port: source.port ?? null,
        scheme: loadedWebdavScheme(source.options) ?? null,
        username: source.username ?? null,
        // As the loader and the provider read the option: `true` or `"true"`,
        // under every spelling (review on #1712, D4).
        anonymous: loadedOptionOn(source.options, 'anonymous'),
        ...(defaultPort !== null && { defaultPort }),
    };
};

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

/** Whether a URL authority (`[userinfo@]host[:port]`) writes a port or port
 *  separator: after the last `@`, after `]` of a bracketed IPv6 literal or
 *  at any `:` of another name. */
const authorityHasPort = (authority: string): boolean => {
    const name = authority.slice(authority.lastIndexOf('@') + 1);
    if (name.startsWith('[')) {
        const close = name.indexOf(']');
        return close === -1 || name[close + 1] === ':';
    }
    return name.includes(':');
};

/**
 * The URL for a WebDAV server field that carries an HTTP or WebDAV scheme:
 * `scheme://rest` with the port field honored. A port in the URL's authority
 * wins; else a port other than `0` and the scheme default is written into the
 * authority, with `443` on `http` also read as the WebDAV form default and
 * `80` on `https` as a leftover default port field (so `http://nas/dav` on
 * the untouched 443 field opens 80 and `https://host/dav` on a leftover 80
 * field opens 443). Path, query, fragment, user info and `{username}` stay as
 * written. Mirrors `util::endpoint::webdav_scheme_url` in Rust.
 */
export const webdavSchemeUrl = (
    scheme: 'http' | 'https',
    rest: string,
    port: number | null | undefined,
): string => {
    const defaultPort = scheme === 'http' ? 80 : 443;
    const fieldPort = typeof port === 'number' && Number.isInteger(port) && port > 0 && port <= 65535
        && !(scheme === 'http' && port === 443)
        && !(scheme === 'https' && port === 80)
        ? port
        : null;
    const found = rest.search(/[/?#\\]/);
    const end = found < 0 ? rest.length : found;
    const authority = rest.slice(0, end);
    if (fieldPort !== null && fieldPort !== defaultPort && authority !== '' && !authorityHasPort(authority)) {
        return `${scheme}://${authority}:${fieldPort}${rest.slice(end)}`;
    }
    return `${scheme}://${rest}`;
};

/**
 * The URL a WebDAV connection to `endpoint` opens, in one canonical
 * spelling; mirrors `jianguoyun_dav_folder::endpoint_url` in Rust. A server
 * URL with a scheme names its own scheme (`webdav`/`dav` read as `http`,
 * `webdavs`/`davs` as `https`) and keeps a port in its authority; with no
 * port in its authority it takes `endpoint.port` by [`webdavSchemeUrl`].
 * One without a scheme takes the scheme field (`http` or `https`, else the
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
    // Rust's `Ipv4Addr` parse: four decimal octets, none above 255 and none
    // with a leading zero. An opaque host (`foo://010.0.0.1`) reaches here
    // as written, and `010` is no octet there.
    const octets = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(ip)?.slice(1);
    if (!octets || octets.some((octet) => Number(octet) > 255 || (octet.length > 1 && octet.startsWith('0')))) return false;
    const [a, b] = octets.map(Number);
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
    // Rust's `str::trim` (`rustTrim`): U+0085 is space there, U+FEFF is not.
    const trimmed = rustTrim(host);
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

const SERVER_URL_SCHEMES: ReadonlySet<string> = new Set(['http', 'https', 'webdav', 'webdavs', 'dav', 'davs']);

/**
 * The one reading of a server field written without a scheme, as
 * `util::endpoint::read_server_field` in Rust (the WebDAV builder, AeroCloud,
 * AeroAgent and the `dav` answer identity all split it this way): the text
 * without its port, and the port. A valid port after the host
 * (`host:port/path`) is the port; else one closing a path that has no query
 * or fragment (`host/path:port`, the form CloudPanel saves) is; a `:digits`
 * inside a query or fragment is part of it. A bracketed IPv6 literal keeps
 * its brackets and an unbracketed one is never split. A URL with an HTTP or
 * WebDAV scheme is returned as written.
 */
export const readServerField = (server: string): [string, number | null] => {
    // The scheme is read on the trimmed field, as `WebDavConfig::opened_url`
    // trims `host` (`has_server_url_scheme` in Rust); the text itself is
    // returned as written.
    const trimmed = rustTrim(server);
    const schemeAt = trimmed.indexOf('://');
    if (schemeAt >= 0 && SERVER_URL_SCHEMES.has(trimmed.slice(0, schemeAt).toLowerCase())) return [server, null];
    const found = server.search(/[/?#]/);
    const end = found < 0 ? server.length : found;
    const authority = server.slice(0, end);
    const rest = server.slice(end);
    const [bare, written] = splitAuthorityPort(authority);
    if (written !== null && written <= 65535) return [bare + rest, written];
    if (rest.startsWith('/') && !/[?#]/.test(rest)) {
        const colon = rest.lastIndexOf(':');
        const digits = colon < 0 ? '' : rest.slice(colon + 1);
        if (/^[0-9]+$/.test(digits) && Number(digits) <= 65535) return [authority + rest.slice(0, colon), Number(digits)];
    }
    return [server, null];
};

export const endpointUrl = (endpoint: ConnectEndpoint): string | null => {
    if (endpoint.host === null) return null;
    const host = endpoint.host.trim();
    // The path loses its trailing slashes, as the WebDAV builder trims them
    // (`/dav` and `/dav/` open one collection); a query or fragment stays. `\`
    // ends the authority only on a URL with a scheme, as `opened_url` splits.
    const split = (rest: string, schemeUrl: boolean): [string, string] => {
        const found = rest.search(schemeUrl ? /[/?#\\]/ : /[/?#]/);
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
        const rest = host.slice(schemeAt + 3);
        if (['http', 'webdav', 'dav', 'https', 'webdavs', 'davs'].includes(written)) {
            const scheme = ['http', 'webdav', 'dav'].includes(written) ? 'http' : 'https';
            const withPort = webdavSchemeUrl(scheme, rest, endpoint.port);
            const [authority, path] = split(withPort.slice(scheme.length + 3), true);
            return `${scheme}://${withoutDefaultPort(authority, scheme)}${path}`;
        }
        const [authority, path] = split(rest, true);
        return `${written}://${withoutDefaultPort(authority, written)}${path}`;
    }
    // A port written in the server field, after its host or closing its
    // path, wins over the port field ([`readServerField`], the rule every
    // reader in Rust shares), so `host:8443/dav` with the field 8443 is one
    // port, not two, and `host/dav:123` opens 123. A written or field port 0
    // is the default of the connect's preset, else 443.
    const [hostText, embeddedPort] = readServerField(host);
    const [authority, writtenPath] = split(hostText, false);
    // As `WebDavConfig::opened_url`: a port written in the field wins and a
    // written 0 is the default (the preset's, else 443); with none written
    // the port field applies, 0 or unset being the default too.
    const fallbackPort = endpoint.defaultPort || 443;
    const port = embeddedPort !== null ? (embeddedPort || fallbackPort) : (endpoint.port || fallbackPort);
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

/** A connect's parameters or a saved profile, as far as they choose where
 *  the connection lands. */
export interface DestinationSource {
    protocol?: string | null;
    server?: string | null;
    host?: string | null;
    port?: number | null;
    username?: string | null;
    providerId?: string | null;
    options?: object | null;
    /** An S3 session token of the saved profile, in the vault. */
    hasStoredSessionToken?: boolean;
    /** Whether the S3 connection sends one, when it is known. */
    sendsSessionToken?: boolean;
}

const protocolOf = (source: DestinationSource): string => (source.protocol || 'ftp').trim().toLowerCase();

/** Whether a canonical URL ([`endpointUrl`]) names a path of its own, as
 *  `webdav_host_has_own_path` reads the URL the WebDAV builder made. */
const urlHasOwnPath = (url: string): boolean => {
    const rest = url.slice(url.indexOf('://') + 3);
    const found = rest.search(/[/?#]/);
    if (found < 0 || rest[found] !== '/') return false;
    const path = rest.slice(found);
    const end = path.search(/[?#]/);
    // One forward scan for a character other than a slash: a slash-only path
    // is empty, and an end-anchored regex would rescan an interior run from
    // each of its slashes.
    return /[^/]/.test((end < 0 ? path : path.slice(0, end)).trim());
};

/**
 * The URL a WebDAV connect of `source` opens, as the WebDAV builder makes it
 * (`WebDavConfig::from_provider_config` in providers/types.rs): the server
 * URL ([`endpointUrl`]), with the `basePath` option spliced in only when that
 * URL names no path of its own (a host with its own path ignores it), then
 * `{username}` filled with the user name as the backend fills a URL
 * ([`expandUsernameInUrl`]: encoded in a path segment or a query value, so
 * `x?y` stays one segment). Two connects that differ only in a base the
 * builder applies open two collections (review on #1712). Null when the
 * connection names no server, or when the user name cannot fill the URL
 * ([`webdavUserNameRefused`]).
 */
export const webdavConnectUrl = (source: DestinationSource): string | null => {
    const template = webdavUrlTemplate(source);
    return template === null ? null : expandUsernameInUrl(template, source.username);
};

/** Whether `source` names a WebDAV URL whose `{username}` the backend
 *  refuses to fill (a blank user name, `.`, `..`, a `\` or a control
 *  character, or a host label it cannot be): such a connect is refused before
 *  any request and opens nothing, so it lands nowhere another connection
 *  does, not even where its twin would. */
export const webdavUserNameRefused = (source: DestinationSource): boolean => {
    const template = webdavUrlTemplate(source);
    return template !== null && expandUsernameInUrl(template, source.username) === null;
};

/** [`webdavConnectUrl`] before `{username}` is filled. The base is spliced
 *  whole, as the builder splices it (its own `?query` or `#fragment`
 *  included), then only the path of the composed URL, up to its first `?` or
 *  `#`, loses its trailing slashes, as the provider trims the path alone: the
 *  bases `/dav` and `/dav/` open one collection, `/dav?view=x/` and
 *  `/dav?view=x` request two queries (review R10 on #1712). */
const webdavUrlTemplate = (source: DestinationSource): string | null => {
    const url = endpointUrl(connectEndpoint(source));
    if (url === null) return null;
    const base = webdavConnectBasePath('webdav', source.options);
    let opened = url;
    if (base !== null && /[^/]/.test(base.trim()) && !urlHasOwnPath(url)) {
        const suffix = base.startsWith('/') ? base : `/${base}`;
        const cut = url.search(/[?#]/);
        const at = cut < 0 ? url.length : cut;
        const composed = trimTrailingSlashes(url.slice(0, at)) + suffix + url.slice(at);
        const authority = composed.indexOf('://') + 3;
        const tail = composed.slice(authority).search(/[?#]/);
        const end = tail < 0 ? composed.length : authority + tail;
        opened = trimTrailingSlashes(composed.slice(0, end)) + composed.slice(end);
    }
    return opened;
};

/** The host name a server field names, in lower case, and the port written
 *  in it: no scheme, user, path or brackets. */
const serverHostAndPort = (source: DestinationSource): [string, number | null] => {
    const raw = (source.server ?? source.host ?? '').trim();
    const authority = raw.replace(/^[a-z][a-z0-9+.-]*:\/\//i, '').split(/[/?#]/)[0];
    const [bare, written] = splitAuthorityPort(authority.slice(authority.lastIndexOf('@') + 1));
    const name = bare.startsWith('[') && bare.endsWith(']') ? bare.slice(1, -1) : bare;
    return [name.toLowerCase(), written];
};

/** Protocols whose connection is a host and a port (a port written in the
 *  host, else the `port` field, else the protocol's or preset's default). */
const HOST_AND_PORT_PROTOCOLS: ReadonlySet<string> = new Set(['ftp', 'ftps', 'sftp', 'scp']);

const bucketOf = (source: DestinationSource): string => {
    const bucket = (source.options as Record<string, unknown> | null | undefined)?.bucket;
    return typeof bucket === 'string' ? bucket : '';
};

/** Ports an S3 endpoint written without a scheme reaches over plain HTTP
 *  (`infer_s3_endpoint_scheme` in providers/types.rs): MinIO, Garage and
 *  the Filen local gateway serve HTTP there. */
const S3_HTTP_PORTS: ReadonlySet<number> = new Set([80, 3900, 9000, 9001, 9002]);

/** A loopback host name as WHATWG `URL` prints it (`is_loopback_host` in Rust). */
export const isLoopbackName = (name: string): boolean =>
    name === 'localhost' || name === '[::1]' || /^127\.\d+\.\d+\.\d+$/.test(name);

/** An S3 endpoint in one spelling: scheme and host name in lower case, the
 *  port unless it is the scheme's default, the path without trailing slashes
 *  (its case kept: a gateway may serve `/Team` and `/team` as two trees) and
 *  the query; `s3_effective_endpoint` in provider_commands.rs spells it the
 *  same way. A text that is no URL is compared as written. */
const s3EndpointSpelling = (endpoint: string): string => {
    try {
        const url = new URL(endpoint);
        return `${url.protocol}//${url.hostname}${url.port ? `:${url.port}` : ''}${trimTrailingSlashes(url.pathname)}${url.search}`;
    } catch {
        return endpoint;
    }
};

/**
 * The endpoint an S3 connect reaches from the endpoint it sends and its port
 * field, as `normalize_s3_endpoint` (providers/types.rs) builds it: a URL keeps
 * its scheme and its own port, and takes the port field when it names none; a
 * text without a scheme gets the scheme its port resolves to (`http` on 80,
 * 3900 and 9000 to 9002 or on a loopback host, `https` otherwise) and the
 * port field in its authority. Two gateways on one host and two ports, or one
 * host over http and https, are two endpoints (review R11 on #1712).
 */
export const s3EffectiveEndpoint = (endpoint: string, port: number | null): string => {
    const trimmed = trimTrailingSlashes(endpoint.trim());
    const withPort = (url: URL, value: number): string => {
        url.port = String(value);
        return trimTrailingSlashes(url.toString());
    };
    if (/^https?:\/\//i.test(trimmed)) {
        let url: URL;
        try { url = new URL(trimmed); } catch { return s3EndpointSpelling(trimmed); }
        const dflt = url.protocol === 'http:' ? 80 : 443;
        return s3EndpointSpelling(url.port === '' && port !== null && port !== dflt ? withPort(url, port) : url.toString());
    }
    let parsed: URL | null = null;
    try { parsed = new URL(`http://${trimmed}`); } catch { parsed = null; }
    const explicit = parsed && parsed.port !== '' ? Number(parsed.port) : null;
    const reached = explicit ?? port;
    const scheme = reached !== null && S3_HTTP_PORTS.has(reached) ? 'http'
        : reached === 443 ? 'https'
            : reached !== null && isLoopbackName(parsed?.hostname ?? trimmed) ? 'http' : 'https';
    const base = `${scheme}://${trimmed}`;
    if (port !== null && explicit === null && port !== (scheme === 'http' ? 80 : 443)) {
        try { return s3EndpointSpelling(withPort(new URL(base), port)); } catch { return `${base}:${port}`; }
    }
    return s3EndpointSpelling(base);
};

/** What `to_provider_config` keeps of a server field for S3: a trailing
 *  `:digits` port is taken off (the port field carries it), as
 *  `without_port_suffix` does in Rust. */
const withoutPortSuffix = (host: string): string => {
    const colon = host.lastIndexOf(':');
    if (colon < 0) return host;
    const port = host.slice(colon + 1);
    return /^[0-9]+$/.test(port) && Number(port) <= 65535 ? host.slice(0, colon) : host;
};

/** The endpoint an S3 connect of `source` reaches, or null for the AWS
 *  default: the endpoint it sends (`resolveProfileS3Location`), else its
 *  server field when that is not the AWS default host, as
 *  `s3_endpoint_and_path_style` picks it, then with its port field and the
 *  scheme it resolves ([`s3EffectiveEndpoint`]). */
const s3ConnectEndpoint = (source: DestinationSource, endpoint: string | null): string | null => {
    const host = withoutPortSuffix(source.server ?? source.host ?? '');
    const sent = endpoint?.trim() || (host !== '' && host !== 's3.amazonaws.com' ? host.trim() : '');
    return sent ? s3EffectiveEndpoint(sent, source.port || null) : null;
};

/** The endpoint an S3 connect of `source` reaches, its preset included; null for the AWS default. */
export const s3ConnectUrl = (source: DestinationSource): string | null => s3ConnectEndpoint(source, resolveProfileS3Location(
    source.providerId ?? undefined, source.options as Parameters<typeof resolveProfileS3Location>[1], source.server ?? source.host,
).endpoint);

/**
 * Where a connect of `source` lands, as one string, for the protocols whose
 * destination is fully named by the connection: WebDAV the URL it opens
 * ([`webdavConnectUrl`]) and its authentication mode; FTP, FTPS, SFTP and SCP
 * the host and the effective port (the port written in the host, else the
 * port field, else the default: 22 written or implied is one port, 2222 is
 * another); S3 the bucket and the endpoint and signing region the connect
 * uses (`resolveProfileS3Location`); any other provider its host and the
 * container (`bucket`) it opens. The user is compared by the caller.
 */
export const destinationKey = (source: DestinationSource): string => {
    const protocol = protocolOf(source);
    if (protocol === 'webdav') {
        return JSON.stringify([protocol, webdavConnectUrl(source), loadedOptionOn(source.options, 'anonymous')]);
    }
    if (HOST_AND_PORT_PROTOCOLS.has(protocol)) {
        const [host, written] = serverHostAndPort(source);
        // The connect splits a port written in the host off and connects to
        // it, over the port field (`splitInlineHostPort` in connectToFtp;
        // `parse_server_field` takes the field only when the host carries no
        // port): `box:2222` with port 22 connects to 2222.
        // A written number outside 1..65535 is no port to the split: the
        // field (or the default) stands.
        const inline = written !== null && written >= 1 && written <= 65535 ? written : null;
        const port = inline ?? (source.port || null) ?? connectionProfileDefaults(protocol, source.providerId ?? undefined).port;
        return JSON.stringify([protocol, host, port]);
    }
    if (protocol === 's3') {
        const location = resolveProfileS3Location(source.providerId ?? undefined, source.options as Parameters<typeof resolveProfileS3Location>[1], source.server ?? source.host);
        // The endpoint the connect reaches, its port and scheme included:
        // two gateways on one host and two ports are two destinations for
        // the adoption, the reuse of a tab and the quota owner alike. The
        // signing region as the resolver gives it: the provider signs with
        // it as written.
        return JSON.stringify([protocol, bucketOf(source), s3ConnectEndpoint(source, location.endpoint), location.signingRegion.trim()]);
    }
    return JSON.stringify([protocol, serverHostAndPort(source)[0], bucketOf(source)]);
};

/**
 * Whether a profile's host and a connection's server field name one server
 * for a provider without a rule of its own in [`destinationKey`]: the same
 * host, and the same port when both fields carry one. Not compared when
 * either side names none, or for a profile whose host is a display name (an
 * OAuth or 4shared profile, saved with no user name).
 */
const sameServerHost = (profile: DestinationSource, live: DestinationSource): boolean => {
    const saved = (profile.server ?? profile.host ?? '').trim();
    const opened = (live.server ?? live.host ?? '').trim();
    const protocol = (profile.protocol || 'ftp') as ProviderType;
    if (!saved || !opened || !profile.username || isOAuthProvider(protocol) || isFourSharedProvider(protocol)) return true;
    const [a, aPort] = serverHostAndPort(profile);
    const [b, bPort] = serverHostAndPort(live);
    return a === b && (aPort === null || bPort === null || aPort === bPort);
};

/**
 * Whether `profile` (a saved profile, or the connection of an open tab) and
 * the connection `live` land on one destination: the same protocol, and
 * [`destinationKey`] equal (for WebDAV as the same user too). The one
 * comparison the Quick Connect adoption, the reuse of a live tab, a tab's
 * scan capture, the quota owner and the save of a figure all use (review on
 * #1712): a base path, a port or a bucket that only one side names is
 * another collection, server or bucket. A provider without a rule of its own
 * compares its host leniently ([`sameServerHost`]: an OAuth profile's host
 * is a display name) and its container.
 */
export const sameDestination = (profile: DestinationSource, live: DestinationSource): boolean => {
    const protocol = protocolOf(profile);
    if (protocol !== protocolOf(live)) return false;
    if (protocol === 'webdav') {
        // A side whose user name the URL cannot take opens nothing, on
        // either side: its key reads null as a connection with no server
        // does (review R10 on #1712).
        return (profile.username ?? null) === (live.username ?? null)
            && !webdavUserNameRefused(profile)
            && !webdavUserNameRefused(live)
            && destinationKey(profile) === destinationKey(live);
    }
    if (HOST_AND_PORT_PROTOCOLS.has(protocol) || protocol === 's3') return destinationKey(profile) === destinationKey(live);
    return sameServerHost(profile, live) && bucketOf(profile) === bucketOf(live);
};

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
    /** [`destinationKey`] of the connection that opened `root`: the
     *  endpoint alone has no base path, separate port or bucket. */
    target: string;
    root: string;
    /** The folder the connect landed in when it was given no folder to open
     *  (the login folder the server picks): the start of a profile that names
     *  none. Absent when the connect opened a folder of its own. */
    start?: string | null;
}

/** The [`ScanCapture`] of a connect of `params` that opened `root`. */
export const scanCaptureOf = (params: DestinationSource, root: string, start?: string | null): ScanCapture => ({
    endpoint: connectEndpoint(params),
    target: destinationKey(params),
    root,
    ...(start !== undefined && { start }),
});

/** Whether `capture` was made by a connection to where `params` lands, as
 *  the same user in the same authentication mode. */
export const captureIsOf = (capture: ScanCapture, params: DestinationSource): boolean =>
    sameEndpoint(capture.endpoint, connectEndpoint(params))
    && !(protocolOf(params) === 'webdav' && webdavUserNameRefused(params))
    && capture.target === destinationKey(params);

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
 * in, passed as its initial path) over `params`, the connection as the
 * reconnect rebuilt it, so the capture names that folder on that endpoint
 * and the scan request uses it instead of resolving the old root under the
 * new one. The login folder the first connect landed in stays only while
 * the destination is the one it was recorded on. A live slot reuse opened
 * nothing new, and a reconnect branch that opened no provider root passes
 * `null`: both keep the tab's own capture.
 */
export const scanCaptureAfterReconnect = (
    tab: { scanCapture?: ScanCapture | null },
    openedRoot: string | null | undefined,
    reusedLiveSlot: boolean,
    params: DestinationSource,
): ScanCapture | null => {
    if (reusedLiveSlot || !openedRoot || !tab.scanCapture) return tab.scanCapture ?? null;
    const start = captureIsOf(tab.scanCapture, params) ? tab.scanCapture.start : undefined;
    return scanCaptureOf(params, openedRoot, start);
};
