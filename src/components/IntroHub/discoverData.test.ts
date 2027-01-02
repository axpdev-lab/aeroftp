// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import { buildDiscoverCategories, DISCOVER_DESC_KEYS, discoverSearchText, getTotalServiceCount } from './discoverData';
import { catalogSearchText, PROVIDER_CATALOG } from '../providerCatalog';
import panelRaw from './DiscoverPanel.tsx?raw';
import tableRaw from './CatalogTable.tsx?raw';
import enLocale from '../../i18n/locales/en.json';
import dialogRaw from '../ProvidersDialog.tsx?raw';
import pickerRaw from '../IconPickerDialog.tsx?raw';

describe('Add Service grid: generic OpenStack Swift tile', () => {
    it('appears in the object-storage category, searchable and launchable to the plain Swift form', () => {
        const objectStorage = buildDiscoverCategories().find(c => c.id === 'object-storage');
        expect(objectStorage).toBeDefined();
        const tile = objectStorage!.items.find(i => i.id === 'swift-generic');
        expect(tile).toBeDefined();
        expect(tile!.name).toBe('OpenStack Swift');
        expect(tile!.protocol).toBe('swift');
        // No providerId: the tile launches Quick Connect on the generic Swift
        // form (auth URL, account, password/key), not on Blomp's preset.
        expect(tile!.providerId).toBeUndefined();
        expect(tile!.badge).toBe('Swift');
        expect(tile!.isGeneric).toBe(true);
        expect(tile!.searchAliases).toEqual(expect.arrayContaining(['openstack', 'swift']));
    });

    it('is counted in the canonical Add Service total', () => {
        const total = getTotalServiceCount();
        const sum = buildDiscoverCategories().reduce((n, c) => n + c.count, 0) + 1;
        expect(total).toBe(sum);
        expect(total).toBeGreaterThan(0);
    });

    it('does not displace Blomp from the cloud-storage category', () => {
        const cloud = buildDiscoverCategories().find(c => c.id === 'cloud-storage');
        expect(cloud!.items.find(i => i.id === 'blomp')).toBeDefined();
    });

    it('describes only the auth flows the connector supports, via a translation key', () => {
        const tile = buildDiscoverCategories().flatMap(c => c.items).find(i => i.id === 'swift-generic')!;
        // The connector speaks Keystone v2 / TempAuth only: the public text
        // must not promise "any Keystone cloud" or "any Swift cloud".
        expect(tile.description).not.toMatch(/any [A-Za-z ]*cloud/i);
        expect(tile.description).toContain('Keystone v2');
        // The description follows the UI language instead of staying English.
        expect(DISCOVER_DESC_KEYS['swift-generic']).toBe('protocol.discoverSwiftGeneric');
    });
});

describe('Add Service grid: localized card descriptions', () => {
    const en = (enLocale as { translations: Record<string, unknown> }).translations;
    const hasKey = (key: string): boolean => {
        let node: unknown = en;
        for (const part of key.split('.')) {
            if (typeof node !== 'object' || node === null || !(part in node)) return false;
            node = (node as Record<string, unknown>)[part];
        }
        return typeof node === 'string';
    };

    it('maps every card to a description key, so no card shows English text in another language', () => {
        // DiscoverPanel falls back to the literal English description when a
        // card id has no DISCOVER_DESC_KEYS entry.
        const unmapped = buildDiscoverCategories()
            .flatMap(c => c.items)
            .filter(item => item.description && !DISCOVER_DESC_KEYS[item.id])
            .map(item => item.id);
        expect(unmapped).toEqual([]);
    });

    it('points every mapping at a key that exists in the English reference locale', () => {
        const missing = Object.entries(DISCOVER_DESC_KEYS)
            .filter(([, key]) => !hasKey(key))
            .map(([id, key]) => `${id} -> ${key}`);
        expect(missing).toEqual([]);
    });
});

describe('Add Service grid: Dosya SFTP tile', () => {
    it('appears in the Protocols grid after Hetzner, launching the dosya-sftp preset over SFTP', () => {
        const protocols = buildDiscoverCategories().find(c => c.id === 'protocols')!;
        const ids = protocols.items.map(i => i.id);
        const tile = protocols.items.find(i => i.id === 'dosya-sftp');
        expect(tile).toBeDefined();
        expect(tile!.protocol).toBe('sftp');
        expect(tile!.providerId).toBe('dosya-sftp');
        expect(tile!.badge).toBe('SSH');
        expect(ids).toContain('hetzner-storage-box');
        expect(ids.indexOf('dosya-sftp')).toBe(ids.indexOf('hetzner-storage-box') + 1);
        expect(DISCOVER_DESC_KEYS['dosya-sftp']).toBe('protocol.discoverDosyaSftp');
        // Counted once, in Protocols only.
        const everywhere = buildDiscoverCategories().flatMap(c => c.items).filter(i => i.id === 'dosya-sftp');
        expect(everywhere).toHaveLength(1);
    });

    it('stands under SFTP, with Hetzner, in the Providers dialog', () => {
        const rows = [...dialogRaw.matchAll(/\{ name: '([^']+)', logoId: '[^']+'(?:, catalogId: '[^']+')?(?:, section: '([^']+)')?/g)];
        const sectionOf = (name: string) => {
            const at = rows.findIndex(row => row[1] === name);
            expect(at, name).toBeGreaterThanOrEqual(0);
            return rows.slice(0, at + 1).reverse().find(row => row[2])?.[2];
        };
        expect(sectionOf('Dosya (SFTP)')).toBe('sftp');
        expect(sectionOf('Hetzner Storage Box')).toBe('sftp');
        expect(sectionOf('Dosya (WebDAV)')).toBe('webdav');
        expect(sectionOf('Blomp')).toBe('swift');
    });

    it('leaves the trial-only Scaleway in the alphabetical tail of the icon picker, as here', () => {
        const priority = pickerRaw.slice(pickerRaw.indexOf('const POPULARITY_PRIORITY'), pickerRaw.indexOf('const CUSTOM_ICONS_KEY'));
        expect(priority).toContain("'altare-u3'");
        expect(priority).not.toContain("'scaleway'");
    });
});

describe('Add Service search aliases', () => {
    const tiles = buildDiscoverCategories().flatMap(c => c.items);

    it('finds the Akamai tile and row by the names of the service', () => {
        const tile = tiles.find(i => i.providerId === 'linode-object-storage')!;
        const row = PROVIDER_CATALOG.find(c => c.logoId === 'linode-object-storage')!;
        for (const word of ['akamai', 'linode', 'linodeobjects']) {
            expect(discoverSearchText(tile), word).toContain(word);
            expect(catalogSearchText(row), word).toContain(word);
        }
    });

    it('finds every service by its catalog aliases, in the grid as in the list', () => {
        let checked = 0;
        for (const company of PROVIDER_CATALOG.filter(c => c.searchAliases?.length)) {
            const own = tiles.filter(tile => company.protocols.some(ref => ref.providerId
                ? tile.providerId === ref.providerId
                : !tile.providerId && tile.protocol === ref.protocol));
            expect(own, company.company).not.toHaveLength(0);
            for (const alias of company.searchAliases!) {
                checked++;
                expect(catalogSearchText(company), `${company.company}: ${alias}`).toContain(alias);
                for (const tile of own) expect(discoverSearchText(tile), `${tile.id}: ${alias}`).toContain(alias);
            }
        }
        expect(checked).toBeGreaterThan(50);
        expect(tiles.find(i => i.id === 'amazon-s3')!.searchAliases).toEqual(expect.arrayContaining(['aws', 'amazon web services', 's3', 'amazon']));
    });

    it('is the text both views filter by', () => {
        expect(panelRaw).toContain('discoverSearchText(item).includes(q)');
        expect(tableRaw).toContain('catalogSearchText(');
    });
});
