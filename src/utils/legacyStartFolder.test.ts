import { describe, expect, it } from 'vitest';
import appSource from '../App.tsx?raw';
import cases from '../shared/start-and-scope-cases.json';
import type { ServerProfile } from '../types';
import { profileKeepsWrittenStart, profileScanRoot, profileStartAndScope, startAndScope } from './legacyStartFolder';
import { profileOverlayScope } from './cryptScope';
import { aeroCloudBase, profileRoot } from '../components/CloudSetupWizard';

type Case = {
    case: string;
    providerIds: string[];
    user: string;
    initialPath?: string;
    remoteScope?: string;
    host?: string;
    bound?: boolean;
    davFolder?: string;
    template?: boolean;
    start: string;
    scope: string;
    startIsRoot?: boolean;
};

const profileOf = (c: Case, providerId: string): ServerProfile => ({
    id: 'p', name: 'p', host: c.host ?? '', port: 443, protocol: 'webdav',
    providerId, username: c.user,
    ...(c.initialPath !== undefined ? { initialPath: c.initialPath } : {}),
    ...(c.remoteScope !== undefined
        ? { aeroCryptOverlay: { enabled: true, kind: 'rclone-crypt', remoteScope: c.remoteScope } }
        : c.bound ? { aeroCryptOverlay: { enabled: true, kind: 'rclone-crypt' } } : {}),
    ...(c.davFolder !== undefined ? { jianguoyunDavFolder: c.davFolder as 'present' | 'absent' } : {}),
} as ServerProfile);

// A binding that names a folder is enabled, as the profile form saves it;
// `bound` binds one with no folder of its own; `davFolder: 'present'` is the
// server's answer that a real `dav` folder exists: both keep the folder.
const boundOf = (c: Case): boolean => c.remoteScope !== undefined || !!c.bound || c.davFolder === 'present';

describe('startAndScope (src/shared/start-and-scope-cases.json, run by the Rust twin too)', () => {
    const table = cases.cases as Case[];

    it('reads the start folder and the overlay folder of every case by one rule', () => {
        expect(table.length).toBeGreaterThanOrEqual(20);
        let runs = 0;
        for (const c of table) {
            for (const id of c.providerIds) {
                const label = `${c.case} (${id})`;
                const results = [profileStartAndScope(profileOf(c, id))];
                if (!c.template) results.push(startAndScope(c.initialPath, c.remoteScope, id, c.user, c.host ?? '', boundOf(c)));
                for (const r of results) {
                    // A legacy root comes back as null so the WebDAV
                    // auto-detect drives; an unset start as it came.
                    if (c.startIsRoot) expect(r.start, label).toBeNull();
                    else expect(r.start ?? '', label).toBe(c.start);
                    expect(r.scope, label).toBe(c.scope);
                }
                runs += 1;
            }
        }
        expect(runs).toBeGreaterThanOrEqual(30);
    });

    it('gives the overlay anchor and the AeroCloud folders the same reading', () => {
        for (const c of cases.cases as Case[]) {
            for (const id of c.providerIds) {
                const label = `${c.case} (${id})`;
                const profile = profileOf(c, id);
                expect(profileOverlayScope(profile), label).toBe(c.scope);
                // AeroCloud works under the start folder, '' for the root.
                expect(profileRoot(profile), label).toBe(c.start.replace(/\/+$/, '').trim() === '' ? '' : c.start.replace(/\/+$/, ''));
                // With no folder of its own the overlay sits at the start
                // folder, so the AeroCloud base is that folder.
                if (c.remoteScope === undefined) expect(aeroCloudBase(profile), label).toBe(profileRoot(profile));
            }
        }
    });
});

describe('profileKeepsWrittenStart', () => {
    const base = { initialPath: '/dav/', providerId: 'jianguoyun', host: 'https://dav.jianguoyun.com/dav', username: 'a@b.c' } as ServerProfile;

    it('keeps the written start folder on an enabled binding or a "present" answer only', () => {
        expect(profileKeepsWrittenStart(base)).toBe(false);
        expect(profileKeepsWrittenStart({ ...base, jianguoyunDavFolder: 'absent' })).toBe(false);
        expect(profileKeepsWrittenStart({ ...base, jianguoyunDavFolder: 'present' })).toBe(true);
        expect(profileKeepsWrittenStart({
            ...base,
            aeroCryptOverlay: { enabled: true, kind: 'rclone-crypt' },
            jianguoyunDavFolder: 'absent',
        })).toBe(true);
    });

    it('keeps /dav as written through profileStartAndScope on "present", reads root otherwise', () => {
        expect(profileStartAndScope({ ...base, jianguoyunDavFolder: 'present' }).start).toBe('/dav/');
        expect(profileStartAndScope(base).start).toBeNull();
        expect(profileStartAndScope({ ...base, jianguoyunDavFolder: 'absent' }).start).toBeNull();
    });
});

describe('profileScanRoot', () => {
    it('scans the root when the start folder is a legacy Nextcloud root, not the legacy path again', () => {
        expect(profileScanRoot('/remote.php/dav/files/alice/', 'murena', 'alice', 'https://murena.io', false)).toBe('/');
    });

    it('scans the root of an old-preset Jianguoyun profile, the folder it now opens', () => {
        expect(profileScanRoot('/dav/', 'jianguoyun', 'a@b.c', 'https://dav.jianguoyun.com/dav', false)).toBe('/');
        expect(profileScanRoot('/dav', 'jianguoyun', 'a@b.c', 'https://dav.jianguoyun.com/dav/', false)).toBe('/');
    });

    it('scans the start folder the connection opens otherwise', () => {
        expect(profileScanRoot('/remote.php/dav/files/alice/Docs/', 'murena', 'alice', 'https://murena.io', false))
            .toBe('/remote.php/dav/files/alice/Docs/');
        // Bound, the old-preset folder is kept, and so is the scan.
        expect(profileScanRoot('/dav/', 'jianguoyun', 'a@b.c', 'https://dav.jianguoyun.com/dav', true)).toBe('/dav/');
        // Under a server URL without /dav, /dav is a folder of its own.
        expect(profileScanRoot('/dav/', 'jianguoyun', 'a@b.c', 'https://dav.jianguoyun.com', false)).toBe('/dav/');
        expect(profileScanRoot('', 'murena', 'alice', 'https://murena.io', false)).toBe('/');
    });
});

describe('the GUI connects', () => {
    // Both connects that open a profile's start folder read it through
    // startAndScope, the rule the overlay folder is read with
    // (profileOverlayScope). A connect that passed the start folder as
    // written put a hosted Nextcloud root in one spelling and the overlay
    // folder in another.
    const CONNECTS = [
        { template: 'qcTemplateResolved', input: 'providerStartFolder', start: 'resolvedRemoteDir', params: 'effectiveParams', bound: 'qcBound' },
        { template: 'templateResolved', input: 'savedProviderStartFolder', start: 'resolvedSavedInitialPath', params: 'normalizedParams', bound: 'savedBound' },
    ];

    it.each(CONNECTS)('reads the start folder through startAndScope ($start)', ({ template, input, start, params, bound }) => {
        const at = appSource.indexOf(`const ${template} = ${input};`);
        expect(at, template).toBeGreaterThan(0);
        const call = appSource.indexOf('buildProviderParams(', at);
        const block = appSource.slice(at, call + 120);
        expect(block).toMatch(new RegExp(
            `const ${start} = startAndScope\\(\\s*${template},\\s*null,\\s*${params}\\.providerId,\\s*${params}\\.username,\\s*${params}\\.server,\\s*${bound},\\s*\\)\\.start;`,
        ));
        // The keep-written answer is read from the saved profile behind the connect.
        expect(block).toMatch(new RegExp(`const ${bound} = await .*savedKeepsWrittenStart\\(${params}\\.savedServerId\\)`));
        expect(block).toContain(`buildProviderParams(${params}, ${start}`);
    });

    it('opens every other connect on a folder a session already had', () => {
        // The other callers reconnect to the folder a live or restored tab
        // stood in, which was opened through startAndScope.
        const args = [...appSource.matchAll(/buildProviderParams\(\s*(\w+),\s*([^,)]+)/g)].map(m => m[2].trim());
        expect(args.sort()).toEqual([
            'currentRemotePath || null',
            'resolvedRemoteDir',
            'resolvedSavedInitialPath',
            'targetSession.remotePath || null',
        ]);
        expect([...appSource.matchAll(/(?<!\w)startAndScope\(/g)]).toHaveLength(2);
    });
});
