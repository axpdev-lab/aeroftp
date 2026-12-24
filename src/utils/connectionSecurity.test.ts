// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { readdirSync, readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';
import { connectionManifest } from '../providers/connectionManifest';
import { providerSupportsCryptOverlay } from '../types';
import { CERT_OPTION_PROTOCOLS, connectionSecurity } from './connectionSecurity';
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

    // Read from the backends: one that starts to read the option, or stops,
    // has to be placed here on purpose.
    it('knows every backend that reads the certificate option', () => {
        const providers = 'src-tauri/src/providers';
        const readers = readdirSync(providers, { recursive: true, encoding: 'utf8' })
            .filter(file => file.endsWith('.rs'))
            .flatMap(file => {
                const code = readFileSync(`${providers}/${file}`, 'utf8');
                return [...code.matchAll(/\.get\("verify_cert"\)/g)].map(({ index }) =>
                    [...code.slice(0, index).matchAll(/^impl (\w+) \{/gm)].pop()?.[1] ?? file);
            });
        const tokens: Record<string, string[]> = {
            FtpConfig: ['ftp', 'ftps'], WebDavConfig: ['webdav'], S3Config: ['s3'], SwiftConfig: ['swift'], GitLabConfig: ['gitlab'],
        };
        expect([...readers].sort()).toEqual(Object.keys(tokens).sort());
        expect([...CERT_OPTION_PROTOCOLS].sort()).toEqual(Object.values(tokens).flat().sort());
    });

    // CodeRabbit 5051091395 on #1789: read from the backend, so a name it adds
    // is not shown as a checked certificate.
    it('knows every address whose certificate the S3 client accepts unchecked', () => {
        const code = readFileSync('src-tauri/src/providers/s3.rs', 'utf8');
        const from = code.indexOf('fn is_local_s3_endpoint(');
        const names = [...code.slice(from, code.indexOf('\n}\n', from)).matchAll(/"([^"]+)"/g)].map(([, name]) => name);
        expect(names).toContain('.local');
        for (const name of names) {
            const host = name.startsWith('.') ? `minio${name}` : name.includes(':') ? `[${name}]` : name;
            const answer = connectionSecurity({ protocol: 's3', options: { endpoint: `https://${host}:9000` } });
            expect(['warning', 'local'], host).toContain(answer?.level);
        }
    });

    it('says why a connection is not encrypted', () => {
        const title = (source: Parameters<typeof connectionSecurity>[0]) => {
            const answer = connectionSecurity(source, true);
            return answer && 'titleKey' in answer ? answer.titleKey : undefined;
        };
        expect(title({ protocol: 'webdav', server: 'http://dav.example.test' })).toBe('statusBar.insecureConnectionUnencrypted');
        expect(title({ protocol: 's3', options: { endpoint: 'http://s3.example.test' } })).toBe('settings.importSecurityPlainHttp');
        expect(title({ protocol: 'swift', server: 'https://keystone.example.test', options: { allowCleartextStorage: true } }))
            .toBe('settings.importSecurityCleartextStorage');
        expect(title({ protocol: 'ftp', server: 'x', options: { tlsMode: 'explicit_if_available' } }))
            .toBe('protocol.encryptionExplicitIfAvailable');
    });

    // FTP without TLS is in the table: it keeps its own text and gets no advice.
    it.each(CONNECTION_SECURITY_CASES)('advises an overlay only for files in clear: $name', ({ source, icon }) => {
        const title = (overlayOn: boolean) => {
            const answer = connectionSecurity(source, overlayOn);
            return answer && 'titleKey' in answer ? answer.titleKey : undefined;
        };
        const advised = title(false) === 'statusBar.filesInClear';
        expect(advised).toBe(icon === 'triangle-alert');
        if (advised) expect(providerSupportsCryptOverlay(source.protocol)).toBe(true);
        expect(title(true)).not.toBe('statusBar.filesInClear');
        if (!advised) expect(title(true)).toBe(title(false));
    });
});
