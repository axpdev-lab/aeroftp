// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import { connectLogHost } from './connectLogHost';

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
