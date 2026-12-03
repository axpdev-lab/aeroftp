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
import { readSavedServerProfilesForWrite, storeSavedServerProfiles } from './serverProfileStore';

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
    if (secret || secretHandle) {
        // Credential FIRST, bound to the account the read came from: if the
        // active account changed since, the backend refuses and nothing has
        // been written yet, so no orphan profile is left in the previous
        // account and the previous profile of this id keeps its own secret.
        await invoke('store_credential', {
            account: `server_${id}`,
            password: secret,
            ...(secretHandle
                ? {
                    secretHandle,
                    launchTarget: {
                        protocol,
                        server: request.server ?? '',
                        port: profile.port,
                        username: profile.username,
                        providerId: request.providerId ?? undefined,
                        options: request.options,
                    },
                }
                : {}),
            ...(read.userId === undefined ? {} : { expectedUserId: read.userId }),
        });
    }
    try {
        // Same id replaces, so a retry of the same URL never duplicates a
        // profile. This write carries the account id and revision of the read
        // above: an account switch or a concurrent save in between is refused.
        const stored = await storeSavedServerProfiles(
            [...read.profiles.filter((p) => p.id !== id), profile],
            false,
            read.userId,
            read.revision,
        );
        return stored.find((p) => p.id === id) ?? profile;
    } catch (error) {
        // The profile list was never written, so a previously saved profile
        // of this id is still exactly as it was. Roll the vault write back
        // out, bound to the same account, so no orphan credential is left
        // behind either; a rollback failure is best effort, the original
        // error below is the report.
        if (secret || secretHandle) {
            try {
                await invoke('delete_credential', {
                    account: `server_${id}`,
                    ...(read.userId === undefined ? {} : { expectedUserId: read.userId }),
                });
            } catch {
                // best-effort rollback
            }
        }
        throw error;
    }
}
