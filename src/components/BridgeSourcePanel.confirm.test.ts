// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
//
// Behavioural test of the panel's `confirmImport` closure, run from the
// production source: a preview confirmed once cannot be confirmed again
// (its scan already settled the secrets of the profiles left out), while a
// failed confirm leaves it retryable.

import { transformWithOxc } from 'vite';
import { describe, expect, it, vi } from 'vitest';
import panelSource from './BridgeSourcePanel.tsx?raw';
import type { ServerProfile } from '../types';
import { createScanSettler, commitImportedServersForScan, importedServerProfile, type ImportedServer } from './bridge/bridgeImportCommit';
import { keptRelaxationId } from './ImportSecurityReview';

function confirmImportClosure() {
    const start = panelSource.indexOf('    const confirmImport =');
    const end = panelSource.indexOf('\n    const ', start + 1);
    if (start < 0 || end < 0) throw new Error('Missing closure: confirmImport');
    return panelSource.slice(start, end);
}

async function panel(context: Record<string, unknown>) {
    const { code } = await transformWithOxc(confirmImportClosure(), 'bridge-panel-confirm.ts');
    return new Function(...Object.keys(context), `${code}\nreturn { confirmImport };`)(
        ...Object.values(context),
    ) as { confirmImport: () => Promise<void> };
}

const servers: ImportedServer[] = [
    { id: 'srv_a', name: 'Alpha', host: 'a.example', port: 21, username: 'u' },
    { id: 'srv_b', name: 'Beta', host: 'b.example', port: 21, username: 'u' },
];

function fixture() {
    const onImport = vi.fn(async (_servers: ServerProfile[], _expectedUserId?: number | null) => undefined);
    const commit = vi.fn<typeof commitImportedServersForScan>(async (selected, _keys, _scanUserId, importFn) => {
        await importFn(selected, null);
        return { added: selected.length, updated: 0 };
    });
    const context: Record<string, unknown> = {
        result: { servers, skipped: [], sourcePath: null, totalRemotes: 2, scanId: 'scan-1' },
        selectedIds: new Set(servers.map(s => s.id)),
        allSecurityEntries: [],
        keptRelaxed: new Set<string>(),
        committingRef: { current: false },
        scans: createScanSettler(() => Promise.resolve()),
        setLoading: vi.fn(),
        setError: vi.fn(),
        setCommitted: vi.fn(),
        setSuccess: vi.fn(),
        setImportSummary: vi.fn(),
        cancelDelayedClose: vi.fn(),
        closeTimerRef: { current: null },
        onClose: vi.fn(),
        t: (key: string) => key,
        commitImportedServersForScan: commit,
        resolveBridgeRowFileIndex: (server: { fileIndex?: number }, position: number) => server.fileIndex ?? position,
        scanUserId: null,
        existingServerKeys: new Set<string>(),
        onImport,
        importedServerProfile,
        keptRelaxationId,
    };
    return { context, onImport, commit };
}

describe('BridgeSourcePanel confirmImport', () => {
    it('blocks a second confirm of a preview already confirmed', async () => {
        const { context, onImport } = fixture();
        context.selectedIds = new Set(['srv_a']);
        const scans = context.scans as ReturnType<typeof createScanSettler>;
        await scans.track('scan-1');
        const { confirmImport } = await panel(context);

        await confirmImport();
        expect(onImport).toHaveBeenCalledTimes(1);
        expect(scans.isCommitted()).toBe(true);
        const passed = onImport.mock.calls[0][0] as ServerProfile[];
        expect(passed.map(s => s.id)).toEqual(['srv_a']);
        // The real counts go to the success overlay (added / skipped /
        // replaced), and no close timer is scheduled: the overlay closes.
        expect(context.setImportSummary).toHaveBeenCalledWith({ imported: 1, skipped: 1, overwritten: 0 });
        expect((context.closeTimerRef as { current: unknown }).current).toBeNull();

        // Before the 2.5 s close timer fires, a confirm of another
        // selection must not import again: the first settle already took
        // back the secrets of the profiles left out.
        const { confirmImport: confirmOther } = await panel({
            ...context,
            selectedIds: new Set(['srv_b']),
        });
        await confirmOther();
        expect(onImport).toHaveBeenCalledTimes(1);
    });

    // CodeRabbit Minor on #1641: the success overlay auto-closes the dialog,
    // so it must not cover a warnings list the user has to read. With warnings,
    // the confirm announces the counts in the success line only: no overlay,
    // no close timer.
    it('keeps a warned commit readable: no overlay and no auto-close when the scan warned', async () => {
        const { context, onImport } = fixture();
        context.result = {
            ...(context.result as Record<string, unknown>),
            warnings: [{ name: 'Alpha', reason: 'password not available' }],
        };
        const scans = context.scans as ReturnType<typeof createScanSettler>;
        await scans.track('scan-1');
        const { confirmImport } = await panel(context);

        await confirmImport();
        expect(onImport).toHaveBeenCalledTimes(1);
        expect(scans.isCommitted()).toBe(true);
        expect(context.setSuccess).toHaveBeenCalled();
        expect(context.setImportSummary).not.toHaveBeenCalled();
        expect((context.closeTimerRef as { current: unknown }).current).toBeNull();
    });

    it('leaves a failed confirm retryable', async () => {
        const { context, onImport, commit } = fixture();
        const scans = context.scans as ReturnType<typeof createScanSettler>;
        await scans.track('scan-1');
        context.t = (key: string, params?: Record<string, string>) => [key, params?.error].join(' ');
        const { confirmImport } = await panel(context);
        commit.mockResolvedValueOnce({ added: 0, updated: 0, error: { key: 'settings.bridgeImportFailed', params: { error: 'vault write failed' } } });
        await confirmImport();
        expect(onImport).not.toHaveBeenCalled();
        expect(scans.isCommitted()).toBe(false);
        // In the user's language: the panel shows what the key says.
        expect(context.setError).toHaveBeenCalledWith('settings.bridgeImportFailed vault write failed');

        await confirmImport();
        expect(onImport).toHaveBeenCalledTimes(1);
        expect(scans.isCommitted()).toBe(true);
    });

    it('announces nothing when a newer scan lands during the release', async () => {
        const { context, onImport } = fixture();
        let releaseSettle!: () => void;
        const held = new Promise<void>(resolve => { releaseSettle = resolve; });
        const settle = vi.fn(() => held);
        const scans = createScanSettler(settle);
        context.scans = scans;
        await scans.track('scan-1');
        const { confirmImport } = await panel(context);

        const pending = confirmImport();
        // The commit is done and the scan's settle is in flight when the
        // next preview lands: it owns the panel now, so the confirmed
        // commit announces and closes nothing for the scan it replaced.
        await vi.waitFor(() => expect(settle).toHaveBeenCalledWith('scan-1'));
        await scans.track('scan-2');
        releaseSettle();
        await pending;

        expect(onImport).toHaveBeenCalledTimes(1);
        expect(context.setCommitted).not.toHaveBeenCalled();
        expect(context.setSuccess).not.toHaveBeenCalled();
        expect(context.setImportSummary).not.toHaveBeenCalled();
        expect((context.closeTimerRef as { current: unknown }).current).toBeNull();
        expect(scans.isCommitted()).toBe(false);
    });
});
