// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { readFileSync, readdirSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, expect, it } from 'vitest';

/**
 * Three strings had gone stale in most locales: the compression tooltip
 * `compress.singleFileOnly` was the bare locale code (`[bg]`, `[fr]`...),
 * `protocol.webdavDesc` still listed Synology where the source says CloudMe,
 * and `settings.githubOauthInfo` was an older, shorter English text. Pin each
 * fix so the old value cannot come back unnoticed.
 */
const localeDir = resolve(process.cwd(), 'src/i18n/locales');

const load = (loc: string): any =>
    JSON.parse(readFileSync(resolve(localeDir, `${loc}.json`), 'utf8')).translations;

const locales = readdirSync(localeDir)
    .filter((f) => f.endsWith('.json'))
    .map((f) => f.slice(0, -5))
    .filter((loc) => loc !== 'en');

const formerGithubOauthInfo =
    'GitHub uses Device Flow OAuth with the built-in AeroFTP App. No client credentials required.';

describe('formerly stale strings stay fixed', () => {
    it('covers every translated locale', () => {
        expect(locales.length).toBe(46);
    });

    it('compress.singleFileOnly is a translation, not the bare locale code', () => {
        for (const loc of locales) {
            const s = load(loc).compress.singleFileOnly;
            expect(s, loc).not.toMatch(/^\[[a-z-]+\]$/);
        }
    });

    it('protocol.webdavDesc names CloudMe, as the source does, and not Synology', () => {
        expect(load('en').protocol.webdavDesc).toContain('CloudMe');
        for (const loc of locales) {
            const w = load(loc).protocol.webdavDesc;
            expect(w, loc).toContain('CloudMe');
            expect(w, loc).not.toContain('Synology');
        }
    });

    it('settings.githubOauthInfo is translated from the current source', () => {
        const en = load('en').settings.githubOauthInfo;
        for (const loc of locales) {
            const g = load(loc).settings.githubOauthInfo;
            expect(g, loc).not.toBe(formerGithubOauthInfo);
            expect(g, loc).not.toBe(en);
            // the current source also names the .pem key of a GitHub App
            expect(g, loc).toContain('.pem');
        }
    });
});

describe('Nextcloud provider descriptions share one wording', () => {
    // Locales checked entry by entry in the i18n audit, where these four strings
    // were aligned on one wording. Exact equality is a property of these locales
    // only: elsewhere agreement or word order may legitimately differ, so align a
    // locale's strings before adding it here. eu is not listed: its two forms
    // ("Nextcloud-ean oinarritua", "Nextcloud-en oinarrituta") wait for a native
    // check.
    const audited = ['bn', 'cy', 'hi', 'hr', 'hy', 'is', 'ka', 'lt', 'sr', 'sw'];
    const keys = ['discoverFelicloud', 'discoverTabDigital', 'discoverMurena', 'tabdigitalDesc'];

    // "(10 GB free, Nextcloud-based, EU/GDPR)" gives ["GB free", "Nextcloud-based", "EU"]
    const fields = (s: string): string[] => {
        const inner = /\((.*)\)/.exec(s)?.[1] ?? '';
        const [amount = '', based = '', region = ''] = inner.split(',').map((t) => t.trim());
        return [amount.replace(/^\d+\s*/, ''), based, region.split('/')[0]];
    };

    it.each(audited)('%s', (loc) => {
        const protocol = load(loc).protocol;
        const [first, ...rest] = keys.map((k) => fields(protocol[k]));
        // a missing parenthesis would make every field empty and the check vacuous
        expect(first[0], loc).not.toBe('');
        expect(first[1], loc).toContain('Nextcloud');
        expect(first[2], loc).not.toBe('');
        for (const f of rest) expect(f, loc).toEqual(first);
    });
});
