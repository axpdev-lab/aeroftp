// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { describe, expect, it } from 'vitest';
import { UnstableProviderNotice } from './UnstableProviderNotice';
import noticeSource from './UnstableProviderNotice.tsx?raw';
import { I18nProvider } from '../i18n';
import en from '../i18n/locales/en.json';
import it_ from '../i18n/locales/it.json';
import { getProviderById, PROVIDERS } from '../providers/registry';
import { withoutComments } from '../utils/jsxTag';

// `stable: false` means only that AeroFTP has not fully tested a provider yet.
// The notice used to be a red "Experimental provider" alert saying the service
// "may be unavailable", which blamed a third party for what was our own
// testing status, right above the field where the user types credentials.

describe('the notice for a provider not fully tested yet', () => {
    it('is a mild beta notice, not a red alert', () => {
        const code = withoutComments(noticeSource);
        expect(code).toContain('amber');
        expect(code).not.toMatch(/\bred-\d/);
        expect(code).not.toContain('role="alert"');
    });

    it('says our support is new and does not blame the provider', () => {
        for (const locale of [en, it_]) {
            const { unstableTitle, unstableBody } = locale.translations.connection;
            expect(unstableTitle).toBe('Beta');
            expect(unstableBody).toContain('{provider}');
            expect(unstableBody).toContain('AeroFTP');
        }
        const body = en.translations.connection.unstableBody;
        expect(body).not.toMatch(/unavailable|no fault|not stable/i);
    });

    it('shows only for the providers never tried on a live account', () => {
        // No account was available for GMX and mail.com. Native Dosya left
        // the beta after its live tests (docs/TESTING.md).
        const notice = (id: string) =>
            renderToStaticMarkup(
                createElement(I18nProvider, null, createElement(UnstableProviderNotice, { provider: getProviderById(id) })),
            );
        const beta = PROVIDERS.map(({ id }) => id).filter((id) => notice(id) !== '');
        expect(beta.sort()).toEqual(['gmx-webdav', 'mailcom-webdav']);
        expect(notice('gmx-webdav')).toContain('role="status"');
        expect(getProviderById('dosya')).toBeDefined();
        expect(notice('dosya')).toBe('');
    });
});
