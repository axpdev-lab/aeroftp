// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { readdirSync, readFileSync } from 'node:fs';
import { relative, resolve } from 'node:path';
import { describe, expect, it } from 'vitest';
import type { ProviderType } from '../types';
import { savedCredentialOf, savedPasswordStaysInRust } from './savedCredentialConnect';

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
  // The session's own target, never the profile's as it is now.
  expect(login).toContain('profileTarget: liveConnectionParams.useSavedCredential ? liveConnectionParams.profileTarget : undefined,');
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
    expect(literal).toContain('profileTarget: effectiveParams.profileTarget,');
  }
});

it('the target of a profile is its saved fields, with nothing filled in', () => {
  const profile = { protocol: 's3' as const, host: '', port: 0, username: 'key', options: { endpoint: 'https://a.example', bucket: 'b' } };
  expect(savedCredentialOf(profile, true)).toEqual({
    useSavedCredential: true,
    profileTarget: { protocol: 's3', providerId: null, host: '', port: 0, username: 'key', endpoint: 'https://a.example' },
  });
  expect(savedCredentialOf(profile, false)).toEqual({ useSavedCredential: false });
});

// Rust refuses a saved password asked for without the profile's target. A new
// caller that sets the flag must land in this list, with its target beside it.
it('every place that asks for a saved password says where its profile points', () => {
  const src = resolve(__dirname, '..');
  const found: string[] = [];
  for (const entry of readdirSync(src, { recursive: true, withFileTypes: true })) {
    if (!entry.isFile() || !/\.tsx?$/.test(entry.name) || /\.test\.tsx?$/.test(entry.name)) continue;
    const path = resolve(entry.parentPath, entry.name);
    const lines = readFileSync(path, 'utf8').split('\n');
    lines.forEach((line, at) => {
      const code = line.replace(/\/\/.*$/, '').trim();
      if (/^(\*|\/\*)/.test(code)) return;
      if (!/\b(useSavedCredential|use_saved_credential)['"]?\s*(:|=(?!=))|\{[^}]*\buseSavedCredential\s*[,}]|savedCredentialOf\(/.test(code)) return;
      const name = `${relative(src, path).replace(/\\/g, '/')}: ${code}`;
      found.push(name);
      const near = lines.slice(at, at + 4).join('\n');
      if (!code.includes('savedCredentialOf(') && !/^\? |^: \{ useSavedCredential: false/.test(code)) {
        expect(near, name).toMatch(/profileTarget|profile_target/);
      }
    });
  }
  expect(found.sort()).toEqual([
    'App.tsx: ...savedCredentialOf(cloudServer, cloudPasswordStaysInRust),',
    'App.tsx: ...savedCredentialOf(profile, passwordStaysInRust),',
    'App.tsx: Object.assign(params, savedCredentialOf(match, true));',
    'App.tsx: profile_target: savedCredentialOf(cloudServer, cloudPasswordStaysInRust).profileTarget ?? null,',
    'App.tsx: use_saved_credential: cloudPasswordStaysInRust,',
    'App.tsx: use_saved_credential: effectiveParams.useSavedCredential === true,',
    'App.tsx: useSavedCredential: effectiveParams.useSavedCredential,',
    'components/DevTools/SSHTerminal.tsx: useSavedCredential: !!connection.savedProfileId,',
    'components/IntroHub/MyServersPanel.tsx: ...savedCredentialOf(server, passwordStaysInRust),',
    "utils/liveConnection.ts: : { password: live.password || '', useSavedCredential: live.useSavedCredential, profileTarget: live.profileTarget }),",
    'utils/savedCredentialConnect.ts: : { useSavedCredential: false };',
    'utils/savedCredentialConnect.ts: ? { useSavedCredential: true, profileTarget: savedProfileTarget(profile) }',
  ].sort());
});
