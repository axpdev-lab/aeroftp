// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import { PROVIDER_PRESETS } from '../../types/ai';
import { MARKETPLACE_PROVIDERS } from './providerMarketplaceData';

describe('AI provider marketplace cards', () => {
    it('states nothing that expires with a model: no versions, sizes, counts or price rankings', () => {
        for (const { type, description, highlight = '' } of MARKETPLACE_PROVIDERS) {
            const text = `${description} ${highlight}`.replace('100% private', 'private');
            expect(text, type).not.toMatch(/\d/);
            expect(text, type).not.toMatch(/cheapest|fastest|flagship|most capable/i);
        }
    });

    it('offers exactly the providers that have a preset to add', () => {
        expect(MARKETPLACE_PROVIDERS.map(p => p.type).sort()).toEqual(PROVIDER_PRESETS.map(p => p.type).sort());
    });
});
