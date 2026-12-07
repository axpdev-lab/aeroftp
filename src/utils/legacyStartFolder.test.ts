import { describe, expect, it } from 'vitest';
import { profileScanRoot, stripLegacyStartFolder } from './legacyStartFolder';

describe('stripLegacyStartFolder', () => {
    it('keeps a Jianguoyun /dav folder as written, under any server URL', () => {
        // The account's own top-level `dav` folder: the old preset's profiles
        // opened it, and a profile saved from the fixed preset can name it.
        for (const initial of ['/dav', '/dav/', '/dav/projects', '/projects/']) {
            expect(stripLegacyStartFolder(initial, 'jianguoyun', 'a@b.c', false)).toBe(initial);
            expect(stripLegacyStartFolder(initial, 'jianguoyun', 'a@b.c', true)).toBe(initial);
        }
    });

    it('reads a hosted Nextcloud WebDAV root as the root', () => {
        for (const id of ['tabdigital', 'tabdigital-webdav', 'felicloud', 'felicloud-webdav', 'murena', 'nextcloud']) {
            expect(stripLegacyStartFolder('/remote.php/dav/files/alice/', id, 'alice', false), id).toBeNull();
        }
        expect(stripLegacyStartFolder('/remote.php/dav/files/alice/Docs/', 'murena', 'alice', false))
            .toBe('/remote.php/dav/files/alice/Docs/');
        expect(stripLegacyStartFolder('/remote.php/dav/files/alice', 'webdav', 'alice', false))
            .toBe('/remote.php/dav/files/alice');
        expect(stripLegacyStartFolder('/remote.php/dav/files/alice', 'murena', '', false))
            .toBe('/remote.php/dav/files/alice');
        expect(stripLegacyStartFolder('/remote.php/dav/files/alice', 'murena', '   ', false))
            .toBe('/remote.php/dav/files/alice');
        // A padded username is not trimmed into another account's root.
        expect(stripLegacyStartFolder('/remote.php/dav/files/alice/', 'murena', ' alice ', false))
            .toBe('/remote.php/dav/files/alice/');
        expect(stripLegacyStartFolder('/remote.php/dav/files/ alice /', 'murena', ' alice ', false)).toBeNull();
    });

    it('keeps the start folder of a crypt-bound profile, the folder its overlay scope is read from', () => {
        for (const id of ['murena', 'nextcloud', 'felicloud', 'tabdigital']) {
            expect(stripLegacyStartFolder('/remote.php/dav/files/alice/', id, 'alice', true), id)
                .toBe('/remote.php/dav/files/alice/');
        }
    });

    it('passes an empty start folder through', () => {
        expect(stripLegacyStartFolder(undefined, 'murena', 'a', false)).toBeNull();
        expect(stripLegacyStartFolder('', 'murena', 'a', false)).toBe('');
    });
});

describe('profileScanRoot', () => {
    it('scans the root when the start folder is a stripped Nextcloud root, not the legacy path again', () => {
        expect(profileScanRoot('/remote.php/dav/files/alice/', 'murena', 'alice', false)).toBe('/');
    });

    it('scans the start folder the connection opens otherwise', () => {
        expect(profileScanRoot('/remote.php/dav/files/alice/Docs/', 'murena', 'alice', false))
            .toBe('/remote.php/dav/files/alice/Docs/');
        expect(profileScanRoot('/dav/', 'jianguoyun', 'a@b.c', false)).toBe('/dav/');
        expect(profileScanRoot('/remote.php/dav/files/alice/', 'murena', 'alice', true))
            .toBe('/remote.php/dav/files/alice/');
        expect(profileScanRoot('', 'murena', 'alice', false)).toBe('/');
    });
});
