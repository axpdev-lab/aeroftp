// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, it, expect } from 'vitest';
import { PROVIDERS, getProviderById, resolveProfileS3Location } from './registry';
import { connectionManifest } from './connectionManifest';

// Telnyx publishes six regions, each on its own endpoint host,
// https://<region>.telnyxcloudstorage.com; the free tier covers the US ones.
const REGIONS = ['us-central-1', 'us-east-1', 'us-west-1', 'eu-central-1', 'ap-southeast-1', 'ca-central-1'];

function telnyxRegionCodes(): string[] {
    const preset = PROVIDERS.find(p => p.id === 'telnyx');
    const region = preset?.fields.find(f => f.key === 'region');
    return (region?.options ?? []).map(o => o.value);
}

describe('Telnyx Cloud Storage regions', () => {
    it('offers the six published regions and nothing else', () => {
        expect([...telnyxRegionCodes()].sort()).toEqual([...REGIONS].sort());
    });

    it('lists us-central-1 first, because it is the default', () => {
        expect(telnyxRegionCodes()[0]).toBe('us-central-1');
        expect(connectionManifest.presets.find(p => p.id === 'telnyx')?.firstRegion).toBe('us-central-1');
        expect(getProviderById('telnyx')?.defaults?.region).toBe('us-central-1');
    });

    it('builds the endpoint from every region code, path-style', () => {
        const preset = getProviderById('telnyx')!;
        expect(preset.defaults?.pathStyle).toBe(true);
        for (const code of REGIONS) {
            expect(resolveProfileS3Location('telnyx', { region: code }, '')).toEqual({
                endpoint: `https://${code}.telnyxcloudstorage.com`,
                region: code,
                signingRegion: code,
            });
        }
    });
});
