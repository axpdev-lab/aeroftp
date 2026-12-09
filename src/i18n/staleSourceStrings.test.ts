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
 *
 * The 11 locales of the i18n audit PR (#1677) carry these fixes on their own
 * branch; they join this check once that PR is on main.
 */
const localeDir = resolve(process.cwd(), 'src/i18n/locales');

const load = (loc: string): any =>
    JSON.parse(readFileSync(resolve(localeDir, `${loc}.json`), 'utf8')).translations;

const auditedElsewhere = new Set(['bn', 'cy', 'eu', 'hi', 'hr', 'hy', 'is', 'ka', 'lt', 'sr', 'sw']);

const locales = readdirSync(localeDir)
    .filter((f) => f.endsWith('.json'))
    .map((f) => f.slice(0, -5))
    .filter((loc) => loc !== 'en' && !auditedElsewhere.has(loc));

const formerGithubOauthInfo =
    'GitHub uses Device Flow OAuth with the built-in AeroFTP App. No client credentials required.';

describe('formerly stale strings stay fixed', () => {
    it('covers every locale outside the audit PR', () => {
        expect(locales.length).toBe(35);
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
