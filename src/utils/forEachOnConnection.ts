// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { invoke } from '@tauri-apps/api/core';

/** Runs `act` on each item while the backend keeps the connection it had at the
 *  start: a batch of permanent deletes by path would otherwise go on, on the
 *  same paths of the account that took over. Throws `changed` when it moves. */
export async function forEachOnConnection<T>(
    items: readonly T[],
    changed: string,
    act: (item: T) => Promise<unknown>,
): Promise<void> {
    const connection = () => invoke<number>('provider_connection_generation');
    const start = await connection();
    for (const item of items) {
        if (await connection() !== start) throw new Error(changed);
        await act(item);
    }
}
