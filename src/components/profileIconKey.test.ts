// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import { PROVIDER_LOGOS } from './ProviderLogos';
import { BLOMP_AUTH_URL } from './swiftAuthUrl';
import { hasPresetLogoRestriction, resolveProfileIconKey } from './profileIconKey';

describe('profile icon key', () => {
    it('generic protocol profiles resolve to their category glyph', () => {
        expect(resolveProfileIconKey('s3', undefined, '')).toBe('s3');
        expect(resolveProfileIconKey('webdav', undefined, '')).toBe('webdav');
        expect(resolveProfileIconKey('swift', undefined, 'https://keystone.internal.example/v2.0')).toBe('swift');
        expect(PROVIDER_LOGOS[resolveProfileIconKey('s3', undefined, '')]).toBeDefined();
        expect(PROVIDER_LOGOS[resolveProfileIconKey('webdav', undefined, '')]).toBeDefined();
        expect(PROVIDER_LOGOS[resolveProfileIconKey('swift', undefined, 'https://keystone.internal.example/v2.0')]).toBeDefined();
    });

    it('presets resolve to their providerId and keep the picker restriction (#270)', () => {
        expect(resolveProfileIconKey('s3', 'minio', '')).toBe('minio');
        expect(hasPresetLogoRestriction('s3', 'minio', '')).toBe(true);
        expect(hasPresetLogoRestriction('webdav', 'nextcloud', '')).toBe(true);
    });

    it('branded native providers saved without a providerId keep the restriction via the protocol fallback (#270)', () => {
        // Google Drive / Filen tiles omit providerId; the protocol fallback
        // must still restrict their picker, unlike the generic glyphs.
        expect(hasPresetLogoRestriction('googledrive', null, '')).toBe(true);
        expect(hasPresetLogoRestriction('filen', undefined, '')).toBe(true);
        expect(resolveProfileIconKey('googledrive', null, '')).toBe('googledrive');
    });

    it('generic s3/webdav/swift profiles do not restrict the picker to custom icons', () => {
        // Regression: the protocol keys in PROVIDER_LOGOS must not flip
        // customIconsOnly for profiles without a preset id, or the Shipped
        // catalog tab disappears from the icon picker.
        expect(hasPresetLogoRestriction('s3', undefined, '')).toBe(false);
        expect(hasPresetLogoRestriction('webdav', undefined, '')).toBe(false);
        expect(hasPresetLogoRestriction('swift', undefined, 'https://keystone.internal.example/v2.0')).toBe(false);
        expect(hasPresetLogoRestriction('swift', undefined, '')).toBe(false);
    });

    it('swift pointed at the Blomp auth URL is the Blomp preset', () => {
        expect(resolveProfileIconKey('swift', undefined, BLOMP_AUTH_URL)).toBe('blomp');
        expect(hasPresetLogoRestriction('swift', undefined, BLOMP_AUTH_URL)).toBe(true);
    });
});
