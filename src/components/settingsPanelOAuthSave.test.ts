// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { transformWithOxc } from 'vite';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

/**
 * The OAuth keys while Settings is saving. The write takes seconds, and the
 * panel can be closed, reopened and typed in meanwhile. The panel is too large
 * to mount for this, so like settingsPanelEscape.test.ts the save and the load
 * are run from its source, here against a small vault.
 */
const PROVIDERS = ['googledrive', 'dropbox', 'onedrive', 'box', 'pcloud', 'fourshared', 'zohoworkdrive', 'yandexdisk'];
type Pair = { clientId: string; clientSecret: string };
type Edits = Record<string, { clientId?: boolean; clientSecret?: boolean }>;

const PANEL = readFileSync(resolve(process.cwd(), 'src/components/SettingsPanel.tsx'), 'utf8');
const source = (from: string, to: string) => {
    const start = PANEL.indexOf(from);
    expect(start).toBeGreaterThan(-1);
    const stop = PANEL.indexOf(to, start);
    expect(stop).toBeGreaterThan(start);
    return PANEL.slice(start, stop);
};
const javascript = async (code: string) => (await transformWithOxc(code, 'panel.ts')).code;
const saveCode = await javascript(source('const handleSave = async () => {', '\n    const updateSetting = '));
// The part of the opening that reads the keys, with what comes before it.
const loadCode = await javascript(`const load = async () => {${source('\n                    // A panel reopened during a save', '\n                    // Load credential store status')}\n};`);
const run = (name: string, code: string, scope: object) =>
    (new Function('scope', `with (scope) { ${code}\n return ${name}; }`)(scope) as () => Promise<void>)();

const panel = (stored: Record<string, Pair>) => {
    const vault = structuredClone(stored);
    const empty = Object.fromEntries(PROVIDERS.map(p => [p, { clientId: '', clientSecret: '' }]));
    // Holds the save before it writes the first key.
    let release = () => {};
    const held = new Promise<void>(done => { release = done; });
    const general = { theme: 'dark' };
    const scope = {
        saveState: 'idle', settings: general, oauthSettings: { ...empty, ...structuredClone(stored) } as Record<string, Pair>,
        settingsBase: { current: general }, settingsDraft: { current: general }, panelOpen: { current: true }, panelOpening: { current: 1 },
        oauthEdits: { current: {} as Edits }, oauthWrites: { current: Promise.resolve() },
        autostartEditRevision: { current: 0 }, autostartTouched: { current: false }, autostartAtOpen: { current: null },
        portableMode: false, hasChanges: false, defaultOAuthSettings: empty, OAUTH_SETTINGS_KEY: 'k',
        normalizeGuiPresentation: () => undefined, clampAppFontSize: () => undefined,
        normalizeAppFontFamily: () => undefined, clampIntroHubIconSize: () => undefined,
        mergeAppSettingsDraft: () => general, readSavedServerProfilesForWrite: async () => {},
        updateAppSettings: async () => { await held; return general; },
        bindSettingsScope: async (s: unknown) => s, ConnectScope: class {}, GuiError: Error,
        localStorage: { removeItem: () => {} }, window: { dispatchEvent: vi.fn() }, t: (key: string) => key, logger: { warn: vi.fn(), debug: vi.fn() },
        setSettings: () => {}, setSaveState: (state: string) => { scope.saveState = state; },
        setHasChanges: (value: boolean) => { scope.hasChanges = value; }, onClose: vi.fn(),
        invoke: vi.fn(async (command: string, args: { provider: string; clientId: string | null; clientSecret: string | null }) => {
            if (command !== 'store_oauth_app') return;
            await Promise.resolve();
            const old = vault[args.provider] ?? { clientId: '', clientSecret: '' };
            vault[args.provider] = { clientId: args.clientId ?? old.clientId, clientSecret: args.clientSecret ?? old.clientSecret };
        }),
        // What the load needs.
        scope: { step: <T,>(read: () => Promise<T>) => read(), assert: () => {} },
        loadOAuthClientCredentials: async (p: string) => ({ ...(vault[p] ?? empty[p]) }),
        notifyOAuthKeysUnavailable: vi.fn(), keyReadFailure: vi.fn(),
        setOauthSettings: (next: (previous: Record<string, Pair>) => Record<string, Pair>) => { scope.oauthSettings = next(scope.oauthSettings); },
    };
    const type = (provider: string, field: keyof Pair, value: string) => {
        scope.oauthEdits.current[provider] = { ...scope.oauthEdits.current[provider], [field]: true };
        scope.oauthSettings = { ...scope.oauthSettings, [provider]: { ...scope.oauthSettings[provider], [field]: value } };
        scope.hasChanges = true;
    };
    return {
        scope, vault, type, release: () => release(),
        // The panel saves what it showed when Save was clicked.
        save: () => run('handleSave', saveCode, Object.create(scope, { oauthSettings: { value: scope.oauthSettings } })),
        reopen: () => { scope.panelOpening.current += 1; scope.oauthEdits.current = {}; return run('load', loadCode, scope); },
        // A request that finds the panel open: the panel's own effect, if it watches requests.
        askWhileOpen: () => {
            const [, body, watched] = PANEL.match(/useLayoutEffect\(\(\) => \{\n( {8}panelOpen\.current = isOpen;[\s\S]*?)\n {4}\}, \[([^\]]*)\]\);/)!;
            if (watched.split(', ').includes('openRequest')) new Function('scope', 'isOpen', `with (scope) { ${body} }`)(scope, true);
        },
        stored: () => scope.invoke.mock.calls.filter(([command]) => command === 'store_oauth_app').map(([, args]) => args),
    };
};
const KEYS = { fourshared: { clientId: 'old-id', clientSecret: 'old-secret' } };
const settle = () => vi.advanceTimersByTimeAsync(100);

describe('the OAuth keys while Settings is saving', () => {
    beforeEach(() => { vi.useFakeTimers(); });
    afterEach(() => { vi.useRealTimers(); });

    it('removes an emptied key even if the panel is reopened meanwhile', async () => {
        const p = panel(KEYS);
        p.type('fourshared', 'clientId', '');
        p.type('fourshared', 'clientSecret', '');
        const saving = p.save();
        await settle();
        p.scope.oauthEdits.current = {}; // what opening the panel does
        p.release();
        await saving;
        expect(p.vault.fourshared).toEqual({ clientId: '', clientSecret: '' });
    });

    it('does not write a field that is first touched after Save was clicked', async () => {
        const p = panel({});
        const saving = p.save();
        await settle();
        p.type('box', 'clientId', 'typed-late');
        p.release();
        await saving;
        expect(p.stored()).toEqual([]);
    });

    it('shows the saved keys in a panel reopened before they were written', async () => {
        const p = panel(KEYS);
        p.type('fourshared', 'clientId', 'new-id');
        const saving = p.save();
        await settle();
        const loading = p.reopen();
        await settle();
        p.release();
        await Promise.all([saving, loading]);
        expect(p.vault.fourshared.clientId).toBe('new-id');
        expect(p.scope.oauthSettings.fourshared).toEqual({ clientId: 'new-id', clientSecret: 'old-secret' });
    });

    it('leaves a panel reopened meanwhile open when the save ends', async () => {
        const p = panel(KEYS);
        p.type('fourshared', 'clientId', 'new-id');
        const saving = p.save();
        await settle();
        const loading = p.reopen();
        p.release();
        await Promise.all([saving, loading]);
        await vi.advanceTimersByTimeAsync(2000);
        expect(p.scope.saveState).toBe('idle');
        expect(p.scope.onClose).not.toHaveBeenCalled();
    });

    it('counts the panel of an account that left as closed, whose delayed close would shut the next one', () => {
        expect(PANEL).toMatch(/useEffect\(\(\) => \(\) => \{ panelOpening\.current\+\+; \}, \[\]\);/);
    });

    it('leaves the panel of the next account open when a save of the one before ends', async () => {
        const [, leave] = PANEL.match(/useEffect\(\(\) => (\(\) => \{ panelOpening\.current[^}]*\}), \[\]\);/)!;
        const before = panel(KEYS);
        const next = panel(KEYS);
        const app = { open: true };
        const close = vi.fn(() => { app.open = false; });
        before.scope.onClose = close;
        next.scope.onClose = close;
        const saving = before.save();
        await settle();
        // The account changes: React runs the cleanup of the panel that goes.
        (new Function('scope', `with (scope) { return ${leave}; }`)(before.scope) as () => void)();
        before.release();
        await saving;
        await vi.advanceTimersByTimeAsync(2000);
        expect(app.open).toBe(true);
        // The panel that is there now still closes after its own save.
        next.release();
        await next.save();
        await vi.advanceTimersByTimeAsync(2000);
        expect(app.open).toBe(false);
    });

    it('leaves the panel on what was asked for just after the save', async () => {
        const p = panel(KEYS);
        const saving = p.save();
        p.release();
        await saving;
        await vi.advanceTimersByTimeAsync(300);
        expect(p.scope.saveState).toBe('saved');
        p.askWhileOpen();
        await vi.advanceTimersByTimeAsync(2000);
        expect(p.scope.saveState).toBe('idle');
        expect(p.scope.onClose).not.toHaveBeenCalled();
    });

    it('loads the stored keys in a reopened panel when the save failed', async () => {
        const p = panel(KEYS);
        p.type('fourshared', 'clientId', 'new-id');
        p.scope.readSavedServerProfilesForWrite = async () => { throw new Error('no vault'); };
        await p.save();
        await p.reopen();
        expect(p.scope.oauthSettings.fourshared.clientId).toBe('old-id');
    });

    it.each([['while the keys are written', 0], ['just after they were written', 300]])('stays open for a key typed %s', async (_when, delay) => {
        const p = panel(KEYS);
        const saving = p.save();
        await settle();
        if (!delay) p.type('box', 'clientId', 'typed-late');
        p.release();
        await saving;
        await vi.advanceTimersByTimeAsync(delay);
        if (delay) p.type('box', 'clientId', 'typed-late');
        await vi.advanceTimersByTimeAsync(2000);
        expect(p.scope.hasChanges).toBe(true);
        expect(p.scope.onClose).not.toHaveBeenCalled();
    });

    it('closes after a save with nothing typed meanwhile', async () => {
        const p = panel(KEYS);
        p.type('fourshared', 'clientId', 'new-id');
        const saving = p.save();
        p.release();
        await saving;
        await vi.advanceTimersByTimeAsync(2000);
        expect(p.scope.hasChanges).toBe(false);
        expect(p.scope.onClose).toHaveBeenCalledTimes(1);
    });
});
