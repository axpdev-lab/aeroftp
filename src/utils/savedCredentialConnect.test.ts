// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, expect, it } from 'vitest';
import type { ProviderType } from '../types';
import { savedPasswordStaysInRust } from './savedCredentialConnect';

describe('savedPasswordStaysInRust', () => {
  it.each([
    ['s3', undefined],
    ['webdav', undefined],
    ['ftp', undefined],
    ['filen', undefined],
    ['sftp', undefined],
    ['scp', undefined],
  ] as const)('%s stays in Rust', (protocol, providerId) => {
    expect(savedPasswordStaysInRust(protocol as ProviderType, providerId)).toBe(true);
  });

  it.each([
    ['no protocol', undefined, undefined],
    ['an OAuth provider', 'dropbox', undefined],
    ['4shared', 'fourshared', undefined],
    ['GitHub', 'github', undefined],
    ['InfiniCloud', 'webdav', 'infinicloud'],
    ['a Filen Desktop bridge', 'webdav', 'filen-desktop-webdav'],
    ['a Filen Desktop S3 bridge', 's3', 'filen-desktop-s3'],
    ['the MEGAcmd WebDAV bridge', 'webdav', 'megacmd-webdav'],
  ] as const)('%s reads the password in the page', (_name, protocol, providerId) => {
    expect(savedPasswordStaysInRust(protocol as ProviderType | undefined, providerId)).toBe(false);
  });
});

// The DevTools terminal logs in by itself, outside provider_connect: a session
// whose password stayed in Rust has none to give it, so it gets the reference.
it('the SSH terminal is given the saved profile of a session that holds no password', () => {
  const app = readFileSync(resolve(__dirname, '../App.tsx'), 'utf8');
  const login = app.match(/const sshLogin = useMemo\([\s\S]*?\[canOpenSshShell, liveConnectionParams\]\);/)?.[0] ?? '';
  expect(login).toContain('liveConnectionParams.useSavedCredential');
  expect(login).toContain('savedProfileId');
});

// A session tab keeps the params of its connect and logs in with them again
// when it is switched back to: params rebuilt field by field without the flag
// would send an empty password and ask Rust for nothing.
it('every session params literal built from a connect keeps the flag', () => {
  const app = readFileSync(resolve(__dirname, '../App.tsx'), 'utf8');
  const literals = app.match(/: ConnectionParams = \{[^}]*savedServerId: effectiveParams\.savedServerId,[^}]*\}/g) ?? [];
  expect(literals.length).toBeGreaterThan(0);
  for (const literal of literals) {
    expect(literal).toContain('useSavedCredential: effectiveParams.useSavedCredential,');
  }
});
