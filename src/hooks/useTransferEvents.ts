// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { useCallback, useEffect, useRef, useLayoutEffect } from 'react';
import { listen } from '@tauri-apps/api/event';
import { guardedUnlisten } from './useTauriListener';
import { TransferEvent, TransferProgress } from '../types';
import { dispatchTransferToast } from '../components/Transfer/TransferToastContainer';
import { formatTransferErrorReason, redactCredentialParams, sanitizeTransferErrorText } from '../utils/transferErrorClassifier';
import { READ_ONLY_ERROR_PREFIX } from '../utils/aeroShare';
import { createDeferredRefresh } from '../utils/deferredRefresh';
import { rowForFileStart } from '../components/transferQueueActions';
import { emptySpeedProfile, recordProgress, type SpeedProfile } from '../utils/speedProfile';
import { currentTransferRun } from '../utils/transferRun';
import { noteServerCopyLogOwner } from '../utils/serverCopySource';
import { suffixUnder } from '../utils/syncNavigationPath';
import type { TransferToastLane, TransferToastState } from '../components/Transfer';
import type { ActivityLogContextValue } from './useActivityLog';
import type { useHumanizedLog } from './useHumanizedLog';
import { ACCOUNT_GONE, type useTransferQueue } from '../components/TransferQueue';

export const TRANSFER_EVENT_BRIDGE = 'aeroftp-transfer-event';
export const TRANSFER_BATCH_FINISHED_EVENT = 'aeroftp-transfer-batch-finished';

interface NotifyMethods {
  success: (title: string, message?: string) => string | null;
  error: (title: string, message?: string) => string | null;
  /** Toast + Debug panel only, no Activity Log line (for failures whose log
   * line was already written, so the log keeps one entry per failure). */
  errorToastOnly: (title: string, message?: string) => string | null;
  info: (title: string, message?: string) => string | null;
  warning: (title: string, message?: string) => string | null;
}

interface ScanningUpdate {
  active: boolean;
  folderName: string;
  message: string;
  operation: 'delete' | 'download' | 'upload';
}

interface TransferBatchStartedEvent {
  batch_id: string;
  display_name: string;
  direction: 'download' | 'upload';
  total: number;
}

/** Real aggregate byte snapshot emitted by the DAG batch orchestrator
 *  (`transfer_dag_batch.rs` -> `AppHandleSink::emit_batch_progress`) for every
 *  GUI folder/batch transfer. `bytes_transferred` counts the full size of each
 *  COMPLETED file; in-flight partials live in the per-file lanes. Cross-profile
 *  uses a NoopSink, so this never fires for the panel-rendered S2S path. There
 *  is intentionally no id field: only one batch feeds the floating toast at a
 *  time, so the unkeyed snapshot is unambiguous for it. */
export interface BatchProgressSnapshot {
  batch_id: string;
  completed: number;
  skipped: number;
  failed: number;
  active: number;
  total: number;
  bytes_transferred: number;
  bytes_total: number;
}

interface UseTransferEventsOptions {
  t: (key: string, params?: Record<string, string | number>) => string;
  activityLog: ActivityLogContextValue;
  humanLog: ReturnType<typeof useHumanizedLog>;
  transferQueue: ReturnType<typeof useTransferQueue>;
  notify: NotifyMethods;
  /** Toast without the Activity Log mirror: for failures whose log line was
   * already written, so the log keeps one entry per failure. */
  toastErrorOnly?: (title: string, message?: string) => void;
  setActiveTransfer: (transfer: TransferProgress | null) => void;
  loadRemoteFiles: (overrideProtocol?: string) => unknown;
  /** When the last remote listing started (ms since epoch): a finished upload's
   *  refresh stands down if a listing started after it, see deferredRefresh. */
  remoteRefreshStartedAt?: () => number;
  loadLocalFiles: (path: string) => void;
  currentLocalPath: string;
  currentRemotePath: string;
  /** Called when a transfer starts: used to auto-open Activity Log */
  onTransferStart?: () => void;
  /** Called when scanning state changes (folder scan for delete/download/upload) */
  onScanningUpdate?: (update: ScanningUpdate) => void;
  /** Called once per completed transfer so the caller can keep the storage
   *  "used" figure live (item 4a/4b): API-quota providers re-fetch, scan/
   *  manual-cap providers get an incremental byte adjustment instead of a
   *  full recursive rescan. `bytes` is 0 when the size is not a byte count
   *  (folder transfer reporting file counts). */
  onTransferComplete?: (info: { direction: string; bytes: number }) => void;
  /** The connection whose storage is shown, a number that moves on when
   *  another one takes its place. */
  storageConnection?: () => number;
  /** Max concurrent transfers (from speed preset: 1/3/5): controls visible channel slots */
  maxChannels?: number;
  /** Real aggregate byte snapshot for the active folder/batch transfer, so the
   *  Transfer Queue footer bar can climb on real bytes instead of an item-count
   *  wave (folder items enqueue lazily on file_start, so the count denominator
   *  is wrong mid-batch). Fires `null` when no batch is active (footer resets). */
  onBatchProgress?: (snap: BatchProgressSnapshot | null) => void;
}

/** The options of a transfer of an account that is not in the window: its
 *  queue alone. */
const quietOptions = (options: UseTransferEventsOptions): UseTransferEventsOptions => {
  const nothing = () => '';
  const silent = <T extends object>(target: T): T => new Proxy(target, { get: () => nothing });
  return {
    t: options.t,
    transferQueue: options.transferQueue,
    maxChannels: options.maxChannels,
    currentLocalPath: options.currentLocalPath,
    currentRemotePath: options.currentRemotePath,
    // While the account is read again, as after an unlock, the line of a
    // transfer that ends then still gets its outcome. It names nothing new, and
    // the lines go away when another account comes in.
    activityLog: options.transferQueue.rowAccount === undefined
      ? { ...silent(options.activityLog), updateEntry: (id: string, updates: Parameters<ActivityLogContextValue['updateEntry']>[1]) => options.activityLog.updateEntry(id, updates) }
      : silent(options.activityLog),
    humanLog: silent(options.humanLog),
    notify: silent(options.notify),
    setActiveTransfer: nothing,
    loadRemoteFiles: nothing,
    loadLocalFiles: nothing,
  };
};

// `<batchId>-<n>`: the id registerFileBatchRows gives a batch's n-th file.
const isBatchChildId = (key: string, batchId: string): boolean =>
  key.startsWith(`${batchId}-`) && /^\d+$/.test(key.slice(batchId.length + 1));

/** FIFO queue of pending per-file entries, keyed by filename: concurrent
 * transfers of the same name (e.g. a multi-row resume via Promise.all) each
 * push their own entry instead of overwriting each other's. */
export type PendingFileQueue = Map<string, string[]>;

/** Push a pending entry (FIFO tail). */
export const pushPendingFileEntry = (queue: PendingFileQueue, key: string, value: string): void => {
  const q = queue.get(key);
  if (q) q.push(value);
  else queue.set(key, [value]);
};

/** The oldest pending entry for a key, without consuming it. */
export const peekPendingFileEntry = (queue: PendingFileQueue, key: string | undefined): string | undefined =>
  key === undefined ? undefined : queue.get(key)?.[0];

/** Consume the oldest pending entry for a key (FIFO head). */
export const takePendingFileEntry = (queue: PendingFileQueue, key: string | undefined): string | undefined => {
  if (key === undefined) return undefined;
  const q = queue.get(key);
  if (!q) return undefined;
  const value = q.shift();
  if (q.length === 0) queue.delete(key);
  return value;
};

/** Remove one specific entry (equality guard): a cleanup must not cancel a
 * newer entry a concurrent transfer of the same filename pushed after ours. */
export const removePendingFileEntry = (queue: PendingFileQueue, key: string | undefined, value: string): void => {
  if (key === undefined) return;
  const q = queue.get(key);
  if (!q) return;
  const index = q.indexOf(value);
  if (index >= 0) {
    q.splice(index, 1);
    if (q.length === 0) queue.delete(key);
  }
};

/** Head of a map entry that is either a plain value or a FIFO queue. */
const headOf = <T,>(value: T | T[] | undefined): T | undefined =>
  Array.isArray(value) ? value[0] : value;

export function useTransferEvents(options: UseTransferEventsOptions) {
  // Store ALL options in a ref to avoid stale closures AND prevent re-subscribing.
  // The event listener subscribes once ([] deps) and always reads fresh values via ref.
  // This eliminates the micro-gap where events could be lost during re-subscription.
  const optRef = useRef(options);
  useLayoutEffect(() => { optRef.current = options; });
  const remoteRefreshAfterUpload = useRef(createDeferredRefresh(
    () => { if (!followWindowAccount()) optRef.current.loadRemoteFiles(); },
    () => optRef.current.remoteRefreshStartedAt?.() ?? 0,
  ));
  useEffect(() => () => remoteRefreshAfterUpload.current.cancel(), []);

  // Correlation maps between backend transfer IDs and frontend UI elements
  const transferIdToQueueId = useRef<Map<string, string>>(new Map());
  // Transfers whose `start` registered a single file's row under the bare
  // id: only those may be found by it (a folder's or a batch's bare id is
  // the whole folder's or batch's row, never one of its files).
  const singleFileTransferIds = useRef<Set<string>>(new Set());
  // The folder commands and file batches that sent their `start`: an id
  // `<one of them>-<n>` is then one child file's own transfer.
  const startedAggregateIds = useRef<Set<string>>(new Set());
  // Those that ended, the latest 250 past 500: a late progress of one of their
  // children is still refused once the bounded terminal set evicted it.
  const endedAggregateIds = useRef<Set<string>>(new Set());
  const completionHolds = useRef(new Set<string>());
  const transferIdToLogId = useRef<Map<string, string>>(new Map());
  const pendingFileLogIds = useRef<PendingFileQueue>(new Map());
  // Real target path per pending file (set by the caller that knows it, e.g.
  // the journal descriptor on a resume): wins over the current-folder guess.
  const pendingFileTargetPaths = useRef<PendingFileQueue>(new Map());
  // transfer_id -> the pending target bound to that transfer when its `start`
  // consumed it: a terminal handler reuses this binding instead of consuming
  // another same-named transfer's pending entry. Bounded like the maps below.
  const transferIdToBoundTarget = useRef<Map<string, string>>(new Map());
  // aggregate (folder/batch) id -> the remote root its `start` event carried,
  // so a child's remote path in file_error can be mapped onto the parent's
  // bound local destination on downloads. Released with the terminal paths.
  const aggregateRemoteRoots = useRef<Map<string, string>>(new Map());
  // The account each running transfer is for, by its event id: decided once,
  // before its first event shows anything. A folder adds a row for each file as
  // the backend reaches it, also after another account came in: those rows are
  // of the account that started the folder, however many transfers began since.
  const transferAccounts = useRef<Map<string, number | null | undefined>>(new Map());
  // The same for those that ended, for their late events: the latest 250.
  const endedTransferAccounts = useRef<Map<string, number | null | undefined>>(new Map());
  // The account of the log lines that were waiting for their transfer's
  // `start` when another account came in: a start this late is still its own.
  const pendingLogAccounts = useRef<Map<string, number | null | undefined>>(new Map());
  // The account the card, its timers and the deferred refresh are for.
  const cardAccount = useRef(options.transferQueue.rowAccount);
  // While the account is not known: the last one that was, which lists to
  // refresh and which transfers to count in the used space when it comes back.
  const awayFrom = useRef<{
    account: number | null; remote: boolean; local: boolean; completed: { direction: string; bytes: number; on?: number }[];
  } | null>(null);
  const remoteRefreshAskedAt = useRef(0);
  // transfer_id -> logId of the failure line finalized for that transfer when
  // its invoke rejected before its `start` arrived (invoke-reject-before-start
  // race). Keyed by transfer ID so a same-named other transfer cannot
  // overwrite the record; a late `start` of the same transfer adopts the
  // line instead of opening a second one. Bounded.
  const finalizedFileLogIds = useRef<Map<string, string>>(new Map());
  const pendingDeleteLogIds = useRef<Map<string, string>>(new Map());
  const transferIdToDisplayPath = useRef<Map<string, string>>(new Map());
  const detailedDeleteCompletedIds = useRef<Set<string>>(new Set());
  // Track completed transfer IDs to prevent late progress events from re-showing the toast
  const completedTransferIds = useRef<Set<string>>(new Set());
  // Track last known file-level speed for display in folder transfer toast
  const lastFileSpeedRef = useRef<number>(0);
  // Debounce timer for clearing activeTransfer: prevents flicker between consecutive files
  const clearToastTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  // Tracks whether a streaming scan is still discovering directories (don't dismiss toast on file_start)
  const streamingScanActive = useRef(false);
  const activeToastBatchId = useRef<string | null>(null);
  // The running server copy that owns the floating card (#1633), apart from
  // the ordinary transfer state above: a download that starts or ends while
  // the copy runs does not take the card from it.
  const serverCopyCard = useRef<TransferProgress | null>(null);
  // Every running server copy's last card, oldest first: when the copy that
  // owns the card ends, the latest one still running gets it, and its Stop.
  const serverCopyCards = useRef<Map<string, TransferProgress>>(new Map());
  // transfer_id -> what a running server copy's Activity Log entry shows, so
  // a change of its object count updates that entry.
  const serverCopyLogs = useRef<Map<string, { source: string; dest: string; done: number; total: number }>>(new Map());
  const toastRun = useRef<{ transferId: string; run: string } | null>(null);
  const toastSummaryRef = useRef<TransferProgress | null>(null);
  const toastLaneAssignments = useRef<Map<string, number>>(new Map());
  const toastLanesRef = useRef<Map<string, TransferToastLane>>(new Map());
  const toastLaneCleanupTimers = useRef<Map<string, ReturnType<typeof setTimeout>>>(new Map());
  const toastReservedLaneSlots = useRef(0);
  // Speed over the whole toast transfer for the collapsible speed graph
  // (`utils/speedProfile.ts`), and the furthest batch byte count recorded into
  // it: a batch's byte count can dip for a moment between a lane finishing and
  // the snapshot that adds its file to the completed bytes, and the profile
  // reads a backward step as a restart.
  const toastSpeedProfile = useRef<SpeedProfile>(emptySpeedProfile());
  const toastProfileBytes = useRef(0);
  // Latest real aggregate byte totals for the active batch toast, from the
  // `transfer_batch_progress` snapshot. Drives an honest byte-based aggregate
  // ETA (completed-file bytes from here + in-flight lane partials, over the
  // summed current lane speed). Null until the first snapshot arrives.
  const toastBatchBytesRef = useRef<{ total: number; completed: number } | null>(null);

  const resetToastLanes = useCallback(() => {
    toastLaneAssignments.current.clear();
    toastLanesRef.current.clear();
    toastReservedLaneSlots.current = 0;
    for (const timer of toastLaneCleanupTimers.current.values()) clearTimeout(timer);
    toastLaneCleanupTimers.current.clear();
    toastSpeedProfile.current = emptySpeedProfile();
    toastProfileBytes.current = 0;
    toastBatchBytesRef.current = null;
    optRef.current.onBatchProgress?.(null);
  }, []);

  const refreshRemoteSoon = useCallback(() => {
    remoteRefreshAskedAt.current = Date.now();
    remoteRefreshAfterUpload.current.schedule();
  }, []);

  /** When another account is in the window, drop what was shown or scheduled
   *  for the one before: its card, the timers and the refresh. True when it
   *  did, so a timer that fires right then does nothing else. */
  const followWindowAccount = useCallback((): boolean => {
    const now = optRef.current.transferQueue.rowAccount;
    const before = cardAccount.current;
    if (now === before) return false;
    cardAccount.current = now;
    if (now !== undefined) {
      // What started before the account was known is its own, and so is what
      // nobody started before the first account was created.
      for (const accounts of [transferAccounts.current, endedTransferAccounts.current, pendingLogAccounts.current]) {
        for (const [id, account] of accounts) if (account === undefined || account === null) accounts.set(id, now);
      }
    }
    const away = awayFrom.current;
    awayFrom.current = now !== undefined || before === undefined ? null : {
      account: before, local: false, completed: [],
      remote: remoteRefreshAskedAt.current > (optRef.current.remoteRefreshStartedAt?.() ?? 0),
    };
    remoteRefreshAskedAt.current = 0;
    // Back on the same account, or on the first one, which takes over what the
    // window did without any. Another one is owed nothing.
    if (away && (away.account === now || away.account === null)) {
      if (away.remote) refreshRemoteSoon();
      if (away.local) optRef.current.loadLocalFiles(optRef.current.currentLocalPath);
      // Never on the server of another tab opened meanwhile.
      const shown = optRef.current.storageConnection?.();
      for (const { on, ...info } of away.completed) if (on === shown) optRef.current.onTransferComplete?.(info);
    }
    if (before === undefined) return false;
    const waiting = [...pendingFileLogIds.current.values()].flat();
    pendingLogAccounts.current = new Map(waiting.map(logId =>
      [logId, pendingLogAccounts.current.has(logId) ? pendingLogAccounts.current.get(logId) : before]));
    remoteRefreshAfterUpload.current.cancel();
    if (clearToastTimer.current) clearTimeout(clearToastTimer.current);
    clearToastTimer.current = null;
    serverCopyCard.current = null;
    serverCopyCards.current.clear();
    activeToastBatchId.current = null;
    toastSummaryRef.current = null;
    streamingScanActive.current = false;
    lastFileSpeedRef.current = 0;
    resetToastLanes();
    optRef.current.setActiveTransfer(null);
    dispatchTransferToast(null);
    return true;
  }, [refreshRemoteSoon, resetToastLanes]);
  // Also with no event to come: the card must not stay for the next account.
  useLayoutEffect(() => { followWindowAccount(); });

  useEffect(() => {
    // An ordinary transfer's card and active state, held back while a server
    // copy owns the card: its own refs keep running, and the copy's terminal
    // event hands the card back.
    let quiet = false;
    const toastOut = (state: TransferToastState | null) => { if (!quiet) dispatchTransferToast(state); };
    const dispatchToast = (state: TransferToastState | null) => {
      if (!serverCopyCard.current) toastOut(state);
    };
    const setActiveTransferUnlessCopying = (transfer: TransferProgress | null) => {
      if (!serverCopyCard.current) optRef.current.setActiveTransfer(transfer);
    };

    const joinPath = (base: string, name: string): string => {
      if (!base) return name;
      return `${base.replace(/[\\/]$/, '')}/${name}`;
    };

    const resolveTransferDisplayPath = (data: TransferEvent, currentLocalPath: string, currentRemotePath: string): string => {
      if (data.path && data.path.trim().length > 0) return data.path;
      if (!data.filename) return '';
      if (data.direction === 'upload') return joinPath(currentRemotePath, data.filename);
      if (data.direction === 'download') return joinPath(currentLocalPath, data.filename);
      return data.filename;
    };

    const resolveDisplayPath = (data: TransferEvent, currentLocalPath: string, currentRemotePath: string): string => {
      if (data.path && data.path.trim().length > 0) return data.path;
      const base = data.direction === 'remote' ? currentRemotePath : currentLocalPath;
      if (!base || !data.filename) return data.filename;
      return `${base.replace(/\/$/, '')}/${data.filename}`;
    };

    const findTrackedEntry = <T,>(map: Map<string, T | T[]>, transferId: string, path?: string, filename?: string): { key: string; value: T } | null => {
      const exactKey = `${transferId}:${path || filename || ''}`;
      const exactValue = headOf(map.get(exactKey));
      if (exactValue !== undefined) {
        return { key: exactKey, value: exactValue };
      }

      const prefix = `${transferId}:`;
      for (const [key, value] of map.entries()) {
        const head = headOf(value);
        if (head !== undefined && key.startsWith(prefix)) {
          return { key, value: head };
        }
      }

      // A single-file transfer's `start` registers its row under the bare id.
      const bareValue = headOf(singleFileTransferIds.current.has(transferId) ? map.get(transferId) : undefined);
      if (bareValue !== undefined) {
        return { key: transferId, value: bareValue };
      }

      return null;
    };

    /** Consume the found entry: shift a queue's head, delete a plain value. */
    const consumeTrackedEntry = <T,>(map: Map<string, T | T[]>, key: string): void => {
      const value = map.get(key);
      if (value === undefined) return;
      if (Array.isArray(value)) {
        value.shift();
        if (value.length === 0) map.delete(key);
      } else {
        map.delete(key);
      }
    };

    // A transfer that ended: its late progress is ignored. Bounded: past 500,
    // only the latest 250 stay, whatever path ended them (a completed
    // transfer, a skipped file), so skip-heavy batches cannot grow it.
    const markTransferTerminal = (transferId: string) => {
      completedTransferIds.current.add(transferId);
      if (completedTransferIds.current.size > 500) {
        completedTransferIds.current = new Set([...completedTransferIds.current].slice(-250));
      }
      // A terminal transfer releases its bound target: only a running
      // transfer keeps one.
      transferIdToBoundTarget.current.delete(transferId);
      aggregateRemoteRoots.current.delete(transferId);
    };

    const completeQueueRow = (id: string) => {
      if (!completionHolds.current.has(id)) optRef.current.transferQueue.completeTransfer(id);
    };

    const cleanupTrackedTransferEntries = (
      transferId: string,
      markQueueItem?: (queueId: string) => void,
      updatePendingFileLog?: (logId: string) => void,
    ): void => {
      const queueIds = new Set<string>();
      for (const [key, queueId] of transferIdToQueueId.current.entries()) {
        if (key === transferId || key.startsWith(`${transferId}:`)) {
          queueIds.add(queueId);
          transferIdToQueueId.current.delete(key);
        } else if (isBatchChildId(key, transferId)) {
          // A child a batch registered (`<id>-<n>`) and that never started
          // keeps its bare mapping: it ends with the batch. Its row is the
          // batch's command result to settle, not this event's.
          transferIdToQueueId.current.delete(key);
        }
      }
      // The transfer's single-file classification ends with it, and so does
      // that of the children a batch registered (`<id>-<n>`), started or not:
      // otherwise every batch child stays classified for the App's lifetime.
      singleFileTransferIds.current.delete(transferId);
      if (startedAggregateIds.current.delete(transferId)) {
        endedAggregateIds.current.add(transferId);
        if (endedAggregateIds.current.size > 500) {
          endedAggregateIds.current = new Set([...endedAggregateIds.current].slice(-250));
        }
      }
      for (const id of singleFileTransferIds.current) {
        if (id.startsWith(`${transferId}-`)) singleFileTransferIds.current.delete(id);
      }

      if (markQueueItem) {
        for (const queueId of queueIds) {
          markQueueItem(queueId);
        }
      }

      if (updatePendingFileLog) {
        for (const [key, queue] of pendingFileLogIds.current.entries()) {
          if (key.startsWith(`${transferId}:`)) {
            for (const logId of queue) updatePendingFileLog(logId);
            pendingFileLogIds.current.delete(key);
          }
        }
      }
    };

    const isGroupedToastTransfer = (transferId: string): boolean =>
      transferId.includes('folder') || transferId.includes('files');

    /** The account decided for the transfer `transferId`, or for the folder or
     *  batch it is a file of. A legacy folder upload names its files
     *  `ul-<folder id>-<n>`, so the folder's id need not come first. */
    const decidedAccount = (transferId: string): { account: number | null | undefined } | null => {
      const maps = [transferAccounts.current, endedTransferAccounts.current];
      for (const accounts of maps) {
        if (accounts.has(transferId)) return { account: accounts.get(transferId) };
      }
      for (const accounts of maps) {
        for (const [id, account] of accounts) if (transferId.includes(`${id}-`)) return { account };
      }
      return null;
    };

    /** The account the transfer `transferId`, or a file of it, belongs to: the
     *  one in the window when none of its events was seen. */
    const accountOfTransfer = (transferId: string) => {
      const decided = decidedAccount(transferId);
      return decided ? decided.account : optRef.current.transferQueue.rowAccount;
    };

    const keepEndedAccount = (transferId: string, account: number | null | undefined) => {
      const ended = endedTransferAccounts.current;
      ended.delete(transferId);
      ended.set(transferId, account);
      if (ended.size > 250) ended.delete(ended.keys().next().value!);
    };

    /** The queue row that asked for this transfer. Whoever sends a row marks it
     *  transferring first, so such a row with no transfer yet is the one,
     *  whatever account is in the window by now. Any other row with that name is
     *  taken only from the transfer's own account, and never one restored from
     *  an earlier session: that one waits for its Resume. */
    const rowThatAsked = (data: TransferEvent, account: number | null | undefined, decided: boolean) => {
      const { transferQueue } = optRef.current;
      const named = (transferQueue.itemsNow ?? transferQueue.items).filter(item =>
        item.filename === data.filename && item.type === data.direction && (!decided || item.account === account));
      const taken = new Set(transferIdToQueueId.current.values());
      return named.find(item => item.status === 'transferring' && !taken.has(item.id))
        ?? named.find(item => item.account === account
          && (item.status === 'transferring' || (item.status === 'pending' && !item.restored)));
    };

    /** Decide whose transfer this event is about, once, before the event shows
     *  anything, and find the row of a `start`. */
    const settleOwner = (data: TransferEvent) => {
      const { event_type, transfer_id } = data;
      const decided = decidedAccount(transfer_id);
      const starts = event_type === 'start' || event_type === 'delete_start';
      if (decided && event_type !== 'start') return undefined;
      // The log line its sender opened says who sent it, with a row or without:
      // the account in the window, unless the line was there before the switch.
      const { rowAccount } = optRef.current.transferQueue;
      const logId = peekPendingFileEntry(pendingFileLogIds.current, data.filename);
      const sender = decided ?? (logId === undefined ? null
        : { account: pendingLogAccounts.current.has(logId) ? pendingLogAccounts.current.get(logId) : rowAccount });
      const account = sender ? sender.account : rowAccount;
      const row = rowThatAsked(data, account, sender !== null);
      if (!decided) {
        const owner = row ? row.account : account;
        // A file whose folder or batch was never seen has no end of its own to
        // wait for: it goes with the ones kept in a limited number.
        if (starts) transferAccounts.current.set(transfer_id, owner);
        else keepEndedAccount(transfer_id, owner);
      }
      return event_type === 'start' ? row : undefined;
    };

    /** The transfer ended: from now on its account is kept for late events. */
    const retireOwner = ({ event_type, transfer_id }: TransferEvent) => {
      const ends = ['complete', 'error', 'cancelled', 'delete_complete', 'delete_cancelled', 'delete_error'].includes(event_type)
        || (event_type === 'file_skip' && !isGroupedToastTransfer(transfer_id));
      if (!ends && !endedTransferAccounts.current.has(transfer_id)) return;
      const accounts = transferAccounts.current.has(transfer_id) ? transferAccounts.current : endedTransferAccounts.current;
      if (!accounts.has(transfer_id)) return;
      const account = accounts.get(transfer_id);
      transferAccounts.current.delete(transfer_id);
      keepEndedAccount(transfer_id, account);
    };

    const tryResolveToastBatchId = (transferId: string): string | null => {
      const batchId = activeToastBatchId.current;
      if (!batchId) return null;
      if (!isGroupedToastTransfer(batchId)) return null;
      if (transferId === batchId) return batchId;
      if (transferId.startsWith(`${batchId}-`)) return batchId;
      return null;
    };

    const nextToastLaneIndex = (): number => {
      const maxCh = optRef.current.maxChannels ?? 5;
      const used = new Set(toastLaneAssignments.current.values());
      for (let index = 0; index < maxCh; index++) {
        if (!used.has(index)) return index;
      }
      return toastLaneAssignments.current.size;
    };

    /** Evict the oldest completed lane to free its slot for a new file_start */
    const evictOldestCompletedLane = (): void => {
      let oldestId: string | null = null;
      let oldestIdx = Infinity;
      for (const [id, lane] of toastLanesRef.current) {
        if (lane.state === 'completed' || lane.state === 'error') {
          const idx = toastLaneAssignments.current.get(id) ?? Infinity;
          if (idx < oldestIdx) {
            oldestIdx = idx;
            oldestId = id;
          }
        }
      }
      if (oldestId) {
        clearLaneCleanupTimer(oldestId);
        toastLanesRef.current.delete(oldestId);
        toastLaneAssignments.current.delete(oldestId);
      }
    };

    const emitToastState = () => {
      if (!toastSummaryRef.current) {
        dispatchToast(null);
        return;
      }

      const lanes = Array.from(toastLanesRef.current.values())
        .sort((a, b) => (toastLaneAssignments.current.get(a.id) ?? 0) - (toastLaneAssignments.current.get(b.id) ?? 0));

      // Read once per transfer: its last events can arrive after its run ended.
      const transferId = toastSummaryRef.current.transfer_id;
      if (toastRun.current?.transferId !== transferId) {
        toastRun.current = { transferId, run: currentTransferRun() ?? transferId };
      }
      const toastState: TransferToastState = {
        summary: toastSummaryRef.current,
        run: toastRun.current.run,
        lanes,
        reservedLaneSlots: toastReservedLaneSlots.current,
        maxChannels: optRef.current.maxChannels,
        speedProfile: toastSpeedProfile.current,
      };
      dispatchToast(toastState);
    };

    /** Record one point of the toast transfer on the speed graph. `total` 0
     *  (size unknown) keeps the speed as a recent sample instead. */
    const recordToastProgress = (transferred: number, total: number, speedBps: number) => {
      toastSpeedProfile.current = recordProgress(toastSpeedProfile.current, {
        transferred,
        total,
        speedBps,
        at: performance.now(),
      });
    };

    /** The batch toast's aggregate speed and ETA, from the lanes and the byte
     *  snapshot, recorded on the speed graph. Runs on the folder-level progress
     *  event AND on every lane update: the folder event fires only when a file
     *  finishes, so on a batch of large files the aggregate speed used to stand
     *  still for as long as a file took. */
    const refreshBatchSummary = (base: TransferProgress) => {
      // Aggregate speed from active lanes (more reliable than single-file lastFileSpeedRef)
      let aggregatedSpeed = lastFileSpeedRef.current;
      let inFlightBytes = 0;
      if (toastLanesRef.current.size > 0) {
        let laneSpeedSum = 0;
        for (const lane of toastLanesRef.current.values()) {
          if (lane.state === 'active' || !lane.state) {
            laneSpeedSum += lane.speed_bps;
            inFlightBytes += lane.transferred;
          }
        }
        if (laneSpeedSum > 0) aggregatedSpeed = laneSpeedSum;
      }
      // Honest byte-based aggregate ETA: real remaining bytes
      // (total - completed-file bytes - in-flight lane partials) over the
      // summed lane speed. Each lane's speed_bps is the rate over the last
      // 3 s (SpeedMeter, transfer_speed.rs), not the average since the
      // file started, so the ETA follows a change of pace. Falls back to
      // the backend value (0) until the first batch-bytes snapshot and a
      // non-zero speed.
      let aggregatedEta = base.eta_seconds;
      const batchBytes = toastBatchBytesRef.current;
      if (batchBytes && batchBytes.total > 0 && aggregatedSpeed > 0) {
        const remaining = Math.max(0, batchBytes.total - batchBytes.completed - inFlightBytes);
        aggregatedEta = Math.round(remaining / aggregatedSpeed);
      }
      toastSummaryRef.current = { ...base, speed_bps: aggregatedSpeed, eta_seconds: aggregatedEta };
      if (batchBytes && batchBytes.total > 0) {
        // Only the batch count is held at its furthest value: a single file's
        // count going back is a new transfer, which the profile must restart on.
        toastProfileBytes.current = Math.max(toastProfileBytes.current, batchBytes.completed + inFlightBytes);
        recordToastProgress(toastProfileBytes.current, batchBytes.total, aggregatedSpeed);
      } else {
        recordToastProgress(0, 0, aggregatedSpeed);
      }
    };

    const clearLaneCleanupTimer = (laneId: string) => {
      const timer = toastLaneCleanupTimers.current.get(laneId);
      if (timer) {
        clearTimeout(timer);
        toastLaneCleanupTimers.current.delete(laneId);
      }
    };

    /** The transfer of the card ended: no card, nothing of it kept. */
    const endToast = () => {
      setActiveTransferUnlessCopying(null);
      dispatchToast(null);
      activeToastBatchId.current = null;
      toastSummaryRef.current = null;
      resetToastLanes();
    };

    const scheduleLaneCleanup = (laneId: string) => {
      clearLaneCleanupTimer(laneId);
      const timer = setTimeout(() => {
        if (followWindowAccount()) return;
        toastLanesRef.current.delete(laneId);
        toastLaneAssignments.current.delete(laneId);
        toastLaneCleanupTimers.current.delete(laneId);
        emitToastState();
      }, 600);
      toastLaneCleanupTimers.current.set(laneId, timer);
    };

    const unlistenBatchStarted = listen<TransferBatchStartedEvent>('transfer_batch_started', (event) => {
      const data = event.payload;
      if (!data?.batch_id || !data.batch_id.includes('files')) {
        return;
      }
      followWindowAccount();
      if (accountOfTransfer(data.batch_id) !== optRef.current.transferQueue.rowAccount) return;
      if (clearToastTimer.current) {
        clearTimeout(clearToastTimer.current);
        clearToastTimer.current = null;
      }
      activeToastBatchId.current = data.batch_id;
      const batchSummary: TransferProgress = {
        transfer_id: data.batch_id,
        filename: data.display_name,
        transferred: 0,
        total: data.total,
        percentage: 0,
        speed_bps: 0,
        eta_seconds: 0,
        direction: data.direction,
        total_files: data.total,
        path: transferIdToDisplayPath.current.get(data.batch_id),
      };
      toastSummaryRef.current = batchSummary;
      resetToastLanes();
      optRef.current.onTransferStart?.();
      setActiveTransferUnlessCopying(batchSummary);
      dispatchToast({ summary: batchSummary });
    });

    // Real aggregate bytes for the active folder/batch toast. Stored unkeyed
    // (one batch feeds the toast at a time); used to compute the byte-based
    // aggregate ETA. Cross-profile uses a NoopSink so this never fires for it.
    const unlistenBatchProgress = listen<BatchProgressSnapshot>('transfer_batch_progress', (event) => {
      const snap = event.payload;
      followWindowAccount();
      if (!snap || !activeToastBatchId.current) return;
      // Reject a snapshot from a different (e.g. concurrent or just-finished)
      // batch: the event is unkeyed at the channel level, so correlate on the
      // batch_id the backend now stamps onto it.
      if (snap.batch_id && snap.batch_id !== activeToastBatchId.current) return;
      if (snap.batch_id && accountOfTransfer(snap.batch_id) !== optRef.current.transferQueue.rowAccount) return;
      // Only meaningful while an aggregate (folder/batch) toast is showing.
      if (!toastSummaryRef.current?.total_files) return;
      toastBatchBytesRef.current = { total: snap.bytes_total, completed: snap.bytes_transferred };
      optRef.current.onBatchProgress?.(snap);
    });

    // A transfer that goes on after another account came in still keeps its
    // rows up to date, and tells the window nothing: no log line, card, notice
    // or refresh names a file of the previous account.
    const unlisten = listen<TransferEvent>('transfer_event', (event) => {
      followWindowAccount();
      const live = optRef.current;
      const row = settleOwner(event.payload);
      const owner = accountOfTransfer(event.payload.transfer_id);
      quiet = owner !== live.transferQueue.rowAccount;
      if (quiet) optRef.current = quietOptions(live);
      const away = awayFrom.current;
      if (quiet && away && away.account === owner) {
        optRef.current.loadRemoteFiles = () => { away.remote = true; };
        optRef.current.loadLocalFiles = () => { away.local = true; };
        optRef.current.onTransferComplete = info => { away.completed.push({ ...info, on: live.storageConnection?.() }); };
      }
      try {
        onTransferEvent(event, row);
      } finally {
        optRef.current = live;
        quiet = false;
        retireOwner(event.payload);
      }
    });
    const onTransferEvent = (event: { payload: TransferEvent }, queueItem: ReturnType<typeof settleOwner>) => {
      const { t, activityLog, humanLog, transferQueue, notify } = optRef.current;
      const setActiveTransfer = setActiveTransferUnlessCopying;
      const data = event.payload;
      // The Debug panel lists the file, and a sync run counts it: both are the window's.
      if (!quiet) window.dispatchEvent(new CustomEvent<TransferEvent>(TRANSFER_EVENT_BRIDGE, { detail: data }));

      // Cross-profile transfers render progress *inside* CrossProfilePanel.
      // Log to Activity Log (the user wants traceability), but skip the floating
      // toast and the auto-opened queue: those compete with the panel's own UI.
      if (data.direction === 'cross-profile') {
        if (data.event_type === 'start') {
          const src = data.message?.split(' -> ')[0] || '';
          const dst = data.message?.split(' -> ')[1] || '';
          const logId = humanLog.logRaw(
            'activity.crossprofile_start',
            'INFO',
            { count: data.filename, source: src, dest: dst },
            'running',
          );
          transferIdToLogId.current.set(data.transfer_id, logId);
        } else if (data.event_type === 'file_complete' && data.progress) {
          humanLog.logRaw(
            'activity.crossprofile_file_success',
            'UPLOAD',
            { filename: data.filename, index: data.progress.transferred, total: data.progress.total },
            'success',
          );
        } else if (data.event_type === 'file_error') {
          humanLog.logRaw(
            'activity.crossprofile_file_error',
            'ERROR',
            { filename: data.filename, error: data.message || '' },
            'error',
          );
        } else if (data.event_type === 'complete' || data.event_type === 'cancelled' || data.event_type === 'error') {
          const logId = transferIdToLogId.current.get(data.transfer_id);
          if (logId) {
            // A finished batch can still contain failed files: the backend's
            // terminal tally counts only transferred and skipped files.
            const hasFailedFiles = data.progress && data.progress.transferred < data.progress.total;
            activityLog.updateEntry(logId, {
              status: data.event_type === 'complete' && !hasFailedFiles ? 'success' : 'error',
              message: data.message || '',
            });
            transferIdToLogId.current.delete(data.transfer_id);
          }
          transferIdToBoundTarget.current.delete(data.transfer_id);
        }
        return;
      }

      // A server-side copy (#1633) shows the floating card: objects copied of
      // objects planned when the provider walks them (S3 folders), otherwise
      // an indeterminate card from start to end. A progress of total 0 means
      // the count was withdrawn (the copy went on through this computer).
      // The card stays the copy's until its terminal event: another
      // transfer's events update their own state but do not take the card.
      if (data.direction === 'server-copy') {
        const showCard = (summary: TransferProgress) => {
          if (quiet) return;
          serverCopyCard.current = summary;
          serverCopyCards.current.set(summary.transfer_id, summary);
          optRef.current.setActiveTransfer(summary);
          toastOut({ summary });
        };
        if (data.event_type === 'start') {
          // From here the copy's own events write and close its Activity Log
          // entry: the paste reports the outcome as a toast only. A start that
          // arrives after the paste reported the end opens nothing.
          if (!noteServerCopyLogOwner(data.transfer_id)) return;
          optRef.current.onTransferStart?.();
          // The backend sends `<from> -> <to>` with `path` = `<from>`: the
          // destination is what follows that exact prefix, so a " -> " inside
          // either name stays part of the name.
          const from = data.path || data.filename;
          const prefix = `${from} -> `;
          const to = data.message?.startsWith(prefix) ? data.message.slice(prefix.length) : '';
          // As every writer of the Activity Log does: a name can hold a
          // signed URL's credential parameters.
          const source = redactCredentialParams(from);
          const dest = redactCredentialParams(to);
          const logId = humanLog.logRaw(
            'activity.servercopy_start',
            'INFO',
            { source, dest },
            'running',
          );
          transferIdToLogId.current.set(data.transfer_id, logId);
          serverCopyLogs.current.set(data.transfer_id, { source, dest, done: 0, total: 0 });
          showCard({
            transfer_id: data.transfer_id,
            filename: data.filename,
            transferred: 0,
            total: 0,
            percentage: 0,
            speed_bps: 0,
            eta_seconds: 0,
            direction: 'server-copy',
            path: data.path || data.filename,
          });
        } else if (data.event_type === 'progress' && data.progress) {
          // Each running copy's entry carries its own count, whichever copy
          // owns the card: two pastes can run at once. A copy with no live
          // entry has already ended (or never started), so its late progress
          // changes neither its closed entry nor the card.
          const logId = transferIdToLogId.current.get(data.transfer_id);
          const entry = serverCopyLogs.current.get(data.transfer_id);
          if (!logId || !entry) return;
          const counted = (data.progress.total_files ?? 0) > 0;
          // The entry loses its count when the count is withdrawn.
          const done = counted ? data.progress.transferred : 0;
          const total = counted ? (data.progress.total_files ?? 0) : 0;
          if (entry.done !== done || entry.total !== total) {
            entry.done = done;
            entry.total = total;
            activityLog.updateEntry(logId, {
              message: total > 0
                ? t('activity.servercopy_progress', { source: entry.source, dest: entry.dest, done, total })
                : t('activity.servercopy_start', { source: entry.source, dest: entry.dest }),
            });
          }
          const summary: TransferProgress = {
            ...data.progress,
            direction: 'server-copy',
            total_files: counted ? data.progress.total_files : undefined,
            transferred: counted ? data.progress.transferred : 0,
            total: counted ? data.progress.total : 0,
            percentage: counted ? data.progress.percentage : 0,
            path: serverCopyCards.current.get(data.transfer_id)?.path || data.progress.path || data.path,
          };
          // Only the copy that owns the card updates it; the others keep
          // their count for when they get it back. No copy owns it when the
          // account of this one left the window and came back.
          if (!serverCopyCard.current || serverCopyCard.current.transfer_id === data.transfer_id) showCard(summary);
          else if (!quiet) serverCopyCards.current.set(data.transfer_id, summary);
        } else if (data.event_type === 'complete' || data.event_type === 'cancelled' || data.event_type === 'error') {
          const logId = transferIdToLogId.current.get(data.transfer_id);
          if (logId) {
            // The outcome replaces the text of the running entry, so it says
            // which copy it is. The message of a stop names both paths itself.
            const entry = serverCopyLogs.current.get(data.transfer_id);
            const outcome = sanitizeTransferErrorText(data.message || '');
            const named = entry && data.event_type !== 'cancelled';
            activityLog.updateEntry(logId, {
              // A Stop the user asked for is not a failure.
              status: data.event_type === 'complete' ? 'success' : data.event_type,
              message: named ? `${entry.source} -> ${entry.dest}: ${outcome}` : outcome,
              // The paste leaves the outcome to this entry: cleared or evicted
              // meanwhile, it is written anew.
            }, 'INFO');
            transferIdToLogId.current.delete(data.transfer_id);
          }
          serverCopyLogs.current.delete(data.transfer_id);
          serverCopyCards.current.delete(data.transfer_id);
          if (serverCopyCard.current?.transfer_id === data.transfer_id) {
            serverCopyCard.current = null;
            const running = [...serverCopyCards.current.values()].pop();
            if (running) {
              showCard(running);
              return;
            }
            // An ordinary transfer that is still running gets the card back.
            if (toastSummaryRef.current) {
              optRef.current.setActiveTransfer(toastSummaryRef.current);
              emitToastState();
            } else {
              optRef.current.setActiveTransfer(null);
              toastOut(null);
            }
          }
        }
        return;
      }

      // ========== TRANSFER EVENTS (download/upload) ==========
      if (data.event_type === 'start') {
        // Auto-open activity log on transfer start
        optRef.current.onTransferStart?.();
        // Late progress of this id counts again.
        completedTransferIds.current.delete(data.transfer_id);
        // Resolve a late `start` of a transfer whose failure was already
        // finalized (the invoke rejected first) BEFORE consuming any pending
        // registration: another same-named transfer's target and log entries
        // stay in their queues for its own `start`.
        const finalized = finalizedFileLogIds.current.get(data.transfer_id);
        const adoptFinalized = finalized !== undefined;
        const knownTarget = adoptFinalized ? undefined : peekPendingFileEntry(pendingFileTargetPaths.current, data.filename);
        // The real target the caller registered wins over the event's own
        // path and over a path rebuilt from the current folder: on a folder
        // download the backend's `start.path` is the remote source, not the
        // local destination written to, and a resume/retry started while the
        // panel shows another folder would guess wrong.
        const displayName = knownTarget ?? ((data.path && data.path.trim().length > 0)
          ? data.path
          : resolveTransferDisplayPath(data, optRef.current.currentLocalPath, optRef.current.currentRemotePath));
        transferIdToDisplayPath.current.set(data.transfer_id, displayName);
        if (knownTarget !== undefined) {
          takePendingFileEntry(pendingFileTargetPaths.current, data.filename);
          // Bind the consumed target to this transfer: a later terminal event
          // of another same-named transfer must not consume the next entry.
          transferIdToBoundTarget.current.set(data.transfer_id, knownTarget);
          if (transferIdToBoundTarget.current.size > 100) {
            // Never evict a running transfer's binding (including the one
            // just inserted: transferIdToLogId registers it right after this
            // cap): its terminal event must still find its own target. Only
            // finished bindings are evicted; terminal paths release theirs,
            // so an all-running overflow simply waits for one to end.
            for (const id of transferIdToBoundTarget.current.keys()) {
              if (id !== data.transfer_id && !transferIdToLogId.current.has(id)) {
                transferIdToBoundTarget.current.delete(id);
                break;
              }
            }
          }
        }
        let logId = '';
        // Check if we have a pending manual log for this file (deduplication)
        if (!adoptFinalized && data.filename !== undefined && pendingFileLogIds.current.has(data.filename)) {
          logId = takePendingFileEntry(pendingFileLogIds.current, data.filename)!;
          finalizedFileLogIds.current.delete(data.transfer_id);
        } else if (adoptFinalized) {
          // A `start` that arrives after the invoke already rejected: the
          // failure line was written then, adopt it instead of opening a
          // second one for the same transfer.
          logId = finalized!;
          finalizedFileLogIds.current.delete(data.transfer_id);
        } else {
          logId = humanLog.logStart(data.direction === 'download' ? 'DOWNLOAD' : 'UPLOAD', { filename: displayName });
        }
        transferIdToLogId.current.set(data.transfer_id, logId);
        // The card and its state are the window's: a transfer of another
        // account leaves them as they are.
        if (!quiet) {
          if (clearToastTimer.current) {
            clearTimeout(clearToastTimer.current);
            clearToastTimer.current = null;
          }
          lastFileSpeedRef.current = 0;
          activeToastBatchId.current = data.transfer_id;
          toastSummaryRef.current = data.progress
            ? { ...data.progress, path: data.progress.path || data.path }
            : !isGroupedToastTransfer(data.transfer_id)
              ? {
                transfer_id: data.transfer_id,
                filename: data.filename,
                transferred: 0,
                total: 0,
                percentage: 0,
                speed_bps: 0,
                eta_seconds: 0,
                direction: data.direction === 'upload' ? 'upload' : 'download',
                path: displayName,
              }
              : null;
          resetToastLanes();
          if (toastSummaryRef.current) {
            setActiveTransfer(toastSummaryRef.current);
            dispatchToast({ summary: toastSummaryRef.current });
            emitToastState();
          }
        }

        // A folder command (`-folder-`) and a file batch (`-files-`) start
        // a row for many files; every other `start` is one file's.
        if (data.transfer_id.includes('-folder-') || data.transfer_id.includes('-files-')) {
          singleFileTransferIds.current.delete(data.transfer_id);
          startedAggregateIds.current.add(data.transfer_id);
          endedAggregateIds.current.delete(data.transfer_id);
          // A folder/batch start carries the remote root: child file events
          // report remote paths, mapped onto the bound local destination via
          // this root on downloads.
          if (data.path && data.path.trim().length > 0) {
            aggregateRemoteRoots.current.set(data.transfer_id, data.path);
            if (aggregateRemoteRoots.current.size > 250) {
              const oldest = aggregateRemoteRoots.current.keys().next().value;
              if (oldest !== undefined) aggregateRemoteRoots.current.delete(oldest);
            }
          }
        } else {
          singleFileTransferIds.current.add(data.transfer_id);
        }
        if (queueItem) {
          transferIdToQueueId.current.set(data.transfer_id, queueItem.id);
          // Only a folder command's start describes a folder row. The
          // single-file commands (pdl-/pul-), an AeroSync file and a file
          // batch (-files-) send `start` too, and a file row they matched by
          // name used to be shown as a folder (#591).
          if (data.transfer_id.includes('-folder-')) transferQueue.markAsFolder(queueItem.id);
          if (queueItem.status === 'pending') transferQueue.startTransfer(queueItem.id);
        }
      } else if (data.event_type === 'scanning') {
        // Update the activity log entry with scanning progress (message from Rust)
        const logId = transferIdToLogId.current.get(data.transfer_id);
        if (logId && data.message) {
          activityLog.updateEntry(logId, { message: data.message });
        }
        // Track streaming scan state: if message contains "dirs queued", scan is still active
        const stillScanning = data.message?.includes('dirs queued') && !data.message?.includes('0 dirs queued');
        if (!quiet) streamingScanActive.current = !!stillScanning;
        // Notify ScanningToast
        // Folder deletes use two backend conventions: 'delete' (generic provider
        // delete, provider_commands.rs) and 'remote' (recursive FTP delete, lib.rs).
        // Both must map to the delete operation or the ScanningToast would read
        // "Downloading" while actually scanning a folder for deletion.
        const scanOp = data.direction === 'delete' || data.direction === 'remote' ? 'delete' as const
          : data.direction === 'upload' ? 'upload' as const
          : 'download' as const;
        optRef.current.onScanningUpdate?.({
          active: true,
          folderName: data.filename || '',
          message: data.message || '',
          operation: scanOp,
        });
      } else if (data.event_type === 'file_start') {
        // In streaming mode (scan + transfer interleaved), keep the toast visible
        // so it doesn't flicker between scan and transfer phases.
        // Only dismiss when scan is fully complete (no dirs queued).
        if (!streamingScanActive.current) {
          optRef.current.onScanningUpdate?.({ active: false, folderName: '', message: '', operation: 'download' });
        }
        const loc = data.direction === 'remote' ? t('browser.remote') : t('browser.local');
        // Use full path from event if available, otherwise fall back to filename
        const displayName = data.path || data.filename;
        // Use full path as key to handle duplicate filenames across subdirectories
        const fileKey = `${data.transfer_id}:${data.path || data.filename}`;
        const fileLogId = humanLog.logRaw(data.direction === 'download' ? 'activity.download_start' : 'activity.upload_start',
          data.direction === 'download' ? 'DOWNLOAD' : 'UPLOAD',
          { filename: displayName, location: loc }, 'running');
        pushPendingFileEntry(pendingFileLogIds.current, fileKey, fileLogId);

        // Add individual file to transfer queue
        const fileDirection = data.direction === 'upload' ? 'upload' : 'download';
        const fileSize = data.progress?.total || 0;
        const queuePath = data.path || '';
        // A file-list batch registered this event id against its row before
        // the backend started (registerFileBatchRows): that row is the one,
        // whatever the timing. Otherwise match a pending row or create one.
        const account = accountOfTransfer(data.transfer_id);
        const fileQueueId = rowForFileStart(
          transferIdToQueueId.current.get(data.transfer_id),
          transferQueue.items.filter(item => item.account === account),
          { filename: data.filename, path: queuePath, type: fileDirection },
        ) ?? transferQueue.addItem(data.filename, queuePath, fileSize, fileDirection, { account });
        transferQueue.startTransfer(fileQueueId);
        transferIdToQueueId.current.set(fileKey, fileQueueId);
        transferIdToQueueId.current.set(data.transfer_id, fileQueueId);
        if (tryResolveToastBatchId(data.transfer_id)) {
          const maxCh = optRef.current.maxChannels ?? 5;
          clearLaneCleanupTimer(data.transfer_id);
          if (!toastLaneAssignments.current.has(data.transfer_id)) {
            // If all slots are full, evict the oldest completed lane to make room
            if (toastLaneAssignments.current.size >= maxCh) {
              evictOldestCompletedLane();
            }
            // Only assign a slot if one was freed (avoid phantom lanes beyond maxChannels)
            if (toastLaneAssignments.current.size < maxCh) {
              toastLaneAssignments.current.set(data.transfer_id, nextToastLaneIndex());
            }
          }
          toastLanesRef.current.set(data.transfer_id, {
            id: data.transfer_id,
            filename: data.filename,
            transferred: 0,
            total: fileSize,
            percentage: 0,
            speed_bps: 0,
            eta_seconds: 0,
            direction: fileDirection,
            path: data.path,
            state: 'active',
          });
          toastReservedLaneSlots.current = Math.min(
            Math.max(toastReservedLaneSlots.current, toastLanesRef.current.size),
            maxCh,
          );
          emitToastState();
        }
      } else if (data.event_type === 'file_complete') {
        const loc = data.direction === 'remote' ? t('browser.remote') : t('browser.local');
        const trackedLog = findTrackedEntry(pendingFileLogIds.current, data.transfer_id, data.path, data.filename);
        const displayName = data.path || data.filename;
        const successKey = data.direction === 'upload' ? 'activity.upload_success' : 'activity.download_success';
        const msg = t(successKey, { filename: displayName, location: loc, details: '' }).trim();
        if (trackedLog) {
          activityLog.updateEntry(trackedLog.value, { status: 'success', message: msg });
          consumeTrackedEntry(pendingFileLogIds.current, trackedLog.key);
        } else {
          humanLog.logRaw(successKey, data.direction === 'upload' ? 'UPLOAD' : 'DOWNLOAD',
            { filename: displayName, location: loc, details: '' }, 'success');
        }

        const trackedQueue = findTrackedEntry(transferIdToQueueId.current, data.transfer_id, data.path, data.filename);
        if (trackedQueue) {
          if (!completionHolds.current.has(trackedQueue.value)) completeQueueRow(trackedQueue.value);
          transferIdToQueueId.current.delete(trackedQueue.key);
        }
        transferIdToQueueId.current.delete(data.transfer_id);
        singleFileTransferIds.current.delete(data.transfer_id);
        transferIdToBoundTarget.current.delete(data.transfer_id);
        const existingLane = toastLanesRef.current.get(data.transfer_id);
        if (existingLane) {
          toastLanesRef.current.set(data.transfer_id, {
            ...existingLane,
            transferred: existingLane.total,
            percentage: 100,
            speed_bps: 0,
            eta_seconds: 0,
            state: 'completed',
          });
          scheduleLaneCleanup(data.transfer_id);
        }
        emitToastState();
      } else if (data.event_type === 'file_error') {
        const loc = data.direction === 'remote' ? t('browser.remote') : t('browser.local');
        // A folder/batch child gets `file_start`, not `start`: no target is
        // ever bound to it, and its event path is the file's real path. Keep
        // that path and leave any same-named pending entry in the queue.
        const startedChild = [...startedAggregateIds.current].some(id => data.transfer_id.startsWith(`${id}-`));
        const aggregateChild = startedChild
          || ((data.transfer_id.includes('-folder-') || data.transfer_id.includes('-files-'))
            && !singleFileTransferIds.current.has(data.transfer_id));
        // Otherwise the target bound to this transfer at its `start` wins, and
        // only an error before any `start` falls back to the filename queue:
        // a terminal handler never consumes another transfer's pending target.
        const boundTarget = transferIdToBoundTarget.current.get(data.transfer_id);
        if (boundTarget !== undefined) transferIdToBoundTarget.current.delete(data.transfer_id);
        const queuedTarget = aggregateChild || boundTarget !== undefined
          ? undefined
          : peekPendingFileEntry(pendingFileTargetPaths.current, data.filename);
        let displayName = boundTarget || queuedTarget || data.path || data.filename;
        // A folder/bulk download child's event carries the child's REMOTE
        // path (transfer_bulk.rs emits entry.remote_path): map it onto the
        // parent's bound local destination through the parent's remote root.
        if (aggregateChild && data.direction === 'download' && data.path) {
          const parentId = [...startedAggregateIds.current].find(id => data.transfer_id.startsWith(`${id}-`));
          const root = parentId === undefined ? undefined : aggregateRemoteRoots.current.get(parentId);
          const parentLocal = parentId === undefined ? undefined : transferIdToBoundTarget.current.get(parentId);
          const below = root ? suffixUnder(data.path, root) : null;
          if (parentLocal && below) displayName = parentLocal + below;
        }
        // Consume the pending target here too: the caller's cleanup must not
        // be the only place the entry leaves the queue.
        if (queuedTarget !== undefined) takePendingFileEntry(pendingFileTargetPaths.current, data.filename);
        const errorKey = data.direction === 'download' ? 'activity.download_error' : 'activity.upload_error';
        // Close the file's own "Downloading..." entry, as file_complete does:
        // logging a second line and leaving the first one running kept the
        // Activity Log's "ACTIVE" badge lit forever after any failed file.
        const failReason = data.message ? formatTransferErrorReason(data.message, t) : '';
        const logKey = failReason ? `${errorKey}_reason` : errorKey;
        const logParams: Record<string, string | number> = failReason
          ? { filename: displayName, location: loc, reason: failReason }
          : { filename: displayName, location: loc };
        const trackedLog = findTrackedEntry(pendingFileLogIds.current, data.transfer_id, data.path, data.filename);
        if (trackedLog) {
          activityLog.updateEntry(trackedLog.value, {
            status: 'error',
            message: t(logKey, logParams),
          });
          consumeTrackedEntry(pendingFileLogIds.current, trackedLog.key);
        } else {
          humanLog.logRaw(logKey, 'ERROR', logParams, 'error');
        }

        const trackedQueue = findTrackedEntry(transferIdToQueueId.current, data.transfer_id, data.path, data.filename);
        if (trackedQueue) {
          const failMessage = formatTransferErrorReason(data.message ?? 'Transfer failed', t);
          transferQueue.failTransfer(trackedQueue.value, failMessage);
          transferIdToQueueId.current.delete(trackedQueue.key);
        }
        transferIdToQueueId.current.delete(data.transfer_id);
        singleFileTransferIds.current.delete(data.transfer_id);
        const existingLane = toastLanesRef.current.get(data.transfer_id);
        if (existingLane) {
          toastLanesRef.current.set(data.transfer_id, {
            ...existingLane,
            speed_bps: 0,
            eta_seconds: 0,
            state: 'error',
          });
          scheduleLaneCleanup(data.transfer_id);
        }
        emitToastState();
      } else if (data.event_type === 'file_skip') {
        // A preflight keep policy or a native create-only server collision skipped the file.
        const displayName = resolveTransferDisplayPath(data, optRef.current.currentLocalPath, optRef.current.currentRemotePath);
        // A folder's or a batch's id names the whole transfer: a skipped child
        // (a symlink, an occupied name) is found only by its own path, never
        // as another child's entry or the folder's row, and leaves the row,
        // the mapping and the toast to the rest of the transfer (T10). A
        // batch child's own id (`ul-files-…-<index>`) holds `-files-` too, but
        // registerFileBatchRows marked it a single file's: its row is found
        // by that bare id, also before its file_start (U8).
        // A child's own id (`<started folder or batch>-<n>`) is one file's
        // too: its skip ends its own mapping and lane, as a file's does.
        const startedChild = [...startedAggregateIds.current].some(id => data.transfer_id.startsWith(`${id}-`));
        const aggregate = (data.transfer_id.includes('-folder-') || data.transfer_id.includes('-files-'))
          && !singleFileTransferIds.current.has(data.transfer_id) && !startedChild;
        const findSkipped = <T,>(map: Map<string, T | T[]>) => {
          if (!aggregate) return findTrackedEntry(map, data.transfer_id, data.path, data.filename);
          const key = `${data.transfer_id}:${data.path || data.filename || ''}`;
          const value = headOf(map.get(key));
          return value === undefined ? null : { key, value };
        };
        const trackedLog = findSkipped(pendingFileLogIds.current);
        if (trackedLog) {
          activityLog.updateEntry(trackedLog.value, { status: 'success', message: t('activity.file_skipped', { filename: displayName }) });
          consumeTrackedEntry(pendingFileLogIds.current, trackedLog.key);
        } else {
          humanLog.logRaw('activity.file_skipped', 'INFO', { filename: displayName }, 'success');
        }

        // A native create-only upload can start before the server decides to
        // skip it. Settle that row rather than creating a second completed row
        // and leaving the original transfer running.
        const trackedQueue = findSkipped(transferIdToQueueId.current);
        if (trackedQueue) {
          // Settled directly, held or not: a hold waits for a privacy update
          // owed to a file that was written, and a skipped file wrote nothing.
          optRef.current.transferQueue.completeTransfer(trackedQueue.value);
          transferIdToQueueId.current.delete(trackedQueue.key);
        } else {
          const skipDirection = data.direction === 'upload' ? 'upload' : 'download';
          const skipQueueId = transferQueue.addItem(data.filename, data.path || '', 0, skipDirection, { account: accountOfTransfer(data.transfer_id) });
          completeQueueRow(skipQueueId);
        }
        // Only a single file's skip ends its own mapping and toast.
        if (!aggregate) {
          transferIdToQueueId.current.delete(data.transfer_id);
          singleFileTransferIds.current.delete(data.transfer_id);
          // Terminal: a late progress of this id must not make its lane active again.
          markTransferTerminal(data.transfer_id);
          const existingLane = toastLanesRef.current.get(data.transfer_id);
          if (existingLane) {
            toastLanesRef.current.set(data.transfer_id, { ...existingLane, percentage: 100, speed_bps: 0, eta_seconds: 0, state: 'completed' });
            scheduleLaneCleanup(data.transfer_id);
          }
        }
        emitToastState();
      } else if (data.event_type === 'progress' && data.progress) {
        // Ignore late progress events for already-completed transfers (race condition fix).
        // A child of a started folder or batch whose own mapping is gone (it
        // ended or was skipped) is retired as well, whether or not the bounded
        // terminal set still holds its id: its file_start maps it again.
        const retiredChild = !transferIdToQueueId.current.has(data.transfer_id)
          && [...startedAggregateIds.current, ...endedAggregateIds.current].some(id => data.transfer_id.startsWith(`${id}-`));
        const running = !completedTransferIds.current.has(data.transfer_id) && !retiredChild;
        if (running && !data.progress.total_files) {
          const fileQueueId = transferIdToQueueId.current.get(data.transfer_id);
          if (fileQueueId) {
            transferQueue.setProgress(fileQueueId, data.progress.percentage, data.progress.speed_bps);
          }
        }
        // The card is the window's: another account's transfer does not touch it.
        if (running && !quiet) {
          // Cancel any pending toast-clear timer (prevents flicker between
          // consecutive files): a live transfer's progress only. A late one
          // of an ended transfer left the completed toast on screen.
          if (clearToastTimer.current) {
            clearTimeout(clearToastTimer.current);
            clearToastTimer.current = null;
          }
          // The account of a folder or batch still running came back to the
          // window: the card is that transfer's again.
          activeToastBatchId.current ??= [...startedAggregateIds.current]
            .find(id => data.transfer_id === id || data.transfer_id.startsWith(`${id}-`)) ?? null;
          // Track file-level speed regardless of throttle
          if (!data.progress.total_files && data.progress.speed_bps > 0) {
            lastFileSpeedRef.current = data.progress.speed_bps;
          }
          // Signal App that a transfer is active (boolean only: no frequent re-renders)
          setActiveTransfer(data.progress);
          // Dispatch progress to isolated TransferToastContainer (no App re-render)
          if (data.progress.total_files) {
            refreshBatchSummary(data.progress);
            emitToastState();
          } else {
            const batchId = tryResolveToastBatchId(data.transfer_id);
            if (batchId) {
              const maxCh = optRef.current.maxChannels ?? 5;
              clearLaneCleanupTimer(data.transfer_id);
              if (!toastLaneAssignments.current.has(data.transfer_id)) {
                if (toastLaneAssignments.current.size >= maxCh) {
                  evictOldestCompletedLane();
                }
                if (toastLaneAssignments.current.size < maxCh) {
                  toastLaneAssignments.current.set(data.transfer_id, nextToastLaneIndex());
                }
              }
              toastLanesRef.current.set(data.transfer_id, {
                id: data.transfer_id,
                filename: data.progress.filename,
                transferred: data.progress.transferred,
                total: data.progress.total,
                percentage: data.progress.percentage,
                speed_bps: data.progress.speed_bps,
                eta_seconds: data.progress.eta_seconds,
                direction: data.progress.direction,
                path: data.progress.path || data.path,
                state: 'active',
              });
              toastReservedLaneSlots.current = Math.min(
                Math.max(toastReservedLaneSlots.current, toastLanesRef.current.size),
                maxCh,
              );
              if (toastSummaryRef.current?.total_files) refreshBatchSummary(toastSummaryRef.current);
              emitToastState();
            } else {
              // Route single-file progress through the toast builder too, so a
              // large single file gets the speed graph (it has no lanes).
              toastSummaryRef.current = data.progress;
              recordToastProgress(data.progress.transferred, data.progress.total, data.progress.speed_bps);
              emitToastState();
            }
          }
        }

        if (data.transfer_id.includes('folder')) {
          const queueId = transferIdToQueueId.current.get(data.transfer_id);
          if (queueId) {
            transferQueue.updateFolderProgress(queueId, data.progress.total, data.progress.transferred);
          }
        }
      } else if (data.event_type === 'complete') {
        window.dispatchEvent(new CustomEvent(TRANSFER_BATCH_FINISHED_EVENT, { detail: data }));
        // Dismiss scanning toast when transfer completes and reset streaming scan state
        if (!quiet) streamingScanActive.current = false;
        optRef.current.onScanningUpdate?.({ active: false, folderName: '', message: '', operation: 'download' });
        markTransferTerminal(data.transfer_id);
        // Debounce toast dismiss: wait 500ms before clearing to prevent flicker
        // between consecutive file transfers. If a new progress event arrives first,
        // the timer is cancelled and the toast stays visible.
        if (!quiet) {
          if (clearToastTimer.current) clearTimeout(clearToastTimer.current);
          clearToastTimer.current = setTimeout(() => {
            clearToastTimer.current = null;
            if (!followWindowAccount()) endToast();
          }, 500);
        }

        let size = '';
        let time = '';
        if (data.message) {
          const match = data.message.match(/\(([^)]+)\)$/);
          if (match) {
            const content = match[1];
            if (content.includes(' in ')) {
              const parts = content.split(' in ');
              size = parts[0];
              time = parts[1];
            } else {
              size = content;
            }
          }
        }

        const loc = data.direction === 'remote' ? t('browser.remote') : t('browser.local');
        const displayName = transferIdToDisplayPath.current.get(data.transfer_id)
          || resolveTransferDisplayPath(data, optRef.current.currentLocalPath, optRef.current.currentRemotePath);
        const successKey = data.direction === 'upload' ? 'activity.upload_success' : 'activity.download_success';
        const details = size && time ? t('activity.transfer_details', { size, time }) : size ? `(${size})` : '';
        const formattedMessage = [
          t(successKey, { filename: displayName, location: loc, details }),
          ...(data.delta_stats?.warnings ?? []),
        ].join('; ');

        const logId = transferIdToLogId.current.get(data.transfer_id);
        if (logId) {
          activityLog.updateEntry(logId, { status: 'success', message: formattedMessage });
          transferIdToLogId.current.delete(data.transfer_id);
        }
        transferIdToDisplayPath.current.delete(data.transfer_id);

        const queueId = transferIdToQueueId.current.get(data.transfer_id);
        if (queueId) {
          completeQueueRow(queueId);
          transferIdToQueueId.current.delete(data.transfer_id);
        }
        cleanupTrackedTransferEntries(
          data.transfer_id,
          (orphanQueueId) => completeQueueRow(orphanQueueId),
          (orphanLogId) => activityLog.updateEntry(orphanLogId, { status: 'success', message: formattedMessage })
        );

        if (data.direction === 'upload') {
          if (quiet) optRef.current.loadRemoteFiles();
          else refreshRemoteSoon();
        } else if (data.direction === 'download') optRef.current.loadLocalFiles(optRef.current.currentLocalPath);

        // Keep the storage "used" figure live after a transfer. `total` is a
        // byte count for single-file transfers and a FILE COUNT for folder
        // transfers (total_files set): pass 0 in the latter case so the
        // caller skips the byte adjustment rather than corrupting the cache.
        const prog = data.progress;
        const bytes = prog && prog.total_files == null && prog.total > 0 ? prog.total : 0;
        optRef.current.onTransferComplete?.({ direction: data.direction, bytes });
      } else if (data.event_type === 'error') {
        if (!quiet) endToast();

        const loc = data.direction === 'remote' ? t('browser.remote') : t('browser.local');
        // An error without a preceding `start` still knows the caller's real
        // target (resume/retry journal descriptor): consume it before the
        // current-folder fallback, which would name the wrong path. A
        // transfer that already started reuses its bound target instead of
        // consuming the next same-named entry of the queue.
        const boundTarget = transferIdToBoundTarget.current.get(data.transfer_id);
        if (boundTarget !== undefined) transferIdToBoundTarget.current.delete(data.transfer_id);
        const knownTarget = boundTarget ?? peekPendingFileEntry(pendingFileTargetPaths.current, data.filename);
        // The registered target wins over the event's own path: on a folder
        // download the event's path is the remote source, and the failure
        // line must name the local destination written to.
        const displayName = transferIdToDisplayPath.current.get(data.transfer_id)
          || knownTarget
          || (data.path && data.path.trim().length > 0 ? data.path : undefined)
          || resolveTransferDisplayPath(data, optRef.current.currentLocalPath, optRef.current.currentRemotePath);
        if (boundTarget === undefined && knownTarget !== undefined) takePendingFileEntry(pendingFileTargetPaths.current, data.filename);
        const errorKey = data.direction === 'upload' ? 'activity.upload_error' : 'activity.download_error';
        const eventReason = data.message ? formatTransferErrorReason(data.message, t) : '';
        const formattedMessage = eventReason
          ? t(`${errorKey}_reason`, { filename: displayName, location: loc, reason: eventReason })
          : t(errorKey, { filename: displayName, location: loc });

        // Resolve the line to finalize: the transfer's own entry, else the
        // pending one the caller opened for this file (error before `start`),
        // else a new line. The pending entry is consumed either way, so the
        // invoke's reject updates the same line instead of a second one.
        let logId = transferIdToLogId.current.get(data.transfer_id);
        if (logId) {
          transferIdToLogId.current.delete(data.transfer_id);
        } else {
          if (data.filename !== undefined && pendingFileLogIds.current.has(data.filename)) {
            logId = takePendingFileEntry(pendingFileLogIds.current, data.filename);
          } else {
            const trackedLog = findTrackedEntry(pendingFileLogIds.current, data.transfer_id, data.path, data.filename);
            if (trackedLog) {
              logId = trackedLog.value;
              consumeTrackedEntry(pendingFileLogIds.current, trackedLog.key);
            }
          }
        }
        if (logId) {
          activityLog.updateEntry(logId, { status: 'error', message: formattedMessage });
        } else {
          const logKey = eventReason ? `${errorKey}_reason` : errorKey;
          const logParams: Record<string, string | number> = eventReason
            ? { filename: displayName, location: loc, reason: eventReason }
            : { filename: displayName, location: loc };
          logId = humanLog.logRaw(logKey, 'ERROR', logParams, 'error');
        }
        // Bounded: a late `start` (invoke rejected before it) of the same
        // transfer adopts this line instead of opening a second one. Keyed by
        // transfer ID, so another same-named transfer's error cannot overwrite
        // this record.
        finalizedFileLogIds.current.set(data.transfer_id, logId);
        if (finalizedFileLogIds.current.size > 100) {
          const oldest = finalizedFileLogIds.current.keys().next().value;
          if (oldest !== undefined) finalizedFileLogIds.current.delete(oldest);
        }

        const queueId = transferIdToQueueId.current.get(data.transfer_id);
        if (queueId) {
          transferQueue.failTransfer(queueId, redactCredentialParams(data.message || 'Transfer failed'));
          transferIdToQueueId.current.delete(data.transfer_id);
        }
        cleanupTrackedTransferEntries(
          data.transfer_id,
          (orphanQueueId) => transferQueue.failTransfer(orphanQueueId, redactCredentialParams(data.message || 'Transfer failed')),
          (orphanLogId) => activityLog.updateEntry(orphanLogId, { status: 'error', message: data.message ? sanitizeTransferErrorText(data.message) : formattedMessage })
        );
        transferIdToDisplayPath.current.delete(data.transfer_id);

        // AeroShare Phase 1 drives are browse/pull only (providers/peer.rs
        // ReadOnly). Map the stable "Read-only endpoint:" marker to a calm,
        // localized toast instead of a raw backend string. Use `includes` (not
        // `startsWith`): the transfer pipeline wraps the provider error as
        // "Upload failed: Read-only endpoint: ..." so the marker is mid-string.
        // The failure line was already written to the Activity Log above:
        // toast only, so the log keeps exactly one error entry per file. The
        // option wins; callers without it fall back to notify.errorToastOnly
        // (never notify.error, which would log a second INFO-typed line).
        const toastErrorOnly = optRef.current.toastErrorOnly ?? notify.errorToastOnly;
        if (typeof data.message === 'string' && data.message.includes(READ_ONLY_ERROR_PREFIX)) {
          toastErrorOnly(t('aeroShare.toast.readOnlyTitle'), t('aeroShare.toast.readOnlyBody'));
        } else {
          toastErrorOnly(t('transfer.failed'), redactCredentialParams(String(data.message ?? '')));
        }
      } else if (data.event_type === 'cancelled') {
        window.dispatchEvent(new CustomEvent(TRANSFER_BATCH_FINISHED_EVENT, { detail: data }));
        if (!quiet) streamingScanActive.current = false;
        optRef.current.onScanningUpdate?.({ active: false, folderName: '', message: '', operation: 'download' });
        if (!quiet) endToast();

        const cancelledMsg = t('transfer.cancelledByUser');

        // Update activity log for this transfer
        const logId = transferIdToLogId.current.get(data.transfer_id);
        if (logId) {
          activityLog.updateEntry(logId, { status: 'error', message: data.message || cancelledMsg });
          transferIdToLogId.current.delete(data.transfer_id);
        }

        // Mark the queue item as failed
        const queueId = transferIdToQueueId.current.get(data.transfer_id);
        if (queueId) {
          transferQueue.cancelTransfer(queueId, cancelledMsg);
          transferIdToQueueId.current.delete(data.transfer_id);
        }
        transferIdToDisplayPath.current.delete(data.transfer_id);
        transferIdToBoundTarget.current.delete(data.transfer_id);

        cleanupTrackedTransferEntries(
          data.transfer_id,
          (orphanQueueId) => transferQueue.cancelTransfer(orphanQueueId, cancelledMsg),
          (orphanLogId) => activityLog.updateEntry(orphanLogId, { status: 'error', message: cancelledMsg })
        );

        notify.warning(t('transfer.cancelled'), data.message);
      }

      // ========== DELETE EVENTS ==========
      else if (data.event_type === 'delete_start') {
        optRef.current.onTransferStart?.();
        const loc = data.direction === 'remote' ? t('browser.remote') : t('browser.local');
        const displayName = resolveDisplayPath(data, optRef.current.currentLocalPath, optRef.current.currentRemotePath);
        const logId = humanLog.logRaw('activity.delete_start', 'DELETE', { location: loc, filename: displayName }, 'running');
        // Track by transfer_id (like upload/download) so delete_complete can find it
        transferIdToLogId.current.set(data.transfer_id, logId);
        pendingDeleteLogIds.current.set(data.filename, logId);
        pendingDeleteLogIds.current.set(displayName, logId);
        // Show scanning toast for folder deletions (message contains "Scanning")
        if (data.message && data.message.includes('Scanning')) {
          optRef.current.onScanningUpdate?.({
            active: true,
            folderName: data.filename || '',
            message: t('scanning.preparing'),
            operation: 'delete',
          });
        }
      } else if (data.event_type === 'delete_file_start') {
        // Dismiss scanning toast: actual deletion has started
        optRef.current.onScanningUpdate?.({ active: false, folderName: '', message: '', operation: 'delete' });
        const loc = data.direction === 'remote' ? t('browser.remote') : t('browser.local');
        const displayName = resolveDisplayPath(data, optRef.current.currentLocalPath, optRef.current.currentRemotePath);
        const logId = humanLog.logRaw('activity.delete_start', 'DELETE', { location: loc, filename: displayName }, 'running');
        pendingDeleteLogIds.current.set(data.filename, logId);
        pendingDeleteLogIds.current.set(displayName, logId);
      } else if (data.event_type === 'delete_file_complete') {
        detailedDeleteCompletedIds.current.add(data.transfer_id);
        // Prevent unbounded growth
        if (detailedDeleteCompletedIds.current.size > 500) {
          detailedDeleteCompletedIds.current.clear();
        }
        const loc = data.direction === 'remote' ? t('browser.remote') : t('browser.local');
        const displayName = resolveDisplayPath(data, optRef.current.currentLocalPath, optRef.current.currentRemotePath);
        const existingId = pendingDeleteLogIds.current.get(data.filename) || pendingDeleteLogIds.current.get(displayName);
        if (existingId) {
          const msg = t('activity.delete_file_success', { location: loc, filename: displayName });
          activityLog.updateEntry(existingId, { status: 'success', message: msg });
          pendingDeleteLogIds.current.delete(data.filename);
          pendingDeleteLogIds.current.delete(displayName);
        } else {
          humanLog.logRaw('activity.delete_file_success', 'DELETE', { location: loc, filename: displayName }, 'success');
        }
      } else if (data.event_type === 'delete_dir_complete') {
        detailedDeleteCompletedIds.current.add(data.transfer_id);
        const loc = data.direction === 'remote' ? t('browser.remote') : t('browser.local');
        const displayName = resolveDisplayPath(data, optRef.current.currentLocalPath, optRef.current.currentRemotePath);
        const existingId = pendingDeleteLogIds.current.get(data.filename) || pendingDeleteLogIds.current.get(displayName);
        if (existingId) {
          const msg = t('activity.delete_dir_success', { location: loc, filename: displayName });
          activityLog.updateEntry(existingId, { status: 'success', message: msg });
          pendingDeleteLogIds.current.delete(data.filename);
          pendingDeleteLogIds.current.delete(displayName);
        }
      } else if (data.event_type === 'delete_complete' || data.event_type === 'delete_cancelled') {
        // Dismiss scanning toast
        optRef.current.onScanningUpdate?.({ active: false, folderName: '', message: '', operation: 'delete' });
        // Update the overall delete log entry to "success" (same pattern as upload/download complete)
        const loc = data.direction === 'remote' ? t('browser.remote') : t('browser.local');
        const displayName = resolveDisplayPath(data, optRef.current.currentLocalPath, optRef.current.currentRemotePath);
        const hasDetailedCompletion = detailedDeleteCompletedIds.current.has(data.transfer_id);
        const logId = transferIdToLogId.current.get(data.transfer_id);
        if (!hasDetailedCompletion && logId) {
          const msg = t('activity.delete_success', { location: loc, filename: displayName });
          activityLog.updateEntry(logId, { status: 'success', message: msg });
        }
        transferIdToLogId.current.delete(data.transfer_id);
        detailedDeleteCompletedIds.current.delete(data.transfer_id);
        // Also clean up any remaining pending delete log for this filename
        pendingDeleteLogIds.current.delete(data.filename);
        pendingDeleteLogIds.current.delete(displayName);

        const { loadRemoteFiles, loadLocalFiles, currentLocalPath } = optRef.current;
        if (data.direction === 'remote') loadRemoteFiles();
        else if (data.direction === 'local') loadLocalFiles(currentLocalPath);
      } else if (data.event_type === 'delete_error') {
        // Dismiss scanning toast on error
        optRef.current.onScanningUpdate?.({ active: false, folderName: '', message: '', operation: 'delete' });
        const loc = data.direction === 'remote' ? t('browser.remote') : t('browser.local');
        const displayName = resolveDisplayPath(data, optRef.current.currentLocalPath, optRef.current.currentRemotePath);
        // Try transfer_id first (overall delete), then filename (file-level)
        const logId = transferIdToLogId.current.get(data.transfer_id);
        const existingId = logId || pendingDeleteLogIds.current.get(data.filename) || pendingDeleteLogIds.current.get(displayName);
        if (existingId) {
          const msg = t('activity.delete_error', { location: loc, filename: displayName });
          activityLog.updateEntry(existingId, { status: 'error', message: msg });
          if (logId) transferIdToLogId.current.delete(data.transfer_id);
          pendingDeleteLogIds.current.delete(data.filename);
          pendingDeleteLogIds.current.delete(displayName);
        } else {
          humanLog.logRaw('activity.delete_error', 'ERROR', { location: loc, filename: data.message || t('errors.unknown') }, 'error');
        }
      }
    };
    const disposeUnlisten = guardedUnlisten(unlisten);
    const disposeBatchStarted = guardedUnlisten(unlistenBatchStarted);
    const disposeBatchProgress = guardedUnlisten(unlistenBatchProgress);

    return () => {
      // Clear the debounced toast dismiss so it cannot fire after unmount
      // (would otherwise call setActiveTransfer on a dead tree).
      if (clearToastTimer.current) {
        clearTimeout(clearToastTimer.current);
        clearToastTimer.current = null;
      }
      for (const timer of toastLaneCleanupTimers.current.values()) clearTimeout(timer);
      toastLaneCleanupTimers.current.clear();
      disposeUnlisten();
      disposeBatchStarted();
      disposeBatchProgress();
    };
  // Subscribe once, never re-subscribe. All mutable values accessed via optRef.current.
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // #591: a file-list batch knows its queue rows before the backend starts.
  // Register `<batchId>-<index>` -> row so every file event settles exactly
  // that row instead of being matched by name against a queue snapshot that
  // may not list the new rows yet.
  const registerFileBatchRows = useCallback((batchId: string, queueIds: readonly string[]) => {
    queueIds.forEach((queueId, index) => {
      transferIdToQueueId.current.set(`${batchId}-${index}`, queueId);
      // Each one is a single file's row: a file_skip that comes before its
      // file_start (a batch's preflight) finds it by the bare id.
      singleFileTransferIds.current.add(`${batchId}-${index}`);
    });
    // Its rows say whose batch it is, before any of its events.
    const first = queueIds.length > 0 ? optRef.current.transferQueue.getItemNow?.(queueIds[0]) : undefined;
    if (first) transferAccounts.current.set(batchId, first.account);
  }, []);

  // Payload completion is not final when a caller still owes a privacy
  // update. Its command result owns final success/failure for these rows.
  const holdFileCompletions = useCallback((ids: readonly string[]) => {
    ids.forEach(id => completionHolds.current.add(id));
    return () => { ids.forEach(id => completionHolds.current.delete(id)); };
  }, []);

  /** Another account has this id now, as after an import: the files that come
   *  late to a transfer of the one that is gone are not of the new one. */
  const retireTransfers = useCallback((gone: number) => {
    followWindowAccount();
    for (const accounts of [transferAccounts.current, endedTransferAccounts.current, pendingLogAccounts.current]) {
      for (const [id, account] of accounts) if (account === gone) accounts.set(id, ACCOUNT_GONE);
    }
  }, [followWindowAccount]);

  return { retireTransfers, pendingFileLogIds, pendingFileTargetPaths, pendingDeleteLogIds, registerFileBatchRows, holdFileCompletions, singleFileTransferIds, completedTransferIds, transferIdToQueueId };
}
