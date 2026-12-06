// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import source from './ProtocolSelector.tsx?raw';
import { withoutComments } from '../utils/jsxTag';
import { getProviderById } from '../providers';
import { PROVIDERS } from '../providers/registry';
import { isEndpointCustomized, presetEndpointDefault } from '../providers/presetEndpoint';

// The S3 Advanced endpoint passes blankShowsDefault to its reset link, so a
// blank value must really display a default: a template preset (Wasabi) has
// no static defaults.endpoint, and the field used to read empty once cleared,
// with no link to restore it.
const code = withoutComments(source);

/** What the Advanced endpoint input shows for a blank value, mirroring its binding. */
const shownWhenBlank = (id: string, options: Record<string, string> = {}) => {
    const provider = getProviderById(id);
    return presetEndpointDefault(provider, { options })?.server || provider?.defaults?.endpoint || '';
};

describe('S3 Advanced endpoint shows its default while blank', () => {
    it('binds the input to the resolved preset default, the same value the reset compares against', () => {
        expect(code).toContain('value={options.endpoint || s3EndpointDefault || \'\'}');
        expect(code).toMatch(/const s3EndpointDefault = presetEndpointDefault\(providerConfig, \{ options \}\)\?\.server/);
    });

    it('a template preset (Wasabi) shows the region endpoint once cleared, and no reset is needed', () => {
        const wasabi = getProviderById('wasabi');
        expect(wasabi?.defaults?.endpoint).toBeFalsy();
        expect(wasabi?.defaults?.endpointTemplate).toBeTruthy();
        const shown = shownWhenBlank('wasabi', { region: 'eu-central-1' });
        expect(shown).toBe('https://s3.eu-central-1.wasabisys.com');
        expect(isEndpointCustomized(wasabi, { options: { region: 'eu-central-1', endpoint: '' } }, 443, true)).toBe(false);
    });

    it('a static preset shows its fixed endpoint once cleared', () => {
        const staticPreset = PROVIDERS.find((p) => p.protocol === 's3' && !p.isGeneric && p.defaults?.endpoint);
        expect(staticPreset).toBeTruthy();
        expect(shownWhenBlank(staticPreset!.id)).toBe(staticPreset!.defaults!.endpoint);
    });

    it('every S3 preset whose template needs only the region shows a non-empty default when blank', () => {
        for (const p of PROVIDERS) {
            if (p.protocol !== 's3' || p.isGeneric) continue;
            const template = p.defaults?.endpointTemplate;
            if (p.defaults?.endpoint || (template && !template.replace(/\{region\}/g, '').includes('{'))) {
                expect(shownWhenBlank(p.id), p.id).not.toBe('');
            }
        }
    });
});
