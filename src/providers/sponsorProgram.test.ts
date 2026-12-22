// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { readdirSync, readFileSync, statSync } from 'node:fs';
import { join } from 'node:path';
import { describe, expect, it } from 'vitest';
import { getProviderById, PROVIDERS } from './index';
import screenSource from '../components/ConnectionScreen.tsx?raw';
import en from '../i18n/locales/en.json';
import { withoutComments } from '../utils/jsxTag';

// A sponsorship is disclosed, never rewarded: the program is named under the
// provider's own connection form and nowhere else.

describe('a provider that sponsors AeroFTP', () => {
    it('Neon names its program and keeps the direct-contact line', () => {
        const neon = getProviderById('neon-s3');
        expect(neon?.sponsorProgram).toBe('Neon Open Source Program');
        expect(neon?.contactVerified).toBe(true);
    });

    it('is shown under the form, between the independence and contact lines', () => {
        const code = withoutComments(screenSource);
        const independence = code.indexOf("t('protocol.independentProject'");
        const sponsor = code.indexOf("t('protocol.sponsorProgram'");
        const contact = code.indexOf("t('protocol.directContact'");
        expect(independence).toBeGreaterThan(-1);
        expect(sponsor).toBeGreaterThan(independence);
        expect(contact).toBeGreaterThan(sponsor);
        expect(en.translations.protocol.sponsorProgram).toContain('{program}');
    });

    it('drives nothing else: no ordering, search, badge or default reads it', () => {
        const readers: string[] = [];
        const walk = (dir: string) => {
            for (const name of readdirSync(dir)) {
                const path = join(dir, name);
                if (statSync(path).isDirectory()) walk(path);
                else if (/\.(ts|tsx)$/.test(name) && !/\.test\.tsx?$/.test(name)
                    && readFileSync(path, 'utf8').includes('sponsorProgram')) readers.push(path);
            }
        };
        walk('src');
        expect(readers.sort()).toEqual([
            'src/components/ConnectionScreen.tsx',
            'src/providers/registry.ts',
            'src/providers/types.ts',
        ]);
        expect(PROVIDERS.filter((p) => p.sponsorProgram).map((p) => p.id)).toEqual(['neon-s3']);
    });
});
