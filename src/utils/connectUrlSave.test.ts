// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { beforeEach, describe, expect, it, vi } from 'vitest';

const invoke = vi.hoisted(() => vi.fn());
const readForWrite = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke }));
vi.mock('./serverProfileStore', () => ({
    readSavedServerProfilesForWrite: readForWrite,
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
});

/** The latest atomic backend call the save made. */
const atomicCall = () => {
    const calls = invoke.mock.calls.filter((c) => c[0] === 'save_launch_url_profile_atomic');
    expect(calls.length).toBeGreaterThan(0);
    return calls[calls.length - 1][1] as Record<string, unknown>;
};

describe('saveLaunchUrlProfile', () => {
    it('saves the protocol default port, never 0, when the URL omits it', async () => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);
        const profile = await saveLaunchUrlProfile(baseRequest, '', undefined);
        expect(profile.port).toBe(22);
        expect(profile.protocol).toBe('sftp');
        expect(profile.hasStoredCredential).toBe(false);
        expect(atomicCall().credentialAccount).toBeNull();
        expect(atomicCall().expectedUserId).toBe(1);
        expect(atomicCall().expectedRevision).toBe('r1');
    });

    it('sends the profile list and the vault credential in one atomic call, bound to the read account', async () => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);
        const profile = await saveLaunchUrlProfile(baseRequest, 'My server', 'hunter2');
        const args = atomicCall();
        expect(args.credentialAccount).toBe(`server_${profile.id}`);
        expect(args.credentialSecret).toBe('hunter2');
        expect(args.secretHandle).toBeNull();
        expect(args.expectedUserId).toBe(1);
        expect(args.expectedRevision).toBe('r1');
        expect(profile.name).toBe('My server');
        expect(profile.hasStoredCredential).toBe(true);
        // Exactly one backend call: the atomic step replaces list+credential.
        expect(invoke).toHaveBeenCalledTimes(1);
    });

    it('reuses the same profile id for the same target, so a retry never duplicates', async () => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: Array<{ id: string }> }) => args.profiles);
        const first = await saveLaunchUrlProfile(baseRequest, '', 'hunter2');
        const second = await saveLaunchUrlProfile(baseRequest, 'Renamed', 'hunter2');
        expect(second.id).toBe(first.id);
        const storedList = atomicCall().profiles as Array<{ id: string }>;
        expect(storedList.filter((p) => p.id === first.id)).toHaveLength(1);
    });

    it('replaces an existing profile of the same target in the same atomic call', async () => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);
        const first = await saveLaunchUrlProfile(baseRequest, 'Original', 'old-secret');
        readForWrite.mockResolvedValue({ profiles: [{ id: first.id, name: 'Original', hasStoredCredential: true }], userId: 1, revision: 'r2' });
        const second = await saveLaunchUrlProfile(baseRequest, 'Renamed', 'new-secret');
        expect(second.id).toBe(first.id);
        const args = atomicCall();
        expect(args.credentialSecret).toBe('new-secret');
        expect(args.expectedRevision).toBe('r2');
        const list = args.profiles as Array<{ id: string; name: string }>;
        expect(list).toHaveLength(1);
        expect(list[0].name).toBe('Renamed');
    });

    it('propagates a refused atomic save (account switched, stale revision, vault locked) without any fallback write', async () => {
        readForWrite.mockResolvedValue({ profiles: [{ id: 'srv_other', name: 'other' }], userId: 1, revision: 'r1' });
        invoke.mockRejectedValue(new Error('ACCOUNT_CHANGED: the active account changed since the read; nothing was saved'));
        await expect(saveLaunchUrlProfile(baseRequest, '', 'hunter2')).rejects.toThrow('ACCOUNT_CHANGED');
        // The backend transaction refused: exactly one call, nothing else written.
        expect(invoke).toHaveBeenCalledTimes(1);
    });

    it('an inline URL password goes to the vault only, never into the profile record', async () => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);
        const withInline = { ...baseRequest, password: 'inline-secret' } as OpenRequest;
        const profile = await saveLaunchUrlProfile(withInline, '', undefined);
        expect(atomicCall().credentialSecret).toBe('inline-secret');
        expect(profile.hasStoredCredential).toBe(true);
        // The profile record itself never carries the secret.
        expect(JSON.stringify(profile)).not.toContain('inline-secret');
    });

    it('stores a launch handle through the backend without any cleartext password crossing IPC', async () => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);
        const withHandle = {
            ...baseRequest,
            options: { launchSecret: '0123456789abcdef0123456789abcdef', bucket: 'b1' },
        } as OpenRequest;
        const profile = await saveLaunchUrlProfile(withHandle, '', undefined);
        const args = atomicCall();
        expect(args.credentialSecret).toBeNull();
        expect(args.secretHandle).toBe('0123456789abcdef0123456789abcdef');
        expect(args.launchTarget).toMatchObject({ protocol: 'sftp', server: 'example.com', port: 22, username: 'bob' });
        expect(args.expectedUserId).toBe(1);
        expect(profile.hasStoredCredential).toBe(true);
        // Neither the handle nor any secret lands in the profile record.
        expect(JSON.stringify(profile.options)).not.toContain('launchSecret');
    });

    it('fails closed when the vault read refuses (locked or account switched)', async () => {
        readForWrite.mockRejectedValue(new Error('STORE_NOT_READY'));
        await expect(saveLaunchUrlProfile(baseRequest, '', 'hunter2')).rejects.toThrow('STORE_NOT_READY');
        expect(invoke).not.toHaveBeenCalled();
    });

    it('merges into an existing profile of the same URL instead of dropping edited fields and stored credentials', async () => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);
        const initial = await saveLaunchUrlProfile(baseRequest, 'Work SFTP', 'hunter2');

        const editedExisting = {
            ...initial,
            initialPath: '/srv/custom',
            localInitialPath: '/home/bob/work',
            color: '#22aa88',
            hasStoredCredential: true,
            aeroCryptOverlay: {
                enabled: true,
                backend: 'rclone-crypt',
                scopePath: '/vault',
            },
            hasStoredAeroCryptPassword: true,
            options: {
                allowScpFallback: false,
                timeout: 45,
            },
        };
        const otherProfile = { id: 'srv_other', name: 'Other', host: 'other.example.com', port: 22, username: 'alice', protocol: 'sftp' };
        readForWrite.mockResolvedValue({ profiles: [otherProfile, editedExisting], userId: 1, revision: 'r2' });

        // Re-save the same URL with no password and no initialPath.
        const saved = await saveLaunchUrlProfile(
            { ...baseRequest, initialPath: undefined, options: { region: 'eu-west-1' } as OpenRequest['options'] },
            '',
            undefined,
        );
        expect(saved.id).toBe(initial.id);
        expect(saved.name).toBe('Work SFTP');
        expect(saved.initialPath).toBe('/srv/custom');
        expect(saved.localInitialPath).toBe('/home/bob/work');
        expect(saved.color).toBe('#22aa88');
        expect(saved.hasStoredCredential).toBe(true);
        expect(saved.aeroCryptOverlay).toEqual(editedExisting.aeroCryptOverlay);
        expect(saved.hasStoredAeroCryptPassword).toBe(true);
        expect(saved.options).toEqual({
            allowScpFallback: false,
            timeout: 45,
            region: 'eu-west-1',
        });
        const args = atomicCall();
        expect(args.credentialAccount).toBeNull();
        expect(args.credentialSecret).toBeNull();
        const list = args.profiles as Array<{ id: string }>;
        expect(list.map((p) => p.id)).toEqual(['srv_other', initial.id]);
    });

    it('lets URL-named initialPath and dialog name override the existing profile while keeping other edits', async () => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);
        const initial = await saveLaunchUrlProfile(baseRequest, 'Old Name', 'hunter2');

        readForWrite.mockResolvedValue({
            profiles: [{
                ...initial,
                initialPath: '/old/path',
                aeroCryptOverlay: { enabled: true, backend: 'rclone-crypt', scopePath: '/enc' },
                hasStoredCredential: true,
            }],
            userId: 1,
            revision: 'r2',
        });

        const updated = await saveLaunchUrlProfile(
            { ...baseRequest, initialPath: '/new/path' },
            'New Name',
            undefined,
        );
        expect(updated.id).toBe(initial.id);
        expect(updated.name).toBe('New Name');
        expect(updated.initialPath).toBe('/new/path');
        expect(updated.hasStoredCredential).toBe(true);
        expect(updated.aeroCryptOverlay).toEqual({ enabled: true, backend: 'rclone-crypt', scopePath: '/enc' });
    });

    it('never carries an overlay or stored credential onto a different host when an existing profile with the same id was retargeted', async () => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);
        const initial = await saveLaunchUrlProfile(baseRequest, 'Work SFTP', 'hunter2');

        const retargeted = {
            ...initial,
            host: 'different-host.example.com',
            hasStoredCredential: true,
            aeroCryptOverlay: { enabled: true, backend: 'rclone-crypt', scopePath: '/secret' },
            hasStoredAeroCryptPassword: true,
        };
        readForWrite.mockResolvedValue({ profiles: [retargeted], userId: 1, revision: 'r2' });

        const saved = await saveLaunchUrlProfile(baseRequest, 'Original Target', undefined);
        expect(saved.id).not.toBe(initial.id);
        expect(saved.host).toBe('example.com');
        expect(saved.hasStoredCredential).toBe(false);
        expect(saved.aeroCryptOverlay).toBeUndefined();
        expect(saved.hasStoredAeroCryptPassword).toBeUndefined();
        const list = atomicCall().profiles as Array<{ id: string; host: string }>;
        expect(list).toHaveLength(2);
        expect(list[0]).toEqual(retargeted);
    });
});
