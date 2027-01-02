// SPDX-License-Identifier: GPL-3.0-or-later
import { readdirSync, readFileSync } from 'node:fs';
import { expect, it } from 'vitest';

const DIR = 'src/i18n/locales';
type Node = { [key: string]: string | Node };
const flat = (node: Node, prefix = ''): [string, string][] => Object.entries(node).flatMap(([key, value]) =>
    typeof value === 'string' ? [[prefix + key, value] as [string, string]] : flat(value, `${prefix}${key}.`));
const locales = new Map(readdirSync(DIR).filter(file => file.endsWith('.json')).map(file => [
    file.slice(0, -5),
    new Map(flat(JSON.parse(readFileSync(`${DIR}/${file}`, 'utf8')).translations)),
]));

// One language per script, or the languages of one script under its name: a
// phrase in Latin letters that is the same in three scripts was never
// translated. Texts that quote names and code stay as they are.
const SCRIPTS = Object.entries({
    cyrillic: ['bg', 'mk', 'ru', 'sr', 'uk'],
    armenian: ['hy'], bengali: ['bn'], devanagari: ['hi'], georgian: ['ka'], greek: ['el'],
    chinese: ['zh'], japanese: ['ja'], khmer: ['km'], korean: ['ko'], thai: ['th'],
});
const NOT_TO_TRANSLATE = new Set([
    'introHub.cryptBadge.rclone',
    'settings.templateTextareaPlaceholder',
    'siteCommand.placeholder',
]);

const latin = (text: string) => {
    const words = text.replace(/\{\w+\}/g, '');
    return /[^\x00-\x7F…]/.test(words) ? '' : words;
};
/** Two words, or one with a sentence mark, in Latin letters alone. */
const isPhrase = (text: string) => /[A-Za-z]{3,}(?:\W+(?:\w+\W+)*[A-Za-z]{3,}|\\?[!?])/.test(latin(text));
/** The English of today is often a name ("Google Drive"): a word in small letters or a sentence mark tells a phrase. */
const isEnglishPhrase = (text: string) => /[A-Za-z]{3,}(?: (?:\S+ )*[a-z]{3,}|\\?[!?])/.test(latin(text));

it('a phrase of one word is told from a name', () => {
    for (const phrase of ['Copied!', 'Copied\\!', 'Remove?', 'Link copied']) {
        expect([phrase, isPhrase(phrase), isEnglishPhrase(phrase)]).toEqual([phrase, true, true]);
    }
    for (const name of ['Dropbox', 'Google Drive', 'MEGA S4']) expect([name, isEnglishPhrase(name)]).toEqual([name, false]);
});

it('no phrase is the same in languages of three scripts', () => {
    const left = [...locales.get('en')!].flatMap(([key, now]) => {
        if (NOT_TO_TRANSLATE.has(key)) return [];
        const seen = new Map<string, Set<string>>();
        for (const [script, languages] of SCRIPTS) {
            for (const language of languages) {
                const text = locales.get(language)!.get(key) ?? '';
                seen.set(text, (seen.get(text) ?? new Set()).add(script));
            }
        }
        return [...seen]
            .filter(([text, scripts]) => scripts.size >= 3 && (text === now ? isEnglishPhrase(text) : isPhrase(text)))
            .map(([text, scripts]) => `${key}: "${text}" in ${[...scripts].join(', ')}`);
    });
    expect(left).toEqual([]);
});
