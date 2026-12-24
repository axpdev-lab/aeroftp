// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/** What the My Servers card and list row draw for each quota answer. */
import { act, createElement as h, type ComponentProps } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import type { ServerProfile } from '../../types';
import type { QuotaAnswer } from '../../utils/quotaView';
import { ServerCard } from './ServerCard';
import { MyServersTableRow } from './MyServersTableRow';

vi.mock('@tauri-apps/api/core', () => ({ invoke: async () => undefined }));
vi.mock('../../i18n', () => ({ useTranslation: () => (key: string) => key }));
vi.mock('../../hooks/useCardLayout', () => ({ useCardLayout: () => 'detailed' }));

const at = '2026-12-24T10:00:00Z';
type Profile = ServerProfile & { lastQuotaStatus?: QuotaAnswer };
const profile = (extra: Partial<Profile>): Profile => ({
    id: 'fixture', name: 'Fixture', protocol: 'webdav', host: 'dav.example.test', port: 443, username: 'fixture', options: {}, ...extra,
} as Profile);
const unsupported: QuotaAnswer = { state: 'unsupported', checked_at: at };

let root: Root; let host: HTMLDivElement;
beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    host = document.createElement('div'); document.body.append(host); root = createRoot(host);
});
afterEach(async () => { await act(async () => root.unmount()); host.remove(); });

const noop = () => undefined;
const common = { isConnecting: false, credentialsMasked: false, isFavorite: false, onConnect: noop, onEdit: noop, onDuplicate: noop, onDelete: noop, onToggleFavorite: noop };

async function card(server: Profile) {
    await act(async () => root.render(h(ServerCard, { ...common, server } as unknown as ComponentProps<typeof ServerCard>)));
    return { text: host.textContent ?? '', bars: host.querySelectorAll('.h-1').length, fills: host.querySelectorAll('.h-1 > div').length };
}
async function row(server: Profile) {
    const orderedColumns = (['used', 'total', 'pct'] as const).map(id => ({ id, labelKey: id, defaultWidth: 80, minWidth: 40 }));
    await act(async () => root.render(h('table', null, h('tbody', null,
        h(MyServersTableRow, { ...common, server, index: 0, orderedColumns } as unknown as ComponentProps<typeof MyServersTableRow>)))));
    return [...host.querySelectorAll('td')].map(td => ({ text: td.textContent ?? '', title: td.getAttribute('title') ?? td.querySelector('[title]')?.getAttribute('title') ?? '' }));
}

it('draws no quota on a server that answered it has none', async () => {
    const server = profile({ lastQuotaStatus: unsupported });
    expect(await card(server)).toMatchObject({ bars: 0 });
    expect(host.textContent).not.toContain('introHub.quotaLabel');
    const cells = await row(server);
    expect(cells.map(c => c.text)).toEqual(['-', '-', '-']);
    expect(cells.every(c => !c.title.includes('storageQuotaUnavailable'))).toBe(true);
});

it('keeps the placeholder until the server was asked', async () => {
    expect((await card(profile({}))).text).toContain('introHub.quotaLabel');
    const cells = await row(profile({}));
    expect(cells.map(c => c.text)).toEqual(['…', '…', '…']);
    expect(cells[0].title).toContain('storageQuotaUnavailable');
});

it('shows the used space alone when no total is known', async () => {
    const server = profile({ lastQuota: { used: 26, total: 0, fetched_at: at, usedSource: 'api' } });
    const shown = await card(server);
    expect(shown.text).toContain('26 B');
    expect(shown.text).not.toContain('∞');
    expect(host.querySelector('[title*="storageNoCapReported"]')).not.toBeNull();
    expect(shown.bars).toBe(0);
    const cells = await row(server);
    expect(cells.map(c => c.text)).toEqual(['26 B', '-', '-']);
    expect(cells[0].title).toContain('storageNoCapReported');
});

it('draws the manual total on a server without a quota', async () => {
    const server = profile({ options: { manualTotalBytes: 1024 }, lastQuotaStatus: unsupported } as Partial<Profile>);
    expect(await card(server)).toMatchObject({ bars: 1, fills: 0 });
    expect(host.textContent).toContain('- / 1 KB');
    expect((await row(server)).map(c => c.text)).toEqual(['-', '1 KB', '-']);
});

it('still draws a filled bar for used and total', async () => {
    const server = profile({ lastQuota: { used: 512, total: 1024, fetched_at: at, usedSource: 'api' } });
    expect(await card(server)).toMatchObject({ bars: 1, fills: 1 });
    expect((await row(server)).map(c => c.text)).toEqual(['512 B', '1 KB', '50%']);
});
