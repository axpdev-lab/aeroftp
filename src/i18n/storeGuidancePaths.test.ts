// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { readFileSync, readdirSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, expect, it } from 'vitest';

/**
 * CodeRabbit review on PR #1679 (threads 7ALmeB/7ALmeD): the Store guidance
 * must point at the real Windows 11 navigation paths and use the localized
 * Windows UI names, not English leftovers. On Windows 10/11 Default apps is
 * under Settings > Apps, so the file-association hint must carry the
 * three-segment path in every locale, and the autostart hint must not keep
 * the English "Task Manager" outside English.
 */
const localeDir = resolve(process.cwd(), 'src/i18n/locales');

const load = (loc: string): any =>
    JSON.parse(readFileSync(resolve(localeDir, `${loc}.json`), 'utf8'));

const locales = readdirSync(localeDir)
    .filter((f) => f.endsWith('.json'))
    .map((f) => f.slice(0, -5));

describe('the Store guidance paths in every locale', () => {
    it('en points at Settings > Apps > Default apps', () => {
        const en = load('en').translations.settings;
        expect(en.fileAssociationIntegrationStore).toContain('Settings > Apps > Default apps');
    });

    it('every locale carries the three-segment Apps path', () => {
        for (const loc of locales) {
            const b = load(loc).translations.settings.fileAssociationIntegrationStore;
            // two ">" separators in the navigation path (Settings > Apps > Default apps)
            const tail = b.slice(b.lastIndexOf('>') - 80);
            expect((b.match(/ > /g) || []).length, `${loc}: ${b}`).toBeGreaterThanOrEqual(2);
            expect(tail, `${loc}`).not.toMatch(/Windows Settings/);
        }
    });

    it('no non-English locale keeps the English Task Manager name', () => {
        for (const loc of locales) {
            if (loc === 'en') continue;
            const a = load(loc).translations.settings.autostartStoreDisabledByUser;
            expect(a.includes('Task Manager'), `${loc}: ${a}`).toBe(false);
        }
    });
});
