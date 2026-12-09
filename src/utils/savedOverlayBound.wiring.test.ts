// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { transformWithOxc } from 'vite';
import app from '../App.tsx?raw';
import { describe, expect, it, vi } from 'vitest';

// Runs the actual App closure that tells both GUI connects whether the saved
// profile behind them keeps its written start folder, the input that keeps
// an old-preset Jianguoyun `/dav` start folder (startAndScope): an encrypted
// folder bound, or the server's saved answer that a real `dav` folder
// exists. The slice runs from its `const` declaration to the next one;
// nothing is copied here.
const start = app.indexOf('\n  const savedKeepsWrittenStart =');
const end = app.indexOf('\n  const getProfileOverlayHint =', start + 1);
if (start < 0 || end < 0) throw new Error('Missing App closure boundary: savedKeepsWrittenStart .. getProfileOverlayHint');
const { code } = await transformWithOxc(app.slice(start, end), 'saved-keeps-written-start.ts');

function savedKeepsWrittenStart(
  loadSavedServerProfiles: () => Promise<unknown[]>,
  profileKeepsWrittenStart: (profile: unknown) => boolean,
) {
  return new Function(
    'loadSavedServerProfiles',
    'profileKeepsWrittenStart',
    `${code}\nreturn savedKeepsWrittenStart;`,
  )(loadSavedServerProfiles, profileKeepsWrittenStart) as (savedServerId?: string) => Promise<boolean>;
}

const keepsWritten = (profile: unknown) => {
  const p = profile as { aeroCryptOverlay?: { enabled?: boolean }; jianguoyunDavFolder?: string };
  return !!p.aeroCryptOverlay?.enabled || p.jianguoyunDavFolder === 'present';
};

const profiles = [
  { id: 'bound', aeroCryptOverlay: { enabled: true, kind: 'rclone-crypt' } },
  { id: 'dav', jianguoyunDavFolder: 'present' },
  { id: 'off', aeroCryptOverlay: { enabled: false, kind: 'rclone-crypt' }, jianguoyunDavFolder: 'absent' },
  { id: 'plain' },
];

describe('App savedKeepsWrittenStart', () => {
  it.each([
    ['bound', true],
    ['dav', true],
    ['off', false],
    ['plain', false],
    ['missing', false],
  ] as const)('reads the keep-written answer of saved profile %s as %s', async (id, expected) => {
    const read = vi.fn(async () => profiles);
    await expect(savedKeepsWrittenStart(read, keepsWritten)(id)).resolves.toBe(expected);
    expect(read).toHaveBeenCalledTimes(1);
  });

  it('keeps the start folder for a connect with no saved profile, without reading the profiles', async () => {
    const read = vi.fn(async () => profiles);
    await expect(savedKeepsWrittenStart(read, keepsWritten)(undefined)).resolves.toBe(false);
    expect(read).not.toHaveBeenCalled();
  });

  // Profiles that cannot be read count as keeping the folder: the start
  // folder is then kept as the profile wrote it, never moved to the root.
  it('counts a profile list that cannot be read as keeping the folder', async () => {
    const read = vi.fn(async () => { throw new Error('vault locked'); });
    await expect(savedKeepsWrittenStart(read, keepsWritten)('bound')).resolves.toBe(true);
  });
});

// Both saved-profile connects ask the server once for the `dav` answer
// before they read the keep-written flag, so a fresh "present" is seen by
// the same connect.
describe('App Jianguoyun dav probe wiring', () => {
  const CONNECTS = [
    { params: 'effectiveParams', bound: 'qcBound' },
    { params: 'normalizedParams', bound: 'savedBound' },
  ];

  it.each(CONNECTS)('settles the saved profile before $bound is read', ({ params, bound }) => {
    const probe = `invoke('settle_saved_jianguoyun_dav_folder', { savedServerId: ${params}.savedServerId })`;
    const read = `savedKeepsWrittenStart(${params}.savedServerId)`;
    const probeAt = app.indexOf(probe);
    const readAt = app.indexOf(read);
    expect(probeAt, probe).toBeGreaterThan(0);
    expect(readAt, read).toBeGreaterThan(probeAt);
    expect(app.slice(probeAt, readAt)).toContain(`const ${bound} = await`);
  });
});
