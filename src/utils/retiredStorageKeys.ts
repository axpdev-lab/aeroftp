// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * localStorage keys that older versions wrote and nothing reads any more.
 * Startup asks the browser storage to remove them (best effort: a storage
 * error leaves a key in place), so a retired feature's leftovers are not
 * kept in the app's storage.
 *
 * - `aeroftp-terminal-scrollback`: the terminal saved every tab's output here
 *   in plain text on close (up to 500 KB) and never restored it. Terminal
 *   output can hold secrets, so the copy is removed rather than kept.
 */
export const RETIRED_LOCAL_STORAGE_KEYS: readonly string[] = [
    'aeroftp-terminal-scrollback',
];

export function purgeRetiredLocalStorageKeys(
    getStorage: () => Pick<Storage, 'removeItem'> = () => window.localStorage,
): void {
    // Reading `localStorage` itself throws when the webview denies storage:
    // this runs before the first render, so nothing here may throw.
    let storage: Pick<Storage, 'removeItem'>;
    try {
        storage = getStorage();
    } catch {
        return;
    }
    for (const key of RETIRED_LOCAL_STORAGE_KEYS) {
        try {
            storage.removeItem(key);
        } catch {
            // Storage unavailable: nothing to purge.
        }
    }
}
