// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { transformWithOxc } from 'vite';
import { describe, expect, it, vi } from 'vitest';
import APP from '../App.tsx?raw';
import { isFourSharedProvider, isOAuthProvider, isSshProtocol, usesProviderApi } from '../types';
import { isWithinCryptScope } from './cryptScope';
import { providerRootsAtInitialPath, scanCaptureAfterReconnect } from './legacyStartFolder';
import { isFolderGone, startFolderToEnter, tabConnectFolder, tabStartFolder } from './tabReopenFolder';

/**
 * DEFECT: a tab standing in a folder deleted meanwhile could not be opened
 * again. Its reconnect asked for that folder, was refused, and said only
 * "Reconnection failed"; opening the profile from My Servers went back to the
 * same tab and failed again. A tab inside an encrypted overlay asked the
 * server for a decrypted path, which the server never has, so it was refused
 * with its folder in place.
 *
 * PATH: App.tsx's own `switchSession`, run on a scripted server that holds a
 * set of folders and refuses the others with the text the backend sends.
 *
 * RED WITHOUT THE FIX: every case but the network and login ones.
 *
 * ENVIRONMENT: none. The backend's answers are scripted, so this does not
 * prove what a real server or a real overlay replies.
 */

type Overlay = { kind: 'rclone-crypt'; remoteScope: string };
interface Setup {
    protocol: string;
    /** Folders on the server, as it names them. */
    folders: string[];
    at: string;
    start?: string;
    profile?: boolean;
    live?: boolean;
    /** Refuses the login at a missing folder (FTP, Koofr); false opens anywhere (SFTP). */
    refusesAtConnect?: boolean;
    overlay?: Overlay;
    /** Decrypted folders, reached once the overlay is applied. */
    decrypted?: string[];
    /** Every connect fails with this text. */
    connectFails?: string;
    /** The server does not tell its login folder. */
    loginUnknown?: boolean;
    /** The reason an FTP server gives for refusing the folder of the tab. */
    denied?: string;
}

async function reopen(s: Setup) {
    const source = (() => {
        const from = APP.indexOf('  const switchSession = async (');
        const to = APP.indexOf('\n  };\n', from);
        expect(from, 'setup, switchSession is in App.tsx').toBeGreaterThan(-1);
        return APP.slice(from, to + 6);
    })();
    const server = { cwd: null as string | null, applied: false };
    const has = (path: string) => path === '/' || path === '~' || s.folders.includes(path) || (server.applied && (s.decrypted ?? []).includes(path));
    const listing = () => {
        if (!has(server.cwd!)) throw new Error(`Failed to list files: Path not found: ${server.cwd}`);
        return { files: [], current_path: server.cwd === '~' ? '/home/u' : server.cwd };
    };
    const connects: Array<string | null> = [];
    const seq = { current: 1 };
    const runConnect = vi.fn(async (_command: string, params: { initial_path: string | null }, _scope: unknown, receipt: { mark?: unknown }) => {
        connects.push(params.initial_path);
        if (s.connectFails) throw new Error(s.connectFails);
        const folder = params.initial_path || (isSshProtocol(s.protocol) ? '~' : '/');
        if (s.refusesAtConnect !== false && !has(folder)) {
            throw new Error(`Connection failed: Invalid path: the start folder '${folder}' could not be opened: gone`);
        }
        server.cwd = folder;
        seq.current += 1;
        receipt.mark = { replacements: seq.current, confirmations: 0 };
    });
    const invoke = vi.fn(async (command: string, args?: { path?: string | null }) => {
        if (command === 'provider_login_folder') { if (s.loginUnknown) throw new Error('unknown'); return '/home/u'; }
        if (command === 'provider_probe_alive') { if (s.live) server.cwd = s.at; return !!s.live; }
        if (command === 'provider_change_dir') {
            if (s.denied && args!.path === s.at) throw new Error(`Failed to change directory: Invalid path: FTP status 550: ${s.denied} (while opening ${s.at})`);
            if (!has(args!.path!)) throw new Error(`Failed to change directory: Path not found: ${args!.path}`);
            server.cwd = args!.path!;
            return listing();
        }
        if (command === 'provider_list_files') return listing();
        if (command === 'get_local_files') return [];
        if (command === 'get_credential') return 'key';
        return undefined;
    });
    const tab = {
        id: 'tab', serverName: 'Server', savedServerId: s.profile === false ? undefined : 'P', status: 'cached',
        remotePath: s.at, localPath: '/home/me', remoteFiles: [], localFiles: [], scanCapture: null,
        serverInitialPath: s.start, cryptOverlay: s.overlay ?? null,
        connectionParams: { protocol: s.protocol, server: 'host.test', username: 'u', password: '' },
    };
    const profile = { id: 'P', name: 'Server', protocol: s.protocol, host: 'host.test', port: 0, username: 'u', initialPath: s.start };
    const state = { sessions: [tab] as Array<Record<string, unknown>>, active: 'other' as string | null };
    const notify = { info: vi.fn(), success: vi.fn(), error: vi.fn(), warning: vi.fn() };
    const activityLog = { updateEntry: vi.fn(), log: vi.fn() };
    const scope: Record<string, unknown> = {
        remoteFiles: [], localFiles: [], currentRemotePath: '/', currentLocalPath: '/home/me',
        sessions: state.sessions, activeSessionId: 'other', invoke, runConnect, notify, activityLog,
        backendReplacementSeqRef: seq, backendTeardownsRef: { current: 0 }, overlayLogIdRef: { current: null },
        setSessions: (next: (prev: typeof state.sessions) => typeof state.sessions) => { state.sessions = next(state.sessions); },
        setActiveSessionId: (id: string | null) => { state.active = id; },
        t: (key: string, params?: Record<string, string>) => params ? `${key} ${JSON.stringify(params)}` : key,
        logger: { debug: vi.fn(), warn: vi.fn(), error: vi.fn(), info: vi.fn() },
        humanLog: { logRaw: () => 'log', updateEntry: vi.fn() }, withRemoteListSpinner: (fn: () => unknown) => fn(),
        isListingCancelled: () => false, isConnectCancelledError: () => false, probeAliveArgs: () => ({}),
        cancellableConnect: async (run: (token: string) => unknown, receipt: { mark?: unknown }) => {
            await run('token'); server.cwd = '/'; seq.current += 1; receipt.mark = { replacements: seq.current, confirmations: 0 };
        },
        cryptOverlaySentinel: (kind: string, owner: string) => `${kind}:${owner}`,
        acceptCleartextSignIn: async (params: unknown) => params, checkSftpHostKey: async () => true, normalizeProviderConnectionParams: (params: unknown) => params,
        getCredentialWithRetry: async () => 'key', oauthCredentialProvider: (p: string) => p,
        loadSavedServerProfilesStrict: async () => (s.profile === false ? [] : [profile]),
        buildProviderParams: async (params: Record<string, unknown>, folder: string | null) => ({
            effectiveParams: params, providerParams: { protocol: s.protocol, initial_path: folder },
        }),
        maybeAutoUnlockProfileOverlay: async () => { server.applied = true; return { vaultId: 'v' }; },
        isSshProtocol, isOAuthProvider, isFourSharedProvider, usesProviderApi, isWithinCryptScope,
        providerRootsAtInitialPath, scanCaptureAfterReconnect, isFolderGone, startFolderToEnter, tabConnectFolder, tabStartFolder,
    };
    const made = new Map<string, unknown>();
    const proxy = new Proxy(scope, {
        has: (target, key) => typeof key === 'string' && (key in target || !(key in globalThis)),
        get: (target, key) => {
            if (typeof key !== 'string') return undefined;
            if (key in target) return target[key];
            if (!made.has(key)) made.set(key, key.endsWith('Ref') ? { current: 0 } : vi.fn(async () => undefined));
            return made.get(key);
        },
    });
    const { code } = await transformWithOxc(source, 'tab-reopen.ts');
    const switchSession = new Function('__scope', `with (__scope) { ${code}\n return switchSession; }`)(proxy) as (id: string, scope: unknown) => Promise<boolean>;
    const switched = await switchSession('tab', {
        assert: () => undefined, step: <T,>(fn: () => T) => fn(), cancellable: <T,>(_c: unknown, fn: () => T) => fn(),
    });
    const after = state.sessions[0];
    const lastLog = activityLog.updateEntry.mock.calls.slice(-1)[0]?.[1] as { status: string; message: string };
    return { switched, connects, at: after.remotePath, status: after.status, active: state.active, notify, lastLog };
}

const told = (folder: string, shown: string) => `connection.tabFolderUnavailable ${JSON.stringify({ folder, shown })}`;
const named = (path: string) => `activity.connect_error_path_not_found ${JSON.stringify({ server: 'Server', path })}`;

describe('a tab whose folder was deleted meanwhile', () => {
    it('is reopened in the folder it stood in while the folder is there', async () => {
        const run = await reopen({ protocol: 'koofr', folders: ['/start', '/start/a'], at: '/start/a', start: '/start' });
        expect(run).toMatchObject({ switched: true, at: '/start/a', status: 'connected', connects: ['/start/a'] });
        expect(run.notify.warning).not.toHaveBeenCalled();
    });

    it.each([
        ['a provider that refuses the login there', { protocol: 'koofr' }, ['/start/gone', '/start']],
        ['FTP', { protocol: 'ftp' }, ['/start/gone', '/start']],
        ['WebDAV, whose paths are rooted at the folder it opens', { protocol: 'webdav', refusesAtConnect: false }, ['/start/gone', '/start']],
        // The login stands, so no second one is made.
        ['SFTP, which logs in anywhere', { protocol: 'sftp', refusesAtConnect: false }, ['/start/gone']],
        ['a connection still open', { protocol: 'koofr', live: true }, []],
        ['a cloud signed in with OAuth', { protocol: 'googledrive' }, []],
    ] as const)('opens the start folder of the profile and says so: %s', async (_name, over, connects) => {
        const run = await reopen({ folders: ['/start'], at: '/start/gone', start: '/start', ...over });
        expect(run).toMatchObject({ switched: true, at: '/start', status: 'connected', connects });
        expect(run.notify.warning.mock.calls).toEqual([[told('/start/gone', '/start')]]);
        expect(run.notify.error).not.toHaveBeenCalled();
    });

    it.each([['ftp', '', '/home/u'], ['ftps', 'docs', '/home/u/docs'], ['ftp', '~/docs', '/home/u/docs'], ['ftp', '/docs', '/docs']])('restores %s start "%s" after a live cd fails', async (protocol, start, at) => {
        const run = await reopen({ protocol, start, folders: [at], at: '/gone', live: true });
        expect(run).toMatchObject({ switched: true, at });
    });

    it('opens the root when an FTP server does not tell the login folder', async () => {
        const run = await reopen({ protocol: 'ftp', start: '', folders: ['/'], at: '/gone', live: true, loginUnknown: true });
        expect(run).toMatchObject({ switched: true, at: '/' });
    });

    it('does not show the current directory when FTP refuses cd', async () => {
        const run = await reopen({ protocol: 'ftp', start: '/start', folders: ['/start', '/secret'], at: '/secret', live: true, denied: 'access to the folder is denied' });
        expect(run.switched).toBe(false);
    });

    it('opens the start folder when an FTP server does not say why it refused the folder', async () => {
        const run = await reopen({ protocol: 'ftp', start: '/start', folders: ['/start'], at: '/gone', live: true, denied: 'the server refused the folder' });
        expect(run).toMatchObject({ switched: true, at: '/start' });
    });

    it('does not interpret FTP access refusals as absence', () => {
        expect(isFolderGone('Failed to change directory: Invalid path: FTP status 550: access to the folder is denied (while opening /x)')).toBe(false);
        expect(isFolderGone('FTP status 550')).toBe(false);
        // What a silent reconnect at a missing start folder says.
        expect(isFolderGone("Failed to reconnect: Invalid path: the start folder '/gone' could not be opened: FTP status 550")).toBe(true);
        expect(isFolderGone('Failed to reconnect: Invalid path: FTP status 550: access to the folder is denied (while opening /x)')).toBe(false);
    });

    it('opens the login folder, and names it, when the profile has no start folder', async () => {
        const run = await reopen({ protocol: 'sftp', refusesAtConnect: false, folders: [], at: '/gone' });
        expect(run).toMatchObject({ switched: true, at: '/home/u' });
        expect(run.notify.warning.mock.calls).toEqual([[told('/gone', '/home/u')]]);
    });

    it.each(['koofr', 'ftp', 'sftp', 'googledrive'])('names the start folder, and opens no root, when that is gone too (%s)', async protocol => {
        const run = await reopen({ protocol, refusesAtConnect: protocol !== 'sftp', folders: [], at: '/start/gone', start: '/start' });
        expect(run).toMatchObject({ switched: false, status: 'cached', active: null });
        expect(run.lastLog).toEqual({ status: 'error', message: named('/start') });
        expect(run.notify.error.mock.calls).toEqual([['connection.connectionFailed', named('/start')]]);
        expect(run.notify.warning).not.toHaveBeenCalled();
    });

    it.each([
        ['the network', 'Connection failed: Connection failed: error sending request: connection reset by peer'],
        ['the login', 'Connection failed: Authentication failed: FTP status 530: command rejected'],
        ['the server', 'Connection failed: Server error: FTP status 421: command rejected (while opening /start/a)'],
    ])('is not told as gone when %s failed, and is tried once', async (_name, connectFails) => {
        const run = await reopen({ protocol: 'ftp', folders: ['/start', '/start/a'], at: '/start/a', start: '/start', connectFails });
        expect(run).toMatchObject({ switched: false, status: 'cached', connects: ['/start/a'] });
        expect(run.lastLog.message).toBe(`activity.reconnect_error ${JSON.stringify({ server: 'Server' })}`);
        expect(run.notify.warning).not.toHaveBeenCalled();
        expect(run.notify.error).not.toHaveBeenCalled();
    });
});

describe('a tab inside an encrypted overlay', () => {
    const overlay: Overlay = { kind: 'rclone-crypt', remoteScope: '/start/vault' };
    const onServer = ['/start', '/start/vault', '/start/vault/x7f3'];

    it.each([['koofr', true], ['ftp', true], ['sftp', false]] as const)('connects at the real folder and is back where it stood (%s)', async (protocol, refusesAtConnect) => {
        const run = await reopen({ protocol, refusesAtConnect, folders: onServer, decrypted: ['/start/vault/Docs'], at: '/start/vault/Docs', start: '/start', overlay });
        expect(run).toMatchObject({ switched: true, at: '/start/vault/Docs', status: 'connected', connects: ['/start/vault'] });
        expect(run.notify.warning).not.toHaveBeenCalled();
    });

    it('opens the folder of the overlay when its own is gone, still decrypted', async () => {
        const run = await reopen({ protocol: 'koofr', folders: onServer, decrypted: [], at: '/start/vault/Docs', start: '/start', overlay });
        expect(run).toMatchObject({ switched: true, at: '/start/vault' });
        expect(run.notify.warning.mock.calls).toEqual([[told('/start/vault/Docs', '/start/vault')]]);
    });

    it('opens the start folder when it stood outside the overlay in a folder now gone', async () => {
        const run = await reopen({ protocol: 'koofr', folders: onServer, at: '/start/plain', start: '/start', overlay });
        expect(run).toMatchObject({ switched: true, at: '/start', connects: ['/start/plain', '/start'] });
        expect(run.notify.warning.mock.calls).toEqual([[told('/start/plain', '/start')]]);
    });
});
