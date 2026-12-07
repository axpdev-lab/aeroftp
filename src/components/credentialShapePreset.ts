// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import { isBlompAuthUrl } from './swiftAuthUrl';

/**
 * Native protocol forms whose account credential is the one a registry preset
 * describes: the preset's username shape pattern applies to the native form
 * too (same account, same email). OpenDrive is absent on purpose: its native
 * login (`session/login.json`) accepts a username or an email, and its pattern
 * sits on the WebDAV preset only.
 */
export const NATIVE_FORM_CREDENTIAL_PRESET: Readonly<Partial<Record<string, string>>> = {
    mega: 'mega',
    koofr: 'koofr',
};

/**
 * The preset whose credential fields (and their shape patterns) apply to the
 * form being filled, or null when none does.
 *
 * Swift is decided by the auth URL, exactly as save and the Blomp opt-in
 * decide it: the Blomp email pattern applies only while the URL is Blomp's. A
 * private Keystone v2 or TempAuth endpoint may use a plain user name, so the
 * OpenStack Swift form (no preset id) and a Blomp form whose URL was changed to
 * a private one carry no Blomp pattern.
 */
export function credentialShapePresetId(
    protocol: string | undefined,
    server: string | undefined,
    formProviderId: string | undefined,
): string | null {
    if (protocol === 'swift') {
        if (isBlompAuthUrl(server ?? '')) return 'blomp';
        return formProviderId && formProviderId !== 'blomp' ? formProviderId : null;
    }
    if (formProviderId) return formProviderId;
    return (protocol && NATIVE_FORM_CREDENTIAL_PRESET[protocol]) || null;
}
