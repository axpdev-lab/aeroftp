// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * "Save to My Servers" from the Connect to URL... dialog: store the profile
 * in the active account's vault-backed list and write the secret only into
 * the encrypted vault under `server_<id>`, never into the profile's options
 * or localStorage. Fail closed: `readSavedServerProfilesForWrite` throws when
 * the vault is locked or the active partition cannot be reached, and every
 * write carries the account id and revision so an account switch or a
 * concurrent save is refused instead of overwriting.
 *
 * The credential is written FIRST, bound to the account the read came from:
 * an account switch before that write is refused and nothing at all is
 * written, so no orphan profile is left in the previous account; only once
 * the secret is in the vault is the profile list stored, so a refused
 * profile write leaves a previously saved profile of the same id exactly as
 * it was, never removed. The secret itself may arrive as a launch handle
 * (`options.launchSecret`): the backend resolves it in Rust and the cleartext
 * never crosses IPC.
 */

import { invoke } from '@tauri-apps/api/core';
import type { OpenRequest, ProviderType, ServerProfile } from '../types';
import { connectionProtocol } from '../providers/connectionManifest';
import { effectiveUsername, launchDowngradesProfileTransport, normalizedEndpoint } from './launchUrlProfile';
import { readSavedServerProfilesForWrite } from './serverProfileStore';

/** A stable id for the connection a launch URL names: saving the same URL
 *  twice lands on the same profile instead of appending a duplicate, so a
 *  retry after a failed save is idempotent. FNV-1a over the target fields. */
const profileIdForRequest = (request: OpenRequest, protocol: ProviderType): string => {
    const target = [
        protocol,
        request.server ?? '',
        request.port ?? '',
        request.username ?? '',
        request.options?.bucket ?? '',
        request.options?.endpoint ?? '',
    ].join('|');
    let hash = 0x811c9dc5;
    for (let i = 0; i < target.length; i++) {
        hash ^= target.charCodeAt(i);
        hash = Math.imul(hash, 0x01000193) >>> 0;
    }
    return `srv_${hash.toString(16).padStart(8, '0')}`;
};

const definedEntries = (obj: Record<string, unknown>): Record<string, unknown> =>
    Object.fromEntries(Object.entries(obj).filter(([, value]) => value !== undefined));

/** Whether an existing saved profile still points at the same connection
 *  target as the incoming launch URL. Target-identifying fields agree on both
 *  sides, including when one is absent, and a launch URL cannot downgrade the
 *  saved transport: an edited profile or a hash collision never merges its
 *  AeroCrypt overlay or stored credential onto another target or cleartext
 *  transport. */
const profileMatchesSaveTarget = (
    existing: ServerProfile,
    request: OpenRequest,
    protocol: ProviderType,
    resolvedPort: number,
): boolean => {
    const existingProtocol = (existing.protocol || 'ftp') as ProviderType;
    if (existingProtocol !== protocol) return false;
    const existingPort = existing.port || connectionProtocol(existingProtocol)?.defaultPort || 21;
    if (existingPort !== resolvedPort) return false;
    if (launchDowngradesProfileTransport(existing, request, protocol, existingPort)) return false;
    if ((existing.host || '').toLowerCase() !== (request.server ?? '').toLowerCase()) return false;
    if (effectiveUsername(existingProtocol, existing.username) !== effectiveUsername(protocol, request.username)) {
        return false;
    }
    if ((existing.options?.bucket || '') !== (request.options?.bucket || '')) return false;
    if (normalizedEndpoint(existing.options?.endpoint) !== normalizedEndpoint(request.options?.endpoint)) {
        return false;
    }
    return true;
};

const resolveSaveSlot = (
    profiles: ServerProfile[],
    baseId: string,
    request: OpenRequest,
    protocol: ProviderType,
    resolvedPort: number,
): { id: string; existing: ServerProfile | undefined } => {
    const family = profiles.filter((p) => {
        if (p.id === baseId) return true;
        if (!p.id.startsWith(`${baseId}_`)) return false;
        return /^[1-9][0-9]*$/.test(p.id.slice(baseId.length + 1));
    });
    const compatible = family.find((p) => profileMatchesSaveTarget(p, request, protocol, resolvedPort));
    if (compatible) return { id: compatible.id, existing: compatible };
    for (let suffix = 1; ; suffix++) {
        const candidateId = suffix === 1 ? baseId : `${baseId}_${suffix}`;
        if (!profiles.some((p) => p.id === candidateId)) {
            return { id: candidateId, existing: undefined };
        }
    }
};

export async function saveLaunchUrlProfile(
    request: OpenRequest,
    name: string,
    maskedPassword: string | undefined,
): Promise<ServerProfile> {
    // Fail closed: this read throws when the vault is locked or the active
    // partition cannot be reached, so nothing at all is written.
    const read = await readSavedServerProfilesForWrite();
    const protocol = (request.protocol ?? 'ftp') as ProviderType;
    const baseId = profileIdForRequest(request, protocol);
    // Never port 0: a URL without a port saves the protocol's default.
    const resolvedPort = request.port || connectionProtocol(protocol)?.defaultPort || 21;
    const { id, existing } = resolveSaveSlot(read.profiles, baseId, request, protocol, resolvedPort);
    // The masked field wins over an inline URL password only when the URL has
    // none: the backend already refused both. A launch handle (the parsed
    // URL's secret kept in Rust) is preferred over any cleartext here, so the
    // secret never crosses IPC. Either way it goes to the vault, never into
    // the profile record.
    const secretHandle = typeof request.options?.launchSecret === 'string' && request.options.launchSecret
        ? request.options.launchSecret
        : undefined;
    const secret = secretHandle ? '' : (maskedPassword || request.password || '');
    // The launch handle is a this-process reference, never stored: the saved
    // profile keeps the connection's own options only, merged over any
    // previously saved options for the same target.
    const { launchSecret: _handle, ...rawProfileOptions } = (request.options ?? {}) as Record<string, unknown>;
    const urlOptions = definedEntries(rawProfileOptions);
    const mergedOptions = {
        ...((existing?.options ?? {}) as Record<string, unknown>),
        ...urlOptions,
    };
    if (typeof existing?.options?.allowScpFallback === 'boolean') {
        mergedOptions.allowScpFallback = existing.options.allowScpFallback;
    }
    delete mergedOptions.launchSecret;
    const trimmedName = name.trim();
    const profile: ServerProfile = {
        ...existing,
        id,
        name: trimmedName || existing?.name || request.server || request.protocol || 'server',
        host: request.server ?? existing?.host ?? '',
        port: resolvedPort,
        username: request.username ?? '',
        hasStoredCredential: !!(secret || secretHandle) || Boolean(existing?.hasStoredCredential),
        protocol,
        initialPath: request.initialPath || existing?.initialPath || undefined,
        providerId: request.providerId ?? existing?.providerId ?? undefined,
        options: (Object.keys(mergedOptions).length > 0 ? mergedOptions : undefined) as ServerProfile['options'],
    };
    const nextProfiles = existing
        ? read.profiles.map((p) => (p.id === id ? profile : p))
        : [...read.profiles, profile];
    // One atomic backend step: the profile list and the vault credential land
    // together or not at all, bound to the account and revision of the read
    // above. A refused write (account switch, concurrent save, vault failure)
    // leaves a previously saved profile of this id and its previous credential
    // exactly as they were, so there is nothing to roll back here. Same id
    // merges in place, so a retry of the same URL never duplicates or wipes
    // user edits on the saved profile.
    const stored = (await invoke('save_launch_url_profile_atomic', {
        profiles: nextProfiles,
        credentialAccount: secret || secretHandle ? `server_${id}` : null,
        credentialSecret: secret || null,
        secretHandle: secretHandle ?? null,
        launchTarget: secretHandle
            ? {
                protocol,
                server: request.server ?? '',
                port: profile.port,
                username: profile.username,
                providerId: request.providerId ?? null,
                options: request.options,
            }
            : null,
        expectedUserId: read.userId ?? null,
        expectedRevision: read.revision ?? null,
    })) as ServerProfile[];
    return stored.find((p) => p.id === id) ?? profile;
}
