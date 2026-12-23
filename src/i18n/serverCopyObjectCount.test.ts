// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';

const LOCALES = import.meta.glob<{ translations: Record<string, Record<string, string>> }>('./locales/*.json', {
    eager: true,
    import: 'default',
});
const entries = Object.entries(LOCALES)
    .map(([path, mod]) => [path.replace(/^.*\/(\w+)\.json$/, '$1'), mod.translations] as const);

const render = (template: string, done: number, total: number) =>
    template.replace('{done}', String(done)).replace('{total}', String(total));

/**
 * CodeRabbit on #1752: a server copy's object count read "0/1 obiecte" in
 * Romanian, and the fixed noun after the numbers was wrong for most counts in
 * every language whose noun follows the number (ru, sk, sl, sr, cs, pl, ...).
 * The noun is a label in front of the fraction, so the words read the same
 * for 1, 2 and 20 objects, and nothing but the fraction follows the label.
 */
describe('the server copy object count', () => {
    it('has 47 locales to check', () => {
        expect(entries).toHaveLength(47);
    });

    describe.each(entries)('%s', (_lang, translations) => {
        it.each([1, 2, 20])('labels the card count before the numbers, for a total of %i', (total) => {
            const template = translations.transfer.serverCopyObjectsProgress;
            expect(template).toMatch(/^[^{}\d]+[:：]\s?\{done\}\/\{total\}$/);
            const text = render(template, 1, total);
            expect(text.endsWith(`1/${total}`)).toBe(true);
            expect(text.slice(0, -`1/${total}`.length)).toBe(template.slice(0, -'{done}/{total}'.length));
        });

        it.each([1, 2, 20])('labels the Activity Log count before the numbers, for a total of %i', (total) => {
            const template = translations.activity.servercopy_progress;
            // A label and a colon in front of the fraction, and only a closing
            // parenthesis or the end after it.
            expect(template).toMatch(/[^\s\d{}]\s?[:：]\s?\{done\}\/\{total\}[)）]?$/);
            expect(render(template, 1, total)).toMatch(new RegExp(`[:：]\\s?1/${total}[)）]?$`));
        });
    });
});

/**
 * CodeRabbit on #1752: a name opened with a low quotation mark was closed with
 * a straight one in Polish, Macedonian and Lithuanian.
 */
describe('a low quotation mark is closed by a curly one', () => {
    const unpaired = (node: unknown, path = ''): string[] =>
        typeof node === 'string'
            ? [...node.matchAll(/„[^„“”"]*(.?)/gu)].some((match) => !['“', '”'].includes(match[1])) ? [path] : []
            : Object.entries(node ?? {}).flatMap(([key, value]) => unpaired(value, `${path}.${key}`));

    it('finds an unpaired mark', () => {
        expect(unpaired({ a: 'x „y" z', b: 'x „y” z', c: 'x „y“ z', d: 'x „y' })).toEqual(['.a', '.d']);
    });

    it.each(entries)('%s', (_lang, translations) => {
        expect(unpaired(translations)).toEqual([]);
    });
});
