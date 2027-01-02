import { describe, expect, it } from 'vitest';
import { s3OffersShareLinks, sharesFoldersByLink, supportsNativeShareLink } from './types';
import appSource from './App.tsx?raw';
import dialogSource from './components/ProvidersDialog.tsx?raw';
import { PROVIDER_CATALOG } from './components/providerCatalog';

describe('supportsNativeShareLink', () => {
    it('does not offer native Filen links while creation fails closed', () => {
        expect(supportsNativeShareLink('filen')).toBe(false);
    });

    it('keeps native links for providers that still create them', () => {
        expect(supportsNativeShareLink('pcloud')).toBe(true);
        expect(supportsNativeShareLink('dropbox')).toBe(true);
    });
});

describe('sharesFoldersByLink', () => {
    it('offers no folder link on an object store, where it would sign a same-named object', () => {
        for (const store of ['s3', 'backblaze', 'azure'] as const) {
            expect(sharesFoldersByLink(store)).toBe(false);
        }
    });

    it('keeps folder links where the provider shares a folder', () => {
        expect(sharesFoldersByLink('dropbox')).toBe(true);
        expect(sharesFoldersByLink('googledrive')).toBe(true);
    });
});

describe('s3OffersShareLinks', () => {
    // The backend refuses a Telnyx presign (it would carry the account API
    // key), so the file menu must not offer a link that can only fail.
    it('hides the link for the Telnyx preset and for any profile on a Telnyx host', () => {
        expect(s3OffersShareLinks('telnyx', 'https://us-central-1.telnyxcloudstorage.com')).toBe(false);
        expect(s3OffersShareLinks('custom-s3', 'https://eu-central-1.telnyxcloudstorage.com')).toBe(false);
        expect(s3OffersShareLinks(undefined, 'us-east-1.telnyxcloudstorage.com:443')).toBe(false);
        expect(s3OffersShareLinks('', 'HTTPS://US-CENTRAL-1.TELNYXCLOUDSTORAGE.COM/')).toBe(false);
    });

    // Dosya's S3 gateway serves no presigned URL (`presigned_urls: false`).
    it('hides the link for the Dosya preset and for any profile on a Dosya host', () => {
        expect(s3OffersShareLinks('dosya-s3', null)).toBe(false);
        expect(s3OffersShareLinks('custom-s3', 'https://api.dosya.dev/s3')).toBe(false);
        expect(s3OffersShareLinks(undefined, 'API.dosya.dev')).toBe(false);
        expect(s3OffersShareLinks('custom-s3', 'https://notdosya.dev/s3')).toBe(true);
    });

    it('reads the address of a Custom S3 profile from its endpoint option too', () => {
        for (const server of ['', null, 's3.example.com']) {
            expect(s3OffersShareLinks('custom-s3', server, 'https://us-central-1.telnyxcloudstorage.com')).toBe(false);
            expect(s3OffersShareLinks('custom-s3', server, 'https://api.dosya.dev./s3')).toBe(false);
            expect(s3OffersShareLinks('custom-s3', server, 'https://s3.example.com')).toBe(true);
        }
    });

    it('keeps the link everywhere else, including a host that only looks like Telnyx', () => {
        for (const [id, server] of [
            ['amazon-s3', 'https://s3.amazonaws.com'],
            ['scaleway', 'https://s3.fr-par.scw.cloud'],
            ['linode-object-storage', 'https://de-fra-1.linodeobjects.com'],
            ['custom-s3', 'https://nottelnyxcloudstorage.com'],
            ['custom-s3', 'https://telnyxcloudstorage.com.example.org'],
            [null, null],
        ] as const) {
            expect(s3OffersShareLinks(id, server), `${id} ${server}`).toBe(true);
        }
    });

    it('is checked by the file menu for every S3 connection', () => {
        expect(appSource).toMatch(
            /const hasNativeShareLink = currentProtocol && supportsNativeShareLink\(currentProtocol\)\s*&& \(currentProtocol !== 's3' \|\| s3OffersShareLinks\(liveConnectionParams\.providerId, liveConnectionParams\.server, liveConnectionParams\.options\?\.endpoint\)\)/,
        );
    });

    it('is what the S3 rows of Help > Providers say', () => {
        const section = dialogSource.slice(dialogSource.indexOf("section: 's3'"), dialogSource.indexOf("section: 'webdav'"));
        const start = dialogSource.lastIndexOf('{ name:', dialogSource.indexOf("section: 's3'"));
        const rows = [...(dialogSource.slice(start, start + 100).split("section: 's3'")[0] + section)
            .matchAll(/\{ name: '([^']+)', logoId: '([^']+)'(?:, catalogId: '([^']+)')?[^[]*\[([^\]]*)\]/g)];
        expect(rows.length).toBeGreaterThan(20);
        for (const [, name, logoId, catalogId, base] of rows) {
            const refs = PROVIDER_CATALOG.flatMap(c => c.protocols
                .filter(ref => ref.protocol === 's3' && (catalogId ? ref.providerId === catalogId : c.logoId === logoId)));
            // A row whose preset is unknown would pass as an S3 service with links.
            expect(refs.map(ref => ref.providerId), name).toEqual([expect.any(String)]);
            expect(base.includes("'shareLink'"), `${name} (${refs[0].providerId})`).toBe(s3OffersShareLinks(refs[0].providerId));
        }
    });
});
