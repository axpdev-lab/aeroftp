// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it, vi } from 'vitest';
import { transformWithOxc } from 'vite';
import app from '../App.tsx?raw';
import { assertOverlayActivationCurrent, profileOverlayApplyParams } from './profileOverlayUnlock';
import { knownCryptScope, normCryptScope, placeRemotePath, profileOverlayScope, normLandingPath, resolveUsernameTemplate } from './cryptScope';

function block(start: string, end: string): string {
  const a = app.indexOf(start);
  const b = app.indexOf(end, a);
  if (a < 0 || b < 0) throw new Error(`Missing production block: ${start}`);
  return app.slice(a, b);
}

const source = [
  block('function makeConnectToken(): string {', '// Delay before the'),
  block('  const cryptOverlaySentinel = ', '  // #390 smart re-anchor'),
  block('  const smartReanchorOverlay = ', '  // Cheap, side-effect-free probe:'),
  block('  const maybeAutoUnlockProfileOverlay = ', '  // P3.3 (phase 1)'),
].join('\n');

function signal<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => { resolve = done; });
  return { promise, resolve };
}

async function activation(hold?: string, setup?: 'arm-error' | 'arm-error-no-password' | 'no-password' | 'empty-password' | 'generation-error' | 'missing-uuid' | 'uuid-error' | 'cd-error' | 'unlock-error' | 'keyfile-error', heldGeneration?: number) {
  const targetLeft = vi.fn();
  let current = true;
  const reached = signal<void>();
  const released = signal<void>();
  const effects: string[] = [];
  const calls: Array<{ command: string; args?: any }> = [];
  let installedId: string | null = null;
  const kind = hold === 'keyfile' ? 'aerocrypt' : 'rclone-crypt';
  async function stage<T>(name: string, value: T): Promise<T> {
    if (name === hold) { reached.resolve(); await released.promise; }
    return value;
  }
  const context = {
    crypto: setup === 'missing-uuid' ? {} : setup === 'uuid-error' ? { randomUUID: () => { throw new Error('synthetic UUID failure'); } } : crypto,
    // Only `/Crypt` here, which is not under the login folder, on a session
    // with one spelling per path.
    placeOverlayScope: async (scope?: string | null) => scope ?? null,
    placeRemote: async (path: string) => path,
    assertOverlayActivationCurrent, knownCryptScope, normCryptScope, placeRemotePath, profileOverlayScope, normLandingPath, resolveUsernameTemplate, profileOverlayApplyParams,
    loadSavedServerProfiles: () => stage('profiles', [{
      id: 'old_profile', initialPath: '/', username: 'test',
      aeroCryptOverlay: { enabled: true, kind, remoteScope: '/Crypt' },
      hasStoredAeroCryptPassword: setup !== 'no-password' && setup !== 'arm-error-no-password', hasStoredAeroCryptKeyfilePath: true,
    }]),
    invoke: async (command: string, args?: any) => {
      calls.push({ command, args });
      switch (command) {
        case 'provider_connection_generation':
          if (setup === 'generation-error') throw new Error('synthetic generation IPC failure');
          return 42;
        case 'get_credential':
          if (setup === 'empty-password') return '';
          return stage(args.account.includes('keyfile') ? 'keyfile' : args.account.includes('_salt_') ? 'salt' : 'password', 'synthetic-factor');
        case 'provider_arm_crypt_capability':
          if (setup?.startsWith('arm-error')) throw new Error('The connection is busy');
          return stage('arm', 5);
        case 'provider_apply_crypt_overlay':
          // Refused before it gets to the connection: nothing is of this attempt.
          if (setup === 'keyfile-error') throw 'cannot read the file';
          installedId = args.params.activationId ?? 'legacy';
          if (setup === 'unlock-error') throw 'wrong password';
          return stage('apply', { scope: '/Crypt', warning: 'synthetic notice', markerRestored: false });
        case 'provider_clear_crypt_overlay':
          if (args.expectedGeneration === 42 && args.activationId === installedId) { installedId = null; return 7; }
          return null;
        case 'provider_crypt_cwd_in_view': return stage('view', false);
        case 'provider_change_dir':
          if (setup === 'cd-error') throw 'Failed to change directory: 404';
          return stage('cd', undefined);
        default: throw new Error(`Unexpected command: ${command}`);
      }
    },
    overlayRefusalRef: { current: null }, overlayLogIdRef: { current: null as string | null },
    setCryptOverlayOwner: () => effects.push('owner'),
    markSessionOverlayKind: () => effects.push('kind'),
    setOverlayDecrypting: () => effects.push('decrypting'),
    setAeroCryptVaultId: () => effects.push('aero-mirror'),
    setRcloneCryptVaultId: () => effects.push('rclone-mirror'),
    bindSessionCryptOverlay: () => effects.push('binding'),
    humanLog: { logRaw: () => { effects.push('log-start'); return 'log'; }, updateEntry: () => effects.push('log-update') },
    notify: { warning: () => effects.push('notice'), error: () => effects.push('error') },
    logger: { debug: () => effects.push('debug') },
    t: (key: string) => key, overlayWarningTitleKey: () => 'notice',
    isCurrent: () => current, targetLeft,
    // Outside React, a function from useLatestCallback is the function itself.
    useLatestCallback: <F,>(fn: F) => fn,
  };
  const { code } = await transformWithOxc(source, 'overlay-ownership.ts');
  const run: Promise<unknown> = new Function(...Object.keys(context), `return (async () => { ${code}\n return maybeAutoUnlockProfileOverlay('old_profile', isCurrent, ${heldGeneration}, targetLeft); })();`)(...Object.values(context));
  return { targetLeft, logRef: context.overlayLogIdRef, run, calls, effects, reached, released, leave: () => { current = false; }, installed: () => installedId, replace: () => { installedId = 'newer'; } };
}

describe('overlay activation owns every asynchronous boundary', () => {
  it('works on the connection its caller checked, not on the one open when it starts', async () => {
    const op = await activation(undefined, undefined, 41);
    await op.run;
    expect(op.calls.map(c => c.command)).not.toContain('provider_connection_generation');
    expect(op.calls.find(c => c.command === 'provider_arm_crypt_capability')?.args).toEqual({ expectedGeneration: 41, lockedScope: '/Crypt' });
  });
  it.each(['profiles', 'password', 'keyfile', 'arm', 'salt', 'apply', 'view', 'cd'])('does not dispatch or publish old state after a switch during %s', async (hold) => {
    const op = await activation(hold);
    await op.reached.promise;
    const beforeEffects = [...op.effects];
    const beforeCalls = op.calls.length;
    op.leave();
    op.released.resolve();
    await expect(op.run).resolves.toBeNull();
    expect(op.effects).toEqual(beforeEffects.includes('log-start') ? [...beforeEffects, 'log-update'] : beforeEffects);
    const cleanup = op.calls.slice(beforeCalls);
    if (['apply', 'view', 'cd'].includes(hold)) {
      expect(op.installed()).toBeNull();
      expect(cleanup).toHaveLength(1);
      expect(cleanup[0].command).toBe('provider_clear_crypt_overlay');
      expect(cleanup[0].args.expectedGeneration).toBe(42);
    } else expect(cleanup).toEqual([]);
  });

  it.each([
    ['was applied and could not be placed', 'cd-error', 7], ['did not unlock', 'unlock-error', 7], ['was refused before the connection', 'keyfile-error', 5],
  ] as const)('tells its caller the target it left when the overlay %s', async (_, setup, left) => {
    const op = await activation(undefined, setup);
    await expect(op.run).resolves.toBeNull();
    expect(op.installed()).toBeNull();
    expect(op.targetLeft).toHaveBeenLastCalledWith(left);
  });

  it.each(['no-password', 'empty-password'] as const)('closes the folder of an overlay it cannot open (%s), and tells the target', async (setup) => {
    const op = await activation(undefined, setup);
    await expect(op.run).resolves.toBeNull();
    expect(op.calls.filter(c => c.command.startsWith('provider_') && c.command !== 'provider_connection_generation'))
      .toEqual([{ command: 'provider_arm_crypt_capability', args: { expectedGeneration: 42, lockedScope: '/Crypt' } }]);
    expect(op.targetLeft).toHaveBeenCalledExactlyOnceWith(5);
  });

  it.each(['arm-error', 'arm-error-no-password'] as const)('does not pass a folder it could not close for an overlay that stayed locked (%s)', async (setup) => {
    const op = await activation(undefined, setup);
    await expect(op.run).rejects.toThrow('The connection is busy');
    expect(op.calls.map(c => c.command)).not.toContain('provider_apply_crypt_overlay');
  });

  it('does not discard a newer activation on the same connection', async () => {
    const op = await activation('apply');
    await op.reached.promise;
    op.replace();
    op.leave();
    op.released.resolve();
    await expect(op.run).resolves.toBeNull();
    expect(op.installed()).toBe('newer');
    expect(op.targetLeft).toHaveBeenCalledExactlyOnceWith(5);
  });

  it('carries the captured connection generation through every owned mutation', async () => {
    const op = await activation();
    await expect(op.run).resolves.toMatchObject({ prefix: 'rclone_crypt_provider', generation: 42 });
    expect(op.calls.find(c => c.command === 'provider_arm_crypt_capability')?.args).toEqual({ expectedGeneration: 42, lockedScope: '/Crypt' });
    expect(op.calls.find(c => c.command === 'provider_apply_crypt_overlay')?.args.params.expectedGeneration).toBe(42);
    expect(op.calls.find(c => c.command === 'provider_change_dir')?.args).toEqual({ path: '/Crypt', expectedGeneration: 42 });
    expect(op.effects).toContain('binding');
  });
});


describe('overlay opening log ownership', () => {
  it.each(['arm', 'salt', 'apply', 'view', 'cd'])('settles its abandoned running entry after %s', async (hold) => {
    const op = await activation(hold);
    await op.reached.promise;
    expect(op.logRef.current).toBe('log');
    op.leave();
    op.released.resolve();
    await expect(op.run).resolves.toBeNull();
    expect(op.logRef.current).toBeNull();
    expect(op.effects).toContain('log-update');
  });

  it.each(['profiles', 'arm'])('does not settle a newer log when abandoned at %s', async (hold) => {
    const op = await activation(hold);
    await op.reached.promise;
    op.logRef.current = 'newer-log';
    op.leave();
    op.released.resolve();
    await expect(op.run).resolves.toBeNull();
    expect(op.logRef.current).toBe('newer-log');
    expect(op.effects).not.toContain('log-update');
  });
});


describe('overlay activation ownership setup', () => {
  it('handles a generation IPC rejection without arming or publishing the overlay', async () => {
    const op = await activation(undefined, 'generation-error');
    await expect(op.run).rejects.toThrow('synthetic generation IPC failure');
    expect(op.calls.map(call => call.command)).toEqual(['provider_connection_generation']);
    expect(op.effects).toEqual(['debug']);
    expect(op.logRef.current).toBeNull();
  });

  it.each(['missing-uuid', 'uuid-error'] as const)('uses the guarded production token helper when UUID support fails (%s)', async (setup) => {
    const op = await activation(undefined, setup);
    await expect(op.run).resolves.toMatchObject({ prefix: 'rclone_crypt_provider', generation: 42 });
    const identity = op.calls.find(call => call.command === 'provider_apply_crypt_overlay')?.args.params.activationId;
    expect(identity).toMatch(/^conn_[a-z0-9]+$/);
    expect(op.installed()).toBe(identity);
    expect(op.effects).toContain('binding');
  });
});
