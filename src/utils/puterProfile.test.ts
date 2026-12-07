// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import { isLegacyPuterTokenProfile, legacyPuterProfileForEdit, PUTER_HOST_TEMPLATE, PUTER_PROVIDER_ID } from './puterProfile';

describe('legacyPuterProfileForEdit', () => {
    it('moves the account from the host into the username field and keeps its case', () => {
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, 'https://dav.puter.com/AeroFTP', '-token')).toEqual({
            server: PUTER_HOST_TEMPLATE,
            username: 'AeroFTP',
        });
    });

    it('takes the single path segment, with a trailing slash', () => {
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, 'https://dav.puter.com/AeroFTP/', '-token')?.username).toBe('AeroFTP');
    });

    it('returns null for a subpath: rewriting the host to the template would drop the custom root', () => {
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, 'https://dav.puter.com/AeroFTP/Documents', '-token')).toBeNull();
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, 'https://dav.puter.com/AeroFTP/Documents/Sub', '-token')).toBeNull();
    });

    it('returns null for a profile already in the new form', () => {
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, PUTER_HOST_TEMPLATE, 'AeroFTP')).toBeNull();
    });

    it('returns null for -token on the template host, where no account can be recovered', () => {
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, PUTER_HOST_TEMPLATE, '-token')).toBeNull();
    });

    it('returns null for another provider id', () => {
        expect(legacyPuterProfileForEdit('nextcloud', 'https://dav.puter.com/AeroFTP', '-token')).toBeNull();
        expect(legacyPuterProfileForEdit(undefined, 'https://dav.puter.com/AeroFTP', '-token')).toBeNull();
    });

    it('returns null for a non-Puter host', () => {
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, 'https://example.com/AeroFTP', '-token')).toBeNull();
    });

    it('returns null for an empty or garbage host', () => {
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, '', '-token')).toBeNull();
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, undefined, '-token')).toBeNull();
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, 'not a url', '-token')).toBeNull();
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, 'https://dav.puter.com/%E0%A4%A', '-token')).toBeNull();
    });

    it('decodes a percent-encoded account', () => {
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, 'https://dav.puter.com/Ali%20ce', '-token')?.username).toBe('Ali ce');
    });

    it('returns null when the path account is -token or empty', () => {
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, 'https://dav.puter.com/-token', '-token')).toBeNull();
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, 'https://dav.puter.com/', '-token')).toBeNull();
    });

    it('converts only the canonical endpoint: an explicit port, a subdomain or a query is left as it is', () => {
        // The template cannot express these, so converting would silently move
        // the connection (e.g. port 8443 back to 443 when the profile port is 443).
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, 'https://dav.puter.com:8443/AeroFTP', '-token')).toBeNull();
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, 'https://eu.dav.puter.com/AeroFTP', '-token')).toBeNull();
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, 'https://dav.puter.com/AeroFTP?region=eu', '-token')).toBeNull();
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, 'https://dav.puter.com/AeroFTP#root', '-token')).toBeNull();
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, 'http://dav.puter.com/AeroFTP', '-token')).toBeNull();
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, 'https://user:pw@dav.puter.com/AeroFTP', '-token')).toBeNull();
    });

    it('still converts the canonical endpoint written with its default port or in upper case', () => {
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, 'https://dav.puter.com:443/AeroFTP', '-token')).toEqual({
            server: PUTER_HOST_TEMPLATE,
            username: 'AeroFTP',
        });
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, 'https://DAV.Puter.com/AeroFTP', '-token')?.username).toBe('AeroFTP');
    });
});

describe('legacyPuterProfileForEdit, accounts the new form cannot carry', () => {
    it('keeps a profile whose path account decodes to an email: the backend refuses @ in the new form', () => {
        // Returning null leaves both fields as saved (host with %40, user -token),
        // and the backend keeps sending -token for that profile.
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, 'https://dav.puter.com/a%40b', '-token')).toBeNull();
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, 'https://dav.puter.com/a@b', '-token')).toBeNull();
    });

    it('keeps a profile whose account the template cannot rebuild into the same path', () => {
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, 'https://dav.puter.com/a%2Fb', '-token')).toBeNull();
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, 'https://dav.puter.com/%41lice', '-token')).toBeNull();
    });

    it('still converts an account the template rebuilds exactly, encoded space included', () => {
        expect(legacyPuterProfileForEdit(PUTER_PROVIDER_ID, 'https://dav.puter.com/Ali%20ce', '-token')).toEqual({
            server: PUTER_HOST_TEMPLATE,
            username: 'Ali ce',
        });
    });
});

describe('isLegacyPuterTokenProfile', () => {
    it('is true only for Puter with the -token wire user', () => {
        expect(isLegacyPuterTokenProfile(PUTER_PROVIDER_ID, '-token')).toBe(true);
        expect(isLegacyPuterTokenProfile(PUTER_PROVIDER_ID, ' -token ')).toBe(true);
        expect(isLegacyPuterTokenProfile(PUTER_PROVIDER_ID, 'alice')).toBe(false);
        expect(isLegacyPuterTokenProfile(PUTER_PROVIDER_ID, undefined)).toBe(false);
        expect(isLegacyPuterTokenProfile('nextcloud', '-token')).toBe(false);
    });
});
