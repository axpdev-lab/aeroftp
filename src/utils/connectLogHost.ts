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

/**
 * The bare hostname the connect activity log resolves and names, from a server
 * field or an endpoint: a full URL (`https://webdav.cloudme.com/path/`), a
 * host with a path, query or fragment, a port, or an IPv6 literal with or
 * without brackets and port (`[::1]:7480` is `::1`). A query or fragment
 * always ends the host (`minio.lan?token=a@b` is `minio.lan`), and so does
 * the first `/` (`nas.example.net/dav@x` is `nas.example.net`). Credentials
 * in the authority end at its last `@`, since an unencoded password may hold
 * `@`; a `user:password` start whose password holds an unencoded `/`
 * (`alice:p/ss@minio.lan`) is read past that `/` only when exactly one `@`
 * follows, so an `@` in a path never names the host. An `@` on both sides of
 * the first `/` leaves the end of the credentials unknown, and names none. `null` when what is left is not a
 * DNS name or an IP literal: the log then names no host at all, so nothing it
 * does not recognize (a fragment of a malformed credential) is ever written.
 */
export function dnsLogHostname(server: string): string | null {
    let host: string | undefined;
    try {
        // `host:9000` parses as a URL whose scheme is `host:` and whose
        // hostname is empty: that form falls through to the authority rule.
        const hostname = new URL(server).hostname;
        if (hostname) host = hostname.replace(/^\[(.*)\]$/, '$1');
    } catch {
        // Not a full URL.
    }
    if (host === undefined) {
        // A URL the parser refused (a port over 65535) is read past its scheme
        // like any other authority, never by the last `@` of its path.
        const beforeQuery = server.replace(/^[A-Za-z][A-Za-z0-9+.-]*:\/\//, '').split(/[?#]/, 1)[0];
        // The authority ends at the first `/` (an `@` in the path is path).
        const authority = beforeQuery.split('/', 1)[0];
        if (authority.includes('@')) {
            // `alice:p@x/y@minio.lan`: the password may run past the `/`.
            if (beforeQuery.indexOf('@', authority.length) !== -1) return null;
            host = serverHost(authority.slice(authority.lastIndexOf('@') + 1));
        } else {
            const named = logHost(serverHost(authority));
            if (named !== null) return named;
            // No host there: only a `user:password` start (`alice:p/ss@...`,
            // a password with an unencoded `/`) is read on, and only when one
            // `@` alone can end it. Anything else (`bad host/x@y`, or two
            // `@` that leave the end of the credentials unknown) names none.
            const ats = beforeQuery.split('@').length - 1;
            if (ats !== 1 || !/^[^\s:]*:\S*$/.test(authority)) return null;
            host = serverHost(beforeQuery.slice(beforeQuery.indexOf('@') + 1).split('/', 1)[0]);
        }
    }
    return logHost(host);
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
