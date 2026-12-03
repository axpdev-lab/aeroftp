// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * "Save to My Servers" from the Connect to URL... dialog: store the profile
 * in the active account's vault-backed list and write the secret only into
 * the encrypted vault under `server_<id>`, never into the profile's options
 * or localStorage. Fail closed: `readSavedServerProfilesForWrite` throws when
 * the vault is locked or the active partition cannot be reached, and the
 * write carries the account id and revision so an account switch or a
 * concurrent save is refused instead of overwriting.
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
    // partition cannot be reached, and the write carries the account id and
    // revision, so a refused save never leaves an orphan vault credential:
    // the profile list is stored FIRST and the secret only after it lands.
    const read = await readSavedServerProfilesForWrite();
    const protocol = (request.protocol ?? 'ftp') as ProviderType;
    const id = profileIdForRequest(request, protocol);
    // The masked field wins over an inline URL password only when the URL has
    // none: the backend already refused both. Either way the secret goes to
    // the vault, never into the profile record.
    const secret = maskedPassword || request.password || '';
    const profile: ServerProfile = {
        id,
        name: name.trim() || request.server || request.protocol || 'server',
        host: request.server ?? '',
        // Never port 0: a URL without a port saves the protocol's default.
        port: request.port ?? connectionProtocol(protocol)?.defaultPort ?? 21,
        username: request.username ?? '',
        hasStoredCredential: !!secret,
        protocol,
        initialPath: request.initialPath ?? undefined,
        providerId: request.providerId ?? undefined,
        options: request.options as ServerProfile['options'],
    };
    // Same id replaces, so a retry of the same URL never duplicates a profile.
    const stored = await storeSavedServerProfiles(
        [...read.profiles.filter((p) => p.id !== id), profile],
        false,
        read.userId,
        read.revision,
    );
    if (secret) {
        try {
            // Bound to the owning account: if the active one changed since
            // the read, the backend refuses instead of writing the secret
            // into the other account's partition.
            await invoke('store_credential', {
                account: `server_${id}`,
                password: secret,
                ...(read.userId === undefined ? {} : { expectedUserId: read.userId }),
            });
        } catch (error) {
            // The profile write already landed: never leave a profile that
            // claims a stored credential the vault refused. Roll the profile
            // back out of a fresh read bound to the SAME account; when even
            // that fails, clear the marker best effort and report the orphan
            // by id, so the failure stays identifiable instead of silently
            // reading as a completed rollback.
            const message = error instanceof Error ? error.message : String(error);
            try {
                const fresh = await readSavedServerProfilesForWrite();
                if (fresh.userId !== read.userId) {
                    throw new Error('ACCOUNT_CHANGED: the active account changed during the save');
                }
                await storeSavedServerProfiles(
                    fresh.profiles.filter((p) => p.id !== id),
                    false,
                    fresh.userId,
                    fresh.revision,
                );
            } catch (rollbackError) {
                try {
                    const fresh = await readSavedServerProfilesForWrite();
                    if (fresh.userId === read.userId) {
                        await storeSavedServerProfiles(
                            fresh.profiles.map((p) => p.id === id ? { ...p, hasStoredCredential: false } : p),
                            false,
                            fresh.userId,
                            fresh.revision,
                        );
                    }
                } catch {
                    // best-effort marker clear: the named error below is the report
                }
                const why = rollbackError instanceof Error ? rollbackError.message : String(rollbackError);
                throw new Error(`${message}; profile ${id} kept without its credential (rollback failed: ${why})`);
            }
            throw error;
        }
    }
    return stored.find((p) => p.id === id) ?? profile;
}
