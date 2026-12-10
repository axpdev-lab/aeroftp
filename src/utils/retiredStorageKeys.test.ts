// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { afterEach, describe, expect, it } from 'vitest';
import { purgeRetiredLocalStorageKeys, RETIRED_LOCAL_STORAGE_KEYS } from './retiredStorageKeys';

describe('retired localStorage keys', () => {
    afterEach(() => localStorage.clear());

    it('removes the terminal scrollback the old terminal left in plain text', () => {
        localStorage.setItem('aeroftp-terminal-scrollback', JSON.stringify({ tab1: 'ssh output' }));
        localStorage.setItem('aeroftp-terminal-settings', '{"fontSize":14}');
        purgeRetiredLocalStorageKeys();
        expect(localStorage.getItem('aeroftp-terminal-scrollback')).toBeNull();
        expect(localStorage.getItem('aeroftp-terminal-settings')).toBe('{"fontSize":14}');
    });

    it('survives a storage that throws', () => {
        expect(() => purgeRetiredLocalStorageKeys(() => ({ removeItem: () => { throw new Error('denied'); } }))).not.toThrow();
    });

    it('survives a webview that denies localStorage itself', () => {
        expect(() => purgeRetiredLocalStorageKeys(() => { throw new DOMException('denied', 'SecurityError'); })).not.toThrow();
    });

    it('runs at startup and no source writes a retired key again', () => {
        // The call must be live code at the top level of the entry point: a
        // commented-out or nested call does not count.
        const main = readFileSync(resolve(__dirname, '../main.tsx'), 'utf8')
            .replace(/\/\*[^]*?\*\//g, '')
            .replace(/^\s*\/\/.*$/gm, '');
        expect(main).toMatch(/^purgeRetiredLocalStorageKeys\(\);$/m);
        const terminal = readFileSync(resolve(__dirname, '../components/DevTools/SSHTerminal.tsx'), 'utf8');
        for (const key of RETIRED_LOCAL_STORAGE_KEYS) {
            expect(terminal).not.toContain(key);
        }
    });
});
