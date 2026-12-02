// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
import { beforeEach, describe, expect, it, vi } from 'vitest';

const core = vi.hoisted(() => ({ invoke: vi.fn() }));
const autostart = vi.hoisted(() => ({
  isEnabled: vi.fn(),
  enable: vi.fn(),
  disable: vi.fn(),
}));
vi.mock('@tauri-apps/api/core', () => core);
vi.mock('@tauri-apps/plugin-autostart', () => autostart);

import {
  isKnownStartupTaskState,
  isMsixInstall,
  readSystemAutostart,
  startupTaskEnabled,
  startupTaskHintKey,
  storeStartupTaskSet,
  writeSystemAutostart,
} from './storeAutostart';

/** Routes the mocked invoke by command name, like the real backend. */
const mockBackend = (probe: unknown, storeCommands: Record<string, unknown> = {}) => {
  core.invoke.mockImplementation(async (cmd: string) => {
    if (cmd === 'portable_info') return probe;
    if (cmd in storeCommands) {
      const v = storeCommands[cmd];
      if (v instanceof Error) throw v;
      return v;
    }
    throw new Error(`unexpected command ${cmd}`);
  });
};

describe('storeAutostart helpers', () => {
  it('detects the msix install format case-insensitively', () => {
    expect(isMsixInstall('msix')).toBe(true);
    expect(isMsixInstall('MSIX')).toBe(true);
    expect(isMsixInstall('msi')).toBe(false);
    expect(isMsixInstall('portable')).toBe(false);
    expect(isMsixInstall(null)).toBe(false);
    expect(isMsixInstall(undefined)).toBe(false);
  });

  it('counts enabled and enabledByPolicy as on', () => {
    expect(startupTaskEnabled('enabled')).toBe(true);
    expect(startupTaskEnabled('enabledByPolicy')).toBe(true);
    expect(startupTaskEnabled('disabled')).toBe(false);
    expect(startupTaskEnabled('disabledByUser')).toBe(false);
    expect(startupTaskEnabled('disabledByPolicy')).toBe(false);
    expect(startupTaskEnabled(null)).toBe(false);
  });

  it('maps only the refusal states to a hint key', () => {
    expect(startupTaskHintKey('disabledByUser')).toBe('settings.autostartStoreDisabledByUser');
    expect(startupTaskHintKey('disabledByPolicy')).toBe('settings.autostartStoreDisabledByPolicy');
    expect(startupTaskHintKey('enabled')).toBeNull();
    expect(startupTaskHintKey('disabled')).toBeNull();
    expect(startupTaskHintKey(null)).toBeNull();
  });
});

describe('storeStartupTaskSet', () => {
  beforeEach(() => {
    core.invoke.mockReset();
  });

  it('returns the resulting state name and throws when the command fails', async () => {
    core.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'store_startup_task_enable') return { taskId: 'AeroFTPStartup', state: 'enabled', canEnable: true };
      if (cmd === 'store_startup_task_disable') return undefined;
      if (cmd === 'store_startup_task_state') return { taskId: 'AeroFTPStartup', state: 'disabled', canEnable: true };
      throw new Error(`unexpected command ${cmd}`);
    });
    await expect(storeStartupTaskSet(true)).resolves.toBe('enabled');
    await expect(storeStartupTaskSet(false)).resolves.toBe('disabled');

    core.invoke.mockRejectedValue(new Error('command unavailable'));
    await expect(storeStartupTaskSet(true)).rejects.toThrow('command unavailable');
  });

  it('reports the real state after disable when a policy keeps the task on', async () => {
    mockBackend({}, {
      store_startup_task_disable: undefined,
      store_startup_task_state: { taskId: 'AeroFTPStartup', state: 'enabledByPolicy', canEnable: false },
    });
    // The OS keeps the task enabled (policy wins, no error): the caller
    // must see "enabled", not a hardcoded "disabled".
    await expect(storeStartupTaskSet(false)).resolves.toBe('enabledByPolicy');
    expect(startupTaskEnabled(await storeStartupTaskSet(false))).toBe(true);
  });

  it('throws when the state re-read after disable fails', async () => {
    mockBackend({}, {
      store_startup_task_disable: undefined,
      store_startup_task_state: new Error('winrt unavailable'),
    });
    await expect(storeStartupTaskSet(false)).rejects.toThrow('store_startup_task_state failed after disable');
  });
});

describe('system autostart backend selection', () => {
  beforeEach(() => {
    core.invoke.mockReset();
    autostart.isEnabled.mockReset().mockResolvedValue(true);
    autostart.enable.mockReset().mockResolvedValue(undefined);
    autostart.disable.mockReset().mockResolvedValue(undefined);
  });

  it('reads the StartupTask state on MSIX without touching the plugin', async () => {
    mockBackend({ is_portable: false, install_format: 'msix' }, {
      store_startup_task_state: { taskId: 'AeroFTPStartup', state: 'enabledByPolicy', canEnable: false },
    });
    await expect(readSystemAutostart()).resolves.toEqual({ enabled: true, storeState: 'enabledByPolicy' });
    expect(autostart.isEnabled).not.toHaveBeenCalled();
  });

  it('never falls back to the plugin on MSIX when the StartupTask read fails', async () => {
    mockBackend({ is_portable: false, install_format: 'MSIX' }, {
      store_startup_task_state: new Error('winrt unavailable'),
    });
    await expect(readSystemAutostart()).resolves.toBeNull();
    expect(autostart.isEnabled).not.toHaveBeenCalled();
  });

  it('uses the plugin on a classic install and returns null on portable', async () => {
    mockBackend({ is_portable: false, install_format: 'msi' });
    await expect(readSystemAutostart()).resolves.toEqual({ enabled: true, storeState: null });
    expect(autostart.isEnabled).toHaveBeenCalledTimes(1);

    mockBackend({ is_portable: true });
    await expect(readSystemAutostart()).resolves.toBeNull();
    expect(autostart.isEnabled).toHaveBeenCalledTimes(1);
  });

  it('writes through the StartupTask commands on MSIX and throws on failure', async () => {
    mockBackend({ is_portable: false, install_format: 'msix' }, {
      store_startup_task_enable: { taskId: 'AeroFTPStartup', state: 'enabled', canEnable: true },
    });
    await expect(writeSystemAutostart(true)).resolves.toBe(true);
    expect(core.invoke).toHaveBeenCalledWith('store_startup_task_enable');
    expect(autostart.enable).not.toHaveBeenCalled();

    mockBackend({ is_portable: false, install_format: 'msix' }, {
      store_startup_task_disable: new Error('access denied'),
    });
    await expect(writeSystemAutostart(false)).rejects.toThrow('access denied');
  });

  it('treats an out-of-range StartupTask state as unavailable, never as disabled', async () => {
    expect(isKnownStartupTaskState('enabled')).toBe(true);
    expect(isKnownStartupTaskState('enabledByPolicy')).toBe(true);
    expect(isKnownStartupTaskState('disabledByUser')).toBe(true);
    expect(isKnownStartupTaskState('unknown')).toBe(false);
    expect(isKnownStartupTaskState('')).toBe(false);
    expect(isKnownStartupTaskState(null)).toBe(false);

    mockBackend({ is_portable: false, install_format: 'msix' }, {
      store_startup_task_state: { taskId: 'AeroFTPStartup', state: 'unknown', canEnable: false },
    });
    await expect(readSystemAutostart()).resolves.toBeNull();

    mockBackend({ is_portable: false, install_format: 'msix' }, {
      store_startup_task_enable: { taskId: 'AeroFTPStartup', state: 'unknown', canEnable: false },
    });
    await expect(writeSystemAutostart(true)).rejects.toThrow('unknown StartupTask state');
  });

  it('writes through the plugin on a classic install and skips portable', async () => {
    mockBackend({ is_portable: false, install_format: 'nsis' });
    await expect(writeSystemAutostart(false)).resolves.toBe(false);
    expect(autostart.disable).toHaveBeenCalledTimes(1);
    expect(autostart.enable).not.toHaveBeenCalled();

    core.invoke.mockClear();
    mockBackend({ is_portable: true });
    await expect(writeSystemAutostart(true)).resolves.toBeNull();
    expect(core.invoke).toHaveBeenCalledTimes(1); // portable_info only
    expect(autostart.enable).not.toHaveBeenCalled();
  });
});
