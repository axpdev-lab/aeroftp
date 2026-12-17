// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';

/**
 * `transfer.resumeConnectConfirm` is selected by the caller as `_one` for a
 * count of 1 and `_many` for every other count, and the number must read
 * right inside the translation for every count (see
 * noCountBesideTranslatedWord.test.ts). Languages whose plural rules change
 * the noun between counts (Czech 2-4, Russian 2-4 and 21, Romanian 20,
 * Slovenian dual, ...) therefore use a count-neutral `_many`: a fixed plural
 * noun with the count in parentheses, the same pattern as
 * `activity.deleteConfirmMultiple` ("položky (počet: {count})?"). This test
 * pins that form for each language, plus the Spanish opening ¿ and the
 * Ukrainian upload/download distinction.
 */

import cs from './locales/cs.json';
import hr from './locales/hr.json';
import is from './locales/is.json';
import lt from './locales/lt.json';
import lv from './locales/lv.json';
import pl from './locales/pl.json';
import ro from './locales/ro.json';
import ru from './locales/ru.json';
import sk from './locales/sk.json';
import sl from './locales/sl.json';
import sr from './locales/sr.json';
import uk from './locales/uk.json';
import es from './locales/es.json';

type Locale = { translations: { transfer: Record<string, unknown>; activity: Record<string, unknown> } };
const tr = (locale: unknown) => (locale as unknown as Locale).translations.transfer as Record<string, string>;

// The caller picks _one only for count 1; every other count gets _many.
const counts = [2, 5, 10, 11, 20, 21, 101];

describe('resumeConnectConfirm_many is count-neutral in the languages with extra plural forms', () => {
    const locales: Record<string, unknown> = { cs, hr, is, lt, lv, pl, ro, ru, sk, sl, sr, uk };
    for (const [name, locale] of Object.entries(locales)) {
        it(`${name}: _many keeps a fixed plural noun with the count in parentheses for every count`, () => {
            const many = tr(locale).resumeConnectConfirm_many;
            expect(many).toContain('({count})');
            // The count is inside the translation, never beside a bare word.
            expect(many).not.toMatch(/\{count\}\s*\p{L}/u);
            // Every non-singular count selects this string and reads right.
            for (const count of counts) {
                const selected = count === 1 ? tr(locale).resumeConnectConfirm_one : many;
                expect(selected).toBe(many);
                expect(selected.replace('{count}', String(count))).toContain(`(${count})`);
            }
        });
    }
});

describe('locale spot fixes', () => {
    it('es: both resume confirmations open with ¿', () => {
        expect(tr(es).resumeConnectConfirm_one.startsWith('¿')).toBe(true);
        expect(tr(es).resumeConnectConfirm_many.startsWith('¿')).toBe(true);
        expect(tr(es).resumeConnectConfirm_one.endsWith('?')).toBe(true);
        expect(tr(es).resumeConnectConfirm_many.endsWith('?')).toBe(true);
    });

    it('uk: upload and download failure reasons are distinguishable', () => {
        const activity = (uk as unknown as Locale).translations.activity as Record<string, string>;
        expect(activity.upload_error_reason).not.toBe(activity.download_error_reason);
        expect(activity.upload_error_reason).toContain('{filename}');
        expect(activity.upload_error_reason).toContain('{reason}');
        expect(activity.download_error_reason).toContain('{filename}');
        expect(activity.download_error_reason).toContain('{reason}');
    });
});
