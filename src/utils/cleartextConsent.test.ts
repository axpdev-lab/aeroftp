// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import type { ConnectionParams, ServerProfile } from '../types';
import { addressOrigin, asksCleartextConsent, followCleartextConsent, manualSyncErrors, profileWithCleartextConsent,
    refusedCleartextHost, unansweredCleartextHost, withCleartextConsent } from './cleartextConsent';

const swift = (server: string, consent?: boolean): ConnectionParams => ({
    protocol: 'swift', server, username: 'u', password: 'p',
    options: consent ? { allowCleartextAuth: true } : {},
});
const consent = (params: ConnectionParams) => params.options?.allowCleartextAuth === true;

/** Types the addresses one after the other, as the form does, and returns the flag after each. */
const typed = (start: ConnectionParams, addresses: string[]): boolean[] => {
    let params = start;
    let granted: string | undefined;
    return addresses.map((server) => {
        ({ params, granted } = followCleartextConsent(params, { ...params, server }, granted));
        return consent(params);
    });
};

describe('the consent belongs to the server it was given for', () => {
    const saved = swift('http://keystone.lan:5000/v2.0', true);

    it.each([
        ['another host', 'http://other.lan:5000/v2.0'],
        ['another port', 'http://keystone.lan:5001/v2.0'],
        ['https on the same host', 'https://keystone.lan:5000/v2.0'],
        ['no address', ''],
    ])('ends with %s', (_name, server) => {
        expect(typed(saved, [server])).toEqual([false]);
    });

    it.each([
        ['another path', 'http://keystone.lan:5000/auth/v1.0'],
        ['another case of the host', 'http://KEYSTONE.lan:5000'],
    ])('stays with %s', (_name, server) => {
        expect(typed(saved, [server])).toEqual([true]);
    });

    it('comes back with the address it was given for', () => {
        expect(typed(saved, ['http://keystone.la', 'http://keystone.lan', 'http://keystone.lan:5000']))
            .toEqual([false, false, true]);
    });

    it('does not reach plain http from a tick left on an https profile', () => {
        expect(typed(swift('https://keystone.lan:5000', true), ['http://keystone.lan:5000'])).toEqual([false]);
    });

    it('reads the default port as written or left out', () => {
        expect(typed(swift('http://keystone.lan', true), ['http://keystone.lan:80/v3'])).toEqual([true]);
    });

    it('follows the box the user ticks and unticks', () => {
        const blank = swift('http://a.lan');
        const ticked = followCleartextConsent(blank, swift('http://a.lan', true), undefined);
        expect(consent(ticked.params)).toBe(true);
        expect(ticked.granted).toBe('http://a.lan');
        const unticked = followCleartextConsent(ticked.params, swift('http://a.lan'), ticked.granted);
        expect(unticked.granted).toBeUndefined();
        expect(typed(unticked.params, ['http://b.lan', 'http://a.lan'])).toEqual([false, false]);
    });

    it('is not carried from one protocol to the next', () => {
        const ftp: ConnectionParams = { ...saved, protocol: 'ftp' };
        expect(consent(followCleartextConsent(ftp, saved, 'http://keystone.lan:5000').params)).toBe(false);
    });

    it('leaves the other options and protocols alone', () => {
        const webdav: ConnectionParams = { protocol: 'webdav', server: 'http://a.lan', username: '', password: '', options: { bucket: 'x' } };
        const next = { ...webdav, server: 'http://b.lan' };
        expect(followCleartextConsent(webdav, next, undefined).params).toBe(next);
    });
});

describe('the S3 consent belongs to the endpoint it was given for', () => {
    const s3 = (options: ConnectionParams['options'], port?: number, server = ''): ConnectionParams =>
        ({ protocol: 's3', server, port, username: 'AKIA', password: 'p', options });
    const accepted = s3({ bucket: 'b', endpoint: 'http://minio.lan:9000/base', allowCleartextEndpoint: true });
    const flag = (params: ConnectionParams) => params.options?.allowCleartextEndpoint === true;
    const edited = (start: ConnectionParams, endpoints: string[]): boolean[] => {
        let params = start;
        let granted: string | undefined;
        return endpoints.map((endpoint) => {
            ({ params, granted } = followCleartextConsent(params, { ...params, options: { ...params.options, endpoint } }, granted));
            return flag(params);
        });
    };

    it.each([
        ['another host', 'http://other.lan:9000', false],
        ['another port', 'http://minio.lan:9001', false],
        ['https', 'https://minio.lan:9000', false],
        ['no endpoint', '', false],
        ['another path', 'http://minio.lan:9000/other', true],
        // The connection reads a bare host on this port as plain HTTP.
        ['the same server without a scheme', 'minio.lan:9000', true],
    ])('%s', (_name, endpoint, keeps) => {
        expect(edited(accepted, [endpoint])).toEqual([keeps]);
    });

    it('comes back with the endpoint it was given for', () => {
        expect(edited(accepted, ['http://minio.la', 'http://minio.lan', 'http://minio.lan:9000'])).toEqual([false, false, true]);
    });

    it('follows the port field, which completes the endpoint', () => {
        const byPort = s3({ endpoint: 'http://minio.lan', allowCleartextEndpoint: true }, 9000);
        expect(flag(followCleartextConsent(byPort, { ...byPort, port: 9001 }, undefined).params)).toBe(false);
    });

    it('takes every spelling of the consent away', () => {
        const old = s3({ endpoint: 'http://minio.lan', allow_cleartext_endpoint: 'true' } as ConnectionParams['options']);
        const moved = followCleartextConsent(old, { ...old, options: { ...old.options, endpoint: 'http://other.lan' } }, undefined).params;
        expect(unansweredCleartextHost(moved)).toBe('other.lan');
    });

    it.each([
        ['an endpoint', s3({ endpoint: 'http://minio.lan:9000' }), 'minio.lan:9000'],
        ['a host and a port that mean plain HTTP', s3({}, 9000, 'minio.lan'), 'minio.lan:9000'],
        ['the same, accepted', accepted, undefined],
        ['this computer', s3({ endpoint: 'http://127.0.0.1:9000' }), undefined],
        ['https', s3({ endpoint: 'https://minio.lan:9000' }), undefined],
        ['AWS', s3({ region: 'eu-west-1' }, 443), undefined],
    ])('asks for %s only where the connect would be refused', (_name, params, host) => {
        expect(unansweredCleartextHost(params)).toBe(host);
    });

    it('is saved on the profile AeroCloud was refused with', () => {
        const refusal = 'failed to connect provider: Connection failed: The S3 endpoint minio.lan:9000 uses plain HTTP. Use https://, or accept it (allowCleartextEndpoint).';
        const profile = { id: '1', name: 'n', protocol: 's3', host: 'minio.lan', port: 9000, username: 'u', options: { bucket: 'b' } } as ServerProfile;
        const host = refusedCleartextHost(refusal);
        expect(host).toBe('minio.lan:9000');
        expect(profileWithCleartextConsent(profile, host!).options).toEqual({ bucket: 'b', allowCleartextEndpoint: true });
    });
});

describe('a refused "Sync now"', () => {
    const refusal = (host: string) => `failed to connect provider: Connection failed: The S3 endpoint ${host} uses plain HTTP. Use https:// (allowCleartextEndpoint)`;

    it.each([
        ['the one configuration', `Sync failed: ${refusal('a.lan')}`, ['a.lan']],
        ['folder pairs, each after its folder', `Sync failed: /home/me/a: ${refusal('a.lan')}; /home/me/b c: ${refusal('b.lan:9000')}`, ['a.lan', 'b.lan:9000']],
        ['another failure', 'Sync failed: /home/me/a: timed out', []],
    ])('names the hosts of %s', (_name, message, hosts) => {
        const found = manualSyncErrors(message, ['/home/me/a', '/home/me/b c']).map(refusedCleartextHost).filter(Boolean);
        expect(found).toEqual(hosts);
    });
});

describe('when a connect has to ask', () => {
    it.each([
        ['http on another machine', swift('http://keystone.lan:5000/v2.0'), 'keystone.lan:5000'],
        ['the same, accepted', swift('http://keystone.lan:5000', true), undefined],
        ['https', swift('https://keystone.lan:5000'), undefined],
        ['no scheme, which is https', swift('keystone.lan'), undefined],
        ['this computer', swift('http://127.0.0.1:5000'), undefined],
        ['an endpoint URL beside a bare host', { ...swift('k.lan'), options: { endpoint: 'http://k.lan:5000' } }, 'k.lan:5000'],
        ['an endpoint URL beside a full address', { ...swift('https://k.lan'), options: { endpoint: 'http://k.lan:5000' } }, undefined],
        ['an address that only looks local', swift('http://evil.example#@127.0.0.1'), 'evil.example'],
        ['an address that is no URL, whose text can hold a password', swift('http://u:secret@k.lan:port/v3'), '?'],
        ['plain WebDAV, which has its own rule', { ...swift('http://a.lan'), protocol: 'webdav' as const }, undefined],
    ])('%s', (_name, params, host) => {
        expect(unansweredCleartextHost(params)).toBe(host);
    });

    it('a profile saved before this rule is asked, whatever it accepted for the files', () => {
        const old = { ...swift('http://keystone.lan'), options: { allowCleartextStorage: true } };
        expect(unansweredCleartextHost(old)).toBe('keystone.lan');
        const answered = withCleartextConsent(old);
        expect(unansweredCleartextHost(answered)).toBeUndefined();
        expect(answered.options).toEqual({ allowCleartextStorage: true, allowCleartextAuth: true });
        expect(asksCleartextConsent(answered)).toBe(true);
    });

    it('saves the answer only on the address that was asked about', () => {
        const profile = { id: '1', name: 'n', protocol: 'swift', host: 'http://keystone.lan/v2.0', port: 443, username: 'u', options: { bucket: 'b' } } as ServerProfile;
        expect(profileWithCleartextConsent(profile, 'keystone.lan'))
            .toEqual({ ...profile, options: { bucket: 'b', allowCleartextAuth: true } });
        const edited = { ...profile, host: 'http://other.lan' };
        expect(profileWithCleartextConsent(edited, 'keystone.lan')).toBe(edited);
    });

    it('reads an origin from a bare host as https', () => {
        expect(addressOrigin('Keystone.lan')).toBe('https://keystone.lan');
        expect(addressOrigin('http://')).toBeUndefined();
    });

    it.each([
        ['alone', 'The Swift sign-in address keystone.lan:5000 uses plain HTTP and is refused, or allowCleartextAuth', 'keystone.lan:5000'],
        ['behind what AeroCloud puts in front', 'failed to connect provider: Invalid configuration: The Swift sign-in address k.lan uses plain HTTP, allowCleartextAuth', 'k.lan'],
        ['inside a file name', 'failed to read "/The Swift sign-in address k.lan uses plain HTTP allowCleartextAuth"', undefined],
        ['another error', 'Authentication failed: 401', undefined],
    ])('recognizes the refusal %s', (_name, error, host) => {
        expect(refusedCleartextHost(error)).toBe(host);
    });
});
