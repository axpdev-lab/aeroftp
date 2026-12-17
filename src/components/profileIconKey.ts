// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { PROVIDER_LOGOS } from './ProviderLogos';
import { isBlompAuthUrl } from './swiftAuthUrl';

/**
 * Logo lookup key for a profile being saved: the preset providerId when there
 * is one, otherwise the bare protocol so a generic profile wears its category
 * glyph (the s3/webdav/swift entries in PROVIDER_LOGOS). Swift is special-cased
 * on the auth URL, because the Blomp preset identity follows it (swiftAuthUrl).
 */
export const resolveProfileIconKey = (
    protocol: string | undefined,
    selectedProviderId: string | null | undefined,
    server: string | null | undefined,
): string =>
    protocol === 'swift'
        ? (isBlompAuthUrl(server ?? undefined) ? 'blomp' : 'swift')
        : (selectedProviderId || protocol || '');

/**
 * #270 restricts the icon picker to the custom-icons library for a real preset
 * provider, so a preset cannot be assigned a different provider's logo. The
 * fallback to the bare protocol stays for branded native providers (Google
 * Drive, Filen, ... saved without a providerId), but the generic protocol keys
 * in PROVIDER_LOGOS (s3/webdav/swift) are display glyphs, not presets: those
 * profiles keep the Shipped catalog tab.
 */
const GENERIC_PROTOCOL_GLYPHS = new Set(['s3', 'webdav', 'swift']);

export const hasPresetLogoRestriction = (
    protocol: string | undefined,
    selectedProviderId: string | null | undefined,
    server: string | null | undefined,
): boolean => {
    const presetKey = protocol === 'swift'
        ? (isBlompAuthUrl(server ?? undefined) ? 'blomp' : '')
        : (selectedProviderId || protocol || '');
    return !!presetKey && !GENERIC_PROTOCOL_GLYPHS.has(presetKey) && !!PROVIDER_LOGOS[presetKey];
};
