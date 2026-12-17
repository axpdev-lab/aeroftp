// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)
//
// Tests for the MU-FE partition-aware server-profile choke point. Covers:
//   - happy-path partition write -> PROFILES_CHANGED_EVENT dispatch +
//     legacy localStorage cleanup
//   - STORE_NOT_READY fallback that routes the read/write through the
//     legacy `config_server_profiles` blob (the only path the rest of
//     the frontend may now safely take outside of this module).

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const mockInvoke = vi.fn();
vi.mock('@tauri-apps/api/core', () => ({
    invoke: (cmd: string, args?: unknown) => mockInvoke(cmd, args),
}));

import {
    PROFILES_CHANGED_EVENT,
    loadSavedServerProfiles,
    loadSavedServerProfilesStrict,
    loadSavedServerProfilesWithAccount,
    reloadRestoredServerProfilesWithAccount,
    mergeSavedServerProfile,
    readSavedServerProfilesForWrite,
    reloadRestoredServerProfiles,
    addMigratedServerProfiles,
    revertConvertedProfile,
    withFreshSavedProfiles,
    savedProfilesGeneration,
    storeSavedServerProfiles,
} from './serverProfileStore';
import { unlockUser } from './userPartitions';
import type { ServerProfile } from '../types';

const sampleProfile = (overrides: Partial<ServerProfile> = {}): ServerProfile => ({
    id: 'srv_1',
    name: 'default-sftp',
    host: 'sftp.example.com',
    port: 22,
    username: 'demo',
    protocol: 'sftp',
    initialPath: '/',
    ...overrides,
});

let eventTarget: EventTarget;
let localStoreMap: Map<string, string>;

beforeEach(() => {
    mockInvoke.mockReset();
    eventTarget = new EventTarget();
    localStoreMap = new Map();

    vi.stubGlobal('localStorage', {
        getItem: (key: string) => (localStoreMap.has(key) ? localStoreMap.get(key)! : null),
        setItem: (key: string, value: string) => { localStoreMap.set(key, value); },
        removeItem: (key: string) => { localStoreMap.delete(key); },
        clear: () => { localStoreMap.clear(); },
        key: (i: number) => Array.from(localStoreMap.keys())[i] ?? null,
        get length() { return localStoreMap.size; },
    });

    vi.stubGlobal('window', {
        dispatchEvent: (e: Event) => eventTarget.dispatchEvent(e),
        addEventListener: (t: string, l: EventListener) => eventTarget.addEventListener(t, l),
        removeEventListener: (t: string, l: EventListener) => eventTarget.removeEventListener(t, l),
    });
});

afterEach(() => { vi.unstubAllGlobals(); });

describe('storeSavedServerProfiles', () => {
    it('writes through the user_partitions save command on the happy path', async () => {
        mockInvoke.mockResolvedValueOnce(undefined); // user_partitions_save_active_server_profiles
        const profiles = [sampleProfile()];

        await storeSavedServerProfiles(profiles);

        expect(mockInvoke).toHaveBeenCalledWith(
            'user_partitions_save_active_server_profiles',
            { profiles },
        );
    });

    it('sends a duplicated Jianguoyun profile to the backend with its dav answer under the new id (review on #1712, N1)', async () => {
        const copy = sampleProfile({ id: 'srv_copy', name: 'dav (copy)', protocol: 'webdav', providerId: 'jianguoyun', jianguoyunDavFolder: 'present' } as Partial<ServerProfile>);
        // The backend answers with the list it stored.
        mockInvoke.mockImplementationOnce(async (_cmd: string, args: { profiles: ServerProfile[] }) => args.profiles);
        const stored = await storeSavedServerProfiles([sampleProfile(), copy], false, 7, 'rev-1');
        const sent = (mockInvoke.mock.calls[0][1] as { profiles: ServerProfile[] }).profiles;
        expect(sent.find(p => p.id === 'srv_copy')?.jianguoyunDavFolder).toBe('present');
        expect(stored.find(p => p.id === 'srv_copy')?.jianguoyunDavFolder).toBe('present');
    });

    it('dispatches PROFILES_CHANGED_EVENT after a successful write', async () => {
        mockInvoke.mockResolvedValueOnce(undefined);
        const handler = vi.fn();
        eventTarget.addEventListener(PROFILES_CHANGED_EVENT, handler);

        await storeSavedServerProfiles([sampleProfile()]);

        expect(handler).toHaveBeenCalledTimes(1);
    });

    it('removes the legacy localStorage mirror after a successful write', async () => {
        mockInvoke.mockResolvedValueOnce(undefined);
        localStoreMap.set('aeroftp-saved-servers', JSON.stringify([sampleProfile()]));

        await storeSavedServerProfiles([sampleProfile({ name: 'renamed' })]);

        expect(localStoreMap.has('aeroftp-saved-servers')).toBe(false);
    });

    it('falls back to the guarded legacy write on STORE_NOT_READY and still cleans up + dispatches', async () => {
        const handler = vi.fn();
        eventTarget.addEventListener(PROFILES_CHANGED_EVENT, handler);
        localStoreMap.set('aeroftp-saved-servers', '[]');
        const held = sampleProfile({ name: 'Lab (1)' });
        mockInvoke
            .mockRejectedValueOnce(new Error('STORE_NOT_READY')) // partition save rejects
            .mockResolvedValueOnce([held]); // the backend's legacy write, names settled there

        const stored = await storeSavedServerProfiles([sampleProfile()]);

        expect(stored).toEqual([held]);
        expect(mockInvoke.mock.calls[0][0]).toBe('user_partitions_save_active_server_profiles');
        expect(mockInvoke.mock.calls[1]).toEqual(['user_partitions_store_legacy_server_profiles', { profiles: [sampleProfile()], expectedRevision: undefined }]);
        expect(handler).toHaveBeenCalledTimes(1);
        expect(localStoreMap.has('aeroftp-saved-servers')).toBe(false);
    });

    it('does not swallow a non-fallback error from the partition write', async () => {
        const boom = new Error('disk full');
        mockInvoke.mockRejectedValueOnce(boom);

        await expect(storeSavedServerProfiles([sampleProfile()])).rejects.toBe(boom);
    });

    it('hands the stored list to listeners and counts only writes that landed', async () => {
        // My Servers shows this list at once and drops a re-read that started
        // before it; a failed write must not make a view drop a valid read.
        const handler = vi.fn();
        eventTarget.addEventListener(PROFILES_CHANGED_EVENT, handler);
        const profiles = [sampleProfile({ name: 'renamed' })];
        const before = savedProfilesGeneration();

        mockInvoke.mockRejectedValueOnce(new Error('disk full'));
        await expect(storeSavedServerProfiles(profiles)).rejects.toThrow('disk full');
        expect(savedProfilesGeneration()).toBe(before);
        expect(handler).not.toHaveBeenCalled();

        mockInvoke.mockResolvedValueOnce(undefined);
        await storeSavedServerProfiles(profiles, true);
        expect(savedProfilesGeneration()).toBe(before + 1);
        expect((handler.mock.calls[0][0] as CustomEvent).detail).toEqual({ connectionMetadata: true, profiles });
    });

    it('publishes no list for a write that an account switch overlapped', async () => {
        // The list may belong to the account that was active when the write
        // started; listeners re-read the active one instead.
        const handler = vi.fn();
        eventTarget.addEventListener(PROFILES_CHANGED_EVENT, handler);
        let finishSave!: () => void;
        mockInvoke.mockImplementation((cmd: string) => cmd === 'user_partitions_save_active_server_profiles'
            ? new Promise<void>((resolve) => { finishSave = resolve; })
            : Promise.resolve({ isUnlocked: true, activeUserId: 2 }));
        const before = savedProfilesGeneration();

        const save = storeSavedServerProfiles([sampleProfile()]);
        await unlockUser(2, null);
        finishSave();
        await save;

        expect(savedProfilesGeneration()).toBeGreaterThan(before);
        expect((handler.mock.calls[0][0] as CustomEvent).detail).toEqual({ connectionMetadata: false });
    });
});

describe('loadSavedServerProfiles', () => {
    it('returns the partition payload on the happy path', async () => {
        const profiles = [sampleProfile()];
        // seedLegacyLocalProfilesForPartitionMigration short-circuits because
        // localStorage is empty, so the only invoke is the partition load.
        mockInvoke.mockResolvedValueOnce(profiles);

        const result = await loadSavedServerProfiles();

        expect(result).toEqual(profiles);
        expect(mockInvoke).toHaveBeenCalledWith(
            'user_partitions_load_active_server_profiles',
            undefined,
        );
    });

    it('roundtrips an MTP device profile with deviceFingerprint', async () => {
        // APPENDIX-DEVICE-PROFILES Phase 1: vault load/store must preserve the
        // structured fingerprint (and path fields) for saved MTP devices.
        const mtpProfile = sampleProfile({
            id: 'dev_xperia',
            name: 'Sony Xperia backup',
            host: 'XQ-DQ54',
            port: 0,
            username: '',
            protocol: 'mtp',
            providerId: 'mtp-portable',
            initialPath: '/Internal shared storage/DCIM',
            localInitialPath: '/home/user/PhoneBackup',
            deviceFingerprint: {
                kind: 'mtp',
                serial: 'QV770LUNJD',
                vid: '0FCE',
                pid: '020D',
                model: 'XQ-DQ54',
                canonical: 'mtp:serial=QV770LUNJD',
            },
        });

        mockInvoke.mockResolvedValueOnce(undefined); // partition save
        await storeSavedServerProfiles([mtpProfile]);
        expect(mockInvoke).toHaveBeenCalledWith(
            'user_partitions_save_active_server_profiles',
            { profiles: [mtpProfile] },
        );

        mockInvoke.mockReset();
        mockInvoke.mockResolvedValueOnce([mtpProfile]); // partition load
        const loaded = await loadSavedServerProfiles();

        expect(loaded).toHaveLength(1);
        const row = loaded[0];
        expect(row.protocol).toBe('mtp');
        expect(row.initialPath).toBe('/Internal shared storage/DCIM');
        expect(row.localInitialPath).toBe('/home/user/PhoneBackup');
        expect(row.deviceFingerprint).toEqual({
            kind: 'mtp',
            serial: 'QV770LUNJD',
            vid: '0FCE',
            pid: '020D',
            model: 'XQ-DQ54',
            canonical: 'mtp:serial=QV770LUNJD',
        });
        // Deep equal on the whole profile (JSON vault path is identity for optional fields).
        expect(row).toEqual(mtpProfile);
    });

    it('seeds the legacy vault when local data exists and the vault is empty', async () => {
        const legacy = [sampleProfile({ id: 'srv_legacy', name: 'legacy-row' })];
        localStoreMap.set('aeroftp-saved-servers', JSON.stringify(legacy));

        // seedLegacyLocalProfilesForPartitionMigration probes the legacy
        // vault key first; returning null lets it adopt the localStorage
        // snapshot before the partition load runs.
        mockInvoke
            .mockRejectedValueOnce(new Error('not found')) // get_credential probe
            .mockResolvedValueOnce(undefined)              // store_credential seed
            .mockResolvedValueOnce(legacy);                // partition load

        const result = await loadSavedServerProfiles();

        expect(result).toEqual(legacy);
        expect(localStoreMap.has('aeroftp-saved-servers')).toBe(false);
    });

    it('falls back to the legacy vault read on STORE_NOT_READY', async () => {
        const legacy = [sampleProfile({ id: 'srv_legacy_2' })];

        mockInvoke
            .mockRejectedValueOnce(new Error('STORE_NOT_READY')) // partition load rejects
            .mockResolvedValueOnce(JSON.stringify(legacy));      // legacy get_credential resolves

        const result = await loadSavedServerProfiles();

        expect(result).toEqual(legacy);
        expect(mockInvoke.mock.calls[0][0]).toBe('user_partitions_load_active_server_profiles');
        expect(mockInvoke.mock.calls[1][0]).toBe('get_credential');
        expect(mockInvoke.mock.calls[1][1]).toMatchObject({
            account: 'config_server_profiles',
        });
    });
});

describe('loadSavedServerProfilesStrict', () => {
    // The plain read answers [] for two different states, and a caller that
    // writes the list back cannot tell them apart: persisting [] plus an import
    // over a partition that still holds profiles drops all of them.

    it('returns an empty partition as an empty list, which is a real answer', async () => {
        mockInvoke.mockResolvedValueOnce([]); // partition load, genuinely empty

        await expect(loadSavedServerProfilesStrict()).resolves.toEqual([]);
    });

    it('refuses when the partition is unreachable and the legacy store is empty', async () => {
        mockInvoke
            .mockRejectedValueOnce(new Error('STORE_NOT_READY')) // partition load
            .mockRejectedValueOnce(new Error('not found'));      // legacy get_credential

        await expect(loadSavedServerProfilesStrict()).rejects.toThrow('STORE_NOT_READY');
        // The plain read answers [] to the very same sequence, which is correct
        // for rendering a list and is what made this hole.
        mockInvoke.mockReset();
        mockInvoke
            .mockRejectedValueOnce(new Error('STORE_NOT_READY'))
            .mockRejectedValueOnce(new Error('not found'));
        await expect(loadSavedServerProfiles()).resolves.toEqual([]);
    });

    it('accepts a legacy store that has content, because that is a real answer', async () => {
        const legacy = [sampleProfile({ id: 'srv_legacy', name: 'legacy-row' })];
        mockInvoke
            .mockRejectedValueOnce(new Error('STORE_NOT_READY')) // partition load
            .mockResolvedValueOnce(JSON.stringify(legacy));      // legacy get_credential

        await expect(loadSavedServerProfilesStrict()).resolves.toEqual(legacy);
    });

    it('does not swallow a non-fallback error from the partition read', async () => {
        const boom = new Error('disk full');
        mockInvoke.mockRejectedValueOnce(boom);

        await expect(loadSavedServerProfilesStrict()).rejects.toBe(boom);
    });

    it('keeps the Jianguoyun folder as written when the store cannot answer a settle', async () => {
        // The settle callers in App read through this reader: an unreachable
        // partition with an empty legacy store must reach the resolver as an
        // unreadable list (folder kept), never as a list the profile is
        // missing from, which would strip /dav on an uncertain answer.
        const { resolveSavedKeepWritten } = await import('./legacyStartFolder');
        const deps = (loadProfiles: () => Promise<ServerProfile[]>) => ({
            settle: async () => false,
            loadProfiles,
            endpoint: { host: 'dav.jianguoyun.com/dav', port: 443, scheme: null, username: 'alice', anonymous: false },
            account: { before: 0, now: () => 0 },
        });
        mockInvoke
            .mockRejectedValueOnce(new Error('STORE_NOT_READY'))
            .mockRejectedValueOnce(new Error('not found'));
        await expect(resolveSavedKeepWritten('srv_1', deps(loadSavedServerProfilesStrict))).resolves.toBe(true);
        // Control: the plain reader answers [] to the same sequence, and the
        // resolver then follows the probe answer as for a removed profile.
        mockInvoke.mockReset();
        mockInvoke
            .mockRejectedValueOnce(new Error('STORE_NOT_READY'))
            .mockRejectedValueOnce(new Error('not found'));
        await expect(resolveSavedKeepWritten('srv_1', deps(loadSavedServerProfiles))).resolves.toBe(false);
    });
});

describe('addMigratedServerProfiles', () => {
    it('keeps the list, adds what it lacks, bound to the read just before, and redoes it once', async () => {
        const held = sampleProfile({ id: 'srv_held', name: 'Saved here' });
        const sameId = sampleProfile({ id: 'srv_held', name: 'From the migration' });
        const added = sampleProfile({ id: 'srv_new', name: 'New' });
        mockInvoke
            .mockResolvedValueOnce({ userId: 4, profiles: [], revision: 'r1' })
            .mockRejectedValueOnce(new Error('PROFILES_CHANGED: nothing was saved'))
            .mockResolvedValueOnce({ userId: 4, profiles: [held], revision: 'r2' })
            .mockResolvedValueOnce(undefined);
        await addMigratedServerProfiles([sameId, added]);
        expect(mockInvoke).toHaveBeenLastCalledWith('user_partitions_save_active_server_profiles', {
            profiles: [held, added], expectedUserId: 4, expectedRevision: 'r2',
        });
    });

    it('refuses an account other than the one the migration found them under', async () => {
        mockInvoke.mockReset();
        mockInvoke.mockResolvedValueOnce({ userId: 9, profiles: [], revision: 'r1' });
        await expect(addMigratedServerProfiles([sampleProfile()], 4)).rejects.toThrow('ACCOUNT_CHANGED');
        expect(mockInvoke.mock.calls.some(call => call[0] === 'user_partitions_save_active_server_profiles')).toBe(false);
        mockInvoke.mockReset();
    });

    it('fails without writing when the list cannot be read', async () => {
        mockInvoke.mockReset();
        mockInvoke.mockImplementation(async (command: string) => {
            if (command === 'get_credential') return null;
            if (command === 'user_partitions_load_active_server_profiles_scoped') throw new Error('STORE_NOT_READY');
            if (command === 'user_partitions_read_legacy_server_profiles') {
                return { profiles: [], activeUserId: null, ownerUserId: null, accountsUnknown: false };
            }
            return undefined;
        });
        await expect(addMigratedServerProfiles([sampleProfile()])).rejects.toThrow('STORE_NOT_READY');
        expect(mockInvoke.mock.calls.some(call => call[0] === 'user_partitions_save_active_server_profiles')).toBe(false);
        mockInvoke.mockReset();
    });
});

describe('reloadRestoredServerProfiles', () => {
    it('reads the list the restore stored, writes nothing and tells this window', async () => {
        const stored = [sampleProfile()];
        const handler = vi.fn();
        eventTarget.addEventListener(PROFILES_CHANGED_EVENT, handler);
        mockInvoke.mockReset();
        mockInvoke.mockImplementation(async (command: string) =>
            (command === 'user_partitions_load_active_server_profiles' ? stored : null));
        await expect(reloadRestoredServerProfiles()).resolves.toEqual(stored);
        expect(mockInvoke.mock.calls.some(call => String(call[0]).includes('save_active'))).toBe(false);
        expect(handler).toHaveBeenCalledTimes(1);
        mockInvoke.mockReset();
    });

    it('rejects rather than show an empty list when the partition cannot be read', async () => {
        mockInvoke.mockReset();
        mockInvoke.mockImplementation(async (command: string) => {
            if (command === 'user_partitions_load_active_server_profiles') throw new Error('STORE_NOT_READY');
            return null;
        });
        await expect(reloadRestoredServerProfiles()).rejects.toThrow('STORE_NOT_READY');
        mockInvoke.mockReset();
    });
});

describe('a list read from the legacy store', () => {
    const legacyRead = (overrides: Record<string, unknown> = {}) => ({
        profiles: [sampleProfile({ name: 'from the legacy store' })],
        activeUserId: null,
        ownerUserId: null,
        accountsUnknown: false,
        revision: 'legacy-store:test-revision',
        ...overrides,
    });

    it('goes only to the guarded legacy write, with the list it read, and a refusal stays one', async () => {
        const legacy = [sampleProfile({ name: 'from the legacy store' })];
        mockInvoke.mockImplementation(async (command: string) => {
            // NO_ACTIVE_USER is a CONFIRMED legacy store: the backend says no
            // account exists, so the locked legacy read is the real answer.
            if (command === 'user_partitions_load_active_server_profiles_scoped') throw new Error('NO_ACTIVE_USER');
            if (command === 'user_partitions_read_legacy_server_profiles') return legacyRead({ profiles: legacy });
            return undefined;
        });
        const read = await readSavedServerProfilesForWrite();
        expect(read.profiles).toEqual(legacy);
        expect(read.userId).toBeUndefined();
        expect(read.ownerUnknown).toBe(false);

        const edited = [sampleProfile({ name: 'edited' })];
        mockInvoke.mockReset();
        mockInvoke.mockResolvedValueOnce(edited);
        await storeSavedServerProfiles(edited, false, read.userId, read.revision);
        expect(mockInvoke.mock.calls).toEqual([['user_partitions_store_legacy_server_profiles', { profiles: edited, expectedRevision: 'legacy-store:test-revision' }]]);

        // The partition is reachable by now, or the store holds another list.
        mockInvoke.mockReset();
        mockInvoke.mockRejectedValueOnce(new Error('PROFILES_CHANGED: nothing was saved'));
        await expect(storeSavedServerProfiles(edited, false, read.userId, read.revision)).rejects.toThrow('PROFILES_CHANGED');
        expect(mockInvoke).toHaveBeenCalledTimes(1);
        mockInvoke.mockReset();
    });

    it('binds the list to the account the locked read proves as its owner', async () => {
        const legacy = [sampleProfile({ name: 'from the legacy store' })];
        mockInvoke.mockImplementation(async (command: string) => {
            if (command === 'user_partitions_load_active_server_profiles_scoped') throw new Error('NO_ACTIVE_USER');
            if (command === 'user_partitions_read_legacy_server_profiles') {
                return legacyRead({ profiles: legacy, activeUserId: 7, ownerUserId: 7 });
            }
            return undefined;
        });
        const read = await readSavedServerProfilesForWrite();
        expect(read.userId).toBe(7);
        expect(read.activeUserId).toBe(7);
        expect(read.ownerUnknown).toBe(false);

        // The write carries the captured account, so the backend refuses it
        // once another account is active instead of stamping the list with it.
        const edited = [sampleProfile({ name: 'edited' })];
        mockInvoke.mockReset();
        mockInvoke.mockResolvedValueOnce(edited);
        await storeSavedServerProfiles(edited, false, read.userId, read.revision);
        expect(mockInvoke.mock.calls).toEqual([
            ['user_partitions_store_legacy_server_profiles', { profiles: edited, expectedRevision: 'legacy-store:test-revision', expectedUserId: 7 }],
        ]);
        mockInvoke.mockReset();
    });

    it('refuses with ACCOUNT_CHANGED when the blob owner is not the active account', async () => {
        // The A, B, A switch the two status calls missed: the locked read
        // sees owner B under active A and binds nothing.
        const legacy = [sampleProfile({ name: 'from the legacy store' })];
        mockInvoke.mockImplementation(async (command: string) => {
            if (command === 'user_partitions_load_active_server_profiles_scoped') throw new Error('NO_ACTIVE_USER');
            if (command === 'user_partitions_read_legacy_server_profiles') {
                return legacyRead({ profiles: legacy, activeUserId: 7, ownerUserId: 9 });
            }
            return undefined;
        });
        await expect(readSavedServerProfilesForWrite()).rejects.toThrow('ACCOUNT_CHANGED');
        mockInvoke.mockReset();
    });

    it('refuses with ACCOUNT_CHANGED when an active account has no proven owner', async () => {
        const legacy = [sampleProfile({ name: 'from the legacy store' })];
        mockInvoke.mockImplementation(async (command: string) => {
            if (command === 'user_partitions_load_active_server_profiles_scoped') throw new Error('NO_ACTIVE_USER');
            if (command === 'user_partitions_read_legacy_server_profiles') {
                return legacyRead({ profiles: legacy, activeUserId: 7, ownerUserId: null });
            }
            return undefined;
        });
        await expect(readSavedServerProfilesForWrite()).rejects.toThrow('ACCOUNT_CHANGED');
        mockInvoke.mockReset();
    });

    it('refuses a null locked list instead of re-reading the blob outside the lock', async () => {
        // profiles null is the locked read's answer "no list": the blob is
        // not read again unlocked, so nothing binds account 7.
        mockInvoke.mockImplementation(async (command: string) => {
            if (command === 'user_partitions_load_active_server_profiles_scoped') throw new Error('NO_ACTIVE_USER');
            if (command === 'user_partitions_read_legacy_server_profiles') {
                return { profiles: null, activeUserId: 7, ownerUserId: 7, accountsUnknown: false };
            }
            if (command === 'get_credential') return JSON.stringify([sampleProfile()]);
            return undefined;
        });
        await expect(readSavedServerProfilesForWrite()).rejects.toThrow();
        expect(mockInvoke.mock.calls.some(call => call[0] === 'get_credential')).toBe(false);
        mockInvoke.mockReset();
    });

    it('leaves the list unbound and the owner unknown when the account cannot be read', async () => {
        const legacy = [sampleProfile({ name: 'from the legacy store' })];
        mockInvoke.mockImplementation(async (command: string) => {
            if (command === 'user_partitions_load_active_server_profiles_scoped') throw new Error('NO_ACTIVE_USER');
            if (command === 'user_partitions_read_legacy_server_profiles') {
                return legacyRead({ profiles: legacy, accountsUnknown: true });
            }
            return undefined;
        });
        const read = await readSavedServerProfilesForWrite();
        expect(read.profiles).toEqual(legacy);
        expect(read.userId).toBeUndefined();
        expect(read.activeUserId).toBeUndefined();
        expect(read.ownerUnknown).toBe(true);
        mockInvoke.mockReset();
    });

    it('an UNAVAILABLE owner read (locked vault / unreachable partition) throws instead of posing as a confirmed legacy store', async () => {
        // STORE_NOT_READY / USER_LOCKED mean the owner could not be read. For a
        // WRITE that is a retryable failure, not a legacy answer: returning the
        // legacy blob with no userId would let the write proceed as if the
        // legacy store were confirmed and later trip a false ACCOUNT_CHANGED.
        for (const unavailable of ['STORE_NOT_READY', 'USER_LOCKED']) {
            mockInvoke.mockReset();
            mockInvoke.mockImplementation(async (command: string) => {
                if (command === 'user_partitions_load_active_server_profiles_scoped') throw new Error(unavailable);
                if (command === 'get_credential') return JSON.stringify([sampleProfile()]);
                return undefined;
            });
            await expect(readSavedServerProfilesForWrite()).rejects.toThrow(unavailable);
        }
        mockInvoke.mockReset();
    });
});

describe('a retry after another writer saved', () => {
    it('stops when the account changed, and never writes the first account\'s data on the second', async () => {
        const write = vi.fn(async () => { throw new Error('PROFILES_CHANGED: nothing was saved'); });
        const read = vi.fn()
            .mockResolvedValueOnce({ profiles: [], userId: 4, revision: 'r1' })
            .mockResolvedValueOnce({ profiles: [], userId: 9, revision: 'r9' });
        await expect(withFreshSavedProfiles(write, read)).rejects.toThrow('ACCOUNT_CHANGED');
        expect(write).toHaveBeenCalledTimes(1);
    });

    it('redoes the write once in the same account, on the new read', async () => {
        const write = vi.fn()
            .mockRejectedValueOnce(new Error('PROFILES_CHANGED: nothing was saved'))
            .mockResolvedValueOnce('done');
        const second = { profiles: [], userId: 4, revision: 'r2' };
        const read = vi.fn()
            .mockResolvedValueOnce({ profiles: [], userId: 4, revision: 'r1' })
            .mockResolvedValueOnce(second);
        await expect(withFreshSavedProfiles(write, read)).resolves.toBe('done');
        expect(write).toHaveBeenLastCalledWith(second);
    });
});

describe('revertConvertedProfile', () => {
    const original = sampleProfile({ id: 'orig', name: 'Original' });
    const converted = sampleProfile({ id: 'new', name: 'Converted' });
    const added = sampleProfile({ id: 'added', name: 'Added since' });

    it('puts the original where the converted profile stands and keeps what was added since', () => {
        expect(revertConvertedProfile([converted, added], 'new', original)).toEqual([original, added]);
    });

    it('brings the original back if the converted one is gone, without a second copy', () => {
        expect(revertConvertedProfile([added], 'new', original)).toEqual([added, original]);
        expect(revertConvertedProfile([original, added], 'new', original)).toEqual([original, added]);
    });

    it('stores no id twice, and a convert that kept the id gets the original back in place', () => {
        const heldAgain = sampleProfile({ id: 'orig', name: 'Saved since' });
        expect(revertConvertedProfile([converted, heldAgain], 'new', original)).toEqual([heldAgain]);
        const sameId = sampleProfile({ id: 'orig', name: 'Converted in place' });
        expect(revertConvertedProfile([sameId, added], 'orig', original)).toEqual([original, added]);
    });
});

describe('account-bound profile writes', () => {
    it('reads the list together with the account it belongs to', async () => {
        const profiles = [sampleProfile()];
        mockInvoke.mockResolvedValueOnce({ userId: 4, profiles, revision: 'r1' });

        await expect(readSavedServerProfilesForWrite()).resolves.toEqual({ profiles, userId: 4, revision: 'r1' });
        expect(mockInvoke).toHaveBeenCalledWith('user_partitions_load_active_server_profiles_scoped', undefined);
    });

    it('hands the account to the backend and never falls back to the legacy store', async () => {
        // The legacy blob has no accounts: writing a bound list there would
        // drop the binding the backend refused to honour.
        mockInvoke.mockRejectedValueOnce(new Error('STORE_NOT_READY'));

        await expect(storeSavedServerProfiles([sampleProfile()], false, 4)).rejects.toThrow('STORE_NOT_READY');
        expect(mockInvoke).toHaveBeenCalledTimes(1);
        expect(mockInvoke).toHaveBeenCalledWith('user_partitions_save_active_server_profiles', {
            profiles: [sampleProfile()],
            expectedUserId: 4,
        });
    });

    it('binds a single-profile merge to the account it read', async () => {
        mockInvoke
            .mockResolvedValueOnce({ userId: 4, profiles: [sampleProfile()], revision: 'r1' })
            .mockResolvedValueOnce(undefined);

        await mergeSavedServerProfile('srv_1', profile => ({ ...profile, name: 'merged' }));

        expect(mockInvoke).toHaveBeenLastCalledWith('user_partitions_save_active_server_profiles', {
            profiles: [sampleProfile({ name: 'merged' })],
            expectedUserId: 4,
            expectedRevision: 'r1',
        });
    });

    it('redoes a merge once on the list another writer saved, then reports the conflict', async () => {
        const other = sampleProfile({ id: 'srv_2', name: 'Saved elsewhere' });
        mockInvoke
            .mockResolvedValueOnce({ userId: 4, profiles: [sampleProfile()], revision: 'r1' })
            .mockRejectedValueOnce(new Error('PROFILES_CHANGED: nothing was saved'))
            .mockResolvedValueOnce({ userId: 4, profiles: [sampleProfile(), other], revision: 'r2' })
            .mockResolvedValueOnce(undefined);
        await mergeSavedServerProfile('srv_1', profile => ({ ...profile, name: 'merged' }));
        expect(mockInvoke).toHaveBeenLastCalledWith('user_partitions_save_active_server_profiles', {
            profiles: [sampleProfile({ name: 'merged' }), other],
            expectedUserId: 4,
            expectedRevision: 'r2',
        });

        mockInvoke
            .mockResolvedValueOnce({ userId: 4, profiles: [sampleProfile()], revision: 'r3' })
            .mockRejectedValueOnce(new Error('PROFILES_CHANGED: nothing was saved'))
            .mockResolvedValueOnce({ userId: 4, profiles: [sampleProfile()], revision: 'r4' })
            .mockRejectedValueOnce(new Error('PROFILES_CHANGED: nothing was saved'));
        await expect(mergeSavedServerProfile('srv_1', profile => profile)).rejects.toThrow('PROFILES_CHANGED');
    });

    it('resolves a merge to the list the write stored', async () => {
        // A rename onto a name another profile holds is stored as " (1)": a
        // view that keeps the merge's result must show that name.
        const other = sampleProfile({ id: 'srv_2', name: 'Lab' });
        const stored = [sampleProfile({ name: 'Lab (1)' }), other];
        mockInvoke
            .mockResolvedValueOnce({ userId: 4, profiles: [sampleProfile(), other] })
            .mockResolvedValueOnce(stored);

        await expect(mergeSavedServerProfile('srv_1', profile => ({ ...profile, name: 'Lab' }))).resolves.toEqual(stored);
    });

    it('awaits an updater before writing the merged profile', async () => {
        let release: (profile: ServerProfile) => void = () => {};
        const gate = new Promise<ServerProfile>(resolve => {
            release = resolve;
        });
        mockInvoke
            .mockResolvedValueOnce({ userId: 4, profiles: [sampleProfile()] })
            .mockResolvedValueOnce(undefined);

        const pending = mergeSavedServerProfile('srv_1', () => gate);
        await vi.waitFor(() => {
            expect(mockInvoke).toHaveBeenCalledTimes(1);
        });
        release(sampleProfile({ name: 'queued' }));
        await pending;

        expect(mockInvoke).toHaveBeenLastCalledWith('user_partitions_save_active_server_profiles', {
            profiles: [sampleProfile({ name: 'queued' })],
            expectedUserId: 4,
        });
    });
});

describe('account-aware list reads fall back only on a CONFIRMED legacy store', () => {
    const readers = [
        ['loadSavedServerProfilesWithAccount', loadSavedServerProfilesWithAccount],
        ['reloadRestoredServerProfilesWithAccount', reloadRestoredServerProfilesWithAccount],
    ] as const;

    for (const [name, read] of readers) {
        it(`${name} rejects when the scoped read fails with STORE_NOT_READY even though legacy is readable`, async () => {
            const legacy = [sampleProfile({ name: 'legacy fallback' })];
            mockInvoke.mockImplementation(async (command: string) => {
                if (command === 'user_partitions_load_active_server_profiles_scoped') throw new Error('STORE_NOT_READY');
                if (command === 'get_credential') return JSON.stringify(legacy);
                return undefined;
            });
            // STORE_NOT_READY is UNAVAILABLE, not legacy: the account-aware read
            // must reject rather than return a legacy list with no userId.
            await expect(read()).rejects.toThrow('STORE_NOT_READY');
            mockInvoke.mockReset();
        });

        it(`${name} rejects on USER_LOCKED too`, async () => {
            mockInvoke.mockImplementation(async (command: string) => {
                if (command === 'user_partitions_load_active_server_profiles_scoped') throw new Error('USER_LOCKED');
                if (command === 'get_credential') return JSON.stringify([sampleProfile()]);
                return undefined;
            });
            await expect(read()).rejects.toThrow('USER_LOCKED');
            mockInvoke.mockReset();
        });

        it(`${name} falls back to the legacy list on a CONFIRMED NO_ACTIVE_USER`, async () => {
            const legacy = [sampleProfile({ name: 'confirmed legacy' })];
            mockInvoke.mockImplementation(async (command: string) => {
                if (command === 'user_partitions_load_active_server_profiles_scoped') throw new Error('NO_ACTIVE_USER');
                if (command === 'get_credential') return JSON.stringify(legacy);
                return undefined;
            });
            const result = await read();
            expect(result.profiles).toEqual(legacy);
            expect(result.userId).toBeUndefined();
            mockInvoke.mockReset();
        });
    }
});
