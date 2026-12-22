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
    it('Neon names its program', () => {
        expect(getProviderById('neon-s3')?.sponsorProgram).toBe('Neon Open Source Program');
    });

    it('is disclosed whether or not the direct-contact line is shown', () => {
        // contactVerified comes and goes on its own (see neon-s3 in the
        // registry), so neither line may be gated on the other.
        const code = withoutComments(screenSource).replace(/\s+/g, ' ');
        expect(code).toContain('{disclaimerProvider?.sponsorProgram && ( <p');
        expect(code).toContain('{isContact && ( <p');
        const isContact = code.match(/const isContact = ([^;]+);/)?.[1];
        expect(isContact).toContain('contactVerified');
        expect(isContact).not.toContain('sponsorProgram');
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
        // Native separators on both sides, so the list also matches on Windows.
        expect(readers.sort()).toEqual([
            join('src', 'components', 'ConnectionScreen.tsx'),
            join('src', 'providers', 'registry.ts'),
            join('src', 'providers', 'types.ts'),
        ]);
        expect(PROVIDERS.filter((p) => p.sponsorProgram).map((p) => p.id)).toEqual(['neon-s3']);
    });
});
