// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// Regression wiring for issue #1211: a profile with a crypt overlay and an
// EMPTY Remote Path must land on the on-wire root at connect, not inside the
// Overlays Path. The phase-2 overlay effect in App.tsx computes the landing
// from the session's serverInitialPath, and smartReanchorOverlay maps an empty
// landing to '/'. Both halves of that contract are exercised here by slicing
// the production blocks out of App.tsx and running them.

import { transformWithOxc } from 'vite';
import { describe, expect, it, vi } from 'vitest';
import app from '../App.tsx?raw';
import { connectLandsOutsideOverlay, isLoginRelativeScope, isWithinCryptScope, placeRemotePath, placeUnderLoginFolder, profileOverlayScope, normCryptScope, normLandingPath, resolveBoundCryptScope, resolveUsernameTemplate } from './cryptScope';
import { loginRelativeForm } from './overlayScope';
import { refusalFor } from './overlayRefusal';
import { assertOverlayActivationCurrent, isOverlayOfProfile } from './profileOverlayUnlock';
import { profileStartAndScope } from './legacyStartFolder';

/** The production takeover helper, run with the same refs and setters as the slice that calls it. */
const RELEASE = app.slice(app.indexOf('  const releaseRemoteNavigation = useLatestCallback('), app.indexOf('  /** Puts the active session tab aside'));

async function execute<T>(source: string, context: Record<string, unknown>, suffix: string): Promise<T> {
    context = { ownership: undefined, navigationOverlayLogId: null, settleNavigationOverlayLog: vi.fn(), assertOverlayActivationCurrent, ...context };
    if (source.includes('releaseRemoteNavigation()') && !('releaseRemoteNavigation' in context)) {
        context.releaseRemoteNavigation = await execute(RELEASE, { ...context, useLatestCallback: (fn: unknown) => fn, invoke: context.invoke ?? (async () => false), releaseRemoteNavigation: null }, 'return releaseRemoteNavigation;');
    }
    const { code } = await transformWithOxc(source, 'crypt-connect-landing.ts');
    return new Function(...Object.keys(context), `return (async () => { ${code}\n${suffix} })();`)(...Object.values(context));
}

// The landing-decision block of the phase-2 overlay effect.
const LANDING_START = 'const activeSess = sessions.find((s) => s.id === activeSessionId);';
const LANDING_END = 'void (async () => {';

function landingBlock(): string {
    const start = app.indexOf(LANDING_START);
    const end = app.indexOf(LANDING_END, start);
    if (start < 0 || end < 0) throw new Error('phase-2 landing block not found in App.tsx');
    return app.slice(start, end);
}

interface FakeSession {
    id: string;
    cryptOverlay?: { remoteScope?: string } | null;
    serverInitialPath?: string;
}

async function landingFor(session: FakeSession): Promise<{ initialLandingPath?: string | null } | undefined> {
    return execute(landingBlock(), {
        sessions: [session],
        activeSessionId: session.id,
        normCryptScope, isWithinCryptScope, currentRemotePath: '/', overlayUnlockInPlaceRef: { current: null }, quotaConnectionRef: { current: 1 },
    }, 'return initialLandingOpts;');
}

// The initial-landing branch of smartReanchorOverlay (runs before the
// cwd-in-view legacy re-anchor; an empty landing is the on-wire root).
const REANCHOR_START = 'if (opts && opts.initialLandingPath !== undefined) {';
const REANCHOR_END = 'const cwdInView = await';

async function reanchorWith(opts: { initialLandingPath?: string | null } | undefined) {
    const start = app.indexOf(REANCHOR_START);
    const end = app.indexOf(REANCHOR_END, start);
    if (start < 0 || end < 0) throw new Error('smartReanchorOverlay initial-landing branch not found in App.tsx');
    const invoke = vi.fn().mockResolvedValue(undefined);
    await execute(app.slice(start, end), {
        opts,
        invoke,
        normLandingPath,
        assertOverlayActivationCurrent,
    }, '');
    return { invoke };
}

describe('crypt overlay connect landing (#1211)', () => {
    it('empty Remote Path with a non-empty scope lands on the on-wire root', async () => {
        const opts = await landingFor({ id: 's1', cryptOverlay: { remoteScope: '/Vault' }, serverInitialPath: undefined });
        expect(opts).toEqual({ initialLandingPath: '' });
    });

    it('the landing is the Remote Path the connect opened, spaces included', async () => {
        // The connect enters the Remote Path as given (FTP sends `CWD    `), so
        // a name of spaces is a folder of that name, not the on-wire root.
        const opts = await landingFor({ id: 's1', cryptOverlay: { remoteScope: '/Vault' }, serverInitialPath: '   ' });
        expect(opts).toEqual({ initialLandingPath: '   ' });
        const named = await landingFor({ id: 's1', cryptOverlay: { remoteScope: '/Vault' }, serverInitialPath: '/docs ' });
        expect(named).toEqual({ initialLandingPath: '/docs ' });
    });

    it('a configured Remote Path remains the landing', async () => {
        const opts = await landingFor({ id: 's1', cryptOverlay: { remoteScope: '/Vault' }, serverInitialPath: '/docs' });
        expect(opts).toEqual({ initialLandingPath: '/docs' });
    });

    it('a whole-remote overlay (empty scope) keeps the legacy re-anchor', async () => {
        const opts = await landingFor({ id: 's1', cryptOverlay: { remoteScope: '' }, serverInitialPath: '' });
        expect(opts).toBeUndefined();
    });

    it('smartReanchorOverlay maps an empty landing to provider_change_dir("/")', async () => {
        for (const initialLandingPath of ['', '/', null]) {
            const { invoke } = await reanchorWith({ initialLandingPath });
            expect(invoke.mock.calls).toEqual([['provider_change_dir', { path: '/' }]]);
        }
    });

    it('smartReanchorOverlay moves to a non-empty landing path', async () => {
        const { invoke } = await reanchorWith({ initialLandingPath: '/docs' });
        expect(invoke.mock.calls).toEqual([['provider_change_dir', { path: '/docs' }]]);
    });

    it('smartReanchorOverlay lands on the Remote Path as given, spaces included', async () => {
        // The anchor's normCryptScope trims: `/docs ` would land on `/docs`,
        // and a name of spaces on the root.
        for (const [given, path] of [['/docs ', '/docs '], [' docs/', '/ docs'], ['   ', '/   ']]) {
            const { invoke } = await reanchorWith({ initialLandingPath: given });
            expect(invoke.mock.calls).toEqual([['provider_change_dir', { path }]]);
        }
    });
});

/** The entry of a navigation into the scope, with the production function that puts the overlay back. */
function scopeEntry(end: string): string {
    const slice = (from: string, to: string) => {
        const start = app.indexOf(from);
        const stop = app.indexOf(to, start);
        if (start < 0 || stop < 0) throw new Error(`scope-entry block not found in App.tsx: ${from}`);
        return app.slice(start, stop + to.length);
    };
    return 'let reactivatedOverlayForNav = false; let reactivatedOverlayGeneration; let navGeneration; let guiTarget; let targetLeft;\n'
        + slice('  const showTabOverlayLocked = (', '\n  };\n')
        + slice('  const reopenTabOverlay = async (', '\n  };\n')
        + slice('const overlayKind = activeSession?.cryptOverlayKind', ': null);\n')
        + slice('const reactivated = await reopenTabOverlay(activeSession,', end);
}
const ENTERED = 'reactivatedOverlayForNav = true;';
/** The profile's binding opens the overlay the tab is on. */
const ofProfile = (kind: string | null) => ({ activeBoundRemoteScope: '/Crypt', isOverlayOfProfile, getEnabledProfileOverlay: async () => ({ kind: kind ?? 'aerocrypt', anchor: '/Crypt' }) });

describe('crypt overlay scope-entry recovery', () => {
    async function enterScope(kind: string | null, reactivated: boolean, refusalProfile = 'srv_1') {
        const setLockedOverlayProfile = vi.fn();
        const run = execute(scopeEntry(ENTERED), {
            ...ofProfile(kind),
            activeSession: { savedServerId: 'srv_1', cryptOverlayKind: kind },
            navId: 7, remoteNavCounter: { current: 7 },
            overlayBinding: { vaultId: 'live_vault', prefix: 'aerocrypt_provider' },
            maybeAutoUnlockProfileOverlay: vi.fn().mockResolvedValue(reactivated),
            setOverlayDecrypting: vi.fn(),
            setPendingOverlayUnlock: vi.fn(),
            setLockedOverlayProfile,
            setAeroCryptVaultId: vi.fn(), setRcloneCryptVaultId: vi.fn(), setCryptOverlayOwner: vi.fn(),
            overlayReloadedVaultRef: { current: null }, lockSessionCryptOverlay: vi.fn(),
            overlayRefusalRef: { current: { savedServerId: refusalProfile, kind: kind ?? 'aerocrypt', reason: 'Supply the missing salt.' } },
            refusalFor,
        }, '');
        // The successful branch assigns the surrounding navigation flag.
        return { run, setLockedOverlayProfile };
    }

    it.each(['aerocrypt', 'rclone-crypt', null])('offers manual recovery after a failed %s scope-entry unlock', async (kind) => {
        const { run, setLockedOverlayProfile } = await enterScope(kind, false);
        await expect(run).rejects.toThrow('Failed to re-apply crypt overlay for this scope.');
        expect(setLockedOverlayProfile).toHaveBeenCalledWith({
            savedServerId: 'srv_1', kind: kind ?? 'aerocrypt', reason: kind === 'rclone-crypt' ? 'Supply the missing salt.' : undefined,
        });
    });

    it('does not show a refusal belonging to another profile', async () => {
        const { run, setLockedOverlayProfile } = await enterScope('rclone-crypt', false, 'srv_other');
        await expect(run).rejects.toThrow('Failed to re-apply crypt overlay for this scope.');
        expect(setLockedOverlayProfile).toHaveBeenCalledWith({ savedServerId: 'srv_1', kind: 'rclone-crypt', reason: undefined });
    });


    it.each(['aerocrypt', 'rclone-crypt'])('clears stale %s state so the real banner gate opens after a failed return', async (kind) => {
        const lockStart = app.indexOf('const lockSessionCryptOverlay = (');
        const lockEnd = app.indexOf('  const cryptOverlaySentinel = ', lockStart);
        const gate = app.match(/\{(lockedOverlayProfile && isConnected && [^\n]+) && \(/)?.[1];
        if (lockStart < 0 || lockEnd < 0 || !gate) throw new Error('recovery or banner block missing');
        const activeSession = { id: 'tab_1', savedServerId: 'srv_1', cryptOverlayKind: kind, cryptOverlayScope: '/Crypt', cryptOverlay: { vaultId: 'stale', kind } };
        let sessions = [activeSession, { ...activeSession, id: 'tab_other', savedServerId: 'srv_other' }];
        let aeroCryptVaultId: string | null = kind === 'aerocrypt' ? 'stale' : null;
        let rcloneCryptVaultId: string | null = kind === 'rclone-crypt' ? 'stale' : null;
        let lockedOverlayProfile: unknown = null;
        let owner: unknown = { savedServerId: 'srv_1' };
        const overlayReloadedVaultRef = { current: 'stale' as string | null };
        const lockSessionCryptOverlay = await execute<(match: { sessionId: string }) => void>(app.slice(lockStart, lockEnd), {
            setSessions: (update: (prev: typeof sessions) => typeof sessions) => { sessions = update(sessions); },
            sessionMatches: (session: typeof activeSession, match: { sessionId: string }) => session.id === match.sessionId,
        }, 'return lockSessionCryptOverlay;');
        await expect(execute(scopeEntry(ENTERED), {
            ...ofProfile(kind), activeSession, overlayBinding: null, navId: 7, remoteNavCounter: { current: 7 },
            maybeAutoUnlockProfileOverlay: async () => null,
            setOverlayDecrypting: vi.fn(), setPendingOverlayUnlock: vi.fn(),
            setAeroCryptVaultId: (id: string | null) => { aeroCryptVaultId = id; },
            setRcloneCryptVaultId: (id: string | null) => { rcloneCryptVaultId = id; },
            setCryptOverlayOwner: (value: unknown) => { owner = value; },
            overlayReloadedVaultRef, lockSessionCryptOverlay,
            setLockedOverlayProfile: (value: unknown) => { lockedOverlayProfile = value; },
            overlayRefusalRef: { current: null }, refusalFor,
        }, '')).rejects.toThrow('Failed to re-apply crypt overlay');
        expect(await execute('', { lockedOverlayProfile, isConnected: true, aeroCryptVaultId, rcloneCryptVaultId, overlayDecrypting: false }, `return !!(${gate});`)).toBe(true);
        expect(sessions[0]).toMatchObject({ cryptOverlay: null, cryptOverlayKind: kind, cryptOverlayScope: '/Crypt' });
        expect(sessions[1].cryptOverlay).toEqual(activeSession.cryptOverlay);
        expect(owner).toBeNull();
        expect(overlayReloadedVaultRef.current).toBeNull();
    });

    it('keeps the recovery banner closed after a successful scope-entry unlock', async () => {
        const { run, setLockedOverlayProfile } = await enterScope('aerocrypt', true);
        await expect(run).resolves.toBeUndefined();
        expect(setLockedOverlayProfile).not.toHaveBeenCalled();
    });
});

describe('crypt overlay deferred connect unlock', () => {
    const DECISION_START = 'const overlayBinding = isProvider ? rawActiveCryptOverlay() : null;';
    const DECISION_END = 'let reactivatedOverlayForNav = false;';

    async function navigationDecisionFor(
        activeSession: { savedServerId?: string; cryptOverlayKind?: string | null },
        at: { path?: string; from?: string; scope?: string; bound?: unknown; place?: (path: string) => Promise<string> } = {},
    ) {
        const start = app.indexOf(DECISION_START);
        const end = app.indexOf(DECISION_END, start);
        if (start < 0 || end < 0) throw new Error('overlay navigation decision block not found in App.tsx');
        return execute(app.slice(start, end), {
            isProvider: true,
            rawActiveCryptOverlay: () => at.bound ?? null,
            activeSession,
            resolveTargetDisplayPath: (_current: string, path: string) => path,
            placeRemotePath,
            normCryptScope,
            navId: 1,
            remoteNavCounter: { current: 1 },
            placeRemote: at.place ?? (async (path: string) => path),
            currentRemoteDisplayPath: at.from ?? '/',
            path: at.path ?? '/Crypt',
            plainPath: true,
            activeBoundRemoteScope: at.scope ?? '/Crypt',
            isWithinCryptScope,
        }, 'return { crossingIn, crossingOut, providerNavPath };');
    }

    it('enters the scope through a saved capability before any vault exists', async () => {
        await expect(navigationDecisionFor({ savedServerId: 'srv_1', cryptOverlayKind: 'aerocrypt' })).resolves.toEqual({
            crossingIn: true,
            crossingOut: false,
            providerNavPath: '/Crypt',
        });
    });

    it('does not route a plain session through the overlay', async () => {
        await expect(navigationDecisionFor({ savedServerId: 'srv_1', cryptOverlayKind: null })).resolves.toEqual({
            crossingIn: false,
            crossingOut: false,
            providerNavPath: '/Crypt',
        });
    });

    // Requested 242: `cd` opens a short path on a Nextcloud whose files root was
    // found at connect, so the window must read it as the backend does. Compared
    // as typed, `/Vault` was outside the anchor: the overlay stayed locked on
    // the way in, and was cleared on the way to one of its own folders.
    it('reads a short path as the folder of the overlay the session opens', async () => {
        const root = '/remote.php/dav/files/alice';
        const scope = `${root}/Vault`;
        const place = async (path: string) => path.startsWith(`${root}/`) ? path : `${root}${path}`;
        const session = { savedServerId: 'srv_1', cryptOverlayKind: 'aerocrypt' };
        expect(isWithinCryptScope(scope, '/Vault'), 'setup, the typed form does not compare').toBe(false);

        await expect(navigationDecisionFor(session, { path: '/Vault', from: root, scope, place })).resolves.toEqual({
            crossingIn: true, crossingOut: false, providerNavPath: scope,
        });
        await expect(navigationDecisionFor(session, { path: '/Vault/sub', from: scope, scope, place, bound: {} })).resolves.toEqual({
            crossingIn: false, crossingOut: false, providerNavPath: '/Vault/sub',
        });
        await expect(navigationDecisionFor(session, { path: '/Other', from: scope, scope, place, bound: {} })).resolves.toEqual({
            crossingIn: false, crossingOut: true, providerNavPath: `${root}/Other`,
        });
    });

    // On an object store `a//b` and `a/b` are two prefixes, and `.` is a name.
    it.each(['/plain/a//b', '/plain/./b'])('leaves the overlay for the folder as typed (%s)', async (path) => {
        // S3 has no spelling of its own: it answers the path it is given.
        await expect(navigationDecisionFor({ savedServerId: 'srv_1', cryptOverlayKind: 'aerocrypt' }, { path, from: '/Crypt', bound: {} })).resolves.toEqual({
            crossingIn: false, crossingOut: true, providerNavPath: path,
        });
    });

    it('gates every connect-time pending unlock on the landing policy', () => {
        expect(app.match(/shouldAutoUnlockOverlayOnConnect\(/g)).toHaveLength(4);
    });

    it('lists OAuth at the configured Remote Path on both connect paths', () => {
        expect(app).toContain("invoke<FileListResponse>('provider_change_dir', { path: oauthInitialPath })");
        expect(app).toContain("invoke<FileListResponse>('provider_change_dir', { path: savedOauthInitialPath })");
    });

    it('classifies the Quick Connect landing instead of the saved profile default', async () => {
        const start = app.indexOf('const getProfileOverlayHint = async (');
        const end = app.indexOf('// Open and Create from', start);
        if (start < 0 || end < 0) throw new Error('profile overlay hint block not found in App.tsx');
        const asGiven = async (path: string) => path;
        const hintFor = (landingPath?: string, profilePath = '/', overlayScope: string | null = '/Crypt', loginFolder: string | null = '/home/alice', protocol = 'ftp', place = asGiven, providerId?: string) => execute(app.slice(start, end), {
            landingPath,
            loadSavedServerProfiles: async () => [{
                id: 'srv_1',
                protocol,
                providerId,
                initialPath: profilePath,
                username: 'alice',
                hasStoredAeroCryptPassword: true,
                aeroCryptOverlay: { enabled: true, kind: 'aerocrypt', remoteScope: overlayScope },
            }],
            resolveUsernameTemplate,
            loginRelativeForm,
            connectLandsOutsideOverlay,
            isLoginRelativeScope,
            placeUnderLoginFolder,
            placeRemotePath,
            placeRemote: place,
            profileOverlayScope,
            profileStartAndScope,
            invoke: async (command: string) => {
                if (command !== 'provider_login_folder') throw new Error(`unexpected ${command}`);
                if (!loginFolder) throw new Error('not reported');
                return loginFolder;
            },
        }, "return getProfileOverlayHint('srv_1', landingPath);");

        await expect(hintFor()).resolves.toMatchObject({ opensOutside: true });
        await expect(hintFor('/Crypt')).resolves.toMatchObject({ opensOutside: false });
        await expect(hintFor('/', '/Crypt', null)).resolves.toMatchObject({ anchor: '/Crypt', opensOutside: true });
        // An SFTP crypt imported from `nas:docs`: `~/docs` is placed under the
        // login folder the session reports, landing and anchor alike.
        await expect(hintFor(undefined, '~/docs', '~/docs')).resolves.toMatchObject({ anchor: '/home/alice/docs', opensOutside: false, loginFolder: '/home/alice' });
        await expect(hintFor(undefined, '~', '~/docs')).resolves.toMatchObject({ anchor: '/home/alice/docs', opensOutside: true });
        await expect(hintFor('/home/alice/docs/sub', '/', '~/docs')).resolves.toMatchObject({ anchor: '/home/alice/docs', opensOutside: false });
        // Not reported: no anchor, and the connect unlocks (fail closed).
        await expect(hintFor(undefined, '~/docs', '~/docs', null)).resolves.toMatchObject({ anchor: null, opensOutside: false, loginFolder: null });
        // Nothing under the login folder asks the session for it.
        await expect(hintFor(undefined, '/', '/Crypt', null)).resolves.toMatchObject({ anchor: '/Crypt', loginFolder: null });
        // #1523 Greptile, extended by #202: SFTP, SCP, FTP and FTPS open a
        // relative Remote Path under the login folder, and an empty Overlays
        // Path is that folder. Read from the root it was `/docs`, the opening
        // fell outside and the connect skipped the unlock.
        for (const protocol of ['sftp', 'scp', 'ftp', 'ftps']) {
            await expect(hintFor('/home/alice/docs', 'docs', '', '/home/alice', protocol)).resolves.toMatchObject({ anchor: '/home/alice/docs', opensOutside: false, loginFolder: '/home/alice' });
            await expect(hintFor(undefined, 'docs', '', '/home/alice', protocol)).resolves.toMatchObject({ anchor: '/home/alice/docs', opensOutside: false });
            await expect(hintFor('/home/alice/docs', 'docs', 'docs/sub', '/home/alice', protocol)).resolves.toMatchObject({ anchor: '/home/alice/docs/sub', opensOutside: true });
        }
        // Elsewhere a relative folder keeps its meaning, and no login folder is asked.
        await expect(hintFor('/docs', 'docs', '', null, 'webdav')).resolves.toMatchObject({ anchor: 'docs', opensOutside: false, loginFolder: null });
        // WebDAV with a files root found at connect: the panel lists
        // `<root>Vault`, so the anchor and the landing are spelled that way,
        // whichever spelling the profile wrote.
        const root = '/remote.php/dav/files/alice';
        const nextcloud = async (path: string) => (path === root || path.startsWith(`${root}/`) ? path : `${root}${path}`);
        const legacyRoot = `${root}/`;
        await expect(hintFor(undefined, legacyRoot, '/Vault', null, 'webdav', nextcloud, 'murena')).resolves.toMatchObject({ anchor: `${root}/Vault`, opensOutside: true });
        await expect(hintFor('/Vault', legacyRoot, '/Vault', null, 'webdav', nextcloud, 'murena')).resolves.toMatchObject({ anchor: `${root}/Vault`, opensOutside: false });
        await expect(hintFor(`${root}/Vault/sub`, legacyRoot, '/Vault', null, 'webdav', nextcloud, 'murena')).resolves.toMatchObject({ anchor: `${root}/Vault`, opensOutside: false });
        await expect(hintFor('/Vault', legacyRoot, `${root}/Vault`, null, 'webdav', nextcloud, 'murena')).resolves.toMatchObject({ anchor: `${root}/Vault`, opensOutside: false });
        await expect(hintFor('/Other', legacyRoot, '/Vault', null, 'webdav', nextcloud, 'murena')).resolves.toMatchObject({ anchor: `${root}/Vault`, opensOutside: true });
        expect(app).toContain('getProfileOverlayHint(overlaySavedId, oauthInitialPath)');
        expect(app).toContain('getProfileOverlayHint(overlaySavedId, startFolder)');
        expect(app).toContain('serverInitialPath: initialPathOverride ?? cachedInitialPath');
        expect(app).toContain('savedOverlayHint ? savedOauthInitialPath : undefined');
        // Both provider connect flows, Quick Connect and saved.
        expect(app.split("overlayHint ? placeUnderLoginFolder(startFolder, overlayHint.loginFolder) || response.current_path || '/' : undefined")).toHaveLength(3);
    });
});


describe('new overlay connection replaces stale frontend vault mirrors', () => {
    const starts = [
        ['Quick Connect OAuth', "const overlayAnchor = overlayHint.anchor || oauthResponse?.current_path || '/';", 'overlaySavedId'],
        ['Quick Connect provider', 'const { folder: startFolder, hint: overlayHint, listed: response } = opening.listed;', 'overlaySavedId'],
        ['saved OAuth', "const savedOverlayAnchor = savedOverlayHint.anchor || savedOauthResp?.current_path || '/';", 'savedOverlaySavedId'],
        ['saved provider', 'const overlayHint = await connectScope.step(() => getProfileOverlayHint(overlaySavedId, startFolder));', 'overlaySavedId'],
    ] as const;

    for (const [index, [label, marker, ownerKey]] of starts.entries()) {
        for (const previousKind of ['aerocrypt', 'rclone-crypt']) {
            it(`${label} clears a previous ${previousKind} mirror before arming the new owner`, async () => {
                const first = app.indexOf(marker);
                const start = index === 1 || index === 3 || label === 'Quick Connect provider'
                    ? app.indexOf('if (overlayHint && overlaySavedId) {', first)
                    : first;
                const end = app.indexOf('markSessionOverlayKind(', start);
                if (start < 0 || end < 0) throw new Error(`${label} activation block missing`);
                // Drop the opening conditional so this runs the actual activation
                // statements without needing the remainder of the connect handler.
                const source = app.slice(start, end).replace(/^if \(overlayHint && overlaySavedId\) \{/, '');
                const vaultId = `provider-overlay:${previousKind}:new-profile`;
                const overlayReloadedVaultRef = { current: vaultId as string | null };
                let aeroId: string | null = previousKind === 'aerocrypt' ? 'previous-aero-vault' : null;
                let rcloneId: string | null = previousKind === 'rclone-crypt' ? 'previous-rclone-vault' : null;
                const setCryptOverlayOwner = vi.fn((owner: unknown) => {
                    expect(aeroId).toBeNull();
                    expect(rcloneId).toBeNull();
                    expect(overlayReloadedVaultRef.current).toBeNull();
                    expect(owner).toEqual({ savedServerId: 'new-profile', sessionId: null });
                });
                await execute(source, {
                    [ownerKey]: 'new-profile',
                    overlayHint: { anchor: '/Crypt' },
                    savedOverlayHint: { anchor: '/Crypt' },
                    oauthResponse: null,
                    savedOauthResp: null,
                    setAeroCryptVaultId: (id: string | null) => { aeroId = id; },
                    setRcloneCryptVaultId: (id: string | null) => { rcloneId = id; },
                    setCryptOverlayOwner,
                    overlayReloadedVaultRef,
                }, '');
                expect(setCryptOverlayOwner).toHaveBeenCalledOnce();
                // Re-unlocking the same profile reuses its sentinel. Its first
                // phase-2 reload must run, while a StrictMode repeat stays gated.
                const guardStart = app.indexOf('const activeVault = aeroCryptVaultId || rcloneCryptVaultId;', app.indexOf('// P3.3 (phase 2)'));
                const guardEnd = app.indexOf('let cancelled = false;', guardStart);
                if (guardStart < 0 || guardEnd < 0) throw new Error('phase-2 reload guard missing');
                const guardContext = {
                    aeroCryptVaultId: previousKind === 'aerocrypt' ? vaultId : null,
                    rcloneCryptVaultId: previousKind === 'rclone-crypt' ? vaultId : null,
                    pendingOverlayUnlock: 'new-profile',
                    overlayReloadedVaultRef,
                };
                await expect(execute(app.slice(guardStart, guardEnd), guardContext, 'return true;')).resolves.toBe(true);
                await expect(execute(app.slice(guardStart, guardEnd), guardContext, 'return true;')).resolves.toBeUndefined();
            });
        }
    }
});


describe('outside-scope provider landing survives Refresh', () => {
    for (const saved of [false, true]) {
        for (const hint of [{ opensOutside: true }, { opensOutside: false }, null]) {
            it(`${saved ? 'saved' : 'Quick Connect'} ${hint === null ? 'plain' : hint.opensOutside ? 'outside-scope' : 'in-scope'} listing keeps its directory contract`, async () => {
                // Quick Connect lists through `openFolder`, the one listing its
                // launch fallback reuses (review 6405880415).
                const marker = saved
                    ? "const response = await connectScope.step(() => withRemoteListSpinner(() => startFolderListing("
                    : 'const openFolder = async (folder: string | null';
                const start = app.indexOf(marker);
                const end = saved ? app.indexOf('// Said once the folder is open', start) : app.indexOf("const launchFolder = opts?.initialRemotePath !== undefined ? placedStart : null;", start);
                if (start < 0 || end < 0) throw new Error('provider landing listing block missing');
                // Filen list(path) can read a folder without moving its cwd.
                // Refresh uses path:null and therefore reads that stored cwd.
                let cwd = '/';
                const invoke = vi.fn(async (command: string, args: { path: string | null }) => {
                    if (command === 'provider_change_dir') cwd = args.path || '/';
                    return { current_path: args.path || cwd, files: [{ name: args.path || cwd }] };
                });
                const response = await execute<{ current_path: string; files: unknown[] }>(app.slice(start, end), {
                    overlayHint: hint,
                    resolvedRemoteDir: '/Parent',
                    resolvedSavedInitialPath: '/Parent',
                    startFolder: '/Parent',
                    connectScope: { step: (op: () => Promise<unknown>) => op() },
                    withRemoteListSpinner: (op: () => Promise<unknown>) => op(),
                    startFolderListing: (_folder: unknown, _protocol: unknown, listing: Promise<unknown>) => listing,
                    connectedParams: { protocol: 'filen' },
                    providerReplacedAt: {},
                    savedProviderReplacedAt: {},
                    listingReason: () => undefined,
                    logger: { debug: vi.fn() },
                    protocol: 'filen',
                    invoke,
                    overlaySavedId: 'p1',
                    getProfileOverlayHint: async () => hint,
                }, saved ? 'return response;' : 'return (await openFolder(startFolder)).listed;');
                expect(response.current_path).toBe('/Parent');
                if (hint?.opensOutside) {
                    expect(invoke).toHaveBeenCalledWith('provider_change_dir', { path: '/Parent' });
                    const refreshed = await invoke('provider_list_files', { path: null });
                    expect(refreshed).toEqual(response);
                } else {
                    expect(invoke).toHaveBeenCalledWith('provider_list_files', { path: '/Parent' });
                    expect(cwd).toBe('/');
                }
            });
        }
    }
});


// A relative start folder is listed once, as the absolute folder the connect
// opened: listed as given, `docs` read `docs/docs` under a `docs` header.
describe('a relative start folder is listed once', () => {
    for (const saved of [false, true]) {
        it(`${saved ? 'saved' : 'Quick Connect'} lists the placed folder`, () => {
            const raw = saved ? 'resolvedSavedInitialPath' : 'resolvedRemoteDir';
            const placed = saved
                ? 'const startFolder = await connectScope.step(() => placeStartFolder(resolvedSavedInitialPath));'
                : 'const placedStart = await placeStartFolder(resolvedRemoteDir);';
            const at = app.indexOf(placed);
            expect(at).toBeGreaterThan(0);
            const listing = app.slice(at + placed.length, app.indexOf('const files = response.files.map', at));
            if (saved) expect(listing).toContain("path: overlayHint?.opensOutside ? startFolder || '/' : startFolder || null");
            else {
                // Quick Connect lists the placed folder through `openFolder`,
                // directly or as the launch folder of the fallback.
                expect(listing).toContain("path: hint?.opensOutside ? folder || '/' : folder || null");
                expect(listing).toContain('const launchFolder = opts?.initialRemotePath !== undefined ? placedStart : null;');
                expect(listing).toContain(': { listed: await openFolder(placedStart), fellBack: false };');
            }
            expect(listing).not.toContain(raw);
        });
    }
    it('places only a folder that is not absolute, and keeps it when the session cannot', async () => {
        const start = app.indexOf('const placeStartFolder = async (');
        const end = app.indexOf('const placeRemote =', start);
        const calls: string[] = [];
        const place = (path: string | null, answer: () => Promise<string>) => execute<string | null>(app.slice(start, end), {
            isLoginRelativeScope,
            invoke: async (_command: string, args: { path: string }) => { calls.push(args.path); return answer(); },
        }, `return placeStartFolder(${JSON.stringify(path)});`);
        await expect(place('docs', async () => '/home/u/docs')).resolves.toBe('/home/u/docs');
        await expect(place('~/docs', async () => '/home/u/docs')).resolves.toBe('/home/u/docs');
        // Not placed: the folder the connect opened (null), never `docs` again.
        await expect(place('docs', async () => { throw new Error('gone'); })).resolves.toBeNull();
        await expect(place('~/docs', async () => { throw new Error('gone'); })).resolves.toBe('~/docs');
        await expect(place('/srv', async () => 'never')).resolves.toBe('/srv');
        await expect(place(null, async () => 'never')).resolves.toBeNull();
        expect(calls).toEqual(['docs', '~/docs', 'docs', '~/docs']);
    });
});

describe('OAuth landing probe recovers the current provider directory', () => {
    for (const saved of [false, true]) {
        async function probe(outcome: 'missing' | 'cancel' | 'fallback-cancel' | 'fallback-error' | 'scope-stale' | 'success') {
            const variable = saved ? 'savedOauthResp' : 'oauthResponse';
            const start = app.indexOf(`let ${variable}: FileListResponse | null = null;`);
            const end = app.indexOf(saved ? 'const savedOverlayAnchor =' : 'const overlayAnchor =', start);
            if (start < 0 || end < 0) throw new Error('OAuth landing probe block missing');
            const source = app.slice(start, end) + '}';
            const current = { current_path: '/home', files: [{ name: 'existing.txt' }] };
            const invoke = vi.fn(async (command: string) => {
                if (command === 'provider_change_dir') {
                    if (outcome === 'success') return { ...current, current_path: '/Landing' };
                    throw new Error(outcome === 'cancel' ? 'LISTING_CANCELLED' : 'directory missing');
                }
                if (outcome === 'fallback-cancel') throw new Error('LISTING_CANCELLED');
                if (outcome === 'fallback-error') throw new Error('listing unavailable');
                return current;
            });
            const assert = vi.fn(() => { if (outcome === 'scope-stale') throw new Error('connect attempt stale'); });
            const run = execute(source, {
                overlayHint: { anchor: '/Crypt', opensOutside: true }, overlaySavedId: 'srv_1',
                savedOverlayHint: { anchor: '/Crypt', opensOutside: true }, savedOverlaySavedId: 'srv_1',
                oauthInitialPath: '/Landing', savedOauthInitialPath: '/Landing',
                invoke, connectLandsOutsideOverlay, withRemoteListSpinner: (op: () => Promise<unknown>) => op(),
                isListingCancelled: (error: unknown) => String(error).includes('LISTING_CANCELLED'),
                connectScope: { step: (op: () => Promise<unknown>) => op(), assert },
            }, `return ${variable};`);
            return { run, invoke, current };
        }

        it.each([
            ['/Crypt/missing', '/home', true],
            ['/Crypt/missing', '/', true],
            ['/outside/missing', '/Crypt/exists', false],
            ['/Crypt/missing', '/Crypt/exists', false],
        ] as const)(`${saved ? 'saved' : 'Quick Connect'} classifies and stores fallback from %s to %s`, async (landing, fallback, outside) => {
            const variable = saved ? 'savedOauthResp' : 'oauthResponse';
            const start = app.indexOf(`let ${variable}: FileListResponse | null = null;`);
            const end = app.indexOf(saved ? 'const savedOverlayAnchor =' : 'const overlayAnchor =', start);
            const sessionStart = app.indexOf(saved ? 'if (await connectScope.step(() => createSession(' : 'if (await createSession(', start);
            const stop = saved ? "=== 'stale') return 'failed' as const;" : "=== 'stale') return;";
            const sessionEnd = app.indexOf(stop, sessionStart) + stop.length;
            if (start < 0 || end < 0 || sessionStart < 0 || sessionEnd <= sessionStart) throw new Error('OAuth probe/session block missing');
            const current = { current_path: fallback, files: [{ name: 'actual-file' }] };
            const createSession = vi.fn(async () => 'live');
            const mark = { replacements: 4, confirmations: 0 };
            const invoke = vi.fn(async (command: string) => {
                if (command === 'provider_change_dir') throw new Error('stale Remote Path');
                return current;
            });
            const opensOutside = connectLandsOutsideOverlay(landing, '/Crypt');
            const hint = await execute<{ opensOutside: boolean }>(app.slice(start, end) + '}\n' + app.slice(sessionStart, sessionEnd), {
                oauthInitialPath: landing, savedOauthInitialPath: landing,
                overlayHint: { anchor: '/Crypt', opensOutside }, overlaySavedId: 'srv_1',
                savedOverlayHint: { anchor: '/Crypt', opensOutside }, savedOverlaySavedId: 'srv_1',
                connectLandsOutsideOverlay, invoke, createSession,
                isListingCancelled: () => false,
                withRemoteListSpinner: (op: () => Promise<unknown>) => op(),
                connectScope: { step: (op: () => Promise<unknown>) => op(), assert: vi.fn() },
                oauthTabName: 'Profile', providerName: 'Profile', effectiveParams: {}, normalizedParams: {},
                oauthLocalDir: '/local', currentLocalPath: '/local', resolvedLocalPath: '/local',
                // The backend mark the branch read when it started.
                oauthReplacedAt: mark, savedOAuthReplacedAt: mark,
            }, `return ${saved ? 'savedOverlayHint' : 'overlayHint'};`);
            expect(hint.opensOutside).toBe(outside);
            expect(createSession).toHaveBeenCalledWith('Profile', {}, fallback, '/local', outside ? current.files : [], undefined, fallback, mark);
        });

        it(`${saved ? 'saved' : 'Quick Connect'} falls back to a usable current listing after landing failure`, async () => {
            const { run, invoke, current } = await probe('missing');
            await expect(run).resolves.toEqual(current);
            expect(invoke).toHaveBeenNthCalledWith(2, 'provider_list_files', { path: null });
        });
        it.each(['cancel', 'fallback-cancel'] as const)(`${saved ? 'saved' : 'Quick Connect'} stops on %s`, async (outcome) => {
            const { run, invoke } = await probe(outcome);
            await expect(run).resolves.toBe(saved ? 'failed' : undefined);
            expect(invoke).toHaveBeenCalledTimes(outcome === 'cancel' ? 1 : 2);
        });
        it(`${saved ? 'saved' : 'Quick Connect'} preserves a transient fallback-listing error`, async () => {
            const { run } = await probe('fallback-error');
            await expect(run).resolves.toBeNull();
        });
        it(`${saved ? 'saved' : 'Quick Connect'} does not fall back when landing succeeds`, async () => {
            const { run, invoke } = await probe('success');
            await expect(run).resolves.toMatchObject({ current_path: '/Landing' });
            expect(invoke).toHaveBeenCalledTimes(1);
        });
        if (saved) {
            it('never falls back after the saved connect scope becomes stale', async () => {
                const { run, invoke } = await probe('scope-stale');
                await expect(run).rejects.toThrow('connect attempt stale');
                expect(invoke).toHaveBeenCalledTimes(1);
            });
        }
    }
});


describe('scope-entry unlock result belongs to its navigation', () => {
    it.each([false, true])('discards an old unlock result (%s) after switching sessions', async (activated) => {
        const switchStart = app.indexOf('// Set active session immediately', app.indexOf('const switchSession = async'));
        const switchEnd = app.indexOf('quotaVersionRef.current++;', switchStart);
        if (switchStart < 0 || switchEnd < 0) throw new Error('navigation ownership blocks missing');
        const remoteNavCounter = { current: 7 };
        const remoteNavInFlightRef = { current: 7 };
        const setters = {
            setOverlayDecrypting: vi.fn(), setPendingOverlayUnlock: vi.fn(),
            setAeroCryptVaultId: vi.fn(), setRcloneCryptVaultId: vi.fn(),
            setCryptOverlayOwner: vi.fn(), lockSessionCryptOverlay: vi.fn(), setLockedOverlayProfile: vi.fn(),
        };
        let finishUnlock!: (value: boolean) => void;
        const unlock = new Promise<boolean>((resolve) => { finishUnlock = resolve; });
        const pending = execute(scopeEntry(ENTERED), {
            ...ofProfile('aerocrypt'), activeSession: { id: 'old_tab', savedServerId: 'old_profile', cryptOverlayKind: 'aerocrypt' },
            overlayBinding: null, navId: 7, remoteNavCounter,
            maybeAutoUnlockProfileOverlay: () => unlock,
            overlayReloadedVaultRef: { current: 'new_tab_vault' },
            overlayRefusalRef: { current: null }, refusalFor, ...setters,
        }, "return 'completed';").catch(() => 'failed');
        await execute(app.slice(switchStart, switchEnd), {
            remoteNavCounter, remoteNavInFlightRef, sessionId: 'new_tab',
            setActiveSessionId: vi.fn(), setShowRemotePanel: vi.fn(), setIsConnected: vi.fn(),
            setRemoteListLoading: vi.fn(), setRemoteListReason: vi.fn(), setOverlayDecrypting: vi.fn(),
        }, '');
        finishUnlock(activated);
        expect(await pending).toBeNull();
        expect(remoteNavCounter.current).toBe(8);
        expect(remoteNavInFlightRef.current).toBe(0);
        for (const setter of Object.values(setters)) expect(setter).not.toHaveBeenCalled();
    });
});

/** A production block of App.tsx, `end` left out. */
function part(start: string, end: string): string {
    const from = app.indexOf(start);
    const to = app.indexOf(end, from);
    if (from < 0 || to < 0) throw new Error(`block not found in App.tsx: ${start}`);
    return app.slice(from, to);
}
type Kind = 'aerocrypt' | 'rclone-crypt';
interface Tab { id: string; savedServerId?: string; status: string; remotePath: string; cryptOverlay?: { kind: Kind; vaultId: string; remoteScope: string } | null; cryptOverlayKind?: Kind | null; cryptOverlayScope?: string | null }
const MARKS = part('  const sessionMatches = (', '  const applyProviderCryptOverlay = ');
const onOverlay = (kind: Kind, folder: string) => ({ cryptOverlay: { kind, vaultId: 'v', remoteScope: folder }, cryptOverlayKind: kind, cryptOverlayScope: folder });

describe('a tab switch and the overlay the tab had', () => {
    /** The tab is reconnected (nothing armed, nothing wrapped) and the switch puts its overlay back. */
    async function comeBack(tab: Partial<Tab>, opts: { bound?: { kind: Kind; anchor: string } | null; unlocks?: boolean; overtaken?: boolean; clearFails?: boolean } = {}) {
        const target: Tab = { id: 'tab', savedServerId: 'p', status: 'connecting', remotePath: '/B/docs', ...tab };
        const page = { tabs: [target], aeroCrypt: null as string | null, rclone: null as string | null, locked: null as object | null, decrypting: false };
        const backend = { closed: null as string | null, wrapped: null as string | null, applied: [] as string[], refuses: (path: string) => backend.closed !== null && isWithinCryptScope(backend.closed, path) };
        const phase = { current: 4 };
        const invoke = vi.fn(async (command: string, args?: { full?: boolean; lockedScope?: string }) => {
            if (command === 'provider_clear_crypt_overlay') {
                if (opts.clearFails) throw new Error('busy');
                backend.wrapped = null; backend.closed = args?.lockedScope ?? null;
            }
            return { files: [], current_path: target.remotePath };
        });
        const bound = opts.bound === undefined ? { kind: 'aerocrypt' as Kind, anchor: '/A' } : opts.bound;
        const maybeAutoUnlockProfileOverlay = vi.fn(async (_profile: string, isCurrent?: () => boolean) => {
            if (opts.overtaken) phase.current++;
            if (opts.unlocks === false || (isCurrent && !isCurrent())) return null;
            backend.applied.push(bound!.anchor); backend.wrapped = bound!.anchor;
            return { vaultId: 'v' };
        });
        const failed = await execute(`${MARKS}\n${part('  const showTabOverlayLocked = (', '  // Puts back the overlay a tab had')}\nlet response;\n${part('      const targetOverlay = targetSession.cryptOverlay;', '      // Another invoke replaced the backend after this switch')}`, {
            targetSession: target, sessionId: target.id, phaseVersion: 4, remoteConnectPhaseVersionRef: phase, invoke, maybeAutoUnlockProfileOverlay,
            normCryptScope, isWithinCryptScope, resolveBoundCryptScope, isOverlayOfProfile, refusalFor, getEnabledProfileOverlay: async (profile?: string) => (profile ? bound : null),
            connectScope: { step: (run: () => Promise<unknown>) => run(), assert: () => {} }, listWithSpinner: (run: () => Promise<unknown>) => run(), isListingCancelled: () => false,
            overlayLogIdRef: { current: null }, overlayRefusalRef: { current: null }, logger: { warn: vi.fn() }, humanLog: { updateEntry: vi.fn() }, t: (key: string) => key,
            setSessions: (update: (tabs: Tab[]) => Tab[]) => { page.tabs = update(page.tabs); }, setCryptOverlayOwner: vi.fn(), setPendingOverlayUnlock: vi.fn(),
            setAeroCryptVaultId: (id: string | null) => { page.aeroCrypt = id; }, setRcloneCryptVaultId: (id: string | null) => { page.rclone = id; },
            setOverlayDecrypting: (on: boolean) => { page.decrypting = on; }, setLockedOverlayProfile: (locked: object | null) => { page.locked = locked; },
            // The tab's folder is there: a folder that is gone is in tabReopenFolder.test.ts.
            leftTabFolder: false, openingFolder: '/', enterFolder: (path: string) => invoke('provider_change_dir', { path } as object), isFolderGone: () => false, enterStartInsteadOf: (refusal: unknown) => { throw refusal; },
        }, '').then(() => null, (error: unknown) => String(error));
        return { page, backend, invoke, failed, tab: page.tabs[0], maybeAutoUnlockProfileOverlay };
    }

    it.each([
        ['in another folder', 'aerocrypt', { kind: 'aerocrypt', anchor: '/A' }], ['of another kind', 'rclone-crypt', { kind: 'aerocrypt', anchor: '/B' }], ['no longer in the profile', 'aerocrypt', null],
    ] as [string, Kind, { kind: Kind; anchor: string } | null][])('leaves an overlay %s locked, and does not open the one of the profile', async (_, kind, bound) => {
        const { page, backend, tab, failed } = await comeBack(onOverlay(kind, '/B'), { bound });
        expect(failed).toBeNull();
        expect(backend.applied).toEqual([]);
        expect(page).toMatchObject({ aeroCrypt: null, rclone: null, decrypting: false, locked: { savedServerId: 'p', kind, adHocScope: '/B' } });
        expect(tab).toMatchObject({ cryptOverlay: null, cryptOverlayKind: kind, cryptOverlayScope: '/B' });
        // The folder on screen is the encrypted one: nothing is written in it.
        expect(backend).toMatchObject({ closed: '/B', wrapped: null });
    });

    it('leaves the overlay of a tab with no saved profile locked too', async () => {
        const { page, backend, tab } = await comeBack({ ...onOverlay('aerocrypt', '/B'), savedServerId: undefined });
        expect(page.locked).toEqual({ savedServerId: undefined, kind: 'aerocrypt', adHocScope: '/B' });
        expect(tab).toMatchObject({ cryptOverlay: null, cryptOverlayKind: 'aerocrypt' });
        expect(backend).toMatchObject({ applied: [], closed: '/B' });
    });

    it('opens the one of the profile when it is the one of the tab', async () => {
        const { page, backend, tab } = await comeBack({ ...onOverlay('aerocrypt', '/A'), remotePath: '/A/docs' });
        expect(backend).toMatchObject({ applied: ['/A'], wrapped: '/A' });
        expect(page).toMatchObject({ aeroCrypt: 'provider-overlay:aerocrypt:p', locked: null });
        expect(tab.cryptOverlay?.remoteScope).toBe('/A');
    });

    it('keeps the profile banner when its overlay did not unlock', async () => {
        const { page, backend } = await comeBack({ ...onOverlay('aerocrypt', '/A'), remotePath: '/A/docs' }, { unlocks: false });
        expect(page.locked).toEqual({ savedServerId: 'p', kind: 'aerocrypt', reason: undefined });
        expect(backend).toMatchObject({ closed: '/A', wrapped: null });
    });

    it.each([['its overlay did not come back', onOverlay('aerocrypt', '/B')], ['it was left locked', { ...onOverlay('aerocrypt', '/B'), cryptOverlay: null }],
        ['it was left open, outside its folder', { ...onOverlay('aerocrypt', '/B'), remotePath: '/plain' }], ['it was left locked, outside its folder', { ...onOverlay('aerocrypt', '/B'), cryptOverlay: null, remotePath: '/plain' }],
    ])('does not end connected when the backend cannot refuse the writes in its folder (%s)', async (_, overlay) => {
        const { failed } = await comeBack(overlay, { clearFails: true });
        expect(String(failed)).toContain('busy');
    });

    it('touches nothing of the switch that overtook it', async () => {
        const { page, backend, invoke, failed } = await comeBack({ ...onOverlay('aerocrypt', '/A'), remotePath: '/A/docs' }, { overtaken: true });
        expect(backend.applied).toEqual([]);
        expect(page.locked).toBeNull();
        expect(String(failed)).toContain('did not re-apply');
        expect(invoke).not.toHaveBeenCalled();
    });

    it.each([
        ['left locked, in its folder', null, '/B/docs', true], ['left locked, outside its folder', null, '/plain', true], ['with its overlay open, outside its folder', onOverlay('aerocrypt', '/B').cryptOverlay, '/plain', false],
    ] as const)('a tab %s refuses the writes in its folder only, in one step', async (_, cryptOverlay, remotePath, full) => {
        const { backend, invoke, failed } = await comeBack({ ...onOverlay('aerocrypt', '/B'), cryptOverlay, remotePath });
        expect(failed).toBeNull();
        expect(backend.applied).toEqual([]);
        expect(['/B/docs/x', '/plain/x', '/Bx/x'].map(backend.refuses)).toEqual([true, false, false]);
        expect(invoke.mock.calls.filter(([command]) => command.includes('crypt'))).toEqual([['provider_clear_crypt_overlay', { full, lockedScope: '/B' }]]);
    });

    it('a tab with no overlay closes nothing', async () => {
        const { invoke } = await comeBack({ remotePath: '/plain' });
        expect(invoke.mock.calls.filter(([command]) => command.includes('crypt'))).toEqual([['provider_clear_crypt_overlay', { full: true, lockedScope: undefined }]]);
    });
});

describe('a navigation that puts back the overlay of its tab', () => {
    it('shows it locked, and does not hang, when its folder could not be closed again', async () => {
        const shown = { setOverlayDecrypting: vi.fn(), setPendingOverlayUnlock: vi.fn(), showTabOverlayLocked: vi.fn() };
        const reopen = await execute<(...args: unknown[]) => Promise<unknown>>(part('  const reopenTabOverlay = async (', '  // P3.3 (phase 1)'), {
            isOverlayOfProfile, getEnabledProfileOverlay: async () => ({ kind: 'aerocrypt', anchor: '/B' }), overlayReloadedVaultRef: { current: 'v' },
            maybeAutoUnlockProfileOverlay: async () => { throw new Error('busy'); }, ...shown,
        }, 'return reopenTabOverlay;');
        const session = { id: 'tab', savedServerId: 'p' };
        // Null: the navigation into the folder is refused.
        expect(await reopen(session, 'aerocrypt', '/B', () => true, 7, vi.fn())).toBeNull();
        expect(shown.setOverlayDecrypting).toHaveBeenCalledExactlyOnceWith(false);
        expect(shown.showTabOverlayLocked).toHaveBeenCalledExactlyOnceWith(session, 'aerocrypt', '/B', true);
    });
});

describe('a new connection of a profile that has another tab', () => {
    it('leaves the overlay of the tab put aside as it was', async () => {
        const aside: Tab = { id: 'aside', savedServerId: 'p', status: 'cached', remotePath: '/B', ...onOverlay('aerocrypt', '/B') };
        let tabs: Tab[] = [aside, { id: 'new', savedServerId: 'p', status: 'connected', remotePath: '/A' }];
        const marks = await execute<{ mark: (m: object, k: Kind, s: string) => void; bind: (m: object, v: string, k: Kind, s: string) => void }>(MARKS, {
            normCryptScope, setSessions: (update: (prev: Tab[]) => Tab[]) => { tabs = update(tabs); },
        }, 'return { mark: markSessionOverlayKind, bind: bindSessionCryptOverlay };');
        marks.mark({ savedServerId: 'p' }, 'rclone-crypt', '/A');
        marks.bind({ savedServerId: 'p' }, 'v2', 'rclone-crypt', '/A');
        expect(tabs[0]).toEqual(aside);
        expect(tabs[1]).toMatchObject({ cryptOverlayKind: 'rclone-crypt', cryptOverlay: { vaultId: 'v2', remoteScope: '/A' } });
    });
});

describe('the unlock after a connect', () => {
    const PHASE_1 = part('  useEffect(() => {\n    if (!isConnected || !pendingOverlayUnlock', '  // Once the decrypted reload of the overlay effect below');

    /** What the window holds when the effect runs; `during` moves it while the key is derived. */
    interface Live { connection: number; phase: number; active: string | null }
    async function afterConnect(active: { id: string; savedServerId?: string }, during?: (live: Live, inFlight: { current: number | false }) => void, stillRunning: number | false = false) {
        const live: Live = { connection: 4, phase: 9, active: active.id };
        const shown = { setLockedOverlayProfile: vi.fn(), setPendingOverlayUnlock: vi.fn(), setAeroCryptVaultId: vi.fn(), setRcloneCryptVaultId: vi.fn(), setCryptOverlayOwner: vi.fn(), setOverlayDecrypting: vi.fn() };
        const setOverlayUnlockRetry = vi.fn();
        const applied: string[] = [];
        const inFlight: { current: number | false } = { current: stillRunning };
        const inPlace = { current: 4 };
        const maybeAutoUnlockProfileOverlay = vi.fn(async (profile: string, isCurrent?: () => boolean) => {
            during?.(live, inFlight);
            if (!isCurrent || isCurrent()) applied.push(profile);
            return null;
        });
        await execute(PHASE_1, {
            useEffect: (effect: () => void) => { effect(); }, isConnected: true, pendingOverlayUnlock: 'p', aeroCryptVaultId: null, rcloneCryptVaultId: null,
            overlayUnlockInFlightRef: inFlight, overlayUnlockInPlaceRef: inPlace, sessions: [active], activeSessionId: active.id, maybeAutoUnlockProfileOverlay,
            quotaConnectionRef: { get current() { return live.connection; } }, remoteConnectPhaseVersionRef: { get current() { return live.phase; } }, latestActiveSessionId: () => live.active,
            connectListingLogIdRef: { current: null }, overlaySuppressedRef: { current: false }, loadSavedServerProfiles: async () => [], overlayUnlockRetry: 0, setOverlayUnlockRetry, ...shown,
        }, '');
        await new Promise((resolve) => setTimeout(resolve, 0));
        return { applied, shown, inFlight, inPlace, setOverlayUnlockRetry };
    }

    it('opens the overlay of the tab that asked for it', async () => {
        const { applied, shown, inFlight } = await afterConnect({ id: 'new', savedServerId: 'p' });
        expect(applied).toEqual(['p']);
        expect(shown.setPendingOverlayUnlock).toHaveBeenCalledWith(null);
        expect(inFlight.current).toBe(false);
    });

    /** The attempt could not close the folder: `profiles` is what the profile list then says. */
    async function notClosed(profiles: () => Promise<unknown[]>, { inPlace = false, kind = 'aerocrypt' as Kind | null } = {}) {
        const dropUnguardedConnection = vi.fn(async (_owns: () => boolean, _why?: unknown) => {});
        const setLockedOverlayProfile = vi.fn();
        const quiet = ['setPendingOverlayUnlock', 'setAeroCryptVaultId', 'setRcloneCryptVaultId', 'setCryptOverlayOwner', 'setOverlayDecrypting', 'setOverlayUnlockRetry', 'markSessionOverlayKind'];
        await execute(PHASE_1, {
            useEffect: (effect: () => void) => { effect(); }, isConnected: true, pendingOverlayUnlock: 'p', aeroCryptVaultId: null, rcloneCryptVaultId: null,
            overlayUnlockInFlightRef: { current: false }, overlayUnlockInPlaceRef: { current: inPlace ? 4 : null }, sessions: [{ id: 'new', savedServerId: 'p', cryptOverlayKind: kind }], activeSessionId: 'new',
            maybeAutoUnlockProfileOverlay: async () => { throw new Error('The connection is busy'); }, quotaConnectionRef: { current: 4 }, latestActiveSessionId: () => 'new',
            connectListingLogIdRef: { current: null }, overlaySuppressedRef: { current: false }, loadSavedServerProfiles: profiles, overlayUnlockRetry: 0, overlayRefusalRef: { current: null }, refusalFor,
            knownCryptScope: () => '/B', placeOverlayScope: async () => '/B', profileOverlayScope: () => '/B',
            dropUnguardedConnection, setLockedOverlayProfile, ...Object.fromEntries(quiet.map((name) => [name, vi.fn()])),
        }, '');
        await new Promise((resolve) => setTimeout(resolve, 0));
        return { drops: dropUnguardedConnection.mock.calls.length, says: String(dropUnguardedConnection.mock.calls[0]?.[1]), banner: setLockedOverlayProfile.mock.calls.flat()[0] };
    }
    const bound = async () => [{ id: 'p', aeroCryptOverlay: { enabled: true, kind: 'aerocrypt' } }];

    it.each([
        ['the profile has an overlay', bound], ['the profile cannot be read, and the tab has an overlay', async () => { throw new Error('locked'); }],
    ])('drops the connection when the folder could not be closed and %s', async (_, profiles) => {
        const { drops, says, banner } = await notClosed(profiles);
        expect(drops).toBe(1);
        expect(says).toContain('The connection is busy');
        // Not the banner of an overlay that is only locked.
        expect(banner).toBeUndefined();
    });

    it('keeps a connection with no encrypted folder, or with one closed before the badge was pressed', async () => {
        expect((await notClosed(async () => [{ id: 'p' }], { kind: null })).drops).toBe(0);
        expect(await notClosed(bound, { inPlace: true })).toMatchObject({ drops: 0, banner: { savedServerId: 'p' } });
    });

    it('opens nothing on a tab of another server', async () => {
        const { applied } = await afterConnect({ id: 'other', savedServerId: 'q' });
        expect(applied).toEqual([]);
    });

    it.each([
        ['a switch took the connection', (live: Live) => { live.connection++; live.active = 'other'; }],
        ['AeroCloud, which has no tab, has the page', (live: Live) => { live.active = null; }],
    ])('opens nothing, and says nothing, once %s', async (_, during) => {
        const { applied, shown, setOverlayUnlockRetry } = await afterConnect({ id: 'new', savedServerId: 'p' }, during);
        expect(applied).toEqual([]);
        expect(setOverlayUnlockRetry).not.toHaveBeenCalled();
        for (const setter of Object.values(shown)) expect(setter).not.toHaveBeenCalled();
    });

    it('still opens it when another connect began and was refused before it took the connection', async () => {
        const { applied, shown } = await afterConnect({ id: 'new', savedServerId: 'p' }, (live) => { live.phase++; });
        expect(applied).toEqual(['p']);
        expect(shown.setPendingOverlayUnlock).toHaveBeenCalledWith(null);
    });

    it('tries again when a connect found the tab already open and kept it', async () => {
        const { applied, inPlace, setOverlayUnlockRetry } = await afterConnect({ id: 'new', savedServerId: 'p' }, (live) => { live.connection++; });
        // Asked from the badge, it still leaves the panel where it is.
        expect(inPlace.current).toBe(5);
        expect(applied).toEqual([]);
        expect(setOverlayUnlockRetry).toHaveBeenCalledOnce();
        expect(PHASE_1).toMatch(/rcloneCryptVaultId, overlayUnlockRetry\]\);/);
    });

    it('is not held back by the unlock of a connection left behind, nor doubled on its own', async () => {
        expect((await afterConnect({ id: 'new', savedServerId: 'p' }, undefined, 3)).applied).toEqual(['p']);
        expect((await afterConnect({ id: 'new', savedServerId: 'p' }, undefined, 4)).applied).toEqual([]);
    });

    it('leaves the mark of the unlock that took over', async () => {
        const { inFlight } = await afterConnect({ id: 'new', savedServerId: 'p' }, (live, running) => { live.connection++; running.current = live.connection; });
        expect(inFlight.current).toBe(5);
    });

    it('is not waited for any more, nor its banner shown, on the tab switched to', async () => {
        const shown = { setPendingOverlayUnlock: vi.fn(), setLockedOverlayProfile: vi.fn() };
        const from = app.indexOf("    remoteConnectPhaseRef.current = 'switch';");
        await execute(app.slice(from, app.indexOf('    const listWithSpinner =', from)), { remoteConnectPhaseRef: { current: false }, ...shown }, '');
        for (const setter of Object.values(shown)) expect(setter).toHaveBeenCalledExactlyOnceWith(null);
    });

    it('nor on the connection that takes the place of a tab put aside', async () => {
        const shown = { setPendingOverlayUnlock: vi.fn(), setLockedOverlayProfile: vi.fn() };
        const from = app.indexOf('    // A quota fetch or scan of the parked session must not land on');
        const names = ['dropQuotaRefresh', 'setStorageQuota', 'setActiveSessionId', 'setIsSyncNavigation', 'setSyncBasePaths', 'setAeroVaultOverlaySession', 'setIsConnected'];
        await execute(app.slice(from, app.indexOf('\n  });', from)), { quotaVersionRef: { current: 0 }, quotaConnectionRef: { current: 0 }, ...Object.fromEntries(names.map((name) => [name, vi.fn()])), ...shown }, '');
        for (const setter of Object.values(shown)) expect(setter).toHaveBeenCalledExactlyOnceWith(null);
    });
});

describe('the unlock from the badge once the key was cleared', () => {
    const PHASE_2 = part('  // P3.3 (phase 2)', '  // Every FOREGROUND remote listing must show the spinner');
    const TOGGLE = part('  const toggleActiveCryptOverlay = () => {', '  // While a transfer runs on this connection');
    const POSITION = part('  const positionWrappedProviderAtScope = async (', '  // Cheap, side-effect-free probe');

    /** A session on an encrypted `/Vault`, Remote Path `/`, its panel on `folder`. Answers the folder it is on once unlocked. */
    async function unlockedOn(folder: string, by: 'badge' | 'connect', { inView = true, connections = [4, 4] } = {}) {
        const [clicked, unlocked] = connections;
        const session = { id: 'tab', savedServerId: 'p', cryptOverlayKind: 'aerocrypt', cryptOverlayScope: '/Vault', serverInitialPath: '/', cryptOverlay: { remoteScope: '/Vault' } };
        const backend = { cwd: folder };
        const pending = vi.fn();
        const connection = { current: clicked };
        const invoke = vi.fn(async (command: string, args?: { path: string }) => {
            if (command === 'provider_rearm_cached_crypt_overlay') throw new Error('no key');
            if (command === 'provider_change_dir') backend.cwd = args!.path;
            if (command === 'provider_crypt_cwd_in_view') return inView && isWithinCryptScope('/Vault', backend.cwd);
            return 7;
        });
        const context = {
            invoke, sessions: [session], activeSessionId: 'tab', currentRemotePath: folder, quotaConnectionRef: connection, overlayUnlockInPlaceRef: { current: null as number | null },
            normCryptScope, normLandingPath, isWithinCryptScope, isOverlayOfProfile, isTargetChangedRefusal: () => false, getEnabledProfileOverlay: async () => ({ kind: 'aerocrypt', anchor: '/Vault' }),
            lockedOverlayProfile: null, overlayBadgeDecrypting: false, openAdHocCryptUnlock: vi.fn(), overlayReloadedVaultRef: { current: null as string | null },
            useEffect: (effect: () => void) => { effect(); }, loadRemoteFiles: async () => ({ files: [], current_path: backend.cwd }), settleOverlayReloadLog: vi.fn(),
            setPendingOverlayUnlock: pending, setLockedOverlayProfile: vi.fn(), setOverlayDecrypting: vi.fn(), aeroCryptVaultId: null as string | null, rcloneCryptVaultId: null,
            applyProviderCryptOverlay: async () => '/Vault', cryptOverlaySentinel: () => 'v', setAeroCryptVaultId: vi.fn(), setRcloneCryptVaultId: vi.fn(), bindSessionCryptOverlay: vi.fn(), notify: { error: vi.fn() }, t: (key: string) => key,
        };
        if (by === 'badge') {
            await execute(`${TOGGLE}\ntoggleActiveCryptOverlay();`, context, '');
            await vi.waitFor(() => expect(pending).toHaveBeenCalledWith('p'));
        }
        connection.current = unlocked;
        await execute(`${POSITION}\nawait activateProviderCryptOverlay({ savedServerId: 'p' }, { kind: 'aerocrypt' });\n${PHASE_2}`, { ...context, pendingOverlayUnlock: 'p', aeroCryptVaultId: 'v' }, '');
        await vi.waitFor(() => expect(pending).toHaveBeenLastCalledWith(null));
        return backend.cwd;
    }

    it.each(['/Vault', '/Vault/x1y2', '/Plain', '/'])('leaves the panel on %s', async (folder) => {
        expect(await unlockedOn(folder, 'badge')).toBe(folder);
    });

    it('goes to the encrypted folder from one it hides', async () => {
        expect(await unlockedOn('/Vault/in the clear', 'badge', { inView: false })).toBe('/Vault');
    });

    it('still opens a connect on the Remote Path', async () => {
        expect(await unlockedOn('/Vault', 'connect')).toBe('/');
    });

    it('opens the Remote Path on a connection made after the click', async () => {
        expect(await unlockedOn('/Vault', 'badge', { connections: [4, 5] })).toBe('/');
    });
});

describe('the Cancel of a remote navigation', () => {
    it.each([[7, 1], [0, 0]])('stops the decrypting state of a navigation it ends (latch %i)', async (latch, times) => {
        const setOverlayDecrypting = vi.fn();
        const cancel = await execute<() => Promise<void>>(part('  const cancelRemoteNavigation = () => {', '  // `localOnly` leaves Navigation Sync'), {
            remoteConnectPhaseRef: { current: false }, remoteConnectPhaseVersionRef: { current: 1 }, remoteNavCounter: { current: 7 }, remoteNavInFlightRef: { current: latch },
            connectAbortEpochRef: { current: 0 }, setRemoteListLoading: vi.fn(), setRemoteListReason: vi.fn(), setOverlayDecrypting, invoke: vi.fn(async () => undefined), logger: { debug: vi.fn() },
        }, 'return cancelRemoteNavigation;');
        await cancel();
        expect(setOverlayDecrypting).toHaveBeenCalledTimes(times);
        if (times) expect(setOverlayDecrypting).toHaveBeenCalledWith(false);
    });
});
