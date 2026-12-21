// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, it, expect } from 'vitest';
import {
  createRecoveryNoticeSession,
  MAX_RECOVERY_NOTICES_PER_WINDOW,
  type RecoveryBackupNotice,
} from './cloudRecoveryNotices';
import type { LogEntry, OperationStatus, OperationType } from './useActivityLog';

const ACTIVITY_LOG_RING_CAP = 500;

/**
 * Mirrors React `useActivityLog`'s deferred state commit: `log()` and
 * `updateEntry()` enqueue updates into `pendingEntries`, while `getCommittedEntries()`
 * keeps returning the previous snapshot until `commit()` is called (matching
 * `useEffect([activityLog.entries])`).
 */
function makeDeferredActivityLog() {
  let seq = 0;
  let committedEntries: LogEntry[] = [];
  let pendingEntries: LogEntry[] = [];
  let totalLogCalls = 0;

  const log = (
    operation: OperationType,
    message: string,
    status: OperationStatus = 'success',
    details?: string
  ): string => {
    totalLogCalls += 1;
    seq += 1;
    const id = `log_${seq}`;
    pendingEntries = [
      ...pendingEntries,
      { id, timestamp: new Date(), operation, status, message, details },
    ];
    if (pendingEntries.length > ACTIVITY_LOG_RING_CAP) {
      pendingEntries = pendingEntries.slice(-ACTIVITY_LOG_RING_CAP);
    }
    return id;
  };

  const updateEntry = (
    id: string,
    updates: Partial<Pick<LogEntry, 'status' | 'message' | 'details'>>
  ): void => {
    pendingEntries = pendingEntries.map((e) =>
      e.id === id ? { ...e, ...updates } : e
    );
  };

  const commit = (): LogEntry[] => {
    committedEntries = pendingEntries.slice();
    return committedEntries;
  };

  return {
    log,
    updateEntry,
    commit,
    getCommittedEntries: () => committedEntries,
    getTotalLogCalls: () => totalLogCalls,
  };
}

function makeNotices(count: number, prefix = 'file'): RecoveryBackupNotice[] {
  return Array.from({ length: count }, (_, i) => ({
    originalPath: `${prefix}_${i}.txt`,
    backupPath: `/cloud/.aeroftp_bak_${prefix}_${i}.aerotmp`,
  }));
}

describe('createRecoveryNoticeSession (R5-4)', () => {
  it('enforces a shared 200-notice window budget across 505 notices, keeps overflow pending in SQLite, and resumes on UI reopen', async () => {
    const dbPending = new Map<string, RecoveryBackupNotice>();
    for (const n of makeNotices(505)) {
      dbPending.set(`${n.originalPath}\0${n.backupPath}`, n);
    }
    const ackFromDb = async (notices: RecoveryBackupNotice[]): Promise<number> => {
      let removed = 0;
      for (const n of notices) {
        if (dbPending.delete(`${n.originalPath}\0${n.backupPath}`)) {
          removed += 1;
        }
      }
      return removed;
    };

    // Window 1: all 505 notices arrive -> only 200 logged & ACKed after commit.
    const log1 = makeDeferredActivityLog();
    const session1 = createRecoveryNoticeSession();
    session1.ingest(Array.from(dbPending.values()), log1);
    const res1 = await session1.flushCommittedAcks(log1.commit(), ackFromDb);

    expect(res1.ackedCount).toBe(MAX_RECOVERY_NOTICES_PER_WINDOW);
    expect(res1.retriableFailure).toBe(false);
    expect(session1.getStateSnapshot().displayedCount).toBe(MAX_RECOVERY_NOTICES_PER_WINDOW);
    expect(session1.getStateSnapshot().ackedCount).toBe(MAX_RECOVERY_NOTICES_PER_WINDOW);
    expect(session1.getStateSnapshot().overflowCount).toBe(305);
    expect(dbPending.size).toBe(305);
    expect(
      log1
        .getCommittedEntries()
        .some((e) => e.message.includes('+305 additional preserved backup notice(s) remain pending'))
    ).toBe(true);

    // Window 2 (UI reopen): next 200 displayed & ACKed, 105 remain pending.
    const log2 = makeDeferredActivityLog();
    const session2 = createRecoveryNoticeSession();
    session2.ingest(Array.from(dbPending.values()), log2);
    await session2.flushCommittedAcks(log2.commit(), ackFromDb);
    expect(session2.getStateSnapshot().ackedCount).toBe(200);
    expect(dbPending.size).toBe(105);

    // Window 3 (UI reopen): final 105 displayed & ACKed, 0 remain pending.
    const log3 = makeDeferredActivityLog();
    const session3 = createRecoveryNoticeSession();
    session3.ingest(Array.from(dbPending.values()), log3);
    await session3.flushCommittedAcks(log3.commit(), ackFromDb);
    expect(session3.getStateSnapshot().ackedCount).toBe(105);
    expect(dbPending.size).toBe(0);
  });

  it('shares the budget across all three concurrent sources, deduplicates before budgeting, and retries failed ACKs without duplicating log rows', async () => {
    const log = makeDeferredActivityLog();
    const session = createRecoveryNoticeSession();

    const sourceA = makeNotices(120, 'shared');
    const sourceB = [...sourceA.slice(0, 60), ...makeNotices(100, 'complete')]; // 60 dupes + 100 new
    const sourceC = [...sourceB.slice(80, 120), ...makeNotices(50, 'mount')]; // 40 dupes + 50 new
    // Total distinct notices = 120 + 100 + 50 = 270 -> 200 displayed, 70 overflow.

    session.ingest(sourceA, log);
    session.ingest(sourceB, log);
    session.ingest(sourceC, log);

    // Before React commits, retryCommittedAcks must NEVER misclassify brand-new
    // `awaitingCommit` entries as evicted.
    let preCommitAckCalls = 0;
    const preCommitRes = await session.retryCommittedAcks(
      log.getCommittedEntries(),
      async (notices) => {
        preCommitAckCalls += 1;
        return notices.length;
      }
    );
    expect(preCommitAckCalls).toBe(0);
    expect(preCommitRes.evictedCount).toBe(0);
    expect(session.getStateSnapshot().displayedCount).toBe(200);
    expect(session.getStateSnapshot().overflowCount).toBe(70);

    // Commit React state: 200 individual rows + 1 synthetic overflow summary row.
    const committed = log.commit();
    expect(committed.length).toBe(201);

    // First ACK attempt fails (IPC error): notices stay displayed with NO duplicate rows.
    let ackAttempts = 0;
    const acked: RecoveryBackupNotice[] = [];
    const failedRes = await session.flushCommittedAcks(committed, async () => {
      ackAttempts += 1;
      throw new Error('IPC unavailable');
    });
    expect(ackAttempts).toBe(1);
    expect(failedRes.retriableFailure).toBe(true);
    expect(session.getStateSnapshot().ackedCount).toBe(0);
    expect(session.getStateSnapshot().pendingAckCount).toBe(200);

    // Re-ingest overlapping events before retry: zero duplicate log entries added,
    // and requeuedCommittedCount signals safe retry against committed entries.
    const countBeforeRetry = log.getTotalLogCalls();
    const reingestRes = session.ingest(sourceA, log);
    expect(log.getTotalLogCalls()).toBe(countBeforeRetry);
    expect(reingestRes.requeuedCommittedCount).toBe(120);

    // Retry ACK succeeds cleanly without duplicating log rows.
    const retryRes = await session.retryCommittedAcks(
      log.getCommittedEntries(),
      async (notices) => {
        ackAttempts += 1;
        acked.push(...notices);
        return notices.length;
      }
    );
    expect(ackAttempts).toBe(2);
    expect(retryRes.ackedCount).toBe(200);
    expect(retryRes.retriableFailure).toBe(false);
    expect(acked.length).toBe(200);
    expect(session.getStateSnapshot().ackedCount).toBe(200);
    expect(session.getStateSnapshot().pendingAckCount).toBe(0);
  });

  it('never acknowledges notices evicted from the 500-entry activity log ring buffer before React commit', async () => {
    const log = makeDeferredActivityLog();
    const session = createRecoveryNoticeSession();

    const notices = makeNotices(10, 'evicted');
    session.ingest(notices, log);

    // Flood 495 unrelated activity entries before commit so the first 5 notices
    // are evicted from the 500-entry ring buffer before flushCommittedAcks runs.
    for (let i = 0; i < 495; i += 1) {
      log.log('UPLOAD', `AeroCloud upload #${i}`, 'success');
    }

    const acked: RecoveryBackupNotice[] = [];
    const res = await session.flushCommittedAcks(log.commit(), async (batch) => {
      acked.push(...batch);
      return batch.length;
    });

    // Only the 5 notices still visible in the ring buffer may be ACKed;
    // the 5 evicted notices remain unacknowledged in SQLite for future view.
    expect(res.ackedCount).toBe(5);
    expect(res.evictedCount).toBe(5);
    expect(acked.map((n) => n.originalPath)).toEqual([
      'evicted_5.txt',
      'evicted_6.txt',
      'evicted_7.txt',
      'evicted_8.txt',
      'evicted_9.txt',
    ]);
    expect(session.getStateSnapshot().ackedCount).toBe(5);
    expect(session.getStateSnapshot().overflowCount).toBe(5);
  });
});
