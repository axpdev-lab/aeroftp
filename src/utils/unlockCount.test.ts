// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { expect, it, vi } from 'vitest';

const bridge = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => bridge);

import { unlockUser } from './userPartitions';
import { unlockCount } from './unlockCount';

const sources = import.meta.glob(['../**/*.ts', '../**/*.tsx', '!../**/*.test.ts', '!../**/*.test.tsx'], { query: '?raw', import: 'default', eager: true }) as Record<string, string>;

// The three commands that let the open connection write again. One called
// without counting it would let a Start or a Retry from before the lock through.
it('counts every unlock before its command is sent', async () => {
    const sites = Object.entries(sources).flatMap(([file, source]) =>
        [...source.matchAll(/'(unlock_credential_store|unlock_auto_keyring_credential_store|user_partitions_unlock_user)'/g)].map(match => {
            const before = source.slice(0, match.index);
            return { file, command: match[1], counted: before.lastIndexOf('noteUnlock();') > before.lastIndexOf('=> {\n') };
        }));
    expect(sites.map(site => site.command).sort()).toEqual(['unlock_auto_keyring_credential_store', 'unlock_credential_store', 'user_partitions_unlock_user']);
    expect(sites.filter(site => !site.counted)).toEqual([]);

    const before = unlockCount();
    bridge.invoke.mockImplementation(async () => { expect(unlockCount()).toBe(before + 1); return {}; });
    await unlockUser(1);
    expect(bridge.invoke).toHaveBeenCalledTimes(1);
});
