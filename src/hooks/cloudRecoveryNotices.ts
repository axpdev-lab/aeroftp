// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import type { ActivityLogContextValue, LogEntry } from './useActivityLog';

export interface RecoveryBackupNotice {
  originalPath: string;
  backupPath: string;
}

/**
 * Maximum distinct recovery backup notices logged and eligible for ACK per UI
 * display window. Strictly below `useActivityLog`'s 500-entry ring-buffer cap
 * so routine log traffic never evicts a batch before the user can inspect it.
 */
export const MAX_RECOVERY_NOTICES_PER_WINDOW = 200;

interface TrackedNotice {
  notice: RecoveryBackupNotice;
  entryId: string;
  /**
   * True until a post-React-commit `flushCommittedAcks` call has observed a
   * committed `activityLog.entries` snapshot after this row was logged.
   */
  awaitingCommit: boolean;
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
   * are acknowledged via `ackFn`. Any notice evicted from the 500-entry ring
   * buffer before commit is NOT acknowledged (stays `acked = 0` in SQLite).
   * Failed ACK calls are retained for retry without duplicating log rows.
   */
  flushCommittedAcks: (
    committedEntries: readonly Pick<LogEntry, 'id'>[],
    ackFn: (notices: RecoveryBackupNotice[]) => Promise<number>
  ) => Promise<FlushAckResult>;

  /**
   * Retry ACK strictly for already-committed (`awaitingCommit === false`)
   * notices still present in `committedEntries`. Never touches newly logged
   * `awaitingCommit === true` entries, so calling this synchronously before
   * React commits `setEntries` can never misclassify brand-new rows as evicted.
   */
  retryCommittedAcks: (
    committedEntries: readonly Pick<LogEntry, 'id'>[],
    ackFn: (notices: RecoveryBackupNotice[]) => Promise<number>
  ) => Promise<FlushAckResult>;

  /** Snapshot helper for diagnostics and unit tests. */
  getStateSnapshot: () => {
    displayedCount: number;
    ackedCount: number;
    pendingAckCount: number;
    overflowCount: number;
  };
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
  let overflowSummaryEntryId: string | null = null;

  const updateOverflowSummary = (
    activityLog: Pick<ActivityLogContextValue, 'log' | 'updateEntry'>
  ) => {
    if (overflowKeys.size === 0) return;
    const msg = `AeroCloud recovery: +${overflowKeys.size} additional preserved backup notice(s) remain pending and will appear on next view`;
    if (overflowSummaryEntryId) {
      activityLog.updateEntry(overflowSummaryEntryId, {
        status: 'success',
        message: msg,
      });
    } else {
      overflowSummaryEntryId = activityLog.log('INFO', msg, 'success');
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
        // Already logged in this session (for example, after a failed ACK IPC):
        // re-queue for ACK retry without logging a duplicate row.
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
    committedEntries: readonly Pick<LogEntry, 'id'>[],
    ackFn: (notices: RecoveryBackupNotice[]) => Promise<number>,
    includeAwaitingCommit: boolean
  ): Promise<FlushAckResult> => {
    if (pendingAckByKey.size === 0) {
      return { ackedCount: 0, evictedCount: 0, retriableFailure: false };
    }
    const presentIds = new Set(committedEntries.map((entry) => entry.id));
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
      if (!presentIds.has(tracked.entryId)) {
        // Evicted from the 500-entry activity log ring buffer before ACK:
        // do NOT acknowledge it so it remains pending in SQLite for future view.
        pendingAckByKey.delete(key);
        displayedByKey.delete(key);
        overflowKeys.add(key);
        evictedCount += 1;
        continue;
      }
      tracked.awaitingCommit = false;
      batchKeys.push(key);
      batchNotices.push(tracked.notice);
      inFlightAckKeys.add(key);
      pendingAckByKey.delete(key);
    }

    if (batchNotices.length === 0) {
      return { ackedCount: 0, evictedCount, retriableFailure: false };
    }

    try {
      await ackFn(batchNotices);
      for (const key of batchKeys) {
        inFlightAckKeys.delete(key);
        ackedKeys.add(key);
        overflowKeys.delete(key);
      }
      return {
        ackedCount: batchKeys.length,
        evictedCount,
        retriableFailure: false,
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
    flushCommittedAcks: (committedEntries, ackFn) =>
      flushInternal(committedEntries, ackFn, true),
    retryCommittedAcks: (committedEntries, ackFn) =>
      flushInternal(committedEntries, ackFn, false),
    getStateSnapshot: () => ({
      displayedCount: displayedByKey.size,
      ackedCount: ackedKeys.size,
      pendingAckCount: pendingAckByKey.size,
      overflowCount: overflowKeys.size,
    }),
  };
}
