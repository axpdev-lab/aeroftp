// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import { invoke } from '@tauri-apps/api/core';
import type { ServerProfile } from '../types';
import { secureGet, secureDelete } from './secureStorage';
import { countUnlock } from './unlockCount';

export interface UserMetadata {
    id: number;
    name: string;
    avatarEmoji?: string | null;
    avatarColor?: string | null;
    hasPassphrase: boolean;
    sortOrder: number;
    createdAt: number;
    updatedAt: number;
    lastUnlockedAt?: number | null;
    isActive: boolean;
    isAdmin: boolean;
    // Default / favourite user: the account auto-unlocked on launch. Persisted
    // in the shared user-partitions DB (single-winner), so it round-trips with
    // the CLI `users -i` Fav verb. Only password-free accounts can be default.
    // Per Ehud #311 (D1).
    isDefault: boolean;
}

export interface UserPartitionMigrationReport {
    schemaVersion: string;
    createdDefaultUser: boolean;
    migratedProfiles: number;
    migratedSettingsScopes: number;
    alreadyMigrated: boolean;
}

export interface UserUnlockStatus {
    activeUserId?: number | null;
    unlockedUserId?: number | null;
    isUnlocked: boolean;
    securityReset?: { name: string; keys: string[] }[];
}

export interface UserStorageStats {
    userId: number;
    profileCount: number;
    settingsCount: number;
    encryptedBytes: number;
}

export const initUserPartitions = (): Promise<UserPartitionMigrationReport> =>
    invoke<UserPartitionMigrationReport>('user_partitions_init');

export const listUsers = (): Promise<UserMetadata[]> =>
    invoke<UserMetadata[]>('user_partitions_list_users');

export const loadActiveServerProfiles = (): Promise<ServerProfile[]> =>
    invoke<ServerProfile[]>('user_partitions_load_active_server_profiles');

/** The active account's profiles and that account's id, read together. */
export interface ScopedServerProfiles {
    userId: number;
    profiles: ServerProfile[];
    /** Hands the write-back its check that no other writer saved in between. */
    revision: string;
}

export const loadActiveServerProfilesScoped = (): Promise<ScopedServerProfiles> =>
    invoke<ScopedServerProfiles>('user_partitions_load_active_server_profiles_scoped');

/**
 * Replace the active account's profiles. With `expectedUserId` (from
 * {@link loadActiveServerProfilesScoped}) the backend refuses the write with
 * `ACCOUNT_CHANGED` when another account became active since that read, and
 * with `expectedRevision` (from the same read) with `PROFILES_CHANGED` when
 * another window or process saved since.
 * Resolves to the list stored: a profile saved onto a name another one holds
 * comes back with the first free " (1)", " (2)", ... (`util::profile_name`).
 */
export const saveActiveServerProfiles = (profiles: ServerProfile[], expectedUserId?: number, expectedRevision?: string): Promise<ServerProfile[] | undefined> =>
    invoke<ServerProfile[] | undefined>(
        'user_partitions_save_active_server_profiles',
        expectedUserId === undefined ? { profiles } : { profiles, expectedUserId, expectedRevision },
    );

/**
 * Keep the list in the legacy store, for a partition that could not be reached. The
 * backend refuses with `PROFILES_CHANGED` if it can be reached now, or if the store
 * no longer holds the blob `expectedRevision` was read from, and with
 * `ACCOUNT_CHANGED` if the account the read was bound to (`expectedUserId`) is not
 * the active one any more, including an account that appeared after an
 * account-free read. With a revision the stored list is the request overlaid on
 * the held blob, its secrets restored from it; without one the given list is
 * written as is. Resolves to the list stored, secrets redacted.
 */
export const storeLegacyServerProfiles = (
    profiles: ServerProfile[],
    expectedRevision?: string,
    expectedUserId?: number,
): Promise<ServerProfile[]> =>
    invoke<ServerProfile[]>('user_partitions_store_legacy_server_profiles', {
        profiles,
        expectedRevision,
        ...(expectedUserId === undefined ? {} : { expectedUserId }),
    });

/** The legacy blob, its recorded owner, the active account and its opaque revision, read together under the list lock. */
export interface LegacyServerProfilesRead {
    /** The list with every secret field stripped: the blob keeps them. */
    profiles: ServerProfile[] | null;
    activeUserId?: number | null;
    ownerUserId?: number | null;
    /** The partitions database exists but its active account could not be read. */
    accountsUnknown?: boolean;
    /** `legacy-store:` plus the HMAC of the raw blob bytes: proof of the bytes read, never the bytes. */
    revision: string;
}

export const readLegacyServerProfilesBound = (): Promise<LegacyServerProfilesRead> =>
    invoke<LegacyServerProfilesRead>('user_partitions_read_legacy_server_profiles');

export const addUser = (
    name: string,
    avatarEmoji?: string | null,
    avatarColor?: string | null,
    passphrase?: string | null,
): Promise<UserMetadata> =>
    invoke<UserMetadata>('user_partitions_add_user', {
        name,
        avatarEmoji,
        avatarColor,
        passphrase,
    });

// Duplicate an existing user (GUI mirror of the CLI `users -i` Copy verb,
// Ehud #347). Creates a password-free, non-admin user copying the source's
// avatar and all server profiles, but NO passwords/credentials. `newName` is
// optional — omitted, the backend auto-names it "<source> (copy)". Admin-gated;
// returns USER_LOCKED if the source is a locked, password-protected peer.
export const copyUser = (
    sourceUserId: number,
    newName?: string | null,
): Promise<UserMetadata> =>
    invoke<UserMetadata>('user_partitions_copy_user', { sourceUserId, newName });

// Counts account switches and locks, bumped when one starts and again when it
// settles. A profile list read or written across a change may belong to the
// other account, so its reader compares the count at both ends.
let accountChanges = 0;
export const accountChangeGeneration = (): number => accountChanges;

const accountListeners = new Set<() => void>();
/** Calls `listener` each time {@link accountChangeGeneration} moves, for a view of one account's data. */
export const subscribeAccountChanges = (listener: () => void): (() => void) => {
    accountListeners.add(listener);
    return () => { accountListeners.delete(listener); };
};
const countAccountChange = () => {
    accountChanges += 1;
    accountListeners.forEach(listener => listener());
};

const changingAccount = async <T>(run: () => Promise<T>): Promise<T> => {
    countAccountChange();
    try {
        return await run();
    } finally {
        countAccountChange();
    }
};

export const SECURITY_RESET_EVENT = 'aeroftp-security-reset';

export const unlockUser = async (
    userId: number,
    passphrase?: string | null,
): Promise<UserUnlockStatus> => {
    const status = await changingAccount(() => countUnlock(() => invoke<UserUnlockStatus>('user_partitions_unlock_user', { userId, passphrase })));
    if (status.securityReset?.length) {
        window.dispatchEvent(new CustomEvent(SECURITY_RESET_EVENT, { detail: status.securityReset }));
    }
    return status;
};

export const lockUserSession = (): Promise<void> =>
    changingAccount(() => invoke<void>('user_partitions_lock_session'));

export const getUnlockStatus = (): Promise<UserUnlockStatus> =>
    invoke<UserUnlockStatus>('user_partitions_unlock_status');

/** Resolves to whether the open connection is refused now and needs a reconnect. */
export const changeUserPassphrase = (
    userId: number,
    oldPassphrase?: string | null,
    newPassphrase?: string | null,
): Promise<boolean> =>
    invoke<boolean>('user_partitions_change_passphrase', {
        userId,
        oldPassphrase,
        newPassphrase,
    });

export const renameUser = (userId: number, name: string): Promise<void> =>
    invoke<void>('user_partitions_rename_user', { userId, name });

export const reorderUsers = (userIds: number[]): Promise<void> =>
    invoke<void>('user_partitions_reorder_users', { userIds });

export const deleteUser = (userId: number): Promise<void> =>
    invoke<void>('user_partitions_delete_user', { userId });

export const setUserAdmin = (userId: number, isAdmin: boolean): Promise<void> =>
    invoke<void>('user_partitions_set_admin', { userId, isAdmin });

// Mark (or clear) the default / favourite user auto-unlocked on launch. Stored
// in the shared user-partitions DB so it round-trips with the CLI `users -i`
// Fav verb (single-winner: setting one clears the others). Per Ehud #311 (D1).
export const setDefaultUser = (userId: number, isDefault: boolean): Promise<void> =>
    invoke<void>('user_partitions_set_default_user', { userId, isDefault });

export const setUserAvatar = (
    userId: number,
    avatarEmoji?: string | null,
    avatarColor?: string | null,
): Promise<void> =>
    invoke<void>('user_partitions_set_user_avatar', {
        userId,
        avatarEmoji,
        avatarColor,
    });

/**
 * Destructive admin-only "lost password" recovery for another user.
 * The target's encrypted server_profiles + user_settings are wiped
 * because a fresh DEK cannot decrypt them. The frontend MUST present
 * this with a triple confirmation (data-loss disclosure + new
 * passphrase + re-confirm).
 */
export const adminResetUserPassphrase = (
    userId: number,
    newPassphrase?: string | null,
): Promise<void> =>
    invoke<void>('user_partitions_admin_reset_passphrase', {
        userId,
        newPassphrase,
    });

export const getUserStorageStats = (): Promise<UserStorageStats[]> =>
    invoke<UserStorageStats[]>('user_partitions_storage_stats');

// MU-4: per-user settings (encrypted with the active user's DEK). Scopes
// starting with `__` are blocked at the Rust boundary to keep the legacy
// backup payload unreachable from the public API.

export const getActiveUserSetting = <T = unknown>(scope: string): Promise<T | null> =>
    invoke<T | null>('user_partitions_get_active_setting', { scope });

/**
 * One-time, owner-scoped seed of a per-user setting from a LEGACY GLOBAL vault
 * blob (the pre-multi-user `config_<scope>` written before partitions existed).
 *
 * SECURITY (audit v4.1.0): the legacy blob lives in the single, NON-partitioned
 * CredentialStore, so seeding it into "whoever is active" copied the original
 * user's groups/favourites into any newly-created account that read first. This
 * helper closes that leak:
 *   1. it seeds ONLY when there is a single local user, i.e. the migrated
 *      original account is unambiguously the legitimate owner of the global
 *      blob; the moment a second account exists we can no longer attribute the
 *      data, so we never seed (the data is not lost, just not auto-carried);
 *   2. after the attempt it CONSUMES (deletes) the global blob, so no account
 *      created later can ever seed from it.
 *
 * Returns the seeded value (normalized by `normalize`) or null when nothing was
 * seeded. Fully best-effort: any failure resolves to null without deleting, so a
 * later successful pass can still migrate.
 */
export async function seedActiveSettingFromLegacyGlobal<T>(
    scope: string,
    normalize: (raw: unknown) => T,
    isEmpty: (value: T) => boolean,
): Promise<T | null> {
    try {
        const users = await listUsers();
        // Only the unambiguous single (migrated) owner may inherit the global blob.
        if (users.length !== 1) return null;
        const legacy = await secureGet<unknown>(scope);
        const seeded = normalize(legacy);
        if (!isEmpty(seeded)) {
            await setActiveUserSetting(scope, seeded);
        }
        // Consume the legacy global blob so no future account can seed from it.
        await secureDelete(scope);
        return isEmpty(seeded) ? null : seeded;
    } catch {
        return null;
    }
}

export const setActiveUserSetting = <T = unknown>(scope: string, value: T): Promise<void> =>
    invoke<void>('user_partitions_set_active_setting', { scope, value });

// MU-7: cross-user dedup match metadata. The backend returns only public
// fields about the OTHER user account that already saved the same profile.
// The encrypted profile blob never leaves its owner's partition.
export interface CrossUserDedupMatch {
    userId: number;
    userName: string;
    userAvatarEmoji?: string | null;
    userAvatarColor?: string | null;
}

// Only caller: warnIfSavedByOtherAccount (crossUserDedupWarning.ts), run
// after each save from the connection form.
export const findCrossUserDedup = (
    profile: Record<string, unknown>,
): Promise<CrossUserDedupMatch[]> =>
    invoke<CrossUserDedupMatch[]>('user_partitions_find_cross_user_dedup', { profile });

// N4 (discussion #270): copy/move a saved server profile from the ACTIVE
// account into another user account. The source is always the active user, so
// the caller only supplies the target. `newProfileId` is generated frontend
// side (same `srv_<ts>_<rand>` convention as Duplicate) so the relocated copy
// is independent of the original; the backend copies the `server_<id>`
// credential onto it. A passphrase is required only when the target account is
// protected. When the target already holds the same server a Copy is skipped
// (`alreadyPresent` true, `inserted` false), while a Move always materialises
// the profile in the target (`inserted` true) before removing the source, so it
// can never lose the only copy (#366).
export interface ProfileRelocation {
    sourceProfileId: string;
    newProfileId: string;
    profileName: string;
    targetUserId: number;
    moved: boolean;
    alreadyPresent: boolean;
    inserted: boolean;
    /** Secrets that did not reach the target: the profile will ask for them again. */
    secretsNotCopied?: string[];
}

export const relocateServerProfile = (
    targetUserId: number,
    profileId: string,
    newProfileId: string,
    moveProfile: boolean,
    targetPassphrase?: string | null,
): Promise<ProfileRelocation> =>
    invoke<ProfileRelocation>('user_partitions_relocate_server_profile', {
        targetUserId,
        profileId,
        newProfileId,
        targetPassphrase: targetPassphrase ?? null,
        moveProfile,
    });

const USERS_LIST_CACHE_KEY = 'aeroftp-users-list-cache';
const USERS_LIST_CACHE_VERSION = 1;

export interface CachedUserListEntry {
    id: number;
    name: string;
    avatarEmoji?: string | null;
    avatarColor?: string | null;
    hasPassphrase: boolean;
    sortOrder: number;
    isActive: boolean;
    isAdmin: boolean;
}

interface CachedUserListPayload {
    version: number;
    savedAt: number;
    users: CachedUserListEntry[];
}

const slimEntry = (user: UserMetadata): CachedUserListEntry => ({
    id: user.id,
    name: user.name,
    avatarEmoji: user.avatarEmoji ?? null,
    avatarColor: user.avatarColor ?? null,
    hasPassphrase: user.hasPassphrase,
    sortOrder: user.sortOrder,
    isActive: user.isActive,
    isAdmin: user.isAdmin,
});

export const writeUsersListCache = (users: UserMetadata[]): void => {
    try {
        const payload: CachedUserListPayload = {
            version: USERS_LIST_CACHE_VERSION,
            savedAt: Date.now(),
            users: users.map(slimEntry),
        };
        localStorage.setItem(USERS_LIST_CACHE_KEY, JSON.stringify(payload));
    } catch {
        // localStorage quota / private mode: not critical
    }
};

export const readUsersListCache = (): CachedUserListEntry[] | null => {
    try {
        const raw = localStorage.getItem(USERS_LIST_CACHE_KEY);
        if (!raw) return null;
        const payload = JSON.parse(raw) as CachedUserListPayload;
        if (!payload || payload.version !== USERS_LIST_CACHE_VERSION) return null;
        if (!Array.isArray(payload.users)) return null;
        return payload.users;
    } catch {
        return null;
    }
};

// Boot-time decision for the multi-user lock screen, extracted from App.tsx so
// it can be unit-tested in isolation (discussion #270). Given the user list,
// the backend unlock status, and the saved default account, it returns what the
// boot flow should do:
//   - 'ready'         : enter the app directly, no picker
//   - 'picker'        : show the AccountLockScreen
//   - 'unlockDefault' : silently unlock `userId` (password-free default) then enter
//
// Why the `isUnlocked` branch matters: the backend's user_unlock_status reports a
// persisted password-free *active* user as already unlocked. After a restart the
// default account therefore arrives here as already-unlocked, and without the
// explicit `ready` branch the `!isUnlocked` guard would be false and the picker
// would reappear on every launch (the bug Ehud reported on #270).
export type BootAccountAction =
    | { kind: 'ready' }
    | { kind: 'picker' }
    | { kind: 'unlockDefault'; userId: number };

export const decideBootAccountAction = (
    users: { id: number; hasPassphrase: boolean }[],
    status: { isUnlocked: boolean; unlockedUserId?: number | null },
    defaultAccountId: number | null,
): BootAccountAction => {
    if (users.length === 0) return { kind: 'ready' };
    const singleUserNeedsUnlock =
        users.length === 1 && users[0].hasPassphrase && !status.isUnlocked;
    const finalNeeded = users.length > 1 || singleUserNeedsUnlock;
    if (finalNeeded && defaultAccountId != null) {
        const target = users.find((u) => u.id === defaultAccountId);
        // Only password-free accounts skip the picker; a protected account
        // always shows its prompt so authentication is never bypassed.
        if (target && !target.hasPassphrase) {
            // Already on the default account (the backend reports a persisted
            // password-free active user as unlocked): enter directly.
            if (status.isUnlocked && status.unlockedUserId === target.id) {
                return { kind: 'ready' };
            }
            // Otherwise honor the default on boot: either nobody is unlocked
            // yet, or a *different* account was the last active one (e.g. the
            // star was set on an account other than the current one). The
            // default wins, so switch to it rather than showing the picker.
            return { kind: 'unlockDefault', userId: target.id };
        }
    }
    return finalNeeded ? { kind: 'picker' } : { kind: 'ready' };
};

// Dispatched when the user explicitly asks to return to the AccountLockScreen
// (e.g. from the titlebar UserDropdown "Lock" action). App.tsx listens for this
// and re-arms `accountLockState='needed'` so the L2 picker re-appears with the
// account cards. Behaves as a logout when at least one account has a passphrase.
export const ACCOUNT_LOCK_SCREEN_REQUESTED_EVENT = 'aeroftp-account-lock-screen-requested';

export const dispatchAccountLockScreenRequested = (): void => {
    try {
        window.dispatchEvent(new CustomEvent(ACCOUNT_LOCK_SCREEN_REQUESTED_EVENT));
    } catch {
        // Browserless tests: best effort.
    }
};

// The default account for the welcome-screen skip (discussion #270) now lives
// in the shared user-partitions DB as `UserMetadata.isDefault`, so it
// round-trips with the CLI `users -i` Fav verb (#311). This pure helper reads
// it off the user list the boot flow already loads.
export const defaultUserIdFromList = (users: { id: number; isDefault: boolean }[]): number | null =>
    users.find((u) => u.isDefault)?.id ?? null;

// One-time upgrade path: the default account used to be browser-local
// localStorage (`aeroftp_default_account`). When the DB carries no default yet
// but a valid legacy id points to an existing password-free user, return that
// id so the boot flow can persist it into the DB once (then clear the legacy
// key). Returns null when there is nothing to migrate (DB already has a default,
// no legacy value, or the legacy id is stale / now passphrase-protected).
export const legacyDefaultToMigrate = (
    users: { id: number; hasPassphrase: boolean; isDefault: boolean }[],
    legacyId: number | null,
): number | null => {
    if (legacyId == null) return null;
    if (users.some((u) => u.isDefault)) return null;
    const target = users.find((u) => u.id === legacyId);
    return target && !target.hasPassphrase ? legacyId : null;
};

// Legacy localStorage key for the welcome-screen skip default (pre-#311).
// Retained only for the one-time migration into the DB (see above) and to clear
// stale values; new writes go through `setDefaultUser` (the DB command).
const DEFAULT_ACCOUNT_KEY = 'aeroftp_default_account';

export const readDefaultAccountId = (): number | null => {
    try {
        const raw = localStorage.getItem(DEFAULT_ACCOUNT_KEY);
        if (!raw) return null;
        const n = Number.parseInt(raw, 10);
        return Number.isFinite(n) ? n : null;
    } catch {
        return null;
    }
};

export const writeDefaultAccountId = (id: number | null): void => {
    try {
        if (id == null) {
            localStorage.removeItem(DEFAULT_ACCOUNT_KEY);
        } else {
            localStorage.setItem(DEFAULT_ACCOUNT_KEY, String(id));
        }
    } catch {
        // localStorage quota / private mode: not critical.
    }
};
