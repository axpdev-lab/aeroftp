// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
//
// Dedicated packaging check for scripts/build-msix.ps1 (NOT part of
// test:unit): it runs two helpers extracted from the build script under pwsh.
// - Invoke-Magick, with a child process whose exit code we control via
//   process.execPath, proving the throw comes from the child's $LASTEXITCODE
//   and not from a missing command.
// - Assert-ManifestApplications, on the rendered manifest and on copies of it
//   with one defect each, in a disposable stage folder.
// Fails loudly when pwsh is unavailable.
//
// Run with: node scripts/check-msix-packaging.mjs   (or npm run check:msix-packaging)

import { execFileSync, spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const probe = spawnSync('pwsh', ['-NoProfile', '-Command', 'exit 0']);
if (probe.error || probe.status !== 0) {
  console.error('FAIL: pwsh is not available; install PowerShell to run this packaging check');
  process.exit(1);
}

const src = readFileSync('scripts/build-msix.ps1', 'utf8');
const extract = (name) => {
  const match = src.match(new RegExp(`function ${name}\\([\\s\\S]*?\\n}`));
  if (!match) {
    console.error(`FAIL: ${name} helper not found in scripts/build-msix.ps1`);
    process.exit(1);
  }
  return match[0];
};
const helper = extract('Invoke-Magick');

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

// the guard only protects the package while the build calls it
const guard = extract('Assert-ManifestApplications');
if (!/^ {2}Assert-ManifestApplications \$doc \$stage$/m.test(src)) {
  console.error('FAIL: the build does not call Assert-ManifestApplications on the rendered manifest');
  ok = false;
}
const manifest = readFileSync('src-tauri/msix/AppxManifest.xml.in', 'utf8')
  .replace('{{VERSION}}', '1.2.3.0')
  .replace('{{ASSOCIATIONS}}', readFileSync('src-tauri/msix/associations-generated.xml', 'utf8'));
const edit = (from, to) => {
  if (!manifest.includes(from)) {
    console.error(`FAIL: the manifest template no longer contains ${from}`);
    process.exit(1);
  }
  return manifest.replace(from, to);
};
const cases = [
  ['the manifest template', manifest, null],
  ['a hidden application', edit('<uap:VisualElements', '<uap:VisualElements AppListEntry="none"'), /headless app/],
  ['a missing Application executable', edit('<Application Id="AeroFTP" Executable="AeroFTP.exe"', '<Application Id="AeroFTP" Executable="absent-app.exe"'), /missing executable: absent-app\.exe/],
  ['a missing Extension executable', edit('Category="windows.appExecutionAlias" Executable="aeroftp-cli.exe"', 'Category="windows.appExecutionAlias" Executable="absent-alias.exe"'), /missing executable: absent-alias\.exe/],
];
const stage = mkdtempSync(join(tmpdir(), 'aeroftp-msix-check-'));
try {
  for (const exe of ['AeroFTP.exe', 'aeroftp-cli.exe']) writeFileSync(join(stage, exe), '');
  for (const [name, xml, expected] of cases) {
    writeFileSync(join(stage, 'AppxManifest.xml'), xml);
    // paths reach pwsh through the environment, as above
    const result = spawnSync('pwsh', ['-NoProfile', '-Command',
      `${guard}; try { Assert-ManifestApplications ([xml](Get-Content (Join-Path $env:AEROFTP_CHECK_STAGE 'AppxManifest.xml') -Raw)) $env:AEROFTP_CHECK_STAGE; 'accepted' } catch { "refused: $_" }`],
      { encoding: 'utf8', env: { ...process.env, AEROFTP_CHECK_STAGE: stage } });
    const said = result.stdout.trim();
    if (expected ? said.startsWith('refused: ') && expected.test(said) : said === 'accepted') {
      console.log(`PASS: ${name}: ${said}`);
    } else {
      console.error(`FAIL: ${name}: ${said || result.stderr.trim()}`);
      ok = false;
    }
  }
} finally {
  rmSync(stage, { recursive: true, force: true });
}
process.exit(ok ? 0 : 1);
