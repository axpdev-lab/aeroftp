// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, it, expect } from 'vitest';
import {
  createRecoveryNoticeAckDriver,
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

function makeManualTimers() {
  let nextId = 1;
  const scheduled = new Map<number, () => void>();
  return {
    scheduleTimer: (fn: () => void) => {
      const id = nextId;
      nextId += 1;
      scheduled.set(id, fn);
      return id as unknown as ReturnType<typeof setTimeout>;
    },
    clearTimer: (handle: ReturnType<typeof setTimeout>) => {
      scheduled.delete(handle as unknown as number);
    },
    scheduledCount: () => scheduled.size,
    fireAll: () => {
      const callbacks = Array.from(scheduled.values());
      scheduled.clear();
      for (const cb of callbacks) cb();
    },
  };
}

describe('createRecoveryNoticeSession & AckDriver (R5-4)', () => {
  it('enforces a shared 200-notice window budget across 505 notices, keeps overflow pending in SQLite, and resumes on UI reopen', async () => {
    const dbPending = new Map<string, RecoveryBackupNotice>();
    for (const n of makeNotices(505)) {
      dbPending.set(`${n.originalPath}\0${n.backupPath}`, n);
    }
    const ackFromDb = async (
      notices: RecoveryBackupNotice[]
    ): Promise<RecoveryBackupNotice[]> => {
      const confirmed: RecoveryBackupNotice[] = [];
      for (const n of notices) {
        if (dbPending.delete(`${n.originalPath}\0${n.backupPath}`)) {
          confirmed.push(n);
        }
      }
      return confirmed;
    };

    // Window 1: all 505 notices arrive -> only 200 logged & ACKed after commit.
    const log1 = makeDeferredActivityLog();
    const session1 = createRecoveryNoticeSession();
    session1.ingest(Array.from(dbPending.values()), log1);
    const res1 = await session1.flushCommittedAcks(log1.commit(), ackFromDb);

    expect(res1.ackedCount).toBe(MAX_RECOVERY_NOTICES_PER_WINDOW);
    expect(res1.retriableFailure).toBe(false);
    expect(session1.getStateSnapshot().displayedCount).toBe(
      MAX_RECOVERY_NOTICES_PER_WINDOW
    );
    expect(session1.getStateSnapshot().ackedCount).toBe(
      MAX_RECOVERY_NOTICES_PER_WINDOW
    );
    expect(session1.getStateSnapshot().overflowCount).toBe(305);
    expect(dbPending.size).toBe(305);
    expect(
      log1
        .getCommittedEntries()
        .some((e) =>
          e.message.includes(
            '+305 additional preserved backup notice(s) remain pending'
          )
        )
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
        return notices;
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
        return notices;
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
    const ack = async (batch: RecoveryBackupNotice[]) => {
      acked.push(...batch);
      return batch;
    };
    const first = await session.flushCommittedAcks(log.commit(), ack);
    // One snapshot without them does not yet prove that they were evicted.
    expect(first.evictedCount).toBe(0);
    const second = await session.flushCommittedAcks(log.commit(), ack);

    // Only the 5 notices still visible in the ring buffer may be ACKed;
    // the 5 evicted notices remain unacknowledged in SQLite for future view.
    expect(first.ackedCount).toBe(5);
    expect(second.ackedCount).toBe(0);
    expect(second.evictedCount).toBe(5);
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

  it('acknowledges a notice logged between a React commit and its effect', async () => {
    const log = makeDeferredActivityLog();
    const session = createRecoveryNoticeSession();
    const ack = async (batch: RecoveryBackupNotice[]) => batch;

    // React has committed this snapshot, its effect has not run yet.
    log.log('UPLOAD', 'before the notice', 'success');
    const committedBefore = log.commit();
    session.ingest(makeNotices(1, 'late'), log);

    // The effect runs, twice under StrictMode, with the snapshot from before.
    await session.flushCommittedAcks(committedBefore, ack);
    const early = await session.flushCommittedAcks(committedBefore, ack);
    expect(early).toEqual({ ackedCount: 0, evictedCount: 0, retriableFailure: false });
    expect(session.getStateSnapshot().overflowCount).toBe(0);

    const res = await session.flushCommittedAcks(log.commit(), ack);
    expect(res.ackedCount).toBe(1);

    // Known as displayed: the same notice again adds no row.
    const rows = log.getTotalLogCalls();
    session.ingest(makeNotices(1, 'late'), log);
    expect(log.getTotalLogCalls()).toBe(rows);
  });

  it('writes the overflow summary again after the log has dropped its row', async () => {
    const log = makeDeferredActivityLog();
    const session = createRecoveryNoticeSession(1);
    const ack = async (batch: RecoveryBackupNotice[]) => batch;
    const summaries = (entries: readonly LogEntry[]) =>
      entries.filter((e) => e.message.includes('additional preserved backup'));

    session.ingest(makeNotices(3, 'first'), log);
    await session.flushCommittedAcks(log.commit(), ack);
    expect(summaries(log.getCommittedEntries())).toHaveLength(1);

    for (let i = 0; i < ACTIVITY_LOG_RING_CAP; i += 1) {
      log.log('UPLOAD', `AeroCloud upload #${i}`, 'success');
    }
    await session.flushCommittedAcks(log.commit(), ack);
    expect(summaries(log.getCommittedEntries())).toHaveLength(0);

    session.ingest(makeNotices(2, 'second'), log);
    const shown = summaries(log.commit());
    expect(shown).toHaveLength(1);
    expect(shown[0].message).toContain('+4 additional');

    // While its row is there, the summary is updated in place.
    session.ingest(makeNotices(1, 'third'), log);
    const updated = summaries(log.commit());
    expect(updated).toHaveLength(1);
    expect(updated[0].message).toContain('+5 additional');
  });

  it('keeps unconfirmed fallback notices and partial-batch remainders pending for retry without duplicating log rows (P2-2)', async () => {
    const log = makeDeferredActivityLog();
    const session = createRecoveryNoticeSession();
    const [noticeA, noticeB] = makeNotices(2, 'partial');

    session.ingest([noticeA, noticeB], log);
    const committed = log.commit();
    const initialLogCalls = log.getTotalLogCalls();

    // Case 1: Backend confirms 0 rows (e.g. fallback notices not yet persisted in SQLite).
    const zeroRes = await session.flushCommittedAcks(committed, async () => []);
    expect(zeroRes.ackedCount).toBe(0);
    expect(zeroRes.retriableFailure).toBe(true);
    expect(session.getStateSnapshot().ackedCount).toBe(0);
    expect(session.getStateSnapshot().pendingAckCount).toBe(2);

    // Case 2: Backend confirms ONLY noticeA (partial batch); noticeB stays pending.
    const sentBatches: string[][] = [];
    const partialRes = await session.retryCommittedAcks(
      committed,
      async (batch) => {
        sentBatches.push(batch.map((n) => n.originalPath));
        return batch.filter((n) => n.originalPath === noticeA.originalPath);
      }
    );
    expect(partialRes.ackedCount).toBe(1);
    expect(partialRes.retriableFailure).toBe(true);
    expect(session.getStateSnapshot().ackedCount).toBe(1);
    expect(session.getStateSnapshot().pendingAckCount).toBe(1);

    // Re-receiving both notices must NOT duplicate log rows and only retries noticeB.
    const reingest = session.ingest([noticeA, noticeB], log);
    expect(log.getTotalLogCalls()).toBe(initialLogCalls);
    expect(reingest.requeuedCommittedCount).toBe(1);

    // Case 3: noticeB is now persisted in SQLite and confirmed on retry.
    const finalRes = await session.retryCommittedAcks(
      committed,
      async (batch) => {
        sentBatches.push(batch.map((n) => n.originalPath));
        return batch;
      }
    );
    expect(finalRes.ackedCount).toBe(1);
    expect(finalRes.retriableFailure).toBe(false);
    expect(sentBatches).toEqual([
      ['partial_0.txt', 'partial_1.txt'],
      ['partial_1.txt'],
    ]);
    expect(session.getStateSnapshot().ackedCount).toBe(2);
    expect(session.getStateSnapshot().pendingAckCount).toBe(0);
  });

  it('schedules retry timer even when activityLog.entries updates while an ACK is in flight, centralizes onRequeuedCommitted retries, and cleans up on dispose (P2-1)', async () => {
    const log = makeDeferredActivityLog();
    const session = createRecoveryNoticeSession();
    const timers = makeManualTimers();
    const [notice] = makeNotices(1, 'inflight');

    let rejectFirstAck!: (err: Error) => void;
    let ackCalls = 0;
    let shouldFail = true;

    const driver = createRecoveryNoticeAckDriver({
      session,
      scheduleTimer: timers.scheduleTimer,
      clearTimer: timers.clearTimer,
      ackFn: (batch) => {
        ackCalls += 1;
        if (ackCalls === 1) {
          return new Promise<RecoveryBackupNotice[]>((_, reject) => {
            rejectFirstAck = reject;
          });
        }
        if (shouldFail) {
          return Promise.reject(new Error('transient IPC error'));
        }
        return Promise.resolve(batch);
      },
    });
    driver.activate();

    // 1. Ingest and commit notice -> first ACK starts and remains in flight.
    session.ingest([notice], log);
    const firstCommit = log.commit();
    const firstPromise = driver.onCommittedEntries(firstCommit);
    expect(ackCalls).toBe(1);
    expect(session.getStateSnapshot().inFlightAckCount).toBe(1);

    // 2. While first ACK is STILL in flight, another activity log entry commits
    //    (simulating React re-running `useEffect([activityLog.entries])`).
    log.log('UPLOAD', 'unrelated upload during in-flight ACK', 'success');
    const secondCommit = log.commit();
    await driver.onCommittedEntries(secondCommit);
    expect(ackCalls).toBe(1);

    // 3. First ACK now fails: retry timer MUST still be scheduled (not lost to
    //    effect cleanup).
    rejectFirstAck(new Error('IPC busy'));
    await firstPromise;
    expect(session.getStateSnapshot().pendingAckCount).toBe(1);
    expect(driver.hasPendingRetryTimer()).toBe(true);
    expect(timers.scheduledCount()).toBe(1);

    // 4. Timer fires while IPC still fails -> centralized retry re-arms timer.
    timers.fireAll();
    await Promise.resolve();
    await Promise.resolve();
    expect(ackCalls).toBe(2);
    expect(driver.hasPendingRetryTimer()).toBe(true);

    // 5. IPC recovers -> next timer fire settles ACK and clears timer.
    shouldFail = false;
    timers.fireAll();
    await Promise.resolve();
    await Promise.resolve();
    expect(ackCalls).toBe(3);
    expect(session.getStateSnapshot().ackedCount).toBe(1);
    expect(session.getStateSnapshot().pendingAckCount).toBe(0);
    expect(driver.hasPendingRetryTimer()).toBe(false);

    // 6. Centralized retry from `onRequeuedCommitted` also arms timer and
    //    `dispose()` cancels it strictly on unmount.
    const [notice2] = makeNotices(1, 'requeue');
    session.ingest([notice2], log);
    const commit2 = log.commit();
    shouldFail = true;
    await driver.onCommittedEntries(commit2);
    expect(driver.hasPendingRetryTimer()).toBe(true);
    driver.dispose();
    expect(driver.hasPendingRetryTimer()).toBe(false);
    expect(timers.scheduledCount()).toBe(0);
  });
});
