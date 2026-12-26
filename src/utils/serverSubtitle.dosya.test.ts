// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import { getServerSubtitle } from './serverSubtitle';
import type { ServerProfile } from '../types';
import { dosyaWorkspace, withDosyaWorkspace } from './storageDedup';
import formSource from '../components/ConnectionScreen.tsx?raw';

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
        expect(getServerSubtitle(profile({ bucket: 'ws_team' }), { credentialsMasked: true, showUsername: false })).toBe('');
    });

    it('masks the workspace when credentials are masked', () => {
        expect(getServerSubtitle(profile({ bucket: 'ws_team' }), { credentialsMasked: false })).toBe('ws_team');
        expect(getServerSubtitle(profile({ bucket: 'ws_team' }), { credentialsMasked: true })).toBe('ws_***');
        expect(getServerSubtitle(profile(), { credentialsMasked: true })).toBe('api***');
    });
});

describe('the workspace of a native Dosya profile', () => {
    // A profile of the CLI or a launch URL keeps it in `workspace_id`, which
    // the backend reads before the `bucket` the form used to show and write.
    it('is read where the backend reads it first', () => {
        expect(getServerSubtitle(profile({ workspace_id: 'ws_cli', bucket: 'ws_old' }))).toBe('ws_cli');
        expect(dosyaWorkspace({ workspace: 'ws_url' })).toBe('ws_url');
        expect(dosyaWorkspace({ bucket: 'ws_form' })).toBe('ws_form');
    });

    it('is changed in every place it is read from', () => {
        const changed = withDosyaWorkspace({ workspace_id: 'ws_cli', workspace: 'ws_url', manualTotalBytes: 5 }, ' ws_new ');
        expect(JSON.parse(JSON.stringify(changed))).toEqual({ workspace_id: 'ws_new', bucket: 'ws_new', manualTotalBytes: 5 });
        expect(dosyaWorkspace(withDosyaWorkspace(changed, ''))).toBeUndefined();
        expect(dosyaWorkspace(withDosyaWorkspace({}, '\u0085ws_nel\u0085'))).toBe('ws_nel');
        expect(dosyaWorkspace(withDosyaWorkspace({}, '\u0085'))).toBeUndefined();
    });

    it('is what the form shows and writes', () => {
        expect(formSource).toContain("value={dosyaWorkspace(connectionParams.options) ?? ''}");
        expect(formSource).toContain('options: withDosyaWorkspace(connectionParams.options, e.target.value)');
    });
});
