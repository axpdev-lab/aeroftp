// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import { connectWaitOf } from './connectWait';

describe('connectWaitOf', () => {
    it.each([
        'webdav.pcloud.com',
        'ewebdav.pcloud.com',
        'https://webdav.pcloud.com/dav/',
        'http://ewebdav.pcloud.com:80/dav',
        'https://user:secret@webdav.pcloud.com:443/dav?x=1#frag',
        'user:p@ss@ewebdav.pcloud.com:443/dav',
        'HTTPS://WEBDAV.PCLOUD.COM./dav',
        'webdav.pcloud.com.',
    ])('returns email for pCloud WebDAV server %s', (server) => {
        expect(connectWaitOf({ protocol: 'webdav', server })).toBe('email');
    });

    it.each([
        'webdav.pcloud.com.example.org',
        'https://webdav.pcloud.com.evil.example/dav',
        'notwebdav.pcloud.com',
        'https://webdav.pcloud.com@evil.example/dav',
        'webdav.pcloud.com@evil.example:443/dav',
        'evil.example/webdav.pcloud.com',
    ])('returns null for lookalike or non-pCloud host %s', (server) => {
        expect(connectWaitOf({ protocol: 'webdav', server })).toBeNull();
    });

    it('returns null when protocol is not exactly webdav', () => {
        for (const protocol of ['webdavs', 'ftp', 'sftp', 'WEBDAV', '', undefined, null]) {
            expect(connectWaitOf({ protocol, server: 'https://webdav.pcloud.com/dav' })).toBeNull();
        }
    });

    it('returns null when server is missing or not a string', () => {
        expect(connectWaitOf({ protocol: 'webdav' })).toBeNull();
        expect(connectWaitOf({ protocol: 'webdav', server: '' })).toBeNull();
        expect(connectWaitOf({ protocol: 'webdav', server: null })).toBeNull();
        expect(connectWaitOf({ protocol: 'webdav', server: 123 })).toBeNull();
        expect(connectWaitOf({})).toBeNull();
    });
});
