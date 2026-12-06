// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import { invoke } from '@tauri-apps/api/core';

/**
 * Quit the whole application through the `quit_app` backend command, which
 * runs the shared exit path (Cloud Filter cleanup, mount and vault unmount,
 * `app.exit(0)`) on the main thread. The custom titlebar's File > Quit uses
 * this; the window close button keeps `getCurrentWindow().close()` so
 * close-to-tray still applies to it.
 */
export async function quitApp(): Promise<void> {
  await invoke('quit_app');
}

/** Snapshot of the transfer-activity indicators the quit guard reads. */
export interface TransferActivity {
  activeTransfer: unknown;
  batchPending: unknown;
  inFlight: number;
  queueActive: boolean;
  cloudSyncing?: boolean;
  syncRunning?: boolean;
  /** Internal local drag copy/move in progress (useDragAndDrop). */
  localDragActive?: boolean;
}

/**
 * Whether any transfer is in flight. Quitting then would end the process
 * immediately (exit_app), and an interrupted upload that writes the final
 * remote name can truncate the remote file, so the quit guard refuses and
 * surfaces the queue instead.
 */
export function hasActiveTransfers(a: TransferActivity): boolean {
  return (
    Boolean(a.activeTransfer) ||
    Boolean(a.batchPending) ||
    a.inFlight > 0 ||
    a.queueActive ||
    Boolean(a.cloudSyncing) ||
    Boolean(a.syncRunning) ||
    Boolean(a.localDragActive)
  );
}

/**
 * Whether a key event is the Quit shortcut the app binds itself. macOS keeps
 * an app-global menu, so Cmd+Q arrives natively there and the app must not
 * bind it again; everywhere else (Windows included, where the native menu
 * bar is hidden by default and its accelerator table is not translated) the
 * app binds Ctrl+Q itself. A double fire is harmless: `exit_app` returns
 * early once `EXITING` is set.
 *
 * Text fields keep the keystroke: Ctrl+Q inside an input is not a quit.
 */
export function isQuitShortcut(
  e: Pick<KeyboardEvent, 'key' | 'ctrlKey' | 'metaKey' | 'altKey' | 'target'>,
  platform: string = navigator.platform,
): boolean {
  if (e.altKey || !(e.ctrlKey || e.metaKey)) return false;
  if (e.key.toLowerCase() !== 'q') return false;
  const target = e.target as HTMLElement | null;
  if (
    target &&
    (target.tagName === 'INPUT' || target.tagName === 'TEXTAREA' || target.isContentEditable)
  ) {
    return false;
  }
  return !/mac/i.test(platform);
}
