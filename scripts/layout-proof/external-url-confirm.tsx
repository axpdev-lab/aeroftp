// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// Harness for scripts/layout-proof/external-url-confirm.mjs: renders the real
// ExternalUrlConfirm with the app's real stylesheet (Tailwind compiled by the
// repo's Vite + PostCSS config) and a 10k-character destination path. Not
// imported by the app and not part of the production build.

import React from 'react';
import ReactDOM from 'react-dom/client';
import '../../src/styles.css';
import { I18nProvider } from '../../src/i18n';
import { ExternalUrlConfirm } from '../../src/components/ExternalUrlConfirm';
import type { OpenRequest } from '../../src/types';

const segments: string[] = [];
for (let i = 0; segments.join('/').length < 10_000; i++) segments.push(`very-long-folder-name-${i}`);
const longPath = '/' + segments.join('/');

// Cleartext FTP with no matched profile: the insecure warning and the
// password input are both shown, the tallest non-scrolling content.
const request: OpenRequest = {
    kind: 'remoteUrl', path: `ftp://alice@example.com${longPath}`, folder: longPath, name: '',
    isDir: true, protocol: 'ftp', server: 'example.com', port: 21, username: 'alice',
    initialPath: longPath, origin: 'urlHandler',
};

const events: string[] = [];
(window as unknown as Record<string, unknown>).__proof = { pathLength: longPath.length, events };

ReactDOM.createRoot(document.getElementById('root') as HTMLElement).render(
    <React.StrictMode>
        <I18nProvider initialLanguage="en">
            <ExternalUrlConfirm
                request={request}
                matchedProfileName={null}
                matchedProfileId={null}
                onConfirm={() => events.push('confirm')}
                onCancel={() => events.push('cancel')}
            />
        </I18nProvider>
    </React.StrictMode>,
);
