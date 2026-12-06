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

    it('every path-based locale carries the three-segment Apps path', () => {
        for (const loc of locales) {
            // hy and ka have no attested Settings labels (partial language packs):
            // they point at the documented invariant URI instead of a path.
            if (loc === 'hy' || loc === 'ka') continue;
            const b = load(loc).translations.settings.fileAssociationIntegrationStore;
            // two ">" separators in the navigation path (Settings > Apps > Default apps)
            // Clamp the slice start: on a short path (zh) a negative start would
            // count from the end and could drop the English name from the tail.
            const tail = b.slice(Math.max(0, b.lastIndexOf('>') - 80));
            expect((b.match(/ > /g) || []).length, `${loc}: ${b}`).toBeGreaterThanOrEqual(2);
            expect(tail, `${loc}`).not.toMatch(/Windows Settings/);
        }
    });

    it('a short-path locale (zh) still rejects the English name with the clamped slice', () => {
        const b = load('zh').translations.settings.fileAssociationIntegrationStore;
        expect(b).toContain('默认应用');
        const tail = b.slice(Math.max(0, b.lastIndexOf('>') - 80));
        expect(tail).not.toMatch(/Windows Settings/);
        expect(b).not.toMatch(/Windows Settings/);
    });

    it('hy and ka point at the documented ms-settings:defaultapps URI via the panel Settings button', () => {
        for (const loc of ['hy', 'ka']) {
            const s = load(loc).translations.settings;
            expect(s.fileAssociationIntegrationStore, loc).toContain('ms-settings:defaultapps');
            // The message must name the existing panel button that opens the URI.
            expect(s.fileAssociationIntegrationStore, loc).toContain(s.fileAssociationOpenSettings);
        }
    });

    it('pt carries both the pt-BR and pt-PT Windows labels', () => {
        const pt = load('pt').translations.settings;
        expect(pt.autostartStoreDisabledByUser).toContain('Gerenciador de Tarefas > Aplicativos de inicialização');
        expect(pt.autostartStoreDisabledByUser).toContain('Gestor de Tarefas > Aplicações de arranque');
        expect(pt.fileAssociationIntegrationStore).toContain('Aplicativos padrão');
        expect(pt.fileAssociationIntegrationStore).toContain('Aplicações predefinidas');
    });

    it('no non-English locale keeps the English Task Manager name except ka, where the Georgian UI shows it in English', () => {
        for (const loc of locales) {
            // The Microsoft Georgian style guide (p.42) uses the literal English
            // "Task Manager" in the Ctrl+Shift+Esc example: ka Windows displays it.
            if (loc === 'en' || loc === 'ka') continue;
            const a = load(loc).translations.settings.autostartStoreDisabledByUser;
            expect(a.includes('Task Manager'), `${loc}: ${a}`).toBe(false);
        }
    });

    it('pins the verified Finnish Windows UI names', () => {
        // CodeRabbit confirmed fi.json against support.microsoft.com/fi-fi
        // (startup apps page); pin the two labels explicitly.
        const fi = load('fi').translations.settings;
        expect(fi.autostartStoreDisabledByUser).toContain('Tehtävienhallinta > Käynnistyssovellukset');
        expect(fi.fileAssociationIntegrationStore).toContain('Asetukset > Sovellukset > Oletussovellukset');
    });

    it('pins the verified Windows UI names for the partial language packs', () => {
        // sr-Latn-RS documented by Microsoft: Postavke > Aplikacije > Podrazumevane aplikacije.
        const sr = load('sr').translations.settings;
        expect(sr.fileAssociationIntegrationStore).toContain('Postavke > Aplikacije > Podrazumevane aplikacije');
        expect(sr.fileAssociationIntegrationStore).not.toContain('Подразумеване');
        expect(sr.autostartStoreDisabledByUser).toContain('Menadžer zadataka > Aplikacije pri pokretanju');
        expect(sr.autostartStoreDisabledByUser).not.toContain('Подешавања');
        // Armenian Task Manager label attested by the Microsoft Armenian style guide (p.39).
        const hy = load('hy').translations.settings;
        expect(hy.autostartStoreDisabledByUser).toContain('խնդիրների կառավարիչը');
        expect(hy.autostartStoreDisabledByUser).not.toContain('Görceri');
        // Georgian UI keeps the English Task Manager name (MS ka style guide p.42).
        const ka = load('ka').translations.settings;
        expect(ka.autostartStoreDisabledByUser).toContain('Task Manager');
        expect(ka.autostartStoreDisabledByUser).not.toContain('amocanebis');
    });
});
