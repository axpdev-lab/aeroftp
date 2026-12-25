// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const tauri = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: tauri.invoke }));
vi.mock('../i18n', () => ({ useTranslation: () => (key: string) => key }));
vi.mock('../hooks/useHumanizedLog', () => ({
    useHumanizedLog: () => ({ logRaw: vi.fn(() => 'log-1'), updateEntry: vi.fn() }),
}));

import { S3TrashManager } from './S3TrashManager';

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const S3_ITEMS = [
    {
        key: 'very/long/nested/prefix/deleted.txt',
        display_key: 'very/long/nested/prefix/deleted.txt',
        version_id: 'v-del',
        is_delete_marker: true,
        is_latest: true,
        size: 0,
        last_modified: '2026-12-20T10:00:00Z',
    },
    {
        key: 'very/long/nested/prefix/report.pdf',
        display_key: 'very/long/nested/prefix/report.pdf',
        version_id: 'v-old',
        is_delete_marker: false,
        is_latest: false,
        size: 2048,
        last_modified: '2026-12-19T10:00:00Z',
    },
    {
        key: 'very/long/nested/prefix/report.pdf',
        display_key: 'very/long/nested/prefix/report.pdf',
        version_id: 'v-cur',
        is_delete_marker: false,
        is_latest: true,
        size: 4096,
        last_modified: '2026-12-21T10:00:00Z',
    },
];

describe('the S3 trash manager actions column', () => {
    let host: HTMLDivElement;
    let root: Root;

    beforeEach(() => {
        host = document.createElement('div');
        document.body.appendChild(host);
        root = createRoot(host);
        tauri.invoke.mockImplementation((cmd: string) =>
            Promise.resolve(cmd === 's3_list_trash' ? S3_ITEMS : undefined));
    });

    afterEach(() => {
        act(() => root.unmount());
        host.remove();
        vi.clearAllMocks();
    });

    const flush = () => act(async () => { await Promise.resolve(); await Promise.resolve(); });

    it('pins the actions column at the right edge with width for translated buttons', async () => {
        act(() => root.render(<S3TrashManager onClose={() => {}} />));
        await flush();

        const cols = [...host.querySelectorAll('col')];
        // Second-to-last col is Actions; last col is the 40px column manager.
        const actionsCol = cols[cols.length - 2];
        const managerCol = cols[cols.length - 1];
        const actionsWidth = parseInt(actionsCol.style.width, 10);
        expect(actionsWidth).toBeGreaterThanOrEqual(220);
        expect(parseInt(managerCol.style.width, 10)).toBe(40);

        const headers = [...host.querySelectorAll('thead th')];
        const actionsHeader = headers[headers.length - 2] as HTMLElement;
        expect(actionsHeader.className).toContain('sticky');
        expect(actionsHeader.style.right).toBe('40px');

        const kindHeader = headers[headers.length - 3] as HTMLElement;
        expect(kindHeader.className).not.toContain('sticky');

        // Every row keeps its action buttons inside a sticky cell pinned beside the manager.
        const rows = [...host.querySelectorAll('tbody tr')];
        expect(rows).toHaveLength(3);
        const buttonCounts = rows.map(row => {
            const cells = [...row.querySelectorAll('td')];
            const actionsCell = cells[cells.length - 2] as HTMLElement;
            expect(actionsCell.className).toContain('sticky');
            expect(actionsCell.style.right).toBe('40px');
            return actionsCell.querySelectorAll('button').length;
        });
        expect(buttonCounts).toEqual([2, 2, 1]);
    });
});
