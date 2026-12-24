// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { transformWithOxc } from 'vite';
import { describe, expect, it, vi } from 'vitest';

/**
 * Settings can be asked to open on something while it is already open, and the
 * user may have moved to another tab since the last request. App.tsx and the
 * panel are too large to mount, so the opener of the one and the effects of the
 * other run from their own source, an effect only when one of its dependencies
 * has changed, as React does.
 */
const read = (file: string) => readFileSync(resolve(process.cwd(), file), 'utf8');
const APP = read('src/App.tsx');
const PANEL = read('src/components/SettingsPanel.tsx');

const between = (source: string, from: string, to: string): string => {
    const start = source.indexOf(from);
    expect(start, from).toBeGreaterThan(-1);
    const end = source.indexOf(to, start);
    expect(end, to).toBeGreaterThan(start);
    return source.slice(start + from.length, end);
};

type State = Record<string, unknown>;

/** Runs `code` with `scope`, where every `setX(value)` writes `x`. */
const run = (code: string, scope: State): unknown =>
    new Function('scope', `with (scope) { ${code.replace(/ as string\b/g, '')} }`)(new Proxy(scope, {
        has: (_, key) => typeof key === 'string' && key !== 'undefined',
        get: (target, key) => {
            if (typeof key !== 'string' || key in target) return target[key as string];
            if (!/^set[A-Z]/.test(key)) return undefined;
            const name = key[3].toLowerCase() + key.slice(4);
            return (value: unknown) => { target[name] = typeof value === 'function' ? value(target[name]) : value; };
        },
    }));

/** The effect whose body starts with `from`: what it does and what it watches. */
const effect = (from: string) => {
    const rest = PANEL.slice(PANEL.indexOf(from));
    const [, body, watched] = rest.match(/^([\s\S]*?)\n {4}\}, \[([^\]]*)\]\);/) ?? [];
    expect(body, from).toBeTruthy();
    return { body, watched: watched.split(',').map((name) => name.trim()) };
};

const FOLLOW_FILE = 'useLayoutEffect(() => { keystoreFileRef.current = keystoreImportFilePath; }, [keystoreImportFilePath]);';
const LOAD_FILE = (await transformWithOxc(
    `const load = async (path: string) => {${between(PANEL, 'const loadKeystoreFromPath = useCallback(async (path: string) => {', '\n    }, []);')}\n};`,
    'panel.ts',
)).code;

/** The start and the end of an import that succeeds, without what it does in between. */
const IMPORT_STARTS = between(PANEL, 'setKeystoreImporting(true);', 'try {');
const IMPORT_ENDS = between(PANEL, '// Reset import state', '} catch');

/** App's request state and an open panel that follows it. */
const settings = () => {
    const app: State = { settingsRequest: 0 };
    // Reads the metadata of a backup file.
    const invoke = vi.fn(async (_command: string, { filePath }: { filePath: string }): Promise<unknown> => ({ of: filePath }));
    const panel: State = {
        activeTab: 'general', invoke, String,
        keystoreDeepLinkRef: { current: null }, keystoreFileRef: { current: null }, keystoreLoadRef: { current: 0 },
        keystoreMetadata: null, keystoreImportFilePath: null, keystoreImportPassword: '', keystoreMessage: null,
    };
    const load = run(`${LOAD_FILE}\nreturn load;`, panel) as (path: string) => Promise<void>;
    panel.loadKeystoreFromPath = load;
    const effects = [effect('if (isOpen && initialTab) {'), effect('if (!isOpen) {\n            keystoreDeepLinkRef.current = null;')]
        .map((found) => ({ ...found, seen: [] as unknown[] }));
    const render = () => {
        Object.assign(panel, {
            isOpen: app.showSettingsPanel,
            initialTab: app.settingsInitialTab,
            openRequest: app.settingsRequest,
            initialAppearanceSubTab: app.settingsInitialAppearanceSubTab,
            initialKeystoreImportPath: app.settingsInitialKeystorePath,
        });
        if (PANEL.includes(FOLLOW_FILE)) (panel.keystoreFileRef as { current: unknown }).current = panel.keystoreImportFilePath;
        for (const one of effects) {
            const now = one.watched.map((name) => panel[name]);
            if (one.seen.length > 0 && now.every((value, i) => Object.is(value, one.seen[i]))) continue;
            one.seen = now;
            run(one.body, panel);
        }
    };
    const opener = between(APP, 'const openSettingsOn = useCallback((target: {', '\n  }, []);');
    return {
        panel,
        invoke,
        render,
        read: () => invoke.mock.calls.map(([, { filePath }]) => filePath),
        /** The import form: its file, the metadata it shows, and the password typed. */
        form: () => [panel.keystoreImportFilePath, (panel.keystoreMetadata as { of: string } | null)?.of ?? null, panel.keystoreImportPassword],
        settle: async () => { await new Promise((done) => setTimeout(done)); render(); },
        /** The file button of the panel, and its Cancel. */
        pick: (path: string) => load(path).then(render),
        cancel: () => { Object.assign(panel, { keystoreMetadata: null, keystoreImportFilePath: null, keystoreImportPassword: '' }); render(); },
        /** The Import button; what it returns runs when the import is done. */
        startImport: () => {
            const end = run(`${IMPORT_STARTS}\nreturn () => {//${IMPORT_ENDS}\n};`, panel) as () => void;
            return () => { end(); render(); };
        },
        ask: (target: State) => {
            app.target = target;
            run(opener.slice(opener.indexOf('}) => {') + '}) => {'.length), app);
            render();
        },
    };
};

describe('a request to open Settings', () => {
    it.each([
        ['the same provider', 'fourshared'],
        ['another provider', 'box'],
    ])('for %s goes back to the OAuth tab the user has left', (_which, second) => {
        const { panel, ask } = settings();
        ask({ tab: 'cloudproviders', oauthProvider: 'fourshared' });
        expect(panel.activeTab).toBe('cloudproviders');
        panel.activeTab = 'security';
        ask({ tab: 'cloudproviders', oauthProvider: second });
        expect(panel.activeTab).toBe('cloudproviders');
    });

    it('leaves the user on the tab they chose until the next one', () => {
        const { panel, ask, render } = settings();
        ask({ tab: 'cloudproviders', oauthProvider: 'fourshared' });
        panel.activeTab = 'security';
        render();
        render();
        expect(panel.activeTab).toBe('security');
    });

    it('for the same file goes back to it, and keeps what was typed for it', async () => {
        const { panel, ask, settle, read, form } = settings();
        ask({ keystorePath: '/a' });
        await settle();
        expect(panel.activeTab).toBe('backup');
        panel.keystoreImportPassword = 'typed-for-a';
        panel.activeTab = 'security';
        ask({ keystorePath: '/a' });
        await settle();
        expect(panel.activeTab).toBe('backup');
        expect(read()).toEqual(['/a']);
        expect(form()).toEqual(['/a', '/a', 'typed-for-a']);
    });

    it('for a file replaced by another one in the panel selects it again', async () => {
        const { panel, ask, settle, pick, cancel, form } = settings();
        ask({ keystorePath: '/a' });
        await settle();
        cancel();
        await pick('/b');
        panel.keystoreImportPassword = 'typed-for-b';
        ask({ keystorePath: '/a' });
        await settle();
        expect(form()).toEqual(['/a', '/a', '']);
    });

    it('for a file cancelled in the panel selects it again', async () => {
        const { ask, settle, cancel, form } = settings();
        ask({ keystorePath: '/a' });
        await settle();
        cancel();
        ask({ keystorePath: '/a' });
        await settle();
        expect(form()).toEqual(['/a', '/a', '']);
    });

    it('for a file that cannot be read leaves no other file ready to import', async () => {
        const { panel, ask, settle, pick, invoke, form } = settings();
        await pick('/b');
        invoke.mockRejectedValueOnce('damaged');
        ask({ keystorePath: '/a' });
        await settle();
        expect(form()).toEqual([null, null, '']);
        expect(panel.keystoreMessage).toEqual({ type: 'error', text: 'damaged' });
    });

    it('for a second file is not undone by a slower read of the first', async () => {
        const { ask, settle, invoke, form } = settings();
        let finish = (_meta: unknown) => {};
        invoke.mockReturnValueOnce(new Promise((done) => { finish = done; }));
        ask({ keystorePath: '/a' });
        ask({ keystorePath: '/b' });
        await settle();
        finish({ of: '/a' });
        await settle();
        expect(form()).toEqual(['/b', '/b', '']);
    });

    it('for another file is not undone by an import that ends later', async () => {
        const { ask, settle, pick, startImport, form } = settings();
        await pick('/b');
        const finished = startImport();
        ask({ keystorePath: '/a' });
        await settle();
        finished();
        expect(form()).toEqual(['/a', '/a', '']);
    });

    it('leaves the form to be cleared by an import nothing followed', async () => {
        const { panel, pick, startImport, form } = settings();
        await pick('/b');
        panel.keystoreImportPassword = 'typed-for-b';
        startImport()();
        expect(form()).toEqual([null, null, '']);
    });

    it('brings the provider of the request to the front again', () => {
        expect(PANEL).toContain('<SettingsOAuthApps key={`${initialOAuthProvider}:${openRequest}`} openFor={initialOAuthProvider}');
        expect(APP).toContain('openRequest={settingsRequest}');
    });

    it('shows the resume records, which name saved profiles, only while unlocked', () => {
        expect(PANEL.match(/<CheckpointEndpoints\b/g)).toHaveLength(1);
        expect(PANEL).toContain('{!isAppLocked && <CheckpointEndpoints />}');
        expect(APP).toContain("isAppLocked={isAppLocked || accountLockState === 'needed'}");
    });

    it('goes through the one opener that counts it', () => {
        for (const setter of ['setSettingsInitialTab', 'setSettingsInitialAppearanceSubTab', 'setSettingsInitialOAuthProvider', 'setSettingsInitialKeystorePath']) {
            // The opener and closeSettings.
            expect(APP.match(new RegExp(`\\b${setter}\\(`, 'g')), setter).toHaveLength(2);
        }
    });
});
