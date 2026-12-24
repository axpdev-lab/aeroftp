// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import { connectionManifest } from '../providers/connectionManifest';
import { connectionSecurity } from './connectionSecurity';
import { CONNECTION_SECURITY_CASES } from './connectionSecurityCases';

describe('connectionSecurity', () => {
    it.each(CONNECTION_SECURITY_CASES)('$name', ({ source, says }) => {
        const answer = connectionSecurity(source);
        expect(answer?.level === 'secure' ? answer.protocol : answer?.level).toBe(says);
    });

    // A protocol added later has to be placed here on purpose.
    it('has a case for every protocol of the manifest', () => {
        const tested = new Set(CONNECTION_SECURITY_CASES.map(c => c.source.protocol));
        expect(connectionManifest.protocols.map(p => p.token).filter(token => !tested.has(token))).toEqual([]);
    });

    it('says why a connection is not encrypted', () => {
        const title = (source: Parameters<typeof connectionSecurity>[0]) => {
            const answer = connectionSecurity(source);
            return answer && 'titleKey' in answer ? answer.titleKey : undefined;
        };
        expect(title({ protocol: 'webdav', server: 'http://dav.example.test' })).toBe('statusBar.insecureConnectionUnencrypted');
        expect(title({ protocol: 's3', options: { endpoint: 'http://s3.example.test' } })).toBe('settings.importSecurityPlainHttp');
        expect(title({ protocol: 'swift', server: 'https://keystone.example.test', options: { allowCleartextStorage: true } }))
            .toBe('settings.importSecurityCleartextStorage');
        expect(title({ protocol: 'ftp', server: 'x', options: { tlsMode: 'explicit_if_available' } }))
            .toBe('protocol.encryptionExplicitIfAvailable');
    });
});
