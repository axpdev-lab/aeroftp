// SPDX-License-Identifier: GPL-3.0-or-later
import { beforeEach, describe, expect, it, vi } from 'vitest';

const connection = vi.hoisted(() => ({ generation: 1 }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn(async () => connection.generation) }));

import { forEachOnConnection } from './forEachOnConnection';

describe('forEachOnConnection', () => {
    beforeEach(() => { connection.generation = 1; });

    it('acts on every item while the connection stays', async () => {
        const done: string[] = [];
        await forEachOnConnection(['/a', '/b'], 'changed', async path => { done.push(path); });
        expect(done).toEqual(['/a', '/b']);
    });

    it('leaves the rest alone once another connection took over', async () => {
        const done: string[] = [];
        await expect(forEachOnConnection(['/a', '/b', '/c'], 'changed', async path => {
            done.push(path);
            connection.generation = 2;
        })).rejects.toThrow('changed');
        expect(done).toEqual(['/a']);
    });
});
