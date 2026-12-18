// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
//
// Checks the application manifest embedded in shipped Windows executables.
// tauri-build links one resource file (manifest, icon, version) into every
// bin, so AeroFTP.exe, aeroftp-cli.exe and aeroftp-dispatch.exe (packed as
// aftp.exe in the MSIX) must all carry windows/app.manifest. The Microsoft
// Store certification kit (WACK test 92) flags an executable that does not
// declare DPI awareness, and the CLI bins never open a window that would set
// it at run time. Each file must embed:
//   - <dpiAwareness> starting with PerMonitorV2,
//   - <dpiAware> true/pm (the pre-1607 fallback),
//   - the Microsoft.Windows.Common-Controls 6.0.0.0 dependency.
// The manifest is stored as plain UTF-8 XML inside the RT_MANIFEST resource,
// so it is found by scanning the file bytes for the <assembly> element.
//
// Run with: node scripts/check-windows-exe-manifest.mjs <exe> [<exe> ...]

import { readFileSync } from 'node:fs';

const files = process.argv.slice(2);
if (files.length === 0) {
  console.error('FAIL: no executable given');
  process.exit(1);
}

const checks = [
  ['dpiAwareness PerMonitorV2', /<dpiAwareness\b[^>]*>\s*PerMonitorV2\b/],
  ['dpiAware true/pm', /<dpiAware\b[^>]*>\s*true\/pm\s*</],
  [
    'Common-Controls 6.0.0.0 dependency',
    /<assemblyIdentity\b(?=[^>]*\bname="Microsoft\.Windows\.Common-Controls")(?=[^>]*\bversion="6\.0\.0\.0")[^>]*>/,
  ],
];

let ok = true;
for (const file of files) {
  const text = readFileSync(file).toString('latin1');
  const manifests = text.match(/<assembly\b[\s\S]*?<\/assembly>/g) ?? [];
  if (manifests.length !== 1) {
    console.error(`FAIL: ${file}: expected one embedded manifest, found ${manifests.length}`);
    ok = false;
    continue;
  }
  // A commented-out declaration must not count: match the markup only.
  const markup = manifests[0].replace(/<!--[\s\S]*?-->/g, '');
  const missing = checks.filter(([, re]) => !re.test(markup)).map(([name]) => name);
  if (missing.length > 0) {
    console.error(`FAIL: ${file}: embedded manifest lacks ${missing.join(', ')}`);
    ok = false;
  } else {
    console.log(`ok: ${file}`);
  }
}
process.exit(ok ? 0 : 1);
