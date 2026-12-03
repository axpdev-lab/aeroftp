// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { beforeEach, describe, expect, it, vi } from 'vitest';

const invoke = vi.hoisted(() => vi.fn());
const readForWrite = vi.hoisted(() => vi.fn());
const storeProfiles = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke }));
vi.mock('./serverProfileStore', () => ({
    readSavedServerProfilesForWrite: readForWrite,
    storeSavedServerProfiles: storeProfiles,
}));

import { saveLaunchUrlProfile } from './connectUrlSave';
import type { OpenRequest } from '../types';

const baseRequest: OpenRequest = {
    kind: 'remoteUrl',
    path: 'sftp://bob@example.com/reports',
    folder: '/reports',
    name: '',
    isDir: true,
    protocol: 'sftp',
    server: 'example.com',
    username: 'bob',
};

beforeEach(() => {
    invoke.mockReset();
    readForWrite.mockReset();
    storeProfiles.mockReset();
});

describe('saveLaunchUrlProfile', () => {
    it('saves the protocol default port, never 0, when the URL omits it', async () => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        storeProfiles.mockImplementation(async (profiles) => profiles);
        const profile = await saveLaunchUrlProfile(baseRequest, '', undefined);
        expect(profile.port).toBe(22);
        expect(profile.protocol).toBe('sftp');
        expect(profile.hasStoredCredential).toBe(false);
        expect(invoke).not.toHaveBeenCalledWith('store_credential', expect.anything());
    });

    it('writes the secret to the vault FIRST, bound to the owning account, then stores the profile', async () => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        storeProfiles.mockImplementation(async (profiles) => profiles);
        invoke.mockResolvedValue(undefined);
        const profile = await saveLaunchUrlProfile(baseRequest, 'My server', 'hunter2');
        const cred = invoke.mock.calls.find((c) => c[0] === 'store_credential');
        expect(cred).toBeDefined();
        expect(cred![1]).toEqual({ account: `server_${profile.id}`, password: 'hunter2', expectedUserId: 1 });
        expect(invoke.mock.invocationCallOrder[0]).toBeLessThan(storeProfiles.mock.invocationCallOrder[0]);
        expect(profile.name).toBe('My server');
        expect(profile.hasStoredCredential).toBe(true);
    });

    it('reuses the same profile id for the same target, so a retry never duplicates', async () => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        storeProfiles.mockImplementation(async (profiles) => profiles);
        invoke.mockResolvedValue(undefined);
        const first = await saveLaunchUrlProfile(baseRequest, '', 'hunter2');
        const second = await saveLaunchUrlProfile(baseRequest, 'Renamed', 'hunter2');
        expect(second.id).toBe(first.id);
        const storedList = storeProfiles.mock.calls[1][0] as Array<{ id: string }>;
        expect(storedList.filter((p) => p.id === first.id)).toHaveLength(1);
    });

    it('rolls the vault credential back out when the profile write is refused after it landed', async () => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        storeProfiles.mockRejectedValue(new Error('PROFILES_CHANGED'));
        invoke.mockResolvedValue(undefined);
        await expect(saveLaunchUrlProfile(baseRequest, '', 'hunter2')).rejects.toThrow('PROFILES_CHANGED');
        // Credential written first, then the rollback removes it, both bound
        // to the account the read came from; the profile list was never written.
        expect(invoke.mock.calls.map((c) => c[0])).toEqual(['store_credential', 'delete_credential']);
        expect(invoke.mock.calls[1][1]).toEqual({ account: invoke.mock.calls[0][1].account, expectedUserId: 1 });
        expect(storeProfiles).toHaveBeenCalledTimes(1);
    });

    it('leaves nothing written when the vault credential write fails (locked, or account switched)', async () => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        storeProfiles.mockImplementation(async (profiles) => profiles);
        invoke.mockRejectedValue(new Error('VAULT_LOCKED'));
        await expect(saveLaunchUrlProfile(baseRequest, 'My server', 'hunter2')).rejects.toThrow('VAULT_LOCKED');
        // The profile list is never written and there is no credential to
        // roll back: nothing was stored anywhere, and the error stays the report.
        expect(invoke.mock.calls.map((c) => c[0])).toEqual(['store_credential']);
        expect(storeProfiles).not.toHaveBeenCalled();
    });

    it('keeps a previously saved profile of the same target when the credential write is refused', async () => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        storeProfiles.mockImplementation(async (profiles) => profiles);
        invoke.mockResolvedValue(undefined);
        const first = await saveLaunchUrlProfile(baseRequest, 'Original', 'old-secret');
        // Second save of the same target, now with the account switched
        // before the credential write: the backend refuses (ACCOUNT_CHANGED).
        readForWrite.mockResolvedValue({ profiles: [{ id: first.id, name: 'Original', hasStoredCredential: true }], userId: 1, revision: 'r2' });
        invoke.mockReset();
        invoke.mockRejectedValue(new Error('ACCOUNT_CHANGED: the active account changed since the read; nothing was stored'));
        const err = await saveLaunchUrlProfile(baseRequest, 'Renamed', 'new-secret').catch((e) => String(e));
        expect(err).toMatch(/ACCOUNT_CHANGED/);
        // The profile list is never touched: the previous profile is retained,
        // not removed, and its old credential was not overwritten either.
        expect(storeProfiles).toHaveBeenCalledTimes(1);
        expect(invoke.mock.calls.map((c) => c[0])).toEqual(['store_credential']);
    });

    it('writes no profile and no credential when the account switches before the credential write', async () => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        storeProfiles.mockImplementation(async (profiles) => profiles);
        invoke.mockRejectedValue(new Error('ACCOUNT_CHANGED: the active account changed since the read; nothing was stored'));
        await expect(saveLaunchUrlProfile(baseRequest, '', 'hunter2')).rejects.toThrow('ACCOUNT_CHANGED');
        expect(storeProfiles).not.toHaveBeenCalled();
        expect(invoke.mock.calls.map((c) => c[0])).toEqual(['store_credential']);
    });

    it('an inline URL password goes to the vault only, never into the profile record', async () => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        storeProfiles.mockImplementation(async (profiles) => profiles);
        invoke.mockResolvedValue(undefined);
        const withInline = { ...baseRequest, password: 'inline-secret' } as OpenRequest;
        const profile = await saveLaunchUrlProfile(withInline, '', undefined);
        const cred = invoke.mock.calls.find((c) => c[0] === 'store_credential');
        expect(cred).toBeDefined();
        expect(cred![1]).toEqual({ account: `server_${profile.id}`, password: 'inline-secret', expectedUserId: 1 });
        expect(profile.hasStoredCredential).toBe(true);
        // The profile record itself never carries the secret.
        expect(JSON.stringify(profile)).not.toContain('inline-secret');
    });

    it('stores a launch handle through the backend without any cleartext password crossing IPC', async () => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        storeProfiles.mockImplementation(async (profiles) => profiles);
        invoke.mockResolvedValue(undefined);
        const withHandle = {
            ...baseRequest,
            options: { launchSecret: '0123456789abcdef0123456789abcdef', bucket: 'b1' },
        } as OpenRequest;
        const profile = await saveLaunchUrlProfile(withHandle, '', undefined);
        const cred = invoke.mock.calls.find((c) => c[0] === 'store_credential');
        expect(cred).toBeDefined();
        expect(cred![1].password).toBe('');
        expect(cred![1].secretHandle).toBe('0123456789abcdef0123456789abcdef');
        expect(cred![1].launchTarget).toMatchObject({ protocol: 'sftp', server: 'example.com', port: 22, username: 'bob' });
        expect(cred![1].expectedUserId).toBe(1);
        expect(profile.hasStoredCredential).toBe(true);
        // Neither the handle nor any secret lands in the profile record.
        expect(JSON.stringify(profile.options)).not.toContain('launchSecret');
    });

    it('fails closed when the vault read refuses (locked or account switched)', async () => {
        readForWrite.mockRejectedValue(new Error('STORE_NOT_READY'));
        await expect(saveLaunchUrlProfile(baseRequest, '', 'hunter2')).rejects.toThrow('STORE_NOT_READY');
        expect(storeProfiles).not.toHaveBeenCalled();
        expect(invoke).not.toHaveBeenCalled();
    });
});
