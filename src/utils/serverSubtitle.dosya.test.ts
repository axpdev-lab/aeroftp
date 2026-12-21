// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import { getServerSubtitle } from './serverSubtitle';
import type { ServerProfile } from '../types';

const profile = (options?: ServerProfile['options']): ServerProfile => ({
    id: 'p1',
    name: 'Dosya',
    host: 'api.dosya.dev',
    port: 443,
    username: 'api-key',
    protocol: 'dosya',
    providerId: 'dosya',
    options,
});

describe('a native Dosya card', () => {
    it('names the workspace it opens, never the placeholder user', () => {
        expect(getServerSubtitle(profile({ bucket: 'ws_team' }))).toBe('ws_team');
    });

    it('falls back to the API host when the key picks the only workspace', () => {
        expect(getServerSubtitle(profile())).toBe('api.dosya.dev');
        expect(getServerSubtitle(profile({ bucket: '  ' }))).toBe('api.dosya.dev');
    });

    it('collapses to nothing when identifiers are hidden', () => {
        expect(getServerSubtitle(profile({ bucket: 'ws_team' }), { showUsername: false })).toBe('');
    });
});
