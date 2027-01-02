// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { transformWithOxc } from 'vite';
import { describe, expect, it, vi } from 'vitest';
import { savedCredentialOf } from './savedCredentialConnect';
import app from '../App.tsx?raw';
import { launchConnectFolder, launchEntryToOpen, launchFolderToOpen, launchLinkOptions, launchProfileEndpoint, launchS3Location, launchStartFolder, openSessionMatchesLaunch, savedProfileMatchesLaunch, splitInlineHostPort } from './launchUrlProfile';
import { connectStartFolder, hasUnresolvedUsernameTemplate, USERNAME_TEMPLATE_UNRESOLVED } from './usernameTemplate';
import {
    CONNECT_CANCELLED_MARKER, CONNECT_HARD_TIMEOUT_MARKER, CONNECT_SUPERSEDED_MARKER, ConnectEarlierNotStoppedError,
    isConnectCancelledError, isConnectEarlierNotStoppedError, isConnectHardTimeoutError, isConnectSupersededError,
} from './connectCancel';
import { connectEndpoint, resolveSavedKeepWritten, scanCaptureOf, startAndScope } from './legacyStartFolder';
import { connectWaitOf, duringConnectWait } from './connectWait';
import type { OpenRequest } from '../types';
import { ConnectScope } from '../gui/connectScope';
import { resolveProfileS3Location } from '../providers/registry';

// The external-link confirmation wiring of App.tsx, run with stand-ins for
// what it calls: an OS url-handler link (`origin: 'urlHandler'`) is confirmed
// before anything else, even when a
// session already matches, and CLI or Connect-to-URL launches keep the direct
// path. The confirmation resolves null on cancel, else the answer
// `{ profileId, profileStart, folder, password, username }`; the profile id is the exact
// `savedProfileMatchesLaunch` match made BEFORE the modal, and only that
// same id is reused after matching again on a fresh list (fail closed on a
// missing, changed or newly appeared match). A link with no confirmed
// profile never auto-selects one, even when its password is empty, and a
// payload carrying a sign-in target or a secret handle is dropped unasked.

function slice(name: string, end = '\n  };\n'): string {
    const start = app.indexOf(`  const ${name} =`);
    const stop = app.indexOf(end, start);
    if (start < 0 || stop < 0) throw new Error(`App.tsx has no ${name}`);
    return app.slice(start, stop + end.length);
}

async function load<T>(name: string, context: Record<string, unknown>): Promise<T> {
    const { code } = await transformWithOxc(slice(name), `${name}.ts`);
    // App's own template helpers, which several launch steps read.
    const scope = { hasUnresolvedUsernameTemplate, USERNAME_TEMPLATE_UNRESOLVED, ...context };
    return new Function(...Object.keys(scope), `${code}\nreturn ${name};`)(...Object.values(scope));
}

const tick = () => new Promise(resolve => setTimeout(resolve, 0));

const req = (extra: Partial<OpenRequest> = {}): OpenRequest => ({
    kind: 'remoteUrl', path: 'sftp://alice@example.com/reports', folder: '/reports', name: '',
    isDir: true, protocol: 'sftp', server: 'example.com', username: 'alice', initialPath: '/reports',
    origin: 'urlHandler', ...extra,
});

interface Answer { profileId: string | null; profileStart: string | null; folder: string; entry: string | null; s3SigningRegion: string | null; profileEndpoint: string | null; password: string; username: string }
// A matched profile without a start folder opens on the root; the folder the
// dialog showed is the link's own (`req()` names /reports).
const answer = (extra: Partial<Answer> = {}): Answer => ({
    profileId: null, password: '', username: 'alice', folder: '/reports', entry: null, s3SigningRegion: null, profileEndpoint: null,
    profileStart: extra.profileId ? '/' : null, ...extra,
});

const baseContext = (overrides: Record<string, unknown> = {}) => {
    const context: Record<string, unknown> = {
    setShowConnectionScreen: vi.fn(), setShowRemotePanel: vi.fn(), setShowLocalPreview: vi.fn(),
    sessions: [] as Array<{ id: string; connectionParams: object }>,
    manifestDefaultPort: () => 22, remoteConnectPhaseVersionRef: { current: 1 },
    loadSavedServerProfiles: async () => [], savedProfileMatchesLaunch, openSessionMatchesLaunch,
    savedCredentialOf, savedPasswordStaysInRust: () => false, getCredentialWithRetry: vi.fn(async () => ''),
    switchSession: vi.fn(async () => true), launchFolderToOpen, launchEntryToOpen, navigateAfterLaunch: vi.fn(),
    armLaunchEntry: vi.fn(async () => {}),
    connectToFtp: vi.fn(async () => {}), launchStartFolder: (path?: string) => path || '/',
    openSignInUrlSession: vi.fn(async () => {}),
    enqueueExternalUrlConfirm: vi.fn(async () => answer()),
    latestOpenRequestsReady: () => true, launchProfileEndpoint,
    launchConnectPhaseRef: { current: null }, openRequestScopesRef: { current: new Set() }, latestActiveSessionId: () => null,
    openRequestScope: () => new ConnectScope(),
    hasUnresolvedUsernameTemplate, USERNAME_TEMPLATE_UNRESOLVED, notify: { error: vi.fn() }, t: (key: string) => key,
    ...overrides,
    };
    // App's launchReadiness with no lock meanwhile: the readiness, read live.
    return { launchReadiness: () => () => (context.latestOpenRequestsReady as () => boolean)(), ...context };
};

// The tab and the scope a switch was asked for (its third argument is the launch a 2FA retry carries on).
const switchCalls = (fn: { mock: { calls: unknown[][] } }) => fn.mock.calls.map(c => c.slice(0, 2));
describe('openRemoteUrlSession confirms OS url-handler links first', () => {
    it.each([
        ['a sign-in target', { signIn: true, protocol: 'dropbox', server: 'Work' }],
        ['a secret handle', { options: { launchSecret: 'h1' } }],
    ] as const)('a url-handler payload carrying %s is dropped before the dialog', async (_label, extra) => {
        const enqueueExternalUrlConfirm = vi.fn(async () => answer());
        const openSignInUrlSession = vi.fn(async () => {});
        const connectToFtp = vi.fn(async (_params: Record<string, unknown>) => {});
        const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            enqueueExternalUrlConfirm, openSignInUrlSession, connectToFtp,
        }));
        await open(req(extra as Partial<OpenRequest>));
        expect(enqueueExternalUrlConfirm).not.toHaveBeenCalled();
        expect(openSignInUrlSession).not.toHaveBeenCalled();
        expect(connectToFtp).not.toHaveBeenCalled();
    });

    it('consent is re-checked: a lock while the dialog was open drops the link', async () => {
        const connectToFtp = vi.fn(async (_params: Record<string, unknown>) => {});
        const loadSavedServerProfiles = vi.fn(async () => []);
        const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            enqueueExternalUrlConfirm: async () => answer(),
            latestOpenRequestsReady: () => false,
            connectToFtp, loadSavedServerProfiles,
        }));
        await open(req());
        expect(loadSavedServerProfiles).not.toHaveBeenCalled();
        expect(connectToFtp).not.toHaveBeenCalled();
    });

    it.each([[undefined], ['commandLine'], ['connectDialog']] as const)(
        'origin %s is trusted: no confirmation, direct path', async (origin) => {
            const enqueueExternalUrlConfirm = vi.fn(async () => answer());
            const openSignInUrlSession = vi.fn(async () => {});
            const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
                enqueueExternalUrlConfirm, openSignInUrlSession,
            }));
            await open(req({ signIn: true, protocol: 'dropbox', server: 'Work', origin }));
            expect(enqueueExternalUrlConfirm).not.toHaveBeenCalled();
            expect(openSignInUrlSession).toHaveBeenCalledTimes(1);
        });

    it('an existing matching session still waits for consent before any switch or navigation', async () => {
        const tab = { id: 'S1', connectionParams: { protocol: 'sftp', server: 'example.com', port: 22, username: 'alice' } };
        const switchSession = vi.fn(async () => true);
        const navigateAfterLaunch = vi.fn();
        const refused = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            sessions: [tab], openSessionMatchesLaunch: () => true,
            enqueueExternalUrlConfirm: async () => null,
            switchSession, navigateAfterLaunch,
        }));
        await refused(req());
        expect(switchSession).not.toHaveBeenCalled();
        expect(navigateAfterLaunch).not.toHaveBeenCalled();

        // Confirmed for its saved profile, the link reuses the tab and keeps
        // its readiness check through the folder's navigation.
        const profile = { id: 'p1', name: 'Production', protocol: 'sftp', host: 'example.com', port: 22, username: 'alice' };
        const ready = () => true;
        const accepted = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            sessions: [tab], openSessionMatchesLaunch: () => true,
            loadSavedServerProfiles: async () => [profile],
            enqueueExternalUrlConfirm: async () => answer({ profileId: 'p1' }),
            latestOpenRequestsReady: ready,
            switchSession, navigateAfterLaunch,
        }));
        await accepted(req({ password: undefined }));
        expect(switchCalls(switchSession)).toContainEqual(['S1', expect.any(ConnectScope)]);
        expect(navigateAfterLaunch).toHaveBeenCalledWith('/reports', 'sftp', 'S1', expect.any(Function));
    });

    // #1534: `xdg-open sftp://alice@example.com/usr/local/nagios/etc` with a
    // tab already open on that server. The dialog showed the whole path; the
    // tab moves to its parent, then its last segment is armed on that tab.
    it('a link path without a trailing slash arms its last segment, in an open tab and on a fresh connect', async () => {
        const link = req({ path: 'sftp://alice@example.com/usr/local/nagios/etc', folder: '/usr/local/nagios', name: 'etc', isDir: false, initialPath: '/usr/local/nagios', password: undefined });
        const profile = { id: 'p1', name: 'Production', protocol: 'sftp', host: 'example.com', port: 22, username: 'alice' };
        const tab = { id: 'S1', connectionParams: { protocol: 'sftp', server: 'example.com', port: 22, username: 'alice', savedServerId: 'p1' } };
        const confirmed = answer({ profileId: 'p1', folder: '/usr/local/nagios', entry: 'etc' });
        const calls: string[] = [];
        const navigateAfterLaunch = vi.fn(async (path: string) => { calls.push(`navigate ${path}`); return path; });
        const armLaunchEntry = vi.fn(async (entry: string, ..._rest: unknown[]) => { calls.push(`arm ${entry}`); });
        const connectToFtp = vi.fn(async (_params: unknown, opts?: { onLanded?: (folder: string, phase: number) => void }) => { calls.push('connect'); opts?.onLanded?.('/usr/local/nagios', 1); });
        const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            sessions: [tab], loadSavedServerProfiles: async () => [profile], savedCredentialOf, savedPasswordStaysInRust: () => true,
            enqueueExternalUrlConfirm: async () => confirmed, navigateAfterLaunch, armLaunchEntry, connectToFtp,
        }));
        await open(link);
        expect(calls).toEqual(['navigate /usr/local/nagios', 'arm etc']);
        expect(armLaunchEntry).toHaveBeenCalledWith('etc', 'sftp', 1, { sessionId: 'S1', landed: '/usr/local/nagios' }, expect.any(Function));

        // A navigation that did not land (refused, superseded) arms nothing.
        calls.length = 0;
        navigateAfterLaunch.mockImplementationOnce(async (path: string) => { calls.push(`navigate ${path}`); return null as unknown as string; });
        await open(link);
        expect(calls).toEqual(['navigate /usr/local/nagios']);

        // No open tab: the connect opens the parent, then the entry is armed
        // on the folder the connect reported, in the connect's phase.
        calls.length = 0;
        const fresh = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            sessions: [], loadSavedServerProfiles: async () => [profile], savedCredentialOf, savedPasswordStaysInRust: () => true,
            enqueueExternalUrlConfirm: async () => confirmed, navigateAfterLaunch, armLaunchEntry, connectToFtp,
        }));
        await fresh(link);
        expect(calls).toEqual(['connect', 'arm etc']);
        expect(connectToFtp).toHaveBeenCalledWith(expect.anything(), expect.objectContaining({ initialRemotePath: '/usr/local/nagios' }));
        expect(armLaunchEntry).toHaveBeenLastCalledWith('etc', 'sftp', 1, { landed: '/usr/local/nagios' }, expect.any(Function));
        // A connect that reports no tab (a refused host key, a failure) arms nothing.
        calls.length = 0;
        connectToFtp.mockImplementationOnce(async () => { calls.push('connect'); });
        await fresh(link);
        expect(calls).toEqual(['connect']);

        // A trusted launch (the command line) reads the entry from the link.
        calls.length = 0;
        const trusted = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            sessions: [tab], loadSavedServerProfiles: async () => [profile], savedCredentialOf, savedPasswordStaysInRust: () => true,
            navigateAfterLaunch, armLaunchEntry, connectToFtp,
        }));
        await trusted({ ...link, origin: 'commandLine' });
        expect(calls).toEqual(['navigate /usr/local/nagios', 'arm etc']);

        // A folder link (trailing slash) arms nothing.
        calls.length = 0;
        await trusted({ ...link, origin: 'commandLine', name: '', isDir: true, initialPath: '/usr/local/nagios/etc/' });
        expect(calls).toEqual(['navigate /usr/local/nagios/etc/']);
    });

    it('an open tab that is elsewhere moves to the folder the dialog showed, not the one it is on', async () => {
        // The saved profile starts on /srv/start; its open tab has since
        // moved to /srv/elsewhere. The link names no folder, so the dialog
        // showed the profile start: confirming opens that folder in the tab.
        const profile = { id: 'p1', name: 'Production', protocol: 'sftp', host: 'example.com', port: 22, username: 'alice', initialPath: '/srv/start' };
        const tab = { id: 'S1', currentPath: '/srv/elsewhere', connectionParams: { protocol: 'sftp', server: 'example.com', port: 22, username: 'alice', savedServerId: 'p1' } };
        const switchSession = vi.fn(async () => true);
        const navigateAfterLaunch = vi.fn();
        const connectToFtp = vi.fn();
        const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            sessions: [tab], launchStartFolder,
            loadSavedServerProfiles: async () => [profile],
            savedCredentialOf, savedPasswordStaysInRust: () => true,
            enqueueExternalUrlConfirm: async () => answer({ profileId: 'p1', profileStart: '/srv/start', folder: '/srv/start' }),
            switchSession, navigateAfterLaunch, connectToFtp,
        }));
        await open(req({ initialPath: undefined, password: undefined }));
        expect(switchCalls(switchSession)).toContainEqual(['S1', expect.any(ConnectScope)]);
        expect(navigateAfterLaunch).toHaveBeenCalledWith('/srv/start', 'sftp', 'S1', expect.any(Function));
        expect(connectToFtp).not.toHaveBeenCalled();

        // A trusted launch naming no folder still leaves the tab where it is.
        const trusted = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            sessions: [tab], launchStartFolder,
            loadSavedServerProfiles: async () => [profile],
            savedCredentialOf, savedPasswordStaysInRust: () => true,
            switchSession, navigateAfterLaunch, connectToFtp,
        }));
        navigateAfterLaunch.mockClear();
        await trusted(req({ initialPath: undefined, password: undefined, origin: 'commandLine' }));
        expect(navigateAfterLaunch).not.toHaveBeenCalled();
        // A trusted launch that names a folder navigates without a readiness check.
        await trusted(req({ password: undefined, origin: 'commandLine' }));
        expect(navigateAfterLaunch).toHaveBeenLastCalledWith('/reports', 'sftp', 'S1');
    });

    it('a refused link triggers no secret lookup and no connect', async () => {
        const getCredentialWithRetry = vi.fn();
        const connectToFtp = vi.fn();
        const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            enqueueExternalUrlConfirm: async () => null,
            getCredentialWithRetry, connectToFtp,
        }));
        await open(req({ password: undefined }));
        expect(getCredentialWithRetry).not.toHaveBeenCalled();
        expect(connectToFtp).not.toHaveBeenCalled();
    });
});

describe('only the profile id confirmed in the dialog is reused', () => {
    const profile = {
        id: 'p1', name: 'Production', protocol: 'sftp', host: 'example.com', port: 22, username: 'alice',
    };

    it('reuses the confirmed profile after matching again on a fresh list', async () => {
        const getCredentialWithRetry = vi.fn(async () => 'vault-pw');
        const connectToFtp = vi.fn(async (_params: Record<string, unknown>) => {});
        const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            enqueueExternalUrlConfirm: async () => answer({ profileId: 'p1' }),
            loadSavedServerProfiles: async () => [profile],
            getCredentialWithRetry, connectToFtp,
        }));
        await open(req());
        expect(getCredentialWithRetry).toHaveBeenCalledWith('server_p1', 2);
        expect(connectToFtp).toHaveBeenCalledTimes(1);
        const params = connectToFtp.mock.calls[0][0] as Record<string, unknown>;
        expect(params.savedServerId).toBe('p1');
        expect(params.displayName).toBe('Production');
        expect(params.password).toBe('vault-pw');
    });

    it('fails closed when the confirmed profile no longer matches (missing)', async () => {
        const getCredentialWithRetry = vi.fn();
        const connectToFtp = vi.fn(async (_params: Record<string, unknown>) => {});
        const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            enqueueExternalUrlConfirm: async () => answer({ profileId: 'p1' }),
            loadSavedServerProfiles: async () => [],
            getCredentialWithRetry, connectToFtp,
        }));
        await open(req());
        expect(connectToFtp).not.toHaveBeenCalled();
        expect(getCredentialWithRetry).not.toHaveBeenCalled();
    });

    it('fails closed when a different profile matches now (changed)', async () => {
        const other = { ...profile, id: 'p2', name: 'Production 2' };
        const getCredentialWithRetry = vi.fn();
        const connectToFtp = vi.fn(async (_params: Record<string, unknown>) => {});
        const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            enqueueExternalUrlConfirm: async () => answer({ profileId: 'p1' }),
            loadSavedServerProfiles: async () => [other],
            getCredentialWithRetry, connectToFtp,
        }));
        await open(req());
        expect(connectToFtp).not.toHaveBeenCalled();
        expect(getCredentialWithRetry).not.toHaveBeenCalled();
    });

    it('fails closed when the confirmed profile moved its start folder', async () => {
        const getCredentialWithRetry = vi.fn();
        const connectToFtp = vi.fn(async (_params: Record<string, unknown>, _opts?: unknown) => {});
        const moved = { ...profile, initialPath: '/srv/other' };
        const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            launchStartFolder,
            enqueueExternalUrlConfirm: async () => answer({ profileId: 'p1', profileStart: '/', folder: '/' }),
            loadSavedServerProfiles: async () => [moved], getCredentialWithRetry, connectToFtp,
        }));
        // The link names no folder: the dialog showed the profile's root, the
        // fresh profile would open elsewhere, so nothing is read or dialed.
        await open(req({ password: undefined, initialPath: undefined }));
        expect(getCredentialWithRetry).not.toHaveBeenCalled();
        expect(connectToFtp).not.toHaveBeenCalled();

        const same = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            launchStartFolder,
            enqueueExternalUrlConfirm: async () => answer({ profileId: 'p1', profileStart: '/srv/other', folder: '/srv/other' }),
            loadSavedServerProfiles: async () => [moved], getCredentialWithRetry, connectToFtp,
        }));
        await same(req({ password: undefined, initialPath: undefined }));
        expect(connectToFtp).toHaveBeenCalledTimes(1);
        expect(connectToFtp.mock.calls[0][1]).toEqual({
            initialRemotePath: '/srv/other', reusedTabFolder: '/srv/other', launchReady: expect.any(Function), reuseOpenTab: true,
        });
        // A link with no last segment hands the connect no landing to report.
        expect((connectToFtp.mock.calls[0][1] as { onLanded?: unknown }).onLanded).toBeUndefined();
    });

    // Review r4972415416: a link with no bucket connects to the bucket its
    // saved profile holds. The connect reports the tab it opened, so the
    // entry is armed with no destination matcher that would compare the
    // link's absent bucket with the tab's.
    // Review thread r4972415416 (Onda L1 probes A and A2): an open tab is
    // reused only on the bucket the connect would open, the one the link
    // names or else the one its confirmed profile supplies.
    it('reuses only an open tab on the bucket the connect would open', async () => {
        const withBucket = { id: 'p1', name: 'Docs', protocol: 's3', host: 's3.example.com', port: 443, username: 'AKID', options: { bucket: 'b1' } };
        const tab = (id: string, bucket: string, savedServerId?: string) => ({ id, connectionParams: { protocol: 's3', server: withBucket.host, port: 443, username: 'AKID', options: { bucket }, ...(savedServerId ? { savedServerId } : {}) } });
        const run = async (sessions: object[], linkBucket?: string, profile: { host: string; options: object } = withBucket) => {
            const link = req({ protocol: 's3', server: profile.host, port: 443, username: 'AKID', initialPath: '/docs', name: 'report.txt', isDir: false, ...(linkBucket ? { options: { bucket: linkBucket } } : {}) });
            const switchSession = vi.fn(async (..._args: unknown[]) => true);
            const connectToFtp = vi.fn(async (..._args: unknown[]) => {});
            const armLaunchEntry = vi.fn(async (..._args: unknown[]) => {});
            const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
                launchStartFolder, launchS3Location, savedCredentialOf, savedPasswordStaysInRust: () => true,
                loadSavedServerProfiles: async () => [profile], sessions,
                enqueueExternalUrlConfirm: async () => answer({ profileId: 'p1', username: 'AKID', folder: '/docs', entry: 'report.txt', s3SigningRegion: launchS3Location(link, profile as never).signingRegion }),
                switchSession, connectToFtp, navigateAfterLaunch: async () => '/docs', armLaunchEntry,
            }));
            await open(link);
            return { switched: switchSession.mock.calls.map(c => c[0]), connects: connectToFtp.mock.calls.length, armed: armLaunchEntry.mock.calls.map(c => (c[3] as { sessionId?: string }).sessionId) };
        };
        // The profile's tab on the inherited bucket is reused, also when a
        // bucketless tab comes first.
        expect(await run([tab('right', 'b1', 'p1')])).toEqual({ switched: ['right'], connects: 0, armed: ['right'] });
        expect(await run([tab('empty', ''), tab('right', 'b1')])).toEqual({ switched: ['right'], connects: 0, armed: ['right'] });
        // A tab on no bucket or on another bucket is never taken: a fresh connect.
        expect(await run([tab('empty', '')])).toEqual({ switched: [], connects: 1, armed: [] });
        expect(await run([tab('other', 'b2')])).toEqual({ switched: [], connects: 1, armed: [] });
        // A bucket the link names is the destination (a profile matches such a
        // link only on that bucket): the tab on it is reused, not another.
        const onB2 = { ...withBucket, options: { bucket: 'b2' } };
        expect(await run([tab('right', 'b1'), tab('other', 'b2')], 'b2', onB2)).toEqual({ switched: ['other'], connects: 0, armed: ['other'] });
        expect(await run([tab('right', 'b1')], 'b2', onB2)).toEqual({ switched: [], connects: 1, armed: [] });
    });

    // CLI review of the whole PR: a switch to a cached tab that asks for a 2FA
    // code returns false and carries the launch into its retry (`launch`):
    // nothing opens or arms now; the retry's landing arms the last segment.
    it('a switch that asks for a 2FA code carries the launch into its retry', async () => {
        const profile = { id: 'p1', name: 'Docs', protocol: 's3', host: 's3.example.com', port: 443, username: 'AKID', options: { bucket: 'b1' } };
        const link = req({ protocol: 's3', server: profile.host, port: 443, username: 'AKID', initialPath: '/docs', name: 'report.txt', isDir: false });
        let carried: { initialRemotePath?: string | null; launchReady?: () => boolean; onLanded?: (folder: string, phase: number) => void } | undefined;
        const switchSession = vi.fn(async (_id: string, _scope?: unknown, launch?: typeof carried) => { carried = launch; return false; });
        const navigateAfterLaunch = vi.fn(async () => '/docs');
        const armLaunchEntry = vi.fn(async (..._args: unknown[]) => {});
        const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            launchStartFolder, launchS3Location, savedCredentialOf, savedPasswordStaysInRust: () => true,
            loadSavedServerProfiles: async () => [profile],
            sessions: [{ id: 'cached', connectionParams: { protocol: 's3', server: profile.host, port: 443, username: 'AKID', options: { bucket: 'b1' }, savedServerId: 'p1' } }],
            enqueueExternalUrlConfirm: async () => answer({ profileId: 'p1', username: 'AKID', folder: '/docs', entry: 'report.txt', s3SigningRegion: launchS3Location(link, profile as never).signingRegion }),
            switchSession, connectToFtp: vi.fn(), navigateAfterLaunch, armLaunchEntry,
        }));
        await open(link);
        expect(switchSession).toHaveBeenCalledOnce();
        expect(navigateAfterLaunch).not.toHaveBeenCalled();
        expect(armLaunchEntry).not.toHaveBeenCalled();
        expect(carried?.initialRemotePath).toBe('/docs');
        expect(carried?.launchReady).toEqual(expect.any(Function));
        carried?.onLanded?.('/docs', 9);
        expect(armLaunchEntry).toHaveBeenCalledWith('report.txt', 's3', 9, { landed: '/docs' }, carried?.launchReady);
    });

    it('switchSession hands its launch to the 2FA prompt it shows', () => {
        const from = app.indexOf('  const switchSession = async (sessionId: string, connectScope = new ConnectScope(), launch?: LaunchConnectOpts): Promise<boolean> => {');
        expect(from).toBeGreaterThan(0);
        const body = app.slice(from, app.indexOf('\n  };\n', from));
        expect(body).toContain('tryShowTwoFactorPrompt(e, targetSession.connectionParams, targetSession.serverName, reconnectLogId, launch);');
        expect(body.match(/tryShowTwoFactorPrompt\(/g)).toHaveLength(1);
    });

    it('arms the last segment on a connect to a bucket inherited from the saved profile', async () => {
        const armLaunchEntry = vi.fn(async () => {});
        const connectToFtp = vi.fn(async (_params: Record<string, unknown>, opts?: { onLanded?: (folder: string, phase: number) => void }) => { opts?.onLanded?.('/docs', 1); });
        const profile = { id: 'p1', name: 'Docs', protocol: 's3', host: 's3.example.com', port: 443, username: 'AKID', options: { bucket: 'b1' } };
        const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            launchStartFolder, launchS3Location, savedCredentialOf, savedPasswordStaysInRust: () => true,
            loadSavedServerProfiles: async () => [profile], connectToFtp, armLaunchEntry,
        }));
        await open({ kind: 'remoteUrl', origin: 'commandLine', protocol: 's3', server: 's3.example.com', port: 443, username: 'AKID', initialPath: '/docs', name: 'report.txt', isDir: false } as OpenRequest);
        expect(connectToFtp).toHaveBeenCalledTimes(1);
        expect((connectToFtp.mock.calls[0][0].options as { bucket?: string }).bucket).toBe('b1');
        expect(armLaunchEntry).toHaveBeenCalledWith('report.txt', 's3', 1, { landed: '/docs' }, undefined);
    });

    it('fails closed when the confirmed profile changed the endpoint the dialog showed', async () => {
        const connectToFtp = vi.fn(async (_params: Record<string, unknown>, _opts?: unknown) => {});
        const s3Link = req({ protocol: 's3', server: 'alpha', username: 'KEY', password: undefined, options: { bucket: 'b1' } });
        const s3Profile = (endpoint: string) => ({ id: 'p1', name: 'Alpha', protocol: 's3', host: 'alpha', port: 443, username: 'KEY', options: { bucket: 'b1', endpoint } });
        const run = async (endpoint: string) => {
            const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
                launchStartFolder, launchS3Location, savedCredentialOf, savedPasswordStaysInRust: () => true,
                enqueueExternalUrlConfirm: async () => answer({
                    profileId: 'p1', username: 'KEY', profileEndpoint: 'https://beta.example.com',
                    s3SigningRegion: launchS3Location(s3Link, s3Profile(endpoint) as never).signingRegion,
                }),
                loadSavedServerProfiles: async () => [s3Profile(endpoint)], connectToFtp,
            }));
            await open(s3Link);
        };
        // Edited to gamma while the dialog showed beta: nothing is dialed.
        await run('https://gamma.example.com');
        expect(connectToFtp).not.toHaveBeenCalled();
        // Unchanged: the connect goes to the endpoint shown.
        await run('https://beta.example.com');
        expect(connectToFtp).toHaveBeenCalledTimes(1);
        expect((connectToFtp.mock.calls[0][0] as { options: Record<string, string> }).options.endpoint).toBe('https://beta.example.com');
        // A blank link endpoint (`?endpoint=`) is shown as the profile's and
        // connects there too, never to the bare host.
        const blank = { ...s3Link, options: { bucket: 'b1', endpoint: '' } };
        const shown = launchProfileEndpoint(blank, s3Profile('https://beta.example.com') as never);
        expect(shown).toBe('https://beta.example.com');
        const openBlank = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            launchStartFolder, launchS3Location, savedCredentialOf, savedPasswordStaysInRust: () => true,
            enqueueExternalUrlConfirm: async () => answer({
                profileId: 'p1', username: 'KEY', profileEndpoint: shown,
                s3SigningRegion: launchS3Location(blank, s3Profile('https://beta.example.com') as never).signingRegion,
            }),
            loadSavedServerProfiles: async () => [s3Profile('https://beta.example.com')], connectToFtp,
        }));
        await openBlank(blank);
        expect(connectToFtp).toHaveBeenCalledTimes(2);
        expect((connectToFtp.mock.calls[1][0] as { options: Record<string, string> }).options.endpoint).toBe('https://beta.example.com');
    });

    it('never takes a tab on the bare host for a link confirmed to the endpoint its profile supplies', async () => {
        const s3Link = req({ protocol: 's3', server: 'alpha', username: 'KEY', password: undefined, initialPath: undefined, options: { bucket: 'b1' } });
        const profile = { id: 'p1', name: 'Alpha', protocol: 's3', host: 'alpha', port: 443, username: 'KEY', options: { bucket: 'b1', endpoint: 'https://beta.example.com' } };
        const tabOn = (endpoint?: string) => ({ id: 'tab-alpha', connectionParams: {
            protocol: 's3', server: 'alpha', port: 443, username: 'KEY', savedServerId: 'p1',
            options: { bucket: 'b1', ...(endpoint ? { endpoint } : {}) },
        } });
        const run = async (tab: object) => {
            const switchSession = vi.fn(async () => true);
            const connectToFtp = vi.fn(async (_params: Record<string, unknown>, _opts?: unknown) => undefined);
            const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
                sessions: [tab], launchStartFolder, launchS3Location, savedCredentialOf, savedPasswordStaysInRust: () => true,
                loadSavedServerProfiles: async () => [profile],
                enqueueExternalUrlConfirm: async () => answer({
                    profileId: 'p1', username: 'KEY', folder: '/', profileEndpoint: 'https://beta.example.com',
                    s3SigningRegion: launchS3Location(s3Link, profile as never).signingRegion,
                }),
                switchSession, connectToFtp,
            }));
            await open(s3Link);
            return { switchSession, connectToFtp };
        };
        // The tab on alpha itself: the dialog confirmed beta, so it is not
        // taken; the connect goes to beta.
        const bare = await run(tabOn());
        expect(bare.switchSession).not.toHaveBeenCalled();
        expect(bare.connectToFtp).toHaveBeenCalledTimes(1);
        expect((bare.connectToFtp.mock.calls[0][0] as { options: Record<string, string> }).options.endpoint).toBe('https://beta.example.com');
        // A tab of the same profile on beta is the confirmed destination.
        expect(switchCalls((await run(tabOn('https://beta.example.com'))).switchSession)).toContainEqual(['tab-alpha', expect.any(ConnectScope)]);
    });

    it('signs a blank-endpoint link with the region of the profile endpoint it connects to, in the dialog and the connect', async () => {
        const wasabi = { id: 'pw', name: 'Wasabi', protocol: 's3', providerId: 'wasabi', host: 'alpha', port: 443, username: 'KEY',
            options: { bucket: 'b1', endpoint: 'https://s3.eu-central-2.wasabisys.com' } };
        const blank = req({ protocol: 's3', server: 'alpha', username: 'KEY', password: undefined, initialPath: undefined, options: { bucket: 'b1', endpoint: '' } });
        expect(launchLinkOptions(blank)).toEqual({ bucket: 'b1' });
        // The dialog: the region shown is the one of the endpoint the connect uses.
        const pending: { current: { resolve: (answer: unknown) => void } | null } = { current: null };
        const setExternalUrlConfirm = vi.fn();
        const enqueue = await load<(r: OpenRequest) => Promise<unknown>>('enqueueExternalUrlConfirm', {
            externalUrlConfirmChainRef: { current: Promise.resolve() }, pendingExternalUrlConfirmRef: pending,
            setExternalUrlConfirm, latestOpenRequestsReady: () => true,
            loadSavedServerProfiles: async () => [wasabi],
            savedProfileMatchesLaunch, launchStartFolder, launchS3Location, launchProfileEndpoint,
        });
        const dialog = enqueue(blank);
        await tick(); await tick();
        const shown = setExternalUrlConfirm.mock.calls[0][0] as { s3SigningRegion: string; matchedProfileEndpoint: string };
        expect(shown.matchedProfileEndpoint).toBe('https://s3.eu-central-2.wasabisys.com');
        pending.current!.resolve(null);
        await dialog;
        // The connect: with that answer it goes on, and its effective
        // parameters resolve the same region.
        const connectToFtp = vi.fn(async (_params: Record<string, unknown>, _opts?: unknown) => undefined);
        const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            launchStartFolder, launchS3Location, savedCredentialOf, savedPasswordStaysInRust: () => true,
            loadSavedServerProfiles: async () => [wasabi],
            enqueueExternalUrlConfirm: async () => answer({
                profileId: 'pw', username: 'KEY', folder: '/', profileEndpoint: shown.matchedProfileEndpoint, s3SigningRegion: shown.s3SigningRegion,
            }),
            connectToFtp,
        }));
        await open(blank);
        expect(connectToFtp).toHaveBeenCalledTimes(1);
        const params = connectToFtp.mock.calls[0][0] as { providerId?: string; server: string; options: Record<string, string> };
        expect(params.options.endpoint).toBe('https://s3.eu-central-2.wasabisys.com');
        const effective = resolveProfileS3Location(params.providerId ?? 'wasabi', params.options, params.server).signingRegion;
        expect(effective).toBe('eu-central-2');
        expect(shown.s3SigningRegion).toBe(effective);
    });

    it('a profile that matches only after the dialog confirmed none fails closed', async () => {
        const getCredentialWithRetry = vi.fn();
        const connectToFtp = vi.fn(async (_params: Record<string, unknown>) => {});
        const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            enqueueExternalUrlConfirm: async () => answer({ profileId: null, password: '', username: 'alice' }),
            loadSavedServerProfiles: async () => [profile], getCredentialWithRetry, connectToFtp,
        }));
        await open(req({ password: undefined }));
        // The dialog confirmed no profile: a match on the fresh list is
        // never auto-selected, the link is dropped and no secret is read.
        expect(getCredentialWithRetry).not.toHaveBeenCalled();
        expect(connectToFtp).not.toHaveBeenCalled();
    });

    it('an unmatched link with a blank password connects without any saved profile', async () => {
        const getCredentialWithRetry = vi.fn();
        const connectToFtp = vi.fn(async (_params: Record<string, unknown>) => {});
        const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            enqueueExternalUrlConfirm: async () => answer({ profileId: null, password: '', username: 'alice' }),
            loadSavedServerProfiles: async () => [], getCredentialWithRetry, connectToFtp,
        }));
        await open(req({ password: 'carried-pw' }));
        expect(getCredentialWithRetry).not.toHaveBeenCalled();
        expect(connectToFtp).toHaveBeenCalledTimes(1);
        const params = connectToFtp.mock.calls[0][0];
        expect(params.savedServerId).toBeUndefined();
        expect(params.password).toBe('');
    });

    it('the connect reads the confirmed S3 access key id, on a copy, and reuses no open tab for it', async () => {
        const connectToFtp = vi.fn(async (_params: Record<string, unknown>) => {});
        const openSessionMatchesLaunchSpy = vi.fn(() => false);
        const request = req({ protocol: 's3', server: 's3.amazonaws.com', username: undefined, options: { bucket: 'data' } });
        const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            sessions: [{ id: 'S3', connectionParams: {} }],
            enqueueExternalUrlConfirm: async () => answer({ password: 's3-secret', username: 'AKIA-TYPED', s3SigningRegion: 'us-east-1' }),
            openSessionMatchesLaunch: openSessionMatchesLaunchSpy, connectToFtp, launchS3Location,
        }));
        await open(request);
        expect(request.username).toBeUndefined();
        // No profile was confirmed: the key typed in the dialog signs in, so
        // no open tab (authenticated with another secret) is even looked at.
        expect(openSessionMatchesLaunchSpy).not.toHaveBeenCalled();
        expect(connectToFtp.mock.calls[0][0]).toMatchObject({ username: 'AKIA-TYPED', password: 's3-secret' });
        expect((connectToFtp.mock.calls[0] as unknown[])[1]).toMatchObject({ reuseOpenTab: false });
    });

    it('connects an unmatched link with the credentials answered in the dialog', async () => {
        const connectToFtp = vi.fn(async (_params: Record<string, unknown>) => {});
        const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            enqueueExternalUrlConfirm: async () => answer({ profileId: null, password: 'typed-pw', username: 'bob' }),
            connectToFtp,
        }));
        await open(req());
        const params = connectToFtp.mock.calls[0][0] as Record<string, unknown>;
        expect(params.password).toBe('typed-pw');
        expect(params.username).toBe('bob');
    });

    it('a matched profile whose password stays in Rust connects with useSavedCredential and no vault read', async () => {
        const getCredentialWithRetry = vi.fn();
        const connectToFtp = vi.fn(async (_params: Record<string, unknown>) => {});
        const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            enqueueExternalUrlConfirm: async () => answer({ profileId: 'p1' }),
            loadSavedServerProfiles: async () => [profile],
            savedCredentialOf, savedPasswordStaysInRust: () => true,
            getCredentialWithRetry, connectToFtp,
        }));
        await open(req());
        expect(getCredentialWithRetry).not.toHaveBeenCalled();
        const params = connectToFtp.mock.calls[0][0] as Record<string, unknown>;
        expect(params.useSavedCredential).toBe(true);
        expect(params.profileTarget).toEqual(savedCredentialOf(profile as never, true).profileTarget);
        expect(params.password).toBe('');
        expect(params.savedServerId).toBe('p1');
    });

    it('re-checks readiness after the profile-list await, before anything else', async () => {
        let ready = true;
        const connectToFtp = vi.fn(async (_params: Record<string, unknown>) => {});
        const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            enqueueExternalUrlConfirm: async () => answer({ profileId: 'p1' }),
            loadSavedServerProfiles: async () => { ready = false; return [profile]; },
            latestOpenRequestsReady: () => ready,
            connectToFtp,
        }));
        await open(req());
        expect(connectToFtp).not.toHaveBeenCalled();
    });

    it('re-checks readiness after the vault await, right before the actual connect', async () => {
        let ready = true;
        const getCredentialWithRetry = vi.fn(async () => { ready = false; return 'vault-pw'; });
        const connectToFtp = vi.fn(async (_params: Record<string, unknown>) => {});
        const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            enqueueExternalUrlConfirm: async () => answer({ profileId: 'p1' }),
            loadSavedServerProfiles: async () => [profile],
            getCredentialWithRetry,
            latestOpenRequestsReady: () => ready,
            connectToFtp,
        }));
        await open(req());
        expect(getCredentialWithRetry).toHaveBeenCalled();
        expect(connectToFtp).not.toHaveBeenCalled();
    });
});

describe('enqueueExternalUrlConfirm serializes the confirmation dialogs', () => {
    const profile = {
        id: 'p1', name: 'Production', protocol: 'sftp', host: 'example.com', port: 22, username: 'alice',
    };
    const setup = () => {
        const chain = { current: Promise.resolve() as Promise<unknown> };
        const pending: { current: { resolve: (answer: unknown) => void } | null } = { current: null };
        const setExternalUrlConfirm = vi.fn();
        let ready = true;
        const context = {
            externalUrlConfirmChainRef: chain, pendingExternalUrlConfirmRef: pending,
            setExternalUrlConfirm,
            latestOpenRequestsReady: () => ready,
            loadSavedServerProfiles: async () => [profile],
            savedProfileMatchesLaunch, launchStartFolder, launchS3Location, launchProfileEndpoint,
        };
        return { chain, pending, setExternalUrlConfirm, context, lock: () => { ready = false; } };
    };

    it('one dialog at a time, each naming the exact matched profile id before the modal opens', async () => {
        const { pending, setExternalUrlConfirm, context } = setup();
        const enqueue = await load<(r: OpenRequest) => Promise<unknown>>('enqueueExternalUrlConfirm', context);
        const first = enqueue(req());
        await tick(); await tick();
        expect(setExternalUrlConfirm).toHaveBeenCalledTimes(1);
        expect(setExternalUrlConfirm.mock.calls[0][0]).toEqual({
            request: req(), matchedProfileName: 'Production', matchedProfileId: 'p1', matchedProfileStart: '/',
            s3SigningRegion: null, matchedProfileEndpoint: null,
        });
        // A second link queues behind the unanswered first one.
        const second = enqueue(req({ initialPath: '/other' }));
        await tick(); await tick();
        expect(setExternalUrlConfirm).toHaveBeenCalledTimes(1);
        const firstAnswer = answer({ profileId: 'p1', username: 'alice' });
        pending.current!.resolve(firstAnswer);
        expect(await first).toBe(firstAnswer);
        await tick(); await tick();
        expect(setExternalUrlConfirm).toHaveBeenCalledTimes(2);
        pending.current!.resolve(null);
        expect(await second).toBeNull();
    });

    it('a lock while the request waits in the queue drops it with null, without a dialog', async () => {
        const { setExternalUrlConfirm, context, lock } = setup();
        const enqueue = await load<(r: OpenRequest) => Promise<unknown>>('enqueueExternalUrlConfirm', context);
        lock();
        expect(await enqueue(req())).toBeNull();
        expect(setExternalUrlConfirm).not.toHaveBeenCalled();
    });

    it('an account change during the profile read drops the link, even when the app is ready again', async () => {
        const { pending, setExternalUrlConfirm, context } = setup();
        let finishRead: (profiles: object[]) => void = () => undefined;
        const enqueue = await load<(r: OpenRequest) => Promise<unknown>>('enqueueExternalUrlConfirm', {
            ...context,
            loadSavedServerProfiles: () => new Promise<object[]>(resolve => { finishRead = resolve; }),
        });
        const result = enqueue(req());
        await tick(); await tick();
        // The account-change handler settles the pending confirmation as it
        // does an open dialog (settleExternalUrlConfirm(null)).
        expect(pending.current).not.toBeNull();
        const cancelled = pending.current!;
        pending.current = null;
        cancelled.resolve(null);
        // The read lands under the new account, with the app ready.
        finishRead([profile]);
        await tick(); await tick();
        expect(await result).toBeNull();
        expect(setExternalUrlConfirm).not.toHaveBeenCalled();
        // The next link is shown as usual.
        const next = enqueue(req({ initialPath: '/next' }));
        await tick(); await tick();
        finishRead([profile]);
        await tick(); await tick();
        expect(setExternalUrlConfirm).toHaveBeenCalledTimes(1);
        pending.current!.resolve(null);
        expect(await next).toBeNull();
    });

    it('a lock that lands during the profile read drops the link without a dialog', async () => {
        const { pending, setExternalUrlConfirm, context, lock } = setup();
        let finishRead: (profiles: object[]) => void = () => undefined;
        const enqueue = await load<(r: OpenRequest) => Promise<unknown>>('enqueueExternalUrlConfirm', {
            ...context,
            loadSavedServerProfiles: () => new Promise<object[]>(resolve => { finishRead = resolve; }),
        });
        const result = enqueue(req());
        await tick();
        lock();
        finishRead([profile]);
        expect(await result).toBeNull();
        expect(setExternalUrlConfirm).not.toHaveBeenCalled();
        expect(pending.current).toBeNull();
    });

    it('a saved profile the matchers cannot read drops that link, never the queue behind it', async () => {
        const { pending, setExternalUrlConfirm, context } = setup();
        let broken = true;
        const enqueue = await load<(r: OpenRequest) => Promise<unknown>>('enqueueExternalUrlConfirm', {
            ...context, logger: { debug: () => undefined },
            savedProfileMatchesLaunch: (...args: Parameters<typeof savedProfileMatchesLaunch>) => {
                if (broken) throw new TypeError('endpoint.trim is not a function');
                return savedProfileMatchesLaunch(...args);
            },
        });
        expect(await enqueue(req())).toBeNull();
        expect(setExternalUrlConfirm).not.toHaveBeenCalled();
        expect(pending.current).toBeNull();
        broken = false;
        const next = enqueue(req({ initialPath: '/next' }));
        await tick(); await tick();
        expect(setExternalUrlConfirm).toHaveBeenCalledTimes(1);
        pending.current!.resolve(null);
        expect(await next).toBeNull();
    });

    it('a profile read that fails drops the link; a read that finds no profile still shows the dialog', async () => {
        const { pending, setExternalUrlConfirm, context } = setup();
        let fail = true;
        const enqueue = await load<(r: OpenRequest) => Promise<unknown>>('enqueueExternalUrlConfirm', {
            ...context,
            loadSavedServerProfiles: async () => { if (fail) throw new Error('vault unreadable'); return []; },
        });
        // An unreadable list is not an empty one: no dialog offers credentials.
        expect(await enqueue(req())).toBeNull();
        expect(setExternalUrlConfirm).not.toHaveBeenCalled();
        expect(pending.current).toBeNull();
        // The next queued link proceeds; an empty list shows its dialog with no match.
        fail = false;
        const next = enqueue(req({ initialPath: '/next' }));
        await tick(); await tick();
        expect(setExternalUrlConfirm).toHaveBeenCalledTimes(1);
        expect(setExternalUrlConfirm.mock.calls[0][0].matchedProfileId).toBeNull();
        pending.current!.resolve(null);
        expect(await next).toBeNull();
    });

    it('no matching profile reports null name and null id, never a guessed one', async () => {
        const { pending, setExternalUrlConfirm, context } = setup();
        const enqueue = await load<(r: OpenRequest) => Promise<unknown>>('enqueueExternalUrlConfirm', context);
        const result = enqueue(req({ server: 'other.example', username: 'bob' }));
        await tick(); await tick();
        expect(setExternalUrlConfirm.mock.calls[0][0].matchedProfileName).toBeNull();
        expect(setExternalUrlConfirm.mock.calls[0][0].matchedProfileId).toBeNull();
        const given = answer();
        pending.current!.resolve(given);
        expect(await result).toBe(given);
    });
});

describe('an OS link opens the folder and region its dialog showed', () => {
    const panels = { setShowConnectionScreen: vi.fn(), setShowRemotePanel: vi.fn(), setShowLocalPreview: vi.fn() };
    // openRemoteUrlSession with the real matchers, a confirmed dialog answer
    // and stand-ins for the connect and the tab switch.
    async function launchWith(context: { sessions: object[]; profiles: object[]; answer: object }) {
        const connectToFtp = vi.fn(async () => undefined);
        const switchSession = vi.fn(async () => true);
        const navigateAfterLaunch = vi.fn();
        const open = await load<(req: object) => Promise<void>>('openRemoteUrlSession', {
            ...panels, sessions: context.sessions, manifestDefaultPort: () => 443,
            remoteConnectPhaseVersionRef: { current: 7 }, latestOpenRequestsReady: () => true, launchReadiness: () => () => true,
            enqueueExternalUrlConfirm: async () => context.answer,
            loadSavedServerProfiles: async () => context.profiles,
            savedProfileMatchesLaunch, openSessionMatchesLaunch, launchStartFolder, launchFolderToOpen, launchEntryToOpen, launchS3Location, launchProfileEndpoint,
            savedCredentialOf, savedPasswordStaysInRust: () => true, getCredentialWithRetry: vi.fn(),
            switchSession, navigateAfterLaunch, connectToFtp,
            launchConnectPhaseRef: { current: null }, openRequestScopesRef: { current: new Set() }, latestActiveSessionId: () => null,
            openRequestScope: () => new ConnectScope(),
        });
        return { open, connectToFtp, switchSession, navigateAfterLaunch };
    }
    const s3Link = { kind: 'remoteUrl', origin: 'urlHandler', protocol: 's3', server: 'objects.example.test', port: 443, username: 'KEY', initialPath: '/', options: { bucket: 'b1' } };
    const customProfile = (region: string) => ({
        id: 'p1', name: 'Objects', protocol: 's3', host: 'objects.example.test', port: 443, username: 'KEY',
        providerId: 'custom-s3', options: { bucket: 'b1', region },
    });
    const tabIn = (region: string) => ({
        id: 'S', connectionParams: { protocol: 's3', server: 'objects.example.test', port: 443, username: 'KEY', providerId: 'custom-s3', options: { bucket: 'b1', region } },
    });
    const answer = (s3SigningRegion: string) => ({ profileId: 'p1', profileStart: '/', folder: '/', s3SigningRegion, profileEndpoint: null, password: '', username: 'KEY' });

    it('never switches to an open tab that signs with another region than the one confirmed', async () => {
        // The profile says us-east-1, the tab kept eu-west-1 after a profile edit.
        const stale = await launchWith({ sessions: [tabIn('eu-west-1')], profiles: [customProfile('us-east-1')], answer: answer('us-east-1') });
        await stale.open(s3Link);
        expect(stale.switchSession).not.toHaveBeenCalled();
        expect(stale.connectToFtp).toHaveBeenCalledTimes(1);
        expect(launchS3Location(s3Link as never, customProfile('us-east-1') as never).signingRegion).toBe('us-east-1');
        // The tab of the confirmed region is reused.
        const same = await launchWith({ sessions: [tabIn('us-east-1')], profiles: [customProfile('us-east-1')], answer: answer('us-east-1') });
        await same.open(s3Link);
        expect(switchCalls(same.switchSession)).toContainEqual(['S', expect.any(ConnectScope)]);
        expect(same.connectToFtp).not.toHaveBeenCalled();
        // The region compared is the one resolved over the matched profile,
        // not the link's alone (which names none and would read us-east-1).
        const viaProfile = await launchWith({ sessions: [tabIn('eu-west-1')], profiles: [customProfile('eu-west-1')], answer: answer('eu-west-1') });
        await viaProfile.open(s3Link);
        expect(switchCalls(viaProfile.switchSession)).toContainEqual(['S', expect.any(ConnectScope)]);
        expect(viaProfile.connectToFtp).not.toHaveBeenCalled();
    });

    it('refuses the link when the profile region changed while the dialog was open', async () => {
        // The dialog showed us-east-1; the profile now resolves eu-west-1.
        const changed = await launchWith({ sessions: [], profiles: [customProfile('eu-west-1')], answer: answer('us-east-1') });
        await changed.open(s3Link);
        expect(changed.connectToFtp).not.toHaveBeenCalled();
        expect(changed.switchSession).not.toHaveBeenCalled();
        // Unchanged: the connect runs with the confirmed region.
        const kept = await launchWith({ sessions: [], profiles: [customProfile('us-east-1')], answer: answer('us-east-1') });
        await kept.open(s3Link);
        expect(kept.connectToFtp).toHaveBeenCalledTimes(1);
    });

    it('hands the confirmed folder to the connect, for a tab that connected while the dialog was open', async () => {
        // The tab is not in the sessions the launch read: only the connect sees it.
        const sftpLink = { kind: 'remoteUrl', origin: 'urlHandler', protocol: 'sftp', server: 'h.example', port: 22, username: 'u', initialPath: '/new' };
        const sftpProfile = { id: 'p', name: 'H', protocol: 'sftp', host: 'h.example', port: 22, username: 'u' };
        const late = await launchWith({ sessions: [], profiles: [sftpProfile], answer: { profileId: 'p', profileStart: '/', folder: '/new', s3SigningRegion: null, profileEndpoint: null, password: '', username: 'u' } });
        await late.open(sftpLink);
        expect(late.connectToFtp).toHaveBeenCalledWith(expect.anything(), {
            initialRemotePath: '/new', reusedTabFolder: '/new', launchReady: expect.any(Function), reuseOpenTab: true,
        });
    });

    it('opens the confirmed folder on the tab the connect reuses, not the folder the tab was left in', async () => {
        const reusable = {
            id: 'T', remotePath: '/old', localPath: '/home', remoteFiles: [],
            connectionParams: { protocol: 'sftp', server: 'h.example', port: 22, username: 'u', password: '', savedServerId: 'p' },
        };
        const order: string[] = [];
        const setter = (name: string) => (value: unknown) => { if (name === 'setCurrentRemotePath') order.push(`tab at ${value}`); };
        // Where a lock lands: during the local-file read, or during the
        // commit barrier navigateAfterLaunch waits for.
        let lockDuring: 'probe' | 'localRead' | 'barrier' | null = null;
        let ready = true;
        const phase = { current: 3 };
        const navigateAfterLaunch = await load<(path: string, protocol: string, id: string, stillReady?: () => boolean) => Promise<unknown>>('navigateAfterLaunch', {
            remoteConnectPhaseVersionRef: phase, latestActiveSessionId: () => 'T', logger: { debug: () => undefined }, launchEntryNavRef: { current: null },
            afterCommit: async () => { if (lockDuring === 'barrier') ready = false; },
            // A folder that is gone opens nothing (the navigation returns null).
            latestChangeRemoteDirectory: async (path: string, protocol: string) => { order.push(`open ${path} ${protocol} on T`); return path === '/gone' ? null : path; },
        });
        const run = async (opts: object, lock: typeof lockDuring = null) => {
            order.length = 0;
            lockDuring = lock;
            ready = true;
            const connect = await load<(params: object, opts: object) => Promise<void>>('connectToFtpImpl', {
                connectAbortEpochRef: { current: 0 }, accountChangeGeneration: () => 0, remoteConnectPhaseVersionRef: { current: 3 },
                setTotpAutoRetry: () => undefined, totpRetryCountRef: { current: 0 }, connectionParams: {}, quickConnectDirs: { remoteDir: '', localDir: '' },
                splitInlineHostPort, setConnectionParams: () => undefined, normalizeProviderConnectionParams: (p: object) => p,
                logger: { debug: () => undefined }, redactServerForLog: (v: string) => v,
                isOAuthProvider: () => false, isFourSharedProvider: () => false, backendMark: () => 0, parkActiveSession: () => undefined,
                usesProviderApi: () => true, loadedOptionOn: () => false, notify: { error: () => order.push('error') }, t: (k: string) => k,
                connectStartFolder, launchConnectFolder, sessions: [reusable], reusesOpenTab: () => true,
                backendReplacementSeqRef: { current: 0 }, backendTeardownsRef: { current: 0 },
                probeAliveArgs: () => ({}),
                invoke: async (cmd: string) => {
                    if (cmd === 'provider_probe_alive') {
                        order.push('probe');
                        if (lockDuring === 'probe') ready = false;
                        return true;
                    }
                    if (cmd === 'get_local_files' && lockDuring === 'localRead') ready = false;
                    return [];
                },
                setActiveSessionId: setter('setActiveSessionId'), setSessions: () => undefined,
                confirmBackendConnection: () => undefined, setIsConnected: () => undefined, setShowRemotePanel: () => undefined,
                setShowLocalPreview: () => undefined, setShowConnectionScreen: () => undefined, setIsSyncNavigation: () => undefined,
                setSyncBasePaths: () => undefined, setRemoteFiles: () => undefined, setCurrentRemotePath: setter('setCurrentRemotePath'),
                setSelectedRemoteFiles: () => undefined, showHiddenFiles: false, setLocalFiles: () => undefined,
                setCurrentLocalPath: () => undefined, fetchStorageQuota: () => undefined, quotaTabOf: () => null,
                navigateAfterLaunch,
            });
            // The fall-through reconnect is not modelled: it fails on its
            // first missing stand-in, after the reuse decision.
            await connect({ protocol: 'sftp', server: 'h.example', port: 22, username: 'u', password: '', savedServerId: 'p' }, { ...opts, reportLanding: (folder: string, phase: number) => order.push(`landed ${folder} in ${phase}`) }).catch(() => order.push('reconnect'));
            return [...order];
        };
        // The connect reports the reused tab (`reportLanding`) only once the
        // launch folder opened there (the reuse note of review 6404138295),
        // with that folder and the connect's phase.
        expect(await run({ initialRemotePath: '/new', reusedTabFolder: '/new' })).toEqual(['probe', 'tab at /old', 'open /new sftp on T', 'landed /new in 3']);
        expect(await run({ initialRemotePath: '/gone', reusedTabFolder: '/gone' })).toEqual(['probe', 'tab at /old', 'open /gone sftp on T']);
        // A connect that names no launch folder restores the tab as it was (#128-C).
        expect(await run({})).toEqual(['probe', 'tab at /old', 'landed /old in 3']);
        // An OS link keeps its readiness check: a lock during the local read,
        // or during the commit barrier, opens no remote folder.
        const osLink = { initialRemotePath: '/new', reusedTabFolder: '/new', launchReady: () => ready };
        expect(await run(osLink)).toEqual(['probe', 'tab at /old', 'open /new sftp on T', 'landed /new in 3']);
        expect(await run(osLink, 'probe')).toEqual(['probe']);
        expect(await run(osLink, 'localRead')).toEqual(['probe', 'tab at /old']);
        expect(await run(osLink, 'barrier')).toEqual(['probe', 'tab at /old']);
        // A trusted launch (no check) navigates as before.
        expect(await run({ initialRemotePath: '/new', reusedTabFolder: '/new' }, 'localRead')).toEqual(['probe', 'tab at /old', 'open /new sftp on T', 'landed /new in 3']);
        // A launch that must sign in with its own credentials never takes the tab over.
        expect(await run({ ...osLink, reuseOpenTab: false })).toEqual(['reconnect']);
    });

    it('an unmatched OS link signs in with its dialog answer, never on an open tab for the same destination', async () => {
        const sftpLink = { kind: 'remoteUrl', origin: 'urlHandler', protocol: 'sftp', server: 'h.example', port: 22, username: 'u', initialPath: '/new' };
        const openTab = { id: 'S', connectionParams: { protocol: 'sftp', server: 'h.example', port: 22, username: 'u', password: 'other-pw' } };
        const unmatched = (password: string) => ({ profileId: null, profileStart: null, folder: '/new', s3SigningRegion: null, profileEndpoint: null, password, username: 'u' });
        for (const password of ['typed-pw', '']) {
            const run = await launchWith({ sessions: [openTab], profiles: [], answer: unmatched(password) });
            await run.open(sftpLink);
            expect(run.switchSession).not.toHaveBeenCalled();
            expect(run.navigateAfterLaunch).not.toHaveBeenCalled();
            expect(run.connectToFtp).toHaveBeenCalledTimes(1);
            const [params, opts] = run.connectToFtp.mock.calls[0] as unknown as [Record<string, unknown>, Record<string, unknown>];
            expect(params.password).toBe(password);
            expect(params.savedServerId).toBeUndefined();
            expect(opts.reuseOpenTab).toBe(false);
        }
        // The profile the dialog confirmed keeps reusing its open tab.
        const sftpProfile = { id: 'p', name: 'H', protocol: 'sftp', host: 'h.example', port: 22, username: 'u' };
        const matched = await launchWith({
            sessions: [openTab], profiles: [sftpProfile],
            answer: { profileId: 'p', profileStart: '/', folder: '/new', s3SigningRegion: null, profileEndpoint: null, password: '', username: 'u' },
        });
        await matched.open(sftpLink);
        expect(switchCalls(matched.switchSession)).toContainEqual(['S', expect.any(ConnectScope)]);
        expect(matched.navigateAfterLaunch).toHaveBeenCalledWith('/new', 'sftp', 'S', expect.any(Function));
        expect(matched.connectToFtp).not.toHaveBeenCalled();
        // So does a trusted launch.
        const trusted = await launchWith({ sessions: [openTab], profiles: [], answer: unmatched('') });
        await trusted.open({ ...sftpLink, origin: 'commandLine' });
        expect(switchCalls(trusted.switchSession)).toContainEqual(['S', undefined]);
        expect(trusted.navigateAfterLaunch).toHaveBeenCalledWith('/new', 'sftp', 'S');
    });
});

describe('a lock stops an OS link between its consent and its connection', () => {
    // The lock handling and the pieces of the connect it reaches, as App.tsx
    // writes them; only their surroundings are stood in.
    const lockSource = [
        slice('supersedeLaunchConnect'),
        slice('openRequestScope'),
        slice('dropOpenRequestWork'),
        slice('launchReadiness'),
    ].join('\n');
    const hostKeyBlock = (() => {
        const from = app.indexOf('        if (isSshProtocol(protocol)) {\n          const target');
        const to = app.indexOf('        parkActiveSession();\n', from);
        if (from < 0 || to < 0) throw new Error('App.tsx has no host-key block');
        return app.slice(from, to + '        parkActiveSession();\n'.length);
    })();
    const lockKit = (phase: { current: number }, ready: { value: boolean }) => {
        const kit = {
            remoteConnectPhaseVersionRef: phase, launchConnectPhaseRef: { current: null as number | null },
            openRequestScopesRef: { current: new Set<ConnectScope>() }, remoteConnectPhaseRef: { current: 'connect' as unknown },
            releaseRemoteNavigation: vi.fn(), supersedeOlderConnects: vi.fn(async () => undefined),
            settleExternalUrlConfirm: vi.fn(), latestOpenRequestsReady: () => ready.value,
            ConnectScope, CONNECT_CANCELLED_MARKER: 'CONNECT_CANCELLED',
            launchEntryWaitRef: { current: null as { stillReady?: () => boolean } | null },
            openRequestDropsRef: { current: 0 },
            launchEntryNavRef: { current: null as Promise<unknown> | null },
            launchEntryNavOsLinkRef: { current: false },
        };
        return kit;
    };
    async function loadLock(kit: Record<string, unknown>) {
        const { code } = await transformWithOxc(`${lockSource}\nreturn { supersedeLaunchConnect, openRequestScope, dropOpenRequestWork, launchReadiness };`, 'lock.ts');
        return new Function(...Object.keys(kit), code)(...Object.values(kit)) as {
            supersedeLaunchConnect: () => void; openRequestScope: () => ConnectScope; dropOpenRequestWork: () => void;
            launchReadiness: () => () => boolean;
        };
    }

    // Review r4972415409: a lock cancels an OS link's last segment still
    // waiting on its listing, so an unlock does not resume it; a trusted
    // launch's waits on as before.
    it('a lock drops the last segment an OS link is still waiting to open', async () => {
        const kit = lockKit({ current: 5 }, { value: false });
        const lock = await loadLock(kit);
        kit.launchEntryWaitRef.current = { stillReady: () => true };
        lock.dropOpenRequestWork();
        expect(kit.launchEntryWaitRef.current).toBeNull();
        const trusted = {};
        kit.launchEntryWaitRef.current = trusted;
        lock.dropOpenRequestWork();
        expect(kit.launchEntryWaitRef.current).toBe(trusted);
    });

    // CLI review of the whole PR: the navigation into the last segment that an
    // OS link already started is dropped by a lock too, so its response does
    // not change the folder after it; a trusted launch's goes on.
    it("a lock drops an OS link's running navigation into its last segment", async () => {
        for (const osLink of [true, false]) {
            const kit = lockKit({ current: 5 }, { value: false });
            const lock = await loadLock(kit);
            const opening = new Promise<unknown>(() => {});
            kit.launchEntryNavRef.current = opening;
            kit.launchEntryNavOsLinkRef.current = osLink;
            lock.dropOpenRequestWork();
            expect(kit.releaseRemoteNavigation).toHaveBeenCalledTimes(osLink ? 1 : 0);
            expect(kit.launchEntryNavRef.current).toBe(osLink ? null : opening);
        }
        // No navigation running: nothing is released.
        const idle = lockKit({ current: 5 }, { value: false });
        (await loadLock(idle)).dropOpenRequestWork();
        expect(idle.releaseRemoteNavigation).not.toHaveBeenCalled();
    });

    // Review r4973851189: the app locks while a launch's 2FA prompt is open or
    // its saved-secret countdown runs. Neither retry starts the cancelled
    // launch's connect, even after the unlock, and its row is settled as
    // cancelled; a retry with no launch, or with one no lock dropped, runs.
    it.each(['manual', 'automatic'] as const)('a lock during the %s 2FA retry wait cancels the launch retry', async (kind) => {
        const ready = { value: true };
        const kit = lockKit({ current: 5 }, ready);
        const lock = await loadLock(kit);
        const run = async (launch: Record<string, unknown> | undefined, lockDuringWait: boolean) => {
            const updateEntry = vi.fn();
            const challenged = await challenge(kind, launch, updateEntry);
            expect(challenged.show()).toBe(true);
            await tick();
            if (lockDuringWait) {
                ready.value = false;
                lock.dropOpenRequestWork();
                ready.value = true;
            }
            const connectToFtp = vi.fn(async () => {});
            const launchRetryCancelled = await loadRetryCancelled({ humanLog: { updateEntry } });
            const totpRetryCountRef = { current: 1 };
            await runRetry(kind, challenged.state, { connectToFtp, launchRetryCancelled, totpRetryCountRef });
            return { connectToFtp, updateEntry, totpRetryCountRef };
        };
        const launch = () => ({ initialRemotePath: '/docs', launchReady: lock.launchReadiness(), onLanded: vi.fn() });
        const cancelled = await run(launch(), true);
        expect(cancelled.connectToFtp).not.toHaveBeenCalled();
        expect(cancelled.updateEntry).toHaveBeenCalledWith('log-1', { status: 'cancelled' });
        if (kind === 'automatic') expect(cancelled.totpRetryCountRef.current).toBe(0);
        const kept = await run(launch(), false);
        expect(kept.connectToFtp).toHaveBeenCalledWith(expect.anything(), expect.objectContaining({ initialRemotePath: '/docs', existingLogId: 'log-1' }));
        const plain = await run(undefined, true);
        expect(plain.connectToFtp).toHaveBeenCalledWith(expect.anything(), expect.objectContaining({ existingLogId: 'log-1' }));
    });

    // Review 6406809946 (App.tsx:9075): an OS link's 2FA retry is recorded as
    // its first connect was, so a lock while the retry connects supersedes it;
    // a retry with no OS link is not recorded and runs on.
    it('a lock while an OS link 2FA retry connects supersedes that connect', async () => {
        const kit = lockKit({ current: 5 }, { value: true });
        const lock = await loadLock(kit);
        const run = async (launchReady: (() => boolean) | undefined) => {
            let finish!: () => void;
            const connectToFtp = vi.fn(() => {
                kit.remoteConnectPhaseVersionRef.current += 1; // asConnectPhase
                return new Promise<void>(resolve => { finish = resolve; });
            });
            const retry = await loadLaunchRetry({ connectToFtp, remoteConnectPhaseVersionRef: kit.remoteConnectPhaseVersionRef, launchConnectPhaseRef: kit.launchConnectPhaseRef });
            const running = retry({ protocol: 'mega' }, { initialRemotePath: '/docs', launchReady, existingLogId: 'log-1' });
            const retryPhase = kit.remoteConnectPhaseVersionRef.current;
            lock.dropOpenRequestWork();
            const superseded = kit.remoteConnectPhaseVersionRef.current !== retryPhase;
            finish();
            await running;
            return { superseded, recorded: kit.launchConnectPhaseRef.current };
        };
        expect(await run(lock.launchReadiness())).toEqual({ superseded: true, recorded: null });
        expect(await run(undefined)).toEqual({ superseded: false, recorded: null });
    });

    // Review 6404800188 (architecture): the open tab's parent navigation is
    // still running when the user locks and unlocks. The readiness the link
    // took stays false after the unlock, so the navigation's return arms
    // nothing; a link confirmed after the unlock is ready again.
    it('a lock and unlock during the parent navigation of an open tab leaves the last segment unarmed', async () => {
        const ready = { value: true };
        const kit = lockKit({ current: 5 }, ready);
        const lock = await loadLock(kit);
        const tab = { id: 'S1', connectionParams: { protocol: 'sftp', server: 'example.com', port: 22, username: 'alice', savedServerId: 'p1' } };
        const profile = { id: 'p1', name: 'Production', protocol: 'sftp', host: 'example.com', port: 22, username: 'alice' };
        const run = async (lockDuringNavigation: boolean) => {
            const waitRef: { current: unknown } = { current: null };
            const armLaunchEntry = await load<(...args: unknown[]) => Promise<void>>('armLaunchEntry', {
                afterCommit: async () => {}, remoteConnectPhaseVersionRef: kit.remoteConnectPhaseVersionRef,
                latestLaunchTab: () => ({ session: tab, path: '/usr/local/nagios', displayPath: '/usr/local/nagios' }),
                launchEntryWaitRef: waitRef, setLaunchEntryArmed: vi.fn(), sameLaunchFolder: (a: string, b: string) => a === b,
            });
            const navigateAfterLaunch = vi.fn(async (path: string) => {
                if (lockDuringNavigation) {
                    ready.value = false;
                    lock.dropOpenRequestWork();
                    ready.value = true;
                }
                return path;
            });
            const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
                sessions: [tab], loadSavedServerProfiles: async () => [profile], savedCredentialOf, savedPasswordStaysInRust: () => true,
                enqueueExternalUrlConfirm: async () => answer({ profileId: 'p1', folder: '/usr/local/nagios', entry: 'etc' }),
                latestOpenRequestsReady: () => ready.value, launchReadiness: lock.launchReadiness,
                remoteConnectPhaseVersionRef: kit.remoteConnectPhaseVersionRef, navigateAfterLaunch, armLaunchEntry,
            }));
            await open(req({ path: 'sftp://alice@example.com/usr/local/nagios/etc', name: 'etc', isDir: false, initialPath: '/usr/local/nagios', password: undefined }));
            expect(navigateAfterLaunch).toHaveBeenCalledWith('/usr/local/nagios', 'sftp', 'S1', expect.any(Function));
            return waitRef.current;
        };
        expect(await run(true)).toBeNull();
        expect(ready.value).toBe(true);
        expect(await run(false)).toMatchObject({ entry: 'etc', sessionId: 'S1' });
    });

    it('a lock during the host-key prompt ends an OS link connect before it parks or disconnects anything', async () => {
        const run = async (osLink: boolean) => {
            const phase = { current: 5 };
            const ready = { value: true };
            const kit = lockKit(phase, ready);
            const lock = await loadLock(kit);
            if (osLink) kit.launchConnectPhaseRef.current = 5;
            const ctx: Record<string, unknown> = {
                protocol: 'sftp', effectiveParams: { server: 'h', port: 22 }, normalizeProviderConnectionParams: (p: unknown) => p,
                connectPhase: 5, remoteConnectPhaseVersionRef: phase, logId: 'log-a',
                isSshProtocol: (protocol: string) => protocol === 'sftp',
                // The app locks while the prompt is open; the user then accepts.
                checkSftpHostKey: async () => { ready.value = false; lock.dropOpenRequestWork(); return true; },
                setLoading: vi.fn(), humanLog: { updateEntry: vi.fn() }, parkActiveSession: vi.fn(),
            };
            const { code } = await transformWithOxc(`async () => {\n${hostKeyBlock}\nreturn 'went on';\n}\n`, 'host-key.ts');
            const outcome = await (new Function(...Object.keys(ctx), `return (${code.trim().replace(/;$/, '')})()`)(...Object.values(ctx)) as Promise<unknown>);
            return { outcome, ctx, kit };
        };
        const os = await run(true);
        expect(os.outcome).not.toBe('went on');
        // Nothing of the open tab goes: the park (and the disconnects that
        // follow it) never run, and the entry reads cancelled.
        expect(os.ctx.parkActiveSession).not.toHaveBeenCalled();
        expect((os.ctx.humanLog as { updateEntry: ReturnType<typeof vi.fn> }).updateEntry).toHaveBeenCalledWith('log-a', { status: 'cancelled' });
        expect(os.kit.supersedeOlderConnects).toHaveBeenCalledWith(6);
        expect(os.kit.remoteConnectPhaseRef.current).toBe(false);
        // A trusted launch is not an OS link: the same lock leaves its connect alone.
        const trusted = await run(false);
        expect(trusted.outcome).toBe('went on');
        expect(trusted.kit.supersedeOlderConnects).not.toHaveBeenCalled();
    });

    it('a lock during a suspended preparation sends no connect, releases the held probe and clears loading', async () => {
        // The real provider connect of connectToFtpImpl, from its host-key
        // step to its catch and finally, over the real connect machinery
        // (holdConnectAttempt, runConnect, cancellableConnect, trackedConnect,
        // supersedeOlderConnects) and the real lock handling. A name neither
        // given nor global reads as a stub (a helper of the
        // block that decides nothing here, such as a log label).
        const span = (from: string, to: string) => {
            const a = app.indexOf(from);
            const b = app.indexOf(to, a);
            if (a < 0 || b < 0) throw new Error(`App.tsx has no ${from}`);
            return app.slice(a, b + to.length);
        };
        const machinery = span('  const cancelConnectAttempt = useCallback(', '  // Esc aborts an in-progress connection');
        const provider = span('      let heldProbeToken: string | null = null;\n\n      try {\n        // SEC-P1-06',
            '      finally {\n        if (heldProbeToken) releaseHeldAttempt(heldProbeToken);\n        setLoading(false);\n      }\n');
        const lock = [slice('supersedeLaunchConnect'), slice('dropOpenRequestWork')].join('\n');
        const { code } = await transformWithOxc(`${machinery}\n${lock}\nconst __connect = async () => {\n${provider}\nreturn 'went on';\n};\nreturn { __connect, dropOpenRequestWork, supersedeLaunchConnect, activeConnectTokenRef };`, 'provider-connect.ts');
        const run = async (lockDuringPreparation: boolean) => {
            const sentCommands: string[] = [];
            const preparation = { release: () => {}, heldToken: null as string | null };
            const setLoading = vi.fn();
            const humanLog = { updateEntry: vi.fn(), logStart: vi.fn(), log: vi.fn() };
            const notify = { info: vi.fn(), error: vi.fn(), warning: vi.fn(), success: vi.fn() };
            let n = 0;
            const given: Record<string, unknown> = {
                useCallback: <F,>(f: F) => f, useRef: <V,>(current: V) => ({ current }), useLatestCallback: <F,>(f: F) => f,
                activeConnectTokenRef: { current: null }, connectCancelledRef: { current: false }, stillConnectingTimerRef: { current: null }, extendHardTimeoutRef: { current: null }, connectWaitOf, duringConnectWait,
                remoteConnectPhaseVersionRef: { current: 5 }, launchConnectPhaseRef: { current: 5 }, remoteConnectPhaseRef: { current: 'connect' },
                openRequestScopesRef: { current: new Set() }, settleExternalUrlConfirm: vi.fn(), releaseRemoteNavigation: vi.fn(),
                makeConnectToken: () => `token-${++n}`, STILL_CONNECTING_DELAY_MS: 8000, CONNECT_HARD_TIMEOUT_MS: 120000,
                replacingBackend: () => () => undefined, setStillConnecting: vi.fn(),
                CONNECT_CANCELLED_MARKER, CONNECT_HARD_TIMEOUT_MARKER, CONNECT_SUPERSEDED_MARKER, ConnectEarlierNotStoppedError,
                isConnectCancelledError, isConnectEarlierNotStoppedError, isConnectHardTimeoutError, isConnectSupersededError,
                resolveSavedKeepWritten, connectEndpoint, scanCaptureOf, startAndScope, ConnectScope,
                connectPhase: 5, protocol: 'webdav', isSshProtocol: () => false, logId: 'log-1', humanLog, notify, setLoading,
                t: (key: string) => key, logger: { debug: vi.fn() }, maskedProviderName: 'dav', providerStartFolder: '/dav/',
                effectiveParams: { savedServerId: 'srv_dav', providerId: 'jianguoyun', server: 'https://dav.jianguoyun.com/dav', port: 443, username: 'a@b.c' },
                accountAtStart: 0, accountChangeGeneration: () => 0,
                loadSavedServerProfilesStrict: async () => [{ id: 'srv_dav', host: 'https://dav.jianguoyun.com/dav', providerId: 'jianguoyun', initialPath: '/dav/', username: 'a@b.c', jianguoyunDavFolder: 'present' }],
                parkActiveSession: vi.fn(), setConnectionParams: vi.fn(), getProviderHostFallback: () => 'dav.jianguoyun.com',
                logConnectionSteps: async () => ({ resolvedIp: null, connectingLogId: 'row-1' }),
                connectUnderRow: vi.fn(<T,>(_row: string, go: () => Promise<T>) => go()),
                totpRetryCountRef: { current: 0 },
                invoke: async (command: string) => {
                    sentCommands.push(command);
                    if (command === 'settle_saved_jianguoyun_dav_folder') return true;
                    if (command === 'provider_connect') return { message: 'ok', warnings: [] };
                    return undefined;
                },
                // The preparation (`buildProviderParams`) suspends until released.
                buildProviderParams: (params: Record<string, unknown>, start: string, _scope: unknown, heldToken: string | null) => {
                    preparation.heldToken = heldToken;
                    return new Promise(resolve => { preparation.release = () => resolve({ effectiveParams: params, providerParams: { protocol: 'webdav', initial_path: start } }); });
                },
            };
            const scope = new Proxy(given, {
                has: (_target, key) => typeof key === 'string' && !(key in globalThis),
                get: (target, key) => {
                    if (typeof key !== 'string') return undefined;
                    if (key in target) return target[key];
                    return (target[key] = vi.fn());
                },
            });
            const kit = new Function('__scope', `with (__scope) { ${code} }`)(scope) as {
                __connect: () => Promise<unknown>; dropOpenRequestWork: () => void; activeConnectTokenRef: { current: string | null };
            };
            const connecting = kit.__connect();
            for (let k = 0; k < 10 && !preparation.heldToken; k++) await tick();
            // Suspended in the preparation, holding the probe's attempt.
            expect(preparation.heldToken).toMatch(/^token-/);
            expect(kit.activeConnectTokenRef.current).toBe(preparation.heldToken);
            expect(sentCommands).toEqual(['provider_disconnect', 'disconnect_ftp', 'settle_saved_jianguoyun_dav_folder']);
            if (lockDuringPreparation) kit.dropOpenRequestWork();
            preparation.release();
            const outcome = await connecting;
            return { outcome, sentCommands, setLoading, humanLog, notify, kit, given };
        };
        const locked = await run(true);
        // The connect is refused on its receipt's phase before it is sent:
        // no provider_connect, no failure toast, the entry reads cancelled.
        expect(locked.sentCommands).not.toContain('provider_connect');
        expect(locked.outcome).toBeUndefined();
        expect(locked.humanLog.updateEntry).toHaveBeenCalledWith('log-1', { status: 'cancelled' });
        expect(locked.notify.error).not.toHaveBeenCalled();
        // The finally released the held probe attempt and cleared the loading state.
        expect(locked.kit.activeConnectTokenRef.current).toBeNull();
        expect(locked.setLoading).toHaveBeenLastCalledWith(false);
        expect((locked.given.remoteConnectPhaseVersionRef as { current: number }).current).toBe(6);
        expect((locked.given.launchConnectPhaseRef as { current: number | null }).current).toBeNull();
        // A connect whose phase a newer one already owns is left alone.
        (locked.given.launchConnectPhaseRef as { current: number | null }).current = 4;
        locked.kit.dropOpenRequestWork();
        expect((locked.given.remoteConnectPhaseVersionRef as { current: number }).current).toBe(6);
        // The same connect with no lock sends provider_connect, under the probe's token.
        const plain = await run(false);
        expect(plain.sentCommands).toContain('provider_connect');
        // The locked run got as far as the send itself (`runConnect` under
        // its log row) and was refused there, on its receipt's phase: no
        // earlier step ended it.
        expect(locked.given.connectUnderRow).toHaveBeenCalledTimes(1);
        expect(plain.given.connectUnderRow).toHaveBeenCalledTimes(1);
    });

    it('records the phase of an OS link connect while it runs, and only for an OS link', async () => {
        const phase = { current: 7 };
        const phaseRef = { current: null as number | null };
        const seen: Array<number | null> = [];
        const connectToFtp = vi.fn(() => {
            phase.current += 1;
            return new Promise<void>(resolve => setTimeout(() => { seen.push(phaseRef.current); resolve(); }, 0));
        });
        const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            remoteConnectPhaseVersionRef: phase, launchConnectPhaseRef: phaseRef, connectToFtp,
            enqueueExternalUrlConfirm: async () => answer({ password: 'pw' }),
        }));
        await open(req());
        expect(seen).toEqual([8]);
        expect(phaseRef.current).toBeNull();
        await open(req({ origin: 'commandLine', password: 'pw' }));
        expect(seen).toEqual([8, null]);
    });

    it('a lock during the switch host-key prompt cancels an OS link switch, even when the prompt is accepted after', async () => {
        const phase = { current: 3 };
        const ready = { value: true };
        const kit = lockKit(phase, ready);
        const lock = await loadLock(kit);
        let accept!: (value: boolean) => void;
        const activated: string[] = [];
        // As App.tsx: the prompt runs as a step of the switch's scope, and a
        // cancelled scope closes it (checkSftpHostKey resolves false).
        const switchSession = vi.fn(async (id: string, scope = new ConnectScope()) => {
            const accepted = await scope.step(() => new Promise<boolean>(resolve => {
                accept = resolve;
                scope.onCancel(() => resolve(false));
            }));
            if (!accepted) return false;
            activated.push(id);
            return true;
        });
        const navigateAfterLaunch = vi.fn();
        const profile = { id: 'p1', name: 'Production', protocol: 'sftp', host: 'example.com', port: 22, username: 'alice' };
        const tab = { id: 'S1', connectionParams: { protocol: 'sftp', server: 'example.com', port: 22, username: 'alice', savedServerId: 'p1' } };
        const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            sessions: [tab], loadSavedServerProfiles: async () => [profile],
            enqueueExternalUrlConfirm: async () => answer({ profileId: 'p1' }),
            latestOpenRequestsReady: () => ready.value,
            openRequestScope: lock.openRequestScope, openRequestScopesRef: kit.openRequestScopesRef,
            switchSession, navigateAfterLaunch,
        }));
        const running = open(req({ password: undefined }));
        await tick(); await tick();
        expect(switchSession).toHaveBeenCalledTimes(1);
        ready.value = false;
        lock.dropOpenRequestWork();
        ready.value = true;
        accept(true);
        await running;
        expect(activated).toEqual([]);
        expect(navigateAfterLaunch).not.toHaveBeenCalled();
        expect(kit.openRequestScopesRef.current.size).toBe(0);
    });
});

describe('an OS link reuses only a tab of the profile its dialog confirmed', () => {
    it('never switches to a tab saved under another profile with the same endpoint and user', async () => {
        const profileA = { id: 'pA', name: 'A', protocol: 'sftp', host: 'example.com', port: 22, username: 'alice' };
        const tabOf = (savedServerId?: string) => ({
            id: 'T', connectionParams: { protocol: 'sftp', server: 'example.com', port: 22, username: 'alice', ...(savedServerId ? { savedServerId } : {}) },
        });
        const run = async (tab: object, origin: OpenRequest['origin'] = 'urlHandler') => {
            const switchSession = vi.fn(async () => true);
            const connectToFtp = vi.fn(async () => undefined);
            const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
                sessions: [tab], loadSavedServerProfiles: async () => [profileA], savedCredentialOf, savedPasswordStaysInRust: () => true,
                enqueueExternalUrlConfirm: async () => answer({ profileId: 'pA' }),
                switchSession, connectToFtp,
            }));
            await open(req({ password: undefined, origin }));
            return { switchSession, connectToFtp };
        };
        // Profile B's tab: not reused, the confirmed profile A connects.
        const other = await run(tabOf('pB'));
        expect(other.switchSession).not.toHaveBeenCalled();
        expect(other.connectToFtp).toHaveBeenCalledTimes(1);
        expect((other.connectToFtp.mock.calls[0] as unknown[])[0]).toMatchObject({ savedServerId: 'pA' });
        // Profile A's own tab, and a tab with no saved profile, are reused.
        expect(switchCalls((await run(tabOf('pA'))).switchSession)).toContainEqual(['T', expect.any(ConnectScope)]);
        expect(switchCalls((await run(tabOf())).switchSession)).toContainEqual(['T', expect.any(ConnectScope)]);
        // A trusted launch keeps the endpoint match.
        expect(switchCalls((await run(tabOf('pB'), 'commandLine')).switchSession)).toContainEqual(['T', undefined]);
    });
});

describe('a saved relative start opens where a fresh connection opens it', () => {
    it('opens a relative start with the same fresh connection whether or not a tab is open there', async () => {
        const tab = { id: 'T', connectionParams: { protocol: 'sftp', server: 'example.com', port: 22, username: 'alice', savedServerId: 'p1' } };
        const run = async (start: string, sessions: object[]) => {
            const profile = { id: 'p1', name: 'Prod', protocol: 'sftp', host: 'example.com', port: 22, username: 'alice', initialPath: start };
            const switchSession = vi.fn(async () => true);
            const navigateAfterLaunch = vi.fn(async () => undefined);
            const connectToFtp = vi.fn(async (_params: unknown, _opts?: unknown) => undefined);
            const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
                sessions, loadSavedServerProfiles: async () => [profile], savedCredentialOf, savedPasswordStaysInRust: () => true,
                launchStartFolder,
                // The link names no folder: the dialog showed the profile's start.
                enqueueExternalUrlConfirm: async () => answer({ profileId: 'p1', profileStart: start, folder: start }),
                switchSession, navigateAfterLaunch, connectToFtp,
            }));
            await open(req({ initialPath: undefined, password: undefined }));
            return { switchSession, navigateAfterLaunch, connectToFtp };
        };
        for (const start of ['www', '~/www']) {
            // The same relative start, with no tab open and with a tab of that
            // profile open (left in /var/log, say): the same fresh connection,
            // the same parameters, the start resolved against the login
            // folder; neither the outer switch nor the connect's own reuse
            // (`reuseOpenTab: false`) takes the tab, so it never becomes
            // /var/log/www.
            const fresh = await run(start, []);
            const withTab = await run(start, [tab]);
            for (const outcome of [fresh, withTab]) {
                expect(outcome.switchSession).not.toHaveBeenCalled();
                expect(outcome.navigateAfterLaunch).not.toHaveBeenCalled();
                expect(outcome.connectToFtp).toHaveBeenCalledTimes(1);
                expect((outcome.connectToFtp.mock.calls[0] as unknown[])[1]).toMatchObject({ initialRemotePath: start, reuseOpenTab: false });
            }
            // Each run has its own readiness check: compared by kind, the rest by value.
            const call = (o: typeof fresh) => {
                const [params, opts] = o.connectToFtp.mock.calls[0] as [unknown, Record<string, unknown>];
                return [params, { ...opts, launchReady: typeof opts.launchReady, onLanded: typeof opts.onLanded }];
            };
            expect(call(withTab)).toEqual(call(fresh));
        }
        // A placed start still reuses the open tab, moved to that one folder.
        const placed = await run('/home/alice/www', [tab]);
        expect(switchCalls(placed.switchSession)).toContainEqual(['T', expect.any(ConnectScope)]);
        expect(placed.navigateAfterLaunch).toHaveBeenCalledWith('/home/alice/www', 'sftp', 'T', expect.any(Function));
        expect(placed.connectToFtp).not.toHaveBeenCalled();
    });
});

// Review r4972971331: a fresh MEGA launch to `/docs/Reports` meets a 2FA
// challenge, so its connect returns before it landed and arms nothing. The
// launch goes on with the retry, manual or automatic: the retried connect
// opens `/docs` and its own landing, in its own phase, arms `Reports`. A
// retry that does not land arms nothing.
// App's saved-secret auto-retry effect, fired once at the end of its countdown.
async function autoRetryEffect(context: Record<string, unknown>) {
    const from = app.indexOf('  useEffect(() => {\n    if (!totpAutoRetry) return;');
    const to = app.indexOf('  }, [totpAutoRetry]);', from);
    if (from < 0 || to < 0) throw new Error('App.tsx has no saved-secret auto-retry effect');
    const { code } = await transformWithOxc(`const fire = ${app.slice(from + '  useEffect('.length, to + 3)};`, 'retry.ts');
    return new Function(...Object.keys(context), `${code}\nreturn fire;`)(...Object.values(context)) as () => void;
}

const noTimers = { setTimeout: () => 0, clearTimeout: () => undefined };

// An App `useLatestCallback`, taken as the function it wraps.
async function loadLatest<T>(name: string, context: Record<string, unknown>): Promise<T> {
    const { code } = await transformWithOxc(slice(name, '\n  });\n'), `${name}.ts`);
    return new Function('useLatestCallback', ...Object.keys(context), `${code}\nreturn ${name};`)((f: unknown) => f, ...Object.values(context)) as T;
}
const loadRetryCancelled = (context: Record<string, unknown>) => loadLatest<(...args: unknown[]) => boolean>('launchRetryCancelled', context);
// App's connectLaunchRetry over the given connect and phase refs.
const loadLaunchRetry = (context: Record<string, unknown>) => loadLatest<(...args: unknown[]) => Promise<void>>('connectLaunchRetry', {
    remoteConnectPhaseVersionRef: { current: 1 }, launchConnectPhaseRef: { current: null }, ...context,
});

// A 2FA retry as App starts it, by hand (the prompt's submit) or by the
// saved-secret countdown, through the given connect.
async function runRetry(kind: 'manual' | 'automatic', state: { prompt: unknown; autoRetry: unknown }, given: Record<string, unknown>) {
    const { connectToFtp, ...rest } = given;
    const kit = { connectLaunchRetry: await loadLaunchRetry({ connectToFtp }), ...rest };
    if (kind === 'manual') {
        const submit = await load<(code: string) => Promise<void>>('handleTwoFactorSubmit', {
            twoFactorPrompt: state.prompt, setTwoFactorPrompt: vi.fn(), setConnectingProfileId: vi.fn(), ...kit,
        });
        await submit('123456');
    } else {
        const fire = await autoRetryEffect({ totpAutoRetry: { ...(state.autoRetry as object), secondsLeft: 0 }, setTotpAutoRetry: vi.fn(), window: noTimers, ...kit });
        fire();
        await tick();
    }
}

// What a challenged connect leaves for its retry: App's own
// tryShowTwoFactorPrompt and scheduleTotpAutoRetry, given a launch.
async function challenge(kind: 'manual' | 'automatic', launch: Record<string, unknown> | undefined, updateEntry = vi.fn()) {
    const state: { prompt: unknown; autoRetry: unknown } = { prompt: null, autoRetry: null };
    const kit = {
        totpRetryCountRef: { current: 0 }, setTotpAutoRetry: (value: unknown) => { state.autoRetry = value; },
        humanLog: { updateEntry }, notify: { error: vi.fn() }, t: (key: string) => key,
        setTwoFactorPrompt: (value: unknown) => { state.prompt = value; },
        invoke: async () => ({ code: '000000', seconds_remaining: 3 }),
    };
    const scheduleTotpAutoRetry = await load<(...args: unknown[]) => Promise<void>>('scheduleTotpAutoRetry', kit);
    const tryShowTwoFactorPrompt = await load<(...args: unknown[]) => boolean>('tryShowTwoFactorPrompt', { ...kit, scheduleTotpAutoRetry });
    const params = { protocol: 'mega', server: 'mega.nz', username: 'a@example.com', options: kind === 'automatic' ? { totp_secret: 'S' } : {} };
    return { state, kit, show: () => tryShowTwoFactorPrompt(new Error('EMFAREQUIRED'), params, 'a@example.com', 'log-1', launch) };
}

describe('a launch goes on through a 2FA retry', () => {
    const megaLink = { kind: 'remoteUrl', origin: 'commandLine', protocol: 'mega', server: 'mega.nz', port: 443, username: 'a@example.com', password: 'pw', initialPath: '/docs', name: 'Reports', isDir: false } as OpenRequest;

    // Review r4973851198: the launch's connect runs through App's own
    // connectToFtpLanding. Its first attempt is challenged and hands
    // tryShowTwoFactorPrompt what App's provider branch hands it (the
    // attempt's own options); the retry goes through the wrapper again.
    it.each(['manual', 'automatic'] as const)('the %s retry opens the link folder and arms its last segment on the retry landing', async (kind) => {
        const armLaunchEntry = vi.fn(async () => {});
        let lands = false;
        let challenged: ReturnType<typeof challenge> | null = null;
        const attempts: Record<string, unknown>[] = [];
        const connectToFtpImpl = vi.fn(async (_params: unknown, opts: Record<string, any>) => {
            attempts.push(opts);
            if (attempts.length === 1) {
                challenged = challenge(kind, {
                    initialRemotePath: opts.initialRemotePath, reusedTabFolder: opts.reusedTabFolder,
                    launchReady: opts.launchReady, reuseOpenTab: opts.reuseOpenTab, onLanded: opts.onLanded,
                });
                expect((await challenged).show()).toBe(true);
                return;
            }
            if (lands) opts.reportLanding?.('/docs', 9);
        });
        const connectToFtp = await load<(...args: unknown[]) => Promise<void>>('connectToFtpLanding', { connectToFtpImpl });
        const open = await load<(r: OpenRequest) => Promise<void>>('openRemoteUrlSession', baseContext({
            launchStartFolder, armLaunchEntry, manifestDefaultPort: () => 443, connectToFtp,
        }));
        await open(megaLink);
        await tick();
        expect(armLaunchEntry).not.toHaveBeenCalled();
        const { state } = await challenged!;
        const launchRetryCancelled = await loadRetryCancelled({ humanLog: { updateEntry: vi.fn() } });
        const retry = async (land: boolean) => {
            lands = land;
            await runRetry(kind, state, { connectToFtp, launchRetryCancelled, totpRetryCountRef: { current: 1 } });
            expect(attempts[attempts.length - 1]).toEqual(expect.objectContaining({ initialRemotePath: '/docs', existingLogId: 'log-1' }));
        };
        // A retry that is refused or cancelled lands nowhere: nothing is armed.
        await retry(false);
        expect(armLaunchEntry).not.toHaveBeenCalled();
        await retry(true);
        expect(attempts).toHaveLength(3);
        expect(armLaunchEntry).toHaveBeenCalledTimes(1);
        expect(armLaunchEntry).toHaveBeenCalledWith('Reports', 'mega', 9, { landed: '/docs' }, undefined);
    });
});
