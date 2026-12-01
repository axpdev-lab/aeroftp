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

export async function storeStartupTaskState(): Promise<StoreStartupTaskInfo | null> {
  try {
    return await invoke<StoreStartupTaskInfo>('store_startup_task_state');
  } catch {
    return null;
  }
}

/// Returns the resulting state name, or null when the command failed.
export async function storeStartupTaskSet(enabled: boolean): Promise<string | null> {
  try {
    if (enabled) {
      const result = await invoke<StoreStartupTaskInfo>('store_startup_task_enable');
      return result.state;
    }
    await invoke('store_startup_task_disable');
    return 'disabled';
  } catch {
    return null;
  }
}

/// i18n key of the hint shown when the OS refused to enable the task (the API
/// cannot override DisabledByUser / DisabledByPolicy), or null.
export function startupTaskHintKey(state: string | null | undefined): string | null {
  if (state === 'disabledByUser') return 'settings.autostartStoreDisabledByUser';
  if (state === 'disabledByPolicy') return 'settings.autostartStoreDisabledByPolicy';
  return null;
}
