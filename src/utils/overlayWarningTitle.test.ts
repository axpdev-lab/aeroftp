// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import { overlayWarningTitleKey, undecryptedEntriesNotice } from './overlayWarningTitle';

describe('overlayWarningTitleKey', () => {
    it('titles an rclone-crypt warning as rclone crypt, never as an AeroCrypt restore', () => {
        expect(overlayWarningTitleKey('rclone-crypt', false)).toBe('aerocrypt.title');
        expect(overlayWarningTitleKey('rclone-crypt', undefined)).toBe('aerocrypt.title');
    });

    it('says "restored" for AeroCrypt only when a marker was restored', () => {
        expect(overlayWarningTitleKey('aerocrypt', true)).toBe('aerocryptNative.markerMissingRestoredTitle');
        expect(overlayWarningTitleKey('aerocrypt', false)).toBe('aerocryptNative.title');
        expect(overlayWarningTitleKey('aerocrypt', undefined)).toBe('aerocryptNative.title');
    });
});

describe('undecryptedEntriesNotice', () => {
    it('counts the entries and names both readings for either overlay kind', () => {
        for (const kind of ['aerocrypt', 'rclone-crypt']) {
            const notice = undecryptedEntriesNotice(kind, { undecrypted: 1, total: 3 });
            expect(notice.titleKey).toBe('aerocryptProfile.undecryptedTitle');
            expect(notice.bodyKey).toBe('aerocryptProfile.undecryptedBody');
            expect(notice.params).toEqual({ count: 1, total: 3 });
            expect(notice.hintKey).toBeNull();
        }
    });

    it('points at the rclone password and salt only when no name decrypts', () => {
        expect(undecryptedEntriesNotice('rclone-crypt', { undecrypted: 2, total: 2 }).hintKey)
            .toBe('aerocryptProfile.undecryptedRcloneHint');
        expect(undecryptedEntriesNotice('aerocrypt', { undecrypted: 2, total: 2 }).hintKey).toBeNull();
    });
});
