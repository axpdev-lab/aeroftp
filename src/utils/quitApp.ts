// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import { invoke } from '@tauri-apps/api/core';

/**
 * Phase 1 of explicit quit: quiesce any idle AeroCloud background worker and
 * hold `CloudSyncGuard` without exiting yet, so the frontend can synchronously
 * re-check transfers and unsaved image edits before calling `quitApp()`.
 */
export async function prepareQuitApp(): Promise<void> {
  await invoke('prepare_quit_app');
}

/**
 * Abort a prepared quit when the frontend's post-wait re-check detects work
 * (a transfer, local copy, drag, sync, or unsaved image edit) that started
 * while the backend waited on the AeroCloud worker. Releases `CloudSyncGuard`
 * and restarts background sync when appropriate.
 */
export async function cancelPreparedQuit(): Promise<void> {
  await invoke('cancel_prepared_quit');
}

/**
 * Acknowledge a backend `native-quit-request` (native menu Quit or tray Quit)
 * so the backend yields to the frontend's guarded two-phase `handleQuit` flow
 * (editor lock, dirty checks, `prepare_quit_app`, and `quit_app`).
 */
export async function ackNativeQuitRequest(requestId: number): Promise<boolean> {
  return await invoke<boolean>('ack_native_quit_request', { requestId });
}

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
  /** Count of internal local drag copies/moves in progress (useDragAndDrop). */
  localDragCount?: number;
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
    (a.localDragCount ?? 0) > 0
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
