// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, it, expect, vi } from 'vitest';
import { transformWithOxc } from 'vite';
import appRaw from '../App.tsx?raw';
import cryptRaw from './AeroCryptUnlock.tsx?raw';
import connectionScreenRaw from './ConnectionScreen.tsx?raw';
import myServersRaw from './IntroHub/MyServersPanel.tsx?raw';

describe('a failure that would otherwise read as success', () => {
    it('shows a failed remote search with notifications off', () => {
        const start = appRaw.indexOf('const handleRemoteSearch = async');
        const body = appRaw.slice(start, appRaw.indexOf('setRemoteSearching(false)', start));
        expect(body).toMatch(/notify\.error\(t\('common\.error'\), String\(error\)\);/);
    });

    it('shows every error toast with notifications off', () => {
        const start = appRaw.indexOf('const notify = React.useMemo(');
        const body = appRaw.slice(start, appRaw.indexOf('}), [showToastNotifications', start));
        expect(body.match(/return toastError\(safeTitle, message\);/g)).toHaveLength(2);
        expect(appRaw).not.toMatch(/showToastNotifications\)? *(\?|&&)? *toastError\(/);
        expect(appRaw).toContain("if (!showToastNotifications && !detail.important && detail.type !== 'error') return;");
    });

    it('ignores stale search results and errors but releases the native busy count on every completion', () => {
        const start = appRaw.indexOf('const handleRemoteSearch = async');
        const body = appRaw.slice(start, appRaw.indexOf('// Check provider capabilities', start));
        expect(body).toContain('const { isCurrent, finish } = remoteSearchRequest.begin()');
        expect(body).toMatch(/if \(!isCurrent\(\)\) return;\s*setRemoteSearchResults\(results\)/);
        expect(body).toMatch(/catch \(error\) \{\s*if \(!isCurrent\(\)\) return;/);
        expect(body).toMatch(/finally \{\s*finish\(\);/);
        expect(appRaw).toContain('const remoteSearching = remoteSearchRequest.pendingCount > 0');
        expect(appRaw).not.toContain('setRemoteSearching');
        expect(appRaw).toContain('activeSessionId, isConnected, showRemoteSearchBar, currentRemotePath');
        expect(appRaw).toContain("cancelRemoteSearch(); setShowRemoteSearchBar(false)");
    });

    it('says the recovery kit was not cached when the metadata write fails', () => {
        const start = cryptRaw.indexOf('const migrateLegacyMarker');
        const body = cryptRaw.slice(start, cryptRaw.indexOf('setMarkerMigrating(false)', start));
        expect(body).toMatch(/await invoke\('store_overlay_metadata'[^\n]*\n\s*kitMetadataStaleRef\.current = false;\n\s*\} catch \{[^}]*setError\(t\('aerocryptNative\.overlayMetadataNotSaved'\)\);\s*return;/);
    });
    it.each([
        { message: 'wrong factors', markerMayHaveChanged: false },
        { message: 'lost publication acknowledgement', markerMayHaveChanged: true },
        'plain migration failure',
        new Error('native failure'),
    ])('displays the real App migration rejection message: %s', async (err) => {
        const start = appRaw.indexOf("'aerocrypt_provider_migrate_legacy_marker'");
        const end = appRaw.indexOf('              })();', start);
        const section = appRaw.slice(start, end);
        const match = section.match(/} catch \(err\) \{\n(\s*const message[\s\S]*?)\n {16}\}/);
        if (!match) throw new Error('Missing App migration catch');
        const { code } = await transformWithOxc(match[1], 'migration-catch.ts');
        const notify = { error: vi.fn() };
        const humanLog = { updateEntry: vi.fn() };
        new Function('err', 'notify', 'humanLog', 'logId', code)(err, notify, humanLog, 'log');
        const message = typeof err === 'string' ? err : err.message;
        expect(notify.error).toHaveBeenCalledWith('AeroCrypt', message);
        expect(humanLog.updateEntry).toHaveBeenCalledWith('log', { status: 'error', message });
    });

    it('invalidates and clears a search before the real branch-switch handler starts reconnecting', async () => {
        const start = appRaw.indexOf('  const switchGitHubBranch =');
        const end = appRaw.indexOf('  const requestGitHubBatchCommitMessage', start);
        const { code } = await transformWithOxc(appRaw.slice(start, end), 'branch-switch.ts');
        const cancel = vi.fn(); const clear = vi.fn();
        const context = {
            useCallback: (fn: unknown) => fn, cancelRemoteSearch: cancel, setRemoteSearchResults: clear,
            normalizeProviderConnectionParams: () => { throw new Error('fixture stops before reconnect'); },
            activeSessionId: 'a', liveConnectionParams: {}, currentRemotePath: '/', notify: {},
            refreshGitHubContext: vi.fn(), supersedeOlderConnects: vi.fn(), runConnect: vi.fn(), confirmBackendConnection: vi.fn(), t: (key: string) => key,
        };
        const handler = new Function(...Object.keys(context), `${code}\nreturn switchGitHubBranch;`)(...Object.values(context));
        await expect(handler('other')).rejects.toThrow('fixture stops before reconnect');
        expect(cancel).toHaveBeenCalledOnce();
        expect(clear).toHaveBeenCalledWith(null);
    });

    it.each(['success', 'connect-failure'])('discards matches started during reconnect (%s)', async (outcome) => {
        const start = appRaw.indexOf('  const switchGitHubBranch =');
        const end = appRaw.indexOf('  const requestGitHubBatchCommitMessage', start);
        const { code } = await transformWithOxc(appRaw.slice(start, end), 'branch-switch.ts');
        let resume!: (value: unknown) => void;
        let connected!: () => void;
        let failConnect!: (error: Error) => void;
        let connecting!: () => void;
        const connectionStarted = new Promise<void>((resolve) => { connecting = resolve; });
        let matches: unknown = null;
        let installedFiles: unknown;
        const cancel = vi.fn();
        const context = {
            useCallback: (fn: unknown) => fn, cancelRemoteSearch: cancel,
            setRemoteSearchResults: (value: unknown) => { matches = value; },
            normalizeProviderConnectionParams: () => ({}), liveConnectionParams: {},
            buildProviderParams: () => new Promise((resolve) => { resume = resolve; }),
            setLoading: vi.fn(), remoteConnectPhaseVersionRef: { current: 0 }, remoteConnectPhaseRef: { current: false },
            invoke: vi.fn(async (command: string) => command === 'provider_list_files' ? { files: ['NEW'], current_path: '/' } : undefined),
            runConnect: vi.fn(() => {
                connecting();
                return new Promise<void>((resolve, reject) => { connected = resolve; failConnect = reject; });
            }), withRemoteListSpinner: (fn: () => unknown) => fn(), listingReason: vi.fn(),
            setConnectionParams: vi.fn(), setRemoteFiles: (files: unknown) => { installedFiles = files; }, setCurrentRemotePath: vi.fn(),
            setSelectedRemoteFiles: vi.fn(), activeSessionId: null, currentRemotePath: '/',
            setSessions: vi.fn(), refreshGitHubContext: vi.fn(), supersedeOlderConnects: vi.fn(), notify: { success: vi.fn(), error: vi.fn() },
            t: (key: string) => key, isConnectCancelledError: () => false, isListingCancelled: () => false,
            confirmBackendConnection: vi.fn(),
        };
        const handler = new Function(...Object.keys(context), `${code}\nreturn switchGitHubBranch;`)(...Object.values(context));
        const switching = handler('new');
        resume({ effectiveParams: {}, providerParams: {} });
        await connectionStarted;
        expect(cancel).toHaveBeenCalledTimes(2); // The pre-connect resets have already run.
        matches = ['MATCH DURING runConnect'];
        if (outcome === 'success') connected();
        else failConnect(new Error('connect failed'));
        await switching;
        if (outcome === 'success') {
            expect(installedFiles).toEqual(['NEW']);
            expect(context.notify.error).not.toHaveBeenCalled();
        } else {
            expect(installedFiles).toBeUndefined();
            expect(context.notify.error).toHaveBeenCalledOnce();
        }
        expect(matches).toBe(null);
        expect(cancel).toHaveBeenCalledTimes(3);
    });

    it('clears old matches when the query edit cancels result ownership', () => {
        const match = appRaw.match(/onChange=\{(e => \{ cancelRemoteSearch\(\);[^\n]+setRemoteSearchQuery\(e.target.value\); \})\}/);
        if (!match) throw new Error('Missing remote query handler');
        const cancel = vi.fn(), clear = vi.fn(), query = vi.fn(), selection = vi.fn();
        const handler = new Function('cancelRemoteSearch', 'setRemoteSearchResults', 'setRemoteSearchQuery', 'setSelectedRemoteFiles', `return ${match[1]};`)(cancel, clear, query, selection);
        handler({ target: { value: 'new text' } });
        expect(cancel).toHaveBeenCalledOnce();
        expect(clear).toHaveBeenCalledWith(null);
        expect(query).toHaveBeenCalledWith('new text');
        expect(selection).toHaveBeenCalledWith(new Set());
    });

});

describe('a 4shared sign-in writes only the token of its own profile', () => {
    // CodeRabbit on #1565 (thread 4577064144): the backend writes the legacy
    // singleton, which a profile without a token of its own connects with, only
    // for a sign-in with an empty profile_id. No sign-in sends one.
    it('passes a profile id to every fourshared_full_auth call', () => {
        const sites = [appRaw, connectionScreenRaw, myServersRaw]
            .map(src => src.split("invoke('fourshared_full_auth'").length - 1);
        expect(sites).toEqual([2, 0, 2]);
        expect(connectionScreenRaw.split("invoke<string>('fourshared_full_auth'").length - 1).toBe(1);

        expect(appRaw).toContain("const params = { consumer_key: consumerKey, consumer_secret: consumerSecret, profile_id: profile.id };");
        expect(myServersRaw).toContain("? { consumer_key: consumerKey, consumer_secret: consumerSecret, profile_id: server.id, connect_token: connectToken }");
        expect(myServersRaw).toContain(": { consumer_key: consumerKey, consumer_secret: consumerSecret, profile_id: server.id };");
        expect(connectionScreenRaw).toContain("invoke<string>('fourshared_full_auth', { params: { consumer_key: consumerKey, consumer_secret: consumerSecret, profile_id: tokenProfileId } })");
        // The form's id is the edited profile's or a fresh attempt id, never empty.
        expect(connectionScreenRaw).toContain('const fourSharedTokenProfileId = editingProfileId || pendingFourSharedProfileId;');
        expect(connectionScreenRaw).toContain('const newFourSharedProfileId = () => `srv_${Date.now()}_${Math.random().toString(36).slice(2, 11)}`;');
        expect(connectionScreenRaw).toContain('useState(newFourSharedProfileId)');
    });
});
