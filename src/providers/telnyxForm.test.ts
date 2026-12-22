// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import { readFileSync } from 'fs';
import { fileURLToPath } from 'url';
import path from 'path';
import { getProviderById, s3PresetCredentialLabel } from './registry';
import { telnyxFormCredentials, telnyxProfileLabel } from '../types';

const here = path.dirname(fileURLToPath(import.meta.url));
const connectionScreen = readFileSync(path.join(here, '../components/ConnectionScreen.tsx'), 'utf8');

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
