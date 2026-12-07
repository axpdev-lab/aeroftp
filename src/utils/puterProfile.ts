// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

/** Puter's preset id and its default WebDAV root template. */
import { expandUsernameInPath } from './usernameTemplate';

export const PUTER_PROVIDER_ID = 'puter-webdav';
export const PUTER_HOST_TEMPLATE = 'https://dav.puter.com/{username}';

/**
 * A profile saved in the old token form (username `-token`, account written
 * into the host as `https://dav.puter.com/<account>`) shown in the new form:
 * the account goes back into the username field and the host back to the
 * template. Returns null when the profile is not a legacy Puter one, so the
 * caller keeps it as it is. The account keeps its case (it is a URL path).
 */
export function legacyPuterProfileForEdit(
    providerId: string | undefined,
    host: string | undefined,
    username: string | undefined,
): { server: string; username: string } | null {
    if (providerId !== PUTER_PROVIDER_ID) return null;
    if ((username ?? '').trim() !== '-token') return null;
    let url: URL;
    try {
        url = new URL((host ?? '').trim());
    } catch {
        return null;
    }
    // Only the canonical endpoint converts: exactly `https://dav.puter.com`,
    // default port, no query, fragment or credentials. Anything else (an
    // explicit port, a subdomain, a query) is a customized endpoint that the
    // template cannot express, so the profile is left as it is.
    if (url.protocol !== 'https:' || url.hostname.toLowerCase() !== 'dav.puter.com') return null;
    if (url.port !== '' || url.search !== '' || url.hash !== '' || url.username !== '' || url.password !== '') return null;
    // Exactly one path segment is the account. A subpath (`/AeroFTP/Documents`)
    // is a custom root: rewriting the host to the template would silently drop
    // it, so the profile is left as it is.
    const segments = url.pathname.split('/').filter(Boolean);
    if (segments.length !== 1) return null;
    let account: string;
    try {
        account = decodeURIComponent(segments[0]);
    } catch {
        return null;
    }
    if (!account || account === '{username}' || account === '-token') return null;
    // The new form must accept the account and rebuild the very same root:
    // the backend refuses an `@` in a Puter username (puter_wire_user), and
    // the template must expand back to this path, so an encoded `/` or any
    // other form the template cannot reproduce keeps the profile as it is.
    if (account.includes('@')) return null;
    let rebuilt: URL;
    try {
        rebuilt = new URL(expandUsernameInPath(PUTER_HOST_TEMPLATE, account));
    } catch {
        return null;
    }
    const trimSlash = (path: string) => path.replace(/\/+$/, '');
    if (trimSlash(rebuilt.pathname) !== trimSlash(url.pathname)) return null;
    return { server: PUTER_HOST_TEMPLATE, username: account };
}

/**
 * Whether a Puter profile still carries the old wire user `-token` in its
 * username field. Its account lives only in the host path, so the endpoint
 * must not be reset to the `{username}` template: the template would expand
 * to `/-token` and the profile would lose its account.
 */
export function isLegacyPuterTokenProfile(providerId: string | undefined, username: string | undefined): boolean {
    return providerId === PUTER_PROVIDER_ID && (username ?? '').trim() === '-token';
}
