// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import { effectiveManualCap, type ServerProfile } from '../types';
import { quotaView, withQuotaAnswer } from './quotaView';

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

describe('withQuotaAnswer', () => {
    const now = '2026-12-24T12:00:00.000Z';
    const api = { used: 0, total: 42_949_672_960, fetched_at: 'old', totalSource: 'api', usedSource: 'api' } as const;
    const server = (fields: Partial<ServerProfile>): ServerProfile =>
        ({ id: 's', name: 's', host: 'swift.example.com', port: 443, username: 'u', protocol: 'swift', ...fields });

    it('replaces a total the server never sent, and the card shows nothing', () => {
        const saved = withQuotaAnswer(server({ lastQuota: api }), 'unsupported', now);
        expect(saved.lastQuota).toBeUndefined();
        expect(saved.lastQuotaStatus).toEqual({ state: 'unsupported', checked_at: now });
        expect(quotaView(saved)).toEqual({ kind: 'none' });
    });
    it('keeps a scan, with the manual total or none', () => {
        const scan = { ...api, used: 700, usedSource: 'scan', used_at: 'then', fileCount: 3 } as const;
        const saved = withQuotaAnswer(server({ lastQuota: scan }), 'unsupported', now);
        expect(saved.lastQuota).toMatchObject({ used: 700, total: 0, usedSource: 'scan', used_at: 'then', fileCount: 3 });
        expect(saved.lastQuota?.totalSource).toBeUndefined();
        const capped = withQuotaAnswer(server({ lastQuota: scan, options: { manualTotalBytes: 1000 } }), 'unsupported', now);
        expect(quotaView(capped)).toEqual({ kind: 'full', used: 700, total: 1000 });
    });
    it('a server that answers again is reported, a scan alone is not an answer', () => {
        const none = withQuotaAnswer(server({}), 'unsupported', now);
        const back = withQuotaAnswer(none, { used: 23, total: 100, usedSource: 'api' }, now);
        expect(back.lastQuotaStatus).toEqual({ state: 'reported', checked_at: now });
        expect(quotaView(back)).toEqual({ kind: 'full', used: 23, total: 100 });
        const scanned = withQuotaAnswer(none, { used: 23, total: 0, usedSource: 'scan' }, now);
        expect(scanned.lastQuotaStatus?.state).toBe('unsupported');
        expect(quotaView(scanned)).toEqual({ kind: 'used', used: 23 });
    });
    it('an API read does not lower a scanned figure', () => {
        const scan = { ...api, used: 700, usedSource: 'scan' } as const;
        const saved = withQuotaAnswer(server({ lastQuota: scan }), { used: 5, total: 900, usedSource: 'api' }, now);
        expect(saved.lastQuota).toMatchObject({ used: 700, total: 900, usedSource: 'scan' });
    });
});

describe('the manual total', () => {
    const cap = (protocol: string, host?: string, providerId?: string) =>
        effectiveManualCap(1000, protocol, providerId, host);
    it('counts where no quota can be read', () => {
        for (const protocol of ['azure', 'immich', 'github', 'gitlab']) expect(cap(protocol), protocol).toBe(1000);
        expect(cap('swift', 'https://keystone.example.com:5000/v3')).toBe(1000);
        expect(cap('swift', 'https://keystone.example.com', 'blomp')).toBe(1000);
        expect(cap('swift')).toBe(1000);
    });
    it('is ignored where the service reports its own', () => {
        expect(cap('swift', 'https://authenticate.blomp.com')).toBeUndefined();
        expect(cap('swift', undefined, 'blomp')).toBeUndefined();
        expect(cap('dropbox')).toBeUndefined();
    });
});
