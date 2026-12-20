// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, it, expect } from 'vitest';
import { PROVIDERS, getProviderById, resolveProfileS3Location } from './registry';
import { connectionManifest } from './connectionManifest';

// STRG publishes two regions, each on its own endpoint host,
// https://s3.<region>.strg.net (the strg.com mirror answers the same).
const REGIONS = ['eu-central-1', 'us-east-1'];

function strgRegionCodes(): string[] {
    const preset = PROVIDERS.find(p => p.id === 'strg');
    const region = preset?.fields.find(f => f.key === 'region');
    return (region?.options ?? []).map(o => o.value);
}

describe('STRG regions', () => {
    it('offers the two published regions and nothing else', () => {
        expect([...strgRegionCodes()].sort()).toEqual([...REGIONS].sort());
    });

    it('lists eu-central-1 first, because it is the default', () => {
        expect(strgRegionCodes()[0]).toBe('eu-central-1');
        expect(connectionManifest.presets.find(p => p.id === 'strg')?.firstRegion).toBe('eu-central-1');
        expect(getProviderById('strg')?.defaults?.region).toBe('eu-central-1');
    });

    it('builds the endpoint from every region code, path-style', () => {
        const preset = getProviderById('strg')!;
        expect(preset.defaults?.pathStyle).toBe(true);
        for (const code of REGIONS) {
            expect(resolveProfileS3Location('strg', { region: code }, '')).toEqual({
                endpoint: `https://s3.${code}.strg.net`,
                region: code,
                signingRegion: code,
            });
        }
    });
});
