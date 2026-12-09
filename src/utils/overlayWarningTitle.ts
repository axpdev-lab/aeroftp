// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * The i18n key of the title for a warning `provider_apply_crypt_overlay`
 * returns. One field carries the rclone-crypt wrong-key warning and the
 * AeroCrypt marker notices, so the title follows the overlay kind, and says
 * "restored" only when a marker was restored.
 */
export function overlayWarningTitleKey(kind: string, markerRestored: boolean | undefined): string {
    if (kind === 'rclone-crypt') return 'aerocrypt.title';
    return markerRestored ? 'aerocryptNative.markerMissingRestoredTitle' : 'aerocryptNative.title';
}

/** Entries in an overlay's folder whose names do not decrypt (`ApplyOverlayResult.undecrypted`). */
export interface UndecryptedEntries {
    undecrypted: number;
    total: number;
}

/**
 * The notice for entries that do not decrypt, as i18n keys and values. It
 * names both readings (files that were not encrypted, or another password)
 * and, for rclone-crypt, which derives a key from any password, points at the
 * password and salt only when no name decrypts at all. It informs: the
 * overlay is applied either way.
 */
export function undecryptedEntriesNotice(kind: string, entries: UndecryptedEntries): {
    titleKey: string;
    bodyKey: string;
    params: { count: number; total: number };
    hintKey: string | null;
} {
    return {
        titleKey: 'aerocryptProfile.undecryptedTitle',
        bodyKey: 'aerocryptProfile.undecryptedBody',
        params: { count: entries.undecrypted, total: entries.total },
        hintKey: kind === 'rclone-crypt' && entries.undecrypted === entries.total
            ? 'aerocryptProfile.undecryptedRcloneHint'
            : null,
    };
}
