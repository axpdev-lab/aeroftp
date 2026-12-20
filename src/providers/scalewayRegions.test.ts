// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, it, expect } from 'vitest';
import { PROVIDERS, getProviderById, resolveProfileS3Location } from './registry';
import { connectionManifest } from './connectionManifest';

// Scaleway publishes four regions, each on its own endpoint host,
// https://s3.<region>.scw.cloud.
const REGIONS = ['fr-par', 'nl-ams', 'pl-waw', 'it-mil'];

function scalewayRegionCodes(): string[] {
    const preset = PROVIDERS.find(p => p.id === 'scaleway');
    const region = preset?.fields.find(f => f.key === 'region');
    return (region?.options ?? []).map(o => o.value);
}

describe('Scaleway Object Storage regions', () => {
    it('offers the four published regions and nothing else', () => {
        expect([...scalewayRegionCodes()].sort()).toEqual([...REGIONS].sort());
    });

    it('lists fr-par first, because it is the default', () => {
        expect(scalewayRegionCodes()[0]).toBe('fr-par');
        expect(connectionManifest.presets.find(p => p.id === 'scaleway')?.firstRegion).toBe('fr-par');
        expect(getProviderById('scaleway')?.defaults?.region).toBe('fr-par');
    });

    it('builds the endpoint from every region code, path-style', () => {
        const preset = getProviderById('scaleway')!;
        expect(preset.defaults?.pathStyle).toBe(true);
        for (const code of REGIONS) {
            expect(resolveProfileS3Location('scaleway', { region: code }, '')).toEqual({
                endpoint: `https://s3.${code}.scw.cloud`,
                region: code,
                signingRegion: code,
            });
        }
    });
});
