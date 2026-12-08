// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
// SPDX-License-Identifier: GPL-3.0-or-later
import { describe, it, expect } from 'vitest';
import { isLoginRelativeScope, knownCryptScope, placeRemotePath, placeUnderLoginFolder, profileOverlayScope, normCryptScope, normLandingPath, restoredTransferCryptScope, restoredTransferRequiresOverlay, connectLandsOutsideOverlay, isWithinCryptScope, resolveBoundCryptScope, resolveUsernameTemplate, shouldAutoUnlockOverlayOnConnect } from './cryptScope';
import type { PlacePath } from './cryptScope';
import placedPathCases from '../shared/placed-path-cases.json';

describe('normCryptScope', () => {
  it('collapses the empty scope and the root onto "whole remote"', () => {
    expect(normCryptScope(undefined)).toBe('');
    expect(normCryptScope(null)).toBe('');
    expect(normCryptScope('')).toBe('');
    expect(normCryptScope('   ')).toBe('/   ');
    expect(normCryptScope('/')).toBe('');
  });

  it('makes the anchor absolute and strips the trailing slashes', () => {
    expect(normCryptScope('vault')).toBe('/vault');
    expect(normCryptScope('/vault/')).toBe('/vault');
    expect(normCryptScope('//vault//sub//')).toBe('/vault/sub');
  });
});

describe('normLandingPath', () => {
  it('keeps the spaces of the Remote Path and normalizes only its slashes', () => {
    for (const root of [undefined, null, '', '/', '//']) expect(normLandingPath(root)).toBe('');
    expect(normLandingPath('/docs ')).toBe('/docs ');
    expect(normLandingPath(' docs/')).toBe('/ docs');
    expect(normLandingPath('   ')).toBe('/   ');
    expect(normLandingPath('docs//')).toBe('/docs');
  });
});

describe('connectLandsOutsideOverlay', () => {
  it('opens a root Remote Path outside a subfolder island', () => {
    expect(connectLandsOutsideOverlay('/', '/Crypt')).toBe(true);
    expect(connectLandsOutsideOverlay('', '/Crypt')).toBe(true);
    expect(connectLandsOutsideOverlay('   ', '/Crypt-rclone')).toBe(true);
    expect(connectLandsOutsideOverlay('/docs', '/docs/secret')).toBe(true);
  });

  it('opens inside the island when the Remote Path is the encrypted folder', () => {
    expect(connectLandsOutsideOverlay('/Crypt', '/Crypt')).toBe(false);
    expect(connectLandsOutsideOverlay('/Crypt/sub', '/Crypt')).toBe(false);
    expect(connectLandsOutsideOverlay('/Crypt/', '/Crypt')).toBe(false);
  });

  // The landing is the folder navigation opens (normLandingPath), spaces
  // included: read with the anchor's trim, `/Crypt ` was inside `/Crypt` and
  // the overlay unlocked on a folder outside it.
  it('distinguishes whitespace names while recognizing an exactly matching anchor', () => {
    expect(connectLandsOutsideOverlay('/Crypt ', '/Crypt')).toBe(true);
    expect(connectLandsOutsideOverlay(' /Crypt', '/Crypt')).toBe(true);
    expect(connectLandsOutsideOverlay('/Crypt /sub', '/Crypt')).toBe(true);
    expect(connectLandsOutsideOverlay('/Crypt /sub', '/Crypt ')).toBe(false);
  });

  it('treats an empty Overlays Path as the Remote Path itself', () => {
    expect(connectLandsOutsideOverlay('/', '')).toBe(false);
    expect(connectLandsOutsideOverlay('/', '/')).toBe(false);
    expect(connectLandsOutsideOverlay('/Crypt', '')).toBe(false);
    expect(connectLandsOutsideOverlay('/Crypt', null)).toBe(false);
  });
});

describe('resolveUsernameTemplate', () => {
  it('resolves both sides of the landing comparison before classification', () => {
    const remotePath = resolveUsernameTemplate('/{username}/Crypt', 'alice');
    const overlayPath = resolveUsernameTemplate('/{username}/Crypt', 'alice');
    expect(connectLandsOutsideOverlay(remotePath, overlayPath)).toBe(false);
  });

  it('keeps the path unchanged without a username', () => {
    expect(resolveUsernameTemplate('/{username}/Crypt', '')).toBe('/{username}/Crypt');
  });
});

describe('shouldAutoUnlockOverlayOnConnect', () => {
  it('defers an outside landing and unlocks an inside one', () => {
    expect(shouldAutoUnlockOverlayOnConnect({ opensOutside: true })).toBe(false);
    expect(shouldAutoUnlockOverlayOnConnect({ opensOutside: false })).toBe(true);
  });

  it('keeps the no-hint path for locked-overlay discovery', () => {
    expect(shouldAutoUnlockOverlayOnConnect(null)).toBe(true);
    expect(shouldAutoUnlockOverlayOnConnect(undefined)).toBe(true);
  });
});

describe('isWithinCryptScope', () => {
  it('treats a whole-remote scope as always inside (legacy anchored session)', () => {
    expect(isWithinCryptScope('', '/anywhere')).toBe(true);
    expect(isWithinCryptScope('/', '/anywhere')).toBe(true);
  });

  it('fails closed on an unknown path', () => {
    expect(isWithinCryptScope('/vault', null)).toBe(true);
    expect(isWithinCryptScope('/vault', undefined)).toBe(true);
  });

  it('separates the anchor and its descendants from everything else', () => {
    expect(isWithinCryptScope('/vault', '/vault')).toBe(true);
    expect(isWithinCryptScope('/vault', '/vault/sub/deeper')).toBe(true);
    expect(isWithinCryptScope('/vault', '/')).toBe(false);
    expect(isWithinCryptScope('/vault', '/other')).toBe(false);
    // a sibling that merely shares the prefix is outside, not inside
    expect(isWithinCryptScope('/vault', '/vault-backup')).toBe(false);
  });
});

describe('resolveBoundCryptScope', () => {
  it('reads the live vault scope while the overlay is unlocked', () => {
    expect(resolveBoundCryptScope({ cryptOverlay: { remoteScope: '/vault' } })).toBe('/vault');
  });

  // The bug Ehud reported on discussion #347: lock the overlay inside the
  // Overlays Path, walk out to the Remote path, and the grey crypt toggle was
  // still there. lockSessionCryptOverlay clears `cryptOverlay`, so the scope
  // fell back to '' — the whole remote — and every folder read as in-scope.
  it('keeps the anchor after the vault locks, so a plaintext folder reads as outside', () => {
    const lockedTab = { cryptOverlay: null, cryptOverlayScope: '/vault' };
    expect(resolveBoundCryptScope(lockedTab)).toBe('/vault');
    expect(isWithinCryptScope(resolveBoundCryptScope(lockedTab), '/vault/sub')).toBe(true);
    expect(isWithinCryptScope(resolveBoundCryptScope(lockedTab), '/elsewhere')).toBe(false);
  });

  it('still reports the whole remote when the tab never had an anchor', () => {
    expect(resolveBoundCryptScope({ cryptOverlay: null, cryptOverlayScope: null })).toBe('');
    expect(resolveBoundCryptScope(null)).toBe('');
    expect(resolveBoundCryptScope(undefined)).toBe('');
  });

  it('normalizes whatever the binding stored', () => {
    expect(resolveBoundCryptScope({ cryptOverlay: null, cryptOverlayScope: 'vault/' })).toBe('/vault');
    expect(resolveBoundCryptScope({ cryptOverlay: null, cryptOverlayScope: '/' })).toBe('');
  });
});

// Requested 133: the displayed and protected folder must be the one opened.
it.each(['/reports ', '/ reports', '/   ', '/reports /inner '])('preserves literal anchor %j', scope => {
  expect(normCryptScope(scope)).toBe(scope);
  expect(isWithinCryptScope(scope, scope + '/a.txt')).toBe(true);
  expect(connectLandsOutsideOverlay(scope, scope)).toBe(false);
});


it('keeps the plaintext sibling of a literal anchor outside it', () => {
  expect(isWithinCryptScope('/reports ', '/reports')).toBe(false);
  expect(isWithinCryptScope('/reports ', '/reports/sub')).toBe(false);
});

it.each(['/vault//sub', '/vault/./sub', '/vault/else/../sub'])('recognizes an equivalent configured landing %s', path => {
  expect(connectLandsOutsideOverlay(path, '/vault/sub')).toBe(false);
  expect(isWithinCryptScope('/vault/sub', path + '/child')).toBe(true);
});

// A session with one spelling per path (every protocol but WebDAV with a
// files root found at connect).
const asGiven: PlacePath = async (path) => path;
const requires = async (
  profile: Parameters<typeof restoredTransferCryptScope>[0],
  path: string | null | undefined,
  loginFolder: string | null = null,
  place: PlacePath = asGiven,
) => restoredTransferRequiresOverlay(profile, path, await restoredTransferCryptScope(profile, loginFolder, place), place);

describe('restored entry overlay requirement', () => {
  const profile = { username: 'alice', initialPath: '/public', aeroCryptOverlay: { enabled: true, kind: 'aerocrypt' as const, remoteScope: '/vault' } };
  it('requires the actual vault only for its own paths, retaining boundary and space semantics', async () => {
    for (const path of ['/vault', '/vault/file', '/vault/encrypted-tail']) expect(await requires(profile, path)).toBe(true);
    for (const path of ['/public/file', '/vaultish/file', '/vault /file']) expect(await requires(profile, path)).toBe(false);
    for (const path of [undefined, '', 'relative']) expect(await requires(profile, path)).toBe(true);
    expect(await requires({ ...profile, aeroCryptOverlay: { ...profile.aeroCryptOverlay, enabled: false } }, '/vault/file')).toBe(false);
  });
  it('matches the connect fallback anchor, literal whitespace and username template', async () => {
    expect(await requires({ ...profile, initialPath: '/vault', aeroCryptOverlay: { ...profile.aeroCryptOverlay, remoteScope: '' } }, '/public/file')).toBe(false);
    expect(await requires({ ...profile, initialPath: '/', aeroCryptOverlay: { ...profile.aeroCryptOverlay, remoteScope: '' } }, '/any/file')).toBe(true);
    expect(await requires({ ...profile, aeroCryptOverlay: { ...profile.aeroCryptOverlay, remoteScope: '/{username}/vault ' } }, '/alice/vault /f')).toBe(true);
    expect(await requires({ ...profile, aeroCryptOverlay: { ...profile.aeroCryptOverlay, remoteScope: '/{username}/vault ' } }, '/alice/vault/f')).toBe(false);
  });
});

it('serializes the expected binding without collapsing absent, root or literal whitespace scopes', async () => {
  expect(await restoredTransferCryptScope({ username: '' }, null, asGiven)).toBeUndefined();
  expect(await restoredTransferCryptScope({ username: '', initialPath: '/', aeroCryptOverlay: { enabled: true, kind: 'aerocrypt' } }, null, asGiven)).toBe('');
  expect(await restoredTransferCryptScope({ username: '', initialPath: '/ fallback ', aeroCryptOverlay: { enabled: true, kind: 'aerocrypt', remoteScope: '' } }, null, asGiven)).toBe('/ fallback ');
  expect(await restoredTransferCryptScope({ username: 'alice', aeroCryptOverlay: { enabled: true, kind: 'rclone-crypt', remoteScope: '/{username}/vault ' } }, null, asGiven)).toBe('/alice/vault ');
});

// The rclone import binds `nas:docs` at `~/docs`. Only the connected session
// knows that folder, so before the overlay is applied nothing reads it as
// `/~/docs`: every path counts as inside, and the connect unlocks.
describe('a scope under the login folder', () => {
  it('is `~` or `~/...`, never a literal `~docs` or an absolute path', () => {
    for (const scope of ['~', '~/docs', '~/ docs']) expect(isLoginRelativeScope(scope)).toBe(true);
    for (const scope of ['~docs', '/~/docs', '/docs', '', null, undefined]) expect(isLoginRelativeScope(scope)).toBe(false);
  });
  it('is placed under the login folder the session reports, as the backend places it', () => {
    expect(placeUnderLoginFolder('~/ docs', '/home/u')).toBe('/home/u/ docs');
    expect(placeUnderLoginFolder('~', '/home/u/')).toBe('/home/u');
    expect(placeUnderLoginFolder('~', '/')).toBe('/');
    expect(placeUnderLoginFolder('~/docs', '/')).toBe('/docs');
    expect(placeUnderLoginFolder('~/docs', null)).toBe('~/docs');
    expect(placeUnderLoginFolder('/docs', '/home/u')).toBe('/docs');
    expect(placeUnderLoginFolder('~docs', '/home/u')).toBe('~docs');
    expect(placeUnderLoginFolder('~/../etc', '/home/u')).toBe('~/../etc');
    expect(placeUnderLoginFolder('~/./docs//sub/', '/home/u')).toBe('/home/u/docs/sub');
    expect(placeUnderLoginFolder('~/.', '/home/u')).toBe('/home/u');
    expect(placeUnderLoginFolder('~/a/../../etc', '/home/u')).toBe('~/a/../../etc');
    expect(placeUnderLoginFolder(undefined, '/home/u')).toBeNull();
  });
  it('reads as the whole remote until the session resolves it', () => {
    expect(knownCryptScope('~/docs')).toBe('');
    expect(knownCryptScope('~')).toBe('');
    expect(knownCryptScope('/docs/')).toBe('/docs');
    expect(isWithinCryptScope(knownCryptScope('~/docs'), '/home/u/elsewhere')).toBe(true);
  });
  it('keeps a restored transfer behind the overlay wherever it lands', async () => {
    const profile = { username: 'u', initialPath: '~/docs', aeroCryptOverlay: { enabled: true, kind: 'rclone-crypt' as const, remoteScope: '~/docs' } };
    for (const path of ['/home/u/docs/f', '/home/u/other/f', '/~/docs/f']) expect(await requires(profile, path)).toBe(true);
    expect(await requires({ ...profile, aeroCryptOverlay: { ...profile.aeroCryptOverlay, remoteScope: '' } }, '/srv/f')).toBe(true);
  });
  it('unlocks on connect unless the landing is a login folder outside it', () => {
    expect(connectLandsOutsideOverlay('/home/u', '~/docs')).toBe(false);
    expect(connectLandsOutsideOverlay('~/docs', '~/docs')).toBe(false);
    expect(connectLandsOutsideOverlay('~/docs/sub', '~/docs')).toBe(false);
    expect(connectLandsOutsideOverlay('~', '~/docs')).toBe(true);
  });
  // #1523 CodeRabbit: a landing the session could not place (no login folder)
  // read as outside an absolute island, so the connect skipped the unlock.
  it('unlocks on connect when an unplaced landing meets an absolute island', () => {
    expect(connectLandsOutsideOverlay('~/docs', '/home/u/docs')).toBe(false);
    expect(connectLandsOutsideOverlay('~', '/srv/vault')).toBe(false);
    expect(connectLandsOutsideOverlay('/srv', '/srv/vault')).toBe(true);
  });
});

// The anchor, the badge and restored transfers read one folder: an empty
// Overlays Path is the Remote Path, `~/vault` included.
describe('profileOverlayScope', () => {
  const overlay = { enabled: true, kind: 'rclone-crypt' as const };
  it('falls back to the Remote Path, the username template resolved', () => {
    expect(profileOverlayScope({ username: 'u', initialPath: '~/vault', aeroCryptOverlay: { ...overlay, remoteScope: '' } })).toBe('~/vault');
    expect(profileOverlayScope({ username: 'u', initialPath: '/data', aeroCryptOverlay: { ...overlay, remoteScope: '/{username}/enc' } })).toBe('/u/enc');
    expect(profileOverlayScope({ username: 'u', initialPath: '/{username}', aeroCryptOverlay: overlay })).toBe('/u');
    expect(profileOverlayScope({ username: 'u', aeroCryptOverlay: overlay })).toBe('');
  });

  // #1523 Greptile: SFTP, SCP, FTP and FTPS open `docs` under the login
  // folder, so the overlay folder is `~/docs` there; read from the root it
  // was `/docs`.
  it('reads a relative folder under the login folder on SFTP, SCP, FTP and FTPS', () => {
    for (const protocol of ['sftp', 'scp', 'ftp', 'ftps'] as const) {
      expect(profileOverlayScope({ protocol, username: 'u', initialPath: 'docs', aeroCryptOverlay: { ...overlay, remoteScope: '' } })).toBe('~/docs');
      expect(profileOverlayScope({ protocol, username: 'u', initialPath: '/srv', aeroCryptOverlay: { ...overlay, remoteScope: 'enc' } })).toBe('~/enc');
      expect(profileOverlayScope({ protocol, username: 'u', initialPath: '/srv', aeroCryptOverlay: { ...overlay, remoteScope: '' } })).toBe('/srv');
      expect(profileOverlayScope({ protocol, username: 'u', initialPath: '~/v', aeroCryptOverlay: { ...overlay, remoteScope: '' } })).toBe('~/v');
      expect(profileOverlayScope({ protocol, username: 'u', aeroCryptOverlay: overlay })).toBe('');
    }
    expect(profileOverlayScope({ protocol: 'webdav', username: 'u', initialPath: 'docs', aeroCryptOverlay: { ...overlay, remoteScope: '' } })).toBe('docs');
  });

  // #1523 Greptile: pin_transfer_owner compares the live overlay's absolute
  // anchor, so a restored retry under `~/docs` needs the placed folder.
  it('places a restored transfer scope under the login folder the session reports', async () => {
    const sftp = { protocol: 'sftp' as const, username: 'u', initialPath: 'docs', aeroCryptOverlay: { ...overlay, remoteScope: '' } };
    expect(await restoredTransferCryptScope(sftp, '/home/u', asGiven)).toBe('/home/u/docs');
    expect(await restoredTransferCryptScope(sftp, null, asGiven)).toBe('');
    expect(await requires(sftp, '/home/u/docs/opaque', '/home/u')).toBe(true);
    expect(await requires(sftp, '/home/u/public/f', '/home/u')).toBe(false);
    // Unplaced, every path counts as inside (fail closed).
    expect(await requires(sftp, '/home/u/public/f')).toBe(true);
  });
});

import app from '../App.tsx?raw';

describe('overlay badge scope', () => {
  it('is the effective scope, placed under the login folder, on both badge sites', () => {
    expect(app.match(/knownCryptScope\(await placeOverlayScope\(profileOverlayScope\(profile\)\)\)/g)).toHaveLength(2);
    expect(app).not.toMatch(/binding\.remoteScope \|\| (profile\.)?initialPath/);
  });
});

// WebDAV with a files root found at connect: `/Vault` and `<root>Vault` are
// one folder, and the panel lists the second. The window spells every path
// as the session does (`provider_place_path`) before it compares, so an
// encrypted folder named in either spelling is read as itself. The spellings
// are checked against the real provider by the Rust twin of this table.
describe('one folder in two spellings (src/shared/placed-path-cases.json)', () => {
  type Case = { case: string; scope: string; path?: string; inScope?: boolean; start?: string | null; opensOutside?: boolean };
  const placed = new Map(placedPathCases.spellings.map((row) => [row.path, row.placed]));
  const session: PlacePath = async (path) => {
    const answer = placed.get(path);
    if (answer === undefined) throw new Error(`no spelling for ${path} in the table`);
    return answer;
  };
  const cases = placedPathCases.cases as Case[];

  it('reads a path inside the folder whichever spelling either names', async () => {
    let runs = 0;
    for (const c of cases.filter((row) => row.path !== undefined)) {
      const scope = knownCryptScope(await placeRemotePath(c.scope, session));
      expect(isWithinCryptScope(scope, await placeRemotePath(c.path, session)), c.case).toBe(c.inScope);
      runs += 1;
    }
    expect(runs).toBeGreaterThanOrEqual(8);
  });

  it('requires the overlay for a restored transfer into the folder in either spelling', async () => {
    for (const c of cases.filter((row) => row.path !== undefined)) {
      const profile = { protocol: 'webdav' as const, providerId: 'murena', username: 'alice', initialPath: placedPathCases.root,
        aeroCryptOverlay: { enabled: true, kind: 'rclone-crypt' as const, remoteScope: c.scope } };
      // An empty Overlays Path is the start folder, here the files root.
      expect(await requires(profile, c.path, null, session), c.case).toBe(c.inScope);
    }
  });

  it('opens a connect inside the folder whichever spelling the start folder and the folder use', async () => {
    let runs = 0;
    for (const c of cases.filter((row) => row.opensOutside !== undefined)) {
      const start = await placeRemotePath(c.start, session);
      expect(connectLandsOutsideOverlay(start, await placeRemotePath(c.scope, session)), c.case).toBe(c.opensOutside);
      runs += 1;
    }
    expect(runs).toBeGreaterThanOrEqual(6);
  });

  it('leaves the whole account, a relative and a `~` path as given, and keeps a path the session cannot place', async () => {
    for (const path of ['', '/', 'docs', '~/docs']) expect(await placeRemotePath(path, session)).toBe(path);
    expect(await placeRemotePath(null, session)).toBeNull();
    const gone: PlacePath = async () => { throw new Error('not connected'); };
    expect(await placeRemotePath('/Vault', gone)).toBe('/Vault');
  });

  // A folder an import wrote with a doubled slash or a `.` step is the folder:
  // it is tidied before the session places it, so a placer that recognizes
  // only the plain root spelling never prefixes the root a second time.
  it('tidies a path before the session places it', async () => {
    const root = placedPathCases.root.replace(/\/$/, '');
    const plainOnly: PlacePath = async (path) => (path === root || path.startsWith(`${root}/`) ? path : `${root}${path}`);
    const folder = `${root}/Vault`;
    const normal = normCryptScope(await placeRemotePath(folder, plainOnly));
    expect(normal).toBe(folder);
    for (const written of ['/remote.php//dav/files/alice/Vault', '/./remote.php/dav/files/alice/Vault', `${root}//Vault/`, '//Vault']) {
      const placed = normCryptScope(await placeRemotePath(written, plainOnly));
      // The imported spelling is the folder of the normal spelling, with the
      // files root once.
      expect(placed, written).toBe(normal);
      expect(placed.split('/remote.php/').length - 1, written).toBe(1);
    }
    // The start folder in one spelling, the folder in the other: one folder.
    expect(connectLandsOutsideOverlay(await placeRemotePath(folder, plainOnly), await placeRemotePath('/remote.php//dav/files/alice/Vault', plainOnly))).toBe(false);
    // The root written with a doubled slash is still the whole account.
    expect(await placeRemotePath('//', plainOnly)).toBe('//');
  });
});
