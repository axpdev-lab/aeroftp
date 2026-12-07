// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import en from './locales/en.json';
import hy from './locales/hy.json';
import ro from './locales/ro.json';
import sw from './locales/sw.json';
import tr from './locales/tr.json';

type Locale = { translations: { protocol: Record<string, string> } };
const val = (l: unknown): string => (l as Locale).translations.protocol.discoverSwiftGeneric;

// Pins the corrected discoverSwiftGeneric translations called out in review:
// hy must say self-hosted object storage (not productivity), sw must keep the
// self-hosted qualifier, tr must use the complete "Kendi kendine barındırılan".
describe('protocol.discoverSwiftGeneric corrections', () => {
    it('all reviewed locales carry the key, with the Keystone detail and no English copy', () => {
        for (const l of [hy, ro, sw, tr]) {
            expect(val(l)).toBeTruthy();
            expect(val(l)).toContain('Keystone v2');
            expect(val(l)).not.toBe(val(en));
        }
    });

    it('sw keeps the self-hosted qualifier', () => {
        expect(val(sw)).toContain('inayohifadhiwa binafsi');
    });

    it('tr uses the complete self-hosted phrase', () => {
        expect(val(tr)).toContain('Kendi kendine barındırılan');
        expect(val(tr)).not.toContain('Kendi barındırılan');
    });

    it('hy describes self-hosted object storage, not productivity', () => {
        // The Armenian words are taken from hy's own discoverMinIO so the pin
        // does not hardcode script: token[1] is "productivity", token[2] is
        // "self-hosted", tokens[4..5] are "object storage".
        const tokens = (hy as Locale).translations.protocol.discoverMinIO.split(' ');
        expect(val(hy)).toContain(tokens[2]);
        expect(val(hy)).not.toContain(tokens[1]);
        expect(val(hy)).toContain(`${tokens[4]} ${tokens[5]}`);
    });

    it('ro uses the Romanian term for self-hosted, like its own discoverMinIO', () => {
        expect(val(ro)).toContain('auto-găzduită');
        expect(val(ro)).not.toContain('self-hosted');
    });
});
