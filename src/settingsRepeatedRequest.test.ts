// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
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

/** App's request state and an open panel that follows it. */
const settings = () => {
    const app: State = { settingsRequest: 0 };
    const loadKeystoreFromPath = vi.fn();
    const panel: State = { activeTab: 'general', keystoreDeepLinkRef: { current: null }, loadKeystoreFromPath };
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
        loadKeystoreFromPath,
        render,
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

    it('for the same file goes back to it, and reads it only once', () => {
        const { panel, ask, loadKeystoreFromPath } = settings();
        ask({ keystorePath: '/a.aeroftp-keystore' });
        expect(panel.activeTab).toBe('backup');
        panel.activeTab = 'security';
        ask({ keystorePath: '/a.aeroftp-keystore' });
        expect(panel.activeTab).toBe('backup');
        expect(loadKeystoreFromPath).toHaveBeenCalledTimes(1);
    });

    it('brings the provider of the request to the front again', () => {
        expect(PANEL).toContain('<SettingsOAuthApps key={`${initialOAuthProvider}:${openRequest}`} openFor={initialOAuthProvider}');
        expect(APP).toContain('openRequest={settingsRequest}');
    });

    it('goes through the one opener that counts it', () => {
        for (const setter of ['setSettingsInitialTab', 'setSettingsInitialAppearanceSubTab', 'setSettingsInitialOAuthProvider', 'setSettingsInitialKeystorePath']) {
            // The opener and closeSettings.
            expect(APP.match(new RegExp(`\\b${setter}\\(`, 'g')), setter).toHaveLength(2);
        }
    });
});
