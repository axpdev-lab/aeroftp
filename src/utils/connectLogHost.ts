// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { serverHost } from './serverHost';

/**
 * Where the connect activity log takes its host from: a source for
 * `dnsLogHostname`, never written to the log as it is (a server URL or an
 * endpoint may carry credentials or a signed query). An S3 form leaves `server` empty
 * and carries the host as the resolved endpoint (a Cloudflare R2 profile
 * logged "localhost -> 127.0.0.1:443" for a connection to
 * r2.cloudflarestorage.com); an AWS profile has no endpoint and signs for its
 * region's host. Any other protocol without a server keeps the provider's own
 * fallback.
 */
export function connectLogHost(
    protocol: string | undefined,
    server: string | undefined,
    location: { endpoint?: string | null; region?: string | null },
    fallback: () => string,
): string {
    if (server) return server;
    if (location.endpoint) return location.endpoint;
    if (protocol === 's3') return `s3.${location.region || 'us-east-1'}.amazonaws.com`;
    return fallback();
}

/** A DNS name (Unicode labels allowed) or an IPv4/IPv6 literal, nothing else. */
const DNS_NAME = /^[\p{L}\p{N}_-]+(?:\.[\p{L}\p{N}_-]+)*\.?$/u;
/**
 * The address of a complete IPv6 literal, without its zone id, or `null`.
 * Only hex digits, colons and dots (an embedded IPv4) may form it, which the
 * URL parser then accepts as a bracketed host. Hex digits and colons alone are
 * not enough (`ab:cdef`, a hex user and the start of a password, is no
 * address); any other character is refused before the parser sees it, since a
 * `]` would close the brackets early and let the parser read the rest as a
 * path (`ab::cd]\pw-secret`). The zone id is dropped: it is free text after
 * `%`, and the log has no use for it.
 */
const ipv6Address = (host: string): string | null => {
    if (!host.includes(':')) return null;
    const address = host.split('%', 1)[0];
    if (!/^[0-9A-Fa-f:.]+$/.test(address)) return null;
    try {
        new URL(`http://[${address}]/`);
        return address;
    } catch {
        return null;
    }
};
/** The host as the log names it: a DNS name, an IPv6 address, or `null`. */
const logHost = (host: string): string | null => (DNS_NAME.test(host) ? host : ipv6Address(host));

/** `text` without the U+0000 to U+0020 characters at its two ends, in one
 *  linear pass (a trailing-space regex retries at every inner space). */
const trimControl = (text: string): string => {
    let start = 0;
    let end = text.length;
    while (start < end && text.charCodeAt(start) <= 0x20) start += 1;
    while (end > start && text.charCodeAt(end - 1) <= 0x20) end -= 1;
    return text.slice(start, end);
};

/** The host and the port written in a server text, as the log reads them. */
interface LogAuthority {
    host: string | null;
    port: number | null;
}

function logAuthority(server: string): LogAuthority {
    const none: LogAuthority = { host: null, port: null };
    // The text as the URL parser reads it: tabs and newlines removed, spaces
    // and control characters trimmed at both ends.
    const text = trimControl(server.replace(/[\t\n\r]/g, ''));
    // `scheme://` and every further `/` or `\` the parser skips before the
    // authority (`https:///alice@x` has the authority `alice@x`) are dropped,
    // so that a URL the parser refuses (a port over 65535) reads like any
    // other server text.
    const scheme = /^[A-Za-z][A-Za-z0-9+.-]*:[/\\]{2}/;
    const afterScheme = text.replace(/^[A-Za-z][A-Za-z0-9+.-]*:[/\\]{2,}/, '');
    // The authority ends where the URL parser ends it: at the first `/`, `\`,
    // `?` or `#`. An `@` after it is path, query or fragment.
    const authority = afterScheme.split(/[/\\?#]/, 1)[0];
    // `alice:p@x/y@minio.lan`, `alice:p@x?y@minio.lan`: the password may run
    // past that delimiter, so where the credentials end is unknown, with a
    // scheme or without one.
    if (authority.includes('@') && afterScheme.slice(authority.length).includes('@')) return none;
    const hostPort = authority.slice(authority.lastIndexOf('@') + 1);
    // The port as the text writes it: the URL parser empties a scheme's
    // default port (`https://host:443`), which still names port 443.
    const written = /^(?:\[[^\]]*\]|[^:]*):(\d+)$/.exec(hostPort);
    const port = written ? Number(written[1]) : null;
    // Only text with an explicit `scheme://` is a URL: `ftp:2121` (a host
    // named `ftp` on port 2121) would otherwise parse as the address 0.0.8.73.
    if (scheme.test(text)) {
        let url: URL | undefined;
        try {
            url = new URL(text);
        } catch {
            // A URL the parser refuses: read by its authority below.
        }
        if (url) {
            // A URL the parser takes with no host (`file:///token/path`)
            // names none: its path is never a host.
            if (!url.hostname) return none;
            return { host: logHost(url.hostname.replace(/^\[(.*)\]$/, '$1')), port };
        }
    }
    return { host: logHost(serverHost(hostPort)), port };
}

/**
 * The bare hostname the connect activity log resolves and names, from a server
 * field or an endpoint: a full URL (`https://webdav.cloudme.com/path/`), a
 * host with a path, query or fragment, a port, or an IPv6 literal with or
 * without brackets and port (`[::1]:7480` is `::1`). A query or fragment
 * always ends the host (`minio.lan?token=a@b` is `minio.lan`), and so does
 * the first `/` (`nas.example.net/dav@x` is `nas.example.net`). Credentials
 * in the authority end at its last `@`, since an unencoded password may hold
 * `@`. Nothing past the first `/` ever names the host: `alice:p/ss@minio.lan`
 * (a password with an unencoded `/`) cannot be told apart from
 * `minio.lan:bad/dav/user@token.example` (a malformed port, then a path), so
 * both name none, and so does an `@` on both sides of the first `/`. `null` when what is left is not a
 * DNS name or an IP literal: the log then names no host at all, so nothing it
 * does not recognize (a fragment of a malformed credential) is ever written.
 */
export function dnsLogHostname(server: string): string | null {
    return logAuthority(server).host;
}

/**
 * The local mount-app bridges that the backend reaches on loopback, by host
 * and port, without asking the system resolver (`is_local_bridge_authority`
 * in `local_bridge.rs`): the Filen Desktop S3 (1800) and WebDAV (1900)
 * servers. On another port the name is an ordinary host.
 */
const LOCAL_BRIDGE_PORTS: ReadonlyMap<string, number> = new Map([
    ['local.s3.filen.io', 1800],
    ['local.webdav.filen.io', 1900],
]);

/**
 * Whether the server text names a local bridge. The connect log looks it up
 * not at all and writes no DNS row for it: the backend reaches the bridge on
 * loopback when the bridge answers, so a lookup would only tell the resolver
 * the bridge is in use and could hold the connect for the whole DNS wait,
 * and a row claiming loopback before the backend has probed it would assert
 * what nobody checked. The port written in the text wins over `port`, the
 * one the connect was given.
 */
export function isLocalBridge(server: string, port: number): boolean {
    const { host, port: written } = logAuthority(server);
    return host !== null && LOCAL_BRIDGE_PORTS.get(host.toLowerCase()) === (written ?? port);
}

/** How long the DNS row may hold a connect before it gives up waiting. */
export const DNS_LOG_TIMEOUT_MS = 5000;

export type DnsLogOutcome =
    | { kind: 'resolved'; ip: string }
    | { kind: 'failed'; error: string }
    | { kind: 'timed_out' }
    | { kind: 'stopped' };

/**
 * Waits for the DNS row's lookup, which only feeds the activity log, for at
 * most `timeoutMs`, and stops waiting as soon as `stopped()` says the connect
 * was cancelled (Escape). The connect that follows does its own resolution
 * under its own hard timeout, so a host that never answers here costs the
 * connect at most `timeoutMs`, never an unbounded wait before that timeout is
 * even armed.
 */
export function settleDnsLookup(
    lookup: Promise<string>,
    stopped: () => boolean,
    timeoutMs = DNS_LOG_TIMEOUT_MS,
    pollMs = 100,
): Promise<DnsLogOutcome> {
    return new Promise((resolve) => {
        let settled = false;
        let timer: ReturnType<typeof setTimeout> | undefined;
        let poll: ReturnType<typeof setInterval> | undefined;
        const finish = (outcome: DnsLogOutcome) => {
            if (settled) return;
            settled = true;
            clearTimeout(timer);
            clearInterval(poll);
            resolve(outcome);
        };
        // Handled first: a lookup that rejects after the wait stopped is
        // still a handled rejection. A cancel that lands between two polls
        // still wins over the answer.
        lookup.then(
            (ip) => finish(stopped() ? { kind: 'stopped' } : { kind: 'resolved', ip }),
            (error) => finish(stopped() ? { kind: 'stopped' } : { kind: 'failed', error: String(error) }),
        );
        if (stopped()) {
            finish({ kind: 'stopped' });
            return;
        }
        timer = setTimeout(() => finish(stopped() ? { kind: 'stopped' } : { kind: 'timed_out' }), timeoutMs);
        poll = setInterval(() => { if (stopped()) finish({ kind: 'stopped' }); }, pollMs);
    });
}
