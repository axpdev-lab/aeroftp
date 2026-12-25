// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import source from './ConnectionScreen.tsx?raw';
import { withoutComments } from '../utils/jsxTag';
import { getProviderById } from '../providers';
import { PROVIDERS } from '../providers/registry';
import { fieldPatternIssue } from '../providers/fieldValidation';
import { credentialShapePresetId, NATIVE_FORM_CREDENTIAL_PRESET } from './credentialShapePreset';
import { BLOMP_AUTH_URL } from './swiftAuthUrl';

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

    it('the form computes the warning from the preset credentialShapePresetId picks for it', () => {
        expect(code).toContain('const credentialPresetId = credentialShapePresetId(protocol, connectionParams.server, formProvider?.id);');
        expect(code).toContain('const usernameField = credentialProvider?.fields?.find');
        expect(code).toContain('const usernamePatternIssue = fieldPatternIssue(usernameField, connectionParams.username);');
    });

    it('every preset with a username pattern is drawn by a form that renders the warning', () => {
        // The traditional username field renders it for every server-based
        // preset; the dedicated forms are pinned above. A new patterned preset
        // on a protocol with its own form must be added here and wired.
        const dedicated = new Set(['mega', 'swift', 'koofr']);
        // SFTP has no form of its own: it falls through to the traditional
        // fields (Dosya SFTP's account email).
        const traditional = new Set(['webdav', 's3', 'sftp']);
        for (const p of PROVIDERS) {
            const f = p.fields?.find((x) => x.key === 'username');
            if (!f?.pattern) continue;
            expect(dedicated.has(p.protocol) || traditional.has(p.protocol), `${p.id} (${p.protocol})`).toBe(true);
        }
    });
});

/** The username warning exactly as ConnectionScreen computes it for a form state. */
const formWarning = (protocol: string, server: string, formProviderId: string | undefined, username: string) => {
    const id = credentialShapePresetId(protocol, server, formProviderId);
    const field = id ? getProviderById(id)?.fields?.find((f) => f.key === 'username') : undefined;
    return fieldPatternIssue(field, username);
};

describe('which preset pattern a form uses', () => {
    const PRIVATE_SWIFT = 'https://keystone.example.com/v2.0';

    it('Swift on the Blomp auth URL warns on a plain name and accepts an email', () => {
        expect(credentialShapePresetId('swift', BLOMP_AUTH_URL, undefined)).toBe('blomp');
        expect(formWarning('swift', BLOMP_AUTH_URL, undefined, 'alice')).toBe('connection.fieldExpectsEmail');
        expect(formWarning('swift', BLOMP_AUTH_URL, 'blomp', 'alice@blomp.com')).toBeNull();
    });

    it('the OpenStack Swift form (no preset id) on a private endpoint accepts a plain user name', () => {
        // Keystone v2 and TempAuth may use plain user names.
        expect(credentialShapePresetId('swift', PRIVATE_SWIFT, undefined)).toBeNull();
        expect(formWarning('swift', PRIVATE_SWIFT, undefined, 'tenant-user')).toBeNull();
    });

    it('a Blomp form whose URL was changed to a private endpoint drops the Blomp pattern', () => {
        expect(credentialShapePresetId('swift', PRIVATE_SWIFT, 'blomp')).toBeNull();
        expect(formWarning('swift', PRIVATE_SWIFT, 'blomp', 'tenant-user')).toBeNull();
    });

    it('native MEGA and Koofr read their preset, OpenDrive native none, a selected preset wins elsewhere', () => {
        expect(NATIVE_FORM_CREDENTIAL_PRESET).toEqual({ mega: 'mega', koofr: 'koofr' });
        expect(formWarning('mega', 'mega.nz', undefined, 'alice')).toBe('connection.fieldExpectsEmail');
        expect(formWarning('koofr', 'app.koofr.net', undefined, 'alice')).toBe('connection.fieldExpectsEmail');
        expect(credentialShapePresetId('opendrive', 'dev.opendrive.com', undefined)).toBeNull();
        expect(credentialShapePresetId('webdav', 'https://dav.example.com', '4shared-webdav')).toBe('4shared-webdav');
        expect(credentialShapePresetId('webdav', 'https://dav.example.com', undefined)).toBeNull();
    });

    it('the Dosya SFTP preset warns on a plain user name and accepts the account email', () => {
        expect(formWarning('sftp', 'sftp.dosya.dev', 'dosya-sftp', 'alice')).toBe('connection.fieldExpectsEmail');
        expect(formWarning('sftp', 'sftp.dosya.dev', 'dosya-sftp', 'Alice@Example.com')).toBeNull();
        // A generic SFTP form carries no pattern.
        expect(formWarning('sftp', 'nas.local', undefined, 'alice')).toBeNull();
    });
});
