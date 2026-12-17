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
import { savedProfileMatchesLaunch } from './launchUrlProfile';
import type { OpenRequest, ServerProfile } from '../types';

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
        readForWrite.mockResolvedValue({ profiles: [first], userId: 1, revision: 'r2' });
        const second = await saveLaunchUrlProfile(baseRequest, 'Renamed', 'hunter2');
        expect(second.id).toBe(first.id);
        const storedList = atomicCall().profiles as Array<{ id: string }>;
        expect(storedList.filter((p) => p.id === first.id)).toHaveLength(1);
    });

    it('replaces an existing profile of the same target in the same atomic call', async () => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);
        const first = await saveLaunchUrlProfile(baseRequest, 'Original', 'old-secret');
        readForWrite.mockResolvedValue({ profiles: [{ ...first, name: 'Original', hasStoredCredential: true }], userId: 1, revision: 'r2' });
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
            { ...baseRequest, initialPath: undefined, options: { allowScpFallback: true, region: 'eu-west-1' } as OpenRequest['options'] },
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

    it('creates a fresh profile when the URL names a different start folder, leaving the saved record byte-identical', async () => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);
        const initial = await saveLaunchUrlProfile(baseRequest, 'Old Name', 'hunter2');

        const existing = {
            ...initial,
            initialPath: '/saved/path',
            aeroCryptOverlay: { enabled: true, kind: 'rclone-crypt', remoteScope: '/enc' },
            hasStoredCredential: true,
        } as ServerProfile;
        readForWrite.mockResolvedValue({ profiles: [existing], userId: 1, revision: 'r2' });

        const saved = await saveLaunchUrlProfile(
            { ...baseRequest, initialPath: '/different/path' },
            'New Name',
            undefined,
        );
        expect(saved.id).not.toBe(initial.id);
        expect(saved.initialPath).toBe('/different/path');
        expect(saved.hasStoredCredential).toBe(false);
        expect(saved.aeroCryptOverlay).toBeUndefined();
        const list = atomicCall().profiles as ServerProfile[];
        expect(list).toHaveLength(2);
        expect(list[0]).toEqual(existing);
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

describe('R1 launch save regressions', () => {
    it.each([
        {
            label: 'HTTPS WebDAV to HTTP',
            protocol: 'webdav',
            server: 'dav.example.com',
            port: 443,
            secureOptions: { webdavScheme: 'https' },
            plainOptions: { webdavScheme: 'http' },
        },
        {
            label: 'TLS FTP to plain FTP',
            protocol: 'ftp',
            server: 'ftp.example.com',
            port: 21,
            secureOptions: { tlsMode: 'explicit' },
            plainOptions: { tlsMode: 'none' },
        },
        {
            label: 'legacy FTP with default TLS to plain FTP',
            protocol: 'ftp',
            server: 'ftp.example.com',
            port: 21,
            secureOptions: {},
            plainOptions: { tlsMode: 'none' },
        },
    ])('isolates a credential and overlay when saving an $label downgrade', async ({ protocol, server, port, secureOptions, plainOptions }) => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);
        const secureRequest = {
            kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true,
            protocol, server, port, username: 'alice', options: secureOptions,
        } as OpenRequest;
        const secure = await saveLaunchUrlProfile(secureRequest, 'Secure', 'saved-secret');
        const existing = {
            ...secure,
            aeroCryptOverlay: { enabled: true, kind: 'rclone-crypt', remoteScope: '/vault' },
            hasStoredAeroCryptPassword: true,
        } as ServerProfile;
        const plainRequest = { ...secureRequest, options: plainOptions } as OpenRequest;
        readForWrite.mockResolvedValue({ profiles: [existing], userId: 1, revision: 'r2' });

        const plain = await saveLaunchUrlProfile(plainRequest, 'Plain', undefined);

        expect(plain.id).not.toBe(secure.id);
        expect(plain.hasStoredCredential).toBe(false);
        expect(plain.aeroCryptOverlay).toBeUndefined();
        expect(plain.hasStoredAeroCryptPassword).toBeUndefined();
        expect(savedProfileMatchesLaunch(existing, plainRequest)).toBe(false);
        expect(savedProfileMatchesLaunch(plain, plainRequest)).toBe(true);
        expect(atomicCall().credentialAccount).toBeNull();
        const list = atomicCall().profiles as ServerProfile[];
        expect(list).toHaveLength(2);
        expect(list.find((p) => p.id === secure.id)).toEqual(existing);
    });

    it.each(['endpoint', 'bucket'] as const)('uses a new credential-free slot when the saved S3 profile removed its %s', async (field) => {
        const request = {
            kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true,
            protocol: 's3', server: 's3.example.com', port: 443, username: 'AKID',
            options: { bucket: 'b1', endpoint: 'https://minio.example.com' },
        } as OpenRequest;
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);
        const initial = await saveLaunchUrlProfile(request, 'Old target', 'saved-secret');
        const editedOptions = { ...(initial.options as Record<string, unknown>) };
        delete editedOptions[field];
        const edited = {
            ...initial,
            options: editedOptions,
            aeroCryptOverlay: { enabled: true, kind: 'rclone-crypt', remoteScope: '/vault' },
            hasStoredAeroCryptPassword: true,
        } as ServerProfile;
        readForWrite.mockResolvedValue({ profiles: [edited], userId: 1, revision: 'r2' });

        const saved = await saveLaunchUrlProfile(request, 'Old target', undefined);

        expect(saved.id).not.toBe(initial.id);
        expect(saved.hasStoredCredential).toBe(false);
        expect(saved.aeroCryptOverlay).toBeUndefined();
        expect(saved.hasStoredAeroCryptPassword).toBeUndefined();
        const list = atomicCall().profiles as ServerProfile[];
        expect(list).toHaveLength(2);
        expect(list.find((p) => p.id === initial.id)).toEqual(edited);
    });

    it('updates a compatible existing slot when an earlier slot is absent', async () => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);
        const initial = await saveLaunchUrlProfile(baseRequest, 'Base', 'saved-secret');
        const retargeted = { ...initial, host: 'different.example.com' } as ServerProfile;
        readForWrite.mockResolvedValue({ profiles: [retargeted], userId: 1, revision: 'r2' });
        const alternate = await saveLaunchUrlProfile(baseRequest, 'Alternate', undefined);
        expect(alternate.id).not.toBe(initial.id);

        const editedAlternate = { ...alternate, name: 'Edited alternate' };
        readForWrite.mockResolvedValue({ profiles: [editedAlternate], userId: 1, revision: 'r3' });
        const retry = await saveLaunchUrlProfile(baseRequest, '', undefined);

        expect(retry.id).toBe(alternate.id);
        expect(retry.name).toBe('Edited alternate');
        const list = atomicCall().profiles as ServerProfile[];
        expect(list).toHaveLength(1);
        expect(list[0].id).toBe(alternate.id);
    });
});

describe('R2 effective target identity', () => {
    it.each([
        { label: 'a missing protocol means FTP, not SFTP', requestPort: 22, missingProtocol: true },
        { label: 'a zero port means the default, not the requested non-default port', requestPort: 2222, missingProtocol: false },
    ])('isolates credentials and overlay when $label', async ({ requestPort, missingProtocol }) => {
        const request = { ...baseRequest, port: requestPort } as OpenRequest;
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);
        const initial = await saveLaunchUrlProfile(request, 'Original target', 'saved-secret');
        const existing = {
            ...initial,
            protocol: missingProtocol ? undefined : initial.protocol,
            port: missingProtocol ? 22 : 0,
            hasStoredCredential: true,
            aeroCryptOverlay: { enabled: true, kind: 'rclone-crypt', remoteScope: '/vault' },
            hasStoredAeroCryptPassword: true,
        } as ServerProfile;
        expect(savedProfileMatchesLaunch(existing, request)).toBe(false);
        readForWrite.mockResolvedValue({ profiles: [existing], userId: 1, revision: 'r2' });

        const saved = await saveLaunchUrlProfile(request, 'Requested target', undefined);

        expect(saved.id).not.toBe(initial.id);
        expect(saved.hasStoredCredential).toBe(false);
        expect(saved.aeroCryptOverlay).toBeUndefined();
        expect(saved.hasStoredAeroCryptPassword).toBeUndefined();
        expect(savedProfileMatchesLaunch(saved, request)).toBe(true);
        const list = atomicCall().profiles as ServerProfile[];
        expect(list).toHaveLength(2);
        expect(list.find((p) => p.id === initial.id)).toEqual(existing);
    });
});

describe('CodeRabbit review regressions', () => {
    it.each(['base', 'suffix'] as const)('never reuses a deleted %s id whose vault credential can remain', async (deletedSlot) => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);
        const initial = await saveLaunchUrlProfile(baseRequest, 'Original', 'residual-secret');
        let deletedId = initial.id;
        let remaining: ServerProfile[] = [];
        if (deletedSlot === 'suffix') {
            const retargeted = { ...initial, host: 'different.example.com' } as ServerProfile;
            readForWrite.mockResolvedValue({ profiles: [retargeted], userId: 1, revision: 'r2' });
            const suffix = await saveLaunchUrlProfile(baseRequest, 'Suffix', 'residual-secret');
            deletedId = suffix.id;
            remaining = [retargeted];
        }

        readForWrite.mockResolvedValue({ profiles: remaining, userId: 1, revision: 'r3' });
        const saved = await saveLaunchUrlProfile(baseRequest, 'Fresh target', undefined);

        expect(saved.id).not.toBe(deletedId);
        expect(saved.hasStoredCredential).toBe(false);
        expect(atomicCall().credentialAccount).toBeNull();
    });

    it('merges a local automatic WebDAV profile with an explicit HTTP launch on a nonstandard port', async () => {
        const existing = {
            id: 'srv_local_auto', name: 'Local DAV', protocol: 'webdav', host: 'localhost', port: 1900,
            username: 'alice', hasStoredCredential: true, options: { webdavScheme: 'auto' },
        } as ServerProfile;
        const request = {
            kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true,
            protocol: 'webdav', server: 'localhost', port: 1900, username: 'alice',
            options: { webdavScheme: 'http' },
        } as OpenRequest;
        readForWrite.mockResolvedValue({ profiles: [existing], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);

        const saved = await saveLaunchUrlProfile(request, '', undefined);

        expect(saved.id).toBe(existing.id);
        expect(saved.hasStoredCredential).toBe(true);
        expect(saved.options?.webdavScheme).toBe('http');
        expect(atomicCall().credentialAccount).toBeNull();
    });

    it('isolates a different effective S3 region and reuses an equal-region live profile', async () => {
        const existing = {
            id: 'srv_manual_s3', name: 'Manual S3', protocol: 's3', host: 's3.amazonaws.com', port: 443,
            username: 'AK', hasStoredCredential: true,
            aeroCryptOverlay: { enabled: true, kind: 'rclone-crypt', remoteScope: '/vault' },
            options: { bucket: 'b1', region: 'eu-west-1' },
        } as ServerProfile;
        const request = {
            kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true,
            protocol: 's3', server: 's3.amazonaws.com', port: 443, username: 'AK',
            options: { bucket: 'b1', region: 'us-east-1' },
        } as OpenRequest;
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);
        readForWrite.mockResolvedValue({ profiles: [existing], userId: 1, revision: 'r1' });

        const different = await saveLaunchUrlProfile(request, 'Other region', undefined);
        expect(different.id).not.toBe(existing.id);
        expect(different.hasStoredCredential).toBe(false);
        expect(different.aeroCryptOverlay).toBeUndefined();
        expect((atomicCall().profiles as ServerProfile[])[0]).toEqual(existing);

        readForWrite.mockResolvedValue({ profiles: [existing], userId: 1, revision: 'r2' });
        const equal = await saveLaunchUrlProfile({ ...request, options: { bucket: 'b1', region: 'eu-west-1' } }, 'Same region', undefined);
        expect(equal.id).toBe(existing.id);
        expect(equal.name).toBe('Same region');
        expect(equal.hasStoredCredential).toBe(true);
        expect(equal.aeroCryptOverlay).toEqual(existing.aeroCryptOverlay);
    });

    it('uses preset and endpoint-aware signing regions before reusing an S3 profile', async () => {
        const existing = {
            id: 'srv_tigris', name: 'Tigris', protocol: 's3', providerId: 'tigris',
            host: 'fly.storage.tigris.dev', port: 443, username: 'AK', hasStoredCredential: true,
            options: { bucket: 'b1' },
        } as ServerProfile;
        const request = {
            kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true,
            protocol: 's3', providerId: 'tigris', server: 'fly.storage.tigris.dev', port: 443, username: 'AK',
            options: { bucket: 'b1', region: 'us-east-1' },
        } as OpenRequest;
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);
        readForWrite.mockResolvedValue({ profiles: [existing], userId: 1, revision: 'r1' });

        const different = await saveLaunchUrlProfile(request, 'Wrong region', undefined);
        expect(different.id).not.toBe(existing.id);
        expect(different.hasStoredCredential).toBe(false);
        expect((atomicCall().profiles as ServerProfile[])[0]).toEqual(existing);

        readForWrite.mockResolvedValue({ profiles: [existing], userId: 1, revision: 'r2' });
        const equal = await saveLaunchUrlProfile({ ...request, options: { bucket: 'b1' } }, 'Same preset region', undefined);
        expect(equal.id).toBe(existing.id);
        expect(equal.hasStoredCredential).toBe(true);
    });

    it('uses an endpoint-template region over a stale stored region', async () => {
        const existing = {
            id: 'srv_spaces', name: 'Spaces', protocol: 's3', providerId: 'digitalocean-spaces',
            host: 'fra1.digitaloceanspaces.com', port: 443, username: 'AK', hasStoredCredential: true,
            options: { bucket: 'b1', region: 'us-east-1' },
        } as ServerProfile;
        const request = {
            kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true,
            protocol: 's3', providerId: 'digitalocean-spaces', server: 'fra1.digitaloceanspaces.com', port: 443, username: 'AK',
            options: { bucket: 'b1', region: 'ams3' },
        } as OpenRequest;
        readForWrite.mockResolvedValue({ profiles: [existing], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);

        const saved = await saveLaunchUrlProfile(request, 'Same endpoint region', undefined);

        expect(saved.id).toBe(existing.id);
        expect(saved.hasStoredCredential).toBe(true);
    });

    it('keeps case-distinct S3 signing regions separate and reuses an exact match', async () => {
        const existing = {
            id: 'srv_region_case', name: 'Lowercase region', protocol: 's3',
            host: 's3.example.com', port: 443, username: 'AK', hasStoredCredential: true,
            options: { bucket: 'b1', region: 'us-east-1' },
        } as ServerProfile;
        const request = {
            kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true,
            protocol: 's3', server: 's3.example.com', port: 443, username: 'AK',
            options: { bucket: 'b1', region: 'US-EAST-1' },
        } as OpenRequest;
        readForWrite.mockResolvedValue({ profiles: [existing], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);

        const different = await saveLaunchUrlProfile(request, 'Uppercase region', undefined);
        expect(different.id).not.toBe(existing.id);
        expect(different.hasStoredCredential).toBe(false);
        expect((atomicCall().profiles as ServerProfile[])[0]).toEqual(existing);

        readForWrite.mockResolvedValue({ profiles: [existing], userId: 1, revision: 'r2' });
        const equal = await saveLaunchUrlProfile({ ...request, options: { bucket: 'b1', region: 'us-east-1' } }, 'Exact region', undefined);
        expect(equal.id).toBe(existing.id);
        expect(equal.hasStoredCredential).toBe(true);
    });

    it.each(['github', 'gitlab'])('uses githubBranch as %s save identity without changing launch matching', async (protocol) => {
        const existing = {
            id: `srv_${protocol}_main`, name: 'Main', protocol, host: 'owner/repo', port: 443,
            username: 'alice', hasStoredCredential: true, options: { githubBranch: 'main' },
        } as ServerProfile;
        const request = {
            kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true,
            protocol, server: 'owner/repo', port: 443, username: 'alice', options: { githubBranch: 'dev' },
        } as OpenRequest;
        readForWrite.mockResolvedValue({ profiles: [existing], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);

        const different = await saveLaunchUrlProfile(request, 'Development', undefined);
        expect(different.id).not.toBe(existing.id);
        expect(different.options?.githubBranch).toBe('dev');
        expect(different.hasStoredCredential).toBe(false);
        expect((atomicCall().profiles as ServerProfile[])[0]).toEqual(existing);

        readForWrite.mockResolvedValue({ profiles: [existing], userId: 1, revision: 'r2' });
        const equal = await saveLaunchUrlProfile({ ...request, options: { githubBranch: 'main' } }, 'Same branch', undefined);
        expect(equal.id).toBe(existing.id);
        expect(equal.options?.githubBranch).toBe('main');
        expect(equal.hasStoredCredential).toBe(true);

        readForWrite.mockResolvedValue({ profiles: [existing], userId: 1, revision: 'r3' });
        const unspecified = await saveLaunchUrlProfile({ ...request, options: {} }, '', undefined);
        expect(unspecified.id).toBe(existing.id);
        expect(unspecified.options?.githubBranch).toBe('main');

        readForWrite.mockResolvedValue({ profiles: [existing], userId: 1, revision: 'r3-empty' });
        const empty = await saveLaunchUrlProfile({ ...request, options: { githubBranch: '' } }, '', undefined);
        expect(empty.id).toBe(existing.id);
        expect(empty.options?.githubBranch).toBe('main');

        const defaultBranch = { ...existing, id: `srv_${protocol}_default`, options: {} } as ServerProfile;
        readForWrite.mockResolvedValue({ profiles: [defaultBranch], userId: 1, revision: 'r4' });
        const explicit = await saveLaunchUrlProfile(request, 'Explicit branch', undefined);
        expect(explicit.id).not.toBe(defaultBranch.id);
        expect((atomicCall().profiles as ServerProfile[])[0]).toEqual(defaultBranch);
    });
});

describe('start folder identity', () => {
    it('merges an equivalent normalized folder without replacing the saved template, and keeps it when the URL omits a folder', async () => {
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);
        const initial = await saveLaunchUrlProfile(baseRequest, 'Work', 'hunter2');
        const existing = { ...initial, initialPath: '/home/{username}/', hasStoredCredential: true } as ServerProfile;
        readForWrite.mockResolvedValue({ profiles: [existing], userId: 1, revision: 'r2' });

        const sameFolder = await saveLaunchUrlProfile({ ...baseRequest, initialPath: '/home/bob/' }, '', undefined);
        expect(sameFolder.id).toBe(existing.id);
        expect(sameFolder.initialPath).toBe('/home/{username}/');
        expect(sameFolder.hasStoredCredential).toBe(true);

        readForWrite.mockResolvedValue({ profiles: [existing], userId: 1, revision: 'r3' });
        const noFolder = await saveLaunchUrlProfile({ ...baseRequest, initialPath: undefined }, '', undefined);
        expect(noFolder.id).toBe(existing.id);
        expect(noFolder.initialPath).toBe('/home/{username}/');
    });

    it('keeps repeated literal template URLs idempotent without losing hand-made template matching', async () => {
        const request = { ...baseRequest, initialPath: '/home/{username}/' } as OpenRequest;
        readForWrite.mockResolvedValue({ profiles: [], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);
        const first = await saveLaunchUrlProfile(request, 'Literal template', 'hunter2');
        expect(first.initialPath).toBe('/home/{username}/');

        readForWrite.mockResolvedValue({ profiles: [first], userId: 1, revision: 'r2' });
        const retry = await saveLaunchUrlProfile(request, '', undefined);
        expect(retry.id).toBe(first.id);
        expect(retry.initialPath).toBe('/home/{username}/');
        expect(atomicCall().profiles as ServerProfile[]).toHaveLength(1);

        const handMade = { ...first, id: 'srv_handmade_template' } as ServerProfile;
        readForWrite.mockResolvedValue({ profiles: [handMade], userId: 1, revision: 'r3' });
        const expanded = await saveLaunchUrlProfile({ ...baseRequest, initialPath: '/home/bob' }, '', undefined);
        expect(expanded.id).toBe(handMade.id);

        readForWrite.mockResolvedValue({ profiles: [handMade], userId: 1, revision: 'r4' });
        const otherUser = await saveLaunchUrlProfile({ ...baseRequest, initialPath: '/home/alice' }, '', undefined);
        expect(otherUser.id).not.toBe(handMade.id);
        expect((atomicCall().profiles as ServerProfile[])[0]).toEqual(handMade);
    });

    it('updates the second of two live profiles on different folders, leaving the first untouched', async () => {
        const first = {
            id: 'srv_first', name: 'First', protocol: 'sftp', host: 'example.com', port: 22,
            username: 'bob', initialPath: '/first', hasStoredCredential: true,
        } as ServerProfile;
        const second = {
            ...first, id: 'srv_second', name: 'Second', initialPath: '/second',
        } as ServerProfile;
        readForWrite.mockResolvedValue({ profiles: [first, second], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);

        const saved = await saveLaunchUrlProfile({ ...baseRequest, initialPath: '/second/' }, 'Second updated', undefined);

        expect(saved.id).toBe(second.id);
        expect(saved.name).toBe('Second updated');
        expect(saved.initialPath).toBe('/second');
        const list = atomicCall().profiles as ServerProfile[];
        expect(list).toHaveLength(2);
        expect(list[0]).toEqual(first);
        expect(list[1]).toMatchObject({ id: second.id, name: 'Second updated', initialPath: '/second' });
    });

    it('creates a new UUID for a hand-made profile on /saved when the link asks for root', async () => {
        const existing = {
            id: 'srv_manual', name: 'Manual', protocol: 'sftp', host: 'example.com', port: 22,
            username: 'bob', initialPath: '/saved', hasStoredCredential: true,
        } as ServerProfile;
        readForWrite.mockResolvedValue({ profiles: [existing], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);

        const saved = await saveLaunchUrlProfile({ ...baseRequest, initialPath: '/' }, 'Root', undefined);

        expect(saved.id).toMatch(/^srv_[0-9a-f-]{36}$/);
        expect(saved.id).not.toBe(existing.id);
        expect(saved.initialPath).toBe('/');
        expect(saved.hasStoredCredential).toBe(false);
        const list = atomicCall().profiles as ServerProfile[];
        expect(list).toHaveLength(2);
        expect(list[0]).toEqual(existing);
    });

    it('creates a separate root profile next to one without a start folder', async () => {
        const existing = {
            id: 'srv_login_folder', name: 'Login folder', protocol: 'sftp', host: 'example.com', port: 22,
            username: 'bob', initialPath: undefined, hasStoredCredential: true,
        } as ServerProfile;
        readForWrite.mockResolvedValue({ profiles: [existing], userId: 1, revision: 'r1' });
        invoke.mockImplementation(async (_cmd: string, args: { profiles: unknown[] }) => args.profiles);

        const saved = await saveLaunchUrlProfile({ ...baseRequest, initialPath: '/' }, 'Root', undefined);

        expect(saved.id).not.toBe(existing.id);
        expect(saved.initialPath).toBe('/');
        expect(saved.hasStoredCredential).toBe(false);
        const list = atomicCall().profiles as ServerProfile[];
        expect(list).toHaveLength(2);
        expect(list[0]).toEqual(existing);
    });
});
