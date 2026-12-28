// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
//
// Tests for scripts/check-windows-exe-manifest.mjs. The fixtures start from
// the real src-tauri/windows/app.manifest, framed by binary bytes the way the
// RT_MANIFEST resource sits inside an executable.
//
// Run with: node --test scripts/check-windows-exe-manifest.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

import { checkExecutableText, checkStackReserve } from './check-windows-exe-manifest.mjs';

const manifest = readFileSync(new URL('../src-tauri/windows/app.manifest', import.meta.url), 'utf8');
const exe = (body) => `MZ\u0090\u0000PE\u0000\u0000${body}\u0000\u0000ÿþ`;
const edit = (from, to) => {
  assert.ok(manifest.includes(from), `fixture anchor missing from app.manifest: ${from}`);
  return manifest.replace(from, to);
};
const dpiBlock = /<dpiAware\b[\s\S]*?<\/dpiAwareness>/.exec(manifest)[0];
const noDpi = edit(dpiBlock, '');

test('the shipped app.manifest passes', () => {
  assert.deepEqual(checkExecutableText(exe(manifest)), []);
});

test('a manifest without DPI declarations fails', () => {
  assert.deepEqual(checkExecutableText(exe(noDpi)), [
    'embedded manifest lacks dpiAwareness PerMonitorV2, dpiAware true/pm',
  ]);
});

test('commented-out DPI declarations count for nothing', () => {
  const body = edit(dpiBlock, `<!-- ${dpiBlock} -->`);
  assert.deepEqual(checkExecutableText(exe(body)), [
    'embedded manifest lacks dpiAwareness PerMonitorV2, dpiAware true/pm',
  ]);
});

test('a comment ending in </assembly> cannot supply the declarations', () => {
  const body = noDpi.replace('<assembly', `<!-- <assembly>${dpiBlock}</assembly> -->\n<assembly`);
  assert.deepEqual(checkExecutableText(exe(body)), [
    'embedded manifest lacks dpiAwareness PerMonitorV2, dpiAware true/pm',
  ]);
});

test('a commented-out assembly block beside the real manifest is not a second manifest', () => {
  const body = `<!-- <assembly>old</assembly> -->\n${manifest}`;
  assert.deepEqual(checkExecutableText(exe(body)), []);
});

test('two embedded manifests fail', () => {
  assert.deepEqual(checkExecutableText(exe(manifest + manifest)), [
    'expected one embedded manifest, found 2',
  ]);
});

test('dpiAwareness without its 2016 namespace fails', () => {
  const body = edit(
    '<dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">',
    '<dpiAwareness>',
  );
  assert.deepEqual(checkExecutableText(exe(body)), ['embedded manifest lacks dpiAwareness PerMonitorV2']);
});

test('an attribute that only ends in xmlns is not a namespace declaration', () => {
  for (const attr of ['data-xmlns', 'xxmlns', 'xmlns:ws']) {
    const body = edit(
      '<dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">',
      `<dpiAwareness ${attr}="http://schemas.microsoft.com/SMI/2016/WindowsSettings">`,
    );
    assert.deepEqual(checkExecutableText(exe(body)), ['embedded manifest lacks dpiAwareness PerMonitorV2'], attr);
  }
});

test('xmlns text inside another attribute value is not a namespace declaration', () => {
  for (const attr of [
    `title="note xmlns='http://schemas.microsoft.com/SMI/2016/WindowsSettings'"`,
    `title='note xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings"'`,
  ]) {
    const body = edit(
      '<dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">',
      `<dpiAwareness ${attr}>`,
    );
    assert.deepEqual(checkExecutableText(exe(body)), ['embedded manifest lacks dpiAwareness PerMonitorV2'], attr);
  }
});

test('a namespace declared with single quotes is read', () => {
  const body = edit(
    '<dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">',
    "<dpiAwareness xmlns='http://schemas.microsoft.com/SMI/2016/WindowsSettings'>",
  );
  assert.deepEqual(checkExecutableText(exe(body)), []);
});

test('dpiAware without its 2005 namespace fails', () => {
  const body = edit('<dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">', '<dpiAware>');
  assert.deepEqual(checkExecutableText(exe(body)), ['embedded manifest lacks dpiAware true/pm']);
});

test('a first dpiAwareness value other than exactly PerMonitorV2 fails', () => {
  for (const value of ['PerMonitorV2-invalid, PerMonitor', 'PerMonitor, PerMonitorV2', 'PerMonitorV22']) {
    const body = edit('>PerMonitorV2, PerMonitor<', `>${value}<`);
    assert.deepEqual(checkExecutableText(exe(body)), ['embedded manifest lacks dpiAwareness PerMonitorV2'], value);
  }
});

test('a manifest without the Common-Controls 6 dependency fails', () => {
  const body = edit('name="Microsoft.Windows.Common-Controls"', 'name="Microsoft.Windows.Other"');
  assert.deepEqual(checkExecutableText(exe(body)), ['embedded manifest lacks Common-Controls 6.0.0.0 dependency']);
});

const executable = (reserve) => {
  const bytes = Buffer.alloc(0x200);
  bytes.writeUInt32LE(0x80, 0x3c);
  bytes.write('PE\0\0', 0x80, 'latin1');
  bytes.writeUInt16LE(0x20b, 0x98);
  bytes.writeBigUInt64LE(BigInt(reserve), 0x98 + 72);
  return bytes;
};

test('the app and the CLI must reserve 8 MB of main thread stack', () => {
  for (const name of ['AeroFTP.exe', 'aeroftp-cli.exe']) {
    assert.match(checkStackReserve(name, executable(1024 * 1024))[0], /1048576 bytes/);
    assert.deepEqual(checkStackReserve(name, executable(8 * 1024 * 1024)), []);
    assert.equal(checkStackReserve(name, Buffer.alloc(16)).length, 1);
  }
  assert.deepEqual(checkStackReserve('aeroftp-dispatch.exe', executable(1024 * 1024)), []);
});
