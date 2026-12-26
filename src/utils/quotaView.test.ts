// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { existsSync, readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, expect, it } from 'vitest';
import { effectiveManualCap, supportsStorageQuota, type ProviderType, type ServerProfile } from '../types';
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
        expect(cap('webdav', 'https://app.koofr.net/dav/Koofr')).toBeUndefined();
        expect(cap('webdav', 'webdav.opendrive.com')).toBeUndefined();
        expect(cap('webdav', 'https://webdav.yandex.ru')).toBeUndefined();
    });
    it('is kept by a server that only names one of those in its path', () => {
        expect(cap('swift', 'https://keystone.example/authenticate.blomp.com/v3')).toBe(1000);
        expect(cap('swift', 'https://authenticate.blomp.com.example.test')).toBe(1000);
        for (const name of ['app.koofr.net', 'webdav.opendrive.com', 'webdav.yandex.ru']) {
            expect(cap('webdav', `https://dav.example.test/${name}/`), name).toBe(1000);
        }
    });
});

/**
 * `supportsStorageQuota` promises a quota on the card. Each protocol in it must
 * have a backend that reads one: GitHub and GitLab were listed with nothing but
 * the trait default behind them, so their card asked to connect for ever.
 */
describe('the protocols that report a quota', () => {
    const providers = resolve(process.cwd(), 'src-tauri/src/providers');
    // Only where the file is not named after the protocol.
    const FILE: Record<string, string> = {
        googledrive: 'google_drive', box: 'box_provider', zohoworkdrive: 'zoho_workdrive',
        drime: 'drime_cloud', yandexdisk: 'yandex_disk', backblaze: 'b2',
    };

    const source = readFileSync(resolve(process.cwd(), 'src/types.ts'), 'utf8');
    const body = source.split('export const supportsStorageQuota')[1].split('].includes(type)')[0];
    const listed = [...body.matchAll(/"([a-z0-9]+)"/g)].map(m => m[1]);

    function backend(protocol: string): string {
        const name = FILE[protocol] ?? protocol;
        const path = [`${name}.rs`, `${name}/mod.rs`].map(p => resolve(providers, p)).find(existsSync);
        return path ? readFileSync(path, 'utf8') : '';
    }

    it('reads the real list', () => {
        expect(listed.length).toBeGreaterThan(20);
        expect(listed.every(p => supportsStorageQuota(p as ProviderType))).toBe(true);
    });

    it('lists only protocols whose backend reads a quota', () => {
        expect(listed.filter(p => !/^ {4}async fn storage_info\(&mut self\)/m.test(backend(p)))).toEqual([]);
    });
});
