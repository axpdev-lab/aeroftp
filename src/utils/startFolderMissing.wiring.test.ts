// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { transformWithOxc } from 'vite';
import { describe, expect, it, vi } from 'vitest';
import APP from '../App.tsx?raw';
import { runOwnedConnectionCleanup } from '../gui/connectionCleanup';
import { isFtpProtocol } from '../types';
import { isConnectCancelledError } from './connectCancel';
import { listLaunchFolder } from './launchUrlProfile';
import { isFolderGone } from './tabReopenFolder';

/**
 * DEFECT: a server whose start folder does not exist (SFTP, WebDAV) was left
 * half connected: "Connected" and "Connection failed" together, an empty
 * panel, no tab, and Upload enabled. FTP refuses such a connect.
 *
 * PATH: App.tsx's own two connects, My Servers and the form, from the login to
 * the end of their catch, with its own teardown, on a scripted backend that
 * signs in and answers the listing.
 *
 * RED WITHOUT THE FIX: the missing folder, the "Connected" order and the
 * cancelled row. The network, permission and other-server cases pin what must
 * not change.
 *
 * ENVIRONMENT: none. The backend's answers are scripted, so this does not
 * prove what a real server replies.
 */

const slice = (start: string, end: string): string => {
    const from = APP.indexOf(start);
    const to = APP.indexOf(end, from);
    if (from < 0 || to < 0) throw new Error(`Missing App block: ${start}`);
    return APP.slice(from, to);
};

const HELPERS = [
    slice("const LISTING_CANCELLED = 'LISTING_CANCELLED';", '// A connect that reaches a 550 has ALREADY'),
    slice('  const withRemoteListSpinner = async', '\n  };\n') + '\n  };\n',
    slice('  const reportConnectFailure = (', '\n  };\n') + '\n  };\n',
    slice('  const boundedTeardown = async (', '  /** Ends a connection whose encrypted folder could not be closed'),
].join('\n');

const PATHS = [
    {
        name: 'the connection form',
        block: slice('        const providerReceipt: ConnectReceipt = ', '      finally {\n        if (heldProbeToken)'),
    },
    {
        name: 'My Servers',
        block: `${slice('                      const savedProviderReceipt: ConnectReceipt = ', '                  } finally {\n                    if (savedHeldProbeToken)')}}`,
    },
];

const GONE = 'Failed to list files: Path not found: Failed to list directory: No such file: No such file';

type Tab = { id: string; status: string };
interface Rig {
    phase: { current: number };
    nav: { current: number };
    replacements: { current: number };
}

/** Runs one connect whose login works and whose listing answers `list`. */
async function connect(block: string, protocol: string, list: (rig: Rig, folder: string | null) => unknown, launch = false, hung = false) {
    const rig: Rig = { phase: { current: 3 }, nav: { current: 10 }, replacements: { current: 5 } };
    const story: string[] = [];
    const seen = { connected: null as boolean | null, onMyServers: false, tabs: [{ id: 'a', status: 'cached' }, { id: 'b', status: 'cached' }] as Tab[] };
    const params = { protocol, server: 'nas.example.test', port: 22, username: 'u', password: '', options: {}, savedServerId: 'srv' };
    const known: Record<string, unknown> = {
        invoke: async (command: string, args: { path?: string | null }) => {
            if (command === 'provider_list_files' || command === 'provider_change_dir') {
                await Promise.resolve();
                const answer = await list(rig, args.path ?? null);
                story.push('listed');
                return answer;
            }
            if (command === 'provider_gui_target_epoch') return 1;
            if (command === 'provider_login_folder') return '/home/u';
            if (hung && command === 'provider_disconnect') return new Promise(() => {});
            story.push(command);
            return undefined;
        },
        runConnect: async (_c: string, _p: unknown, _s: unknown, receipt: { mark?: unknown }) => {
            rig.replacements.current += 1;
            receipt.mark = { replacements: rig.replacements.current, confirmations: 0 };
        },
        connectUnderRow: (_row: string, run: () => Promise<unknown>) => run(),
        connectScope: { step: (run: () => unknown) => run(), assert: () => undefined },
        useRef: (current: unknown) => ({ current }), useLatestCallback: (fn: unknown) => fn,
        remoteConnectPhaseVersionRef: rig.phase, remoteNavCounter: rig.nav, backendReplacementSeqRef: rig.replacements,
        backendConfirmationsRef: { current: 0 }, backendTeardownsRef: { current: 0 }, backendUncertainRef: { current: false },
        remoteConnectPhaseRef: { current: 'connect' }, connectStartSessionsRef: { current: { phaseVersion: 3, ids: new Set(['a', 'b']) } },
        overlayReloadedVaultRef: { current: null }, overlayUnlockInFlightRef: { current: false }, totpRetryCountRef: { current: 0 },
        overlaySuppressedRef: { current: false }, connectListingLogIdRef: { current: null },
        BACKEND_TEARDOWN_BOUND_MS: 1000, connectPhase: 3, logId: 'connect', aeroVaultOverlaySession: null,
        runOwnedConnectionCleanup, isFolderGone, isFtpProtocol, isConnectCancelledError, listLaunchFolder,
        placeStartFolder: async (path: string | null) => path, placeRemote: async (path: string) => path, getProfileOverlayHint: async () => null,
        connectStartFolder: (path: string) => path || null, startAndScope: () => ({ start: '/home/u' }),
        resolvedRemoteDir: '/gone', resolvedSavedInitialPath: '/gone',
        opts: launch ? { initialRemotePath: '/gone' } : undefined,
        protocol, effectiveParams: params, connectedParams: params, normalizedParams: params, providerParams: params,
        maskedProviderName: 'NAS', providerName: 'NAS', protocolLabel: 'X', connectingLogId: null, savedConnLogId: null,
        humanLog: {
            logSuccess: () => story.push('Connected'),
            updateEntry: (_id: string, entry: { status: string; message?: string }) => story.push(`row ${entry.status}: ${entry.message ?? ''}`),
        },
        notify: {
            success: (title: string) => story.push(`notice ${title}`),
            error: (_title: string, message: string) => story.push(`notice error ${message}`),
        },
        t: (key: string, values?: Record<string, unknown>) => (values?.path || values?.error ? `${key} ${values.path ?? values.error}` : key),
        console: { error: () => undefined },
        logger: { debug: () => undefined },
        showToastNotifications: false,
        tryShowTwoFactorPrompt: () => false,
        setIsConnected: (value: boolean) => { seen.connected = value; },
        setShowConnectionScreen: (value: boolean) => { seen.onMyServers = value; },
        setSessions: (update: (tabs: Tab[]) => Tab[]) => { seen.tabs = update(seen.tabs); },
        createSession: async () => { story.push('tab'); return 'stale'; },
    };
    // Everything else the two connects touch (setters, health marks, scans).
    const scope = new Proxy(known, {
        has: (target, name) => typeof name === 'string' && (name in target || !(name in globalThis)),
        get: (target, name) => {
            if (typeof name !== 'string') return undefined;
            if (!(name in target)) target[name] = vi.fn();
            return target[name];
        },
    });
    // `with` cannot be parsed in a module: the slices are compiled first.
    const { code } = await transformWithOxc(`${HELPERS}\nconst run = async () => {\ntry {\n${block}\n};`, 'connect.ts', { sourcemap: false });
    const run = new Function('scope', `with (scope) {\n${code}\nreturn run;\n}`)(scope) as () => Promise<unknown>;
    const result = await run();
    return { ...seen, story, result };
}

const refuse = (text: string) => () => { throw new Error(text); };

describe.each(PATHS)('a start folder that is not there, from $name', ({ block }) => {
    it('leaves a failed connection even when disconnect hangs', async () => {
        const end = await connect(block, 'sftp', refuse(GONE), false, true);
        expect(end.connected).toBe(false);
        expect(end.onMyServers).toBe(true);
    });

    it.each(['sftp', 'webdav'])('drops the %s connection, names the folder and goes back to My Servers', async (protocol) => {
        const end = await connect(block, protocol, refuse(GONE));
        expect(end.story).toEqual([
            'row error: activity.connect_error_path_not_found /gone',
            'notice error activity.connect_error_path_not_found /gone',
            'provider_clear_crypt_overlay', 'provider_disconnect', 'disconnect_ftp',
        ]);
        expect(end.connected).toBe(false);
        expect(end.onMyServers).toBe(true);
        // The tabs that were open stay as they were.
        expect(end.tabs).toEqual([{ id: 'a', status: 'cached' }, { id: 'b', status: 'cached' }]);
    });

    it.each([
        ['another connect or tab switch', (rig: Rig) => { rig.phase.current += 1; }],
        ['a sign-in that released the navigation', (rig: Rig) => { rig.nav.current += 1; }],
        ['a replacement of the backend', (rig: Rig) => { rig.replacements.current += 1; }],
    ])('leaves the server the user moved to alone, after %s', async (_name, move) => {
        const end = await connect(block, 'sftp', (rig) => { move(rig); throw new Error(GONE); });
        expect(end.story).toEqual([
            'row error: activity.connect_error_path_not_found /gone',
            'notice error activity.connect_error_path_not_found /gone',
        ]);
        // Nothing of the workspace is touched: it is the other server's.
        expect(end.connected).toBe(true);
        expect(end.onMyServers).toBe(false);
    });

    it.each([
        ['webdav', 'Failed to list files: Permission denied: /Path not found: reports'],
        ['sftp', 'Failed to list files: Permission denied: /gone'],
        ['sftp', 'Failed to list files: Network error: connection reset by peer'],
        ['webdav', 'Failed to list files: Server error: 503'],
        // An FTP connect enters the folder itself: a 550 here is a refusal.
        ['ftp', 'Failed to list files: Invalid path: FTP status 550: Permission denied'],
    ])('keeps the %s connection on any other failure: %s', async (protocol, text) => {
        const end = await connect(block, protocol, refuse(text));
        expect(end.story).toEqual([`row error: toast.connectionFailed Error: ${text}`]);
        expect(end.connected).toBe(true);
        expect(end.onMyServers).toBe(false);
    });

    it('says Connected only once the folder is listed', async () => {
        const end = await connect(block, 'sftp', () => ({ files: [], current_path: '/gone' }));
        expect(end.story).toEqual(['listed', 'Connected', 'notice toast.connected', 'tab']);
    });

    it('settles the row of a listing the user cancelled', async () => {
        const end = await connect(block, 'sftp', refuse('LISTING_CANCELLED'));
        expect(end.story).toEqual(['row cancelled: ']);
    });
});

it('drops the connection when the folder of a link and the one it falls back to are both gone', async () => {
    const asked: (string | null)[] = [];
    const end = await connect(PATHS[0].block, 'sftp', (_rig, folder) => { asked.push(folder); throw new Error(GONE); }, true);
    expect(asked).toEqual(['/gone', '/home/u']);
    expect(end.story).toContain('provider_disconnect');
    expect(end.story[0]).toBe('row error: activity.connect_error_path_not_found /gone');
    expect(end.connected).toBe(false);
});
