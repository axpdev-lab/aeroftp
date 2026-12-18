// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { afterEach, describe, expect, it, vi } from 'vitest';
import { connectLogHost, dnsLogHostname, isLocalBridge, DNS_LOG_TIMEOUT_MS, settleDnsLookup } from './connectLogHost';

const fallback = () => 'localhost';

describe('connectLogHost', () => {
    it('names the R2 endpoint, not localhost, for an S3 profile with no server', () => {
        const endpoint = 'https://0123abcd.r2.cloudflarestorage.com';
        expect(connectLogHost('s3', '', { endpoint, region: 'auto' }, fallback)).toBe(endpoint);
    });

    it('names the regional AWS host when the profile has no endpoint', () => {
        expect(connectLogHost('s3', undefined, { endpoint: null, region: 'eu-west-1' }, fallback))
            .toBe('s3.eu-west-1.amazonaws.com');
        expect(connectLogHost('s3', undefined, {}, fallback)).toBe('s3.us-east-1.amazonaws.com');
    });

    it('keeps the server field when it is set', () => {
        expect(connectLogHost('s3', 'minio.lan:9000', { endpoint: 'http://other' }, fallback)).toBe('minio.lan:9000');
    });

    it('leaves other protocols to the provider fallback', () => {
        expect(connectLogHost('webdav', '', {}, () => 'dav.jianguoyun.com')).toBe('dav.jianguoyun.com');
    });
});

describe('dnsLogHostname', () => {
    it.each([
        ['https://webdav.cloudme.com/path/', 'webdav.cloudme.com'],
        ['https://0123abcd.r2.cloudflarestorage.com', '0123abcd.r2.cloudflarestorage.com'],
        ['nas.example.net/user/dav', 'nas.example.net'],
        ['minio.lan:9000', 'minio.lan'],
        ['localhost:9000', 'localhost'],
        ['s3.example.com?X-Amz-Credential=secret', 's3.example.com'],
        ['s3.example.com:9000/b?x=1#f', 's3.example.com'],
        ['https://s3.example.com/b?X-Amz-Credential=secret', 's3.example.com'],
        ['[::1]:7480', '::1'],
        ['[::1]', '::1'],
        ['http://[2001:db8::5]:9000/bucket', '2001:db8::5'],
        ['2001:db8::1', '2001:db8::1'],
        ['ftp.example.org', 'ftp.example.org'],
        // Credentials before the host never reach the DNS row, cut at the last `@`.
        ['alice:p@ss@minio.lan:9000', 'minio.lan'],
        // A `/` in an unencoded password looks like a malformed port and a path: no host.
        ['alice:p/ss@minio.lan:9000/bucket', null],
        ['https://alice:p@ss@minio.lan/bucket', 'minio.lan'],
        ['alice@[::1]:7480', '::1'],
        // A query or fragment always ends the host, `@` in it included.
        ['minio.lan?token=public@private-token.example', 'minio.lan'],
        ['minio.lan#a@b.example', 'minio.lan'],
        ['https://alice:s3cr3t@minio.lan/b?X-Amz-Signature=deadbeef', 'minio.lan'],
        ['bücher.example', 'bücher.example'],
        // An `@` in the path is path: the host ends at the first `/`.
        ['nas.example.net/user/dav@ftp.example.org', 'nas.example.net'],
        ['minio.lan:9000/a@b', 'minio.lan'],
        // A full URL with credentials, an IPv6 host, a port and a token query.
        ['https://user:pw@[2001:db8::1]:8443/dav?access_token=private-value', '2001:db8::1'],
        // Hex digits and colons are an IPv6 address only when complete: a hex
        // user and the start of a password before a `/` are not the host.
        ['ab:cdef/x@minio.lan:9000/bucket', null],
        ['ab:cd:ef', null],
        // A `]` must not close the brackets early and pass a path as the host.
        ['ab::cd]\\pw-secret/x@minio.lan:9000/bucket', null],
        ['ab::cd]\\pw-secret', null],
        ['ab::cd]/x', null],
        // The zone id is free text: the log names the address without it.
        ['fe80::1%eth0', 'fe80::1'],
        ['ab::1%pw-secret/x@minio.lan', 'ab::1'],
        // A URL the parser refuses is still read by its authority, not by an `@` in its path.
        ['https://minio.lan:70000/dav/user@private-token.example', 'minio.lan'],
        ['https://alice:p/ss@minio.lan:70000/b', null],
        ['https://minio.lan:invalid/dav/user@private-token.example', null],
        ['minio.lan:invalid/dav/user@private-token.example', null],
        // An `@` in a path never names the host, whatever the authority holds.
        ['https://bad host/dav/user@private-token.example', null],
        // An `@` on both sides of the first `/`: where the credentials end is unknown.
        ['alice@minio.lan/p@evil.example', null],
        ['alice:p@private-token/rest@minio.lan:9000/bucket', null],
        ['https://alice:p@private-token/rest@minio.lan/bucket', null],
        ['https://alice:p@private-token?rest@minio.lan', null],
        // The guard reads the text as the URL parser does: extra slashes after
        // the scheme, backslashes, surrounding spaces, tabs and newlines.
        ['https:///alice:p@private-token/rest@minio.lan', null],
        ['https:\\\\alice:p@private-token/rest@minio.lan', null],
        ['  https://alice:p@private-token/rest@minio.lan  ', null],
        ['https://alice:p@private-token/re\tst@minio.lan', null],
        ['https:///minio.lan/bucket', 'minio.lan'],
        // A URL the parser takes with no host: its path is never a host.
        ['file:///private-token.example/path', null],
        ['custom:///private-token.example/path', null],
        ['https:///private-token.example/path', 'private-token.example'],
        [' https://minio.lan/bucket\n', 'minio.lan'],
        ['https://alice:p@private-token#rest@minio.lan', null],
        ['alice:p@private-token?rest@minio.lan', null],
        // `scheme:port` without `//` is a host and a port, never a URL.
        ['ftp:2121', 'ftp'],
        ['http:9000', 'http'],
        ['minio:9000/bucket', 'minio'],
        ['https://alice:p@private-token\\rest@minio.lan/bucket', null],
        ['alice:p/s@s@minio.lan/bucket', null],
        ['::ffff:192.0.2.1', '::ffff:192.0.2.1'],
        // What is left is not a host: no host is named rather than a fragment.
        ['alice:p?ss@minio.lan', null],
        ['not a host', null],
        ['', null],
    ])('%s -> %s', (server, hostname) => {
        expect(dnsLogHostname(server)).toBe(hostname);
    });
});

describe('settleDnsLookup', () => {
    afterEach(() => { vi.useRealTimers(); });

    it('answers with the address the lookup gives', async () => {
        expect(await settleDnsLookup(Promise.resolve('203.0.113.7'), () => false)).toEqual({ kind: 'resolved', ip: '203.0.113.7' });
    });

    it('answers with the lookup error', async () => {
        expect(await settleDnsLookup(Promise.reject(new Error('DNS resolution failed')), () => false))
            .toEqual({ kind: 'failed', error: 'Error: DNS resolution failed' });
    });

    it('stops waiting after the timeout when the lookup never answers', async () => {
        vi.useFakeTimers();
        let outcome: unknown;
        void settleDnsLookup(new Promise<string>(() => {}), () => false).then((o) => { outcome = o; });
        await vi.advanceTimersByTimeAsync(DNS_LOG_TIMEOUT_MS - 1);
        expect(outcome).toBeUndefined();
        await vi.advanceTimersByTimeAsync(1);
        expect(outcome).toEqual({ kind: 'timed_out' });
    });

    it('stops waiting as soon as the connect is cancelled', async () => {
        vi.useFakeTimers();
        let cancelled = false;
        let outcome: unknown;
        void settleDnsLookup(new Promise<string>(() => {}), () => cancelled).then((o) => { outcome = o; });
        await vi.advanceTimersByTimeAsync(500);
        expect(outcome).toBeUndefined();
        cancelled = true;
        await vi.advanceTimersByTimeAsync(100);
        expect(outcome).toEqual({ kind: 'stopped' });
        expect(vi.getTimerCount()).toBe(0);
    });

    it.each([
        ['an answer', (d: { resolve: (ip: string) => void }) => d.resolve('203.0.113.7')],
        ['a failure', (d: { reject: (error: Error) => void }) => d.reject(new Error('DNS resolution failed'))],
    ] as const)('a cancel between two polls wins over %s that lands before the next poll', async (_label, settle) => {
        vi.useFakeTimers();
        let resolve!: (ip: string) => void;
        let reject!: (error: Error) => void;
        const lookup = new Promise<string>((ok, fail) => { resolve = ok; reject = fail; });
        let cancelled = false;
        let outcome: unknown;
        void settleDnsLookup(lookup, () => cancelled).then((o) => { outcome = o; });
        await vi.advanceTimersByTimeAsync(150);
        cancelled = true;
        (settle as (d: { resolve: typeof resolve; reject: typeof reject }) => void)({ resolve, reject });
        await vi.advanceTimersByTimeAsync(0);
        expect(outcome).toEqual({ kind: 'stopped' });
    });

    it('a cancel after the last poll wins over the timeout', async () => {
        vi.useFakeTimers();
        let cancelled = false;
        let outcome: unknown;
        void settleDnsLookup(new Promise<string>(() => {}), () => cancelled, 150, 100).then((o) => { outcome = o; });
        await vi.advanceTimersByTimeAsync(125);
        cancelled = true;
        await vi.advanceTimersByTimeAsync(30);
        expect(outcome).toEqual({ kind: 'stopped' });
    });

    it('does not wait at all for a connect already cancelled', async () => {
        expect(await settleDnsLookup(new Promise<string>(() => {}), () => true)).toEqual({ kind: 'stopped' });
    });

    it('handles a lookup that rejects after a cancel stopped the wait', async () => {
        const unhandled: unknown[] = [];
        const onUnhandled = (reason: unknown) => { unhandled.push(reason); };
        process.on('unhandledRejection', onUnhandled);
        try {
            let reject!: (error: Error) => void;
            const lookup = new Promise<string>((_, fail) => { reject = fail; });
            expect(await settleDnsLookup(lookup, () => true)).toEqual({ kind: 'stopped' });
            reject(new Error('DNS resolution failed'));
            await new Promise((r) => setTimeout(r, 20));
            expect(unhandled).toEqual([]);
        } finally {
            process.off('unhandledRejection', onUnhandled);
        }
    });
});

describe('isLocalBridge', () => {
    it.each([
        // The Filen Desktop bridges on their own ports, as the backend matches them.
        ['https://local.s3.filen.io:1800', 443, true],
        ['local.s3.filen.io', 1800, true],
        ['https://LOCAL.WEBDAV.FILEN.IO:1900/dav', 443, true],
        // The port written in the text wins over the one the connect was given.
        ['https://local.s3.filen.io:1801', 1800, false],
        ['https://local.webdav.filen.io:1800', 1800, false],
        ['https://local.s3.filen.io', 443, false],
        // A default port written out is still the port the text names.
        ['https://local.s3.filen.io:443', 1800, false],
        ['http://local.webdav.filen.io:80', 1900, false],
        // Any other host on a bridge port is an ordinary host.
        ['https://minio.lan:1800', 1800, false],
        ['127.0.0.1:1800', 1800, false],
        // A text whose host is unknown names no bridge either.
        ['https://alice:p@local.s3.filen.io/x@y', 1800, false],
    ] as const)('%s on port %s -> %s', (server, port, expected) => {
        expect(isLocalBridge(server, port)).toBe(expected);
    });
});

describe('dnsLogHostname on long inner whitespace', () => {
    // The end trim is one linear pass: a trailing-space regex retried at
    // every inner space and took seconds on 64000 of them.
    it('reads 200000 inner spaces at once and keeps them inner', () => {
        const started = performance.now();
        expect(dnsLogHostname(`a${' '.repeat(200000)}b`)).toBeNull();
        expect(dnsLogHostname(` \u0000minio.lan\u0007 `)).toBe('minio.lan');
        expect(performance.now() - started).toBeLessThan(500);
    });
});
