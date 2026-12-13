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
} from '../types';
import { canonicalPresetId } from '../providers/connectionManifest';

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
]);

/** Lowercase, trim, strip scheme, userinfo, www., path, query and fragment. */
export const normalizeHost = (raw: string | undefined): string => {
    if (!raw) return '';
    let s = raw.trim().toLowerCase();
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
    if (s.startsWith('www.')) {
        s = s.slice(4);
    }
    return s;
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
    const trimmed = raw.trim();
    if (!trimmed) return undefined;
    if (looksLikeOpaqueToken(trimmed)) return undefined;
    return trimmed.toLowerCase();
};

/**
 * Cross-protocol provider families. Koofr (WebDAV + REST), OpenDrive (WebDAV
 * + REST), pCloud (WebDAV + OAuth), Yandex Disk (WebDAV + OAuth + Object
 * Storage), FileLu (WebDAV + REST) all expose the same physical disk through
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
    if (
        providerId === 'yandex-storage-webdav'
        || providerId === 'yandex-storage'
        || providerId === 'yandexdisk'
    ) return 'yandex';
    if (protocol === 'yandexdisk') return 'yandex';
    if (providerId === 'filelu-webdav' || providerId === 'filelu') return 'filelu';
    if (protocol === 'filelu') return 'filelu';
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

const accessKeyHash = (accessKey: string): string => {
    return fastHashHex((accessKey || '').trim()).slice(0, 16);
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
    const trimmed = (rawHost || '').trim();
    const sep = trimmed.indexOf('://');
    if (sep < 0) return undefined;
    const scheme = trimmed.slice(0, sep).toLowerCase();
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
    let s = rawHost.trim().toLowerCase();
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
    const bare = authority.split(':')[0].replace(/\.+$/, '');
    return HOSTED_NEXTCLOUD_PRESET_DOMAINS
        .find(([domain]) => bare === domain || bare.endsWith(`.${domain}`))?.[1];
};

/**
 * The port `cloud_provider_factory::parse_server_field` reads in a server
 * field: after a bracketed IPv6 host; else, when the field has a `/`, after
 * the host, then the last `:digits` after the first `/` (query and fragment
 * included); else after the last `:`. A port is what a Rust `u16` parses:
 * ASCII digits, a leading `+` allowed, at most 65535. Mirrors the Rust.
 */
const serverFieldPort = (server: string): number | undefined => {
    const asPort = (text: string): number | undefined =>
        /^\+?\d+$/.test(text) && Number(text) <= 65535 ? Number(text) : undefined;
    if (server.startsWith('[')) {
        const end = server.indexOf(']');
        if (end !== -1) {
            const rest = server.slice(end + 1);
            return rest.startsWith(':') ? asPort(rest.slice(1).split('/')[0]) : undefined;
        }
    }
    const slash = server.indexOf('/');
    if (slash !== -1) {
        const hostPart = server.slice(0, slash);
        const hostColon = hostPart.lastIndexOf(':');
        const hostPort = hostColon === -1 ? undefined : asPort(hostPart.slice(hostColon + 1));
        if (hostPort !== undefined) return hostPort;
        const colon = server.lastIndexOf(':');
        return colon > slash ? asPort(server.slice(colon + 1)) : undefined;
    }
    const colon = server.lastIndexOf(':');
    return colon === -1 ? undefined : asPort(server.slice(colon + 1));
};

/**
 * The port AeroCloud opens for a WebDAV host with no scheme, read as the
 * connect reads it: `cloud_provider_factory::server_with_profile_port` writes
 * the port field after a host with no `:` of its own, and `parse_server_field`
 * (`serverFieldPort`) reads the server field so made. A host with a `:` is
 * read alone, its port field never used: `h.test/dav:123` opens 123, as does
 * `h.test/dav?v=a:123` and `h.test/dav:+123`, while `h.test/dav:123 ` (a
 * trailing space) and `h.test/dav:99999` read no port and open the default.
 * A port of `0` is the default too, as `ProviderConfig::effective_port`
 * reads it. On main the GUI, MCP and the CLI open the port field instead
 * (`effectiveWebDavEndpoint`); #1712 moves every reader to
 * `util::endpoint::read_server_field`, and this reading goes with it.
 * Mirrors the Rust `aerocloud_webdav_port`.
 */
const aeroCloudWebDavPort = (rawHost: string, fieldPort: number): number => {
    const server = fieldPort && rawHost && !rawHost.includes(':') ? `${rawHost}:${fieldPort}` : rawHost;
    return serverFieldPort(server) || defaultWebDavPort(rawHost);
};

/**
 * The host (without its port) and the port a WebDAV profile connects to, with
 * the port another surface opens when the two differ. A port written after
 * the host wins; a host with a scheme is the URL as it is, so its port is the
 * scheme's and the port field is not used. A host without a scheme is where
 * the surfaces part on main: AeroCloud opens the port at the end of its path
 * (`aeroCloudWebDavPort`), the GUI, MCP and the CLI open the port field, else
 * 443. The first is the port, the second comes back as `otherPort` when it
 * differs, so two profiles any surface reaches on different ports never share
 * a key. The port is kept out of the host so `:8443` in the host and in the
 * port field key alike. Mirrors the Rust `effective_webdav_endpoint`.
 */
const effectiveWebDavEndpoint = (
    server: ServerProfile,
): { host: string; port: number; otherPort?: number } => {
    const normalized = normalizeHost(server.host);
    // The last `:` splits off the port when what follows is digits only
    // (none: `foo:` is `foo` with no port) and a host stands before it, as
    // the Rust `rsplit_once(':')` does.
    const embedded = /^(.+):(\d*)$/.exec(normalized);
    const host = embedded ? embedded[1] : normalized;
    const written = embedded && embedded[2] !== '' ? Number(embedded[2]) : undefined;
    const fixed = written ?? webDavSchemePort(server.host);
    if (fixed !== undefined) return { host, port: fixed };
    const fieldPort = server.port || defaultWebDavPort(server.host);
    // A scheme the connect does not know is no path port either: its `//`
    // is not a path.
    const raw = server.host ?? '';
    if (raw.includes('://')) return { host, port: fieldPort };
    const port = aeroCloudWebDavPort(raw, server.port || 0);
    return port === fieldPort ? { host, port } : { host, port, otherPort: fieldPort };
};

/**
 * The port part of a WebDAV key: none for 443 that every surface opens, the
 * port when they agree on another, `aerocloud~other` when they differ
 * (`effectiveWebDavEndpoint`), 443 included. Mirrors the Rust
 * `webdav_port_label`.
 */
const webDavPortLabel = (port: number, otherPort?: number): string | undefined => {
    if (otherPort !== undefined) return `${port}~${otherPort}`;
    return port === 443 ? undefined : String(port);
};

/**
 * Compute the canonical dedup key for `server`. See the Phase 4 handoff for
 * the per-category formula. The fallback is `id:<profileId>` so distinct
 * profiles never collapse by mistake.
 */
export const getStorageDedupKey = (server: ServerProfile): string => {
    const proto = (server.protocol || 'ftp') as ProviderType;
    // A stored alias (`fastly-object-storage`) keys like its preset, or one
    // account counts twice, once per spelling. Mirrors the Rust `dedup_key`.
    const canonical = canonicalPresetId(server.providerId) ?? undefined;
    // A generic Nextcloud profile on a hosted preset's domain is that preset's
    // drive: it keys like the preset, as in the Rust `dedup_key`, or the profile
    // saved before the preset existed and the one an rclone import names after
    // the host count one account twice.
    const hostedPreset = canonical === 'nextcloud' && proto === 'webdav'
        ? hostedNextcloudPresetForHost(server.host)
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
            const { host, port, otherPort } = effectiveWebDavEndpoint(server);
            const label = webDavPortLabel(port, otherPort);
            const portPart = label === undefined ? '' : `:${label}`;
            return `webdav:${providerId}:${host}${portPart}:${userOrId}`;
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
            const { host, port, otherPort } = effectiveWebDavEndpoint(server);
            const serverPart = hostedPresetHasRegionalServers(providerId) ? `${host}:` : '';
            const label = webDavPortLabel(port, otherPort);
            return label === undefined
                ? `webdav:${providerId}:${serverPart}${userOrId}`
                : `webdav:${providerId}:${serverPart}${label}:${userOrId}`;
        }
        if (isWebDavPreset(providerId)) {
            return `webdav:${providerId}:${userOrId}`;
        }
        // A server of no preset is its host and the port the connection
        // opens (`webDavPortLabel`), 443 left out as for the user-hosted
        // presets: the same host on another port is another server and
        // another quota.
        const { host, port, otherPort } = effectiveWebDavEndpoint(server);
        const label = webDavPortLabel(port, otherPort);
        const portPart = label === undefined ? '' : `:${label}`;
        return `webdav-host:${host}${portPart}:${userOrId}`;
    }

    if (proto === 's3') {
        const hash = accessKeyHash(server.username);
        if (isS3Preset(providerId)) {
            return `s3:${providerId}:${hash}`;
        }
        return `s3-host:${normalizeHost(server.host)}:${hash}`;
    }

    if (proto === 'azure') {
        return `azure:${userOrId}`;
    }

    if (proto === 'aerocloud') {
        return `aerocloud:${server.id}`;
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
        used?: number;
        total?: number;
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
            bucket = { classes: new Set<ProtocolClass>() };
            buckets.set(key, bucket);
        }
        bucket.classes.add(cls);

        const quota = server.lastQuota;
        if (quota && quota.total > 0 && typeof quota.used === 'number') {
            bucket.used = Math.max(bucket.used ?? 0, quota.used);
            bucket.total = Math.max(bucket.total ?? 0, quota.total);
        }
    }

    let totalUsed = 0;
    let totalTotal = 0;
    let dedupedQuotaCount = 0;
    for (const bucket of buckets.values()) {
        if (typeof bucket.used === 'number' && typeof bucket.total === 'number' && bucket.total > 0) {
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
            if (b && typeof b.used === 'number' && typeof b.total === 'number' && b.total > 0) {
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
