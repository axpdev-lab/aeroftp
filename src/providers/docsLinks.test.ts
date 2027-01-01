import { describe, expect, it } from 'vitest';
import { PROVIDER_CATALOG, PROVIDER_GRID } from '../components/providerCatalog';
import { getProviderDocsUrl, getProviderGuideUrl, PROVIDER_ID_TO_GUIDE } from './docsLinks';
import { getProviderById } from './registry';

describe('Quick Connect docs links', () => {
    // Methods with a docs page of their own, apart from the company's page.
    const METHOD_PAGES: Record<string, string> = {
        'mega-s4': 'providers/mega-s4',
        'filen-desktop-s3': 'providers/filen-desktop',
        'filen-desktop-webdav': 'providers/filen-desktop',
    };

    // Pre-release review of 4.2.1 (L18): IBM COS resolved to the AWS S3 page
    // (the plain `s3` protocol fallback), Twake and Mail.ru to no page at
    // all; Backblaze and Quotaless over S3, and the WebDAV presets of 4shared
    // and Quotaless, had the same gap. Every company the provider grid links
    // to a docs page opens that page from each of its Quick Connect methods,
    // or the method's own page.
    it('every method of a grid provider opens the page its grid tile links to', () => {
        const mismatches: string[] = [];
        for (const tile of PROVIDER_GRID) {
            if (!tile.docsPath.startsWith('providers/')) continue;
            const company = PROVIDER_CATALOG.find(c => c.logoId === tile.logoId);
            expect(company, `${tile.logoId} has no catalog entry`).toBeDefined();
            for (const method of company!.protocols) {
                const url = getProviderDocsUrl(method.providerId ?? method.protocol, method.protocol);
                const page = (method.providerId && METHOD_PAGES[method.providerId]) || tile.docsPath;
                const expected = `https://docs.aeroftp.app/${page}`;
                if (url !== expected) {
                    mismatches.push(`${tile.logoId} via ${method.providerId ?? method.protocol}: ${url} (expected ${expected})`);
                }
            }
        }
        expect(mismatches).toEqual([]);
    });

    it('resolves LifetimeCloud WebDAV preset to providers/lifetimecloud', () => {
        expect(getProviderDocsUrl('lifetimecloud', 'webdav')).toBe('https://docs.aeroftp.app/providers/lifetimecloud');
    });

    it('resolves the Murena preset to its own docs page', () => {
        expect(getProviderDocsUrl('murena', 'webdav')).toBe('https://docs.aeroftp.app/providers/murena');
        const tile = PROVIDER_GRID.find(t => t.logoId === 'murena');
        expect(tile?.docsPath).toBe('providers/murena');
    });

    it('resolves the Coritan preset to its own docs page', () => {
        expect(getProviderDocsUrl('coritan', 's3')).toBe('https://docs.aeroftp.app/providers/coritan');
        const tile = PROVIDER_GRID.find(t => t.logoId === 'coritan');
        expect(tile?.docsPath).toBe('providers/coritan');
    });
});

describe('Provider guide links', () => {
    it('resolves Blomp to its own AeroFTP page', () => {
        expect(getProviderGuideUrl('blomp')).toBe('https://www.blomp.com/apps/aeroftp/');
    });

    it('returns undefined for unknown, missing or inherited keys', () => {
        expect(getProviderGuideUrl('swift')).toBeUndefined();
        expect(getProviderGuideUrl('unknown-provider')).toBeUndefined();
        expect(getProviderGuideUrl(undefined)).toBeUndefined();
        expect(getProviderGuideUrl(null)).toBeUndefined();
        expect(getProviderGuideUrl('constructor')).toBeUndefined();
        expect(getProviderGuideUrl('toString')).toBeUndefined();
    });

    it('maps only real registry preset ids and https URLs', () => {
        expect(Object.keys(PROVIDER_ID_TO_GUIDE).length).toBeGreaterThan(0);
        for (const [id, url] of Object.entries(PROVIDER_ID_TO_GUIDE)) {
            expect(getProviderById(id), `${id} is not a registry preset`).toBeDefined();
            expect(url.startsWith('https://'), `${url} is not https`).toBe(true);
        }
    });
});
