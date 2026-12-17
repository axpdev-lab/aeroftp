// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';

// The connection-form shape messages and the Puter catalog line shipped with
// scrambled or truncated text in some locales (Armenian "parcel", "not" mixed
// into Georgian, a Khmer hint repeating "heksadesimal", informal address in
// formal locales). These pins hold the properties every locale must keep.
const LOCALES = import.meta.glob<{ translations: Record<string, unknown> }>('./locales/*.json', {
    eager: true,
    import: 'default',
});

const get = (obj: unknown, path: string): unknown =>
    path.split('.').reduce<unknown>((acc, part) => (acc && typeof acc === 'object' ? (acc as Record<string, unknown>)[part] : undefined), obj);

const KEYS = [
    'connection.resetEndpointToDefault',
    'connection.fieldPatternInvalid',
    'connection.fieldExpectsEmail',
    'connection.fieldNotEmail',
    'connection.fieldAwsAccessKeyId',
    'connection.fieldR2AccountId',
    'connection.puterUsernameIsEmail',
    'protocol.discoverPuter',
];

const entries = Object.entries(LOCALES)
    .map(([path, mod]) => [path.replace(/^.*\/(\w+)\.json$/, '$1'), mod.translations] as const)
    .filter(([lang]) => lang !== 'en');

/** Locales written in a non-Latin script: Latin words there are only the literal tokens below. */
const NON_LATIN = new Set(['bg', 'bn', 'el', 'hi', 'hy', 'ja', 'ka', 'km', 'ko', 'mk', 'ru', 'sr', 'th', 'uk', 'zh']);
const LITERAL_TOKENS = /\b(AeroFTP|AWS|AKIA|ASIA|Cloudflare|Puter|WebDAV|MB|ID|access|key|Settings|Account|Username)\b/g;
/** Greek UI text writes "email" and "cloud" in Latin script throughout el.json; that is house usage, not a stray word. */
const LOCALE_TOKENS: Record<string, RegExp> = { el: /\b(email|cloud)\b/g };

/** Locales whose files address the user formally, with the informal forms that must not appear. */
const INFORMAL: Record<string, RegExp> = {
    de: /\b(du|dein\w*|dich|dir)\b/i,
    cs: /\b(tvé|tvůj|tvoje|tvého|tvá)\b/i,
    cy: /\bdy\b/i,
    hu: /\b(fiókod|felhasználóneved|írd|add meg)\b/i,
    et: /\b(sinu|kasuta)\b/i,
    ro: /\b(tău|ta|folosește)\b/i,
    nl: /\b(je|jouw)\b/i,
};

describe('connection shape messages in every locale', () => {
    it('are present, trimmed, free of soft hyphens and placeholders', () => {
        for (const [lang, t] of entries) {
            for (const key of KEYS) {
                const value = get(t, key);
                expect(typeof value, `${lang} ${key}`).toBe('string');
                const s = value as string;
                expect(s, `${lang} ${key}`).toBe(s.trim());
                expect(s, `${lang} ${key}`).not.toMatch(/­|—|NEEDS TRANSLATION/);
            }
        }
    });

    it('keep the facts: 20 characters with AKIA/ASIA, 32 characters for Cloudflare, the Puter settings path', () => {
        for (const [lang, t] of entries) {
            const aws = get(t, 'connection.fieldAwsAccessKeyId') as string;
            expect(aws, lang).toMatch(/AKIA/);
            expect(aws, lang).toMatch(/ASIA/);
            expect(aws, lang).toMatch(/20/);
            const r2 = get(t, 'connection.fieldR2AccountId') as string;
            expect(r2, lang).toMatch(/32/);
            expect(r2.split(/\s+/).length, `${lang}: the hint is a sentence, not a bare label`).toBeGreaterThan(2);
            expect(get(t, 'connection.puterUsernameIsEmail') as string, lang).toContain('(Settings > Account > Username)');
            expect(get(t, 'protocol.discoverPuter') as string, lang).toMatch(/200/);
        }
    });

    it('carry no stray English words in non-Latin-script locales', () => {
        for (const [lang, t] of entries) {
            if (!NON_LATIN.has(lang)) continue;
            for (const key of KEYS) {
                const rest = (get(t, key) as string).replace(LITERAL_TOKENS, '').replace(LOCALE_TOKENS[lang] ?? /$^/g, '');
                expect(rest, `${lang} ${key}`).not.toMatch(/[A-Za-z]{3,}/);
            }
        }
    });

    it('do not repeat a word back to back', () => {
        for (const [lang, t] of entries) {
            for (const key of KEYS) {
                expect(get(t, key) as string, `${lang} ${key}`).not.toMatch(/(^|\s)(\S{3,})\s+\2(\s|$)/u);
            }
        }
    });

    it('use the formal address in the locales whose files are formal', () => {
        for (const [lang, t] of entries) {
            const informal = INFORMAL[lang];
            if (!informal) continue;
            for (const key of KEYS) {
                expect(get(t, key) as string, `${lang} ${key}`).not.toMatch(informal);
            }
        }
    });

    it('say "nome de usuário" in Brazilian Portuguese, never "utilizador"', () => {
        const pt = entries.find(([lang]) => lang === 'pt')?.[1];
        for (const key of KEYS) expect(get(pt, key) as string, key).not.toMatch(/utilizador/i);
    });
});
