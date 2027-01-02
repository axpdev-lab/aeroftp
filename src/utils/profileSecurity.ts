// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * Saved-profile options that turn off a check the connection would otherwise
 * make, read from `src/shared/profile-security-relaxations.json`, the same
 * table the backend reads (`src-tauri/src/profile_security.rs`). Every import
 * brings these in their safe state unless the user keeps them on purpose
 * (#1506 Requested 188 and 198).
 */

import table from '../shared/profile-security-relaxations.json';
import { connectionManifest, connectionProtocol, getConnectionPreset } from '../providers/connectionManifest';
import { rustTrim } from './rustText';

interface RelaxationRule {
    key: string;
    /** Other spellings the connection loader reads as the same option. */
    aliases?: string[];
    unsafe: Array<string | boolean>;
    /** Stored explicitly in the safe state, so no preset default or auto rule brings the relaxed value back. */
    safe: string | boolean;
    loopbackExempt: boolean;
    /** Speaks of the profile's own address alone, so loopback exempts it on Swift too. */
    ownAddressOnly?: boolean;
}

/** The i18n key that names each option of `src/shared/profile-security-relaxations.json`. */
export const RELAXATION_LABEL_KEYS: Record<string, string> = {
    verifyCert: 'settings.importSecurityVerifyCert',
    allowCleartextEndpoint: 'settings.importSecurityCleartextEndpoint',
    allowCleartextStorage: 'settings.importSecurityCleartextStorage',
    allowCleartextAuth: 'settings.importSecurityCleartextAuth',
    webdavScheme: 'settings.importSecurityPlainHttp',
    trustPasvAddress: 'settings.importSecurityPasvAddress',
    trustUnknownHosts: 'settings.importSecurityUnknownHostKeys',
};

/** One option of a profile that relaxes a security check. */
export interface Relaxation {
    key: string;
    value: string;
}

/** The parts of a saved profile the rules read. */
export interface ProfileSecurityInput {
    host?: string;
    port?: number;
    providerId?: string;
    protocol?: string;
    options?: Record<string, unknown> | null;
}

/** The rule a WebDAV host's `http://` prefix belongs to. */
const WEBDAV_SCHEME_KEY = 'webdavScheme';
const hostIsPlainHttp = (host: string | undefined): boolean => /^\s*http:\/\//i.test(host ?? '');

const rules = (table as unknown as { relaxations: RelaxationRule[] }).relaxations;

const matches = (actual: unknown, unsafeValue: string | boolean): boolean => {
    if (typeof actual === 'string' && typeof unsafeValue === 'string') {
        return actual.trim().toLowerCase() === unsafeValue.toLowerCase();
    }
    return actual === unsafeValue;
};

/**
 * Whether an endpoint reaches this machine's loopback interface, judged on the
 * host the URL parser reaches (as `util::endpoint_stays_on_this_machine`), so
 * `http://evil.example#@127.0.0.1` is not loopback.
 */
export const endpointStaysOnThisMachine = (endpoint: string): boolean => {
    const trimmed = endpoint.trim();
    if (!trimmed) return false;
    let host: string;
    try {
        host = new URL(trimmed.includes('://') ? trimmed : `http://${trimmed}`).hostname.toLowerCase();
    } catch {
        return false;
    }
    if (host === 'localhost' || host === '[::1]' || host === '::1') return true;
    const octets = host.split('.');
    return octets.length === 4 && octets[0] === '127' && octets.every(o => /^\d{1,3}$/.test(o));
};

const spellings = (rule: RelaxationRule): string[] => [rule.key, ...(rule.aliases ?? [])];

/** The host a URL parser reaches for `endpoint`, lowercase, or undefined. */
const endpointHost = (endpoint: string): string | undefined => {
    const trimmed = endpoint.trim();
    if (!trimmed) return undefined;
    try {
        return new URL(trimmed.includes('://') ? trimmed : `http://${trimmed}`).hostname.toLowerCase() || undefined;
    } catch {
        return undefined;
    }
};

/**
 * Whether `value` for option `key` is one the table calls relaxed, the test a
 * preset default has to pass before it is applied off the preset's address.
 * Mirrors the Rust `profile_security::is_relaxed_value`.
 */
export const isRelaxedValue = (key: string, value: unknown): boolean =>
    rules.some(rule => spellings(rule).includes(key) && rule.unsafe.some(u => matches(value, u)));

/**
 * Whether a saved profile's preset defaults may be applied when its
 * connection is built (`profile_connection_extra`): the profile names no
 * preset of its protocol, or every address it names (its host and its
 * `options.endpoint`) stays on this machine or is the preset's own host (its
 * `server` or `endpoint` default). Mirrors the Rust
 * `profile_security::preset_owns_profile_address`.
 */
export const presetOwnsProfileAddress = (profile: {
    protocol?: string | null;
    providerId?: string | null;
    host?: string | null;
    options?: object | null;
}): boolean => {
    const preset = profile.providerId ? getConnectionPreset(profile.providerId) : undefined;
    const token = profile.protocol ? (connectionProtocol(profile.protocol)?.token ?? profile.protocol) : undefined;
    if (!preset || (token !== undefined && preset.protocol !== token)) return true;
    const defaults = preset.defaults as Record<string, unknown>;
    const own = ['server', 'endpoint']
        .map(key => defaults[key])
        .filter((value): value is string => typeof value === 'string')
        .map(endpointHost)
        .filter((host): host is string => host !== undefined);
    const options = (profile.options ?? {}) as Record<string, unknown>;
    return [profile.host, typeof options.endpoint === 'string' ? options.endpoint : undefined]
        .filter((address): address is string => typeof address === 'string')
        // `str::trim`, as the Rust `profile_addresses` reads them.
        .map(address => rustTrim(address))
        .filter(address => address !== '')
        .every(address => endpointStaysOnThisMachine(address) || own.includes(endpointHost(address) ?? '\0'));
};

/**
 * The value the connection loader ends up with for a guarded option: it reads
 * every spelling the table lists and applies them in key order, so the last
 * spelling present wins (`trust_pasv_address` over `trustPasvAddress`). The GUI
 * builds its connection from this value, the same one the import guard
 * compares (`profile_import_plan::same_target`), so a profile carrying two
 * spellings cannot connect one way and be judged the other (CodeRabbit on #1524).
 */
export const loadedOption = (options: object | null | undefined, key: string): unknown => {
    if (!options || typeof options !== 'object') return undefined;
    const values = options as Record<string, unknown>;
    const rule = rules.find(r => r.key === key);
    const present = (rule ? spellings(rule) : [key])
        .filter(k => k in values)
        .filter(k => values[k] !== null && ['string', 'boolean', 'number'].includes(typeof values[k]))
        .sort();
    return present.length > 0 ? values[present[present.length - 1]] : undefined;
};

/** The WebDAV scheme under every spelling the loader accepts. */
export const loadedWebdavScheme = (options: object | null | undefined): string | undefined => {
    const value = loadedOption(options, 'webdavScheme');
    return typeof value === 'string' ? value : undefined;
};

/** Hydrate one canonical spelling per guarded option and drop competing aliases. */
export const canonicalOptionsForEdit = (options: object | null | undefined, protocol?: string): Record<string, unknown> => {
    const normalized = { ...(options ?? {}) } as Record<string, unknown>;
    for (const rule of rules) {
        if (rule.key === 'webdavScheme' && protocol && protocol !== 'webdav' && protocol !== 'webdavs') continue;
        const value = loadedOption(options, rule.key);
        for (const key of spellings(rule)) delete normalized[key];
        if (value !== undefined) normalized[rule.key] = value;
    }
    return normalized;
};

/** `options` without a guarded option, under every spelling the loader reads. */
export const optionsWithout = (options: object | null | undefined, key: string): Record<string, unknown> => {
    const rest = { ...(options ?? {}) } as Record<string, unknown>;
    const rule = rules.find(r => r.key === key);
    for (const spelling of rule ? spellings(rule) : [key]) delete rest[spelling];
    return rest;
};

/** An off-by-default switch, read as the providers read it: on only for `true`. */
export const loadedOptionOn = (options: object | null | undefined, key: string): boolean => {
    const value = loadedOption(options, key);
    return value === true || value === 'true';
};

/** The certificate check, read as the providers read it: off only for `false`. */
export const loadedCertificateCheck = (options: object | null | undefined): boolean => {
    const value = loadedOption(options, 'verifyCert');
    return !(value === false || value === 'false');
};

/**
 * The relaxing options of a profile. The loopback exemption holds only when
 * every address the profile names (its `host` and its `options.endpoint`)
 * stays on this machine, and every spelling the connection loader reads counts.
 */
export const securityRelaxations = (profile: ProfileSecurityInput): Relaxation[] => {
    const options: Record<string, unknown> = profile.options && typeof profile.options === 'object' ? profile.options : {};
    // The preset as the connection loader derives it: the providerId, or the
    // one a protocol alias names (a bare `blomp` protocol is the Blomp preset).
    const presetId = profile.providerId
        ?? (profile.protocol ? connectionManifest.aliases[profile.protocol.trim().toLowerCase()]?.providerId : undefined);
    // A preset applies only to its own protocol, as the loader checks.
    const preset = presetId ? getConnectionPreset(presetId) : undefined;
    const profileToken = profile.protocol ? connectionProtocol(profile.protocol)?.token : undefined;
    const presetDefaults = preset && (!profileToken || connectionProtocol(preset.protocol)?.token === profileToken)
        ? preset.defaults
        : undefined;
    const addresses = [profile.host, options.endpoint]
        .filter((a): a is string => typeof a === 'string' && a.trim() !== '');
    const protocol = profile.protocol ? connectionProtocol(profile.protocol)?.token : undefined;
    // Swift's catalog can send the storage traffic elsewhere: a loopback auth
    // host proves nothing about where the token goes.
    const onLoopback = addresses.length > 0 && addresses.every(endpointStaysOnThisMachine);
    // A preset owns its defaults only at the address it fixes: an imported
    // file can name a local-bridge preset and point it at a remote server.
    const presetHosts = [presetDefaults?.server, presetDefaults?.endpoint]
        .filter((a): a is string => typeof a === 'string')
        .map(endpointHost)
        .filter((h): h is string => !!h);
    const presetOwnsTheAddress = !!presetDefaults && addresses.every(address =>
        endpointStaysOnThisMachine(address) || presetHosts.includes(endpointHost(address) ?? ''));
    const exempt = (rule: RelaxationRule) =>
        (presetOwnsTheAddress && !!presetDefaults && rule.key in presetDefaults) || (rule.loopbackExempt && onLoopback && (protocol !== 'swift' || !!rule.ownAddressOnly));
    const found: Relaxation[] = [];
    for (const rule of rules) {
        if (exempt(rule)) continue;
        const actual = spellings(rule)
            .filter(key => key in options)
            .map(key => options[key])
            .find(value => rule.unsafe.some(u => matches(value, u)));
        if (actual === undefined) continue;
        found.push({ key: rule.key, value: typeof actual === 'string' ? actual : String(actual) });
    }
    // The host prefix wins; otherwise port 80 with a missing or automatic
    // scheme resolves to plain HTTP in WebDavConfig.
    const webdavRule = rules.find(r => r.key === WEBDAV_SCHEME_KEY);
    const hostHttp = hostIsPlainHttp(profile.host);
    const hostHttps = /^\s*https:\/\//i.test(profile.host ?? '');
    const automaticHttp = !hostHttp && !hostHttps && profile.port === 80 && loadedWebdavScheme(options)?.trim().toLowerCase() !== 'https';
    if (protocol === 'webdav' && (hostHttp || automaticHttp)
        && !found.some(r => r.key === WEBDAV_SCHEME_KEY) && webdavRule && !exempt(webdavRule)) {
        found.push({ key: WEBDAV_SCHEME_KEY, value: hostHttp ? 'http (host)' : 'http (auto, port 80)' });
    }
    return found;
};

/**
 * A copy of `profile` with every relaxing option whose key is not in `keep`
 * brought to its safe state (every spelling removed, the rule's safe value
 * stored explicitly, a WebDAV host's `http://` prefix made `https://`), and the
 * keys reset.
 */
export const makeSafe = <T extends ProfileSecurityInput>(profile: T, keep: readonly string[] = []): { profile: T; removed: string[] } => {
    const removed = securityRelaxations(profile).map(r => r.key).filter(key => !keep.includes(key));
    if (removed.length === 0) return { profile, removed: [] };
    const options = { ...(profile.options ?? {}) };
    let host = profile.host;
    for (const key of removed) {
        const rule = rules.find(r => r.key === key)!;
        for (const spelling of spellings(rule)) delete options[spelling];
        options[rule.key] = rule.safe;
        if (rule.key === WEBDAV_SCHEME_KEY && hostIsPlainHttp(host)) host = host!.trim().replace(/^http:\/\//i, 'https://');
    }
    return { profile: { ...profile, host, options }, removed };
};

/** Canonical WebDAV base path connect parameter, or null outside WebDAV. */
export const webdavConnectBasePath = (
    protocol: string | undefined,
    options: object | null | undefined,
): string | null => {
    if (protocol !== 'webdav') return null;
    const raw = options && typeof options === 'object' ? (options as Record<string, unknown>).basePath : undefined;
    return typeof raw === 'string' && raw.length > 0 ? raw : null;
};

/** Effective TLS/scheme connect parameter shared by GUI connect and Speed Test. */
export const connectTlsMode = (
    protocol: string | undefined,
    options: object | null | undefined,
): string | undefined => {
    if (protocol === 'webdav') {
        const scheme = loadedOption(options, 'webdavScheme');
        return typeof scheme === 'string' ? scheme : undefined;
    }
    const opts = options && typeof options === 'object' ? (options as Record<string, unknown>) : undefined;
    const explicit = (typeof opts?.tlsMode === 'string' && opts.tlsMode)
        || (typeof opts?.ftpsMode === 'string' && opts.ftpsMode)
        || undefined;
    return explicit ?? (protocol === 'ftps' ? 'implicit' : protocol === 'ftp' ? 'explicit' : undefined);
};
