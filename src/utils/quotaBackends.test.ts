// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * `supportsStorageQuota` promises a quota on the card. Each protocol in it must
 * have a backend that reads one: GitHub and GitLab were listed with nothing but
 * the trait default behind them, so their card asked to connect for ever.
 */
import { existsSync, readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { expect, it } from 'vitest';
import { supportsStorageQuota, type ProviderType } from '../types';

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
