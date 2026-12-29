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
// The desktop app and the CLI must also reserve 8 MB for the main thread stack
// (src-tauri/build.rs). v4.3.0 shipped the app with the 1 MB default and it
// closed with 0xC00000FD when AeroAgent opened.
//
// Run with: node scripts/check-windows-exe-manifest.mjs <exe> [<exe> ...]
// Tests:    node --test scripts/check-windows-exe-manifest.test.mjs

import { readFileSync } from 'node:fs';
import { basename } from 'node:path';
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

const MIN_STACK_RESERVE = 8 * 1024 * 1024;
const NEEDS_LARGE_STACK = new Set(['aeroftp.exe', 'aeroftp-cli.exe']);

// Returns the list of problems with the main thread stack one executable
// reserves: SizeOfStackReserve in the PE32+ optional header.
export function checkStackReserve(name, bytes) {
  if (!NEEDS_LARGE_STACK.has(name.toLowerCase())) return [];
  const pe = bytes.length >= 0x40 ? bytes.readUInt32LE(0x3c) : 0;
  const optional = pe + 24;
  if (
    pe === 0 ||
    bytes.length < optional + 80 ||
    bytes.toString('latin1', pe, pe + 4) !== 'PE\0\0' ||
    bytes.readUInt16LE(optional) !== 0x20b
  ) {
    return ['not a 64-bit Windows executable, the stack reserve cannot be read'];
  }
  const reserve = Number(bytes.readBigUInt64LE(optional + 72));
  return reserve < MIN_STACK_RESERVE
    ? [`main thread stack reserve is ${reserve} bytes, expected at least ${MIN_STACK_RESERVE}`]
    : [];
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const files = process.argv.slice(2);
  if (files.length === 0) {
    console.error('FAIL: no executable given');
    process.exit(1);
  }
  let ok = true;
  for (const file of files) {
    const bytes = readFileSync(file);
    const problems = [...checkExecutableText(bytes.toString('latin1')), ...checkStackReserve(basename(file), bytes)];
    if (problems.length > 0) {
      for (const p of problems) console.error(`FAIL: ${file}: ${p}`);
      ok = false;
    } else {
      console.log(`ok: ${file}`);
    }
  }
  process.exit(ok ? 0 : 1);
}
