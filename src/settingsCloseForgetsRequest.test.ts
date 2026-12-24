// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, expect, it } from 'vitest';

/**
 * Settings can be opened on a provider, a tab or a file. Each way of closing it
 * has to drop that request, or the next ordinary opening gets it again. App.tsx
 * is too large to mount, so the closing code runs from its own source against a
 * plain state object.
 */
const APP = readFileSync(resolve(process.cwd(), 'src/App.tsx'), 'utf8');

/** The body of the arrow function that starts at `from`. */
const body = (from: string): string => {
    const start = APP.indexOf(from);
    expect(start, from).toBeGreaterThan(-1);
    const open = APP.indexOf('=> {', start) + 3;
    let depth = 0;
    for (let i = open; i < APP.length; i += 1) {
        if (APP[i] === '{') depth += 1;
        else if (APP[i] === '}' && (depth -= 1) === 0) return APP.slice(open + 1, i);
    }
    throw new Error(`unterminated ${from}`);
};

const none = new Set<string>();
const open = {
    showSettingsPanel: true, settingsInitialTab: 'cloudproviders', settingsInitialAppearanceSubTab: 'theme',
    settingsInitialOAuthProvider: 'fourshared', settingsInitialKeystorePath: '/a.aeroftp-keystore',
};

/** Runs `code` with every `setX(value)` writing `x`; the rest does nothing. */
const run = (code: string): Record<string, unknown> => {
    const state: Record<string, unknown> = {
        ...open, quickLookOpen: false, universalPreviewOpen: false, showCyberTools: false, showShortcutsDialog: false,
        showAboutDialog: false, selectedRemoteFiles: none, selectedLocalFiles: none, selectedLocalFiles2: none,
    };
    const scope: object = new Proxy(state, {
        has: () => true,
        get: (target, key) => {
            if (typeof key !== 'string') return undefined;
            if (key in target) return target[key];
            if (key === 'undefined') return undefined;
            if (key === 'closeSettings') return () => new Function('scope', `with (scope) { ${body('const closeSettings = useCallback(')} }`)(scope);
            if (key === 'window') return { dispatchEvent: () => true };
            if (key === 'CustomEvent') return class {};
            if (/^set[A-Z]/.test(key)) return (value: unknown) => { target[key[3].toLowerCase() + key.slice(4)] = value; };
            return () => undefined;
        },
    });
    new Function('scope', `with (scope) { ${code} }`)(scope);
    return Object.fromEntries(Object.keys(open).map(key => [key, state[key]]));
};

describe('closing Settings', () => {
    const closed = {
        showSettingsPanel: false, settingsInitialTab: undefined, settingsInitialAppearanceSubTab: undefined,
        settingsInitialOAuthProvider: undefined, settingsInitialKeystorePath: undefined,
    };

    it.each([
        ['with Escape', "'Escape': () => {"],
        ['from the GUI controller', 'closeAll: () => {'],
        ['for the AI settings', 'openAi: () => {'],
    ])('%s forgets what it was opened for', (_way, from) => {
        expect(run(body(from))).toEqual(closed);
    });

    it('from the panel itself goes through the same function, and nothing else hides it', () => {
        expect(APP).toMatch(/<SettingsPanel[^>]*?onClose=\{closeSettings\}/s);
        expect(APP.match(/setShowSettingsPanel\(false\)/g)).toHaveLength(1);
    });
});
