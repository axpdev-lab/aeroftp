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

// Languages that share no script: a phrase in Latin letters that is the same
// in several of them was never translated, whatever the English says today.
const APART = ['bg', 'el', 'ja', 'ko', 'mk', 'ru', 'th', 'uk', 'zh'];

/** Two words, or one with a sentence mark, in Latin letters alone. */
const isPhrase = (text: string) => {
    const words = text.replace(/\{\w+\}/g, '');
    return !/[^\x00-\x7F]/.test(words) && /[A-Za-z]{3,}(?:\W+(?:\w+\W+)*[A-Za-z]{3,}|\\?[!?])/.test(words);
};

it('no phrase is the same in languages of different scripts unless it is the English one', () => {
    const english = locales.get('en')!;
    const left = [...english].flatMap(([key, now]) => {
        const seen = new Map<string, number>();
        for (const locale of APART) {
            const text = locales.get(locale)!.get(key) ?? '';
            seen.set(text, (seen.get(text) ?? 0) + 1);
        }
        return [...seen].filter(([text, count]) => count >= 3 && text !== now && isPhrase(text))
            .map(([text, count]) => `${key}: "${text}" in ${count}`);
    });
    expect(left).toEqual([]);
});
