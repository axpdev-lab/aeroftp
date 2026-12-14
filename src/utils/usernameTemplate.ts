// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * The `{username}` placeholder some WebDAV presets keep in their starting
 * folder (Nextcloud and its hosted relatives). This is the only place the
 * frontend fills it in, mirroring the backend's
 * `connection_manifest::expand_username_in_path` for a folder and
 * `expand_username_in_url` for a server URL; a source guard test fails if
 * another file does it.
 */
import cases from '../shared/username-template-cases.json';

export const USERNAME_TEMPLATE = '{username}';

/** Whether a UTF-16 code unit is Unicode White_Space, the set Rust's
 *  `str::trim` strips. JS `trim()` differs: it also strips U+FEFF and not
 *  U+0085, so a user name of U+FEFF followed by `..` is a name of its own on
 *  the backend and must be one here. */
const isRustWhitespace = (unit: number): boolean =>
    (unit >= 0x09 && unit <= 0x0d) || unit === 0x20 || unit === 0x85 || unit === 0xa0 || unit === 0x1680
    || (unit >= 0x2000 && unit <= 0x200a) || unit === 0x2028 || unit === 0x2029 || unit === 0x202f
    || unit === 0x205f || unit === 0x3000;

/** `str::trim` of Rust, by two linear scans. Used only to judge blank and
 *  `.`/`..`; the user name itself is never trimmed. */
const rustTrim = (value: string): string => {
    let start = 0;
    let end = value.length;
    while (start < end && isRustWhitespace(value.charCodeAt(start))) start++;
    while (end > start && isRustWhitespace(value.charCodeAt(end - 1))) end--;
    return value.slice(start, end);
};

/** What the window shows instead of a location still holding the placeholder;
 *  the same text as the backend's `USERNAME_TEMPLATE_UNRESOLVED`. */
export const USERNAME_TEMPLATE_UNRESOLVED: string = cases.unresolvedMessage;

/** True when a derived location still holds the placeholder: the user name
 *  could not fill it, so nothing may be saved, enabled or synced there. */
export function hasUnresolvedUsernameTemplate(location: string | null | undefined): boolean {
    return !!location && location.includes(USERNAME_TEMPLATE);
}

/**
 * The folder path with `{username}` filled by the user name as written. A
 * blank user name, or one that could move the folder (`/`, `\`, a control
 * character, `.` or `..`), leaves the template as it is: never a shorter path, so a derived
 * scope or root can never climb above the user's folder. The connect then
 * refuses such a profile before any request is made.
 *
 * Nothing is trimmed, before or after, as in the backend: a folder's edge
 * spaces are part of its name (#1449), as are the user name's, so the
 * AeroCloud root and the crypt overlay anchor name one folder. The shared
 * table's `compositions` cases fail if the helper or a reader trims.
 */
export function expandUsernameInPath(template: string, username: string | null | undefined): string {
    if (!template.includes(USERNAME_TEMPLATE)) return template;
    // Inserted exactly as stored, never trimmed (the login sends it that
    // way); blankness and `.`/`..` are judged on the trimmed value.
    const u = username || '';
    const t = rustTrim(u);
    if (!t || /[/\\\p{Cc}]/u.test(u) || t === '.' || t === '..' || u.includes(USERNAME_TEMPLATE)) return template;
    // split/join, never String.replace: a `$&` in a user name is no pattern.
    return template.split(USERNAME_TEMPLATE).join(u);
}

/** The characters the backend's `USERNAME_SEGMENT` encodes (besides the
 *  controls and every non-ASCII byte): those that would end a path segment,
 *  start a query or a fragment, or start an encoding of their own. */
const URL_SEGMENT_ENCODED = new Set(' "#%/<>?[\\]^`{|}');
/** `USERNAME_QUERY_VALUE`: a query value also encodes what would end it. */
const URL_QUERY_VALUE_ENCODED = new Set([...URL_SEGMENT_ENCODED, '&', '+', ';', '=']);

/** `percent_encoding::utf8_percent_encode` with one of the sets above: every
 *  UTF-8 byte that is a control, non-ASCII or in the set becomes `%XX`. */
const percentEncode = (value: string, set: ReadonlySet<string>): string => {
    let out = '';
    for (const byte of new TextEncoder().encode(value)) {
        const ch = String.fromCharCode(byte);
        out += byte < 0x20 || byte >= 0x7f || set.has(ch)
            ? `%${byte.toString(16).toUpperCase().padStart(2, '0')}`
            : ch;
    }
    return out;
};

/**
 * The server URL with `{username}` filled, as the backend's
 * `connection_manifest::expand_username_in_url` fills it for the URL a WebDAV
 * connect opens, or null where the backend refuses. In a path, the userinfo
 * or the fragment the user name goes in as one percent-encoded segment, in
 * the query as one value, in the host name as written and only as a valid
 * host label. Two user names the path helper would write alike (`x?y` filled
 * into a URL is a path `/x` and a query `y` written literally) stay two URLs
 * here, as they are two requests on the wire (review on #1712). The shared
 * table's url, host and query cases pin it to the backend.
 */
export function expandUsernameInUrl(template: string, username: string | null | undefined): string | null {
    if (!template.includes(USERNAME_TEMPLATE)) return template;
    const u = username ?? '';
    const t = rustTrim(u);
    if (!t || u.includes(USERNAME_TEMPLATE)) return null;
    if (t === '.' || t === '..' || u.includes('\\') || /\p{Cc}/u.test(u)) return null;
    const segment = percentEncode(u, URL_SEGMENT_ENCODED);
    const value = percentEncode(u, URL_QUERY_VALUE_ENCODED);
    const fill = (text: string, by: string) => text.split(USERNAME_TEMPLATE).join(by);
    const schemeEnd = template.indexOf('://');
    const restAt = schemeEnd < 0 ? 0 : schemeEnd + 3;
    const cut = template.slice(restAt).search(/[/?#]/);
    const authorityEnd = cut < 0 ? template.length : restAt + cut;
    const at = template.slice(restAt, authorityEnd).lastIndexOf('@');
    const hostAt = at < 0 ? restAt : restAt + at + 1;
    const host = template.slice(hostAt, authorityEnd);
    const rest = template.slice(authorityEnd);
    const hash = rest.indexOf('#');
    const fragmentAt = hash < 0 ? rest.length : hash;
    const question = rest.slice(0, fragmentAt).indexOf('?');
    const queryAt = question < 0 ? fragmentAt : question;
    const tail = fill(rest.slice(0, queryAt), segment)
        + fill(rest.slice(queryAt, fragmentAt), value)
        + fill(rest.slice(fragmentAt), segment);
    if (!host.includes(USERNAME_TEMPLATE)) return fill(template.slice(0, authorityEnd), segment) + tail;
    const isLabel = !u.startsWith('.') && !u.endsWith('.') && !u.includes('..') && /^[A-Za-z0-9.-]+$/.test(u);
    if (!isLabel) return null;
    return fill(template.slice(0, hostAt), segment) + fill(host, u) + tail;
}

/**
 * The start folder a connect opens, with `{username}` filled, or null when
 * the connect names none. When the user name cannot fill it, this throws
 * USERNAME_TEMPLATE_UNRESOLVED: every connect branch calls it before it
 * changes any session state or sends any request, so a refused folder never
 * becomes a session path or a backend call. The backend refuses the same
 * folder in `ProviderFactory::create` for every connect that carries it as a
 * parameter; `connect_ftp` and `oauth2_connect` take none (the window opens
 * the folder afterwards, as an ordinary change of folder), so for those this
 * is the gate. A source check in usernameTemplate.test.ts pins the calls.
 */
export function connectStartFolder(path: string | null | undefined, username: string | null | undefined): string | null {
    if (!path) return null;
    const filled = expandUsernameInPath(path, username);
    if (hasUnresolvedUsernameTemplate(filled)) throw new Error(USERNAME_TEMPLATE_UNRESOLVED);
    return filled;
}
