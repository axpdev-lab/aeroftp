// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { expect, it, vi } from 'vitest';
import { transformWithOxc } from 'vite';
import app from '../App.tsx?raw';

const bridge = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => bridge);

import { unlockUser } from './userPartitions';
import { countUnlock, unlockCount, unlocksSettled } from './unlockCount';
import { waitedOn } from './waitedOn.testkit';

const sources = import.meta.glob(['../**/*.ts', '../**/*.tsx', '!../**/*.test.ts', '!../**/*.test.tsx'], { query: '?raw', import: 'default', eager: true }) as Record<string, string>;

// The three commands that let the open connection write again. One called
// without counting it would let a Start or a Retry from before the lock through.
it('sends every unlock command through the count', () => {
    const sites = Object.entries(sources).flatMap(([file, source]) =>
        [...source.matchAll(/'(unlock_credential_store|unlock_auto_keyring_credential_store|user_partitions_unlock_user)'/g)].map(match => {
            const statement = source.slice(source.lastIndexOf(';', match.index), match.index);
            return { file, command: match[1], counted: statement.includes('countUnlock(() =>') };
        }));
    expect(sites.map(site => site.command).sort()).toEqual(['unlock_auto_keyring_credential_store', 'unlock_credential_store', 'user_partitions_unlock_user']);
    expect(sites.filter(site => !site.counted)).toEqual([]);
});

// CodeRabbit on #1774: a wrong passphrase ended the clicks waiting on a
// connection it had not touched.
it('counts an account unlock that succeeded, and not a refused one', async () => {
    const before = unlockCount();
    bridge.invoke.mockRejectedValueOnce('WRONG_PASSPHRASE');
    await expect(unlockUser(1, 'wrong')).rejects.toBe('WRONG_PASSPHRASE');
    expect(unlockCount()).toBe(before);
    bridge.invoke.mockResolvedValueOnce({});
    await unlockUser(1, 'right');
    expect(unlockCount()).toBe(before + 1);
});

it.each([true, false])('waits for a running unlock before the count is compared (succeeds: %s)', async succeeds => {
    const before = unlockCount();
    let finish!: () => void;
    const attempt = countUnlock(() => new Promise<void>((resolve, reject) => { finish = () => (succeeds ? resolve() : reject('refused')); }));
    const outcome = attempt.catch(() => undefined);
    let settled = false;
    const reached = waitedOn(attempt);
    const waiting = unlocksSettled().then(() => { settled = true; });
    await reached;
    expect(settled).toBe(false);
    finish();
    await waiting;
    await outcome;
    expect(unlockCount()).toBe(before + (succeeds ? 1 : 0));
});

// Each caller's own check (server, overlay, Stop) runs again after that wait.
it('refuses a target whose server was switched while a refused unlock was running', async () => {
    const from = app.indexOf('  const captureGuiTarget =');
    const { code } = await transformWithOxc(app.slice(from, app.indexOf('\n  // Prepare at the gesture', from)), 'capture.ts');
    const context = { unlockCount, unlocksSettled, invoke: async () => 7, QueuedTargetChangedError: Error, t: (key: string) => key };
    const capture = new Function(...Object.keys(context), `${code}; return captureGuiTarget;`)(...Object.values(context)) as (check: () => void) => Promise<number>;
    let server = 'a';
    const check = () => { if (server !== 'a') throw new Error('switched'); };
    let refuse!: () => void;
    const unlock = countUnlock(() => new Promise<void>((_resolve, reject) => { refuse = () => reject('refused'); }));
    const attempt = unlock.catch(() => undefined);
    const reached = waitedOn(unlock);
    const captured = capture(check);
    captured.catch(() => undefined);
    await reached;
    server = 'b';
    refuse();
    await attempt;
    await expect(captured).rejects.toThrow('switched');
    server = 'a';
    expect(await capture(check)).toBe(7);
});
