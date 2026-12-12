// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { describe, expect, it } from 'vitest';
import hub from '../components/IntroHub/MyServersPanel.tsx?raw';

const cli = readFileSync(
  fileURLToPath(new URL('../../src-tauri/src/bin/aeroftp_cli.rs', import.meta.url)),
  'utf8',
);

// `jianguoyunDavFolder` is a top-level key on the stored profile JSON. The
// GUI duplicate spreads the whole source profile and the CLI duplicate
// clones the whole stored object, so the answer survives a copy without
// either path naming the field. These checks pin that mechanism: a future
// field-by-field copy would drop the answer silently.
describe('profile duplicate keeps jianguoyunDavFolder', () => {
  it('GUI duplicate spreads the whole source profile', () => {
    const at = hub.indexOf('const dup: ServerProfile = {');
    expect(at, 'dup literal').toBeGreaterThan(0);
    expect(hub.slice(at, at + 200)).toContain('...source,');
  });

  it('CLI duplicate clones the whole stored profile object', () => {
    const at = cli.indexOf('fn duplicate_profile_in_vault(');
    expect(at, 'duplicate_profile_in_vault').toBeGreaterThan(0);
    const body = cli.slice(at, at + 4000);
    expect(body).toContain('let mut copy = source.clone();');
  });
});
