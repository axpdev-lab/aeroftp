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

export async function saveLaunchUrlProfile(
    request: OpenRequest,
    name: string,
    maskedPassword: string | undefined,
): Promise<ServerProfile> {
    // Fail closed: this read throws when the vault is locked or the active
    // partition cannot be reached, so nothing at all is written.
    const read = await readSavedServerProfilesForWrite();
    const protocol = (request.protocol ?? 'ftp') as ProviderType;
    const id = profileIdForRequest(request, protocol);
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
    // profile keeps the connection's own options only.
    const { launchSecret: _handle, ...profileOptions } = (request.options ?? {}) as Record<string, unknown>;
    const profile: ServerProfile = {
        id,
        name: name.trim() || request.server || request.protocol || 'server',
        host: request.server ?? '',
        // Never port 0: a URL without a port saves the protocol's default.
        port: request.port ?? connectionProtocol(protocol)?.defaultPort ?? 21,
        username: request.username ?? '',
        hasStoredCredential: !!(secret || secretHandle),
        protocol,
        initialPath: request.initialPath ?? undefined,
        providerId: request.providerId ?? undefined,
        options: (Object.keys(profileOptions).length > 0 ? profileOptions : undefined) as ServerProfile['options'],
    };
    // One atomic backend step: the profile list and the vault credential land
    // together or not at all, bound to the account and revision of the read
    // above. A refused write (account switch, concurrent save, vault failure)
    // leaves a previously saved profile of this id and its previous credential
    // exactly as they were, so there is nothing to roll back here. Same id
    // replaces, so a retry of the same URL never duplicates a profile.
    const stored = (await invoke('save_launch_url_profile_atomic', {
        profiles: [...read.profiles.filter((p) => p.id !== id), profile],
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
