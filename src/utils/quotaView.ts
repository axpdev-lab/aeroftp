// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { effectiveManualCap, profileHasQuota, resolveEffectiveQuota, type ServerProfile } from '../types';

type QuotaProfile = Pick<ServerProfile, 'protocol' | 'providerId' | 'host' | 'options' | 'lastQuota' | 'lastQuotaStatus'>;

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

/** A figure to cache: read from the server's API, or measured by a scan. */
export interface QuotaFigure {
    used: number;
    total: number;
    usedSource?: 'api' | 'scan';
    used_at?: string;
    fileCount?: number;
    versioningBytes?: number;
}

/**
 * `server` with a new quota figure, or with the answer that it has none.
 *
 * `unsupported` replaces a figure an earlier read left behind (a total the
 * server never sent would otherwise stay on the card for ever). A scan stays:
 * AeroFTP measured it, and no server answer makes it wrong.
 */
export function withQuotaAnswer(server: ServerProfile, answer: QuotaFigure | 'unsupported', now: string): ServerProfile {
    const prev = server.lastQuota;
    const manual = effectiveManualCap(
        server.options?.manualTotalBytes, server.protocol, server.providerId, server.host, server.options,
    );
    if (answer === 'unsupported') {
        const { total, totalSource } = resolveEffectiveQuota(0, 0, manual);
        return {
            ...server,
            lastQuota: prev?.usedSource === 'scan'
                ? { ...prev, total, totalSource: totalSource === 'none' ? undefined : totalSource }
                : undefined,
            lastQuotaStatus: { state: 'unsupported', checked_at: now },
        };
    }
    // A scan measures usage only. Keep the last API limit, including after
    // a refused read, but never revive a removed manual cap or a withdrawn limit.
    const total = answer.usedSource === 'scan' && answer.total === 0
        && prev?.totalSource !== 'manual' && server.lastQuotaStatus?.state !== 'unsupported'
        ? prev?.total ?? 0 : answer.total;
    const eff = resolveEffectiveQuota(answer.used, total, manual);
    // Never let an API quota read downgrade a recursive-scan baseline. SFTP
    // statfs reports whole-disk used (not the user's allotment) and many
    // quota WebDAV servers return used=0: reconnecting after an explicit scan
    // would clobber the accurate figure. `total` is still refreshed.
    const keepScanUsed = answer.usedSource === 'api'
        && prev?.usedSource === 'scan'
        && prev.used > 0
        && eff.used < prev.used;
    return {
        ...server,
        lastQuota: {
            used: keepScanUsed ? prev.used : eff.used,
            total: eff.total,
            fetched_at: now,
            totalSource: eff.totalSource === 'none' ? undefined : eff.totalSource,
            usedSource: keepScanUsed ? 'scan' : (answer.usedSource ?? prev?.usedSource),
            used_at: keepScanUsed ? prev.used_at : (answer.used_at ?? prev?.used_at),
            fileCount: keepScanUsed ? prev.fileCount : (answer.fileCount ?? prev?.fileCount),
            // Only an API read has them; a scan does not measure versions.
            versioningBytes: answer.versioningBytes ?? prev?.versioningBytes,
        },
        // A scan is our own measure: it says nothing of the server's answer.
        lastQuotaStatus: answer.usedSource === 'api'
            ? { state: 'reported', checked_at: now }
            : server.lastQuotaStatus,
    };
}
