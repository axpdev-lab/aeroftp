// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
import React from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { CloudPanel } from './CloudPanel';
import en from '../i18n/locales/en.json';
import panelSource from './CloudPanel.tsx?raw';
import pairsEditorSource from './CloudPairsEditor.tsx?raw';
import cloudSyncSource from '../hooks/useCloudSync.ts?raw';
import appSource from '../App.tsx?raw';
import liveConnectionSource from '../utils/liveConnection.ts?raw';
import settingsTabSource from './settings/SettingsAeroCloudTab.tsx?raw';
import { useCloudSync } from '../hooks/useCloudSync';
import { StatusBar } from './StatusBar';
import { SettingsAeroCloudTab } from './settings/SettingsAeroCloudTab';

const mocks = vi.hoisted(() => ({
    invoke: vi.fn(),
    listeners: new Map<string, (event: { payload: unknown }) => void>(),
    setupResult: null as unknown,
    startBackgroundSync: async () => {},
    isStopping: false,
    closePairsEditor: null as null | (() => void),
    profiles: async () => [] as unknown[],
    saved: [] as unknown[],
}));
vi.mock('@tauri-apps/api/core', () => ({ invoke: mocks.invoke }));
vi.mock('@tauri-apps/api/event', () => ({ emit: vi.fn() }));
vi.mock('../hooks/useTauriListener', () => ({
    useTauriListener: (name: string, callback: (event: { payload: unknown }) => void) => { mocks.listeners.set(name, callback); },
    createTauriListener: (name: string, callback: (event: { payload: unknown }) => void) => { mocks.listeners.set(name, callback); return () => {}; },
}));
vi.mock('../hooks/useTraySync', () => ({ useTraySync: () => ({ isRunning: false, isStopping: mocks.isStopping, startBackgroundSync: () => mocks.startBackgroundSync() }) }));
vi.mock('../utils/serverProfileStore', () => ({
    loadSavedServerProfiles: () => mocks.profiles(),
    loadSavedServerProfilesStrict: () => mocks.profiles(),
    mergeSavedServerProfile: async (id: string, update: (profile: unknown) => unknown) => {
        const profiles = (await mocks.profiles()) as { id: string }[];
        mocks.saved.push(update(profiles.find(profile => profile.id === id)));
    },
}));
vi.mock('../i18n', () => ({ useTranslation: () => (key: string) => key, useI18n: () => ({ t: (key: string) => key, language: 'en' }) }));
vi.mock('./AeroCloudProtocols', () => ({ AeroCloudMaturityBadge: () => null, useAeroCloudCaveat: () => () => null }));
vi.mock('./SyncScheduler', () => ({ SyncScheduler: () => null }));
vi.mock('./WatcherStatus', () => ({ WatcherStatus: () => null }));
vi.mock('./Sync/SelectiveSyncTree', () => ({ SelectiveSyncTree: () => null }));
vi.mock('./CloudPairsEditor', () => ({ CloudPairsEditor: ({ onClose }: { onClose: () => void }) => { mocks.closePairsEditor = onClose; return null; } }));
vi.mock('./CloudSetupWizard', () => ({
    CloudSetupWizard: ({ onComplete }: { onComplete: (config: unknown) => void }) => (
        <button type="button" data-testid="setup-complete" onClick={() => onComplete(mocks.setupResult)} />
    ),
}));

let root: Root | undefined;
let host: HTMLDivElement;
afterEach(async () => {
    if (root) await React.act(async () => root!.unmount());
    host?.remove(); root = undefined; mocks.listeners.clear(); mocks.invoke.mockReset();
    mocks.startBackgroundSync = async () => {}; mocks.isStopping = false; mocks.closePairsEditor = null; mocks.profiles = async () => []; mocks.saved = [];
});

async function mount(pairs: unknown[] | null, onClose: () => void = vi.fn(), configReadable: () => boolean = () => true, account?: number) {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    mocks.invoke.mockImplementation(async (command: string) => {
        if (command === 'get_cloud_config' && !configReadable()) throw new Error('permission denied');
        if (command === 'get_cloud_config') return { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [] };
        if (command === 'get_cloud_status') return { type: 'has_conflicts', count: 1 };
        if (command === 'get_cloud_pairs_config') { if (pairs === null) throw new Error('unreadable pairs'); return { pairs }; }
        return [];
    });
    host = document.createElement('div'); document.body.append(host); root = createRoot(host);
    await React.act(async () => root!.render(<CloudPanel isOpen onClose={onClose} account={account} />));
}

describe('AeroCloud Update settings and cycle reporting', () => {
    it.each([[], [{ id: 'pair' }], null])('exposes the legacy checkbox only for a verified empty pair list (%j)', async pairs => {
        await mount(pairs);
        await React.act(async () => host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!.click());
        const update = Array.from(host.querySelectorAll('label')).find(label => label.textContent?.includes('aerosync.updateOnly'));
        expect(Boolean(update)).toBe(pairs !== null && pairs.length === 0);
    });

    it('shows an unreadable configuration as an error, not as the setup wizard, until a retry reads it', async () => {
        let readable = false;
        await mount([], vi.fn(), () => readable);
        expect(host.querySelector('[role="alert"]')?.textContent).toBe('common.settingsLoadFailed');
        expect(host.querySelector('[aria-label="cloud.dialogSetupLabel"]')).toBeNull();
        readable = true;
        await React.act(async () => Array.from(host.querySelectorAll('button')).find(button => button.textContent === 'common.retry')!.click());
        expect(host.querySelector('[role="alert"]')).toBeNull();
        expect(host.querySelector('button[title="common.settings"]')).not.toBeNull();
    });

    it('keeps a deletion refusal visible alongside conflicts', async () => {
        await mount([]);
        await React.act(async () => mocks.listeners.get('cloud_sync_complete')!({ payload: {
            errors: ['Mass-delete refused: blocked 20 deletes'], uploaded: 0, downloaded: 0, skipped: 0, deleted: 0, conflicts: 1, skipped_details: [],
        } }));
        expect(host.textContent).toContain('cloud.conflictsCount');
        expect(host.querySelector('[role="alert"]')?.textContent).toContain('blocked 20 deletes');
    });
    it('asks for the consent a refused sign-in needs, saves it on the synced profile alone and syncs again', async () => {
        const refusal = 'failed to connect provider: Invalid configuration: The Swift sign-in address keystone.lan:5000 uses plain HTTP and is not on this machine. Accept it with allowCleartextAuth on the profile.';
        const saved = (id: string, name: string, host_: string) => ({ id, name, host: host_, protocol: 'swift', port: 443, username: 'u', options: {} });
        mocks.profiles = async () => [
            // Renamed after the pair was made: the id still names it.
            saved('a', 'renamed', 'http://keystone.lan:5000/v2.0'),
            // The same server, and the old name, but not what AeroCloud syncs with.
            saved('b', 'swift', 'http://keystone.lan:5000/v2.0'),
        ];
        await mount([{ id: 'p', enabled: true, server_profile: 'swift', server_profile_id: 'a', local_path: '/local', remote_path: '/remote' }]);
        await React.act(async () => mocks.listeners.get('cloud_sync_complete')!({ payload: {
            errors: [refusal, 'other.txt: refused'], uploaded: 0, downloaded: 0, skipped: 0, deleted: 0, conflicts: 0, skipped_details: [],
        } }));
        const alerts = [...host.querySelectorAll('[role="alert"]')].map(alert => alert.textContent);
        expect(alerts.some(text => text?.includes('connection.cleartextAuthConfirm'))).toBe(true);
        expect(host.textContent).toContain('other.txt: refused');
        expect(host.textContent).not.toContain('The Swift sign-in address');
        const accept = [...host.querySelectorAll('button')].find(button => button.textContent === 'connection.cleartextAuthAccept')!;
        await React.act(async () => accept.click());
        expect(mocks.saved).toEqual([{ ...saved('a', 'renamed', 'http://keystone.lan:5000/v2.0'), options: { allowCleartextAuth: true } }]);
        expect(mocks.invoke.mock.calls.some(([command]) => command === 'trigger_cloud_sync')).toBe(true);
        // Answered: gone at once, not when the next cycle ends. The other error stays.
        expect(host.textContent).not.toContain('connection.cleartextAuthConfirm');
        expect(host.textContent).toContain('other.txt: refused');
    });
    it('closes the question of a pair too, and gives the consent to the one profile the sync selects by name', async () => {
        const profile = (id: string) => ({ id, name: 'lab', host: 'http://keystone.lan:5000', protocol: 'swift', port: 443, username: 'u', options: {} });
        mocks.profiles = async () => [profile('a'), profile('b')];
        await mount([{ id: 'p', enabled: true, server_profile: 'lab', local_path: '/local', remote_path: '/remote' }]);
        await React.act(async () => mocks.listeners.get('cloud_sync_complete')!({ payload: {
            errors: ['The Swift sign-in address keystone.lan:5000 uses plain HTTP: allowCleartextAuth', 'other.txt: refused'],
            uploaded: 0, downloaded: 0, skipped: 0, deleted: 0, conflicts: 0, skipped_details: [], review_scope: '[null,"lab","/local","/remote"]',
        } }));
        await React.act(async () => [...host.querySelectorAll('button')].find(button => button.textContent === 'connection.cleartextAuthAccept')!.click());
        expect(mocks.saved.map(saved => (saved as { id: string }).id)).toEqual(['a']);
        expect(host.textContent).not.toContain('connection.cleartextAuthConfirm');
        expect(host.textContent).toContain('other.txt: refused');
    });
    it('starts no sync when the setup the answer was for is replaced while it is saved', async () => {
        const profile = { id: 'a', name: 'lab', host: 'http://keystone.lan:5000', protocol: 'swift', port: 443, username: 'u', options: {} };
        await mount([]);
        await React.act(async () => mocks.listeners.get('cloud_sync_complete')!({ payload: {
            errors: ['The Swift sign-in address keystone.lan:5000 uses plain HTTP: allowCleartextAuth'],
            uploaded: 0, downloaded: 0, skipped: 0, deleted: 0, conflicts: 0, skipped_details: [],
        } }));
        let read!: (profiles: unknown[]) => void;
        mocks.profiles = () => new Promise(resolve => { read = resolve; });
        await React.act(async () => [...host.querySelectorAll('button')].find(button => button.textContent === 'connection.cleartextAuthAccept')!.click());
        await confirmDisable();
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        expect(host.querySelector('[data-testid="setup-complete"]')).toBeTruthy();
        await React.act(async () => read([profile]));
        expect(mocks.invoke.mock.calls.some(([command]) => command === 'trigger_cloud_sync')).toBe(false);
    });
    it('takes the same answer for an S3 endpoint, under the option of S3', async () => {
        const profile = { id: 's', name: 'minio', host: '', protocol: 's3', port: 9000, username: 'u', options: { endpoint: 'http://minio.lan' } };
        mocks.profiles = async () => [profile];
        await mount([{ id: 'p', enabled: true, server_profile: 'minio', server_profile_id: 's', local_path: '/local', remote_path: '/remote' }]);
        await React.act(async () => mocks.listeners.get('cloud_sync_complete')!({ payload: {
            errors: ['failed to connect provider: Connection failed: The S3 endpoint minio.lan:9000 uses plain HTTP. Use https://, or accept it (allowCleartextEndpoint).'],
            uploaded: 0, downloaded: 0, skipped: 0, deleted: 0, conflicts: 0, skipped_details: [],
        } }));
        const accept = [...host.querySelectorAll('button')].find(button => button.textContent === 'connection.cleartextAuthAccept')!;
        await React.act(async () => accept.click());
        expect(mocks.saved).toEqual([{ ...profile, options: { endpoint: 'http://minio.lan', allowCleartextEndpoint: true } }]);
    });
    it('shows nothing of a cycle of the account that left the window', async () => {
        await mount([], vi.fn(), () => true, 2);
        const ended = (account: number) => React.act(async () => mocks.listeners.get('cloud_sync_complete')!({ payload: {
            errors: ['private.txt: refused'], uploaded: 0, downloaded: 0, skipped: 0, deleted: 0, conflicts: 0, skipped_details: [], account,
        } }));
        await ended(1);
        await ended(-1);
        expect(host.textContent).not.toContain('private.txt');
        await ended(2);
        expect(host.textContent).toContain('private.txt');
    });
    it('shows no green check nor "Synced" while the last scan left something out', async () => {
        await mount([]);
        const idle = async (left_out: boolean) => {
            await React.act(async () => mocks.listeners.get('cloud_sync_complete')!({ payload: {
                errors: [], uploaded: 0, downloaded: 0, skipped: 0, deleted: 0, conflicts: 0,
                review_scope: 'pair', review_inventory_complete: true,
                skipped_details: left_out ? [{ path: 'album/link', is_dir: false, reason: '', left_out }] : [],
            } }));
            await React.act(async () => mocks.listeners.get('cloud_status_change')!({ payload: { type: 'idle' } }));
            return {
                icon: host.querySelector('.status-indicator')!.className,
                text: host.querySelector('.status-text')!.textContent,
            };
        };
        const clean = await idle(false);
        expect(clean.icon).toContain('status-idle');
        expect(clean.text).toContain('cloud.synced');
        const partial = await idle(true);
        expect(partial.icon).not.toContain('status-idle');
        expect(partial.text).not.toContain('cloud.synced');
        expect(host.textContent).toContain('album/link');
    });
    it('does not say "Synced" while a file waits for a later cycle, until that file is synced or a full scan ends', async () => {
        await mount([]);
        const cycle = async (skipped: string[], complete: boolean, moved: string[] = [], deferred = true) => {
            await React.act(async () => mocks.listeners.get('cloud_sync_complete')!({ payload: {
                errors: [], uploaded: moved.length, downloaded: 0, skipped: skipped.length, deleted: 0, conflicts: 0,
                review_scope: 'pair', review_inventory_complete: complete,
                file_details: moved.map(path => ({ path, direction: 'upload', size: 1 })),
                skipped_details: skipped.map(path => ({ path, is_dir: false, reason: 'kept for the next cycle', deferred })),
            } }));
            await React.act(async () => mocks.listeners.get('cloud_status_change')!({ payload: { type: 'idle' } }));
            return {
                synced: host.querySelector('.status-text')!.textContent!.includes('cloud.synced'),
                green: host.querySelector('.status-indicator')!.className.includes('status-idle'),
                named: host.textContent!.includes('cut.bin: kept for the next cycle'),
            };
        };
        const waits = { synced: false, green: false, named: true };
        const settled = { synced: true, green: true, named: false };
        expect(await cycle(['cut.bin'], true)).toEqual(waits);
        expect(await cycle([], false, ['other.txt'])).toEqual(waits);
        expect(await cycle([], false, ['cut.bin'])).toEqual(settled);
        expect(await cycle(['cut.bin'], true)).toEqual(waits);
        expect(await cycle([], true)).toEqual(settled);
        // An ordinary skip, or a delete held back by the user's own stop.
        expect(await cycle(['cut.bin'], true, [], false)).toEqual(settled);
        await cycle(['cut.bin'], true, [], false);
        await React.act(async () => mocks.listeners.get('cloud_status_change')!({ payload: { type: 'paused' } }));
        expect(host.querySelector('.status-text')!.textContent).toContain('cloud.paused');
    });
    describe('the green check after a quick pass', () => {
        // The configuration of `mount`, as `completion_payload` names it.
        const scopeOf = (local: string, id: string | null = null, profile = 'nas') => JSON.stringify([id, profile, local, '/remote']);
        const MAIN = scopeOf('/local');
        const pair = (local: string, enabled = true) => ({ id: local, enabled, server_profile: 'nas', local_path: local, remote_path: '/remote' });
        const open = async (pairs: unknown[] = [], remote_folder = '/remote') => {
            await mount(pairs);
            const base = mocks.invoke.getMockImplementation()!;
            let listed = pairs;
            mocks.invoke.mockImplementation(async (command: string) => {
                if (command === 'get_cloud_config') return { ...await base(command) as object, server_profile: 'nas', remote_folder };
                if (command === 'get_cloud_status') return { type: 'idle' };
                if (command === 'get_cloud_pairs_config') return { pairs: listed };
                return base(command);
            });
            await React.act(async () => mocks.closePairsEditor!());
            return async (next: unknown[]) => { listed = next; await React.act(async () => mocks.closePairsEditor!()); };
        };
        // A cycle as the backend reports it: its own status first, then the event.
        const cycle = async (scope: string, { conflicts = [], moved = [], settled = [], errors = [], complete = false, aborted = false }: {
            conflicts?: string[]; moved?: string[]; settled?: string[]; errors?: string[]; complete?: boolean; aborted?: boolean;
        }) => {
            const result = {
                uploaded: moved.length, downloaded: 0, skipped: 0, deleted: 0, conflicts: conflicts.length, errors, skipped_details: [],
                file_details: moved.map(path => ({ path, direction: 'upload', size: 1 })),
            };
            await React.act(async () => mocks.listeners.get('cloud_status_change')!({ payload: conflicts.length > 0
                ? { type: 'has_conflicts', count: conflicts.length }
                : errors.length > 0 ? { type: 'error', message: `${errors.length} errors during sync` } : { type: 'idle' } }));
            await React.act(async () => mocks.listeners.get('cloud_sync_complete')!({ payload: {
                ...result, review_scope: scope, review_inventory_complete: complete && errors.length === 0,
                conflict_paths: conflicts, conflicts_complete: complete && !aborted, settled_paths: settled,
            } }));
            // The worker's own event, which names no pair.
            await React.act(async () => mocks.listeners.get('cloud_sync_complete')!({ payload: result }));
        };
        const icon = () => host.querySelector('.status-indicator')!.className.replace('status-indicator ', '');
        const text = () => host.querySelector('.status-text')!.textContent!;
        const green = () => icon() === 'status-idle' && text().includes('cloud.synced');

        it('stays away while a conflict found before is open, and comes back when a full cycle no longer finds it', async () => {
            await open();
            await cycle(MAIN, { conflicts: ['a.txt', 'b.txt'], complete: true });
            expect(icon()).toBe('status-has_conflicts');
            await cycle(MAIN, { moved: ['other.txt'] });
            expect(icon()).toBe('status-has_conflicts');
            expect(text()).toContain('cloud.conflictsCount');
            // A cycle cut short did not look at every file.
            await cycle(MAIN, { complete: true, aborted: true });
            expect(green()).toBe(false);
            await cycle(MAIN, { complete: true });
            expect(green()).toBe(true);
        });

        it('comes back at the quick pass that moves the last conflicted file', async () => {
            await open();
            await cycle(MAIN, { conflicts: ['a.txt', 'b.txt'] });
            await cycle(MAIN, { moved: ['a.txt'] });
            expect(icon()).toBe('status-has_conflicts');
            await cycle(MAIN, { moved: ['b.txt'] });
            expect(green()).toBe(true);
        });

        it('comes back at the quick pass that finds the file the same on both sides, for a conflict and for an error', async () => {
            await open();
            await cycle(MAIN, { conflicts: ['a.txt'] });
            await cycle(MAIN, { conflicts: [], errors: ['a.txt: refused'] });
            await cycle(MAIN, { settled: ['b.txt'] });
            expect(icon()).toBe('status-has_conflicts');
            await cycle(MAIN, { settled: ['a.txt'] });
            expect(green()).toBe(true);
        });

        it('is shown after a pass without conflicts, as before', async () => {
            await open();
            await cycle(MAIN, { moved: ['a.txt'] });
            expect(green()).toBe(true);
        });

        it('does not mix the pairs, and drops the conflicts of one removed or turned off', async () => {
            const list = await open([pair('/one'), pair('/two')]);
            await cycle(scopeOf('/one'), { conflicts: ['same.txt'], complete: true });
            // The other pair moves a file of the same name, then scans clean.
            await cycle(scopeOf('/two'), { moved: ['same.txt'] });
            await cycle(scopeOf('/two'), { complete: true });
            expect(icon()).toBe('status-has_conflicts');
            await list([pair('/one', false), pair('/two')]);
            expect(green()).toBe(true);
            await list([pair('/one'), pair('/two')]);
            expect(icon()).toBe('status-has_conflicts');
            await list([pair('/two')]);
            expect(green()).toBe(true);
        });

        it('lets a background cycle settle what Sync Now found on the same folders', async () => {
            await open([pair('/local')]);
            await cycle(scopeOf('/local', 'srv_"1"'), { conflicts: ['a.txt'], complete: true });
            await cycle(MAIN, { complete: true });
            expect(green()).toBe(true);
        });

        it('knows the pair whose saved folder is still under the login folder', async () => {
            await open([], '~/docs');
            await cycle(JSON.stringify([null, 'nas', '/local', '/home/me/docs']), { conflicts: ['a.txt'], complete: true });
            await cycle(JSON.stringify([null, 'nas', '/local', '/home/me/docs']), { moved: ['other.txt'] });
            expect(icon()).toBe('status-has_conflicts');
        });

        it('stays away while an error of an earlier cycle is open, until its file is sent or a full cycle ends', async () => {
            await open();
            await cycle(MAIN, { errors: ['bad.txt: refused'] });
            await cycle(MAIN, { moved: ['other.txt'] });
            expect(green()).toBe(false);
            expect(host.textContent).toContain('bad.txt: refused');
            await cycle(MAIN, { moved: ['bad.txt'] });
            expect(green()).toBe(true);
            expect(host.textContent).not.toContain('bad.txt: refused');
            await cycle(MAIN, { errors: ['bad.txt: refused'] });
            await cycle(MAIN, { complete: true });
            expect(green()).toBe(true);
        });

        // The app starts again: no event yet, only what the file of each pair holds.
        const restart = async (items: [string, { conflicts: string[]; errors: Record<string, string> }][] | Error, pairs: unknown[] = []) => {
            let stored = items;
            await open(pairs);
            const base = mocks.invoke.getMockImplementation()!;
            mocks.invoke.mockImplementation(async (command: string) => {
                if (command !== 'get_cloud_open_items') return base(command);
                if (stored instanceof Error) throw stored;
                return stored;
            });
            await React.act(async () => mocks.closePairsEditor!());
            return (next: typeof items) => { stored = next; };
        };

        it('stays away after a restart while a conflict is open, until a full cycle no longer finds it', async () => {
            const store = await restart([[MAIN, { conflicts: ['a.txt'], errors: {} }]]);
            expect(icon()).toBe('status-has_conflicts');
            expect(text()).toContain('cloud.conflictsCount');
            await cycle(MAIN, { moved: ['other.txt'] });
            expect(icon()).toBe('status-has_conflicts');
            store([]);
            await cycle(MAIN, { complete: true });
            expect(green()).toBe(true);
        });

        it('stays away after a restart while a file is in error, named once with the words of the latest cycle', async () => {
            const store = await restart([[MAIN, { conflicts: [], errors: { 'bad.txt': 'timeout' } }]]);
            expect(green()).toBe(false);
            expect(host.textContent).toContain('bad.txt: syncPanel.errorKind.timeout');
            await cycle(MAIN, { errors: ['bad.txt: refused'] });
            expect(host.textContent).toContain('bad.txt: refused');
            expect(host.textContent).not.toContain('bad.txt: syncPanel.errorKind.timeout');
            store([]);
            await cycle(MAIN, { moved: ['bad.txt'] });
            expect(green()).toBe(true);
        });

        it('is shown after a restart with nothing open, or when that cannot be read', async () => {
            await restart([]);
            expect(green()).toBe(true);
            await React.act(async () => root!.unmount());
            host.remove();
            await restart(new Error('unreadable'));
            expect(green()).toBe(true);
        });
    });
    it('keeps per-pair warnings across partial watcher events and retires only a complete inventory', async () => {
        await mount([]);
        const complete = async (scope: string | undefined, entries: string[], inventory: boolean) => {
            await React.act(async () => mocks.listeners.get('cloud_sync_complete')!({ payload: {
                errors: [], uploaded: 1, downloaded: 0, skipped: entries.length, deleted: 0, conflicts: 0,
                review_scope: scope, review_inventory_complete: inventory,
                skipped_details: entries.map(path => ({ path, needs_review: true, is_dir: false, reason: 'Never synced' })),
            } }));
        };
        await complete('phone', ['photo.jpg'], true);
        await complete('other-pair', ['notes.txt'], true);
        await complete('phone', [], false);
        await complete(undefined, [], false);
        expect(host.textContent).toContain('photo.jpg');
        expect(host.textContent).toContain('notes.txt');
        await complete('phone', [], true);
        expect(host.textContent).not.toContain('photo.jpg');
        expect(host.textContent).toContain('notes.txt');
    });

    it('discards an unsaved remote_folder edit on Cancel instead of adopting it as the new baseline', async () => {
        await mount([]);
        const openSettings = () => React.act(async () => host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!.click());
        const remoteFolder = () => host.querySelector<HTMLInputElement>('input[placeholder="/cloud/"]')!;
        await openSettings();
        await React.act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(remoteFolder(), '/other');
            remoteFolder().dispatchEvent(new Event('input', { bubbles: true }));
        });
        expect(remoteFolder().value).toBe('/other');
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent === 'common.cancel')!.click());
        await openSettings();
        expect(remoteFolder().value).toBe('/remote');
    });

    it('ignores Cancel and X while a settings save is in flight, then shows the persisted value', async () => {
        await mount([]);
        const openSettings = () => React.act(async () => host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!.click());
        const remoteFolder = () => host.querySelector<HTMLInputElement>('input[placeholder="/cloud/"]');
        const deferredSave = () => {
            let resolve!: (v: unknown) => void;
            let reject!: (e: unknown) => void;
            const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
            return { promise, resolve, reject };
        };
        const save = deferredSave();
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'save_cloud_config_cmd') return save.promise;
            if (command === 'get_cloud_config') return { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [] };
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            if (command === 'get_sync_schedule_cmd') return null;
            return [];
        });
        await openSettings();
        await React.act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(remoteFolder(), '/other');
            remoteFolder()!.dispatchEvent(new Event('input', { bubbles: true }));
        });
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.includes('common.save'))!.click());
        expect(mocks.invoke).toHaveBeenCalledWith('save_cloud_config_cmd', expect.objectContaining({ config: expect.objectContaining({ remote_folder: '/other' }) }));
        // Cancel and X are inert while the save is pending.
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent === 'common.cancel')!.click());
        expect(remoteFolder()).not.toBeNull();
        await React.act(async () => host.querySelector('button .lucide-x, button svg.lucide-x')!.closest('button')!.click());
        expect(remoteFolder()).not.toBeNull();
        await React.act(async () => save.resolve(null));
        await React.act(async () => { await Promise.resolve(); });
        expect(remoteFolder()).toBeNull();
        expect(host.textContent).toContain('/other');
    });

    it('locks every settings input while a save is in flight, then shows the persisted folder', async () => {
        await mount([]);
        const openSettings = () => React.act(async () => host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!.click());
        const remoteFolder = () => host.querySelector<HTMLInputElement>('input[placeholder="/cloud/"]');
        let resolveSave!: (v: unknown) => void;
        const save = new Promise(res => { resolveSave = res; });
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'save_cloud_config_cmd') return save;
            if (command === 'get_cloud_config') return { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [] };
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            if (command === 'get_sync_schedule_cmd') return null;
            return [];
        });
        await openSettings();
        await React.act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(remoteFolder(), '/other');
            remoteFolder()!.dispatchEvent(new Event('input', { bubbles: true }));
        });
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.includes('common.save'))!.click());
        expect(mocks.invoke).toHaveBeenCalledWith('save_cloud_config_cmd', expect.objectContaining({ config: expect.objectContaining({ remote_folder: '/other' }) }));
        // The whole settings form is inert while the save runs: a draft typed
        // now must never become the displayed target.
        expect(remoteFolder()!.matches(':disabled')).toBe(true);
        await React.act(async () => resolveSave(null));
        await React.act(async () => { await Promise.resolve(); });
        expect(remoteFolder()).toBeNull();
        expect(host.textContent).toContain('/other');
    });

    it('keeps the settings panel open on a backdrop click while an unchanged save runs', async () => {
        const onClose = vi.fn();
        await mount([], onClose);
        const openSettings = () => React.act(async () => host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!.click());
        const remoteFolder = () => host.querySelector<HTMLInputElement>('input[placeholder="/cloud/"]');
        let resolveSave!: (v: unknown) => void;
        const save = new Promise(res => { resolveSave = res; });
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'save_cloud_config_cmd') return save;
            if (command === 'get_cloud_config') return { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [] };
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            if (command === 'get_sync_schedule_cmd') return null;
            return [];
        });
        await openSettings();
        // No edits: the dirty guard is off, but a save cannot be stopped.
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.includes('common.save'))!.click());
        const backdrop = host.querySelector('[aria-label="cloud.dialogSettingsLabel"]')!;
        await React.act(async () => backdrop.dispatchEvent(new MouseEvent('click', { bubbles: true })));
        expect(onClose).not.toHaveBeenCalled();
        expect(remoteFolder()).not.toBeNull();
        await React.act(async () => resolveSave(null));
        await React.act(async () => { await Promise.resolve(); });
    });

    it('keeps an open settings draft when the post-sync refresh cannot read the configuration', async () => {
        let resolveSync!: (v: unknown) => void;
        const syncPromise = new Promise(res => { resolveSync = res; });
        await mount([]);
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'trigger_cloud_sync') return syncPromise;
            if (command === 'get_cloud_config') throw new Error('permission denied');
            return [];
        });
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.includes('cloud.syncNow'))!.click());
        await React.act(async () => host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!.click());
        const remoteFolder = () => host.querySelector<HTMLInputElement>('input[placeholder="/cloud/"]');
        await React.act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(remoteFolder(), '/typed');
            remoteFolder()!.dispatchEvent(new Event('input', { bubbles: true }));
        });
        await React.act(async () => resolveSync('done'));
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        // Only a full load replaces the configuration: the failed refresh
        // leaves the draft open and says the file could not be read again.
        // Save stays available, so the warning is not the one that promises
        // nothing will be saved.
        expect(remoteFolder()?.value).toBe('/typed');
        expect(host.querySelector('[role="alert"]')?.textContent).toContain('common.settingsRefreshFailed');
        expect(host.querySelector('[role="alert"]')?.textContent).not.toContain('common.settingsLoadFailed');

        // A save the backend refuses keeps the settings open and says so.
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'save_cloud_config_cmd') throw new Error('refusing to overwrite');
            if (command === 'get_cloud_config') throw new Error('permission denied');
            return [];
        });
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent === 'common.save common.settings')!.click());
        expect(remoteFolder()?.value).toBe('/typed');
        expect(host.querySelector('[role="alert"]')?.textContent).toContain('common.saveFailed');

        // Retry reads the file again: once it is readable the error clears.
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'get_cloud_config') return { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [] };
            return [];
        });
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent === 'common.retry')!.click());
        expect(host.querySelector('[role="alert"]')?.textContent ?? '').not.toContain('common.settingsRefreshFailed');
        expect(remoteFolder()?.value).toBe('/typed');
    });

    it('words the refresh warning without promising that nothing will be saved', () => {
        const common = en.translations.common;
        expect(common.settingsLoadFailed).toMatch(/nothing will be saved/);
        expect(common.settingsRefreshFailed).toContain('{error}');
        expect(common.settingsRefreshFailed).not.toMatch(/sav/i);
    });

    it('keeps an open settings draft when the post-sync refresh only moves last_sync', async () => {
        const LAST_SYNC = new Date().toISOString();
        let resolveSync!: (v: unknown) => void;
        const syncPromise = new Promise(res => { resolveSync = res; });
        const onClose = vi.fn();
        await mount([], onClose);
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'trigger_cloud_sync') return syncPromise;
            if (command === 'get_cloud_config') return { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [], last_sync: LAST_SYNC };
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            return [];
        });
        // Sync Now, then edit the draft while the sync is still running.
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.includes('cloud.syncNow'))!.click());
        const openSettings = () => React.act(async () => host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!.click());
        await openSettings();
        const remoteFolder = () => host.querySelector<HTMLInputElement>('input[placeholder="/cloud/"]');
        await React.act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(remoteFolder(), '/typed');
            remoteFolder()!.dispatchEvent(new Event('input', { bubbles: true }));
        });
        await React.act(async () => resolveSync('done'));
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        // The refresh merged only last_sync: the draft is still there and the
        // dirty guard still owns the backdrop.
        expect(remoteFolder()?.value).toBe('/typed');
        const backdrop = host.querySelector('[aria-label="cloud.dialogSettingsLabel"]')!;
        await React.act(async () => backdrop.dispatchEvent(new MouseEvent('click', { bubbles: true })));
        expect(remoteFolder()?.value).toBe('/typed');
        expect(onClose).not.toHaveBeenCalled();
        // Cancel restores the baseline, which now carries the persisted
        // last_sync, so the dashboard shows it.
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.trim() === 'common.cancel')!.click());
        expect(host.textContent).toContain('cloud.justNow');
        expect(host.textContent).not.toContain('cloud.never');
    });

    it('saves the folder a sync placed, not the `~` form it loaded, when another setting changes', async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        let folder = '~/docs';
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'get_cloud_config') return { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', remote_folder: folder, exclude_patterns: [], excluded_folders: [] };
            if (command === 'trigger_cloud_sync') { folder = '/home/u/docs'; return 'done'; }
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            return [];
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<CloudPanel isOpen onClose={vi.fn()} />));
        await React.act(async () => host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!.click());
        const remoteFolder = () => host.querySelector<HTMLInputElement>('input[placeholder="/cloud/"]');
        expect(remoteFolder()?.value).toBe('~/docs');
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.trim() === 'common.cancel')!.click());

        // The sync places the folder and saves it; the refresh brings it in.
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.includes('cloud.syncNow'))!.click());
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        await React.act(async () => host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!.click());
        expect(remoteFolder()?.value).toBe('/home/u/docs');

        // Another setting changes and is saved: the placed folder goes with it.
        const update = Array.from(host.querySelectorAll('label')).find(label => label.textContent?.includes('aerosync.updateOnly'))!;
        await React.act(async () => update.querySelector('input')!.click());
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent === 'common.save common.settings')!.click());
        expect(mocks.invoke).toHaveBeenCalledWith('save_cloud_config_cmd', expect.objectContaining({ config: expect.objectContaining({ remote_folder: '/home/u/docs', update_only: false }) }));
    });

    it.each([
        ['the panel', true],
        ['the tray, the watcher or the scheduler', false],
    ])('keeps the folder a sync placed after a saved `~` edit, when the sync runs from %s', async (_from, fromPanel) => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const saved: { remote_folder?: string; update_only?: boolean }[] = [];
        // The file as the backend keeps it: a save replaces it, a sync places
        // a `~/...` folder under the login folder and saves the absolute path.
        let disk: { remote_folder?: string } = { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [] } as { remote_folder?: string };
        const place = () => { if (disk.remote_folder === '~/docs') disk = { ...disk, remote_folder: '/home/u/docs' }; };
        mocks.invoke.mockImplementation(async (command: string, args?: { config?: { remote_folder?: string } }) => {
            if (command === 'get_cloud_config') return disk;
            if (command === 'trigger_cloud_sync') { place(); return 'done'; }
            if (command === 'save_cloud_config_cmd') { saved.push(args?.config ?? {}); disk = args?.config ?? {}; return null; }
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            if (command === 'get_sync_schedule_cmd') return null;
            return [];
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<CloudPanel isOpen onClose={vi.fn()} />));
        const openSettings = () => React.act(async () => host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!.click());
        const remoteFolder = () => host.querySelector<HTMLInputElement>('input[placeholder="/cloud/"]');
        const save = () => React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent === 'common.save common.settings')!.click());
        // The user changes /remote to ~/docs and saves: Settings closes.
        await openSettings();
        await React.act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(remoteFolder(), '~/docs');
            remoteFolder()!.dispatchEvent(new Event('input', { bubbles: true }));
        });
        await save();
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        expect(remoteFolder()).toBeNull();
        // A sync places the folder after Settings closed.
        if (fromPanel) {
            await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.includes('cloud.syncNow'))!.click());
            await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        } else {
            place();
        }
        expect(disk.remote_folder).toBe('/home/u/docs');
        // Settings opens on the placed folder, and an unrelated save keeps it.
        await openSettings();
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        expect(remoteFolder()?.value).toBe('/home/u/docs');
        const update = Array.from(host.querySelectorAll('label')).find(label => label.textContent?.includes('aerosync.updateOnly'))!;
        await React.act(async () => update.querySelector('input')!.click());
        await save();
        expect(saved.map(config => config.remote_folder)).toEqual(['~/docs', '/home/u/docs']);
        expect(saved[1].update_only).toBe(false);
        expect(disk.remote_folder).toBe('/home/u/docs');
    });

    it('drops a post-sync refresh that read the file before a settings save', async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        let releaseRefresh!: (config: unknown) => void;
        let reads = 0;
        const saved: { remote_folder?: string }[] = [];
        // The file as the backend keeps it: a save replaces it.
        let disk: unknown = { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [] };
        mocks.invoke.mockImplementation(async (command: string, args?: { config?: { remote_folder?: string } }) => {
            if (command === 'get_cloud_config') {
                reads += 1;
                if (reads === 2) return new Promise(resolve => { releaseRefresh = resolve; });
                return disk;
            }
            if (command === 'trigger_cloud_sync') return 'done';
            if (command === 'save_cloud_config_cmd') { saved.push(args?.config ?? {}); disk = args?.config; return null; }
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            if (command === 'get_sync_schedule_cmd') return null;
            return [];
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<CloudPanel isOpen onClose={vi.fn()} />));
        // The sync ends and its refresh read waits.
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.includes('cloud.syncNow'))!.click());
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        expect(reads).toBe(2);
        // Meanwhile the user saves another folder and reopens Settings.
        const openSettings = () => React.act(async () => host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!.click());
        const remoteFolder = () => host.querySelector<HTMLInputElement>('input[placeholder="/cloud/"]');
        await openSettings();
        await React.act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(remoteFolder(), '/new');
            remoteFolder()!.dispatchEvent(new Event('input', { bubbles: true }));
        });
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent === 'common.save common.settings')!.click());
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        await openSettings();
        // The old read lands now: it must not bring /remote back.
        await React.act(async () => releaseRefresh({ enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [] }));
        expect(remoteFolder()?.value).toBe('/new');
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent === 'common.save common.settings')!.click());
        expect(saved.map(config => config.remote_folder)).toEqual(['/new', '/new']);
    });

    it('applies only the latest read: an older refresh released after a newer one keeps the placed folder', async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const base = { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', server_profile: 'nas', protocol_type: 'sftp', exclude_patterns: [], excluded_folders: [] };
        let disk: { remote_folder?: string } = { ...base, remote_folder: '~/docs' };
        const saved: { remote_folder?: string; update_only?: boolean }[] = [];
        let holdNext = false;
        let releaseA!: (config: unknown) => void;
        mocks.invoke.mockImplementation(async (command: string, args?: { config?: { remote_folder?: string } }) => {
            if (command === 'get_cloud_config') {
                if (holdNext) { holdNext = false; return new Promise(resolve => { releaseA = resolve; }); }
                return disk;
            }
            if (command === 'trigger_cloud_sync') return 'done';
            if (command === 'save_cloud_config_cmd') { saved.push(args?.config ?? {}); disk = args?.config ?? {}; return null; }
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            if (command === 'get_sync_schedule_cmd') return null;
            return [];
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<CloudPanel isOpen onClose={vi.fn()} />));
        // A: the refresh after a sync read the file before the placement and waits.
        holdNext = true;
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.includes('cloud.syncNow'))!.click());
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        // A background cycle places the folder; B: opening Settings reads it.
        disk = { ...disk, remote_folder: '/home/u/docs' };
        const remoteFolder = () => host.querySelector<HTMLInputElement>('input[placeholder="/cloud/"]');
        await React.act(async () => host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!.click());
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        expect(remoteFolder()?.value).toBe('/home/u/docs');
        // A lands now with the file as it read it.
        await React.act(async () => releaseA({ ...base, remote_folder: '~/docs' }));
        expect(remoteFolder()?.value).toBe('/home/u/docs');
        // An unrelated save keeps the placed folder.
        const update = Array.from(host.querySelectorAll('label')).find(label => label.textContent?.includes('aerosync.updateOnly'))!;
        await React.act(async () => update.querySelector('input')!.click());
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent === 'common.save common.settings')!.click());
        expect(saved.map(config => config.remote_folder)).toEqual(['/home/u/docs']);
        expect(saved[0].update_only).toBe(false);
    });

    describe('the date of the last sync', () => {
        const base = { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', server_profile: 'nas', protocol_type: 'sftp', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [] };
        let disk: Record<string, unknown>;
        let reads: number;
        const start = async (isOpen: boolean) => {
            (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
            disk = { ...base, last_sync: null };
            reads = 0;
            mocks.invoke.mockImplementation(async (command: string) => {
                if (command === 'get_cloud_config') { reads += 1; return disk; }
                // As the app answers: from the file, never how a cycle ended.
                if (command === 'get_cloud_status') return { type: 'idle' };
                if (command === 'get_cloud_pairs_config') return { pairs: [] };
                if (command === 'trigger_cloud_sync') { await cycle({ type: 'has_conflicts', count: 1 }); return 'done'; }
                return [];
            });
            host = document.createElement('div'); document.body.append(host); root = createRoot(host);
            await show(isOpen);
        };
        const show = (isOpen: boolean) => React.act(async () => root!.render(<CloudPanel isOpen={isOpen} onClose={vi.fn()} />));
        const cycle = async (status: unknown, errors: string[] = []) => {
            disk = { ...disk, last_sync: new Date().toISOString() };
            mocks.listeners.get('cloud_status_change')!({ payload: status });
            mocks.listeners.get('cloud_sync_complete')!({ payload: { errors, uploaded: 0, downloaded: 0, skipped: 0, deleted: 0, conflicts: 0, skipped_details: [] } });
        };
        const lastSync = () => [...host.querySelectorAll('.label')].find(label => label.textContent === 'cloud.lastSync')!.nextElementSibling!.textContent;
        const statusText = () => host.querySelector('.status-text')!.textContent;

        it('is read at the first opening of a panel mounted closed', async () => {
            await start(false);
            await React.act(async () => cycle({ type: 'idle' }));
            expect(reads).toBe(1);
            await show(true);
            expect(lastSync()).toBe('cloud.justNow');
        });

        it('is read once by a panel mounted open', async () => {
            await start(true);
            expect(reads).toBe(1);
        });

        it('moves when an automatic cycle ends with the panel open', async () => {
            await start(true);
            expect(lastSync()).toBe('cloud.never');
            await React.act(async () => cycle({ type: 'idle' }));
            expect(lastSync()).toBe('cloud.justNow');
        });

        it.each([
            [{ type: 'has_conflicts', count: 2 }, 'cloud.conflictsCount'],
            [{ type: 'error', message: '4 errors during sync' }, '4 errors during sync'],
        ])('moves without hiding how the cycle ended (%j)', async (status, text) => {
            await start(true);
            await React.act(async () => cycle(status));
            expect(lastSync()).toBe('cloud.justNow');
            expect(statusText()).toContain(text);
            await show(false);
            await show(true);
            expect(statusText()).toContain(text);
            await React.act(async () => cycle({ type: 'idle' }));
            expect(statusText()).toContain('cloud.synced');
        });

        it('moves without hiding the conflicts of a Sync Now', async () => {
            await start(true);
            await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.includes('cloud.syncNow'))!.click());
            expect(lastSync()).toBe('cloud.justNow');
            expect(statusText()).toContain('cloud.conflictsCount');
        });

        it('moves under an open settings draft, which stays as typed', async () => {
            await start(true);
            await React.act(async () => host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!.click());
            const remoteFolder = () => host.querySelector<HTMLInputElement>('input[placeholder="/cloud/"]');
            await React.act(async () => {
                Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(remoteFolder(), '/typed');
                remoteFolder()!.dispatchEvent(new Event('input', { bubbles: true }));
            });
            // Opening the settings reads the file too.
            const before = reads;
            await React.act(async () => cycle({ type: 'idle' }));
            expect(reads).toBe(before + 1);
            expect(remoteFolder()?.value).toBe('/typed');
            await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.trim() === 'common.cancel')!.click());
            expect(lastSync()).toBe('cloud.justNow');
            expect(host.textContent).toContain('/remote');
        });
    });

    it('drops a read still in flight when the panel closes, and reads the file again on reopen', async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const base = { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', server_profile: 'nas', protocol_type: 'sftp', exclude_patterns: [], excluded_folders: [] };
        let disk: unknown = { ...base, remote_folder: '/remote' };
        let holdNext = false;
        let release!: (config: unknown) => void;
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'get_cloud_config') {
                if (holdNext) { holdNext = false; return new Promise(resolve => { release = resolve; }); }
                return disk;
            }
            if (command === 'trigger_cloud_sync') return 'done';
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            if (command === 'get_sync_schedule_cmd') return null;
            return [];
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        const render = (isOpen: boolean) => React.act(async () => root!.render(<CloudPanel isOpen={isOpen} onClose={vi.fn()} />));
        await render(true);
        holdNext = true;
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.includes('cloud.syncNow'))!.click());
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        await render(false);
        // The file changes while the panel is closed; the old read lands late.
        disk = { ...base, remote_folder: '/new' };
        await React.act(async () => release({ ...base, remote_folder: '/old' }));
        // The reopen reads the file again; until that read lands the panel
        // shows what it had, never the dropped reply.
        holdNext = true;
        await render(true);
        expect(host.textContent).toContain('/remote');
        expect(host.textContent).not.toContain('/old');
        await React.act(async () => release(disk));
        expect(host.textContent).toContain('/new');
        expect(host.textContent).not.toContain('/old');
    });

    it('loads the configuration on reopen when the first load was dropped by a close', async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const disk = { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', server_profile: 'nas', protocol_type: 'sftp', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [] };
        let reads = 0;
        let releaseFirst!: (config: unknown) => void;
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'get_cloud_config') {
                reads += 1;
                if (reads === 1) return new Promise(resolve => { releaseFirst = resolve; });
                return disk;
            }
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            if (command === 'get_sync_schedule_cmd') return null;
            return [];
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        const render = (isOpen: boolean) => React.act(async () => root!.render(<CloudPanel isOpen={isOpen} onClose={vi.fn()} />));
        await render(true);
        await render(false);
        await render(true);
        await React.act(async () => releaseFirst({ ...disk, remote_folder: '/old' }));
        expect(reads).toBe(2);
        expect(host.textContent).toContain('/remote');
        expect(host.querySelector('button[title="common.settings"]')).not.toBeNull();
    });

    it('replaces the panel with a refreshed file that names another account instead of merging its folder', async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const base = { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', protocol_type: 'sftp', exclude_patterns: [], excluded_folders: [] };
        let disk: unknown = { ...base, server_profile: 'nas', remote_folder: '/remote' };
        const saved: unknown[] = [];
        mocks.invoke.mockImplementation(async (command: string, args?: { config?: unknown }) => {
            if (command === 'get_cloud_config') return disk;
            if (command === 'save_cloud_config_cmd') { saved.push(args?.config); return null; }
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            if (command === 'get_sync_schedule_cmd') return null;
            return [];
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<CloudPanel isOpen onClose={vi.fn()} />));
        expect(host.textContent).toContain('nas');
        // Another window set AeroCloud up on another profile meanwhile.
        disk = { ...base, server_profile: 'office', remote_folder: '/home/o/docs' };
        await React.act(async () => host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!.click());
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        // The settings of the old account close: nothing of theirs is saved over the new one.
        expect(host.querySelector('input[placeholder="/cloud/"]')).toBeNull();
        expect(host.textContent).toContain('office');
        expect(saved).toEqual([]);
    });

    it('replaces the panel when the refreshed file connects with other parameters, by value', async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const base = { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', server_profile: 'nas', protocol_type: 's3', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [] };
        let disk: unknown = { ...base, connection_params: { bucket: 'a', region: 'eu' } };
        const saved: unknown[] = [];
        mocks.invoke.mockImplementation(async (command: string, args?: { config?: unknown }) => {
            if (command === 'get_cloud_config') return disk;
            if (command === 'save_cloud_config_cmd') { saved.push(args?.config); return null; }
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            if (command === 'get_sync_schedule_cmd') return null;
            return [];
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<CloudPanel isOpen onClose={vi.fn()} />));
        const settings = () => React.act(async () => {
            host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!.click();
            await Promise.resolve(); await Promise.resolve();
        });
        const draft = () => host.querySelector('input[placeholder="/cloud/"]');
        // The same parameters in another key order are the same connection.
        disk = { ...base, connection_params: { region: 'eu', bucket: 'a' } };
        await settings();
        expect(draft()).not.toBeNull();
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent === 'common.cancel')!.click());
        // Another bucket with the same profile and folders is another endpoint:
        // the draft of the old one closes, nothing of it is saved.
        disk = { ...base, connection_params: { bucket: 'b', region: 'eu' } };
        await settings();
        expect(draft()).toBeNull();
        expect(saved).toEqual([]);
    });

    it('installs the file on reopen after a failed first load, without a retry', async () => {
        let readable = false;
        await mount([], vi.fn(), () => readable);
        expect(host.querySelector('[role="alert"]')?.textContent).toBe('common.settingsLoadFailed');
        readable = true;
        await React.act(async () => root!.render(<CloudPanel isOpen={false} onClose={vi.fn()} />));
        await React.act(async () => root!.render(<CloudPanel isOpen onClose={vi.fn()} />));
        expect(host.querySelector('[role="alert"]')).toBeNull();
        expect(host.querySelector('button[title="common.settings"]')).not.toBeNull();
    });

    it('drops an older refresh whose pair list lands after a newer one', async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const disk = { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', server_profile: 'nas', protocol_type: 'sftp', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [] };
        let pairs: unknown[] = [];
        let holdPairs = false;
        let releasePairs!: (value: unknown) => void;
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'get_cloud_config') return disk;
            if (command === 'trigger_cloud_sync') return 'done';
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') {
                if (holdPairs) { holdPairs = false; return new Promise(resolve => { releasePairs = resolve; }); }
                return { pairs };
            }
            if (command === 'get_sync_schedule_cmd') return null;
            return [];
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<CloudPanel isOpen onClose={vi.fn()} />));
        // A: the refresh after a sync waits on the pair list, read before a pair was added.
        holdPairs = true;
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.includes('cloud.syncNow'))!.click());
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); await Promise.resolve(); });
        // B: opening Settings reads the list with the new pair.
        pairs = [{ id: 'phone' }];
        await React.act(async () => {
            host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!.click();
            await Promise.resolve(); await Promise.resolve(); await Promise.resolve();
        });
        const legacyUpdate = () => Array.from(host.querySelectorAll('label')).find(label => label.textContent?.includes('aerosync.updateOnly'));
        expect(legacyUpdate()).toBeUndefined();
        // A lands last with the empty list: the pairs still own Update.
        await React.act(async () => releasePairs({ pairs: [] }));
        expect(legacyUpdate()).toBeUndefined();
    });

    it('drops a post-sync refresh that read the file before Disable and a new setup', async () => {
        mocks.setupResult = { enabled: true, cloud_name: 'fresh', local_folder: '/local2', remote_folder: '/new', sync_interval_secs: 300, sync_direction: 'bidirectional', exclude_patterns: [], excluded_folders: [] };
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        let releaseRefresh!: (config: unknown) => void;
        let reads = 0;
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'get_cloud_config') {
                reads += 1;
                if (reads === 2) return new Promise(resolve => { releaseRefresh = resolve; });
                return { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [] };
            }
            if (command === 'trigger_cloud_sync') return 'done';
            if (command === 'disable_aerocloud') return null;
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            return [];
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<CloudPanel isOpen onClose={vi.fn()} />));
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.includes('cloud.syncNow'))!.click());
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        expect(reads).toBe(2);
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.trim() === 'cloud.disable')!.click());
        const confirmOverlay = host.querySelector('[aria-label="cloud.disableConfirm"]')!;
        await React.act(async () => [...confirmOverlay.querySelectorAll('button')].find(b => b.textContent?.trim() === 'cloud.disable')!.click());
        await React.act(async () => { await Promise.resolve(); });
        await React.act(async () => host.querySelector<HTMLButtonElement>('[data-testid="setup-complete"]')!.click());
        expect(host.textContent).toContain('/new');
        await React.act(async () => releaseRefresh({ enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [], last_sync: new Date().toISOString() }));
        expect(host.textContent).toContain('/new');
        expect(host.textContent).not.toContain('/remote');
        expect(host.textContent).not.toContain('cloud.justNow');
    });

    it('drops the stale settings baseline when Disable replaces the configuration', async () => {
        mocks.setupResult = { enabled: true, cloud_name: 'fresh', local_folder: '/local2', remote_folder: '/new', sync_interval_secs: 300, sync_direction: 'bidirectional', exclude_patterns: [], excluded_folders: [] };
        const savedConfigs: { remote_folder?: string }[] = [];
        let resolveDisable!: () => void;
        const disablePromise = new Promise<void>(res => { resolveDisable = res; });
        await mount([]);
        // The file as the backend keeps it: the setup and a save replace it.
        let disk: unknown = { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [] };
        mocks.invoke.mockImplementation(async (command: string, args?: { config?: { remote_folder?: string } }) => {
            if (command === 'disable_aerocloud') return disablePromise;
            if (command === 'save_cloud_config_cmd') { savedConfigs.push(args?.config ?? {}); disk = args?.config; return null; }
            if (command === 'get_cloud_config') return disk;
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            if (command === 'get_sync_schedule_cmd') return null;
            return [];
        });
        const openSettings = () => React.act(async () => host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!.click());
        // Disable, then let it resolve while Settings stays closed to new
        // sessions: the open session must not survive the configuration it edited.
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.trim() === 'cloud.disable')!.click());
        const confirmOverlay = host.querySelector('[aria-label="cloud.disableConfirm"]')!;
        await React.act(async () => [...confirmOverlay.querySelectorAll('button')].find(b => b.textContent?.trim() === 'cloud.disable')!.click());
        await React.act(async () => resolveDisable());
        await React.act(async () => { await Promise.resolve(); });
        // Setup wizard is up; completing it installs the NEW configuration.
        disk = mocks.setupResult;
        await React.act(async () => host.querySelector<HTMLButtonElement>('[data-testid="setup-complete"]')!.click());
        expect(host.textContent).toContain('/new');
        // Cancel on the settings view must restore the NEW baseline, never the old one.
        await openSettings();
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent === 'common.cancel')!.click());
        expect(host.textContent).toContain('/new');
        expect(host.textContent).not.toContain('/remote');
        // X goes through the same path.
        await openSettings();
        await React.act(async () => host.querySelector('button .lucide-x, button svg.lucide-x')!.closest('button')!.click());
        expect(host.textContent).toContain('/new');
        // And the next Save submits the NEW folder.
        await openSettings();
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.includes('common.save'))!.click());
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        expect(savedConfigs[savedConfigs.length - 1]?.remote_folder).toBe('/new');
    });

    it('keeps the edit in place when the settings save rejects', async () => {
        await mount([]);
        const openSettings = () => React.act(async () => host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!.click());
        const remoteFolder = () => host.querySelector<HTMLInputElement>('input[placeholder="/cloud/"]');
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'save_cloud_config_cmd') throw new Error('sentinel save failure');
            if (command === 'get_cloud_config') return { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [] };
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            return [];
        });
        await openSettings();
        await React.act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(remoteFolder(), '/other');
            remoteFolder()!.dispatchEvent(new Event('input', { bubbles: true }));
        });
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.includes('common.save'))!.click());
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        expect(remoteFolder()?.value).toBe('/other');
    });

    it('shows the time of a background sync while it is open, and reads nothing once closed', async () => {
        await mount([]);
        expect(host.textContent, 'setup: no sync yet').toContain('cloud.never');
        const saved = mocks.invoke.getMockImplementation()!;
        mocks.invoke.mockImplementation(async (command: string) => command === 'get_cloud_config'
            ? { ...(await saved(command) as object), last_sync: new Date().toISOString() }
            : saved(command));
        const completed = () => React.act(async () => mocks.listeners.get('cloud_sync_complete')!({ payload: {
            errors: [], uploaded: 1, downloaded: 0, skipped: 0, deleted: 0, conflicts: 0,
        } }));
        await completed();
        expect(host.textContent).toContain('cloud.justNow');
        expect(host.textContent).not.toContain('cloud.never');

        await React.act(async () => root!.render(<CloudPanel isOpen={false} onClose={vi.fn()} />));
        const reads = () => mocks.invoke.mock.calls.filter(([command]) => command === 'get_cloud_config').length;
        const before = reads();
        await completed();
        expect(reads(), 'the reopened panel reads it').toBe(before);
    });

    it('does not clear a full-scan refusal on an unrelated clean watcher completion', async () => {
        await mount([]);
        const completed = async (errors: string[], complete: boolean) => {
            await React.act(async () => mocks.listeners.get('cloud_sync_complete')!({ payload: {
                errors, uploaded: 1, downloaded: 0, skipped: 0, deleted: 0, conflicts: 0,
                review_scope: 'pair', review_inventory_complete: complete, skipped_details: [],
            } }));
        };
        await completed(['Mass-delete refused: blocked 20 deletes'], false);
        await completed([], false);
        expect(host.textContent).toContain('blocked 20 deletes');
        await React.act(async () => mocks.listeners.get('cloud_sync_complete')!({ payload: {
            errors: [], uploaded: 1, downloaded: 0, skipped: 0, deleted: 0, conflicts: 0,
        } }));
        expect(host.textContent).toContain('blocked 20 deletes');
        await completed([], true);
        expect(host.textContent).not.toContain('blocked 20 deletes');
    });

    /** A cycle of the setup `of`, named as the backend names it. */
    const endCycleOf = (of: unknown[], more: Record<string, unknown> = {}) => {
        mocks.listeners.get('cloud_sync_complete')!({ payload: {
            errors: [], uploaded: 0, downloaded: 0, skipped: 0, deleted: 0, conflicts: 0, skipped_details: [],
            review_scope: JSON.stringify(of), review_inventory_complete: true, ...more,
        } });
        mocks.listeners.get('cloud_status_change')!({ payload: { type: 'idle' } });
    };
    const cycleOf = (of: unknown[], more: Record<string, unknown> = {}) => React.act(async () => endCycleOf(of, more));
    const leftOut = (path: string) => ({ skipped_details: [{ path, is_dir: false, reason: '', left_out: true }] });
    const icon = () => host.querySelector('.status-indicator')!.className;
    const mountSynced = async (pairs: unknown[]) => {
        await mount(pairs);
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'get_cloud_config') return { enabled: true, server_profile: 'nas', local_folder: '/local', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [] };
            if (command === 'get_cloud_status') return { type: 'idle' };
            return command === 'get_cloud_pairs_config' ? { pairs: pairs.map(pair => ({ enabled: true, ...pair as object })) } : [];
        });
    };

    it('drops what a removed pair reported, and keeps what the others did', async () => {
        const pair = (name: string, remote_path = `/${name}`) => ({ id: name, server_profile: 'nas', local_path: '/same', remote_path });
        const pairs = [pair('a'), pair('b'), pair('c', '~/c')];
        await mountSynced(pairs);
        const scope = (remote: string) => [null, 'nas', '/same', remote];
        await cycleOf(scope('/a'), { ...leftOut('of-a'), errors: ['refused in a'] });
        await cycleOf(scope('/b'));
        // Its cycle names the folder that `~` stands for.
        await cycleOf(scope('/home/u/c'), leftOut('of-c'));
        expect(host.textContent).toContain('of-a');
        expect(host.textContent).toContain('refused in a');
        expect(host.textContent).toContain('of-c');

        pairs.shift();
        await React.act(async () => mocks.closePairsEditor!());
        await cycleOf(scope('/b'));
        expect(host.textContent).not.toContain('of-a');
        expect(host.textContent).not.toContain('refused in a');
        expect(host.textContent, 'its pair is still there').toContain('of-c');
        expect(icon()).not.toContain('status-idle');

        await cycleOf(scope('/home/u/c'));
        expect(icon()).toContain('status-idle');
        expect(host.querySelector('.status-text')!.textContent).toContain('cloud.synced');
    });

    // CodeRabbit 5059796776 on #1795: a setup saved with a bare folder lost its warnings.
    it.each([
        ['docs', '/home/u/docs', true],
        ['docs/', '/home/u/docs', true],
        ['./docs', '/home/u/docs', true],
        ['~/docs', '/home/u/docs', true],
        ['~', '/home/u', true],
        ['docs', '/home/u/old-docs', false],
        ['/docs', '/home/u/docs', false],
    ])('knows the folder a setup of %s opened as %s', async (saved, opened, kept) => {
        await mountSynced([{ id: 'a', server_profile: 'nas', local_path: '/same', remote_path: saved }]);
        await cycleOf([null, 'nas', '/same', opened], { ...leftOut('of-a'), errors: ['refused in a'] });
        await React.act(async () => mocks.closePairsEditor!());
        expect(host.textContent!.includes('of-a')).toBe(kept);
    });

    it.each([
        ['the same id', 'p1', 'p1'],
        ['a cycle without one', null, 'p1'],
        ['a pair without one', 'p1', null],
        ['another id', 'p1', 'p2'],
    ])('keeps a warning of the same profile name and folders until the next cycle there: %s', async (_case, reported, saved) => {
        await mountSynced([{ id: 'a', server_profile: 'nas', server_profile_id: saved, local_path: '/same', remote_path: '/a' }]);
        await cycleOf([reported, 'nas', '/same', '/a'], { ...leftOut('of-a'), errors: ['refused in a'] });
        await React.act(async () => mocks.closePairsEditor!());
        expect(host.textContent).toContain('of-a');
        expect(host.textContent).toContain('refused in a');
        // Whichever id the next cycle names, it is about the same folders.
        await cycleOf([saved, 'nas', '/same', '/a']);
        expect(host.textContent).not.toContain('of-a');
        expect(host.textContent).not.toContain('refused in a');
    });

    // Sync Now syncs the pairs as the background does: with pairs, the main
    // configuration has no cycle left to settle what it reported.
    it.each(['conflicts', 'left for later', 'errors'])('shows nothing of a pair that is off, the one imported from the main configuration included: %s', async (what) => {
        const pairs = [
            { id: 'main', enabled: true, server_profile: 'nas', local_path: '/local', remote_path: '/remote' },
            { id: 'a', enabled: true, server_profile: 'nas', local_path: '/other', remote_path: '/a' },
        ];
        await mountSynced(pairs);
        await cycleOf([null, 'nas', '/local', '/remote'], what === 'conflicts' ? { conflicts: 1, conflict_paths: ['of-main'] }
            : what === 'errors' ? { errors: ['of-main: refused'] } : leftOut('of-main'));
        await cycleOf([null, 'nas', '/other', '/a']);
        expect(icon()).not.toContain('status-idle');
        pairs[0].enabled = false;
        await React.act(async () => mocks.closePairsEditor!());
        expect(icon()).toContain('status-idle');
        expect(host.textContent).not.toContain('of-main');
        pairs[0].enabled = true;
        await React.act(async () => mocks.closePairsEditor!());
        expect(icon(), 'turned on again before a cycle').not.toContain('status-idle');
    });

    it('drops what the main folder reported once it is another folder', async () => {
        await mountSynced([{ id: 'a', server_profile: 'nas', local_path: '/other', remote_path: '/a' }]);
        await cycleOf([null, 'nas', '/local', '/before'], leftOut('of-the-old-main'));
        await cycleOf([null, 'nas', '/other', '/a']);
        expect(host.textContent).not.toContain('of-the-old-main');
    });

    it('keeps the settings view mounted while the post-sync refresh is in flight', async () => {
        let resolveRefresh!: (v: unknown) => void;
        const refreshPromise = new Promise(res => { resolveRefresh = res; });
        await mount([]);
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'trigger_cloud_sync') return 'done';
            if (command === 'get_cloud_config') return refreshPromise;
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            return [];
        });
        const openSettings = () => React.act(async () => host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!.click());
        // Sync Now starts the deferred refresh, then settings open dirty
        // while it is still in flight.
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.includes('cloud.syncNow'))!.click());
        await React.act(async () => { await Promise.resolve(); });
        await openSettings();
        const remoteFolder = () => host.querySelector<HTMLInputElement>('input[placeholder="/cloud/"]');
        await React.act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(remoteFolder(), '/typed');
            remoteFolder()!.dispatchEvent(new Event('input', { bubbles: true }));
        });
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        // The timestamp refresh must not swap the settings view for the
        // full-panel loading view, whose backdrop would close unguarded.
        expect(remoteFolder()?.value).toBe('/typed');
        expect(host.textContent).not.toContain('common.loading');
        const backdrop = host.querySelector('[aria-label="cloud.dialogSettingsLabel"]')!;
        await React.act(async () => backdrop.dispatchEvent(new MouseEvent('click', { bubbles: true })));
        expect(remoteFolder()?.value).toBe('/typed');
        await React.act(async () => resolveRefresh({ enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [], last_sync: new Date().toISOString() }));
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        expect(remoteFolder()?.value).toBe('/typed');
    });

    it('disables the Settings entry while a Pause request is in flight', async () => {
        let resolvePause!: (v: unknown) => void;
        const pausePromise = new Promise(res => { resolvePause = res; });
        await mount([]);
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'pause_aerocloud') return pausePromise;
            if (command === 'get_cloud_config') return { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [] };
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            return [];
        });
        const settingsButton = () => host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!;
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.includes('cloud.pause'))!.click());
        expect(settingsButton().disabled).toBe(true);
        await React.act(async () => resolvePause({ enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [] }));
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        expect(settingsButton().disabled).toBe(false);
        await React.act(async () => settingsButton().click());
        expect(host.querySelector('input[placeholder="/cloud/"]')).toBeTruthy();
    });

    it('runs Pause, Resume and Disable one at a time, so a Disable after a Pause is applied', async () => {
        let resolvePause!: (v: unknown) => void;
        const pausePromise = new Promise(res => { resolvePause = res; });
        await mount([]);
        const disables: string[] = [];
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'pause_aerocloud') return pausePromise;
            if (command === 'disable_aerocloud') { disables.push(command); return null; }
            if (command === 'get_cloud_config') return { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [] };
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            return [];
        });
        const button = (label: string) => [...host.querySelectorAll<HTMLButtonElement>('button')].find(b => b.textContent?.trim() === label);
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.includes('cloud.pause'))!.click());
        // While Pause is in flight Disable waits: its button is disabled and
        // a click that reaches it anyway opens nothing.
        expect(button('cloud.disable')!.disabled).toBe(true);
        await React.act(async () => button('cloud.disable')!.click());
        expect(host.querySelector('[aria-label="cloud.disableConfirm"]')).toBeNull();
        await React.act(async () => resolvePause({ enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [], paused: true }));
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        // Then Disable runs, and its success is what the panel shows.
        expect(button('cloud.disable')!.disabled).toBe(false);
        await React.act(async () => button('cloud.disable')!.click());
        const confirmOverlay = host.querySelector('[aria-label="cloud.disableConfirm"]')!;
        await React.act(async () => [...confirmOverlay.querySelectorAll<HTMLButtonElement>('button')].find(b => b.textContent?.trim() === 'cloud.disable')!.click());
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        expect(disables).toEqual(['disable_aerocloud']);
        expect(host.textContent).not.toContain('/remote');
    });

    it('keeps the re-authorize entry from opening Settings while a Pause request is in flight', async () => {
        // The re-authorize banner is the second way into Settings: left open,
        // a Pause resolving later would replace the configuration under a draft.
        let resolvePause!: (v: unknown) => void;
        const pausePromise = new Promise(res => { resolvePause = res; });
        const paused = { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [] };
        await mount([]);
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'pause_aerocloud') return pausePromise;
            if (command === 'get_cloud_config') return paused;
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            return [];
        });
        await React.act(async () => mocks.listeners.get('cloud-reauth-required')!({ payload: { provider: 'gdrive', reason: 'expired', message: 'expired' } }));
        const reauthButton = () => [...host.querySelectorAll<HTMLButtonElement>('button')].find(b => b.textContent?.includes('cloud.reauthorize'))!;
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.includes('cloud.pause'))!.click());
        expect(reauthButton().disabled).toBe(true);
        await React.act(async () => reauthButton().click());
        expect(host.querySelector('input[placeholder="/cloud/"]')).toBeNull();
        await React.act(async () => resolvePause(paused));
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        expect(reauthButton().disabled).toBe(false);
        await React.act(async () => reauthButton().click());
        expect(host.querySelector('input[placeholder="/cloud/"]')).toBeTruthy();
    });

    it('keeps a post-sync refresh that lands after Disable from restoring the configuration', async () => {
        // The refresh read the configuration before Disable cleared it; its
        // late answer must not bring the disabled setup back to the dashboard.
        const before = { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [] };
        let resolveRefresh!: (v: unknown) => void;
        await mount([]);
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'trigger_cloud_sync') return 'done';
            if (command === 'get_cloud_config') return new Promise(res => { resolveRefresh = res; });
            if (command === 'disable_aerocloud') return null;
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            return [];
        });
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.includes('cloud.syncNow'))!.click());
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.includes('cloud.disable'))!.click());
        const confirm = host.querySelector('[aria-label="cloud.disableConfirm"]')!;
        await React.act(async () => [...confirm.querySelectorAll('button')].find(b => b.textContent?.trim() === 'cloud.disable')!.click());
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        expect(host.querySelector('[data-testid="setup-complete"]')).toBeTruthy();
        await React.act(async () => resolveRefresh(before));
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        expect(host.querySelector('[data-testid="setup-complete"]')).toBeTruthy();
        expect([...host.querySelectorAll('button')].some(b => b.textContent?.includes('cloud.syncNow'))).toBe(false);
    });

    const ENABLED = { enabled: true, sync_direction: 'local_to_remote', update_only: true, local_folder: '/local', remote_folder: '/remote', exclude_patterns: [], excluded_folders: [] };
    const panelButton = (label: string) => [...host.querySelectorAll<HTMLButtonElement>('button')].find(b => b.textContent?.trim() === label || b.title === label);
    const confirmDisable = async () => {
        await React.act(async () => panelButton('cloud.disable')!.click());
        const overlay = host.querySelector('[aria-label="cloud.disableConfirm"]')!;
        await React.act(async () => [...overlay.querySelectorAll<HTMLButtonElement>('button')].find(b => b.textContent?.trim() === 'cloud.disable')!.click());
    };
    const render = (isOpen = true) => React.act(async () => root!.render(<CloudPanel isOpen={isOpen} onClose={vi.fn()} />));

    it('sends no Sync Now for a configuration replaced while the background sync starts', async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        let releaseStart!: () => void;
        mocks.startBackgroundSync = () => new Promise<void>(resolve => { releaseStart = resolve; });
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'get_cloud_config') return ENABLED;
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            if (command === 'get_cloud_open_items') return [];
            if (command === 'disable_aerocloud') return null;
            return 'done';
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await render();
        await React.act(async () => panelButton('cloud.syncNow')!.click());
        // Disable lands while the worker is still starting: the sync command
        // takes no configuration and would run for whatever is saved by then.
        await confirmDisable();
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        expect(host.querySelector('[data-testid="setup-complete"]')).toBeTruthy();
        await React.act(async () => releaseStart());
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        expect(mocks.invoke.mock.calls.map(([command]) => command)).not.toContain('trigger_cloud_sync');
    });

    it('writes no schedule, and closes no settings, for a configuration replaced while the schedule is read', async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        let disk: Record<string, unknown> = { ...ENABLED, sync_interval_secs: 600 };
        let releaseSchedule!: (schedule: unknown) => void;
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'get_cloud_config') return disk;
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            if (command === 'save_cloud_config_cmd') return null;
            if (command === 'get_sync_schedule_cmd') return new Promise(resolve => { releaseSchedule = resolve; });
            return command === 'get_cloud_open_items' ? [] : null;
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await render();
        await React.act(async () => panelButton('common.settings')!.click());
        await React.act(async () => [...host.querySelectorAll('button')].find(b => b.textContent?.includes('common.save'))!.click());
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        expect(mocks.invoke.mock.calls.map(([command]) => command)).toContain('get_sync_schedule_cmd');
        // While the schedule is read the panel is closed and reopened, and the
        // file names another account: the reopen installs it, and the user
        // opens its settings.
        disk = { ...ENABLED, local_folder: '/elsewhere', remote_folder: '/other', sync_interval_secs: 3600 };
        await render(false);
        await render(true);
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        expect(host.textContent).toContain('/other');
        await React.act(async () => panelButton('common.settings')!.click());
        expect(host.querySelector('input[placeholder="/cloud/"]')).toBeTruthy();
        await React.act(async () => releaseSchedule({ enabled: true, interval_secs: 3600 }));
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        // The shared schedule keeps the newer configuration's interval, and
        // the newer configuration's settings stay open.
        expect(mocks.invoke.mock.calls.map(([command]) => command)).not.toContain('save_sync_schedule_cmd');
        expect(host.querySelector('input[placeholder="/cloud/"]')).toBeTruthy();
    });

    it.each(['the load first', 'Disable first'])('keeps a Disable from being undone by a configuration load, with %s', async order => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        let releaseDisable!: () => void;
        let releaseLoad: ((config: unknown) => void) | null = null;
        let reads = 0;
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'get_cloud_config') {
                reads += 1;
                if (reads === 1) return ENABLED;
                return new Promise(resolve => { releaseLoad = resolve; });
            }
            if (command === 'disable_aerocloud') return new Promise<void>(resolve => { releaseDisable = resolve; });
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            return [];
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await render();
        await confirmDisable();
        // Manage pairs waits for Disable, as Settings does; an editor that
        // closes anyway starts no load over it.
        const managePairsDisabled = panelButton('cloud.managePairs')!.disabled;
        await React.act(async () => mocks.closePairsEditor!());
        const land = async () => { if (releaseLoad) await React.act(async () => releaseLoad!(ENABLED)); };
        if (order === 'the load first') await land();
        await React.act(async () => releaseDisable());
        if (order === 'Disable first') await land();
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        // The disabled setup is not shown as enabled: the wizard is up, with no Sync Now.
        expect(host.querySelector('[data-testid="setup-complete"]')).toBeTruthy();
        expect(panelButton('cloud.syncNow')).toBeUndefined();
        expect(managePairsDisabled).toBe(true);
    });

    // A refused Disable leaves AeroCloud on, and the app starts its worker again:
    // the status that sends must not take the reason away.
    it.each(['idle', 'paused'])('says why Disable was refused and keeps the setup it did not end (%s)', async (type) => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        let refuse = true;
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'get_cloud_config') return ENABLED;
            if (command === 'disable_aerocloud') { if (refuse) throw 'pairs file busy'; return null; }
            if (command === 'get_cloud_status') return { type };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            return [];
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await render();
        const settle = () => React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        const said = () => [...host.querySelectorAll('[role="alert"]')].map(e => e.textContent).filter(text => text?.includes('pairs file busy'));
        await confirmDisable();
        await settle();
        expect(said()).toEqual(['cloud.disable: pairs file busy']);
        for (const payload of [{ type: 'syncing' }, { type }]) await React.act(async () => mocks.listeners.get('cloud_status_change')!({ payload }));
        expect(said()).toHaveLength(1);
        expect(host.querySelector('[data-testid="setup-complete"]')).toBeNull();
        expect(host.textContent).toContain('/remote');
        expect(panelButton(type === 'paused' ? 'cloud.resume' : 'cloud.pause')!.disabled).toBe(false);
        // Asked again and granted, it says nothing any more.
        refuse = false;
        await confirmDisable();
        await settle();
        expect(host.querySelector('[data-testid="setup-complete"]')).toBeTruthy();
        expect(said()).toEqual([]);
    });

    // The cycle that failed leaves the worker on, and the next one would fail
    // the same way: Pause is what stops it, short of Disable. A cycle still
    // running reads the pause from the file and ends on `paused`.
    it('pauses after a cycle that ended with errors, and resumes', async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const asked: string[] = [];
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'get_cloud_config') return ENABLED;
            if (command === 'pause_aerocloud' || command === 'resume_aerocloud') { asked.push(command); return { ...ENABLED, paused: command === 'pause_aerocloud' }; }
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            return [];
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await render();
        const says = (payload: unknown) => React.act(async () => mocks.listeners.get('cloud_status_change')!({ payload }));
        const press = (label: string) => React.act(async () => panelButton(label)!.click());
        await says({ type: 'error', message: '3 errors during sync' });
        expect(panelButton('cloud.pause')!.disabled).toBe(false);
        await press('cloud.pause');
        expect(panelButton('cloud.resume')!.disabled).toBe(false);
        expect(host.textContent).not.toContain('3 errors during sync');
        await says({ type: 'paused' });
        expect(panelButton('cloud.pause')).toBeUndefined();
        await press('cloud.resume');
        expect(asked).toEqual(['pause_aerocloud', 'resume_aerocloud']);
        expect(panelButton('cloud.pause')!.disabled).toBe(false);
    });

    it('says why Resume was refused, and stays paused until one is granted', async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const waiting = { ...ENABLED, paused: true };
        let refuse = true;
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'get_cloud_config') return waiting;
            if (command === 'resume_aerocloud') { if (refuse) throw 'could not confirm which account'; return { ...waiting, paused: false }; }
            if (command === 'get_cloud_status') return { type: 'paused' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            return [];
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await render();
        const resume = () => React.act(async () => { panelButton('cloud.resume')!.click(); await Promise.resolve(); await Promise.resolve(); });
        const said = () => [...host.querySelectorAll('[role="alert"]')].map(e => e.textContent).filter(text => text?.includes('which account'));
        await resume();
        expect(said()).toEqual(['cloud.resume: could not confirm which account']);
        expect(panelButton('cloud.resume')!.disabled).toBe(false);
        refuse = false;
        await resume();
        expect(said()).toEqual([]);
        expect(panelButton('cloud.pause')).toBeTruthy();
    });

    // The folders of this account sync again, one of another account waits on:
    // the panel says so, and Resume can be used again.
    it('stays paused when Resume leaves a folder waiting for its account', async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const paused = { ...ENABLED, paused: true };
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'get_cloud_config') return paused;
            if (command === 'resume_aerocloud') return { ...paused, waits_for_account: true };
            if (command === 'get_cloud_status') return { type: 'paused' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            return [];
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await render();
        const before = host.textContent;
        await React.act(async () => { panelButton('cloud.resume')!.click(); await Promise.resolve(); await Promise.resolve(); });
        expect(mocks.invoke.mock.calls.map(([command]) => command)).toContain('resume_aerocloud');
        expect(panelButton('cloud.resume')!.disabled).toBe(false);
        expect(host.textContent).toBe(before);
    });

    it('drops the reason of a refused Disable with the setup it was about', async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        let disk = ENABLED;
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'get_cloud_config') return disk;
            if (command === 'disable_aerocloud') throw 'pairs file busy';
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            return [];
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        const settle = () => React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        await render();
        await confirmDisable();
        await settle();
        const reopen = async () => { await render(false); await render(); await settle(); };
        await reopen();
        expect(host.textContent).toContain('pairs file busy');
        // Another setup, made elsewhere: the panel takes it when it opens.
        disk = { ...ENABLED, local_folder: '/elsewhere', remote_folder: '/other' };
        await reopen();
        expect(host.textContent).toContain('/other');
        expect(host.textContent).not.toContain('pairs file busy');
    });

    it.each(['while it runs', 'after it completed'])('drops a refresh that began before Disable and lands %s', async (when) => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        let releaseDisable!: () => void;
        let releaseRefresh!: (config: unknown) => void;
        let reads = 0;
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'get_cloud_config') {
                reads += 1;
                if (reads === 1) return ENABLED;
                return new Promise(resolve => { releaseRefresh = resolve; });
            }
            if (command === 'trigger_cloud_sync') return 'done';
            if (command === 'disable_aerocloud') return new Promise<void>(resolve => { releaseDisable = resolve; });
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            return [];
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await render();
        // Sync Now's refresh reads the file, then Disable starts.
        await React.act(async () => panelButton('cloud.syncNow')!.click());
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        expect(reads).toBe(2);
        await confirmDisable();
        // The refresh lands first, with a file that names another account:
        // applied, it would replace the configuration and drop Disable's reply.
        const landRefresh = () => React.act(async () => releaseRefresh({ ...ENABLED, local_folder: '/elsewhere', remote_folder: '/other' }));
        const finishDisable = async () => {
            await React.act(async () => releaseDisable());
            await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        };
        if (when === 'while it runs') { await landRefresh(); await finishDisable(); } else { await finishDisable(); await landRefresh(); }
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); });
        expect(host.querySelector('[data-testid="setup-complete"]')).toBeTruthy();
        expect(host.textContent).not.toContain('/other');
    });

});

describe('the AeroCloud identity the app offers the badges and the share link for', () => {
    type Identity = ReturnType<typeof useCloudSync>;
    let seen: Identity | null = null;
    let locked = true;
    const Probe = () => {
        seen = useCloudSync({
            activityLog: { log: vi.fn(), updateEntry: vi.fn() } as never,
            humanLog: { logRaw: vi.fn() } as never,
            t: (key: string) => key,
            checkForUpdate: vi.fn(),
            isAppLocked: locked,
            windowLocked: locked,
            account: null,
        });
        return null;
    };
    const mountProbe = async (read: () => unknown) => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        mocks.invoke.mockImplementation(async (command: string) => command === 'get_cloud_config' ? read() : null);
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<Probe />));
    };
    const status = (value: string) => React.act(async () => mocks.listeners.get('cloud-sync-status')!({ payload: { status: value, message: '' } }));
    const settle = () => React.act(async () => { await Promise.resolve(); await Promise.resolve(); await Promise.resolve(); });

    it('brings the profile and folders back when a setup follows a disable', async () => {
        let disk: unknown = { enabled: true, server_profile_id: 'srv_a', local_folder: '/a', remote_folder: '/ra' };
        await mountProbe(() => disk);
        expect(seen!.cloudProfileId).toBe('srv_a');
        await status('disabled');
        expect(seen!.cloudProfileId).toBeNull();
        // The setup reports AeroCloud active: the new identity is read.
        disk = { enabled: true, server_profile_id: 'srv_b', local_folder: '/b', remote_folder: '/rb' };
        await status('active');
        await settle();
        expect(seen!.cloudProfileId).toBe('srv_b');
        expect(seen!.cloudLocalFolder).toBe('/b');
        expect(seen!.cloudRemoteFolder).toBe('/rb');
    });

    it.each([
        ['waits for its account: it shows paused and the worker runs', true, 1],
        ['was paused by the user: it shows paused and stays stopped', false, 0],
    ])('starts no worker only when AeroCloud %s', async (_name, waits, starts) => {
        locked = false;
        try {
            await mountProbe(() => ({ enabled: true, paused: true, waits_for_account: waits, server_profile_id: 'srv_a', local_folder: '/a' }));
            await settle();
            expect(seen!.isCloudPaused).toBe(true);
            expect(mocks.invoke.mock.calls.filter(([command]) => command === 'start_background_sync')).toHaveLength(starts);
        } finally {
            locked = true;
        }
    });

    it('tells a refused plain-HTTP sign-in once, and again only after a cycle without it', async () => {
        locked = false;
        const told: { important?: boolean; action?: { onClick: () => void } }[] = [];
        const onToast = (event: Event) => { told.push((event as CustomEvent).detail); };
        window.addEventListener('aeroftp-toast', onToast);
        try {
            await mountProbe(() => ({ enabled: true, server_profile_id: 'srv_a', local_folder: '/a' }));
            await settle();
            const cycle = (errors: string[], of: object = {}) => React.act(async () => mocks.listeners.get('cloud_sync_complete')!({ payload: {
                errors, uploaded: 0, downloaded: 0, skipped: 0, deleted: 0, conflicts: 0, skipped_details: [], account: null, ...of,
            } }));
            const refusal = 'failed to connect provider: Invalid configuration: The Swift sign-in address keystone.lan uses plain HTTP: allowCleartextAuth';
            await cycle([refusal]);
            await cycle([refusal]);
            expect(told).toHaveLength(1);
            // Shown whatever the toast setting is: the sync stands still.
            expect(told[0].important).toBe(true);
            await React.act(async () => told[0].action!.onClick());
            expect(seen!.showCloudPanel).toBe(true);
            // Another pair that went well, or the cycle of another account, changes nothing.
            await cycle([], { review_scope: '[null,"nas","/b","/rb"]' });
            await cycle([], { account: 2 });
            await cycle([refusal]);
            await cycle([refusal.replace('keystone.lan', 'of-another-account.lan')], { account: 2 });
            expect(told).toHaveLength(1);
            await cycle([]);
            await cycle([refusal]);
            expect(told).toHaveLength(2);
        } finally {
            window.removeEventListener('aeroftp-toast', onToast);
            locked = true;
        }
    });

    it('records what is told behind the lock screen only once the account is back', async () => {
        const backup = { originalPath: '/a/x', backupPath: '/a/x.bak' };
        let who: number | null = 1;
        const logs: string[] = [];
        const Locked = () => {
            const log = React.useRef({ entries: [], updateEntry: vi.fn(), log: (...args: unknown[]) => { logs.push(JSON.stringify(args)); return 'id'; } });
            useCloudSync({
                activityLog: log.current as never, humanLog: { logRaw: vi.fn() } as never, t: (key: string) => key,
                checkForUpdate: vi.fn(), isAppLocked: locked, windowLocked: locked, account: who,
            });
            return null;
        };
        const show = () => React.act(async () => root!.render(<Locked />));
        const tell = () => React.act(async () => mocks.listeners.get('cloud-sync-recovery-backup')!({ payload: { preservedBackups: [backup], account: 1 } }));
        await mountProbe(() => null);
        let active = 1;
        mocks.invoke.mockImplementation(async (command: string, args?: { account: number }) =>
            command === 'list_pending_cloud_recovery_backup_notices' && args!.account === active ? [] : null);
        // The window unlocks first, and learns which account came in after.
        const unlockAs = async (id: number) => {
            active = id; locked = false; await show(); await settle();
            who = id; await show(); await settle();
        };
        try {
            await show();
            await tell();
            expect(logs).toEqual([]);
            await unlockAs(2);
            expect(logs).toEqual([]);
            locked = true; await show();
            await unlockAs(1);
            expect(logs).toHaveLength(1);
        } finally {
            locked = true;
        }
    });

    it('tells a kept file only to the account whose cycle it was, whatever the window knows yet', async () => {
        const kept = (name: string) => ({ originalPath: `/${name}`, backupPath: `/${name}.bak` });
        let active = 1;
        let who: number | null = 1;
        // The first account has filled the rows a window gives to notices.
        const pending: Record<number, unknown[]> = { 1: Array.from({ length: 200 }, (_, i) => kept(`old${i}`)), 2: [] };
        const logs: string[] = [];
        const Window = () => {
            const log = React.useRef({ entries: [], updateEntry: vi.fn(), log: (...args: unknown[]) => { logs.push(JSON.stringify(args)); return `id${logs.length}`; } });
            useCloudSync({
                activityLog: log.current as never, humanLog: { logRaw: vi.fn() } as never, t: (key: string) => key,
                checkForUpdate: vi.fn(), isAppLocked: false, windowLocked: false, account: who,
            });
            return null;
        };
        const show = async () => { await React.act(async () => root!.render(<Window />)); await settle(); };
        const send = (event: string, payload: unknown) => React.act(async () => mocks.listeners.get(event)!({ payload }));
        await mountProbe(() => null);
        mocks.invoke.mockImplementation(async (command: string, args?: { account: number }) =>
            command !== 'list_pending_cloud_recovery_backup_notices' ? null : args!.account === active ? pending[active] : null);
        await show();
        expect(logs.filter(line => line.includes('/old'))).toHaveLength(200);
        // The backend is on the second account, the window not yet.
        active = 2;
        await send('cloud-sync-recovery-backup', { preservedBackups: [kept('two')], account: 2 });
        await send('cloud_sync_complete', {
            errors: [], uploaded: 1, downloaded: 0, skipped: 0, deleted: 0, conflicts: 0, skipped_details: [],
            file_details: [{ path: 'two.txt', direction: 'upload', size: 1 }], preserved_backups: [kept('two')], account: 2,
        });
        // How many files moved is said to anyone, their names are not.
        expect(logs.join()).not.toContain('two');
        pending[2] = [kept('two')];
        who = 2; await show();
        expect(logs.filter(line => line.includes('/two'))).toHaveLength(1);
        // One of the first account that ended late is not for the second.
        await send('cloud-sync-recovery-backup', { preservedBackups: [kept('one')], account: 1 });
        expect(logs.join()).not.toContain('/one');
    });

    it('keeps a disable from being undone by a read that started before it', async () => {
        let release!: (config: unknown) => void;
        let deferred = false;
        await mountProbe(() => deferred ? new Promise(resolve => { release = resolve; }) : { enabled: true, server_profile_id: 'srv_a', local_folder: '/a' });
        deferred = true;
        await status('active');
        await status('disabled');
        await React.act(async () => release({ enabled: true, server_profile_id: 'srv_a', local_folder: '/a' }));
        await settle();
        expect(seen!.cloudProfileId).toBeNull();
        expect(seen!.isCloudActive).toBe(false);
    });

    it('resolves a config that names its profile only with the AeroCloud tab rule, and keeps an id it carries', async () => {
        mocks.profiles = async () => [{ id: 'srv_x', name: 'other' }, { id: 'srv_a', name: 'nas' }, { id: 'srv_b', name: 'nas' }, { id: 'nas-id', name: 'third' }];
        const identity = async (config: unknown) => {
            await mountProbe(() => config);
            await settle();
            const id = seen!.cloudProfileId;
            await React.act(async () => root!.unmount()); host.remove(); root = undefined;
            return id;
        };
        // By exact name, the first of two homonyms, as the tab and the backend select it.
        expect(await identity({ enabled: true, server_profile: 'nas', local_folder: '/a' })).toBe('srv_a');
        // A name no profile has, read as an id.
        expect(await identity({ enabled: true, server_profile: 'nas-id', local_folder: '/a' })).toBe('nas-id');
        expect(await identity({ enabled: true, server_profile: 'gone', local_folder: '/a' })).toBeNull();
        // An id the config carries is kept as saved, without a lookup.
        expect(await identity({ enabled: true, server_profile_id: 'srv_b', server_profile: 'nas', local_folder: '/a' })).toBe('srv_b');
    });
});

describe('the AeroCloud identity is set by one function per source', () => {
    type Identity = ReturnType<typeof useCloudSync>;
    let seen: Identity | null = null;
    const Probe = () => {
        seen = useCloudSync({
            activityLog: { log: vi.fn(), updateEntry: vi.fn() } as never,
            humanLog: { logRaw: vi.fn() } as never,
            t: (key: string) => key,
            checkForUpdate: vi.fn(),
            isAppLocked: true,
            windowLocked: true,
            account: null,
        });
        return null;
    };
    const reads: ((config: unknown) => void)[] = [];
    const refusals: ((error: unknown) => void)[] = [];
    const mountProbe = async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        reads.length = 0;
        refusals.length = 0;
        mocks.invoke.mockImplementation((command: string) => command === 'get_cloud_config' ? new Promise((resolve, reject) => { reads.push(resolve); refusals.push(reject); }) : Promise.resolve(null));
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<Probe />));
    };
    const answer = (index: number, config: unknown) => React.act(async () => { reads[index](config); await Promise.resolve(); await Promise.resolve(); });
    const status = (value: string) => React.act(async () => mocks.listeners.get('cloud-sync-status')!({ payload: { status: value, message: '' } }));
    const at = (folder: string, more: Record<string, unknown> = {}) => ({ enabled: true, server_profile_id: 'srv_a', local_folder: '/l', remote_folder: folder, ...more });

    it('reads the remote list again after a cycle only while a server is open, and the local folder always', async () => {
        const refreshRemote = vi.fn();
        const refreshLocal = vi.fn();
        const Panels = ({ isConnected }: { isConnected: boolean }) => {
            useCloudSync({
                activityLog: { log: vi.fn(), updateEntry: vi.fn() } as never,
                humanLog: { logRaw: vi.fn() } as never,
                t: (key: string) => key,
                checkForUpdate: vi.fn(),
                isAppLocked: true,
                windowLocked: true,
                account: null,
                filePanels: { isConnected, refreshRemote, refreshLocal },
            });
            return null;
        };
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        mocks.invoke.mockResolvedValue(null);
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        const server = (isConnected: boolean) => React.act(async () => root!.render(<Panels isConnected={isConnected} />));
        await server(false);
        // The listener of the mount: it must not keep the connection of that moment.
        const ended = mocks.listeners.get('cloud_sync_complete')!;
        const cycle = async () => {
            await React.act(async () => ended({ payload: { errors: [], uploaded: 0, downloaded: 1, skipped: 0, deleted: 0, conflicts: 0 } }));
            return [refreshRemote.mock.calls.length, refreshLocal.mock.calls.length];
        };
        expect(await cycle()).toEqual([0, 1]);
        await server(true);
        expect(await cycle()).toEqual([1, 2]);
        await server(false);
        expect(await cycle()).toEqual([1, 3]);
    });

    it('says in the activity history how much a cycle left out', async () => {
        const log = vi.fn();
        const History = () => {
            useCloudSync({
                activityLog: { log, updateEntry: vi.fn() } as never,
                humanLog: { logRaw: vi.fn() } as never,
                t: (key: string, args?: Record<string, unknown>) => `${key} ${Object.values(args ?? {}).join(' ')}`,
                checkForUpdate: vi.fn(),
                isAppLocked: true,
                windowLocked: true,
                account: null,
            });
            return null;
        };
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        mocks.invoke.mockResolvedValue(null);
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<History />));
        const cycle = async (skipped_details: unknown[]) => {
            log.mockClear();
            await React.act(async () => mocks.listeners.get('cloud_sync_complete')!({ payload: { uploaded: 1, downloaded: 0, errors: [], skipped_details } }));
            return log.mock.calls[0][1];
        };
        expect(await cycle([{ left_out: false }])).toBe('cloud.syncComplete 1 0');
        expect(await cycle([{ left_out: true }, { left_out: true }])).toBe('cloud.syncComplete 1 0. syncPanel.leftOut 2');
        expect(await cycle([{ deferred: true }])).toBe('cloud.syncComplete 1 0. syncPanel.reportSkipped : 1');
    });

    it('writes the settings baseline and its ref in one call, at every write', () => {
        // The post-sync refresh reads the ref after an await: a baseline
        // written without it would leave a reply handled before the commit
        // reading the previous folder.
        expect(panelSource.match(/setSettingsBaseline\(/gu)).toHaveLength(1);
        expect(panelSource).toContain('settingsBaselineRef.current = value;\n        setSettingsBaseline(value);');
        expect(panelSource.match(/\bsetBaseline\(/gu)!.length).toBeGreaterThanOrEqual(6);
        expect(panelSource).not.toMatch(/settingsBaselineRef\.current = settingsBaseline/u);
    });

    it('sets the derived fields only in its apply functions', () => {
        const DERIVED = ['setIsCloudActive', 'setIsCloudPaused', 'setCloudServerName', 'setCloudLastSync', 'setCloudLocalFolder', 'setCloudRemoteFolder', 'setCloudProfileId', 'setCloudPublicUrlBase', 'setCloudProtocolType'];
        let rest = cloudSyncSource.replace(/^\s*const \[\w+, set\w+\] = useState.*$/gmu, '');
        for (const name of ['applyConfigRead', 'applyNoConfig', 'applyStatusEvent', 'adoptOpenedCloudFolder']) {
            const start = rest.indexOf(`  const ${name} = (`);
            expect(start, name).toBeGreaterThanOrEqual(0);
            const end = rest.indexOf('\n  };\n', start);
            const body = rest.slice(start, end);
            if (name === 'applyConfigRead' || name === 'applyNoConfig') {
                for (const setter of DERIVED) expect(body, `${name} sets ${setter}`).toContain(`${setter}(`);
            }
            rest = rest.slice(0, start) + rest.slice(end);
        }
        for (const setter of DERIVED) expect(rest, setter).not.toContain(`${setter}(`);
        expect(cloudSyncSource).not.toMatch(/^\s*set(IsCloud|Cloud)\w+,$/mu);
    });

    it('says a pause is still stopping until the running transfers end', async () => {
        await mountProbe();
        await answer(0, at('/r'));
        const event = (payload: Record<string, unknown>) => React.act(async () => mocks.listeners.get('cloud-sync-status')!({ payload: { message: '', ...payload } }));
        await event({ status: 'paused', finishing: true });
        expect([seen!.isCloudPaused, seen!.cloudStopping]).toEqual([true, true]);
        // The end repeats the status, also right after it.
        await event({ status: 'paused' });
        expect([seen!.isCloudPaused, seen!.cloudStopping]).toEqual([true, false]);
        await event({ status: 'disabled', finishing: true });
        expect([seen!.isCloudActive, seen!.cloudStopping]).toEqual([false, true]);
        await event({ status: 'active' });
        expect(seen!.cloudStopping).toBe(false);
    });

    it('drops a read that started before a pause', async () => {
        await mountProbe();
        await answer(0, at('/r'));
        await status('active');
        await status('paused');
        expect(seen!.isCloudPaused).toBe(true);
        await answer(1, at('/r', { paused: false }));
        expect(seen!.isCloudPaused).toBe(true);
        await answer(2, at('/r', { paused: true }));
        expect(seen!.isCloudPaused).toBe(true);
    });

    it('applies a read by name with the profile it selects, never the previous id with the new folders', async () => {
        let lookup!: (profiles: unknown[]) => void;
        mocks.profiles = () => new Promise(resolve => { lookup = resolve; });
        await mountProbe();
        await answer(0, at('/old'));
        await status('active');
        await answer(1, { enabled: true, server_profile: 'nas', local_folder: '/l', remote_folder: '/new' });
        expect([seen!.cloudProfileId, seen!.cloudRemoteFolder]).toEqual(['srv_a', '/old']);
        await React.act(async () => { lookup([{ id: 'srv_b', name: 'nas' }]); await Promise.resolve(); await Promise.resolve(); });
        expect([seen!.cloudProfileId, seen!.cloudRemoteFolder]).toEqual(['srv_b', '/new']);
    });

    it('clears a field the newer read does not carry', async () => {
        await mountProbe();
        await answer(0, at('/r', { public_url_base: 'https://share.example/', last_sync: '2026-11-14T00:00:00Z', cloud_name: 'Mine' }));
        expect(seen!.cloudPublicUrlBase).toBe('https://share.example/');
        await status('active');
        await answer(1, at('/r', { public_url_base: null, server_profile: 'nas' }));
        expect(seen!.cloudPublicUrlBase).toBe('');
        expect(seen!.cloudServerName).toBe('nas');
    });

    it('reads the file again after a settings save, and drops a read from before it', async () => {
        await mountProbe();
        await answer(0, at('/r'));
        await status('active');
        mocks.invoke.mockImplementation((command: string) => command === 'get_cloud_config'
            ? new Promise(resolve => { reads.push(resolve); })
            : Promise.resolve(command === 'save_cloud_config_cmd' ? at('/saved') : null));
        const { saveCloudSettings } = await import('../hooks/useCloudSync');
        await React.act(async () => { await saveCloudSettings(at('/saved'), at('/r')); });
        await answer(2, at('/saved'));
        await answer(1, at('/r'));
        expect(seen!.cloudRemoteFolder).toBe('/saved');
    });

    it('adopts the folder an AeroCloud open listed, then reads the file again', async () => {
        await mountProbe();
        await answer(0, at('~/docs'));
        await React.act(async () => seen!.adoptOpenedCloudFolder({ remoteFolder: '/home/u/docs', savedFolder: '~/docs', localFolder: '/l', profileId: 'srv_a' }));
        expect(seen!.cloudRemoteFolder).toBe('/home/u/docs');
        expect(reads.length).toBe(2);
        await answer(1, at('/home/u/docs'));
        expect(seen!.cloudRemoteFolder).toBe('/home/u/docs');
    });

    it('never shows what the read applied before said about another opened target', async () => {
        await mountProbe();
        const readA = at('/home/u/docs', { public_url_base: 'https://a.example/', last_sync: '2026-11-14T00:00:00Z', cloud_name: 'A', paused: true, protocol_type: 'sftp' });
        await answer(0, readA);
        expect(seen!.cloudPublicUrlBase).toBe('https://a.example/');
        // The same target keeps them while the reread is pending.
        await React.act(async () => seen!.adoptOpenedCloudFolder({ remoteFolder: '/home/u/docs', savedFolder: '/home/u/docs', localFolder: '/l', profileId: 'srv_a' }));
        const ofA = () => [seen!.cloudPublicUrlBase, seen!.cloudLastSync, seen!.cloudServerName, seen!.isCloudPaused, seen!.cloudProtocolType];
        expect(ofA()).toEqual(['https://a.example/', '2026-11-14T00:00:00Z', 'A', true, 'sftp']);
        for (const [what, opened] of [
            ['another profile', { remoteFolder: '/b', savedFolder: '/b', localFolder: '/l', profileId: 'srv_b' }],
            ['another saved folder', { remoteFolder: '/b', savedFolder: '/b', localFolder: '/l', profileId: 'srv_a' }],
            ['another local folder', { remoteFolder: '/home/u/docs', savedFolder: '/home/u/docs', localFolder: '/m', profileId: 'srv_a' }],
        ] as const) {
            await answer(reads.length - 1, readA);
            expect(seen!.cloudPublicUrlBase, `${what}: A applied again`).toBe('https://a.example/');
            await React.act(async () => seen!.adoptOpenedCloudFolder(opened));
            // The reread is still pending: nothing of A's read is shown with B.
            expect([seen!.cloudProfileId, ...ofA()], what).toEqual([opened.profileId, '', null, '', false, 'ftp']);
        }
    });

    it('keeps what the read applied before cleared when the reread for another opened target fails', async () => {
        await mountProbe();
        await answer(0, at('/home/u/docs', { public_url_base: 'https://a.example/', cloud_name: 'A' }));
        expect(seen!.cloudPublicUrlBase).toBe('https://a.example/');
        await React.act(async () => seen!.adoptOpenedCloudFolder({ remoteFolder: '/b', savedFolder: '/b', localFolder: '/l', profileId: 'srv_b' }));
        expect(reads.length).toBe(2);
        const logged = vi.spyOn(console, 'error').mockImplementation(() => {});
        await React.act(async () => { refusals[1](new Error('Failed to read cloud config')); await Promise.resolve(); await Promise.resolve(); });
        logged.mockRestore();
        // B's folder stays, and nothing of A's read comes back with it.
        expect([seen!.cloudProfileId, seen!.cloudRemoteFolder, seen!.cloudPublicUrlBase, seen!.cloudServerName]).toEqual(['srv_b', '/b', '', '']);
    });

    it('keeps the name the server listed while the file still names the folder that was opened', async () => {
        await mountProbe();
        await answer(0, at('/home/u/docs'));
        const open = () => React.act(async () => seen!.adoptOpenedCloudFolder({ remoteFolder: '/usr/home/u/docs', savedFolder: '/home/u/docs', localFolder: '/l', profileId: 'srv_a' }));
        // A status event reads the file again; two in a row of the same
        // kind are one event to the listener, so they alternate.
        let last = 'idle';
        const reread = () => status(last = last === 'idle' ? 'active' : 'idle');
        await open();
        await answer(1, at('/home/u/docs'));
        expect(seen!.cloudRemoteFolder, 'the same saved target').toBe('/usr/home/u/docs');
        await reread();
        await answer(2, at('/home/u/docs'));
        expect(seen!.cloudRemoteFolder, 'a later read of it').toBe('/usr/home/u/docs');
        // Anything else the file names drops the listed name.
        const others: [string, Record<string, unknown>][] = [
            ['another folder', at('/home/u/other')],
            ['another local folder', at('/home/u/docs', { local_folder: '/m' })],
            ['another profile', at('/home/u/docs', { server_profile_id: 'srv_b' })],
            ['disabled', at('/home/u/docs', { enabled: false })],
        ];
        for (const [what, config] of others) {
            await open();
            await answer(reads.length - 1, config);
            expect(seen!.cloudRemoteFolder, what).toBe('/home/u/' + (what === 'another folder' ? 'other' : 'docs'));
            await reread();
            await answer(reads.length - 1, at('/home/u/docs'));
            expect(seen!.cloudRemoteFolder, `${what}, then the opened folder again`).toBe('/home/u/docs');
        }
    });
});

describe('every reply applied belongs to the operation that asked', () => {
    // One rule for the AeroCloud panel, its pairs editor, the app's AeroCloud
    // identity and the AeroCloud tab's open: every await whose result is
    // followed by a state write or a command with an effect checks, between
    // the two, the token the operation took before it awaited (the panel's
    // read sequence and configuration identity, the editor's opening, the
    // hook's read sequence, the open's phase and owner). Each await is listed
    // in source order with its check, or with the reason it needs none; a new
    // await fails here until it is listed.
    type Row = [call: string, check: string] | [call: string, check: null, reason: string];
    const EFFECT = /\b(set[A-Z]\w*|replaceConfig|applyRemoteFileList|applyRemoteNavigation|updatePairField|onClose|runConnect|endCurrentConnection|connectToCloudServer|navigate)\(|\b(notify|toast|humanLog)\.\w+\(|\binvoke\b(<[^(]*>)?\(\s*'(?!get_)/u;
    const region = (source: string, from: string, to: string) => {
        const start = source.indexOf(from);
        const end = source.indexOf(to, start);
        expect(start, from).toBeGreaterThanOrEqual(0);
        expect(end, to).toBeGreaterThan(start);
        return source.slice(start, end);
    };
    const expectEveryAwaitGuarded = (name: string, source: string, rows: Row[]) => {
        const code = source.split('\n').filter(line => !/^\s*(\/\/|\*|\/\*)/u.test(line)).join('\n');
        const awaits = [...code.matchAll(/\bawait /gu)].map(match => match.index!);
        expect(awaits.length, `${name}: awaits listed`).toBe(rows.length);
        awaits.forEach((at, index) => {
            const [call, check, reason] = rows[index];
            const lineStart = code.lastIndexOf('\n', at) + 1;
            const callAt = code.indexOf(call, lineStart);
            expect(callAt >= lineStart && callAt <= at && at < callAt + call.length, `${name} #${index}: ${call}`).toBe(true);
            if (check === null) {
                expect(reason, `${name} #${index}: ${call}`).toBeTruthy();
                return;
            }
            const statementEnd = code.slice(at).search(/;\s/u) + at + 1;
            const after = code.slice(statementEnd);
            const effect = after.search(EFFECT);
            const guarded = after.indexOf(check);
            expect(guarded, `${name} #${index}: ${call}`).toBeGreaterThanOrEqual(0);
            expect(guarded < (effect < 0 ? Infinity : effect), `${name} #${index}: ${call} writes before ${check}`).toBe(true);
        });
    };
    const ASKED = 'if (asked !== configIdentity.current) return;';
    const OPENING = 'if (asked !== opening.current) return;';
    const PHASE = 'if (!ownsPhase()) return;';
    const TAB_ASKED = 'if (asked !== configOperation.current) return;';
    const PHASE_THROW = 'if (!ownsPhase()) throw new Error(AEROCLOUD_OPEN_SUPERSEDED);';

    it('CloudPanel', () => expectEveryAwaitGuarded('CloudPanel', panelSource, [
        ["cfg = await invoke<CloudConfig>('get_cloud_config');", 'if (superseded()) return;'],
        ["const pairs = await invoke<{ pairs: CloudPathPair[] }>('get_cloud_pairs_config')", 'if (disowned()) return;'],
        ["const sts = await invoke<CloudSyncStatus>('get_cloud_status');", 'if (disowned()) return;'],
        ["const stored = await invoke<[string, OpenItems][]>('get_cloud_open_items')", 'if (disowned()) return;'],
        ['await startBackgroundSync();', ASKED],
        ["const result = await invoke<string>('trigger_cloud_sync');", ASKED],
        // The runner's `finally` releases the latch and the pending count,
        // owed whoever owns the panel now.
        ['await command();', null, 'releases its own latch only'],
        ["const updated = await invoke<CloudConfig>('pause_aerocloud');", ASKED],
        ["const updated = await invoke<CloudConfig>('resume_aerocloud');", ASKED],
        ["await invoke('disable_aerocloud');", ASKED],
        ["await invoke('open_in_file_manager', { path: config.local_folder });", null, 'nothing follows but a log'],
        ["await invoke('update_excluded_folders', { excludedFolders: folders });", ASKED],
        ['const saved = await saveCloudSettings(config, settingsBaseline);', ASKED],
        ["const schedule = await invoke<Record<string, unknown>>('get_sync_schedule_cmd');", 'asked === configIdentity.current'],
        ["await invoke('save_sync_schedule_cmd', {", ASKED],
    ]));

    it('CloudPairsEditor', () => expectEveryAwaitGuarded('CloudPairsEditor', pairsEditorSource, [
        // The read's own failure handler checks the opening before it writes.
        ["const cfg = await invoke<CloudPairsConfig>('get_cloud_pairs_config')", 'active()'],
        ['const servers = await loadSavedServerProfiles()', 'if (!active()) return;'],
        ["const leg = await invoke<any>('get_cloud_config')", 'if (!active()) return;'],
        ["const stored = await invoke<CloudPairsConfig>('get_cloud_pairs_config').catch(", OPENING],
        ["const updated = await invoke<CloudPairsConfig>('add_cloud_pair', { pair: newPair });", OPENING],
        ["const updated = await invoke<CloudPairsConfig>('remove_cloud_pair', { pairId });", OPENING],
        ["const saved = await invoke<CloudPairsConfig>('save_cloud_pairs_config_cmd', {", OPENING],
        ['const selected = await pickFile(', OPENING],
        ["await invoke('save_cloud_pairs_config_cmd', {", OPENING],
        ["const updated = await invoke<CloudPairsConfig>('add_cloud_pair', { pair: imported });", OPENING],
    ]));

    it('useCloudSync', () => expectEveryAwaitGuarded('useCloudSync', cloudSyncSource, [
        ["const saved = await invoke<T | null>('save_cloud_config_cmd'", null, 'the shared save: it writes no state, and the reads it asks for take their own numbers'],
        ["const config = await invoke<CloudConfigRead>('get_cloud_config');", 'if (!owns()) return;'],
        ['const profiles = await loadSavedServerProfiles()', 'if (!owns()) return;'],
        // The tray reads the config as the gate of the command it sends next,
        // and writes none of the hook's state.
        ["const config = await invoke<{ enabled: boolean }>('get_cloud_config')", null, 'the gate read of a tray command'],
        ["const result = await invoke<string>('trigger_cloud_sync');", null, 'records the result in the activity log only'],
        ["await invoke('stop_background_sync');", null, 'logs only'],
        ["const config = await invoke<{ enabled: boolean; local_folder: string }>('get_cloud_config');", null, 'the gate read of the tray folder open'],
        ["await invoke('open_in_file_manager', { path: config.local_folder });", null, 'nothing follows'],
        ["await invoke('start_background_sync');", null, 'logs only'],
    ]));

    it('the AeroCloud settings tab', () => expectEveryAwaitGuarded('SettingsAeroCloudTab', settingsTabSource, [
        ['await work();', null, 'the operation it runs checks its own token'],
        ["const cfg = await invoke<CloudConfig | null>('get_cloud_config');", TAB_ASKED],
        ["const st = await invoke<CloudSyncStatus>('get_cloud_status')", null, 'the status shown, which no configuration reply replaces'],
        ['const updatedConfig = (await saveCloudSettings(', TAB_ASKED],
        ["const schedule = await invoke<Record<string, unknown>>('get_sync_schedule_cmd');", 'asked === configOperation.current'],
        ["await invoke('save_sync_schedule_cmd', {", TAB_ASKED],
        ["await invoke('trigger_cloud_sync');", null, 'the status read follows, nothing of the configuration'],
        ["const st = await invoke<CloudSyncStatus>('get_cloud_status')", TAB_ASKED],
        ['const result = await invoke<CloudConfig>(cmd);', TAB_ASKED],
        ["const result = await invoke<string>('install_shell_extension_cmd');", null, 'the shell integration, not the AeroCloud configuration'],
        ["const result = await invoke<string>('uninstall_shell_extension_cmd');", null, 'the shell integration, not the AeroCloud configuration'],
        ["const result = await invoke<string>('restart_file_manager_cmd');", null, 'the shell integration, not the AeroCloud configuration'],
    ]));

    it('the AeroCloud folder open', () => expectEveryAwaitGuarded('openAeroCloudFolder', region(liveConnectionSource, 'export async function openAeroCloudFolder', 'export const AEROCLOUD_OPEN_SUPERSEDED'), [
        ['const placed = await place(remoteFolder);', 'if (!ownsTheSession()) throw new Error(AEROCLOUD_OPEN_SUPERSEDED);'],
        ['const listed = await navigate(', 'if (!ownsTheSession()) throw new Error(AEROCLOUD_OPEN_SUPERSEDED);'],
    ]));

    it('the AeroCloud tab', () => expectEveryAwaitGuarded('handleCloudTabClick', region(appSource, 'const handleCloudTabClick = async', 'const changeRemoteDirectory = async'), [
        ['const cloudConfig = await invoke<{', PHASE],
        ['const savedServers = await loadSavedServerProfiles();', PHASE],
        ["cloudPassword = await invoke<string>('get_credential'", PHASE],
        ["const storedFilenKey = await invoke<string>('get_credential'", PHASE],
        // The teardown names the sessions it saw (their generations), so a
        // newer connect's survives a disconnect already dispatched.
        ["const providerGeneration = await invoke<number>('provider_connection_generation');", null, 'a read: the check follows both reads, before the first disconnect'],
        ["const ftpGeneration = await invoke<number>('ftp_connection_generation');", PHASE_THROW],
        ["try { await invoke('provider_disconnect', { expectedGeneration: providerGeneration }); }", PHASE_THROW],
        ["try { await invoke('disconnect_ftp', { expectedGeneration: ftpGeneration }); }", null, 'the teardown ends: its callers check right after it'],
        ['const accepted = await checkSftpHostKey(', PHASE_THROW],
        ['const consentedParams = await acceptCleartextSignIn(', PHASE_THROW],
        ['await endCurrentConnection();', PHASE_THROW],
        ["await runConnect('provider_connect', providerParams);", null, 'the connect ends: both callers check right after it'],
        ['await endCurrentConnection();', PHASE_THROW],
        ["await runConnect('connect_ftp', ftpParams);", null, 'the connect ends: both callers check right after it'],
        ['const response = await listing;', 'if (!ownsPhase() || generation !== remoteNavCounter.current) throw new Error(AEROCLOUD_OPEN_SUPERSEDED);'],
        ['const response = await listing;', 'if (!ownsPhase() || generation !== remoteNavCounter.current) throw new Error(AEROCLOUD_OPEN_SUPERSEDED);'],
        // The reuse of the live backend: the generations read before and
        // after the cancels of the connects it supersedes.
        ['const generationsBefore = await backendGenerations();', PHASE],
        ['await supersedeOlderConnects(phaseVersion);', null, 'the cancels reached the backend: the phase is checked after the read that follows'],
        ['const generationsAfter = await backendGenerations();', PHASE],
        ['await connectToCloudServer();', PHASE],
        // openAeroCloudFolder checks its owner, phase included, after the
        // listing and throws (the folder open above).
        ['const listedFolder = await openCloudRemoteFolder(', null, 'openAeroCloudFolder checks the owner before it returns'],
        ["const localFilesData: LocalFile[] = await invoke('get_local_files'", null, 'the read of the account follows, and the check right after it'],
        ['const openedBy = await liveConnectionOwner();', 'if (!owner.owns()) return;'],
        ["await invoke(isProvider ? 'provider_change_dir' : 'change_directory', { path: currentRemotePath });", null, 'the way back after a failed entry: phase and generation are checked before it, and its failure is logged only'],
        ["try { await invoke('trigger_cloud_sync'); }", null, 'the last step'],
        // A first open that lost its phase settles its log row, in the catch
        // and right after: the phase is checked before either write.
        ['await connectToCloudServer();', "if (!ownsPhase()) humanLog.updateEntry"],
        ['const listedCloudFolder = await openCloudRemoteFolder(', null, 'openAeroCloudFolder checks the owner before it returns'],
        ["const cloudLocalFilesData: LocalFile[] = await invoke('get_local_files'", null, 'the read of the account follows, and the check right after it'],
        ['const openedBy = await liveConnectionOwner();', 'if (!owner.owns()) return;'],
        ["await invoke('trigger_cloud_sync');", null, 'the last step: its failure is logged only'],
    ]));
});

describe('every AeroCloud settings save carries the configuration it was edited from', () => {
    const sources = import.meta.glob('../**/*.{ts,tsx}', { query: '?raw', import: 'default', eager: true }) as Record<string, string>;

    it('goes through saveCloudSettings, which sends readAs', () => {
        const callers = Object.entries(sources)
            .filter(([file, text]) => !/\.test\.tsx?$/u.test(file) && text.includes('\'save_cloud_config_cmd\''))
            .map(([file]) => file);
        expect(callers).toEqual(['../hooks/useCloudSync.ts']);
        expect(cloudSyncSource).toContain("invoke<T | null>('save_cloud_config_cmd', { config, readAs })");
        expect(panelSource).toContain('await saveCloudSettings(config, settingsBaseline)');
        expect(settingsTabSource).toContain('await saveCloudSettings({ ...config, exclude_patterns: patterns }, readAs)');
    });

    it('in the settings tab: an unreadable configuration is shown as a failure with a retry, not as the setup invitation', async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const disk = {
            enabled: true, cloud_name: 'c', local_folder: '/local', remote_folder: '/home/u/docs', server_profile: 'nas',
            sync_interval_secs: 300, sync_on_change: true, sync_on_startup: false, exclude_patterns: [] as string[],
            conflict_strategy: 'ask_user', public_url_base: null, protocol_type: 'sftp', last_sync: null,
        };
        let unreadable = true;
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'get_cloud_config') {
                if (unreadable) throw new Error('Failed to read cloud config: expected value at line 1');
                return { ...disk };
            }
            if (command === 'get_cloud_status') return { type: 'idle' };
            return command === 'get_cloud_open_items' ? [] : null;
        });
        const logged = vi.spyOn(console, 'error').mockImplementation(() => {});
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<SettingsAeroCloudTab stopping={false} onClose={vi.fn()} />));
        logged.mockRestore();
        expect(host.querySelector('[role="alert"]')?.textContent).toContain('common.settingsLoadFailed');
        expect(host.textContent).not.toContain('settings.configureAerocloud');
        expect(host.querySelector('input[placeholder="/cloud/"]')).toBeNull();
        unreadable = false;
        const retry = [...host.querySelectorAll('button')].find(b => b.textContent?.trim() === 'common.retry')!;
        await React.act(async () => retry.click());
        expect(host.querySelector('[role="alert"]')).toBeNull();
        expect(host.querySelector<HTMLInputElement>('input[placeholder="/cloud/"]')?.value).toBe('/home/u/docs');
    });

    // The backend names each status in `type` (`a_cloud_status_names_its_type`).
    it.each([
        ['syncing', 'cloud.syncing', 'text-cyan-500'],
        ['paused', 'cloud.paused', 'text-amber-500'],
        ['error', 'cloud.error', 'text-red-500'],
        ['idle', 'cloud.idle', 'text-green-500'],
    ])('in the settings tab: the status %s is shown as itself', async (type, label, color) => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'get_cloud_config') return {
                enabled: true, cloud_name: 'c', local_folder: '/local', remote_folder: '/r', server_profile: 'nas',
                sync_interval_secs: 300, sync_on_change: true, sync_on_startup: false, exclude_patterns: [],
                conflict_strategy: 'ask_user', public_url_base: null, protocol_type: 'sftp', last_sync: null,
            };
            if (command === 'get_cloud_status') return { type };
            return command === 'get_cloud_open_items' ? [] : null;
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<SettingsAeroCloudTab stopping={false} onClose={vi.fn()} />));
        const shown = [...host.querySelectorAll(`.${color}`)].map(node => node.textContent);
        expect(shown.some(text => text?.includes(label)), JSON.stringify(shown)).toBe(true);
    });

    it('in the settings tab: Pause and Resume replace the status read before them', async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const cfg = {
            enabled: true, paused: true, cloud_name: 'c', local_folder: '/local', remote_folder: '/r', server_profile: 'nas',
            sync_interval_secs: 300, sync_on_change: true, sync_on_startup: false, exclude_patterns: [] as string[],
            conflict_strategy: 'ask_user', public_url_base: null, protocol_type: 'sftp', last_sync: null,
        };
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'get_cloud_config') return cfg;
            if (command === 'get_cloud_status') return { type: 'paused' };
            if (command === 'resume_aerocloud') return { ...cfg, paused: false };
            if (command === 'pause_aerocloud') return cfg;
            return command === 'get_cloud_open_items' ? [] : null;
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<SettingsAeroCloudTab stopping={false} onClose={vi.fn()} />));
        const badge = () => host!.querySelector('span.text-xs.font-medium[class*="-500"]')?.textContent;
        const toggle = async () => React.act(async () => host!.querySelector<HTMLButtonElement>('button[title="cloud.resume"], button[title="cloud.pause"]')!.click());
        expect(badge()).toBe('cloud.paused');
        await toggle();
        expect(badge()).toBe('cloud.idle');
        await toggle();
        expect(badge()).toBe('cloud.paused');
    });

    it('in the settings tab: says why Resume was refused, and stays paused', async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const cfg = {
            enabled: true, paused: true, cloud_name: 'c', local_folder: '/local', remote_folder: '/r', server_profile: 'nas',
            sync_interval_secs: 300, sync_on_change: true, sync_on_startup: false, exclude_patterns: [] as string[],
            conflict_strategy: 'ask_user', public_url_base: null, protocol_type: 'sftp', last_sync: null,
        };
        let refuse = true;
        let refusePause = false;
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'get_cloud_config') return cfg;
            if (command === 'get_cloud_status') return { type: 'paused' };
            if (command === 'resume_aerocloud') { if (refuse) throw 'could not confirm which account'; return { ...cfg, paused: false }; }
            if (command === 'pause_aerocloud' && refusePause) throw 'the settings are locked';
            return null;
        });
        const logged = vi.spyOn(console, 'error').mockImplementation(() => {});
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<SettingsAeroCloudTab stopping={false} onClose={vi.fn()} />));
        const resume = () => React.act(async () => host!.querySelector<HTMLButtonElement>('button[title="cloud.resume"]')!.click());
        const said = () => [...host!.querySelectorAll('[role="alert"]')].map(e => e.textContent);
        await resume();
        expect(said()).toEqual(['cloud.resume: could not confirm which account']);
        expect(host.querySelector('button[title="cloud.resume"]')).toBeTruthy();
        refuse = false;
        await resume();
        expect(said()).toEqual([]);
        refusePause = true;
        await React.act(async () => host!.querySelector<HTMLButtonElement>('button[title="cloud.pause"]')!.click());
        expect(said()).toEqual(['cloud.pause: the settings are locked']);
        expect(host.querySelector('button[title="cloud.pause"]')).toBeTruthy();
        logged.mockRestore();
    });

    it('in the settings tab: a status Sync Now read before Pause and Resume is dropped', async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const cfg = {
            enabled: true, paused: false, cloud_name: 'c', local_folder: '/local', remote_folder: '/r', server_profile: 'nas',
            sync_interval_secs: 300, sync_on_change: true, sync_on_startup: false, exclude_patterns: [] as string[],
            conflict_strategy: 'ask_user', public_url_base: null, protocol_type: 'sftp', last_sync: null,
        };
        let late: ((status: { type: string }) => void) | null = null;
        let hold = false;
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'get_cloud_config') return cfg;
            if (command === 'get_cloud_status') return hold ? new Promise(resolve => { late = resolve; }) : { type: 'idle' };
            if (command === 'pause_aerocloud') return { ...cfg, paused: true };
            if (command === 'resume_aerocloud') return cfg;
            return command === 'get_cloud_open_items' ? [] : null;
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<SettingsAeroCloudTab stopping={false} onClose={vi.fn()} />));
        const badge = () => host!.querySelector('span.text-xs.font-medium[class*="-500"]')?.textContent;
        const click = async (title: string) => React.act(async () => host!.querySelector<HTMLButtonElement>(`button[title="${title}"]`)!.click());
        hold = true;
        await React.act(async () => [...host!.querySelectorAll('button')].find(b => b.textContent?.includes('cloud.syncNow'))!.click());
        expect(late).not.toBeNull();
        await click('cloud.pause');
        await click('cloud.resume');
        expect(badge()).toBe('cloud.idle');
        await React.act(async () => late!({ type: 'paused' }));
        expect(badge()).toBe('cloud.idle');
    });

    // Sync Now does not run alone: started before a pause, it can read the status
    // while the resume that follows is still pending.
    it('in the settings tab: a status Sync Now read while Resume was pending is dropped', async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const cfg = {
            enabled: true, paused: false, cloud_name: 'c', local_folder: '/local', remote_folder: '/r', server_profile: 'nas',
            sync_interval_secs: 300, sync_on_change: true, sync_on_startup: false, exclude_patterns: [] as string[],
            conflict_strategy: 'ask_user', public_url_base: null, protocol_type: 'sftp', last_sync: null,
        };
        const pending: Record<string, (reply: unknown) => void> = {};
        const held = ['trigger_cloud_sync', 'resume_aerocloud'];
        mocks.invoke.mockImplementation(async (command: string) => {
            if (held.includes(command)) return new Promise(resolve => { pending[command] = resolve; });
            if (command === 'get_cloud_config') return cfg;
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'pause_aerocloud') return { ...cfg, paused: true };
            return command === 'get_cloud_open_items' ? [] : null;
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<SettingsAeroCloudTab stopping={false} onClose={vi.fn()} />));
        const badge = () => host!.querySelector('span.text-xs.font-medium[class*="-500"]')?.textContent;
        const click = async (title: string) => React.act(async () => host!.querySelector<HTMLButtonElement>(`button[title="${title}"]`)!.click());
        await React.act(async () => [...host!.querySelectorAll('button')].find(b => b.textContent?.includes('cloud.syncNow'))!.click());
        await click('cloud.pause');
        await click('cloud.resume');
        held.push('get_cloud_status');
        await React.act(async () => pending.trigger_cloud_sync(null));
        expect(Object.keys(pending)).toEqual(['trigger_cloud_sync', 'resume_aerocloud', 'get_cloud_status']);
        await React.act(async () => pending.resume_aerocloud(cfg));
        expect(badge()).toBe('cloud.idle');
        await React.act(async () => pending.get_cloud_status({ type: 'paused' }));
        expect(badge()).toBe('cloud.idle');
    });

    it('in the settings tab: a folder placed since the read is kept, and a refused save is shown', async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const disk = {
            enabled: true, cloud_name: 'c', local_folder: '/local', remote_folder: 'docs', server_profile: 'nas',
            sync_interval_secs: 300, sync_on_change: true, sync_on_startup: false, exclude_patterns: [] as string[],
            conflict_strategy: 'ask_user', public_url_base: null, protocol_type: 'sftp', last_sync: null,
        };
        type Saved = typeof disk;
        const saves: { config: Saved; readAs: Saved }[] = [];
        let refusal: string | null = null;
        mocks.invoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
            if (command === 'get_cloud_config') return { ...disk };
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'save_cloud_config_cmd') {
                const asked = args as { config: Saved; readAs: Saved };
                saves.push(asked);
                if (refusal) throw new Error(refusal);
                // As the backend merges it (`cloud_config::settings_save`): a
                // folder not edited since the read is the one on disk.
                return { ...asked.config, remote_folder: asked.config.remote_folder === asked.readAs.remote_folder ? disk.remote_folder : asked.config.remote_folder };
            }
            return command === 'get_cloud_open_items' ? [] : null;
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<SettingsAeroCloudTab stopping={false} onClose={vi.fn()} />));
        const remoteFolder = () => host.querySelector<HTMLInputElement>('input[placeholder="/cloud/"]');
        const save = () => [...host.querySelectorAll('button')].find(b => ['common.save', 'common.saved'].includes(b.textContent?.trim() ?? ''))!;
        expect(remoteFolder()?.value).toBe('docs');

        // A sync places the folder while the tab is open.
        disk.remote_folder = '/home/u/docs';
        await React.act(async () => save().click());
        expect(saves[0].readAs.remote_folder).toBe('docs');
        expect(remoteFolder()?.value).toBe('/home/u/docs');
        await React.act(async () => save().click());
        expect(saves[1].readAs.remote_folder).toBe('/home/u/docs');
        expect(saves[1].config.remote_folder).toBe('/home/u/docs');
        expect(host.querySelector('[role="alert"]')).toBeNull();

        refusal = 'The AeroCloud configuration changed since these settings were opened';
        await React.act(async () => save().click());
        expect(host.querySelector('[role="alert"]')?.textContent).toContain('common.saveFailed');
    });

    // The backend as far as setups go (`cloud_config::settings_save`): a save
    // from another setup than the one on file is refused, and one that moves
    // the folder starts a new setup, which only the reply tells the view.
    const setupBackend = (first: string | undefined) => {
        type Cfg = Record<string, unknown> & { setup_id?: string; remote_folder: string };
        const state = {
            disk: {
                enabled: true, cloud_name: 'c', local_folder: '/local', remote_folder: '/r', server_profile: 'nas',
                sync_interval_secs: 300, sync_on_change: true, sync_on_startup: false, exclude_patterns: [], excluded_folders: [],
                conflict_strategy: 'ask_user', public_url_base: null, protocol_type: 'sftp', last_sync: null, connection_params: {},
                ...(first ? { setup_id: first } : {}),
            } as Cfg | null,
            saves: [] as string[],
        };
        let next = 0;
        mocks.invoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
            if (command === 'get_cloud_config') return state.disk && { ...state.disk };
            if (command === 'get_cloud_status') return { type: 'idle' };
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            if (command === 'disable_aerocloud') { state.disk = null; return null; }
            if (command === 'save_cloud_config_cmd') {
                const { config, readAs } = args as { config: Cfg; readAs: Cfg };
                if (!state.disk || readAs.setup_id !== state.disk.setup_id) {
                    state.saves.push('refused');
                    throw new Error('The AeroCloud configuration changed since these settings were opened: open them again');
                }
                state.saves.push('saved');
                const moved = config.remote_folder !== state.disk.remote_folder;
                state.disk = { ...config, ...(moved ? { setup_id: `new-${++next}` } : {}) };
                return { ...state.disk };
            }
            return command === 'get_cloud_open_items' ? [] : null;
        });
        return state;
    };
    const typeRemoteFolder = (value: string) => React.act(async () => {
        const input = host.querySelector<HTMLInputElement>('input[placeholder="/cloud/"]')!;
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, value);
        input.dispatchEvent(new Event('input', { bubbles: true }));
    });

    // A timer that outlives its view fires on nothing: here it ended the whole
    // test run with an error, after every test had passed.
    it.each(['common.save', 'settings.installBadges'])('in the settings tab: closed right after %s, it leaves no timer', async label => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const backend = setupBackend('one');
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<SettingsAeroCloudTab stopping={false} onClose={vi.fn()} />));
        const button = [...host.querySelectorAll('button')].find(b => b.textContent?.trim() === label);
        if (!button) throw new Error(`setup: no button ${label}`);
        const set = vi.spyOn(globalThis, 'setTimeout');
        const cleared = vi.spyOn(globalThis, 'clearTimeout');
        try {
            await React.act(async () => button.click());
            const ours = set.mock.calls.flatMap(([, ms], i) => ms === 2000 || ms === 8000 ? [set.mock.results[i].value] : []);
            expect(ours, 'setup: one message with a time').toHaveLength(1);
            await React.act(async () => root!.unmount());
            root = undefined;
            expect(cleared.mock.calls.map(([id]) => id)).toContain(ours[0]);
        } finally {
            set.mockRestore(); cleared.mockRestore();
        }
        expect(backend.saves).toEqual(label === 'common.save' ? ['saved'] : []);
    });

    it.each(['one', undefined])('in the settings tab: a save after one that started a new setup goes through (setup %s)', async first => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const backend = setupBackend(first);
        const open = async () => {
            host = document.createElement('div'); document.body.append(host); root = createRoot(host);
            await React.act(async () => root!.render(<SettingsAeroCloudTab stopping={false} onClose={vi.fn()} />));
        };
        const save = () => React.act(async () => [...host.querySelectorAll('button')].find(b => ['common.save', 'common.saved'].includes(b.textContent?.trim() ?? ''))!.click());
        await open();
        await save();
        await typeRemoteFolder('/other');
        await save();
        expect(backend.disk?.setup_id).toBe('new-1');
        await save();
        expect(backend.saves).toEqual(['saved', 'saved', 'saved']);
        // Disabled and set up again on the same folders: the tab opened on it saves.
        await React.act(async () => root!.unmount());
        host.remove();
        backend.disk = { ...backend.disk!, setup_id: 'again' };
        await open();
        await save();
        expect(backend.saves).toEqual(['saved', 'saved', 'saved', 'saved']);
        expect(host.querySelector('[role="alert"]')).toBeNull();
    });

    it.each(['one', undefined])('in the panel: a save after one that started a new setup goes through (setup %s)', async first => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const backend = setupBackend(first);
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<CloudPanel isOpen onClose={vi.fn()} />));
        const press = (find: () => HTMLElement) => React.act(async () => { find().click(); await Promise.resolve(); await Promise.resolve(); });
        const settings = () => press(() => host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!);
        const save = () => press(() => [...host.querySelectorAll('button')].find(b => b.textContent === 'common.save common.settings')!);
        const draft = () => host.querySelector('input[placeholder="/cloud/"]');
        await settings();
        await typeRemoteFolder('/other');
        await save();
        expect(backend.disk?.setup_id).toBe('new-1');
        await settings();
        await save();
        expect(backend.saves).toEqual(['saved', 'saved']);
        // Disabled here and set up again: the next save is of the new setup.
        const again = { ...backend.disk!, setup_id: 'again' };
        await press(() => [...host.querySelectorAll('button')].find(b => b.textContent?.trim() === 'cloud.disable')!);
        await press(() => [...host.querySelectorAll('[aria-label="cloud.disableConfirm"] button')].find(b => b.textContent?.trim() === 'cloud.disable') as HTMLElement);
        backend.disk = again;
        mocks.setupResult = { ...again };
        await press(() => host.querySelector<HTMLButtonElement>('[data-testid="setup-complete"]')!);
        await settings();
        await save();
        expect(backend.saves).toEqual(['saved', 'saved', 'saved']);
        // The same done elsewhere while the panel was open: opening the
        // settings reads the new setup and closes the draft of the old one,
        // and opened again they save.
        backend.disk = { ...backend.disk!, setup_id: 'elsewhere' };
        await settings();
        expect(draft()).toBeNull();
        await settings();
        expect(draft()).not.toBeNull();
        await save();
        expect(backend.saves).toEqual(['saved', 'saved', 'saved', 'saved']);
    });

    // The refresh of the opening reads the file after the save wrote a new
    // setup, and before the save's reply says that the setup is this view's.
    it.each(['the refresh', 'the save'])('in the panel: a refresh that reads the setup its own save started does not cut the save (%s answers first)', async first => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const backend = setupBackend('one');
        const plain = mocks.invoke.getMockImplementation()!;
        const held: Record<string, () => void> = {};
        const schedules: unknown[] = [];
        let holding = false;
        mocks.invoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
            if (command === 'get_sync_schedule_cmd') return { interval_secs: 300, enabled: true };
            if (command === 'save_sync_schedule_cmd') { schedules.push((args as { schedule: { interval_secs: number } }).schedule.interval_secs); return null; }
            const name = command === 'get_cloud_config' ? 'the refresh' : command === 'save_cloud_config_cmd' ? 'the save' : null;
            if (!holding || !name) return plain(command, args);
            // The save writes when it is asked; the refresh reads when it is let go.
            const reply = name === 'the save' ? plain(command, args) : null;
            await new Promise<void>(release => { held[name] = release; });
            return reply ?? plain(command, args);
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<CloudPanel isOpen onClose={vi.fn()} />));
        const press = (find: () => HTMLElement) => React.act(async () => { find().click(); await Promise.resolve(); await Promise.resolve(); });
        holding = true;
        await press(() => host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!);
        await typeRemoteFolder('/other');
        await React.act(async () => {
            const minutes = [...host.querySelectorAll<HTMLInputElement>('input[type="number"]')].find(i => i.value === '5')!;
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(minutes, '15');
            minutes.dispatchEvent(new Event('input', { bubbles: true }));
        });
        await press(() => [...host.querySelectorAll('button')].find(b => b.textContent === 'common.save common.settings')!);
        expect(backend.disk?.setup_id).toBe('new-1');
        const second = first === 'the save' ? 'the refresh' : 'the save';
        holding = false;
        for (const name of [first, second]) await React.act(async () => { held[name](); await new Promise(r => setTimeout(r, 0)); });
        expect(backend.disk?.sync_interval_secs).toBe(900);
        expect(schedules).toEqual([900]);
        expect(host.querySelector('input[placeholder="/cloud/"]')).toBeNull();
        // The view belongs to the setup it started: it saves again.
        await press(() => host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!);
        expect(host.querySelector('input[placeholder="/cloud/"]')).not.toBeNull();
        await press(() => [...host.querySelectorAll('button')].find(b => b.textContent === 'common.save common.settings')!);
        expect(backend.saves).toEqual(['saved', 'saved']);
    });

    // The refresh is held while the save runs: when the save is refused, the
    // setup made elsewhere still replaces the one shown.
    it('in the panel: a refresh held by a refused save still shows the setup made elsewhere', async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const backend = setupBackend('one');
        const plain = mocks.invoke.getMockImplementation()!;
        const held: Record<string, () => void> = {};
        let holding = false;
        mocks.invoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
            if (holding && ['get_cloud_config', 'save_cloud_config_cmd'].includes(command)) await new Promise<void>(release => { held[command] = release; });
            return plain(command, args);
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<CloudPanel isOpen onClose={vi.fn()} />));
        const press = (find: () => HTMLElement) => React.act(async () => { find().click(); await Promise.resolve(); await Promise.resolve(); });
        holding = true;
        await press(() => host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!);
        backend.disk = { ...backend.disk!, setup_id: 'elsewhere' };
        await press(() => [...host.querySelectorAll('button')].find(b => b.textContent === 'common.save common.settings')!);
        holding = false;
        const answer = (command: string) => React.act(async () => { held[command](); await new Promise(r => setTimeout(r, 0)); });
        await answer('get_cloud_config');
        expect(host.querySelector('input[placeholder="/cloud/"]')).not.toBeNull();
        await answer('save_cloud_config_cmd');
        expect(backend.saves).toEqual(['refused']);
        expect(host.querySelector('input[placeholder="/cloud/"]')).toBeNull();
        await press(() => host.querySelector<HTMLButtonElement>('button[title="common.settings"]')!);
        await press(() => [...host.querySelectorAll('button')].find(b => b.textContent === 'common.save common.settings')!);
        expect(backend.saves).toEqual(['refused', 'saved']);
    });

    // Each configuration operation of the tab installs the file it gets back
    // and takes the reply token: one started while another is pending is not
    // run, so the first one's reply is never dropped, and the second runs
    // after it on what the first installed.
    type Op = 'pause' | 'resume' | 'save';
    it.each([
        ['pause', 'save'], ['save', 'pause'], ['resume', 'save'], ['save', 'save'], ['pause', 'resume'],
    ] as [Op, Op][])('in the settings tab: %s pending, then %s, runs one at a time', async (first, second) => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const disk = {
            enabled: true, cloud_name: 'c', local_folder: '/local', remote_folder: '/docs', server_profile: 'nas',
            sync_interval_secs: 300, sync_on_change: true, sync_on_startup: false, exclude_patterns: [] as string[],
            conflict_strategy: 'ask_user', public_url_base: null, protocol_type: 'sftp', last_sync: null,
            paused: first === 'resume',
        };
        const COMMAND: Record<Op, string> = { pause: 'pause_aerocloud', resume: 'resume_aerocloud', save: 'save_cloud_config_cmd' };
        const asked: string[] = [];
        const replies: { command: string; settle: (fail: boolean) => void }[] = [];
        mocks.invoke.mockImplementation((command: string, args?: Record<string, unknown>) => {
            if (command === 'get_cloud_config') return Promise.resolve({ ...disk });
            if (command === 'get_cloud_status') return Promise.resolve({ type: 'idle' });
            if (!Object.values(COMMAND).includes(command)) return Promise.resolve(null);
            asked.push(command);
            return new Promise((resolve, reject) => replies.push({
                command,
                settle: fail => {
                    if (fail) { reject(new Error('refused')); return; }
                    if (command === 'pause_aerocloud') disk.paused = true;
                    if (command === 'resume_aerocloud') disk.paused = false;
                    resolve(command === 'save_cloud_config_cmd' ? { ...(args as { config: typeof disk }).config, paused: disk.paused } : { ...disk });
                },
            }));
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<SettingsAeroCloudTab stopping={false} onClose={vi.fn()} />));
        const toggle = () => [...host.querySelectorAll('button')].find(b => ['cloud.pause', 'cloud.resume'].includes(b.getAttribute('title') ?? ''))!;
        const save = () => [...host.querySelectorAll('button')].find(b => ['common.save', 'common.saved'].includes(b.textContent?.trim() ?? ''))!;
        const button = (op: Op) => op === 'save' ? save() : toggle();
        const settle = async (fail: boolean) => React.act(async () => { replies.shift()!.settle(fail); await Promise.resolve(); await Promise.resolve(); });

        // Both clicks land before React renders the disabled state, as a
        // double click does: the second is refused by the handler.
        await React.act(async () => { button(first).click(); button(second).click(); });
        expect(asked, `${second} ran while ${first} was pending`).toEqual([COMMAND[first]]);
        expect(button(second).disabled, `${second} while ${first} is pending`).toBe(true);
        // The first succeeds and is applied; the second, run after it, fails.
        await settle(false);
        const pausedAfterFirst = disk.paused;
        expect(toggle().getAttribute('title'), `${first} applied`).toBe(pausedAfterFirst ? 'cloud.resume' : 'cloud.pause');
        expect(button(second).disabled).toBe(false);
        await React.act(async () => button(second).click());
        expect(asked).toEqual([COMMAND[first], COMMAND[second]]);
        await settle(true);
        expect(toggle().getAttribute('title'), `${first}'s result kept after ${second} failed`).toBe(pausedAfterFirst ? 'cloud.resume' : 'cloud.pause');
        expect(button(first).disabled).toBe(false);
    });

    it('in the settings tab: no operation can start while the file is being read', async () => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        let answer!: (config: unknown) => void;
        mocks.invoke.mockImplementation((command: string) => command === 'get_cloud_config' ? new Promise(resolve => { answer = resolve; }) : Promise.resolve(null));
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<SettingsAeroCloudTab stopping={false} onClose={vi.fn()} />));
        expect(host.querySelectorAll('button').length, 'a button while the read is pending').toBe(0);
        await React.act(async () => { answer({ enabled: true, local_folder: '/local', remote_folder: '/docs', server_profile: 'nas', sync_interval_secs: 300, exclude_patterns: [] }); await Promise.resolve(); });
        expect(host.querySelectorAll('button').length).toBeGreaterThan(0);
    });
});

describe('the refresh at the end of a cycle', () => {
    it.each([
        [{ type: 'has_conflicts', count: 2 }, 'cloud.conflictsCount'],
        [{ type: 'error', message: '4 errors during sync' }, '4 errors during sync'],
    ])('leaves how the cycle ended on screen (%j)', async (ended, text) => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        let statusReads = 0;
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'get_cloud_config') return { enabled: true, local_folder: '/l', remote_folder: '/r', server_profile: 'p', exclude_patterns: [], excluded_folders: [] };
            // As the app answers: from the file, never how a cycle ended.
            if (command === 'get_cloud_status') { statusReads += 1; return { type: 'idle' }; }
            if (command === 'get_cloud_pairs_config') return { pairs: [] };
            return [];
        });
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(<CloudPanel isOpen onClose={vi.fn()} />));
        const before = statusReads;
        await React.act(async () => {
            mocks.listeners.get('cloud_status_change')!({ payload: ended });
            mocks.listeners.get('cloud_sync_complete')!({ payload: { errors: [], uploaded: 0, downloaded: 0, skipped: 0, deleted: 0, conflicts: 0, skipped_details: [] } });
        });
        expect(statusReads, 'setup: the refresh read the status').toBe(before + 1);
        expect(host.querySelector('.status-text')!.textContent).toContain(text);
    });
});

describe('a pause while the running transfers still end', () => {
    const STOPPING = 'aerosync.sync.stopping';
    const show = async (element: React.ReactElement) => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        host = document.createElement('div'); document.body.append(host); root = createRoot(host);
        await React.act(async () => root!.render(element));
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); await Promise.resolve(); });
    };

    it('is not shown as paused by the status bar', async () => {
        const bar = (stopping: boolean) => <StatusBar {...{ isConnected: false, cloudEnabled: true, cloudPaused: true, cloudStopping: stopping, onToggleCloud: () => {} } as unknown as React.ComponentProps<typeof StatusBar>} />;
        mocks.invoke.mockResolvedValue(null);
        await show(bar(true));
        expect(host.textContent).toContain(STOPPING);
        expect(host.textContent).not.toContain('cloud.paused');
        await React.act(async () => root!.render(bar(false)));
        expect(host.textContent).toContain('cloud.paused');
        expect(host.textContent).not.toContain(STOPPING);
    });

    it('is not shown as paused by the AeroCloud panel', async () => {
        mocks.isStopping = true;
        await mount([]);
        expect(host.querySelector('.status-text')!.textContent).toContain(STOPPING);
    });

    // The app listens from its start; the tab is opened when the user wants.
    it('is not shown as paused by a settings tab opened after the pause', async () => {
        const config = { enabled: true, paused: true, cloud_name: 'c', server_profile: 'p', local_folder: '/l', remote_folder: '/r', sync_interval_secs: 3600, exclude_patterns: [] };
        mocks.invoke.mockImplementation(async (command: string) => command === 'get_cloud_config' ? config : command === 'get_cloud_status' ? { type: 'paused' } : null);
        const AppWithTab = ({ open }: { open: boolean }) => {
            const { cloudStopping } = useCloudSync({
                activityLog: { log: vi.fn(), updateEntry: vi.fn() } as never, humanLog: { logRaw: vi.fn() } as never,
                t: (key: string) => key, checkForUpdate: vi.fn(),
            } as unknown as Parameters<typeof useCloudSync>[0]);
            return open ? <SettingsAeroCloudTab stopping={cloudStopping} onClose={() => {}} /> : null;
        };
        await show(<AppWithTab open={false} />);
        const event = (finishing: boolean) => React.act(async () => mocks.listeners.get('cloud-sync-status')!({ payload: { status: 'paused', message: '', finishing } }));
        await event(true);
        await React.act(async () => root!.render(<AppWithTab open />));
        await React.act(async () => { await Promise.resolve(); await Promise.resolve(); await Promise.resolve(); });
        expect(host.querySelector('[role="switch"], button'), 'the tab did not load').not.toBeNull();
        expect(host.textContent).toContain(STOPPING);
        await event(false);
        expect(host.textContent).toContain('cloud.paused');
        expect(host.textContent).not.toContain(STOPPING);
    });

    it('is announced by the panel and by the settings tab', async () => {
        mocks.isStopping = true;
        await mount([]);
        expect(host.querySelector('.status-text [role="status"]')?.textContent).toBe(STOPPING);
        await React.act(async () => root!.unmount()); host.remove();
        mocks.invoke.mockImplementation(async (command: string) => command === 'get_cloud_config' ? { enabled: true, paused: true, cloud_name: 'c', exclude_patterns: [] } : null);
        await show(<SettingsAeroCloudTab stopping onClose={() => {}} />);
        expect([...host.querySelectorAll('[role="status"]')].map(e => e.textContent)).toContain(STOPPING);
    });
});
