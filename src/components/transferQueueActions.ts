// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)
//
// Pure state-transition helpers for the Transfer Queue (TQ-3 slice).
// Extracted from `useTransferQueue()` so the staging lifecycle can be unit
// tested under the vitest "pure-TS" project (no jsdom, no testing-library).
// The hook in `TransferQueue.tsx` wraps these into setState calls; the
// helpers themselves never touch React.
//
// Staging semantics (APPENDIX-TRANSFER-QUEUE `tasks/TQ-1_UX-spec.md`):
//
//   add(staged: true)  ->  STAGED
//   startAll()         ->  every STAGED entry transitions to PENDING (= QUEUED in the spec)
//   startStaged(id)    ->  just that entry transitions to PENDING
//   reorder(id, idx)   ->  STAGED entries can be re-ordered as a priority hint
//
// Reorder is a priority hint, not a strict sequence. The executor still runs
// `max_concurrent` transfers in parallel from PENDING; the reorder just
// influences the pick order. Entries that have already left STAGED cannot be
// re-prioritised (they are pinned in place by the executor).
//
// `pending` is the current code's term for what the UX spec calls QUEUED;
// keeping the existing string avoids a ripple-rename across the codebase
// while TQ-3 is gated OFF behind the auto-start setting (TQ-4 wiring).

import type { TransferItem, TransferStatus, TransferType } from './TransferQueue';

export interface NewQueueItem {
    filename: string;
    path: string;
    size: number;
    type: TransferType;
    options?: AddItemOptions;
}

export interface AddItemsEntry extends NewQueueItem {
    id: string;
}

export interface AddItemOptions {
    /** An AeroSync row registered from the complete plan before it starts. */
    plannedSync?: boolean;
    /** When true, the new entry lands in `staged` and waits for an explicit
     *  start (per-item or via `startAll`). Default false preserves the
     *  legacy "add and run" behaviour. */
    staged?: boolean;
    /** Optional explicit id; tests pass it in to keep assertions stable.
     *  Production code lets the hook generate one. */
    id?: string;
    /** TQ-7b: mark item as restored from a previous session journal. */
    restored?: boolean;
    /** Folder transfer flag (set at enqueue when known). */
    isFolder?: boolean;
    /** The account the row belongs to. Without it, the one in the window:
     *  what a batch adds after its start must carry the one it started for. */
    account?: number | null;
}

/** Apply a queue status transition. Kept pure so event-order races can be
 *  reproduced against the same transition used by the React hook. */
/** #591: a finished row stays finished. `completed` and `error` change only
 *  through an explicit retry, which resets the row to `pending` on its own
 *  path (`retryItem`, `retryAllFailed`). Without this a late event (a progress
 *  sample, a second start, an error for a file that already landed) reopened a
 *  settled row, and the queue showed a finished batch as still transferring. */
function isSettled(status: TransferStatus): boolean {
    return status === 'completed' || status === 'error';
}

export function updateTransferStatus(
    items: TransferItem[],
    id: string,
    status: TransferStatus,
    progress?: number,
    error?: string,
): TransferItem[] {
    const current = items.find(item => item.id === id);
    if (current && isSettled(current.status)) {
        // completed -> completed refreshes nothing worth a render; anything
        // else (reopen, flip to the other outcome, overwrite the first error
        // message) is refused.
        return items;
    }
    return items.map(item =>
        item.id === id
            ? {
                ...item,
                status,
                progress,
                error,
                speedBps: undefined,
                endTime: status === 'completed' || status === 'error' ? Date.now() : item.endTime,
            }
            : item,
    );
}

/** A row the user stopped: settled as an error and marked `cancelled`. The
 *  marker is what "Retry all failed" and the journal read; `label` is only
 *  the text the row shows, translated, and is never read back (row 140: an
 *  Italian "Annullato dall'utente" was retried and journaled as a failure).
 *  A row that already settled keeps its outcome, as in `updateTransferStatus`. */
export function cancelTransfer(items: TransferItem[], id: string, label: string): TransferItem[] {
    const current = items.find(item => item.id === id);
    if (current && isSettled(current.status)) return items;
    return items.map(item =>
        item.id === id
            ? {
                ...item,
                status: 'error' as TransferStatus,
                progress: undefined,
                error: label,
                cancelled: true,
                speedBps: undefined,
                endTime: Date.now(),
            }
            : item,
    );
}

/** Stop every row in one of `statuses` (the panel's Stop and Stop all). */
export function stopItems(
    items: TransferItem[],
    statuses: ReadonlyArray<TransferStatus>,
    label: string,
): TransferItem[] {
    return items.map(item =>
        statuses.includes(item.status)
            ? { ...item, status: 'error' as TransferStatus, error: label, cancelled: true, endTime: Date.now() }
            : item,
    );
}

/** Whether "Retry all failed" sends this row again: a failed one, not stopped
 *  by the user, that has an action to repeat. An AeroSync row and one a folder
 *  transfer added file by file have none: put back to pending, nothing would
 *  ever start them. */
export function retriedByRetryAll(item: TransferItem, canRetry: (id: string) => boolean): boolean {
    return item.status === 'error' && !!item.error && !item.cancelled && canRetry(item.id);
}

/** "Retry all failed": every row `retriedByRetryAll` names goes back to
 *  pending. Returns the new list and the ids requeued. */
export function retryAllFailed(items: TransferItem[], canRetry: (id: string) => boolean): { next: TransferItem[]; ids: string[] } {
    const ids: string[] = [];
    const next = items.map(item => {
        if (retriedByRetryAll(item, canRetry)) {
            ids.push(item.id);
            return {
                ...item,
                status: 'pending' as TransferStatus,
                restored: false,
                error: undefined,
                progress: undefined,
                startTime: Date.now(),
                groupStart: undefined,
                endTime: undefined,
            };
        }
        return item;
    });
    return { next, ids };
}

/** Live progress for one row: only a row still pending or transferring takes
 *  it (see `isSettled`). */
export function applyItemProgress(
    items: TransferItem[],
    id: string,
    progress: number,
    speedBps?: number,
): TransferItem[] {
    const current = items.find(item => item.id === id);
    if (!current || isSettled(current.status) || current.status === 'staged') return items;
    return items.map(item =>
        item.id === id
            ? { ...item, status: 'transferring' as TransferStatus, progress, speedBps, error: undefined }
            : item,
    );
}

/** #591: the queue row a `file_start` event belongs to.
 *
 *  A file-list batch registers its rows before the backend starts, keyed by
 *  the per-file event id (`<batchId>-<index>`): that row wins, so it is never
 *  duplicated or missed, whether the event arrives before the queue re-rendered
 *  the new rows or after the row settled. Without a registration (folder
 *  batches enqueue their rows lazily, on this very event) it is the pending row
 *  with the same name, path and direction, or `null` to create one.
 *  A restored row waits for Resume and may refer to a different server.
 *
 *  A registered row is returned without checking it still exists: if the user
 *  removed it between registration and this event, the queue updates are
 *  no-ops and no row is recreated for a file the user dropped from view. That
 *  is deliberate; the transfer itself still runs and is logged. */
export function rowForFileStart(
    registered: string | undefined,
    items: ReadonlyArray<Pick<TransferItem, 'id' | 'filename' | 'path' | 'status' | 'type' | 'restored'>>,
    file: { filename: string; path: string; type: TransferType },
): string | null {
    if (registered) return registered;
    const pending = items.find(item =>
        item.status === 'pending' && !item.restored
        && item.type === file.type
        && item.filename === file.filename
        && item.path === file.path);
    return pending ? pending.id : null;
}

function newQueueRow(entry: AddItemsEntry): TransferItem {
    return {
        id: entry.id,
        filename: entry.filename,
        path: entry.path,
        size: entry.size,
        type: entry.type,
        status: entry.options?.staged ? 'staged' : 'pending',
        startTime: Date.now(),
        restored: entry.options?.restored || undefined,
        isFolder: entry.options?.isFolder || undefined,
        isPlannedSync: entry.options?.plannedSync || undefined,
        account: entry.options?.account,
    };
}

/** Push a new item to the queue. Pure: returns a fresh array; never mutates
 *  the input. */
export function addItem(
    items: TransferItem[],
    id: string,
    filename: string,
    path: string,
    size: number,
    type: TransferType,
    options?: AddItemOptions,
): TransferItem[] {
    return [...items, newQueueRow({ id, filename, path, size, type, options })];
}

/** Register a complete plan with one state update. */
export function addItems(items: TransferItem[], entries: AddItemsEntry[]): TransferItem[] {
    return [...items, ...entries.map(newQueueRow)];
}

/** Files of a folder enter the queue one after the other: a pause this short
 *  between two rows is still the same group of transfers. */
const SAME_GROUP_GAP_MS = 10_000;

/** When the latest group of transfers in the queue began, and when it ended
 *  (`null` while a row waits or runs). Finished groups before it do not count,
 *  and neither do rows waiting for the user's Start or Resume. */
export function queueElapsedSpan(
    items: ReadonlyArray<Pick<TransferItem, 'status' | 'startTime' | 'endTime' | 'restored' | 'groupStart'>>,
): { startedAt: number | null; endedAt: number | null } {
    const spans: { start: number; end: number }[] = [];
    for (const { status, startTime, endTime, restored, groupStart } of items) {
        // `restored` goes with the Resume: a row still marked never started.
        if (startTime === undefined || status === 'staged' || restored) continue;
        spans.push({ start: groupStart ?? startTime, end: isSettled(status) ? endTime ?? startTime : Infinity });
    }
    spans.sort((a, b) => a.start - b.start);
    let startedAt: number | null = null;
    let end = -Infinity;
    for (const span of spans) {
        if (startedAt === null || span.start > end + SAME_GROUP_GAP_MS) startedAt = span.start;
        end = Math.max(end, span.end);
    }
    return { startedAt, endedAt: Number.isFinite(end) ? end : null };
}

/** The queue without the rows `gone` names. While a group runs, the rows of it
 *  that stay remember when it began: the first one may be the one that goes.
 *  `mine`: the rows of the account in the window, which are counted together. */
export function dropRows(
    items: TransferItem[],
    gone: (item: TransferItem) => boolean,
    mine: (item: TransferItem) => boolean = () => true,
): TransferItem[] {
    const { startedAt, endedAt } = queueElapsedSpan(items.filter(mine));
    const kept = items.filter(item => !gone(item));
    if (startedAt === null || endedAt !== null) return kept;
    return kept.map(item => (item.status === 'pending' || item.status === 'transferring') && !item.restored && mine(item)
        ? { ...item, groupStart: startedAt }
        : item);
}

/** The title counter uses a run's complete plan when one is active. Other
 * folder batches keep the fixed total supplied by their backend snapshot. */
export function queueDisplayCounts(
    items: TransferItem[],
    snapshot: { completed: number; total: number } | null | undefined,
    transferringCount: number,
): { completed: number; total: number } {
    const plannedActive = items.some(item => item.isPlannedSync
        && (item.status === 'pending' || item.status === 'transferring'));
    if (!plannedActive && snapshot && transferringCount > 0 && snapshot.total > 0) {
        return { completed: Math.min(snapshot.completed, snapshot.total), total: snapshot.total };
    }
    return {
        completed: items.reduce((count, item) => count + (item.status === 'completed' ? 1 : 0), 0),
        total: items.length,
    };
}

/** Transition every STAGED entry to PENDING in current order. No-op when no
 *  staged entries exist. */
export function startAll(items: TransferItem[]): TransferItem[] {
    if (!items.some(i => i.status === 'staged')) return items;
    return items.map(item =>
        item.status === 'staged'
            ? { ...item, status: 'pending' as TransferStatus, startTime: Date.now() }
            : item,
    );
}

/** Transition a single STAGED entry to PENDING. Other statuses are left
 *  alone (idempotent for already-pending; ignored for terminal states). */
export function startStaged(items: TransferItem[], id: string): TransferItem[] {
    return items.map(item =>
        item.id === id && item.status === 'staged'
            ? { ...item, status: 'pending' as TransferStatus, startTime: Date.now() }
            : item,
    );
}

/** Drop an item from the queue regardless of status. STAGED entries can be
 *  pruned freely; entries the executor has picked up still get removed from
 *  the in-memory list (cancellation of the in-flight transfer is the
 *  caller's responsibility via the cancel_flag). */
export function removeItem(items: TransferItem[], id: string): TransferItem[] {
    return dropRows(items, item => item.id === id);
}

/** Move the item identified by `fromId` to `toIndex` (0-based, clamped to
 *  the array bounds). Reorder is only valid while the item is STAGED; once
 *  it has been picked up by the executor it stays in place (see UX spec
 *  section 8). When the item is not staged the queue is returned unchanged.
 *  The helper preserves the position of every non-staged entry. */
export function reorder(
    items: TransferItem[],
    fromId: string,
    toIndex: number,
): TransferItem[] {
    const fromIdx = items.findIndex(i => i.id === fromId);
    if (fromIdx === -1) return items;
    if (items[fromIdx].status !== 'staged') return items;

    const clamped = Math.max(0, Math.min(toIndex, items.length - 1));
    if (clamped === fromIdx) return items;

    const next = items.slice();
    const [moved] = next.splice(fromIdx, 1);
    next.splice(clamped, 0, moved);
    return next;
}

/** Count staged entries. Useful for the "Start all" button enable state and
 *  for header badges ("{N} staged"). */
export function stagedCount(items: TransferItem[]): number {
    let n = 0;
    for (const item of items) {
        if (item.status === 'staged') n++;
    }
    return n;
}

/** Snapshot of every status's population, for header badges and tests. */
export interface StatusCounts {
    staged: number;
    pending: number;
    transferring: number;
    completed: number;
    error: number;
}

export function statusCounts(items: TransferItem[]): StatusCounts {
    const counts: StatusCounts = {
        staged: 0,
        pending: 0,
        transferring: 0,
        completed: 0,
        error: 0,
    };
    for (const item of items) {
        counts[item.status]++;
    }
    return counts;
}

// ---- TQ-7c: startup resume-queue prompt helpers ----

/** Whether a queue row represents work that can be interrupted by quitting
 *  (actively transferring, or queued by the user; excludes staged entries and
 *  idle journal-restored entries that have not been retried or resumed). */
export function isInterruptibleTransfer(
    item: Pick<TransferItem, 'status' | 'restored'>,
): boolean {
    return item.status === 'transferring' || (item.status === 'pending' && !item.restored);
}

/** Pending items restored from the journal after restart (banner target). */
export function listRestoredPendingIds(items: ReadonlyArray<TransferItem>): string[] {
    const ids: string[] = [];
    for (const item of items) {
        if (item.restored && item.status === 'pending') ids.push(item.id);
    }
    return ids;
}

/** Clear the `restored` badge so the startup banner hides after Resume all. */
export function clearRestoredFlags(
    items: TransferItem[],
    ids?: ReadonlyArray<string>,
): TransferItem[] {
    const only = ids ? new Set(ids) : null;
    let changed = false;
    const next = items.map((item) => {
        if (!item.restored) return item;
        if (only && !only.has(item.id)) return item;
        changed = true;
        // It starts now, not when the app opened: the elapsed time counts from here.
        return { ...item, restored: false, startTime: Date.now() };
    });
    return changed ? next : items;
}

/**
 * Drop restored-and-still-pending items (Discard on the startup banner).
 * Returns the pruned queue and the removed ids (for descriptor/callback cleanup).
 */
export function removeRestoredPending(items: TransferItem[]): {
    next: TransferItem[];
    removedIds: string[];
} {
    const removedIds: string[] = [];
    const next = items.filter((item) => {
        if (item.restored && item.status === 'pending') {
            removedIds.push(item.id);
            return false;
        }
        return true;
    });
    return removedIds.length === 0 ? { next: items, removedIds } : { next, removedIds };
}

/** Minimal shape of the real aggregate byte snapshot the footer bar needs
 *  (#364). `BatchProgressSnapshot` from `useTransferEvents` is structurally
 *  assignable to it, but the helper stays free of any React/tauri import so it
 *  runs under the pure-TS vitest project. */
export interface FooterBatchBytes {
    bytes_total: number;
    bytes_transferred: number;
    total: number;
    completed: number;
}

/** #364: compute the Transfer Queue footer aggregate percentage.
 *
 *  The footer historically drove the bar from an item-count "wave"
 *  (`waveDone / waveTotal`). For a folder/batch transfer that denominator is
 *  wrong mid-batch: queue items are enqueued LAZILY on `file_start`, so
 *  `items.length` excludes not-yet-started files and the wave pegs the bar near
 *  100% almost immediately. The backend already knows the true total upfront
 *  (`bytes_total` is fixed from the pre-scan), so when a batch snapshot is live
 *  AND items are still transferring we drive the bar from real bytes. If the
 *  backend reports no byte totals (e.g. a count-only batch) we fall back to its
 *  completed/total file counts, then finally to the item-count wave for
 *  single-file / non-batch transfers.
 *
 *  Always returns a value clamped to 0..100. */
export function computeFooterPercentage(
    waveTotal: number,
    waveDone: number,
    transferringCount: number,
    batchSnapshot: FooterBatchBytes | null | undefined,
): number {
    const clamp = (n: number) => Math.max(0, Math.min(100, n));
    const snap = batchSnapshot;
    const realPct = snap && transferringCount > 0
        ? (snap.bytes_total > 0
            ? (snap.bytes_transferred / snap.bytes_total) * 100
            : (snap.total > 0 ? (snap.completed / snap.total) * 100 : null))
        : null;
    if (realPct !== null && Number.isFinite(realPct)) return clamp(realPct);
    return waveTotal > 0 ? clamp((waveDone / waveTotal) * 100) : 0;
}

/** #591: the queue callbacks of ONE file batch (several plain files sent to
 *  the backend together).
 *
 *  With auto-start OFF every row is staged, and pressing Start flips them all
 *  to pending in one update: the App effect then calls every row's callback in
 *  the same tick. Those calls must produce ONE backend batch, not one batch
 *  plus a second copy of each file. A row's later Retry re-sends just that
 *  file. */
export interface FileBatchDispatcher {
    /** Send every row still in the queue as one batch. */
    launchAll(userAction?: boolean): Promise<void>;
    /** The callback to register for a queue row. */
    callbackFor(id: string): () => void;
}

/**
 * A Start of staged rows or a Retry is a new request, as a new transfer is: a
 * Stop pressed before it must not cancel it. The flags are re-armed when the
 * user acts, not inside the runner, so a Stop pressed during this run still
 * keeps the files after it from starting.
 */
/**
 * The dispatch check of a queue row's Start or Retry, which is a new gesture
 * of the user's: it takes the Stop count when the gesture starts, so a Stop of
 * the batch made before it does not cancel it, and a Stop during it still
 * does. Runs `onTarget` first, as the batch's own check does.
 */
export function dispatchGuardForGesture(
    onTarget: () => void,
    stopCount: { current: number },
): () => void {
    const stops = stopCount.current;
    return () => {
        onTarget();
        if (stopCount.current !== stops) throw new Error('Transfer cancelled');
    };
}

export function rearmedOnUserAction(
    cancel: { batchCancelled: { current: boolean }; cancelLevel: { current: number } },
    callback: () => void,
): () => void {
    return () => {
        cancel.batchCancelled.current = false;
        cancel.cancelLevel.current = 0;
        callback();
    };
}

export function createFileBatchDispatcher<E>(options: {
    ids: readonly string[];
    entries: readonly E[];
    /** Runs the given entries; resolves with the ids of the files that landed. */
    run: (entries: E[], ids: string[], userAction: boolean) => Promise<ReadonlySet<string>>;
    /** Current queue status of a row, `undefined` once the row was removed. */
    statusOf: (id: string) => string | undefined;
    /** Auto-start OFF: the first callback sends the whole batch. */
    firstStartRunsAll: boolean;
    /** Taken at a callback that has to wait for its file; the answer says
     *  whether that click still counts when its turn comes. */
    gesture?: () => () => boolean;
    /** A row whose click no longer counts: it is not sent, and still waits. */
    expired?: (id: string) => void;
}): FileBatchDispatcher {
    const index = new Map(options.ids.map((id, i) => [id, i]));
    const fired = { all: !options.firstStartRunsAll };
    // Rows whose file is being sent right now, and rows whose callback came
    // while they were (a same-tick Start, or a Retry pressed mid-batch).
    const inFlight = new Set<string>();
    const deferred = new Map<string, () => boolean>();

    const launch = async (ids: string[], userAction: boolean): Promise<void> => {
        if (ids.length === 0) return;
        // Marked before the first await, so a callback in the same tick sees it.
        for (const id of ids) inFlight.add(id);
        let landed: ReadonlySet<string> = new Set();
        try {
            landed = await options.run(ids.map(id => options.entries[index.get(id)!]), ids, userAction);
        } finally {
            for (const id of ids) inFlight.delete(id);
            // A deferred row goes again only if its file did NOT land and the
            // row still waits: that is a Retry pressed while the batch ran.
            // A file that landed is never sent twice.
            const again = ids.filter(id =>
                deferred.has(id) && !landed.has(id) && options.statusOf(id) === 'pending');
            const counts = new Set(again.filter(id => deferred.get(id)!()));
            for (const id of ids) deferred.delete(id);
            for (const id of again) {
                if (counts.has(id)) void launch([id], true);
                else options.expired?.(id);
            }
        }
    };

    const launchAll = (userAction = false) => {
        fired.all = true;
        // Pruning applies to staged rows only: with auto-start ON the rows were
        // added a moment ago and the queue snapshot may not list them yet.
        const ids = options.firstStartRunsAll
            ? options.ids.filter(id => options.statusOf(id) !== undefined)
            : options.ids;
        return launch(ids.filter(id => !inFlight.has(id)), userAction);
    };

    return {
        launchAll,
        callbackFor: (id: string) => () => {
            if (!index.has(id)) return;
            if (!fired.all) {
                void launchAll(true);
                return;
            }
            if (inFlight.has(id)) {
                deferred.set(id, options.gesture?.() ?? (() => true));
                return;
            }
            void launch([id], true);
        },
    };
}
