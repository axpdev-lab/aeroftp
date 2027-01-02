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
import { s3ProviderForEndpoint, s3ProviderForHost } from '../providers/s3HostMap';
import { ServerProfile, telnyxProfileLabel } from '../types';
import hostedNextcloudDedupCases from '../shared/hosted-nextcloud-dedup-cases.json';
import s3HostMap from '../shared/s3-host-map.json';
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
    options?: ServerProfile['options'];
}

const make = (opts: MakeProfileOpts): ServerProfile => ({
    id: opts.id,
    name: opts.name ?? opts.id,
    host: opts.host ?? '',
    port: opts.port ?? 0,
    username: opts.username ?? '',
    protocol: opts.protocol,
    providerId: opts.providerId,
    ...(opts.options ? { options: opts.options } : {}),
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

    it('Dosya WebDAV and SFTP of one email are one drive, Dosya S3 stays apart', () => {
        // Both sign in with the account email (SFTP reads its letter case,
        // the key does not); S3 signs in with an access key (Rust twin
        // `dosya_webdav_and_sftp_of_one_email_are_one_drive_and_s3_stays_apart`).
        const dav = make({
            id: 'dw', protocol: 'webdav', providerId: 'dosya-webdav',
            host: 'https://api.dosya.dev/webdav/', port: 443, username: 'alice@example.com',
            used: 1_000, total: 5_000,
        });
        const sftp = make({
            id: 'ds', protocol: 'sftp', providerId: 'dosya-sftp',
            host: 'sftp.dosya.dev', port: 2222, username: 'Alice@Example.com',
            used: 1_000, total: 5_000,
        });
        const s3 = make({
            id: 'd3', protocol: 's3', providerId: 'dosya-s3',
            host: 'https://api.dosya.dev/s3', port: 443, username: 'DOSYAKEY0123456789',
        });
        const other = make({
            id: 'ds2', protocol: 'sftp', providerId: 'dosya-sftp',
            host: 'sftp.dosya.dev', port: 2222, username: 'bob@example.com',
        });
        expect(getStorageDedupKey(dav)).toBe('family:dosya:alice@example.com');
        expect(getStorageDedupKey(sftp)).toBe(getStorageDedupKey(dav));
        expect(getStorageDedupKey(s3)).toMatch(/^s3:dosya-s3:/);
        expect(getStorageDedupKey(other)).not.toBe(getStorageDedupKey(sftp));
        const summary = aggregateByDedupKey([dav, sftp]);
        expect(summary.uniqueCount).toBe(1);
        expect(summary.totalUsed).toBe(1_000);
    });

    // One Telnyx key is one storage, held as the key (a Custom S3 profile) or
    // as its label (the form, an import). Rust twin
    // `a_telnyx_key_and_its_label_are_one_storage`.
    it('a Telnyx key and its label are one storage', async () => {
        const label = await telnyxProfileLabel('KEY123');
        const make1 = (username: string, providerId: string, host: string, options = {}) =>
            make({ id: `${username}${host}`, protocol: 's3', providerId, host, port: 443, username, options, used: 1_000, total: 5_000 });
        const preset = make1(label, 'telnyx', '');
        const raw = make1(' KEY123 ', 'custom-s3', 'https://eu-central-1.telnyxcloudstorage.com');
        const byOption = make1('KEY123', 'custom-s3', '', { endpoint: 'https://us-central-1.telnyxcloudstorage.com' });
        expect(getStorageDedupKey(raw)).toBe(getStorageDedupKey(preset));
        expect(getStorageDedupKey(byOption)).toBe(getStorageDedupKey(preset));
        expect(getStorageDedupKey(preset)).not.toContain('KEY123');
        const summary = aggregateByDedupKey([preset, raw, byOption]);
        expect(summary.uniqueCount).toBe(1);
        expect(summary.totalUsed).toBe(1_000);
        // Another key, and another service with a key of that shape, stay apart.
        expect(getStorageDedupKey(make1('KEY124', 'telnyx', ''))).not.toBe(getStorageDedupKey(preset));
        expect(getStorageDedupKey(make1('KEY123', 'custom-s3', 'https://s3.example.com'))).not.toBe(getStorageDedupKey(preset));
        // A key long enough for a second SHA-256 block reads the same label too.
        const long = `KEY${'0123456789abcdef'.repeat(5)}`;
        expect(getStorageDedupKey(make1(long, 'telnyx', ''))).toBe(getStorageDedupKey(make1(await telnyxProfileLabel(long), 'telnyx', '')));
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
        { "host": "https://nas.example:80", "port": 0, "key": "webdav:nextcloud:nas.example:80:alice" },
        { "host": "https://nas.example", "port": 80, "key": "webdav:nextcloud:nas.example:alice" },
        { "host": "https://nas.example:80", "port": 80, "key": "webdav:nextcloud:nas.example:80:alice" },
        { "host": "webdavs://nas.example", "port": 80, "key": "webdav:nextcloud:nas.example:alice" },
        { "host": "davs://nas.example", "port": 80, "key": "webdav:nextcloud:nas.example:alice" },
        { "host": "https://nas.example", "port": 8443, "key": "webdav:nextcloud:nas.example:8443:alice" },
        { "host": "http://nas.example", "port": 8443, "key": "webdav:nextcloud:nas.example:8443:alice" },
        { "host": "http://nas.example", "port": 443, "key": "webdav:nextcloud:nas.example:80:alice" },
        { "host": "nas.example", "port": 8443, "key": "webdav:nextcloud:nas.example:8443:alice" },
        { "host": "dav://nas.example", "port": 0, "key": "webdav:nextcloud:nas.example:80:alice" },
        { "host": "davs://nas.example", "port": 8443, "key": "webdav:nextcloud:nas.example:8443:alice" }
    ];
    /* dedup-port-cases:end */

    // One table for both twins: the Rust test reads the JSON between the
    // markers (`a_port_written_at_the_end_of_the_path_is_the_key_port`).
    /* dedup-path-port-cases:begin */
    const DEDUP_PATH_PORT_CASES: Array<{ host: string; port: number; key: string }> = [
        { "host": "h.test/dav:123", "port": 443, "key": "webdav:nextcloud:h.test:123:alice" },
        { "host": "h.test/dav:123", "port": 8443, "key": "webdav:nextcloud:h.test:123:alice" },
        { "host": "h.test/dav:123", "port": 123, "key": "webdav:nextcloud:h.test:123:alice" },
        { "host": " h.test/dav:123", "port": 8443, "key": "webdav:nextcloud:h.test:123:alice" },
        { "host": " h.test/dav:123 ", "port": 8443, "key": "webdav:nextcloud:h.test:123:alice" },
        { "host": "h.test/dav:443", "port": 443, "key": "webdav:nextcloud:h.test:alice" },
        { "host": "h.test/dav:443", "port": 8443, "key": "webdav:nextcloud:h.test:alice" },
        { "host": "h.test/dav:0", "port": 8443, "key": "webdav:nextcloud:h.test:alice" },
        { "host": "h.test/dav:0", "port": 443, "key": "webdav:nextcloud:h.test:alice" },
        { "host": "h.test/dav:+0", "port": 8443, "key": "webdav:nextcloud:h.test:8443:alice" },
        { "host": "h.test/dav", "port": 8443, "key": "webdav:nextcloud:h.test:8443:alice" },
        { "host": "h.test:8080/dav:123", "port": 443, "key": "webdav:nextcloud:h.test:8080:alice" },
        { "host": "https://h.test/dav:123", "port": 0, "key": "webdav:nextcloud:h.test:alice" },
        { "host": "h.test/dav?v=a:123", "port": 8443, "key": "webdav:nextcloud:h.test:8443:alice" },
        { "host": "h.test/dav#a:123", "port": 8443, "key": "webdav:nextcloud:h.test:8443:alice" },
        { "host": "h.test?v=a:123", "port": 8443, "key": "webdav:nextcloud:h.test:8443~8443~123~8443:alice" },
        { "host": "h.test/dav:+123", "port": 8443, "key": "webdav:nextcloud:h.test:8443:alice" },
        { "host": "h.test/dav:99999", "port": 8443, "key": "webdav:nextcloud:h.test:8443:alice" },
        { "host": "h.test/dav:abc", "port": 8443, "key": "webdav:nextcloud:h.test:8443:alice" },
        { "host": "h.test:", "port": 443, "key": "webdav:nextcloud:h.test:alice" },
        { "host": "[fe80::1]/dav:123", "port": 8443, "key": "webdav:nextcloud:[fe80::1]:123:alice" },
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

    it('profiles share a key exactly when every surface opens one port', () => {
        // Before #1712 each review pair was two servers on one surface; since
        // #1712 every reader reads the field by one rule (`readServerField`),
        // so each pair opens one port everywhere and is one drive. The last
        // pairs still differ on a surface. Held equal to the Rust test
        // `profiles_share_a_key_exactly_when_every_surface_opens_one_port`.
        const nextcloud = (id: string, host: string, port: number) => getStorageDedupKey(make({
            id, protocol: 'webdav', providerId: 'nextcloud', host, port, username: 'alice',
        }));
        const pairs: Array<[[string, number], [string, number], boolean]> = [
            // A trailing space: trimmed, the written port is read.
            [[' h.test/dav:123 ', 443], ['h.test', 123], true],
            // A `:digits` in a query is part of the query.
            [['h.test/dav?v=a:123', 8443], ['h.test/dav:8443', 443], true],
            // The port written after the path wins over the port field.
            [['h.test/dav:123', 8443], ['h.test', 123], true],
            // A URL keeps its port on every surface.
            [['https://nas.home:8443', 443], ['nas.home', 8443], true],
            // A port written after the host wins over the port field.
            [['nas.home:8443', 443], ['nas.home', 8443], true],
            [['nas.home/dav:8443', 443], ['https://nas.home:8443', 443], true],
            // Another port: two servers.
            [['h.test/dav:123', 8443], ['h.test', 8443], false],
            // The GUI connect form still splits a bare `host:port` first.
            [['h.test?v=a:123', 8443], ['h.test', 8443], false],
        ];
        for (const [[hostA, portA], [hostB, portB], shared] of pairs) {
            expect(nextcloud('a', hostA, portA) === nextcloud('b', hostB, portB), `${hostA} vs ${hostB}`).toBe(shared);
        }
        const generic = (id: string, host: string, port: number) => getStorageDedupKey(make({
            id, protocol: 'webdav', host, port, username: 'alice',
        }));
        // Every surface opens the port written after the path: the 5006 drive.
        const pathPort = generic('a', 'nas.home/dav:5006', 443);
        expect(pathPort).toBe(generic('b', 'nas.home', 5006));
        expect(pathPort).not.toBe(generic('c', 'nas.home', 443));
        expect(generic('f', 'https://nas.home:8443/dav', 443)).toBe(generic('e', 'nas.home', 8443));
        expect(generic('h', 'nas.home:8443', 8443)).toBe(generic('e', 'nas.home', 8443));
        // A `{username}` template opens what its expansion opens.
        expect(generic('j', 'nas.home/dav/{username}:8443', 443)).toBe(generic('k', 'nas.home/dav/alice:8443', 443));
        expect(generic('l', 'https://nas.home:8443/{username}', 443)).toBe(generic('e', 'nas.home', 8443));
    });

    it('a hosted Nextcloud key reads the port written in its field', () => {
        // `/dav:443` on the port field 8443 opens 443 on every surface
        // (`readServerField`, since #1712): the 443 drive. Held equal to the
        // Rust test of the same name.
        const felicloud = (host: string, port: number) => getStorageDedupKey(make({
            id: 'f', protocol: 'webdav', providerId: 'felicloud', host, port, username: 'alice',
        }));
        expect(felicloud('cloud.felicloud.com/dav:443', 8443)).toBe('webdav:felicloud:alice');
        expect(felicloud('cloud.felicloud.com/dav:443', 443)).toBe('webdav:felicloud:alice');
        const tabdigital = (host: string, port: number) => getStorageDedupKey(make({
            id: 't', protocol: 'webdav', providerId: 'tabdigital', host, port, username: 'alice',
        }));
        expect(tabdigital('fie.nl.tab.digital/dav:443', 8443)).toBe('webdav:tabdigital:fie.nl.tab.digital:alice');
        expect(tabdigital('fie.nl.tab.digital/dav:8443', 443)).not.toBe(tabdigital('fie.nl.tab.digital/dav:443', 443));
    });

    // One table for both twins: the Rust test reads the JSON between the
    // markers (`a_generic_webdav_key_carries_the_port_the_connection_opens`).
    /* dedup-generic-webdav-cases:begin */
    const DEDUP_GENERIC_WEBDAV_CASES: Array<{ host: string; port: number; key: string }> = [
        { "host": "nas.home", "port": 5006, "key": "webdav-host:nas.home:5006:alice" },
        { "host": "nas.home", "port": 443, "key": "webdav-host:nas.home:alice" },
        { "host": "nas.home", "port": 0, "key": "webdav-host:nas.home:alice" },
        { "host": "nas.home:443", "port": 443, "key": "webdav-host:nas.home:alice" },
        { "host": "nas.home:8443", "port": 443, "key": "webdav-host:nas.home:8443:alice" },
        { "host": "http://nas.home", "port": 0, "key": "webdav-host:nas.home:80:alice" },
        { "host": "https://nas.home", "port": 8443, "key": "webdav-host:nas.home:8443:alice" },
        { "host": "nas.home/dav:5006", "port": 443, "key": "webdav-host:nas.home:5006:alice" },
        { "host": "https://nas.home:8443", "port": 443, "key": "webdav-host:nas.home:8443:alice" },
        { "host": "https://nas.home:8443/dav", "port": 443, "key": "webdav-host:nas.home:8443:alice" },
        { "host": "nas.home:08443", "port": 443, "key": "webdav-host:nas.home:8443:alice" },
        { "host": "[fe80::1]:5006/dav", "port": 443, "key": "webdav-host:[fe80::1]:5006:alice" },
        { "host": "foo://nas.home:2121", "port": 8443, "key": "webdav-host:foo:alice" },
        { "host": "nas.home:5006/dav:123", "port": 8443, "key": "webdav-host:nas.home:5006:alice" },
        { "host": "nas.home:0/dav", "port": 443, "key": "webdav-host:nas.home:alice" },
        { "host": "nas.home/dav/{username}:8443", "port": 443, "key": "webdav-host:nas.home:8443:alice" },
        { "host": "https://nas.home:8443/{username}", "port": 443, "key": "webdav-host:nas.home:8443:alice" },
        { "host": "nas.home:8443", "port": 5006, "key": "webdav-host:nas.home:8443:alice" },
        { "host": "nas.home/dav?next=https://other.example", "port": 8443, "key": "webdav-host:nas.home:alice" },
        { "host": "nas.home/dav?next=https://other.example", "port": 443, "key": "webdav-host:nas.home:alice" },
        { "host": "192.168.1.5/dav?next=https://other.example", "port": 8443, "key": "webdav-host:192.168.1.5:alice" },
        { "host": "nas.local/dav?next=https://other.example", "port": 8443, "key": "webdav-host:nas.local:alice" },
        { "host": "localhost/dav?next=https://other.example", "port": 80, "key": "webdav-host:localhost:80:alice" },
        { "host": "foo://192.168.1.5:2121", "port": 8443, "key": "webdav-host:foo:80:alice" },
        { "host": "foo://[::1]:2121", "port": 8443, "key": "webdav-host:foo:80:alice" },
        { "host": "foo://local.webdav.filen.io", "port": 1900, "key": "webdav-host:foo:80:alice" },
        { "host": "foo://10.example.com", "port": 8443, "key": "webdav-host:foo:alice" },
        { "host": "https://nas.home:8443", "port": 65536, "key": "webdav-host:nas.home:8443:alice" },
        { "host": "https://nas.home", "port": 65536, "key": "webdav-host:nas.home:alice" },
        { "host": "https://nas.home", "port": 70000, "key": "webdav-host:nas.home:443~-~-~4464:alice" },
        { "host": "nas.home", "port": 74979, "key": "webdav-host:nas.home:9443:alice" },
        { "host": "foo://10.1.2.3", "port": 8443, "key": "webdav-host:foo:80:alice" },
        { "host": "foo://172.16.0.1", "port": 8443, "key": "webdav-host:foo:80:alice" },
        { "host": "foo://172.31.255.1", "port": 8443, "key": "webdav-host:foo:80:alice" },
        { "host": "foo://172.32.0.1", "port": 8443, "key": "webdav-host:foo:alice" },
        { "host": "foo://172.15.0.1", "port": 8443, "key": "webdav-host:foo:alice" },
        { "host": "foo://169.254.1.1", "port": 8443, "key": "webdav-host:foo:80:alice" },
        { "host": "foo://127.0.0.1", "port": 8443, "key": "webdav-host:foo:80:alice" },
        { "host": "foo://x.localhost", "port": 8443, "key": "webdav-host:foo:80:alice" },
        { "host": "foo://local.s3.filen.io", "port": 8443, "key": "webdav-host:foo:80:alice" },
        { "host": "foo://NAS.LOCAL", "port": 8443, "key": "webdav-host:foo:80:alice" },
        { "host": "foo://010.0.0.1", "port": 8443, "key": "webdav-host:foo:alice" },
        { "host": "foo://256.1.1.1", "port": 8443, "key": "webdav-host:foo:alice" },
        { "host": "foo://[::2]", "port": 8443, "key": "webdav-host:foo:alice" },
        { "host": "foo://192.169.0.1", "port": 8443, "key": "webdav-host:foo:alice" },
        { "host": "foo://10.1.1.256", "port": 8443, "key": "webdav-host:foo:alice" },
        { "host": "foo://localhost", "port": 8443, "key": "webdav-host:foo:80:alice" }
    ];
    /* dedup-generic-webdav-cases:end */

    // The scheme each surface hands the connect moves the port where the URL
    // reads none (a `://` in a path or a query, an unknown scheme): the GUI
    // sends the saved `webdavScheme`, AeroCloud and MCP/CLI add a preset's
    // default when the preset owns the address. One table for both twins: the
    // Rust test reads the JSON between the markers
    // (`the_webdav_scheme_moves_the_port_as_each_surface_reads_it`).
    /* dedup-webdav-scheme-cases:begin */
    const DEDUP_WEBDAV_SCHEME_CASES: Array<{
        host: string; port: number; providerId?: string; options: Record<string, unknown>; key: string;
    }> = [
        {"host":"nas.home/dav?next=https://other.example","port":8443,"options":{"webdavScheme":"http"},"key":"webdav-host:nas.home:80:alice"},
        {"host":"nas.home/dav?next=https://other.example","port":443,"options":{},"key":"webdav-host:nas.home:alice"},
        {"host":"nas.home/dav?next=https://other.example","port":80,"options":{},"key":"webdav-host:nas.home:80:alice"},
        {"host":"nas.home/dav?next=https://other.example","port":80,"options":{"webdavScheme":"https"},"key":"webdav-host:nas.home:alice"},
        {"host":"nas.home/dav?next=https://other.example","port":8443,"options":{"webdavScheme":"HTTP"},"key":"webdav-host:nas.home:80:alice"},
        {"host":"nas.home/dav?next=https://other.example","port":8443,"options":{"tls_mode":"http"},"key":"webdav-host:nas.home:80:alice"},
        {"host":"nas.home/dav?next=https://other.example","port":8443,"options":{"tlsMode":"http"},"key":"webdav-host:nas.home:80:alice"},
        {"host":"nas.home/dav?next=https://other.example","port":8443,"options":{"webdavScheme":"auto"},"key":"webdav-host:nas.home:alice"},
        {"host":"nas.home/dav?next=https://other.example","port":8443,"options":{"tls_mode":"http","webdavScheme":"https"},"key":"webdav-host:nas.home:alice"},
        {"host":"nas.home","port":8443,"options":{"webdavScheme":"http"},"key":"webdav-host:nas.home:8443:alice"},
        {"host":"foo://nas.home","port":8443,"options":{"webdavScheme":"http"},"key":"webdav-host:foo:80:alice"},
        {"host":"127.0.0.1/dav?next=https://x","port":8443,"providerId":"megacmd-webdav","options":{},"key":"webdav-host:127.0.0.1:alice"},
        {"host":"remote.example/dav?next=https://x","port":8443,"providerId":"megacmd-webdav","options":{},"key":"webdav-host:remote.example:alice"},
        {"host":"127.0.0.1/dav?next=https://x","port":8443,"providerId":"megacmd-webdav","options":{"endpoint":"https://remote.example"},"key":"webdav-host:127.0.0.1:alice"},
        {"host":"127.0.0.1/dav?next=https://x","port":8443,"providerId":"megacmd-webdav","options":{"webdavScheme":"https"},"key":"webdav-host:127.0.0.1:alice"},
        {"host":"local.webdav.filen.io/dav?next=https://x","port":8443,"providerId":"filen-desktop-webdav","options":{},"key":"webdav-host:local.webdav.filen.io:alice"},
        {"host":"foo://0x7f.1","port":8443,"options":{},"key":"webdav-host:foo:alice"},
        {"host":"foo://167772161","port":8443,"options":{},"key":"webdav-host:foo:alice"},
        {"host":"foo://127.0.0.1","port":443,"providerId":"megacmd-webdav","options":{},"key":"webdav-host:foo:80~443~443~80:alice"},
        {"host":"foo://127.0.0.1\u0085","port":443,"providerId":"megacmd-webdav","options":{},"key":"webdav-host:foo:80~443~443~80:alice"},
        {"host":"foo://remote.example","port":443,"providerId":"megacmd-webdav","options":{},"key":"webdav-host:foo:alice"},
        {"host":"foo://127.0.0.1","port":443,"providerId":"megacmd-webdav","options":{"endpoint":"https://remote.example"},"key":"webdav-host:foo:alice"},
        {"host":"foo://127.0.0.1","port":443,"providerId":"megacmd-webdav","options":{"webdavScheme":"auto"},"key":"webdav-host:foo:alice"},
        {"host":"foo://local.webdav.filen.io","port":443,"providerId":"filen-desktop-webdav","options":{},"key":"webdav-host:foo:80~443~443~80:alice"},
        {"host":"foo://127.0.0.1","port":443,"options":{},"key":"webdav-host:foo:alice"},
        {"host":"127.0.0.1","port":0,"providerId":"megacmd-webdav","options":{},"key":"webdav-host:127.0.0.1:4443:alice"},
        {"host":"","port":0,"providerId":"megacmd-webdav","options":{},"key":"webdav-host::4443:alice"},
        {"host":"","port":0,"providerId":"filen-desktop-webdav","options":{},"key":"webdav-host::1900:alice"},
        {"host":"h.test/dav:123 ","port":443,"providerId":"quotaless-webdav","options":{},"key":"webdav-host:h.test:123:alice"},
        {"host":"h.test/dav:123 ","port":0,"providerId":"quotaless-webdav","options":{},"key":"webdav-host:h.test:123:alice"},
        {"host":"","port":0,"providerId":"tabdigital-webdav","options":{},"key":"webdav:tabdigital::alice"},
        {"host":"","port":0,"providerId":"koofr","options":{},"key":"family:koofr:alice"},
        {"host":"nas.home","port":0,"options":{},"key":"webdav-host:nas.home:alice"},
        {"host":"","port":8443,"providerId":"filen-desktop-webdav","options":{},"key":"webdav-host::8443:alice"},
        {"host":":4443","port":0,"providerId":"megacmd-webdav","options":{},"key":"webdav-host::4443:4443:alice"},
        {"host":"h.test/dav:123 ","port":443,"providerId":"filen-desktop-s3","options":{},"key":"webdav-host:h.test:123:alice"},
        {"host":"foo://localhost","port":443,"providerId":"megacmd-webdav","options":{},"key":"webdav-host:foo:80~443~443~80:alice"},
        {"host":"nas.home/dav?next=https://other.example","port":443,"options":{"tlsMode":"http","webdavScheme":""},"key":"webdav-host:nas.home:80~443~443~80:alice"},
        {"host":"nas.home/dav?next=https://other.example","port":443,"options":{},"key":"webdav-host:nas.home:alice"},
        {"host":"nas.home/dav?next=https://other.example","port":443,"options":{"tls_mode":"http","webdavScheme":"  "},"key":"webdav-host:nas.home:80~443~443~80:alice"},
        {"host":"nas.home/dav?next=https://other.example","port":443,"options":{"ftpsMode":"http"},"key":"webdav-host:nas.home:80:alice"},
        {"host":"nas.home/dav?next=https://other.example","port":443,"options":{"ftpsMode":"http","tlsMode":"https"},"key":"webdav-host:nas.home:alice"},
        {"host":"nas.home/dav?next=https://other.example","port":443,"options":{"TlsMode":"http"},"key":"webdav-host:nas.home:80~443~443~80:alice"},
        {"host":"nas.home/dav?next=https://other.example","port":443,"options":{"tlsMode":true},"key":"webdav-host:nas.home:alice"},
        {"host":"nas.home","port":443,"options":{"port":8443},"key":"webdav-host:nas.home:alice"},
        {"host":"nas.home","port":443,"options":{"port":"8443"},"key":"webdav-host:nas.home:alice"},
        {"host":"nas.home","port":443,"options":{"Port":8443},"key":"webdav-host:nas.home:alice"},
        {"host":"nas.home","port":443,"options":{"port":"+8443"},"key":"webdav-host:nas.home:alice"},
        {"host":"nas.home","port":443,"options":{"port":"8443 "},"key":"webdav-host:nas.home:alice"},
        {"host":"nas.home","port":443,"options":{"port":70000},"key":"webdav-host:nas.home:alice"},
        {"host":"nas.home","port":443,"options":{"port":8443.5},"key":"webdav-host:nas.home:alice"},
        {"host":"nas.home","port":443,"options":{"port":true},"key":"webdav-host:nas.home:alice"},
        {"host":"nas.home","port":443,"options":{"port":-1},"key":"webdav-host:nas.home:alice"},
        {"host":"nas.home:8443","port":443,"options":{"port":0},"key":"webdav-host:nas.home:8443:alice"},
        {"host":"nas.home:8443","port":443,"options":{"port":"0"},"key":"webdav-host:nas.home:8443:alice"},
        {"host":"nas.home","port":0,"providerId":"quotaless-webdav","options":{"port":"9000"},"key":"webdav-host:nas.home:8080:alice"},
        {"host":"foo://127.0.0.1","port":443,"providerId":"megacmd-webdav","options":{"ftpsMode":"https"},"key":"webdav-host:foo:80~443~443~80:alice"},
        {"host":"foo://127.0.0.1","port":443,"providerId":"megacmd-webdav","options":{"tlsMode":""},"key":"webdav-host:foo:80~443~443~80:alice"},
        {"host":"nas.home/dav?next=https://other.example","port":443,"options":{"tls_mode":"http","tlsMode":"https"},"key":"webdav-host:nas.home:80:alice"},
        {"host":"nas.home/dav?next=https://other.example","port":443,"options":{"ftpsMode":"http","tlsMode":true},"key":"webdav-host:nas.home:alice"},
        {"host":"nas.home:8443","port":443,"options":{"port":9000},"key":"webdav-host:nas.home:8443:alice"},
        {"host":"https://nas.home:8443","port":8443,"options":{"port":"9000"},"key":"webdav-host:nas.home:8443:alice"}
    ];
    /* dedup-webdav-scheme-cases:end */

    // Text the keys read as Rust reads it: `trim` strips U+0085 and keeps
    // U+FEFF, lowercasing is ASCII only (`É` stays `É`), and a WebDAV key keeps
    // a leading `www.` while every other protocol drops it. One table for both
    // twins (`the_keys_read_text_as_rust_reads_it`).
    /* dedup-text-normalization-cases:begin */
    const DEDUP_TEXT_NORMALIZATION_CASES: Array<{
        protocol: string; host: string; port: number; username: string;
        providerId?: string; options?: Record<string, unknown>; key: string;
    }> = [
        {"protocol":"webdav","host":"www.example.com","port":443,"username":"alice","key":"webdav-host:www.example.com:alice"},
        {"protocol":"webdav","host":"example.com","port":443,"username":"alice","key":"webdav-host:example.com:alice"},
        {"protocol":"webdav","host":"https://{username}.example.com","port":443,"username":"www","key":"webdav-host:www.example.com:www"},
        {"protocol":"webdav","host":"https://www.example.com","port":443,"username":"www","key":"webdav-host:www.example.com:www"},
        {"protocol":"webdav","host":"https://WWW.Example.com:8443/dav","port":443,"username":"alice","key":"webdav-host:www.example.com:8443:alice"},
        {"protocol":"webdav","host":"www.cloud.example","port":443,"username":"alice","providerId":"nextcloud","key":"webdav:nextcloud:www.cloud.example:alice"},
        {"protocol":"webdav","host":"cloud.example","port":443,"username":"alice","providerId":"nextcloud","key":"webdav:nextcloud:cloud.example:alice"},
        {"protocol":"webdav","host":"https://www.murena.io/remote.php/dav/files/alice","port":443,"username":"alice","providerId":"nextcloud","key":"webdav:murena:alice"},
        {"protocol":"webdav","host":"https://murena.io/remote.php/dav/files/alice","port":443,"username":"alice","providerId":"nextcloud","key":"webdav:murena:alice"},
        {"protocol":"sftp","host":"www.example.com","port":22,"username":"alice","key":"host:sftp:example.com:22:alice"},
        {"protocol":"sftp","host":"example.com","port":22,"username":"alice","key":"host:sftp:example.com:22:alice"},
        {"protocol":"webdav","host":"\u0085nas.home\u0085","port":8443,"username":"\u0085alice\u0085","key":"webdav-host:nas.home:8443:alice"},
        {"protocol":"webdav","host":"\ufeffnas.home\ufeff","port":8443,"username":"\ufeffalice\ufeff","key":"webdav-host:\ufeffnas.home\ufeff:8443:\ufeffalice\ufeff"},
        {"protocol":"sftp","host":"\u0085nas.home\u0085","port":22,"username":"\u0085alice\u0085","key":"host:sftp:nas.home:22:alice"},
        {"protocol":"sftp","host":"\ufeffnas.home\ufeff","port":22,"username":"\ufeffalice\ufeff","key":"host:sftp:\ufeffnas.home\ufeff:22:\ufeffalice\ufeff"},
        {"protocol":"webdav","host":"nas.home","port":443,"username":"\u00c9:alice","key":"webdav-host:nas.home:\u00c9%3Aalice"},
        {"protocol":"webdav","host":"nas.home","port":443,"username":"\u00e9:alice","key":"webdav-host:nas.home:\u00e9%3Aalice"},
        {"protocol":"sftp","host":"nas.home","port":22,"username":"\u00c9lise","key":"host:sftp:nas.home:22:\u00c9lise"},
        {"protocol":"sftp","host":"nas.home","port":22,"username":"\u00e9lise","key":"host:sftp:nas.home:22:\u00e9lise"},
        {"protocol":"webdav","host":"https://nas.home","port":443,"username":"alice","options":{"webdavScheme":"HTTP\u0085"},"key":"webdav-host:nas.home:alice"},
        {"protocol":"webdav","host":"\u0085nas.home/dav?next=https://x\u0085","port":8443,"username":"alice","key":"webdav-host:nas.home:alice"}
    ];
    /* dedup-text-normalization-cases:end */

    // A hosted Nextcloud preset is recognised on the host the template names,
    // so a template keys as its literal host (`a_hosted_template_keys_as_its_literal_host`).
    /* dedup-hosted-template-cases:begin */
    const DEDUP_HOSTED_TEMPLATE_CASES: Array<{
        protocol: string; host: string; port: number; username: string; providerId?: string; key: string;
    }> = [
        {"protocol":"webdav","host":"https://{username}.murena.io","port":443,"username":"alice","providerId":"nextcloud","key":"webdav:murena:alice"},
        {"protocol":"webdav","host":"https://alice.murena.io","port":443,"username":"alice","providerId":"nextcloud","key":"webdav:murena:alice"},
        {"protocol":"webdav","host":"https://{username}.felicloud.com/remote.php/dav/files/alice/","port":443,"username":"alice","providerId":"nextcloud","key":"webdav:felicloud:alice"},
        {"protocol":"webdav","host":"https://alice.felicloud.com/remote.php/dav/files/alice/","port":443,"username":"alice","providerId":"nextcloud","key":"webdav:felicloud:alice"},
        {"protocol":"webdav","host":"https://{username}.tab.digital","port":443,"username":"fie","providerId":"nextcloud","key":"webdav:tabdigital:fie.tab.digital:fie"},
        {"protocol":"webdav","host":"https://fie.tab.digital","port":443,"username":"fie","providerId":"nextcloud","key":"webdav:tabdigital:fie.tab.digital:fie"},
        {"protocol":"webdav","host":"https://{username}.tab.digital","port":443,"username":"a..b","providerId":"nextcloud","key":"webdav:tabdigital:{username}.tab.digital:a..b"},
        {"protocol":"webdav","host":"https://{username}/remote.php/dav/files/x/","port":443,"username":"murena.io","providerId":"nextcloud","key":"webdav:murena:murena.io"},
        {"protocol":"webdav","host":"https://murena.io/remote.php/dav/files/x/","port":443,"username":"murena.io","providerId":"nextcloud","key":"webdav:murena:murena.io"},
        {"protocol":"webdav","host":"https://cloud.{username}","port":443,"username":"felicloud.com","providerId":"nextcloud","key":"webdav:felicloud:felicloud.com"},
        {"protocol":"webdav","host":"https://cloud.felicloud.com","port":443,"username":"felicloud.com","providerId":"nextcloud","key":"webdav:felicloud:felicloud.com"},
        {"protocol":"webdav","host":"https://fie.{username}","port":443,"username":"tab.digital","providerId":"nextcloud","key":"webdav:tabdigital:fie.tab.digital:tab.digital"},
        {"protocol":"webdav","host":"https://fie.tab.digital","port":443,"username":"tab.digital","providerId":"nextcloud","key":"webdav:tabdigital:fie.tab.digital:tab.digital"}
    ];
    /* dedup-hosted-template-cases:end */

    const textKey = (c: { protocol: string; host: string; port: number; username: string; providerId?: string; options?: Record<string, unknown> }) =>
        getStorageDedupKey(make({
            id: 't', protocol: c.protocol as ServerProfile['protocol'], host: c.host, port: c.port, username: c.username,
            providerId: c.providerId, options: c.options as ServerProfile['options'],
        }));

    it('the keys read text as Rust reads it', () => {
        for (const c of DEDUP_TEXT_NORMALIZATION_CASES) {
            expect(textKey(c), JSON.stringify(c)).toBe(c.key);
        }
        const [www, apex, wwwTemplate, wwwLiteral] = DEDUP_TEXT_NORMALIZATION_CASES.map(textKey);
        expect(www).not.toBe(apex);
        expect(wwwTemplate).toBe(wwwLiteral);
        const rows = DEDUP_TEXT_NORMALIZATION_CASES.map(textKey);
        expect(rows[5]).not.toBe(rows[6]);
        expect(rows[7]).toBe(rows[8]);
        expect(rows[9]).toBe(rows[10]);
        expect(rows[15]).not.toBe(rows[16]);
        expect(rows[17]).not.toBe(rows[18]);
    });

    it('a hosted template keys as its literal host', () => {
        const keys = DEDUP_HOSTED_TEMPLATE_CASES.map((c) => {
            const key = textKey(c);
            expect(key, JSON.stringify(c)).toBe(c.key);
            return key;
        });
        expect(keys[0]).toBe(keys[1]);
        expect(keys[2]).toBe(keys[3]);
        expect(keys[4]).toBe(keys[5]);
        expect(keys[0].startsWith('webdav:murena:')).toBe(true);
        expect(keys[2].startsWith('webdav:felicloud:')).toBe(true);
        expect(keys[4].startsWith('webdav:tabdigital:')).toBe(true);
        // The preset's domain written by the user name itself.
        expect(keys[7]).toBe(keys[8]);
        expect(keys[9]).toBe(keys[10]);
        expect(keys[11]).toBe(keys[12]);
        expect(keys[7].startsWith('webdav:murena:')).toBe(true);
        expect(keys[9].startsWith('webdav:felicloud:')).toBe(true);
        expect(keys[11].startsWith('webdav:tabdigital:')).toBe(true);
    });

    it('the WebDAV scheme moves the port as each surface reads it', () => {
        for (const c of DEDUP_WEBDAV_SCHEME_CASES) {
            const key = getStorageDedupKey(make({
                id: 's', protocol: 'webdav', host: c.host, port: c.port, username: 'alice',
                providerId: c.providerId, options: c.options as ServerProfile['options'],
            }));
            expect(key, `${c.host} port ${c.port} ${JSON.stringify(c.options)}`).toBe(c.key);
        }
        const key = (port: number, options: Record<string, unknown>) => getStorageDedupKey(make({
            id: 's', protocol: 'webdav', host: 'nas.home/dav?next=https://other.example', port, username: 'alice',
            options: options as ServerProfile['options'],
        }));
        // `http` on 8443 opens 80, `auto` on 443 opens 443: two servers.
        expect(key(8443, { webdavScheme: 'http' })).not.toBe(key(443, {}));
        // On `http` these hosts open 80 whatever the port field: one server.
        expect(key(8443, { webdavScheme: 'http' })).toBe(key(443, { webdavScheme: 'http' }));
    });

    // A `{username}` placeholder is filled on every connect, so a template
    // keys as what it opens for the profile's user name; a name the connect
    // refuses builds no URL on any surface. One table for both twins: the
    // Rust test reads the JSON between the markers
    // (`a_username_template_keys_as_what_the_connect_opens`).
    /* dedup-username-template-cases:begin */
    const DEDUP_USERNAME_TEMPLATE_CASES: Array<{ host: string; port: number; username: string; key: string }> = [
        {"host":"nas.home/dav/{username}:8443","port":443,"username":"alice","key":"webdav-host:nas.home:8443:alice"},
        {"host":"nas.home/dav/{username}:8443","port":443,"username":"","key":"webdav-host:nas.home:id:u"},
        {"host":"nas.home/dav/{username}:8443","port":443,"username":"  ","key":"webdav-host:nas.home:id:u"},
        {"host":"nas.home/dav/{username}:8443","port":443,"username":"..","key":"webdav-host:nas.home:.."},
        {"host":"nas.home/dav/{username}:8443","port":443,"username":".","key":"webdav-host:nas.home:."},
        {"host":"nas.home/dav/{username}:8443","port":443,"username":"a\\b","key":"webdav-host:nas.home:a\\b"},
        {"host":"nas.home/dav/{username}:8443","port":443,"username":"a\u0001b","key":"webdav-host:nas.home:a\u0001b"},
        {"host":"nas.home/dav/{username}:8443","port":443,"username":"ab","key":"webdav-host:nas.home:a\u0085b"},
        {"host":"nas.home/dav/{username}:8443","port":443,"username":"x{username}","key":"webdav-host:nas.home:x{username}"},
        {"host":"nas.home/dav/{username}:8443","port":443,"username":"a@b:1/c?d#e","key":"webdav-host:nas.home:8443:a@b%3A1/c?d#e"},
        {"host":"https://{username}.dav.example:8443","port":443,"username":"alice","key":"webdav-host:alice.dav.example:8443:alice"},
        {"host":"https://{username}.dav.example:8443","port":443,"username":"al-ice.b","key":"webdav-host:al-ice.b.dav.example:8443:al-ice.b"},
        {"host":"https://{username}.dav.example:8443","port":443,"username":"a_b","key":"webdav-host:{username}.dav.example:8443:a_b"},
        {"host":"https://{username}.dav.example:8443","port":443,"username":".a","key":"webdav-host:{username}.dav.example:8443:.a"},
        {"host":"https://{username}.dav.example:8443","port":443,"username":"a.","key":"webdav-host:{username}.dav.example:8443:a."},
        {"host":"https://{username}.dav.example:8443","port":443,"username":"a..b","key":"webdav-host:{username}.dav.example:8443:a..b"},
        {"host":"https://{username}@nas.home:8443/dav","port":443,"username":"a@b:1","key":"webdav-host:nas.home:8443:a@b%3A1"},
        {"host":"https://{username}@nas.home:8443","port":443,"username":"a@b:1","key":"webdav-host:nas.home:8443:a@b%3A1"},
        {"host":"https://{username}@nas.home:8443","port":443,"username":"x/y","key":"webdav-host:nas.home:8443:x/y"}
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
        expect(key('https://nas.home:8443', 65536)).toBe('webdav-host:nas.home:8443:alice');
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

    it('case 4e3: STRG same access key in two regions counts one drive', () => {
        // A STRG access key is account-wide; the region is only the host label.
        const profiles = [
            make({
                id: 's1', protocol: 's3', providerId: 'strg',
                host: 'https://s3.eu-central-1.strg.net', port: 443,
                username: 'STRGEXAMPLEKEY',
                used: 1_000_000_000, total: 10_000_000_000,
            }),
            make({
                id: 's2', protocol: 's3', providerId: 'strg',
                host: 'https://s3.us-east-1.strg.net', port: 443,
                username: 'STRGEXAMPLEKEY',
                used: 2_000_000_000, total: 10_000_000_000,
            }),
        ];
        expect(aggregateByDedupKey(profiles).uniqueCount).toBe(1);
        expect(getStorageDedupKey(profiles[0]).startsWith('s3:strg:')).toBe(true);
        expect(getStorageDedupKey(profiles[0])).toBe(getStorageDedupKey(profiles[1]));
    });

    it('case 4e4: GMX WebDAV same email on two profiles counts one drive', () => {
        // A GMX app password belongs to the mailbox, not to the profile: two
        // profiles of the same account are one drive.
        const profiles = [
            make({
                id: 'g1', protocol: 'webdav', providerId: 'gmx-webdav',
                host: 'https://storage-file-eu.gmx.com', port: 443,
                username: 'name@gmx.com',
                used: 1_000_000_000, total: 2_000_000_000,
            }),
            make({
                id: 'g2', protocol: 'webdav', providerId: 'gmx-webdav',
                host: 'https://storage-file-eu.gmx.com', port: 443,
                username: 'name@gmx.com',
                used: 1_000_000_000, total: 2_000_000_000,
            }),
        ];
        expect(aggregateByDedupKey(profiles).uniqueCount).toBe(1);
        expect(getStorageDedupKey(profiles[0])).toBe('webdav:gmx-webdav:name@gmx.com');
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
            ['linode-object-storage', 'linode', 'de-fra-1.linodeobjects.com'],
        ]) {
            const profiles = pair(canonical, alias, host);
            expect(getStorageDedupKey(profiles[1]), alias).toBe(getStorageDedupKey(profiles[0]));
            const summary = aggregateByDedupKey(profiles);
            expect(summary.uniqueCount, alias).toBe(1);
            // The cached quota counts once, not twice.
            expect(summary.totalUsed, alias).toBe(1_000_000_000);
        }
    });

    // Mirrors the Rust `an_s3_profile_without_a_preset_keys_like_the_preset_of_its_host`.
    it('keys a self-hosted S3 server by the address its connection opens', () => {
        const key = (id: string, providerId: string | undefined, host: string, port: number, endpoint?: string, username = 'minioadmin') => getStorageDedupKey(make({
            id, protocol: 's3', providerId, host, port, username,
            options: { bucket: id, ...(endpoint === undefined ? {} : { endpoint }) },
        }));
        for (const provider of [undefined, 'custom-s3', 'minio']) {
            const one = key('a', provider, '', 443, 'http://one.example.com:9000');
            // Two servers with one default access key are two storages.
            expect(key('b', provider, '', 443, 'http://two.example.com:9000'), provider).not.toBe(one);
            expect(key('b', provider, '', 443, 'http://one.example.com:9100'), provider).not.toBe(one);
            expect(key('b', provider, 'one.example.com', 9100), provider).not.toBe(key('a', provider, 'one.example.com', 9200));
            // One server, however the profile writes it.
            for (const [host, port, endpoint] of [
                ['one.example.com', 9000, undefined],
                ['one.example.com:9000', 443, undefined],
                ['http://One.example.com:9000/', 443, undefined],
                ['', 9000, 'one.example.com'],
                ['', 9000, 'http://one.example.com'],
                ['', 443, ' http://one.example.com:9000/ '],
                // The endpoint is the address used, not the server beside it.
                ['two.example.com', 443, 'http://one.example.com:9000'],
                ['one.example.com', 9000, ' '],
            ] as const) {
                expect(key('b', provider, host, port, endpoint), `${provider} ${host} ${port} ${endpoint}`).toBe(one);
            }
            // The normal port is not written in the key.
            expect(key('a', provider, 's3.example.com', 443), provider).toBe(key('b', provider, '', 443, 'https://s3.example.com:443'));
            expect(key('a', provider, 's3.example.com', 443), provider).toMatch(/^s3-host:s3\.example\.com:[^:]+$/);
            // No address: nothing says that two profiles are one account.
            expect(key('a', provider, '', 443), provider).toBe('id:a');
            expect(key('b', provider, ' ', 443, ' '), provider).toBe('id:b');
            // Nor does an address that opens nothing.
            expect(key('a', provider, '', 443, 'http://one example.com'), provider).toBe('id:a');
        }
        // An Amazon S3 profile without an address opens Amazon: two buckets of
        // one access key stay one account.
        expect(key('a', 'amazon-s3', '', 443)).toBe(key('b', 'amazon-s3', 's3.amazonaws.com', 443));
        expect(key('a', 'amazon-s3', '', 443)).not.toBe(key('b', 'amazon-s3', '', 443, undefined, 'KEYEXAMPLE0001'));
    });

    it('keys an S3 profile without a preset like the preset its host belongs to', () => {
        const s3 = (providerId: string | undefined, host: string, endpoint?: string, username = 'KEYEXAMPLE0001') =>
            getStorageDedupKey(make({
                id: `${providerId}-${host}-${endpoint}`, protocol: 's3', providerId, host, port: 443, username,
                options: endpoint === undefined ? undefined : { endpoint },
            }));
        // The presets whose profiles key by the account, not by the host.
        const keyedByAccount = (id: string) => !s3(id, 'one.example.com').startsWith('s3-host:');
        let joined = 0;
        for (const { host, providerId } of s3HostMap.cases) {
            for (const id of [undefined, '', 'custom-s3', 'amazon-s3']) {
                if (providerId && keyedByAccount(providerId)) {
                    joined++;
                    const preset = s3(providerId, host);
                    expect(s3(id, host), `${id} ${host}`).toBe(preset);
                    expect(s3(id, `https://${host}:443/`), `${id} ${host} as a URL`).toBe(preset);
                    expect(s3(id, '', `https://${host}`), `${id} ${host} as endpoint`).toBe(preset);
                    // The endpoint is the address used: the host beside it does not decide.
                    expect(s3(id, 's3.example.com', host), `${id} ${host} over the host`).toBe(preset);
                    // Telnyx is read from either address, to keep its key out.
                    if (providerId !== 'telnyx') {
                        expect(s3(id, host, 'https://s3.example.com'), `${id} ${host} under another endpoint`).toMatch(/^s3-host:/);
                    }
                    expect(s3(id, host, ' '), `${id} ${host} with a blank endpoint`).toBe(preset);
                } else {
                    expect(s3(id, host), `${id} ${host}`).toMatch(/^s3-host:/);
                }
            }
        }
        expect(joined).toBeGreaterThan(100);
        const one = s3('custom-s3', 'de-fra-1.linodeobjects.com');
        // Two access keys are two accounts, and without one nothing says the account is the same.
        expect(s3('custom-s3', 'de-fra-1.linodeobjects.com', undefined, 'KEYEXAMPLE0002')).not.toBe(one);
        expect(s3('custom-s3', 'de-fra-1.linodeobjects.com', undefined, ' '))
            .not.toBe(s3('custom-s3', 'us-ord-1.linodeobjects.com', undefined, ' '));
    });

    // The cases of `a_key_never_names_the_access_key_of_an_s3_profile` in storage_dedup.rs.
    it('never names the access key of an S3 profile', () => {
        for (const [providerId, host] of [
            ['yandex-storage', 'storage.yandexcloud.net'],
            ['custom-s3', 'storage.yandexcloud.net'],
            ['custom-s3', 'de-fra-1.linodeobjects.com'],
            ['dosya-s3', 'api.dosya.dev'],
            [undefined, 's3.example.com'],
        ] as const) {
            const key = getStorageDedupKey(make({ id: 'a', protocol: 's3', providerId, host, username: 'keyexample01' }));
            expect(key, `${providerId} ${host}`).toMatch(/^s3/);
            expect(key, `${providerId} ${host}`).not.toContain('keyexample01');
        }
    });

    it('counts an Akamai account once when a Custom S3 profile and an rclone import name it', () => {
        const quota = { protocol: 's3' as const, username: 'KEYEXAMPLE0001', used: 1_000_000_000, total: 5_000_000_000 };
        const summary = aggregateByDedupKey([
            make({ ...quota, id: 'custom', providerId: 'custom-s3', options: { endpoint: 'https://de-fra-1.linodeobjects.com' } }),
            make({ ...quota, id: 'import', providerId: 'linode-object-storage', host: 'de-fra-1.linodeobjects.com' }),
        ]);
        expect(summary.uniqueCount).toBe(1);
        expect(summary.totalTotal).toBe(5_000_000_000);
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

    // A host can come from an imported file: a long run of dots before another
    // character took a time that grew with its square.
    it('reads a host with many dots at once, and drops only the dots it ends in', () => {
        const hostile = `${'.'.repeat(200_000)}x`;
        const started = performance.now();
        expect(s3ProviderForHost(hostile)).toBeUndefined();
        expect(s3ProviderForEndpoint(hostile)).toBeUndefined();
        expect(hostedNextcloudPresetForHost(hostile)).toBeUndefined();
        expect(performance.now() - started).toBeLessThan(1000);

        expect(s3ProviderForHost('us-central-1.telnyxcloudstorage.com..')).toBe('telnyx');
        expect(s3ProviderForHost('..us-central-1.telnyxcloudstorage.com')).toBe('telnyx');
        expect(s3ProviderForHost('us-central-1.telnyxcloudstorage.com.x')).toBeUndefined();
        expect(s3ProviderForHost('...')).toBeUndefined();
        expect(hostedNextcloudPresetForHost('https://murena.io../')).toBe('murena');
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

// The footer read the cached total alone, while the row above it read the
// manual one: a Swift server given an invented 40 GB counted them for ever.
describe('the footer total', () => {
    const GB = 1024 ** 3;
    const swift = (extra: Partial<ServerProfile>): ServerProfile => ({
        ...make({ id: 's', protocol: 'swift', host: 'https://keystone.example.com', used: GB, total: 40 * GB }), ...extra,
    });
    const sum = (server: ServerProfile) => {
        const { totalUsed, totalTotal, dedupedQuotaCount } = aggregateByDedupKey([server]);
        return [totalUsed, totalTotal, dedupedQuotaCount];
    };
    it('counts the manual total in place of the cached one', () => {
        expect(sum(swift({ options: { manualTotalBytes: 100 * GB } }))).toEqual([GB, 100 * GB, 1]);
    });
    it('counts the manual total of a profile without a saved figure, as its row does', () => {
        const options = { manualTotalBytes: 100 * GB };
        for (const extra of [{}, { lastQuotaStatus: { state: 'unsupported' as const, checked_at: 'now' } }]) {
            const server = swift({ lastQuota: undefined, options, ...extra });
            expect(sum(server)).toEqual([0, 100 * GB, 1]);
            expect(aggregateByDedupKey([server]).byProtocolClass).toMatchObject([{ used: 0, total: 100 * GB, quotaCount: 1 }]);
        }
        expect(sum(swift({ lastQuota: undefined }))).toEqual([0, 0, 0]);
    });
    it('drops a figure the server took back', () => {
        expect(sum(swift({ lastQuotaStatus: { state: 'unsupported', checked_at: 'now' } }))).toEqual([0, 0, 0]);
    });
    it('leaves out used space without a limit', () => {
        expect(sum(swift({ lastQuota: { used: GB, total: 0, fetched_at: 'now' } }))).toEqual([0, 0, 0]);
    });
    it('joins the used space one profile knows with the total another one has', () => {
        const sftp = (id: string, extra: Partial<ServerProfile>): ServerProfile => ({
            ...make({ id, protocol: 'sftp', host: 'nas.example.com', username: 'ada' }), ...extra,
        });
        const scanned = sftp('a', { lastQuota: { used: 700, total: 0, fetched_at: 'now', usedSource: 'scan' } });
        const capped = sftp('b', { options: { manualTotalBytes: 1000 } });
        for (const servers of [[scanned, capped], [capped, scanned]]) {
            const summary = aggregateByDedupKey(servers);
            expect(summary).toMatchObject({ uniqueCount: 1, totalUsed: 700, totalTotal: 1000, dedupedQuotaCount: 1 });
            expect(summary.byProtocolClass).toMatchObject([{ used: 700, total: 1000, quotaCount: 1 }]);
        }
    });
});

// The same cases as `native_dosya_profiles_key_by_their_workspace` in Rust: two
// keys of one workspace are one drive, wherever the profile keeps the
// workspace, and a profile that names none joins no other.
describe('native Dosya keys', () => {
    it.each<[Record<string, string> | undefined, string]>([
        [{ workspace_id: 'WS_1', bucket: 'ws_old' }, 'api:dosya:ws_1'],
        [{ workspace: ' ws_1 ' }, 'api:dosya:ws_1'],
        [{ bucket: 'ws_1' }, 'api:dosya:ws_1'],
        [{ bucket: '\u0085ws_1\u0085' }, 'api:dosya:ws_1'],
        [{ workspace_id: '\u0085WS_1\u0085' }, 'api:dosya:ws_1'],
        [{ bucket: '\u0085' }, 'id:p1'],
        [{ bucket: 'ws_2' }, 'api:dosya:ws_2'],
        [{ bucket: '  ' }, 'id:p1'],
        [undefined, 'id:p1'],
    ])('%j keys as %s', (options, key) => {
        expect(getStorageDedupKey(make({ id: 'p1', protocol: 'dosya', providerId: 'dosya',
            host: 'api.dosya.dev', port: 443, username: 'api-key', options }))).toBe(key);
    });

    it('aggregates plain, space-padded and U+0085-padded workspaces as one drive', () => {
        const plain = make({
            id: 'p1', protocol: 'dosya', providerId: 'dosya', host: 'api.dosya.dev', port: 443,
            username: 'api-key', options: { bucket: 'ws_1' }, used: 100, total: 500,
        });
        const spacePadded = make({
            id: 'p2', protocol: 'dosya', providerId: 'dosya', host: 'api.dosya.dev', port: 443,
            username: 'api-key', options: { bucket: ' ws_1 ' }, used: 100, total: 500,
        });
        const nelPadded = make({
            id: 'p3', protocol: 'dosya', providerId: 'dosya', host: 'api.dosya.dev', port: 443,
            username: 'api-key', options: { bucket: '\u0085ws_1\u0085' }, used: 100, total: 500,
        });
        const agg = aggregateByDedupKey([plain, spacePadded, nelPadded]);
        expect(agg.profiles).toBe(3);
        expect(agg.uniqueCount).toBe(1);
        expect(agg.totalUsed).toBe(100);
        expect(agg.totalTotal).toBe(500);
    });
});
