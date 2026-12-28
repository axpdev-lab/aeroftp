// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
//
// Checks the application manifest embedded in shipped Windows executables.
// tauri-build links one resource file (manifest, icon, version) into every
// bin, so AeroFTP.exe, aeroftp-cli.exe and aeroftp-dispatch.exe (packed as
// aftp.exe in the NSIS installer) must all carry windows/app.manifest. The Microsoft
// Store certification kit (WACK test 92) flags an executable that does not
// declare DPI awareness, and the CLI bins never open a window that would set
// it at run time. Each file must embed exactly one manifest with:
//   - <dpiAwareness> in the SMI/2016/WindowsSettings namespace whose first
//     comma-separated value is exactly PerMonitorV2,
//   - <dpiAware> in the SMI/2005/WindowsSettings namespace with the value
//     true/pm (the pre-1607 fallback),
//   - the Microsoft.Windows.Common-Controls 6.0.0.0 dependency.
// The manifest is stored as plain UTF-8 XML inside the RT_MANIFEST resource,
// so it is found by scanning the file bytes for the <assembly> element. XML
// comments are removed before the scan, so a commented-out declaration or a
// commented-out <assembly> block counts for nothing. Each DPI element must
// declare its namespace itself, as windows/app.manifest does: an element
// without it would inherit asm.v3 and Windows would ignore it.
//
// Run with: node scripts/check-windows-exe-manifest.mjs <exe> [<exe> ...]
// Tests:    node --test scripts/check-windows-exe-manifest.test.mjs

import { readFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';

const NS_2005 = 'http://schemas.microsoft.com/SMI/2005/WindowsSettings';
const NS_2016 = 'http://schemas.microsoft.com/SMI/2016/WindowsSettings';

// The default-namespace declaration of one start tag. Attributes are read in
// order with their quoting, so only a whole xmlns attribute counts: not one
// that only ends in xmlns (data-xmlns), not a prefixed xmlns:ws, and not the
// text xmlns="..." inside another attribute's quoted value.
const defaultNamespace = (attrs) => {
  for (const [, name, double, single] of attrs.matchAll(/([^\s=]+)\s*=\s*(?:"([^"]*)"|'([^']*)')/g)) {
    if (name === 'xmlns') return double ?? single;
  }
  return undefined;
};

const elements = (markup, name) =>
  [...markup.matchAll(new RegExp(`<${name}\\b([^>]*)>([^<]*)</${name}\\s*>`, 'g'))].map(
    ([, attrs, value]) => ({ ns: defaultNamespace(attrs), value: value.trim() }),
  );

const checks = [
  [
    'dpiAwareness PerMonitorV2',
    (m) => elements(m, 'dpiAwareness').some((e) => e.ns === NS_2016 && e.value.split(',')[0].trim() === 'PerMonitorV2'),
  ],
  [
    'dpiAware true/pm',
    (m) => elements(m, 'dpiAware').some((e) => e.ns === NS_2005 && e.value.toLowerCase() === 'true/pm'),
  ],
  [
    'Common-Controls 6.0.0.0 dependency',
    (m) =>
      /<assemblyIdentity\b(?=[^>]*\bname="Microsoft\.Windows\.Common-Controls")(?=[^>]*\bversion="6\.0\.0\.0")[^>]*>/.test(m),
  ],
];

// Returns the list of problems found in the text of one executable; empty
// means the embedded manifest passes.
export function checkExecutableText(text) {
  const uncommented = text.replace(/<!--[\s\S]*?-->/g, '');
  const manifests = uncommented.match(/<assembly\b[\s\S]*?<\/assembly>/g) ?? [];
  if (manifests.length !== 1) return [`expected one embedded manifest, found ${manifests.length}`];
  const missing = checks.filter(([, ok]) => !ok(manifests[0])).map(([name]) => name);
  return missing.length > 0 ? [`embedded manifest lacks ${missing.join(', ')}`] : [];
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const files = process.argv.slice(2);
  if (files.length === 0) {
    console.error('FAIL: no executable given');
    process.exit(1);
  }
  let ok = true;
  for (const file of files) {
    const problems = checkExecutableText(readFileSync(file).toString('latin1'));
    if (problems.length > 0) {
      for (const p of problems) console.error(`FAIL: ${file}: ${p}`);
      ok = false;
    } else {
      console.log(`ok: ${file}`);
    }
  }
  process.exit(ok ? 0 : 1);
}
