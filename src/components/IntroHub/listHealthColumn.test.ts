// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * The compact / detailed layout belongs to the cards. The My Servers list has
 * its own Health column, so a visible column shows the probe result, offers the
 * retry and keeps the scan running whatever the card layout is.
 */
import { act, createElement as h } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { MyServersPanel } from './MyServersPanel';
import type { ServerProfile } from '../../types';

const state = vi.hoisted(() => ({
    profiles: [] as ServerProfile[],
    layout: 'compact' as 'compact' | 'detailed',
    healthColumn: true,
    scan: vi.fn(async (..._args: unknown[]) => {}),
}));
vi.mock('@tauri-apps/api/core', () => ({ invoke: async (name: string) => name === 'peer_friends_list' ? [] : undefined }));
vi.mock('../../i18n', () => ({ useTranslation: () => (key: string) => key }));
vi.mock('../../utils/serverProfileStore', () => ({
    loadSavedServerProfiles: async () => state.profiles, loadSavedServerProfilesStrict: async () => state.profiles,
    storeSavedServerProfiles: vi.fn(), mergeSavedServerProfile: async () => state.profiles,
    savedProfilesGeneration: () => 0, PROFILES_CHANGED_EVENT: 'aeroftp-profiles-changed',
    SERVERS_IMPORTED_EVENT: 'aeroftp-servers-imported',
}));
vi.mock('../../utils/userPartitions', () => ({ getUnlockStatus: async () => ({ isUnlocked: true, activeUserId: 1, unlockedUserId: 1 }), listUsers: async () => [], accountChangeGeneration: () => 0 }));
vi.mock('../../utils/favoriteServers', () => ({ loadFavoriteServers: async () => [], saveFavoriteServers: vi.fn() }));
vi.mock('../../utils/serverGroups', () => ({ loadServerGroups: async () => [], saveServerGroups: vi.fn(), newServerGroupId: vi.fn(), pruneServerFromGroups: vi.fn(), reorderServerGroups: vi.fn() }));
vi.mock('../../utils/secureStorage', async (importOriginal) => ({
    ...await importOriginal<typeof import('../../utils/secureStorage')>(),
    secureGetWithFallback: async () => ({ ui_settings: { my_servers_table: { visibility: { health: state.healthColumn } } } }),
}));
vi.mock('../../hooks/useActivityLog', () => ({ useActivityLog: () => ({ log: vi.fn() }) }));
vi.mock('../../hooks/useStorageThresholds', async (importOriginal) => ({
    ...await importOriginal<typeof import('../../hooks/useStorageThresholds')>(),
    useStorageThresholds: () => ({ thresholds: { warn: 80, critical: 95 } }),
}));
vi.mock('../../hooks/useMyServersDensity', () => ({ useMyServersDensity: () => ({ density: 'normal', setDensity: vi.fn() }) }));
vi.mock('../../hooks/useAeroShareEnabled', () => ({ useAeroShareEnabled: () => false }));
vi.mock('../../hooks/usePeerDriveStates', () => ({ usePeerDriveStates: () => ({ states: new Map(), refresh: vi.fn() }) }));
vi.mock('../../hooks/useDeviceAttachState', () => ({ useDeviceAttachState: () => ({ attachedProfileIds: new Set(), refresh: vi.fn() }) }));
vi.mock('../../hooks/useProviderHealth', () => ({
    useProviderHealth: () => ({ getStatus: () => ({ status: 'up', latencyMs: 12 }), scanItems: state.scan }),
}));
vi.mock('../../hooks/useCardLayout', () => ({ useCardLayout: () => state.layout }));
vi.mock('../../hooks/useMyServersBreakdown', () => ({ useMyServersBreakdown: () => ({ breakdown: false, setBreakdown: vi.fn() }) }));
vi.mock('../../hooks/useResponsiveColumns', () => ({ useResponsiveColumns: () => [3, vi.fn()] }));
vi.mock('./MyServersToolbar', () => ({ MyServersToolbar: () => null }));
vi.mock('./MyServersSidebar', () => ({ MyServersSidebar: () => null }));
vi.mock('./MyServersTableFooter', () => ({ MyServersTableFooter: () => null }));

let root: Root; let host: HTMLDivElement;
beforeEach(() => {
    vi.useFakeTimers();
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    localStorage.clear(); localStorage.setItem('aeroftp-intro-view-mode', 'list');
    state.scan.mockClear(); state.layout = 'compact'; state.healthColumn = true;
    state.profiles = [{ id: 'fixture', name: 'Fixture', protocol: 'sftp', host: 'fixture.invalid', port: 22, username: 'fixture' } as ServerProfile];
    host = document.createElement('div'); document.body.append(host); root = createRoot(host);
});
afterEach(async () => { await act(async () => root.unmount()); host.remove(); vi.useRealTimers(); });

async function mount() {
    await act(async () => root.render(h(MyServersPanel, { onConnect: vi.fn(), onEdit: vi.fn(), onQuickConnect: vi.fn() })));
    // Past the initial batched probe (800 ms) and the follow-up scan (600 ms).
    await act(async () => { await vi.advanceTimersByTimeAsync(5000); });
}
const radial = () => host.querySelector<HTMLButtonElement>('button[title^="introHub.health.up"]');

it.each(['compact', 'detailed'] as const)('shows the probe result in the Health column with %s cards', async (layout) => {
    state.layout = layout;
    await mount();
    expect(host.textContent).toContain('Fixture');
    expect(radial()?.title).toBe('introHub.health.up · 12ms · introHub.health.clickToRetry');
});

it('re-probes a single server from the Health column with compact cards', async () => {
    await mount(); state.scan.mockClear();
    await act(async () => radial()!.click());
    expect(state.scan).toHaveBeenCalledTimes(1);
    expect(state.scan).toHaveBeenCalledWith([expect.objectContaining({ id: 'fixture' })], true);
});

it.each([
    ['compact', true, 2],
    ['detailed', false, 1],
] as const)('with %s cards and the Health column visible=%s runs %i scans', async (layout, column, scans) => {
    state.layout = layout; state.healthColumn = column;
    await mount();
    // One is the initial probe, which runs regardless of what is on screen.
    expect(state.scan).toHaveBeenCalledTimes(scans);
});
