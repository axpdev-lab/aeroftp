// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// Harness for scripts/layout-proof/external-url-confirm.mjs: renders the real
// ExternalUrlConfirm with the app's real stylesheet (Tailwind compiled by the
// repo's Vite + PostCSS config) and a 10k-character destination path. With
// `?case=region` the link is an S3 one whose stated region is a long text
// that contradicts its host, so the region conflict warning is shown too. Not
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

const proofCase = new URLSearchParams(window.location.search).get('case') === 'region' ? 'region' : 'path';
// A stated region of about 4,000 characters, in words so it wraps over many lines.
const longRegion = Array.from({ length: 400 }, (_, i) => `eu-west-${i}`).join(' ');

// Cleartext FTP with no matched profile: the insecure warning and the
// password input are both shown, the tallest non-scrolling content. The
// region case: an S3 link (no profile, so the access key and password
// inputs) whose long stated region contradicts its host.
const request: OpenRequest = proofCase === 'region'
    ? {
        kind: 'remoteUrl', path: `s3://AKID@s3.eu-west-1.amazonaws.com${longPath}`, folder: longPath, name: '',
        isDir: true, protocol: 's3', server: 's3.eu-west-1.amazonaws.com', port: 443, username: '',
        providerId: 'amazon-s3', options: { bucket: 'b1', region: longRegion },
        initialPath: longPath, origin: 'urlHandler',
    }
    : {
        kind: 'remoteUrl', path: `ftp://alice@example.com${longPath}`, folder: longPath, name: '',
        isDir: true, protocol: 'ftp', server: 'example.com', port: 21, username: 'alice',
        initialPath: longPath, origin: 'urlHandler',
    };

const events: string[] = [];
(window as unknown as Record<string, unknown>).__proof = { case: proofCase, pathLength: longPath.length, regionLength: longRegion.length, events };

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
