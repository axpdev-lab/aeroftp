// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import APP from '../App.tsx?raw';
import PROVIDER_COMMANDS from '../../src-tauri/src/provider_commands.rs?raw';
import PROBE_ALIVE_SRC from './probeAliveArgs.ts?raw';
import { probeAliveArgs, reusesOpenTab, sameLogin, sameQuickConnectTarget } from './probeAliveArgs';
import type { ConnectionParams } from '../types';

describe('probeAliveArgs', () => {
    it('names the saved profile and the endpoint, not only the user', () => {
        expect(probeAliveArgs({ server: '127.0.0.1', port: 2162, username: 'row163', password: '', protocol: 'ftp', savedServerId: 'srv_b' }, 'ftp'))
            .toEqual({ protocol: 'ftp', username: 'row163', profileId: 'srv_b', host: '127.0.0.1', port: 2162, bucket: null, endpoint: null, region: null, basePath: null });
    });

    it('sends nulls for what a Quick Connect tab does not have', () => {
        expect(probeAliveArgs({ server: 'ftp.example.com', username: '', password: '' }))
            .toEqual({ protocol: null, username: null, profileId: null, host: 'ftp.example.com', port: null, bucket: null, endpoint: null, region: null, basePath: null });
        expect(probeAliveArgs(undefined, 'mega')).toEqual({ protocol: 'mega', username: null, profileId: null, host: null, port: null, bucket: null, endpoint: null, region: null, basePath: null });
    });

    it('forwards WebDAV basePath distinctly for profile-less tabs on the same host', () => {
        const alice = probeAliveArgs({
            server: 'lifetimecloud.me',
            port: 443,
            username: 'alice',
            password: '',
            protocol: 'webdav',
            options: { basePath: '/dav/alice/' },
        }, 'webdav');
        const bob = probeAliveArgs({
            server: 'lifetimecloud.me',
            port: 443,
            username: 'alice',
            password: '',
            protocol: 'webdav',
            options: { basePath: '/dav/bob/' },
        }, 'webdav');
        const root = probeAliveArgs({
            server: 'lifetimecloud.me',
            port: 443,
            username: 'alice',
            password: '',
            protocol: 'webdav',
        }, 'webdav');
        expect(alice.basePath).toBe('/dav/alice/');
        expect(bob.basePath).toBe('/dav/bob/');
        expect(root.basePath).toBeNull();
        expect(alice).not.toEqual(bob);
        expect(alice).not.toEqual(root);
    });
});

describe('the liveness probes of App.tsx', () => {
    it('both send the identity of the tab they would reuse', () => {
        // A tab switch probes its target; a connect probes the open tab of the
        // same account it would reactivate instead of reconnecting.
        expect(APP.split("'provider_probe_alive'").length - 1).toBe(2);
        expect(APP).toContain("invoke<boolean>('provider_probe_alive', probeAliveArgs(targetSession.connectionParams, protocol))");
        expect(APP).toContain("invoke<boolean>('provider_probe_alive', probeAliveArgs(reusable.connectionParams, protocol))");
    });

    it('lets a Quick Connect tab be reused only on the same target', () => {
        const at = APP.indexOf('const reusable = sessions.find(s => {');
        const match = APP.slice(at, APP.indexOf('});', at));
        expect(at).toBeGreaterThan(-1);
        expect(match).toContain('return !!p && reusesOpenTab(p, effectiveParams, protocol);');
        expect(match).not.toContain('savedServerId');
    });
});

describe('reusesOpenTab', () => {
    it.each([undefined, 'srv_dav'])('keeps WebDAV tabs in their authentication mode (profile %s)', savedServerId => {
        const tab = (anonymous: boolean | string): ConnectionParams => ({
            protocol: 'webdav', server: 'dav.example.test/dav', username: 'alice', password: '',
            savedServerId, options: { anonymous } as ConnectionParams['options'],
        });
        for (const [live, wanted] of [[true, 'false'], [false, 'true']] as const) {
            expect(reusesOpenTab(tab(live), tab(wanted), 'webdav')).toBe(false);
            expect(reusesOpenTab(tab(live), tab(String(live)), 'webdav')).toBe(true);
            expect(probeAliveArgs(tab(wanted))).toMatchObject({ anonymous: !live });
        }
    });

    const team = (basePath: string, savedServerId?: string): ConnectionParams => ({
        server: 'dav.example.test',
        port: 443,
        username: 'alice',
        password: '',
        protocol: 'webdav',
        savedServerId,
        options: { basePath },
    });

    it('does not reuse a saved profile tab for a request of another WebDAV collection', () => {
        // One saved profile on /team-a; a Quick Connect for /team-b that the
        // profile lookup matched on host and user carries the same id.
        const open = team('/team-a', 'srv_dav');
        expect(reusesOpenTab(open, team('/team-b', 'srv_dav'), 'webdav')).toBe(false);
        expect(reusesOpenTab(open, team('/team-a', 'srv_dav'), 'webdav')).toBe(true);
    });

    it('fills the user name into the URL as the backend does before comparing two collections', () => {
        // `/dav/{username}` for `x?y` opens /dav/x%3Fy/; a written `/dav/x?y`
        // opens the path /dav/x with the query y (review R9 on #1712).
        for (const username of ['x?y', 'x#y']) {
            const open = { ...team('/dav/{username}', 'srv_dav'), username };
            expect(reusesOpenTab(open, { ...open, options: { basePath: `/dav/${username}` } }, 'webdav')).toBe(false);
            expect(reusesOpenTab({ ...open, savedServerId: undefined }, { ...open, savedServerId: undefined, options: { basePath: `/dav/${username}` } }, 'webdav')).toBe(false);
            expect(reusesOpenTab(open, { ...open }, 'webdav')).toBe(true);
            expect(reusesOpenTab(open, { ...open, options: { basePath: `/dav/${encodeURIComponent(username)}` } }, 'webdav')).toBe(true);
        }
    });

    // Review R10 on #1712 (item 1): a profile edited from alice to bob keeps
    // its id; a connect as bob must not reactivate alice's live tab, whose
    // probe would answer for alice. The login counts as sent, case included,
    // on the protocols whose server checks it that way.
    it.each([
        ['sftp', 'box.example.test', 'alice', 'bob'],
        ['sftp', 'box.example.test', 'Alice', 'alice'],
        ['ftp', 'ftp.example.test', 'alice', 'bob'],
        ['scp', 'box.example.test', 'Alice', 'alice'],
        ['webdav', 'https://dav.example.test', 'Alice', 'alice'],
        ['s3', 'https://s3.example.test', 'AKIAFIXTUREONE', 'AKIAFIXTURETWO'],
        ['s3', 'https://s3.example.test', 'AKIAFIXTURE', 'akiafixture'],
    ] as const)('does not reuse a %s tab of the same profile for another login (%s: %s, %s)', (protocol, server, live, asked) => {
        const tab: ConnectionParams = { protocol, server, port: 22, username: live, password: '', savedServerId: 'P', options: { bucket: 'b' } };
        expect(reusesOpenTab(tab, { ...tab, username: asked }, protocol)).toBe(false);
        expect(sameLogin(tab, { ...tab, username: asked }, protocol)).toBe(false);
        // Positive control: the same login, the default port written or
        // implied, the host spelled in another case.
        expect(reusesOpenTab(tab, { ...tab }, protocol)).toBe(true);
        if (protocol === 'sftp') {
            expect(reusesOpenTab({ ...tab, port: undefined }, { ...tab, server: 'BOX.example.test' }, protocol)).toBe(true);
        }
    });

    it('keeps the display-name providers and an absent login as before', () => {
        // An OAuth profile carries no login; a renamed display name is the same account.
        const drive: ConnectionParams = { protocol: 'googledrive', server: 'My Drive', username: '', password: '', savedServerId: 'G' };
        expect(reusesOpenTab(drive, { ...drive, username: 'someone@example.com' }, 'googledrive')).toBe(true);
        // A provider that is not a credential protocol compares a login only
        // when both sides name one.
        const mega: ConnectionParams = { protocol: 'mega', server: 'mega.nz', username: 'me@example.com', password: '', savedServerId: 'M' };
        expect(reusesOpenTab(mega, { ...mega, username: '' }, 'mega')).toBe(true);
        expect(reusesOpenTab(mega, { ...mega, username: 'you@example.com' }, 'mega')).toBe(false);
        // No login on both sides of a credential protocol is one login.
        const anon: ConnectionParams = { protocol: 'ftp', server: 'ftp.example.test', username: '', password: '', savedServerId: 'F' };
        expect(reusesOpenTab(anon, { ...anon, username: undefined as unknown as string }, 'ftp')).toBe(true);
        expect(reusesOpenTab(anon, { ...anon, username: 'bob' }, 'ftp')).toBe(false);
    });

    it('keeps the earlier rules for saved profiles and Quick Connect tabs', () => {
        const ftp: ConnectionParams = { server: 'ftp.example.test', username: 'u', password: '', protocol: 'ftp', savedServerId: 'srv_1' };
        // One profile edited to another server since its tab opened: the
        // request is for the new server, so the old tab is not reused (it
        // was before review on #1712); the same server spelled another way is.
        expect(reusesOpenTab(ftp, { ...ftp, server: 'renamed.example.test' }, 'ftp')).toBe(false);
        expect(reusesOpenTab(ftp, { ...ftp, server: 'FTP.example.test' }, 'ftp')).toBe(true);
        expect(reusesOpenTab(ftp, { ...ftp, savedServerId: 'srv_2' }, 'ftp')).toBe(false);
        expect(reusesOpenTab(ftp, ftp, 'sftp')).toBe(false);
        const quick = { ...ftp, savedServerId: undefined };
        expect(reusesOpenTab(quick, quick, 'ftp')).toBe(true);
        expect(reusesOpenTab(quick, { ...quick, port: 2121 }, 'ftp')).toBe(false);
        expect(reusesOpenTab(team('/team-a'), team('/team-b'), 'webdav')).toBe(false);
    });
});

describe('sameQuickConnectTarget', () => {
    const tab = { server: 'ftp.example.com', username: 'u', password: '' };

    it('compares the effective port, so an unset port is the default', () => {
        expect(sameQuickConnectTarget(tab, { ...tab, port: 21 }, 'ftp')).toBe(true);
        expect(sameQuickConnectTarget(tab, { ...tab, port: 2121 }, 'ftp')).toBe(false);
        expect(sameQuickConnectTarget({ ...tab, port: 2121 }, { ...tab, port: 2121 }, 'ftp')).toBe(true);
    });

    it('tells two buckets, users or servers apart', () => {
        const s3 = { ...tab, server: 's3.example.com', options: { bucket: 'photos' } };
        expect(sameQuickConnectTarget(s3, { ...s3, options: { bucket: 'backups' } }, 's3')).toBe(false);
        expect(sameQuickConnectTarget(s3, { ...s3 }, 's3')).toBe(true);
        expect(sameQuickConnectTarget(s3, { ...s3, options: { bucket: 'photos', endpoint: 'https://minio.example:9000' } }, 's3')).toBe(false);
        expect(sameQuickConnectTarget(s3, { ...s3, options: { bucket: 'photos', region: 'us-east-1' } }, 's3')).toBe(false);
        expect(sameQuickConnectTarget(tab, { ...tab, username: 'v' }, 'ftp')).toBe(false);
        expect(sameQuickConnectTarget(tab, { ...tab, server: 'other.example.com' }, 'ftp')).toBe(false);
    });

    it('tells two WebDAV base paths on one server and user apart', () => {
        const dav = { ...tab, server: 'dav.example.com', options: { basePath: '/dav/alice' } };
        expect(sameQuickConnectTarget(dav, { ...dav, options: { basePath: '/dav/bob' } }, 'webdav')).toBe(false);
        expect(sameQuickConnectTarget(dav, { ...dav, options: {} }, 'webdav')).toBe(false);
        expect(sameQuickConnectTarget(dav, { ...dav, options: { basePath: '/dav/alice' } }, 'webdav')).toBe(true);
        // Another protocol never reads the WebDAV base path.
        expect(sameQuickConnectTarget(dav, { ...dav, options: { basePath: '/other' } }, 'ftp')).toBe(true);
    });

    // Review R10 on #1712 (item 2A): the fields alone do not name the
    // transport. A schemeless host on 8443 is http for one tab and https for
    // the other: the request must not go on over the other's session.
    it.each([undefined, 'srv_dav'])('tells two WebDAV schemes on one host and port apart (one id: %s)', savedServerId => {
        const dav = (scheme: 'auto' | 'http' | 'https' | undefined, server = 'dav.example.test', id?: string): ConnectionParams => ({
            protocol: 'webdav', server, port: 8443, username: 'alice', password: '', savedServerId: id,
            options: { basePath: '/team', ...(scheme && { webdavScheme: scheme }) },
        });
        expect(sameQuickConnectTarget(dav('http'), dav('https'), 'webdav')).toBe(false);
        expect(reusesOpenTab(dav('http', undefined, savedServerId), dav('https'), 'webdav')).toBe(false);
        expect(reusesOpenTab(dav('http'), dav('https', undefined, savedServerId), 'webdav')).toBe(false);
        // A private host resolves auto to http: auto and https are two transports there.
        expect(reusesOpenTab(dav('auto', '192.168.1.5', savedServerId), dav('https', '192.168.1.5'), 'webdav')).toBe(false);
        // Positive control: auto on a public host is https, and the same scheme is one target.
        expect(reusesOpenTab(dav('auto', undefined, savedServerId), dav('https'), 'webdav')).toBe(true);
        expect(reusesOpenTab(dav('http', undefined, savedServerId), dav('http'), 'webdav')).toBe(true);
    });

    it('tells two S3 presets apart that leave the endpoint and region implicit', () => {
        // The same fields under two presets reach two services.
        const s3 = (providerId: string): ConnectionParams => ({ protocol: 's3', providerId, server: '', username: 'AKIAFIXTURE', password: '', options: { bucket: 'b' } });
        expect(sameQuickConnectTarget(s3('ibm-cos'), s3('digitalocean-spaces'), 's3')).toBe(false);
        expect(reusesOpenTab(s3('ibm-cos'), { ...s3('digitalocean-spaces'), savedServerId: 'S' }, 's3')).toBe(false);
        expect(sameQuickConnectTarget(s3('ibm-cos'), s3('ibm-cos'), 's3')).toBe(true);
    });

    // Item 2B and 2C: the probe carries what the connect resolved.
    it('sends the WebDAV scheme override and the S3 endpoint and region the connect resolves', () => {
        const dav = probeAliveArgs({ protocol: 'webdav', server: 'dav.example.test', port: 8443, username: 'alice', password: '', options: { webdavScheme: 'http' } }, 'webdav');
        expect(dav).toMatchObject({ tlsMode: 'http' });
        expect(probeAliveArgs({ protocol: 'webdav', server: 'dav.example.test', username: 'alice', password: '' }, 'webdav')).toMatchObject({ tlsMode: null });
        const ibm = probeAliveArgs({ protocol: 's3', providerId: 'ibm-cos', server: '', username: 'AKIAFIXTURE', password: '', options: { bucket: 'b' } }, 's3');
        expect([ibm.endpoint, ibm.region]).toEqual(['https://s3.eu-de.cloud-object-storage.appdomain.cloud', 'eu-de']);
        // A generic S3 tab with no region signs with us-east-1, as its connect does.
        expect(probeAliveArgs({ protocol: 's3', server: '', username: 'k', password: '', options: { bucket: 'b' } }, 's3').region).toBe('us-east-1');
    });

    // Review R10 on #1712 (item 5): a URL whose {username} the backend
    // refuses opens nothing, so two copies of it are no target, with or
    // without ids; a connection with no server yet still compares.
    it('refuses a WebDAV user name the URL cannot take on either side, with and without ids', () => {
        const dotted: ConnectionParams = { protocol: 'webdav', server: 'https://dav.example.test', port: 443, username: '..', password: '', options: { basePath: '/dav/{username}' } };
        const noServer = { ...dotted, server: undefined as unknown as string };
        expect(sameQuickConnectTarget(dotted, { ...dotted }, 'webdav')).toBe(false);
        expect(reusesOpenTab(dotted, { ...dotted }, 'webdav')).toBe(false);
        expect(reusesOpenTab({ ...dotted, savedServerId: 'P' }, { ...dotted }, 'webdav')).toBe(false);
        expect(reusesOpenTab(dotted, { ...dotted, savedServerId: 'P' }, 'webdav')).toBe(false);
        expect(reusesOpenTab({ ...dotted, savedServerId: 'P' }, { ...dotted, savedServerId: 'P' }, 'webdav')).toBe(false);
        for (const [left, right] of [[noServer, dotted], [dotted, noServer]]) {
            expect(sameQuickConnectTarget(left, right, 'webdav')).toBe(false);
            expect(reusesOpenTab({ ...left, savedServerId: 'P' }, { ...right, savedServerId: 'P' }, 'webdav')).toBe(false);
        }
        // Positive controls: a name the URL takes, and two connections with no server.
        const named = { ...dotted, username: 'alice' };
        expect(sameQuickConnectTarget(named, { ...named }, 'webdav')).toBe(true);
        expect(reusesOpenTab({ ...named, savedServerId: 'P' }, { ...named, savedServerId: 'P' }, 'webdav')).toBe(true);
        expect(sameQuickConnectTarget(noServer, { ...noServer }, 'webdav')).toBe(true);
    });

    // Review R11 on #1712 (R11G5): the tolerant fixture admits a side with
    // no server at all. Against an empty server field whose /dav/{username}
    // '..' cannot fill, both raw fields read '' and both keys read null, but
    // only the empty field is refused: each one-sided guard must hold on
    // its own, in both directions, with and without ids.
    it('refuses the unfillable side when the other names no server at all, in both directions', () => {
        const empty: ConnectionParams = { protocol: 'webdav', server: '', port: 443, username: '..', password: '', options: { basePath: '/dav/{username}' } };
        const absent = { ...empty, server: undefined as unknown as string };
        for (const [left, right] of [[absent, empty], [empty, absent]]) {
            expect(sameQuickConnectTarget(left, right, 'webdav')).toBe(false);
            expect(reusesOpenTab(left, right, 'webdav')).toBe(false);
            expect(reusesOpenTab({ ...left, savedServerId: 'P' }, { ...right, savedServerId: 'P' }, 'webdav')).toBe(false);
        }
        // Positive control: two connections with no server compare, with
        // and without ids.
        expect(sameQuickConnectTarget(absent, { ...absent }, 'webdav')).toBe(true);
        expect(reusesOpenTab({ ...absent, savedServerId: 'P' }, { ...absent, savedServerId: 'P' }, 'webdav')).toBe(true);
    });

    // CR13 thread 4905319350: the preset decides the port a written or unset
    // 0 opens (Filen Desktop 1900), so a WebDAV tab sends its preset id and
    // the backend rebuilds the target with it; a tab with no preset sends
    // null, and only WebDAV carries the field.
    it('sends the WebDAV preset id the backend rebuilds a zero port with', () => {
        const filen = (providerId?: string): ConnectionParams => ({
            protocol: 'webdav', providerId, server: 'local.webdav.filen.io:0/dav', port: 8443, username: 'u', password: '',
        });
        expect(probeAliveArgs(filen('filen-desktop-webdav'), 'webdav').providerId).toBe('filen-desktop-webdav');
        expect(probeAliveArgs(filen(), 'webdav').providerId).toBeNull();
        expect(probeAliveArgs(filen(''), 'webdav').providerId).toBeNull();
        expect('providerId' in probeAliveArgs({ protocol: 'sftp', providerId: 'x', server: 'h', username: 'u', password: '' }, 'sftp')).toBe(false);
    });

    it('sends the S3 bucket, endpoint and region to the probe', () => {
        const args = probeAliveArgs({ server: '', username: 'k', password: '', options: { bucket: 'photos', endpoint: 'https://minio.example:9000', region: 'eu-west-1' } }, 's3');
        expect([args.bucket, args.endpoint, args.region]).toEqual(['photos', 'https://minio.example:9000', 'eu-west-1']);
    });

    it('pins basePath forwarding across probeAliveArgs and backend provider_probe_alive', () => {
        expect(PROBE_ALIVE_SRC).toMatch(/basePath:\s*webdavConnectBasePath\(/);
        const cmdStart = PROVIDER_COMMANDS.indexOf('pub async fn provider_probe_alive(');
        const cmdEnd = PROVIDER_COMMANDS.indexOf(') -> Result<bool, String>', cmdStart);
        expect(cmdStart).toBeGreaterThan(-1);
        expect(cmdEnd).toBeGreaterThan(cmdStart);
        expect(PROVIDER_COMMANDS.slice(cmdStart, cmdEnd)).toMatch(/\bbase_path:\s*Option<String>/);
        // The tab's base path reaches the target the connect itself builds.
        expect(PROVIDER_COMMANDS).toContain('fn webdav_connect_target(');
        expect(PROVIDER_COMMANDS).toMatch(/webdav_connect_target\(\s*exp_host[^;]*expected\.base_path,/);
    });
});
