// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import source from './ConnectionScreen.tsx?raw';
import { withoutComments } from '../utils/jsxTag';
import { getProviderById } from '../providers';
import { PROVIDERS } from '../providers/registry';
import { fieldPatternIssue } from '../providers/fieldValidation';

// No DOM here (environment: node), so the wiring is pinned on the source, as
// protocolSelectorPatternWarning.test.ts does. MEGA and Blomp do not reach the
// traditional username field: each has its own form, and each must render the
// same shared warning for its registry pattern.
const code = withoutComments(source);

/** The JSX of one dedicated form, from its opening branch to the next one. */
function formBlock(startMarker: string, endMarker: string): string {
    const start = code.indexOf(startMarker);
    const end = code.indexOf(endMarker, start + startMarker.length);
    if (start < 0 || end < 0) throw new Error(`form markers not found: ${startMarker}`);
    return code.slice(start, end);
}

const FORMS = [
    { id: 'mega', block: () => formBlock("protocol === 'mega' ? (", ") : protocol === "), invalid: 'alice', valid: 'alice@example.com' },
    { id: 'blomp', block: () => formBlock("protocol === 'swift' ? (", ") : protocol === "), invalid: 'alice', valid: 'alice@blomp.com' },
    { id: 'koofr', block: () => formBlock("protocol === 'koofr' ? (", ") : protocol === "), invalid: 'alice', valid: 'alice@koofr.net' },
];

describe('username pattern warning in the dedicated credential forms', () => {
    for (const form of FORMS) {
        it(`${form.id}: the form marks its username input and shows the shared alert`, () => {
            const block = form.block();
            expect(block).toContain('aria-invalid={!!usernamePatternIssue}');
            expect(block).toContain('{t(usernamePatternIssue)}');
            expect(block).toContain('role="alert"');
            expect(block).toContain("usernamePatternIssue ? 'border-amber-500'");
        });

        it(`${form.id}: an invalid username raises the warning and a valid email clears it`, () => {
            const field = getProviderById(form.id)?.fields?.find((f) => f.key === 'username');
            expect(field?.pattern).toBeTruthy();
            expect(fieldPatternIssue(field, form.invalid)).toBe('connection.fieldExpectsEmail');
            expect(fieldPatternIssue(field, form.valid)).toBeNull();
        });
    }

    it('the native MEGA and Koofr forms read their preset fields without a preset id', () => {
        expect(code).toMatch(/NATIVE_FORM_CREDENTIAL_PRESET[^=]*=\s*\{\s*mega: 'mega',\s*koofr: 'koofr',\s*\}/);
        expect(code).toContain('const usernameField = credentialProvider?.fields?.find');
    });

    it('every preset with a username pattern is drawn by a form that renders the warning', () => {
        // The traditional username field renders it for every server-based
        // preset; the dedicated forms are pinned above. A new patterned preset
        // on a protocol with its own form must be added here and wired.
        const dedicated = new Set(['mega', 'swift', 'koofr']);
        const traditional = new Set(['webdav', 's3']);
        for (const p of PROVIDERS) {
            const f = p.fields?.find((x) => x.key === 'username');
            if (!f?.pattern) continue;
            expect(dedicated.has(p.protocol) || traditional.has(p.protocol), `${p.id} (${p.protocol})`).toBe(true);
        }
    });
});
