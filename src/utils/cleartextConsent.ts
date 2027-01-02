// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * The consent to send credentials over plain HTTP, and the server it was given
 * for. A profile stores it as a flag, so the address beside the flag is what
 * the user agreed to: when that address becomes another server, the consent
 * ends with it. Twin: `src-tauri/src/cleartext_consent.rs`.
 */

import { connectionProtocol } from '../providers/connectionManifest';
import { endpointNeedsCleartextConsent } from '../providers/registry';
import type { ConnectionParams, ProviderOptions, ServerProfile } from '../types';
import { s3ConnectUrl } from './legacyStartFolder';
import { loadedOptionOn, optionsWithout } from './profileSecurity';

type ConsentKey = 'allowCleartextAuth' | 'allowCleartextEndpoint';
type Target = Pick<ConnectionParams, 'protocol' | 'providerId' | 'server' | 'port' | 'options'>;

interface ConsentRule {
    key: ConsentKey;
    /** The address the credentials are sent to, with the scheme that is used. */
    address: (target: Target) => string;
}

/** As the profile loader resolves it: a host without a scheme gives way to a full URL saved as the endpoint. */
const swiftAddress = ({ server = '', options }: Target): string => {
    const endpoint = options?.endpoint;
    return !server.includes('://') && typeof endpoint === 'string' && /^https?:\/\//.test(endpoint) ? endpoint : server;
};

const RULES: Record<string, ConsentRule> = {
    // The sign-in address carries its own port: the port field is not read.
    swift: { key: 'allowCleartextAuth', address: swiftAddress },
    // The URL the connection dials, with its port and the scheme it resolves.
    s3: { key: 'allowCleartextEndpoint', address: (target) => s3ConnectUrl(target) ?? 'https://s3.amazonaws.com' },
};

const ruleFor = (target: Target): ConsentRule | undefined => {
    const token = target.protocol ? connectionProtocol(target.protocol)?.token : undefined;
    return token ? RULES[token] : undefined;
};

/** Scheme, host and effective port of `address`, or undefined when it names no server. */
export const addressOrigin = (address: string | undefined): string | undefined => {
    const trimmed = (address ?? '').trim();
    if (!trimmed) return undefined;
    try {
        const url = new URL(trimmed.includes('://') ? trimmed : `https://${trimmed}`);
        return url.host ? `${url.protocol}//${url.host}` : undefined;
    } catch {
        return undefined;
    }
};

const hasConsent = (target: Target, key: ConsentKey): boolean => loadedOptionOn(target.options, key);

const withConsent = <T extends Target>(target: T, key: ConsentKey, on: boolean): T => {
    if (hasConsent(target, key) === on) return target;
    // Every spelling goes, or one the loader also reads would outlive the answer.
    return { ...target, options: { ...optionsWithout(target.options, key), ...(on ? { [key]: true } : {}) } as ProviderOptions };
};

/**
 * An edit of the connection form, with the consent kept on the server it was
 * given for. `granted` is the origin the user accepted, or undefined. Another
 * host, port or scheme turns the flag off; going back to the accepted origin
 * turns it on again, so an address typed away and back loses nothing. A path
 * is not part of the origin.
 */
export const followCleartextConsent = <T extends Target>(
    previous: T,
    next: T,
    granted: string | undefined,
): { params: T; granted: string | undefined } => {
    const rule = ruleFor(next);
    if (!rule) return { params: next, granted: undefined };
    const sameProtocol = ruleFor(previous) === rule;
    const before = sameProtocol ? addressOrigin(rule.address(previous)) : undefined;
    const after = addressOrigin(rule.address(next));
    const held = sameProtocol && hasConsent(previous, rule.key) ? before : sameProtocol ? granted : undefined;
    if (sameProtocol && before === after) {
        // The address stands: a change of the flag is the user's own answer.
        if (hasConsent(previous, rule.key) === hasConsent(next, rule.key)) return { params: next, granted: held };
        return { params: next, granted: hasConsent(next, rule.key) ? after : undefined };
    }
    return { params: withConsent(next, rule.key, after !== undefined && after === held), granted: held };
};

/** Whether `target` connects over plain HTTP to another machine: the form then shows the consent. */
export const asksCleartextConsent = (target: Target): boolean => {
    const rule = ruleFor(target);
    return !!rule && endpointNeedsCleartextConsent(rule.address(target));
};

/**
 * The host a connect of `target` must ask about first, or undefined when it needs no answer.
 * `?` for an address that is no URL, as the refusal names it: its text can hold a password.
 */
export const unansweredCleartextHost = (target: Target): string | undefined => {
    const rule = ruleFor(target);
    if (!rule || !asksCleartextConsent(target) || hasConsent(target, rule.key)) return undefined;
    return addressOrigin(rule.address(target))?.replace(/^http:\/\//, '') ?? '?';
};

/** `target` with the consent the user just gave. */
export const withCleartextConsent = <T extends Target>(target: T): T => {
    const rule = ruleFor(target);
    return rule ? withConsent(target, rule.key, true) : target;
};

/** A saved profile with the consent for `host`, or the profile as it is when it names another server by now. */
export const profileWithCleartextConsent = (profile: ServerProfile, host: string): ServerProfile => {
    const target: Target = { ...profile, server: profile.host };
    if (unansweredCleartextHost(target) !== host) return profile;
    return { ...profile, options: withCleartextConsent(target).options };
};

/**
 * The host a connect was refused for want of this consent, read from the
 * refusal `swift.rs` or `s3.rs` writes, or undefined for any other error.
 * Twin: `is_cleartext_refusal`.
 */
export const refusedCleartextHost = (error: string): string | undefined =>
    /^(?:[A-Za-z0-9 ]+: )*The (?:Swift sign-in address|S3 endpoint) (\S+) uses plain HTTP[^]*allowCleartext(?:Auth|Endpoint)/.exec(error.trim())?.[1];

/** The errors a failed "Sync now" joins in one text, without the folder it writes before the one of a pair (`sync_now` in Rust). */
export const manualSyncErrors = (message: string, folders: string[]): string[] =>
    message.replace(/^Sync failed: /, '').split('; ').map((error) => {
        const folder = folders.find(name => error.startsWith(`${name}: `));
        return folder === undefined ? error : error.slice(folder.length + 2);
    });
