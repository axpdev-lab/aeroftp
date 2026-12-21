// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import { deleteMovesToTrash } from './types';
import appSource from './App.tsx?raw';

// The remote file menu names Delete after what the backend does: a provider
// whose delete is a soft delete gets "Move to Trash".
describe('deleteMovesToTrash', () => {
    it('is true for every provider whose backend delete moves to its trash', () => {
        for (const p of ['dosya', 'googledrive', 'mega', 'zohoworkdrive', 'opendrive', 'jottacloud'] as const) {
            expect(deleteMovesToTrash(p), p).toBe(true);
        }
    });

    it('is false where Delete removes the item, and with no connection', () => {
        for (const p of ['ftp', 'sftp', 's3', 'webdav', 'github', undefined, null] as const) {
            expect(deleteMovesToTrash(p), String(p)).toBe(false);
        }
    });

    it('labels the menu entry from that check', () => {
        expect(appSource).toContain("label: deleteMovesToTrash(currentProtocol) ? t('contextMenu.moveToTrash')");
    });
});
