// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2027 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, it, expect } from 'vitest';
import { PROVIDERS, getProviderById, resolveProfileS3Location } from './registry';
import { connectionManifest, getConnectionPreset } from './connectionManifest';

// The 32 S3 endpoints Akamai publishes (endpoint-types page, 2026-12-18), each on
// https://<endpoint id>.linodeobjects.com. The id is not the Akamai region id:
// Frankfurt 2 is region `de-fra-2` and endpoint `de-fra-1`.
const OPEN_TO_NEW_CUSTOMERS = [
    'us-iad-18', 'us-ord-10', 'us-lax-4', 'us-sea-1', 'br-gru-1', 'de-fra-1', 'gb-lon-1', 'fr-par-1',
    'in-maa-5', 'id-cgk-1', 'jp-osa-3', 'jp-tyo-1', 'sg-sin-1',
];
const LIMITED = [
    'fr-par-13', 'eu-central-1', 'it-mil-1', 'es-mad-1', 'nl-ams-1', 'se-sto-1', 'us-sea-9', 'us-ord-1',
    'us-lax-1', 'us-iad-1', 'us-iad-10', 'us-mia-1', 'us-east-1', 'us-southeast-1', 'in-maa-1', 'jp-osa-1',
    'in-bom-1', 'ap-south-1', 'au-mel-1',
];

const regionField = () => PROVIDERS.find(p => p.id === 'linode-object-storage')?.fields.find(f => f.key === 'region');
const codes = (): string[] => (regionField()?.options ?? []).map(o => o.value);

describe('Akamai Cloud Object Storage endpoints', () => {
    it('offers the 32 published endpoints and nothing else, the ones open to new customers first', () => {
        expect(codes()).toHaveLength(32);
        expect([...codes().slice(0, OPEN_TO_NEW_CUSTOMERS.length)].sort()).toEqual([...OPEN_TO_NEW_CUSTOMERS].sort());
        expect([...codes().slice(OPEN_TO_NEW_CUSTOMERS.length)].sort()).toEqual([...LIMITED].sort());
    });

    it('names each endpoint id in its label, so two endpoints of one city can be told apart', () => {
        for (const option of regionField()?.options ?? []) expect(option.label).toContain(option.value);
    });

    it('lists the default first', () => {
        expect(codes()[0]).toBe('us-iad-18');
        expect(connectionManifest.presets.find(p => p.id === 'linode-object-storage')?.firstRegion).toBe('us-iad-18');
    });

    it('builds the endpoint from every id and signs with it, path-style', () => {
        expect(getProviderById('linode-object-storage')?.defaults?.pathStyle).toBe(true);
        for (const code of [...OPEN_TO_NEW_CUSTOMERS, ...LIMITED]) {
            expect(resolveProfileS3Location('linode-object-storage', { region: code }, '')).toEqual({
                endpoint: `https://${code}.linodeobjects.com`,
                region: code,
                signingRegion: code,
            });
        }
    });

    it('answers to the names people know it by', () => {
        for (const alias of ['akamai', 'akamai-cloud', 'akamai-object-storage', 'linode']) {
            expect(getConnectionPreset(alias)?.id, alias).toBe('linode-object-storage');
        }
    });
});
