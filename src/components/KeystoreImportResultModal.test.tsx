// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { expect, it, vi } from 'vitest';
import { KeystoreImportResultModal } from './KeystoreImportResultModal';
import app from '../App.tsx?raw';

vi.mock('../i18n', () => ({ useTranslation: () => (key: string) => key }));
vi.mock('../hooks/useDraggableModal', () => ({ useDraggableModal: () => ({}) }));

it('keeps the translated account restore warning and its details in the restart dialog', () => {
    const result = {
        imported: 1, skipped: 0, requiresRestart: true,
        profileDecisionsError: 'PARTITION_NOT_RESTORED: said by the translation\nfailed to put back key_42',
    };
    const html = renderToStaticMarkup(<KeystoreImportResultModal result={result} onClose={() => {}} />);
    expect(html).toContain('settings.keystorePartitionNotRestored');
    expect(html).toContain('failed to put back key_42');
    expect(html).not.toContain('said by the translation');
});

it('translates both file import error titles', () => {
    expect(app.match(/notify\.error\(\s*t\('settings.importFailed'\)/g) ?? []).toHaveLength(2);
});
