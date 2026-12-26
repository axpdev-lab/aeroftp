// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
//
// Pure helpers for TQ-7b: map UI transfer-queue state to the TQ-7a journal
// DTO (snake_case, matching transfer_queue_journal.rs) and back. No I/O.

import { isWindowsLocalPath, normalizeLocalPath } from './localPath';

import type { TransferItem, TransferStatus, TransferType } from '../components/TransferQueue';
import type { QuickConnectServer } from './quickConnectServer';

/** Journal direction values (serde rename_all = "snake_case"). */
export type JournalDirection = 'upload' | 'download';

/** Journal status values (serde rename_all = "snake_case"). */
export type JournalStatus =
    | 'pending'
    | 'in_progress'
    | 'completed'
    | 'failed'
    | 'cancelled';

/**
 * Side-map fields captured at enqueue time. TransferItem only has a single
 * `path`, so local/remote/profile must live here for re-execution after restart.
 */
export interface JournalDescriptorFields {
    direction: JournalDirection;
    local_path: string;
    remote_path: string;
    profile_id: string | null;
    filename: string;
    size: number;
    is_folder: boolean;
    /** The server of a quick connect (`profile_id` null), once it is known. */
    server?: QuickConnectServer;
}

/** Full journal entry as accepted by save_transfer_queue_journal_cmd. */
export interface TransferQueueJournalEntryDto {
    id: string;
    direction: JournalDirection;
    local_path: string;
    remote_path: string;
    profile_id: string | null;
    filename: string;
    size: number;
    is_folder: boolean;
    status: JournalStatus;
    attempts: number;
    last_error?: string;
    server?: QuickConnectServer;
}

/** Answer of load_transfer_queue_journal_cmd. */
export interface RestoredQueueDto {
    /** The account the rows belong to, `null` without accounts. */
    account: number | null;
    /** When that account was created. A save names it back: an import can give
     *  the same id to another account. */
    created: number | null;
    entries: TransferQueueJournalEntryDto[];
    /** How many of `entries`, the last ones, were queued before there was an
     *  account: a window that was open then already shows them. */
    local: number;
    /** Rows of an older version set aside: nothing says where they go. */
    refused: number;
    /** Why the journal was not read: nothing may be saved over it. */
    problem: string | null;
}

/**
 * The entries a window does not show yet, once the rows it queued before the
 * first account (`shown`) are of that account. The last `local` entries are
 * those rows. Only one answer says so, and another can overtake it: each row
 * then takes out the last entry of its own transfer.
 */
export function entriesNotShown(
    entries: TransferQueueJournalEntryDto[],
    local: number,
    shown: JournalDescriptorFields[],
): TransferQueueJournalEntryDto[] {
    if (local > 0) return entries.slice(0, entries.length - local);
    const rows = [...shown];
    const kept: TransferQueueJournalEntryDto[] = [];
    for (let i = entries.length - 1; i >= 0; i--) {
        const entry = entries[i];
        // Not the id: a row restored in this window has another one.
        const row = rows.findIndex(r => r.direction === entry.direction && r.local_path === entry.local_path
            && r.remote_path === entry.remote_path && r.profile_id === entry.profile_id
            && r.server?.target === entry.server?.target);
        if (row >= 0) rows.splice(row, 1);
        else kept.unshift(entry);
    }
    return kept;
}

/**
 * True when a backend error is a cancel: the Rust transfer layer's own English
 * text ("Transfer cancelled"), read by the catch blocks that turn a stopped
 * batch's error into a cancelled row. A queue row is never classified by its
 * text: a stopped row carries `cancelled` (see `cancelTransfer`).
 */
export function isCancelledTransferError(error: string | undefined): boolean {
    if (!error) return false;
    const lower = error.toLowerCase();
    return lower.includes('stopped by user') || lower.includes('cancel');
}

/**
 * Map UI TransferStatus (+ the row's cancel marker) to journal QueueItemStatus.
 * staged|pending -> pending; transferring -> in_progress; completed -> completed;
 * error the user stopped -> cancelled; other error -> failed. The error text is
 * not read: it is translated (row 140).
 */
export function mapUiStatusToJournalStatus(
    status: TransferStatus,
    cancelled?: boolean,
): JournalStatus {
    switch (status) {
        case 'staged':
        case 'pending':
            return 'pending';
        case 'transferring':
            return 'in_progress';
        case 'completed':
            return 'completed';
        case 'error':
            return cancelled ? 'cancelled' : 'failed';
        default:
            return 'pending';
    }
}

/** Entries that should reappear after restart (not completed/cancelled). */
export function isRestorableJournalStatus(status: JournalStatus | string): boolean {
    return status !== 'completed' && status !== 'cancelled';
}

/**
 * The `ProviderError` Display prefixes (src-tauri/src/providers/types.rs) of
 * failures that a new attempt cannot fix: the destination refuses, the file or
 * name is not acceptable there, or the operation does not exist. Matched with
 * their exact case and colon at the start of the message, after the wrappers
 * the transfer layer adds ("Upload failed: Permission denied: ..."). Left out on purpose,
 * because a later attempt can succeed: a lost connection or a timeout, an
 * expired login, a missing path, a name that already exists (overwrite), a
 * configuration the user can fix. Narrower than `classifyErrorFast`
 * (transferErrorClassifier.ts) on purpose: that one decides whether to retry
 * at once inside a batch, where a missing path or a login are not worth a
 * second try; after a restart they may well be.
 */
const PERMANENT_ERROR_MARKERS = [
    'Permission denied: ',
    'Read-only endpoint: ',
    'File too large: ',
    'Invalid path: ',
    'Operation not supported: ',
    'Restricted character ',
    // Stable legacy local-name refusals, including journals saved before
    // these errors acquired the typed Invalid path prefix.
    'Unsafe remote download name',
    'Windows cannot hold a name ',
    'Windows reserves the name ',
];

/** The wrappers the transfer layer puts in front of a provider error. */
const TRANSFER_ERROR_WRAPPER = /^(?:(?:Upload|Download|Transfer) failed: |Error: )*/;

export function isPermanentTransferError(error: string | undefined | null): boolean {
    if (!error) return false;
    // Only the provider error that opens the message counts: a server's own
    // text quoted further on ("Server error: upstream said Permission denied:
    // retry later") is not a classification.
    const unwrapped = error.replace(TRANSFER_ERROR_WRAPPER, '');
    return PERMANENT_ERROR_MARKERS.some((marker) => unwrapped.startsWith(marker));
}

const NO_LABELS: ReadonlySet<string> = new Set();

/**
 * Reading only: a journal written before rows carried `cancelled` saved a
 * row stopped in a language other than English as `failed`, with the
 * translated label as its error (the old check looked for "cancel" in the
 * text). Such an entry is a cancel when its error is exactly the label of
 * some language (`legacyCancelLabels`, every locale's
 * `transfer.cancelledByUser`). Nothing written now depends on this: the
 * status comes from the marker.
 */
export function isLegacyCancelledEntry(
    entry: Pick<TransferQueueJournalEntryDto, 'status' | 'last_error'>,
    legacyCancelLabels: ReadonlySet<string>,
): boolean {
    if (entry.status !== 'failed' || !entry.last_error) return false;
    return legacyCancelLabels.has(entry.last_error.trim());
}

/**
 * Whether a journal entry comes back after a restart. A failure the next
 * attempt cannot fix stays out: measured on 2026-09-22, an upload into the
 * Proton Drive root, refused with "Permission denied", came back as a
 * restored transfer and failed again on resume.
 */
export function isRestorableJournalEntry(
    entry: Pick<TransferQueueJournalEntryDto, 'status' | 'last_error'>,
    legacyCancelLabels: ReadonlySet<string> = NO_LABELS,
): boolean {
    if (!isRestorableJournalStatus(entry.status)) return false;
    if (isLegacyCancelledEntry(entry, legacyCancelLabels)) return false;
    return !(entry.status === 'failed' && isPermanentTransferError(entry.last_error));
}

/**
 * Build journal entries by joining live queue items with the side descriptor map.
 * Items without a descriptor are skipped (cannot re-execute).
 * Prunes descriptor map keys that no longer exist in the items list when
 * `pruneMissing` is true (mutates the map).
 */
export function buildJournalEntries(
    items: TransferItem[],
    descriptors: Map<string, JournalDescriptorFields>,
    options?: { pruneMissing?: boolean; attempts?: number },
): TransferQueueJournalEntryDto[] {
    const prune = options?.pruneMissing ?? false;
    const attempts = options?.attempts ?? 0;
    const liveIds = new Set(items.map((i) => i.id));

    if (prune) {
        for (const id of [...descriptors.keys()]) {
            if (!liveIds.has(id)) descriptors.delete(id);
        }
    }

    const entries: TransferQueueJournalEntryDto[] = [];
    for (const item of items) {
        const desc = descriptors.get(item.id);
        if (!desc) continue;
        const status = mapUiStatusToJournalStatus(item.status, item.cancelled);
        const entry: TransferQueueJournalEntryDto = {
            id: item.id,
            direction: desc.direction,
            local_path: desc.local_path,
            remote_path: desc.remote_path,
            profile_id: desc.profile_id,
            filename: desc.filename,
            size: desc.size,
            is_folder: desc.is_folder,
            status,
            attempts,
        };
        if (item.error) {
            entry.last_error = item.error;
        }
        if (desc.server) entry.server = desc.server;
        entries.push(entry);
    }
    return entries;
}

/**
 * Parent directory of a path. Only explicit local Windows paths fold separators.
 * Returns `/` for absolute single-segment paths, `''` for bare filenames.
 */
export function parentDir(path: string, kind: 'local' | 'remote' = 'local'): string {
    if (!path) return '';
    const normalized = kind === 'local' ? normalizeLocalPath(path) : path;
    // Strip trailing slash (except root)
    const trimmed =
        normalized.length > 1 && normalized.endsWith('/')
            ? normalized.slice(0, -1)
            : normalized;
    if (kind === 'local' && isWindowsLocalPath(path) && /^\/\/[^/]+\/[^/]+$/.test(trimmed)) return trimmed;
    const idx = trimmed.lastIndexOf('/');
    if (idx < 0) return '';
    if (idx === 0) return '/';
    const parent = trimmed.slice(0, idx);
    return kind === 'local' && /^[A-Za-z]:$/.test(parent) ? `${parent}/` : parent;
}

/** Join remote dir + filename with a single slash. */
export function joinRemotePath(dir: string, filename: string): string {
    if (!dir || dir === '/') return `/${filename}`.replace(/\/+/g, '/');
    return `${dir}${dir.endsWith('/') ? '' : '/'}${filename}`;
}

/** Display path for a restored item (local for upload, remote for download). */
export function displayPathForRestore(
    direction: JournalDirection | TransferType,
    localPath: string,
    remotePath: string,
): string {
    return direction === 'upload' ? localPath : remotePath;
}

/**
 * TQ-7c smart resume: group transfer ids by journal `profile_id`.
 * Null/empty profile ids land under the `null` key (ad-hoc / quick-connect).
 * Order of first appearance of each profile is preserved.
 */
export function groupIdsByProfileId(
    ids: ReadonlyArray<string>,
    descriptors: ReadonlyMap<string, { profile_id: string | null }>,
): Array<{ profileId: string | null; ids: string[] }> {
    const order: Array<string | null> = [];
    const buckets = new Map<string | null, string[]>();
    for (const id of ids) {
        const raw = descriptors.get(id)?.profile_id ?? null;
        const profileId = raw && raw.length > 0 ? raw : null;
        if (!buckets.has(profileId)) {
            buckets.set(profileId, []);
            order.push(profileId);
        }
        buckets.get(profileId)!.push(id);
    }
    return order.map((profileId) => ({ profileId, ids: buckets.get(profileId)! }));
}
