// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { transformWithOxc } from 'vite';
import app from '../App.tsx?raw';
import { describe, expect, it, vi } from 'vitest';

// Runs the actual App closure that tells both GUI connects whether the saved
// profile behind them has an encrypted folder bound, the input that keeps an
// old-preset Jianguoyun `/dav` start folder (startAndScope). The slice runs
// from its `const` declaration to the next one; nothing is copied here.
const start = app.indexOf('\n  const savedOverlayBound =');
const end = app.indexOf('\n  const getProfileOverlayHint =', start + 1);
if (start < 0 || end < 0) throw new Error('Missing App closure boundary: savedOverlayBound .. getProfileOverlayHint');
const { code } = await transformWithOxc(app.slice(start, end), 'saved-overlay-bound.ts');

function savedOverlayBound(loadSavedServerProfiles: () => Promise<unknown[]>) {
  return new Function('loadSavedServerProfiles', `${code}\nreturn savedOverlayBound;`)(
    loadSavedServerProfiles,
  ) as (savedServerId?: string) => Promise<boolean>;
}

const profiles = [
  { id: 'bound', aeroCryptOverlay: { enabled: true, kind: 'rclone-crypt' } },
  { id: 'off', aeroCryptOverlay: { enabled: false, kind: 'rclone-crypt' } },
  { id: 'plain' },
];

describe('App savedOverlayBound', () => {
  it.each([
    ['bound', true],
    ['off', false],
    ['plain', false],
    ['missing', false],
  ] as const)('reads the binding of saved profile %s as %s', async (id, expected) => {
    const read = vi.fn(async () => profiles);
    await expect(savedOverlayBound(read)(id)).resolves.toBe(expected);
    expect(read).toHaveBeenCalledTimes(1);
  });

  it('is unbound for a connect with no saved profile, without reading the profiles', async () => {
    const read = vi.fn(async () => profiles);
    await expect(savedOverlayBound(read)(undefined)).resolves.toBe(false);
    expect(read).not.toHaveBeenCalled();
  });

  // Profiles that cannot be read count as bound: the start folder is then
  // kept as the profile wrote it, never moved to the root under a binding.
  it('counts a profile list that cannot be read as bound', async () => {
    const read = vi.fn(async () => { throw new Error('vault locked'); });
    await expect(savedOverlayBound(read)('bound')).resolves.toBe(true);
  });
});
