// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import { quotaView } from './quotaView';

const at = '2026-12-24T10:00:00Z';
const unsupported = { state: 'unsupported' as const, checked_at: at };
const reported = { state: 'reported' as const, checked_at: at };
const dav = { protocol: 'webdav' as const, host: 'dav.example.test', options: {} };

describe('quotaView', () => {
    it('asks to connect only while the server was never asked', () => {
        expect(quotaView(dav)).toEqual({ kind: 'ask' });
        expect(quotaView({ ...dav, lastQuotaStatus: unsupported })).toEqual({ kind: 'none' });
        expect(quotaView({ ...dav, lastQuotaStatus: reported })).toEqual({ kind: 'none' });
        expect(quotaView({ ...dav, lastQuota: { used: 0, total: 0, fetched_at: at } })).toEqual({ kind: 'none' });
        expect(quotaView({ ...dav, protocol: 'ftp' })).toEqual({ kind: 'none' });
    });

    it('drops a server figure once the server says it has no quota', () => {
        const lastQuota = { used: 23, total: 42_949_672_960, fetched_at: at, totalSource: 'api' as const, usedSource: 'api' as const };
        expect(quotaView({ ...dav, lastQuota })).toEqual({ kind: 'full', used: 23, total: 42_949_672_960 });
        expect(quotaView({ ...dav, lastQuota, lastQuotaStatus: unsupported })).toEqual({ kind: 'none' });
    });

    it('keeps the used space AeroFTP measured, without the total of the server', () => {
        const lastQuota = { used: 700, total: 1000, fetched_at: at, usedSource: 'scan' as const };
        expect(quotaView({ ...dav, lastQuota, lastQuotaStatus: unsupported })).toEqual({ kind: 'used', used: 700 });
    });

    it('shows the manual total on a server without a quota, with the scan when there is one', () => {
        const options = { manualTotalBytes: 2000 };
        expect(quotaView({ ...dav, options, lastQuotaStatus: unsupported })).toEqual({ kind: 'cap', total: 2000 });
        expect(quotaView({ ...dav, options, lastQuotaStatus: unsupported, lastQuota: { used: 700, total: 0, fetched_at: at, usedSource: 'scan' } }))
            .toEqual({ kind: 'full', used: 700, total: 2000 });
        expect(quotaView({ ...dav, protocol: 'ftp', options })).toEqual({ kind: 'cap', total: 2000 });
    });

    it('tells used space without a limit from a used and total pair', () => {
        expect(quotaView({ ...dav, lastQuotaStatus: reported, lastQuota: { used: 26, total: 0, fetched_at: at, usedSource: 'api' } }))
            .toEqual({ kind: 'used', used: 26 });
        expect(quotaView({ ...dav, lastQuota: { used: 26, total: 100, fetched_at: at } })).toEqual({ kind: 'full', used: 26, total: 100 });
    });

    it('never calls zero a measured figure', () => {
        expect(quotaView({ ...dav, lastQuota: { used: 0, total: 100, fetched_at: at, usedSource: 'api' } })).toEqual({ kind: 'cap', total: 100 });
    });
});
