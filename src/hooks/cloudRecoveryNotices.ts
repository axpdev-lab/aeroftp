// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import type { ActivityLogContextValue, LogEntry } from './useActivityLog';

export interface RecoveryBackupNotice {
  originalPath: string;
  backupPath: string;
}

/**
 * Backend ACK function returning the exact subset of notices confirmed as
 * `acked = 1` in SQLite (covering both newly updated and already-acknowledged
 * rows, while omitting notices not yet present in SQLite).
 */
export type AckRecoveryNoticesFn = (
  notices: RecoveryBackupNotice[]
) => Promise<RecoveryBackupNotice[]>;

/**
 * Maximum distinct recovery backup notices logged and eligible for ACK per UI
 * display window. Strictly below `useActivityLog`'s 500-entry ring-buffer cap
 * so routine log traffic never evicts a batch before the user can inspect it.
 */
export const MAX_RECOVERY_NOTICES_PER_WINDOW = 200;

export const DEFAULT_ACK_RETRY_DELAY_MS = 5000;

type CommittedEntries = readonly Pick<LogEntry, 'id'>[];

/** A row this session wrote in the activity log. */
interface TrackedRow {
  entryId: string;
  /** True until a committed `activityLog.entries` snapshot contained the row. */
  awaitingCommit: boolean;
  /** The first committed snapshot without the row, while it awaits its commit. */
  absentFrom: CommittedEntries | null;
}

interface TrackedNotice extends TrackedRow {
  notice: RecoveryBackupNotice;
}

/**
 * True when the log no longer holds `row`. A row logged after React committed a
 * snapshot, but before the effect of that commit ran, is missing from it and
 * comes with the next one: a row never seen yet is gone only when a second
 * snapshot misses it too.
 */
function isRowGone(
  row: TrackedRow,
  committed: CommittedEntries,
  presentIds: ReadonlySet<string>
): boolean {
  if (presentIds.has(row.entryId)) {
    row.awaitingCommit = false;
    row.absentFrom = null;
    return false;
  }
  if (!row.awaitingCommit) return true;
  row.absentFrom ??= committed;
  return row.absentFrom !== committed;
}

export interface IngestResult {
  loggedCount: number;
  requeuedCommittedCount: number;
  overflowCount: number;
}

export interface FlushAckResult {
  ackedCount: number;
  evictedCount: number;
  retriableFailure: boolean;
}

export interface RecoveryNoticeSession {
  /**
   * Ingest recovery notices from any of the three UI sources
   * (`cloud-sync-recovery-backup`, `cloud_sync_complete`, or mount-time
   * `list_pending_cloud_recovery_backup_notices`).
   *
   * Deduplicates BEFORE counting against the shared per-window budget, leaves
   * overflow notices unacknowledged in SQLite, surfaces a single summary line
   * for any remaining overflow count, and re-queues previously displayed but
   * unacknowledged notices for ACK retry without duplicating log rows.
   */
  ingest: (
    backups: RecoveryBackupNotice[],
    activityLog: Pick<ActivityLogContextValue, 'log' | 'updateEntry'>
  ) => IngestResult;

  /**
   * Called strictly AFTER React commits `activityLog.entries`.
   *
   * Only notices whose logged `entryId` is still present in `committedEntries`
   * are sent to `ackFn`, and ONLY identities explicitly confirmed by `ackFn`
   * are recorded as acknowledged. Evicted notices stay unacknowledged in SQLite;
   * rejected or unconfirmed notices (including partial batches or absent
   * fallback notices) are retained for retry without duplicating log rows.
   */
  flushCommittedAcks: (
    committedEntries: CommittedEntries,
    ackFn: AckRecoveryNoticesFn
  ) => Promise<FlushAckResult>;

  /**
   * Retry ACK strictly for already-committed (`awaitingCommit === false`)
   * notices still present in `committedEntries`. Never touches newly logged
   * `awaitingCommit === true` entries, so calling this synchronously before
   * React commits `setEntries` can never misclassify brand-new rows as evicted.
   */
  retryCommittedAcks: (
    committedEntries: CommittedEntries,
    ackFn: AckRecoveryNoticesFn
  ) => Promise<FlushAckResult>;

  /**
   * Another account came into the window and the log was cleared for it: its
   * notices have the whole budget. What was not acknowledged stays pending in
   * SQLite for the account that left.
   */
  startOver: () => void;

  /** Snapshot helper for diagnostics and unit tests. */
  getStateSnapshot: () => {
    displayedCount: number;
    ackedCount: number;
    pendingAckCount: number;
    inFlightAckCount: number;
    overflowCount: number;
  };
}

export interface RecoveryNoticeAckDriverOptions {
  session: RecoveryNoticeSession;
  ackFn: AckRecoveryNoticesFn;
  retryDelayMs?: number;
  scheduleTimer?: (fn: () => void, delayMs: number) => ReturnType<typeof setTimeout>;
  clearTimer?: (handle: ReturnType<typeof setTimeout>) => void;
}

export interface RecoveryNoticeAckDriver {
  /** Mark active on component mount (React StrictMode safe). */
  activate: () => void;
  /** Called strictly from `useEffect([activityLog.entries])` after React commits. */
  onCommittedEntries: (
    committedEntries: CommittedEntries
  ) => Promise<FlushAckResult>;
  /** Called when `ingest()` re-queued already-committed notices without adding rows. */
  onRequeuedCommitted: (
    committedEntries: CommittedEntries
  ) => Promise<FlushAckResult>;
  /** Cancel any scheduled retry timer and stop future scheduling on unmount ONLY. */
  dispose: () => void;
  /** True while a retry timer is currently armed. */
  hasPendingRetryTimer: () => boolean;
}

function noticeKey(notice: RecoveryBackupNotice): string {
  return `${notice.originalPath}\0${notice.backupPath}`;
}

export function createRecoveryNoticeSession(
  windowBudget: number = MAX_RECOVERY_NOTICES_PER_WINDOW
): RecoveryNoticeSession {
  const displayedByKey = new Map<string, TrackedNotice>();
  const ackedKeys = new Set<string>();
  const pendingAckByKey = new Map<string, TrackedNotice>();
  const inFlightAckKeys = new Set<string>();
  const overflowKeys = new Set<string>();
  let overflowSummary: TrackedRow | null = null;

  const updateOverflowSummary = (
    activityLog: Pick<ActivityLogContextValue, 'log' | 'updateEntry'>
  ) => {
    if (overflowKeys.size === 0) return;
    const msg = `AeroCloud recovery: +${overflowKeys.size} additional preserved backup notice(s) remain pending and will appear on next view`;
    if (overflowSummary) {
      activityLog.updateEntry(overflowSummary.entryId, {
        status: 'success',
        message: msg,
      });
    } else {
      overflowSummary = {
        entryId: activityLog.log('INFO', msg, 'success'),
        awaitingCommit: true,
        absentFrom: null,
      };
    }
  };

  const ingest = (
    backups: RecoveryBackupNotice[],
    activityLog: Pick<ActivityLogContextValue, 'log' | 'updateEntry'>
  ): IngestResult => {
    if (!Array.isArray(backups) || backups.length === 0) {
      return {
        loggedCount: 0,
        requeuedCommittedCount: 0,
        overflowCount: overflowKeys.size,
      };
    }

    // Deduplicate incoming batch BEFORE evaluating budget so repeated notices
    // across concurrent sources never consume extra slots or duplicate log rows.
    const uniqueIncoming = new Map<string, RecoveryBackupNotice>();
    for (const raw of backups) {
      if (!raw || typeof raw.backupPath !== 'string' || !raw.backupPath) {
        continue;
      }
      const normalized: RecoveryBackupNotice = {
        originalPath: typeof raw.originalPath === 'string' ? raw.originalPath : '',
        backupPath: raw.backupPath,
      };
      const key = noticeKey(normalized);
      if (!uniqueIncoming.has(key)) {
        uniqueIncoming.set(key, normalized);
      }
    }

    let loggedCount = 0;
    let requeuedCommittedCount = 0;

    for (const [key, notice] of uniqueIncoming.entries()) {
      if (ackedKeys.has(key)) {
        overflowKeys.delete(key);
        continue;
      }
      const existing = displayedByKey.get(key);
      if (existing) {
        // Already logged in this session (for example, after a failed or
        // unconfirmed ACK IPC): re-queue for ACK retry without duplicating rows.
        if (!inFlightAckKeys.has(key)) {
          if (!pendingAckByKey.has(key)) {
            pendingAckByKey.set(key, existing);
          }
          if (!existing.awaitingCommit) {
            requeuedCommittedCount += 1;
          }
        }
        continue;
      }
      if (displayedByKey.size < windowBudget) {
        const entryId = activityLog.log(
          'INFO',
          `AeroCloud recovery: previous copy of ${notice.originalPath} preserved at ${notice.backupPath}`,
          'success'
        );
        const tracked: TrackedNotice = {
          notice,
          entryId,
          awaitingCommit: true,
          absentFrom: null,
        };
        displayedByKey.set(key, tracked);
        pendingAckByKey.set(key, tracked);
        overflowKeys.delete(key);
        loggedCount += 1;
      } else {
        // Leave unacknowledged in SQLite for the next UI window/reopen.
        overflowKeys.add(key);
      }
    }

    updateOverflowSummary(activityLog);

    return {
      loggedCount,
      requeuedCommittedCount,
      overflowCount: overflowKeys.size,
    };
  };

  const flushInternal = async (
    committedEntries: CommittedEntries,
    ackFn: AckRecoveryNoticesFn,
    includeAwaitingCommit: boolean
  ): Promise<FlushAckResult> => {
    if (pendingAckByKey.size === 0 && !overflowSummary) {
      return { ackedCount: 0, evictedCount: 0, retriableFailure: false };
    }
    const presentIds = new Set(committedEntries.map((entry) => entry.id));
    // The retry has no new commit to look at, so it says nothing of a new row.
    if (
      overflowSummary &&
      (includeAwaitingCommit || !overflowSummary.awaitingCommit) &&
      isRowGone(overflowSummary, committedEntries, presentIds)
    ) {
      overflowSummary = null;
    }
    const batchKeys: string[] = [];
    const batchNotices: RecoveryBackupNotice[] = [];
    let evictedCount = 0;

    for (const [key, tracked] of Array.from(pendingAckByKey.entries())) {
      if (ackedKeys.has(key) || inFlightAckKeys.has(key)) {
        pendingAckByKey.delete(key);
        continue;
      }
      if (tracked.awaitingCommit && !includeAwaitingCommit) {
        // Wait for the React post-commit effect before checking presence.
        continue;
      }
      if (isRowGone(tracked, committedEntries, presentIds)) {
        // Evicted from the 500-entry activity log ring buffer before ACK:
        // do NOT acknowledge it so it remains pending in SQLite for future view.
        pendingAckByKey.delete(key);
        displayedByKey.delete(key);
        overflowKeys.add(key);
        evictedCount += 1;
        continue;
      }
      if (tracked.awaitingCommit) {
        // Not in this snapshot, but logged after it: the next one decides.
        continue;
      }
      batchKeys.push(key);
      batchNotices.push(tracked.notice);
      inFlightAckKeys.add(key);
      pendingAckByKey.delete(key);
    }

    if (batchNotices.length === 0) {
      return { ackedCount: 0, evictedCount, retriableFailure: false };
    }

    try {
      const confirmed = await ackFn(batchNotices);
      const confirmedKeys = new Set<string>();
      if (Array.isArray(confirmed)) {
        for (const item of confirmed) {
          if (item && typeof item.backupPath === 'string' && item.backupPath) {
            confirmedKeys.add(
              noticeKey({
                originalPath:
                  typeof item.originalPath === 'string' ? item.originalPath : '',
                backupPath: item.backupPath,
              })
            );
          }
        }
      }

      let ackedCount = 0;
      let unconfirmedCount = 0;
      for (const key of batchKeys) {
        inFlightAckKeys.delete(key);
        if (confirmedKeys.has(key)) {
          ackedKeys.add(key);
          overflowKeys.delete(key);
          ackedCount += 1;
        } else {
          // Backend did not confirm this identity (e.g. in-memory fallback not
          // yet persisted in SQLite, or partial batch confirmation): keep
          // displayedByKey intact (no duplicate rows) and re-queue for retry.
          const tracked = displayedByKey.get(key);
          if (tracked && !ackedKeys.has(key)) {
            pendingAckByKey.set(key, tracked);
          }
          unconfirmedCount += 1;
        }
      }
      return {
        ackedCount,
        evictedCount,
        retriableFailure: unconfirmedCount > 0,
      };
    } catch {
      // Keep displayedByKey intact (no duplicate rows) and re-queue for ACK retry.
      for (let i = 0; i < batchKeys.length; i += 1) {
        const key = batchKeys[i];
        inFlightAckKeys.delete(key);
        const tracked = displayedByKey.get(key);
        if (tracked && !ackedKeys.has(key)) {
          pendingAckByKey.set(key, tracked);
        }
      }
      return {
        ackedCount: 0,
        evictedCount,
        retriableFailure: true,
      };
    }
  };

  return {
    ingest,
    startOver: () => {
      displayedByKey.clear();
      pendingAckByKey.clear();
      overflowKeys.clear();
      overflowSummary = null;
    },
    flushCommittedAcks: (committedEntries, ackFn) =>
      flushInternal(committedEntries, ackFn, true),
    retryCommittedAcks: (committedEntries, ackFn) =>
      flushInternal(committedEntries, ackFn, false),
    getStateSnapshot: () => ({
      displayedCount: displayedByKey.size,
      ackedCount: ackedKeys.size,
      pendingAckCount: pendingAckByKey.size,
      inFlightAckCount: inFlightAckKeys.size,
      overflowCount: overflowKeys.size,
    }),
  };
}

/**
 * Coordinates post-commit ACK flushing and retry timer scheduling independently
 * of React `activityLog.entries` effect re-runs.
 *
 * A React `entries` update while an ACK IPC is in flight never cancels retry
 * scheduling for the in-flight request; the retry timer is cleared ONLY when
 * all pending ACKs settle or when `dispose()` runs on component unmount.
 */
export function createRecoveryNoticeAckDriver(
  options: RecoveryNoticeAckDriverOptions
): RecoveryNoticeAckDriver {
  const {
    session,
    ackFn,
    retryDelayMs = DEFAULT_ACK_RETRY_DELAY_MS,
    scheduleTimer = (fn, ms) => setTimeout(fn, ms),
    clearTimer = (handle) => clearTimeout(handle),
  } = options;

  let disposed = false;
  let retryTimer: ReturnType<typeof setTimeout> | null = null;
  let latestEntries: CommittedEntries = [];

  const clearRetryTimer = () => {
    if (retryTimer !== null) {
      clearTimer(retryTimer);
      retryTimer = null;
    }
  };

  const handleAckResult = (res: FlushAckResult): FlushAckResult => {
    if (disposed) {
      clearRetryTimer();
      return res;
    }
    const snap = session.getStateSnapshot();
    const stillPending = snap.pendingAckCount > 0;
    if (res.retriableFailure || stillPending) {
      if (retryTimer === null) {
        retryTimer = scheduleTimer(() => {
          retryTimer = null;
          if (disposed) return;
          void session
            .retryCommittedAcks(latestEntries, ackFn)
            .then(handleAckResult);
        }, retryDelayMs);
      }
    } else if (snap.inFlightAckCount === 0) {
      clearRetryTimer();
    }
    return res;
  };

  return {
    activate: () => {
      disposed = false;
    },
    onCommittedEntries: (committedEntries) => {
      latestEntries = committedEntries;
      if (disposed) {
        return Promise.resolve({
          ackedCount: 0,
          evictedCount: 0,
          retriableFailure: false,
        });
      }
      return session
        .flushCommittedAcks(committedEntries, ackFn)
        .then(handleAckResult);
    },
    onRequeuedCommitted: (committedEntries) => {
      latestEntries = committedEntries;
      if (disposed) {
        return Promise.resolve({
          ackedCount: 0,
          evictedCount: 0,
          retriableFailure: false,
        });
      }
      return session
        .retryCommittedAcks(committedEntries, ackFn)
        .then(handleAckResult);
    },
    dispose: () => {
      disposed = true;
      clearRetryTimer();
    },
    hasPendingRetryTimer: () => retryTimer !== null,
  };
}
