// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { readdirSync, readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, expect, it } from 'vitest';

const LOCALES_DIR = resolve(process.cwd(), 'src/i18n/locales');
const locales = readdirSync(LOCALES_DIR).filter((file) => file.endsWith('.json')).map((file) => file.slice(0, -5));
const editTexts = (locale: string): Record<string, string> =>
    JSON.parse(readFileSync(resolve(LOCALES_DIR, `${locale}.json`), 'utf8')).translations.preview.image.edit;

// The script each of these languages is written in. A value with none of it is
// a transliteration, which the diacritics gate skips by design.
const SCRIPTS: Record<string, RegExp> = {
    bg: /\p{Script=Cyrillic}/u, mk: /\p{Script=Cyrillic}/u, ru: /\p{Script=Cyrillic}/u,
    sr: /\p{Script=Cyrillic}/u, uk: /\p{Script=Cyrillic}/u, el: /\p{Script=Greek}/u,
    hy: /\p{Script=Armenian}/u, ka: /\p{Script=Georgian}/u, hi: /\p{Script=Devanagari}/u,
    bn: /\p{Script=Bengali}/u, th: /\p{Script=Thai}/u, km: /\p{Script=Khmer}/u,
    ja: /[\p{Script=Hiragana}\p{Script=Katakana}\p{Script=Han}]/u, zh: /\p{Script=Han}/u, ko: /\p{Script=Hangul}/u,
};
const COMPRESSION_KEYS = ['lossless', 'lossy', 'losslessHint', 'lossyHint', 'formatLosslessNote', 'formatLossyNote', 'webpLimit', 'reencodeWarnNote', 'oneFrameNote', 'oneFrameAck', 'replaceFormatNote'];

describe('image save dialog texts', () => {
    it.each(locales)('%s: the WebP limit names the lossless button as it is labelled', (locale) => {
        const texts = editTexts(locale);
        expect(texts.webpLimit).toContain(texts.lossless);
    });

    it.each(Object.keys(SCRIPTS))('%s: the compression texts are written in their own script', (locale) => {
        const texts = editTexts(locale);
        expect(COMPRESSION_KEYS.filter((key) => !SCRIPTS[locale].test(texts[key]))).toEqual([]);
    });

    // Keeping a lossy format re-encodes too: only a lossless one avoids the loss.
    it.each(locales)('%s: the conversion warning points to a lossless format', (locale) => {
        expect(editTexts(locale).reencodeWarnNote).toContain('PNG');
    });

    // Values no gate notices when they lose their accents or their script again.
    it.each([
        ['uk', 'settings.importChooseFile', 'Виберіть файл .aeroftp...'],
        ['de', 'preview.image.edit.formatLosslessNote', 'verändern'],
        ['fr', 'preview.image.edit.losslessHint', 'Réversible'],
        ['fr', 'preview.image.edit.losslessHint', 'préservés'],
        ['cs', 'preview.image.edit.lossless', 'Bezztrátový'],
        ['vi', 'preview.image.edit.reencodeWarnNote', 'sang một định dạng mất dữ liệu khác'],
        ['th', 'preview.image.edit.reencodeWarnNote', 'เป็นรูปแบบสูญเสียอีกรูปแบบหนึ่ง'],
        ['el', 'preview.image.edit.formatLossyNote', 'ακόμη και όταν οι επεξεργασίες είναι χωρίς απώλειες'],
    ])('%s: %s keeps "%s"', (locale, key, text) => {
        const all = JSON.parse(readFileSync(resolve(LOCALES_DIR, `${locale}.json`), 'utf8')).translations;
        expect(key.split('.').reduce((node, part) => node[part], all)).toContain(text);
    });
});
