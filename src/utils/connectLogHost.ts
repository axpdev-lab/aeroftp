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
 * A complete IPv6 address, with an optional zone id: the URL parser accepts
 * only those as a bracketed host. Hex digits and colons alone are not enough
 * (`ab:cdef`, a hex user and the start of a password, is no address).
 */
const isIpv6Literal = (host: string): boolean => {
    if (!host.includes(':')) return false;
    const [address, zone, ...rest] = host.split('%');
    if (rest.length > 0 || (zone !== undefined && !/^[\w.-]+$/.test(zone))) return false;
    try {
        new URL(`http://[${address}]/`);
        return true;
    } catch {
        return false;
    }
};
const isHostLiteral = (host: string): boolean => DNS_NAME.test(host) || isIpv6Literal(host);

/**
 * The bare hostname the connect activity log resolves and names, from a server
 * field or an endpoint: a full URL (`https://webdav.cloudme.com/path/`), a
 * host with a path, query or fragment, a port, or an IPv6 literal with or
 * without brackets and port (`[::1]:7480` is `::1`). A query or fragment
 * always ends the host (`minio.lan?token=a@b` is `minio.lan`), and so does
 * the first `/` (`nas.example.net/dav@x` is `nas.example.net`); credentials
 * written before the host are cut at the last `@` before it, since an
 * unencoded password may hold `@` or `/`. `null` when what is left is not a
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
        const beforeQuery = server.split(/[?#]/, 1)[0];
        // The authority ends at the first `/` (an `@` in the path is path).
        // Only when that reading gives no host (`alice:p/ss@minio.lan`, a
        // password with an unencoded `/`) is the host taken after the last `@`.
        const authority = beforeQuery.split('/', 1)[0];
        const direct = authority.includes('@') ? null : serverHost(authority);
        if (direct !== null && isHostLiteral(direct)) return direct;
        const afterUserinfo = beforeQuery.slice(beforeQuery.lastIndexOf('@') + 1);
        host = serverHost(afterUserinfo.split('/', 1)[0]);
    }
    return isHostLiteral(host) ? host : null;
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
        // still a handled rejection.
        lookup.then(
            (ip) => finish({ kind: 'resolved', ip }),
            (error) => finish({ kind: 'failed', error: String(error) }),
        );
        if (stopped()) {
            finish({ kind: 'stopped' });
            return;
        }
        timer = setTimeout(() => finish({ kind: 'timed_out' }), timeoutMs);
        poll = setInterval(() => { if (stopped()) finish({ kind: 'stopped' }); }, pollMs);
    });
}
