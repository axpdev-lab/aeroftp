// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { transformWithOxc } from 'vite';
import { unlockCount, unlocksSettled } from '../utils/unlockCount';
import { isWithinCryptScope } from '../utils/cryptScope';
import app from '../App.tsx?raw';
import overwriteHook from '../hooks/useOverwriteCheck.ts?raw';
import { vi } from 'vitest';
import { isFourSharedProvider, isOAuthProvider, usesProviderApi, type LocalFile, type RemoteFile } from '../types';
import { loadOverwriteDestination } from '../utils/overwriteDestination';
import { FolderTransferFailedError, fileBatchCommand, folderTransferFailure, folderTransferIsComplete, keepsSingleFilePath, splitForFileBatch } from '../utils/fileBatchRouting';
import type { FolderTransferOutcome } from '../utils/fileBatchRouting';
import { asLocalFileEntry, localRowNameClashes, selectedLocalTrees } from '../utils/localSelection';
import { isWindowsLocalPath, isSafeRemoteDownloadName, remoteDownloadTarget } from '../utils/localPath';
import { RECONNECT_ERROR_KINDS, formatTransferErrorReason, getErrorKindI18nKey, redactCredentialParams, sanitizeTransferErrorText } from '../utils/transferErrorClassifier';
import { pushPendingFileEntry, removePendingFileEntry } from '../hooks/useTransferEvents';
import { isCancelledTransferError } from '../utils/transferQueueJournal';
import { isDeletionCancelled } from '../utils/localTrash';
import { QueuedTargetChangedError, type QueuedTarget } from '../utils/queuedTarget';
import { oauthLoginCount, oauthLoginKey } from '../utils/oauthLogins';
import { savedAccountStamp } from '../utils/savedAccountStamps';
import type { PreviewFile } from './DevTools/types';
import { connectionNumberOf, isSameConnection, savedProfileIdOf } from '../utils/liveConnection';
import type { ConnectionParams } from '../types';
import { withTransferRun } from '../utils/transferRun';
import { isTargetChangedRefusal } from '../utils/targetChanged';
import { isServerCopyStoppedError, serverCopySource, takeServerCopyLogOwner } from '../utils/serverCopySource';
import {
  cancelTransfer as cancelTransferRow,
  createFileBatchDispatcher,
  dispatchGuardForGesture,
  rearmedOnUserAction,
  retryAllFailed as retryAllFailedRows,
  updateTransferStatus,
} from './transferQueueActions';
import type { TransferItem } from './TransferQueue';
import { INITIAL_SCANNING_STATE } from './ScanningToast';

/**
 * App's transfer closures, run with the IPC mocked: uploadFile, downloadFile,
 * the two multi-file transfers, the cross-panel drop and the queue's Retry
 * All, from App's own source. The tests that use it check the paths the
 * backend is asked to write and what becomes of each queue row.
 *
 * Not a test file: the tests import it (`*.test.ts` are the tests).
 */

/** App's `const name = ...` up to `endMarker`. */
function closure(name: string, endMarker: string) {
  const start = app.indexOf(`\n  const ${name} =`);
  const end = app.indexOf(endMarker, start + 1);
  if (start < 0 || end < 0) throw new Error(`Missing App closure: ${name}`);
  return app.slice(start, end);
}
/** App's module-level `const name = ...;`, through its closing `;`. */
function topLevel(name: string) {
  const start = app.indexOf(`\nconst ${name} =`);
  const end = app.indexOf(';\n', start + 1);
  if (start < 0 || end < 0) throw new Error(`Missing App constant: ${name}`);
  return app.slice(start, end + 1);
}
// App's own list of the account-key options, read from its source.
// Interactive OAuth logins, as App's counter sees them; a test can add one.
const ACCOUNT_KEY_OPTIONS = new Function(`return ${app.match(/const ACCOUNT_KEY_OPTIONS = (\[[^\]]*\])/)![1]};`)() as string[];

const dropStart = app.indexOf('\n    crossPanelDropRef.current = async (');
const dropEnd = app.indexOf('\n  });', dropStart);
if (dropStart < 0 || dropEnd < 0) throw new Error('Missing App closure: crossPanelDropRef');

const { code } = await transformWithOxc(
  topLevel('throwsTransferError')
  + closure('captureGuiTarget', '\n  const getOverwriteDestination =')
  + closure('getOverwriteDestination', '\n  // Helper: check folder overwrite')
  + closure('liveOverlay', '\n  const connectSavedProfileForResume')
  + closure('downloadFile', '\n  const uploadFile =')
  + closure('uploadFile', '\n  const retryRestoredEntry =')
  + closure('inOpenCryptFolder', '\n\n')
  + closure('withBatchLatch', '\n  const uploadMultipleFiles =')
  + closure('uploadMultipleFiles', '\n  // === Bulk Operations ===')
  + closure('downloadMultipleFiles', '\n  // Wire cross-panel drag & drop callback')
  + app.slice(dropStart, dropEnd)
  + closure('retryAllFailedItems', '\n  // ======== File Clipboard')
  + closure('formatClipboardFileCount', '\n  /**')
  + closure('clipboardCut', '\n  // openDevToolsPreview, openUniversalPreview')
  + '\nreturn { retryAllFailedItems, downloadFile, uploadFile, clipboardCopy, clipboardCut, clipboardPaste, saveDevToolsFile, targetChecks: { snapshotQueuedTarget, prepareGuiTarget, resolveGuiTarget, rearmNativeCancelForRow, boundToQueuedServer, queuedTargetProblem, queuedTargetGuard, failQueuedRestIfRetargeted, fileBatchSessionFlags, runFileBatch, QueuedTargetChangedError } };',
  'drop-on-folder-row.ts',
);
const { code: overwriteCode } = await transformWithOxc(
  overwriteHook.slice(overwriteHook.indexOf('  const checkOverwrite ='), overwriteHook.indexOf('  const resetOverwriteSettings =')),
  'overwrite-check.ts',
);

export const REMOTE = '/remote';
export const INBOX = '/remote/Inbox';
export const LOCAL = '/home/me';
export const SUB = '/home/me/Sub';
export const PANEL2 = '/home/me/other';

export const remote = (name: string, dir = REMOTE, size = 40): RemoteFile =>
  ({ name, path: `${dir}/${name}`, size, modified: null, is_dir: false, permissions: null });
export const local = (name: string, dir = LOCAL, size = 40): LocalFile =>
  ({ name, path: `${dir}/${name}`, size, modified: null, is_dir: false });
export const folder = <T extends LocalFile | RemoteFile>(entry: T): T => ({ ...entry, size: 0, is_dir: true });

type BreakerVerdict = { isFatal: boolean; retryable: boolean; shouldPause: boolean };

/** The part of App's circuit breaker the transfers call. */
export type Breaker = {
  reset: () => void;
  recordSuccess: () => void;
  recordFailure: (error: string) => BreakerVerdict | Promise<BreakerVerdict>;
  stateRef: { current: string };
  pauseReasonRef: { current: unknown };
  tripErrorKindRef: { current: unknown };
  config: { maxRetriesPerFile: number };
  getRetryDelay: (attempt: number) => number;
};

export type Options = {
  /** What each folder holds, as the backend would list it. */
  folders?: Record<string, (LocalFile | RemoteFile)[]>;
  /** Folders whose listing fails. */
  unlistable?: string[];
  /** Folders whose listing fails from that call on (1 = the first). */
  listingFailsFrom?: Record<string, number>;
  policy?: 'skip' | 'overwrite' | 'rename' | 'ask' | 'resume';
  /** What the folder question answers. */
  folderAction?: 'merge_overwrite' | 'skip';
  /** Toast notifications on/off (App's showToastNotifications). */
  toastNotifications?: boolean;
  /** '' is a session without a protocol: the legacy folder commands. */
  protocol?: 'webdav' | 'github' | 'gitlab' | 'opendrive' | 'fourshared' | '';
  /** The error a single-file or folder write answers with, by command and
   *  call number (1 for the first); none means it lands. */
  fail?: (command: string, call: number) => string | undefined;
  /** What a folder write that lands answers, by command and call number:
   *  by default every file landed. */
  folderOutcome?: (command: string, call: number) => Partial<FolderTransferOutcome>;
  /** App's circuit breaker; by default one that never retries. */
  breaker?: Breaker;
  /** An AeroVault overlay session open on the remote panel. */
  vaultOverlay?: boolean;
  /** The folder of an encrypted overlay that is open on the session. */
  openCryptFolder?: string;
  /** The Auto-start setting; off stages the rows for an explicit Start. */
  autoStart?: boolean;
  githubSync?: Record<string, unknown>;
};

export function fixture(options: Options = {}) {
  const folders = options.folders ?? {};
  const listings = new Map<string, number>();
  const listingOf = (path: string) => {
    const call = (listings.get(path) ?? 0) + 1;
    listings.set(path, call);
    if (options.unlistable?.includes(path)) throw new Error(`Listing of ${path} refused`);
    const failsFrom = options.listingFailsFrom?.[path];
    if (failsFrom !== undefined && call >= failsFrom) throw new Error(`Listing of ${path} refused`);
    return folders[path] ?? [];
  };
  const calls: Record<string, number> = {};
  // The backend's cancel state: a hard Stop raises it (cancel_transfer), a
  // reset or a batch command clears it, and a single or folder transfer
  // refuses while it is raised, as the legacy flag and the provider token do.
  const nativeCancel = { current: false };
  const cancelLevelRef = { current: 0 };
  const refusedWhileCancelled = ['provider_upload_file', 'provider_download_file', 'upload_file', 'download_file', 'provider_upload_folder', 'provider_download_folder', 'upload_folder', 'download_folder'];
  const invoke = vi.fn(async (command: string, args?: Record<string, any>) => {
    if (nativeCancel.current && refusedWhileCancelled.includes(command)) throw 'Transfer cancelled by user';
    if (command === 'get_local_files') return listingOf(args!.path);
    if (command === 'provider_list_files') return { files: listingOf(args!.path), current_path: args!.path };
    if (command === 'provider_download_files_batch' || command === 'provider_upload_files_batch') {
      nativeCancel.current = false;
      const entries = args!.params.entries;
      return { completed: entries.length, failed: 0, cancelled: false, succeeded: entries.map((_: unknown, i: number) => i) };
    }
    if (command === 'provider_upload_file' || command === 'provider_download_file' || command === 'upload_file') {
      calls[command] = (calls[command] ?? 0) + 1;
      const error = options.fail?.(command, calls[command]);
      // The backend answers a failed command with its message, a string.
      if (error !== undefined) throw error;
      return undefined;
    }
    if (command === 'reset_cancel_flag') { nativeCancel.current = false; return undefined; }
    if (command === 'cancel_transfer') { nativeCancel.current = true; return undefined; }
    if (['provider_upload_folder', 'provider_download_folder', 'upload_folder', 'download_folder'].includes(command)) {
      calls[command] = (calls[command] ?? 0) + 1;
      const error = options.fail?.(command, calls[command]);
      if (error !== undefined) throw error;
      return { completed: 1, skipped: 0, failed: 0, cancelled: false, message: 'Done', ...options.folderOutcome?.(command, calls[command]) };
    }
    if (command === 'github_check_local_sync') return options.githubSync ?? { is_local_repo: false };
    if (command === 'github_push_local') return { status: 'ok' };
    if (command === 'provider_connection_generation' || command === 'provider_gui_target_epoch') return 7;
    if (command === 'save_remote_file') {
      calls[command] = (calls[command] ?? 0) + 1;
      const error = options.fail?.(command, calls[command]);
      if (error !== undefined) throw error;
      return undefined;
    }
    if (command === 'save_local_file') return undefined;
    if (command === 'github_batch_upload' || command === 'gitlab_batch_upload') return { commit_sha: 'abcdef1234', files_count: args!.files.length };
    if (command === 'opendrive_set_path_privacy' || command === 'fourshared_set_path_privacy') return undefined;
    // A cut's moves and source deletes.
    if (['provider_delete_file', 'delete_remote_file', 'delete_local_file', 'provider_rename', 'rename_remote_file', 'provider_server_copy'].includes(command)) return undefined;
    if (command === 'aerovault_overlay_delete_entries') return args!.entryPaths.length;
    if (command === 'aerovault_overlay_extract_entry') return undefined;
    // The busy hold that brackets every vault file call, and the vault's own copy.
    if (command === 'aerovault_overlay_busy_acquire') return 1;
    if (command === 'aerovault_overlay_busy_release') return 0;
    if (command === 'aerovault_overlay_copy_entry') return undefined;
    // The vault's listing reads the session's current folder: the panel's.
    if (command === 'aerovault_overlay_list') return { files: listingOf(REMOTE), current_path: REMOTE };
    if (command === 'aerovault_overlay_add_file') return `${args!.remoteDir ?? ''}/${args!.remotePlainName}`;
    throw new Error(`Unexpected IPC: ${command}`);
  });

  // Panel 1 shows LOCAL, the remote panel REMOTE; what they list is what the
  // folders hold there.
  const localFiles = (folders[LOCAL] ?? []) as LocalFile[];
  const localFiles2 = (folders[PANEL2] ?? []) as LocalFile[];
  const remoteFiles = (folders[REMOTE] ?? []) as RemoteFile[];
  const panels = {
    local: { id: 'local', files: localFiles, sortedFiles: localFiles, currentPath: LOCAL, selection: new Set<string>(), setSelection: vi.fn() },
    local2: { id: 'local2', files: localFiles2, sortedFiles: localFiles2, currentPath: PANEL2, selection: new Set<string>(), setSelection: vi.fn() },
  };
  const checkOverwrite = vi.fn(new Function('isWindowsLocalPath', 'useCallback', 'localFiles', 'remoteFiles', 'fileExistsAction', 'overwriteApplyToAllRef', 'setOverwriteDialog',
    `${overwriteCode}; return checkOverwrite;`)(isWindowsLocalPath, (fn: unknown) => fn, localFiles, remoteFiles, options.policy ?? 'skip',
      { current: { enabled: false, action: 'overwrite' } }, () => { throw new Error('Unexpected interactive overwrite'); }));
  // The queue keeps its rows as the app does: a settled row changes only
  // through retryItem (updateTransferStatus).
  const queueItemsRef = { current: [] as TransferItem[] };
  const settle = (id: string, status: TransferItem['status'], error?: string) => {
    queueItemsRef.current = updateTransferStatus(queueItemsRef.current, id, status, undefined, error);
  };
  const reopen = (id: string) => {
    queueItemsRef.current = queueItemsRef.current.map(item => (item.id === id ? { ...item, status: 'pending', error: undefined, cancelled: undefined } : item));
  };
  const transferQueue = {
    addItem: vi.fn((..._args: unknown[]) => {
      const id = `q${queueItemsRef.current.length}`;
      const options = _args[4] as { staged?: boolean } | undefined;
      queueItemsRef.current.push({ id, status: options?.staged ? 'staged' : 'pending' } as TransferItem);
      return id;
    }),
    // A row's Start: staged to pending, as the queue's `startStaged`.
    startStaged: vi.fn(reopen),
    startTransfer: vi.fn((id: string) => settle(id, 'transferring')),
    completeTransfer: vi.fn((id: string) => settle(id, 'completed')),
    failTransfer: vi.fn((id: string, error: string) => settle(id, 'error', error)),
    cancelTransfer: vi.fn((id: string, label: string) => {
      queueItemsRef.current = cancelTransferRow(queueItemsRef.current, id, label);
    }),
    retryItem: vi.fn(reopen),
    getItemNow: (id: string) => queueItemsRef.current.find(item => item.id === id),
    // The queue's own filter: a failed row with an action to repeat, not a stopped one.
    retryAllFailed: vi.fn((canRetry: (id: string) => boolean) => {
      const { ids } = retryAllFailedRows(queueItemsRef.current, canRetry);
      ids.forEach(reopen);
      return ids;
    }),
  };
  const row = (id: string) => queueItemsRef.current.find(item => item.id === id);
  const batchCancelledRef = { current: false };
  const stopCountRef = { current: 0 };
  const deleteGesturesRef = { current: [] as string[] };
  const retryCallbacksRef = { current: new Map<string, () => Promise<void>>() };
  const toastError = vi.fn();
  const tMock = vi.fn((key: string, _params?: Record<string, unknown>) => key);
  const showToastNotifications = options.toastNotifications ?? true;
  // One shared Activity Log list, as in App (activityLog.log): notify writes
  // its line here (App.tsx:2722) and humanLog's writers too, so a test can
  // count exactly the error entries a failure produced.
  const activityLogEntries: { id: string; operation: string; status: string; message: string }[] = [];
  let logSeq = 0;
  const logActivity = (operation: string, message: string, status = 'running'): string => {
    const id = `log_${++logSeq}`;
    activityLogEntries.push({ id, operation, status, message });
    return id;
  };
  const updateEntry = vi.fn((id: string, updates: Partial<{ status: string; message: string }>, goneAs?: string) => {
    const entry = activityLogEntries.find(e => e.id === id);
    if (entry) Object.assign(entry, updates);
    else if (goneAs) activityLogEntries.push({ id, operation: goneAs, status: 'success', message: '', ...updates });
  });
  const humanLog = {
    logStart: vi.fn((op: string, params?: Record<string, string>) => logActivity(op, `${op} ${params?.filename ?? ''}`, 'running')),
    logRaw: vi.fn((key: string, type: string, params?: Record<string, unknown>, status: 'running' | 'success' | 'error' = 'running') =>
      logActivity(type, `${key} ${Object.values(params ?? {}).join(' ')}`, status)),
    log: logActivity,
    logError: vi.fn((op: string, params?: Record<string, unknown>, existingId?: string) => {
      const message = `${op}_error ${Object.values(params ?? {}).join(' ')}`;
      if (existingId) { updateEntry(existingId, { status: 'error', message }); return existingId; }
      return logActivity('ERROR', message, 'error');
    }),
    logSuccess: vi.fn(),
    updateEntry,
  };
  // Mirrors App's notify: error/success/info/warning write an Activity Log
  // line, the *ToastOnly ones do not; toasts only when notifications are on.
  const notify = {
    success: vi.fn((title: string, msg?: string) => { logActivity('INFO', msg ? `${title}: ${msg}` : title, 'success'); return null; }),
    error: vi.fn((title: string, msg?: string) => { logActivity('INFO', msg ? `${title}: ${msg}` : title, 'error'); return showToastNotifications ? toastError(title, msg) : null; }),
    errorToastOnly: vi.fn((title: string, msg?: string) => (showToastNotifications ? toastError(title, msg) : null)),
    info: vi.fn((title: string, msg?: string) => { logActivity('INFO', msg ? `${title}: ${msg}` : title, 'success'); return null; }),
    warning: vi.fn((title: string, msg?: string) => { logActivity('INFO', msg ? `${title}: ${msg}` : title, 'success'); return null; }),
    infoToastOnly: vi.fn((_title: string, _msg?: string) => null),
    warningToastOnly: vi.fn((_title: string, _msg?: string) => null),
  };
  const withoutErrorTag = (s: string) => s;
  const checkFolderOverwrite = vi.fn(async (..._args: unknown[]) => ({ action: options.folderAction ?? 'merge_overwrite', applyToAll: false }));
  const refreshLocalPanelForPath = vi.fn(async () => undefined);
  const loadRemoteFiles = vi.fn(async () => null);
  // Panel 1's own loader, which the download called before it reloaded every
  // panel showing the folder written.
  const loadLocalFiles = vi.fn(async () => undefined);
  const crossPanelDropRef = { current: null as null | ((files: { name: string; path: string }[], fromRemote: boolean, targetDir: string | undefined, sourceKey?: string, target?: unknown, stops?: number) => Promise<void>) };
  const protocol = options.protocol ?? 'webdav';
  // The live connection, which a test can switch to another server or
  // account: App's own target checks read it through this proxy.
  const live = { params: { protocol, server: 'a.example', username: 'u', password: 'key-1', savedServerId: 'profile-1' } as ConnectionParams };
  const liveConnectionParams = new Proxy({} as ConnectionParams, {
    get: (_, key) => Reflect.get(live.params, key),
    has: (_, key) => key in live.params,
    ownKeys: () => Reflect.ownKeys(live.params),
    getOwnPropertyDescriptor: (_, key) => {
      const descriptor = Object.getOwnPropertyDescriptor(live.params, key);
      return descriptor && { ...descriptor, configurable: true };
    },
  });
  const requestGitHubBatchCommitMessage = vi.fn(async (..._args: unknown[]) => 'Add files');
  // The AeroVault session in React state, and App's ref of it, which every set
  // updates at once, before the render commits the state.
  const vaultSession: { sessionId: string } | null = options.vaultOverlay ? { sessionId: 'vault-session' } : null;
  const context = {
    // Outside a render a latest-value callback is the function itself.
    useLatestCallback: <T,>(fn: T) => fn, syncCancelPendingRef: { current: null }, syncRunnerPendingRef: { current: null },
    isLiveOnProfile: () => true,
    rawActiveCryptOverlay: () => (options.openCryptFolder === undefined ? null : { vaultId: 'v', prefix: 'aerocrypt_provider' }), activeBoundRemoteScope: options.openCryptFolder ?? null, isWithinCryptScope,
    invoke, checkOverwrite, loadOverwriteDestination, usesProviderApi,
    resetOverwriteSettings: vi.fn(), checkFolderOverwrite,
    isWindowsLocalPath, isSafeRemoteDownloadName, remoteDownloadTarget, splitForFileBatch, selectedLocalTrees, asLocalFileEntry,
    refuseLocalNameClashes: (rows: Pick<LocalFile, 'name' | 'path'>[]) => localRowNameClashes(rows).length > 0,
    getActiveLocalState: (id: 'local' | 'local2' = 'local') => panels[id],
    focusedLocalPanelId: 'local',
    sessions: [{ id: 'A', connectionParams: liveConnectionParams }], activeSessionId: 'A', connectionParams: { protocol },
    liveConnectionParams, aeroVaultOverlaySession: vaultSession, aeroVaultSessionRef: { current: vaultSession }, withOverlayBusyLock: async <T,>(sessionId: string, run: () => Promise<T>) => { await invoke('aerovault_overlay_busy_acquire', { sessionId }); try { return await run(); } finally { await invoke('aerovault_overlay_busy_release', { sessionId }); } }, isConnected: true, isSameConnection, isTargetChangedRefusal, serverCopySource, isServerCopyStoppedError, takeServerCopyLogOwner, sanitizeTransferErrorText, isCryptOverlayActive: () => false, savedProfileIdOf, isOAuthProvider, isFourSharedProvider, connectionNumberOf, ACCOUNT_KEY_OPTIONS, oauthLoginCount, oauthLoginKey, savedAccountStamp,
    currentRemotePath: REMOTE, currentLocalPath: LOCAL, localFiles, localFiles2, sortedLocalFiles: localFiles, sortedLocalFiles2: localFiles2, remoteFiles,
    selectedRemoteFiles: new Set<string>(), setSelectedRemoteFiles: vi.fn(),
    humanLog, pendingFileLogIds: { current: new Map() }, pendingFileTargetPaths: { current: new Map() }, batchCancelledRef, unlockCount, unlocksSettled, stopCountRef, deleteGesturesRef, isDeletionCancelled, cancelLevelRef,
    batchOpInFlightRef: { current: false }, batchGenerationRef: { current: 0 }, transfersInFlightRef: { current: 0 }, batchOperationPendingRef: { current: null }, folderOverwriteApplyToAll: { current: { action: 'merge_overwrite', enabled: false } },
    circuitBreaker: options.breaker ?? {
      reset: vi.fn(), recordSuccess: vi.fn(), recordFailure: () => ({ isFatal: false, retryable: false, shouldPause: false }),
      stateRef: { current: 'closed' }, pauseReasonRef: { current: null }, tripErrorKindRef: { current: null },
      config: { maxRetriesPerFile: 0 }, getRetryDelay: () => 0,
    },
    RECONNECT_ERROR_KINDS, getErrorKindI18nKey, attemptBatchReconnect: vi.fn(), waitForBatchResume: vi.fn(),
    retryCallbacksRef, dispatchGuardForGesture, withTransferGeneration: <T,>(fn: T) => fn, registerTransferCallback: (id: string, cb: () => Promise<void>) => { retryCallbacksRef.current.set(id, cb); }, queueItemsRef, transferQueue, recordQueueDescriptor: vi.fn(), registerFileBatchRows: vi.fn(), holdFileCompletions: () => () => undefined, withTransferRun,
    QueuedTargetChangedError,
    remoteConnectPhaseRef: { current: false as false | 'connect' | 'switch' },
    backendTeardownsRef: { current: 0 }, backendUncertainRef: { current: false }, backendConfirmationsRef: { current: 0 },
    fileBatchCommand, keepsSingleFilePath, folderTransferIsComplete, folderTransferFailure, FolderTransferFailedError,
    isCancelledTransferError, createFileBatchDispatcher, rearmedOnUserAction,
    joinRemotePath: (dir: string, name: string) => `${dir}${dir.endsWith('/') ? '' : '/'}${name}`,
    settings: { autoStartTransfers: options.autoStart ?? true }, fileExistsAction: options.policy ?? 'skip',
    effectiveMaxConcurrentTransfers: 4, retryCount: 1, timeoutSeconds: 30,
    downloadSegments: 0, sftpDownloadPreset: 'balanced', supportsFtpTransferPresets: false,
    buildSftpDownloadPresetPayload: () => ({}), resolveFtpDownloadSegments: () => 0,
    formatBytes: (size: number) => String(size),
    // A mock that answers the key only (as before), so notify assertions on
    // exact arguments keep working; a test can still inspect the params of
    // any t() call through the mock to pin which path a failure line names.
    t: tMock,
    notify, toastError, showToastNotifications, withoutErrorTag,
    formatTransferErrorReason, redactCredentialParams, pushPendingFileEntry, removePendingFileEntry,
    refreshLocalPanelForPath, loadRemoteFiles, loadLocalFiles, crossPanelDropRef, setScanningState: vi.fn(), INITIAL_SCANNING_STATE,
    requestGitHubBatchCommitMessage, setGitHubSyncWarning: vi.fn((warning: { resolve: (action: 'push') => void } | null) => warning?.resolve('push')),
    fileClipboardRef: { current: null as null | { files: ClipboardFiles; isRemote: boolean; sourceDir: string; operation: 'cut' | 'copy' } },
    quitPendingRef: { current: false },
    setHasClipboard: vi.fn(),
    parentDir: (path: string) => path.slice(0, path.lastIndexOf('/')) || '/',
  };
  type ClipboardFiles = { name: string; path: string; is_dir: boolean }[];
  const { retryAllFailedItems, downloadFile, uploadFile, clipboardCopy, clipboardCut, clipboardPaste, saveDevToolsFile, targetChecks } = new Function(...Object.keys(context), code)(...Object.values(context)) as {
    retryAllFailedItems: () => Promise<void>; downloadFile: (...args: any[]) => Promise<boolean>; uploadFile: (...args: any[]) => Promise<boolean>;
    clipboardCopy: (files: ClipboardFiles, isRemote: boolean, sourceDir: string) => void;
    clipboardCut: (files: ClipboardFiles, isRemote: boolean, sourceDir: string) => void;
    clipboardPaste: (targetIsRemote: boolean, targetDir: string) => Promise<void>;
    saveDevToolsFile: (content: string, file: PreviewFile) => Promise<void>;
    /** App's own target checks and file batch, for a test that runs another
     *  App closure over this fixture's live connection. */
    targetChecks: Record<string, unknown> & { snapshotQueuedTarget: () => QueuedTarget };
  };

  /** Where each write lands: the backend path of every single and batch write. */
  const written = () => invoke.mock.calls.flatMap(([command, args]) => {
    if (command === 'provider_upload_files_batch') return args!.params.entries.map((e: any) => e.remote_path);
    if (command === 'github_batch_upload' || command === 'gitlab_batch_upload') return args!.files.map((f: any) => f.remotePath);
    if (command === 'provider_download_files_batch') return args!.params.entries.map((e: any) => e.local_path);
    if (command === 'provider_upload_file' || command === 'provider_upload_folder') return [args!.remotePath];
    if (command === 'provider_download_file' || command === 'provider_download_folder') return [args!.localPath];
    return [];
  });
  const drop = (...args: Parameters<NonNullable<typeof crossPanelDropRef.current>>) => crossPanelDropRef.current!(...args);
  const commits = () => invoke.mock.calls.filter(([command]) => command === 'github_batch_upload').map(([, args]) => args!.files.map((f: any) => f.remotePath));
  /** The user switches to another tab: by default another server, else the
   *  same one with what `change` sets (a port, a bucket, an API key, a profile). */
  /** The user's hard Stop: counted, the batch flag set, the backend's cancel raised. */
  const hardStop = () => {
    stopCountRef.current += 1;
    batchCancelledRef.current = true;
    cancelLevelRef.current = 2;
    nativeCancel.current = true;
  };
  /** The user opens another AeroVault on the same connection: the server and
   *  its epoch stay, the vault session changes. */
  const switchVault = (sessionId = 'vault-session-b') => {
    if (vaultSession) vaultSession.sessionId = sessionId;
    else context.aeroVaultSessionRef.current = { sessionId };
  };
  const switchServer = (change: Partial<ConnectionParams> = { server: 'b.example' }) => {
    live.params = { ...live.params, ...change };
  };
  return { hardStop, nativeCancel, switchVault, aeroVaultSessionRef: context.aeroVaultSessionRef, switchServer, liveConnectionParams, connectPhase: context.remoteConnectPhaseRef, teardowns: context.backendTeardownsRef, uncertain: context.backendUncertainRef, confirmations: context.backendConfirmationsRef, snapshotQueuedTarget: targetChecks.snapshotQueuedTarget, targetChecks, saveDevToolsFile, fileClipboardRef: context.fileClipboardRef, clipboardCopy, clipboardCut, clipboardPaste, downloadFile, uploadFile, drop, invoke, written, commits, panels, setSelectedRemoteFiles: context.setSelectedRemoteFiles, checkOverwrite, checkFolderOverwrite, requestGitHubBatchCommitMessage, setGitHubSyncWarning: context.setGitHubSyncWarning, notify, toastError, t: tMock, humanLog, activityLogEntries, errorLogEntries: () => activityLogEntries.filter(e => e.status === 'error'), pendingFileLogIds: context.pendingFileLogIds, pendingFileTargetPaths: context.pendingFileTargetPaths, transferQueue, row, batchCancelledRef, stopCountRef, deleteGesturesRef, retryCallbacksRef, retryAllFailedItems, refreshLocalPanelForPath, loadRemoteFiles };
}
