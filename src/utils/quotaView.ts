// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { effectiveManualCap, profileHasQuota, resolveEffectiveQuota, type ServerProfile } from '../types';

/**
 * What the server said about its quota the last time it was asked, cached on
 * the profile. `unsupported` is an answer: this server has no quota to give.
 * A failed request is not an answer and never writes this field.
 */
export interface QuotaAnswer {
    state: 'reported' | 'unsupported';
    checked_at: string;
}

type QuotaProfile = Pick<ServerProfile, 'protocol' | 'providerId' | 'host' | 'options' | 'lastQuota'> & {
    lastQuotaStatus?: QuotaAnswer;
};

/** What My Servers can honestly say about the space of one profile. */
export type QuotaView =
    /** Nothing to show: the backend has no quota and the user set none. */
    | { kind: 'none' }
    /** The backend can report a quota and this profile never asked it. */
    | { kind: 'ask' }
    /** A total, from the server or typed by the user; the used space is not known. */
    | { kind: 'cap'; total: number }
    /** Used space with no total. Backends answer 0 for unlimited, unknown and
     *  not sent alike, so this never means "unlimited". */
    | { kind: 'used'; used: number }
    | { kind: 'full'; used: number; total: number };

/**
 * The one reading of a profile's cached quota, for the card and the list row.
 * A manual total wins over the server's (item 4a). An API figure is dropped
 * once the server says it has no quota: only a scan, which AeroFTP measured
 * itself, outlives that answer.
 */
export function quotaView(profile: QuotaProfile): QuotaView {
    const unsupported = profile.lastQuotaStatus?.state === 'unsupported';
    const cached = profile.lastQuota;
    const scanned = cached?.usedSource === 'scan';
    const manual = effectiveManualCap(
        profile.options?.manualTotalBytes, profile.protocol, profile.providerId, profile.host, profile.options,
    );
    const { used, total } = resolveEffectiveQuota(
        cached && (!unsupported || scanned) ? Math.max(0, cached.used || 0) : 0,
        cached && !unsupported ? Math.max(0, cached.total || 0) : 0,
        manual,
    );
    // Zero stays "not known": several backends answer 0 when the server left
    // the used space out, and that is not an empty account.
    if (used > 0) return total > 0 ? { kind: 'full', used, total } : { kind: 'used', used };
    if (total > 0) return { kind: 'cap', total };
    return !profile.lastQuotaStatus && !cached && profileHasQuota(profile) ? { kind: 'ask' } : { kind: 'none' };
}
