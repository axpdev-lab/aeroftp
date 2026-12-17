// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';

/** Source read through Vite's raw glob, like the other source-scanning pins. */
const SOURCES = import.meta.glob(['../components/ConnectionScreen.tsx'], {
    query: '?raw',
    import: 'default',
    eager: true,
}) as Record<string, string>;

const CONNECTION_SCREEN = Object.values(SOURCES)[0] ?? '';

/** The edit loader: from the legacy Puter normalization to the keyfile hydration that follows the secret load. */
function editLoader(): string {
    const start = CONNECTION_SCREEN.indexOf('legacyPuterProfileForEdit(profile.providerId');
    const end = CONNECTION_SCREEN.indexOf('Tier 1: hydrate the stored keyfile PATH', start);
    if (start < 0 || end < 0) throw new Error('edit loader markers not found in ConnectionScreen.tsx');
    return CONNECTION_SCREEN.slice(start, end);
}

describe('legacy Puter profile edit, across the vaulted-secret hydration', () => {
    it('both form updates use the normalized server and username, never the raw profile fields', () => {
        // A legacy Puter profile with a vaulted token is shown in the new form
        // first, then updated again once get_credential resolves. If that second
        // update wrote profile.host / profile.username back, the settled form
        // would show -token and Save would not convert the profile.
        const loader = editLoader();
        const updates = loader.split('onConnectionParamsChange({').slice(1);
        expect(updates.length).toBe(2);
        for (const update of updates) {
            const body = update.slice(0, update.indexOf('});'));
            expect(body).toContain('server: editServer');
            expect(body).toContain('username: editUsername');
            expect(body).not.toMatch(/server:\s*profile\.host/);
            expect(body).not.toMatch(/username:\s*profile\.username/);
        }
    });
});
