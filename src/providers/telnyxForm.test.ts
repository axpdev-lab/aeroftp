// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import { afterEach, describe, expect, it, vi } from 'vitest';
import { transformWithOxc } from 'vite';
import { readFileSync } from 'fs';
import { fileURLToPath } from 'url';
import path from 'path';
import { getProviderById, s3PresetCredentialLabel } from './registry';
import { type ServerProfile, shownConnectionUsername, shownUsername, telnyxFormCredentials, telnyxProfileLabel } from '../types';
import { getServerSubtitle } from '../utils/serverSubtitle';
import { buildContextBlock } from '../components/DevTools/aiChatSystemPrompt';

const here = path.dirname(fileURLToPath(import.meta.url));
const connectionScreen = readFileSync(path.join(here, '../components/ConnectionScreen.tsx'), 'utf8');
const app = readFileSync(path.join(here, '../App.tsx'), 'utf8');

describe('Telnyx form asks only the API key', () => {
    it('declares no username field and names the secret as the API key', () => {
        const fields = getProviderById('telnyx')?.fields ?? [];
        expect(fields.some((f) => f.key === 'username')).toBe(false);
        expect(fields.find((f) => f.key === 'password')?.label).toBe('Telnyx API Key');
    });

    it('labels the profile like an import does, never with the key', async () => {
        // The Rust `telnyx_profile_label("KEY123")` pins the same value.
        await expect(telnyxProfileLabel('KEY123')).resolves.toBe('telnyx-b80026d579eb');
        await expect(telnyxProfileLabel('  KEY123 ')).resolves.toBe('telnyx-b80026d579eb');
        await expect(telnyxProfileLabel('KEY124')).resolves.not.toBe('telnyx-b80026d579eb');
        await expect(telnyxProfileLabel('   ')).resolves.toBe('');
    });

    it('hides the username input for Telnyx and fills it from the key', () => {
        expect(connectionScreen).toMatch(/const telnyxKeyOnly = protocol === 's3' && credentialProvider\?\.id === 'telnyx';/);
        expect(connectionScreen).toMatch(/\{!telnyxKeyOnly && \(\s*<div>\s*\{renderUsernameLabel\(\)\}/);
        expect(connectionScreen).toMatch(/telnyxFormCredentials\(username, password\)/);
    });

    it('moves a key saved as the username and never loses it', async () => {
        const key = { username: 'telnyx-b80026d579eb', password: 'KEY123' };
        await expect(telnyxFormCredentials('', 'KEY123')).resolves.toEqual(key);
        await expect(telnyxFormCredentials('KEY123', '')).resolves.toEqual(key);
        await expect(telnyxFormCredentials('KEY123', 'dummy')).resolves.toEqual(key);
        // Two keys: the one the backend signs with is kept.
        await expect(telnyxFormCredentials('KEY123', 'KEY999')).resolves.toEqual(key);
        await expect(telnyxFormCredentials('telnyx-000000000000', 'KEY123')).resolves.toEqual(key);
        await expect(telnyxFormCredentials('mine', 'KEY123')).resolves.toEqual(key);
        // No key typed, or two values that do not look like one: nothing is written.
        await expect(telnyxFormCredentials('telnyx-b80026d579eb', ' ')).resolves.toBeNull();
        await expect(telnyxFormCredentials('mine', 'dummy')).resolves.toBeNull();
    });
});

describe('saving a Telnyx key before its label arrived', () => {
    afterEach(() => { vi.restoreAllMocks(); });

    it('waits for the digest and saves the label of the key in the form', async () => {
        // The part of `saveToServers` that decides what is written, as it is in
        // the form: the previous key's label is still in `username`.
        const from = connectionScreen.indexOf('const telnyxCredentials = ');
        const to = connectionScreen.indexOf('// MTP save requires a fingerprint', from);
        expect(from).toBeGreaterThan(-1);
        expect(to).toBeGreaterThan(from);
        const { code: body } = await transformWithOxc(
            `async function save() { ${connectionScreen.slice(from, to)} return { username: normalizedParams.username, password: passwordToSave }; }`,
            'save.ts',
        );
        const save = new Function(
            'telnyxKeyOnly', 'telnyxFormCredentials', 'connectionParams', 'protocol', 'connectionProfileDefaults',
            `${body}\nreturn save();`,
        );
        const digest = crypto.subtle.digest.bind(crypto.subtle);
        let release = () => {};
        const held = new Promise<void>((resolve) => { release = resolve; });
        vi.spyOn(crypto.subtle, 'digest').mockImplementation(async (algorithm, data) => {
            await held;
            return digest(algorithm, data);
        });
        const params = { username: 'telnyx-000000000000', password: 'KEY123', server: 's', port: 443, providerId: 'telnyx' };
        let saved: { username: string; password: string } | undefined;
        const saving = save(true, telnyxFormCredentials, params, 's3', () => ({}))
            .then((written: { username: string; password: string }) => { saved = written; });
        await new Promise((resolve) => { setTimeout(resolve, 0); });
        expect(saved).toBeUndefined();
        release();
        await saving;
        expect(saved).toEqual({ username: 'telnyx-b80026d579eb', password: 'KEY123' });
        // The other presets save what the form holds, with no digest at all.
        await expect(save(false, telnyxFormCredentials, params, 's3', () => ({})))
            .resolves.toEqual({ username: 'telnyx-000000000000', password: 'KEY123' });
    });

    it('stores that key, on an edit and on a new profile', () => {
        expect(connectionScreen).toContain('await tryStoreCredential(`server_${editingProfileId}`, passwordToSave, credentials.write)');
        expect(connectionScreen).toMatch(/tryStoreCredential\(`server_\$\{newId\}`, passwordToSave, credentials\.write\);\s+const filenKeyStored = await stashFilenApiKey\(newId/);
    });
});

describe('S3 preset credential labels', () => {
    it('shows the vendor term and keeps the generic label otherwise', () => {
        expect(s3PresetCredentialLabel(getProviderById('backblaze'), 'username')).toBe('Key ID');
        expect(s3PresetCredentialLabel(getProviderById('backblaze'), 'password')).toBe('Application Key');
        expect(s3PresetCredentialLabel(getProviderById('telnyx'), 'password')).toBe('Telnyx API Key');
        expect(s3PresetCredentialLabel(getProviderById('amazon-s3'), 'username')).toBeUndefined();
        // Labels that only restate the generic one keep the translated generic label.
        expect(s3PresetCredentialLabel(getProviderById('tigris'), 'username')).toBeUndefined();
        expect(s3PresetCredentialLabel(getProviderById('filen-desktop-s3'), 'username')).toBeUndefined();
        expect(s3PresetCredentialLabel(getProviderById('filen-desktop-s3'), 'password')).toBeUndefined();
        expect(s3PresetCredentialLabel(null, 'password')).toBeUndefined();
    });

    it('is what the form reads for both S3 credential labels', () => {
        expect(connectionScreen).toContain("if (protocol === 's3') return s3PresetCredentialLabel(credentialProvider, 'username') ?? t('connection.accessKeyId');");
        expect(connectionScreen).toContain("if (protocol === 's3') return s3PresetCredentialLabel(credentialProvider, 'password') ?? t('connection.secretAccessKey');");
        expect(connectionScreen).toContain("placeholder={protocol === 's3' && passwordField?.placeholder ? presetText(passwordField.placeholder) : t('connection.passwordPlaceholder')}");
    });
});

describe('a Telnyx key saved as the user name', () => {
    const profile = (over: Partial<ServerProfile>): ServerProfile => ({
        id: 'p', name: 'p', host: '', port: 443, username: 'KEY123', protocol: 's3', ...over,
    });
    it.each([
        { providerId: 'telnyx' },
        { providerId: 'custom-s3', host: 'eu-central-1.telnyxcloudstorage.com' },
        { options: { endpoint: 'https://us-central-1.telnyxcloudstorage.com' } },
    ])('never shows whole in the lists, masked or not (%o)', (over) => {
        expect(shownUsername(profile(over))).toBe('KEY***');
        for (const credentialsMasked of [true, false]) {
            expect(getServerSubtitle(profile(over), { credentialsMasked })).toBe('KEY***');
        }
    });
    it('never reaches the model or the debug panel from an open connection', () => {
        const live = {
            server: '', username: 'KEY123', password: '', protocol: 's3' as const, providerId: 'custom-s3',
            options: { endpoint: 'https://us-central-1.telnyxcloudstorage.com' },
        };
        const prompt = buildContextBlock({
            isConnected: true, providerType: 's3', serverUser: shownConnectionUsername(live),
        } as Parameters<typeof buildContextBlock>[0]);
        expect(prompt).toContain('- User: KEY***');
        expect(prompt).not.toContain('KEY123');
        expect(shownConnectionUsername({ ...live, options: { endpoint: 'https://s3.example.com' } })).toBe('KEY123');
        // The two places App.tsx hands the name of the open connection to.
        expect(app).toContain('serverUser={shownConnectionUsername(liveConnectionParams)}');
        expect(app).toMatch(/<DebugPanel[\s\S]{0,400}username: shownConnectionUsername\(liveConnectionParams\),/);
    });
    it('leaves a label, a typed name and other providers as saved', () => {
        expect(shownUsername(profile({ providerId: 'telnyx', username: 'telnyx-b80026d579eb' }))).toBe('telnyx-b80026d579eb');
        expect(shownUsername(profile({ providerId: 'telnyx', username: 'mine' }))).toBe('mine');
        expect(shownUsername(profile({ providerId: 'wasabi' }))).toBe('KEY123');
        expect(shownUsername(profile({ providerId: 'telnyx', protocol: 'sftp' }))).toBe('KEY123');
    });
});
