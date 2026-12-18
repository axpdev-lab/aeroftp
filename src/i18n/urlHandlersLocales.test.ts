// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { readdirSync, readFileSync } from 'fs';
import { join } from 'path';
import { describe, expect, it } from 'vitest';

const LOCALES_DIR = join(__dirname, 'locales');

type Tree = { [key: string]: string | Tree };
const load = (code: string): Tree =>
    (JSON.parse(readFileSync(join(LOCALES_DIR, `${code}.json`), 'utf8')) as { translations: Tree }).translations;
const urlHandlers = (code: string) => load(code).urlHandlers as Record<string, string>;

describe('urlHandlers locale strings', () => {
    it('et: makeDefault matches the existing Estonian file association label', () => {
        const et = load('et');
        expect(urlHandlers('et').makeDefault).toBe('Määra vaikimisi');
        expect(urlHandlers('et').makeDefault).toBe((et.settings as Record<string, string>).fileAssociationMakeDefault);
    });

    it('fi: title is spelled Protokollalinkit', () => {
        expect(urlHandlers('fi').title).toBe('Protokollalinkit');
    });

    it('hi: insecure says the connection may be unencrypted, not that it cannot be encrypted', () => {
        const insecure = urlHandlers('hi').insecure;
        expect(insecure).toBe('यह कनेक्शन संभवतः एन्क्रिप्टेड नहीं है');
        // "संभवतः" (possibly) carries the uncertainty; "नहीं हो सकता"
        // (cannot be) would claim encryption is impossible.
        expect(insecure).toContain('संभवतः');
        expect(insecure).not.toContain('नहीं हो सकता');
    });

    it('nl: title is spelled Protocollinks', () => {
        expect(urlHandlers('nl').title).toBe('Protocollinks');
    });

    it('pt: title uses "Links", like the controls below it', () => {
        expect(urlHandlers('pt').title).toBe('Links de protocolo');
        expect(urlHandlers('pt').enabled).toContain('links');
    });

    it('every locale has a translated enableFirst hint that names its own Accept links label, with no em dash', () => {
        const codes = readdirSync(LOCALES_DIR).filter(f => f.endsWith('.json')).map(f => f.replace(/\.json$/, ''));
        expect(codes).toHaveLength(47);
        const english = urlHandlers('en').enableFirst;
        for (const code of codes) {
            const strings = urlHandlers(code);
            expect(strings.enableFirst, code).toBeTruthy();
            expect(strings.enableFirst, code).toContain(strings.enabled);
            expect(strings.enableFirst, code).toContain('AeroFTP');
            expect(strings.enableFirst, code).not.toContain(String.fromCharCode(0x2014));
            if (code !== 'en') expect(strings.enableFirst, code).not.toBe(english);
        }
    });
});
