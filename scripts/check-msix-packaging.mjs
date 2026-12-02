// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
//
// Dedicated packaging check for scripts/build-msix.ps1 (NOT part of
// test:unit): it executes the Invoke-Magick helper extracted from the build
// script under pwsh with a child process whose exit code we control via
// process.execPath, proving the throw comes from the child's $LASTEXITCODE
// and not from a missing command. Fails loudly when pwsh is unavailable.
//
// Run with: node scripts/check-msix-packaging.mjs   (or npm run check:msix-packaging)

import { execFileSync, spawnSync } from 'node:child_process';
import { readFileSync } from 'node:fs';

const probe = spawnSync('pwsh', ['-NoProfile', '-Command', 'exit 0']);
if (probe.error || probe.status !== 0) {
  console.error('FAIL: pwsh is not available; install PowerShell to run this packaging check');
  process.exit(1);
}

const src = readFileSync('scripts/build-msix.ps1', 'utf8');
const match = src.match(/function Invoke-Magick[\s\S]*?\n}/);
if (!match) {
  console.error('FAIL: Invoke-Magick helper not found in scripts/build-msix.ps1');
  process.exit(1);
}
const helper = match[0];

// node exits with the given code, on every OS vitest/pwsh run on.
// The node path reaches pwsh through the environment, never inside the
// command text, so no character in it (ASCII or typographic apostrophe)
// can break PowerShell quoting.
const run = (code) =>
  execFileSync('pwsh', ['-NoProfile', '-Command',
    `${helper}; Invoke-Magick $env:AEROFTP_CHECK_NODE @('-e', 'process.exit(${code})')`],
    { stdio: 'pipe', env: { ...process.env, AEROFTP_CHECK_NODE: process.execPath } });

let ok = true;
try {
  run(1);
  console.error('FAIL: child exit 1 did not throw');
  ok = false;
} catch (e) {
  if (/magick failed \(1\)/.test(String(e))) {
    console.log('PASS: child exit 1 throws "magick failed (1)" (the throw is the child exit code, not a missing command)');
  } else {
    console.error('FAIL: unexpected error for child exit 1:', String(e).split('\n')[0]);
    ok = false;
  }
}
try {
  run(0);
  console.log('PASS: child exit 0 does not throw');
} catch (e) {
  console.error('FAIL: child exit 0 threw:', String(e).split('\n')[0]);
  ok = false;
}
process.exit(ok ? 0 : 1);
