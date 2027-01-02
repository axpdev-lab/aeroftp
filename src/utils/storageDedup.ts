// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)
//
// Source-of-truth dedup logic for the My Servers Table view (Fase 4).
//
// Two profiles backed by the same physical disk (Koofr WebDAV + native REST,
// OpenDrive WebDAV + native API, multiple Wasabi buckets under the same access
// key, ...) must collapse into a single entry when computing storage totals,
// or the footer triple-counts the same gigabytes.
//
// `getStorageDedupKey` produces a canonical string per profile;
// `aggregateByDedupKey` consumes a list of profiles and returns the global
// summary plus a per-protocol-class breakdown for the secondary table.
//
// The Rust twin lives at `src-tauri/src/storage_dedup.rs`. The two
// implementations need not produce byte-identical dedup keys (TS uses a fast
// non-crypto hash, Rust uses SHA-256/12): only the aggregation result must
// agree on the same input data, which `cargo test` cross-checks against this
// module's logical contract.

import {
    ServerProfile,
    ProviderType,
    ProtocolClass,
    getProfileProtocolClass,
    isTelnyxS3Profile,
} from '../types';
import { canonicalPresetId, getConnectionPreset } from '../providers/connectionManifest';
import { s3ProviderForHost, withoutTrailingDots } from '../providers/s3HostMap';
import { connectTlsMode, isRelaxedValue, presetOwnsProfileAddress } from './profileSecurity';
import { quotaView } from './quotaView';
import { asciiLower, rustTrim } from './rustText';
import { splitInlineHostPort } from './launchUrlProfile';
import { isLocalOrFilenHost, readServerField, s3ConnectUrl, webdavSchemeUrl } from './legacyStartFolder';
import { USERNAME_TEMPLATE } from './usernameTemplate';

const OAUTH_PROTOCOLS: ReadonlyArray<ProviderType> = [
    'googledrive',
    'googlephotos',
    'dropbox',
    'onedrive',
    'box',
    'pcloud',
    'zohoworkdrive',
    'yandexdisk',
    'fourshared',
];

const NATIVE_API_PROTOCOLS: ReadonlyArray<ProviderType> = [
    'mega',
    'filen',
    'internxt',
    'kdrive',
    'drime',
    'filelu',
    'koofr',
    'opendrive',
    'jottacloud',
    'github',
    'gitlab',
    'dosya',
];

const WEBDAV_PRESET_IDS = new Set<string>([
    'koofr-webdav',
    'opendrive-webdav',
    'pcloud-webdav',
    'yandex-storage-webdav',
    'infinicloud',
    'nextcloud',
    'seafile',
    'cloudme',
    'drivehq',
    'mailru-cloud',
    'jianguoyun',
    'filelu-webdav',
    'puter-webdav',
    'lifetimecloud',
    'murena',
    'dosya-webdav',
    'gmx-webdav',
    'mailcom-webdav',
    // Hosted Nextcloud presets on one fixed server: the account is the user
    // name, so the port a profile writes never splits it (Rust `is_webdav_preset`).
    'felicloud',
    'tabdigital',
]);

// Provider ids older profiles of a hosted Nextcloud preset carry, with the
// preset they name: the same account. Mirrors the Rust `LEGACY_HOSTED_NEXTCLOUD_IDS`.
const LEGACY_HOSTED_NEXTCLOUD_IDS: Record<string, string> = {
    'tabdigital-webdav': 'tabdigital',
    'felicloud-webdav': 'felicloud',
};

const S3_PRESET_IDS = new Set<string>([
    'backblaze',
    'wasabi',
    'cloudflare-r2',
    'idrive-e2',
    'storj',
    'mega-s4',
    'digitalocean-spaces',
    'alibaba-oss',
    'tencent-cos',
    'oracle-cloud',
    'yandex-storage',
    'filelu-s3',
    'filebase',
    'ibm-cos',
    'tigris',
    'fastly',
    'neon-s3',
    'coritan',
    'dosya-s3',
    'strg',
    'telnyx',
    'edge-storage',
    'altare-u3',
    'scaleway',
    'linode-object-storage',
]);

/** Lowercase, trim, strip scheme, userinfo, www., path, query and fragment. */
/**
 * The server's authority as every key reads it: no scheme, path, query,
 * fragment or userinfo, lowercased (ASCII). Unlike `normalizeHost` it keeps a
 * leading `www.`: the WebDAV branch of `getStorageDedupKey` keys it so. Mirrors the Rust
 * `host_authority`.
 */
const hostAuthority = (raw: string | undefined): string => {
    if (!raw) return '';
    let s = asciiLower(rustTrim(raw));
    for (const scheme of ['https://', 'http://', 'webdavs://', 'webdav://', 'davs://', 'dav://']) {
        if (s.startsWith(scheme)) {
            s = s.slice(scheme.length);
            break;
        }
    }
    // The authority ends at the path, the query or the fragment; none of
    // them names the server, and a query can carry a credential that a
    // dedup key printed by the logs must never hold. A backslash ends it
    // too, as it does for the URL the connection opens
    // (`https://a.example\@b.example/` reaches `a.example`).
    const authorityEnd = s.search(/[/\\?#]/);
    if (authorityEnd !== -1) {
        s = s.slice(0, authorityEnd);
    }
    // URL userinfo (`user:pass@host`) is never part of the server identity
    // either.
    const at = s.lastIndexOf('@');
    if (at !== -1) {
        s = s.slice(at + 1);
    }
    return s;
};

export const normalizeHost = (raw: string | undefined): string => {
    const s = hostAuthority(raw);
    return s.startsWith('www.') ? s.slice(4) : s;
};

const looksLikeOpaqueToken = (s: string): boolean => {
    if (!s) return false;
    if (s.length > 40 && !s.includes('@') && !s.includes(' ')) return true;
    if (/^[A-Fa-f0-9]{32,}$/.test(s)) return true;
    if (/^[A-Za-z0-9_-]{36,}$/.test(s) && !s.includes('@')) return true;
    return false;
};

/**
 * Trim + lowercase. Returns `undefined` when the username looks opaque so the
 * caller falls back to `id:<profileId>` and avoids false dedup.
 */
export const normalizeUser = (raw: string | undefined): string | undefined => {
    if (!raw) return undefined;
    const trimmed = rustTrim(raw);
    if (!trimmed) return undefined;
    if (looksLikeOpaqueToken(trimmed)) return undefined;
    return asciiLower(trimmed);
};

/**
 * Cross-protocol provider families. Koofr (WebDAV + REST), OpenDrive (WebDAV
 * + REST), pCloud (WebDAV + OAuth), Yandex Disk (WebDAV + OAuth),
 * FileLu (WebDAV + REST) all expose the same physical disk through
 * multiple protocols. When a profile belongs to a known family AND the
 * username is dedup-able, the key uses the `family:` prefix so all surfaces
 * collapse into one drive.
 */
const dedupFamily = (
    providerId: string | undefined,
    protocol: ProviderType,
): string | undefined => {
    if (providerId === 'koofr-webdav' || providerId === 'koofr') return 'koofr';
    if (protocol === 'koofr') return 'koofr';
    if (providerId === 'opendrive-webdav' || providerId === 'opendrive') return 'opendrive';
    if (protocol === 'opendrive') return 'opendrive';
    if (providerId === 'pcloud-webdav' || providerId === 'pcloud') return 'pcloud';
    if (protocol === 'pcloud') return 'pcloud';
    // Yandex Object Storage is not the Disk, and its user name is an access
    // key, which only the S3 key hashes.
    if (providerId === 'yandex-storage-webdav' || providerId === 'yandexdisk') return 'yandex';
    if (protocol === 'yandexdisk') return 'yandex';
    if (providerId === 'filelu-webdav' || providerId === 'filelu') return 'filelu';
    if (protocol === 'filelu') return 'filelu';
    // Dosya WebDAV and SFTP sign in with the account email: one drive. Dosya
    // S3 is keyed by its access key and stays out (Rust `dedup_family`).
    if (providerId === 'dosya-webdav' || providerId === 'dosya-sftp') return 'dosya';
    return undefined;
};

/** Fast non-crypto hash (FNV-1a 64-bit) → 16 hex chars. Used to avoid leaking
 * S3 access keys into the dedup string while keeping it stable. The Rust port
 * uses SHA-256/12: different output, but each side dedups consistently
 * within itself.
 */
const fastHashHex = (input: string): string => {
    let hi = 0xcbf29ce4 >>> 0;
    let lo = 0x84222325 >>> 0;
    const PRIME_HI = 0x00000100;
    const PRIME_LO = 0x000001b3;
    for (let i = 0; i < input.length; i++) {
        const c = input.charCodeAt(i);
        lo = (lo ^ c) >>> 0;
        // 64-bit multiply by PRIME, split into 32-bit halves.
        const lh = lo & 0xffff;
        const ll = lo >>> 16;
        const hh = hi & 0xffff;
        const hl = hi >>> 16;
        const newLo = (Math.imul(lo, PRIME_LO) >>> 0);
        const carry = Math.imul(ll, PRIME_LO) >>> 16;
        const newHi = (
            Math.imul(hi, PRIME_LO)
            + Math.imul(lo, PRIME_HI)
            + Math.imul(lh, 0)
            + Math.imul(hh, 0)
            + Math.imul(hl, 0)
            + carry
        ) >>> 0;
        lo = newLo;
        hi = newHi;
    }
    const toHex = (n: number) => n.toString(16).padStart(8, '0');
    return `${toHex(hi)}${toHex(lo)}`;
};

/** SHA-256 in hex, synchronous (`crypto.subtle` is not), for the short text of an access key. */
const sha256Hex = (text: string): string => {
    const primes: number[] = [];
    for (let n = 2; primes.length < 64; n++) if (primes.every(p => n % p)) primes.push(n);
    const fraction = (x: number) => ((x - Math.floor(x)) * 2 ** 32) | 0;
    const k = primes.map(p => fraction(Math.cbrt(p)));
    const state = primes.slice(0, 8).map(p => fraction(Math.sqrt(p)));
    const bytes = new TextEncoder().encode(text);
    const data = new DataView(new ArrayBuffer(Math.ceil((bytes.length + 9) / 64) * 64));
    bytes.forEach((byte, i) => data.setUint8(i, byte));
    data.setUint8(bytes.length, 0x80);
    data.setUint32(data.byteLength - 4, bytes.length * 8);
    const rotr = (x: number, n: number) => (x >>> n) | (x << (32 - n));
    for (let at = 0; at < data.byteLength; at += 64) {
        const w: number[] = [];
        let [a, b, c, d, e, f, g, h] = state;
        for (let i = 0; i < 64; i++) {
            if (i < 16) w[i] = data.getInt32(at + i * 4);
            else {
                const x = w[i - 15], y = w[i - 2];
                w[i] = (w[i - 16] + (rotr(x, 7) ^ rotr(x, 18) ^ (x >>> 3))
                    + w[i - 7] + (rotr(y, 17) ^ rotr(y, 19) ^ (y >>> 10))) | 0;
            }
            const t1 = (h + (rotr(e, 6) ^ rotr(e, 11) ^ rotr(e, 25)) + ((e & f) ^ (~e & g)) + k[i] + w[i]) | 0;
            const t2 = ((rotr(a, 2) ^ rotr(a, 13) ^ rotr(a, 22)) + ((a & b) ^ (a & c) ^ (b & c))) | 0;
            [a, b, c, d, e, f, g, h] = [(t1 + t2) | 0, a, b, c, (d + t1) | 0, e, f, g];
        }
        [a, b, c, d, e, f, g, h].forEach((v, i) => { state[i] = (state[i] + v) | 0; });
    }
    return state.map(v => (v >>> 0).toString(16).padStart(8, '0')).join('');
};

/**
 * The account a Telnyx profile's storage is counted under: the label of its
 * key (`telnyxProfileLabel`), the same for a profile that holds the key and
 * one that holds its label. Mirrors the Rust `telnyx_storage_account`.
 */
const telnyxStorageAccount = (username: string): string => {
    const name = rustTrim(username || '');
    return name.startsWith('KEY') ? `telnyx-${sha256Hex(name).slice(0, 12)}` : name;
};

const accessKeyHash = (accessKey: string): string => {
    return fastHashHex(rustTrim(accessKey || '')).slice(0, 16);
};

/**
 * WebDAV presets whose server URL is chosen by the user (self-hosted or
 * per-user node): nextcloud, seafile, infinicloud. Their dedup key must
 * carry the normalised host or the same user name on two servers collapses
 * into one drive. Mirrors the Rust `is_user_hosted_webdav_preset`.
 */
const USER_HOSTED_WEBDAV_PRESETS: ReadonlySet<string> = new Set([
    'nextcloud',
    'seafile',
    'infinicloud',
]);

const isUserHostedWebDavPreset = (providerId: string | undefined): boolean =>
    !!providerId && USER_HOSTED_WEBDAV_PRESETS.has(providerId);

const isWebDavPreset = (providerId: string | undefined): boolean =>
    !!providerId && WEBDAV_PRESET_IDS.has(providerId);

/**
 * The port the scheme written in a WebDAV host names, read as
 * `WebDavConfig::from_provider_config` reads it: 80 for `http://`,
 * `webdav://` and `dav://`, 443 for `https://`, `webdavs://` and `davs://`,
 * nothing for a host without a scheme it knows. Mirrors the Rust
 * `webdav_scheme_port`.
 */
const webDavSchemePort = (rawHost: string | undefined): number | undefined => {
    const trimmed = rustTrim(rawHost || '');
    const sep = trimmed.indexOf('://');
    if (sep < 0) return undefined;
    const scheme = asciiLower(trimmed.slice(0, sep));
    if (scheme === 'http' || scheme === 'webdav' || scheme === 'dav') return 80;
    if (scheme === 'https' || scheme === 'webdavs' || scheme === 'davs') return 443;
    return undefined;
};

/**
 * The port a WebDAV host with no port of its own connects to: its scheme's
 * (`webDavSchemePort`), 443 for a host with no scheme. Read from the host as
 * written, before `normalizeHost` drops the scheme. Mirrors the Rust
 * `default_webdav_port`.
 */
const defaultWebDavPort = (rawHost: string | undefined): number => webDavSchemePort(rawHost) ?? 443;

/**
 * First path segment of the server URL: for `https://dav.puter.com/alice`
 * that is `alice`, the Puter account the WebDAV root belongs to. Token auth
 * uses the literal username `-token` for every account, so without this the
 * dedup key cannot tell two Puter drives apart. Mirrors the Rust
 * `puter_account`.
 */
const puterAccount = (rawHost: string | undefined): string => {
    if (!rawHost) return '';
    let s = asciiLower(rustTrim(rawHost));
    for (const scheme of ['https://', 'http://', 'webdavs://', 'webdav://', 'davs://', 'dav://']) {
        if (s.startsWith(scheme)) {
            s = s.slice(scheme.length);
            break;
        }
    }
    // A query or fragment is not part of the path: an account named only
    // inside it is no account.
    const query = s.search(/[?#]/);
    if (query !== -1) s = s.slice(0, query);
    const slash = s.indexOf('/');
    if (slash === -1) return '';
    let segment = s.slice(slash + 1).split('/')[0];
    // The URL holds the account percent-encoded (`a%40b`), the user name
    // decoded (`a@b`): decoded, both spellings of one account key alike.
    try {
        // Lowercased again after decoding: `%41lice` and `alice` are one account.
        segment = decodeURIComponent(segment).toLowerCase();
    } catch {
        // A malformed escape stays as written.
    }
    // The form saves the default `https://dav.puter.com/{username}` as it
    // is: the placeholder names no account, the profile's user name does.
    if (segment.includes('{username}')) return '';
    return segment;
};

const isS3Preset = (providerId: string | undefined): boolean =>
    !!providerId && S3_PRESET_IDS.has(providerId);

const defaultPort = (proto: ProviderType): number => {
    if (proto === 'ftp' || proto === 'ftps') return 21;
    if (proto === 'sftp' || proto === 'scp') return 22;
    if (proto === 'webdav') return 443;
    return 0;
};

/**
 * A hosted Nextcloud preset whose accounts live on separate regional servers
 * (tab.digital: `fie.nl.tab.digital` and its siblings). The same username on
 * two of them is two accounts, so its storage key keeps the server. Held
 * equal to `hosted_preset_has_regional_servers` in `src-tauri/src/storage_dedup.rs`.
 */
const hostedPresetHasRegionalServers = (providerId: string): boolean => providerId === 'tabdigital';

/**
 * Hosted Nextcloud presets by the domain they live on. Held equal to the table
 * in `nextcloud_preset_for_host` (src-tauri/src/bridge_shared.rs), which names
 * an imported rclone remote after its host.
 */
const HOSTED_NEXTCLOUD_PRESET_DOMAINS: ReadonlyArray<readonly [string, string]> = [
    ['murena.io', 'murena'],
    ['felicloud.com', 'felicloud'],
    ['tab.digital', 'tabdigital'],
];

/** The hosted Nextcloud preset whose domain `host` is on, the domain itself or a subdomain. */
export const hostedNextcloudPresetForHost = (host: string | undefined): string | undefined => {
    const authority = normalizeHost(host);
    const bare = withoutTrailingDots(authority.split(':')[0]);
    return HOSTED_NEXTCLOUD_PRESET_DOMAINS
        .find(([domain]) => bare === domain || bare.endsWith(`.${domain}`))?.[1];
};

/** What a Rust `u16` parses: ASCII digits, a leading `+` allowed, at most 65535. */
const asU16 = (text: string): number | undefined =>
    /^\+?\d+$/.test(text) && Number(text) <= 65535 ? Number(text) : undefined;

/**
 * `util::endpoint::split_server_field`: the field read by the rule every
 * reader shares (`readServerField`), kept as written when the text left
 * without its port would read as another port (`h:80/dav:123`).
 */
const splitServerField = (server: string): { host: string; port?: number } => {
    const [host, port] = readServerField(server);
    if (port === null) return { host };
    return readServerField(host)[1] !== null ? { host: server, port } : { host, port };
};

/**
 * `util::endpoint::server_field_with_port`: the port field written into the
 * authority, after the host name and before any path, only when the field
 * names no port of its own; a field with a scheme, an empty one and one whose
 * host is an unbracketed IPv6 literal are kept as written.
 */
const serverFieldWithPort = (server: string, port: number | undefined): string => {
    if (port === undefined || server === '' || server.includes('://') || readServerField(server)[1] !== null) {
        return server;
    }
    const cut = server.search(/[/?#]/);
    const authority = cut === -1 ? server : server.slice(0, cut);
    const rest = cut === -1 ? '' : server.slice(cut);
    const name = authority.slice(authority.lastIndexOf('@') + 1);
    if (name.includes(':') && !(name.startsWith('[') && name.endsWith(']'))) return server;
    return `${authority}:${port}${rest}`;
};

/** Whether a user name can stand in a host name, as `expand_username_in_url` checks it. */
const isHostLabel = (username: string): boolean =>
    !username.startsWith('.') && !username.endsWith('.') && !username.includes('..')
    && /^[A-Za-z0-9.-]+$/.test(username);

/**
 * A WebDAV URL with its `{username}` placeholder filled, as
 * `connection_manifest::expand_username_in_url` fills it inside
 * `WebDavConfig`: the user name as written in the host name, where only a
 * valid host label is taken (which encoding leaves as it is), and
 * percent-encoded elsewhere. `undefined` where
 * the Rust refuses the name: blank, the placeholder itself, `.` or `..`, a `\`
 * or a control character. The encoding differs from the Rust set in
 * characters a URL keeps inside its segment, so the port read from it is the
 * same. Mirrors that Rust function as far as the port goes.
 */
const expandUsernameInWebDavUrl = (url: string, username: string): string | undefined => {
    if (!url.includes(USERNAME_TEMPLATE)) return url;
    const trimmed = rustTrim(username);
    if (!trimmed || username.includes(USERNAME_TEMPLATE)) return undefined;
    const control = [...username].some((c) => {
        const code = c.codePointAt(0) ?? 0;
        return code < 0x20 || (code >= 0x7f && code <= 0x9f);
    });
    if (trimmed === '.' || trimmed === '..' || username.includes('\\') || control) return undefined;
    const restAt = url.includes('://') ? url.indexOf('://') + 3 : 0;
    const cut = url.slice(restAt).search(/[/?#]/);
    const authorityEnd = cut === -1 ? url.length : restAt + cut;
    const at = url.slice(restAt, authorityEnd).lastIndexOf('@');
    const hostAt = at === -1 ? restAt : restAt + at + 1;
    const host = url.slice(hostAt, authorityEnd);
    if (host.includes(USERNAME_TEMPLATE) && !isHostLabel(username)) return undefined;
    // A host label is the same encoded or not.
    return url.split(USERNAME_TEMPLATE).join(encodeURIComponent(username));
};

/**
 * The port of the URL `WebDavConfig::from_provider_config` builds from a WebDAV
 * host and port, as a URL parser reads it: a known scheme keeps the scheme
 * (`webdav`/`dav` as `http`, `webdavs`/`davs` as `https`) and a port in its
 * authority, else takes the port field (`webdavSchemeUrl`); a host with no
 * scheme gets the port after it unless it is 443 or 80 (no port is 443),
 * the default of the scheme the builder then picks. `undefined` when it builds
 * no URL a parser takes. Mirrors the Rust `webdav_url_port`.
 */
/** An unbracketed IPv6 literal in the authority, which the WebDAV builder
 *  refuses (`authority_is_bare_ipv6` in Rust). */
const authorityIsBareIpv6 = (host: string): boolean => {
    const schemeAt = host.indexOf('://');
    const rest = schemeAt === -1 ? host : host.slice(schemeAt + 3);
    const cut = rest.search(/[/?#]/);
    const authority = cut === -1 ? rest : rest.slice(0, cut);
    const name = authority.slice(authority.lastIndexOf('@') + 1);
    return !name.startsWith('[') && name.split(':').length - 1 > 1;
};

const webDavUrlPort = (rawHost: string, port: number, username: string, extra: SurfaceExtra = {}): number | undefined => {
    const host = rustTrim(rawHost);
    // An unbracketed IPv6 literal is refused before any URL is built.
    if (authorityIsBareIpv6(host)) return undefined;
    // A port written in a schemeless field wins over the port field, by the
    // rule every reader shares (`read_server_field`, `readServerField`); a
    // written 0 is the default.
    const [schemeless, embedded] = host.includes('://') ? [host, null] : readServerField(host);
    const fallback = presetWebDavPort(extra.providerId);
    const effective = embedded !== null ? (embedded || fallback) : (port || fallback);
    const mode = extra.tlsMode === undefined ? undefined : asciiLower(extra.tlsMode);
    const scheme = mode === 'http' ? 'http'
        : mode === 'https' ? 'https'
        : effective === 443 ? 'https'
        : effective === 80 ? 'http'
        : isLocalOrFilenHost(rawHost) ? 'http' : 'https';
    const suffix = (scheme === 'https' && effective === 443) || (scheme === 'http' && effective === 80) ? '' : `:${effective}`;
    // The first `://` ends the scheme, as the Rust `split_once("://")` reads it.
    const schemeEnd = host.indexOf('://');
    let url: string;
    if (schemeEnd !== -1) {
        const known = webDavSchemePort(host);
        // A scheme the builder does not know, or a `://` in a path or a
        // query, keeps the field whole after its own scheme and the port
        // after it all, where no authority reads it.
        url = known === undefined
            ? `${scheme}://${host}${suffix}`
            : webdavSchemeUrl(known === 80 ? 'http' : 'https', host.slice(schemeEnd + 3), port || null);
    } else {
        const cut = schemeless.search(/[/?#]/);
        const authority = cut === -1 ? schemeless : schemeless.slice(0, cut);
        url = `${scheme}://${authority}${suffix}${cut === -1 ? '' : schemeless.slice(cut)}`;
    }
    const expanded = expandUsernameInWebDavUrl(url, username);
    if (expanded === undefined) return undefined;
    try {
        const parsed = new URL(expanded);
        if (parsed.port) return Number(parsed.port);
        return parsed.protocol === 'http:' ? 80 : 443;
    } catch {
        return undefined;
    }
};

/**
 * The port AeroCloud opens for a WebDAV profile, read as the connect reads it:
 * `cloud_provider_factory::server_field_with_port` (`serverFieldWithPort`)
 * writes the port field into a field that names no port of its own,
 * `parse_server_field_for` (`splitServerField`) splits it as every reader
 * does, and `WebDavConfig` builds the URL (`webDavUrlPort`). A saved
 * `options.port` is not read for WebDAV. Mirrors the Rust
 * `aerocloud_webdav_port`.
 */
const aeroCloudWebDavPort = (
    rawHost: string, fieldPort: number, username: string, extra: SurfaceExtra,
): number | undefined => {
    const { host, port } = splitServerField(serverFieldWithPort(rawHost, fieldPort || undefined));
    // As `direct_provider_config`: a scheme URL is kept whole by the split,
    // so the port field goes to `WebDavConfig` as a fallback. Only a u16 port
    // reaches `WebDavConfig` there (`u16::try_from(field_port).ok()`), else 0.
    const fallback = Number.isInteger(fieldPort) && fieldPort >= 0 && fieldPort <= 65535 ? fieldPort : 0;
    return webDavUrlPort(presetWebDavServer(extra.providerId, host) ?? host, port ?? fallback, username, extra);
};

/**
 * The port the GUI opens for a saved WebDAV profile from My Servers
 * (`onSavedServerConnect`): the field goes to the connect whole, as
 * `ProviderConnectionParams::to_provider_config` keeps a WebDAV field
 * (`connect_host`), with the port field, and `WebDavConfig` builds the URL
 * (`webDavUrlPort`). Mirrors the Rust `gui_saved_webdav_port`.
 */
const guiSavedWebDavPort = (
    rawHost: string, fieldPort: number, username: string, extra: SurfaceExtra,
): number | undefined =>
    fieldPort > 65535 ? undefined : webDavUrlPort(rawHost, fieldPort, username, extra);

/**
 * The port the GUI opens for a WebDAV profile from the connect form (Quick
 * Connect and the IntroHub form tabs, `handleConnect`): the form first splits
 * a bare `host:port` into the port field (`splitInlineHostPort`), then the
 * connect reads it as from My Servers. So `nas.home:8443` on the port field
 * 443 opens 8443 here. Mirrors the Rust `gui_form_webdav_port`.
 */
const guiFormWebDavPort = (
    rawHost: string, fieldPort: number, username: string, extra: SurfaceExtra,
): number | undefined => {
    const inline = splitInlineHostPort(rawHost);
    return inline
        ? guiSavedWebDavPort(inline.host, inline.port, username, extra)
        : guiSavedWebDavPort(rawHost, fieldPort, username, extra);
};

/**
 * The port MCP and the CLI open for a WebDAV profile: they hand the field
 * whole and the port field to `WebDavConfig`. Mirrors the Rust
 * `cli_webdav_port`.
 */
const cliWebDavPort = (
    rawHost: string, fieldPort: number, username: string, extra: SurfaceExtra,
): number | undefined =>
    webDavUrlPort(presetWebDavServer(extra.providerId, rawHost) ?? rawHost, fieldPort % 65536, username, extra);

/** What a WebDAV connect reads from the `extra` a surface hands it. */
interface SurfaceExtra {
    /** `tls_mode`: `http`, `https`, anything else the auto rule. */
    tlsMode?: string;
    /** `provider_id`: the preset whose port a missing port falls back to. */
    providerId?: string;
}

/**
 * Rust `profile_loader::canonicalize_profile_option_key` for the key the
 * WebDAV key reads (`tls_mode`): the alias table first, else
 * camelCase to snake_case one ASCII capital at a time.
 */
const LOADER_TLS_ALIASES = new Set(['tlsMode', 'webdavScheme', 'ftpsMode']);
const loaderOptionKey = (key: string): string => {
    if (LOADER_TLS_ALIASES.has(key)) return 'tls_mode';
    return Array.from(key)
        .map((ch, i) => (/^[A-Z]$/.test(ch) ? `${i > 0 ? '_' : ''}${ch.toLowerCase()}` : ch))
        .join('');
};

/** Rust's `Ord` for `String`: UTF-8 bytes, which is code point order. */
const byCodePoint = (a: string, b: string): number => {
    const x = Array.from(a);
    const y = Array.from(b);
    for (let i = 0; i < Math.min(x.length, y.length); i++) {
        const d = x[i].codePointAt(0)! - y[i].codePointAt(0)!;
        if (d !== 0) return d;
    }
    return x.length - y.length;
};

/**
 * A JSON value as `insert_profile_option` writes it into `extra`: a string as
 * it is, a boolean as `true` / `false`, a number in digits; anything else is
 * not written. A number Rust prints apart from JS (`1e21`, `8443.5`) reads
 * back as no port and no scheme on both sides.
 */
const loaderOptionText = (value: unknown): string | undefined => {
    if (typeof value === 'string') return value;
    if (typeof value === 'boolean' || typeof value === 'number') return String(value);
    return undefined;
};

/**
 * The `tls_mode` that `profile_loader::profile_connection_extra`
 * hands AeroCloud, MCP and the CLI: the scheme the preset lends first, then
 * the profile's options in key order, each spelling overwriting the last, a
 * blank `tls_mode` skipped and an `ftpsMode` never replacing a mode already
 * set (`insert_profile_option`). Mirrors that Rust function.
 */
const loaderConnectionOptions = (
    options: unknown, lentScheme: string | undefined,
): { tlsMode?: string } => {
    const extra: Record<string, string> = {};
    if (lentScheme !== undefined && rustTrim(lentScheme) !== '') extra.tls_mode = lentScheme;
    const saved = options && typeof options === 'object' ? options as Record<string, unknown> : {};
    for (const key of Object.keys(saved).sort(byCodePoint)) {
        const canonical = loaderOptionKey(key);
        if (canonical !== 'tls_mode') continue;
        if (key === 'ftpsMode' && canonical in extra) continue;
        const text = loaderOptionText(saved[key]);
        if (text === undefined) continue;
        if (rustTrim(text) === '') continue;
        extra[canonical] = text;
    }
    return { tlsMode: extra.tls_mode };
};

/** The WebDAV preset a provider id names, as `connection_manifest::preset` finds it. */
const webDavPreset = (providerId: string | undefined) => {
    const preset = providerId ? getConnectionPreset(providerId) : undefined;
    return preset?.protocol === 'webdav' ? preset : undefined;
};

/**
 * The port a WebDAV connect opens when it gets none (`effective_port`): the
 * preset's (4443 for MEGAcmd, 1900 for Filen Desktop), else WebDAV's 443.
 * Mirrors the Rust `ProviderConfig::default_port`.
 */
const presetWebDavPort = (providerId: string | undefined): number => {
    const port = (webDavPreset(providerId)?.defaults as Record<string, unknown> | undefined)?.port;
    return typeof port === 'number' && Number.isInteger(port) && port >= 0 && port <= 65535 ? port : 443;
};

/**
 * The server a preset puts in an empty host (`apply_webdav_profile_defaults`,
 * which `profile_connection_extra` runs for AeroCloud, MCP and the CLI), or
 * undefined when the host is not empty or the preset has none.
 */
const presetWebDavServer = (providerId: string | undefined, host: string): string | undefined => {
    if (rustTrim(host)) return undefined;
    const preset = webDavPreset(providerId);
    if (!preset || preset.generic) return undefined;
    const server = (preset.defaults as Record<string, unknown>).server;
    return typeof server === 'string' && rustTrim(server) ? rustTrim(server) : undefined;
};

/**
 * The `extra` each surface hands the WebDAV connect. The GUI sends the preset
 * id and the saved scheme alone (`connectTlsMode`); AeroCloud, MCP and the
 * CLI build theirs in `profile_loader::profile_connection_extra`, which also
 * lends a preset's default (`webdavScheme: http` for MEGAcmd and Filen
 * Desktop) to a profile that saves none, a relaxed default only when the
 * preset owns the profile's address (`presetOwnsProfileAddress`). The scheme
 * moves the port only where the URL reads none (a `://` in a path or a
 * query): `nas.home/dav?next=https://x` on 8443 is 80 on `http` and 443 on
 * `auto`; the preset id gives a missing port the preset's (4443 for
 * MEGAcmd). Mirrors the Rust `webdav_surface_extras`.
 */
const webDavSurfaceExtras = (server: ServerProfile): { gui: SurfaceExtra; loader: SurfaceExtra } => {
    const providerId = server.providerId === undefined ? undefined : rustTrim(server.providerId) || undefined;
    const gui = { tlsMode: connectTlsMode('webdav', server.options), providerId };
    const presetId = canonicalPresetId(server.providerId);
    const preset = presetId ? getConnectionPreset(presetId) : undefined;
    const fallback = preset?.protocol === 'webdav'
        ? (preset.defaults as Record<string, unknown>).webdavScheme
        : undefined;
    const lent = typeof fallback === 'string'
        && (!isRelaxedValue('webdavScheme', fallback) || presetOwnsProfileAddress({ ...server, protocol: 'webdav' }));
    const loader = loaderConnectionOptions(server.options, lent ? fallback : undefined);
    return { gui, loader: { ...loader, providerId } };
};

/**
 * The server field the key reads its host from: `{username}` filled as the
 * connect fills it (`expandUsernameInWebDavUrl`), so a template keys as the
 * host it names; a user name it refuses (one the host cannot take) leaves the
 * field as it is, since the connect opens nothing. Mirrors the Rust
 * `key_host_source`.
 */
const keyHostSource = (host: string, username: string): string =>
    expandUsernameInWebDavUrl(host, username) ?? host;

/**
 * The account part of a WebDAV key that carries an optional port: `:` written
 * `%3A`, so a user name never reads as a port (`8443:alice` on 443 is not
 * `alice` on 8443). The name is lowercased (`normalizeUser`), so an upper-case
 * `%3A` comes from a `:` alone: `8443%3Aalice` keys as `8443%3aalice`. A
 * profile with no user name keys by its id. Mirrors the Rust
 * `webdav_key_account`.
 */
const webDavKeyAccount = (userNorm: string | undefined, id: string): string =>
    userNorm ? userNorm.replace(/:/g, '%3A') : `id:${id}`;

/**
 * The host (without its port) a WebDAV profile connects to and the ports the
 * surfaces open for it on main, each read through that surface's own code:
 * AeroCloud (`aeroCloudWebDavPort`), the GUI from My Servers
 * (`guiSavedWebDavPort`), the GUI form (`guiFormWebDavPort`), MCP and the CLI
 * (`cliWebDavPort`). One port when every surface that builds a URL opens the same;
 * else every surface's port in that fixed order, `undefined` for a surface
 * that builds none, so two profiles share a key only when each surface opens
 * them on the same port (the same set in another order is two servers). A
 * scheme the connect does not know builds no URL (`webDavUrlPort`); with no
 * URL from any surface the port is the one written after the host, else the
 * scheme's, else the port field. The port is kept out of the host so `:8443`
 * in the host and in the port field key alike. #1712 moves every reader to
 * `util::endpoint::read_server_field`, and the ports become one. Mirrors the
 * Rust `effective_webdav_endpoint`.
 */
const effectiveWebDavEndpoint = (
    server: ServerProfile,
): { host: string; ports: Array<number | undefined> } => {
    // A WebDAV key keeps `www.`: `www.example.com` and `example.com` can be
    // two servers (`hostAuthority`, not `normalizeHost`).
    const normalized = hostAuthority(keyHostSource(server.host ?? '', server.username ?? ''));
    // The last `:` splits off the port when what follows is digits only
    // (none: `foo:` is `foo` with no port) and a host stands before it, as
    // the Rust `rsplit_once(':')` does.
    const embedded = /^(.+):(\d*)$/.exec(normalized);
    const host = embedded ? embedded[1] : normalized;
    const written = embedded && embedded[2] !== '' ? Number(embedded[2]) : undefined;
    const raw = server.host ?? '';
    const field = server.port || 0;
    const username = server.username ?? '';
    const { gui, loader } = webDavSurfaceExtras(server);
    const surfaces = [
        aeroCloudWebDavPort(raw, field, username, loader),
        guiSavedWebDavPort(raw, field, username, gui),
        guiFormWebDavPort(raw, field, username, gui),
        cliWebDavPort(raw, field, username, loader),
    ];
    const opened = new Set(surfaces.filter((port): port is number => port !== undefined));
    if (opened.size === 0) return { host, ports: [written ?? webDavSchemePort(raw) ?? (field || defaultWebDavPort(raw))] };
    return { host, ports: opened.size === 1 ? [...opened] : surfaces };
};

/**
 * The port part of a WebDAV key (`effectiveWebDavEndpoint`): none for 443 that
 * every surface opens, the port when they agree on another, else every
 * surface's port in the fixed order joined by `~`, `-` for a surface that
 * opens none. Mirrors the Rust `webdav_port_label`.
 */
const webDavPortLabel = (ports: Array<number | undefined>): string | undefined =>
    ports.length === 1 && ports[0] === 443 ? undefined : ports.map((port) => port ?? '-').join('~');

/**
 * Compute the canonical dedup key for `server`. See the Phase 4 handoff for
 * the per-category formula. The fallback is `id:<profileId>` so distinct
 * profiles never collapse by mistake.
 */
/** The workspace a native Dosya profile reads: `workspace_id` or `workspace`
 *  (CLI options, launch URLs), or `bucket` (the connection form and the
 *  rclone import). Mirrors the Rust `dosya_workspace`. */
export const dosyaWorkspace = (options: ServerProfile['options']): string | undefined => {
    const saved = (options ?? {}) as Record<string, unknown>;
    for (const key of ['workspace_id', 'workspace', 'bucket']) {
        const value = saved[key];
        if (typeof value === 'string') {
            const trimmed = rustTrim(value);
            if (trimmed) return trimmed;
        }
    }
    return undefined;
};

/** `options` with the workspace set to `workspace` (cleared when empty) in
 *  every key [`dosyaWorkspace`] reads, so no older value outlives a change.
 *  `bucket` is the one a connect sends. */
export const withDosyaWorkspace = (options: ServerProfile['options'], workspace: string) => {
    const value = rustTrim(workspace);
    return { ...options, workspace_id: value || undefined, workspace: undefined, bucket: value };
};

/**
 * The server an S3 connection of `server` opens, read by the resolver the
 * connection uses (`s3ConnectUrl`): the endpoint option before the server
 * field, the port only when it is not the normal one of its scheme. Undefined
 * when the profile names no server, or one that opens nothing. Only an Amazon
 * S3 profile means Amazon without an address. Mirrors the Rust `s3_server`.
 */
const s3Server = (server: ServerProfile, providerId: string | undefined): string | undefined => {
    const url = s3ConnectUrl({ ...server, providerId });
    if (url === null) {
        const preset = getConnectionPreset(providerId ?? '');
        const amazon = preset?.id === 'amazon-s3';
        const named = (!preset || preset.generic) && !!rustTrim(server.host ?? '');
        return amazon || named ? 's3.amazonaws.com' : undefined;
    }
    try {
        return normalizeHost(new URL(url).host) || undefined;
    } catch {
        return undefined;
    }
};

/**
 * The preset a Custom S3 profile (or one with no preset id) belongs to by the
 * server it opens (`s3Server`): one access key on one service is one account,
 * whichever form saved the profile. Undefined for a host outside the shared
 * table, for a preset that is itself keyed by its host, and without an access
 * key, when nothing says that two profiles are one account. Mirrors the Rust
 * `s3_preset_of_address`.
 */
const s3PresetOfAddress = (server: ServerProfile, providerId: string | undefined): string | undefined => {
    if (!rustTrim(server.username ?? '')) return undefined;
    const preset = s3ProviderForHost((s3Server(server, providerId) ?? '').split(':')[0]);
    return isS3Preset(preset) ? preset : undefined;
};

export const getStorageDedupKey = (server: ServerProfile): string => {
    const proto = (server.protocol || 'ftp') as ProviderType;
    // A stored alias (`fastly-object-storage`) keys like its preset, or one
    // account counts twice, once per spelling. Mirrors the Rust `dedup_key`.
    const saved = canonicalPresetId(server.providerId) ?? undefined;
    const canonical = proto === 's3' && !isS3Preset(saved) ? s3PresetOfAddress(server, saved) ?? saved : saved;
    // A generic Nextcloud profile on a hosted preset's domain is that preset's
    // drive: it keys like the preset, as in the Rust `dedup_key`, or the profile
    // saved before the preset existed and the one an rclone import names after
    // the host count one account twice.
    const hostedPreset = canonical === 'nextcloud' && proto === 'webdav'
        ? hostedNextcloudPresetForHost(keyHostSource(server.host ?? '', server.username ?? ''))
        : undefined;
    const providerId = hostedPreset
        ? (canonicalPresetId(hostedPreset) ?? hostedPreset)
        : (canonical && LEGACY_HOSTED_NEXTCLOUD_IDS[canonical]) ?? canonical;
    const userNorm = normalizeUser(server.username);
    const userOrId = userNorm || `id:${server.id}`;

    // Family-based dedup wins when both family + dedup-able username exist.
    const family = dedupFamily(providerId, proto);
    if (family && userNorm) {
        return `family:${family}:${userNorm}`;
    }

    if (OAUTH_PROTOCOLS.includes(proto)) {
        const pid = providerId || proto;
        return `oauth:${pid}:${userOrId}`;
    }

    if (proto === 'webdav') {
        if (providerId === 'puter-webdav') {
            const account = puterAccount(server.host);
            // The account path is the drive identity, whichever auth method
            // the profile uses: password and token profiles of one account
            // must produce the same key.
            if (account) return `webdav:puter-webdav:${account}`;
            // Token auth shares the literal username `-token`; with no
            // account path two Puter profiles cannot be told apart, so they
            // must not collapse into one drive.
            if (userNorm === '-token') return `id:${server.id}`;
            return `webdav:puter-webdav:${userOrId}`;
        }
        if (isUserHostedWebDavPreset(providerId)) {
            const { host, ports } = effectiveWebDavEndpoint({ ...server, providerId });
            const label = webDavPortLabel(ports);
            const portPart = label === undefined ? '' : `:${label}`;
            return `webdav:${providerId}:${host}${portPart}:${webDavKeyAccount(userNorm, server.id)}`;
        }
        // A hosted Nextcloud preset is keyed by its account, not by its host.
        // A port other than the default names another endpoint, so it stays in
        // the key: the port the connection reaches (`webDavPortLabel`), 443
        // being one drive with no port at all, another port another, both when
        // the surfaces disagree. A preset whose accounts live on separate
        // regional servers (`hostedPresetHasRegionalServers`) keeps the server
        // too: one username on two of them is two accounts. Mirrors the Rust
        // `dedup_key`.
        if (providerId && HOSTED_NEXTCLOUD_PRESET_DOMAINS.some(([, id]) => id === providerId)) {
            const { host, ports } = effectiveWebDavEndpoint({ ...server, providerId });
            const serverPart = hostedPresetHasRegionalServers(providerId) ? `${host}:` : '';
            const label = webDavPortLabel(ports);
            return label === undefined
                ? `webdav:${providerId}:${serverPart}${webDavKeyAccount(userNorm, server.id)}`
                : `webdav:${providerId}:${serverPart}${label}:${webDavKeyAccount(userNorm, server.id)}`;
        }
        if (isWebDavPreset(providerId)) {
            return `webdav:${providerId}:${userOrId}`;
        }
        // A server of no preset is its host and the port the connection
        // opens (`webDavPortLabel`), 443 left out as for the user-hosted
        // presets: the same host on another port is another server and
        // another quota.
        const { host, ports } = effectiveWebDavEndpoint({ ...server, providerId });
        const label = webDavPortLabel(ports);
        const portPart = label === undefined ? '' : `:${label}`;
        return `webdav-host:${host}${portPart}:${webDavKeyAccount(userNorm, server.id)}`;
    }

    if (proto === 's3') {
        // One Telnyx account is one storage, whichever regional host it names.
        if (isTelnyxS3Profile(server)) {
            return `s3:telnyx:${accessKeyHash(telnyxStorageAccount(server.username))}`;
        }
        const hash = accessKeyHash(server.username);
        if (isS3Preset(providerId)) {
            return `s3:${providerId}:${hash}`;
        }
        // A server of no preset is the address the connection opens, its port
        // included: two gateways on one host are two storages. Without an
        // address nothing says that two profiles are one account.
        const address = s3Server(server, providerId);
        return address ? `s3-host:${address}:${hash}` : `id:${server.id}`;
    }

    if (proto === 'azure') {
        return `azure:${userOrId}`;
    }

    if (proto === 'aerocloud') {
        return `aerocloud:${server.id}`;
    }

    // Native Dosya: keyed by the workspace (the key is in the vault, and the
    // profile holds no user). Mirrors the Rust `dedup_key`.
    if (proto === 'dosya') {
        const raw = dosyaWorkspace(server.options);
        const workspace = raw ? asciiLower(raw) : undefined;
        return workspace ? `api:dosya:${workspace}` : `id:${server.id}`;
    }

    if (NATIVE_API_PROTOCOLS.includes(proto)) {
        const pid = providerId || proto;
        return `api:${pid}:${userOrId}`;
    }

    // Proton Drive, through the official CLI or the native client: one
    // account is one drive (mirrors the Rust `dedup_key`).
    if (proto === 'proton') {
        return `api:proton:${userOrId}`;
    }

    if (proto === 'ftp' || proto === 'ftps' || proto === 'sftp' || proto === 'scp') {
        const host = normalizeHost(server.host);
        const port = server.port || defaultPort(proto);
        // SFTP and SCP reach the same SSH server: one storage, one key.
        const family = proto === 'scp' ? 'sftp' : proto;
        return `host:${family}:${host}:${port}:${userOrId}`;
    }

    return `id:${server.id}`;
};

export interface ProtocolBreakdownRow {
    protocolClass: ProtocolClass;
    profiles: number;
    unique: number;
    used: number;
    total: number;
    quotaCount: number;
}

export interface DedupAggregate {
    profiles: number;
    uniqueCount: number;
    totalUsed: number;
    totalTotal: number;
    dedupedQuotaCount: number;
    byProtocolClass: ProtocolBreakdownRow[];
}

/**
 * Aggregate a list of profiles. Quotes sum once per dedup key; when two
 * profiles in the same group disagree on `used`/`total`, the maximum is taken
 * (conservative: never undercounts).
 */
export const aggregateByDedupKey = (servers: ServerProfile[]): DedupAggregate => {
    interface Bucket {
        used: number;
        total: number;
        classes: Set<ProtocolClass>;
    }
    const buckets = new Map<string, Bucket>();
    const classProfileCount = new Map<ProtocolClass, number>();
    const classBucketKeys = new Map<ProtocolClass, Set<string>>();

    for (const server of servers) {
        const key = getStorageDedupKey(server);
        // Profile-aware: crypt-overlay profiles group under the shared "Crypt"
        // family in the breakdown (the quota dedup key is unaffected: it still
        // keys off the underlying backend host/bucket).
        // SCP counts with SFTP, as `classify` does in the Rust twin: the same
        // SSH server whichever of the two reaches it.
        const profileClass = getProfileProtocolClass(server);
        const cls: ProtocolClass = profileClass === 'SCP' ? 'SFTP' : profileClass;
        classProfileCount.set(cls, (classProfileCount.get(cls) || 0) + 1);
        const ks = classBucketKeys.get(cls) || new Set<string>();
        ks.add(key);
        classBucketKeys.set(cls, ks);

        let bucket = buckets.get(key);
        if (!bucket) {
            bucket = { used: 0, total: 0, classes: new Set<ProtocolClass>() };
            buckets.set(key, bucket);
        }
        bucket.classes.add(cls);

        // The same reading as the row above the footer: a manual total wins,
        // with a figure read before or without, and a figure the server took
        // back does not count. One profile may know the used space and another
        // the total of the same storage.
        const quota = quotaView(server);
        if ('used' in quota) bucket.used = Math.max(bucket.used, quota.used);
        if ('total' in quota) bucket.total = Math.max(bucket.total, quota.total);
    }

    let totalUsed = 0;
    let totalTotal = 0;
    let dedupedQuotaCount = 0;
    for (const bucket of buckets.values()) {
        if (bucket.total > 0) {
            totalUsed += bucket.used;
            totalTotal += bucket.total;
            dedupedQuotaCount += 1;
        }
    }

    const breakdown: ProtocolBreakdownRow[] = [];
    for (const [cls, profileCount] of classProfileCount) {
        const keys = classBucketKeys.get(cls) || new Set<string>();
        let used = 0;
        let total = 0;
        let quotaCount = 0;
        for (const k of keys) {
            const b = buckets.get(k);
            if (b && b.total > 0) {
                used += b.used;
                total += b.total;
                quotaCount += 1;
            }
        }
        breakdown.push({
            protocolClass: cls,
            profiles: profileCount,
            unique: keys.size,
            used,
            total,
            quotaCount,
        });
    }

    breakdown.sort((a, b) => {
        if (a.total === 0 && b.total === 0) return a.protocolClass.localeCompare(b.protocolClass);
        if (a.total === 0) return 1;
        if (b.total === 0) return -1;
        return b.total - a.total;
    });

    return {
        profiles: servers.length,
        uniqueCount: buckets.size,
        totalUsed,
        totalTotal,
        dedupedQuotaCount,
        byProtocolClass: breakdown,
    };
};
