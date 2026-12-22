// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement as h } from 'react';
import { createRoot } from 'react-dom/client';
import { expect, it, vi } from 'vitest';
import { TrashTable } from './TrashTable';

vi.mock('../../i18n', () => ({ useTranslation: () => (key: string) => key }));

// The buttons of a row must be in reach whatever the other columns take: the
// S3 trash once had them past the right edge of its dialog.
it('keeps a pinned column at the right edge and gives every extra column its width', async () => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    const host = document.createElement('div');
    document.body.append(host);
    const root = createRoot(host);
    const name = `${'long-folder-name/'.repeat(12)}file.txt`;
    await act(async () => root.render(h(TrashTable, {
        rows: [{ id: '1', name, isDir: false, size: 1, deletedAt: null }],
        showTypeColumn: false,
        extraColumns: [
            { key: 'kind', header: 'Kind', width: 140, render: () => 'kind' },
            { key: 'actions', header: 'Actions', width: 210, pinned: true, render: () => h('button', null, 'Purge') },
        ],
    })));

    const widths = [...host.querySelectorAll('col')].map(col => parseInt(col.style.width, 10));
    expect(widths.slice(-3)).toEqual([140, 210, 40]);
    expect(parseInt(host.querySelector('table')!.style.width, 10)).toBe(widths.reduce((a, b) => a + b, 0));

    const actions = host.querySelector('tbody button')!.closest('td')!;
    expect(actions.className).toContain('sticky');
    expect(actions.style.right).toBe('40px');
    const [kind] = [...host.querySelectorAll('tbody td')].filter(td => td.textContent === 'kind');
    expect(kind.className).not.toContain('sticky');
    expect(host.querySelector(`[title="${name}"]`)).not.toBeNull();
    await act(async () => root.unmount());
    host.remove();
});
