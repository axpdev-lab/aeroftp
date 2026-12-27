// The curve25519-dalek lock guard stands in for an advisory ignore by ID: it must
// reject every copy affected by RUSTSEC-2026-0620 that audit.toml does not
// document for that lockfile, and accept the documented copies, 4.1.4 and >= 5.1.0.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const require = createRequire(import.meta.url);
const { CURVE25519_LOCKS, checkCurve25519Lock } = require('./security-regression.cjs');
const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');

const MAIN = CURVE25519_LOCKS.find((lock) => lock.file === 'src-tauri/Cargo.lock');
const PEER = CURVE25519_LOCKS.find((lock) => lock.file === 'src-tauri/peer-l0/Cargo.lock');

const entry = (name, version) =>
  `[[package]]\nname = "${name}"\nversion = "${version}"\nsource = "registry+https://github.com/rust-lang/crates.io-index"\n`;
const lockWith = (...versions) =>
  ['version = 4\n', entry('curve25519-dalek-derive', '0.1.1'), ...versions.map((v) => entry('curve25519-dalek', v))].join('\n');

const rejects = (lock, content) =>
  assert.throws(() => checkCurve25519Lock(lock.file, content, lock.documented), /RUSTSEC-2026-0620/);
const accepts = (lock, content) =>
  assert.doesNotThrow(() => checkCurve25519Lock(lock.file, content, lock.documented));

test('affected 5.x copies are rejected in both lockfiles', () => {
  for (const lock of [MAIN, PEER]) {
    for (const version of ['5.0.0', '5.0.1', '5.1.0-rc.1']) {
      rejects(lock, lockWith(version));
    }
  }
});

test('a 4.x copy below 4.1.4 is rejected in both lockfiles', () => {
  for (const lock of [MAIN, PEER]) {
    for (const version of ['4.0.0', '4.1.2', '4.1.3', '4.1.4-rc.1']) {
      rejects(lock, lockWith(version));
    }
  }
});

test('a documented copy is accepted only in the lockfile that documents it', () => {
  accepts({ ...PEER, documented: ['5.0.0-rc.0'] }, lockWith('5.0.0-rc.0'));
  rejects(PEER, lockWith('5.0.0-rc.0'));
  rejects(MAIN, lockWith('5.0.0-rc.0'));
});

test('patched releases are accepted', () => {
  for (const lock of [MAIN, PEER]) {
    accepts(lock, lockWith('4.1.4'));
    accepts(lock, lockWith('5.1.0'));
    accepts(lock, lockWith('5.2.0'));
    accepts(lock, lockWith('6.0.0'));
  }
});

test('one affected copy next to allowed copies still fails the lockfile', () => {
  rejects(MAIN, lockWith('4.1.4', '5.1.0', '5.0.0'));
  rejects(PEER, lockWith('4.1.4', '5.1.1', '5.0.1'));
});

test('a lockfile with no curve25519-dalek entry fails instead of passing silently', () => {
  assert.throws(
    () => checkCurve25519Lock(MAIN.file, entry('curve25519-dalek-derive', '0.1.1'), MAIN.documented),
    /no curve25519-dalek entry parsed/
  );
});

test('the checked-in lockfiles pass the guard', () => {
  for (const lock of CURVE25519_LOCKS) {
    accepts(lock, fs.readFileSync(path.join(ROOT, lock.file), 'utf8'));
  }
});
