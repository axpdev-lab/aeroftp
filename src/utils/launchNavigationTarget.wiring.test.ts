// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { transformWithOxc } from 'vite';
import { describe, expect, it, vi } from 'vitest';
import app from '../App.tsx?raw';
import { launchConnectFolder, launchEntryStep, launchEntryToOpen, launchFolderToOpen, openSessionMatchesLaunch, sameLaunchFolder, savedProfileMatchesLaunch } from './launchUrlProfile';
import { hasUnresolvedUsernameTemplate, USERNAME_TEMPLATE_UNRESOLVED } from './usernameTemplate';

// The production launch paths of App.tsx, run with stand-ins for what they
// call: a launch opens its folder only on the tab it made active, never on
// the one the user is still on after a refused host key or a failed switch.

function slice(name: string, end = '\n  };\n'): string {
    const start = app.indexOf(`  const ${name} = async`);
    const stop = app.indexOf(end, start);
    if (start < 0 || stop < 0) throw new Error(`App.tsx has no ${name}`);
    return app.slice(start, stop + end.length);
}

async function load<T>(name: string, context: Record<string, unknown>, end?: string): Promise<T> {
    const { code } = await transformWithOxc(slice(name, end), `${name}.ts`);
    return new Function(...Object.keys(context), `${code}\nreturn ${name};`)(...Object.values(context));
}

const panels = {
    setShowConnectionScreen: vi.fn(), setShowRemotePanel: vi.fn(), setShowLocalPreview: vi.fn(),
    hasUnresolvedUsernameTemplate, USERNAME_TEMPLATE_UNRESOLVED, notify: { error: vi.fn() }, t: (key: string) => key,
};
const tabB = { id: 'B', savedServerId: 'profile-b', connectionParams: { protocol: 'sftp', server: 'b.example', port: 22, savedServerId: 'profile-b' } };

// #1534: a link path without a trailing slash opens the parent of its last
// segment. The segment is armed only for the launch's own landing, waits for
// a usable listing, then is entered (a folder) or selected (a file).
async function loadLatest<T>(name: string, context: Record<string, unknown>): Promise<T> {
    const start = app.indexOf(`  const ${name} = useLatestCallback(() => {`);
    const stop = app.indexOf('\n  });\n', start);
    if (start < 0 || stop < 0) throw new Error(`App.tsx has no ${name}`);
    const { code } = await transformWithOxc(app.slice(start, stop + 6), `${name}.ts`);
    return new Function('useLatestCallback', ...Object.keys(context), `${code}\nreturn ${name};`)(
        (fn: unknown) => fn, ...Object.values(context));
}

type Tab = { id: string; savedServerId?: string; connectionParams?: object };
// The arm a connect's report starts runs on its own: let it settle.
const flush = () => new Promise(resolve => setTimeout(resolve, 0));
const file = (name: string, is_dir: boolean, path = `/usr/local/nagios/${name}`) =>
    ({ name, path, is_dir, size: null, modified: null, permissions: null });
const nagios = [file('etc', true), file('nagios.cfg', false)];

// The tab and the scope a switch was asked for (its third argument is the launch a 2FA retry carries on).
const switchCalls = (fn: { mock: { calls: unknown[][] } }) => fn.mock.calls.map(c => c.slice(0, 2));
describe('a link path without a trailing slash, its last segment', () => {
    // The production armLaunchEntry over one shared wait slot, with the tab
    // the last commit shows given by `tab()`.
    // The tab's path bar shows its path unless the case says otherwise.
    async function armWith(phaseRef: { current: number }, tab: () => { session: Tab | null; path: string; displayPath?: string }, afterCommit = async () => {}) {
        const waitRef: { current: null | Record<string, unknown> } = { current: null };
        const arm = await load<(entry: string, protocol: string | undefined, phase: number, target: { sessionId?: string; isTarget?: (s: Tab) => boolean; landed?: string }, stillReady?: () => boolean) => Promise<void>>('armLaunchEntry', {
            afterCommit, remoteConnectPhaseVersionRef: phaseRef, latestLaunchTab: () => ({ displayPath: tab().path, ...tab() }),
            launchEntryWaitRef: waitRef, setLaunchEntryArmed: vi.fn(), sameLaunchFolder,
        });
        return { arm, waitRef };
    }
    // The production applyLaunchEntryWait over one render's state.
    async function applyWith(waitRef: { current: unknown }, state: Record<string, unknown>, launchEntryNavRef: { current: Promise<unknown> | null } = { current: null }, launchEntryNavOsLinkRef = { current: false }) {
        const changeRemoteDirectory = vi.fn(async (): Promise<string | null> => null);
        const setRemoteSearchQuery = vi.fn();
        const setSelectedRemoteFiles = vi.fn();
        const apply = await loadLatest<() => void>('applyLaunchEntryWait', {
            launchEntryWaitRef: waitRef, launchEntryStep, remoteConnectPhaseVersionRef: { current: 3 },
            activeSessionId: 'S1', isConnected: true, remoteListLoading: false, overlayDecrypting: false,
            pendingOverlayUnlock: null, currentRemotePath: '/usr/local/nagios', remoteFiles: nagios,
            usesProviderApi: (p?: string) => p === 'webdav', changeRemoteDirectory, setRemoteSearchQuery, setSelectedRemoteFiles,
            launchEntryNavRef, launchEntryNavOsLinkRef, ...state,
        });
        apply();
        return { changeRemoteDirectory, setRemoteSearchQuery, setSelectedRemoteFiles, launchEntryNavOsLinkRef };
    }
    const armed = (extra: Record<string, unknown> = {}) =>
        ({ current: { entry: 'etc', protocol: 'sftp', phase: 3, sessionId: 'S1', landing: '/usr/local/nagios', ...extra } });

    it('enters a folder as a double click does', async () => {
        const waitRef = armed();
        const { changeRemoteDirectory, setSelectedRemoteFiles } = await applyWith(waitRef, {});
        expect(changeRemoteDirectory).toHaveBeenCalledWith('etc', 'sftp');
        expect(setSelectedRemoteFiles).not.toHaveBeenCalled();
        expect(waitRef.current).toBeNull();
    });

    // CLI review of the whole PR: the navigation an OS link's entry starts is
    // marked as an OS link's, so a lock can drop it; a trusted launch's is not.
    it("marks the navigation an OS link's entry starts", async () => {
        for (const osLink of [true, false]) {
            const waitRef = armed(osLink ? { stillReady: () => true } : {});
            const navRef = { current: null as Promise<unknown> | null };
            const { changeRemoteDirectory, launchEntryNavOsLinkRef } = await applyWith(waitRef, {}, navRef);
            expect(changeRemoteDirectory).toHaveBeenCalledWith('etc', 'sftp');
            expect(navRef.current).not.toBeNull();
            expect(launchEntryNavOsLinkRef.current).toBe(osLink);
        }
    });

    // Review r4971288068: a query left in the search box would hide the row.
    it('selects a file and clears the filter that would hide its row', async () => {
        const waitRef = armed({ entry: 'nagios.cfg' });
        const { setRemoteSearchQuery, setSelectedRemoteFiles, changeRemoteDirectory } = await applyWith(waitRef, {});
        expect(setRemoteSearchQuery).toHaveBeenCalledWith('');
        expect(setSelectedRemoteFiles).toHaveBeenCalledWith(new Set(['nagios.cfg']));
        expect(changeRemoteDirectory).not.toHaveBeenCalled();
    });

    // Review r4971288057: an overlay connect lists nothing until its unlock
    // and decrypted reload; the entry waits through them and reaches /Reports.
    it('waits through an overlay unlock and its decrypted reload, then enters', async () => {
        const waitRef = armed({ entry: 'Reports', landing: '/vault' });
        for (const pending of [
            { pendingOverlayUnlock: 'profile-1', remoteFiles: [] },
            { overlayDecrypting: true, remoteFiles: [] },
            { remoteListLoading: true, remoteFiles: [] },
        ]) {
            const { changeRemoteDirectory } = await applyWith(waitRef, { currentRemotePath: '/vault', ...pending });
            expect(changeRemoteDirectory).not.toHaveBeenCalled();
            expect(waitRef.current).not.toBeNull();
        }
        const { changeRemoteDirectory } = await applyWith(waitRef, { currentRemotePath: '/vault', remoteFiles: [file('Reports', true, '/vault/Reports')] });
        expect(changeRemoteDirectory).toHaveBeenCalledWith('Reports', 'sftp');
        expect(waitRef.current).toBeNull();
    });

    // Review r4971288062: a Nextcloud WebDAV tab lists `/` under its files
    // root. The landing is the path the tab reported, and a provider enters
    // by the listed path.
    it('arms with the path the tab landed on and enters a prefixed WebDAV root by the listed path', async () => {
        const phaseRef = { current: 3 };
        const { arm, waitRef } = await armWith(phaseRef, () => ({ session: { id: 'S1' }, path: '/remote.php/dav/files/u/' }));
        await arm('Reports', 'webdav', 3, { sessionId: 'S1' });
        expect(waitRef.current).toMatchObject({ entry: 'Reports', sessionId: 'S1', landing: '/remote.php/dav/files/u/' });
        const { changeRemoteDirectory } = await applyWith(waitRef, {
            currentRemotePath: '/remote.php/dav/files/u/', remoteFiles: [file('Reports', true, '/remote.php/dav/files/u/Reports')],
        });
        expect(changeRemoteDirectory).toHaveBeenCalledWith('/remote.php/dav/files/u/Reports', 'webdav');
    });

    it('drops the wait once the tab, the phase or the folder changed', async () => {
        for (const state of [{ activeSessionId: 'S2' }, { remoteConnectPhaseVersionRef: { current: 4 } }, { currentRemotePath: '/home/alice' }, { isConnected: false }]) {
            const waitRef = armed();
            const { changeRemoteDirectory, setSelectedRemoteFiles } = await applyWith(waitRef, state);
            expect(changeRemoteDirectory).not.toHaveBeenCalled();
            expect(setSelectedRemoteFiles).not.toHaveBeenCalled();
            expect(waitRef.current).toBeNull();
        }
    });

    // Review r4972415430: leaving the landing folder while its listing is
    // busy drops the entry, so a return before the listing settles does not
    // revive it.
    it('drops the wait when the folder changes during a busy listing, and a return does not revive it', async () => {
        const waitRef = armed();
        await applyWith(waitRef, { remoteListLoading: true, currentRemotePath: '/home/alice' });
        expect(waitRef.current).toBeNull();
        const { changeRemoteDirectory, setSelectedRemoteFiles } = await applyWith(waitRef, {});
        expect(changeRemoteDirectory).not.toHaveBeenCalled();
        expect(setSelectedRemoteFiles).not.toHaveBeenCalled();
    });

    // Review r4972415387: the entry arms only on the folder the parent
    // navigation returned (as the path bar shows it), not on whatever folder
    // the tab shows once the barrier settles.
    it('arms only on the folder the navigation landed in', async () => {
        const phaseRef = { current: 3 };
        let shown = { path: '/other', displayPath: '/other' };
        const { arm, waitRef } = await armWith(phaseRef, () => ({ session: { id: 'S1' }, ...shown }));
        await arm('etc', 'sftp', 3, { sessionId: 'S1', landed: '/usr/local/nagios' });
        expect(waitRef.current).toBeNull();
        // Control: on the landed folder (trailing slash aside) it arms, and an
        // encrypted overlay compares its plaintext path with the landed one.
        shown = { path: '/c/9x2', displayPath: '/usr/local/nagios/' };
        await arm('etc', 'sftp', 3, { sessionId: 'S1', landed: '/usr/local/nagios' });
        expect(waitRef.current).toMatchObject({ entry: 'etc', sessionId: 'S1', landing: '/c/9x2' });
    });

    // Review r4972415400: two launches queued on one tab. The first one's
    // entry is still opening when the second navigates: the second waits for
    // it, then opens its own folder instead of being refused as a navigation
    // already in flight.
    it('a queued launch opens its own folder after an earlier entry finished opening', async () => {
        const navRef: { current: Promise<unknown> | null } = { current: null };
        let finishEntry!: (path: string) => void;
        const order: string[] = [];
        const apply = await loadLatest<() => void>('applyLaunchEntryWait', {
            launchEntryWaitRef: armed(), launchEntryStep, remoteConnectPhaseVersionRef: { current: 3 },
            activeSessionId: 'S1', isConnected: true, remoteListLoading: false, overlayDecrypting: false,
            pendingOverlayUnlock: null, currentRemotePath: '/usr/local/nagios', remoteFiles: nagios,
            usesProviderApi: () => false, setRemoteSearchQuery: vi.fn(), setSelectedRemoteFiles: vi.fn(),
            changeRemoteDirectory: (path: string) => { order.push(`entry ${path}`); return new Promise<string>(resolve => { finishEntry = resolve; }); },
            launchEntryNavRef: navRef, launchEntryNavOsLinkRef: { current: false },
        });
        apply();
        expect(navRef.current).not.toBeNull();
        const navigateAfterLaunch = await load<(path: string, protocol?: string, sessionId?: string) => Promise<unknown>>('navigateAfterLaunch', {
            launchEntryNavRef: navRef, afterCommit: async () => {}, remoteConnectPhaseVersionRef: { current: 3 },
            latestActiveSessionId: () => 'S1', logger: { debug: () => undefined },
            latestChangeRemoteDirectory: async (path: string) => { order.push(`launch ${path}`); return path; },
        });
        const second = navigateAfterLaunch('/srv/www', 'sftp', 'S1');
        await Promise.resolve();
        await Promise.resolve();
        expect(order).toEqual(['entry etc']);
        finishEntry('/usr/local/nagios/etc');
        await expect(second).resolves.toBe('/srv/www');
        expect(order).toEqual(['entry etc', 'launch /srv/www']);
        expect(navRef.current).toBeNull();
    });

    // Review r4972971324: the queued launch reads its phase before waiting
    // for the earlier entry. A switch away and back meanwhile leaves the same
    // tab active, under a newer phase: the parent is not opened.
    it('a queued launch opens nothing after a switch away and back while the earlier entry was opening', async () => {
        const navRef: { current: Promise<unknown> | null } = { current: null };
        let finishEntry!: (path: string) => void;
        navRef.current = new Promise<string>(resolve => { finishEntry = resolve; });
        const phaseRef = { current: 3 };
        const opened: string[] = [];
        const navigateAfterLaunch = await load<(path: string, protocol?: string, sessionId?: string) => Promise<unknown>>('navigateAfterLaunch', {
            launchEntryNavRef: navRef, afterCommit: async () => {}, remoteConnectPhaseVersionRef: phaseRef,
            latestActiveSessionId: () => 'S1', logger: { debug: () => undefined },
            latestChangeRemoteDirectory: async (path: string) => { opened.push(path); return path; },
        });
        const second = navigateAfterLaunch('/srv/www', 'sftp', 'S1');
        phaseRef.current += 2; // away to S2, back to S1
        finishEntry('/usr/local/nagios/etc');
        await expect(second).resolves.toBeNull();
        expect(opened).toEqual([]);
    });

    // Review r4971288052: two tabs on the same parent with the same entry. A
    // switch to the second tab while the first one's navigation is pending
    // takes a newer phase: the first launch arms nothing on the second tab.
    it('arms nothing when a switch took a newer phase during the navigation', async () => {
        const phaseRef = { current: 7 };
        let active: Tab = { id: 'S1' };
        const { arm, waitRef } = await armWith(phaseRef, () => ({ session: active, path: '/usr/local/nagios' }));
        const navigateAfterLaunch = vi.fn(async () => {
            phaseRef.current++;
            active = { id: 'S2' };
            return '/usr/local/nagios';
        });
        const tab1 = { id: 'S1', connectionParams: { protocol: 'sftp', server: 'h.example', port: 22 } };
        const open = await load<(req: object) => Promise<void>>('openRemoteUrlSession', {
            ...panels, sessions: [tab1, { ...tab1, id: 'S2' }], manifestDefaultPort: () => 22, openSessionMatchesLaunch: () => true,
            remoteConnectPhaseVersionRef: phaseRef, loadSavedServerProfiles: async () => [],
            switchSession: async () => true, launchFolderToOpen, launchEntryToOpen, navigateAfterLaunch, armLaunchEntry: arm,
        });
        await open({ kind: 'remoteUrl', protocol: 'sftp', server: 'h.example', initialPath: '/usr/local/nagios', name: 'etc', isDir: false });
        expect(navigateAfterLaunch).toHaveBeenCalled();
        expect(waitRef.current).toBeNull();

        // Away and back to the same tab: the tab matches, the phase does not.
        phaseRef.current = 7;
        active = { id: 'S1' };
        navigateAfterLaunch.mockImplementationOnce(async () => { phaseRef.current += 2; return '/usr/local/nagios'; });
        await open({ kind: 'remoteUrl', protocol: 'sftp', server: 'h.example', initialPath: '/usr/local/nagios', name: 'etc', isDir: false });
        expect(active.id).toBe('S1');
        expect(waitRef.current).toBeNull();

        // Control: the same launch with no switch meanwhile arms the entry.
        phaseRef.current = 7;
        navigateAfterLaunch.mockImplementationOnce(async () => '/usr/local/nagios');
        await open({ kind: 'remoteUrl', protocol: 'sftp', server: 'h.example', initialPath: '/usr/local/nagios', name: 'etc', isDir: false });
        expect(waitRef.current).toMatchObject({ entry: 'etc', sessionId: 'S1', phase: 7 });
    });

    // Reviews r4971288070 and r4972415425: the connect reports the tab it
    // opened (`onLanded`). The tab active before it lists the same parent and
    // entry, on another host (B1) or on the link's own destination (A0, an
    // open tab a relative start folder does not reuse). A connect that
    // returns without connecting (a refused host key) or after a newer
    // connect took over arms nothing on it; a connect that opens host A's tab
    // arms the entry there, and so does one that reuses the tab already
    // active (A0, found by the connect after the launch read its tabs).
    const hostA = { protocol: 'sftp', server: 'host-a.example', port: 22, username: 'alice' };
    const tabB1: Tab = { id: 'B1', connectionParams: { ...hostA, server: 'host-b.example' } };
    const tabA0: Tab = { id: 'A0', connectionParams: hostA };
    type Outcome = (phaseRef: { current: number }, open: (t: Tab) => void, landed: () => void) => void;
    const refused: Outcome = () => {};
    const superseded: Outcome = phaseRef => { phaseRef.current++; };
    const connected: Outcome = (_phaseRef, open, landed) => { open({ id: 'A1', connectionParams: hostA }); landed(); };
    const reusedActive: Outcome = (_phaseRef, _open, landed) => { landed(); };
    it.each([
        ['a refused host key', tabB1, '/parent', refused, null],
        ['a superseded connect', tabB1, '/parent', superseded, null],
        ['a successful connect', tabB1, '/parent', connected, 'A1'],
        ['a refused host key on the same destination', tabA0, 'parent', refused, null],
        ['a superseded connect on the same destination', tabA0, 'parent', superseded, null],
        ['a successful connect beside the same destination', tabA0, 'parent', connected, 'A1'],
        ['a connect that reuses the tab already active', tabA0, 'parent', reusedActive, 'A0'],
    ] as const)('a fresh connect: %s', async (_label, before, initialPath, outcome, armsOn) => {
        const phaseRef = { current: 7 };
        let active: Tab = before;
        const { arm, waitRef } = await armWith(phaseRef, () => ({ session: active, path: '/parent' }));
        const connectToFtp = vi.fn((_params: unknown, opts: { onLanded?: (folder: string, phase: number) => void }): Promise<void> => {
            const connectPhase = ++phaseRef.current; // asConnectPhase takes the connect's phase synchronously.
            return Promise.resolve().then(() => outcome(phaseRef, (t: Tab) => { active = t; }, () => opts.onLanded?.('/parent', connectPhase)));
        });
        const open = await load<(req: object) => Promise<void>>('openRemoteUrlSession', {
            ...panels, sessions: [], manifestDefaultPort: () => 22, openSessionMatchesLaunch,
            remoteConnectPhaseVersionRef: phaseRef, loadSavedServerProfiles: async () => [], launchStartFolder: (p?: string) => p || '/',
            launchFolderToOpen, launchEntryToOpen, navigateAfterLaunch: vi.fn(), connectToFtp, armLaunchEntry: arm,
            launchConnectPhaseRef: { current: null },
        });
        await open({ kind: 'remoteUrl', protocol: 'sftp', server: 'host-a.example', port: 22, username: 'alice', password: 'pw', initialPath, name: 'child', isDir: false });
        await flush();
        expect(connectToFtp).toHaveBeenCalled();
        if (armsOn) expect(waitRef.current).toMatchObject({ entry: 'child', sessionId: armsOn, landing: '/parent' });
        else expect(waitRef.current).toBeNull();
    });

    // Round 3 review (additional comment on the fresh connect): the connect
    // reports the folder it landed in. A user who navigates away in that tab
    // before the arm runs gets no entry in the folder they went to; with no
    // navigation the entry is armed on the landing.
    it('a fresh connect arms only on the folder it reported, not on one the user went to after', async () => {
        for (const navigatesAway of [true, false]) {
            const phaseRef = { current: 7 };
            let shown = { path: '/parent', displayPath: '/parent' };
            const active: Tab = { id: 'A1', connectionParams: { protocol: 'sftp', server: 'host-a.example', port: 22 } };
            const { arm, waitRef } = await armWith(phaseRef, () => ({ session: active, ...shown }));
            const connectToFtp = vi.fn(async (_params: unknown, opts: { onLanded?: (folder: string, phase: number) => void }) => {
                const connectPhase = ++phaseRef.current;
                opts.onLanded?.('/parent', connectPhase);
                // The user opens `/` in the new tab: a navigation takes no phase.
                if (navigatesAway) shown = { path: '/', displayPath: '/' };
            });
            const open = await load<(req: object) => Promise<void>>('openRemoteUrlSession', {
                ...panels, sessions: [], manifestDefaultPort: () => 22, openSessionMatchesLaunch,
                remoteConnectPhaseVersionRef: phaseRef, loadSavedServerProfiles: async () => [], launchStartFolder: (p?: string) => p || '/',
                launchFolderToOpen, launchEntryToOpen, navigateAfterLaunch: vi.fn(), connectToFtp, armLaunchEntry: arm,
                launchConnectPhaseRef: { current: null },
            });
            await open({ kind: 'remoteUrl', protocol: 'sftp', server: 'host-a.example', port: 22, username: 'alice', password: 'pw', initialPath: '/parent', name: 'child', isDir: false });
            await flush();
            if (navigatesAway) expect(waitRef.current).toBeNull();
            else expect(waitRef.current).toMatchObject({ entry: 'child', sessionId: 'A1', landing: '/parent', phase: 8 });
        }
    });

    // The same review, completed (Onda L1 F): a saved profile's fresh connect,
    // the wait its arm really produced, and the production
    // applyLaunchEntryWait over it. `child` exists both in the landing and
    // in the folder the user moves to: the control enters it once, the move
    // enters nothing. The fresh arm receives only `landed` and checks the
    // phase, the tab and the folder before it stores the tab's id.
    it('a saved profile fresh connect enters the entry once on its landing and never after a move', async () => {
        for (const navigatesAway of [false, true]) {
            const phaseRef = { current: 7 };
            let shown = { path: '/parent', displayPath: '/parent' };
            const active: Tab = { id: 'A1', connectionParams: { protocol: 'sftp', server: 'host-a.example', port: 22, username: 'alice', savedServerId: 'p1' } };
            const { arm, waitRef } = await armWith(phaseRef, () => ({ session: active, ...shown }));
            const connectToFtp = vi.fn(async (_params: unknown, opts: { onLanded?: (folder: string, phase: number) => void }) => {
                const connectPhase = ++phaseRef.current;
                opts.onLanded?.('/parent', connectPhase);
                if (navigatesAway) shown = { path: '/', displayPath: '/' };
            });
            const profile = { id: 'p1', name: 'A', protocol: 'sftp', host: 'host-a.example', port: 22, username: 'alice', options: {} };
            const open = await load<(req: object) => Promise<void>>('openRemoteUrlSession', {
                ...panels, sessions: [], manifestDefaultPort: () => 22, openSessionMatchesLaunch, savedProfileMatchesLaunch,
                savedPasswordStaysInRust: () => true, loadSavedServerProfiles: async () => [profile],
                remoteConnectPhaseVersionRef: phaseRef, launchStartFolder: (p?: string) => p || '/',
                launchFolderToOpen, launchEntryToOpen, navigateAfterLaunch: vi.fn(), connectToFtp, armLaunchEntry: arm,
                launchConnectPhaseRef: { current: null },
            });
            await open({ kind: 'remoteUrl', protocol: 'sftp', server: 'host-a.example', port: 22, username: 'alice', initialPath: '/parent', name: 'child', isDir: false });
            await flush();
            expect(connectToFtp).toHaveBeenCalledOnce();
            expect((connectToFtp.mock.calls[0][0] as { savedServerId?: string }).savedServerId).toBe('p1');
            const listing = [file('child', true), file('other', false)];
            const { changeRemoteDirectory } = await applyWith(waitRef, {
                remoteConnectPhaseVersionRef: phaseRef, activeSessionId: 'A1', currentRemotePath: shown.path, remoteFiles: listing,
            });
            if (navigatesAway) {
                expect(waitRef.current).toBeNull();
                expect(changeRemoteDirectory).not.toHaveBeenCalled();
            } else {
                expect(changeRemoteDirectory.mock.calls).toEqual([['child', 'sftp']]);
                expect(waitRef.current).toBeNull();
            }
        }
    });

    // Review 6404800188 (architecture): a link folder holding `{username}`
    // opens filled, in an open tab and on a fresh connect alike, as the
    // confirmation shows it.
    it('opens a {username} link folder filled, in an open tab and on a fresh connect', async () => {
        const tab1 = { id: 'S1', connectionParams: { protocol: 'sftp', server: 'h.example', port: 22, username: 'alice' } };
        const navigateAfterLaunch = vi.fn(async (path: string) => path);
        const connectToFtp = vi.fn(async () => undefined);
        const context = (sessions: object[]) => ({
            ...panels, sessions, manifestDefaultPort: () => 22, openSessionMatchesLaunch,
            remoteConnectPhaseVersionRef: { current: 7 }, loadSavedServerProfiles: async () => [], launchStartFolder: (p?: string) => p || '/',
            switchSession: async () => true, launchFolderToOpen, launchEntryToOpen, navigateAfterLaunch, connectToFtp,
            armLaunchEntry: vi.fn(), launchConnectPhaseRef: { current: null },
        });
        const link = { kind: 'remoteUrl', protocol: 'sftp', server: 'h.example', port: 22, username: 'alice', password: 'pw', initialPath: '/home/{username}', name: 'etc', isDir: false };
        await (await load<(req: object) => Promise<void>>('openRemoteUrlSession', context([tab1])))(link);
        expect(navigateAfterLaunch).toHaveBeenCalledWith('/home/alice', 'sftp', 'S1');
        await (await load<(req: object) => Promise<void>>('openRemoteUrlSession', context([])))(link);
        expect(connectToFtp).toHaveBeenCalledWith(expect.anything(), expect.objectContaining({ initialRemotePath: '/home/alice', reusedTabFolder: '/home/alice' }));
        // Review r4973851207: a folder still holding `{username}` once filled,
        // whether the user name writes it back (`/{{username}name}` with `user`
        // reads `/{username}`) or cannot fill it, opens nothing on either path:
        // the backend would fill it again, so no tab could show the folder the
        // link showed. Every connect refuses it the same way.
        for (const refused of [{ username: 'user', initialPath: '/{{username}name}' }, { username: '', initialPath: '/home/{username}' }]) {
            const nested = { ...link, ...refused };
            const tab = { ...tab1, connectionParams: { ...tab1.connectionParams, username: refused.username } };
            for (const sessions of [[tab], []]) {
                navigateAfterLaunch.mockClear();
                connectToFtp.mockClear();
                const notify = { error: vi.fn() };
                await (await load<(req: object) => Promise<void>>('openRemoteUrlSession', { ...context(sessions), notify }))(nested);
                expect(navigateAfterLaunch).not.toHaveBeenCalled();
                expect(connectToFtp).not.toHaveBeenCalled();
                expect(notify.error).toHaveBeenCalledWith('connection.connectionFailed', USERNAME_TEMPLATE_UNRESOLVED);
            }
        }
        expect(() => launchConnectFolder('/{username}')).toThrow(USERNAME_TEMPLATE_UNRESOLVED);
    });

    // Review r4973851207, the sign-in path (Onda L1 probe B): its folder is
    // filled with the profile's user name, and one still holding `{username}`
    // is refused before any tab is activated or any connect starts.
    it('a sign-in profile fills its folder once and refuses one it cannot fill before connecting', async () => {
        const navigateAfterLaunch = vi.fn(async (path: string) => path);
        const run = async (username: string, path: string, open: boolean) => {
            navigateAfterLaunch.mockClear();
            const notify = { error: vi.fn() };
            const activateSavedSession = vi.fn(async () => true);
            const connector = vi.fn(async () => 'connected');
            const openSavedProfile = await load<(profile: object, path?: string, entry?: string | null) => Promise<void>>('openSavedProfile', {
                ...panels, notify, sessions: open ? [tabB] : [], activateSavedSession, remoteConnectPhaseVersionRef: { current: 5 },
                profileConnector: { current: connector }, launchFolderToOpen, navigateAfterLaunch, armLaunchEntry: vi.fn(), ConnectScope: class {},
            });
            await openSavedProfile({ id: 'profile-b', protocol: 'dropbox', username }, path, null);
            return { refused: notify.error.mock.calls, started: activateSavedSession.mock.calls.length + connector.mock.calls.length, navigated: navigateAfterLaunch.mock.calls };
        };
        for (const open of [true, false]) {
            const filled = await run('alice', '/home/{username}', open);
            expect(filled.refused).toEqual([]);
            expect(filled.started).toBe(1);
            expect(filled.navigated).toEqual([['/home/alice', 'dropbox', open ? 'B' : undefined]]);
            for (const [username, path] of [['user', '/{{username}name}'], ['', '/home/{username}']]) {
                const refused = await run(username, path, open);
                expect(refused.refused).toEqual([['connection.connectionFailed', USERNAME_TEMPLATE_UNRESOLVED]]);
                expect(refused.started).toBe(0);
                expect(refused.navigated).toEqual([]);
            }
        }
    });

    it('a sign-in profile arms the entry on its own tab after its folder', async () => {
        const navigateAfterLaunch = vi.fn(async () => '/Work');
        const armLaunchEntry = vi.fn();
        const openSavedProfile = await load<(profile: object, path?: string, entry?: string | null) => Promise<void>>('openSavedProfile', {
            ...panels, sessions: [tabB], activateSavedSession: async () => true, remoteConnectPhaseVersionRef: { current: 5 },
            profileConnector: { current: null }, launchFolderToOpen, navigateAfterLaunch, armLaunchEntry,
        });
        await openSavedProfile({ id: 'profile-b', protocol: 'dropbox' }, '/Work', 'Reports');
        expect(navigateAfterLaunch.mock.calls).toEqual([['/Work', 'dropbox', 'B']]);
        expect(armLaunchEntry).toHaveBeenCalledWith('Reports', 'dropbox', 5, expect.objectContaining({ sessionId: 'B' }));
        const isTarget = armLaunchEntry.mock.calls[0][3].isTarget;
        expect(isTarget({ id: 'B', savedServerId: 'profile-b' })).toBe(true);
        expect(isTarget({ id: 'X', savedServerId: 'profile-x' })).toBe(false);
    });
});

describe('a launch navigates only on the tab it made active', () => {
    it.each([[false, []], [true, [['/b/', 'sftp', 'B']]]] as const)(
        'a reused connection tab: switch %s', async (switched, navigations) => {
            const navigateAfterLaunch = vi.fn();
            const open = await load<(req: object) => Promise<void>>('openRemoteUrlSession', {
                ...panels, sessions: [tabB], manifestDefaultPort: () => 22, openSessionMatchesLaunch: () => true,
                remoteConnectPhaseVersionRef: { current: 7 }, loadSavedServerProfiles: async () => [],
                switchSession: async () => switched, launchFolderToOpen, launchEntryToOpen, navigateAfterLaunch,
            });
            await open({ kind: 'remoteUrl', protocol: 'sftp', server: 'b.example', initialPath: '/b/' });
            expect(navigateAfterLaunch.mock.calls).toEqual(navigations);
        });

    it('reuses the saved effective branch without reading a credential for the open tab', async () => {
        const tab = {
            id: 'G', savedServerId: 'profile-git',
            connectionParams: { protocol: 'github', server: 'owner/repo', port: 443, username: 'alice', options: { githubBranch: 'main' } },
        };
        const profile = {
            id: 'profile-git', name: 'Repository', protocol: 'github', host: 'owner/repo', port: 443,
            username: 'alice', options: { githubBranch: 'main' },
        };
        const getCredentialWithRetry = vi.fn();
        const navigateAfterLaunch = vi.fn();
        const switchSession = vi.fn(async () => true);
        const remoteConnectPhaseVersionRef = { current: 7 };
        const open = await load<(req: object) => Promise<void>>('openRemoteUrlSession', {
            ...panels, sessions: [tab], manifestDefaultPort: () => 443, remoteConnectPhaseVersionRef,
            openSessionMatchesLaunch, savedProfileMatchesLaunch, loadSavedServerProfiles: async () => [profile],
            savedPasswordStaysInRust: () => false, getCredentialWithRetry,
            switchSession, launchFolderToOpen, launchEntryToOpen, navigateAfterLaunch,
        });

        await open({ kind: 'remoteUrl', protocol: 'github', server: 'owner/repo', username: 'alice', options: { githubBranch: '' } });

        expect(getCredentialWithRetry).not.toHaveBeenCalled();
        expect(switchCalls(switchSession)).toContainEqual(['G', undefined]);
        expect(navigateAfterLaunch).not.toHaveBeenCalled();
    });

    it('stops a superseded launch when a branch switch begins during the profile read', async () => {
        const tab = {
            id: 'G', savedServerId: 'profile-git',
            connectionParams: { protocol: 'github', server: 'owner/repo', port: 443, username: 'alice', options: { githubBranch: 'main' } },
        };
        const profile = {
            id: 'profile-git', name: 'Repository', protocol: 'github', host: 'owner/repo', port: 443,
            username: 'alice', options: { githubBranch: 'main' },
        };
        let completeProfiles!: (profiles: typeof profile[]) => void;
        const pendingProfiles = new Promise<typeof profile[]>(resolve => { completeProfiles = resolve; });
        const remoteConnectPhaseVersionRef = { current: 7 };
        const getCredentialWithRetry = vi.fn();
        const switchSession = vi.fn(async () => true);
        const navigateAfterLaunch = vi.fn();
        const open = await load<(req: object) => Promise<void>>('openRemoteUrlSession', {
            ...panels, sessions: [tab], manifestDefaultPort: () => 443, remoteConnectPhaseVersionRef,
            openSessionMatchesLaunch, savedProfileMatchesLaunch, loadSavedServerProfiles: () => pendingProfiles,
            savedPasswordStaysInRust: () => false, getCredentialWithRetry,
            switchSession, launchFolderToOpen, launchEntryToOpen, navigateAfterLaunch,
        });

        const launch = open({ kind: 'remoteUrl', protocol: 'github', server: 'owner/repo', username: 'alice', initialPath: '/docs', options: { githubBranch: '' } });
        remoteConnectPhaseVersionRef.current++;
        completeProfiles([profile]);
        await launch;

        expect(switchSession).not.toHaveBeenCalled();
        expect(navigateAfterLaunch).not.toHaveBeenCalled();
        expect(getCredentialWithRetry).not.toHaveBeenCalled();
    });

    it.each([[false, []], [null, []], [true, [['/b/', 'sftp', 'B']]]] as const)(
        'a sign-in profile with an open tab: activation %s', async (activated, navigations) => {
            const navigateAfterLaunch = vi.fn();
            const openSavedProfile = await load<(profile: object, path?: string) => Promise<void>>('openSavedProfile', {
                ...panels, sessions: [tabB], activateSavedSession: async () => activated,
                profileConnector: { current: null }, launchFolderToOpen, navigateAfterLaunch, remoteConnectPhaseVersionRef: { current: 1 },
            });
            await openSavedProfile({ id: 'profile-b', protocol: 'sftp' }, '/b/');
            expect(navigateAfterLaunch.mock.calls).toEqual(navigations);
        });

    it('a sign-in profile with no tab connects and is followed by its phase alone', async () => {
        const navigateAfterLaunch = vi.fn();
        const openSavedProfile = await load<(profile: object, path?: string) => Promise<void>>('openSavedProfile', {
            ...panels, sessions: [], activateSavedSession: async () => null, ConnectScope: class {},
            profileConnector: { current: async () => 'connected' }, launchFolderToOpen, navigateAfterLaunch, remoteConnectPhaseVersionRef: { current: 1 },
        });
        await openSavedProfile({ id: 'profile-c', protocol: 'dropbox' }, '/c/');
        expect(navigateAfterLaunch.mock.calls).toEqual([['/c/', 'dropbox', undefined]]);
    });

    it('switchSession resolves false on a refused host key and true on the tab already active', async () => {
        const setActiveSessionId = vi.fn();
        const context = (active: string) => ({
            sessions: [tabB], activeSessionId: active, showRemotePanel: true, setShowRemotePanel: vi.fn(),
            setActiveSessionId, setIsConnected: vi.fn(), ConnectScope: class {},
            isSshProtocol: (protocol?: string) => protocol === 'sftp',
            normalizeProviderConnectionParams: (params: object) => params,
            acceptCleartextSignIn: async (params: unknown) => params, checkSftpHostKey: async () => false,
            remoteConnectPhaseVersionRef: { current: 1 },
        });
        const scope = { assert: () => undefined, step: <T>(run: () => Promise<T>) => run() };
        const refused = await load<(id: string, scope: object) => Promise<boolean>>('switchSession', context('A'));
        expect(await refused('B', scope)).toBe(false);
        expect(setActiveSessionId).not.toHaveBeenCalled();
        const already = await load<(id: string, scope: object) => Promise<boolean>>('switchSession', context('B'));
        expect(await already('B', scope)).toBe(true);
        expect(await already('missing', scope)).toBe(false);
    });

    it.each(['the host key', 'the plain-HTTP sign-in'])('switchSession ends when a newer connect began while %s was asked', async (asked) => {
        const phase = { current: 1 };
        const closeAeroSyncForTornDownSession = vi.fn();
        const setActiveSessionId = vi.fn();
        const newer = () => { phase.current += 1; };
        const switchSession = await load<(id: string, scope: object) => Promise<boolean>>('switchSession', {
            // Nothing active: a switch that is refused would say so.
            sessions: [tabB], activeSessionId: null, showRemotePanel: true, setShowRemotePanel: vi.fn(),
            setActiveSessionId, setIsConnected: vi.fn(), ConnectScope: class {},
            isSshProtocol: () => asked === 'the host key',
            normalizeProviderConnectionParams: (params: object) => params, closeAeroSyncForTornDownSession,
            checkSftpHostKey: async () => { newer(); return true; },
            acceptCleartextSignIn: async (params: unknown) => { if (asked !== 'the host key') newer(); return params; },
            remoteConnectPhaseVersionRef: phase,
        });
        expect(await switchSession('B', { assert: () => undefined, step: <T>(run: () => Promise<T>) => run() })).toBe(false);
        expect(closeAeroSyncForTornDownSession).not.toHaveBeenCalled();
        expect(setActiveSessionId).not.toHaveBeenCalled();
    });

    // App's navigateAfterLaunch with a commit the test settles by hand, and
    // what the user does while it is pending.
    async function pendingLaunch() {
        const order: string[] = [];
        let commit!: () => void;
        const state = { active: 'B', phase: { current: 7 } };
        const navigateAfterLaunch = await load<(path: string, protocol?: string, sessionId?: string) => Promise<unknown>>('navigateAfterLaunch', {
            afterCommit: () => new Promise<void>(resolve => { commit = () => { order.push('commit'); resolve(); }; }),
            latestChangeRemoteDirectory: (path: string, protocol?: string) => { order.push(`navigate ${path} ${protocol} on ${state.active}`); },
            latestActiveSessionId: () => state.active,
            remoteConnectPhaseVersionRef: state.phase,
            logger: { debug: () => order.push('skipped') },
            launchEntryNavRef: { current: null },
        });
        return { order, state, navigateAfterLaunch, commit: () => commit() };
    }

    it('navigates only once the state of the opened session has committed', async () => {
        const { order, navigateAfterLaunch, commit } = await pendingLaunch();
        const navigation = navigateAfterLaunch('/b/', 'sftp', 'B');
        await Promise.resolve();
        expect(order).toEqual([]);
        commit();
        await navigation;
        expect(order).toEqual(['commit', 'navigate /b/ sftp on B']);
    });

    it('opens nothing on a tab the user picked while the commit was pending', async () => {
        const { order, state, navigateAfterLaunch, commit } = await pendingLaunch();
        const navigation = navigateAfterLaunch('/b/', 'sftp', 'B');
        state.active = 'C';
        commit();
        expect(await navigation).toBeNull();
        expect(order).toEqual(['commit', 'skipped']);
    });

    it('opens nothing once a newer switch or connect began while the commit was pending', async () => {
        for (const sessionId of ['B', undefined]) {
            const { order, state, navigateAfterLaunch, commit } = await pendingLaunch();
            const navigation = navigateAfterLaunch('/b/', 'sftp', sessionId);
            state.phase.current += 1;
            commit();
            expect(await navigation).toBeNull();
            expect(order).toEqual(['commit', 'skipped']);
        }
    });

    it('a fresh connect with no known tab still navigates when nothing changed', async () => {
        const { order, navigateAfterLaunch, commit } = await pendingLaunch();
        const navigation = navigateAfterLaunch('/c/', 'dropbox');
        commit();
        await navigation;
        expect(order).toEqual(['commit', 'navigate /c/ dropbox on B']);
    });

    it("keeps My Servers' meaning: an open tab handled the request even when its switch was refused", async () => {
        const goToActiveSession = await load<(id: string) => Promise<boolean>>('goToActiveSession', {
            activateSavedSession: async (id: string) => (id === 'profile-b' ? false : null), ConnectScope: class {},
        }, ' !== null;\n');
        expect(await goToActiveSession('profile-b')).toBe(true);
        expect(await goToActiveSession('profile-c')).toBe(false);
    });
});
