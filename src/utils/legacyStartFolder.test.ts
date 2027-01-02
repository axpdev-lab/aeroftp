import { describe, expect, it, vi } from 'vitest';
import { savedCredentialOf } from './savedCredentialConnect';
import { transformWithOxc } from 'vite';
import appSource from '../App.tsx?raw';
import cases from '../shared/start-and-scope-cases.json';
import localHostCases from '../shared/local-host-cases.json';
import endpointCases from '../shared/endpoint-cases.json';
import s3EndpointCases from '../shared/s3-endpoint-cases.json';
import type { ServerProfile } from '../types';
import { SETTLE_WAIT_LIMIT_MS, captureIsOf, connectEndpoint, destinationKey, endpointUrl, isLocalOrFilenHost, keepWrittenForConnect, profileKeepsWrittenStart, profileKeepsWrittenStartAt, profileScanRoot, profileStartAndScope, readServerField, resolveSavedKeepWritten, s3EffectiveEndpoint, sameDestination, scanCaptureAfterReconnect, scanCaptureOf, providerRootsAtInitialPath, sameEndpoint, startAndScope, webdavConnectUrl, webdavSchemeUrl, webdavUserNameRefused, type SavedKeepWrittenDeps } from './legacyStartFolder';
import { tabConnectFolder } from './tabReopenFolder';
import { usedScanRoot } from './protonPaths';
import { SCAN_INCOMPLETE_MARKER, compareOutcome, describeScanIncompleteError, isScanIncompleteError } from './scanCompleteness';
import PROVIDER_COMMANDS_RS from '../../src-tauri/src/provider_commands.rs?raw';
import { CONNECT_CANCELLED_MARKER } from './connectCancel';
import { profileOverlayScope } from './cryptScope';
import { aeroCloudBase, profileRoot } from '../components/CloudSetupWizard';

type Case = {
    case: string;
    providerIds: string[];
    user: string;
    initialPath?: string;
    remoteScope?: string;
    host?: string;
    bound?: boolean;
    davFolder?: string;
    template?: boolean;
    start: string;
    scope: string;
    startIsRoot?: boolean;
};

const profileOf = (c: Case, providerId: string): ServerProfile => ({
    id: 'p', name: 'p', host: c.host ?? '', port: 443, protocol: 'webdav',
    providerId, username: c.user,
    ...(c.initialPath !== undefined ? { initialPath: c.initialPath } : {}),
    ...(c.remoteScope !== undefined
        ? { aeroCryptOverlay: { enabled: true, kind: 'rclone-crypt', remoteScope: c.remoteScope } }
        : c.bound ? { aeroCryptOverlay: { enabled: true, kind: 'rclone-crypt' } } : {}),
    ...(c.davFolder !== undefined ? { jianguoyunDavFolder: c.davFolder as 'present' | 'absent' } : {}),
} as ServerProfile);

// A binding that names a folder is enabled, as the profile form saves it;
// `bound` binds one with no folder of its own; `davFolder: 'present'` is the
// server's answer that a real `dav` folder exists: both keep the folder.
const boundOf = (c: Case): boolean => c.remoteScope !== undefined || !!c.bound || c.davFolder === 'present';

describe('startAndScope (src/shared/start-and-scope-cases.json, run by the Rust twin too)', () => {
    const table = cases.cases as Case[];

    it('reads the start folder and the overlay folder of every case by one rule', () => {
        expect(table.length).toBeGreaterThanOrEqual(20);
        let runs = 0;
        for (const c of table) {
            for (const id of c.providerIds) {
                const label = `${c.case} (${id})`;
                const results = [profileStartAndScope(profileOf(c, id))];
                if (!c.template) results.push(startAndScope(c.initialPath, c.remoteScope, id, c.user, c.host ?? '', boundOf(c)));
                for (const r of results) {
                    // A legacy root comes back as null so the WebDAV
                    // auto-detect drives; an unset start as it came.
                    if (c.startIsRoot) expect(r.start, label).toBeNull();
                    else expect(r.start ?? '', label).toBe(c.start);
                    expect(r.scope, label).toBe(c.scope);
                }
                runs += 1;
            }
        }
        expect(runs).toBeGreaterThanOrEqual(30);
    });

    it('gives the overlay anchor and the AeroCloud folders the same reading', () => {
        for (const c of cases.cases as Case[]) {
            for (const id of c.providerIds) {
                const label = `${c.case} (${id})`;
                const profile = profileOf(c, id);
                expect(profileOverlayScope(profile), label).toBe(c.scope);
                // AeroCloud works under the start folder, '' for the root.
                expect(profileRoot(profile), label).toBe(c.start.replace(/\/+$/, '').trim() === '' ? '' : c.start.replace(/\/+$/, ''));
                // With no folder of its own the overlay sits at the start
                // folder, so the AeroCloud base is that folder.
                if (c.remoteScope === undefined) expect(aeroCloudBase(profile), label).toBe(profileRoot(profile));
            }
        }
    });
});

describe('profileKeepsWrittenStart', () => {
    const base = { initialPath: '/dav/', providerId: 'jianguoyun', host: 'https://dav.jianguoyun.com/dav', username: 'a@b.c' } as ServerProfile;

    it('keeps the written start folder on an enabled binding or a "present" answer only', () => {
        expect(profileKeepsWrittenStart(base)).toBe(false);
        expect(profileKeepsWrittenStart({ ...base, jianguoyunDavFolder: 'absent' })).toBe(false);
        expect(profileKeepsWrittenStart({ ...base, jianguoyunDavFolder: 'present' })).toBe(true);
        expect(profileKeepsWrittenStart({
            ...base,
            aeroCryptOverlay: { enabled: true, kind: 'rclone-crypt' },
            jianguoyunDavFolder: 'absent',
        })).toBe(true);
    });

    it('keeps /dav as written through profileStartAndScope on "present", reads root otherwise', () => {
        expect(profileStartAndScope({ ...base, jianguoyunDavFolder: 'present' }).start).toBe('/dav/');
        expect(profileStartAndScope(base).start).toBeNull();
        expect(profileStartAndScope({ ...base, jianguoyunDavFolder: 'absent' }).start).toBeNull();
    });
});

describe('keepWrittenForConnect', () => {
    const base = { initialPath: '/dav/', providerId: 'jianguoyun', host: 'https://dav.jianguoyun.com/dav', username: 'a@b.c' } as ServerProfile;

    it('uses the certain probe answer over the stored field, the stored field only when there is none', () => {
        // A fresh "absent" beats a stale stored "present" (the record failed).
        expect(keepWrittenForConnect(false, { ...base, jianguoyunDavFolder: 'present' })).toBe(false);
        expect(keepWrittenForConnect(true, { ...base, jianguoyunDavFolder: 'absent' })).toBe(true);
        expect(keepWrittenForConnect(true, base)).toBe(true);
        expect(keepWrittenForConnect(false, base)).toBe(false);
        // No answer: the stored field decides, as before.
        expect(keepWrittenForConnect(null, { ...base, jianguoyunDavFolder: 'present' })).toBe(true);
        expect(keepWrittenForConnect(null, { ...base, jianguoyunDavFolder: 'absent' })).toBe(false);
        expect(keepWrittenForConnect(null, base)).toBe(false);
        // An enabled binding keeps the folder whatever the answer says.
        const bound = { ...base, aeroCryptOverlay: { enabled: true, kind: 'rclone-crypt' } } as ServerProfile;
        expect(keepWrittenForConnect(false, bound)).toBe(true);
        expect(keepWrittenForConnect(null, bound)).toBe(true);
    });
});

describe('resolveSavedKeepWritten', () => {
    const davProfile = {
        id: 'srv_dav', name: 'Dav', host: 'https://dav.jianguoyun.com/dav', port: 443,
        protocol: 'webdav', providerId: 'jianguoyun', username: 'a@b.c', initialPath: '/dav/',
    } as ServerProfile;
    // The endpoint of davProfile, the one most connects open.
    const SAME = { host: 'https://dav.jianguoyun.com/dav', port: null, scheme: null, username: 'a@b.c' };
    // A connect that began in the account still active, no switch since.
    const SAME_ACCOUNT = { before: 4, now: () => 4 };
    const resolve = (
        id: string | undefined,
        deps: Omit<SavedKeepWrittenDeps, 'endpoint' | 'account'> & Partial<Pick<SavedKeepWrittenDeps, 'account'>>,
        endpoint: SavedKeepWrittenDeps['endpoint'] = SAME,
    ) => resolveSavedKeepWritten(id, { account: SAME_ACCOUNT, ...deps, endpoint });

    it('cancels a connect whose account changed before its profile read, so no other account\'s profile is paired with it', async () => {
        // The settle and the list are the active account's: a switch that
        // landed while the settle ran (here, during the list read) would
        // pair the other account's profile, answer and binding with this
        // connect's parameters. The same id in both accounts is possible
        // (a backup imported twice, a URL saved twice).
        const otherAccount = { ...davProfile, jianguoyunDavFolder: 'present' as const, aeroCryptOverlay: { enabled: true } } as unknown as ServerProfile;
        let generation = 4;
        const switching = { before: 4, now: () => generation };
        const loadProfiles = vi.fn(async () => { generation += 2; return [otherAccount]; });
        await expect(resolve('srv_dav', { settle: async () => true, loadProfiles, account: switching }))
            .rejects.toThrow(CONNECT_CANCELLED_MARKER);
        // A switch still running when the connect began (odd generation).
        await expect(resolve('srv_dav', { settle: async () => true, loadProfiles: async () => [davProfile], account: { before: 5, now: () => 5 } }))
            .rejects.toThrow(CONNECT_CANCELLED_MARKER);
        // Control: the same account throughout reads its own profile.
        await expect(resolve('srv_dav', { settle: async () => true, loadProfiles: async () => [davProfile] })).resolves.toBe(true);
    });

    it('reads the profiles only after the settle answer lands, and a "present" answer keeps /dav', async () => {
        let release!: (answer: boolean | null) => void;
        const settle = vi.fn(() => new Promise<boolean | null>((resolve) => { release = resolve; }));
        const loadProfiles = vi.fn(async () => [davProfile]);
        const pending = resolve('srv_dav', { settle, loadProfiles });
        await Promise.resolve();
        expect(settle).toHaveBeenCalledWith('srv_dav');
        expect(loadProfiles).not.toHaveBeenCalled();
        release(true);
        await expect(pending).resolves.toBe(true);
        expect(loadProfiles).toHaveBeenCalledTimes(1);
    });

    it('keeps nothing for a connect with no saved profile, without calling either dependency', async () => {
        const settle = vi.fn(async () => true);
        const loadProfiles = vi.fn(async () => [davProfile]);
        await expect(resolve(undefined, { settle, loadProfiles })).resolves.toBe(false);
        expect(settle).not.toHaveBeenCalled();
        expect(loadProfiles).not.toHaveBeenCalled();
    });

    it('reads a settle failure and an unreadable list the way the old closure did', async () => {
        const stored = { ...davProfile, jianguoyunDavFolder: 'present' as const };
        // A probe that fails for any reason but a cancel falls back to the stored field.
        await expect(resolve('srv_dav', {
            settle: async () => { throw new Error('vault locked'); },
            loadProfiles: async () => [stored],
        })).resolves.toBe(true);
        // With no answer, a list that cannot be read counts as keeping the folder.
        await expect(resolve('srv_dav', {
            settle: async () => null,
            loadProfiles: async () => { throw new Error('vault locked'); },
        })).resolves.toBe(true);
        // With no answer, a profile that is not in the list keeps nothing.
        await expect(resolve('srv_missing', {
            settle: async () => null,
            loadProfiles: async () => [davProfile],
        })).resolves.toBe(false);
    });

    it('keeps the folder when the list cannot be read, and follows a certain answer for a profile gone from it', async () => {
        // Without the list an enabled binding cannot be ruled out (one turned
        // on after the probe read its profile), so even "absent" keeps the
        // folder as written.
        const unreadable = async () => { throw new Error('vault locked'); };
        await expect(resolve('srv_dav', { settle: async () => false, loadProfiles: unreadable }))
            .resolves.toBe(true);
        await expect(resolve('srv_dav', { settle: async () => true, loadProfiles: unreadable }))
            .resolves.toBe(true);
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles: unreadable }))
            .resolves.toBe(true);
        // A readable list without the profile: the certain answer decides.
        await expect(resolve('srv_missing', { settle: async () => true, loadProfiles: async () => [davProfile] }))
            .resolves.toBe(true);
        await expect(resolve('srv_missing', { settle: async () => false, loadProfiles: async () => [davProfile] }))
            .resolves.toBe(false);
    });

    it('keeps the folder as written when the profile read rejects, and treats a really empty list as missing', async () => {
        // A reader that rejects is an unreadable list: it keeps the folder as
        // written whatever the answer, even "absent" (which would strip /dav
        // for a missing profile). A reader that answers [] for real is a
        // missing profile, so the certain answer decides.
        const reject = async (): Promise<ServerProfile[]> => { throw new Error('STORE_NOT_READY'); };
        await expect(resolve('srv_dav', { settle: async () => false, loadProfiles: reject })).resolves.toBe(true);
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles: reject })).resolves.toBe(true);
        await expect(resolve('srv_dav', { settle: async () => false, loadProfiles: async () => [] })).resolves.toBe(false);
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles: async () => [] })).resolves.toBe(false);
        await expect(resolve('srv_dav', { settle: async () => true, loadProfiles: async () => [] })).resolves.toBe(true);
    });

    it('reads the stored answer only for the endpoint the profile names', async () => {
        // A stored "present" for /one/dav says nothing about a form that
        // connects to /two/dav: with no probe answer (the backend gives none
        // for another endpoint) the stored answer is not used there.
        const stored = { ...davProfile, host: 'https://files.example.test/one/dav', jianguoyunDavFolder: 'present' as const };
        const other = { host: 'https://files.example.test/two/dav', port: null, scheme: null, username: 'a@b.c' };
        const same = { host: 'https://files.example.test/one/dav', port: null, scheme: null, username: 'a@b.c' };
        const loadProfiles = async () => [stored];
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles }, other)).resolves.toBe(false);
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles }, { ...same, username: 'b@c.d' })).resolves.toBe(false);
        // Without a scheme the port field chooses the service: another port
        // is another endpoint, and a profile saved with no port is the
        // connect's default 443.
        const bare = { ...stored, host: 'files.example.test/one/dav', port: undefined } as unknown as ServerProfile;
        const bareAt = (port: number) => connectEndpoint({ server: 'files.example.test/one/dav', port, username: 'a@b.c' });
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles: async () => [bare] }, bareAt(443))).resolves.toBe(true);
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles: async () => [bare] }, bareAt(8443))).resolves.toBe(false);
        // With a scheme and no port in the URL authority, the port field moves
        // the port: another field is another endpoint, the same field (or its
        // default 443) is the same one.
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles: async () => [{ ...stored, port: 8443 } as ServerProfile] }, same)).resolves.toBe(false);
        const sameField = { host: 'https://files.example.test/one/dav', port: 8443, scheme: null, username: 'a@b.c' };
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles: async () => [{ ...stored, port: 8443 } as ServerProfile] }, sameField)).resolves.toBe(true);
        // The WebDAV scheme of a bare host chooses the service too: a form
        // that connects over http does not read the answer saved for the
        // https default, and an explicit https on 443 is that default.
        const schemeAt = (webdavScheme: 'http' | 'https') =>
            connectEndpoint({ server: 'files.example.test/one/dav', port: 443, username: 'a@b.c', options: { webdavScheme } });
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles: async () => [bare] }, schemeAt('http'))).resolves.toBe(false);
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles: async () => [bare] }, schemeAt('https'))).resolves.toBe(true);
        // A port change with the scheme unchanged is another endpoint too:
        // two non-default ports both resolve to https, and an explicit https
        // on 8443 is not the https default on 443.
        const bareOn = (port: number) => ({ ...bare, port } as ServerProfile);
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles: async () => [bareOn(8443)] }, bareAt(8444))).resolves.toBe(false);
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles: async () => [bareOn(8443)] }, bareAt(8443))).resolves.toBe(true);
        const httpsOn = (port: number) => connectEndpoint({ server: 'files.example.test/one/dav', port, username: 'a@b.c', options: { webdavScheme: 'https' } });
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles: async () => [bare] }, httpsOn(8443))).resolves.toBe(false);
        // The case of the scheme and the host name is not another endpoint;
        // the case of the path is.
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles }, { ...same, host: 'HTTPS://Files.Example.TEST/one/dav' })).resolves.toBe(true);
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles }, { ...same, host: 'https://files.example.test/ONE/dav' })).resolves.toBe(false);
        // The same endpoint still reads it.
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles }, same)).resolves.toBe(true);
        // An enabled binding keeps the folder whatever the endpoint.
        const bound = { ...stored, aeroCryptOverlay: { enabled: true } } as unknown as ServerProfile;
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles: async () => [bound] }, other)).resolves.toBe(true);
    });

    it('reads an explicit default port as the omitted one, a non-default port as another endpoint', async () => {
        const stored = { ...davProfile, jianguoyunDavFolder: 'present' as const };
        const loadProfiles = async () => [stored];
        // `https://host/dav` and `https://host:443/dav` open the same
        // service, and so does a bare host on port 443 with https.
        const explicit443 = { host: 'https://dav.jianguoyun.com:443/dav', port: null, scheme: null, username: 'a@b.c' };
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles }, explicit443)).resolves.toBe(true);
        const bare443 = connectEndpoint({ server: 'dav.jianguoyun.com/dav', port: 443, username: 'a@b.c' });
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles }, bare443)).resolves.toBe(true);
        // A non-default port is another endpoint, spelled or bare.
        const explicit8443 = { host: 'https://dav.jianguoyun.com:8443/dav', port: null, scheme: null, username: 'a@b.c' };
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles }, explicit8443)).resolves.toBe(false);
        const bare8443 = connectEndpoint({ server: 'dav.jianguoyun.com/dav', port: 8443, username: 'a@b.c' });
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles }, bare8443)).resolves.toBe(false);
        // http's default is 80, not 443.
        const http80 = { host: 'http://dav.jianguoyun.com:80/dav', port: null, scheme: null, username: 'a@b.c' };
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles }, http80)).resolves.toBe(false);
    });

    it('reads an anonymous connect as another endpoint than the authenticated one (review on #1712, M08)', () => {
        const authenticated = connectEndpoint({ server: 'https://dav.jianguoyun.com/dav', username: 'a@b.c', options: {} });
        const anonymous = connectEndpoint({ server: 'https://dav.jianguoyun.com/dav', username: 'a@b.c', options: { anonymous: true } });
        expect(anonymous.anonymous).toBe(true);
        expect(authenticated.anonymous).toBe(false);
        expect(sameEndpoint(anonymous, authenticated)).toBe(false);
        expect(sameEndpoint(authenticated, anonymous)).toBe(false);
        expect(sameEndpoint(anonymous, connectEndpoint({ host: 'https://dav.jianguoyun.com/dav', username: 'a@b.c', options: { anonymous: true } }))).toBe(true);
    });

    it('reads the anonymous option as the provider reads it, `true` or `"true"`, in both directions (review on #1712, D4)', async () => {
        const at = (anonymous: unknown) => connectEndpoint({ server: 'https://dav.jianguoyun.com/dav', username: 'a@b.c', options: anonymous === undefined ? {} : { anonymous } });
        const on: unknown[] = [true, 'true'];
        const off: unknown[] = [false, 'false', undefined];
        for (const value of on) expect(at(value).anonymous, String(value)).toBe(true);
        for (const value of off) expect(at(value).anonymous, String(value)).toBe(false);
        // An anonymous profile, either spelling, is never the authenticated
        // connect's endpoint, nor the other way round; the settle gave no
        // answer, so only the stored one could open `/dav/`.
        for (const saved of on) {
            for (const connect of off) {
                const profile = { ...davProfile, options: { anonymous: saved } as unknown as { anonymous?: boolean }, jianguoyunDavFolder: 'present' as const };
                await expect(resolve('srv_dav', { settle: async () => null, loadProfiles: async () => [profile] }, at(connect)), `${saved} <- ${connect}`).resolves.toBe(false);
                const reverse = { ...davProfile, options: (connect === undefined ? {} : { anonymous: connect }) as unknown as { anonymous?: boolean }, jianguoyunDavFolder: 'present' as const };
                await expect(resolve('srv_dav', { settle: async () => null, loadProfiles: async () => [reverse] }, at(saved)), `${connect} <- ${saved}`).resolves.toBe(false);
            }
        }
        // Same mode in either spelling: one endpoint, the stored answer holds.
        const stored = { ...davProfile, options: { anonymous: 'true' } as unknown as { anonymous?: boolean }, jianguoyunDavFolder: 'present' as const };
        await expect(resolve('srv_dav', { settle: async () => null, loadProfiles: async () => [stored] }, at(true))).resolves.toBe(true);
    });

    it('reads a trailing slash on the collection path as the same endpoint, in both directions', async () => {
        // The WebDAV builder trims trailing slashes, so `/dav` and `/dav/`
        // open one collection: the stored answer is read for either spelling.
        for (const [saved, connect] of [
            ['https://dav.jianguoyun.com/dav', 'https://dav.jianguoyun.com/dav/'],
            ['https://dav.jianguoyun.com/dav/', 'https://dav.jianguoyun.com/dav'],
        ]) {
            const loadProfiles = async () => [{ ...davProfile, host: saved, jianguoyunDavFolder: 'present' as const }];
            const at = (host: string, username = 'a@b.c') => ({ host, port: null, scheme: null, username });
            await expect(resolve('srv_dav', { settle: async () => null, loadProfiles }, at(connect))).resolves.toBe(true);
            // Another path, port or login stays another endpoint.
            await expect(resolve('srv_dav', { settle: async () => null, loadProfiles }, at('https://dav.jianguoyun.com/dav2/'))).resolves.toBe(false);
            await expect(resolve('srv_dav', { settle: async () => null, loadProfiles }, at('https://dav.jianguoyun.com:8443/dav/'))).resolves.toBe(false);
            await expect(resolve('srv_dav', { settle: async () => null, loadProfiles }, at(connect, 'b@c.d'))).resolves.toBe(false);
        }
        expect(endpointUrl({ host: 'dav.jianguoyun.com/dav/', port: 443, scheme: null, username: null }))
            .toBe('https://dav.jianguoyun.com/dav');
        expect(endpointUrl({ host: 'https://dav.jianguoyun.com/dav/?x=1', port: null, scheme: null, username: null }))
            .toBe('https://dav.jianguoyun.com/dav?x=1');
    });

    it('reads a settle that never answers as unknown at the limit, so the connect goes on', async () => {
        vi.useFakeTimers();
        try {
            const stored = { ...davProfile, jianguoyunDavFolder: 'present' as const };
            const pending = resolve('srv_dav', {
                settle: () => new Promise<boolean | null>(() => {}),
                loadProfiles: async () => [stored],
            });
            await vi.advanceTimersByTimeAsync(SETTLE_WAIT_LIMIT_MS);
            // Unknown: the stored answer for this endpoint decides.
            await expect(pending).resolves.toBe(true);
        } finally {
            vi.useRealTimers();
        }
    });

    it('propagates a connect cancellation: the connect must not go on', async () => {
        const loadProfiles = vi.fn(async () => [davProfile]);
        await expect(resolve('srv_dav', {
            settle: async () => { throw new Error(CONNECT_CANCELLED_MARKER); },
            loadProfiles,
        })).rejects.toThrow(CONNECT_CANCELLED_MARKER);
        expect(loadProfiles).not.toHaveBeenCalled();
    });
});

describe('endpointUrl default port of a WebDAV preset', () => {
    const filen = (server: string, port: number | null, providerId: string | null = 'filen-desktop-webdav') =>
        endpointUrl(connectEndpoint({ server, port, providerId, username: 'u' }));

    it('reads a written or unset port 0 as the preset default, as the Rust builder does', () => {
        expect(filen('local.webdav.filen.io:0/dav', 8443)).toBe('http://local.webdav.filen.io:1900/dav');
        expect(filen('local.webdav.filen.io/dav', null)).toBe('http://local.webdav.filen.io:1900/dav');
        expect(filen('local.webdav.filen.io/dav', 0)).toBe('http://local.webdav.filen.io:1900/dav');
    });

    it('keeps a real port and the 443 default of a connect with no preset port', () => {
        expect(filen('local.webdav.filen.io/dav', 443)).toBe('https://local.webdav.filen.io/dav');
        expect(filen('local.webdav.filen.io:0/dav', null, null)).toBe('https://local.webdav.filen.io/dav');
        expect(filen('local.webdav.filen.io/dav', null, 'ftp')).toBe('https://local.webdav.filen.io/dav');
    });
});

describe('endpointUrl trailing slash trim', () => {
    const at = (host: string) => endpointUrl({ host, port: null, scheme: null, username: null });

    it('trims a trailing slash run and keeps a query after the path and an interior run', () => {
        expect(at('https://dav.example.test/dav/')).toBe('https://dav.example.test/dav');
        expect(at('https://dav.example.test/dav//')).toBe('https://dav.example.test/dav');
        expect(at('https://dav.example.test/dav/?x=1')).toBe('https://dav.example.test/dav?x=1');
        expect(at('https://dav.example.test/a//b/')).toBe('https://dav.example.test/a//b');
        expect(at('https://dav.example.test/dav')).toBe('https://dav.example.test/dav');
    });

    it('finishes fast on a host with 100000 trailing slashes', () => {
        const host = `https://dav.example.test/dav${'/'.repeat(100000)}`;
        const started = performance.now();
        expect(at(host)).toBe('https://dav.example.test/dav');
        expect(performance.now() - started).toBeLessThan(1000);
    });
});

describe('profileScanRoot', () => {
    it('scans the root when the start folder is a legacy Nextcloud root, not the legacy path again', () => {
        expect(profileScanRoot('/remote.php/dav/files/alice/', 'murena', 'alice', 'https://murena.io', false)).toBe('/');
    });

    it('scans the root of an old-preset Jianguoyun profile, the folder it now opens', () => {
        expect(profileScanRoot('/dav/', 'jianguoyun', 'a@b.c', 'https://dav.jianguoyun.com/dav', false)).toBe('/');
        expect(profileScanRoot('/dav', 'jianguoyun', 'a@b.c', 'https://dav.jianguoyun.com/dav/', false)).toBe('/');
    });

    it('scans the start folder the connection opens otherwise', () => {
        expect(profileScanRoot('/remote.php/dav/files/alice/Docs/', 'murena', 'alice', 'https://murena.io', false))
            .toBe('/remote.php/dav/files/alice/Docs/');
        // Bound, the old-preset folder is kept, and so is the scan.
        expect(profileScanRoot('/dav/', 'jianguoyun', 'a@b.c', 'https://dav.jianguoyun.com/dav', true)).toBe('/dav/');
        // Under a server URL without /dav, /dav is a folder of its own.
        expect(profileScanRoot('/dav/', 'jianguoyun', 'a@b.c', 'https://dav.jianguoyun.com', false)).toBe('/dav/');
        expect(profileScanRoot('', 'murena', 'alice', 'https://murena.io', false)).toBe('/');
    });
});

describe('profileKeepsWrittenStartAt', () => {
    // The used-storage scan of a live connection reads a saved profile's
    // stored answer only when the profile names the endpoint that connection
    // opened: a Quick Connect to the same bare host on another port matches
    // the profile, but the answer is about the saved port's service.
    const saved = {
        host: 'files.example.test/dav', port: 8443, username: 'a@b.c',
        jianguoyunDavFolder: 'present' as const, aeroCryptOverlay: undefined,
    };
    const live = (port: number) => connectEndpoint({ server: 'files.example.test/dav', port, username: 'a@b.c' });

    it('scans the account root for a live connection to another port', () => {
        expect(profileKeepsWrittenStartAt(saved, live(443))).toBe(false);
        expect(profileScanRoot('/dav/', 'jianguoyun', 'a@b.c', saved.host, profileKeepsWrittenStartAt(saved, live(443)))).toBe('/');
    });

    it('scans the real dav folder for the endpoint the answer is about', () => {
        expect(profileKeepsWrittenStartAt(saved, live(8443))).toBe(true);
        expect(profileScanRoot('/dav/', 'jianguoyun', 'a@b.c', saved.host, profileKeepsWrittenStartAt(saved, live(8443)))).toBe('/dav/');
    });

    it('keeps the folder of an enabled binding whatever the endpoint', () => {
        const bound = { ...saved, jianguoyunDavFolder: undefined, aeroCryptOverlay: { enabled: true } } as unknown as Parameters<typeof profileKeepsWrittenStartAt>[0];
        expect(profileKeepsWrittenStartAt(bound, live(443))).toBe(true);
    });
});

describe('the GUI connects', () => {
    // Exercise both initial payloads and the Quick Connect projection that becomes
    // targetSession.connectionParams. A restore carries a different initial_path.
    it.each([
        ['quick', '/photos', '/photos'],
        ['quick', '/photos', '/other'],
        ['launch', '/photos', '/other'],
        ['resume', '/photos', '/other'],
        ['quick', undefined, ''],
        ['saved', undefined, ''],
        ['saved', '/photos', '/photos'],
    ] as const)('retains the saved start on restore (%s, profile %s, opened %s)', async (kind, initialPath, opened) => {
        const block = (from: string, to: string) => {
            const start = appSource.indexOf(from);
            const end = appSource.indexOf(to, start);
            if (start < 0 || end < 0) throw new Error(`Missing App block ${from}`);
            return appSource.slice(start, end);
        };
        const body = `
            const protocol = 'webdav', heldProbeToken = null, savedHeldProbeToken = null;
            const connectScope = { step: f => f() };
            const buildProviderParams = async (effectiveParams, initialPath) => ({
                effectiveParams,
                providerParams: {
                    ${block('profile_start: effectiveParams.', 'server: effectiveParams.server,')}
                    initial_path: initialPath,
                },
            });
            let effectiveParams = { protocol, providerId: 'jianguoyun' };
            const match = { id: 'p', initialPath };
            let connectionParams;
            if (kind !== 'saved') {
                const qcTemplateResolved = opened || null, resolvedRemoteDir = qcTemplateResolved;
                if (kind === 'launch') {
                    const params = effectiveParams;
                    ${block('params.savedServerId = match.id;', 'params.displayName = match.name;')}
                } else if (kind === 'resume') {
                    const profile = match, password = '', proto = protocol, options = {}, passwordStaysInRust = true;
                    const connectToFtp = params => { effectiveParams = params; };
                    ${block('await connectToFtp({\n        server: profile.host,', 'return waitForLiveProfile(')}
                } else {
                    ${block('if (match) effectiveParams =', '} catch { /* best-effort profile linkage')}
                }
                ${block('const providerPayload = await buildProviderParams({ ...effectiveParams', 'setConnectionParams(effectiveParams);')}
                ${block('const sessionParams: ConnectionParams = {', 'if (await createSession(')}
                connectionParams = sessionParams;
            } else {
                const normalizedParams = { ...effectiveParams, savedServerId: match.id }, resolvedSavedInitialPath = opened || null;
                ${block('const providerPayload = await connectScope.step(() => buildProviderParams({ ...normalizedParams', 'const providerParams = providerPayload.providerParams;')}
                connectionParams = connectedParams;
            }
            const targetSession = { connectionParams: JSON.parse(JSON.stringify(connectionParams)), remotePath: '/photos/2026' };
            let connectParams = targetSession.connectionParams;
            const folder = tabConnectFolder(targetSession, protocol, null);
            ${block('const providerPayload = await connectScope.step(() => buildProviderParams(connectParams, folder', 'const openedParams = providerPayload.effectiveParams;')}
            return providerPayload.providerParams;
        `;
        const { code } = await transformWithOxc(body, 'restore-profile.ts');
        const restore = new Function('savedCredentialOf', 'tabConnectFolder', 'kind', 'initialPath', 'opened', `return (async () => { ${code} })()`);
        expect(await restore(savedCredentialOf, tabConnectFolder, kind, initialPath, opened)).toEqual({
            profile_start: initialPath ?? '',
            initial_path: '/photos/2026',
        });
    });

    // Both connects that open a profile's start folder read it through
    // startAndScope, the rule the overlay folder is read with
    // (profileOverlayScope). A connect that passed the start folder as
    // written put a hosted Nextcloud root in one spelling and the overlay
    // folder in another.
    const CONNECTS = [
        { template: 'qcTemplateResolved', input: 'providerStartFolder', start: 'resolvedRemoteDir', params: 'effectiveParams', bound: 'qcBound' },
        { template: 'templateResolved', input: 'savedProviderStartFolder', start: 'resolvedSavedInitialPath', params: 'normalizedParams', bound: 'savedBound' },
    ];

    it.each(CONNECTS)('reads the start folder through startAndScope ($start)', ({ template, input, start, params, bound }) => {
        const at = appSource.indexOf(`const ${template} = ${input};`);
        expect(at, template).toBeGreaterThan(0);
        const call = appSource.indexOf('buildProviderParams(', at);
        const block = appSource.slice(at, appSource.indexOf(';', call));
        expect(block).toMatch(new RegExp(
            `const ${start} = startAndScope\\(\\s*${template},\\s*null,\\s*${params}\\.providerId,\\s*${params}\\.username,\\s*${params}\\.server,\\s*${bound},\\s*\\)\\.start;`,
        ));
        // The keep-written answer is resolved by the shared helper, which
        // probes the saved profile's server before reading the profile list.
        expect(block).toMatch(new RegExp(`${bound} = await .*resolveSavedKeepWritten\\(${params}\\.savedServerId`));
        expect(block).toContain(`}, ${start},`);
    });

    it('opens every other connect on a folder a session already had', () => {
        // The other callers reconnect to the folder a live or restored tab
        // stood in, which was opened through startAndScope.
        const args = [...appSource.matchAll(/buildProviderParams\(\s*(\w+|\{ \.\.\.\w+, profileStart: [^}]+\}),\s*([^,)]+)/g)].map(m => m[2].trim());
        expect(args.sort()).toEqual([
            'currentRemotePath || null',
            // The tab switch: the tab's folder, or the profile's start folder
            // read by the same rule (`tabReopenFolder.ts`).
            'folder',
            'resolvedRemoteDir',
            'resolvedSavedInitialPath',
        ]);
        // The third reads, by the same rule, the folder a launch falls back to
        // when its own folder cannot be listed (review 6405880415).
        expect([...appSource.matchAll(/(?<!\w)startAndScope\(/g)]).toHaveLength(3);
        expect(appSource).toMatch(/const ordinaryStart = startAndScope\(\s*connectStartFolder\(effectiveParams\.savedServerId \? effectiveParams\.profileStart \?\? '' : '', effectiveParams\.username\),\s*null,/);
    });

    it('reads the saved profiles through the strict reader in both settle callers, so an unreadable store rejects', () => {
        // The plain reader answers [] when the active store is not ready and
        // the legacy list is empty, which the resolver reads as a missing
        // profile. The strict reader rejects in that state, so the resolver
        // takes its unreadable branch and keeps the folder as written.
        expect([...appSource.matchAll(/loadProfiles: \(\) => loadSavedServerProfilesStrict\(\)/g)]).toHaveLength(2);
        expect(appSource).not.toMatch(/loadProfiles: \(\) => loadSavedServerProfiles\(\),/);
        expect(appSource).toContain('loadSavedServerProfilesStrict,');
    });

    it('maps the folder binding refusal to the scan incomplete marker the compare handler fails closed on', () => {
        // The Rust compare maps an unknown folder binding to the same marker
        // as its other fail-closed refusals, instead of propagating the bare
        // refusal that the GUI fell back to flat rows on.
        expect(PROVIDER_COMMANDS_RS).toContain('fn dav_folder_for_compare(');
        expect(PROVIDER_COMMANDS_RS).toContain('dav_folder_for_compare(&dav_folder)?');
        expect(PROVIDER_COMMANDS_RS).not.toContain('dav_folder.current()?');
        // The GUI refuses that error: no rows, a blocking refused state.
        const refusal = `${SCAN_INCOMPLETE_MARKER}: The folder this connection opened could not be confirmed. Reconnect and sync again`;
        expect(isScanIncompleteError(refusal)).toBe(true);
        const refused = describeScanIncompleteError(refusal);
        expect(refused).not.toContain(SCAN_INCOMPLETE_MARKER);
        expect(compareOutcome({ rows: 1 }, refused)).toEqual({ compareResult: null, compareRefused: refused, compareIdle: true });
        // Control: the bare refusal without the marker is not a refusal.
        expect(isScanIncompleteError('The folder this connection opened could not be confirmed. Reconnect and sync again')).toBe(false);
        // The provider compare handler branches on the marker before its flat fallback.
        const handlerStart = appSource.indexOf("isProviderConn ? 'provider_compare_directories' : 'compare_directories',");
        const handler = appSource.slice(handlerStart, appSource.indexOf('compareOutcome(resolved, refused)', handlerStart));
        expect(handler).toContain('} else if (isScanIncompleteError(err)) {');
        expect(handler.indexOf('isScanIncompleteError(err)')).toBeLessThan(handler.indexOf("appliedCompareFilters('flat'"));
    });
});

describe('tab scan capture (review on #1712, M12)', () => {
    const endpoint = { host: 'https://dav.jianguoyun.com/dav', port: null, scheme: null, username: 'a@b.c' };
    it('travels from each connect into its own tab and is stored on the reconnected tab before it refreshes its quota', () => {
        const create = appSource.slice(appSource.indexOf('  const createSession = async'), appSource.indexOf('  // Favicon detection'));
        expect(create).toContain('scanCapture: ScanCapture | null = null');
        expect(create).toContain('scanCapture,');
        // Both provider connects hand their own capture to createSession,
        // with the login folder they landed in when given no folder.
        expect(appSource).toMatch(/providerReplacedAt,\n\s*tabScanCapture,\n/);
        expect(appSource).toMatch(/savedProviderReplacedAt,\n\s*savedTabScanCapture,\n/);
        // A Quick Connect with no id keeps its login folder too.
        expect(appSource).toContain('const tabScanCapture: ScanCapture | null = launchFellBack\n          ? { ...scanCaptureOf(effectiveParams, startFolder || \'/\'), start: response.current_path }\n          : !resolvedRemoteDir\n            ? { ...(providerScanCapture ?? scanCaptureOf(effectiveParams, \'/\')), start: response.current_path }\n            : providerScanCapture;');
        expect(appSource).toContain('const savedTabScanCapture: ScanCapture | null = savedScanCapture && !resolvedSavedInitialPath\n                      ? { ...savedScanCapture, start: response.current_path }\n                      : savedScanCapture;');
        const sw = appSource.slice(appSource.indexOf('  const switchSession = async'), appSource.indexOf('  const closeSession = useLatestCallback'));
        const store = sw.indexOf('remotePath: response.current_path, scanCapture, connectionParams: tabParams }');
        const quota = sw.indexOf('fetchStorageQuota(protocol, tabParams, { newConnection: true, tab: quotaTabOf({ ...targetSession, connectionParams: tabParams, scanCapture }, response.current_path) })');
        expect(store).toBeGreaterThan(0);
        expect(store).toBeLessThan(quota);
    });

    it('recaptures the scan root for the folder a real reconnect opened, and keeps the old capture on a live slot reuse', () => {
        const params = { protocol: 'webdav', server: 'https://dav.jianguoyun.com/dav', username: 'a@b.c' };
        const tab = { savedServerId: 'P', scanCapture: scanCaptureOf(params, '/photos') };
        // A tab that navigated to /photos/2026 and really reconnects: the
        // provider opens /photos/2026 as its root, so the capture names it
        // and the scan request uses the opened folder, not /photos resolved
        // under the new root.
        const recaptured = scanCaptureAfterReconnect(tab, '/photos/2026', false, params);
        expect(recaptured).toEqual(scanCaptureOf(params, '/photos/2026'));
        expect(tab.scanCapture.root).toBe('/photos');
        expect(usedScanRoot({ currentRemotePath: '/photos/2026', automatic: false, protocol: 'webdav', profileRoot: recaptured?.root }))
            .toBe('/photos/2026');
        // A live slot reuse opened nothing new: the original capture stands.
        expect(scanCaptureAfterReconnect(tab, '/photos/2026', true, params)).toBe(tab.scanCapture);
        // A reconnect that opened no provider-api folder keeps the capture too.
        expect(scanCaptureAfterReconnect(tab, null, false, params)).toBe(tab.scanCapture);
        expect(scanCaptureAfterReconnect({ scanCapture: null }, '/photos/2026', false, params)).toBeNull();
    });

    it('recaptures in switchSession for the folder its provider reconnect opened, before the quota scan', () => {
        const sw = appSource.slice(appSource.indexOf('  const switchSession = async'), appSource.indexOf('  const closeSession = useLatestCallback'));
        // The provider-api reconnect passes the tab folder as the folder the
        // provider opens, and that folder becomes the reconnect root.
        expect(sw).toContain('buildProviderParams(connectParams, folder, connectScope)');
        expect(sw).toContain('providerReconnectRoot = providerRootsAtInitialPath(providerParams.protocol)');
        expect(sw).toContain("? folder || '/'");
        // The recapture (kept only on a live slot reuse) is stored on the tab
        // and handed with that tab to the quota read the switch starts.
        const recapture = sw.indexOf('scanCaptureAfterReconnect(targetSession, stillAlive ? null : providerReconnectRoot, stillAlive, tabParams)');
        const store = sw.indexOf('remotePath: response.current_path, scanCapture, connectionParams: tabParams }', recapture);
        const quota = sw.indexOf('fetchStorageQuota(protocol, tabParams, { newConnection: true, tab: quotaTabOf({ ...targetSession, connectionParams: tabParams, scanCapture }, response.current_path) })', store);
        expect(recapture).toBeGreaterThan(0);
        expect(store).toBeGreaterThan(recapture);
        expect(quota).toBeGreaterThan(store);
    });
});

describe('endpointUrl on schemeless fields with a backslash and webdavSchemeUrl port types', () => {
    it('does not cut a schemeless server field at a backslash, as opened_url does', () => {
        // `WebDavConfig::opened_url` finds no `/`, `?` or `#` separator, so
        // it keeps the field whole and appends the port suffix after it.
        expect(endpointUrl({ host: 'files.example\\dav', port: 8443, scheme: null, username: null }))
            .toBe('https://files.example\\dav:8443');
        expect(endpointUrl({ host: 'files.example\\dav', port: 443, scheme: null, username: null }))
            .toBe('https://files.example\\dav');
    });

    it('omits a fractional port field rather than spelling it in the authority', () => {
        expect(webdavSchemeUrl('https', 'host/dav', 8443.5)).toBe('https://host/dav');
        expect(webdavSchemeUrl('http', 'host/dav', 5005.25)).toBe('http://host/dav');
        expect(endpointUrl({ host: 'https://host/dav', port: 8443.5, scheme: null, username: null }))
            .toBe('https://host/dav');
        expect(webdavSchemeUrl('https', 'host/dav', 8443)).toBe('https://host:8443/dav');
    });
});

describe('readServerField on a padded scheme URL', () => {
    it('reads the scheme on the trimmed field and returns the field whole', () => {
        for (const field of [' https://h.test/dav:123', 'https://h.test/dav:123 ', '\thttp://h.test:8443/dav:5005\n', ' davs://h.test/dav:123 ']) {
            expect(readServerField(field)).toEqual([field, null]);
        }
    });
});

describe('endpointUrl scheme resolution', () => {
    // The WebDAV provider's rule for a schemeless host on another port, read
    // from the table the Rust test reads too (review on #1712, 4899225691).
    it('reads local hosts as the Rust rule does', () => {
        expect(localHostCases.cases.length).toBeGreaterThan(20);
        for (const { host, local } of localHostCases.cases) {
            expect(isLocalOrFilenHost(host), host).toBe(local);
        }
    });

    it('spells an inferred https endpoint as the explicit https one, and keeps a real scheme change apart', () => {
        const at = (server: string, port: number, webdavScheme?: 'http' | 'https') =>
            endpointUrl(connectEndpoint({ server, port, username: 'a@b.c', options: webdavScheme ? { webdavScheme } : {} }));
        expect(at('dav.example.org/dav', 8443)).toBe('https://dav.example.org:8443/dav');
        expect(at('dav.example.org/dav', 8443)).toBe(at('dav.example.org/dav', 8443, 'https'));
        expect(at('dav.example.org/dav', 8443)).not.toBe(at('dav.example.org/dav', 8443, 'http'));
        expect(at('192.168.1.20/dav', 5006)).toBe('http://192.168.1.20:5006/dav');
        expect(at('192.168.1.20/dav', 5006)).toBe(at('192.168.1.20/dav', 5006, 'http'));
    });
});

describe('endpointUrl on the shared endpoint table', () => {
    // One table for Rust `endpoint_of` and this spelling: a port written in
    // the host wins over the port field and is spelled once, and a full URL
    // keeps its own port (review on #1712, 4899232709).
    it('spells every case as the Rust side does', () => {
        expect(endpointCases.cases.length).toBeGreaterThan(10);
        for (const c of endpointCases.cases) {
            const options = 'scheme' in c ? { webdavScheme: c.scheme } : {};
            expect(endpointUrl(connectEndpoint({ server: c.server, port: c.port, username: 'a@b.c', options })), c.server).toBe(c.url);
        }
    });
});

// Review R11 on #1712 (F2): the S3 destination key names the endpoint the
// connect reaches, its port field and the scheme a schemeless gateway
// resolves to included, as the Rust probe compares it.
describe('the S3 endpoint a connect reaches', () => {
    it('spells every case of the shared S3 table as the Rust side does', () => {
        expect(s3EndpointCases.cases.length).toBeGreaterThan(10);
        for (const c of s3EndpointCases.cases) {
            expect(s3EffectiveEndpoint(c.endpoint, c.port), `${c.endpoint} on ${c.port}`).toBe(c.url);
        }
    });

    it('tells two ports and two schemes of one gateway apart, with and without a host', () => {
        const s3 = (endpoint: string, port: number | undefined, server = '') => ({
            protocol: 's3', server, port, username: 'K', options: { bucket: 'photos', endpoint, region: 'lab-1' },
        });
        const https = 'https://gateway.example.test';
        expect(sameDestination(s3(https, 9000), s3(https, 9001))).toBe(false);
        expect(sameDestination(s3(https, 9001), s3(https, 9000))).toBe(false);
        expect(sameDestination(s3(https, 9000, https), s3(https, 9001, https))).toBe(false);
        expect(sameDestination(s3('gateway.example.test', 9000), s3(https, 9000))).toBe(false);
        expect(sameDestination(s3(https, 9000), s3('gateway.example.test', 9000))).toBe(false);
        // Positive controls: the same port, the DNS name in another case,
        // the default port written or implied, the same region.
        expect(sameDestination(s3(https, 9000), s3(https, 9000))).toBe(true);
        expect(sameDestination(s3(https, 9000), s3('https://GATEWAY.Example.test/', 9000))).toBe(true);
        expect(sameDestination(s3(https, 443), s3(https, undefined))).toBe(true);
        expect(sameDestination(s3('gateway.example.test', 9000), s3('http://gateway.example.test:9000', undefined))).toBe(true);
        expect(destinationKey(s3(https, 9000))).toBe(destinationKey(s3(https, 9000)));
    });
});

describe('scan capture after an SFTP reconnect', () => {
    // An SFTP profile opened at /photos, navigated to /photos/2026, then
    // reconnected: SFTP takes the initial path as a working directory, so
    // the capture stays /photos, which holds both /photos/2025 and
    // /photos/2026; a WebDAV reconnect roots the namespace at /photos/2026
    // and the capture follows it (review on #1712).
    it('moves the capture only for a provider rooted at its initial path', () => {
        const tab = { scanCapture: scanCaptureOf({ protocol: 'sftp', server: 'h', port: 22 }, '/photos') };
        const opened = (protocol: string) =>
            scanCaptureAfterReconnect(tab, providerRootsAtInitialPath(protocol) ? '/photos/2026' : null, false, { protocol, server: 'h', port: 22 });
        expect(opened('sftp')?.root).toBe('/photos');
        expect(opened('ftp')?.root).toBe('/photos');
        expect(opened('webdav')?.root).toBe('/photos/2026');
        expect(providerRootsAtInitialPath('WebDAV')).toBe(true);
        expect(providerRootsAtInitialPath(null)).toBe(false);
    });

    it('wires the protocol check into the switch reconnect', () => {
        const sw = appSource.slice(appSource.indexOf('const providerPayload = await connectScope.step(() => buildProviderParams(connectParams, folder'));
        expect(sw).toContain('providerReconnectRoot = providerRootsAtInitialPath(providerParams.protocol)');
    });
});

// Review R10 on #1712 (item 5): the WebDAV URL a connect opens, and the
// refusal of a URL the user name cannot fill, on both sides of a comparison.
describe('the WebDAV destination of a connect', () => {
    const dav = (basePath?: string, server = 'https://dav.example.test', username = 'u') => ({
        protocol: 'webdav', server, port: 443, username, options: basePath === undefined ? {} : { basePath },
    });

    it('trims the path of the composed URL only, so a query that ends in a slash stays', () => {
        // The builder splices the base whole; the provider trims only the
        // path: /dav?view=x/ requests /dav/?view=x/, /dav?view=x requests /dav/?view=x.
        expect(webdavConnectUrl(dav('/dav?view=x/'))).toBe('https://dav.example.test/dav?view=x/');
        expect(webdavConnectUrl(dav('/dav?view=x'))).toBe('https://dav.example.test/dav?view=x');
        expect(destinationKey(dav('/dav?view=x/'))).not.toBe(destinationKey(dav('/dav?view=x')));
        expect(sameDestination(dav('/dav?view=x/'), dav('/dav?view=x'))).toBe(false);
        // Positive controls: /dav and /dav/ are one collection, a slash run
        // before the query is the path's, and a host with its own path
        // ignores the base.
        expect(webdavConnectUrl(dav('/dav/'))).toBe('https://dav.example.test/dav');
        expect(sameDestination(dav('/dav'), dav('/dav/'))).toBe(true);
        expect(sameDestination(dav('/dav/?view=x'), dav('/dav?view=x'))).toBe(true);
        expect(sameDestination(dav('dav//'), dav('/dav'))).toBe(true);
        expect(webdavConnectUrl(dav('/dav?view=x/', 'https://dav.example.test/own/'))).toBe('https://dav.example.test/own');
        expect(sameDestination(dav('/dav?view=x/', 'https://dav.example.test/own'), dav('/dav?view=x', 'https://dav.example.test/own'))).toBe(true);
        // A query of the server URL stays after the spliced base.
        expect(webdavConnectUrl(dav('/dav/', 'https://dav.example.test?a=1/'))).toBe('https://dav.example.test/dav?a=1/');
    });

    it('reads a base path or a URL path with a long interior slash run in linear time', () => {
        const run = '/'.repeat(50000);
        // A URL that names its own path, with a base set (urlHasOwnPath runs).
        const own = `https://dav.example.test/a${run}b`;
        let started = performance.now();
        expect(webdavConnectUrl(dav('/dav', own))).toBe(own);
        expect(performance.now() - started).toBeLessThan(500);
        // The base itself.
        started = performance.now();
        expect(webdavConnectUrl(dav(`/a${run}b`))).toBe(`https://dav.example.test/a${run}b`);
        expect(performance.now() - started).toBeLessThan(500);
        // Controls: a slash-only base is empty and ignored, a nonempty base is
        // spliced, and interior slashes of a path are kept.
        expect(webdavConnectUrl(dav('///'))).toBe('https://dav.example.test');
        expect(webdavConnectUrl(dav('/dav'))).toBe('https://dav.example.test/dav');
        expect(webdavConnectUrl(dav('/dav', 'https://dav.example.test/a//b'))).toBe('https://dav.example.test/a//b');
    });

    it('refuses a user name the URL cannot take on either side, symmetrically', () => {
        // No server on one side, a server whose /dav/{username} '..' cannot
        // fill on the other: both keys read null, but neither opens that.
        const noServer = { protocol: 'webdav', port: 443, username: '..', options: { basePath: '/dav/{username}' } };
        const refused = dav('/dav/{username}', 'https://dav.example.test', '..');
        expect(webdavUserNameRefused(refused)).toBe(true);
        expect(webdavUserNameRefused(noServer)).toBe(false);
        expect(sameDestination(noServer, refused)).toBe(false);
        expect(sameDestination(refused, noServer)).toBe(false);
        expect(sameDestination(refused, refused)).toBe(false);
        expect(captureIsOf(scanCaptureOf(noServer, '/'), refused)).toBe(false);
        expect(captureIsOf(scanCaptureOf(refused, '/'), noServer)).toBe(false);
        // Positive controls: two connections with no server yet compare as
        // before, and a name the URL takes is its own destination.
        expect(sameDestination(noServer, { ...noServer })).toBe(true);
        const named = dav('/dav/{username}', 'https://dav.example.test', 'alice');
        expect(sameDestination(named, { ...named })).toBe(true);
        expect(captureIsOf(scanCaptureOf(named, '/'), named)).toBe(true);
    });
});
