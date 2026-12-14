// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)
//
// Cross-checks the TS dedup logic against the same six scenarios the Rust
// twin (src-tauri/src/storage_dedup.rs) covers under cargo test. The two
// implementations need not produce byte-identical dedup keys (TS uses a fast
// non-crypto hash, Rust uses SHA-256/12): only the aggregation result must
// agree on the same input data.

import { readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';
import { ServerProfile } from '../types';
import hostedNextcloudDedupCases from '../shared/hosted-nextcloud-dedup-cases.json';
import {
    aggregateByDedupKey,
    getStorageDedupKey,
    hostedNextcloudPresetForHost,
    normalizeHost,
    normalizeUser,
} from './storageDedup';

interface MakeProfileOpts {
    id: string;
    name?: string;
    protocol: ServerProfile['protocol'];
    providerId?: string;
    host?: string;
    port?: number;
    username?: string;
    used?: number;
    total?: number;
}

const make = (opts: MakeProfileOpts): ServerProfile => ({
    id: opts.id,
    name: opts.name ?? opts.id,
    host: opts.host ?? '',
    port: opts.port ?? 0,
    username: opts.username ?? '',
    protocol: opts.protocol,
    providerId: opts.providerId,
    lastQuota:
        typeof opts.used === 'number' && typeof opts.total === 'number'
            ? { used: opts.used, total: opts.total, fetched_at: '2026-05-03T00:00:00Z' }
            : undefined,
});

describe('storageDedup', () => {
    it('case 1: Koofr WebDAV + REST collapse to a single drive', () => {
        // Two Koofr surfaces of the same account land in the same family bucket
        // (`family:koofr:<user>`), so the deduped quota counts only once.
        const profiles = [
            make({
                id: 'k1',
                protocol: 'webdav',
                providerId: 'koofr-webdav',
                host: 'https://app.koofr.net/dav/Koofr',
                port: 443,
                username: 'user@example.com',
                used: 2_000_000_000,
                total: 10_000_000_000,
            }),
            make({
                id: 'k2',
                protocol: 'koofr',
                providerId: 'koofr',
                username: 'user@example.com',
                used: 2_000_000_000,
                total: 10_000_000_000,
            }),
        ];
        const summary = aggregateByDedupKey(profiles);
        expect(summary.profiles).toBe(2);
        expect(summary.uniqueCount).toBe(1);
        expect(summary.totalUsed).toBe(2_000_000_000);
        expect(summary.totalTotal).toBe(10_000_000_000);
        expect(summary.dedupedQuotaCount).toBe(1);
        expect(getStorageDedupKey(profiles[0])).toBe('family:koofr:user@example.com');
        expect(getStorageDedupKey(profiles[0])).toBe(getStorageDedupKey(profiles[1]));
    });

    it('Proton profiles of one account are one drive, in either mode', () => {
        const cli = make({ id: 'c', protocol: 'proton', username: 'Someone@Proton.me' });
        const native = make({ id: 'n', protocol: 'proton', username: 'someone@proton.me' });
        const other = make({ id: 'o', protocol: 'proton', username: 'other@proton.me' });
        expect(getStorageDedupKey(native)).toBe('api:proton:someone@proton.me');
        expect(getStorageDedupKey(cli)).toBe(getStorageDedupKey(native));
        expect(getStorageDedupKey(other)).not.toBe(getStorageDedupKey(native));
    });

    it('case 2: Filen with different usernames keeps two keys', () => {
        const profiles = [
            make({
                id: 'f1', protocol: 'filen', providerId: 'filen',
                username: 'alice@proton.me',
                used: 1_000_000, total: 1_000_000_000,
            }),
            make({
                id: 'f2', protocol: 'filen', providerId: 'filen',
                username: 'bob@proton.me',
                used: 2_000_000, total: 1_000_000_000,
            }),
        ];
        const summary = aggregateByDedupKey(profiles);
        expect(summary.uniqueCount).toBe(2);
        expect(summary.totalUsed).toBe(3_000_000);
        expect(summary.totalTotal).toBe(2_000_000_000);
    });

    it('case 3: SFTP same host different ports stays separate', () => {
        const profiles = [
            make({ id: 's1', protocol: 'sftp', host: 'nas.local', port: 22, username: 'axp' }),
            make({ id: 's2', protocol: 'sftp', host: 'nas.local', port: 2222, username: 'axp' }),
        ];
        const summary = aggregateByDedupKey(profiles);
        expect(summary.uniqueCount).toBe(2);
    });

    it('SFTP and SCP to the same SSH server are one storage, counted under SFTP', () => {
        const profiles = [
            make({ id: 's1', protocol: 'sftp', host: 'router.lan', port: 22, username: 'root', used: 10, total: 100 }),
            make({ id: 'c1', protocol: 'scp', host: 'router.lan', username: 'root', used: 10, total: 100 }),
            make({ id: 'c2', protocol: 'scp', host: 'router.lan', port: 2222, username: 'root' }),
        ];
        const summary = aggregateByDedupKey(profiles);
        // Port 0 means the default, 22, so c1 is s1's server; c2 is another port.
        expect(summary.uniqueCount).toBe(2);
        expect(summary.totalTotal).toBe(100);
        expect(summary.byProtocolClass.map(r => r.protocolClass)).toEqual(['SFTP']);
        expect(summary.byProtocolClass[0].profiles).toBe(3);
    });

    it('case 4: Wasabi with the same access key dedups to one', () => {
        const profiles = [
            make({
                id: 'w1', protocol: 's3', providerId: 'wasabi',
                host: 's3.wasabisys.com', port: 443,
                username: 'AKIAEXAMPLE12345',
                used: 50_000_000_000, total: 1_000_000_000_000,
            }),
            make({
                id: 'w2', protocol: 's3', providerId: 'wasabi',
                host: 's3.eu-west-1.wasabisys.com', port: 443,
                username: 'AKIAEXAMPLE12345',
                used: 50_000_000_000, total: 1_000_000_000_000,
            }),
        ];
        const summary = aggregateByDedupKey(profiles);
        expect(summary.uniqueCount).toBe(1);
        expect(summary.totalUsed).toBe(50_000_000_000);
        expect(summary.totalTotal).toBe(1_000_000_000_000);
        expect(summary.dedupedQuotaCount).toBe(1);
    });

    it('case 4b: Filebase with the same access key dedups to one (S3 preset)', () => {
        const profiles = [
            make({
                id: 'fb1', protocol: 's3', providerId: 'filebase',
                host: 's3.filebase.io', port: 443,
                username: 'FBACCESSKEY12345',
                used: 1_000_000_000, total: 5_000_000_000,
            }),
            make({
                id: 'fb2', protocol: 's3', providerId: 'filebase',
                host: 's3.filebase.io', port: 443,
                username: 'FBACCESSKEY12345',
                used: 1_000_000_000, total: 5_000_000_000,
            }),
        ];
        const summary = aggregateByDedupKey(profiles);
        expect(summary.uniqueCount).toBe(1);
        expect(summary.totalUsed).toBe(1_000_000_000);
        expect(summary.totalTotal).toBe(5_000_000_000);
        expect(summary.dedupedQuotaCount).toBe(1);
    });

    it('case 4b2: Tigris keys by preset id, so the current and the legacy host of one key are one account', () => {
        const current = make({
            id: 'tg1', protocol: 's3', providerId: 'tigris',
            host: 't3.storage.dev', port: 443, username: 'tid_example_key',
        });
        const legacy = make({
            id: 'tg2', protocol: 's3', providerId: 'tigris',
            host: 'fly.storage.tigris.dev', port: 443, username: 'tid_example_key',
        });
        expect(getStorageDedupKey(current)).toMatch(/^s3:tigris:/);
        expect(getStorageDedupKey(legacy)).toBe(getStorageDedupKey(current));
    });

    it('case 4c: Mail.ru Cloud keys by preset id, matching the Rust dedup_key', () => {
        // Regression: the frontend mirror missed 'mailru-cloud', so the GUI
        // logged webdav-host:... while Rust computed webdav:mailru-cloud:....
        const profile = make({
            id: 'm1', protocol: 'webdav', providerId: 'mailru-cloud',
            host: 'https://webdav.cloud.mail.ru', port: 443,
            username: 'aeroftp@mail.ru',
            used: 1_000_000, total: 8_000_000_000,
        });
        expect(getStorageDedupKey(profile)).toBe('webdav:mailru-cloud:aeroftp@mail.ru');
    });

    it('case 4c2: Puter token profiles of two accounts stay two drives', () => {
        // Token auth uses the literal username `-token` for every account;
        // the account lives in the server URL path, so the key must carry it
        // or alice and bob collapse into one drive.
        const alice = make({
            id: 'p1', protocol: 'webdav', providerId: 'puter-webdav',
            host: 'https://dav.puter.com/alice', port: 443,
            username: '-token',
            used: 1_000_000, total: 25_000_000,
        });
        const bob = make({
            id: 'p2', protocol: 'webdav', providerId: 'puter-webdav',
            host: 'dav.puter.com/bob', port: 443,
            username: '-token',
            used: 2_000_000, total: 25_000_000,
        });
        expect(getStorageDedupKey(alice)).toBe('webdav:puter-webdav:alice');
        expect(getStorageDedupKey(bob)).toBe('webdav:puter-webdav:bob');
        // Password auth of the same account produces the same key: the
        // account path is the identity, not the auth username.
        const alicePassword = make({
            id: 'p1b', protocol: 'webdav', providerId: 'puter-webdav',
            host: 'https://dav.puter.com/alice', port: 443,
            username: 'alice',
        });
        expect(getStorageDedupKey(alicePassword)).toBe(getStorageDedupKey(alice));
        const summary = aggregateByDedupKey([alice, bob]);
        expect(summary.uniqueCount).toBe(2);
        expect(summary.totalUsed).toBe(3_000_000);
    });

    it('case 4c7: every spelling of one Puter account counts once', () => {
        // `/Alice`, `/%41lice` and the template with the user name `Alice`
        // decode to one account: one key, one quota.
        const profiles = [
            ['s1', 'https://dav.puter.com/Alice', '-token'],
            ['s2', 'https://dav.puter.com/%41lice', '-token'],
            ['s3', 'https://dav.puter.com/{username}', 'Alice'],
        ].map(([id, host, username]) => make({
            id, protocol: 'webdav', providerId: 'puter-webdav', host, port: 443, username,
            used: 1_000, total: 25_000_000,
        }));
        for (const profile of profiles) {
            expect(getStorageDedupKey(profile)).toBe('webdav:puter-webdav:alice');
        }
        const summary = aggregateByDedupKey(profiles);
        expect(summary.uniqueCount).toBe(1);
        expect(summary.totalUsed).toBe(1_000);
    });

    it('case 4c6: a percent-encoded Puter account keys like its user name', () => {
        // The connect writes `a@b` into the URL as `a%40b` when it fills the
        // template; both spellings of the account are one drive.
        const encoded = make({
            id: 'e1', protocol: 'webdav', providerId: 'puter-webdav',
            host: 'https://dav.puter.com/a%40b', port: 443, username: '-token',
        });
        const template = make({
            id: 'e2', protocol: 'webdav', providerId: 'puter-webdav',
            host: 'https://dav.puter.com/{username}', port: 443, username: 'a@b',
        });
        expect(getStorageDedupKey(encoded)).toBe('webdav:puter-webdav:a@b');
        expect(getStorageDedupKey(encoded)).toBe(getStorageDedupKey(template));
    });

    it('case 4c5: the unchanged Puter default URL keys by the user name', () => {
        // The form saves `https://dav.puter.com/{username}` unchanged, so
        // the placeholder must not become the account of every profile.
        const template = 'https://dav.puter.com/{username}';
        const puter = (id: string, host: string, username: string, used = 0) => make({
            id, protocol: 'webdav', providerId: 'puter-webdav',
            host, port: 443, username, used, total: 25_000_000,
        });
        const alice = puter('t1', template, 'alice', 1_000_000);
        const bob = puter('t2', template, 'bob', 2_000_000);
        expect(getStorageDedupKey(alice)).toBe('webdav:puter-webdav:alice');
        expect(getStorageDedupKey(bob)).toBe('webdav:puter-webdav:bob');
        const summary = aggregateByDedupKey([alice, bob]);
        expect(summary.uniqueCount).toBe(2);
        expect(summary.totalUsed).toBe(3_000_000);
        // The same account written with the expanded URL is the same drive.
        expect(getStorageDedupKey(puter('t3', 'https://dav.puter.com/alice', 'alice')))
            .toBe(getStorageDedupKey(alice));
        // The percent-encoded spelling of the placeholder is the same case.
        expect(getStorageDedupKey(puter('t4', 'https://dav.puter.com/%7Busername%7D', 'alice')))
            .toBe(getStorageDedupKey(alice));
        // Under token auth the placeholder resolves to `-token`, which names
        // no account: each profile keeps its own id.
        expect(getStorageDedupKey(puter('t5', template, '-token'))).toBe('id:t5');
    });

    it('case 4c3: a Puter token profile with no account path never dedups', () => {
        // Without the account in the URL two `-token` profiles are
        // indistinguishable, so each falls back to its own id.
        const a = make({
            id: 'p3', protocol: 'webdav', providerId: 'puter-webdav',
            host: 'dav.puter.com', port: 443, username: '-token',
        });
        const b = make({
            id: 'p4', protocol: 'webdav', providerId: 'puter-webdav',
            host: 'https://dav.puter.com', port: 443, username: '-token',
        });
        expect(getStorageDedupKey(a)).toBe('id:p3');
        expect(getStorageDedupKey(b)).toBe('id:p4');
        // Password auth still keys by the real username even without a path.
        const c = make({
            id: 'p5', protocol: 'webdav', providerId: 'puter-webdav',
            host: 'dav.puter.com', port: 443, username: 'carol',
        });
        expect(getStorageDedupKey(c)).toBe('webdav:puter-webdav:carol');
        // Side by side, the same account with no account path: the password
        // profile keys by its user name, the token profile cannot name the
        // account at all (`-token` is shared by every account), so it keys by
        // its own id. Merging them would need the account path; without it
        // they stay two entries.
        const carolTokenNoPath = make({
            id: 'p9', protocol: 'webdav', providerId: 'puter-webdav',
            host: 'https://dav.puter.com', port: 443, username: '-token',
        });
        expect(getStorageDedupKey(carolTokenNoPath)).toBe('id:p9');
        expect(getStorageDedupKey(carolTokenNoPath)).not.toBe(getStorageDedupKey(c));
        expect(aggregateByDedupKey([c, carolTokenNoPath]).uniqueCount).toBe(2);
        // The password profile with no path and the token profile with the
        // account path name the same drive, so they share one key.
        const carolToken = make({
            id: 'p6', protocol: 'webdav', providerId: 'puter-webdav',
            host: 'https://dav.puter.com/carol', port: 443, username: '-token',
        });
        expect(getStorageDedupKey(carolToken)).toBe(getStorageDedupKey(c));
        // An account written only in the query or fragment is no account
        // path: the key falls back as if there were none.
        const queryOnly = make({
            id: 'p7', protocol: 'webdav', providerId: 'puter-webdav',
            host: 'https://dav.puter.com?next=/carol', port: 443, username: '-token',
        });
        expect(getStorageDedupKey(queryOnly)).toBe('id:p7');
        const fragmentOnly = make({
            id: 'p8', protocol: 'webdav', providerId: 'puter-webdav',
            host: 'https://dav.puter.com#/carol', port: 443, username: 'dave',
        });
        expect(getStorageDedupKey(fragmentOnly)).toBe('webdav:puter-webdav:dave');
    });

    // One table for both twins: the Rust test reads the JSON between the
    // markers (`the_default_port_follows_the_scheme_as_the_ts_twin_does`).
    /* dedup-port-cases:begin */
    const DEDUP_PORT_CASES: Array<{ host: string; port: number; key: string }> = [
        { "host": "http://nas.example", "port": 0, "key": "webdav:nextcloud:nas.example:80:alice" },
        { "host": "http://nas.example:80", "port": 0, "key": "webdav:nextcloud:nas.example:80:alice" },
        { "host": "http://nas.example", "port": 80, "key": "webdav:nextcloud:nas.example:80:alice" },
        { "host": " HTTP://NAS.example/dav/", "port": 0, "key": "webdav:nextcloud:nas.example:80:alice" },
        { "host": "webdav://nas.example", "port": 0, "key": "webdav:nextcloud:nas.example:80:alice" },
        { "host": "https://nas.example", "port": 0, "key": "webdav:nextcloud:nas.example:alice" },
        { "host": "https://nas.example:443", "port": 0, "key": "webdav:nextcloud:nas.example:alice" },
        { "host": "webdavs://nas.example", "port": 0, "key": "webdav:nextcloud:nas.example:alice" },
        { "host": "nas.example", "port": 0, "key": "webdav:nextcloud:nas.example:alice" },
        { "host": "https://nas.example:80", "port": 0, "key": "webdav:nextcloud:nas.example:443~443~443~80:alice" },
        { "host": "https://nas.example", "port": 8443, "key": "webdav:nextcloud:nas.example:alice" },
        { "host": "http://nas.example", "port": 8443, "key": "webdav:nextcloud:nas.example:80:alice" },
        { "host": "nas.example", "port": 8443, "key": "webdav:nextcloud:nas.example:8443:alice" },
        { "host": "dav://nas.example", "port": 0, "key": "webdav:nextcloud:nas.example:80:alice" },
        { "host": "davs://nas.example", "port": 8443, "key": "webdav:nextcloud:nas.example:alice" }
    ];
    /* dedup-port-cases:end */

    // One table for both twins: the Rust test reads the JSON between the
    // markers (`a_port_written_at_the_end_of_the_path_is_the_key_port`).
    /* dedup-path-port-cases:begin */
    const DEDUP_PATH_PORT_CASES: Array<{ host: string; port: number; key: string }> = [
        { "host": "h.test/dav:123", "port": 443, "key": "webdav:nextcloud:h.test:123~443~443~443:alice" },
        { "host": "h.test/dav:123", "port": 8443, "key": "webdav:nextcloud:h.test:123~8443~8443~8443:alice" },
        { "host": "h.test/dav:123", "port": 123, "key": "webdav:nextcloud:h.test:123:alice" },
        { "host": " h.test/dav:123", "port": 8443, "key": "webdav:nextcloud:h.test:123~8443~8443~8443:alice" },
        { "host": " h.test/dav:123 ", "port": 8443, "key": "webdav:nextcloud:h.test:443~8443~8443~8443:alice" },
        { "host": "h.test/dav:443", "port": 443, "key": "webdav:nextcloud:h.test:alice" },
        { "host": "h.test/dav:443", "port": 8443, "key": "webdav:nextcloud:h.test:443~8443~8443~8443:alice" },
        { "host": "h.test/dav:0", "port": 8443, "key": "webdav:nextcloud:h.test:443~8443~8443~8443:alice" },
        { "host": "h.test/dav:0", "port": 443, "key": "webdav:nextcloud:h.test:alice" },
        { "host": "h.test/dav:+0", "port": 8443, "key": "webdav:nextcloud:h.test:443~8443~8443~8443:alice" },
        { "host": "h.test/dav", "port": 8443, "key": "webdav:nextcloud:h.test:8443:alice" },
        { "host": "h.test:8080/dav:123", "port": 443, "key": "webdav:nextcloud:h.test:8080:alice" },
        { "host": "https://h.test/dav:123", "port": 0, "key": "webdav:nextcloud:h.test:alice" },
        { "host": "h.test/dav?v=a:123", "port": 8443, "key": "webdav:nextcloud:h.test:123~8443~8443~8443:alice" },
        { "host": "h.test/dav#a:123", "port": 8443, "key": "webdav:nextcloud:h.test:123~8443~8443~8443:alice" },
        { "host": "h.test?v=a:123", "port": 8443, "key": "webdav:nextcloud:h.test:123~8443~123~8443:alice" },
        { "host": "h.test/dav:+123", "port": 8443, "key": "webdav:nextcloud:h.test:123~8443~8443~8443:alice" },
        { "host": "h.test/dav:99999", "port": 8443, "key": "webdav:nextcloud:h.test:443~8443~8443~8443:alice" },
        { "host": "h.test/dav:abc", "port": 8443, "key": "webdav:nextcloud:h.test:443~8443~8443~8443:alice" },
        { "host": "h.test:", "port": 443, "key": "webdav:nextcloud:h.test:alice" },
        { "host": "[fe80::1]/dav:123", "port": 8443, "key": "webdav:nextcloud:[fe80::1]:8443:alice" },
        { "host": "foo://h.test/dav:123", "port": 8443, "key": "webdav:nextcloud:foo:alice" }
    ];
    /* dedup-path-port-cases:end */

    it('a WebDAV path that ends in a port keys with that port', () => {
        // `h.test/dav:123` is the form CloudPanel saves and AeroCloud opens
        // port 123 for it: keyed with the port field 443 it was one drive
        // with `h.test:443`, and the quota of two servers was merged.
        for (const c of DEDUP_PATH_PORT_CASES) {
            const key = getStorageDedupKey(make({
                id: 'n', protocol: 'webdav', providerId: 'nextcloud', host: c.host, port: c.port, username: 'alice',
            }));
            expect(key, `${c.host} port ${c.port}`).toBe(c.key);
        }
        const pathPort = make({ id: 'a', protocol: 'webdav', providerId: 'nextcloud', host: 'h.test/dav:123', port: 443, username: 'alice' });
        const defaultPort = make({ id: 'b', protocol: 'webdav', providerId: 'nextcloud', host: 'h.test:443', port: 443, username: 'alice' });
        expect(getStorageDedupKey(pathPort)).not.toBe(getStorageDedupKey(defaultPort));
    });

    it('two profiles a surface connects to different ports never share a key', () => {
        // AeroCloud opens the port at the end of the path, the GUI, MCP and the
        // CLI open the port field: each pair reaches two servers on one surface.
        const nextcloud = (id: string, host: string, port: number) => getStorageDedupKey(make({
            id, protocol: 'webdav', providerId: 'nextcloud', host, port, username: 'alice',
        }));
        const pairs: Array<[[string, number], [string, number]]> = [
            // A trailing space: AeroCloud reads no port and opens 443, not 123.
            [[' h.test/dav:123 ', 443], ['h.test', 123]],
            // A port after a query: AeroCloud opens 123, not 8443.
            [['h.test/dav?v=a:123', 8443], ['h.test/dav:8443', 443]],
            // The GUI opens the port field 8443, not 123.
            [['h.test/dav:123', 8443], ['h.test', 123]],
        ];
        for (const [[hostA, portA], [hostB, portB]] of pairs) {
            expect(nextcloud('a', hostA, portA), `${hostA} vs ${hostB}`).not.toBe(nextcloud('b', hostB, portB));
        }
        const generic = (id: string, host: string, port: number) => getStorageDedupKey(make({
            id, protocol: 'webdav', host, port, username: 'alice',
        }));
        const pathPort = generic('a', 'nas.home/dav:5006', 443);
        expect(pathPort).not.toBe(generic('b', 'nas.home', 5006));
        expect(pathPort).not.toBe(generic('c', 'nas.home', 443));
        // AeroCloud and the GUI cut the port off a URL with no path and open
        // 443, MCP and the CLI open 8443: not the drive on 8443 alone.
        expect(generic('d', 'https://nas.home:8443', 443)).not.toBe(generic('e', 'nas.home', 8443));
        // With a path after the port every surface opens 8443: one drive.
        expect(generic('f', 'https://nas.home:8443/dav', 443)).toBe(generic('e', 'nas.home', 8443));
        // My Servers hands the field whole to the connect, which cuts `:8443`
        // and opens the port field 443; only the form splits `host:port`.
        expect(generic('g', 'nas.home:8443', 443)).not.toBe(generic('e', 'nas.home', 8443));
        expect(generic('h', 'nas.home:8443', 8443)).toBe(generic('e', 'nas.home', 8443));
        // The same ports on other surfaces: AeroCloud opens 8443 for the
        // first and 443 for the second, MCP and the CLI the other way round.
        expect(generic('i', 'nas.home/dav:8443', 443)).not.toBe(generic('d', 'https://nas.home:8443', 443));
        // A `{username}` template opens what its expansion opens.
        expect(generic('j', 'nas.home/dav/{username}:8443', 443)).toBe(generic('k', 'nas.home/dav/alice:8443', 443));
        expect(generic('l', 'https://nas.home:8443/{username}', 443)).toBe(generic('e', 'nas.home', 8443));
    });

    it('a hosted Nextcloud key keeps both ports when the surfaces disagree', () => {
        // AeroCloud opens 443 and the other surfaces 8443: the key is not the
        // 443 drive.
        const felicloud = (host: string, port: number) => getStorageDedupKey(make({
            id: 'f', protocol: 'webdav', providerId: 'felicloud', host, port, username: 'alice',
        }));
        expect(felicloud('cloud.felicloud.com/dav:443', 8443)).toBe('webdav:felicloud:443~8443~8443~8443:alice');
        expect(felicloud('cloud.felicloud.com/dav:443', 443)).toBe('webdav:felicloud:alice');
        const tabdigital = getStorageDedupKey(make({
            id: 't', protocol: 'webdav', providerId: 'tabdigital', host: 'fie.nl.tab.digital/dav:443', port: 8443, username: 'alice',
        }));
        expect(tabdigital).toBe('webdav:tabdigital:fie.nl.tab.digital:443~8443~8443~8443:alice');
    });

    // One table for both twins: the Rust test reads the JSON between the
    // markers (`a_generic_webdav_key_carries_the_port_the_connection_opens`).
    /* dedup-generic-webdav-cases:begin */
    const DEDUP_GENERIC_WEBDAV_CASES: Array<{ host: string; port: number; key: string }> = [
        { "host": "nas.home", "port": 5006, "key": "webdav-host:nas.home:5006:alice" },
        { "host": "nas.home", "port": 443, "key": "webdav-host:nas.home:alice" },
        { "host": "nas.home", "port": 0, "key": "webdav-host:nas.home:alice" },
        { "host": "nas.home:443", "port": 443, "key": "webdav-host:nas.home:alice" },
        { "host": "nas.home:8443", "port": 443, "key": "webdav-host:nas.home:8443~443~8443~8443:alice" },
        { "host": "http://nas.home", "port": 0, "key": "webdav-host:nas.home:80:alice" },
        { "host": "https://nas.home", "port": 8443, "key": "webdav-host:nas.home:alice" },
        { "host": "nas.home/dav:5006", "port": 443, "key": "webdav-host:nas.home:5006~443~443~443:alice" },
        { "host": "https://nas.home:8443", "port": 443, "key": "webdav-host:nas.home:443~443~443~8443:alice" },
        { "host": "https://nas.home:8443/dav", "port": 443, "key": "webdav-host:nas.home:8443:alice" },
        { "host": "nas.home:08443", "port": 443, "key": "webdav-host:nas.home:8443~443~443~8443:alice" },
        { "host": "[fe80::1]:5006/dav", "port": 443, "key": "webdav-host:[fe80::1]:5006:alice" },
        { "host": "foo://nas.home:2121", "port": 8443, "key": "webdav-host:foo:alice" },
        { "host": "nas.home:5006/dav:123", "port": 8443, "key": "webdav-host:nas.home:5006:alice" },
        { "host": "nas.home:0/dav", "port": 443, "key": "webdav-host:nas.home:443~0~0~0:alice" },
        { "host": "nas.home/dav/{username}:8443", "port": 443, "key": "webdav-host:nas.home:8443~443~443~443:alice" },
        { "host": "https://nas.home:8443/{username}", "port": 443, "key": "webdav-host:nas.home:8443:alice" },
        { "host": "nas.home:8443", "port": 5006, "key": "webdav-host:nas.home:8443~5006~8443~-:alice" },
        { "host": "nas.home/dav?next=https://other.example", "port": 8443, "key": "webdav-host:nas.home:alice" },
        { "host": "nas.home/dav?next=https://other.example", "port": 443, "key": "webdav-host:nas.home:alice" },
        { "host": "192.168.1.5/dav?next=https://other.example", "port": 8443, "key": "webdav-host:192.168.1.5:alice" },
        { "host": "nas.local/dav?next=https://other.example", "port": 8443, "key": "webdav-host:nas.local:alice" },
        { "host": "localhost/dav?next=https://other.example", "port": 80, "key": "webdav-host:localhost:443~80~80~80:alice" },
        { "host": "foo://192.168.1.5:2121", "port": 8443, "key": "webdav-host:foo:80:alice" },
        { "host": "foo://[::1]:2121", "port": 8443, "key": "webdav-host:foo:80:alice" },
        { "host": "foo://local.webdav.filen.io", "port": 1900, "key": "webdav-host:foo:443~80~80~80:alice" },
        { "host": "foo://10.example.com", "port": 8443, "key": "webdav-host:foo:alice" },
        { "host": "https://nas.home:8443", "port": 65536, "key": "webdav-host:nas.home:443~-~-~8443:alice" },
        { "host": "nas.home", "port": 74979, "key": "webdav-host:nas.home:9443:alice" },
        { "host": "foo://10.1.2.3", "port": 8443, "key": "webdav-host:foo:443~80~80~80:alice" },
        { "host": "foo://172.16.0.1", "port": 8443, "key": "webdav-host:foo:443~80~80~80:alice" },
        { "host": "foo://172.31.255.1", "port": 8443, "key": "webdav-host:foo:443~80~80~80:alice" },
        { "host": "foo://172.32.0.1", "port": 8443, "key": "webdav-host:foo:alice" },
        { "host": "foo://172.15.0.1", "port": 8443, "key": "webdav-host:foo:alice" },
        { "host": "foo://169.254.1.1", "port": 8443, "key": "webdav-host:foo:443~80~80~80:alice" },
        { "host": "foo://127.0.0.1", "port": 8443, "key": "webdav-host:foo:443~80~80~80:alice" },
        { "host": "foo://x.localhost", "port": 8443, "key": "webdav-host:foo:443~80~80~80:alice" },
        { "host": "foo://local.s3.filen.io", "port": 8443, "key": "webdav-host:foo:443~80~80~80:alice" },
        { "host": "foo://NAS.LOCAL", "port": 8443, "key": "webdav-host:foo:443~80~80~80:alice" },
        { "host": "foo://010.0.0.1", "port": 8443, "key": "webdav-host:foo:alice" },
        { "host": "foo://256.1.1.1", "port": 8443, "key": "webdav-host:foo:alice" },
        { "host": "foo://[::2]", "port": 8443, "key": "webdav-host:foo:alice" },
        { "host": "foo://192.169.0.1", "port": 8443, "key": "webdav-host:foo:alice" },
        { "host": "foo://10.1.1.256", "port": 8443, "key": "webdav-host:foo:alice" },
        { "host": "foo://localhost", "port": 8443, "key": "webdav-host:foo:443~80~80~80:alice" }
    ];
    /* dedup-generic-webdav-cases:end */

    // A `{username}` placeholder is filled on every connect, so a template
    // keys as what it opens for the profile's user name; a name the connect
    // refuses builds no URL on any surface. One table for both twins: the
    // Rust test reads the JSON between the markers
    // (`a_username_template_keys_as_what_the_connect_opens`).
    /* dedup-username-template-cases:begin */
    const DEDUP_USERNAME_TEMPLATE_CASES: Array<{ host: string; port: number; username: string; key: string }> = [
        {"host":"nas.home/dav/{username}:8443","port":443,"username":"alice","key":"webdav-host:nas.home:8443~443~443~443:alice"},
        {"host":"nas.home/dav/{username}:8443","port":443,"username":"","key":"webdav-host:nas.home:id:u"},
        {"host":"nas.home/dav/{username}:8443","port":443,"username":"  ","key":"webdav-host:nas.home:id:u"},
        {"host":"nas.home/dav/{username}:8443","port":443,"username":"..","key":"webdav-host:nas.home:.."},
        {"host":"nas.home/dav/{username}:8443","port":443,"username":".","key":"webdav-host:nas.home:."},
        {"host":"nas.home/dav/{username}:8443","port":443,"username":"a\\b","key":"webdav-host:nas.home:a\\b"},
        {"host":"nas.home/dav/{username}:8443","port":443,"username":"a\u0001b","key":"webdav-host:nas.home:a\u0001b"},
        {"host":"nas.home/dav/{username}:8443","port":443,"username":"ab","key":"webdav-host:nas.home:ab"},
        {"host":"nas.home/dav/{username}:8443","port":443,"username":"x{username}","key":"webdav-host:nas.home:x{username}"},
        {"host":"nas.home/dav/{username}:8443","port":443,"username":"a@b:1/c?d#e","key":"webdav-host:nas.home:8443~443~443~443:a@b%3A1/c?d#e"},
        {"host":"https://{username}.dav.example:8443","port":443,"username":"alice","key":"webdav-host:alice.dav.example:443~443~443~8443:alice"},
        {"host":"https://{username}.dav.example:8443","port":443,"username":"al-ice.b","key":"webdav-host:al-ice.b.dav.example:443~443~443~8443:al-ice.b"},
        {"host":"https://{username}.dav.example:8443","port":443,"username":"a_b","key":"webdav-host:{username}.dav.example:8443:a_b"},
        {"host":"https://{username}.dav.example:8443","port":443,"username":".a","key":"webdav-host:{username}.dav.example:8443:.a"},
        {"host":"https://{username}.dav.example:8443","port":443,"username":"a.","key":"webdav-host:{username}.dav.example:8443:a."},
        {"host":"https://{username}.dav.example:8443","port":443,"username":"a..b","key":"webdav-host:{username}.dav.example:8443:a..b"},
        {"host":"https://{username}@nas.home:8443/dav","port":443,"username":"a@b:1","key":"webdav-host:nas.home:8443:a@b%3A1"},
        {"host":"https://{username}@nas.home:8443","port":443,"username":"a@b:1","key":"webdav-host:nas.home:443~443~443~8443:a@b%3A1"},
        {"host":"https://{username}@nas.home:8443","port":443,"username":"x/y","key":"webdav-host:nas.home:443~443~443~8443:x/y"}
    ];
    /* dedup-username-template-cases:end */

    it('a username template keys as what the connect opens', () => {
        for (const c of DEDUP_USERNAME_TEMPLATE_CASES) {
            const key = getStorageDedupKey(make({
                id: 'u', protocol: 'webdav', host: c.host, port: c.port, username: c.username,
            }));
            expect(key, `${c.host} port ${c.port} user ${JSON.stringify(c.username)}`).toBe(c.key);
            // A user name the host can take keys as the host it names.
            if (/^[A-Za-z0-9-]+(\.[A-Za-z0-9-]+)*$/.test(c.username) && c.host.split('/')[2]?.includes('{username}')) {
                const literal = getStorageDedupKey(make({
                    id: 'l', protocol: 'webdav', host: c.host.split('{username}').join(c.username), port: c.port, username: c.username,
                }));
                expect(key, `${c.host} as its literal host`).toBe(literal);
            }
        }
    });

    it('round 5 pairs: the field port a reader opens, the user name apart from the port, a scheme in a query', () => {
        const key = (host: string, port: number, username = 'alice') => getStorageDedupKey(make({
            id: 'r', protocol: 'webdav', host, port, username,
        }));
        // MCP and the CLI cut a port field over 65535 to 16 bits and open the
        // port written in the URL: not the 443 drive.
        expect(key('https://nas.home:8443', 65536)).not.toBe(key('https://nas.home', 443));
        expect(key('https://nas.home:8443', 65536)).toBe('webdav-host:nas.home:443~-~-~8443:alice');
        // A `:` in the user name never reads as a port, and a `%3A` written in
        // the name is not the `:` the key writes so.
        expect(key('nas.home', 443, '8443:alice')).not.toBe(key('nas.home', 8443, 'alice'));
        expect(key('nas.home', 443, '8443%3Aalice')).not.toBe(key('nas.home', 443, '8443:alice'));
        // A `://` in a query is no scheme: the URL opens 443 for both field ports.
        expect(key('nas.home/dav?next=https://other.example', 8443)).toBe(key('nas.home/dav?next=https://other.example', 443));
    });

    it('a generic WebDAV key carries the port the connection opens', () => {
        // The key held the host alone, so `nas.home` on 5006 and on 443, two
        // servers, were one drive and one quota went missing from the total.
        for (const c of DEDUP_GENERIC_WEBDAV_CASES) {
            const key = getStorageDedupKey(make({
                id: 'g', protocol: 'webdav', host: c.host, port: c.port, username: 'alice',
            }));
            expect(key, `${c.host} port ${c.port}`).toBe(c.key);
        }
        const other = make({ id: 'a', protocol: 'webdav', host: 'nas.home', port: 5006, username: 'alice' });
        const standard = make({ id: 'b', protocol: 'webdav', host: 'nas.home', port: 443, username: 'alice' });
        expect(getStorageDedupKey(other)).not.toBe(getStorageDedupKey(standard));
    });

    it('a user-hosted WebDAV host with no port keys with the port its scheme connects to', () => {
        // `http://nas.example` connects to port 80: keyed with 443 it was two
        // drives beside `http://nas.example:80`, and the quota counted twice.
        for (const c of DEDUP_PORT_CASES) {
            const key = getStorageDedupKey(make({
                id: 'n', protocol: 'webdav', providerId: 'nextcloud', host: c.host, port: c.port, username: 'alice',
            }));
            expect(key, `${c.host} port ${c.port}`).toBe(c.key);
        }
    });

    it('case 4c4: user-hosted WebDAV presets key by host too', () => {
        // nextcloud, seafile and infinicloud take the server URL from the
        // user: the same user name on two servers is two drives, while case
        // and the default port do not split one.
        const a = make({
            id: 'n1', protocol: 'webdav', providerId: 'nextcloud',
            host: 'https://Cloud-A.example.com', port: 443, username: 'alice',
        });
        const b = make({
            id: 'n2', protocol: 'webdav', providerId: 'nextcloud',
            host: 'cloud-b.example.com', port: 443, username: 'alice',
        });
        expect(getStorageDedupKey(a)).toBe('webdav:nextcloud:cloud-a.example.com:alice');
        expect(getStorageDedupKey(b)).toBe('webdav:nextcloud:cloud-b.example.com:alice');
        const summary = aggregateByDedupKey([a, b]);
        expect(summary.uniqueCount).toBe(2);
        // Same host spelled differently, and the implicit vs explicit 443,
        // are the same drive.
        const c = make({
            id: 'n3', protocol: 'webdav', providerId: 'nextcloud',
            host: 'cloud-a.example.com', port: 0, username: 'alice',
        });
        expect(getStorageDedupKey(c)).toBe(getStorageDedupKey(a));
        // A non-default port is a different endpoint.
        const d = make({
            id: 'n4', protocol: 'webdav', providerId: 'nextcloud',
            host: 'cloud-a.example.com', port: 8443, username: 'alice',
        });
        expect(getStorageDedupKey(d)).toBe('webdav:nextcloud:cloud-a.example.com:8443:alice');
        // seafile and infinicloud follow the same rule.
        const s = make({
            id: 's1', protocol: 'webdav', providerId: 'seafile',
            host: 'https://seafile.example.com', port: 443, username: 'bob',
        });
        expect(getStorageDedupKey(s)).toBe('webdav:seafile:seafile.example.com:bob');
        const i = make({
            id: 'i1', protocol: 'webdav', providerId: 'infinicloud',
            host: 'https://alice-node.teracloud.jp', port: 443, username: 'alice@example.com',
        });
        expect(getStorageDedupKey(i)).toBe('webdav:infinicloud:alice-node.teracloud.jp:alice@example.com');
        // An embedded `:port` in the host and the port field name the same
        // endpoint: both spellings, and the explicit-443 forms, key alike.
        const embedded = make({
            id: 'n5', protocol: 'webdav', providerId: 'nextcloud',
            host: 'cloud-a.example.com:8443', port: 8443, username: 'alice',
        });
        expect(getStorageDedupKey(embedded)).toBe(getStorageDedupKey(d));
        const embedded443 = make({
            id: 'n6', protocol: 'webdav', providerId: 'nextcloud',
            host: 'https://cloud-a.example.com:443', port: 0, username: 'alice',
        });
        expect(getStorageDedupKey(embedded443)).toBe(getStorageDedupKey(a));
    });

    it('normalizeHost strips URL userinfo so secrets never reach a key', () => {
        expect(normalizeHost('https://user:pass@nas.example.com:8080/dav')).toBe('nas.example.com:8080');
        expect(normalizeHost('user:pass@nas.example.com/dav')).toBe('nas.example.com');
    });

    it('normalizeHost strips the query and fragment so secrets never reach a key', () => {
        expect(normalizeHost('https://cloud.example.com?access_token=SECRET')).toBe('cloud.example.com');
        expect(normalizeHost('cloud.example.com:8443#SECRET')).toBe('cloud.example.com:8443');
        expect(normalizeHost('https://cloud.example.com/dav?access_token=SECRET')).toBe('cloud.example.com');
        // An `@` inside the query is not userinfo: the host stays.
        expect(normalizeHost('https://cloud.example.com?next=a@b.example')).toBe('cloud.example.com');
        const withQuery = make({
            id: 'q1', protocol: 'webdav', providerId: 'nextcloud',
            host: 'https://cloud.example.com?access_token=SECRET', port: 443, username: 'alice',
        });
        const plain = make({
            id: 'q2', protocol: 'webdav', providerId: 'nextcloud',
            host: 'https://cloud.example.com', port: 443, username: 'alice',
        });
        expect(getStorageDedupKey(withQuery)).not.toContain('secret');
        expect(getStorageDedupKey(withQuery)).toBe(getStorageDedupKey(plain));
        // Generic WebDAV: the `webdav-host:` key.
        const dav = make({
            id: 'q5', protocol: 'webdav', host: 'https://dav.example.com/remote?token=SECRET',
            port: 443, username: 'alice',
        });
        const davPlain = make({
            id: 'q6', protocol: 'webdav', host: 'https://dav.example.com', port: 443, username: 'alice',
        });
        expect(getStorageDedupKey(dav)).toBe('webdav-host:dav.example.com:alice');
        expect(getStorageDedupKey(dav)).toBe(getStorageDedupKey(davPlain));
        // Custom S3: the `s3-host:` key.
        const s3 = make({
            id: 'q3', protocol: 's3', host: 'https://s3.example.com?X-Amz-Signature=SECRET',
            port: 443, username: 'AKIAEXAMPLE',
        });
        const s3Plain = make({
            id: 'q7', protocol: 's3', host: 'https://s3.example.com', port: 443, username: 'AKIAEXAMPLE',
        });
        expect(getStorageDedupKey(s3)).toMatch(/^s3-host:s3\.example\.com:/);
        expect(getStorageDedupKey(s3)).not.toContain('secret');
        expect(getStorageDedupKey(s3)).toBe(getStorageDedupKey(s3Plain));
        // FTP: the `host:` key.
        const ftp = make({
            id: 'q4', protocol: 'ftp', host: 'ftp.example.com#SECRET', port: 21, username: 'bob',
        });
        const ftpPlain = make({
            id: 'q8', protocol: 'ftp', host: 'ftp.example.com', port: 21, username: 'bob',
        });
        expect(getStorageDedupKey(ftp)).toMatch(/^host:[^:]+:ftp\.example\.com:21:bob$/);
        expect(getStorageDedupKey(ftp)).not.toContain('secret');
        expect(getStorageDedupKey(ftp)).toBe(getStorageDedupKey(ftpPlain));
    });

    it('case 4c8: Murena Workspace keys by preset id, matching the Rust dedup_key', () => {
        const profile = make({
            id: 'mu1', protocol: 'webdav', providerId: 'murena',
            host: 'https://murena.io/remote.php/dav/files/alice/', port: 443,
            username: 'alice',
            used: 1_000_000, total: 1_000_000_000,
        });
        expect(getStorageDedupKey(profile)).toBe('webdav:murena:alice');
    });

    it('case 4c9: a Murena profile imported from rclone keys like the preset one', () => {
        // The preset stores the server root as host; an rclone import stores the
        // bare origin (its DAV root goes to the start folder). Both count one drive.
        const preset = make({
            id: 'mu2', protocol: 'webdav', providerId: 'murena',
            host: 'https://murena.io/remote.php/dav/files/alice/', port: 443,
            username: 'alice',
        });
        const imported = make({
            id: 'mu3', protocol: 'webdav', providerId: 'murena',
            host: 'https://murena.io', port: 443,
            username: 'alice',
        });
        expect(getStorageDedupKey(imported)).toBe(getStorageDedupKey(preset));
    });

    it('case 4c10: an existing Nextcloud profile on murena.io and its Murena import count once', () => {
        // The same account as rclone_import's
        // an_existing_nextcloud_profile_and_its_murena_import_count_once: the
        // import names it murena and stores the bare host.
        for (const legacyHost of ['https://murena.io', 'https://murena.io/remote.php/dav/files/alice/', 'murena.io:443']) {
            const profiles = [
                make({
                    id: 'existing', protocol: 'webdav', providerId: 'nextcloud',
                    host: legacyHost, port: 443, username: 'alice',
                    used: 3_000_000_000, total: 1_000_000_000_000,
                }),
                make({
                    id: 'imported', protocol: 'webdav', providerId: 'murena',
                    host: 'murena.io', port: 443, username: 'alice',
                    used: 3_000_000_000, total: 1_000_000_000_000,
                }),
            ];
            const summary = aggregateByDedupKey(profiles);
            expect(summary.profiles, legacyHost).toBe(2);
            expect(summary.uniqueCount, legacyHost).toBe(1);
            expect(summary.totalUsed, legacyHost).toBe(3_000_000_000);
            expect(summary.totalTotal, legacyHost).toBe(1_000_000_000_000);
        }
    });

    it('case 4c11: one username on two tab.digital regional servers is two drives', () => {
        // Mirrors storage_dedup's one_username_on_two_tabdigital_servers_is_two_drives:
        // each tab.digital account lives on one regional server, so the same
        // username on fie.nl and fie.de is two accounts whose quotas add up,
        // while a generic Nextcloud profile on fie.nl stays fie.nl's drive.
        const nl = make({
            id: 'nl', protocol: 'webdav', providerId: 'tabdigital',
            host: 'https://fie.nl.tab.digital/remote.php/dav/files/alice/', port: 443,
            username: 'alice', used: 400, total: 1_000,
        });
        const de = make({
            id: 'de', protocol: 'webdav', providerId: 'tabdigital',
            host: 'https://fie.de.tab.digital/remote.php/dav/files/alice/', port: 443,
            username: 'alice', used: 300, total: 1_000,
        });
        const nlGeneric = make({
            id: 'nl-generic', protocol: 'webdav', providerId: 'nextcloud',
            host: 'https://fie.nl.tab.digital', port: 443,
            username: 'alice', used: 400, total: 1_000,
        });
        expect(getStorageDedupKey(nl)).not.toBe(getStorageDedupKey(de));
        expect(getStorageDedupKey(nlGeneric)).toBe(getStorageDedupKey(nl));
        const summary = aggregateByDedupKey([nl, de, nlGeneric]);
        expect(summary.uniqueCount).toBe(2);
        expect(summary.totalUsed).toBe(700);
        expect(summary.totalTotal).toBe(2_000);
    });

    it('case 4d: IBM COS same access key in two regions counts one drive', () => {
        // The frontend S3 mirror missed 'ibm-cos', so same-key profiles in
        // different regions keyed by host (two drives) while Rust keyed by
        // provider id (one drive). Parity with is_s3_preset.
        const profiles = [
            make({
                id: 'i1', protocol: 's3', providerId: 'ibm-cos',
                host: 's3.eu-de.cloud-object-storage.appdomain.cloud', port: 443,
                username: 'IBMACCESSKEY12345',
                used: 1_000_000_000, total: 5_000_000_000,
            }),
            make({
                id: 'i2', protocol: 's3', providerId: 'ibm-cos',
                host: 's3.us-south.cloud-object-storage.appdomain.cloud', port: 443,
                username: 'IBMACCESSKEY12345',
                used: 2_000_000_000, total: 5_000_000_000,
            }),
        ];
        const summary = aggregateByDedupKey(profiles);
        expect(summary.uniqueCount).toBe(1);
        expect(getStorageDedupKey(profiles[0]).startsWith('s3:ibm-cos:')).toBe(true);
        expect(getStorageDedupKey(profiles[0])).toBe(getStorageDedupKey(profiles[1]));
    });

    it('case 4e: Fastly same access key in two regions counts one drive', () => {
        // A Fastly access key is account-wide; the region is only the host label.
        const profiles = [
            make({
                id: 'f1', protocol: 's3', providerId: 'fastly',
                host: 'eu-central-1.object.fastlystorage.app', port: 443,
                username: 'FASTLYEXAMPLEKEY1',
                used: 1_000_000_000, total: 5_000_000_000,
            }),
            make({
                id: 'f2', protocol: 's3', providerId: 'fastly',
                host: 'us-east.object.fastlystorage.app', port: 443,
                username: 'FASTLYEXAMPLEKEY1',
                used: 2_000_000_000, total: 5_000_000_000,
            }),
        ];
        expect(aggregateByDedupKey(profiles).uniqueCount).toBe(1);
        expect(getStorageDedupKey(profiles[0]).startsWith('s3:fastly:')).toBe(true);
        expect(getStorageDedupKey(profiles[0])).toBe(getStorageDedupKey(profiles[1]));
    });

    it('case 4e2: Coritan same access key in two regions counts one drive', () => {
        // A Coritan access key is account-wide; the region is only the host label.
        const profiles = [
            make({
                id: 'c1', protocol: 's3', providerId: 'coritan',
                host: 'https://s3.fra.coritan.com:7337', port: 7337,
                username: 'CORITANEXAMPLEKEY',
                used: 1_000_000_000, total: 5_000_000_000,
            }),
            make({
                id: 'c2', protocol: 's3', providerId: 'coritan',
                host: 'https://s3.sin.coritan.com:7337', port: 7337,
                username: 'CORITANEXAMPLEKEY',
                used: 2_000_000_000, total: 5_000_000_000,
            }),
        ];
        expect(aggregateByDedupKey(profiles).uniqueCount).toBe(1);
        expect(getStorageDedupKey(profiles[0]).startsWith('s3:coritan:')).toBe(true);
        expect(getStorageDedupKey(profiles[0])).toBe(getStorageDedupKey(profiles[1]));
    });

    it('case 4f: a stored preset alias keys like its preset (counted once)', () => {
        // fastly-object-storage, backblaze-b2 and azure-blob are manifest
        // aliases: an old or hand-edited profile may carry them.
        const pair = (canonical: string, alias: string, host: string) => [
            make({
                id: `${canonical}-1`, protocol: 's3', providerId: canonical,
                host, port: 443, username: 'ALIASEXAMPLEKEY01',
                used: 1_000_000_000, total: 5_000_000_000,
            }),
            make({
                id: `${canonical}-2`, protocol: 's3', providerId: alias,
                host, port: 443, username: 'ALIASEXAMPLEKEY01',
                used: 1_000_000_000, total: 5_000_000_000,
            }),
        ];
        for (const [canonical, alias, host] of [
            ['fastly', 'fastly-object-storage', 'eu-central-1.object.fastlystorage.app'],
            ['backblaze', 'backblaze-b2', 's3.us-west-004.backblazeb2.com'],
        ]) {
            const profiles = pair(canonical, alias, host);
            expect(getStorageDedupKey(profiles[1]), alias).toBe(getStorageDedupKey(profiles[0]));
            const summary = aggregateByDedupKey(profiles);
            expect(summary.uniqueCount, alias).toBe(1);
            // The cached quota counts once, not twice.
            expect(summary.totalUsed, alias).toBe(1_000_000_000);
        }
    });

    it('case 5: OAuth keyed by email, not by display name', () => {
        const profiles = [
            make({
                id: 'o1', protocol: 'googledrive', providerId: 'googledrive',
                username: 'user@gmail.com',
                used: 1_000_000, total: 15_000_000_000,
            }),
            make({
                id: 'o2', protocol: 'googledrive', providerId: 'googledrive',
                username: 'user@gmail.com',
                used: 1_000_000, total: 15_000_000_000,
            }),
        ];
        const summary = aggregateByDedupKey(profiles);
        expect(summary.uniqueCount).toBe(1);
        const key = getStorageDedupKey(profiles[0]);
        expect(key.startsWith('oauth:googledrive:')).toBe(true);
        expect(key).toContain('user@gmail.com');
    });

    it('case 6: quota summed once per dedup key (not 3x)', () => {
        const profiles = ['a', 'b', 'c'].map(id => make({
            id, protocol: 's3', providerId: 'wasabi',
            host: 's3.wasabisys.com', port: 443,
            username: 'AKIA_SAME_KEY_HERE_X',
            used: 1_000_000_000, total: 10_000_000_000,
        }));
        const summary = aggregateByDedupKey(profiles);
        expect(summary.profiles).toBe(3);
        expect(summary.uniqueCount).toBe(1);
        expect(summary.totalUsed).toBe(1_000_000_000); // 1 GB, not 3 GB
        expect(summary.totalTotal).toBe(10_000_000_000);
    });

    it('opaque token usernames fall back to id:<profileId>', () => {
        // Two Drime profiles with very long opaque tokens as username -> two
        // separate dedup keys (no false dedup).
        const opaque = 'thisisaverylongopaquetokenstringwithoutemailorspacesabc';
        const profiles = [
            make({ id: 'd1', protocol: 'drime', providerId: 'drime', username: opaque, used: 0, total: 20_000_000_000 }),
            make({ id: 'd2', protocol: 'drime', providerId: 'drime', username: opaque, used: 0, total: 20_000_000_000 }),
        ];
        const summary = aggregateByDedupKey(profiles);
        expect(summary.uniqueCount).toBe(2);
        expect(getStorageDedupKey(profiles[0])).not.toBe(getStorageDedupKey(profiles[1]));
    });

    it('divergent quotas use Math.max, never sum', () => {
        const profiles = [
            make({
                id: 'p1', protocol: 's3', providerId: 'wasabi',
                host: 's3.wasabisys.com', port: 443,
                username: 'AKIA_SAME',
                used: 40_000_000_000, total: 1_000_000_000_000,
            }),
            make({
                id: 'p2', protocol: 's3', providerId: 'wasabi',
                host: 's3.wasabisys.com', port: 443,
                username: 'AKIA_SAME',
                used: 50_000_000_000, total: 1_000_000_000_000,
            }),
        ];
        const summary = aggregateByDedupKey(profiles);
        expect(summary.uniqueCount).toBe(1);
        expect(summary.totalUsed).toBe(50_000_000_000); // max, not 90 GB
    });

    it('breakdown groups by protocol class, sorted by total desc', () => {
        const profiles = [
            make({ id: '1', protocol: 'sftp', host: 'a', port: 22, username: 'u', used: 100, total: 1000 }),
            make({ id: '2', protocol: 'sftp', host: 'b', port: 22, username: 'u', used: 50, total: 500 }),
            make({ id: '3', protocol: 'googledrive', providerId: 'googledrive', username: 'x@y.com', used: 9000, total: 10000 }),
            make({ id: '4', protocol: 'ftp', host: 'c', port: 21, username: 'u' }),
        ];
        const summary = aggregateByDedupKey(profiles);
        expect(summary.byProtocolClass.length).toBeGreaterThanOrEqual(3);
        // First row should be the class with the largest deduped total. With
        // these inputs it's OAuth (Google Drive, 10k > 1.5k SFTP).
        expect(summary.byProtocolClass[0].protocolClass).toBe('OAuth');
        expect(summary.byProtocolClass[0].profiles).toBe(1);
        // FTP rows have no quota -> they go to the bottom of the breakdown.
        const ftpRow = summary.byProtocolClass.find(r => r.protocolClass === 'FTP');
        expect(ftpRow?.total).toBe(0);
    });

    it('normalizeHost strips scheme, www, trailing slash and path', () => {
        expect(normalizeHost('https://Www.Example.com/dav/')).toBe('example.com');
        expect(normalizeHost('webdavs://nas.local:8080/share')).toBe('nas.local:8080');
        expect(normalizeHost('http://host/')).toBe('host');
        expect(normalizeHost('  HOST  ')).toBe('host');
    });

    it('normalizeUser returns undefined for opaque tokens', () => {
        expect(normalizeUser('user@example.com')).toBe('user@example.com');
        expect(normalizeUser('  Alice  ')).toBe('alice');
        expect(normalizeUser('a'.repeat(50))).toBeUndefined();
        expect(normalizeUser('deadbeef'.repeat(8))).toBeUndefined(); // hex 64 char
        expect(normalizeUser('')).toBeUndefined();
        expect(normalizeUser(undefined)).toBeUndefined();
    });

    it('LifetimeCloud WebDAV dedup keys template and expanded URLs identically, separates users, and skips opaque tokens', () => {
        const aliceTemplate = make({
            id: 'lc-alice-tmpl',
            protocol: 'webdav',
            providerId: 'lifetimecloud',
            host: 'https://lifetimecloud.me/dav/{username}/',
            port: 443,
            username: 'alice',
        });
        const aliceExpanded = make({
            id: 'lc-alice-exp',
            protocol: 'webdav',
            providerId: 'lifetimecloud',
            host: 'https://lifetimecloud.me/dav/alice/',
            port: 443,
            username: 'alice',
        });
        const bobTemplate = make({
            id: 'lc-bob-tmpl',
            protocol: 'webdav',
            providerId: 'lifetimecloud',
            host: 'https://lifetimecloud.me/dav/{username}/',
            port: 443,
            username: 'bob',
        });
        const opaqueA = make({
            id: 'lc-tok-a',
            protocol: 'webdav',
            providerId: 'lifetimecloud',
            host: 'https://lifetimecloud.me/dav/{username}/',
            port: 443,
            username: 'deadbeef'.repeat(8),
        });
        const opaqueB = make({
            id: 'lc-tok-b',
            protocol: 'webdav',
            providerId: 'lifetimecloud',
            host: 'https://lifetimecloud.me/dav/{username}/',
            port: 443,
            username: 'deadbeef'.repeat(8),
        });

        expect(getStorageDedupKey(aliceTemplate)).toBe('webdav:lifetimecloud:alice');
        expect(getStorageDedupKey(aliceExpanded)).toBe('webdav:lifetimecloud:alice');
        expect(getStorageDedupKey(bobTemplate)).toBe('webdav:lifetimecloud:bob');
        expect(getStorageDedupKey(opaqueA)).toBe('webdav:lifetimecloud:id:lc-tok-a');
        expect(getStorageDedupKey(opaqueB)).toBe('webdav:lifetimecloud:id:lc-tok-b');
        expect(aggregateByDedupKey([aliceTemplate, aliceExpanded, bobTemplate]).uniqueCount).toBe(2);
    });
});

describe('a generic Nextcloud profile on a hosted preset domain', () => {
    it.each([
        ['murena', 'https://murena.io', 'https://murena.io/remote.php/dav/files/alice/'],
        ['felicloud', 'https://cloud.felicloud.com', 'https://cloud.felicloud.com/remote.php/dav/files/alice/'],
        ['tabdigital', 'https://fie.nl.tab.digital/remote.php/dav/files/alice/', 'https://fie.nl.tab.digital/remote.php/dav/files/alice/'],
    ])('keys like the %s preset and counts one quota', (preset, genericHost, presetHost) => {
        const legacy = make({ id: 'legacy', protocol: 'webdav', providerId: 'nextcloud', host: genericHost,
            port: 443, username: 'alice', used: 400, total: 1000 });
        const imported = make({ id: 'imported', protocol: 'webdav', providerId: preset, host: presetHost,
            port: 443, username: 'alice', used: 400, total: 1000 });
        expect(getStorageDedupKey(legacy)).toBe(getStorageDedupKey(imported));
        const summary = aggregateByDedupKey([legacy, imported]);
        expect(summary.uniqueCount).toBe(1);
        expect(summary.totalUsed).toBe(400);
        expect(summary.totalTotal).toBe(1000);
    });

    it('leaves a lookalike domain a Nextcloud host', () => {
        expect(hostedNextcloudPresetForHost('https://murena.io.evil.example')).toBeUndefined();
        expect(hostedNextcloudPresetForHost('https://notmurena.io')).toBeUndefined();
        expect(getStorageDedupKey(make({ id: 'x', protocol: 'webdav', providerId: 'nextcloud',
            host: 'https://murena.io.evil.example', port: 443, username: 'alice' })))
            .toMatch(/^webdav:nextcloud:/);
    });

    // The host a key names is the host the connection reaches: for each of
    // these spellings normalizeHost gives the host the URL parser reads (as
    // the Rust twin the_key_host_is_the_host_the_connection_reaches does with
    // the url crate), `www.` and the port aside.
    it('reads the host the connection reaches', () => {
        for (const raw of [
            'https://murena.io/?next=a@b.example',
            'https://evil.example\\@murena.io/',
            'https://evil.example\\@murena.io',
            'https://murena.io@evil.example/',
            'https://user:pw@murena.io/',
            'https://evil.example#@murena.io',
            'https://evil.example?@murena.io',
            'https://evil.example;@murena.io/',
            'https://murena.io.evil.example/',
            'https://evil.example/@murena.io',
            'https://murena.io\\remote.php\\dav',
            'https://Cloud.Example.com:8443/remote.php/dav/files/alice/',
        ]) {
            const expected = new URL(raw).hostname.replace(/^www\./, '');
            expect(normalizeHost(raw).split(':')[0], raw).toBe(expected);
        }
        expect(hostedNextcloudPresetForHost('https://evil.example\\@murena.io/')).toBeUndefined();
    });

    // The rclone import names a remote after its host with this table; the
    // dedup must read the same one, or a re-import counts as a second drive.
    it('uses the domain table of nextcloud_preset_for_host (HOSTED_NEXTCLOUD_DOMAINS)', () => {
        const rust = readFileSync(new URL('../../src-tauri/src/bridge_shared.rs', import.meta.url), 'utf8');
        const start = rust.indexOf('pub(crate) const HOSTED_NEXTCLOUD_DOMAINS');
        const body = rust.slice(start, rust.indexOf('];', start));
        const rustTable = [...body.matchAll(/\("([^"]+)", "([^"]+)"\)/g)].map(m => [m[1], m[2]]);
        expect(rustTable.length).toBeGreaterThan(0);
        for (const [domain, preset] of rustTable) {
            expect(hostedNextcloudPresetForHost(`https://${domain}`), domain).toBe(preset);
            expect(hostedNextcloudPresetForHost(`https://sub.${domain}:443/x`), domain).toBe(preset);
        }
        const ts = readFileSync(new URL('./storageDedup.ts', import.meta.url), 'utf8');
        const tsStart = ts.indexOf('const HOSTED_NEXTCLOUD_PRESET_DOMAINS');
        const tsBody = ts.slice(tsStart, ts.indexOf('];', tsStart));
        const tsTable = [...tsBody.matchAll(/\['([^']+)', '([^']+)'\]/g)].map(m => [m[1], m[2]]);
        expect(tsTable).toEqual(rustTable);
    });
});

// One table with the Rust `dedup_key` (src/shared/hosted-nextcloud-dedup-cases.json):
// a hosted Nextcloud account keys once whatever URL, port or query the profile
// wrote, and a self-hosted one keeps its host and effective port.
describe('hosted Nextcloud keys (src/shared/hosted-nextcloud-dedup-cases.json)', () => {
    it('keys every profile as the shared table says', () => {
        expect(hostedNextcloudDedupCases.cases.length).toBeGreaterThanOrEqual(10);
        for (const c of hostedNextcloudDedupCases.cases) {
            expect(getStorageDedupKey(make({ id: c.case, protocol: 'webdav', providerId: c.providerId,
                host: c.host, port: c.port, username: c.username })), c.case).toBe(c.key);
        }
    });
});
