// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { transformWithOxc } from 'vite';
import { describe, expect, it, vi } from 'vitest';
import type { ConnectionParams, OpenRequest, ServerProfile } from '../types';
import { launchConnectFolder, launchEntryStep, launchEntryToOpen, launchFolderMatchesProfile, launchLandingOf, listLaunchFolder, sameLaunchFolder, launchFolderToOpen, launchPathShown, launchProfileEndpoint, launchS3Location, launchS3RegionConflict, launchStartFolder, s3HostSpelledRegion, matchSignInProfile, openSessionMatchesLaunch, redactServerForLog, savedProfileMatchesLaunch, splitInlineHostPort } from './launchUrlProfile';
import { connectStartFolder, USERNAME_TEMPLATE_UNRESOLVED } from './usernameTemplate';

const profile = (id: string, name: string, protocol: string, username = ''): ServerProfile =>
  ({ id, name, protocol, username, host: '', port: 443 }) as ServerProfile;

const saved = [
  profile('a', 'Work', 'dropbox', 'me@work.example'),
  profile('b', 'Home', 'dropbox', 'me@home.example'),
  profile('c', 'Only Drive', 'googledrive'),
  profile('d', 'Work', 'sftp', 'work'),
];

describe('splitInlineHostPort', () => {
  it('splits a bare host and port and leaves everything else whole', () => {
    expect(splitInlineHostPort('example.com:2222')).toEqual({ host: 'example.com', port: 2222 });
    expect(splitInlineHostPort('example.com')).toBeNull();
    expect(splitInlineHostPort('example.com:65536')).toBeNull();
    expect(splitInlineHostPort('example.com:0')).toBeNull();
    expect(splitInlineHostPort('example.com:022')).toBeNull();
    expect(splitInlineHostPort('example.com:abc')).toBeNull();
    expect(splitInlineHostPort('2001:db8::1234')).toBeNull();
    expect(splitInlineHostPort('https://host:8443/dav:1234')).toBeNull();
    expect(splitInlineHostPort('[2001:db8::1]:2222')).toEqual({ host: '[2001:db8::1]', port: 2222 });
  });
});

describe('redactServerForLog', () => {
  it('drops userinfo, query and fragment, and leaves a bare host', () => {
    const tokenUrl = redactServerForLog('https://host/dav?token=secret');
    expect(tokenUrl).toBe('https://host/dav');
    expect(tokenUrl).not.toContain('secret');
    expect(redactServerForLog('https://alice:pw@host:8443/dav?k=v#frag')).toBe('https://host:8443/dav');
    expect(redactServerForLog('example.com')).toBe('example.com');
  });
});

describe('matchSignInProfile', () => {
  it('opens the profile the link names, by name or account, any case', () => {
    expect(matchSignInProfile(saved, 'dropbox', 'work')).toEqual({ kind: 'found', profile: saved[0] });
    expect(matchSignInProfile(saved, 'dropbox', 'ME@HOME.EXAMPLE')).toEqual({ kind: 'found', profile: saved[1] });
  });

  it('opens the only saved profile of the provider when the link names none', () => {
    expect(matchSignInProfile(saved, 'googledrive', '')).toEqual({ kind: 'found', profile: saved[2] });
  });

  it('never guesses between several accounts, and never crosses providers', () => {
    expect(matchSignInProfile(saved, 'dropbox', undefined)).toEqual({ kind: 'ambiguous' });
    expect(matchSignInProfile(saved, 'onedrive', 'Work')).toEqual({ kind: 'missing' });
    expect(matchSignInProfile(saved, 'onedrive', '')).toEqual({ kind: 'missing' });
    expect(matchSignInProfile(saved, 'googledrive', 'Work')).toEqual({ kind: 'missing' });
  });

  it('never guesses between two profiles the link names alike', () => {
    const twins = [
      profile('w1', 'Work', 'dropbox', 'one@example.com'),
      profile('w2', 'work', 'dropbox', 'two@example.com'),
      profile('s1', 'Shared A', 'dropbox', 'team@example.com'),
      profile('s2', 'Shared B', 'dropbox', 'team@example.com'),
    ];
    expect(matchSignInProfile(twins, 'dropbox', 'work')).toEqual({ kind: 'ambiguous' });
    expect(matchSignInProfile(twins, 'dropbox', 'team@example.com')).toEqual({ kind: 'ambiguous' });
    // A single name match wins over the account step; a single account match opens.
    expect(matchSignInProfile(twins, 'dropbox', 'shared a')).toEqual({ kind: 'found', profile: twins[2] });
    expect(matchSignInProfile(twins, 'dropbox', 'one@example.com')).toEqual({ kind: 'found', profile: twins[0] });
  });
});

describe('a launch URL and the sessions and profiles it can reuse', () => {
  const req = (over: Partial<OpenRequest>): OpenRequest =>
    ({ kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true, protocol: 's3', server: 'S3.Example.com', username: 'AK', options: { bucket: 'b1' }, ...over } as OpenRequest);
  const session = (over: Partial<ConnectionParams>): ConnectionParams =>
    ({ protocol: 's3', server: 's3.example.com', port: 443, username: 'AK', password: 'x', options: { bucket: 'b1' }, ...over } as ConnectionParams);

  it('switches to the open session of the same endpoint, user and bucket', () => {
    // The second launch of the live run reused the tab: host in any case, the
    // manifest port standing in for an absent one.
    expect(openSessionMatchesLaunch(session({}), req({}))).toBe(true);
    expect(openSessionMatchesLaunch(session({ port: undefined }), req({ port: 443 }))).toBe(true);
  });

  it('opens another tab for another bucket, user, port or protocol', () => {
    expect(openSessionMatchesLaunch(session({}), req({ options: { bucket: 'b2' } }))).toBe(false);
    expect(openSessionMatchesLaunch(session({}), req({ options: {} }))).toBe(false);
    expect(openSessionMatchesLaunch(session({}), req({ username: 'OTHER' }))).toBe(false);
    expect(openSessionMatchesLaunch(session({}), req({ port: 9000 }))).toBe(false);
    expect(openSessionMatchesLaunch(session({ protocol: 'webdav' }), req({}))).toBe(false);
  });

  it('opens another tab for another S3 endpoint or repository branch', () => {
    const withEndpoint = session({ options: { bucket: 'b1', endpoint: 'https://Minio.Example.com/' } });
    expect(openSessionMatchesLaunch(withEndpoint, req({ options: { bucket: 'b1', endpoint: 'https://minio.example.com' } }))).toBe(true);
    expect(openSessionMatchesLaunch(withEndpoint, req({ options: { bucket: 'b1', endpoint: 'https://other.example.com' } }))).toBe(false);
    expect(openSessionMatchesLaunch(withEndpoint, req({}))).toBe(false);

    // The App stores a GitHub session's user name as `token` when the link names none.
    const repo = (over: Partial<ConnectionParams>) =>
      session({ protocol: 'github', server: 'owner/repo', port: undefined, username: 'token', options: {}, ...over });
    const link = (options: OpenRequest['options']) =>
      req({ protocol: 'github', server: 'owner/repo', username: '', options });
    expect(openSessionMatchesLaunch(repo({}), link({}))).toBe(true);
    expect(openSessionMatchesLaunch(repo({}), link({ githubBranch: 'dev' }))).toBe(false);
    expect(openSessionMatchesLaunch(repo({ options: { githubBranch: 'dev' } }), link({ githubBranch: 'dev' }))).toBe(true);
    // `token` is the default on both sides: a session or link that names no user is the same as one naming `token`.
    expect(openSessionMatchesLaunch(repo({ username: '' }), link({}))).toBe(true);
    expect(openSessionMatchesLaunch(repo({ username: '' }), req({ protocol: 'github', server: 'owner/repo', username: 'token', options: {} }))).toBe(true);
    expect(openSessionMatchesLaunch(repo({ username: 'bot' }), link({}))).toBe(false);

    // Once the saved profile supplies the effective branch, an omitted or empty
    // URL branch reuses that exact session, never one on another branch.
    const main = repo({ options: { githubBranch: 'main' } });
    expect(openSessionMatchesLaunch(main, link({ githubBranch: '' }), 'main')).toBe(true);
    expect(openSessionMatchesLaunch(main, link({}), 'main')).toBe(true);
    expect(openSessionMatchesLaunch(main, link({ githubBranch: '' }), 'dev')).toBe(false);
  });

  it('keeps the case of an S3 endpoint path, not of its scheme and host', () => {
    const tenant = session({ options: { bucket: 'b1', endpoint: 'HTTPS://Gateway.Example/TenantA' } });
    expect(openSessionMatchesLaunch(tenant, req({ options: { bucket: 'b1', endpoint: 'https://gateway.example/TenantA/' } }))).toBe(true);
    expect(openSessionMatchesLaunch(tenant, req({ options: { bucket: 'b1', endpoint: 'https://gateway.example/tenanta' } }))).toBe(false);
    const saved = { id: 's', name: 'S3', protocol: 's3', host: 's3.example.com', port: 443, username: 'AK', options: { bucket: 'b1', endpoint: 'https://gateway.example/TenantA' } } as ServerProfile;
    expect(savedProfileMatchesLaunch(saved, req({ options: { bucket: 'b1', endpoint: 'https://GATEWAY.example/TenantA' } }))).toBe(true);
    expect(savedProfileMatchesLaunch(saved, req({ options: { bucket: 'b1', endpoint: 'https://gateway.example/tenanta' } }))).toBe(false);
  });

  it('never reuses a session that runs another transport than the link asks for', () => {
    const dav = (scheme: string) => session({ protocol: 'webdav', server: 'nas.example', port: 8443, username: 'u', options: { webdavScheme: scheme } as ConnectionParams['options'] });
    const davLink = req({ protocol: 'webdav', server: 'nas.example', port: 8443, username: 'u', options: { webdavScheme: 'https' } as OpenRequest['options'] });
    expect(openSessionMatchesLaunch(dav('http'), davLink)).toBe(false);
    expect(openSessionMatchesLaunch(dav('https'), davLink)).toBe(true);
    const ftp = (tlsMode?: string) => session({ protocol: 'ftp', server: 'host', port: 21, username: 'u', options: tlsMode ? { tlsMode } as ConnectionParams['options'] : {} });
    const ftpes = req({ protocol: 'ftp', server: 'host', port: 21, username: 'u', options: { tlsMode: 'explicit' } as OpenRequest['options'] });
    expect(openSessionMatchesLaunch(ftp(), ftpes)).toBe(false);
    expect(openSessionMatchesLaunch(ftp('none'), ftpes)).toBe(false);
    expect(openSessionMatchesLaunch(ftp('explicit'), ftpes)).toBe(true);
  });

  it('knows the Dosya workspace of a link under any name a profile saves it', () => {
    const link = (bucket: string) => req({ protocol: 'dosya', server: 'api.dosya.dev', port: 443, username: 'api-key', options: { bucket } });
    for (const options of [{ bucket: 'ws_team' }, { workspace_id: 'ws_team' }, { workspace: 'ws_team' }]) {
      const saved = { id: 'd', name: 'D', protocol: 'dosya', host: 'api.dosya.dev', port: 443, username: 'api-key', options } as ServerProfile;
      const open = session({ protocol: 'dosya', server: 'api.dosya.dev', port: 443, username: 'api-key', options });
      const matches = (bucket: string) => [savedProfileMatchesLaunch(saved, link(bucket)), openSessionMatchesLaunch(open, link(bucket))];
      expect(matches('ws_team'), JSON.stringify(options)).toEqual([true, true]);
      expect(matches('ws_other'), JSON.stringify(options)).toEqual([false, false]);
    }
  });

  it('saves the workspace of a Dosya link with the profile and finds it again', async () => {
    // The request as the desktop reads it from the link: the Rust test of
    // `parse_remote_url` pins this line.
    const rust = readFileSync(resolve(__dirname, '../../src-tauri/src/open_request.rs'), 'utf8');
    const read = /const DOSYA_LINK_REQUEST: &str = r#"(.+)"#;/.exec(rust);
    const link = JSON.parse(read![1]) as OpenRequest;

    let profiles: ServerProfile[] = [];
    vi.doMock('@tauri-apps/api/core', () => ({
      invoke: async (_command: string, args: { profiles: ServerProfile[] }) => (profiles = args.profiles),
    }));
    vi.doMock('./serverProfileStore', () => ({
      readSavedServerProfilesForWrite: async () => ({ profiles, userId: 1, revision: 'r1' }),
    }));
    try {
      const { saveLaunchUrlProfile } = await import('./connectUrlSave');
      const team = await saveLaunchUrlProfile(link, 'Team', 'dos_key');
      expect(team).toMatchObject({ protocol: 'dosya', host: 'api.dosya.dev', port: 443, options: { bucket: 'ws_team' } });
      expect(savedProfileMatchesLaunch(team, link)).toBe(true);

      // The same link is the same profile. One of another workspace is not.
      const otherLink = { ...link, options: { ...link.options, bucket: 'ws_other' } };
      expect(savedProfileMatchesLaunch(team, otherLink)).toBe(false);
      const again = await saveLaunchUrlProfile(link, '', undefined);
      const other = await saveLaunchUrlProfile(otherLink, 'Other', 'dos_key');
      expect(again.id).toBe(team.id);
      expect(profiles.map((p) => [p.id, p.options?.bucket])).toEqual([[team.id, 'ws_team'], [other.id, 'ws_other']]);
    } finally {
      vi.doUnmock('@tauri-apps/api/core');
      vi.doUnmock('./serverProfileStore');
    }
  });

  it('treats an empty Dosya user in a link as api-key for profiles and open tabs', () => {
    const link = (over: Partial<OpenRequest> = {}) =>
      req({ protocol: 'dosya', server: 'api.dosya.dev', port: 443, username: '', options: { bucket: 'ws_team' }, ...over });
    const saved = { id: 'd', name: 'D', protocol: 'dosya', host: 'api.dosya.dev', port: 443, username: 'api-key', options: { workspace_id: 'ws_team' } } as ServerProfile;
    const open = (username: string) => session({ protocol: 'dosya', server: 'api.dosya.dev', port: 443, username, options: { bucket: 'ws_team' } });

    expect(savedProfileMatchesLaunch(saved, link())).toBe(true);
    expect(openSessionMatchesLaunch(open('api-key'), link())).toBe(true);
    expect(openSessionMatchesLaunch(open(''), link())).toBe(true);
    expect(savedProfileMatchesLaunch({ ...saved, username: '' }, link())).toBe(true);

    // A link that names another user is still another identity.
    expect(savedProfileMatchesLaunch(saved, link({ username: 'other' }))).toBe(false);
    expect(openSessionMatchesLaunch(open('other'), link())).toBe(false);
    // The workspace still decides on both sides.
    expect(savedProfileMatchesLaunch(saved, link({ options: { bucket: 'ws_other' } }))).toBe(false);
    expect(openSessionMatchesLaunch(open('api-key'), link({ options: { bucket: 'ws_other' } }))).toBe(false);
  });

  it('takes the secret only from a profile of the same endpoint and user', () => {
    const saved = { id: 's', name: 'S3', protocol: 's3', host: 's3.example.com', port: 443, username: 'AK', options: { bucket: 'b1' } } as ServerProfile;
    expect(savedProfileMatchesLaunch(saved, req({}))).toBe(true);
    expect(savedProfileMatchesLaunch(saved, req({ options: {} }))).toBe(true);
    expect(savedProfileMatchesLaunch(saved, req({ options: { bucket: 'b2' } }))).toBe(false);
    expect(savedProfileMatchesLaunch(saved, req({ username: 'OTHER' }))).toBe(false);
    expect(savedProfileMatchesLaunch({ ...saved, port: 0 }, req({ port: 443 }))).toBe(true);
    // An S3 endpoint the URL names must be the profile's; none takes the profile's.
    const minio = { ...saved, options: { bucket: 'b1', endpoint: 'https://minio.example.com' } } as ServerProfile;
    expect(savedProfileMatchesLaunch(minio, req({}))).toBe(true);
    expect(savedProfileMatchesLaunch(minio, req({ options: { bucket: 'b1', endpoint: 'https://MINIO.example.com/' } }))).toBe(true);
    expect(savedProfileMatchesLaunch(minio, req({ options: { bucket: 'b1', endpoint: 'https://other.example.com' } }))).toBe(false);
  });

  it('refuses to match a saved HTTPS WebDAV or TLS FTP profile when the launch link downgrades to cleartext', () => {
    const httpsDav = {
      id: 'dav-https',
      name: 'DAV HTTPS',
      protocol: 'webdav',
      host: 'dav.example.com',
      port: 443,
      username: 'alice',
      options: { webdavScheme: 'https' },
    } as ServerProfile;
    const autoDav443 = {
      ...httpsDav,
      id: 'dav-auto',
      options: { webdavScheme: 'auto' },
    } as ServerProfile;
    const implicitDav443 = {
      ...httpsDav,
      id: 'dav-default',
      options: undefined,
    } as ServerProfile;
    const httpLink = req({
      protocol: 'webdav',
      server: 'dav.example.com',
      port: 443,
      username: 'alice',
      options: { webdavScheme: 'http' },
    });
    const httpsLink = req({
      protocol: 'webdav',
      server: 'dav.example.com',
      port: 443,
      username: 'alice',
      options: { webdavScheme: 'https' },
    });
    const bareWebdavLink = req({
      protocol: 'webdav',
      server: 'dav.example.com',
      port: 443,
      username: 'alice',
      options: {},
    });

    expect(savedProfileMatchesLaunch(httpsDav, httpLink)).toBe(false);
    expect(savedProfileMatchesLaunch(autoDav443, httpLink)).toBe(false);
    expect(savedProfileMatchesLaunch(implicitDav443, httpLink)).toBe(false);
    expect(savedProfileMatchesLaunch(httpsDav, httpsLink)).toBe(true);
    expect(savedProfileMatchesLaunch(httpsDav, bareWebdavLink)).toBe(true);

    // An explicitly plain HTTP profile still matches an http:// link.
    const plainDav = {
      ...httpsDav,
      id: 'dav-http',
      port: 80,
      options: { webdavScheme: 'http' },
    } as ServerProfile;
    const http80Link = req({
      protocol: 'webdav',
      server: 'dav.example.com',
      port: 80,
      username: 'alice',
      options: { webdavScheme: 'http' },
    });
    expect(savedProfileMatchesLaunch(plainDav, http80Link)).toBe(true);

    // TLS FTP profile must not match a cleartext tlsMode=none link.
    const ftpesProfile = {
      id: 'ftp-tls',
      name: 'FTPES',
      protocol: 'ftp',
      host: 'ftp.example.com',
      port: 21,
      username: 'alice',
      options: { tlsMode: 'explicit' },
    } as ServerProfile;
    const plainFtpLink = req({
      protocol: 'ftp',
      server: 'ftp.example.com',
      port: 21,
      username: 'alice',
      options: { tlsMode: 'none' },
    });
    expect(savedProfileMatchesLaunch(ftpesProfile, plainFtpLink)).toBe(false);
    // A legacy profile with no stored mode uses explicit TLS, just like the
    // connection defaults. Only an explicitly plain profile may match.
    expect(savedProfileMatchesLaunch({ ...ftpesProfile, options: undefined }, plainFtpLink)).toBe(false);
    expect(savedProfileMatchesLaunch({ ...ftpesProfile, options: { tlsMode: '' } as unknown as ServerProfile['options'] }, plainFtpLink)).toBe(false);
    expect(savedProfileMatchesLaunch({ ...ftpesProfile, options: { tlsMode: 'none' } }, plainFtpLink)).toBe(true);
  });

  it('uses the backend automatic HTTP rule for local WebDAV hosts on nonstandard ports', () => {
    const local = {
      id: 'dav-local', name: 'Local DAV', protocol: 'webdav', host: 'localhost', port: 1900,
      username: 'alice', options: { webdavScheme: 'auto' },
    } as ServerProfile;
    const link = req({
      protocol: 'webdav', server: 'localhost', port: 1900, username: 'alice', options: { webdavScheme: 'http' },
    });

    expect(savedProfileMatchesLaunch(local, link)).toBe(true);
    expect(savedProfileMatchesLaunch({ ...local, options: undefined }, link)).toBe(true);
    expect(savedProfileMatchesLaunch({ ...local, options: { webdavScheme: 'https' } }, link)).toBe(false);
    expect(savedProfileMatchesLaunch({ ...local, port: 443 }, { ...link, port: 443 })).toBe(false);
  });

  it('normalizes the saved start folder for save matching without blocking launch deep links', () => {
    const saved = {
      id: 'dav-folder', name: 'DAV folder', protocol: 'webdav', host: 'dav.example.com', port: 443,
      username: 'alice', initialPath: '/home/{username}/', options: { webdavScheme: 'https' },
    } as ServerProfile;
    const same = req({ protocol: 'webdav', server: 'dav.example.com', port: 443, username: 'alice', initialPath: '/home/alice/', options: { webdavScheme: 'https' } });
    const other = req({ protocol: 'webdav', server: 'dav.example.com', port: 443, username: 'alice', initialPath: '/other', options: { webdavScheme: 'https' } });
    const absent = req({ protocol: 'webdav', server: 'dav.example.com', port: 443, username: 'alice', initialPath: undefined, options: { webdavScheme: 'https' } });

    expect(savedProfileMatchesLaunch(saved, same)).toBe(true);
    expect(savedProfileMatchesLaunch(saved, other)).toBe(true);
    expect(savedProfileMatchesLaunch(saved, absent)).toBe(true);
    expect(savedProfileMatchesLaunch({ ...saved, initialPath: '/Home/alice' }, same)).toBe(true);
    expect(savedProfileMatchesLaunch({ ...saved, initialPath: undefined }, other)).toBe(true);
    expect(savedProfileMatchesLaunch({ ...saved, initialPath: '/' }, { ...other, initialPath: '/reports' })).toBe(true);
    const literalTemplate = req({ protocol: 'webdav', server: 'dav.example.com', port: 443, username: 'alice', initialPath: '/home/{username}', options: { webdavScheme: 'https' } });
    expect(launchFolderMatchesProfile(saved, literalTemplate)).toBe(true);
  });
});

describe('an AWS S3 profile with an empty host field matches a launch URL by its region host (#1534)', () => {
  const awsProfile = (over: Partial<ServerProfile>): ServerProfile => ({
    id: 'aws', name: 'AWS', protocol: 's3', host: '', port: 443, username: 'AKID',
    providerId: 'amazon-s3',
    options: { bucket: 'b1', region: 'eu-west-1' },
    ...over,
  } as ServerProfile);
  const awsReq = (server: string, options?: OpenRequest['options'], over: Partial<OpenRequest> = {}): OpenRequest => ({
    kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true,
    protocol: 's3', server, username: 'AKID', options, ...over,
  } as OpenRequest);

  it('matches the regional host its region names, with or without ?region=', () => {
    const profile = awsProfile({});
    expect(savedProfileMatchesLaunch(profile, awsReq('s3.eu-west-1.amazonaws.com', { bucket: 'b1', region: 'eu-west-1' }))).toBe(true);
    expect(savedProfileMatchesLaunch(profile, awsReq('s3.eu-west-1.amazonaws.com', { bucket: 'b1' }))).toBe(true);
    expect(savedProfileMatchesLaunch(profile, awsReq('S3.EU-WEST-1.AMAZONAWS.COM', { bucket: 'b1' }))).toBe(true);
    expect(savedProfileMatchesLaunch(profile, awsReq('s3.amazonaws.com', { bucket: 'b1', region: 'eu-west-1' }))).toBe(true);
  });

  it('matches a us-east-1 profile on the global host and on the us-east-1 spelling alike', () => {
    const profile = awsProfile({ options: { bucket: 'b1', region: 'us-east-1' } });
    expect(savedProfileMatchesLaunch(profile, awsReq('s3.amazonaws.com', { bucket: 'b1' }))).toBe(true);
    expect(savedProfileMatchesLaunch(profile, awsReq('s3.us-east-1.amazonaws.com', { bucket: 'b1' }))).toBe(true);
    expect(savedProfileMatchesLaunch(profile, awsReq('s3.amazonaws.com', { bucket: 'b1', region: 'us-east-1' }))).toBe(true);
  });

  it('never matches another region, bucket, access key, port, protocol or endpoint', () => {
    const profile = awsProfile({});
    expect(savedProfileMatchesLaunch(profile, awsReq('s3.eu-central-1.amazonaws.com', { bucket: 'b1', region: 'eu-central-1' }))).toBe(false);
    expect(savedProfileMatchesLaunch(profile, awsReq('s3.amazonaws.com', { bucket: 'b1' }))).toBe(false);
    expect(savedProfileMatchesLaunch(profile, awsReq('s3.eu-west-1.amazonaws.com', { bucket: 'b2' }))).toBe(false);
    expect(savedProfileMatchesLaunch(profile, awsReq('s3.eu-west-1.amazonaws.com', { bucket: 'b1' }, { username: 'OTHER' }))).toBe(false);
    expect(savedProfileMatchesLaunch(profile, awsReq('s3.eu-west-1.amazonaws.com', { bucket: 'b1' }, { port: 9000 }))).toBe(false);
    expect(savedProfileMatchesLaunch(awsProfile({ protocol: 'webdav' }), awsReq('s3.eu-west-1.amazonaws.com', { bucket: 'b1' }))).toBe(false);
    expect(savedProfileMatchesLaunch(profile, awsReq('s3.eu-west-1.amazonaws.com', { bucket: 'b1', endpoint: 'https://minio.example.com' }))).toBe(false);
  });

  it('matches a profile that stores its endpoint with an empty host', () => {
    const minio = awsProfile({ providerId: 'custom-s3', options: { bucket: 'b1', endpoint: 'https://minio.lan:9000' } });
    expect(savedProfileMatchesLaunch(minio, awsReq('minio.lan', { bucket: 'b1' }, { port: 9000 }))).toBe(true);
    expect(savedProfileMatchesLaunch(minio, awsReq('minio.lan', { bucket: 'b1' }))).toBe(false);
    expect(savedProfileMatchesLaunch(minio, awsReq('other.lan', { bucket: 'b1' }, { port: 9000 }))).toBe(false);
  });

  it('never matches when a regional host and the explicit region name different regions', () => {
    const profile = awsProfile({});
    // The link's host says eu-west-1 but its ?region= says eu-central-1: contradictory, no match.
    expect(savedProfileMatchesLaunch(profile, awsReq('s3.eu-west-1.amazonaws.com', { bucket: 'b1', region: 'eu-central-1' }))).toBe(false);
    // They agree: match.
    expect(savedProfileMatchesLaunch(profile, awsReq('s3.eu-west-1.amazonaws.com', { bucket: 'b1', region: 'eu-west-1' }))).toBe(true);
    // The global host names no region of its own: an explicit region picks it, no conflict.
    expect(savedProfileMatchesLaunch(profile, awsReq('s3.amazonaws.com', { bucket: 'b1', region: 'eu-west-1' }))).toBe(true);
    // An internally inconsistent profile (regional host + another region) never matches.
    const inconsistent = awsProfile({ host: 's3.eu-west-1.amazonaws.com', options: { bucket: 'b1', region: 'eu-central-1' } });
    expect(savedProfileMatchesLaunch(inconsistent, awsReq('s3.eu-west-1.amazonaws.com', { bucket: 'b1' }))).toBe(false);
    // Same rule for open-session reuse.
    const session = { protocol: 's3', server: 's3.eu-west-1.amazonaws.com', port: 443, username: 'AKID', password: 'x', options: { bucket: 'b1', region: 'eu-central-1' } } as ConnectionParams;
    expect(openSessionMatchesLaunch(session, awsReq('s3.eu-west-1.amazonaws.com', { bucket: 'b1' }))).toBe(false);
    const agreeing = { ...session, options: { bucket: 'b1', region: 'eu-west-1' } } as ConnectionParams;
    // The request as the backend builds it for `s3://AKID@s3.eu-west-1.amazonaws.com/?bucket=b1`
    // (externalS3LaunchRequests.fixture.json): the host's region and preset filled in.
    expect(openSessionMatchesLaunch(agreeing, awsReq('s3.eu-west-1.amazonaws.com', { bucket: 'b1', region: 'eu-west-1' }, { providerId: 'amazon-s3' }))).toBe(true);
    // Without them the link would connect, and the dialog would show, us-east-1:
    // the eu-west-1 session is not the one it opens.
    expect(openSessionMatchesLaunch(agreeing, awsReq('s3.eu-west-1.amazonaws.com', { bucket: 'b1' }))).toBe(false);
  });

  it('a regional host of any preset whose template spells the region conflicts with another explicit region', () => {
    // Wasabi: the host spells eu-central-2 through `s3.{region}.wasabisys.com`.
    const wasabi = awsProfile({ host: 's3.eu-central-2.wasabisys.com', providerId: 'wasabi', options: { bucket: 'b1', region: 'eu-central-2' } });
    const wasabiReq = (region?: string) => awsReq('s3.eu-central-2.wasabisys.com', { bucket: 'b1', ...(region ? { region } : {}) });
    expect(savedProfileMatchesLaunch(wasabi, wasabiReq('us-east-1'))).toBe(false);
    expect(savedProfileMatchesLaunch(wasabi, wasabiReq('eu-central-2'))).toBe(true);
    expect(savedProfileMatchesLaunch(wasabi, wasabiReq())).toBe(true);
    expect(launchS3RegionConflict(wasabiReq('us-east-1'))).toEqual({ hostRegion: 'eu-central-2', region: 'us-east-1' });
    expect(launchS3RegionConflict(wasabiReq('eu-central-2'))).toBeNull();
    // A stored Wasabi profile whose region is stale (an importer's us-east-1)
    // still signs with the region its host spells (#1506), so it is not a
    // contradiction on the profile side, unlike an AWS regional host.
    const imported = awsProfile({ host: 's3.eu-central-2.wasabisys.com', providerId: 'wasabi', options: { bucket: 'b1', region: 'us-east-1' } });
    expect(savedProfileMatchesLaunch(imported, wasabiReq('eu-central-2'))).toBe(true);
    expect(savedProfileMatchesLaunch(imported, wasabiReq('us-east-1'))).toBe(false);
    // The open-tab matcher applies the same rule.
    const session = { protocol: 's3', server: 's3.eu-central-2.wasabisys.com', port: 443, username: 'AKID', password: 'x', options: { bucket: 'b1', region: 'eu-central-2' } } as ConnectionParams;
    expect(openSessionMatchesLaunch(session, wasabiReq('us-east-1'))).toBe(false);
    expect(openSessionMatchesLaunch(session, wasabiReq('eu-central-2'))).toBe(true);
    // The global Wasabi host spells no region: an explicit one never conflicts.
    expect(s3HostSpelledRegion('s3.wasabisys.com')).toBeUndefined();
    // Every AWS regional spelling the backend reads, next to the suffix.
    for (const [host, region] of [
      ['s3.eu-west-1.amazonaws.com', 'eu-west-1'],
      ['s3-eu-west-1.amazonaws.com', 'eu-west-1'],
      ['s3.dualstack.ap-south-1.amazonaws.com', 'ap-south-1'],
      ['photos.s3.us-west-2.amazonaws.com', 'us-west-2'],
      ['s3-us-west-2.s3.eu-west-1.amazonaws.com', 'eu-west-1'],
      ['s3.photos.s3.eu-west-1.amazonaws.com', 'eu-west-1'],
      ['s3.cn-north-1.amazonaws.com.cn', 'cn-north-1'],
    ] as const) {
      expect(s3HostSpelledRegion(host)).toBe(region);
      expect(launchS3RegionConflict(awsReq(host, { bucket: 'b1', region: 'eu-central-1' }))).toEqual({ hostRegion: region, region: 'eu-central-1' });
      expect(launchS3RegionConflict(awsReq(host, { bucket: 'b1', region }))).toBeNull();
    }
    for (const host of ['s3.amazonaws.com', 's3-external-1.amazonaws.com', 's3-us-west-2.s3.amazonaws.com', 's3.amazonaws.com.evil.example']) {
      expect(s3HostSpelledRegion(host)).toBeUndefined();
    }
    // A stored side on any regional spelling with another region is contradictory.
    const dashed = { protocol: 's3', server: 's3-eu-west-1.amazonaws.com', port: 443, username: 'AKID', password: 'x', options: { bucket: 'b1', region: 'eu-central-1' } } as ConnectionParams;
    expect(openSessionMatchesLaunch(dashed, awsReq('s3-eu-west-1.amazonaws.com', { bucket: 'b1' }))).toBe(false);
    expect(launchS3RegionConflict(awsReq('s3.wasabisys.com', { bucket: 'b1', region: 'eu-central-2' }))).toBeNull();
    // Every preset template of the shared table, read back the same way.
    expect(s3HostSpelledRegion('s3.us-south.cloud-object-storage.appdomain.cloud')).toBe('us-south');
    expect(s3HostSpelledRegion('nyc3.digitaloceanspaces.com')).toBe('nyc3');
    expect(s3HostSpelledRegion('oss-cn-hangzhou.aliyuncs.com')).toBe('cn-hangzhou');
    expect(s3HostSpelledRegion('S3.EU-WEST-1.AMAZONAWS.COM')).toBe('eu-west-1');
    // A custom endpoint, or a lookalike outside the preset's domain, spells none.
    expect(s3HostSpelledRegion('s3.eu-central-2.wasabisys.com.example')).toBeUndefined();
    expect(s3HostSpelledRegion('minio.lan')).toBeUndefined();
    expect(launchS3RegionConflict(awsReq('minio.lan', { bucket: 'b1', region: 'us-east-1' }))).toBeNull();
  });

  it('dials a portless endpoint on the scheme default when no port is configured', () => {
    // No configured port: the backend leaves the scheme's own default, 80
    // for `http:`, 443 for `https:` (the scheme an endpoint without one
    // gets), not the connection protocol's default.
    const minio = awsProfile({ providerId: 'custom-s3', port: undefined, options: { bucket: 'b1', endpoint: 'http://minio.lan' } });
    expect(savedProfileMatchesLaunch(minio, awsReq('minio.lan', { bucket: 'b1', endpoint: 'http://minio.lan' }, { port: 80 }))).toBe(true);
    expect(savedProfileMatchesLaunch(minio, awsReq('minio.lan', { bucket: 'b1', endpoint: 'http://minio.lan' }))).toBe(false);
    expect(savedProfileMatchesLaunch(minio, awsReq('minio.lan', { bucket: 'b1', endpoint: 'http://minio.lan' }, { port: 443 }))).toBe(false);
    const secure = awsProfile({ providerId: 'custom-s3', port: undefined, options: { bucket: 'b1', endpoint: 'https://minio.lan' } });
    expect(savedProfileMatchesLaunch(secure, awsReq('minio.lan', { bucket: 'b1', endpoint: 'https://minio.lan' }))).toBe(true);
    expect(savedProfileMatchesLaunch(secure, awsReq('minio.lan', { bucket: 'b1', endpoint: 'https://minio.lan' }, { port: 80 }))).toBe(false);
  });

  it('dials a portless endpoint on the configured port, the way the backend adds it', () => {
    // `port: 9000` configured with an endpoint that spells no port: the
    // backend (`normalize_s3_endpoint`) dials 9000, so a launch on the
    // scheme default 443 must not match this profile or reuse its session.
    const minio = awsProfile({ providerId: 'custom-s3', port: 9000, options: { bucket: 'b1', endpoint: 'https://minio.lan' } });
    expect(savedProfileMatchesLaunch(minio, awsReq('minio.lan', { bucket: 'b1', endpoint: 'https://minio.lan' }, { port: 9000 }))).toBe(true);
    expect(savedProfileMatchesLaunch(minio, awsReq('minio.lan', { bucket: 'b1', endpoint: 'https://minio.lan' }))).toBe(false);
    expect(savedProfileMatchesLaunch(minio, awsReq('minio.lan', { bucket: 'b1', endpoint: 'https://minio.lan' }, { port: 443 }))).toBe(false);
    // An endpoint that spells its own port wins over the configured one.
    const spelled = awsProfile({ providerId: 'custom-s3', port: 9000, options: { bucket: 'b1', endpoint: 'https://minio.lan:8443' } });
    expect(savedProfileMatchesLaunch(spelled, awsReq('minio.lan', { bucket: 'b1', endpoint: 'https://minio.lan:8443' }, { port: 8443 }))).toBe(true);
    expect(savedProfileMatchesLaunch(spelled, awsReq('minio.lan', { bucket: 'b1', endpoint: 'https://minio.lan:8443' }, { port: 9000 }))).toBe(false);
    // The open-session matcher compares the same effective port.
    const open9000 = { protocol: 's3', server: '', port: 9000, username: 'AKID', password: 'x', options: { bucket: 'b1', endpoint: 'https://minio.lan' } } as ConnectionParams;
    expect(openSessionMatchesLaunch(open9000, awsReq('minio.lan', { bucket: 'b1', endpoint: 'https://minio.lan' }, { port: 9000 }))).toBe(true);
    expect(openSessionMatchesLaunch(open9000, awsReq('minio.lan', { bucket: 'b1', endpoint: 'https://minio.lan' }))).toBe(false);
  });

  it('reuses the open tab of the same AWS account, region and bucket', () => {
    const session = { protocol: 's3', server: '', port: 443, username: 'AKID', password: 'x', options: { bucket: 'b1', region: 'eu-west-1' } } as ConnectionParams;
    expect(openSessionMatchesLaunch(session, awsReq('s3.eu-west-1.amazonaws.com', { bucket: 'b1', region: 'eu-west-1' }))).toBe(true);
    expect(openSessionMatchesLaunch(session, awsReq('s3.amazonaws.com', { bucket: 'b1', region: 'eu-west-1' }))).toBe(true);
    expect(openSessionMatchesLaunch(session, awsReq('s3.eu-central-1.amazonaws.com', { bucket: 'b1', region: 'eu-central-1' }))).toBe(false);
    expect(openSessionMatchesLaunch(session, awsReq('s3.eu-west-1.amazonaws.com', { bucket: 'b2' }))).toBe(false);
    expect(openSessionMatchesLaunch(session, awsReq('s3.eu-west-1.amazonaws.com', { bucket: 'b1' }, { username: 'OTHER' }))).toBe(false);
  });

  it('resolves the connect region of a link over the matched profile the way the connect merges them', () => {
    // The link's options win over the profile's, the profile's preset over the link's.
    const req = awsReq('s3.amazonaws.com', { bucket: 'b1' }, { providerId: 'amazon-s3' });
    expect(launchS3Location(req).signingRegion).toBe('us-east-1');
    expect(launchS3Location(req, { providerId: 'amazon-s3', options: { bucket: 'b1', region: 'eu-north-1' } }).signingRegion).toBe('eu-north-1');
    const stated = awsReq('s3.amazonaws.com', { bucket: 'b1', region: 'eu-central-1' }, { providerId: 'amazon-s3' });
    expect(launchS3Location(stated, { providerId: 'amazon-s3', options: { bucket: 'b1', region: 'eu-north-1' } }).signingRegion).toBe('eu-central-1');
    // An explicit preset host signs with the region it spells.
    expect(launchS3Location(awsReq('s3.eu-central-2.wasabisys.com', { bucket: 'b1', region: 'us-east-1' }, { providerId: 'wasabi' })).signingRegion).toBe('eu-central-2');
  });
});

describe('an S3 link is matched by the endpoint and region it connects with', () => {
  const link = (server: string, options: OpenRequest['options'], providerId?: string): OpenRequest => ({
    kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true,
    protocol: 's3', server, username: 'KEY', port: 443, providerId, options,
  } as OpenRequest);
  const open = (server: string, options: ConnectionParams['options'], providerId?: string): ConnectionParams => ({
    protocol: 's3', server, port: 443, username: 'KEY', password: 'x', providerId, options,
  } as ConnectionParams);
  const stored = (host: string, options: ServerProfile['options'], providerId?: string): ServerProfile => ({
    id: 'w', name: 'W', protocol: 's3', host, port: 443, username: 'KEY', providerId, options,
  } as ServerProfile);

  it('reads the region of an explicit endpoint, not of the inactive server host', () => {
    // The backend fills `region` from the endpoint (`s3_endpoint_region`), not from the server.
    const viaEndpoint = link('s3.eu-central-2.wasabisys.com', { bucket: 'b1', endpoint: 'https://s3.eu-west-1.wasabisys.com', region: 'eu-west-1' }, 'wasabi');
    expect(launchS3RegionConflict(viaEndpoint)).toBeNull();
    const profileOptions = { bucket: 'b1', endpoint: 'https://s3.eu-west-1.wasabisys.com', region: 'eu-west-1' };
    expect(savedProfileMatchesLaunch(stored('s3.eu-central-2.wasabisys.com', profileOptions, 'wasabi'), viaEndpoint)).toBe(true);
    expect(openSessionMatchesLaunch(open('s3.eu-central-2.wasabisys.com', profileOptions, 'wasabi'), viaEndpoint)).toBe(true);
    // An AWS regional endpoint behind the global server reads the same way.
    const awsEndpoint = link('s3.amazonaws.com', { bucket: 'b1', endpoint: 'https://s3.eu-west-1.amazonaws.com', region: 'eu-west-1' }, 'amazon-s3');
    expect(launchS3RegionConflict(awsEndpoint)).toBeNull();
  });

  it('still flags a link whose active host and explicit region disagree', () => {
    // The endpoint is the active host: its region against the stated one.
    const endpointConflict = link('s3.eu-central-2.wasabisys.com', { bucket: 'b1', endpoint: 'https://s3.eu-west-1.wasabisys.com', region: 'us-east-1' }, 'wasabi');
    expect(launchS3RegionConflict(endpointConflict)).toEqual({ hostRegion: 'eu-west-1', region: 'us-east-1' });
    const profileOptions = { bucket: 'b1', endpoint: 'https://s3.eu-west-1.wasabisys.com', region: 'us-east-1' };
    expect(savedProfileMatchesLaunch(stored('s3.eu-central-2.wasabisys.com', profileOptions, 'wasabi'), endpointConflict)).toBe(false);
    expect(openSessionMatchesLaunch(open('s3.eu-central-2.wasabisys.com', profileOptions, 'wasabi'), endpointConflict)).toBe(false);
    // Without an endpoint the server host is the active one, as before.
    const hostConflict = link('s3.eu-central-2.wasabisys.com', { bucket: 'b1', region: 'us-east-1' }, 'wasabi');
    expect(launchS3RegionConflict(hostConflict)).toEqual({ hostRegion: 'eu-central-2', region: 'us-east-1' });
    expect(savedProfileMatchesLaunch(stored('s3.eu-central-2.wasabisys.com', { bucket: 'b1' }, 'wasabi'), hostConflict)).toBe(false);
  });

  it('never reuses an open custom-S3 session that signs with another region than the launch', () => {
    // A custom host names no region: the host alone cannot tell the two apart.
    const req = link('objects.example.test', { bucket: 'b1' });
    expect(launchS3Location(req).signingRegion).toBe('us-east-1');
    expect(openSessionMatchesLaunch(open('objects.example.test', { bucket: 'b1', region: 'eu-west-1' }), req)).toBe(false);
    expect(openSessionMatchesLaunch(open('objects.example.test', { bucket: 'b1' }), req)).toBe(true);
    expect(openSessionMatchesLaunch(open('objects.example.test', { bucket: 'b1', region: 'us-east-1' }), req)).toBe(true);
    // The region the caller confirmed over the matched profile is the one compared.
    expect(openSessionMatchesLaunch(open('objects.example.test', { bucket: 'b1', region: 'eu-west-1' }), req, undefined, 'eu-west-1')).toBe(true);
    expect(openSessionMatchesLaunch(open('objects.example.test', { bucket: 'b1' }), req, undefined, 'eu-west-1')).toBe(false);
    // Other protocols carry no region.
    const sftp = { kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true, protocol: 'sftp', server: 'h.example', username: 'u' } as OpenRequest;
    expect(openSessionMatchesLaunch({ protocol: 'sftp', server: 'h.example', port: 22, username: 'u', password: '' } as ConnectionParams, sftp, undefined, 'eu-west-1')).toBe(true);
  });
});

describe('a shared AWS region never makes two hosts one endpoint', () => {
  // Hosts that spell the same region are still distinct endpoints unless both
  // are the S3 service endpoint of that region: two virtual-hosted buckets,
  // or the legacy dash and dualstack families, never stand in for each other.
  const distinct: Array<[string, string]> = [
    ['alpha.s3.eu-west-1.amazonaws.com', 'beta.s3.eu-west-1.amazonaws.com'],
    ['alpha.s3.eu-west-1.amazonaws.com', 's3.eu-west-1.amazonaws.com'],
    ['alpha.s3-eu-west-1.amazonaws.com', 'beta.s3-eu-west-1.amazonaws.com'],
    ['alpha.s3.dualstack.eu-west-1.amazonaws.com', 'beta.s3.dualstack.eu-west-1.amazonaws.com'],
    ['s3-eu-west-1.amazonaws.com', 's3.eu-west-1.amazonaws.com'],
    ['s3.dualstack.eu-west-1.amazonaws.com', 's3.eu-west-1.amazonaws.com'],
    ['alpha.s3.amazonaws.com', 'beta.s3.amazonaws.com'],
  ];
  // The aliases the matcher already supported: the global host and the
  // us-east-1 spelling, and both spellings of a China region.
  const aliases: Array<[string, string]> = [
    ['s3.amazonaws.com', 's3.us-east-1.amazonaws.com'],
    ['s3.cn-north-1.amazonaws.com', 's3.cn-north-1.amazonaws.com.cn'],
  ];
  const req = (protocol: 's3' | 'sftp', server: string): OpenRequest => ({
    kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true,
    protocol, server, username: 'AKID', port: protocol === 's3' ? 443 : 22, options: {},
  } as OpenRequest);
  const session = (protocol: 's3' | 'sftp', server: string): ConnectionParams => ({
    protocol, server, port: protocol === 's3' ? 443 : 22, username: 'AKID', password: 'x', options: {},
  } as ConnectionParams);
  const storedProfile = (protocol: 's3' | 'sftp', host: string): ServerProfile => ({
    id: 'p', name: 'P', protocol, host, port: protocol === 's3' ? 443 : 22, username: 'AKID', options: {},
  } as ServerProfile);

  for (const protocol of ['s3', 'sftp'] as const) {
    it(`never reuses the open ${protocol} session or saved ${protocol} profile of another host of the same region`, () => {
      for (const [a, b] of distinct) {
        for (const [left, right] of [[a, b], [b, a]]) {
          expect(openSessionMatchesLaunch(session(protocol, left), req(protocol, right)), `${left} vs ${right}`).toBe(false);
          expect(savedProfileMatchesLaunch(storedProfile(protocol, left), req(protocol, right)), `${left} vs ${right}`).toBe(false);
        }
      }
    });

    it(`reuses the open ${protocol} session and saved ${protocol} profile of the same host`, () => {
      for (const host of distinct.flat()) {
        expect(openSessionMatchesLaunch(session(protocol, host), req(protocol, host.toUpperCase())), host).toBe(true);
        expect(savedProfileMatchesLaunch(storedProfile(protocol, host), req(protocol, host.toUpperCase())), host).toBe(true);
      }
    });
  }

  it('keeps the AWS S3 service endpoint aliases for sessions and profiles, both ways', () => {
    for (const [a, b] of aliases) {
      for (const [left, right] of [[a, b], [b, a]]) {
        expect(openSessionMatchesLaunch(session('s3', left), req('s3', right)), `${left} vs ${right}`).toBe(true);
        expect(savedProfileMatchesLaunch(storedProfile('s3', left), req('s3', right)), `${left} vs ${right}`).toBe(true);
      }
    }
  });
});

describe('launchEntryToOpen', () => {
  const link = (initialPath: string | undefined, name: string, isDir: boolean) =>
    ({ initialPath, name, isDir }) as Pick<OpenRequest, 'initialPath' | 'name' | 'isDir'>;

  // #1534: `sftp://h/usr/local/nagios/etc` opened `/usr/local/nagios`.
  it('names the last segment of a path without a trailing slash', () => {
    expect(launchEntryToOpen(link('/usr/local/nagios', 'etc', false))).toBe('etc');
    expect(launchEntryToOpen(link('/', 'srv', false))).toBe('srv');
  });

  it('names none for a folder link, the root or a link with no path', () => {
    expect(launchEntryToOpen(link('/usr/local/nagios/etc/', '', true))).toBeNull();
    expect(launchEntryToOpen(link('/', '', true))).toBeNull();
    expect(launchEntryToOpen(link(undefined, '', true))).toBeNull();
  });
});

describe('launchPathShown', () => {
  it('shows the whole path the link names', () => {
    expect(launchPathShown('/usr/local/nagios', 'etc')).toBe('/usr/local/nagios/etc');
    expect(launchPathShown('/', 'srv')).toBe('/srv');
    expect(launchPathShown('/reports/', null)).toBe('/reports/');
  });
});

describe('launchEntryStep', () => {
  const dir = { name: 'etc', path: '/usr/local/nagios/etc', is_dir: true, size: null, modified: null, permissions: null };
  const file = { name: 'nagios.cfg', path: '/usr/local/nagios/nagios.cfg', is_dir: false, size: 1, modified: null, permissions: null };
  const wait = { entry: 'etc', phase: 4, sessionId: 'S1', landing: '/usr/local/nagios' };
  const view = { phase: 4, activeSessionId: 'S1', connected: true, busy: false, path: '/usr/local/nagios', files: [dir, file] };

  it('enters a folder and selects a file where the launch landed', () => {
    expect(launchEntryStep(wait, view)).toEqual({ kind: 'enter', file: dir });
    expect(launchEntryStep({ ...wait, entry: 'nagios.cfg' }, view)).toEqual({ kind: 'select', file });
  });

  it('reads a trailing slash on either side as the same folder', () => {
    expect(launchEntryStep(wait, { ...view, path: '/usr/local/nagios/' }).kind).toBe('enter');
    expect(launchEntryStep({ ...wait, landing: '/' }, { ...view, path: '/' }).kind).toBe('enter');
  });

  // Review r4971288062: a WebDAV root such as Nextcloud's lists `/` under
  // its files root. The landing is the path the tab reported, so the entry
  // is found there and entered by its listed path.
  it('compares with the path the tab landed on, a prefixed WebDAV root included', () => {
    const reports = { ...dir, name: 'Reports', path: '/remote.php/dav/files/u/Reports' };
    const nextcloud = { ...view, path: '/remote.php/dav/files/u/', files: [reports] };
    expect(launchEntryStep({ ...wait, entry: 'Reports', landing: '/remote.php/dav/files/u/' }, nextcloud)).toEqual({ kind: 'enter', file: reports });
  });

  // Review r4971288057: an overlay unlock lists nothing until its decrypted
  // reload: the entry waits instead of being dropped on the empty list.
  it('waits while the listing is not usable, then acts on the usable one', () => {
    expect(launchEntryStep(wait, { ...view, busy: true, files: [] })).toEqual({ kind: 'wait' });
    expect(launchEntryStep(wait, view).kind).toBe('enter');
  });

  // Review r4971288052 and r4971288070: another tab, a newer phase or a
  // lost connection drops the entry, even when that listing would match.
  it('drops on another tab, a newer phase, a lost connection, another folder or a missing entry', () => {
    expect(launchEntryStep(wait, { ...view, activeSessionId: 'S2' })).toEqual({ kind: 'drop' });
    expect(launchEntryStep(wait, { ...view, phase: 5 })).toEqual({ kind: 'drop' });
    expect(launchEntryStep(wait, { ...view, connected: false })).toEqual({ kind: 'drop' });
    expect(launchEntryStep(wait, { ...view, path: '/home/alice' })).toEqual({ kind: 'drop' });
    expect(launchEntryStep({ ...wait, entry: 'missing' }, view)).toEqual({ kind: 'drop' });
    expect(launchEntryStep({ ...wait, entry: 'ETC' }, view)).toEqual({ kind: 'drop' });
    // A drop wins over a wait: a tab that is gone waits for nothing.
    expect(launchEntryStep(wait, { ...view, busy: true, activeSessionId: 'S2' })).toEqual({ kind: 'drop' });
    // Review r4972415430: so does a folder left while the listing is busy,
    // and a return to the landing folder later cannot revive the entry.
    expect(launchEntryStep(wait, { ...view, busy: true, path: '/home/alice' })).toEqual({ kind: 'drop' });
  });
});

describe('launchFolderToOpen', () => {
  it('opens the root a link asks for, like any other folder', () => {
    expect(launchFolderToOpen('/')).toBe('/');
    expect(launchFolderToOpen('/Photos/')).toBe('/Photos/');
    expect(launchFolderToOpen('')).toBeNull();
    expect(launchFolderToOpen(undefined)).toBeNull();
  });

  // Review 6404800188 (architecture): the folder is filled as a fresh
  // connect fills its start folder (`connectStartFolder`); a user name that
  // cannot fill it leaves the placeholder, which that connect refuses.
  it('fills {username} with the link user name, as the connect does', () => {
    expect(launchFolderToOpen('/home/{username}', 'alice')).toBe('/home/alice');
    expect(launchFolderToOpen('/home/{username}', 'alice')).toBe(connectStartFolder('/home/{username}', 'alice'));
    expect(launchFolderToOpen('/home/{username}', '')).toBe('/home/{username}');
    expect(launchFolderToOpen('/srv/www', 'alice')).toBe('/srv/www');
  });

  // Review 6405880415 (architecture, Onda L1 G): a launch folder that cannot
  // be listed once signed in falls back once to the ordinary folder of the
  // same session, and never past a cancel, a lock or a newer connect.
  describe('listLaunchFolder', () => {
    const cancelled = new Error('LISTING_CANCELLED');
    const isCancel = (e: unknown) => e === cancelled;
    const setup = (failing: string[], ordinary: string | null | Error = '/home/u') => {
      const list = vi.fn(async (path: string) => {
        if (failing.includes(path)) throw new Error(`cannot list ${path}`);
        return `listing of ${path}`;
      });
      const ordinaryFolder = vi.fn(async () => {
        if (ordinary instanceof Error) throw ordinary;
        return ordinary;
      });
      return { list, ordinaryFolder };
    };
    it('lists the launch folder and does not look further when it opens', async () => {
      const { list, ordinaryFolder } = setup([]);
      await expect(listLaunchFolder('/docs', ordinaryFolder, list, () => true, isCancel)).resolves.toEqual({ listed: 'listing of /docs', fellBack: false });
      expect(ordinaryFolder).not.toHaveBeenCalled();
    });
    it('falls back once to the ordinary folder on the same session', async () => {
      const { list, ordinaryFolder } = setup(['/docs']);
      await expect(listLaunchFolder('/docs', ordinaryFolder, list, () => true, isCancel)).resolves.toEqual({ listed: 'listing of /home/u', fellBack: true });
      expect(list.mock.calls).toEqual([['/docs'], ['/home/u']]);
    });
    it('reports the first error when the ordinary folder fails too, or there is none, or it is the same folder', async () => {
      for (const [failing, ordinary] of [[['/docs', '/home/u'], '/home/u'], [['/docs'], null], [['/docs'], new Error('no login folder')], [['/docs/'], '/docs']] as const) {
        const { list } = setup([...failing], ordinary);
        await expect(listLaunchFolder(failing[0], async () => { if (ordinary instanceof Error) throw ordinary; return ordinary; }, list, () => true, isCancel)).rejects.toThrow(`cannot list ${failing[0]}`);
      }
    });
    it('never falls back past a cancel, nor for a connect that is no longer current', async () => {
      const ordinaryFolder = vi.fn(async () => '/home/u');
      await expect(listLaunchFolder('/docs', ordinaryFolder, async () => { throw cancelled; }, () => true, isCancel)).rejects.toBe(cancelled);
      const stale = setup(['/docs']);
      await expect(listLaunchFolder('/docs', stale.ordinaryFolder, stale.list, () => false, isCancel)).rejects.toThrow('cannot list /docs');
      expect(ordinaryFolder).not.toHaveBeenCalled();
      expect(stale.ordinaryFolder).not.toHaveBeenCalled();
      // A lock while the ordinary folder is read ends it before it lists.
      let current = true;
      const locked = setup(['/docs']);
      locked.ordinaryFolder.mockImplementation(async () => { current = false; return '/home/u'; });
      await expect(listLaunchFolder('/docs', locked.ordinaryFolder, locked.list, () => current, isCancel)).rejects.toThrow('cannot list /docs');
      expect(locked.list.mock.calls).toEqual([['/docs']]);
      // A lock while the fallback lists shows nothing of it.
      current = true;
      const late = setup(['/docs']);
      late.list.mockImplementation(async (path: string) => { if (path === '/docs') throw new Error('cannot list /docs'); current = false; return 'listing'; });
      await expect(listLaunchFolder('/docs', late.ordinaryFolder, late.list, () => current, isCancel)).resolves.toBeNull();
    });
  });

  // CLI review of the whole PR: a switch during the overlay hint read must
  // not list, nor move the folder of, another tab's connection.
  it('a launch lists only while its connect is current and only on its own connection', async () => {
    const app = readFileSync(resolve(__dirname, '../App.tsx'), 'utf8');
    const from = app.indexOf('const openFolder = async (folder: string | null');
    const to = app.indexOf("// A launch's own folder that cannot be listed", from);
    expect(from).toBeGreaterThan(0);
    const { code } = await transformWithOxc(app.slice(from, to), 'openFolder.ts');
    const make = (hint: { opensOutside: boolean } | null, onHint: () => void, answer: (cmd: string, args: object) => unknown = () => ({ current_path: '/home/u', files: [] })) => {
      const invoke = vi.fn(async (cmd: string, args: object) => answer(cmd, args));
      const openFolder = new Function('overlaySavedId', 'getProfileOverlayHint', 'withRemoteListSpinner', 'invoke', 'listingReason', 'logger', 'protocol', 'LISTING_CANCELLED', 'startFolderListing', 'providerReplacedAt', `${code}\nreturn openFolder;`)(
        'p1', async () => { onHint(); return hint; }, (op: () => Promise<unknown>) => op(), invoke, () => undefined, { debug: () => undefined }, 'webdav', 'LISTING_CANCELLED', (_folder: unknown, _protocol: unknown, listing: Promise<unknown>) => listing, {},
      ) as (folder: string | null, pin?: { current: () => boolean; guiTarget: number | null }) => Promise<unknown>;
      return { openFolder, invoke };
    };
    for (const hint of [{ opensOutside: true }, null]) {
      // A switch during the hint read: nothing is sent, the listing ends as a cancel.
      let current = true;
      const switched = make(hint, () => { current = false; });
      await expect(switched.openFolder('/home/u', { current: () => current, guiTarget: 7 })).rejects.toThrow('LISTING_CANCELLED');
      expect(switched.invoke).not.toHaveBeenCalled();
      // Still current: sent to the connection the connect opened.
      const pinned = make(hint, () => {});
      await pinned.openFolder('/home/u', { current: () => true, guiTarget: 7 });
      expect(pinned.invoke).toHaveBeenCalledWith(hint ? 'provider_change_dir' : 'provider_list_files', { path: '/home/u', expectedGuiTarget: 7 });
      // The backend refuses another connection: a cancel, not a failure.
      const moved = make(hint, () => {}, () => { throw new Error('CONNECTION_CHANGED: the remote target changed; nothing was done'); });
      await expect(moved.openFolder('/home/u', { current: () => true, guiTarget: 7 })).rejects.toThrow('LISTING_CANCELLED');
      // A connect that is no launch lists as before, unpinned.
      const plain = make(hint, () => { current = false; });
      await plain.openFolder('/home/u');
      expect(plain.invoke).toHaveBeenCalledWith(hint ? 'provider_change_dir' : 'provider_list_files', { path: '/home/u' });
    }
  });

  it('the provider connect opens a launch folder through the fallback', () => {
    const app = readFileSync(resolve(__dirname, '../App.tsx'), 'utf8');
    const connect = app.slice(app.indexOf('const connectToFtpImpl = async'), app.indexOf('// FTP/FTPS/SFTP - use legacy commands'));
    expect(connect).toContain('const launchFolder = opts?.initialRemotePath !== undefined ? placedStart : null;');
    expect(connect).toMatch(/connectStartFolder\(effectiveParams\.savedServerId \? effectiveParams\.profileStart \?\? '' : '', effectiveParams\.username\)/);
    expect(connect).toContain("return await placeStartFolder(ordinaryStart) || await invoke<string>('provider_login_folder').catch(() => '') || '/';");
    expect(connect).toContain('const launchCurrent = () => connectPhase === remoteConnectPhaseVersionRef.current && (!opts?.launchReady || opts.launchReady());');
    expect(connect).toContain("? { current: launchCurrent, guiTarget: await invoke<number>('provider_gui_target_epoch').catch(() => null) }");
    expect(connect).toMatch(/\? await listLaunchFolder\(\s*launchFolder,\s*ordinaryFolder,\s*path => openFolder\(path, launchPin\),\s*launchCurrent,\s*isListingCancelled,\s*\)\s*: \{ listed: await openFolder\(placedStart\), fellBack: false \};\s*if \(!opening\) \{\s*humanLog\.updateEntry\(logId, \{ status: 'cancelled' \}\);\s*return;/);
    expect(connect).toContain("if (launchFellBack) notify.warning(t('connection.launchFolderUnavailable', { folder: launchFolder ?? '', shown: response.current_path }));");
    expect(connect).toMatch(/const providerLanding = launchFellBack\s*\? null/);
    expect(connect).toMatch(/const tabScanCapture: ScanCapture \| null = launchFellBack\s*\? \{ \.\.\.scanCaptureOf\(effectiveParams, startFolder \|\| '\/'\), start: response\.current_path \}/);
    // The listing is opened only through openFolder, once per folder.
    expect(connect.match(/hint\?\.opensOutside \? 'provider_change_dir' : 'provider_list_files'/g)).toHaveLength(1);
  });

  // Review 6404800188 (architecture 1, Onda L1 probe D): a listed folder is
  // the launch's landing only when the tab shows it as the asked one.
  it('reports a landing only on the folder that was asked', () => {
    expect(launchLandingOf('/docs', '/docs')).toBe('/docs');
    expect(launchLandingOf('/docs', '/docs/')).toBe('/docs/');
    expect(launchLandingOf('/docs', '/')).toBeNull();
    expect(launchLandingOf('/docs', '/home/u')).toBeNull();
    expect(launchLandingOf('/docs', '/xdocs')).toBeNull();
    // A folder that only ends like the asked one is another folder, also
    // when the connection spells the asked one differently (CLI review).
    expect(launchLandingOf('/docs', '/Projects/docs')).toBeNull();
    expect(launchLandingOf('/docs', '/Projects/docs', '/remote.php/dav/files/u/docs')).toBeNull();
    // The connection's own spelling of the asked folder is that folder.
    expect(launchLandingOf('/docs', '/remote.php/dav/files/u/docs', '/remote.php/dav/files/u/docs')).toBe('/remote.php/dav/files/u/docs');
    expect(launchLandingOf('/', '/remote.php/dav/files/u/', '/remote.php/dav/files/u/')).toBe('/remote.php/dav/files/u/');
    expect(launchLandingOf('/', '/home/u', '/')).toBeNull();
    expect(launchLandingOf(null, '/home/u')).toBe('/home/u');
  });

  it('is the landing the provider connect reports, as App computes it', async () => {
    const app = readFileSync(resolve(__dirname, '../App.tsx'), 'utf8');
    const from = app.indexOf('const landsOnAnchor =', app.indexOf('const connectToFtpImpl = async'));
    const to = app.indexOf('if (landsOnAnchor)', from);
    expect(from).toBeGreaterThan(0);
    const { code } = await transformWithOxc(app.slice(from, to), 'landing.ts');
    const AsyncFunction = Object.getPrototypeOf(async () => {}).constructor;
    const landing = new AsyncFunction('overlayHint', 'overlaySavedId', 'startFolder', 'response', 'listedFolder', 'sameLaunchFolder', 'launchLandingOf', 'launchFellBack', 'placeRemote', `${code}\nreturn providerLanding;`);
    // The connection spells `/x` as `/remote.php/dav/files/u/x`.
    const placeRemote = async (path: string) => `/remote.php/dav/files/u${path}`;
    const run = (startFolder: string | null, current_path: string, overlay: { anchor: string; opensOutside: boolean } | null = null, fellBack = false) =>
      landing(overlay, overlay ? 'p1' : null, startFolder, { current_path }, (r: { current_path: string }) => r.current_path, sameLaunchFolder, launchLandingOf, fellBack, placeRemote);
    expect(await run('/docs', '/')).toBeNull();
    expect(await run('/docs', '/docs')).toBe('/docs');
    expect(await run('/docs', '/remote.php/dav/files/u/docs')).toBe('/remote.php/dav/files/u/docs');
    expect(await run('/docs', '/Projects/docs')).toBeNull();
    expect(await run('/', '/remote.php/dav/files/u/')).toBe('/remote.php/dav/files/u/');
    expect(await run('/docs', '/vault', { anchor: '/vault', opensOutside: false })).toBeNull();
    expect(await run('/vault', '/x', { anchor: '/vault', opensOutside: false })).toBe('/vault');
    // A launch that fell back to its ordinary folder reports no landing, even
    // on a folder named like the asked one.
    expect(await run('/docs', '/docs', null, true)).toBeNull();
  });

  // Review r4973851207: the folder a launch filled and showed is the folder
  // its connect opens, never filled twice; one still holding `{username}`
  // (a user name that writes it back or cannot fill it) is refused, as every
  // connect refuses it, since the backend fills a start folder again.
  it('is the folder the fresh connect opens, filled once', () => {
    const shown = launchFolderToOpen('/{{username}name}', 'user');
    expect(shown).toBe('/{username}');
    expect(launchPathShown(shown!, 'etc')).toBe('/{username}/etc');
    expect(() => launchConnectFolder(shown)).toThrow(USERNAME_TEMPLATE_UNRESOLVED);
    expect(launchConnectFolder(launchFolderToOpen('/home/{username}', 'alice'))).toBe('/home/alice');
    expect(launchConnectFolder('/srv/www')).toBe('/srv/www');
    expect(launchConnectFolder(undefined)).toBeNull();
    expect(() => launchConnectFolder(launchFolderToOpen('/home/{username}', ''))).toThrow(USERNAME_TEMPLATE_UNRESOLVED);
    expect(() => connectStartFolder('/home/{username}', '')).toThrow(USERNAME_TEMPLATE_UNRESOLVED);
  });

  // Both ways a launch reaches its tab, the open one and a fresh connect, go
  // through the helper in App.tsx, so neither can skip a root link again.
  it('is what both launch paths in App.tsx navigate by', () => {
    const app = readFileSync(resolve(__dirname, '../App.tsx'), 'utf8');
    const body = (name: string) => {
      const start = app.indexOf(`const ${name} = async`);
      expect(start).toBeGreaterThan(-1);
      return app.slice(start, app.indexOf('\n  };\n', start));
    };
    const saved = body('openSavedProfile');
    expect(saved).toContain('if (await activateSavedSession(matched.id) !== true) return;');
    expect(saved).toContain('profileConnector.current(matched.id, scope)');
    expect(saved).toMatch(/^const openSavedProfile = async \(matched: ServerProfile, initialPath\?: string, entry\?: string \| null\) => \{\s*(?:\/\/[^\n]*\n\s*)*const folder = launchFolderToOpen\(initialPath, matched\.username\);\s*if \(hasUnresolvedUsernameTemplate\(folder\)\) \{\s*notify\.error\(t\('connection\.connectionFailed'\), USERNAME_TEMPLATE_UNRESOLVED\);\s*return;\s*\}/);
    expect(saved).toMatch(/const landingPhase = remoteConnectPhaseVersionRef\.current;\s*const landed = folder \? await navigateAfterLaunch\(folder, matched\.protocol, targetSessionId\) : null;\s*if \(entry && landed != null\) \{\s*await armLaunchEntry\(entry, matched\.protocol as ProviderType, landingPhase, \{/);
    const remote = body('openRemoteUrlSession');
    // The open tab reads the link's own path on a trusted launch: a link
    // with no folder carries none (open_request.rs) and leaves the tab where
    // it is. An OS link opens the folder its dialog showed, in the open tab
    // and on a fresh connect alike.
    expect(remote).toContain('const reusedTabFolder = urlHandlerAnswer ? urlHandlerAnswer.folder : launchFolderToOpen(req.initialPath, req.username);');
    expect(remote).toMatch(/if \(!switched\) return;\s*if \(launchReady && !launchReady\(\)\) return;\s*(?:\/\/[^\n]*\n\s*)*const tabPhase = remoteConnectPhaseVersionRef\.current;\s*let landed: string \| null \| undefined = null;\s*if \(reusedTabFolder && launchReady\) landed = await navigateAfterLaunch\(reusedTabFolder, targetProtocol, existingSession\.id, launchReady\);\s*else if \(reusedTabFolder\) landed = await navigateAfterLaunch\(reusedTabFolder, targetProtocol, existingSession\.id\);/);
    // The same folder for a tab the connect itself finds and reuses.
    expect(remote).toMatch(/const connectFolder = urlHandlerAnswer \? urlHandlerAnswer\.folder : launchStartFolder\(reusedTabFolder \?\? undefined, matchedProfile\);\s*(?:\/\/[^\n]*\n\s*)*const onLanded = launchEntry\s*\? \(folder: string, phase: number\) => \{ void armLaunchEntry\(launchEntry, targetProtocol, phase, \{ landed: folder \}, launchReady\); \}\s*: undefined;\s*const connecting = connectToFtp\(params, \{\s*initialRemotePath: connectFolder,\s*reusedTabFolder,\s*launchReady,\s*reuseOpenTab,\s*onLanded,\s*\}\);/);
    // #1534: a link path without a trailing slash opens its parent, then
    // enters the last segment (or selects it) on every way a launch lands:
    // the open tab, a fresh connect, and a sign-in profile.
    expect(remote).toContain('const launchEntry = urlHandlerAnswer ? urlHandlerAnswer.entry : launchEntryToOpen(req);');
    expect(remote).toContain('if (launchEntry && landed != null) await armLaunchEntry(launchEntry, targetProtocol, tabPhase, { sessionId: existingSession.id, landed }, launchReady);');
    expect(remote).toMatch(/const connectPhase = remoteConnectPhaseVersionRef\.current;\s*const ownPhase = urlHandlerAnswer \? connectPhase : null;/);
    expect(remote).not.toContain('connectLanded');
    // Reviews r4972415425, the reuse architecture note and the round 3
    // review: the connect reports the folder it opened, only once it opened
    // the one it was asked to, the open tab it reuses only once the launch
    // folder landed there, each with the connect's own phase.
    const connect = body('connectToFtpImpl');
    expect(connect).toMatch(/if \(!opts\?\.reusedTabFolder\) \{\s*opts\?\.reportLanding\?\.\(reusable\.remotePath, connectPhase\);\s*\} else if \(opts\.launchReady\?\.\(\) \?\? true\) \{\s*const landed = await navigateAfterLaunch\(opts\.reusedTabFolder, protocol, reusable\.id, opts\.launchReady\);\s*if \(landed != null\) opts\.reportLanding\?\.\(landed, connectPhase\);\s*\}\s*return;/);
    for (const site of ['oauthLanding', 'providerLanding', 'ftpLanding']) {
      expect(connect).toMatch(new RegExp(`\\) === 'stale'\\) return;\\s*if \\(${site} !== null\\) opts\\?\\.reportLanding\\?\\.\\(${site}, connectPhase\\);`));
    }
    expect(connect.match(/reportLanding\?\.\(/g)).toHaveLength(5);
    // Review r4973851198: an attempt reports to `reportLanding`, which lives
    // for that attempt only; the launch's own `onLanded` is never called in
    // the connect, so a 2FA challenge hands that one, not the attempt's, to
    // its retry.
    expect(connect).not.toMatch(/onLanded\?\.\(|onLanded\(/);
    expect(connect).toContain('launchReady: opts?.launchReady, reuseOpenTab: opts?.reuseOpenTab, onLanded: opts?.onLanded,');
    expect(body('connectToFtpLanding')).toContain('await connectToFtpImpl(overrideParams, { ...opts, reportLanding: (folder, phase) => { landing = [folder, phase]; } });');
    expect(connect).toContain("ftpLanding = await changeRemoteDirectory(ftpResolvedRemoteDir, effectiveParams.protocol || 'ftp') ?? null;");
    expect(connect).toContain('if (oauthResponse && !oauthStartFolder) oauthLanding = listedFolder(oauthResponse);');
    expect(connect).toMatch(/const askedSpelling = !launchFellBack && !landsOnAnchor && startFolder\s*\? await placeRemote\(startFolder\)\.catch\(\(\) => null\)\s*: null;\s*const providerLanding = launchFellBack\s*\? null\s*: landsOnAnchor\s*\? \(startFolder && sameLaunchFolder\(providerShown, startFolder\) \? providerShown : null\)\s*: launchLandingOf\(startFolder, providerShown, askedSpelling\);/);
    // Review 6404800188 (architecture 1, Onda L1 probe D): an OAuth landing
    // needs a listing, and a listed folder counts only as the asked one.
    expect(connect).toContain('if (oauthResponse && !oauthFellBack) oauthLanding = launchLandingOf(askedFolder, listedPath, askedFolder ? await placeRemote(askedFolder).catch(() => null) : null);');
    expect(connect).toContain('if (oauthResponse && !oauthFellBack && sameLaunchFolder(overlayAnchor, askedFolder)) oauthLanding = overlayAnchor;');
    // A 2FA challenge hands the launch to the retry, which reports its own landing.
    expect(connect).toMatch(/if \(tryShowTwoFactorPrompt\(error, effectiveParams, maskedProviderName, logId, launch\)\)/);
    // Review r4973851189: a retry whose launch a lock cancelled starts nothing.
    expect(app).toMatch(/setTwoFactorPrompt\(null\);\s*if \(launchRetryCancelled\(retryLaunch, retryLogId\)\) return;/);
    expect(app).toMatch(/setTotpAutoRetry\(null\);\s*if \(launchRetryCancelled\(retryLaunch, retryLogId\)\) \{\s*totpRetryCountRef\.current = 0;\s*return;\s*\}\s*void connectLaunchRetry\(retryParams,/);
    expect(app).toContain('await connectLaunchRetry(newParams, { ...retryLaunch, existingLogId: retryLogId });');
    expect(app).toContain('void connectLaunchRetry(retryParams, { ...retryLaunch, isAutoRetry: true, existingLogId: retryLogId });');
    expect(body('openSignInUrlSession')).toContain('await openSavedProfile(match.profile, req.initialPath, launchEntryToOpen(req));');
    const arm = body('armLaunchEntry');
    expect(arm).toContain('if (phase !== remoteConnectPhaseVersionRef.current || (stillReady && !stillReady())) return;');
    expect(arm).toContain('if (target.isTarget && !target.isTarget(session)) return;');
    expect(arm).toContain('if (target.landed !== undefined && !sameLaunchFolder(displayPath, target.landed)) return;');
    // The waiting entry is read again on every change of the listing state,
    // the overlay unlock and its decrypted reload included.
    expect(app).toContain('}, [launchEntryArmed, activeSessionId, isConnected, remoteListLoading, overlayDecrypting, pendingOverlayUnlock, currentRemotePath, remoteFiles, applyLaunchEntryWait]);');
    expect(app).toContain('busy: remoteListLoading || overlayDecrypting || pendingOverlayUnlock !== null,');
    const connectStart = app.indexOf('const connectToFtpImpl = async');
    const normalizeAt = app.indexOf('effectiveParams = normalizeProviderConnectionParams', connectStart);
    const connectGate = app.slice(connectStart, normalizeAt);
    // IntroHub form tabs pass server "example.com:2222" through overrideParams.
    // The split stays off the Quick Connect form. A launch URL already has a
    // separate host and port, so the helper leaves it unchanged.
    expect(connectGate).toContain('splitInlineHostPort(effectiveParams.server)');
    expect(connectGate).toContain('if (!overrideParams)');
    expect(connectGate).toContain('setConnectionParams(prev => ({ ...prev, server: inlineTarget.host, port: inlineTarget.port }))');
    const connectLog = app.slice(normalizeAt, app.indexOf("logger.debug('[connectToFtp] protocol:'", normalizeAt));
    expect(connectLog).toContain('protocol: effectiveParams.protocol');
    expect(connectLog).toContain('server: redactServerForLog(effectiveParams.server)');
    expect(connectLog).toContain('port: effectiveParams.port');
    expect(connectLog).not.toContain('logger.debug(\'[connectToFtp] effectiveParams:\', effectiveParams)');
    expect(remote).toMatch(/const match = all\.find\(s => savedProfileMatchesLaunch\(s, req\)\);\s*matchedProfile = match;/);
    expect(remote).not.toMatch(/req\.initialPath \|\| '\/'/);
    expect(saved + remote).not.toMatch(/!== '\/'/);
    // An empty ?branch= is omitted on a fresh connect too: it must not clear
    // the matched profile's pinned branch while its credential is reused.
    expect(remote).toContain('const launchOptions = { ...req.options };');
    expect(remote).toContain("if (launchOptions.githubBranch === '') delete launchOptions.githubBranch;");
    expect(remote).toContain('options: launchOptions,');
    expect(remote.match(/\.\.\.launchOptions/g)).toHaveLength(1);
    // Matched on the request with the endpoint and the bucket the connect
    // goes to (the matched profile's when the link names none), the branch
    // and the region (review thread r4972415416).
    expect(remote).toMatch(/const launchDestination: OpenRequest = \{ \.\.\.req, options: \{ \.\.\.req\.options, endpoint: params\.options\?\.endpoint, bucket: params\.options\?\.bucket \} \};\s*const isLaunchSession = \(s: FtpSession\) => !!s\.connectionParams\s*&& openSessionMatchesLaunch\(s\.connectionParams, launchDestination, params\.options\?\.githubBranch, launchRegion \?\? undefined\);/);
    // The open tab and the launch's last segment use that one matcher.
    expect(remote).toMatch(/const existingSession = reuseOpenTab\s*\? sessions\.find\(s => \(!urlHandlerAnswer \|\| !s\.connectionParams\?\.savedServerId \|\| s\.connectionParams\.savedServerId === urlHandlerAnswer\.profileId\)\s*&& isLaunchSession\(s\)\)/);
    expect(remote.indexOf('const existingSession')).toBeGreaterThan(remote.indexOf('matchedProfile = match;'));
    // The badge of the tab: whether the AWS tools' credentials send a token.
    expect(remote).toContain('...(req.hasSessionToken ? { sendsSessionToken: true } : {}),');
    expect(app).toContain('sendsSessionToken: effectiveParams.sendsSessionToken,');
    // A chain link has no password in the webview: no saved profile's secret stands in for it.
    expect(remote).toContain('if (!params.password && !req.options?.launchSecret) {');
  });
});

// Requests as open_request.rs builds them: `sftp://u@h`, `ftp://h` and
// `dropbox://work` carry no initialPath, the same links with a final `/` carry `/`.
describe('a link that names no folder', () => {
  const links: Array<[string, OpenRequest, OpenRequest]> = [
    ['sftp', { kind: 'remoteUrl', protocol: 'sftp', server: 'h' } as OpenRequest, { kind: 'remoteUrl', protocol: 'sftp', server: 'h', initialPath: '/' } as OpenRequest],
    ['ftp', { kind: 'remoteUrl', protocol: 'ftp', server: 'h' } as OpenRequest, { kind: 'remoteUrl', protocol: 'ftp', server: 'h', initialPath: '/' } as OpenRequest],
    ['dropbox', { kind: 'remoteUrl', protocol: 'dropbox', server: 'work', signIn: true } as OpenRequest, { kind: 'remoteUrl', protocol: 'dropbox', server: 'work', signIn: true, initialPath: '/' } as OpenRequest],
  ];
  const start = { initialPath: '/srv/{username}/', username: 'alice' } as Pick<ServerProfile, 'initialPath' | 'username'>;

  it.each(links)('%s: an open tab in a subfolder stays there, a final / moves it to the root', (_, bare, root) => {
    expect(launchFolderToOpen(bare.initialPath)).toBeNull();
    expect(launchFolderToOpen(root.initialPath)).toBe('/');
  });

  it.each(links)("%s: a fresh connect opens the profile's start folder unless the link names one", (_, bare, root) => {
    expect(launchStartFolder(bare.initialPath, start)).toBe('/srv/alice/');
    expect(launchStartFolder(root.initialPath, start)).toBe('/');
    expect(launchStartFolder(bare.initialPath)).toBe('/');
    expect(launchStartFolder('/Photos/', start)).toBe('/Photos/');
  });
});

describe('launchProfileEndpoint', () => {
    it('is the matched profile endpoint for a link that names none, and nothing otherwise', () => {
        const profile = { options: { endpoint: ' https://beta.example.com ' } };
        expect(launchProfileEndpoint({ options: { bucket: 'b1' } }, profile)).toBe(' https://beta.example.com ');
        // A blank link endpoint names none.
        expect(launchProfileEndpoint({ options: { endpoint: ' ' } }, profile)).toBe(' https://beta.example.com ');
        expect(launchProfileEndpoint({ options: { endpoint: 'https://gamma.example.com' } }, profile)).toBeNull();
        expect(launchProfileEndpoint({ options: {} }, { options: {} })).toBeNull();
        expect(launchProfileEndpoint({}, undefined)).toBeNull();
        // The matcher is unchanged: a link with no endpoint still matches the profile that supplies one.
        const link = { kind: 'remoteUrl', path: 's3://KEY@alpha/', protocol: 's3', server: 'alpha', username: 'KEY', options: { bucket: 'b1' } };
        const saved = { id: 'p', name: 'Alpha', protocol: 's3', host: 'alpha', port: 443, username: 'KEY', options: { bucket: 'b1', endpoint: 'https://beta.example.com' } };
        expect(savedProfileMatchesLaunch(saved as never, link as never)).toBe(true);
    });
});
