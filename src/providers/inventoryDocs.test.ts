// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import inventoryRaw from '../../docs/PROVIDER-INVENTORY.json?raw';
import readmeRaw from '../../README.md?raw';
import protocolFeaturesRaw from '../../docs/PROTOCOL-FEATURES.md?raw';
import providersDocRaw from '../../docs/PROVIDERS.md?raw';
import threatModelRaw from '../../docs/THREAT-MODEL.md?raw';
import { getAllProviders } from './registry';
import metainfoRaw from '../../app.aeroftp.AeroFTP.metainfo.xml?raw';

// Every "how many providers / presets / connection methods" figure the project
// publishes in prose must equal the generated `docs/PROVIDER-INVENTORY.json`
// (scripts/gen-provider-inventory.ts). The prose used to drift from the
// inventory silently; this test fails when it does.
describe('published figures match docs/PROVIDER-INVENTORY.json', () => {
    const inventory = JSON.parse(inventoryRaw) as {
        counts: { presets: number; providers: number; connection_methods: number };
        presets_by_category: Record<string, string[]>;
    };
    const presets = inventory.counts.presets;
    const providers = inventory.counts.providers;
    const methods = inventory.counts.connection_methods;

    it('README quotes the inventory counts', () => {
        expect(readmeRaw).toContain(`**Pre-configured presets (${presets}):**`);
        expect(readmeRaw).toContain(`<sub>${providers} providers, ${methods} connection methods.`);
        // The heading counts a backend for each provider, plus what no company
        // runs: FTP (with FTPS), SFTP, SCP, WebDAV, S3 and MTP.
        expect(readmeRaw).toContain(`${providers + 6} storage backends, ${methods} connection methods`);
    });

    it('docs/PROTOCOL-FEATURES.md quotes the preset count', () => {
        expect(protocolFeaturesRaw).toContain(`**${presets} pre-configured presets**`);
    });

    // Names the prose writes differently from the preset's own name.
    const PROSE_NAMES: Record<string, string> = {
        'Amazon S3': 'amazon-s3',
        'Backblaze B2 S3': 'backblaze',
        'MEGA S4': 'mega-s4',
        'FileLu S5': 'filelu-s3',
        'Filen Desktop S3': 'filen-desktop-s3',
        Quotaless: 'quotaless-s3',
        'Alibaba OSS': 'alibaba-oss',
        'Tencent COS': 'tencent-cos',
        GMX: 'gmx-webdav',
        'mail.com': 'mailcom-webdav',
        'Dosya WebDAV': 'dosya-webdav',
        'Koofr WebDAV': 'koofr',
        'Yandex Disk WebDAV': 'yandexdisk-webdav',
        'OpenDrive WebDAV': 'opendrive-webdav',
        'pCloud WebDAV': 'pcloud-webdav',
        '4shared WebDAV': '4shared-webdav',
        'MEGAcmd WebDAV': 'megacmd-webdav',
        'Filen Desktop WebDAV': 'filen-desktop-webdav',
        'Dosya SFTP': 'dosya-sftp',
    };
    /** The preset ids a list of the prose names; a name of no preset stays as written. */
    const presetsNamed = (prose: string, opening: string, category: string): string[] => {
        const line = prose.split('\n').find(l => l.includes('pre-configured presets**')) ?? '';
        const names = line.split(opening)[1]?.split(')')[0].split(', ') ?? [];
        return names.map(name => PROSE_NAMES[name]
            ?? getAllProviders().find(p => p.name === name && p.category === category)?.id
            ?? name).sort();
    };

    it.each([
        ['s3', 'S3-compatible ('],
        ['webdav', 'WebDAV-compatible ('],
        ['ftp', 'FTP, FTPS and SFTP ('],
    ])('docs/PROTOCOL-FEATURES.md names every %s preset and no other', (category, opening) => {
        expect(presetsNamed(protocolFeaturesRaw, opening, category)).toEqual([...inventory.presets_by_category[category]].sort());
    });

    it('a wrong, foreign or repeated name in that list is not the inventory', () => {
        const s3 = [...inventory.presets_by_category.s3].sort();
        for (const wrong of ['Not A Provider', 'CloudMe', 'Wasabi']) {
            const prose = protocolFeaturesRaw.replace('Akamai Cloud Object Storage', wrong);
            expect(prose, wrong).not.toBe(protocolFeaturesRaw);
            expect(presetsNamed(prose, 'S3-compatible (', 's3'), wrong).not.toEqual(s3);
        }
    });

    it('docs/PROVIDERS.md quotes the providers caption', () => {
        expect(providersDocRaw).toContain(`<sub>${providers} providers, ${methods} connection methods.`);
    });

    it('docs/THREAT-MODEL.md quotes the provider count', () => {
        expect(threatModelRaw).toContain(`${providers} providers in \`docs/PROVIDER-INVENTORY.json\``);
    });

    it('the AppStream metainfo quotes the preset count', () => {
        expect(metainfoRaw).toContain(`${presets} presets, one app.`);
    });
});
