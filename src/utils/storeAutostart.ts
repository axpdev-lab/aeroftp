// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
// Autostart for the Microsoft Store (MSIX) build: the manifest declares a
// desktop:StartupTask (TaskId "AeroFTPStartup") and the backend drives it with
// the store_startup_task_* commands. Unpackaged builds keep using
// @tauri-apps/plugin-autostart (HKCU Run key with --autostart).
import { invoke } from '@tauri-apps/api/core';

export interface StoreStartupTaskInfo {
  taskId: string;
  /** disabled | disabledByUser | enabled | disabledByPolicy | enabledByPolicy | unknown */
  state: string;
  canEnable: boolean;
}

export const isMsixInstall = (installFormat: string | null | undefined): boolean =>
  (installFormat || '').toLowerCase() === 'msix';

export const startupTaskEnabled = (state: string | null | undefined): boolean =>
  state === 'enabled' || state === 'enabledByPolicy';

/// The states the backend contract defines. Anything else (an out-of-range
/// enum value reported as "unknown") means the OS answer cannot be trusted:
/// callers must treat it as "state unavailable", never as "disabled".
const KNOWN_STARTUP_TASK_STATES = new Set([
  'disabled',
  'disabledByUser',
  'enabled',
  'disabledByPolicy',
  'enabledByPolicy',
]);

export const isKnownStartupTaskState = (state: string | null | undefined): boolean =>
  state != null && KNOWN_STARTUP_TASK_STATES.has(state);

export async function storeStartupTaskState(): Promise<StoreStartupTaskInfo | null> {
  try {
    return await invoke<StoreStartupTaskInfo>('store_startup_task_state');
  } catch {
    return null;
  }
}

/// Returns the resulting state name. Throws when the command itself failed:
/// a failed write leaves the OS state unknown, and the caller must not read
/// that as "disabled" (it re-reads the state instead).
export async function storeStartupTaskSet(enabled: boolean): Promise<string> {
  if (enabled) {
    const result = await invoke<StoreStartupTaskInfo>('store_startup_task_enable');
    return result.state;
  }
  await invoke('store_startup_task_disable');
  // Disable() does not error when a policy keeps the task on
  // (EnabledByPolicy): report the real state after the call, and fail
  // loudly when even that re-read fails instead of claiming "disabled".
  const info = await storeStartupTaskState();
  if (!info) throw new Error('store_startup_task_state failed after disable');
  return info.state;
}

interface InstallProbe {
  is_portable: boolean;
  install_format?: string;
}

export interface SystemAutostartState {
  enabled: boolean;
  /** Raw StartupTask state name on MSIX (drives the hint), null elsewhere. */
  storeState: string | null;
}

/// Reads the OS-level launch-on-startup state through the backend that owns
/// the current install: the manifest StartupTask on MSIX, the autostart
/// plugin everywhere else. Returns null when the state is unknown (portable
/// install, unreadable command, web preview): callers must leave their
/// current state untouched then, and a packaged build never falls back to
/// the plugin when the StartupTask read fails.
export async function readSystemAutostart(): Promise<SystemAutostartState | null> {
  let probe: InstallProbe;
  try {
    probe = await invoke<InstallProbe>('portable_info');
  } catch {
    return null;
  }
  if (probe.is_portable) return null;
  if (isMsixInstall(probe.install_format)) {
    const info = await storeStartupTaskState();
    // A failed command or an out-of-range enum ("unknown") is "state
    // unavailable", not "disabled": leave the caller's state untouched.
    if (!info || !isKnownStartupTaskState(info.state)) return null;
    return { enabled: startupTaskEnabled(info.state), storeState: info.state };
  }
  try {
    const { isEnabled } = await import('@tauri-apps/plugin-autostart');
    return { enabled: await isEnabled(), storeState: null };
  } catch {
    return null;
  }
}

/// Writes the OS-level launch-on-startup state through the same backend
/// selection as {@link readSystemAutostart}. Returns the resulting enabled
/// flag, or null on a portable install (nothing to write). Throws when the
/// write fails so the caller can report it instead of assuming "disabled".
export async function writeSystemAutostart(enabled: boolean): Promise<boolean | null> {
  const probe = await invoke<InstallProbe>('portable_info');
  if (probe.is_portable) return null;
  if (isMsixInstall(probe.install_format)) {
    const state = await storeStartupTaskSet(enabled);
    // An out-of-range enum after the write means the OS answer is
    // untrustworthy: fail loudly so the caller reports "unavailable"
    // instead of mutating to a wrong state.
    if (!isKnownStartupTaskState(state)) throw new Error(`unknown StartupTask state "${state}"`);
    return startupTaskEnabled(state);
  }
  const { enable, disable } = await import('@tauri-apps/plugin-autostart');
  if (enabled) {
    await enable();
  } else {
    await disable();
  }
  return enabled;
}

/// i18n key of the hint shown when the OS refused to enable the task (the API
/// cannot override DisabledByUser / DisabledByPolicy), or null.
export function startupTaskHintKey(state: string | null | undefined): string | null {
  if (state === 'disabledByUser') return 'settings.autostartStoreDisabledByUser';
  if (state === 'disabledByPolicy') return 'settings.autostartStoreDisabledByPolicy';
  return null;
}
