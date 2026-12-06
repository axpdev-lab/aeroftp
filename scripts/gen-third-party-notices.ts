#!/usr/bin/env npx tsx
/**
 * AeroFTP Third-Party License Notices Generator
 *
 * Scans locked dependency trees:
 *   - Cargo: src-tauri/Cargo.lock filtered by cargo tree --target all -e normal,build
 *   - npm: package-lock.json (production dependencies only, traversed by lock entries)
 *
 * Verifies licenses against GPL-3.0-or-later distribution compatibility,
 * and outputs THIRD-PARTY-NOTICES.md with full license texts, copyright lines,
 * Apache NOTICE files, deduplicated text sections, and standard SPDX texts
 * for packages without dedicated license files.
 *
 * Bundled in distributions: deb, rpm, AppImage, snap, DMG, MSI.
 * (Note: Flatpak packaging is maintained separately in the FlatPark repository).
 *
 * Standard license texts sourced from SPDX License List v3.26.0 (spdx.org/licenses).
 *
 * Usage:
 *   npx tsx scripts/gen-third-party-notices.ts --check
 *   npx tsx scripts/gen-third-party-notices.ts --write
 */

import { execFileSync } from 'node:child_process';
import * as crypto from 'node:crypto';
import * as fs from 'node:fs';
import * as path from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const ROOT = path.resolve(__dirname, '..');
const NOTICES_FILE = path.join(ROOT, 'THIRD-PARTY-NOTICES.md');
export const SPDX_STANDARD_LICENSES_FILE = path.join(__dirname, 'spdx-standard-licenses.json');

export interface ComponentInfo {
  name: string;
  version: string;
  license: string;
  repository?: string;
  source: 'cargo' | 'npm';
  licenseFiles: { filename: string; content: string; vendored?: boolean }[];
  noticeFiles: { filename: string; content: string; vendored?: boolean }[];
  authors?: string[];
  packageDir?: string;
  /** Which installed package this is (Cargo package id, npm lockfile path): two sources can ship the same name and version. */
  instance?: string;
}

/** The key of one installed package: its instance when known, else its source, name and version. */
export function instanceKey(c: { source: string; name: string; version: string; instance?: string }): string {
  return c.instance ?? `${c.source}:${c.name}@${c.version}`;
}

/**
 * Byte-wise ASCII string comparator for deterministic sorting across platforms and locales.
 */
export const compareStrings = (a: string, b: string): number => (a < b ? -1 : a > b ? 1 : 0);

/**
 * Pinned table of name@version -> license for crates that do not declare
 * an SPDX license expression in their Cargo.toml manifest (e.g. using license_file).
 * If a crate is not listed here and lacks an SPDX license, generation fails.
 */
export const PINNED_CRATE_LICENSES: Record<string, string> = {
  'gopenpgp-sys@0.3.9': 'MIT',
  'proton-crypto@0.14.1': 'MIT',
  'proton-crypto-account@0.20.1': 'MIT',
  'proton-rpgp@0.9.0': 'MIT',
  'proton-srp@0.8.4': 'MIT',
  'sigstore-protobuf-specs-derive@0.0.1': 'Apache-2.0',
};

export interface NonFreeException {
  crateName: string;
  version: string;
  author: string;
  licenseName: string;
  sourceFile: string;
  facts: string;
  /**
   * A standalone page with the exception's license text, generated from the
   * same file as the notices and checked with them: GitHub does not display
   * THIRD-PARTY-NOTICES.md (over 2 MB), so the README links here.
   */
  document: string;
}

/**
 * Pinned list of known non-free component exceptions confirmed by maintainer decision.
 * Generation fails if any component declared here disappears from the dependency tree,
 * or if any component containing non-free restrictions is not listed here.
 */
export const KNOWN_NON_FREE_EXCEPTIONS: NonFreeException[] = [
  {
    crateName: 'unrar_sys',
    version: '0.5.8',
    author: 'Alexander Roshal',
    licenseName: 'UnRAR License',
    sourceFile: 'vendor/unrar/license.txt',
    document: 'docs/UNRAR-LICENSE.md',
    facts:
      'RAR extraction uses the UnRAR source code by Alexander Roshal (through the unrar crate, vendored unrar_sys), distributed under its own license, which allows it to be used and redistributed but forbids using it to re-create the RAR compression algorithm. AeroFTP only extracts RAR archives and never creates them. The UnRAR license is not a free-software license, and it is not GPL-compatible.',
  },
];

export interface FallbackAttribution {
  author: string;
  copyrightHolder?: string;
  year?: string;
  source: string;
}

/**
 * Pinned reviewed attributions for components that declare standard open-source licenses
 * without physical license texts or manifest author entries.
 */
export const PINNED_FALLBACK_ATTRIBUTIONS: Record<string, FallbackAttribution> = {
  'alloc-stdlib@0.2.4': {
    author: 'Daniel Reiter Horn <danielrh@dropbox.com>',
    copyrightHolder: 'Dropbox, Inc.',
    year: '2016',
    source: 'https://github.com/dropbox/rust-alloc-no-stdlib/blob/master/LICENSE (repository LICENSE: Copyright (c) 2016 Dropbox, Inc.; Cargo.toml authors: Daniel Reiter Horn)',
  },
  'cx448@0.1.1': {
    author: 'Friedel Ziegelmayer (port to RustCrypto), based on crate-crypto/x448 by Kevaundray Wedderburn',
    source: 'https://github.com/dignifiedquire/cx448 (README: based on crate-crypto/x448 by Kevaundray Wedderburn, BSD-3-Clause, and RustCrypto/elliptic-curves#1121)',
  },
  'dispatch2@0.3.1': {
    author: 'Mads Marquart <mads@marquart.dk>, Mary <mary@mary.zone>',
    source: 'https://github.com/madsmtm/objc2/blob/master/crates/dispatch2/Cargo.toml (Cargo.toml authors; no copyright notice in the published dispatch2 package)',
  },
  'whisper-rs-sys@0.15.0': {
    author: 'the whisper-rs project (codeberg.org/tazz4843/whisper-rs)',
    source: 'https://codeberg.org/tazz4843/whisper-rs (Cargo.toml repository; the crate declares no authors, and its only license file, whisper.cpp/LICENSE, is the license of the vendored whisper.cpp)',
  },
  'jni-macros@0.22.4': {
    author: 'jni team',
    source: 'https://github.com/jni-rs/jni-rs/blob/master/Cargo.toml (Cargo.toml authors in parent jni crate; no copyright notice in the published jni-macros package)',
  },
  'libappindicator-sys@0.9.0': {
    author: 'Mikkel Hougesen',
    source: 'https://github.com/Hougesen/libappindicator-rs (crate maintainer and repository owner; no copyright notice in the published libappindicator-sys package)',
  },
  'objc2-app-kit@0.3.2': {
    author: 'Mads Marquart <mads@marquart.dk>',
    source: 'https://github.com/madsmtm/objc2/blob/master/Cargo.toml (workspace maintainer and author in parent objc2 Cargo.toml; no copyright notice in the published objc2-app-kit package)',
  },
  'objc2-cloud-kit@0.3.2': {
    author: 'Mads Marquart <mads@marquart.dk>',
    source: 'https://github.com/madsmtm/objc2/blob/master/Cargo.toml (workspace maintainer and author in parent objc2 Cargo.toml; no copyright notice in the published objc2-cloud-kit package)',
  },
  'objc2-core-data@0.3.2': {
    author: 'Mads Marquart <mads@marquart.dk>',
    source: 'https://github.com/madsmtm/objc2/blob/master/Cargo.toml (workspace maintainer and author in parent objc2 Cargo.toml; no copyright notice in the published objc2-core-data package)',
  },
  'objc2-core-foundation@0.3.2': {
    author: 'Mads Marquart <mads@marquart.dk>',
    source: 'https://github.com/madsmtm/objc2/blob/master/Cargo.toml (workspace maintainer and author in parent objc2 Cargo.toml; no copyright notice in the published objc2-core-foundation package)',
  },
  'objc2-core-graphics@0.3.2': {
    author: 'Mads Marquart <mads@marquart.dk>',
    source: 'https://github.com/madsmtm/objc2/blob/master/Cargo.toml (workspace maintainer and author in parent objc2 Cargo.toml; no copyright notice in the published objc2-core-graphics package)',
  },
  'objc2-core-image@0.3.2': {
    author: 'Mads Marquart <mads@marquart.dk>',
    source: 'https://github.com/madsmtm/objc2/blob/master/Cargo.toml (workspace maintainer and author in parent objc2 Cargo.toml; no copyright notice in the published objc2-core-image package)',
  },
  'objc2-core-location@0.3.2': {
    author: 'Mads Marquart <mads@marquart.dk>',
    source: 'https://github.com/madsmtm/objc2/blob/master/Cargo.toml (workspace maintainer and author in parent objc2 Cargo.toml; no copyright notice in the published objc2-core-location package)',
  },
  'objc2-core-services@0.3.2': {
    author: 'Mads Marquart <mads@marquart.dk>',
    source: 'https://github.com/madsmtm/objc2/blob/master/Cargo.toml (workspace maintainer and author in parent objc2 Cargo.toml; no copyright notice in the published objc2-core-services package)',
  },
  'objc2-core-text@0.3.2': {
    author: 'Mads Marquart <mads@marquart.dk>',
    source: 'https://github.com/madsmtm/objc2/blob/master/Cargo.toml (workspace maintainer and author in parent objc2 Cargo.toml; no copyright notice in the published objc2-core-text package)',
  },
  'objc2-core-wlan@0.3.2': {
    author: 'Mads Marquart <mads@marquart.dk>',
    source: 'https://github.com/madsmtm/objc2/blob/master/Cargo.toml (workspace maintainer and author in parent objc2 Cargo.toml; no copyright notice in the published objc2-core-wlan package)',
  },
  'objc2-encode@4.1.0': {
    author: 'Mads Marquart <mads@marquart.dk>',
    source: 'https://github.com/madsmtm/objc2/blob/master/Cargo.toml (workspace maintainer and author in parent objc2 Cargo.toml; no copyright notice in the published objc2-encode package)',
  },
  'objc2-exception-helper@0.1.1': {
    author: 'Mads Marquart <mads@marquart.dk>',
    source: 'https://github.com/madsmtm/objc2/blob/master/Cargo.toml (workspace maintainer and author in parent objc2 Cargo.toml; no copyright notice in the published objc2-exception-helper package)',
  },
  'objc2-foundation@0.3.2': {
    author: 'Mads Marquart <mads@marquart.dk>',
    source: 'https://github.com/madsmtm/objc2/blob/master/Cargo.toml (workspace maintainer and author in parent objc2 Cargo.toml; no copyright notice in the published objc2-foundation package)',
  },
  'objc2-quartz-core@0.3.2': {
    author: 'Mads Marquart <mads@marquart.dk>',
    source: 'https://github.com/madsmtm/objc2/blob/master/Cargo.toml (workspace maintainer and author in parent objc2 Cargo.toml; no copyright notice in the published objc2-quartz-core package)',
  },
  'objc2-security@0.3.2': {
    author: 'Mads Marquart <mads@marquart.dk>',
    source: 'https://github.com/madsmtm/objc2/blob/master/Cargo.toml (workspace maintainer and author in parent objc2 Cargo.toml; no copyright notice in the published objc2-security package)',
  },
  'objc2-security-foundation@0.3.2': {
    author: 'Mads Marquart <mads@marquart.dk>',
    source: 'https://github.com/madsmtm/objc2/blob/master/Cargo.toml (workspace maintainer and author in parent objc2 Cargo.toml; no copyright notice in the published objc2-security-foundation package)',
  },
  'objc2-system-configuration@0.3.2': {
    author: 'Mads Marquart <mads@marquart.dk>',
    source: 'https://github.com/madsmtm/objc2/blob/master/Cargo.toml (workspace maintainer and author in parent objc2 Cargo.toml; no copyright notice in the published objc2-system-configuration package)',
  },
  'objc2-ui-kit@0.3.2': {
    author: 'Mads Marquart <mads@marquart.dk>',
    source: 'https://github.com/madsmtm/objc2/blob/master/Cargo.toml (workspace maintainer and author in parent objc2 Cargo.toml; no copyright notice in the published objc2-ui-kit package)',
  },
  'objc2-user-notifications@0.3.2': {
    author: 'Mads Marquart <mads@marquart.dk>',
    source: 'https://github.com/madsmtm/objc2/blob/master/Cargo.toml (workspace maintainer and author in parent objc2 Cargo.toml; no copyright notice in the published objc2-user-notifications package)',
  },
  'objc2-web-kit@0.3.2': {
    author: 'Mads Marquart <mads@marquart.dk>',
    source: 'https://github.com/madsmtm/objc2/blob/master/Cargo.toml (workspace maintainer and author in parent objc2 Cargo.toml; no copyright notice in the published objc2-web-kit package)',
  },
  'r-efi@5.3.0': {
    author: 'David Rheinsberg, Red Hat, Inc., Microsoft Corporation',
    copyrightHolder: 'Red Hat, Inc., Microsoft Corporation, David Rheinsberg',
    year: '2017-2023',
    source: 'https://github.com/r-efi/r-efi/blob/master/AUTHORS (AUTHORS file COPYRIGHT section: Copyright (C) 2017-2023 Red Hat, Inc., 2019-2023 Microsoft Corporation, 2022-2023 David Rheinsberg)',
  },
  'r-efi@6.0.0': {
    author: 'David Rheinsberg, Red Hat, Inc., Microsoft Corporation',
    copyrightHolder: 'Red Hat, Inc., Microsoft Corporation, David Rheinsberg',
    year: '2017-2023',
    source: 'https://github.com/r-efi/r-efi/blob/master/AUTHORS (AUTHORS file COPYRIGHT section: Copyright (C) 2017-2023 Red Hat, Inc., 2019-2023 Microsoft Corporation, 2022-2023 David Rheinsberg)',
  },
  'russh-util@0.52.0': {
    author: 'Pierre-Étienne Meunier <pe@pijul.org>',
    source: 'https://github.com/warp-tech/russh/blob/v0.52.0/russh/Cargo.toml (russh-util 0.52.0 has no authors field; the russh manifest on tag v0.52.0 lists this one author; no copyright notice in the published russh-util package)',
  },
  'ml-dsa@0.1.2': {
    author: 'RustCrypto Developers',
    source: 'https://github.com/RustCrypto/signatures/tree/master/ml-dsa (README titles the crate RustCrypto ML-DSA; the published manifest has no authors field and no copyright notice)',
  },
  'russh-util@0.66.0': {
    author: 'Pierre-Étienne Meunier <pe@pijul.org>',
    source: 'https://github.com/warp-tech/russh/blob/v0.66.1/russh/Cargo.toml (russh-util 0.66.0 has no authors field; the russh manifest on tag v0.66.1 lists this one author; no copyright notice in the published russh-util package)',
  },
  'rustls-platform-verifier-android@0.1.1': {
    author: 'The Rustls Project Developers',
    source: 'https://github.com/rustls/rustls-platform-verifier (parent repository README and rustls organization project contributors; no copyright notice in the published rustls-platform-verifier-android package)',
  },
  'rustls-platform-verifier-android@0.2.0': {
    author: 'The Rustls Project Developers',
    source: 'https://github.com/rustls/rustls-platform-verifier (parent repository README and rustls organization project contributors; no copyright notice in the published rustls-platform-verifier-android package)',
  },
  'webview2-com@0.38.2': {
    author: 'Peter Atashian, wravery contributors',
    source: 'https://github.com/wravery/webview2-rs (repository author Peter Atashian and project contributors; no copyright notice in the published webview2-com package)',
  },
  'webview2-com-macros@0.8.1': {
    author: 'Peter Atashian, wravery contributors',
    source: 'https://github.com/wravery/webview2-rs (repository author Peter Atashian and project contributors; no copyright notice in the published webview2-com-macros package)',
  },
  'webview2-com-sys@0.38.2': {
    author: 'Peter Atashian, wravery contributors',
    source: 'https://github.com/wravery/webview2-rs (repository author Peter Atashian and project contributors; no copyright notice in the published webview2-com-sys package)',
  },
};

/** The one-based location of the first drift, without reproducing either text. */
export function firstDifferingLine(expected: string, actual: string): number | null {
  const expLines = expected.split('\n');
  const actLines = actual.split('\n');
  for (let i = 0; i < Math.max(expLines.length, actLines.length); i++) {
    if (expLines[i] !== actLines[i]) return i + 1;
  }
  return null;
}

/**
 * Identifiers whose license document is the standard text of another one:
 * LGPL-2.1-only and LGPL-2.1-or-later grant the same document, the version
 * choice is the grant (SPDX: the deprecated LGPL-2.1 means LGPL-2.1-only,
 * LGPL-2.1+ means LGPL-2.1-or-later). The text is looked up through this
 * table and shared, the declared identifier is kept as the label.
 */
export const SHARED_STANDARD_TEXTS: Record<string, string> = {
  'LGPL-2.1': 'LGPL-2.1-or-later',
  'LGPL-2.1-only': 'LGPL-2.1-or-later',
  'LGPL-2.1+': 'LGPL-2.1-or-later',
};
/** The key of the standard text for an identifier. */
/**
 * Whether `table` has `key` as its own entry: a key read from a package
 * ("constructor", "toString") never finds what every object inherits.
 */
export function hasEntry(table: object, key: string): boolean {
  return Object.prototype.hasOwnProperty.call(table, key);
}
/**
 * The standard-text table read from `file`: an object whose every entry is a
 * text with words in it. An empty or non-text entry fails here, by name,
 * before any license resolves to it and renders an empty block.
 */
export function parseStandardLicenses(json: string, file: string): Record<string, string> {
  const table = JSON.parse(json) as unknown;
  if (typeof table !== 'object' || table === null || Array.isArray(table)) {
    throw new Error(`${file} must be an object of standard license texts`);
  }
  const bad = Object.entries(table).filter(([, text]) => typeof text !== 'string' || !/[A-Za-z]/.test(text)).map(([id]) => id);
  if (bad.length > 0) throw new Error(`${file} has an empty or invalid standard text for ${bad.join(', ')}`);
  return table as Record<string, string>;
}

/** The entry of `table` at `key`, own entries only (hasEntry). */
export function entryOf<T>(table: Record<string, T>, key: string): T | undefined {
  return hasEntry(table, key) ? table[key] : undefined;
}

export const standardTextId = (id: string): string => entryOf(SHARED_STANDARD_TEXTS, id) ?? id;
/** The standard-text key of a term, its exception kept (`X WITH Y`). */
const standardTextKey = (term: string): string => term.split(' WITH ').map(standardTextId).join(' WITH ');

// Known individual licenses compatible with GPL-3.0-or-later distribution
export const COMPATIBLE_SPDX_ATOMS = new Set([
  'MIT',
  'MIT-0',
  '0BSD',
  'ISC',
  'BSL-1.0',
  'CC0-1.0',
  'Unlicense',
  'Zlib',
  'Unicode-3.0',
  'Unicode-DFS-2016',
  'CDLA-Permissive-2.0',
  'bzip2-1.0.6',
  'bzip2-1.0.5',
  'WTFPL',
  'MPL-2.0',
  'Apache-2.0',
  'BSD-1-Clause',
  'BSD-2-Clause',
  'BSD-3-Clause',
  'BSD-3-Clause-Clear',
  // Permissive texts met in bundled source headers (libssh2): the FSF
  // Unlimited License, the curl license (an MIT/X variant) and the SAX
  // public domain dedication.
  'FSFULLR',
  'curl',
  'SAX-PD-2.0',
  'LGPL-2.1',
  'LGPL-2.1-only',
  'LGPL-2.1-or-later',
  'LGPL-2.1+',
  'LGPL-3.0',
  'LGPL-3.0-only',
  'LGPL-3.0-or-later',
  'LGPL-3.0+',
  'GPL-2.0-or-later',
  'GPL-2.0+',
  'GPL-3.0',
  'GPL-3.0-only',
  'GPL-3.0-or-later',
  'GPL-3.0+',
  'AGPL-3.0',
  'AGPL-3.0-only',
  'AGPL-3.0-or-later',
  'AGPL-3.0+',
]);

export const ALLOWED_EXCEPTIONS = new Set([
  'LLVM-exception',
  'GCC-exception-3.1',
  'Classpath-exception-2.0',
]);

const OPERATOR_TOKENS = new Set(['(', ')', 'AND', 'OR', 'WITH']);

export function isAtomGplCompatible(id: string, exception?: string): boolean {
  if (exception && !ALLOWED_EXCEPTIONS.has(exception)) return false;
  // GPL-2.0-only is strictly incompatible with GPL-3.0
  if (id === 'GPL-2.0' || id === 'GPL-2.0-only') return false;
  return COMPATIBLE_SPDX_ATOMS.has(id);
}

export function tokenizeSpdx(input: string): string[] {
  const normalized = input.replace(/\//g, ' OR ');
  const regex = /\(|\)|[a-zA-Z0-9_\-\.\+]+/g;
  const tokens: string[] = [];
  let lastIndex = 0;
  let m: RegExpExecArray | null;
  while ((m = regex.exec(normalized)) !== null) {
    const gap = normalized.slice(lastIndex, m.index);
    if (!/^\s*$/.test(gap)) {
      // Unrecognized characters found in expression
      return [];
    }
    tokens.push(m[0]);
    lastIndex = regex.lastIndex;
  }
  const trailing = normalized.slice(lastIndex);
  if (!/^\s*$/.test(trailing)) {
    return [];
  }
  return tokens;
}

/**
 * Extracts exact individual SPDX license identifiers from an expression,
 * filtering out operators and exception names.
 */
export function extractSpdxLicenseIds(expr: string): string[] {
  const tokens = tokenizeSpdx(expr);
  const ids: string[] = [];
  for (let i = 0; i < tokens.length; i++) {
    const t = tokens[i];
    if (OPERATOR_TOKENS.has(t.toUpperCase())) continue;
    if (i > 0 && tokens[i - 1].toUpperCase() === 'WITH') continue;
    if (ALLOWED_EXCEPTIONS.has(t)) continue;
    ids.push(t);
  }
  return ids;
}

/**
 * Parses and evaluates an SPDX license expression for GPL-3.0-or-later compatibility.
 *   - 'OR': satisfied if any branch is compatible (dual-licensing).
 *   - 'AND': satisfied only if all conjuncts are compatible.
 *   - 'WITH': allowed only with recognized GPL-compatible exception clauses.
 *   - Parentheses: evaluated with standard operator precedence.
 * Requires complete token consumption, well-formed operands, and balanced parentheses.
 */
export function isGplCompatible(expr: string): boolean {
  if (!expr || expr === 'NO_LICENSE' || expr === 'Unknown') return false;
  const tokens = tokenizeSpdx(expr);
  if (tokens.length === 0) return false;

  let pos = 0;
  let hasError = false;

  function peek(): string | undefined {
    return tokens[pos];
  }
  function consume(): string | undefined {
    return tokens[pos++];
  }

  function parseOr(): boolean {
    let res = parseAnd();
    while (peek() && peek()!.toUpperCase() === 'OR') {
      consume();
      if (!peek() || peek() === ')') {
        hasError = true;
        return false;
      }
      const rhs = parseAnd();
      res = res || rhs;
    }
    return res;
  }

  function parseAnd(): boolean {
    let res = parseFactor();
    while (peek() && peek()!.toUpperCase() === 'AND') {
      consume();
      if (!peek() || peek() === ')') {
        hasError = true;
        return false;
      }
      const rhs = parseFactor();
      res = res && rhs;
    }
    return res;
  }

  function parseFactor(): boolean {
    const t = peek();
    if (!t) {
      hasError = true;
      return false;
    }
    if (t === '(') {
      consume();
      const val = parseOr();
      if (peek() !== ')') {
        hasError = true;
        return false;
      }
      consume(); // consume ')'
      return val;
    }
    if (t === ')' || OPERATOR_TOKENS.has(t.toUpperCase())) {
      hasError = true;
      return false;
    }
    const id = consume()!;
    let ex: string | undefined;
    if (peek() && peek()!.toUpperCase() === 'WITH') {
      consume();
      const next = peek();
      if (!next || next === '(' || next === ')' || OPERATOR_TOKENS.has(next.toUpperCase())) {
        hasError = true;
        return false;
      }
      ex = consume();
    }
    return isAtomGplCompatible(id, ex);
  }

  const result = parseOr();
  if (hasError || pos !== tokens.length) {
    return false;
  }
  return result;
}

/**
 * The choices an SPDX expression offers, each the terms it requires together:
 * "MIT OR (Apache-2.0 AND BSD-3-Clause)" gives [["MIT"], ["Apache-2.0",
 * "BSD-3-Clause"]], and a conjunct binds every choice, whatever whitespace
 * separates it ("(MIT OR Apache-2.0)<tab>AND<tab>BSD-3-Clause-Clear" gives two
 * choices, both with BSD-3-Clause-Clear). A term keeps its exception
 * ("Apache-2.0 WITH LLVM-exception"). Null when the expression does not parse.
 */
export const MAX_SPDX_ALTERNATIVES = 1024;

export function spdxAlternatives(expr: string): string[][] | null {
  const tokens = tokenizeSpdx(expr);
  if (tokens.length === 0) return null;
  let pos = 0;
  const isOp = (t: string | undefined, op: string) => t !== undefined && t.toUpperCase() === op;
  const dedup = (lists: string[][]): string[][] => {
    const seen = new Set<string>();
    const out: string[][] = [];
    for (const terms of lists) {
      const unique = [...new Set(terms)];
      const key = [...unique].sort().join('\u0000');
      if (seen.has(key)) continue;
      seen.add(key);
      if (seen.size > MAX_SPDX_ALTERNATIVES) {
        throw new Error(
          `SPDX license expression exceeds ${MAX_SPDX_ALTERNATIVES} distinct alternatives: '${expr}'`
        );
      }
      out.push(unique);
    }
    return out;
  };
  const and = (a: string[][], b: string[][]): string[][] => {
    const seen = new Set<string>();
    const out: string[][] = [];
    for (const x of a) {
      for (const y of b) {
        const merged = [...new Set([...x, ...y])];
        const key = [...merged].sort().join('\u0000');
        if (seen.has(key)) continue;
        seen.add(key);
        if (seen.size > MAX_SPDX_ALTERNATIVES) {
          throw new Error(
            `SPDX license expression exceeds ${MAX_SPDX_ALTERNATIVES} distinct alternatives: '${expr}'`
          );
        }
        out.push(merged);
      }
    }
    return out;
  };
  function parseOr(): string[][] | null {
    let res = parseAnd();
    while (res && isOp(tokens[pos], 'OR')) {
      pos++;
      const rhs = parseAnd();
      res = rhs && dedup([...res, ...rhs]);
    }
    return res;
  }
  function parseAnd(): string[][] | null {
    let res = parseFactor();
    while (res && isOp(tokens[pos], 'AND')) {
      pos++;
      const rhs = parseFactor();
      res = rhs && and(res, rhs);
    }
    return res;
  }
  function parseFactor(): string[][] | null {
    const t = tokens[pos];
    if (t === undefined || t === ')') return null;
    if (t === '(') {
      pos++;
      const inner = parseOr();
      if (!inner || tokens[pos] !== ')') return null;
      pos++;
      return inner;
    }
    if (OPERATOR_TOKENS.has(t.toUpperCase())) return null;
    pos++;
    if (isOp(tokens[pos], 'WITH')) {
      const ex = tokens[pos + 1];
      if (ex === undefined || OPERATOR_TOKENS.has(ex.toUpperCase())) return null;
      pos += 2;
      return [[`${t} WITH ${ex}`]];
    }
    return [[t]];
  }
  const result = parseOr();
  return result && pos === tokens.length ? result : null;
}

// Folders whose license files describe no code that ships: tests, fixtures,
// examples, CI, and node_modules (its packages are components of their own).
const VENDORED_SKIP_DIR = /^(?:\.git|\.github|node_modules|tests?|testdata|fixtures?|examples?|benches)$/i;
// A license or notice file by name, not a source file named after one
// (copying.rs, copyright.mjs, copyright.pm, license.yml, dompurify's
// src/license_header, a lowercase name after the separator).
const VENDORED_LICENSE_FILE =
  /^(?:licen[sc]e|copying|unlicense|notice|copyright|(?:third|3rd)[-_]?party(?:[-_]?(?:notices?(?:[-_]?text)?|licen[sc]es?))?)(?:[-_][^.]*)?(?:\.(?:txt|md|markdown|rst|info-zip|apache|mit|bsd|gplv[23]|lgplv2\.1|unicode|spdx))?$/i;
// A notice by name: NOTICE, COPYRIGHT, and the third-party notices a package
// collects for the code it bundles (monaco-editor's ThirdPartyNotices.txt,
// uds_windows' THIRDPARTYNOTICES, security-framework's THIRD_PARTY). Each is
// reproduced whole: its terms are those of the code it names.
const NOTICE_FILE = /^(?:notice|copyright|(?:third|3rd)[-_]?party)/i;
// The files that can cover a package's own license: its license files,
// with the license_file it declares (whatever its name), never a vendored
// one. A third-party notices file (THIRD_PARTY_LICENSE.txt) is reproduced as
// a notice but covers nothing by its name: it describes the code the package
// bundles, and only the package's declaration says it is the package's own.
export const ownLicenseFiles = (comp: Pick<ComponentInfo, 'licenseFiles'>) =>
  comp.licenseFiles.filter((f) => !f.vendored && f.content.trim().length > 0);
export const ownLicenseTexts = (comp: Pick<ComponentInfo, 'licenseFiles'>): string[] =>
  ownLicenseFiles(comp).map((f) => f.content.replace(/\r\n/g, '\n'));
// A source or data file by its extension: never a license or notice text.
const SOURCE_FILE = /\.(?:[cm]?[jt]sx?|rs|c|h|cc|cpp|hpp|py|rb|go|java|kt|swift|sh|pl|pm|php|json|ya?ml|toml|lock|css|map)$/i;
// Permission text in a source header (see findBundledCodeUnderOtherLicenses).
const PERMISSION_TEXT =
  /permission to use|permission (?:is|are) (?:hereby )?granted|redistribution and use|\byou may (?:freely )?(?:use|copy|modify|distribute|redistribute)\b|\bmay be (?:freely )?(?:used|copied|modified|distributed|redistributed)\b/i;
// A REUSE license folder (LICENSES/MIT.txt, LICENSES/BSD-3-Clause.txt) names
// its files after the license, not with a license word.
const LICENSE_DIR = /^licen[sc]es?$/i;
// Inside such a folder a file is license text when it is a text document;
// a source folder named license/ (src/license/mod.rs) holds code, and a
// README there describes the folder.
const LICENSE_DIR_TEXT_FILE = /^(?!(?:readme|changelog|index|makefile)(?:\.|$))(?:[^.]+(?:\.[^.]+)*\.(?:txt|md|markdown|rst)|[^.]+)$/i;
// One rule for a license folder at the root and inside vendored code:
// LICENSES/MIT.txt is a text, LICENSES/README.md and LICENSES/build.rs are not.
const isLicenseDirText = (name: string) => LICENSE_DIR_TEXT_FILE.test(name) && !SOURCE_FILE.test(name);

// Directory entries in one order on every platform: Windows returns them in
// the order the file system keeps, so a walk that lists files or holders in
// enumeration order would generate different notices from the same contents.
const readDirSorted = (dir: string): fs.Dirent[] =>
  fs.readdirSync(dir, { withFileTypes: true }).sort((a, b) => compareStrings(a.name, b.name));

export function readPackageFiles(
  dir: string,
  componentId: string,
  declaredLicenseFile?: string
): {
  licenseFiles: { filename: string; content: string; vendored?: boolean }[];
  noticeFiles: { filename: string; content: string; vendored?: boolean }[];
} {
  const licenseFiles: { filename: string; content: string; vendored?: boolean }[] = [];
  const noticeFiles: { filename: string; content: string; vendored?: boolean }[] = [];

  if (!fs.existsSync(dir)) {
    throw new Error(`Package directory for ${componentId} does not exist at ${dir}`);
  }

  // 1. If crate declared an explicit license_file, read and include it
  if (declaredLicenseFile) {
    const declaredPath = path.resolve(dir, declaredLicenseFile);
    if (!fs.existsSync(declaredPath)) {
      throw new Error(
        `Crate ${componentId} declared license_file "${declaredLicenseFile}" but the file does not exist at ${declaredPath}`
      );
    }
    // The declared file is the crate's own text, so it must be inside the
    // crate: `cargo package` copies a license-file from outside the package
    // into its root, so a registry crate always has it there. A path that
    // leaves the crate (`../LICENSE`, an absolute path, a symlink to
    // elsewhere) would read a text the crate does not ship; it fails, and a
    // license shared by a workspace is copied into the crate as cargo does.
    const inside = path.relative(fs.realpathSync(dir), fs.realpathSync(declaredPath));
    if (inside === '..' || inside.startsWith(`..${path.sep}`) || path.isAbsolute(inside)) {
      throw new Error(
        `Crate ${componentId} declared license_file "${declaredLicenseFile}", which is outside the crate directory ${dir}: copy the license into the crate, as cargo package does, instead of reading it from elsewhere`
      );
    }
    if (!fs.statSync(declaredPath).isFile()) {
      throw new Error(`Crate ${componentId} declared license_file "${declaredLicenseFile}", which is not a file at ${declaredPath}`);
    }
    const filename = inside.split(path.sep).join('/');
    const content = fs.readFileSync(declaredPath, 'utf8').replace(/\r\n/g, '\n').trim();
    licenseFiles.push({ filename, content });
  }

  // 2. Scan direct entries in package directory
  const entries = readDirSorted(dir);
  for (const entry of entries) {
    if (entry.isFile()) {
      const f = entry.name;
      const fullPath = path.join(dir, f);
      if (declaredLicenseFile && path.resolve(fullPath) === path.resolve(dir, declaredLicenseFile)) {
        continue;
      }
      // A source file named after a license word (license.js, copyright.rs)
      // is code; LICENSE.Apache_2.0, LICENSE-MIT and NOTICES.md stay texts.
      if (SOURCE_FILE.test(f)) continue;
      if (NOTICE_FILE.test(f)) {
        noticeFiles.push({ filename: f, content: fs.readFileSync(fullPath, 'utf8').replace(/\r\n/g, '\n').trim() });
      } else if (/^(licen[sc]e|copying|unlicense)/i.test(f)) {
        licenseFiles.push({ filename: f, content: fs.readFileSync(fullPath, 'utf8').replace(/\r\n/g, '\n').trim() });
      }
    } else if (entry.isDirectory() && LICENSE_DIR.test(entry.name)) {
      // 3. Scan REUSE / standard license subdirectories (LICENSES/, licenses/,
      // license/, licence/) with the rule of a nested one (isLicenseDirText).
      const subDir = path.join(dir, entry.name);
      try {
        const subEntries = readDirSorted(subDir);
        for (const sub of subEntries) {
          if (
            sub.isFile() &&
            isLicenseDirText(sub.name) &&
            !(declaredLicenseFile && path.resolve(subDir, sub.name) === path.resolve(dir, declaredLicenseFile))
          ) {
            const fullPath = path.join(subDir, sub.name);
            const filename = `${entry.name}/${sub.name}`;
            const content = fs.readFileSync(fullPath, 'utf8').replace(/\r\n/g, '\n').trim();
            if (content.length > 0) {
              if (NOTICE_FILE.test(sub.name)) {
                noticeFiles.push({ filename, content });
              } else {
                licenseFiles.push({ filename, content });
              }
            }
          }
        }
      } catch (err: any) {
        throw new Error(`Failed to read licenses directory in ${componentId} at ${subDir}: ${err.message}`);
      }
    } else if (entry.isDirectory() && !VENDORED_SKIP_DIR.test(entry.name)) {
      // 4. Code a package vendors (a C library, Go modules, a polyfill) keeps
      // its license file in its own folder, at any depth: libssh2/COPYING,
      // go/vendor/golang.org/x/crypto/LICENSE, src/unicode_tables/LICENSE-UNICODE.
      const subDir = path.join(dir, entry.name);
      try {
        const walkVendored = (d: string, rel: string) => {
          for (const sub of readDirSorted(d)) {
            const filename = `${rel}/${sub.name}`;
            if (sub.isDirectory()) {
              if (!VENDORED_SKIP_DIR.test(sub.name)) walkVendored(path.join(d, sub.name), filename);
            } else if (
              sub.isFile() &&
              ((VENDORED_LICENSE_FILE.test(sub.name) && !/^(?:licen[sc]e|copying)[-_][a-z]+$/.test(sub.name)) ||
                (LICENSE_DIR.test(path.basename(d)) && isLicenseDirText(sub.name))) &&
              // The declared license_file is the package's own, read by step 1.
              !(declaredLicenseFile && path.resolve(d, sub.name) === path.resolve(dir, declaredLicenseFile))
            ) {
              const content = fs.readFileSync(path.join(d, sub.name), 'utf8').replace(/\r\n/g, '\n').trim();
              if (content.length === 0) continue;
              // A vendored file describes the vendored code, not the package.
              if (NOTICE_FILE.test(sub.name)) {
                noticeFiles.push({ filename, content, vendored: true });
              } else {
                licenseFiles.push({ filename, content, vendored: true });
              }
            }
          }
        };
        walkVendored(subDir, entry.name);
      } catch (err: any) {
        throw new Error(`Failed to read vendored files in ${componentId} at ${subDir}: ${err.message}`);
      }
    }
  }

  // An SPDX document (LICENSE.spdx) declares license identifiers and a
  // copyright line but carries no license text: it is a notice, and a package
  // that ships nothing else gets the standard texts of its license.
  const spdxDocuments = licenseFiles.filter((f) => /^SPDXVersion:/.test(f.content));
  for (const f of spdxDocuments) {
    licenseFiles.splice(licenseFiles.indexOf(f), 1);
    noticeFiles.push(f);
  }

  licenseFiles.sort((a, b) => compareStrings(a.filename, b.filename));
  noticeFiles.sort((a, b) => compareStrings(a.filename, b.filename));
  return { licenseFiles, noticeFiles };
}

// A copyright line with a template slot is a template, not a notice: a
// generator script's "Copyright 1995-$YEAR The OpenSSL Project Authors", a
// format string's "Copyright (c) 1993-%d Alexander Roshal", a license
// template's "Copyright (c) <year> <owner>". Only attribution lists drop it;
// a license text is reproduced as shipped, placeholders included.
const TEMPLATE_NOTICE =
  /\$\{?[A-Za-z_]+\}?|%[0-9]*[dsu]\b|<(?:year|yyyy|owner|authors?|copyright holders?)>|\[(?:year|yyyy|fullname|owner|name of copyright owner)\]|\{(?:year|yyyy|owner|authors?)\}/i;

/**
 * Scans locked package sources (header comments of source files, README, and AUTHORS/COPYRIGHT/NOTICE files)
 * for copyright notices. Deduplicates notices and returns them sorted deterministically.
 * Excludes files already collected by readPackageFiles.
 */
// A notice made only of its marker and years, with no holder.
const HOLDERLESS_NOTICE = /^(?:copyright\s*)?(?:(?:\([cC]\)|©)\s*)?[0-9][0-9,\-\s]*$/i;
// A notice that may go on with its next line: no holder after its years
// ("Copyright (C) 1987,88,...,2006" over "Free Software Foundation, Inc."),
// an open parenthesis, or a trailing comma, `&`, and, of, by.
const mayContinue = (notice: string) =>
  HOLDERLESS_NOTICE.test(notice) ||
  (notice.match(/\(/g) ?? []).length > (notice.match(/\)/g) ?? []).length ||
  /(?:[,&]|\b(?:and|of|by))$/i.test(notice);

// The notice a line gives, with the lines after it when it may continue:
// never a guess. The notice and every line it takes from after it must be
// reviewed (the `notices` of reviewed-license-terms.json, read at the
// source, each with the lines it continues on as `following`); an unreviewed
// one, or one whose following lines changed upstream, fails the generation
// and names the file. `lineAfter(k)` is the comment text of the k-th line
// after the notice (0 is the next line), undefined past the comment.
// Whether `where` ("<package dir>/<file>:<line>" or "<name>@<version>
// <file>:<line>") is the file a citation was reviewed in. The same lines in
// another package or file may credit code taken from the work cited, so
// they are read as a notice there.
/**
 * A dependency's repository or homepage as the notices may publish it: a
 * manifest URL can carry userinfo credentials in its authority or a token in
 * its query, and the notices ship with the app. Credentials, the query and the
 * fragment are dropped; a non-http(s) or unparseable value is not linked.
 */
export function publicLink(url: string | undefined): string | undefined {
  if (!url) return undefined;
  let parsed: URL;
  try {
    parsed = new URL(url);
  } catch {
    return undefined;
  }
  if (parsed.protocol !== 'https:' && parsed.protocol !== 'http:') return undefined;
  const authority = url.slice(url.indexOf('://') + 3).split(/[/?#]/)[0];
  if (!parsed.username && !parsed.password && !authority.includes('@') && !parsed.search && !parsed.hash) return url;
  return `${parsed.protocol}//${parsed.host}${parsed.pathname}`;
}

// A URL in text: a scheme, `://` and what follows up to a space or a
// character that is never part of a URL and that prose puts around one
// (`<`, `>`, `"`, a backtick). Parentheses, brackets and apostrophes are URL
// characters (`https://example.com/a(b)?token=`, an IPv6 host `http://[::1]/`)
// and are kept; urlsInText then drops the closing ones the URL does not open,
// and trailing punctuation, which belong to the prose around it.
const URL_IN_TEXT = /\b[A-Za-z][A-Za-z0-9+.-]*:\/\/[^\s<>"`]+/g;
const URL_SCHEME = /\b[A-Za-z][A-Za-z0-9+.-]*:\/\//g;
const TRAILING_PROSE = /[.,;:!?']$/;

/**
 * The URLs a text carries, each without the prose punctuation that follows
 * it: `(see https://example.com/a)` gives `https://example.com/a`, while
 * `https://example.com/a(b)?x=1` is kept whole. Trimming only ever removes
 * characters after the last one the URL needs, so it never hides a query.
 */
export function urlsInText(text: string): string[] {
  const urls: string[] = [];
  for (const m of text.matchAll(URL_IN_TEXT)) {
    let url = m[0];
    for (;;) {
      const last = url[url.length - 1];
      const count = (c: string) => url.split(c).length - 1;
      if (TRAILING_PROSE.test(url)) url = url.slice(0, -1);
      else if (last === ')' && count(')') > count('(')) url = url.slice(0, -1);
      else if (last === ']' && count(']') > count('[')) url = url.slice(0, -1);
      else break;
    }
    urls.push(url);
  }
  return urls;
}

// The query parameter names that carry a secret: a token, a key, a password,
// a signature (a presigned URL), a session, an Authorization value passed as
// a parameter (`?authorization=Bearer%20...`, `?jwt=`, an OAuth client
// `assertion`), with or without a prefix (`X-Amz-Signature`).
const CREDENTIAL_QUERY_PARAM_NAME =
  /^(?:[a-z0-9_.-]*[_.-])?(?:access[_-]?token|auth[_-]?token|refresh[_-]?token|id[_-]?token|private[_-]?token|token|api[_-]?key|apikey|key|secret|client[_-]?secret|password|passwd|pwd|pass|auth|sig|signature|credential|security[_-]?token|session|sas|authorization|bearer|jwt|passphrase|assertion)$/i;

// A query parameter name as a server reads it: `+` is a space and a
// percent-encoded byte is the byte (`%74oken` is `token`). A malformed
// sequence (`%zz`, a lone `%`) stays as written, and every well-formed
// one is still decoded, so a broken escape elsewhere in the name cannot
// hide the name the server would read.
function decodedQueryName(name: string): string {
  return name.replace(/\+/g, ' ').replace(/%([0-9A-Fa-f]{2})/g, (_, hex: string) => String.fromCharCode(parseInt(hex, 16)));
}

/**
 * Whether text carries a URL that may hold a credential: userinfo in its
 * authority (`https://user:pass@host`, `https://token@host`), or a query
 * or fragment parameter that carries a secret (`?access_token=`,
 * `&X-Amz-Signature=`, `#access_token=`), its name read decoded
 * (`?%74oken=`). The tables publish a link through publicLink, which drops
 * those parts; an attribution line or a text
 * reproduced as shipped cannot be altered, so a match stops the generation
 * instead.
 */
export function carriesCredentialUrl(text: string): boolean {
  for (const url of urlsInText(text)) {
    // Adjacent Markdown links make one match
    // (`[a](https://example.com/a)[b](https://user@example.com/b)`): the
    // authority of every URL that starts inside it is read, its own first.
    for (const scheme of url.matchAll(URL_SCHEME)) {
      if (url.slice(scheme.index + scheme[0].length).split(/[/?#]/)[0].includes('@')) return true;
    }
    // The fragment is read like the query: an OAuth redirect carries its
    // token there (`#access_token=`), and an anchor (`#top`) has no `=`.
    const paramsStart = url.search(/[?#]/);
    if (paramsStart === -1) continue;
    const params = url.slice(paramsStart + 1).split(/[?&;#]/);
    for (const param of params) {
      if (!param.includes('=')) continue;
      if (CREDENTIAL_QUERY_PARAM_NAME.test(decodedQueryName(param.slice(0, param.indexOf('='))))) return true;
    }
  }
  return false;
}

// Where each attribution line with a credential-bearing URL was read ("<package
// dir>/<file>:<line>" or "<name>@<version> <file>:<line>"), so the check of the
// rendered notices names the source of a line it stops on, never the line.
const credentialNoticeSources = new Map<string, string>();
const recordCredentialNotice = (notice: string, where: string) => {
  if (carriesCredentialUrl(notice) && !credentialNoticeSources.has(notice)) credentialNoticeSources.set(notice, where);
};

/**
 * Fails when a rendered document carries a URL that may hold a credential
 * (carriesCredentialUrl): the notices ship with the app. The error names the
 * document and line, the component listed above it and, for an attribution
 * line, the package file and line it was read from; never the text.
 *
 * The component is one of `components` (the `name@version` of the rendered
 * components, from their metadata), read from the last component bullet the
 * generator wrote above the line: a bullet at the start of a line outside a
 * fenced block. A text reproduced as shipped sits in a fenced block it cannot
 * close (makeCodeBlock fences it with more backticks than it holds), so a
 * bullet inside it is never read, and an identity not in `components` is never
 * printed: the diagnostic carries no text of the notices.
 */
export function assertNoCredentialUrls(documentName: string, content: string, components: Iterable<string> = []): void {
  const known = new Set(components);
  const lines = content.split('\n');
  let fence: string | undefined;
  let component: string | undefined;
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    if (fence === undefined) {
      const opening = line.match(/^(`{3,})/)?.[1];
      if (opening) fence = opening;
      else {
        const id = line.match(/^- `([^`\s]+@[^`\s]+)`/)?.[1];
        if (id !== undefined && known.has(id)) component = id;
      }
    } else if (line === fence) {
      fence = undefined;
    }
    if (!carriesCredentialUrl(line)) continue;
    const source = [...credentialNoticeSources].find(([notice]) => line.includes(notice))?.[1];
    throw new Error(
      `${documentName} line ${i + 1}${component ? ` (under ${component})` : ''} would publish a URL that carries credentials (userinfo, or a secret in its query)${source ? `, from the attribution line at ${source}` : ''}. The notices reproduce that text verbatim and cannot drop the credential: inspect the source locally and review the dependency before shipping it. The line is not printed.`
    );
  }
}

export function citationApplies(c: { package: string; version: string; file: string }, where: string): boolean {
  // The package folder is a native path: on Windows its separators are
  // backslashes, while the file inside it is always written with slashes.
  where = where.replace(/\\/g, '/');
  const at = where.lastIndexOf(`${c.file}:`);
  if (at <= 0) return false;
  const before = where.slice(0, at);
  return before.endsWith(`/${c.package}-${c.version}/`) || before === `${c.package}@${c.version} `;
}

function noticeWithNextLine(notice: string, lineAfter: (k: number) => string | undefined, where: string): string {
  const next = (lineAfter(0) ?? '').trim();
  if (!next || !mayContinue(notice)) return notice;
  const reviewed = reviewedNotices().find(
    (r) =>
      r.line === notice &&
      r.following.length > 0 &&
      r.following.every((f, k) => (lineAfter(k) ?? '').trim() === f) &&
      (!r.citation || citationApplies(r.citation, where)) &&
      (!r.example || citationApplies(r.example, where))
  );
  if (reviewed) return reviewed.example || reviewed.citation ? '' : reviewed.notice;
  throw new Error(
    `The copyright notice in ${where} may continue on its next line, and the generation does not guess: inspect the continuation lines locally at the source and add {"line": "<notice line>", "following": ["<continuation line>"], "notice": "<the whole notice>", "source": "<package, file and lines>"} to the notices of scripts/reviewed-license-terms.json`
  );
}

export function findPackageCopyrightNotices(
  packageDir?: string,
  excludedFiles: string[] = [],
  excludedDirs: string[] = []
): { notice: string; file: string }[] {
  if (!packageDir || !fs.existsSync(packageDir)) return [];
  const files: { full: string; rel: string }[] = [];

  // Every file the package ships, at any depth, as the property test in
  // test-third-party-notices.mjs greps it; nested node_modules are other
  // components and are scanned as themselves.
  function walk(currentDir: string, relBase: string) {
    if (!fs.existsSync(currentDir)) return;
    const entries = readDirSorted(currentDir);
    for (const e of entries) {
      const rel = relBase ? `${relBase}/${e.name}` : e.name;
      const full = path.join(currentDir, e.name);
      if (e.isFile()) {
        if (excludedFiles && excludedFiles.includes(rel)) {
          continue;
        }
        files.push({ full, rel });
      } else if (e.isDirectory() && e.name !== 'node_modules' && e.name !== '.git' && !excludedDirs.includes(rel)) {
        walk(full, rel);
      }
    }
  }

  walk(packageDir, '');
  files.sort((a, b) => compareStrings(a.rel, b.rel));

  const notices: { notice: string; file: string }[] = [];
  const seenNotice = new Set<string>();

  for (const f of files) {
    let buf: Buffer;
    try {
      buf = fs.readFileSync(f.full);
    } catch (err: any) {
      throw new Error(`Failed to read package file at ${f.full}: ${err.message}`);
    }
    // Binary files (a NUL byte near the start, as grep -I decides) hold no notice.
    if (buf.subarray(0, 8000).includes(0)) continue;
    const text = buf.toString('utf8');
    const lines = text.split(/\r?\n/);
    const inside = commentStateOf(f.rel, text, lines);

    // In a machine-readable copyright file (REUSE .reuse/dep5, debian/copyright)
    // a `Copyright:` field names holders on its line and on the indented lines
    // that continue it.
    const isCopyrightFormat = /(?:^|\/)(?:\.reuse\/dep5|debian\/copyright)$/.test(f.rel);
    let inCopyrightField = false;
    for (let li = 0; li < lines.length; li++) {
      const rawLine = lines[li];
      const field = isCopyrightFormat ? rawLine.match(/^Copyright:\s*(.*)$/i) : null;
      const continued: string | null = inCopyrightField && /^\s+\S/.test(rawLine) ? rawLine.trim() : null;
      inCopyrightField = field !== null || continued !== null;
      const fieldValue = field ? field[1].trim() : continued;
      if (fieldValue) {
        const notice = /^(?:copyright\b|\(c\)|©)/i.test(fieldValue) ? fieldValue : `Copyright ${fieldValue}`;
        if (/[A-Za-z0-9]/.test(fieldValue) && !TEMPLATE_NOTICE.test(notice) && !seenNotice.has(notice)) {
          seenNotice.add(notice);
          recordCredentialNotice(notice, `${packageDir}/${f.rel}:${li + 1}`);
          notices.push({ notice, file: f.rel });
        }
        continue;
      }
      const closer = inside[li] ?? null;
      const closes = stripsCloser(rawLine, closer !== null);
      const line = commentText(rawLine, closer).trim();
      if (!line) continue;

      if (/the above copyright notice/i.test(line)) continue;
      if (/authors or copyright holders/i.test(line)) continue;
      if (/see the copyright file/i.test(line)) continue;
      if (/retains? all copyright/i.test(line)) continue;
      if (/subject to the following conditions/i.test(line)) continue;
      if (/copyright (?:notice|license|holders?|owner)/i.test(line)) continue;

      // A notice at the start of the line, or a dated one inside it
      // ("/*! regenerator-runtime -- Copyright (c) 2014-present, Facebook").
      const match =
        line.match(/^SPDX-FileCopyrightText:\s*\S.*/) ??
        line.match(/^(?:©\s+\S.*|\([cC]\)\s+[0-9]{4}|[Cc]opyright\s+(?:\([cC]\)|©|[0-9]{4}|by\s+[A-Z]|[A-Z])).*/) ??
        line.match(/(?:copyright\s*(?:\([cC]\)|©)\s*[0-9]{4}|copyright\s+[0-9]{4}|\([cC]\)\s*[0-9]{4}|©\s*[0-9]{4})\s*\S.*/i);
      if (match) {
        // A notice inside a minified line ends where its comment does.
        let cleaned = (closes ? match[0].replace(fromCloser(closer), '') : match[0]).replace(/(?:\\n)?"[);,\s]*$/, '').trim();
        // A notice inside a string literal or a source map ends at its first
        // escaped line break; one in a README or a man page is read as text:
        // a Markdown link keeps its words, a `<br>` and entities go, and roff
        // escapes (`2011\-2014`, `\.`) are the characters they stand for.
        cleaned = cleaned
          .replace(/\\[rn].*$/, '')
          .replace(/\[([^\]]+)\]\([^)\s]+\)/g, '$1')
          .replace(/<\/?(?:br|b|i|em|strong|p|span|sub|sup)\b[^<>@]*>/gi, '')
          .replace(/&lt;/g, '<')
          .replace(/&gt;/g, '>')
          .replace(/&amp;/g, '&')
          .replace(/\\([-.\\])/g, '$1')
          .trim();
        cleaned = cleaned.replace(/\s*\([A-Za-z0-9\.\s\-]+ [Ll]icense\)\.?$/, '');
        cleaned = cleaned.replace(/\s+See the\b.*/i, '');
        cleaned = cleaned.trim();
        cleaned = noticeWithNextLine(
          cleaned,
          (k) => (lines[li + 1 + k] === undefined ? undefined : commentText(lines[li + 1 + k], inside[li + 1 + k] ?? null)),
          `${packageDir}/${f.rel}:${li + 1}`
        );
        if (cleaned.length > 0 && !TEMPLATE_NOTICE.test(cleaned) && !seenNotice.has(cleaned)) {
          seenNotice.add(cleaned);
          recordCredentialNotice(cleaned, `${packageDir}/${f.rel}:${li + 1}`);
          notices.push({ notice: cleaned, file: f.rel });
        }
      }
    }
  }

  notices.sort((a, b) => compareStrings(a.notice, b.notice) || compareStrings(a.file, b.file));
  return notices;
}

/** Whether `where`, the source cargo tree prints after a package (none for crates.io), names the metadata package `pkg`. */
function treeSourceIs(pkg: { source?: string | null; manifest_path: string }, where: string | undefined): boolean {
  const src = pkg.source;
  if (src == null) return where === path.dirname(pkg.manifest_path);
  if (/^(?:registry|sparse)\+https:\/\/(?:github\.com\/rust-lang\/crates\.io-index|index\.crates\.io\/)$/.test(src)) return where === undefined;
  if (src.startsWith('git+') && where !== undefined) {
    const [url, sha = ''] = src.slice(4).split('#');
    const [whereUrl, whereSha = ''] = where.split('#');
    return whereUrl === url && whereSha.length > 0 && sha.startsWith(whereSha);
  }
  return false;
}

/**
 * The metadata ids of the packages `cargo tree --format {p}` lists: each line
 * is matched to exactly one package by name, version and source, so a Git
 * fork with the name and version of a registry crate is active only when the
 * tree reaches it. A line that matches none or several fails the run.
 */
export function activeCargoPackageIds(treeRaw: string, packages: any[]): Set<string> {
  const byNameVersion = new Map<string, any[]>();
  for (const pkg of packages) {
    const key = `${pkg.name}@${pkg.version}`;
    if (!byNameVersion.has(key)) byNameVersion.set(key, []);
    byNameVersion.get(key)!.push(pkg);
  }
  const ids = new Set<string>();
  for (const raw of treeRaw.split('\n')) {
    const line = raw.trim();
    // A package row: its name and version, then what cargo adds. A blank or
    // a "[build-dependencies]" heading is no package; any other line is a row
    // in a form this reader does not know, and stops the run rather than
    // leave a dependency out (its text is not shown: it may name a source).
    if (line === '' || /^\[[a-z-]+\]$/.test(line)) continue;
    const row = line.match(/^([a-zA-Z0-9_\-]+) v([0-9][0-9.\-+a-zA-Z]*)(.*)$/);
    if (!row) throw new Error('cargo tree prints a line this generator does not read as a package');
    const [, name, version] = row;
    let rest = row[3];
    // The marks cargo appends after the source: a repeated package, a proc macro.
    while (/ \((?:\*|proc-macro)\)$/.test(rest)) rest = rest.replace(/ \((?:\*|proc-macro)\)$/, '');
    // The source is the rest, between its outer parentheses, which cargo does
    // not escape: a path "/work/AeroFTP (test)/peer" keeps its own.
    if (rest !== '' && !/^ \(.*\)$/.test(rest)) {
      throw new Error(`cargo tree lists ${name} v${version} in a form this generator does not read`);
    }
    if (name === 'aeroftp' || name === 'aeroftp-peer-l0') continue;
    const where = rest === '' ? undefined : rest.slice(2, -1);
    const hits = (byNameVersion.get(`${name}@${version}`) ?? []).filter((pkg) => treeSourceIs(pkg, where));
    if (hits.length !== 1) {
      // Name and version only: a Git source can carry credentials in its URL.
      throw new Error(`cargo tree lists ${name} v${version}, which names ${hits.length} packages of cargo metadata, not one`);
    }
    ids.add(hits[0].id);
  }
  return ids;
}

/**
 * The `cargo tree` call of the production inventory. `--color never`: with
 * CARGO_TERM_COLOR=always (set by CI workflows) cargo wraps its marks, such as
 * `(*)`, in escape codes, and a row is then in no form the reader takes.
 */
export const CARGO_TREE_ARGS = ['tree', '--locked', '--color', 'never', '--prefix', 'none', '--target', 'all', '-e', 'normal,build', '--format', '{p}'];

export function collectCargoDependencies(): ComponentInfo[] {
  const cargoToml = path.join(ROOT, 'src-tauri', 'Cargo.toml');

  // Exact active production graph (normal + build dependencies across all target platforms)
  const treeRaw = execFileSync(
    'cargo',
    [...CARGO_TREE_ARGS, '--manifest-path', cargoToml],
    { maxBuffer: 64 * 1024 * 1024, encoding: 'utf8' }
  );

  const metaRaw = execFileSync(
    'cargo',
    ['metadata', '--locked', '--format-version', '1', '--manifest-path', cargoToml],
    { maxBuffer: 64 * 1024 * 1024, encoding: 'utf8' }
  );
  const meta = JSON.parse(metaRaw);
  const packages: any[] = meta.packages || [];
  const results: ComponentInfo[] = [];
  const activeIds = activeCargoPackageIds(treeRaw, packages);

  for (const pkg of packages) {
    const key = `${pkg.name}@${pkg.version}`;
    if (!activeIds.has(pkg.id)) continue;

    let license = pkg.license;
    if (!license) {
      const pinnedLicense = entryOf(PINNED_CRATE_LICENSES, key);
      if (pinnedLicense) {
        license = pinnedLicense;
      } else {
        throw new Error(
          `Crate ${key} has no declared SPDX license and is not registered in PINNED_CRATE_LICENSES`
        );
      }
    }

    const crateDir = path.dirname(pkg.manifest_path);
    const { licenseFiles, noticeFiles } = readPackageFiles(crateDir, key, pkg.license_file);

    results.push({
      name: pkg.name,
      version: pkg.version,
      license,
      repository: pkg.repository || (pkg.homepage || undefined),
      source: 'cargo',
      licenseFiles,
      noticeFiles,
      authors: pkg.authors,
      packageDir: crateDir,
      instance: `cargo:${pkg.id}`,
    });
  }

  return results.sort((a, b) => compareStrings(a.name, b.name) || compareStrings(a.version, b.version));
}

// Whether npm installs a package whose `os` or `cpu` list is `allowed` on
// `value` (process.platform, process.arch): an entry names what it supports,
// `!name` what it excludes, and no list supports everything.
// An npm platform field, os or cpu, as a list: npm takes a string for a
// single value ("os": "linux") as well as an array.
export const npmPlatformList = (field: unknown): string[] | undefined =>
  typeof field === 'string' ? [field] : Array.isArray(field) ? field.filter((v): v is string => typeof v === 'string') : undefined;

export function npmInstallsHere(field: unknown, value: string | undefined): boolean {
  const allowed = npmPlatformList(field);
  if (!allowed || allowed.length === 0) return true;
  if (value !== undefined && allowed.includes(`!${value}`)) return false;
  const named = allowed.filter((a) => !a.startsWith('!'));
  return named.length === 0 || (value !== undefined && named.includes(value));
}

export function currentNodeLibc(): string | undefined {
  if (process.platform !== 'linux') return undefined;
  try {
    const report = process.report?.getReport?.() as { header?: { glibcVersionRuntime?: string } } | undefined;
    return report?.header?.glibcVersionRuntime ? 'glibc' : 'musl';
  } catch {
    return undefined;
  }
}

// A manifest's author as npm writes it, "Name <email> (url)", "Name (url)
// <email>", or { name, email, url }, kept as Cargo keeps its authors: the name
// with its email, as "Name <email>". A url is never published (it names no one
// and could carry credentials), and an author that cannot be parsed safely is
// omitted so generation requires a reviewed attribution instead of publishing
// the raw string.
export function npmAuthors(manifest: { author?: unknown }): string[] | undefined {
  const a = manifest.author;
  let name = '';
  let email = '';
  if (typeof a === 'string') {
    const emailThenUrl = a.match(/^\s*([^<(]+?)\s*(?:<([^<>]*)>)?\s*(?:\(([^()]*)\))?\s*$/);
    const urlThenEmail = emailThenUrl
      ? null
      : a.match(/^\s*([^<(]+?)\s*\(([^()]*)\)\s*<([^<>]*)>\s*$/);
    if (emailThenUrl) {
      name = emailThenUrl[1].trim();
      email = emailThenUrl[2]?.trim() ?? '';
    } else if (urlThenEmail) {
      name = urlThenEmail[1].trim();
      email = urlThenEmail[3]?.trim() ?? '';
    } else {
      return undefined;
    }
    if (/[<>()]|:\/\//.test(name) || /[<>()]|:\/\//.test(email)) return undefined;
  } else if (a && typeof a === 'object' && !Array.isArray(a)) {
    const o = a as { name?: unknown; email?: unknown };
    if (typeof o.name === 'string') name = o.name.trim();
    if (typeof o.email === 'string') email = o.email.trim();
    if (/[<>()]|:\/\//.test(name) || /[<>()]|:\/\//.test(email)) return undefined;
  }
  if (name === '') return undefined;
  return [email ? `${name} <${email}>` : name];
}

export function collectNpmDependencies(
  pkgLockPath = path.join(ROOT, 'package-lock.json'),
  baseDir = ROOT
): ComponentInfo[] {
  const lock = JSON.parse(fs.readFileSync(pkgLockPath, 'utf8'));
  // The inventory is the `packages` map of lockfile versions 2 and 3. A
  // version 1 lockfile has none (only a nested `dependencies` tree), and an
  // empty inventory would publish notices that list no npm package at all, so
  // a lockfile without that map, or of a version this reader does not know,
  // stops the generation.
  const lockVersion = lock?.lockfileVersion;
  const packages = lock?.packages;
  // Only a number is printed: a malformed lockfile can hold any text there,
  // a registry URL with its credentials included.
  if (lockVersion !== 2 && lockVersion !== 3) {
    const found =
      typeof lockVersion === 'number'
        ? `lockfileVersion ${lockVersion}`
        : lockVersion === undefined || lockVersion === null
          ? 'no lockfileVersion'
          : 'a lockfileVersion that is not a number';
    throw new Error(
      `${path.basename(pkgLockPath)} has ${found}; the notices read the packages map of lockfileVersion 2 or 3: regenerate it with npm 7 or newer`
    );
  }
  // Every entry of the map, the root one included, is a package descriptor:
  // an object. A root entry that is not one (`"": null`) lists no package.
  const isDescriptor = (entry: unknown) => entry !== null && typeof entry === 'object' && !Array.isArray(entry);
  if (!isDescriptor(packages) || !Object.prototype.hasOwnProperty.call(packages, '')) {
    throw new Error(
      `${path.basename(pkgLockPath)} has no packages map with its root entry, so it lists no npm package to read: regenerate it with npm 7 or newer`
    );
  }
  if (!Object.values(packages).every(isDescriptor)) {
    throw new Error(`${path.basename(pkgLockPath)} has a packages entry that is not a package descriptor: regenerate it with npm 7 or newer`);
  }
  const results: ComponentInfo[] = [];

  // Traversal walks exact lockfile package paths, including all production/runtime
  // packages and transitive dependencies, while excluding devDependencies (dev: true).
  // Package paths identify specific nested versions (e.g. nested type or utility packages).
  for (const [pkgPath, pkgInfo] of Object.entries<any>(packages)) {
    if (pkgPath === '' || pkgInfo.dev) continue;

    const name = pkgInfo.name || pkgPath.replace(/^.*node_modules\//, '');
    const version = pkgInfo.version || 'unknown';
    const depDir = path.join(baseDir, pkgPath);
    const componentId = `${name}@${version}`;
    // The files read are the installed package's: a node_modules left from
    // another lockfile would give its license files the locked version's name.
    // An alias is installed under its own directory name, so the installed
    // manifest is checked against the locked package name, not the directory.
    const installedManifest = path.join(depDir, 'package.json');
    // Every locked production package ships on some platform, and its license
    // files exist only in the install: the lockfile records the license id,
    // not the texts or the holders. A package missing from the install stops
    // the generation and is named, never dropped. npm leaves out an optional
    // one under --omit=optional or when its os/cpu do not match this platform.
    if (!fs.existsSync(depDir)) {
      if (pkgInfo.optional || pkgInfo.devOptional) {
        const os = npmPlatformList(pkgInfo.os);
        const cpu = npmPlatformList(pkgInfo.cpu);
        const libc = npmPlatformList(pkgInfo.libc);
        const only = [
          os?.length && `os ${os.join(', ')}`,
          cpu?.length && `cpu ${cpu.join(', ')}`,
          libc?.length && `libc ${libc.join(', ')}`,
        ].filter(Boolean);
        const platformMismatch =
          !npmInstallsHere(pkgInfo.os, process.platform) ||
          !npmInstallsHere(pkgInfo.cpu, process.arch) ||
          !npmInstallsHere(pkgInfo.libc, currentNodeLibc());
        throw new Error(
          platformMismatch
            ? `${pkgPath} locks the optional ${componentId}, which npm installs only for ${only.join(' and ')}, so this platform cannot read its license files: the notices cover every platform's packages, so the package needs a reviewed source for them before it ships`
            : `${pkgPath} locks the optional ${componentId}, which is not installed: the notices cover every platform's packages, so check why npm omitted it (for example --omit=optional or platform/engine filters) before reinstalling and generating the notices again`
        );
      }
      throw new Error(`${pkgPath} is not installed, but package-lock.json locks ${componentId}: run npm ci, then generate the notices again`);
    }
    if (!fs.existsSync(installedManifest)) {
      throw new Error(
        `${pkgPath} has no package.json, but package-lock.json locks ${name}@${version}: run npm ci, then generate the notices again`
      );
    }
    const installed = JSON.parse(fs.readFileSync(installedManifest, 'utf8').replace(/^\uFEFF/, ''));
    if (installed.name !== name || installed.version !== version) {
      throw new Error(
        `${pkgPath} is installed as ${installed.name}@${installed.version}, but package-lock.json locks ${name}@${version}: run npm ci, then generate the notices again`
      );
    }
    const { licenseFiles, noticeFiles } = readPackageFiles(depDir, componentId);

    results.push({
      name,
      version,
      license: pkgInfo.license || 'Unknown',
      repository: pkgInfo.homepage || undefined,
      source: 'npm',
      instance: `npm:${pkgPath}`,
      authors: npmAuthors(installed),
      licenseFiles,
      noticeFiles,
      packageDir: depDir,
    });
  }

  return results.sort((a, b) => compareStrings(a.name, b.name) || compareStrings(a.version, b.version));
}

// A shipped file carries a standard license text when it holds this share of
// the text's word 6-grams, its attribution lines left out. A standard text
// inside a longer one (BSD-2-Clause in BSD-3-Clause, 0BSD in ISC, MIT-0 in
// MIT, from 0.94 to 0.97) has seam 6-grams where the longer text inserts its
// extra clause before the disclaimer, so the longer text alone holds none of
// them while a file that ships the shorter text (alone or beside the longer
// one) holds them. Between other texts the share is at most 0.82.
const LICENSE_TEXT_SHARE = 0.84;

function termShingles(text: string): Set<string> {
  const words = licenseTermsOf(text).toLowerCase().split(/[^a-z0-9]+/).filter(Boolean);
  const shingles = new Set<string>();
  for (let i = 0; i + 6 <= words.length; i++) shingles.add(words.slice(i, i + 6).join(' '));
  return shingles;
}

function shareOf(part: Set<string>, whole: Set<string>): number {
  let n = 0;
  for (const x of part) if (whole.has(x)) n++;
  return part.size === 0 ? 0 : n / part.size;
}

// The replaceable parts of a standard text, as its SPDX template marks them
// (`<alt match=".+">`): a file names its own holder there ("Neither the name
// of Example Corp nor ..."). Only these may differ from the standard words.
const STANDARD_TEXT_SLOTS: Record<string, string[]> = {
  'BSD-2-Clause': ['the copyright holders and contributors', 'the copyright holder or contributors'],
  'BSD-3-Clause': ['the copyright holders and contributors', 'the copyright holder or contributors', 'the copyright holder'],
  ISC: ['the author'],
  MIT: ['the authors or copyright holders'],
};
// What a shipped text may insert inside one sentence of a standard text: only
// a reviewed insertion, by license. Measured on the dependency tree
// (2026-11-18, 1161 Cargo and 131 npm packages, the minimal alignment of
// every covering file): the one insertion any file needs is MIT's "this
// permission notice (including the next paragraph) shall be included". Any
// other is another text: "Permission is hereby not granted" keeps every
// standard word in order and grants nothing. Between two sentences nothing
// may stand, and the terms start and end at a sentence or paragraph boundary:
// a text that differs in any other way (an added clause, a leading "No", a
// changed version number) is another text, and the standard one is
// reproduced beside it.
const REVIEWED_INSERTIONS: Record<string, string[]> = {
  MIT: ['including the next paragraph'],
};
const SENTENCE_INSERT_WORDS = Math.max(...Object.values(REVIEWED_INSERTIONS).flat().map((s) => s.split(' ').length));
// A slot holds a holder's name, of up to this many words, and never a word
// that would change what its sentence grants or excludes.
const SLOT_WORDS = 16;
const NEGATING_WORDS = new Set(['not', 'no', 'never', 'nor', 'neither', 'without', 'except', 'unless', 'cannot']);
const URL_TEXT = /<?\bhttps?:\/\/[^\s>)]+>?|\bwww\.[^\s>)]+/gi;

// Reviewed spellings of one standard word: the verb after a slot agrees
// with the holder it names ("THE AUTHORS DISCLAIM", rustls-webpki and
// untrusted, for ISC's "THE AUTHOR DISCLAIMS").
const EQUIVALENT_TERM_WORDS: Record<string, string> = { disclaims: 'disclaim' };

// A list marker at the start of a line (`1.`, `1.1.`, `(a)`, `ii)`, `*`,
// a Markdown heading `## 1.`, as webpki-root-certs numbers CDLA-Permissive-2.0):
// shipped texts number and bullet their clauses differently.
const LIST_MARKER = /^[ \t]*(?:#{1,6}[ \t]+)?(?:\(?(?:\d+(?:\.\d+)*|[a-z]|[ivx]{1,4})[.)]|\((?:\d+|[a-z]|[ivx]{1,4})\)|[*\u2022-])[ \t]+/gim;

// The words of a license text as the terms comparison reads them, with no
// attribution lines, no URLs and no list markers. Numbers stay (a version
// in a term is a term: "version 2 of the GNU General Public License");
// single letters go. `boundary[i]` says that a sentence end or a paragraph
// break stands before word i (or that it is the first word): a text carries
// a standard text only from such a boundary to such a boundary.
function termTokens(text: string, markersRemoved = false): { words: string[]; boundary: boolean[]; omittedBefore: string[][] } {
  // licenseTermsOf's lines, with the line breaks kept for the boundaries.
  const lines = text
    .replace(URL_TEXT, ' ')
    .split('\n')
    .filter((l) => !isAttributionLine(l) && !/^\s*(?:all rights reserved\.?\s*$|spdx-license-identifier:)/i.test(l))
    // A heading (`## License`, or a title over a `----` or `====` line) and a
    // rule end a paragraph: "ISC License\n-----------\nPermission to use".
    .map((l) => (/^[ \t]*(?:[-=*_][ \t]*){3,}$/.test(l) ? '' : /^[ \t]*#{1,6}[ \t]/.test(l) ? `${l}\n` : l))
    .join('\n');
  const prepared = (markersRemoved ? lines : lines.replace(LIST_MARKER, '')).toLowerCase();
  const words: string[] = [];
  const boundary: boolean[] = [];
  const omittedBefore: string[][] = [];
  let pendingOmitted: string[] = [];
  let last = 0;
  let pendingBoundary = true;
  for (const m of prepared.matchAll(/[a-z0-9]+/g)) {
    const between = prepared.slice(last, m.index);
    last = m.index! + m[0].length;
    if (/[.;:!?]|\n[ \t]*\n/.test(between)) pendingBoundary = true;
    // A single letter goes (a list marker, an "a"), except a subsection of a
    // reference, the "d" of "Sections 4(a), 4(b) and 4(d)": which section a
    // term waives is part of the term. Record omitted single-letter tokens so
    // a single-letter copyright holder (e.g. "Neither the name of Q nor") is
    // distinguished from an empty holder slot ("Neither the name of nor").
    const subsection = /[0-9]\($/.test(prepared.slice(0, m.index)) && prepared[m.index! + 1] === ')';
    if (m[0].length < 2 && !/[0-9]/.test(m[0]) && !subsection) {
      pendingOmitted.push(m[0]);
      continue;
    }
    words.push(entryOf(EQUIVALENT_TERM_WORDS, m[0]) ?? m[0]);
    boundary.push(pendingBoundary);
    omittedBefore.push(pendingOmitted);
    pendingOmitted = [];
    pendingBoundary = false;
  }
  if (/[.;:!?]|\n[ \t]*\n/.test(prepared.slice(last)) || prepared.slice(last).trim() === '') boundary.push(true);
  else boundary.push(false);
  return { words, boundary, omittedBefore };
}
// A sentence of a standard text, its list markers already removed by line.
const sentenceWords = (sentence: string): string[] => termTokens(sentence, true).words;

// The sentences of a standard text's terms, each a list of words, with null
// where a slot stands. The title paragraphs before the terms (each under ten
// words, or a copyright line with its address), and what follows the terms
// (the appendix on how to apply them, an exhibit), are no terms. The skip is
// by paragraph, never by line: the first line of the MIT grant has nine words
// and is a term.
function standardSentences(id: string, text: string): (string | null)[][] {
  const terms = text.split(/END OF TERMS AND CONDITIONS|How to Apply These Terms|^\s*APPENDIX\b|^\s*Exhibit A\b/im)[0];
  const paragraphs = terms.split(/\n\s*\n/);
  let start = 0;
  while (
    start < paragraphs.length &&
    (paragraphs[start].trim().split(/\s+/).filter(Boolean).length < 10 || /^\s*Copyright\b/i.test(paragraphs[start]))
  )
    start++;
  const slots = (entryOf(STANDARD_TEXT_SLOTS, id) ?? []).map((s) => s.split(' ')).sort((a, b) => b.length - a.length);
  return licenseTermsOf(paragraphs.slice(start).join('\n\n').replace(LIST_MARKER, ''))
    .split(/(?<=[.;:])\s+/)
    .map((sentence) => {
      const words = sentenceWords(sentence);
      const out: (string | null)[] = [];
      for (let i = 0; i < words.length; ) {
        const slot = slots.find((s) => s.every((w, k) => words[i + k] === w));
        if (slot) {
          if (out[out.length - 1] !== null) out.push(null);
          i += slot.length;
        } else out.push(words[i++]);
      }
      return out;
    })
    .filter((s) => s.some((w) => w !== null));
}

/**
 * Whether a shipped file carries the whole standard text: every sentence of
 * its terms, in order and one right after the other, from a sentence or
 * paragraph boundary to another, each word right after the one before or
 * after a reviewed insertion (REVIEWED_INSERTIONS), and other words only in a
 * slot, none of them negating. Fail-closed: when unsure it says no, and the
 * standard text is reproduced. Similarity finds the
 * candidate texts; this decides coverage, so a text with a clause removed
 * (Apache-2.0 without section 4(a)) still gets the standard text.
 */
/**
 * The names a slot may hold in `fileText`: a role the standard texts give a
 * holder ("the copyright holder", "the author", its plural, which ISC
 * texts use with "DISCLAIM", and "the copyright owner"), or a holder that a copyright line of the same
 * file names (any run of its words: "the University of California" in "The
 * Regents of the University of California"), or a reviewed name
 * (REVIEWED_SLOT_NAMES). Anything else in a slot is a
 * change of the terms ("Example Corp when used alone"), so the file does not
 * cover them.
 */
// "the copyright owner or contributors": the BSD wording SPDX matches as the
// same variable (zerocopy, zstd).
const SLOT_ROLES = [...new Set([...Object.values(STANDARD_TEXT_SLOTS).flat(), 'the authors', 'the copyright owner', 'the copyright owners', 'the copyright owner or contributors'])];
// Reviewed names a slot holds where the file's copyright line names another
// holder: the BSD-3-Clause of Go and protobuf ("Copyright 2009 The Go
// Authors", "Neither the name of Google Inc. nor").
const REVIEWED_SLOT_NAMES = ['Google Inc.', 'Google LLC'];
function slotNamesOf(fileText: string): Set<string> {
  const names = new Set([...SLOT_ROLES, ...REVIEWED_SLOT_NAMES].map((s) => termTokens(s, true).words.join(' ')));
  for (const raw of fileText.split('\n')) {
    const line = raw.replace(COMMENT_LEADER, '');
    // The markers the notice scanner takes: "Copyright", or a "(c)" or "©"
    // followed by a year ("© 2020 Example Corp").
    if (!isAttributionLine(line) && !/^\s*(?:\(c\)|©)\s*[0-9]{4}/i.test(line)) continue;
    const holder = line
      .replace(/^\s*(?:(?:copyright|\(c\)|©)\s*)+/i, '')
      .replace(/^(?:[0-9]{4}(?:\s*[-,–]\s*(?:[0-9]{4}|present))*[-,–\s]*)+/i, '')
      .replace(/\.?\s*all rights reserved\.?.*$/i, '');
    const words = termTokens(holder, true).words;
    // A slot never holds more than SLOT_WORDS words, so no longer name is kept.
    for (let i = 0; i < words.length; i++) {
      for (let j = i + 1; j <= Math.min(words.length, i + SLOT_WORDS); j++) names.add(words.slice(i, j).join(' '));
    }
    // Preserve single-letter holder names (e.g. "Copyright (c) 2024 Q") that
    // termTokens omits as list markers so slotHolds can match them when filled.
    const rawTokens = holder.toLowerCase().match(/[a-z0-9]+/g) ?? [];
    if (rawTokens.length === 1 && rawTokens[0].length === 1) {
      names.add(rawTokens[0]);
    }
  }
  return names;
}

/** Whether a slot's words are one of `names`, alone or with "and/or (its) contributors" after it. */
function slotHolds(names: Set<string>, words: string[]): boolean {
  if (words.length === 0) return false;
  const fill = words.join(' ');
  const withContributors = fill.match(/^(.+) (?:and|or) (?:its )?contributors$/);
  return names.has(fill) || (withContributors !== null && names.has(withContributors[1]));
}

export function carriesWholeStandardText(id: string, standardText: string, fileText: string): boolean {
  const { words: file, boundary, omittedBefore } = termTokens(fileText);
  const slotNames = slotNamesOf(fileText);
  const at = new Map<string, number[]>();
  file.forEach((w, i) => {
    if (!at.has(w)) at.set(w, []);
    at.get(w)!.push(i);
  });
  const reviewed = new Set(entryOf(REVIEWED_INSERTIONS, id) ?? []);
  // The file positions where the standard text so far can end, ascending.
  let ends: number[] | null = null;
  let slot = false;
  for (const sentence of standardSentences(id, standardText)) {
    for (const word of sentence) {
      if (word === null) {
        slot = true;
        continue;
      }
      const positions = at.get(word) ?? [];
      const next: number[] = [];
      if (ends === null) {
        // The terms start at a sentence or paragraph boundary: "No
        // permission is hereby granted" does not start with "Permission".
        for (const p of positions) if (boundary[p]) next.push(p);
      } else {
        let k = 0;
        const gap = slot ? SLOT_WORDS : SENTENCE_INSERT_WORDS;
        for (const p of positions) {
          while (k < ends.length && ends[k] < p - gap - 1) k++;
          for (let j = k; j < ends.length && ends[j] < p; j++) {
            const between = file.slice(ends[j] + 1, p);
            const slotBetween = between.length > 0 ? between : omittedBefore[p];
            // The next word follows at once, after a reviewed insertion, or
            // after a slot's name: the standard one or a holder the file
            // names, never a negating word; between two sentences nothing
            // may stand.
            const follows = slot
              ? !slotBetween.some((w) => NEGATING_WORDS.has(w)) && slotHolds(slotNames, slotBetween)
              : between.length === 0 || reviewed.has(between.join(' '));
            if (follows) {
              next.push(p);
              break;
            }
          }
        }
      }
      ends = next;
      slot = false;
      if (ends.length === 0) return false;
    }
  }
  // ... and end at one: "WITHOUT WARRANTY OF ANY KIND EXCEPT" is no end.
  return ends !== null && ends.some((e) => boundary[e + 1]);
}

// The reviewed terms of the licenses with no standard text (bzip2-1.0.6,
// CDLA-Permissive-2.0): a package file covers one only when it carries those
// terms whole, as a standard text is covered. A grant that only names the
// license (a truncated text, an identifier mentioned beside another license)
// carries no terms.
export const REVIEWED_LICENSE_TERMS_FILE = path.join(__dirname, 'reviewed-license-terms.json');
// `example` and `citation` suppressions apply only in the file they were
// reviewed in: `{ package, version, file }`.
type ReviewedScope = { package: string; version: string; file: string };
type ReviewedNotice = {
  line: string;
  following: string[];
  notice: string;
  source: string;
  example?: ReviewedScope;
  citation?: ReviewedScope;
};
let reviewedFile: Record<string, unknown> | undefined;
const reviewedEntries = () => (reviewedFile ??= JSON.parse(fs.readFileSync(REVIEWED_LICENSE_TERMS_FILE, 'utf8')) as Record<string, unknown>);
export function reviewedLicenseTerms(): Record<string, string> {
  return Object.fromEntries(
    Object.entries(reviewedEntries())
      .filter(([, entry]) => typeof entry === 'object' && entry !== null && typeof (entry as { terms?: unknown }).terms === 'string')
      .map(([id, entry]) => [id, (entry as { terms: string }).terms])
  );
}
export const reviewedNotices = (): ReviewedNotice[] => (reviewedEntries().notices as ReviewedNotice[] | undefined) ?? [];
export type ReviewedSourceText = {
  package: string;
  version: string;
  file: string;
  from: string;
  to: string;
  sha256: string;
  license: string;
  source: string;
};
export const reviewedSourceTexts = (): ReviewedSourceText[] => (reviewedEntries().sourceTexts as ReviewedSourceText[] | undefined) ?? [];
// The comment of a reviewed source text, from its first line to its last,
// without the comment leaders; bound to both the reviewed package version and
// the SHA-256 digest of the extracted block so an upstream update or interior
// edit with unchanged boundaries fails and requires a new review.
export function reviewedSourceText(comp: ComponentInfo, r: ReviewedSourceText): string {
  if (!r.version || comp.version !== r.version) {
    throw new Error(
      `${comp.name}@${comp.version} does not match reviewed sourceTexts version ${r.version || '(missing)'} for ${r.file}: read the file again and update its sourceTexts entry in scripts/reviewed-license-terms.json`
    );
  }
  const full = path.join(comp.packageDir!, r.file);
  const lines = fs.existsSync(full) ? fs.readFileSync(full, 'utf8').split(/\r?\n/) : [];
  const start = lines.findIndex((l) => l.replace(COMMENT_LEADER, '').trim() === r.from);
  const end = start === -1 ? -1 : lines.findIndex((l, i) => i >= start && l.replace(COMMENT_LEADER, '').trim() === r.to);
  if (start === -1 || end === -1) {
    throw new Error(
      `${comp.name}@${comp.version} ${r.file} no longer has the reviewed source text from ${JSON.stringify(r.from)} to ${JSON.stringify(r.to)}: read the file again and update its sourceTexts entry in scripts/reviewed-license-terms.json`
    );
  }
  const text = lines
    .slice(start, end + 1)
    .map((l) => l.replace(COMMENT_LEADER, '').replace(/^ /, '').trimEnd())
    .join('\n');
  const actualSha = crypto.createHash('sha256').update(text, 'utf8').digest('hex');
  if (!r.sha256 || actualSha !== r.sha256) {
    throw new Error(
      `${comp.name}@${comp.version} ${r.file} reviewed source text digest changed (expected ${r.sha256 || '(missing)'}, got ${actualSha}): read the file again and update its sourceTexts entry in scripts/reviewed-license-terms.json`
    );
  }
  return text;
}
export const reviewedTagMentions = (): Record<string, string> => (reviewedEntries().tagMentions as Record<string, string> | undefined) ?? {};

// The 6-grams of each standard text, and the seam 6-grams that distinguish a
// shorter text from the longer standard texts that contain it, built once per
// standard licenses file.
const standardShingles = new WeakMap<
  Record<string, string>,
  { texts: Map<string, Set<string>>; seams: Map<string, Set<string>> }
>();

/**
 * The terms of each choice that a package's own license files leave out, for
 * the choices those files cover best. Empty when the files cover a whole
 * choice (MIT OR Apache-2.0 with LICENSE-MIT). A term is covered by a file that
 * carries its whole standard text; a term with no standard text (bzip2-1.0.6)
 * by a file that carries its whole reviewed terms (reviewedLicenseTerms), and
 * by nothing else: not by a file that only names licenses (siphasher's
 * COPYING), nor by a grant that names it without its terms.
 * The choices whose uncovered terms all have a standard text come first; with
 * none, the best covered ones are returned and the caller names the missing
 * text.
 */
function uncoveredLicenseTerms(
  choices: string[][],
  ownTexts: string[],
  standardLicenses: Record<string, string>
): string[][] {
  if (!standardShingles.has(standardLicenses)) {
    const texts = new Map(Object.entries(standardLicenses).map(([id, text]) => [id, termShingles(text)]));
    const seams = new Map<string, Set<string>>();
    for (const [id, text] of texts) {
      const longer = [...texts].filter(([other, o]) => other !== id && shareOf(text, o) >= LICENSE_TEXT_SHARE).map(([, o]) => o);
      if (longer.length > 0) {
        seams.set(id, new Set([...text].filter((x) => longer.every((o) => !o.has(x)))));
      }
    }
    standardShingles.set(standardLicenses, { texts, seams });
  }
  const { texts: standard, seams } = standardShingles.get(standardLicenses)!;
  const files = ownTexts.map(termShingles);
  // Similarity names the standard texts a file is a version of; a file covers
  // a term only when it carries that text whole (carriesWholeStandardText).
  const similar = (id: string, file: Set<string>) =>
    shareOf(standard.get(id)!, file) >= LICENSE_TEXT_SHARE &&
    (!seams.has(id) || shareOf(seams.get(id)!, file) >= 0.5);
  // A term is looked up by the key of its text (LGPL-2.1-only shares the
  // LGPL-2.1-or-later document); a term with no text keeps its identifier.
  const hasText = (id: string) => standard.has(standardTextId(id));
  const carriesAt = (id: string, i: number) =>
    similar(standardTextId(id), files[i]) && carriesWholeStandardText(standardTextId(id), entryOf(standardLicenses, standardTextId(id)) ?? '', ownTexts[i]);
  // A term with no standard text is covered by a file that carries its whole
  // reviewed terms; with none reviewed, by nothing.
  const reviewed = reviewedLicenseTerms();
  const carriesReviewed = (id: string) => hasEntry(reviewed, id) && ownTexts.some((text) => carriesWholeStandardText(id, reviewed[id], text));
  const left = choices.map((terms) =>
    terms.filter((term) => !term.split(' WITH ').every((id) => (hasText(id) ? files.some((_, i) => carriesAt(id, i)) : carriesReviewed(id))))
  );
  if (left.some((terms) => terms.length === 0)) return [];
  const reproducible = left
    .map((terms, i) => i)
    .filter((i) => left[i].every((term) => term.split(' WITH ').every((id) => hasText(id))));
  const pool = reproducible.length > 0 ? reproducible : left.map((_, i) => i);
  const most = Math.max(...pool.map((i) => choices[i].length - left[i].length));
  return pool.filter((i) => choices[i].length - left[i].length === most).map((i) => left[i]);
}

interface LicenseTextGroup {
  text: string;
  components: { name: string; version: string; filename: string; source: string; instance: string; isLicenseText: boolean; vendored: boolean }[];
}

export function groupLicenseTexts(components: ComponentInfo[]): {
  groupedTexts: LicenseTextGroup[];
  componentsWithoutFiles: ComponentInfo[];
} {
  const textMap = new Map<string, LicenseTextGroup['components']>();
  const componentsWithoutFiles: ComponentInfo[] = [];

  for (const c of components) {
    const usableLicenseFiles = c.licenseFiles
      .map((f) => ({ ...f, content: f.content.replace(/\r\n/g, '\n') }))
      .filter((f) => f.content.trim().length > 0);
    // Only the package's own files cover its license: a vendored library's
    // COPYING does not, and the package then gets the standard text.
    if (ownLicenseTexts(c).length === 0) {
      componentsWithoutFiles.push(c);
    }

    const allFiles = [
      ...usableLicenseFiles.map((f) => ({ ...f, isLicenseText: true })),
      ...c.noticeFiles
        .map((f) => ({ ...f, content: f.content.replace(/\r\n/g, '\n'), isLicenseText: false }))
        .filter((f) => f.content.trim().length > 0),
    ];
    for (const f of allFiles) {
      const content = f.content.trim();
      if (!textMap.has(content)) {
        textMap.set(content, []);
      }
      textMap.get(content)!.push({
        name: c.name,
        version: c.version,
        filename: f.filename,
        source: c.source,
        instance: instanceKey(c),
        isLicenseText: f.isLicenseText,
        vendored: Boolean(f.vendored),
      });
    }
  }

  const groupedTexts: LicenseTextGroup[] = [];
  for (const [text, comps] of textMap) {
    // Sort components within group deterministically
    comps.sort(
      (a, b) =>
        compareStrings(a.name, b.name) ||
        compareStrings(a.version, b.version) ||
        compareStrings(a.filename, b.filename)
    );
    groupedTexts.push({ text, components: comps });
  }

  // Sort groups deterministically by their first component name, version, and filename
  groupedTexts.sort((a, b) => {
    const ca = a.components[0];
    const cb = b.components[0];
    return (
      compareStrings(ca.name, cb.name) ||
      compareStrings(ca.version, cb.version) ||
      compareStrings(ca.filename, cb.filename)
    );
  });

  return { groupedTexts, componentsWithoutFiles };
}

/**
 * The supplier and copyright line of the SPDX document a package ships in
 * place of a license text (LICENSE.spdx), or null without one.
 */
export function spdxDocumentAttribution(comp: ComponentInfo): { author: string | null; notice: string | null; file: string } | null {
  const doc = comp.noticeFiles.find((f) => !f.vendored && /^SPDXVersion:/.test(f.content));
  if (!doc) return null;
  // A field holds one line, or several between <text> and </text>.
  const field = (name: string) => {
    const m = doc.content.match(new RegExp(`^${name}:[ \\t]*(<text>[\\s\\S]*?</text>|.+)$`, 'm'));
    return m ? m[1].replace(/^<text>|<\/text>$/g, '').replace(/\s+/g, ' ').trim() || null : null;
  };
  // NOASSERTION and NONE name no supplier, as for the copyright field.
  const supplier = field('PackageSupplier');
  const author = supplier && !/^(?:NOASSERTION|NONE)$/i.test(supplier) ? supplier.replace(/^(?:Organization|Person):\s*/, '') || null : null;
  const copyright = field('PackageCopyrightText');
  const notice = copyright && /[A-Za-z0-9]/.test(copyright) && !/^NOASSERTION|^NONE$/.test(copyright)
    ? (/^(?:copyright\b|\(c\)|©)/i.test(copyright) ? copyright : `Copyright ${copyright}`)
    : null;
  return { author, notice, file: doc.filename };
}

/**
 * The folders of a package's vendored license files: their notices belong to
 * the vendored code and are listed with its license, not with the package's.
 */
export function vendoredFolders(comp: ComponentInfo): string[] {
  return [...new Set([...comp.licenseFiles, ...comp.noticeFiles].filter((f) => f.vendored).map((f) => vendoredRoot(f.filename)))].sort(compareStrings);
}

/**
 * The folder of the vendored code a vendored license file describes: its own
 * folder, or for a file in a REUSE license folder (vendor/lib/LICENSES/MIT.txt)
 * the folder that holds it (vendor/lib).
 */
export function vendoredRoot(filename: string): string {
  const dir = path.posix.dirname(filename);
  return LICENSE_DIR.test(path.posix.basename(dir)) && dir.includes('/') ? path.posix.dirname(dir) : dir;
}

/**
 * What to say when the package's own files hold no copyright notice: with
 * vendored code, whose notices are listed with that code's license, the
 * package still ships notices, only not its own.
 */
export function noOwnNoticeLine(comp: ComponentInfo): string {
  const dirs = vendoredFolders(comp);
  return dirs.length > 0
    ? `No copyright notice of its own; the notices of its vendored code (${dirs.map((d) => `\`${d}/\``).join(', ')}) are listed with that code's license`
    : 'No copyright notice is shipped in the package';
}

/**
 * A whole copyright notice compared without case, spacing, the spelling or
 * presence of its sign ("Copyright (c) 2020 X", "© 2020 X" and "Copyright
 * 2020 X" are one notice) or a trailing period, and without an SPDX tag that
 * follows it on the same line: the years and the scope stay, so the same
 * holder with other years is another notice.
 */
export function noticeKey(notice: string): string {
  return notice
    .replace(COMMENT_LEADER, '')
    .replace(/^SPDX-FileCopyrightText:\s*/i, 'Copyright ')
    .replace(/\s*SPDX-License-Identifier:.*$/i, '')
    .replace(/\(c\)|©/gi, '(c)')
    .toLowerCase()
    .replace(/\s+/g, ' ')
    .replace(/[.,;\s]+$/, '')
    .trim()
    .replace(/^(?:copyright ?)?\(c\) ?/, 'copyright ');
}

/** The copyright notices a text carries, as noticeKey gives them. */
export function noticesOf(text: string): string[] {
  return text
    .split('\n')
    .map((raw) => raw.replace(COMMENT_LEADER, '').replace(/^SPDX-FileCopyrightText:\s*/i, 'Copyright ').trim())
    .filter((l) => /^(?:copyright\b|\(c\)|©)/i.test(l))
    .map(noticeKey);
}

/**
 * SPDX-License-Identifier values in shipped headers that name no license, each
 * with where it was found and what it stands for. They are left out of the
 * bundled-code scan; any other identifier without a standard text fails it.
 */
export const UNREPRODUCIBLE_HEADER_IDS: Record<string, string> = {
  'Apache-2.inner': 'muda 0.19 (src/menu.rs, src/items/*.rs): a typo of Apache-2.0, which muda declares (Apache-2.0 OR MIT)',
};

/**
 * Reviewed lines that carry an SPDX-License-Identifier tag in a header's
 * position but only mention it (`// Example: SPDX-License-Identifier: MIT
 * (preferred)`), keyed by `<package>@<version>:<file>:<line>` (the line as
 * shipped, trimmed) with the reason, so a listed mention never hides a
 * malformed header of the same file or of another version. A tag that does
 * not parse fails the generation unless its line is listed here: it is never
 * skipped by guessing from the words around it, because that guess would also
 * skip real headers (measured: a rule on the comment leader alone skipped 258
 * of the 3727 tag lines of the dependency tree).
 */
export const KNOWN_SPDX_TAG_MENTIONS: Record<string, string> = {};
const knownTagMentions = (): Record<string, string> => ({ ...reviewedTagMentions(), ...KNOWN_SPDX_TAG_MENTIONS });

// A comment leader: C and C++ (`//`, `/*`, ` *`), shell and Python (`#`),
// Lisp and INI (`;`), Lua, SQL and Haskell (`--`, `{-`), TeX (`%`), ARM
// assembly (`@`), DCL (`$!`), HTML (`<!--`), OCaml (`(*`), batch and m4
// (`REM --`, `dnl`).
const COMMENT_LEADER_ALTERNATIVES = String.raw`(?:\/\/+!?|\/\*+!?|\*+\/?|#+|;+|--+|%+|@(?=\s)|\$!|<!--|\{-|\(\*|(?:[Rr][Ee][Mm]|[Dd][Nn][Ll])\b(?:\s*--)?)`;
const COMMENT_LEADER = new RegExp(String.raw`^\s*${COMMENT_LEADER_ALTERNATIVES}`);

// The block comments among those leaders, with their closers: C (`/* */`),
// OCaml (`(* *)`), Haskell (`{- -}`), HTML (`<!-- -->`). Every place that
// strips or finds a comment's end uses this one list.
const COMMENT_BLOCKS: [open: string, close: string][] = [
  ['/*', '*/'],
  ['(*', '*)'],
  ['{-', '-}'],
  ['<!--', '-->'],
];
const escapeRegExp = (text: string) => text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
const COMMENT_CLOSER_ALTERNATIVES = `(?:${COMMENT_BLOCKS.map(([, close]) => escapeRegExp(close)).join('|')})`;
const COMMENT_CLOSER = new RegExp(COMMENT_CLOSER_ALTERNATIVES);
const COMMENT_CLOSER_AT_END = new RegExp(`${COMMENT_CLOSER_ALTERNATIVES}\\s*$`);
// A closer and what follows it on the line (a minified line goes on with code).
const FROM_COMMENT_CLOSER = new RegExp(`\\s*${COMMENT_CLOSER_ALTERNATIVES}.*$`);
const BLOCK_OPENER_AT_START = new RegExp(`^\\s*(?:${COMMENT_BLOCKS.map(([open]) => escapeRegExp(open)).join('|')})`);
// A line comment's leader. Its text runs to the end of the line, so a closer
// inside it is text (`// files under src/*/generated`), unless the line sits
// inside a block comment, which that closer ends.
const LINE_COMMENT_LEADER = /^\s*(?:\/\/|#(?![A-Za-z_[!])|;|--(?!>)|%|@(?=\s)|\$!|(?:[Rr][Ee][Mm]|[Dd][Nn][Ll])\b)/;
const stripsCloser = (line: string, inBlock: boolean) => inBlock || !LINE_COMMENT_LEADER.test(line);
// A closer ends a block comment only outside a line comment: `// files under
// src/*/generated` is one line of a `//` run, not the end of a block.
const closesBlock = (line: string) => COMMENT_CLOSER.test(line) && stripsCloser(line, false);
// The closer that ends a line's comment: the one of the block it sits in,
// or of the block it opens at its start; null when neither is known (any).
const closerOf = (line: string, inBlock: string | null) =>
  inBlock ?? COMMENT_BLOCKS.find(([open]) => line.trimStart().startsWith(open))?.[1] ?? null;
// A closer, the one known or any, and what follows it on the line.
const fromCloser = (closer: string | null) => (closer ? new RegExp(`\\s*${escapeRegExp(closer)}.*$`) : FROM_COMMENT_CLOSER);
// The text of a comment line: its leader and, unless it is a line comment
// outside a block, its closer at the end go.
const commentText = (line: string, inBlock: string | null) => {
  const text = line.replace(COMMENT_LEADER, '');
  if (!stripsCloser(line, inBlock !== null)) return text;
  const closer = closerOf(line, inBlock);
  return text.replace(closer ? new RegExp(`${escapeRegExp(closer)}\\s*$`) : COMMENT_CLOSER_AT_END, '');
};

// The C block comments a line opens, read left to right: a `/*` inside a
// string literal of code (`"src/*.c"`) or after `//` opens nothing, and one
// inside a comment the line already opened is text (`/* matches "src/*" */`).
// `last` is the last opener, `open` whether a comment is still open at the end
// (at `upTo` when given: whether that position is inside a comment).
function cCommentOpeners(line: string, upTo = line.length): { last: number; open: boolean } {
  let last = -1;
  let inComment = false;
  let quote = '';
  for (let k = 0; k < upTo; k++) {
    const c = line[k];
    if (inComment) {
      if (c === '*' && line[k + 1] === '/') {
        inComment = false;
        k++;
      }
    } else if (quote) {
      if (c === '\\') k++;
      else if (c === quote) quote = '';
    } else if (c === '"' || c === "'" || c === '`') {
      quote = c;
    } else if (c === '/' && line[k + 1] === '/') {
      break;
    } else if (c === '/' && line[k + 1] === '*') {
      last = k;
      inComment = true;
      k++;
    }
  }
  return { last, open: inComment };
}

// For each line, the closer of the block comment an earlier line opened and
// it starts inside, or null, read forward through the file. Inside `(* *)`
// only `*)` ends the comment: `src/*/generated` in its text is text. Inside one, the first closer ends
// it, a line comment leader included (`// SPDX-License-Identifier: MIT */`
// under `/*`), and what follows on the line may open another. The openers
// follow the header scan: a C opener anywhere outside a string literal or a
// line comment (cCommentOpeners), the others at the start of a line.
function linesInsideBlockComments(lines: string[]): (string | null)[] {
  const inside: (string | null)[] = [];
  let pair: [string, string] | null = null;
  for (const line of lines) {
    inside.push(pair ? pair[1] : null);
    let rest = line;
    if (pair) {
      const at = rest.indexOf(pair[1]);
      if (at === -1) continue;
      rest = rest.slice(at + pair[1].length);
      pair = null;
    }
    for (const [opener, closer] of COMMENT_BLOCKS) {
      const opens =
        opener === '/*'
          ? cCommentOpeners(rest).open
          : rest.trimStart().startsWith(opener) && !rest.slice(rest.indexOf(opener) + opener.length).includes(closer);
      if (opens) {
        pair = [opener, closer];
        break;
      }
    }
  }
  return inside;
}

// Rust block comments nest (`/* outer /* inner */ still outer */`): in a
// `.rs` file a comment ends where its depth returns to zero. `rustLine` reads
// one line from `depth` and the string literal `str` the line starts in, up
// to `upTo`: the depth and the string after it, where the last comment
// opened from depth zero starts, and where a `//` comment starts (-1: none).
// Outside a comment a string literal, a character literal ('"') and a `//`
// comment open nothing; a lifetime or a label ('a) is passed over. A string
// literal spans lines, so its state is carried from one line to the next
// (rustStates): a line inside a multiline string that reads `// SPDX-License-Identifier: ...` or `/*` is text.
// `str` is null outside a string, -1 inside a "..." string (b"..." and
// c"..." too, with their escapes), and n >= 0 inside a raw string closed by
// a quote and n hashes (r"..." 0, r#"..."# 1, br and cr alike).
export const isRustFile = (rel: string) => /\.rs$/i.test(rel);
type RustString = number | null;
function rustLine(
  line: string,
  depth: number,
  upTo = line.length,
  str: RustString = null
): { depth: number; outerOpen: number; str: RustString; lineComment: number } {
  let outerOpen = -1;
  let lineComment = -1;
  for (let k = 0; k < upTo; k++) {
    const c = line[k];
    const n = line[k + 1];
    if (depth > 0) {
      if (c === '/' && n === '*') {
        depth++;
        k++;
      } else if (c === '*' && n === '/') {
        depth--;
        k++;
      }
    } else if (str !== null) {
      if (str === -1) {
        if (c === '\\') k++;
        else if (c === '"') str = null;
      } else if (c === '"' && line.startsWith('#'.repeat(str), k + 1)) {
        k += str;
        str = null;
      }
    } else if (c === '"') {
      str = -1;
    } else if ((c === 'r' || ((c === 'b' || c === 'c') && n === 'r')) && !/[A-Za-z0-9_]/.test(line[k - 1] ?? '')) {
      // A raw string opens with r, br or cr, hashes and a quote; anything
      // else is an identifier (`return`, the raw identifier `r#type`).
      let j = c === 'r' ? k + 1 : k + 2;
      while (line[j] === '#') j++;
      if (line[j] === '"') {
        str = j - (c === 'r' ? k + 1 : k + 2);
        k = j;
      }
    } else if (c === "'") {
      // A character literal is skipped whole, so the quote it may hold
      // ('"') opens no string; a lifetime or a label ('a) has no closing
      // quote and is passed over.
      const end = rustCharLiteralEnd(line, k);
      if (end !== -1) k = end;
    } else if (c === '/' && n === '/') {
      lineComment = k;
      break;
    } else if (c === '/' && n === '*') {
      depth = 1;
      outerOpen = k;
      k++;
    }
  }
  return { depth, outerOpen, str, lineComment };
}

// The index of the quote that closes the Rust character literal opened at
// `k`, or -1 for a lifetime or a label: one character ('x', '"', a character
// outside the BMP), or an escape ('\n', '\'', '\x7f', '\u{1F600}').
function rustCharLiteralEnd(line: string, k: number): number {
  if (line[k + 1] === '\\') {
    if (line[k + 2] === 'u' && line[k + 3] === '{') {
      const brace = line.indexOf('}', k + 4);
      return brace !== -1 && line[brace + 1] === "'" ? brace + 1 : -1;
    }
    if (line[k + 2] === 'x') return line[k + 5] === "'" ? k + 5 : -1;
    return line[k + 3] === "'" ? k + 3 : -1;
  }
  const cp = line.codePointAt(k + 1);
  if (cp === undefined || line[k + 1] === "'") return -1;
  const after = k + 1 + (cp > 0xffff ? 2 : 1);
  return line[after] === "'" ? after : -1;
}

// For each line of a Rust file, its comment depth (0: outside any comment)
// and the string literal it starts in, read forward through the file.
function rustStates(lines: string[]): { depth: number; str: RustString }[] {
  const states: { depth: number; str: RustString }[] = [];
  let state: { depth: number; str: RustString } = { depth: 0, str: null };
  for (const line of lines) {
    states.push(state);
    const after = rustLine(line, state.depth, line.length, state.str);
    state = { depth: after.depth, str: after.str };
  }
  return states;
}

// For each line of a Rust file, its depth at the start (0: outside any comment).
const rustDepths = (lines: string[]): number[] => rustStates(lines).map((s) => s.depth);

// Index just past the `*/` that drops an open Rust block comment's depth from
// `startDepth` (> 0) back to zero before `upTo`, or -1 if it does not close.
function rustOuterCloseEnd(line: string, startDepth: number, upTo: number): number {
  let depth = startDepth;
  for (let k = 0; k < upTo; k++) {
    const c = line[k];
    const n = line[k + 1];
    if (c === '/' && n === '*') {
      depth++;
      k++;
    } else if (c === '*' && n === '/') {
      depth--;
      k++;
      if (depth === 0) return k + 1;
    }
  }
  return -1;
}

// The line and column where the Rust comment opened at `at` on line `open`
// ends (where its nesting depth returns to zero), or null.
function rustClosePos(lines: string[], open: number, at: number): { line: number; col: number } | null {
  let depth = 0;
  for (let k = open; k < lines.length; k++) {
    const offset = k === open ? at : 0;
    const line = offset > 0 ? lines[k].slice(offset) : lines[k];
    for (let j = 0; j < line.length; j++) {
      if (line[j] === '/' && line[j + 1] === '*') {
        depth++;
        j++;
      } else if (line[j] === '*' && line[j + 1] === '/') {
        depth--;
        if (depth === 0) return { line: k, col: offset + j };
        j++;
      }
    }
  }
  return null;
}

// The comment state of each line of a file: linesInsideBlockComments, or for
// a Rust file the nesting depth, as the closer `*/` of the open comment.
function commentStateOf(rel: string, text: string, lines: string[]): (string | null)[] {
  if (!mayHoldBlockComments(text)) return [];
  if (isRustFile(rel)) return rustDepths(lines).map((d) => (d > 0 ? '*/' : null));
  return linesInsideBlockComments(lines);
}

// Whether a file can hold a block comment at all: most files of a package
// have no closer, and their lines need no tracking.
const mayHoldBlockComments = (text: string) => COMMENT_BLOCKS.some(([, closer]) => text.includes(closer));

/**
 * Whether a line that carries an SPDX-License-Identifier tag at `at` is a
 * license header: a comment line in a source file (its leader decides, not
 * the words before the tag), or the tag after punctuation only. In a document
 * (Markdown, reStructuredText) a list item is prose, and only the line-start
 * rule applies. Measured on the dependency tree: all 3727 tag lines that
 * tokenize pass, ARM `@`, DCL `$!`, `REM --` and unstarred blocks included.
 */
export function isSpdxHeaderLine(line: string, rel: string, at: number, inBlock = false): boolean {
  const doc = /\.(?:md|markdown|rst)$/i.test(rel);
  if (doc && /^\s*(?:[-+*]|\d+[.)])\s/.test(line)) return false;
  if (!doc && (inBlock || COMMENT_LEADER.test(line))) return true;
  // A C block comment opened after code on the line (`int x; /*
  // SPDX-License-Identifier: MIT */`), never one inside a string literal.
  if (!doc && cCommentOpeners(line, at).open) return true;
  return /^[^A-Za-z0-9]*$/.test(line.slice(0, at));
}

/**
 * Code a package bundles under a license it does not declare, found by the
 * SPDX-License-Identifier header of the bundled file: qrcode.react (ISC)
 * bundles the QR Code generator (MIT) in lib/index.js. Returns one entry per
 * license expression (an exception stays with its license, as in
 * "Apache-2.0 WITH LLVM-exception"), with the holder lines of the header, the
 * header itself when it carries its own permission text, and the files. A
 * license file in the same folder does not cover a header: which license a
 * text grants is not known here, and libssh2's ChaCha files are BSD-2-Clause
 * beside its BSD-3-Clause COPYING. A REUSE folder names its texts by
 * identifier, so a header in vendored code under a license with no standard
 * text is covered by the text that code's LICENSES/ folder ships. A header
 * under a license the package
 * declares gives an entry marked declared, with its holders and files only: the
 * package's own text covers it, and its holders are listed with the package.
 * A license with no standard text fails the generation; a known upstream typo
 * (UNREPRODUCIBLE_HEADER_IDS) is no license and is left out.
 */
export function findBundledCodeUnderOtherLicenses(
  comp: ComponentInfo,
  knownLicenseIds: Set<string>,
  knownMentions: Record<string, string> = knownTagMentions(),
  textCarried: (term: string) => boolean = () => true,
  vendoredHeaderNotices?: Map<string, { notice: string; file: string }[]>,
  headerTexts?: { text: string; file: string }[]
): { license: string; notices: string[]; files: string[]; headers: { text: string; files: string[] }[]; declared?: true }[] {
  const declared = new Set(extractSpdxLicenseIds(comp.license));
  // The license texts a REUSE folder ships, by identifier (the file name) and
  // the folder of the code they cover: the vendored code's folder, or the
  // whole package for its own LICENSES/ at the root.
  const shippedTexts = comp.licenseFiles
    .filter((f) => LICENSE_DIR.test(path.posix.basename(path.posix.dirname(f.filename))))
    .map((f) => ({ id: path.posix.basename(f.filename).replace(/\.(?:txt|md|markdown|rst)$/i, ''), root: f.vendored ? vendoredRoot(f.filename) : '', content: f.content }));
  // A REUSE file covers its identifier only when it carries the reviewed
  // terms of that identifier whole: the file name alone is no license text (a
  // LICENSES/FSFULLR.txt that only points upstream ships no FSFULLR terms).
  const reviewedTerms = reviewedLicenseTerms();
  const carriesTermsOf = (id: string, content: string) => hasEntry(reviewedTerms, id) && carriesWholeStandardText(id, reviewedTerms[id], content);
  const found = new Map<string, { notices: string[]; files: string[]; headers: { text: string; files: string[] }[] }>();
  const vendoredDirs = vendoredFolders(comp);
  // The comment styles isSpdxHeaderLine accepts, so a header block keeps its
  // copyright and permission lines in each of them (`REM --`, `$!`, `@`).
  const isCommentLine = (l: string) => COMMENT_LEADER.test(l);
  // Extract an SPDX-License-Identifier tag and its (possibly empty) value
  // without dynamic regexes: ends before a comment closer (`*/`, `*)`, `-}`,
  // `-->`) inside a block comment or closing block, and drops only a trailing
  // closer in a line comment.
  const SPDX_PREFIX = 'SPDX-License-Identifier:';
  const extractSpdxTag = (line: string, closer: string | null): { index: number; value: string } | null => {
    const index = line.indexOf(SPDX_PREFIX);
    if (index === -1) return null;
    let rest = line.slice(index + SPDX_PREFIX.length);
    if (closer !== null) {
      const cAt = rest.indexOf(closer);
      if (cAt !== -1) rest = rest.slice(0, cAt);
    } else if (closesBlock(line)) {
      const cMatch = COMMENT_CLOSER.exec(rest);
      if (cMatch) rest = rest.slice(0, cMatch.index);
    } else {
      rest = rest.replace(COMMENT_CLOSER_AT_END, '');
    }
    return { index, value: rest.trim() };
  };
  // A header line without its leader and, unless it is a line comment
  // outside a block, without its comment's closer and what follows it: the
  // closer of the block it sits in when known, so another style's closer is
  // text (`src/*/generated` inside `(* *)`), any closer when unknown.
  // The closer goes before the leader, which would take the star of ` *)`.
  const stripLeader = (l: string, closer: string | null, inBlock: boolean, stripCloser = true) =>
    (stripCloser && stripsCloser(l, inBlock) ? l.replace(fromCloser(closer), '') : l).replace(COMMENT_LEADER, '').replace(/^\s/, '').trimEnd();
  const walk = (dir: string, rel: string) => {
    for (const entry of readDirSorted(dir)) {
      const entryRel = rel ? `${rel}/${entry.name}` : entry.name;
      if (entry.isDirectory()) {
        if (!VENDORED_SKIP_DIR.test(entry.name)) walk(path.join(dir, entry.name), entryRel);
        continue;
      }
      if (!entry.isFile()) continue;
      const buf = fs.readFileSync(path.join(dir, entry.name));
      if (buf.subarray(0, 8000).includes(0)) continue;
      const text = buf.toString('utf8');
      const lines = text.split(/\r?\n/);
      const inside = text.includes('SPDX-License-Identifier') ? commentStateOf(entryRel, text, lines) : [];
      // A Rust file's comment depth and string literal at the start of each
      // line, read through the whole file: a string spans lines.
      const rust = isRustFile(entryRel) && text.includes('SPDX-License-Identifier') ? rustStates(lines) : null;
      const depths = rust !== null && inside.length > 0 ? rust.map((st) => st.depth) : null;
      // The state of a Rust line at `upTo`, from the state it starts in.
      const rustAt = (k: number, upTo: number) => rustLine(lines[k], rust![k].depth, upTo, rust![k].str);
      lines.forEach((line, i) => {
        // Inside a block comment a closer ends it, whatever leads the line.
        const closer = inside[i] ?? null;
        const tag = extractSpdxTag(line, closer);
        if (!tag) return;
        const mIndex = tag.index;
        const tagValue = tag.value;
        // A tag inside a Rust string literal (a raw string that holds an
        // example header on a line of its own) is text of the program, and
        // licenses no code.
        if (rust !== null && rustAt(i, mIndex).str !== null) return;
        // The choices of the header's expression. One whose licenses the
        // package declares covers the code: its holders are still kept, as
        // declared. Otherwise the first choice whose texts all exist is
        // reproduced, and with none the generation fails: a license the
        // notices cannot reproduce is never dropped. A known upstream typo is
        // no license and is left out (UNREPRODUCIBLE_HEADER_IDS).
        // Text with characters no SPDX expression has (a backtick, a quote, a
        // backslash: a README or a string literal that mentions the tag) is no
        // header. A header made only of SPDX tokens that does not parse fails.
        // A header is a comment line that carries the tag, whatever words come
        // before it on that line (`/* Copyright 2020 Foo. SPDX-License-Identifier:
        // BSD-2-Clause */`), or the tag at the start of a line, after nothing
        // but punctuation (a LICENSE file, an unstarred block comment). A
        // sentence that mentions it is no header ("Documentation:
        // SPDX-License-Identifier: MIT (preferred)"), nor a list item of a
        // document.
        const closerAt = closer !== null ? line.indexOf(closer) : -1;
        const blockClosedBefore =
          depths !== null
            ? depths[i] > 0 && rustAt(i, mIndex).depth === 0
            : closer !== null && closerAt !== -1 && closerAt < mIndex;
        const inBlockAtTag =
          depths !== null
            ? rustAt(i, mIndex).depth > 0
            : closer !== null && (closerAt === -1 || closerAt > mIndex);
        const closedEnd = blockClosedBefore
          ? depths !== null
            ? Math.max(0, rustOuterCloseEnd(line, depths[i], mIndex))
            : closer !== null && closerAt !== -1
              ? closerAt + closer.length
              : 0
          : 0;
        // In Rust a `//` comment the scanner reads before the tag holds it,
        // whatever code precedes it on the line (`"#.len(); // SPDX-...`
        // after a raw string closes).
        const inRustLineComment = rust !== null && rustAt(i, mIndex).lineComment !== -1;
        const headerOk =
          inRustLineComment ||
          (blockClosedBefore
            ? isSpdxHeaderLine(line.slice(closedEnd), entryRel, mIndex - closedEnd, false)
            : isSpdxHeaderLine(line, entryRel, mIndex, inBlockAtTag));
        if (!headerOk) {
          // In a document a tag in prose is a mention; in a source file the
          // scanner knows no comment there, and does not guess. Check reviewed
          // mentions before expanding SPDX alternatives so a reviewed line with
          // many clauses never trips the alternative cap.
          const mentionKey = `${comp.name}@${comp.version}:${entryRel}:${line.trim()}`;
          if (hasEntry(knownMentions, mentionKey) || /\.(?:md|markdown|rst)$/i.test(entryRel) || tagValue === '' || tokenizeSpdx(tagValue).length === 0 || !spdxAlternatives(tagValue)) return;
          throw new Error(
            `${comp.name}@${comp.version} has an SPDX-License-Identifier in ${entryRel}:${i + 1} outside a comment the scanner knows. Inspect that line locally; if it only mentions the tag, add its entry with the reason to the tagMentions of scripts/reviewed-license-terms.json`
          );
        }
        // In a header position, a value no SPDX expression reads is skipped
        // only when it has the characters of a quoted tag (a quote, a
        // backtick, a backslash: a string literal); an empty value or any
        // unreadable declaration (`DocumentRef-X:LicenseRef-Y`) fails below.
        if (tagValue !== '' && tokenizeSpdx(tagValue).length === 0 && /[`'"\\]/.test(tagValue)) return;
        const mentionKey = `${comp.name}@${comp.version}:${entryRel}:${line.trim()}`;
        if (hasEntry(knownMentions, mentionKey)) return;
        const parsed = tagValue === '' ? null : spdxAlternatives(tagValue);
        if (!parsed) {
          throw new Error(
            `${comp.name}@${comp.version} has a malformed SPDX-License-Identifier in ${entryRel}:${i + 1}. Inspect that line locally; if it only mentions the tag, add its entry with the reason to scripts/reviewed-license-terms.json (tagMentions) or KNOWN_SPDX_TAG_MENTIONS`
          );
        }
        // A known upstream typo is dropped from its choice term by term, and
        // the other terms of that choice still go through the policy:
        // `Apache-2.inner AND GPL-2.0-only` requires GPL-2.0-only. A choice
        // made only of typos leaves no term to check.
        const reviewedTypoFile =
          comp.name === 'muda' &&
          comp.version === '0.19.3' &&
          (entryRel === 'src/menu.rs' || /^src\/items\/[^/]+$/.test(entryRel));
        const isTypo = (t: string) =>
          reviewedTypoFile && hasEntry(UNREPRODUCIBLE_HEADER_IDS, t.split(' WITH ')[0]);
        const nonTypo = parsed.map((terms) => terms.filter((t) => !isTypo(t))).filter((terms) => terms.length > 0);
        // Bundled code is distributed with AeroFTP like the package that ships
        // it, so a header's license goes through the policy main applies to a
        // package's declared license, whichever way it is covered (declared,
        // a shipped text, its own entry): only a choice compatible with GPL-3.0
        // is taken, and a header with none fails.
        const alternatives = nonTypo.filter((terms) => isGplCompatible(terms.join(' AND ')));
        if (nonTypo.length > 0 && alternatives.length === 0) {
          throw new Error(
            `${comp.name}@${comp.version} bundles ${entryRel} under '${tagValue}', and no choice of it is compatible with GPL-3.0: review the dependency before shipping it`
          );
        }
        // A term is covered by the package's declared license. A license with no
        // standard text is also covered by the text the package ships beside the
        // vendored code (libssh2/LICENSES/FSFULLR.txt for
        // libssh2/docs/INSTALL-AUTOTOOLS.md), which the notices reproduce with
        // that code; one with a standard text keeps its bundled-code entry, so a
        // header with its own terms is still reproduced.
        const shippedTerm = (t: string) =>
          t.split(' WITH ').every(
            (id) =>
              !knownLicenseIds.has(id) &&
              shippedTexts.some((x) => x.id === id && (x.root === '' || entryRel.startsWith(`${x.root}/`)) && carriesTermsOf(id, x.content))
          );
        // Declared and carried: naming a term in the package's expression is
        // not enough when the notices carry no text of it (MIT OR Apache-2.0
        // with LICENSE-MIT alone carries no Apache text), so a header under
        // that term alone is reproduced with its standard text, and a header
        // offering a carried choice takes that one.
        const declaredTerm = (t: string) => declared.has(t.split(' WITH ')[0]) && textCarried(t);
        const undeclaredOf = (terms: string[]) => terms.filter((t) => !declaredTerm(t) && !shippedTerm(t));
        // A header whose only license is a known upstream typo is no license:
        // its terms are left out, its holders are kept, as declared.
        const typoOnly = alternatives.length === 0;
        const covering = typoOnly ? [tagValue] : alternatives.find((terms) => undeclaredOf(terms).length === 0);
        let chosen: string[];
        // Terms covered only by a text shipped beside the code: a header with
        // terms of its own is still reproduced, as declared, and its holders
        // are kept unless the code sits in a vendored folder, whose holders
        // are listed with that folder.
        let shippedOnly = false;
        if (typoOnly) {
          chosen = covering!;
        } else if (covering) {
          chosen = covering.filter(declaredTerm);
          if (chosen.length === 0) {
            chosen = covering;
            shippedOnly = true;
          }
        } else {
          const reproducible = alternatives.find((terms) =>
            undeclaredOf(terms).every((t) => t.split(' WITH ').every((id) => knownLicenseIds.has(id)))
          );
          if (!reproducible) {
            const missing = undeclaredOf(alternatives[0]).flatMap((t) => t.split(' WITH ')).find((id) => !knownLicenseIds.has(id));
            throw new Error(
              `${comp.name}@${comp.version} bundles ${entryRel} under '${tagValue}', but no standard text exists for '${missing}': add it to the standard license texts, or to UNREPRODUCIBLE_HEADER_IDS when the identifier is an upstream typo`
            );
          }
          chosen = undeclaredOf(reproducible);
        }
        // The whole comment block around the identifier, up to its start and
        // end, never into the next header.
        // Inside a block comment the block runs from its opening to its
        // closing delimiter, whether or not its lines are starred, however
        // far apart they are. A C opener may follow code on its line, but not
        // inside a string literal of that code (`"src/*.c"`), nor inside the
        // comment it opens (cCommentOpeners); the others open a line, since
        // `(*` and `{-` also occur in code (`f(*p)`).
        let open = -1;
        let openAt = -1;
        let pair: [string, string] = COMMENT_BLOCKS[0];
        // The comment the tag sits in, read forward through the file
        // (linesInsideBlockComments): an opener of another style inside a
        // comment is text (`src/*/generated` inside `(* *)`). A line that
        // starts inside a block and closes it before the tag holds the tag
        // in what follows the closer.
        const within = inside[i] ?? null;
        const closedAt = within === null ? -1 : line.indexOf(within);
        const openerOn = (l: string, from: number) => {
          for (const [opener, closer] of COMMENT_BLOCKS) {
            const rest = l.slice(from);
            if (opener === '/*') {
              const opens = cCommentOpeners(rest);
              if (opens.last !== -1) return { at: from + opens.last, pair: [opener, closer] as [string, string] };
            } else if (rest.trimStart().startsWith(opener)) {
              return { at: from + rest.indexOf(opener), pair: [opener, closer] as [string, string] };
            }
          }
          return null;
        };
        if (depths) {
          // Rust: the outer comment that holds the tag, by the nesting depth
          // at the tag itself, so an inner comment closed before the tag on
          // its line (` * /* note */ SPDX-...`) is no end of it. Opened on
          // this line, at its last outer opener before the tag; else back to
          // the line where the depth left zero, at its last outer opener.
          const atTag = rustAt(i, mIndex);
          if (atTag.depth > 0) {
            pair = COMMENT_BLOCKS[0];
            if (atTag.outerOpen !== -1) {
              open = i;
              openAt = atTag.outerOpen;
            } else {
              let k = i;
              while (k > 0 && depths[k] > 0) k--;
              open = k;
              openAt = rustAt(k, lines[k].length).outerOpen;
            }
          }
        } else if (within !== null && (closedAt === -1 || closedAt > mIndex)) {
          // Back to the line that opens this comment: the first line not
          // inside one, or a line that closes the comment before it and
          // opens this one after the closer (`*/ /*`).
          let k = i;
          while (k > 0 && inside[k] !== null && !(k < i && lines[k].includes(within))) k--;
          open = k;
          pair = COMMENT_BLOCKS.find(([, c]) => c === within)!;
          openAt = pair[0] === '/*' ? cCommentOpeners(lines[k]).last : lines[k].lastIndexOf(pair[0]);
        } else {
          const from = within === null ? 0 : closedAt + within.length;
          const found = openerOn(line, from);
          if (found && found.at < mIndex) {
            open = i;
            openAt = found.at;
            pair = found.pair;
          }
        }
        let close = -1;
        let rustOuterClose: { line: number; col: number } | null = null;
        if (open !== -1 && depths && pair[0] === '/*') {
          rustOuterClose = rustClosePos(lines, open, openAt);
          close = rustOuterClose ? rustOuterClose.line : -1;
        } else if (open !== -1) {
          const [opener, closer] = pair;
          for (let k = i; k < lines.length; k++) {
            if ((k === open ? lines[k].slice(openAt + opener.length) : lines[k]).includes(closer)) {
              close = k;
              break;
            }
          }
        }
        // A comment that opens and closes on its own line is whole: a run of
        // them is one header (`(* Copyright ... *)` above `(* SPDX ... *)`),
        // as a run of line comments is.
        const wholeLine = (l: string) => BLOCK_OPENER_AT_START.test(l) && COMMENT_CLOSER_AT_END.test(l);
        // A run of line comments ends where the comment style changes, at
        // any length: `//` above `#![attr]` and `//!` docs, a `//` header
        // above `#include`. A whole-line comment joins any run.
        const leaderOf = (l: string) => (l.match(COMMENT_LEADER)?.[0] ?? '').trim();
        const tagLeader = leaderOf(line);
        const inRun = (l: string) => isCommentLine(l) && (tagLeader === '' || wholeLine(l) || leaderOf(l) === tagLeader);
        let start = i;
        let end = i;
        if (open !== -1 && close !== -1 && !(open === i && close === i && wholeLine(lines[i]))) {
          start = open;
          end = close;
        } else {
          while (start > 0 && (wholeLine(lines[start]) || !BLOCK_OPENER_AT_START.test(lines[start])) && inRun(lines[start - 1])) {
            if (closesBlock(lines[start - 1]) && !wholeLine(lines[start - 1])) break;
            start--;
          }
          while (
            (wholeLine(lines[end]) || !closesBlock(lines[end])) &&
            end + 1 < lines.length &&
            inRun(lines[end + 1]) &&
            (wholeLine(lines[end + 1]) || !BLOCK_OPENER_AT_START.test(lines[end + 1]))
          ) {
            end++;
          }
        }
        // The block's own closer when the header is that block comment; in a
        // run of comments each line's own (`(* ... *)`), or any. For nested
        // Rust block comments, cut only at the outer closer column so text
        // after an inner `/* ... */` closer on the same line is preserved.
        const inPair = open !== -1 && start === open && end === close;
        const block = lines.slice(start, end + 1).map((l, bi) => {
          const lineIdx = start + bi;
          if (inPair && rustOuterClose !== null) {
            const fromCol = lineIdx === open ? openAt : 0;
            const toCol = lineIdx === rustOuterClose.line ? rustOuterClose.col : l.length;
            return stripLeader(l.slice(fromCol, toCol), null, true, false);
          }
          return stripLeader(inPair && lineIdx === open ? l.slice(openAt) : l, inPair ? pair[1] : closerOf(l, null), open !== -1);
        });
        // Only a line that names a holder is a notice: "copyright notice and
        // this permission notice appear in all copies" is license prose.
        // For nested Rust block comments, strip inner `/*` / `*/` delimiters
        // from attribution lines without discarding text after them.
        const attributionLines =
          inPair && rustOuterClose !== null
            ? block.map((l) =>
                l
                  .replace(/\/\*[^*]*(?:\*(?!\/)[^*]*)*\*\//g, ' ')
                  .replace(/\s*(?:\/\*+|\*+\/)\s*/g, ' ')
                  .trim()
              )
            : block;
        const notices: string[] = [];
        for (let bi = 0; bi < attributionLines.length; bi++) {
          let text = attributionLines[bi].trim();
          const spdxText = text.match(/^SPDX-FileCopyrightText:\s*(\S.*)$/);
          if (spdxText) text = /^(?:copyright\b|\(c\)|©)/i.test(spdxText[1]) ? spdxText[1] : `Copyright ${spdxText[1]}`;
          if (/^(?:copyright\b|\(c\)|©)/i.test(text)) text = noticeWithNextLine(text, (k) => attributionLines[bi + 1 + k], `${comp.name}@${comp.version} ${entryRel}:${start + bi + 1}`);
          if (/^(?:copyright\b|\(c\)|©)/i.test(text) && namesCopyrightHolder(text)) {
            recordCredentialNotice(text, `${comp.name}@${comp.version} ${entryRel}:${start + bi + 1}`);
            notices.push(text);
          }
        }
        // A header with its own permission text is reproduced as shipped.
        const blockText = block.join('\n').replace(/^\n+|\n+$/g, '');
        // Every header, reproduced or not, for the restriction scan: a term
        // in it binds the code it ships with.
        headerTexts?.push({ text: blockText, file: entryRel });
        // Permission text, in the wordings headers grant it with: "Permission
        // to use", "Permission is hereby granted", "Redistribution and use",
        // "You may use, copy, modify and distribute", "may be freely used".
        // A notice that only points to a license ("Licensed under the Apache
        // License", "you may not use this file except") grants nothing itself.
        const carriesTerms = !typoOnly && PERMISSION_TEXT.test(blockText);
        const vendoredDir = vendoredDirs
          .filter((d) => entryRel.startsWith(`${d}/`))
          .sort((a, b) => b.length - a.length)[0];
        if (shippedOnly && vendoredDir) {
          if (vendoredHeaderNotices && notices.length > 0) {
            let bucket = vendoredHeaderNotices.get(vendoredDir);
            if (!bucket) {
              bucket = [];
              vendoredHeaderNotices.set(vendoredDir, bucket);
            }
            for (const n of notices) bucket.push({ notice: n, file: entryRel });
          }
          notices.length = 0;
        }
        // A covered header adds nothing when it names no holder and carries no
        // terms of its own (typoOnly never reproduces its terms).
        if ((shippedOnly || typoOnly) && !carriesTerms && notices.length === 0) return;
        for (const license of chosen) {
          const key = `${covering ? 'declared' : 'other'}\u0000${license}`;
          if (!found.has(key)) found.set(key, { notices: [], files: [], headers: [] });
          const entryFound = found.get(key)!;
          for (const n of notices) if (!entryFound.notices.includes(n)) entryFound.notices.push(n);
          if (!entryFound.files.includes(entryRel)) entryFound.files.push(entryRel);
          if (carriesTerms) {
            const same = entryFound.headers.find((h) => h.text === blockText);
            if (same) same.files.push(entryRel);
            else entryFound.headers.push({ text: blockText, files: [entryRel] });
          }
        }
      });
    }
  };
  if (comp.packageDir) walk(comp.packageDir, '');
  return [...found.keys()].sort(compareStrings).map((key) => {
    const [kind, license] = key.split('\u0000');
    return { license, ...found.get(key)!, ...(kind === 'declared' ? { declared: true } : {}) };
  });
}

/**
 * An attribution line: a copyright line that names a holder, a template slot
 * for one ("Copyright (c) <year> <copyright holders>"), or a bare marker whose
 * holder follows on the next line. A line that starts with the word but states
 * a condition ("Copyright notices must remain visible in the user interface")
 * is a term.
 */
function isAttributionLine(line: string): boolean {
  if (!/^\s*copyright\b/i.test(line)) return false;
  return TEMPLATE_NOTICE.test(line) || /^\s*copyrights?\s*(?:\(c\)|©)?\s*$/i.test(line) || namesCopyrightHolder(line);
}

/** The permission text of a license or header, without its attribution lines, the SPDX tag or line breaks. */
export function licenseTermsOf(text: string): string {
  return text
    .split('\n')
    .filter((l) => !isAttributionLine(l) && !/^\s*(?:all rights reserved\.?\s*$|spdx-license-identifier:)/i.test(l))
    .join(' ')
    .replace(/\s+/g, ' ')
    .trim();
}

/**
 * Fails on a placeholder left in a standard text's terms. The GPL-family
 * appendix after the terms ("How to Apply These Terms") is a template for
 * other works and keeps its placeholders verbatim.
 */
export function assertNoTermsPlaceholders(licKey: string, licText: string): void {
  const terms = licText.split(/END OF TERMS AND CONDITIONS|How to Apply These Terms/i)[0];
  if (/<(?:copyright holders?|author|owner)>/i.test(terms) || /Copyright \([cC]\) <(?:year|YEAR)>/i.test(terms)) {
    throw new Error(`Standard license text for ${licKey} contains unpopulated placeholders (<copyright holders>, <year>, or <author>)`);
  }
}

// The first words of license prose: a bare "Copyright (c)" followed by
// "Permission is hereby granted" names no holder on the next line.
const LICENSE_PROSE_START =
  /^\s*(?:permission\b|redistribution\b|all rights\b|this\b|the\b|licensed\b|you may\b|subject to\b|everyone\b|in no event\b|use of\b|provided\b)/i;

const HOLDER_BOILERPLATE =
  /above copyright|copyright holders|copyright notice|copyright owner|copyright license/i;
// A keyword followed by a year (after an optional (c) or ©), anywhere on the line.
const HOLDER_DATED = /(?:copyrights?|\(c\)|©)\s*(?:\(c\)|©)?\s*[`'"\[\(<]*[0-9]{4}/i;
// Without a year, the keyword must begin the line (after a comment leader)
// and be followed by a name: any name after an explicit (c) or ©
// ("Copyright (c) zune-image developers", "Copyright (c) .NET Foundation"),
// a capitalized one after the bare keyword, which keeps prose such as
// "Copyright has been waived" out. A bare "(c)" at the start
// of a line is a list item in license texts (Apache-2.0 4(c) "(c) You must
// retain ..."), so it counts only with a year, above.
const HOLDER_LEAD = String.raw`^\s*(?:${COMMENT_LEADER_ALTERNATIVES}\s*)?`;
const HOLDER_NAMED = new RegExp(
  HOLDER_LEAD +
    String.raw`(?:[Pp]ortions(?:\s+of)?\s+|[Oo]riginal\s+[Ww]ork:?\s*)?(?:(?:[Cc]opyrights?|COPYRIGHTS?)\s*(?:\([cC]\)|©)\s*[\x60'"\[\(<]*[A-Za-z0-9.]|(?:[Cc]opyrights?|COPYRIGHTS?|©|SPDX-FileCopyrightText:|PackageCopyrightText:)\s*[\x60'"\[\(<]*[A-Z0-9])`
);
// A condition the keyword starts ("Copyright MUST remain visible", "Copyright
// may not be removed") names nobody. The word after the keyword is a
// condition only in lower case or in capitals: in Title Case it is a name
// ("Copyright Will Smith").
const CONDITION_WORDS = ['must', 'shall', 'should', 'will', 'cannot', 'is', 'are', 'remain', 'remains', 'may not', 'may be'];
const HOLDER_CONDITION = new RegExp(
  HOLDER_LEAD +
    String.raw`(?:[Cc]opyrights?|COPYRIGHTS?)\s+(?:${[...CONDITION_WORDS, ...CONDITION_WORDS.map((w) => w.toUpperCase())].map((w) => w.replace(' ', String.raw`\s+`)).join('|')})\b`
);
// Statements that name the holders without a name after the keyword.
const HOLDER_STATEMENT = new RegExp(
  HOLDER_LEAD +
    String.raw`(?:(?:\d+[.)]\s+)?all\s+copyrights?\s+to\s|copyrights?\s+in\s.+\s(?:are|is)\s+(?:retained|owned|held)\s+by\s)`,
  'i'
);

/**
 * Whether one line names a copyright holder. A template line ("Copyright (c)
 * <year> <owner>") names nobody, nor does prose about notices ("the above
 * copyright notice").
 */
export function namesCopyrightHolder(line: string): boolean {
  return !HOLDER_BOILERPLATE.test(line) && !HOLDER_CONDITION.test(line) && !TEMPLATE_NOTICE.test(line) && (HOLDER_DATED.test(line) || HOLDER_NAMED.test(line) || HOLDER_STATEMENT.test(line));
}

export function hasCopyrightHolderInFiles(comp: ComponentInfo): boolean {
  // A notice broken after its marker ("..., Copyright (c)" then "2015 The Rust
  // Project Developers") is read with the line that continues it.
  const joinBrokenNotices = (content: string) =>
    content
      .split(/\r?\n/)
      .map((l, i, all) =>
        /(?:copyrights?|\(c\)|©)\s*(?:\(c\)|©)?\s*$/i.test(l) && i + 1 < all.length && !LICENSE_PROSE_START.test(all[i + 1])
          ? `${l} ${all[i + 1].trim()}`
          : l
      );
  // The holders of vendored code are not the package's holders.
  return [...comp.licenseFiles, ...comp.noticeFiles].filter((f) => !f.vendored).some((f) =>
    joinBrokenNotices(f.content)
      .some(namesCopyrightHolder)
  );
}

/**
 * Fails on a holder placeholder left in what the notices generate (a fallback
 * text, a holder line). The blocks reproduced as shipped are left out: an
 * upstream header or license file that keeps `<copyright holders>` is quoted,
 * not filled in by us.
 */
export function assertNoGeneratedPlaceholders(output: string, verbatimBlocks: string[]): void {
  let generated = output;
  for (const block of verbatimBlocks) generated = generated.split(block).join('');
  if (generated.includes('<copyright holders>') || generated.includes('see repository maintainers')) {
    throw new Error('Generated notices contain unpopulated placeholders (<copyright holders> or see repository maintainers)');
  }
}

/** The notices markdown. */
// The anchor of a licensing exception's own license text.
const exceptionAnchorId = (exc: NonFreeException) => `exception-${exc.crateName.replace(/_/g, '-')}`;
// The text an exception names is the one of the registered crate version.
const isExceptionText = (exc: NonFreeException, c: LicenseTextGroup['components'][number]) =>
  c.source === 'cargo' && c.name === exc.crateName && c.version === exc.version && c.filename === exc.sourceFile;

export function generateNoticesMarkdown(
  cargoDeps: ComponentInfo[],
  npmDeps: ComponentInfo[],
  spdxLicensesFile = SPDX_STANDARD_LICENSES_FILE,
  nonFreeExceptions: NonFreeException[] = KNOWN_NON_FREE_EXCEPTIONS,
  sourceTextReviews: ReviewedSourceText[] = reviewedSourceTexts(),
  fallbackAttributions: Record<string, FallbackAttribution> = PINNED_FALLBACK_ATTRIBUTIONS
): string {
  return renderNotices(
    cargoDeps,
    npmDeps,
    spdxLicensesFile,
    nonFreeExceptions,
    sourceTextReviews,
    fallbackAttributions
  ).output;
}

/**
 * The notices markdown and the blocks it reproduces as shipped, the ones
 * assertNoGeneratedPlaceholders leaves out: a check of the committed file
 * leaves out the same blocks, never every fenced one, because the standard
 * texts the notices fill in are fenced too.
 */
// The link from a page beside the notices (a repository path such as
// docs/UNRAR-LICENSE.md) back to THIRD-PARTY-NOTICES.md at the root.
export const noticesLinkFrom = (document: string): string =>
  path.posix.relative(path.posix.dirname(document), 'THIRD-PARTY-NOTICES.md');

export function renderNotices(
  cargoDeps: ComponentInfo[],
  npmDeps: ComponentInfo[],
  spdxLicensesFile = SPDX_STANDARD_LICENSES_FILE,
  nonFreeExceptions: NonFreeException[] = KNOWN_NON_FREE_EXCEPTIONS,
  sourceTextReviews: ReviewedSourceText[] = reviewedSourceTexts(),
  fallbackAttributions: Record<string, FallbackAttribution> = PINNED_FALLBACK_ATTRIBUTIONS
): { output: string; verbatimBlocks: string[]; documents: { file: string; content: string }[] } {
  const documents: { file: string; content: string }[] = [];
  // The sources of this render's attribution lines only.
  credentialNoticeSources.clear();
  // Verify all pinned fallback attributions declare a non-empty source
  for (const [key, attr] of Object.entries(fallbackAttributions)) {
    if (!attr.source || attr.source.trim().length === 0) {
      throw new Error(`Entry ${key} in PINNED_FALLBACK_ATTRIBUTIONS must have a non-empty 'source' field`);
    }
    // A copyright line names its holder: a year alone would print the author as one.
    if (attr.year && !attr.copyrightHolder?.trim()) {
      throw new Error(`Entry ${key} in PINNED_FALLBACK_ATTRIBUTIONS has a year but no copyrightHolder`);
    }
  }

  const sortedCargoDeps = [...cargoDeps].sort(
    (a, b) => compareStrings(a.name, b.name) || compareStrings(a.version, b.version)
  );
  const sortedNpmDeps = [...npmDeps].sort(
    (a, b) => compareStrings(a.name, b.name) || compareStrings(a.version, b.version)
  );

  // Verify declared non-free exceptions are present when analyzing the full dependency tree
  if (
    nonFreeExceptions.length > 0 &&
    (sortedCargoDeps.length > 10 || sortedCargoDeps.some((c) => c.name === 'tauri'))
  ) {
    for (const exc of nonFreeExceptions) {
      const found = sortedCargoDeps.some((c) => c.name === exc.crateName && c.version === exc.version);
      if (!found) {
        throw new Error(
          `Known non-free exception crate ${exc.crateName}@${exc.version} is declared but missing from Cargo dependencies`
        );
      }
    }
  }

  // Scan all components for unlisted non-free restriction clauses (spanning
  // potential line breaks): the license and notice files here, and below,
  // once the headers are read, every source header and every text the notices
  // reproduce from a source file. Only the registered Cargo crate, version and
  // file are exempt. A clause ends with its sentence: a period, `!` or `?`
  // before a space or the end, so two sentences ("You can re-create the
  // example below." and "The compression algorithm is described...") never
  // make one restriction. The period of an abbreviation ends no sentence
  // ("cannot be used to develop an app (e.g. a RAR archiver)").
  const sameSentence = String.raw`(?:[^.!?]|[.!?](?=\S)|\b(?:e\.g|i\.e|etc|cf|viz|vs)\.\s)*?`;
  const nonFreePattern = new RegExp(`(re-create${sameSentence}compression algorithm|cannot be used to develop${sameSentence}\\brar\\b)`, 'i');
  const isRegisteredRestriction = (comp: ComponentInfo, file: string) =>
    nonFreeExceptions.some(
      (exc) => comp.source === 'cargo' && exc.crateName === comp.name && exc.version === comp.version && exc.sourceFile === file
    );
  const assertNoUnregisteredRestriction = (comp: ComponentInfo, files: string[], text: string, where = '') => {
    if (!nonFreePattern.test(text)) return;
    const unregistered = files.find((file) => !isRegisteredRestriction(comp, file));
    if (unregistered === undefined) return;
    throw new Error(
      `Component ${comp.name}@${comp.version} (file: ${unregistered}) contains non-free restriction clauses${where} but is not registered in KNOWN_NON_FREE_EXCEPTIONS`
    );
  };
  for (const comp of [...sortedCargoDeps, ...sortedNpmDeps]) {
    for (const f of [...comp.licenseFiles, ...comp.noticeFiles]) assertNoUnregisteredRestriction(comp, [f.filename], f.content);
  }

  const lines: string[] = [];
  lines.push('# Third-Party Software Notices and Information');
  lines.push('');
  lines.push('This application incorporates third-party software components licensed under open-source and respective third-party terms.');
  lines.push('This document provides the required copyright notices, permission notices, and license texts');
  lines.push('for the Rust (Cargo) and Node.js (npm) production dependencies that AeroFTP distribution packages include:');
  lines.push('- **Linux packages:** deb, rpm, AppImage, snap');
  lines.push('- **macOS & Windows packages:** DMG, MSI (bundled resources)');
  lines.push('- *(Flatpak packaging is maintained separately in the FlatPark repository; `/app/share/doc/...` is available when installed)*');
  lines.push('');
  lines.push('AeroFTP is licensed under the **GNU General Public License v3.0 or later** (GPL-3.0-or-later).');
  lines.push('The components listed here are distributed in accordance with their respective licensing terms.');
  lines.push('System libraries that are not Cargo or npm dependencies (for example WebKitGTK, which the AppImage bundles as a');
  lines.push('fallback) are not covered by this document. The AppImage ships the copyright file of the Ubuntu package of each library');
  lines.push('it bundles in `usr/share/doc/<package>/copyright`, and `usr/share/doc/BUNDLED-LIBRARIES.txt` names that package and its version,');
  lines.push('the Ubuntu source package and version it was built from, and a link to that source on Launchpad. For at least three years');
  lines.push('from the date of each release, anyone who asks can obtain from us the complete corresponding source code of each of those');
  lines.push('libraries, at the version listed, for a charge no more than our cost of providing it: ask at dev@aeroftp.app, the contact');
  lines.push('published in [SECURITY.md](SECURITY.md). We keep that source, as the Ubuntu archive publishes it, in the release');
  lines.push('[appimage-sources](https://github.com/axpdev-lab/aeroftp/releases/tag/appimage-sources) until at least three years after');
  lines.push('the last release whose AppImage bundles it, where anyone can download it: `SOURCES.json` there names the file of each');
  lines.push('source version and its SHA-256.');
  lines.push('');

  const allComponents = [...sortedCargoDeps, ...sortedNpmDeps];
  const compMap = new Map<string, ComponentInfo>();
  for (const c of allComponents) {
    compMap.set(instanceKey(c), c);
  }
  // The bundled headers of each package, read once: the package listing takes
  // the holders of a license the package declares, the bundled-code section
  // the others.
  // One read of the standard-text table per render: the header
  // classification, the standard texts and the bundled-code section all use it.
  let standardLicenses: Record<string, string> | undefined;
  const readStandardLicenses = (): Record<string, string> => {
    if (!standardLicenses) {
      if (!fs.existsSync(spdxLicensesFile)) {
        throw new Error(`Standard SPDX licenses file is required but missing at ${spdxLicensesFile}`);
      }
      standardLicenses = parseStandardLicenses(fs.readFileSync(spdxLicensesFile, 'utf8'), spdxLicensesFile);
    }
    return standardLicenses;
  };
  // Every term of the chosen license needs its text: a package whose own files
  // carry only some of them (MIT AND Apache-2.0 with LICENSE-MIT alone) gets the
  // standard text of the others.
  const compatibleChoices = (choices: string[][]) => {
    const compat = choices.filter((terms) => isGplCompatible(terms.join(' AND ')));
    return compat.length > 0 ? compat : choices;
  };
  const standardTextTerms = new Map<ComponentInfo, string[][]>();
  for (const comp of allComponents) {
    const ownTexts = ownLicenseTexts(comp);
    if (ownTexts.length === 0) continue;
    const alternatives = spdxAlternatives(comp.license);
    if (!alternatives) continue;
    const left = uncoveredLicenseTerms(
      compatibleChoices(alternatives),
      ownTexts,
      readStandardLicenses()
    );
    if (left.length > 0) standardTextTerms.set(comp, left);
  }
  const bundledCache = new Map<ComponentInfo, ReturnType<typeof findBundledCodeUnderOtherLicenses>>();
  const vendoredHeaderNoticesCache = new Map<ComponentInfo, Map<string, { notice: string; file: string }[]>>();
  const headerTextsCache = new Map<ComponentInfo, { text: string; file: string }[]>();
  let knownLicenseIds: Set<string> | undefined;
  // Whether the notices carry the text of a term of a package's license:
  // its own files carry it, or its standard text is added for the package
  // (the reproducible choices of standardTextTerms, or, with no own files,
  // of its whole expression). Naming the identifier in the expression is not
  // enough: MIT OR Apache-2.0 with LICENSE-MIT alone carries no Apache text.
  const textCarried = (comp: ComponentInfo, term: string) => {
    const standard = readStandardLicenses();
    const ownTexts = ownLicenseTexts(comp);
    if (ownTexts.length > 0 && uncoveredLicenseTerms([[term]], ownTexts, standard).length === 0) return true;
    const alternatives = spdxAlternatives(comp.license);
    if (!alternatives) return false;
    const added = ownTexts.length > 0 ? (standardTextTerms.get(comp) ?? []) : compatibleChoices(alternatives);
    const ids = new Set(
      added
        .filter((terms) => terms.every((x) => x.split(' WITH ').every((id) => standard[standardTextId(id)])))
        .flat()
        .flatMap((x) => x.split(' WITH ').map(standardTextId))
    );
    return term.split(' WITH ').every((id) => ids.has(standardTextId(id)));
  };
  const bundledOf = (comp: ComponentInfo) => {
    if (!comp.packageDir) return [];
    if (!knownLicenseIds) {
      const standard = readStandardLicenses();
      knownLicenseIds = new Set([...Object.keys(standard), ...Object.keys(SHARED_STANDARD_TEXTS).filter((id) => standard[standardTextId(id)])]);
    }
    if (!bundledCache.has(comp)) {
      const vendoredNotices = new Map<string, { notice: string; file: string }[]>();
      const headerTexts: { text: string; file: string }[] = [];
      bundledCache.set(
        comp,
        findBundledCodeUnderOtherLicenses(
          comp,
          knownLicenseIds,
          knownTagMentions(),
          (term) => textCarried(comp, term),
          vendoredNotices,
          headerTexts
        )
      );
      vendoredHeaderNoticesCache.set(comp, vendoredNotices);
      headerTextsCache.set(comp, headerTexts);
    }
    return bundledCache.get(comp)!;
  };
  // The source headers and the texts the notices reproduce from source files
  // go through the same restriction scan as the license files, before
  // anything is rendered: every header, with its own permission text or not
  // (a restriction binds the code it ships with, reproduced or not), and a
  // license text reviewed inside a source file. An MIT-tagged header that
  // carries the RAR restriction is rejected as a LICENSE file carrying it
  // would be. A header is the comment block around an SPDX-License-Identifier
  // tag (findBundledCodeUnderOtherLicenses): a source comment with no tag is
  // no header, the notices read only its copyright lines
  // (findPackageCopyrightNotices), and its terms are scanned only through a
  // reviewed license text inside a source file.
  for (const comp of allComponents) {
    bundledOf(comp);
    for (const h of headerTextsCache.get(comp) ?? []) assertNoUnregisteredRestriction(comp, [h.file], h.text, ' in a source header');
    for (const r of sourceTextReviews.filter((x) => x.package === comp.name && comp.packageDir)) {
      assertNoUnregisteredRestriction(comp, [r.file], reviewedSourceText(comp, r), ' in a license text inside a source file');
    }
  }
  const listedDeclaredHolders = new Set<string>();
  const listedVendoredRoots = new Map<string, string>();
  const { groupedTexts, componentsWithoutFiles } = groupLicenseTexts(allComponents);

  const activeExceptions = nonFreeExceptions.filter((exc) =>
    sortedCargoDeps.some((c) => c.name === exc.crateName && c.version === exc.version)
  );

  if (activeExceptions.length > 0) {
    lines.push('---');
    lines.push('');
    lines.push('## Licensing Exceptions');
    lines.push('');
    for (const exc of activeExceptions) {
      let entryIndex = -1;
      for (let i = 0; i < groupedTexts.length; i++) {
        const match = groupedTexts[i].components.some((c) => isExceptionText(exc, c));
        if (match) {
          entryIndex = i + 1;
          break;
        }
      }
      if (entryIndex === -1) {
        throw new Error(
          `Could not locate notice entry for declared non-free exception ${exc.crateName} (file: ${exc.sourceFile})`
        );
      }
      lines.push(
        `- **UnRAR (\`${exc.crateName}\`):** ${exc.facts} For the full text of the UnRAR license, see [Notice Entry ${entryIndex}](#${exceptionAnchorId(exc)}).`
      );
    }
    lines.push('');
  }

  lines.push('---');
  lines.push('');
  lines.push('## Summary of Components');
  lines.push('');
  lines.push(`- **Rust (Cargo) Production Crates:** ${sortedCargoDeps.length}`);
  lines.push(`- **Node.js / Web (npm) Production Packages:** ${sortedNpmDeps.length}`);
  lines.push(`- **Total Listed Components:** ${sortedCargoDeps.length + sortedNpmDeps.length}`);
  lines.push('');
  lines.push('---');
  lines.push('');
  lines.push('## Rust Components (Cargo)');
  lines.push('');
  lines.push('| Crate | Version | License (SPDX) | Repository / Homepage |');
  lines.push('|---|---|---|---|');
  for (const dep of sortedCargoDeps) {
    const link = publicLink(dep.repository);
    const repo = link ? `[Link](${link.replace(/\(/g, '%28').replace(/\)/g, '%29')})` : 'n/a';
    lines.push(`| ${dep.name} | ${dep.version} | ${dep.license} | ${repo} |`);
  }
  lines.push('');
  lines.push('---');
  lines.push('');
  lines.push('## Frontend & Web Components (npm Production Dependencies)');
  lines.push('');
  lines.push('| Package | Version | License (SPDX) | Repository / Homepage |');
  lines.push('|---|---|---|---|');
  for (const dep of sortedNpmDeps) {
    const link = publicLink(dep.repository);
    const repo = link ? `[Link](${link.replace(/\(/g, '%28').replace(/\)/g, '%29')})` : 'n/a';
    lines.push(`| ${dep.name} | ${dep.version} | ${dep.license} | ${repo} |`);
  }
  lines.push('');
  lines.push('---');
  lines.push('');
  lines.push('## Third-Party License Texts, Copyright Notices, and Files');
  lines.push('');
  lines.push('The following sections reproduce the verbatim license texts, copyright notices, and Apache NOTICE files');
  lines.push('from the bundled dependencies as extracted from their source distributions.');
  lines.push('');

  // Texts reproduced as shipped (license files, source headers) keep their
  // placeholders; the final check reads only what the notices generate.
  const verbatimBlocks: string[] = [];
  function makeVerbatimBlock(content: string): string {
    const block = makeCodeBlock(content);
    verbatimBlocks.push(block);
    return block;
  }

  function makeCodeBlock(content: string, lang = 'text'): string {
    const matches = content.match(/`+/g);
    let maxBackticks = 2;
    if (matches) {
      for (const m of matches) {
        if (m.length > maxBackticks) maxBackticks = m.length;
      }
    }
    const fence = '`'.repeat(maxBackticks + 1);
    return `${fence}${lang}\n${content}\n${fence}`;
  }

  // A file carries a license when it holds the whole standard or reviewed
  // text of a license its component declares; only for a license with
  // neither does a grant of its own count. A file that only names the
  // licenses (siphasher's COPYING) or holds part of a grant takes no anchor,
  // which then goes to the whole text, or to the standard texts reproduced
  // for the component below.
  const carriesALicense = (c: LicenseTextGroup['components'][number], text: string) => {
    const comp = compMap.get(c.instance);
    if (!comp) return true;
    const standard = readStandardLicenses();
    const reviewed = reviewedLicenseTerms();
    const referenced = extractSpdxLicenseIds(comp.license).filter((id) => hasEntry(standard, standardTextId(id)) || hasEntry(reviewed, id));
    if (referenced.length === 0) return PERMISSION_TEXT.test(text);
    return referenced.some((id) => uncoveredLicenseTerms([[id]], [text], standard).length === 0);
  };
  const seenAnchorIds = new Set<string>();
  let groupIndex = 1;
  for (const group of groupedTexts) {
    const newAnchors: string[] = [];
    // A licensing exception links to the vendored text it names
    // (vendor/unrar/license.txt), under an anchor of its own.
    for (const exc of activeExceptions.filter((e) => group.components.some((c) => isExceptionText(e, c)))) {
      newAnchors.push(`<a id="${exceptionAnchorId(exc)}"></a>`);
      documents.push({
        file: exc.document,
        content: [
          `# ${exc.licenseName}`,
          '',
          `<!-- Generated by scripts/gen-third-party-notices.ts from ${exc.crateName}@${exc.version} ${exc.sourceFile}. Do not edit: run npm run gen:licenses. -->`,
          '',
          exc.facts,
          '',
          `This is the license text that \`${exc.crateName}@${exc.version}\` ships in \`${exc.sourceFile}\`, written from the same file as the text reproduced in [THIRD-PARTY-NOTICES.md](${noticesLinkFrom(exc.document)}?raw=1), the notices AeroFTP packages ship. \`npm run check:licenses\` fails when this page no longer matches that text.`,
          '',
          makeCodeBlock(group.text),
          '',
        ].join('\n'),
      });
    }
    // A component's anchor leads to its own license text, never to an SPDX
    // document or a notice that only names the license, nor to a vendored
    // library's license: a package whose only license text is vendored
    // (whisper-rs-sys, whisper.cpp/LICENSE) is anchored at the standard text
    // of the license it declares.
    for (const comp of group.components.filter((c) => c.isLicenseText && !c.vendored && carriesALicense(c, group.text))) {
      const anchorId = `notice-${comp.name.replace(/_/g, '-')}`;
      if (!seenAnchorIds.has(anchorId)) {
        seenAnchorIds.add(anchorId);
        newAnchors.push(`<a id="${anchorId}"></a>`);
      }
    }
    if (newAnchors.length > 0) {
      lines.push(newAnchors.join('\n'));
      lines.push('');
    }
    lines.push(`### Notice Entry ${groupIndex}`);
    lines.push('');
    lines.push('**Used by component(s):**');
    for (const comp of group.components) {
      lines.push(`- \`${comp.name}@${comp.version}\` (${comp.source}, file: \`${comp.filename}\`)`);
      const fullComp = compMap.get(comp.instance);
      if (fullComp && comp.vendored && fullComp.packageDir) {
        // The notices of vendored code, from its own folder, listed once: a
        // REUSE folder gives the same code several license texts.
        const dir = vendoredRoot(comp.filename);
        const rootKey = `${comp.instance}:${dir}`;
        if (listedVendoredRoots.has(rootKey)) {
          lines.push(`  - The notices of \`${dir}/\` are listed with \`${listedVendoredRoots.get(rootKey)}\``);
          continue;
        }
        listedVendoredRoots.set(rootKey, comp.filename);
        const inDir = [...fullComp.licenseFiles, ...fullComp.noticeFiles]
          .filter((f) => vendoredRoot(f.filename) === dir)
          .map((f) => f.filename.slice(dir.length + 1));
        const nested = vendoredFolders(fullComp)
          .filter((d) => d.startsWith(`${dir}/`))
          .map((d) => d.slice(dir.length + 1));
        const seenVendored = new Set<string>();
        for (const n of findPackageCopyrightNotices(path.join(fullComp.packageDir, dir), inDir, nested)) {
          const key = noticeKey(n.notice);
          if (seenVendored.has(key)) continue;
          seenVendored.add(key);
          lines.push(`  - ${n.notice} (${dir}/${n.file})`);
        }
        bundledOf(fullComp);
        for (const n of vendoredHeaderNoticesCache.get(fullComp)?.get(dir) ?? []) {
          const key = noticeKey(n.notice);
          if (seenVendored.has(key)) continue;
          seenVendored.add(key);
          lines.push(`  - ${n.notice} (${n.file})`);
        }
        continue;
      }
      if (fullComp && ownLicenseFiles(fullComp).length > 0 && hasCopyrightHolderInFiles(fullComp)) {
        // The package's files name its holders, so its files are not scanned:
        // the holders of bundled headers under its own license are listed
        // here, once per package.
        const compKey = comp.instance;
        if (!listedDeclaredHolders.has(compKey)) {
          listedDeclaredHolders.add(compKey);
          // A notice the package's own files already carry is attributed
          // there. Whole notices are compared, as for the sources below: the
          // same holder with other years or another scope is another notice.
          const ownNotices = new Set(fullComp.licenseFiles.filter((f) => !f.vendored).flatMap((f) => noticesOf(f.content)));
          const byNotice = new Map<string, string[]>();
          for (const b of bundledOf(fullComp).filter((x) => x.declared)) {
            for (const n of b.notices.filter((x) => !ownNotices.has(noticeKey(x)))) {
              if (!byNotice.has(n)) byNotice.set(n, []);
              if (!byNotice.get(n)!.includes(b.license)) byNotice.get(n)!.push(b.license);
            }
          }
          for (const [n, licenses] of byNotice) {
            lines.push(`  - ${n} (in a source header under ${licenses.sort(compareStrings).join(', ')})`);
          }
          // The files name a holder, and the sources may name others (an
          // untagged src/lib.rs by a second contributor) or the same holder
          // with other years: each notice is listed once, leaving out only
          // the notices the files carry and those of the bundled headers,
          // listed above or with the bundled code under their own license.
          // Whole notices are compared, so another year is not dropped.
          const listed = new Set([
            ...fullComp.licenseFiles.filter((f) => !f.vendored).flatMap((f) => noticesOf(f.content)),
            ...bundledOf(fullComp).flatMap((b) => b.notices).map(noticeKey),
          ]);
          const excluded = [...fullComp.licenseFiles, ...fullComp.noticeFiles].map((f) => f.filename);
          for (const n of findPackageCopyrightNotices(fullComp.packageDir, excluded, vendoredFolders(fullComp))) {
            const key = noticeKey(n.notice);
            if (listed.has(key)) continue;
            listed.add(key);
            lines.push(`  - ${n.notice} (${n.file})`);
          }
        }
      }
      if (fullComp && ownLicenseFiles(fullComp).length > 0 && !hasCopyrightHolderInFiles(fullComp)) {
        // The files name no holder: the sources' notices, and the notices of
        // the bundled headers under the package's own license (which the
        // bundled section leaves to this entry, a yearless "(c) Holder" the
        // source scan does not read included), each once.
        const excluded = [...fullComp.licenseFiles, ...fullComp.noticeFiles].map((f) => f.filename);
        const seen = new Set<string>();
        const own: string[] = [];
        for (const n of findPackageCopyrightNotices(fullComp.packageDir, excluded, vendoredFolders(fullComp))) {
          const key = noticeKey(n.notice);
          if (seen.has(key)) continue;
          seen.add(key);
          own.push(`  - ${n.notice} (${n.file})`);
        }
        // Listed with each of the package's texts, as its source notices are.
        const byNotice = new Map<string, { notice: string; licenses: string[] }>();
        for (const b of bundledOf(fullComp).filter((x) => x.declared)) {
          for (const n of b.notices) {
            const key = noticeKey(n);
            if (seen.has(key)) continue;
            let entry = byNotice.get(key);
            if (!entry) {
              entry = { notice: n, licenses: [] };
              byNotice.set(key, entry);
            }
            if (!entry.licenses.includes(b.license)) entry.licenses.push(b.license);
          }
        }
        for (const [key, entry] of byNotice) {
          seen.add(key);
          own.push(`  - ${entry.notice} (in a source header under ${entry.licenses.sort(compareStrings).join(', ')})`);
        }
        if (own.length > 0) lines.push(...own);
        else lines.push(`  - ${noOwnNoticeLine(fullComp)}`);
      }
    }
    lines.push('');
    lines.push(makeVerbatimBlock(group.text));
    lines.push('');
    groupIndex++;
  }

  const componentsWithStandardTexts = [...componentsWithoutFiles, ...standardTextTerms.keys()];
  // A package with own license files that name holders ships its copyright
  // notices there: they are reproduced above with those files.
  // The authors listed for a standard text: the manifest's, a reviewed
  // attribution, the SPDX document's supplier, or the holders the package's
  // own license files name.
  const authorsOf = (comp: ComponentInfo) =>
    comp.authors && comp.authors.length > 0
      ? comp.authors.join(', ')
      : (entryOf(fallbackAttributions, `${comp.name}@${comp.version}`)?.author ??
        spdxDocumentAttribution(comp)?.author ??
        (ownFilesNotice(comp) ? 'named in its license files' : undefined));
  const ownFilesNotice = (comp: ComponentInfo) => {
    if (!standardTextTerms.has(comp)) return undefined;
    const files = [...comp.licenseFiles, ...comp.noticeFiles]
      .filter((f) => !f.vendored && hasCopyrightHolderInFiles({ ...comp, licenseFiles: [f], noticeFiles: [] }))
      .map((f) => `\`${f.filename}\``);
    return files.length > 0
      ? `The copyright notices it ships are reproduced above, with its license files (${files.join(', ')})`
      : undefined;
  };

  if (componentsWithStandardTexts.length > 0) {
    const standardLicenses = readStandardLicenses();

    lines.push('---');
    lines.push('');
    lines.push('## Standard License Texts for Dependencies that Need Them');
    lines.push('');
    lines.push('The following dependencies need one or more standard license texts: their manifests declare the');
    lines.push('licenses, and their package files do not include the text of each of them.');
    lines.push('In accordance with licensing requirements, the standard terms of each applicable license are provided below:');
    lines.push(
      'they are the license terms, not a copy of any component\'s license file, and the attribution of each component is listed separately with it. Authors are listed as declared in package manifests or reviewed attributions; copyright notices, where available, reproduce upstream repository declarations.'
    );
    lines.push('');

    // Map each component to its required standard license texts using exact parsed SPDX identifiers
    const licenseToComponents = new Map<string, ComponentInfo[]>();
    const standardLabels = new Map<string, Set<string>>();
    for (const comp of componentsWithStandardTexts) {
      const key = `${comp.name}@${comp.version}`;
      if (!authorsOf(comp)) {
        throw new Error(
          `Component ${key} has no manifest authors and is missing reviewed attribution in PINNED_FALLBACK_ATTRIBUTIONS`
        );
      }

      const ids = extractSpdxLicenseIds(comp.license);
      if (ids.length === 0) {
        throw new Error(
          `Component ${comp.name}@${comp.version} has no extractable license identifier in '${comp.license}'`
        );
      }
      // The choices of the expression, from its parse: a conjunct binds every
      // choice, and a term keeps its exception. Every choice whose texts all
      // exist is reproduced (MIT OR Apache-2.0 gives both); with none, the
      // first missing text of the first choice fails.
      const alternatives = spdxAlternatives(comp.license);
      if (!alternatives) {
        throw new Error(`Component ${key} has a license expression that does not parse: '${comp.license}'`);
      }
      const missingTexts = (terms: string[]) =>
        terms.flatMap((term) => term.split(' WITH ')).filter((id) => !hasEntry(standardLicenses, standardTextId(id)));
      // A package with own files needs only the terms they leave out.
      const mapped = standardTextTerms.get(comp) ?? compatibleChoices(alternatives);
      const reproducible = mapped.filter((terms) => missingTexts(terms).length === 0);
      if (reproducible.length === 0) {
        throw new Error(
          `Component ${comp.name}@${comp.version} requires standard license text for '${missingTexts(mapped[0])[0]}', but no entry exists in ${spdxLicensesFile}`
        );
      }
      const idsToInclude = [...new Set(reproducible.flat())];

      // One section per text: the identifiers that share it (LGPL-2.1-only,
      // LGPL-2.1-or-later) are named together, as each package declares it.
      for (const id of idsToInclude) {
        const key = standardTextKey(id);
        if (!licenseToComponents.has(key)) {
          licenseToComponents.set(key, []);
          standardLabels.set(key, new Set());
        }
        standardLabels.get(key)!.add(id);
        if (!licenseToComponents.get(key)!.includes(comp)) licenseToComponents.get(key)!.push(comp);
      }
    }

    // Sort license keys deterministically
    const sortedLicenseKeys = Array.from(licenseToComponents.keys()).sort(compareStrings);
    for (const licKey of sortedLicenseKeys) {
      const comps = licenseToComponents.get(licKey)!;
      // Sort components within group deterministically
      comps.sort((a, b) => compareStrings(a.name, b.name) || compareStrings(a.version, b.version));

      const standardAnchors: string[] = [];
      for (const comp of comps) {
        const anchorId = `notice-${comp.name.replace(/_/g, '-')}`;
        if (!seenAnchorIds.has(anchorId)) {
          seenAnchorIds.add(anchorId);
          standardAnchors.push(`<a id="${anchorId}"></a>`);
        }
      }
      if (standardAnchors.length > 0) {
        lines.push(standardAnchors.join('\n'));
        lines.push('');
      }
      lines.push(`### Standard License: ${[...standardLabels.get(licKey)!].sort(compareStrings).join(', ')}`);
      lines.push('');
      lines.push('Authors for the following components as listed in package manifests or reviewed attributions:');
      for (const comp of comps) {
        const spdxDoc = spdxDocumentAttribution(comp);
        lines.push(`- \`${comp.name}@${comp.version}\` - SPDX: \`${comp.license}\` (authors: ${authorsOf(comp)})`);

        if (spdxDoc?.notice) {
          lines.push(`  - ${spdxDoc.notice} (${spdxDoc.file})`);
        }
        const ownNotice = ownFilesNotice(comp);
        const excluded = [...comp.licenseFiles, ...comp.noticeFiles].map((f) => f.filename);
        const pkgNotices: string[] = [];
        if (!ownNotice) {
          const seen = new Set<string>();
          for (const n of findPackageCopyrightNotices(comp.packageDir, excluded, vendoredFolders(comp))) {
            const key = noticeKey(n.notice);
            if (seen.has(key)) continue;
            seen.add(key);
            pkgNotices.push(`${n.notice} (${n.file})`);
          }
          const byNotice = new Map<string, { notice: string; licenses: string[] }>();
          for (const b of bundledOf(comp).filter((x) => x.declared)) {
            for (const n of b.notices) {
              const key = noticeKey(n);
              if (seen.has(key)) continue;
              let entry = byNotice.get(key);
              if (!entry) {
                entry = { notice: n, licenses: [] };
                byNotice.set(key, entry);
              }
              if (!entry.licenses.includes(b.license)) entry.licenses.push(b.license);
            }
          }
          for (const [key, entry] of byNotice) {
            seen.add(key);
            pkgNotices.push(`${entry.notice} (in a source header under ${entry.licenses.sort(compareStrings).join(', ')})`);
          }
        }
        if (ownNotice) {
          lines.push(`  - ${ownNotice}`);
        } else if (pkgNotices.length > 0) {
          for (const line of pkgNotices) {
            lines.push(`  - ${line}`);
          }
        } else if (spdxDoc?.notice) {
          // The copyright line of the SPDX document is listed above.
        } else if (comp.noticeFiles.length > 0) {
          lines.push(`  - Notice file shipped: ${comp.noticeFiles.map((f) => f.filename).join(', ')}`);
        } else {
          lines.push(`  - ${noOwnNoticeLine(comp)}`);
        }
      }
      lines.push('');

      // "Apache-2.0 WITH LLVM-exception": the license text, then the exception's.
      const [licenseId, exceptionId] = licKey.split(' WITH ');
      let licText = entryOf(standardLicenses, licenseId) ?? '';
      const hasPlaceholders =
        /Copyright \([cC]\) <(?:year|YEAR)> <(?:copyright holders|COPYRIGHT HOLDERS|author|authors|AUTHOR|AUTHORS)>/i.test(licText) ||
        /<(?:copyright holders|author)>/i.test(licText);
      if (hasPlaceholders) {
        const attributionLines: string[] = [];
        for (const comp of comps) {
          const key = `${comp.name}@${comp.version}`;
          const pinned = entryOf(fallbackAttributions, key);
          if (!pinned) {
            throw new Error(`Component ${key} requires an entry in PINNED_FALLBACK_ATTRIBUTIONS`);
          }
          if (pinned && (!pinned.source || pinned.source.trim().length === 0)) {
            throw new Error(`Component ${key} has no source specified in PINNED_FALLBACK_ATTRIBUTIONS`);
          }
          const author = pinned?.author || ((comp.authors && comp.authors.length > 0) ? comp.authors.join(', ') : 'Unknown Author');
          const holder = pinned?.copyrightHolder || author;

          const excluded = [...comp.licenseFiles, ...comp.noticeFiles].map((f) => f.filename);
          const seenAttr = new Set<string>();
          const pkgNotices: string[] = [];
          for (const n of findPackageCopyrightNotices(comp.packageDir, excluded, vendoredFolders(comp))) {
            const k = noticeKey(n.notice);
            if (seenAttr.has(k)) continue;
            seenAttr.add(k);
            pkgNotices.push(n.notice);
          }
          for (const b of bundledOf(comp).filter((x) => x.declared)) {
            for (const n of b.notices) {
              const k = noticeKey(n);
              if (seenAttr.has(k)) continue;
              seenAttr.add(k);
              pkgNotices.push(n);
            }
          }

          if (pinned?.year) {
            attributionLines.push(`Copyright (c) ${pinned.year} ${holder} (${comp.name})`);
          } else if (pkgNotices.length > 0) {
            for (const n of pkgNotices) {
              attributionLines.push(`${n} (${comp.name})`);
            }
          } else if (comp.noticeFiles.length > 0) {
            attributionLines.push(`Notice file shipped: ${comp.noticeFiles.map((f) => f.filename).join(', ')} (${comp.name})`);
          } else {
            const srcStr = pinned?.source ? ` per ${pinned.source}` : '';
            const noNotice = vendoredFolders(comp).length > 0 ? noOwnNoticeLine(comp) : 'No copyright notice is shipped upstream';
            attributionLines.push(`${noNotice}; authors${srcStr}: ${author} (${comp.name})`);
          }
        }
        // A callback, so a holder is inserted literally: a string replacement
        // would expand a "$&" or "$1" in a holder's name.
        licText = licText.replace(
          /Copyright \([cC]\) <(?:year|YEAR)> <(?:copyright holders|COPYRIGHT HOLDERS|author|authors|AUTHOR|AUTHORS)>/gi,
          () => attributionLines.join('\n')
        );
      }
      // Any placeholder left in the terms, also one the replacement above does
      // not know (a "Copyright (C) <year>" with no author placeholder), fails.
      assertNoTermsPlaceholders(licKey, licText);

      lines.push(makeCodeBlock(exceptionId ? `${licText}\n\n${entryOf(standardLicenses, exceptionId) ?? ''}` : licText));
      lines.push('');
    }
  }

  // Code bundled under a license its package does not declare.
  const bundledComponents = allComponents.filter((c) => c.packageDir);
  if (bundledComponents.length > 0) {
    const standardTexts = readStandardLicenses();
    const byLicense = new Map<string, string[]>();
    const holdersByLicense = new Map<string, string[]>();
    const bundledLabels = new Map<string, Set<string>>();
    const noHolder = 'No copyright line in the header that declares this license';
    const ownTermHeaders: string[] = [];
    for (const comp of bundledComponents) {
      for (const b of bundledOf(comp)) {
        // A header under a declared license is covered by the package's text;
        // its holders are listed with the package, and a header whose terms
        // differ from the standard text and from every license text of the
        // package (its own and the ones shipped beside vendored code) is
        // reproduced below.
        if (b.declared) {
          const standardTerms = licenseTermsOf(entryOf(standardTexts, standardTextId(b.license.split(' WITH ')[0])) ?? '');
          const ownTerms = new Set(comp.licenseFiles.map((f) => licenseTermsOf(f.content)));
          for (const h of b.headers) {
            const terms = licenseTermsOf(h.text);
            if (terms === standardTerms || ownTerms.has(terms)) continue;
            ownTermHeaders.push(
              `- \`${comp.name}@${comp.version}\` (${comp.source}, SPDX: \`${comp.license}\`) ships a header tagged \`${b.license}\` whose permission text differs from it, in ${h.files.map((f) => `\`${f}\``).join(', ')}:`,
              '',
              makeVerbatimBlock(h.text),
              ''
            );
          }
          continue;
        }
        // One section per text, named by every identifier that shares it.
        const key = standardTextKey(b.license);
        if (!byLicense.has(key)) byLicense.set(key, []);
        if (!holdersByLicense.has(key)) holdersByLicense.set(key, []);
        if (!bundledLabels.has(key)) bundledLabels.set(key, new Set());
        bundledLabels.get(key)!.add(b.license);
        holdersByLicense.get(key)!.push(...(b.notices.length > 0 ? b.notices : [noHolder]).map((n) => `${n} (${comp.name})`));
        byLicense.get(key)!.push(
          `- \`${comp.name}@${comp.version}\` (${comp.source}, SPDX: \`${comp.license}\`) bundles code under ${b.license} in ${b.files.map((f) => `\`${f}\``).join(', ')}`,
          ...(b.notices.length > 0 ? b.notices.map((n) => `  - ${n}`) : [`  - ${noHolder}`])
        );
        // A header is reproduced only when its terms differ from the standard text's.
        const standardTerms = licenseTermsOf(entryOf(standardTexts, standardTextId(b.license.split(' WITH ')[0])) ?? '');
        for (const h of b.headers.filter((x) => licenseTermsOf(x.text) !== standardTerms)) {
          byLicense.get(key)!.push('', `  Header with its own terms, as shipped in ${h.files.map((f) => `\`${f}\``).join(', ')}:`, '', makeVerbatimBlock(h.text), '');
        }
      }
    }
    if (byLicense.size > 0) {
      lines.push('## Bundled Code Under Other Licenses');
      lines.push('');
      lines.push('These components bundle code from another project under a license whose text the notices above do not already carry for them: a license they do not declare, or one they declare without shipping its text. The bundled files name that license in their SPDX-License-Identifier header. The standard text is reproduced with the copyright lines of the header, and the header itself when its permission text differs from the standard text.');
      lines.push('');
      for (const licKey of [...byLicense.keys()].sort(compareStrings)) {
        lines.push(`### Bundled Code: ${[...bundledLabels.get(licKey)!].sort(compareStrings).join(', ')}`);
        lines.push('');
        lines.push(...byLicense.get(licKey)!);
        lines.push('');
        // "Apache-2.0 WITH LLVM-exception": the license text, then the exception's.
        // The scan fails on a license or exception without a standard text.
        const [licenseId, exceptionId] = licKey.split(' WITH ');
        // A text with a holder placeholder (BSD) takes the header's copyright lines.
        const text = entryOf(standardTexts, licenseId)!.replace(
          /Copyright \([cC]\) <(?:year|YEAR)> <(?:copyright holders|COPYRIGHT HOLDERS|owner|author|authors)>/g,
          () => holdersByLicense.get(licKey)!.join('\n')
        );
        assertNoTermsPlaceholders(licKey, text);
        lines.push(makeCodeBlock(exceptionId ? `${text}\n\n${entryOf(standardTexts, exceptionId)}` : text));
        lines.push('');
      }
    }
    // A license text inside a source file with no tag of its own (tao's
    // keyboard.rs carries the W3C license and notice under an Apache-2.0
    // tag): reviewed by file and reproduced from its first to its last line.
    const sourceTexts = bundledComponents.flatMap((comp) =>
      sourceTextReviews
        .filter((r) => r.package === comp.name)
        .map((r) => ({ comp, r, text: reviewedSourceText(comp, r) }))
    );
    if (sourceTexts.length > 0) {
      lines.push('## License Texts Inside Source Files');
      lines.push('');
      lines.push('These source files carry the license and notice of material they include, in a comment with no SPDX-License-Identifier of its own. The comment is reproduced as shipped.');
      lines.push('');
      for (const { comp, r, text } of sourceTexts) {
        lines.push(`- \`${comp.name}@${comp.version}\`, \`${r.file}\`: ${r.license}`, '', makeVerbatimBlock(text), '');
      }
    }
    if (ownTermHeaders.length > 0) {
      lines.push('## Source Headers With Their Own Terms');
      lines.push('');
      lines.push('Each of these headers is tagged with a license whose text these notices already reproduce for its component (the license the component declares, or a license text shipped beside the vendored code), but the permission text of the header differs from that text and from the standard one. The tag is quoted as the header states it, and the header is reproduced as shipped.');
      lines.push('');
      lines.push(...ownTermHeaders);
    }
  }

  const output = lines.join('\n') + '\n';
  assertNoGeneratedPlaceholders(output, verbatimBlocks);
  // Every line the notices publish, the attribution lines and the texts
  // reproduced as shipped included, before anything is written.
  const componentIds = [...cargoDeps, ...npmDeps].map((c) => `${c.name}@${c.version}`);
  assertNoCredentialUrls(path.basename(NOTICES_FILE), output, componentIds);
  for (const doc of documents) assertNoCredentialUrls(doc.file, doc.content, componentIds);

  // Exclude fenced code blocks from anchor validation so license texts containing id="..." don't trigger false positives.
  // Match any markdown fenced block starting with 3 or more backticks and ending with a matching-length closing fence.
  const proseOutsideCodeBlocks = output.replace(/(?:^|\n)(`{3,})[^\n]*\n[\s\S]*?\n\1(?:\n|$)/g, '\n');
  const idMatches = Array.from(proseOutsideCodeBlocks.matchAll(/<a id="([^"]+)">/g)).map((m) => m[1]);
  const seenIds = new Set<string>();
  for (const id of idMatches) {
    if (seenIds.has(id)) {
      throw new Error(`Duplicate anchor id="${id}" detected in generated notices`);
    }
    seenIds.add(id);
  }

  return { output, verbatimBlocks, documents };
}

/**
 * The mode of one run: exactly one of --check and --write. Both together
 * (`npm run check:licenses -- --write`) would write a stale file over and
 * report success without checking it, so they are refused, before any
 * dependency is collected.
 */
export function parseMode(args: string[]): 'check' | 'write' {
  const isCheck = args.includes('--check');
  const isWrite = args.includes('--write');
  if (isCheck === isWrite) {
    throw new Error('Usage: gen-third-party-notices.ts [--check | --write] (exactly one of them)');
  }
  return isCheck ? 'check' : 'write';
}

/**
 * Writes the notices through a temporary file in the same directory, renamed
 * over the target only once the write has succeeded: a failed write (a full
 * disk) leaves the previous notices whole and removes the temporary file.
 */
export function writeNoticesFile(
  target: string,
  content: string,
  write: (file: string, data: string) => void = (file, data) => fs.writeFileSync(file, data, 'utf8')
): void {
  const tmp = path.join(path.dirname(target), `.${path.basename(target)}.${process.pid}.tmp`);
  try {
    write(tmp, content);
    fs.renameSync(tmp, target);
  } catch (err) {
    fs.rmSync(tmp, { force: true });
    throw err;
  }
}

export function auditGplCompatibility(
  deps: Pick<ComponentInfo, 'source' | 'name' | 'version' | 'license'>[],
  reportError: (line: string) => void = console.error
): boolean {
  const incompatible = deps.filter((dep) => !isGplCompatible(dep.license));
  if (incompatible.length === 0) return true;
  reportError(`[ERROR] Found ${incompatible.length} components with GPL-incompatible or unparseable licenses:`);
  for (const inc of incompatible) {
    reportError(
      `  - [${inc.source}] ${inc.name}@${inc.version}: declared license failed GPL-3.0 compatibility validation (inspect package manifest locally)`
    );
  }
  return false;
}

/**
 * The --check of the notices and of the standalone pages of the licensing
 * exceptions, against the files under `root`: each must exist and equal the
 * text generated. A drift is reported by file and first differing line, never
 * by the lines themselves (a notice reproduced as shipped is not repeated in
 * a CI log). Returns whether every file is up to date.
 */
export function checkNoticesFiles(
  generated: string,
  documents: { file: string; content: string }[],
  root = ROOT,
  reportError: (line: string) => void = console.error
): boolean {
  const noticesFile = path.join(root, path.basename(NOTICES_FILE));
  for (const doc of documents) {
    const file = path.join(root, doc.file);
    const existing = fs.existsSync(file) ? fs.readFileSync(file, 'utf8').replace(/\r\n/g, '\n') : undefined;
    if (existing !== doc.content) {
      reportError(`ERROR: ${file} is ${existing === undefined ? 'missing' : 'out of date'}.`);
      if (existing !== undefined) {
        reportError(`First difference at line ${firstDifferingLine(existing, doc.content)}.`);
      }
      reportError(`Run 'npm run gen:licenses' to update it.`);
      return false;
    }
  }
  if (!fs.existsSync(noticesFile)) {
    reportError(`ERROR: ${noticesFile} does not exist. Run with --write to generate it.`);
    return false;
  }
  const existing = fs.readFileSync(noticesFile, 'utf8').replace(/\r\n/g, '\n');
  if (existing !== generated) {
    reportError(`ERROR: ${noticesFile} is out of date.`);
    reportError(`First difference at line ${firstDifferingLine(existing, generated)}.`);
    reportError(`Run 'npm run gen:licenses' to update it.`);
    return false;
  }
  return true;
}

function main() {
  let mode: 'check' | 'write';
  try {
    mode = parseMode(process.argv.slice(2));
  } catch (err: any) {
    console.error(err.message);
    process.exit(1);
  }
  const isCheck = mode === 'check';
  const isWrite = mode === 'write';

  const cargoDeps = collectCargoDependencies();
  const npmDeps = collectNpmDependencies();

  // Audit every dependency license against GPL-3.0 compatibility
  if (!auditGplCompatibility([...cargoDeps, ...npmDeps])) {
    process.exit(1);
  }

  const { output: generated, documents } = renderNotices(cargoDeps, npmDeps);

  if (isWrite) {
    writeNoticesFile(NOTICES_FILE, generated);
    for (const doc of documents) writeNoticesFile(path.join(ROOT, doc.file), doc.content);
    console.log(`Successfully written ${cargoDeps.length} Cargo and ${npmDeps.length} npm notices to ${NOTICES_FILE}`);
  } else if (isCheck) {
    if (!checkNoticesFiles(generated, documents)) process.exit(1);
    console.log(`OK: ${NOTICES_FILE} is up to date (${cargoDeps.length} Cargo, ${npmDeps.length} npm).`);
  }
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  main();
}
